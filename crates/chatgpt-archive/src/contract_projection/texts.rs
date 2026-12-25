//! Texts in the form that the contract takes. The archive keeps every text as it came.

use ratatoskr_ai_archive_contracts::AiText;

/// `text` with a space for each control character that the contract refuses. It takes line breaks
/// and tabs.
pub(super) fn representable(text: &str) -> String {
    text.replace(
        |c: char| c.is_ascii_control() && !matches!(c, '\n' | '\r' | '\t'),
        " ",
    )
}

/// The whole of `text`, in as many consecutive pieces as it needs. `None` for an empty text, which
/// has no form in the contract.
pub(super) fn pieces(text: &str) -> Option<Vec<AiText>> {
    let text = representable(text);
    let mut rest = text.as_str();
    let mut pieces = Vec::new();
    while let Some((piece, after)) = split_long(rest) {
        pieces.push(AiText::parse(piece).ok()?);
        rest = after;
    }
    pieces.push(AiText::parse(rest).ok()?);
    Some(pieces)
}

/// The text of a field that the contract has once: the start of it when it is too long, and nothing
/// for an empty text.
pub(super) fn field(text: &str) -> Option<AiText> {
    let text = representable(text);
    let start = split_long(&text).map_or(text.as_str(), |(start, _)| start);
    AiText::parse(start).ok()
}

/// The next piece of a text that is too long for one, and what comes after it.
///
/// The cut is after the last white space that fits, because a reader puts a line break between two
/// parts and that would split a word. A text without white space is cut at a character.
fn split_long(text: &str) -> Option<(&str, &str)> {
    if text.len() <= AiText::MAX_LEN {
        return None;
    }
    let (head, _) = text.split_at_checked(text.floor_char_boundary(AiText::MAX_LEN))?;
    text.split_at_checked(match head.trim_end_matches(|c: char| !c.is_whitespace()) {
        "" => head.len(),
        words => words.len(),
    })
}
