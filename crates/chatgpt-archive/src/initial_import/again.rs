//! A new import for an archive that was sent again after an import without a result.

use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use super::report::{enqueue_failed_reports, lock_unreported};
use crate::privacy_deletion::service::lock_tenant;
use crate::reparse::ReparseError;

/// Moves the operations that wait for a run without a result to a run that can give them one.
///
/// The receipt binds an operation to the run that the archive already has. When that run failed,
/// was quarantined or was cancelled, and reported its own operations, the operation came later: the
/// user sent the archive again. While a deletion of the archive is planned there is no new run,
/// because the inventory of the deletion would not name what it stores, and the operation is
/// reported as failed.
///
/// Returns whether there was something to do.
pub(super) async fn import_again(pool: &PgPool) -> Result<bool, ReparseError> {
    let mut tx = pool.begin().await?;
    let waiting: Option<(Uuid, Uuid, Uuid)> = sqlx::query_as(
        "SELECT o.import_run_id, o.export_id, e.account_id
         FROM chatgpt_archive.platform_operation_imports o
         JOIN chatgpt_archive.import_runs r ON r.id = o.import_run_id
         JOIN chatgpt_archive.exports e ON e.id = o.export_id
         WHERE o.reported_at IS NULL AND r.state IN ('failed', 'quarantined', 'cancelled')
         ORDER BY o.created_at, o.operation_id LIMIT 1",
    )
    .fetch_optional(&mut *tx)
    .await?;
    let Some((ended, export_id, tenant_id)) = waiting else {
        return Ok(false);
    };
    // The plan of a deletion takes this lock too, so it either names the new run or is seen here.
    // It comes before the lock of the operations, as in an import and in a deletion.
    lock_tenant(&mut tx, tenant_id).await?;
    if lock_unreported(&mut tx, ended).await?.is_empty() {
        return Ok(true);
    }
    if deletion_is_planned(&mut tx, export_id).await? {
        enqueue_failed_reports(&mut tx, ended, export_id, tenant_id).await?;
    } else {
        let run_id = run_with_a_result(&mut tx, ended, export_id).await?;
        sqlx::query(
            "UPDATE chatgpt_archive.platform_operation_imports SET import_run_id = $2
             WHERE import_run_id = $1 AND reported_at IS NULL",
        )
        .bind(ended)
        .bind(run_id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(true)
}

/// Whether an unfinished deletion removes the archive.
async fn deletion_is_planned(
    tx: &mut Transaction<'_, Postgres>,
    export_id: Uuid,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM chatgpt_archive.privacy_deletion_items i
             JOIN chatgpt_archive.privacy_deletion_requests r ON r.id = i.request_id
             WHERE i.category = 'export' AND i.action = 'remove' AND i.opaque_id = $1::text
               AND r.status <> 'completed')",
    )
    .bind(export_id)
    .fetch_one(&mut **tx)
    .await
}

/// The run of the archive that waits, runs or ended with a result, or a new one. An operation can
/// arrive bound to the old run after another one has already caused the new run.
async fn run_with_a_result(
    tx: &mut Transaction<'_, Postgres>,
    ended: Uuid,
    export_id: Uuid,
) -> Result<Uuid, sqlx::Error> {
    let present: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM chatgpt_archive.import_runs
         WHERE export_id = $1 AND state NOT IN ('failed', 'quarantined', 'cancelled')
         ORDER BY started_at LIMIT 1",
    )
    .bind(export_id)
    .fetch_optional(&mut **tx)
    .await?;
    if let Some(run_id) = present {
        return Ok(run_id);
    }
    let run_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO chatgpt_archive.import_runs
         (id, export_id, account_ref, acquisition_mode, media_type, state, sha256_hex, byte_length)
         SELECT $2, export_id, account_ref, acquisition_mode, media_type, 'stored', sha256_hex,
                byte_length
         FROM chatgpt_archive.import_runs WHERE id = $1",
    )
    .bind(ended)
    .bind(run_id)
    .execute(&mut **tx)
    .await?;
    Ok(run_id)
}
