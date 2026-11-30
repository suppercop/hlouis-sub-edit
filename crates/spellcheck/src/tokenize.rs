//! ASS-aware word tokenizer for spell checking.
//!
//! Strips `{...}` override blocks (including karaoke tags), skips vector drawing runs (`\p1`..`\p9`
//! until `\p0`), ignores `\N` / `\n` / `\h`, numbers, URLs, emails, and short ALL-CAPS acronyms
//! while preserving exact UTF-8 byte spans into the original ASS dialogue text.

use crate::nfc::is_combining_mark;

/// A single checkable word token with its exact byte range inside the source ASS string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WordToken<'a> {
    pub start: usize,
    pub end: usize,
    pub text: &'a str,
}

/// Returns the byte ranges of plain dialogue text: everything outside `{...}` override blocks,
/// vector drawing runs (`\p1`..`\p0`), and `\N` / `\n` / `\h` escapes.
#[must_use]
pub(crate) fn plain_segments(ass_text: &str) -> Vec<(usize, usize)> {
    let bytes = ass_text.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut drawing_level: u32 = 0;

    let mut segments: Vec<(usize, usize)> = Vec::new();
    let mut seg_start: Option<usize> = None;

    while i < len {
        if bytes[i] == b'{' {
            if let Some(s) = seg_start.take()
                && s < i
            {
                segments.push((s, i));
            }
            let block_start = i + 1;
            let mut j = block_start;
            while j < len && bytes[j] != b'}' {
                j += 1;
            }
            let block = &ass_text[block_start..j];
            update_drawing_level(block, &mut drawing_level);
            i = if j < len { j + 1 } else { len };
            continue;
        }
        if drawing_level > 0 {
            i += 1;
            continue;
        }
        if bytes[i] == b'\\' && i + 1 < len && matches!(bytes[i + 1], b'N' | b'n' | b'h') {
            if let Some(s) = seg_start.take()
                && s < i
            {
                segments.push((s, i));
            }
            i += 2;
            continue;
        }
        if seg_start.is_none() {
            seg_start = Some(i);
        }
        let ch_len = ass_text[i..].chars().next().map_or(1, char::len_utf8);
        i += ch_len;
    }
    if let Some(s) = seg_start
        && s < len
    {
        segments.push((s, len));
    }
    segments
}

/// Extracts all spell-checkable words from `ass_text`, skipping ASS tags, drawings, escapes,
/// URLs, numbers, and short ALL-CAPS tokens.
#[must_use]
pub fn extract_words(ass_text: &str) -> Vec<WordToken<'_>> {
    let mut tokens = Vec::new();
    let plain_segments = plain_segments(ass_text);

    for (seg_s, seg_e) in plain_segments {
        let seg = &ass_text[seg_s..seg_e];
        let mut pos = 0usize;
        for chunk in seg.split_whitespace() {
            if let Some(rel) = seg[pos..].find(chunk) {
                let chunk_abs = seg_s + pos + rel;
                pos += rel + chunk.len();
                if is_url_or_email(chunk) {
                    continue;
                }
                extract_words_from_chunk(ass_text, chunk_abs, chunk, &mut tokens);
            }
        }
    }

    tokens
}

fn update_drawing_level(block: &str, level: &mut u32) {
    let bytes = block.as_bytes();
    let mut i = 0usize;
    while i + 1 < bytes.len() {
        if bytes[i] == b'\\' && bytes[i + 1] == b'p' {
            let next = bytes.get(i + 2).copied();
            // Skip other `\p*` tags such as `\pos`, `\pbo`, `\pax`, etc.
            if !next.is_some_and(|b| b.is_ascii_alphabetic()) {
                let mut k = i + 2;
                while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                    k += 1;
                }
                if k < bytes.len() && bytes[k] == b'-' {
                    *level = 0;
                    i = k + 1;
                    continue;
                }
                let mut val: u32 = 0;
                while k < bytes.len() && bytes[k].is_ascii_digit() {
                    val = val
                        .saturating_mul(10)
                        .saturating_add(u32::from(bytes[k] - b'0'));
                    k += 1;
                }
                // Bare `\p` (no digits) resets drawing level to 0 per ASS spec.
                *level = val;
                i = k;
                continue;
            }
        }
        i += 1;
    }
}

pub(crate) fn is_url_or_email(chunk: &str) -> bool {
    let lower = chunk.to_ascii_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("ftp://")
        || lower.starts_with("www.")
    {
        return true;
    }
    if let Some((user, dom)) = chunk.split_once('@')
        && !user.is_empty()
        && dom.contains('.')
    {
        return true;
    }
    false
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphabetic()
        || ch.is_numeric()
        || is_combining_mark(ch)
        || matches!(ch, '\'' | '\u{2019}' | '-')
}

fn extract_words_from_chunk<'a>(
    full: &'a str,
    chunk_abs: usize,
    chunk: &'a str,
    out: &mut Vec<WordToken<'a>>,
) {
    let mut start: Option<usize> = None;
    for (rel, ch) in chunk.char_indices() {
        if is_word_char(ch) {
            if start.is_none() {
                start = Some(rel);
            }
        } else if let Some(s) = start.take() {
            push_cleaned_token(full, chunk_abs + s, chunk_abs + rel, out);
        }
    }
    if let Some(s) = start {
        push_cleaned_token(full, chunk_abs + s, chunk_abs + chunk.len(), out);
    }
}

fn push_cleaned_token<'a>(
    full: &'a str,
    mut start: usize,
    mut end: usize,
    out: &mut Vec<WordToken<'a>>,
) {
    while start < end {
        let Some(ch) = full[start..end].chars().next() else {
            break;
        };
        if matches!(ch, '\'' | '\u{2019}' | '-') {
            start += ch.len_utf8();
        } else {
            break;
        }
    }
    while end > start {
        let Some(ch) = full[start..end].chars().next_back() else {
            break;
        };
        if matches!(ch, '\'' | '\u{2019}' | '-') {
            end -= ch.len_utf8();
        } else {
            break;
        }
    }
    if start >= end {
        return;
    }
    let word = &full[start..end];
    if should_ignore_word(word) {
        return;
    }
    out.push(WordToken {
        start,
        end,
        text: word,
    });
}

fn should_ignore_word(word: &str) -> bool {
    if word.chars().any(char::is_numeric) {
        return true;
    }
    if !word.chars().any(char::is_alphabetic) {
        return true;
    }
    if word.chars().any(is_cjk_char) {
        return true;
    }
    let char_count = word.chars().count();
    (2..=5).contains(&char_count) && word.chars().all(|c| c.is_ascii_uppercase())
}

#[inline]
fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3040..=0x30FF // Hiragana & Katakana
            | 0x3400..=0x4DBF // CJK Unified Ideographs Extension A
            | 0x4E00..=0x9FFF // CJK Unified Ideographs
            | 0xAC00..=0xD7AF // Hangul Syllables
            | 0xF900..=0xFAFF // CJK Compatibility Ideographs
    )
}
