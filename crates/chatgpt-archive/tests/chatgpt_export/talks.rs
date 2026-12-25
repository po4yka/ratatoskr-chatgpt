//! Archives with a few short conversations, and what the import of them leaves.

use ratatoskr_chatgpt_archive::privacy_deletion::PrivacyDeletionScope;
use serde_json::{Value, json};

use super::{bytes, conversation, message, text};
use crate::common::archive_of;
use crate::common::sending::Sender;

pub(crate) const EARLY: f64 = 1_793_520_000.0;
pub(crate) const LATE: f64 = 1_793_600_000.0;

/// The conversation `id` as it was at `clock`, with this title and one line of messages.
pub(crate) fn talk(id: &str, clock: Option<f64>, title: &str, messages: &[(&str, &str)]) -> Value {
    let mut nodes = Vec::new();
    let mut parent = None;
    for (name, content) in messages {
        nodes.push((*name, parent, message(name, "user", &text(content))));
        parent = Some(*name);
    }
    let mut talk = conversation(id, &nodes);
    talk["title"] = json!(title);
    talk["update_time"] = json!(clock);
    talk
}

pub(crate) fn export(talks: &[Value]) -> Vec<u8> {
    archive_of(&[("conversations.json", &bytes(&json!(talks)))])
}

pub(crate) async fn titles(sender: &Sender) -> Vec<String> {
    sender
        .texts("SELECT title FROM chatgpt_archive.conversations ORDER BY external_id")
        .await
}

/// Each message with its parent, role and current text.
pub(crate) async fn messages(sender: &Sender) -> Vec<String> {
    sender
        .texts(
            "SELECT concat_ws('|', m.external_id, COALESCE(p.external_id, '-'), m.role,
                              (SELECT string_agg(c.payload #>> '{}', '+' ORDER BY c.ordinal)
                               FROM chatgpt_archive.content_parts c
                               WHERE c.message_id = m.id AND c.revision = m.content_revision))
             FROM chatgpt_archive.messages m
             LEFT JOIN chatgpt_archive.messages p ON p.id = m.parent_message_id
             ORDER BY m.external_id",
        )
        .await
}

/// The conversation facts, oldest first: the type, the title and the ids of the messages.
pub(crate) async fn facts(sender: &Sender) -> Vec<String> {
    sender
        .texts(
            "SELECT split_part(event_type, '.', 3) || ':' ||
                    (payload #>> '{payload,conversation,title}') || ':' ||
                    COALESCE((SELECT string_agg(m ->> 'external_message_id', ',' ORDER BY m ->> 'external_message_id')
                     FROM jsonb_array_elements(payload #> '{payload,conversation,messages}') m), '')
             FROM chatgpt_archive.outbox_events
             WHERE event_type LIKE 'ai_archive.conversation.%' ORDER BY id",
        )
        .await
}

pub(crate) async fn delete(sender: &Sender, archive: &[u8]) {
    let (_, ai_archive_id, account) = sender.export_of(archive).await;
    sender
        .fixture
        .delete(account, PrivacyDeletionScope::Archive { ai_archive_id })
        .await;
}
