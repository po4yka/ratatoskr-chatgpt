# Archive reparse

The operator command that reads a stored raw archive again with a newer parser.

```
reparse --tenant <uuid> --archive <uuid> --parser <name>@<version> [--dry-run]
```

The JSON report goes to stdout. A wrong argument or configuration exits 2. A failure exits 1 with `status` `failed` and `error_code` `operation_failed`.

## Conditions

- The archive belongs to the tenant, and the tenant has no unfinished [privacy deletion](privacy-deletion.md).
- The raw bytes verify against their reference and pass [inspection](safe-archive-intake.md) under the current limits.
- The [registry](parser-registry.md) has that exact parser, it accepts the acquisition mode and the structure, and it is newer than the parser of the current rows.

When a condition fails, no parser runs and no row, revision, blob or event changes. The operator sees only the failure, because no report row is stored for it. Today each parser has one version, so no archive has a newer target yet. The [consumer export](chatgpt-consumer-export.md) has no reparse yet.

## Report

- A dry run and an apply share one code path, and the dry run stops before it writes rows. An apply directly after a dry run, over the same raw digest, parsers and rows, reports the same result.
- The report has the archive, the target parser, the raw digest, the changes, the warnings, the completeness and the subjects of the events. A change is `added`, `changed`, `unchanged` or `proposed_removal`.
- The changes and the event subjects cover conversations only. An apply can also queue the archive and project facts of the [fact projection](archive-fact-projection.md). The completeness is always `structurally_partial`.
- A dry run writes no row, revision, report or event. When the archive has an `assets.json`, the parser stores the extracted entries in the BlobStore, also in a dry run.

## Apply

- Before it writes, the apply checks that the raw digest, the registered parsers and the stored rows are still those of the plan. Otherwise it stops with a conflict.
- New rows and revisions, stamped with the parser, are written only where the content changed.
- Applying the same plan again returns the stored report. It adds no revision, asset, report or event. A second run of the command fails instead and changes nothing, because the target parser is no longer newer.
- When nothing changed, the run is still recorded with the new parser, and no fact is sent.

## Missing records

A conversation that the newer parser does not return stays. The report lists it as `proposed_removal` with the warning `coverage_omission`. Reparse deletes nothing and sends no tombstone: only a privacy deletion erases.

Tests: `crates/chatgpt-archive/tests/reparse.rs`, `services/chatgpt-archive/tests/reparse_command.rs`.
