//! A conversation fact carries the text of the attachments (`docs/specs/archive-fact-projection.md`).
#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration-test scaffolding: a failed setup step must fail the test loudly"
)]

mod chatgpt_export;
mod common;

use chatgpt_export::{PHOTO, bytes, conversation, message, question, text};
use common::sending::Sender;
use common::{archive_of, drain};
use ratatoskr_chatgpt_archive::privacy_deletion::PrivacyDeletionScope;
use serde_json::{Value, json};
use sha2::Digest as _;
use uuid::Uuid;

/// The smallest limit that the configuration accepts.
const LIMIT: u64 = 65_536;
/// The longest text that a part of a fact can hold.
const PART: usize = 65_536;
const TOO_LARGE: &str = "ai_archive.attachments.too_large";

/// `length` characters that no compression makes much smaller.
fn noise(seed: &str, length: usize) -> String {
    let mut text = String::new();
    let mut block = sha2::Sha256::digest(seed);
    while text.len() < length {
        text.push_str(&hex::encode(block));
        block = sha2::Sha256::digest(block);
    }
    text.truncate(length);
    text
}

/// The provider id of the file `number`.
fn id(number: usize) -> String {
    format!("file-Aa11Bb22Cc33Dd44{number:04}")
}

/// An attachment as a message names it.
fn named(number: usize, name: &str) -> Value {
    json!({"id": id(number), "name": name, "mime_type": "text/plain", "size": 7})
}

/// The conversation `external_id` with one question that has these attachments.
fn asked(external_id: &str, own: &str, attachments: &Value) -> Value {
    let mut ask = message(&format!("m-{external_id}"), "user", &text(own));
    ask["metadata"]["attachments"] = attachments.clone();
    conversation(external_id, &[("n-1", None, ask)])
}

/// An export with these conversations, and files as `(number, content)`.
fn export(talks: &[Value], files: &[(usize, &[u8])]) -> Vec<u8> {
    let talks = bytes(&json!(talks));
    let names: Vec<String> = files
        .iter()
        .map(|(number, _)| format!("{}-of the owner.txt", id(*number)))
        .collect();
    let mut entries: Vec<(&str, &[u8])> = vec![("conversations.json", &talks)];
    entries.extend(
        names
            .iter()
            .zip(files)
            .map(|(name, (_, content))| (name.as_str(), *content)),
    );
    archive_of(&entries)
}

/// Imports `archive` with this limit, and returns the status and the warnings of its operation.
async fn import_with(sender: &Sender, archive: &[u8], limit: u64) -> (String, Vec<String>) {
    let operation = sender.send(archive).await;
    let worker = sender
        .fixture
        .importer(Some(common::sending::USER))
        .with_max_event_bytes(limit);
    drain(&worker).await;
    let report: Value = sqlx::query_scalar(
        "SELECT payload -> 'payload' FROM chatgpt_archive.outbox_events
         WHERE event_type = 'platform.operation.reported.v1' AND aggregate_id = $1",
    )
    .bind(operation)
    .fetch_one(sender.pool())
    .await
    .expect("the operation has a result");
    let codes = report["warnings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|warning| warning["code"].as_str().map(str::to_owned))
        .collect();
    let status = report["status"].as_str().unwrap_or_default().to_owned();
    (status, codes)
}

async fn import(sender: &Sender, archive: &[u8]) -> (String, Vec<String>) {
    import_with(sender, archive, 8_000_000).await
}

/// The envelopes of the facts of one conversation, oldest first.
async fn facts(sender: &Sender, external_id: &str) -> Vec<Value> {
    sqlx::query_scalar(
        "SELECT payload FROM chatgpt_archive.outbox_events
         WHERE event_type LIKE 'ai_archive.conversation.%'
           AND payload #>> '{payload,conversation,external_conversation_id}' = $1 ORDER BY id",
    )
    .bind(external_id)
    .fetch_all(sender.pool())
    .await
    .expect("the facts are readable")
}

/// The one fact of a conversation.
async fn fact(sender: &Sender, external_id: &str) -> Value {
    let facts = facts(sender, external_id).await;
    let [fact] = facts.as_slice() else {
        panic!("one fact of {external_id}, not {}", facts.len());
    };
    fact.clone()
}

fn conversation_of(fact: &Value) -> &Value {
    &fact["payload"]["conversation"]
}

/// The parts of the first message of a fact.
fn parts(fact: &Value) -> Vec<Value> {
    conversation_of(fact)["messages"][0]["parts"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

/// Each part as its first line, or its kind and size.
fn outline(fact: &Value) -> Vec<String> {
    parts(fact)
        .iter()
        .map(|part| match part["text"].as_str() {
            Some(text) => text.lines().next().unwrap_or_default().to_owned(),
            None => format!("withheld {} {}", part["source_kind"], part["byte_size"]),
        })
        .collect()
}

async fn delete(sender: &Sender, archive: &[u8], limit: u64) {
    let (_, ai_archive_id, account) = sender.export_of(archive).await;
    let service = sender.fixture.service().with_max_event_bytes(limit);
    let request = Uuid::now_v7();
    service
        .plan(
            account,
            request,
            PrivacyDeletionScope::Archive { ai_archive_id },
        )
        .await
        .expect("planning succeeds")
        .expect("the owned scope plans");
    service.execute(request).await.expect("the deletion ends");
}

#[tokio::test]
async fn the_text_of_an_attachment_follows_the_text_of_its_message() {
    let sender = Sender::new().await;
    let talk = asked(
        "c-1",
        "What about this soil?",
        &json!([
            named(1, "soil\nreport.txt"),
            named(2, "photo.png"),
            named(3, "empty.txt"),
            {"id": id(4)},
            named(5, "absent.txt"),
            named(6, "print.pdf"),
        ]),
    );
    let archive = export(
        &[talk],
        &[
            (1, b"\xef\xbb\xbfClay\x0cSand\tdry\r\n"),
            (2, b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR"),
            (3, b""),
            (4, b"No name"),
            (6, b"%PDF-1.4 plain characters"),
        ],
    );
    let outcome = import(&sender, &archive).await;

    let fact = fact(&sender, "c-1").await;
    let parts = parts(&fact);
    let texts: Vec<Option<&str>> = parts.iter().map(|part| part["text"].as_str()).collect();
    assert_eq!(
        texts,
        [
            Some("What about this soil?"),
            Some("Attachment: soil report.txt\nClay Sand\tdry\r\n"),
            None,
            None,
            Some("Attachment without a name\nNo name"),
            None,
            None,
        ]
    );
    let outline = outline(&fact);
    assert_eq!(
        outline.get(2),
        Some(&"withheld \"attachment\" 16".to_owned())
    );
    assert_eq!(
        outline.get(3),
        Some(&"withheld \"attachment\" 0".to_owned())
    );
    assert_eq!(
        outline.get(5),
        Some(&"withheld \"attachment\" 7".to_owned()),
        "an absent file has the size that the message states"
    );
    assert!(!outcome.1.contains(&TOO_LARGE.to_owned()));
    sender.finish().await;
}

#[tokio::test]
async fn only_the_files_of_the_person_are_read() {
    let sender = Sender::new().await;
    let mut ask = message("m-1", "user", &text("Look."));
    // An image that is a part of the message is not named a second time.
    ask["content"] = json!({"content_type": "multimodal_text", "parts": [
        {"content_type": "image_asset_pointer", "asset_pointer": format!("file-service://{PHOTO}")},
        "Look."
    ]});
    ask["metadata"]["attachments"] = json!([{"id": PHOTO, "name": "rose.jpg"}]);
    let mut talk = conversation("c-1", &[("n-1", None, ask)]);
    for (number, role) in [(1, "assistant"), (2, "tool")] {
        let mut made = message(&format!("m-{role}"), role, &text("SECRET-OUTPUT"));
        if role == "assistant" {
            made["content"] = text("Here it is.");
        }
        made["metadata"]["attachments"] = json!([named(number, "made.txt")]);
        talk["mapping"][role] = json!({"id": role, "parent": "n-1", "message": made});
    }
    let archive = export(&[talk], &[(1, b"SECRET-MADE"), (2, b"SECRET-TOOL")]);
    import(&sender, &archive).await;

    let fact = fact(&sender, "c-1").await;
    assert_eq!(parts(&fact).len(), 2, "{fact}");
    assert!(!fact.to_string().contains("SECRET"), "{fact}");
    let withheld = fact.to_string().matches("\"attachment\"").count();
    assert_eq!(
        withheld, 2,
        "the files of the model and of a tool are named"
    );
    sender.finish().await;
}

#[tokio::test]
async fn a_long_attachment_is_cut_at_a_character_and_the_rest_is_named() {
    let sender = Sender::new().await;
    // Three bytes at a time, so the limit falls inside a character.
    let long: String = noise("long", 30_000)
        .chars()
        .flat_map(|character| [character, 'é'])
        .collect();
    let talk = asked("c-1", "Read it.", &json!([named(1, "long.txt")]));
    let outcome = import(&sender, &export(&[talk], &[(1, long.as_bytes())])).await;

    let parts = parts(&fact(&sender, "c-1").await);
    let header = "Attachment: long.txt\n";
    let carried = parts
        .get(1)
        .and_then(|part| part["text"].as_str())
        .and_then(|text| text.strip_prefix(header))
        .expect("the attachment has a part");
    assert!(long.starts_with(carried));
    assert!((PART - 2..=PART).contains(&(header.len() + carried.len())));
    assert_eq!(
        parts.get(2),
        Some(
            &json!({"part_kind": "withheld_part", "source_kind": "attachment",
                     "byte_size": long.len() - carried.len()})
        )
    );
    assert_eq!(parts.len(), 3);
    assert_eq!(
        outcome,
        ("succeeded".to_owned(), vec![TOO_LARGE.to_owned()])
    );
    sender.finish().await;
}

#[tokio::test]
async fn the_largest_attachments_leave_a_fact_that_is_too_large() {
    let sender = Sender::new().await;
    let sizes = [9_000, 40_000, 25_000, 25_000, 25_000];
    let contents: Vec<String> = (0..)
        .zip(sizes)
        .map(|(n, size)| noise(&format!("{n}"), size))
        .collect();
    let attachments: Vec<Value> = (0..sizes.len())
        .map(|n| named(n, &format!("{n}.txt")))
        .collect();
    let files: Vec<(usize, &[u8])> = contents.iter().map(String::as_bytes).enumerate().collect();
    let talk = asked("c-1", "Compare them.", &json!(attachments));
    let first = export(std::slice::from_ref(&talk), &files);
    let outcome = import_with(&sender, &first, LIMIT).await;
    // The same conversation in another archive says nothing new.
    let other = export(&[talk, question("c-2", "Another one.")], &files);
    import_with(&sender, &other, LIMIT).await;

    let fact = fact(&sender, "c-1").await;
    assert_eq!(
        outline(&fact),
        [
            "Compare them.",
            "Attachment: 0.txt",
            "withheld \"attachment\" 40000",
            "Attachment: 2.txt",
            "Attachment: 3.txt",
            "withheld \"attachment\" 25000",
        ]
    );
    assert!(fact.to_string().len() <= PART);
    assert_eq!(
        outcome,
        ("succeeded".to_owned(), vec![TOO_LARGE.to_owned()])
    );
    sender.finish().await;
}

#[tokio::test]
async fn a_conversation_whose_own_text_fits_is_never_lost_to_an_attachment() {
    let sender = Sender::new().await;
    // The own text leaves no room for an attachment, and quotes double in JSON.
    let own = noise("own", 60_000);
    let quotes: String = noise("quotes", 10_000)
        .chars()
        .flat_map(|character| [character, '"'])
        .collect();
    let talks = [
        asked("c-1", &own, &json!([named(1, "note.txt")])),
        asked(
            "c-2",
            "Quote it.",
            &json!([named(2, "a.txt"), named(3, "b.txt"), named(4, "c.txt")]),
        ),
    ];
    let quotes = quotes.as_bytes();
    let note = noise("note", 2_000);
    let files = [(1, note.as_bytes()), (2, quotes), (3, quotes), (4, quotes)];
    let outcome = import_with(&sender, &export(&talks, &files), LIMIT).await;

    // Two quoted texts take 60 000 bytes, so one of the three goes.
    for external_id in ["c-1", "c-2"] {
        let fact = fact(&sender, external_id).await;
        assert!(fact.to_string().len() <= PART);
        let withheld = outline(&fact)
            .iter()
            .filter(|part| part.starts_with("withheld"))
            .count();
        assert_eq!(withheld, 1, "{external_id}");
    }
    assert_eq!(
        outcome,
        ("succeeded".to_owned(), vec![TOO_LARGE.to_owned()])
    );
    sender.finish().await;
}

#[tokio::test]
async fn a_deletion_announces_a_survivor_with_the_same_text() {
    let sender = Sender::new().await;
    let contents = [noise("a", 9_000), noise("b", 30_000), noise("c", 70_000)];
    let attachments: Vec<Value> = (0..3).map(|n| named(n, &format!("{n}.txt"))).collect();
    let files: Vec<(usize, &[u8])> = contents.iter().map(String::as_bytes).enumerate().collect();
    let talk = asked("c-1", "Compare them.", &json!(attachments));
    let first = export(std::slice::from_ref(&talk), &files);
    import_with(&sender, &first, LIMIT).await;
    let announced = fact(&sender, "c-1").await;
    assert!(announced.to_string().contains("Attachment: 1.txt"));
    assert!(!announced.to_string().contains("Attachment: 2.txt"));
    let second = export(&[talk, question("c-2", "Another one.")], &files);
    import_with(&sender, &second, LIMIT).await;
    delete(&sender, &first, LIMIT).await;

    let left = fact(&sender, "c-1").await;
    assert_ne!(left["event_id"], announced["event_id"]);
    assert_eq!(conversation_of(&left), conversation_of(&announced));
    sender.finish().await;
}

#[tokio::test]
async fn files_that_come_in_a_later_archive_complete_the_conversation() {
    let sender = Sender::new().await;
    let talk = asked("c-1", "Read it.", &json!([named(1, "note.txt")]));
    let talks = export(&[talk, question("c-2", "Another one.")], &[]);
    import(&sender, &talks).await;
    let before = fact(&sender, "c-1").await;
    assert_eq!(outline(&before), ["Read it.", "withheld \"attachment\" 7"]);

    // An archive that holds the file and does not name the conversation.
    let name = format!("{}-note.txt", id(1));
    let files = archive_of(&[(&name, b"Clay")]);
    import(&sender, &files).await;
    let announced = facts(&sender, "c-1").await;
    let [_, completed] = announced.as_slice() else {
        panic!("a second fact, not {}", announced.len());
    };
    assert_eq!(outline(completed), ["Read it.", "Attachment: note.txt"]);
    let archive_of_fact =
        |fact: &Value| fact["payload"]["import_provenance"]["ai_archive_id"].clone();
    assert_eq!(
        archive_of_fact(completed),
        archive_of_fact(&before),
        "the archive with the conversation is still its evidence"
    );
    assert_eq!(facts(&sender, "c-2").await.len(), 1);

    // The file goes with the archive that held it, from the facts too.
    delete(&sender, &files, LIMIT).await;
    let left = fact(&sender, "c-1").await;
    assert_eq!(outline(&left), ["Read it.", "withheld \"attachment\" 7"]);
    sender.finish().await;
}
