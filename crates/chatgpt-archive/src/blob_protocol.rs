//! The one lock protocol for blob registration and blob erasure.
//!
//! The blob store is content-addressed and shared across tenants and exports, so two actors
//! can race on one digest: an eraser that re-checks "is this digest still referenced" and then
//! erases, and an import that stores identical bytes (a no-op because they exist) and registers
//! a reference afterwards (XR-021 CONTRACTS.md R2-07).
//!
//! The lock key of a digest is `pg_advisory_xact_lock(hashtextextended('blob:' || <digest_hex>, 0))` in the
//! service's own database. The order is fixed: the tenant lock first, then digest locks in
//! ascending digest order. A streamed import registers more blobs in one transaction than the
//! lock table of `PostgreSQL` holds, so it shares one erasure gate instead of the digest locks. An
//! eraser takes the gate alone, between the tenant lock and its digest lock.
//!
//! - The eraser takes the digest lock, re-checks every reference column, and either keeps the
//!   blob or erases it and records that, committing while it still holds the lock.
//! - A registrar takes the digest lock before it inserts the first row that references the
//!   digest and then proves the blob is present. If an eraser won, it re-stores the bytes it
//!   still holds, and otherwise fails with [`RegistrationError::Unavailable`], a retryable
//!   class, and registers nothing.
//!
//! The invariant: no committed row references a missing blob.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::SystemTime;

use bytes::Bytes;
use futures_util::stream;
use ratatoskr_identifiers::BlobRef;
use sqlx::{Postgres, Transaction};
use tokio::io::AsyncReadExt as _;

use crate::reparse::ReparseError;
use crate::{BlobStore, BlobStoreError};

/// Read size when re-storing staged bytes, matching the receipt's own staging reads.
const RESTORE_CHUNK_BYTES: usize = 64 * 1024;

/// Takes the digest lock for the rest of the transaction.
///
/// # Errors
///
/// Returns the database error when the lock cannot be taken.
pub(crate) async fn blob_lock(
    transaction: &mut Transaction<'_, Postgres>,
    digest_hex: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('blob:' || $1::text, 0))")
        .bind(digest_hex)
        .execute(&mut **transaction)
        .await?;
    Ok(())
}

/// Lets a transaction register any number of blobs without a lock for each: no blob is erased
/// until it ends.
///
/// # Errors
///
/// Returns the database error when the lock cannot be taken.
pub(crate) async fn share_erasure_gate(
    transaction: &mut Transaction<'_, Postgres>,
) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtextextended('blob-erasure', 0))")
        .execute(&mut **transaction)
        .await?;
    Ok(())
}

/// Waits until no streamed import registers blobs, and keeps a new one out.
///
/// # Errors
///
/// Returns the database error when the lock cannot be taken.
pub(crate) async fn close_erasure_gate(
    transaction: &mut Transaction<'_, Postgres>,
) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('blob-erasure', 0))")
        .execute(&mut **transaction)
        .await?;
    Ok(())
}

/// How many digests one transaction of [`erase_unreferenced`] locks.
pub(crate) const ERASE_BATCH: usize = 100;

/// Reads every column that names a blob. A test compares it with the columns of the schema.
///
/// `privacy_deletion_items.blob_ref` is not here: it names what a deletion erases.
pub const REFERENCES: &str = "SELECT DISTINCT named.hex FROM (
      SELECT blob_ref #>> '{digest,hex}' AS hex FROM chatgpt_archive.exports
      UNION ALL
      SELECT blob_ref #>> '{digest,hex}' AS hex FROM chatgpt_archive.extracted_artifacts
      UNION ALL
      SELECT blob_ref #>> '{digest,hex}' AS hex FROM chatgpt_archive.assets
      UNION ALL
      SELECT blob_ref #>> '{digest,hex}' AS hex FROM chatgpt_archive.content_parts
      UNION ALL
      SELECT evidence_ref #>> '{digest,hex}' AS hex FROM chatgpt_archive.privacy_deletion_requests
      UNION ALL
      SELECT evidence_ref #>> '{digest,hex}' AS hex FROM chatgpt_archive.privacy_deletion_audits
    ) named WHERE named.hex = ANY($1::text[])";

/// The digests among `digests` that a row still names.
///
/// This is the one reference check. A deletion, an import that stopped and the daily pass all use
/// it, so they cannot disagree.
///
/// # Errors
///
/// Returns the database error when the rows cannot be read.
pub(crate) async fn referenced_among(
    connection: &mut sqlx::PgConnection,
    digests: &[&str],
) -> Result<BTreeSet<String>, sqlx::Error> {
    let named: Vec<String> = sqlx::query_scalar(REFERENCES)
        .bind(digests)
        .fetch_all(connection)
        .await?;
    Ok(named.into_iter().collect())
}

/// Erases each of `blobs` that no row names: the bytes of an import that was stopped.
///
/// # Errors
///
/// Returns [`ReparseError`] when a lock or the store fails. A repeated call is safe.
pub(crate) async fn erase_unreferenced(
    pool: &sqlx::PgPool,
    store: &BlobStore,
    blobs: &[BlobRef],
) -> Result<(), ReparseError> {
    let digests: BTreeSet<&str> = blobs.iter().map(|blob| blob.digest.hex.as_str()).collect();
    let digests: Vec<&str> = digests.into_iter().collect();
    for batch in digests.chunks(ERASE_BATCH) {
        let outcome = erase_batch(pool, store, batch, None).await?;
        if let Some(error) = outcome.failed.into_iter().next() {
            return Err(error.into());
        }
    }
    Ok(())
}

/// What [`erase_batch`] did.
#[derive(Debug, Default)]
pub(crate) struct Erasure {
    pub(crate) erased: u64,
    /// One error for each blob that no row names and that is still there.
    pub(crate) failed: Vec<BlobStoreError>,
}

/// Erases each blob of one sorted batch that no row names, and that was written before
/// `written_before` when there is such a limit. It looks at both under the locks.
///
/// # Errors
///
/// Returns the database error when a lock or a read fails.
pub(crate) async fn erase_batch(
    pool: &sqlx::PgPool,
    store: &BlobStore,
    batch: &[&str],
    written_before: Option<SystemTime>,
) -> Result<Erasure, sqlx::Error> {
    let mut outcome = Erasure::default();
    let mut transaction = pool.begin().await?;
    close_erasure_gate(&mut transaction).await?;
    for digest in batch {
        blob_lock(&mut transaction, digest).await?;
    }
    let named = referenced_among(&mut transaction, batch).await?;
    for digest in batch {
        if named.contains(*digest) {
            continue;
        }
        match store.erase_digest(digest, written_before).await {
            Ok(true) => outcome.erased += 1,
            Ok(false) => {}
            Err(error) => outcome.failed.push(error),
        }
    }
    transaction.commit().await?;
    Ok(outcome)
}

/// The bytes a registrar still holds for a blob it is about to reference.
#[derive(Debug, Clone, Copy)]
pub(crate) enum HeldBytes<'a> {
    /// A staging file that outlives the registering transaction.
    Staged(&'a Path),
    /// Bytes already in memory.
    Memory(&'a Bytes),
}

/// One blob a transaction is about to reference.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Registration<'a> {
    pub(crate) reference: &'a BlobRef,
    pub(crate) held: HeldBytes<'a>,
}

/// Why a blob reference could not be registered.
#[derive(Debug, thiserror::Error)]
pub(crate) enum RegistrationError {
    /// The digest lock could not be taken.
    #[error("the blob lock could not be taken")]
    Database(#[from] sqlx::Error),
    /// The blob is gone and the registrar cannot restore it. Retryable: the next attempt stores
    /// the bytes again from the source.
    #[error("the blob is missing and could not be restored")]
    Unavailable,
}

/// Locks every digest in ascending order, then proves each blob present, restoring a missing
/// one from the bytes the caller still holds.
///
/// The caller inserts the referencing rows in the same transaction afterwards, so the lock is
/// held from the check to the commit.
///
/// # Errors
///
/// Returns [`RegistrationError::Unavailable`] when a blob is missing and cannot be restored;
/// nothing is registered then.
pub(crate) async fn register_blobs(
    transaction: &mut Transaction<'_, Postgres>,
    store: &BlobStore,
    registrations: &[Registration<'_>],
) -> Result<(), RegistrationError> {
    let mut digests: Vec<&str> = registrations
        .iter()
        .map(|registration| registration.reference.digest.hex.as_str())
        .collect();
    digests.sort_unstable();
    digests.dedup();
    for digest in digests {
        blob_lock(transaction, digest).await?;
    }
    for registration in registrations {
        if store.verify(registration.reference).await.is_ok() {
            continue;
        }
        restore(store, registration).await?;
    }
    Ok(())
}

async fn restore(
    store: &BlobStore,
    registration: &Registration<'_>,
) -> Result<(), RegistrationError> {
    let reference = registration.reference;
    let media_type = reference.media_type.as_str();
    let stored = match registration.held {
        HeldBytes::Memory(bytes) => store
            .store(
                media_type,
                stream::iter([Ok::<Bytes, std::io::Error>(bytes.clone())]),
            )
            .await
            .map_err(|_| RegistrationError::Unavailable)?,
        HeldBytes::Staged(path) => {
            let file = tokio::fs::File::open(path)
                .await
                .map_err(|_| RegistrationError::Unavailable)?;
            let chunks = stream::unfold(
                (file, vec![0_u8; RESTORE_CHUNK_BYTES]),
                |(mut file, mut buffer)| async move {
                    match file.read(&mut buffer).await {
                        Ok(0) => None,
                        Ok(read) => buffer
                            .get(..read)
                            .map(|filled| {
                                Ok::<Bytes, std::io::Error>(Bytes::copy_from_slice(filled))
                            })
                            .map(|chunk| (chunk, (file, buffer))),
                        Err(error) => Some((Err(error), (file, buffer))),
                    }
                },
            );
            store
                .store(media_type, Box::pin(chunks))
                .await
                .map_err(|_| RegistrationError::Unavailable)?
        }
    };
    // Bytes that no longer hash to the referenced digest are not the blob: a mismatch reads as
    // unavailable, never as the reference quietly changing.
    if stored.digest == reference.digest && stored.length_bytes == reference.length_bytes {
        Ok(())
    } else {
        Err(RegistrationError::Unavailable)
    }
}
