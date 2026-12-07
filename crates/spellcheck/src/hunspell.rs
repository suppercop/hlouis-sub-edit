//! Pure-Rust Hunspell-compatible `.aff` + `.dic` dictionary parser, checker, and suggester.

use crate::nfc::to_nfc;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::hash::{BuildHasherDefault, Hasher};
use std::io;
use std::path::Path;

/// Fast non-cryptographic FxHash-style hasher for read-only dictionary stem lookups.
#[derive(Default, Clone)]
struct FastStemHasher(u64);

impl Hasher for FastStemHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        const K: u64 = 0x517c_c1b7_2722_0a95;
        let mut h = self.0;
        let mut i = 0usize;
        while i + 8 <= bytes.len() {
            let chunk = u64::from_le_bytes([
                bytes[i],
                bytes[i + 1],
                bytes[i + 2],
                bytes[i + 3],
                bytes[i + 4],
                bytes[i + 5],
                bytes[i + 6],
                bytes[i + 7],
            ]);
            h = (h.rotate_left(5) ^ chunk).wrapping_mul(K);
            i += 8;
        }
        while i < bytes.len() {
            h = (h.rotate_left(5) ^ u64::from(bytes[i])).wrapping_mul(K);
            i += 1;
        }
        self.0 = h;
    }
}

type FastStemMap = HashMap<String, String, BuildHasherDefault<FastStemHasher>>;
type SuggestBucketMap = HashMap<(char, u8), Vec<Box<str>>, BuildHasherDefault<FastStemHasher>>;
type CapBucketMap =
    HashMap<(char, u8), Vec<(Box<str>, Box<str>)>, BuildHasherDefault<FastStemHasher>>;
type CapByLowerMap = HashMap<Box<str>, Box<str>, BuildHasherDefault<FastStemHasher>>;

const CAP_BLOOM_WORDS: usize = 1024; // 8 KiB = 65,536-bit L1 Bloom filter for proper nouns

#[inline]
#[allow(clippy::cast_possible_truncation)]
fn cap_bloom_bits(s: &str) -> (usize, u64, usize, u64) {
    let mut h = FastStemHasher(0);
    h.write(s.as_bytes());
    let x = h.finish();
    let y = x.wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(29);
    let i0 = ((x >> 6) & (CAP_BLOOM_WORDS as u64 - 1)) as usize;
    let b0 = 1u64 << (x & 63);
    let i1 = ((y >> 6) & (CAP_BLOOM_WORDS as u64 - 1)) as usize;
    let b1 = 1u64 << (y & 63);
    (i0, b0, i1, b1)
}

/// Maximum stem character length indexed for edit-distance-2 suggestions (`24 + 2`).
const MAX_SUGGEST_STEM_LEN: usize = 26;

#[derive(Debug, Clone)]
enum CondAtom {
    Any,
    Char(char),
    Set(Vec<char>, bool),
}

#[derive(Debug, Clone)]
struct AffixRule {
    flag: char,
    cross_product: bool,
    strip: String,
    add: String,
    cond: Vec<CondAtom>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompoundQuant {
    One,
    ZeroOrMore,
    ZeroOrOne,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CompoundTerm {
    flag: char,
    quant: CompoundQuant,
}

/// Pure-Rust Hunspell dictionary loaded from `.aff` and `.dic` files or embedded strings.
#[derive(Debug, Clone)]
pub struct HunspellDict {
    // Hot `check()` fields first for cache locality.
    stems: FastStemMap,
    prefixes: Vec<AffixRule>,
    suffixes: Vec<AffixRule>,
    /// Indices into `suffixes` grouped by the last byte of `rule.add` for O(1) dispatch.
    suffixes_by_last_byte: Vec<Vec<usize>>,
    /// Indices into `suffixes` whose `rule.add` is empty.
    empty_add_suffixes: Vec<usize>,
    /// Indices into `prefixes` grouped by the first byte of `rule.add` for O(1) dispatch.
    prefixes_by_first_byte: Vec<Vec<usize>>,
    /// Indices into `prefixes` whose `rule.add` is empty.
    empty_add_prefixes: Vec<usize>,
    iconv: Vec<(String, String)>,
    iconv_all_non_ascii: bool,
    compound_rules: Vec<Vec<CompoundTerm>>,
    onlyincompound_flag: Option<char>,
    nosuggest_flag: Option<char>,
    // Cold/suggest-only fields follow.
    /// All-lowercase suggestable stems (length <= 26 chars) grouped by `(first_char, char_len)`.
    stems_by_first_len: SuggestBucketMap,
    /// Capitalized/mixed-case suggestable stems pre-lowercased at load time: `(lower, original)`.
    cap_stems_by_first_len: CapBucketMap,
    /// Map from lowercase form -> original capitalized stem for O(1) proper-noun suggestions.
    cap_by_lower: CapByLowerMap,
    /// 8 KiB L1 Bloom filter rejecting >99% of non-proper-noun 1-edit probes without hashing.
    cap_bloom: Box<[u64; CAP_BLOOM_WORDS]>,
    rep: Vec<(String, String)>,
    maps: Vec<Vec<String>>,
    try_chars: Vec<char>,
}

impl HunspellDict {
    /// Parses a Hunspell `.aff` + `.dic` pair from UTF-8 strings.
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn from_str(aff: &str, dic: &str) -> Self {
        let aff = aff.strip_prefix('\u{FEFF}').unwrap_or(aff);
        let dic = dic.strip_prefix('\u{FEFF}').unwrap_or(dic);

        let mut prefixes = Vec::new();
        let mut suffixes = Vec::new();
        let mut iconv = Vec::new();
        let mut rep = Vec::new();
        let mut maps = Vec::new();
        let mut compound_rules = Vec::new();
        let mut map_header_seen = false;
        let mut compound_rule_header_seen = false;
        let mut try_chars: Vec<char> = Vec::new();
        let mut nosuggest_flag = None;
        let mut onlyincompound_flag = None;

        let mut pfx_cross: HashMap<char, bool> = HashMap::new();
        let mut sfx_cross: HashMap<char, bool> = HashMap::new();

        for raw_line in aff.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut parts = line.split_whitespace();
            let Some(cmd) = parts.next() else {
                continue;
            };
            match cmd {
                "TRY" => {
                    if let Some(chars) = parts.next() {
                        try_chars = chars.chars().collect();
                    }
                }
                "NOSUGGEST" => {
                    nosuggest_flag = parts.next().and_then(|s| s.chars().next());
                }
                "ONLYINCOMPOUND" => {
                    onlyincompound_flag = parts.next().and_then(|s| s.chars().next());
                }
                "ICONV" => {
                    if let (Some(a), Some(b)) = (parts.next(), parts.next()) {
                        iconv.push((a.to_owned(), b.to_owned()));
                    }
                }
                "REP" => {
                    if let (Some(a), Some(b)) = (parts.next(), parts.next()) {
                        rep.push((a.replace('_', " "), b.replace('_', " ")));
                    }
                }
                "MAP" => {
                    if let Some(arg) = parts.next() {
                        if !map_header_seen
                            && maps.is_empty()
                            && arg.bytes().all(|b| b.is_ascii_digit())
                        {
                            map_header_seen = true;
                        } else {
                            let group = parse_map_group(arg);
                            if group.len() >= 2 {
                                maps.push(group);
                            }
                        }
                    }
                }
                "COMPOUNDRULE" => {
                    if let Some(arg) = parts.next() {
                        if !compound_rule_header_seen
                            && compound_rules.is_empty()
                            && arg.bytes().all(|b| b.is_ascii_digit())
                        {
                            compound_rule_header_seen = true;
                        } else {
                            let parsed = parse_compound_rule(arg);
                            if !parsed.is_empty() {
                                compound_rules.push(parsed);
                            }
                        }
                    }
                }
                "PFX" | "SFX" => {
                    let is_pfx = cmd == "PFX";
                    let Some(flag_str) = parts.next() else {
                        continue;
                    };
                    let Some(flag) = flag_str.chars().next() else {
                        continue;
                    };
                    let Some(p2) = parts.next() else {
                        continue;
                    };
                    let Some(p3) = parts.next() else {
                        continue;
                    };
                    if let Some(cond_str) = parts.next() {
                        let strip = if p2 == "0" {
                            String::new()
                        } else {
                            p2.to_owned()
                        };
                        let add = if p3 == "0" {
                            String::new()
                        } else {
                            p3.split('/').next().unwrap_or(p3).to_owned()
                        };
                        let cross = if is_pfx {
                            *pfx_cross.get(&flag).unwrap_or(&false)
                        } else {
                            *sfx_cross.get(&flag).unwrap_or(&false)
                        };
                        let rule = AffixRule {
                            flag,
                            cross_product: cross,
                            strip,
                            add,
                            cond: parse_condition(cond_str),
                        };
                        if is_pfx {
                            prefixes.push(rule);
                        } else {
                            suffixes.push(rule);
                        }
                    } else {
                        let cross = p2 == "Y";
                        if is_pfx {
                            pfx_cross.insert(flag, cross);
                        } else {
                            sfx_cross.insert(flag, cross);
                        }
                    }
                }
                _ => {}
            }
        }

        let mut suffixes_by_last_byte = vec![Vec::new(); 256];
        let mut empty_add_suffixes = Vec::new();
        for (idx, rule) in suffixes.iter().enumerate() {
            if let Some(&last) = rule.add.as_bytes().last() {
                suffixes_by_last_byte[usize::from(last)].push(idx);
            } else {
                empty_add_suffixes.push(idx);
            }
        }

        let mut prefixes_by_first_byte = vec![Vec::new(); 256];
        let mut empty_add_prefixes = Vec::new();
        for (idx, rule) in prefixes.iter().enumerate() {
            if let Some(&first) = rule.add.as_bytes().first() {
                prefixes_by_first_byte[usize::from(first)].push(idx);
            } else {
                empty_add_prefixes.push(idx);
            }
        }

        let mut lines = dic.lines().peekable();
        let cap = if let Some(&first) = lines.peek()
            && let Ok(n) = first.trim().parse::<usize>()
        {
            lines.next();
            n.min(dic.len() / 2 + 1).min(2_000_000)
        } else {
            1024
        };
        let mut stems = FastStemMap::with_capacity_and_hasher(
            cap,
            BuildHasherDefault::<FastStemHasher>::default(),
        );
        for raw_line in lines {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let entry = line.split_whitespace().next().unwrap_or("");
            if entry.is_empty() {
                continue;
            }
            let (word, flags) = match entry.split_once('/') {
                Some((w, f)) => (w, f),
                None => (entry, ""),
            };
            let nfc = to_nfc(word);
            stems
                .entry(nfc.into_owned())
                .and_modify(|existing: &mut String| {
                    for ch in flags.chars() {
                        if !existing.contains(ch) {
                            existing.push(ch);
                        }
                    }
                })
                .or_insert_with(|| flags.to_owned());
        }

        let mut stems_by_first_len = SuggestBucketMap::with_capacity_and_hasher(
            512,
            BuildHasherDefault::<FastStemHasher>::default(),
        );
        let mut cap_stems_by_first_len = CapBucketMap::with_capacity_and_hasher(
            256,
            BuildHasherDefault::<FastStemHasher>::default(),
        );
        let mut cap_by_lower = CapByLowerMap::with_capacity_and_hasher(
            (stems.len() / 8).max(64),
            BuildHasherDefault::<FastStemHasher>::default(),
        );
        let mut cap_bloom = Box::new([0u64; CAP_BLOOM_WORDS]);

        for (stem, flags) in &stems {
            if let Some(oic) = onlyincompound_flag
                && flags.contains(oic)
            {
                continue;
            }
            if let Some(ns) = nosuggest_flag
                && flags.contains(ns)
            {
                continue;
            }
            let Some(first) = stem.chars().next() else {
                continue;
            };
            let is_all_lower = if stem.is_ascii() {
                !stem.as_bytes().iter().any(u8::is_ascii_uppercase)
            } else {
                !stem.chars().any(char::is_uppercase)
            };
            let char_len = if stem.is_ascii() {
                stem.len()
            } else {
                stem.chars().count()
            };
            if is_all_lower {
                if char_len <= MAX_SUGGEST_STEM_LEN {
                    #[allow(clippy::cast_possible_truncation)]
                    let key = (first, char_len as u8);
                    stems_by_first_len
                        .entry(key)
                        .or_default()
                        .push(stem.as_str().into());
                }
            } else {
                let lower = stem.to_lowercase();
                let (i0, b0, i1, b1) = cap_bloom_bits(&lower);
                cap_bloom[i0] |= b0;
                cap_bloom[i1] |= b1;

                let lower_box: Box<str> = lower.into_boxed_str();
                let orig_box: Box<str> = stem.as_str().into();
                cap_by_lower
                    .entry(lower_box.clone())
                    .and_modify(|existing| {
                        // Prefer TitleCase stems over ALLCAPS acronyms when sharing lowercase form.
                        if is_all_upper(existing) && !is_all_upper(&orig_box) {
                            *existing = orig_box.clone();
                        }
                    })
                    .or_insert_with(|| orig_box.clone());

                if char_len <= MAX_SUGGEST_STEM_LEN
                    && let Some(first_lower) = lower_box.chars().next()
                {
                    #[allow(clippy::cast_possible_truncation)]
                    let key = (first_lower, char_len as u8);
                    cap_stems_by_first_len
                        .entry(key)
                        .or_default()
                        .push((lower_box, orig_box));
                }
            }
        }

        let iconv_all_non_ascii = iconv.iter().all(|(from, _)| !from.is_ascii());

        Self {
            stems,
            prefixes,
            suffixes,
            suffixes_by_last_byte,
            empty_add_suffixes,
            prefixes_by_first_byte,
            empty_add_prefixes,
            iconv,
            iconv_all_non_ascii,
            compound_rules,
            onlyincompound_flag,
            nosuggest_flag,
            stems_by_first_len,
            cap_stems_by_first_len,
            cap_by_lower,
            cap_bloom,
            rep,
            maps,
            try_chars,
        }
    }

    /// Loads a Hunspell `.aff` + `.dic` pair from disk.
    ///
    /// # Errors
    /// Returns an I/O error if either file cannot be read as UTF-8.
    pub fn from_files(aff_path: &Path, dic_path: &Path) -> io::Result<Self> {
        let aff = fs::read_to_string(aff_path)?;
        let dic = fs::read_to_string(dic_path)?;
        Ok(Self::from_str(&aff, &dic))
    }

    /// Returns the number of base stems loaded in this dictionary.
    #[must_use]
    pub fn stem_count(&self) -> usize {
        self.stems.len()
    }

    /// Normalizes `word` to NFC and applies `ICONV` rules with zero allocations on the common
    /// already-normalized path.
    #[inline]
    fn normalize<'a>(&self, word: &'a str) -> Cow<'a, str> {
        if word.is_ascii() && self.iconv_all_non_ascii {
            return Cow::Borrowed(word);
        }
        let mut s = to_nfc(word);
        if self.iconv.is_empty() {
            return s;
        }
        let mut is_ascii = s.is_ascii();
        if is_ascii && self.iconv_all_non_ascii {
            return s;
        }
        for (from, to) in &self.iconv {
            if is_ascii && !from.is_ascii() {
                continue;
            }
            if s.contains(from.as_str()) {
                let replaced = s.replace(from.as_str(), to.as_str());
                is_ascii = replaced.is_ascii();
                s = Cow::Owned(replaced);
            }
        }
        s
    }

    /// Returns `true` if `word` is accepted by this Hunspell dictionary.
    #[must_use]
    pub fn check(&self, word: &str) -> bool {
        if word.is_empty() {
            return true;
        }
        let norm = self.normalize(word);
        if self.check_exact_case(&norm) {
            return true;
        }
        if norm.is_ascii() {
            let bytes = norm.as_bytes();
            if !bytes.iter().any(u8::is_ascii_uppercase) {
                return false;
            }
            if bytes.len() <= 64 {
                let mut buf = [0u8; 64];
                let n = bytes.len();
                buf[..n].copy_from_slice(bytes);
                buf[..n].make_ascii_lowercase();
                if let Ok(lower) = std::str::from_utf8(&buf[..n])
                    && self.check_exact_case(lower)
                {
                    return true;
                }
                if is_all_upper_ascii(bytes) && n > 1 {
                    buf[0] = buf[0].to_ascii_uppercase();
                    if let Ok(titled) = std::str::from_utf8(&buf[..n])
                        && titled != norm.as_ref()
                        && self.check_exact_case(titled)
                    {
                        return true;
                    }
                }
                return false;
            }
        }
        let has_upper = norm.chars().any(char::is_uppercase);
        if !has_upper {
            return false;
        }
        let lower = norm.to_lowercase();
        if lower != norm.as_ref() && self.check_exact_case(&lower) {
            return true;
        }
        if is_all_upper(&norm) {
            let titled = to_title_case(&lower);
            if titled != norm.as_ref() && titled != lower && self.check_exact_case(&titled) {
                return true;
            }
        }
        false
    }

    #[inline]
    fn cap_bloom_may_contain(&self, s: &str) -> bool {
        let (i0, b0, i1, b1) = cap_bloom_bits(s);
        ((self.cap_bloom[i0] & b0) != 0) && ((self.cap_bloom[i1] & b1) != 0)
    }

    #[inline]
    fn is_valid_stem(&self, candidate: &str, required_flag: Option<char>) -> bool {
        let Some(flags) = self.stems.get(candidate) else {
            return false;
        };
        if let Some(oic) = self.onlyincompound_flag
            && flags.contains(oic)
        {
            return false;
        }
        match required_flag {
            Some(f) => flags.contains(f),
            None => true,
        }
    }

    fn check_exact_case(&self, word: &str) -> bool {
        if self.is_valid_stem(word, None) {
            return true;
        }
        if !self.suffixes.is_empty() || !self.prefixes.is_empty() {
            let mut stem_buf = String::new();
            let mut base_buf = String::new();

            if let Some(&last_b) = word.as_bytes().last() {
                let bucket = &self.suffixes_by_last_byte[usize::from(last_b)];
                for &idx in bucket.iter().chain(self.empty_add_suffixes.iter()) {
                    let sfx = &self.suffixes[idx];
                    if self.check_suffix_rule(word, sfx, &mut stem_buf, &mut base_buf) {
                        return true;
                    }
                }
            }
            if let Some(&first_b) = word.as_bytes().first() {
                let bucket = &self.prefixes_by_first_byte[usize::from(first_b)];
                for &idx in bucket.iter().chain(self.empty_add_prefixes.iter()) {
                    let pfx = &self.prefixes[idx];
                    if self.check_prefix_rule(word, pfx, &mut stem_buf) {
                        return true;
                    }
                }
            }
        }
        !self.compound_rules.is_empty() && self.check_compound_rules(word)
    }

    #[cold]
    fn check_compound_rules(&self, word: &str) -> bool {
        const MAX_COMPOUND_WORD_BYTES: usize = 128;
        if word.len() < 2 || word.len() > MAX_COMPOUND_WORD_BYTES {
            return false;
        }
        let mut stack_memo = [0u64; 128];
        let mut heap_memo: Vec<u64> = Vec::new();
        for rule in &self.compound_rules {
            if rule.is_empty() {
                continue;
            }
            let total_states = (word.len() + 1)
                .saturating_mul(rule.len())
                .saturating_mul(16);
            let words_needed = total_states.div_ceil(64);
            let failed = if words_needed <= stack_memo.len() {
                stack_memo[..words_needed].fill(0);
                &mut stack_memo[..words_needed]
            } else {
                heap_memo.clear();
                heap_memo.resize(words_needed, 0);
                &mut heap_memo[..words_needed]
            };
            if self.match_compound_rule(word, 0, rule, 0, 0, failed) {
                return true;
            }
        }
        false
    }

    fn match_compound_rule(
        &self,
        word: &str,
        byte_pos: usize,
        rule: &[CompoundTerm],
        rule_idx: usize,
        parts: usize,
        failed: &mut [u64],
    ) -> bool {
        if byte_pos == word.len() {
            return parts >= 2
                && rule[rule_idx..]
                    .iter()
                    .all(|t| t.quant != CompoundQuant::One);
        }
        if rule_idx >= rule.len() || parts >= 16 {
            return false;
        }
        let state_idx = (byte_pos * rule.len() + rule_idx) * 16 + parts;
        if (failed[state_idx >> 6] & (1u64 << (state_idx & 63))) != 0 {
            return false;
        }
        let term = rule[rule_idx];
        if term.quant != CompoundQuant::One
            && self.match_compound_rule(word, byte_pos, rule, rule_idx + 1, parts, failed)
        {
            return true;
        }
        let rest = &word[byte_pos..];
        for (rel_idx, ch) in rest.char_indices() {
            let end = byte_pos + rel_idx + ch.len_utf8();
            if parts == 0 && end == word.len() {
                continue;
            }
            let part = &word[byte_pos..end];
            if self.part_matches_compound_flag(part, term.flag) {
                let next_idx = if term.quant == CompoundQuant::ZeroOrMore {
                    rule_idx
                } else {
                    rule_idx + 1
                };
                if self.match_compound_rule(word, end, rule, next_idx, parts + 1, failed) {
                    return true;
                }
            }
        }
        failed[state_idx >> 6] |= 1u64 << (state_idx & 63);
        false
    }

    fn part_matches_compound_flag(&self, part: &str, flag: char) -> bool {
        if let Some(flags) = self.stems.get(part)
            && flags.contains(flag)
        {
            return true;
        }
        if self.suffixes.is_empty() && self.prefixes.is_empty() {
            return false;
        }
        let mut stem_buf = String::new();
        if let Some(&last_b) = part.as_bytes().last() {
            let bucket = &self.suffixes_by_last_byte[usize::from(last_b)];
            for &idx in bucket.iter().chain(self.empty_add_suffixes.iter()) {
                let sfx = &self.suffixes[idx];
                let Some(base) = part.strip_suffix(sfx.add.as_str()) else {
                    continue;
                };
                let stem: &str = if sfx.strip.is_empty() {
                    base
                } else {
                    stem_buf.clear();
                    stem_buf.push_str(base);
                    stem_buf.push_str(&sfx.strip);
                    stem_buf.as_str()
                };
                if matches_suffix_cond(stem, &sfx.cond)
                    && let Some(flags) = self.stems.get(stem)
                    && flags.contains(sfx.flag)
                    && flags.contains(flag)
                {
                    return true;
                }
            }
        }
        if let Some(&first_b) = part.as_bytes().first() {
            let bucket = &self.prefixes_by_first_byte[usize::from(first_b)];
            for &idx in bucket.iter().chain(self.empty_add_prefixes.iter()) {
                let pfx = &self.prefixes[idx];
                let Some(base) = part.strip_prefix(pfx.add.as_str()) else {
                    continue;
                };
                let stem: &str = if pfx.strip.is_empty() {
                    base
                } else {
                    stem_buf.clear();
                    stem_buf.push_str(&pfx.strip);
                    stem_buf.push_str(base);
                    stem_buf.as_str()
                };
                if matches_prefix_cond(stem, &pfx.cond)
                    && let Some(flags) = self.stems.get(stem)
                    && flags.contains(pfx.flag)
                    && flags.contains(flag)
                {
                    return true;
                }
            }
        }
        false
    }

    #[inline]
    fn check_suffix_rule(
        &self,
        word: &str,
        sfx: &AffixRule,
        stem_buf: &mut String,
        base_buf: &mut String,
    ) -> bool {
        let Some(base) = word.strip_suffix(sfx.add.as_str()) else {
            return false;
        };
        let stem: &str = if sfx.strip.is_empty() {
            base
        } else {
            stem_buf.clear();
            stem_buf.push_str(base);
            stem_buf.push_str(&sfx.strip);
            stem_buf.as_str()
        };
        if !matches_suffix_cond(stem, &sfx.cond) {
            return false;
        }
        if self.is_valid_stem(stem, Some(sfx.flag)) {
            return true;
        }
        sfx.cross_product
            && !self.prefixes.is_empty()
            && self.check_cross_prefixes(stem, sfx.flag, base_buf)
    }

    #[inline]
    fn check_prefix_rule(&self, word: &str, pfx: &AffixRule, stem_buf: &mut String) -> bool {
        let Some(base) = word.strip_prefix(pfx.add.as_str()) else {
            return false;
        };
        let stem: &str = if pfx.strip.is_empty() {
            base
        } else {
            stem_buf.clear();
            stem_buf.push_str(&pfx.strip);
            stem_buf.push_str(base);
            stem_buf.as_str()
        };
        matches_prefix_cond(stem, &pfx.cond) && self.is_valid_stem(stem, Some(pfx.flag))
    }

    fn check_cross_prefixes(&self, stem: &str, sfx_flag: char, base_buf: &mut String) -> bool {
        let Some(&first_b) = stem.as_bytes().first() else {
            return false;
        };
        let bucket = &self.prefixes_by_first_byte[usize::from(first_b)];
        for &idx in bucket.iter().chain(self.empty_add_prefixes.iter()) {
            let pfx = &self.prefixes[idx];
            if !pfx.cross_product {
                continue;
            }
            let Some(base) = stem.strip_prefix(pfx.add.as_str()) else {
                continue;
            };
            let cand: &str = if pfx.strip.is_empty() {
                base
            } else {
                base_buf.clear();
                base_buf.push_str(&pfx.strip);
                base_buf.push_str(base);
                base_buf.as_str()
            };
            if matches_prefix_cond(cand, &pfx.cond)
                && let Some(flags) = self.stems.get(cand)
                && self
                    .onlyincompound_flag
                    .is_none_or(|oic| !flags.contains(oic))
                && flags.contains(sfx_flag)
                && flags.contains(pfx.flag)
            {
                return true;
            }
        }
        false
    }

    #[inline]
    fn is_suggestable_lower(&self, word: &str) -> bool {
        if !self.check_exact_case(word) {
            return false;
        }
        if let Some(ns) = self.nosuggest_flag
            && let Some(flags) = self.stems.get(word)
            && flags.contains(ns)
        {
            return false;
        }
        true
    }

    #[cold]
    fn suggest_via_maps(
        &self,
        lower: &str,
        push_if_valid: &mut impl FnMut(&str, &mut Vec<String>) -> bool,
        out: &mut Vec<String>,
    ) -> bool {
        // Collect all non-overlapping positions in `lower` that match an element of a MAP group.
        let mut sites: Vec<(usize, usize, usize, usize)> = Vec::new();
        for (g_idx, group) in self.maps.iter().enumerate() {
            for (e_idx, elem) in group.iter().enumerate() {
                if elem.is_empty() {
                    continue;
                }
                let mut offset = 0usize;
                while let Some(rel) = lower[offset..].find(elem.as_str()) {
                    let start = offset + rel;
                    let end = start + elem.len();
                    sites.push((start, end, g_idx, e_idx));
                    offset = start + elem.chars().next().map_or(1, char::len_utf8);
                }
            }
        }
        if sites.is_empty() {
            return false;
        }
        sites.sort_unstable_by_key(|&(start, end, _, _)| (start, std::cmp::Reverse(end)));

        let mut cand = String::with_capacity(lower.len() + 8);
        let mut budget = 256usize;
        let max_depth = sites.len().min(3);
        for target_subs in 1..=max_depth {
            if self.emit_map_combos(
                lower,
                &sites,
                0,
                0,
                target_subs,
                &mut cand,
                &mut budget,
                push_if_valid,
                out,
            ) {
                return true;
            }
            if budget == 0 {
                break;
            }
        }
        false
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_map_combos(
        &self,
        lower: &str,
        sites: &[(usize, usize, usize, usize)],
        site_idx: usize,
        prev_end: usize,
        remaining: usize,
        cand: &mut String,
        budget: &mut usize,
        push_if_valid: &mut impl FnMut(&str, &mut Vec<String>) -> bool,
        out: &mut Vec<String>,
    ) -> bool {
        if *budget == 0 {
            return false;
        }
        if remaining == 0 {
            let saved_len = cand.len();
            cand.push_str(&lower[prev_end..]);
            *budget = budget.saturating_sub(1);
            let done = push_if_valid(cand, out);
            cand.truncate(saved_len);
            return done;
        }
        for i in site_idx..sites.len() {
            let (start, end, g_idx, e_idx) = sites[i];
            if start < prev_end {
                continue;
            }
            let saved_len = cand.len();
            cand.push_str(&lower[prev_end..start]);
            for (alt_idx, alt) in self.maps[g_idx].iter().enumerate() {
                if alt_idx == e_idx {
                    continue;
                }
                let before_alt = cand.len();
                cand.push_str(alt);
                let done = self.emit_map_combos(
                    lower,
                    sites,
                    i + 1,
                    end,
                    remaining - 1,
                    cand,
                    budget,
                    push_if_valid,
                    out,
                );
                cand.truncate(before_alt);
                if done || *budget == 0 {
                    cand.truncate(saved_len);
                    return done;
                }
            }
            cand.truncate(saved_len);
        }
        false
    }

    /// Produces up to `max_suggestions` spelling suggestions for `word`.
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn suggest(&self, word: &str, max_suggestions: usize) -> Vec<String> {
        const MAX_SUGGEST_WORD_CHARS: usize = 48;
        if max_suggestions == 0 || word.is_empty() {
            return Vec::new();
        }
        let norm = self.normalize(word);
        let char_count = norm.chars().count();
        if char_count > MAX_SUGGEST_WORD_CHARS {
            return Vec::new();
        }
        let lower = norm.to_lowercase();
        let preserve_title = is_title_case(&norm);
        let preserve_upper = is_all_upper(&norm) && char_count > 1;

        let mut seen: HashSet<String> = HashSet::with_capacity(max_suggestions * 2);
        let mut out: Vec<String> = Vec::with_capacity(max_suggestions);
        let mut title_buf = String::with_capacity(64);

        let mut push_if_valid = |cand: &str, out: &mut Vec<String>| -> bool {
            if out.len() >= max_suggestions {
                return true;
            }
            if cand.is_empty() {
                return false;
            }
            let formatted = if self.is_suggestable_lower(cand) {
                if preserve_upper {
                    cand.to_uppercase()
                } else if preserve_title {
                    to_title_case(cand)
                } else {
                    cand.to_owned()
                }
            } else if self.cap_bloom_may_contain(cand)
                && let Some(orig) = self.cap_by_lower.get(cand)
            {
                if preserve_upper {
                    orig.to_uppercase()
                } else {
                    orig.as_ref().to_owned()
                }
            } else if preserve_title || preserve_upper {
                // Allow affixed proper nouns (e.g. "Wednesdays", "Londoner") when the user
                // typed a capitalized input, without slowing down lowercase queries.
                if !fill_title_case_if_lower(cand, &mut title_buf)
                    || !self.is_suggestable_lower(&title_buf)
                {
                    return false;
                }
                if preserve_upper {
                    title_buf.to_uppercase()
                } else {
                    title_buf.clone()
                }
            } else {
                return false;
            };
            if seen.insert(formatted.clone()) {
                out.push(formatted);
            }
            out.len() >= max_suggestions
        };

        for (from, to) in &self.rep {
            if lower.contains(from.as_str()) {
                let cand = lower.replacen(from.as_str(), to.as_str(), 1);
                if push_if_valid(&cand, &mut out) {
                    return out;
                }
            }
        }

        if !self.maps.is_empty() && self.suggest_via_maps(&lower, &mut push_if_valid, &mut out) {
            return out;
        }

        let chars: Vec<char> = lower.chars().collect();
        let mut cand_buf = String::with_capacity(lower.len() + 4);

        // 1. Single-character deletions.
        for i in 0..chars.len() {
            cand_buf.clear();
            for (j, &c) in chars.iter().enumerate() {
                if j != i {
                    cand_buf.push(c);
                }
            }
            if push_if_valid(&cand_buf, &mut out) {
                return out;
            }
        }

        // 2. Adjacent transpositions.
        for i in 0..chars.len().saturating_sub(1) {
            cand_buf.clear();
            for &c in &chars[..i] {
                cand_buf.push(c);
            }
            cand_buf.push(chars[i + 1]);
            cand_buf.push(chars[i]);
            for &c in &chars[i + 2..] {
                cand_buf.push(c);
            }
            if push_if_valid(&cand_buf, &mut out) {
                return out;
            }
        }

        // 3. Single-character substitutions.
        let try_set: &[char] = if self.try_chars.is_empty() {
            &['e', 'a', 'i', 'o', 'u', 'n', 'r', 't', 's', 'l', 'c', 'd']
        } else {
            &self.try_chars
        };
        for i in 0..chars.len() {
            for &tc in try_set {
                if tc == chars[i] {
                    continue;
                }
                cand_buf.clear();
                for &c in &chars[..i] {
                    cand_buf.push(c);
                }
                cand_buf.push(tc);
                for &c in &chars[i + 1..] {
                    cand_buf.push(c);
                }
                if push_if_valid(&cand_buf, &mut out) {
                    return out;
                }
            }
        }

        // 4. Single-character insertions.
        for i in 0..=chars.len() {
            for &tc in try_set.iter().take(28) {
                cand_buf.clear();
                for &c in &chars[..i] {
                    cand_buf.push(c);
                }
                cand_buf.push(tc);
                for &c in &chars[i..] {
                    cand_buf.push(c);
                }
                if push_if_valid(&cand_buf, &mut out) {
                    return out;
                }
            }
        }

        // 5. Edit-distance <= 2 fallback over pre-partitioned lowercase and capitalized buckets.
        if out.len() < max_suggestions
            && !chars.is_empty()
            && chars.len() <= 24
            && let Some(&first) = chars.first()
        {
            let target_len = chars.len();
            let lower_is_ascii = lower.is_ascii();
            let lower_bytes = lower.as_bytes();
            let mut peq_ascii64 = [0u64; 256];
            if lower_is_ascii {
                for (i, &b) in lower_bytes.iter().enumerate() {
                    peq_ascii64[usize::from(b)] |= 1u64 << i;
                }
            }
            let mask64 = 1u64 << (lower_bytes.len().saturating_sub(1));

            let mut q_chars = ['\0'; 24];
            let mut peq_ascii32 = [0u32; 128];
            let q_len = chars.len();
            for (i, &c) in chars.iter().enumerate() {
                q_chars[i] = c;
                if c.is_ascii() {
                    peq_ascii32[c as usize] |= 1u32 << i;
                }
            }
            let q_slice = &q_chars[..q_len];
            let mask32 = 1u32 << (q_len - 1);

            let mut scored: Vec<(usize, &str)> = Vec::new();
            let min_len = target_len.saturating_sub(2).max(1);
            let max_len = (target_len + 2).min(MAX_SUGGEST_STEM_LEN);
            for cand_len in min_len..=max_len {
                #[allow(clippy::cast_possible_truncation)]
                let bucket_key = (first, cand_len as u8);
                if let Some(bucket) = self.stems_by_first_len.get(&bucket_key) {
                    for stem in bucket {
                        let s: &str = stem;
                        let dist = if lower_is_ascii && s.is_ascii() {
                            myers_ascii_max2(&peq_ascii64, lower_bytes.len(), mask64, s.as_bytes())
                        } else {
                            myers_str_max2(q_slice, &peq_ascii32, mask32, s)
                        };
                        if let Some(d) = dist {
                            scored.push((d, s));
                        }
                    }
                }
                if let Some(cap_bucket) = self.cap_stems_by_first_len.get(&bucket_key) {
                    for (lower_stem, orig_stem) in cap_bucket {
                        let ls: &str = lower_stem;
                        let dist = if lower_is_ascii && ls.is_ascii() {
                            myers_ascii_max2(&peq_ascii64, lower_bytes.len(), mask64, ls.as_bytes())
                        } else {
                            myers_str_max2(q_slice, &peq_ascii32, mask32, ls)
                        };
                        if let Some(d) = dist {
                            scored.push((d, orig_stem));
                        }
                    }
                }
            }
            scored.sort_by_key(|&(d, s)| (d, s));
            for (_, s) in scored {
                if push_if_valid(s, &mut out) {
                    break;
                }
            }
        }

        out
    }
}

fn parse_compound_rule(spec: &str) -> Vec<CompoundTerm> {
    let mut terms = Vec::new();
    let mut it = spec.chars().peekable();
    while let Some(ch) = it.next() {
        let flag = if ch == '(' {
            let mut inner = None;
            for c in it.by_ref() {
                if c == ')' {
                    break;
                }
                if inner.is_none() {
                    inner = Some(c);
                }
            }
            let Some(f) = inner else {
                continue;
            };
            f
        } else if ch == '*' || ch == '?' {
            continue;
        } else {
            ch
        };
        let quant = match it.peek().copied() {
            Some('*') => {
                it.next();
                CompoundQuant::ZeroOrMore
            }
            Some('?') => {
                it.next();
                CompoundQuant::ZeroOrOne
            }
            _ => CompoundQuant::One,
        };
        terms.push(CompoundTerm { flag, quant });
    }
    terms
}

fn parse_map_group(spec: &str) -> Vec<String> {
    let mut group: Vec<String> = Vec::new();
    let mut it = spec.chars();
    while let Some(ch) = it.next() {
        let item = if ch == '(' {
            let mut multi = String::new();
            for c in it.by_ref() {
                if c == ')' {
                    break;
                }
                multi.push(c);
            }
            if multi.is_empty() {
                continue;
            }
            multi
        } else {
            ch.to_string()
        };
        if !group.contains(&item) {
            group.push(item);
        }
    }
    group
}

fn parse_condition(cond: &str) -> Vec<CondAtom> {
    if cond == "." {
        return Vec::new();
    }
    let mut atoms = Vec::new();
    let chars: Vec<char> = cond.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '.' => {
                atoms.push(CondAtom::Any);
                i += 1;
            }
            '[' => {
                i += 1;
                let negated = chars.get(i) == Some(&'^');
                if negated {
                    i += 1;
                }
                let mut set = Vec::new();
                while i < chars.len() && chars[i] != ']' {
                    set.push(chars[i]);
                    i += 1;
                }
                if i < chars.len() && chars[i] == ']' {
                    i += 1;
                }
                atoms.push(CondAtom::Set(set, negated));
            }
            c => {
                atoms.push(CondAtom::Char(c));
                i += 1;
            }
        }
    }
    atoms
}

#[inline]
fn matches_atom(ch: char, atom: &CondAtom) -> bool {
    match atom {
        CondAtom::Any => true,
        CondAtom::Char(c) => ch == *c,
        CondAtom::Set(set, negated) => {
            let hit = set.contains(&ch);
            if *negated { !hit } else { hit }
        }
    }
}

/// Zero-allocation suffix condition matcher iterating from the end of `stem`.
#[inline]
fn matches_suffix_cond(stem: &str, cond: &[CondAtom]) -> bool {
    if cond.is_empty() {
        return true;
    }
    let mut it = stem.chars().rev();
    for atom in cond.iter().rev() {
        let Some(ch) = it.next() else {
            return false;
        };
        if !matches_atom(ch, atom) {
            return false;
        }
    }
    true
}

#[inline]
fn matches_prefix_cond(stem: &str, cond: &[CondAtom]) -> bool {
    if cond.is_empty() {
        return true;
    }
    let mut it = stem.chars();
    for atom in cond {
        let Some(ch) = it.next() else {
            return false;
        };
        if !matches_atom(ch, atom) {
            return false;
        }
    }
    true
}

#[inline]
fn is_all_upper_ascii(bytes: &[u8]) -> bool {
    let mut has_alpha = false;
    for &b in bytes {
        if b.is_ascii_alphabetic() {
            has_alpha = true;
            if !b.is_ascii_uppercase() {
                return false;
            }
        }
    }
    has_alpha
}

fn is_all_upper(s: &str) -> bool {
    let mut has_alpha = false;
    for ch in s.chars() {
        if ch.is_alphabetic() {
            has_alpha = true;
            if !ch.is_uppercase() {
                return false;
            }
        }
    }
    has_alpha
}

fn is_title_case(s: &str) -> bool {
    let mut it = s.chars();
    let Some(first) = it.next() else {
        return false;
    };
    first.is_uppercase() && it.any(char::is_lowercase)
}

#[inline]
fn fill_title_case_if_lower(s: &str, out: &mut String) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    if s.is_ascii() {
        if !bytes[0].is_ascii_lowercase() {
            return false;
        }
        out.clear();
        out.push(bytes[0].to_ascii_uppercase() as char);
        out.push_str(&s[1..]);
        return true;
    }
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_lowercase() {
        return false;
    }
    out.clear();
    for uc in first.to_uppercase() {
        out.push(uc);
    }
    out.push_str(chars.as_str());
    *out != s
}

fn to_title_case(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    if let Some(first) = it.next() {
        for uc in first.to_uppercase() {
            out.push(uc);
        }
        out.push_str(it.as_str());
    }
    out
}

/// Myers' 64-bit bit-parallel unit-cost Levenshtein edit distance with threshold `<= 2`.
///
/// Precomputing `peq` and `mask = 1 << (m - 1)` once per query eliminates inner matrix loops,
/// DP row buffers, and branches across all candidate dictionary stems.
#[inline]
fn myers_ascii_max2(peq: &[u64; 256], m: usize, mask: u64, b: &[u8]) -> Option<usize> {
    let mut pv = !0u64;
    let mut mv = 0u64;
    let mut score = m;
    for &ch in b {
        let eq = peq[usize::from(ch)];
        let xv = eq | mv;
        let xh = (((eq & pv).wrapping_add(pv)) ^ pv) | eq;
        let ph = mv | !(xh | pv);
        let mh = pv & xh;
        if (ph & mask) != 0 {
            score += 1;
        } else if (mh & mask) != 0 {
            score -= 1;
        }
        let ph_sh = (ph << 1) | 1;
        pv = (mh << 1) | !(xv | ph_sh);
        mv = ph_sh & xv;
    }
    (score <= 2).then_some(score)
}

/// Myers' 32-bit bit-parallel Levenshtein edit distance `<= 2` for UTF-8 strings (`m <= 24`).
#[inline]
fn myers_str_max2(q_chars: &[char], peq_ascii: &[u32; 128], mask: u32, b: &str) -> Option<usize> {
    let mut pv = !0u32;
    let mut mv = 0u32;
    let mut score = q_chars.len();
    for ch in b.chars() {
        let eq = if ch.is_ascii() {
            peq_ascii[ch as usize]
        } else {
            let mut e = 0u32;
            for (i, &qc) in q_chars.iter().enumerate() {
                if qc == ch {
                    e |= 1u32 << i;
                }
            }
            e
        };
        let xv = eq | mv;
        let xh = (((eq & pv).wrapping_add(pv)) ^ pv) | eq;
        let ph = mv | !(xh | pv);
        let mh = pv & xh;
        if (ph & mask) != 0 {
            score += 1;
        } else if (mh & mask) != 0 {
            score -= 1;
        }
        let ph_sh = (ph << 1) | 1;
        pv = (mh << 1) | !(xv | ph_sh);
        mv = ph_sh & xv;
    }
    (score <= 2).then_some(score)
}

#[cfg(test)]
mod tests {
    use super::HunspellDict;

    #[test]
    fn suggest_matches_capitalized_stems_for_wednesday_and_london() {
        let dict = HunspellDict::from_str("", "3\nWednesday\nLondon\nAmerica\n");
        let wed = dict.suggest("Wednesay", 5);
        assert!(
            wed.iter().any(|s| s == "Wednesday"),
            "expected 'Wednesday' for 'Wednesay', got {wed:?}"
        );
        // Distance-2 capitalized stem must also hit Step 5 without extra case-mismatch penalty,
        // even when queried in lowercase (`wednsay` -> `Wednesday` via `+e`, `+d`).
        let wed_d2 = dict.suggest("wednsay", 5);
        assert!(
            wed_d2.iter().any(|s| s == "Wednesday"),
            "expected 'Wednesday' for 'wednsay', got {wed_d2:?}"
        );
        // Lowercase typo of proper noun suggests properly capitalized stem.
        let lon = dict.suggest("londn", 5);
        assert!(
            lon.iter().any(|s| s == "London"),
            "expected 'London' for 'londn', got {lon:?}"
        );
    }

    #[test]
    fn myers_bit_parallel_matches_dp_reference() {
        fn dp_max2(a: &str, b: &str) -> Option<usize> {
            let ac: Vec<char> = a.chars().collect();
            let bc: Vec<char> = b.chars().collect();
            let mut prev: Vec<usize> = (0..=bc.len()).collect();
            let mut curr = vec![0usize; bc.len() + 1];
            for &ca in &ac {
                curr[0] = prev[0] + 1;
                for (j, &cb) in bc.iter().enumerate() {
                    let cost = usize::from(ca != cb);
                    curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
                }
                std::mem::swap(&mut prev, &mut curr);
            }
            let d = prev[bc.len()];
            (d <= 2).then_some(d)
        }

        let pairs = [
            ("a", "a"),
            ("a", "b"),
            ("a", "ab"),
            ("ab", "ba"),
            ("speling", "spelling"),
            ("speling", "speeling"),
            ("speling", "peeling"),
            ("wednsay", "wednesday"),
            ("abcdefghijklmnopqrstuvwx", "abcdefghijklmnopqrstuvwy"),
            ("đầux", "đầu"),
            ("đầux", "đâu"),
            ("đầux", "đấuy"),
            ("đầux", "hoà"),
        ];
        for (a, b) in pairs {
            let expected = dp_max2(a, b);
            let q: Vec<char> = a.chars().collect();
            let mut peq32 = [0u32; 128];
            for (i, &c) in q.iter().enumerate() {
                if c.is_ascii() {
                    peq32[c as usize] |= 1u32 << i;
                }
            }
            let mask32 = 1u32 << (q.len() - 1);
            assert_eq!(
                super::myers_str_max2(&q, &peq32, mask32, b),
                expected,
                "myers_str_max2 mismatch for ({a}, {b})"
            );
            if a.is_ascii() && b.is_ascii() {
                let mut peq64 = [0u64; 256];
                for (i, &ch) in a.as_bytes().iter().enumerate() {
                    peq64[usize::from(ch)] |= 1u64 << i;
                }
                let mask64 = 1u64 << (a.len() - 1);
                assert_eq!(
                    super::myers_ascii_max2(&peq64, a.len(), mask64, b.as_bytes()),
                    expected,
                    "myers_ascii_max2 mismatch for ({a}, {b})"
                );
            }
        }
    }
}
