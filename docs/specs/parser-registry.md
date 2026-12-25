# Parser registry

Which parser reads an archive. The registry decides from the inspected structure and never guesses.

## Registration

- A parser declares a stable name, a version, the acquisition modes it accepts, the file names that must be in the archive, and the file names that must not be.
- Registering the same name and version twice is refused (`DuplicateIdentity`), and the first registration stays selectable.
- The service registers two parsers, and the marker file `ratatoskr-synthetic-export.json` decides between them. [`synthetic-conversations`](synthetic-conversations-parser.md) needs the marker. [`chatgpt-consumer-export`](chatgpt-consumer-export.md) takes every other archive and decides from the content whether it is the export.
- No real export can hold the marker. The provider chooses the names of its own files, and it puts a file id before the name that a person gave a file. The marker selects a parser and gives no other right.

## Automatic selection

An import passes the inventory and the acquisition mode. No parser runs unless exactly one declaration matches.

| Outcome | When |
|---|---|
| `Selected` | exactly one parser matches; carries its name and version |
| `Unsupported` | none matches; the raw archive stays for a later parser version |
| `Ambiguous` | several match, also when they are two versions of one parser; names all of them |

`Unsupported` and `Ambiguous` end the import as `failed`, as [import-state.md](import-state.md) says.

## Operator lookup

[Reparse](archive-reparse.md) and [parser migration](parser-version-migration.md) name an exact version.

- Exact lookup returns that one parser without automatic selection. It refuses a parser whose modes, required files or refused files do not match the archive.
- The list of compatible versions is in a fixed order, whatever the order of registration: by name, then by version part, with numeric parts compared as numbers.
- Neither lookup changes automatic selection.

Tests: `crates/chatgpt-archive/tests/parser_registry.rs`.
