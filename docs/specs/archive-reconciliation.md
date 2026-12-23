# Archive reconciliation

How several exports of one account become one history. A record that a later export leaves out is never treated as deleted.

## Stored records

- A conversation is one row per account and provider conversation id, however many exports contain it. A project is one row in the same way.
- Every export observes the records and messages that it presented. The observation of a project or conversation holds the digest of the version it presented. One snapshot per distinct version is kept as long as an export presents it.
- Unchanged content adds no revision and announces no fact. A changed conversation keeps its id, gets a new revision, and is announced as `updated`.
- An export with an unchanged conversation observes only its own messages, and no message that only an earlier version held.
- Known limit: a [reparse](archive-reparse.md) of an older export writes its older content into the shared row until a newer export is reparsed.

Tests: `crates/chatgpt-archive/tests/cumulative_exports.rs`.

## Reconciler

`ArchiveReconciler` is a library function that compares parsed snapshots in order. Its tests use it. Planned: the import and reparse paths do not call it yet.

- Conversations, messages, projects, instructions, Canvas documents and assets are identified by their provider id. The digest covers the complete normalized record. A new digest appends a revision, and a known digest reuses its revision. History is never overwritten.
- A record that an earlier snapshot had and a later one lacks gets the observation `MissingFromLatestSnapshot`. Its revisions and its last present observation stay. This never means deletion, lost access or missing bytes.
- A message whose parent is absent, is the message itself, or is in another conversation stays as an orphan. It gets the warning `MissingParent`, `SelfParent` or `CrossConversationParent`. It is not dropped or moved, the warning holds no content, and nobody infers a deletion from it.
- An export without project data keeps its conversations and reports the project relation as unobserved. No project is invented or guessed.

Tests: `crates/chatgpt-archive/tests/archive_reconciliation.rs`.
