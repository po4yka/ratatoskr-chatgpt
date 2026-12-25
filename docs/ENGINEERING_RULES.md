# ChatGPT archive engineering rules

> Last reviewed: 2026-12-23

This file holds the detailed rules that `AGENTS.md` points to. Read the section for the subsystem you
change. `docs/ARCHITECTURE.md` describes the target model; this file says what must stay true.

## Intake and import

### Acquisition

The modes in `receipt/mod.rs` are `ConsumerExport`, `EduExport`, `ComplianceLog`, `ManualCapture` and
`LegacyImport`.

- Record the provider account or workspace identity where it is available.
- Record the requested, received and imported times separately, because they answer different questions.
- Store the export or log cursor identifier and the parser version with the import.
- A consumer export is a snapshot. Do not call it a live replica.
- Do not claim that a compliance log contains every project asset unless the actual API or data shows it.

### Raw storage

- Compute SHA-256 while the bytes stream, and count them under the configured cap.
- Use content-addressed keys. A provider file name never becomes a storage path.
- Record the byte size, acquisition mode, provider metadata and receive time.
- Check that the stored bytes can be read back and match the expected hash.
- Deduplicate an identical archive by hash, and keep the import and audit records of each delivery.
- Keep raw storage behind access control and out of ordinary logs.

### Archive inspection and extraction

A provider download is hostile input too, because the user's files are inside it.

- Reject an absolute path, a `..` segment, and two entries that normalize to the same name.
- Cap the archive size, the entry count, the nesting, the size of one entry, the total decompressed size
  and the compression ratio. Check the declared sizes first, and count the real bytes again while they
  stream, because a declared size can lie.
- Reject symlinks, hard links, devices and other special files.
- Detect the media type from content. Do not trust an extension.
- Extract into an isolated temporary directory with restrictive permissions, and remove only temporary
  paths that this service created.
- Treat file names and embedded URLs as untrusted strings.
- A failed import leaves the raw archive and a durable run state that an operator can diagnose.

### Schema detection and parsers

- Give each detected schema a stable identifier, and give each parser a version and fixtures.
- Do not treat an unofficial sample as a permanent provider schema. A claim of support names its
  evidence. A fixture from a real export needs the admission process in
  [`testing/OWNER_FIXTURE_DISCOVERY.md`](testing/OWNER_FIXTURE_DISCOVERY.md).
- Keep unknown files, sections and record variants as raw references where that is safe.
- A parser upgrade creates a new normalized revision through a reprocessing run. It does not rewrite an
  earlier interpretation without evidence.
- Record parse warnings, missing relationships, unknown variants and asset mismatches.
- Do not build one permissive `serde_json::Value` pipeline that reports success without a structural check.

### Import runs

`ImportState` in `receipt/state.rs` and the CHECK in `schema.sql` hold the states: `received`, `hashed`,
`stored`, `inspected`, `parsed`, `reconciled`, and the terminal states `completed`, `partial`, `failed`,
`duplicate`, `quarantined` and `cancelled`. Change both together.

- A retry resumes from safe evidence or restarts a documented phase.
- Completion needs the relationship and asset checks, not only a successful JSON parse.
- `partial` is a successful terminal class with warnings. Do not hide it as `completed`.
- A run keeps its correlation, acquisition mode, parser version and archive hash.

## Archive model

### Projects

[Architecture section 10](ARCHITECTURE.md#10-project-model) lists the components of a project. Keep each
observed component separately, with its own completeness.

- Missing instructions or files in a consumer export do not prove that the project had none.
- Keep the `locally_backed_up` state of each source.
- Do not call a project fully restorable while a required component is missing.

### Conversations and content parts

[Architecture section 11](ARCHITECTURE.md#11-conversation-graph) describes the graph. A list ordered by
position is not enough.

- Keep stable external identifiers, parent relations, edits, regenerated answers, branches, system, tool
  and internal roles, citations, tool calls and results, interrupted answers, and model metadata.
- Do not drop an alternate branch because the provider interface shows one path.
- Detect cycles, orphans and duplicate identifiers, and report them.
- Keep the order of parts within a message, and keep unknown part and message variants.
- Separate a file reference from bytes that are stored here. Check size, media type, hash and owner.
- Do not execute code or a tool call, and do not render unsafe HTML.
- Do not infer model or tool activity that the provider record does not show.

### Files and assets

- Record the provider file name, the media type evidence, the size, the external identifier and the
  relationships of each asset.
- A referenced file without bytes is a completeness gap.
- Keep uploaded files and generated files distinguishable.
- Clean a file name before you display it.
- Apply the configured size limits, and a malware scan where one is configured.
- Keep the revision and version relationships of an asset when the export has them.

### Snapshots and revisions

- Each export stays an independent, identifiable snapshot. A later one never overwrites it.
- A changed project, conversation, message or asset creates a new observation or revision.
- A current projection names the first and last snapshot that showed the record.
- A tombstone comes from a provider deletion, a compliance event, a defined reconciliation policy, or a
  user request. Local hard deletion follows its own retention and user policy.
- Losing access to a shared project is not a deletion by its owner.
- Keep the upstream state as a vocabulary (present, missing from the latest snapshot, explicitly deleted,
  access lost, unknown). Do not reduce it to one `deleted` boolean.
- A temporary chat can be absent from an export, and the completeness report must not hide that limit.

### Completeness

Every import stores a report. Include, where the evidence exists: the archive, schema and parser
identity; the projects, conversations and messages found; branches, orphans and duplicates; assets that
are referenced, archived, missing or unknown; project instructions and membership; Canvas and generated
assets; unknown variants; parse and relationship warnings; and the limits of the acquisition mode. State
the categories that the export does not contain.

[`DOMAIN.md`](DOMAIN.md#invariants) invariant 8 defines a gap, and the
[README](../README.md#completeness-reporting) describes the status that results from it.

## Export, connectors and facts

### Portable export

[Architecture section 19](ARCHITECTURE.md#19-portable-local-export) shows the target layout, and the
[README](../README.md#portable-local-representation) shows what the command writes today.

- The manifest holds the source snapshot identifiers, hashes, completeness, warnings, missing assets and
  the exporter version. Never leave out a warning or a missing asset.
- Keep the graph as JSON even when Markdown gives a linear view.
- Clean paths and prevent collisions. The same selected state gives byte-identical output.
- Do not include secrets or raw data of another account.
- Mark which bytes are the provider's originals and which Markdown or JSON was generated.
- Exports are private by default and are written atomically.
- Do not claim that ChatGPT can import the result.

### Compliance adapter

No adapter exists today. If one is added:

- Use the official authentication with least privilege. The credential never enters an export, a client,
  an event or a log.
- Advance a durable cursor only after its records are stored.
- Poll continuously inside the provider retention window, and make the lag observable.
- Keep raw compliance events immutable or append-only, and deduplicate their delivery.
- Classify revocation, scope, rate-limit and schema failures separately.
- Reconcile with periodic snapshots where they are available.
- Do not assume project or file coverage beyond the fields you have verified.
- Isolate ownership and access policy for each organization or workspace.

### Facts and Knowledge

- Use the contract types from `ratatoskr-contracts`, the transactional outbox, inbox deduplication, and
  correlation and causation identifiers.
- A fact carries provider, account, project, conversation and message identities, snapshot and revision
  identity, content hashes, typed content, asset references, completeness, and provenance to the export.
- A conversation fact carries message text, because Knowledge indexes it. This is why a deletion must
  also name every published copy for erasure. Do not put a whole raw archive in an event.
- A Knowledge result never replaces archive evidence.

### Schema

- Constrain stable provider identities and the uniqueness of snapshots and revisions.
- An edit to `schema.sql` keeps the raw links, the graph relationships and the completeness history.
- Cleanup never removes the only evidence behind a normalized record.

## Privacy and telemetry

- Check the internal user and workspace on every read, import and export endpoint.
- Encrypt credentials and sensitive storage where the deployment configures it.
- Do not log message bodies, generated content or user file names. Redact an error before a
  user sees it.
- Limit access to raw archives and how long they are kept.
- Audit imports, raw access, portable exports, retention actions and hard deletion.
- Give the database, network and BlobStore roles the least privilege that works.

Telemetry should answer these questions without private content: how many archives were received,
deduplicated and stored; which schema and parser were chosen; how long each phase took and how it
ended; how many records, graph warnings, unknown variants and missing assets were found; which
completeness class resulted; how reprocessing and exports went; how far the outbox and the inbox
lag; and, once an adapter exists, its cursor lag, rate limits and need for new authentication. Put
the correlation, archive, import-run, project and conversation identifiers in logs or traces in a
non-sensitive form, not in metric labels.
