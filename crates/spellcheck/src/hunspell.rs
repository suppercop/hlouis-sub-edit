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

/// Pure-Rust Hunspell dictionary loaded from `.aff` and `.dic` files or embedded strings.
#[derive(Debug, Clone)]
pub struct HunspellDict {
    stems: FastStemMap,
    /// Stems (length <= 26 chars) grouped by `(first_char, char_len)` for O(bucket) edit-distance-2
    /// suggestion lookup instead of scanning all dictionary stems.
    stems_by_first_len: SuggestBucketMap,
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
    rep: Vec<(String, String)>,
    try_chars: Vec<char>,
    nosuggest_flag: Option<char>,
    onlyincompound_flag: Option<char>,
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
            n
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
        for stem in stems.keys() {
            let Some(first) = stem.chars().next() else {
                continue;
            };
            let char_len = if stem.is_ascii() {
                stem.len()
            } else {
                stem.chars().count()
            };
            if char_len <= MAX_SUGGEST_STEM_LEN {
                #[allow(clippy::cast_possible_truncation)]
                let key = (first, char_len as u8);
                stems_by_first_len
                    .entry(key)
                    .or_default()
                    .push(stem.as_str().into());
            }
        }

        let iconv_all_non_ascii = iconv.iter().all(|(from, _)| !from.is_ascii());

        Self {
            stems,
            stems_by_first_len,
            prefixes,
            suffixes,
            suffixes_by_last_byte,
            empty_add_suffixes,
            prefixes_by_first_byte,
            empty_add_prefixes,
            iconv,
            iconv_all_non_ascii,
            rep,
            try_chars,
            nosuggest_flag,
            onlyincompound_flag,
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
        if self.suffixes.is_empty() && self.prefixes.is_empty() {
            return false;
        }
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

    /// Produces up to `max_suggestions` spelling suggestions for `word`.
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn suggest(&self, word: &str, max_suggestions: usize) -> Vec<String> {
        if max_suggestions == 0 || word.is_empty() {
            return Vec::new();
        }
        let norm = self.normalize(word);
        let lower = norm.to_lowercase();
        let preserve_title = is_title_case(&norm);
        let preserve_upper = is_all_upper(&norm) && norm.chars().count() > 1;

        let mut seen: HashSet<String> = HashSet::with_capacity(max_suggestions * 2);
        let mut out: Vec<String> = Vec::with_capacity(max_suggestions);

        let mut push_if_valid = |cand: &str, out: &mut Vec<String>| -> bool {
            if out.len() >= max_suggestions {
                return true;
            }
            if cand.is_empty() || !self.is_suggestable_lower(cand) {
                return false;
            }
            let formatted = if preserve_upper {
                cand.to_uppercase()
            } else if preserve_title {
                to_title_case(cand)
            } else {
                cand.to_owned()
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

        // 5. Edit-distance <= 2 fallback over stems indexed by `(first_char, char_len)`.
        if out.len() < max_suggestions
            && chars.len() <= 24
            && let Some(&first) = chars.first()
        {
            let target_len = chars.len();
            let lower_is_ascii = lower.is_ascii();
            let lower_bytes = lower.as_bytes();
            let mut scored: Vec<(usize, &str)> = Vec::new();
            let mut sc: Vec<char> = Vec::with_capacity(32);
            let mut prev: Vec<usize> = Vec::with_capacity(32);
            let mut curr: Vec<usize> = Vec::with_capacity(32);
            let min_len = target_len.saturating_sub(2).max(1);
            let max_len = (target_len + 2).min(MAX_SUGGEST_STEM_LEN);
            for cand_len in min_len..=max_len {
                #[allow(clippy::cast_possible_truncation)]
                let Some(bucket) = self.stems_by_first_len.get(&(first, cand_len as u8)) else {
                    continue;
                };
                for stem in bucket {
                    let s: &str = stem;
                    let dist = if lower_is_ascii && s.is_ascii() {
                        levenshtein_bytes_max2(lower_bytes, s.as_bytes())
                    } else {
                        sc.clear();
                        sc.extend(s.chars());
                        levenshtein_reuse_max2(&chars, &sc, &mut prev, &mut curr)
                    };
                    if let Some(d) = dist {
                        scored.push((d, s));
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

/// Stack-allocated ASCII Levenshtein edit distance with early exit when distance > 2.
/// Caller guarantees `b.len() <= MAX_SUGGEST_STEM_LEN` (26).
#[inline]
fn levenshtein_bytes_max2(a: &[u8], b: &[u8]) -> Option<usize> {
    let blen = b.len();
    let mut prev = [0u8; MAX_SUGGEST_STEM_LEN + 1];
    let mut curr = [0u8; MAX_SUGGEST_STEM_LEN + 1];
    for (j, slot) in prev[..=blen].iter_mut().enumerate() {
        #[allow(clippy::cast_possible_truncation)]
        {
            *slot = j as u8;
        }
    }
    for (i, &ca) in a.iter().enumerate() {
        #[allow(clippy::cast_possible_truncation)]
        let row_init = (i + 1) as u8;
        curr[0] = row_init;
        let mut row_min = row_init;
        for (j, &cb) in b.iter().enumerate() {
            let cost = u8::from(ca != cb);
            let v = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
            curr[j + 1] = v;
            if v < row_min {
                row_min = v;
            }
        }
        if row_min > 2 {
            return None;
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    let d = usize::from(prev[blen]);
    (d <= 2).then_some(d)
}

/// Levenshtein edit distance with early exit when the distance strictly exceeds 2.
fn levenshtein_reuse_max2(
    a: &[char],
    b: &[char],
    prev: &mut Vec<usize>,
    curr: &mut Vec<usize>,
) -> Option<usize> {
    let blen = b.len();
    prev.clear();
    prev.extend(0..=blen);
    curr.resize(blen + 1, 0);
    for (i, &ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        let mut row_min = curr[0];
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            let v = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
            curr[j + 1] = v;
            if v < row_min {
                row_min = v;
            }
        }
        if row_min > 2 {
            return None;
        }
        std::mem::swap(prev, curr);
    }
    let d = prev[blen];
    (d <= 2).then_some(d)
}
