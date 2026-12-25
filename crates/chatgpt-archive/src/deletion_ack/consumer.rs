//! The consumer of the Edge-provisioned durable of acknowledgements.
//!
//! `ratatoskr-service-runtime` reads the durable, compares it with [`specification`] and applies
//! each message once. This module says what an acknowledgement means.

use std::time::Duration;

use ratatoskr_event_envelope::{EventEnvelope, EventPayload as _};
use ratatoskr_operation_contracts::KnowledgeDeletionAcknowledged;
use ratatoskr_service_runtime::{BoxError, ConsumerSpec, Handler, Incoming, Outcome};
use sqlx::PgTransaction;

use super::{AckApplication, acknowledge};

/// The events stream Edge provisions.
pub const EVENTS_STREAM: &str = "ratatoskr_events";

/// The Edge-provisioned durable of this service.
pub const DURABLE: &str = "ratatoskr_chatgpt_deletion_acks";

/// The only subject the durable is filtered to.
pub const FILTER_SUBJECT: &str = "evt.knowledge.deletion.acknowledged.v1";

/// The acknowledgement wait Edge provisions for the durable.
const ACK_WAIT: Duration = Duration::from_secs(30);

/// The only producer an acknowledgement may come from.
const KNOWLEDGE: &str = "ratatoskr-knowledge";

/// The durable as Edge provisions it.
#[must_use]
pub fn specification() -> ConsumerSpec {
    ConsumerSpec::new(EVENTS_STREAM, DURABLE, [FILTER_SUBJECT], ACK_WAIT)
}

/// Records an acknowledgement on the tombstone that it names.
///
/// A message that is not a valid acknowledgement from Knowledge cannot be attributed, so it is
/// rejected. One that names no tombstone of this service is skipped.
#[derive(Debug, Clone, Copy)]
pub struct AckHandler;

impl Handler for AckHandler {
    async fn handle(
        &self,
        transaction: &mut PgTransaction<'_>,
        message: &Incoming,
    ) -> Result<Outcome, BoxError> {
        let Some(acknowledgement) = decode(&message.payload) else {
            return Ok(Outcome::Rejected);
        };
        Ok(
            match acknowledge(&mut **transaction, &acknowledgement).await? {
                AckApplication::Applied | AckApplication::Refused => Outcome::Applied,
                AckApplication::Unmatched => Outcome::Skipped,
            },
        )
    }
}

fn decode(payload: &[u8]) -> Option<KnowledgeDeletionAcknowledged> {
    let envelope = EventEnvelope::from_json(payload).ok()?;
    if envelope.event_type.to_wire() != KnowledgeDeletionAcknowledged::EVENT_TYPE
        || envelope.producer.as_str() != KNOWLEDGE
    {
        return None;
    }
    envelope.payload_as().ok()
}
