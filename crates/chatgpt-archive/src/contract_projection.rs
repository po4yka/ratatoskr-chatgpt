//! Projects the persisted import into the `ai_archive.*` facts Knowledge consumes.
//!
//! The projection reads rows back out of the owned schema inside the transaction
//! that persisted them (XR-021 CONTRACTS.md section S07), so a fact can never
//! describe anything the archive does not durably hold. It never reuses the
//! in-memory parse. Identities are the persisted Ratatoskr UUIDs, content digests
//! come only from [`AiConversation::compute_content_digest`], and the owner is the
//! Platform user resolved by [`OwnerResolver`].
//!
//! Conversations are projected one at a time, because together they can be larger than the
//! memory of the process. This projection is verified only with synthetic exports.

mod attachments;
mod messages;
mod reannounce;
mod restate;
mod texts;

pub(crate) use reannounce::{Deletion, Survivors, find_survivors, reannounce};
pub(crate) use restate::{Family, Restatement, restate};

use reannounce::retained_conversation;

use ratatoskr_ai_archive_contracts::{
    AiArchiveCompleteness, AiArchiveImport, AiArchiveProvenance, AiCompletenessReport,
    AiConversation, AiConversationAdded, AiConversationUpdated, AiGap, AiProject, AiProjectAdded,
    AiProjectUpdated, AiProvider, AiTitle, ParserName, ParserVersion,
};
use ratatoskr_identifiers::{
    AiArchiveId, AiConversationId, AiProjectId, BlobRef, ContentDigest, DigestAlgorithm, DigestHex,
    EntityLocalId, Extensions, TenantRef, WireTimestamp, canonical_json,
};
use sha2::Digest as _;
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use crate::ParserId;
use crate::outbox::{NormalizedArchiveEvent, OutboxPlacement};
use crate::owner::OwnerResolver;
use crate::pg_instant::wire_instant;

type Tx<'a> = Transaction<'a, Postgres>;

/// Why a fact projection could not complete without exposing archive content.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ProjectionError {
    /// Owned persistence failed.
    #[error("fact projection persistence failed")]
    Store(#[from] sqlx::Error),
    /// A durable value could not be encoded or decoded.
    #[error("fact projection evidence encoding failed")]
    Encode(#[from] serde_json::Error),
    /// A fact could not be constructed or stored.
    #[error("fact projection event failed")]
    Event(#[from] crate::OutboxError),
    /// The bytes of an attachment could not be read.
    #[error("the bytes of an attachment could not be read")]
    Blob(#[from] crate::BlobStoreError),
    /// A persisted value contradicts the contract it must satisfy.
    #[error("a persisted value cannot be represented by the archive contract")]
    Unrepresentable,
}

/// Whether the import head is emitted when no entity changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HeadPolicy {
    /// The first import of an export always announces its head.
    Always,
    /// A reparse announces its head when the completeness of the archive changed, and together with
    /// a changed entity.
    WithNews,
}

/// Where the text of attachments comes from, and how much of it a fact can hold.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FactContent<'a> {
    pub(crate) blobs: &'a crate::BlobStore,
    /// The largest serialized envelope that may be enqueued (XR-021 CONTRACTS.md R2-04 rule 4).
    pub(crate) max_event_bytes: u64,
}

/// The import a projection describes.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FactScope<'a> {
    pub(crate) archive_id: Uuid,
    pub(crate) export_id: Uuid,
    pub(crate) account_id: Uuid,
    pub(crate) parser: &'a ParserId,
    pub(crate) head: HeadPolicy,
    pub(crate) content: FactContent<'a>,
}

/// What one projection did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ProjectionOutcome {
    /// Facts newly enqueued.
    pub(crate) enqueued: usize,
    /// Facts left out because their envelope exceeds the configured limit. The caller reports
    /// them in the same transaction so the user is told the truth.
    pub(crate) too_large: u32,
    /// Conversations whose fact holds not all the text of their attachments. No subject is lost, so
    /// this names no gap.
    pub(crate) attachments_too_large: u32,
}

/// One fact built from rows, with the digest that decides whether it is news.
struct Candidate {
    event: NormalizedArchiveEvent,
    digest: ContentDigest,
    /// The export that a deletion takes the fact away with.
    export_id: Uuid,
    /// The outbox row of the fact that this one replaces. It makes a content that comes back after
    /// another one a new fact.
    previous_fact: Option<i64>,
}

/// Enqueues the facts of one persisted import, in contract order, and returns how
/// many rows were added and how many facts were too large to add.
///
/// Order: `archive.imported`, then each project, then each conversation. An entity
/// is `added` when no earlier fact exists for its identity, `updated` when its
/// content digest changed, and absent when it did not. An account without a
/// Platform mapping emits nothing at all. A fact whose serialized envelope exceeds
/// `scope.content.max_event_bytes` is counted and not enqueued: only the text of attachments is ever
/// left out of a fact.
///
/// # Errors
///
/// Returns [`ProjectionError`] when rows cannot be read or a fact cannot be built.
pub(crate) async fn project_import_facts(
    transaction: &mut Tx<'_>,
    owners: &OwnerResolver,
    scope: &FactScope<'_>,
) -> Result<ProjectionOutcome, ProjectionError> {
    let Some(owner) = owners
        .owner_of_account(transaction, scope.account_id)
        .await?
    else {
        tracing::info!(
            reason = "account_without_platform_mapping",
            "ai_archive facts were not emitted"
        );
        return Ok(ProjectionOutcome::default());
    };
    let (import, head_digest) = load_import(transaction, scope, owner).await?;
    let provenance = AiArchiveProvenance::from_import(&import);
    let mut queue = FactQueue {
        scope,
        head: Some(Candidate {
            event: NormalizedArchiveEvent::archive_imported(&import)?,
            digest: head_digest,
            export_id: scope.export_id,
            previous_fact: None,
        }),
        outcome: ProjectionOutcome::default(),
    };
    if scope.head == HeadPolicy::Always || !completeness_is_announced(transaction, &import).await? {
        queue.push_head(transaction).await?;
    }
    for project in project_candidates(transaction, scope, &provenance).await? {
        queue.push(transaction, project).await?;
    }
    for row in messages::conversation_rows(transaction, scope.export_id).await? {
        let fact = conversation_fact(transaction, row, &provenance, &scope.content).await?;
        queue
            .push_conversation(transaction, fact, scope.export_id, import.imported_at)
            .await?;
    }
    // An archive can hold the files of a conversation that came without them. The archive that holds
    // the conversation stays its evidence.
    let files = observed_files(transaction, scope.export_id).await?;
    let completed =
        messages::conversations_with(transaction, scope.account_id, &files, Some(scope.export_id))
            .await?;
    for row in messages::conversation_rows_of(transaction, &completed).await? {
        let known =
            retained_conversation(transaction, import.imported_at, row, &scope.content).await?;
        if let Some((evidence, fact)) = known {
            queue
                .push_conversation(transaction, fact, evidence.export_id, import.imported_at)
                .await?;
        }
    }
    Ok(queue.outcome)
}

/// Enqueues facts in contract order: the head goes before the first other fact.
struct FactQueue<'a> {
    scope: &'a FactScope<'a>,
    head: Option<Candidate>,
    outcome: ProjectionOutcome,
}

impl FactQueue<'_> {
    async fn push_head(&mut self, transaction: &mut Tx<'_>) -> Result<(), ProjectionError> {
        match self.head.take() {
            Some(head) => self.enqueue(transaction, head).await,
            None => Ok(()),
        }
    }

    async fn push(
        &mut self,
        transaction: &mut Tx<'_>,
        candidate: Candidate,
    ) -> Result<(), ProjectionError> {
        self.push_head(transaction).await?;
        self.enqueue(transaction, candidate).await
    }

    /// Enqueues the fact of a conversation, unless it says what was announced last.
    async fn push_conversation(
        &mut self,
        transaction: &mut Tx<'_>,
        fact: ConversationFact,
        export_id: Uuid,
        occurred_at: WireTimestamp,
    ) -> Result<(), ProjectionError> {
        if fact.attachments_too_large {
            self.outcome.attachments_too_large += 1;
        }
        match conversation_candidate(transaction, fact, export_id, occurred_at).await? {
            Some(candidate) => self.push(transaction, candidate).await,
            None => Ok(()),
        }
    }

    async fn enqueue(
        &mut self,
        transaction: &mut Tx<'_>,
        candidate: Candidate,
    ) -> Result<(), ProjectionError> {
        if serialized_len(&candidate.event)? > self.scope.content.max_event_bytes {
            self.outcome.too_large = self.outcome.too_large.saturating_add(1);
            tracing::warn!(
                event_type = candidate.event.event_type,
                "an ai_archive fact exceeds the event size limit and was not enqueued"
            );
            return Ok(());
        }
        let placement = OutboxPlacement {
            account_id: Some(self.scope.account_id),
            export_id: Some(candidate.export_id),
            deduplication_key: Some(format!(
                "{}:{}:{}:{}",
                candidate.event.event_type,
                candidate.event.aggregate_id,
                candidate.digest.hex.as_str(),
                candidate.previous_fact.unwrap_or_default()
            )),
        };
        if crate::Database::enqueue_normalized_event(transaction, &candidate.event, &placement)
            .await?
        {
            self.outcome.enqueued += 1;
        }
        Ok(())
    }
}

/// The size of the envelope exactly as the outbox row stores it and the pump relays it.
fn serialized_len(event: &NormalizedArchiveEvent) -> Result<u64, ProjectionError> {
    let bytes = serde_json::to_vec(&event.envelope)?;
    Ok(u64::try_from(bytes.len()).unwrap_or(u64::MAX))
}

async fn load_import(
    transaction: &mut Tx<'_>,
    scope: &FactScope<'_>,
    owner: TenantRef,
) -> Result<(AiArchiveImport, ContentDigest), ProjectionError> {
    let blob_ref: serde_json::Value =
        sqlx::query_scalar("SELECT blob_ref FROM chatgpt_archive.exports WHERE id = $1")
            .bind(scope.export_id)
            .fetch_one(&mut **transaction)
            .await?;
    let source_export: BlobRef = serde_json::from_value(blob_ref)?;
    let imported_at = crate::pg_instant::database_now(transaction).await?;
    let report = completeness_report(transaction, scope).await?;
    let import = AiArchiveImport {
        ai_archive_id: AiArchiveId(scope.archive_id),
        provider: AiProvider::parse("chatgpt").map_err(|_| ProjectionError::Unrepresentable)?,
        owner,
        source_export,
        imported_at,
        parser_name: contract_parser_name(&scope.parser.name)?,
        parser_version: ParserVersion::parse(&scope.parser.version)
            .map_err(|_| ProjectionError::Unrepresentable)?,
        completeness_report: report,
        warnings: Vec::new(),
        extensions: Extensions::new(),
    };
    import
        .validate()
        .map_err(|_| ProjectionError::Unrepresentable)?;
    let digest = head_digest(&import)?;
    Ok((import, digest))
}

/// Whether the last head of the archive already says how complete it is.
async fn completeness_is_announced(
    transaction: &mut Tx<'_>,
    import: &AiArchiveImport,
) -> Result<bool, ProjectionError> {
    let announced = last_announced(
        transaction,
        import.ai_archive_id.0,
        &["ai_archive.archive.imported.v1"],
        &["payload", "completeness_report"],
    )
    .await?;
    let now = serde_json::to_value(&import.completeness_report)?;
    Ok(announced.is_some_and(|(_, announced)| announced == now))
}

/// The head identity ignores `imported_at`, so repeating a pass adds no row.
fn head_digest(import: &AiArchiveImport) -> Result<ContentDigest, ProjectionError> {
    let mut stable = serde_json::to_value(import)?;
    if let Some(object) = stable.as_object_mut() {
        object.remove("imported_at");
    }
    digest_of(&stable)
}

/// The completeness the export's latest import run reported, with counts that are
/// re-derived from the rows the facts are built from.
async fn completeness_report(
    transaction: &mut Tx<'_>,
    scope: &FactScope<'_>,
) -> Result<AiCompletenessReport, ProjectionError> {
    let (status, counts, gaps): (String, serde_json::Value, serde_json::Value) = sqlx::query_as(
        "SELECT c.status, c.counts, c.gaps
             FROM chatgpt_archive.completeness_reports c
             JOIN chatgpt_archive.import_runs r ON r.id = c.import_run_id
             WHERE r.export_id = $1 ORDER BY r.started_at DESC, r.id DESC LIMIT 1",
    )
    .bind(scope.export_id)
    .fetch_one(&mut **transaction)
    .await?;
    let completeness: AiArchiveCompleteness =
        serde_json::from_value(serde_json::Value::String(status))?;
    let gaps: Vec<AiGap> = serde_json::from_value(gaps)?;
    let (conversations, messages): (i64, i64) = sqlx::query_as(
        "SELECT count(DISTINCT c.id), count(m.id)
         FROM chatgpt_archive.export_entity_observations o
         JOIN chatgpt_archive.conversations c ON c.id = o.entity_id
         LEFT JOIN chatgpt_archive.messages m ON m.conversation_id = c.id
         WHERE o.export_id = $1 AND o.entity_kind = 'conversation'",
    )
    .bind(scope.export_id)
    .fetch_one(&mut **transaction)
    .await?;
    let stored = |name: &str| {
        counts
            .get(name)
            .and_then(serde_json::Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .unwrap_or_default()
    };
    Ok(AiCompletenessReport {
        completeness,
        conversation_count: u32::try_from(conversations).unwrap_or(u32::MAX),
        message_count: u32::try_from(messages).unwrap_or(u32::MAX),
        asset_count: stored("assets"),
        gap_count: u32::try_from(gaps.len()).unwrap_or(u32::MAX),
        gaps,
    })
}

/// One persisted project as the projection query returns it.
type ProjectRow = (
    Uuid,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// The project columns a [`ProjectRow`] reads. It expands to a string literal, so a query that
/// `concat!`s it stays a `&'static str`.
macro_rules! project_select {
    () => {
        "SELECT p.id, p.external_id, p.title, p.description, p.instructions,
                p.parser_name, p.parser_version
         FROM chatgpt_archive.projects p"
    };
}
use project_select;

/// A project fact's record, the provenance it is announced with, and its content digest.
struct ProjectFact {
    project: AiProject,
    provenance: AiArchiveProvenance,
    digest: ContentDigest,
}

fn project_fact(
    row: ProjectRow,
    base: &AiArchiveProvenance,
) -> Result<ProjectFact, ProjectionError> {
    let (id, external_id, title, description, instructions, parser_name, parser_version) = row;
    let provenance = entity_provenance(base, parser_name.as_deref(), parser_version.as_deref())?;
    let project = AiProject {
        ai_project_id: AiProjectId(id),
        provider: provenance.provider.clone(),
        external_project_id: EntityLocalId::parse(&external_id).ok(),
        title: project_title(title.as_deref(), &external_id)?,
        description: description.as_deref().and_then(texts::field),
        instructions: instructions.as_deref().and_then(texts::field),
        provider_created_at: None,
        provider_updated_at: None,
        parser_name: provenance.parser_name.clone(),
        parser_version: provenance.parser_version.clone(),
        extensions: Extensions::new(),
    };
    let digest = digest_of(&serde_json::to_value(&project)?)?;
    Ok(ProjectFact {
        project,
        provenance,
        digest,
    })
}

async fn project_candidates(
    transaction: &mut Tx<'_>,
    scope: &FactScope<'_>,
    base: &AiArchiveProvenance,
) -> Result<Vec<Candidate>, ProjectionError> {
    let rows: Vec<ProjectRow> = sqlx::query_as(concat!(
        project_select!(),
        "
             JOIN chatgpt_archive.export_entity_observations o
               ON o.entity_kind = 'project' AND o.entity_id = p.id
             WHERE o.export_id = $1 ORDER BY p.external_id, p.id"
    ))
    .bind(scope.export_id)
    .fetch_all(&mut **transaction)
    .await?;
    let mut candidates = Vec::new();
    for row in rows {
        let id = row.0;
        let ProjectFact {
            project,
            provenance,
            digest: content_digest,
        } = project_fact(row, base)?;
        let previous = last_announced(
            transaction,
            id,
            &[
                "ai_archive.project.added.v1",
                "ai_archive.project.updated.v1",
            ],
            &["payload", "content_digest", "hex"],
        )
        .await?;
        let (previous_fact, previous) = previous.unzip();
        let import_provenance = provenance;
        let event = match previous {
            Some(hex) if hex == content_digest.hex.as_str() => continue,
            Some(_) => NormalizedArchiveEvent::project_updated(&AiProjectUpdated {
                import_provenance,
                project,
                content_digest: content_digest.clone(),
                extensions: Extensions::new(),
            })?,
            None => NormalizedArchiveEvent::project_added(&AiProjectAdded {
                import_provenance,
                project,
                content_digest: content_digest.clone(),
                extensions: Extensions::new(),
            })?,
        };
        candidates.push(Candidate {
            event,
            digest: content_digest,
            export_id: scope.export_id,
            previous_fact,
        });
    }
    Ok(candidates)
}

/// The import evidence stamped with the parser that last wrote an entity's rows.
///
/// A reparse that reads unchanged content leaves that stamp, and so the entity's
/// content digest, exactly as it was; only rewritten content takes the new parser.
/// Rows written before stamps existed fall back to the import's own parser.
fn entity_provenance(
    base: &AiArchiveProvenance,
    parser_name: Option<&str>,
    parser_version: Option<&str>,
) -> Result<AiArchiveProvenance, ProjectionError> {
    let mut provenance = base.clone();
    if let (Some(name), Some(version)) = (parser_name, parser_version) {
        provenance.parser_name = contract_parser_name(name)?;
        provenance.parser_version =
            ParserVersion::parse(version).map_err(|_| ProjectionError::Unrepresentable)?;
    }
    Ok(provenance)
}

/// A project is titled by its provider title, or by its provider id when the export
/// gave none, so the required contract title is never invented prose.
fn project_title(title: Option<&str>, external_id: &str) -> Result<AiTitle, ProjectionError> {
    title
        .and_then(|title| AiTitle::parse(title).ok())
        .or_else(|| AiTitle::parse(external_id).ok())
        .ok_or(ProjectionError::Unrepresentable)
}

/// The files whose bytes an export holds, by provider id.
async fn observed_files(
    transaction: &mut Tx<'_>,
    export_id: Uuid,
) -> Result<std::collections::BTreeSet<String>, sqlx::Error> {
    let files: Vec<String> = sqlx::query_scalar(
        "SELECT a.external_id FROM chatgpt_archive.export_entity_observations o
         JOIN chatgpt_archive.assets a ON a.id = o.entity_id
         WHERE o.export_id = $1 AND o.entity_kind = 'asset' AND o.content_digest IS NOT NULL",
    )
    .bind(export_id)
    .fetch_all(&mut **transaction)
    .await?;
    Ok(files.into_iter().collect())
}

/// A conversation as the fact carries it, with the provenance it is announced with.
struct ConversationFact {
    provenance: AiArchiveProvenance,
    conversation: AiConversation,
    /// Whether some text of its attachments was left out.
    attachments_too_large: bool,
}

async fn conversation_fact(
    transaction: &mut Tx<'_>,
    row: messages::ConversationRow,
    base: &AiArchiveProvenance,
    content: &FactContent<'_>,
) -> Result<ConversationFact, ProjectionError> {
    let provenance = entity_provenance(
        base,
        row.parser_name.as_deref(),
        row.parser_version.as_deref(),
    )?;
    let messages = messages::conversation_messages(
        transaction,
        row.id,
        &provenance.parser_name,
        &provenance.parser_version,
    )
    .await?;
    let content_digest = AiConversation::compute_content_digest(&messages.items)
        .map_err(|_| ProjectionError::Unrepresentable)?;
    let mut conversation = AiConversation {
        ai_conversation_id: AiConversationId(row.id),
        provider: provenance.provider.clone(),
        external_conversation_id: EntityLocalId::parse(&row.external_id).ok(),
        owner: provenance.owner,
        project_ref: row.project_id.map(|id| AiProjectId(id).as_entity_ref()),
        title: row.title.and_then(|title| AiTitle::parse(&title).ok()),
        provider_created_at: row.created_at.as_deref().and_then(wire_instant),
        provider_updated_at: row.updated_at.as_deref().and_then(wire_instant),
        messages: messages.items,
        content_digest,
        parser_name: provenance.parser_name.clone(),
        parser_version: provenance.parser_version.clone(),
        warnings: messages.warnings,
        extensions: Extensions::new(),
    };
    let attachments_too_large =
        attachments::insert(&mut conversation, messages.attachments, content).await?;
    conversation.content_digest = AiConversation::compute_content_digest(&conversation.messages)
        .map_err(|_| ProjectionError::Unrepresentable)?;
    Ok(ConversationFact {
        provenance,
        conversation,
        attachments_too_large,
    })
}

/// The event of one conversation, or `None` when its content is what was announced last.
async fn conversation_candidate(
    transaction: &mut Tx<'_>,
    fact: ConversationFact,
    export_id: Uuid,
    occurred_at: WireTimestamp,
) -> Result<Option<Candidate>, ProjectionError> {
    let ConversationFact {
        provenance,
        conversation,
        ..
    } = fact;
    let id = conversation.ai_conversation_id.0;
    let digest = announced_digest(serde_json::to_value(&conversation)?)?;
    let previous = last_announced(
        transaction,
        id,
        &[
            "ai_archive.conversation.added.v1",
            "ai_archive.conversation.updated.v1",
        ],
        &["payload", "conversation"],
    )
    .await?;
    let (previous_fact, previous) = previous.unzip();
    let event = match previous.map(announced_digest).transpose()? {
        Some(announced) if announced == digest => return Ok(None),
        Some(_) => NormalizedArchiveEvent::conversation_updated(&AiConversationUpdated {
            import_provenance: provenance,
            conversation,
            extensions: Extensions::new(),
        })?,
        None => NormalizedArchiveEvent::conversation_added(&AiConversationAdded {
            import_provenance: provenance,
            conversation,
            extensions: Extensions::new(),
        })?,
    };
    Ok(Some(Candidate {
        event: event.occurring_at(occurred_at),
        digest,
        export_id,
        previous_fact,
    }))
}

/// The latest fact of an entity: its outbox row and the value at `path`.
async fn last_announced(
    transaction: &mut Tx<'_>,
    aggregate_id: Uuid,
    event_types: &[&str],
    path: &[&str],
) -> Result<Option<(i64, serde_json::Value)>, sqlx::Error> {
    let latest: Option<(i64, Option<serde_json::Value>)> = sqlx::query_as(
        "SELECT id, payload #> $3::text[] FROM chatgpt_archive.outbox_events
         WHERE aggregate_id = $1 AND event_type = ANY($2) ORDER BY id DESC LIMIT 1",
    )
    .bind(aggregate_id)
    .bind(event_types)
    .bind(path)
    .fetch_optional(&mut **transaction)
    .await?;
    Ok(latest.map(|(id, value)| (id, value.unwrap_or_default())))
}

/// What a conversation fact says, without the parser that read it: another parser that reads the
/// same content is no news.
fn announced_digest(mut conversation: serde_json::Value) -> Result<ContentDigest, ProjectionError> {
    let forget_parser = |value: &mut serde_json::Value| {
        if let Some(object) = value.as_object_mut() {
            object.remove("parser_name");
            object.remove("parser_version");
        }
    };
    forget_parser(&mut conversation);
    if let Some(messages) = conversation
        .get_mut("messages")
        .and_then(serde_json::Value::as_array_mut)
    {
        messages.iter_mut().for_each(forget_parser);
    }
    digest_of(&conversation)
}

fn digest_of(value: &serde_json::Value) -> Result<ContentDigest, ProjectionError> {
    let canonical = canonical_json(value)?;
    let hex = DigestHex::parse(&hex::encode(sha2::Sha256::digest(canonical.as_bytes())))
        .map_err(|_| ProjectionError::Unrepresentable)?;
    Ok(ContentDigest {
        algorithm: DigestAlgorithm::Sha256,
        hex,
    })
}

/// The contract parser name for a registry name: lowercase snake case, at most 32
/// characters, starting with a letter. The registry spells names with hyphens.
fn contract_parser_name(name: &str) -> Result<ParserName, ProjectionError> {
    let mut spelled: String = name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    spelled.truncate(32);
    ParserName::parse(&spelled).map_err(|_| ProjectionError::Unrepresentable)
}
