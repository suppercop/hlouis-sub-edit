//! Vietnamese tone-mark placement styles.
//!
//! Two conventions exist for the open syllables whose rhyme is `oa`, `oe` or `uy`:
//! the *traditional* style puts the tone on the first vowel (`hòa`, `khỏe`, `thủy`) and the
//! *modern* style on the second (`hoà`, `khoẻ`, `thuỷ`). Only those syllables differ; syllables
//! with a final consonant (`hoàng`, `khuyến`), a third vowel (`hoài`) or the onsets `qu` / `gi`
//! (`quý`, `già`) are never touched.

use crate::nfc::{is_combining_mark, to_nfc};
use crate::tokenize::{for_each_plain_segment, for_each_ws_chunk, is_url_or_email};

/// Preferred tone-mark placement style.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ToneStyle {
    /// Tone on the first vowel of `oa` / `oe` / `uy` (`hòa`, `khỏe`, `thủy`).
    #[default]
    Traditional,
    /// Tone on the second vowel (`hoà`, `khoẻ`, `thuỷ`).
    Modern,
    /// Accept both styles (nothing is flagged).
    Both,
}

impl ToneStyle {
    /// Parses a persisted code (`traditional`, `modern`, `both`); unknown values give `None`.
    #[must_use]
    pub fn from_code(code: &str) -> Option<Self> {
        let c = code.trim();
        if c.eq_ignore_ascii_case("traditional") || c.eq_ignore_ascii_case("old") {
            Some(Self::Traditional)
        } else if c.eq_ignore_ascii_case("modern") || c.eq_ignore_ascii_case("new") {
            Some(Self::Modern)
        } else if c.eq_ignore_ascii_case("both") || c.eq_ignore_ascii_case("any") {
            Some(Self::Both)
        } else {
            None
        }
    }

    /// Canonical persisted code.
    #[must_use]
    pub const fn as_code(self) -> &'static str {
        match self {
            Self::Traditional => "traditional",
            Self::Modern => "modern",
            Self::Both => "both",
        }
    }

    /// Style used by the "Normalize tone marks" commands (`Both` normalizes to traditional).
    #[must_use]
    pub const fn normalize_target(self) -> Self {
        match self {
            Self::Both => Self::Traditional,
            other => other,
        }
    }
}

/// One syllable written in the style opposite to the requested one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToneChange {
    pub start: usize,
    pub end: usize,
    /// The word as written (original bytes of the text).
    pub original: String,
    /// The word converted to the requested style (NFC).
    pub converted: String,
}

/// Vowel rows: base letter followed by its five toned forms (grave, hook, tilde, acute, dot).
const VOWELS: [[char; 6]; 12] = [
    ['a', 'à', 'ả', 'ã', 'á', 'ạ'],
    ['ă', 'ằ', 'ẳ', 'ẵ', 'ắ', 'ặ'],
    ['â', 'ầ', 'ẩ', 'ẫ', 'ấ', 'ậ'],
    ['e', 'è', 'ẻ', 'ẽ', 'é', 'ẹ'],
    ['ê', 'ề', 'ể', 'ễ', 'ế', 'ệ'],
    ['i', 'ì', 'ỉ', 'ĩ', 'í', 'ị'],
    ['o', 'ò', 'ỏ', 'õ', 'ó', 'ọ'],
    ['ô', 'ồ', 'ổ', 'ỗ', 'ố', 'ộ'],
    ['ơ', 'ờ', 'ở', 'ỡ', 'ớ', 'ợ'],
    ['u', 'ù', 'ủ', 'ũ', 'ú', 'ụ'],
    ['ư', 'ừ', 'ử', 'ữ', 'ứ', 'ự'],
    ['y', 'ỳ', 'ỷ', 'ỹ', 'ý', 'ỵ'],
];

const ROW_A: usize = 0;
const ROW_E: usize = 3;
const ROW_O: usize = 6;
const ROW_U: usize = 9;
const ROW_Y: usize = 11;

/// Returns `(row, tone)` of a lowercase vowel in O(1); tone 0 means no tone mark.
#[inline]
const fn vowel_info(c: char) -> Option<(usize, usize)> {
    match c {
        'a' => Some((0, 0)),
        'à' => Some((0, 1)),
        'ả' => Some((0, 2)),
        'ã' => Some((0, 3)),
        'á' => Some((0, 4)),
        'ạ' => Some((0, 5)),
        'ă' => Some((1, 0)),
        'ằ' => Some((1, 1)),
        'ẳ' => Some((1, 2)),
        'ẵ' => Some((1, 3)),
        'ắ' => Some((1, 4)),
        'ặ' => Some((1, 5)),
        'â' => Some((2, 0)),
        'ầ' => Some((2, 1)),
        'ẩ' => Some((2, 2)),
        'ẫ' => Some((2, 3)),
        'ấ' => Some((2, 4)),
        'ậ' => Some((2, 5)),
        'e' => Some((3, 0)),
        'è' => Some((3, 1)),
        'ẻ' => Some((3, 2)),
        'ẽ' => Some((3, 3)),
        'é' => Some((3, 4)),
        'ẹ' => Some((3, 5)),
        'ê' => Some((4, 0)),
        'ề' => Some((4, 1)),
        'ể' => Some((4, 2)),
        'ễ' => Some((4, 3)),
        'ế' => Some((4, 4)),
        'ệ' => Some((4, 5)),
        'i' => Some((5, 0)),
        'ì' => Some((5, 1)),
        'ỉ' => Some((5, 2)),
        'ĩ' => Some((5, 3)),
        'í' => Some((5, 4)),
        'ị' => Some((5, 5)),
        'o' => Some((6, 0)),
        'ò' => Some((6, 1)),
        'ỏ' => Some((6, 2)),
        'õ' => Some((6, 3)),
        'ó' => Some((6, 4)),
        'ọ' => Some((6, 5)),
        'ô' => Some((7, 0)),
        'ồ' => Some((7, 1)),
        'ổ' => Some((7, 2)),
        'ỗ' => Some((7, 3)),
        'ố' => Some((7, 4)),
        'ộ' => Some((7, 5)),
        'ơ' => Some((8, 0)),
        'ờ' => Some((8, 1)),
        'ở' => Some((8, 2)),
        'ỡ' => Some((8, 3)),
        'ớ' => Some((8, 4)),
        'ợ' => Some((8, 5)),
        'u' => Some((9, 0)),
        'ù' => Some((9, 1)),
        'ủ' => Some((9, 2)),
        'ũ' => Some((9, 3)),
        'ú' => Some((9, 4)),
        'ụ' => Some((9, 5)),
        'ư' => Some((10, 0)),
        'ừ' => Some((10, 1)),
        'ử' => Some((10, 2)),
        'ữ' => Some((10, 3)),
        'ứ' => Some((10, 4)),
        'ự' => Some((10, 5)),
        'y' => Some((11, 0)),
        'ỳ' => Some((11, 1)),
        'ỷ' => Some((11, 2)),
        'ỹ' => Some((11, 3)),
        'ý' => Some((11, 4)),
        'ỵ' => Some((11, 5)),
        _ => None,
    }
}

#[inline]
const fn vowel_char(row: usize, tone: usize) -> Option<char> {
    if row < 12 && tone < 6 {
        Some(VOWELS[row][tone])
    } else {
        None
    }
}

#[inline]
fn lower(c: char) -> char {
    if c.is_ascii() {
        c.to_ascii_lowercase()
    } else if matches!(c, '\u{00E0}'..='\u{00FF}' | '\u{1EA1}'..='\u{1EF9}') && (c as u32) & 1 == 1
    {
        // Fast path for already-lowercase Vietnamese extended vowels (odd codepoints in U+1EA0..U+1EF9).
        c
    } else if matches!(c, '\u{1EA0}'..='\u{1EF8}') && (c as u32) & 1 == 0 {
        // Uppercase Vietnamese extended vowels (even codepoints in U+1EA0..U+1EF8) -> +1.
        char::from_u32((c as u32) + 1).unwrap_or(c)
    } else {
        c.to_lowercase().next().unwrap_or(c)
    }
}

#[inline]
fn with_case(c: char, upper: bool) -> char {
    if upper {
        if c.is_ascii() {
            c.to_ascii_uppercase()
        } else {
            c.to_uppercase().next().unwrap_or(c)
        }
    } else {
        c
    }
}

/// Converts one NFC letter run (a single syllable) to `target`, writing the converted chars into
/// `out` and returning `true` if the syllable differs.
#[inline]
fn convert_syllable_into(run: &str, target: ToneStyle, out: &mut String) -> bool {
    if target == ToneStyle::Both || run.is_ascii() {
        return false;
    }
    // No Vietnamese syllable exceeds 7 chars; use a fixed stack buffer to avoid heap allocation.
    let mut chars = ['\0'; 16];
    let mut low = ['\0'; 16];
    let mut len = 0usize;
    for ch in run.chars() {
        if len >= 16 {
            return false;
        }
        chars[len] = ch;
        low[len] = lower(ch);
        len += 1;
    }
    // Open syllable only: the run must end with its vowels (a final consonant never changes).
    let vend = len;
    let mut vstart = vend;
    while vstart > 0 && vowel_info(low[vstart - 1]).is_some() {
        vstart -= 1;
    }
    if vend - vstart != 2 {
        return false;
    }
    // Onset is consonants only and never `qu` / `gi` (those absorb a vowel).
    let onset = &low[..vstart];
    if onset.last() == Some(&'q') {
        return false;
    }
    if onset.last() == Some(&'g') && low[vstart] == 'i' {
        return false;
    }
    let Some((r1, t1)) = vowel_info(low[vstart]) else {
        return false;
    };
    let Some((r2, t2)) = vowel_info(low[vstart + 1]) else {
        return false;
    };
    let rhyme_ok = (r1 == ROW_O && (r2 == ROW_A || r2 == ROW_E)) || (r1 == ROW_U && r2 == ROW_Y);
    if !rhyme_ok || (t1 != 0) == (t2 != 0) {
        return false;
    }
    let (from_first, tone) = if t1 != 0 { (true, t1) } else { (false, t2) };
    let want_first = target == ToneStyle::Traditional;
    if from_first == want_first {
        return false;
    }
    let (new_t1, new_t2) = if want_first { (tone, 0) } else { (0, tone) };
    let (Some(c1), Some(c2)) = (vowel_char(r1, new_t1), vowel_char(r2, new_t2)) else {
        return false;
    };
    chars[vstart] = with_case(c1, chars[vstart].is_uppercase());
    chars[vstart + 1] = with_case(c2, chars[vstart + 1].is_uppercase());
    for &c in &chars[..len] {
        out.push(c);
    }
    true
}

#[inline]
fn scan_runs_in_segment(text: &str, seg_s: usize, seg_e: usize, f: &mut impl FnMut(usize, usize)) {
    let seg = &text[seg_s..seg_e];
    for_each_ws_chunk(seg, seg_s, |abs, chunk| {
        if is_url_or_email(chunk) {
            return;
        }
        let bytes = chunk.as_bytes();
        let len = bytes.len();
        let mut i = 0usize;
        let mut start: Option<usize> = None;
        while i < len {
            let b = bytes[i];
            if b < 0x80 {
                if b.is_ascii_alphabetic() {
                    if start.is_none() {
                        start = Some(i);
                    }
                } else if let Some(s) = start.take() {
                    f(abs + s, abs + i);
                }
                i += 1;
            } else if b == 0xE1 && i + 1 < len && (bytes[i + 1] == 0xBA || bytes[i + 1] == 0xBB) {
                if start.is_none() {
                    start = Some(i);
                }
                i += 3;
            } else if (0xC3..=0xC6).contains(&b)
                && i + 1 < len
                && !(b == 0xC3 && (bytes[i + 1] == 0x97 || bytes[i + 1] == 0xB7))
            {
                if start.is_none() {
                    start = Some(i);
                }
                i += 2;
            } else {
                let Some(ch) = chunk[i..].chars().next() else {
                    break;
                };
                if ch.is_alphabetic() || is_combining_mark(ch) {
                    if start.is_none() {
                        start = Some(i);
                    }
                } else if let Some(s) = start.take() {
                    f(abs + s, abs + i);
                }
                i += ch.len_utf8();
            }
        }
        if let Some(s) = start {
            f(abs + s, abs + len);
        }
    });
}

/// Calls `f(start, end)` for every letter run (letters + combining marks) of plain text.
#[inline]
fn for_each_run(text: &str, mut f: impl FnMut(usize, usize)) {
    for_each_plain_segment(text, |seg_s, seg_e| {
        scan_runs_in_segment(text, seg_s, seg_e, &mut f);
    });
}

/// Converts a single word (as returned by the tokenizer, possibly hyphenated) to `target`.
#[must_use]
pub fn convert_word(word: &str, target: ToneStyle) -> Option<String> {
    if target == ToneStyle::Both || word.is_ascii() {
        return None;
    }
    let mut out = String::new();
    let mut changed = false;
    let mut last = 0usize;
    let mut conv_buf = String::new();
    for_each_run(word, |s, e| {
        let slice = &word[s..e];
        if slice.is_ascii() {
            return;
        }
        let nfc = to_nfc(slice);
        conv_buf.clear();
        if convert_syllable_into(&nfc, target, &mut conv_buf) {
            if !changed {
                out.reserve(word.len());
            }
            out.push_str(&word[last..s]);
            out.push_str(&conv_buf);
            last = e;
            changed = true;
        }
    });
    if changed {
        out.push_str(&word[last..]);
        Some(out)
    } else {
        None
    }
}

/// Streams tone-style mismatches over pre-computed plain segments reusing one scratch `String`.
#[inline]
pub(crate) fn for_each_tone_change_in_segments<'a>(
    text: &'a str,
    segments: &[(usize, usize)],
    target: ToneStyle,
    mut f: impl FnMut(usize, usize, &'a str, &str),
) {
    if target == ToneStyle::Both || text.is_empty() || text.is_ascii() {
        return;
    }
    let mut conv_buf = String::with_capacity(16);
    for &(seg_s, seg_e) in segments {
        scan_runs_in_segment(text, seg_s, seg_e, &mut |s, e| {
            let slice = &text[s..e];
            if slice.is_ascii() {
                return;
            }
            let nfc = to_nfc(slice);
            conv_buf.clear();
            if convert_syllable_into(&nfc, target, &mut conv_buf) {
                f(s, e, slice, &conv_buf);
            }
        });
    }
}

/// Finds every syllable in `text` written in the style opposite to `target`
/// (always empty for [`ToneStyle::Both`]).
#[must_use]
pub fn find_tone_changes(text: &str, target: ToneStyle) -> Vec<ToneChange> {
    let mut out = Vec::new();
    if target == ToneStyle::Both || text.is_empty() || text.is_ascii() {
        return out;
    }
    let mut conv_buf = String::with_capacity(16);
    for_each_run(text, |s, e| {
        let slice = &text[s..e];
        if slice.is_ascii() {
            return;
        }
        let nfc = to_nfc(slice);
        conv_buf.clear();
        if convert_syllable_into(&nfc, target, &mut conv_buf) {
            out.push(ToneChange {
                start: s,
                end: e,
                original: slice.to_owned(),
                converted: conv_buf.clone(),
            });
        }
    });
    out
}

/// Rewrites `text` into `target` style. Override blocks, drawings and untouched words stay
/// byte-identical; converted syllables are NFC. Returns `None` if nothing changes.
#[must_use]
pub fn normalize_tone_marks(text: &str, target: ToneStyle) -> Option<String> {
    if target == ToneStyle::Both || text.is_empty() || text.is_ascii() {
        return None;
    }
    let mut out = String::new();
    let mut changed = false;
    let mut last = 0usize;
    let mut conv_buf = String::new();
    for_each_run(text, |s, e| {
        let slice = &text[s..e];
        if slice.is_ascii() {
            return;
        }
        let nfc = to_nfc(slice);
        conv_buf.clear();
        if convert_syllable_into(&nfc, target, &mut conv_buf) {
            if !changed {
                out.reserve(text.len());
            }
            out.push_str(&text[last..s]);
            out.push_str(&conv_buf);
            last = e;
            changed = true;
        }
    });
    if changed {
        out.push_str(&text[last..]);
        Some(out)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ToneStyle::{Modern, Traditional};

    const PAIRS: [(&str, &str); 12] = [
        ("hòa", "hoà"),
        ("hóa", "hoá"),
        ("họa", "hoạ"),
        ("hỏa", "hoả"),
        ("hõa", "hoã"),
        ("khỏe", "khoẻ"),
        ("thủy", "thuỷ"),
        ("lũy", "luỹ"),
        ("tùy", "tuỳ"),
        ("tòa", "toà"),
        ("òa", "oà"),
        ("xòe", "xoè"),
    ];

    #[test]
    fn every_pair_converts_both_ways() {
        for (old, new) in PAIRS {
            assert_eq!(
                convert_word(new, Traditional).as_deref(),
                Some(old),
                "{new}"
            );
            assert_eq!(convert_word(old, Modern).as_deref(), Some(new), "{old}");
            assert_eq!(convert_word(old, Traditional), None, "{old}");
            assert_eq!(convert_word(new, Modern), None, "{new}");
            assert_eq!(convert_word(new, ToneStyle::Both), None);
        }
    }

    #[test]
    fn never_change_list() {
        for w in [
            "hoàng", "khuyến", "huỳnh", "thuận", "quý", "quà", "quỳ", "già", "giữ", "giỏi", "hoài",
            "khuya", "hoa", "thuy", "tuần", "toán", "người", "đây", "mùa", "chúa", "của",
        ] {
            assert_eq!(convert_word(w, Traditional), None, "{w}");
            assert_eq!(convert_word(w, Modern), None, "{w}");
        }
    }

    #[test]
    fn capitalisation_is_kept() {
        assert_eq!(convert_word("Hoà", Traditional).as_deref(), Some("Hòa"));
        assert_eq!(convert_word("THUỶ", Traditional).as_deref(), Some("THỦY"));
        assert_eq!(convert_word("Khỏe", Modern).as_deref(), Some("Khoẻ"));
        assert_eq!(convert_word("TÒA", Modern).as_deref(), Some("TOÀ"));
    }

    #[test]
    fn nfd_input_is_normalised_to_nfc() {
        let nfd_modern = "hoa\u{0300}";
        assert_eq!(
            convert_word(nfd_modern, Traditional).as_deref(),
            Some("hòa")
        );
        let nfd_traditional = "ho\u{0300}a";
        assert_eq!(convert_word(nfd_traditional, Traditional), None);
        assert_eq!(
            convert_word(nfd_traditional, Modern).as_deref(),
            Some("hoà")
        );
        let t = "Chào thuy\u{0309} thủ";
        assert_eq!(
            normalize_tone_marks(t, Traditional).as_deref(),
            Some("Chào thủy thủ")
        );
    }

    #[test]
    fn mixed_lines_with_tags_only_touch_plain_text() {
        let line =
            r"{\an8\pos(1,2)\fnhoà}Hoà bình\Nthuỷ thủ{\p1}m 0 0 l hoà{\p0} toà https://a.b/hoà";
        let got = normalize_tone_marks(line, Traditional).expect("changed");
        assert_eq!(
            got,
            r"{\an8\pos(1,2)\fnhoà}Hòa bình\Nthủy thủ{\p1}m 0 0 l hoà{\p0} tòa https://a.b/hoà"
        );
        assert_eq!(normalize_tone_marks(&got, Traditional), None);
        let changes = find_tone_changes(line, Traditional);
        assert_eq!(changes.len(), 3);
        assert_eq!(&line[changes[0].start..changes[0].end], "Hoà");
        assert_eq!(changes[0].converted, "Hòa");
    }

    #[test]
    fn hyphenated_words_convert_per_syllable() {
        assert_eq!(
            convert_word("hoà-bình", Traditional).as_deref(),
            Some("hòa-bình")
        );
    }

    #[test]
    fn codes_roundtrip() {
        for s in [Traditional, Modern, ToneStyle::Both] {
            assert_eq!(ToneStyle::from_code(s.as_code()), Some(s));
        }
        assert_eq!(ToneStyle::from_code("x"), None);
    }
}
