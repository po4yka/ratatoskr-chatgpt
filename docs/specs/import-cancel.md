# Cancel of an import

How this service obeys `platform.operation.cancel_requested.v1`. The [contract](https://github.com/po4yka/ratatoskr-contracts/blob/main/docs/specs/operation-cancel.md) says when Platform sends the command.

## The rule

A cancelled import leaves the raw archive and nothing else. An import is one transaction, so none of its rows, facts or reports is visible before the end, and a cancel rolls all of them back. The bytes of files that it had stored are erased, except those that a row of another import names. The raw archive is evidence and goes only with a [privacy deletion](privacy-deletion.md).

## What happens

| When the cancel arrives | Effect |
|---|---|
| The import waits | The run becomes `cancelled` at once and the operation is reported |
| The import runs | It stops before the next conversation or file of the export, at the latest before it commits |
| The archive is still on its way here | The request is kept, and the import ends before it starts |
| The import has ended | Nothing changes. The reported result stands |
| The operation belongs to another user | Nothing changes. One WARN with the class `foreign_cancel` and without ids is logged |
| Another operation waits for the same import | Only the cancelled operation ends. The import goes on for the other one |

- The last look and the commit are one step for a cancel: one that comes after the look waits for the commit, and then the import has ended.
- The operation is reported `cancelled` once, with no result, no warning and no error. A repeated command changes nothing.
- The import of the synthetic format looks for a cancel only before it commits.
- A record that has started is finished first, so the size of a conversation sets the delay.
- While the raw archive is checked and inspected the import counts as waiting.
- When the process ends between the rollback and the erasure, [the daily pass](blob-storage.md#blobs-that-no-row-names) erases the stored bytes later.
- The same archive can be [sent again](import-state.md#an-archive-that-is-sent-again). An operation that waits for that new import can be cancelled like any other.

## The request

- `chatgpt_archive.operation_cancels` holds a request until it is applied. One that no operation of this service matches is removed by the first cancel that comes a day later: Platform sends every cancel to every service, and the command does not name the service.
- The owner in the envelope must be the Platform user of the account that holds the archive, from `RATATOSKR__RECEIPT__PLATFORM_ACCOUNTS`.
- A privacy deletion removes the requests for operations of the deleted exports. The deletion of a tenant also removes those that no operation matches, for each user that the announced-subject ledger names. For a tenant that never announced a subject they go after the day.

## The consumer

- It reads the durable `ratatoskr_chatgpt_operation_cancels` on the stream `ratatoskr_commands`, with the filter `cmd.platform.operation.cancel_requested.v1`, explicit acknowledgement and a wait of 30 seconds. Edge creates the durable, and this service only checks it.
- The request, the change of the run, the report and the inbox row commit together, before the message is acknowledged.
- A message that is no command envelope, has another type or producer, names no owner or has no valid payload is terminated.
- Until the durable exists the readiness check `ratatoskr_chatgpt_operation_cancels` fails, as [health-and-telemetry.md](health-and-telemetry.md) says.

Tests: `crates/chatgpt-archive/tests/operation_cancel.rs`, `crates/chatgpt-archive/tests/privacy_deletion_owner.rs`, `services/chatgpt-archive/tests/supervision.rs`.
