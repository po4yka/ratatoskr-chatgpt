//! What an import says about its own completeness.

use ratatoskr_ai_archive_contracts::{AiGap, AiGapKind};
use ratatoskr_identifiers::{Extensions, SafeMessage};

use crate::ParsedConversations;
use crate::chatgpt_export::Findings;
use crate::reparse::ReparseError;

/// The named holes of an import, one entry per kind, so that an incomplete import
/// always says what is missing (contract invariant A1).
///
/// A gap names something the export contains or references and the importer could not store
/// or model. The absence of an optional section (projects, canvas, assets) is not a gap
/// (XR-021 CONTRACTS.md R3-05).
pub(super) fn import_gaps(parsed: &ParsedConversations) -> Result<Vec<AiGap>, ReparseError> {
    let unavailable_assets = parsed
        .assets
        .iter()
        .filter(|asset| asset.blob.is_none())
        .count();
    let mut gaps = Vec::new();
    for (count, kind, detail) in [
        (
            parsed.raw_records.len(),
            "unrecognized_record",
            "Records this parser does not model are preserved only in the raw archive.",
        ),
        (
            unavailable_assets,
            "missing_file",
            "Referenced files were not available as verified bytes.",
        ),
    ] {
        let count = u64::try_from(count).unwrap_or(u64::MAX);
        gaps.extend(gap(count, kind, detail)?);
    }
    Ok(gaps)
}

pub(super) fn import_summary(
    parsed: &ParsedConversations,
    gap_entries: usize,
) -> crate::receipt::report::ImportSummary {
    let conversations = parsed.conversations.len();
    let messages = parsed
        .conversations
        .iter()
        .map(|conversation| conversation.messages.len())
        .sum::<usize>();
    let stored_assets = parsed
        .assets
        .iter()
        .filter(|asset| asset.blob.is_some())
        .count();
    let completeness = if gap_entries == 0 {
        ratatoskr_ai_archive_contracts::AiArchiveCompleteness::Complete
    } else {
        ratatoskr_ai_archive_contracts::AiArchiveCompleteness::StructurallyPartial
    };
    crate::receipt::report::ImportSummary {
        completeness,
        conversation_count: u32::try_from(conversations).unwrap_or(u32::MAX),
        message_count: u32::try_from(messages).unwrap_or(u32::MAX),
        asset_count: u32::try_from(stored_assets).unwrap_or(u32::MAX),
        gap_count: u32::try_from(gap_entries).unwrap_or(u32::MAX),
        warning_count: 0,
        facts_too_large: 0,
        attachments_too_large: 0,
    }
}

/// The gaps of an export that was read as a stream.
pub(super) fn stream_gaps(findings: &Findings) -> Result<Vec<AiGap>, ReparseError> {
    findings
        .entries()
        .filter_map(|(_, count, kind, detail)| gap(count, kind, detail).transpose())
        .collect()
}

/// The gap of a reparse that no longer reads records which an earlier parser read.
pub(crate) fn coverage_gap(count: u64) -> Result<Option<AiGap>, ReparseError> {
    gap(
        count,
        "coverage_omission",
        "Records that an earlier parser read are kept, but this parser does not read them.",
    )
}

fn gap(count: u64, kind: &str, detail: &str) -> Result<Option<AiGap>, ReparseError> {
    if count == 0 {
        return Ok(None);
    }
    Ok(Some(AiGap {
        gap_kind: AiGapKind::parse(kind).map_err(|_| ReparseError::Conflict)?,
        detail: SafeMessage::parse(detail).map_err(|_| ReparseError::Conflict)?,
        external_ref: None,
        affected_count: u32::try_from(count).ok(),
        extensions: Extensions::new(),
    }))
}
