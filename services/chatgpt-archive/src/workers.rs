//! The supervised tasks of the process: the probes of the database and of the blob store, the
//! import worker, the sweep of the blob store, the relay of the outbox and the consumers of the deletion acknowledgements and of the
//! cancels.
//!
//! `ratatoskr-service-runtime` restarts a task that stops and withdraws readiness meanwhile. The
//! relay is the one of this service, because an erasure needs the stream sequence of every
//! published copy of a fact and waits for the relay (ADR-0012 of `ratatoskr-contracts`).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ratatoskr_chatgpt_archive::blob_sweep::{BlobSweeper, SweepAges};
use ratatoskr_chatgpt_archive::deletion_ack::consumer::{self, AckHandler};
use ratatoskr_chatgpt_archive::operation_cancel::{self, CancelHandler};
use ratatoskr_chatgpt_archive::receipt::ArchiveEventOutbox;
use ratatoskr_chatgpt_archive::{
    BlobStore, Database, InitialImportWorker, OwnerResolver, event_bus,
};
use ratatoskr_service_runtime::{
    Attempt, BoxError, Component, DrainError, Readiness, Supervisor, connect_when_up,
};
use secrecy::{ExposeSecret as _, SecretString};
use sqlx::PgPool;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;

/// How often the database and the blob store are probed: seldom enough to be no load, often enough
/// that readiness is at most one scrape late.
const PROBE_INTERVAL: Duration = Duration::from_secs(5);
/// The pause between two passes of the relay.
const RELAY_INTERVAL: Duration = Duration::from_secs(2);
/// The pause between two looks for a received archive.
const IMPORT_INTERVAL: Duration = Duration::from_millis(250);
/// The pause between two passes over the blob store.
const SWEEP_INTERVAL: Duration = Duration::from_hours(24);
/// From which age a blob without a row is erased. The month gives the operator time to see in the
/// log that a restored database does not know the archives after the backup. It has one day more,
/// because a pass looks at no file of the last day.
const SWEEP_AGES: SweepAges = SweepAges {
    raw_archive: Duration::from_hours(31 * 24),
    other: Duration::from_hours(24),
};

/// The event bus of the service and the relay that publishes to it.
#[derive(Debug)]
pub(crate) struct EventBus {
    /// The endpoint, which can hold credentials.
    pub(crate) endpoint: SecretString,
    /// The nkey seed of the service identity.
    pub(crate) nkey_seed_path: PathBuf,
    /// The relay of the outbox.
    pub(crate) relay: ArchiveEventOutbox,
    /// The database that holds the inbox.
    pub(crate) pool: PgPool,
    /// The Platform user of each archive account.
    pub(crate) owners: OwnerResolver,
}

/// What the tasks work with. A part that is not configured has no task and no readiness check.
#[derive(Debug)]
pub(crate) struct Workers {
    pub(crate) blob_store: BlobStore,
    pub(crate) database: Option<Arc<Database>>,
    pub(crate) importer: Option<InitialImportWorker>,
    pub(crate) sweeper: Option<BlobSweeper>,
    pub(crate) event_bus: Option<EventBus>,
    /// Where every task reports.
    pub(crate) readiness: Readiness,
    /// How long the tasks may take to finish after the shutdown.
    pub(crate) drain_limit: Duration,
}

impl Workers {
    /// Runs the tasks until `shutdown` is cancelled and each of them finished its unit of work.
    ///
    /// # Errors
    ///
    /// [`DrainError`] when a task did not finish within the limit and was aborted.
    pub(crate) async fn run(self, shutdown: CancellationToken) -> Result<(), DrainError> {
        let mut tasks = Supervisor::new(self.readiness.clone(), shutdown.clone());
        spawn_blob_store_probe(&mut tasks, self.blob_store);
        if let Some(database) = self.database {
            spawn_database_probe(&mut tasks, database);
        }
        if let Some(sweeper) = self.sweeper {
            spawn_sweep(&mut tasks, sweeper);
        }
        if let Some(importer) = self.importer {
            spawn_importer(&mut tasks, importer);
        }
        if let Some(bus) = self.event_bus {
            let bus = Arc::new(bus);
            spawn_relay(&mut tasks, Arc::clone(&bus));
            spawn_consumers(&mut tasks, &bus, &self.readiness, &shutdown).await;
        }
        shutdown.cancelled().await;
        tasks.drain(self.drain_limit).await
    }
}

/// Starts the consumers after the first connection to the broker, or none when the shutdown is
/// first.
async fn spawn_consumers(
    tasks: &mut Supervisor,
    bus: &EventBus,
    readiness: &Readiness,
    shutdown: &CancellationToken,
) {
    let connection = readiness.component("bus");
    let connect = || event_bus::connect(bus.endpoint.expose_secret(), &bus.nkey_seed_path);
    let Some(client) = connect_when_up(&connection, shutdown, connect).await else {
        return;
    };
    let acks = event_bus::processor(&bus.pool, consumer::DURABLE, AckHandler);
    let cancels = CancelHandler::new(bus.owners.clone());
    let cancels = event_bus::processor(&bus.pool, operation_cancel::DURABLE, cancels);
    match (acks, cancels) {
        (Ok(acks), Ok(cancels)) => {
            tasks.spawn_consumer(client.clone(), consumer::specification(), acks);
            tasks.spawn_consumer(client, operation_cancel::specification(), cancels);
        }
        (Err(error), _) | (_, Err(error)) => {
            connection.down("invalid_schema_name");
            tracing::error!(%error, "the consumers cannot start");
        }
    }
}

fn spawn_database_probe(tasks: &mut Supervisor, database: Arc<Database>) {
    tasks.spawn("database", move |attempt| {
        let database = Arc::clone(&database);
        async move {
            let mut rounds = Rounds::new(PROBE_INTERVAL, &attempt);
            while rounds.next().await {
                if database.ping().await.is_ok() {
                    attempt.component.ready();
                } else {
                    attempt.component.down("unreachable");
                }
            }
            Ok(())
        }
    });
}

fn spawn_blob_store_probe(tasks: &mut Supervisor, blob_store: BlobStore) {
    tasks.spawn("blob_store", move |attempt| {
        let blob_store = blob_store.clone();
        async move {
            let mut rounds = Rounds::new(PROBE_INTERVAL, &attempt);
            while rounds.next().await {
                if blob_store.writable_probe().await {
                    attempt.component.ready();
                } else {
                    attempt.component.down("not_writable");
                }
            }
            Ok(())
        }
    });
}

/// Erases the blobs that no row names, at the start and then once a day.
///
/// A failed pass does not change readiness: the archive works, and the next pass looks again.
fn spawn_sweep(tasks: &mut Supervisor, sweeper: BlobSweeper) {
    tasks.spawn("blob_sweep", move |attempt| {
        let sweeper = sweeper.clone();
        async move {
            attempt.component.ready();
            let mut rounds = Rounds::new(SWEEP_INTERVAL, &attempt);
            while rounds.next().await {
                // A batch is one transaction, so a shutdown can drop the pass at any point.
                let pass = sweeper.sweep(SWEEP_AGES);
                if let Some(Err(error)) = attempt.shutdown.run_until_cancelled(pass).await {
                    tracing::warn!(%error, "blob sweep deferred");
                }
            }
            Ok(())
        }
    });
}

fn spawn_importer(tasks: &mut Supervisor, importer: InitialImportWorker) {
    let importer = Arc::new(importer);
    tasks.spawn("initial_import_worker", move |attempt| {
        let importer = Arc::clone(&importer);
        async move {
            let mut rounds = Rounds::new(IMPORT_INTERVAL, &attempt);
            while rounds.next().await {
                // An import can take many minutes. Its rows are one transaction, so a shutdown
                // drops it and the next start runs it again.
                let pass = importer.process_pending_once();
                match attempt.shutdown.run_until_cancelled(pass).await {
                    Some(Ok(_)) => attempt.component.ready(),
                    Some(Err(_)) => {
                        attempt.component.down("import_failed");
                        metrics::counter!("chatgpt_archive_import_passes_total", "outcome" => "failed")
                            .increment(1);
                        tracing::warn!("the import pass failed and will run again");
                    }
                    None => {}
                }
            }
            Ok(())
        }
    });
}

/// Publishes a bounded batch of events on each interval.
///
/// A failed pass leaves the rows pending, and a later one offers them again with the same message
/// identity. A row that can never go out ends the attempt, so readiness stays withdrawn until
/// somebody repairs it.
fn spawn_relay(tasks: &mut Supervisor, bus: Arc<EventBus>) {
    tasks.spawn("outbox", move |attempt| {
        let bus = Arc::clone(&bus);
        async move {
            let mut rounds = Rounds::new(RELAY_INTERVAL, &attempt);
            let mut refused = false;
            while rounds.next().await {
                refused = relay_pass(&bus, &attempt.component, refused).await?;
            }
            // Flush what the connection still holds before the service exits.
            bus.relay.close().await;
            Ok(())
        }
    });
}

/// Runs one pass and reports it. `refused` says whether the broker refused a row before, and the
/// answer says whether it still waits: a pass that finds nothing due says nothing about it.
async fn relay_pass(
    bus: &EventBus,
    component: &Component,
    refused: bool,
) -> Result<bool, BoxError> {
    let pass = bus
        .relay
        .publish_pending_once(bus.endpoint.expose_secret(), &bus.nkey_seed_path);
    let error = match pass.await {
        Ok(0) if refused => return Ok(true),
        Ok(_) => {
            component.ready();
            return Ok(false);
        }
        Err(error) => error,
    };
    metrics::counter!("chatgpt_archive_operation_report_publications_total", "outcome" => "failed")
        .increment(1);
    if error.is_fatal() {
        return Err("the outbox holds an event that can never be published".into());
    }
    component.down("publish_failed");
    tracing::warn!(%error, "the publication of archive events failed and will run again");
    Ok(refused || error.is_refusal())
}

/// The passes of one task: the first at once, then one on each interval until the shutdown.
struct Rounds<'a> {
    ticker: tokio::time::Interval,
    shutdown: &'a CancellationToken,
}

impl<'a> Rounds<'a> {
    fn new(interval: Duration, attempt: &'a Attempt) -> Self {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        Self {
            ticker,
            shutdown: &attempt.shutdown,
        }
    }

    /// Waits for the next pass. Returns `false` at the shutdown.
    async fn next(&mut self) -> bool {
        let tick = self.ticker.tick();
        self.shutdown.run_until_cancelled(tick).await.is_some()
    }
}
