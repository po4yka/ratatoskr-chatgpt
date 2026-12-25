//! Content-addressed immutable byte storage addressed by fleet `BlobRef`s.
//!
//! The facade owns the CONTRACT — digest, reference, immutability,
//! verify-on-read — and delegates byte placement to a [`BlobBackend`] seam, so
//! a remote object-store backend can arrive later without changing callers or
//! the reference format. The stored-bytes contract is
//! `docs/specs/blob-references.md` of `ratatoskr-workspace`: each service writes
//! its own blobs under content-addressed paths on its own durable device.
//!
//! Layout of the local backend (an implementation detail no caller may depend
//! on): staging files under `{root}/staging`, published objects under
//! `{root}/sha256/{first-2-hex}/{remaining-62-hex}`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use bytes::Bytes;
use futures_core::Stream;
use futures_util::StreamExt as _;
use ratatoskr_identifiers::{
    BlobOwner, BlobRef, ContentDigest, DigestAlgorithm, DigestHex, MediaType,
};
use sha2::Digest as _;
use uuid::Uuid;

/// The deployment identity this storage publishes under.
const OWNER: &str = "ratatoskr-chatgpt";

/// Byte-stream errors are erased at the facade boundary so the backend seam
/// stays object-safe.
#[derive(Debug)]
pub struct ByteStreamError(pub Box<dyn std::error::Error + Send + Sync>);

impl core::fmt::Display for ByteStreamError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for ByteStreamError {}

/// The erased stream shape the backend receives.
pub type ByteStream = std::pin::Pin<Box<dyn Stream<Item = Result<Bytes, ByteStreamError>> + Send>>;

/// A boxed future; the seam's async surface without an async-trait crate.
pub type BackendFuture<T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send>>;

/// Where bytes live. Internal seam: one implementation ships now, a
/// remote-object-store one may implement exactly this later.
pub(crate) trait BlobBackend: core::fmt::Debug + Send + Sync {
    /// Receives the whole stream, returns the reference it published under.
    fn receive(
        &self,
        media_type: MediaType,
        stream: ByteStream,
    ) -> BackendFuture<Result<BlobRef, BlobStoreError>>;

    /// Reads and verifies the object named by `reference`.
    fn read_verified(&self, reference: BlobRef) -> BackendFuture<Result<PathBuf, BlobStoreError>>;

    /// Names the path of `reference` without reading bytes.
    fn locate(&self, reference: &BlobRef) -> Result<PathBuf, BlobStoreError>;

    /// Erases the exact object named by `reference`.
    fn erase(&self, reference: BlobRef) -> BackendFuture<Result<(), BlobStoreError>>;

    /// Whether an object with this SHA-256 digest is there, without reading bytes.
    fn holds(&self, digest_hex: &str) -> bool;

    /// The private folder for bytes that are not published yet.
    fn staging(&self) -> PathBuf;

    /// The length of the object with this digest, and when its bytes were stored last.
    fn stored(&self, digest_hex: &str) -> Result<(u64, SystemTime), BlobStoreError>;

    /// Makes the object with this digest look as if it was stored at `written`.
    fn renew(&self, digest_hex: &str, written: SystemTime) -> Result<(), BlobStoreError>;

    /// Whether the object with this digest begins like a ZIP, as every raw archive does.
    fn is_zip(&self, digest_hex: &str) -> Result<bool, BlobStoreError>;

    /// The folders of the objects, each named by the first two digits of their digests.
    fn folders(&self) -> Result<Listing<String>, BlobStoreError>;

    /// The digest of each object in one of [`Self::folders`], and when it was stored last.
    fn objects(&self, folder: &str) -> Result<Listing<(String, SystemTime)>, BlobStoreError>;

    /// Erases the staging files that were not written since `limit`.
    fn erase_staging(&self, limit: SystemTime) -> Result<ErasedStaging, BlobStoreError>;

    /// Writes one small file into the staging folder, removes it and says whether that worked.
    fn writable_probe(&self) -> BackendFuture<bool>;
}

/// Blob storage failures.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum BlobStoreError {
    /// The storage root is unusable.
    #[error("the blob storage root is unavailable")]
    Unavailable(#[source] std::io::Error),
    /// The declared media type is not `type/subtype`.
    #[error("the media type is invalid")]
    InvalidMediaType,
    /// The stream failed while bytes were arriving.
    #[error("the byte stream failed before completion")]
    Stream(#[source] ByteStreamError),
    /// The referenced object is absent or does not verify. A mismatch reads as
    /// missing, never as changed content.
    #[error("the referenced object is missing or does not verify")]
    Missing,
}

/// Content-addressed storage owned by this service.
///
/// Cloning is cheap: every handle shares one backend.
#[derive(Debug, Clone)]
pub struct BlobStore {
    backend: Arc<dyn BlobBackend>,
}

impl BlobStore {
    /// Creates a store rooted at `root`, owning its objects as
    /// `ratatoskr-chatgpt`.
    ///
    /// # Errors
    ///
    /// Returns [`BlobStoreError`] when the root cannot anchor storage.
    pub fn new(root: &Path) -> Result<Self, BlobStoreError> {
        Ok(Self {
            backend: Arc::new(LocalFsBackend::new(root)?),
        })
    }

    /// The folder on the device of the store for bytes that are not published yet.
    pub(crate) fn staging(&self) -> PathBuf {
        self.backend.staging()
    }

    /// Whether an object with this SHA-256 digest is there. The bytes are not read.
    pub(crate) fn holds(&self, digest_hex: &str) -> bool {
        self.backend.holds(digest_hex)
    }

    /// Whether the store can take bytes now: it writes one small file into the staging folder and
    /// removes it.
    pub async fn writable_probe(&self) -> bool {
        self.backend.writable_probe().await
    }

    /// Stores a byte stream and returns its reference. Identical bytes always
    /// produce an equal reference, and a stored object is never rewritten.
    ///
    /// # Errors
    ///
    /// Returns [`BlobStoreError`] when the media type is malformed or the
    /// stream fails before completion; nothing is then published.
    pub async fn store<S, E>(&self, media_type: &str, stream: S) -> Result<BlobRef, BlobStoreError>
    where
        S: Stream<Item = Result<Bytes, E>> + Unpin + Send + 'static,
        E: std::error::Error + Send + Sync + 'static,
    {
        let media_type =
            MediaType::parse(media_type).map_err(|_| BlobStoreError::InvalidMediaType)?;
        let stream: ByteStream =
            Box::pin(stream.map(|item| item.map_err(|error| ByteStreamError(Box::new(error)))));
        self.backend.receive(media_type, stream).await
    }

    /// Resolves a reference to a readable path only when an object exists
    /// whose owner, algorithm, digest, length, and media type all match.
    ///
    /// # Errors
    ///
    /// Returns [`BlobStoreError::Missing`] on any mismatch, including a
    /// foreign owner.
    pub async fn verify(&self, reference: &BlobRef) -> Result<PathBuf, BlobStoreError> {
        if reference.owner_service.as_str() != OWNER {
            return Err(BlobStoreError::Missing);
        }
        self.backend.read_verified(reference.clone()).await
    }

    /// Resolves a reference to a path without reading the bytes. Ownership is
    /// checked; integrity is not.
    ///
    /// # Errors
    ///
    /// Returns [`BlobStoreError::Missing`] when the reference names no local
    /// object or carries a foreign owner.
    pub fn resolve(&self, reference: &BlobRef) -> Result<PathBuf, BlobStoreError> {
        if reference.owner_service.as_str() != OWNER {
            return Err(BlobStoreError::Missing);
        }
        self.backend.locate(reference)
    }

    /// Idempotently erases the exact content-addressed object named by a
    /// reference. Callers must establish retained reachability first.
    ///
    /// # Errors
    ///
    /// Returns [`BlobStoreError`] when the reference cannot name an erasable
    /// object in this store.
    pub async fn erase(&self, reference: &BlobRef) -> Result<(), BlobStoreError> {
        if reference.owner_service.as_str() != OWNER {
            return Err(BlobStoreError::Missing);
        }
        self.backend.erase(reference.clone()).await
    }

    /// Erases the object with this digest, unless it was stored at or after `written_before`. The
    /// answer is whether it is gone now and was there before.
    pub(crate) async fn erase_digest(
        &self,
        digest_hex: &str,
        written_before: Option<SystemTime>,
    ) -> Result<bool, BlobStoreError> {
        let (length_bytes, written) = match self.backend.stored(digest_hex) {
            Ok(stored) => stored,
            Err(BlobStoreError::Missing) => return Ok(false),
            Err(error) => return Err(error),
        };
        if written_before.is_some_and(|limit| written >= limit) {
            return Ok(false);
        }
        let reference = BlobRef {
            owner_service: BlobOwner::parse(OWNER).map_err(|_| BlobStoreError::Missing)?,
            digest: ContentDigest {
                algorithm: DigestAlgorithm::Sha256,
                hex: DigestHex::parse(digest_hex).map_err(|_| BlobStoreError::Missing)?,
            },
            // The store keeps no media type, and an erasure does not look at it.
            media_type: MediaType::parse("application/octet-stream")
                .map_err(|_| BlobStoreError::InvalidMediaType)?,
            length_bytes,
        };
        self.backend.erase(reference).await?;
        Ok(true)
    }

    /// Makes the object with this digest look as if it was stored at `written`.
    pub(crate) fn renew(
        &self,
        digest_hex: &str,
        written: SystemTime,
    ) -> Result<(), BlobStoreError> {
        self.backend.renew(digest_hex, written)
    }

    /// Whether the object with this digest begins like a ZIP, as every raw archive does.
    pub(crate) fn is_zip(&self, digest_hex: &str) -> Result<bool, BlobStoreError> {
        self.backend.is_zip(digest_hex)
    }

    /// The folders of the objects. [`BlobStoreError::Missing`] means that nothing was ever stored,
    /// or that the device is not there.
    pub(crate) fn folders(&self) -> Result<Listing<String>, BlobStoreError> {
        self.backend.folders()
    }

    /// The digest of each object in one of [`Self::folders`], and when it was stored last.
    pub(crate) fn objects(
        &self,
        folder: &str,
    ) -> Result<Listing<(String, SystemTime)>, BlobStoreError> {
        self.backend.objects(folder)
    }

    /// Erases the staging files that were not written since `limit`. A running write writes to its
    /// own all the time, and nothing reads one after a restart.
    pub(crate) fn erase_staging(&self, limit: SystemTime) -> Result<ErasedStaging, BlobStoreError> {
        self.backend.erase_staging(limit)
    }
}

/// The names in one folder of the store.
#[derive(Debug)]
pub(crate) struct Listing<T> {
    pub(crate) names: Vec<T>,
    /// How many entries have a name or a type that this store does not write.
    pub(crate) unrecognized: u64,
}

/// What [`BlobStore::erase_staging`] did.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ErasedStaging {
    pub(crate) erased: u64,
    /// How many entries have a name or a type that this store does not write.
    pub(crate) unrecognized: u64,
}

/// Filesystem backend: staging plus hard-link publish, SHA-256 while
/// streaming.
#[derive(Debug)]
pub(crate) struct LocalFsBackend {
    root: PathBuf,
    owner: BlobOwner,
}

impl LocalFsBackend {
    fn new(root: &Path) -> Result<Self, BlobStoreError> {
        std::fs::create_dir_all(root).map_err(BlobStoreError::Unavailable)?;
        let owner = BlobOwner::parse(OWNER).map_err(|_| BlobStoreError::Missing)?;
        Ok(Self {
            root: root.to_path_buf(),
            owner,
        })
    }

    fn content_path(&self, reference: &BlobRef) -> Result<PathBuf, BlobStoreError> {
        // The contract enum is non-exhaustive: any future algorithm fails
        // closed here until its layout is decided deliberately.
        if reference.digest.algorithm != DigestAlgorithm::Sha256 {
            return Err(BlobStoreError::Missing);
        }
        let hex = reference.digest.hex.as_str();
        let Some((directory, remainder)) = hex.split_at_checked(2) else {
            return Err(BlobStoreError::Missing);
        };
        Ok(self.root.join("sha256").join(directory).join(remainder))
    }

    fn digest_path(&self, digest_hex: &str) -> Result<PathBuf, BlobStoreError> {
        let (directory, rest) = digest_hex
            .split_at_checked(2)
            .ok_or(BlobStoreError::Missing)?;
        Ok(self.root.join("sha256").join(directory).join(rest))
    }
}

fn is_lower_hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Whether the store gives this name to a staging file.
fn is_staging_name(name: &str) -> bool {
    let id = name.strip_prefix("probe-").or_else(|| {
        name.strip_suffix(".part").and_then(|name| {
            name.strip_prefix("ratatoskr-chatgpt-")
                .or_else(|| name.strip_prefix("wrapped-"))
        })
    });
    id.is_some_and(|id| Uuid::try_parse(id).is_ok())
}

/// The metadata of a listed entry, or `None` when it went since the folder was read.
fn present(
    metadata: std::io::Result<std::fs::Metadata>,
) -> Result<Option<std::fs::Metadata>, BlobStoreError> {
    match metadata {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(BlobStoreError::Unavailable(error)),
    }
}

/// Classifies a failed read. An object that is not there reads as missing; any other failure
/// (a refused read, a device error) says nothing about the object, so it is the retryable
/// storage fault and never "missing" (XR-021 CONTRACTS.md R3-04 rule 2).
fn read_failure(error: std::io::Error) -> BlobStoreError {
    match error.kind() {
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory => BlobStoreError::Missing,
        _ => BlobStoreError::Unavailable(error),
    }
}

/// Writes the whole stream into `part` and returns its digest and length.
async fn write_part(part: &Path, mut stream: ByteStream) -> Result<(String, u64), BlobStoreError> {
    use tokio::io::AsyncWriteExt as _;

    let file = tokio::fs::File::create(part)
        .await
        .map_err(BlobStoreError::Unavailable)?;
    let mut writer = tokio::io::BufWriter::new(file);
    let mut hasher = sha2::Sha256::new();
    let mut total: u64 = 0;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(BlobStoreError::Stream)?;
        hasher.update(&chunk);
        total = total.saturating_add(chunk.len() as u64);
        writer
            .write_all(&chunk)
            .await
            .map_err(BlobStoreError::Unavailable)?;
    }
    writer.flush().await.map_err(BlobStoreError::Unavailable)?;
    Ok((hex::encode(hasher.finalize()), total))
}

/// Gives the bytes of `part` their final address.
///
/// Publish is create-new: an existing digest is never rewritten, so identical bytes deduplicate
/// onto the same immutable object. Its file becomes new, because the caller has no row for it yet
/// and [`BlobSweeper`](crate::blob_sweep::BlobSweeper) goes by the age.
async fn publish_part(part: &Path, root: &Path, hex: &str) -> Result<(), BlobStoreError> {
    let Some((directory, remainder)) = hex.split_at_checked(2) else {
        return Err(BlobStoreError::Missing);
    };
    let folder = root.join("sha256").join(directory);
    tokio::fs::create_dir_all(&folder)
        .await
        .map_err(BlobStoreError::Unavailable)?;
    let destination = folder.join(remainder);
    match tokio::fs::hard_link(part, &destination).await {
        Ok(()) => return Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(BlobStoreError::Unavailable(error)),
    }
    let renewed = tokio::task::spawn_blocking(move || {
        std::fs::File::open(destination).and_then(|file| file.set_modified(SystemTime::now()))
    })
    .await
    .map_err(|error| BlobStoreError::Unavailable(std::io::Error::other(error)))?;
    match renewed {
        Ok(()) => Ok(()),
        // Erased since. Whoever registers the blob proves under its lock that it is there.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(BlobStoreError::Unavailable(error)),
    }
}

impl BlobBackend for LocalFsBackend {
    fn holds(&self, digest_hex: &str) -> bool {
        self.digest_path(digest_hex)
            .is_ok_and(|path| path.is_file())
    }

    fn stored(&self, digest_hex: &str) -> Result<(u64, SystemTime), BlobStoreError> {
        let metadata =
            std::fs::symlink_metadata(self.digest_path(digest_hex)?).map_err(read_failure)?;
        let written = metadata.modified().map_err(BlobStoreError::Unavailable)?;
        Ok((metadata.len(), written))
    }

    fn renew(&self, digest_hex: &str, written: SystemTime) -> Result<(), BlobStoreError> {
        std::fs::File::open(self.digest_path(digest_hex)?)
            .and_then(|file| file.set_modified(written))
            .map_err(read_failure)
    }

    fn is_zip(&self, digest_hex: &str) -> Result<bool, BlobStoreError> {
        use std::io::Read as _;

        let mut head = Vec::new();
        std::fs::File::open(self.digest_path(digest_hex)?)
            .and_then(|file| file.take(4).read_to_end(&mut head))
            .map_err(read_failure)?;
        Ok(matches!(head.as_slice(), b"PK\x03\x04" | b"PK\x05\x06"))
    }

    fn folders(&self) -> Result<Listing<String>, BlobStoreError> {
        let (mut names, mut unrecognized) = (Vec::new(), 0);
        for entry in std::fs::read_dir(self.root.join("sha256")).map_err(read_failure)? {
            let entry = entry.map_err(BlobStoreError::Unavailable)?;
            let is_folder = entry
                .file_type()
                .map_err(BlobStoreError::Unavailable)?
                .is_dir();
            match entry.file_name().into_string() {
                Ok(name) if is_folder && is_lower_hex(&name, 2) => names.push(name),
                _ => unrecognized += 1,
            }
        }
        Ok(Listing {
            names,
            unrecognized,
        })
    }

    fn objects(&self, folder: &str) -> Result<Listing<(String, SystemTime)>, BlobStoreError> {
        let (mut names, mut unrecognized) = (Vec::new(), 0);
        for entry in
            std::fs::read_dir(self.root.join("sha256").join(folder)).map_err(read_failure)?
        {
            let entry = entry.map_err(BlobStoreError::Unavailable)?;
            let Some(metadata) = present(entry.metadata())? else {
                continue;
            };
            let written = metadata.modified().map_err(BlobStoreError::Unavailable)?;
            match entry.file_name().into_string() {
                Ok(name) if metadata.is_file() && is_lower_hex(&name, 62) => {
                    names.push((format!("{folder}{name}"), written));
                }
                _ => unrecognized += 1,
            }
        }
        Ok(Listing {
            names,
            unrecognized,
        })
    }

    fn erase_staging(&self, limit: SystemTime) -> Result<ErasedStaging, BlobStoreError> {
        let mut outcome = ErasedStaging::default();
        let entries = match std::fs::read_dir(self.root.join("staging")) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(outcome),
            Err(error) => return Err(BlobStoreError::Unavailable(error)),
        };
        for entry in entries {
            let entry = entry.map_err(BlobStoreError::Unavailable)?;
            let Some(metadata) = present(entry.metadata())? else {
                continue;
            };
            let ours =
                metadata.is_file() && entry.file_name().to_str().is_some_and(is_staging_name);
            if !ours {
                outcome.unrecognized += 1;
            } else if metadata.modified().map_err(BlobStoreError::Unavailable)? < limit {
                std::fs::remove_file(entry.path()).map_err(BlobStoreError::Unavailable)?;
                outcome.erased += 1;
            }
        }
        Ok(outcome)
    }

    fn staging(&self) -> PathBuf {
        self.root.join("staging")
    }

    fn writable_probe(&self) -> BackendFuture<bool> {
        let staging = self.root.join("staging");
        Box::pin(async move {
            let file = staging.join(format!("probe-{}", Uuid::now_v7()));
            let written = async {
                tokio::fs::create_dir_all(&staging).await?;
                tokio::fs::write(&file, b"ratatoskr-chatgpt writability probe").await
            }
            .await;
            // A file that a full disk cut short must go too.
            let _ = tokio::fs::remove_file(&file).await;
            written.is_ok()
        })
    }

    fn receive(
        &self,
        media_type: MediaType,
        stream: ByteStream,
    ) -> BackendFuture<Result<BlobRef, BlobStoreError>> {
        let root = self.root.clone();
        let owner = self.owner.clone();
        Box::pin(async move {
            let staging = root.join("staging");
            tokio::fs::create_dir_all(&staging)
                .await
                .map_err(BlobStoreError::Unavailable)?;
            let part = staging.join(format!("ratatoskr-chatgpt-{}.part", Uuid::now_v7()));
            let published = async {
                let (hex, length_bytes) = write_part(&part, stream).await?;
                publish_part(&part, &root, &hex).await?;
                Ok((hex, length_bytes))
            }
            .await;
            // The part file dies with the attempt, whatever its end.
            let _ = tokio::fs::remove_file(&part).await;
            let (hex, length_bytes) = published?;
            Ok(BlobRef {
                owner_service: owner,
                digest: ContentDigest {
                    algorithm: DigestAlgorithm::Sha256,
                    hex: DigestHex::parse(&hex).map_err(|_| BlobStoreError::Missing)?,
                },
                media_type,
                length_bytes,
            })
        })
    }

    fn read_verified(&self, reference: BlobRef) -> BackendFuture<Result<PathBuf, BlobStoreError>> {
        let path = match self.locate(&reference) {
            Ok(path) => path,
            Err(error) => return Box::pin(async move { Err(error) }),
        };
        let expected_hex = reference.digest.hex.clone();
        let expected_length = reference.length_bytes;
        Box::pin(async move {
            use tokio::io::AsyncReadExt as _;

            let metadata = tokio::fs::metadata(&path).await.map_err(read_failure)?;
            if !metadata.is_file() || metadata.len() != expected_length {
                return Err(BlobStoreError::Missing);
            }

            let mut file = tokio::fs::File::open(&path).await.map_err(read_failure)?;
            let mut hasher = sha2::Sha256::new();
            let mut buffer = vec![0u8; 64 * 1024];
            loop {
                let read = file.read(&mut buffer).await.map_err(read_failure)?;
                if read == 0 {
                    break;
                }
                let Some(chunk) = buffer.get(..read) else {
                    return Err(BlobStoreError::Missing);
                };
                hasher.update(chunk);
            }
            let digest_hex = hex::encode(hasher.finalize());
            if digest_hex != expected_hex.as_str() {
                return Err(BlobStoreError::Missing);
            }
            Ok(path)
        })
    }

    fn locate(&self, reference: &BlobRef) -> Result<PathBuf, BlobStoreError> {
        let path = self.content_path(reference)?;
        match std::fs::metadata(&path) {
            Ok(metadata) if metadata.is_file() => Ok(path),
            Ok(_) => Err(BlobStoreError::Missing),
            Err(error) => Err(read_failure(error)),
        }
    }

    fn erase(&self, reference: BlobRef) -> BackendFuture<Result<(), BlobStoreError>> {
        let path = match self.content_path(&reference) {
            Ok(path) => path,
            Err(error) => return Box::pin(async move { Err(error) }),
        };
        let object_root = self.root.join("sha256");
        let hex = reference.digest.hex.as_str();
        let Some((directory, remainder)) = hex.split_at_checked(2) else {
            return Box::pin(async { Err(BlobStoreError::Missing) });
        };
        let relative_path = PathBuf::from(directory).join(remainder);
        Box::pin(async move {
            use tokio::io::AsyncReadExt as _;

            let metadata = match tokio::fs::symlink_metadata(&path).await {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(BlobStoreError::Unavailable(error)),
            };
            if !metadata.file_type().is_file() || metadata.len() != reference.length_bytes {
                return Err(BlobStoreError::Missing);
            }

            let canonical_root = tokio::fs::canonicalize(&object_root)
                .await
                .map_err(|_| BlobStoreError::Missing)?;
            let canonical_path = tokio::fs::canonicalize(&path)
                .await
                .map_err(|_| BlobStoreError::Missing)?;
            if canonical_path != canonical_root.join(relative_path) {
                return Err(BlobStoreError::Missing);
            }

            let mut file = tokio::fs::File::open(&path)
                .await
                .map_err(|_| BlobStoreError::Missing)?;
            let mut hasher = sha2::Sha256::new();
            let mut buffer = vec![0u8; 64 * 1024];
            loop {
                let read = file
                    .read(&mut buffer)
                    .await
                    .map_err(|_| BlobStoreError::Missing)?;
                if read == 0 {
                    break;
                }
                let Some(chunk) = buffer.get(..read) else {
                    return Err(BlobStoreError::Missing);
                };
                hasher.update(chunk);
            }
            if hex::encode(hasher.finalize()) != reference.digest.hex.as_str() {
                return Err(BlobStoreError::Missing);
            }
            drop(file);
            tokio::fs::remove_file(path)
                .await
                .map_err(BlobStoreError::Unavailable)
        })
    }
}
