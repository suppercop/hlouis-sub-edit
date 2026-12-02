//! Fast zero-dependency NFC normalization for Latin and Vietnamese text.
//!
//! Avoids false spelling errors when input subtitles arrive in NFD (decomposed combining marks)
//! vs. NFC (precomposed vowels).

use std::borrow::Cow;

/// Returns `true` if `ch` is a Unicode combining diacritical mark (`U+0300..=U+036F`).
#[inline]
#[must_use]
pub const fn is_combining_mark(ch: char) -> bool {
    matches!(ch, '\u{0300}'..='\u{036F}')
}

/// Safe SWAR check for whether `bytes` contains `0xCC` or `0xCD` (lead bytes of `U+0300..=U+036F`).
#[inline]
fn has_combining_lead_byte(bytes: &[u8]) -> bool {
    let s1 = u64::from_ne_bytes([0xCC; 8]);
    let s2 = u64::from_ne_bytes([0xCD; 8]);
    let (chunks, rem) = bytes.as_chunks::<8>();
    for chunk in chunks {
        let w = u64::from_ne_bytes(*chunk);
        let x1 = w ^ s1;
        let x2 = w ^ s2;
        let m1 = x1.wrapping_sub(0x0101_0101_0101_0101) & !x1 & 0x8080_8080_8080_8080;
        let m2 = x2.wrapping_sub(0x0101_0101_0101_0101) & !x2 & 0x8080_8080_8080_8080;
        if (m1 | m2) != 0 {
            return true;
        }
    }
    rem.iter().any(|&b| b == 0xCC || b == 0xCD)
}

/// Normalizes Latin and Vietnamese combining sequences in `input` to NFC.
///
/// Fast path: if `input` is pure ASCII or contains no combining marks (`U+0300..=U+036F`),
/// borrows `input` directly with zero heap allocations.
#[inline]
#[must_use]
pub fn to_nfc(input: &str) -> Cow<'_, str> {
    // Every UTF-8 encoding of U+0300..=U+036F starts with lead byte 0xCC or 0xCD.
    if !has_combining_lead_byte(input.as_bytes()) || !input.chars().any(is_combining_mark) {
        return Cow::Borrowed(input);
    }
    to_nfc_slow(input)
}

#[cold]
fn to_nfc_slow(input: &str) -> Cow<'_, str> {
    let mut out = String::with_capacity(input.len());
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let mut base = chars[i];
        i += 1;
        let marks_start = i;
        while i < chars.len() && is_combining_mark(chars[i]) {
            i += 1;
        }
        if marks_start == i {
            out.push(base);
            continue;
        }
        let marks = &chars[marks_start..i];
        let mut remaining: Vec<char> = Vec::with_capacity(marks.len());
        let mut deferred_tones: Vec<char> = Vec::with_capacity(marks.len());
        for &m in marks {
            if matches!(m, '\u{0302}' | '\u{0306}' | '\u{031B}' | '\u{0308}') {
                if let Some(c) = compose_pair(base, m) {
                    base = c;
                } else {
                    remaining.push(m);
                }
            } else {
                deferred_tones.push(m);
            }
        }
        for m in deferred_tones {
            if let Some(c) = compose_pair(base, m) {
                base = c;
            } else {
                remaining.push(m);
            }
        }
        out.push(base);
        for m in remaining {
            out.push(m);
        }
    }
    Cow::Owned(out)
}

#[must_use]
#[allow(clippy::too_many_lines)]
const fn compose_pair(base: char, mark: char) -> Option<char> {
    match (base, mark) {
        ('A', '\u{0300}') => Some('À'),
        ('A', '\u{0301}') => Some('Á'),
        ('A', '\u{0302}') => Some('Â'),
        ('A', '\u{0303}') => Some('Ã'),
        ('A', '\u{0306}') => Some('Ă'),
        ('A', '\u{0308}') => Some('Ä'),
        ('A', '\u{0309}') => Some('Ả'),
        ('A', '\u{0323}') => Some('Ạ'),
        ('a', '\u{0300}') => Some('à'),
        ('a', '\u{0301}') => Some('á'),
        ('a', '\u{0302}') => Some('â'),
        ('a', '\u{0303}') => Some('ã'),
        ('a', '\u{0306}') => Some('ă'),
        ('a', '\u{0308}') => Some('ä'),
        ('a', '\u{0309}') => Some('ả'),
        ('a', '\u{0323}') => Some('ạ'),

        ('Ă', '\u{0300}') => Some('Ằ'),
        ('Ă', '\u{0301}') => Some('Ắ'),
        ('Ă', '\u{0303}') => Some('Ẵ'),
        ('Ă', '\u{0309}') => Some('Ẳ'),
        ('Ă', '\u{0323}') => Some('Ặ'),
        ('ă', '\u{0300}') => Some('ằ'),
        ('ă', '\u{0301}') => Some('ắ'),
        ('ă', '\u{0303}') => Some('ẵ'),
        ('ă', '\u{0309}') => Some('ẳ'),
        ('ă', '\u{0323}') => Some('ặ'),

        ('Â', '\u{0300}') => Some('Ầ'),
        ('Â', '\u{0301}') => Some('Ấ'),
        ('Â', '\u{0303}') => Some('Ẫ'),
        ('Â', '\u{0309}') => Some('Ẩ'),
        ('Â', '\u{0323}') => Some('Ậ'),
        ('â', '\u{0300}') => Some('ầ'),
        ('â', '\u{0301}') => Some('ấ'),
        ('â', '\u{0303}') => Some('ẫ'),
        ('â', '\u{0309}') => Some('ẩ'),
        ('â', '\u{0323}') => Some('ậ'),

        ('E', '\u{0300}') => Some('È'),
        ('E', '\u{0301}') => Some('É'),
        ('E', '\u{0302}') => Some('Ê'),
        ('E', '\u{0303}') => Some('Ẽ'),
        ('E', '\u{0308}') => Some('Ë'),
        ('E', '\u{0309}') => Some('Ẻ'),
        ('E', '\u{0323}') => Some('Ẹ'),
        ('e', '\u{0300}') => Some('è'),
        ('e', '\u{0301}') => Some('é'),
        ('e', '\u{0302}') => Some('ê'),
        ('e', '\u{0303}') => Some('ẽ'),
        ('e', '\u{0308}') => Some('ë'),
        ('e', '\u{0309}') => Some('ẻ'),
        ('e', '\u{0323}') => Some('ẹ'),

        ('Ê', '\u{0300}') => Some('Ề'),
        ('Ê', '\u{0301}') => Some('Ế'),
        ('Ê', '\u{0303}') => Some('Ễ'),
        ('Ê', '\u{0309}') => Some('Ể'),
        ('Ê', '\u{0323}') => Some('Ệ'),
        ('ê', '\u{0300}') => Some('ề'),
        ('ê', '\u{0301}') => Some('ế'),
        ('ê', '\u{0303}') => Some('ễ'),
        ('ê', '\u{0309}') => Some('ể'),
        ('ê', '\u{0323}') => Some('ệ'),

        ('I', '\u{0300}') => Some('Ì'),
        ('I', '\u{0301}') => Some('Í'),
        ('I', '\u{0302}') => Some('Î'),
        ('I', '\u{0303}') => Some('Ĩ'),
        ('I', '\u{0308}') => Some('Ï'),
        ('I', '\u{0309}') => Some('Ỉ'),
        ('I', '\u{0323}') => Some('Ị'),
        ('i', '\u{0300}') => Some('ì'),
        ('i', '\u{0301}') => Some('í'),
        ('i', '\u{0302}') => Some('î'),
        ('i', '\u{0303}') => Some('ĩ'),
        ('i', '\u{0308}') => Some('ï'),
        ('i', '\u{0309}') => Some('ỉ'),
        ('i', '\u{0323}') => Some('ị'),

        ('O', '\u{0300}') => Some('Ò'),
        ('O', '\u{0301}') => Some('Ó'),
        ('O', '\u{0302}') => Some('Ô'),
        ('O', '\u{0303}') => Some('Õ'),
        ('O', '\u{0308}') => Some('Ö'),
        ('O', '\u{0309}') => Some('Ỏ'),
        ('O', '\u{031B}') => Some('Ơ'),
        ('O', '\u{0323}') => Some('Ọ'),
        ('o', '\u{0300}') => Some('ò'),
        ('o', '\u{0301}') => Some('ó'),
        ('o', '\u{0302}') => Some('ô'),
        ('o', '\u{0303}') => Some('õ'),
        ('o', '\u{0308}') => Some('ö'),
        ('o', '\u{0309}') => Some('ỏ'),
        ('o', '\u{031B}') => Some('ơ'),
        ('o', '\u{0323}') => Some('ọ'),

        ('Ô', '\u{0300}') => Some('Ồ'),
        ('Ô', '\u{0301}') => Some('Ố'),
        ('Ô', '\u{0303}') => Some('Ỗ'),
        ('Ô', '\u{0309}') => Some('Ổ'),
        ('Ô', '\u{0323}') => Some('Ộ'),
        ('ô', '\u{0300}') => Some('ồ'),
        ('ô', '\u{0301}') => Some('ố'),
        ('ô', '\u{0303}') => Some('ỗ'),
        ('ô', '\u{0309}') => Some('ổ'),
        ('ô', '\u{0323}') => Some('ộ'),

        ('Ơ', '\u{0300}') => Some('Ờ'),
        ('Ơ', '\u{0301}') => Some('Ớ'),
        ('Ơ', '\u{0303}') => Some('Ỡ'),
        ('Ơ', '\u{0309}') => Some('Ở'),
        ('Ơ', '\u{0323}') => Some('Ợ'),
        ('ơ', '\u{0300}') => Some('ờ'),
        ('ơ', '\u{0301}') => Some('ớ'),
        ('ơ', '\u{0303}') => Some('ỡ'),
        ('ơ', '\u{0309}') => Some('ở'),
        ('ơ', '\u{0323}') => Some('ợ'),

        ('U', '\u{0300}') => Some('Ù'),
        ('U', '\u{0301}') => Some('Ú'),
        ('U', '\u{0302}') => Some('Û'),
        ('U', '\u{0303}') => Some('Ũ'),
        ('U', '\u{0308}') => Some('Ü'),
        ('U', '\u{0309}') => Some('Ủ'),
        ('U', '\u{031B}') => Some('Ư'),
        ('U', '\u{0323}') => Some('Ụ'),
        ('u', '\u{0300}') => Some('ù'),
        ('u', '\u{0301}') => Some('ú'),
        ('u', '\u{0302}') => Some('û'),
        ('u', '\u{0303}') => Some('ũ'),
        ('u', '\u{0308}') => Some('ü'),
        ('u', '\u{0309}') => Some('ủ'),
        ('u', '\u{031B}') => Some('ư'),
        ('u', '\u{0323}') => Some('ụ'),

        ('Ư', '\u{0300}') => Some('Ừ'),
        ('Ư', '\u{0301}') => Some('Ứ'),
        ('Ư', '\u{0303}') => Some('Ữ'),
        ('Ư', '\u{0309}') => Some('Ử'),
        ('Ư', '\u{0323}') => Some('Ự'),
        ('ư', '\u{0300}') => Some('ừ'),
        ('ư', '\u{0301}') => Some('ứ'),
        ('ư', '\u{0303}') => Some('ữ'),
        ('ư', '\u{0309}') => Some('ử'),
        ('ư', '\u{0323}') => Some('ự'),

        ('Y', '\u{0300}') => Some('Ỳ'),
        ('Y', '\u{0301}') => Some('Ý'),
        ('Y', '\u{0303}') => Some('Ỹ'),
        ('Y', '\u{0308}') => Some('Ÿ'),
        ('Y', '\u{0309}') => Some('Ỷ'),
        ('Y', '\u{0323}') => Some('Ỵ'),
        ('y', '\u{0300}') => Some('ỳ'),
        ('y', '\u{0301}') => Some('ý'),
        ('y', '\u{0303}') => Some('ỹ'),
        ('y', '\u{0308}') => Some('ÿ'),
        ('y', '\u{0309}') => Some('ỷ'),
        ('y', '\u{0323}') => Some('ỵ'),

        ('C', '\u{0327}') => Some('Ç'),
        ('c', '\u{0327}') => Some('ç'),
        ('N', '\u{0303}') => Some('Ñ'),
        ('n', '\u{0303}') => Some('ñ'),
        _ => None,
    }
}
