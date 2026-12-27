//! The archive error taxonomy and its closed public projection.
//!
//! The two-arm split is the security property: the client-visible arm has a
//! unit payload, so no caller-influenced or dependency-authored text has
//! anywhere to sit, and the diagnostics arm carries data the envelope
//! renderer cannot read.

use std::sync::LazyLock;

use http::StatusCode;
use ratatoskr_error_contracts::ErrorCode;
use ratatoskr_identifiers::SafeMessage;

/// Everything that can fail inside the process and reach an HTTP boundary.
///
/// [`ArchiveError::Rejected`] has a unit payload, so there is nowhere for
/// caller-influenced or dependency-authored text to sit; a caller who wants to
/// smuggle a provider message into a 4xx has to change this enum, which is a
/// reviewed diff. [`ArchiveError::Internal`] carries diagnostics the envelope
/// renderer cannot read.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ArchiveError {
    /// A failure the caller may see and act on. The public code, status,
    /// retryability and message all come from the kind's static table.
    #[error("{0}")]
    Rejected(FailureKind),

    /// A failure inside the service. `source` is logged exactly once, at the
    /// boundary, and never serialized.
    #[error("internal failure in {subsystem}")]
    Internal {
        /// Which part of the process failed. A telemetry attribute, never a
        /// client-visible fact.
        subsystem: Subsystem,
        /// The diagnostics. Logged once at the boundary; never rendered.
        #[source]
        source: Box<dyn std::error::Error + Send + Sync + 'static>,
    },
}

impl ArchiveError {
    /// Constructs an internal failure from any error.
    pub fn internal(
        subsystem: Subsystem,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self::Internal {
            subsystem,
            source: Box::new(source),
        }
    }

    /// The public projection. Exhaustive; a new variant does not compile
    /// until it has one.
    #[must_use]
    pub fn fault(&self) -> &'static PublicFault {
        match self {
            Self::Rejected(kind) => kind.fault(),
            Self::Internal { .. } => &INTERNAL,
        }
    }

    /// Writes the diagnostics exactly once, at the boundary, and nowhere else.
    pub fn log(&self) {
        let fault = self.fault();
        let code = fault.code.as_str();
        let status = fault.status.as_u16();
        match self {
            Self::Internal { subsystem, source } => {
                tracing::error!(
                    subsystem = %subsystem,
                    code,
                    status,
                    chain = %source_chain(source.as_ref()),
                    "internal failure"
                );
            }
            Self::Rejected(kind) => {
                // The class is a closed vocabulary; the line carries nothing the request held.
                tracing::warn!(class = kind.class(), code, status, "request rejected");
            }
        }
    }
}

/// The whole source chain of an error, innermost cause last.
fn source_chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut chain = error.to_string();
    let mut current = error.source();
    while let Some(cause) = current {
        chain.push_str(": ");
        chain.push_str(&cause.to_string());
        current = cause.source();
    }
    chain
}

/// Which part of the process failed. Bounded-cardinality telemetry only:
/// never on a wire, never in a response body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Subsystem {
    /// Reading or validating the typed configuration.
    Config,
    /// The subscriber, the exporter or an instrument.
    Telemetry,
    /// The HTTP harness: a listener, a middleware, or a handler.
    Http,
    /// The database pool, the schema, or a query.
    Persistence,
    /// Archive receipt: staging, hashing, or durable import records.
    Receipt,
}

impl core::fmt::Display for Subsystem {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::Config => "config",
            Self::Telemetry => "telemetry",
            Self::Http => "http",
            Self::Persistence => "persistence",
            Self::Receipt => "receipt",
        })
    }
}

/// The closed public failure taxonomy.
///
/// Each variant fixes a code, a status, a retry class and a message. Nothing
/// is derived from data, and there is deliberately NO `Internal` variant: an
/// internal failure is unreachable through [`ArchiveError::Rejected`], so it
/// is structurally impossible to attach a caller-influenced message or a
/// non-500 status to one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FailureKind {
    /// No read route matched.
    RouteNotFound,
    /// The route exists, the method does not.
    MethodNotAllowed,
    /// No credential, or one that does not authenticate. One variant on
    /// purpose: missing, malformed, revoked and expired credentials are
    /// indistinguishable to a caller.
    Unauthenticated,
    /// The conversation does not exist, or is not this principal's. Both cases get this one answer,
    /// here and for the three objects below.
    ConversationNotFound,
    /// The message or its part does not exist.
    MessagePartNotFound,
    /// The project does not exist.
    ProjectNotFound,
    /// The import does not exist.
    ImportNotFound,
    /// The source that Knowledge asked to have stated again is not there, or is not of the named
    /// user.
    SourceNotFound,
    /// The credential or claims are well formed and name a principal this deployment does not
    /// set up for archive import. Distinct from [`Self::Unauthenticated`] on purpose: a caller
    /// that treats 401 as a rejected device credential must never see this case as one.
    AccountUnmapped,
    /// A header, a parameter or the body is not what the route accepts.
    InvalidRequest,
    /// The body of a request to state a source again is not what the route accepts.
    InvalidRestatement,
    /// The declared or received archive size exceeds the accepted maximum.
    PayloadTooLarge,
    /// A read could not reach the archive database.
    Unavailable,
}

impl FailureKind {
    /// Every kind, in status order. The array length is the documented count,
    /// so adding a variant without updating it does not compile.
    pub const ALL: [Self; 13] = [
        Self::InvalidRequest,
        Self::InvalidRestatement,
        Self::Unauthenticated,
        Self::AccountUnmapped,
        Self::ConversationNotFound,
        Self::MessagePartNotFound,
        Self::ProjectNotFound,
        Self::ImportNotFound,
        Self::SourceNotFound,
        Self::RouteNotFound,
        Self::MethodNotAllowed,
        Self::PayloadTooLarge,
        Self::Unavailable,
    ];

    /// The only thing a client ever learns about this failure.
    #[must_use]
    pub fn fault(self) -> &'static PublicFault {
        match self {
            Self::RouteNotFound => &ROUTE_NOT_FOUND,
            Self::MethodNotAllowed => &METHOD_NOT_ALLOWED,
            Self::Unauthenticated => &UNAUTHENTICATED,
            Self::AccountUnmapped => &ACCOUNT_UNMAPPED,
            Self::ConversationNotFound => &CONVERSATION_NOT_FOUND,
            Self::MessagePartNotFound => &MESSAGE_PART_NOT_FOUND,
            Self::ProjectNotFound => &PROJECT_NOT_FOUND,
            Self::ImportNotFound => &IMPORT_NOT_FOUND,
            Self::SourceNotFound => &SOURCE_NOT_FOUND,
            Self::Unavailable => &UNAVAILABLE,
            Self::PayloadTooLarge => &PAYLOAD_TOO_LARGE,
            Self::InvalidRequest => &INVALID_REQUEST,
            Self::InvalidRestatement => &INVALID_RESTATEMENT,
        }
    }
}

impl FailureKind {
    /// The closed log class of this refusal (XR-021 CONTRACTS.md R3-07 rule 2). It names the
    /// kind of refusal and nothing the request carried, so an operator can tell a deployment
    /// mistake from a client mistake without a header value, a path or a body byte.
    #[must_use]
    pub const fn class(self) -> &'static str {
        match self {
            Self::RouteNotFound => "route_not_found",
            Self::MethodNotAllowed => "method_not_allowed",
            Self::Unauthenticated => "unauthenticated",
            Self::AccountUnmapped => "unmapped_account",
            Self::ConversationNotFound => "conversation_not_found",
            Self::MessagePartNotFound => "message_part_not_found",
            Self::ProjectNotFound => "project_not_found",
            Self::ImportNotFound => "import_not_found",
            Self::SourceNotFound => "source_not_found",
            Self::Unavailable => "unavailable",
            Self::InvalidRequest => "invalid_request",
            Self::InvalidRestatement => "invalid_restatement",
            Self::PayloadTooLarge => "payload_too_large",
        }
    }
}

impl core::fmt::Display for FailureKind {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.fault().code.as_str())
    }
}

/// The only thing a client ever learns about a failure.
///
/// Every member is owned static data produced once by a [`LazyLock`]. There is
/// no `String`, no `format!`, and no borrow of the error anywhere in this
/// type, so no runtime value has a path into a public code, message or status.
#[derive(Debug)]
pub struct PublicFault {
    /// The HTTP status the failure renders as.
    pub status: StatusCode,
    /// The stable, machine-actionable code — the only member a consumer may
    /// branch on.
    pub code: ErrorCode,
    /// The human-readable explanation. Never machine-parsed, never stable
    /// across releases.
    pub message: SafeMessage,
    /// Whether repeating the identical request may succeed later without
    /// operator action. Explicit, never inferred from the code by a consumer.
    pub retryable: bool,
}

/// Builds one table entry from compile-time contract constants.
#[allow(
    clippy::expect_used,
    reason = "FailureKind's code and message strings are compile-time constants, proved \
              parseable by the boundary tests; a build whose table is malformed is broken \
              before it serves a request"
)]
fn entry(status: StatusCode, code: &str, message: &str, retryable: bool) -> PublicFault {
    PublicFault {
        status,
        code: ErrorCode::parse(code).expect("a fault code must satisfy the contract grammar"),
        message: SafeMessage::parse(message).expect("a fault message must be a safe message"),
        retryable,
    }
}

/// `chatgpt.request.invalid` — 400. Not retryable: the same bytes fail again.
static INVALID_REQUEST: LazyLock<PublicFault> = LazyLock::new(|| {
    entry(
        StatusCode::BAD_REQUEST,
        "chatgpt.request.invalid",
        "The request is not what this endpoint accepts.",
        false,
    )
});

/// `chatgpt.request.too_large` — 413. Not retryable as-is: identical bytes
/// exceed the configured maximum regardless of timing.
static PAYLOAD_TOO_LARGE: LazyLock<PublicFault> = LazyLock::new(|| {
    entry(
        StatusCode::PAYLOAD_TOO_LARGE,
        "chatgpt.request.too_large",
        "The archive exceeds the accepted maximum size.",
        false,
    )
});

/// `chatgpt.auth.unauthenticated` — 401. Deliberately uninformative: the
/// difference between a missing and an expired credential is an oracle.
static UNAUTHENTICATED: LazyLock<PublicFault> = LazyLock::new(|| {
    entry(
        StatusCode::UNAUTHORIZED,
        "chatgpt.auth.unauthenticated",
        "Authentication is required.",
        false,
    )
});

/// `chatgpt.account.unmapped` — 403. The Platform user is authenticated and unknown to this
/// deployment's account mapping; repeating the request cannot help until an operator maps it.
static ACCOUNT_UNMAPPED: LazyLock<PublicFault> = LazyLock::new(|| {
    entry(
        StatusCode::FORBIDDEN,
        "chatgpt.account.unmapped",
        "This user is not set up for archive import.",
        false,
    )
});

/// `chatgpt.conversation.not_found` — 404 for "not there" and "not yours" alike.
static CONVERSATION_NOT_FOUND: LazyLock<PublicFault> = LazyLock::new(|| {
    entry(
        StatusCode::NOT_FOUND,
        "chatgpt.conversation.not_found",
        "The conversation does not exist.",
        false,
    )
});

/// `chatgpt.message_part.not_found` — 404 for "not there" and "not yours" alike.
static MESSAGE_PART_NOT_FOUND: LazyLock<PublicFault> = LazyLock::new(|| {
    entry(
        StatusCode::NOT_FOUND,
        "chatgpt.message_part.not_found",
        "The part of the message does not exist.",
        false,
    )
});

/// `chatgpt.project.not_found` — 404 for "not there" and "not yours" alike.
static PROJECT_NOT_FOUND: LazyLock<PublicFault> = LazyLock::new(|| {
    entry(
        StatusCode::NOT_FOUND,
        "chatgpt.project.not_found",
        "The project does not exist.",
        false,
    )
});

/// `chatgpt.import.not_found` — 404 for "not there" and "not yours" alike.
static IMPORT_NOT_FOUND: LazyLock<PublicFault> = LazyLock::new(|| {
    entry(
        StatusCode::NOT_FOUND,
        "chatgpt.import.not_found",
        "The import does not exist.",
        false,
    )
});

/// `chatgpt.library.source_not_found` — 404 for unknown, deleted and "not of this user" alike.
static SOURCE_NOT_FOUND: LazyLock<PublicFault> = LazyLock::new(|| {
    entry(
        StatusCode::NOT_FOUND,
        "chatgpt.library.source_not_found",
        "The source does not exist.",
        false,
    )
});

/// `chatgpt.library.invalid_request` — 400. Not retryable: the same body fails again.
static INVALID_RESTATEMENT: LazyLock<PublicFault> = LazyLock::new(|| {
    entry(
        StatusCode::BAD_REQUEST,
        "chatgpt.library.invalid_request",
        "The request to state a source again is not valid.",
        false,
    )
});

/// `chatgpt.archive.unavailable` — 503. The database did not answer a read; a later one can succeed.
static UNAVAILABLE: LazyLock<PublicFault> = LazyLock::new(|| {
    entry(
        StatusCode::SERVICE_UNAVAILABLE,
        "chatgpt.archive.unavailable",
        "The archive cannot answer now.",
        true,
    )
});

/// `chatgpt.route.not_found` — 404 for an unknown path.
static ROUTE_NOT_FOUND: LazyLock<PublicFault> = LazyLock::new(|| {
    entry(
        StatusCode::NOT_FOUND,
        "chatgpt.route.not_found",
        "The requested endpoint does not exist.",
        false,
    )
});

/// `chatgpt.request.method_not_allowed` — 405.
static METHOD_NOT_ALLOWED: LazyLock<PublicFault> = LazyLock::new(|| {
    entry(
        StatusCode::METHOD_NOT_ALLOWED,
        "chatgpt.request.method_not_allowed",
        "This endpoint does not accept that method.",
        false,
    )
});

/// The projection of every [`ArchiveError::Internal`]: one static shape, so a
/// dependency's own error text has no path to a client.
static INTERNAL: LazyLock<PublicFault> = LazyLock::new(|| {
    entry(
        StatusCode::INTERNAL_SERVER_ERROR,
        "chatgpt.server.internal",
        "An internal failure prevented the request from completing.",
        false,
    )
});
