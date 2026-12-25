//! The tasks of the process under a broker that behaves badly: readiness goes away and comes back,
//! and the process goes on.

#![allow(
    clippy::expect_used,
    clippy::panic,
    reason = "test failures report through panics"
)]

#[path = "../../../crates/chatgpt-archive/tests/common/broker.rs"]
#[allow(
    dead_code,
    reason = "the shared private-broker helper offers more than this test uses"
)]
mod broker;
#[path = "common/database.rs"]
mod database;
#[path = "common/service.rs"]
#[allow(
    dead_code,
    reason = "the shared service helper offers more than this test uses"
)]
mod service;

use std::time::{Duration, Instant};

use async_nats::jetstream;
use broker::PrivateBroker;
use database::DisposableDatabase;
use serde_json::Value;
use service::ServiceProcess;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

const ACKS: &str = "ratatoskr_chatgpt_deletion_acks";
/// The readiness check and the durable of the consumer of the cancels.
const CANCELS: &str = "ratatoskr_chatgpt_operation_cancels";
/// A supervised task waits at most 30 seconds before it starts again.
const PATIENCE: Duration = Duration::from_secs(60);

fn check<'a>(body: &'a Value, name: &str) -> Option<&'a Value> {
    body["checks"]
        .as_array()?
        .iter()
        .find(|check| check["name"] == name)
}

struct Service {
    process: ServiceProcess,
    broker: PrivateBroker,
    database: DisposableDatabase,
    stream: jetstream::stream::Stream,
    commands: jetstream::stream::Stream,
    _storage: tempfile::TempDir,
}

impl Service {
    /// The service with the shipped broker permissions and every stream, without its durables.
    async fn start() -> Self {
        let broker = PrivateBroker::with_service_stanza();
        let administrator =
            async_nats::ConnectOptions::with_nkey(broker.administrator_seed().to_owned())
                .connect(broker.url())
                .await
                .expect("the provisioning identity connects");
        let context = jetstream::new(administrator);
        let stream = context
            .create_stream(jetstream::stream::Config {
                name: "ratatoskr_events".to_owned(),
                subjects: vec!["evt.>".to_owned()],
                ..jetstream::stream::Config::default()
            })
            .await
            .expect("the events stream exists");
        let commands = context
            .create_stream(jetstream::stream::Config {
                name: "ratatoskr_commands".to_owned(),
                // Not the erasure command: one test needs a command that no stream takes.
                subjects: vec!["cmd.platform.operation.>".to_owned()],
                ..jetstream::stream::Config::default()
            })
            .await
            .expect("the commands stream exists");
        let database = DisposableDatabase::create().await;
        let storage = tempfile::tempdir().expect("storage");
        let process = ServiceProcess::start(
            &storage.path().join("blobs"),
            &[
                ("RATATOSKR__STORAGE__DATABASE_URL", database.url.clone()),
                (
                    "RATATOSKR__STORAGE__RECEIPT_STAGING_ROOT",
                    storage.path().join("staging").display().to_string(),
                ),
                ("RATATOSKR__RECEIPT__EVENT_BUS_URL", broker.url()),
                (
                    "RATATOSKR__RECEIPT__EVENT_BUS_NKEY_SEED_PATH",
                    broker.service_seed_path().display().to_string(),
                ),
            ],
        )
        .expect("the service starts");
        Self {
            process,
            broker,
            database,
            stream,
            commands,
            _storage: storage,
        }
    }

    async fn provision(&self) {
        for (stream, durable, subject) in [
            (&self.stream, ACKS, "evt.knowledge.deletion.acknowledged.v1"),
            (
                &self.commands,
                CANCELS,
                "cmd.platform.operation.cancel_requested.v1",
            ),
        ] {
            stream
                .create_consumer(jetstream::consumer::pull::Config {
                    durable_name: Some(durable.to_owned()),
                    filter_subject: subject.to_owned(),
                    ack_policy: jetstream::consumer::AckPolicy::Explicit,
                    ack_wait: Duration::from_secs(30),
                    ..jetstream::consumer::pull::Config::default()
                })
                .await
                .expect("the durable is provisioned as Edge does");
        }
    }

    async fn get(&self, path: &str) -> Option<(u16, Value)> {
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", self.process.admin_port))
            .await
            .ok()?;
        let request =
            format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await.ok()?;
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.ok()?;
        let status = answer.split_whitespace().nth(1)?.parse().ok()?;
        let body = serde_json::from_str(answer.split_once("\r\n\r\n")?.1).ok()?;
        Some((status, body))
    }

    /// Waits until the check `name` fails for `reason`, or passes without one, and readiness as a
    /// whole answers accordingly.
    async fn wait_for(&self, name: &str, reason: Option<&str>) {
        let start = Instant::now();
        let mut last = None;
        while start.elapsed() < PATIENCE {
            last = self.get("/health/ready").await;
            if let Some((status, body)) = &last {
                let check = check(body, name);
                let state = if reason.is_some() { "fail" } else { "pass" };
                let wanted = if reason.is_some() { 503 } else { 200 };
                if *status == wanted
                    && check.is_some_and(|check| {
                        check["state"] == state && check["reason"].as_str() == reason
                    })
                {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("`{name}` never reported {reason:?}: {last:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_durable_withdraws_readiness_until_edge_provisions_it_again() {
    let mut service = Service::start().await;
    service.wait_for(ACKS, Some("restarting")).await;
    service.wait_for(CANCELS, Some("restarting")).await;
    service.provision().await;
    service.wait_for(ACKS, None).await;
    service.wait_for(CANCELS, None).await;

    service
        .stream
        .delete_consumer(ACKS)
        .await
        .expect("the durable is deleted");
    service.wait_for(ACKS, Some("restarting")).await;
    service.provision().await;
    service.wait_for(ACKS, None).await;

    assert_eq!(service.process.stop(), Some(0), "an orderly stop");
    service.database.remove().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_broker_withdraws_readiness_until_it_is_back() {
    let mut service = Service::start().await;
    service.provision().await;
    service.wait_for(ACKS, None).await;

    service.broker.stop();
    service.wait_for(ACKS, Some("restarting")).await;
    assert_eq!(
        service.get("/health/live").await.map(|(status, _)| status),
        Some(200)
    );
    service.broker.restart();
    service.wait_for(ACKS, None).await;

    assert_eq!(service.process.stop(), Some(0), "an orderly stop");
    service.database.remove().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_event_that_can_never_be_published_withdraws_readiness_and_ends_nothing() {
    let mut service = Service::start().await;
    service.provision().await;
    service.wait_for("outbox", None).await;
    let pool = sqlx::PgPool::connect(&service.database.url)
        .await
        .expect("the database of the service");

    let row: i64 = sqlx::query_scalar(
        "INSERT INTO chatgpt_archive.outbox_events (event_type, aggregate_id, payload)
         VALUES ('ai_archive.conversation.added.v1', gen_random_uuid(), '{}') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .expect("the broken event is inserted");
    service.wait_for("outbox", Some("restarting")).await;
    assert_eq!(
        service.get("/health/live").await.map(|(status, _)| status),
        Some(200)
    );
    sqlx::query("DELETE FROM chatgpt_archive.outbox_events WHERE id = $1")
        .bind(row)
        .execute(&pool)
        .await
        .expect("the broken event is removed");
    service.wait_for("outbox", None).await;

    assert_eq!(service.process.stop(), Some(0), "an orderly stop");
    pool.close().await;
    service.database.remove().await;
}

/// A valid erasure command as this service queues it.
fn erasure_command() -> Value {
    serde_json::json!({
        "command_id": "018f0000-0000-7000-8000-000000000701",
        "command_type": "platform.stream_erasure.requested.v1",
        "issued_at": "2026-10-12T10:00:00Z",
        "producer": "ratatoskr-chatgpt",
        "aggregate_id": "privacy_request:018f0000-0000-7000-8000-000000000702",
        "correlation_id": "operation:018f0000-0000-7000-8000-000000000701",
        "tenant_id": "user:018f0000-0000-7000-8000-000000000005",
        "schema_version": 1,
        "payload": {
            "request_ref": "privacy_request:018f0000-0000-7000-8000-000000000702",
            "owner": "user:018f0000-0000-7000-8000-000000000005",
            "stream_sequences": [1]
        }
    })
}

/// A refused publication keeps `outbox` down while the row waits for its next attempt. The passes in
/// between find nothing due, and that is no success.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_publication_keeps_readiness_withdrawn_between_its_attempts() {
    let mut service = Service::start().await;
    service.provision().await;
    service.wait_for("outbox", None).await;
    let pool = sqlx::PgPool::connect(&service.database.url)
        .await
        .expect("the database of the service");
    // No stream takes this command here, so the broker never acknowledges it.
    sqlx::query(
        "INSERT INTO chatgpt_archive.outbox_events
             (event_type, aggregate_id, payload)
         VALUES ('platform.stream_erasure.requested.v1', gen_random_uuid(), $1)",
    )
    .bind(erasure_command())
    .execute(&pool)
    .await
    .expect("the command is inserted");
    service.wait_for("outbox", Some("publish_failed")).await;

    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(12) {
        let (_, body) = service.get("/health/ready").await.expect("an answer");
        let outbox = check(&body, "outbox").expect("the check of the relay");
        assert_eq!(outbox["state"], "fail", "down until the row went out");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    assert_eq!(service.process.stop(), Some(0), "an orderly stop");
    pool.close().await;
    service.database.remove().await;
}
