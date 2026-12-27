# Ratatoskr ChatGPT

`ratatoskr-chatgpt` is the ChatGPT archive bounded context for Ratatoskr. It preserves official ChatGPT data exports as immutable evidence, normalizes projects and conversation graphs, archives referenced assets, and publishes searchable local projections without depending on a live ChatGPT browser session.

> **Status:** implemented and tested against synthetic fixtures: the loopback Platform receipt and the tenant-token receipt (streamed, hashed, immutable raw storage), hostile-input inspection, restart-safe import runs with Platform operation correlation and terminal reports (including a duplicate of a failed import), the [parser of the publicly described consumer export](docs/specs/chatgpt-consumer-export.md) with its files, the synthetic conversations parser with project, Canvas and verified `assets.json` evidence, persisted completeness reports (an export with conversations only is complete), projection of each persisted import into the `ai_archive.*` contract facts that a transactional outbox publishes to JetStream under the service's NATS identity and inbox prefix, archive-, conversation- and tenant-scoped privacy deletion with tombstones owned by the Platform user and a re-announcement of the records a retained archive still holds, exact-version reparse, parser-migration reports, portable export and read-only fixture admission. The parser of the consumer export is written from public descriptions of its shape: no real export was read yet, so the first import of the owner is the proof. `ArchiveReconciler` is a tested library boundary that the importer does not call, so a cumulative reconciliation across snapshots is not persisted or published. Planned and not implemented: Compliance adapters. [Workspace integration](#workspace-integration) says what cross-service evidence exists.

> [!IMPORTANT]
> **Ratatoskr is in development.** No database holds data that has to survive a schema change.
> While this status holds, these two rules replace what the documents below plan:
>
> - the API and the database keep their first version. There is no `v2` and no later major
>   version.
> - the database has no migrations. The first-version definition lives in `schema.sql`, is
>   embedded into the binary, and later schema changes edit that file in place.
>
> Only the repository owner changes this status.

## Running locally

```bash
docker compose up -d postgres          # PostgreSQL 17 on 127.0.0.1:5439
export RATATOSKR__ADMIN__LISTEN_ADDRESS=127.0.0.1:9085
export RATATOSKR__RECEIPT__LISTEN_ADDRESS=127.0.0.1:8096
export RATATOSKR__STORAGE__BLOB_ROOT=/tmp/ratatoskr-chatgpt/blobs
export RATATOSKR__STORAGE__RECEIPT_STAGING_ROOT=/tmp/ratatoskr-chatgpt/staging
export RATATOSKR__RECEIPT__TENANT_TOKENS='dev-token=local-account'
export RATATOSKR__STORAGE__DATABASE_URL=postgres://chatgpt:chatgpt@127.0.0.1:5439/chatgpt
cargo run -p ratatoskr-chatgpt-archive-service
curl http://127.0.0.1:9085/health/ready
```

The service binds two loopback listeners. The operator listener (`RATATOSKR__ADMIN__LISTEN_ADDRESS`, default `127.0.0.1:9085`) serves `/health/live`, `/health/ready`, `/metrics` and `/version` only. The receipt listener (`RATATOSKR__RECEIPT__LISTEN_ADDRESS`, default `127.0.0.1:8096`, the port Edge probes and forwards to) serves `POST /v1/ai-archives/receipt`, `GET /v1/capabilities`, the tenant-token `POST /exports` and the read routes under `/v1/chatgpt`, with which Edge shows users their conversations, projects and imports ([spec](docs/specs/read-routes.md)). It also serves `POST /internal/library/restatements`, with which Edge has one unchanged source stated to Knowledge again ([spec](docs/specs/archive-fact-projection.md#restatement)). It exists only while a database and a staging root are configured. The two addresses must differ and both must be loopback.

With staging root and tokens configured, upload an export to the receipt listener:

```bash
curl -X POST http://127.0.0.1:8096/exports \
  -H 'Authorization: Bearer dev-token' \
  -H 'X-Ratatoskr-Acquisition: consumer_export' \
  -H 'Content-Type: application/zip' \
  --data-binary @chatgpt-export.zip
```

### PostgreSQL

The service connects to the shared `ratatoskr` database as its own role `ratatoskr_chatgpt` and creates and owns the `chatgpt_archive` schema there. A deployment provisions it in this order: Platform's `01-database-and-roles.sql`, the first Edge start, Platform's `02-grants.sql`, then `deploy/postgres/role.sql` of this repository (run as a PostgreSQL administrator, with the password set separately by `\password ratatoskr_chatgpt`) before the first start of this service. `deploy/systemd/chatgpt.conf.example` names that role, the database `ratatoskr` and port 5432, and `crates/chatgpt-archive/tests/config.rs` (`the_example_role_file_exists`) keeps the three files in agreement. The compose file of this repository runs its own `chatgpt` database for development only.

### Deployed configuration

`deploy/systemd/ratatoskr-chatgpt.service` is the unit and `deploy/sysusers.d/ratatoskr-chatgpt.conf` its user. [`docs/specs/deployment.md`](docs/specs/deployment.md) says what must exist before the first start and how to choose the archive account of a Platform user.

CI publishes the binary for the Raspberry Pi as `ghcr.io/po4yka/ratatoskr-chatgpt:sha-<full commit SHA>` for each commit on `main`. Nothing on the host builds it. To check an artifact before you install it:

```bash
commit=<full commit SHA>
gh attestation verify "oci://ghcr.io/po4yka/ratatoskr-chatgpt:sha-$commit" \
  --repo po4yka/ratatoskr-chatgpt --source-digest "$commit" \
  --signer-workflow po4yka/ratatoskr-workspace/.github/workflows/reusable-release-artifact.yml
oras pull "ghcr.io/po4yka/ratatoskr-chatgpt:sha-$commit" --output artifact
(cd artifact && sha256sum --check SHA256SUMS)
```

`deploy/systemd/chatgpt.conf.example` is the operator example for a host deployment. It sets every key the Platform flow needs, with `CHANGE-ME` for the database password, and `services/chatgpt-archive/tests/boot.rs` (`the_shipped_example_loads`) loads it through the service's own configuration loader. The keys that enable the flow, which is silently dormant without them:

| Variable | Meaning |
| --- | --- |
| `RATATOSKR__RECEIPT__LISTEN_ADDRESS` | The receipt listener Edge probes and forwards to. Default `127.0.0.1:8096`, loopback only, must differ from the operator address. Bound only while the database and staging root are configured. |
| `RATATOSKR__ADMIN__LISTEN_ADDRESS` | The operator listener. Default `127.0.0.1:9085`. |
| `RATATOSKR__STORAGE__DATABASE_URL`, `RATATOSKR__STORAGE__BLOB_ROOT`, `RATATOSKR__STORAGE__RECEIPT_STAGING_ROOT` | PostgreSQL, the content-addressed blob root and the receipt staging directory. The blob root is required; the receipt route mounts only with the other two. |
| `RATATOSKR__RECEIPT__PLATFORM_ACCOUNTS` | `<platform user uuid>=<account external ref>`, comma separated. An account without a mapping emits no `ai_archive.*` fact, a deletion never reads it (tombstones go to the owners recorded in the announced-subject ledger), and a Platform receipt for an unmapped user is refused with `403` and code `chatgpt.account.unmapped`. |
| `RATATOSKR__RECEIPT__EVENT_BUS_URL` | The `nats://` or `tls://` endpoint that receives operation reports and `ai_archive.*` facts. Required when an account mapping is configured. |
| `RATATOSKR__RECEIPT__EVENT_BUS_NKEY_SEED_PATH` | Absolute path of the service identity's NKey seed, normally `/etc/ratatoskr/chatgpt.nkey`. Read at runtime and never logged. |
| `RATATOSKR__RECEIPT__MAX_EVENT_BYTES` | Largest serialized `ai_archive.*` envelope the service enqueues. Default `8000000`, accepted `65536` through `8388608`. A larger fact is not enqueued and the import is reported `partially_succeeded` with the warning `ai_archive.facts.too_large`. The archive never leaves out words of a conversation to make a fact fit, only text of attachments, with the warning `ai_archive.attachments.too_large`. |
| `RATATOSKR__TOMBSTONE__RESEND_AFTER_SECONDS` | How long a published deletion tombstone waits for Knowledge's acknowledgement before it is published again with the same bytes and `Nats-Msg-Id`. Default `600`, accepted `30` through `86400`; the wait doubles after every resend. The events stream collapses a repeated id inside its 120 second duplicate window, so a native smoke that wants a second stream copy sets at least `150`. |
| `RATATOSKR__TOMBSTONE__RESEND_CAP_SECONDS` | The longest wait between two resends. Default `21600`, accepted from the interval up to `604800`. |

The outbox pump also compares each stored envelope with the connected broker's `max_payload` minus 1 KiB. A row above that is marked undeliverable (`outbox_events.undeliverable_at`, `last_error = 'payload_too_large'`), skipped from then on and counted in `chatgpt_archive_outbox_undeliverable_total{class}`; it never makes the service not ready. A transient broker failure backs the row off and retries it, and never gives it up. The pump keeps one broker connection and creates it when the first row needs it: a pass over an empty outbox reads no seed file and opens no connection, so a missing or unreadable seed, or an unreachable broker, first shows up when the first row is queued and not at service start.

The validation commands are in `DEVELOPMENT.md`; CI enforces the same list.
The private real-export discovery and minimized golden admission process is documented in
[`docs/testing/OWNER_FIXTURE_DISCOVERY.md`](docs/testing/OWNER_FIXTURE_DISCOVERY.md).

## Product boundary

This repository archives the **ChatGPT product** and its user-visible data. It is not an OpenAI API client and does not treat OpenAI Responses/Conversations API state as equivalent to ChatGPT history.

It owns:

- ChatGPT account/archive identity;
- raw official export snapshots;
- projects and project metadata discovered in exports;
- conversation graphs and message revisions;
- uploaded and generated files;
- Canvas and other discovered artifacts;
- citations and source references;
- provider-specific raw JSON and unknown record variants;
- completeness reports;
- optional Enterprise/Edu Compliance ingestion adapters;
- portable local Markdown/JSON project exports.

It does not call GPT models, store ChatGPT passwords or cookies, automate the consumer web interface, or own semantic search.

## Acquisition modes

```rust
pub enum AcquisitionMode {
    ConsumerExport,
    EduExport,
    ComplianceLog,
    ManualCapture,
}
```

### Consumer export

For personal ChatGPT accounts the supported workflow is snapshot-based:

```text
ChatGPT Settings or Privacy Portal
  -> request official export
  -> download ZIP from the provider email
  -> ratatoskr-export-agent, or an upload in the web client
  -> immutable BlobStore
  -> ratatoskr-chatgpt importer
```

This is a periodic local backup, not a continuous upstream replica.

### Enterprise and Edu

No adapter exists yet. A separately configured adapter may consume available Compliance logs or organization exports. Continuous log ingestion and periodic full exports are complementary:

- Compliance events provide incremental activity within provider retention limits.
- Full organization exports reconcile structure and assets.
- The service records the actual capabilities of the configured workspace instead of assuming that every project field is available.

## Raw-first archive model

The original provider archive is always stored before normalization:

```text
<blob root>/sha256/<first 2 hex digits>/<remaining 62 hex digits>
```

The raw ZIP, detected schema, parser version, import warnings, and resulting normalized records form one immutable `ProviderExport` snapshot.

Normalization never replaces the provider evidence. Parser upgrades can replay old exports from the preserved archive without requesting the data again.

## Data model

The service owns the `chatgpt_archive` PostgreSQL schema and creates it from `schema.sql` at startup. That file is the only definition of the tables; `docs/DATA_MODEL.md` groups them by purpose. No table for Compliance cursors exists, because no Compliance adapter exists.

Large archives and extracted assets use the content-addressed BlobStore, and a row refers to them by `BlobRef`.

## Projects

A ChatGPT project may contain more than conversations. The importer preserves every discovered component independently:

- project identity and title;
- description;
- project instructions;
- conversations;
- uploaded files and pasted sources;
- saved responses;
- generated files;
- Canvas or similar artifacts;
- external references;
- sharing or membership metadata when present;
- first and last observed export snapshots.

Consumer export documentation does not guarantee that every internal project property is reconstructable. The service therefore reports discovered coverage and never labels an import complete solely because conversation JSON parsed successfully.

External references are modeled explicitly:

```text
provider_reference
original_url
original_provider
observed_title
observed_version
locally_backed_up
local_blob_ref
```

A Google Drive, Slack, or GitHub reference is not considered locally preserved until the owning connector has archived the referenced content.

## Conversations are graphs

A conversation is not assumed to be one linear list. The normalized model supports:

- edits to earlier user messages;
- regenerated assistant responses;
- branches;
- hidden, system, and tool messages when present;
- interrupted or incomplete responses;
- citations;
- generated files and tools;
- revision history across exports.

```rust
pub struct ArchivedMessage {
    pub id: Uuid,
    pub conversation_id: Uuid,
    pub external_id: Option<String>,
    pub parent_message_id: Option<Uuid>,
    pub role: MessageRole,
    pub content: Vec<ContentPart>,
    pub model: Option<String>,
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
    pub provider_metadata: serde_json::Value,
}
```

A provider message ID plus export snapshot identifies an observation. Content changes produce revisions; historical data is not overwritten.

### Current reconciliation boundary

`ArchiveReconciler` accepts caller-supplied, ordered `ArchiveSnapshot` values
and returns immutable in-memory evidence. It identifies conversations, messages,
projects, instructions, Canvas documents, and assets by provider ID, hashes
canonical normalized evidence, and appends a revision only when that identity's
digest is new. Repeated evidence gains a new present observation without a
duplicate revision.

An omitted conversation produces `MissingFromLatestSnapshot`, never an inferred
deletion. Invalid message parents remain visible as orphan observations with a
non-content warning code; they are not dropped or silently reparented.

The result has one archive report per snapshot plus a cumulative report. They
separate unique identities, revisions, observations, graph warnings, parser
warning counts, asset availability counts, and explicit coverage gaps. The
current synthetic parser emits no parse warnings on successful input; its
raw-preservation records are kept separately and are not silently relabeled as
warnings. A missing or quarantined asset, or any unobserved required category,
keeps the report `StructurallyPartial`; no report contains titles, instructions,
filenames, document content, raw provider values, or digests. This boundary
neither writes the database nor publishes events; wiring it to the stored
receipt pipeline is a later change.

## Content parts

```rust
pub enum ContentPart {
    Text(String),
    Markdown(String),
    Image(BlobRef),
    File(AttachmentRef),
    Code(CodeBlock),
    Citation(Citation),
    ToolCall(ToolCall),
    ToolResult(ToolResult),
    Canvas(CanvasRef),
    GeneratedAsset(AssetRef),
    Unknown(serde_json::Value),
}
```

`Unknown` is mandatory. A new provider record variant must remain recoverable until a parser version understands it.

## Safe import pipeline

```text
1. Receive archive
2. Compute SHA-256
3. Store the original ZIP immutably
4. Inspect archive limits and paths
5. Detect ChatGPT export schema
6. Extract in an isolated temporary directory
7. Preserve original manifests and JSON
8. Parse with the selected versioned parser
9. Validate graph and project relationships
10. Store attachments by content hash
11. Reconcile immutable revisions
12. Produce completeness report
13. Publish archive events
14. Queue optional Knowledge indexing
```

Archive safety requirements:

- reject path traversal and absolute paths;
- bound file count and total decompressed size;
- detect suspicious compression ratios and zip bombs;
- sniff content types instead of trusting filenames;
- never execute archive contents;
- never render active HTML during import;
- confine temporary extraction paths;
- preserve malformed or unknown records with warnings rather than silently dropping them.

## Snapshot and deletion semantics

Every official export remains an independent snapshot:

```text
snapshot-2026-08
snapshot-2026-09
snapshot-2026-10
```

Upstream state is represented conservatively:

```rust
pub enum UpstreamState {
    Present,
    MissingFromLatestSnapshot,
    ExplicitlyDeleted,
    AccessLost,
    Unknown,
}
```

Absence from one export does not prove deletion. A project or conversation may be omitted because of export scope, sharing changes, parser limitations, or provider behavior.

Local hard deletion is governed by an explicit Ratatoskr retention policy and never occurs as an automatic consequence of one incomplete snapshot.

## Completeness reporting

Every import persists a completeness report (`chatgpt_archive.completeness_reports`) with counts, gaps and a status, and the terminal operation report derives from it. A gap names something the export contains or references and the importer could not store or model: an `unrecognized_record` (a record the parser does not model; it stays in the raw archive) or a `missing_file` (a declared file with no verified bytes). The absence of an optional section (projects, canvas, assets) is not a gap, so an export with conversations only is `complete` and its operation `succeeded`; any gap makes it `structurally_partial` and the operation `partially_succeeded` with the `ai_archive.import.incomplete` warning. A fuller report than the one persisted today may look like:

```text
Projects discovered:              19
Conversations discovered:        684
Messages discovered:           9,441
Attachments referenced:          227
Attachments archived:            219
Missing attachments:               8
Project instructions found:       14 / 19
Canvas documents found:            11
Unknown record variants:            4
Completeness: STRUCTURALLY_PARTIAL
```

`schema.sql` allows six statuses. The importer writes only `complete` and `structurally_partial` today:

```rust
pub enum ExportCompleteness {
    Complete,
    ConversationsComplete,
    StructurallyPartial,
    AssetsPartial,
    Unknown,
    FailedValidation,
}
```

`Complete` requires positive evidence from a known schema and validation rules. It is never the optimistic default.

## Portable local representation

The `portable-export` command writes one deterministic ZIP for an account, with optional project and time filters, and leaves the raw export in place:

```text
projects/<id>.json, projects/<id>.md
conversations/<id>.json, conversations/<id>.md
assets/<id>
manifest.json
```

The portable representation is designed for local reading, versioning, migration, and recovery even when Ratatoskr is unavailable.

## Search and analysis integration

After an accepted import, this service publishes normalized archive events. `ratatoskr-knowledge` owns:

- full-text and semantic indexing;
- cross-provider topic clustering;
- summaries and project digests;
- decision and action-item extraction;
- linking conversations to repositories and documents.

Knowledge references immutable archive source IDs and content hashes. It never replaces or mutates the original conversation evidence.

## Published facts and delivery

Every initial import and every applied reparse projects the rows it just persisted into the contract facts that `ratatoskr-knowledge` consumes, in the same transaction: `ai_archive.archive.imported.v1`, then `ai_archive.project.added|updated.v1`, then `ai_archive.conversation.added|updated.v1`. The facts are built by reading the rows back, never from the in-memory parse. An entity is `added` when no earlier fact exists for its persisted identity, `updated` when its content digest changed, and absent when it did not, so repeating a reparse with identical content adds nothing. Conversation digests come only from the contract function `AiConversation::compute_content_digest`.

The owner of every `ai_archive.*` fact, tombstones included, is `user:<Platform user>`. An import or reparse resolves it by reverse lookup of `RATATOSKR__RECEIPT__PLATFORM_ACCOUNTS` (`<platform-user-uuid>=<account-ref>` pairs) against the archive account's external reference. An account with no mapping imports normally, emits no `ai_archive.*` fact and logs a safe reason. The mapping chooses the owner of a new fact and nothing else. The owner of a subject is recorded when it is announced: `chatgpt_archive.announced_subjects` gets one row per archive, conversation and project and owner, written in the transaction that enqueues the announcing fact and never tied to an export, so no export deletion removes it. A privacy deletion emits one tombstone per distinct owner the ledger holds for each deleted subject, addressed to that owner and naming the archive the subject was announced under, then deletes those ledger rows; it never reads the live mapping, so a mapping edited after the import changes nothing. The re-announcement of a surviving record uses the owner of the retained archive's ledger row. A subject that was never announced (the account had no mapping, or the import never reached the fact step) has nothing for Knowledge to retract: the deletion completes with no tombstone and no gap. Messages whose provider role is internal or unknown are left out of the fact with one `ai_archive.message_role_unrepresentable` warning on the conversation, and their children hang from the nearest represented ancestor. The projection is verified only against synthetic fixtures.

Each outbox row stores the complete `EventEnvelope`. One publisher serves the Platform operation report and the eight `ai_archive.*` types: it maps `event_type` through a closed table (the operation report keeps `evt.ai-archive.chatgpt.operation.reported.v1`, every fact publishes to `evt.` plus its type name), sends the stored document unchanged with the envelope `event_id` as `Nats-Msg-Id`, and marks the row only after the acknowledgement resolves. The publisher keeps one broker connection for its lifetime (a pass with nothing pending makes no network call) and sets the inbox prefix `_INBOX_chatgpt`, the only reply subject its stanza in `deploy/nats/identity.conf` may subscribe to. A refused row backs off without starving the rows behind it. A `PubAck` timeout is indistinguishable from a permission denial, so check the NATS server log for a `Publish Violation`. A row whose type the service does not produce stops the publisher: the service goes on, reports not ready and starts the publisher again until the row is repaired ([health and telemetry](docs/specs/health-and-telemetry.md)).

An incomplete import reports `partially_succeeded` with the one contract warning `ai_archive.import.incomplete` and no error. While the receipt route is mounted, `GET /v1/capabilities` answers `{"service":"chatgpt","capabilities":["ai_archive.receipt"]}` without any claim, and every non-2xx answer of the receipt routes, a wrong method included, is a JSON error envelope.

Privacy deletion goes rows first, bytes second, completion last. One transaction under the tenant lock removes the scoped rows and their dependents (Platform operation bindings, reparse results), repoints the first-seen, last-seen and observed-in provenance of surviving rows, recomputes which blobs the remaining rows still reference, and queues the tombstones. The request is then `purging` and its items still list every blob to erase; the bytes are erased next and the audit is written last. Executing a request again after a crash at any point converges, and a third execution returns the stored report. An unacknowledged tombstone of an earlier request is never taken by a later deletion.

The events stream keeps dropping its oldest message at 7 days or 1 GiB, so a published tombstone is not proof that Knowledge applied it (XR-021 CONTRACTS.md R5-11). The outbox row carries `acknowledged_at`, `ack_outcome`, `resend_count` and `next_resend_at`: when the pump marks a tombstone published it schedules the first resend, and a published tombstone with no acknowledgement is published again after `RATATOSKR__TOMBSTONE__RESEND_AFTER_SECONDS`, doubling up to `RATATOSKR__TOMBSTONE__RESEND_CAP_SECONDS`, until it is acknowledged. The service consumes Knowledge's `knowledge.deletion.acknowledged.v1` from the Edge-provisioned durable `ratatoskr_chatgpt_deletion_acks` (it verifies the durable and never creates it; under `deploy/nats/identity.conf` the identity holds exactly the three `$JS` allows for that durable, and three for the one of the cancels). An `applied` acknowledgement ends the resend; a `refused` one (a foreign subject) also ends it, logs an ERROR line and counts `chatgpt_archive_tombstone_refused_total`, because the data stays in Knowledge and an operator must look; an acknowledgement that names no tombstone of this service is acknowledged and ignored and an undecodable message is terminated. The gauges `chatgpt_archive_unacknowledged_tombstones` and `chatgpt_archive_oldest_unacknowledged_tombstone_age_seconds` are on the operator listener; readiness is not tied to them, so a Knowledge outage never makes the service unready, but a consumer that stops without a shutdown request makes it exit non-zero.

Deleting the outbox rows does not delete what the pump already published: a conversation, project or archive fact carries the full message text and stays in `ratatoskr_events` for up to 7 days or until the 1 GiB cap, and no producer holds a stream-management permission (XR-021 CONTRACTS.md R5-12). The pump therefore stores the stream sequence of every broker acknowledgement it receives for a row in `outbox_events.published_stream_seqs`, ascending and without duplicates (a duplicate acknowledgement carries the original sequence and adds nothing; a republish after the stream's 120 s duplicate window is a second copy and adds a second sequence; XR-021 CONTRACTS.md R6-03). One function, `drop_published_fact_rows` in `privacy_deletion/erasure.rs`, removes every published content-bearing fact row of a deletion (the inventory removal, the export cascade, the tenant-scope removal and the dropped facts of a survivor) and returns the sequences from the same statement that deletes the rows. The row-removal transaction then enqueues one `platform.stream_erasure.requested.v1` command per distinct owner (the envelope tenant of the removed facts), at most 500 ascending sequences each, as a complete `CommandEnvelope` (producer `ratatoskr-chatgpt`, `aggregate_id` and `request_ref` `privacy_request:<request id>`, `tenant_id` the owner). The pump publishes it to `cmd.platform.stream_erasure.requested.v1`, which `deploy/nats/identity.conf` allows; Edge reads each named sequence and erases it only when it is a content-bearing `evt.ai_archive.*` message this service published for that owner. Tombstones, operation reports and facts that were never published add no sequence, the erasure is eventual (phase C does not wait for Edge), and a later deletion keeps an unpublished command. A fact in flight is serialized with its deletion by a row lock, a copy whose commit failed is carried in memory until it can be recorded or erased, and one residual remains: `DEVELOPMENT.md` section "Stream erasure bookkeeping" has the protocol.

Cumulative exports share one project row and one conversation row per account and provider id, and the row holds the newest export's content. Each export records which version of a record it presented (`export_entity_observations.content_digest`), and `entity_versions` keeps one snapshot per distinct version. When a deletion removes the export that wrote the newest content, the same transaction rebuilds every record that keeps a version no retained export presented, oldest retained export first, so the row, its content-part history, its snapshots and the `updated` fact announced for it carry only what a retained export holds; the fact names the earliest retained export that presented that content. A later export that changes an already imported record is a second version of the same record, never a second record.

Blob erasure and blob registration share one lock protocol, because the blob store is content-addressed and shared across tenants. The lock is `pg_advisory_xact_lock(hashtextextended('blob:' || <digest hex>, 0))`, always taken after the tenant lock and, when a transaction needs several, in ascending digest order. The eraser takes it for each blob, re-checks every reference column, and either keeps the blob or erases it, committing while it still holds the lock. Every registrar of a blob reference (the receipt that records a raw export and the import that records extracted artifacts) takes the same lock before it inserts the first row that references the digest and proves the object is present; if an eraser won the race it stores the bytes again from the staging file or the extracted bytes it still holds, and otherwise the attempt fails with a retryable error and registers nothing. No committed row references a missing blob.

## Commands and events

The service publishes the nine `evt.` subjects and the one `cmd.` subject that `deploy/nats/identity.conf` allows: the operation report, the eight `ai_archive.*` facts and `platform.stream_erasure.requested.v1`. It consumes `knowledge.deletion.acknowledged.v1` and `platform.operation.cancel_requested.v1`, which stops an import ([spec](docs/specs/import-cancel.md)). An import starts from the Platform receipt, not from a bus command, and no Compliance command or event exists.

Import and event handlers are idempotent. The archive SHA-256 prevents duplicate provider exports for one account; record identities and revisions prevent duplicate normalized rows.

## Security and privacy invariants

1. The original export is immutable and hash-addressed.
2. No ChatGPT password, session cookie, or undocumented browser token is collected.
3. Archive contents are untrusted and safely extracted.
4. Provider-specific unknown data is preserved losslessly.
5. Tenant ownership is enforced on every project, conversation, and attachment.
6. Raw exports and sensitive conversations are never emitted into logs or traces.
7. External model analysis is opt-in and governed by Knowledge provider policy.
8. Temporary or incognito content is not claimed as backed up unless present in an authoritative export or Compliance source.
9. Missing records do not trigger destructive local deletion.

Receipt authentication today is a configured bearer-token map (`RATATOSKR__RECEIPT__TENANT_TOKENS`), one token per personal-kind tenant account. This is an explicit stopgap until Platform issues device tokens: there is no rotation, no per-token audit identity beyond the account reference, and workspace-kind accounts cannot be expressed yet. Treat the token list like any other secret-bearing configuration.

## Observability

The operator listener exports these metrics:

```text
chatgpt_archive_receipts_total
chatgpt_archive_receipt_bytes
chatgpt_archive_import_passes_total
chatgpt_archive_operation_report_publications_total
chatgpt_archive_swept_blobs_total
chatgpt_archive_outbox_skipped_total
chatgpt_archive_outbox_mark_lost_total
chatgpt_archive_outbox_undeliverable_total
chatgpt_archive_tombstone_refused_total
chatgpt_archive_unacknowledged_tombstones
chatgpt_archive_oldest_unacknowledged_tombstone_age_seconds
```

Counts of projects, conversations, messages, missing assets and unknown variants are in the persisted completeness report, not in a metric.

Every import records archive hash, acquisition method, detected schema, parser version, counts, warnings, completeness, and operation correlation.

## Non-goals

- Calling OpenAI models or implementing an inference gateway.
- Treating OpenAI API Conversation state as ChatGPT product history.
- Browser automation of the ChatGPT consumer interface.
- Storing user passwords, cookies, or MFA secrets.
- Claiming a live replica for personal-account exports.
- Treating one parsed conversations file as proof of complete project backup.
- Owning semantic search or derived analysis.
- Replacing raw provider evidence with a portable Markdown export.

## Initial milestones

1. Define export, project, conversation-graph, message, asset, and completeness schemas.
2. Implement safe immutable archive ingestion.
3. Discover and version the first real personal ChatGPT export schema.
4. Import conversations and preserve branching/revisions.
5. Import projects, files, Canvas, citations, and unknown records where present.
6. Produce completeness reports and portable exports.
7. Integrate the macOS export agent.
8. Publish normalized events for Knowledge indexing.
9. Add Enterprise/Edu Compliance adapters behind explicit configuration.
10. Add replay tests across multiple historical export fixtures.

## Workspace integration

`ratatoskr-workspace` pins this repository at `repos/ai-archive/chatgpt` together with the compatible AI-archive contracts and the Edge, Platform and Knowledge commits, and its harness checks the receipt port, the bus ACL, the event durables and the Edge upstream for this service. `deploy/nats/identity.conf` is this service's copy of its stanza of the deployed ACL. The native flows of `ratatoskr-workspace` (`integration/native/README.md`) run this service against the real Edge, Platform and Knowledge binaries with synthetic archives: F1 covers the upload, F2 the Knowledge ingestion, and F6 the privacy deletion. That file records each run and the revisions it used. The composed `export-agent-product` profile also names this service, but `integration/evidence/XPA-020.md` records no run of it. Real user exports used as fixtures must be sanitized or kept in protected test storage; public CI uses synthetic archives.

## Project status

The service runs end to end for the documented synthetic export schema and imports the publicly described consumer export: receipt, inspection, import, reconciliation evidence, completeness reports, contract facts, privacy deletion, reparse, parser migration and portable export all exist and are tested. No real ChatGPT export was imported yet. What does not exist is an Enterprise or Edu Compliance connector.
