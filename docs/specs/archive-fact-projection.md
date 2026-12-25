# Archive fact projection

Which `ai_archive.*` facts an import or a reparse announces to Knowledge. [archive-event-delivery.md](archive-event-delivery.md) covers how they reach the broker.

## Order and content

The facts are built from the stored rows and queued in the transaction that writes those rows. The order is fixed:

1. `ai_archive.archive.imported.v1`,
2. one `ai_archive.project.added.v1` or `ai_archive.project.updated.v1` per changed project,
3. one `ai_archive.conversation.added.v1` or `ai_archive.conversation.updated.v1` per changed conversation.

- One conversation is read, announced and dropped before the next one.
- Only prose leaves the archive. Every part that is not `text` is a `withheld_part` with its stored kind as `source_kind` and its size as `byte_size`: images and files, the reasoning of the model, tool calls and tool output, the repeated instructions, and content that the parser does not know, because a new kind can be any of these.
- Every outbox row holds the complete `EventEnvelope`, never a bare payload.
- The digest of a conversation comes only from the contract function. A project or conversation that says what its last fact said sends nothing; the parser that read it does not count. A new title is a change, and so is an earlier content that comes back. The first announcement is `added`, and every later one is `updated`.
- A reparse that reads the same content queues nothing. A reparse with one changed conversation queues exactly one `conversation.updated`. It queues `archive.imported` only together with a changed record, or when the completeness report changed.
- The parser stamp of a fact is the parser that last changed the content. A newer parser that reads the same content does not make the record look new.
- A project without a title is announced with its provider id as title.
- A message with an internal or unknown role, or without a usable provider id, is left out of the conversation fact. Its children move to the nearest included ancestor, and the conversation carries the warning `ai_archive.message_role_unrepresentable` or `ai_archive.message_id_unrepresentable`. The rows keep the message.
- No import announces an artifact fact yet, although the subject and the event type exist.

## Owner

The owner of every fact is `user:<Platform user>` from `RATATOSKR__RECEIPT__PLATFORM_ACCOUNTS`. An account without a mapping announces no `ai_archive.*` fact, and its operation report still goes out.

## Size limit

A fact whose envelope is larger than `RATATOSKR__RECEIPT__MAX_EVENT_BYTES` is not queued. It is never cut or split. The service logs a WARN. For an import, the [operation report](platform-operation-report.md) of the same transaction is `partially_succeeded` with the warning `ai_archive.facts.too_large`, beside `ai_archive.import.incomplete` when the import has gaps too.

Tests: `crates/chatgpt-archive/tests/contract_projection.rs`, `crates/chatgpt-archive/tests/chatgpt_export_import.rs`, `crates/chatgpt-archive/tests/normalized_events.rs`, `crates/chatgpt-archive/tests/cumulative_exports.rs`, `crates/chatgpt-archive/tests/newer_content.rs`.
