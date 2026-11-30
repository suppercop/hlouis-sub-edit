//! Virtualised high-performance subtitle grid widget (`egui 0.37`) built on [`grid_model::GridModel`],
//! [`syntax_highlight::GridDisplayConfig`], [`theme::Palette`], and [`i18n_catalog::Catalog`].
//!
//! Mirrors Aegisub 3.2.2 / 3.5.1 `src/base_grid.cpp`:
//! - Default visible columns: `#`, `Start`, `End`, `CPS`, `Style`, `Text` (`Layer`, `Actor`,
//!   `Effect`, and `Margins` hidden by default, matching the owner's Aegisub 3.2.2-style config).
//! - Classic Aegisub Light styling: light-blue header row, light-green `#` column, white normal
//!   rows, Aegisub blue selection, proportional UI font for times and text, compact 16 px rows.
//! - Plain CPS numbers with subtle background warning tint above threshold (Aegisub 3.5 style).
//! - Literal `\N` preserved in Text column; override `{...}` blocks simplified with `'☀'` only
//!   when `display_cfg.mode == TagDisplayMode::Simplify`.
//! - Virtualised rendering (`ScrollArea::show_rows`): `< 1 ms` CPU on 200,000 lines.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use ass_core::{AssEvent, AssTime, EventKind, ScriptFile};
use egui::{
    Align, Color32, FontId, Galley, Key, Layout, Pos2, Rect, ScrollArea, Sense, Stroke, Ui, Vec2,
};
pub use grid_model::GridColumn;
use grid_model::{ColumnVisibility, GridModel, KeyNav, RowFlags, RowTiming};
use i18n_catalog::Catalog;
pub use settings::HiddenTagMarker;
use settings::InterfacePrefs;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::ops::Range;
use std::sync::Arc;
use syntax_highlight::{GridDisplayConfig, TagDisplayMode};
use theme::Palette;
use ui_theme::{one_px_stroke, rgba, snap_px};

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
    text_col: Color32,
    font_bits: u32,
    generation: u64,
    warm: bool,
    cols: [Option<Arc<Galley>>; 12],
}

impl Default for CachedGridRowGalleys {
    fn default() -> Self {
        Self {
            row_idx: usize::MAX,
            meta_rev: 0,
            cps_rev: 0,
            text_rev: 0,
            text_col: Color32::TRANSPARENT,
            font_bits: 0,
            generation: 0,
            warm: false,
            cols: std::array::from_fn(|_| None),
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

/// Action emitted by the subtitle grid (mouse/keyboard selection or context menu).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GridAction {
    SelectionChanged { active: Option<usize> },
    Command(&'static str),
    FoldChanged,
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
    /// Returns `true` if any filter criterion is active.
    #[inline]
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.overlaps_only
            || !self.style.is_empty()
            || !self.actor.is_empty()
            || !self.effect.is_empty()
            || !self.text.is_empty()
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
    /// Empty (`Vec::new()`, 0 heap allocation) for plain lines and karaoke-only lines.
    marker_offsets: Vec<u16>,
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
    text_col: Color32,
    font_bits: u32,
    generation: u64,
    galley: Option<Arc<Galley>>,
}

impl Default for CachedTimeGalley {
    fn default() -> Self {
        Self {
            cs: u32::MAX,
            text_col: Color32::TRANSPARENT,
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
    pending_scroll_offset: Option<f32>,
    last_viewport_h: f32,
    grid_rev: u64,
    cached_rows: Vec<CachedRow>,
    visible_buf: Vec<RowFlags>,
    time_buf_start: String,
    time_buf_end: String,
    num_buf: String,
    old_text_buf: String,
    old_markers_buf: Vec<u16>,
    galley_epoch: ui_theme::GalleyEpoch,
    header_galleys: [Option<CachedHeaderGalley>; 12],
    row_galley_cache: Vec<CachedGridRowGalleys>,
    style_galley_cache: Vec<(String, Color32, u32, u64, Arc<Galley>)>,
    cps_galley_cache: Vec<Option<Arc<Galley>>>,
    cps_galley_key: (Color32, u32, u64),
    time_galley_cache: Vec<CachedTimeGalley>,
    /// Pre-shaped single-char galleys for `'0'..='9'`, `':'`, `'.'` (0 layout calls on jumps!).
    digit_galleys: [Option<(Arc<Galley>, f32)>; 12],
    digit_galleys_key: (u32, u64),
}

impl Default for SubtitleGridState {
    fn default() -> Self {
        let mut model = GridModel::new();
        // Layer, Actor, Effect, L, R, V, CPS on by default; empty/default columns auto-hide
        // (except Actor, which is always shown).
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
            pending_scroll_offset: None,
            last_viewport_h: 240.0,
            grid_rev: 1,
            cached_rows: Vec::new(),
            visible_buf: Vec::with_capacity(128),
            time_buf_start: String::with_capacity(16),
            time_buf_end: String::with_capacity(16),
            num_buf: String::with_capacity(16),
            old_text_buf: String::with_capacity(128),
            old_markers_buf: Vec::with_capacity(16),
            galley_epoch: ui_theme::GalleyEpoch::default(),
            header_galleys: std::array::from_fn(|_| None),
            row_galley_cache: vec![CachedGridRowGalleys::default(); 256],
            style_galley_cache: Vec::with_capacity(16),
            cps_galley_cache: vec![None; 64],
            cps_galley_key: (Color32::TRANSPARENT, 0, 0),
            time_galley_cache: vec![CachedTimeGalley::default(); 256],
            digit_galleys: std::array::from_fn(|_| None),
            digit_galleys_key: (0, 0),
        }
    }
}

impl SubtitleGridState {
    /// Syncs the underlying [`GridModel`] timings and O(1) render cache from `script`.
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
                let mut markers = Vec::new();
                format_grid_row_text(
                    ev.text(),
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
                    cps_exempt: is_cps_exempt_line(is_comment, ev.effect(), ev.text()),
                    layer: ev.layer(),
                    start_cs,
                    end_cs,
                    cps: compute_event_cps(ev),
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
                    marker_offsets: Vec::new(),
                });
            }
        }
        self.model.load_rows(&rows);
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
        if let Some(slot) = self.cached_rows.get_mut(row_idx) {
            let new_cps = compute_text_cps(effective_text, new_start, new_end);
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
            let new_cps_exempt = is_cps_exempt_line(is_comment, ev.effect(), effective_text);
            if !slot.hydrated || slot.cps != new_cps || slot.cps_exempt != new_cps_exempt {
                slot.cps = new_cps;
                slot.cps_exempt = new_cps_exempt;
                slot.cps_rev = rev;
            }
            let was_hydrated = slot.hydrated;
            slot.hydrated = true;
            self.old_text_buf.clear();
            self.old_text_buf.push_str(&slot.display_text);
            self.old_markers_buf.clear();
            self.old_markers_buf.extend_from_slice(&slot.marker_offsets);
            format_grid_row_text(
                effective_text,
                &self.display_cfg,
                self.tag_marker,
                self.hide_karaoke_only_markers,
                &mut slot.display_text,
                &mut slot.marker_offsets,
            );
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

    /// Returns the cached display text for `row`, if present (O(1)).
    /// Returns cached `(is_comment, effect)` for `row` in O(1) when hydrated (avoids script lookups).
    #[inline]
    #[must_use]
    pub fn row_meta_for_spell(&self, row: usize) -> Option<(bool, &str)> {
        self.cached_rows
            .get(row)
            .filter(|r| r.hydrated)
            .map(|r| (r.is_comment, r.effect.as_str()))
    }

    #[must_use]
    pub fn row_display_text(&self, row: usize) -> Option<&str> {
        self.cached_rows.get(row).map(|r| r.display_text.as_str())
    }

    /// Requests scrolling the viewport to the active row on the next frame.
    #[inline]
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
    /// empty/default across the entire file (`Actor` is never auto-hidden).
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
        }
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
            // One marker per override block, never merged across adjacent `{...}{...}` blocks.
            if emit_markers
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

        if seg.is_ascii() && emitted_chars + seg.len() <= max_chars {
            out.push_str(seg);
            emitted_chars += seg.len();
            pos = next_brace;
            continue;
        }

        for ch in seg.chars() {
            if emitted_chars >= max_chars {
                truncated = true;
                break;
            }
            out.push(ch);
            emitted_chars += 1;
        }
        if truncated {
            break;
        }
        pos = next_brace;
    }

    if truncated {
        out.push_str(cfg.ellipsis);
    }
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
            in_tag = true;
            prev_bs = false;
            continue;
        }
        if prev_bs {
            prev_bs = false;
            if matches!(ch, 'N' | 'n' | 'h') {
                continue;
            }
        }
        if ch == '\\' {
            prev_bs = true;
            continue;
        }
        if !ch.is_whitespace() {
            visible_chars += 1;
        }
    }
    (visible_chars.saturating_mul(100) + dur_cs / 2) / dur_cs
}

/// Formats `AssTime` (`H:MM:SS.cc`) into `out` with zero heap allocations.
#[inline]
pub fn format_ass_time_into(t: AssTime, out: &mut String) {
    out.clear();
    let total_cs = t.as_cs();
    let cs = total_cs % 100;
    let secs = total_cs / 100;
    let s = secs % 60;
    let total_m = secs / 60;
    let m = total_m % 60;
    let h = total_m / 60;
    let _ = write!(out, "{h}:{m:02}:{s:02}.{cs:02}");
}

#[inline]
fn is_light_palette(pal: &Palette) -> bool {
    let lum = u16::from(pal.grid_bg.r) + u16::from(pal.grid_bg.g) + u16::from(pal.grid_bg.b);
    lum > 384
}

struct RowH(f32);
impl grid_model::FontMetrics for RowH {
    fn row_height(&self) -> f32 {
        self.0
    }
}

/// Renders the virtualised subtitle grid into `ui`, returning any user-triggered [`GridAction`].
#[allow(clippy::too_many_lines)]
pub fn show_subtitle_grid(
    ui: &mut Ui,
    script: &ScriptFile,
    state: &mut SubtitleGridState,
    video_time_cs: Option<u32>,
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
    let ppp = ui.ctx().pixels_per_point();
    let border_stroke = one_px_stroke(palette.border, ppp);
    // Aegisub 3.5.1 uses ~12 pt proportional UI font with 22 px row height.
    let font_body = FontId::proportional(12.0);
    let use_classic_light = state.classic_light_colors && is_light_palette(palette);

    // 1. Keyboard navigation when grid has focus or no text edit owns focus.
    if !ui.ctx().egui_wants_keyboard_input() && total_rows > 0 {
        let shift = ui.input(|i| i.modifiers.shift);
        let nav = ui.input(|i| {
            if i.modifiers.ctrl || i.modifiers.alt || i.modifiers.command {
                return None;
            }
            if i.key_pressed(Key::ArrowUp) {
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
            }
        });
        if let Some(dir) = nav {
            let row_stride = state.row_height;
            let body_h = (ui.available_height() - state.row_height).max(row_stride);
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let visible_rows = ((body_h / row_stride).floor().max(1.0)) as usize;
            let page = visible_rows.saturating_sub(1).max(1);
            state.model.key_move(dir, shift, page);
            state.scroll_to_active_requested = true;
            action = Some(GridAction::SelectionChanged {
                active: state.model.active_row(),
            });
        }
    }

    // 2. Column header row (light blue in classic Light mode, matching Aegisub).
    let header_h = state.row_height;
    let (header_rect, header_resp) = ui.allocate_exact_size(
        Vec2::new(ui.available_width().max(100.0), header_h),
        Sense::click(),
    );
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

    let ctx = ui.ctx().clone();
    // Cached galleys are only reused while egui has not invalidated its layouts (atlas reset,
    // new fonts / pixels-per-point); see `GalleyEpoch`.
    let generation = state.galley_epoch.sync(&ctx);
    let font_bits = font_body.size.to_bits();
    let mut hx = header_rect.left();
    for &col in &state.column_order {
        if !state.is_column_shown(col) {
            continue;
        }
        let col_idx = SubtitleGridState::column_index(col);
        let col_w = if col == GridColumn::Text {
            (header_rect.right() - hx).max(120.0)
        } else {
            state.column_widths[col_idx]
        };
        let label = catalog
            .get(SubtitleGridState::column_header_key(col))
            .unwrap_or("?");
        let hgalley = match &mut state.header_galleys[col_idx] {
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
        hx += col_w;
        let sx = snap_px(hx, ppp);
        painter.line_segment(
            [
                Pos2::new(sx, header_rect.top()),
                Pos2::new(sx, header_rect.bottom()),
            ],
            border_stroke,
        );
    }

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
    });

    // 3. Virtualised scrollable row area (zero vertical row gap so selection highlight sits tight).
    ui.spacing_mut().item_spacing.y = 0.0;
    let row_height = state.row_height;
    let row_stride = row_height;
    let body_h = ui.available_height().max(row_stride);
    state.last_viewport_h = body_h;
    let mut scroll_area = ScrollArea::vertical()
        .id_salt("hlouis_subtitle_grid_scroll")
        .animated(false)
        .auto_shrink([false, false]);
    if let Some(off) = state.pending_scroll_offset.take() {
        scroll_area = scroll_area.vertical_scroll_offset(off);
        state.scroll_to_active_requested = false;
    } else if state.scroll_to_active_requested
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

    let avail_w = ui.available_width().max(100.0);

    state.model.visible_rows_into(
        ui.available_height().max(row_stride),
        &RowH(row_stride),
        video_time_cs,
        &mut state.visible_buf,
    );
    state.spell.last_visible_range = state
        .visible_buf
        .first()
        .zip(state.visible_buf.last())
        .map_or(0..0, |(f, l)| f.row_index..(l.row_index + 1));

    if state.digit_galleys_key != (font_bits, generation) {
        const CHARS: [&str; 12] = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9", ":", "."];
        ctx.fonts_mut(|f| {
            for (i, ch) in CHARS.iter().enumerate() {
                let g = f.layout_no_wrap((*ch).to_owned(), font_body.clone(), Color32::PLACEHOLDER);
                let adv = g.size().x;
                state.digit_galleys[i] = Some((g, adv));
            }
        });
        state.digit_galleys_key = (font_bits, generation);
    }

    let out_scroll = scroll_area.show_rows(ui, row_height, total_rows, |ui, vis_range| {
        let (shift_down, ctrl_down) =
            ui.input(|i| (i.modifiers.shift, i.modifiers.command || i.modifiers.ctrl));

        let events_sec = script.events_section();
        for vis_idx in vis_range {
            let Some(row_idx) = state.model.logical_row_at_visible(vis_idx) else {
                continue;
            };
            if let Some(slot) = state.cached_rows.get_mut(row_idx)
                && !slot.hydrated
                && let Some(ev) = events_sec.and_then(|s| s.get_event(row_idx))
            {
                slot.hydrated = true;
                slot.is_comment = ev.kind() == EventKind::Comment;
                slot.cps_exempt = is_cps_exempt_line(slot.is_comment, ev.effect(), ev.text());
                slot.layer = ev.layer();
                slot.start_cs = ev.start().as_cs();
                slot.end_cs = ev.end().as_cs();
                slot.cps = compute_event_cps(ev);
                slot.margin_l = ev.margin_l();
                slot.margin_r = ev.margin_r();
                slot.margin_v = ev.margin_v();
                slot.style.clear();
                slot.style.push_str(ev.style());
                slot.actor.clear();
                slot.actor.push_str(ev.name());
                slot.effect.clear();
                slot.effect.push_str(ev.effect());
                format_grid_row_text(
                    ev.text(),
                    &state.display_cfg,
                    state.tag_marker,
                    state.hide_karaoke_only_markers,
                    &mut slot.display_text,
                    &mut slot.marker_offsets,
                );
            }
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

            let row_painter = ui.painter_at(row_rect);
            row_painter.rect_filled(row_rect, 0.0, bg);

            if is_overlap {
                let bar = Rect::from_min_size(row_rect.min, Vec2::new(2.5, row_height));
                row_painter.rect_filled(bar, 0.0, rgba(palette.grid_overlap));
            } else if is_vis_frame {
                let bar = Rect::from_min_size(row_rect.min, Vec2::new(2.5, row_height));
                row_painter.rect_filled(bar, 0.0, rgba(palette.focus_ring));
            }

            let soft_col = rgba(palette.warning);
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

            let mut cx = row_rect.left();
            let cy = row_rect.center().y;
            let non_default_mask = state.non_default_cols;
            let cache_slot = &mut state.row_galley_cache[row_idx & 255];
            let layout_col = Color32::PLACEHOLDER;
            if cache_slot.row_idx != row_idx
                || cache_slot.meta_rev != row.meta_rev
                || cache_slot.text_col != layout_col
                || cache_slot.font_bits != font_bits
                || cache_slot.generation != generation
            {
                cache_slot.row_idx = row_idx;
                cache_slot.meta_rev = row.meta_rev;
                cache_slot.cps_rev = row.cps_rev;
                cache_slot.text_rev = row.text_rev;
                cache_slot.text_col = layout_col;
                cache_slot.font_bits = font_bits;
                cache_slot.generation = generation;
                cache_slot.warm = false;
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
                }
            }
            for &col in &state.column_order {
                if !SubtitleGridState::is_column_visible(&state.model.columns, col)
                    || !SubtitleGridState::is_non_default_col_populated(non_default_mask, col)
                {
                    continue;
                }
                let col_idx = SubtitleGridState::column_index(col);
                let col_w = if col == GridColumn::Text {
                    (row_rect.right() - cx).max(120.0)
                } else {
                    state.column_widths[col_idx]
                };
                let cell_rect = Rect::from_min_size(
                    Pos2::new(cx, row_rect.top()),
                    Vec2::new(col_w, row_height),
                );

                if col == GridColumn::LineNumber {
                    if use_classic_light {
                        let num_bg = if is_active || is_selected {
                            Color32::from_rgb(156, 226, 180)
                        } else {
                            Color32::from_rgb(196, 236, 201)
                        };
                        row_painter.rect_filled(cell_rect, 0.0, num_bg);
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
                        row_painter.add(egui::Shape::convex_polygon(tri, text_col, Stroke::NONE));
                    }
                } else if col == GridColumn::Cps && !row.cps_exempt {
                    let cps = row.cps;
                    if cps >= state.cps_error_threshold {
                        let tint = if use_classic_light {
                            Color32::from_rgb(248, 166, 166)
                        } else {
                            Color32::from_rgba_unmultiplied(215, 55, 55, 110)
                        };
                        row_painter.rect_filled(cell_rect, 0.0, tint);
                    } else if cps >= state.cps_warn_threshold {
                        let tint = if use_classic_light {
                            Color32::from_rgb(255, 214, 214)
                        } else {
                            Color32::from_rgba_unmultiplied(215, 85, 85, 62)
                        };
                        row_painter.rect_filled(cell_rect, 0.0, tint);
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
                    cx += col_w;
                    row_painter.line_segment(
                        [
                            Pos2::new(cx, row_rect.top()),
                            Pos2::new(cx, row_rect.bottom()),
                        ],
                        border_stroke,
                    );
                    continue;
                }

                if !cache_slot.warm
                    && cache_slot.cols[col_idx].is_none()
                    && matches!(
                        col,
                        GridColumn::LineNumber
                            | GridColumn::Layer
                            | GridColumn::Cps
                            | GridColumn::Start
                            | GridColumn::End
                    )
                {
                    let s: &str = match col {
                        GridColumn::LineNumber => {
                            state.num_buf.clear();
                            let _ = write!(state.num_buf, "{}", row_idx + 1);
                            &state.num_buf
                        }
                        GridColumn::Layer => {
                            state.num_buf.clear();
                            let _ = write!(state.num_buf, "{}", row.layer);
                            &state.num_buf
                        }
                        GridColumn::Cps => {
                            state.num_buf.clear();
                            let _ = write!(state.num_buf, "{}", row.cps);
                            &state.num_buf
                        }
                        GridColumn::Start => {
                            format_ass_time_into(
                                AssTime::from_cs(row.start_cs),
                                &mut state.time_buf_start,
                            );
                            &state.time_buf_start
                        }
                        GridColumn::End => {
                            format_ass_time_into(
                                AssTime::from_cs(row.end_cs),
                                &mut state.time_buf_end,
                            );
                            &state.time_buf_end
                        }
                        _ => "",
                    };
                    let mut total_w = 0.0_f32;
                    let mut gh = 12.0_f32;
                    let mut all_ok = true;
                    for &b in s.as_bytes() {
                        let di = match b {
                            b'0'..=b'9' => (b - b'0') as usize,
                            b':' => 10,
                            b'.' => 11,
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
                        for &b in s.as_bytes() {
                            let di = match b {
                                b'0'..=b'9' => (b - b'0') as usize,
                                b':' => 10,
                                _ => 11,
                            };
                            if let Some((ref g, adv)) = state.digit_galleys[di] {
                                row_painter.galley(Pos2::new(dx, dy), Arc::clone(g), text_col);
                                dx += adv;
                            }
                        }
                        cx += col_w;
                        let sx = snap_px(cx, ppp);
                        row_painter.line_segment(
                            [
                                Pos2::new(sx, row_rect.top()),
                                Pos2::new(sx, row_rect.bottom()),
                            ],
                            Stroke::new(1.0 / ppp.max(0.5), rgba(palette.border)),
                        );
                        continue;
                    }
                }

                let cell_galley = if let Some(ref existing) = cache_slot.cols[col_idx] {
                    Arc::clone(existing)
                } else if col == GridColumn::Style {
                    let built = if let Some(entry) = state.style_galley_cache.iter().find(|e| {
                        e.0 == row.style
                            && e.1 == layout_col
                            && e.2 == font_bits
                            && e.3 == generation
                    }) {
                        Arc::clone(&entry.4)
                    } else {
                        let g = ctx.fonts_mut(|f| {
                            f.layout_no_wrap(row.style.clone(), font_body.clone(), layout_col)
                        });
                        if state.style_galley_cache.len() >= 16 {
                            state.style_galley_cache.clear();
                        }
                        state.style_galley_cache.push((
                            row.style.clone(),
                            layout_col,
                            font_bits,
                            generation,
                            Arc::clone(&g),
                        ));
                        g
                    };
                    cache_slot.cols[col_idx] = Some(Arc::clone(&built));
                    built
                } else if col == GridColumn::Cps
                    && (row.cps as usize) < state.cps_galley_cache.len()
                {
                    let cps_key = (layout_col, font_bits, generation);
                    if state.cps_galley_key != cps_key {
                        for s in &mut state.cps_galley_cache {
                            *s = None;
                        }
                        state.cps_galley_key = cps_key;
                    }
                    let idx = row.cps as usize;
                    let built = if let Some(ref g) = state.cps_galley_cache[idx] {
                        Arc::clone(g)
                    } else {
                        state.num_buf.clear();
                        let _ = write!(state.num_buf, "{}", row.cps);
                        let g = ctx.fonts_mut(|f| {
                            f.layout_no_wrap(state.num_buf.clone(), font_body.clone(), layout_col)
                        });
                        state.cps_galley_cache[idx] = Some(Arc::clone(&g));
                        g
                    };
                    cache_slot.cols[col_idx] = Some(Arc::clone(&built));
                    built
                } else if col == GridColumn::Start || col == GridColumn::End {
                    let cs = if col == GridColumn::Start {
                        row.start_cs
                    } else {
                        row.end_cs
                    };
                    let tslot = &mut state.time_galley_cache[(cs as usize) & 255];
                    let built = if tslot.cs == cs
                        && tslot.text_col == layout_col
                        && tslot.font_bits == font_bits
                        && tslot.generation == generation
                        && let Some(ref g) = tslot.galley
                    {
                        Arc::clone(g)
                    } else {
                        format_ass_time_into(AssTime::from_cs(cs), &mut state.time_buf_start);
                        let g = ctx.fonts_mut(|f| {
                            f.layout_no_wrap(
                                state.time_buf_start.clone(),
                                font_body.clone(),
                                layout_col,
                            )
                        });
                        *tslot = CachedTimeGalley {
                            cs,
                            text_col: layout_col,
                            font_bits,
                            generation,
                            galley: Some(Arc::clone(&g)),
                        };
                        g
                    };
                    cache_slot.cols[col_idx] = Some(Arc::clone(&built));
                    built
                } else {
                    let cell_txt: &str = match col {
                        GridColumn::LineNumber => {
                            state.num_buf.clear();
                            let _ = write!(state.num_buf, "{}", row_idx + 1);
                            &state.num_buf
                        }
                        GridColumn::Layer => {
                            state.num_buf.clear();
                            let _ = write!(state.num_buf, "{}", row.layer);
                            &state.num_buf
                        }
                        GridColumn::Start => {
                            format_ass_time_into(
                                AssTime::from_cs(row.start_cs),
                                &mut state.time_buf_start,
                            );
                            &state.time_buf_start
                        }
                        GridColumn::End => {
                            format_ass_time_into(
                                AssTime::from_cs(row.end_cs),
                                &mut state.time_buf_end,
                            );
                            &state.time_buf_end
                        }
                        GridColumn::Cps => {
                            state.num_buf.clear();
                            let _ = write!(state.num_buf, "{}", row.cps);
                            &state.num_buf
                        }
                        GridColumn::Style => &row.style,
                        GridColumn::Actor => &row.actor,
                        GridColumn::Effect => &row.effect,
                        GridColumn::MarginL => {
                            state.num_buf.clear();
                            let _ = write!(state.num_buf, "{}", row.margin_l);
                            &state.num_buf
                        }
                        GridColumn::MarginR => {
                            state.num_buf.clear();
                            let _ = write!(state.num_buf, "{}", row.margin_r);
                            &state.num_buf
                        }
                        GridColumn::MarginV => {
                            state.num_buf.clear();
                            let _ = write!(state.num_buf, "{}", row.margin_v);
                            &state.num_buf
                        }
                        GridColumn::Text => &row.display_text,
                    };
                    let built = if col == GridColumn::Text && !row.marker_offsets.is_empty() {
                        let job = marker_text_job(
                            cell_txt,
                            &row.marker_offsets,
                            marker_advance(font_body.size),
                            &font_body,
                            layout_col,
                        );
                        ctx.fonts_mut(|f| f.layout_job(job))
                    } else {
                        ctx.fonts_mut(|f| {
                            f.layout_no_wrap(cell_txt.to_owned(), font_body.clone(), layout_col)
                        })
                    };
                    cache_slot.cols[col_idx] = Some(Arc::clone(&built));
                    built
                };
                let gsize = cell_galley.size();
                match col {
                    GridColumn::LineNumber | GridColumn::Layer | GridColumn::Cps => {
                        row_painter.galley(
                            Pos2::new(cx + (col_w - gsize.x) * 0.5, cy - gsize.y * 0.5),
                            cell_galley,
                            text_col,
                        );
                    }
                    GridColumn::Text => {
                        let clip_p = row_painter.with_clip_rect(cell_rect);
                        let gx = cx + 4.0;
                        let gy = cy - gsize.y * 0.5;
                        if !row.marker_offsets.is_empty() {
                            let origin = Pos2::new(gx, gy);
                            // Aegisub circle uses ~70% alpha of theme text colour; subtle dot/sun ~45%.
                            let marker_alpha = if state.tag_marker == HiddenTagMarker::AegisubCircle
                            {
                                178
                            } else {
                                115
                            };
                            let marker_col = Color32::from_rgba_unmultiplied(
                                text_col.r(),
                                text_col.g(),
                                text_col.b(),
                                marker_alpha,
                            );
                            let marker_d = marker_diameter(font_body.size);
                            let marker_adv = marker_advance(font_body.size);
                            let text_len = row.display_text.len();
                            let offsets = &row.marker_offsets;
                            let mut i = 0usize;
                            while i < offsets.len() {
                                let off_u16 = offsets[i];
                                let mut run_end = i + 1;
                                while run_end < offsets.len() && offsets[run_end] == off_u16 {
                                    run_end += 1;
                                }
                                let run_len = run_end - i;
                                let off = usize::from(off_u16).min(text_len);
                                let is_tail =
                                    off >= text_len || !row.display_text.is_char_boundary(off);
                                let base_x = if is_tail {
                                    cell_galley.rect.max.x
                                } else {
                                    let ci = row.display_text[..off].chars().count();
                                    cell_galley
                                        .pos_from_cursor(egui::text::CCursor::new(ci))
                                        .min
                                        .x
                                };
                                for k in 0..run_len {
                                    #[allow(clippy::cast_precision_loss)]
                                    let x_rel = if is_tail {
                                        base_x + (k as f32 + 0.5) * marker_adv
                                    } else {
                                        base_x - ((run_len - k) as f32 - 0.5) * marker_adv
                                    };
                                    paint_tag_marker(
                                        &clip_p,
                                        Pos2::new(origin.x + x_rel, cy),
                                        state.tag_marker,
                                        marker_d,
                                        marker_col,
                                    );
                                }
                                i = run_end;
                            }
                        }
                        if state.spell.enabled
                            && let Some(rs) = state.spell.rows.get_mut(&row_idx)
                        {
                            let gptr = std::sync::Arc::as_ptr(&cell_galley) as usize;
                            if rs.galley_ptr != gptr {
                                fill_spell_underlines(
                                    &row.display_text,
                                    &rs.spans,
                                    &cell_galley,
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
                                clip_p.line_segment(
                                    [Pos2::new(gx + x0, uy), Pos2::new(gx + x1, uy)],
                                    stroke,
                                );
                            }
                        }
                        clip_p.galley(Pos2::new(gx, gy), cell_galley, text_col);
                    }
                    GridColumn::Style | GridColumn::Actor | GridColumn::Effect => {
                        row_painter.with_clip_rect(cell_rect).galley(
                            Pos2::new(cx + 4.0, cy - gsize.y * 0.5),
                            cell_galley,
                            text_col,
                        );
                    }
                    GridColumn::Start
                    | GridColumn::End
                    | GridColumn::MarginL
                    | GridColumn::MarginR
                    | GridColumn::MarginV => {
                        row_painter.galley(
                            Pos2::new(cx + 4.0, cy - gsize.y * 0.5),
                            cell_galley,
                            text_col,
                        );
                    }
                }
                cx += col_w;
                let sx = snap_px(cx, ppp);
                row_painter.line_segment(
                    [
                        Pos2::new(sx, row_rect.top()),
                        Pos2::new(sx, row_rect.bottom()),
                    ],
                    Stroke::new(1.0 / ppp.max(0.5), rgba(palette.border)),
                );
            }

            // Crisp 1-px row divider (or Aegisub blue focus frame on active row).
            let ry = snap_px(row_rect.bottom(), ppp);
            row_painter.line_segment(
                [
                    Pos2::new(row_rect.left(), ry),
                    Pos2::new(row_rect.right(), ry),
                ],
                Stroke::new(1.0 / ppp.max(0.5), rgba(palette.border)),
            );
            if is_active {
                row_painter.rect_stroke(
                    row_rect,
                    0.0,
                    Stroke::new(1.0, Color32::from_rgb(51, 130, 224)),
                    egui::StrokeKind::Inside,
                );
            }

            // Click selection (or fold toggle when clicking the left fold marker).
            if resp.clicked() {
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

            // Context menu with all Aegisub grid actions + HLouis submenu.
            // Aegisub 3.5.1: right-clicking any row preserves the current selection untouched.
            let sel_count = state.model.selected_count();
            resp.context_menu(|ui| {
                ui.with_layout(Layout::top_down_justified(Align::LEFT), |ui| {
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
                    if ui.button("Make Times Continuous (Change Start)").clicked() {
                        action = Some(GridAction::Command("time/continuous/start"));
                        ui.close();
                    }
                    if ui.button("Make Times Continuous (Change End)").clicked() {
                        action = Some(GridAction::Command("time/continuous/end"));
                        ui.close();
                    }
                    if ui.button("Snap to Scene").clicked() {
                        action = Some(GridAction::Command("time/snap/scene"));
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
            });
        }
    });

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
            let s = (i as u32) * 100;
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
}
