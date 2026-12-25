# Archive reparse

The operator command that reads a stored raw archive again with a newer parser. The archive then holds what a new import with that parser would leave: projects, conversations, files and the completeness report. It works for the [consumer export](chatgpt-consumer-export.md) and for the synthetic format.

```
reparse --tenant <uuid> --archive <uuid> --parser <name>@<version> [--dry-run]
```

The JSON report goes to stdout. A wrong argument or configuration exits 2. A failure exits 1 with `status` `failed` and `error_code` `operation_failed`.

## Conditions

- The archive belongs to the tenant, and the tenant has no unfinished [privacy deletion](privacy-deletion.md).
- An import of the archive ended as `completed` or `partial`.
- The raw bytes verify against their reference and pass [inspection](safe-archive-intake.md) under the current limits.
- The [registry](parser-registry.md) has that exact parser, and it accepts the acquisition mode and the structure. It has the name of the parser that read the archive last and a later version. The recorded version does not have to be registered any more.

When a condition fails, no parser runs and no row, revision, blob or event changes. The operator sees only the failure, because no report row is stored for it. Today each parser has one version, so no archive has a newer target yet.

## Dry run and apply

- Both follow one path: verify, inspect, find the parser, take the tenant lock, read and store. A dry run rolls its transaction back and erases the blobs that it stored, so rows, blobs, revisions, reports and events stay as they were. It takes as long as an apply, and an import of the same account waits meanwhile.
- The command always plans first, so an apply reads the archive twice.
- The consumer export is read one conversation at a time, as in an import.
- An apply is refused with a conflict when the archive shows something else than at the time of the plan. A reparse that fails erases the blobs that it stored.

## Report

- The report has the archive, the target parser, the raw digest, the changes, the warnings, the completeness and the event subjects. An apply directly after a dry run reports the same.
- A change names a `project`, a `conversation` with its project, or an `asset` as `added`, `changed`, `unchanged` or `proposed_removal`, compared with what this archive showed before.
- An event subject is `project:<id>` or `conversation:<id>` of a record that was added or changed. No fact is about a file.
- The completeness is that of the new reading: `complete` without a gap, else `structurally_partial`.

## Apply

- One transaction writes the reprocessing run, an import run with the new parser, its completeness report, the changed records and the [facts](archive-fact-projection.md), with the functions of the import. A record that the database refuses is counted, as in an import.
- A record with the content that this archive showed before keeps its row and its parser stamp, also when another archive changed the row since. A conversation gets the project that the earlier parser did not find.
- A conversation whose current content the provider changed later, as the new reading has it, shows that content, and the new reading is kept as history ([which content is current](import-state.md#which-content-is-current)). The report still names it `changed`. A message that only this archive has is corrected.
- A file keeps its stored bytes when the newer reading has none.
- The command answers with the first report when the archive was already read with this parser by a reparse. It then adds no revision, asset, report or event.
- When nothing changed, the run is recorded as `unchanged` with the new parser, and no fact about a record is sent. The `archive.imported` fact is sent again only with a changed record, or when the completeness report changed.

## Missing records

A record that the newer parser does not return stays. The report lists it as `proposed_removal` with the warning `coverage_omission`, and the completeness report has a gap of that kind. A message that is not returned stays in the version of its conversation, and the same warning names the conversation. Reparse deletes nothing and sends no tombstone: only a privacy deletion erases.

Tests: `crates/chatgpt-archive/tests/reparse.rs`, `crates/chatgpt-archive/tests/reparse_everything.rs`, `crates/chatgpt-archive/tests/one_rule.rs`, `services/chatgpt-archive/tests/reparse_command.rs`.
