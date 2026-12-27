//! `POST /internal/library/restatements`: states one conversation or project to Knowledge again,
//! after its user brought the deleted item back to the library.
//!
//! The caller is Edge, on the same host, after it told Knowledge that the item returns. Knowledge
//! only consumes the fact. Edge proxies only the `/v1/` prefixes, so no user
//! reaches the route, and the body names the user. A peer that is not loopback, and a request whose
//! peer is not known, get the answer of an unknown route, so a listener that is bound wider by
//! mistake does not disclose it.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::rejection::JsonRejection;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use axum::{Json, Router};
use ratatoskr_identifiers::{TenantRef, UserId};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use crate::blob_store::BlobStore;
use crate::contract_projection::{
    FactContent, Family, ProjectionError, Restatement, restate as queue_fact,
};
use crate::error::FailureKind;
use crate::fault;
use crate::privacy_deletion::service::lock_tenant;

const ROUTE: &str = "/internal/library/restatements";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RestatementRequest {
    owner: Uuid,
    family: Family,
    source_id: Uuid,
}

#[derive(Serialize)]
struct RestatementAnswer {
    state: &'static str,
}

/// The archives that the route reads, and whose they are.
#[derive(Debug)]
struct Archives {
    pool: PgPool,
    blobs: BlobStore,
    /// The external reference of the account of each Platform user.
    accounts: HashMap<Uuid, String>,
    max_event_bytes: u64,
}

/// Builds the route for callers on this host. `platform_accounts` and `max_event_bytes` are those of
/// the importer, so a source goes out again only where an import would announce it.
pub fn router(
    pool: PgPool,
    blobs: BlobStore,
    platform_accounts: &[(Uuid, String)],
    max_event_bytes: u64,
) -> Router {
    let archives = Archives {
        pool,
        blobs,
        accounts: platform_accounts.iter().cloned().collect(),
        max_event_bytes,
    };
    Router::new()
        .route(
            ROUTE,
            post(restate)
                .fallback(async || fault::refuse(FailureKind::MethodNotAllowed))
                .layer(middleware::from_fn(loopback_only)),
        )
        .with_state(Arc::new(archives))
}

/// Answers any peer but a loopback one as an unknown route does: `404` with an empty body.
async fn loopback_only(request: Request, next: Next) -> Response {
    let loopback = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .is_some_and(|ConnectInfo(peer)| peer.ip().to_canonical().is_loopback());
    if loopback {
        next.run(request).await
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

async fn restate(
    State(archives): State<Arc<Archives>>,
    payload: Result<Json<RestatementRequest>, JsonRejection>,
) -> Response {
    let Ok(Json(request)) = payload else {
        return fault::refuse(FailureKind::InvalidRestatement);
    };
    let state = match archives.restate(&request).await {
        Ok(Restatement::Stated) => "stated",
        Ok(Restatement::Unavailable) => "unavailable",
        Ok(Restatement::NotFound) => return fault::refuse(FailureKind::SourceNotFound),
        Err(error) => {
            // The display text of this error is a fixed sentence without content.
            tracing::error!(class = "restatement", %error, "a source could not be stated again");
            return fault::refuse(FailureKind::Unavailable);
        }
    };
    Json(RestatementAnswer { state }).into_response()
}

impl Archives {
    /// A user without a mapping owns nothing here, as in the read routes.
    async fn restate(&self, request: &RestatementRequest) -> Result<Restatement, ProjectionError> {
        let Some(external_ref) = self.accounts.get(&request.owner) else {
            return Ok(Restatement::NotFound);
        };
        let mut transaction = self.pool.begin().await?;
        let account: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM chatgpt_archive.accounts
             WHERE external_kind = 'personal' AND external_ref = $1",
        )
        .bind(external_ref)
        .fetch_optional(&mut *transaction)
        .await?;
        let Some(account) = account else {
            return Ok(Restatement::NotFound);
        };
        // An import and a deletion hold this lock while they change what the fact says. An import
        // can take minutes, so the caller gets the retryable refusal instead of a long wait.
        sqlx::query("SET LOCAL lock_timeout = '5s'")
            .execute(&mut *transaction)
            .await?;
        lock_tenant(&mut transaction, account).await?;
        let restatement = queue_fact(
            &mut transaction,
            account,
            TenantRef::of_user(UserId(request.owner)),
            (request.family, request.source_id),
            &FactContent {
                blobs: &self.blobs,
                max_event_bytes: self.max_event_bytes,
            },
        )
        .await?;
        transaction.commit().await?;
        Ok(restatement)
    }
}
