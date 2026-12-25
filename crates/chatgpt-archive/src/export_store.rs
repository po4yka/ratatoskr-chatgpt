//! Stores what the streaming parser reads: one conversation or one file at a time.
//!
//! Each record has its own savepoint. A record that the database refuses is counted, and the next
//! one is stored.

use ratatoskr_identifiers::BlobRef;
use sqlx::{Acquire as _, Postgres, Transaction};
use uuid::Uuid;

use crate::chatgpt_export::reader::{ExportStream, Item};
use crate::chatgpt_export::{ExportedConversation, FileBytes, FileKind, FileReference, Findings};
use crate::entity_versions::{ASSET, Standing, observe};
use crate::normalized_persist::{ExportScope, persist_conversation};
use crate::reparse::ReparseError;
use crate::{BlobStore, BlobStoreError};

type Tx<'a> = Transaction<'a, Postgres>;

/// The media type of every stored file. What the provider says is a column of the asset: one digest
/// must have one reference, whatever two exports say about it.
const FILE_MEDIA_TYPE: &str = "application/octet-stream";

/// What the import of an export has stored so far.
#[derive(Debug, Default)]
pub(crate) struct Stored {
    /// What was lost.
    pub(crate) findings: Findings,
    /// The files whose bytes are in the store.
    pub(crate) blobs: Vec<BlobRef>,
}

/// Stores the next item of `stream`, or returns `false` at the end of the export. The caller holds
/// the tenant lock and the erasure gate, and commits.
pub(crate) async fn store_next(
    tx: &mut Tx<'_>,
    blobs: &BlobStore,
    scope: &ExportScope<'_>,
    stream: &mut ExportStream,
    stored: &mut Stored,
) -> Result<bool, ReparseError> {
    match stream.next().await? {
        None => return Ok(false),
        Some(Item::Findings(found)) => stored.findings.add(&found),
        Some(Item::File(file)) => {
            store_file(tx, blobs, scope, stream, (&file, true), stored).await?;
        }
        Some(Item::Conversation(exported)) => {
            let ExportedConversation {
                conversation,
                files,
                findings,
            } = *exported;
            let mut savepoint = tx.begin().await?;
            let kept = persist_conversation(&mut savepoint, scope, &conversation, None).await;
            // Nothing dates a file, so its name follows the conversation that names it.
            let current = matches!(kept, Ok(Standing::Current));
            if settle(savepoint, kept.map(drop), &mut stored.findings).await? {
                stored.findings.add(&findings);
            }
            for file in &files {
                store_file(tx, blobs, scope, stream, (file, current), stored).await?;
            }
        }
    }
    Ok(true)
}

/// Keeps or drops one record. `false` when the database refused its content.
async fn settle(
    savepoint: Tx<'_>,
    stored: Result<(), ReparseError>,
    findings: &mut Findings,
) -> Result<bool, ReparseError> {
    match stored {
        Ok(()) => {
            savepoint.commit().await?;
            Ok(true)
        }
        Err(error) if is_record_error(&error) => {
            savepoint.rollback().await?;
            findings.unreadable_records = findings.unreadable_records.saturating_add(1);
            tracing::warn!(
                class = "record_refused",
                "a record of an export could not be stored"
            );
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

/// Whether the content of one record caused `error`, so that another attempt would fail the same
/// way and every other record is unaffected: data exceptions, broken constraints and exceeded
/// program limits.
fn is_record_error(error: &ReparseError) -> bool {
    match error {
        ReparseError::Store(sqlx::Error::Database(error)) => error.code().is_some_and(|code| {
            ["22", "23", "54"]
                .iter()
                .any(|class| code.starts_with(class))
        }),
        _ => false,
    }
}

async fn store_file(
    tx: &mut Tx<'_>,
    blobs: &BlobStore,
    scope: &ExportScope<'_>,
    stream: &mut ExportStream,
    (file, current): (&FileReference, bool),
    stored: &mut Stored,
) -> Result<(), ReparseError> {
    let findings = &mut stored.findings;
    let blob = match file.bytes {
        FileBytes::Present => match blobs
            .store(FILE_MEDIA_TYPE, stream.file(&file.id).await?)
            .await
        {
            Ok(blob) => {
                stored.blobs.push(blob.clone());
                Some(blob)
            }
            Err(BlobStoreError::Stream(error)) if is_damaged_entry(&error) => {
                findings.unreadable_files = findings.unreadable_files.saturating_add(1);
                None
            }
            Err(error) => return Err(error.into()),
        },
        FileBytes::Missing => {
            findings.missing_files = findings.missing_files.saturating_add(1);
            None
        }
        FileBytes::Ambiguous => {
            findings.ambiguous_files = findings.ambiguous_files.saturating_add(1);
            None
        }
    };
    let mut savepoint = tx.begin().await?;
    let kept = persist_file(&mut savepoint, scope, (file, current), blob.as_ref()).await;
    settle(savepoint, kept, findings).await?;
    Ok(())
}

fn is_damaged_entry(error: &crate::blob_store::ByteStreamError) -> bool {
    error
        .0
        .downcast_ref::<std::io::Error>()
        .is_some_and(crate::chatgpt_export::is_damage)
}

/// One row per file id of an account. The provider never changes the bytes behind an id, so bytes
/// that are stored stay, and an archive that has them completes a row that only named the file.
async fn persist_file(
    tx: &mut Tx<'_>,
    scope: &ExportScope<'_>,
    (file, current): (&FileReference, bool),
    blob: Option<&BlobRef>,
) -> Result<(), ReparseError> {
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO chatgpt_archive.assets AS held
         (id, account_id, external_id, asset_kind, provider_name, media_type, byte_length,
          sha256_hex, blob_ref, locally_backed_up, observed_in)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $9::jsonb IS NOT NULL, $10)
         ON CONFLICT (account_id, external_id) DO UPDATE
         SET asset_kind = CASE WHEN held.asset_kind = 'unknown' THEN EXCLUDED.asset_kind
                               ELSE held.asset_kind END,
             provider_name = CASE WHEN $11 THEN COALESCE(EXCLUDED.provider_name, held.provider_name)
                                  ELSE COALESCE(held.provider_name, EXCLUDED.provider_name) END,
             media_type = CASE WHEN $11 THEN COALESCE(EXCLUDED.media_type, held.media_type)
                               ELSE COALESCE(held.media_type, EXCLUDED.media_type) END,
             byte_length = COALESCE(held.byte_length, EXCLUDED.byte_length),
             sha256_hex = COALESCE(held.sha256_hex, EXCLUDED.sha256_hex),
             blob_ref = COALESCE(held.blob_ref, EXCLUDED.blob_ref),
             locally_backed_up = held.locally_backed_up OR EXCLUDED.locally_backed_up
         RETURNING id",
    )
    .bind(Uuid::now_v7())
    .bind(scope.account_id)
    .bind(&file.id)
    .bind(match file.kind {
        FileKind::Uploaded => "uploaded_file",
        FileKind::GeneratedImage => "generated_image",
        FileKind::Generated => "generated_file",
        FileKind::Unknown => "unknown",
    })
    .bind(&file.name)
    .bind(&file.media_type)
    .bind(blob.map(|blob| i64::try_from(blob.length_bytes).unwrap_or(i64::MAX)))
    .bind(blob.map(|blob| blob.digest.hex.as_str()))
    .bind(blob.map(serde_json::to_value).transpose()?)
    .bind(scope.export_id)
    .bind(current)
    .fetch_one(&mut **tx)
    .await?;
    observe(
        tx,
        scope.export_id,
        ASSET,
        id,
        blob.map(|blob| blob.digest.hex.as_str()),
    )
    .await?;
    Ok(())
}
