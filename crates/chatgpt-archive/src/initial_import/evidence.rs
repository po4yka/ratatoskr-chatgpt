//! What an import and a reparse share: reading a verified archive with one parser and storing what
//! the parser reads.
//!
//! Everything goes into the transaction of the caller, so the rows, the completeness report and the
//! facts appear together or not at all.

use std::path::PathBuf;

use bytes::Bytes;
use ratatoskr_ai_archive_contracts::{AiArchiveCompleteness, AiGap};
use ratatoskr_identifiers::BlobRef;
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use super::gaps::{import_gaps, import_summary, stream_gaps};
use super::{InitialImportWorker, Pending};
use crate::blob_protocol::{HeldBytes, Registration, register_blobs, share_erasure_gate};
use crate::chatgpt_export::SCHEMA_ID;
use crate::chatgpt_export::reader::ExportStream;
use crate::contract_projection::{FactContent, FactScope, ProjectionOutcome, project_import_facts};
use crate::export_store::{Stored, store_next};
use crate::normalized_persist::{ExportScope, persist_records};
use crate::receipt::report::ImportSummary;
use crate::reparse::{ReparseError, read_artifacts};
use crate::{
    AcquisitionMode, ArchiveInventory, ParsedConversations, ParserArtifactEvidence,
    ParserExecutionInput, ParserId,
};

type Tx<'a> = Transaction<'a, Postgres>;

/// A verified archive, ready for the transaction that stores it.
#[derive(Debug)]
pub(crate) enum Evidence {
    /// An export that is read one conversation at a time.
    Stream(PathBuf),
    /// An export that a compiled parser has read as a whole.
    Whole(Box<WholeExport>),
}

#[derive(Debug)]
pub(crate) struct WholeExport {
    artifacts: Vec<ParserArtifactEvidence>,
    references: Vec<BlobRef>,
    parsed: ParsedConversations,
}

/// What reading an archive found.
#[derive(Debug)]
pub(crate) struct Reading {
    pub(super) schema_id: String,
    pub(super) summary: ImportSummary,
    counts: serde_json::Value,
    gaps: Vec<AiGap>,
    missing_assets: u64,
    unknown_records: u64,
}

impl Reading {
    /// Adds one more gap, so that the archive is not complete.
    pub(crate) fn add_gap(&mut self, gap: AiGap) {
        self.gaps.push(gap);
        self.summary.completeness = AiArchiveCompleteness::StructurallyPartial;
        self.summary.gap_count = u32::try_from(self.gaps.len()).unwrap_or(u32::MAX);
        if let Some(counts) = self.counts.as_object_mut() {
            counts.insert("gaps".to_owned(), self.gaps.len().into());
        }
    }

    /// The completeness class of the report.
    pub(crate) fn status(&self) -> &'static str {
        if self.gaps.is_empty() {
            "complete"
        } else {
            "structurally_partial"
        }
    }
}

impl InitialImportWorker {
    /// Reads what must be read before the transaction. The caller has verified and inspected `raw`.
    /// Every blob that this stores is added to `stored`.
    pub(crate) async fn prepare(
        &self,
        raw: &BlobRef,
        inventory: &ArchiveInventory,
        acquisition: AcquisitionMode,
        parser: &ParserId,
        stored: &mut Vec<BlobRef>,
    ) -> Result<Evidence, ReparseError> {
        if crate::chatgpt_export::is_parser(parser) {
            return Ok(Evidence::Stream(self.blobs.resolve(raw)?));
        }
        let compiled = self
            .registry
            .find_exact(parser, inventory, acquisition)
            .ok_or(ReparseError::Conflict)?;
        let artifacts = read_artifacts(&self.blobs, raw, inventory).await?;
        let parsed = compiled
            .execute(ParserExecutionInput {
                inventory,
                artifacts: &artifacts,
                raw_archive: raw,
                blobs: &self.blobs,
            })
            .await?;
        stored.extend(parsed.assets.iter().filter_map(|asset| asset.blob.clone()));
        if parsed.parser != *parser {
            return Err(ReparseError::Conflict);
        }
        let mut references = Vec::new();
        for artifact in &artifacts {
            let reference = self
                .blobs
                .store(
                    "application/octet-stream",
                    futures_util::stream::iter([Ok::<Bytes, std::io::Error>(
                        artifact.bytes.clone(),
                    )]),
                )
                .await?;
            stored.push(reference.clone());
            references.push(reference);
        }
        Ok(Evidence::Whole(Box::new(WholeExport {
            artifacts,
            references,
            parsed,
        })))
    }

    /// Stores what the parser of `scope` reads. The caller holds the tenant lock and commits.
    ///
    /// Answers `None` when `import` names a run whose operations were all cancelled meanwhile: a
    /// streamed export looks before each item.
    pub(crate) async fn store_evidence(
        &self,
        tx: &mut Tx<'_>,
        scope: &ExportScope<'_>,
        evidence: Evidence,
        import: Option<&Pending>,
        stored: &mut Vec<BlobRef>,
    ) -> Result<Option<Reading>, ReparseError> {
        match evidence {
            Evidence::Stream(path) => self.store_stream(tx, scope, path, import, stored).await,
            Evidence::Whole(export) => self.store_whole(tx, scope, &export).await.map(Some),
        }
    }

    async fn store_whole(
        &self,
        tx: &mut Tx<'_>,
        scope: &ExportScope<'_>,
        export: &WholeExport,
    ) -> Result<Reading, ReparseError> {
        let parsed = &export.parsed;
        self.persist_artifacts(tx, scope.export_id, export).await?;
        persist_records(tx, scope, parsed).await?;
        let gaps = import_gaps(parsed)?;
        let summary = import_summary(parsed, gaps.len());
        let missing_assets = parsed
            .assets
            .iter()
            .filter(|asset| asset.blob.is_none())
            .count();
        Ok(Reading {
            schema_id: parsed.schema_id.clone(),
            counts: serde_json::json!({
                "conversations": summary.conversation_count,
                "messages": summary.message_count,
                "assets": summary.asset_count,
                "gaps": summary.gap_count,
            }),
            summary,
            gaps,
            missing_assets: u64::try_from(missing_assets).unwrap_or(u64::MAX),
            unknown_records: u64::try_from(parsed.raw_records.len()).unwrap_or(u64::MAX),
        })
    }

    /// Names the extracted entries of an export. Each digest is locked and its object proved
    /// present before the first row names it (XR-021 CONTRACTS.md R2-07).
    async fn persist_artifacts(
        &self,
        tx: &mut Tx<'_>,
        export_id: Uuid,
        export: &WholeExport,
    ) -> Result<(), ReparseError> {
        let registrations: Vec<Registration<'_>> = export
            .references
            .iter()
            .zip(&export.artifacts)
            .map(|(reference, artifact)| Registration {
                reference,
                held: HeldBytes::Memory(&artifact.bytes),
            })
            .collect();
        register_blobs(tx, &self.blobs, &registrations).await?;
        for (ordinal, reference) in export.references.iter().enumerate() {
            sqlx::query(
                "INSERT INTO chatgpt_archive.extracted_artifacts
                 (id, export_id, artifact_ordinal, artifact_kind, blob_ref, sha256_hex, byte_length)
                 VALUES ($1, $2, $3, 'entry', $4, $5, $6)
                 ON CONFLICT (export_id, artifact_ordinal) DO NOTHING",
            )
            .bind(Uuid::now_v7())
            .bind(export_id)
            .bind(i32::try_from(ordinal).map_err(|_| ReparseError::Conflict)?)
            .bind(serde_json::to_value(reference)?)
            .bind(reference.digest.hex.as_str())
            .bind(i64::try_from(reference.length_bytes).map_err(|_| ReparseError::Conflict)?)
            .execute(&mut **tx)
            .await?;
        }
        Ok(())
    }

    async fn store_stream(
        &self,
        tx: &mut Tx<'_>,
        scope: &ExportScope<'_>,
        path: PathBuf,
        import: Option<&Pending>,
        blobs: &mut Vec<BlobRef>,
    ) -> Result<Option<Reading>, ReparseError> {
        share_erasure_gate(tx).await?;
        let mut stream = ExportStream::open(path, self.limits.clone(), self.blobs.staging());
        let mut stored = Stored::default();
        loop {
            let abandoned = match import {
                Some(pending) => self.is_abandoned(tx, pending).await?,
                None => false,
            };
            if abandoned {
                return Ok(None);
            }
            let more = store_next(tx, &self.blobs, scope, &mut stream, &mut stored).await;
            // The caller erases them when this fails.
            blobs.append(&mut stored.blobs);
            if !more? {
                break;
            }
        }
        let findings = stored.findings;
        // What this transaction read. An earlier parser can have observed more.
        let (conversations, messages, assets): (i64, i64, i64) = sqlx::query_as(
            "SELECT count(*) FILTER (WHERE entity_kind = 'conversation'),
                    count(*) FILTER (WHERE entity_kind = 'message'),
                    count(*) FILTER (WHERE entity_kind = 'asset' AND content_digest IS NOT NULL)
             FROM chatgpt_archive.export_entity_observations
             WHERE export_id = $1 AND observed_at = now()",
        )
        .bind(scope.export_id)
        .fetch_one(&mut **tx)
        .await?;
        let gaps = stream_gaps(&findings)?;
        let mut counts = serde_json::json!({
            "conversations": conversations,
            "messages": messages,
            "assets": assets,
            "gaps": gaps.len(),
        });
        if let Some(counts) = counts.as_object_mut() {
            counts.extend(
                findings
                    .entries()
                    .map(|(name, count, _, _)| (name.to_owned(), count.into())),
            );
        }
        let count = |value: i64| u32::try_from(value).unwrap_or(u32::MAX);
        Ok(Some(Reading {
            schema_id: SCHEMA_ID.to_owned(),
            summary: ImportSummary {
                completeness: if gaps.is_empty() {
                    AiArchiveCompleteness::Complete
                } else {
                    AiArchiveCompleteness::StructurallyPartial
                },
                conversation_count: count(conversations),
                message_count: count(messages),
                asset_count: count(assets),
                gap_count: u32::try_from(gaps.len()).unwrap_or(u32::MAX),
                warning_count: 0,
                facts_too_large: 0,
                attachments_too_large: 0,
            },
            counts,
            gaps,
            missing_assets: findings
                .missing_files
                .saturating_add(findings.ambiguous_files),
            unknown_records: findings.unknown_records,
        }))
    }

    /// Writes the completeness report and the terminal state of a run.
    pub(crate) async fn record_outcome(
        tx: &mut Tx<'_>,
        run_id: Uuid,
        parser: &ParserId,
        reading: &Reading,
    ) -> Result<(), ReparseError> {
        sqlx::query(
            "INSERT INTO chatgpt_archive.completeness_reports
             (id, import_run_id, status, counts, warnings, gaps, missing_assets,
              unknown_variants)
             VALUES ($1, $2, $3, $4, '[]'::jsonb, $5, $6, $7)
             ON CONFLICT (import_run_id) DO NOTHING",
        )
        .bind(Uuid::now_v7())
        .bind(run_id)
        .bind(reading.status())
        .bind(&reading.counts)
        .bind(serde_json::to_value(&reading.gaps)?)
        .bind(i32::try_from(reading.missing_assets).unwrap_or(i32::MAX))
        .bind(i32::try_from(reading.unknown_records).unwrap_or(i32::MAX))
        .execute(&mut **tx)
        .await?;
        sqlx::query(
            "UPDATE chatgpt_archive.import_runs
             SET state = $2, parser_name = $3, parser_version = $4, schema_id = $5,
                 finished_at = now() WHERE id = $1",
        )
        .bind(run_id)
        .bind(if reading.gaps.is_empty() {
            "completed"
        } else {
            "partial"
        })
        .bind(&parser.name)
        .bind(&parser.version)
        .bind(&reading.schema_id)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    /// How much a fact can hold, and where the text of attachments is.
    pub(crate) const fn fact_content(&self) -> FactContent<'_> {
        FactContent {
            blobs: &self.blobs,
            max_event_bytes: self.max_event_bytes,
        }
    }

    /// Announces what changed. The numbers of what was too large are also stored with the
    /// completeness report of the run, for an operation that is correlated later.
    pub(crate) async fn announce(
        &self,
        tx: &mut Tx<'_>,
        run_id: Uuid,
        facts: &FactScope<'_>,
    ) -> Result<ProjectionOutcome, ReparseError> {
        let projected = project_import_facts(tx, &self.owners, facts).await?;
        sqlx::query(
            "UPDATE chatgpt_archive.completeness_reports
             SET counts = counts || jsonb_build_object('facts_too_large', $2::bigint,
                                               'attachments_too_large', $3::bigint)
             WHERE import_run_id = $1",
        )
        .bind(run_id)
        .bind(i64::from(projected.too_large))
        .bind(i64::from(projected.attachments_too_large))
        .execute(&mut **tx)
        .await?;
        Ok(projected)
    }
}
