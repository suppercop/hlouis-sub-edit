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

/// Safe SWAR (8-byte parallel) single-byte search.
#[inline]
fn find_byte(haystack: &[u8], needle: u8) -> Option<usize> {
    let splat = u64::from_ne_bytes([needle; 8]);
    let mut offset = 0usize;
    let (chunks, rem) = haystack.as_chunks::<8>();
    for chunk in chunks {
        let word = u64::from_ne_bytes(*chunk);
        let x = word ^ splat;
        let mask = x.wrapping_sub(0x0101_0101_0101_0101) & !x & 0x8080_8080_8080_8080;
        if mask != 0 {
            #[cfg(target_endian = "little")]
            let idx = (mask.trailing_zeros() >> 3) as usize;
            #[cfg(target_endian = "big")]
            let idx = (mask.leading_zeros() >> 3) as usize;
            return Some(offset + idx);
        }
        offset += 8;
    }
    for (j, &b) in rem.iter().enumerate() {
        if b == needle {
            return Some(offset + j);
        }
    }
    None
}

/// Safe SWAR (8-byte parallel) search for either of two bytes.
#[inline]
fn find_byte2(haystack: &[u8], a: u8, b: u8) -> Option<usize> {
    let sa = u64::from_ne_bytes([a; 8]);
    let sb = u64::from_ne_bytes([b; 8]);
    let mut offset = 0usize;
    let (chunks, rem) = haystack.as_chunks::<8>();
    for chunk in chunks {
        let word = u64::from_ne_bytes(*chunk);
        let xa = word ^ sa;
        let xb = word ^ sb;
        let ma = xa.wrapping_sub(0x0101_0101_0101_0101) & !xa & 0x8080_8080_8080_8080;
        let mb = xb.wrapping_sub(0x0101_0101_0101_0101) & !xb & 0x8080_8080_8080_8080;
        let mask = ma | mb;
        if mask != 0 {
            #[cfg(target_endian = "little")]
            let idx = (mask.trailing_zeros() >> 3) as usize;
            #[cfg(target_endian = "big")]
            let idx = (mask.leading_zeros() >> 3) as usize;
            return Some(offset + idx);
        }
        offset += 8;
    }
    for (j, &c) in rem.iter().enumerate() {
        if c == a || c == b {
            return Some(offset + j);
        }
    }
    None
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

    while i < len {
        if drawing_level > 0 {
            let Some(rel) = find_byte(&bytes[i..], b'{') else {
                break;
            };
            i += rel;
        }
        if bytes[i] == b'{' {
            let block_start = i + 1;
            let j = find_byte(&bytes[block_start..], b'}').map_or(len, |r| block_start + r);
            update_drawing_level(&ass_text[block_start..j], &mut drawing_level);
            i = if j < len { j + 1 } else { len };
            continue;
        }
        if bytes[i] == b'\\' && i + 1 < len && matches!(bytes[i + 1], b'N' | b'n' | b'h') {
            i += 2;
            continue;
        }
        let seg_start = i;
        i += 1;
        while i < len {
            let Some(rel) = find_byte2(&bytes[i..], b'{', b'\\') else {
                i = len;
                break;
            };
            i += rel;
            if bytes[i] == b'{' {
                break;
            }
            if i + 1 < len && matches!(bytes[i + 1], b'N' | b'n' | b'h') {
                break;
            }
            i += 1;
        }
        if seg_start < i {
            f(seg_start, i);
        }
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
            // 3-byte Latin Extended Additional / Greek Extended (U+1E00..=U+1FFF): never whitespace.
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

/// Streams all spell-checkable words from pre-computed plain segments of `ass_text`.
#[inline]
pub(crate) fn for_each_word_in_segments<'a>(
    ass_text: &'a str,
    segments: &[(usize, usize)],
    mut f: impl FnMut(WordToken<'a>),
) {
    for &(seg_s, seg_e) in segments {
        let seg = &ass_text[seg_s..seg_e];
        for_each_ws_chunk(seg, seg_s, |chunk_abs, chunk| {
            if !is_url_or_email(chunk) {
                for_each_word_in_chunk(ass_text, chunk_abs, chunk, &mut f);
            }
        });
    }
}

/// Extracts all spell-checkable words from `ass_text`, skipping ASS tags, drawings, escapes,
/// URLs, numbers, and short ALL-CAPS tokens.
#[must_use]
pub fn extract_words(ass_text: &str) -> Vec<WordToken<'_>> {
    let mut tokens = Vec::with_capacity(ass_text.len() / 8 + 4);
    for_each_word(ass_text, |tok| tokens.push(tok));
    tokens
}

#[inline]
fn is_vsfiltermod_rnd_bytes(tag: &[u8]) -> bool {
    if tag.len() < 3 || (tag[1] | 0x20) != b'n' || (tag[2] | 0x20) != b'd' {
        return false;
    }
    let mut idx = 3usize;
    if idx < tag.len() && matches!(tag[idx] | 0x20, b'x' | b'y' | b'z' | b's') {
        idx += 1;
    }
    let rest = tag[idx..].trim_ascii();
    if rest.is_empty() {
        return true;
    }
    let mut j = usize::from(rest[0] == b'+' || rest[0] == b'-');
    if j >= rest.len() {
        return false;
    }
    let mut saw_digit = false;
    let mut saw_dot = false;
    while j < rest.len() {
        match rest[j] {
            b'0'..=b'9' => saw_digit = true,
            b'.' if !saw_dot => saw_dot = true,
            _ => return false,
        }
        j += 1;
    }
    saw_digit
}

fn update_drawing_level(block: &str, level: &mut u32) {
    let bytes = block.as_bytes();
    if *level == 0 {
        if find_byte(bytes, b'p').is_none() {
            return;
        }
    } else if find_byte2(bytes, b'p', b'r').is_none() {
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
        // `\p` and `\r` inside `\t(...)` do not affect top-level drawing mode per libass.
        if paren_depth == 0 && b == b'\\' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'p' => {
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
                b'r' => {
                    // Consume the whole `\r<style>` tag up to the next `\` so parentheses inside a
                    // style name never perturb `\t(...)` paren tracking.
                    let mut k = i + 2;
                    while k < bytes.len() && bytes[k] != b'\\' {
                        k += 1;
                    }
                    if !is_vsfiltermod_rnd_bytes(&bytes[i + 1..k]) {
                        *level = 0;
                    }
                    i = k;
                    continue;
                }
                _ => {}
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
    if find_byte(b, b'@').is_some()
        && let Some((user, dom)) = chunk.split_once('@')
        && !user.is_empty()
        && dom.contains('.')
    {
        return true;
    }
    false
}

#[inline]
fn is_word_char(ch: char) -> bool {
    ch.is_alphabetic()
        || ch.is_numeric()
        || is_combining_mark(ch)
        || matches!(ch, '\'' | '\u{2019}' | '-')
}

/// Bitflags accumulated during a single scan of a word token, avoiding a second UTF-8 decode pass.
const FLAG_HAS_ALPHA: u8 = 1;
const FLAG_IGNORE: u8 = 2;
const FLAG_NON_ASCII: u8 = 4;
const FLAG_HAS_NON_UPPER: u8 = 8;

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
    let mut flags: u8 = 0;

    while i < len {
        let b = bytes[i];
        if b < 0x80 {
            if b.is_ascii_alphabetic() {
                if start.is_none() {
                    start = Some(i);
                    flags = 0;
                }
                flags |= FLAG_HAS_ALPHA;
                if !b.is_ascii_uppercase() {
                    flags |= FLAG_HAS_NON_UPPER;
                }
            } else if b.is_ascii_digit() {
                if start.is_none() {
                    start = Some(i);
                    flags = 0;
                }
                flags |= FLAG_IGNORE;
            } else if b == b'\'' || b == b'-' {
                if start.is_none() {
                    start = Some(i);
                    flags = 0;
                }
                flags |= FLAG_HAS_NON_UPPER;
            } else if let Some(s) = start.take() {
                emit_cleaned_token(full, chunk_abs + s, chunk_abs + i, flags, f);
            }
            i += 1;
        } else if b == 0xE1 && i + 1 < len && (bytes[i + 1] == 0xBA || bytes[i + 1] == 0xBB) {
            // U+1E80..=U+1EFF (includes all 3-byte Vietnamese vowels U+1EA0..=U+1EF9): alphabetic.
            if start.is_none() {
                start = Some(i);
                flags = 0;
            }
            flags |= FLAG_HAS_ALPHA | FLAG_NON_ASCII;
            i += 3;
        } else if (0xC3..=0xC6).contains(&b)
            && i + 1 < len
            && !(b == 0xC3 && (bytes[i + 1] == 0x97 || bytes[i + 1] == 0xB7))
        {
            // 2-byte Latin / Vietnamese letters (excluding × U+00D7 and ÷ U+00F7).
            if start.is_none() {
                start = Some(i);
                flags = 0;
            }
            flags |= FLAG_HAS_ALPHA | FLAG_NON_ASCII;
            i += 2;
        } else {
            let Some(ch) = chunk[i..].chars().next() else {
                break;
            };
            if is_word_char(ch) {
                if start.is_none() {
                    start = Some(i);
                    flags = 0;
                }
                flags |= FLAG_NON_ASCII;
                if (ch as u32) >= 0x3040 && is_cjk_char(ch) || ch.is_numeric() {
                    flags |= FLAG_IGNORE;
                } else if ch.is_alphabetic() {
                    flags |= FLAG_HAS_ALPHA;
                }
            } else if let Some(s) = start.take() {
                emit_cleaned_token(full, chunk_abs + s, chunk_abs + i, flags, f);
            }
            i += ch.len_utf8();
        }
    }
    if let Some(s) = start {
        emit_cleaned_token(full, chunk_abs + s, chunk_abs + len, flags, f);
    }
}

#[inline]
fn emit_cleaned_token<'a>(
    full: &'a str,
    mut start: usize,
    mut end: usize,
    flags: u8,
    f: &mut impl FnMut(WordToken<'a>),
) {
    if (flags & FLAG_IGNORE) != 0 || (flags & FLAG_HAS_ALPHA) == 0 {
        return;
    }
    let orig_start = start;
    let orig_end = end;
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
    // Skip short ALL-CAPS ASCII acronyms (2..=5 letters). If leading/trailing `'`/`-` were
    // trimmed (e.g. `'OK'`), re-verify ASCII uppercase on the trimmed slice.
    let wlen = end - start;
    if (2..=5).contains(&wlen) {
        if (flags & FLAG_NON_ASCII) == 0 {
            if (flags & FLAG_HAS_NON_UPPER) == 0
                || ((start != orig_start || end != orig_end)
                    && word.as_bytes().iter().all(u8::is_ascii_uppercase))
            {
                return;
            }
        } else if (start != orig_start || end != orig_end)
            && word.as_bytes().iter().all(u8::is_ascii_uppercase)
        {
            // E.g. `’OK’` had non-ASCII curly quotes trimmed, leaving pure ALL-CAPS ASCII.
            return;
        }
    }
    f(WordToken {
        start,
        end,
        text: word,
    });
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
