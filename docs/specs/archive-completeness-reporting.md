# Archive completeness

What the service says about how much of an export it understood. A claim always comes from evidence, and `complete` is never a default.

## Completeness of an import

A gap names something that the export contains or references and that the importer could not store or model. There are two kinds, each reported once with a count.

| Gap | Meaning |
|---|---|
| `unrecognized_record` | records that the parser does not model stay only in the raw archive |
| `missing_file` | a referenced file had no verified bytes |

- An export without projects, Canvas documents or assets has no gap for that reason. An export with conversations only is `complete`, and its operation is `succeeded`.
- An import without gaps is stored as `complete`. With a gap it is `structurally_partial`, and the operation is `partially_succeeded`.
- One report is stored per import run, with the counts of conversations, messages, assets and gaps, the number of assets without verified bytes and the number of unknown records.

Tests: `crates/chatgpt-archive/tests/contract_projection.rs`.

## Reports of the reconciler

The [reconciler](archive-reconciliation.md) is stricter, because it speaks about coverage and not about one import. It returns one report per snapshot and one over all snapshots.

- A snapshot report has the archive, parser and schema ids; the counts of conversations, messages, orphans, projects, instructions, Canvas documents, asset references, and verified, missing and quarantined assets; the parse and graph warnings; the coverage gaps; the new and reused revisions; and the missing observations.
- The cumulative report counts unique identities apart from revisions and observations, and sums the warnings and missing observations.
- The coverage gaps are `ProjectRelationshipsUnobserved`, `CanvasDocumentsUnobserved`, `AssetsUnobserved`, `AssetsMissing` and `AssetsQuarantined`. The class is never `Complete`: a reconciled archive is `StructurallyPartial`.
- The same snapshots in the same order give equal reports in the same order.

Tests: `crates/chatgpt-archive/tests/archive_reconciliation.rs`.

## Privacy

Reports hold only structured ids and counts. Titles, message text, file names, instructions, document content, raw provider values and asset digests never appear in them.
