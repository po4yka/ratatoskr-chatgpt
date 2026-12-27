//! The two serving planes: the operator listener and the optional receipt listener.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use ratatoskr_chatgpt_archive::admin::RuntimeState;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::{ServiceError, shutdown_signal};

/// The bound listeners with the routes that each of them serves.
///
/// The receipt plane is a second listener and never a second set of routes on the operator one
/// (XR-021 CONTRACTS.md R2-01).
#[derive(Debug)]
pub(crate) struct Planes {
    operator: (TcpListener, Router),
    receipt: Option<(TcpListener, Router)>,
}

impl Planes {
    /// Binds the operator plane and, when the receipt route is mounted, the receipt plane. Both
    /// addresses are bound before either plane serves.
    pub(crate) async fn bind(
        operator: (SocketAddr, Router),
        receipt: Option<(SocketAddr, Router)>,
    ) -> Result<Self, ServiceError> {
        let operator_listener = TcpListener::bind(operator.0)
            .await
            .map_err(ServiceError::Bind)?;
        let receipt = match receipt {
            Some((address, routes)) => Some((
                TcpListener::bind(address)
                    .await
                    .map_err(ServiceError::Bind)?,
                routes,
            )),
            None => None,
        };
        tracing::info!(
            address = %operator.0,
            receipt_address = receipt
                .as_ref()
                .and_then(|(listener, _)| listener.local_addr().ok())
                .map(|address| address.to_string()),
            "listening"
        );
        Ok(Self {
            operator: (operator_listener, operator.1),
            receipt,
        })
    }

    /// Serves both planes until a stop signal, and then until the requests in flight ended or
    /// `limit` passed. Readiness fails from the signal on.
    pub(crate) async fn serve(
        self,
        state: Arc<RuntimeState>,
        limit: Duration,
    ) -> Result<(), ServiceError> {
        let stop = CancellationToken::new();
        let receipt = self.receipt;
        let served = async {
            tokio::try_join!(serve(self.operator, stop.clone()), async {
                match receipt {
                    Some(plane) => serve(plane, stop.clone()).await,
                    None => Ok(()),
                }
            })
            .map(|((), ())| ())
        };
        tokio::pin!(served);
        tokio::select! {
            result = &mut served => return result,
            () = shutdown_signal() => {}
        }
        state.begin_draining();
        stop.cancel();
        tokio::time::timeout(limit, served)
            .await
            .map_err(|_| ServiceError::ListenerDrain)?
    }
}

async fn serve(
    (listener, app): (TcpListener, Router),
    stop: CancellationToken,
) -> Result<(), ServiceError> {
    // A route of the receipt plane answers only callers on this host, so it needs the peer.
    let app = app.into_make_service_with_connect_info::<SocketAddr>();
    axum::serve(listener, app)
        .with_graceful_shutdown(stop.cancelled_owned())
        .await
        .map_err(ServiceError::Serve)
}
