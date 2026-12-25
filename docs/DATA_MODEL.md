# ChatGPT archive data model

## Owned schema: `chatgpt_archive.*`

`schema.sql` is the definition. Its tables, by purpose:

- identity and intake: `accounts`, `exports`, `import_runs`, `platform_operation_imports`,
  `operation_cancels`;
- the archive: `projects`, `conversations`, `messages`, `message_relations`, `content_parts`, `assets`;
- evidence and history: `raw_records`, `revisions`, `export_entity_observations`, `entity_versions`,
  `extracted_artifacts`, `completeness_reports`, `tombstones`;
- delivery: `outbox_events`, `announced_subjects`, `inbox`;
- operator work: `privacy_deletion_requests`, `privacy_deletion_items`, `privacy_deletion_audits`,
  `reparse_runs`, `parser_migration_reports`.

A Compliance adapter would add its cursors and encrypted credentials. No such table exists today.

## Constraints

Archive hash is immutable/idempotent. Provider IDs are scoped and stable when present; deterministic surrogate identities record derivation. Parent/revision graph integrity is validated without discarding orphans. Blob hashes are unique and owner-authorized. Completeness is evidence, not a boolean promise. Cross-schema writes/foreign keys are forbidden.
