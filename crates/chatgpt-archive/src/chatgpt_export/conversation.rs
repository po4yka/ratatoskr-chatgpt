//! One record of a conversations file as a conversation with its tree of messages.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};

use super::content::{self, Author};
use super::{ExportedConversation, FileReference, Findings, files};
use crate::normalized_persist::storable_epoch;
use crate::{MessageRole, ParsedConversation, ParsedMessage};

/// Known fields that stay in the raw archive only.
const CONVERSATION_RAW_ONLY: &[&str] = &[
    "conversation_id",
    "moderation_results",
    "plugin_ids",
    "conversation_template_id",
    "gizmo_type",
    "safe_urls",
    "blocked_urls",
    "default_model_slug",
    "conversation_origin",
    "voice",
    "async_status",
    "disabled_tool_ids",
    "is_do_not_remember",
    "memory_scope",
    "context_scopes",
    "sugar_item_id",
    "sugar_item_visible",
    "is_study_mode",
    "is_read_only",
    "owner",
    "pinned_time",
    "workspace_id",
];
const MESSAGE_RAW_ONLY: &[&str] = &["end_turn", "weight"];
const NODE_FIELDS: &[&str] = &["id", "message", "parent", "children"];

/// Parses one record, or answers `None` when it is no object with an id.
pub(super) fn parse(value: Value) -> Option<ExportedConversation> {
    let Value::Object(mut fields) = value else {
        return None;
    };
    let external_id = ["id", "conversation_id"].into_iter().find_map(|name| {
        fields
            .get(name)
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
    })?;
    fields.remove("id");
    let mut findings = Findings::default();
    let title = text(fields.remove("title"));
    let created = epoch(fields.remove("create_time"), &mut findings);
    let updated = epoch(fields.remove("update_time"), &mut findings);
    let (messages, files) = if let Some(Value::Object(mapping)) = fields.remove("mapping") {
        messages(mapping, &mut findings)
    } else {
        findings.missing_trees = 1;
        (Vec::new(), Vec::new())
    };
    let provider_metadata = kept(
        fields,
        CONVERSATION_RAW_ONLY,
        &["current_node", "gizmo_id", "is_archived", "is_starred"],
        &mut findings,
    );
    Some(ExportedConversation {
        conversation: ParsedConversation {
            external_id,
            title,
            created_at_epoch_seconds: created,
            updated_at_epoch_seconds: updated,
            provider_metadata,
            messages,
        },
        files,
        findings,
    })
}

/// What stays beside the modelled fields: the `kept` ones, and each field that no list names, which
/// is also counted.
fn kept(
    fields: Map<String, Value>,
    raw_only: &[&str],
    kept: &[&str],
    findings: &mut Findings,
) -> Value {
    let mut metadata = Map::new();
    for (key, value) in fields {
        if value.is_null() || raw_only.contains(&key.as_str()) {
            continue;
        }
        if !kept.contains(&key.as_str()) {
            findings.unknown_records = findings.unknown_records.saturating_add(1);
        }
        metadata.insert(key, value);
    }
    Value::Object(metadata)
}

fn text(value: Option<Value>) -> Option<String> {
    match value {
        Some(Value::String(text)) => Some(text),
        _ => None,
    }
}

/// Provider epoch seconds. A value that no instant can hold is left out and counted.
fn epoch(value: Option<Value>, findings: &mut Findings) -> Option<f64> {
    let value = value.filter(|value| !value.is_null())?;
    let seconds = storable_epoch(value.as_f64());
    if seconds.is_none() {
        findings.unreadable_times = findings.unreadable_times.saturating_add(1);
    }
    seconds
}

/// One node of the tree.
struct Node {
    parent: Option<String>,
    message: Option<Map<String, Value>>,
    created: Option<f64>,
}

/// The messages of a tree, each after its parent, and the files they name.
///
/// A node without a message has no row, so a message below it belongs to the nearest message
/// above. Siblings follow their time, and the id decides between equal ones.
fn messages(
    mapping: Map<String, Value>,
    findings: &mut Findings,
) -> (Vec<ParsedMessage>, Vec<FileReference>) {
    let mut nodes: BTreeMap<String, Node> = mapping
        .into_iter()
        .map(|(id, value)| (id, node(value, findings)))
        .collect();
    let mut children: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut roots: Vec<&str> = Vec::new();
    for (id, node) in &nodes {
        match node.parent.as_deref() {
            Some(parent) if nodes.contains_key(parent) => {
                children.entry(parent).or_default().push(id);
            }
            parent => {
                roots.push(id);
                findings.unlinked_messages += u64::from(parent.is_some());
            }
        }
    }
    let by_time = |left: &&str, right: &&str| {
        let time = |id: &str| nodes.get(id).and_then(|node| node.created);
        match (time(left), time(right)) {
            (Some(left_time), Some(right_time)) => left_time.total_cmp(&right_time),
            (left_time, right_time) => left_time.is_none().cmp(&right_time.is_none()),
        }
        .then_with(|| left.cmp(right))
    };
    roots.sort_by(by_time);
    for ids in children.values_mut() {
        ids.sort_by(by_time);
    }

    let mut order: Vec<String> = Vec::with_capacity(nodes.len());
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut walk = |start: &str, order: &mut Vec<String>| {
        let Some((start, _)) = nodes.get_key_value(start) else {
            return false;
        };
        let mut open = vec![start.as_str()];
        let mut walked = false;
        while let Some(id) = open.pop() {
            if !seen.insert(id) {
                continue;
            }
            walked = true;
            order.push(id.to_owned());
            open.extend(children.get(id).into_iter().flatten().rev());
        }
        walked
    };
    for root in &roots {
        walk(root, &mut order);
    }
    // Only a cycle is left without a root. Its first node becomes one.
    let mut cut: BTreeSet<String> = BTreeSet::new();
    for id in nodes.keys() {
        if walk(id, &mut order) {
            findings.unlinked_messages = findings.unlinked_messages.saturating_add(1);
            cut.insert(id.clone());
        }
    }

    let mut above: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut taken: BTreeSet<String> = BTreeSet::new();
    let mut parsed = Vec::new();
    let mut files: Vec<FileReference> = Vec::new();
    for id in order {
        let Some(node) = nodes.remove(&id) else {
            continue;
        };
        let parent = node
            .parent
            .filter(|_| !cut.contains(&id))
            .and_then(|parent| above.get(&parent).cloned().flatten());
        let Some(message) = node.message else {
            above.insert(id, parent);
            continue;
        };
        let (message, named) = message_of(&id, parent, message, findings);
        above.insert(id, Some(message.external_id.clone()));
        if !taken.insert(message.external_id.clone()) {
            // Two nodes with one message id: the first one is the message.
            findings.unknown_records = findings.unknown_records.saturating_add(1);
            continue;
        }
        for file in named {
            if !files.iter().any(|known| known.id == file.id) {
                files.push(file);
            }
        }
        parsed.push(message);
    }
    (parsed, files)
}

fn node(value: Value, findings: &mut Findings) -> Node {
    let mut fields = if let Value::Object(fields) = value {
        fields
    } else {
        findings.unknown_records = findings.unknown_records.saturating_add(1);
        Map::new()
    };
    let other = fields
        .iter()
        .filter(|(key, value)| !NODE_FIELDS.contains(&key.as_str()) && !value.is_null())
        .count();
    findings.unknown_records = findings
        .unknown_records
        .saturating_add(u64::try_from(other).unwrap_or(u64::MAX));
    let message = match fields.remove("message") {
        Some(Value::Object(message)) => Some(message),
        None | Some(Value::Null) => None,
        Some(_) => {
            findings.unknown_records = findings.unknown_records.saturating_add(1);
            None
        }
    };
    Node {
        parent: text(fields.remove("parent")).filter(|parent| !parent.is_empty()),
        created: message
            .as_ref()
            .and_then(|message| message.get("create_time"))
            .and_then(Value::as_f64),
        message,
    }
}

fn message_of(
    node_id: &str,
    parent: Option<String>,
    mut fields: Map<String, Value>,
    findings: &mut Findings,
) -> (ParsedMessage, Vec<FileReference>) {
    let external_id = text(fields.remove("id"))
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| node_id.to_owned());
    let author = fields.remove("author").unwrap_or_default();
    let role_name = author.get("role").and_then(Value::as_str);
    let role = match role_name {
        Some("system") => MessageRole::System,
        Some("user") => MessageRole::User,
        Some("assistant") => MessageRole::Assistant,
        Some("tool") => MessageRole::Tool,
        _ => {
            findings.unknown_records = findings.unknown_records.saturating_add(1);
            MessageRole::Unknown
        }
    };
    let mut metadata = match fields.remove("metadata") {
        Some(Value::Object(metadata)) => metadata,
        _ => Map::new(),
    };
    let content = fields.remove("content").unwrap_or_default();
    let named = files::of_message(role_name, &content, metadata.get("attachments"));
    if let Some(name) = author.get("name").filter(|name| !name.is_null()) {
        fields.insert("author_name".to_owned(), name.clone());
    }
    if let Some(kind) = content.get("content_type") {
        fields.insert("content_type".to_owned(), json!(kind));
    }
    // The other keys of `metadata` change without notice and stay in the raw archive only.
    for name in ["attachments", "citations", "content_references"] {
        if let Some(value) = metadata.remove(name) {
            fields.insert(name.to_owned(), value);
        }
    }
    let (parts, unknown) = content::parts(
        Author {
            role: role_name,
            recipient: fields.get("recipient").and_then(Value::as_str),
        },
        content,
    );
    findings.unknown_records = findings.unknown_records.saturating_add(unknown);
    let message = ParsedMessage {
        external_id,
        parent_external_id: parent,
        role,
        created_at_epoch_seconds: epoch(fields.remove("create_time"), findings),
        updated_at_epoch_seconds: epoch(fields.remove("update_time"), findings),
        model_slug: text(metadata.remove("model_slug")),
        provider_metadata: kept(
            fields,
            MESSAGE_RAW_ONLY,
            &[
                "author_name",
                "content_type",
                "attachments",
                "citations",
                "content_references",
                "recipient",
                "channel",
                "status",
            ],
            findings,
        ),
        parts,
    };
    (message, named)
}
