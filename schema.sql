-- The first version of the chatgpt_archive schema, owned by ratatoskr-chatgpt.
--
-- Development status: one version only, no migrations. This file is edited in
-- place while no database has to survive a change; `apply_schema` embeds it
-- into the binary and runs it inside one advisory-locked transaction.
--
-- Rules this file obeys (AGENTS.md):
-- - every statement is idempotent, so application is repeatable;
-- - normalized projections stay separable from raw evidence (`raw_records`);
-- - graph relationships are first-class (parent messages, relations);
-- - blob bytes are referenced by fleet BlobRef JSON, never stored inline;
-- - completeness is explicit and conservative.

CREATE SCHEMA IF NOT EXISTS chatgpt_archive;

-- One row: when this definition was applied first. A file of the blob store from before that time
-- belongs to an earlier database, whose rows this one does not have.
CREATE TABLE IF NOT EXISTS chatgpt_archive.database_origin (
    singleton     BOOLEAN PRIMARY KEY DEFAULT true CHECK (singleton),
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    -- When the last complete pass of the blob sweep began. In a restored database it is as old as
    -- the backup.
    last_sweep_at TIMESTAMPTZ
);
INSERT INTO chatgpt_archive.database_origin DEFAULT VALUES ON CONFLICT DO NOTHING;

-- The ChatGPT account or workspace an archive belongs to.
CREATE TABLE IF NOT EXISTS chatgpt_archive.accounts (
    id              UUID PRIMARY KEY,
    external_kind   TEXT NOT NULL CHECK (external_kind IN ('personal', 'team_workspace', 'enterprise_workspace', 'edu_workspace')),
    external_ref    TEXT,
    display_label   TEXT,
    first_seen_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_seen_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT accounts_external_ref_unique UNIQUE (external_kind, external_ref)
);

-- One received provider archive or compliance feed. The immutable original
-- lives in BlobStore; this row carries its reference and provenance.
-- Digest uniqueness is per tenant: two accounts may hold equal bytes as
-- separate exports while BlobStore deduplicates storage by content address.
CREATE TABLE IF NOT EXISTS chatgpt_archive.exports (
    id                UUID PRIMARY KEY,
    ai_archive_id     UUID NOT NULL,
    account_id        UUID NOT NULL REFERENCES chatgpt_archive.accounts (id),
    acquisition_mode  TEXT NOT NULL CHECK (acquisition_mode IN ('consumer_export', 'edu_export', 'compliance_log', 'manual_capture')),
    blob_ref          JSONB NOT NULL,
    sha256_hex        CHAR(64) NOT NULL,
    byte_length       BIGINT NOT NULL CHECK (byte_length >= 0),
    received_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    import_started_at TIMESTAMPTZ,
    CONSTRAINT exports_digest_per_account_unique UNIQUE (account_id, sha256_hex)
);
-- Each index stands behind a look at the catalogue. CREATE INDEX IF NOT EXISTS locks the table
-- against writers even when the index is there, and the lock lasts until the application ends, which
-- deadlocks with a running import.
DO $$ BEGIN IF to_regclass('chatgpt_archive.exports_listing') IS NULL THEN
    CREATE INDEX exports_listing
        ON chatgpt_archive.exports (account_id, received_at DESC);
END IF; END $$;

-- Durable state machine runs for one export. A run exists before its export
-- row materializes (nullable link); digest evidence lands at `hashed`.
-- The parser version stays unset until a parser has touched the run.
CREATE TABLE IF NOT EXISTS chatgpt_archive.import_runs (
    id              UUID PRIMARY KEY,
    export_id       UUID REFERENCES chatgpt_archive.exports (id),
    account_ref     TEXT,
    acquisition_mode TEXT,
    media_type      TEXT,
    parser_name     TEXT,
    parser_version  TEXT,
    schema_id       TEXT,
    state           TEXT NOT NULL CHECK (state IN ('received', 'hashed', 'stored', 'inspected', 'parsed', 'reconciled', 'completed', 'partial', 'failed', 'duplicate', 'quarantined', 'cancelled')),
    correlation_id  UUID,
    sha256_hex      CHAR(64),
    byte_length     BIGINT CHECK (byte_length IS NULL OR byte_length >= 0),
    started_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    -- Written before an attempt starts, so an archive that ends the process still goes behind
    -- the others.
    attempt_count   INTEGER NOT NULL DEFAULT 0 CHECK (attempt_count >= 0),
    next_attempt_at TIMESTAMPTZ,
    finished_at     TIMESTAMPTZ
);
DO $$ BEGIN IF to_regclass('chatgpt_archive.import_runs_export') IS NULL THEN
    CREATE INDEX import_runs_export ON chatgpt_archive.import_runs (export_id);
END IF; END $$;

-- One Platform operation bound to one durable local import. Raw receipt
-- creates this correlation, while only import completion creates its outbox
-- report. Several operations may reuse the same immutable export/import.
CREATE TABLE IF NOT EXISTS chatgpt_archive.platform_operation_imports (
    operation_id      UUID PRIMARY KEY,
    import_run_id     UUID NOT NULL REFERENCES chatgpt_archive.import_runs (id),
    export_id         UUID NOT NULL REFERENCES chatgpt_archive.exports (id),
    created_at        TIMESTAMPTZ NOT NULL DEFAULT now(),
    reported_at       TIMESTAMPTZ
);

-- Cancels of Platform that are not applied yet. Platform sends every cancel to every service, so an
-- operation can be unknown here for good: there is no foreign key, and such a row goes after a day.
CREATE TABLE IF NOT EXISTS chatgpt_archive.operation_cancels (
    operation_id UUID PRIMARY KEY,
    tenant_ref   TEXT NOT NULL,
    requested_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Projects observed in exports; components arrive as later columns/tables, in place.
CREATE TABLE IF NOT EXISTS chatgpt_archive.projects (
    id                 UUID PRIMARY KEY,
    account_id         UUID REFERENCES chatgpt_archive.accounts (id),
    external_id        TEXT NOT NULL,
    title              TEXT,
    description        TEXT,
    instructions       TEXT,
    archived_observed  BOOLEAN NOT NULL DEFAULT FALSE,
    first_seen_export  UUID REFERENCES chatgpt_archive.exports (id),
    last_seen_export   UUID REFERENCES chatgpt_archive.exports (id),
    -- The parser release that last wrote this project's content. A newer release that
    -- reads identical content leaves the stamp, and so the content digest, unchanged.
    parser_name        TEXT,
    parser_version     TEXT,
    -- The digest of the content the row holds now. The row is the current version of the
    -- record; `entity_versions` keeps the version each retained export presented.
    content_digest     TEXT,
    created_at         TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at         TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (account_id, external_id)
);
DO $$ BEGIN IF to_regclass('chatgpt_archive.projects_listing') IS NULL THEN
    CREATE INDEX projects_listing
        ON chatgpt_archive.projects (account_id, created_at DESC, id DESC);
END IF; END $$;

-- Conversations are graphs, not lists: parent links live on messages.
CREATE TABLE IF NOT EXISTS chatgpt_archive.conversations (
    id                 UUID PRIMARY KEY,
    project_id         UUID REFERENCES chatgpt_archive.projects (id),
    account_id         UUID REFERENCES chatgpt_archive.accounts (id),
    external_id        TEXT NOT NULL,
    title              TEXT,
    conversation_kind  TEXT NOT NULL DEFAULT 'standard' CHECK (conversation_kind IN ('standard', 'temporary', 'branch', 'unknown')),
    first_seen_export  UUID REFERENCES chatgpt_archive.exports (id),
    last_seen_export   UUID REFERENCES chatgpt_archive.exports (id),
    -- Instants the provider stated. Never inferred from import time; the row's own
    -- created_at and updated_at below are the archive's clock.
    provider_created_at TIMESTAMPTZ,
    provider_updated_at TIMESTAMPTZ,
    -- The place in the listing of the owner: the provider creation time at the first import, or the
    -- time of that import. It never changes, so a walk through pages is stable.
    listed_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    -- The provider id of the last message of the branch that the provider showed.
    current_external_message_id TEXT,
    -- The parser release that last wrote this conversation's messages.
    parser_name        TEXT,
    parser_version     TEXT,
    -- The digest of the content the row holds now (see `projects.content_digest`).
    content_digest     TEXT,
    created_at         TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at         TIMESTAMPTZ NOT NULL DEFAULT now(),
    -- One record per provider conversation id for an account, however many cumulative exports
    -- contain it (XR-021 CONTRACTS.md R3-06). Every export that holds it observes this row.
    UNIQUE (account_id, external_id)
);
DO $$ BEGIN IF to_regclass('chatgpt_archive.conversations_listing') IS NULL THEN
    CREATE INDEX conversations_listing
        ON chatgpt_archive.conversations (account_id, listed_at DESC, id DESC);
END IF; END $$;
DO $$ BEGIN IF to_regclass('chatgpt_archive.conversations_project_listing') IS NULL THEN
    CREATE INDEX conversations_project_listing
        ON chatgpt_archive.conversations (project_id, listed_at DESC, id DESC);
END IF; END $$;

CREATE TABLE IF NOT EXISTS chatgpt_archive.messages (
    id                 UUID PRIMARY KEY,
    conversation_id    UUID NOT NULL REFERENCES chatgpt_archive.conversations (id),
    external_id        TEXT,
    parent_message_id  UUID REFERENCES chatgpt_archive.messages (id),
    role               TEXT NOT NULL CHECK (role IN ('system', 'user', 'assistant', 'tool', 'internal', 'unknown')),
    model_slug         TEXT,
    generation_index   INTEGER,
    -- Position in the provider's presentation order within the conversation.
    source_ordinal     INTEGER,
    interrupted        BOOLEAN NOT NULL DEFAULT FALSE,
    created_at         TIMESTAMPTZ,
    updated_at         TIMESTAMPTZ,
    provider_metadata  JSONB NOT NULL DEFAULT '{}'::jsonb,
    -- The revision of `content_parts` that the message shows now. A message without parts has no
    -- part of this revision.
    content_revision   INTEGER NOT NULL DEFAULT 0,
    UNIQUE (conversation_id, external_id)
);
DO $$ BEGIN IF to_regclass('chatgpt_archive.messages_reading') IS NULL THEN
    CREATE INDEX messages_reading ON chatgpt_archive.messages
        (conversation_id, (COALESCE(source_ordinal, 2147483647)), id);
END IF; END $$;

-- Edits and regenerated responses: one message may carry several content
-- revisions across exports.
CREATE TABLE IF NOT EXISTS chatgpt_archive.message_relations (
    id                  UUID PRIMARY KEY,
    from_message_id     UUID NOT NULL REFERENCES chatgpt_archive.messages (id),
    to_message_id       UUID NOT NULL REFERENCES chatgpt_archive.messages (id),
    relation_kind       TEXT NOT NULL CHECK (relation_kind IN ('edit_of', 'regeneration_of', 'continues', 'cites', 'tool_output_of', 'unknown')),
    observed_in_export  UUID REFERENCES chatgpt_archive.exports (id),
    UNIQUE (from_message_id, to_message_id, relation_kind)
);

-- Typed heterogeneous content parts with their position inside one revision
-- of a message. Unknown variants land here too, never discarded.
CREATE TABLE IF NOT EXISTS chatgpt_archive.content_parts (
    id               UUID PRIMARY KEY,
    message_id       UUID NOT NULL REFERENCES chatgpt_archive.messages (id),
    revision         INTEGER NOT NULL DEFAULT 0,
    ordinal          INTEGER NOT NULL,
    part_kind        TEXT NOT NULL CHECK (part_kind IN ('text', 'markdown', 'image', 'file', 'code', 'citation', 'tool_call', 'tool_result', 'thinking', 'context', 'artifact', 'canvas', 'unknown')),
    payload          JSONB NOT NULL,
    blob_ref         JSONB,
    UNIQUE (message_id, revision, ordinal)
);

-- Uploaded and generated files whose bytes may or may not be archived: one row per provider file
-- id for an account. The observation of an export names the digest of the bytes it held.
CREATE TABLE IF NOT EXISTS chatgpt_archive.assets (
    id               UUID PRIMARY KEY,
    account_id       UUID REFERENCES chatgpt_archive.accounts (id),
    external_id      TEXT NOT NULL,
    asset_kind       TEXT NOT NULL DEFAULT 'unknown' CHECK (asset_kind IN ('uploaded_file', 'generated_image', 'generated_file', 'canvas_document', 'unknown')),
    provider_name    TEXT,
    media_type       TEXT,
    byte_length      BIGINT CHECK (byte_length IS NULL OR byte_length >= 0),
    sha256_hex       CHAR(64),
    blob_ref         JSONB,
    locally_backed_up BOOLEAN NOT NULL DEFAULT FALSE,
    observed_in      UUID REFERENCES chatgpt_archive.exports (id),
    UNIQUE (account_id, external_id)
);

-- Revisions of any normalized entity across repeated snapshots.
CREATE TABLE IF NOT EXISTS chatgpt_archive.revisions (
    id                UUID PRIMARY KEY,
    entity_table      TEXT NOT NULL,
    entity_id         UUID NOT NULL,
    revision_number   INTEGER NOT NULL,
    observed_in       UUID NOT NULL REFERENCES chatgpt_archive.exports (id),
    payload           JSONB NOT NULL,
    recorded_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (entity_table, entity_id, revision_number)
);

-- Provider records the current parser does not understand yet, preserved
-- losslessly for reprocessing under a newer parser version.
CREATE TABLE IF NOT EXISTS chatgpt_archive.raw_records (
    id           UUID PRIMARY KEY,
    export_id    UUID NOT NULL REFERENCES chatgpt_archive.exports (id),
    record_path  TEXT NOT NULL,
    record_kind  TEXT NOT NULL DEFAULT 'unknown',
    payload      JSONB NOT NULL,
    recorded_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Explicit many-to-many provenance. First/last-seen columns are projections;
-- only these observations can prove that an entity remains evidenced by a
-- retained raw export during scoped privacy deletion.
CREATE TABLE IF NOT EXISTS chatgpt_archive.export_entity_observations (
    export_id      UUID NOT NULL REFERENCES chatgpt_archive.exports (id) ON DELETE CASCADE,
    entity_kind    TEXT NOT NULL CHECK (entity_kind IN ('project', 'conversation', 'message', 'asset')),
    entity_id      UUID NOT NULL,
    observed_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    -- The digest of the version of a project or conversation this export presented, which names
    -- a row of `entity_versions`. For an asset it is the SHA-256 of the bytes that the export
    -- held, and null when it only named the file. Null for messages.
    content_digest TEXT,
    CONSTRAINT export_observation_identity_unique UNIQUE (export_id, entity_kind, entity_id)
);

-- The content each export presented for a project or conversation, one row per distinct
-- content. The shared row of the record holds only the current version, so this is what a
-- privacy deletion restores a record from when the export that wrote the current version is
-- deleted (XR-021 CONTRACTS.md R3-06). A version lives exactly as long as an export observes
-- its digest; the deletion removes the rest, so no content of a deleted export survives here.
CREATE TABLE IF NOT EXISTS chatgpt_archive.entity_versions (
    entity_kind     TEXT NOT NULL CHECK (entity_kind IN ('project', 'conversation')),
    entity_id       UUID NOT NULL,
    content_digest  TEXT NOT NULL,
    snapshot        JSONB NOT NULL,
    recorded_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (entity_kind, entity_id, content_digest)
);

-- Extracted bytes remain separate from the immutable provider-original
-- archive. Their ordinal is an internal identity and filenames never become
-- storage paths or deletion-report fields.
CREATE TABLE IF NOT EXISTS chatgpt_archive.extracted_artifacts (
    id                UUID PRIMARY KEY,
    export_id         UUID NOT NULL REFERENCES chatgpt_archive.exports (id) ON DELETE CASCADE,
    artifact_ordinal  INTEGER NOT NULL CHECK (artifact_ordinal >= 0),
    artifact_kind     TEXT NOT NULL CHECK (artifact_kind IN ('entry', 'asset', 'manifest', 'unknown')),
    blob_ref          JSONB NOT NULL,
    sha256_hex        CHAR(64) NOT NULL,
    byte_length       BIGINT NOT NULL CHECK (byte_length >= 0),
    recorded_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT extracted_artifact_identity_unique UNIQUE (export_id, artifact_ordinal)
);

-- What was and was not present in one import run.
CREATE TABLE IF NOT EXISTS chatgpt_archive.completeness_reports (
    id                UUID PRIMARY KEY,
    import_run_id     UUID NOT NULL REFERENCES chatgpt_archive.import_runs (id),
    status            TEXT NOT NULL CHECK (status IN ('complete', 'conversations_complete', 'structurally_partial', 'assets_partial', 'unknown', 'failed_validation')),
    counts            JSONB NOT NULL DEFAULT '{}'::jsonb,
    warnings          JSONB NOT NULL DEFAULT '[]'::jsonb,
    -- The named holes of the import, as contract `AiGap` entries.
    gaps              JSONB NOT NULL DEFAULT '[]'::jsonb,
    missing_assets    INTEGER NOT NULL DEFAULT 0,
    unknown_variants  INTEGER NOT NULL DEFAULT 0,
    produced_at       TIMESTAMPTZ NOT NULL DEFAULT now()
);

DO $$ BEGIN IF to_regclass('chatgpt_archive.completeness_reports_import_run_unique') IS NULL THEN
    CREATE UNIQUE INDEX completeness_reports_import_run_unique
        ON chatgpt_archive.completeness_reports (import_run_id);
END IF; END $$;

-- Explicit deletion evidence only. Absence from a snapshot never lands here.
CREATE TABLE IF NOT EXISTS chatgpt_archive.tombstones (
    id                UUID PRIMARY KEY,
    entity_table      TEXT NOT NULL,
    external_id       TEXT NOT NULL,
    reason            TEXT NOT NULL CHECK (reason IN ('provider_deletion_event', 'compliance_event', 'reconciliation_policy', 'access_lost', 'user_requested')),
    evidence_ref      TEXT NOT NULL,
    recorded_at       TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Transactional outbox: archive events awaiting publication.
CREATE TABLE IF NOT EXISTS chatgpt_archive.outbox_events (
    id              BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    event_type      TEXT NOT NULL,
    aggregate_id    UUID NOT NULL,
    tenant_id       UUID,
    export_id       UUID REFERENCES chatgpt_archive.exports (id) ON DELETE CASCADE,
    payload         JSONB NOT NULL,
    correlation_id  UUID,
    deduplication_key TEXT,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    published_at    TIMESTAMPTZ,
    -- Publication retries: a refused row backs off without starving the rows behind it.
    attempt_count   INTEGER NOT NULL DEFAULT 0,
    last_error      TEXT,
    next_attempt_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    -- A permanent delivery failure (the envelope is larger than the broker accepts). The row is
    -- kept as evidence, never retried, and never makes the service not ready (XR-021
    -- CONTRACTS.md R2-04 rule 2). A transient failure never sets this column.
    undeliverable_at TIMESTAMPTZ,
    -- Knowledge's acknowledgement of a deletion tombstone (XR-021 CONTRACTS.md R5-11). Only rows
    -- of `ai_archive.subject.tombstoned.v1` use these four columns. The pump re-sends a published
    -- tombstone when `next_resend_at` passes and `acknowledged_at` is still null, backing the
    -- interval off by `resend_count`; the consumer of the acknowledgements sets `acknowledged_at`.
    acknowledged_at TIMESTAMPTZ,
    ack_outcome     TEXT CHECK (ack_outcome IN ('applied', 'refused')),
    resend_count    INTEGER NOT NULL DEFAULT 0,
    next_resend_at  TIMESTAMPTZ,
    -- The stream sequence of EVERY broker acknowledgement the pump received for this row,
    -- ascending and without duplicates (XR-021 CONTRACTS.md R6-03 rule 1, which replaces the single
    -- sequence of R5-12). A republish after the stream's duplicate window is a second copy with a
    -- second sequence; a duplicate acknowledgement carries the original and adds nothing. A
    -- deletion reads the array in the statement that deletes the row and asks Edge to erase every
    -- one of those stream messages. The pump writes it in the transaction that holds the row lock.
    published_stream_seqs BIGINT[] NOT NULL DEFAULT '{}',
    -- The payload is always the complete event envelope. The publisher maps the type to a
    -- subject through a closed table, so a type outside this list could never be delivered.
    CONSTRAINT outbox_event_type_closed CHECK (event_type IN (
        'platform.operation.reported.v1',
        'ai_archive.archive.imported.v1',
        'ai_archive.conversation.added.v1',
        'ai_archive.conversation.updated.v1',
        'ai_archive.project.added.v1',
        'ai_archive.project.updated.v1',
        'ai_archive.artifact.added.v1',
        'ai_archive.artifact.updated.v1',
        'ai_archive.subject.tombstoned.v1',
        'platform.stream_erasure.requested.v1'
    ))
);

DO $$ BEGIN IF to_regclass('chatgpt_archive.outbox_deduplication_key_unique') IS NULL THEN
    CREATE UNIQUE INDEX outbox_deduplication_key_unique
        ON chatgpt_archive.outbox_events (deduplication_key)
        WHERE deduplication_key IS NOT NULL;
END IF; END $$;

-- The pump's resend selection and the acknowledgement lookup touch tombstone rows only.
DO $$ BEGIN IF to_regclass('chatgpt_archive.outbox_tombstone_resend') IS NULL THEN
    CREATE INDEX outbox_tombstone_resend
        ON chatgpt_archive.outbox_events (next_resend_at)
        WHERE event_type = 'ai_archive.subject.tombstoned.v1'
          AND published_at IS NOT NULL AND acknowledged_at IS NULL;
END IF; END $$;

DO $$ BEGIN IF to_regclass('chatgpt_archive.outbox_tombstone_event_id') IS NULL THEN
    CREATE INDEX outbox_tombstone_event_id
        ON chatgpt_archive.outbox_events ((payload ->> 'event_id'))
        WHERE event_type = 'ai_archive.subject.tombstoned.v1';
END IF; END $$;

DO $$ BEGIN IF to_regclass('chatgpt_archive.outbox_operation_report_once') IS NULL THEN
    CREATE UNIQUE INDEX outbox_operation_report_once
        ON chatgpt_archive.outbox_events (event_type, aggregate_id)
        WHERE event_type = 'platform.operation.reported.v1';
END IF; END $$;

-- The owner each announced subject was told to Knowledge under (XR-021 CONTRACTS.md R5-06). A row
-- is written in the transaction that enqueues the fact announcing the subject, so a deletion
-- addresses its tombstones to the owner the subject was announced under and never to the live
-- Platform account mapping. There is deliberately no reference to `exports`: deleting an export
-- must not remove the record of what was announced. The rows of an account go with the account.
CREATE TABLE IF NOT EXISTS chatgpt_archive.announced_subjects (
    subject_kind  TEXT NOT NULL CHECK (subject_kind IN ('archive', 'conversation', 'project')),
    subject_id    TEXT NOT NULL,
    ai_archive_id UUID NOT NULL,
    owner_ref     TEXT NOT NULL CHECK (owner_ref ~ '^user:[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'),
    account_id    UUID NOT NULL REFERENCES chatgpt_archive.accounts (id) ON DELETE CASCADE,
    announced_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (subject_kind, subject_id, owner_ref)
);

-- The messages that a consumer has finished, so that a redelivery changes nothing. This is the
-- definition of `ratatoskr-service-runtime`, which reads and writes the table and deletes a row
-- after 8 days. It holds no content and names no tenant.
CREATE TABLE IF NOT EXISTS chatgpt_archive.inbox (
    consumer    TEXT NOT NULL,
    message_id  UUID NOT NULL,
    subject     TEXT NOT NULL,
    outcome     TEXT NOT NULL,
    consumed_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    CONSTRAINT inbox_message_is_consumed_once PRIMARY KEY (consumer, message_id),
    CONSTRAINT inbox_outcome_is_known CHECK (outcome IN ('applied', 'skipped', 'rejected'))
);

-- Durable, tenant-owned privacy workflow state. The tenant identity remains
-- after tenant erasure as an opaque internal UUID, so these rows deliberately
-- do not reference the account row that the operation may delete.
CREATE TABLE IF NOT EXISTS chatgpt_archive.privacy_deletion_requests (
    id                 UUID PRIMARY KEY,
    tenant_id          UUID NOT NULL,
    scope_kind         TEXT NOT NULL CHECK (scope_kind IN ('archive', 'conversation', 'tenant')),
    scope_id           UUID,
    -- planned: nothing removed. purging: the rows are gone and the listed bytes are being
    -- erased. completed: audit written, items dropped.
    status             TEXT NOT NULL CHECK (status IN ('planned', 'purging', 'completed', 'failed')),
    correlation_id     UUID,
    completion_report  JSONB,
    error_code         TEXT,
    -- The content-free evidence blob, stored before any row is removed.
    evidence_ref       JSONB,
    -- When the rows were removed; the observation instant of the tombstones.
    rows_removed_at    TIMESTAMPTZ,
    requested_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    completed_at       TIMESTAMPTZ,
    CONSTRAINT privacy_deletion_scope_shape CHECK (
        (scope_kind = 'tenant' AND scope_id IS NULL)
        OR (scope_kind IN ('archive', 'conversation') AND scope_id IS NOT NULL)
    )
);

CREATE TABLE IF NOT EXISTS chatgpt_archive.privacy_deletion_items (
    request_id     UUID NOT NULL REFERENCES chatgpt_archive.privacy_deletion_requests (id) ON DELETE CASCADE,
    ordinal        INTEGER NOT NULL CHECK (ordinal >= 0),
    category       TEXT NOT NULL,
    opaque_id      TEXT NOT NULL,
    action         TEXT NOT NULL CHECK (action IN ('erase', 'remove', 'retain_shared', 'retain_evidenced', 'emit_tombstone')),
    state          TEXT NOT NULL DEFAULT 'planned' CHECK (state IN ('planned', 'purged', 'retained', 'finalized', 'failed')),
    blob_ref       JSONB,
    error_code     TEXT,
    PRIMARY KEY (request_id, ordinal),
    CONSTRAINT privacy_deletion_request_item_identity_unique UNIQUE (request_id, category, opaque_id, action)
);

CREATE TABLE IF NOT EXISTS chatgpt_archive.privacy_deletion_audits (
    id               UUID PRIMARY KEY,
    request_id       UUID NOT NULL REFERENCES chatgpt_archive.privacy_deletion_requests (id),
    tenant_id        UUID NOT NULL,
    scope_kind       TEXT NOT NULL CHECK (scope_kind IN ('archive', 'conversation', 'tenant')),
    category_counts  JSONB NOT NULL,
    outcome          TEXT NOT NULL CHECK (outcome IN ('completed', 'failed')),
    evidence_ref     JSONB NOT NULL,
    correlation_id   UUID,
    completed_at     TIMESTAMPTZ NOT NULL,
    CONSTRAINT privacy_deletion_audit_request_unique UNIQUE (request_id)
);

-- Applied reparse results are immutable and keyed by every input fingerprint.
-- Dry runs never insert here.
CREATE TABLE IF NOT EXISTS chatgpt_archive.reparse_runs (
    id                            UUID PRIMARY KEY,
    tenant_id                     UUID NOT NULL,
    export_id                     UUID NOT NULL REFERENCES chatgpt_archive.exports (id),
    parser_name                   TEXT NOT NULL,
    parser_version                TEXT NOT NULL,
    raw_sha256_hex                CHAR(64) NOT NULL,
    registry_fingerprint          CHAR(64) NOT NULL,
    input_projection_fingerprint  CHAR(64) NOT NULL,
    status                        TEXT NOT NULL CHECK (status IN ('applied', 'unchanged', 'failed')),
    report                        JSONB NOT NULL,
    correlation_id                UUID,
    started_at                    TIMESTAMPTZ NOT NULL DEFAULT now(),
    completed_at                  TIMESTAMPTZ,
    CONSTRAINT reparse_execution_identity_unique UNIQUE (
        export_id, parser_name, parser_version, raw_sha256_hex,
        registry_fingerprint, input_projection_fingerprint
    )
);

CREATE TABLE IF NOT EXISTS chatgpt_archive.parser_migration_reports (
    id                    UUID PRIMARY KEY,
    tenant_id             UUID NOT NULL,
    operation_key         UUID NOT NULL,
    parser_name           TEXT NOT NULL,
    parser_version        TEXT NOT NULL,
    dry_run               BOOLEAN NOT NULL,
    status                TEXT NOT NULL CHECK (status IN ('planned', 'completed', 'partial', 'failed')),
    report                JSONB NOT NULL,
    correlation_id        UUID,
    started_at            TIMESTAMPTZ NOT NULL DEFAULT now(),
    completed_at          TIMESTAMPTZ,
    CONSTRAINT parser_migration_operation_identity_unique UNIQUE (tenant_id, operation_key)
);
