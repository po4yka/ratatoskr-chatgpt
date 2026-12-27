# ChatGPT archive interfaces

## Inbound

Platform upload completion, from a registered device or a browser session, import/retry/cancel, portable export, privacy delete, reparse, optional Compliance cursor/pull commands, and operation context.

The [read routes](specs/read-routes.md) under `/v1/chatgpt`, with which Edge shows a user their conversations, projects and imports.

`POST /internal/library/restatements`, with which Knowledge on the same host asks for one unchanged [source again](specs/archive-fact-projection.md#restatement).

## Outbound

Export received/imported/partial/failed, project/conversation/asset upsert, snapshot completed, completeness, privacy-deletion, and Knowledge indexing events plus safe progress/results.

## Internal boundaries

- `ArchiveInspector` and `ArchiveExtractor`: limits, file inventory, isolated extraction, structure signals.
- `ParserRegistry`: schema/acquisition -> versioned parser.
- `ArchiveReconciler`: stable identities, graphs, revisions, assets, snapshot evidence. The importer does not call it yet.
- `PortableArchiveExporter`: deterministic manifest plus JSON/Markdown/assets.
- planned Compliance adapter with independent cursor/auth policy.

Errors distinguish invalid/unsupported archive, limits, parser/relationship/asset incompleteness, storage, privacy, and Compliance auth/transient failures without exposing content.
