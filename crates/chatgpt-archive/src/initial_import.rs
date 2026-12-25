//! Restart-safe initial import execution and terminal operation correlation.

use std::sync::Arc;

use bytes::Bytes;

use ratatoskr_ai_archive_contracts::AiGap;
use ratatoskr_identifiers::BlobRef;
use sqlx::PgPool;
use uuid::Uuid;

use crate::contract_projection::{FactScope, HeadPolicy, project_import_facts};
use crate::normalized_persist::{ExportScope, persist_records};
use crate::operation_cancel::{is_abandoned, restart_cancelled, settle_next};
use crate::owner::OwnerResolver;
use crate::privacy_deletion::service::lock_tenant;
use crate::receipt::report::ImportSummary;
use crate::reparse::{
    ReparseError, ReparsePlan, compare, current_projection, persist_artifacts, read_artifacts,
};
use crate::{
    AcquisitionMode, ArchiveInspector, ArchiveInventory, ArchiveLimits, BlobStore,
    ParserExecutionError, ParserExecutionInput, ParserId, ParserRegistry,
};

mod gaps;
mod report;
mod stream;

use gaps::{import_gaps, import_summary};
pub(crate) use report::report_cancelled;
use report::{
    enqueue_failed_reports, enqueue_operation_reports, enqueue_operation_reports_in,
    load_import_summary, lock_unreported,
};

/// One received archive and the run that imports it.
#[derive(Debug)]
struct Pending {
    run: Uuid,
    export: Uuid,
    archive: Uuid,
    tenant: Uuid,
}

/// What a finished import says about itself.
#[derive(Debug)]
struct Outcome<'a> {
    parser: &'a ParserId,
    schema_id: &'a str,
    summary: ImportSummary,
    counts: serde_json::Value,
    gaps: Vec<AiGap>,
    missing_assets: u64,
    unknown_records: u64,
}

/// Restart-safe executor for raw archives whose receipt transaction reached `stored`.
#[derive(Debug, Clone)]
pub struct InitialImportWorker {
    pool: PgPool,
    blobs: BlobStore,
    registry: Arc<ParserRegistry>,
    limits: ArchiveLimits,
    owners: OwnerResolver,
    max_event_bytes: u64,
}

impl InitialImportWorker {
    /// Creates a worker over process-owned durable dependencies.
    #[must_use]
    pub fn new(
        pool: PgPool,
        blobs: BlobStore,
        registry: Arc<ParserRegistry>,
        limits: ArchiveLimits,
    ) -> Self {
        Self {
            pool,
            blobs,
            registry,
            limits,
            owners: OwnerResolver::default(),
            max_event_bytes: crate::config::DEFAULT_MAX_EVENT_BYTES,
        }
    }

    /// Binds archive accounts to the Platform users that own their facts.
    ///
    /// `platform_accounts` pairs each Platform user with the external reference of
    /// the account that user's archives arrive under. An account that appears in no
    /// pair imports normally but emits no `ai_archive.*` fact.
    #[must_use]
    pub fn with_platform_users(mut self, platform_accounts: Vec<(Uuid, String)>) -> Self {
        self.owners = OwnerResolver::new(platform_accounts);
        self
    }

    /// Sets the largest serialized `ai_archive.*` envelope this worker enqueues.
    ///
    /// A fact above the limit is not enqueued and the import says so (XR-021 CONTRACTS.md R2-04
    /// rule 4). The default is [`crate::config::DEFAULT_MAX_EVENT_BYTES`].
    #[must_use]
    pub fn with_max_event_bytes(mut self, max_event_bytes: u64) -> Self {
        self.max_event_bytes = max_event_bytes;
        self
    }

    /// Processes at most one durable import or one late operation correlation.
    ///
    /// The selector includes every non-terminal post-storage state, so a
    /// process crash never makes the item ineligible for startup recovery.
    ///
    /// # Errors
    ///
    /// Returns [`ReparseError`] when durable evidence, parsing, or persistence fails.
    pub async fn process_pending_once(&self) -> Result<usize, ReparseError> {
        if settle_next(&self.pool, &self.owners).await? || restart_cancelled(&self.pool).await? {
            return Ok(1);
        }
        let row: Option<(Uuid, Uuid, Uuid, Uuid, serde_json::Value, String, String)> =
            sqlx::query_as(
                "SELECT r.id, e.id, e.ai_archive_id, e.account_id, e.blob_ref,
                        e.acquisition_mode, r.state
                 FROM chatgpt_archive.import_runs r
                 JOIN chatgpt_archive.exports e ON e.id = r.export_id
                 WHERE (r.state IN ('stored', 'inspected', 'parsed', 'reconciled')
                        AND (r.next_attempt_at IS NULL OR r.next_attempt_at <= now()))
                    OR (r.state IN ('completed', 'partial', 'failed') AND EXISTS (
                        SELECT 1 FROM chatgpt_archive.platform_operation_imports p
                        WHERE p.import_run_id = r.id AND p.reported_at IS NULL))
                 ORDER BY COALESCE(r.next_attempt_at, r.started_at), r.id
                 LIMIT 1",
            )
            .fetch_optional(&self.pool)
            .await?;
        let Some((run_id, export_id, archive_id, tenant_id, raw_json, mode, state)) = row else {
            return Ok(0);
        };

        if state == "failed" {
            // A duplicate upload bound its operation to a run that already failed for good: the
            // operation owes the same failed report (XR-021 CONTRACTS.md R3-04 rule 2).
            let mut tx = self.pool.begin().await?;
            lock_tenant(&mut tx, tenant_id).await?;
            enqueue_failed_reports(&mut tx, run_id, export_id, tenant_id).await?;
            tx.commit().await?;
            return Ok(1);
        }
        if matches!(state.as_str(), "completed" | "partial") {
            let summary = load_import_summary(&self.pool, run_id).await?;
            enqueue_operation_reports(
                &self.pool, run_id, export_id, archive_id, tenant_id, summary,
            )
            .await?;
            return Ok(1);
        }

        let pending = Pending {
            run: run_id,
            export: export_id,
            archive: archive_id,
            tenant: tenant_id,
        };
        claim_attempt(&self.pool, run_id).await?;
        match self.import(&pending, raw_json, &mode).await {
            Ok(()) => Ok(1),
            Err(error) if is_permanent_import_error(&error) => {
                mark_permanent_failure(&self.pool, run_id, export_id, tenant_id, &error).await?;
                Ok(1)
            }
            Err(error) => {
                tracing::warn!(
                    class = failure_class(&error),
                    run_id = %run_id,
                    "an import attempt failed and will be repeated"
                );
                Err(error)
            }
        }
    }

    /// Imports one archive with the parser that its structure selects.
    async fn import(
        &self,
        pending: &Pending,
        raw_json: serde_json::Value,
        mode: &str,
    ) -> Result<(), ReparseError> {
        let raw: BlobRef = serde_json::from_value(raw_json)?;
        let acquisition = AcquisitionMode::parse(mode).ok_or(ReparseError::Conflict)?;
        let inventory = ArchiveInspector::new(self.blobs.clone(), self.limits.clone())
            .inspect(&raw)
            .await?;
        let selected = match self.registry.select(&inventory, acquisition) {
            crate::ParserSelection::Selected(selected) => selected,
            crate::ParserSelection::Unsupported | crate::ParserSelection::Ambiguous(_) => {
                return Err(ReparseError::Conflict);
            }
        };
        if crate::chatgpt_export::is_parser(&selected) {
            return self.import_stream(pending, &raw, &selected).await;
        }
        let (plan, stored_artifacts) = self
            .build_initial_plan(pending, raw, inventory, acquisition, selected)
            .await?;
        self.persist_initial_plan(pending, &plan, &stored_artifacts)
            .await
    }

    async fn build_initial_plan(
        &self,
        pending: &Pending,
        raw: BlobRef,
        inventory: ArchiveInventory,
        acquisition: AcquisitionMode,
        selected: ParserId,
    ) -> Result<(ReparsePlan, Vec<BlobRef>), ReparseError> {
        let parser = self
            .registry
            .find_exact(&selected, &inventory, acquisition)
            .ok_or(ReparseError::Conflict)?;
        let artifacts = read_artifacts(&self.blobs, &raw, &inventory).await?;
        let parsed = parser
            .execute(ParserExecutionInput {
                inventory: &inventory,
                artifacts: &artifacts,
                raw_archive: &raw,
                blobs: &self.blobs,
            })
            .await?;
        if parsed.parser != selected {
            return Err(ReparseError::Conflict);
        }

        let mut stored_artifacts = Vec::new();
        for artifact in &artifacts {
            stored_artifacts.push(
                self.blobs
                    .store(
                        "application/octet-stream",
                        futures_util::stream::iter([Ok::<Bytes, std::io::Error>(
                            artifact.bytes.clone(),
                        )]),
                    )
                    .await?,
            );
        }
        let current = current_projection(&self.pool, pending.export).await?;
        let report = compare(
            pending.archive,
            selected,
            raw.digest.hex.as_str().to_owned(),
            &current,
            &parsed,
        );
        Ok((
            ReparsePlan {
                report,
                registry_fingerprint: String::new(),
                input_projection_fingerprint: String::new(),
                tenant_id: pending.tenant,
                export_id: pending.export,
                raw_ref: raw,
                inventory,
                artifacts,
                parsed,
            },
            stored_artifacts,
        ))
    }

    async fn persist_initial_plan(
        &self,
        pending: &Pending,
        plan: &ReparsePlan,
        stored_artifacts: &[BlobRef],
    ) -> Result<(), ReparseError> {
        let gaps = import_gaps(&plan.parsed)?;
        let summary = import_summary(&plan.parsed, gaps.len());
        let Some(mut tx) = self.begin(pending).await? else {
            return Ok(());
        };
        persist_artifacts(&mut tx, &self.blobs, plan, stored_artifacts).await?;
        persist_records(
            &mut tx,
            &ExportScope {
                account_id: plan.tenant_id,
                export_id: plan.export_id,
                parser: &plan.parsed.parser,
            },
            &plan.parsed,
        )
        .await?;
        let missing_assets = plan
            .parsed
            .assets
            .iter()
            .filter(|asset| asset.blob.is_none())
            .count();
        let finished = self
            .finish(
                tx,
                pending,
                Outcome {
                    parser: &plan.parsed.parser,
                    schema_id: &plan.parsed.schema_id,
                    counts: serde_json::json!({
                        "conversations": summary.conversation_count,
                        "messages": summary.message_count,
                        "assets": summary.asset_count,
                        "gaps": summary.gap_count,
                    }),
                    summary,
                    gaps,
                    missing_assets: u64::try_from(missing_assets).unwrap_or(u64::MAX),
                    unknown_records: u64::try_from(plan.parsed.raw_records.len())
                        .unwrap_or(u64::MAX),
                },
            )
            .await?;
        if !finished {
            self.discard(stored_artifacts).await?;
        }
        Ok(())
    }

    /// Whether every operation that waits for this import was cancelled.
    async fn is_abandoned(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        pending: &Pending,
    ) -> Result<bool, sqlx::Error> {
        let owner = self.owners.owner_of_account(tx, pending.tenant).await?;
        let owner = owner.map(|owner| owner.to_string());
        is_abandoned(tx, pending.run, owner.as_deref()).await
    }

    /// Erases what a stopped import stored, unless a row names it, and ends the cancelled run.
    async fn discard(&self, stored: &[BlobRef]) -> Result<(), ReparseError> {
        crate::blob_protocol::erase_unreferenced(&self.pool, &self.blobs, stored).await?;
        while settle_next(&self.pool, &self.owners).await? {}
        tracing::info!("a cancelled import was stopped");
        Ok(())
    }

    /// Opens the transaction of an import, or answers `None` when the run has ended.
    async fn begin(
        &self,
        pending: &Pending,
    ) -> Result<Option<sqlx::Transaction<'static, sqlx::Postgres>>, ReparseError> {
        let mut tx = self.pool.begin().await?;
        lock_tenant(&mut tx, pending.tenant).await?;
        let state: String = sqlx::query_scalar(
            "SELECT state FROM chatgpt_archive.import_runs WHERE id = $1 FOR UPDATE",
        )
        .bind(pending.run)
        .fetch_one(&mut *tx)
        .await?;
        let ended = matches!(
            state.as_str(),
            "completed" | "partial" | "failed" | "cancelled"
        );
        Ok((!ended).then_some(tx))
    }

    /// Writes the report, the terminal state, the facts and the operation reports, and commits.
    ///
    /// Facts first, in the transaction that persisted the rows they are read from: by the time
    /// Platform sees the operation finish, they are already queued.
    ///
    /// Returns `false` when the last operation was cancelled meanwhile: nothing is committed then.
    async fn finish(
        &self,
        mut tx: sqlx::Transaction<'static, sqlx::Postgres>,
        pending: &Pending,
        outcome: Outcome<'_>,
    ) -> Result<bool, ReparseError> {
        let complete = outcome.gaps.is_empty();
        sqlx::query(
            "INSERT INTO chatgpt_archive.completeness_reports
             (id, import_run_id, status, counts, warnings, gaps, missing_assets,
              unknown_variants)
             VALUES ($1, $2, $3, $4, '[]'::jsonb, $5, $6, $7)
             ON CONFLICT (import_run_id) DO NOTHING",
        )
        .bind(Uuid::now_v7())
        .bind(pending.run)
        .bind(if complete {
            "complete"
        } else {
            "structurally_partial"
        })
        .bind(outcome.counts)
        .bind(serde_json::to_value(&outcome.gaps)?)
        .bind(i32::try_from(outcome.missing_assets).unwrap_or(i32::MAX))
        .bind(i32::try_from(outcome.unknown_records).unwrap_or(i32::MAX))
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE chatgpt_archive.import_runs
             SET state = $2, parser_name = $3, parser_version = $4, schema_id = $5,
                 finished_at = now() WHERE id = $1",
        )
        .bind(pending.run)
        .bind(if complete { "completed" } else { "partial" })
        .bind(&outcome.parser.name)
        .bind(&outcome.parser.version)
        .bind(outcome.schema_id)
        .execute(&mut *tx)
        .await?;
        let projected = project_import_facts(
            &mut tx,
            &self.owners,
            &FactScope {
                archive_id: pending.archive,
                export_id: pending.export,
                account_id: pending.tenant,
                parser: outcome.parser,
                head: HeadPolicy::Always,
                max_event_bytes: self.max_event_bytes,
            },
        )
        .await?;
        // The terminal report is built in this transaction, from this projection, so a fact that
        // was left out is reported with the import and never silently lost. The count is also
        // stored with the completeness report for a late Platform correlation.
        sqlx::query(
            "UPDATE chatgpt_archive.completeness_reports
             SET counts = counts || jsonb_build_object('facts_too_large', $2::bigint)
             WHERE import_run_id = $1",
        )
        .bind(pending.run)
        .bind(i64::from(projected.too_large))
        .execute(&mut *tx)
        .await?;
        // A cancel that comes after this lock waits for the commit and finds its operation
        // reported. One that came before is found here, because the reports mark the operations and
        // the check reads only unmarked ones.
        let _waiting = lock_unreported(&mut tx, pending.run).await?;
        if self.is_abandoned(&mut tx, pending).await? {
            tx.rollback().await?;
            return Ok(false);
        }
        enqueue_operation_reports_in(
            &mut tx,
            pending.run,
            pending.export,
            pending.archive,
            pending.tenant,
            ImportSummary {
                facts_too_large: projected.too_large,
                ..outcome.summary
            },
        )
        .await?;
        tx.commit().await?;
        Ok(true)
    }
}

/// Counts an attempt before it starts, so that a run which ends the process goes behind the
/// others too. The first repetition may start at once. Then the wait starts at 5 seconds and
/// doubles, up to 5 minutes.
async fn claim_attempt(pool: &PgPool, run_id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE chatgpt_archive.import_runs
         SET attempt_count = attempt_count + 1,
             next_attempt_at = now() + CASE WHEN attempt_count = 0 THEN interval '0'
                 ELSE least(interval '5 seconds' * power(2, least(attempt_count, 10) - 1),
                            interval '5 minutes') END
         WHERE id = $1",
    )
    .bind(run_id)
    .execute(pool)
    .await?;
    Ok(())
}

const fn is_permanent_import_error(error: &ReparseError) -> bool {
    matches!(
        error,
        ReparseError::Conflict
            | ReparseError::Intake(_)
            | ReparseError::Parser(ParserExecutionError::Failed)
            | ReparseError::Encode(_)
            | ReparseError::Report(_)
            | ReparseError::Blob(
                crate::BlobStoreError::Missing | crate::BlobStoreError::InvalidMediaType
            )
    )
}

/// The closed log class of an import failure (XR-021 CONTRACTS.md R3-07 rule 2).
const fn failure_class(error: &ReparseError) -> &'static str {
    match error {
        ReparseError::Blob(
            crate::BlobStoreError::Unavailable(_) | crate::BlobStoreError::Stream(_),
        )
        | ReparseError::BlobUnavailable => "blob_unavailable",
        ReparseError::Intake(_) | ReparseError::Blob(_) => "archive_invalid",
        ReparseError::Conflict => "reparse_conflict",
        ReparseError::Store(_) => "database_failed",
        _ => "parse_failed",
    }
}

async fn mark_permanent_failure(
    pool: &PgPool,
    run_id: Uuid,
    export_id: Uuid,
    tenant_id: Uuid,
    error: &ReparseError,
) -> Result<(), ReparseError> {
    let mut tx = pool.begin().await?;
    lock_tenant(&mut tx, tenant_id).await?;
    let marked = sqlx::query(
        "UPDATE chatgpt_archive.import_runs
         SET state = 'failed', finished_at = now()
         WHERE id = $1 AND state NOT IN ('completed', 'partial', 'failed', 'cancelled')",
    )
    .bind(run_id)
    .execute(&mut *tx)
    .await?;
    enqueue_failed_reports(&mut tx, run_id, export_id, tenant_id).await?;
    tx.commit().await?;
    if marked.rows_affected() > 0 {
        // The class and the run id only: never an archive path, name or content.
        tracing::warn!(
            class = failure_class(error),
            run_id = %run_id,
            "import failed permanently"
        );
    }
    Ok(())
}
