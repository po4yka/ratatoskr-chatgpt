//! The files of an export: the ids that messages name and the entries that hold the bytes.

use serde_json::Value;

/// The shortest run of characters after the prefix that is taken for a provider id. A name such as
/// `file-list.txt` is none.
const MIN_ID_CHARACTERS: usize = 16;

/// Who made a file, as far as the message says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileKind {
    Uploaded,
    GeneratedImage,
    Generated,
    Unknown,
}

/// Where the bytes of a file are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileBytes {
    /// The archive holds them, and the reader gives them on request.
    Present,
    Missing,
    /// Two entries with different content have this id.
    Ambiguous,
}

/// A file that a message names, or that the archive holds without a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileReference {
    pub(crate) id: String,
    pub(crate) name: Option<String>,
    pub(crate) media_type: Option<String>,
    pub(crate) kind: FileKind,
    pub(crate) bytes: FileBytes,
}

impl FileReference {
    pub(super) const fn new(id: String, kind: FileKind) -> Self {
        Self {
            id,
            name: None,
            media_type: None,
            kind,
            bytes: FileBytes::Missing,
        }
    }
}

/// The provider id that `text` starts with: `file-` or `file_` and a run of letters and digits.
pub(super) fn leading_id(text: &str) -> Option<&str> {
    let rest = text
        .strip_prefix("file-")
        .or_else(|| text.strip_prefix("file_"))?;
    let length = rest
        .find(|character: char| !character.is_ascii_alphanumeric())
        .unwrap_or(rest.len());
    (length >= MIN_ID_CHARACTERS)
        .then(|| text.get(.."file-".len() + length))
        .flatten()
}

/// The provider id inside a pointer such as `file-service://file-…` or `sediment://file_…`.
fn pointed_id(pointer: &str) -> Option<&str> {
    pointer
        .match_indices("file")
        .find_map(|(at, _)| pointer.get(at..).and_then(leading_id))
}

/// An attachment as the `attachments` of a message name it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NamedAttachment<'a> {
    pub(crate) id: &'a str,
    pub(crate) name: Option<&'a str>,
    pub(crate) media_type: Option<&'a str>,
    pub(crate) size: Option<u64>,
}

/// The attachments in the `attachments` of a message, each file id once. One without an id names no
/// file.
pub(crate) fn named(attachments: &Value) -> Vec<NamedAttachment<'_>> {
    let mut found: Vec<NamedAttachment<'_>> = Vec::new();
    for attachment in attachments.as_array().into_iter().flatten() {
        let field = |name: &str| attachment.get(name).and_then(Value::as_str);
        let Some(id) = field("id") else {
            continue;
        };
        let id = pointed_id(id).unwrap_or(id);
        if !found.iter().any(|file| file.id == id) {
            found.push(NamedAttachment {
                id,
                name: field("name"),
                media_type: field("mime_type").or_else(|| field("mimeType")),
                size: attachment.get("size").and_then(Value::as_u64),
            });
        }
    }
    found
}

/// The file ids that the pointers in `content` name at any depth, and whether each is of an image.
pub(crate) fn pointed(content: &Value) -> Vec<(String, bool)> {
    let mut pointers = Vec::new();
    collect_pointers(content, &mut pointers);
    pointers
        .into_iter()
        .map(|(pointer, image)| (pointed_id(pointer).unwrap_or(pointer).to_owned(), image))
        .collect()
}

/// The files that a message names: its attachments first, because they have names, and then every
/// pointer in the content at any depth.
pub(super) fn of_message(
    role: Option<&str>,
    content: &Value,
    attachments: Option<&Value>,
) -> Vec<FileReference> {
    let mut found: Vec<FileReference> = Vec::new();
    let kind = |image: bool| match (role, image) {
        (Some("user"), _) => FileKind::Uploaded,
        (Some("assistant" | "tool"), true) => FileKind::GeneratedImage,
        (Some("assistant" | "tool"), false) => FileKind::Generated,
        _ => FileKind::Unknown,
    };
    for attachment in attachments.map_or_else(Vec::new, named) {
        let image = attachment
            .media_type
            .is_some_and(|value| value.starts_with("image/"));
        found.push(FileReference {
            name: attachment.name.map(str::to_owned),
            media_type: attachment.media_type.map(str::to_owned),
            ..FileReference::new(attachment.id.to_owned(), kind(image))
        });
    }
    for (id, image) in pointed(content) {
        if !found.iter().any(|file| file.id == id) {
            found.push(FileReference::new(id, kind(image)));
        }
    }
    found
}

/// Every pointer below `value`, and whether it is the pointer of an image. The depth is bounded by
/// the parser that made `value`.
fn collect_pointers<'a>(value: &'a Value, out: &mut Vec<(&'a str, bool)>) {
    match value {
        Value::Array(values) => values.iter().for_each(|value| collect_pointers(value, out)),
        Value::Object(fields) => {
            let image =
                fields.get("content_type").and_then(Value::as_str) == Some("image_asset_pointer");
            for (key, value) in fields {
                match value {
                    Value::String(pointer) if key.ends_with("asset_pointer") => {
                        out.push((pointer, image));
                    }
                    Value::Array(values) if key.ends_with("asset_pointers") => {
                        for value in values {
                            match value {
                                Value::String(pointer) => out.push((pointer, false)),
                                value => collect_pointers(value, out),
                            }
                        }
                    }
                    value => collect_pointers(value, out),
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn an_id_ends_where_the_name_of_the_person_starts() {
        for (name, id) in [
            (
                "file-Aa11Bb22Cc33Dd44Ee55.dat",
                Some("file-Aa11Bb22Cc33Dd44Ee55"),
            ),
            (
                "file-Aa11Bb22Cc33Dd44Ee55-my rose.jpg",
                Some("file-Aa11Bb22Cc33Dd44Ee55"),
            ),
            (
                "file_0011223344556677889900aabbccddee",
                Some("file_0011223344556677889900aabbccddee"),
            ),
            ("file-list.txt", None),
            ("rose.jpg", None),
        ] {
            assert_eq!(leading_id(name), id, "{name}");
        }
    }

    #[test]
    fn a_pointer_is_found_at_any_depth_and_an_attachment_gives_the_name() {
        let found = of_message(
            Some("user"),
            &json!({"parts": [
                "text",
                {"content_type": "image_asset_pointer",
                 "asset_pointer": "file-service://file-Aa11Bb22Cc33Dd44Ee55"},
                {"audio_asset_pointer": {
                    "asset_pointer": "sediment://file_0011223344556677889900aabbccddee"},
                 "video_container_asset_pointer": null}
            ]}),
            Some(&json!([{"id": "file-Aa11Bb22Cc33Dd44Ee55", "name": "rose.jpg"}])),
        );
        let ids: Vec<_> = found
            .iter()
            .map(|file| (file.id.as_str(), file.name.as_deref()))
            .collect();
        assert_eq!(
            ids,
            [
                ("file-Aa11Bb22Cc33Dd44Ee55", Some("rose.jpg")),
                ("file_0011223344556677889900aabbccddee", None)
            ]
        );
    }
}
