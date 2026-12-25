//! The messages of a conversation.
//!
//! An import, a reparse and the restore after a privacy deletion write the messages through
//! [`persist_messages`], so all three end with the same rows.

use std::collections::{BTreeMap, HashSet};

use serde_json::Value;
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use crate::normalized_persist::storable_epoch;
use crate::{ContentPartKind, MessageRole, ParsedContentPart, ParsedConversation, ParsedMessage};

type Tx<'a> = Transaction<'a, Postgres>;

/// Makes each message of `conversation` exactly what the conversation says: role, model, times,
/// parent and parts. Messages that it does not hold stay as they are.
///
/// A message in `kept` belongs to later content: it is only recorded as observed. The time of an
/// observation that is there already stays.
///
/// # Errors
///
/// Returns the database error when a row cannot be written.
pub(crate) async fn persist_messages(
    transaction: &mut Tx<'_>,
    export_id: Uuid,
    conversation_id: Uuid,
    conversation: &ParsedConversation,
    kept: &HashSet<String>,
) -> Result<(), sqlx::Error> {
    let mut message_ids = BTreeMap::new();
    for (ordinal, message) in conversation.messages.iter().enumerate() {
        let message_id = if kept.contains(&message.external_id) {
            sqlx::query_scalar(
                "SELECT id FROM chatgpt_archive.messages
                 WHERE conversation_id = $1 AND external_id = $2",
            )
            .bind(conversation_id)
            .bind(&message.external_id)
            .fetch_one(&mut **transaction)
            .await?
        } else {
            let id = write_message(transaction, conversation_id, ordinal, message).await?;
            write_parts(transaction, id, &message.parts).await?;
            id
        };
        message_ids.insert(message.external_id.as_str(), message_id);
        sqlx::query(
            "INSERT INTO chatgpt_archive.export_entity_observations
             (export_id, entity_kind, entity_id) VALUES ($1, 'message', $2)
             ON CONFLICT (export_id, entity_kind, entity_id) DO NOTHING",
        )
        .bind(export_id)
        .bind(message_id)
        .execute(&mut **transaction)
        .await?;
    }
    for message in &conversation.messages {
        let Some(message_id) = message_ids
            .get(message.external_id.as_str())
            .filter(|_| !kept.contains(&message.external_id))
        else {
            continue;
        };
        let parent = message
            .parent_external_id
            .as_deref()
            .and_then(|parent| message_ids.get(parent));
        sqlx::query(
            "UPDATE chatgpt_archive.messages SET parent_message_id = $2
             WHERE id = $1 AND parent_message_id IS DISTINCT FROM $2",
        )
        .bind(message_id)
        .bind(parent)
        .execute(&mut **transaction)
        .await?;
    }
    Ok(())
}

async fn write_message(
    transaction: &mut Tx<'_>,
    conversation_id: Uuid,
    ordinal: usize,
    message: &ParsedMessage,
) -> Result<Uuid, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO chatgpt_archive.messages
         (id, conversation_id, external_id, role, model_slug, source_ordinal,
          created_at, updated_at, provider_metadata)
         VALUES ($1, $2, $3, $4, $5, $6,
                 to_timestamp($7::double precision), to_timestamp($8::double precision), $9)
         ON CONFLICT (conversation_id, external_id) DO UPDATE
         SET role = EXCLUDED.role, model_slug = EXCLUDED.model_slug,
             source_ordinal = EXCLUDED.source_ordinal, created_at = EXCLUDED.created_at,
             updated_at = EXCLUDED.updated_at, provider_metadata = EXCLUDED.provider_metadata
         RETURNING id",
    )
    .bind(Uuid::now_v7())
    .bind(conversation_id)
    .bind(&message.external_id)
    .bind(message_role(&message.role))
    .bind(&message.model_slug)
    .bind(i32::try_from(ordinal).unwrap_or(i32::MAX))
    .bind(storable_epoch(message.created_at_epoch_seconds))
    .bind(storable_epoch(message.updated_at_epoch_seconds))
    .bind(&message.provider_metadata)
    .fetch_one(&mut **transaction)
    .await
}

/// Makes a message show exactly `parts`. Parts that differ from the shown ones become a new
/// revision, and the earlier revisions stay as history.
async fn write_parts(
    transaction: &mut Tx<'_>,
    message_id: Uuid,
    parts: &[ParsedContentPart],
) -> Result<(), sqlx::Error> {
    let shown: Vec<(i32, String, Value)> = sqlx::query_as(
        "SELECT p.ordinal, p.part_kind, p.payload
         FROM chatgpt_archive.content_parts p
         JOIN chatgpt_archive.messages m ON m.id = p.message_id AND m.content_revision = p.revision
         WHERE m.id = $1 ORDER BY p.ordinal",
    )
    .bind(message_id)
    .fetch_all(&mut **transaction)
    .await?;
    let unchanged = shown.len() == parts.len()
        && shown
            .iter()
            .zip(parts)
            .all(|((ordinal, kind, payload), part)| {
                usize::try_from(*ordinal).is_ok_and(|ordinal| ordinal == part.ordinal)
                    && kind == content_kind(&part.kind)
                    && *payload == part.payload
            });
    if unchanged {
        return Ok(());
    }
    let revision: i32 = sqlx::query_scalar(
        "UPDATE chatgpt_archive.messages
         SET content_revision = (SELECT COALESCE(max(revision) + 1, 0)
                                 FROM chatgpt_archive.content_parts WHERE message_id = $1)
         WHERE id = $1 RETURNING content_revision",
    )
    .bind(message_id)
    .fetch_one(&mut **transaction)
    .await?;
    for part in parts {
        sqlx::query(
            "INSERT INTO chatgpt_archive.content_parts
             (id, message_id, revision, ordinal, part_kind, payload)
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(Uuid::now_v7())
        .bind(message_id)
        .bind(revision)
        .bind(i32::try_from(part.ordinal).unwrap_or(i32::MAX))
        .bind(content_kind(&part.kind))
        .bind(&part.payload)
        .execute(&mut **transaction)
        .await?;
    }
    Ok(())
}

const fn message_role(role: &MessageRole) -> &'static str {
    match role {
        MessageRole::System => "system",
        MessageRole::User => "user",
        MessageRole::Assistant => "assistant",
        MessageRole::Tool => "tool",
        MessageRole::Internal => "internal",
        MessageRole::Unknown => "unknown",
    }
}

const fn content_kind(kind: &ContentPartKind) -> &'static str {
    match kind {
        ContentPartKind::Text => "text",
        ContentPartKind::ToolCall => "tool_call",
        ContentPartKind::ToolResult => "tool_result",
        ContentPartKind::Thinking => "thinking",
        ContentPartKind::Context => "context",
        ContentPartKind::Image => "image",
        ContentPartKind::File => "file",
        ContentPartKind::Unknown => "unknown",
    }
}
