//! Charset detection and decoding (BOM, UTF-8, and `chardetng` + `encoding_rs` fallback).

use chardetng::{EncodingDetector, Iso2022JpDetection, Utf8Detection};
use encoding_rs::{
    BIG5, Encoding, GB18030, GBK, ISO_8859_2, SHIFT_JIS, UTF_8, UTF_16BE, UTF_16LE, WINDOWS_1250,
    WINDOWS_1252, WINDOWS_1254, WINDOWS_1257, WINDOWS_1258,
};
use std::borrow::Cow;

/// Detected character encoding of a subtitle byte stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedEncoding {
    /// Canonical WHATWG encoding name (e.g. `"UTF-8"`, `"UTF-16LE"`, `"Shift_JIS"`, `"windows-1258"`).
    pub name: &'static str,
    /// Whether the input began with a Byte Order Mark (BOM).
    pub has_bom: bool,
    /// Whether decoding had to substitute malformed byte sequences with U+FFFD.
    pub had_errors: bool,
}

fn decode_utf32(rest: &[u8], little_endian: bool, has_bom: bool) -> (String, DetectedEncoding) {
    let mut out = String::with_capacity(rest.len() / 4 + 1);
    let mut had_errors = false;
    let (chunks, rem) = rest.as_chunks::<4>();
    for &chunk in chunks {
        let cp = if little_endian {
            u32::from_le_bytes(chunk)
        } else {
            u32::from_be_bytes(chunk)
        };
        if let Some(ch) = char::from_u32(cp) {
            out.push(ch);
        } else {
            out.push('\u{FFFD}');
            had_errors = true;
        }
    }
    if !rem.is_empty() {
        out.push('\u{FFFD}');
        had_errors = true;
    }
    (
        out,
        DetectedEncoding {
            name: if little_endian {
                "UTF-32LE"
            } else {
                "UTF-32BE"
            },
            has_bom,
            had_errors,
        },
    )
}

/// Decodes raw subtitle bytes into UTF-8 text and reports the detected encoding.
///
/// Detection order:
/// 1. Explicit BOM (`UTF-8`, `UTF-32LE`, `UTF-32BE`, `UTF-16LE`, `UTF-16BE`).
/// 2. BOM-less UTF-32/16 text with NUL padding, then valid UTF-8.
/// 3. Heuristic detection via `chardetng` (covering CP1252, Shift-JIS, GB18030, Windows-1258, etc.),
///    with a Vietnamese Windows-1258 disambiguation check for short 1-3 word lines.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn decode_bytes(bytes: &[u8]) -> (String, DetectedEncoding) {
    let (cow, enc) = decode_bytes_cow(bytes);
    (cow.into_owned(), enc)
}

// UTF-32 ASCII also looks like UTF-16 with every other code unit NUL. Test the
// four-byte alignment first. Only accept an unambiguous sequence of text scalars,
// not runs of zeroes, unpaired surrogates or a truncated final unit.
fn bomless_utf32_is_le(bytes: &[u8], sample: &[u8]) -> Option<bool> {
    if bytes.len() < 8 || !bytes.len().is_multiple_of(4) {
        return None;
    }
    let is_text = |cp| {
        char::from_u32(cp).is_some_and(|ch| !ch.is_control() || matches!(ch, '\r' | '\n' | '\t'))
    };
    let (mut le, mut be) = (true, true);
    for &unit in sample.as_chunks::<4>().0 {
        le = le && is_text(u32::from_le_bytes(unit));
        be = be && is_text(u32::from_be_bytes(unit));
        if !le && !be {
            return None;
        }
    }
    (le != be).then_some(le)
}

#[derive(Clone, Copy)]
struct BomlessPairStats {
    even_nul: usize,
    odd_nul: usize,
    both_ascii: usize,
    high_non_nul: usize,
    all_lt_80: bool,
}

fn is_valid_bomless_utf16_sample(even_bytes: &[u8], sample_pairs: &[[u8; 2]], is_be: bool) -> bool {
    let check_pairs = if sample_pairs.len() * 2 < even_bytes.len() && !sample_pairs.is_empty() {
        let last = sample_pairs[sample_pairs.len() - 1];
        let unit = if is_be {
            u16::from_be_bytes(last)
        } else {
            u16::from_le_bytes(last)
        };
        if (0xD800..=0xDBFF).contains(&unit) {
            &sample_pairs[..sample_pairs.len() - 1]
        } else {
            sample_pairs
        }
    } else {
        sample_pairs
    };
    let units = check_pairs.iter().map(|&pair| {
        if is_be {
            u16::from_be_bytes(pair)
        } else {
            u16::from_le_bytes(pair)
        }
    });
    char::decode_utf16(units).all(|res| {
        res.is_ok_and(|ch| {
            (!ch.is_control() || matches!(ch, '\t' | '\n' | '\r'))
                && !matches!(ch, '\u{FFFE}' | '\u{FFFF}')
        })
    })
}

fn matches_bomless_utf16_direction(
    bytes: &[u8],
    even_bytes: &[u8],
    sample_pairs: &[[u8; 2]],
    stats: BomlessPairStats,
    is_be: bool,
) -> bool {
    let pairs = sample_pairs.len();
    let (expected_nul, other_nul) = if is_be {
        (stats.even_nul, stats.odd_nul)
    } else {
        (stats.odd_nul, stats.even_nul)
    };
    let min_nuls = if pairs >= 4 { 2 } else { 1 };
    if expected_nul < min_nuls || other_nul * 10 > expected_nul {
        return false;
    }
    let strong_nul_density = if stats.all_lt_80 {
        (pairs >= 4 && expected_nul * 4 >= pairs * 3) || expected_nul == pairs
    } else {
        expected_nul * 4 >= pairs
    };
    let cjk_heavy_density = !stats.all_lt_80
        && expected_nul >= 2
        && expected_nul * 16 >= pairs
        && stats.high_non_nul > stats.both_ascii.saturating_mul(2)
        && std::str::from_utf8(bytes).is_err();
    if !strong_nul_density && !cjk_heavy_density {
        return false;
    }
    is_valid_bomless_utf16_sample(even_bytes, sample_pairs, is_be)
}

fn detect_bomless_utf16_endianness(bytes: &[u8], sample: &[u8]) -> Option<bool> {
    let even_len = bytes.len() & !1;
    if even_len < 4 {
        return None;
    }
    let even_bytes = &bytes[..even_len];
    let sample_pairs = sample.as_chunks::<2>().0;
    let pairs = sample_pairs.len();
    if pairs < 2 {
        return None;
    }
    let mut stats = BomlessPairStats {
        even_nul: 0,
        odd_nul: 0,
        both_ascii: 0,
        high_non_nul: 0,
        all_lt_80: true,
    };
    for &pair in sample_pairs {
        if pair[0] == 0 && pair[1] == 0 {
            return None;
        }
        if pair[0] >= 0x80 || pair[1] >= 0x80 {
            stats.all_lt_80 = false;
        }
        if pair[0] == 0 {
            stats.even_nul += 1;
        } else if pair[1] == 0 {
            stats.odd_nul += 1;
        } else if pair[0] < 0x80 && pair[1] < 0x80 {
            stats.both_ascii += 1;
        } else {
            stats.high_non_nul += 1;
        }
    }

    let little = matches_bomless_utf16_direction(bytes, even_bytes, sample_pairs, stats, false);
    let big = matches_bomless_utf16_direction(bytes, even_bytes, sample_pairs, stats, true);
    match (little, big) {
        (true, false) => Some(false),
        (false, true) => Some(true),
        _ => None,
    }
}

/// Decodes BOM-less UTF-32 or UTF-16 with characteristic NUL padding.
/// Returns `None` for ASCII/UTF-8 and other encodings without wide-text evidence.
#[must_use]
pub fn decode_bomless_wide(bytes: &[u8]) -> Option<(Cow<'_, str>, DetectedEncoding)> {
    let sample = &bytes[..bytes.len().min(4096)];
    if bytes.len() < 4 || !sample.contains(&0) {
        return None;
    }
    if let Some(is_le) = bomless_utf32_is_le(bytes, sample) {
        let (s, enc) = decode_utf32(bytes, is_le, false);
        return Some((Cow::Owned(s), enc));
    }
    let is_be = detect_bomless_utf16_endianness(bytes, sample)?;
    let enc = if is_be { UTF_16BE } else { UTF_16LE };
    let (cow, had_errors) = enc.decode_without_bom_handling(bytes);
    Some((
        cow,
        DetectedEncoding {
            name: enc.name(),
            has_bom: false,
            had_errors,
        },
    ))
}

/// Zero-copy variant of [`decode_bytes`] that borrows valid UTF-8 inputs (with or without UTF-8
/// BOM) directly without allocating a full-file copy.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn decode_bytes_cow(bytes: &[u8]) -> (Cow<'_, str>, DetectedEncoding) {
    // 1. Check explicit BOMs first.
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        if let Ok(valid) = std::str::from_utf8(rest) {
            return (
                Cow::Borrowed(valid),
                DetectedEncoding {
                    name: UTF_8.name(),
                    has_bom: true,
                    had_errors: false,
                },
            );
        }
        let (cow, had_errors) = UTF_8.decode_without_bom_handling(rest);
        return (
            cow,
            DetectedEncoding {
                name: UTF_8.name(),
                has_bom: true,
                had_errors,
            },
        );
    }
    // Check UTF-32LE / UTF-32BE BOMs before UTF-16 BOMs so `[0xFF, 0xFE, 0x00, 0x00]` and
    // `[0x00, 0x00, 0xFE, 0xFF]` are not misdecoded as UTF-16.
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE, 0x00, 0x00]) {
        let (s, enc) = decode_utf32(rest, true, true);
        return (Cow::Owned(s), enc);
    }
    if let Some(rest) = bytes.strip_prefix(&[0x00, 0x00, 0xFE, 0xFF]) {
        let (s, enc) = decode_utf32(rest, false, true);
        return (Cow::Owned(s), enc);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        let (cow, had_errors) = UTF_16LE.decode_without_bom_handling(rest);
        return (
            cow,
            DetectedEncoding {
                name: UTF_16LE.name(),
                has_bom: true,
                had_errors,
            },
        );
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        let (cow, had_errors) = UTF_16BE.decode_without_bom_handling(rest);
        return (
            cow,
            DetectedEncoding {
                name: UTF_16BE.name(),
                has_bom: true,
                had_errors,
            },
        );
    }

    if let Some(decoded) = decode_bomless_wide(bytes) {
        return decoded;
    }

    // 2. Valid UTF-8 without BOM.
    if let Ok(valid_utf8) = std::str::from_utf8(bytes) {
        return (
            Cow::Borrowed(valid_utf8),
            DetectedEncoding {
                name: UTF_8.name(),
                has_bom: false,
                had_errors: false,
            },
        );
    }

    // 3. Heuristic detection via chardetng + encoding_rs.
    let mut detector = EncodingDetector::new(Iso2022JpDetection::Allow);
    detector.feed(bytes, true);
    let mut enc: &'static Encoding = detector.guess(None, Utf8Detection::Allow);

    // `chardetng` does not distinguish Windows-1258 from single-byte Latin encodings
    // (especially on short 1-3 word Vietnamese lines like "Việt" or "được không").
    let is_single_byte_latin = enc == WINDOWS_1252
        || enc == WINDOWS_1250
        || enc == ISO_8859_2
        || enc == WINDOWS_1254
        || enc == WINDOWS_1257;
    if is_single_byte_latin && looks_like_windows_1258(bytes) {
        enc = WINDOWS_1258;
    } else if enc == WINDOWS_1250 && looks_like_portuguese_cp1252(bytes) {
        // Short Portuguese phrases with `ão`/`ãe`/`õe` (e.g. "Bom dia, mãe") are sometimes
        // guessed as Windows-1250 (Romanian `ă`) by chardetng; upgrade to Windows-1252.
        enc = WINDOWS_1252;
    } else if is_single_byte_latin && looks_like_short_shift_jis(bytes) {
        // Short Shift_JIS runs embedded in ASCII-heavy files (e.g. a 3-kanji SRT cue) can be
        // misclassified as Windows-1250/1252 by chardetng.
        enc = SHIFT_JIS;
    } else if enc == GBK {
        // GB18030 is a strict superset of GBK; upgrading handles 4-byte Chinese extensions too.
        enc = GB18030;
    } else if enc == BIG5 && looks_like_spanish_inverted_punct(bytes) {
        // A single `¡` (0xA1) or `¿` (0xBF) followed by ASCII letters is Spanish CP1252, not Big5.
        enc = WINDOWS_1252;
    }

    let (cow, _, had_errors) = enc.decode(bytes);
    (
        cow,
        DetectedEncoding {
            name: enc.name(),
            has_bom: false,
            had_errors,
        },
    )
}

/// Recognizes Portuguese CP1252 nasal diphthongs (`ão`, `ãe`, `õe`) that never occur in
/// Windows-1250 Romanian (`ă` is never followed by `o` or `e`).
fn looks_like_portuguese_cp1252(bytes: &[u8]) -> bool {
    let has_nasal_diphthong = bytes.windows(2).any(|w| {
        (matches!(w[0], 0xC3 | 0xE3) && matches!(w[1], b'o' | b'O' | b'e' | b'E'))
            || (matches!(w[0], 0xD5 | 0xF5) && matches!(w[1], b'e' | b'E'))
    });
    let has_portuguese_digraph = bytes.windows(3).any(|w| {
        matches!(w[0], b'n' | b'N' | b'l' | b'L')
            && matches!(w[1], b'h' | b'H')
            && matches!(w[2], 0xC3 | 0xE3)
    });
    has_nasal_diphthong || has_portuguese_digraph
}

/// Discriminates Windows-1258 (Vietnamese) from Windows-1252 (French/Spanish/German/Portuguese/
/// Italian/Czech/etc.), including short 1-3 word strings such as `"Việt"`, `"được không"`, and
/// `"Tiếng Việt"`.
fn looks_like_windows_1258(bytes: &[u8]) -> bool {
    let mut cp1252_western_marker = 0usize;
    let mut has_dong_currency = false;

    for (idx, &b) in bytes.iter().enumerate() {
        // Bytes undefined in Windows-1258 (`Š`, `Ž`, `š`, `ž` in CP1252) cannot be valid 1258.
        if matches!(b, 0x8A | 0x8E | 0x9A | 0x9E) {
            return false;
        }
        // Characters common in CP1252 Western European languages that never occur in Vietnamese:
        // ¡ ¿ ß ä ö ü Ä Ö Ü ñ Ñ ç Ç « »
        if matches!(
            b,
            0xA1 | 0xAB
                | 0xBB
                | 0xBF
                | 0xC4
                | 0xC7
                | 0xD1
                | 0xD6
                | 0xDC
                | 0xDF
                | 0xE4
                | 0xE7
                | 0xF1
                | 0xF6
                | 0xFC
        ) {
            cp1252_western_marker += 1;
        }
        // 0xFE is `₫` (Vietnamese dong) in Windows-1258 vs `þ` in CP1252; recognize currency usage.
        if b == 0xFE && idx > 0 && bytes[idx - 1].is_ascii_digit() {
            has_dong_currency = true;
        }
    }

    // Validate every word token containing a byte where Windows-1258 differs from CP1252
    // (`Ă/ă`, `Đ/đ`, `Ơ/ơ`, `Ư/ư`, and the 5 combining tone marks) against Vietnamese syllable
    // phonology. This rejects Portuguese (`não`, `coração`, `informações`), Czech (`dobrý`, `být`,
    // `nový`), and Italian (`così`, `però`, `può`, `ciò`) while accepting short Vietnamese lines.
    let mut valid_viet_tokens = 0usize;
    let mut invalid_viet_tokens = 0usize;

    let mut i = 0usize;
    while i < bytes.len() {
        if !is_word_byte_w1258(bytes[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && is_word_byte_w1258(bytes[i]) {
            i += 1;
        }
        let tok = &bytes[start..i];
        if tok.iter().any(|&b| is_w1258_distinct_byte(b)) {
            if is_valid_w1258_viet_syllable(tok) {
                valid_viet_tokens += 1;
            } else {
                invalid_viet_tokens += 1;
            }
        }
    }

    if valid_viet_tokens >= 1 && invalid_viet_tokens == 0 && cp1252_western_marker == 0 {
        return true;
    }
    if valid_viet_tokens >= 2
        && valid_viet_tokens > (invalid_viet_tokens + cp1252_western_marker) * 2
    {
        return true;
    }
    has_dong_currency && cp1252_western_marker == 0 && invalid_viet_tokens == 0
}

const fn is_w1258_distinct_byte(b: u8) -> bool {
    matches!(
        b,
        0xC3 | 0xE3 | 0xD0 | 0xF0 | 0xD5 | 0xF5 | 0xDD | 0xFD | 0xCC | 0xD2 | 0xDE | 0xEC | 0xF2
    )
}

const fn is_w1258_combining_tone(b: u8) -> bool {
    matches!(b, 0xCC | 0xD2 | 0xDE | 0xEC | 0xF2)
}

const fn is_word_byte_w1258(b: u8) -> bool {
    b.is_ascii_alphabetic()
        || matches!(
            b,
            0xC0..=0xD6 | 0xD8..=0xF6 | 0xF8..=0xFE
        )
}

/// Lowercases a Windows-1258 letter byte (ASCII or Vietnamese extended Latin).
const fn lower_w1258(b: u8) -> u8 {
    match b {
        b'A'..=b'Z' | 0xC0..=0xD6 | 0xD8..=0xDD => b + 32,
        _ => b,
    }
}

/// Returns `true` if a lowercased Windows-1258 byte is a Vietnamese vowel (base or precomposed).
const fn is_viet_vowel_lower(b: u8) -> bool {
    matches!(
        b,
        b'a' | b'e'
            | b'i'
            | b'o'
            | b'u'
            | b'y'
            | 0xE0 // à
            | 0xE1 // á
            | 0xE2 // â
            | 0xE3 // ă
            | 0xE8 // è
            | 0xE9 // é
            | 0xEA // ê
            | 0xED // í
            | 0xF3 // ó
            | 0xF4 // ô
            | 0xF5 // ơ
            | 0xF9 // ù
            | 0xFA // ú
            | 0xFD // ư
    )
}

/// Returns `true` if a lowercased Windows-1258 vowel byte is precomposed with acute (sắc).
const fn is_precomposed_acute_lower(b: u8) -> bool {
    matches!(b, 0xE1 | 0xE9 | 0xED | 0xF3 | 0xFA)
}

/// Valid Vietnamese onsets in Windows-1258 (longest-first; bare `p` excluded, only `ph` is native).
const W1258_VIET_ONSETS: &[&[u8]] = &[
    b"ngh",
    b"ng",
    b"nh",
    b"ch",
    b"gh",
    b"gi",
    b"kh",
    b"ph",
    b"qu",
    b"th",
    b"tr",
    b"b",
    b"c",
    b"d",
    &[0xF0], // đ
    b"g",
    b"h",
    b"k",
    b"l",
    b"m",
    b"n",
    b"r",
    b"s",
    b"t",
    b"v",
    b"x",
];

const W1258_VIET_CODAS: &[&[u8]] = &[b"", b"c", b"ch", b"m", b"n", b"ng", b"nh", b"p", b"t"];

/// Returns `true` if `tok` (raw Windows-1258 word bytes) forms a single phonologically valid
/// Vietnamese syllable: valid onset + 1..=3 vowel nucleus (with at most one combining tone mark
/// immediately after a vowel) + valid coda, respecting Vietnamese orthographic and stop-coda rules.
fn is_valid_w1258_viet_syllable(tok: &[u8]) -> bool {
    if tok.is_empty() || tok.len() > 9 {
        return false;
    }

    // 1. Verify combining tone marks: at most one, and it MUST immediately follow a vowel.
    //    Strip the combining mark into a small stack buffer of lowercased base letters.
    let mut base = [0u8; 9];
    let mut base_len = 0usize;
    let mut combining_tone: Option<u8> = None;
    let mut has_sac_or_nang = false;
    let mut prev_was_vowel = false;

    for &raw in tok {
        if is_w1258_combining_tone(raw) {
            if !prev_was_vowel || combining_tone.is_some() {
                return false;
            }
            combining_tone = Some(raw);
            if matches!(raw, 0xEC | 0xF2) {
                has_sac_or_nang = true;
            }
            prev_was_vowel = false;
            continue;
        }
        let lb = lower_w1258(raw);
        if is_precomposed_acute_lower(lb) {
            has_sac_or_nang = true;
        }
        prev_was_vowel = is_viet_vowel_lower(lb);
        if base_len >= base.len() {
            return false;
        }
        base[base_len] = lb;
        base_len += 1;
    }

    let s = &base[..base_len];
    if s.is_empty() {
        return false;
    }

    // 2. Match longest valid Vietnamese onset (note: bare `p` is excluded; only `ph` is native).
    let mut onset: &[u8] = b"";
    let mut rest = s;
    for &cand in W1258_VIET_ONSETS {
        if let Some(after) = s.strip_prefix(cand) {
            onset = cand;
            rest = after;
            break;
        }
    }

    // Special case: "gi" followed by a non-vowel/end (e.g. "gì", "giữ" -> 'i' is the nucleus).
    let gi_as_vowel = onset == b"gi" && rest.first().is_none_or(|&b| !is_viet_vowel_lower(b));

    // Orthographic constraints: `c` never precedes i/e/ê (rejects Italian `ciò`), and `k`/`gh`/`ngh`
    // only precede i/y/e/ê.
    if let Some(&first_v) = rest.first() {
        let is_front_vowel = matches!(first_v, b'i' | b'y' | b'e' | 0xE8 | 0xE9 | 0xEA | 0xED);
        if onset == b"c" && is_front_vowel {
            return false;
        }
        if matches!(onset, b"k" | b"gh" | b"ngh") && !is_front_vowel {
            return false;
        }
    }

    // 3. Consume contiguous Vietnamese vowel nucleus (1..=3 vowels).
    let mut nuc_len = 0usize;
    while nuc_len < rest.len() && is_viet_vowel_lower(rest[nuc_len]) {
        nuc_len += 1;
    }
    let total_vowels = nuc_len + usize::from(gi_as_vowel);
    if total_vowels == 0 || total_vowels > 3 {
        return false;
    }
    let nucleus = &rest[..nuc_len];
    let coda = &rest[nuc_len..];

    // 4. Reject non-Vietnamese vowel combinations common in Portuguese CP1252 (`ão`, `ãe`, `õe`).
    let has_breve_a = nucleus.contains(&0xE3);
    for w in nucleus.windows(2) {
        if w[0] == 0xE3 && matches!(w[1], b'o' | b'e' | 0xF3 | 0xF4 | 0xE9 | 0xEA) {
            return false;
        }
        if w[0] == 0xF5 && matches!(w[1], b'e' | 0xE8 | 0xE9 | 0xEA) {
            return false;
        }
    }

    // 5. Validate coda.
    if !W1258_VIET_CODAS.contains(&coda) {
        return false;
    }

    // `ă` in Vietnamese always requires a coda (`c, m, n, p, t`), rejecting Portuguese `manhã`/`irmã`.
    if has_breve_a && coda.is_empty() {
        return false;
    }

    // Stop codas (`c, ch, p, t`) in Vietnamese can only carry sắc or nặng tone, rejecting Czech
    // words like `být` (decoded as `bưt` with ngang tone).
    if matches!(coda, b"c" | b"ch" | b"p" | b"t") && !has_sac_or_nang {
        return false;
    }

    true
}

fn looks_like_spanish_inverted_punct(bytes: &[u8]) -> bool {
    let high_count = bytes.iter().filter(|&&b| b >= 0x80).count();
    let inverted_punct = bytes
        .windows(2)
        .any(|w| matches!(w[0], 0xA1 | 0xBF) && w[1].is_ascii_alphabetic());
    inverted_punct && high_count <= 2
}

#[inline]
const fn is_sjis_lead(b: u8) -> bool {
    matches!(b, 0x81..=0x9F | 0xE0..=0xEF)
}

#[inline]
const fn is_sjis_trail(b: u8) -> bool {
    matches!(b, 0x40..=0x7E | 0x80..=0xFC)
}

/// Disambiguates short `Shift_JIS` runs (e.g. 3-kanji SRT cues embedded in mostly ASCII timing/markup)
/// that `chardetng` can misclassify as Windows-1250/1252.
fn looks_like_short_shift_jis(bytes: &[u8]) -> bool {
    let mut i = 0usize;
    let mut both_high_pairs = 0usize;
    let mut c1_non_alpha_leads = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b < 0x80 {
            i += 1;
            continue;
        }
        if is_sjis_lead(b) && i + 1 < bytes.len() && is_sjis_trail(bytes[i + 1]) {
            if bytes[i + 1] >= 0x80 {
                both_high_pairs += 1;
            }
            // Exclude Windows-1250/1252 letter slots (`Š`, `Œ`, `Ž`, `š`, `œ`, `ž`, `Ÿ`).
            if matches!(b, 0x81..=0x9F)
                && !matches!(b, 0x8A | 0x8C | 0x8E | 0x9A | 0x9C | 0x9E | 0x9F)
            {
                c1_non_alpha_leads += 1;
            }
            i += 2;
            continue;
        }
        return false;
    }
    if both_high_pairs < 2 || c1_non_alpha_leads == 0 {
        return false;
    }
    let (decoded, _, had_errors) = SHIFT_JIS.decode(bytes);
    if had_errors {
        return false;
    }
    decoded.chars().filter(|&c| !c.is_ascii()).all(|c| {
        matches!(
            c as u32,
            0x3000..=0x30FF | 0x4E00..=0x9FFF | 0xFF00..=0xFFEF
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use encoding_rs::SHIFT_JIS;

    #[test]
    fn detects_utf8_bom_and_plain_utf8() {
        let mut with_bom = vec![0xEF, 0xBB, 0xBF];
        with_bom.extend_from_slice("Xin chào Tiếng Việt".as_bytes());
        let (text, enc) = decode_bytes(&with_bom);
        assert_eq!(text, "Xin chào Tiếng Việt");
        assert_eq!(enc.name, "UTF-8");
        assert!(enc.has_bom);
        assert!(!enc.had_errors);

        let (text2, enc2) = decode_bytes("Hello 日本語".as_bytes());
        assert_eq!(text2, "Hello 日本語");
        assert_eq!(enc2.name, "UTF-8");
        assert!(!enc2.has_bom);
    }

    #[test]
    fn detects_utf16_le_and_be_with_bom() {
        let sample = "[Script Info]\r\nTitle: Tiếng Việt 日本語";
        let mut le = vec![0xFF, 0xFE];
        for u in sample.encode_utf16() {
            le.extend_from_slice(&u.to_le_bytes());
        }
        let (text_le, enc_le) = decode_bytes(&le);
        assert_eq!(text_le, sample);
        assert_eq!(enc_le.name, "UTF-16LE");
        assert!(enc_le.has_bom);

        let mut be = vec![0xFE, 0xFF];
        for u in sample.encode_utf16() {
            be.extend_from_slice(&u.to_be_bytes());
        }
        let (big_text, big_enc) = decode_bytes(&be);
        assert_eq!(big_text, sample);
        assert_eq!(big_enc.name, "UTF-16BE");
        assert!(big_enc.has_bom);
    }

    #[test]
    fn detects_utf32_be_and_truncated_utf32_with_bom() {
        let sample = "[Script Info]\nTitle: Hello 日本語";
        let mut be = vec![0x00, 0x00, 0xFE, 0xFF];
        for ch in sample.chars() {
            be.extend_from_slice(&(ch as u32).to_be_bytes());
        }
        let (decoded, enc) = decode_bytes(&be);
        assert_eq!(decoded, sample);
        assert_eq!(enc.name, "UTF-32BE");
        assert!(enc.has_bom);
        assert!(!enc.had_errors);

        be.push(0x00);
        let (trunc_text, trunc_enc) = decode_bytes(&be);
        assert_eq!(trunc_enc.name, "UTF-32BE");
        assert!(trunc_enc.had_errors);
        assert!(trunc_text.ends_with('\u{FFFD}'));
    }

    #[test]
    fn detects_shift_jis_and_gb18030() {
        let jp = "日本語の字幕テストです。これはShift-JISで書かれた会話です。";
        let (sjis_bytes, _, _) = SHIFT_JIS.encode(jp);
        let (decoded_jp, enc_jp) = decode_bytes(&sjis_bytes);
        assert_eq!(enc_jp.name, "Shift_JIS");
        assert_eq!(decoded_jp, jp);

        let zh = "这是一段用于测试简体中文字符集自动检测的字幕文本内容。";
        let (gb_bytes, _, _) = GB18030.encode(zh);
        let (decoded_zh, enc_zh) = decode_bytes(&gb_bytes);
        assert_eq!(enc_zh.name, "gb18030");
        assert_eq!(decoded_zh, zh);
    }

    #[test]
    fn detects_short_shift_jis_embedded_in_ascii_srt() {
        let mut bytes =
            b"1\n00:00:01,000 --> 00:00:02,000\n<font face=\"Arial\" size=\"24\">".to_vec();
        bytes.extend_from_slice(&[0x93, 0xFA, 0x96, 0x7B, 0x8C, 0xEA]); // "日本語" in Shift_JIS
        bytes.extend_from_slice(b"</font>\n");
        let (decoded, enc) = decode_bytes(&bytes);
        assert_eq!(enc.name, "Shift_JIS");
        assert!(decoded.contains("日本語"), "decoded was: {decoded}");

        let (cp1252_quotes, _, unmappable) =
            WINDOWS_1252.encode("1\n00:00:01,000 --> 00:00:02,000\n“Hello”—said Zoë!\n");
        assert!(!unmappable);
        let (decoded_latin, enc_latin) = decode_bytes(&cp1252_quotes);
        assert_ne!(enc_latin.name, "Shift_JIS");
        assert!(decoded_latin.contains("“Hello”—said Zoë!"));
    }

    #[test]
    fn table_driven_short_windows_1258_vs_cp1252() {
        // Short 1-3 word Vietnamese phrases in Windows-1258 (using combining tone marks as
        // required by Windows-1258 encoding).
        let vietnamese_samples = [
            "Vi\u{00EA}\u{0323}t",
            "\u{0111}\u{01B0}\u{01A1}\u{0323}c kh\u{00F4}ng",
            "Ti\u{00EA}\u{0301}ng Vi\u{00EA}\u{0323}t",
            "Xin cha\u{0300}o",
            "Ca\u{0309}m \u{01A1}n",
            "Ta\u{0323}m bi\u{00EA}\u{0323}t",
            "\u{0103}n c\u{01A1}m",
            "\u{0111}i ngu\u{0309}",
            "kh\u{00F4}ng sao \u{0111}\u{00E2}u",
            "t\u{00F4}i bi\u{00EA}\u{0301}t",
            "c\u{00F3} th\u{00EA}\u{0309}",
            "m\u{00F4}\u{0323}t chu\u{0301}t",
            "nhanh l\u{00EA}n na\u{0300}o",
            "\u{0111}\u{01B0}\u{0300}ng lo",
            "he\u{0323}n g\u{0103}\u{0323}p la\u{0323}i",
            "ng\u{01B0}\u{01A1}\u{0300}i ba\u{0323}n",
            "c\u{00E2}u chuy\u{00EA}\u{0323}n",
            "b\u{0103}\u{0301}t \u{0111}\u{00E2}\u{0300}u",
            "k\u{00EA}\u{0301}t thu\u{0301}c",
            "phu\u{0323} \u{0111}\u{00EA}\u{0300}",
            "m\u{01A1} \u{01B0}\u{01A1}\u{0301}c",
            "500\u{20AB}",
            "b\u{01B0}\u{0301}t pha\u{0301}",
            "\u{0110}e\u{0323}p qua\u{0301}",
        ];

        for sample in vietnamese_samples {
            let (bytes, _, unmappable) = WINDOWS_1258.encode(sample);
            assert!(
                !unmappable,
                "test sample `{sample}` must be representable in Windows-1258"
            );
            let (decoded, enc) = decode_bytes(&bytes);
            assert_eq!(
                enc.name, "windows-1258",
                "failed to detect Windows-1258 for `{sample}` (got `{}`)",
                enc.name
            );
            assert_eq!(decoded, sample);
        }

        // Short 1-3 word French / Spanish / German / Portuguese / Italian / Czech CP1252 phrases
        // that must NOT be misclassified as Windows-1258.
        let cp1252_samples = [
            // French
            "Café crème",
            "Déjà vu",
            "Naïve élève",
            "Garçon français",
            "Très bien",
            "Où es-tu ?",
            "À bientôt",
            "Ça va bien",
            "Noël joyeux",
            "Cœur brisé",
            // Spanish
            "¡Hola amigo!",
            "¿Cómo estás?",
            "Mañana mismo",
            "Niño pequeño",
            "Español clásico",
            "Corazón roto",
            // German
            "Grüße aus Köln",
            "Straße überqueren",
            "Schöne Träume",
            "München fährt",
            "Äpfel und Öl",
            "Überraschung!",
        ];

        for sample in cp1252_samples {
            let (bytes, _, unmappable) = WINDOWS_1252.encode(sample);
            assert!(
                !unmappable,
                "test sample `{sample}` must be representable in Windows-1252"
            );
            let (decoded, enc) = decode_bytes(&bytes);
            assert_ne!(
                enc.name, "windows-1258",
                "misclassified CP1252 sample `{sample}` as windows-1258"
            );
            assert_eq!(
                decoded, sample,
                "lossy decode for `{sample}` under `{}`",
                enc.name
            );
        }
    }

    #[test]
    fn table_driven_short_portuguese_italian_czech_not_1258() {
        let portuguese_samples = [
            "Não sei",
            "Então vamos",
            "Bom dia, mãe",
            "Coração partido",
            "Mais informações",
            "Ele põe",
            "Manhã clara",
            "Pão quente",
        ];
        for sample in portuguese_samples {
            let (bytes, _, unmappable) = WINDOWS_1252.encode(sample);
            assert!(
                !unmappable,
                "test sample `{sample}` must be representable in Windows-1252"
            );
            let (decoded, enc) = decode_bytes(&bytes);
            assert_ne!(
                enc.name, "windows-1258",
                "misclassified Portuguese CP1252 `{sample}` as windows-1258"
            );
            assert_eq!(
                decoded, sample,
                "lossy decode for `{sample}` under `{}`",
                enc.name
            );
        }

        // Short Italian and Czech CP1252 phrases containing bytes (`ì`, `ò`, `ý`) that overlap
        // Windows-1258 combining marks / `ư` must never be misdetected as Windows-1258.
        let italian_and_czech_samples = [
            // Italian (ì, ò, può, ciò, sì, però)
            "Così sia",
            "Però non so",
            "Non può essere",
            "Ciò è vero",
            "Sì, va bene",
            "Farò del mio meglio",
            "Più tardi",
            // Czech (ý in CP1252-compatible short phrases)
            "Dobrý den",
            "Nový film",
            "Být nebo nebýt",
            "Který den?",
            "Velký den",
            "Týden volna",
            "Mýtus pravdy",
        ];

        for sample in italian_and_czech_samples {
            let (bytes, _, unmappable) = WINDOWS_1252.encode(sample);
            assert!(
                !unmappable,
                "test sample `{sample}` must be representable in Windows-1252"
            );
            let (_decoded, enc) = decode_bytes(&bytes);
            assert_ne!(
                enc.name, "windows-1258",
                "misclassified CP1252 sample `{sample}` as windows-1258"
            );
        }
    }

    #[test]
    fn bomless_utf16_rejects_sparse_stray_nuls_and_preserves_real_wide_files() {
        // Reproduces real-app QA bug (`fake-vtt-mixed.vtt`): 82 bytes of ASCII WebVTT text with
        // 1 stray odd-offset NUL byte (1/41 pairs) and non-UTF-8 tail bytes.
        let mut fake_vtt_odd = Vec::from(&b"WEBVTT\n\n00:00:01.000 --> 00:00:02.000\n"[..]);
        fake_vtt_odd
            .extend_from_slice(b"Hello\x00world\n\nTrailing mixed text \x80\x81\x82\x83 tail!\n");
        assert_eq!(fake_vtt_odd.len(), 82);
        assert_eq!(
            decode_bomless_wide(&fake_vtt_odd),
            None,
            "single odd NUL in 82-byte ASCII+binary file must not match UTF-16LE"
        );
        let (_, enc_odd) = decode_bytes(&fake_vtt_odd);
        assert!(
            !enc_odd.name.starts_with("UTF-16"),
            "decoded as unexpected wide encoding: {enc_odd:?}"
        );

        // Even-offset single stray NUL in 82-byte non-UTF-8 VTT must not match UTF-16BE.
        let mut fake_vtt_even = Vec::from(&b"WEBVTT\n\n00:00:01.000 --> 00:00:02.000\n"[..]);
        fake_vtt_even
            .extend_from_slice(b"Hell\x00oworld\n\nTrailing mixed text \x80\x81\x82\x83 tail!\n");
        assert_eq!(fake_vtt_even.len(), 82);
        assert_eq!(
            decode_bomless_wide(&fake_vtt_even),
            None,
            "single even NUL in 82-byte ASCII+binary file must not match UTF-16BE"
        );

        // Sparse NULs (<25%) and pure-ASCII C-string NUL padding must not match UTF-16.
        for sparse in [
            &b"Hi!\0"[..],
            &b"ABC\0DEF\0"[..],
            &b"WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nA\0B\0C\0\x80\x81trailing ASCII payload!\n"
                [..],
        ] {
            assert_eq!(
                decode_bomless_wide(sparse),
                None,
                "sparse NUL payload {sparse:?} must not match BOM-less wide"
            );
        }

        // Valid BOM-less UTF-16LE/BE cases (short, CJK+U+3000/U+4E00, emoji straddling 4096 bytes).
        let encode_16 = |s: &str, be: bool| -> Vec<u8> {
            s.encode_utf16()
                .flat_map(|u| if be { u.to_be_bytes() } else { u.to_le_bytes() })
                .collect()
        };
        for be in [false, true] {
            let expected = if be { "UTF-16BE" } else { "UTF-16LE" };
            for short in [
                "AB",
                "A\u{65E5}",
                "A\u{1F642}",
                "Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,\u{3000}\u{4E00}日本語\n",
            ] {
                let bytes = encode_16(short, be);
                let (decoded, enc) = decode_bomless_wide(&bytes)
                    .unwrap_or_else(|| panic!("expected {expected} for {short:?}"));
                assert_eq!(enc.name, expected);
                assert!(!enc.has_bom);
                assert_eq!(decoded, short);
            }

            // Emoji surrogate pair intentionally spanning sample offset 4096 (2047 ASCII chars + 🙂).
            let mut prefix = "A".repeat(2047);
            prefix.push('\u{1F642}');
            prefix.push_str("\nEnd");
            let boundary_bytes = encode_16(&prefix, be);
            let (decoded, enc) = decode_bomless_wide(&boundary_bytes)
                .unwrap_or_else(|| panic!("expected {expected} across 4096 boundary"));
            assert_eq!(enc.name, expected);
            assert!(!enc.had_errors);
            assert_eq!(decoded, prefix);
        }
    }
}
