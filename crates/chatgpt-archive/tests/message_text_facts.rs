//! A fact carries the whole text of every message, and the texts of a project, also when one part
//! of the contract cannot hold them as they came (`docs/specs/archive-fact-projection.md`).
#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "integration-test scaffolding: a failed setup step must fail the test loudly"
)]

mod chatgpt_export;
mod common;

use chatgpt_export::{bytes, conversation, message, question};
use common::sending::{Sender, USER};
use common::{archive_of, drain, zip_of};
use serde_json::{Value, json};

/// The longest text that a part or a field of a fact can hold.
const LIMIT: usize = 65_536;

/// `count` different words with a space or a line break after each. The archive inspection refuses
/// a text that compresses too well.
fn words(count: usize) -> String {
    (0..count).fold(String::new(), |text, number| {
        text + "wörd" + &number.to_string() + if number % 9 == 0 { "\n" } else { " " }
    })
}

/// The facts of this subject, oldest first.
async fn facts(sender: &Sender, subject: &str) -> Vec<Value> {
    sqlx::query_scalar(
        "SELECT payload #> ARRAY['payload', $1] FROM chatgpt_archive.outbox_events
         WHERE event_type LIKE 'ai_archive.' || $1 || '.%' ORDER BY id",
    )
    .bind(subject)
    .fetch_all(sender.pool())
    .await
    .expect("the facts are readable")
}

/// The parts of the only message of the only fact after an import of `talk`.
async fn parts(sender: &Sender, talk: &Value) -> Vec<Value> {
    let archive = archive_of(&[("conversations.json", &bytes(&json!([talk])))]);
    sender.import(&archive).await;
    let facts = facts(sender, "conversation").await;
    assert_eq!(facts.len(), 1, "the conversation is announced once");
    facts[0]["messages"][0]["parts"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn texts(parts: &[Value]) -> Vec<&str> {
    parts
        .iter()
        .filter(|part| part["part_kind"] == "text")
        .filter_map(|part| part["text"].as_str())
        .collect()
}

#[tokio::test]
async fn a_control_character_does_not_cost_the_text_of_its_message() {
    let sender = Sender::new().await;
    let log = "\u{1b}[31mpump\u{1b}[0m failed\r\n\tretry\u{7f}é";
    let content = json!({"content_type": "text", "parts": [log, "What now?"]});
    let talk = conversation("c-1", &[("n-1", None, message("m-1", "user", &content))]);
    let parts = parts(&sender, &talk).await;
    let archived = sender
        .texts("SELECT payload #>> '{}' FROM chatgpt_archive.content_parts ORDER BY ordinal")
        .await;
    sender.finish().await;

    assert_eq!(
        texts(&parts),
        [" [31mpump [0m failed\r\n\tretry é", "What now?"]
    );
    assert_eq!(archived[0], log, "the archive keeps the text");
}

#[tokio::test]
async fn a_long_text_goes_out_in_parts_that_split_no_word() {
    let sender = Sender::new().await;
    let long = words(30_000);
    let parts = parts(&sender, &question("c-1", &long)).await;
    sender.finish().await;

    let texts = texts(&parts);
    assert_eq!(texts.concat(), long, "nothing is lost and the order stays");
    assert_eq!(texts.len(), parts.len());
    assert_eq!(texts.len(), long.len().div_ceil(LIMIT));
    assert!(texts.iter().all(|text| text.len() <= LIMIT));
    assert!(texts.iter().all(|text| text.ends_with([' ', '\n'])));
}

#[tokio::test]
async fn a_text_at_the_limit_is_one_part_and_one_without_spaces_is_cut_at_a_character() {
    let digits: String = words(16_000).chars().filter(char::is_ascii_digit).collect();
    let (full, _) = digits.split_at(LIMIT);
    // The limit falls inside the second byte of a character.
    let long: String = "aa"
        .chars()
        .chain(full.chars().take(30_000).flat_map(|digit| [digit, 'é']))
        .collect();
    for (text, sizes) in [
        (full, vec![LIMIT]),
        (&long, vec![LIMIT - 1, long.len() - (LIMIT - 1)]),
    ] {
        let sender = Sender::new().await;
        let parts = parts(&sender, &question("c-1", text)).await;
        sender.finish().await;
        let texts = texts(&parts);
        assert_eq!(texts.concat(), text);
        assert_eq!(
            texts.iter().map(|part| part.len()).collect::<Vec<_>>(),
            sizes
        );
    }
}

#[tokio::test]
async fn attachments_make_room_for_a_long_text() {
    const EVENT: u64 = 120_000;
    let sender = Sender::new().await;
    let own = words(8_000);
    let (large, small) = (words(4_000), words(500));
    let ids = ["file-Aa11Bb22Cc33Dd440001", "file-Aa11Bb22Cc33Dd440002"];
    let mut talk = question("c-1", &own);
    talk["mapping"]["n-1"]["message"]["metadata"]["attachments"] = json!([
        {"id": ids[0], "name": "large.txt", "mime_type": "text/plain", "size": large.len()},
        {"id": ids[1], "name": "small.txt", "mime_type": "text/plain", "size": small.len()},
    ]);
    let names = ids.map(|id| format!("{id}-notes.txt"));
    sender
        .send(&archive_of(&[
            ("conversations.json", &bytes(&json!([talk]))),
            (&names[0], large.as_bytes()),
            (&names[1], small.as_bytes()),
        ]))
        .await;
    let worker = sender
        .fixture
        .importer(Some(USER))
        .with_max_event_bytes(EVENT);
    drain(&worker).await;
    let facts = facts(&sender, "conversation").await;
    sender.finish().await;

    assert_eq!(facts.len(), 1);
    assert!(facts[0].to_string().len() < 120_000);
    let parts = facts[0]["messages"][0]["parts"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let kinds: Vec<&str> = parts
        .iter()
        .filter_map(|part| part["part_kind"].as_str())
        .collect();
    assert_eq!(kinds, ["text", "text", "withheld_part", "text"]);
    let texts = texts(&parts);
    assert_eq!(texts[..2].concat(), own);
    assert!(texts[2].starts_with("Attachment: small.txt\n"));
}

#[tokio::test]
async fn a_project_keeps_the_description_and_the_instructions() {
    let sender = Sender::new().await;
    let instructions = words(9_000);
    let project = json!([{
        "id": "project-1",
        "title": "Garden",
        "description": "beds\u{1b} and\tpaths",
        "instructions": [{"id": "i-1", "kind": "instruction", "content": instructions}],
    }]);
    sender
        .import(&zip_of(&[
            ("conversations.json", b"[]"),
            ("projects.json", &bytes(&project)),
        ]))
        .await;
    let facts = facts(&sender, "project").await;
    let archived = sender
        .texts("SELECT instructions FROM chatgpt_archive.projects")
        .await;
    sender.finish().await;

    assert_eq!(facts.len(), 1);
    assert_eq!(facts[0]["description"], "beds  and\tpaths");
    let sent = facts[0]["instructions"].as_str().unwrap_or_default();
    assert!(instructions.starts_with(sent), "the start of the text");
    assert!(sent.ends_with([' ', '\n']), "no word is cut");
    assert!((LIMIT - 12..=LIMIT).contains(&sent.len()), "{}", sent.len());
    assert_eq!(archived, [instructions], "the archive keeps the text");
}
