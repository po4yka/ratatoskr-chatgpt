//! An import, a reparse and a privacy deletion decide by one rule what a record shows
//! (`docs/specs/import-state.md`).
#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "integration-test scaffolding: a failed setup step must fail the test loudly"
)]

mod chatgpt_export;
mod common;

use chatgpt_export::PHOTO;
use chatgpt_export::releases::{import, reparse};
use chatgpt_export::talks::{EARLY, LATE, delete, export, facts, messages, talk, titles};
use common::sending::Sender;
use common::{archive_limits, zip_of};
use ratatoskr_chatgpt_archive::reparse::{ReparseChangeKind, ReparseReport};
use serde_json::{Value, json};

async fn run(sender: &Sender, statement: &'static str) {
    sqlx::query(statement)
        .execute(sender.pool())
        .await
        .expect("the rows change");
}

/// Rows of any table that hold `text`.
async fn holding(sender: &Sender, text: &str) -> Vec<String> {
    sender
        .texts(
            "SELECT 'version ' || snapshot::text FROM chatgpt_archive.entity_versions
             UNION ALL SELECT 'fact ' || payload::text FROM chatgpt_archive.outbox_events
             UNION ALL SELECT 'part ' || payload::text FROM chatgpt_archive.content_parts
             UNION ALL SELECT 'title ' || title FROM chatgpt_archive.conversations
             UNION ALL SELECT 'file ' || provider_name FROM chatgpt_archive.assets",
        )
        .await
        .into_iter()
        .filter(|row| row.contains(text))
        .collect()
}

fn only_unchanged(report: &ReparseReport) -> bool {
    report
        .changes
        .iter()
        .all(|change| change.kind == ReparseChangeKind::Unchanged)
}

#[tokio::test]
async fn a_reparse_of_an_older_archive_that_reads_the_same_changes_nothing() {
    for clock in [None, Some(LATE)] {
        let sender = Sender::new().await;
        let older = export(&[talk("c-1", clock, "Old", &[("m-1", "old")])]);
        let newer = export(&[talk("c-1", clock, "New", &[("m-1", "new")])]);
        import(&sender, &older, archive_limits()).await;
        import(&sender, &newer, archive_limits()).await;
        let announced = facts(&sender).await;
        let report = reparse(&sender, &older, archive_limits())
            .await
            .expect("the reparse applies");

        assert!(only_unchanged(&report), "{report:?}");
        assert_eq!(titles(&sender).await, ["New"]);
        assert_eq!(messages(&sender).await, ["m-1|-|user|new"]);
        assert_eq!(facts(&sender).await, announced);
        sender.finish().await;
    }
}

#[tokio::test]
async fn a_time_that_was_read_too_late_does_not_keep_an_older_archive_current() {
    let sender = Sender::new().await;
    let older = export(&[talk("c-1", Some(EARLY), "A", &[("m-1", "a"), ("m-2", "x")])]);
    let newer = export(&[talk("c-1", Some(LATE), "B", &[("m-1", "b")])]);
    import(&sender, &older, archive_limits()).await;
    for statement in [
        "UPDATE chatgpt_archive.conversations SET content_digest = 'old',
                provider_updated_at = provider_updated_at + interval '10 days'",
        "UPDATE chatgpt_archive.export_entity_observations SET content_digest = 'old'
         WHERE entity_kind = 'conversation'",
        "UPDATE chatgpt_archive.entity_versions SET content_digest = 'old',
                snapshot = jsonb_set(snapshot, '{conversation,updated_at_epoch_seconds}',
                                     '1794384000.0')",
    ] {
        run(&sender, statement).await;
    }
    import(&sender, &newer, archive_limits()).await;
    assert_eq!(titles(&sender).await, ["A"]);
    reparse(&sender, &older, archive_limits())
        .await
        .expect("the reparse applies");

    assert_eq!(titles(&sender).await, ["B"]);
    assert_eq!(
        messages(&sender).await,
        ["m-1|-|user|b", "m-2|m-1|user|x"],
        "as after an import of both archives"
    );
    assert_eq!(
        facts(&sender).await.last().map(String::as_str),
        Some("updated:B:m-1,m-2")
    );
    sender.finish().await;
}

#[tokio::test]
async fn an_archive_that_holds_a_record_twice_shows_the_later_one_with_all_messages() {
    let later = talk("c-1", Some(LATE), "Later", &[("m-1", "later")]);
    let earlier = talk(
        "c-1",
        Some(EARLY),
        "Earlier",
        &[("m-1", "earlier"), ("m-2", "only here")],
    );
    let expected = ["m-1|-|user|later", "m-2|m-1|user|only here"];
    for (records, twice_first) in [
        ([later.clone(), earlier.clone()], true),
        ([later.clone(), earlier.clone()], false),
        ([earlier.clone(), later.clone()], true),
        ([earlier, later], false),
    ] {
        let sender = Sender::new().await;
        let twice = export(&records);
        let newest = export(&[talk(
            "c-1",
            Some(LATE + 1.0),
            "Newest",
            &[("m-1", "newest")],
        )]);
        let order = if twice_first {
            [&twice, &newest]
        } else {
            [&newest, &twice]
        };
        for archive in order {
            sender.import(archive).await;
        }
        assert_eq!(sender.states(&twice).await, ["completed"]);
        assert_eq!(
            messages(&sender).await,
            ["m-1|-|user|newest", "m-2|m-1|user|only here"]
        );
        delete(&sender, &newest).await;
        assert_eq!(titles(&sender).await, ["Later"]);
        assert_eq!(messages(&sender).await, expected);
        assert_eq!(
            sender
                .count("SELECT count(*) FROM chatgpt_archive.entity_versions")
                .await,
            1,
            "an archive shows one version of a record"
        );
        sender.finish().await;
    }
}

#[tokio::test]
async fn a_message_that_the_newer_parser_does_not_read_outlives_a_deletion() {
    let sender = Sender::new().await;
    let whole = export(&[talk("c-1", Some(EARLY), "A", &[("m-1", "a"), ("m-2", "b")])]);
    let other = export(&[talk("c-1", Some(LATE), "D", &[("m-1", "d")])]);
    import(&sender, &whole, archive_limits()).await;
    // What the earlier release read, and this one does not: a third message.
    for statement in [
        "INSERT INTO chatgpt_archive.messages
           (id, conversation_id, external_id, role, source_ordinal, provider_metadata)
         SELECT gen_random_uuid(), id, 'm-3', 'user', 2, '{}' FROM chatgpt_archive.conversations",
        "INSERT INTO chatgpt_archive.content_parts (id, message_id, ordinal, part_kind, payload)
         SELECT gen_random_uuid(), id, 0, 'text', '\"c\"' FROM chatgpt_archive.messages
         WHERE external_id = 'm-3'",
        "INSERT INTO chatgpt_archive.export_entity_observations
           (export_id, entity_kind, entity_id)
         SELECT e.id, 'message', m.id FROM chatgpt_archive.exports e, chatgpt_archive.messages m
         WHERE m.external_id = 'm-3'",
        "UPDATE chatgpt_archive.entity_versions SET content_digest = 'old',
                snapshot = jsonb_set(snapshot, '{conversation,messages}',
                  (snapshot #> '{conversation,messages}') || jsonb_build_array(jsonb_set(jsonb_set(
                    snapshot #> '{conversation,messages,0}', '{external_id}', '\"m-3\"'),
                    '{parts,0,payload}', '\"c\"')))",
        "UPDATE chatgpt_archive.export_entity_observations SET content_digest = 'old'
         WHERE entity_kind = 'conversation'",
        "UPDATE chatgpt_archive.conversations SET content_digest = 'old'",
    ] {
        run(&sender, statement).await;
    }
    let report = reparse(&sender, &whole, archive_limits())
        .await
        .expect("the reparse applies");
    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.code == "coverage_omission"
                && warning.subject_id.as_deref() == Some("c-1")),
        "a message that is not read any more is a gap: {report:?}"
    );
    assert_eq!(report.completeness, "structurally_partial");
    let kept = ["m-1|-|user|a", "m-2|m-1|user|b", "m-3|-|user|c"];
    assert_eq!(messages(&sender).await, kept);
    sender.import(&other).await;
    delete(&sender, &other).await;
    assert_eq!(messages(&sender).await, kept);
    sender.finish().await;
}

#[tokio::test]
async fn an_earlier_fact_with_text_of_a_deleted_archive_goes_too() {
    let sender = Sender::new().await;
    let one_two = [("m-1", "one"), ("m-2", "two")];
    let deleted = export(&[talk("c-1", Some(LATE), "Secret", &[("m-1", "one")])]);
    let older = export(&[talk("c-1", Some(EARLY), "Old", &one_two)]);
    let newest = export(&[talk("c-1", Some(LATE + 1.0), "Final", &one_two)]);
    for archive in [&deleted, &older, &newest] {
        sender.import(archive).await;
    }
    assert_eq!(
        facts(&sender).await,
        [
            "added:Secret:m-1",
            "updated:Secret:m-1,m-2",
            "updated:Final:m-1,m-2"
        ]
    );
    delete(&sender, &deleted).await;
    assert_eq!(holding(&sender, "Secret").await, Vec::<String>::new());
    assert_eq!(facts(&sender).await, ["updated:Final:m-1,m-2"]);
    sender.finish().await;
}

#[tokio::test]
async fn an_earlier_copy_in_a_deleted_archive_leaves_no_history() {
    let sender = Sender::new().await;
    let new = talk("c-1", Some(LATE), "New", &[("m-1", "new")]);
    let draft = talk("c-1", Some(EARLY), "Draft", &[("m-1", "secret")]);
    let twice = export(&[draft, new.clone()]);
    sender.import(&twice).await;
    sender.import(&export(&[new])).await;
    delete(&sender, &twice).await;
    assert_eq!(titles(&sender).await, ["New"]);
    assert_eq!(holding(&sender, "secret").await, Vec::<String>::new());
    assert_eq!(messages(&sender).await, ["m-1|-|user|new"]);
    sender.finish().await;
}

#[tokio::test]
async fn the_name_of_a_file_from_a_deleted_archive_goes() {
    let named = |clock, name: Option<&str>| {
        let mut talk = talk("c-1", Some(clock), "Garden", &[("m-1", "Which rose?")]);
        talk["mapping"]["m-1"]["message"]["metadata"]["attachments"] =
            json!([{"id": PHOTO, "name": name, "mime_type": name.map(|_| "image/jpeg")}]);
        export(&[talk])
    };
    for kept in [Some("upload.jpg"), None] {
        let sender = Sender::new().await;
        let deleted = named(LATE, Some("secret.jpg"));
        sender.import(&named(EARLY, kept)).await;
        sender.import(&deleted).await;
        delete(&sender, &deleted).await;
        assert_eq!(
            sender
                .texts(
                    "SELECT concat_ws('|', external_id, provider_name, media_type)
                     FROM chatgpt_archive.assets",
                )
                .await,
            [kept.map_or_else(
                || PHOTO.to_owned(),
                |name| format!("{PHOTO}|{name}|image/jpeg")
            )]
        );
        sender.finish().await;
    }
}

/// An archive of the synthetic schema with one conversation in one project.
fn project(title: &str) -> Vec<u8> {
    let bytes = |value: &Value| value.to_string().into_bytes();
    zip_of(&[
        (
            "conversations.json",
            &bytes(&json!([{"id": "c-1", "title": "Garden", "mapping": {}}])),
        ),
        (
            "projects.json",
            &bytes(&json!([{"id": "p-1", "title": title, "instructions": [],
                            "conversation_ids": ["c-1"], "asset_ids": []}])),
        ),
    ])
}

async fn projects(sender: &Sender) -> Vec<String> {
    sender
        .texts(
            "SELECT concat_ws('|', p.title, c.external_id) FROM chatgpt_archive.projects p
             LEFT JOIN chatgpt_archive.conversations c ON c.project_id = p.id",
        )
        .await
}

#[tokio::test]
async fn a_reparse_keeps_the_project_of_a_later_archive() {
    let sender = Sender::new().await;
    let older = project("Old");
    sender.import(&older).await;
    sender.import(&project("New")).await;
    let report = chatgpt_export::releases::reparse_synthetic(&sender, &older).await;
    assert!(only_unchanged(&report), "{report:?}");
    assert_eq!(projects(&sender).await, ["New|c-1"]);
    sender.finish().await;
}

#[tokio::test]
async fn a_reparse_that_finds_a_project_puts_its_conversations_into_it() {
    let sender = Sender::new().await;
    let archive = project("Garden");
    sender.import(&archive).await;
    // What an earlier release left that did not read the list of projects.
    for statement in [
        "UPDATE chatgpt_archive.conversations SET project_id = NULL",
        "UPDATE chatgpt_archive.entity_versions
         SET snapshot = jsonb_set(snapshot, '{project_external_id}', 'null')
         WHERE entity_kind = 'conversation'",
        "DELETE FROM chatgpt_archive.export_entity_observations WHERE entity_kind = 'project'",
        "DELETE FROM chatgpt_archive.entity_versions WHERE entity_kind = 'project'",
        "DELETE FROM chatgpt_archive.projects",
    ] {
        run(&sender, statement).await;
    }
    let before = facts(&sender).await.len();
    let report = chatgpt_export::releases::reparse_synthetic(&sender, &archive).await;
    assert_eq!(report.event_subjects, ["conversation:c-1", "project:p-1"]);
    assert_eq!(projects(&sender).await, ["Garden|c-1"]);
    assert_eq!(
        sender
            .texts(
                "SELECT snapshot ->> 'project_external_id' FROM chatgpt_archive.entity_versions
                 WHERE entity_kind = 'conversation'"
            )
            .await,
        ["p-1"]
    );
    assert_eq!(facts(&sender).await.len(), before + 1);
    sender.finish().await;
}
