//! Verified, deterministic replay of preserved raw archives.

use std::collections::BTreeMap;
use std::io::Read as _;
use std::sync::Arc;

use bytes::Bytes;
use ratatoskr_identifiers::BlobRef;
use serde::{Deserialize, Serialize};
use sha2::Digest as _;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::blob_protocol::erase_unreferenced;
use crate::contract_projection::{FactScope, HeadPolicy, ProjectionError};
use crate::entity_versions::{ASSET, VersionError};
use crate::initial_import::{InitialImportWorker, Reading, coverage_gap};
use crate::normalized_persist::ExportScope;
use crate::parser_registry::compare_versions;
use crate::privacy_deletion::service::lock_tenant;
use crate::{
    AcquisitionMode, ArchiveInspector, ArchiveInventory, ArchiveLimits, BlobStore, EntryKind,
    ParserArtifactEvidence, ParserExecutionError, ParserId, ParserRegistry,
};

type Tx<'a> = Transaction<'a, Postgres>;

/// Classification of one normalized subject comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReparseChangeKind {
    /// Newly evidenced subject.
    Added,
    /// Existing subject with a different normalized digest.
    Changed,
    /// Existing subject with an identical normalized digest.
    Unchanged,
    /// Existing subject omitted by the newer parser and retained.
    ProposedRemoval,
}

impl ReparseChangeKind {
    const fn is_new(self) -> bool {
        matches!(self, Self::Added | Self::Changed)
    }
}

/// One deterministic subject-level comparison entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReparseChange {
    /// Normalized subject class.
    pub subject_kind: String,
    /// Stable provider identity within this private operator report.
    pub subject_id: String,
    /// Comparison result.
    pub kind: ReparseChangeKind,
}

/// Content-free coverage or validation warning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReparseWarning {
    /// Stable machine-readable warning code.
    pub code: String,
    /// Related subject identity when available.
    pub subject_id: Option<String>,
}

/// Stable JSON report shared by dry-run and immediate apply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReparseReport {
    /// Selected archive identity.
    pub archive_id: Uuid,
    /// Exact target parser.
    pub target_parser: ParserId,
    /// Immutable raw archive digest.
    pub raw_digest: String,
    /// Sorted subject comparisons.
    pub changes: Vec<ReparseChange>,
    /// Sorted content-free warnings.
    pub warnings: Vec<ReparseWarning>,
    /// Sorted `kind:id` of the records that changed and that facts are about.
    pub event_subjects: Vec<String>,
    /// The completeness of the archive, as this parser reads it.
    pub completeness: String,
}

/// What a reparse would do, bound to what the archive shows now.
#[derive(Debug, Clone)]
pub struct ReparsePlan {
    /// Operator-visible deterministic report.
    pub report: ReparseReport,
    tenant_id: Uuid,
    /// What the export showed when the plan was made.
    projection_fingerprint: String,
}

/// One archive and the newer parser that reads it.
#[derive(Debug)]
struct Selected {
    tenant_id: Uuid,
    archive_id: Uuid,
    export_id: Uuid,
    raw: BlobRef,
    acquisition: AcquisitionMode,
    target: ParserId,
    /// The parser that read the archive last.
    recorded: ParserId,
}

/// One subject that an export presented.
#[derive(Debug)]
struct Observed {
    external_id: String,
    /// The digest of what the export presented. For a file it covers the row too.
    digest: Option<String>,
    /// Whether this transaction read it.
    read_now: bool,
    /// Whether it is a conversation with a message that this transaction did not read.
    omits: bool,
}

/// What an export presented, by kind and local id.
type Observations = BTreeMap<(String, Uuid), Observed>;

/// Reparse planning or application failure without archive content.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ReparseError {
    /// The selected input or parser is unknown, incompatible, stale, or blocked.
    #[error("reparse input is unavailable or incompatible")]
    Conflict,
    /// Owned persistence failed.
    #[error("reparse persistence failed")]
    Store(#[from] sqlx::Error),
    /// Raw evidence failed verification or hostile reinspection.
    #[error("reparse raw evidence failed inspection")]
    Intake(#[from] crate::ArchiveIntakeError),
    /// The exact compiled parser failed without exposing content.
    #[error("reparse parser execution failed")]
    Parser(#[from] ParserExecutionError),
    /// A durable report or reference could not be encoded.
    #[error("reparse evidence encoding failed")]
    Encode(#[from] serde_json::Error),
    /// Extracted evidence could not be stored for apply.
    #[error("reparse artifact storage failed")]
    Blob(#[from] crate::BlobStoreError),
    /// A terminal Platform operation result could not be constructed.
    #[error("import result construction failed")]
    Report(#[from] crate::receipt::RepositoryError),
    /// The archive facts of the persisted rows could not be projected.
    #[error("archive fact projection failed")]
    Projection(#[from] ProjectionError),
    /// An extracted artifact's blob was erased concurrently and could not be stored again. A
    /// retryable class: nothing was registered (XR-021 CONTRACTS.md R2-07).
    #[error("an extracted artifact's blob is missing and could not be restored")]
    BlobUnavailable,
}

impl From<VersionError> for ReparseError {
    fn from(error: VersionError) -> Self {
        match error {
            VersionError::Store(error) => Self::Store(error),
            VersionError::Encode(error) => Self::Encode(error),
        }
    }
}

impl From<crate::blob_protocol::RegistrationError> for ReparseError {
    fn from(error: crate::blob_protocol::RegistrationError) -> Self {
        match error {
            crate::blob_protocol::RegistrationError::Database(error) => Self::Store(error),
            crate::blob_protocol::RegistrationError::Unavailable => Self::BlobUnavailable,
        }
    }
}

/// Plans and applies exact parser replay over one retained raw archive.
///
/// It reads and stores with the functions of the import, so the archive ends as a new import with
/// the target parser would leave it.
#[derive(Debug, Clone)]
pub struct ReparseEngine {
    worker: InitialImportWorker,
}

impl ReparseEngine {
    /// Creates an engine from process-owned storage and compiled parsers.
    #[must_use]
    pub fn new(
        pool: PgPool,
        blobs: BlobStore,
        registry: Arc<ParserRegistry>,
        limits: ArchiveLimits,
    ) -> Self {
        Self {
            worker: InitialImportWorker::new(pool, blobs, registry, limits),
        }
    }

    /// Binds archive accounts to the Platform users that own their facts.
    ///
    /// An account that appears in no `(Platform user, account external reference)`
    /// pair is reparsed normally but emits no `ai_archive.*` fact.
    #[must_use]
    pub fn with_platform_users(mut self, platform_accounts: Vec<(Uuid, String)>) -> Self {
        self.worker = self.worker.with_platform_users(platform_accounts);
        self
    }

    /// Sets the largest serialized `ai_archive.*` envelope this worker enqueues.
    ///
    /// A fact above the limit is not enqueued (XR-021 CONTRACTS.md R2-04 rule 4). The default is
    /// [`crate::config::DEFAULT_MAX_EVENT_BYTES`].
    #[must_use]
    pub fn with_max_event_bytes(mut self, max_event_bytes: u64) -> Self {
        self.worker = self.worker.with_max_event_bytes(max_event_bytes);
        self
    }

    /// Does the whole reparse in a transaction that is rolled back, and reports what it did.
    ///
    /// # Errors
    ///
    /// Returns [`ReparseError`] when evidence or exact parser selection fails.
    pub async fn plan(
        &self,
        tenant_id: Uuid,
        archive_id: Uuid,
        target_parser: ParserId,
    ) -> Result<ReparsePlan, ReparseError> {
        let (report, projection_fingerprint) = self
            .run(tenant_id, archive_id, &target_parser, None)
            .await?;
        Ok(ReparsePlan {
            report,
            tenant_id,
            projection_fingerprint,
        })
    }

    /// Applies a plan in one transaction, or returns the report of the first apply.
    ///
    /// # Errors
    ///
    /// Returns [`ReparseError`] when the archive shows something else than when it was planned, or
    /// persistence fails.
    pub async fn apply(&self, plan: &ReparsePlan) -> Result<ReparseReport, ReparseError> {
        let (report, _) = self
            .run(
                plan.tenant_id,
                plan.report.archive_id,
                &plan.report.target_parser,
                Some(&plan.projection_fingerprint),
            )
            .await?;
        Ok(report)
    }

    /// Reads the archive again and stores what the target parser reads. It commits only when the
    /// export still shows what `planned` is the fingerprint of. Returns the report and the
    /// fingerprint of what the export showed before.
    async fn run(
        &self,
        tenant_id: Uuid,
        archive_id: Uuid,
        target: &ParserId,
        planned: Option<&str>,
    ) -> Result<(ReparseReport, String), ReparseError> {
        let selected = self.select(tenant_id, archive_id, target).await?;
        if selected.recorded == selected.target {
            // A reparse with this parser came first, and its report is the answer.
            let report = prior_report(self.pool(), &selected).await?;
            return Ok((report.ok_or(ReparseError::Conflict)?, String::new()));
        }
        if selected.recorded.name != target.name
            || compare_versions(&target.version, &selected.recorded.version).is_le()
        {
            return Err(ReparseError::Conflict);
        }
        let blobs = &self.worker.blobs;
        blobs.verify(&selected.raw).await?;
        let inventory = ArchiveInspector::new(blobs.clone(), self.worker.limits.clone())
            .inspect(&selected.raw)
            .await?;
        let compatible = self
            .worker
            .registry
            .compatible_versions(&inventory, selected.acquisition);
        if !compatible.contains(target) {
            return Err(ReparseError::Conflict);
        }
        let mut stored = Vec::new();
        let result = self
            .read_again(&selected, &inventory, &compatible, planned, &mut stored)
            .await;
        if result.is_err() || planned.is_none() {
            erase_unreferenced(self.pool(), blobs, &stored).await?;
        }
        result
    }

    async fn select(
        &self,
        tenant_id: Uuid,
        archive_id: Uuid,
        target: &ParserId,
    ) -> Result<Selected, ReparseError> {
        let row: Option<(Uuid, serde_json::Value, String, String, String)> = sqlx::query_as(
            "SELECT e.id, e.blob_ref, e.acquisition_mode, r.parser_name, r.parser_version
             FROM chatgpt_archive.exports e
             JOIN chatgpt_archive.import_runs r ON r.export_id = e.id
             WHERE e.account_id = $1 AND e.ai_archive_id = $2
               AND NOT EXISTS (SELECT 1 FROM chatgpt_archive.privacy_deletion_requests d
                               WHERE d.tenant_id = $1 AND d.status <> 'completed')
               AND r.state IN ('completed', 'partial')
               AND r.parser_name IS NOT NULL AND r.parser_version IS NOT NULL
             ORDER BY r.started_at DESC, r.id DESC LIMIT 1",
        )
        .bind(tenant_id)
        .bind(archive_id)
        .fetch_optional(self.pool())
        .await?;
        let (export_id, raw, mode, name, version) = row.ok_or(ReparseError::Conflict)?;
        Ok(Selected {
            tenant_id,
            archive_id,
            export_id,
            raw: serde_json::from_value(raw)?,
            acquisition: AcquisitionMode::parse(&mode).ok_or(ReparseError::Conflict)?,
            target: target.clone(),
            recorded: ParserId { name, version },
        })
    }

    /// The part of [`Self::run`] that can store blobs: it adds each one to `stored`.
    async fn read_again(
        &self,
        selected: &Selected,
        inventory: &ArchiveInventory,
        compatible: &[ParserId],
        planned: Option<&str>,
        stored: &mut Vec<BlobRef>,
    ) -> Result<(ReparseReport, String), ReparseError> {
        let evidence = self
            .worker
            .prepare(
                &selected.raw,
                inventory,
                selected.acquisition,
                &selected.target,
                stored,
            )
            .await?;
        let mut tx = self.pool().begin().await?;
        lock_tenant(&mut tx, selected.tenant_id).await?;
        let before = observations(&mut tx, selected.export_id).await?;
        let fingerprint = projection_fingerprint(&before)?;
        if privacy_blocked(&mut tx, selected.tenant_id).await?
            || !still_recorded(&mut tx, selected).await?
            || planned.is_some_and(|planned| planned != fingerprint)
        {
            return Err(ReparseError::Conflict);
        }
        let scope = ExportScope {
            account_id: selected.tenant_id,
            export_id: selected.export_id,
            parser: &selected.target,
        };
        let mut reading = self
            .worker
            .store_evidence(&mut tx, &scope, evidence, None, stored)
            .await?
            .ok_or(ReparseError::Conflict)?;
        let after = observations(&mut tx, selected.export_id).await?;
        let mut report = compare(selected, &before, &after);
        let omitted = u64::try_from(report.warnings.len()).unwrap_or(u64::MAX);
        if let Some(gap) = coverage_gap(omitted)? {
            reading.add_gap(gap);
        }
        reading.status().clone_into(&mut report.completeness);
        if planned.is_none() {
            tx.rollback().await?;
            return Ok((report, fingerprint));
        }
        self.record(
            &mut tx,
            selected,
            compatible,
            &fingerprint,
            &report,
            &reading,
        )
        .await?;
        tx.commit().await?;
        Ok((report, fingerprint))
    }

    /// Writes the runs, the completeness report and the facts of an apply.
    async fn record(
        &self,
        tx: &mut Tx<'_>,
        selected: &Selected,
        compatible: &[ParserId],
        fingerprint: &str,
        report: &ReparseReport,
        reading: &Reading,
    ) -> Result<(), ReparseError> {
        let run_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO chatgpt_archive.import_runs (id, export_id, state)
             VALUES ($1, $2, 'reconciled')",
        )
        .bind(run_id)
        .bind(selected.export_id)
        .execute(&mut **tx)
        .await?;
        InitialImportWorker::record_outcome(tx, run_id, &selected.target, reading).await?;
        let changed = report.changes.iter().any(|change| change.kind.is_new());
        sqlx::query(
            "INSERT INTO chatgpt_archive.reparse_runs
             (id, tenant_id, export_id, parser_name, parser_version, raw_sha256_hex,
              registry_fingerprint, input_projection_fingerprint, status, report, completed_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, now())",
        )
        .bind(Uuid::now_v7())
        .bind(selected.tenant_id)
        .bind(selected.export_id)
        .bind(&selected.target.name)
        .bind(&selected.target.version)
        .bind(&report.raw_digest)
        .bind(digest_json(&compatible)?)
        .bind(fingerprint)
        .bind(if changed { "applied" } else { "unchanged" })
        .bind(serde_json::to_value(report)?)
        .execute(&mut **tx)
        .await?;
        self.worker
            .announce(
                tx,
                run_id,
                &FactScope {
                    archive_id: selected.archive_id,
                    export_id: selected.export_id,
                    account_id: selected.tenant_id,
                    parser: &selected.target,
                    head: HeadPolicy::WithNews,
                    max_event_bytes: self.worker.max_event_bytes,
                },
            )
            .await?;
        Ok(())
    }

    pub(crate) fn pool(&self) -> &PgPool {
        &self.worker.pool
    }
}

/// The report with which the target parser read this archive.
async fn prior_report(
    pool: &PgPool,
    selected: &Selected,
) -> Result<Option<ReparseReport>, ReparseError> {
    let report: Option<serde_json::Value> = sqlx::query_scalar(
        "SELECT report FROM chatgpt_archive.reparse_runs
         WHERE export_id = $1 AND parser_name = $2 AND parser_version = $3
         ORDER BY started_at LIMIT 1",
    )
    .bind(selected.export_id)
    .bind(&selected.target.name)
    .bind(&selected.target.version)
    .fetch_optional(pool)
    .await?;
    Ok(report.map(serde_json::from_value).transpose()?)
}

async fn privacy_blocked(tx: &mut Tx<'_>, tenant_id: Uuid) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM chatgpt_archive.privacy_deletion_requests
         WHERE tenant_id = $1 AND status <> 'completed')",
    )
    .bind(tenant_id)
    .fetch_one(&mut **tx)
    .await
}

/// Whether the export is still there and no other parser read it since it was selected, which was
/// before the lock.
async fn still_recorded(tx: &mut Tx<'_>, selected: &Selected) -> Result<bool, sqlx::Error> {
    let recorded: Option<(String, String)> = sqlx::query_as(
        "SELECT r.parser_name, r.parser_version FROM chatgpt_archive.import_runs r
         WHERE r.export_id = $1 AND r.state IN ('completed', 'partial')
           AND r.parser_name IS NOT NULL AND r.parser_version IS NOT NULL
         ORDER BY r.started_at DESC, r.id DESC LIMIT 1",
    )
    .bind(selected.export_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(recorded.is_some_and(|(name, version)| {
        name == selected.recorded.name && version == selected.recorded.version
    }))
}

/// What the export presented until now, except the messages, whose digest is part of that of their
/// conversation.
async fn observations(tx: &mut Tx<'_>, export_id: Uuid) -> Result<Observations, sqlx::Error> {
    let rows: Vec<(String, Uuid, String, Option<String>, bool, bool)> = sqlx::query_as(
        "SELECT o.entity_kind, o.entity_id, s.external_id,
                CASE WHEN s.row_digest IS NULL THEN o.content_digest
                     ELSE s.row_digest || COALESCE(o.content_digest, '') END,
                o.observed_at = now(),
                o.entity_kind = 'conversation' AND EXISTS (
                  SELECT 1 FROM chatgpt_archive.messages m
                  JOIN chatgpt_archive.export_entity_observations s
                    ON s.export_id = $1 AND s.entity_kind = 'message' AND s.entity_id = m.id
                  WHERE m.conversation_id = o.entity_id AND s.observed_at < now())
         FROM chatgpt_archive.export_entity_observations o
         JOIN (SELECT 'project' AS kind, id, external_id, NULL AS row_digest
               FROM chatgpt_archive.projects
               UNION ALL
               SELECT 'conversation', id, external_id, project_id::text
               FROM chatgpt_archive.conversations
               UNION ALL
               SELECT 'asset', id, external_id,
                      md5(jsonb_build_array(asset_kind, provider_name, media_type, byte_length,
                                            sha256_hex, locally_backed_up)::text)
               FROM chatgpt_archive.assets) s
           ON s.kind = o.entity_kind AND s.id = o.entity_id
         WHERE o.export_id = $1",
    )
    .bind(export_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(kind, id, external_id, digest, read_now, omits)| {
            let observed = Observed {
                external_id,
                digest,
                read_now,
                omits,
            };
            ((kind, id), observed)
        })
        .collect())
}

/// Names what the new reading of an export added, changed and no longer has.
fn compare(selected: &Selected, before: &Observations, after: &Observations) -> ReparseReport {
    let mut changes = Vec::new();
    let mut warnings = Vec::new();
    let mut event_subjects = Vec::new();
    for (subject, now) in after {
        let kind = match before.get(subject) {
            _ if !now.read_now => ReparseChangeKind::ProposedRemoval,
            None => ReparseChangeKind::Added,
            Some(old) if old.digest.is_some() && old.digest == now.digest => {
                ReparseChangeKind::Unchanged
            }
            Some(_) => ReparseChangeKind::Changed,
        };
        let subject_kind = subject.0.clone();
        if kind == ReparseChangeKind::ProposedRemoval || now.omits {
            warnings.push(ReparseWarning {
                code: "coverage_omission".to_owned(),
                subject_id: Some(now.external_id.clone()),
            });
        }
        // No fact is about a file.
        if kind.is_new() && subject_kind != ASSET {
            event_subjects.push(format!("{subject_kind}:{}", now.external_id));
        }
        changes.push(ReparseChange {
            subject_kind,
            subject_id: now.external_id.clone(),
            kind,
        });
    }
    changes.sort_by(|left, right| {
        (&left.subject_kind, &left.subject_id).cmp(&(&right.subject_kind, &right.subject_id))
    });
    warnings.sort_by(|left, right| left.subject_id.cmp(&right.subject_id));
    event_subjects.sort();
    ReparseReport {
        archive_id: selected.archive_id,
        target_parser: selected.target.clone(),
        raw_digest: selected.raw.digest.hex.as_str().to_owned(),
        changes,
        warnings,
        event_subjects,
        completeness: String::new(),
    }
}

fn projection_fingerprint(observations: &Observations) -> Result<String, serde_json::Error> {
    let values: Vec<_> = observations
        .iter()
        .map(|((kind, id), observed)| (kind, id, &observed.digest))
        .collect();
    digest_json(&values)
}

fn digest_json(value: &impl Serialize) -> Result<String, serde_json::Error> {
    Ok(hex::encode(sha2::Sha256::digest(serde_json::to_vec(
        value,
    )?)))
}

pub(crate) async fn read_artifacts(
    blobs: &BlobStore,
    raw: &BlobRef,
    inventory: &ArchiveInventory,
) -> Result<Vec<ParserArtifactEvidence>, ReparseError> {
    let path = blobs.verify(raw).await?;
    let inventory = inventory.clone();
    tokio::task::spawn_blocking(move || {
        let file = std::fs::File::open(path).map_err(|_| ReparseError::Conflict)?;
        let mut archive = zip::ZipArchive::new(file).map_err(|_| ReparseError::Conflict)?;
        let mut artifacts = Vec::new();
        for (index, entry) in inventory.entries.iter().enumerate() {
            if entry.kind == EntryKind::Directory {
                continue;
            }
            let mut zipped = archive
                .by_index(index)
                .map_err(|_| ReparseError::Conflict)?;
            let capacity =
                usize::try_from(entry.decompressed_bytes).map_err(|_| ReparseError::Conflict)?;
            let mut bytes = Vec::with_capacity(capacity);
            zipped
                .read_to_end(&mut bytes)
                .map_err(|_| ReparseError::Conflict)?;
            if bytes.len() != capacity {
                return Err(ReparseError::Conflict);
            }
            artifacts.push(ParserArtifactEvidence {
                path: entry.path.clone(),
                bytes: Bytes::from(bytes),
                quarantined: matches!(entry.kind, EntryKind::Html | EntryKind::Media),
            });
        }
        Ok(artifacts)
    })
    .await
    .map_err(|_| ReparseError::Conflict)?
}
