# Parser version migration

The operator command that moves all archives of one tenant to a parser version. It is not a database migration.

```
parser-migrate --tenant <uuid> --parser <name>@<version> [--dry-run]
```

A wrong argument or configuration exits 2. A failure or a partial result exits 1.

## Plan

The plan lists every archive of the tenant exactly once, in the order of the archive id, whatever order the database returns. The totals are counted from the entries.

| Status | Meaning |
|---|---|
| `eligible` | reparse can run |
| `already_current` | the rows already come from the target parser |
| `unsupported` | the target parser does not match the archive or is not newer, or the archive was never imported |
| `raw_missing` | the raw bytes are absent or do not verify, or the store cannot be read |
| `privacy_blocked` | the tenant has an unfinished privacy deletion; this marks all its archives |
| `failed_inspection` | the archive does not pass inspection, or the target parser fails on it |

## Apply

- Each eligible archive goes through [reparse](archive-reparse.md) and ends as `applied`, `unchanged` or `failed`. The other archives keep their plan status.
- A failure of one archive does not stop the others and does not undo them. The result is then `partial`, and never a full success.
- The report is stored under the tenant and an operation id, and the same operation id returns the stored report. The command creates a new operation id for every run.

## Limits of the command

It changes only parser run records and normalized revisions in the one current schema. It creates no migration file, schema-version ledger, second schema, API version negotiation or new contract major. The database still starts only from `schema.sql`.

Tests: `crates/chatgpt-archive/tests/parser_migration.rs`, `services/chatgpt-archive/tests/parser_migrate_command.rs`.
