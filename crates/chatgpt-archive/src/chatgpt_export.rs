//! The parser of the publicly described `ChatGPT` consumer export.
//!
//! Public sources describe the export as one ZIP, or as a ZIP of ZIP files, with the conversations
//! in one or several JSON arrays and the files under their provider ids. One conversation is held
//! at a time, see [`reader`].
//!
//! `docs/specs/chatgpt-consumer-export.md` says what each field becomes. The raw archive keeps
//! everything, also what the projection leaves out.

mod container;
mod content;
mod conversation;
mod escapes;
pub(crate) mod files;
mod findings;
pub(crate) mod reader;
mod records;

use std::collections::BTreeSet;

pub(crate) use container::is_damage;
pub(crate) use files::{FileBytes, FileKind, FileReference};
pub(crate) use findings::Findings;

use crate::receipt::AcquisitionMode;
use crate::{ParsedConversation, ParserId, ParserRegistration, SYNTHETIC_MARKER};

/// The schema and the parser share one name: the export itself names neither.
pub(crate) const SCHEMA_ID: &str = "chatgpt-consumer-export";
const PARSER_NAME: &str = "chatgpt-consumer-export";
const PARSER_VERSION: &str = "2026-12-25";

/// The declaration of this parser: it takes every consumer export that is not synthetic.
pub(crate) fn registration() -> ParserRegistration {
    ParserRegistration {
        id: ParserId {
            name: PARSER_NAME.to_owned(),
            version: PARSER_VERSION.to_owned(),
        },
        modes: vec![AcquisitionMode::ConsumerExport],
        required_signals: BTreeSet::new(),
        refused_signals: BTreeSet::from([SYNTHETIC_MARKER.to_owned()]),
    }
}

/// Whether `parser` is a release of this parser.
pub(crate) fn is_parser(parser: &ParserId) -> bool {
    parser.name == PARSER_NAME
}

/// One conversation of the export, with the files it names.
#[derive(Debug)]
pub(crate) struct ExportedConversation {
    pub(crate) conversation: ParsedConversation,
    pub(crate) files: Vec<FileReference>,
    pub(crate) findings: Findings,
}
