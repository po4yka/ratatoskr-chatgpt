# Import state

The durable states of one import run, from the first received byte to the result. The state survives a restart and never moves backwards.

## States

| State | Meaning | Next |
|---|---|---|
| `received` | the run exists, and the bytes stream to staging | `hashed`, `failed` |
| `hashed` | the digest and length are recorded | `stored`, `duplicate`, `failed` |
| `stored` | the raw bytes and the export row exist | `inspected`, `cancelled`, `failed` |
| `inspected`, `parsed` | the next stage of the import | the following stage, `cancelled`, `failed` |
| `reconciled` | the last stage before the result | `completed`, `partial`, `cancelled`, `failed` |
| `completed`, `partial`, `failed`, `duplicate`, `quarantined`, `cancelled` | terminal | none |

- The transition rules refuse a skipped stage and any move from a terminal state. `quarantined` is reserved for exclusion by a safety policy, and nothing sets it today. A [cancel](import-cancel.md) sets `cancelled`.
- A change is a guarded update: it names the state it expects. When two commands race, one succeeds. The other is refused as a conflict and changes nothing.
- The finish time is set only when the run enters a terminal state.
- A `duplicate` run names the existing export, and there is no second export row.
- The import worker writes its whole result in one transaction and moves the run from `stored` directly to `completed` or `partial`. It never writes `inspected`, `parsed` or `reconciled`. A crash before the commit leaves the run at `stored`.

Tests: `crates/chatgpt-archive/tests/import_state.rs`.

## Resuming an interrupted receipt

At start the service resumes the runs at `received` and `hashed`, oldest first, from their staging files. The client sends nothing again.

- `received`: the staging file is hashed again to reach `hashed`.
- `hashed`: the staging file must match the recorded digest and length. The bytes are then published, the export row is created, and the run is `stored`.
- When the staging file is missing or does not match, the run is `failed` and nothing is published.
- Resuming a run at a terminal state changes nothing.

Tests: `crates/chatgpt-archive/tests/receipt_receiver.rs`, `crates/chatgpt-archive/tests/receipt_repository_pg.rs`.

## An archive that is sent again

| State of the import that the archive has | A new operation |
|---|---|
| waiting or running | waits for that import |
| `completed` or `partial` | gets the result of that import; nothing is imported again |
| `failed`, `quarantined` or `cancelled` | gets a new run |

- The new run is a complete import: it uses the parser that the registry selects then, and its first attempt starts at once. The ended run and the reports of its operations stay as they are.
- Operations that wait for the same archive share one new run. An operation that is delivered twice counts once, and one that already has its result causes nothing.
- While an unfinished [privacy deletion](privacy-deletion.md) removes the archive, there is no new run and the operation is reported `failed`.
- A receipt without a Platform operation starts no new run.

Tests: `crates/chatgpt-archive/tests/import_again.rs`, `crates/chatgpt-archive/tests/import_state.rs`.

## Which content is current

Several archives can hold one conversation. The content that the provider changed last is the current one, by the `update_time` of the record. The rule is the same for an import, a [reparse](archive-reparse.md) and the content that a [privacy deletion](privacy-deletion.md) leaves.

- A conversation whose `update_time` is earlier than that of the current content is history. The archive is recorded as having shown it, with a snapshot of its version and a revision. The title, the project and the stored messages with their parents and parts stay as they are.
- The archives count in the order in which they were received. With equal times, or when one side has no readable time, the later one wins. The synthetic format has no time of a project, so this always holds for a project.
- Current content decides each message it holds: role, model, times, parent and parts become exactly its own. Changed parts are a new revision of the message, `messages.content_revision` names the one it shows, and the earlier ones stay as history. Messages that the current content does not hold stay.
- What only the older archive has still arrives: a conversation, a message, a file, and the bytes of a file that was only named. Such a message keeps its own parent.
- A file has no time of a change. Its name and media type follow the conversation that names it: older content fills only what is missing. After a privacy deletion only the conversations that stay name it, the last changed one first, and without one the file has no name.
- Equal content from another archive changes nothing: no part, no revision and no fact. The project list is not part of the content, so an archive that puts the conversation into another project moves it there.
- Knowledge gets a fact only when the current record changed. When an older archive adds a message, the conversation is announced again with its current title and that message.
- The operation ends with the result of its import in every case.
- An archive shows one version of a record. When it holds a conversation twice, the version is that of the later `update_time` with the messages that only the other copy has, and the other copy leaves no snapshot. When another parser reads the archive, its reading replaces the earlier one in the same way, and the winner among all archives is looked for again.
- The archive keeps no list of what was deleted. An archive that is sent after a privacy deletion and holds a deleted record brings it back.

Tests: `crates/chatgpt-archive/tests/newer_content.rs`, `crates/chatgpt-archive/tests/one_rule.rs`, `crates/chatgpt-archive/tests/cumulative_exports.rs`.

## Import worker

- The worker runs while the receipt is mounted. It looks for work every 250 ms and handles one run per pass. A run that was stored before a restart is picked up without a new upload.
- It verifies the raw blob, inspects it and selects a parser. One transaction writes the normalized rows, the completeness report, the final state, the [facts](archive-fact-projection.md) and the [operation report](platform-operation-report.md).
- The result comes only from what the parser observed. A run without a gap is `completed`, and a run with a gap is `partial`. The [completeness spec](archive-completeness-reporting.md) says what a gap is. Missing or malformed evidence never becomes a successful result.
- These failures are permanent and make the run `failed`: an unsafe or malformed archive, no parser or several parsers, a parser failure, and a raw blob that is missing or does not verify. Any other error, such as an unavailable store or database, leaves the run for a later pass.
- An attempt is counted in `import_runs.attempt_count` before it starts, so an archive that ends the process is counted too. The run then goes behind the others, and one bad archive does not stop the next. The first repetition can start at once. After that the wait starts at 5 seconds and doubles, up to 5 minutes. The number of attempts has no limit.
- An attempt that will be repeated logs one WARN with the run id and a class, such as `database_failed` or `blob_unavailable`.
- A permanent failure logs one WARN with the run id and the class `archive_invalid`, `parse_failed` or `reparse_conflict`. The line never holds an archive path, name or content.

Tests: `services/chatgpt-archive/tests/boot.rs`, `crates/chatgpt-archive/tests/contract_projection.rs`, `crates/chatgpt-archive/tests/chatgpt_export_import.rs`.
