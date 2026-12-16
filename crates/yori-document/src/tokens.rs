//! Shared source boundaries for word selection and intraline emphasis.

use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;

#[derive(Clone, Copy, PartialEq, Eq)]
enum TokenKind {
    Word,
    Space,
    Punctuation,
}

fn kind(grapheme: &str) -> TokenKind {
    if grapheme.chars().all(char::is_whitespace) {
        TokenKind::Space
    } else if grapheme.chars().any(|ch| ch.is_alphanumeric() || ch == '_') {
        TokenKind::Word
    } else {
        TokenKind::Punctuation
    }
}

/// Byte ranges of identifier and whitespace runs within a source line.
/// Each punctuation or symbol grapheme forms a separate token.
pub fn token_ranges(text: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    let mut glyphs = text
        .grapheme_indices(true)
        .map(|(start, grapheme)| (start, kind(grapheme)))
        .peekable();

    std::iter::from_fn(move || {
        let (start, token) = glyphs.next()?;
        if token != TokenKind::Punctuation {
            while glyphs.next_if(|&(_, next)| next == token).is_some() {}
        }

        let end = glyphs.peek().map_or(text.len(), |&(offset, _)| offset);

        Some(start..end)
    })
}
