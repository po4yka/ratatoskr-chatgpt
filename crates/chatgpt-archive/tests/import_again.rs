//! An archive that is sent again after an import without a result is imported again
//! (`docs/specs/import-state.md`).
#![allow(
    clippy::expect_used,
    reason = "integration-test scaffolding: a failed setup step must fail the test loudly"
)]

mod chatgpt_export;
mod common;

use std::sync::Arc;

use chatgpt_export::{bytes, question};
use common::sending::{Sender, USER};
use common::{archive_limits, archive_of, drain};
use ratatoskr_chatgpt_archive::operation_cancel::{self, CancelOutcome, CancelRequest};
use ratatoskr_chatgpt_archive::privacy_deletion::PrivacyDeletionScope;
use ratatoskr_chatgpt_archive::{InitialImportWorker, OwnerResolver, ParserRegistry};
use serde_json::Value;
use uuid::Uuid;

/// An export with one conversation for each id.
fn export(conversations: &[&str]) -> Vec<u8> {
    let talks = conversations.iter().map(|id| question(id, "hi")).collect();
    archive_of(&[("conversations.json", &bytes(&Value::Array(talks)))])
}

/// Sends `archive` and lets its import fail, because its bytes are lost.
async fn failed(sender: &Sender, archive: &[u8]) -> Uuid {
    let operation = sender.send(archive).await;
    sender.lose(archive).await;
    drain(&sender.worker).await;
    assert_eq!(sender.reports(operation).await, ["failed"]);
    operation
}

const CONVERSATIONS: &str =
    "SELECT external_id FROM chatgpt_archive.conversations ORDER BY external_id";
const LEFT: &str = "SELECT (SELECT count(*) FROM chatgpt_archive.exports)
                         + (SELECT count(*) FROM chatgpt_archive.import_runs WHERE export_id IS NOT NULL)
                         + (SELECT count(*) FROM chatgpt_archive.conversations)";

#[tokio::test]
async fn a_failed_archive_that_is_sent_again_is_imported() {
    let sender = Sender::new().await;
    let archive = export(&["c-1"]);
    let first = failed(&sender, &archive).await;
    let second = sender.import(&archive).await;
    // Platform delivers both operations once more.
    sender.deliver(&archive, second).await;
    sender.deliver(&archive, first).await;
    drain(&sender.worker).await;

    assert_eq!(sender.states(&archive).await, ["failed", "completed"]);
    assert_eq!(
        sender.reports(first).await,
        ["failed"],
        "the first result stands"
    );
    assert_eq!(sender.reports(second).await, ["succeeded"]);
    assert_eq!(sender.texts(CONVERSATIONS).await, ["c-1"]);
    sender.finish().await;
}

#[tokio::test]
async fn an_operation_that_comes_twice_before_the_import_gets_one_run() {
    let sender = Sender::new().await;
    let archive = export(&["c-1"]);
    failed(&sender, &archive).await;
    let second = sender.send(&archive).await;
    sender.deliver(&archive, second).await;
    drain(&sender.worker).await;

    assert_eq!(sender.states(&archive).await, ["failed", "completed"]);
    assert_eq!(sender.reports(second).await, ["succeeded"]);
    sender.finish().await;
}

#[tokio::test]
async fn a_quarantined_archive_that_is_sent_again_is_imported() {
    let sender = Sender::new().await;
    let archive = export(&["c-1"]);
    failed(&sender, &archive).await;
    // Nothing quarantines a whole archive yet, so the state is written here.
    sqlx::query("UPDATE chatgpt_archive.import_runs SET state = 'quarantined'")
        .execute(sender.pool())
        .await
        .expect("the state is written");
    let second = sender.import(&archive).await;

    assert_eq!(sender.states(&archive).await, ["quarantined", "completed"]);
    assert_eq!(sender.reports(second).await, ["succeeded"]);
    sender.finish().await;
}

#[tokio::test]
async fn the_new_import_uses_the_parsers_of_the_present_release() {
    let sender = Sender::new().await;
    let archive = export(&["c-1"]);
    let first = sender.send(&archive).await;
    // A release without a parser for this export.
    drain(&InitialImportWorker::new(
        sender.pool().clone(),
        sender.blobs().clone(),
        Arc::new(ParserRegistry::default()),
        archive_limits(),
    ))
    .await;
    let second = sender.import(&archive).await;

    assert_eq!(sender.states(&archive).await, ["failed", "completed"]);
    assert_eq!(sender.reports(first).await, ["failed"]);
    assert_eq!(sender.reports(second).await, ["succeeded"]);
    sender.finish().await;
}

#[tokio::test]
async fn two_operations_for_one_failed_archive_share_one_new_import() {
    let sender = Sender::new().await;
    let archive = export(&["c-1"]);
    failed(&sender, &archive).await;
    let (second, third) = tokio::join!(sender.send(&archive), sender.send(&archive));
    let (one, two) = (
        sender.fixture.importer(Some(USER)),
        sender.fixture.importer(Some(USER)),
    );
    let (left, right) = tokio::join!(one.process_pending_once(), two.process_pending_once());
    left.expect("the first worker runs");
    right.expect("the second worker runs");
    drain(&sender.worker).await;

    assert_eq!(sender.states(&archive).await, ["failed", "completed"]);
    assert_eq!(sender.reports(second).await, ["succeeded"]);
    assert_eq!(sender.reports(third).await, ["succeeded"]);
    sender.finish().await;
}

#[tokio::test]
async fn an_operation_that_was_bound_late_joins_the_new_import() {
    let sender = Sender::new().await;
    let archive = export(&["c-1"]);
    failed(&sender, &archive).await;
    sender.send(&archive).await;
    let late = sender.send(&archive).await;
    sender
        .worker
        .process_pending_once()
        .await
        .expect("the new run is made");
    // The receipt read the failed run just before the new one was made.
    sqlx::query(
        "UPDATE chatgpt_archive.platform_operation_imports SET import_run_id =
             (SELECT id FROM chatgpt_archive.import_runs WHERE state = 'failed')
         WHERE operation_id = $1",
    )
    .bind(late)
    .execute(sender.pool())
    .await
    .expect("the binding is moved");
    drain(&sender.worker).await;

    assert_eq!(sender.states(&archive).await, ["failed", "completed"]);
    assert_eq!(sender.reports(late).await, ["succeeded"]);
    sender.finish().await;
}

#[tokio::test]
async fn an_import_with_a_result_is_not_repeated() {
    let sender = Sender::new().await;
    let archive = export(&["c-1"]);
    failed(&sender, &archive).await;
    sender.import(&archive).await;
    let third = sender.import(&archive).await;

    assert_eq!(sender.states(&archive).await, ["failed", "completed"]);
    assert_eq!(sender.reports(third).await, ["succeeded"]);
    sender.finish().await;
}

#[tokio::test]
async fn what_another_archive_stored_stays() {
    let sender = Sender::new().await;
    let archive = export(&["c-1", "c-2"]);
    let other = export(&["c-2", "c-3"]);
    failed(&sender, &archive).await;
    sender.import(&other).await;
    sender.import(&archive).await;

    assert_eq!(sender.states(&other).await, ["completed"]);
    assert_eq!(sender.texts(CONVERSATIONS).await, ["c-1", "c-2", "c-3"]);
    sender.finish().await;
}

#[tokio::test]
async fn a_cancel_of_the_new_operation_is_obeyed_before_the_new_import_exists() {
    let sender = Sender::new().await;
    let archive = export(&["c-1"]);
    failed(&sender, &archive).await;
    let second = sender.send(&archive).await;
    let user = Uuid::parse_str(USER).expect("a literal UUID");
    let mut transaction = sender.pool().begin().await.expect("a transaction");
    let outcome = operation_cancel::record(
        &mut transaction,
        &OwnerResolver::new([(user, common::imports::ACCOUNT.to_owned())]),
        &CancelRequest {
            operation_id: second,
            tenant_ref: format!("user:{USER}"),
        },
    )
    .await
    .expect("the cancel is recorded");
    transaction.commit().await.expect("the cancel commits");
    drain(&sender.worker).await;

    assert_eq!(outcome, CancelOutcome::Cancelled);
    assert_eq!(sender.states(&archive).await, ["failed"]);
    assert_eq!(sender.reports(second).await, ["cancelled"]);
    sender.finish().await;
}

#[tokio::test]
async fn a_planned_deletion_of_the_archive_allows_no_new_import() {
    let sender = Sender::new().await;
    let archive = export(&["c-1"]);
    failed(&sender, &archive).await;
    let (_, ai_archive_id, account) = sender.export_of(&archive).await;
    let service = sender.fixture.service();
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
    let last = sender.import(&archive).await;

    assert_eq!(sender.states(&archive).await, ["failed"]);
    assert_eq!(
        sender.reports(last).await,
        ["failed"],
        "the operation still gets a result"
    );
    service
        .execute(request)
        .await
        .expect("the deletion completes");
    assert_eq!(sender.count(LEFT).await, 0);
    sender.finish().await;
}

#[tokio::test]
async fn a_deletion_removes_both_imports() {
    let sender = Sender::new().await;
    let archive = export(&["c-1"]);
    failed(&sender, &archive).await;
    sender.import(&archive).await;
    let (_, ai_archive_id, account) = sender.export_of(&archive).await;
    sender
        .fixture
        .delete(account, PrivacyDeletionScope::Archive { ai_archive_id })
        .await;

    assert_eq!(sender.count(LEFT).await, 0);
    sender.finish().await;
}
