//! What every consumer of this service shares: the broker connection and the inbox.

use std::path::Path;

use ratatoskr_service_runtime::{Handler, Inbox, InboxProcessor, SchemaName, SchemaNameError};
use sqlx::PgPool;

use crate::receipt::outbox::connect_options;

/// Why the broker connection of the consumers could not be opened. The text holds a fixed class,
/// because the cause can name the endpoint or the path of the seed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ConnectError {
    /// The seed of the service identity could not be read.
    #[error("the nkey seed of the event bus cannot be read: {0}")]
    Seed(std::io::ErrorKind),
    /// The broker did not accept the connection.
    #[error("the event bus did not accept the connection: {0}")]
    Broker(async_nats::ConnectErrorKind),
}

/// Connects with the service identity and the inbox prefix that its broker permissions allow.
///
/// # Errors
///
/// [`ConnectError`] when the seed cannot be read or the broker does not accept the connection.
pub async fn connect(
    endpoint: &str,
    nkey_seed_path: &Path,
) -> Result<async_nats::Client, ConnectError> {
    let seed = tokio::fs::read_to_string(nkey_seed_path)
        .await
        .map_err(|error| ConnectError::Seed(error.kind()))?;
    connect_options(&seed)
        .connect(endpoint)
        .await
        .map_err(|error| ConnectError::Broker(error.kind()))
}

/// Applies each message of `durable` once, through the inbox of the service.
///
/// # Errors
///
/// [`SchemaNameError`] when the name of the schema is refused, which a test rules out.
pub fn processor<H: Handler>(
    pool: &PgPool,
    durable: &str,
    handler: H,
) -> Result<InboxProcessor<H>, SchemaNameError> {
    let inbox = Inbox::new(SchemaName::parse("chatgpt_archive")?);
    Ok(InboxProcessor::new(pool.clone(), inbox, durable, handler))
}
