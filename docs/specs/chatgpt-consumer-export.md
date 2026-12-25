# ChatGPT consumer export

How the official export of a ChatGPT account is read: parser `chatgpt-consumer-export` version `2026-12-25`, schema identifier `chatgpt-consumer-export`, acquisition mode `consumer_export`.

The shape comes from public descriptions, which [the workspace collects](https://github.com/po4yka/ratatoskr-workspace/blob/main/docs/plans/ai-archive-export-shapes.md). The fixtures are written by hand from them. No real export was read, so the first import of the owner is the proof. [Owner fixture discovery](owner-fixture-discovery.md) says how a difference becomes a fixture.

## Files

Every entry of the ZIP is known by its base name, so a folder above the files changes nothing.

| Entry | What happens |
|---|---|
| `conversations*.json`, numbered or not | An array of conversations |
| A name that starts with a file id | The bytes of a file, see [Files of a conversation](#files-of-a-conversation) |
| `conversation_asset_file_names.json` | The original names of files |
| `export_manifest.json` | The list of the parts, see below |
| Any other `.zip` | A part of the export, opened one level deep |
| `chat.html`, `group_chats.json`, `message_feedback.json`, `model_comparisons.json`, `shared_conversations.json`, `shopping.json`, `sora.json`, `user.json`, `user_settings.json` | Known and not projected |
| `._*` and `.DS_Store` | Ignored: macOS adds them when it packs a folder again |
| Any other file | Counted in `unknown_files` |

- An archive without an array of conversations, a manifest or a file with a file id is not this export. It fails for good, as `reparse_conflict`.
- An archive with files only is accepted. It completes the files that an earlier archive named.
- All opened archives together count against the limits of [intake](safe-archive-intake.md). An inner archive that breaks a rule for hostile input ends the whole import. An inner archive that is only damaged is counted in `unreadable_files`.
- An inner archive is copied to a file without a name in the staging folder of the BlobStore while it is read.
- `logical_files` of the manifest names the files of the export. A name that no opened archive holds is counted in `missing_parts`. `conversations.json` in the list also means its numbered files. Without a manifest a missing part does not show.
- Every uploaded ZIP is an import of its own, and rows merge by the provider id. `complete` speaks about the archive that was sent, never about the account.

An export with more than 10000 entries needs a higher `RATATOSKR__LIMITS__MAX_ARCHIVE_ENTRIES`. A public source reports outer archives over 4 GiB with damaged offsets. Such an archive is refused as unreadable, and its inner archives can be uploaded one by one.

## Memory

- An array is split at its elements without parsing it whole. One conversation is parsed, stored and dropped before the next one is read. Its fact is built alone too.
- A conversation larger than `RATATOSKR__LIMITS__MAX_RECORD_BYTES` is skipped without holding it and counted in `unreadable_records`.
- Measured with a generated archive on 2026-12-25, release build: an export of 452 MiB whose largest conversation has 65 MiB raised the peak resident memory of the process by 342 MiB in 119 s. The largest conversation decides the peak, about five times its size, and not the export. `import_memory.rs` fails when a smaller archive takes more than its bound.

## Conversations

A record that is no valid JSON, has no `id` or `conversation_id`, or that PostgreSQL refuses is counted in `unreadable_records`, and the next one is read. A damaged file ends there, and the next file is read. A failure of the disk or of the database is no property of the record, and the whole import is tried again.

- The tree comes from `parent` in `mapping`. Every branch is stored. `current_node`, which names the shown branch, is kept with the conversation, and the [read routes](read-routes.md) give it.
- A node without a message has no row. The messages below it hang from the nearest message above.
- Messages are stored parent first. Siblings follow their time, then their id.
- A parent that is not in the conversation, and a cycle, are counted in `unlinked_messages`. The message stays, without a parent.
- Two nodes with the same message id: the first one is stored, and the other is counted in `unknown_records`.
- A conversation without `mapping` is stored without messages and counted in `missing_trees`.
- A time that is no valid instant is left out and counted in `unreadable_times`.
- `\u0000` and a lone surrogate have no place in a PostgreSQL text. Each becomes U+FFFD and is counted in `replaced_characters`.
- A field in no list of the parser is kept with its value and counted in `unknown_records`. The keys of the `metadata` of a message are the exception: only `model_slug`, `attachments`, `citations` and `content_references` are read, and the others stay in the raw archive without a count.

A workspace merge repeats conversations under new ids. Both copies are stored, because the export says nothing that proves which one to drop. Both are announced, so the owner pays for the analysis of both.

## Content

| Content | Stored part |
|---|---|
| Text in `text` and `multimodal_text`, `code` that is an answer, the transcription of audio | `text` |
| An answer or `code` whose recipient is a tool | `tool_call` |
| `execution_output`, `tether_*`, and all text of the role `tool` | `tool_result` |
| `thoughts`, `reasoning_recap` | `thinking` |
| `user_editable_context` | `context`: standing instructions that repeat in every conversation |
| `image_asset_pointer` | `image` |
| Another `*_asset_pointer` | `file` |
| Anything else | `unknown`, counted in `unknown_records`; `tool_result` or `tool_call` when a tool or a call holds it |

Only `text` and the text of the files that the person attached leave the archive. [The facts](archive-fact-projection.md#attachments) name every other part by its kind and size.

## Files of a conversation

- A file id is `file-` or `file_` and at least 16 letters or digits. Messages name it in `attachments` or in a pointer such as `file-service://` or `sediment://`, at any depth.
- One row in `assets` stands for one file id of the account: the kind (`uploaded_file`, `generated_image`, `generated_file` or `unknown`), the original name, the media type that the export states, and the bytes as a `BlobRef`. A file that no message names is stored too.
- The bytes are never rendered, and only a file that is plain text is [read](archive-fact-projection.md#attachments). Their `BlobRef` always has the media type `application/octet-stream`.
- A file without bytes in the archive is counted in `missing_files`. Two entries with one id and different content are counted in `ambiguous_files`, and neither is stored.
- A later archive fills bytes that were missing. It never replaces bytes that are stored. The observation of each export names the digest that it held, so a [deletion](privacy-deletion.md) can tell which export proves the bytes.

Projects and Canvas documents are not described publicly, so nothing is read for them. `gizmo_id` is kept with the conversation.

Tests: `crates/chatgpt-archive/tests/chatgpt_export_import.rs`, `crates/chatgpt-archive/tests/import_memory.rs`, the unit tests in `crates/chatgpt-archive/src/chatgpt_export/`.
