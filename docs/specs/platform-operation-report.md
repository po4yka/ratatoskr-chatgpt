# Platform operation report

The one event that tells Platform how an uploaded ChatGPT archive ended.

- The document is `platform.operation.reported.v1` from the producer `ratatoskr-chatgpt`. It goes out only on `evt.ai-archive.chatgpt.operation.reported.v1`.
- Only an operation that arrived with complete claims through the [Platform receipt](archive-receipt.md) gets a report. A request without them is refused before any account lookup, storage or report.
- A report is queued only when the durable import result exists or the operation was cancelled. Raw storage alone queues nothing.
- Every bound operation gets exactly one report, also when its bytes are a duplicate: the report then carries the existing result. The deduplication key is `platform.operation.reported.v1:<operation id>`.
- The outbox row is marked published only after the broker acknowledges it, as [archive-event-delivery.md](archive-event-delivery.md) says.

## Status

| Import result | Status | Warnings | Error |
|---|---|---|---|
| complete, every fact queued | `succeeded` | none | none |
| not complete | `partially_succeeded` | exactly one `ai_archive.import.incomplete` | none |
| a fact is over the event size limit | `partially_succeeded`, also for a complete import | `ai_archive.facts.too_large` in addition | none |
| some text of an attachment is over the size limit | the one without this warning | `ai_archive.attachments.too_large` in addition | none |
| failed | `failed` | none | `chatgpt.archive.invalid`, not retryable, "The ChatGPT archive could not be imported." |
| [cancelled](import-cancel.md) | `cancelled` | none | none |

- `ai_archive.facts.too_large` reads "Some conversations are too large to add to the library." It gives no count and no path.
- `ai_archive.attachments.too_large` reads "Some attachments are too large to add to the library in full." It gives no count and no path either.
- A successful report carries the result kind `ai_archive.import` with the archive id, the provider `chatgpt`, the completeness and the counts of conversations, messages, assets, gaps and warnings.
- Every report passes `OperationReported::validate` of the contract crate.

Tests: `crates/chatgpt-archive/tests/contract_projection.rs`, `services/chatgpt-archive/tests/boot.rs`.
