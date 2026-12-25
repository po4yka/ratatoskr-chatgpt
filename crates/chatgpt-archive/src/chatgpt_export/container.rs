//! The archive of an export: one ZIP, or a ZIP that wraps other ZIP files.
//!
//! An inner archive is copied into a private file without a name, because a compressed entry cannot
//! be read from the middle. One level is opened, and every archive counts against the same limits.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::{FileExt as _, OpenOptionsExt as _};
use std::path::Path;
use std::sync::Arc;

use uuid::Uuid;

use super::files::leading_id;
use crate::archive::inspect_opened;
use crate::{ArchiveEntry, ArchiveIntakeError, ArchiveLimits, BlobStoreError, EntryKind};

/// Why the archive as a whole could not be read.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ContainerError {
    /// The archive breaks a rule for hostile input. Another attempt ends the same way.
    #[error("the archive was refused")]
    Refused(#[from] ArchiveIntakeError),
    /// Nothing in the archive looks like the export.
    #[error("the archive is not the described export")]
    Unrecognized,
    /// The device failed, which says nothing about the archive.
    #[error("the archive could not be read")]
    Device(#[from] io::Error),
}

impl From<ContainerError> for crate::reparse::ReparseError {
    fn from(error: ContainerError) -> Self {
        match error {
            ContainerError::Refused(error) => Self::Intake(error),
            ContainerError::Unrecognized => Self::Conflict,
            ContainerError::Device(error) => Self::Blob(BlobStoreError::Unavailable(error)),
        }
    }
}

/// A file that several readers share, each with a position of its own.
#[derive(Debug, Clone)]
pub(super) struct SharedFile {
    file: Arc<File>,
    length: u64,
    position: u64,
}

impl SharedFile {
    fn new(file: File) -> io::Result<Self> {
        Ok(Self {
            length: file.metadata()?.len(),
            file: Arc::new(file),
            position: 0,
        })
    }
}

impl Read for SharedFile {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let read = self.file.read_at(buffer, self.position)?;
        self.position = self
            .position
            .saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
        Ok(read)
    }
}

impl Seek for SharedFile {
    fn seek(&mut self, target: SeekFrom) -> io::Result<u64> {
        let position = match target {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::End(offset) => self.length.checked_add_signed(offset),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
        };
        self.position = position.ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.position)
    }
}

/// One opened archive of the export.
#[derive(Debug)]
pub(super) struct Part {
    pub(super) archive: zip::ZipArchive<SharedFile>,
    pub(super) entries: Vec<ArchiveEntry>,
}

/// Opens `path` and each archive it wraps. The second value counts the wrapped ones that are
/// damaged.
pub(super) fn open(
    path: &Path,
    limits: &ArchiveLimits,
    staging: &Path,
) -> Result<(Vec<Part>, u64), ContainerError> {
    let mut left = limits.clone();
    let outer = part(SharedFile::new(File::open(path)?)?, &mut left)?;
    let wrapped: Vec<(usize, u64)> = outer
        .entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.kind != EntryKind::Directory && is_wrapped(&entry.path))
        .map(|(index, entry)| (index, entry.decompressed_bytes))
        .collect();
    let mut parts = vec![outer];
    let mut damaged = 0;
    for (index, declared) in wrapped {
        let mut archive = match parts.first() {
            Some(outer) => outer.archive.clone(),
            None => break,
        };
        let copied = match archive.by_index(index) {
            Ok(entry) => unnamed_copy(entry, declared, staging)?,
            Err(zip::result::ZipError::Io(error)) if !is_damage(&error) => {
                return Err(error.into());
            }
            Err(_) => None,
        };
        let opened = match copied {
            Some(file) => part(file, &mut left),
            None => Err(ArchiveIntakeError::UnsupportedFormat.into()),
        };
        match opened {
            Ok(opened) => parts.push(opened),
            Err(ContainerError::Refused(ArchiveIntakeError::UnsupportedFormat)) => damaged += 1,
            Err(error) => return Err(error),
        }
    }
    Ok((parts, damaged))
}

/// Whether an entry is a part of the export. A ZIP file that a person uploaded has a provider id
/// in its name and stays closed.
fn is_wrapped(path: &str) -> bool {
    let name = base_name(path);
    leading_id(name).is_none() && has_extension(name, "zip")
}

/// The file name without its folders.
pub(super) fn base_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or_default()
}

pub(super) fn has_extension(name: &str, extension: &str) -> bool {
    Path::new(name)
        .extension()
        .is_some_and(|found| found.eq_ignore_ascii_case(extension))
}

/// Inspects one archive and takes what it declares from the limits that are `left`.
fn part(file: SharedFile, left: &mut ArchiveLimits) -> Result<Part, ContainerError> {
    let mut archive = match zip::ZipArchive::new(file) {
        Ok(archive) => archive,
        Err(zip::result::ZipError::Io(error)) if !is_damage(&error) => return Err(error.into()),
        Err(_) => return Err(ArchiveIntakeError::UnsupportedFormat.into()),
    };
    let inventory = inspect_opened(&mut archive, left)?;
    left.max_entries = left
        .max_entries
        .saturating_sub(u32::try_from(inventory.entries.len()).unwrap_or(u32::MAX));
    left.max_decompressed_bytes = left
        .max_decompressed_bytes
        .saturating_sub(inventory.decompressed_bytes);
    Ok(Part {
        archive,
        entries: inventory.entries,
    })
}

/// Copies an entry into a file that has no name, so nothing stays behind when the process ends.
/// `None` when the entry is damaged or is not as long as it declares.
fn unnamed_copy(
    entry: impl Read,
    declared: u64,
    staging: &Path,
) -> Result<Option<SharedFile>, io::Error> {
    std::fs::create_dir_all(staging)?;
    let path = staging.join(format!("wrapped-{}.part", Uuid::now_v7()));
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    std::fs::remove_file(&path)?;
    let mut entry = entry.take(declared.saturating_add(1));
    let mut writer = io::BufWriter::with_capacity(64 * 1024, &file);
    match io::copy(&mut entry, &mut writer) {
        Ok(copied) if copied == declared => {}
        Ok(_) => return Ok(None),
        Err(error) if is_damage(&error) => return Ok(None),
        Err(error) => return Err(error),
    }
    writer
        .into_inner()
        .map_err(io::IntoInnerError::into_error)?;
    SharedFile::new(file).map(Some)
}

/// Whether the bytes of an entry caused `error`. Any other failure comes from the device.
pub(crate) fn is_damage(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput | io::ErrorKind::UnexpectedEof
    )
}
