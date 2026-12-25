# Archive schema

The PostgreSQL schema `chatgpt_archive`, which only this service writes.

## Definition and application

- One file, `schema.sql` at the repository root, defines the schema. It is built into the binary.
- The service applies it at start, in one transaction under an advisory lock, so that two starters cannot mix. A second application succeeds and changes nothing.
- A repeated application waits for no writer. The operator commands apply the schema while the service imports, so an index is created only after a look at the catalogue: `CREATE INDEX IF NOT EXISTS` would lock its table even when the index is there.
- No other Ratatoskr service uses that lock key, and the application never waits for a key of another service.
- A schema change edits `schema.sql` in place. There is no migration file, migration runner or version negotiation.
- Every column stands in its `CREATE TABLE`. There is no `ALTER TABLE ... ADD COLUMN`, so a repeated application prints no `already exists` notice for a column.
- Every table has a primary key. Foreign keys stay inside the schema.

## Tables

| Group | Tables |
|---|---|
| Receipt | `accounts`, `exports`, `import_runs`, `platform_operation_imports`, `operation_cancels` |
| Normalized | `projects`, `conversations`, `messages`, `message_relations`, `content_parts`, `assets`, `revisions` |
| Evidence | `raw_records`, `extracted_artifacts`, `export_entity_observations`, `entity_versions`, `completeness_reports` |
| Delivery | `outbox_events`, `inbox`, `announced_subjects`, `tombstones` |
| Operator work | `privacy_deletion_requests`, `privacy_deletion_items`, `privacy_deletion_audits`, `reparse_runs`, `parser_migration_reports` |
| Blob store | `database_origin`: when the database was created and when its blobs were last [swept](blob-storage.md#blobs-that-no-row-names) |

No code writes `raw_records`, `message_relations` or `tombstones` yet.

`inbox` is the table of `ratatoskr-service-runtime`, copied without a change. The outbox is this service's own.

## Rules that the schema enforces

- An export has an account that is never null, a known acquisition mode, the blob reference of the original, a SHA-256 digest that is unique within the account, the byte length, and separate receive and import-start times. Two accounts can hold the same digest.
- An import run admits exactly the states of [import-state.md](import-state.md). It can exist before its export row, gets its digest and length at `hashed`, and needs no parser version before parsing. It counts its attempts and holds the time of the next one.
- A file id names one asset of an account.
- `outbox_events.event_type` is a closed list: the operation report, the eight `ai_archive.*` facts and the stream erasure command.
- Deletion, reparse and parser migration rows carry a tenant and correlation ids, unique keys against repeated work and closed status values.

## Announced-subject ledger

`announced_subjects` records which owner each fact named, so that a [deletion](privacy-deletion.md) can address the right one.

- Columns: `subject_kind` (`archive`, `conversation` or `project`), `subject_id`, `ai_archive_id`, `owner_ref` (`user:<uuid>`), `account_id` and `announced_at`. The primary key is `(subject_kind, subject_id, owner_ref)`.
- A row is written in the transaction that queues the fact. An account without an owner mapping queues no fact and gets no row.
- There is no foreign key to `exports`, so the rows survive the deletion of the export.

## Retained audit

After a deletion only these stay: internal request and subject ids, the scope, the parser identity where it applies, category counts, times, correlation ids, the outcome, non-sensitive error codes, and the `BlobRef` of a content-free evidence document. Message text, titles, file names, raw payloads, external account references, source digests and source blob references are never kept.

Tests: `crates/chatgpt-archive/tests/persistence_schema.rs`, `crates/chatgpt-archive/tests/messaging_tables.rs`, `crates/chatgpt-archive/tests/announced_subjects.rs`.
