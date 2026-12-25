//! Persists the normalized detail that contract facts are projected from.
//!
//! The initial import and an applied reparse share these writers, so the rows a
//! fact is built from are identical on both paths: projects, conversation
//! headers, messages with their provider order and times, and content-part
//! revisions. Nothing here reads the in-memory parse again after the rows are
//! written; `contract_projection` reads the rows back.

use std::collections::{BTreeMap, HashSet};

use serde_json::Value;
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use crate::conversation_messages::persist_messages;
use crate::entity_versions::{
    CONVERSATION, ConversationVersion, PROJECT, ProjectVersion, Standing, VersionError,
    append_revision, conversation_standing, has_revision, keep_conversation_version,
    keep_project_version, observe, set_conversation_digest,
};
use crate::reconciliation::digest::conversation_digest;
use crate::reparse::ReparseError;
use crate::{ParsedConversation, ParsedConversations, ParsedProject, ParserId};

type Tx<'a> = Transaction<'a, Postgres>;

/// The export that presented the records, the account it belongs to and the parser that read it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ExportScope<'a> {
    pub(crate) account_id: Uuid,
    pub(crate) export_id: Uuid,
    pub(crate) parser: &'a ParserId,
}

/// Latest representable provider instant, 9999-12-31T23:59:59Z in epoch seconds.
const MAX_EPOCH_SECONDS: f64 = 253_402_300_799.0;

/// Provider epoch seconds that `PostgreSQL` can store, or none.
pub(crate) fn storable_epoch(seconds: Option<f64>) -> Option<f64> {
    seconds.filter(|value| value.is_finite() && (0.0..=MAX_EPOCH_SECONDS).contains(value))
}

/// Persists the projects, and every conversation with [`persist_conversation`].
pub(crate) async fn persist_records(
    transaction: &mut Tx<'_>,
    scope: &ExportScope<'_>,
    records: &ParsedConversations,
) -> Result<(), ReparseError> {
    let projects = persist_projects(
        transaction,
        scope.account_id,
        scope.export_id,
        records,
        scope.parser,
    )
    .await?;
    for parsed in &records.conversations {
        let project = project_external_id_of(records, &parsed.external_id);
        let id = project.as_ref().and_then(|id| projects.get(id).copied());
        persist_conversation(transaction, scope, parsed, project.zip(id)).await?;
    }
    Ok(())
}

/// Persists what an export shows of one conversation, and says what that is to the shared row.
///
/// The content that the provider changed last is the current one. An older version is recorded as
/// shown by the export, and only the messages that no other export holds are written.
pub(crate) async fn persist_conversation(
    transaction: &mut Tx<'_>,
    scope: &ExportScope<'_>,
    parsed: &ParsedConversation,
    project: Option<(String, Uuid)>,
) -> Result<Standing, ReparseError> {
    let digest = conversation_digest(parsed);
    let standing = conversation_standing(
        transaction,
        scope,
        &parsed.external_id,
        storable_epoch(parsed.updated_at_epoch_seconds),
    )
    .await?;
    if standing == Standing::Repeated {
        return Ok(standing);
    }
    // One row per provider conversation id for the account, shared by every export that
    // holds it (XR-021 CONTRACTS.md R3-06).
    let (id, held): (Uuid, Option<String>) = sqlx::query_as(
        "INSERT INTO chatgpt_archive.conversations
         (id, account_id, external_id, first_seen_export, last_seen_export)
         VALUES ($1, $2, $3, $4, $4)
         ON CONFLICT (account_id, external_id) DO UPDATE
         SET updated_at = now(),
             first_seen_export = COALESCE(chatgpt_archive.conversations.first_seen_export, $4),
             last_seen_export = $4
         RETURNING id, content_digest",
    )
    .bind(Uuid::now_v7())
    .bind(scope.account_id)
    .bind(&parsed.external_id)
    .bind(scope.export_id)
    .fetch_one(&mut **transaction)
    .await?;
    observe(
        transaction,
        scope.export_id,
        CONVERSATION,
        id,
        Some(&digest),
    )
    .await?;
    if held.as_deref() == Some(digest.as_str()) {
        observe_messages(transaction, scope.export_id, id, parsed).await?;
        return Ok(standing);
    }
    let parser = scope.parser;
    let (project_external_id, project_id) = project.unzip();
    keep_conversation_version(
        transaction,
        id,
        &digest,
        &ConversationVersion {
            conversation: parsed.clone(),
            project_external_id,
            parser_name: parser.name.clone(),
            parser_version: parser.version.clone(),
        },
    )
    .await?;
    let stamp = (parser.name.as_str(), parser.version.as_str());
    if standing == Standing::Past {
        if !has_revision(transaction, id, &digest).await? {
            append_revision(transaction, id, scope.export_id, &digest, stamp).await?;
        }
        let kept = messages_of_other_exports(transaction, scope.export_id, id).await?;
        persist_messages(transaction, scope.export_id, id, parsed, &kept).await?;
        return Ok(standing);
    }
    append_revision(transaction, id, scope.export_id, &digest, stamp).await?;
    set_conversation_digest(transaction, id, &digest).await?;
    persist_header(transaction, id, project_id, parsed, parser).await?;
    persist_messages(transaction, scope.export_id, id, parsed, &HashSet::new()).await?;
    Ok(standing)
}

/// The messages that an export presented are evidence of it too, so deleting an earlier export
/// keeps them with the conversation that stays. A message that only an earlier version held is not.
async fn observe_messages(
    transaction: &mut Tx<'_>,
    export_id: Uuid,
    conversation_id: Uuid,
    parsed: &ParsedConversation,
) -> Result<(), sqlx::Error> {
    let presented: Vec<&str> = parsed
        .messages
        .iter()
        .map(|message| message.external_id.as_str())
        .collect();
    sqlx::query(
        "INSERT INTO chatgpt_archive.export_entity_observations
         (export_id, entity_kind, entity_id)
         SELECT $1, 'message', m.id FROM chatgpt_archive.messages m
         WHERE m.conversation_id = $2 AND m.external_id = ANY($3)
         ON CONFLICT (export_id, entity_kind, entity_id) DO UPDATE SET observed_at = now()",
    )
    .bind(export_id)
    .bind(conversation_id)
    .bind(&presented)
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

/// The messages of a conversation that an older version of `export_id` leaves alone: all but those
/// that only this export showed.
async fn messages_of_other_exports(
    transaction: &mut Tx<'_>,
    export_id: Uuid,
    conversation_id: Uuid,
) -> Result<HashSet<String>, sqlx::Error> {
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT m.external_id FROM chatgpt_archive.messages m
         WHERE m.conversation_id = $1 AND m.external_id IS NOT NULL
           AND NOT (EXISTS (SELECT 1 FROM chatgpt_archive.export_entity_observations o
                            WHERE o.entity_kind = 'message' AND o.entity_id = m.id
                              AND o.export_id = $2)
                    AND NOT EXISTS (SELECT 1 FROM chatgpt_archive.export_entity_observations o
                                    WHERE o.entity_kind = 'message' AND o.entity_id = m.id
                                      AND o.export_id <> $2))",
    )
    .bind(conversation_id)
    .bind(export_id)
    .fetch_all(&mut **transaction)
    .await?;
    Ok(ids.into_iter().collect())
}

/// Upserts every project the parse evidenced and returns provider id to row id.
///
/// A project's parser stamp moves to `parser` only when its content changed, so a
/// newer parser release that reads the same project does not make it look new.
///
/// # Errors
///
/// Returns the database or encoding error when a row cannot be written.
pub(crate) async fn persist_projects(
    transaction: &mut Tx<'_>,
    tenant_id: Uuid,
    export_id: Uuid,
    parsed: &ParsedConversations,
    parser: &ParserId,
) -> Result<BTreeMap<String, Uuid>, VersionError> {
    let mut ids = BTreeMap::new();
    for project in &parsed.projects {
        let mut version = ProjectVersion {
            title: project.title.clone(),
            description: project.description.clone(),
            instructions: instruction_text(project),
            parser_name: parser.name.clone(),
            parser_version: parser.version.clone(),
        };
        let digest = version.digest();
        let (id, stamp_name, stamp_version): (Uuid, Option<String>, Option<String>) =
            sqlx::query_as(
                "INSERT INTO chatgpt_archive.projects
                 (id, account_id, external_id, title, description, instructions,
                  first_seen_export, last_seen_export, parser_name, parser_version,
                  content_digest)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $7, $8, $9, $10)
                 ON CONFLICT (account_id, external_id) DO UPDATE
                 SET parser_name = CASE WHEN chatgpt_archive.projects.content_digest = $10
                                         AND chatgpt_archive.projects.parser_name IS NOT NULL
                                    THEN chatgpt_archive.projects.parser_name
                                    ELSE EXCLUDED.parser_name END,
                     parser_version = CASE WHEN chatgpt_archive.projects.content_digest = $10
                                            AND chatgpt_archive.projects.parser_version
                                                IS NOT NULL
                                       THEN chatgpt_archive.projects.parser_version
                                       ELSE EXCLUDED.parser_version END,
                     title = EXCLUDED.title, description = EXCLUDED.description,
                     instructions = EXCLUDED.instructions,
                     content_digest = EXCLUDED.content_digest,
                     first_seen_export = COALESCE(chatgpt_archive.projects.first_seen_export,
                                                  EXCLUDED.first_seen_export),
                     last_seen_export = EXCLUDED.last_seen_export, updated_at = now()
                 RETURNING id, parser_name, parser_version",
            )
            .bind(Uuid::now_v7())
            .bind(tenant_id)
            .bind(&project.external_id)
            .bind(&version.title)
            .bind(&version.description)
            .bind(&version.instructions)
            .bind(export_id)
            .bind(&parser.name)
            .bind(&parser.version)
            .bind(&digest)
            .fetch_one(&mut **transaction)
            .await?;
        // The stamp the row carries now is the one this content was first written under.
        version.parser_name = stamp_name.unwrap_or(version.parser_name);
        version.parser_version = stamp_version.unwrap_or(version.parser_version);
        observe(transaction, export_id, PROJECT, id, Some(&digest)).await?;
        keep_project_version(transaction, id, &version).await?;
        ids.insert(project.external_id.clone(), id);
    }
    Ok(ids)
}

/// The project's instructions as one text: each instruction in provider order,
/// separated by a blank line. String content is kept verbatim and any other
/// provider shape is kept as its JSON text, so nothing is dropped.
fn instruction_text(project: &ParsedProject) -> Option<String> {
    let mut instructions: Vec<_> = project.instructions.iter().collect();
    instructions.sort_by_key(|instruction| instruction.ordinal);
    let texts: Vec<String> = instructions
        .into_iter()
        .map(|instruction| match &instruction.content {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        })
        .collect();
    (!texts.is_empty()).then(|| texts.join("\n\n"))
}

/// Writes the header of a conversation and stamps it with the parser that read this content.
///
/// # Errors
///
/// Returns the database error when the row cannot be written.
pub(crate) async fn persist_header(
    transaction: &mut Tx<'_>,
    conversation_id: Uuid,
    project_id: Option<Uuid>,
    conversation: &ParsedConversation,
    parser: &ParserId,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE chatgpt_archive.conversations
         SET title = $2,
             project_id = COALESCE($3, project_id),
             provider_created_at = to_timestamp($4::double precision),
             provider_updated_at = to_timestamp($5::double precision),
             parser_name = $6,
             parser_version = $7,
             updated_at = now()
         WHERE id = $1",
    )
    .bind(conversation_id)
    .bind(&conversation.title)
    .bind(project_id)
    .bind(storable_epoch(conversation.created_at_epoch_seconds))
    .bind(storable_epoch(conversation.updated_at_epoch_seconds))
    .bind(&parser.name)
    .bind(&parser.version)
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

/// The provider id of the project the project list places a conversation in.
pub(crate) fn project_external_id_of(
    parsed: &ParsedConversations,
    conversation_external_id: &str,
) -> Option<String> {
    parsed
        .projects
        .iter()
        .find(|project| {
            project
                .conversation_external_ids
                .iter()
                .any(|id| id == conversation_external_id)
        })
        .map(|project| project.external_id.clone())
}
