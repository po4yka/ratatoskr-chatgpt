//! A reparse applies all that an import does (`docs/specs/archive-reparse.md`).
#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "integration-test scaffolding: a failed setup step must fail the test loudly"
)]

mod chatgpt_export;
mod common;

use std::collections::BTreeSet;
use std::sync::Arc;

use chatgpt_export::{PHOTO, bytes, conversation, message, text};
use common::sending::{Sender, USER};
use common::{archive_limits, archive_of};
use ratatoskr_chatgpt_archive::reparse::{
    ReparseChangeKind, ReparseEngine, ReparseError, ReparseReport,
};
use ratatoskr_chatgpt_archive::{
    AcquisitionMode, ArchiveLimits, InitialImportWorker, ParserId, ParserRegistration,
    ParserRegistry,
};
use serde_json::json;

const NAME: &str = "chatgpt-consumer-export";
/// The largest record that the earlier release accepts.
const SMALL: u64 = 2_000;

fn release(version: &str) -> ParserId {
    ParserId {
        name: NAME.to_owned(),
        version: version.to_owned(),
    }
}

fn registry(versions: &[&str]) -> Arc<ParserRegistry> {
    let mut registry = ParserRegistry::default();
    for version in versions {
        registry
            .register(ParserRegistration {
                id: release(version),
                modes: vec![AcquisitionMode::ConsumerExport],
                required_signals: BTreeSet::new(),
                refused_signals: BTreeSet::new(),
            })
            .expect("one release of each version");
    }
    Arc::new(registry)
}

fn small() -> ArchiveLimits {
    ArchiveLimits {
        max_record_bytes: SMALL,
        ..archive_limits()
    }
}

/// The importer with one release of the parser. A small record limit stands for an earlier release
/// that reads less.
fn importer(sender: &Sender, version: &str, limits: ArchiveLimits) -> InitialImportWorker {
    InitialImportWorker::new(
        sender.pool().clone(),
        sender.blobs().clone(),
        registry(&[version]),
        limits,
    )
    .with_platform_users(vec![(
        USER.parse().expect("a user id"),
        common::imports::ACCOUNT.to_owned(),
    )])
}

fn engine(sender: &Sender, limits: ArchiveLimits) -> ReparseEngine {
    ReparseEngine::new(
        sender.pool().clone(),
        sender.blobs().clone(),
        registry(&["9.0.0"]),
        limits,
    )
    .with_platform_users(vec![(
        USER.parse().expect("a user id"),
        common::imports::ACCOUNT.to_owned(),
    )])
}

async fn import(sender: &Sender, archive: &[u8], limits: ArchiveLimits) {
    sender.send(archive).await;
    common::drain(&importer(sender, "0.0.1", limits)).await;
}

async fn reparse(
    sender: &Sender,
    archive: &[u8],
    limits: ArchiveLimits,
) -> Result<ReparseReport, ReparseError> {
    let (_, archive_id, account) = sender.export_of(archive).await;
    let engine = engine(sender, limits);
    let plan = engine.plan(account, archive_id, release("9.0.0")).await?;
    let report = engine.apply(&plan).await?;
    assert_eq!(report, plan.report, "the plan says what the apply does");
    Ok(report)
}

/// Two conversations, of which the second one is longer than [`SMALL`] and names a file.
fn archive() -> Vec<u8> {
    let short = conversation(
        "c-1",
        &[("m-1", None, message("m-1", "user", &text("Hello")))],
    );
    let mut long = conversation(
        "c-2",
        &[(
            "m-2",
            None,
            message("m-2", "user", &text(&"Which rose? ".repeat(300))),
        )],
    );
    long["mapping"]["m-2"]["message"]["metadata"]["attachments"] =
        json!([{"id": PHOTO, "name": "rose.jpg"}]);
    archive_of(&[
        ("conversations.json", &bytes(&json!([short, long]))),
        (&format!("{PHOTO}-rose.jpg"), b"the picture"),
    ])
}

/// Everything that an import leaves, without ids that differ from one database to the next.
async fn state(sender: &Sender) -> Vec<String> {
    sender
        .texts(
            "SELECT concat_ws('|', 'conversation', external_id, title, provider_updated_at)
             FROM chatgpt_archive.conversations
             UNION ALL
             SELECT concat_ws('|', 'message', m.external_id, m.role,
                              (SELECT string_agg(md5(p.payload::text), ',' ORDER BY p.ordinal)
                               FROM chatgpt_archive.content_parts p
                               WHERE p.message_id = m.id AND p.revision = m.content_revision))
             FROM chatgpt_archive.messages m
             UNION ALL
             SELECT concat_ws('|', 'asset', external_id, provider_name, sha256_hex)
             FROM chatgpt_archive.assets
             UNION ALL
             SELECT concat_ws('|', 'observed', entity_kind, content_digest)
             FROM chatgpt_archive.export_entity_observations
             UNION ALL
             (SELECT concat_ws('|', 'run', r.state, r.parser_version, c.status, c.counts, c.gaps)
              FROM chatgpt_archive.import_runs r
              JOIN chatgpt_archive.completeness_reports c ON c.import_run_id = r.id
              ORDER BY r.started_at DESC LIMIT 1)
             ORDER BY 1",
        )
        .await
}

async fn facts(sender: &Sender) -> Vec<String> {
    sender
        .texts(
            "SELECT event_type FROM chatgpt_archive.outbox_events
             WHERE event_type LIKE 'ai_archive.%' ORDER BY id",
        )
        .await
}

fn files(sender: &Sender) -> usize {
    fn count(path: &std::path::Path) -> usize {
        std::fs::read_dir(path).map_or(0, |entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .map(|path| if path.is_dir() { count(&path) } else { 1 })
                .sum()
        })
    }
    count(sender.fixture.root.path())
}

fn change(report: &ReparseReport, kind: &str, id: &str) -> Option<ReparseChangeKind> {
    report
        .changes
        .iter()
        .find(|change| change.subject_kind == kind && change.subject_id == id)
        .map(|change| change.kind)
}

#[tokio::test]
async fn a_reparse_ends_like_a_new_import_with_the_newer_parser() {
    let (sender, fresh) = tokio::join!(Sender::new(), Sender::new());
    let archive = archive();
    import(&sender, &archive, small()).await;
    let report = reparse(&sender, &archive, archive_limits())
        .await
        .expect("the reparse applies");
    fresh.send(&archive).await;
    common::drain(&importer(&fresh, "9.0.0", archive_limits())).await;

    assert_eq!(state(&sender).await, state(&fresh).await);
    assert_eq!(
        change(&report, "conversation", "c-1"),
        Some(ReparseChangeKind::Unchanged)
    );
    assert_eq!(
        change(&report, "conversation", "c-2"),
        Some(ReparseChangeKind::Added)
    );
    assert_eq!(
        change(&report, "asset", PHOTO),
        Some(ReparseChangeKind::Changed),
        "the file was there, and now a message gives it a name"
    );
    assert_eq!(report.event_subjects, ["conversation:c-2"]);
    assert_eq!(report.completeness, "complete");
    assert_eq!(
        facts(&sender).await,
        [
            "ai_archive.archive.imported.v1",
            "ai_archive.conversation.added.v1",
            "ai_archive.archive.imported.v1",
            "ai_archive.conversation.added.v1"
        ],
        "the new completeness and the new conversation"
    );
    tokio::join!(sender.finish(), fresh.finish());
}

#[tokio::test]
async fn a_dry_run_changes_nothing_and_leaves_no_file() {
    let sender = Sender::new().await;
    let archive = archive();
    import(&sender, &archive, small()).await;
    let before = (state(&sender).await, facts(&sender).await, files(&sender));
    let (_, archive_id, account) = sender.export_of(&archive).await;
    let plan = engine(&sender, archive_limits())
        .plan(account, archive_id, release("9.0.0"))
        .await
        .expect("the reparse plans");
    assert_eq!(
        change(&plan.report, "conversation", "c-2"),
        Some(ReparseChangeKind::Added)
    );
    assert_eq!(
        (state(&sender).await, facts(&sender).await, files(&sender)),
        before
    );
    assert_eq!(
        sender
            .count("SELECT count(*) FROM chatgpt_archive.reparse_runs")
            .await,
        0
    );
    sender.finish().await;
}

#[tokio::test]
async fn a_reparse_that_reads_the_same_announces_nothing() {
    let sender = Sender::new().await;
    let archive = archive();
    import(&sender, &archive, archive_limits()).await;
    let rows = "SELECT concat_ws('|', id, content_digest, parser_version, updated_at)
                FROM chatgpt_archive.conversations ORDER BY external_id";
    let (before, announced) = (sender.texts(rows).await, facts(&sender).await);
    let report = reparse(&sender, &archive, archive_limits())
        .await
        .expect("the reparse applies");
    assert!(
        report
            .changes
            .iter()
            .all(|change| change.kind == ReparseChangeKind::Unchanged),
        "{report:?}"
    );
    assert_eq!(facts(&sender).await, announced);
    assert_eq!(sender.texts(rows).await.len(), before.len());
    assert_eq!(
        sender
            .texts("SELECT DISTINCT parser_version FROM chatgpt_archive.conversations")
            .await,
        ["0.0.1"],
        "the stamp names the parser that changed the content last"
    );
    assert_eq!(
        sender
            .texts("SELECT status || ':' || parser_version FROM chatgpt_archive.reparse_runs",)
            .await,
        ["unchanged:9.0.0"]
    );
    // The archive is now read with this parser: the same command returns the first report.
    let again = reparse(&sender, &archive, archive_limits())
        .await
        .expect("the first report is the answer");
    assert_eq!(again, report);
    assert_eq!(
        sender
            .count("SELECT count(*) FROM chatgpt_archive.reparse_runs")
            .await,
        1
    );
    sender.finish().await;
}

#[tokio::test]
async fn what_the_newer_parser_does_not_read_stays_and_is_named() {
    let sender = Sender::new().await;
    let archive = archive();
    import(&sender, &archive, archive_limits()).await;
    let report = reparse(&sender, &archive, small())
        .await
        .expect("the reparse applies");
    assert_eq!(
        change(&report, "conversation", "c-2"),
        Some(ReparseChangeKind::ProposedRemoval)
    );
    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.code == "coverage_omission"
                && warning.subject_id.as_deref() == Some("c-2"))
    );
    assert_eq!(report.completeness, "structurally_partial");
    assert_eq!(
        sender
            .texts("SELECT external_id FROM chatgpt_archive.conversations ORDER BY 1")
            .await,
        ["c-1", "c-2"]
    );
    assert_eq!(
        sender
            .texts(
                "SELECT content_digest FROM chatgpt_archive.export_entity_observations
                 WHERE entity_kind = 'asset' AND content_digest IS NOT NULL",
            )
            .await
            .len(),
        1,
        "the export is still evidence for the bytes of the file"
    );
    assert_eq!(
        facts(&sender).await.last().map(String::as_str),
        Some("ai_archive.archive.imported.v1"),
        "Knowledge hears that the archive has a gap now"
    );
    sender.finish().await;
}

#[tokio::test]
async fn what_an_earlier_release_read_wrong_is_corrected() {
    let sender = Sender::new().await;
    let archive = archive();
    import(&sender, &archive, archive_limits()).await;
    // What an earlier release could have read: another title, role and parent, and a lost part.
    for statement in [
        "UPDATE chatgpt_archive.conversations SET title = 'Wrong', content_digest = 'old',
                provider_updated_at = provider_updated_at + interval '1 day'
         WHERE external_id = 'c-1'",
        "UPDATE chatgpt_archive.export_entity_observations o SET content_digest = 'old'
         FROM chatgpt_archive.conversations c WHERE c.id = o.entity_id AND c.external_id = 'c-1'",
        "UPDATE chatgpt_archive.messages SET role = 'tool' WHERE external_id = 'm-1'",
        "DELETE FROM chatgpt_archive.content_parts p USING chatgpt_archive.messages m
         WHERE m.id = p.message_id AND m.external_id = 'm-1'",
    ] {
        sqlx::query(statement)
            .execute(sender.pool())
            .await
            .expect("the rows change");
    }
    let report = reparse(&sender, &archive, archive_limits())
        .await
        .expect("the reparse applies");
    assert_eq!(
        change(&report, "conversation", "c-1"),
        Some(ReparseChangeKind::Changed)
    );
    assert_eq!(
        sender
            .texts(
                "SELECT concat_ws('|', c.title, c.parser_version, m.role, p.payload #>> '{}')
                 FROM chatgpt_archive.conversations c
                 JOIN chatgpt_archive.messages m ON m.conversation_id = c.id
                 JOIN chatgpt_archive.content_parts p ON p.message_id = m.id
                  AND p.revision = m.content_revision
                 WHERE c.external_id = 'c-1'",
            )
            .await,
        ["Garden c-1|9.0.0|user|Hello"]
    );
    sender.finish().await;
}

#[tokio::test]
async fn a_plan_is_refused_when_the_archive_shows_something_else_now() {
    let sender = Sender::new().await;
    let archive = archive();
    import(&sender, &archive, small()).await;
    let (export, archive_id, account) = sender.export_of(&archive).await;
    let engine = engine(&sender, archive_limits());
    let plan = engine
        .plan(account, archive_id, release("9.0.0"))
        .await
        .expect("the reparse plans");
    sqlx::query(
        "UPDATE chatgpt_archive.export_entity_observations SET content_digest = 'other'
         WHERE export_id = $1 AND entity_kind = 'conversation'",
    )
    .bind(export)
    .execute(sender.pool())
    .await
    .expect("the observation changes");
    let files_before = files(&sender);
    assert!(matches!(
        engine.apply(&plan).await,
        Err(ReparseError::Conflict)
    ));
    assert_eq!(files(&sender), files_before, "no blob is left");
    assert!(
        matches!(
            engine.plan(account, archive_id, release("0.0.0")).await,
            Err(ReparseError::Conflict)
        ),
        "an older parser"
    );
    sender.finish().await;
}
