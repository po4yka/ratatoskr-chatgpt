//! Reads the export from its raw archive, one conversation or file per request.
//!
//! The reader owns the archive on a blocking thread and answers one request at a time. The importer
//! asks for the next item only after it stored the last one, so exactly one conversation is in
//! memory whatever the size of the export.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::PathBuf;

use bytes::Bytes;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use super::container::{
    self, ContainerError, Part, SharedFile, base_name, has_extension, is_damage,
};
use super::files::{FileBytes, leading_id};
use super::records::{Record, Records};
use super::{ExportedConversation, FileKind, FileReference, Findings, conversation, escapes};
use crate::{ArchiveLimits, EntryKind};

/// The largest list of names or parts that is read.
const MAX_LIST_BYTES: u64 = 16 * 1024 * 1024;
const FILE_CHUNK_BYTES: usize = 64 * 1024;

/// Files of the export that are known and not imported: a rendered copy of the conversations, and
/// what belongs to the account and not to a conversation.
const RAW_ONLY_FILES: &[&str] = &[
    "chat.html",
    "group_chats.json",
    "message_feedback.json",
    "model_comparisons.json",
    "shared_conversations.json",
    "shopping.json",
    "sora.json",
    "user.json",
    "user_settings.json",
];

/// One thing the reader found.
#[derive(Debug)]
pub(crate) enum Item {
    Conversation(Box<ExportedConversation>),
    /// A file that no conversation names.
    File(FileReference),
    /// What was met and not stored.
    Findings(Findings),
}

type Chunk = Result<Bytes, std::io::Error>;

enum Request {
    Next(oneshot::Sender<Result<Option<Item>, ContainerError>>),
    File {
        id: String,
        chunks: mpsc::Sender<Chunk>,
    },
}

/// The importer's side of the reader.
#[derive(Debug)]
pub(crate) struct ExportStream {
    requests: mpsc::Sender<Request>,
}

impl ExportStream {
    /// Starts to read the verified archive at `path`. The thread ends when this value is dropped.
    pub(crate) fn open(path: PathBuf, limits: ArchiveLimits, staging: PathBuf) -> Self {
        let (requests, incoming) = mpsc::channel(1);
        tokio::task::spawn_blocking(move || {
            let mut answers = Answers(incoming);
            match container::open(&path, &limits, &staging) {
                Ok((parts, damaged)) => {
                    let limit = usize::try_from(limits.max_record_bytes).unwrap_or(usize::MAX);
                    let mut reader = Reader::new(parts, limit, answers);
                    match reader.read(damaged) {
                        Ok(()) => while reader.answer(Ok(None)) {},
                        Err(error) => {
                            let _delivered = reader.answer(Err(error));
                        }
                    }
                }
                Err(error) => {
                    let _delivered = answers.give(Err(error), |_, _| {});
                }
            }
        });
        Self { requests }
    }

    /// The next item, or `None` at the end of the export.
    ///
    /// # Errors
    ///
    /// Returns [`ContainerError`] when the archive cannot be read, or when the reader stopped.
    pub(crate) async fn next(&mut self) -> Result<Option<Item>, ContainerError> {
        let stopped = || std::io::Error::other("the export reader stopped");
        let (sender, receiver) = oneshot::channel();
        self.requests
            .send(Request::Next(sender))
            .await
            .map_err(|_| stopped())?;
        receiver.await.map_err(|_| stopped())?
    }

    /// The bytes of a file that the reader reported as present, to be read before the next item.
    pub(crate) async fn file(
        &mut self,
        id: &str,
    ) -> Result<
        impl futures_core::Stream<Item = Chunk> + Unpin + Send + 'static + use<>,
        ContainerError,
    > {
        let (chunks, mut incoming) = mpsc::channel(4);
        self.requests
            .send(Request::File {
                id: id.to_owned(),
                chunks,
            })
            .await
            .map_err(|_| std::io::Error::other("the export reader stopped"))?;
        Ok(futures_util::stream::poll_fn(move |context| {
            incoming.poll_recv(context)
        }))
    }
}

/// The requests of the importer.
struct Answers(mpsc::Receiver<Request>);

impl Answers {
    /// Answers the next request for an item with `result`, and each request for a file before it
    /// with `send`. `false` when nobody listens any longer.
    fn give(
        &mut self,
        result: Result<Option<Item>, ContainerError>,
        mut send: impl FnMut(&str, &mpsc::Sender<Chunk>),
    ) -> bool {
        loop {
            match self.0.blocking_recv() {
                Some(Request::Next(sender)) => return sender.send(result).is_ok(),
                Some(Request::File { id, chunks }) => send(&id, &chunks),
                None => return false,
            }
        }
    }
}

/// The entry that holds the bytes of one provider id.
#[derive(Debug, Clone, Copy)]
struct StoredFile {
    part: usize,
    index: usize,
    /// Checksum and length, which tell two copies from two versions.
    content: (u32, u64),
    ambiguous: bool,
}

/// What the entries of all parts are.
#[derive(Debug, Default)]
struct Contents {
    conversations: Vec<(usize, usize)>,
    files: BTreeMap<String, StoredFile>,
    manifests: Vec<(usize, usize)>,
    name_lists: Vec<(usize, usize)>,
    /// The base name of every entry, in lower case.
    names: BTreeSet<String>,
    unknown: u64,
}

struct Reader {
    parts: Vec<Part>,
    limit: usize,
    answers: Answers,
    files: BTreeMap<String, StoredFile>,
    names: BTreeMap<String, String>,
    /// The files that were reported already.
    reported: BTreeSet<String>,
    /// Whether something said that this is the export: a list of conversations, a manifest or a
    /// file with a provider id.
    recognized: bool,
}

impl Reader {
    const fn new(parts: Vec<Part>, limit: usize, answers: Answers) -> Self {
        Self {
            parts,
            limit,
            answers,
            files: BTreeMap::new(),
            names: BTreeMap::new(),
            reported: BTreeSet::new(),
            recognized: false,
        }
    }

    fn answer(&mut self, result: Result<Option<Item>, ContainerError>) -> bool {
        let Self {
            parts,
            answers,
            files,
            ..
        } = self;
        answers.give(result, |id, chunks| {
            if let (Some(stored), false) = (files.get(id), chunks.is_closed()) {
                send_file(parts, *stored, chunks);
            }
        })
    }

    fn emit(&mut self, item: Item) -> bool {
        self.answer(Ok(Some(item)))
    }

    /// Reads the whole export. It ends early when nobody listens any longer.
    fn read(&mut self, damaged: u64) -> Result<(), ContainerError> {
        let mut contents = self.contents()?;
        if contents.conversations.is_empty()
            && contents.files.is_empty()
            && contents.manifests.is_empty()
        {
            return Err(ContainerError::Unrecognized);
        }
        let mut findings = Findings {
            unknown_files: contents.unknown,
            unreadable_files: damaged,
            ..Findings::default()
        };
        self.recognized = !contents.files.is_empty() || !contents.manifests.is_empty();
        self.files = std::mem::take(&mut contents.files);
        for place in &contents.manifests {
            match self.list(*place)? {
                Some(manifest) => {
                    findings.missing_parts = findings
                        .missing_parts
                        .saturating_add(missing_parts(&manifest, &contents.names));
                }
                None => findings.unreadable_files += 1,
            }
        }
        for place in &contents.name_lists {
            match self.list(*place)? {
                Some(Value::Object(names)) => self.names.extend(original_names(names)),
                Some(_) => findings.unknown_files += 1,
                None => findings.unreadable_files += 1,
            }
        }
        if !self.emit(Item::Findings(findings)) {
            return Ok(());
        }
        for place in contents.conversations {
            if !self.conversations(place)? {
                return Ok(());
            }
        }
        if !self.recognized {
            return Err(ContainerError::Unrecognized);
        }
        let unnamed: Vec<String> = self
            .files
            .keys()
            .filter(|id| !self.reported.contains(*id))
            .cloned()
            .collect();
        for id in unnamed {
            let file = self.with_bytes(FileReference::new(id, FileKind::Unknown));
            if !self.emit(Item::File(file)) {
                return Ok(());
            }
        }
        Ok(())
    }

    /// Sorts every entry by its name.
    fn contents(&mut self) -> Result<Contents, ContainerError> {
        let mut contents = Contents::default();
        for (part_index, part) in self.parts.iter_mut().enumerate() {
            for (index, entry) in part.entries.iter().enumerate() {
                let name = base_name(&entry.path);
                let lower = name.to_ascii_lowercase();
                // A folder that macOS packed again holds its own files beside the export.
                if entry.kind == EntryKind::Directory
                    || lower.starts_with("._")
                    || lower == ".ds_store"
                {
                    continue;
                }
                let place = (part_index, index);
                if let Some(id) = leading_id(name) {
                    let content = content_mark(&mut part.archive, index)?
                        .unwrap_or((0, entry.decompressed_bytes));
                    contents
                        .files
                        .entry(id.to_owned())
                        .and_modify(|stored| stored.ambiguous |= stored.content != content)
                        .or_insert(StoredFile {
                            part: part_index,
                            index,
                            content,
                            ambiguous: false,
                        });
                } else if lower == "export_manifest.json" {
                    contents.manifests.push(place);
                } else if lower == "conversation_asset_file_names.json" {
                    contents.name_lists.push(place);
                } else if lower.starts_with("conversations") && has_extension(&lower, "json") {
                    contents.conversations.push(place);
                } else if !(RAW_ONLY_FILES.contains(&lower.as_str())
                    || part_index == 0 && has_extension(&lower, "zip"))
                {
                    contents.unknown = contents.unknown.saturating_add(1);
                }
                contents.names.insert(lower);
            }
        }
        Ok(contents)
    }

    /// A small JSON document, or `None` when it is damaged or too large.
    fn list(&self, (part, index): (usize, usize)) -> Result<Option<Value>, ContainerError> {
        let Some(part) = self.parts.get(part) else {
            return Ok(None);
        };
        let mut archive = part.archive.clone();
        let mut bytes = Vec::new();
        let read = match archive.by_index(index) {
            Ok(entry) => entry.take(MAX_LIST_BYTES + 1).read_to_end(&mut bytes),
            Err(zip::result::ZipError::Io(error)) => Err(error),
            Err(_) => return Ok(None),
        };
        match read {
            Ok(length) if u64::try_from(length).is_ok_and(|length| length <= MAX_LIST_BYTES) => {
                escapes::repair(&mut bytes);
                Ok(serde_json::from_slice(&bytes).ok())
            }
            Ok(_) => Ok(None),
            Err(error) if is_damage(&error) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Reads one file of conversations. `false` when nobody listens any longer.
    fn conversations(&mut self, (part, index): (usize, usize)) -> Result<bool, ContainerError> {
        let Some((mut archive, declared)) = self.parts.get(part).and_then(|part| {
            let entry = part.entries.get(index)?;
            Some((part.archive.clone(), entry.decompressed_bytes))
        }) else {
            return Ok(true);
        };
        let entry = match archive.by_index(index) {
            Ok(entry) => entry,
            Err(zip::result::ZipError::Io(error)) if !is_damage(&error) => {
                return Err(error.into());
            }
            Err(_) => return Ok(self.emit(unreadable_record())),
        };
        // An entry that delivers more than it declared is cut, and is then not whole.
        let mut records = Records::new(entry.take(declared.saturating_add(1)), self.limit);
        loop {
            let item = match records.next() {
                Ok(Some(record)) => self.item_of(record),
                Ok(None) => {
                    self.recognized |= records.is_array();
                    return Ok(true);
                }
                Err(error) if is_damage(&error) => return Ok(self.emit(unreadable_record())),
                Err(error) => return Err(error.into()),
            };
            if !self.emit(item) {
                return Ok(false);
            }
        }
    }

    fn item_of(&mut self, record: Record) -> Item {
        let Record::Bytes(mut bytes) = record else {
            return unreadable_record();
        };
        let replaced = escapes::repair(&mut bytes);
        let value = serde_json::from_slice::<Value>(&bytes);
        drop(bytes);
        let Some(mut exported) = value.ok().and_then(conversation::parse) else {
            return unreadable_record();
        };
        exported.findings.replaced_characters = replaced;
        exported.files = std::mem::take(&mut exported.files)
            .into_iter()
            .filter(|file| !self.reported.contains(&file.id))
            .map(|file| self.with_bytes(file))
            .collect();
        for file in &exported.files {
            self.reported.insert(file.id.clone());
        }
        Item::Conversation(Box::new(exported))
    }

    /// Adds what the archive knows about a file.
    fn with_bytes(&self, mut file: FileReference) -> FileReference {
        if file.name.is_none() {
            file.name = self.names.get(&file.id).cloned();
        }
        file.bytes = match self.files.get(&file.id) {
            None => FileBytes::Missing,
            Some(stored) if stored.ambiguous => FileBytes::Ambiguous,
            Some(_) => FileBytes::Present,
        };
        file
    }
}

/// The checksum and length that an entry declares, or `None` when it is damaged.
fn content_mark(
    archive: &mut zip::ZipArchive<SharedFile>,
    index: usize,
) -> Result<Option<(u32, u64)>, ContainerError> {
    match archive.by_index_raw(index) {
        Ok(raw) => Ok(Some((raw.crc32(), raw.size()))),
        Err(zip::result::ZipError::Io(error)) if !is_damage(&error) => Err(error.into()),
        Err(_) => Ok(None),
    }
}

/// Sends the bytes of one entry. A failure goes to the receiver, which then stores nothing.
fn send_file(parts: &[Part], stored: StoredFile, chunks: &mpsc::Sender<Chunk>) {
    let Some(part) = parts.get(stored.part) else {
        return;
    };
    let mut archive = part.archive.clone();
    let sent = (|| -> std::io::Result<()> {
        let declared = stored.content.1;
        let mut entry = archive
            .by_index(stored.index)
            .map_err(|error| match error {
                zip::result::ZipError::Io(error) => error,
                _ => std::io::ErrorKind::InvalidData.into(),
            })?
            .take(declared.saturating_add(1));
        let mut total = 0_u64;
        let mut buffer = vec![0_u8; FILE_CHUNK_BYTES];
        loop {
            let read = entry.read(&mut buffer)?;
            let Some(chunk) = buffer.get(..read).filter(|chunk| !chunk.is_empty()) else {
                break;
            };
            total = total.saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
            if chunks
                .blocking_send(Ok(Bytes::copy_from_slice(chunk)))
                .is_err()
            {
                return Ok(());
            }
        }
        if total == declared {
            Ok(())
        } else {
            Err(std::io::ErrorKind::InvalidData.into())
        }
    })();
    if let Err(error) = sent {
        let _delivered = chunks.blocking_send(Err(error));
    }
}

/// The names that people gave their files, by file id.
fn original_names(names: serde_json::Map<String, Value>) -> impl Iterator<Item = (String, String)> {
    names.into_iter().filter_map(|(file, name)| match name {
        Value::String(name) => Some((leading_id(base_name(&file))?.to_owned(), name)),
        _ => None,
    })
}

fn unreadable_record() -> Item {
    Item::Findings(Findings {
        unreadable_records: 1,
        ..Findings::default()
    })
}

/// How many files the manifest lists that no archive of this export holds.
///
/// Public sources name the key `logical_files` and not its shape, so each text below it that is a
/// file name counts. A list may name a document that is split into numbered files.
fn missing_parts(manifest: &Value, names: &BTreeSet<String>) -> u64 {
    let mut listed = BTreeSet::new();
    collect_names(manifest.get("logical_files"), &mut listed);
    let missing = listed
        .iter()
        .filter(|name| {
            let split = name
                .strip_suffix(".json")
                .map(|stem| format!("{stem}-"))
                .is_some_and(|stem| {
                    names
                        .range(stem.clone()..)
                        .next()
                        .is_some_and(|name| name.starts_with(&stem))
                });
            !names.contains(*name) && !split
        })
        .count();
    u64::try_from(missing).unwrap_or(u64::MAX)
}

fn collect_names(value: Option<&Value>, out: &mut BTreeSet<String>) {
    match value {
        Some(Value::String(text)) => {
            let name = base_name(text);
            if ["json", "zip", "html", "dat"]
                .iter()
                .any(|extension| has_extension(name, extension))
            {
                out.insert(name.to_ascii_lowercase());
            }
        }
        Some(Value::Array(values)) => {
            for value in values {
                collect_names(Some(value), out);
            }
        }
        Some(Value::Object(fields)) => {
            for (key, value) in fields {
                collect_names(Some(value), out);
                collect_names(Some(&Value::String(key.clone())), out);
            }
        }
        _ => {}
    }
}
