//! The operation reports of an import and the stored counts they are built from.

use ratatoskr_event_envelope::{EventEnvelope, EventPayload as _};
use ratatoskr_identifiers::{EntityRef, EventId, WireTimestamp};
use sqlx::PgPool;
use uuid::Uuid;

use crate::reparse::ReparseError;

/// Locks the operations of a run that were not reported yet.
pub(super) async fn lock_unreported(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    run_id: Uuid,
) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT operation_id FROM chatgpt_archive.platform_operation_imports
         WHERE import_run_id = $1 AND reported_at IS NULL ORDER BY operation_id FOR UPDATE",
    )
    .bind(run_id)
    .fetch_all(&mut **tx)
    .await
}

/// Reports `operation_id` as `cancelled`. The caller holds the row of the operation and knows that
/// it was not reported yet.
pub(crate) async fn report_cancelled(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    operation_id: Uuid,
    tenant_id: Uuid,
    export_id: Uuid,
) -> Result<(), ReparseError> {
    let report = serde_json::from_value(serde_json::json!({
        "operation_id": operation_id,
        "status": "cancelled",
    }))?;
    enqueue_report(tx, &report, operation_id, tenant_id, export_id).await
}

/// Queues the terminal report of one operation and marks the operation reported.
async fn enqueue_report(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    report: &ratatoskr_operation_contracts::OperationReported,
    operation_id: Uuid,
    tenant_id: Uuid,
    export_id: Uuid,
) -> Result<(), ReparseError> {
    sqlx::query(
        "INSERT INTO chatgpt_archive.outbox_events
         (event_type, aggregate_id, tenant_id, export_id, payload, correlation_id,
          deduplication_key)
         VALUES ('platform.operation.reported.v1', $1, $2, $3, $4, $1, $5)
         ON CONFLICT DO NOTHING",
    )
    .bind(operation_id)
    .bind(tenant_id)
    .bind(export_id)
    .bind(serde_json::to_value(operation_report_envelope(report)?)?)
    .bind(format!("platform.operation.reported.v1:{operation_id}"))
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "UPDATE chatgpt_archive.platform_operation_imports SET reported_at = now()
         WHERE operation_id = $1 AND reported_at IS NULL",
    )
    .bind(operation_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Queues the `failed` operation report of every operation bound to `run_id` that has not been
/// reported yet, once each.
pub(super) async fn enqueue_failed_reports(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    run_id: Uuid,
    export_id: Uuid,
    tenant_id: Uuid,
) -> Result<(), ReparseError> {
    let operations = lock_unreported(tx, run_id).await?;
    for operation_id in operations {
        let report =
            crate::receipt::report::failed(crate::receipt::PlatformOperation { operation_id })?;
        enqueue_report(tx, &report, operation_id, tenant_id, export_id).await?;
    }
    Ok(())
}

pub(super) async fn load_import_summary(
    pool: &PgPool,
    run_id: Uuid,
) -> Result<crate::receipt::report::ImportSummary, ReparseError> {
    let (status, counts, warnings): (String, serde_json::Value, serde_json::Value) =
        sqlx::query_as(
            "SELECT status, counts, warnings FROM chatgpt_archive.completeness_reports
         WHERE import_run_id = $1",
        )
        .bind(run_id)
        .fetch_one(pool)
        .await?;
    let count = |name: &str| {
        counts
            .get(name)
            .and_then(serde_json::Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .unwrap_or_default()
    };
    let completeness = if status == "complete" {
        ratatoskr_ai_archive_contracts::AiArchiveCompleteness::Complete
    } else {
        ratatoskr_ai_archive_contracts::AiArchiveCompleteness::StructurallyPartial
    };
    Ok(crate::receipt::report::ImportSummary {
        completeness,
        conversation_count: count("conversations"),
        message_count: count("messages"),
        asset_count: count("assets"),
        gap_count: count("gaps"),
        warning_count: warnings
            .as_array()
            .map_or(0, |values| u32::try_from(values.len()).unwrap_or(u32::MAX)),
        facts_too_large: count("facts_too_large"),
        attachments_too_large: count("attachments_too_large"),
    })
}

pub(super) async fn enqueue_operation_reports(
    pool: &PgPool,
    run_id: Uuid,
    export_id: Uuid,
    archive_id: Uuid,
    tenant_id: Uuid,
    summary: crate::receipt::report::ImportSummary,
) -> Result<(), ReparseError> {
    let mut tx = pool.begin().await?;
    enqueue_operation_reports_in(&mut tx, run_id, export_id, archive_id, tenant_id, summary)
        .await?;
    tx.commit().await?;
    Ok(())
}

pub(super) async fn enqueue_operation_reports_in(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    run_id: Uuid,
    export_id: Uuid,
    archive_id: Uuid,
    tenant_id: Uuid,
    summary: crate::receipt::report::ImportSummary,
) -> Result<(), ReparseError> {
    let operations = lock_unreported(tx, run_id).await?;
    for operation_id in operations {
        let report = crate::receipt::report::imported(
            crate::receipt::PlatformOperation { operation_id },
            archive_id,
            summary,
        )?;
        enqueue_report(tx, &report, operation_id, tenant_id, export_id).await?;
    }
    Ok(())
}

fn operation_report_envelope(
    report: &ratatoskr_operation_contracts::OperationReported,
) -> Result<EventEnvelope, ReparseError> {
    let event_id = EventId::new_v7();
    let mut envelope: EventEnvelope = serde_json::from_value(serde_json::json!({
        "event_id": event_id,
        "event_type": ratatoskr_operation_contracts::OperationReported::EVENT_TYPE,
        "occurred_at": WireTimestamp::now(),
        "producer": "ratatoskr-chatgpt",
        "aggregate_id": EntityRef::from(report.operation_id),
        "correlation_id": event_id.as_entity_ref(),
        "schema_version": 1,
        "payload": {}
    }))?;
    envelope
        .set_payload(report)
        .map_err(|_| ReparseError::Conflict)?;
    Ok(envelope)
}
