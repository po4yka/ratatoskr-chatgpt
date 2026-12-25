//! One Platform user who sends archives through the real receipt to the real import worker.

use std::sync::Arc;

use ratatoskr_chatgpt_archive::receipt::PlatformOperation;
use ratatoskr_chatgpt_archive::receipt::auth::TenantPrincipal;
use ratatoskr_chatgpt_archive::receipt::pg::PostgresReceiptRepository;
use ratatoskr_chatgpt_archive::{ArchiveReceiver, BlobStore, InitialImportWorker};
use ratatoskr_identifiers::BlobRef;
use sha2::Digest as _;
use uuid::Uuid;

use super::imports::{ACCOUNT, Fixture};
use super::{MEDIA_TYPE, drain};

/// The Platform user of the account.
pub(crate) const USER: &str = "018f0000-0000-7000-8000-0000000000a1";

pub(crate) struct Sender {
    pub(crate) fixture: Fixture,
    pub(crate) worker: InitialImportWorker,
    receiver: ArchiveReceiver,
    _staging: tempfile::TempDir,
}

fn digest(archive: &[u8]) -> String {
    hex::encode(sha2::Sha256::digest(archive))
}

impl Sender {
    pub(crate) async fn new() -> Self {
        let fixture = Fixture::new().await;
        let staging = tempfile::tempdir().expect("staging root");
        let receiver = ArchiveReceiver::new(
            fixture.blobs.clone(),
            Arc::new(PostgresReceiptRepository::new(
                fixture.database.pool().clone(),
                fixture.blobs.clone(),
            )),
            staging.path().to_path_buf(),
            u64::MAX,
        )
        .expect("the receiver");
        let worker = fixture.importer(Some(USER));
        Self {
            fixture,
            worker,
            receiver,
            _staging: staging,
        }
    }

    pub(crate) fn pool(&self) -> &sqlx::PgPool {
        self.fixture.database.pool()
    }

    pub(crate) fn blobs(&self) -> &BlobStore {
        &self.fixture.blobs
    }

    /// Receives `archive` for `operation`.
    pub(crate) async fn deliver(&self, archive: &[u8], operation_id: Uuid) {
        self.receiver
            .receive_platform_archive(
                &TenantPrincipal {
                    account_external_ref: ACCOUNT.to_owned(),
                },
                MEDIA_TYPE,
                u64::try_from(archive.len()).expect("a small archive"),
                &digest(archive),
                PlatformOperation { operation_id },
                futures_util::stream::iter([Ok::<_, std::io::Error>(
                    bytes::Bytes::copy_from_slice(archive),
                )]),
            )
            .await
            .expect("the archive is received");
    }

    /// Receives `archive` for a new operation.
    pub(crate) async fn send(&self, archive: &[u8]) -> Uuid {
        let operation = Uuid::now_v7();
        self.deliver(archive, operation).await;
        operation
    }

    /// Receives and imports `archive`.
    pub(crate) async fn import(&self, archive: &[u8]) -> Uuid {
        let operation = self.send(archive).await;
        drain(&self.worker).await;
        operation
    }

    /// Loses the stored bytes of `archive`, as a damaged disk does.
    pub(crate) async fn lose(&self, archive: &[u8]) {
        let (raw,): (serde_json::Value,) =
            sqlx::query_as("SELECT blob_ref FROM chatgpt_archive.exports WHERE sha256_hex = $1")
                .bind(digest(archive))
                .fetch_one(self.pool())
                .await
                .expect("the export is recorded");
        let raw: BlobRef = serde_json::from_value(raw).expect("a blob reference");
        self.blobs()
            .erase(&raw)
            .await
            .expect("the bytes are erased");
    }

    /// The export row and the archive id of `archive`.
    pub(crate) async fn export_of(&self, archive: &[u8]) -> (Uuid, Uuid, Uuid) {
        sqlx::query_as(
            "SELECT id, ai_archive_id, account_id FROM chatgpt_archive.exports
             WHERE sha256_hex = $1",
        )
        .bind(digest(archive))
        .fetch_one(self.pool())
        .await
        .expect("the export is recorded")
    }

    /// The states of the imports of `archive`, oldest first.
    pub(crate) async fn states(&self, archive: &[u8]) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT r.state FROM chatgpt_archive.import_runs r
             JOIN chatgpt_archive.exports e ON e.id = r.export_id
             WHERE e.sha256_hex = $1 ORDER BY r.started_at, r.id",
        )
        .bind(digest(archive))
        .fetch_all(self.pool())
        .await
        .expect("the runs are readable")
    }

    /// The statuses reported for `operation`.
    pub(crate) async fn reports(&self, operation: Uuid) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT payload #>> '{payload,status}' FROM chatgpt_archive.outbox_events
             WHERE event_type = 'platform.operation.reported.v1' AND aggregate_id = $1
             ORDER BY id",
        )
        .bind(operation)
        .fetch_all(self.pool())
        .await
        .expect("the reports are readable")
    }

    pub(crate) async fn texts(&self, query: &'static str) -> Vec<String> {
        sqlx::query_scalar(query)
            .fetch_all(self.pool())
            .await
            .expect("the rows are readable")
    }

    pub(crate) async fn count(&self, query: &'static str) -> i64 {
        sqlx::query_scalar(query)
            .fetch_one(self.pool())
            .await
            .expect("the number is readable")
    }

    pub(crate) async fn finish(self) {
        self.fixture.database.discard().await;
    }
}
