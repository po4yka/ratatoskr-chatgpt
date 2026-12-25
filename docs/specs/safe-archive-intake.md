# Safe archive intake

How a stored raw archive is listed and extracted. An archive is hostile input: nothing in it is executed, rendered or trusted. The limits are the `RATATOSKR__LIMITS__MAX_ARCHIVE_*` keys in [runtime-configuration.md](runtime-configuration.md).

## Inspection

- Input is a raw archive that verifies through its `BlobRef`. ZIP is the only supported format.
- The inventory lists the normalized entry names, the kind of each entry, the compressed and declared uncompressed byte counts, and the totals. The set of file names is the signal for parser selection.
- The kind is `directory`, `json`, `html`, `media`, `text` or `unknown`. It comes from the first 512 bytes of the entry, not from its name. `media` means PNG, JPEG, GIF or WebP, and `html` means a start with `<html` or `<!doctype html`. Any other format is `text` or `unknown` and is not quarantined.
- A ZIP name with the UTF-8 flag must be valid UTF-8. A name without the flag is read as CP437.

## Refusals

The whole archive is refused before any entry is extracted when one of these is true. The checks on names, types and sizes read only the metadata, so a declared decompression bomb is refused before its bytes are decompressed.

| Outcome | Cause |
|---|---|
| `UnsupportedFormat` | not a readable ZIP |
| `UnsafePath` | empty name, absolute path, parent path (`..`), leading backslash, or a drive prefix such as `C:` |
| `DuplicateName` | two entries normalize to the same path |
| `SpecialFile` | the entry is neither a regular file nor a directory |
| `LimitExceeded` | the count, one entry's size, the total size, the compressed size or the compression ratio is over its limit |
| `EvidenceUnavailable` | the raw archive cannot be read or verified |

An entry that declares data but has no compressed bytes counts as over the ratio.

A colon elsewhere in a name is accepted, because an export keeps the names that people gave their files. No name of an entry becomes a path of this service.

## Reading entries during an import

The [consumer export](chatgpt-consumer-export.md) is read as a stream, by the rules of its own spec. The rules below hold for a parser that reads the whole export, which is the synthetic one.

- An import and a [reparse](archive-reparse.md) inspect the archive and then read each entry whole into memory. The entry must have exactly its declared size, and this is checked only after the entry was read.
- Every entry that is not a directory is stored in the [BlobStore](blob-storage.md), and its bytes must verify through the new `BlobRef` before a row refers to it. The row holds the export, the position in the archive, the `BlobRef`, the digest and the length, but not the entry name.
- Media and HTML entries stay quarantined: they are never decoded or rendered.

## Extractor

`ArchiveExtractor` is a library function with stricter limits. Its tests use it. Planned: the import and reparse paths do not call it yet.

- Only an inspected archive is extracted. Extraction inspects it again and requires the same inventory.
- Bytes are decompressed into an owned staging directory (mode `0700`, files `0600`) whose names never come from the archive. The staging directory is removed afterwards.
- The size limits are checked again while the bytes stream. An entry that grows past a limit or past its declared size stops the extraction and publishes no `BlobRef` for that entry.
- Every accepted entry that is not a directory is stored in the BlobStore. Its bytes must verify through the new `BlobRef` before extraction succeeds.
- Each artifact carries its `BlobRef`, the digest of the raw archive and the normalized entry name.
- Media and HTML entries are marked as quarantined.

Tests: `crates/chatgpt-archive/tests/archive_intake.rs`.
