//! Phase A of privacy deletion: remove the rows, leave the bytes.
//!
//! Rows go first, bytes second, completion last (XR-021 CONTRACTS.md section S07).
//! This phase runs in ONE transaction under the tenant advisory lock. It deletes the
//! scoped rows in foreign-key-safe order together with their dependents, repoints the
//! provenance of rows that survive, recomputes which blobs are still referenced by the
//! rows that REMAIN, queues the tombstones, and records `purging`. The durable
//! `privacy_deletion_items` stay: they carry the blob references phase B erases, so at
//! no commit point does a surviving row reference a missing blob and every blob not
//! yet erased is listed in a durable item.

use crate::blob_protocol::referenced_among;
use ratatoskr_ai_archive_contracts::AiArchiveTombstone;
use ratatoskr_identifiers::{BlobRef, CorrelationId, TenantRef, WireTimestamp};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use super::erasure::{PublishedFacts, drop_published_fact_rows, enqueue_erasure_commands};
use super::execution::DurableRequest;
use super::service::{
    FinalizationFault, PrivacyDeletionError, PrivacyDeletionService, lock_tenant,
};
use crate::announced_subjects::{self, SubjectKind};
use crate::contract_projection::{
    Deletion, FactContent, Survivors, find_survivors as find_survivors_in, reannounce,
};
use crate::pg_instant::database_now;
use crate::record_restore::{
    conversations_with_history_of, restore_file_names, restore_retained_versions,
};
use crate::{NormalizedArchiveEvent, OutboxPlacement};

type Tx<'a> = Transaction<'a, Postgres>;

/// Runs phase A. Returns once the rows are gone and the request is `purging`, or
/// immediately when another executor already completed this phase.
pub(super) async fn remove_rows(
    service: &PrivacyDeletionService,
    durable: &DurableRequest,
    request_id: Uuid,
    evidence_ref: &BlobRef,
    fault: FinalizationFault,
) -> Result<(), PrivacyDeletionError> {
    let mut transaction = service.pool.begin().await?;
    lock_tenant(&mut transaction, durable.tenant_id).await?;
    let status: String = sqlx::query_scalar(
        "SELECT status FROM chatgpt_archive.privacy_deletion_requests WHERE id = $1 FOR UPDATE",
    )
    .bind(request_id)
    .fetch_one(&mut *transaction)
    .await?;
    if status != "planned" {
        transaction.rollback().await?;
        return Ok(());
    }
    delete_uuid_category(
        &mut transaction,
        request_id,
        "raw_record",
        "DELETE FROM chatgpt_archive.raw_records WHERE id = ANY($1)",
    )
    .await?;
    if fault == FinalizationFault::AfterFirstRemoval {
        transaction.rollback().await?;
        return Err(PrivacyDeletionError::InjectedFinalization);
    }
    // Before the rows go: a survivor's latest fact is an outbox row that the removal takes with
    // the deleted export (XR-021 CONTRACTS.md R3-06).
    let mut survivors = find_survivors(&mut transaction, request_id, durable.tenant_id).await?;
    // The ledger is read before the rows go: a tenant-scope deletion removes the account, and the
    // ledger rows of an account go with it (XR-021 CONTRACTS.md R5-06).
    let announcements = read_announcements(&mut transaction, durable.tenant_id, request_id).await?;
    let exports = item_ids(&mut transaction, request_id, "export", "remove").await?;
    let with_history = conversations_with_history_of(&mut transaction, &exports).await?;
    let files = files_of(&mut transaction, &exports).await?;
    let mut dropped_facts =
        delete_scoped_rows(&mut transaction, request_id, durable.tenant_id).await?;
    // A survivor must hold only what a retained export holds, before it is announced again.
    let rebuilt =
        restore_retained_versions(&mut transaction, durable.tenant_id, &with_history).await?;
    restore_file_names(&mut transaction, durable.tenant_id, &files).await?;
    let removed_at = database_now(&mut transaction).await?;
    let deletion = Deletion {
        request_id,
        account_id: durable.tenant_id,
        tombstoned_at: removed_at,
    };
    let content = FactContent {
        blobs: &service.blobs,
        max_event_bytes: service.max_event_bytes,
    };
    let outdated = survivors
        .add_outdated(&mut transaction, &deletion, &rebuilt, &content)
        .await?;
    dropped_facts.merge(drop_published_fact_rows(&mut transaction, &outdated, &[]).await?);
    insert_tombstones(
        &mut transaction,
        durable,
        request_id,
        &announcements,
        evidence_ref,
        removed_at,
    )
    .await?;
    enqueue_erasure_commands(
        &mut transaction,
        durable,
        request_id,
        removed_at,
        &dropped_facts,
    )
    .await?;
    if !survivors.is_empty() {
        reannounce(&mut transaction, &deletion, &survivors, &content).await?;
    }
    if fault == FinalizationFault::AfterTombstones {
        transaction.rollback().await?;
        return Err(PrivacyDeletionError::InjectedFinalization);
    }
    recompute_blob_sharing(&mut transaction, request_id).await?;
    sqlx::query(
        "UPDATE chatgpt_archive.privacy_deletion_requests
         SET status = 'purging', rows_removed_at = now(), evidence_ref = $2
         WHERE id = $1",
    )
    .bind(request_id)
    .bind(serde_json::to_value(evidence_ref)?)
    .execute(&mut *transaction)
    .await?;
    transaction.commit().await?;
    if fault == FinalizationFault::AfterRowsCommitted {
        return Err(PrivacyDeletionError::InjectedFinalization);
    }
    Ok(())
}

/// The files that `exports` name or hold.
async fn files_of(transaction: &mut Tx<'_>, exports: &[Uuid]) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT DISTINCT entity_id FROM chatgpt_archive.export_entity_observations
         WHERE entity_kind = 'asset' AND export_id = ANY($1)",
    )
    .bind(exports)
    .fetch_all(&mut **transaction)
    .await
}

/// Deletes every selected row, dependents first, in foreign-key-safe order, and returns the
/// stream sequences of the published facts among the outbox rows it removed.
async fn delete_scoped_rows(
    transaction: &mut Tx<'_>,
    request_id: Uuid,
    tenant_id: Uuid,
) -> Result<PublishedFacts, PrivacyDeletionError> {
    let exports = item_ids(transaction, request_id, "export", "remove").await?;
    delete_export_dependents(transaction, &exports).await?;
    for (category, query) in [
        (
            "completeness_report",
            "DELETE FROM chatgpt_archive.completeness_reports WHERE id = ANY($1)",
        ),
        (
            "message_relation",
            "DELETE FROM chatgpt_archive.message_relations WHERE id = ANY($1)",
        ),
        (
            "content_part",
            "DELETE FROM chatgpt_archive.content_parts WHERE id = ANY($1)",
        ),
        (
            "revision",
            "DELETE FROM chatgpt_archive.revisions WHERE id = ANY($1)",
        ),
        (
            "asset",
            "DELETE FROM chatgpt_archive.assets WHERE id = ANY($1)",
        ),
        (
            "message",
            "DELETE FROM chatgpt_archive.messages WHERE id = ANY($1)",
        ),
        (
            "conversation",
            "DELETE FROM chatgpt_archive.conversations WHERE id = ANY($1)",
        ),
    ] {
        delete_uuid_category(transaction, request_id, category, query).await?;
    }
    // A conversation that survives because another export still evidences it must not
    // point at a project this deletion removes.
    let removed_projects = item_ids(transaction, request_id, "project", "remove").await?;
    sqlx::query(
        "UPDATE chatgpt_archive.conversations SET project_id = NULL
         WHERE project_id = ANY($1)",
    )
    .bind(&removed_projects)
    .execute(&mut **transaction)
    .await?;
    for (category, query) in [
        (
            "project",
            "DELETE FROM chatgpt_archive.projects WHERE id = ANY($1)",
        ),
        (
            "extracted_artifact",
            "DELETE FROM chatgpt_archive.extracted_artifacts WHERE id = ANY($1)",
        ),
        (
            "import_run",
            "DELETE FROM chatgpt_archive.import_runs WHERE id = ANY($1)",
        ),
    ] {
        delete_uuid_category(transaction, request_id, category, query).await?;
    }
    let outbox_ids = i64_item_ids(transaction, request_id, "outbox_event").await?;
    let dropped = drop_published_fact_rows(transaction, &outbox_ids, &exports).await?;
    repoint_surviving_provenance(transaction, &exports).await?;
    delete_exports_and_account(transaction, request_id, tenant_id, &exports).await?;
    Ok(dropped)
}

/// Platform operation bindings and reparse results depend on the export and its
/// import runs. They are removed by those dependencies, not only by the planned
/// inventory, so a binding created after planning cannot block the export delete.
async fn delete_export_dependents(
    transaction: &mut Tx<'_>,
    exports: &[Uuid],
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "DELETE FROM chatgpt_archive.operation_cancels
         WHERE operation_id IN (SELECT operation_id
                                FROM chatgpt_archive.platform_operation_imports
                                WHERE export_id = ANY($1))",
    )
    .bind(exports)
    .execute(&mut **transaction)
    .await?;
    sqlx::query(
        "DELETE FROM chatgpt_archive.platform_operation_imports
         WHERE export_id = ANY($1)
            OR import_run_id IN (SELECT id FROM chatgpt_archive.import_runs
                                 WHERE export_id = ANY($1))",
    )
    .bind(exports)
    .execute(&mut **transaction)
    .await?;
    sqlx::query("DELETE FROM chatgpt_archive.reparse_runs WHERE export_id = ANY($1)")
        .bind(exports)
        .execute(&mut **transaction)
        .await?;
    Ok(())
}

async fn delete_exports_and_account(
    transaction: &mut Tx<'_>,
    request_id: Uuid,
    tenant_id: Uuid,
    exports: &[Uuid],
) -> Result<(), PrivacyDeletionError> {
    sqlx::query("DELETE FROM chatgpt_archive.export_entity_observations WHERE export_id = ANY($1)")
        .bind(exports)
        .execute(&mut **transaction)
        .await?;
    sqlx::query("DELETE FROM chatgpt_archive.exports WHERE id = ANY($1)")
        .bind(exports)
        .execute(&mut **transaction)
        .await?;
    let removes_account: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM chatgpt_archive.privacy_deletion_items
         WHERE request_id = $1 AND category = 'account' AND action = 'remove')",
    )
    .bind(request_id)
    .fetch_one(&mut **transaction)
    .await?;
    if removes_account {
        // A cancel that no operation here matches names the user and nothing else. The ledger
        // still has every user that the facts of the account named.
        sqlx::query(
            "DELETE FROM chatgpt_archive.operation_cancels
             WHERE tenant_ref IN (SELECT owner_ref FROM chatgpt_archive.announced_subjects
                                  WHERE account_id = $1)",
        )
        .bind(tenant_id)
        .execute(&mut **transaction)
        .await?;
        sqlx::query("DELETE FROM chatgpt_archive.accounts WHERE id = $1")
            .bind(tenant_id)
            .execute(&mut **transaction)
            .await?;
    }
    Ok(())
}

/// Repoints the first-seen, last-seen and observed-in provenance of rows that remain
/// away from the exports being deleted.
///
/// A surviving project, conversation or asset is still evidenced by some other
/// export. First-seen and observed-in move to the earliest retained observing export
/// (export ids are `UUIDv7`, so id order is time order) and last-seen to the latest
/// one. A row with no retained observer gets none rather than a dangling reference.
async fn repoint_surviving_provenance(
    transaction: &mut Tx<'_>,
    exports: &[Uuid],
) -> Result<(), sqlx::Error> {
    // One statement per (table, entity kind) pair, spelled out as a literal so the SQL text is
    // fixed at compile time.
    macro_rules! repoint {
        ($table:literal, $kind:literal) => {
            concat!(
                "UPDATE chatgpt_archive.",
                $table,
                " t SET
               first_seen_export = (SELECT o.export_id
                  FROM chatgpt_archive.export_entity_observations o
                  WHERE o.entity_kind = '",
                $kind,
                "' AND o.entity_id = t.id
                    AND NOT (o.export_id = ANY($1)) ORDER BY o.export_id LIMIT 1),
               last_seen_export = (SELECT o.export_id
                  FROM chatgpt_archive.export_entity_observations o
                  WHERE o.entity_kind = '",
                $kind,
                "' AND o.entity_id = t.id
                    AND NOT (o.export_id = ANY($1)) ORDER BY o.export_id DESC LIMIT 1)
             WHERE t.first_seen_export = ANY($1) OR t.last_seen_export = ANY($1)"
            )
        };
    }
    for statement in [
        repoint!("projects", "project"),
        repoint!("conversations", "conversation"),
    ] {
        sqlx::query(statement)
            .bind(exports)
            .execute(&mut **transaction)
            .await?;
    }
    sqlx::query(
        "UPDATE chatgpt_archive.assets a SET observed_in =
           (SELECT o.export_id FROM chatgpt_archive.export_entity_observations o
            WHERE o.entity_kind = 'asset' AND o.entity_id = a.id
              AND NOT (o.export_id = ANY($1)) ORDER BY o.export_id LIMIT 1)
         WHERE a.observed_in = ANY($1)",
    )
    .bind(exports)
    .execute(&mut **transaction)
    .await?;
    // An export that only names a file is no evidence for its bytes.
    sqlx::query(
        "UPDATE chatgpt_archive.assets a
         SET blob_ref = NULL, sha256_hex = NULL, byte_length = NULL, locally_backed_up = FALSE
         WHERE a.sha256_hex IS NOT NULL
           AND a.account_id IN (SELECT account_id FROM chatgpt_archive.exports
                                WHERE id = ANY($1))
           AND NOT EXISTS (SELECT 1 FROM chatgpt_archive.export_entity_observations o
                           WHERE o.entity_kind = 'asset' AND o.entity_id = a.id
                             AND o.content_digest = a.sha256_hex
                             AND NOT (o.export_id = ANY($1)))",
    )
    .bind(exports)
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

/// Re-decides every blob item against the rows that remain once the scope is gone.
///
/// An item is `retain_shared` when any remaining export, extracted artifact, asset or
/// content part still references the blob, and `erase` otherwise. The plan only
/// predicted this; after the rows are deleted it is a fact.
async fn recompute_blob_sharing(
    transaction: &mut Tx<'_>,
    request_id: Uuid,
) -> Result<(), PrivacyDeletionError> {
    let items: Vec<(i32, serde_json::Value)> = sqlx::query_as(
        "SELECT ordinal, blob_ref FROM chatgpt_archive.privacy_deletion_items
         WHERE request_id = $1 AND blob_ref IS NOT NULL ORDER BY ordinal",
    )
    .bind(request_id)
    .fetch_all(&mut **transaction)
    .await?;
    let mut references = Vec::with_capacity(items.len());
    for (ordinal, blob_ref) in items {
        references.push((ordinal, serde_json::from_value::<BlobRef>(blob_ref)?));
    }
    let digests: Vec<&str> = references
        .iter()
        .map(|(_, blob)| blob.digest.hex.as_str())
        .collect();
    let named = referenced_among(transaction, &digests).await?;
    for (ordinal, blob) in &references {
        let (action, state) = if named.contains(blob.digest.hex.as_str()) {
            ("retain_shared", "retained")
        } else {
            ("erase", "planned")
        };
        sqlx::query(
            "UPDATE chatgpt_archive.privacy_deletion_items SET action = $3, state = $4
             WHERE request_id = $1 AND ordinal = $2 AND state <> 'purged'",
        )
        .bind(request_id)
        .bind(ordinal)
        .bind(action)
        .bind(state)
        .execute(&mut **transaction)
        .await?;
    }
    Ok(())
}

/// A tombstone subject of the request and the owners the ledger holds for it.
struct Announcement {
    /// The inventory subject, `<kind>:<id>`.
    subject: String,
    kind: SubjectKind,
    subject_id: Uuid,
    /// Each owner the subject was announced under, with the archive it was announced under.
    owners: Vec<(TenantRef, Uuid)>,
}

/// Reads, for every tombstone subject of the request, the owners the announced-subject ledger
/// holds. A subject that was never announced has none.
async fn read_announcements(
    transaction: &mut Tx<'_>,
    tenant_id: Uuid,
    request_id: Uuid,
) -> Result<Vec<Announcement>, PrivacyDeletionError> {
    let subjects: Vec<String> = sqlx::query_scalar(
        "SELECT opaque_id FROM chatgpt_archive.privacy_deletion_items
         WHERE request_id = $1 AND category = 'downstream_tombstone'
         ORDER BY opaque_id",
    )
    .bind(request_id)
    .fetch_all(&mut **transaction)
    .await?;
    let mut announcements = Vec::with_capacity(subjects.len());
    for subject in subjects {
        let (kind, subject_id) = SubjectKind::parse_inventory_subject(&subject)
            .ok_or(PrivacyDeletionError::InvalidInventory)?;
        let owners =
            announced_subjects::owners_of(transaction, tenant_id, kind, subject_id).await?;
        announcements.push(Announcement {
            subject,
            kind,
            subject_id,
            owners,
        });
    }
    Ok(announcements)
}

/// Queues one tombstone envelope per downstream subject and owner, in the same transaction as
/// the row removal.
///
/// The owners of a subject are the ones the announced-subject ledger held for it: the Platform
/// users it was told to Knowledge under (XR-021 CONTRACTS.md R5-06). A subject announced under two
/// users gets two tombstones, each addressed to its own user and naming the archive it was
/// announced under. A subject that was never announced has nothing for Knowledge to retract, so
/// its item finishes without a row and without a gap. The ledger rows of a tombstoned subject go
/// with it.
async fn insert_tombstones(
    transaction: &mut Tx<'_>,
    durable: &DurableRequest,
    request_id: Uuid,
    announcements: &[Announcement],
    evidence_ref: &BlobRef,
    observed_at: WireTimestamp,
) -> Result<(), PrivacyDeletionError> {
    let correlation = durable
        .correlation_id
        .map(|id| CorrelationId(id).as_entity_ref());
    for announcement in announcements {
        let Announcement {
            subject,
            kind,
            subject_id,
            owners,
        } = announcement;
        for (owner, archive_id) in owners {
            let payload: AiArchiveTombstone = serde_json::from_value(serde_json::json!({
                "ai_archive_id": archive_id,
                "provider": "chatgpt",
                "owner": owner,
                "subject": tombstone_subject(*kind, *subject_id),
                "reason": "user_requested",
                "evidence_ref": evidence_ref,
                "observed_at": observed_at,
            }))?;
            let mut event = NormalizedArchiveEvent::tombstoned(&payload)?;
            if let Some(correlation) = correlation.clone() {
                event = event.with_correlation(correlation);
            }
            let placement = OutboxPlacement {
                account_id: Some(durable.tenant_id),
                export_id: None,
                deduplication_key: Some(format!("privacy-delete:{request_id}:{subject}:{owner}")),
            };
            crate::Database::enqueue_normalized_event(transaction, &event, &placement).await?;
        }
        announced_subjects::forget(transaction, durable.tenant_id, *kind, *subject_id).await?;
        mark_tombstone_finalized(transaction, request_id, subject).await?;
    }
    Ok(())
}

async fn mark_tombstone_finalized(
    transaction: &mut Tx<'_>,
    request_id: Uuid,
    subject: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE chatgpt_archive.privacy_deletion_items SET state = 'finalized', error_code = NULL
         WHERE request_id = $1 AND category = 'downstream_tombstone' AND opaque_id = $2",
    )
    .bind(request_id)
    .bind(subject)
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

/// The contract subject a tombstone of `kind` names.
fn tombstone_subject(kind: SubjectKind, id: Uuid) -> serde_json::Value {
    match kind {
        SubjectKind::Archive => serde_json::json!({"subject_kind": "archive"}),
        SubjectKind::Conversation => {
            serde_json::json!({"subject_kind": "conversation", "ai_conversation_id": id})
        }
        SubjectKind::Project => {
            serde_json::json!({"subject_kind": "project", "ai_project_id": id})
        }
    }
}

async fn delete_uuid_category(
    transaction: &mut Tx<'_>,
    request_id: Uuid,
    category: &str,
    query: &'static str,
) -> Result<(), PrivacyDeletionError> {
    let ids = item_ids(transaction, request_id, category, "remove").await?;
    sqlx::query(query)
        .bind(ids)
        .execute(&mut **transaction)
        .await?;
    Ok(())
}

/// The identities of one inventory category with one planned action.
async fn item_ids(
    transaction: &mut Tx<'_>,
    request_id: Uuid,
    category: &str,
    action: &str,
) -> Result<Vec<Uuid>, PrivacyDeletionError> {
    let values: Vec<String> = sqlx::query_scalar(
        "SELECT opaque_id FROM chatgpt_archive.privacy_deletion_items
         WHERE request_id = $1 AND category = $2 AND action = $3 ORDER BY opaque_id",
    )
    .bind(request_id)
    .bind(category)
    .bind(action)
    .fetch_all(&mut **transaction)
    .await?;
    values
        .into_iter()
        .map(|value| Uuid::parse_str(&value).map_err(|_| PrivacyDeletionError::InvalidInventory))
        .collect()
}

/// The numeric identities of one inventory category that are planned for removal.
async fn i64_item_ids(
    transaction: &mut Tx<'_>,
    request_id: Uuid,
    category: &str,
) -> Result<Vec<i64>, PrivacyDeletionError> {
    let values: Vec<String> = sqlx::query_scalar(
        "SELECT opaque_id FROM chatgpt_archive.privacy_deletion_items
         WHERE request_id = $1 AND category = $2 AND action = 'remove' ORDER BY opaque_id",
    )
    .bind(request_id)
    .bind(category)
    .fetch_all(&mut **transaction)
    .await?;
    values
        .into_iter()
        .map(|value| {
            value
                .parse::<i64>()
                .map_err(|_| PrivacyDeletionError::InvalidInventory)
        })
        .collect()
}

/// The survivors of this deletion: retained records whose latest fact names an archive it deletes.
async fn find_survivors(
    transaction: &mut Tx<'_>,
    request_id: Uuid,
    account_id: Uuid,
) -> Result<Survivors, PrivacyDeletionError> {
    let exports = item_ids(transaction, request_id, "export", "remove").await?;
    let archives: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT ai_archive_id FROM chatgpt_archive.exports WHERE id = ANY($1)",
    )
    .bind(&exports)
    .fetch_all(&mut **transaction)
    .await?;
    Ok(find_survivors_in(transaction, request_id, account_id, &archives).await?)
}
