//! The read routes below `/v1/chatgpt`, which Edge proxies unchanged.
//!
//! Edge authenticates the user and names them in `x-ratatoskr-user-id`. The listener is loopback
//! only, so the header is trusted. Every answer is `no-store`, and every refusal is a contract
//! error envelope, because Edge replaces any other error with its own.

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use axum::{Json, Router};
use ratatoskr_ai_archive_contracts::platform_receipt::HEADER_USER_ID;
use serde::Serialize;
use sqlx::PgPool;
use uuid::Uuid;

use crate::error::FailureKind;
use crate::fault;
use crate::library::{
    Conversation, ConversationDetail, Import, Key, Library, LibraryError, Message, Page, Part,
    Project, TextFormat, TextPage,
};

/// The prefix that Edge routes to this listener.
const PREFIX: &str = "/v1/chatgpt";
const DEFAULT_LIMIT: u8 = 25;
const MAX_LIMIT: u8 = 100;

type Shared = State<Arc<Archives>>;
type Parameters = Result<Query<Vec<(String, String)>>, QueryRejection>;
type Ids<T> = Result<Path<T>, PathRejection>;
type Answer<T> = Result<Json<T>, Refusal>;

/// What a cursor belongs to, so that one listing or text refuses the cursor of another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cursor {
    Conversations = 1,
    Messages,
    PartText,
    Projects,
    Instructions,
    Imports,
}

/// The archives that the routes read, and whose they are.
#[derive(Debug)]
struct Archives {
    pool: PgPool,
    /// The external reference of the account of each Platform user.
    accounts: HashMap<Uuid, String>,
}

impl Archives {
    /// The archive of the caller. A user without an account has an empty one.
    async fn of(&self, caller: Uuid) -> Result<Library<'_>, LibraryError> {
        match self.accounts.get(&caller) {
            Some(account) => Library::open(&self.pool, account).await,
            None => Ok(Library::empty(&self.pool)),
        }
    }
}

/// Builds the read routes for the mapping of Platform users to account references. They have their
/// own fallbacks, so nothing else answers below the prefix.
pub fn router(pool: PgPool, platform_accounts: &[(Uuid, String)]) -> Router {
    let archives = Archives {
        pool,
        accounts: platform_accounts.iter().cloned().collect(),
    };
    let routes = Router::new()
        .route("/conversations", get(conversations))
        .route("/conversations/{source_id}", get(conversation))
        .route("/conversations/{source_id}/messages", get(messages))
        .route(
            "/conversations/{source_id}/messages/{message_id}/parts/{index}",
            get(part),
        )
        .route("/projects", get(projects))
        .route("/projects/{source_id}", get(project))
        .route("/imports", get(imports))
        .route("/imports/{import_id}", get(import))
        .fallback(async || Refusal(FailureKind::RouteNotFound))
        .method_not_allowed_fallback(async || Refusal(FailureKind::MethodNotAllowed));
    // A nested router does not match its own prefix with a trailing slash.
    Router::new()
        .nest(PREFIX, routes)
        .route(
            &format!("{PREFIX}/"),
            any(async || Refusal(FailureKind::RouteNotFound)),
        )
        .with_state(Arc::new(archives))
        .layer(axum::middleware::map_response(no_store))
}

async fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[derive(Serialize)]
struct List<T> {
    items: Vec<T>,
    next_cursor: Option<String>,
}

fn list<T>(page: Page<T>, kind: Cursor) -> Json<List<T>> {
    Json(List {
        next_cursor: page.next.map(|key| encode(kind, key)),
        items: page.items,
    })
}

/// A document that holds a long text or a page of it.
#[derive(Serialize)]
struct WithText<T> {
    #[serde(flatten)]
    document: T,
    text: Option<String>,
    next_cursor: Option<String>,
}

fn with_text<T>(document: T, page: Option<TextPage>, kind: Cursor) -> WithText<T> {
    let (text, next) = page.map_or((None, None), |page| (Some(page.text), page.next));
    WithText {
        document,
        text,
        next_cursor: next.map(|key| encode(kind, key)),
    }
}

#[derive(Serialize)]
struct PartHead {
    index: i32,
    kind: String,
    name: Option<String>,
    format: TextFormat,
}

#[derive(Serialize)]
struct MessageBody {
    #[serde(flatten)]
    message: Message,
    parts: Vec<WithText<PartHead>>,
}

#[derive(Serialize)]
struct ProjectBody {
    #[serde(flatten)]
    project: Project,
    conversation_count: i64,
    instructions: Option<String>,
    next_cursor: Option<String>,
}

fn part_body(part: Part) -> WithText<PartHead> {
    let head = PartHead {
        index: part.index,
        kind: part.kind,
        name: part.name,
        format: part.format,
    };
    with_text(head, Some(part.content), Cursor::PartText)
}

async fn conversations(
    State(state): Shared,
    headers: HeaderMap,
    parameters: Parameters,
) -> Answer<List<Conversation>> {
    let caller = caller(&headers)?;
    let request = page_request(parameters, Cursor::Conversations, Some("project_id"))?;
    let library = state.of(caller).await?;
    if let Some(project) = request.filter
        && library.project(project, None).await?.is_none()
    {
        return Err(Refusal(FailureKind::ProjectNotFound));
    }
    let page = library
        .conversations(request.filter, request.after, request.limit)
        .await?;
    Ok(list(page, Cursor::Conversations))
}

async fn conversation(
    State(state): Shared,
    headers: HeaderMap,
    id: Ids<Uuid>,
    parameters: Parameters,
) -> Answer<ConversationDetail> {
    let caller = caller(&headers)?;
    let source_id = path(id)?;
    no_parameters(parameters)?;
    let found = state.of(caller).await?.conversation(source_id).await?;
    found
        .map(Json)
        .ok_or(Refusal(FailureKind::ConversationNotFound))
}

async fn messages(
    State(state): Shared,
    headers: HeaderMap,
    id: Ids<Uuid>,
    parameters: Parameters,
) -> Answer<List<MessageBody>> {
    let caller = caller(&headers)?;
    let source_id = path(id)?;
    let request = page_request(parameters, Cursor::Messages, None)?;
    let page = state
        .of(caller)
        .await?
        .messages(source_id, request.after, request.limit)
        .await?
        .ok_or(Refusal(FailureKind::ConversationNotFound))?;
    let items = page
        .items
        .into_iter()
        .map(|mut message| MessageBody {
            parts: std::mem::take(&mut message.parts)
                .into_iter()
                .map(part_body)
                .collect(),
            message,
        })
        .collect();
    let page = Page {
        items,
        next: page.next,
    };
    Ok(list(page, Cursor::Messages))
}

async fn part(
    State(state): Shared,
    headers: HeaderMap,
    ids: Ids<(Uuid, Uuid, i32)>,
    parameters: Parameters,
) -> Answer<WithText<PartHead>> {
    let caller = caller(&headers)?;
    let (source_id, message_id, index) = path(ids)?;
    let after = text_request(parameters, Cursor::PartText)?;
    let found = state
        .of(caller)
        .await?
        .part(source_id, message_id, index, after)
        .await?;
    found
        .map(part_body)
        .map(Json)
        .ok_or(Refusal(FailureKind::MessagePartNotFound))
}

async fn projects(
    State(state): Shared,
    headers: HeaderMap,
    parameters: Parameters,
) -> Answer<List<Project>> {
    let caller = caller(&headers)?;
    let request = page_request(parameters, Cursor::Projects, None)?;
    let page = state
        .of(caller)
        .await?
        .projects(request.after, request.limit)
        .await?;
    Ok(list(page, Cursor::Projects))
}

async fn project(
    State(state): Shared,
    headers: HeaderMap,
    id: Ids<Uuid>,
    parameters: Parameters,
) -> Answer<ProjectBody> {
    let caller = caller(&headers)?;
    let source_id = path(id)?;
    let after = text_request(parameters, Cursor::Instructions)?;
    let found = state
        .of(caller)
        .await?
        .project(source_id, after)
        .await?
        .ok_or(Refusal(FailureKind::ProjectNotFound))?;
    let (instructions, next) = found
        .instructions
        .map_or((None, None), |page| (Some(page.text), page.next));
    Ok(Json(ProjectBody {
        project: found.project,
        conversation_count: found.conversation_count,
        instructions,
        next_cursor: next.map(|key| encode(Cursor::Instructions, key)),
    }))
}

async fn imports(
    State(state): Shared,
    headers: HeaderMap,
    parameters: Parameters,
) -> Answer<List<Import>> {
    let caller = caller(&headers)?;
    let request = page_request(parameters, Cursor::Imports, None)?;
    let page = state
        .of(caller)
        .await?
        .imports(request.after, request.limit)
        .await?;
    Ok(list(page, Cursor::Imports))
}

async fn import(
    State(state): Shared,
    headers: HeaderMap,
    id: Ids<Uuid>,
    parameters: Parameters,
) -> Answer<Import> {
    let caller = caller(&headers)?;
    let import_id = path(id)?;
    no_parameters(parameters)?;
    let found = state.of(caller).await?.import(import_id).await?;
    found.map(Json).ok_or(Refusal(FailureKind::ImportNotFound))
}

/// The user that Edge names, exactly once.
fn caller(headers: &HeaderMap) -> Result<Uuid, Refusal> {
    let mut values = headers.get_all(HEADER_USER_ID).iter();
    let value = values.next().ok_or(Refusal(FailureKind::Unauthenticated))?;
    if values.next().is_some() || headers.contains_key(header::AUTHORIZATION) {
        return Err(Refusal(FailureKind::Unauthenticated));
    }
    value
        .to_str()
        .ok()
        .and_then(|value| Uuid::parse_str(value).ok())
        .ok_or(Refusal(FailureKind::Unauthenticated))
}

fn path<T>(ids: Ids<T>) -> Result<T, Refusal> {
    ids.map(|Path(ids)| ids)
        .map_err(|_| Refusal(FailureKind::InvalidRequest))
}

fn query(parameters: Parameters) -> Result<Vec<(String, String)>, Refusal> {
    parameters
        .map(|Query(parameters)| parameters)
        .map_err(|_| Refusal(FailureKind::InvalidRequest))
}

fn no_parameters(parameters: Parameters) -> Result<(), Refusal> {
    if query(parameters)?.is_empty() {
        Ok(())
    } else {
        Err(Refusal(FailureKind::InvalidRequest))
    }
}

/// The place in a text, the only parameter of a document that holds one.
fn text_request(parameters: Parameters, kind: Cursor) -> Result<Option<Key>, Refusal> {
    match query(parameters)?.as_slice() {
        [] => Ok(None),
        [(name, value)] if name == "cursor" => decode(kind, value).and_then(|key| {
            if key.position >= 0 {
                Ok(Some(key))
            } else {
                Err(Refusal(FailureKind::InvalidRequest))
            }
        }),
        _ => Err(Refusal(FailureKind::InvalidRequest)),
    }
}

struct PageRequest {
    filter: Option<Uuid>,
    after: Option<Key>,
    limit: u8,
}

fn page_request(
    parameters: Parameters,
    kind: Cursor,
    filter: Option<&str>,
) -> Result<PageRequest, Refusal> {
    let mut chosen = None;
    let mut limit = None;
    let mut after = None;
    for (name, value) in query(parameters)? {
        match name.as_str() {
            "limit" if limit.is_none() => limit = Some(parse_limit(&value)?),
            "cursor" if after.is_none() => after = Some(decode(kind, &value)?),
            name if Some(name) == filter && chosen.is_none() => {
                chosen = Some(
                    Uuid::parse_str(&value).map_err(|_| Refusal(FailureKind::InvalidRequest))?,
                );
            }
            _ => return Err(Refusal(FailureKind::InvalidRequest)),
        }
    }
    Ok(PageRequest {
        filter: chosen,
        after,
        limit: limit.unwrap_or(DEFAULT_LIMIT),
    })
}

fn parse_limit(value: &str) -> Result<u8, Refusal> {
    if !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(Refusal(FailureKind::InvalidRequest));
    }
    value
        .parse()
        .ok()
        .filter(|limit| (1..=MAX_LIMIT).contains(limit))
        .ok_or(Refusal(FailureKind::InvalidRequest))
}

/// The kind, the position and the identity of the last row or of the text.
fn encode(kind: Cursor, key: Key) -> String {
    format!("{}.{}.{}", kind as u8, key.position, key.id.simple())
}

fn decode(kind: Cursor, value: &str) -> Result<Key, Refusal> {
    let key = value
        .strip_prefix(&format!("{}.", kind as u8))
        .and_then(|rest| rest.split_once('.'))
        .and_then(|(position, id)| {
            Some(Key {
                position: position.parse().ok()?,
                id: Uuid::try_parse(id).ok()?,
            })
        })
        .ok_or(Refusal(FailureKind::InvalidRequest))?;
    // One spelling for each key, so a changed cursor never decodes. A number that is no time of the
    // years 1 to 9999 would make the database fail instead.
    if encode(kind, key) == value && MIN_POSITION <= key.position && key.position <= MAX_POSITION {
        Ok(key)
    } else {
        Err(Refusal(FailureKind::InvalidRequest))
    }
}

/// The first instant of the year 1 and the last of the year 9999, in microseconds.
const MIN_POSITION: i64 = -62_135_596_800_000_000;
const MAX_POSITION: i64 = 253_402_300_799_999_999;

/// Why a request got no document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Refusal(FailureKind);

impl From<LibraryError> for Refusal {
    fn from(error: LibraryError) -> Self {
        if matches!(error, LibraryError::StaleCursor) {
            return Self(FailureKind::InvalidRequest);
        }
        // The display text of this error is a fixed sentence. The driver text can name a value,
        // so it reaches neither the log nor the answer.
        tracing::error!(class = "read_route", %error, "a read route failed");
        Self(FailureKind::Unavailable)
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        let mut response = fault::refuse(self.0);
        if self.0 == FailureKind::MethodNotAllowed {
            response
                .headers_mut()
                .insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
        }
        response
    }
}
