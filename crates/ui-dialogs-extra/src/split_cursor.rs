//! Safe cursor / word-boundary split-point resolution for ASS subtitle lines.
//!
//! Guarantees that split offsets never land inside an ASS override block `{...}` or in the
//! middle of a multi-byte UTF-8 character (e.g. Vietnamese diacritics).

/// Computes the UTF-8 byte ranges `(open_byte, close_byte_exclusive)` of all closed `{...}`
/// override blocks in `text`.
fn override_block_ranges(text: &str) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut ranges = Vec::new();
    let mut pos = 0usize;
    while pos < bytes.len() {
        if bytes[pos] == b'{'
            && let Some(rel_end) = bytes[pos + 1..].iter().position(|&b| b == b'}')
        {
            let close_excl = pos + 1 + rel_end + 1;
            ranges.push((pos, close_excl));
            pos = close_excl;
        } else {
            pos += 1;
        }
    }
    ranges
}

/// Returns `true` if `byte_idx` falls strictly inside a `{...}` block (`open < byte_idx < close_excl`).
fn enclosing_override_end(byte_idx: usize, blocks: &[(usize, usize)]) -> Option<usize> {
    for &(open, close_excl) in blocks {
        if byte_idx > open && byte_idx < close_excl {
            return Some(close_excl);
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
    let blocks = override_block_ranges(text);

    if let Some(char_idx) = cursor_char_index {
        let byte_pos = text
            .char_indices()
            .nth(char_idx)
            .map_or(text.len(), |(b, _)| b);
        if let Some(after_block) = enclosing_override_end(byte_pos, &blocks) {
            return after_block.min(text.len());
        }
        return byte_pos;
    }

    // No edit-box cursor: collect all safe char boundaries outside `{...}` blocks and prefer
    // whitespace word boundaries nearest to the visible midpoint.
    let mut safe_boundaries: Vec<usize> = Vec::new();
    let mut word_boundaries: Vec<usize> = Vec::new();
    let mut prev_ws = false;

    for (byte_idx, ch) in text.char_indices() {
        let inside_block = blocks
            .iter()
            .any(|&(open, close_excl)| byte_idx >= open && byte_idx < close_excl);
        if inside_block {
            prev_ws = false;
            continue;
        }
        if byte_idx > 0 && byte_idx < text.len() {
            safe_boundaries.push(byte_idx);
            if ch.is_whitespace() && !prev_ws {
                word_boundaries.push(byte_idx);
            }
        }
        prev_ws = ch.is_whitespace();
    }

    if !word_boundaries.is_empty() {
        let mid_byte = text.len() / 2;
        return word_boundaries
            .into_iter()
            .min_by_key(|&b| b.abs_diff(mid_byte))
            .unwrap_or(0);
    }

    if !safe_boundaries.is_empty() {
        let mid_idx = safe_boundaries.len() / 2;
        return safe_boundaries[mid_idx];
    }

    // Entire string is a single override block; split at end.
    text.len()
}
