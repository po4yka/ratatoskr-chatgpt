//! Conversations, their messages and the parts of a message.

use std::collections::HashMap;

use ratatoskr_identifiers::WireTimestamp;
use serde::Serialize;
use uuid::Uuid;

use super::{
    Key, Library, LibraryError, Page, TEXT_PAGE_BYTES, TextFormat, TextPage, instant, micros,
    named_row, offset_of, page_of, short, text_page, wire,
};
use crate::pg_instant::pg_instant_sql;

/// The JSON size of the start of a part inside a page of messages.
const PART_START_BYTES: usize = 8 * 1024;
/// What the parts of a page of messages may take together.
const PAGE_BYTES: usize = 160 * 1024;
/// What the names and numbers of one part take at most, its short name included.
const PART_FRAME_BYTES: usize = 1300;

macro_rules! conversation_columns {
    () => {
        concat!(
            "c.id, left(c.title, 1001) AS title, c.project_id, ",
            pg_instant_sql!("c.provider_created_at"),
            " AS created, ",
            pg_instant_sql!("c.provider_updated_at"),
            " AS updated, ",
            micros!("c.listed_at"),
            " AS place"
        )
    };
}
/// The parts that the message `m` shows now: its content, then each attached file as the message
/// names it. A file has no row of its own here, so its description gives the identity.
macro_rules! shown_parts {
    () => {
        "(SELECT c.id, c.ordinal AS place, c.part_kind AS kind, c.payload
          FROM chatgpt_archive.content_parts c
          WHERE c.message_id = m.id AND c.revision = m.content_revision
          UNION ALL
          SELECT md5(f.file::text)::uuid,
                 (SELECT count(*) FROM chatgpt_archive.content_parts c
                  WHERE c.message_id = m.id AND c.revision = m.content_revision)::int
                 + f.number::int - 1,
                 'attachment', f.file
          FROM jsonb_array_elements(
                   CASE jsonb_typeof(m.provider_metadata -> 'attachments')
                        WHEN 'array' THEN m.provider_metadata -> 'attachments'
                        ELSE '[]'::jsonb END) WITH ORDINALITY AS f (file, number))"
    };
}
/// A text of the provider is a JSON string. Everything else is shown as it was written.
macro_rules! part_is_plain {
    () => {
        "(jsonb_typeof(p.payload) = 'string')"
    };
}
macro_rules! part_text {
    () => {
        concat!(
            "CASE WHEN ",
            part_is_plain!(),
            " THEN p.payload #>> '{}' ELSE p.payload::text END"
        )
    };
}
/// The file or the tool that a part names. The message names the tool that it calls or that wrote it.
macro_rules! part_name {
    () => {
        "left(COALESCE(p.payload ->> 'name',
                       CASE p.kind WHEN 'tool_call' THEN m.provider_metadata ->> 'recipient'
                                   WHEN 'tool_result' THEN m.provider_metadata ->> 'author_name'
                       END), 1001)"
    };
}

/// One conversation in a listing.
#[derive(Debug, Serialize)]
pub struct Conversation {
    /// The identity with which the published facts name the conversation.
    pub source_id: Uuid,
    /// The title that the provider gave.
    pub title: Option<String>,
    /// The project, when it was imported.
    pub project_id: Option<Uuid>,
    /// When the conversation began, as the export says.
    pub created_at: Option<WireTimestamp>,
    /// When the conversation last changed, as the export says.
    pub updated_at: Option<WireTimestamp>,
}

/// One conversation on its own.
#[derive(Debug, Serialize)]
pub struct ConversationDetail {
    /// The fields of the listing.
    #[serde(flatten)]
    pub conversation: Conversation,
    /// How many messages the archive holds, all branches together.
    pub message_count: i64,
    /// The last message of the branch that the provider showed.
    pub current_message_id: Option<Uuid>,
}

/// One message with the start of its content.
#[derive(Debug, Serialize)]
pub struct Message {
    /// The identity of the message.
    pub message_id: Uuid,
    /// The message that this one follows. Two messages with one parent are two branches.
    pub parent_message_id: Option<Uuid>,
    /// Who wrote it.
    pub role: String,
    /// When it was written, as the export says.
    pub created_at: Option<WireTimestamp>,
    /// How many parts the message has.
    pub part_count: i64,
    /// The first parts, all of them unless the page is full.
    #[serde(skip)]
    pub parts: Vec<Part>,
}

/// One part of a message.
#[derive(Debug)]
pub struct Part {
    /// The place of the part in its message.
    pub index: i32,
    /// What the part is.
    pub kind: String,
    /// The tool or the file that the part names.
    pub name: Option<String>,
    /// How to read the text.
    pub format: TextFormat,
    /// The text, or its first page.
    pub content: TextPage,
}

named_row! {
    struct ConversationRow {
        id: Uuid,
        title: Option<String>,
        project_id: Option<Uuid>,
        created: Option<String>,
        updated: Option<String>,
        place: i64,
    }
}

impl ConversationRow {
    const fn key(&self) -> Key {
        Key {
            position: self.place,
            id: self.id,
        }
    }

    fn into_conversation(self) -> Conversation {
        Conversation {
            source_id: self.id,
            title: short(self.title),
            project_id: self.project_id,
            created_at: wire(self.created.as_deref()),
            updated_at: wire(self.updated.as_deref()),
        }
    }
}

named_row! {
    struct MessageRow {
        id: Uuid,
        parent_message_id: Option<Uuid>,
        role: String,
        created: Option<String>,
        place: i32,
        part_count: i64,
    }
}

impl MessageRow {
    fn key(&self) -> Key {
        Key {
            position: i64::from(self.place),
            id: self.id,
        }
    }

    fn into_message(self, parts: Vec<PartRow>) -> Message {
        Message {
            message_id: self.id,
            parent_message_id: self.parent_message_id,
            role: self.role,
            created_at: wire(self.created.as_deref()),
            part_count: self.part_count,
            parts: parts
                .into_iter()
                .map(|part| part.into_part(0, PART_START_BYTES))
                .collect(),
        }
    }
}

named_row! {
    struct PartRow {
        message_id: Uuid,
        id: Uuid,
        place: i32,
        kind: String,
        name: Option<String>,
        plain: bool,
        content: String,
        more: bool,
    }
}

impl PartRow {
    fn into_part(self, offset: i32, budget: usize) -> Part {
        Part {
            index: self.place,
            kind: self.kind,
            name: short(self.name),
            format: if self.plain {
                TextFormat::Plain
            } else {
                TextFormat::Json
            },
            content: text_page(&self.content, self.more, i64::from(offset), self.id, budget),
        }
    }
}

impl Library<'_> {
    /// Conversations of the account, or of one project of it, newest first.
    ///
    /// # Errors
    ///
    /// Returns [`LibraryError`] when the database fails.
    pub async fn conversations(
        &self,
        project: Option<Uuid>,
        after: Option<Key>,
        limit: u8,
    ) -> Result<Page<Conversation>, LibraryError> {
        // Two texts, so that each has a plan that starts from its own index.
        macro_rules! listing {
            ($condition:literal) => {
                sqlx::query_as(concat!(
                    "SELECT ",
                    conversation_columns!(),
                    " FROM chatgpt_archive.conversations c
                     WHERE c.account_id = $1 AND ",
                    $condition,
                    " AND (c.listed_at, c.id) < (COALESCE(",
                    instant!("$2"),
                    ", 'infinity'), $3)
                     ORDER BY c.listed_at DESC, c.id DESC LIMIT $4"
                ))
            };
        }
        let query = if project.is_some() {
            listing!("c.project_id = $5")
        } else {
            listing!("$5::uuid IS NULL")
        };
        let rows: Vec<ConversationRow> = query
            .bind(self.account)
            .bind(after.map(|key| key.position))
            .bind(after.map_or(Uuid::nil(), |key| key.id))
            .bind(i64::from(limit) + 1)
            .bind(project)
            .fetch_all(self.pool)
            .await?;
        Ok(page_of(
            rows,
            limit,
            ConversationRow::key,
            ConversationRow::into_conversation,
        ))
    }

    /// One conversation of the account.
    ///
    /// # Errors
    ///
    /// Returns [`LibraryError`] when the database fails.
    pub async fn conversation(
        &self,
        source_id: Uuid,
    ) -> Result<Option<ConversationDetail>, LibraryError> {
        let row: Option<ConversationRow> = sqlx::query_as(concat!(
            "SELECT ",
            conversation_columns!(),
            " FROM chatgpt_archive.conversations c WHERE c.account_id = $1 AND c.id = $2"
        ))
        .bind(self.account)
        .bind(source_id)
        .fetch_optional(self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let (message_count, current_message_id) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM chatgpt_archive.messages WHERE conversation_id = $1),
                    (SELECT m.id FROM chatgpt_archive.conversations c
                     JOIN chatgpt_archive.messages m
                       ON m.conversation_id = c.id AND m.external_id = c.current_external_message_id
                     WHERE c.id = $1)",
        )
        .bind(source_id)
        .fetch_one(self.pool)
        .await?;
        Ok(Some(ConversationDetail {
            conversation: row.into_conversation(),
            message_count,
            current_message_id,
        }))
    }

    /// Messages of one conversation in the order of the export, or `None` when the account has no
    /// such conversation.
    ///
    /// The page ends early when its parts fill an answer. A message that fills an answer alone
    /// brings its first parts only, and `part_count` says how many there are.
    ///
    /// # Errors
    ///
    /// Returns [`LibraryError`] when the database fails, or when an import moved the message that
    /// `after` names.
    pub async fn messages(
        &self,
        source_id: Uuid,
        after: Option<Key>,
        limit: u8,
    ) -> Result<Option<Page<Message>>, LibraryError> {
        let place = after.map_or(-1, |key| i32::try_from(key.position).unwrap_or(i32::MAX));
        // A regeneration stands between older messages, so a later export can move the ones behind
        // it. The message of the cursor then has another place.
        let known: Option<bool> = sqlx::query_scalar(
            "SELECT $4::uuid IS NULL OR EXISTS (
                        SELECT 1 FROM chatgpt_archive.messages m
                        WHERE m.conversation_id = c.id AND m.id = $4
                          AND COALESCE(m.source_ordinal, 2147483647) = $3)
             FROM chatgpt_archive.conversations c WHERE c.account_id = $1 AND c.id = $2",
        )
        .bind(self.account)
        .bind(source_id)
        .bind(place)
        .bind(after.map(|key| key.id))
        .fetch_optional(self.pool)
        .await?;
        match known {
            None => return Ok(None),
            Some(false) => return Err(LibraryError::StaleCursor),
            Some(true) => {}
        }
        let rows: Vec<MessageRow> = sqlx::query_as(concat!(
            "SELECT m.id, m.parent_message_id, m.role, ",
            pg_instant_sql!("m.created_at"),
            " AS created, COALESCE(m.source_ordinal, 2147483647) AS place,
                    (SELECT count(*) FROM ",
            shown_parts!(),
            " p) AS part_count
             FROM chatgpt_archive.messages m
             WHERE m.conversation_id = $1
               AND (COALESCE(m.source_ordinal, 2147483647), m.id) > ($2, $3)
             ORDER BY COALESCE(m.source_ordinal, 2147483647), m.id LIMIT $4"
        ))
        .bind(source_id)
        .bind(place)
        .bind(after.map_or(Uuid::nil(), |key| key.id))
        .bind(i64::from(limit) + 1)
        .fetch_all(self.pool)
        .await?;
        let page = page_of(rows, limit, MessageRow::key, |row| row);
        let ids: Vec<Uuid> = page.items.iter().map(|row| row.id).collect();
        let mut parts = self.first_parts(&ids).await?;
        let mut items = Vec::with_capacity(page.items.len());
        let mut last = None;
        for row in page.items {
            let found = parts.remove(&row.id).unwrap_or_default();
            let whole = i64::try_from(found.len()).is_ok_and(|count| count == row.part_count);
            // Parts are read in order until the answer is full, so everything after an incomplete
            // message is missing too. Such a message stands alone or starts the next page.
            let alone = !whole && items.is_empty();
            if !whole && !alone {
                return Ok(Some(Page { items, next: last }));
            }
            last = Some(row.key());
            let is_last = ids.last() == Some(&row.id);
            items.push(row.into_message(found));
            if alone && !is_last {
                return Ok(Some(Page { items, next: last }));
            }
        }
        Ok(Some(Page {
            items,
            next: page.next,
        }))
    }

    /// The starts of the parts of `messages`, in the order of the page, until they fill an answer.
    /// The first message always brings a part.
    async fn first_parts(
        &self,
        messages: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<PartRow>>, LibraryError> {
        let rows: Vec<PartRow> = sqlx::query_as(concat!(
            "SELECT message_id, id, place, kind, name, plain, content, more
             FROM (SELECT t.*,
                          sum($3 + least(octet_length(to_json(content)::text), $2))
                            OVER (ORDER BY number, place) AS spent
                   FROM (SELECT m.id AS message_id, wanted.number, p.id, p.place, p.kind, ",
            part_name!(),
            " AS name, ",
            part_is_plain!(),
            " AS plain, left(whole.text, $2) AS content, length(whole.text) > $2 AS more
                         FROM unnest($1::uuid[]) WITH ORDINALITY AS wanted (id, number)
                         JOIN chatgpt_archive.messages m ON m.id = wanted.id
                         CROSS JOIN LATERAL ",
            shown_parts!(),
            " p
                         CROSS JOIN LATERAL (SELECT ",
            part_text!(),
            " AS text) whole) t) sized
             WHERE spent <= $4 ORDER BY number, place"
        ))
        .bind(messages)
        .bind(i32::try_from(PART_START_BYTES).unwrap_or(i32::MAX))
        .bind(i32::try_from(PART_FRAME_BYTES).unwrap_or(i32::MAX))
        .bind(i64::try_from(PAGE_BYTES).unwrap_or(i64::MAX))
        .fetch_all(self.pool)
        .await?;
        let mut parts: HashMap<Uuid, Vec<PartRow>> = HashMap::new();
        for row in rows {
            parts.entry(row.message_id).or_default().push(row);
        }
        Ok(parts)
    }

    /// One part of a message of the account, from the place that `after` names in its text.
    ///
    /// # Errors
    ///
    /// Returns [`LibraryError`] when the database fails or the cursor belongs to another text.
    pub async fn part(
        &self,
        source_id: Uuid,
        message_id: Uuid,
        index: i32,
        after: Option<Key>,
    ) -> Result<Option<Part>, LibraryError> {
        let start = offset_of(after)?;
        let row: Option<PartRow> = sqlx::query_as(concat!(
            "SELECT m.id AS message_id, p.id, p.place, p.kind, ",
            part_name!(),
            " AS name, ",
            part_is_plain!(),
            " AS plain, substr(whole.text, $5 + 1, $6) AS content,
                    length(whole.text)::bigint > $5::bigint + $6 AS more
             FROM chatgpt_archive.conversations t
             JOIN chatgpt_archive.messages m ON m.conversation_id = t.id
             CROSS JOIN LATERAL ",
            shown_parts!(),
            " p
             CROSS JOIN LATERAL (SELECT ",
            part_text!(),
            " AS text) whole
             WHERE t.account_id = $1 AND t.id = $2 AND m.id = $3 AND p.place = $4"
        ))
        .bind(self.account)
        .bind(source_id)
        .bind(message_id)
        .bind(index)
        .bind(start)
        .bind(i32::try_from(TEXT_PAGE_BYTES).unwrap_or(i32::MAX))
        .fetch_optional(self.pool)
        .await?;
        if let (Some(key), Some(row)) = (after, &row)
            && key.id != row.id
        {
            return Err(LibraryError::StaleCursor);
        }
        Ok(row.map(|row| row.into_part(start, TEXT_PAGE_BYTES)))
    }
}
