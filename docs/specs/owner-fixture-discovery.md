# Owner fixture discovery

How the shape of a real ChatGPT export can become a parser test without private data entering this public repository. The step-by-step process is in [`OWNER_FIXTURE_DISCOVERY.md`](../testing/OWNER_FIXTURE_DISCOVERY.md).

## Private evidence

- A real export is received only in a private place that the owner controls, and only after the owner explicitly allowed it for parser discovery.
- The acquisition mode, receive time, digest, schema signals, access scope and disposition are recorded outside Git.
- The original archive, personal conversations, file names, account ids and embedded assets are never copied into the repository.
- The export passes the production [intake](safe-archive-intake.md) in private storage first.

## Shape of an export

`tools/export-shape/export_shape.py` describes a ChatGPT or Claude export without its content. The owner runs it on their own computer. Its [README](../../tools/export-shape/README.md) specifies the output, the rules for keys and values, and the limits.

- It writes no value of the export, except the values of a short list of keys that also match a strict pattern. An unknown key and a file name become placeholders.
- The owner reads the output before sharing it. The output never enters this repository.
- A shape is no admitted case and does not widen a parser by itself.

## Derived case

- It keeps only the smallest structure that shows the schema variant, and preserves order and unknown variants where they matter.
- All content and ids are synthetic. The case gives the same schema signals, parser selection, record variants and relations as the private source.
- Its manifest names the private evidence record by id. The digest of the source never appears in it or in test output.

## Admission check

```
fixture-admit --candidate <directory>
```

The command only reads. It prints the case id, `admitted` or `rejected`, and the findings in a fixed order. It exits 1 on a rejection and 2 on a wrong argument. It rejects a candidate with one of these faults:

- more than 32 files, a file over 1048576 bytes, more than 4 directory levels, a symlink or a special file;
- a file that is not UTF-8 `.json` or `.md`, or a raw archive such as `.zip`, `.tar`, `.tgz`, `.gz` or `.7z`;
- an email address or one of the markers `sk-`, `bearer `, `account_email`, `owner_email`, `owner_name`, `source_digest`, `original_filename` and `private_path`. The command recognizes no other private value, so the reviews must find those;
- a manifest that is absent, has an unknown field, format or acquisition mode, an invalid identifier or an unsafe path, or does not declare that all values are synthetic;
- an observed structure that is not equal to the expected structure;
- a missing review. The manifest must confirm consent, license, secret scan, personal-data scan, path safety, deterministic comparison, independent review and owner approval.

A rejected candidate never enters the golden tests. The command compares the two structure files of the candidate. The comparison with the private source is a manual step.

## Support claims

- The evidence for the [consumer export](chatgpt-consumer-export.md) is public: descriptions of its files and fields, and fixtures written by hand from them. The parser claims that shape and nothing more. No real export was read, so the first import of the owner is the proof, and its completeness report names what the descriptions missed.
- A difference that a real import shows becomes a fixture only by the procedure above.
- A schema without public evidence stays unsupported until at least one admitted golden runs its detector and parser, including the unknown records and the completeness output. The import then fails and keeps the raw archive.
- A new incompatible shape starts a new private record. It never widens an existing parser declaration.
- Golden output is updated by an explicit choice with a review, and never automatically.

Tests: `crates/chatgpt-archive/tests/fixture_admission.rs`, `crates/chatgpt-archive/tests/golden_fixture_contract.rs`, `services/chatgpt-archive/tests/fixture_admit_command.rs`, `tools/export-shape/test_export_shape.py`.
