# Privacy deletion

How a tenant's archive, conversation or whole account is erased: from the rows, from the stored bytes, and from the copies that other services received. It is the only workflow that erases evidence on request.

```
privacy-delete plan    --tenant <uuid> --request <uuid> (--archive <uuid> | --conversation <uuid> | --all)
privacy-delete execute --tenant <uuid> --request <uuid> --confirm
```

A wrong argument or configuration exits 2, and a failure exits 1.

## Scope

- A deletion always names a tenant and has exactly one scope: archive, conversation or tenant.
- An unknown id and an id of another tenant give the same `not_found` answer. No request is created and nothing changes.
- **Archive** removes the raw export and all data that no other retained export evidences.
- **Conversation** removes every raw or derived copy that contains the conversation, so every archive with it goes. Other records that lose their last raw evidence go too.
- **Tenant** removes all evidence of the tenant.
- No scope removes a record of another tenant, or a blob that a retained row still references. The digest decides, so the raw archive of one export stays when it was also a file in another.
- A request id that is used again with another tenant or scope is a conflict. The same tenant and scope return the stored plan while the rows of the scope exist. After step 1 of the [execution](#execution) `plan` answers `not_found`, and `execute` still works.

Tests: `crates/chatgpt-archive/tests/privacy_deletion_owner.rs`, `services/chatgpt-archive/tests/privacy_delete_command.rs`.

## Plan

Before anything is erased, a deterministic inventory is stored. It lists every affected raw archive, artifact blob, import run, completeness report, raw record, project, conversation, message, relation, content part, asset, revision, outbox row, tombstone subject and shared blob.

- An item has a category, an opaque id and an action: `erase`, `remove`, `retain_shared`, `retain_evidenced` or `emit_tombstone`. It never holds message text, a title, a file name, a raw payload or an external account reference.
- The total of a category equals its number of items. No row or blob in the scope is missing from the inventory.

Tests: `crates/chatgpt-archive/tests/privacy_deletion.rs`, `crates/chatgpt-archive/tests/privacy_deletion_closure.rs`.

## Execution

First a content-free evidence document with the request id, the scope and the totals is stored as a blob. The tombstones and the audit refer to it.

| Step | What commits | Status after |
|---|---|---|
| 1. Rows | one transaction under the tenant lock: the rows of the scope go, retained records are repaired, tombstones and erasure commands are queued, the time of removal is set | `purging` |
| 2. Bytes | one transaction per blob: check the references again, then erase the blob or keep it as `retain_shared` | `purging` |
| 3. Completion | one transaction: the content-free audit is written and the items are dropped | `completed` |

- A failed step commits nothing. A failure in step 1 leaves the request `planned`, and a later failure leaves it `purging`. Running the command again continues from there, also after a crash.
- At no commit does a row reference a missing blob. Every blob that is still to be erased is listed in a durable item.
- The request completes only when every blob that nothing else references is absent, and every shared blob is reachable from a remaining row.
- The category counts of the audit equal the executed inventory. The [schema spec](archive-schema.md) lists what the audit may hold.
- Running a completed request again returns the stored report and adds no audit, outbox or evidence row.

Tests: `crates/chatgpt-archive/tests/privacy_deletion_resume.rs`, `crates/chatgpt-archive/tests/privacy_deletion_closure.rs`.

A blob that an import had failed to erase before is in no inventory. [The daily pass](blob-storage.md#blobs-that-no-row-names) erases it.

## References to deleted exports

- The `platform_operation_imports` and `reparse_runs` rows of a deleted export go with it, and so do the [cancels](import-cancel.md) of its operations.
- A retained project, conversation or asset whose first-seen or observed export is deleted then names the earliest retained export that observed it, or NULL. A deleted last-seen export is replaced by the latest retained one.
- A retained asset loses its bytes when no retained export held them. An export that only names a file is no evidence for its bytes.
- A test fails when a foreign key into a deleted table neither cascades nor is handled here.

## Blob lock

- The eraser holds the lock of the digest while it checks the references again and erases the bytes.
- Code that registers a blob takes the same lock before its first referencing row and checks that the blob is there. If it is gone, the code stores it again from the bytes it still holds. Without such bytes it fails with a retryable error and registers nothing.
- A streamed import registers more blobs in one transaction than the lock table of PostgreSQL can hold. It shares one erasure gate instead of the digest locks, before it stores the first blob. The eraser takes the gate alone, after the tenant lock and before the digest lock, so an erasure waits for a running import.
- So an import of identical bytes waits for the eraser and stores the blob again. When the import commits first, the eraser finds its reference and keeps the blob.

Tests: `crates/chatgpt-archive/tests/privacy_deletion_closure.rs`, `crates/chatgpt-archive/tests/privacy_deletion_resume.rs`, `crates/chatgpt-archive/tests/chatgpt_export_import.rs`.

## Records that survive

A project or conversation that a retained export also holds stays, with only the content that retained exports presented. This covers its row, its content-part and revision history, its version snapshots and its announced fact.

- When it held a version that only deleted exports presented, also one that is left only in its revision history, step 1 rebuilds it: a project from the retained version that arrived last, a conversation from the retained versions with the [rule of the import](import-state.md#which-content-is-current), so the one that the provider changed last is current. Text that only a deleted export held is gone.
- When the last fact about it names a deleted archive, an `updated` fact follows the tombstone. It is stamped at least 1 ms later and names the earliest retained export that presented the content the record holds now. It goes to the owner in the ledger row of that retained archive. A record whose last fact names a retained archive is left alone when that fact still says what the record says. An older archive that added a message to a conversation announced content of another archive, so when that fact holds something that is gone, all facts of the conversation leave the outbox and the stream, and the `updated` fact replaces them. Of a conversation that was rebuilt, or that names a file of a deleted export, each earlier fact that says something else than the record leaves the outbox and the stream too.
- A file that a deleted export named gets the name and the media type of the conversations that stay, or none.
- The tombstone and this repair commit together. The `ai_archive.archive.imported.v1` rows of the deleted exports leave the outbox.
- When every export of the account is deleted, no record is announced again and no version snapshot remains.

Tests: `crates/chatgpt-archive/tests/privacy_deletion_survivors.rs`, `crates/chatgpt-archive/tests/privacy_deletion_survivor_content.rs`, `crates/chatgpt-archive/tests/one_rule.rs`.

## Tombstones

- Each deleted archive, conversation and project gets one `ai_archive.subject.tombstoned.v1` per distinct owner that the [announced-subject ledger](archive-schema.md) holds for it. It has the reason `user_requested` and is addressed to that owner.
- The owner is read from `announced_subjects` in step 1. It never comes from the current `RATATOSKR__RECEIPT__PLATFORM_ACCOUNTS` mapping or from old envelopes, so a changed mapping does not misdirect a tombstone.
- A subject without a ledger row was never announced. It gets no tombstone, and that is neither a gap nor a failure.
- The ledger rows of a tombstoned subject are deleted in the same transaction. The rows of other subjects stay.
- No deletion removes a tombstone whose `acknowledged_at` is null, published or not. A tenant deletion can remove an acknowledged one with the other rows.

Tests: `crates/chatgpt-archive/tests/privacy_deletion_tombstones.rs`, `crates/chatgpt-archive/tests/privacy_deletion_owner.rs`.

## Stream erasure

Published facts also exist in the event stream, which only Edge can change. The deletion asks Edge to erase them.

- Each removed outbox row of `ai_archive.archive.imported` or of an `added` or `updated` conversation, project or artifact fact gives its `published_stream_seqs`, read in the statement that deletes the row. Superseded `updated` rows count too.
- The same transaction queues `platform.stream_erasure.requested.v1`: one command per owner with at most 500 sequences, ascending, and more commands when there are more sequences.
- The command is a complete `CommandEnvelope` from the producer `ratatoskr-chatgpt`. Its `aggregate_id` is `privacy_request:<request id>`, and its `tenant_id` equals the payload `owner`.
- Tombstones, operation reports and unpublished facts give no sequence. Without a sequence there is no command.
- When the pump is publishing a row, the deletion waits for it and then sees the recorded sequence.
- A later deletion keeps a command that is not published yet.

Tests: `crates/chatgpt-archive/tests/stream_erasure_request.rs`, `crates/chatgpt-archive/tests/stream_erasure_in_flight.rs`.
