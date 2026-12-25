//! The import of an export that is read one conversation at a time.
//!
//! Everything goes into one transaction, so the rows, the completeness report and the facts of an
//! import appear together or not at all. A cancel is seen before each item.

use ratatoskr_ai_archive_contracts::AiArchiveCompleteness;
use ratatoskr_identifiers::BlobRef;

use super::gaps::stream_gaps;
use super::{InitialImportWorker, Outcome, Pending};
use crate::ParserId;
use crate::blob_protocol::share_erasure_gate;
use crate::chatgpt_export::SCHEMA_ID;
use crate::chatgpt_export::reader::ExportStream;
use crate::export_store::{Stored, store_next};
use crate::normalized_persist::ExportScope;
use crate::receipt::report::ImportSummary;
use crate::reparse::ReparseError;

impl InitialImportWorker {
    /// Imports the publicly described export from `raw`.
    pub(super) async fn import_stream(
        &self,
        pending: &Pending,
        raw: &BlobRef,
        parser: &ParserId,
    ) -> Result<(), ReparseError> {
        // The inspection of the archive has just verified these bytes.
        let path = self.blobs.resolve(raw)?;
        let Some(mut tx) = self.begin(pending).await? else {
            return Ok(());
        };
        share_erasure_gate(&mut tx).await?;
        let mut stream = ExportStream::open(path, self.limits.clone(), self.blobs.staging());
        let scope = ExportScope {
            account_id: pending.tenant,
            export_id: pending.export,
            parser,
        };
        let mut stored = Stored::default();
        loop {
            if self.is_abandoned(&mut tx, pending).await? {
                tx.rollback().await?;
                return self.discard(&stored.blobs).await;
            }
            if !store_next(&mut tx, &self.blobs, &scope, &mut stream, &mut stored).await? {
                break;
            }
        }
        let Stored { findings, blobs } = stored;
        let (conversations, messages, assets): (i64, i64, i64) = sqlx::query_as(
            "SELECT count(*) FILTER (WHERE entity_kind = 'conversation'),
                    count(*) FILTER (WHERE entity_kind = 'message'),
                    count(*) FILTER (WHERE entity_kind = 'asset' AND content_digest IS NOT NULL)
             FROM chatgpt_archive.export_entity_observations WHERE export_id = $1",
        )
        .bind(pending.export)
        .fetch_one(&mut *tx)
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
        let finished = self
            .finish(
                tx,
                pending,
                Outcome {
                    parser,
                    schema_id: SCHEMA_ID,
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
                    },
                    counts,
                    gaps,
                    missing_assets: findings
                        .missing_files
                        .saturating_add(findings.ambiguous_files),
                    unknown_records: findings.unknown_records,
                },
            )
            .await?;
        if !finished {
            self.discard(&blobs).await?;
        }
        Ok(())
    }
}
