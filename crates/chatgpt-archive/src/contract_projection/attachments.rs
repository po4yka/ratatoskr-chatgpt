//! Puts the text of the attachments into a conversation.
//!
//! The export holds the files and never their extracted text, so only a file that is text itself
//! can be read here. A conversation is never lost to an attachment: what the fact cannot hold is
//! left out and named by a `withheld_part`.

use std::cmp::Reverse;

use ratatoskr_ai_archive_contracts::{AiContentPart, AiConversation, AiText};
use ratatoskr_identifiers::BlobRef;
use tokio::io::AsyncReadExt as _;

use super::{FactContent, ProjectionError, messages::withheld};
use crate::{BlobStore, BlobStoreError};

/// The kind of the withheld part that stands for an attachment.
pub(super) const KIND: &str = "attachment";

/// The most characters of a file name that the first line of an attachment repeats.
const NAME_CHARACTERS: usize = 255;

/// What an envelope adds to its conversation at most. The fit is decided from the conversation
/// alone, so the same conversation always gives the same fact, whatever import it comes from.
const ENVELOPE_BYTES: u64 = 4096;

/// The mark that some programs put before the first character of a UTF-8 file.
const BYTE_ORDER_MARK: char = '\u{feff}';

/// An attachment whose bytes are in the archive, and the place of the withheld part that stands for
/// it.
pub(super) struct Attachment {
    pub(super) message: usize,
    pub(super) part: usize,
    pub(super) name: Option<String>,
    pub(super) blob: BlobRef,
}

/// The beginning of a file that is text.
struct Head {
    /// The size of the whole text.
    bytes: u64,
    text: String,
}

/// Puts the text of the attachments into `conversation`, and returns whether any text was left out.
///
/// The largest files are left out first until the fact fits, of two equal ones the later. The
/// content digest of the conversation is out of date afterwards.
pub(super) async fn insert(
    conversation: &mut AiConversation,
    attachments: Vec<Attachment>,
    content: &FactContent<'_>,
) -> Result<bool, ProjectionError> {
    if attachments.is_empty() {
        return Ok(false);
    }
    let mut size = json_len(&*conversation)?;
    let limit = content.max_event_bytes.saturating_sub(ENVELOPE_BYTES);
    let mut left_out = false;
    let mut full = false;
    let mut texts = Vec::new();
    let mut smallest_first = attachments;
    smallest_first.sort_by_key(|entry| (entry.blob.length_bytes, entry.message, entry.part));
    for attachment in smallest_first {
        let Some(head) = head(content.blobs, &attachment.blob).await? else {
            continue;
        };
        // Every one after the first that did not fit is at least as large.
        if full {
            left_out = true;
            continue;
        }
        let Attachment {
            message,
            part,
            name,
            ..
        } = attachment;
        let placeholder = conversation
            .messages
            .get(message)
            .and_then(|message| message.parts.get(part));
        let (parts, whole) = text_parts(name.as_deref(), &head)?;
        // The withheld part goes away. A comma stands between two parts.
        let removed = json_len(&placeholder)? + 1;
        let mut added = 0;
        for part in &parts {
            added += json_len(part)? + 1;
        }
        let grown = (size + added).saturating_sub(removed);
        if grown > limit {
            full = true;
            left_out = true;
            continue;
        }
        size = grown;
        left_out |= !whole;
        texts.push((message, part, parts));
    }
    // From the back, so that the places before stay true.
    texts.sort_by_key(|(message, part, _)| Reverse((*message, *part)));
    for (message, part, parts) in texts {
        if let Some(message) = conversation.messages.get_mut(message)
            && part < message.parts.len()
        {
            message.parts.splice(part..=part, parts);
        }
    }
    Ok(left_out)
}

fn json_len(value: &impl serde::Serialize) -> Result<u64, serde_json::Error> {
    Ok(serde_json::to_vec(value)?.len() as u64)
}

/// The parts of one attachment and whether they hold all of it.
///
/// A text part holds at most [`AiText::MAX_LEN`] bytes. A longer attachment is cut at a character,
/// and a withheld part names the size of the rest.
fn text_parts(
    name: Option<&str>,
    head: &Head,
) -> Result<(Vec<AiContentPart>, bool), ProjectionError> {
    let mut text = match name.map(str::trim) {
        Some(name) if !name.is_empty() => {
            let name: String = name.chars().take(NAME_CHARACTERS).collect();
            format!("Attachment: {}\n", name.replace(char::is_control, " "))
        }
        _ => "Attachment without a name\n".to_owned(),
    };
    let end = head
        .text
        .floor_char_boundary(AiText::MAX_LEN.saturating_sub(text.len()));
    let start = head.text.get(..end).unwrap_or_default();
    // The contract takes no control character except line breaks and tabs.
    text.extend(start.chars().map(|character| match character {
        '\n' | '\r' | '\t' => character,
        other if other.is_ascii_control() => ' ',
        other => other,
    }));
    let mut parts = vec![AiContentPart::Text {
        text: AiText::parse(&text).map_err(|_| ProjectionError::Unrepresentable)?,
    }];
    let rest = head.bytes.saturating_sub(start.len() as u64);
    if rest > 0 {
        parts.push(withheld(KIND, rest));
    }
    Ok((parts, rest == 0))
}

/// The beginning of a file, or `None` when it is no text or its bytes are gone.
async fn head(store: &BlobStore, blob: &BlobRef) -> Result<Option<Head>, BlobStoreError> {
    let path = match store.resolve(blob) {
        Ok(path) => path,
        Err(BlobStoreError::Missing) => return Ok(None),
        Err(error) => return Err(error),
    };
    // One part holds no more, and the mark before the text does not count.
    let limit = (AiText::MAX_LEN + BYTE_ORDER_MARK.len_utf8()) as u64;
    let mut bytes = Vec::new();
    let file = tokio::fs::File::open(&path)
        .await
        .map_err(BlobStoreError::Unavailable)?;
    file.take(limit)
        .read_to_end(&mut bytes)
        .await
        .map_err(BlobStoreError::Unavailable)?;
    let Some((text, mark)) = plain_text(&bytes, blob.length_bytes > limit) else {
        return Ok(None);
    };
    let head = Head {
        bytes: blob.length_bytes.saturating_sub(mark),
        text: text.to_owned(),
    };
    // Only what still has its digest leaves the archive.
    match store.verify(blob).await {
        Ok(_) => Ok(Some(head)),
        Err(BlobStoreError::Missing) => Ok(None),
        Err(error) => Err(error),
    }
}

/// The text that `bytes` are, and the length of the mark before it. `cut` says that the file goes
/// on, so that its last character can be incomplete.
///
/// The bytes decide and not the name or the stated type. PDF and RTF can consist of plain
/// characters too, and they are no text for a reader.
fn plain_text(bytes: &[u8], cut: bool) -> Option<(&str, u64)> {
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) if cut && error.error_len().is_none() => {
            std::str::from_utf8(bytes.get(..error.valid_up_to())?).ok()?
        }
        Err(_) => return None,
    };
    let (text, mark) = text
        .strip_prefix(BYTE_ORDER_MARK)
        .map_or((text, 0), |text| (text, BYTE_ORDER_MARK.len_utf8() as u64));
    let document = ["%PDF-", "%!PS", "{\\rtf"];
    let is_text = !text.trim().is_empty()
        && !text.contains('\0')
        && !document.iter().any(|start| text.starts_with(start));
    is_text.then_some((text, mark))
}

#[cfg(test)]
mod tests {
    use super::plain_text;

    #[test]
    fn only_bytes_that_are_text_are_read_as_text() {
        for (bytes, cut, expected) in [
            (b"Clay".as_slice(), false, Some(("Clay", 0))),
            (b"\xef\xbb\xbfClay", false, Some(("Clay", 3))),
            (b"caf\xc3", true, Some(("caf", 0))),
            (b"caf\xc3", false, None),
            (b"caf\xc3(", true, None),
            (b"\xff\xfeC\0l\0", false, None),
            (b"a\0b", false, None),
            (b" \n", false, None),
            (b"", false, None),
            (b"%PDF-1.4", false, None),
            (b"{\\rtf1 Clay}", false, None),
        ] {
            assert_eq!(plain_text(bytes, cut), expected, "{bytes:?}");
        }
    }
}
