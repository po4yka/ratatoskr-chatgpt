//! The import of the publicly described `ChatGPT` export, through the real receipt and worker.
#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "integration-test scaffolding: a failed setup step must fail the test loudly"
)]

mod chatgpt_export;
mod common;

use chatgpt_export::{DRAWING, PHOTO, bytes, conversation, message, question, text};
use common::imports::{ACCOUNT, Fixture};
use common::{Received, archive_of, drain, receive_export};
use serde_json::{Value, json};

const USER: &str = "018f3a5c-7e21-7abc-8def-0123456789ab";

async fn import(fixture: &Fixture, archive: Vec<u8>) -> Received {
    let received = receive_export(fixture.database.pool(), &fixture.blobs, ACCOUNT, archive).await;
    drain(&fixture.importer(Some(USER))).await;
    received
}

/// The state, the parser and the counts of the run of one export.
async fn outcome(fixture: &Fixture, received: &Received) -> (String, Option<String>, Value) {
    sqlx::query_as(
        "SELECT r.state, r.parser_name, coalesce(c.counts, '{}'::jsonb)
         FROM chatgpt_archive.import_runs r
         LEFT JOIN chatgpt_archive.completeness_reports c ON c.import_run_id = r.id
         WHERE r.export_id = $1",
    )
    .bind(received.export)
    .fetch_one(fixture.database.pool())
    .await
    .expect("the run is readable")
}

async fn texts(fixture: &Fixture, query: &'static str) -> Vec<String> {
    sqlx::query_scalar(query)
        .fetch_all(fixture.database.pool())
        .await
        .expect("the rows are readable")
}

fn count(counts: &Value, name: &str) -> u64 {
    counts.get(name).and_then(Value::as_u64).unwrap_or_default()
}

/// The conversation facts, in the order of the outbox.
async fn facts(fixture: &Fixture) -> Vec<Value> {
    sqlx::query_scalar(
        "SELECT payload -> 'payload' -> 'conversation' FROM chatgpt_archive.outbox_events
         WHERE event_type LIKE 'ai_archive.conversation.%' ORDER BY id",
    )
    .fetch_all(fixture.database.pool())
    .await
    .expect("the facts are readable")
}

const TREE: &str = "SELECT concat_ws(':', m.external_id, p.external_id, m.role, c.part_kind,
                                     c.payload #>> '{}')
     FROM chatgpt_archive.messages m
     LEFT JOIN chatgpt_archive.messages p ON p.id = m.parent_message_id
     LEFT JOIN chatgpt_archive.content_parts c ON c.message_id = m.id
     ORDER BY m.source_ordinal, c.ordinal";

#[tokio::test]
async fn numbered_files_are_imported_with_their_branches() {
    let fixture = Fixture::new().await;
    let talk = conversation(
        "c-1",
        &[
            ("root", None, Value::Null),
            (
                "n-1",
                Some("root"),
                message("m-1", "user", &text("Which rose?")),
            ),
            (
                "n-2",
                Some("n-1"),
                message("m-2", "assistant", &text("A climbing rose.")),
            ),
            // An empty node between two messages: the message below keeps its place in the tree.
            ("gap", Some("n-1"), Value::Null),
            (
                "n-3",
                Some("gap"),
                message("m-3", "assistant", &text("A bush rose.")),
            ),
        ],
    );
    let received = import(
        &fixture,
        archive_of(&[
            ("export/conversations-000.json", &bytes(&json!([talk]))),
            (
                "export/conversations-001.json",
                &bytes(&json!([question("c-2", "When?")])),
            ),
            ("export/chat.html", b"<html></html>"),
            ("export/user.json", b"{\"id\":\"u\"}"),
        ]),
    )
    .await;

    let (state, parser, counts) = outcome(&fixture, &received).await;
    assert_eq!(state, "completed", "{counts}");
    assert_eq!(parser.as_deref(), Some("chatgpt-consumer-export"));
    assert_eq!(
        (count(&counts, "conversations"), count(&counts, "messages")),
        (2, 4)
    );
    assert_eq!(
        texts(
            &fixture,
            "SELECT concat_ws(':', m.external_id, p.external_id, m.role, m.model_slug)
             FROM chatgpt_archive.messages m
             JOIN chatgpt_archive.conversations c ON c.id = m.conversation_id
             LEFT JOIN chatgpt_archive.messages p ON p.id = m.parent_message_id
             ORDER BY c.external_id, m.source_ordinal",
        )
        .await,
        [
            "m-1:user:gpt-5",
            "m-2:m-1:assistant:gpt-5",
            "m-3:m-1:assistant:gpt-5",
            "m-c-2:user:gpt-5"
        ]
    );
    assert_eq!(
        texts(
            &fixture,
            "SELECT concat_ws('|', title, provider_created_at AT TIME ZONE 'UTC',
                              provider_updated_at AT TIME ZONE 'UTC')
             FROM chatgpt_archive.conversations WHERE external_id = 'c-1'",
        )
        .await,
        ["Garden c-1|2026-11-01 08:00:00.25|2026-11-01 09:00:00"]
    );
    assert_eq!(facts(&fixture).await.len(), 2);
    fixture.database.discard().await;
}

#[tokio::test]
async fn the_older_single_file_goes_to_the_same_parser() {
    let fixture = Fixture::new().await;
    let received = import(
        &fixture,
        archive_of(&[(
            "conversations.json",
            &bytes(&json!([question("c-1", "Which rose?")])),
        )]),
    )
    .await;
    let (state, parser, counts) = outcome(&fixture, &received).await;
    assert_eq!(state, "completed", "{counts}");
    assert_eq!(parser.as_deref(), Some("chatgpt-consumer-export"));
    fixture.database.discard().await;
}

#[tokio::test]
async fn nested_archives_are_read_as_one_export() {
    let fixture = Fixture::new().await;
    let mut talk = question("c-1", "Which rose?");
    talk["mapping"]["n-1"]["message"]["content"] = json!({
        "content_type": "multimodal_text",
        "parts": [
            {"content_type": "image_asset_pointer", "size_bytes": 5,
             "asset_pointer": format!("file-service://{PHOTO}")},
            "Which rose is this?"
        ]
    });
    talk["mapping"]["n-1"]["message"]["metadata"]["attachments"] =
        json!([{"id": PHOTO, "name": "rose.jpg", "mime_type": "image/jpeg", "size": 5}]);
    let conversations = archive_of(&[("conversations-000.json", &bytes(&json!([talk])))]);
    let files = archive_of(&[(&format!("{PHOTO}.dat"), b"photo")]);
    let received = import(
        &fixture,
        archive_of(&[
            ("Conversations__1.zip", &conversations),
            ("Files__1.zip", &files),
        ]),
    )
    .await;

    let (state, _, counts) = outcome(&fixture, &received).await;
    assert_eq!(state, "completed", "{counts}");
    assert_eq!(count(&counts, "assets"), 1);
    assert_eq!(
        texts(
            &fixture,
            "SELECT concat_ws('|', external_id, asset_kind, provider_name, media_type,
                              byte_length, locally_backed_up, blob_ref ->> 'media_type')
             FROM chatgpt_archive.assets",
        )
        .await,
        [format!(
            "{PHOTO}|uploaded_file|rose.jpg|image/jpeg|5|t|application/octet-stream"
        )]
    );
    let stored: Value = sqlx::query_scalar("SELECT blob_ref FROM chatgpt_archive.assets")
        .fetch_one(fixture.database.pool())
        .await
        .expect("the reference is readable");
    let path = fixture
        .blobs
        .verify(&serde_json::from_value(stored).expect("a blob reference"))
        .await
        .expect("the bytes verify");
    assert_eq!(
        std::fs::read(path).expect("the bytes are readable"),
        b"photo"
    );
    fixture.database.discard().await;
}

#[tokio::test]
async fn a_file_without_bytes_or_with_two_versions_is_reported_and_not_guessed() {
    let fixture = Fixture::new().await;
    let mut talk = question("c-1", "");
    talk["mapping"]["n-1"]["message"]["content"] = json!({
        "content_type": "multimodal_text",
        "parts": [
            {"content_type": "image_asset_pointer",
             "asset_pointer": format!("file-service://{PHOTO}")},
            {"content_type": "real_time_user_audio_video_asset_pointer",
             "audio_asset_pointer": {"content_type": "audio_asset_pointer",
                                     "asset_pointer": format!("sediment://{DRAWING}")}}
        ]
    });
    let received = import(
        &fixture,
        archive_of(&[
            ("conversations.json", &bytes(&json!([talk]))),
            (&format!("a/{PHOTO}.dat"), b"one"),
            (&format!("b/{PHOTO}-rose.jpg"), b"two"),
        ]),
    )
    .await;
    let (state, _, counts) = outcome(&fixture, &received).await;
    assert_eq!(state, "partial");
    assert_eq!(count(&counts, "missing_files"), 1, "{counts}");
    assert_eq!(count(&counts, "ambiguous_files"), 1, "{counts}");
    assert_eq!(
        texts(
            &fixture,
            "SELECT concat_ws('|', external_id, locally_backed_up, blob_ref::text)
             FROM chatgpt_archive.assets ORDER BY external_id COLLATE \"C\"",
        )
        .await,
        [format!("{PHOTO}|f"), format!("{DRAWING}|f")]
    );
    // The files arrive in a later archive of the same account.
    import(
        &fixture,
        archive_of(&[(&format!("{DRAWING}.dat"), b"voice")]),
    )
    .await;
    assert_eq!(
        texts(
            &fixture,
            "SELECT external_id FROM chatgpt_archive.assets WHERE locally_backed_up",
        )
        .await,
        [DRAWING]
    );
    fixture.database.discard().await;
}

#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "one conversation with every kind of content"
)]
async fn reasoning_and_tool_output_stay_in_the_archive() {
    let fixture = Fixture::new().await;
    let mut call = message(
        "m-3",
        "assistant",
        &json!({"content_type": "code", "language": "python", "text": "secret_call()"}),
    );
    call["recipient"] = json!("python");
    let nodes = [
        (
            "n-0",
            None,
            message(
                "m-0",
                "user",
                &json!({
            "content_type": "user_editable_context",
            "user_profile": "secret profile", "user_instructions": "secret instructions"}),
            ),
        ),
        (
            "n-1",
            Some("n-0"),
            message("m-1", "user", &text("Which rose?")),
        ),
        (
            "n-2",
            Some("n-1"),
            message(
                "m-2",
                "assistant",
                &json!({
            "content_type": "thoughts",
            "thoughts": [{"summary": "secret", "content": "secret thought", "finished": true}]}),
            ),
        ),
        ("n-3", Some("n-2"), call),
        (
            "n-4",
            Some("n-3"),
            message(
                "m-4",
                "tool",
                &json!({
            "content_type": "execution_output", "text": "secret output"}),
            ),
        ),
        (
            "n-5",
            Some("n-4"),
            message(
                "m-5",
                "tool",
                &json!({
            "content_type": "tether_quote", "url": "https://example.test/", "text": "secret quote"}),
            ),
        ),
        (
            "n-6",
            Some("n-5"),
            message("m-6", "tool", &text("secret answer of a tool")),
        ),
        (
            "n-7",
            Some("n-6"),
            message(
                "m-7",
                "assistant",
                &json!({
            "content_type": "reasoning_recap", "content": "secret recap"}),
            ),
        ),
        (
            "n-8",
            Some("n-7"),
            message(
                "m-8",
                "assistant",
                &json!({
            "content_type": "code", "language": "rust", "text": "fn rose() {}"}),
            ),
        ),
        (
            "n-9",
            Some("n-8"),
            message("m-9", "assistant", &text("A climbing rose.")),
        ),
    ];
    let received = import(
        &fixture,
        archive_of(&[(
            "conversations.json",
            &bytes(&json!([conversation("c-1", &nodes)])),
        )]),
    )
    .await;
    let (state, _, counts) = outcome(&fixture, &received).await;
    assert_eq!(state, "completed", "{counts}");
    assert_eq!(
        texts(
            &fixture,
            "SELECT concat_ws(':', m.external_id, c.part_kind)
             FROM chatgpt_archive.messages m
             JOIN chatgpt_archive.content_parts c ON c.message_id = m.id
             ORDER BY m.source_ordinal",
        )
        .await,
        [
            "m-0:context",
            "m-1:text",
            "m-2:thinking",
            "m-3:tool_call",
            "m-4:tool_result",
            "m-5:tool_result",
            "m-6:tool_result",
            "m-7:thinking",
            "m-8:text",
            "m-9:text"
        ]
    );
    let archived = texts(&fixture, TREE).await.join("\n");
    assert!(
        archived.contains("secret thought"),
        "the archive keeps the content"
    );

    let facts = facts(&fixture).await;
    let fact = facts.first().expect("one fact");
    assert!(!fact.to_string().contains("secret"), "{fact}");
    assert_eq!(
        fact["messages"][1]["parts"],
        json!([{"part_kind": "text", "text": "Which rose?"}])
    );
    let withheld = &fact["messages"][2]["parts"][0];
    assert_eq!(withheld["part_kind"], "withheld_part");
    assert_eq!(withheld["source_kind"], "thinking");
    assert!(withheld["byte_size"].as_u64().is_some_and(|size| size > 0));
    fixture.database.discard().await;
}

#[tokio::test]
async fn what_the_parser_does_not_know_is_counted_and_does_not_end_the_import() {
    let fixture = Fixture::new().await;
    let mut talk = question("c-1", "Which rose?");
    talk["mapping"]["n-1"]["message"]["content"] =
        json!({"content_type": "hologram", "beam": "kept"});
    talk["a_new_field"] = json!("kept too");
    let mut document = b"[".to_vec();
    document.extend(bytes(&talk));
    document.extend(b",{\"id\":\"c-2\",\"mapping\":{\"broken\":nope}},");
    // Valid JSON that PostgreSQL could not store as it is.
    document.extend(
        bytes(&question("c-3", "NUL"))
            .strip_suffix(b"}")
            .expect("an object"),
    );
    document.extend(b",\"title\":\"a\\u0000b\"},");
    document.extend(bytes(&json!({"id": "c-4", "title": "No tree"})));
    document.extend(b",{\"title\":\"no id\"}]");
    let received = import(
        &fixture,
        archive_of(&[
            ("conversations-000.json", &document),
            (
                "export_manifest.json",
                &bytes(&json!({"logical_files": [
                {"name": "conversations.json"}, {"name": "conversations-007.json"}]})),
            ),
            ("a_new_file.json", b"{}"),
            ("notes.txt", b"x"),
            ("__MACOSX/._conversations-000.json", b"x"),
        ]),
    )
    .await;
    let (state, _, counts) = outcome(&fixture, &received).await;
    assert_eq!(state, "partial");
    for (name, expected) in [
        ("conversations", 3),
        ("unknown_records", 2),
        ("unreadable_records", 2),
        ("unknown_files", 2),
        ("missing_trees", 1),
        ("replaced_characters", 1),
        ("missing_parts", 1),
    ] {
        assert_eq!(count(&counts, name), expected, "{name}: {counts}");
    }
    assert_eq!(
        texts(
            &fixture,
            "SELECT external_id FROM chatgpt_archive.conversations ORDER BY 1"
        )
        .await,
        ["c-1", "c-3", "c-4"]
    );
    assert!(texts(&fixture, TREE).await.join("\n").contains("kept"));
    fixture.database.discard().await;
}

#[tokio::test]
async fn a_tree_with_a_lost_parent_or_a_cycle_keeps_every_message() {
    let fixture = Fixture::new().await;
    let nodes = [
        ("a", Some("b"), message("m-a", "user", &text("a"))),
        ("b", Some("a"), message("m-b", "assistant", &text("b"))),
        ("c", Some("gone"), message("m-c", "user", &text("c"))),
        (
            "d",
            Some("c"),
            message("m-c", "user", &text("the id of c again")),
        ),
    ];
    let received = import(
        &fixture,
        archive_of(&[(
            "conversations.json",
            &bytes(&json!([conversation("c-1", &nodes)])),
        )]),
    )
    .await;
    let (state, _, counts) = outcome(&fixture, &received).await;
    assert_eq!(state, "partial");
    assert_eq!(count(&counts, "unlinked_messages"), 2, "{counts}");
    assert_eq!(count(&counts, "unknown_records"), 1, "{counts}");
    assert_eq!(
        texts(&fixture, TREE).await,
        [
            "m-c:user:text:c",
            "m-a:user:text:a",
            "m-b:m-a:assistant:text:b"
        ]
    );
    fixture.database.discard().await;
}

#[tokio::test]
async fn an_archive_that_is_no_export_fails_and_blocks_no_other() {
    let fixture = Fixture::new().await;
    let wrong = receive_export(
        fixture.database.pool(),
        &fixture.blobs,
        ACCOUNT,
        archive_of(&[("holiday.txt", b"x")]),
    )
    .await;
    let right = import(
        &fixture,
        archive_of(&[("conversations.json", &bytes(&json!([question("c-1", "?")])))]),
    )
    .await;
    assert_eq!(outcome(&fixture, &wrong).await.0, "failed");
    assert_eq!(outcome(&fixture, &right).await.0, "completed");
    fixture.database.discard().await;
}

#[tokio::test]
async fn an_attempt_that_fails_for_another_reason_goes_behind_the_other_runs() {
    let fixture = Fixture::new().await;
    let blocked = receive_export(
        fixture.database.pool(),
        &fixture.blobs,
        ACCOUNT,
        archive_of(&[("conversations.json", &bytes(&json!([question("c-1", "?")])))]),
    )
    .await;
    let next = receive_export(
        fixture.database.pool(),
        &fixture.blobs,
        ACCOUNT,
        archive_of(&[("conversations.json", &bytes(&json!([question("c-2", "?")])))]),
    )
    .await;
    // A database fault that only the first conversation meets, of a class that is no property of
    // the record.
    sqlx::raw_sql(
        "CREATE FUNCTION chatgpt_archive.refuse() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN IF NEW.external_id = 'c-1' THEN RAISE EXCEPTION 'no' USING ERRCODE = '53100';
         END IF; RETURN NEW; END $$;
         CREATE TRIGGER refuse BEFORE INSERT ON chatgpt_archive.conversations
         FOR EACH ROW EXECUTE FUNCTION chatgpt_archive.refuse()",
    )
    .execute(fixture.database.pool())
    .await
    .expect("the fault is installed");
    let worker = fixture.importer(Some(USER));
    for _ in 0..3 {
        let _failed = worker.process_pending_once().await;
    }
    assert_eq!(outcome(&fixture, &next).await.0, "completed");
    assert_eq!(outcome(&fixture, &blocked).await.0, "stored");
    let (attempts, waits): (i32, bool) = sqlx::query_as(
        "SELECT attempt_count, next_attempt_at > now() FROM chatgpt_archive.import_runs
         WHERE export_id = $1",
    )
    .bind(blocked.export)
    .fetch_one(fixture.database.pool())
    .await
    .expect("the attempts are recorded");
    assert_eq!((attempts, waits), (2, true));
    fixture.database.discard().await;
}

#[tokio::test]
async fn a_nested_archive_shares_the_limits_of_the_whole() {
    let fixture = Fixture::new().await;
    // The test limits allow 32 entries: neither archive has them, both together do.
    let names: Vec<String> = (0..20).map(|index| format!("note-{index}.txt")).collect();
    let entries: Vec<(&str, &[u8])> = names
        .iter()
        .map(|name| (name.as_str(), &b"x"[..]))
        .collect();
    let inner = archive_of(&entries);
    let received = import(
        &fixture,
        archive_of(&[
            ("conversations.json", &bytes(&json!([question("c-1", "?")]))),
            ("Files__1.zip", &inner),
            ("Files__2.zip", &inner),
        ]),
    )
    .await;
    assert_eq!(outcome(&fixture, &received).await.0, "failed");
    // A nested archive that is only damaged takes nothing else with it.
    let received = import(
        &fixture,
        archive_of(&[
            ("conversations.json", &bytes(&json!([question("c-1", "?")]))),
            ("Files__1.zip", b"PK no archive"),
        ]),
    )
    .await;
    let (state, _, counts) = outcome(&fixture, &received).await;
    assert_eq!(state, "partial");
    assert_eq!(count(&counts, "unreadable_files"), 1, "{counts}");
    fixture.database.discard().await;
}

#[tokio::test]
async fn deleting_the_export_that_held_the_bytes_of_a_file_removes_them() {
    use ratatoskr_chatgpt_archive::privacy_deletion::PrivacyDeletionScope;

    let fixture = Fixture::new().await;
    let mut talk = question("c-1", "Which rose?");
    talk["mapping"]["n-1"]["message"]["metadata"]["attachments"] =
        json!([{"id": PHOTO, "name": "rose.jpg"}]);
    let talk = bytes(&json!([talk]));
    let whole = import(
        &fixture,
        archive_of(&[
            ("conversations.json", &talk),
            (&format!("{PHOTO}.dat"), b"photo"),
        ]),
    )
    .await;
    let blob: Value = sqlx::query_scalar("SELECT blob_ref FROM chatgpt_archive.assets")
        .fetch_one(fixture.database.pool())
        .await
        .expect("the bytes are stored");
    import(&fixture, archive_of(&[("conversations.json", &talk)])).await;
    fixture
        .delete(
            whole.account,
            PrivacyDeletionScope::Archive {
                ai_archive_id: whole.archive,
            },
        )
        .await;
    assert_eq!(
        texts(
            &fixture,
            "SELECT concat_ws('|', external_id, locally_backed_up, blob_ref::text, sha256_hex)
             FROM chatgpt_archive.assets",
        )
        .await,
        [format!("{PHOTO}|f")],
        "the later export only names the file"
    );
    let reference = serde_json::from_value(blob).expect("a blob reference");
    assert!(fixture.blobs.verify(&reference).await.is_err());
    fixture.database.discard().await;
}

#[tokio::test]
async fn a_raw_archive_that_is_also_a_file_of_another_export_survives_the_other_export() {
    use ratatoskr_chatgpt_archive::privacy_deletion::PrivacyDeletionScope;

    let fixture = Fixture::new().await;
    let first = archive_of(&[(
        "conversations.json",
        &bytes(&json!([question("c-1", "Which rose?")])),
    )]);
    let kept = import(&fixture, first.clone()).await;
    // The person gave the first export to a later conversation as a file.
    let second = import(
        &fixture,
        archive_of(&[
            (
                "conversations.json",
                &bytes(&json!([question("c-2", "What is in it?")])),
            ),
            (&format!("{PHOTO}-export.zip"), &first),
        ]),
    )
    .await;
    fixture
        .delete(
            second.account,
            PrivacyDeletionScope::Archive {
                ai_archive_id: second.archive,
            },
        )
        .await;
    let raw: Value =
        sqlx::query_scalar("SELECT blob_ref FROM chatgpt_archive.exports WHERE id = $1")
            .bind(kept.export)
            .fetch_one(fixture.database.pool())
            .await
            .expect("the first export stays");
    fixture
        .blobs
        .verify(&serde_json::from_value(raw).expect("a blob reference"))
        .await
        .expect("the raw archive of the first export stays");
    fixture.database.discard().await;
}
