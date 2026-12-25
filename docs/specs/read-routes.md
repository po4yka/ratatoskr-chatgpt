# Read routes

What a user can read from their archive. The receipt listener serves the routes under `/v1/chatgpt` for Platform's Edge, which proxies the path unchanged. The route in Edge belongs to `ratatoskr-platform`. The names and rules are those of the same routes of `ratatoskr-claude`, and [Differences](#differences-from-ratatoskr-claude) lists what is not equal.

| Route | Answer | Example |
|---|---|---|
| `GET /v1/chatgpt/conversations` | Conversations, newest first. `project_id` narrows the list | [conversations](../examples/read-routes/conversations.json) |
| `GET /v1/chatgpt/conversations/{source_id}` | One conversation | [conversation](../examples/read-routes/conversation.json) |
| `GET /v1/chatgpt/conversations/{source_id}/messages` | Its messages, each after its parent | [messages](../examples/read-routes/messages.json) |
| `GET /v1/chatgpt/conversations/{source_id}/messages/{message_id}/parts/{index}` | One part of a message, with its text in pages | [message-part](../examples/read-routes/message-part.json) |
| `GET /v1/chatgpt/projects` | Projects, the newest in the archive first | [projects](../examples/read-routes/projects.json) |
| `GET /v1/chatgpt/projects/{source_id}` | One project, with its instructions in pages | [project](../examples/read-routes/project.json) |
| `GET /v1/chatgpt/imports` | Imports, the archive that arrived last first | [imports](../examples/read-routes/imports.json) |
| `GET /v1/chatgpt/imports/{import_id}` | One import with its completeness | [import](../examples/read-routes/import.json) |

Each example is the answer of the real handler to a synthetic export. The test gives identities, times of the import and cursors a steady spelling, and it fails when an example differs. `UPDATE_EXAMPLES=1 cargo test --locked -p ratatoskr-chatgpt-archive --test read_routes` writes them again.

## Rules for every route

- `x-ratatoskr-user-id` names the user. A missing, repeated or malformed header is `401`, and so is a request with an `Authorization` header. The listener is loopback only and trusts the header.
- A user without an archive account gets empty lists. An object of another user and a missing one give the same `404`.
- An unknown or repeated parameter, a value outside its rule and a cursor that does not decode are `400`.
- Every answer has `Cache-Control: no-store`. No answer is larger than 256 KiB.
- A time is a contract `WireTimestamp`. A field without a value is `null`, never absent.
- Every text is plain text of the source and can contain markup. A client escapes it before it shows it.
- A title, a name or a description that takes more than 1000 bytes in JSON is cut there and ends with `…`. The raw archive has the whole one.
- No answer holds a local path, a blob reference, a digest or an error text of the database.

## Lists

- A list is `{"items": [...], "next_cursor": "..."}`. `next_cursor` is `null` on the last page. `limit` is 1 to 100, default 25. `cursor` is opaque and belongs to the list that returned it.
- A cursor names the place and the identity of the last row. In the lists of conversations, projects and imports a place never changes, so a full walk visits each row once, also while an import writes. A row that arrives during the walk appears only if its place is still ahead.
- A conversation has its place by `created_at` as its first import read it, and by the time of that import when the export gives none. A later export can correct `created_at`; the place stays.
- In a list of messages a later export can put a new branch between older messages. When the message of a cursor has another place now, or a privacy deletion removed it, the cursor is `400`, and the client starts the walk again.
- A page costs at most four queries, whatever its size. Each list starts from an index on its owner and its order.

## Long texts

- A document with a long text has the text or its first page and a `next_cursor`. The same route with `cursor` gives the next page, until `next_cursor` is `null`. The other fields repeat.
- The `next_cursor` of a part in a list of messages goes to the route of that part.
- A cursor belongs to the text that it was made from. When the text changed since, it is `400`, and the client reads from the start.

## Conversations and messages

- `source_id` is the `ai_conversation_id` of the published facts. Knowledge finds the analysis with it, in the family `ai_archive_conversation`.
- `project_id` is the `source_id` of the project, or `null`.
- `parent_message_id` makes the branches: messages with the same parent are alternatives. `current_message_id` is the last message of the branch that ChatGPT showed, so its parents up to the start are the visible conversation. It is `null` when the export names no message there.
- `role` is `user`, `assistant`, `system`, `tool`, `internal` or `unknown`.
- A page of messages ends early when it is full, so it can have fewer messages than `limit` and still have a `next_cursor`. Each part brings about 8 KiB of its text at most.
- `part_count` is the number of parts that the message shows now; earlier revisions are not listed. When a single message fills a page, `parts` has only the first ones, and the route of a part gives each of the others by its `index`.
- `kind` of a part is `text`, `thinking`, `tool_call`, `tool_result`, `context`, `image`, `file`, `attachment` or `unknown`, as [the parser](chatgpt-consumer-export.md#content) decides it. `context` is the standing instructions that repeat in every conversation.
- An `attachment` is a file that the user added. It stands after the content of the message, and its text is the description that the export gives, not the bytes. An uploaded image can appear twice: as the `image` in the content and as its `attachment`.
- `name` is the file of an `attachment`, the tool that a `tool_call` goes to or the tool that wrote a `tool_result`.
- `format` is `plain` when the export holds a text. Everything else is `json`: `text` is the value as the provider wrote it, and it parses once it is read to its end.

## Projects

- `source_id` is the `ai_project_id` of the published facts, in the family `ai_archive_project`.
- `first_seen_at` is the time of the first import. `instructions` is `null` when the project has none.
- The publicly described consumer export has no list of projects, so the lists of a real account stay empty until a parser reads one.

## Imports

- `archive_id` is the `ai_archive_id` of the published facts.
- `state` is `pending` until the import ended, then `completed`, `partial`, `failed`, `quarantined` or `cancelled`. An import is one transaction, so no step between is visible.
- An archive that is [imported again](import-state.md) or read again by a later parser has one entry for each run, with the same `archive_id` and `received_at`.
- An upload that was refused, and a repeated upload of an archive that is already here, are no imports of their own.
- `completeness` is `null` until there is a [report](archive-completeness-reporting.md). `counts` has every number of the report, and `warnings` the kinds of its gaps.

## Differences from ratatoskr-claude

- There are no routes for Artifacts. ChatGPT has no such object: a generated file is a part of a message, and a Canvas document is the content of a tool call.
- A conversation and a project have no `upstream_state`, because this archive keeps no such state.
- A conversation has `current_message_id`. A project has no `document_count`, and a report no `unconfirmed_part_names`: the count `missing_parts` says how many files of the export are not here.

## Refusals

| Status | Code |
|---|---|
| `400` | `chatgpt.request.invalid` |
| `401` | `chatgpt.auth.unauthenticated` |
| `404` | `chatgpt.conversation.not_found`, `chatgpt.message_part.not_found`, `chatgpt.project.not_found`, `chatgpt.import.not_found`, `chatgpt.route.not_found` |
| `405` | `chatgpt.request.method_not_allowed` |
| `503` | `chatgpt.archive.unavailable`, retryable |

Tests: `crates/chatgpt-archive/tests/read_routes.rs`, `services/chatgpt-archive/tests/boot.rs`.
