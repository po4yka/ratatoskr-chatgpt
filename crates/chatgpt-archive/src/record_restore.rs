//! Puts records back to what the retained exports hold (XR-021
//! CONTRACTS.md R3-06 and S07).
//!
//! A project or conversation is one shared row that carries the current content, and a
//! conversation's content parts are an append-only history that no export owns. Deleting the
//! export that wrote some of that content must not leave the content behind in the row, the
//! history, the snapshots or the fact announced for the survivor. Each export names the digest
//! of the version it presented, so a record is stale when a version or a revision that it keeps is
//! named by no retained export. It is then rebuilt from the versions retained exports name, oldest
//! export first and with the rules of the import, so it ends as an import of these exports would
//! leave it. A reparse uses the same functions when another export wins than the one it read.

use std::collections::{BTreeMap, HashSet};

use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use crate::ParserId;
use crate::chatgpt_export::files::named;
use crate::conversation_messages::persist_messages;
use crate::entity_versions::{
    ConversationVersion, PROJECT, ProjectVersion, VersionError, append_revision, has_revision,
    is_older, set_conversation_digest,
};
use crate::normalized_persist::{persist_header, storable_epoch};

type Tx<'a> = Transaction<'a, Postgres>;

/// One version a retained export presented: the export, the digest and the stored snapshot.
pub(crate) type Held = (Uuid, String, serde_json::Value);

/// The conversations whose history has content of `exports` that no other export presents now: an
/// archive can hold a record twice, and an earlier parser can have read another content. It must
/// run BEFORE the rows of `exports` are removed.
pub(crate) async fn conversations_with_history_of(
    transaction: &mut Tx<'_>,
    exports: &[Uuid],
) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT DISTINCT r.entity_id FROM chatgpt_archive.revisions r
         WHERE r.entity_table = 'conversations' AND r.observed_in = ANY($1)
           AND NOT EXISTS (SELECT 1 FROM chatgpt_archive.export_entity_observations o
                           WHERE o.entity_kind = 'conversation' AND o.entity_id = r.entity_id
                             AND o.content_digest = r.payload ->> 'digest'
                             AND NOT (o.export_id = ANY($1)))",
    )
    .bind(exports)
    .fetch_all(&mut **transaction)
    .await
}

/// Restores every project and conversation of the tenant that keeps content no retained export
/// holds, and drops the versions of records that no longer exist. It runs in the row-removal
/// transaction after the scope's rows and observations are gone. `with_history` comes from
/// [`conversations_with_history_of`]. Returns the conversations that were written again.
pub(crate) async fn restore_retained_versions(
    transaction: &mut Tx<'_>,
    tenant_id: Uuid,
    with_history: &[Uuid],
) -> Result<Vec<Uuid>, VersionError> {
    sqlx::query(
        "DELETE FROM chatgpt_archive.entity_versions v
         WHERE NOT EXISTS (SELECT 1 FROM chatgpt_archive.projects p
                           WHERE v.entity_kind = 'project' AND p.id = v.entity_id)
           AND NOT EXISTS (SELECT 1 FROM chatgpt_archive.conversations c
                           WHERE v.entity_kind = 'conversation' AND c.id = v.entity_id)",
    )
    .execute(&mut **transaction)
    .await?;
    let stale: Vec<(String, Uuid)> = sqlx::query_as(
        "SELECT DISTINCT v.entity_kind, v.entity_id
         FROM chatgpt_archive.entity_versions v
         WHERE NOT EXISTS (SELECT 1 FROM chatgpt_archive.export_entity_observations o
                           WHERE o.entity_kind = v.entity_kind AND o.entity_id = v.entity_id
                             AND o.content_digest = v.content_digest)
           AND (v.entity_id IN (SELECT id FROM chatgpt_archive.projects WHERE account_id = $1)
                OR v.entity_id IN (SELECT id FROM chatgpt_archive.conversations
                                   WHERE account_id = $1))
         UNION
         SELECT 'conversation', id FROM chatgpt_archive.conversations
         WHERE account_id = $1 AND id = ANY($2)
         ORDER BY 1, 2",
    )
    .bind(tenant_id)
    .bind(with_history)
    .fetch_all(&mut **transaction)
    .await?;
    let mut rebuilt = Vec::new();
    for (kind, id) in stale {
        let held = retained_versions(transaction, &kind, id).await?;
        // A record no retained export observes keeps whatever it holds: the scope removes it,
        // or it was never observed by an export at all.
        if let Some(newest) = held.last() {
            if kind == PROJECT {
                restore_project(transaction, id, newest).await?;
            } else {
                restore_conversation(transaction, tenant_id, id, &held).await?;
                rebuilt.push(id);
            }
        }
        sqlx::query(
            "DELETE FROM chatgpt_archive.entity_versions v
             WHERE v.entity_kind = $1 AND v.entity_id = $2
               AND NOT EXISTS (SELECT 1 FROM chatgpt_archive.export_entity_observations o
                               WHERE o.entity_kind = v.entity_kind AND o.entity_id = v.entity_id
                                 AND o.content_digest = v.content_digest)",
        )
        .bind(&kind)
        .bind(id)
        .execute(&mut **transaction)
        .await?;
    }
    Ok(rebuilt)
}

/// Writes the names of the files again that `files` lists: only a conversation that stays names a
/// file. The one that the provider changed last decides, as in an import.
pub(crate) async fn restore_file_names(
    transaction: &mut Tx<'_>,
    tenant_id: Uuid,
    files: &[Uuid],
) -> Result<(), sqlx::Error> {
    if files.is_empty() {
        return Ok(());
    }
    let messages: Vec<serde_json::Value> = sqlx::query_scalar(
        "SELECT m.provider_metadata -> 'attachments' FROM chatgpt_archive.messages m
         JOIN chatgpt_archive.conversations c ON c.id = m.conversation_id
         WHERE c.account_id = $1 AND m.provider_metadata ? 'attachments'
         ORDER BY c.provider_updated_at DESC NULLS LAST, c.id, m.source_ordinal, m.id",
    )
    .bind(tenant_id)
    .fetch_all(&mut **transaction)
    .await?;
    let mut names: BTreeMap<&str, (Option<&str>, Option<&str>)> = BTreeMap::new();
    for attachment in messages.iter().flat_map(named) {
        let (name, media_type) = names.entry(attachment.id).or_default();
        *name = name.or(attachment.name);
        *media_type = media_type.or(attachment.media_type);
    }
    let (ids, values): (Vec<&str>, Vec<_>) = names.into_iter().unzip();
    let (names, media_types): (Vec<_>, Vec<_>) = values.into_iter().unzip();
    sqlx::query(
        "UPDATE chatgpt_archive.assets a
         SET provider_name = n.name, media_type = n.media_type
         FROM chatgpt_archive.assets f
         LEFT JOIN unnest($2::text[], $3::text[], $4::text[]) AS n (external_id, name, media_type)
           ON n.external_id = f.external_id
         WHERE a.id = f.id AND f.id = ANY($1)",
    )
    .bind(files)
    .bind(ids)
    .bind(names)
    .bind(media_types)
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

/// The versions retained exports presented of one record, oldest export first (by `received_at`,
/// then export id).
pub(crate) async fn retained_versions(
    transaction: &mut Tx<'_>,
    kind: &str,
    id: Uuid,
) -> Result<Vec<Held>, sqlx::Error> {
    sqlx::query_as(
        "SELECT o.export_id, o.content_digest, v.snapshot
         FROM chatgpt_archive.export_entity_observations o
         JOIN chatgpt_archive.exports e ON e.id = o.export_id
         JOIN chatgpt_archive.entity_versions v
           ON v.entity_kind = o.entity_kind AND v.entity_id = o.entity_id
          AND v.content_digest = o.content_digest
         WHERE o.entity_kind = $1 AND o.entity_id = $2
         ORDER BY e.received_at, e.id",
    )
    .bind(kind)
    .bind(id)
    .fetch_all(&mut **transaction)
    .await
}

/// A project holds one state, so it takes the newest retained version.
pub(crate) async fn restore_project(
    transaction: &mut Tx<'_>,
    id: Uuid,
    (_, digest, snapshot): &Held,
) -> Result<(), VersionError> {
    let version: ProjectVersion = serde_json::from_value(snapshot.clone())?;
    sqlx::query(
        "UPDATE chatgpt_archive.projects
         SET title = $2, description = $3, instructions = $4, parser_name = $5,
             parser_version = $6, content_digest = $7, updated_at = now()
         WHERE id = $1",
    )
    .bind(id)
    .bind(&version.title)
    .bind(&version.description)
    .bind(&version.instructions)
    .bind(&version.parser_name)
    .bind(&version.parser_version)
    .bind(digest)
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

/// The version of a conversation that the row shows: its digest, what it holds and who brought it.
struct Shown<'a> {
    digest: &'a str,
    export_id: Uuid,
    version: ConversationVersion,
}

/// A conversation's content parts are a history, so they are written again from the retained
/// versions in the order the exports arrived, with the rule of the import: a version that the
/// provider changed before the shown one adds only the messages that are missing.
pub(crate) async fn restore_conversation(
    transaction: &mut Tx<'_>,
    tenant_id: Uuid,
    id: Uuid,
    held: &[Held],
) -> Result<(), VersionError> {
    sqlx::query(
        "DELETE FROM chatgpt_archive.content_parts
         WHERE message_id IN (SELECT id FROM chatgpt_archive.messages WHERE conversation_id = $1)",
    )
    .bind(id)
    .execute(&mut **transaction)
    .await?;
    let mut shown: Option<Shown<'_>> = None;
    let mut written = HashSet::new();
    let mut previous: Option<&str> = None;
    for (export_id, digest, snapshot) in held {
        if previous == Some(digest.as_str()) {
            continue;
        }
        previous = Some(digest.as_str());
        let version: ConversationVersion = serde_json::from_value(snapshot.clone())?;
        let past = shown.as_ref().is_some_and(|shown| {
            is_older(
                storable_epoch(version.conversation.updated_at_epoch_seconds),
                storable_epoch(shown.version.conversation.updated_at_epoch_seconds),
            )
        });
        let none = HashSet::new();
        let kept = if past { &written } else { &none };
        persist_messages(transaction, *export_id, id, &version.conversation, kept).await?;
        written.extend(
            version
                .conversation
                .messages
                .iter()
                .map(|message| message.external_id.clone()),
        );
        if !past {
            shown = Some(Shown {
                digest,
                export_id: *export_id,
                version,
            });
        }
    }
    match shown {
        Some(shown) => restore_header(transaction, tenant_id, id, &shown).await,
        None => Ok(()),
    }
}

/// Writes the header of the shown version, and a revision when the row changed or the history lost
/// the one of this version.
async fn restore_header(
    transaction: &mut Tx<'_>,
    tenant_id: Uuid,
    id: Uuid,
    shown: &Shown<'_>,
) -> Result<(), VersionError> {
    let version = &shown.version;
    let project_id: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM chatgpt_archive.projects WHERE account_id = $1 AND external_id = $2",
    )
    .bind(tenant_id)
    .bind(&version.project_external_id)
    .fetch_optional(&mut **transaction)
    .await?;
    let before: Option<String> = sqlx::query_scalar(
        "WITH before AS (SELECT content_digest FROM chatgpt_archive.conversations WHERE id = $1)
         UPDATE chatgpt_archive.conversations SET project_id = NULL WHERE id = $1
         RETURNING (SELECT content_digest FROM before)",
    )
    .bind(id)
    .fetch_one(&mut **transaction)
    .await?;
    persist_header(
        transaction,
        id,
        project_id,
        &version.conversation,
        &ParserId {
            name: version.parser_name.clone(),
            version: version.parser_version.clone(),
        },
    )
    .await?;
    set_conversation_digest(transaction, id, shown.digest).await?;
    if before.as_deref() != Some(shown.digest)
        || !has_revision(transaction, id, shown.digest).await?
    {
        append_revision(
            transaction,
            id,
            shown.export_id,
            shown.digest,
            (&version.parser_name, &version.parser_version),
        )
        .await?;
    }
    Ok(())
}
