# ChatGPT archive documentation

- `ARCHITECTURE.md` — raw-first imports, projects, conversation graphs, assets, completeness, and Compliance.
- `REQUIREMENTS.md` — archive and reconstruction requirements.
- `DOMAIN.md` — exports, projects, conversations, messages, revisions, parts, and assets.
- `INTERFACES.md` — upload/import/events, BlobStore, Knowledge, and portable export boundaries.
- `ENGINEERING_RULES.md` — the detailed rules that `AGENTS.md` points to, by subsystem.
- `DATA_MODEL.md` — `chatgpt_archive` schema.
- `THREAT_MODEL.md` — archive, parser, privacy, content, and Compliance risks.
- `TESTING.md` — fixtures, parser, graph, completeness, and security tests.
- `testing/OWNER_FIXTURE_DISCOVERY.md` — owner-authorized private export discovery and safe golden admission.
- `../tools/export-shape/README.md` — the script that describes the structure of a real export of ChatGPT or Claude without its content.
- `IMPLEMENTATION_PLAN.md` — ordered archive vertical slices.
- `adr/README.md` — decision process.
- `specs/` — how each part behaves today, one file per topic.
- `examples/read-routes/` — an answer of each read route, written by its test.
- `plans/` — the plans of open work. The folder exists only while there is one.

Root: `README.md`, `AGENTS.md`, `DEVELOPMENT.md`, `SECURITY.md`.
