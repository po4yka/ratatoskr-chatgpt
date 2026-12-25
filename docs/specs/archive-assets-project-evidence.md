# Project, Canvas and asset evidence

What the [synthetic parser](synthetic-conversations-parser.md) keeps about projects, Canvas documents and files, and when a file counts as archived. The [consumer export](chatgpt-consumer-export.md) has its own rules for files.

## Projects and instructions

- A project keeps its external id, title, description, conversation and asset references, and every instruction and system prompt in order. Unknown fields are kept at a stable source path.
- A missing field creates nothing: no project and no instruction is invented.
- An import stores each project once per account, with its instructions as one ordered text and the parser that produced it.

## Canvas documents

- A document keeps its external id, its project and conversation when given, its ordered content and its unknown fields.
- It is inert. No HTML is rendered, no code runs, no external reference is fetched, and a reference alone is never reported as archived bytes.
- Planned: storage of Canvas documents. An import reads them, and their content stays only in the raw archive.

## Assets

Every file or generated-asset reference keeps its provider id, display name, project and conversation, and whether it was uploaded or generated. A file counts as `Verified` only after these checks, in this order.

| Check | Result when it fails |
|---|---|
| the declaration names an archive path | `Missing` |
| the archive has an entry at that path | quarantined, `MissingArtifact` |
| exactly one entry matches | quarantined, `AmbiguousArtifact` |
| the entry was not quarantined at extraction | quarantined, `ExtractedArtifactQuarantined` |
| the entry verifies through its `BlobRef` | quarantined, `BlobVerificationFailed` |
| the declaration has a digest, a length and a media type | quarantined, `InvalidDeclaration` |
| the digest, the length and the media type are equal | quarantined, `DigestMismatch`, `LengthMismatch` or `MediaTypeMismatch` |

- Only a verified asset has a `BlobRef`. A quarantined asset stays in the evidence with its anomaly code and is never reported as archived. Nothing is fetched to repair it.
- [Intake](safe-archive-intake.md) quarantines media and HTML entries, so an asset with such bytes cannot be verified today.
- An import stores the bytes of the archive entries in the BlobStore and registers them as extracted artifacts of the export. It records the number of assets and of assets without verified bytes.
- An import of the synthetic export writes no row to `assets`. The consumer export does.

## Later snapshots

A project, instruction, document or asset that a later export leaves out keeps its evidence. The omission is no deletion, no lost access and no statement about bytes. See [archive-reconciliation.md](archive-reconciliation.md).

Tests: `crates/chatgpt-archive/tests/archive_asset_evidence.rs`, `crates/chatgpt-archive/tests/synthetic_conversations_parser.rs`.
