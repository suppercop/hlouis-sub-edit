//! Pure-Rust Hunspell-compatible spell checker with bundled Vietnamese (`vi_VN`) and
//! English (`en_US`) dictionaries, ASS tag stripping, NFC normalization, per-script language
//! detection, and non-blocking off-UI-thread background checking with a per-line cache.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod hunspell;
pub mod nfc;
pub mod tokenize;
pub mod tone;

pub use hunspell::HunspellDict;
pub use nfc::to_nfc;
pub use tokenize::{WordToken, extract_words};
pub use tone::{ToneChange, ToneStyle, convert_word, find_tone_changes, normalize_tone_marks};

use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::Hash;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, mpsc};
use std::thread;

const BUNDLED_VI_AFF: &str = include_str!("../dicts/vi_VN.aff");
const BUNDLED_VI_DIC: &str = include_str!("../dicts/vi_VN.dic");
const BUNDLED_EN_AFF: &str = include_str!("../dicts/en_US.aff");
const BUNDLED_EN_DIC: &str = include_str!("../dicts/en_US.dic");

/// Language selection for a script or project.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub enum SpellLanguage {
    /// Auto-detect per line (Vietnamese diacritics => `vi`, else `en`; mixed lines check each
    /// word against the right dictionary).
    #[default]
    Auto,
    /// Vietnamese (`vi_VN`).
    Vi,
    /// English (`en_US`).
    En,
    /// Custom Hunspell dictionary code loaded from the user dictionary directory (e.g. `"fr_FR"`).
    Custom(String),
    /// Disabled / no checking.
    None,
}

impl SpellLanguage {
    /// Parses a persisted language code (`"auto"`, `"vi"`, `"vi_VN"`, `"en"`, `"en_US"`, `"none"`,
    /// or any custom code).
    #[must_use]
    pub fn from_code(code: &str) -> Self {
        let c = code.trim();
        if c.is_empty() || c.eq_ignore_ascii_case("auto") {
            Self::Auto
        } else if c.eq_ignore_ascii_case("none") || c.eq_ignore_ascii_case("off") {
            Self::None
        } else if c.eq_ignore_ascii_case("vi") || c.eq_ignore_ascii_case("vi_vn") {
            Self::Vi
        } else if c.eq_ignore_ascii_case("en") || c.eq_ignore_ascii_case("en_us") {
            Self::En
        } else {
            Self::Custom(c.to_owned())
        }
    }

    /// Canonical code suitable for Script Info or settings persistence.
    #[must_use]
    pub fn as_code(&self) -> &str {
        match self {
            Self::Auto => "auto",
            Self::Vi => "vi",
            Self::En => "en",
            Self::Custom(s) => s.as_str(),
            Self::None => "none",
        }
    }
}

/// Why a span is flagged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SpanKind {
    /// A real spelling error (not in the dictionary).
    #[default]
    Spelling,
    /// A valid word written in the other Vietnamese tone-mark style (soft warning); the first
    /// suggestion is the converted word.
    ToneStyle,
}

/// A single flagged word span in the original ASS text, with top suggestions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MisspelledSpan {
    pub start: usize,
    pub end: usize,
    pub word: String,
    pub suggestions: Vec<String>,
    pub kind: SpanKind,
}

/// Returns `true` if `s` contains any Vietnamese-specific letter or diacritic (NFC or NFD).
#[must_use]
pub fn has_vietnamese_diacritics(s: &str) -> bool {
    if s.is_ascii() {
        return false;
    }
    let norm = to_nfc(s);
    norm.chars().any(is_vietnamese_specific_char)
}

const fn is_vietnamese_specific_char(ch: char) -> bool {
    matches!(
        ch,
        'Ă' | 'ă' | 'Đ' | 'đ' | 'Ơ' | 'ơ' | 'Ư' | 'ư' | '\u{1EA0}'
            ..='\u{1EF9}'
                | 'Â'
                | 'â'
                | 'Ê'
                | 'ê'
                | 'Ô'
                | 'ô'
                | 'À'
                | 'à'
                | 'Á'
                | 'á'
                | 'Ã'
                | 'ã'
                | 'È'
                | 'è'
                | 'É'
                | 'é'
                | 'Ì'
                | 'ì'
                | 'Í'
                | 'í'
                | 'Ĩ'
                | 'ĩ'
                | 'Ò'
                | 'ò'
                | 'Ó'
                | 'ó'
                | 'Õ'
                | 'õ'
                | 'Ù'
                | 'ù'
                | 'Ú'
                | 'ú'
                | 'Ũ'
                | 'ũ'
                | 'Ý'
                | 'ý'
    )
}

const fn is_vn_vowel(ch: char) -> bool {
    matches!(
        ch,
        'a' | 'ă'
            | 'â'
            | 'e'
            | 'ê'
            | 'i'
            | 'o'
            | 'ô'
            | 'ơ'
            | 'u'
            | 'ư'
            | 'y'
            | 'à'
            | 'á'
            | 'ả'
            | 'ã'
            | 'ạ'
            | 'ằ'
            | 'ắ'
            | 'ẳ'
            | 'ẵ'
            | 'ặ'
            | 'ầ'
            | 'ấ'
            | 'ẩ'
            | 'ẫ'
            | 'ậ'
            | 'è'
            | 'é'
            | 'ẻ'
            | 'ẽ'
            | 'ẹ'
            | 'ề'
            | 'ế'
            | 'ể'
            | 'ễ'
            | 'ệ'
            | 'ì'
            | 'í'
            | 'ỉ'
            | 'ĩ'
            | 'ị'
            | 'ò'
            | 'ó'
            | 'ỏ'
            | 'õ'
            | 'ọ'
            | 'ồ'
            | 'ố'
            | 'ổ'
            | 'ỗ'
            | 'ộ'
            | 'ờ'
            | 'ớ'
            | 'ở'
            | 'ỡ'
            | 'ợ'
            | 'ù'
            | 'ú'
            | 'ủ'
            | 'ũ'
            | 'ụ'
            | 'ừ'
            | 'ứ'
            | 'ử'
            | 'ữ'
            | 'ự'
            | 'ỳ'
            | 'ý'
            | 'ỷ'
            | 'ỹ'
            | 'ỵ'
    )
}

/// Returns `true` if `word` has the phonetic structure of a single valid Vietnamese syllable:
/// optional Vietnamese onset + 1..=3 Vietnamese vowels + optional Vietnamese coda (no non-VN
/// letters like `f`, `j`, `w`, `z`, and no second vowel group after a coda).
#[must_use]
pub fn is_valid_vietnamese_syllable(word: &str) -> bool {
    const ONSETS: &[&str] = &[
        "ngh", "ng", "nh", "ch", "gh", "gi", "kh", "ph", "qu", "th", "tr", "b", "c", "d", "đ", "g",
        "h", "k", "l", "m", "n", "p", "r", "s", "t", "v", "x", "",
    ];
    const CODAS: &[&str] = &["ch", "ng", "nh", "c", "m", "n", "p", "t", ""];

    let norm = to_nfc(word.trim()).to_lowercase();
    if norm.is_empty() {
        return false;
    }

    // Match the longest valid Vietnamese onset.
    let mut rest = norm.as_str();
    let mut matched_onset = "";
    for &onset in ONSETS {
        if !onset.is_empty()
            && let Some(r) = rest.strip_prefix(onset)
        {
            matched_onset = onset;
            rest = r;
            break;
        }
    }
    // Special case: "gi" followed by a coda/end (e.g. "gì", "giữ" -> "gi" is onset+vowel "i").
    let mut vowel_count =
        usize::from(matched_onset == "gi" && rest.chars().next().is_none_or(|c| !is_vn_vowel(c)));

    // Consume contiguous Vietnamese vowel nucleus.
    let mut idx = 0usize;
    for (byte_i, ch) in rest.char_indices() {
        if is_vn_vowel(ch) {
            vowel_count += 1;
            idx = byte_i + ch.len_utf8();
        } else {
            break;
        }
    }
    if vowel_count == 0 || vowel_count > 3 {
        return false;
    }
    let coda = &rest[idx..];
    CODAS.contains(&coda)
}

/// Returns `true` when `word` is a capitalised proper name that cannot be a Vietnamese syllable
/// (e.g. `"Naozumi"`, `"Nagi"`, `"Touko"`).
#[must_use]
fn is_probable_foreign_name(word: &str) -> bool {
    let mut chars = word.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_uppercase() {
        return false;
    }
    if chars.next().is_none() {
        return false;
    }
    if has_vietnamese_diacritics(word) {
        return false;
    }
    !is_valid_vietnamese_syllable(word)
}

/// Returns `true` if `word` looks like romanised Japanese (Hepburn/Kunrei), Chinese (Pinyin),
/// or Korean (Revised Romanization) so foreign character names like `"Naozumi"`,
/// `"KUROSAKA"`, `"Nagi"`, `"Touko"`, `"Seojun"`, and `"Xiaoming"` are not flagged in `Auto` mode.
#[must_use]
fn looks_like_cjk_romanization(word: &str) -> bool {
    if !word.is_ascii() || word.len() < 2 {
        return false;
    }
    let lower = word.to_ascii_lowercase();
    let b = lower.as_bytes();
    is_japanese_romaji(b) || is_chinese_pinyin(b) || is_korean_romanization(b)
}

fn is_japanese_romaji(s: &[u8]) -> bool {
    const VOWELS: &[u8] = b"aiueo";
    const ONSETS: &[&[u8]] = &[
        b"sh", b"ch", b"ts", b"ky", b"sy", b"ty", b"ny", b"hy", b"my", b"ry", b"gy", b"zy", b"jy",
        b"by", b"py", b"dz", b"k", b"s", b"t", b"n", b"h", b"m", b"y", b"r", b"w", b"g", b"z",
        b"j", b"d", b"b", b"f",
    ];

    let mut i = 0usize;
    let mut morae = 0usize;
    let mut prev_was_n = false;
    while i < s.len() {
        // Geminate consonant (sokuon): kk, ss, tt, pp, cch, tch (never word-initial).
        if i > 0
            && i + 1 < s.len()
            && ((s[i] == b't' && s[i..].starts_with(b"tch"))
                || (s[i] == s[i + 1] && matches!(s[i], b'k' | b's' | b't' | b'p' | b'c')))
        {
            i += 1;
        }

        // Allow 'p' onset after 'n' or geminate 'pp' (e.g. "Shinpei", "Teppei", "Sapporo"),
        // avoiding false positives on English typos like "Seperate".
        if s[i] == b'p' && (prev_was_n || (i > 0 && s[i - 1] == b'p')) {
            i += 1;
            if i < s.len() && s[i] == b'y' {
                i += 1;
            }
            if i >= s.len() || !VOWELS.contains(&s[i]) {
                return false;
            }
            i += 1;
            morae += 1;
            prev_was_n = false;
            continue;
        }

        // Syllabic 'n' (before consonant or at word end, never word-initial).
        if s[i] == b'n'
            && i > 0
            && (i + 1 == s.len() || !VOWELS.contains(&s[i + 1]) && s[i + 1] != b'y')
        {
            i += 1;
            morae += 1;
            prev_was_n = true;
            continue;
        }

        // Bare vowel mora.
        if VOWELS.contains(&s[i]) {
            i += 1;
            morae += 1;
            prev_was_n = false;
            continue;
        }

        // Consonant onset + vowel.
        let mut matched = None;
        for &onset in ONSETS {
            if s[i..].starts_with(onset) {
                matched = Some(onset.len());
                break;
            }
        }
        let Some(olen) = matched else {
            return false;
        };
        i += olen;
        if i >= s.len() || !VOWELS.contains(&s[i]) {
            return false;
        }
        i += 1;
        morae += 1;
        prev_was_n = false;
    }
    morae >= 2
}

fn is_chinese_pinyin(s: &[u8]) -> bool {
    // Only match multi-syllable or distinctive Pinyin forms (zh/x/q initials or -ng/-ao/-ou/-ei/-ia/-ie/-iu/-ua/-uo finals).
    const INITIALS: &[&[u8]] = &[
        b"zh", b"ch", b"sh", b"b", b"p", b"m", b"f", b"d", b"t", b"n", b"l", b"g", b"k", b"h",
        b"j", b"q", b"x", b"r", b"z", b"c", b"s", b"y", b"w", b"",
    ];
    const FINALS: &[&[u8]] = &[
        b"iang", b"iong", b"uang", b"ueng", b"ang", b"eng", b"ing", b"ong", b"ian", b"iao", b"uan",
        b"uai", b"ai", b"ei", b"ao", b"ou", b"an", b"en", b"in", b"un", b"ia", b"ie", b"iu", b"ua",
        b"uo", b"ui", b"ue", b"er", b"a", b"o", b"e", b"i", b"u", b"v",
    ];

    fn parse(s: &[u8], depth: usize, has_marker: bool) -> bool {
        if s.is_empty() {
            return depth >= 2 && has_marker;
        }
        if depth >= 3 {
            return false;
        }
        for &init in INITIALS {
            if let Some(after_init) = s.strip_prefix(init) {
                for &fin in FINALS {
                    if let Some(rest) = after_init.strip_prefix(fin) {
                        let marker = has_marker
                            || matches!(init, b"zh" | b"q" | b"x")
                            || matches!(
                                fin,
                                b"iang"
                                    | b"iong"
                                    | b"uang"
                                    | b"ang"
                                    | b"eng"
                                    | b"ong"
                                    | b"iao"
                                    | b"ao"
                                    | b"ou"
                                    | b"ei"
                                    | b"uo"
                                    | b"ue"
                                    | b"iu"
                            );
                        if parse(rest, depth + 1, marker) {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }

    parse(s, 0, false)
}

fn is_korean_romanization(s: &[u8]) -> bool {
    const ONSETS: &[&[u8]] = &[
        b"ch", b"kk", b"tt", b"pp", b"ss", b"jj", b"ng", b"g", b"k", b"n", b"d", b"t", b"r", b"l",
        b"m", b"b", b"p", b"s", b"j", b"h", b"",
    ];
    const VOWELS: &[&[u8]] = &[
        b"yeo", b"wae", b"yae", b"eo", b"eu", b"ae", b"oe", b"ui", b"ya", b"ye", b"yo", b"yu",
        b"wa", b"wo", b"we", b"wi", b"oo", b"a", b"e", b"i", b"o", b"u",
    ];
    const CODAS: &[&[u8]] = &[b"ng", b"k", b"n", b"t", b"l", b"m", b"p", b""];

    fn parse(s: &[u8], depth: usize) -> bool {
        if s.is_empty() {
            return depth >= 2;
        }
        if depth >= 3 {
            return false;
        }
        for &init in ONSETS {
            if let Some(after_init) = s.strip_prefix(init) {
                for &v in VOWELS {
                    if let Some(after_v) = after_init.strip_prefix(v) {
                        for &coda in CODAS {
                            if let Some(rest) = after_v.strip_prefix(coda)
                                && parse(rest, depth + 1)
                            {
                                return true;
                            }
                        }
                    }
                }
            }
        }
        false
    }

    // Require at least one distinctive Korean romanization digraph (eo, eu, yeo, ae, oe, ui, oo, hy)
    // and valid Korean syllable structure so English typos are never misclassified as Korean.
    let has_korean_marker = s.windows(2).any(|w| {
        matches!(
            w,
            b"eo" | b"eu" | b"ae" | b"oe" | b"ui" | b"hy" | b"ji" | b"ju"
        )
    });
    if !has_korean_marker {
        return false;
    }

    parse(s, 0)
}

/// Synchronous spell checker holding loaded Hunspell dictionaries, per-user words, per-script
/// ignored words, and per-file character/proper names.
static BUNDLED_DICTS: OnceLock<(Arc<HunspellDict>, Arc<HunspellDict>)> = OnceLock::new();

fn bundled_dicts() -> &'static (Arc<HunspellDict>, Arc<HunspellDict>) {
    BUNDLED_DICTS.get_or_init(|| {
        (
            Arc::new(HunspellDict::from_str(BUNDLED_VI_AFF, BUNDLED_VI_DIC)),
            Arc::new(HunspellDict::from_str(BUNDLED_EN_AFF, BUNDLED_EN_DIC)),
        )
    })
}

struct PlainSegments {
    stack: [(usize, usize); 16],
    len: usize,
    overflow: Option<Vec<(usize, usize)>>,
}

impl PlainSegments {
    #[inline]
    fn new() -> Self {
        Self {
            stack: [(0, 0); 16],
            len: 0,
            overflow: None,
        }
    }

    #[inline]
    fn push(&mut self, s: usize, e: usize) {
        if let Some(ref mut v) = self.overflow {
            v.push((s, e));
        } else if self.len < self.stack.len() {
            self.stack[self.len] = (s, e);
            self.len += 1;
        } else {
            let mut v = Vec::with_capacity(32);
            v.extend_from_slice(&self.stack);
            v.push((s, e));
            self.overflow = Some(v);
        }
    }

    #[inline]
    fn as_slice(&self) -> &[(usize, usize)] {
        if let Some(ref v) = self.overflow {
            v.as_slice()
        } else {
            &self.stack[..self.len]
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SpellChecker {
    base_dicts: HashMap<String, Arc<HunspellDict>>,
    dicts: HashMap<String, Arc<HunspellDict>>,
    user_dict: HashSet<String>,
    script_ignored: HashSet<String>,
    script_names: HashSet<String>,
    tone_style: ToneStyle,
    loaded_user_dir: Option<PathBuf>,
}

impl SpellChecker {
    /// Sets the Vietnamese tone-mark style that is accepted without a warning.
    pub fn set_tone_style(&mut self, style: ToneStyle) {
        self.tone_style = style;
    }

    /// Current Vietnamese tone-mark style.
    #[must_use]
    pub const fn tone_style(&self) -> ToneStyle {
        self.tone_style
    }

    /// Creates an empty checker with no dictionaries loaded (produces zero underlines for all text).
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    /// Creates a checker preloaded with the bundled Vietnamese (`vi`) and English (`en`)
    /// Hunspell dictionaries.
    #[must_use]
    pub fn with_bundled() -> Self {
        let mut checker = Self::empty();
        checker.insert_bundled_dicts();
        checker
    }

    /// Installs the shared bundled Vietnamese (`vi`) and English (`en`) dictionaries without
    /// overwriting any user-supplied dictionaries already registered for those codes.
    pub fn insert_bundled_dicts(&mut self) {
        let (vi, en) = bundled_dicts();
        self.base_dicts
            .entry("vi".to_owned())
            .or_insert_with(|| Arc::clone(vi));
        self.base_dicts
            .entry("en".to_owned())
            .or_insert_with(|| Arc::clone(en));
        self.dicts
            .entry("vi".to_owned())
            .or_insert_with(|| Arc::clone(vi));
        self.dicts
            .entry("en".to_owned())
            .or_insert_with(|| Arc::clone(en));
    }

    /// Inserts or replaces a dictionary for canonical language code `lang`.
    pub fn insert_dict(&mut self, lang: impl Into<String>, dict: HunspellDict) {
        let code = lang.into().to_ascii_lowercase();
        let arc = Arc::new(dict);
        self.base_dicts.insert(code.clone(), Arc::clone(&arc));
        self.dicts.insert(code, arc);
    }

    /// Directory path most recently loaded via [`Self::load_user_dir`], if any.
    #[must_use]
    pub fn loaded_user_dir(&self) -> Option<&Path> {
        self.loaded_user_dir.as_deref()
    }

    /// Clears the cached directory path so the next [`Self::load_user_dir`] re-parses from disk.
    pub fn invalidate_user_dir_cache(&mut self) {
        self.loaded_user_dir = None;
    }

    /// Unloads any dictionaries previously loaded from a user directory and restores the bundled
    /// / explicitly registered base dictionaries cleanly.
    pub fn clear_user_dir(&mut self) {
        if self.loaded_user_dir.is_some() || self.dicts.len() != self.base_dicts.len() {
            self.dicts = self.base_dicts.clone();
            self.loaded_user_dir = None;
        }
    }

    /// Loads any `<name>.aff` + `<name>.dic` pairs found in `dir`, replacing any prior user
    /// directory overrides while keeping bundled base dictionaries not overridden by `dir`.
    ///
    /// An empty path unloads custom user-directory dictionaries cleanly.
    /// Returns without re-reading disk when `dir` matches the already-loaded directory.
    pub fn load_user_dir(&mut self, dir: &Path) {
        if dir.as_os_str().is_empty() {
            self.clear_user_dir();
            return;
        }
        if self.loaded_user_dir.as_deref() == Some(dir) {
            return;
        }
        self.force_reload_user_dir(dir);
    }

    /// Forces loading any `<name>.aff` + `<name>.dic` pairs found in `dir`, bypassing the cache.
    ///
    /// Replaces any prior user-directory overrides cleanly; if `dir` cannot be read, restores
    /// base dictionaries and leaves `loaded_user_dir` as `None` so subsequent retries work.
    pub fn force_reload_user_dir(&mut self, dir: &Path) {
        if dir.as_os_str().is_empty() {
            self.clear_user_dir();
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            self.clear_user_dir();
            return;
        };
        // Restore base (bundled + programmatic) dicts before applying the new directory so
        // removing or switching a custom directory never leaves stale overrides behind (`Opus-#11`).
        self.dicts = self.base_dicts.clone();
        for entry in entries.flatten() {
            let path = entry.path();
            if path
                .extension()
                .and_then(|e| e.to_str())
                .is_none_or(|ext| !ext.eq_ignore_ascii_case("dic"))
            {
                continue;
            }
            let aff_path = path.with_extension("aff");
            if !aff_path.is_file() {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if let Ok(dict) = HunspellDict::from_files(&aff_path, &path) {
                let code = match stem.to_ascii_lowercase().as_str() {
                    "vi" | "vi_vn" | "vi-vn" => "vi".to_owned(),
                    "en" | "en_us" | "en-us" | "en_gb" | "en-gb" => "en".to_owned(),
                    _ => stem.to_ascii_lowercase(),
                };
                self.dicts.insert(code, Arc::new(dict));
            }
        }
        self.loaded_user_dir = Some(dir.to_path_buf());
    }

    /// Adds a word to the persistent per-user dictionary (normalized to NFC + lowercase).
    pub fn add_user_word(&mut self, word: &str) {
        let key = to_nfc(word.trim()).to_lowercase();
        if !key.is_empty() {
            self.user_dict.insert(key);
        }
    }

    /// Replaces the per-user dictionary from a slice of words (e.g. from `AppSettings`).
    pub fn set_user_words<I, S>(&mut self, words: I)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.user_dict.clear();
        for w in words {
            self.add_user_word(w.as_ref());
        }
    }

    /// Ignores `word` for the current script session.
    pub fn ignore_in_script(&mut self, word: &str) {
        let key = to_nfc(word.trim()).to_lowercase();
        if !key.is_empty() {
            self.script_ignored.insert(key);
        }
    }

    /// Clears per-script ignored words (call when opening a new script).
    pub fn clear_script_ignored(&mut self) {
        self.script_ignored.clear();
    }

    /// Adds a proper/character name to the per-file names list (case-insensitive, NFC).
    pub fn add_script_name(&mut self, name: &str) {
        let key = to_nfc(name.trim()).to_lowercase();
        if !key.is_empty() {
            self.script_names.insert(key);
        }
    }

    /// Replaces the per-file names list (e.g. loaded from script metadata or Actor column).
    pub fn set_script_names<I, S>(&mut self, names: I)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.script_names.clear();
        for n in names {
            self.add_script_name(n.as_ref());
        }
    }

    #[inline]
    fn contains_lower_key(&self, key: &str) -> bool {
        self.user_dict.contains(key)
            || self.script_ignored.contains(key)
            || self.script_names.contains(key)
    }

    #[inline]
    fn is_in_custom_lists(&self, word: &str) -> bool {
        if self.user_dict.is_empty()
            && self.script_ignored.is_empty()
            && self.script_names.is_empty()
        {
            return false;
        }
        if word.is_ascii() {
            if !word.bytes().any(|b| b.is_ascii_uppercase()) {
                return self.contains_lower_key(word);
            }
            if word.len() <= 64 {
                let mut buf = [0u8; 64];
                for (dst, src) in buf.iter_mut().zip(word.as_bytes()) {
                    *dst = src.to_ascii_lowercase();
                }
                if let Ok(folded) = std::str::from_utf8(&buf[..word.len()]) {
                    return self.contains_lower_key(folded);
                }
            }
            return self.contains_lower_key(&word.to_ascii_lowercase());
        }
        let nfc = to_nfc(word);
        if matches!(nfc, std::borrow::Cow::Borrowed(_))
            && nfc.chars().all(|c| !c.is_alphabetic() || c.is_lowercase())
        {
            return self.contains_lower_key(&nfc);
        }
        let key = nfc.to_lowercase();
        self.contains_lower_key(&key)
    }

    #[inline]
    fn check_word_with_dict(dict: &HunspellDict, word: &str) -> bool {
        if dict.check(word) {
            return true;
        }
        if word.contains('-') {
            let mut has_part = false;
            for part in word.split('-').filter(|p| !p.is_empty()) {
                has_part = true;
                if !dict.check(part) {
                    return false;
                }
            }
            if has_part {
                return true;
            }
        }
        false
    }

    /// In `Auto` mode, decides whether a capitalised unknown word is a typo (returns `Some(suggestions)`)
    /// or should be skipped as a foreign/proper name (`None`).
    fn classify_auto_capitalized_unknown(
        word: &str,
        suggest_dict: Option<&HunspellDict>,
        max_suggestions: usize,
    ) -> Option<Vec<String>> {
        if looks_like_cjk_romanization(word) {
            return None;
        }
        let probe_limit = max_suggestions.max(1);
        let close = suggest_dict.map_or_default(|d| d.suggest(word, probe_limit));
        if close.is_empty() {
            return None;
        }
        Some(if max_suggestions > 0 {
            close
        } else {
            Vec::new()
        })
    }

    #[inline]
    fn check_line_single_dict_segments(
        &self,
        ass_text: &str,
        segments: &[(usize, usize)],
        dict: &HunspellDict,
        skip_foreign_names: bool,
        max_suggestions: usize,
        errors: &mut Vec<MisspelledSpan>,
    ) {
        tokenize::for_each_word_in_segments(ass_text, segments, |tok| {
            self.check_single_dict_token(&tok, dict, skip_foreign_names, max_suggestions, errors);
        });
    }

    #[inline]
    fn check_single_dict_token(
        &self,
        tok: &WordToken<'_>,
        dict: &HunspellDict,
        skip_foreign_names: bool,
        max_suggestions: usize,
        errors: &mut Vec<MisspelledSpan>,
    ) {
        if self.is_in_custom_lists(tok.text)
            || (skip_foreign_names && is_probable_foreign_name(tok.text))
        {
            return;
        }
        if !Self::check_word_with_dict(dict, tok.text) {
            let suggestions = if max_suggestions > 0 {
                dict.suggest(tok.text, max_suggestions)
            } else {
                Vec::new()
            };
            errors.push(MisspelledSpan {
                start: tok.start,
                end: tok.end,
                word: tok.text.to_owned(),
                suggestions,
                kind: SpanKind::Spelling,
            });
        }
    }

    #[inline]
    fn check_line_single_dict(
        &self,
        ass_text: &str,
        dict: &HunspellDict,
        skip_foreign_names: bool,
        max_suggestions: usize,
        errors: &mut Vec<MisspelledSpan>,
    ) {
        tokenize::for_each_word(ass_text, |tok| {
            self.check_single_dict_token(&tok, dict, skip_foreign_names, max_suggestions, errors);
        });
    }

    #[inline]
    fn check_line_auto_ascii(
        &self,
        ass_text: &str,
        en_dict: &HunspellDict,
        max_suggestions: usize,
        errors: &mut Vec<MisspelledSpan>,
    ) {
        tokenize::for_each_word(ass_text, |tok| {
            if !self.is_in_custom_lists(tok.text) && !Self::check_word_with_dict(en_dict, tok.text)
            {
                let suggestions = if is_probable_foreign_name(tok.text) {
                    let Some(s) = Self::classify_auto_capitalized_unknown(
                        tok.text,
                        Some(en_dict),
                        max_suggestions,
                    ) else {
                        return;
                    };
                    s
                } else if max_suggestions > 0 {
                    en_dict.suggest(tok.text, max_suggestions)
                } else {
                    Vec::new()
                };
                errors.push(MisspelledSpan {
                    start: tok.start,
                    end: tok.end,
                    word: tok.text.to_owned(),
                    suggestions,
                    kind: SpanKind::Spelling,
                });
            }
        });
    }

    fn check_line_auto_unicode_segments(
        &self,
        ass_text: &str,
        segments: &[(usize, usize)],
        line_is_vi: bool,
        max_suggestions: usize,
        errors: &mut Vec<MisspelledSpan>,
    ) {
        let vi_dict = self.dicts.get("vi").map(Arc::as_ref);
        let en_dict = self.dicts.get("en").map(Arc::as_ref);
        if vi_dict.is_none() && en_dict.is_none() {
            return;
        }

        tokenize::for_each_word_in_segments(ass_text, segments, |tok| {
            if self.is_in_custom_lists(tok.text) {
                return;
            }
            let has_vi_marks = has_vietnamese_diacritics(tok.text);
            let (is_ok, primary_dict, fallback_dict) = if line_is_vi {
                match (vi_dict, en_dict) {
                    (Some(v), Some(e)) => {
                        let ok = Self::check_word_with_dict(v, tok.text)
                            || (!has_vi_marks && Self::check_word_with_dict(e, tok.text));
                        if has_vi_marks {
                            (ok, Some(v), None)
                        } else {
                            (ok, Some(e), Some(v))
                        }
                    }
                    (Some(v), None) => (Self::check_word_with_dict(v, tok.text), Some(v), None),
                    (None, Some(e)) => {
                        if has_vi_marks {
                            (true, None, None)
                        } else {
                            (Self::check_word_with_dict(e, tok.text), Some(e), None)
                        }
                    }
                    (None, None) => (true, None, None),
                }
            } else {
                match en_dict {
                    Some(d) => (Self::check_word_with_dict(d, tok.text), Some(d), None),
                    None => (true, None, None),
                }
            };

            if !is_ok {
                let suggestions = if is_probable_foreign_name(tok.text) {
                    let first = Self::classify_auto_capitalized_unknown(
                        tok.text,
                        primary_dict,
                        max_suggestions,
                    );
                    if let Some(s) = first {
                        s
                    } else if let Some(s2) = fallback_dict.and_then(|fb| {
                        Self::classify_auto_capitalized_unknown(tok.text, Some(fb), max_suggestions)
                    }) {
                        s2
                    } else {
                        return;
                    }
                } else if max_suggestions > 0 {
                    let mut out =
                        primary_dict.map_or_default(|d| d.suggest(tok.text, max_suggestions));
                    if out.len() < max_suggestions
                        && let Some(fb) = fallback_dict
                    {
                        for cand in fb.suggest(tok.text, max_suggestions - out.len()) {
                            if !out.contains(&cand) {
                                out.push(cand);
                                if out.len() >= max_suggestions {
                                    break;
                                }
                            }
                        }
                    }
                    out
                } else {
                    Vec::new()
                };
                errors.push(MisspelledSpan {
                    start: tok.start,
                    end: tok.end,
                    word: tok.text.to_owned(),
                    suggestions,
                    kind: SpanKind::Spelling,
                });
            }
        });
    }

    /// Checks a single ASS dialogue line and returns misspelled spans.
    ///
    /// Strictly returns an empty `Vec` when no dictionary is loaded for the target language
    /// (never underlines everything as wrong).
    #[must_use]
    pub fn check_line(
        &self,
        ass_text: &str,
        lang: &SpellLanguage,
        max_suggestions: usize,
    ) -> Vec<MisspelledSpan> {
        if *lang == SpellLanguage::None || ass_text.is_empty() {
            return Vec::new();
        }
        let mut errors = Vec::new();
        match lang {
            SpellLanguage::None => {}
            SpellLanguage::En => {
                if let Some(en_dict) = self.dicts.get("en").map(Arc::as_ref) {
                    self.check_line_single_dict(
                        ass_text,
                        en_dict,
                        false,
                        max_suggestions,
                        &mut errors,
                    );
                }
            }
            SpellLanguage::Vi => {
                if let Some(vi_dict) = self.dicts.get("vi").map(Arc::as_ref) {
                    if self.tone_style != ToneStyle::Both && !ass_text.is_ascii() {
                        let mut segs = PlainSegments::new();
                        tokenize::for_each_plain_segment(ass_text, |s, e| segs.push(s, e));
                        self.check_line_single_dict_segments(
                            ass_text,
                            segs.as_slice(),
                            vi_dict,
                            true,
                            max_suggestions,
                            &mut errors,
                        );
                        self.add_tone_style_spans_segments(
                            ass_text,
                            lang,
                            segs.as_slice(),
                            &mut errors,
                        );
                    } else {
                        self.check_line_single_dict(
                            ass_text,
                            vi_dict,
                            true,
                            max_suggestions,
                            &mut errors,
                        );
                    }
                }
            }
            SpellLanguage::Custom(code) => {
                if let Some(custom_dict) =
                    self.dicts.get(&code.to_ascii_lowercase()).map(Arc::as_ref)
                {
                    self.check_line_single_dict(
                        ass_text,
                        custom_dict,
                        false,
                        max_suggestions,
                        &mut errors,
                    );
                }
            }
            SpellLanguage::Auto if ass_text.is_ascii() => {
                if let Some(en_dict) = self.dicts.get("en").map(Arc::as_ref) {
                    self.check_line_auto_ascii(ass_text, en_dict, max_suggestions, &mut errors);
                }
            }
            SpellLanguage::Auto => {
                let mut segs = PlainSegments::new();
                let mut line_is_vi = false;
                tokenize::for_each_plain_segment(ass_text, |s, e| {
                    segs.push(s, e);
                    if !line_is_vi && has_vietnamese_diacritics(&ass_text[s..e]) {
                        line_is_vi = true;
                    }
                });
                self.check_line_auto_unicode_segments(
                    ass_text,
                    segs.as_slice(),
                    line_is_vi,
                    max_suggestions,
                    &mut errors,
                );
                self.add_tone_style_spans_segments(ass_text, lang, segs.as_slice(), &mut errors);
            }
        }
        errors
    }

    /// Appends soft "other tone-mark style" spans (never overlapping a real spelling error).
    fn add_tone_style_spans_segments(
        &self,
        ass_text: &str,
        lang: &SpellLanguage,
        segments: &[(usize, usize)],
        errors: &mut Vec<MisspelledSpan>,
    ) {
        if self.tone_style == ToneStyle::Both
            || ass_text.is_ascii()
            || !matches!(lang, SpellLanguage::Vi | SpellLanguage::Auto)
            || !self.dicts.contains_key("vi")
        {
            return;
        }
        let before = errors.len();
        tone::for_each_tone_change_in_segments(
            ass_text,
            segments,
            self.tone_style,
            |start, end, orig, conv| {
                if self.is_in_custom_lists(orig)
                    || errors.iter().any(|e| start < e.end && e.start < end)
                {
                    return;
                }
                errors.push(MisspelledSpan {
                    start,
                    end,
                    word: orig.to_owned(),
                    suggestions: vec![conv.to_owned()],
                    kind: SpanKind::ToneStyle,
                });
            },
        );
        if errors.len() != before {
            errors.sort_by_key(|e| e.start);
        }
    }

    /// Returns up to `max_suggestions` spelling suggestions for `word`.
    #[must_use]
    pub fn suggest(&self, word: &str, lang: &SpellLanguage, max_suggestions: usize) -> Vec<String> {
        let dict = match lang {
            SpellLanguage::None => return Vec::new(),
            SpellLanguage::Vi => self.dicts.get("vi"),
            SpellLanguage::En => self.dicts.get("en"),
            SpellLanguage::Custom(c) => self.dicts.get(&c.to_ascii_lowercase()),
            SpellLanguage::Auto => {
                if has_vietnamese_diacritics(word) {
                    self.dicts.get("vi")
                } else {
                    self.dicts.get("en")
                }
            }
        };
        dict.map_or_default(|d| d.suggest(word, max_suggestions))
    }
}

/// Cache key for a checked subtitle line: `(line_idx, text_hash, language, dict_rev, max_suggestions)`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SpellCacheKey {
    line_idx: usize,
    text_hash: u64,
    lang: SpellLanguage,
    dict_rev: u64,
    max_suggestions: usize,
}

const MAX_CACHE_ENTRIES: usize = 4096;

enum WorkerCmd {
    Check(CheckRequest),
    SetUserDir(Option<PathBuf>),
}

struct CheckRequest {
    key: SpellCacheKey,
    text: String,
}

struct CheckResponse {
    key: SpellCacheKey,
    spans: Vec<MisspelledSpan>,
}

struct CachedLine {
    spans: Vec<MisspelledSpan>,
    stamp: u64,
}

/// Optional UI wakeup callback invoked off-thread whenever background results become ready.
pub type ResultsReadyCallback = Arc<dyn Fn() + Send + Sync>;

/// Non-blocking off-UI-thread spell checker with a per-line cache keyed by
/// `(line index, text hash, language)` so typing latency is unaffected.
pub struct AsyncSpellChecker {
    checker: Arc<RwLock<SpellChecker>>,
    bundled_loaded: Arc<AtomicBool>,
    on_results_ready: Arc<Mutex<Option<ResultsReadyCallback>>>,
    last_wakeup_had_findings: Arc<AtomicBool>,
    req_tx: mpsc::Sender<WorkerCmd>,
    res_rx: mpsc::Receiver<CheckResponse>,
    cache: HashMap<SpellCacheKey, CachedLine>,
    lru_queue: VecDeque<(SpellCacheKey, u64)>,
    cache_stamp: u64,
    in_flight: HashMap<usize, SpellCacheKey>,
    dict_rev: u64,
    loaded_user_dir: Option<PathBuf>,
}

impl AsyncSpellChecker {
    /// Spawns a dedicated background worker thread wrapping `checker`.
    #[must_use]
    pub fn new(checker: SpellChecker) -> Self {
        Self::spawn_worker(checker, false, None)
    }

    /// Spawns a dedicated background worker thread with a wakeup callback invoked whenever
    /// completed results are sent to the response channel.
    #[must_use]
    pub fn new_with_wakeup(checker: SpellChecker, on_results_ready: ResultsReadyCallback) -> Self {
        Self::spawn_worker(checker, false, Some(on_results_ready))
    }

    fn invoke_wakeup(slot: &Arc<Mutex<Option<ResultsReadyCallback>>>) {
        let cb = slot.lock().ok().and_then(|g| g.clone());
        if let Some(cb) = cb {
            cb();
        }
    }

    fn push_or_coalesce_check(pending: &mut Vec<CheckRequest>, next: CheckRequest) {
        if let Some(slot) = pending
            .iter_mut()
            .find(|r| r.key.line_idx == next.key.line_idx)
        {
            *slot = next;
        } else {
            pending.push(next);
        }
    }

    fn spawn_worker(
        checker: SpellChecker,
        load_bundled_in_bg: bool,
        wakeup: Option<ResultsReadyCallback>,
    ) -> Self {
        let loaded_user_dir = checker.loaded_user_dir().map(Path::to_path_buf);
        let shared = Arc::new(RwLock::new(checker));
        let bundled_loaded = Arc::new(AtomicBool::new(!load_bundled_in_bg));
        let on_results_ready = Arc::new(Mutex::new(wakeup));
        let last_wakeup_had_findings = Arc::new(AtomicBool::new(false));
        let worker_checker = Arc::clone(&shared);
        let worker_loaded = Arc::clone(&bundled_loaded);
        let worker_wakeup = Arc::clone(&on_results_ready);
        let worker_findings = Arc::clone(&last_wakeup_had_findings);
        let (req_tx, req_rx) = mpsc::channel::<WorkerCmd>();
        let (res_tx, res_rx) = mpsc::channel::<CheckResponse>();

        let _ = thread::Builder::new()
            .name("hlouis-spellcheck".to_owned())
            .spawn(move || {
                if load_bundled_in_bg && !worker_loaded.load(Ordering::Acquire) {
                    let _ = bundled_dicts();
                    if let Ok(mut c) = worker_checker.write() {
                        c.insert_bundled_dicts();
                    }
                    worker_loaded.store(true, Ordering::Release);
                }
                let mut pending: Vec<CheckRequest> = Vec::with_capacity(32);
                while let Ok(first) = req_rx.recv() {
                    pending.clear();
                    let mut user_dir_update: Option<Option<PathBuf>> = None;
                    match first {
                        WorkerCmd::Check(req) => Self::push_or_coalesce_check(&mut pending, req),
                        WorkerCmd::SetUserDir(opt_dir) => user_dir_update = Some(opt_dir),
                    }
                    // Drain queued commands: coalesce Check duplicates per line_idx; if a new
                    // dictionary directory arrives, older checks belong to a stale `dict_rev`.
                    while let Ok(next) = req_rx.try_recv() {
                        match next {
                            WorkerCmd::Check(req) => {
                                Self::push_or_coalesce_check(&mut pending, req);
                            }
                            WorkerCmd::SetUserDir(opt_dir) => {
                                pending.clear();
                                user_dir_update = Some(opt_dir);
                            }
                        }
                    }
                    if let Some(opt_dir) = user_dir_update {
                        if let Ok(mut c) = worker_checker.write() {
                            match opt_dir {
                                Some(ref dir) if !dir.as_os_str().is_empty() => {
                                    c.load_user_dir(dir);
                                }
                                _ => c.clear_user_dir(),
                            }
                        }
                        worker_findings.store(true, Ordering::Release);
                        Self::invoke_wakeup(&worker_wakeup);
                    }
                    let mut sent_any = false;
                    let mut any_non_empty = false;
                    for req in pending.drain(..) {
                        let spans = worker_checker.read().map_or_default(|c| {
                            c.check_line(&req.text, &req.key.lang, req.key.max_suggestions)
                        });
                        if !spans.is_empty() {
                            any_non_empty = true;
                        }
                        if res_tx
                            .send(CheckResponse {
                                key: req.key,
                                spans,
                            })
                            .is_err()
                        {
                            return;
                        }
                        sent_any = true;
                    }
                    if sent_any {
                        worker_findings.store(any_non_empty, Ordering::Release);
                        Self::invoke_wakeup(&worker_wakeup);
                    }
                }
            });

        Self {
            checker: shared,
            bundled_loaded,
            on_results_ready,
            last_wakeup_had_findings,
            req_tx,
            res_rx,
            cache: HashMap::with_capacity(256),
            lru_queue: VecDeque::with_capacity(256),
            cache_stamp: 0,
            in_flight: HashMap::with_capacity(64),
            dict_rev: 1,
            loaded_user_dir,
        }
    }

    /// Creates an async checker using the bundled `vi_VN` and `en_US` dictionaries.
    ///
    /// Dictionary parsing runs off the UI thread on the background worker so startup is
    /// non-blocking; synchronous checks (`check_sync_cached`) ensure dicts are loaded first.
    #[must_use]
    pub fn with_bundled() -> Self {
        if BUNDLED_DICTS.get().is_some() {
            Self::spawn_worker(SpellChecker::with_bundled(), false, None)
        } else {
            Self::spawn_worker(SpellChecker::empty(), true, None)
        }
    }

    /// Creates an async checker using bundled dictionaries and a wakeup callback invoked whenever
    /// results are sent back from the worker thread.
    #[must_use]
    pub fn with_bundled_wakeup(on_results_ready: ResultsReadyCallback) -> Self {
        if BUNDLED_DICTS.get().is_some() {
            Self::spawn_worker(SpellChecker::with_bundled(), false, Some(on_results_ready))
        } else {
            Self::spawn_worker(SpellChecker::empty(), true, Some(on_results_ready))
        }
    }

    /// Installs or clears the callback invoked when the worker thread sends spellcheck results.
    pub fn set_on_results_ready(&self, cb: Option<ResultsReadyCallback>) {
        if let Ok(mut guard) = self.on_results_ready.lock() {
            *guard = cb;
        }
    }

    /// Returns a shared flag set to `true` before each wakeup whenever the finished batch
    /// produced at least one misspelled span (or reloaded a user dictionary), and `false` when
    /// every checked line in the batch was clean.
    #[must_use]
    pub fn last_wakeup_had_findings_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.last_wakeup_had_findings)
    }

    fn ensure_bundled_loaded(&self) {
        if !self.bundled_loaded.load(Ordering::Acquire) {
            let _ = bundled_dicts();
            if let Ok(mut c) = self.checker.write() {
                c.insert_bundled_dicts();
            }
            self.bundled_loaded.store(true, Ordering::Release);
        }
    }

    /// Sets the accepted Vietnamese tone-mark style; invalidates cached results when it changes.
    pub fn set_tone_style(&mut self, style: ToneStyle) {
        let changed = self.checker.read().is_ok_and(|c| c.tone_style() != style);
        if changed {
            if let Ok(mut c) = self.checker.write() {
                c.set_tone_style(style);
            }
            self.invalidate_all();
        }
    }

    /// Currently configured tone-mark style.
    #[must_use]
    pub fn tone_style(&self) -> ToneStyle {
        self.checker.read().map_or_default(|c| c.tone_style())
    }

    /// Current dictionary/settings revision counter.
    #[must_use]
    pub const fn dict_rev(&self) -> u64 {
        self.dict_rev
    }

    /// Drains all completed background results into the per-line cache without blocking.
    /// Returns `true` if at least one new result arrived.
    pub fn poll_results(&mut self) -> bool {
        let mut scratch = Vec::new();
        self.poll_results_collect(&mut scratch)
    }

    /// Like [`Self::poll_results`] but also appends the line index of every delivered result to
    /// `updated` (callers reuse the buffer so an idle frame allocates nothing).
    pub fn poll_results_collect(&mut self, updated_lines: &mut Vec<usize>) -> bool {
        let mut updated = false;
        while let Ok(res) = self.res_rx.try_recv() {
            let line_idx = res.key.line_idx;
            updated_lines.push(line_idx);
            if self.in_flight.get(&line_idx) == Some(&res.key) {
                self.in_flight.remove(&line_idx);
            }
            if res.key.dict_rev == self.dict_rev {
                self.insert_cache_entry(res.key, res.spans);
            }
            updated = true;
        }
        updated
    }

    fn touch_lru(&mut self, key: &SpellCacheKey) {
        if let Some(entry) = self.cache.get_mut(key)
            && entry.stamp != self.cache_stamp
        {
            self.cache_stamp = self.cache_stamp.wrapping_add(1);
            entry.stamp = self.cache_stamp;
            self.lru_queue.push_back((key.clone(), entry.stamp));
            if self.lru_queue.len() > MAX_CACHE_ENTRIES * 2 {
                let cache = &self.cache;
                self.lru_queue
                    .retain(|(k, s)| cache.get(k).is_some_and(|e| e.stamp == *s));
            }
        }
    }

    fn insert_cache_entry(&mut self, key: SpellCacheKey, spans: Vec<MisspelledSpan>) {
        self.cache_stamp = self.cache_stamp.wrapping_add(1);
        let stamp = self.cache_stamp;
        if let Some(entry) = self.cache.get_mut(&key) {
            entry.spans = spans;
            entry.stamp = stamp;
            self.lru_queue.push_back((key, stamp));
            return;
        }
        while self.cache.len() >= MAX_CACHE_ENTRIES {
            let mut evicted = false;
            while let Some((old_key, old_stamp)) = self.lru_queue.pop_front() {
                if self
                    .cache
                    .get(&old_key)
                    .is_some_and(|e| e.stamp == old_stamp)
                {
                    self.cache.remove(&old_key);
                    evicted = true;
                    break;
                }
            }
            if !evicted {
                if let Some(fallback_key) = self.cache.keys().next().cloned() {
                    self.cache.remove(&fallback_key);
                } else {
                    break;
                }
            }
        }
        self.lru_queue.push_back((key.clone(), stamp));
        if self.lru_queue.len() > MAX_CACHE_ENTRIES * 2 {
            let cache = &self.cache;
            self.lru_queue
                .retain(|(k, s)| cache.get(k).is_some_and(|e| e.stamp == *s));
        }
        self.cache.insert(key, CachedLine { spans, stamp });
    }

    /// Looks up the cached misspelled spans for `line_idx` in O(1). If stale or missing, queues
    /// a background check on the worker thread and returns `&[]` immediately without blocking.
    pub fn get_or_queue(
        &mut self,
        line_idx: usize,
        ass_text: &str,
        lang: &SpellLanguage,
        max_suggestions: usize,
    ) -> &[MisspelledSpan] {
        self.get_or_queue_ready(line_idx, ass_text, lang, max_suggestions)
            .unwrap_or(&[])
    }

    /// Like [`Self::get_or_queue`] but returns `None` while the result is still pending, so
    /// callers can tell "no errors" from "not checked yet".
    pub fn get_or_queue_ready(
        &mut self,
        line_idx: usize,
        ass_text: &str,
        lang: &SpellLanguage,
        max_suggestions: usize,
    ) -> Option<&[MisspelledSpan]> {
        let text_hash = hash_text_fnv1a(ass_text);
        let key = SpellCacheKey {
            line_idx,
            text_hash,
            lang: lang.clone(),
            dict_rev: self.dict_rev,
            max_suggestions,
        };
        if self.cache.contains_key(&key) {
            self.touch_lru(&key);
            return self.cache.get(&key).map(|e| e.spans.as_slice());
        }
        if self.in_flight.get(&line_idx) != Some(&key) {
            self.in_flight.insert(line_idx, key.clone());
            let _ = self.req_tx.send(WorkerCmd::Check(CheckRequest {
                key,
                text: ass_text.to_owned(),
            }));
        }
        None
    }

    /// Synchronously checks `line_idx` and populates the cache (for deterministic snapshots/tests).
    pub fn check_sync_cached(
        &mut self,
        line_idx: usize,
        ass_text: &str,
        lang: &SpellLanguage,
        max_suggestions: usize,
    ) -> &[MisspelledSpan] {
        self.ensure_bundled_loaded();
        let text_hash = hash_text_fnv1a(ass_text);
        let key = SpellCacheKey {
            line_idx,
            text_hash,
            lang: lang.clone(),
            dict_rev: self.dict_rev,
            max_suggestions,
        };
        if self.cache.contains_key(&key) {
            self.touch_lru(&key);
        } else {
            let spans = self
                .checker
                .read()
                .map_or_default(|c| c.check_line(ass_text, lang, max_suggestions));
            self.in_flight.remove(&line_idx);
            self.insert_cache_entry(key.clone(), spans);
        }
        self.cache.get(&key).map_or(&[], |e| e.spans.as_slice())
    }

    /// Adds a word to the persistent user dictionary and invalidates the cache.
    pub fn add_user_word(&mut self, word: &str) {
        if let Ok(mut c) = self.checker.write() {
            c.add_user_word(word);
        }
        self.invalidate_all();
    }

    /// Replaces the user dictionary words and invalidates the cache.
    pub fn set_user_words<I, S>(&mut self, words: I)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        if let Ok(mut c) = self.checker.write() {
            c.set_user_words(words);
        }
        self.invalidate_all();
    }

    /// Returns the dictionary directory currently loaded or queued, if any.
    #[must_use]
    pub fn loaded_user_dir(&self) -> Option<&Path> {
        self.loaded_user_dir.as_deref()
    }

    /// Clears the cached directory so a subsequent reload re-parses `.aff`/`.dic` files.
    pub fn invalidate_user_dir_cache(&mut self) {
        self.loaded_user_dir = None;
        if let Ok(mut c) = self.checker.write() {
            c.invalidate_user_dir_cache();
        }
    }

    /// Unloads custom user-directory dictionaries and restores base/bundled dictionaries,
    /// invalidating the line cache.
    pub fn clear_user_dir(&mut self) {
        if self.loaded_user_dir.is_none() {
            return;
        }
        self.loaded_user_dir = None;
        if let Ok(mut c) = self.checker.write() {
            c.clear_user_dir();
        }
        self.invalidate_all();
    }

    /// Loads external Hunspell dictionaries from `dir` and invalidates the cache.
    ///
    /// Skips disk I/O and cache invalidation when `dir` is already loaded. Never caches a
    /// directory that could not be read, and unloads custom dictionaries when `dir` is empty.
    pub fn load_user_dir(&mut self, dir: &Path) {
        if dir.as_os_str().is_empty() {
            self.clear_user_dir();
            return;
        }
        if self.loaded_user_dir.as_deref() == Some(dir) {
            return;
        }
        let next_loaded = if let Ok(mut c) = self.checker.write() {
            c.load_user_dir(dir);
            c.loaded_user_dir().map(Path::to_path_buf)
        } else {
            None
        };
        self.loaded_user_dir = next_loaded;
        self.invalidate_all();
    }

    /// Synchronizes external dictionary directory onto the background worker thread when `enabled`
    /// changes or `dir` is added, switched, cleared (`None` / `""`), or disabled (`enabled=false`).
    ///
    /// Returns `true` if a background dictionary load/unload was dispatched, or `false` if skipped.
    pub fn sync_user_dir_if_needed(&mut self, dir: Option<&Path>, enabled: bool) -> bool {
        let target_dir = if enabled {
            dir.filter(|p| !p.as_os_str().is_empty())
        } else {
            None
        };
        if self.loaded_user_dir.as_deref() == target_dir {
            return false;
        }
        let Some(dir) = target_dir else {
            // Directory was cleared or disabled while an older user dir was active: unload it!
            self.loaded_user_dir = None;
            self.invalidate_all();
            let _ = self.req_tx.send(WorkerCmd::SetUserDir(None));
            return true;
        };
        if !dir.is_dir() {
            // Do NOT cache an unreadable/missing path; clear previously loaded user dicts if any
            // so retries succeed once the path becomes valid.
            if self.loaded_user_dir.is_some() {
                self.loaded_user_dir = None;
                self.invalidate_all();
                let _ = self.req_tx.send(WorkerCmd::SetUserDir(None));
                return true;
            }
            return false;
        }
        self.loaded_user_dir = Some(dir.to_path_buf());
        self.invalidate_all();
        let _ = self
            .req_tx
            .send(WorkerCmd::SetUserDir(Some(dir.to_path_buf())));
        true
    }

    /// Ignores `word` for the active script and invalidates the cache.
    pub fn ignore_in_script(&mut self, word: &str) {
        if let Ok(mut c) = self.checker.write() {
            c.ignore_in_script(word);
        }
        self.invalidate_all();
    }

    /// Replaces the per-file character/proper names list and invalidates the cache.
    pub fn set_script_names<I, S>(&mut self, names: I)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        if let Ok(mut c) = self.checker.write() {
            c.set_script_names(names);
        }
        self.invalidate_all();
    }

    /// Clears per-script ignored words and invalidates the cache (call on script open/new).
    pub fn clear_script_ignored(&mut self) {
        if let Ok(mut c) = self.checker.write() {
            c.clear_script_ignored();
        }
        self.invalidate_all();
    }

    /// Invalidates all cached line results.
    pub fn invalidate_all(&mut self) {
        self.dict_rev = self.dict_rev.wrapping_add(1);
        self.cache.clear();
        self.lru_queue.clear();
        self.in_flight.clear();
    }
}

#[inline]
fn hash_text_fnv1a(text: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in text.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

#[cfg(test)]
#[allow(clippy::assert_is_empty)]
mod tests {
    use super::*;

    #[test]
    fn vietnamese_subtitle_page_gets_zero_underlines() {
        let mut checker = SpellChecker::with_bundled();
        // The page deliberately mixes both tone-mark styles (hòa / hoà).
        checker.set_tone_style(ToneStyle::Both);
        let lines = [
            "Ừ, cứ để tớ đi đầu cho.",
            "Mày lấy quyền gì mà cứ ra lệnh?",
            "Không thể tin nổi chuyện này lại xảy ra!",
            "Hòa bình, hoà hợp, thủy thủ, thuỷ tinh, quý giá, quí tộc.",
            "Giếng nước trong vắt, quốc gia thịnh vượng, khuỷu tay bị đau.",
            "Đường đi ngoằn ngoèo, âm thanh khuếch đại vang dội khắp nơi.",
            "{\\an8\\pos(640,120)\\k45}Ừ,\\N{\\i1}cứ để tớ đi đầu cho!{\\i0}",
            "Xem video 1080p ở https://example.com lúc 12:30 nhé, OK?",
            "{\\p1}m 0 0 l 100 0 100 100 0 100{\\p0}Đúng rồi đó.",
        ];
        for line in lines {
            let errs = checker.check_line(line, &SpellLanguage::Auto, 5);
            assert!(
                errs.is_empty(),
                "expected 0 errors for '{line}', got {errs:?}"
            );
        }
    }

    #[test]
    fn other_tone_style_gets_soft_span_with_converted_word_first() {
        let mut checker = SpellChecker::with_bundled();
        let line = r"{\an8}Hoà bình, thủy thủ, khoẻ không? {\i1}Hoàng{\i0} quý";
        let spans = checker.check_line(line, &SpellLanguage::Auto, 5);
        let words: Vec<&str> = spans.iter().map(|s| s.word.as_str()).collect();
        assert_eq!(words, vec!["Hoà", "khoẻ"]);
        assert!(spans.iter().all(|s| s.kind == SpanKind::ToneStyle));
        assert_eq!(spans[0].suggestions, vec!["Hòa".to_owned()]);
        assert_eq!(&line[spans[0].start..spans[0].end], "Hoà");

        checker.set_tone_style(ToneStyle::Modern);
        let spans = checker.check_line(line, &SpellLanguage::Vi, 5);
        let words: Vec<&str> = spans.iter().map(|s| s.word.as_str()).collect();
        assert_eq!(words, vec!["thủy"]);
        assert_eq!(spans[0].suggestions, vec!["thuỷ".to_owned()]);

        checker.set_tone_style(ToneStyle::Both);
        assert!(checker.check_line(line, &SpellLanguage::Vi, 5).is_empty());
        checker.set_tone_style(ToneStyle::Traditional);
        assert!(
            checker
                .check_line("hoà", &SpellLanguage::En, 5)
                .iter()
                .all(|s| s.kind == SpanKind::Spelling)
        );
        checker.ignore_in_script("hoà");
        assert!(checker.check_line("hoà", &SpellLanguage::Vi, 5).is_empty());
    }

    #[test]
    fn tone_style_change_invalidates_async_cache() {
        let mut a = AsyncSpellChecker::with_bundled();
        let rev = a.dict_rev();
        a.set_tone_style(ToneStyle::Traditional);
        assert_eq!(a.dict_rev(), rev, "unchanged style must not invalidate");
        a.set_tone_style(ToneStyle::Modern);
        assert_ne!(a.dict_rev(), rev);
        assert_eq!(a.tone_style(), ToneStyle::Modern);
    }

    #[test]
    fn real_typos_in_vi_and_en_get_underlined_with_suggestions() {
        let checker = SpellChecker::with_bundled();
        let vi_errs = checker.check_line("Ừ, cứ để tớ đi đầux cho.", &SpellLanguage::Auto, 5);
        assert_eq!(vi_errs.len(), 1);
        assert_eq!(vi_errs[0].word, "đầux");
        assert!(vi_errs[0].suggestions.iter().any(|s| s == "đầu"));

        let en_errs =
            checker.check_line("This subtitl has a speling error.", &SpellLanguage::Auto, 5);
        let words: Vec<&str> = en_errs.iter().map(|e| e.word.as_str()).collect();
        assert_eq!(words, vec!["subtitl", "speling"]);
        assert!(!en_errs[0].suggestions.is_empty());
    }

    #[test]
    fn nfd_vietnamese_input_does_not_produce_false_errors() {
        let checker = SpellChecker::with_bundled();
        let nfd = "U\u{031B}\u{0300}, cu\u{031B}\u{0301} đe\u{0302}\u{0309} to\u{031B}\u{0301} đi đa\u{0302}\u{0300}u cho.";
        let errs = checker.check_line(nfd, &SpellLanguage::Auto, 5);
        assert!(
            errs.is_empty(),
            "NFD should not cause false errors: {errs:?}"
        );
    }

    #[test]
    fn missing_dictionary_produces_zero_underlines() {
        let empty = SpellChecker::empty();
        assert!(
            empty
                .check_line("asdfqwer zxcvbnm đầux", &SpellLanguage::Auto, 5)
                .is_empty()
        );
        let bundled = SpellChecker::with_bundled();
        assert!(
            bundled
                .check_line("blarghxyz", &SpellLanguage::Custom("ja_JP".to_owned()), 5)
                .is_empty()
        );
    }

    #[test]
    fn mixed_line_user_dict_and_script_ignore() {
        let mut checker = SpellChecker::with_bundled();
        let mixed = checker.check_line("Tớ mở file video mới rồi.", &SpellLanguage::Auto, 5);
        assert!(mixed.is_empty(), "mixed vi+en failed: {mixed:?}");

        let before = checker.check_line("Chào hlouisfansub nhé.", &SpellLanguage::Auto, 5);
        assert_eq!(before.len(), 1);
        checker.ignore_in_script("hlouisfansub");
        assert!(
            checker
                .check_line("Chào hlouisfansub nhé.", &SpellLanguage::Auto, 5)
                .is_empty()
        );
        checker.clear_script_ignored();
        checker.add_user_word("hlouisfansub");
        assert!(
            checker
                .check_line("Chào hlouisfansub nhé.", &SpellLanguage::Auto, 5)
                .is_empty()
        );

        // Capitalised non-Vietnamese character names (Naozumi, Nagi) are not flagged in Vietnamese.
        assert!(
            checker
                .check_line("Trò Nagi... Naozumi...", &SpellLanguage::Vi, 5)
                .is_empty()
        );
        assert!(
            checker
                .check_line("Trò Nagi... Naozumi...", &SpellLanguage::Auto, 5)
                .is_empty()
        );
        // Per-file names list suppresses even lowercase/custom character names.
        checker.add_script_name("kurosaka");
        assert!(
            checker
                .check_line("Chào kurosaka nhé.", &SpellLanguage::Vi, 5)
                .is_empty()
        );
    }

    #[test]
    fn async_checker_runs_off_ui_thread_and_caches() {
        let mut async_sc = AsyncSpellChecker::with_bundled();
        let line = "This subtitl is wrong.";
        let _ = async_sc.get_or_queue(0, line, &SpellLanguage::En, 5);
        let mut found = false;
        for _ in 0..200 {
            if async_sc.poll_results() {
                let spans = async_sc.get_or_queue(0, line, &SpellLanguage::En, 5);
                if !spans.is_empty() {
                    assert_eq!(spans[0].word, "subtitl");
                    found = true;
                    break;
                }
            }
            thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            found,
            "background spellcheck worker did not deliver cached result"
        );
    }

    #[test]
    fn cache_is_keyed_by_line_index_text_hash_and_language() {
        let mut async_checker = AsyncSpellChecker::with_bundled();
        let line = "This subtitl is wrong.";
        let en = async_checker.check_sync_cached(7, line, &SpellLanguage::En, 0);
        assert_eq!(en.len(), 1);
        let none = async_checker.check_sync_cached(7, line, &SpellLanguage::None, 0);
        assert!(none.is_empty());
        // Switching back to English hits the cached entry immediately without re-queueing.
        let hit = async_checker.get_or_queue_ready(7, line, &SpellLanguage::En, 0);
        assert!(hit.is_some());
        assert_eq!(hit.map(<[MisspelledSpan]>::len), Some(1));
        // Different line index misses until checked.
        assert!(
            async_checker
                .get_or_queue_ready(8, line, &SpellLanguage::En, 0)
                .is_none()
        );
    }

    #[test]
    fn capitalized_typos_cjk_skip_and_bare_p_drawing_reset() {
        let checker = SpellChecker::with_bundled();
        // Capitalized English typos in BOTH Auto and En mode must be flagged.
        let auto_sub = checker.check_line("Subtitl is wrong.", &SpellLanguage::Auto, 5);
        assert_eq!(
            auto_sub.len(),
            1,
            "expected Subtitl flagged in Auto: {auto_sub:?}"
        );
        assert_eq!(auto_sub[0].word, "Subtitl");

        let auto_rec = checker.check_line("Recieve the package.", &SpellLanguage::Auto, 5);
        assert_eq!(
            auto_rec.len(),
            1,
            "expected Recieve flagged in Auto: {auto_rec:?}"
        );
        assert_eq!(auto_rec[0].word, "Recieve");

        let en_errs = checker.check_line("Subtitl is wrong.", &SpellLanguage::En, 5);
        assert_eq!(en_errs.len(), 1);
        assert_eq!(en_errs[0].word, "Subtitl");

        // Romanised Japanese/Korean/Chinese character names remain skipped in Auto mode.
        for name_line in [
            "Naozumi...",
            r"{\fs50\pos(557,506)}KUROSAKA NAOZUMI",
            "Nagi and Touko met Haruka.",
            "Seojun called Xiaoming.",
        ] {
            let errs = checker.check_line(name_line, &SpellLanguage::Auto, 5);
            assert!(
                errs.is_empty(),
                "foreign name line `{name_line}` must not be flagged in Auto: {errs:?}"
            );
        }

        // Capitalized Vietnamese typo with diacritics must be flagged.
        let vi_errs = checker.check_line("Đầux rồi.", &SpellLanguage::Vi, 5);
        assert_eq!(vi_errs.len(), 1);
        assert_eq!(vi_errs[0].word, "Đầux");

        // CJK text is not flagged as misspelled English/Vietnamese.
        assert!(
            checker
                .check_line("日本語テスト and hello", &SpellLanguage::Auto, 5)
                .is_empty()
        );

        // Bare `\p` exits drawing mode so trailing misspelled words are checked.
        let p_errs = checker.check_line(r"{\p1}m 0 0{\p}speling", &SpellLanguage::En, 5);
        assert_eq!(p_errs.len(), 1);
        assert_eq!(p_errs[0].word, "speling");
    }

    #[test]
    fn regression_hunspell_bom_and_onlyincompound_cross_product() {
        let aff = "\u{FEFF}ONLYINCOMPOUND c\nPFX U Y 1\nPFX U 0 un .\nSFX S Y 1\nSFX S 0 s .\n";
        let dic = "\u{FEFF}2\nvalid/US\ncomp/USc\n";
        let dict = HunspellDict::from_str(aff, dic);
        assert!(dict.check("unvalids"));
        assert!(!dict.check("comp"));
        assert!(!dict.check("uncomps"));
    }

    #[test]
    fn custom_lists_fast_ascii_and_nfc_lowercase_paths_match_nfd_and_case() {
        let mut checker = SpellChecker::with_bundled();
        checker.add_user_word("MyCustomWord");
        checker.add_user_word(&"X".repeat(80));
        checker.add_script_name("Hòa");
        checker.ignore_in_script("thủy");

        assert!(checker.is_in_custom_lists("mycustomword"));
        assert!(checker.is_in_custom_lists("MYCUSTOMWORD"));
        assert!(checker.is_in_custom_lists(&"x".repeat(80)));
        assert!(checker.is_in_custom_lists("hòa"));
        assert!(checker.is_in_custom_lists("Ho\u{0300}a"));
        assert!(checker.is_in_custom_lists("THỦY"));
        assert!(!checker.is_in_custom_lists("unknownword"));

        // Tone style warnings + custom list suppression + many tag segments (>16) all agree cleanly.
        let mut many_segs = String::from(r"{\k10}Hoà bình, ");
        for i in 0..18usize {
            use std::fmt::Write as _;
            let _ = write!(many_segs, "{{\\k10}}s{i} ");
        }
        many_segs.push_str("MyCustomWord.");
        let errs = checker.check_line(&many_segs, &SpellLanguage::Auto, 3);
        assert_eq!(errs.len(), 1);
        assert_eq!(errs[0].word, "Hoà");
        assert_eq!(errs[0].kind, SpanKind::ToneStyle);
    }

    #[test]
    fn h01_h02_h21_dic_count_clamp_memoized_compound_and_long_suggest_cap() {
        // H-01: huge .dic header count must clamp safely without OOM/panic.
        let dict = HunspellDict::from_str("", &format!("{}\nhello\nworld\n", usize::MAX));
        assert!(dict.check("hello"));
        assert!(!dict.check("missing"));

        // H-02: recursive COMPOUNDRULE with ZeroOrMore completes immediately via memoization.
        let aff = "COMPOUNDRULE 1\nCOMPOUNDRULE A*B\n";
        let dic = "1\na/A\n";
        let cmp_dict = HunspellDict::from_str(aff, dic);
        let start = std::time::Instant::now();
        assert!(!cmp_dict.check("aaaaaaaaaaaaaaaaaaaaaaaaaaZ"));
        assert!(start.elapsed() < std::time::Duration::from_millis(200));

        // H-21: very long unknown token returns early from suggest instead of O(L*|TRY|) loop.
        let checker = SpellChecker::with_bundled();
        let huge_tok = "z".repeat(2000);
        let t0 = std::time::Instant::now();
        assert!(checker.suggest(&huge_tok, &SpellLanguage::En, 5).is_empty());
        assert!(t0.elapsed() < std::time::Duration::from_millis(100));
    }

    #[test]
    fn h19_h22_mixed_vi_en_suggests_english_and_async_cache_evicts_lru_incrementally() {
        // H-19: mixed Vietnamese + English Auto mode suggests English words for ASCII typo.
        let checker = SpellChecker::with_bundled();
        let errs = checker.check_line("Tôi thích speling", &SpellLanguage::Auto, 5);
        let typo_err = errs
            .iter()
            .find(|e| e.word == "speling")
            .expect("speling err");
        assert!(
            typo_err
                .suggestions
                .iter()
                .any(|s| s.eq_ignore_ascii_case("spelling")),
            "expected English suggestion 'spelling' in mixed Vi+En line, got {:?}",
            typo_err.suggestions
        );

        // H-22: 4097th insertion evicts only oldest LRU entry, keeping touched entry #0 cached.
        let mut async_chk = AsyncSpellChecker::with_bundled();
        let _ = async_chk.check_sync_cached(0, "Hot line", &SpellLanguage::En, 0);
        for idx in 1..=MAX_CACHE_ENTRIES {
            let text = format!("Cached line {idx}");
            let _ = async_chk.check_sync_cached(idx, &text, &SpellLanguage::En, 0);
            if idx == 4000 {
                // Touch entry 0 so it becomes fresher than entry 1.
                assert!(
                    async_chk
                        .get_or_queue_ready(0, "Hot line", &SpellLanguage::En, 0)
                        .is_some()
                );
            }
        }
        assert_eq!(async_chk.cache.len(), MAX_CACHE_ENTRIES);
        assert!(
            async_chk
                .get_or_queue_ready(0, "Hot line", &SpellLanguage::En, 0)
                .is_some(),
            "hot entry 0 must survive LRU eviction"
        );
        assert!(
            async_chk
                .get_or_queue_ready(1, "Cached line 1", &SpellLanguage::En, 0)
                .is_none(),
            "oldest untouched entry 1 should be evicted"
        );
    }

    #[test]
    fn bundled_en_suggests_wednesday_for_wednesay() {
        let checker = SpellChecker::with_bundled();
        let sugg = checker.suggest("Wednesay", &SpellLanguage::En, 5);
        assert!(
            sugg.iter().any(|s| s == "Wednesday"),
            "expected 'Wednesday' suggestion for 'Wednesay', got {sugg:?}"
        );
    }

    #[test]
    fn async_spell_checker_invokes_wakeup_and_caches_user_dict_dir() {
        let (tx, rx) = mpsc::channel::<()>();
        let async_chk = AsyncSpellChecker::with_bundled_wakeup(Arc::new(move || {
            let _ = tx.send(());
        }));
        let mut async_chk = async_chk;
        assert!(
            async_chk
                .get_or_queue_ready(0, "badwordzzz", &SpellLanguage::En, 3)
                .is_none()
        );
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("worker wakeup callback must fire when results arrive");
        assert!(async_chk.poll_results());
        assert!(
            !async_chk
                .get_or_queue(0, "badwordzzz", &SpellLanguage::En, 3)
                .is_empty()
        );

        let dir = std::env::temp_dir().join(format!(
            "hlouis-spell-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join("zzcustom.aff"), "").expect("write aff");
        std::fs::write(dir.join("zzcustom.dic"), "1\nfoobarcustom\n").expect("write dic");

        // Disabled skips loading without touching cache or directory.
        assert!(!async_chk.sync_user_dir_if_needed(Some(&dir), false));
        assert_eq!(async_chk.loaded_user_dir(), None);

        // First enabled sync dispatches background load and caches path.
        assert!(async_chk.sync_user_dir_if_needed(Some(&dir), true));
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("worker wakeup after LoadUserDir");
        assert_eq!(async_chk.loaded_user_dir(), Some(dir.as_path()));

        // Mutate disk directory without changing path: unchanged dir must skip redundant reload.
        std::fs::write(dir.join("zzextra.aff"), "").expect("write extra aff");
        std::fs::write(dir.join("zzextra.dic"), "1\nextratokenzzz\n").expect("write extra dic");
        assert!(!async_chk.sync_user_dir_if_needed(Some(&dir), true));
        let rev_before = async_chk.dict_rev();
        async_chk.load_user_dir(&dir);
        assert_eq!(
            async_chk.dict_rev(),
            rev_before,
            "unchanged directory must not invalidate or reload"
        );

        let _ = async_chk.get_or_queue_ready(
            1,
            "foobarcustom",
            &SpellLanguage::Custom("zzcustom".to_owned()),
            0,
        );
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("check after LoadUserDir");
        assert!(async_chk.poll_results());
        assert!(
            async_chk
                .get_or_queue(
                    1,
                    "foobarcustom",
                    &SpellLanguage::Custom("zzcustom".to_owned()),
                    0
                )
                .is_empty()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn async_spell_checker_coalesces_wakeup_for_multi_line_batch() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let wakeups = Arc::new(AtomicUsize::new(0));
        let wakeups_cb = Arc::clone(&wakeups);
        let (tx, rx) = mpsc::channel::<()>();
        let mut async_chk = AsyncSpellChecker::with_bundled_wakeup(Arc::new(move || {
            wakeups_cb.fetch_add(1, Ordering::Relaxed);
            let _ = tx.send(());
        }));
        // Queue a batch of 12 distinct lines back-to-back while the worker is waking up.
        for i in 0..12 {
            assert!(
                async_chk
                    .get_or_queue_ready(i, "badwordzzz", &SpellLanguage::En, 2)
                    .is_none()
            );
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while (0..12).any(|i| {
            async_chk
                .get_or_queue_ready(i, "badwordzzz", &SpellLanguage::En, 2)
                .is_none()
        }) {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for batched spellcheck results"
            );
            let _ = rx.recv_timeout(std::time::Duration::from_millis(50));
            let _ = async_chk.poll_results();
        }
        assert!(
            wakeups.load(Ordering::Relaxed) >= 1,
            "at least one wakeup must fire after batch completion"
        );
        for i in 0..12 {
            assert!(
                !async_chk
                    .get_or_queue(i, "badwordzzz", &SpellLanguage::En, 2)
                    .is_empty(),
                "line {i} must have cached spellcheck spans"
            );
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn opus_11_clearing_or_switching_user_dict_dir_unloads_prior_overrides_and_allows_retry() {
        let base = std::env::temp_dir().join(format!(
            "hlouis-spell-unload-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let dir_a = base.join("dir_a");
        let dir_b = base.join("dir_b");
        let missing_dir = base.join("missing_dir");
        std::fs::create_dir_all(&dir_a).expect("mkdir a");
        std::fs::create_dir_all(&dir_b).expect("mkdir b");
        // Dir A overrides English with only `customalpha` and adds custom `zzalpha`.
        std::fs::write(dir_a.join("en_US.aff"), "").expect("aff a en");
        std::fs::write(dir_a.join("en_US.dic"), "1\ncustomalpha\n").expect("dic a en");
        std::fs::write(dir_a.join("zzalpha.aff"), "").expect("aff a zz");
        std::fs::write(dir_a.join("zzalpha.dic"), "1\nzzwordonly\n").expect("dic a zz");
        // Dir B has NO English override (must restore bundled English!) and only `zzbeta`.
        std::fs::write(dir_b.join("zzbeta.aff"), "").expect("aff b zz");
        std::fs::write(dir_b.join("zzbeta.dic"), "1\nzzbetaword\n").expect("dic b zz");

        // 1. Synchronous SpellChecker checks: switch Dir A -> Dir B -> empty -> missing -> retry.
        let mut sync_chk = SpellChecker::with_bundled();
        sync_chk.load_user_dir(&dir_a);
        assert_eq!(sync_chk.loaded_user_dir(), Some(dir_a.as_path()));
        // Dir A overrides bundled EN: "hello" is not in customalpha, "customalpha" is valid.
        assert!(
            !sync_chk
                .check_line("hello", &SpellLanguage::En, 0)
                .is_empty()
        );
        assert!(
            sync_chk
                .check_line("customalpha", &SpellLanguage::En, 0)
                .is_empty()
        );
        assert!(
            sync_chk
                .check_line(
                    "zzwordonly",
                    &SpellLanguage::Custom("zzalpha".to_owned()),
                    0
                )
                .is_empty()
        );

        // Failed missing_dir MUST NOT cache `loaded_user_dir` and allows later retry when created.
        sync_chk.load_user_dir(&missing_dir);
        assert_eq!(sync_chk.loaded_user_dir(), None);
        // After unload/failure, bundled EN is back ("hello" valid again, "customalpha" flagged).
        assert!(
            sync_chk
                .check_line("hello", &SpellLanguage::En, 0)
                .is_empty()
        );
        assert!(
            !sync_chk
                .check_line("customalpha", &SpellLanguage::En, 0)
                .is_empty()
        );

        std::fs::create_dir_all(&missing_dir).expect("mkdir missing now exists");
        std::fs::write(missing_dir.join("zzretry.aff"), "").expect("aff retry");
        std::fs::write(missing_dir.join("zzretry.dic"), "1\nretriedword\n").expect("dic retry");
        sync_chk.load_user_dir(&missing_dir);
        assert_eq!(sync_chk.loaded_user_dir(), Some(missing_dir.as_path()));
        assert!(
            sync_chk
                .check_line(
                    "retriedword",
                    &SpellLanguage::Custom("zzretry".to_owned()),
                    0
                )
                .is_empty()
        );

        // Switch to Dir B: bundled EN is restored AND Dir A/retry custom dicts are gone.
        sync_chk.load_user_dir(&dir_b);
        assert!(
            sync_chk
                .check_line("hello", &SpellLanguage::En, 0)
                .is_empty()
        );
        assert!(
            sync_chk
                .check_line("zzbetaword", &SpellLanguage::Custom("zzbeta".to_owned()), 0)
                .is_empty()
        );

        // Vietnamese personal dictionary Unicode case folding (Hòa == hòa == HÒA).
        sync_chk.add_user_word("Hòa");
        assert!(
            sync_chk
                .check_line("hòa HÒA Hòa", &SpellLanguage::Vi, 0)
                .is_empty()
        );

        // 2. AsyncSpellChecker: clearing dict_dir (`None`) dispatches unload & restores bundled EN.
        let (tx, rx) = mpsc::channel::<()>();
        let mut async_chk = AsyncSpellChecker::with_bundled_wakeup(Arc::new(move || {
            let _ = tx.send(());
        }));
        assert!(async_chk.sync_user_dir_if_needed(Some(&dir_a), true));
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("load dir_a");
        assert!(
            async_chk.sync_user_dir_if_needed(None, true),
            "clearing dict_dir (`None`) must dispatch worker unload"
        );
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("unload dir_a");
        assert_eq!(async_chk.loaded_user_dir(), None);

        let _ = async_chk.get_or_queue_ready(0, "hello", &SpellLanguage::En, 0);
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("check after unload");
        let _ = async_chk.poll_results();
        assert!(
            async_chk
                .get_or_queue(0, "hello", &SpellLanguage::En, 0)
                .is_empty(),
            "bundled English must work cleanly after clearing custom dict_dir"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn opus_40_custom_languages_produce_distinct_cache_keys_and_hashes() {
        use std::hash::Hasher as _;

        let fr = SpellLanguage::Custom("fr_FR".to_owned());
        let de = SpellLanguage::Custom("de_DE".to_owned());
        let mut h_fr = std::collections::hash_map::DefaultHasher::new();
        let mut h_de = std::collections::hash_map::DefaultHasher::new();
        fr.hash(&mut h_fr);
        de.hash(&mut h_de);
        assert_ne!(h_fr.finish(), h_de.finish());

        let mut async_chk = AsyncSpellChecker::with_bundled();
        let base = std::env::temp_dir().join(format!("hlouis-spell-custom-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("mkdir");
        std::fs::write(base.join("fr_FR.aff"), "").expect("fr aff");
        std::fs::write(base.join("fr_FR.dic"), "1\nbonjour\n").expect("fr dic");
        std::fs::write(base.join("de_DE.aff"), "").expect("de aff");
        std::fs::write(base.join("de_DE.dic"), "1\ndanke\n").expect("de dic");
        let _ = async_chk.sync_user_dir_if_needed(Some(&base), true);
        let _ = async_chk.check_sync_cached(0, "bonjour", &fr, 0);
        // Switching custom dictionary to `de_DE` misses cache cleanly instead of colliding with `fr_FR`.
        assert!(async_chk.get_or_queue_ready(0, "bonjour", &de, 0).is_none());
        let _ = std::fs::remove_dir_all(&base);
    }
}
