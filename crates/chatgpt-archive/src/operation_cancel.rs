//! Stopping an import when Platform asks for it (`platform.operation.cancel_requested.v1`).
//!
//! `docs/specs/import-cancel.md` holds the rules. The request is written to the database, because
//! the import that it stops can be queued, can run in another task, or can still be on its way
//! through the receipt.

use std::time::Duration;

use ratatoskr_event_envelope::CommandEnvelope;
use ratatoskr_operation_contracts::PlatformOperationCancelRequested;
use ratatoskr_service_runtime::{BoxError, ConsumerSpec, Handler, Incoming, Outcome};
use sqlx::{PgPool, PgTransaction};
use uuid::Uuid;

use crate::OwnerResolver;
use crate::initial_import::report_cancelled;
use crate::reparse::ReparseError;

/// The commands stream that Edge provisions.
pub const COMMANDS_STREAM: &str = "ratatoskr_commands";

/// The durable that Edge provisions for this service.
pub const DURABLE: &str = "ratatoskr_chatgpt_operation_cancels";

/// The only subject the durable is filtered to.
pub const FILTER_SUBJECT: &str = "cmd.platform.operation.cancel_requested.v1";

/// The acknowledgement wait that Edge provisions for the durable.
const ACK_WAIT: Duration = Duration::from_secs(30);
/// The only producer of cancels.
const PLATFORM: &str = "ratatoskr-platform";
/// The command type of a cancel.
const COMMAND_TYPE: &str = "platform.operation.cancel_requested.v1";

/// The durable as Edge provisions it.
#[must_use]
pub fn specification() -> ConsumerSpec {
    ConsumerSpec::new(COMMANDS_STREAM, DURABLE, [FILTER_SUBJECT], ACK_WAIT)
}

/// One request to stop one operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancelRequest {
    /// The operation to stop.
    pub operation_id: Uuid,
    /// The owner of the operation, `user:<uuid>`.
    pub tenant_ref: String,
}

/// What a cancel did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelOutcome {
    /// The operation was reported `cancelled` now.
    Cancelled,
    /// The request is stored. A running import stops at its next record, and an operation that is
    /// unknown here stops when its archive arrives.
    Recorded,
    /// The operation had ended before. Nothing changed.
    Finished,
    /// The operation belongs to another user. Nothing changed.
    Foreign,
}

/// Records the cancels of Platform for the archive accounts of `owners`.
///
/// A message that is not a valid cancel of Platform is rejected, because it can never become one.
#[derive(Debug, Clone)]
pub struct CancelHandler {
    owners: OwnerResolver,
}

impl CancelHandler {
    /// Creates a handler that compares the owner of a cancel with the Platform user of the account.
    #[must_use]
    pub const fn new(owners: OwnerResolver) -> Self {
        Self { owners }
    }
}

impl Handler for CancelHandler {
    async fn handle(
        &self,
        transaction: &mut PgTransaction<'_>,
        message: &Incoming,
    ) -> Result<Outcome, BoxError> {
        let Some(request) = decode(&message.payload) else {
            return Ok(Outcome::Rejected);
        };
        Ok(match record(transaction, &self.owners, &request).await? {
            CancelOutcome::Cancelled | CancelOutcome::Recorded => Outcome::Applied,
            CancelOutcome::Finished | CancelOutcome::Foreign => Outcome::Skipped,
        })
    }
}

/// Reads one message of the cancel subject. `None` when it is no cancel of Platform with an owner.
#[must_use]
pub fn decode(payload: &[u8]) -> Option<CancelRequest> {
    let envelope = CommandEnvelope::from_json(payload).ok()?;
    if envelope.command_type.to_wire() != COMMAND_TYPE || envelope.producer.as_str() != PLATFORM {
        return None;
    }
    let request: PlatformOperationCancelRequested = envelope.payload_as().ok()?;
    Some(CancelRequest {
        operation_id: request.operation_id.0,
        tenant_ref: envelope.tenant_id?.to_string(),
    })
}

/// Stores `request` and applies it as far as the state of the import allows.
///
/// # Errors
///
/// Returns [`ReparseError`] when the database fails. Repeating the call is safe.
pub async fn record(
    transaction: &mut PgTransaction<'_>,
    owners: &OwnerResolver,
    request: &CancelRequest,
) -> Result<CancelOutcome, ReparseError> {
    // Another service can run the operation, or its archive never arrives here.
    sqlx::query(
        "DELETE FROM chatgpt_archive.operation_cancels
         WHERE requested_at < now() - interval '1 day'",
    )
    .execute(&mut **transaction)
    .await?;
    sqlx::query(
        "INSERT INTO chatgpt_archive.operation_cancels (operation_id, tenant_ref)
         VALUES ($1, $2) ON CONFLICT (operation_id) DO NOTHING",
    )
    .bind(request.operation_id)
    .bind(&request.tenant_ref)
    .execute(&mut **transaction)
    .await?;
    settle(transaction, owners, request.operation_id).await
}

/// Applies one stored cancel whose archive has arrived since, or whose import stopped.
///
/// Returns whether there was one that could be applied.
pub(crate) async fn settle_next(
    pool: &PgPool,
    owners: &OwnerResolver,
) -> Result<bool, ReparseError> {
    let mut transaction = pool.begin().await?;
    let next: Option<Uuid> = sqlx::query_scalar(
        "SELECT c.operation_id FROM chatgpt_archive.operation_cancels c
         JOIN chatgpt_archive.platform_operation_imports o ON o.operation_id = c.operation_id
         ORDER BY c.requested_at, c.operation_id LIMIT 1",
    )
    .fetch_optional(&mut *transaction)
    .await?;
    let Some(operation_id) = next else {
        return Ok(false);
    };
    let outcome = settle(&mut transaction, owners, operation_id).await?;
    transaction.commit().await?;
    Ok(outcome != CancelOutcome::Recorded)
}

/// Whether nobody waits for the import `run_id` any longer: it has operations, and `owner`
/// cancelled each of them.
pub(crate) async fn is_abandoned(
    transaction: &mut PgTransaction<'_>,
    run_id: Uuid,
    owner: Option<&str>,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT COALESCE(bool_and(c.operation_id IS NOT NULL), FALSE)
         FROM chatgpt_archive.platform_operation_imports o
         LEFT JOIN chatgpt_archive.operation_cancels c
           ON c.operation_id = o.operation_id AND c.tenant_ref = $2
         WHERE o.import_run_id = $1 AND o.reported_at IS NULL",
    )
    .bind(run_id)
    .bind(owner)
    .fetch_one(&mut **transaction)
    .await
}

/// Decides about one stored cancel. It never waits for a running import, except for its commit.
async fn settle(
    transaction: &mut PgTransaction<'_>,
    owners: &OwnerResolver,
    operation_id: Uuid,
) -> Result<CancelOutcome, ReparseError> {
    // Two operations of one import must not each see the other as still waiting.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('operation-cancel', 0))")
        .execute(&mut **transaction)
        .await?;
    let operation: Option<(Uuid, Uuid, Uuid, bool)> = sqlx::query_as(
        "SELECT o.import_run_id, e.id, e.account_id, o.reported_at IS NOT NULL
         FROM chatgpt_archive.platform_operation_imports o
         JOIN chatgpt_archive.exports e ON e.id = o.export_id
         WHERE o.operation_id = $1 FOR UPDATE OF o",
    )
    .bind(operation_id)
    .fetch_optional(&mut **transaction)
    .await?;
    let Some((run_id, export_id, account_id, reported)) = operation else {
        return Ok(CancelOutcome::Recorded);
    };
    let tenant: Option<String> = sqlx::query_scalar(
        "SELECT tenant_ref FROM chatgpt_archive.operation_cancels WHERE operation_id = $1",
    )
    .bind(operation_id)
    .fetch_optional(&mut **transaction)
    .await?;
    let owner = owners
        .owner_of_account(transaction, account_id)
        .await?
        .map(|owner| owner.to_string());
    let outcome = if reported || tenant.is_none() {
        CancelOutcome::Finished
    } else if tenant != owner {
        tracing::warn!(
            class = "foreign_cancel",
            "a cancel names an operation of another user"
        );
        CancelOutcome::Foreign
    } else if end_run(transaction, run_id, owner.as_deref()).await? {
        report_cancelled(transaction, operation_id, account_id, export_id).await?;
        CancelOutcome::Cancelled
    } else {
        // The import runs. It looks for the request before each record and before its end.
        CancelOutcome::Recorded
    };
    if outcome != CancelOutcome::Recorded {
        sqlx::query("DELETE FROM chatgpt_archive.operation_cancels WHERE operation_id = $1")
            .bind(operation_id)
            .execute(&mut **transaction)
            .await?;
    }
    Ok(outcome)
}

/// Ends the import when no other operation waits for it. `false` when it runs now.
async fn end_run(
    transaction: &mut PgTransaction<'_>,
    run_id: Uuid,
    owner: Option<&str>,
) -> Result<bool, ReparseError> {
    if !is_abandoned(transaction, run_id, owner).await? {
        return Ok(true);
    }
    let free: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM chatgpt_archive.import_runs WHERE id = $1 FOR UPDATE SKIP LOCKED",
    )
    .bind(run_id)
    .fetch_optional(&mut **transaction)
    .await?;
    if free.is_none() {
        return Ok(false);
    }
    // A run that ended without a report yet keeps its state: only the operation is cancelled.
    sqlx::query(
        "UPDATE chatgpt_archive.import_runs SET state = 'cancelled', finished_at = now()
         WHERE id = $1 AND state IN ('stored', 'inspected', 'parsed', 'reconciled')",
    )
    .bind(run_id)
    .execute(&mut **transaction)
    .await?;
    Ok(true)
}

/// Gives the operations that arrived after a cancel an import of their own.
///
/// The receipt binds an archive that is already here to its run. When that run was cancelled, the
/// operation waits for nothing, so it moves to a new run.
pub(crate) async fn restart_cancelled(pool: &PgPool) -> Result<bool, sqlx::Error> {
    let mut transaction = pool.begin().await?;
    let waiting: Option<Uuid> = sqlx::query_scalar(
        "SELECT o.import_run_id FROM chatgpt_archive.platform_operation_imports o
         JOIN chatgpt_archive.import_runs r ON r.id = o.import_run_id
         WHERE o.reported_at IS NULL AND r.state = 'cancelled'
         ORDER BY o.created_at, o.operation_id LIMIT 1 FOR UPDATE OF o",
    )
    .fetch_optional(&mut *transaction)
    .await?;
    let Some(cancelled) = waiting else {
        return Ok(false);
    };
    let run_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO chatgpt_archive.import_runs
         (id, export_id, account_ref, acquisition_mode, media_type, state, sha256_hex, byte_length)
         SELECT $2, export_id, account_ref, acquisition_mode, media_type, 'stored', sha256_hex,
                byte_length
         FROM chatgpt_archive.import_runs WHERE id = $1",
    )
    .bind(cancelled)
    .bind(run_id)
    .execute(&mut *transaction)
    .await?;
    sqlx::query(
        "UPDATE chatgpt_archive.platform_operation_imports SET import_run_id = $2
         WHERE import_run_id = $1 AND reported_at IS NULL",
    )
    .bind(cancelled)
    .bind(run_id)
    .execute(&mut *transaction)
    .await?;
    transaction.commit().await?;
    Ok(true)
}
