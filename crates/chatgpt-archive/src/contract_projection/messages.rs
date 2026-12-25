//! Reads a persisted conversation back as contract messages.
//!
//! The contract's author role is closed to four values. A message whose provider
//! role is internal or unknown cannot be attributed truthfully, so it is left out of
//! the fact, one conversation warning records that it was, and its children are
//! re-parented to the nearest represented ancestor. Only prose leaves the archive: every
//! other part is named by its kind and size, and the text of an attachment is put in afterwards
//! ([`super::attachments`]).

use std::collections::{BTreeMap, BTreeSet};

use ratatoskr_ai_archive_contracts::{
    AiAuthorRole, AiContentPart, AiMessage, AiModelName, ParserName, ParserVersion,
};
use ratatoskr_error_contracts::{ErrorCode, WarningEnvelope};
use ratatoskr_identifiers::{BlobRef, EntityLocalId, Extensions, SafeMessage};
use serde_json::{Value, json};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use super::ProjectionError;
use super::attachments::{self, Attachment};
use super::texts;
use crate::chatgpt_export::files::{self, NamedAttachment};
use crate::pg_instant::{pg_instant_sql, wire_instant};

type Tx<'a> = Transaction<'a, Postgres>;

const ROLE_WARNING_CODE: &str = "ai_archive.message_role_unrepresentable";
const ROLE_WARNING_MESSAGE: &str =
    "Messages with an internal or unknown provider role were left out of this conversation.";
const IDENTITY_WARNING_CODE: &str = "ai_archive.message_id_unrepresentable";
const IDENTITY_WARNING_MESSAGE: &str =
    "Messages without a representable provider identity were left out of this conversation.";

/// One persisted conversation header.
pub(super) struct ConversationRow {
    pub(super) id: Uuid,
    pub(super) external_id: String,
    pub(super) title: Option<String>,
    pub(super) project_id: Option<Uuid>,
    pub(super) created_at: Option<String>,
    pub(super) updated_at: Option<String>,
    /// The parser that last wrote this conversation's rows.
    pub(super) parser_name: Option<String>,
    pub(super) parser_version: Option<String>,
}

/// One conversation header as the query returns it.
type HeaderRow = (
    Uuid,
    String,
    Option<String>,
    Option<Uuid>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// The conversations an export observed, in provider id order.
pub(super) async fn conversation_rows(
    transaction: &mut Tx<'_>,
    export_id: Uuid,
) -> Result<Vec<ConversationRow>, sqlx::Error> {
    let rows: Vec<HeaderRow> = sqlx::query_as(concat!(
        header_select!(),
        "
         JOIN chatgpt_archive.export_entity_observations o
           ON o.entity_kind = 'conversation' AND o.entity_id = c.id
         WHERE o.export_id = $1 ORDER BY c.external_id, c.id",
    ))
    .bind(export_id)
    .fetch_all(&mut **transaction)
    .await?;
    Ok(rows.into_iter().map(header).collect())
}

/// The named conversations, in provider id order.
pub(super) async fn conversation_rows_of(
    transaction: &mut Tx<'_>,
    ids: &[Uuid],
) -> Result<Vec<ConversationRow>, sqlx::Error> {
    let rows: Vec<HeaderRow> = sqlx::query_as(concat!(
        header_select!(),
        " WHERE c.id = ANY($1) ORDER BY c.external_id, c.id",
    ))
    .bind(ids)
    .fetch_all(&mut **transaction)
    .await?;
    Ok(rows.into_iter().map(header).collect())
}

/// The conversation columns a [`HeaderRow`] reads. It expands to a string literal, so a query
/// that `concat!`s it stays a `&'static str`.
macro_rules! header_select {
    () => {
        concat!(
            "SELECT c.id, c.external_id, c.title, c.project_id, ",
            pg_instant_sql!("c.provider_created_at"),
            ", ",
            pg_instant_sql!("c.provider_updated_at"),
            ",
                c.parser_name, c.parser_version
         FROM chatgpt_archive.conversations c"
        )
    };
}
use header_select;

fn header(
    (id, external_id, title, project_id, created_at, updated_at, parser_name, parser_version): HeaderRow,
) -> ConversationRow {
    ConversationRow {
        id,
        external_id,
        title,
        project_id,
        created_at,
        updated_at,
        parser_name,
        parser_version,
    }
}

/// One message as the query returns it.
type MessageHeader = (
    Uuid,
    Option<String>,
    Option<Uuid>,
    String,
    Option<String>,
    Option<String>,
    Option<Value>,
);

/// One persisted message before role and identity filtering.
struct MessageRow {
    id: Uuid,
    external_id: Option<String>,
    parent: Option<Uuid>,
    role: String,
    model: Option<String>,
    created_at: Option<String>,
    attachments: Option<Value>,
}

impl MessageRow {
    fn attachments(&self) -> Vec<NamedAttachment<'_>> {
        self.attachments
            .as_ref()
            .map_or_else(Vec::new, files::named)
    }
}

/// The messages of a conversation as its fact names them.
pub(super) struct Messages {
    /// The represented messages in provider order.
    pub(super) items: Vec<AiMessage>,
    /// What was left out.
    pub(super) warnings: Vec<WarningEnvelope>,
    /// The attachments whose text can take the place of the part that stands for them.
    pub(super) attachments: Vec<Attachment>,
}

pub(super) async fn conversation_messages(
    transaction: &mut Tx<'_>,
    conversation_id: Uuid,
    parser_name: &ParserName,
    parser_version: &ParserVersion,
) -> Result<Messages, ProjectionError> {
    let rows = message_rows(transaction, conversation_id).await?;
    let ids: Vec<Uuid> = rows.iter().map(|row| row.id).collect();
    let mut parts = message_parts(transaction, &ids).await?;
    let files = attached_files(transaction, conversation_id, &rows).await?;
    let by_id: BTreeMap<Uuid, &MessageRow> = rows.iter().map(|row| (row.id, row)).collect();

    let mut messages = Vec::new();
    let mut attachments = Vec::new();
    let mut role_left_out = false;
    let mut identity_left_out = false;
    for row in &rows {
        let Some(role) = author_role(&row.role) else {
            role_left_out = true;
            continue;
        };
        let Some(external_id) = row
            .external_id
            .as_deref()
            .and_then(|id| EntityLocalId::parse(id).ok())
        else {
            identity_left_out = true;
            continue;
        };
        let mut parts = parts.remove(&row.id).unwrap_or_default();
        for attachment in row.attachments() {
            if parts.pointed.iter().any(|id| id == attachment.id) {
                continue;
            }
            let file = files.get(attachment.id);
            // A file of the model or of a tool is output of a tool.
            if role == AiAuthorRole::User
                && let Some(blob) = file.and_then(|file| file.blob.clone())
            {
                attachments.push(Attachment {
                    message: messages.len(),
                    part: parts.items.len(),
                    name: attachment.name.map(str::to_owned),
                    blob,
                });
            }
            let size = file.and_then(|file| file.length).or(attachment.size);
            parts
                .items
                .push(withheld(attachments::KIND, size.unwrap_or_default()));
        }
        messages.push(AiMessage {
            external_message_id: external_id,
            author_role: role,
            parent_message_id: nearest_represented_parent(row, &by_id),
            parts: parts.items,
            model: row
                .model
                .as_deref()
                .and_then(|model| AiModelName::parse(model).ok()),
            provider_created_at: row.created_at.as_deref().and_then(wire_instant),
            parser_name: parser_name.clone(),
            parser_version: parser_version.clone(),
            extensions: Extensions::new(),
        });
    }
    let mut warnings = Vec::new();
    if role_left_out {
        warnings.push(warning(ROLE_WARNING_CODE, ROLE_WARNING_MESSAGE)?);
    }
    if identity_left_out {
        warnings.push(warning(IDENTITY_WARNING_CODE, IDENTITY_WARNING_MESSAGE)?);
    }
    Ok(Messages {
        items: messages,
        warnings,
        attachments,
    })
}

fn warning(code: &str, message: &str) -> Result<WarningEnvelope, ProjectionError> {
    Ok(WarningEnvelope {
        code: ErrorCode::parse(code).map_err(|_| ProjectionError::Unrepresentable)?,
        message: SafeMessage::parse(message).map_err(|_| ProjectionError::Unrepresentable)?,
        field_path: None,
        extensions: Extensions::new(),
    })
}

fn author_role(role: &str) -> Option<AiAuthorRole> {
    match role {
        "user" => Some(AiAuthorRole::User),
        "assistant" => Some(AiAuthorRole::Assistant),
        "system" => Some(AiAuthorRole::System),
        "tool" => Some(AiAuthorRole::Tool),
        _ => None,
    }
}

/// The provider id of the nearest ancestor that is itself represented.
fn nearest_represented_parent(
    row: &MessageRow,
    by_id: &BTreeMap<Uuid, &MessageRow>,
) -> Option<EntityLocalId> {
    let mut seen = BTreeSet::from([row.id]);
    let mut cursor = row.parent;
    while let Some(parent_id) = cursor {
        if !seen.insert(parent_id) {
            return None;
        }
        let parent = by_id.get(&parent_id)?;
        let represented = author_role(&parent.role).is_some();
        if represented && let Some(external_id) = parent.external_id.as_deref() {
            return EntityLocalId::parse(external_id).ok();
        }
        cursor = parent.parent;
    }
    None
}

async fn message_rows(
    transaction: &mut Tx<'_>,
    conversation_id: Uuid,
) -> Result<Vec<MessageRow>, sqlx::Error> {
    let query = concat!(
        "SELECT m.id, m.external_id, m.parent_message_id, m.role, m.model_slug, ",
        pg_instant_sql!("m.created_at"),
        ", m.provider_metadata -> 'attachments'
         FROM chatgpt_archive.messages m WHERE m.conversation_id = $1
         ORDER BY m.source_ordinal NULLS LAST, m.created_at NULLS LAST, m.external_id, m.id"
    );
    let rows: Vec<MessageHeader> = sqlx::query_as(query)
        .bind(conversation_id)
        .fetch_all(&mut **transaction)
        .await?;
    Ok(rows
        .into_iter()
        .map(
            |(id, external_id, parent, role, model, created_at, attachments)| MessageRow {
                id,
                external_id,
                parent,
                role,
                model,
                created_at,
                attachments,
            },
        )
        .collect())
}

/// What the archive holds of an attached file.
struct AttachedFile {
    length: Option<u64>,
    blob: Option<BlobRef>,
}

/// The files that the messages of a conversation name as attachments, by provider id.
async fn attached_files(
    transaction: &mut Tx<'_>,
    conversation_id: Uuid,
    rows: &[MessageRow],
) -> Result<BTreeMap<String, AttachedFile>, ProjectionError> {
    let ids: BTreeSet<&str> = rows
        .iter()
        .flat_map(MessageRow::attachments)
        .map(|attachment| attachment.id)
        .collect();
    if ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let assets: Vec<(String, Option<i64>, Option<Value>)> = sqlx::query_as(
        "SELECT a.external_id, a.byte_length, a.blob_ref
         FROM chatgpt_archive.assets a
         JOIN chatgpt_archive.conversations c ON c.account_id = a.account_id
         WHERE c.id = $1 AND a.external_id = ANY($2)",
    )
    .bind(conversation_id)
    .bind(ids.into_iter().collect::<Vec<_>>())
    .fetch_all(&mut **transaction)
    .await?;
    assets
        .into_iter()
        .map(|(id, length, blob)| {
            let file = AttachedFile {
                length: length.and_then(|length| u64::try_from(length).ok()),
                blob: blob.map(serde_json::from_value).transpose()?,
            };
            Ok((id, file))
        })
        .collect()
}

/// The conversations of an account in which a person attached one of the files, except those that
/// `export` holds itself.
pub(super) async fn conversations_with(
    transaction: &mut Tx<'_>,
    account_id: Uuid,
    files: &BTreeSet<String>,
    export: Option<Uuid>,
) -> Result<Vec<Uuid>, sqlx::Error> {
    if files.is_empty() {
        return Ok(Vec::new());
    }
    let rows: Vec<(Uuid, Value)> = sqlx::query_as(
        "SELECT m.conversation_id, m.provider_metadata -> 'attachments'
         FROM chatgpt_archive.messages m
         JOIN chatgpt_archive.conversations c ON c.id = m.conversation_id
         WHERE c.account_id = $1 AND m.role = 'user' AND m.provider_metadata ? 'attachments'
           AND NOT EXISTS (SELECT 1 FROM chatgpt_archive.export_entity_observations o
                           WHERE o.export_id = $2 AND o.entity_kind = 'conversation'
                             AND o.entity_id = c.id)",
    )
    .bind(account_id)
    .bind(export)
    .fetch_all(&mut **transaction)
    .await?;
    let found: BTreeSet<Uuid> = rows
        .iter()
        .filter(|(_, attachments)| {
            files::named(attachments)
                .iter()
                .any(|attachment| files.contains(attachment.id))
        })
        .map(|(conversation, _)| *conversation)
        .collect();
    Ok(found.into_iter().collect())
}

/// The parts of one message, and the files that they point at.
#[derive(Default)]
struct Parts {
    items: Vec<AiContentPart>,
    pointed: Vec<String>,
}

/// The parts of each message at the revision it shows, in provider order.
async fn message_parts(
    transaction: &mut Tx<'_>,
    message_ids: &[Uuid],
) -> Result<BTreeMap<Uuid, Parts>, sqlx::Error> {
    // Of a part that stays here only the pointer to a file is read.
    let rows: Vec<(Uuid, String, Option<Value>, i64)> = sqlx::query_as(
        "SELECT p.message_id, p.part_kind,
                CASE WHEN p.part_kind IN ('text', 'image', 'file') THEN p.payload END,
                octet_length(p.payload::text)::bigint
         FROM chatgpt_archive.content_parts p
         JOIN chatgpt_archive.messages m ON m.id = p.message_id AND m.content_revision = p.revision
         WHERE p.message_id = ANY($1)
         ORDER BY p.message_id, p.ordinal",
    )
    .bind(message_ids)
    .fetch_all(&mut **transaction)
    .await?;
    let mut parts: BTreeMap<Uuid, Parts> = BTreeMap::new();
    for (message_id, kind, payload, byte_size) in rows {
        let message = parts.entry(message_id).or_default();
        if kind != "text"
            && let Some(payload) = &payload
        {
            let pointed = files::pointed(payload).into_iter().map(|(id, _)| id);
            message.pointed.extend(pointed);
        }
        let byte_size = u64::try_from(byte_size).unwrap_or_default();
        message
            .items
            .extend(content_parts(&kind, payload, byte_size));
    }
    Ok(parts)
}

/// Plain text becomes as many text parts as it needs. Every other part stays in the archive and is named by a
/// `withheld_part`: an image or a file, the reasoning of the model, the calls and the output of
/// tools, the instructions that repeat in every conversation, and what the parser does not know,
/// because a new kind of content can be any of these.
fn content_parts(kind: &str, payload: Option<Value>, byte_size: u64) -> Vec<AiContentPart> {
    if kind == "text"
        && let Some(Value::String(text)) = payload
        && let Some(pieces) = texts::pieces(&text)
    {
        return pieces
            .into_iter()
            .map(|text| AiContentPart::Text { text })
            .collect();
    }
    vec![withheld(kind, byte_size)]
}

/// The part that names content which stays in the archive.
pub(super) fn withheld(kind: &str, byte_size: u64) -> AiContentPart {
    AiContentPart::Unknown(json!({
        "part_kind": "withheld_part",
        "source_kind": kind,
        "byte_size": byte_size,
    }))
}
