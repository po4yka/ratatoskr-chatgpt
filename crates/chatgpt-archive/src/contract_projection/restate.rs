//! States one unchanged project or conversation again.
//!
//! Edge asks for it when a user brings a deleted item back to the library, and Knowledge consumes the
//! fact. An import that
//! reads the same content is no news and queues nothing, so this path builds the fact from the
//! stored rows and queues it past that comparison. It writes nothing else.

use ratatoskr_identifiers::TenantRef;
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use super::reannounce::{conversation_updated, retained_conversation, retained_project};
use super::{FactContent, ProjectRow, ProjectionError, messages, project_select, serialized_len};
use crate::Database;
use crate::outbox::OutboxPlacement;
use crate::pg_instant::database_now;

type Tx<'a> = Transaction<'a, Postgres>;

/// The families of sources that the archive owns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
pub(crate) enum Family {
    #[serde(rename = "ai_archive_conversation")]
    Conversation,
    #[serde(rename = "ai_archive_project")]
    Project,
}

/// What came of a request to state one source again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Restatement {
    /// The fact with the present content is queued.
    Stated,
    /// The archive holds the source, and announces it to nobody or not to this user, or its fact
    /// is larger than the bus takes.
    Unavailable,
    /// The account holds no such source.
    NotFound,
}

/// Queues the fact of one source of `account_id` again, for `owner`. The caller holds the lock of
/// the account, so no import and no deletion changes the rows meanwhile.
pub(crate) async fn restate(
    transaction: &mut Tx<'_>,
    account_id: Uuid,
    owner: TenantRef,
    (family, source_id): (Family, Uuid),
    content: &FactContent<'_>,
) -> Result<Restatement, ProjectionError> {
    let now = database_now(transaction).await?;
    let known = match family {
        Family::Project => {
            let row: Option<ProjectRow> = sqlx::query_as(concat!(
                project_select!(),
                " WHERE p.id = $1 AND p.account_id = $2"
            ))
            .bind(source_id)
            .bind(account_id)
            .fetch_optional(&mut **transaction)
            .await?;
            let Some(row) = row else {
                return Ok(Restatement::NotFound);
            };
            retained_project(transaction, now, row).await?
        }
        Family::Conversation => {
            let held: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM chatgpt_archive.conversations
                                WHERE id = $1 AND account_id = $2)",
            )
            .bind(source_id)
            .bind(account_id)
            .fetch_one(&mut **transaction)
            .await?;
            let row = messages::conversation_rows_of(transaction, &[source_id])
                .await?
                .pop();
            let Some(row) = row.filter(|_| held) else {
                return Ok(Restatement::NotFound);
            };
            match retained_conversation(transaction, now, row, content).await? {
                Some((import, fact)) => Some((import, conversation_updated(fact)?)),
                None => None,
            }
        }
    };
    // The archive that is the evidence went to the owner of its time. After a changed mapping
    // that is another user, who must not get a fact that this one asked for.
    let Some((import, event)) = known.filter(|(import, _)| import.owner == owner) else {
        return Ok(Restatement::Unavailable);
    };
    let event = event.occurring_at(now);
    if serialized_len(&event)? > content.max_event_bytes {
        return Ok(Restatement::Unavailable);
    }
    let placement = OutboxPlacement {
        account_id: Some(account_id),
        // Bound to the export it names, so deleting that export takes the fact with it.
        export_id: Some(import.export_id),
        // Every request states the source once more.
        deduplication_key: None,
    };
    Database::enqueue_normalized_event(transaction, &event, &placement).await?;
    Ok(Restatement::Stated)
}
