//! Two releases of the parser: `0.0.1` imports an archive, and `9.0.0` reads it again.

use std::collections::BTreeSet;
use std::sync::Arc;

use ratatoskr_chatgpt_archive::reparse::{ReparseEngine, ReparseError, ReparseReport};
use ratatoskr_chatgpt_archive::{
    AcquisitionMode, ArchiveLimits, InitialImportWorker, ParserExecutionInput, ParserExecutor,
    ParserFuture, ParserId, ParserRegistration, ParserRegistry, SyntheticConversationsParser,
};

use crate::common::sending::{Sender, USER};

const NAME: &str = "chatgpt-consumer-export";

pub(crate) fn release(version: &str) -> ParserId {
    ParserId {
        name: NAME.to_owned(),
        version: version.to_owned(),
    }
}

pub(crate) fn registry(versions: &[&str]) -> Arc<ParserRegistry> {
    let mut registry = ParserRegistry::default();
    for version in versions {
        registry
            .register(ParserRegistration {
                id: release(version),
                modes: vec![AcquisitionMode::ConsumerExport],
                required_signals: BTreeSet::new(),
                refused_signals: BTreeSet::new(),
            })
            .expect("one release of each version");
    }
    Arc::new(registry)
}

/// The importer with one release of the parser. A small record limit stands for an earlier release
/// that reads less.
pub(crate) fn importer(
    sender: &Sender,
    version: &str,
    limits: ArchiveLimits,
) -> InitialImportWorker {
    InitialImportWorker::new(
        sender.pool().clone(),
        sender.blobs().clone(),
        registry(&[version]),
        limits,
    )
    .with_platform_users(vec![(
        USER.parse().expect("a user id"),
        crate::common::imports::ACCOUNT.to_owned(),
    )])
}

pub(crate) fn engine(sender: &Sender, limits: ArchiveLimits) -> ReparseEngine {
    ReparseEngine::new(
        sender.pool().clone(),
        sender.blobs().clone(),
        registry(&["9.0.0"]),
        limits,
    )
    .with_platform_users(vec![(
        USER.parse().expect("a user id"),
        crate::common::imports::ACCOUNT.to_owned(),
    )])
}

pub(crate) async fn import(sender: &Sender, archive: &[u8], limits: ArchiveLimits) {
    sender.send(archive).await;
    crate::common::drain(&importer(sender, "0.0.1", limits)).await;
}

pub(crate) async fn reparse(
    sender: &Sender,
    archive: &[u8],
    limits: ArchiveLimits,
) -> Result<ReparseReport, ReparseError> {
    let (_, archive_id, account) = sender.export_of(archive).await;
    let engine = engine(sender, limits);
    let plan = engine.plan(account, archive_id, release("9.0.0")).await?;
    let report = engine.apply(&plan).await?;
    assert_eq!(report, plan.report, "the plan says what the apply does");
    Ok(report)
}

/// The parser of the synthetic schema under another version.
#[derive(Debug)]
struct LaterRelease(ParserId);

impl ParserExecutor for LaterRelease {
    fn execute<'a>(&'a self, input: ParserExecutionInput<'a>) -> ParserFuture<'a> {
        Box::pin(async move {
            let mut parsed = SyntheticConversationsParser.execute(input).await?;
            parsed.parser = self.0.clone();
            Ok(parsed)
        })
    }
}

/// Reads an archive of the synthetic schema again with a later release of its parser.
pub(crate) async fn reparse_synthetic(sender: &Sender, archive: &[u8]) -> ReparseReport {
    let (_, archive_id, account) = sender.export_of(archive).await;
    let name = sender
        .texts("SELECT DISTINCT parser_name FROM chatgpt_archive.import_runs")
        .await
        .pop()
        .expect("the archive was imported");
    let target = ParserId {
        name,
        version: "9.0.0".to_owned(),
    };
    let mut registry = ParserRegistry::default();
    registry
        .register_compiled(
            ParserRegistration {
                id: target.clone(),
                modes: vec![AcquisitionMode::ConsumerExport],
                required_signals: BTreeSet::new(),
                refused_signals: BTreeSet::new(),
            },
            Arc::new(LaterRelease(target.clone())),
        )
        .expect("one release");
    let engine = ReparseEngine::new(
        sender.pool().clone(),
        sender.blobs().clone(),
        Arc::new(registry),
        crate::common::archive_limits(),
    )
    .with_platform_users(vec![(
        USER.parse().expect("a user id"),
        crate::common::imports::ACCOUNT.to_owned(),
    )]);
    let plan = engine
        .plan(account, archive_id, target)
        .await
        .expect("the reparse plans");
    engine.apply(&plan).await.expect("the reparse applies")
}
