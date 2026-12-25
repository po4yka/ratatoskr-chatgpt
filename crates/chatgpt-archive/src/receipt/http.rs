//! The receipt surface: `POST /exports` and the Platform receipt, served on the receipt listener
//! and never on the operator listener (XR-021 CONTRACTS.md R2-01).
//!
//! The handler authenticates first, refuses malformed declarations, streams
//! the body into the [`ArchiveReceiver`], and renders every failure through
//! the single error-envelope site. No archive byte, filename, or digest
//! fragment ever reaches a log line.

use std::collections::HashMap;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use axum::{Json, extract::State};
use futures_util::TryStreamExt as _;
use ratatoskr_ai_archive_contracts::platform_receipt::{
    ARCHIVE_MEDIA_TYPE, CAPABILITIES_PATH, HEADER_ARCHIVE_BYTE_SIZE, HEADER_ARCHIVE_SHA256,
    HEADER_CORRELATION_ID, HEADER_DEVICE_ID, HEADER_OPERATION_ID, HEADER_USER_ID, RECEIPT_PATH,
    receipt_capability_document,
};

use super::auth::{TenantAuthenticator, TenantPrincipal};
use super::{AcquisitionMode, ArchiveReceiver, PlatformOperation, ReceiptError, ReceiptOutcome};
use crate::error::{ArchiveError, FailureKind, Subsystem};

/// The acquisition-mode header the client must declare.
pub const HEADER_ACQUISITION: &str = "x-ratatoskr-acquisition";

/// What the receipt answers with on success.
#[derive(Debug, serde::Serialize)]
pub struct ReceiptAnswer {
    /// `stored` or `duplicate`.
    pub outcome: &'static str,
    /// The export identity: fresh for stored, pre-existing for duplicate.
    pub export_id: String,
    /// Lowercase SHA-256 hex of the received bytes.
    pub sha256_hex: String,
    /// Total bytes received.
    pub byte_length: u64,
}

/// The shared state of the receipt routes.
#[derive(core::fmt::Debug)]
pub struct ReceiptApiState {
    receiver: ArchiveReceiver,
    authenticator: Arc<dyn TenantAuthenticator>,
    platform_accounts: HashMap<uuid::Uuid, TenantPrincipal>,
}

impl ReceiptApiState {
    /// Binds a receiver and an authenticator into served state.
    #[must_use]
    pub fn new(receiver: ArchiveReceiver, authenticator: Arc<dyn TenantAuthenticator>) -> Self {
        Self {
            receiver,
            authenticator,
            platform_accounts: HashMap::new(),
        }
    }

    /// Binds receipt state with the configured Platform-to-account mappings.
    #[must_use]
    pub fn new_with_platform_accounts<I>(
        receiver: ArchiveReceiver,
        authenticator: Arc<dyn TenantAuthenticator>,
        accounts: I,
    ) -> Self
    where
        I: IntoIterator<Item = (&'static str, &'static str)>,
    {
        let platform_accounts = accounts
            .into_iter()
            .filter_map(|(user, account)| {
                user.parse::<uuid::Uuid>().ok().map(|user_id| {
                    (
                        user_id,
                        TenantPrincipal {
                            account_external_ref: account.to_owned(),
                        },
                    )
                })
            })
            .collect();
        Self {
            receiver,
            authenticator,
            platform_accounts,
        }
    }

    /// Binds receipt state from validated Platform-user account mappings.
    #[must_use]
    pub fn new_with_platform_account_ids(
        receiver: ArchiveReceiver,
        authenticator: Arc<dyn TenantAuthenticator>,
        accounts: &[(uuid::Uuid, String)],
    ) -> Self {
        let platform_accounts = accounts
            .iter()
            .map(|(user_id, account)| {
                (
                    *user_id,
                    TenantPrincipal {
                        account_external_ref: account.clone(),
                    },
                )
            })
            .collect();
        Self {
            receiver,
            authenticator,
            platform_accounts,
        }
    }
}

/// Builds the receipt router: `POST /exports`, the loopback `POST
/// /v1/ai-archives/receipt`, and the unauthenticated `GET /v1/capabilities`.
///
/// The capability route exists exactly while the receipt routes do, so the
/// capability is advertised only when the receipt works (XR-021 CONTRACTS.md
/// section S06 D2). Every route answers a method it does not accept with an error
/// envelope, because Platform replaces any other non-2xx body with its own
/// `edge.upstream_invalid_response` (S06 D1).
pub fn router(state: Arc<ReceiptApiState>) -> Router {
    Router::new()
        .route("/exports", post(create_export).fallback(method_not_allowed))
        .route(
            RECEIPT_PATH,
            post(receive_platform_archive).fallback(method_not_allowed),
        )
        .route(
            CAPABILITIES_PATH,
            get(capabilities).fallback(method_not_allowed),
        )
        .with_state(state)
}

/// The capability document: it needs no header and no claim because it carries no
/// tenant data.
async fn capabilities() -> Response {
    (
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(receipt_capability_document("chatgpt")),
    )
        .into_response()
}

/// A method the route does not accept, rendered through the single envelope site.
async fn method_not_allowed() -> Response {
    crate::fault::refuse(FailureKind::MethodNotAllowed)
}

/// The trusted, loopback-only receipt Platform calls after it authenticated the user.
async fn receive_platform_archive(
    State(state): State<Arc<ReceiptApiState>>,
    headers: axum::http::HeaderMap,
    body: Body,
) -> Response {
    if headers.contains_key(axum::http::header::AUTHORIZATION) {
        return crate::fault::refuse(FailureKind::Unauthenticated);
    }
    let (principal, expected_sha256, expected_size, operation) =
        match platform_claims(&state, &headers) {
            Ok(claims) => claims,
            Err(kind) => return crate::fault::refuse(kind),
        };
    // XR-021 CONTRACTS.md R2-15 and S06 D1: the literal value, no parameters, no other case.
    let media_type = headers
        .get(axum::http::header::CONTENT_TYPE)
        .map(axum::http::HeaderValue::as_bytes);
    if media_type != Some(ARCHIVE_MEDIA_TYPE.as_bytes()) {
        return crate::fault::refuse(FailureKind::InvalidRequest);
    }
    let stream = http_body_util::BodyStream::new(body).map_ok(|frame| match frame.into_data() {
        Ok(data) => data,
        Err(_) => bytes::Bytes::new(),
    });
    match state
        .receiver
        .receive_platform_archive(
            &principal,
            ARCHIVE_MEDIA_TYPE,
            expected_size,
            &expected_sha256,
            operation,
            stream,
        )
        .await
    {
        Ok(ReceiptOutcome::Stored { .. } | ReceiptOutcome::Duplicate { .. }) => {
            StatusCode::ACCEPTED.into_response()
        }
        Err(error) => respond(error),
    }
}

/// Reads the Edge-minted claims. A missing or malformed claim, except a
/// missing device, is [`FailureKind::Unauthenticated`]; a well-formed claim set whose Platform user this
/// deployment does not map is [`FailureKind::AccountUnmapped`] (XR-021 CONTRACTS.md R3-03).
fn platform_claims(
    state: &ReceiptApiState,
    headers: &axum::http::HeaderMap,
) -> Result<(TenantPrincipal, String, u64, PlatformOperation), FailureKind> {
    let claims = parse_platform_claims(headers).ok_or(FailureKind::Unauthenticated)?;
    let principal = state
        .platform_accounts
        .get(&claims.user_id)
        .cloned()
        .ok_or(FailureKind::AccountUnmapped)?;
    Ok((
        principal,
        claims.sha256,
        claims.byte_size,
        PlatformOperation {
            operation_id: claims.operation_id,
        },
    ))
}

/// The well-formed claims of one Platform receipt.
struct PlatformClaims {
    user_id: uuid::Uuid,
    operation_id: uuid::Uuid,
    sha256: String,
    byte_size: u64,
}

fn parse_platform_claims(headers: &axum::http::HeaderMap) -> Option<PlatformClaims> {
    let parse = |name: &'static str| headers.get(name)?.to_str().ok();
    let user_id = parse(HEADER_USER_ID)?.parse::<uuid::Uuid>().ok()?;
    // A browser session has no device. The claim never decides whose archive it is.
    if headers.contains_key(HEADER_DEVICE_ID) {
        parse(HEADER_DEVICE_ID)?.parse::<uuid::Uuid>().ok()?;
    }
    let correlation = parse(HEADER_CORRELATION_ID)?;
    let operation_id = parse(HEADER_OPERATION_ID)?.parse::<uuid::Uuid>().ok()?;
    let sha256 = parse(HEADER_ARCHIVE_SHA256)?;
    let byte_size = parse(HEADER_ARCHIVE_BYTE_SIZE)?.parse::<u64>().ok()?;
    if correlation.is_empty()
        || correlation.len() > 200
        || byte_size == 0
        || sha256.len() != 64
        || !sha256
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return None;
    }
    Some(PlatformClaims {
        user_id,
        operation_id,
        sha256: sha256.to_owned(),
        byte_size,
    })
}

/// The one place a receipt failure becomes an HTTP response.
fn respond(error: ReceiptError) -> Response {
    // Classify by consuming the error: internal arms log their diagnostics
    // exactly once and render the static 500; classified arms render their
    // static fault.
    let kind = match error {
        ReceiptError::DeclaredSizeExceeded | ReceiptError::StreamOvergrown => {
            FailureKind::PayloadTooLarge
        }
        ReceiptError::InvalidMediaType | ReceiptError::DigestMismatch => {
            FailureKind::InvalidRequest
        }
        ReceiptError::Repository(inner) => return internal_envelope(inner),
        ReceiptError::Storage(io) => return internal_envelope(io),
        other @ (ReceiptError::StreamFailed(_) | ReceiptError::StagingEvidenceLost) => {
            return internal_envelope(other);
        }
    };
    crate::fault::refuse(kind)
}

/// Logs one internal receipt failure at the boundary and renders the static
/// internal envelope.
fn internal_envelope<S>(source: S) -> Response
where
    S: std::error::Error + Send + Sync + 'static,
{
    let boundary = ArchiveError::internal(Subsystem::Receipt, source);
    boundary.log();
    crate::fault::render_error_envelope(&boundary)
}

async fn create_export(
    State(state): State<Arc<ReceiptApiState>>,
    headers: axum::http::HeaderMap,
    body: Body,
) -> Response {
    let credential = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    let Ok(principal) = state.authenticator.authenticate(credential) else {
        // One refusal for every authentication failure reason.
        return crate::fault::refuse(FailureKind::Unauthenticated);
    };

    let Some(mode_value) = headers
        .get(HEADER_ACQUISITION)
        .and_then(|v| v.to_str().ok())
    else {
        return crate::fault::refuse(FailureKind::InvalidRequest);
    };
    let Some(mode) = AcquisitionMode::parse(mode_value) else {
        return crate::fault::refuse(FailureKind::InvalidRequest);
    };

    let Some(media_type) = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
    else {
        return crate::fault::refuse(FailureKind::InvalidRequest);
    };

    let declared_length = match headers
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
    {
        Some(raw) => match raw.parse::<u64>() {
            Ok(length) => Some(length),
            Err(_) => return crate::fault::refuse(FailureKind::InvalidRequest),
        },
        None => None,
    };

    let stream = http_body_util::BodyStream::new(body).map_ok(|frame| match frame.into_data() {
        Ok(data) => data,
        // Request uploads carry no trailers; an empty chunk keeps the
        // stream shape without inventing content.
        Err(_) => bytes::Bytes::new(),
    });

    match state
        .receiver
        .receive(&principal, mode, media_type, declared_length, stream)
        .await
    {
        Ok(outcome) => answer(outcome),
        Err(error) => respond(error),
    }
}

fn answer(outcome: ReceiptOutcome) -> Response {
    match outcome {
        ReceiptOutcome::Stored {
            export_id,
            sha256_hex,
            byte_length,
            ..
        } => (
            StatusCode::CREATED,
            Json(ReceiptAnswer {
                outcome: "stored",
                export_id: export_id.to_string(),
                sha256_hex,
                byte_length,
            }),
        )
            .into_response(),
        ReceiptOutcome::Duplicate {
            existing_export_id,
            sha256_hex,
            byte_length,
        } => (
            StatusCode::OK,
            Json(ReceiptAnswer {
                outcome: "duplicate",
                export_id: existing_export_id.to_string(),
                sha256_hex,
                byte_length,
            }),
        )
            .into_response(),
    }
}
