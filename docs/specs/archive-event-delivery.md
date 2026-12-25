# Archive event delivery

How one publisher (the pump) sends the outbox to NATS JetStream, and how a deletion tombstone is sent again until Knowledge acknowledges it.

## Connection

- The pump runs a pass every 2 seconds and takes at most 32 rows in id order.
- It opens one connection on first need and keeps it. It opens another only after the client reports the connection closed. A pass without a pending row makes no network call and succeeds also when the broker is down.
- Every NATS connection of the service authenticates with the NKey seed and sets the inbox prefix `_INBOX_chatgpt`, because the broker lets this identity subscribe only to `_INBOX_chatgpt.>`. `deploy/nats/identity.conf` holds a copy of its permissions.
- The JetStream request timeout is 5 seconds.

Tests: `crates/chatgpt-archive/tests/inbox_prefix.rs`, `crates/chatgpt-archive/tests/contract_projection.rs`.

## Publishing a row

| Event type | Subject |
|---|---|
| `platform.operation.reported.v1` | `evt.ai-archive.chatgpt.operation.reported.v1` |
| the eight `ai_archive.*` types | `evt.` and the event type, such as `evt.ai_archive.subject.tombstoned.v1` |
| `platform.stream_erasure.requested.v1` | `cmd.platform.stream_erasure.requested.v1` |

- The stored bytes go out unchanged, from the producer `ratatoskr-chatgpt`. `Nats-Msg-Id` is the `event_id` of the envelope, or the `command_id` of the command.
- The first publication of a row is one transaction: lock the row with `FOR UPDATE SKIP LOCKED`, publish, mark, commit. A row that is gone or locked is skipped, and nothing is published for it.
- `published_at` is set only after the broker acknowledges.
- `published_stream_seqs` holds the stream sequence of every acknowledgement of the row, ascending and without duplicates.
- The mark must change exactly one row. Otherwise the pass returns `MarkLost` and `chatgpt_archive_outbox_mark_lost_total` grows.
- When the commit fails after an acknowledgement, the pump remembers the sequence and adds it at the next successful mark of that row. If the row of a content-bearing fact is gone by then, the next pass queues one stream erasure command for the remembered sequences, once.

Tests: `crates/chatgpt-archive/tests/stream_sequence.rs`, `crates/chatgpt-archive/tests/stream_erasure_in_flight.rs`.

## Failures

| Cause | Effect |
|---|---|
| the body is over the broker's `max_payload` minus 1 KiB | the row is undeliverable with `last_error = 'payload_too_large'` and is skipped from then on; the pass succeeds and the service stays ready |
| the broker refuses or does not answer | the row stays pending with a growing delay of up to 300 seconds, and the check `outbox` fails until a later pass publishes, also while the row only waits; the row never becomes undeliverable |
| an event type outside the closed list, or an envelope that does not decode | the row stays unpublished, the pump stops and starts again after a growing delay of up to 30 seconds; the service goes on and is not ready until the row is repaired |

Tests: `crates/chatgpt-archive/tests/contract_projection.rs`, `services/chatgpt-archive/tests/supervision.rs`.

## Sending a tombstone again

- When a tombstone is published, `next_resend_at` is set to `RATATOSKR__TOMBSTONE__RESEND_AFTER_SECONDS` from now.
- A published tombstone without `acknowledged_at` whose time has passed goes out again with the same bytes and the same `Nats-Msg-Id`. Its `resend_count` grows by one. The wait doubles with every resend, starting at two intervals after the first one, and never exceeds `RATATOSKR__TOMBSTONE__RESEND_CAP_SECONDS`.
- A failed resend leaves the row, uses the delay for failures and is not counted.
- Only `acknowledged_at` ends the resending.

Tests: `crates/chatgpt-archive/tests/tombstone_resend.rs`.

## Acknowledgements

- The service reads `evt.knowledge.deletion.acknowledged.v1` through the durable consumer `ratatoskr_chatgpt_deletion_acks` on the stream `ratatoskr_events`. Edge creates that consumer. This service only compares it with its specification, again after a growing delay of up to 30 seconds while it is absent or different, and is not ready until it is right.
- An acknowledgement matches a row by the event id of the tombstone and the owner. An `applied` one sets `acknowledged_at`.
- A `refused` one also ends the resending. It logs an ERROR and increases `chatgpt_archive_tombstone_refused_total`.
- An unknown event id or another owner's row changes nothing, and the message is acknowledged to the broker. A message of another type or producer is terminated. After a database failure the message comes again after 2 seconds.
- Each message is applied in one transaction with its row in `inbox`, whose `outcome` is `applied` (also for a refusal), `skipped` or `rejected`. The same message that comes twice changes nothing. Inbox rows are deleted after 8 days.
- When Knowledge is down the service stays ready. The gauges `chatgpt_archive_unacknowledged_tombstones` and `chatgpt_archive_oldest_unacknowledged_tombstone_age_seconds` grow.

Tests: `crates/chatgpt-archive/tests/deletion_ack_consumer.rs`, `crates/chatgpt-archive/tests/tombstone_ack.rs`, `crates/chatgpt-archive/tests/tombstone_gauges.rs`, `services/chatgpt-archive/tests/deletion_acks.rs`.
