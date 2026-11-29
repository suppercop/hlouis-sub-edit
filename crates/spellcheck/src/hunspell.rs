//! Pure-Rust Hunspell-compatible `.aff` + `.dic` dictionary parser, checker, and suggester.

use crate::nfc::to_nfc;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::Path;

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
    stems: HashMap<String, String>,
    prefixes: Vec<AffixRule>,
    suffixes: Vec<AffixRule>,
    iconv: Vec<(String, String)>,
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

        let mut lines = dic.lines();
        let cap = lines
            .next()
            .and_then(|l| l.trim().parse::<usize>().ok())
            .unwrap_or(1024);
        let mut stems = HashMap::with_capacity(cap);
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

        Self {
            stems,
            prefixes,
            suffixes,
            iconv,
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

    fn normalize(&self, word: &str) -> String {
        let mut s = to_nfc(word).into_owned();
        for (from, to) in &self.iconv {
            if s.contains(from.as_str()) {
                s = s.replace(from.as_str(), to.as_str());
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
        let lower = norm.to_lowercase();
        if lower != norm && self.check_exact_case(&lower) {
            return true;
        }
        if is_all_upper(&norm) {
            let titled = to_title_case(&lower);
            if titled != norm && titled != lower && self.check_exact_case(&titled) {
                return true;
            }
        }
        false
    }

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
        for sfx in &self.suffixes {
            if let Some(stem) = strip_suffix_rule(word, sfx) {
                if self.is_valid_stem(&stem, Some(sfx.flag)) {
                    return true;
                }
                if sfx.cross_product {
                    for pfx in &self.prefixes {
                        if !pfx.cross_product {
                            continue;
                        }
                        if let Some(base) = strip_prefix_rule(&stem, pfx)
                            && let Some(flags) = self.stems.get(&base)
                            && flags.contains(sfx.flag)
                            && flags.contains(pfx.flag)
                        {
                            return true;
                        }
                    }
                }
            }
        }
        for pfx in &self.prefixes {
            if let Some(stem) = strip_prefix_rule(word, pfx)
                && self.is_valid_stem(&stem, Some(pfx.flag))
            {
                return true;
            }
        }
        false
    }

    fn is_suggestable(&self, word: &str) -> bool {
        if !self.check(word) {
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

        let mut seen: HashSet<String> = HashSet::new();
        let mut out: Vec<String> = Vec::with_capacity(max_suggestions);

        let mut push_if_valid = |cand: &str, out: &mut Vec<String>| -> bool {
            if out.len() >= max_suggestions {
                return true;
            }
            if cand.is_empty() || !self.is_suggestable(cand) {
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

        for i in 0..chars.len() {
            let mut s = String::with_capacity(lower.len());
            for (j, &c) in chars.iter().enumerate() {
                if j != i {
                    s.push(c);
                }
            }
            if push_if_valid(&s, &mut out) {
                return out;
            }
        }

        for i in 0..chars.len().saturating_sub(1) {
            let mut swapped = chars.clone();
            swapped.swap(i, i + 1);
            let s: String = swapped.into_iter().collect();
            if push_if_valid(&s, &mut out) {
                return out;
            }
        }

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
                let mut replaced = chars.clone();
                replaced[i] = tc;
                let s: String = replaced.into_iter().collect();
                if push_if_valid(&s, &mut out) {
                    return out;
                }
            }
        }

        for i in 0..=chars.len() {
            for &tc in try_set.iter().take(28) {
                let mut ins = String::with_capacity(lower.len() + tc.len_utf8());
                for &c in &chars[..i] {
                    ins.push(c);
                }
                ins.push(tc);
                for &c in &chars[i..] {
                    ins.push(c);
                }
                if push_if_valid(&ins, &mut out) {
                    return out;
                }
            }
        }

        if out.len() < max_suggestions && chars.len() <= 24 {
            let target_len = chars.len();
            let first = chars.first().copied();
            let mut scored: Vec<(usize, &str)> = Vec::new();
            for stem in self.stems.keys() {
                let sc: Vec<char> = stem.chars().collect();
                if sc.len().abs_diff(target_len) > 2 {
                    continue;
                }
                if first.is_some() && sc.first().copied() != first {
                    continue;
                }
                let d = levenshtein(&chars, &sc);
                if d <= 2 {
                    scored.push((d, stem.as_str()));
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

fn matches_suffix_cond(stem: &str, cond: &[CondAtom]) -> bool {
    if cond.is_empty() {
        return true;
    }
    let sc: Vec<char> = stem.chars().collect();
    if sc.len() < cond.len() {
        return false;
    }
    let start = sc.len() - cond.len();
    for (i, atom) in cond.iter().enumerate() {
        if !matches_atom(sc[start + i], atom) {
            return false;
        }
    }
    true
}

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

fn strip_suffix_rule(word: &str, rule: &AffixRule) -> Option<String> {
    let base = word.strip_suffix(rule.add.as_str())?;
    let mut stem = String::with_capacity(base.len() + rule.strip.len());
    stem.push_str(base);
    stem.push_str(&rule.strip);
    if matches_suffix_cond(&stem, &rule.cond) {
        Some(stem)
    } else {
        None
    }
}

fn strip_prefix_rule(word: &str, rule: &AffixRule) -> Option<String> {
    let base = word.strip_prefix(rule.add.as_str())?;
    let mut stem = String::with_capacity(rule.strip.len() + base.len());
    stem.push_str(&rule.strip);
    stem.push_str(base);
    if matches_prefix_cond(&stem, &rule.cond) {
        Some(stem)
    } else {
        None
    }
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

fn levenshtein(a: &[char], b: &[char]) -> usize {
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0usize; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}
