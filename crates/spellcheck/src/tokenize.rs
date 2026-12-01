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

/// Calls `f(start, end)` for every byte range of plain dialogue text: everything outside `{...}`
/// override blocks, vector drawing runs (`\p1`..`\p0`), and `\N` / `\n` / `\h` escapes.
/// Zero heap allocations.
#[inline]
pub(crate) fn for_each_plain_segment(ass_text: &str, mut f: impl FnMut(usize, usize)) {
    let bytes = ass_text.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut drawing_level: u32 = 0;
    let mut seg_start: Option<usize> = None;

    while i < len {
        let b = bytes[i];
        if b == b'{' {
            if let Some(s) = seg_start.take()
                && s < i
            {
                f(s, i);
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
        if b == b'\\' && i + 1 < len && matches!(bytes[i + 1], b'N' | b'n' | b'h') {
            if let Some(s) = seg_start.take()
                && s < i
            {
                f(s, i);
            }
            i += 2;
            continue;
        }
        if seg_start.is_none() {
            seg_start = Some(i);
        }
        // `{` and `\` are ASCII (< 0x80) and cannot appear inside multi-byte UTF-8 sequences.
        i += 1;
    }
    if let Some(s) = seg_start
        && s < len
    {
        f(s, len);
    }
}

/// Calls `f(chunk_abs_start, chunk)` for each whitespace-delimited non-empty slice in `seg`.
#[inline]
pub(crate) fn for_each_ws_chunk<'a>(seg: &'a str, seg_s: usize, mut f: impl FnMut(usize, &'a str)) {
    let bytes = seg.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut chunk_start: Option<usize> = None;

    while i < len {
        let b = bytes[i];
        if b < 0x80 {
            if b == b' ' || b.is_ascii_whitespace() || b == 0x0B {
                if let Some(s) = chunk_start.take() {
                    f(seg_s + s, &seg[s..i]);
                }
            } else if chunk_start.is_none() {
                chunk_start = Some(i);
            }
            i += 1;
        } else if (0xC3..=0xC6).contains(&b) {
            // 2-byte Latin / Vietnamese letters (U+00C0..=U+01BF): never whitespace.
            if chunk_start.is_none() {
                chunk_start = Some(i);
            }
            i += 2;
        } else if b == 0xE1 && i + 1 < len && bytes[i + 1] >= 0xB8 {
            // 3-byte Latin Extended Additional / Vietnamese (U+1E00..=U+1EFF): never whitespace.
            if chunk_start.is_none() {
                chunk_start = Some(i);
            }
            i += 3;
        } else {
            let Some(ch) = seg[i..].chars().next() else {
                break;
            };
            if ch.is_whitespace() {
                if let Some(s) = chunk_start.take() {
                    f(seg_s + s, &seg[s..i]);
                }
            } else if chunk_start.is_none() {
                chunk_start = Some(i);
            }
            i += ch.len_utf8();
        }
    }
    if let Some(s) = chunk_start {
        f(seg_s + s, &seg[s..]);
    }
}

/// Streams all spell-checkable words from `ass_text` into `f` with zero heap allocations.
#[inline]
pub(crate) fn for_each_word<'a>(ass_text: &'a str, mut f: impl FnMut(WordToken<'a>)) {
    for_each_plain_segment(ass_text, |seg_s, seg_e| {
        let seg = &ass_text[seg_s..seg_e];
        for_each_ws_chunk(seg, seg_s, |chunk_abs, chunk| {
            if !is_url_or_email(chunk) {
                for_each_word_in_chunk(ass_text, chunk_abs, chunk, &mut f);
            }
        });
    });
}

/// Extracts all spell-checkable words from `ass_text`, skipping ASS tags, drawings, escapes,
/// URLs, numbers, and short ALL-CAPS tokens.
#[must_use]
pub fn extract_words(ass_text: &str) -> Vec<WordToken<'_>> {
    let mut tokens = Vec::with_capacity(ass_text.len() / 8 + 4);
    for_each_word(ass_text, |tok| tokens.push(tok));
    tokens
}

fn update_drawing_level(block: &str, level: &mut u32) {
    let bytes = block.as_bytes();
    if !bytes.contains(&b'p') {
        return;
    }
    let mut i = 0usize;
    let mut paren_depth = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'(' {
            paren_depth += 1;
            i += 1;
            continue;
        }
        if b == b')' {
            paren_depth = paren_depth.saturating_sub(1);
            i += 1;
            continue;
        }
        // `\p` inside `\t(...)` does not toggle top-level drawing mode per libass.
        if paren_depth == 0 && b == b'\\' && i + 1 < bytes.len() && bytes[i + 1] == b'p' {
            let next = bytes.get(i + 2).copied();
            // Skip other `\p*` tags such as `\pos`, `\pbo`, `\pax`, etc.
            if !next.is_some_and(|c| c.is_ascii_alphabetic()) {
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

#[inline]
fn starts_with_ignore_ascii_case(haystack: &[u8], prefix: &[u8]) -> bool {
    haystack.len() >= prefix.len() && haystack[..prefix.len()].eq_ignore_ascii_case(prefix)
}

#[inline]
pub(crate) fn is_url_or_email(chunk: &str) -> bool {
    let b = chunk.as_bytes();
    if b.len() < 4 {
        return false;
    }
    let first = b[0] | 0x20;
    if (first == b'h'
        && (starts_with_ignore_ascii_case(b, b"http://")
            || starts_with_ignore_ascii_case(b, b"https://")))
        || (first == b'f' && starts_with_ignore_ascii_case(b, b"ftp://"))
        || (first == b'w' && starts_with_ignore_ascii_case(b, b"www."))
    {
        return true;
    }
    if b.contains(&b'@')
        && let Some((user, dom)) = chunk.split_once('@')
        && !user.is_empty()
        && dom.contains('.')
    {
        return true;
    }
    false
}

#[inline]
const fn is_ascii_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'\'' || b == b'-'
}

#[inline]
fn is_word_char(ch: char) -> bool {
    ch.is_alphabetic()
        || ch.is_numeric()
        || is_combining_mark(ch)
        || matches!(ch, '\'' | '\u{2019}' | '-')
}

#[inline]
fn for_each_word_in_chunk<'a>(
    full: &'a str,
    chunk_abs: usize,
    chunk: &'a str,
    f: &mut impl FnMut(WordToken<'a>),
) {
    let bytes = chunk.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut start: Option<usize> = None;

    while i < len {
        let b = bytes[i];
        if b < 0x80 {
            if is_ascii_word_byte(b) {
                if start.is_none() {
                    start = Some(i);
                }
            } else if let Some(s) = start.take() {
                emit_cleaned_token(full, chunk_abs + s, chunk_abs + i, f);
            }
            i += 1;
        } else if b == 0xE1 && i + 1 < len && (bytes[i + 1] == 0xBA || bytes[i + 1] == 0xBB) {
            // U+1E80..=U+1EFF (includes all 3-byte Vietnamese vowels U+1EA0..=U+1EF9): alphabetic.
            if start.is_none() {
                start = Some(i);
            }
            i += 3;
        } else if (0xC3..=0xC6).contains(&b)
            && i + 1 < len
            && !(b == 0xC3 && (bytes[i + 1] == 0x97 || bytes[i + 1] == 0xB7))
        {
            // 2-byte Latin / Vietnamese letters (excluding × U+00D7 and ÷ U+00F7).
            if start.is_none() {
                start = Some(i);
            }
            i += 2;
        } else {
            let Some(ch) = chunk[i..].chars().next() else {
                break;
            };
            if is_word_char(ch) {
                if start.is_none() {
                    start = Some(i);
                }
            } else if let Some(s) = start.take() {
                emit_cleaned_token(full, chunk_abs + s, chunk_abs + i, f);
            }
            i += ch.len_utf8();
        }
    }
    if let Some(s) = start {
        emit_cleaned_token(full, chunk_abs + s, chunk_abs + len, f);
    }
}

#[inline]
fn emit_cleaned_token<'a>(
    full: &'a str,
    mut start: usize,
    mut end: usize,
    f: &mut impl FnMut(WordToken<'a>),
) {
    let bytes = full.as_bytes();
    while start < end {
        let b = bytes[start];
        if b == b'\'' || b == b'-' {
            start += 1;
        } else if b == 0xE2 && full[start..end].starts_with('\u{2019}') {
            start += 3;
        } else {
            break;
        }
    }
    while end > start {
        let b = bytes[end - 1];
        if b == b'\'' || b == b'-' {
            end -= 1;
        } else if b == 0x99 && full[start..end].ends_with('\u{2019}') {
            end -= 3;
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
    f(WordToken {
        start,
        end,
        text: word,
    });
}

#[inline]
fn should_ignore_word(word: &str) -> bool {
    let bytes = word.as_bytes();
    if word.is_ascii() {
        let mut has_alpha = false;
        let mut all_upper = true;
        for &b in bytes {
            if b.is_ascii_digit() {
                return true;
            }
            if b.is_ascii_alphabetic() {
                has_alpha = true;
            }
            if !b.is_ascii_uppercase() {
                all_upper = false;
            }
        }
        return !has_alpha || (all_upper && (2..=5).contains(&bytes.len()));
    }
    let mut has_alpha = false;
    for ch in word.chars() {
        if (ch as u32) >= 0x3040 && is_cjk_char(ch) {
            return true;
        }
        if ch.is_numeric() {
            return true;
        }
        if ch.is_alphabetic() {
            has_alpha = true;
        }
    }
    !has_alpha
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
