//! The content of one message as ordered parts.
//!
//! The kind of a part decides what may leave the archive: only `text` does. The reasoning of the
//! model, the calls and the output of tools and the repeated instructions have kinds of their own.

use serde_json::{Value, json};

use crate::{ContentPartKind, ParsedContentPart};

/// Who wrote a message, as far as it decides the kind of its text.
#[derive(Debug, Clone, Copy)]
pub(super) struct Author<'a> {
    pub(super) role: Option<&'a str>,
    /// Whom an answer is for: `all`, or the name of a tool.
    pub(super) recipient: Option<&'a str>,
}

impl Author<'_> {
    /// The kind of plain text from this author.
    fn text_kind(self) -> ContentPartKind {
        match self.role {
            Some("tool") => ContentPartKind::ToolResult,
            Some("assistant") if self.recipient.is_some_and(|name| name != "all") => {
                ContentPartKind::ToolCall
            }
            _ => ContentPartKind::Text,
        }
    }

    /// The kind of something this parser does not know. What a tool wrote stays its output.
    fn unknown_kind(self) -> ContentPartKind {
        match self.text_kind() {
            ContentPartKind::Text => ContentPartKind::Unknown,
            kind => kind,
        }
    }
}

/// The parts of `content` and how many values this parser does not know.
pub(super) fn parts(author: Author<'_>, content: Value) -> (Vec<ParsedContentPart>, u64) {
    let mut parts = Parts {
        found: Vec::new(),
        unknown: 0,
    };
    let field = |name: &str| content.get(name).and_then(Value::as_str);
    match field("content_type") {
        Some("text" | "multimodal_text") => {
            parts.count_other_fields(&content, &["content_type", "parts"]);
            if let Some(values) = content.get("parts").and_then(Value::as_array) {
                for value in values {
                    parts.element(author, value);
                }
            }
        }
        Some("code") if matches!(author.text_kind(), ContentPartKind::Text) => {
            parts.count_other_fields(
                &content,
                &["content_type", "language", "text", "response_format_name"],
            );
            parts.text(author, field("text").unwrap_or_default());
        }
        Some("code") => parts.push(author.text_kind(), content),
        Some("execution_output") => parts.push(ContentPartKind::ToolResult, content),
        Some(kind) if kind.starts_with("tether_") => {
            parts.push(ContentPartKind::ToolResult, content);
        }
        Some("thoughts" | "reasoning_recap") => parts.push(ContentPartKind::Thinking, content),
        Some("user_editable_context") => parts.push(ContentPartKind::Context, content),
        _ if content.is_null() => {}
        _ => parts.unknown(author, content),
    }
    (parts.found, parts.unknown)
}

struct Parts {
    found: Vec<ParsedContentPart>,
    unknown: u64,
}

impl Parts {
    fn push(&mut self, kind: ContentPartKind, payload: Value) {
        self.found.push(ParsedContentPart {
            ordinal: self.found.len(),
            kind,
            payload,
        });
    }

    /// The provider writes an empty text where there is none, and that is no part.
    fn text(&mut self, author: Author<'_>, text: &str) {
        if !text.is_empty() {
            self.push(author.text_kind(), json!(text));
        }
    }

    fn unknown(&mut self, author: Author<'_>, value: Value) {
        self.unknown = self.unknown.saturating_add(1);
        self.push(author.unknown_kind(), value);
    }

    /// Fields beside the known ones are kept together, as one part of an unknown kind.
    fn count_other_fields(&mut self, content: &Value, known: &[&str]) {
        let other: serde_json::Map<String, Value> = content
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(key, value)| !known.contains(&key.as_str()) && !value.is_null())
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        if !other.is_empty() {
            self.unknown = self
                .unknown
                .saturating_add(u64::try_from(other.len()).unwrap_or(u64::MAX));
            self.push(ContentPartKind::Unknown, Value::Object(other));
        }
    }

    fn element(&mut self, author: Author<'_>, value: &Value) {
        if let Value::String(text) = value {
            return self.text(author, text);
        }
        match value.get("content_type").and_then(Value::as_str) {
            Some("image_asset_pointer") => self.push(ContentPartKind::Image, value.clone()),
            Some("audio_transcription") if value.get("text").is_some_and(Value::is_string) => {
                let text = value.get("text").and_then(Value::as_str);
                self.text(author, text.unwrap_or_default());
            }
            Some(kind) if kind.ends_with("asset_pointer") => {
                self.push(ContentPartKind::File, value.clone());
            }
            _ => self.unknown(author, value.clone()),
        }
    }
}
