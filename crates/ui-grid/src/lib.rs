//! Virtualised high-performance subtitle grid widget (`egui 0.37`) built on [`grid_model::GridModel`],
//! [`syntax_highlight::GridDisplayConfig`], [`theme::Palette`], and [`i18n_catalog::Catalog`].
//!
//! Mirrors Aegisub 3.2.2 / 3.5.1 `src/base_grid.cpp`:
//! - Default visible columns: `#`, `Start`, `End`, `CPS`, `Style`, `Text` (`Layer`, `Actor`,
//!   `Effect`, and `Margins` hidden by default, matching the owner's Aegisub 3.2.2-style config).
//! - Classic Aegisub Light styling: light-blue header row, light-green `#` column, white normal
//!   rows, Aegisub blue selection, proportional UI font for times and text, compact 16 px rows.
//! - Plain CPS numbers with subtle background warning tint above threshold (Aegisub 3.5 style).
//! - Literal `\N` preserved in Text column; override `{...}` blocks simplified with vector markers
//!   when `display_cfg.mode == TagDisplayMode::Simplify`.
//! - Virtualised rendering (`ScrollArea::show_rows`): `< 1 ms` CPU on 200,000 lines.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use ass_core::{AssEvent, AssTime, EventKind, ScriptFile};
use egui::{
    Align, Color32, FontId, Galley, Key, Layout, Popup, PopupAnchor, PopupKind, Pos2, Rect,
    ScrollArea, Sense, SetOpenCommand, Stroke, Ui, Vec2,
};
use grid_model::{ColumnVisibility, GridModel, KeyNav, LineClassIndex, RowTiming};
pub use grid_model::{GridColumn, LineClass, LineFilter, StyleClassOverride};
use i18n_catalog::Catalog;
pub use settings::HiddenTagMarker;
use settings::InterfacePrefs;
use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;
use syntax_highlight::{GridDisplayConfig, TagDisplayMode};
use theme::Palette;
use ui_theme::{one_px_stroke, rgba, snap_px};

/// Stores up to 4 UTF-8 byte offsets inline without heap allocation, spilling to `Vec<u16>` only
/// when a line has more than 4 hidden-tag markers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct InlineMarkers {
    inline: [u16; 4],
    len: u8,
    spill: Vec<u16>,
}

impl InlineMarkers {
    #[inline]
    fn clear(&mut self) {
        self.len = 0;
        self.spill.clear();
    }

    #[inline]
    fn push(&mut self, v: u16) {
        if self.spill.is_empty() {
            let n = usize::from(self.len);
            if n < 4 {
                self.inline[n] = v;
                self.len += 1;
                return;
            }
            self.spill.reserve(8);
            self.spill.extend_from_slice(&self.inline);
        }
        self.spill.push(v);
    }

    #[inline]
    fn as_slice(&self) -> &[u16] {
        if self.spill.is_empty() {
            &self.inline[..usize::from(self.len)]
        } else {
            &self.spill
        }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.len == 0 && self.spill.is_empty()
    }

    #[inline]
    fn copy_from(&mut self, other: &Self) {
        self.inline = other.inline;
        self.len = other.len;
        self.spill.clear();
        if !other.spill.is_empty() {
            self.spill.extend_from_slice(&other.spill);
        }
    }
}

/// Stores up to 4 cached tag-marker horizontal offsets inline without heap allocation.
#[derive(Clone, Default)]
struct InlineMarkerXs {
    inline: [f32; 4],
    len: u8,
    spill: Vec<f32>,
}

impl InlineMarkerXs {
    #[inline]
    fn clear(&mut self) {
        self.len = 0;
        self.spill.clear();
    }

    #[inline]
    fn push(&mut self, v: f32) {
        if self.spill.is_empty() {
            let n = usize::from(self.len);
            if n < 4 {
                self.inline[n] = v;
                self.len += 1;
                return;
            }
            self.spill.reserve(8);
            self.spill.extend_from_slice(&self.inline);
        }
        self.spill.push(v);
    }

    #[inline]
    fn as_slice(&self) -> &[f32] {
        if self.spill.is_empty() {
            &self.inline[..usize::from(self.len)]
        } else {
            &self.spill
        }
    }
}

/// Header label galley kept across frames; valid only for the [`ui_theme::GalleyEpoch`]
/// generation it was laid out in.
#[derive(Clone)]
struct CachedHeaderGalley {
    label: String,
    font_bits: u32,
    color: Color32,
    generation: u64,
    galley: Arc<Galley>,
}

impl std::fmt::Debug for CachedHeaderGalley {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachedHeaderGalley")
            .field("label", &self.label)
            .finish_non_exhaustive()
    }
}

/// Cell galleys of one row kept across frames (same generation rule as the header).
#[derive(Clone)]
struct CachedGridRowGalleys {
    row_idx: usize,
    meta_rev: u64,
    cps_rev: u64,
    text_rev: u64,
    font_bits: u32,
    generation: u64,
    warm: bool,
    cols: [Option<Arc<Galley>>; 12],
    marker_xs: InlineMarkerXs,
    /// Horizontal offset applied to the Text galley on the leading-only marker fast path.
    text_x_offset: f32,
}

impl Default for CachedGridRowGalleys {
    fn default() -> Self {
        Self {
            row_idx: usize::MAX,
            meta_rev: 0,
            cps_rev: 0,
            text_rev: 0,
            font_bits: 0,
            generation: 0,
            warm: false,
            cols: std::array::from_fn(|_| None),
            marker_xs: InlineMarkerXs::default(),
            text_x_offset: 0.0,
        }
    }
}

impl std::fmt::Debug for CachedGridRowGalleys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachedGridRowGalleys")
            .field("row_idx", &self.row_idx)
            .field("meta_rev", &self.meta_rev)
            .field("cps_rev", &self.cps_rev)
            .field("text_rev", &self.text_rev)
            .finish_non_exhaustive()
    }
}

/// Cached second-subtitle cell galley for one main row, keyed for 0 heap allocations per frame
/// in steady state.
#[derive(Clone)]
struct CachedSecondRowGalley {
    row_idx: usize,
    row_start_cs: u32,
    row_end_cs: u32,
    row_is_comment: bool,
    second_index_rev: u64,
    second_commit_id: u64,
    font_bits: u32,
    generation: u64,
    matched: bool,
    galley: Option<Arc<Galley>>,
}

impl Default for CachedSecondRowGalley {
    fn default() -> Self {
        Self {
            row_idx: usize::MAX,
            row_start_cs: 0,
            row_end_cs: 0,
            row_is_comment: false,
            second_index_rev: 0,
            second_commit_id: 0,
            font_bits: 0,
            generation: 0,
            matched: false,
            galley: None,
        }
    }
}

impl CachedSecondRowGalley {
    #[inline]
    fn matches_key(
        &self,
        row_idx: usize,
        row: &CachedRow,
        second_sub: &second_sub::SecondSubController,
        font_bits: u32,
        generation: u64,
    ) -> bool {
        self.row_idx == row_idx
            && self.row_start_cs == row.start_cs
            && self.row_end_cs == row.end_cs
            && self.row_is_comment == row.is_comment
            && self.second_index_rev == second_sub.index.revision()
            && self.second_commit_id == second_sub.doc.commit_id()
            && self.font_bits == font_bits
            && self.generation == generation
    }
}

impl std::fmt::Debug for CachedSecondRowGalley {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachedSecondRowGalley")
            .field("row_idx", &self.row_idx)
            .field("row_start_cs", &self.row_start_cs)
            .field("row_end_cs", &self.row_end_cs)
            .field("second_index_rev", &self.second_index_rev)
            .field("second_commit_id", &self.second_commit_id)
            .field("matched", &self.matched)
            .finish_non_exhaustive()
    }
}

const SPELL_ERROR_COLOUR: Color32 = Color32::from_rgb(224, 52, 52);

/// Populates horizontal extents `(x0, x1, soft)` of every flagged span inside `galley`
/// (reusing `out` and walking UTF-8 char offsets in a single forward pass).
fn fill_spell_underlines(
    txt: &str,
    spans: &[SpellSpan],
    galley: &egui::Galley,
    out: &mut Vec<(f32, f32, bool)>,
) {
    out.clear();
    let mut prev_byte = 0usize;
    let mut prev_char = 0usize;
    for sp in spans {
        let start = sp.range.start.min(txt.len());
        let end = sp.range.end.min(txt.len());
        if end <= start || !txt.is_char_boundary(start) || !txt.is_char_boundary(end) {
            continue;
        }
        let c0 = if start >= prev_byte {
            prev_char + txt[prev_byte..start].chars().count()
        } else {
            txt[..start].chars().count()
        };
        let c1 = c0 + txt[start..end].chars().count();
        prev_byte = end;
        prev_char = c1;
        let x0 = galley.pos_from_cursor(egui::text::CCursor::new(c0)).min.x;
        let x1 = galley.pos_from_cursor(egui::text::CCursor::new(c1)).min.x;
        out.push((x0, x1, sp.soft));
    }
}

/// Computes and caches tag-marker `x_rel` positions once when a Text galley is laid out.
fn populate_marker_xs(
    display_text: &str,
    offsets: &[u16],
    marker_adv: f32,
    galley: &Galley,
    out: &mut InlineMarkerXs,
) {
    out.clear();
    let text_len = display_text.len();
    let mut prev_byte = 0usize;
    let mut prev_char = 0usize;
    let mut i = 0usize;
    while i < offsets.len() {
        let off_u16 = offsets[i];
        let mut run_end = i + 1;
        while run_end < offsets.len() && offsets[run_end] == off_u16 {
            run_end += 1;
        }
        let run_len = run_end - i;
        let off = usize::from(off_u16).min(text_len);
        let is_tail = off >= text_len || !display_text.is_char_boundary(off);
        let base_x = if is_tail {
            galley.rect.max.x
        } else if off == 0 {
            galley.pos_from_cursor(egui::text::CCursor::new(0)).min.x
        } else {
            let ci = if off >= prev_byte {
                prev_char + display_text[prev_byte..off].chars().count()
            } else {
                display_text[..off].chars().count()
            };
            prev_byte = off;
            prev_char = ci;
            galley.pos_from_cursor(egui::text::CCursor::new(ci)).min.x
        };
        for k in 0..run_len {
            #[allow(clippy::cast_precision_loss)]
            let x_rel = if is_tail {
                base_x + (k as f32 + 0.5) * marker_adv
            } else {
                base_x - ((run_len - k) as f32 - 0.5) * marker_adv
            };
            out.push(x_rel);
        }
        i = run_end;
    }
}

/// Action emitted by the subtitle grid (mouse/keyboard selection or context menu).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GridAction {
    SelectionChanged {
        active: Option<usize>,
    },
    Command(&'static str),
    FoldChanged,
    SetStyleClassOverride {
        row: usize,
        mode: StyleClassOverride,
    },
}

/// Compact quick-filter state for the subtitle grid (zero per-frame cost when closed/inactive).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GridFilter {
    /// Whether the compact quick-filter bar is currently shown above the grid header.
    pub open: bool,
    pub style: String,
    pub actor: String,
    pub effect: String,
    pub text: String,
    pub overlaps_only: bool,
}

impl GridFilter {
    /// Returns `true` if any filter criterion is active (whitespace-only queries are ignored).
    #[inline]
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.overlaps_only
            || !self.style.trim().is_empty()
            || !self.actor.trim().is_empty()
            || !self.effect.trim().is_empty()
            || !self.text.trim().is_empty()
    }

    /// Clears all filter criteria while leaving `open` unchanged.
    pub fn clear(&mut self) {
        self.style.clear();
        self.actor.clear();
        self.effect.clear();
        self.text.clear();
        self.overlaps_only = false;
    }
}

/// Zero-allocation ASCII case-insensitive substring search (falls back to UTF-8 lowercase only
/// when `needle` contains non-ASCII bytes).
#[inline]
fn contains_icase(haystack: &str, needle_lower_ascii: &[u8], needle_utf8_lower: &str) -> bool {
    if needle_lower_ascii.is_empty() {
        return true;
    }
    if needle_lower_ascii.is_ascii() {
        let hb = haystack.as_bytes();
        let nlen = needle_lower_ascii.len();
        if nlen > hb.len() {
            return false;
        }
        let first = needle_lower_ascii[0];
        let limit = hb.len() - nlen;
        for i in 0..=limit {
            if hb[i].to_ascii_lowercase() == first {
                let mut ok = true;
                for j in 1..nlen {
                    if hb[i + j].to_ascii_lowercase() != needle_lower_ascii[j] {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    return true;
                }
            }
        }
        false
    } else {
        haystack.to_lowercase().contains(needle_utf8_lower)
    }
}

#[derive(Debug, Clone)]
struct CachedRow {
    hydrated: bool,
    meta_rev: u64,
    cps_rev: u64,
    text_rev: u64,
    is_comment: bool,
    cps_exempt: bool,
    layer: i32,
    start_cs: u32,
    end_cs: u32,
    cps: u32,
    margin_l: i32,
    margin_r: i32,
    margin_v: i32,
    style: String,
    actor: String,
    effect: String,
    display_text: String,
    /// UTF-8 byte offsets in `display_text` where a hidden-tag vector marker should be painted.
    /// Up to 4 markers stored inline with 0 heap allocations.
    marker_offsets: InlineMarkers,
}

/// One flagged byte range inside a row's display text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpellSpan {
    pub range: Range<usize>,
    /// `true` for the soft "other tone-mark style" warning, `false` for a real spelling error.
    pub soft: bool,
}

/// Cached flagged spans of one row (only rows with at least one span are stored; the spans are
/// rebuilt by `app-core` only when the row text, language or dictionary revision changes).
#[derive(Debug, Clone)]
struct RowSpell {
    spans: Vec<SpellSpan>,
    galley_ptr: usize,
    underlines: Vec<(f32, f32, bool)>,
}

/// Spell-check underline state of the grid (filled by `app-core`, painted by the Text column).
#[derive(Debug, Clone, Default)]
pub struct GridSpell {
    /// Whether underlines are rendered in the Text column.
    pub enabled: bool,
    /// Most recently rendered visible row range (used by `app-core` to queue only visible rows).
    pub last_visible_range: Range<usize>,
    rows: HashMap<usize, RowSpell>,
    dirty_rows: Vec<usize>,
    all_dirty: bool,
}

impl GridSpell {
    /// Replaces the spans of `row` (empty removes them); keeps the cached galley when unchanged.
    pub fn set_row(&mut self, row: usize, spans: &[SpellSpan]) {
        if spans.is_empty() {
            self.rows.remove(&row);
        } else if let Some(r) = self.rows.get_mut(&row) {
            if r.spans != spans {
                r.spans.clear();
                r.spans.extend_from_slice(spans);
                r.galley_ptr = 0;
                r.underlines.clear();
            }
        } else {
            self.rows.insert(
                row,
                RowSpell {
                    spans: spans.to_vec(),
                    galley_ptr: 0,
                    underlines: Vec::new(),
                },
            );
        }
    }

    /// Removes every row's spans.
    pub fn clear(&mut self) {
        self.rows.clear();
    }

    /// Spans currently held for `row`.
    #[must_use]
    pub fn row_spans(&self, row: usize) -> &[SpellSpan] {
        self.rows.get(&row).map_or(&[], |r| r.spans.as_slice())
    }

    /// Number of rows with at least one flagged span.
    #[must_use]
    pub fn flagged_rows(&self) -> usize {
        self.rows.len()
    }

    /// Takes the "everything changed" flag (set by [`SubtitleGridState::sync_from_script`]).
    pub fn take_all_dirty(&mut self) -> bool {
        std::mem::take(&mut self.all_dirty)
    }

    /// Moves rows whose text changed since the last call into `out` (buffer is reused).
    pub fn take_dirty_rows(&mut self, out: &mut Vec<usize>) {
        out.append(&mut self.dirty_rows);
    }
}

#[derive(Debug, Clone)]
struct CachedTimeGalley {
    cs: u32,
    font_bits: u32,
    generation: u64,
    galley: Option<Arc<Galley>>,
}

impl Default for CachedTimeGalley {
    fn default() -> Self {
        Self {
            cs: u32::MAX,
            font_bits: 0,
            generation: 0,
            galley: None,
        }
    }
}

/// Persistent UI state + reusable scratch buffers for the virtualised subtitle grid.
#[derive(Debug, Clone)]
pub struct SubtitleGridState {
    pub model: GridModel,
    pub display_cfg: GridDisplayConfig,
    /// Vector shape drawn for hidden `{...}` override blocks in `TagDisplayMode::Simplify`.
    pub tag_marker: HiddenTagMarker,
    /// When `true` (default), karaoke-only blocks (`{\k}`, `{\kf}`, `{\ko}`, `{\K}`) are hidden
    /// without emitting a marker so karaoke lines read as plain syllables.
    pub hide_karaoke_only_markers: bool,
    pub row_height: f32,
    pub column_order: Vec<GridColumn>,
    pub column_widths: [f32; 12],
    pub cps_warn_threshold: u32,
    pub cps_error_threshold: u32,
    pub scroll_to_active_requested: bool,
    /// When `true` and the active palette is light, apply classic Aegisub 3.2.2 grid colours
    /// (light-blue header, light-green `#` column, white rows, Aegisub blue selection).
    pub classic_light_colors: bool,
    /// Spell-check underlines (byte ranges relative to each row's display text).
    pub spell: GridSpell,
    pub filter: GridFilter,
    /// Bitmask of optional columns that contain at least one non-default value across the script
    /// (bit 0 = Layer, 1 = Effect, 2 = `MarginL`, 3 = `MarginR`, 4 = `MarginV`, 5 = Actor).
    non_default_cols: u8,
    grid_rev: u64,
    cached_rows: Vec<CachedRow>,
    old_text_buf: String,
    old_markers_buf: InlineMarkers,
    context_menu_row: Option<usize>,
    galley_epoch: ui_theme::GalleyEpoch,
    header_galleys: [Option<CachedHeaderGalley>; 12],
    row_galley_cache: Vec<CachedGridRowGalleys>,
    style_galley_cache: Vec<(String, u32, u64, Arc<Galley>)>,
    cps_galley_cache: Vec<Option<Arc<Galley>>>,
    cps_galley_key: (u32, u64),
    time_galley_cache: Vec<CachedTimeGalley>,
    /// Pre-shaped single-char galleys for `'0'..='9'`, `':'`, `'.'`, `'-'` (0 layout calls on jumps!).
    digit_galleys: [Option<(Arc<Galley>, f32)>; 13],
    digit_galleys_key: (u32, u64),
    second_header_galley: Option<CachedHeaderGalley>,
    second_row_galley_cache: Vec<CachedSecondRowGalley>,
    second_unmatched_galley: Option<(u32, u64, Arc<Galley>)>,
}

impl Default for SubtitleGridState {
    fn default() -> Self {
        let mut model = GridModel::new();
        // Layer, Actor, Effect, L, R, V, CPS on by default; empty/default columns auto-hide.
        model.columns.layer = true;
        model.columns.actor = true;
        model.columns.effect = true;
        model.columns.margin_l = true;
        model.columns.margin_r = true;
        model.columns.margin_v = true;
        model.columns.cps = true;
        Self {
            model,
            display_cfg: GridDisplayConfig::default(),
            tag_marker: HiddenTagMarker::AegisubCircle,
            hide_karaoke_only_markers: false,
            row_height: 20.85,
            column_order: vec![
                GridColumn::LineNumber,
                GridColumn::Layer,
                GridColumn::Start,
                GridColumn::End,
                GridColumn::Cps,
                GridColumn::Style,
                GridColumn::Actor,
                GridColumn::Effect,
                GridColumn::MarginL,
                GridColumn::MarginR,
                GridColumn::MarginV,
                GridColumn::Text,
                GridColumn::Second,
            ],
            column_widths: [
                40.0,  // LineNumber
                42.0,  // Layer (hidden by default)
                74.0,  // Start
                74.0,  // End
                34.0,  // Cps
                92.0,  // Style
                84.0,  // Actor (hidden by default)
                84.0,  // Effect (hidden by default)
                38.0,  // MarginL (hidden by default)
                38.0,  // MarginR (hidden by default)
                38.0,  // MarginV (hidden by default)
                480.0, // Text (fills remaining)
            ],
            cps_warn_threshold: 17,
            cps_error_threshold: 18,
            scroll_to_active_requested: false,
            classic_light_colors: true,
            filter: GridFilter::default(),
            spell: GridSpell {
                enabled: true,
                ..GridSpell::default()
            },
            non_default_cols: 0,
            grid_rev: 1,
            cached_rows: Vec::new(),
            old_text_buf: String::with_capacity(128),
            old_markers_buf: InlineMarkers::default(),
            context_menu_row: None,
            galley_epoch: ui_theme::GalleyEpoch::default(),
            header_galleys: std::array::from_fn(|_| None),
            row_galley_cache: vec![CachedGridRowGalleys::default(); 256],
            style_galley_cache: Vec::with_capacity(16),
            cps_galley_cache: vec![None; 64],
            cps_galley_key: (0, 0),
            time_galley_cache: vec![CachedTimeGalley::default(); 256],
            digit_galleys: std::array::from_fn(|_| None),
            digit_galleys_key: (0, 0),
            second_header_galley: None,
            second_row_galley_cache: Vec::new(),
            second_unmatched_galley: None,
        }
    }
}

impl SubtitleGridState {
    /// Syncs the underlying [`GridModel`] timings and O(1) render cache from `script`,
    /// preserving any active quick-filter mask.
    pub fn sync_from_script(&mut self, script: &ScriptFile) {
        self.grid_rev = self.grid_rev.wrapping_add(1);
        let rev = self.grid_rev;
        let count = script
            .events_section()
            .map_or(0, ass_core::EventsSection::event_count);
        let mut rows = Vec::with_capacity(count);
        self.cached_rows.clear();
        self.cached_rows.reserve(count);
        self.non_default_cols = 0;
        let mut tmp = String::with_capacity(128);
        for (idx, ev) in script.events().enumerate() {
            self.non_default_cols |= Self::event_non_default_bits(ev);
            let is_comment = ev.kind() == EventKind::Comment;
            let start_cs = ev.start().as_cs();
            let end_cs = ev.end().as_cs();
            rows.push(RowTiming {
                start_cs,
                end_cs,
                is_comment,
            });
            if idx < 64 {
                let mut markers = InlineMarkers::default();
                let (cps, cps_exempt) = hydrate_row_text(
                    ev.text(),
                    is_comment,
                    ev.effect(),
                    start_cs,
                    end_cs,
                    &self.display_cfg,
                    self.tag_marker,
                    self.hide_karaoke_only_markers,
                    &mut tmp,
                    &mut markers,
                );
                self.cached_rows.push(CachedRow {
                    hydrated: true,
                    meta_rev: rev,
                    cps_rev: rev,
                    text_rev: rev,
                    is_comment,
                    cps_exempt,
                    layer: ev.layer(),
                    start_cs,
                    end_cs,
                    cps,
                    margin_l: ev.margin_l(),
                    margin_r: ev.margin_r(),
                    margin_v: ev.margin_v(),
                    style: ev.style().to_owned(),
                    actor: ev.name().to_owned(),
                    effect: ev.effect().to_owned(),
                    display_text: tmp.clone(),
                    marker_offsets: markers,
                });
            } else {
                // Lazy hydration: defer per-row String/tag formatting until the row scrolls into
                // view so opening a 200k-line script does zero per-row heap allocations.
                self.cached_rows.push(CachedRow {
                    hydrated: false,
                    meta_rev: rev,
                    cps_rev: rev,
                    text_rev: rev,
                    is_comment,
                    cps_exempt: is_comment,
                    layer: 0,
                    start_cs,
                    end_cs,
                    cps: 0,
                    margin_l: 0,
                    margin_r: 0,
                    margin_v: 0,
                    style: String::new(),
                    actor: String::new(),
                    effect: String::new(),
                    display_text: String::new(),
                    marker_offsets: InlineMarkers::default(),
                });
            }
        }
        self.model
            .load_rows_with_class(&rows, LineClassIndex::from_script(script));
        if self.filter.is_active() {
            self.apply_quick_filter(script);
        }
        self.spell.all_dirty = true;
        self.spell.clear();
        self.spell.dirty_rows.clear();
    }

    /// Updates a single edited row in O(1) without rescanning the script.
    pub fn sync_row(&mut self, row_idx: usize, ev: &AssEvent) {
        self.sync_row_with_text(row_idx, ev, ev.text());
    }

    /// Updates a single edited row in O(1) using `effective_text` without cloning `AssEvent`.
    pub fn sync_row_with_text(&mut self, row_idx: usize, ev: &AssEvent, effective_text: &str) {
        self.grid_rev = self.grid_rev.wrapping_add(1);
        self.non_default_cols |= Self::event_non_default_bits(ev);
        let rev = self.grid_rev;
        let is_comment = ev.kind() == EventKind::Comment;
        let new_start = ev.start().as_cs();
        let new_end = ev.end().as_cs();
        self.model.update_row_timing(
            row_idx,
            RowTiming {
                start_cs: new_start,
                end_cs: new_end,
                is_comment,
            },
        );
        let _ =
            self.model
                .update_row_class_fields(row_idx, ev.style(), ev.effect(), effective_text);
        if let Some(slot) = self.cached_rows.get_mut(row_idx) {
            let meta_changed = !slot.hydrated
                || slot.is_comment != is_comment
                || slot.layer != ev.layer()
                || slot.start_cs != new_start
                || slot.end_cs != new_end
                || slot.margin_l != ev.margin_l()
                || slot.margin_r != ev.margin_r()
                || slot.margin_v != ev.margin_v()
                || slot.style != ev.style()
                || slot.actor != ev.name()
                || slot.effect != ev.effect();
            if meta_changed {
                slot.meta_rev = rev;
                slot.is_comment = is_comment;
                slot.layer = ev.layer();
                slot.start_cs = new_start;
                slot.end_cs = new_end;
                slot.margin_l = ev.margin_l();
                slot.margin_r = ev.margin_r();
                slot.margin_v = ev.margin_v();
                slot.style.clear();
                slot.style.push_str(ev.style());
                slot.actor.clear();
                slot.actor.push_str(ev.name());
                slot.effect.clear();
                slot.effect.push_str(ev.effect());
            }
            let was_hydrated = slot.hydrated;
            slot.hydrated = true;
            self.old_text_buf.clear();
            self.old_text_buf.push_str(&slot.display_text);
            self.old_markers_buf.copy_from(&slot.marker_offsets);
            let (new_cps, new_cps_exempt) = hydrate_row_text(
                effective_text,
                is_comment,
                ev.effect(),
                new_start,
                new_end,
                &self.display_cfg,
                self.tag_marker,
                self.hide_karaoke_only_markers,
                &mut slot.display_text,
                &mut slot.marker_offsets,
            );
            if !was_hydrated || slot.cps != new_cps || slot.cps_exempt != new_cps_exempt {
                slot.cps = new_cps;
                slot.cps_exempt = new_cps_exempt;
                slot.cps_rev = rev;
            }
            let text_changed = !was_hydrated
                || self.old_text_buf != slot.display_text
                || self.old_markers_buf != slot.marker_offsets;
            if text_changed {
                slot.text_rev = rev;
            }
            // Offsets of the old text are meaningless once the text changed: drop them until
            // re-checked (an identical re-sync keeps the underlines).
            if self.old_text_buf != slot.display_text {
                self.spell.rows.remove(&row_idx);
                if !self.spell.dirty_rows.contains(&row_idx) {
                    self.spell.dirty_rows.push(row_idx);
                }
            }
        }
    }

    /// Applies grid override-marker settings from [`InterfacePrefs`], refreshing cached rows only
    /// if any setting actually changed.
    pub fn apply_interface_prefs(&mut self, prefs: &InterfacePrefs, script: &ScriptFile) {
        let mode = match prefs.hide_overrides_mode {
            0 => TagDisplayMode::Show,
            2 => TagDisplayMode::Hide,
            _ => TagDisplayMode::Simplify,
        };
        if self.display_cfg.mode != mode
            || self.tag_marker != prefs.hidden_tag_marker
            || self.hide_karaoke_only_markers != prefs.hide_karaoke_only_markers
        {
            let prev_active = self.model.active_row();
            let prev_sel = self.model.selected_indices();
            self.display_cfg.mode = mode;
            self.tag_marker = prefs.hidden_tag_marker;
            self.hide_karaoke_only_markers = prefs.hide_karaoke_only_markers;
            self.sync_from_script(script);
            self.model.set_selection(prev_active, &prev_sel);
        }
    }

    /// Returns cached `(is_comment, effect)` for `row` in O(1) when hydrated (avoids script lookups).
    #[inline]
    #[must_use]
    pub fn row_meta_for_spell(&self, row: usize) -> Option<(bool, &str)> {
        self.cached_rows
            .get(row)
            .filter(|r| r.hydrated)
            .map(|r| (r.is_comment, r.effect.as_str()))
    }

    /// Returns the cached display text for `row` in O(1) when hydrated.
    #[inline]
    #[must_use]
    pub fn row_display_text(&self, row: usize) -> Option<&str> {
        self.cached_rows
            .get(row)
            .filter(|r| r.hydrated)
            .map(|r| r.display_text.as_str())
    }

    /// Recomputes the quick-filter visibility mask against `script` in O(N) with zero per-row
    /// allocations on ASCII queries (~1-2 ms for 200k lines).
    pub fn apply_quick_filter(&mut self, script: &ScriptFile) {
        if !self.filter.is_active() {
            self.model.clear_filter();
            return;
        }
        let Some(sec) = script.events_section() else {
            self.model.clear_filter();
            return;
        };
        let style_l = self.filter.style.trim().to_lowercase();
        let actor_l = self.filter.actor.trim().to_lowercase();
        let effect_l = self.filter.effect.trim().to_lowercase();
        let text_l = self.filter.text.trim().to_lowercase();
        let overlaps_only = self.filter.overlaps_only;
        let mut mask = Vec::with_capacity(sec.event_count());
        for (idx, ev) in sec.events().enumerate() {
            let pass = (!overlaps_only || self.model.is_overlapping(idx))
                && contains_icase(ev.style(), style_l.as_bytes(), &style_l)
                && contains_icase(ev.name(), actor_l.as_bytes(), &actor_l)
                && contains_icase(ev.effect(), effect_l.as_bytes(), &effect_l)
                && contains_icase(ev.text(), text_l.as_bytes(), &text_l);
            mask.push(u8::from(pass));
        }
        self.model.set_filter_mask(Some(mask));
    }

    /// Requests scrolling the viewport to the active row on the next frame.
    #[inline]
    pub fn scroll_to_active(&mut self) {
        self.scroll_to_active_requested = true;
    }

    /// Moves column at `from_idx` to `to_idx` in `column_order`.
    pub fn reorder_column(&mut self, from_idx: usize, to_idx: usize) {
        if from_idx < self.column_order.len()
            && to_idx < self.column_order.len()
            && from_idx != to_idx
        {
            let col = self.column_order.remove(from_idx);
            self.column_order.insert(to_idx, col);
        }
    }

    #[inline]
    #[must_use]
    pub const fn column_index(col: GridColumn) -> usize {
        match col {
            GridColumn::LineNumber => 0,
            GridColumn::Layer => 1,
            GridColumn::Start => 2,
            GridColumn::End => 3,
            GridColumn::Cps => 4,
            GridColumn::Style => 5,
            GridColumn::Actor => 6,
            GridColumn::Effect => 7,
            GridColumn::MarginL => 8,
            GridColumn::MarginR => 9,
            GridColumn::MarginV => 10,
            GridColumn::Text => 11,
            GridColumn::Second => 12,
        }
    }

    #[inline]
    fn event_non_default_bits(ev: &AssEvent) -> u8 {
        let mut bits = 0u8;
        if ev.layer() != 0 {
            bits |= 1 << 0;
        }
        if !ev.effect().is_empty() {
            bits |= 1 << 1;
        }
        if ev.margin_l() != 0 {
            bits |= 1 << 2;
        }
        if ev.margin_r() != 0 {
            bits |= 1 << 3;
        }
        if ev.margin_v() != 0 {
            bits |= 1 << 4;
        }
        if !ev.name().is_empty() {
            bits |= 1 << 5;
        }
        bits
    }

    const fn is_non_default_col_populated(mask: u8, col: GridColumn) -> bool {
        match col {
            GridColumn::Layer => mask & (1 << 0) != 0,
            GridColumn::Effect => mask & (1 << 1) != 0,
            GridColumn::MarginL => mask & (1 << 2) != 0,
            GridColumn::MarginR => mask & (1 << 3) != 0,
            GridColumn::MarginV => mask & (1 << 4) != 0,
            GridColumn::Actor => mask & (1 << 5) != 0,
            _ => true,
        }
    }

    /// Returns `true` when `col` is enabled in column preferences AND not auto-hidden for being
    /// empty/default across the entire file.
    #[must_use]
    pub const fn is_column_shown(&self, col: GridColumn) -> bool {
        Self::is_column_visible(&self.model.columns, col)
            && Self::is_non_default_col_populated(self.non_default_cols, col)
    }

    #[must_use]
    pub const fn is_column_visible(vis: &ColumnVisibility, col: GridColumn) -> bool {
        match col {
            GridColumn::LineNumber => vis.line_number,
            GridColumn::Layer => vis.layer,
            GridColumn::Start => vis.start,
            GridColumn::End => vis.end,
            GridColumn::Cps => vis.cps,
            GridColumn::Style => vis.style,
            GridColumn::Actor => vis.actor,
            GridColumn::Effect => vis.effect,
            GridColumn::MarginL => vis.margin_l,
            GridColumn::MarginR => vis.margin_r,
            GridColumn::MarginV => vis.margin_v,
            GridColumn::Text => vis.text,
            GridColumn::Second => vis.second,
        }
    }

    #[inline]
    #[must_use]
    pub const fn column_header_key(col: GridColumn) -> &'static str {
        match col {
            GridColumn::LineNumber => "grid-col-num",
            GridColumn::Layer => "grid-col-layer",
            GridColumn::Start => "grid-col-start",
            GridColumn::End => "grid-col-end",
            GridColumn::Cps => "grid-col-cps",
            GridColumn::Style => "grid-col-style",
            GridColumn::Actor => "grid-col-actor",
            GridColumn::Effect => "grid-col-effect",
            GridColumn::MarginL => "grid-col-margin-l",
            GridColumn::MarginR => "grid-col-margin-r",
            GridColumn::MarginV => "grid-col-margin-v",
            GridColumn::Text => "grid-col-text",
            GridColumn::Second => "grid-col-second",
        }
    }

    /// Returns the current font-atlas generation tracked by this grid state.
    #[inline]
    pub fn sync_galley_generation(&mut self, ctx: &egui::Context) -> u64 {
        self.galley_epoch.sync(ctx)
    }

    #[inline]
    fn cached_second_row_galley_at(
        &self,
        slot_idx: usize,
        row_idx: usize,
        second_sub: &second_sub::SecondSubController,
        font_bits: u32,
        generation: u64,
    ) -> Option<(bool, Option<&Arc<Galley>>)> {
        let row = self.cached_rows.get(row_idx)?;
        let slot = self.second_row_galley_cache.get(slot_idx)?;
        if slot.matches_key(row_idx, row, second_sub, font_bits, generation) {
            Some((slot.matched, slot.galley.as_ref()))
        } else {
            None
        }
    }

    /// Returns `Some((matched, galley))` if the cached second-subtitle cell galley for `row_idx`
    /// is valid for the current row timing, second-subtitle index/commit revision, font size, and
    /// atlas generation. Performs **0 heap allocations**.
    #[inline]
    #[must_use]
    pub fn cached_second_row_galley(
        &self,
        row_idx: usize,
        second_sub: &second_sub::SecondSubController,
        font_bits: u32,
        generation: u64,
    ) -> Option<(bool, Option<&Arc<Galley>>)> {
        let vis_idx = self.model.visible_index_of(row_idx).unwrap_or(row_idx);
        self.cached_second_row_galley_at(vis_idx & 255, row_idx, second_sub, font_bits, generation)
    }
}

/// Returns `true` when `body` (the text inside `{...}`) contains only karaoke timing tags
/// (`\k`, `\kf`, `\ko`, `\K`) and nothing else.
#[must_use]
pub fn is_karaoke_only_block(body: &str) -> bool {
    let trimmed = body.trim();
    let Some(rest) = trimmed.strip_prefix('\\') else {
        return false;
    };
    let mut saw_tag = false;
    for part in rest.split('\\') {
        let seg = part.trim();
        if seg.is_empty() {
            return false;
        }
        let arg = if let Some(a) = seg.strip_prefix("kf") {
            a
        } else if let Some(a) = seg.strip_prefix("ko") {
            a
        } else if let Some(a) = seg.strip_prefix('k') {
            a
        } else if let Some(a) = seg.strip_prefix('K') {
            a
        } else {
            return false;
        };
        let digits = arg.strip_prefix(['+', '-']).unwrap_or(arg);
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        saw_tag = true;
    }
    saw_tag
}

/// Returns `true` when an override block body contains a vector drawing tag (`\p1`..`\p9`).
#[inline]
fn body_has_drawing_tag(body: &str) -> bool {
    let bytes = body.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i + 2 < len {
        if bytes[i] == b'\\' && bytes[i + 1] == b'p' && (b'1'..=b'9').contains(&bytes[i + 2]) {
            return true;
        }
        i += 1;
    }
    false
}

/// Appends `seg` into `out` respecting `max_chars`; returns `true` if truncation occurred.
#[inline]
fn push_truncated_segment(
    seg: &str,
    max_chars: usize,
    emitted_chars: &mut usize,
    out: &mut String,
) -> bool {
    if seg.is_ascii() && *emitted_chars + seg.len() <= max_chars {
        out.push_str(seg);
        *emitted_chars += seg.len();
        return false;
    }
    for ch in seg.chars() {
        if *emitted_chars >= max_chars {
            return true;
        }
        out.push(ch);
        *emitted_chars += 1;
    }
    false
}

/// Formats `raw` ASS event text into `out` and records hidden-override marker byte offsets in
/// `marker_offsets` (both cleared and reused without allocating when empty).
pub fn format_grid_row_text(
    raw: &str,
    cfg: &GridDisplayConfig,
    marker: HiddenTagMarker,
    hide_karaoke_only: bool,
    out: &mut String,
    marker_offsets: &mut Vec<u16>,
) {
    out.clear();
    marker_offsets.clear();
    let max_chars = cfg.max_chars.unwrap_or(usize::MAX);
    if max_chars == 0 {
        return;
    }

    if cfg.mode == TagDisplayMode::Show {
        for (idx, ch) in raw.chars().enumerate() {
            if idx >= max_chars {
                out.push_str(cfg.ellipsis);
                break;
            }
            out.push(ch);
        }
        return;
    }

    let emit_markers = cfg.mode == TagDisplayMode::Simplify && marker != HiddenTagMarker::None;
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut pos = 0usize;
    let mut emitted_chars = 0usize;
    let mut truncated = false;

    while pos < len {
        if bytes[pos] == b'{'
            && let Some(rel_close) = bytes[pos + 1..].iter().position(|&c| c == b'}')
        {
            let body = &raw[pos + 1..pos + 1 + rel_close];
            // One marker per override block, never merged across adjacent `{...}{...}` blocks,
            // and never emitted once display text has already hit `max_chars`.
            if emit_markers
                && emitted_chars < max_chars
                && !(hide_karaoke_only && is_karaoke_only_block(body))
                && let Ok(off) = u16::try_from(out.len())
            {
                marker_offsets.push(off);
            }
            pos += rel_close + 2;
            continue;
        }

        let seg_start = pos;
        let next_brace = bytes[pos + 1..]
            .iter()
            .position(|&c| c == b'{')
            .map_or(len, |r| pos + 1 + r);
        let seg = &raw[seg_start..next_brace];

        if push_truncated_segment(seg, max_chars, &mut emitted_chars, out) {
            truncated = true;
            break;
        }
        pos = next_brace;
    }

    if truncated {
        out.push_str(cfg.ellipsis);
    }
}

/// Counts visible non-whitespace characters in a plain (tag-free) segment `seg` for CPS,
/// skipping `\N`/`\n`/`\h` while counting literal `\` (including trailing `\`).
#[inline]
fn count_segment_cps_chars(seg: &str) -> u32 {
    let mut count = 0u32;
    let mut prev_bs = false;
    if seg.is_ascii() {
        for &b in seg.as_bytes() {
            if prev_bs {
                prev_bs = false;
                if matches!(b, b'N' | b'n' | b'h') {
                    continue;
                }
                count += 1;
            }
            if b == b'\\' {
                prev_bs = true;
                continue;
            }
            if !b.is_ascii_whitespace() {
                count += 1;
            }
        }
    } else {
        for ch in seg.chars() {
            if prev_bs {
                prev_bs = false;
                if matches!(ch, 'N' | 'n' | 'h') {
                    continue;
                }
                count += 1;
            }
            if ch == '\\' {
                prev_bs = true;
                continue;
            }
            if !ch.is_whitespace() {
                count += 1;
            }
        }
    }
    if prev_bs {
        count += 1;
    }
    count
}

/// Single-pass lazy hydration helper: fuses `format_grid_row_text`, `compute_event_cps`, and
/// `is_cps_exempt_line` into one scan over `raw`, storing up to 4 marker offsets inline.
#[allow(clippy::too_many_arguments)]
fn hydrate_row_text(
    raw: &str,
    is_comment: bool,
    effect: &str,
    start_cs: u32,
    end_cs: u32,
    cfg: &GridDisplayConfig,
    marker: HiddenTagMarker,
    hide_karaoke_only: bool,
    out: &mut String,
    marker_offsets: &mut InlineMarkers,
) -> (u32, bool) {
    out.clear();
    marker_offsets.clear();
    if out.capacity() == 0 && !raw.is_empty() {
        out.reserve(raw.len());
    }
    let max_chars = cfg.max_chars.unwrap_or(usize::MAX);

    if cfg.mode == TagDisplayMode::Show {
        if max_chars > 0 {
            let mut emitted = 0usize;
            if push_truncated_segment(raw, max_chars, &mut emitted, out) {
                out.push_str(cfg.ellipsis);
            }
        }
        return (
            compute_text_cps(raw, start_cs, end_cs),
            is_cps_exempt_line(is_comment, effect, raw),
        );
    }

    let emit_markers = cfg.mode == TagDisplayMode::Simplify && marker != HiddenTagMarker::None;
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut pos = 0usize;
    let mut emitted_chars = 0usize;
    let mut truncated = false;
    let mut visible_chars = 0u32;
    let mut has_drawing_tag = false;
    let base_exempt = is_comment || !effect.trim().is_empty();

    while pos < len {
        if bytes[pos] == b'{' {
            if let Some(rel_close) = bytes[pos + 1..].iter().position(|&c| c == b'}') {
                let body = &raw[pos + 1..pos + 1 + rel_close];
                if !base_exempt && !has_drawing_tag && body_has_drawing_tag(body) {
                    has_drawing_tag = true;
                }
                if emit_markers
                    && !truncated
                    && emitted_chars < max_chars
                    && !(hide_karaoke_only && is_karaoke_only_block(body))
                    && let Ok(off) = u16::try_from(out.len())
                {
                    marker_offsets.push(off);
                }
                pos += rel_close + 2;
                continue;
            }
            // Unclosed `{`: treated as literal text in display formatting, but as an open tag
            // for CPS & drawing-tag exemption (matching `compute_text_cps` and `is_cps_exempt_line`).
            if !base_exempt && !has_drawing_tag && body_has_drawing_tag(&raw[pos + 1..]) {
                has_drawing_tag = true;
            }
            if !truncated && max_chars > 0 {
                truncated = push_truncated_segment(&raw[pos..], max_chars, &mut emitted_chars, out);
            }
            break;
        }

        let seg_start = pos;
        let next_brace = bytes[pos + 1..]
            .iter()
            .position(|&c| c == b'{')
            .map_or(len, |r| pos + 1 + r);
        let seg = &raw[seg_start..next_brace];

        visible_chars = visible_chars.saturating_add(count_segment_cps_chars(seg));

        if !truncated && max_chars > 0 {
            truncated = push_truncated_segment(seg, max_chars, &mut emitted_chars, out);
        }
        pos = next_brace;
    }

    if truncated {
        out.push_str(cfg.ellipsis);
    }

    let dur_cs = end_cs.saturating_sub(start_cs);
    let cps = visible_chars
        .saturating_mul(100)
        .saturating_add(dur_cs / 2)
        .checked_div(dur_cs)
        .unwrap_or(0);
    let cps_exempt = base_exempt || has_drawing_tag || visible_chars == 0;
    (cps, cps_exempt)
}

/// Paints a small, low-contrast vector hidden-tag marker (never a Unicode symbol glyph).
fn paint_tag_marker(
    p: &egui::Painter,
    center: Pos2,
    marker: HiddenTagMarker,
    diameter: f32,
    color: Color32,
) {
    match marker {
        HiddenTagMarker::AegisubCircle => {
            p.circle_stroke(center, diameter * 0.48, Stroke::new(1.1, color));
        }
        HiddenTagMarker::SmallDot => {
            p.circle_filled(center, diameter * 0.40, color);
        }
        HiddenTagMarker::AegisubSun => {
            let core_r = diameter * 0.22;
            let r0 = diameter * 0.30;
            let r1 = diameter * 0.52;
            p.circle_filled(center, core_r, color);
            let st = Stroke::new(0.85, color);
            for i in 0..8u8 {
                let a = f32::from(i) * std::f32::consts::FRAC_PI_4;
                let (sa, ca) = a.sin_cos();
                p.line_segment(
                    [
                        Pos2::new(center.x + ca * r0, center.y + sa * r0),
                        Pos2::new(center.x + ca * r1, center.y + sa * r1),
                    ],
                    st,
                );
            }
        }
        HiddenTagMarker::None => {}
    }
}

/// Diameter of the hidden-tag marker for a body font of `font_size` points (~0.55x cap height).
#[inline]
fn marker_diameter(font_size: f32) -> f32 {
    (font_size * 0.72 * 0.55).clamp(3.8, 6.0)
}

/// Horizontal space reserved for one hidden-tag marker in the Text column.
#[inline]
fn marker_advance(font_size: f32) -> f32 {
    marker_diameter(font_size) + 3.0
}

/// Builds the Text-column layout job: every text segment that follows a hidden-tag marker is
/// laid out with `marker_adv` leading space so the vector marker fits before it.
fn marker_text_job(
    text: &str,
    offsets: &[u16],
    marker_adv: f32,
    font: &FontId,
    color: Color32,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    job.wrap.max_width = f32::INFINITY;
    let fmt = egui::text::TextFormat::simple(font.clone(), color);
    let mut prev = 0usize;
    let mut lead = 0.0_f32;
    for &off_u16 in offsets {
        let off = usize::from(off_u16).min(text.len());
        if off > prev && text.is_char_boundary(prev) && text.is_char_boundary(off) {
            job.append(&text[prev..off], lead, fmt.clone());
            lead = 0.0;
            prev = off;
        }
        lead += marker_adv;
    }
    if prev < text.len() && text.is_char_boundary(prev) {
        job.append(&text[prev..], lead, fmt);
    }
    job
}

/// Fast, zero-allocation CPS calculation for a single event (strips `{...}` tags & `\N`).
#[inline]
#[must_use]
pub fn compute_event_cps(ev: &AssEvent) -> u32 {
    compute_text_cps(ev.text(), ev.start().as_cs(), ev.end().as_cs())
}

/// Returns `true` when a line is non-dialogue and should never receive CPS warning colours
/// (comments, lines with a non-empty Effect such as `fx`/`karaoke`/`template`/`code`,
/// vector drawings `\p1..\p9`, or lines containing only override tags/whitespace).
#[must_use]
pub fn is_cps_exempt_line(is_comment: bool, effect: &str, raw_text: &str) -> bool {
    if is_comment || !effect.trim().is_empty() {
        return true;
    }
    let bytes = raw_text.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut in_tag = false;
    let mut has_non_ws_text = false;
    while i < len {
        let b = bytes[i];
        if in_tag {
            if b == b'}' {
                in_tag = false;
            } else if b == b'\\' && i + 2 < len && bytes[i + 1] == b'p' {
                let d = bytes[i + 2];
                if (b'1'..=b'9').contains(&d) {
                    return true;
                }
            }
            i += 1;
            continue;
        }
        if b == b'{' {
            in_tag = true;
            i += 1;
            continue;
        }
        if b == b'\\' && i + 1 < len && matches!(bytes[i + 1], b'N' | b'n' | b'h') {
            i += 2;
            continue;
        }
        if !b.is_ascii_whitespace() {
            has_non_ws_text = true;
        }
        i += 1;
    }
    !has_non_ws_text
}

#[inline]
fn compute_text_cps(text: &str, start_cs: u32, end_cs: u32) -> u32 {
    let dur_cs = end_cs.saturating_sub(start_cs);
    if dur_cs == 0 {
        return 0;
    }
    let mut visible_chars = 0u32;
    let mut in_tag = false;
    let mut prev_bs = false;
    for ch in text.chars() {
        if in_tag {
            if ch == '}' {
                in_tag = false;
            }
            continue;
        }
        if ch == '{' {
            if prev_bs {
                visible_chars += 1;
                prev_bs = false;
            }
            in_tag = true;
            continue;
        }
        if prev_bs {
            prev_bs = false;
            if matches!(ch, 'N' | 'n' | 'h') {
                continue;
            }
            visible_chars += 1;
        }
        if ch == '\\' {
            prev_bs = true;
            continue;
        }
        if !ch.is_whitespace() {
            visible_chars += 1;
        }
    }
    if prev_bs {
        visible_chars += 1;
    }
    (visible_chars.saturating_mul(100) + dur_cs / 2) / dur_cs
}

/// Formats `total_cs` (`H:MM:SS.cc`) directly into a stack `[u8; 12]` without `core::fmt`.
#[inline]
#[allow(clippy::cast_possible_truncation)]
fn format_ass_time_bytes(total_cs: u32, buf: &mut [u8; 12]) -> &[u8] {
    let cs = total_cs % 100;
    let secs = total_cs / 100;
    let s = secs % 60;
    let total_m = secs / 60;
    let m = total_m % 60;
    let h = total_m / 60;
    let mut i = 0usize;
    if h >= 100 {
        buf[i] = b'0' + ((h / 100) % 10) as u8;
        i += 1;
        buf[i] = b'0' + ((h / 10) % 10) as u8;
        i += 1;
        buf[i] = b'0' + (h % 10) as u8;
        i += 1;
    } else if h >= 10 {
        buf[i] = b'0' + (h / 10) as u8;
        i += 1;
        buf[i] = b'0' + (h % 10) as u8;
        i += 1;
    } else {
        buf[i] = b'0' + h as u8;
        i += 1;
    }
    buf[i] = b':';
    buf[i + 1] = b'0' + (m / 10) as u8;
    buf[i + 2] = b'0' + (m % 10) as u8;
    buf[i + 3] = b':';
    buf[i + 4] = b'0' + (s / 10) as u8;
    buf[i + 5] = b'0' + (s % 10) as u8;
    buf[i + 6] = b'.';
    buf[i + 7] = b'0' + (cs / 10) as u8;
    buf[i + 8] = b'0' + (cs % 10) as u8;
    &buf[..i + 9]
}

/// Formats an unsigned integer directly into a stack `[u8; 12]` without `core::fmt`.
#[inline]
#[allow(clippy::cast_possible_truncation)]
fn format_u32_bytes(mut v: u32, buf: &mut [u8; 12]) -> &[u8] {
    if v == 0 {
        buf[11] = b'0';
        return &buf[11..12];
    }
    let mut i = 12usize;
    while v > 0 {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    &buf[i..12]
}

/// Formats a signed integer directly into a stack `[u8; 12]` without `core::fmt`.
#[inline]
#[allow(clippy::cast_possible_truncation)]
fn format_i32_bytes(v: i32, buf: &mut [u8; 12]) -> &[u8] {
    let neg = v < 0;
    let mut u = v.unsigned_abs();
    if u == 0 {
        buf[11] = b'0';
        return &buf[11..12];
    }
    let mut i = 12usize;
    while u > 0 {
        i -= 1;
        buf[i] = b'0' + (u % 10) as u8;
        u /= 10;
    }
    if neg {
        i -= 1;
        buf[i] = b'-';
    }
    &buf[i..12]
}

/// Formats `AssTime` (`H:MM:SS.cc`) into `out` with zero heap allocations.
#[inline]
pub fn format_ass_time_into(t: AssTime, out: &mut String) {
    out.clear();
    let mut buf = [0u8; 12];
    let bytes = format_ass_time_bytes(t.as_cs(), &mut buf);
    if let Ok(s) = std::str::from_utf8(bytes) {
        out.push_str(s);
    }
}

#[inline]
fn is_light_palette(pal: &Palette) -> bool {
    let lum = u16::from(pal.grid_bg.r) + u16::from(pal.grid_bg.g) + u16::from(pal.grid_bg.b);
    lum > 384
}

/// Renders the virtualised subtitle grid into `ui`, returning any user-triggered [`GridAction`].
pub fn show_subtitle_grid(
    ui: &mut Ui,
    script: &ScriptFile,
    state: &mut SubtitleGridState,
    video_time_cs: Option<u32>,
    palette: &Palette,
    catalog: &Catalog,
) -> Option<GridAction> {
    show_subtitle_grid_with_second_sub(ui, script, state, video_time_cs, None, palette, catalog)
}

/// Renders the virtualised subtitle grid into `ui` with an optional second subtitle controller
/// backing the toggleable [`GridColumn::Second`] column.
#[allow(clippy::too_many_lines)]
pub fn show_subtitle_grid_with_second_sub(
    ui: &mut Ui,
    script: &ScriptFile,
    state: &mut SubtitleGridState,
    video_time_cs: Option<u32>,
    second_sub: Option<&second_sub::SecondSubController>,
    palette: &Palette,
    catalog: &Catalog,
) -> Option<GridAction> {
    let mut action: Option<GridAction> = None;
    if state.filter.open {
        let mut changed = false;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            ui.label(egui::RichText::new("Filter:").small().strong());
            changed |= ui
                .add(
                    egui::TextEdit::singleline(&mut state.filter.style)
                        .desired_width(72.0)
                        .hint_text("Style"),
                )
                .changed();
            changed |= ui
                .add(
                    egui::TextEdit::singleline(&mut state.filter.actor)
                        .desired_width(72.0)
                        .hint_text("Actor"),
                )
                .changed();
            changed |= ui
                .add(
                    egui::TextEdit::singleline(&mut state.filter.effect)
                        .desired_width(72.0)
                        .hint_text("Effect"),
                )
                .changed();
            changed |= ui
                .add(
                    egui::TextEdit::singleline(&mut state.filter.text)
                        .desired_width(130.0)
                        .hint_text("Text"),
                )
                .changed();
            if ui
                .selectable_label(state.filter.overlaps_only, "Overlaps")
                .on_hover_text("Show only overlapping lines")
                .clicked()
            {
                state.filter.overlaps_only = !state.filter.overlaps_only;
                changed = true;
            }
            if ui
                .add_enabled(state.filter.is_active(), egui::Button::new("Clear").small())
                .clicked()
            {
                state.filter.clear();
                changed = true;
            }
            ui.label(
                egui::RichText::new(format!(
                    "{}/{}",
                    state.model.visible_row_count(),
                    state.model.row_count()
                ))
                .small()
                .weak(),
            );
            if ui
                .small_button("×")
                .on_hover_text("Close filter bar")
                .clicked()
            {
                state.filter.open = false;
            }
        });
        if changed {
            state.apply_quick_filter(script);
            action = Some(GridAction::SelectionChanged {
                active: state.model.active_row(),
            });
        }
    }
    let total_rows = state.model.visible_row_count();
    let ctx = ui.ctx().clone();
    let ppp = ctx.pixels_per_point();
    let border_stroke = one_px_stroke(palette.border, ppp);
    // Aegisub 3.5.1 uses ~12 pt proportional UI font with ~21 px row height.
    let font_body = FontId::proportional(12.0);
    let use_classic_light = state.classic_light_colors && is_light_palette(palette);

    // 1. Read keyboard modifiers & navigation in a single `input` lock acquisition.
    let wants_kb = ctx.egui_wants_keyboard_input();
    let (shift_down, ctrl_down, nav) = ui.input(|i| {
        let shift = i.modifiers.shift;
        let ctrl = i.modifiers.command || i.modifiers.ctrl;
        let nav = if wants_kb
            || total_rows == 0
            || i.modifiers.ctrl
            || i.modifiers.alt
            || i.modifiers.command
        {
            None
        } else if i.key_pressed(Key::ArrowUp) {
            Some(KeyNav::Up)
        } else if i.key_pressed(Key::ArrowDown) {
            Some(KeyNav::Down)
        } else if i.key_pressed(Key::PageUp) {
            Some(KeyNav::PageUp)
        } else if i.key_pressed(Key::PageDown) {
            Some(KeyNav::PageDown)
        } else if i.key_pressed(Key::Home) {
            Some(KeyNav::Home)
        } else if i.key_pressed(Key::End) {
            Some(KeyNav::End)
        } else {
            None
        };
        (shift, ctrl, nav)
    });
    if let Some(dir) = nav {
        let row_stride = state.row_height;
        let body_h = (ui.available_height() - state.row_height).max(row_stride);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let visible_rows = ((body_h / row_stride).floor().max(1.0)) as usize;
        let page = visible_rows.saturating_sub(1).max(1);
        state.model.key_move(dir, shift_down, page);
        state.scroll_to_active_requested = true;
        action = Some(GridAction::SelectionChanged {
            active: state.model.active_row(),
        });
    }

    // Hoist visible column layout once per frame into a stack array.
    let avail_w = ui.available_width().max(100.0);
    let show_second_col = second_sub.is_some() && state.is_column_shown(GridColumn::Second);
    let second_sub_active = if show_second_col { second_sub } else { None };
    if show_second_col && state.second_row_galley_cache.len() < 256 {
        state
            .second_row_galley_cache
            .resize_with(256, CachedSecondRowGalley::default);
    }
    let mut vis_cols: [(GridColumn, usize, f32, f32); 13] =
        [(GridColumn::LineNumber, 0, 0.0, 0.0); 13];
    let mut vis_col_count = 0usize;
    let mut rel_x = 0.0_f32;
    if show_second_col {
        let mut fixed_w = 0.0_f32;
        let mut has_text = false;
        for &col in &state.column_order {
            if !state.is_column_shown(col) {
                continue;
            }
            if col == GridColumn::Text {
                has_text = true;
            } else if col != GridColumn::Second {
                let col_idx = SubtitleGridState::column_index(col);
                fixed_w += state.column_widths[col_idx];
            }
        }
        let remaining = (avail_w - fixed_w).max(240.0);
        let (text_w, second_w) = if has_text {
            let half = (remaining * 0.5).max(120.0);
            (half, (remaining - half).max(120.0))
        } else {
            (0.0, remaining.max(120.0))
        };
        for &col in &state.column_order {
            if !state.is_column_shown(col) {
                continue;
            }
            let col_idx = SubtitleGridState::column_index(col);
            let col_w = match col {
                GridColumn::Text => text_w,
                GridColumn::Second => second_w,
                _ => state.column_widths[col_idx],
            };
            vis_cols[vis_col_count] = (col, col_idx, rel_x, col_w);
            vis_col_count += 1;
            rel_x += col_w;
        }
    } else {
        for &col in &state.column_order {
            if col == GridColumn::Second || !state.is_column_shown(col) {
                continue;
            }
            let col_idx = SubtitleGridState::column_index(col);
            let col_w = if col == GridColumn::Text {
                (avail_w - rel_x).max(120.0)
            } else {
                state.column_widths[col_idx]
            };
            vis_cols[vis_col_count] = (col, col_idx, rel_x, col_w);
            vis_col_count += 1;
            rel_x += col_w;
        }
    }
    let active_cols = &vis_cols[..vis_col_count];

    // 2. Column header row (light blue in classic Light mode, matching Aegisub).
    let header_h = state.row_height;
    let (header_rect, header_resp) =
        ui.allocate_exact_size(Vec2::new(avail_w, header_h), Sense::click());
    let painter = ui.painter_at(header_rect);
    let header_bg = if use_classic_light {
        Color32::from_rgb(165, 207, 231)
    } else {
        rgba(palette.toolbar_bg)
    };
    let header_text_col = if use_classic_light {
        Color32::from_rgb(20, 24, 30)
    } else {
        rgba(palette.text_secondary)
    };
    painter.rect_filled(header_rect, 0.0, header_bg);
    let y_bot = snap_px(header_rect.bottom(), ppp);
    painter.line_segment(
        [
            Pos2::new(header_rect.left(), y_bot),
            Pos2::new(header_rect.right(), y_bot),
        ],
        border_stroke,
    );

    // Cached galleys are only reused while egui has not invalidated its layouts (atlas reset,
    // new fonts / pixels-per-point); see `GalleyEpoch`.
    let generation = state.galley_epoch.sync(&ctx);
    let font_bits = font_body.size.to_bits();
    for &(col, col_idx, x_rel, col_w) in active_cols {
        let hx = header_rect.left() + x_rel;
        let label = catalog
            .get(SubtitleGridState::column_header_key(col))
            .unwrap_or(if col == GridColumn::Second {
                "Second"
            } else {
                "?"
            });
        let header_slot = if col == GridColumn::Second {
            &mut state.second_header_galley
        } else {
            &mut state.header_galleys[col_idx]
        };
        let hgalley = match header_slot {
            Some(c)
                if c.generation == generation
                    && c.font_bits == font_bits
                    && c.color == header_text_col
                    && c.label == label =>
            {
                Arc::clone(&c.galley)
            }
            slot => {
                let built = ctx.fonts_mut(|f| {
                    f.layout_no_wrap(label.to_owned(), font_body.clone(), header_text_col)
                });
                *slot = Some(CachedHeaderGalley {
                    label: label.to_owned(),
                    font_bits,
                    color: header_text_col,
                    generation,
                    galley: Arc::clone(&built),
                });
                built
            }
        };
        let gh = hgalley.size().y;
        let gw = hgalley.size().x;
        let label_x = if matches!(
            col,
            GridColumn::LineNumber | GridColumn::Layer | GridColumn::Cps
        ) {
            hx + (col_w - gw) * 0.5
        } else {
            hx + 6.0
        };
        painter.galley(
            Pos2::new(label_x, header_rect.center().y - gh * 0.5),
            hgalley,
            header_text_col,
        );
        let sx = snap_px(hx + col_w, ppp);
        painter.line_segment(
            [
                Pos2::new(sx, header_rect.top()),
                Pos2::new(sx, header_rect.bottom()),
            ],
            border_stroke,
        );
    }

    if header_resp.secondary_clicked()
        || Popup::is_id_open(&ctx, Popup::default_response_id(&header_resp))
    {
        header_resp.context_menu(|ui| {
            ui.checkbox(
                &mut state.model.columns.layer,
                catalog.get("grid-col-layer").unwrap_or("Layer"),
            );
            ui.checkbox(
                &mut state.model.columns.cps,
                catalog.get("grid-col-cps").unwrap_or("CPS"),
            );
            ui.checkbox(
                &mut state.model.columns.style,
                catalog.get("grid-col-style").unwrap_or("Style"),
            );
            ui.checkbox(
                &mut state.model.columns.actor,
                catalog.get("grid-col-actor").unwrap_or("Actor"),
            );
            ui.checkbox(
                &mut state.model.columns.effect,
                catalog.get("grid-col-effect").unwrap_or("Effect"),
            );
            ui.checkbox(
                &mut state.model.columns.margin_l,
                catalog.get("grid-col-margin-l").unwrap_or("L"),
            );
            ui.checkbox(
                &mut state.model.columns.margin_r,
                catalog.get("grid-col-margin-r").unwrap_or("R"),
            );
            ui.checkbox(
                &mut state.model.columns.margin_v,
                catalog.get("grid-col-margin-v").unwrap_or("V"),
            );
            if second_sub.is_some() {
                ui.checkbox(
                    &mut state.model.columns.second,
                    catalog.get("grid-col-second").unwrap_or("Second"),
                );
            }
        });
    }

    // 3. Virtualised scrollable row area (zero vertical row gap so selection highlight sits tight).
    ui.spacing_mut().item_spacing.y = 0.0;
    let row_height = state.row_height;
    let row_stride = row_height;
    let body_h = ui.available_height().max(row_stride);
    let mut scroll_area = ScrollArea::vertical()
        .id_salt("hlouis_subtitle_grid_scroll")
        .animated(false)
        .auto_shrink([false, false]);
    if state.scroll_to_active_requested
        && let Some(active) = state.model.active_row()
        && let Some(vis_active) = state.model.visible_index_of(active)
    {
        // Aegisub MakeRowVisible: only scroll when active row would leave the viewport, and
        // then by the exact minimum amount using egui's true `row_stride`.
        #[allow(clippy::cast_precision_loss)]
        let active_y = (vis_active as f32) * row_stride;
        let cur_y = state.model.scroll_y;
        let bottom_y = cur_y + body_h - row_stride;
        if active_y < cur_y {
            scroll_area = scroll_area.vertical_scroll_offset(active_y.max(0.0));
        } else if active_y > bottom_y {
            let target_y = (active_y + row_stride - body_h).max(0.0);
            scroll_area = scroll_area.vertical_scroll_offset(target_y);
        }
        state.scroll_to_active_requested = false;
    }

    if state.digit_galleys_key != (font_bits, generation) {
        const CHARS: [&str; 13] = [
            "0", "1", "2", "3", "4", "5", "6", "7", "8", "9", ":", ".", "-",
        ];
        ctx.fonts_mut(|f| {
            for (i, ch) in CHARS.iter().enumerate() {
                let g = f.layout_no_wrap((*ch).to_owned(), font_body.clone(), Color32::PLACEHOLDER);
                let adv = g.size().x;
                state.digit_galleys[i] = Some((g, adv));
            }
        });
        state.digit_galleys_key = (font_bits, generation);
    }

    if total_rows == 0 {
        state.spell.last_visible_range = 0..0;
    }

    let marker_d = marker_diameter(font_body.size);
    let marker_adv = marker_advance(font_body.size);
    let marker_alpha = if state.tag_marker == HiddenTagMarker::AegisubCircle {
        178
    } else {
        115
    };
    let soft_col = rgba(palette.warning);
    let overlap_col = rgba(palette.grid_overlap);
    let focus_col = rgba(palette.focus_ring);
    let second_matched_col = rgba(palette.text_secondary);
    let second_unmatched_col = rgba(palette.text_disabled);
    let active_stroke = Stroke::new(1.0, Color32::from_rgb(51, 130, 224));

    let mut ctx_menu_opened_row: Option<usize> = None;
    let mut ctx_menu_close = false;

    let out_scroll = scroll_area.show_rows(ui, row_height, total_rows, |ui, vis_range| {
        // Derive `spell.last_visible_range` directly from `vis_range` (zero 1-frame lag).
        if vis_range.is_empty() {
            state.spell.last_visible_range = 0..0;
        } else {
            let first_l = state.model.logical_row_at_visible(vis_range.start);
            let last_l = state.model.logical_row_at_visible(vis_range.end - 1);
            state.spell.last_visible_range = first_l.zip(last_l).map_or(0..0, |(f, l)| f..(l + 1));
        }

        // Collect `(vis_idx, row_idx)` pairs into a stack array (spill only if > 64 visible rows).
        // Indexing the 256-slot row caches by `vis_idx & 255` prevents collisions when filtered or
        // folded logical row indices are sparse (e.g. multiples of 256).
        let mut vis_rows_stack = [(0usize, 0usize); 64];
        let mut vis_rows_spill: Vec<(usize, usize)> = Vec::new();
        let mut vis_len = 0usize;
        for vis_idx in vis_range {
            if let Some(row_idx) = state.model.logical_row_at_visible(vis_idx) {
                let pair = (vis_idx, row_idx);
                if vis_len < 64 {
                    vis_rows_stack[vis_len] = pair;
                } else {
                    if vis_len == 64 {
                        vis_rows_spill.reserve(96);
                        vis_rows_spill.extend_from_slice(&vis_rows_stack);
                    }
                    vis_rows_spill.push(pair);
                }
                vis_len += 1;
            }
        }
        let vis_rows: &[(usize, usize)] = if vis_len <= 64 {
            &vis_rows_stack[..vis_len]
        } else {
            &vis_rows_spill
        };

        // Pass 1: Lazy-hydrate unhydrated visible rows in a single pass per row, validate galley
        // cache entries, and determine whether any missing galleys require a `fonts_mut` batch.
        let events_sec = script.events_section();
        let mut needs_shaping = false;
        let cps_key = (font_bits, generation);
        if state.cps_galley_key != cps_key {
            for s in &mut state.cps_galley_cache {
                *s = None;
            }
            state.cps_galley_key = cps_key;
        }

        for &(vis_idx, row_idx) in vis_rows {
            if let Some(slot) = state.cached_rows.get_mut(row_idx)
                && !slot.hydrated
                && let Some(ev) = events_sec.and_then(|s| s.get_event(row_idx))
            {
                slot.hydrated = true;
                slot.is_comment = ev.kind() == EventKind::Comment;
                slot.layer = ev.layer();
                slot.start_cs = ev.start().as_cs();
                slot.end_cs = ev.end().as_cs();
                slot.margin_l = ev.margin_l();
                slot.margin_r = ev.margin_r();
                slot.margin_v = ev.margin_v();
                slot.style.clear();
                slot.style.push_str(ev.style());
                slot.actor.clear();
                slot.actor.push_str(ev.name());
                slot.effect.clear();
                slot.effect.push_str(ev.effect());
                let (cps, cps_exempt) = hydrate_row_text(
                    ev.text(),
                    slot.is_comment,
                    ev.effect(),
                    slot.start_cs,
                    slot.end_cs,
                    &state.display_cfg,
                    state.tag_marker,
                    state.hide_karaoke_only_markers,
                    &mut slot.display_text,
                    &mut slot.marker_offsets,
                );
                slot.cps = cps;
                slot.cps_exempt = cps_exempt;
            }
            let Some(row) = state.cached_rows.get(row_idx) else {
                continue;
            };
            let slot_idx = vis_idx & 255;
            let cache_slot = &mut state.row_galley_cache[slot_idx];
            if cache_slot.row_idx != row_idx
                || cache_slot.meta_rev != row.meta_rev
                || cache_slot.font_bits != font_bits
                || cache_slot.generation != generation
            {
                cache_slot.row_idx = row_idx;
                cache_slot.meta_rev = row.meta_rev;
                cache_slot.cps_rev = row.cps_rev;
                cache_slot.text_rev = row.text_rev;
                cache_slot.font_bits = font_bits;
                cache_slot.generation = generation;
                cache_slot.warm = false;
                cache_slot.marker_xs.clear();
                cache_slot.text_x_offset = 0.0;
                for c in &mut cache_slot.cols {
                    *c = None;
                }
            } else {
                cache_slot.warm = true;
                if cache_slot.cps_rev != row.cps_rev {
                    cache_slot.cps_rev = row.cps_rev;
                    cache_slot.cols[SubtitleGridState::column_index(GridColumn::Cps)] = None;
                }
                if cache_slot.text_rev != row.text_rev {
                    cache_slot.text_rev = row.text_rev;
                    cache_slot.cols[SubtitleGridState::column_index(GridColumn::Text)] = None;
                    cache_slot.marker_xs.clear();
                    cache_slot.text_x_offset = 0.0;
                }
            }

            // Serve shared-cache hits immediately (even on cold rows) without taking `fonts_mut`.
            for &(col, col_idx, _, _) in active_cols {
                if col == GridColumn::Second {
                    if let Some(sec) = second_sub_active
                        && !state
                            .second_row_galley_cache
                            .get(slot_idx)
                            .is_some_and(|s| {
                                s.matches_key(row_idx, row, sec, font_bits, generation)
                            })
                    {
                        needs_shaping = true;
                    }
                    continue;
                }
                if cache_slot.cols[col_idx].is_some() {
                    continue;
                }
                let is_empty = match col {
                    GridColumn::Style => row.style.is_empty(),
                    GridColumn::Actor => row.actor.is_empty(),
                    GridColumn::Effect => row.effect.is_empty(),
                    GridColumn::Text => {
                        row.display_text.is_empty() && row.marker_offsets.is_empty()
                    }
                    _ => false,
                };
                if is_empty {
                    continue;
                }
                if col == GridColumn::Style
                    && let Some(entry) = state
                        .style_galley_cache
                        .iter()
                        .find(|e| e.0 == row.style && e.1 == font_bits && e.2 == generation)
                {
                    cache_slot.cols[col_idx] = Some(Arc::clone(&entry.3));
                    continue;
                }
                if col == GridColumn::Cps
                    && let Some(Some(g)) = state.cps_galley_cache.get(row.cps as usize)
                {
                    cache_slot.cols[col_idx] = Some(Arc::clone(g));
                    continue;
                }
                if col == GridColumn::Start || col == GridColumn::End {
                    let cs = if col == GridColumn::Start {
                        row.start_cs
                    } else {
                        row.end_cs
                    };
                    let tslot = &state.time_galley_cache[(cs as usize) & 255];
                    if tslot.cs == cs
                        && tslot.font_bits == font_bits
                        && tslot.generation == generation
                        && let Some(ref g) = tslot.galley
                    {
                        cache_slot.cols[col_idx] = Some(Arc::clone(g));
                        continue;
                    }
                }
                if !cache_slot.warm
                    && matches!(
                        col,
                        GridColumn::LineNumber
                            | GridColumn::Layer
                            | GridColumn::Cps
                            | GridColumn::Start
                            | GridColumn::End
                    )
                {
                    continue;
                }
                needs_shaping = true;
            }
        }

        // Pass 2: Acquire `ctx.fonts_mut` at most ONCE per frame to shape all missing galleys.
        if needs_shaping {
            let mut stack_buf = [0u8; 12];
            ctx.fonts_mut(|f| {
                for &(vis_idx, row_idx) in vis_rows {
                    let Some(row) = state.cached_rows.get(row_idx) else {
                        continue;
                    };
                    let slot_idx = vis_idx & 255;
                    let cache_slot = &mut state.row_galley_cache[slot_idx];
                    if cache_slot.row_idx != row_idx {
                        continue;
                    }
                    for &(col, col_idx, _, _) in active_cols {
                        if col == GridColumn::Second {
                            if let Some(sec) = second_sub_active {
                                let sec_index_rev = sec.index.revision();
                                let sec_commit_id = sec.doc.commit_id();
                                let sec_slot = &mut state.second_row_galley_cache[slot_idx];
                                if sec_slot.row_idx != row_idx
                                    || sec_slot.row_start_cs != row.start_cs
                                    || sec_slot.row_end_cs != row.end_cs
                                    || sec_slot.row_is_comment != row.is_comment
                                    || sec_slot.second_index_rev != sec_index_rev
                                    || sec_slot.second_commit_id != sec_commit_id
                                    || sec_slot.font_bits != font_bits
                                    || sec_slot.generation != generation
                                {
                                    let matched_text =
                                        events_sec.and_then(|s| s.get_event(row_idx)).and_then(
                                            |ev| sec.best_match_text_for_main_event(row_idx, ev),
                                        );
                                    let (matched, galley) = if let Some((_, txt)) = matched_text {
                                        let g = if txt.is_empty() {
                                            None
                                        } else {
                                            Some(f.layout_no_wrap(
                                                txt.to_owned(),
                                                font_body.clone(),
                                                Color32::PLACEHOLDER,
                                            ))
                                        };
                                        (true, g)
                                    } else {
                                        let dash = match &mut state.second_unmatched_galley {
                                            Some((fb, cached_gen, g))
                                                if *fb == font_bits
                                                    && *cached_gen == generation =>
                                            {
                                                Arc::clone(g)
                                            }
                                            slot => {
                                                let g = f.layout_no_wrap(
                                                    "—".to_owned(),
                                                    font_body.clone(),
                                                    Color32::PLACEHOLDER,
                                                );
                                                *slot =
                                                    Some((font_bits, generation, Arc::clone(&g)));
                                                g
                                            }
                                        };
                                        (false, Some(dash))
                                    };
                                    *sec_slot = CachedSecondRowGalley {
                                        row_idx,
                                        row_start_cs: row.start_cs,
                                        row_end_cs: row.end_cs,
                                        row_is_comment: row.is_comment,
                                        second_index_rev: sec_index_rev,
                                        second_commit_id: sec_commit_id,
                                        font_bits,
                                        generation,
                                        matched,
                                        galley,
                                    };
                                }
                            }
                            continue;
                        }
                        if cache_slot.cols[col_idx].is_some() {
                            continue;
                        }
                        let is_empty = match col {
                            GridColumn::Style => row.style.is_empty(),
                            GridColumn::Actor => row.actor.is_empty(),
                            GridColumn::Effect => row.effect.is_empty(),
                            GridColumn::Text => {
                                row.display_text.is_empty() && row.marker_offsets.is_empty()
                            }
                            _ => false,
                        };
                        if is_empty {
                            continue;
                        }
                        if !cache_slot.warm
                            && matches!(
                                col,
                                GridColumn::LineNumber
                                    | GridColumn::Layer
                                    | GridColumn::Cps
                                    | GridColumn::Start
                                    | GridColumn::End
                            )
                        {
                            continue;
                        }
                        let built = match col {
                            GridColumn::Style => {
                                if let Some(entry) = state.style_galley_cache.iter().find(|e| {
                                    e.0 == row.style && e.1 == font_bits && e.2 == generation
                                }) {
                                    Arc::clone(&entry.3)
                                } else {
                                    let g = f.layout_no_wrap(
                                        row.style.clone(),
                                        font_body.clone(),
                                        Color32::PLACEHOLDER,
                                    );
                                    if state.style_galley_cache.len() >= 16 {
                                        state.style_galley_cache.clear();
                                    }
                                    state.style_galley_cache.push((
                                        row.style.clone(),
                                        font_bits,
                                        generation,
                                        Arc::clone(&g),
                                    ));
                                    g
                                }
                            }
                            GridColumn::Cps => {
                                let idx = row.cps as usize;
                                if idx < state.cps_galley_cache.len() {
                                    if let Some(ref g) = state.cps_galley_cache[idx] {
                                        Arc::clone(g)
                                    } else {
                                        let s = std::str::from_utf8(format_u32_bytes(
                                            row.cps,
                                            &mut stack_buf,
                                        ))
                                        .unwrap_or("");
                                        let g = f.layout_no_wrap(
                                            s.to_owned(),
                                            font_body.clone(),
                                            Color32::PLACEHOLDER,
                                        );
                                        state.cps_galley_cache[idx] = Some(Arc::clone(&g));
                                        g
                                    }
                                } else {
                                    let s = std::str::from_utf8(format_u32_bytes(
                                        row.cps,
                                        &mut stack_buf,
                                    ))
                                    .unwrap_or("");
                                    f.layout_no_wrap(
                                        s.to_owned(),
                                        font_body.clone(),
                                        Color32::PLACEHOLDER,
                                    )
                                }
                            }
                            GridColumn::Start | GridColumn::End => {
                                let cs = if col == GridColumn::Start {
                                    row.start_cs
                                } else {
                                    row.end_cs
                                };
                                let tslot = &mut state.time_galley_cache[(cs as usize) & 255];
                                if tslot.cs == cs
                                    && tslot.font_bits == font_bits
                                    && tslot.generation == generation
                                    && let Some(ref g) = tslot.galley
                                {
                                    Arc::clone(g)
                                } else {
                                    let s = std::str::from_utf8(format_ass_time_bytes(
                                        cs,
                                        &mut stack_buf,
                                    ))
                                    .unwrap_or("");
                                    let g = f.layout_no_wrap(
                                        s.to_owned(),
                                        font_body.clone(),
                                        Color32::PLACEHOLDER,
                                    );
                                    *tslot = CachedTimeGalley {
                                        cs,
                                        font_bits,
                                        generation,
                                        galley: Some(Arc::clone(&g)),
                                    };
                                    g
                                }
                            }
                            GridColumn::Text => {
                                let offsets = row.marker_offsets.as_slice();
                                if offsets.is_empty() {
                                    cache_slot.text_x_offset = 0.0;
                                    cache_slot.marker_xs.clear();
                                    f.layout_no_wrap(
                                        row.display_text.clone(),
                                        font_body.clone(),
                                        Color32::PLACEHOLDER,
                                    )
                                } else if offsets.iter().all(|&o| o == 0) {
                                    // Leading-only marker fast path: avoid LayoutJob completely!
                                    let g = f.layout_no_wrap(
                                        row.display_text.clone(),
                                        font_body.clone(),
                                        Color32::PLACEHOLDER,
                                    );
                                    #[allow(clippy::cast_precision_loss)]
                                    {
                                        cache_slot.text_x_offset =
                                            (offsets.len() as f32) * marker_adv;
                                    }
                                    cache_slot.marker_xs.clear();
                                    for k in 0..offsets.len() {
                                        #[allow(clippy::cast_precision_loss)]
                                        cache_slot.marker_xs.push((k as f32 + 0.5) * marker_adv);
                                    }
                                    g
                                } else {
                                    let job = marker_text_job(
                                        &row.display_text,
                                        offsets,
                                        marker_adv,
                                        &font_body,
                                        Color32::PLACEHOLDER,
                                    );
                                    let g = f.layout_job(job);
                                    cache_slot.text_x_offset = 0.0;
                                    populate_marker_xs(
                                        &row.display_text,
                                        offsets,
                                        marker_adv,
                                        &g,
                                        &mut cache_slot.marker_xs,
                                    );
                                    g
                                }
                            }
                            GridColumn::LineNumber => {
                                #[allow(clippy::cast_possible_truncation)]
                                let s = std::str::from_utf8(format_u32_bytes(
                                    (row_idx + 1) as u32,
                                    &mut stack_buf,
                                ))
                                .unwrap_or("");
                                f.layout_no_wrap(
                                    s.to_owned(),
                                    font_body.clone(),
                                    Color32::PLACEHOLDER,
                                )
                            }
                            GridColumn::Layer => {
                                let s = std::str::from_utf8(format_i32_bytes(
                                    row.layer,
                                    &mut stack_buf,
                                ))
                                .unwrap_or("");
                                f.layout_no_wrap(
                                    s.to_owned(),
                                    font_body.clone(),
                                    Color32::PLACEHOLDER,
                                )
                            }
                            GridColumn::Actor => f.layout_no_wrap(
                                row.actor.clone(),
                                font_body.clone(),
                                Color32::PLACEHOLDER,
                            ),
                            GridColumn::Effect => f.layout_no_wrap(
                                row.effect.clone(),
                                font_body.clone(),
                                Color32::PLACEHOLDER,
                            ),
                            GridColumn::MarginL => {
                                let s = std::str::from_utf8(format_i32_bytes(
                                    row.margin_l,
                                    &mut stack_buf,
                                ))
                                .unwrap_or("");
                                f.layout_no_wrap(
                                    s.to_owned(),
                                    font_body.clone(),
                                    Color32::PLACEHOLDER,
                                )
                            }
                            GridColumn::MarginR => {
                                let s = std::str::from_utf8(format_i32_bytes(
                                    row.margin_r,
                                    &mut stack_buf,
                                ))
                                .unwrap_or("");
                                f.layout_no_wrap(
                                    s.to_owned(),
                                    font_body.clone(),
                                    Color32::PLACEHOLDER,
                                )
                            }
                            GridColumn::MarginV => {
                                let s = std::str::from_utf8(format_i32_bytes(
                                    row.margin_v,
                                    &mut stack_buf,
                                ))
                                .unwrap_or("");
                                f.layout_no_wrap(
                                    s.to_owned(),
                                    font_body.clone(),
                                    Color32::PLACEHOLDER,
                                )
                            }
                            GridColumn::Second => continue,
                        };
                        cache_slot.cols[col_idx] = Some(built);
                    }
                }
            });
        }

        // Pass 3: Paint visible rows without font locks, per-cell dividers, or per-row popups.
        let body_painter = ui.painter().clone();
        let mut first_row_top = f32::NAN;
        let mut last_row_bottom = f32::NAN;
        let mut body_left = 0.0_f32;
        let mut digit_buf = [0u8; 12];

        for &(vis_idx, row_idx) in vis_rows {
            let Some(row) = state.cached_rows.get(row_idx) else {
                continue;
            };
            let is_comment = row.is_comment;
            let is_selected = state.model.is_selected(row_idx);
            let is_active = state.model.active_row() == Some(row_idx);
            let is_overlap = state.model.is_overlapping(row_idx);
            let is_vis_frame =
                video_time_cs.is_some_and(|t| !is_comment && row.start_cs <= t && t < row.end_cs);

            let (row_rect, resp) =
                ui.allocate_exact_size(Vec2::new(avail_w, row_height), Sense::click());
            if first_row_top.is_nan() {
                first_row_top = row_rect.top();
                body_left = row_rect.left();
            }
            last_row_bottom = row_rect.bottom();

            let bg = if use_classic_light {
                if is_active || is_selected {
                    Color32::from_rgb(206, 255, 231)
                } else if is_comment {
                    Color32::from_rgb(216, 222, 245)
                } else {
                    Color32::WHITE
                }
            } else if is_active {
                rgba(palette.grid_active_bg)
            } else if is_selected {
                rgba(palette.grid_selected_bg)
            } else if is_comment {
                rgba(palette.grid_comment_bg)
            } else if row_idx % 2 == 1 {
                rgba(palette.grid_zebra_bg)
            } else {
                rgba(palette.grid_bg)
            };

            body_painter.rect_filled(row_rect, 0.0, bg);

            let text_col = if use_classic_light {
                if is_comment {
                    Color32::from_rgb(56, 70, 110)
                } else {
                    Color32::from_rgb(16, 16, 16)
                }
            } else if is_selected || is_active {
                rgba(palette.selection_text)
            } else if is_comment {
                rgba(palette.text_secondary)
            } else {
                rgba(palette.text_primary)
            };

            let cy = row_rect.center().y;
            let slot_idx = vis_idx & 255;
            let cache_slot = &state.row_galley_cache[slot_idx];

            for &(col, col_idx, x_rel, col_w) in active_cols {
                let cx = row_rect.left() + x_rel;
                let cell_rect = Rect::from_min_size(
                    Pos2::new(cx, row_rect.top()),
                    Vec2::new(col_w, row_height),
                );

                if col == GridColumn::Second {
                    if let Some(sec) = second_sub_active
                        && let Some((matched, Some(cell_galley))) = state
                            .cached_second_row_galley_at(
                                slot_idx, row_idx, sec, font_bits, generation,
                            )
                    {
                        let gsize = cell_galley.size();
                        let sec_col = if matched {
                            second_matched_col
                        } else {
                            second_unmatched_col
                        };
                        if gsize.x + 4.0 > col_w {
                            body_painter.with_clip_rect(cell_rect).galley(
                                Pos2::new(cx + 4.0, cy - gsize.y * 0.5),
                                Arc::clone(cell_galley),
                                sec_col,
                            );
                        } else {
                            body_painter.galley(
                                Pos2::new(cx + 4.0, cy - gsize.y * 0.5),
                                Arc::clone(cell_galley),
                                sec_col,
                            );
                        }
                    }
                    continue;
                }

                if col == GridColumn::LineNumber {
                    if use_classic_light {
                        let num_bg = if is_active || is_selected {
                            Color32::from_rgb(156, 226, 180)
                        } else {
                            Color32::from_rgb(196, 236, 201)
                        };
                        body_painter.rect_filled(cell_rect, 0.0, num_bg);
                    }
                    if let Some((collapsed, _cnt)) = state.model.fold_header_at(row_idx) {
                        let mx = cell_rect.left() + 6.0;
                        let my = cell_rect.center().y;
                        let tri = if collapsed {
                            vec![
                                Pos2::new(mx - 2.5, my - 3.5),
                                Pos2::new(mx + 3.0, my),
                                Pos2::new(mx - 2.5, my + 3.5),
                            ]
                        } else {
                            vec![
                                Pos2::new(mx - 3.5, my - 2.0),
                                Pos2::new(mx + 3.5, my - 2.0),
                                Pos2::new(mx, my + 3.0),
                            ]
                        };
                        body_painter.add(egui::Shape::convex_polygon(tri, text_col, Stroke::NONE));
                    }
                } else if col == GridColumn::Cps && !row.cps_exempt {
                    let cps = row.cps;
                    if cps >= state.cps_error_threshold {
                        let tint = if use_classic_light {
                            Color32::from_rgb(248, 166, 166)
                        } else {
                            Color32::from_rgba_unmultiplied(215, 55, 55, 110)
                        };
                        body_painter.rect_filled(cell_rect, 0.0, tint);
                    } else if cps >= state.cps_warn_threshold {
                        let tint = if use_classic_light {
                            Color32::from_rgb(255, 214, 214)
                        } else {
                            Color32::from_rgba_unmultiplied(215, 85, 85, 62)
                        };
                        body_painter.rect_filled(cell_rect, 0.0, tint);
                    }
                }

                let is_empty_text_col = match col {
                    GridColumn::Style => row.style.is_empty(),
                    GridColumn::Actor => row.actor.is_empty(),
                    GridColumn::Effect => row.effect.is_empty(),
                    GridColumn::Text => {
                        row.display_text.is_empty() && row.marker_offsets.is_empty()
                    }
                    _ => false,
                };
                if is_empty_text_col {
                    continue;
                }

                if let Some(ref cell_galley) = cache_slot.cols[col_idx] {
                    let gsize = cell_galley.size();
                    match col {
                        GridColumn::LineNumber | GridColumn::Layer | GridColumn::Cps => {
                            body_painter.galley(
                                Pos2::new(cx + (col_w - gsize.x) * 0.5, cy - gsize.y * 0.5),
                                Arc::clone(cell_galley),
                                text_col,
                            );
                        }
                        GridColumn::Text => {
                            let gx = cx + 4.0;
                            let gy = cy - gsize.y * 0.5;
                            let text_x = gx + cache_slot.text_x_offset;
                            let overflows = gsize.x + 4.0 + cache_slot.text_x_offset > col_w;
                            let clip_p;
                            let p: &egui::Painter = if overflows {
                                clip_p = body_painter.with_clip_rect(cell_rect);
                                &clip_p
                            } else {
                                &body_painter
                            };
                            let mxs = cache_slot.marker_xs.as_slice();
                            if !mxs.is_empty() {
                                let marker_col = Color32::from_rgba_unmultiplied(
                                    text_col.r(),
                                    text_col.g(),
                                    text_col.b(),
                                    marker_alpha,
                                );
                                for &x_rel_m in mxs {
                                    paint_tag_marker(
                                        p,
                                        Pos2::new(gx + x_rel_m, cy),
                                        state.tag_marker,
                                        marker_d,
                                        marker_col,
                                    );
                                }
                            }
                            if state.spell.enabled
                                && let Some(rs) = state.spell.rows.get_mut(&row_idx)
                            {
                                let gptr = Arc::as_ptr(cell_galley) as usize;
                                if rs.galley_ptr != gptr {
                                    fill_spell_underlines(
                                        &row.display_text,
                                        &rs.spans,
                                        cell_galley,
                                        &mut rs.underlines,
                                    );
                                    rs.galley_ptr = gptr;
                                }
                                let uy = snap_px(row_rect.bottom() - 3.0, ppp);
                                for &(x0, x1, soft) in &rs.underlines {
                                    let stroke = if soft {
                                        Stroke::new(1.0, soft_col)
                                    } else {
                                        Stroke::new(1.5, SPELL_ERROR_COLOUR)
                                    };
                                    p.line_segment(
                                        [Pos2::new(text_x + x0, uy), Pos2::new(text_x + x1, uy)],
                                        stroke,
                                    );
                                }
                            }
                            p.galley(Pos2::new(text_x, gy), Arc::clone(cell_galley), text_col);
                        }
                        GridColumn::Style | GridColumn::Actor | GridColumn::Effect => {
                            if gsize.x + 4.0 > col_w {
                                body_painter.with_clip_rect(cell_rect).galley(
                                    Pos2::new(cx + 4.0, cy - gsize.y * 0.5),
                                    Arc::clone(cell_galley),
                                    text_col,
                                );
                            } else {
                                body_painter.galley(
                                    Pos2::new(cx + 4.0, cy - gsize.y * 0.5),
                                    Arc::clone(cell_galley),
                                    text_col,
                                );
                            }
                        }
                        GridColumn::Start
                        | GridColumn::End
                        | GridColumn::MarginL
                        | GridColumn::MarginR
                        | GridColumn::MarginV => {
                            body_painter.galley(
                                Pos2::new(cx + 4.0, cy - gsize.y * 0.5),
                                Arc::clone(cell_galley),
                                text_col,
                            );
                        }
                        GridColumn::Second => {}
                    }
                } else {
                    // Cold numeric/time cell: paint directly via pre-shaped digit galleys.
                    let bytes: &[u8] = match col {
                        GridColumn::LineNumber =>
                        {
                            #[allow(clippy::cast_possible_truncation)]
                            format_u32_bytes((row_idx + 1) as u32, &mut digit_buf)
                        }
                        GridColumn::Layer => format_i32_bytes(row.layer, &mut digit_buf),
                        GridColumn::Cps => format_u32_bytes(row.cps, &mut digit_buf),
                        GridColumn::Start => format_ass_time_bytes(row.start_cs, &mut digit_buf),
                        GridColumn::End => format_ass_time_bytes(row.end_cs, &mut digit_buf),
                        _ => b"",
                    };
                    let mut total_w = 0.0_f32;
                    let mut gh = 12.0_f32;
                    let mut all_ok = !bytes.is_empty();
                    for &b in bytes {
                        let di = match b {
                            b'0'..=b'9' => (b - b'0') as usize,
                            b':' => 10,
                            b'.' => 11,
                            b'-' => 12,
                            _ => {
                                all_ok = false;
                                break;
                            }
                        };
                        if let Some((ref g, adv)) = state.digit_galleys[di] {
                            total_w += adv;
                            gh = g.size().y;
                        } else {
                            all_ok = false;
                            break;
                        }
                    }
                    if all_ok {
                        let mut dx = if matches!(
                            col,
                            GridColumn::LineNumber | GridColumn::Layer | GridColumn::Cps
                        ) {
                            cx + (col_w - total_w) * 0.5
                        } else {
                            cx + 4.0
                        };
                        let dy = cy - gh * 0.5;
                        for &b in bytes {
                            let di = match b {
                                b'0'..=b'9' => (b - b'0') as usize,
                                b':' => 10,
                                b'.' => 11,
                                _ => 12,
                            };
                            if let Some((ref g, adv)) = state.digit_galleys[di] {
                                body_painter.galley(Pos2::new(dx, dy), Arc::clone(g), text_col);
                                dx += adv;
                            }
                        }
                    }
                }
            }

            // Left indicator bars painted AFTER `LineNumber` `num_bg` so Classic Light fill never
            // overwrites them, and overlap + video-frame indicators render side-by-side when both apply.
            if is_overlap && is_vis_frame {
                let bar1 = Rect::from_min_size(row_rect.min, Vec2::new(2.5, row_height));
                body_painter.rect_filled(bar1, 0.0, overlap_col);
                let bar2 = Rect::from_min_size(
                    Pos2::new(row_rect.left() + 2.5, row_rect.top()),
                    Vec2::new(2.5, row_height),
                );
                body_painter.rect_filled(bar2, 0.0, focus_col);
            } else if is_overlap {
                let bar = Rect::from_min_size(row_rect.min, Vec2::new(2.5, row_height));
                body_painter.rect_filled(bar, 0.0, overlap_col);
            } else if is_vis_frame {
                let bar = Rect::from_min_size(row_rect.min, Vec2::new(2.5, row_height));
                body_painter.rect_filled(bar, 0.0, focus_col);
            }

            // Crisp 1-px row divider (or Aegisub blue focus frame on active row).
            let ry = snap_px(row_rect.bottom(), ppp);
            body_painter.line_segment(
                [
                    Pos2::new(row_rect.left(), ry),
                    Pos2::new(row_rect.right(), ry),
                ],
                border_stroke,
            );
            if is_active {
                body_painter.rect_stroke(row_rect, 0.0, active_stroke, egui::StrokeKind::Inside);
            }

            // Click selection (or fold toggle when clicking the left fold marker).
            if resp.clicked() {
                ctx_menu_close = true;
                let clicked_fold = state.model.fold_header_at(row_idx).is_some()
                    && resp
                        .interact_pointer_pos()
                        .is_some_and(|p| p.x <= row_rect.left() + 14.0);
                if clicked_fold {
                    if state.model.toggle_fold_at(row_idx) {
                        action = Some(GridAction::FoldChanged);
                    }
                } else {
                    if shift_down {
                        state.model.shift_click(row_idx);
                    } else if ctrl_down {
                        state.model.ctrl_click(row_idx);
                    } else {
                        state.model.click(row_idx);
                    }
                    // Aegisub MakeRowVisible: if the clicked row is partly clipped at the top or
                    // bottom of the viewport, scroll by the minimum amount to show it fully.
                    let clip = ui.clip_rect();
                    if row_rect.top() < clip.top() - 0.5 || row_rect.bottom() > clip.bottom() + 0.5
                    {
                        state.scroll_to_active_requested = true;
                        ui.ctx().request_repaint();
                    }
                    action = Some(GridAction::SelectionChanged {
                        active: state.model.active_row(),
                    });
                }
            }
            if resp.secondary_clicked() {
                ctx_menu_opened_row = Some(row_idx);
            }
        }

        // Draw full-height snapped vertical column dividers ONCE across the grid body.
        if !first_row_top.is_nan() {
            for &(_, _, x_rel, col_w) in active_cols {
                let sx = snap_px(body_left + x_rel + col_w, ppp);
                body_painter.line_segment(
                    [Pos2::new(sx, first_row_top), Pos2::new(sx, last_row_bottom)],
                    border_stroke,
                );
            }
        }
    });

    // Single grid-level context menu popup (avoids 20 per-row `resp.context_menu` checks per frame).
    // Aegisub 3.5.1: right-clicking any row preserves the current selection untouched.
    let popup_id = ui.make_persistent_id("hlouis_subtitle_grid_ctx_menu");
    let open_cmd = if let Some(r) = ctx_menu_opened_row {
        state.context_menu_row = Some(r);
        Some(SetOpenCommand::Bool(true))
    } else if ctx_menu_close {
        state.context_menu_row = None;
        Some(SetOpenCommand::Bool(false))
    } else {
        None
    };
    if open_cmd.is_some() || Popup::is_id_open(&ctx, popup_id) {
        let sel_count = state.model.selected_count();
        Popup::new(popup_id, ctx, PopupAnchor::PointerFixed, ui.layer_id())
            .kind(PopupKind::Menu)
            .layout(Layout::top_down_justified(Align::LEFT))
            .gap(0.0)
            .open_memory(open_cmd)
            .show(|ui| {
                if ui.button("Insert (before)").clicked() {
                    action = Some(GridAction::Command("subtitle/insert/before"));
                    ui.close();
                }
                if ui.button("Insert (after)").clicked() {
                    action = Some(GridAction::Command("subtitle/insert/after"));
                    ui.close();
                }
                if ui.button("Duplicate").clicked() {
                    action = Some(GridAction::Command("edit/line/duplicate"));
                    ui.close();
                }
                ui.separator();
                ui.menu_button("Folding", |ui| {
                    if ui
                        .add_enabled(
                            sel_count >= 2,
                            egui::Button::new("Create Fold from Selection"),
                        )
                        .clicked()
                    {
                        action = Some(GridAction::Command("grid/fold/create"));
                        ui.close();
                    }
                    if ui.button("Toggle Fold").clicked() {
                        action = Some(GridAction::Command("grid/fold/toggle"));
                        ui.close();
                    }
                    if ui.button("Remove Fold").clicked() {
                        action = Some(GridAction::Command("grid/fold/remove"));
                        ui.close();
                    }
                    ui.separator();
                    if ui.button("Expand All Folds").clicked() {
                        action = Some(GridAction::Command("grid/fold/expand_all"));
                        ui.close();
                    }
                    if ui.button("Collapse All Folds").clicked() {
                        action = Some(GridAction::Command("grid/fold/collapse_all"));
                        ui.close();
                    }
                });
                if ui.button("Quick Filter...").clicked() {
                    action = Some(GridAction::Command("grid/filter/toggle"));
                    ui.close();
                }
                if let Some(ctx_row) = state.context_menu_row {
                    let cur_override = state.model.style_class_override_for_row(ctx_row);
                    let style_cls_lbl = catalog
                        .get("grid-ctx-style-class")
                        .unwrap_or("This style is");
                    ui.menu_button(style_cls_lbl, |ui| {
                        let auto_lbl = catalog.get("grid-ctx-style-class-auto").unwrap_or("Auto");
                        if ui
                            .selectable_label(cur_override == StyleClassOverride::Auto, auto_lbl)
                            .clicked()
                        {
                            action = Some(GridAction::SetStyleClassOverride {
                                row: ctx_row,
                                mode: StyleClassOverride::Auto,
                            });
                            ui.close();
                        }
                        let dlg_lbl = catalog
                            .get("grid-ctx-style-class-dialogue")
                            .unwrap_or("Dialogue");
                        if ui
                            .selectable_label(cur_override == StyleClassOverride::Dialogue, dlg_lbl)
                            .clicked()
                        {
                            action = Some(GridAction::SetStyleClassOverride {
                                row: ctx_row,
                                mode: StyleClassOverride::Dialogue,
                            });
                            ui.close();
                        }
                        let kara_lbl = catalog
                            .get("grid-ctx-style-class-karaoke")
                            .unwrap_or("Karaoke");
                        if ui
                            .selectable_label(cur_override == StyleClassOverride::Karaoke, kara_lbl)
                            .clicked()
                        {
                            action = Some(GridAction::SetStyleClassOverride {
                                row: ctx_row,
                                mode: StyleClassOverride::Karaoke,
                            });
                            ui.close();
                        }
                    });
                }
                ui.separator();
                if ui.button("Cut").clicked() {
                    action = Some(GridAction::Command("edit/line/cut"));
                    ui.close();
                }
                if ui.button("Copy").clicked() {
                    action = Some(GridAction::Command("edit/line/copy"));
                    ui.close();
                }
                if ui.button("Paste").clicked() {
                    action = Some(GridAction::Command("edit/line/paste"));
                    ui.close();
                }
                if ui.button("Paste Over...").clicked() {
                    action = Some(GridAction::Command("edit/line/paste/over"));
                    ui.close();
                }
                ui.separator();
                if ui
                    .add_enabled(
                        sel_count >= 2,
                        egui::Button::new("Make Times Continuous (Change Start)"),
                    )
                    .clicked()
                {
                    action = Some(GridAction::Command("time/continuous/start"));
                    ui.close();
                }
                if ui
                    .add_enabled(
                        sel_count >= 2,
                        egui::Button::new("Make Times Continuous (Change End)"),
                    )
                    .clicked()
                {
                    action = Some(GridAction::Command("time/continuous/end"));
                    ui.close();
                }
                if ui.button("Snap to Scene").clicked() {
                    action = Some(GridAction::Command("time/snap/scene"));
                    ui.close();
                }
                if ui
                    .button(
                        catalog
                            .get("grid-ctx-jump-next-speech")
                            .unwrap_or("Jump to next speech"),
                    )
                    .clicked()
                {
                    action = Some(GridAction::Command("timing/jump_to_next_speech"));
                    ui.close();
                }
                ui.separator();
                ui.menu_button("HLouis", |ui| {
                    if ui.button("Select Lines by Style (Quick)").clicked() {
                        action = Some(GridAction::Command("hlouis/select_by_style"));
                        ui.close();
                    }
                    if ui.button("Select Lines by Style...").clicked() {
                        action = Some(GridAction::Command("hlouis/select_by_style_dialog"));
                        ui.close();
                    }
                    if ui.button("Clean Whitespace & Line Breaks...").clicked() {
                        action = Some(GridAction::Command("hlouis/clean_whitespace"));
                        ui.close();
                    }
                });
                ui.separator();
                if ui
                    .add_enabled(sel_count == 2, egui::Button::new("Swap Lines"))
                    .clicked()
                {
                    action = Some(GridAction::Command("grid/swap"));
                    ui.close();
                }
                if ui
                    .add_enabled(sel_count >= 2, egui::Button::new("Join (concatenate)"))
                    .clicked()
                {
                    action = Some(GridAction::Command("edit/line/join/concatenate"));
                    ui.close();
                }
                if ui
                    .add_enabled(sel_count >= 2, egui::Button::new("Join (keep first)"))
                    .clicked()
                {
                    action = Some(GridAction::Command("edit/line/join/keep_first"));
                    ui.close();
                }
                if ui
                    .add_enabled(sel_count >= 2, egui::Button::new("Join (as Karaoke)"))
                    .clicked()
                {
                    action = Some(GridAction::Command("edit/line/join/as_karaoke"));
                    ui.close();
                }
                if ui
                    .add_enabled(sel_count >= 1, egui::Button::new("Delete Lines"))
                    .clicked()
                {
                    action = Some(GridAction::Command("edit/line/delete"));
                    ui.close();
                }
            });
    } else if state.context_menu_row.is_some() {
        state.context_menu_row = None;
    }

    state.model.scroll_y = out_scroll.state.clamped_offset().y;
    action
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::Harness;
    use i18n_catalog::Locale;
    use theme::ThemeSpec;

    fn sample_script(n: usize) -> ScriptFile {
        let mut script = ScriptFile::new_default();
        let sec = script.ensure_events_section_mut();
        for i in 0..n {
            #[allow(clippy::cast_possible_truncation)]
            let s = u32::try_from(i).unwrap_or(0) * 100;
            sec.insert_event(
                i,
                AssEvent::dialogue(
                    AssTime::from_cs(s),
                    AssTime::from_cs(s + 120),
                    r"{\an5}Hello\Nsubtitle world",
                ),
            );
        }
        script
    }

    #[allow(clippy::too_many_arguments)]
    fn run_grid_frame(
        ctx: &egui::Context,
        screen: Rect,
        events: Vec<egui::Event>,
        script: &ScriptFile,
        state: &mut SubtitleGridState,
        video_cs: Option<u32>,
        pal: &Palette,
        cat: &Catalog,
    ) -> (egui::FullOutput, Option<GridAction>) {
        let mut emitted = None;
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    emitted = show_subtitle_grid(ui, script, state, video_cs, pal, cat);
                });
            },
        );
        out.textures_delta.clear();
        (out, emitted)
    }

    #[test]
    fn virtualised_grid_renders_with_kittest_and_default_hidden_columns() {
        let script = sample_script(1_000);
        let mut state = SubtitleGridState::default();
        state.sync_from_script(&script);
        assert!(state.model.columns.layer);
        assert!(state.model.columns.actor);
        assert!(state.model.columns.effect);
        assert!(state.model.columns.margin_l);
        assert!(state.model.columns.cps);
        assert!(!state.is_column_shown(GridColumn::Actor));
        assert!(!state.is_column_shown(GridColumn::Layer));
        assert!(!state.is_column_shown(GridColumn::Effect));
        assert!(!state.is_column_shown(GridColumn::MarginL));

        let pal = theme::palette(ThemeSpec::Light);
        let cat = Catalog::for_locale(Locale::En);
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let mut inited = false;
        let mut harness = Harness::new_ui(move |ui| {
            if !inited {
                ui.ctx().set_fonts(fonts.clone());
                inited = true;
            }
            let _ = show_subtitle_grid(ui, &script, &mut state, Some(150), &pal, &cat);
        });
        harness.run();
    }

    /// Regression: cross-frame `Arc<Galley>` caches kept stale atlas UVs / pixels-per-point
    /// after egui rebuilt its font atlas (garbled header and cells in the first real build).
    #[test]
    fn grid_galleys_are_fresh_after_atlas_rebuild() {
        let mut script = sample_script(40);
        let mut state = SubtitleGridState::default();
        state.sync_from_script(&script);
        let pal = theme::palette(ThemeSpec::Light);
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let frame = |ctx: &egui::Context, script: &ScriptFile, state: &mut SubtitleGridState| {
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                let _ = show_subtitle_grid(ui, script, state, None, &pal, &cat);
            });
            out.textures_delta.clear();
            let galleys = ui_theme::galley_check::text_galleys(&out.shapes);
            assert!(
                galleys.iter().any(|g| g.job.text == "Start"),
                "header must be painted"
            );
            ui_theme::galley_check::count_stale(ctx, &out.shapes)
        };
        assert_eq!(frame(&ctx, &script, &mut state), 0);
        assert_eq!(frame(&ctx, &script, &mut state), 0);

        // New glyphs (Vietnamese + CJK) land in the atlas, then the scale changes.
        let sec = script.ensure_events_section_mut();
        for i in 0..40usize {
            sec.insert_event(
                i,
                AssEvent::dialogue(
                    AssTime::from_cs(1_000),
                    AssTime::from_cs(2_000),
                    "Tiếng Việt ắặẳẵ ứừửữự ờởỡợ 日本語の字幕テスト 漢字かな",
                ),
            );
        }
        state.sync_from_script(&script);
        assert_eq!(frame(&ctx, &script, &mut state), 0);
        ctx.set_pixels_per_point(1.5);
        assert_eq!(frame(&ctx, &script, &mut state), 0);
        assert_eq!(frame(&ctx, &script, &mut state), 0);
        ctx.set_pixels_per_point(1.0);
        assert_eq!(frame(&ctx, &script, &mut state), 0);

        // Rebuilding the fonts invalidates every galley.
        let gen_before = state.galley_epoch.sync(&ctx);
        ctx.set_fonts(egui::FontDefinitions::default());
        assert_eq!(frame(&ctx, &script, &mut state), 0);
        assert!(
            state.galley_epoch.sync(&ctx) > gen_before,
            "font rebuild not noticed"
        );

        // Fill the glyph atlas past egui's reset threshold with many large glyph sizes.
        let mut filled = false;
        for round in 0..400u32 {
            #[allow(clippy::cast_precision_loss)]
            let size = 40.0 + round as f32 * 0.37;
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                let _ = ui.fonts_mut(|f| {
                    f.layout_no_wrap(
                        "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz".to_owned(),
                        FontId::proportional(size),
                        Color32::WHITE,
                    )
                });
                // The method path form does not satisfy the higher-ranked closure bound.
                #[allow(clippy::redundant_closure_for_method_calls)]
                let ratio = ui.fonts(|f| f.font_atlas_fill_ratio());
                filled = ratio > 0.8;
            });
            out.textures_delta.clear();
            if filled {
                break;
            }
        }
        assert!(filled, "could not fill the font atlas for the reset test");
        let gen_before = state.galley_epoch.sync(&ctx);
        assert_eq!(
            frame(&ctx, &script, &mut state),
            0,
            "stale galleys after atlas reset"
        );
        assert!(
            state.galley_epoch.sync(&ctx) > gen_before,
            "atlas reset not noticed by the galley epoch"
        );
    }

    #[test]
    fn karaoke_only_detection_and_consecutive_marker_collapsing() {
        assert!(is_karaoke_only_block(r"\k40"));
        assert!(is_karaoke_only_block(r"\kf50\ko20\K10"));
        assert!(!is_karaoke_only_block(r"\k40\blur2"));
        assert!(!is_karaoke_only_block(r"\an8\pos(960,80)"));
        assert!(!is_karaoke_only_block("comment"));
        assert!(!is_karaoke_only_block(r"\kt40"));

        let cfg = GridDisplayConfig::default();
        let mut out = String::new();
        let mut markers = Vec::new();

        // Karaoke-only line with hide_karaoke_only=true -> plain syllables, zero markers.
        format_grid_row_text(
            r"{\k40}Ni{\k50}ge{\k60}ta{\k30}ku {\k40}na{\k50}ru",
            &cfg,
            HiddenTagMarker::SmallDot,
            true,
            &mut out,
            &mut markers,
        );
        assert_eq!(markers, [] as [u16; 0]);
        assert_eq!(out, "Nigetaku naru");

        // Karaoke-only line with hide_karaoke_only=false -> markers emitted at exact offsets.
        format_grid_row_text(
            r"{\k40}Ni{\k50}ge",
            &cfg,
            HiddenTagMarker::SmallDot,
            false,
            &mut out,
            &mut markers,
        );
        assert_eq!(markers, vec![0, 2]);
        assert_eq!(out, "Nige");

        // Consecutive hidden blocks emit ONE marker per override block (never merged).
        format_grid_row_text(
            r"{\an8}{\blur2}Typeset",
            &cfg,
            HiddenTagMarker::AegisubCircle,
            false,
            &mut out,
            &mut markers,
        );
        assert_eq!(markers, vec![0, 0]);
        assert_eq!(out, "Typeset");

        // Default SubtitleGridState uses AegisubCircle with hide_karaoke_only_markers = false.
        let def = SubtitleGridState::default();
        assert_eq!(def.tag_marker, HiddenTagMarker::AegisubCircle);
        assert!(!def.hide_karaoke_only_markers);
        format_grid_row_text(
            r"{\k40}Ni{\k50}ge{\k60}ta{\k30}ku {\k40}na{\k50}ru",
            &cfg,
            def.tag_marker,
            def.hide_karaoke_only_markers,
            &mut out,
            &mut markers,
        );
        assert_eq!(markers, vec![0, 2, 4, 6, 9, 11]);
        assert_eq!(out, "Nigetaku naru");

        // Plain line has zero markers.
        format_grid_row_text(
            "Plain Vietnamese: Ầ, ữ, ỗ",
            &cfg,
            HiddenTagMarker::SmallDot,
            true,
            &mut out,
            &mut markers,
        );
        assert_eq!(markers, [] as [u16; 0]);
        assert_eq!(out, "Plain Vietnamese: Ầ, ữ, ỗ");
    }

    #[test]
    fn grid_tag_markers_render_karaoke_typeset_plain_in_all_themes_at_200_dpi() {
        let mut script = ScriptFile::new_default();
        let sec = script.ensure_events_section_mut();
        sec.insert_event(
            0,
            AssEvent::dialogue(
                AssTime::ZERO,
                AssTime::from_cs(240),
                r"{\k40}Ni{\k50}ge{\k60}ta{\k30}ku {\k40}na{\k50}ru",
            ),
        );
        sec.insert_event(
            1,
            AssEvent::dialogue(
                AssTime::from_cs(240),
                AssTime::from_cs(420),
                r"{\an8\pos(960,80)\blur2}Typeset sign / Tiêu đề cảnh",
            ),
        );
        sec.insert_event(
            2,
            AssEvent::dialogue(
                AssTime::from_cs(420),
                AssTime::from_cs(600),
                r"Plain line with stacked diacritics: Ầ, ữ, ỗ",
            ),
        );

        let themes = [
            ThemeSpec::Light,
            ThemeSpec::Dark,
            ThemeSpec::EyeComfort {
                base: theme::BaseTheme::Dark,
                strength: 65,
            },
        ];
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        for spec in themes {
            let mut state = SubtitleGridState::default();
            state.sync_from_script(&script);
            let pal = theme::palette(spec);
            let cat = Catalog::for_locale(Locale::En);
            let script_c = script.clone();
            let fonts_c = fonts.clone();
            let mut inited = false;
            let mut harness = Harness::builder()
                .with_size(Vec2::new(720.0, 220.0))
                .with_pixels_per_point(2.0)
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    if !inited {
                        ui.ctx().set_fonts(fonts_c.clone());
                        inited = true;
                    }
                    let _ = show_subtitle_grid(ui, &script_c, &mut state, None, &pal, &cat);
                });
            harness.run();
        }
    }

    #[test]
    fn quick_filter_matches_fields_and_overlaps_and_clears() {
        let src = concat!(
            "[Script Info]\n",
            "ScriptType: v4.00+\n\n",
            "[Events]\n",
            "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
            "Dialogue: 0,0:00:01.00,0:00:04.00,Default,Alice,0,0,0,fx1,Hello world\n",
            "Dialogue: 0,0:00:02.00,0:00:05.00,Sign,Bob,0,0,0,,Overlapping sign\n",
            "Dialogue: 0,0:00:10.00,0:00:12.00,Default,Charlie,0,0,0,kara,Solo line\n",
        );
        let script = ass_core::parse_ass(src).value;
        let mut grid = SubtitleGridState::default();
        grid.sync_from_script(&script);
        assert_eq!(grid.model.visible_row_count(), 3);

        // Filter by Style
        grid.filter.style = "sign".to_string();
        grid.apply_quick_filter(&script);
        assert_eq!(grid.model.visible_row_count(), 1);
        assert_eq!(grid.model.logical_row_at_visible(0), Some(1));

        // Filter by Overlaps only
        grid.filter.clear();
        grid.filter.overlaps_only = true;
        grid.apply_quick_filter(&script);
        assert_eq!(grid.model.visible_row_count(), 2);
        assert_eq!(grid.model.logical_row_at_visible(0), Some(0));
        assert_eq!(grid.model.logical_row_at_visible(1), Some(1));

        // Filter by Actor + Effect + Text
        grid.filter.clear();
        grid.filter.actor = "char".to_string();
        grid.filter.effect = "KARA".to_string();
        grid.filter.text = "solo".to_string();
        grid.apply_quick_filter(&script);
        assert_eq!(grid.model.visible_row_count(), 1);
        assert_eq!(grid.model.logical_row_at_visible(0), Some(2));

        // Clear restores all rows
        grid.filter.clear();
        grid.apply_quick_filter(&script);
        assert_eq!(grid.model.visible_row_count(), 3);
    }

    #[test]
    fn grid_filter_whitespace_only_is_inactive() {
        let mut f = GridFilter::default();
        assert!(!f.is_active());
        f.style = "   ".to_owned();
        f.actor = "\t".to_owned();
        f.effect = " \n ".to_owned();
        f.text = "   ".to_owned();
        assert!(!f.is_active());
        f.text = " a ".to_owned();
        assert!(f.is_active());
    }

    #[test]
    fn row_display_text_filters_unhydrated_rows() {
        let script = sample_script(100);
        let mut state = SubtitleGridState::default();
        state.sync_from_script(&script);
        assert!(state.row_display_text(0).is_some());
        assert!(state.row_display_text(63).is_some());
        assert!(state.row_display_text(64).is_none());
        assert!(state.row_display_text(99).is_none());
    }

    #[test]
    fn tag_marker_truncation_does_not_push_after_max_chars() {
        let cfg = GridDisplayConfig {
            mode: TagDisplayMode::Simplify,
            max_chars: Some(5),
            ellipsis: "...",
            ..GridDisplayConfig::default()
        };
        let mut out = String::new();
        let mut markers = Vec::new();
        format_grid_row_text(
            r"{\i1}Hello{\b1}world",
            &cfg,
            HiddenTagMarker::AegisubCircle,
            false,
            &mut out,
            &mut markers,
        );
        assert_eq!(out, "Hello...");
        assert_eq!(markers, vec![0]);

        let mut inline_markers = InlineMarkers::default();
        let _ = hydrate_row_text(
            r"{\i1}Hello{\b1}world",
            false,
            "",
            0,
            100,
            &cfg,
            HiddenTagMarker::AegisubCircle,
            false,
            &mut out,
            &mut inline_markers,
        );
        assert_eq!(out, "Hello...");
        assert_eq!(inline_markers.as_slice(), &[0]);
    }

    #[test]
    fn compute_text_cps_counts_literal_backslashes() {
        // Duration = 100 cs (1.0 s), so CPS == visible_chars.
        assert_eq!(compute_text_cps(r"a\Nb", 0, 100), 2);
        assert_eq!(compute_text_cps(r"a\nb", 0, 100), 2);
        assert_eq!(compute_text_cps(r"a\hb", 0, 100), 2);
        assert_eq!(compute_text_cps(r"a\xb", 0, 100), 4);
        assert_eq!(compute_text_cps(r"a\\b", 0, 100), 4);
        assert_eq!(compute_text_cps(r"a\", 0, 100), 2);
        assert_eq!(compute_text_cps(r"a\{\i1}b", 0, 100), 3);

        // Verify fused hydrate_row_text agrees with compute_text_cps.
        let cfg = GridDisplayConfig::default();
        let mut out = String::new();
        let mut markers = InlineMarkers::default();
        for raw in [r"a\Nb", r"a\xb", r"a\\b", r"a\", r"a\{\i1}b"] {
            let expected = compute_text_cps(raw, 0, 100);
            let (got, _) = hydrate_row_text(
                raw,
                false,
                "",
                0,
                100,
                &cfg,
                HiddenTagMarker::AegisubCircle,
                false,
                &mut out,
                &mut markers,
            );
            assert_eq!(got, expected, "mismatch for {raw:?}");
        }
    }

    #[test]
    fn spell_last_visible_range_updates_without_one_frame_lag() {
        let script = sample_script(500);
        let mut state = SubtitleGridState::default();
        state.sync_from_script(&script);
        state.model.click(250);
        state.scroll_to_active();

        let pal = theme::palette(ThemeSpec::Light);
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 220.0));
        let _ = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);
        assert!(
            state.spell.last_visible_range.contains(&250),
            "expected row 250 in immediate visible range {:?}",
            state.spell.last_visible_range
        );
    }

    #[test]
    fn classic_light_overlap_and_vis_frame_bars_painted_after_num_bg() {
        let mut script = ScriptFile::new_default();
        let sec = script.ensure_events_section_mut();
        sec.insert_event(
            0,
            AssEvent::dialogue(AssTime::from_cs(100), AssTime::from_cs(400), "First"),
        );
        sec.insert_event(
            1,
            AssEvent::dialogue(AssTime::from_cs(200), AssTime::from_cs(500), "Overlap"),
        );

        let mut state = SubtitleGridState {
            classic_light_colors: true,
            ..Default::default()
        };
        state.sync_from_script(&script);
        let pal = theme::palette(ThemeSpec::Light);
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 220.0));
        // t = 250 cs is inside both overlapping rows (0 and 1).
        let (out, _) = run_grid_frame(
            &ctx,
            screen,
            vec![],
            &script,
            &mut state,
            Some(250),
            &pal,
            &cat,
        );

        let overlap_col = rgba(pal.grid_overlap);
        let focus_col = rgba(pal.focus_ring);
        let num_bg = Color32::from_rgb(196, 236, 201);
        let num_bg_sel = Color32::from_rgb(156, 226, 180);

        let mut first_num_bg_idx = None;
        let mut first_overlap_idx = None;
        let mut first_focus_idx = None;
        for (i, cs) in out.shapes.iter().enumerate() {
            if let egui::Shape::Rect(r) = &cs.shape {
                if r.fill == num_bg || r.fill == num_bg_sel {
                    first_num_bg_idx.get_or_insert(i);
                } else if r.fill == overlap_col && (r.rect.width() - 2.5).abs() < 0.1 {
                    first_overlap_idx.get_or_insert(i);
                } else if r.fill == focus_col && (r.rect.width() - 2.5).abs() < 0.1 {
                    first_focus_idx.get_or_insert(i);
                }
            }
        }
        let num_idx = first_num_bg_idx.expect("Classic Light LineNumber bg must be painted");
        let ov_idx = first_overlap_idx.expect("overlap indicator bar must be painted");
        let vf_idx = first_focus_idx.expect("video-frame indicator bar must be painted");
        assert!(
            ov_idx > num_idx && vf_idx > num_idx,
            "indicator bars ({ov_idx}, {vf_idx}) must be painted after LineNumber bg ({num_idx})"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn context_menu_jump_next_speech_and_continuous_guard() {
        let script = sample_script(5);
        let mut state = SubtitleGridState::default();
        state.sync_from_script(&script);
        state.model.click(0); // sel_count == 1

        let pal = theme::palette(ThemeSpec::Light);
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 500.0));
        let click_events = |pos: Pos2, button: egui::PointerButton| {
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos,
                    button,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };

        // Frame 1: initial layout; Frame 2: right-click row 0; Frame 3: render open menu.
        let _ = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);
        let _ = run_grid_frame(
            &ctx,
            screen,
            click_events(Pos2::new(100.0, 35.0), egui::PointerButton::Secondary),
            &script,
            &mut state,
            None,
            &pal,
            &cat,
        );
        let (out, _) = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);

        let mut snap_y = None;
        let mut jump_rect = None;
        let mut cont_rect = None;
        let expected_jump = cat
            .get("grid-ctx-jump-next-speech")
            .unwrap_or("Jump to next speech");
        for cs in &out.shapes {
            if let egui::Shape::Text(t) = &cs.shape {
                if t.galley.job.text == "Snap to Scene" {
                    snap_y = Some(t.pos.y);
                } else if t.galley.job.text == expected_jump {
                    jump_rect = Some(Rect::from_min_size(t.pos, t.galley.size()));
                } else if t.galley.job.text == "Make Times Continuous (Change Start)" {
                    cont_rect = Some(Rect::from_min_size(t.pos, t.galley.size()));
                }
            }
        }
        let snap_y = snap_y.expect("Snap to Scene item should be visible in context menu");
        let jump_rect =
            jump_rect.expect("Jump to next speech item should be visible in context menu");
        let cont_rect = cont_rect.expect("Make Times Continuous item should be visible");
        assert!(
            jump_rect.top() > snap_y,
            "Jump to next speech must appear right after Snap to Scene"
        );

        // Click "Jump to next speech" -> emits Command("timing/jump_to_next_speech") and closes menu.
        let (_, emitted) = run_grid_frame(
            &ctx,
            screen,
            click_events(jump_rect.center(), egui::PointerButton::Primary),
            &script,
            &mut state,
            None,
            &pal,
            &cat,
        );
        assert_eq!(
            emitted,
            Some(GridAction::Command("timing/jump_to_next_speech"))
        );

        // Re-open menu with sel_count == 1 and verify disabled "Make Times Continuous" emits None.
        let _ = run_grid_frame(
            &ctx,
            screen,
            click_events(Pos2::new(100.0, 35.0), egui::PointerButton::Secondary),
            &script,
            &mut state,
            None,
            &pal,
            &cat,
        );
        let _ = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);
        let (_, cont_emitted) = run_grid_frame(
            &ctx,
            screen,
            click_events(cont_rect.center(), egui::PointerButton::Primary),
            &script,
            &mut state,
            None,
            &pal,
            &cat,
        );
        assert_eq!(cont_emitted, None);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn second_column_default_off_and_renders_matched_and_unmatched_with_palette_colors() {
        let mut main_script = ScriptFile::new_default();
        let msec = main_script.ensure_events_section_mut();
        msec.insert_event(
            0,
            AssEvent::dialogue(AssTime::from_cs(100), AssTime::from_cs(300), "Main line 1"),
        );
        msec.insert_event(
            1,
            AssEvent::dialogue(AssTime::from_cs(800), AssTime::from_cs(900), "Main line 2"),
        );

        let mut sec_script = ScriptFile::new_default();
        let ssec = sec_script.ensure_events_section_mut();
        ssec.insert_event(
            0,
            AssEvent::dialogue(
                AssTime::from_cs(120),
                AssTime::from_cs(280),
                "Second translation 1",
            ),
        );
        let second_sub = second_sub::SecondSubController::from_script(
            sec_script,
            None,
            second_sub::SecondSubFormat::Ass,
        );

        let mut state = SubtitleGridState::default();
        state.sync_from_script(&main_script);
        // Default OFF.
        assert!(!state.model.columns.second);
        assert!(!state.is_column_shown(GridColumn::Second));

        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(960.0, 220.0));

        // When column is off, second text must not appear.
        let mut out_off = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let _ = show_subtitle_grid_with_second_sub(
                        ui,
                        &main_script,
                        &mut state,
                        None,
                        Some(&second_sub),
                        &pal,
                        &cat,
                    );
                });
            },
        );
        out_off.textures_delta.clear();
        assert!(
            !ui_theme::galley_check::text_galleys(&out_off.shapes)
                .iter()
                .any(|g| g.job.text == "Second translation 1"),
            "Second column must not render when disabled"
        );

        // Enable Second column: matched row uses text_secondary, unmatched row renders "—" in text_disabled.
        state.model.columns.second = true;
        assert!(state.is_column_shown(GridColumn::Second));
        let mut out_on = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let _ = show_subtitle_grid_with_second_sub(
                        ui,
                        &main_script,
                        &mut state,
                        None,
                        Some(&second_sub),
                        &pal,
                        &cat,
                    );
                });
            },
        );
        out_on.textures_delta.clear();
        let mut saw_matched = false;
        let mut saw_unmatched = false;
        for cs in &out_on.shapes {
            if let egui::Shape::Text(t) = &cs.shape {
                if t.galley.job.text == "Second translation 1"
                    && t.fallback_color == rgba(pal.text_secondary)
                {
                    saw_matched = true;
                } else if t.galley.job.text == "—" && t.fallback_color == rgba(pal.text_disabled)
                {
                    saw_unmatched = true;
                }
            }
        }
        assert!(
            saw_matched,
            "expected matched second-sub text in palette.text_secondary"
        );
        assert!(
            saw_unmatched,
            "expected unmatched '—' in palette.text_disabled"
        );
    }

    #[test]
    fn filtered_rows_at_256_stride_do_not_collide_in_row_cache() {
        let mut script = ScriptFile::new_default();
        let sec = script.ensure_events_section_mut();
        for i in 0..600usize {
            let mut ev = AssEvent::dialogue(
                AssTime::from_cs(u32::try_from(i).unwrap_or(0) * 10),
                AssTime::from_cs(u32::try_from(i).unwrap_or(0) * 10 + 50),
                if i == 0 {
                    "Row Zero"
                } else if i == 256 {
                    "Row TwoFiftySix"
                } else if i == 512 {
                    "Row FiveTwelve"
                } else {
                    "Skip"
                },
            );
            if i == 0 || i == 256 || i == 512 {
                ev.set_style("Keep".to_owned());
            }
            sec.insert_event(i, ev);
        }

        let mut state = SubtitleGridState::default();
        state.sync_from_script(&script);
        state.filter.style = "Keep".to_owned();
        state.apply_quick_filter(&script);
        assert_eq!(state.model.visible_row_count(), 3);

        let pal = theme::palette(ThemeSpec::Light);
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 220.0));
        let (out, _) = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);
        let galleys = ui_theme::galley_check::text_galleys(&out.shapes);
        let texts: Vec<&str> = galleys.iter().map(|g| g.job.text.as_str()).collect();
        assert!(
            texts.contains(&"Row Zero"),
            "missing Row Zero in painted galleys: {texts:?}"
        );
        assert!(
            texts.contains(&"Row TwoFiftySix"),
            "missing Row TwoFiftySix in painted galleys: {texts:?}"
        );
        assert!(
            texts.contains(&"Row FiveTwelve"),
            "missing Row FiveTwelve in painted galleys: {texts:?}"
        );
    }

    #[test]
    fn negative_layer_renders_minus_sign_on_cold_path() {
        let mut script = ScriptFile::new_default();
        let sec = script.ensure_events_section_mut();
        let mut ev = AssEvent::dialogue(AssTime::from_cs(0), AssTime::from_cs(200), "Neg layer");
        ev.set_layer(-5);
        sec.insert_event(0, ev);

        let mut state = SubtitleGridState::default();
        state.sync_from_script(&script);
        assert!(state.is_column_shown(GridColumn::Layer));

        let pal = theme::palette(ThemeSpec::Light);
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 220.0));
        // Frame 1 is the cold path where Layer paints via `digit_galleys`.
        let (out, _) = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);
        let galleys = ui_theme::galley_check::text_galleys(&out.shapes);
        let texts: Vec<&str> = galleys.iter().map(|g| g.job.text.as_str()).collect();
        assert!(
            texts.contains(&"-") && texts.contains(&"5"),
            "expected '-' and '5' digit galleys for negative Layer on cold path: {texts:?}"
        );
    }
}
