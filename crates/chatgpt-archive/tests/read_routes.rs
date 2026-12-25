//! The read routes below `/v1/chatgpt`: what they answer, page by page, and what they refuse.
#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    reason = "integration-test scaffolding: a failed setup step must fail the test loudly"
)]

mod chatgpt_export;
mod common;

use std::collections::{BTreeSet, HashMap};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use chatgpt_export::talks::{EARLY, LATE, export, talk};
use chatgpt_export::{PHOTO, conversation, message, text};
use common::imports::ACCOUNT;
use common::sending::{Sender, USER};
use common::{archive_of, insert_account, project_zip};
use ratatoskr_chatgpt_archive::library::MAX_ANSWER_BYTES;
use ratatoskr_chatgpt_archive::read_routes;
use serde_json::{Value, json};
use tower::ServiceExt as _;
use uuid::Uuid;

/// One owner with the real receipt, import and read routes, and a stranger with an own account.
struct Reader {
    sender: Sender,
    router: Router,
    owner: Uuid,
    stranger: Uuid,
}

impl Reader {
    async fn new() -> Self {
        let sender = Sender::new().await;
        let other = insert_account(&sender.fixture.database, "stranger").await;
        let other_ref: String =
            sqlx::query_scalar("SELECT external_ref FROM chatgpt_archive.accounts WHERE id = $1")
                .bind(other)
                .fetch_one(sender.pool())
                .await
                .expect("the account is readable");
        let owner = Uuid::parse_str(USER).expect("a literal UUID");
        let stranger = Uuid::now_v7();
        let router = read_routes::router(
            sender.pool().clone(),
            &[(owner, ACCOUNT.to_owned()), (stranger, other_ref)],
        );
        Self {
            sender,
            router,
            owner,
            stranger,
        }
    }

    async fn import(&self, talks: &[Value]) {
        self.sender.import(&export(talks)).await;
    }

    async fn send(&self, request: axum::http::request::Builder, path: &str) -> (StatusCode, Value) {
        let response = self
            .router
            .clone()
            .oneshot(
                request
                    .uri(format!("/v1/chatgpt{path}"))
                    .body(Body::empty())
                    .expect("the request builds"),
            )
            .await
            .expect("the router answers");
        let status = response.status();
        assert_eq!(
            response
                .headers()
                .get("cache-control")
                .map(axum::http::HeaderValue::as_bytes),
            Some(b"no-store".as_slice()),
            "{path}"
        );
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("the body reads");
        assert!(
            body.len() <= MAX_ANSWER_BYTES,
            "{path} has {} bytes",
            body.len()
        );
        let body = serde_json::from_slice(&body)
            .unwrap_or_else(|error| panic!("{path} is no JSON: {error}"));
        (status, body)
    }

    async fn ask(&self, user: Uuid, path: &str) -> (StatusCode, Value) {
        let request = Request::builder().header("x-ratatoskr-user-id", user.to_string());
        self.send(request, path).await
    }

    async fn get(&self, path: &str) -> Value {
        let (status, body) = self.ask(self.owner, path).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        body
    }

    /// Every item of a listing, read with pages of `limit`.
    async fn walk(&self, path: &str, limit: u8) -> Vec<Value> {
        let sign = if path.contains('?') { '&' } else { '?' };
        let mut items = Vec::new();
        let mut cursor = String::new();
        loop {
            let page = self
                .get(&format!("{path}{sign}limit={limit}{cursor}"))
                .await;
            items.extend(page["items"].as_array().expect("a listing").clone());
            match page["next_cursor"].as_str() {
                Some(next) => cursor = format!("&cursor={next}"),
                None => return items,
            }
        }
    }

    /// The whole text of a document that holds it in pages under `field`.
    async fn text(&self, path: &str, field: &str) -> (String, usize) {
        let (mut text, mut pages, mut cursor) = (String::new(), 0, String::new());
        loop {
            let page = self.get(&format!("{path}{cursor}")).await;
            text.push_str(page[field].as_str().expect("the document has a text"));
            pages += 1;
            match page["next_cursor"].as_str() {
                Some(next) => cursor = format!("?cursor={next}"),
                None => return (text, pages),
            }
        }
    }

    async fn finish(self) {
        self.sender.finish().await;
    }
}

/// The identity under `field` of the first item of a listing.
fn first(listing: &Value, field: &str) -> String {
    listing["items"][0][field]
        .as_str()
        .expect("the first item has an identity")
        .to_owned()
}

fn from_tool(id: &str, content: &Value) -> Value {
    let mut output = message(id, "tool", content);
    output["author"]["name"] = json!("python");
    output
}

/// A question with a file, reasoning, a tool and two answers of which the second one is shown.
fn soil() -> Value {
    let mut asked = message("m-1", "user", &text("Which soil suits <roses>?"));
    asked["metadata"]["attachments"] = json!([
        {"id": PHOTO, "name": "soil.txt", "size": 4, "mime_type": "text/plain"}
    ]);
    let mut call = message(
        "m-3",
        "assistant",
        &json!({"content_type": "code", "language": "unknown", "text": "ph(6.5)"}),
    );
    call["recipient"] = json!("python");
    let mut talk = conversation(
        "c-soil",
        &[
            ("root", None, Value::Null),
            ("m-1", Some("root"), asked),
            (
                "m-2",
                Some("m-1"),
                message(
                    "m-2",
                    "assistant",
                    &json!({"content_type": "thoughts", "thoughts": [
                        {"summary": "Soil", "content": "Roses like loam."}]}),
                ),
            ),
            ("m-3", Some("m-2"), call),
            (
                "m-4",
                Some("m-3"),
                from_tool(
                    "m-4",
                    &json!({"content_type": "execution_output", "text": "ok"}),
                ),
            ),
            (
                "m-5",
                Some("m-4"),
                message("m-5", "assistant", &text("Loam.")),
            ),
            (
                "m-6",
                Some("m-4"),
                message("m-6", "assistant", &text("Clay works too.")),
            ),
        ],
    );
    talk["title"] = json!("Soil");
    talk["create_time"] = json!(LATE);
    talk
}

/// Gives every identity and every time of the import the same spelling in each run.
struct Steady(HashMap<String, String>);

impl Steady {
    fn value(&mut self, value: &mut Value) {
        match value {
            Value::Array(items) => {
                for item in items {
                    self.value(item);
                }
            }
            Value::Object(fields) => {
                for (name, field) in fields {
                    match (name.as_str(), &field) {
                        ("first_seen_at" | "received_at" | "finished_at", Value::String(_)) => {
                            *field = json!("2026-12-24T12:00:00Z");
                        }
                        ("next_cursor", Value::String(_)) => *field = json!("opaque"),
                        _ => self.value(field),
                    }
                }
            }
            Value::String(text) if Uuid::try_parse(text).is_ok() => {
                let next = self.0.len() + 1;
                let steady = self
                    .0
                    .entry(text.clone())
                    .or_insert_with(|| format!("01991000-0000-7000-8000-{next:012}"));
                text.clone_from(steady);
            }
            _ => {}
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "a switch of this test is no configuration of the service"
)]
fn writes_examples() -> bool {
    std::env::var_os("UPDATE_EXAMPLES").is_some()
}

#[tokio::test]
async fn every_route_answers_as_its_example() {
    let reader = Reader::new().await;
    reader.sender.import(&project_zip()).await;
    let old = talk("c-old", Some(EARLY), "Hello", &[("m-0", "Hello")]);
    reader.import(&[old, soil()]).await;

    let imports = reader.get("/imports").await;
    let import = reader
        .get(&format!("/imports/{}", first(&imports, "import_id")))
        .await;
    let projects = reader.get("/projects").await;
    let project_id = first(&projects, "source_id");
    let project = reader.get(&format!("/projects/{project_id}")).await;
    let in_project = reader
        .get(&format!("/conversations?project_id={project_id}"))
        .await;
    // The conversation of the project has no time of its own, so the archive clock puts it first.
    let conversations = reader.get("/conversations").await;
    let soil = conversations["items"]
        .as_array()
        .expect("a listing")
        .iter()
        .find(|item| item["title"] == "Soil")
        .and_then(|item| item["source_id"].as_str())
        .expect("the conversation is listed");
    let path = format!("/conversations/{soil}");
    let conversation = reader.get(&path).await;
    let messages = reader.get(&format!("{path}/messages")).await;
    let part = reader
        .get(&format!(
            "{path}/messages/{}/parts/0",
            first(&messages, "message_id")
        ))
        .await;
    reader.finish().await;

    assert_eq!(in_project["items"].as_array().map(Vec::len), Some(1));
    assert_eq!(in_project["items"][0]["project_id"], project_id.as_str());
    assert_eq!(
        conversation["current_message_id"], messages["items"][5]["message_id"],
        "the shown branch ends with the second answer"
    );

    let folder =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/examples/read-routes");
    let mut steady = Steady(HashMap::new());
    let mut stale = Vec::new();
    for (name, mut answer) in [
        ("conversations", conversations),
        ("conversation", conversation),
        ("messages", messages),
        ("message-part", part),
        ("projects", projects),
        ("project", project),
        ("imports", imports),
        ("import", import),
    ] {
        steady.value(&mut answer);
        let written = format!(
            "{}\n",
            serde_json::to_string_pretty(&answer).expect("an answer serializes")
        );
        let file = folder.join(format!("{name}.json"));
        if writes_examples() {
            std::fs::write(&file, &written).expect("the example writes");
        } else if std::fs::read_to_string(&file).ok().as_deref() != Some(written.as_str()) {
            stale.push(name);
        }
    }
    assert!(stale.is_empty(), "these examples differ: {stale:?}");
}

#[tokio::test]
async fn a_walk_visits_each_row_once_while_an_import_writes() {
    let reader = Reader::new().await;
    // Two far times differ by one microsecond, two share an instant and one is missing.
    let times = [
        json!(LATE + 0.000_002),
        json!(LATE + 0.000_001),
        json!(EARLY),
        json!(EARLY),
        Value::Null,
        json!(0.0),
    ];
    let mut talks: Vec<Value> = times
        .into_iter()
        .enumerate()
        .map(|(index, time)| {
            let id = format!("c-{index}");
            let mut talk = talk(&id, Some(EARLY), &id, &[(&format!("m-{index}"), "Hello")]);
            talk["create_time"] = time;
            talk
        })
        .collect();
    reader.import(&talks).await;
    let all = reader.get("/conversations?limit=100").await;
    let mut seen: Vec<Value> = Vec::new();
    let mut cursor = String::new();
    loop {
        let page = reader.get(&format!("/conversations?limit=1{cursor}")).await;
        seen.extend(page["items"].as_array().expect("a listing").clone());
        if seen.len() == 2 {
            // A later export changes the title and the times of every conversation.
            for (day, talk) in (1..).zip(&mut talks) {
                talk["title"] = json!("Renamed");
                talk["create_time"] = json!(LATE + 86_400.0 * f64::from(day));
                talk["update_time"] = json!(LATE);
            }
            reader.import(&talks).await;
        }
        match page["next_cursor"].as_str() {
            Some(next) => cursor = format!("&cursor={next}"),
            None => break,
        }
    }
    let imports = reader.walk("/imports", 1).await;
    reader.finish().await;

    let ids = |items: &[Value]| -> Vec<Value> {
        items.iter().map(|item| item["source_id"].clone()).collect()
    };
    let all = all["items"].as_array().expect("a listing").clone();
    assert_eq!(ids(&seen), ids(&all), "each row once, in the same order");
    assert_eq!(seen.len(), 6);
    assert_eq!(
        seen[5]["title"], "Renamed",
        "the walk reads what is stored now"
    );
    assert_eq!(all[5]["created_at"], "1970-01-01T00:00:00Z");
    assert_eq!(imports.len(), 2);
}

/// A text that takes more than one page. Quotes and controls grow in JSON, and the other characters
/// take one to four bytes.
fn awkward() -> String {
    "\"ж\u{1}🗝\\ a".chars().cycle().take(120_000).collect()
}

#[tokio::test]
async fn long_messages_are_read_in_pages_and_nothing_is_lost() {
    let reader = Reader::new().await;
    let long = awkward();
    let many: Vec<String> = (0..300)
        .map(|index| format!("{index} {}", "x".repeat(900)))
        .collect();
    let mut nodes: Vec<(String, Value)> = (0..30)
        .map(|index| (format!("m-{index:02}"), text(&"y".repeat(9_000))))
        .collect();
    nodes.push(("m-30".to_owned(), text(&long)));
    nodes.push((
        "m-31".to_owned(),
        json!({"content_type": "text", "parts": many}),
    ));
    nodes.push(("m-32".to_owned(), text("end")));
    let nodes: Vec<_> = nodes
        .iter()
        .map(|(id, content)| (id.as_str(), None, message(id, "user", content)))
        .collect();
    reader.import(&[conversation("c", &nodes)]).await;
    let path = format!(
        "/conversations/{}/messages",
        first(&reader.get("/conversations").await, "source_id")
    );
    let messages = reader.walk(&path, 100).await;
    let identity = |message: &Value| message["message_id"].as_str().expect("an id").to_owned();
    let (large, crowded) = (&messages[30], &messages[31]);
    let (read, pages) = reader
        .text(&format!("{path}/{}/parts/0", identity(large)), "text")
        .await;
    let mut rest = Vec::new();
    for index in 0..300 {
        let part = format!("{path}/{}/parts/{index}", identity(crowded));
        rest.push(reader.text(&part, "text").await.0);
    }
    reader.finish().await;

    let distinct: BTreeSet<String> = messages.iter().map(identity).collect();
    assert_eq!((messages.len(), distinct.len()), (33, 33), "each once");
    assert!(large["parts"][0]["next_cursor"].is_string());
    // The provider writes no NUL, and every other character is kept.
    assert_eq!(read, long);
    assert!(pages > 1);
    let shown = crowded["parts"].as_array().expect("parts").len();
    assert!((1..300).contains(&shown), "{shown}");
    assert_eq!(crowded["part_count"], 300);
    assert_eq!(rest, many);
    assert_eq!(messages[32]["parts"][0]["text"], "end");
}

/// A regeneration comes before the messages that follow it, so an import can move them.
#[tokio::test]
async fn a_cursor_ends_when_its_message_or_its_text_changed() {
    let reader = Reader::new().await;
    let long = "x".repeat(300_000);
    let build = |clock: f64, nodes: &[(&str, Option<&str>, &str)]| {
        let nodes: Vec<_> = nodes
            .iter()
            .map(|(id, parent, line)| (*id, *parent, message(id, "user", &text(line))))
            .collect();
        let mut talk = conversation("c", &nodes);
        talk["update_time"] = json!(clock);
        talk
    };
    reader
        .import(&[build(
            EARLY,
            &[
                ("a", None, &long),
                ("c", Some("a"), "C"),
                ("d", Some("c"), "D"),
            ],
        )])
        .await;
    let path = format!(
        "/conversations/{}/messages",
        first(&reader.get("/conversations").await, "source_id")
    );
    let next = |page: &Value| {
        page["next_cursor"]
            .as_str()
            .expect("a next page")
            .to_owned()
    };
    let one = reader.get(&format!("{path}?limit=1")).await;
    let two = reader.get(&format!("{path}?limit=2")).await;
    let part = format!("{path}/{}/parts/0", first(&one, "message_id"));
    let text = reader.get(&part).await;
    reader
        .import(&[build(
            LATE,
            &[
                ("a", None, &format!("y{long}")),
                ("b", Some("a"), "B"),
                ("c", Some("a"), "C"),
                ("d", Some("c"), "D"),
            ],
        )])
        .await;
    let kept = reader.get(&format!("{path}?cursor={}", next(&one))).await;
    let moved = reader
        .ask(reader.owner, &format!("{path}?cursor={}", next(&two)))
        .await;
    let changed = reader
        .ask(reader.owner, &format!("{part}?cursor={}", next(&text)))
        .await;
    reader.finish().await;

    assert_eq!(
        kept["items"].as_array().map(Vec::len),
        Some(3),
        "the first message did not move"
    );
    for (status, body) in [moved, changed] {
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["code"], "chatgpt.request.invalid");
    }
}

#[tokio::test]
async fn long_instructions_are_read_in_pages() {
    let reader = Reader::new().await;
    let long = awkward();
    let projects = json!([{"id": "p", "title": "P",
        "instructions": [{"id": "i", "kind": "instruction", "content": long}]}]);
    reader
        .sender
        .import(&common::zip_of(&[
            ("conversations.json", b"[]"),
            ("projects.json", projects.to_string().as_bytes()),
        ]))
        .await;
    let project = first(&reader.get("/projects").await, "source_id");
    let (read, pages) = reader
        .text(&format!("/projects/{project}"), "instructions")
        .await;
    reader.finish().await;

    assert_eq!(read, long);
    assert!(pages > 1);
}

#[tokio::test]
async fn the_largest_titles_and_names_stay_inside_an_answer() {
    let reader = Reader::new().await;
    let title = "🗝\u{1}".repeat(400);
    let talks: Vec<Value> = (0..100)
        .map(|index| {
            let mut asked = message(&format!("m-{index}"), "user", &text("Hello"));
            asked["metadata"]["attachments"] = json!([{"id": PHOTO, "name": title}]);
            let mut talk = conversation(&format!("c-{index}"), &[("n", None, asked)]);
            talk["title"] = json!(title);
            talk
        })
        .collect();
    reader.import(&talks).await;
    let nodes: Vec<(String, Value)> = (0..100)
        .map(|index| {
            let id = format!("n-{index}");
            let mut asked = message(&id, "user", &text("Hello"));
            asked["metadata"]["attachments"] = json!([{"id": PHOTO, "name": title}]);
            (id, asked)
        })
        .collect();
    let nodes: Vec<_> = nodes
        .iter()
        .map(|(id, asked)| (id.as_str(), None, asked.clone()))
        .collect();
    let mut crowded = conversation("crowded", &nodes);
    crowded["create_time"] = json!(LATE);
    reader.import(&[crowded]).await;

    // `get` refuses an answer above the limit.
    let conversations = reader.walk("/conversations", 100).await;
    let path = format!(
        "/conversations/{}/messages",
        conversations[0]["source_id"].as_str().expect("an identity")
    );
    let messages = reader.walk(&path, 100).await;
    reader.finish().await;

    assert_eq!((conversations.len(), messages.len()), (101, 100));
    for shown in [&conversations[1]["title"], &messages[0]["parts"][1]["name"]] {
        let shown = shown.as_str().expect("a text");
        assert!(shown.ends_with('…') && title.starts_with(shown.trim_end_matches('…')));
    }
}

/// The parts of a message are those that it shows now, and not the earlier revisions.
#[tokio::test]
async fn a_changed_message_shows_its_new_text_only() {
    let reader = Reader::new().await;
    reader
        .import(&[talk("c", Some(EARLY), "Garden", &[("m", "Earlier")])])
        .await;
    reader
        .import(&[talk("c", Some(LATE), "Garden", &[("m", "Now")])])
        .await;
    let path = format!(
        "/conversations/{}/messages",
        first(&reader.get("/conversations").await, "source_id")
    );
    let messages = reader.get(&path).await;
    let part = reader
        .get(&format!(
            "{path}/{}/parts/0",
            first(&messages, "message_id")
        ))
        .await;
    reader.finish().await;

    assert_eq!(messages["items"][0]["part_count"], 1);
    assert_eq!(messages["items"][0]["parts"][0]["text"], "Now");
    assert_eq!(part["text"], "Now");
}

#[tokio::test]
async fn an_import_tells_how_far_it_came_and_what_is_missing() {
    let reader = Reader::new().await;
    let archive = archive_of(&[
        ("conversations.json", json!([soil()]).to_string().as_bytes()),
        ("surprise.bin", b"?"),
    ]);
    reader.sender.send(&archive).await;
    let waiting = reader.get("/imports").await["items"][0].clone();
    common::drain(&reader.sender.worker).await;
    let done = reader.get("/imports").await["items"][0].clone();
    reader.finish().await;

    assert_eq!(waiting["state"], "pending");
    assert_eq!(waiting["completeness"], Value::Null);
    assert_eq!(waiting["finished_at"], Value::Null);
    assert_eq!(done["state"], "partial");
    assert_eq!(done["completeness"]["counts"]["conversations"], 1);
    assert_eq!(
        done["completeness"]["warnings"],
        json!(["unrecognized_file", "missing_file"])
    );
}

#[tokio::test]
async fn another_user_and_a_missing_object_get_the_same_404() {
    let reader = Reader::new().await;
    reader.sender.import(&project_zip()).await;
    let conversation = first(&reader.get("/conversations").await, "source_id");
    let messages = format!("/conversations/{conversation}/messages");
    let message = first(&reader.get(&messages).await, "message_id");
    let project = first(&reader.get("/projects").await, "source_id");
    let import = first(&reader.get("/imports").await, "import_id");
    let none = Uuid::now_v7();
    let mut answers = Vec::new();
    for (own, missing) in [
        (
            format!("/conversations/{conversation}"),
            format!("/conversations/{none}"),
        ),
        (messages.clone(), format!("/conversations/{none}/messages")),
        (
            format!("{messages}/{message}/parts/0"),
            format!("{messages}/{message}/parts/99"),
        ),
        (
            format!("/conversations?project_id={project}"),
            format!("/conversations?project_id={none}"),
        ),
        (format!("/projects/{project}"), format!("/projects/{none}")),
        (format!("/imports/{import}"), format!("/imports/{none}")),
    ] {
        reader.get(&own).await;
        let foreign = reader.ask(reader.stranger, &own).await;
        let absent = reader.ask(reader.owner, &missing).await;
        answers.push((own, foreign, absent));
    }
    let mut listings = Vec::new();
    for user in [reader.stranger, Uuid::now_v7()] {
        for path in ["/conversations", "/projects", "/imports"] {
            listings.push(reader.ask(user, path).await);
        }
    }
    reader.finish().await;

    for (path, foreign, absent) in answers {
        assert_eq!(foreign.0, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(foreign, absent, "{path}");
    }
    for (status, body) in listings {
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({"items": [], "next_cursor": null}));
    }
}

#[tokio::test]
async fn parameters_outside_the_rules_are_refused() {
    let reader = Reader::new().await;
    reader.sender.import(&project_zip()).await;
    reader.import(&[soil()]).await;
    let page = reader.get("/conversations?limit=1").await;
    let cursor = page["next_cursor"].as_str().expect("a second page");
    let id = first(&page, "source_id");
    let project = first(&reader.get("/projects").await, "source_id");
    let nil = Uuid::nil().simple();
    let mut refused = Vec::new();
    for path in [
        "/conversations?limit=0".to_owned(),
        "/conversations?limit=101".to_owned(),
        "/conversations?limit=%2B5".to_owned(),
        "/conversations?limit=".to_owned(),
        "/conversations?limit=1&limit=1".to_owned(),
        "/conversations?order=title".to_owned(),
        "/conversations?project_id=garden".to_owned(),
        "/conversations?cursor=".to_owned(),
        "/conversations?cursor=nonsense".to_owned(),
        format!("/conversations?cursor={cursor}0"),
        format!("/conversations?cursor=1.999999999999999999.{nil}"),
        format!("/projects?cursor={cursor}"),
        format!("/projects?project_id={project}"),
        format!("/conversations/{id}?limit=1"),
        // No message has this place.
        format!("/conversations/{id}/messages?cursor=2.0.{nil}"),
        "/conversations/garden".to_owned(),
        format!("/projects/{project}?cursor=5.-1.{nil}"),
        // The instructions were read from another version of the project.
        format!("/projects/{project}?cursor=5.3.{nil}"),
    ] {
        let answer = reader.ask(reader.owner, &path).await;
        refused.push((path, answer));
    }
    reader.finish().await;

    for (path, (status, body)) in refused {
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {body}");
        assert_eq!(body["code"], "chatgpt.request.invalid", "{path}");
    }
}

#[tokio::test]
async fn a_request_without_one_user_or_a_known_route_is_refused() {
    let reader = Reader::new().await;
    let user = reader.owner.to_string();
    let named = |method: Method| {
        Request::builder()
            .method(method)
            .header("x-ratatoskr-user-id", &user)
    };
    let unauthenticated = (StatusCode::UNAUTHORIZED, "chatgpt.auth.unauthenticated");
    let no_route = (StatusCode::NOT_FOUND, "chatgpt.route.not_found");
    let mut answers = Vec::new();
    for (request, path, expected) in [
        (Request::builder(), "/conversations", unauthenticated),
        (
            Request::builder().header("x-ratatoskr-user-id", "garden"),
            "/conversations",
            unauthenticated,
        ),
        (
            named(Method::GET).header("x-ratatoskr-user-id", &user),
            "/conversations",
            unauthenticated,
        ),
        (
            named(Method::GET).header("authorization", "Bearer token"),
            "/conversations",
            unauthenticated,
        ),
        (named(Method::GET), "", no_route),
        (named(Method::GET), "/", no_route),
        (named(Method::GET), "/unknown", no_route),
        (
            named(Method::POST),
            "/conversations",
            (
                StatusCode::METHOD_NOT_ALLOWED,
                "chatgpt.request.method_not_allowed",
            ),
        ),
    ] {
        answers.push((path, reader.send(request, path).await, expected));
    }
    reader.sender.pool().close().await;
    answers.push((
        "without a database",
        reader.send(named(Method::GET), "/conversations").await,
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "chatgpt.archive.unavailable",
        ),
    ));

    for (path, (status, body), (expected, code)) in answers {
        assert_eq!(status, expected, "{path}: {body}");
        assert_eq!(body["code"], code, "{path}");
        assert_eq!(
            body["retryable"],
            expected == StatusCode::SERVICE_UNAVAILABLE,
            "{path}"
        );
    }
}
