//! The content that the provider changed last is the current one, whatever the order of the archives
//! (`docs/specs/import-state.md`).
#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "integration-test scaffolding: a failed setup step must fail the test loudly"
)]

mod chatgpt_export;
mod common;

use chatgpt_export::PHOTO;
use chatgpt_export::talks::{EARLY, LATE, delete, export, facts, messages, talk, titles};
use common::sending::Sender;
use serde_json::{Value, json};

#[tokio::test]
async fn an_older_archive_after_a_newer_one_changes_nothing_that_is_current() {
    let sender = Sender::new().await;
    let newer = export(&[talk("c-1", Some(LATE), "New", &[("m-1", "new")])]);
    let older = export(&[talk("c-1", Some(EARLY), "Old", &[("m-1", "old")])]);
    sender.import(&newer).await;
    let operation = sender.import(&older).await;

    assert_eq!(sender.reports(operation).await, ["succeeded"]);
    assert_eq!(titles(&sender).await, ["New"]);
    assert_eq!(messages(&sender).await, ["m-1|-|user|new"]);
    assert_eq!(facts(&sender).await, ["added:New:m-1"], "no second fact");
    assert_eq!(
        sender
            .count("SELECT count(*) FROM chatgpt_archive.entity_versions")
            .await,
        2,
        "the older version is kept as history"
    );
    sender.finish().await;
}

#[tokio::test]
async fn a_newer_archive_after_an_older_one_becomes_current() {
    let sender = Sender::new().await;
    sender
        .import(&export(&[talk(
            "c-1",
            Some(EARLY),
            "Old",
            &[("m-1", "old")],
        )]))
        .await;
    sender
        .import(&export(&[talk(
            "c-1",
            Some(LATE),
            "New",
            &[("m-1", "new")],
        )]))
        .await;

    assert_eq!(titles(&sender).await, ["New"]);
    assert_eq!(messages(&sender).await, ["m-1|-|user|new"]);
    assert_eq!(facts(&sender).await, ["added:Old:m-1", "updated:New:m-1"]);
    sender.finish().await;
}

#[tokio::test]
async fn what_only_the_older_archive_has_still_arrives() {
    let sender = Sender::new().await;
    sender
        .import(&export(&[talk(
            "c-1",
            Some(LATE),
            "New",
            &[("m-1", "new")],
        )]))
        .await;
    sender
        .import(&export(&[
            talk(
                "c-1",
                Some(EARLY),
                "Old",
                &[("m-1", "old"), ("m-2", "only here")],
            ),
            talk("c-2", Some(EARLY), "Second", &[("m-3", "hi")]),
        ]))
        .await;

    assert_eq!(titles(&sender).await, ["New", "Second"]);
    assert_eq!(
        messages(&sender).await,
        ["m-1|-|user|new", "m-2|m-1|user|only here", "m-3|-|user|hi"]
    );
    assert_eq!(
        facts(&sender).await,
        ["added:New:m-1", "updated:New:m-1,m-2", "added:Second:m-3"]
    );
    sender.finish().await;
}

#[tokio::test]
async fn without_two_different_clocks_the_last_import_wins() {
    for (first, second) in [
        (None, Some(EARLY)),
        (Some(LATE), None),
        (Some(LATE), Some(LATE)),
    ] {
        let sender = Sender::new().await;
        sender
            .import(&export(&[talk("c-1", first, "First", &[("m-1", "one")])]))
            .await;
        sender
            .import(&export(&[talk("c-1", second, "Second", &[("m-1", "two")])]))
            .await;
        assert_eq!(titles(&sender).await, ["Second"], "{first:?} {second:?}");
        assert_eq!(messages(&sender).await, ["m-1|-|user|two"]);
        sender.finish().await;
    }
}

#[tokio::test]
async fn an_older_record_later_in_one_archive_does_not_win() {
    let sender = Sender::new().await;
    sender
        .import(&export(&[
            talk("c-1", Some(LATE), "New", &[("m-1", "new")]),
            talk("c-1", Some(EARLY), "Old", &[("m-1", "old")]),
        ]))
        .await;
    assert_eq!(titles(&sender).await, ["New"]);
    assert_eq!(messages(&sender).await, ["m-1|-|user|new"]);
    assert_eq!(
        sender
            .count("SELECT count(*) FROM chatgpt_archive.entity_versions")
            .await,
        1,
        "an archive shows one version of a record"
    );
    sender.finish().await;
}

#[tokio::test]
async fn a_deletion_leaves_the_newest_retained_content_current() {
    let sender = Sender::new().await;
    let middle = export(&[talk(
        "c-1",
        Some(EARLY + 1.0),
        "Middle",
        &[("m-1", "middle")],
    )]);
    let older = export(&[talk(
        "c-1",
        Some(EARLY),
        "Old",
        &[("m-1", "old"), ("m-2", "only here")],
    )]);
    let newest = export(&[talk("c-1", Some(LATE), "New", &[("m-1", "new")])]);
    for archive in [&newest, &middle, &older] {
        sender.import(archive).await;
    }
    delete(&sender, &newest).await;

    assert_eq!(titles(&sender).await, ["Middle"], "not the last import");
    assert_eq!(
        messages(&sender).await,
        ["m-1|-|user|middle", "m-2|m-1|user|only here"]
    );
    assert_eq!(
        facts(&sender).await.last().map(String::as_str),
        Some("updated:Middle:m-1,m-2")
    );
    assert_eq!(
        sender
            .texts(
                "SELECT 'version ' || snapshot::text FROM chatgpt_archive.entity_versions
                 UNION ALL SELECT 'fact ' || payload::text FROM chatgpt_archive.outbox_events
                 UNION ALL SELECT 'part ' || payload::text FROM chatgpt_archive.content_parts",
            )
            .await
            .into_iter()
            .filter(|row| row.contains("New") || row.contains("\"new\""))
            .collect::<Vec<_>>(),
        Vec::<String>::new(),
        "text that only the deleted archive had is gone, also from a fact of a retained one"
    );
    sender.finish().await;
}

#[tokio::test]
async fn a_message_becomes_exactly_what_the_current_content_says() {
    let sender = Sender::new().await;
    let mut before = talk(
        "c-1",
        Some(EARLY),
        "Garden",
        &[("m-1", "one"), ("m-2", "two")],
    );
    before["mapping"]["m-2"]["message"]["content"]["parts"] = json!(["two", "three"]);
    let mut after = talk(
        "c-1",
        Some(LATE),
        "Garden",
        &[("m-1", "one"), ("m-2", "two")],
    );
    after["mapping"]["m-2"]["parent"] = Value::Null;
    after["mapping"]["m-2"]["message"]["author"]["role"] = json!("assistant");
    let mut empty = after.clone();
    empty["update_time"] = json!(LATE + 1.0);
    empty["mapping"]["m-2"]["message"]["content"]["parts"] = json!([]);
    sender.import(&export(&[before])).await;
    assert_eq!(
        messages(&sender).await,
        ["m-1|-|user|one", "m-2|m-1|user|two+three"]
    );
    sender.import(&export(&[after])).await;
    assert_eq!(
        messages(&sender).await,
        ["m-1|-|user|one", "m-2|-|assistant|two"],
        "a parent and a part that are gone are gone"
    );
    sender.import(&export(&[empty])).await;
    assert_eq!(
        messages(&sender).await,
        ["m-1|-|user|one", "m-2|-|assistant"],
        "a message can lose its last part"
    );
    sender.finish().await;
}

#[tokio::test]
async fn a_file_keeps_its_name_when_an_older_conversation_names_it_otherwise() {
    let sender = Sender::new().await;
    for (clock, name) in [(LATE, "rose.jpg"), (EARLY, "upload.jpg")] {
        let mut talk = talk("c-1", Some(clock), name, &[("m-1", "Which rose?")]);
        talk["mapping"]["m-1"]["message"]["metadata"]["attachments"] =
            json!([{"id": PHOTO, "name": name}]);
        sender.import(&export(&[talk])).await;
    }
    assert_eq!(
        sender
            .texts("SELECT provider_name FROM chatgpt_archive.assets")
            .await,
        ["rose.jpg"]
    );
    sender.finish().await;
}

#[tokio::test]
async fn each_change_of_the_current_content_is_announced() {
    let sender = Sender::new().await;
    let versions = [
        ("Garden", "one"),
        ("Roses", "one"),
        ("Garden", "one"),
        ("Roses", "one"),
        ("Roses", "two"),
    ];
    for (turn, (title, text)) in versions.into_iter().enumerate() {
        // Another conversation makes each archive different from the others.
        let pad = talk(&format!("pad-{turn}"), None, "Pad", &[]);
        sender
            .import(&export(&[talk("c-1", None, title, &[("m-1", text)]), pad]))
            .await;
    }
    let announced: Vec<String> = facts(&sender)
        .await
        .into_iter()
        .filter(|fact| fact.ends_with("m-1"))
        .collect();
    assert_eq!(
        announced,
        [
            "added:Garden:m-1",
            "updated:Roses:m-1",
            "updated:Garden:m-1",
            "updated:Roses:m-1",
            "updated:Roses:m-1"
        ],
        "a new name is a change, and so is an earlier content that comes back"
    );
    sender.finish().await;
}
