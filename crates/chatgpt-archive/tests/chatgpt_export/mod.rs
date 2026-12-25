//! Records in the publicly described shape of the `ChatGPT` export, written by hand from that
//! description. Every id, name and text is invented.
#![allow(
    dead_code,
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "shared fixtures; each test binary uses a different subset"
)]

pub(crate) mod releases;
pub(crate) mod talks;

use serde_json::{Map, Value, json};

/// An image of a person, as a pointer and as a file.
pub(crate) const PHOTO: &str = "file-Aa11Bb22Cc33Dd44Ee55";
/// An image of the assistant.
pub(crate) const DRAWING: &str = "file_00000000aabbccddeeff001122334455";

pub(crate) fn bytes(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).expect("the fixture serializes")
}

/// A message with this author, content and time.
pub(crate) fn message(id: &str, role: &str, content: &Value) -> Value {
    json!({
        "id": id,
        "author": {"role": role, "name": null, "metadata": {}},
        "create_time": 1_793_520_000.5,
        "update_time": null,
        "content": content,
        "status": "finished_successfully",
        "end_turn": true,
        "weight": 1.0,
        "metadata": {"model_slug": "gpt-5"},
        "recipient": "all",
        "channel": null
    })
}

pub(crate) fn text(value: &str) -> Value {
    json!({"content_type": "text", "parts": [value]})
}

/// A conversation whose nodes hold `(node, parent, message)`.
pub(crate) fn conversation(id: &str, nodes: &[(&str, Option<&str>, Value)]) -> Value {
    let mapping: Map<String, Value> = nodes
        .iter()
        .map(|(node, parent, message)| {
            (
                (*node).to_owned(),
                json!({"id": node, "parent": parent, "message": message}),
            )
        })
        .collect();
    json!({
        "id": id,
        "conversation_id": id,
        "title": format!("Garden {id}"),
        "create_time": 1_793_520_000.25,
        "update_time": 1_793_523_600.0,
        "mapping": mapping,
        "current_node": nodes.last().map(|node| node.0),
        "is_archived": false
    })
}

/// A conversation with one question.
pub(crate) fn question(id: &str, value: &str) -> Value {
    conversation(
        id,
        &[
            ("root", None, Value::Null),
            (
                "n-1",
                Some("root"),
                message(&format!("m-{id}"), "user", &text(value)),
            ),
        ],
    )
}
