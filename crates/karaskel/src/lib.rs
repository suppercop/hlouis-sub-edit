//! Pure-Rust data preprocessing for Aegisub 3.5.1 `karaskel.lua` & `kara-templater.lua`
//! (`automation/include/karaskel.lua`, `automation/autoload/kara-templater.lua`).
//!
//! Arena-backed flat storage (`text_arena`, `syllables`, `highlights`, `furigana`) eliminates
//! per-syllable heap allocations so preprocessing 2,000 karaoke lines (40,000 syllables) runs in
//! < 2 ms. Supports `|!`, `|<`, `|>` furigana alignment prefixes, multiple `|` furigana segments
//! per syllable, and automatic `<Style>-furigana` style lookup.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod font_metrics;
pub use font_metrics::{FontFaceMetrics, FontTextExtents};

use ass_core::{AssEvent, AssStyle, EventKind, ScriptFile};
use std::ops::Range;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct CompactRange {
    start: u32,
    end: u32,
}

impl CompactRange {
    const EMPTY: Self = Self { start: 0, end: 0 };

    #[inline]
    fn from_usize(start: usize, end: usize) -> Self {
        Self {
            start: u32::try_from(start).unwrap_or(u32::MAX),
            end: u32::try_from(end).unwrap_or(u32::MAX),
        }
    }

    #[inline]
    fn to_range(self) -> Range<usize> {
        self.start as usize..self.end as usize
    }

    #[inline]
    fn len(self) -> usize {
        self.end.saturating_sub(self.start) as usize
    }
}

#[inline]
fn pack_u64(b: &[u8]) -> u64 {
    let mut buf = [0u8; 8];
    buf[..b.len()].copy_from_slice(b);
    u64::from_le_bytes(buf)
}

#[inline]
fn pack_inline_key(b: &[u8]) -> [u64; 2] {
    if b.len() <= 8 {
        [pack_u64(b), 0]
    } else {
        let mut lo = [0u8; 8];
        lo.copy_from_slice(&b[..8]);
        [u64::from_le_bytes(lo), pack_u64(&b[8..])]
    }
}

#[inline]
fn fx_hash_inline(len: u8, key: [u64; 2]) -> u64 {
    const K: u64 = 0x517c_c1b7_2722_0a95;
    let mut h = u64::from(len).wrapping_mul(K);
    h = (h.rotate_left(5) ^ key[0]).wrapping_mul(K);
    if len > 8 {
        h = (h.rotate_left(5) ^ key[1]).wrapping_mul(K);
    }
    h ^ (h >> 32)
}

#[inline]
fn fx_hash_bytes(mut bytes: &[u8]) -> u64 {
    const K: u64 = 0x517c_c1b7_2722_0a95;
    let mut h = (bytes.len() as u64).wrapping_mul(K);
    while bytes.len() >= 8 {
        let chunk = u64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]);
        h = (h.rotate_left(5) ^ chunk).wrapping_mul(K);
        bytes = &bytes[8..];
    }
    if bytes.len() >= 4 {
        let chunk = u64::from(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]));
        h = (h.rotate_left(5) ^ chunk).wrapping_mul(K);
        bytes = &bytes[4..];
    }
    for &b in bytes {
        h = (h.rotate_left(5) ^ u64::from(b)).wrapping_mul(K);
    }
    h ^ (h >> 32)
}

#[derive(Debug, Clone, Copy, Default)]
struct MetricCacheSlot {
    /// For `len <= 16`: inline padded UTF-8 bytes `[w0, w1]`.
    /// For `17..=24`: `[hash, ((end as u64) << 32) | (start as u64)]`.
    key: [u64; 2],
    epoch: u32,
    len: u8,
    metric: TextMetric,
}

#[derive(Debug, Clone)]
struct StyleMetricCache {
    slots: Vec<MetricCacheSlot>,
    len: usize,
    epoch: u32,
}

impl Default for StyleMetricCache {
    fn default() -> Self {
        Self {
            slots: vec![MetricCacheSlot::default(); 128],
            len: 0,
            epoch: 1,
        }
    }
}

impl StyleMetricCache {
    #[inline]
    fn clear(&mut self) {
        self.len = 0;
        if self.epoch == u32::MAX {
            self.slots.fill(MetricCacheSlot::default());
            self.epoch = 1;
        } else {
            self.epoch += 1;
        }
    }

    #[cold]
    fn grow(&mut self) {
        let new_cap = self.slots.len() * 2;
        let new_mask = new_cap - 1;
        let mut new_slots = vec![MetricCacheSlot::default(); new_cap];
        let cur_epoch = self.epoch;
        for slot in &self.slots {
            if slot.epoch == cur_epoch {
                let h = if slot.len <= 16 {
                    fx_hash_inline(slot.len, slot.key)
                } else {
                    slot.key[0]
                };
                #[allow(clippy::cast_possible_truncation)]
                let mut idx = (h as usize) & new_mask;
                while new_slots[idx].epoch == cur_epoch {
                    idx = (idx + 1) & new_mask;
                }
                new_slots[idx] = *slot;
            }
        }
        self.slots = new_slots;
    }
}

/// Font measurement output matching Aegisub `aegisub.text_extents`.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TextMetric {
    pub width: f64,
    pub height: f64,
    pub descent: f64,
    pub ext_lead: f64,
}

/// Font measurement provider (implemented by DirectWrite/FreeType in the app, mocked in tests).
pub trait TextExtents {
    /// Measures `text` rendered in `style`.
    fn extents(&self, style: &AssStyle, text: &str) -> TextMetric;
}

/// Script header metadata (`karaskel.collect_head`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScriptMeta {
    pub res_x: f64,
    pub res_y: f64,
    pub video_x_correct_factor: f64,
}

/// One multi-highlight timing slice within a syllable (`syl.highlights`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Highlight {
    pub start_time: i64,
    pub end_time: i64,
    pub duration: i64,
}

/// Furigana alignment prefix (`karaskel.lua` `|!`, `|<`, `|>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FuriganaAlign {
    #[default]
    Default,
    /// `|!` — force non-joining centered furigana.
    ForceCenter,
    /// `|<` — left-aligned furigana.
    Left,
    /// `|>` — right-aligned furigana.
    Right,
}

/// Furigana entry parsed from `kanji|[!<>]reading` (`karaskel` `generate_furigana`).
///
/// Horizontal coordinates (`left`, `center`, `right`) are relative to `line.left`, matching
/// Aegisub 3.5.1 `karaskel.lua`; vertical coordinates (`top`, `middle`, `bottom`) are positioned
/// above `line.top`.
#[derive(Debug, Clone, PartialEq)]
pub struct FuriganaEntry {
    pub(crate) text_range: CompactRange,
    pub align: FuriganaAlign,
    pub used_furigana_style: bool,
    pub start_time: i64,
    pub end_time: i64,
    pub duration: i64,
    pub width: f64,
    pub height: f64,
    pub left: f64,
    pub center: f64,
    pub right: f64,
    pub top: f64,
    pub middle: f64,
    pub bottom: f64,
}

/// Preprocessed karaoke syllable (`syl` table in `karaskel.lua`) stored flat in
/// `KaraskelOutput` with zero per-syllable heap allocations.
///
/// Horizontal coordinates (`left`, `center`, `right`) are relative to `line.left`, matching
/// Aegisub 3.5.1 `karaskel.lua`, and exclude leading/trailing whitespace (`prespace`/`postspace`).
#[derive(Debug, Clone, PartialEq)]
pub struct KaraskelSyllable {
    /// Zero for pre-karaoke text and one-based for timed syllables. Untagged lines have
    /// a single index zero by default, or an empty zero and a text one in Templater mode.
    pub i: usize,
    pub start_time: i64,
    pub end_time: i64,
    pub duration: i64,
    pub mid_time: i64,
    pub kdur: i64,
    pub tag: &'static str,
    pub(crate) text_range: CompactRange,
    pub(crate) prespace_len: u32,
    pub(crate) postspace_len: u32,
    pub(crate) inline_fx_range: CompactRange,
    pub width: f64,
    pub height: f64,
    pub left: f64,
    pub center: f64,
    pub right: f64,
    pub(crate) highlights_range: CompactRange,
    pub(crate) furigana_range: CompactRange,
}

impl KaraskelSyllable {
    /// Constructs a synthetic syllable for `template line char` / `code char` iteration.
    #[must_use]
    pub fn synthetic_char(i: usize, duration_ms: i64, left: f64, width: f64, height: f64) -> Self {
        Self {
            i,
            start_time: 0,
            end_time: duration_ms,
            duration: duration_ms,
            mid_time: duration_ms / 2,
            kdur: duration_ms / 10,
            tag: "",
            text_range: CompactRange::EMPTY,
            prespace_len: 0,
            postspace_len: 0,
            inline_fx_range: CompactRange::EMPTY,
            width,
            height,
            left,
            center: left + width * 0.5,
            right: left + width,
            highlights_range: CompactRange::EMPTY,
            furigana_range: CompactRange::EMPTY,
        }
    }
}

/// Preprocessed karaoke line (`line` table in `karaskel.lua`).
#[derive(Debug, Clone, PartialEq)]
pub struct PreprocessedLine {
    pub line_index: usize,
    pub start_ms: i64,
    pub end_ms: i64,
    pub duration_ms: i64,
    pub(crate) style_range: CompactRange,
    pub(crate) text_range: CompactRange,
    pub width: f64,
    pub height: f64,
    pub descent: f64,
    pub ext_lead: f64,
    pub left: f64,
    pub center: f64,
    pub right: f64,
    pub top: f64,
    pub middle: f64,
    pub bottom: f64,
    pub x: f64,
    pub y: f64,
    /// Effective style alignment (`1..=9`), matching `line.styleref.align` in `karaskel.lua`.
    pub alignment: u8,
    pub(crate) syllables_range: CompactRange,
}

impl PreprocessedLine {
    /// Horizontal alignment (`"left"`, `"center"`, or `"right"`), matching `line.halign` in `karaskel.lua`.
    #[inline]
    #[must_use]
    pub const fn halign(&self) -> &'static str {
        match self.alignment {
            1 | 4 | 7 => "left",
            3 | 6 | 9 => "right",
            _ => "center",
        }
    }

    /// Vertical alignment (`"top"`, `"middle"`, or `"bottom"`), matching `line.valign` in `karaskel.lua`.
    #[inline]
    #[must_use]
    pub const fn valign(&self) -> &'static str {
        match self.alignment {
            7..=9 => "top",
            4..=6 => "middle",
            _ => "bottom",
        }
    }

    /// Creates a synthetic line entry with empty text/syllable ranges (e.g., for `template once`).
    #[inline]
    #[must_use]
    pub const fn synthetic_blank(
        line_index: usize,
        start_ms: i64,
        end_ms: i64,
        pos: LinePosLayout,
    ) -> Self {
        let duration_ms = if end_ms > start_ms {
            end_ms - start_ms
        } else {
            0
        };
        Self {
            line_index,
            start_ms,
            end_ms,
            duration_ms,
            style_range: CompactRange::EMPTY,
            text_range: CompactRange::EMPTY,
            width: 0.0,
            height: 0.0,
            descent: 0.0,
            ext_lead: 0.0,
            left: pos.left,
            center: pos.center,
            right: pos.right,
            top: pos.top,
            middle: pos.middle,
            bottom: pos.bottom,
            x: pos.x,
            y: pos.y,
            alignment: pos.alignment,
            syllables_range: CompactRange::EMPTY,
        }
    }
}

/// `kara-templater.lua` template/code/mixin kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TemplateKind {
    Code,
    Template,
    Mixin,
}

/// `kara-templater.lua` execution class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TemplateClass {
    Once,
    Line,
    Syl,
    Char,
    Furi,
    PreLine,
}

/// Modifiers parsed from a `kara-templater` `Effect` field.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct TemplateModifiers {
    pub all: bool,
    pub keeptags: bool,
    pub multi: bool,
    pub noblank: bool,
    pub notext: bool,
    pub nobase: bool,
    pub notime: bool,
    pub nokeepbreak: bool,
    pub line_mode: bool,
    pub syl_mode: bool,
    pub char_mode: bool,
    pub furi_mode: bool,
    pub loop_count: Option<u32>,
    pub fx: Option<String>,
    pub fxgroup: Option<String>,
}

/// Classified template, code, or mixin line for `kara-templater` and `template-doctor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateLine {
    pub line_index: usize,
    pub kind: TemplateKind,
    pub class: TemplateClass,
    pub style: String,
    pub modifiers: TemplateModifiers,
    pub body: String,
}

/// Arena-backed output of karaskel preprocessing (reusable across runs via
/// [`preprocess_script_into`] for zero allocations in steady state).
#[derive(Debug, Default, Clone)]
pub struct KaraskelOutput {
    pub meta: ScriptMeta,
    text_arena: String,
    pub lines: Vec<PreprocessedLine>,
    syllables: Vec<KaraskelSyllable>,
    highlights: Vec<Highlight>,
    furigana: Vec<FuriganaEntry>,
    pub templates: Vec<TemplateLine>,
    metric_cache: Vec<StyleMetricCache>,
    furi_style_for: Vec<Option<usize>>,
    scratch_text: String,
    templater_mode: bool,
}

impl Default for ScriptMeta {
    fn default() -> Self {
        Self {
            res_x: 384.0,
            res_y: 288.0,
            video_x_correct_factor: 1.0,
        }
    }
}

impl KaraskelOutput {
    /// Include commented karaoke sources as inputs without making them visible.
    /// Match Aegisub 3.5.1 Automation's empty `kara[0]` plus implicit `kara[1]` on
    /// lines without karaoke tags. The raw parser's single-syllable mode is unchanged.
    #[must_use]
    pub fn for_templater() -> Self {
        Self {
            templater_mode: true,
            ..Self::default()
        }
    }

    /// Clears all vectors while preserving heap capacity.
    pub fn clear(&mut self) {
        self.text_arena.clear();
        self.lines.clear();
        self.syllables.clear();
        self.highlights.clear();
        self.furigana.clear();
        self.templates.clear();
        for c in &mut self.metric_cache {
            c.clear();
        }
        self.furi_style_for.clear();
    }

    /// Preprocesses raw ASS dialogue `text` (syllables, highlights, furigana, and un-trimmed
    /// stripped text) into `self` without computing font metrics or screen coordinates.
    ///
    /// Clears `self` and stores a single [`PreprocessedLine`] at `self.lines[0]`, reusing all
    /// internal arena buffers across calls.
    pub fn parse_line_text(&mut self, text: &str, generate_furigana: bool, has_furi_style: bool) {
        self.clear();
        let (contiguous, _) = parse_syllables_into(text, generate_furigana, has_furi_style, self);
        let syl_end = self.syllables.len();
        let mut tmp = std::mem::take(&mut self.scratch_text);
        let line_text_range = assemble_line_text_range(0, syl_end, contiguous, &mut tmp, self);
        self.scratch_text = tmp;
        self.lines.push(PreprocessedLine {
            line_index: 0,
            start_ms: 0,
            end_ms: 0,
            duration_ms: 0,
            style_range: CompactRange::EMPTY,
            text_range: line_text_range,
            width: 0.0,
            height: 0.0,
            descent: 0.0,
            ext_lead: 0.0,
            left: 0.0,
            center: 0.0,
            right: 0.0,
            top: 0.0,
            middle: 0.0,
            bottom: 0.0,
            x: 0.0,
            y: 0.0,
            alignment: 2,
            syllables_range: CompactRange::from_usize(0, syl_end),
        });
    }

    /// Returns the stripped text of `line`.
    #[inline]
    #[must_use]
    pub fn line_text(&self, line: &PreprocessedLine) -> &str {
        &self.text_arena[line.text_range.to_range()]
    }

    /// Returns the style name of `line`.
    #[inline]
    #[must_use]
    pub fn line_style(&self, line: &PreprocessedLine) -> &str {
        &self.text_arena[line.style_range.to_range()]
    }

    /// Returns the syllables belonging to `line`.
    #[inline]
    #[must_use]
    pub fn line_syllables(&self, line: &PreprocessedLine) -> &[KaraskelSyllable] {
        &self.syllables[line.syllables_range.to_range()]
    }

    /// Returns `line.kara.n`, excluding the zeroth syllable and counting the
    /// implicit text syllable on untagged lines only in Templater mode.
    #[inline]
    #[must_use]
    pub fn line_kara_count(&self, line: &PreprocessedLine) -> usize {
        self.line_syllables(line).last().map_or(0, |s| s.i)
    }

    /// Returns the raw text of `syl` (including leading/trailing spaces).
    #[inline]
    #[must_use]
    pub fn syllable_text(&self, syl: &KaraskelSyllable) -> &str {
        &self.text_arena[syl.text_range.to_range()]
    }

    /// Returns the leading whitespace of `syl`.
    #[inline]
    #[must_use]
    pub fn syllable_prespace(&self, syl: &KaraskelSyllable) -> &str {
        let start = syl.text_range.start as usize;
        &self.text_arena[start..start + syl.prespace_len as usize]
    }

    /// Returns the space-stripped text of `syl`.
    #[inline]
    #[must_use]
    pub fn syllable_text_spacestripped(&self, syl: &KaraskelSyllable) -> &str {
        let start = syl.text_range.start as usize + syl.prespace_len as usize;
        let end = (syl.text_range.end as usize).saturating_sub(syl.postspace_len as usize);
        &self.text_arena[start..end]
    }

    /// Returns the trailing whitespace of `syl`.
    #[inline]
    #[must_use]
    pub fn syllable_postspace(&self, syl: &KaraskelSyllable) -> &str {
        let end = syl.text_range.end as usize;
        let start = end.saturating_sub(syl.postspace_len as usize);
        &self.text_arena[start..end]
    }

    /// Returns the inline-fx name of `syl`.
    #[inline]
    #[must_use]
    pub fn syllable_fx(&self, syl: &KaraskelSyllable) -> &str {
        &self.text_arena[syl.inline_fx_range.to_range()]
    }

    /// Returns the highlight slices of `syl`.
    #[inline]
    #[must_use]
    pub fn syllable_highlights(&self, syl: &KaraskelSyllable) -> &[Highlight] {
        &self.highlights[syl.highlights_range.to_range()]
    }

    /// Returns the furigana entries of `syl`.
    #[inline]
    #[must_use]
    pub fn syllable_furigana(&self, syl: &KaraskelSyllable) -> &[FuriganaEntry] {
        &self.furigana[syl.furigana_range.to_range()]
    }

    /// Returns the text of a [`FuriganaEntry`].
    #[inline]
    #[must_use]
    pub fn furigana_text(&self, furi: &FuriganaEntry) -> &str {
        &self.text_arena[furi.text_range.to_range()]
    }

    #[inline]
    fn push_str(&mut self, s: &str) -> CompactRange {
        let start = self.text_arena.len();
        self.text_arena.push_str(s);
        CompactRange::from_usize(start, self.text_arena.len())
    }
}

/// Resolves `PlayResX` / `PlayResY` matching libass / Aegisub `karaskel.lua` ("`TextSub`" special
/// case):
/// - Both present -> `(x, y)`
/// - Only `x` present -> `(1280.0, 1024.0)` when `x == 1280`, else `4:3` (`floor(x * 3 / 4)`)
/// - Only `y` present -> `(1280.0, 1024.0)` when `y == 1024`, else `4:3` (`floor(y * 4 / 3)`)
/// - Neither present -> `(384.0, 288.0)`
#[inline]
#[must_use]
pub fn resolve_play_res(parsed_x: Option<f64>, parsed_y: Option<f64>) -> (f64, f64) {
    let px = parsed_x.filter(|x| x.is_finite() && *x > 0.0);
    let py = parsed_y.filter(|y| y.is_finite() && *y > 0.0);
    match (px, py) {
        (Some(x), Some(y)) => (x, y),
        (Some(x), None) => {
            if (x - 1280.0).abs() < 1e-6 {
                (x, 1024.0)
            } else {
                (x, (x * 3.0 / 4.0).floor().max(1.0))
            }
        }
        (None, Some(y)) => {
            if (y - 1024.0).abs() < 1e-6 {
                (1280.0, y)
            } else {
                ((y * 4.0 / 3.0).floor().max(1.0), y)
            }
        }
        (None, None) => (384.0, 288.0),
    }
}

/// Computed screen positioning fields for an ASS line (`karaskel.preproc_line_pos`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LinePosLayout {
    pub alignment: u8,
    pub halign: &'static str,
    pub valign: &'static str,
    pub left: f64,
    pub center: f64,
    pub right: f64,
    pub top: f64,
    pub middle: f64,
    pub bottom: f64,
    pub x: f64,
    pub y: f64,
}

/// Computes `karaskel.preproc_line_pos` coordinates for a line of `(width, height)`.
#[inline]
#[must_use]
#[allow(clippy::too_many_arguments)]
pub const fn compute_line_pos(
    res_x: f64,
    res_y: f64,
    alignment: i32,
    margin_left: f64,
    margin_right: f64,
    margin_top: f64,
    margin_bottom: f64,
    width: f64,
    height: f64,
) -> LinePosLayout {
    let an = if alignment < 1 {
        1u8
    } else if alignment > 9 {
        9u8
    } else {
        #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
        {
            alignment as u8
        }
    };
    let (halign, left, center, right, x) = match an {
        1 | 4 | 7 => (
            "left",
            margin_left,
            margin_left + width * 0.5,
            margin_left + width,
            margin_left,
        ),
        3 | 6 | 9 => {
            let r = res_x - margin_right;
            ("right", r - width, r - width * 0.5, r, r)
        }
        _ => {
            let c = f64::midpoint(margin_left, res_x - margin_right);
            ("center", c - width * 0.5, c, c + width * 0.5, c)
        }
    };
    let (valign, top, middle, bottom, y) = match an {
        7..=9 => (
            "top",
            margin_top,
            margin_top + height * 0.5,
            margin_top + height,
            margin_top,
        ),
        4..=6 => {
            let m = res_y * 0.5;
            ("middle", m - height * 0.5, m, m + height * 0.5, m)
        }
        _ => {
            let b = res_y - margin_bottom;
            ("bottom", b - height, b - height * 0.5, b, b)
        }
    };
    LinePosLayout {
        alignment: an,
        halign,
        valign,
        left,
        center,
        right,
        top,
        middle,
        bottom,
        x,
        y,
    }
}

/// Extracts [`ScriptMeta`] (`karaskel.collect_head`).
///
/// Derives missing `PlayResX` or `PlayResY` via [`resolve_play_res`] (including the libass /
/// Aegisub `1280 <-> 1024` special case and 4:3 aspect derivation), matching Aegisub 3.5.1
/// `karaskel.lua`.
#[must_use]
pub fn collect_head(script: &ScriptFile, video_aspect_override: Option<f64>) -> ScriptMeta {
    let mut parsed_x: Option<f64> = None;
    let mut parsed_y: Option<f64> = None;
    if let Some(info) = script.script_info() {
        if let Some(x) = info
            .get("PlayResX")
            .and_then(|s| s.trim().parse::<f64>().ok())
            && x.is_finite()
            && x > 0.0
        {
            parsed_x = Some(x);
        }
        if let Some(y) = info
            .get("PlayResY")
            .and_then(|s| s.trim().parse::<f64>().ok())
            && y.is_finite()
            && y > 0.0
        {
            parsed_y = Some(y);
        }
    }
    let (res_x, res_y) = resolve_play_res(parsed_x, parsed_y);
    let script_aspect = res_x / res_y.max(1.0);
    let video_x_correct_factor = video_aspect_override
        .filter(|va| va.is_finite() && *va > 0.0)
        .map_or(1.0, |va| (va / script_aspect).max(0.1));
    ScriptMeta {
        res_x,
        res_y,
        video_x_correct_factor,
    }
}

/// Classifies a `kara-templater.lua` `Effect` field into `(TemplateKind, TemplateClass, TemplateModifiers)`.
#[must_use]
pub fn classify_template_effect(
    effect: &str,
) -> Option<(TemplateKind, TemplateClass, TemplateModifiers)> {
    let mut tokens = effect.split_whitespace();
    let first = tokens.next()?;
    let kind = if first.eq_ignore_ascii_case("template") {
        TemplateKind::Template
    } else if first.eq_ignore_ascii_case("code") {
        TemplateKind::Code
    } else if first.eq_ignore_ascii_case("mixin") {
        TemplateKind::Mixin
    } else {
        return None;
    };

    let mut class = match kind {
        TemplateKind::Code => TemplateClass::Once,
        TemplateKind::Template | TemplateKind::Mixin => TemplateClass::Line,
    };
    let mut mods = TemplateModifiers::default();

    while let Some(tok) = tokens.next() {
        if tok.eq_ignore_ascii_case("once") {
            class = TemplateClass::Once;
        } else if tok.eq_ignore_ascii_case("line") {
            mods.line_mode = true;
            class = TemplateClass::Line;
        } else if tok.eq_ignore_ascii_case("syl") {
            mods.syl_mode = true;
            class = TemplateClass::Syl;
        } else if tok.eq_ignore_ascii_case("char") {
            mods.char_mode = true;
            if !mods.line_mode && !mods.syl_mode {
                class = TemplateClass::Char;
            }
        } else if tok.eq_ignore_ascii_case("furi") {
            mods.furi_mode = true;
            if !mods.line_mode && !mods.syl_mode {
                class = TemplateClass::Furi;
            }
        } else if tok.eq_ignore_ascii_case("pre-line") {
            class = TemplateClass::PreLine;
        } else if tok.eq_ignore_ascii_case("all") {
            mods.all = true;
        } else if tok.eq_ignore_ascii_case("keeptags") {
            mods.keeptags = true;
        } else if tok.eq_ignore_ascii_case("multi") {
            mods.multi = true;
        } else if tok.eq_ignore_ascii_case("noblank") {
            mods.noblank = true;
        } else if tok.eq_ignore_ascii_case("notext") {
            mods.notext = true;
        } else if tok.eq_ignore_ascii_case("nobase") {
            mods.nobase = true;
        } else if tok.eq_ignore_ascii_case("notime") {
            mods.notime = true;
        } else if tok.eq_ignore_ascii_case("nokeepbreak") {
            mods.nokeepbreak = true;
        } else if tok.eq_ignore_ascii_case("loop") || tok.eq_ignore_ascii_case("repeat") {
            mods.loop_count = tokens.next().and_then(|n| n.parse::<u32>().ok());
        } else if tok.eq_ignore_ascii_case("fx") {
            mods.fx = tokens.next().map(ToOwned::to_owned);
        } else if tok.eq_ignore_ascii_case("fxgroup") {
            mods.fxgroup = tokens.next().map(ToOwned::to_owned);
        }
    }

    Some((kind, class, mods))
}

/// Classifies a `Comment` line as a `kara-templater.lua` `template`, `code`, or `mixin` line.
#[must_use]
pub fn classify_template_line(line_index: usize, event: &AssEvent) -> Option<TemplateLine> {
    if event.kind() != EventKind::Comment {
        return None;
    }
    let (kind, class, modifiers) = classify_template_effect(event.effect())?;
    Some(TemplateLine {
        line_index,
        kind,
        class,
        style: event.style().to_owned(),
        modifiers,
        body: event.text().to_owned(),
    })
}

/// Preprocesses an entire [`ScriptFile`] into a freshly allocated [`KaraskelOutput`].
#[must_use]
pub fn preprocess_script(
    script: &ScriptFile,
    extents: &dyn TextExtents,
    generate_furigana: bool,
) -> KaraskelOutput {
    let mut out = KaraskelOutput::default();
    preprocess_script_into(script, extents, generate_furigana, &mut out);
    out
}

#[inline]
fn find_style_ascii_ci(styles: &[&AssStyle], name: &str) -> Option<usize> {
    styles
        .iter()
        .rposition(|st| st.name().eq_ignore_ascii_case(name))
}

#[inline]
fn find_furi_style_ascii_ci(styles: &[&AssStyle], base_name: &str) -> Option<usize> {
    let suffix = b"-furigana";
    let base_bytes = base_name.as_bytes();
    let target_len = base_bytes.len() + suffix.len();
    styles.iter().rposition(|st| {
        let s = st.name().as_bytes();
        s.len() == target_len
            && s[..base_bytes.len()].eq_ignore_ascii_case(base_bytes)
            && s[base_bytes.len()..].eq_ignore_ascii_case(suffix)
    })
}

/// Preprocesses an entire [`ScriptFile`] into a reusable [`KaraskelOutput`] arena.
///
/// Measures each distinct `(style_idx, text_run)` once via an internal measurement cache and
/// performs zero per-syllable heap allocations.
pub fn preprocess_script_into(
    script: &ScriptFile,
    extents: &dyn TextExtents,
    generate_furigana: bool,
    out: &mut KaraskelOutput,
) {
    out.clear();
    out.meta = collect_head(script, None);

    let mut styles: Vec<&AssStyle> = script.styles().collect();
    let default_style;
    if styles.is_empty() {
        default_style = AssStyle::default();
        styles.push(&default_style);
    }
    if generate_furigana {
        out.furi_style_for.reserve(styles.len());
        for st in &styles {
            out.furi_style_for
                .push(find_furi_style_ascii_ci(&styles, st.name()));
        }
    }

    // Reserve flat arenas once based on event count without over-allocating for plain scripts.
    let ev_count = script
        .events_section()
        .map_or(0, ass_core::EventsSection::event_count);
    out.lines.reserve(ev_count);
    out.syllables.reserve(ev_count);
    out.text_arena.reserve(ev_count.saturating_mul(16));

    if out.metric_cache.len() < styles.len() {
        out.metric_cache
            .resize_with(styles.len(), StyleMetricCache::default);
    }

    let mut tmp_text = String::with_capacity(128);
    let mut last_style_name = String::new();
    let mut last_st_idx: Option<usize> = None;

    for (idx, ev) in script.events().enumerate() {
        if let Some(tpl) = classify_template_line(idx, ev) {
            out.templates.push(tpl);
            continue;
        }
        if ev.kind() != EventKind::Dialogue
            && !(out.templater_mode && ev.effect().trim().eq_ignore_ascii_case("karaoke"))
        {
            continue;
        }
        let ev_style = ev.style();
        let st_idx = if let Some(cached) = last_st_idx
            && last_style_name.eq_ignore_ascii_case(ev_style)
        {
            cached
        } else {
            let found = find_style_ascii_ci(&styles, ev_style).unwrap_or(0);
            last_style_name.clear();
            last_style_name.push_str(ev_style);
            last_st_idx = Some(found);
            found
        };
        let style = styles[st_idx];
        let furi_style = if generate_furigana {
            out.furi_style_for
                .get(st_idx)
                .copied()
                .flatten()
                .map(|fi| (fi, styles[fi]))
        } else {
            None
        };
        preprocess_line_into(
            idx,
            ev,
            st_idx,
            style,
            furi_style,
            extents,
            generate_furigana,
            &mut tmp_text,
            out,
        );
    }
}

#[inline]
fn assemble_line_text_range(
    syl_start: usize,
    syl_end: usize,
    contiguous: bool,
    tmp_text: &mut String,
    out: &mut KaraskelOutput,
) -> CompactRange {
    if syl_start == syl_end {
        return CompactRange::EMPTY;
    }
    let text_loop_start = if out.syllables[syl_start].text_range.len() == 0 {
        syl_start + 1
    } else {
        syl_start
    };
    if text_loop_start >= syl_end {
        CompactRange::EMPTY
    } else if contiguous {
        let first_start = out.syllables[text_loop_start].text_range.start;
        let last_end = out.syllables[syl_end - 1].text_range.end;
        CompactRange {
            start: first_start,
            end: last_end,
        }
    } else {
        tmp_text.clear();
        for syl in &out.syllables[text_loop_start..syl_end] {
            tmp_text.push_str(&out.text_arena[syl.text_range.to_range()]);
        }
        out.push_str(tmp_text)
    }
}

#[inline]
const fn parse_ssa_alignment(v: i32) -> Option<i32> {
    match v {
        1..=3 => Some(v),
        5..=7 => Some(v + 2),
        9..=11 => Some(v - 5),
        _ => None,
    }
}

/// Extracts the first inline `\an<1..=9>` or legacy SSA `\a<n>` alignment tag inside an
/// override block (`bytes` strictly between `{` and `}`), skipping nested `\t(...)` transforms.
#[cold]
#[inline(never)]
#[must_use]
fn parse_alignment_in_override_block(bytes: &[u8]) -> Option<i32> {
    let close = bytes.len();
    let mut j = 0usize;
    while j < close {
        if bytes[j] != b'\\' {
            j += 1;
            continue;
        }
        j += 1;
        while j < close && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if j + 1 < close && bytes[j] == b'a' && bytes[j + 1] == b'n' {
            j += 2;
            let mut val: i32 = 0;
            let mut digits = 0usize;
            while j < close && bytes[j].is_ascii_digit() {
                val = val
                    .saturating_mul(10)
                    .saturating_add(i32::from(bytes[j] - b'0'));
                digits += 1;
                j += 1;
            }
            if digits > 0 && (1..=9).contains(&val) {
                return Some(val);
            }
        } else if j < close && bytes[j] == b'a' {
            let k = j + 1;
            if k < close && bytes[k].is_ascii_digit() {
                j = k;
                let mut val: i32 = 0;
                while j < close && bytes[j].is_ascii_digit() {
                    val = val
                        .saturating_mul(10)
                        .saturating_add(i32::from(bytes[j] - b'0'));
                    j += 1;
                }
                if let Some(ass_an) = parse_ssa_alignment(val) {
                    return Some(ass_an);
                }
            } else {
                j += 1;
            }
        } else if j < close && bytes[j] == b't' {
            // Skip `\t(...)` transform arguments so nested tags do not override static alignment.
            j += 1;
            while j < close && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < close && bytes[j] == b'(' {
                j += 1;
                let mut depth = 1usize;
                while j < close && depth > 0 {
                    if bytes[j] == b'(' {
                        depth += 1;
                    } else if bytes[j] == b')' {
                        depth -= 1;
                    }
                    j += 1;
                }
            }
        }
    }
    None
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn preprocess_line_into(
    line_index: usize,
    event: &AssEvent,
    st_idx: usize,
    style: &AssStyle,
    furi_style: Option<(usize, &AssStyle)>,
    extents: &dyn TextExtents,
    generate_furigana: bool,
    tmp_text: &mut String,
    out: &mut KaraskelOutput,
) {
    let start_ms = event.start().as_ms().cast_signed();
    let end_ms = event.end().as_ms().cast_signed();
    let duration_ms = (end_ms - start_ms).max(0);

    // Deduplicate style_range when identical to previous line.
    let style_range = if let Some(prev) = out.lines.last()
        && &out.text_arena[prev.style_range.to_range()] == event.style()
    {
        prev.style_range
    } else {
        out.push_str(event.style())
    };

    let syl_start = out.syllables.len();
    let (contiguous, inline_alignment) =
        parse_syllables_into(event.text(), generate_furigana, furi_style.is_some(), out);
    let syl_end = out.syllables.len();

    // Assemble stripped line text into `out.text_arena`.
    // Fast path: if syllable texts are already contiguous in `text_arena`, slice directly.
    let line_text_range = assemble_line_text_range(syl_start, syl_end, contiguous, tmp_text, out);

    let lm = extents.extents(style, &out.text_arena[line_text_range.to_range()]);
    let margin_left = f64::from(if event.margin_l() > 0 {
        event.margin_l()
    } else {
        style.margin_l()
    });
    let margin_right = f64::from(if event.margin_r() > 0 {
        event.margin_r()
    } else {
        style.margin_r()
    });
    let margin_vert = f64::from(if event.margin_v() > 0 {
        event.margin_v()
    } else {
        style.margin_v()
    });
    let eff_alignment = inline_alignment.unwrap_or_else(|| style.alignment());
    let pos = compute_line_pos(
        out.meta.res_x,
        out.meta.res_y,
        eff_alignment,
        margin_left,
        margin_right,
        margin_vert,
        margin_vert,
        lm.width,
        lm.height,
    );
    let (left, center, right, x) = (pos.left, pos.center, pos.right, pos.x);
    let (top, middle, bottom, y) = (pos.top, pos.middle, pos.bottom, pos.y);
    let an = i32::from(pos.alignment);

    // Lay out syllable & furigana X coordinates relative to `line.left` (matching Aegisub 3.5.1
    // `karaskel.lua`, where `line.left + syl.center` yields the screen X coordinate).
    // `syl.left`, `syl.center`, `syl.right`, `syl.width` exclude leading/trailing whitespace.
    let mut cursor_x = 0.0;
    let layout_start = if syl_start < syl_end
        && out.syllables[syl_start].text_range.len() == 0
        && out.syllables[syl_start].furigana_range.len() == 0
    {
        out.syllables[syl_start].height = lm.height;
        syl_start + 1
    } else {
        syl_start
    };
    for s_idx in layout_start..syl_end {
        let (tr, pre_len, post_len, fr) = {
            let syl = &out.syllables[s_idx];
            (
                syl.text_range,
                syl.prespace_len,
                syl.postspace_len,
                syl.furigana_range,
            )
        };
        if tr.start == tr.end && fr.start == fr.end {
            let syl = &mut out.syllables[s_idx];
            syl.width = 0.0;
            syl.height = lm.height;
            syl.left = cursor_x;
            syl.center = cursor_x;
            syl.right = cursor_x;
            continue;
        }
        let core_start = tr.start + pre_len;
        let core_end = tr.end - post_len;

        let pre_w = if pre_len == 0 {
            0.0
        } else {
            cached_extents(
                st_idx,
                style,
                &out.text_arena,
                CompactRange {
                    start: tr.start,
                    end: core_start,
                },
                extents,
                &mut out.metric_cache,
            )
            .width
        };
        let sm = if core_start >= core_end {
            TextMetric {
                width: 0.0,
                height: lm.height,
                descent: lm.descent,
                ext_lead: lm.ext_lead,
            }
        } else {
            cached_extents(
                st_idx,
                style,
                &out.text_arena,
                CompactRange {
                    start: core_start,
                    end: core_end,
                },
                extents,
                &mut out.metric_cache,
            )
        };
        let post_w = if post_len == 0 {
            0.0
        } else {
            cached_extents(
                st_idx,
                style,
                &out.text_arena,
                CompactRange {
                    start: core_end,
                    end: tr.end,
                },
                extents,
                &mut out.metric_cache,
            )
            .width
        };

        let syl_left = cursor_x + pre_w;
        let syl_center = syl_left + sm.width * 0.5;
        let syl_right = syl_left + sm.width;
        {
            let syl = &mut out.syllables[s_idx];
            syl.width = sm.width;
            syl.height = sm.height;
            syl.left = syl_left;
            syl.center = syl_center;
            syl.right = syl_right;
        }

        let furi_count = fr.len();
        if furi_count == 1 {
            let f_idx = fr.start as usize;
            let ftr = out.furigana[f_idx].text_range;
            let (fw, fh) = if let Some((fi, fst)) = furi_style {
                let fm = cached_extents(
                    fi,
                    fst,
                    &out.text_arena,
                    ftr,
                    extents,
                    &mut out.metric_cache,
                );
                (fm.width, fm.height)
            } else {
                let fm = cached_extents(
                    st_idx,
                    style,
                    &out.text_arena,
                    ftr,
                    extents,
                    &mut out.metric_cache,
                );
                (fm.width * 0.5, fm.height * 0.5)
            };
            let f = &mut out.furigana[f_idx];
            f.width = fw;
            f.height = fh;
            f.bottom = top;
            f.middle = top - fh * 0.5;
            f.top = top - fh;
            match f.align {
                FuriganaAlign::Left => {
                    f.left = syl_left;
                    f.center = syl_left + fw * 0.5;
                    f.right = syl_left + fw;
                }
                FuriganaAlign::Right => {
                    f.right = syl_right;
                    f.center = syl_right - fw * 0.5;
                    f.left = syl_right - fw;
                }
                FuriganaAlign::Default | FuriganaAlign::ForceCenter => {
                    f.center = syl_center;
                    f.left = syl_center - fw * 0.5;
                    f.right = syl_center + fw * 0.5;
                }
            }
        } else if furi_count > 1 {
            let mut default_total_w = 0.0;
            let mut default_count = 0usize;
            for f_idx in fr.to_range() {
                let ftr = out.furigana[f_idx].text_range;
                let (fw, fh) = if let Some((fi, fst)) = furi_style {
                    let fm = cached_extents(
                        fi,
                        fst,
                        &out.text_arena,
                        ftr,
                        extents,
                        &mut out.metric_cache,
                    );
                    (fm.width, fm.height)
                } else {
                    let fm = cached_extents(
                        st_idx,
                        style,
                        &out.text_arena,
                        ftr,
                        extents,
                        &mut out.metric_cache,
                    );
                    (fm.width * 0.5, fm.height * 0.5)
                };
                let f = &mut out.furigana[f_idx];
                f.width = fw;
                f.height = fh;
                f.bottom = top;
                f.middle = top - fh * 0.5;
                f.top = top - fh;
                if f.align == FuriganaAlign::Default {
                    default_total_w += fw;
                    default_count += 1;
                }
            }

            let mut default_cursor = syl_center - default_total_w * 0.5;
            for f_idx in fr.to_range() {
                let f = &mut out.furigana[f_idx];
                let fw = f.width;
                match f.align {
                    FuriganaAlign::Left => {
                        f.left = syl_left;
                        f.center = syl_left + fw * 0.5;
                        f.right = syl_left + fw;
                    }
                    FuriganaAlign::Right => {
                        f.right = syl_right;
                        f.center = syl_right - fw * 0.5;
                        f.left = syl_right - fw;
                    }
                    FuriganaAlign::ForceCenter => {
                        f.center = syl_center;
                        f.left = syl_center - fw * 0.5;
                        f.right = syl_center + fw * 0.5;
                    }
                    FuriganaAlign::Default => {
                        if default_count > 1 {
                            f.left = default_cursor;
                            f.center = default_cursor + fw * 0.5;
                            f.right = default_cursor + fw;
                            default_cursor += fw;
                        } else {
                            f.center = syl_center;
                            f.left = syl_center - fw * 0.5;
                            f.right = syl_center + fw * 0.5;
                        }
                    }
                }
            }
        }
        cursor_x += pre_w + sm.width + post_w;
    }

    out.lines.push(PreprocessedLine {
        line_index,
        start_ms,
        end_ms,
        duration_ms,
        style_range,
        text_range: line_text_range,
        width: lm.width,
        height: lm.height,
        descent: lm.descent,
        ext_lead: lm.ext_lead,
        left,
        center,
        right,
        top,
        middle,
        bottom,
        x,
        y,
        alignment: u8::try_from(an).unwrap_or(2),
        syllables_range: CompactRange::from_usize(syl_start, syl_end),
    });
}

#[inline]
fn cached_extents(
    style_idx: usize,
    style: &AssStyle,
    arena: &str,
    range: CompactRange,
    extents: &dyn TextExtents,
    cache: &mut [StyleMetricCache],
) -> TextMetric {
    let text = &arena[range.to_range()];
    let len = text.len();
    if len <= 16
        && let Some(sc) = cache.get_mut(style_idx)
    {
        #[allow(clippy::cast_possible_truncation)]
        let len_u8 = len as u8;
        let key = pack_inline_key(text.as_bytes());
        let h = fx_hash_inline(len_u8, key);
        let mask = sc.slots.len() - 1;
        #[allow(clippy::cast_possible_truncation)]
        let mut idx = (h as usize) & mask;
        loop {
            let slot = &sc.slots[idx];
            if slot.epoch != sc.epoch {
                let m = extents.extents(style, text);
                if sc.len < 2048 {
                    sc.slots[idx] = MetricCacheSlot {
                        key,
                        epoch: sc.epoch,
                        len: len_u8,
                        metric: m,
                    };
                    sc.len += 1;
                    if sc.len * 2 >= sc.slots.len() && sc.slots.len() < 4096 {
                        sc.grow();
                    }
                }
                return m;
            }
            if slot.len == len_u8 && slot.key == key {
                return slot.metric;
            }
            idx = (idx + 1) & mask;
        }
    } else if len <= 24
        && let Some(sc) = cache.get_mut(style_idx)
    {
        #[allow(clippy::cast_possible_truncation)]
        let len_u8 = len as u8;
        let h = fx_hash_bytes(text.as_bytes());
        let packed_range = (u64::from(range.end) << 32) | u64::from(range.start);
        let mask = sc.slots.len() - 1;
        #[allow(clippy::cast_possible_truncation)]
        let mut idx = (h as usize) & mask;
        loop {
            let slot = &sc.slots[idx];
            if slot.epoch != sc.epoch {
                let m = extents.extents(style, text);
                if sc.len < 2048 {
                    sc.slots[idx] = MetricCacheSlot {
                        key: [h, packed_range],
                        epoch: sc.epoch,
                        len: len_u8,
                        metric: m,
                    };
                    sc.len += 1;
                    if sc.len * 2 >= sc.slots.len() && sc.slots.len() < 4096 {
                        sc.grow();
                    }
                }
                return m;
            }
            if slot.len == len_u8 && slot.key[0] == h {
                #[allow(clippy::cast_possible_truncation)]
                let s_start = (slot.key[1] as u32) as usize;
                let s_end = (slot.key[1] >> 32) as usize;
                if &arena[s_start..s_end] == text {
                    return slot.metric;
                }
            }
            idx = (idx + 1) & mask;
        }
    }
    extents.extents(style, text)
}

#[inline]
fn push_plain_text_escaped(out: &mut KaraskelOutput, s: &str) {
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut last = 0usize;
    let mut i = 0usize;
    while i + 1 < len {
        if bytes[i] == b'\\' {
            let next = bytes[i + 1];
            if next == b'N' || next == b'n' {
                out.text_arena.push_str(&s[last..i]);
                out.text_arena.push(' ');
                i += 2;
                last = i;
                continue;
            }
            if next == b'h' {
                out.text_arena.push_str(&s[last..i]);
                out.text_arena.push('\u{00A0}');
                i += 2;
                last = i;
                continue;
            }
        }
        i += 1;
    }
    out.text_arena.push_str(&s[last..]);
}

#[inline]
fn last_char_maybe_ws(b: &[u8]) -> bool {
    let len = b.len();
    if len == 0 {
        return false;
    }
    let last = b[len - 1];
    if last < 0x80 {
        last <= b' '
    } else {
        let mut lb_i = len - 1;
        while lb_i > 0 && (b[lb_i] & 0xC0) == 0x80 {
            lb_i -= 1;
        }
        matches!(b[lb_i], 0xC2 | 0xE1 | 0xE2 | 0xE3)
    }
}

#[inline]
fn whitespace_lens(s: &str) -> (u32, u32) {
    let b = s.as_bytes();
    let len = b.len();
    if len == 0 {
        return (0, 0);
    }
    let first = b[0];
    let first_maybe_ws = first <= b' ' || matches!(first, 0xC2 | 0xE1 | 0xE2 | 0xE3);
    let last_maybe_ws = last_char_maybe_ws(b);
    if !first_maybe_ws && !last_maybe_ws {
        return (0, 0);
    }
    let mut lead = 0usize;
    if first_maybe_ws {
        while lead < len {
            let c = b[lead];
            if c < 0x80 {
                if c.is_ascii_whitespace() {
                    lead += 1;
                } else {
                    break;
                }
            } else {
                let rest = &s[lead..];
                lead += rest.len() - rest.trim_start().len();
                break;
            }
        }
    }
    let mut trail = 0usize;
    if last_maybe_ws {
        let mut end = len;
        while end > lead {
            let c = b[end - 1];
            if c < 0x80 {
                if c.is_ascii_whitespace() {
                    end -= 1;
                    trail += 1;
                } else {
                    break;
                }
            } else {
                let rest = &s[lead..end];
                trail += rest.len() - rest.trim_end().len();
                break;
            }
        }
    }

    (
        u32::try_from(lead).unwrap_or(u32::MAX),
        u32::try_from(trail).unwrap_or(u32::MAX),
    )
}

#[cold]
#[inline(never)]
fn resolve_pending_fx(out: &mut KaraskelOutput, fx: &str, cur_fx_range: &mut CompactRange) {
    if fx.is_empty() {
        *cur_fx_range = CompactRange::EMPTY;
    } else {
        *cur_fx_range = out.push_str(fx);
    }
}

#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    clippy::inline_always
)]
#[inline(always)]
fn flush_syl(
    out: &mut KaraskelOutput,
    generate_furigana: bool,
    has_furi_style: bool,
    line_syl_base: usize,
    syl_counter: &mut usize,
    cur_ms: &mut i64,
    cur_dur_ms: &mut i64,
    cur_has_k: &mut bool,
    cur_tag: &'static str,
    cur_fx_range: &mut CompactRange,
    pending_fx: &mut Option<&str>,
    cur_hl_start: &mut usize,
    cur_text_start: &mut usize,
) -> bool {
    let start_time = *cur_ms;
    let end_time = start_time.saturating_add(*cur_dur_ms);
    let raw_end = out.text_arena.len();

    // Fast path for the common empty 0-th pre-karaoke syllable (`{\k...}` at start of line).
    if !*cur_has_k && *cur_text_start == raw_end && pending_fx.is_none() {
        let pos = CompactRange::from_usize(raw_end, raw_end);
        let hl_pos = CompactRange::from_usize(*cur_hl_start, out.highlights.len());
        let furi_pos = CompactRange::from_usize(out.furigana.len(), out.furigana.len());
        out.syllables.push(KaraskelSyllable {
            i: 0,
            start_time,
            end_time,
            duration: 0,
            mid_time: start_time,
            kdur: 0,
            tag: cur_tag,
            text_range: pos,
            prespace_len: 0,
            postspace_len: 0,
            inline_fx_range: *cur_fx_range,
            width: 0.0,
            height: 0.0,
            left: 0.0,
            center: 0.0,
            right: 0.0,
            highlights_range: hl_pos,
            furigana_range: furi_pos,
        });
        return true;
    }

    // Aegisub `karaskel.lua` multi-highlight syntax: a syllable whose trimmed text is `#` or
    // fullwidth `＃` merges its timing slice as an additional highlight on the preceding syllable.
    let raw_slice = &out.text_arena[*cur_text_start..raw_end];
    let rb = raw_slice.as_bytes();
    let is_hash = if rb.len() == 1 {
        rb[0] == b'#'
    } else if rb.len() == 3 && rb == [0xEF, 0xBC, 0x83] {
        true
    } else if !rb.is_empty()
        && (rb[0] <= b' ' || matches!(rb[0], 0xC2 | 0xE1 | 0xE2 | 0xE3) || last_char_maybe_ws(rb))
    {
        let t = raw_slice.trim();
        t == "#" || t == "＃"
    } else {
        false
    };
    if *syl_counter > 0
        && out.syllables.len() > line_syl_base
        && is_hash
        && let Some(prev) = out.syllables.last_mut()
    {
        if out.highlights.len() == *cur_hl_start {
            out.highlights.push(Highlight {
                start_time,
                end_time,
                duration: *cur_dur_ms,
            });
        }
        let hl_end = out.highlights.len();
        prev.end_time = end_time;
        prev.duration = prev.duration.saturating_add(*cur_dur_ms);
        prev.mid_time = prev.start_time.saturating_add(prev.duration / 2);
        prev.kdur = prev.duration / 10;
        prev.highlights_range.end = u32::try_from(hl_end).unwrap_or(u32::MAX);
        out.text_arena.truncate(*cur_text_start);
        let mut contiguous = true;
        if let Some(fx) = pending_fx.take() {
            resolve_pending_fx(out, fx, cur_fx_range);
            if !fx.is_empty() {
                contiguous = false;
            }
        }
        *cur_ms = end_time;
        *cur_dur_ms = 0;
        *cur_has_k = false;
        *cur_hl_start = hl_end;
        *cur_text_start = out.text_arena.len();
        return contiguous;
    }

    let mut contiguous = true;
    if let Some(fx) = pending_fx.take() {
        resolve_pending_fx(out, fx, cur_fx_range);
        contiguous = false;
    }

    let furi_start = out.furigana.len();
    let mut final_text_end = raw_end;

    if generate_furigana && let Some(pipe_rel) = out.text_arena[*cur_text_start..raw_end].find('|')
    {
        let first_pipe_abs = *cur_text_start + pipe_rel;
        final_text_end = first_pipe_abs;
        contiguous = false;
        let mut seg_start = first_pipe_abs + 1;
        while seg_start < raw_end {
            let seg_end = out.text_arena[seg_start..raw_end]
                .find('|')
                .map_or(raw_end, |rel| seg_start + rel);
            if seg_start < seg_end {
                let (align, furi_text_start) = match out.text_arena.as_bytes()[seg_start] {
                    b'!' => (FuriganaAlign::ForceCenter, seg_start + 1),
                    b'<' => (FuriganaAlign::Left, seg_start + 1),
                    b'>' => (FuriganaAlign::Right, seg_start + 1),
                    _ => (FuriganaAlign::Default, seg_start),
                };
                if furi_text_start < seg_end {
                    out.furigana.push(FuriganaEntry {
                        text_range: CompactRange::from_usize(furi_text_start, seg_end),
                        align,
                        used_furigana_style: has_furi_style,
                        start_time,
                        end_time,
                        duration: *cur_dur_ms,
                        width: 0.0,
                        height: 0.0,
                        left: 0.0,
                        center: 0.0,
                        right: 0.0,
                        top: 0.0,
                        middle: 0.0,
                        bottom: 0.0,
                    });
                }
            }
            seg_start = seg_end + 1;
        }
    }

    let (prespace_len, postspace_len) =
        whitespace_lens(&out.text_arena[*cur_text_start..final_text_end]);

    if out.highlights.len() == *cur_hl_start && *cur_dur_ms > 0 {
        out.highlights.push(Highlight {
            start_time,
            end_time,
            duration: *cur_dur_ms,
        });
    }
    let hl_end = out.highlights.len();
    let furi_end = out.furigana.len();
    let idx = if *cur_has_k {
        *syl_counter += 1;
        *syl_counter
    } else {
        0
    };

    out.syllables.push(KaraskelSyllable {
        i: idx,
        start_time,
        end_time,
        duration: *cur_dur_ms,
        mid_time: start_time.saturating_add(*cur_dur_ms / 2),
        kdur: *cur_dur_ms / 10,
        tag: cur_tag,
        text_range: CompactRange::from_usize(*cur_text_start, final_text_end),
        prespace_len,
        postspace_len,
        inline_fx_range: *cur_fx_range,
        width: 0.0,
        height: 0.0,
        left: 0.0,
        center: 0.0,
        right: 0.0,
        highlights_range: CompactRange::from_usize(*cur_hl_start, hl_end),
        furigana_range: CompactRange::from_usize(furi_start, furi_end),
    });

    *cur_ms = end_time;
    *cur_dur_ms = 0;
    *cur_has_k = false;
    *cur_hl_start = hl_end;
    *cur_text_start = out.text_arena.len();
    contiguous
}

#[allow(clippy::too_many_lines)]
fn parse_syllables_into(
    text: &str,
    generate_furigana: bool,
    has_furi_style: bool,
    out: &mut KaraskelOutput,
) -> (bool, Option<i32>) {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut pos = 0usize;
    let mut inline_alignment: Option<i32> = None;
    let mut cur_ms = 0i64;
    let mut cur_fx_range = CompactRange::EMPTY;
    let mut pending_fx: Option<&str> = None;
    let mut cur_tag: &'static str = "";
    let mut cur_dur_ms = 0i64;
    let mut cur_has_k = false;
    let mut cur_hl_start = out.highlights.len();
    let mut cur_text_start = out.text_arena.len();
    // In Aegisub `aegisub.parse_karaoke_data` + `karaskel.preproc_line_text`, the 0-th
    // pre-karaoke syllable (`kara[0]`) always exists even when the line begins with `{\k...}`.
    let mut have_started = true;
    let mut syl_counter = 0usize;
    let line_syl_base = out.syllables.len();
    let mut contiguous = true;

    while pos < len {
        if bytes[pos] == b'{' {
            // Fast path for the dominant `{\k<digits>}` / `{\K<digits>}` block (single pass).
            if pos + 4 < len
                && bytes[pos + 1] == b'\\'
                && (bytes[pos + 2] == b'k' || bytes[pos + 2] == b'K')
                && bytes[pos + 3].is_ascii_digit()
            {
                let mut k = pos + 3;
                let mut cs = u32::from(bytes[k] - b'0');
                k += 1;
                while k < len && bytes[k].is_ascii_digit() {
                    cs = cs
                        .saturating_mul(10)
                        .saturating_add(u32::from(bytes[k] - b'0'));
                    k += 1;
                }
                if k < len && bytes[k] == b'}' {
                    if have_started {
                        if !cur_has_k
                            && cur_text_start == out.text_arena.len()
                            && pending_fx.is_none()
                        {
                            let pos_r = CompactRange::from_usize(cur_text_start, cur_text_start);
                            let hl_r = CompactRange::from_usize(cur_hl_start, out.highlights.len());
                            let furi_r =
                                CompactRange::from_usize(out.furigana.len(), out.furigana.len());
                            out.syllables.push(KaraskelSyllable {
                                i: 0,
                                start_time: cur_ms,
                                end_time: cur_ms,
                                duration: 0,
                                mid_time: cur_ms,
                                kdur: 0,
                                tag: cur_tag,
                                text_range: pos_r,
                                prespace_len: 0,
                                postspace_len: 0,
                                inline_fx_range: cur_fx_range,
                                width: 0.0,
                                height: 0.0,
                                left: 0.0,
                                center: 0.0,
                                right: 0.0,
                                highlights_range: hl_r,
                                furigana_range: furi_r,
                            });
                        } else {
                            contiguous &= flush_syl(
                                out,
                                generate_furigana,
                                has_furi_style,
                                line_syl_base,
                                &mut syl_counter,
                                &mut cur_ms,
                                &mut cur_dur_ms,
                                &mut cur_has_k,
                                cur_tag,
                                &mut cur_fx_range,
                                &mut pending_fx,
                                &mut cur_hl_start,
                                &mut cur_text_start,
                            );
                        }
                    }
                    let dur = i64::from(cs) * 10;
                    let hl_start = cur_ms.saturating_add(cur_dur_ms);
                    out.highlights.push(Highlight {
                        start_time: hl_start,
                        end_time: hl_start.saturating_add(dur),
                        duration: dur,
                    });
                    cur_dur_ms = cur_dur_ms.saturating_add(dur);
                    cur_has_k = true;
                    cur_tag = if bytes[pos + 2] == b'K' { "K" } else { "k" };
                    have_started = true;
                    pos = k + 1;
                    continue;
                }
            }
            let mut close = pos + 1;
            while close < len && bytes[close] != b'}' {
                close += 1;
            }
            if close < len {
                let block = &bytes[pos + 1..close];
                if inline_alignment.is_none() && block.contains(&b'a') {
                    inline_alignment = parse_alignment_in_override_block(block);
                }
                let mut i = pos + 1;
                while i < close {
                    if bytes[i] == b'\\' {
                        i += 1;
                        let part_start = i;
                        while i < close && bytes[i] != b'\\' {
                            i += 1;
                        }
                        let part = &text[part_start..i];
                        if let Some(fx_name) = part.strip_prefix('-') {
                            if have_started && block_has_k_tag(&text[i..close]) {
                                contiguous &= flush_syl(
                                    out,
                                    generate_furigana,
                                    has_furi_style,
                                    line_syl_base,
                                    &mut syl_counter,
                                    &mut cur_ms,
                                    &mut cur_dur_ms,
                                    &mut cur_has_k,
                                    cur_tag,
                                    &mut cur_fx_range,
                                    &mut pending_fx,
                                    &mut cur_hl_start,
                                    &mut cur_text_start,
                                );
                                have_started = false;
                            }
                            pending_fx = Some(fx_name);
                            continue;
                        }
                        if let Some(kt_cs) = parse_kt_tag(part) {
                            if have_started {
                                contiguous &= flush_syl(
                                    out,
                                    generate_furigana,
                                    has_furi_style,
                                    line_syl_base,
                                    &mut syl_counter,
                                    &mut cur_ms,
                                    &mut cur_dur_ms,
                                    &mut cur_has_k,
                                    cur_tag,
                                    &mut cur_fx_range,
                                    &mut pending_fx,
                                    &mut cur_hl_start,
                                    &mut cur_text_start,
                                );
                                have_started = false;
                            }
                            cur_ms = i64::from(kt_cs) * 10;
                            continue;
                        }
                        if let Some((tag, cs)) = parse_k_tag(part) {
                            if have_started {
                                contiguous &= flush_syl(
                                    out,
                                    generate_furigana,
                                    has_furi_style,
                                    line_syl_base,
                                    &mut syl_counter,
                                    &mut cur_ms,
                                    &mut cur_dur_ms,
                                    &mut cur_has_k,
                                    cur_tag,
                                    &mut cur_fx_range,
                                    &mut pending_fx,
                                    &mut cur_hl_start,
                                    &mut cur_text_start,
                                );
                            }
                            let dur = i64::from(cs) * 10;
                            let hl_start = cur_ms.saturating_add(cur_dur_ms);
                            out.highlights.push(Highlight {
                                start_time: hl_start,
                                end_time: hl_start.saturating_add(dur),
                                duration: dur,
                            });
                            cur_dur_ms = cur_dur_ms.saturating_add(dur);
                            cur_has_k = true;
                            cur_tag = tag;
                            have_started = true;
                        }
                    } else {
                        i += 1;
                    }
                }
                pos = close + 1;
                continue;
            }
            // Unclosed `{`: no `}` exists anywhere in `text[pos + 1..]`, so treat the remainder
            // as literal text (matching Aegisub `karaskel.lua` without looping forever).
            let rest = &text[pos..];
            if rest.as_bytes().contains(&b'\\') {
                push_plain_text_escaped(out, rest);
            } else {
                out.text_arena.push_str(rest);
            }
            have_started = true;
            break;
        }
        let mut next_open = pos;
        let mut has_backslash = false;
        while next_open < len {
            let b = bytes[next_open];
            if b == b'{' {
                break;
            }
            if b == b'\\' {
                has_backslash = true;
            }
            next_open += 1;
        }
        let plain = &text[pos..next_open];
        if has_backslash {
            push_plain_text_escaped(out, plain);
        } else {
            out.text_arena.push_str(plain);
        }
        have_started = true;
        pos = next_open;
    }

    if have_started {
        // [AEGISUB] LuaParseKaraokeData inserts a sentinel before the parser's
        // final text syllable, even when no karaoke tag ever caused a flush.
        if !cur_has_k && out.templater_mode && out.syllables.len() == line_syl_base {
            let mut zero = KaraskelSyllable::synthetic_char(0, 0, 0.0, 0.0, 0.0);
            // The two independent Lua tables can share one immutable zero-time slice.
            out.highlights.push(Highlight {
                start_time: 0,
                end_time: 0,
                duration: 0,
            });
            zero.highlights_range = CompactRange::from_usize(cur_hl_start, out.highlights.len());
            out.syllables.push(zero);
            cur_has_k = true;
            cur_tag = "k";
        }
        contiguous &= flush_syl(
            out,
            generate_furigana,
            has_furi_style,
            line_syl_base,
            &mut syl_counter,
            &mut cur_ms,
            &mut cur_dur_ms,
            &mut cur_has_k,
            cur_tag,
            &mut cur_fx_range,
            &mut pending_fx,
            &mut cur_hl_start,
            &mut cur_text_start,
        );
    }
    (contiguous, inline_alignment)
}

#[inline]
fn block_has_k_tag(rest: &str) -> bool {
    let mut i = 0;
    let b = rest.as_bytes();
    while i < b.len() {
        if b[i] == b'\\' {
            i += 1;
            let start = i;
            while i < b.len() && b[i] != b'\\' {
                i += 1;
            }
            if parse_k_tag(&rest[start..i]).is_some() {
                return true;
            }
        } else {
            i += 1;
        }
    }
    false
}

#[inline]
fn parse_signed_cs(b: &[u8], mut i: usize) -> Option<u32> {
    let len = b.len();
    while i < len && (b[i] == b' ' || b[i] == b'\t') {
        i += 1;
    }
    let mut is_neg = false;
    if i < len {
        if b[i] == b'-' {
            is_neg = true;
            i += 1;
        } else if b[i] == b'+' {
            i += 1;
        }
    }
    let mut val = 0u64;
    let mut digits = 0usize;
    while i < len && b[i].is_ascii_digit() {
        val = val
            .saturating_mul(10)
            .saturating_add(u64::from(b[i] - b'0'));
        digits += 1;
        i += 1;
    }
    if digits == 0 {
        return None;
    }
    if is_neg {
        Some(0)
    } else {
        Some(u32::try_from(val).unwrap_or(u32::MAX))
    }
}

#[inline]
fn parse_kt_tag(part: &str) -> Option<u32> {
    let b = part.as_bytes();
    if b.len() >= 2 && b[0] == b'k' && b[1] == b't' {
        parse_signed_cs(b, 2)
    } else {
        None
    }
}

#[inline]
fn parse_k_tag(part: &str) -> Option<(&'static str, u32)> {
    let b = part.as_bytes();
    let (canon, i) = match *b.first()? {
        b'k' => match b.get(1) {
            Some(b'f') => ("kf", 2),
            Some(b'o') => ("ko", 2),
            _ => ("k", 1),
        },
        b'K' => ("K", 1),
        _ => return None,
    };
    parse_signed_cs(b, i).map(|cs| (canon, cs))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MonoExtents;
    impl TextExtents for MonoExtents {
        fn extents(&self, style: &AssStyle, text: &str) -> TextMetric {
            #[allow(clippy::cast_precision_loss)]
            let w = (text.chars().count() as f64) * (style.fontsize() * 0.25);
            TextMetric {
                width: w,
                height: style.fontsize() * 0.5,
                descent: 4.0,
                ext_lead: 0.0,
            }
        }
    }

    #[test]
    fn preprocesses_syllables_inline_fx_furigana_prefixes_style_and_templates() {
        let raw = "\
[Script Info]
PlayResX: 1920
PlayResY: 1080

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Romaji,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,20,20,30,1
Style: Romaji-furigana,Arial,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,1,1,2,20,20,30,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Comment: 0,0:00:00.00,0:00:00.00,Romaji,,0,0,0,template syl noblank fx glow loop 3,{\\pos($center,$middle)}
Dialogue: 0,0:00:01.00,0:00:03.00,Romaji,,0,0,0,,{\\k50\\-glow}夢|<ゆめ{\\k30}光|>ひかり{\\kf50}星|!ほし{\\kf50}#
";
        let script = ass_core::parse_ass(raw).value;
        let out = preprocess_script(&script, &MonoExtents, true);

        assert_eq!(out.meta.res_x, 1920.0);
        assert_eq!(out.templates.len(), 1);
        let tpl = &out.templates[0];
        assert_eq!(tpl.kind, TemplateKind::Template);
        assert_eq!(tpl.class, TemplateClass::Syl);
        assert!(tpl.modifiers.noblank);
        assert_eq!(tpl.modifiers.fx.as_deref(), Some("glow"));
        assert_eq!(tpl.modifiers.loop_count, Some(3));

        assert_eq!(out.lines.len(), 1);
        let line = &out.lines[0];
        let syls = out.line_syllables(line);
        assert_eq!(syls.len(), 4);
        assert_eq!(out.line_kara_count(line), 3);
        assert_eq!(syls[0].i, 0);
        assert_eq!(out.syllable_text(&syls[0]), "");
        assert!((syls[0].left - 0.0).abs() < 1e-6);
        assert_eq!(syls[1].i, 1);
        assert_eq!(out.syllable_text(&syls[1]), "夢");
        assert_eq!(out.syllable_fx(&syls[1]), "glow");
        assert!((syls[1].left - 0.0).abs() < 1e-6);
        assert_eq!(line.halign(), "center");
        assert_eq!(line.valign(), "bottom");

        let f0 = &out.syllable_furigana(&syls[1])[0];
        assert_eq!(out.furigana_text(f0), "ゆめ");
        assert_eq!(f0.align, FuriganaAlign::Left);
        assert!(f0.used_furigana_style);
        assert!((f0.left - syls[1].left).abs() < 1e-6);
        assert!(f0.bottom <= line.top + 1e-6);
        assert!(f0.top < line.top);

        let f1 = &out.syllable_furigana(&syls[2])[0];
        assert_eq!(f1.align, FuriganaAlign::Right);
        assert!((f1.right - syls[2].right).abs() < 1e-6);

        let f2 = &out.syllable_furigana(&syls[3])[0];
        assert_eq!(f2.align, FuriganaAlign::ForceCenter);
        assert_eq!(out.syllable_highlights(&syls[3]).len(), 2);
        assert_eq!(syls[3].duration, 1000);
    }

    #[test]
    fn unclosed_brace_does_not_hang_and_lead_in_k_tags_stay_separate() {
        let raw = "\
[Script Info]
PlayResX: 1920
PlayResY: 1080

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,{\\k20}hi {unclosed
Dialogue: 0,0:00:03.00,0:00:05.00,Default,,0,0,0,,{\\k50}{\\k40}a{\\k0}
";
        let script = ass_core::parse_ass(raw).value;
        let out = preprocess_script(&script, &MonoExtents, true);

        let syls0 = out.line_syllables(&out.lines[0]);
        assert_eq!(syls0.len(), 2);
        assert_eq!(syls0[0].i, 0);
        assert_eq!(out.syllable_text(&syls0[0]), "");
        assert_eq!(out.syllable_text(&syls0[1]), "hi {unclosed");

        let syls1 = out.line_syllables(&out.lines[1]);
        assert_eq!(syls1.len(), 4);
        assert_eq!(syls1[0].i, 0);
        assert_eq!(out.syllable_text(&syls1[0]), "");
        assert_eq!(syls1[0].start_time, 0);
        assert_eq!(syls1[0].duration, 0);
        assert_eq!(out.syllable_text(&syls1[1]), "");
        assert_eq!(syls1[1].start_time, 0);
        assert_eq!(syls1[1].duration, 500);
        assert_eq!(out.syllable_text(&syls1[2]), "a");
        assert_eq!(syls1[2].start_time, 500);
        assert_eq!(syls1[2].duration, 400);
        assert_eq!(out.syllable_text(&syls1[3]), "");
        assert_eq!(syls1[3].start_time, 900);
        assert_eq!(syls1[3].duration, 0);
    }

    #[test]
    fn pre_karaoke_text_gets_index_zero_and_mid_syl_fx_does_not_split() {
        let raw = "\
[Script Info]
PlayResX: 1280

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:03.00,default,,0,0,0,,pre {\\k 50}ab{\\-glow}cd{\\k-10}ef{\\k20} ＃
Dialogue: 0,0:00:03.00,0:00:05.00,Default,,0,0,0,,plain\\Nline\\hhere
";
        let script = ass_core::parse_ass(raw).value;
        let out = preprocess_script(&script, &MonoExtents, true);
        assert_eq!(out.meta.res_x, 1280.0);
        assert_eq!(out.meta.res_y, 1024.0);

        let syls0 = out.line_syllables(&out.lines[0]);
        assert_eq!(syls0.len(), 3);
        assert_eq!(syls0[0].i, 0);
        assert_eq!(out.syllable_text(&syls0[0]), "pre ");
        assert_eq!(out.syllable_prespace(&syls0[0]), "");
        assert_eq!(out.syllable_text_spacestripped(&syls0[0]), "pre");
        assert_eq!(out.syllable_postspace(&syls0[0]), " ");
        assert_eq!(syls0[0].width, 30.0);

        assert_eq!(syls0[1].i, 1);
        assert_eq!(syls0[1].duration, 500);
        assert_eq!(syls0[1].mid_time, 250);
        assert_eq!(syls0[1].kdur, 50);
        assert_eq!(out.syllable_text(&syls0[1]), "abcd");
        assert_eq!(out.syllable_fx(&syls0[1]), "glow");

        // `\k-10` clamped to 0, followed by `\k20 ＃` merged as multi-highlight!
        assert_eq!(syls0[2].i, 2);
        assert_eq!(out.syllable_text(&syls0[2]), "ef");
        assert_eq!(syls0[2].duration, 200);
        assert_eq!(out.syllable_highlights(&syls0[2]).len(), 2);

        let syls1 = out.line_syllables(&out.lines[1]);
        assert_eq!(syls1.len(), 1);
        assert_eq!(syls1[0].i, 0);
        assert_eq!(out.line_text(&out.lines[1]), "plain line\u{00A0}here");
    }

    #[test]
    fn multiple_furigana_segments_and_unified_classifier() {
        let raw = "\
[Script Info]
PlayResX: 1920
PlayResY: 1080

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,mixin syl nobase notime nokeepbreak repeat 2,{\\bord2}
Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,{\\k50}東京|とう|!きょう
";
        let script = ass_core::parse_ass(raw).value;
        let out = preprocess_script(&script, &MonoExtents, true);
        assert_eq!(out.templates.len(), 1);
        let tpl = &out.templates[0];
        assert_eq!(tpl.kind, TemplateKind::Mixin);
        assert!(tpl.modifiers.nobase);
        assert!(tpl.modifiers.notime);
        assert!(tpl.modifiers.nokeepbreak);
        assert_eq!(tpl.modifiers.loop_count, Some(2));

        let syl = &out.line_syllables(&out.lines[0])[1];
        assert_eq!(out.syllable_text(syl), "東京");
        let furis = out.syllable_furigana(syl);
        assert_eq!(furis.len(), 2);
        assert_eq!(out.furigana_text(&furis[0]), "とう");
        assert_eq!(furis[0].align, FuriganaAlign::Default);
        assert_eq!(out.furigana_text(&furis[1]), "きょう");
        assert_eq!(furis[1].align, FuriganaAlign::ForceCenter);

        // Verify `code char`, `code furi`, and `template line char` classes.
        let code_char = classify_template_effect("code char").expect("code char");
        assert_eq!(
            (code_char.0, code_char.1, code_char.2.char_mode),
            (TemplateKind::Code, TemplateClass::Char, true)
        );
        let code_furi = classify_template_effect("code furi").expect("code furi");
        assert_eq!(
            (code_furi.0, code_furi.1, code_furi.2.furi_mode),
            (TemplateKind::Code, TemplateClass::Furi, true)
        );
        let line_char = classify_template_effect("template line char").expect("template line char");
        assert_eq!(
            (
                line_char.0,
                line_char.1,
                line_char.2.line_mode,
                line_char.2.char_mode
            ),
            (TemplateKind::Template, TemplateClass::Line, true, true)
        );
    }

    #[test]
    fn furi_style_lookup_non_ascii_boundary_and_hash_with_inline_fx_never_panic() {
        // Style "AB" (2 bytes) + "-furigana" (9 bytes) = 11 bytes.
        // Style "ệệệAB" has 3+3+3+2 = 11 bytes, where byte offset 2 lands inside 'ệ'!
        let raw = "\
[Script Info]
PlayResX: inf
PlayResY: NaN

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: AB,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1
Style: ệệệAB,Arial,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,1,1,2,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:03.00,AB,,0,0,0,,{\\k50}a{\\k20\\-glow}#{\\k30}b
";
        let script = ass_core::parse_ass(raw).value;
        let out = preprocess_script(&script, &MonoExtents, true);
        assert_eq!(out.meta.res_x, 384.0);
        assert_eq!(out.meta.res_y, 288.0);
        let syls = out.line_syllables(&out.lines[0]);
        assert_eq!(syls.len(), 3);
        assert_eq!(syls[0].i, 0);
        assert_eq!(out.syllable_text(&syls[1]), "a");
        assert_eq!(syls[1].duration, 700);
        assert_eq!(out.syllable_text(&syls[2]), "b");
        assert_eq!(out.syllable_fx(&syls[2]), "glow");
    }

    #[test]
    fn kt_tag_trailing_unicode_ws_hash_rtl_empty_and_metric_cache_equivalence() {
        let raw = "\
[Script Info]
PlayResX: 1920
PlayResY: 1080

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:05.00,Default,,0,0,0,,{\\k30}a{\\kt100\\k20}b{\\kt200}{\\kf40}c
Dialogue: 0,0:00:05.00,0:00:08.00,Default,,0,0,0,,{\\k50}星{\\k30}#\u{3000}{\\k20}#\u{00A0}
Dialogue: 0,0:00:08.00,0:00:10.00,Default,,0,0,0,,{\\k40}مرحبا{\\k40}שלום
Dialogue: 0,0:00:10.00,0:00:12.00,Default,,0,0,0,,
Dialogue: 0,0:00:12.00,0:00:15.00,Default,,0,0,0,,{\\k20}short{\\k20}exact_16_bytes!!{\\k20}seventeen_bytes_1{\\k20}twenty_four_bytes_exact!{\\k20}longer_than_twenty_four_bytes_text{\\k20}seventeen_bytes_1
";
        let script = ass_core::parse_ass(raw).value;
        let out = preprocess_script(&script, &MonoExtents, true);

        // 1. \kt sets absolute karaoke timer offset for subsequent syllables.
        let s0 = out.line_syllables(&out.lines[0]);
        assert_eq!(s0.len(), 4);
        assert_eq!(s0[0].i, 0);
        assert_eq!((s0[1].start_time, s0[1].end_time), (0, 300));
        assert_eq!((s0[2].start_time, s0[2].end_time), (1000, 1200));
        assert_eq!((s0[3].start_time, s0[3].end_time), (2000, 2400));
        assert_eq!(s0[3].tag, "kf");

        // 2. `#` followed by Japanese fullwidth space U+3000 or NBSP U+00A0 merges as highlight.
        let s1 = out.line_syllables(&out.lines[1]);
        assert_eq!(s1.len(), 2);
        assert_eq!(s1[0].i, 0);
        assert_eq!(out.syllable_text(&s1[1]), "星");
        assert_eq!(s1[1].duration, 1000);
        assert_eq!(out.syllable_highlights(&s1[1]).len(), 3);

        // 3. RTL Arabic & Hebrew UTF-8 syllables preserve text & widths cleanly.
        let s2 = out.line_syllables(&out.lines[2]);
        assert_eq!(s2.len(), 3);
        assert_eq!(s2[0].i, 0);
        assert_eq!(out.syllable_text(&s2[1]), "مرحبا");
        assert_eq!(out.syllable_text(&s2[2]), "שלום");
        assert!((s2[1].width - 50.0).abs() < 1e-6);
        assert!((s2[2].width - 40.0).abs() < 1e-6);

        // 4. Empty dialogue line produces only the empty 0-th syllable (`kara.n == 0`) and 0 width.
        let s3 = out.line_syllables(&out.lines[3]);
        assert_eq!(s3.len(), 1);
        assert_eq!(s3[0].i, 0);
        assert_eq!(out.line_kara_count(&out.lines[3]), 0);
        assert_eq!(out.line_text(&out.lines[3]), "");
        assert!((out.lines[3].width - 0.0).abs() < 1e-6);

        // 5. Metric cache across <=16, 17..=24, and >24 byte strings matches direct measurement.
        let style = script.styles().next().expect("style");
        for syl in out.line_syllables(&out.lines[4]) {
            let direct = MonoExtents.extents(style, out.syllable_text_spacestripped(syl));
            assert!((syl.width - direct.width).abs() < 1e-9);
            assert!((syl.height - direct.height).abs() < 1e-9);
        }

        // 6. Non-finite or non-positive video_aspect_override falls back to 1.0.
        assert!((collect_head(&script, Some(f64::NAN)).video_x_correct_factor - 1.0).abs() < 1e-9);
        assert!(
            (collect_head(&script, Some(f64::INFINITY)).video_x_correct_factor - 1.0).abs() < 1e-9
        );
        assert!((collect_head(&script, Some(-1.0)).video_x_correct_factor - 1.0).abs() < 1e-9);
    }

    #[test]
    fn inline_fx_before_k_and_reset_stay_scoped_to_syllables() {
        let raw = "\
[Script Info]
PlayResX: 1920
PlayResY: 1080

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,{\\-spark\\k50} foo {\\k40\\-}bar
";
        let script = ass_core::parse_ass(raw).value;
        let out = preprocess_script(&script, &MonoExtents, true);
        let syls = out.line_syllables(&out.lines[0]);
        assert_eq!(syls.len(), 3);
        assert_eq!(syls[0].i, 0);
        assert_eq!(out.syllable_fx(&syls[0]), "");
        assert_eq!(syls[1].i, 1);
        assert_eq!(out.syllable_fx(&syls[1]), "spark");
        assert_eq!(out.syllable_prespace(&syls[1]), " ");
        assert_eq!(out.syllable_text_spacestripped(&syls[1]), "foo");
        assert_eq!(out.syllable_postspace(&syls[1]), " ");
        assert_eq!(syls[2].i, 2);
        assert_eq!(out.syllable_fx(&syls[2]), "");
        assert_eq!(out.syllable_text(&syls[2]), "bar");

        let raw2 = "\
[Script Info]
PlayResX: 1920
PlayResY: 1080

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,{\\-lead\\k30} a{\\-furi_fx\\k20}漢|かんじ{\\k20}#
";
        let script2 = ass_core::parse_ass(raw2).value;
        let out2 = preprocess_script(&script2, &MonoExtents, true);
        let syls2 = out2.line_syllables(&out2.lines[0]);
        assert_eq!(syls2.len(), 3);
        assert_eq!(syls2[1].i, 1);
        assert_eq!(out2.syllable_fx(&syls2[1]), "lead");
        assert_eq!(out2.syllable_text(&syls2[1]), " a");
        assert_eq!(syls2[2].i, 2);
        assert_eq!(out2.syllable_fx(&syls2[2]), "furi_fx");
        assert_eq!(out2.syllable_highlights(&syls2[2]).len(), 2);
        assert_eq!(out2.syllable_furigana(&syls2[2]).len(), 1);
    }

    #[test]
    fn w14_empty_styles_seeds_default_and_preprocesses_dialogue() {
        let raw = "\
[Script Info]
PlayResX: 1920
PlayResY: 1080

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,{\\k50}Hel{\\k50}lo
";
        let script = ass_core::parse_ass(raw).value;
        let out = preprocess_script(&script, &MonoExtents, true);
        assert_eq!(out.metric_cache.len(), 1);
        assert_eq!(out.lines.len(), 1);
        assert_eq!(out.line_text(&out.lines[0]), "Hello");
        assert_eq!(out.line_syllables(&out.lines[0]).len(), 3);
    }

    #[test]
    fn collect_head_playres_1280_implies_1024() {
        assert_eq!(resolve_play_res(Some(1280.0), None), (1280.0, 1024.0));
        assert_eq!(resolve_play_res(Some(800.0), None), (800.0, 600.0));
        assert_eq!(resolve_play_res(None, None), (384.0, 288.0));

        let raw = "[Script Info]\nPlayResX: 1280\n";
        let script = ass_core::parse_ass(raw).value;
        let meta = collect_head(&script, None);
        assert_eq!(meta.res_x, 1280.0);
        assert_eq!(meta.res_y, 1024.0);

        let empty_script = ass_core::parse_ass("[Script Info]\nScriptType: v4.00+\n").value;
        let empty_meta = collect_head(&empty_script, None);
        assert_eq!(empty_meta.res_x, 384.0);
        assert_eq!(empty_meta.res_y, 288.0);
    }

    #[test]
    fn inline_an_and_legacy_ssa_a_override_line_alignment() {
        let raw = "\
[Script Info]
ScriptType: v4.00+
PlayResX: 1920
PlayResY: 1080

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,20,30,40,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,{\\an7}{\\k50}TopLeft
Dialogue: 0,0:00:02.00,0:00:04.00,Default,,0,0,0,,{\\k30}{\\a6}TopCenter
Dialogue: 0,0:00:04.00,0:00:06.00,Default,,0,0,0,,{\\an9}{\\an1}FirstWins
Dialogue: 0,0:00:06.00,0:00:08.00,Default,,0,0,0,,{\\t(0,500,\\an7)}{\\k20}IgnoredInsideT
";
        let script = ass_core::parse_ass(raw).value;
        let out = preprocess_script(&script, &MonoExtents, true);
        assert_eq!(out.lines.len(), 4);
        assert_eq!(out.lines[0].alignment, 7);
        assert_eq!(out.lines[0].halign(), "left");
        assert_eq!(out.lines[0].valign(), "top");
        assert_eq!(out.lines[0].x, 20.0);
        assert_eq!(out.lines[0].y, 40.0);

        assert_eq!(out.lines[1].alignment, 8);
        assert_eq!(out.lines[1].halign(), "center");
        assert_eq!(out.lines[1].valign(), "top");
        assert_eq!(out.lines[1].y, 40.0);

        assert_eq!(out.lines[2].alignment, 9);
        assert_eq!(out.lines[2].halign(), "right");
        assert_eq!(out.lines[2].valign(), "top");

        assert_eq!(out.lines[3].alignment, 2);
        assert_eq!(out.lines[3].valign(), "bottom");
    }

    #[test]
    fn collect_head_playres_1024_implies_1280() {
        assert_eq!(resolve_play_res(None, Some(1024.0)), (1280.0, 1024.0));
        assert_eq!(resolve_play_res(None, Some(480.0)), (640.0, 480.0));
        assert_eq!(resolve_play_res(Some(1280.0), Some(720.0)), (1280.0, 720.0));

        let raw = "[Script Info]\nPlayResY: 1024\n";
        let script = ass_core::parse_ass(raw).value;
        let meta = collect_head(&script, None);
        assert_eq!(meta.res_x, 1280.0);
        assert_eq!(meta.res_y, 1024.0);
    }

    #[test]
    fn auto08_duplicate_style_and_furigana_style_resolve_last() {
        let raw = "\
[Script Info]
PlayResX: 1920
PlayResY: 1080

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,30,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1
Style: Dup,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,15,15,15,1
Style: dup,Arial,80,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,7,35,25,45,1
Style: Dup-furigana,Arial,16,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,1,1,2,10,10,10,1
Style: dup-furigana,Arial,32,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,1,1,2,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:03.00,Dup,,0,0,0,,{\\k50}漢|か
";
        let script = ass_core::parse_ass(raw).value;
        let out = preprocess_script(&script, &MonoExtents, true);
        assert_eq!(out.lines.len(), 1);
        let line = &out.lines[0];
        assert_eq!(line.alignment, 7);
        assert!((line.width - 20.0).abs() < 1e-6);
        assert!((line.height - 40.0).abs() < 1e-6);
        assert!((line.x - 35.0).abs() < 1e-6);
        assert!((line.y - 45.0).abs() < 1e-6);

        let syls = out.line_syllables(line);
        let furi = &out.syllable_furigana(&syls[1])[0];
        assert!(furi.used_furigana_style);
        assert!((furi.width - 8.0).abs() < 1e-6);
        assert!((furi.height - 16.0).abs() < 1e-6);
    }
}
