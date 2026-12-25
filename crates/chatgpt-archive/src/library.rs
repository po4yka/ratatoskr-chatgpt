//! What an owner reads back from their archive.
//!
//! Every query names the account, so an object of another account is as absent as a missing one. A
//! page costs a fixed number of queries. No answer grows past [`MAX_ANSWER_BYTES`]: a title is cut,
//! and a long text comes in pages of its own.

mod conversations;
mod imports;
mod projects;

use ratatoskr_identifiers::WireTimestamp;
use serde::Serialize;
use sqlx::PgPool;
use uuid::Uuid;

pub use conversations::{Conversation, ConversationDetail, Message, Part};
pub use imports::{Completeness, Import};
pub use projects::{Project, ProjectDetail};

use crate::pg_instant::wire_instant;

/// The size that no serialized answer passes.
pub const MAX_ANSWER_BYTES: usize = 256 * 1024;
/// The JSON size of one page of a long text.
const TEXT_PAGE_BYTES: usize = 192 * 1024;
/// The JSON size of a title, a name or an excerpt.
const SHORT_TEXT_BYTES: usize = 1000;

/// Microseconds since the epoch, or null.
macro_rules! micros {
    ($column:literal) => {
        concat!("(extract(epoch FROM ", $column, ") * 1000000)::bigint")
    };
}
/// The instant of a bound number of microseconds. An interval is multiplied as a floating number, so
/// the seconds and the rest are multiplied apart to keep every microsecond.
macro_rules! instant {
    ($parameter:literal) => {
        concat!(
            "(timestamptz 'epoch' + ",
            $parameter,
            " / 1000000 * interval '1 second' + ",
            $parameter,
            " % 1000000 * interval '1 microsecond')"
        )
    };
}
/// A row that is read by the names of its columns.
macro_rules! named_row {
    (struct $name:ident { $($field:ident: $kind:ty,)* }) => {
        struct $name { $($field: $kind,)* }

        impl sqlx::FromRow<'_, sqlx::postgres::PgRow> for $name {
            fn from_row(row: &sqlx::postgres::PgRow) -> Result<Self, sqlx::Error> {
                use sqlx::Row as _;
                Ok(Self { $($field: row.try_get(stringify!($field))?,)* })
            }
        }
    };
}
use {instant, micros, named_row};

/// Why the archive did not answer.
#[derive(Debug, thiserror::Error)]
pub enum LibraryError {
    /// The database failed.
    #[error("the archive database did not answer")]
    Database(#[from] sqlx::Error),
    /// The place that a cursor names is another one now.
    #[error("the cursor belongs to earlier content")]
    StaleCursor,
}

/// The place of a row in its listing, or a place in a text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Key {
    /// Microseconds of the listing time, the position of a message, or the offset in a text.
    pub position: i64,
    /// The identity of the row or of the text.
    pub id: Uuid,
}

/// One page of a listing.
#[derive(Debug)]
pub struct Page<T> {
    /// The rows, in the order of the listing.
    pub items: Vec<T>,
    /// The last row of this page when more rows follow.
    pub next: Option<Key>,
}

/// One page of a long text.
#[derive(Debug)]
pub struct TextPage {
    /// Plain text of the source.
    pub text: String,
    /// Where the text goes on.
    pub next: Option<Key>,
}

/// The archive of one account.
#[derive(Debug, Clone)]
pub struct Library<'a> {
    pool: &'a PgPool,
    account: Uuid,
}

impl<'a> Library<'a> {
    /// Opens what the account with this external reference holds. An account that is not there yet
    /// has an empty archive.
    ///
    /// # Errors
    ///
    /// Returns [`LibraryError`] when the database fails.
    pub async fn open(pool: &'a PgPool, external_ref: &str) -> Result<Self, LibraryError> {
        let account: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM chatgpt_archive.accounts
             WHERE external_kind = 'personal' AND external_ref = $1",
        )
        .bind(external_ref)
        .fetch_optional(pool)
        .await?;
        Ok(Self {
            pool,
            account: account.unwrap_or_default(),
        })
    }

    /// The archive of somebody without an account.
    #[must_use]
    pub const fn empty(pool: &'a PgPool) -> Self {
        Self {
            pool,
            account: Uuid::nil(),
        }
    }
}

/// How to read the text of a content part.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TextFormat {
    /// Plain text of the source.
    Plain,
    /// The value as the provider wrote it, serialized as JSON.
    Json,
}

fn wire(rendered: Option<&str>) -> Option<WireTimestamp> {
    rendered.and_then(wire_instant)
}

/// Turns one row more than the page holds into the page and its key.
fn page_of<R, T>(
    mut rows: Vec<R>,
    limit: u8,
    key: impl Fn(&R) -> Key,
    item: impl Fn(R) -> T,
) -> Page<T> {
    let more = rows.len() > usize::from(limit);
    rows.truncate(usize::from(limit));
    Page {
        next: rows.last().filter(|_| more).map(key),
        items: rows.into_iter().map(item).collect(),
    }
}

/// The bytes that `character` takes in a JSON string.
const fn json_size(character: char) -> usize {
    match character {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
        '\0'..='\u{1f}' => 6,
        _ => character.len_utf8(),
    }
}

/// The longest start of `text` that takes at most `budget` bytes in JSON, and its characters.
fn fitting(text: &str, budget: usize) -> (&str, usize) {
    let mut spent = 0;
    for (count, (index, character)) in text.char_indices().enumerate() {
        spent += json_size(character);
        if spent > budget {
            return (text.get(..index).unwrap_or_default(), count);
        }
    }
    (text, text.chars().count())
}

/// A title, a name or an excerpt, with an ellipsis where it was cut.
fn short(text: Option<String>) -> Option<String> {
    text.map(|text| {
        let (kept, _) = fitting(&text, SHORT_TEXT_BYTES);
        if kept.len() == text.len() {
            text
        } else {
            format!("{kept}…")
        }
    })
}

/// Cuts a page from `text`, which starts at character `offset` of the text `id` and is followed by
/// more when `more` is set.
fn text_page(text: &str, more: bool, offset: i64, id: Uuid, budget: usize) -> TextPage {
    let (kept, characters) = fitting(text, budget);
    let next = (more || kept.len() < text.len()).then(|| Key {
        position: offset.saturating_add(i64::try_from(characters).unwrap_or(i64::MAX)),
        id,
    });
    TextPage {
        text: kept.to_owned(),
        next,
    }
}

/// The place in a text that `after` names, as `PostgreSQL` counts characters.
fn offset_of(after: Option<Key>) -> Result<i32, LibraryError> {
    after.map_or(Ok(0), |key| {
        i32::try_from(key.position).map_err(|_| LibraryError::StaleCursor)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cut_counts_the_bytes_of_the_json_string() {
        for text in ["plain", "\"quoted\"\n\t\\", "\u{1}\u{1f}\u{7f}", "ключ 🗝"] {
            let written = serde_json::to_string(text)
                .expect("a text serializes")
                .len()
                - 2;
            assert_eq!(fitting(text, written).0, text);
            assert!(fitting(text, written - 1).0.len() < text.len());
        }
        assert_eq!(fitting("ключ", 3), ("к", 1));
    }
}
