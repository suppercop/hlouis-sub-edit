//! Pure-logic missing-font and missing-glyph checker for ASS subtitle scripts.
//!
//! Collects every `(family, weight, italic)` font actually rendered by active `Dialogue` lines
//! (honoring styles in use, `\fn`, `\b`, `\i`, `\r`, and `\rStyleName`, while ignoring `Comment`
//! lines, unused styles, and `\p>0` vector drawings) along with the lines and glyphs per font,
//! plus embedded `[Fonts]` attachment discovery.
//! Platform font queries (e.g. Windows DirectWrite) implement [`FontProvider`].

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use ass_core::{AssStyle, EventKind, ScriptFile, Section};
use std::collections::{BTreeSet, HashMap};

/// Normal OpenType / CSS font weight.
pub const WEIGHT_NORMAL: u16 = 400;
/// Bold OpenType / CSS font weight.
pub const WEIGHT_BOLD: u16 = 700;

/// Canonical font identity (family + OpenType weight + italic flag).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FontSpec {
    /// Font family name with any leading ASS `@` vertical-writing marker stripped.
    pub family: String,
    /// OpenType weight (`400` normal, `700` bold, or explicit `\b100..=900`).
    pub weight: u16,
    pub italic: bool,
}

impl FontSpec {
    /// Creates a normalized [`FontSpec`].
    #[must_use]
    pub fn new(family: &str, weight: u16, italic: bool) -> Self {
        let trimmed = family.trim();
        let cleaned = trimmed.strip_prefix('@').unwrap_or(trimmed);
        Self {
            family: cleaned.to_owned(),
            weight,
            italic,
        }
    }

    /// Builds a [`FontSpec`] from an [`AssStyle`].
    #[must_use]
    pub fn from_style(style: &AssStyle) -> Self {
        Self::new(
            style.fontname(),
            ass_bold_to_weight(style.bold()),
            style.italic() != 0,
        )
    }

    #[inline]
    fn matches(&self, family: &str, weight: u16, italic: bool) -> bool {
        self.weight == weight && self.italic == italic && self.family == family
    }
}

/// Aggregated usage of a single [`FontSpec`] across a script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FontUsage {
    pub spec: FontSpec,
    /// 0-based logical event indices where this font renders visible text.
    pub lines: BTreeSet<usize>,
    /// Distinct non-control characters rendered with this font.
    pub glyphs: BTreeSet<char>,
}

/// Missing-glyph diagnostic for an installed font.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingGlyphReport {
    pub spec: FontSpec,
    pub missing: Vec<char>,
    pub lines: BTreeSet<usize>,
}

/// Explicit diagnostics so a font check never "succeeds" silently with nothing checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FontCheckWarning {
    /// The script has no `[Events]` section, so no font could be checked.
    NoEventsSection,
    /// No active `Dialogue` line rendered any text, so no font could be checked.
    NoRenderedText,
    /// A dialogue line references a style that is not defined; the default style's font was assumed.
    UnknownStyle {
        /// 0-based logical event index.
        line: usize,
        style: String,
    },
}

impl std::fmt::Display for FontCheckWarning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoEventsSection => {
                write!(
                    f,
                    "the script has no [Events] section; no fonts were checked"
                )
            }
            Self::NoRenderedText => write!(
                f,
                "no dialogue line contains visible text; no fonts were checked"
            ),
            Self::UnknownStyle { line, style } => write!(
                f,
                "line {} uses undefined style `{style}`; the default style's font was assumed",
                line + 1
            ),
        }
    }
}

/// Result of checking a script's used fonts against a [`FontProvider`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FontCheckReport {
    /// All fonts used by the script.
    pub used_fonts: Vec<FontUsage>,
    /// Fonts not installed according to the provider.
    pub missing_fonts: Vec<FontUsage>,
    /// Installed fonts that are missing one or more glyphs required by the script.
    pub missing_glyphs: Vec<MissingGlyphReport>,
    /// Diagnostics the UI must show (empty script, undefined styles, ...).
    pub warnings: Vec<FontCheckWarning>,
}

impl FontCheckReport {
    /// `false` when nothing could be checked (see [`FontCheckReport::warnings`]); a report that
    /// is "clean" but not conclusive must not be shown as "all fonts OK".
    #[must_use]
    pub fn is_conclusive(&self) -> bool {
        !self.used_fonts.is_empty()
    }

    /// Returns `true` if every used font is installed and covers all required glyphs.
    #[must_use]
    pub const fn is_clean(&self) -> bool {
        self.missing_fonts.is_empty() && self.missing_glyphs.is_empty()
    }
}

/// Platform-agnostic font availability and glyph-coverage provider (implemented by DirectWrite on Windows).
pub trait FontProvider {
    /// Returns `true` if a font matching `spec` is installed.
    fn has_font(&self, spec: &FontSpec) -> bool;

    /// Returns any characters from `glyphs` not covered by the installed `spec`.
    fn missing_glyphs(&self, spec: &FontSpec, glyphs: &BTreeSet<char>) -> Vec<char>;
}

/// Collects embedded font attachment filenames declared in `[Fonts]` sections (`fontname: ...`)
/// of an ASS script (matching Aegisub 3.5.1's embedded attachment handling).
#[must_use]
pub fn collect_attached_fonts(script: &ScriptFile) -> Vec<String> {
    let mut attached = Vec::new();
    for sec in &script.sections {
        if let Section::Fonts(raw) = sec {
            for line in &raw.lines {
                let trimmed = line.trim();
                if let Some((prefix, rest)) = trimmed.split_once(':')
                    && prefix.trim().eq_ignore_ascii_case("fontname")
                {
                    let name = rest.trim();
                    if !name.is_empty() {
                        attached.push(name.to_owned());
                    }
                }
            }
        }
    }
    attached
}

/// Returns `true` if `spec`'s family name matches any embedded `[Fonts]` attachment filename
/// (ignoring case, spaces/hyphens/underscores, and Aegisub's `_0` / `_B` / `_I` / style suffixes,
/// without falsely matching distinct families that share a prefix like `"Arial"` vs `"ArialNarrow"`).
#[must_use]
pub fn is_font_attached(spec: &FontSpec, attached_files: &[String]) -> bool {
    let norm_family = normalize_font_key(&spec.family);
    if norm_family.is_empty() {
        return false;
    }
    attached_files.iter().any(|file| {
        let stem = file
            .rsplit_once('.')
            .map_or(file.as_str(), |(base, _)| base);
        let norm_file = normalize_font_key(stem);
        if norm_file == norm_family {
            return true;
        }
        let Some(rest) = norm_file.strip_prefix(&norm_family) else {
            return false;
        };
        is_attachment_style_suffix(rest)
    })
}

fn is_attachment_style_suffix(rest: &str) -> bool {
    let trimmed = rest.trim_end_matches(|ch: char| ch.is_ascii_digit());
    if trimmed.is_empty() {
        return true;
    }
    matches!(
        trimmed,
        "b" | "i"
            | "bi"
            | "ib"
            | "r"
            | "reg"
            | "regular"
            | "normal"
            | "roman"
            | "book"
            | "bold"
            | "italic"
            | "oblique"
            | "bolditalic"
            | "boldoblique"
            | "semibold"
            | "semibolditalic"
            | "demibold"
            | "demibolditalic"
            | "extrabold"
            | "extrabolditalic"
            | "ultrabold"
            | "ultrabolditalic"
            | "medium"
            | "mediumitalic"
            | "light"
            | "lightitalic"
            | "extralight"
            | "extralightitalic"
            | "ultralight"
            | "ultralightitalic"
            | "thin"
            | "thinitalic"
            | "black"
            | "blackitalic"
            | "heavy"
            | "heavyitalic"
    )
}

fn normalize_font_key(s: &str) -> String {
    s.chars()
        .filter(|ch| ch.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Collects every font actually used by active `Dialogue` lines in `script`, along with the
/// logical line indices and distinct glyphs rendered with each font.
#[must_use]
pub fn collect_used_fonts(script: &ScriptFile) -> Vec<FontUsage> {
    collect_used_fonts_with_warnings(script).0
}

struct StyleIndex<'a> {
    specs: Vec<FontSpec>,
    exact: HashMap<&'a str, usize>,
    lower: HashMap<String, usize>,
    default_spec: FontSpec,
}

impl<'a> StyleIndex<'a> {
    fn from_script(script: &'a ScriptFile) -> Self {
        let mut specs = Vec::new();
        let mut exact = HashMap::new();
        let mut lower = HashMap::new();
        let mut default_spec = FontSpec::new("Arial", WEIGHT_NORMAL, false);
        if let Some(styles_sec) = script.styles_section() {
            for (i, st) in styles_sec.styles().enumerate() {
                let spec = FontSpec::from_style(st);
                if i == 0 || st.name().eq_ignore_ascii_case("Default") {
                    default_spec = spec.clone();
                }
                let idx = specs.len();
                specs.push(spec);
                exact.insert(st.name(), idx);
                lower.insert(st.name().to_lowercase(), idx);
            }
        }
        Self {
            specs,
            exact,
            lower,
            default_spec,
        }
    }

    fn lookup(&self, name: &str) -> Option<usize> {
        if let Some(&idx) = self.exact.get(name) {
            return Some(idx);
        }
        self.lower.get(&name.to_lowercase()).copied()
    }
}

/// Like [`collect_used_fonts`] but also returns the diagnostics (undefined styles, nothing to check).
#[must_use]
pub fn collect_used_fonts_with_warnings(
    script: &ScriptFile,
) -> (Vec<FontUsage>, Vec<FontCheckWarning>) {
    let mut warnings = Vec::new();
    let styles = StyleIndex::from_script(script);

    let Some(events_sec) = script.events_section() else {
        warnings.push(FontCheckWarning::NoEventsSection);
        return (Vec::new(), warnings);
    };

    let mut table = UsageTable::new();
    let mut last_ev_style: Option<&str> = None;
    let mut last_base_idx: Option<usize> = None;
    let mut last_is_unknown = false;
    let mut last_usage_idx: Option<usize> = None;

    for (line_idx, ev) in events_sec.events().enumerate() {
        if ev.kind() != EventKind::Dialogue {
            continue;
        }
        let text = ev.text();
        if text.is_empty() {
            continue;
        }

        let raw_style = ev.style();
        let (base_spec, is_unknown, style_name_for_warn) = if last_ev_style == Some(raw_style) {
            let spec = last_base_idx.map_or(&styles.default_spec, |i| &styles.specs[i]);
            (
                spec,
                last_is_unknown,
                raw_style.strip_prefix('*').unwrap_or(raw_style),
            )
        } else {
            let style_name = raw_style.strip_prefix('*').unwrap_or(raw_style);
            let found_idx = styles.lookup(style_name);
            last_ev_style = Some(raw_style);
            last_base_idx = found_idx;
            last_is_unknown = found_idx.is_none();
            last_usage_idx = None;
            let spec = found_idx.map_or(&styles.default_spec, |i| &styles.specs[i]);
            (spec, found_idx.is_none(), style_name)
        };

        if is_unknown {
            warnings.push(FontCheckWarning::UnknownStyle {
                line: line_idx,
                style: style_name_for_warn.to_owned(),
            });
        }

        scan_dialogue_line(
            text,
            base_spec,
            &styles,
            line_idx,
            &mut last_usage_idx,
            &mut table,
            &mut warnings,
        );
    }

    if table.is_empty() {
        warnings.push(FontCheckWarning::NoRenderedText);
    }
    (table.into_sorted_usages(), warnings)
}

#[inline]
fn scan_dialogue_line<'a>(
    text: &'a str,
    base_spec: &'a FontSpec,
    styles: &'a StyleIndex<'_>,
    line_idx: usize,
    last_usage_idx: &mut Option<usize>,
    table: &mut UsageTable,
    warnings: &mut Vec<FontCheckWarning>,
) {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut masks = [0u64; 2];
    let mut i = 0usize;
    while i < len {
        let b = bytes[i];
        if b < 0x80 {
            if b == b'{' || b == b'\\' {
                break;
            }
            if (0x20..0x7F).contains(&b) {
                masks[(b >> 6) as usize] |= 1u64 << (b & 63);
            }
            i += 1;
        } else {
            break;
        }
    }

    if i == len {
        if (masks[0] | masks[1]) != 0 {
            let idx = *last_usage_idx.get_or_insert_with(|| {
                table.get_or_insert_idx(&base_spec.family, base_spec.weight, base_spec.italic)
            });
            let acc = table.get_mut_by_idx(idx);
            acc.ascii_masks[0] |= masks[0];
            acc.ascii_masks[1] |= masks[1];
            acc.record_line(line_idx);
        }
        return;
    }

    if bytes[i] == b'{' {
        if (masks[0] | masks[1]) != 0 {
            let idx = *last_usage_idx.get_or_insert_with(|| {
                table.get_or_insert_idx(&base_spec.family, base_spec.weight, base_spec.italic)
            });
            let acc = table.get_mut_by_idx(idx);
            acc.ascii_masks[0] |= masks[0];
            acc.ascii_masks[1] |= masks[1];
            acc.record_line(line_idx);
        }
        scan_override_line(text, i, base_spec, styles, line_idx, table, warnings);
    } else if let Some(rel_brace) = find_byte(&bytes[i..], b'{') {
        let first_brace = i + rel_brace;
        record_plain_segment(
            &text[..first_brace],
            &base_spec.family,
            base_spec.weight,
            base_spec.italic,
            line_idx,
            table,
        );
        scan_override_line(
            text,
            first_brace,
            base_spec,
            styles,
            line_idx,
            table,
            warnings,
        );
    } else {
        record_plain_segment_from(
            text,
            i,
            masks,
            &base_spec.family,
            base_spec.weight,
            base_spec.italic,
            line_idx,
            table,
        );
    }
}

#[inline]
fn find_byte(haystack: &[u8], needle: u8) -> Option<usize> {
    haystack.iter().position(|&b| b == needle)
}

fn scan_override_line<'a>(
    text: &'a str,
    first_brace: usize,
    base_spec: &'a FontSpec,
    styles: &'a StyleIndex<'_>,
    line_idx: usize,
    table: &mut UsageTable,
    warnings: &mut Vec<FontCheckWarning>,
) {
    let mut active_family: &'a str = &base_spec.family;
    let mut active_weight = base_spec.weight;
    let mut active_italic = base_spec.italic;
    let mut current_style: &'a FontSpec = base_spec;
    let mut drawing_level: u32 = 0;
    let mut extra_specs: Vec<(&'a str, u16, bool)> = Vec::new();

    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut pos = first_brace;

    while pos < len {
        if bytes[pos] == b'{' {
            pos = scan_override_block(
                text,
                pos + 1,
                &mut active_family,
                &mut active_weight,
                &mut active_italic,
                &mut current_style,
                base_spec,
                styles,
                &mut drawing_level,
                line_idx,
                warnings,
                &mut extra_specs,
            );
        } else {
            let next_brace = find_byte(&bytes[pos..], b'{').map_or(len, |rel| pos + rel);
            if drawing_level == 0 {
                let segment = &text[pos..next_brace];
                let had_visible = record_plain_segment(
                    segment,
                    active_family,
                    active_weight,
                    active_italic,
                    line_idx,
                    table,
                );
                if had_visible && !extra_specs.is_empty() {
                    record_extra_plain_segments(segment, &extra_specs, line_idx, table);
                }
            }
            pos = next_brace;
        }
    }
}

#[cold]
fn record_extra_plain_segments(
    segment: &str,
    extra_specs: &[(&str, u16, bool)],
    line_idx: usize,
    table: &mut UsageTable,
) {
    for &(fam, wt, it) in extra_specs {
        let _ = record_plain_segment(segment, fam, wt, it, line_idx, table);
    }
}

/// Collects used fonts in `script` and checks availability and glyph coverage against `provider`
/// (treating embedded `[Fonts]` attachments matched via [`is_font_attached`] as available).
#[must_use]
pub fn check_fonts(script: &ScriptFile, provider: &dyn FontProvider) -> FontCheckReport {
    let (used_fonts, warnings) = collect_used_fonts_with_warnings(script);
    let mut attached_fonts = None;
    let mut missing_fonts = Vec::new();
    let mut missing_glyphs = Vec::new();

    for usage in &used_fonts {
        if provider.has_font(&usage.spec) {
            let missing = provider.missing_glyphs(&usage.spec, &usage.glyphs);
            if !missing.is_empty() {
                missing_glyphs.push(MissingGlyphReport {
                    spec: usage.spec.clone(),
                    missing,
                    lines: usage.lines.clone(),
                });
            }
        } else {
            let attached = attached_fonts.get_or_insert_with(|| collect_attached_fonts(script));
            if !is_font_attached(&usage.spec, attached) {
                missing_fonts.push(usage.clone());
            }
        }
    }

    FontCheckReport {
        used_fonts,
        missing_fonts,
        missing_glyphs,
        warnings,
    }
}

struct FontUsageAccum {
    lines: Vec<usize>,
    /// Branchless 128-bit ASCII bitmask split into two native `u64` words (`0..64`, `64..128`).
    ascii_masks: [u64; 2],
    /// Direct-mapped 64-slot cache for recently recorded non-ASCII characters to avoid
    /// repeated `BTreeSet` traversals on recurring CJK/Vietnamese/Cyrillic glyphs.
    non_ascii_cache: [char; 64],
    non_ascii: BTreeSet<char>,
}

impl Default for FontUsageAccum {
    fn default() -> Self {
        Self {
            lines: Vec::new(),
            ascii_masks: [0; 2],
            non_ascii_cache: ['\0'; 64],
            non_ascii: BTreeSet::new(),
        }
    }
}

impl FontUsageAccum {
    #[inline]
    fn record_line(&mut self, line_idx: usize) {
        if self.lines.last() != Some(&line_idx) {
            self.lines.push(line_idx);
        }
    }

    #[inline]
    fn record_non_ascii_char(&mut self, ch: char) {
        let slot = (ch as usize) & 63;
        if self.non_ascii_cache[slot] != ch {
            self.non_ascii_cache[slot] = ch;
            self.non_ascii.insert(ch);
        }
    }

    fn into_usage(mut self, spec: FontSpec) -> FontUsage {
        for (base, mut mask) in [(0u32, self.ascii_masks[0]), (64u32, self.ascii_masks[1])] {
            while mask != 0 {
                let bit = base + mask.trailing_zeros();
                mask &= mask - 1;
                if let Some(ch) = char::from_u32(bit) {
                    self.non_ascii.insert(ch);
                }
            }
        }
        let lines = self.lines.into_iter().collect();
        FontUsage {
            spec,
            lines,
            glyphs: self.non_ascii,
        }
    }
}

/// Compact flat-vector table of `(FontSpec, FontUsageAccum)` with 2-slot MRU caching.
/// Scripts typically use 1–16 distinct fonts (and frequently alternate between 2 fonts),
/// so a 2-slot MRU + linear scan in L1 cache beats `BTreeMap`.
struct UsageTable {
    entries: Vec<(FontSpec, FontUsageAccum)>,
    last_idx: usize,
    prev_idx: usize,
}

impl UsageTable {
    fn new() -> Self {
        Self {
            entries: Vec::with_capacity(8),
            last_idx: 0,
            prev_idx: 0,
        }
    }

    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[inline]
    fn get_or_insert_idx(&mut self, family: &str, weight: u16, italic: bool) -> usize {
        if let Some((spec, _)) = self.entries.get(self.last_idx)
            && spec.matches(family, weight, italic)
        {
            return self.last_idx;
        }
        if self.prev_idx != self.last_idx
            && let Some((spec, _)) = self.entries.get(self.prev_idx)
            && spec.matches(family, weight, italic)
        {
            std::mem::swap(&mut self.last_idx, &mut self.prev_idx);
            return self.last_idx;
        }
        for (idx, (spec, _)) in self.entries.iter().enumerate() {
            if spec.matches(family, weight, italic) {
                self.prev_idx = self.last_idx;
                self.last_idx = idx;
                return idx;
            }
        }
        let idx = self.entries.len();
        self.entries.push((
            FontSpec {
                family: family.to_owned(),
                weight,
                italic,
            },
            FontUsageAccum::default(),
        ));
        self.prev_idx = self.last_idx;
        self.last_idx = idx;
        idx
    }

    #[inline]
    fn get_or_insert(&mut self, family: &str, weight: u16, italic: bool) -> &mut FontUsageAccum {
        let idx = self.get_or_insert_idx(family, weight, italic);
        &mut self.entries[idx].1
    }

    #[inline]
    fn get_mut_by_idx(&mut self, idx: usize) -> &mut FontUsageAccum {
        &mut self.entries[idx].1
    }

    fn into_sorted_usages(mut self) -> Vec<FontUsage> {
        self.entries.sort_by(|a, b| a.0.cmp(&b.0));
        self.entries
            .into_iter()
            .map(|(spec, acc)| acc.into_usage(spec))
            .collect()
    }
}

/// Scans a plain text segment (outside `{...}` and with `drawing_level == 0`) in a single pass,
/// honoring `\N`, `\n`, and `\h` escapes, and only inserting into `table` if at least one visible
/// character is present.
fn record_plain_segment(
    segment: &str,
    family: &str,
    weight: u16,
    italic: bool,
    line_idx: usize,
    table: &mut UsageTable,
) -> bool {
    let bytes = segment.as_bytes();
    let len = bytes.len();
    if len == 0 {
        return false;
    }

    let mut masks = [0u64; 2];
    let mut i = 0usize;

    // Fast single-pass loop over plain ASCII prefix until hitting `\` or non-ASCII UTF-8.
    while i < len {
        let b = bytes[i];
        if b < 0x80 {
            if b == b'\\' {
                break;
            }
            if (0x20..0x7F).contains(&b) {
                masks[(b >> 6) as usize] |= 1u64 << (b & 63);
            }
            i += 1;
        } else {
            break;
        }
    }

    if i == len {
        if (masks[0] | masks[1]) != 0 {
            let acc = table.get_or_insert(family, weight, italic);
            acc.ascii_masks[0] |= masks[0];
            acc.ascii_masks[1] |= masks[1];
            acc.record_line(line_idx);
            return true;
        }
        return false;
    }

    record_plain_segment_from(segment, i, masks, family, weight, italic, line_idx, table)
}

#[allow(clippy::too_many_arguments)]
fn record_plain_segment_from(
    segment: &str,
    mut i: usize,
    prefix_masks: [u64; 2],
    family: &str,
    weight: u16,
    italic: bool,
    line_idx: usize,
    table: &mut UsageTable,
) -> bool {
    let bytes = segment.as_bytes();
    let len = bytes.len();

    let mut acc_idx: Option<usize> = if (prefix_masks[0] | prefix_masks[1]) != 0 {
        let idx = table.get_or_insert_idx(family, weight, italic);
        let acc = table.get_mut_by_idx(idx);
        acc.ascii_masks[0] |= prefix_masks[0];
        acc.ascii_masks[1] |= prefix_masks[1];
        acc.record_line(line_idx);
        Some(idx)
    } else {
        None
    };

    let mut tail_masks = [0u64; 2];
    while i < len {
        let b = bytes[i];
        if b == b'\\' && i + 1 < len {
            match bytes[i + 1] {
                b'N' | b'n' => {
                    i += 2;
                    continue;
                }
                b'h' => {
                    let idx = *acc_idx.get_or_insert_with(|| {
                        let new_idx = table.get_or_insert_idx(family, weight, italic);
                        table.get_mut_by_idx(new_idx).record_line(line_idx);
                        new_idx
                    });
                    table.get_mut_by_idx(idx).record_non_ascii_char('\u{00A0}');
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        if b < 0x80 {
            if (0x20..0x7F).contains(&b) {
                tail_masks[(b >> 6) as usize] |= 1u64 << (b & 63);
            }
            i += 1;
        } else if let Some(ch) = segment[i..].chars().next() {
            if !ch.is_control() {
                let idx = *acc_idx.get_or_insert_with(|| {
                    let new_idx = table.get_or_insert_idx(family, weight, italic);
                    table.get_mut_by_idx(new_idx).record_line(line_idx);
                    new_idx
                });
                table.get_mut_by_idx(idx).record_non_ascii_char(ch);
            }
            i += ch.len_utf8();
        } else {
            break;
        }
    }

    if (tail_masks[0] | tail_masks[1]) != 0 {
        let idx = *acc_idx.get_or_insert_with(|| {
            let new_idx = table.get_or_insert_idx(family, weight, italic);
            table.get_mut_by_idx(new_idx).record_line(line_idx);
            new_idx
        });
        let acc = table.get_mut_by_idx(idx);
        acc.ascii_masks[0] |= tail_masks[0];
        acc.ascii_masks[1] |= tail_masks[1];
    }
    acc_idx.is_some()
}

#[inline]
fn parse_ascii_i32(s: &str) -> Option<i32> {
    let b = s.as_bytes();
    if b.is_empty() {
        return None;
    }
    let (neg, digits) = if b[0] == b'-' {
        (true, &b[1..])
    } else if b[0] == b'+' {
        (false, &b[1..])
    } else {
        (false, b)
    };
    if digits.is_empty() {
        return None;
    }
    let mut val = 0u32;
    for &ch in digits {
        let d = ch.wrapping_sub(b'0');
        if d > 9 {
            return None;
        }
        val = val.checked_mul(10)?.checked_add(u32::from(d))?;
    }
    if neg {
        if val == (i32::MAX as u32) + 1 {
            Some(i32::MIN)
        } else {
            i32::try_from(val).ok().map(|v| -v)
        }
    } else {
        i32::try_from(val).ok()
    }
}

#[inline]
fn parse_ascii_u32(s: &str) -> Option<u32> {
    let b = s.as_bytes();
    if b.is_empty() {
        return None;
    }
    let digits = if b[0] == b'+' { &b[1..] } else { b };
    if digits.is_empty() {
        return None;
    }
    let mut val = 0u32;
    for &ch in digits {
        let d = ch.wrapping_sub(b'0');
        if d > 9 {
            return None;
        }
        val = val.checked_mul(10)?.checked_add(u32::from(d))?;
    }
    Some(val)
}

/// Scans an `{...}` override block starting immediately after `{`, applying `\fn`, `\b`, `\i`,
/// `\r`, and `\p` overrides in-place with zero heap allocations. Returns the byte index after `}`
/// (or `text.len()` if unclosed).
#[inline]
#[allow(clippy::too_many_arguments)]
fn scan_override_block<'a>(
    text: &'a str,
    pos: usize,
    active_family: &mut &'a str,
    active_weight: &mut u16,
    active_italic: &mut bool,
    current_style: &mut &'a FontSpec,
    base_spec: &'a FontSpec,
    styles: &'a StyleIndex<'_>,
    drawing_level: &mut u32,
    line_idx: usize,
    warnings: &mut Vec<FontCheckWarning>,
    extra_specs: &mut Vec<(&'a str, u16, bool)>,
) -> usize {
    scan_override_block_depth(
        text,
        pos,
        active_family,
        active_weight,
        active_italic,
        current_style,
        base_spec,
        styles,
        drawing_level,
        line_idx,
        warnings,
        extra_specs,
        0,
    )
}

#[allow(clippy::too_many_arguments)]
fn scan_override_block_depth<'a>(
    text: &'a str,
    mut pos: usize,
    active_family: &mut &'a str,
    active_weight: &mut u16,
    active_italic: &mut bool,
    current_style: &mut &'a FontSpec,
    base_spec: &'a FontSpec,
    styles: &'a StyleIndex<'_>,
    drawing_level: &mut u32,
    line_idx: usize,
    warnings: &mut Vec<FontCheckWarning>,
    extra_specs: &mut Vec<(&'a str, u16, bool)>,
    depth: u8,
) -> usize {
    let bytes = text.as_bytes();
    let len = bytes.len();

    while pos < len {
        let b = bytes[pos];
        if b == b'}' {
            return pos + 1;
        }
        if b != b'\\' {
            pos += 1;
            continue;
        }
        // Start of a tag right after `\`.
        pos += 1;
        if pos >= len {
            return len;
        }
        let tag_start = pos;
        // Fast path when no `(` has appeared yet (almost all tags: `\fn`, `\b`, `\i`, `\r`, `\p`):
        // only `\`, `}`, or `(` matter. Inside `(...)`, balance parens while always stopping on `}`.
        while pos < len {
            let c = bytes[pos];
            if c == b'\\' || c == b'}' {
                break;
            }
            if c == b'(' {
                pos = skip_parenthesized_tag(bytes, pos + 1);
                continue;
            }
            pos += 1;
        }
        let raw_tag = &text[tag_start..pos];
        if !raw_tag.is_empty() {
            apply_override_tag(
                raw_tag,
                active_family,
                active_weight,
                active_italic,
                current_style,
                base_spec,
                styles,
                drawing_level,
                line_idx,
                warnings,
                extra_specs,
                depth,
            );
        }
    }
    len
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn apply_transform_override_tag_cold<'a>(
    raw_tag: &'a str,
    active_family: &'a str,
    active_weight: u16,
    active_italic: bool,
    current_style: &'a FontSpec,
    base_spec: &'a FontSpec,
    styles: &'a StyleIndex<'_>,
    drawing_level: u32,
    line_idx: usize,
    warnings: &mut Vec<FontCheckWarning>,
    extra_specs: &mut Vec<(&'a str, u16, bool)>,
    depth: u8,
) {
    let after_t = raw_tag[1..].trim_start();
    if depth < 8
        && let Some(paren_body) = after_t.strip_prefix('(')
    {
        let end = skip_parenthesized_tag(paren_body.as_bytes(), 0);
        let bounded = &paren_body[..end];
        let inner = bounded.strip_suffix(')').unwrap_or(bounded);
        if let Some(rel) = find_byte(inner.as_bytes(), b'\\') {
            let mut tx_fam = active_family;
            let mut tx_wt = active_weight;
            let mut tx_it = active_italic;
            let mut tx_style = current_style;
            let mut tx_draw = drawing_level;
            let _ = scan_override_block_depth(
                inner,
                rel,
                &mut tx_fam,
                &mut tx_wt,
                &mut tx_it,
                &mut tx_style,
                base_spec,
                styles,
                &mut tx_draw,
                line_idx,
                warnings,
                extra_specs,
                depth + 1,
            );
            let spec = (tx_fam, tx_wt, tx_it);
            if spec != (active_family, active_weight, active_italic) && !extra_specs.contains(&spec)
            {
                extra_specs.push(spec);
            }
        }
    }
}

#[allow(
    clippy::inline_always,
    clippy::too_many_arguments,
    clippy::too_many_lines
)]
#[inline(always)]
fn apply_override_tag<'a>(
    raw_tag: &'a str,
    active_family: &mut &'a str,
    active_weight: &mut u16,
    active_italic: &mut bool,
    current_style: &mut &'a FontSpec,
    base_spec: &'a FontSpec,
    styles: &'a StyleIndex<'_>,
    drawing_level: &mut u32,
    line_idx: usize,
    warnings: &mut Vec<FontCheckWarning>,
    extra_specs: &mut Vec<(&'a str, u16, bool)>,
    depth: u8,
) {
    let tb = raw_tag.as_bytes();
    match tb[0] {
        b'f' if tb.len() >= 2 && tb[1] == b'n' => {
            let val = raw_tag[2..].trim();
            let fam = val.strip_prefix('@').unwrap_or(val);
            if fam.is_empty() {
                *active_family = &current_style.family;
            } else {
                *active_family = fam;
            }
            if depth == 0 && !extra_specs.is_empty() {
                update_extra_specs_family(
                    extra_specs,
                    active_family,
                    *active_weight,
                    *active_italic,
                );
            }
        }
        b'b' if tb.len() == 1 || !tb[1].is_ascii_alphabetic() => {
            let val = raw_tag[1..].trim();
            if val.is_empty() {
                *active_weight = current_style.weight;
            } else if let Some(v) = parse_ascii_i32(val) {
                *active_weight = ass_bold_to_weight(v);
            }
            if depth == 0 && !extra_specs.is_empty() {
                update_extra_specs_weight(
                    extra_specs,
                    active_family,
                    *active_weight,
                    *active_italic,
                );
            }
        }
        b'i' if tb.len() == 1 || !tb[1].is_ascii_alphabetic() => {
            let val = raw_tag[1..].trim();
            if val.is_empty() {
                *active_italic = current_style.italic;
            } else if let Some(v) = parse_ascii_i32(val) {
                *active_italic = v != 0;
            }
            if depth == 0 && !extra_specs.is_empty() {
                update_extra_specs_italic(
                    extra_specs,
                    active_family,
                    *active_weight,
                    *active_italic,
                );
            }
        }
        b'r' => {
            let val = raw_tag[1..].trim();
            if val.is_empty() {
                *current_style = base_spec;
            } else {
                let clean_name = val.strip_prefix('*').unwrap_or(val);
                if let Some(idx) = styles.lookup(clean_name) {
                    *current_style = &styles.specs[idx];
                } else if is_vsfiltermod_rnd_tag(raw_tag) {
                    return;
                } else {
                    warnings.push(FontCheckWarning::UnknownStyle {
                        line: line_idx,
                        style: clean_name.to_owned(),
                    });
                    *current_style = base_spec;
                }
            }
            *active_family = &current_style.family;
            *active_weight = current_style.weight;
            *active_italic = current_style.italic;
            *drawing_level = 0;
            if depth == 0 {
                extra_specs.clear();
            }
        }
        b'p' if tb.len() == 1 || !tb[1].is_ascii_alphabetic() => {
            let val = raw_tag[1..].trim();
            if val.is_empty() {
                *drawing_level = 0;
            } else if let Some(v) = parse_ascii_u32(val) {
                *drawing_level = v;
            }
        }
        b't' => {
            apply_transform_override_tag_cold(
                raw_tag,
                active_family,
                *active_weight,
                *active_italic,
                current_style,
                base_spec,
                styles,
                *drawing_level,
                line_idx,
                warnings,
                extra_specs,
                depth,
            );
        }
        _ => {}
    }
}

#[cold]
#[inline(never)]
fn update_extra_specs_family<'a>(
    extra_specs: &mut Vec<(&'a str, u16, bool)>,
    active_family: &'a str,
    active_weight: u16,
    active_italic: bool,
) {
    for spec in extra_specs.iter_mut() {
        spec.0 = active_family;
    }
    dedup_extra_specs(extra_specs, (active_family, active_weight, active_italic));
}

#[cold]
#[inline(never)]
fn update_extra_specs_weight<'a>(
    extra_specs: &mut Vec<(&'a str, u16, bool)>,
    active_family: &'a str,
    active_weight: u16,
    active_italic: bool,
) {
    for spec in extra_specs.iter_mut() {
        spec.1 = active_weight;
    }
    dedup_extra_specs(extra_specs, (active_family, active_weight, active_italic));
}

#[cold]
#[inline(never)]
fn update_extra_specs_italic<'a>(
    extra_specs: &mut Vec<(&'a str, u16, bool)>,
    active_family: &'a str,
    active_weight: u16,
    active_italic: bool,
) {
    for spec in extra_specs.iter_mut() {
        spec.2 = active_italic;
    }
    dedup_extra_specs(extra_specs, (active_family, active_weight, active_italic));
}

fn dedup_extra_specs<'a>(
    extra_specs: &mut Vec<(&'a str, u16, bool)>,
    active: (&'a str, u16, bool),
) {
    let mut write = 0usize;
    for read in 0..extra_specs.len() {
        let item = extra_specs[read];
        if item != active && !extra_specs[..write].contains(&item) {
            extra_specs[write] = item;
            write += 1;
        }
    }
    extra_specs.truncate(write);
}

#[cold]
fn skip_parenthesized_tag(bytes: &[u8], mut pos: usize) -> usize {
    let len = bytes.len();
    let mut paren_depth = 1u32;
    while pos < len {
        let pc = bytes[pos];
        if pc == b'}' {
            return pos;
        }
        if pc == b'(' {
            paren_depth = paren_depth.saturating_add(1);
        } else if pc == b')' {
            paren_depth -= 1;
            if paren_depth == 0 {
                return pos + 1;
            }
        }
        pos += 1;
    }
    len
}

#[inline]
fn is_vsfiltermod_rnd_tag(raw_tag: &str) -> bool {
    let b = raw_tag.as_bytes();
    if b.len() < 3 || (b[1] | 0x20) != b'n' || (b[2] | 0x20) != b'd' {
        return false;
    }
    let mut idx = 3usize;
    if idx < b.len() && matches!(b[idx] | 0x20, b'x' | b'y' | b'z' | b's') {
        idx += 1;
    }
    let rest = raw_tag[idx..].trim_ascii();
    if rest.is_empty() {
        return true;
    }
    let rb = rest.as_bytes();
    let mut j = usize::from(rb[0] == b'+' || rb[0] == b'-');
    if j >= rb.len() {
        return false;
    }
    let mut saw_digit = false;
    let mut saw_dot = false;
    while j < rb.len() {
        match rb[j] {
            b'0'..=b'9' => saw_digit = true,
            b'.' if !saw_dot => saw_dot = true,
            _ => return false,
        }
        j += 1;
    }
    saw_digit
}

const fn ass_bold_to_weight(raw: i32) -> u16 {
    if raw == 0 {
        WEIGHT_NORMAL
    } else if raw == 1 || raw == -1 {
        WEIGHT_BOLD
    } else if raw >= 100 && raw <= 900 {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        {
            raw as u16
        }
    } else if raw > 900 {
        900
    } else {
        WEIGHT_BOLD
    }
}

/// In-memory mock [`FontProvider`] for unit and integration tests.
#[derive(Debug, Default, Clone)]
pub struct MockFontProvider {
    /// Map of installed fonts -> optional glyph coverage set (`None` = supports all glyphs).
    installed: HashMap<FontSpec, Option<BTreeSet<char>>>,
}

impl MockFontProvider {
    /// Registers an installed font that covers all glyphs.
    pub fn add_full_font(&mut self, spec: FontSpec) {
        self.installed.insert(spec, None);
    }

    /// Registers an installed font that only covers the characters in `supported_chars`.
    pub fn add_partial_font(&mut self, spec: FontSpec, supported_chars: &str) {
        self.installed
            .insert(spec, Some(supported_chars.chars().collect()));
    }
}

impl FontProvider for MockFontProvider {
    fn has_font(&self, spec: &FontSpec) -> bool {
        self.installed.contains_key(spec)
    }

    fn missing_glyphs(&self, spec: &FontSpec, glyphs: &BTreeSet<char>) -> Vec<char> {
        let Some(coverage) = self.installed.get(spec) else {
            return glyphs.iter().copied().collect();
        };
        let Some(supported) = coverage else {
            return Vec::new();
        };
        glyphs
            .iter()
            .copied()
            .filter(|ch| !ch.is_whitespace() && !supported.contains(ch))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ass_core::parse_ass;
    use std::collections::BTreeMap;

    #[test]
    fn collects_styles_overrides_resets_and_ignores_comments_unused_styles_and_drawings() {
        let raw = "\
[Script Info]
ScriptType: v4.00+

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Segoe UI,48,&H00FFFFFF,&H0000FFFF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,2,1,2,10,10,20,1
Style: Sign,Yu Gothic,60,&H00FFFFFF,&H0000FFFF,&H00000000,&H80000000,-1,1,0,0,100,100,0,0,1,2,1,2,10,10,20,1
Style: UnusedStyle,Comic Sans MS,40,&H00FFFFFF,&H0000FFFF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,2,1,2,10,10,20,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Comment: 0,0:00:00.00,0:00:01.00,UnusedStyle,,0,0,0,,{\\fnIgnoredCommentFont}Should be ignored
Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,Hello {\\b1}Bold{\\b} {\\fnRoboto\\i1}Ital{\\rSign}日本{\\r}Back
Dialogue: 0,0:00:03.00,0:00:05.00,Default,,0,0,0,,{\\fnEmptySwitch}{\\fn@Meiryo\\p1}m 0 0 l 10 10{\\p0}語
";
        let script = parse_ass(raw).value;
        let used = collect_used_fonts(&script);
        let specs: Vec<&FontSpec> = used.iter().map(|u| &u.spec).collect();

        // UnusedStyle, IgnoredCommentFont, and EmptySwitch must NOT appear.
        assert!(!specs.iter().any(|s| s.family == "Comic Sans MS"));
        assert!(!specs.iter().any(|s| s.family == "IgnoredCommentFont"));
        assert!(!specs.iter().any(|s| s.family == "EmptySwitch"));

        let segoe_reg = FontSpec::new("Segoe UI", WEIGHT_NORMAL, false);
        let segoe_bold = FontSpec::new("Segoe UI", WEIGHT_BOLD, false);
        let roboto_ital = FontSpec::new("Roboto", WEIGHT_NORMAL, true);
        let yugoth_bi = FontSpec::new("Yu Gothic", WEIGHT_BOLD, true);
        let meiryo = FontSpec::new("Meiryo", WEIGHT_NORMAL, false);

        assert!(specs.contains(&&segoe_reg));
        assert!(specs.contains(&&segoe_bold));
        assert!(specs.contains(&&roboto_ital));
        assert!(specs.contains(&&yugoth_bi));
        assert!(specs.contains(&&meiryo));

        // Drawing coordinates ("m 0 0 l 10 10") must NOT pollute Meiryo's glyph set.
        let meiryo_usage = used.iter().find(|u| u.spec == meiryo).unwrap();
        assert_eq!(meiryo_usage.glyphs, BTreeSet::from(['語']));
        assert_eq!(meiryo_usage.lines, BTreeSet::from([2]));

        // Check against MockFontProvider.
        let mut provider = MockFontProvider::default();
        provider.add_full_font(segoe_reg);
        provider.add_full_font(segoe_bold);
        provider.add_partial_font(yugoth_bi.clone(), "日"); // missing '本'
        provider.add_full_font(meiryo);

        let report = check_fonts(&script, &provider);
        assert!(!report.is_clean());
        assert_eq!(report.missing_fonts.len(), 1);
        assert_eq!(report.missing_fonts[0].spec, roboto_ital);
        assert_eq!(report.missing_glyphs.len(), 1);
        assert_eq!(report.missing_glyphs[0].spec, yugoth_bi);
        assert_eq!(report.missing_glyphs[0].missing, vec!['本']);
    }

    #[test]
    fn empty_script_reports_that_nothing_was_checked() {
        let script = parse_ass(
            "[Script Info]
ScriptType: v4.00+
",
        )
        .value;
        let report = check_fonts(&script, &MockFontProvider::default());
        assert!(report.is_clean());
        assert!(!report.is_conclusive());
        assert!(report.warnings.contains(&FontCheckWarning::NoEventsSection));
    }

    #[test]
    fn comment_only_script_reports_no_rendered_text() {
        let raw = "[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Comment: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,note
";
        let script = parse_ass(raw).value;
        let report = check_fonts(&script, &MockFontProvider::default());
        assert!(!report.is_conclusive());
        assert!(report.warnings.contains(&FontCheckWarning::NoRenderedText));
        assert!(
            report.warnings[0]
                .to_string()
                .contains("no fonts were checked")
        );
    }

    #[test]
    fn undefined_style_is_reported() {
        let raw = "[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:00.00,0:00:01.00,Ghost,,0,0,0,,hi
";
        let script = parse_ass(raw).value;
        let report = check_fonts(&script, &MockFontProvider::default());
        assert!(report.warnings.iter().any(|w| matches!(
            w,
            FontCheckWarning::UnknownStyle { line: 0, style } if style == "Ghost"
        )));
    }

    #[test]
    fn case_insensitive_styles_reset_target_and_high_bold_weight() {
        let raw = "\
[Script Info]
ScriptType: v4.00+

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,48,&H00FFFFFF,&H0000FFFF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,2,1,2,10,10,20,1
Style: SignBold,Noto Sans,60,&H00FFFFFF,&H0000FFFF,&H00000000,&H80000000,-1,1,0,0,100,100,0,0,1,2,1,2,10,10,20,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:00.00,0:00:01.00,default,,0,0,0,,A{\\r*signbold}{\\b0}B{\\b}C{\\b950}D{\\rMissing}E
";
        let script = parse_ass(raw).value;
        let (used, warnings) = collect_used_fonts_with_warnings(&script);

        // `default` matches `Default` case-insensitively (no warning for `default`),
        // while `\\rMissing` emits an UnknownStyle warning.
        assert_eq!(warnings.len(), 1);
        assert!(matches!(
            &warnings[0],
            FontCheckWarning::UnknownStyle { line: 0, style } if style == "Missing"
        ));

        // After `\\r*signbold`, `\\b0` gives Noto Sans 400 italic, `\\b` resets to SignBold (700 italic),
        // and `\\b950` clamps to 900 italic.
        let noto_reg = FontSpec::new("Noto Sans", WEIGHT_NORMAL, true);
        let noto_bold = FontSpec::new("Noto Sans", WEIGHT_BOLD, true);
        let noto_900 = FontSpec::new("Noto Sans", 900, true);
        assert!(
            used.iter()
                .any(|u| u.spec == noto_reg && u.glyphs.contains(&'B'))
        );
        assert!(
            used.iter()
                .any(|u| u.spec == noto_bold && u.glyphs.contains(&'C'))
        );
        assert!(
            used.iter()
                .any(|u| u.spec == noto_900 && u.glyphs.contains(&'D'))
        );
    }

    #[test]
    fn collects_and_matches_embedded_fonts_attachments() {
        let raw = "\
[Script Info]
ScriptType: v4.00+

[Fonts]
fontname: Roboto-Bold_0.ttf
!!!dummyuuencodeddata!!!
fontname: SegoeUI.ttf
!!!moredata!!!
fontname: ArialNarrow.ttf
!!!moredata!!!
fontname: NotoSansJP-Regular.otf
!!!moredata!!!

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,Hi
";
        let script = parse_ass(raw).value;
        let attached = collect_attached_fonts(&script);
        assert_eq!(
            attached,
            vec![
                "Roboto-Bold_0.ttf",
                "SegoeUI.ttf",
                "ArialNarrow.ttf",
                "NotoSansJP-Regular.otf",
            ]
        );
        assert!(is_font_attached(
            &FontSpec::new("Roboto", WEIGHT_BOLD, false),
            &attached
        ));
        assert!(is_font_attached(
            &FontSpec::new("Segoe UI", WEIGHT_NORMAL, false),
            &attached
        ));
        assert!(!is_font_attached(
            &FontSpec::new("Comic Sans MS", WEIGHT_NORMAL, false),
            &attached
        ));
        // Regression: distinct families sharing a prefix must not falsely match.
        assert!(!is_font_attached(
            &FontSpec::new("Arial", WEIGHT_NORMAL, false),
            &attached
        ));
        assert!(!is_font_attached(
            &FontSpec::new("Noto", WEIGHT_NORMAL, false),
            &attached
        ));
        assert!(is_font_attached(
            &FontSpec::new("Noto Sans JP", WEIGHT_NORMAL, false),
            &attached
        ));
    }

    /// Simple char-by-char reference implementation for `record_plain_segment` equivalence testing.
    fn ref_record_plain_segment(
        segment: &str,
        spec: &FontSpec,
        line_idx: usize,
        out: &mut BTreeMap<FontSpec, (BTreeSet<usize>, BTreeSet<char>)>,
    ) {
        let chars: Vec<char> = segment.chars().collect();
        let mut i = 0usize;
        let mut glyphs = Vec::new();
        while i < chars.len() {
            if chars[i] == '\\' && i + 1 < chars.len() {
                match chars[i + 1] {
                    'N' | 'n' => {
                        i += 2;
                        continue;
                    }
                    'h' => {
                        glyphs.push('\u{00A0}');
                        i += 2;
                        continue;
                    }
                    _ => {}
                }
            }
            if !chars[i].is_control() {
                glyphs.push(chars[i]);
            }
            i += 1;
        }
        if !glyphs.is_empty() {
            let entry = out.entry(spec.clone()).or_default();
            entry.0.insert(line_idx);
            for ch in glyphs {
                entry.1.insert(ch);
            }
        }
    }

    #[test]
    fn fast_plain_segment_matches_reference_across_ascii_unicode_and_escapes() {
        let cases = [
            "",
            "\t\r\n",
            "\\N\\n",
            "\\h",
            "Hello World 123!",
            "Tiếng Việt có dấu ĂÂĐÊÔƠƯ ăâđêôơư",
            "Hello\\NTiếng Việt\\h日本語\\nC:\\Users\\test\\",
            "\x01\x02Tiếng Việt",
            "ASCII prefix \\N suffix 語",
            "Only\\n\\Ncontrol\x07",
        ];
        let spec = FontSpec::new("Noto Sans", WEIGHT_NORMAL, false);
        let mut fast = UsageTable::new();
        let mut reference: BTreeMap<FontSpec, (BTreeSet<usize>, BTreeSet<char>)> = BTreeMap::new();

        for (idx, seg) in cases.iter().enumerate() {
            record_plain_segment(seg, &spec.family, spec.weight, spec.italic, idx, &mut fast);
            ref_record_plain_segment(seg, &spec, idx, &mut reference);
        }

        let fast_usages = fast.into_sorted_usages();
        let ref_usages: Vec<FontUsage> = reference
            .into_iter()
            .map(|(spec, (lines, glyphs))| FontUsage {
                spec,
                lines,
                glyphs,
            })
            .collect();
        assert_eq!(fast_usages, ref_usages);
    }

    #[test]
    fn h15_unclosed_paren_in_override_block_stops_at_closing_brace() {
        let raw = "\
[Script Info]
ScriptType: v4.00+

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,48,&H00FFFFFF,&H0000FFFF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,2,1,2,10,10,20,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,{\\pos(10,20}hi{\\fnMissingFont\\rnd10}there
";
        let script = parse_ass(raw).value;
        let used = collect_used_fonts(&script);
        assert!(
            used.iter().any(|u| u.spec.family == "MissingFont"),
            "MissingFont after unclosed paren must be detected: {used:?}"
        );
    }

    #[test]
    fn transform_fn_r_vsfiltermod_rnd_and_embedded_fonts_work() {
        let raw = "\
[Script Info]
ScriptType: v4.00+

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,48,&H00FFFFFF,&H0000FFFF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,2,1,2,10,10,20,1
Style: AltStyle,EmbeddedOnlyFont,48,&H00FFFFFF,&H0000FFFF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,2,1,2,10,10,20,1

[Fonts]
fontname: EmbeddedOnlyFont.ttf

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{\\t(0,500,\\fnTransformFont)\\rnds10\\rnd.5}One
Dialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,{\\t(0,500,\\rAltStyle)}Two
";
        let script = parse_ass(raw).value;
        let (used, warnings) = collect_used_fonts_with_warnings(&script);
        assert!(
            warnings.is_empty(),
            "no unknown style warning for \\rnds/\\rnd.: {warnings:?}"
        );
        assert!(
            used.iter().any(|u| u.spec.family == "Arial"),
            "base font Arial must be preserved alongside \\t: {used:?}"
        );
        assert!(
            used.iter().any(|u| u.spec.family == "TransformFont"),
            "{used:?}"
        );
        assert!(
            used.iter().any(|u| u.spec.family == "EmbeddedOnlyFont"),
            "{used:?}"
        );

        let mut provider = MockFontProvider::default();
        provider.add_full_font(FontSpec::new("Arial", WEIGHT_NORMAL, false));
        provider.add_full_font(FontSpec::new("TransformFont", WEIGHT_NORMAL, false));
        let report = check_fonts(&script, &provider);
        assert!(
            report.missing_fonts.is_empty(),
            "EmbeddedOnlyFont in [Fonts] must not be flagged missing: {:?}",
            report.missing_fonts
        );
    }

    #[test]
    fn opus_25_transform_preserves_base_font_and_rnd_style_boundary() {
        let raw = "\
[Script Info]
ScriptType: v4.00+

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,BaseSans,48,&H00FFFFFF,&H0000FFFF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,2,1,2,10,10,20,1
Style: ndStyle,ResetSans,48,&H00FFFFFF,&H0000FFFF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,2,1,2,10,10,20,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{\\t(0,500,\\fnTargetSerif)}Alpha
Dialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,{\\rndStyle}Beta
";
        let script = parse_ass(raw).value;
        let (used, warnings) = collect_used_fonts_with_warnings(&script);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(
            used.iter()
                .any(|u| u.spec.family == "BaseSans" && u.glyphs.contains(&'A')),
            "base font must still be collected before \\t(\\fn...): {used:?}"
        );
        assert!(
            used.iter()
                .any(|u| u.spec.family == "TargetSerif" && u.glyphs.contains(&'A')),
            "transform font must still be collected: {used:?}"
        );
        assert!(
            used.iter()
                .any(|u| u.spec.family == "ResetSans" && u.glyphs.contains(&'B')),
            "\\rndStyle starting with `ndS` must resolve style `ndStyle`: {used:?}"
        );
    }

    #[test]
    fn ass_07_r_and_r_style_reset_drawing_mode_for_following_text() {
        let raw = "\
[Script Info]
ScriptType: v4.00+

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,48,&H00FFFFFF,&H0000FFFF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,2,1,2,10,10,20,1
Style: Sign,Noto Sans,60,&H00FFFFFF,&H0000FFFF,&H00000000,&H80000000,-1,1,0,0,100,100,0,0,1,2,1,2,10,10,20,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{\\p1}m 0 0 l 10 10{\\r}Hello
Dialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,{\\p1}m 0 0 l 10 10{\\rSign}World
Dialogue: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,{\\p1\\r}Plain{\\r\\p1}DrawOnly
Dialogue: 0,0:00:04.00,0:00:05.00,Default,,0,0,0,,{\\p1\\rnd10}m 0 0 l 10 10
Dialogue: 0,0:00:05.00,0:00:06.00,Default,,0,0,0,,{\\p1\\t(0,500,\\r)}m 0 0 l 10 10
";
        let script = parse_ass(raw).value;
        let (used, warnings) = collect_used_fonts_with_warnings(&script);
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");

        let arial = FontSpec::new("Arial", WEIGHT_NORMAL, false);
        let sign = FontSpec::new("Noto Sans", WEIGHT_BOLD, true);
        let arial_usage = used
            .iter()
            .find(|u| u.spec == arial)
            .expect("Arial text after {\\r} must be collected");
        assert_eq!(
            arial_usage.glyphs,
            BTreeSet::from(['H', 'P', 'a', 'e', 'i', 'l', 'n', 'o']),
            "expected only Hello + Plain glyphs for Arial: {:?}",
            arial_usage.glyphs
        );
        assert_eq!(arial_usage.lines, BTreeSet::from([0, 2]));

        let sign_usage = used
            .iter()
            .find(|u| u.spec == sign)
            .expect("Noto Sans text after {\\rSign} must be collected");
        assert_eq!(
            sign_usage.glyphs,
            BTreeSet::from(['W', 'd', 'l', 'o', 'r']),
            "expected World glyphs for Sign: {:?}",
            sign_usage.glyphs
        );
        assert_eq!(sign_usage.lines, BTreeSet::from([1]));
    }
}

mod collector;
pub use collector::{
    CheckOnlyFontFileProvider, CollectorAction, CollectorIoOperation, CollectorLogEntry,
    CollectorLogSeverity, CollectorResult, FontFileProvider, FontsCollectorError,
    MockFontFileProvider, run_fonts_collector, run_fonts_collector_localized,
    run_fonts_collector_localized_cancellable,
};
