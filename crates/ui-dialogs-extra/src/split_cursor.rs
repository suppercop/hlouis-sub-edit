//! Safe cursor / word-boundary split-point resolution for ASS subtitle lines.
//!
//! Guarantees that split offsets never land inside an ASS override block `{...}` or in the
//! middle of a multi-byte UTF-8 character (e.g. Vietnamese diacritics).

/// Finds the exclusive closing byte offset of the closed `{...}` override block strictly
/// containing `byte_idx` (`open < byte_idx < close_excl`), with zero heap allocations.
fn enclosing_override_end_inline(text: &str, byte_idx: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut pos = 0usize;
    while pos < bytes.len() && pos < byte_idx {
        if bytes[pos] == b'{'
            && let Some(rel_end) = bytes[pos + 1..].iter().position(|&b| b == b'}')
        {
            let close_excl = pos + 1 + rel_end + 1;
            if byte_idx > pos && byte_idx < close_excl {
                return Some(close_excl);
            }
            pos = close_excl;
        } else {
            pos += 1;
        }
    }
    None
}

/// Resolves a safe UTF-8 byte offset for `SplitMode::AtCursor` from an optional edit-box cursor
/// character index (`cursor_char_index`):
/// - When `Some(char_idx)`: uses that exact UTF-8 character boundary; if it lands inside an
///   override block `{...}`, snaps right after the closing `}`.
/// - When `None` (e.g. invoked from the grid without edit-box focus): selects the word boundary
///   nearest to the middle of the visible text outside `{...}` blocks, falling back to the
///   nearest safe char boundary outside `{...}`.
#[must_use]
pub fn resolve_split_byte_offset(text: &str, cursor_char_index: Option<usize>) -> usize {
    if text.is_empty() {
        return 0;
    }

    if let Some(char_idx) = cursor_char_index {
        let byte_pos = text
            .char_indices()
            .nth(char_idx)
            .map_or(text.len(), |(b, _)| b);
        if let Some(after_block) = enclosing_override_end_inline(text, byte_pos) {
            return after_block.min(text.len());
        }
        return byte_pos;
    }

    // No edit-box cursor: single-pass scan outside closed `{...}` blocks collecting safe char
    // boundaries and whitespace word boundaries, then splitting nearest to the visible midpoint.
    let bytes = text.as_bytes();
    let mut safe_boundaries: Vec<usize> = Vec::new();
    let mut word_boundaries: Vec<usize> = Vec::new();
    let mut prev_ws = false;
    let mut pos = 0usize;

    while pos < bytes.len() {
        if bytes[pos] == b'{'
            && let Some(rel_end) = bytes[pos + 1..].iter().position(|&b| b == b'}')
        {
            pos = pos + 1 + rel_end + 1;
            prev_ws = false;
            continue;
        }
        let Some(ch) = text[pos..].chars().next() else {
            break;
        };
        if pos > 0 && pos < text.len() {
            safe_boundaries.push(pos);
            if ch.is_whitespace() && !prev_ws {
                word_boundaries.push(pos);
            }
        }
        prev_ws = ch.is_whitespace();
        pos += ch.len_utf8();
    }

    if !word_boundaries.is_empty() {
        let mid_byte = safe_boundaries[safe_boundaries.len() / 2];
        return word_boundaries
            .into_iter()
            .min_by_key(|&b| b.abs_diff(mid_byte))
            .unwrap_or(0);
    }

    if !safe_boundaries.is_empty() {
        return safe_boundaries[safe_boundaries.len() / 2];
    }

    // Entire string is a single override block; split at end.
    text.len()
}
