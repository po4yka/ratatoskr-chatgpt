//! `POST /internal/library/restatements`: a source whose content did not change goes to Knowledge
//! again, and the rules that keep a source away from it still hold.
#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    reason = "integration-test scaffolding: a failed setup step must fail the test loudly"
)]

mod common;

use std::net::SocketAddr;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode};
use common::imports::{ACCOUNT, export};
use common::sending::{Sender, USER};
use common::{insert_account, project_zip};
use ratatoskr_ai_archive_contracts::{
    AiConversationAdded, AiConversationUpdated, AiProjectAdded, AiProjectUpdated,
};
use ratatoskr_chatgpt_archive::privacy_deletion::PrivacyDeletionScope;
use ratatoskr_chatgpt_archive::restatements;
use ratatoskr_event_envelope::EventEnvelope;
use serde_json::{Value, json};
use tower::ServiceExt as _;
use uuid::Uuid;

const ROUTE: &str = "/internal/library/restatements";
const LOOPBACK: &str = "127.0.0.1:40000";
const CONVERSATION: &str = "ai_archive_conversation";
const PROJECT: &str = "ai_archive_project";
const MAX_EVENT_BYTES: u64 = 4 * 1024 * 1024;

fn user() -> Uuid {
    Uuid::parse_str(USER).expect("a literal UUID")
}

fn route(sender: &Sender, accounts: &[(Uuid, String)], max_event_bytes: u64) -> Router {
    restatements::router(
        sender.pool().clone(),
        sender.blobs().clone(),
        accounts,
        max_event_bytes,
    )
}

fn owned(sender: &Sender) -> Router {
    route(sender, &[(user(), ACCOUNT.to_owned())], MAX_EVENT_BYTES)
}

async fn send(router: &Router, method: Method, peer: Option<&str>, body: String) -> (u16, String) {
    let mut request = Request::builder()
        .method(method)
        .uri(ROUTE)
        .header("content-type", "application/json")
        .body(Body::from(body))
        .expect("the request builds");
    if let Some(peer) = peer {
        let peer: SocketAddr = peer.parse().expect("a literal address");
        request.extensions_mut().insert(ConnectInfo(peer));
    }
    let response = router
        .clone()
        .oneshot(request)
        .await
        .expect("the router answers");
    let status = response.status().as_u16();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body reads");
    let body = String::from_utf8(body.to_vec()).expect("the body is text");
    (status, body)
}

fn body(owner: Uuid, family: &str, source_id: Uuid) -> String {
    json!({"owner": owner, "family": family, "source_id": source_id}).to_string()
}

async fn restate(router: &Router, owner: Uuid, family: &str, source_id: Uuid) -> (u16, Value) {
    let body = body(owner, family, source_id);
    let (status, body) = send(router, Method::POST, Some(LOOPBACK), body).await;
    (status, serde_json::from_str(&body).expect("a JSON body"))
}

fn state(name: &str) -> (u16, Value) {
    (200, json!({"state": name}))
}

fn assert_refused((status, body): &(u16, Value), expected: u16, code: &str) {
    assert_eq!(*status, expected, "{body}");
    assert_eq!(body["code"], code, "{body}");
}

/// Every queued envelope about `source_id`, oldest first.
async fn facts(sender: &Sender, source_id: Uuid) -> Vec<EventEnvelope> {
    let rows: Vec<Value> = sqlx::query_scalar(
        "SELECT payload FROM chatgpt_archive.outbox_events WHERE aggregate_id = $1 ORDER BY id",
    )
    .bind(source_id)
    .fetch_all(sender.pool())
    .await
    .expect("the outbox is readable");
    rows.into_iter()
        .map(|row| {
            let bytes = serde_json::to_vec(&row).expect("a row encodes");
            EventEnvelope::from_json(&bytes).expect("a valid envelope")
        })
        .collect()
}

async fn id_of(sender: &Sender, query: &'static str) -> Uuid {
    sqlx::query_scalar(query)
        .fetch_one(sender.pool())
        .await
        .expect("the source is stored")
}

/// An account with one conversation that was announced once.
async fn one_conversation() -> (Sender, Uuid) {
    let sender = Sender::new().await;
    sender
        .import(&export(&[("talk", "An invented line")]))
        .await;
    let source = sender.fixture.conversation("talk").await;
    (sender, source)
}

/// The rows that hold content, which a restatement leaves as they are.
async fn stored(sender: &Sender) -> Vec<String> {
    sender
        .texts(
            "SELECT to_jsonb(c)::text FROM chatgpt_archive.conversations c
             UNION ALL SELECT to_jsonb(p)::text FROM chatgpt_archive.projects p
             UNION ALL SELECT to_jsonb(r)::text FROM chatgpt_archive.revisions r
             UNION ALL SELECT to_jsonb(v)::text FROM chatgpt_archive.entity_versions v
             UNION ALL SELECT to_jsonb(s)::text FROM chatgpt_archive.announced_subjects s
             ORDER BY 1",
        )
        .await
}

fn assert_new_events(facts: &[EventEnvelope]) {
    for pair in facts.windows(2) {
        assert!(pair[0].event_id < pair[1].event_id, "each event id is new");
        assert!(pair[0].occurred_at < pair[1].occurred_at);
        assert_eq!(pair[0].aggregate_id, pair[1].aggregate_id);
        assert_eq!(pair[0].tenant_id, pair[1].tenant_id);
    }
}

#[tokio::test]
async fn an_unchanged_conversation_is_stated_again_each_time() {
    let sender = Sender::new().await;
    sender.import(&project_zip()).await;
    let source = id_of(&sender, "SELECT id FROM chatgpt_archive.conversations").await;
    let before = stored(&sender).await;
    let queued = "SELECT count(*) FROM chatgpt_archive.outbox_events";
    let rows = sender.count(queued).await;
    let router = owned(&sender);

    for _ in 0..2 {
        let answer = restate(&router, user(), CONVERSATION, source).await;
        assert_eq!(answer, state("stated"));
    }

    let facts = facts(&sender, source).await;
    assert_eq!(facts.len(), 3);
    assert_new_events(&facts);
    let ordinary: AiConversationAdded = facts[0].payload_as().expect("the ordinary fact");
    for fact in &facts[1..] {
        let again: AiConversationUpdated = fact.payload_as().expect("the restated fact");
        assert_eq!(again.conversation, ordinary.conversation);
        assert_eq!(again.import_provenance, ordinary.import_provenance);
    }
    // Neither the project of the conversation nor its archive goes out with it.
    assert_eq!(sender.count(queued).await, rows + 2);
    assert_eq!(stored(&sender).await, before);
    sender.finish().await;
}

#[tokio::test]
async fn an_unchanged_project_is_stated_again_each_time() {
    let sender = Sender::new().await;
    sender.import(&project_zip()).await;
    let source = id_of(&sender, "SELECT id FROM chatgpt_archive.projects").await;
    let before = stored(&sender).await;
    let queued = "SELECT count(*) FROM chatgpt_archive.outbox_events";
    let rows = sender.count(queued).await;
    let router = owned(&sender);

    for _ in 0..2 {
        let answer = restate(&router, user(), PROJECT, source).await;
        assert_eq!(answer, state("stated"));
    }

    let facts = facts(&sender, source).await;
    assert_eq!(facts.len(), 3);
    assert_new_events(&facts);
    let ordinary: AiProjectAdded = facts[0].payload_as().expect("the ordinary fact");
    for fact in &facts[1..] {
        let again: AiProjectUpdated = fact.payload_as().expect("the restated fact");
        assert_eq!(again.project, ordinary.project);
        assert_eq!(again.content_digest, ordinary.content_digest);
        assert_eq!(again.import_provenance, ordinary.import_provenance);
    }
    // The conversations of the project are sources of their own.
    assert_eq!(sender.count(queued).await, rows + 2);
    assert_eq!(stored(&sender).await, before);
    sender.finish().await;
}

#[tokio::test]
async fn the_present_content_is_stated_and_a_later_import_still_sees_what_is_news() {
    let (sender, source) = one_conversation().await;
    sender.import(&export(&[("talk", "A newer line")])).await;
    let router = owned(&sender);
    assert_eq!(
        restate(&router, user(), CONVERSATION, source).await,
        state("stated")
    );
    let stated = facts(&sender, source).await;
    assert_eq!(stated.len(), 3);
    let newer: AiConversationUpdated = stated[1].payload_as().expect("the ordinary fact");
    let again: AiConversationUpdated = stated[2].payload_as().expect("the restated fact");
    assert_eq!(again, newer);

    // The same content in another archive is no news, and other content is.
    sender
        .import(&export(&[("talk", "A newer line"), ("other", "Beside it")]))
        .await;
    assert_eq!(facts(&sender, source).await.len(), 3);
    sender.import(&export(&[("talk", "The newest line")])).await;
    assert_eq!(facts(&sender, source).await.len(), 4);
    sender.finish().await;
}

#[tokio::test]
async fn unknown_foreign_and_deleted_sources_look_the_same() {
    let (sender, source) = one_conversation().await;
    let other = insert_account(&sender.fixture.database, "stranger").await;
    let other_ref: String =
        sqlx::query_scalar("SELECT external_ref FROM chatgpt_archive.accounts WHERE id = $1")
            .bind(other)
            .fetch_one(sender.pool())
            .await
            .expect("the account is readable");
    let stranger = Uuid::now_v7();
    let accounts = [(user(), ACCOUNT.to_owned()), (stranger, other_ref)];
    let router = route(&sender, &accounts, MAX_EVENT_BYTES);

    let unknown = restate(&router, user(), CONVERSATION, Uuid::now_v7()).await;
    assert_refused(&unknown, 404, "chatgpt.library.source_not_found");
    // Of another user, of a user without a mapping, and of the other family.
    for (owner, family) in [
        (stranger, CONVERSATION),
        (Uuid::now_v7(), CONVERSATION),
        (user(), PROJECT),
    ] {
        assert_eq!(restate(&router, owner, family, source).await, unknown);
    }
    assert_eq!(facts(&sender, source).await.len(), 1);

    let account = id_of(&sender, "SELECT account_id FROM chatgpt_archive.exports").await;
    sender
        .fixture
        .delete(account, PrivacyDeletionScope::Tenant)
        .await;
    let deleted = restate(&router, user(), CONVERSATION, source).await;
    assert_eq!(deleted, unknown);
    let announced = facts(&sender, source).await;
    assert!(
        announced
            .iter()
            .all(|fact| fact.event_type.to_string() == "ai_archive.subject.tombstoned.v1"),
        "only the tombstone is left"
    );
    sender.finish().await;
}

#[tokio::test]
async fn a_source_that_was_not_announced_to_this_user_is_unavailable() {
    // The account had no mapping when the archive arrived, so nothing of it was announced.
    let sender = Sender::new().await;
    let archive = export(&[("talk", "An invented line")]);
    sender.send(&archive).await;
    common::drain(&sender.fixture.importer(None)).await;
    let source = sender.fixture.conversation("talk").await;
    let answer = restate(&owned(&sender), user(), CONVERSATION, source).await;
    assert_eq!(answer, state("unavailable"));
    assert_eq!(facts(&sender, source).await.len(), 0);
    sender.finish().await;

    // The mapping changed after the announcement: the facts belong to the earlier user.
    let (sender, source) = one_conversation().await;
    let successor = Uuid::now_v7();
    let router = route(&sender, &[(successor, ACCOUNT.to_owned())], MAX_EVENT_BYTES);
    let answer = restate(&router, successor, CONVERSATION, source).await;
    assert_eq!(answer, state("unavailable"));
    assert_eq!(facts(&sender, source).await.len(), 1);
    sender.finish().await;
}

#[tokio::test]
async fn a_fact_over_the_event_limit_is_unavailable() {
    let (sender, source) = one_conversation().await;
    let router = route(&sender, &[(user(), ACCOUNT.to_owned())], 64);
    let answer = restate(&router, user(), CONVERSATION, source).await;
    assert_eq!(answer, state("unavailable"));
    assert_eq!(facts(&sender, source).await.len(), 1);
    sender.finish().await;
}

#[tokio::test]
async fn a_restated_fact_goes_with_the_archive_that_it_names() {
    let (sender, source) = one_conversation().await;
    let answer = restate(&owned(&sender), user(), CONVERSATION, source).await;
    assert_eq!(answer, state("stated"));
    let account = id_of(&sender, "SELECT account_id FROM chatgpt_archive.exports").await;
    let ai_archive_id = id_of(&sender, "SELECT ai_archive_id FROM chatgpt_archive.exports").await;
    sender
        .fixture
        .delete(account, PrivacyDeletionScope::Archive { ai_archive_id })
        .await;
    let left = sender
        .count(
            "SELECT count(*) FROM chatgpt_archive.outbox_events
             WHERE payload::text LIKE '%An invented line%'",
        )
        .await;
    assert_eq!(left, 0);
    sender.finish().await;
}

#[tokio::test]
async fn a_source_whose_first_archive_was_deleted_names_the_one_that_still_has_it() {
    let (sender, source) = one_conversation().await;
    let account = id_of(&sender, "SELECT account_id FROM chatgpt_archive.exports").await;
    let first = id_of(&sender, "SELECT ai_archive_id FROM chatgpt_archive.exports").await;
    sender
        .import(&export(&[
            ("talk", "An invented line"),
            ("other", "Beside it"),
        ]))
        .await;
    let scope = PrivacyDeletionScope::Archive {
        ai_archive_id: first,
    };
    sender.fixture.delete(account, scope).await;
    let kept = id_of(&sender, "SELECT ai_archive_id FROM chatgpt_archive.exports").await;
    assert_ne!(kept, first);

    let answer = restate(&owned(&sender), user(), CONVERSATION, source).await;
    assert_eq!(answer, state("stated"));

    let stated = facts(&sender, source).await.pop().expect("a fact");
    let again: AiConversationUpdated = stated.payload_as().expect("the restated fact");
    assert_eq!(again.import_provenance.ai_archive_id.0, kept);
    let imported_at = sender
        .texts(
            "SELECT payload #>> '{payload,imported_at}' FROM chatgpt_archive.outbox_events
             WHERE payload ->> 'event_type' = 'ai_archive.archive.imported.v1'",
        )
        .await;
    let named = serde_json::to_value(again.import_provenance.imported_at).expect("an instant");
    assert_eq!(json!(imported_at), json!([named]));
    sender.finish().await;
}

#[tokio::test]
async fn a_wrong_body_is_refused_and_other_peers_see_no_route() {
    let (sender, source) = one_conversation().await;
    let router = owned(&sender);
    let good = body(user(), CONVERSATION, source);
    let mut extra: Value = serde_json::from_str(&good).expect("the body is JSON");
    extra["note"] = json!("x");
    for wrong in [
        String::new(),
        "{".to_owned(),
        json!({"owner": user(), "family": CONVERSATION}).to_string(),
        body(user(), "repository", source),
        json!({"owner": USER, "family": CONVERSATION, "source_id": "talk"}).to_string(),
        extra.to_string(),
    ] {
        let (status, answer) = send(&router, Method::POST, Some(LOOPBACK), wrong).await;
        let answer = (status, serde_json::from_str(&answer).expect("a JSON body"));
        assert_refused(&answer, 400, "chatgpt.library.invalid_request");
    }

    let nowhere = Request::builder()
        .uri("/internal/nothing")
        .body(Body::empty())
        .expect("the request builds");
    let unknown = router
        .clone()
        .oneshot(nowhere)
        .await
        .expect("the router answers");
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
    let unknown = to_bytes(unknown.into_body(), 1024).await.expect("a body");
    assert!(unknown.is_empty());
    for peer in [Some("192.0.2.7:40000"), Some("[2001:db8::7]:40000"), None] {
        for method in [Method::POST, Method::GET] {
            let answer = send(&router, method, peer, good.clone()).await;
            assert_eq!(answer, (404, String::new()));
        }
    }
    assert_eq!(facts(&sender, source).await.len(), 1);

    let mapped = send(&router, Method::POST, Some("[::ffff:127.0.0.1]:1"), good).await;
    assert_eq!(mapped.0, 200, "{}", mapped.1);
    sender.finish().await;
}

#[tokio::test]
async fn a_busy_or_failed_database_asks_for_another_try() {
    let (sender, source) = one_conversation().await;
    let router = owned(&sender);
    let account = id_of(&sender, "SELECT account_id FROM chatgpt_archive.exports").await;

    // An import or a deletion holds the lock of the account.
    let mut busy = sender.pool().begin().await.expect("a transaction");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::text, 0))")
        .bind(account)
        .execute(&mut *busy)
        .await
        .expect("the lock is free");
    let refused = restate(&router, user(), CONVERSATION, source).await;
    assert_refused(&refused, 503, "chatgpt.archive.unavailable");
    assert_eq!(refused.1["retryable"], true);
    busy.rollback().await.expect("the lock is given back");
    assert_eq!(facts(&sender, source).await.len(), 1);

    sender.pool().close().await;
    let refused = restate(&router, user(), CONVERSATION, source).await;
    assert_refused(&refused, 503, "chatgpt.archive.unavailable");
    sender.finish().await;
}
