# Archive fact projection

Which `ai_archive.*` facts an import or a reparse announces to Knowledge. [archive-event-delivery.md](archive-event-delivery.md) covers how they reach the broker.

## Order and content

The facts are built from the stored rows and queued in the transaction that writes those rows. The order is fixed:

1. `ai_archive.archive.imported.v1`,
2. one `ai_archive.project.added.v1` or `ai_archive.project.updated.v1` per changed project,
3. one `ai_archive.conversation.added.v1` or `ai_archive.conversation.updated.v1` per changed conversation.

- One conversation is read, announced and dropped before the next one.
- Only prose and the [text of attachments](#attachments) leave the archive. Every other part that is not `text` is a `withheld_part` with its stored kind as `source_kind` and its size as `byte_size`: images and files, the reasoning of the model, tool calls and tool output, the repeated instructions, and content that the parser does not know, because a new kind can be any of these.
- Every outbox row holds the complete `EventEnvelope`, never a bare payload.
- The whole text of a message goes out. A control character that the contract refuses, so each one except a tab or a line break, becomes a space. The archive keeps the text as it came, and only the fact differs.
- One `text` part holds at most 65536 bytes. A longer text goes out as consecutive parts, which together are the whole text. The cut is after the last white space that fits, because Knowledge puts a line break between two parts; in a text without white space it is at a character. A stored empty text goes out as a `withheld_part`; the parser of the consumer export stores none.
- The description and the instructions of a project follow the same rules, but the contract has one text for each. A longer one is cut after a word, and nothing reports the rest.
- The digest of a conversation comes only from the contract function. A project or conversation that says what its last fact said sends nothing; the parser that read it does not count. A new title is a change, and so is an earlier content that comes back. The first announcement is `added`, and every later one is `updated`.
- A reparse that reads the same content queues nothing. A reparse with one changed conversation queues exactly one `conversation.updated`. It queues `archive.imported` only together with a changed record, or when the completeness report changed.
- The parser stamp of a fact is the parser that last changed the content. A newer parser that reads the same content does not make the record look new.
- A project without a title is announced with its provider id as title.
- A message with an internal or unknown role, or without a usable provider id, is left out of the conversation fact. Its children move to the nearest included ancestor, and the conversation carries the warning `ai_archive.message_role_unrepresentable` or `ai_archive.message_id_unrepresentable`. The rows keep the message.
- No import announces an artifact fact yet, although the subject and the event type exist.

## Attachments

The export holds the files and never their extracted text. A file that is text itself is therefore read from its stored bytes. A PDF, an office document or an image gives no text here.

- The text goes out as a `text` part after the own parts of its message. The first line is `Attachment: ` and the file name, or `Attachment without a name`. It tells a document from the words of the person. A control character of the text becomes a space as in a message, and in the name each one does.
- Only the files of a message with the role `user` are read. A file of the model or of a tool is output of a tool and never goes out.
- The bytes decide what is text, not the name or the stated type: the start of the file is UTF-8 without a NUL, is not blank and does not start like a PDF, PostScript or RTF document. A UTF-8 mark at the start is left out. UTF-16 is not decoded.
- Every other attachment is a `withheld_part` with the `source_kind` `attachment` and the size of the file, or the size that the message states, or 0. A file that a part of the message already points at is not named again.
- The part of an attachment holds at most 65536 bytes with its first line. A longer attachment is cut at a character, and a `withheld_part` with the size of the rest follows. It is not split into more parts, because one document would then outweigh its conversation.
- When the fact is over the event limit, the text of the largest attachment goes first, then of the next one, until the fact fits. Of two equal ones the later goes, and a `withheld_part` takes its place. A fact with attachments keeps 4096 bytes free for its envelope. The same conversation therefore gives the same fact in an import, in a reparse and after a deletion.
- An operation whose facts miss some text of an attachment warns `ai_archive.attachments.too_large`. The status, the completeness and the gaps do not change, because the archive holds the file and the conversation is announced.
- When a later archive brings the bytes of a file, every conversation that names it is announced again, also one that this archive does not hold. The fact names the earliest archive that shows the conversation. When a [deletion](privacy-deletion.md) takes the last archive with the bytes, the text leaves the facts too.
- A message in several branches is one message, but a file that a person attached to several messages goes out with each of them.

## Owner

The owner of every fact is `user:<Platform user>` from `RATATOSKR__RECEIPT__PLATFORM_ACCOUNTS`. An account without a mapping announces no `ai_archive.*` fact, and its operation report still goes out.

## Size limit

A fact whose envelope is larger than `RATATOSKR__RECEIPT__MAX_EVENT_BYTES` is not queued. Only the [text of attachments](#attachments) is left out to make a fact fit; no word of the conversation is left out. The service logs a WARN. For an import, the [operation report](platform-operation-report.md) of the same transaction is `partially_succeeded` with the warning `ai_archive.facts.too_large`, beside `ai_archive.import.incomplete` when the import has gaps too.

## Restatement

Knowledge deletes what it holds when a user deletes the item from the library. When the user brings the item back, Edge first calls `POST /internal/library/returns` of Knowledge and then the route below, because an import of unchanged content announces nothing.

- `POST /internal/library/restatements` on the receipt listener takes `{"owner": "<uuid>", "family": "ai_archive_conversation", "source_id": "<uuid>"}`, or the family `ai_archive_project`. The id is the `ai_conversation_id` or the `ai_project_id` of the facts. Another member, another family or a malformed id gets 400 `chatgpt.library.invalid_request`.
- It answers only a loopback peer. Any other peer, and a peer that is not known, gets the answer of an unknown route: 404 with an empty body. Edge does not proxy the route.

| Answer | When |
|---|---|
| 200 `{"state": "stated"}` | One `ai_archive.conversation.updated.v1` or `ai_archive.project.updated.v1` with the present content is queued. It has a new event id and the present time |
| 200 `{"state": "unavailable"}` | The archive that is the evidence of the content was never announced, or was announced to another user before the mapping changed, or the fact is over the [size limit](#size-limit) |
| 404 `chatgpt.library.source_not_found` | The source is unknown, of another user or deleted, or the user has no account in the mapping. The answers are equal |
| 503 `chatgpt.archive.unavailable` | The database or the blob storage failed, or an import or a deletion of the account kept the caller waiting for more than 5 s. Nothing was queued |

- Each call queues a fact, also the second one for the same content. The fact is built from the stored rows with the rules above, names the earliest archive that shows the present content, and goes with that archive when it is deleted.
- Only the named source goes out. The conversations of a project, the project of a conversation and the archive are not announced with it.
- No row but the one of the outbox is written, so the next import still compares with the same content.

Tests: `crates/chatgpt-archive/tests/contract_projection.rs`, `crates/chatgpt-archive/tests/library_restatements.rs`, `crates/chatgpt-archive/tests/chatgpt_export_import.rs`, `crates/chatgpt-archive/tests/normalized_events.rs`, `crates/chatgpt-archive/tests/cumulative_exports.rs`, `crates/chatgpt-archive/tests/newer_content.rs`, `crates/chatgpt-archive/tests/attachment_facts.rs`, `crates/chatgpt-archive/tests/message_text_facts.rs`.
