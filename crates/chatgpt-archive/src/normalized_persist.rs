//! Persists the normalized detail that contract facts are projected from.
//!
//! The initial import and an applied reparse share these writers, so the rows a
//! fact is built from are identical on both paths: projects, conversation
//! headers, messages with their provider order and times, and content-part
//! revisions. Nothing here reads the in-memory parse again after the rows are
//! written; `contract_projection` reads the rows back.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};

use serde_json::Value;
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use crate::conversation_messages::persist_messages;
use crate::entity_versions::{
    CONVERSATION, ConversationVersion, PROJECT, Presented, ProjectVersion, Standing, VersionError,
    append_revision, has_revision, is_older, keep_conversation_version, keep_project_version,
    observe, presented, set_conversation_digest, winning_digest,
};
use crate::reconciliation::digest::conversation_digest;
use crate::record_restore::{restore_conversation, restore_project, retained_versions};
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
    let projects = persist_projects(transaction, scope, records).await?;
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
/// shown by the export, and only the messages that no other export holds are written. The content
/// that the export showed before is no news, whatever the row holds now.
pub(crate) async fn persist_conversation(
    transaction: &mut Tx<'_>,
    scope: &ExportScope<'_>,
    parsed: &ParsedConversation,
    project: Option<(String, Uuid)>,
) -> Result<Standing, ReparseError> {
    let before = presented(transaction, scope, CONVERSATION, &parsed.external_id).await?;
    let (version, is_latest) = with_earlier_reading(parsed, before.as_ref());
    let digest = conversation_digest(&version);
    // One row per provider conversation id for the account, shared by every export that
    // holds it (XR-021 CONTRACTS.md R3-06).
    let (id, held): (Uuid, Option<String>) = sqlx::query_as(
        "INSERT INTO chatgpt_archive.conversations
         (id, account_id, external_id, first_seen_export, last_seen_export, listed_at)
         VALUES ($1, $2, $3, $4, $4, COALESCE(to_timestamp($5::double precision), now()))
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
    .bind(storable_epoch(version.created_at_epoch_seconds))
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
    let shown_before = before
        .as_ref()
        .is_some_and(|before| before.digest == digest);
    let standing = if shown_before || held.as_deref() == Some(digest.as_str()) {
        link_project(transaction, id, &digest, project, shown_before).await?;
        if held.as_deref() == Some(digest.as_str()) {
            Standing::Current
        } else {
            Standing::Past
        }
    } else {
        persist_version(transaction, scope, (id, held), &version, &digest, project).await?
    };
    observe_messages(transaction, scope.export_id, id, parsed).await?;
    Ok(if is_latest { standing } else { Standing::Past })
}

/// The version that an export shows once `parsed` is read, and whether its header is that of
/// `parsed`.
///
/// An export has one version of a record. Of two copies in one archive the later `update_time`
/// counts, and a newer reading replaces an earlier one. The messages that only the other one has
/// are added, so no text is lost and a deletion can write them again.
fn with_earlier_reading<'a>(
    parsed: &'a ParsedConversation,
    before: Option<&'a Presented>,
) -> (Cow<'a, ParsedConversation>, bool) {
    let Some((read_now, earlier)) =
        before.and_then(|before| Some((before.read_now, before.conversation.as_ref()?)))
    else {
        return (Cow::Borrowed(parsed), true);
    };
    let is_latest = !(read_now
        && is_older(
            storable_epoch(parsed.updated_at_epoch_seconds),
            storable_epoch(earlier.updated_at_epoch_seconds),
        ));
    let (latest, other) = if is_latest {
        (parsed, earlier)
    } else {
        (earlier, parsed)
    };
    let known: HashSet<&str> = latest
        .messages
        .iter()
        .map(|message| message.external_id.as_str())
        .collect();
    let mut version = Cow::Borrowed(latest);
    for message in &other.messages {
        if !known.contains(message.external_id.as_str()) {
            version.to_mut().messages.push(message.clone());
        }
    }
    (version, is_latest)
}

/// Puts a conversation whose content is known into its project. An archive can name the project
/// that an earlier one, or an earlier parser, did not. When the export only shows again what it
/// showed before, it fills what is missing and moves nothing.
async fn link_project(
    transaction: &mut Tx<'_>,
    conversation_id: Uuid,
    digest: &str,
    project: Option<(String, Uuid)>,
    only_missing: bool,
) -> Result<(), sqlx::Error> {
    let Some((external_id, project_id)) = project else {
        return Ok(());
    };
    sqlx::query(
        "UPDATE chatgpt_archive.entity_versions
         SET snapshot = jsonb_set(snapshot, '{project_external_id}', to_jsonb($3::text))
         WHERE entity_kind = 'conversation' AND entity_id = $1 AND content_digest = $2
           AND snapshot ->> 'project_external_id' IS DISTINCT FROM $3
           AND (NOT $4 OR snapshot ->> 'project_external_id' IS NULL)",
    )
    .bind(conversation_id)
    .bind(digest)
    .bind(external_id)
    .bind(only_missing)
    .execute(&mut **transaction)
    .await?;
    sqlx::query(
        "UPDATE chatgpt_archive.conversations SET project_id = $3
         WHERE id = $1 AND content_digest = $2 AND project_id IS DISTINCT FROM $3
           AND (NOT $4 OR project_id IS NULL)",
    )
    .bind(conversation_id)
    .bind(digest)
    .bind(project_id)
    .bind(only_missing)
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

/// Writes a version that neither the export showed before nor the row holds. The row then shows
/// the version that wins among those of all archives.
async fn persist_version(
    transaction: &mut Tx<'_>,
    scope: &ExportScope<'_>,
    (id, held): (Uuid, Option<String>),
    version: &ParsedConversation,
    digest: &str,
    project: Option<(String, Uuid)>,
) -> Result<Standing, ReparseError> {
    let parser = scope.parser;
    let (project_external_id, project_id) = project.unzip();
    keep_conversation_version(
        transaction,
        id,
        digest,
        &ConversationVersion {
            conversation: version.clone(),
            project_external_id,
            parser_name: parser.name.clone(),
            parser_version: parser.version.clone(),
        },
    )
    .await?;
    let stamp = (parser.name.as_str(), parser.version.as_str());
    let winner = winning_digest(transaction, id).await?;
    if winner.as_deref() == Some(digest) {
        append_revision(transaction, id, scope.export_id, digest, stamp).await?;
        set_conversation_digest(transaction, id, digest).await?;
        persist_header(transaction, id, project_id, version, parser).await?;
        persist_messages(transaction, scope.export_id, id, version, &HashSet::new()).await?;
        return Ok(Standing::Current);
    }
    if !has_revision(transaction, id, digest).await? {
        append_revision(transaction, id, scope.export_id, digest, stamp).await?;
    }
    if held == winner {
        let kept = messages_of_other_exports(transaction, scope.export_id, id).await?;
        persist_messages(transaction, scope.export_id, id, version, &kept).await?;
    } else {
        // The row showed an earlier reading of this export, and another archive wins now.
        let versions = retained_versions(transaction, CONVERSATION, id).await?;
        restore_conversation(transaction, scope.account_id, id, &versions).await?;
    }
    Ok(Standing::Past)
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

/// Persists every project the parse evidenced and returns provider id to row id.
///
/// A project has no time, so the version of the archive that was received last is the current one.
/// A row keeps the stamp of the parser that its content was first written under.
///
/// # Errors
///
/// Returns the database or encoding error when a row cannot be written.
async fn persist_projects(
    transaction: &mut Tx<'_>,
    scope: &ExportScope<'_>,
    parsed: &ParsedConversations,
) -> Result<BTreeMap<String, Uuid>, VersionError> {
    let mut ids = BTreeMap::new();
    for project in &parsed.projects {
        let version = ProjectVersion {
            title: project.title.clone(),
            description: project.description.clone(),
            instructions: instruction_text(project),
            parser_name: scope.parser.name.clone(),
            parser_version: scope.parser.version.clone(),
        };
        let digest = version.digest();
        let before = presented(transaction, scope, PROJECT, &project.external_id).await?;
        let (id, held): (Uuid, Option<String>) = sqlx::query_as(
            "INSERT INTO chatgpt_archive.projects
             (id, account_id, external_id, first_seen_export, last_seen_export)
             VALUES ($1, $2, $3, $4, $4)
             ON CONFLICT (account_id, external_id) DO UPDATE
             SET first_seen_export = COALESCE(chatgpt_archive.projects.first_seen_export,
                                              EXCLUDED.first_seen_export),
                 last_seen_export = EXCLUDED.last_seen_export, updated_at = now()
             RETURNING id, content_digest",
        )
        .bind(Uuid::now_v7())
        .bind(scope.account_id)
        .bind(&project.external_id)
        .bind(scope.export_id)
        .fetch_one(&mut **transaction)
        .await?;
        observe(transaction, scope.export_id, PROJECT, id, Some(&digest)).await?;
        keep_project_version(transaction, id, &version).await?;
        ids.insert(project.external_id.clone(), id);
        if before.is_some_and(|before| before.digest == digest) {
            continue;
        }
        let versions = retained_versions(transaction, PROJECT, id).await?;
        if let Some(latest) = versions.last()
            && held.as_ref() != Some(&latest.1)
        {
            restore_project(transaction, id, latest).await?;
        }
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
             current_external_message_id = $8,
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
    .bind(
        conversation
            .provider_metadata
            .get("current_node")
            .and_then(Value::as_str),
    )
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
