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

mod a11y;
mod fast_ascii;
mod quick_filter;
mod render;

use ass_core::{AssEvent, AssTime, EventEntry, EventKind, ScriptFile};
use egui::{
    Align, Color32, FontId, Galley, Key, Layout, Popup, PopupAnchor, PopupKind, Pos2, Rect,
    ScrollArea, Sense, SetOpenCommand, Shape, Stroke, Ui, Vec2,
};
use fast_ascii::AsciiGalleyCache;
use grid_model::{ColumnVisibility, GridModel, KeyNav, LineClassIndex, RowTiming};
pub use grid_model::{GridColumn, LineClass, LineFilter, StyleClassOverride};
use i18n_catalog::Catalog;
use quick_filter::FilterNeedle;
pub use render::{show_subtitle_grid, show_subtitle_grid_with_second_sub};
pub use settings::HiddenTagMarker;
use settings::InterfacePrefs;
use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;
use syntax_highlight::{GridDisplayConfig, TagDisplayMode};
use theme::Palette;
use ui_theme::{MenuIcon, one_px_stroke, rgba, snap_px, snap_rect_px};

/// Shared horizontal left padding (px) for all left-aligned column headers and body cells.
pub(crate) const CELL_LEFT_PAD: f32 = 4.0;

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

/// A grid name galley cut to a column width with a trailing "…" (W22 D19).
#[derive(Clone, Debug)]
struct CutGalley {
    /// Full-name galley the cut was made from (also the cache key, by address).
    src: Arc<Galley>,
    /// `f32::to_bits` of the text width the cut fits.
    width_bits: u32,
    cut: Arc<Galley>,
}

/// Deferred clipped cell galley collected during Pass 3 so overflowing cells never split the
/// unclipped frame shape batch mid-loop.
#[derive(Clone)]
struct ClippedCellGalley {
    col_idx: usize,
    tall_clip: Option<Rect>,
    pos: Pos2,
    galley: Arc<Galley>,
    color: Color32,
}

impl std::fmt::Debug for ClippedCellGalley {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClippedCellGalley")
            .field("col_idx", &self.col_idx)
            .field("tall_clip", &self.tall_clip)
            .field("pos", &self.pos)
            .finish_non_exhaustive()
    }
}

/// Header label galley kept across frames; valid only for the [`ui_theme::GalleyEpoch`]
/// generation it was laid out in.
#[derive(Clone)]
struct CachedHeaderGalley {
    locale: i18n_catalog::Locale,
    font_bits: u32,
    color: Color32,
    generation: u64,
    galley: Arc<Galley>,
}

impl std::fmt::Debug for CachedHeaderGalley {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachedHeaderGalley")
            .field("locale", &self.locale)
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
    ready_mask: u16,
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
            ready_mask: 0,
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
    row_meta_rev: u64,
    second_index_rev: u64,
    second_commit_id: u64,
    font_bits: u32,
    generation: u64,
    display_mode: TagDisplayMode,
    tag_marker: HiddenTagMarker,
    hide_karaoke_only: bool,
    max_chars: Option<usize>,
    matched: bool,
    galley: Option<Arc<Galley>>,
    ascii_text: Option<String>,
    marker_offsets: Vec<u16>,
    marker_xs: InlineMarkerXs,
    text_x_offset: f32,
}

impl Default for CachedSecondRowGalley {
    fn default() -> Self {
        Self {
            row_idx: usize::MAX,
            row_meta_rev: 0,
            second_index_rev: 0,
            second_commit_id: 0,
            font_bits: 0,
            generation: 0,
            display_mode: TagDisplayMode::Simplify,
            tag_marker: HiddenTagMarker::AegisubCircle,
            hide_karaoke_only: false,
            max_chars: None,
            matched: false,
            galley: None,
            ascii_text: None,
            marker_offsets: Vec::new(),
            marker_xs: InlineMarkerXs::default(),
            text_x_offset: 0.0,
        }
    }
}

impl CachedSecondRowGalley {
    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn matches_key(
        &self,
        row_idx: usize,
        row: &CachedRow,
        second_sub: &second_sub::SecondSubController,
        font_bits: u32,
        generation: u64,
        display_cfg: &GridDisplayConfig,
        tag_marker: HiddenTagMarker,
        hide_karaoke_only: bool,
    ) -> bool {
        self.row_idx == row_idx
            && self.row_meta_rev == row.meta_rev
            && self.second_index_rev == second_sub.index.revision()
            && self.second_commit_id == second_sub.doc.commit_id()
            && self.font_bits == font_bits
            && self.generation == generation
            && self.display_mode == display_cfg.mode
            && self.tag_marker == tag_marker
            && self.hide_karaoke_only == hide_karaoke_only
            && self.max_chars == display_cfg.max_chars
    }
}

impl std::fmt::Debug for CachedSecondRowGalley {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachedSecondRowGalley")
            .field("row_idx", &self.row_idx)
            .field("row_meta_rev", &self.row_meta_rev)
            .field("second_index_rev", &self.second_index_rev)
            .field("second_commit_id", &self.second_commit_id)
            .field("matched", &self.matched)
            .finish_non_exhaustive()
    }
}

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
    /// Insert a new subtitle line with smart timing immediately after the active/clicked row.
    InsertAfterSmart,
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

#[derive(Debug, Clone)]
struct CachedRow {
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
    style: Arc<str>,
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
    /// Actual visible logical row indices rendered in the last frame (avoids scanning folded or
    /// filtered gaps in `last_visible_range`).
    pub visible_rows: Vec<usize>,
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

#[derive(Clone, Debug)]
struct CachedFoldTriMesh {
    mx_bits: u32,
    my_bits: u32,
    collapsed: bool,
    color: Color32,
    ppp_bits: u32,
    feathering: bool,
    mesh: Arc<egui::Mesh>,
}

/// Host-extensible shortcut labels displayed in the subtitle grid right-click context menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GridContextShortcuts {
    /// Shortcut hint for `Duplicate Lines` (default `"Ctrl+D"`).
    pub duplicate: String,
    /// Shortcut hint for `Split lines before current frame` (default `""` to avoid `Ctrl+D` collision).
    pub split_before: String,
    /// Shortcut hint for `Split lines after current frame` (default `""`).
    pub split_after: String,
    /// Shortcut hint for `Cut Lines` (default `"Ctrl+X"`).
    pub cut: String,
    /// Shortcut hint for `Copy Lines` (default `"Ctrl+C"`).
    pub copy: String,
    /// Shortcut hint for `Paste Lines` (default `"Ctrl+V"`).
    pub paste: String,
    /// Shortcut hint for `Paste Lines Over...` (default `"Ctrl+Shift+V"`).
    pub paste_over: String,
    /// Shortcut hint for `Delete Lines` (default `"Ctrl+Delete"`).
    pub delete: String,
}

impl Default for GridContextShortcuts {
    fn default() -> Self {
        Self {
            duplicate: "Ctrl+D".to_owned(),
            split_before: String::new(),
            split_after: String::new(),
            cut: "Ctrl+X".to_owned(),
            copy: "Ctrl+C".to_owned(),
            paste: "Ctrl+V".to_owned(),
            paste_over: "Ctrl+Shift+V".to_owned(),
            delete: "Ctrl+Delete".to_owned(),
        }
    }
}

/// Persistent UI state + reusable scratch buffers for the virtualised subtitle grid.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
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
    /// When `true` (default), highlight rows visible at the current video frame.
    /// Returns `true` when a CPS calculation should ignore whitespace (`\h`, spaces, tabs).
    pub cps_ignore_whitespace: bool,
    /// Returns `true` when a CPS calculation should ignore punctuation.
    pub cps_ignore_punctuation: bool,
    pub highlight_visible_subtitles: bool,
    /// When `true` (default), offer `"Insert (smart timing)"` in the grid context menu.
    pub smart_timing_enabled: bool,
    /// Set to `true` when the user toggles a column checkbox in the grid header context menu.
    pub col_visibility_changed_by_user: bool,
    /// Bitmask of auto-hideable optional columns (`Layer`, `Effect`, `MarginL`, `MarginR`,
    /// `MarginV`, `Actor`) explicitly shown by the user so they stay visible even when empty/zero.
    user_col_overrides: u8,
    last_auto_row_height: f32,
    last_grid_font_size: f32,
    drag_select_anchor_row: Option<usize>,
    row_dividers_scratch: Vec<f32>,
    grid_font_family: egui::FontFamily,
    custom_font_avail_cache: Option<(u64, bool)>,
    /// When `true` and the active palette is light, apply classic Aegisub 3.2.2 grid colours
    /// (light-blue header, light-green `#` column, white rows, Aegisub blue selection).
    pub classic_light_colors: bool,
    /// Optional theme/user override for the grid column header fill.
    pub header_bg_override: Option<Color32>,
    /// Optional theme/user override for the `#` line-number column fill.
    pub line_num_bg_override: Option<Color32>,
    /// Fixed inner width of the right-click context menu (`W18-UI-13`), fed from `File` menu width.
    pub context_menu_inner_w: f32,
    /// Shared [`ui_theme::MenuIcon`] texture atlas handle (`W18-UI-13`).
    pub menu_icon_atlas: Option<egui::TextureId>,
    /// Whether a video is currently open (gates frame split items in context menu).
    pub has_video: bool,
    /// Whether audio is currently open (gates `Create audio clip` in context menu).
    pub has_audio: bool,
    /// Whether the grid is targeting `SecondSub` (gates main-only context commands).
    pub is_second_sub: bool,
    /// Optional host-supplied clipboard availability (`None` defaults to enabled for standalone callers).
    pub has_clipboard: Option<bool>,
    /// Shortcut labels rendered on right-click context menu rows (host-customizable).
    pub ctx_shortcuts: GridContextShortcuts,
    /// Synchronized horizontal scroll offset (logical px) shared between header and body rows.
    pub scroll_x: f32,
    /// Spell-check underlines (byte ranges relative to each row's display text).
    pub spell: GridSpell,
    pub filter: GridFilter,
    /// Timing revision represented by the Quick Filter mask when filtering by overlaps.
    filter_timing_rev: u64,
    /// Bitmask of optional columns that contain at least one non-default value across the script
    /// (bit 0 = Layer, 1 = Effect, 2 = `MarginL`, 3 = `MarginR`, 4 = `MarginV`, 5 = Actor).
    non_default_cols: u8,
    /// Per-column row counts matching the 6 optional bits in `non_default_cols`, enabling O(1)
    /// auto-hide updates on `sync_row_inner` without rescanning the entire script.
    non_default_counts: [u32; 6],
    /// Compact 1-byte-per-row snapshot of `event_non_default_bits` for delta tracking.
    row_non_default_bits: Vec<u8>,
    grid_rev: u64,
    comment_rows: u32,
    /// Sparse index table (`u32::MAX` = unhydrated) into `hydrated_rows`: 0.8 MB for 200k rows
    /// instead of 38 MB of unhydrated `CachedRow` structs.
    row_cache_idx: Vec<u32>,
    hydrated_rows: Vec<CachedRow>,
    hydrated_indices: Vec<u32>,
    timing_scratch: Vec<RowTiming>,
    style_interner: Vec<Arc<str>>,
    old_text_buf: String,
    old_markers_buf: InlineMarkers,
    /// Reusable buffer for non-ASCII case folding during `apply_quick_filter` (0 per-row allocs).
    filter_scratch: String,
    context_menu_row: Option<usize>,
    /// Pointer position when the right-click context menu opened (`W18-UI-21`), used to vertically
    /// center the popup around the cursor instead of placing `Delete Lines` under the pointer.
    context_menu_anchor_pos: Option<Pos2>,
    /// Column index (`0..12` into `column_widths`) currently being drag-resized in the header.
    resizing_col: Option<usize>,
    galley_epoch: ui_theme::GalleyEpoch,
    header_galleys: [Option<CachedHeaderGalley>; 12],
    row_galley_cache: Vec<CachedGridRowGalleys>,
    style_galley_cache: Vec<(Arc<str>, u32, u64, Arc<Galley>)>,
    /// W22 D19: Style / Actor / Effect names cut to their column with a trailing "…", keyed by
    /// the full-name galley (kept alive here, so its address stays unique) and the width.
    cut_galley_cache: Vec<CutGalley>,
    /// Galley epoch of `cut_galley_cache`; cleared whenever the font atlas / DPI changes.
    cut_galley_gen: u64,
    /// Pre-shaped single-char galleys for printable ASCII `0x20..=0x7E` (0 layout calls on jumps!).
    ascii_galleys: AsciiGalleyCache,
    /// Previous frame's first visible row index (`usize::MAX` before first frame).
    last_vis_start: usize,
    /// Reusable shape batch buffer flushed once per frame via `Painter::extend` (1 lock vs 1000+).
    paint_scratch: Vec<Shape>,
    /// Reusable batch buffer for overflowing `Text` cells clipped once across the whole `Text` column.
    overflow_text_shapes: Vec<Shape>,
    /// Reusable buffer for overflowing non-`Text` (or vertically tall) cells flushed after `paint_scratch`.
    clipped_cells_scratch: Vec<ClippedCellGalley>,
    second_header_galley: Option<CachedHeaderGalley>,
    second_row_galley_cache: Vec<CachedSecondRowGalley>,
    second_unmatched_galley: Option<(u32, u64, Arc<Galley>)>,
    second_fmt_buf: String,
    second_marker_offsets: Vec<u16>,
    /// Cached merged, sorted `(start_cs, end_cs)` ranges of selected non-comment rows (`N08`).
    sel_collide_ranges: Vec<(u32, u32)>,
    /// Cached tessellated fold-header triangle meshes (`N08`).
    fold_tri_cache: Vec<CachedFoldTriMesh>,
    /// Cache key `(selection_rev, timing_rev)` from `GridModel` (`N08`).
    sel_collide_key: Option<(u64, u64)>,
}

impl Default for SubtitleGridState {
    #[allow(clippy::too_many_lines)]
    fn default() -> Self {
        let mut model = GridModel::new();
        // Layer, Actor, Effect, L, R, V, CPS on by default; Layer/Actor auto-hide when empty/zero,
        // while Effect, L, R, V remain visible by default and hide only when unchecked.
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
                38.0,  // LineNumber
                42.0,  // Layer (hidden by default)
                74.0,  // Start
                74.0,  // End
                38.0,  // Cps
                78.66, // Style (-5% from 82.8)
                78.66, // Actor (auto-hidden when empty)
                78.66, // Effect (shown by default)
                42.0,  // MarginL (shown by default)
                42.0,  // MarginR (shown by default)
                42.0,  // MarginV (shown by default)
                480.0, // Text (fills remaining)
            ],
            cps_warn_threshold: 16,
            cps_error_threshold: 25,
            scroll_to_active_requested: false,
            cps_ignore_whitespace: true,
            cps_ignore_punctuation: true,
            highlight_visible_subtitles: true,
            smart_timing_enabled: true,
            col_visibility_changed_by_user: false,
            user_col_overrides: 0,
            last_auto_row_height: 20.85,
            last_grid_font_size: 12.0,
            drag_select_anchor_row: None,
            row_dividers_scratch: Vec::with_capacity(64),
            grid_font_family: egui::FontFamily::Name(Arc::from(ui_theme::GRID_FONT_FAMILY_NAME)),
            custom_font_avail_cache: None,
            classic_light_colors: true,
            header_bg_override: None,
            line_num_bg_override: None,
            context_menu_inner_w: 250.0,
            menu_icon_atlas: None,
            has_video: false,
            has_audio: false,
            is_second_sub: false,
            has_clipboard: None,
            ctx_shortcuts: GridContextShortcuts::default(),
            scroll_x: 0.0,
            filter: GridFilter::default(),
            spell: GridSpell {
                enabled: true,
                ..GridSpell::default()
            },
            non_default_cols: 0,
            non_default_counts: [0; 6],
            row_non_default_bits: Vec::new(),
            grid_rev: 1,
            comment_rows: 0,
            row_cache_idx: Vec::new(),
            hydrated_rows: Vec::new(),
            hydrated_indices: Vec::with_capacity(64),
            timing_scratch: Vec::new(),
            style_interner: Vec::with_capacity(16),
            old_text_buf: String::with_capacity(128),
            old_markers_buf: InlineMarkers::default(),
            filter_timing_rev: 0,
            filter_scratch: String::with_capacity(128),
            context_menu_row: None,
            context_menu_anchor_pos: None,
            resizing_col: None,
            galley_epoch: ui_theme::GalleyEpoch::default(),
            header_galleys: std::array::from_fn(|_| None),
            row_galley_cache: vec![CachedGridRowGalleys::default(); 256],
            style_galley_cache: Vec::with_capacity(64),
            cut_galley_cache: Vec::with_capacity(64),
            cut_galley_gen: 0,
            ascii_galleys: AsciiGalleyCache::default(),
            last_vis_start: usize::MAX,
            paint_scratch: Vec::with_capacity(2048),
            overflow_text_shapes: Vec::new(),
            clipped_cells_scratch: Vec::new(),
            second_header_galley: None,
            second_row_galley_cache: Vec::new(),
            second_unmatched_galley: None,
            second_fmt_buf: String::new(),
            second_marker_offsets: Vec::new(),
            sel_collide_ranges: Vec::new(),
            fold_tri_cache: Vec::new(),
            sel_collide_key: None,
        }
    }
}
impl SubtitleGridState {
    #[inline]
    fn intern_style(interner: &mut Vec<Arc<str>>, s: &str) -> Arc<str> {
        if let Some(existing) = interner.iter().find(|e| e.as_ref() == s) {
            return Arc::clone(existing);
        }
        let arc: Arc<str> = Arc::from(s);
        if interner.len() < 64 {
            interner.push(Arc::clone(&arc));
        }
        arc
    }

    #[inline]
    fn cached_row(&self, row_idx: usize) -> Option<&CachedRow> {
        let slot = *self.row_cache_idx.get(row_idx)?;
        if slot == u32::MAX {
            None
        } else {
            self.hydrated_rows.get(slot as usize)
        }
    }

    fn hydrate_row_from_event(&mut self, row_idx: usize, ev: &AssEvent, rev: u64) {
        self.hydrate_row_with_text(row_idx, ev, ev.text(), rev);
    }

    fn hydrate_row_with_text(
        &mut self,
        row_idx: usize,
        ev: &AssEvent,
        effective_text: &str,
        rev: u64,
    ) {
        if row_idx >= self.row_cache_idx.len() || self.row_cache_idx[row_idx] != u32::MAX {
            return;
        }
        let is_comment = ev.kind() == EventKind::Comment;
        let start_cs = ev.start().as_cs();
        let end_cs = ev.end().as_cs();
        let mut display_text = String::new();
        let mut markers = InlineMarkers::default();
        let (cps, cps_exempt) = hydrate_row_text_with_options(
            effective_text,
            is_comment,
            ev.effect(),
            start_cs,
            end_cs,
            &self.display_cfg,
            self.tag_marker,
            self.hide_karaoke_only_markers,
            self.cps_ignore_whitespace,
            self.cps_ignore_punctuation,
            &mut display_text,
            &mut markers,
        );
        let style = Self::intern_style(&mut self.style_interner, ev.style());
        if let Ok(slot_u32) = u32::try_from(self.hydrated_rows.len())
            && slot_u32 != u32::MAX
            && let Ok(row_u32) = u32::try_from(row_idx)
        {
            self.hydrated_rows.push(CachedRow {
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
                style,
                actor: ev.name().to_owned(),
                effect: ev.effect().to_owned(),
                display_text,
                marker_offsets: markers,
            });
            self.hydrated_indices.push(row_u32);
            self.row_cache_idx[row_idx] = slot_u32;
        }
    }

    /// Returns `true` if the most recently synced script contained at least one `Comment` event
    /// (used to skip O(N) fold extraction on dialogue-only scripts).
    #[inline]
    #[must_use]
    pub const fn has_any_comment(&self) -> bool {
        self.comment_rows != 0
    }

    /// Syncs the underlying [`GridModel`] timings and O(1) render cache from `script`,
    /// preserving any active quick-filter mask.
    pub fn sync_from_script(&mut self, script: &ScriptFile) {
        self.sync_from_script_inner(script, true);
    }

    /// Fast first-screen sync for large scripts (`>= 2,000` lines): populates row count,
    /// timings/overlaps, non-default column bits, and hydrates the first 64 rows, while deferring
    /// the full `LineClassIndex::from_script` scan until [`Self::finish_deferred_line_class`] runs
    /// after the first frame paints.
    ///
    /// Returns `true` if `LineClassIndex` was deferred and must be completed later.
    pub fn sync_from_script_first_screen(&mut self, script: &ScriptFile) -> bool {
        let count = script
            .events_section()
            .map_or(0, ass_core::EventsSection::event_count);
        if count < 2_000 || self.filter.is_active() {
            self.sync_from_script_inner(script, true);
            return false;
        }
        self.sync_from_script_inner(script, false);
        true
    }

    /// Completes the deferred `LineClassIndex` build after the first screen has been painted.
    pub fn finish_deferred_line_class(&mut self, script: &ScriptFile) {
        self.model
            .set_line_class(LineClassIndex::from_script(script));
    }

    /// Rebuilds [`LineClassIndex`] from `script` if edits or deferred loads marked it dirty.
    pub fn ensure_line_class_fresh(&mut self, script: &ScriptFile) {
        if self.model.is_line_class_dirty()
            || self.model.line_class_index().len() != self.model.row_count()
        {
            self.model
                .set_line_class(LineClassIndex::from_script(script));
        }
    }

    /// Switches the grid's active [`LineFilter`], lazily rebuilding a stale `LineClassIndex`
    /// before filtering `Dialogue` / `Karaoke`.
    pub fn set_line_filter(&mut self, filter: LineFilter, script: &ScriptFile) {
        if filter != LineFilter::All {
            self.ensure_line_class_fresh(script);
        }
        self.model.set_line_filter(filter);
    }

    fn sync_from_script_inner(&mut self, script: &ScriptFile, build_line_class: bool) {
        self.grid_rev = self.grid_rev.wrapping_add(1);
        let rev = self.grid_rev;
        let events_sec = script.events_section();
        let count = events_sec.map_or(0, ass_core::EventsSection::event_count);
        let mut rows = std::mem::take(&mut self.timing_scratch);
        rows.clear();
        rows.reserve(count);
        if self.row_cache_idx.len() == count {
            for &row_idx in &self.hydrated_indices {
                if let Some(slot) = self.row_cache_idx.get_mut(row_idx as usize) {
                    *slot = u32::MAX;
                }
            }
        } else {
            self.row_cache_idx.clear();
            self.row_cache_idx.resize(count, u32::MAX);
        }
        self.hydrated_rows.clear();
        self.hydrated_indices.clear();
        self.hydrated_rows.reserve(count.min(64));
        self.row_non_default_bits.clear();
        self.row_non_default_bits.reserve(count);
        let mut counts = [0u32; 6];
        let mut non_default_cols = 0u8;
        let mut comment_rows = 0u32;
        self.last_vis_start = usize::MAX;
        if let Some(sec) = events_sec {
            let entries = sec.entries();
            if entries.len() == count {
                for entry in entries {
                    if let EventEntry::Event(ev) = entry {
                        let bits = Self::event_non_default_bits(ev);
                        self.row_non_default_bits.push(bits);
                        if bits != 0 {
                            non_default_cols |= bits;
                            for (bit, slot) in counts.iter_mut().enumerate() {
                                *slot += u32::from((bits >> bit) & 1);
                            }
                        }
                        let is_comment = ev.kind() == EventKind::Comment;
                        comment_rows += u32::from(is_comment);
                        rows.push(RowTiming {
                            start_cs: ev.start().as_cs(),
                            end_cs: ev.end().as_cs(),
                            is_comment,
                        });
                    }
                }
                for (idx, entry) in entries.iter().take(64).enumerate() {
                    if let EventEntry::Event(ev) = entry {
                        self.hydrate_row_with_text(idx, ev, ev.text(), rev);
                    }
                }
            } else {
                for (idx, ev) in sec.events().enumerate() {
                    let bits = Self::event_non_default_bits(ev);
                    self.row_non_default_bits.push(bits);
                    if bits != 0 {
                        non_default_cols |= bits;
                        for (bit, slot) in counts.iter_mut().enumerate() {
                            *slot += u32::from((bits >> bit) & 1);
                        }
                    }
                    let is_comment = ev.kind() == EventKind::Comment;
                    comment_rows += u32::from(is_comment);
                    rows.push(RowTiming {
                        start_cs: ev.start().as_cs(),
                        end_cs: ev.end().as_cs(),
                        is_comment,
                    });
                    if idx < 64 {
                        self.hydrate_row_with_text(idx, ev, ev.text(), rev);
                    }
                }
            }
        }
        self.non_default_counts = counts;
        self.non_default_cols = non_default_cols;
        self.comment_rows = comment_rows;
        if build_line_class {
            self.model
                .load_rows_with_class(&rows, LineClassIndex::from_script(script));
        } else {
            self.model.load_rows(&rows);
        }
        self.timing_scratch = rows;
        if self.filter.is_active() {
            self.apply_quick_filter(script);
        }
        self.spell.all_dirty = true;
        self.spell.clear();
        self.spell.dirty_rows.clear();
    }

    #[inline]
    fn refresh_hydrated_row_timing(&mut self, idx: usize, ev: &AssEvent, rev: u64) -> bool {
        let Some(&slot_u32) = self.row_cache_idx.get(idx) else {
            return false;
        };
        if slot_u32 == u32::MAX {
            return false;
        }
        let is_comment = ev.kind() == EventKind::Comment;
        let start_cs = ev.start().as_cs();
        let end_cs = ev.end().as_cs();
        let mut comment_changed = false;
        if let Some(slot) = self.hydrated_rows.get_mut(slot_u32 as usize)
            && (slot.start_cs != start_cs || slot.end_cs != end_cs || slot.is_comment != is_comment)
        {
            comment_changed = slot.is_comment != is_comment;
            let dur_changed =
                slot.end_cs.saturating_sub(slot.start_cs) != end_cs.saturating_sub(start_cs);
            slot.start_cs = start_cs;
            slot.end_cs = end_cs;
            slot.is_comment = is_comment;
            slot.meta_rev = rev;
            if (dur_changed && !slot.cps_exempt) || comment_changed {
                let (new_cps, new_cps_exempt) = hydrate_row_text_with_options(
                    ev.text(),
                    is_comment,
                    ev.effect(),
                    start_cs,
                    end_cs,
                    &self.display_cfg,
                    self.tag_marker,
                    self.hide_karaoke_only_markers,
                    self.cps_ignore_whitespace,
                    self.cps_ignore_punctuation,
                    &mut self.old_text_buf,
                    &mut self.old_markers_buf,
                );
                slot.cps = new_cps;
                slot.cps_exempt = new_cps_exempt;
                slot.cps_rev = rev;
            }
        }
        comment_changed
    }

    /// Fast sync path for timing-only commits (`CommitType::TIMES`, e.g. Shift Times / TPP):
    /// updates `OverlapIndex` in place without rebuilding `LineClassIndex`, selection, folds,
    /// or spellcheck state, and refreshes only already-hydrated rows.
    pub fn sync_times_from_script(&mut self, script: &ScriptFile) {
        let Some(sec) = script.events_section() else {
            if self.model.row_count() != 0 {
                self.sync_from_script(script);
            }
            return;
        };
        let count = sec.event_count();
        if count != self.model.row_count() || count != self.row_cache_idx.len() {
            self.sync_from_script(script);
            return;
        }
        self.grid_rev = self.grid_rev.wrapping_add(1);
        let rev = self.grid_rev;
        let mut rows = std::mem::take(&mut self.timing_scratch);
        rows.clear();
        rows.reserve(count);
        let mut comment_rows = 0u32;
        let entries = sec.entries();
        if entries.len() == count {
            for entry in entries {
                if let EventEntry::Event(ev) = entry {
                    let is_comment = ev.kind() == EventKind::Comment;
                    comment_rows += u32::from(is_comment);
                    rows.push(RowTiming {
                        start_cs: ev.start().as_cs(),
                        end_cs: ev.end().as_cs(),
                        is_comment,
                    });
                }
            }
            for hi in 0..self.hydrated_indices.len() {
                let idx = self.hydrated_indices[hi] as usize;
                if let Some(EventEntry::Event(ev)) = entries.get(idx)
                    && self.refresh_hydrated_row_timing(idx, ev, rev)
                {
                    self.invalidate_row_spell(idx);
                }
            }
        } else {
            for ev in sec.events() {
                let is_comment = ev.kind() == EventKind::Comment;
                comment_rows += u32::from(is_comment);
                rows.push(RowTiming {
                    start_cs: ev.start().as_cs(),
                    end_cs: ev.end().as_cs(),
                    is_comment,
                });
            }
            for hi in 0..self.hydrated_indices.len() {
                let idx = self.hydrated_indices[hi] as usize;
                if let Some(ev) = sec.get_event(idx)
                    && self.refresh_hydrated_row_timing(idx, ev, rev)
                {
                    self.invalidate_row_spell(idx);
                }
            }
        }
        self.comment_rows = comment_rows;
        self.model.update_timings_only(&rows);
        self.timing_scratch = rows;
        self.model.mark_line_class_dirty();
        if self.model.line_filter() != LineFilter::All {
            self.ensure_line_class_fresh(script);
        }
        if self.filter.overlaps_only {
            self.apply_quick_filter(script);
        }
    }

    /// Fast sync path for text-only commits (`CommitType::TEXT`, e.g. Replace All):
    /// preserves `RowTiming` and `OverlapIndex`, lazily invalidates hydrated row text caches,
    /// and only rebuilds `LineClassIndex` when a line filter is active.
    pub fn sync_text_from_script(&mut self, script: &ScriptFile) {
        let count = script
            .events_section()
            .map_or(0, ass_core::EventsSection::event_count);
        if count != self.model.row_count() || count != self.row_cache_idx.len() {
            self.sync_from_script(script);
            return;
        }
        self.grid_rev = self.grid_rev.wrapping_add(1);
        for &row_idx in &self.hydrated_indices {
            if let Some(slot) = self.row_cache_idx.get_mut(row_idx as usize) {
                *slot = u32::MAX;
            }
        }
        self.hydrated_indices.clear();
        self.hydrated_rows.clear();
        if self.model.line_filter() == LineFilter::All {
            self.model.mark_line_class_dirty();
        } else {
            self.model
                .set_line_class(LineClassIndex::from_script(script));
        }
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

    /// Updates a single edited row's text-only cells in O(1) without rebuilding `OverlapIndex`
    /// timings (`amend_text` keystroke hot path).
    pub fn sync_row_text_only(&mut self, row_idx: usize, ev: &AssEvent, effective_text: &str) {
        self.sync_row_inner(row_idx, ev, effective_text, false);
    }

    /// Updates a single edited row in O(1) using `effective_text` without cloning `AssEvent`.
    pub fn sync_row_with_text(&mut self, row_idx: usize, ev: &AssEvent, effective_text: &str) {
        self.sync_row_inner(row_idx, ev, effective_text, true);
    }

    fn update_row_non_default_cols(&mut self, row_idx: usize, ev: &AssEvent) {
        let new_bits = Self::event_non_default_bits(ev);
        let Some(old_slot) = self.row_non_default_bits.get_mut(row_idx) else {
            self.non_default_cols |= new_bits;
            return;
        };
        let old_bits = *old_slot;
        if old_bits == new_bits {
            return;
        }
        *old_slot = new_bits;
        let added = new_bits & !old_bits;
        let removed = old_bits & !new_bits;
        let mut mask = 0u8;
        for (bit, count) in self.non_default_counts.iter_mut().enumerate() {
            let bit_mask = 1u8 << bit;
            if added & bit_mask != 0 {
                *count = count.saturating_add(1);
            } else if removed & bit_mask != 0 {
                *count = count.saturating_sub(1);
            }
            if *count > 0 {
                mask |= bit_mask;
            }
        }
        self.non_default_cols = mask;
    }

    fn invalidate_row_spell(&mut self, row_idx: usize) {
        self.spell.rows.remove(&row_idx);
        if self.spell.all_dirty {
            return;
        }
        if self.spell.dirty_rows.len() >= 128 {
            self.spell.dirty_rows.clear();
            self.spell.all_dirty = true;
            return;
        }
        if !self.spell.dirty_rows.contains(&row_idx) {
            self.spell.dirty_rows.push(row_idx);
        }
    }

    fn sync_hydrated_row_meta(
        style_interner: &mut Vec<Arc<str>>,
        slot: &mut CachedRow,
        ev: &AssEvent,
        is_comment: bool,
        new_start: u32,
        new_end: u32,
        rev: u64,
    ) -> (bool, bool) {
        let comment_changed = slot.is_comment != is_comment;
        let effect_changed = slot.effect != ev.effect();
        let meta_changed = comment_changed
            || slot.layer != ev.layer()
            || slot.start_cs != new_start
            || slot.end_cs != new_end
            || slot.margin_l != ev.margin_l()
            || slot.margin_r != ev.margin_r()
            || slot.margin_v != ev.margin_v()
            || slot.style.as_ref() != ev.style()
            || slot.actor != ev.name()
            || effect_changed;
        if meta_changed {
            slot.meta_rev = rev;
            slot.is_comment = is_comment;
            slot.layer = ev.layer();
            slot.start_cs = new_start;
            slot.end_cs = new_end;
            slot.margin_l = ev.margin_l();
            slot.margin_r = ev.margin_r();
            slot.margin_v = ev.margin_v();
            if slot.style.as_ref() != ev.style() {
                slot.style = Self::intern_style(style_interner, ev.style());
            }
            slot.actor.clear();
            slot.actor.push_str(ev.name());
            slot.effect.clear();
            slot.effect.push_str(ev.effect());
        }
        (comment_changed, effect_changed)
    }

    fn sync_row_inner(
        &mut self,
        row_idx: usize,
        ev: &AssEvent,
        effective_text: &str,
        update_timing_and_meta: bool,
    ) {
        self.grid_rev = self.grid_rev.wrapping_add(1);
        if update_timing_and_meta {
            self.update_row_non_default_cols(row_idx, ev);
        }
        let rev = self.grid_rev;
        let is_comment = ev.kind() == EventKind::Comment;
        let new_start = ev.start().as_cs();
        let new_end = ev.end().as_cs();
        if update_timing_and_meta {
            let was_timing = self.model.row_timing(row_idx);
            let new_timing = RowTiming {
                start_cs: new_start,
                end_cs: new_end,
                is_comment,
            };
            if was_timing != new_timing {
                if was_timing.is_comment != is_comment {
                    if is_comment {
                        self.comment_rows = self.comment_rows.saturating_add(1);
                    } else {
                        self.comment_rows = self.comment_rows.saturating_sub(1);
                    }
                }
                self.model.update_row_timing(row_idx, new_timing);
            }
        }
        let new_times = update_timing_and_meta.then_some((new_start, new_end));
        let _ = self.model.update_row_class_fields_with_times(
            row_idx,
            ev.style(),
            ev.effect(),
            effective_text,
            new_times,
        );
        let Some(&slot_u32) = self.row_cache_idx.get(row_idx) else {
            return;
        };
        if slot_u32 == u32::MAX {
            self.invalidate_row_spell(row_idx);
            return;
        }
        if let Some(slot) = self.hydrated_rows.get_mut(slot_u32 as usize) {
            let (comment_changed, effect_changed) = if update_timing_and_meta {
                Self::sync_hydrated_row_meta(
                    &mut self.style_interner,
                    slot,
                    ev,
                    is_comment,
                    new_start,
                    new_end,
                    rev,
                )
            } else {
                (false, false)
            };
            self.old_text_buf.clear();
            self.old_text_buf.push_str(&slot.display_text);
            self.old_markers_buf.copy_from(&slot.marker_offsets);
            let (new_cps, new_cps_exempt) = hydrate_row_text_with_options(
                effective_text,
                is_comment,
                ev.effect(),
                new_start,
                new_end,
                &self.display_cfg,
                self.tag_marker,
                self.hide_karaoke_only_markers,
                self.cps_ignore_whitespace,
                self.cps_ignore_punctuation,
                &mut slot.display_text,
                &mut slot.marker_offsets,
            );
            if slot.cps != new_cps || slot.cps_exempt != new_cps_exempt {
                slot.cps = new_cps;
                slot.cps_exempt = new_cps_exempt;
                slot.cps_rev = rev;
            }
            let text_changed = self.old_text_buf != slot.display_text
                || self.old_markers_buf != slot.marker_offsets;
            if text_changed {
                slot.text_rev = rev;
            }
            // Offsets/eligibility can change when visible text, override tags, Comment flag, or
            // Effect change: invalidate spell for this row in all such cases.
            if text_changed || comment_changed || effect_changed {
                self.invalidate_row_spell(row_idx);
            }
        }
    }

    /// Invalidates hydrated row display text, CPS, and cached cell galleys after a display-mode
    /// or CPS option change without rebuilding `OverlapIndex`, `LineClassIndex`, or resetting
    /// row selection.
    pub fn invalidate_tag_display_mode(&mut self) {
        self.grid_rev = self.grid_rev.wrapping_add(1);
        for &row_idx in &self.hydrated_indices {
            if let Some(slot) = self.row_cache_idx.get_mut(row_idx as usize) {
                *slot = u32::MAX;
            }
        }
        self.hydrated_indices.clear();
        self.hydrated_rows.clear();
        self.spell.all_dirty = true;
        self.spell.clear();
        self.spell.dirty_rows.clear();
    }

    /// Applies grid override-marker & CPS settings from [`InterfacePrefs`], invalidating hydrated
    /// rows without full script re-sync when any setting actually changed.
    pub fn apply_interface_prefs(&mut self, prefs: &InterfacePrefs, script: &ScriptFile) {
        let mode = match prefs.hide_overrides_mode {
            0 => TagDisplayMode::Show,
            2 => TagDisplayMode::Hide,
            _ => TagDisplayMode::Simplify,
        };
        if self.display_cfg.mode != mode
            || self.tag_marker != prefs.hidden_tag_marker
            || self.hide_karaoke_only_markers != prefs.hide_karaoke_only_markers
            || self.cps_ignore_whitespace != prefs.ignore_whitespace
            || self.cps_ignore_punctuation != prefs.ignore_punctuation
        {
            self.display_cfg.mode = mode;
            self.tag_marker = prefs.hidden_tag_marker;
            self.hide_karaoke_only_markers = prefs.hide_karaoke_only_markers;
            self.cps_ignore_whitespace = prefs.ignore_whitespace;
            self.cps_ignore_punctuation = prefs.ignore_punctuation;
            let count = script
                .events_section()
                .map_or(0, ass_core::EventsSection::event_count);
            if count != self.model.row_count() || count != self.row_cache_idx.len() {
                let prev_active = self.model.active_row();
                let prev_sel = self.model.selected_indices();
                self.sync_from_script(script);
                self.model.set_selection(prev_active, &prev_sel);
            } else {
                self.invalidate_tag_display_mode();
            }
        }
    }

    /// Returns cached `(is_comment, effect)` for `row` in O(1) when hydrated (avoids script lookups).
    #[inline]
    #[must_use]
    pub fn row_meta_for_spell(&self, row: usize) -> Option<(bool, &str)> {
        self.cached_row(row)
            .map(|r| (r.is_comment, r.effect.as_str()))
    }

    /// Returns the cached display text for `row` in O(1) when hydrated.
    #[inline]
    #[must_use]
    pub fn row_display_text(&self, row: usize) -> Option<&str> {
        self.cached_row(row).map(|r| r.display_text.as_str())
    }

    /// Recomputes the quick-filter visibility mask against `script` in O(N) with zero per-row
    /// allocations on ASCII queries using Boyer-Moore-Horspool skipping.
    pub fn apply_quick_filter(&mut self, script: &ScriptFile) {
        self.apply_quick_filter_with_text_override(script, None);
    }
    /// Variant of [`Self::apply_quick_filter`] that evaluates `text_override` (`(row_idx, text)`)
    /// in place of `ev.text()` for an active un-flushed `EditBox` `amend_text` without breaking
    /// undo coalescing or adding any per-row branch inside the full-script scan loop.
    pub fn apply_quick_filter_with_text_override(
        &mut self,
        script: &ScriptFile,
        text_override: Option<(usize, &str)>,
    ) {
        if !self.filter.is_active() {
            self.model.clear_filter();
            return;
        }
        let Some(sec) = script.events_section() else {
            self.model.clear_filter();
            return;
        };
        let style_n = FilterNeedle::compile(&self.filter.style);
        let actor_n = FilterNeedle::compile(&self.filter.actor);
        let effect_n = FilterNeedle::compile(&self.filter.effect);
        let text_n = FilterNeedle::compile(&self.filter.text);
        let overlaps_only = self.filter.overlaps_only;
        let count = sec.event_count();
        let mut mask = self.model.take_filter_mask_buf();
        let mut scratch = std::mem::take(&mut self.filter_scratch);
        if mask.capacity() < count {
            mask.reserve(count - mask.len());
        }
        let entries = sec.entries();
        if !overlaps_only && style_n.is_none() && actor_n.is_none() && effect_n.is_none() {
            if let Some(ref tn) = text_n {
                if entries.len() == count {
                    for entry in entries {
                        if let EventEntry::Event(ev) = entry {
                            mask.push(u8::from(matches_event_text(tn, ev.text(), &mut scratch)));
                        }
                    }
                } else {
                    for ev in sec.events() {
                        mask.push(u8::from(matches_event_text(tn, ev.text(), &mut scratch)));
                    }
                }
            }
        } else if entries.len() == count {
            for (idx, entry) in entries.iter().enumerate() {
                if let EventEntry::Event(ev) = entry {
                    let pass = (!overlaps_only || self.model.is_overlapping(idx))
                        && style_n
                            .as_ref()
                            .is_none_or(|n| n.matches_with_scratch(ev.style(), &mut scratch))
                        && actor_n
                            .as_ref()
                            .is_none_or(|n| n.matches_with_scratch(ev.name(), &mut scratch))
                        && effect_n
                            .as_ref()
                            .is_none_or(|n| n.matches_with_scratch(ev.effect(), &mut scratch))
                        && text_n
                            .as_ref()
                            .is_none_or(|n| matches_event_text(n, ev.text(), &mut scratch));
                    mask.push(u8::from(pass));
                }
            }
        } else {
            for (idx, ev) in sec.events().enumerate() {
                let pass = (!overlaps_only || self.model.is_overlapping(idx))
                    && style_n
                        .as_ref()
                        .is_none_or(|n| n.matches_with_scratch(ev.style(), &mut scratch))
                    && actor_n
                        .as_ref()
                        .is_none_or(|n| n.matches_with_scratch(ev.name(), &mut scratch))
                    && effect_n
                        .as_ref()
                        .is_none_or(|n| n.matches_with_scratch(ev.effect(), &mut scratch))
                    && text_n
                        .as_ref()
                        .is_none_or(|n| matches_event_text(n, ev.text(), &mut scratch));
                mask.push(u8::from(pass));
            }
        }
        if let Some((ov_idx, ov_text)) = text_override
            && let Some(slot) = mask.get_mut(ov_idx)
            && let Some(ev) = sec.get_event(ov_idx)
        {
            let pass = (!overlaps_only || self.model.is_overlapping(ov_idx))
                && style_n
                    .as_ref()
                    .is_none_or(|n| n.matches_with_scratch(ev.style(), &mut scratch))
                && actor_n
                    .as_ref()
                    .is_none_or(|n| n.matches_with_scratch(ev.name(), &mut scratch))
                && effect_n
                    .as_ref()
                    .is_none_or(|n| n.matches_with_scratch(ev.effect(), &mut scratch))
                && text_n
                    .as_ref()
                    .is_none_or(|n| matches_event_text(n, ov_text, &mut scratch));
            *slot = u8::from(pass);
        }
        self.filter_scratch = scratch;
        self.model.set_filter_mask(Some(mask));
        self.filter_timing_rev = self.model.timing_rev();
    }

    /// Incrementally updates a single row's visibility inside an active quick filter in O(1)/O(log V).
    /// A missing mask or changed overlap timings require a full scan via [`Self::apply_quick_filter_with_text_override`]
    /// to reevaluate all rows affected by the timing change.
    pub fn update_quick_filter_row(
        &mut self,
        script: &ScriptFile,
        row_idx: usize,
        text_override: Option<&str>,
    ) -> bool {
        if !self.filter.is_active() {
            self.model.clear_filter();
            return false;
        }
        // A single timing edit can change whether other rows overlap, even when
        // the edited row still overlaps something. Refresh once for the new revision.
        if !self.model.has_filter_mask()
            || (self.filter.overlaps_only && self.filter_timing_rev != self.model.timing_rev())
        {
            self.apply_quick_filter_with_text_override(script, text_override.map(|t| (row_idx, t)));
            return true;
        }
        let Some(sec) = script.events_section() else {
            self.model.clear_filter();
            return false;
        };
        let Some(ev) = sec.get_event(row_idx) else {
            return false;
        };
        let style_n = FilterNeedle::compile(&self.filter.style);
        let actor_n = FilterNeedle::compile(&self.filter.actor);
        let effect_n = FilterNeedle::compile(&self.filter.effect);
        let text_n = FilterNeedle::compile(&self.filter.text);
        let overlaps_only = self.filter.overlaps_only;
        let mut scratch = std::mem::take(&mut self.filter_scratch);
        let txt = text_override.unwrap_or_else(|| ev.text());
        let pass = (!overlaps_only || self.model.is_overlapping(row_idx))
            && style_n
                .as_ref()
                .is_none_or(|n| n.matches_with_scratch(ev.style(), &mut scratch))
            && actor_n
                .as_ref()
                .is_none_or(|n| n.matches_with_scratch(ev.name(), &mut scratch))
            && effect_n
                .as_ref()
                .is_none_or(|n| n.matches_with_scratch(ev.effect(), &mut scratch))
            && text_n
                .as_ref()
                .is_none_or(|n| matches_event_text(n, txt, &mut scratch));
        self.filter_scratch = scratch;
        self.model.update_filter_mask_row(row_idx, pass)
    }

    /// Requests scrolling the viewport to the active row on the next frame.
    #[inline]
    pub fn scroll_to_active(&mut self) {
        self.scroll_to_active_requested = true;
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

    /// Returns `true` when `col` is enabled in column preferences AND (either manually shown by
    /// the user or, for auto-hidden non-default columns `Layer`/`Actor`/`Effect`/`MarginL/R/V`,
    /// populated in the file).
    #[must_use]
    pub const fn is_column_shown(&self, col: GridColumn) -> bool {
        Self::is_column_visible(&self.model.columns, col)
            && (Self::is_non_default_col_populated(self.non_default_cols, col)
                || Self::is_non_default_col_populated(self.user_col_overrides, col))
    }

    pub(crate) fn set_user_col_override(&mut self, col: GridColumn, visible: bool) {
        let bit = match col {
            GridColumn::Layer => 1 << 0,
            GridColumn::Effect => 1 << 1,
            GridColumn::MarginL => 1 << 2,
            GridColumn::MarginR => 1 << 3,
            GridColumn::MarginV => 1 << 4,
            GridColumn::Actor => 1 << 5,
            _ => return,
        };
        if visible {
            self.user_col_overrides |= bit;
        } else {
            self.user_col_overrides &= !bit;
        }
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
        let row = self.cached_row(row_idx)?;
        let slot = self.second_row_galley_cache.get(slot_idx)?;
        if slot.matches_key(
            row_idx,
            row,
            second_sub,
            font_bits,
            generation,
            &self.display_cfg,
            self.tag_marker,
            self.hide_karaoke_only_markers,
        ) {
            Some((slot.matched, slot.galley.as_ref()))
        } else {
            None
        }
    }

    /// Returns `Some((matched, galley))` if the cached second-subtitle cell galley for `row_idx`
    /// is valid for the current row metadata, second-subtitle index/commit revision, font size, and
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
        let mask = self.second_row_galley_cache.len().saturating_sub(1);
        let vis_idx = self.model.visible_index_of(row_idx).unwrap_or(row_idx);
        self.cached_second_row_galley_at(vis_idx & mask, row_idx, second_sub, font_bits, generation)
    }

    /// Invokes the pre-shaped ASCII `[+N]` pill badge helper for allocation testing.
    #[doc(hidden)]
    #[allow(clippy::too_many_arguments)]
    pub fn push_fold_badge_for_bench(
        &self,
        shapes: &mut Vec<Shape>,
        hidden_count: usize,
        col_cx: f32,
        cy: f32,
        col_w: f32,
        row_h: f32,
        ppp: f32,
        pill_bg: Color32,
        pill_border: Color32,
        text_col: Color32,
    ) {
        self.ascii_galleys.push_fold_badge(
            shapes,
            hidden_count,
            col_cx,
            cy,
            col_w,
            row_h,
            ppp,
            pill_bg,
            pill_border,
            text_col,
        );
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

#[cold]
#[inline(never)]
fn matches_event_text_after_extradata(
    needle: &FilterNeedle,
    raw: &str,
    scratch: &mut String,
) -> bool {
    needle.matches_with_scratch(
        ass_core::extradata::split_event_extradata_prefixes(raw).1,
        scratch,
    )
}

#[inline]
fn matches_event_text(needle: &FilterNeedle, raw: &str, scratch: &mut String) -> bool {
    if !needle.matches_with_scratch(raw, scratch) {
        return false;
    }
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && bytes[0] == b'{' && bytes[1] == b'=' {
        return matches_event_text_after_extradata(needle, raw, scratch);
    }
    true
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
    let (_, raw) = ass_core::extradata::split_event_extradata_prefixes(raw);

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

/// Counts visible characters in a plain (tag-free) segment `seg` for CPS, skipping `\N`/`\n`
/// and honoring `ignore_whitespace` (`\h` + spaces) and `ignore_punctuation`.
#[inline]
fn count_segment_cps_chars_with_options(
    seg: &str,
    ignore_whitespace: bool,
    ignore_punctuation: bool,
) -> u32 {
    let mut count = 0u32;
    let mut prev_bs = false;
    if seg.is_ascii() {
        for &b in seg.as_bytes() {
            if prev_bs {
                prev_bs = false;
                if matches!(b, b'N' | b'n') {
                    continue;
                }
                if b == b'h' {
                    if !ignore_whitespace {
                        count = count.saturating_add(1);
                    }
                    continue;
                }
                if !ignore_punctuation {
                    count = count.saturating_add(1);
                }
            }
            if b == b'\\' {
                prev_bs = true;
                continue;
            }
            if b.is_ascii_alphanumeric()
                || (!ignore_whitespace && b.is_ascii_whitespace())
                || (!ignore_punctuation && !b.is_ascii_whitespace())
            {
                count = count.saturating_add(1);
            }
        }
        if prev_bs && !ignore_punctuation {
            count = count.saturating_add(1);
        }
    } else {
        for ch in seg.chars() {
            if prev_bs {
                prev_bs = false;
                if matches!(ch, 'N' | 'n') {
                    continue;
                }
                if ch == 'h' {
                    if !ignore_whitespace {
                        count = count.saturating_add(1);
                    }
                    continue;
                }
                if !ignore_punctuation {
                    count = count.saturating_add(1);
                }
            }
            if ch == '\\' {
                prev_bs = true;
                continue;
            }
            if ch.is_alphanumeric()
                || (!ignore_whitespace && ch.is_whitespace())
                || (!ignore_punctuation && !ch.is_whitespace())
            {
                count = count.saturating_add(1);
            }
        }
        if prev_bs && !ignore_punctuation {
            count = count.saturating_add(1);
        }
    }
    count
}
#[cfg(test)]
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
    hydrate_row_text_with_options(
        raw,
        is_comment,
        effect,
        start_cs,
        end_cs,
        cfg,
        marker,
        hide_karaoke_only,
        true,
        true,
        out,
        marker_offsets,
    )
}

/// Single-pass lazy hydration helper: fuses `format_grid_row_text`, `compute_text_cps_with_options`,
/// and `is_cps_exempt_line` into one scan over `raw`, storing up to 4 marker offsets inline.
#[allow(clippy::too_many_arguments, clippy::fn_params_excessive_bools)]
fn hydrate_row_text_with_options(
    raw: &str,
    is_comment: bool,
    effect: &str,
    start_cs: u32,
    end_cs: u32,
    cfg: &GridDisplayConfig,
    marker: HiddenTagMarker,
    hide_karaoke_only: bool,
    ignore_whitespace: bool,
    ignore_punctuation: bool,
    out: &mut String,
    marker_offsets: &mut InlineMarkers,
) -> (u32, bool) {
    out.clear();
    marker_offsets.clear();
    let (_, raw) = ass_core::extradata::split_event_extradata_prefixes(raw);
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
            compute_text_cps_with_options(
                raw,
                start_cs,
                end_cs,
                ignore_whitespace,
                ignore_punctuation,
            ),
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
            // Unclosed `{`: treated as literal visible text for BOTH display and CPS calculation.
            visible_chars = visible_chars.saturating_add(count_segment_cps_chars_with_options(
                &raw[pos..],
                ignore_whitespace,
                ignore_punctuation,
            ));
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

        visible_chars = visible_chars.saturating_add(count_segment_cps_chars_with_options(
            seg,
            ignore_whitespace,
            ignore_punctuation,
        ));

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
        .checked_div(dur_cs)
        .unwrap_or(0);
    let cps_exempt = base_exempt || has_drawing_tag || visible_chars == 0;
    (cps, cps_exempt)
}

/// Pushes vector hidden-tag marker shapes into `out` without acquiring a `Painter` lock.
fn push_tag_marker_shapes(
    out: &mut Vec<Shape>,
    center: Pos2,
    marker: HiddenTagMarker,
    diameter: f32,
    color: Color32,
) {
    match marker {
        HiddenTagMarker::AegisubCircle => {
            out.push(Shape::circle_stroke(
                center,
                diameter * 0.48,
                Stroke::new(1.1, color),
            ));
        }
        HiddenTagMarker::SmallDot => {
            out.push(Shape::circle_filled(center, diameter * 0.40, color));
        }
        HiddenTagMarker::AegisubSun => {
            let core_r = diameter * 0.22;
            let r0 = diameter * 0.30;
            let r1 = diameter * 0.52;
            out.push(Shape::circle_filled(center, core_r, color));
            let st = Stroke::new(0.85, color);
            for i in 0..8u8 {
                let a = f32::from(i) * std::f32::consts::FRAC_PI_4;
                let (sa, ca) = a.sin_cos();
                out.push(Shape::line_segment(
                    [
                        Pos2::new(center.x + ca * r0, center.y + sa * r0),
                        Pos2::new(center.x + ca * r1, center.y + sa * r1),
                    ],
                    st,
                ));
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

#[inline]
fn compute_text_cps_default(text: &str, start_cs: u32, end_cs: u32) -> u32 {
    compute_text_cps_with_options(text, start_cs, end_cs, true, true)
}

/// Fast, zero-allocation CPS calculation for a single event (strips `{...}` tags & `\N`).
#[inline]
#[must_use]
pub fn compute_event_cps(ev: &AssEvent) -> u32 {
    compute_text_cps_default(ev.text(), ev.start().as_cs(), ev.end().as_cs())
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
        if b == b'{' && bytes[i + 1..].contains(&b'}') {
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

#[cfg(test)]
#[inline]
fn compute_text_cps(text: &str, start_cs: u32, end_cs: u32) -> u32 {
    compute_text_cps_with_options(text, start_cs, end_cs, true, true)
}

/// Computes CPS for raw ASS text with configurable `ignore_whitespace` and
/// `ignore_punctuation`, treating unclosed `{` identically to visible literal text.
#[must_use]
pub fn compute_text_cps_with_options(
    text: &str,
    start_cs: u32,
    end_cs: u32,
    ignore_whitespace: bool,
    ignore_punctuation: bool,
) -> u32 {
    let dur_cs = end_cs.saturating_sub(start_cs);
    if dur_cs == 0 {
        return 0;
    }
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut pos = 0usize;
    let mut visible_chars = 0u32;
    while pos < len {
        if bytes[pos] == b'{' {
            if let Some(rel_close) = bytes[pos + 1..].iter().position(|&c| c == b'}') {
                pos += rel_close + 2;
                continue;
            }
            visible_chars = visible_chars.saturating_add(count_segment_cps_chars_with_options(
                &text[pos..],
                ignore_whitespace,
                ignore_punctuation,
            ));
            break;
        }
        let next_brace = bytes[pos + 1..]
            .iter()
            .position(|&c| c == b'{')
            .map_or(len, |r| pos + 1 + r);
        visible_chars = visible_chars.saturating_add(count_segment_cps_chars_with_options(
            &text[pos..next_brace],
            ignore_whitespace,
            ignore_punctuation,
        ));
        pos = next_brace;
    }
    visible_chars.saturating_mul(100) / dur_cs
}
#[inline]
#[allow(clippy::cast_possible_truncation)]
fn format_ass_time_bytes(total_cs: u32, buf: &mut [u8; 16]) -> &[u8] {
    let cs = total_cs % 100;
    let secs = total_cs / 100;
    let s = secs % 60;
    let total_m = secs / 60;
    let m = total_m % 60;
    let mut h = total_m / 60;
    buf[15] = b'0' + (cs % 10) as u8;
    buf[14] = b'0' + (cs / 10) as u8;
    buf[13] = b'.';
    buf[12] = b'0' + (s % 10) as u8;
    buf[11] = b'0' + (s / 10) as u8;
    buf[10] = b':';
    buf[9] = b'0' + (m % 10) as u8;
    buf[8] = b'0' + (m / 10) as u8;
    buf[7] = b':';
    let mut i = 7usize;
    if h == 0 {
        i -= 1;
        buf[i] = b'0';
    } else {
        while h > 0 && i > 0 {
            i -= 1;
            buf[i] = b'0' + (h % 10) as u8;
            h /= 10;
        }
    }
    &buf[i..16]
}

/// Formats an unsigned integer directly into a stack `[u8; 16]` without `core::fmt`.
#[inline]
#[allow(clippy::cast_possible_truncation)]
fn format_u32_bytes(mut v: u32, buf: &mut [u8; 16]) -> &[u8] {
    if v == 0 {
        buf[15] = b'0';
        return &buf[15..16];
    }
    let mut i = 16usize;
    while v > 0 {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    &buf[i..16]
}

/// Formats a signed integer directly into a stack `[u8; 16]` without `core::fmt`.
#[inline]
#[allow(clippy::cast_possible_truncation)]
fn format_i32_bytes(v: i32, buf: &mut [u8; 16]) -> &[u8] {
    let neg = v < 0;
    let mut u = v.unsigned_abs();
    if u == 0 {
        buf[15] = b'0';
        return &buf[15..16];
    }
    let mut i = 16usize;
    while u > 0 {
        i -= 1;
        buf[i] = b'0' + (u % 10) as u8;
        u /= 10;
    }
    if neg {
        i -= 1;
        buf[i] = b'-';
    }
    &buf[i..16]
}

/// Formats `AssTime` (`H:MM:SS.cc`) into `out` with zero heap allocations.
#[inline]
pub fn format_ass_time_into(t: AssTime, out: &mut String) {
    out.clear();
    let mut buf = [0u8; 16];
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

#[inline]
pub(crate) fn is_light_color32(c: Color32) -> bool {
    u16::from(c.r()) + u16::from(c.g()) + u16::from(c.b()) > 384
}

/// Chooses dark or light text ink with the strongest WCAG contrast (`>= 4.5:1`) against `fill`,
/// handling both light and dark palettes uniformly regardless of `text_primary`/`text_inverse`
/// polarity.
#[inline]
pub(crate) fn contrast_ink_for_fill(fill: Color32, palette: &Palette) -> Color32 {
    let fill_rgba = theme::Rgba8::rgb(fill.r(), fill.g(), fill.b());
    let pri_rgba = theme::Rgba8::rgb(
        palette.text_primary.r,
        palette.text_primary.g,
        palette.text_primary.b,
    );
    let inv_rgba = theme::Rgba8::rgb(
        palette.text_inverse.r,
        palette.text_inverse.g,
        palette.text_inverse.b,
    );
    let c_pri = theme::contrast(fill_rgba, pri_rgba);
    let c_inv = theme::contrast(fill_rgba, inv_rgba);
    if c_pri >= c_inv {
        rgba(palette.text_primary)
    } else {
        rgba(palette.text_inverse)
    }
}

/// Chooses a `>= 4.5:1` contrast color for the Second-Subtitle column on highlighted rows.
#[inline]
pub(crate) fn contrast_second_sub_col(bg: Color32, matched: bool, palette: &Palette) -> Color32 {
    let bg_rgba = theme::Rgba8::rgb(bg.r(), bg.g(), bg.b());
    if matched {
        let sec = theme::Rgba8::rgb(
            palette.text_secondary.r,
            palette.text_secondary.g,
            palette.text_secondary.b,
        );
        if theme::contrast(bg_rgba, sec) >= 4.5 {
            return rgba(palette.text_secondary);
        }
        return contrast_ink_for_fill(bg, palette);
    }

    let dis = theme::Rgba8::rgb(
        palette.text_disabled.r,
        palette.text_disabled.g,
        palette.text_disabled.b,
    );
    if theme::contrast(bg_rgba, dis) >= 4.5 {
        return rgba(palette.text_disabled);
    }
    let sec = theme::Rgba8::rgb(
        palette.text_secondary.r,
        palette.text_secondary.g,
        palette.text_secondary.b,
    );
    if theme::contrast(bg_rgba, sec) >= 4.5 {
        return rgba(palette.text_secondary);
    }
    let ink = contrast_ink_for_fill(bg, palette);
    let pct_ink: u16 = 82;
    let pct_bg: u16 = 100 - pct_ink;
    let blend_ch = |a: u8, b: u8| -> u8 {
        u8::try_from((u16::from(a) * pct_ink + u16::from(b) * pct_bg) / 100).unwrap_or(255)
    };
    let soft = Color32::from_rgb(
        blend_ch(ink.r(), bg.r()),
        blend_ch(ink.g(), bg.g()),
        blend_ch(ink.b(), bg.b()),
    );
    let soft_rgba = theme::Rgba8::rgb(soft.r(), soft.g(), soft.b());
    if theme::contrast(bg_rgba, soft_rgba) >= 4.5 {
        soft
    } else {
        ink
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod contrast_ink_tests {
    use super::{contrast_ink_for_fill, rgba};
    use egui::Color32;
    use theme::{BaseTheme, ThemeSpec, palette};

    #[test]
    fn n16_contrast_ink_for_fill_uses_only_palette_tokens_never_hardcoded_cold_rgb() {
        let pal = palette(ThemeSpec::EyeComfort {
            base: BaseTheme::AquaSplash,
            strength: 100,
        });
        let mid = Color32::from_rgb(130, 118, 98);
        let ink = contrast_ink_for_fill(mid, &pal);
        assert!(
            ink == rgba(pal.text_primary) || ink == rgba(pal.text_inverse),
            "expected a Palette ink token, got {ink:?}"
        );
        assert!(
            ink.b() <= ink.r(),
            "EyeComfort ink must not be cold: {ink:?}"
        );

        for base in [BaseTheme::Light, BaseTheme::Dark, BaseTheme::AquaSplash] {
            for strength in [0u8, 40, 80, 100] {
                let p = palette(ThemeSpec::EyeComfort { base, strength });
                let fill = rgba(p.grid_fold_frame_border);
                let fold_ink = contrast_ink_for_fill(fill, &p);
                assert!(fold_ink == rgba(p.text_primary) || fold_ink == rgba(p.text_inverse));
                let c = theme::contrast(
                    p.grid_fold_frame_border,
                    theme::Rgba8::rgb(fold_ink.r(), fold_ink.g(), fold_ink.b()),
                );
                assert!(
                    c >= 4.5,
                    "{base:?}@{strength}: fold pill contrast {c:.2} < 4.5"
                );
            }
        }
    }
}
