# Portable archive export

The operator command that writes one account's normalized archive to a ZIP file that can be checked without this service.

```
portable-export --tenant <account external ref> --output <file.zip> [--project <id>] [--from <rfc3339>] [--to <rfc3339>]
```

A wrong argument exits 64, a wrong configuration 78, and a failure 1.

## Selection

- Only projects, conversations, assets and provenance of the named account are read. Nothing of another account is ever included.
- `--project` matches one project exactly. `--from` and `--to` are inclusive and compare with the receive time of the export that last held the record.
- The filters apply before anything is rendered or copied. With `--project`, assets are left out.

## Content

| Path | Content |
|---|---|
| `projects/<name>.json`, `projects/<name>.md` | one project |
| `conversations/<name>.json`, `conversations/<name>.md` | one conversation with its messages and all part revisions |
| `assets/<name>` | the bytes of one verified asset |
| `manifest.json` | the list of all other members |

- `<name>` is the provider id with unsafe characters replaced, plus a part of its SHA-256.
- The same stored state gives a byte-identical ZIP. The JSON is canonical and the members have a fixed order.
- The manifest lists every member in path order with its SHA-256, byte length, media type when known, and provenance. It lists each asset without verified bytes as a warning, and no bytes are made up for it.
- Every JSON record carries, and every Markdown file starts with, the digest of the source archive, the parser name and the parser version. The digest and the version come from the newest export of the account and its last import run. The version is `unknown` when that run has none, and the name is always `persisted-normalized-state`. No credential is included.

## Failure

Asset bytes are read through their `BlobRef` and verified. When an asset that is marked verified does not verify, the command fails. The output file appears only after a complete write, so a failure leaves none.

## Planned

- The manifest has a field for the applied filters. The command does not fill it yet.
- Imports store no asset rows yet, so an export holds no asset files today. See [archive-assets-project-evidence.md](archive-assets-project-evidence.md).

Tests: `crates/chatgpt-archive/tests/portable_export.rs`, `services/chatgpt-archive/tests/portable_export_command.rs`.
