//! A cancel stops a queued or a running import, leaves nothing of it but the raw archive, and is
//! reported once (`docs/specs/import-cancel.md`).
#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration-test scaffolding: a failed setup step must fail the test loudly"
)]

mod chatgpt_export;
mod common;

use std::sync::Arc;
use std::time::Duration;

use async_nats::jetstream;
use chatgpt_export::{PHOTO, bytes, question};
use common::broker::PrivateBroker;
use common::imports::{ACCOUNT, Fixture};
use common::{archive_of, drain, receive_export_for, zip_of};
use ratatoskr_chatgpt_archive::operation_cancel::{
    self, COMMANDS_STREAM, CancelHandler, CancelOutcome, DURABLE, FILTER_SUBJECT, specification,
};
use ratatoskr_chatgpt_archive::receipt::PlatformOperation;
use ratatoskr_chatgpt_archive::receipt::pg::PostgresReceiptRepository;
use ratatoskr_chatgpt_archive::receipt::repository::ReceiptRepository as _;
use ratatoskr_chatgpt_archive::{BlobStore, InitialImportWorker, OwnerResolver, event_bus};
use ratatoskr_service_runtime::{Readiness, Supervisor};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const USER: Uuid = Uuid::from_u128(0x018f_3a5c_7e21_7abc_8def_0123_4567_89ab);

fn command(operation: Uuid, user: Uuid) -> Value {
    json!({
        "command_id": Uuid::now_v7(),
        "command_type": "platform.operation.cancel_requested.v1",
        "issued_at": "2026-12-24T10:15:30Z",
        "producer": "ratatoskr-platform",
        "aggregate_id": format!("operation:{operation}"),
        "correlation_id": format!("operation:{operation}"),
        "tenant_id": format!("user:{user}"),
        "schema_version": 1,
        "payload": {"operation_id": operation}
    })
}

fn owners() -> OwnerResolver {
    OwnerResolver::new([(USER, ACCOUNT.to_owned())])
}

struct Setup {
    fixture: Fixture,
    worker: Arc<InitialImportWorker>,
}

impl Setup {
    async fn new() -> Self {
        let fixture = Fixture::new().await;
        let worker = Arc::new(fixture.importer(Some(&USER.to_string())));
        Self { fixture, worker }
    }

    /// Receives `archive` for a new operation, and says which export holds it.
    async fn receive(&self, archive: Vec<u8>) -> (Uuid, Uuid) {
        let operation = Uuid::now_v7();
        (operation, self.receive_for(archive, operation).await)
    }

    async fn receive_for(&self, archive: Vec<u8>, operation_id: Uuid) -> Uuid {
        receive_export_for(
            self.fixture.database.pool(),
            &self.fixture.blobs,
            ACCOUNT,
            archive,
            Some(PlatformOperation { operation_id }),
        )
        .await
        .export
    }

    /// The receipt of an archive that is already here.
    async fn receive_again(&self, export: Uuid) -> Uuid {
        let operation_id = Uuid::now_v7();
        PostgresReceiptRepository::new(
            self.fixture.database.pool().clone(),
            self.fixture.blobs.clone(),
        )
        .bind_platform_operation(export, PlatformOperation { operation_id })
        .await
        .expect("the operation is bound");
        operation_id
    }

    async fn cancel(&self, operation: Uuid) -> CancelOutcome {
        self.cancel_as(operation, USER).await
    }

    async fn cancel_as(&self, operation: Uuid, user: Uuid) -> CancelOutcome {
        let request = operation_cancel::decode(&bytes(&command(operation, user)))
            .expect("the command is valid");
        let mut transaction = self
            .fixture
            .database
            .pool()
            .begin()
            .await
            .expect("a transaction");
        let outcome = operation_cancel::record(&mut transaction, &owners(), &request)
            .await
            .expect("the cancel is recorded");
        transaction.commit().await.expect("the commit succeeds");
        outcome
    }

    async fn texts(&self, query: &'static str) -> Vec<String> {
        sqlx::query_scalar(query)
            .fetch_all(self.fixture.database.pool())
            .await
            .expect("the rows are readable")
    }

    /// The states of all runs, oldest first.
    async fn states(&self) -> Vec<String> {
        self.texts("SELECT state FROM chatgpt_archive.import_runs ORDER BY started_at")
            .await
    }

    /// The statuses reported for `operation`.
    async fn reports(&self, operation: Uuid) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT payload #>> '{payload,status}' FROM chatgpt_archive.outbox_events
             WHERE event_type = 'platform.operation.reported.v1' AND aggregate_id = $1
             ORDER BY id",
        )
        .bind(operation)
        .fetch_all(self.fixture.database.pool())
        .await
        .expect("the reports are readable")
    }

    async fn count(&self, query: &'static str) -> i64 {
        sqlx::query_scalar(query)
            .fetch_one(self.fixture.database.pool())
            .await
            .expect("the number is readable")
    }

    async fn has_bytes(&self, content: &'static [u8]) -> bool {
        has_bytes(&self.fixture.blobs, content).await
    }

    async fn finish(self) {
        drop(self.worker);
        self.fixture.database.discard().await;
    }
}

/// Whether the store holds `content`, without putting it there.
async fn has_bytes(blobs: &BlobStore, content: &[u8]) -> bool {
    use sha2::Digest as _;

    let reference = serde_json::from_value(json!({
        "owner_service": "ratatoskr-chatgpt",
        "digest": {"algorithm": "sha256", "hex": hex::encode(sha2::Sha256::digest(content))},
        "media_type": "application/octet-stream",
        "length_bytes": content.len()
    }))
    .expect("a blob reference");
    blobs.verify(&reference).await.is_ok()
}

/// One file and five conversations.
fn export() -> Vec<u8> {
    let mut first = question("c-1", "hi");
    first["mapping"]["n-1"]["message"]["metadata"]["attachments"] = json!([{"id": PHOTO}]);
    let mut talks = vec![first];
    talks.extend((2..=5).map(|number| question(&format!("c-{number}"), "hi")));
    archive_of(&[
        ("conversations.json", &bytes(&Value::Array(talks))),
        (&format!("{PHOTO}.dat"), b"photo"),
    ])
}

fn synthetic_export() -> Vec<u8> {
    zip_of(&[(
        "conversations.json",
        &bytes(&json!([question("c-1", "hi")])),
    )])
}

const ROWS: &str = "SELECT (SELECT count(*) FROM chatgpt_archive.conversations)
                         + (SELECT count(*) FROM chatgpt_archive.assets)
                         + (SELECT count(*) FROM chatgpt_archive.extracted_artifacts)
                         + (SELECT count(*) FROM chatgpt_archive.completeness_reports)
                         + (SELECT count(*) FROM chatgpt_archive.outbox_events
                            WHERE event_type <> 'platform.operation.reported.v1')";
const LEFT: &str = "SELECT count(*) FROM chatgpt_archive.operation_cancels";

#[tokio::test]
async fn a_queued_import_ends_cancelled_at_once_and_is_reported_once() {
    let setup = Setup::new().await;
    let (operation, _) = setup.receive(export()).await;
    assert_eq!(setup.cancel(operation).await, CancelOutcome::Cancelled);
    assert_eq!(
        setup.states().await,
        ["cancelled"],
        "no pass of the importer is needed"
    );
    assert_eq!(setup.cancel(operation).await, CancelOutcome::Finished);
    drain(&setup.worker).await;
    assert_eq!(setup.states().await, ["cancelled"]);
    assert_eq!(setup.reports(operation).await, ["cancelled"]);
    assert_eq!(setup.count(ROWS).await, 0);
    assert!(
        has_bytes(&setup.fixture.blobs, &export()).await,
        "the raw archive is evidence and stays"
    );
    assert_eq!(setup.count(LEFT).await, 0, "a settled cancel leaves no row");
    setup.finish().await;
}

#[tokio::test]
async fn a_cancel_that_overtakes_the_receipt_still_stops_the_import() {
    let setup = Setup::new().await;
    let operation = Uuid::now_v7();
    assert_eq!(setup.cancel(operation).await, CancelOutcome::Recorded);
    setup.receive_for(export(), operation).await;
    drain(&setup.worker).await;
    assert_eq!(setup.states().await, ["cancelled"]);
    assert_eq!(setup.reports(operation).await, ["cancelled"]);
    setup.finish().await;
}

/// Holds an import inside its second conversation.
const IN_THE_SECOND_CONVERSATION: [&str; 3] = [
    "CREATE SEQUENCE chatgpt_archive.held_rows",
    "CREATE FUNCTION chatgpt_archive.hold_row() RETURNS trigger LANGUAGE plpgsql AS $$
     BEGIN
       IF nextval('chatgpt_archive.held_rows') = 2 THEN
         PERFORM pg_advisory_xact_lock(4711);
       END IF;
       RETURN new;
     END $$",
    "CREATE TRIGGER hold_row BEFORE INSERT ON chatgpt_archive.conversations
     FOR EACH ROW EXECUTE FUNCTION chatgpt_archive.hold_row()",
];
/// Holds an import after its last record.
const AFTER_THE_LAST_RECORD: [&str; 3] = [
    "CREATE SEQUENCE chatgpt_archive.held_rows",
    "CREATE FUNCTION chatgpt_archive.hold_row() RETURNS trigger LANGUAGE plpgsql AS $$
     BEGIN
       PERFORM nextval('chatgpt_archive.held_rows');
       PERFORM pg_advisory_xact_lock(4711);
       RETURN new;
     END $$",
    "CREATE TRIGGER hold_row BEFORE INSERT ON chatgpt_archive.completeness_reports
     FOR EACH ROW EXECUTE FUNCTION chatgpt_archive.hold_row()",
];

/// Imports `archive`, cancels it at the place where `trigger` stops it, lets it go on and checks
/// that only the raw archive is left. `content` is stored by the import. Returns the number of rows
/// that reached the held place: a rollback does not take that count back.
async fn cancel_while_held(
    archive: Vec<u8>,
    content: &'static [u8],
    trigger: [&'static str; 3],
) -> i64 {
    let setup = Setup::new().await;
    let pool = setup.fixture.database.pool().clone();
    for statement in trigger {
        sqlx::query(statement)
            .execute(&pool)
            .await
            .expect("the pause is installed");
    }
    let mut pause = pool.begin().await.expect("a connection holds the pause");
    sqlx::query("SELECT pg_advisory_xact_lock(4711)")
        .execute(&mut *pause)
        .await
        .expect("the pause is held");
    let (operation, _) = setup.receive(archive.clone()).await;
    let import = tokio::spawn({
        let worker = Arc::clone(&setup.worker);
        async move { worker.process_pending_once().await }
    });
    let mut held = false;
    for _ in 0..200 {
        held = setup
            .count(
                "SELECT count(*) FROM pg_locks l JOIN pg_database d ON d.oid = l.database
                 WHERE l.locktype = 'advisory' AND NOT l.granted AND l.objid = 4711
                   AND d.datname = current_database()",
            )
            .await
            > 0;
        if held {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(held, "the import reached the held place");
    assert!(setup.has_bytes(content).await, "the import stored bytes");
    assert_eq!(setup.cancel(operation).await, CancelOutcome::Recorded);
    pause.commit().await.expect("the pause ends");
    let passed = import.await.expect("the import task ends");
    assert!(matches!(passed, Ok(1)), "{passed:?}");
    drain(&setup.worker).await;

    assert_eq!(setup.states().await, ["cancelled"]);
    assert_eq!(setup.reports(operation).await, ["cancelled"]);
    assert_eq!(setup.count(ROWS).await, 0);
    assert!(
        !setup.has_bytes(content).await,
        "bytes that no row names are erased"
    );
    assert!(
        has_bytes(&setup.fixture.blobs, &archive).await,
        "the raw archive stays"
    );
    let reached = setup
        .count("SELECT last_value FROM chatgpt_archive.held_rows")
        .await;
    setup.finish().await;
    reached
}

#[tokio::test]
async fn a_running_import_stops_at_the_next_conversation_and_leaves_nothing() {
    let reached = cancel_while_held(export(), b"photo", IN_THE_SECOND_CONVERSATION).await;
    assert_eq!(reached, 2, "the third conversation was never tried");
}

#[tokio::test]
async fn a_cancel_after_the_last_record_still_stops_the_import() {
    cancel_while_held(export(), b"photo", AFTER_THE_LAST_RECORD).await;
}

#[tokio::test]
async fn an_import_of_the_synthetic_export_stops_before_it_commits() {
    // The marker file of the synthetic export holds these bytes, and the import stores them.
    cancel_while_held(synthetic_export(), b"{}", AFTER_THE_LAST_RECORD).await;
}

#[tokio::test]
async fn a_cancel_after_the_end_changes_nothing() {
    let setup = Setup::new().await;
    let (operation, _) = setup.receive(export()).await;
    drain(&setup.worker).await;
    assert_eq!(setup.cancel(operation).await, CancelOutcome::Finished);
    drain(&setup.worker).await;
    assert_eq!(setup.states().await, ["completed"]);
    assert_eq!(setup.reports(operation).await, ["succeeded"]);
    assert_eq!(
        setup
            .count("SELECT count(*) FROM chatgpt_archive.conversations")
            .await,
        5
    );
    setup.finish().await;
}

#[tokio::test]
async fn a_cancel_of_another_user_stops_nothing() {
    let setup = Setup::new().await;
    let (operation, _) = setup.receive(export()).await;
    assert_eq!(
        setup.cancel_as(operation, Uuid::now_v7()).await,
        CancelOutcome::Foreign
    );
    drain(&setup.worker).await;
    assert_eq!(setup.reports(operation).await, ["succeeded"]);
    assert_eq!(setup.count(LEFT).await, 0);
    setup.finish().await;
}

#[tokio::test]
async fn an_import_goes_on_while_another_operation_waits_for_it() {
    let setup = Setup::new().await;
    let (first, export) = setup.receive(export()).await;
    let second = setup.receive_again(export).await;
    assert_eq!(setup.cancel(first).await, CancelOutcome::Cancelled);
    drain(&setup.worker).await;
    assert_eq!(setup.states().await, ["completed"]);
    assert_eq!(setup.reports(first).await, ["cancelled"]);
    assert_eq!(setup.reports(second).await, ["succeeded"]);
    setup.finish().await;
}

#[tokio::test]
async fn the_same_archive_can_be_sent_again_after_a_cancel() {
    let setup = Setup::new().await;
    let (first, export) = setup.receive(export()).await;
    setup.cancel(first).await;
    let second = setup.receive_again(export).await;
    drain(&setup.worker).await;
    let third = setup.receive_again(export).await;
    drain(&setup.worker).await;
    assert_eq!(
        setup.states().await,
        ["cancelled", "completed"],
        "one new import, not two"
    );
    assert_eq!(setup.reports(first).await, ["cancelled"]);
    assert_eq!(setup.reports(second).await, ["succeeded"]);
    assert_eq!(setup.reports(third).await, ["succeeded"]);
    setup.finish().await;
}

#[test]
fn only_a_cancel_of_platform_is_read() {
    let (operation, user) = (Uuid::now_v7(), Uuid::now_v7());
    let changed = |name: &str, value: Value| {
        let mut envelope = command(operation, user);
        envelope[name] = value;
        operation_cancel::decode(&bytes(&envelope))
    };
    let request = operation_cancel::decode(&bytes(&command(operation, user)))
        .expect("a cancel of Platform is read");
    assert_eq!(request.operation_id, operation);
    assert_eq!(request.tenant_ref, format!("user:{user}"));
    assert_eq!(operation_cancel::decode(b"{ not json"), None);
    for (name, value) in [
        ("producer", json!("ratatoskr-claude")),
        ("command_type", json!("platform.operation.other.v1")),
        ("tenant_id", Value::Null),
        ("payload", json!({})),
    ] {
        assert_eq!(changed(name, value), None, "{name}");
    }
}

/// The consumer runs under the shipped permissions of the service identity.
#[tokio::test]
async fn a_cancel_from_the_commands_stream_ends_the_queued_import() {
    let broker = PrivateBroker::with_service_stanza();
    let platform = jetstream::new(
        async_nats::ConnectOptions::with_nkey(broker.administrator_seed().to_owned())
            .connect(broker.url())
            .await
            .expect("the provisioning identity connects"),
    );
    platform
        .create_stream(jetstream::stream::Config {
            name: COMMANDS_STREAM.to_owned(),
            subjects: vec!["cmd.>".to_owned()],
            ..jetstream::stream::Config::default()
        })
        .await
        .expect("the commands stream is created")
        .create_consumer(jetstream::consumer::pull::Config {
            durable_name: Some(DURABLE.to_owned()),
            filter_subject: FILTER_SUBJECT.to_owned(),
            ack_policy: jetstream::consumer::AckPolicy::Explicit,
            ack_wait: Duration::from_secs(30),
            ..jetstream::consumer::pull::Config::default()
        })
        .await
        .expect("the durable is created");
    let setup = Setup::new().await;
    let pool = setup.fixture.database.pool().clone();
    let (operation, _) = setup.receive(export()).await;

    let client = event_bus::connect(&broker.url(), broker.service_seed_path())
        .await
        .expect("the service identity connects");
    let processor = event_bus::processor(&pool, DURABLE, CancelHandler::new(owners()))
        .expect("a plain schema name");
    let mut consumer = Supervisor::new(Readiness::new(), CancellationToken::new());
    consumer.spawn_consumer(client, specification(), processor);
    let own = bytes(&command(operation, USER));
    for body in [
        b"{ not an envelope".to_vec(),
        bytes(&command(Uuid::now_v7(), USER)),
        own.clone(),
        own,
    ] {
        platform
            .publish(FILTER_SUBJECT, body.into())
            .await
            .expect("Platform publishes")
            .await
            .expect("the broker stores the command");
    }
    let mut settled = false;
    for _ in 0..200 {
        let info = platform
            .get_consumer_from_stream::<jetstream::consumer::pull::Config, _, _>(
                DURABLE,
                COMMANDS_STREAM,
            )
            .await
            .expect("the durable exists")
            .cached_info()
            .clone();
        settled = info.ack_floor.stream_sequence == 4;
        if settled {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    consumer
        .drain(Duration::from_secs(10))
        .await
        .expect("the consumer ends on the shutdown request");
    assert!(settled, "every delivery is settled");
    assert_eq!(setup.states().await, ["cancelled"]);
    assert_eq!(setup.reports(operation).await, ["cancelled"]);
    setup.finish().await;
}
