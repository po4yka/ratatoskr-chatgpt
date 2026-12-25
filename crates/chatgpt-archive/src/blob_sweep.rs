//! The pass that erases blobs that no row names.
//!
//! A process can end between the commit or the rollback of its work and the erasure of the bytes
//! that the work left, and an erasure can fail. No row names such a blob, so no deletion finds it.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use sqlx::PgPool;
use uuid::Uuid;

pub use crate::blob_protocol::REFERENCES;
use crate::blob_protocol::{ERASE_BATCH, erase_batch, referenced_among};
use crate::{BlobStore, BlobStoreError};

/// Counts the blobs that the passes erased.
const ERASED_METRIC: &str = "chatgpt_archive_swept_blobs_total";

/// What one pass did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SweepReport {
    /// Blobs that no row named.
    pub erased: u64,
    /// Files of writes and of receipts that ended without a blob.
    pub erased_staging: u64,
    /// Raw archives that no row names and that are still there: this database saw them first in this
    /// pass, or they are not old enough.
    pub raw_archives_kept: u64,
    /// Blobs that no row names and that could not be erased, for example damaged ones.
    pub failed: u64,
    /// Files and folders whose name is not one of this store.
    pub unrecognized: u64,
    /// Blobs that no row names and that were written before the database was created.
    pub older_than_database: u64,
}

/// For how long a file is left alone after it was written.
#[derive(Debug, Clone, Copy)]
pub struct SweepAges {
    /// A raw archive. Nothing can make it again, and after a restore of an older database it is
    /// the only trace of an export that came after the backup.
    pub raw_archive: Duration,
    /// Everything else, which a raw archive can bring back.
    pub other: Duration,
}

/// The limits of one pass.
#[derive(Debug, Clone, Copy)]
struct Limits {
    /// When the database was created.
    origin: SystemTime,
    /// When this pass began, in whole seconds.
    start: SystemTime,
    /// When the last complete pass began. A raw archive that was written later is new to this
    /// database.
    last_sweep: Option<SystemTime>,
    raw_archive: SystemTime,
    other: SystemTime,
}

/// Why a pass stopped.
#[derive(Debug, thiserror::Error)]
pub enum SweepError {
    /// `PostgreSQL` refused a read or a lock.
    #[error("the blob references could not be read")]
    Database(#[from] sqlx::Error),
    /// The files of the store could not be listed.
    #[error("the blob store could not be listed")]
    Store(#[from] BlobStoreError),
    /// The files of the receipt could not be listed.
    #[error("the staging folder of the receipt could not be listed")]
    Receipt(#[from] std::io::Error),
    /// The task that lists files stopped.
    #[error("the listing of the blob store stopped")]
    Stopped(#[from] tokio::task::JoinError),
}

/// Erases blobs that no row names.
#[derive(Debug, Clone)]
pub struct BlobSweeper {
    pool: PgPool,
    store: BlobStore,
    receipt_staging: Option<PathBuf>,
}

impl BlobSweeper {
    /// Creates a sweeper over the database and the blob store of this service.
    #[must_use]
    pub const fn new(pool: PgPool, store: BlobStore) -> Self {
        Self {
            pool,
            store,
            receipt_staging: None,
        }
    }

    /// Also erases the files that ended receipts left in `folder`.
    #[must_use]
    pub fn with_receipt_staging(mut self, folder: PathBuf) -> Self {
        self.receipt_staging = Some(folder);
        self
    }

    /// Reads the names in the store folder by folder, and erases each blob that no row names and
    /// that was not written for the time in `ages`. Staging files go by age, and the file of a
    /// receipt only when no run waits for it.
    ///
    /// The first look takes no lock. What it finds goes through the erasure protocol, one batch in
    /// one transaction, which waits for a running import and looks at the rows and the age again.
    ///
    /// # Errors
    ///
    /// Returns [`SweepError`] when the database or the listing fails. What was erased until then
    /// stays erased, and a repeated call is safe.
    pub async fn sweep(&self, ages: SweepAges) -> Result<SweepReport, SweepError> {
        // Whole seconds, so that the file system and the database keep the time as it is.
        let started = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let limits = self.limits(ages, started).await?;
        let store = self.store.clone();
        let staging =
            tokio::task::spawn_blocking(move || store.erase_staging(limits.other)).await??;
        let mut report = SweepReport {
            erased_staging: staging.erased + self.sweep_receipts(limits.other).await?,
            unrecognized: staging.unrecognized,
            ..SweepReport::default()
        };
        if self.sweep_objects(limits, &mut report).await? {
            sqlx::query(
                "UPDATE chatgpt_archive.database_origin
                 SET last_sweep_at = to_timestamp($1::bigint::float8)",
            )
            .bind(i64::try_from(started).unwrap_or(i64::MAX))
            .execute(&self.pool)
            .await?;
        }
        metrics::counter!(ERASED_METRIC).increment(report.erased);
        tracing::info!(
            erased = report.erased,
            erased_staging = report.erased_staging,
            raw_archives_without_row = report.raw_archives_kept,
            failed = report.failed,
            unrecognized = report.unrecognized,
            older_than_database = report.older_than_database,
            "blob sweep finished"
        );
        Ok(report)
    }

    async fn limits(&self, ages: SweepAges, started: u64) -> Result<Limits, sqlx::Error> {
        let (created, last_sweep): (f64, Option<f64>) = sqlx::query_as(
            "SELECT extract(epoch FROM created_at)::float8,
                    extract(epoch FROM last_sweep_at)::float8
             FROM chatgpt_archive.database_origin",
        )
        .fetch_one(&self.pool)
        .await?;
        let at = |seconds: f64| SystemTime::UNIX_EPOCH + Duration::from_secs_f64(seconds.max(0.0));
        let start = SystemTime::UNIX_EPOCH + Duration::from_secs(started);
        let before = |age| start.checked_sub(age).unwrap_or(SystemTime::UNIX_EPOCH);
        Ok(Limits {
            origin: at(created),
            start,
            last_sweep: last_sweep.map(at),
            raw_archive: before(ages.raw_archive),
            other: before(ages.other),
        })
    }

    /// Erases the old files of the receipt whose run does not wait for them, and returns their
    /// number. A copy of the archive stays there when a process ends after it stored the archive.
    async fn sweep_receipts(&self, limit: SystemTime) -> Result<u64, SweepError> {
        let Some(folder) = self.receipt_staging.clone() else {
            return Ok(0);
        };
        let listed = folder.clone();
        let old = tokio::task::spawn_blocking(move || old_receipts(&listed, limit)).await??;
        // The states from which the next start reads the file again.
        let waiting: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM chatgpt_archive.import_runs
             WHERE id = ANY($1) AND state IN ('received', 'hashed')",
        )
        .bind(&old)
        .fetch_all(&self.pool)
        .await?;
        let mut erased = 0;
        for run in old.iter().filter(|run| !waiting.contains(run)) {
            tokio::fs::remove_file(folder.join(format!("{run}.part"))).await?;
            erased += 1;
        }
        Ok(erased)
    }

    /// Returns whether the pass saw every object, and each raw archive that is new to this database
    /// got its new age.
    async fn sweep_objects(
        &self,
        limits: Limits,
        report: &mut SweepReport,
    ) -> Result<bool, SweepError> {
        let store = self.store.clone();
        let folders = match tokio::task::spawn_blocking(move || store.folders()).await? {
            Ok(folders) => folders,
            // Nothing was stored yet, or the device is not there.
            Err(BlobStoreError::Missing) => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        report.unrecognized += folders.unrecognized;
        let mut complete = true;
        for folder in folders.names {
            let store = self.store.clone();
            let listed = tokio::task::spawn_blocking(move || store.objects(&folder)).await??;
            report.unrecognized += listed.unrecognized;
            let old: Vec<(String, SystemTime)> = listed
                .names
                .into_iter()
                .filter(|(_, written)| *written < limits.other)
                .collect();
            for batch in old.chunks(ERASE_BATCH) {
                complete &= self.sweep_batch(batch, limits, report).await?;
            }
        }
        Ok(complete)
    }

    /// Returns whether each raw archive of the batch that is new to this database got its new age.
    async fn sweep_batch(
        &self,
        batch: &[(String, SystemTime)],
        limits: Limits,
        report: &mut SweepReport,
    ) -> Result<bool, SweepError> {
        let digests: Vec<&str> = batch.iter().map(|(digest, _)| digest.as_str()).collect();
        let named = referenced_among(&mut *self.pool.acquire().await?, &digests).await?;
        let (mut raw_archives, mut others) = (Vec::new(), Vec::new());
        let mut complete = true;
        for (digest, written) in batch {
            if named.contains(digest) {
                continue;
            }
            if *written < limits.origin {
                report.older_than_database += 1;
                continue;
            }
            let is_new = limits.last_sweep.is_none_or(|last| *written > last);
            let kept = match self.store.is_zip(digest) {
                Ok(false) => {
                    others.push(digest.as_str());
                    continue;
                }
                // Not later than the time of this pass, so the next one does not take it for new.
                Ok(true) if is_new => self.store.renew(digest, limits.start),
                Ok(true) if *written < limits.raw_archive => {
                    raw_archives.push(digest.as_str());
                    continue;
                }
                Ok(true) => Ok(()),
                Err(error) => Err(error),
            };
            if kept.is_ok() {
                report.raw_archives_kept += 1;
            } else {
                report.failed += 1;
                complete = false;
            }
        }
        for (mut unnamed, limit) in [(raw_archives, limits.raw_archive), (others, limits.other)] {
            if unnamed.is_empty() {
                continue;
            }
            // The locks are taken in the order of the digests.
            unnamed.sort_unstable();
            let outcome = erase_batch(&self.pool, &self.store, &unnamed, Some(limit)).await?;
            report.erased += outcome.erased;
            report.failed += outcome.failed.len() as u64;
        }
        Ok(complete)
    }
}

/// The runs whose file in the staging folder of the receipt was not written since `limit`.
fn old_receipts(folder: &Path, limit: SystemTime) -> std::io::Result<Vec<Uuid>> {
    let mut runs = Vec::new();
    for entry in std::fs::read_dir(folder)? {
        let entry = entry?;
        let name = entry.file_name();
        let run = name
            .to_str()
            .and_then(|name| name.strip_suffix(".part"))
            .and_then(|run| Uuid::try_parse(run).ok());
        let Some(run) = run else {
            continue;
        };
        match entry.metadata() {
            Ok(metadata) if metadata.is_file() && metadata.modified()? < limit => runs.push(run),
            Ok(_) => {}
            // A receipt ended since the folder was read.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(runs)
}
