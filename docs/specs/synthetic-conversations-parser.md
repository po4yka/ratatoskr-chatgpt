# Synthetic conversations parser

The parser of the synthetic export that this repository documents and tests with. It says nothing about real ChatGPT exports, which [another parser](chatgpt-consumer-export.md) reads.

- Schema: `chatgpt.synthetic.conversations-json`. Parser: `synthetic-conversations`, version `0.1.0`. Every result carries both.
- It accepts the acquisition mode `consumer_export` and needs the files `conversations.json` and `ratatoskr-synthetic-export.json` at the root of the archive. The second one is the marker of the synthetic schema, and its content is not read. The registry also selects it for files of these names in a folder, and the import then fails. It runs only after the [registry](parser-registry.md) selected it.

## Input

| File | Content |
|---|---|
| `conversations.json` | a root array. A conversation has `id`, optional `title`, optional numeric `create_time` and `update_time`, and `mapping`, whose nodes can carry a message |
| `projects.json`, optional | project id, title, description, instructions and system prompts, conversation ids, asset ids |
| `canvas.json`, optional | document id, project id, conversation id, ordered content |
| `assets.json`, optional | asset id, uploaded or generated, project and conversation ids, display name, archive path, media type, length, digest |

- A message has `id`, optional `parent`, `author.role`, optional times, optional `metadata.model_slug` and `content.parts`. The parent comes from the node or the message.
- Roles are system, user, assistant, tool and internal. Any other role is `unknown`, and its original value is kept.
- A part is text, a tool call, a tool result, an image or a file reference. Any other part is `unknown` and stays at its original position.

## Output

- The result holds conversations and messages with their external ids, parent ids, roles, times, model slug and ordered parts, and the [project, Canvas and asset evidence](archive-assets-project-evidence.md).
- The same bytes and parser version always give an equal result. There is no generated id and no clock value in it.
- An unknown field or part is kept with its original JSON value and a stable source path. It is never executed, rendered or fetched, and never counts as archived bytes. The import stores the number of unknown records. The values stay in the raw archive, where a later parser can read them.
- The parser does not check graph relations and writes no rows.

## Failures

- A malformed document, `assets.json` included, ends the run as `failed` with `chatgpt.archive.invalid`.
- A blob store failure while an entry is stored or a declared file is verified is not a failed import, an asset anomaly or a gap. The pass returns an error, the run keeps its state, no report is queued, and a later pass completes the import.

Tests: `crates/chatgpt-archive/tests/synthetic_conversations_parser.rs`, `crates/chatgpt-archive/tests/golden_fixture_contract.rs`, `crates/chatgpt-archive/tests/contract_projection.rs`.
