//! The admin router: liveness, readiness, metrics and version, on the
//! operator listener only.
//!
//! The admin plane carries NO error envelope: `/health/ready` returning 503
//! must tell an operator WHICH check failed, and these bodies are read by a
//! person and by a metrics scrape, not by a Ratatoskr client. All four routes
//! answer `Cache-Control: no-store`: a cached `ready` is a routing decision
//! made from stale data.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::telemetry::{GIT_SHA, ROLE, RUST_VERSION, SERVICE_NAME, VERSION};
use axum::extract::State;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use ratatoskr_service_runtime::ComponentState;

/// The Prometheus text exposition format the `metrics` crate renders.
const PROMETHEUS_CONTENT_TYPE: &str = "text/plain; version=0.0.4";

/// The facts that readiness is computed from: the startup, the drain and every task of the process.
#[derive(Debug, Default)]
pub struct RuntimeState {
    startup_complete: AtomicBool,
    draining: AtomicBool,
    tasks: ratatoskr_service_runtime::Readiness,
}

/// One named readiness check result. Name-sorted in the response body, so two
/// consecutive bodies are byte-identical when nothing changes.
#[derive(Debug, serde::Serialize)]
pub struct CheckReport {
    /// `startup`, `drain` or the name of a task.
    pub name: String,
    /// `pass` | `fail`.
    pub state: &'static str,
    /// Why the check fails: a fixed class and never the text of an error, which can carry a host
    /// or a password.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
}

impl CheckReport {
    /// A check that fails for `reason`, or passes without one.
    fn new(name: impl Into<String>, reason: Option<&'static str>) -> Self {
        Self {
            name: name.into(),
            state: if reason.is_none() { "pass" } else { "fail" },
            reason,
        }
    }
}

impl RuntimeState {
    /// A process that serves nothing yet: it is live and not ready.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Where the tasks of the process report. The readiness route only reads this and opens no
    /// connection, so a health check cannot finish off a saturated pool.
    #[must_use]
    pub fn tasks(&self) -> ratatoskr_service_runtime::Readiness {
        self.tasks.clone()
    }

    /// Every configured listener is bound and every task is started.
    pub fn mark_startup_complete(&self) {
        self.startup_complete.store(true, Ordering::Release);
    }

    /// The shutdown began. Readiness fails at once, and the listeners stay open for the drain.
    pub fn begin_draining(&self) {
        self.draining.store(true, Ordering::Release);
    }

    /// Every check, sorted by name.
    fn checks(&self) -> Vec<CheckReport> {
        let started = self.startup_complete.load(Ordering::Acquire);
        let draining = self.draining.load(Ordering::Acquire);
        let mut checks = vec![
            CheckReport::new("drain", draining.then_some("shutdown_requested")),
            CheckReport::new("startup", (!started).then_some("startup_incomplete")),
        ];
        checks.extend(self.tasks.components().into_iter().map(|(name, state)| {
            CheckReport::new(
                name,
                match state {
                    ComponentState::Ready => None,
                    ComponentState::Down(reason) => Some(reason),
                    _ => Some("unknown"),
                },
            )
        }));
        checks.sort_unstable_by(|left, right| left.name.cmp(&right.name));
        checks
    }
}

/// What the four admin handlers read.
#[derive(Clone)]
struct AdminState {
    runtime: Arc<RuntimeState>,
    render_metrics: Arc<dyn Fn() -> String + Send + Sync>,
}

/// Builds the operator router: liveness, readiness, metrics, version.
pub fn admin_router<R>(state: Arc<RuntimeState>, render_metrics: R) -> Router
where
    R: Fn() -> String + Send + Sync + 'static,
{
    let state = AdminState {
        runtime: state,
        render_metrics: Arc::new(render_metrics),
    };
    Router::new()
        .route("/health/live", get(live))
        .route("/health/ready", get(ready))
        .route("/metrics", get(metrics))
        .route("/version", get(version))
        .with_state(Arc::new(state))
        .layer(axum::middleware::map_response(no_store))
}

/// This process's async runtime is scheduling tasks and the HTTP server can
/// answer. It consults nothing external, ever.
async fn live() -> Json<Liveness> {
    Json(Liveness {
        state: "live",
        role: ROLE,
    })
}

/// Route new work to me: every check must pass.
async fn ready(State(state): State<Arc<AdminState>>) -> (StatusCode, Json<Readiness>) {
    let checks = state.runtime.checks();
    let ready = checks.iter().all(|check| check.reason.is_none());
    let status = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (
        status,
        Json(Readiness {
            state: if ready { "ready" } else { "not_ready" },
            role: ROLE,
            checks,
        }),
    )
}

/// Prometheus pull. One route calling the renderer: no second HTTP server, no
/// push gateway.
async fn metrics(State(state): State<Arc<AdminState>>) -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, PROMETHEUS_CONTENT_TYPE)],
        (state.render_metrics)(),
    )
}

/// The build identity, kept on the admin plane so a fingerprint is not public.
async fn version() -> Json<Version> {
    Json(Version {
        service: SERVICE_NAME,
        role: ROLE,
        version: VERSION,
        git_sha: GIT_SHA,
        rust_version: RUST_VERSION,
    })
}

/// `Cache-Control: no-store` on every admin response, including the bare 404.
async fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// `GET /health/live`.
#[derive(serde::Serialize)]
struct Liveness {
    /// Always `live`. The property is `state`, not `status`: `status` is a
    /// banned property name.
    state: &'static str,
    /// The one deployable role of this binary.
    role: &'static str,
}

/// `GET /health/ready`.
#[derive(serde::Serialize)]
struct Readiness {
    /// `ready` | `not_ready`.
    state: &'static str,
    /// The one deployable role of this binary.
    role: &'static str,
    /// Name-sorted, never a map, so two consecutive bodies are byte-identical.
    checks: Vec<CheckReport>,
}

/// `GET /version`.
#[allow(
    clippy::struct_field_names,
    reason = "the member names are the operator-facing JSON shape, not a naming choice"
)]
#[derive(serde::Serialize)]
struct Version {
    /// The one wire identity of this bounded context.
    service: &'static str,
    /// The one deployable role of this binary.
    role: &'static str,
    /// The crate version.
    version: &'static str,
    /// The build's git commit, or `unknown` outside a container build.
    git_sha: &'static str,
    /// The declared toolchain.
    rust_version: &'static str,
}
