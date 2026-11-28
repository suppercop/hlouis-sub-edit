//! Vietnamese tone-mark placement styles.
//!
//! Two conventions exist for the open syllables whose rhyme is `oa`, `oe` or `uy`:
//! the *traditional* style puts the tone on the first vowel (`hòa`, `khỏe`, `thủy`) and the
//! *modern* style on the second (`hoà`, `khoẻ`, `thuỷ`). Only those syllables differ; syllables
//! with a final consonant (`hoàng`, `khuyến`), a third vowel (`hoài`) or the onsets `qu` / `gi`
//! (`quý`, `già`) are never touched.

use crate::nfc::{is_combining_mark, to_nfc};
use crate::tokenize::{is_url_or_email, plain_segments};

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
const VOWELS: [&str; 12] = [
    "aàảãáạ",
    "ăằẳẵắặ",
    "âầẩẫấậ",
    "eèẻẽéẹ",
    "êềểễếệ",
    "iìỉĩíị",
    "oòỏõóọ",
    "ôồổỗốộ",
    "ơờởỡớợ",
    "uùủũúụ",
    "ưừửữứự",
    "yỳỷỹýỵ",
];

const ROW_A: usize = 0;
const ROW_E: usize = 3;
const ROW_O: usize = 6;
const ROW_U: usize = 9;
const ROW_Y: usize = 11;

/// Returns `(row, tone)` of a lowercase vowel; tone 0 means no tone mark.
fn vowel_info(c: char) -> Option<(usize, usize)> {
    for (row, s) in VOWELS.iter().enumerate() {
        for (tone, ch) in s.chars().enumerate() {
            if ch == c {
                return Some((row, tone));
            }
        }
    }
    None
}

fn vowel_char(row: usize, tone: usize) -> Option<char> {
    VOWELS.get(row).and_then(|s| s.chars().nth(tone))
}

fn lower(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

fn with_case(c: char, upper: bool) -> char {
    if upper {
        c.to_uppercase().next().unwrap_or(c)
    } else {
        c
    }
}

/// Converts one NFC letter run (a single syllable) to `target`, or `None` if it does not differ.
fn convert_syllable(run: &str, target: ToneStyle) -> Option<String> {
    if target == ToneStyle::Both {
        return None;
    }
    let chars: Vec<char> = run.chars().collect();
    let low: Vec<char> = chars.iter().map(|&c| lower(c)).collect();
    // Open syllable only: the run must end with its vowels (a final consonant never changes).
    let vend = low.len();
    let mut vstart = vend;
    while vstart > 0 && vowel_info(low[vstart - 1]).is_some() {
        vstart -= 1;
    }
    if vend - vstart != 2 {
        return None;
    }
    // Onset is consonants only and never `qu` / `gi` (those absorb a vowel).
    let onset = &low[..vstart];
    if onset.last() == Some(&'q') {
        return None;
    }
    if onset.last() == Some(&'g') && low[vstart] == 'i' {
        return None;
    }
    let (r1, t1) = vowel_info(low[vstart])?;
    let (r2, t2) = vowel_info(low[vstart + 1])?;
    let rhyme_ok = (r1 == ROW_O && (r2 == ROW_A || r2 == ROW_E)) || (r1 == ROW_U && r2 == ROW_Y);
    if !rhyme_ok || (t1 != 0) == (t2 != 0) {
        return None;
    }
    let (from_first, tone) = if t1 != 0 { (true, t1) } else { (false, t2) };
    let want_first = target == ToneStyle::Traditional;
    if from_first == want_first {
        return None;
    }
    let (new_t1, new_t2) = if want_first { (tone, 0) } else { (0, tone) };
    let mut out = chars.clone();
    out[vstart] = with_case(vowel_char(r1, new_t1)?, chars[vstart].is_uppercase());
    out[vstart + 1] = with_case(vowel_char(r2, new_t2)?, chars[vstart + 1].is_uppercase());
    Some(out.into_iter().collect())
}

/// Calls `f(start, end)` for every letter run (letters + combining marks) of plain text.
fn for_each_run(text: &str, mut f: impl FnMut(usize, usize)) {
    for (seg_s, seg_e) in plain_segments(text) {
        let seg = &text[seg_s..seg_e];
        let mut pos = 0usize;
        for chunk in seg.split_whitespace() {
            let Some(rel) = seg[pos..].find(chunk) else {
                continue;
            };
            let abs = seg_s + pos + rel;
            pos += rel + chunk.len();
            if is_url_or_email(chunk) {
                continue;
            }
            let mut start: Option<usize> = None;
            for (i, ch) in chunk.char_indices() {
                if ch.is_alphabetic() || is_combining_mark(ch) {
                    if start.is_none() {
                        start = Some(i);
                    }
                } else if let Some(s) = start.take() {
                    f(abs + s, abs + i);
                }
            }
            if let Some(s) = start {
                f(abs + s, abs + chunk.len());
            }
        }
    }
}

/// Converts a single word (as returned by the tokenizer, possibly hyphenated) to `target`.
#[must_use]
pub fn convert_word(word: &str, target: ToneStyle) -> Option<String> {
    let mut out = String::with_capacity(word.len());
    let mut changed = false;
    let mut last = 0usize;
    for_each_run(word, |s, e| {
        let nfc = to_nfc(&word[s..e]);
        if let Some(conv) = convert_syllable(&nfc, target) {
            out.push_str(&word[last..s]);
            out.push_str(&conv);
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

/// Finds every syllable in `text` written in the style opposite to `target`
/// (always empty for [`ToneStyle::Both`]).
#[must_use]
pub fn find_tone_changes(text: &str, target: ToneStyle) -> Vec<ToneChange> {
    let mut out = Vec::new();
    if target == ToneStyle::Both || text.is_empty() {
        return out;
    }
    for_each_run(text, |s, e| {
        let nfc = to_nfc(&text[s..e]);
        if let Some(conv) = convert_syllable(&nfc, target) {
            out.push(ToneChange {
                start: s,
                end: e,
                original: text[s..e].to_owned(),
                converted: conv,
            });
        }
    });
    out
}

/// Rewrites `text` into `target` style. Override blocks, drawings and untouched words stay
/// byte-identical; converted syllables are NFC. Returns `None` if nothing changes.
#[must_use]
pub fn normalize_tone_marks(text: &str, target: ToneStyle) -> Option<String> {
    let changes = find_tone_changes(text, target);
    if changes.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(text.len());
    let mut last = 0usize;
    for c in &changes {
        out.push_str(&text[last..c.start]);
        out.push_str(&c.converted);
        last = c.end;
    }
    out.push_str(&text[last..]);
    Some(out)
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
