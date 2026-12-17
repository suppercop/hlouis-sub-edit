//! egui "Open subtitles from video (MKV)" dialog on top of [`mkv_import`].
//!
//! Fixes Aegisub 3.5.1's 32-track Matroska limit by listing every subtitle track (64+ verified),
//! showing bitmap tracks (`PGS`/`VobSub`) as disabled with their reason, filtering by language or
//! title, previewing the first 5 lines, supporting multi-track separate or merged import with
//! progress + cancel, and never failing silently on 0-event tracks.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use egui::{
    Color32, CornerRadius, Margin, ProgressBar, Rect, ScrollArea, Shape, Stroke, Ui, Vec2,
    epaint::RectShape,
};
use i18n_catalog::{Catalog, Locale};
pub use mkv_import::MultiTrackMode;
use mkv_import::{ImportError, ImportOutput, TrackPickerModel, TrackPickerRow};
use mkv_subs::{SubtitleCodec, TrackInfo};
use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Open Separately uses the main editor and its single Secondary Subtitle slot.
pub const MAX_SEPARATE_TRACKS: usize = 2;

/// Preflight explanation shared by the picker and the editor host.
#[must_use]
pub fn separate_track_limit_message(catalog: &Catalog) -> &str {
    catalog.get("mkv-import-separate-limit").unwrap_or(
        "Open Separately supports at most 2 tracks. Deselect tracks or use Merge to import them all.",
    )
}

/// Action emitted by [`show_mkv_import_dialog`] and [`show_mkv_import_window`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MkvImportAction {
    None,
    ImportSelected {
        track_numbers: Vec<u64>,
        mode: MultiTrackMode,
    },
    RequestPreview(u64),
    CancelReading,
    Close,
}

/// ASS coordinate-grid fields (`PlayResX`/`PlayResY`/`LayoutResX`/`LayoutResY`) extracted from
/// a Matroska track's `CodecPrivate` header for live multi-track merge validation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AssTrackGrid {
    pub play_res_x: Option<String>,
    pub play_res_y: Option<String>,
    pub layout_res_x: Option<String>,
    pub layout_res_y: Option<String>,
}

impl AssTrackGrid {
    /// Parses `[Script Info]` grid resolution keys from Matroska `CodecPrivate` bytes.
    #[must_use]
    pub fn from_codec_private(bytes: &[u8]) -> Self {
        let mut grid = Self::default();
        let text = String::from_utf8_lossy(bytes);
        let mut in_script_info = true;
        for raw_line in text.lines() {
            let line = raw_line.trim().trim_start_matches('\u{FEFF}');
            if line.is_empty() || line.starts_with(';') {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                in_script_info = line.eq_ignore_ascii_case("[Script Info]");
                if !in_script_info && grid.has_any_key() {
                    break;
                }
                continue;
            }
            if !in_script_info {
                continue;
            }
            let Some((key, val)) = line.split_once(':') else {
                continue;
            };
            let key = key.trim();
            let val = val.trim();
            let target = if key.eq_ignore_ascii_case("PlayResX") {
                &mut grid.play_res_x
            } else if key.eq_ignore_ascii_case("PlayResY") {
                &mut grid.play_res_y
            } else if key.eq_ignore_ascii_case("LayoutResX") {
                &mut grid.layout_res_x
            } else if key.eq_ignore_ascii_case("LayoutResY") {
                &mut grid.layout_res_y
            } else {
                continue;
            };
            *target = (!val.is_empty()).then(|| val.to_owned());
        }
        grid
    }

    #[must_use]
    const fn has_any_key(&self) -> bool {
        self.play_res_x.is_some()
            || self.play_res_y.is_some()
            || self.layout_res_x.is_some()
            || self.layout_res_y.is_some()
    }

    #[must_use]
    fn get_key(&self, key: &str) -> Option<&str> {
        match key {
            "PlayResX" => self.play_res_x.as_deref(),
            "PlayResY" => self.play_res_y.as_deref(),
            "LayoutResX" => self.layout_res_x.as_deref(),
            "LayoutResY" => self.layout_res_y.as_deref(),
            _ => None,
        }
    }
}

const ASS_GRID_KEYS: [&str; 4] = ["PlayResX", "PlayResY", "LayoutResX", "LayoutResY"];

fn same_grid_dimension(first: Option<&str>, second: Option<&str>) -> bool {
    let first = first.map(str::trim);
    let second = second.map(str::trim);
    if first == second {
        return true;
    }
    let parse = |value: Option<&str>| value?.parse::<u32>().ok();
    matches!((parse(first), parse(second)), (Some(a), Some(b)) if a > 0 && a == b)
}

/// Persistent UI state for the MKV subtitle track importer dialog.
#[derive(Debug, Clone)]
pub struct MkvImportDialogState {
    pub picker: TrackPickerModel,
    pub filter_text: String,
    pub multi_mode: MultiTrackMode,
    pub focused_track: Option<u64>,
    pub in_progress: bool,
    pub progress: f32,
    pub cancel_flag: Arc<AtomicBool>,
    pub status_warning: Option<String>,
    pub import_warnings: Vec<String>,
    track_grids: Vec<(u64, AssTrackGrid)>,
    // Per-frame render caches (rebuilt only when rows/filter/selection count/locale change).
    cached_row_labels: Vec<String>,
    cached_row_keys: Vec<(u64, Option<usize>)>,
    cached_row_locale: Option<Locale>,
    cached_filter: String,
    cached_filter_indices: Vec<usize>,
    cached_filter_valid: bool,
    cached_track_count: usize,
    cached_track_count_locale: Option<Locale>,
    cached_track_count_text: String,
    cached_ok_count: usize,
    cached_ok_prefix: String,
    cached_ok_text: String,
    cached_grid_conflict_key: Option<(u64, u64, &'static str, Locale)>,
    cached_grid_conflict_text: String,
    list_focus_id: Option<egui::Id>,
}

impl Default for MkvImportDialogState {
    fn default() -> Self {
        Self {
            picker: TrackPickerModel::default(),
            filter_text: String::new(),
            multi_mode: MultiTrackMode::MergeSeparateStyles,
            focused_track: None,
            in_progress: false,
            progress: 0.0,
            cancel_flag: Arc::new(AtomicBool::new(false)),
            status_warning: None,
            import_warnings: Vec::new(),
            track_grids: Vec::new(),
            cached_row_labels: Vec::new(),
            cached_row_keys: Vec::new(),
            cached_row_locale: None,
            cached_filter: String::new(),
            cached_filter_indices: Vec::new(),
            cached_filter_valid: false,
            cached_track_count: usize::MAX,
            cached_track_count_locale: None,
            cached_track_count_text: String::new(),
            cached_ok_count: usize::MAX,
            cached_ok_prefix: String::new(),
            cached_ok_text: String::new(),
            cached_grid_conflict_key: None,
            cached_grid_conflict_text: String::new(),
            list_focus_id: None,
        }
    }
}

/// One message for the track picker, direct import and background error notice.
#[must_use]
pub fn import_error_message(error: &ImportError, catalog: &Catalog) -> String {
    if let ImportError::IncompatibleAssGrid { first, second, key } = error {
        let mut message = String::new();
        if catalog.format_into(
            "mkv-import-grid-conflict",
            &[
                ("first", &first.to_string()),
                ("second", &second.to_string()),
                ("key", key),
            ],
            &mut message,
        ) {
            return message;
        }
    }
    error.to_string()
}

impl MkvImportDialogState {
    /// Initializes dialog state from a populated [`TrackPickerModel`].
    #[must_use]
    pub fn from_picker(picker: TrackPickerModel) -> Self {
        let focused_track = picker.rows().first().map(|r| r.track_number);
        Self {
            picker,
            focused_track,
            ..Self::default()
        }
    }

    /// Initializes dialog state directly from scanned [`TrackInfo`] entries, retaining ASS
    /// `[Script Info]` resolution grids for live multi-track merge validation.
    #[must_use]
    pub fn from_tracks(tracks: &[TrackInfo]) -> Self {
        let mut state = Self::from_picker(TrackPickerModel::from_tracks(tracks));
        state.set_grids_from_tracks(tracks);
        state
    }

    /// Updates the stored ASS coordinate grids from scanned [`TrackInfo`] metadata so live
    /// mixed-`PlayRes` conflicts surface before the user clicks OK.
    pub fn set_grids_from_tracks(&mut self, tracks: &[TrackInfo]) {
        self.track_grids.clear();
        for track in tracks {
            if matches!(
                track.subtitle_codec,
                SubtitleCodec::Ass | SubtitleCodec::Ssa
            ) {
                let grid = track
                    .codec_private
                    .as_deref()
                    .map_or_else(AssTrackGrid::default, AssTrackGrid::from_codec_private);
                self.track_grids.push((track.number, grid));
            }
        }
        self.cached_grid_conflict_key = None;
    }

    /// Returns a live [`ImportError::IncompatibleAssGrid`] when `MergeSeparateStyles` is active
    /// and at least two selected ASS/SSA tracks declare incompatible resolution grids.
    #[must_use]
    pub fn live_grid_conflict(&self) -> Option<ImportError> {
        if self.multi_mode != MultiTrackMode::MergeSeparateStyles || self.track_grids.is_empty() {
            return None;
        }
        let mut authored = self.picker.rows().iter().filter_map(|row| {
            if !(row.selected
                && row.selectable
                && matches!(row.codec, SubtitleCodec::Ass | SubtitleCodec::Ssa))
            {
                return None;
            }
            self.track_grids
                .iter()
                .find(|(num, _)| *num == row.track_number)
                .map(|(num, grid)| (*num, grid))
        });
        let (first_num, first_grid) = authored.next()?;
        for (other_num, other_grid) in authored {
            for key in ASS_GRID_KEYS {
                if !same_grid_dimension(first_grid.get_key(key), other_grid.get_key(key)) {
                    return Some(ImportError::IncompatibleAssGrid {
                        first: first_num,
                        second: other_num,
                        key,
                    });
                }
            }
        }
        None
    }

    fn grid_conflict_message(&mut self, err: &ImportError, catalog: &Catalog) -> &str {
        if let ImportError::IncompatibleAssGrid { first, second, key } = *err {
            let sig = (first, second, key, catalog.locale());
            if self.cached_grid_conflict_key != Some(sig) {
                self.cached_grid_conflict_text = import_error_message(err, catalog);
                self.cached_grid_conflict_key = Some(sig);
            }
        } else {
            self.cached_grid_conflict_text = import_error_message(err, catalog);
            self.cached_grid_conflict_key = None;
        }
        &self.cached_grid_conflict_text
    }

    /// Returns the track numbers of every currently selected, selectable subtitle track.
    #[must_use]
    pub fn selected_track_numbers(&self) -> Vec<u64> {
        self.picker
            .rows()
            .iter()
            .filter(|r| r.selected && r.selectable)
            .map(|r| r.track_number)
            .collect()
    }

    /// Validates an [`ImportOutput`] and records any non-fatal extraction `warnings` so neither
    /// empty tracks nor track warnings are lost silently.
    pub fn record_import_result_with_warnings(
        &mut self,
        result: Result<&ImportOutput, &ImportError>,
        warnings: &[String],
        catalog: &Catalog,
    ) {
        self.import_warnings = warnings
            .iter()
            .filter(|w| !w.trim().is_empty())
            .cloned()
            .collect();
        let zero_msg = catalog
            .get("mkv-import-zero-events")
            .unwrap_or("Selected track yielded 0 subtitle events");
        match result {
            Err(err @ ImportError::ZeroEventsTrack { .. }) => {
                self.status_warning = Some(format!("{zero_msg}: {err}"));
            }
            Err(err) => {
                self.status_warning = Some(import_error_message(err, catalog));
            }
            Ok(output) => {
                let empty = match output {
                    ImportOutput::Separate(docs) => {
                        docs.is_empty() || docs.iter().any(|(_, s)| s.events().count() == 0)
                    }
                    ImportOutput::Merged(s) => s.events().count() == 0,
                };
                self.status_warning = empty.then(|| zero_msg.to_owned());
            }
        }
    }

    /// Validates an [`ImportOutput`] and populates [`Self::status_warning`] if any imported track
    /// yielded 0 events or failed (never fails silently).
    pub fn record_import_result(
        &mut self,
        result: Result<&ImportOutput, &ImportError>,
        catalog: &Catalog,
    ) {
        self.record_import_result_with_warnings(result, &[], catalog);
    }

    fn sync_row_label_cache(&mut self, catalog: &Catalog) {
        let rows = self.picker.rows();
        let locale = catalog.locale();
        let needs_rebuild = self.cached_row_locale != Some(locale)
            || self.cached_row_labels.len() != rows.len()
            || self.cached_row_keys.len() != rows.len()
            || rows
                .iter()
                .zip(self.cached_row_keys.iter())
                .any(|(r, &(tn, c))| r.track_number != tn || r.event_count != c);
        if !needs_rebuild {
            return;
        }
        self.cached_row_locale = Some(locale);
        self.cached_row_labels.clear();
        self.cached_row_labels.reserve(rows.len());
        self.cached_row_keys.clear();
        self.cached_row_keys.reserve(rows.len());
        for row in rows {
            self.cached_row_keys
                .push((row.track_number, row.event_count));
            self.cached_row_labels
                .push(format_track_row_label(row, catalog));
        }
        self.cached_filter_valid = false;
    }

    fn sync_filter_cache(&mut self) {
        let rows = self.picker.rows();
        if self.cached_filter_valid && self.cached_filter == self.filter_text {
            return;
        }
        self.cached_filter.clone_from(&self.filter_text);
        self.cached_filter_indices.clear();
        if !self.filter_text.is_empty() {
            if self.filter_text.is_ascii() {
                let filter_lower = self.filter_text.to_ascii_lowercase();
                let needle = filter_lower.as_bytes();
                for (idx, row) in rows.iter().enumerate() {
                    if row_matches_filter_ascii(row, needle) {
                        self.cached_filter_indices.push(idx);
                    }
                }
            } else {
                let filter_lower = self.filter_text.to_lowercase();
                for (idx, row) in rows.iter().enumerate() {
                    if row_matches_filter_unicode(row, &filter_lower) {
                        self.cached_filter_indices.push(idx);
                    }
                }
            }
        }
        self.cached_filter_valid = true;
    }

    fn track_count_text(&mut self, catalog: &Catalog) -> &str {
        let count = self.picker.rows().len();
        let locale = catalog.locale();
        if self.cached_track_count != count || self.cached_track_count_locale != Some(locale) {
            self.cached_track_count = count;
            self.cached_track_count_locale = Some(locale);
            self.cached_track_count_text.clear();
            let count_s = count.to_string();
            if catalog.format_into(
                "mkv-import-track-count",
                &[("count", &count_s)],
                &mut self.cached_track_count_text,
            ) {
                self.cached_track_count_text.insert(0, '(');
                self.cached_track_count_text.push(')');
            } else {
                let _ = write!(self.cached_track_count_text, "({count} tracks)");
            }
        }
        &self.cached_track_count_text
    }

    fn ok_button_text(&mut self, prefix: &str, selected_count: usize) -> &str {
        if self.cached_ok_count != selected_count || self.cached_ok_prefix != prefix {
            self.cached_ok_count = selected_count;
            self.cached_ok_prefix.clear();
            self.cached_ok_prefix.push_str(prefix);
            self.cached_ok_text.clear();
            let _ = write!(self.cached_ok_text, "{prefix} ({selected_count})");
        }
        &self.cached_ok_text
    }
}

fn format_track_row_label(row: &TrackPickerRow, catalog: &Catalog) -> String {
    let flags: &str = match (row.is_default, row.is_forced) {
        (true, true) => catalog
            .get("mkv-import-flag-default-forced")
            .unwrap_or("Default, Forced"),
        (true, false) => catalog.get("mkv-import-flag-default").unwrap_or("Default"),
        (false, true) => catalog.get("mkv-import-flag-forced").unwrap_or("Forced"),
        (false, false) => "",
    };
    let mut out = String::with_capacity(
        24 + row.codec_id.len() + row.language.len() + row.name.len() + flags.len() + 4,
    );
    let _ = write!(
        out,
        "#{} {} | {} | {}",
        row.track_number, row.codec_id, row.language, row.name
    );
    if !flags.is_empty() {
        let _ = write!(out, " [{flags}]");
    }
    if let Some(c) = row.event_count {
        let count_s = c.to_string();
        let mut suffix = String::new();
        if catalog.format_into(
            "mkv-import-lines-suffix",
            &[("count", &count_s)],
            &mut suffix,
        ) {
            let _ = write!(out, " ({suffix})");
        } else {
            let _ = write!(out, " ({c} lines)");
        }
    }
    out
}

/// Zero-allocation ASCII case-insensitive substring check where `n` is non-empty ASCII lowercase
/// and `n[0]` is an ASCII lowercase letter (`b'a'..=b'z'`).
#[inline]
fn contains_ascii_ci_alpha(h: &[u8], n: &[u8], first: u8) -> bool {
    let nlen = n.len();
    let hlen = h.len();
    if nlen > hlen {
        return false;
    }
    let tail = &n[1..];
    let limit = hlen - nlen;
    let mut start = 0;
    while start <= limit {
        let Some(rel) = h[start..=limit].iter().position(|&b| (b | 0x20) == first) else {
            return false;
        };
        let pos = start + rel;
        if tail.is_empty()
            || h[pos + 1..pos + nlen]
                .iter()
                .zip(tail.iter())
                .all(|(&hb, &nb)| hb.to_ascii_lowercase() == nb)
        {
            return true;
        }
        start = pos + 1;
    }
    false
}

/// Zero-allocation ASCII case-insensitive substring check where `n` is non-empty ASCII lowercase
/// and `n[0]` is NOT an ASCII lowercase letter.
#[inline]
fn contains_ascii_ci_nonalpha(h: &[u8], n: &[u8], first: u8) -> bool {
    let nlen = n.len();
    let hlen = h.len();
    if nlen > hlen {
        return false;
    }
    let tail = &n[1..];
    let limit = hlen - nlen;
    let mut start = 0;
    while start <= limit {
        let Some(rel) = h[start..=limit].iter().position(|&b| b == first) else {
            return false;
        };
        let pos = start + rel;
        if tail.is_empty()
            || h[pos + 1..pos + nlen]
                .iter()
                .zip(tail.iter())
                .all(|(&hb, &nb)| hb.to_ascii_lowercase() == nb)
        {
            return true;
        }
        start = pos + 1;
    }
    false
}

#[inline]
fn row_matches_filter_ascii(row: &TrackPickerRow, needle_lower: &[u8]) -> bool {
    let first = needle_lower[0];
    if first.is_ascii_lowercase() {
        contains_ascii_ci_alpha(row.language.as_bytes(), needle_lower, first)
            || contains_ascii_ci_alpha(row.name.as_bytes(), needle_lower, first)
            || contains_ascii_ci_alpha(row.codec_id.as_bytes(), needle_lower, first)
    } else {
        contains_ascii_ci_nonalpha(row.language.as_bytes(), needle_lower, first)
            || contains_ascii_ci_nonalpha(row.name.as_bytes(), needle_lower, first)
            || contains_ascii_ci_nonalpha(row.codec_id.as_bytes(), needle_lower, first)
    }
}

#[cold]
#[inline(never)]
fn row_matches_filter_unicode(row: &TrackPickerRow, filter_lower: &str) -> bool {
    row.name.to_lowercase().contains(filter_lower)
        || row.language.to_lowercase().contains(filter_lower)
        || row.codec_id.to_lowercase().contains(filter_lower)
}

#[inline]
fn bytes_are_ascii(bytes: &[u8]) -> bool {
    if bytes.len() <= 8 {
        let mut or = 0u8;
        for &b in bytes {
            or |= b;
        }
        or < 0x80
    } else {
        bytes.is_ascii()
    }
}

/// Returns `true` when `row` matches the case-insensitive `filter_lower` (0 heap allocations for
/// ASCII queries, with Unicode case-folding fallback for non-ASCII queries such as Vietnamese).
#[inline]
#[must_use]
pub fn row_matches_filter(row: &TrackPickerRow, filter_lower: &str) -> bool {
    let nb = filter_lower.as_bytes();
    if nb.is_empty() {
        return true;
    }
    if bytes_are_ascii(nb) {
        row_matches_filter_ascii(row, nb)
    } else {
        row_matches_filter_unicode(row, filter_lower)
    }
}

#[derive(Clone, Copy)]
struct MkvHudColors {
    card_bg: Color32,
    well_bg: Color32,
    border: Color32,
    top_highlight: Color32,
    inner_shadow: Color32,
    accent: Color32,
    is_dark: bool,
}

#[inline]
#[allow(clippy::cast_possible_truncation)]
fn blend_color(a: Color32, b: Color32, num: u16, den: u16) -> Color32 {
    let inv = den - num;
    Color32::from_rgb(
        ((u16::from(a.r()) * inv + u16::from(b.r()) * num) / den) as u8,
        ((u16::from(a.g()) * inv + u16::from(b.g()) * num) / den) as u8,
        ((u16::from(a.b()) * inv + u16::from(b.b()) * num) / den) as u8,
    )
}

#[inline]
fn mkv_hud_colors(v: &egui::Visuals) -> MkvHudColors {
    let panel = v.panel_fill;
    let is_dark = (u16::from(panel.r()) + u16::from(panel.g()) + u16::from(panel.b())) < 384;
    let dialog_bg = v.window_fill;
    let highlight = ui_theme::warm_highlight_rgb(v, is_dark);
    let card_bg = if is_dark {
        blend_color(dialog_bg, highlight, 1, 18)
    } else {
        blend_color(dialog_bg, highlight, 1, 2)
    };
    let top_highlight = Color32::from_rgba_unmultiplied(
        highlight.r(),
        highlight.g(),
        highlight.b(),
        if is_dark { 24 } else { 195 },
    );
    let inner_shadow = Color32::from_rgba_unmultiplied(0, 0, 0, if is_dark { 105 } else { 26 });
    MkvHudColors {
        card_bg,
        well_bg: v.extreme_bg_color,
        border: v.widgets.noninteractive.bg_stroke.color,
        top_highlight,
        inner_shadow,
        accent: v.hyperlink_color,
        is_dark,
    }
}

fn paint_mkv_elevation_edges_ppp(
    painter: &egui::Painter,
    rect: Rect,
    colors: &MkvHudColors,
    tier: u8,
    rounding: f32,
    ppp: f32,
) {
    if !rect.is_finite() || rect.width() <= 2.0 || rect.height() <= 2.0 {
        return;
    }
    let r = ui_theme::snap_rect_px(rect, ppp);
    let one_px = 1.0 / ppp;
    let x_pad = (rounding.clamp(0.0, 12.0) * 0.45).max(one_px);
    let x0 = r.min.x + x_pad;
    let x1 = r.max.x - x_pad;
    if x1 <= x0 {
        return;
    }
    let top_y = ui_theme::snap_px(r.min.y + one_px * 1.5, ppp);
    let bot_y = ui_theme::snap_px(r.max.y - one_px * 1.5, ppp);
    if bot_y <= top_y {
        return;
    }
    if tier == 0 {
        painter.rect_filled(
            Rect::from_min_max(egui::pos2(x0, top_y), egui::pos2(x1, top_y + one_px)),
            CornerRadius::ZERO,
            colors.inner_shadow,
        );
        let catch = Color32::from_rgba_unmultiplied(
            colors.top_highlight.r(),
            colors.top_highlight.g(),
            colors.top_highlight.b(),
            colors.top_highlight.a() >> 1,
        );
        painter.rect_filled(
            Rect::from_min_max(egui::pos2(x0, bot_y), egui::pos2(x1, bot_y + one_px)),
            CornerRadius::ZERO,
            catch,
        );
    } else {
        painter.rect_filled(
            Rect::from_min_max(egui::pos2(x0, top_y), egui::pos2(x1, top_y + one_px)),
            CornerRadius::ZERO,
            colors.top_highlight,
        );
        painter.rect_filled(
            Rect::from_min_max(egui::pos2(x0, bot_y), egui::pos2(x1, bot_y + one_px)),
            CornerRadius::ZERO,
            colors.inner_shadow,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn finish_no_alloc_panel_slot(
    ui: &Ui,
    slot: egui::layers::ShapeIdx,
    rect: Rect,
    fill: Color32,
    colors: &MkvHudColors,
    tier: u8,
    ppp: f32,
) {
    let r = ui_theme::snap_rect_px(rect, ppp);
    let painter = ui.painter();
    painter.set(
        slot,
        Shape::Rect(RectShape::new(
            r,
            CornerRadius::ZERO,
            fill,
            Stroke::new(1.0 / ppp, colors.border),
            egui::StrokeKind::Inside,
        )),
    );
    paint_mkv_elevation_edges_ppp(painter, r, colors, tier, 0.0, ppp);
}

/// Renders the egui "Open subtitles from video (MKV)" dialog inside an [`egui::Window`] that
/// closes cleanly via the window X button, the Cancel button, or the `Esc` key.
pub fn show_mkv_import_window(
    ctx: &egui::Context,
    open: &mut bool,
    state: &mut MkvImportDialogState,
    catalog: &Catalog,
) -> MkvImportAction {
    let win_id = egui::Id::unique("hlouis_mkv_import_window");
    let open_t = ui_theme::eval_modal_open_spring(ctx, win_id, *open);
    if !*open {
        return MkvImportAction::None;
    }
    let title = catalog
        .get("mkv-import-title")
        .unwrap_or("Open Subtitles from Video (MKV)");
    let global_style = ctx.global_style();
    let colors = mkv_hud_colors(&global_style.visuals);
    let shadow_alpha = if colors.is_dark { 80 } else { 36 };
    let win_frame = egui::Frame::NONE
        .fill(global_style.visuals.window_fill)
        .stroke(Stroke::new(1.0, colors.border))
        .corner_radius(CornerRadius::same(6))
        .shadow(egui::Shadow {
            offset: [0, 6],
            blur: 16,
            spread: 0,
            color: Color32::from_black_alpha(shadow_alpha),
        })
        .inner_margin(Margin::same(10));

    // W22 K2: under the app caption bar.
    let screen = ui_theme::modal::client_rect(ctx);
    let has_screen = screen.is_finite() && screen.width() > 0.0 && screen.height() > 0.0;
    // Window sizes exclude the frame, title bar and resize border.
    let max_size = (ui_theme::modal::clamped_modal_max_size(screen) - Vec2::new(24.0, 54.0))
        .max(Vec2::splat(1.0));
    let def_size = Vec2::new(780.0, 500.0).min(max_size);
    let ppp = ctx.pixels_per_point();
    let raw_pos = if has_screen {
        ui_theme::clamp_window_pos(screen, screen.center() - def_size * 0.5, def_size)
    } else {
        egui::pos2(60.0, 60.0)
    };
    let snap_pos = egui::pos2(
        ui_theme::snap_px(raw_pos.x, ppp),
        ui_theme::snap_px(raw_pos.y, ppp),
    );

    let mut action = MkvImportAction::None;
    let mut still_open = *open;
    let resp = egui::Window::new(title)
        .id(win_id)
        .open(&mut still_open)
        .collapsible(false)
        .resizable(true)
        .fade_in(false)
        .default_pos(snap_pos)
        .default_size(def_size)
        .max_size(max_size)
        .constrain_to(screen)
        .frame(win_frame)
        .show(ctx, |ui| {
            if open_t < 0.999 {
                ui.multiply_opacity(0.65 + 0.35 * open_t);
            }
            action = show_mkv_import_dialog(ui, state, catalog);
        });
    if let Some(inner) = resp {
        paint_mkv_elevation_edges_ppp(
            &ctx.layer_painter(inner.response.layer_id),
            inner.response.rect,
            &colors,
            3,
            6.0,
            ppp.clamp(0.5, 16.0),
        );
    }
    if !still_open {
        *open = false;
        if state.in_progress {
            state.cancel_flag.store(true, Ordering::Relaxed);
        }
        if action == MkvImportAction::None {
            action = MkvImportAction::Close;
        }
    } else if matches!(
        action,
        MkvImportAction::Close | MkvImportAction::ImportSelected { .. }
    ) {
        *open = false;
    }
    action
}

#[inline]
fn show_mkv_warning_banner(
    ui: &mut Ui,
    colors: &MkvHudColors,
    ppp: f32,
    message: &str,
    strong: bool,
) {
    let warn_col = ui.visuals().warn_fg_color;
    let border_col = Color32::from_rgba_unmultiplied(
        warn_col.r(),
        warn_col.g(),
        warn_col.b(),
        if colors.is_dark { 160 } else { 190 },
    );
    let blend_den = if colors.is_dark { 10 } else { 8 };
    let fill_col = blend_color(colors.card_bg, warn_col, 1, blend_den);
    let frame = egui::Frame::NONE
        .fill(fill_col)
        .stroke(Stroke::new(1.0 / ppp, border_col))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::symmetric(8, 5));
    let resp = frame.show(ui, |ui| {
        ui.set_width(ui.available_width().max(1.0));
        let mut text = egui::RichText::new(message).color(warn_col);
        if strong {
            text = text.strong();
        }
        ui.add(egui::Label::new(text).wrap());
    });
    paint_mkv_elevation_edges_ppp(ui.painter(), resp.response.rect, colors, 2, 3.0, ppp);
}

/// Renders the egui "Open subtitles from video (MKV)" dialog.
#[allow(clippy::too_many_lines)]
pub fn show_mkv_import_dialog(
    ui: &mut Ui,
    state: &mut MkvImportDialogState,
    catalog: &Catalog,
) -> MkvImportAction {
    let mut action = MkvImportAction::None;
    let popup_was_open = egui::Popup::is_any_open(ui.ctx());
    let colors = mkv_hud_colors(ui.visuals());
    let ppp = ui.ctx().pixels_per_point().clamp(0.5, 16.0);

    // Top Cyber-HUD Tier 2 header + filter bar card (zero child Ui scopes / heap allocs).
    let total_avail_w = ui.available_width().max(1.0);
    let hdr_bg = ui.painter().add(Shape::Noop);
    let hdr_top = ui.cursor().min;
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.add_space(6.0);
        let tick_y = ui.cursor().top() + 3.0;
        let (_, tick_r) = ui.allocate_space(Vec2::new(4.0, 18.0));
        if ui.is_rect_visible(tick_r) {
            let bar = ui_theme::snap_rect_px(
                Rect::from_min_size(egui::pos2(tick_r.min.x, tick_y), Vec2::new(3.0, 16.0)),
                ppp,
            );
            ui.painter()
                .rect_filled(bar, CornerRadius::ZERO, colors.accent);
        }
        ui.heading(
            catalog
                .get("mkv-import-title")
                .unwrap_or("Open Subtitles from Video (MKV)"),
        );
    });

    // Filter bar
    let filter_label = catalog
        .get("mkv-import-filter")
        .unwrap_or("Filter by language or title...");
    let filtering = ui
        .horizontal_wrapped(|ui| {
            ui.add_space(6.0);
            ui.spacing_mut().text_edit_width = (total_avail_w * 0.35).min(280.0);
            let label_resp = ui.label(filter_label);
            let edit_resp = ui.text_edit_singleline(&mut state.filter_text);
            ui.ctx().accesskit_node_builder(edit_resp.id, |builder| {
                builder.set_label(filter_label);
                builder.push_labelled_by(label_resp.id.accesskit_id());
            });
            ui.label(state.track_count_text(catalog));
            edit_resp.has_focus() || edit_resp.lost_focus()
        })
        .inner;

    // Progress + Cancel bar when reading
    if state.in_progress {
        ui.add_space(3.0);
        ui.horizontal(|ui| {
            ui.add_space(6.0);
            let bar_w = (total_avail_w - 112.0).max(160.0);
            let pb_resp = ui.add(
                ProgressBar::new(state.progress.clamp(0.0, 1.0))
                    .desired_width(bar_w)
                    .show_percentage(),
            );
            ui.ctx().accesskit_node_builder(pb_resp.id, |builder| {
                builder.set_label(
                    catalog
                        .get("mkv-import-title")
                        .unwrap_or("Open Subtitles from Video (MKV)"),
                );
            });
            if ui
                .button(catalog.get("btn-cancel").unwrap_or("Cancel"))
                .clicked()
            {
                state.cancel_flag.store(true, Ordering::Relaxed);
                action = MkvImportAction::CancelReading;
            }
        });
    }
    ui.add_space(4.0);
    let hdr_rect = Rect::from_min_max(
        hdr_top,
        egui::pos2(hdr_top.x + total_avail_w, ui.cursor().min.y),
    );
    finish_no_alloc_panel_slot(ui, hdr_bg, hdr_rect, colors.card_bg, &colors, 2, ppp);

    ui.add_space(6.0);

    state.sync_row_label_cache(catalog);
    state.sync_filter_cache();

    let mut toggle_track: Option<u64> = None;
    let mut focus_track: Option<u64> = None;
    let mut double_click_import: Option<u64> = None;

    let filter_active = !state.filter_text.is_empty();
    let visible_count = if filter_active {
        state.cached_filter_indices.len()
    } else {
        state.picker.rows().len()
    };
    let row_height =
        ui.spacing().interact_size.y.max(
            ui.text_style_height(&egui::TextStyle::Button) + 2.0 * ui.spacing().button_padding.y,
        );
    let mut keyboard_import = false;
    let mut scroll_to = None;
    if ui.is_enabled()
        && !popup_was_open
        && !filtering
        && !state.in_progress
        && visible_count != 0
        && ui.memory(|m| m.focused().is_none_or(|id| Some(id) == state.list_focus_id))
    {
        use egui::Key;
        let key = ui.input_mut(|i| {
            [Key::ArrowDown, Key::ArrowUp, Key::Space, Key::Enter]
                .into_iter()
                .find(|&key| i.consume_key(egui::Modifiers::NONE, key))
        });
        if let Some(key) = key {
            let row_at = |i: usize| {
                &state.picker.rows()[if filter_active {
                    state.cached_filter_indices[i]
                } else {
                    i
                }]
            };
            let current =
                (0..visible_count).find(|&i| Some(row_at(i).track_number) == state.focused_track);
            if matches!(key, Key::ArrowDown | Key::ArrowUp) {
                ui.memory_mut(|m| m.move_focus(egui::FocusDirection::None));
                let next = if key == Key::ArrowDown {
                    current.map_or(0, |i| (i + 1).min(visible_count - 1))
                } else {
                    current.map_or(visible_count - 1, |i| i.saturating_sub(1))
                };
                focus_track = Some(row_at(next).track_number);
                scroll_to = Some(next);
            } else if key == Key::Space {
                if let Some(row) = current.map(row_at).filter(|row| row.selectable) {
                    toggle_track = Some(row.track_number);
                }
            } else {
                keyboard_import = true;
            }
        }
    }
    let bitmap_fallback = catalog
        .get("mkv-import-bitmap-disabled")
        .unwrap_or("Bitmap track unsupported");
    let encrypted_fallback = if catalog.locale() == Locale::Vi {
        "Không thể nhập track Matroska đã mã hóa"
    } else {
        "Encrypted Matroska track cannot be imported"
    };
    let disabled_reason_for = |row: &TrackPickerRow| {
        if row.unselectable_reason.as_deref().is_some_and(|r| {
            r.as_bytes()
                .windows(9)
                .any(|w| w.eq_ignore_ascii_case(b"encrypted"))
        }) {
            encrypted_fallback
        } else if matches!(row.codec, mkv_subs::SubtitleCodec::UnsupportedImage(_)) {
            bitmap_fallback
        } else {
            catalog
                .get("mkv-import-unsupported-codec")
                .unwrap_or("Unsupported subtitle format")
        }
    };
    let select_prefix = catalog.get("mkv-import-select-prefix").unwrap_or("Select");

    // Reserve the actual footer and mode controls before sizing the two scroll panes.
    let list_height = (ui_theme::modal::client_rect(ui.ctx()).bottom() - ui.cursor().top() - 155.0)
        .clamp(48.0, 260.0);
    let list_col_w = (total_avail_w * 0.64).min(520.0);
    let small_list_h = if visible_count <= 8 {
        let row_spacing = ui.spacing().item_spacing.y;
        #[allow(clippy::cast_precision_loss)]
        Some(
            ((visible_count.max(1) as f32) * (row_height + row_spacing))
                .max(96.0)
                .min(list_height),
        )
    } else {
        None
    };

    let list_bg = ui.painter().add(Shape::Noop);
    let prev_bg = ui.painter().add(Shape::Noop);
    let (mut list_outer_rect, mut prev_outer_rect) = (Rect::NOTHING, Rect::NOTHING);

    ui.allocate_ui_with_layout(
        Vec2::new(total_avail_w, ui.spacing().interact_size.y),
        egui::Layout::left_to_right(egui::Align::Min),
        |ui| {
            // Left: virtualized complete track list in a Tier 0 recessed well (no 32-track cap).
            let list_start = ui.cursor().min;
            let inner_w = (list_col_w - 8.0).max(1.0);
            let list_resp = ui.vertical(|ui| {
                ui.set_min_width(inner_w);
                ui.set_max_width(inner_w);
                ui.add_space(4.0);
                let mut track_scroll = ScrollArea::vertical()
                    .id_salt("mkv_track_list")
                    .max_height(list_height)
                    .min_scrolled_height(list_height.min(64.0));
                if let Some(index) = scroll_to {
                    let offset = index as f32 * (row_height + ui.spacing().item_spacing.y);
                    track_scroll = track_scroll.vertical_scroll_offset(
                        (offset - (list_height - row_height) * 0.5).max(0.0),
                    );
                }
                if let Some(desired_h) = small_list_h {
                    ui.set_min_height(desired_h);
                    track_scroll = track_scroll.min_scrolled_height(desired_h);
                }
                track_scroll.show_rows(ui, row_height, visible_count, |ui, range| {
                    ui.spacing_mut().interact_size.y = row_height;
                    let rows = state.picker.rows();
                    for vis_idx in range {
                        let row_idx = if filter_active {
                            state.cached_filter_indices[vis_idx]
                        } else {
                            vis_idx
                        };
                        let row = &rows[row_idx];
                        let label = &state.cached_row_labels[row_idx];
                        ui.horizontal(|ui| {
                            let mut checked = row.selected;
                            let cb = ui
                                .add_enabled(row.selectable, egui::Checkbox::new(&mut checked, ""));
                            if cb.changed() {
                                toggle_track = Some(row.track_number);
                            }
                            let is_focused = state.focused_track == Some(row.track_number);
                            let resp = ui.add(
                                egui::Button::selectable(is_focused, label.as_str()).truncate(),
                            );
                            if cb.has_focus() || resp.has_focus() {
                                state.list_focus_id =
                                    Some(if cb.has_focus() { cb.id } else { resp.id });
                            }
                            if resp.clicked() {
                                focus_track = Some(row.track_number);
                            }
                            if resp.double_clicked() && row.selectable && !state.in_progress {
                                double_click_import = Some(row.track_number);
                            }
                            let disabled_reason = if row.selectable {
                                None
                            } else {
                                Some(disabled_reason_for(row))
                            };
                            if resp.hovered() {
                                resp.clone().on_hover_ui(|ui| {
                                    ui.label(label);
                                    if let Some(reason) = disabled_reason {
                                        ui.weak(reason);
                                    }
                                });
                            }
                            // Zero-cost when AccessKit is disabled: closure only runs when enabled.
                            ui.ctx().accesskit_node_builder(cb.id, |builder| {
                                builder.set_label(format!("{select_prefix} {label}"));
                                if let Some(reason) = disabled_reason {
                                    builder.set_description(reason);
                                }
                            });
                            if let Some(reason) = disabled_reason {
                                ui.ctx().accesskit_node_builder(resp.id, |builder| {
                                    builder.set_description(reason);
                                });
                            }
                        });
                    }
                });
                ui.add_space(4.0);
            });
            list_outer_rect = Rect::from_min_max(
                list_start,
                egui::pos2(list_start.x + inner_w, list_resp.response.rect.max.y),
            );

            ui.add_space(6.0);

            // Right: 5-line preview in a Tier 0 recessed well (skip ScrollArea overhead when idle).
            let prev_start = ui.cursor().min;
            let prev_inner_w = ui.available_width().clamp(1.0, 360.0);
            let prev_resp = ui.vertical(|ui| {
                ui.set_min_width(prev_inner_w);
                ui.set_max_width(prev_inner_w);
                ui.add_space(4.0);
                ui.strong(
                    catalog
                        .get("mkv-import-preview-heading")
                        .unwrap_or("Preview (first 5 lines)"),
                );
                ui.add_space(2.0);
                let focused_row = state
                    .focused_track
                    .and_then(|tn| state.picker.rows().iter().find(|r| r.track_number == tn));
                if let Some(row) = focused_row {
                    egui::ScrollArea::both()
                        .id_salt("mkv_track_preview")
                        .min_scrolled_height(16.0)
                        .max_height((list_height - 32.0).max(16.0))
                        .show(ui, |ui| {
                            if !row.selectable {
                                ui.weak(disabled_reason_for(row));
                            } else if row.preview_lines.is_empty() {
                                ui.weak(
                                    catalog
                                        .get("mkv-import-preview-empty")
                                        .unwrap_or("(No preview loaded yet)"),
                                );
                            } else {
                                for line in row.preview_lines.iter().take(5) {
                                    ui.monospace(line);
                                }
                            }
                            let warnings = state.picker.preview_warnings(row.track_number);
                            for warn in warnings {
                                ui.colored_label(ui.visuals().warn_fg_color, warn);
                            }
                        });
                } else {
                    ui.weak(
                        catalog
                            .get("mkv-import-preview-select")
                            .unwrap_or("Select a track to preview."),
                    );
                }
                ui.add_space(4.0);
            });
            prev_outer_rect = Rect::from_min_max(
                prev_start,
                egui::pos2(prev_start.x + prev_inner_w, prev_resp.response.rect.max.y),
            );
        },
    );
    let shared_h = list_outer_rect.height().max(prev_outer_rect.height());
    list_outer_rect.max.y = list_outer_rect.min.y + shared_h;
    prev_outer_rect.max.y = prev_outer_rect.min.y + shared_h;
    finish_no_alloc_panel_slot(
        ui,
        list_bg,
        list_outer_rect,
        colors.well_bg,
        &colors,
        0,
        ppp,
    );
    finish_no_alloc_panel_slot(
        ui,
        prev_bg,
        prev_outer_rect,
        colors.well_bg,
        &colors,
        0,
        ppp,
    );

    if let Some(tn) = toggle_track {
        state.picker.toggle_select(tn);
        state.status_warning = None;
        state.import_warnings.clear();
    }

    ui.add_space(6.0);

    // Multi-track mode selection inside Tier 2 Cyber-HUD card (zero child Ui overhead)
    let prev_mode = state.multi_mode;
    let mode_bg = ui.painter().add(Shape::Noop);
    let mode_top = ui.cursor().min;
    ui.add_space(3.0);
    ui.horizontal_wrapped(|ui| {
        ui.add_space(6.0);
        ui.radio_value(
            &mut state.multi_mode,
            MultiTrackMode::MergeSeparateStyles,
            catalog
                .get("mkv-import-merge")
                .unwrap_or("Merge selected tracks into one script"),
        );
        ui.radio_value(
            &mut state.multi_mode,
            MultiTrackMode::SeparateScripts,
            catalog
                .get("mkv-import-separate")
                .unwrap_or("Open selected tracks separately"),
        );
    });
    if state.multi_mode != prev_mode {
        state.status_warning = None;
        state.import_warnings.clear();
    }
    ui.add_space(3.0);
    let mode_rect = Rect::from_min_max(
        mode_top,
        egui::pos2(mode_top.x + total_avail_w, ui.cursor().min.y),
    );
    finish_no_alloc_panel_slot(ui, mode_bg, mode_rect, colors.card_bg, &colors, 2, ppp);

    let selected_count = state
        .picker
        .rows()
        .iter()
        .filter(|r| r.selected && r.selectable)
        .count();
    let over_separate_limit =
        state.multi_mode == MultiTrackMode::SeparateScripts && selected_count > MAX_SEPARATE_TRACKS;
    let live_grid_err = state.live_grid_conflict();
    if let Some(tn) = double_click_import.filter(|_| !over_separate_limit) {
        state.focused_track = Some(tn);
        action = MkvImportAction::ImportSelected {
            track_numbers: vec![tn],
            mode: state.multi_mode,
        };
    } else if let Some(tn) = focus_track {
        state.focused_track = Some(tn);
        if action == MkvImportAction::None
            && state
                .picker
                .rows()
                .iter()
                .any(|r| r.track_number == tn && r.selectable)
        {
            action = MkvImportAction::RequestPreview(tn);
        }
    }

    if selected_count > 1 {
        let mut selected_desc = catalog
            .get("mkv-import-selected-tracks")
            .unwrap_or("Selected tracks: ")
            .to_owned();
        if !selected_desc.ends_with(' ') {
            selected_desc.push(' ');
        }
        let mut first = true;
        for r in state
            .picker
            .rows()
            .iter()
            .filter(|r| r.selected && r.selectable)
        {
            if !first {
                selected_desc.push_str(", ");
            }
            first = false;
            let _ = write!(selected_desc, "#{}", r.track_number);
            if !r.language.is_empty() {
                let _ = write!(selected_desc, " ({})", r.language);
            }
        }
        ui.add(egui::Label::new(egui::RichText::new(selected_desc).weak()).truncate());
        if over_separate_limit {
            ui.colored_label(
                ui.visuals().warn_fg_color,
                separate_track_limit_message(catalog),
            );
        } else if state.multi_mode == MultiTrackMode::SeparateScripts {
            ui.colored_label(
                ui.visuals().warn_fg_color,
                catalog.get("mkv-import-separate-multi-hint").unwrap_or(
                    "Separate mode loads the first selected track into this document and replaces Secondary Subtitle with the second track.",
                ),
            );
        }
    }

    if let Some(ref grid_err) = live_grid_err {
        let warn_text = state.grid_conflict_message(grid_err, catalog);
        show_mkv_warning_banner(ui, &colors, ppp, warn_text, true);
    } else if let Some(ref warn) = state.status_warning {
        show_mkv_warning_banner(ui, &colors, ppp, warn, false);
    }
    if !state.import_warnings.is_empty() {
        egui::ScrollArea::vertical()
            .id_salt("mkv_import_warnings")
            .max_height(72.0)
            .show(ui, |ui| {
                for warn in &state.import_warnings {
                    ui.colored_label(ui.visuals().warn_fg_color, warn);
                }
            });
    }

    let enabled =
        selected_count > 0 && !state.in_progress && !over_separate_limit && live_grid_err.is_none();
    let ok_prefix = catalog.get("btn-ok").unwrap_or("OK");
    let ok_lbl = state.ok_button_text(ok_prefix, selected_count);
    let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
    let [ok_clicked, cancel_clicked] =
        ui_theme::dialog_footer_buttons(ui, [(ok_lbl, enabled, true), (cancel_lbl, true, false)]);
    if ok_clicked || (keyboard_import && enabled) {
        action = MkvImportAction::ImportSelected {
            track_numbers: state.picker.selected_track_numbers(),
            mode: state.multi_mode,
        };
    } else if cancel_clicked {
        if state.in_progress {
            state.cancel_flag.store(true, Ordering::Relaxed);
            action = MkvImportAction::CancelReading;
        } else {
            action = MkvImportAction::Close;
        }
    }

    if action == MkvImportAction::None
        && ui_theme::modal::consume_dialog_key(ui, popup_was_open, egui::Key::Escape)
    {
        if state.in_progress {
            state.cancel_flag.store(true, Ordering::Relaxed);
            action = MkvImportAction::CancelReading;
        } else {
            action = MkvImportAction::Close;
        }
    }

    action
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::Harness;
    use egui_kittest::kittest::{NodeT as _, Queryable};
    use i18n_catalog::Locale;
    use mkv_import::import_tracks;
    use mkv_subs::list_tracks;
    use std::cell::RefCell;
    use std::io::Cursor;
    use std::rc::Rc;
    use theme::{BaseTheme, ThemeSpec};
    use ui_theme::{FontConfig, ThemeController};

    fn ebml_vint_size(len: usize) -> Vec<u8> {
        if len < 0x7F {
            vec![0x80 | u8::try_from(len).expect("vint1")]
        } else if len < 0x3FFF {
            let v = u16::try_from(len).expect("vint2") | 0x4000;
            v.to_be_bytes().to_vec()
        } else {
            let v = u32::try_from(len).expect("vint4") | 0x1000_0000;
            v.to_be_bytes().to_vec()
        }
    }

    fn ebml_elem(id: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(id.len() + 4 + payload.len());
        out.extend_from_slice(id);
        out.extend_from_slice(&ebml_vint_size(payload.len()));
        out.extend_from_slice(payload);
        out
    }

    fn build_synthetic_mkv_with_68_sub_tracks() -> Vec<u8> {
        let mut tracks_payload = Vec::new();
        for idx in 1u8..=68u8 {
            let mut te = Vec::new();
            te.extend_from_slice(&ebml_elem(&[0xD7], &[idx])); // TrackNumber
            te.extend_from_slice(&ebml_elem(&[0x83], &[0x11])); // TrackType = 17 (Subtitle)
            let codec = if idx <= 64 {
                b"S_TEXT/UTF8".as_slice()
            } else {
                b"S_HDMV/PGS".as_slice()
            };
            te.extend_from_slice(&ebml_elem(&[0x86], codec)); // CodecID
            let lang = if idx % 2 == 0 { b"vie" } else { b"eng" };
            te.extend_from_slice(&ebml_elem(&[0x22, 0xB5, 0x9C], lang)); // Language
            let name = format!("Track {idx}");
            te.extend_from_slice(&ebml_elem(&[0x53, 0x6E], name.as_bytes())); // Name
            if idx == 1 {
                te.extend_from_slice(&ebml_elem(&[0x88], &[1])); // FlagDefault
            }
            tracks_payload.extend_from_slice(&ebml_elem(&[0xAE], &te));
        }

        let tracks_elem = ebml_elem(&[0x16, 0x54, 0xAE, 0x6B], &tracks_payload);
        // Add one Cluster (0x1F43B675) with one SimpleBlock for track 1 so track 1 has 1 event,
        // while track 2 has 0 events (testing non-silent warning).
        let mut simple_block = vec![0x81, 0x00, 0x00, 0x00]; // track 1, tc 0, flags 0
        simple_block.extend_from_slice(b"Hello from track 1");
        let mut cluster_payload = Vec::new();
        cluster_payload.extend_from_slice(&ebml_elem(&[0xE7], &[0x00])); // Timecode 0
        cluster_payload.extend_from_slice(&ebml_elem(&[0xA3], &simple_block));
        let cluster_elem = ebml_elem(&[0x1F, 0x43, 0xB6, 0x75], &cluster_payload);

        let mut seg_payload = Vec::new();
        seg_payload.extend_from_slice(&tracks_elem);
        seg_payload.extend_from_slice(&cluster_elem);

        let ebml_hdr = ebml_elem(&[0x1A, 0x45, 0xDF, 0xA3], &ebml_elem(&[0x42, 0x86], &[1]));
        let seg = ebml_elem(&[0x18, 0x53, 0x80, 0x67], &seg_payload);
        let mut mkv = Vec::new();
        mkv.extend_from_slice(&ebml_hdr);
        mkv.extend_from_slice(&seg);
        mkv
    }

    #[test]
    fn handles_68_subtitle_tracks_zero_event_warning_and_all_3_themes() {
        let mkv = build_synthetic_mkv_with_68_sub_tracks();
        let tracks = list_tracks(Cursor::new(&mkv)).expect("list_tracks");
        assert_eq!(
            tracks.len(),
            68,
            "must list all 68 tracks with no 32-track cap"
        );

        let picker = TrackPickerModel::from_tracks(&tracks);
        assert_eq!(picker.rows().len(), 68);
        // Tracks 65..=68 are PGS bitmap -> disabled with reason
        for row in &picker.rows()[64..68] {
            assert!(!row.selectable);
            assert!(row.unselectable_reason.is_some());
        }

        // Import track 2 (0 events) -> must surface non-silent warning!
        let mut state = MkvImportDialogState::from_picker(picker);
        let out_empty = import_tracks(Cursor::new(&mkv), &[2], MultiTrackMode::SeparateScripts);
        assert!(out_empty.is_err());
        let cat_vi = Catalog::for_locale(Locale::Vi);
        state.record_import_result(out_empty.as_ref(), &cat_vi);
        assert!(state.status_warning.is_some());

        // Render in all 3 themes (Light, Dark, EyeComfort) with egui_kittest
        let themes = [
            ThemeSpec::Light,
            ThemeSpec::Dark,
            ThemeSpec::AquaSplash,
            ThemeSpec::EyeComfort {
                base: BaseTheme::Dark,
                strength: 60,
            },
        ];
        for spec in themes {
            let theme_ctl = ThemeController::new(spec, FontConfig::default());
            let mut inited = false;
            let cat = Catalog::for_locale(Locale::En);
            let mut st = state.clone();
            let builder = Harness::builder().with_accessibility_check(false);
            let mut harness = builder.build_ui(move |ui| {
                if !inited {
                    theme_ctl.install_fonts(ui.ctx());
                    theme_ctl.apply_style(ui.ctx());
                    inited = true;
                }
                let _ = show_mkv_import_dialog(ui, &mut st, &cat);
            });
            harness.run();
        }
    }

    #[test]
    fn incompatible_grid_message_names_tracks_and_gives_a_safe_next_step() {
        let err = ImportError::IncompatibleAssGrid {
            first: 12,
            second: 23,
            key: "LayoutResX",
        };
        for (locale, action) in [(Locale::En, "one at a time"), (Locale::Vi, "từng rãnh")] {
            let mut state = MkvImportDialogState::default();
            state.record_import_result(Err(&err), &Catalog::for_locale(locale));
            let warning = state.status_warning.expect("visible conflict warning");
            for part in ["12", "23", "LayoutResX", action] {
                assert!(warning.contains(part), "{warning}");
            }
        }
    }

    #[test]
    fn non_zero_event_error_does_not_prepend_zero_events_message() {
        let mut state = MkvImportDialogState::default();
        let cat = Catalog::for_locale(Locale::En);
        let err = ImportError::UnsupportedImageTrack {
            track: 65,
            codec: "S_HDMV/PGS".to_owned(),
        };
        state.record_import_result(Err(&err), &cat);
        let warn = state.status_warning.expect("warning");
        assert!(warn.contains("S_HDMV/PGS"));
        assert!(!warn.contains("0 subtitle events"));
    }

    #[test]
    fn separate_empty_docs_surfaces_zero_events_warning() {
        let mut state = MkvImportDialogState::default();
        let cat = Catalog::for_locale(Locale::En);
        let out = ImportOutput::Separate(Vec::new());
        state.record_import_result(Ok(&out), &cat);
        assert!(state.status_warning.is_some());
    }

    #[test]
    fn case_insensitive_filter_matches_language_name_codec_and_vietnamese_unicode() {
        let row = TrackPickerRow {
            display_index: 1,
            track_number: 1,
            codec_id: std::borrow::Cow::Borrowed("S_TEXT/ASS"),
            codec: mkv_subs::SubtitleCodec::Ass,
            language: std::borrow::Cow::Borrowed("VIE"),
            name: "Tiếng Việt Signs".to_owned(),
            is_default: true,
            is_forced: false,
            event_count: Some(10),
            preview_lines: Vec::new(),
            selectable: true,
            unselectable_reason: None,
            selected: true,
        };
        assert!(row_matches_filter(&row, "vie"));
        assert!(row_matches_filter(&row, "signs"));
        assert!(row_matches_filter(&row, "ass"));
        assert!(row_matches_filter(&row, "tiếng"));
        assert!(row_matches_filter(&row, "việt"));
        assert!(!row_matches_filter(&row, "jpn"));
    }

    #[test]
    fn dialog_closes_cleanly_via_window_x_cancel_button_and_esc() {
        let mkv = build_synthetic_mkv_with_68_sub_tracks();
        let tracks = list_tracks(Cursor::new(&mkv)).expect("list_tracks");
        let base_state = MkvImportDialogState::from_picker(TrackPickerModel::from_tracks(&tracks));

        // (a) Window X button
        {
            let open = Rc::new(RefCell::new(true));
            let last_action = Rc::new(RefCell::new(MkvImportAction::None));
            let open_c = Rc::clone(&open);
            let act_c = Rc::clone(&last_action);
            let mut st = base_state.clone();
            let cat = Catalog::for_locale(Locale::En);
            let mut harness = Harness::builder()
                .with_size(egui::vec2(820.0, 540.0))
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    let mut is_open = *open_c.borrow();
                    let act = show_mkv_import_window(ui.ctx(), &mut is_open, &mut st, &cat);
                    *open_c.borrow_mut() = is_open;
                    if act != MkvImportAction::None {
                        *act_c.borrow_mut() = act;
                    }
                });
            harness.run();
            assert!(*open.borrow(), "dialog should start open");
            harness
                .get_by_role_and_label(egui::accesskit::Role::Button, "Close window")
                .click();
            harness.run();
            assert!(!*open.borrow(), "Window X button must close the dialog");
            assert_eq!(*last_action.borrow(), MkvImportAction::Close);
        }

        // (b) Close/Cancel button
        {
            let open = Rc::new(RefCell::new(true));
            let last_action = Rc::new(RefCell::new(MkvImportAction::None));
            let open_c = Rc::clone(&open);
            let act_c = Rc::clone(&last_action);
            let mut st = base_state.clone();
            let cat = Catalog::for_locale(Locale::En);
            let cancel_label = cat.get("btn-cancel").unwrap_or("Cancel").to_owned();
            let mut harness = Harness::builder()
                .with_size(egui::vec2(820.0, 540.0))
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    let mut is_open = *open_c.borrow();
                    let act = show_mkv_import_window(ui.ctx(), &mut is_open, &mut st, &cat);
                    *open_c.borrow_mut() = is_open;
                    if act != MkvImportAction::None {
                        *act_c.borrow_mut() = act;
                    }
                });
            harness.run();
            harness
                .get_by_role_and_label(egui::accesskit::Role::Button, &cancel_label)
                .click();
            harness.run();
            assert!(!*open.borrow(), "Cancel button must close the dialog");
            assert_eq!(*last_action.borrow(), MkvImportAction::Close);
        }

        // (c) Esc key
        {
            let open = Rc::new(RefCell::new(true));
            let last_action = Rc::new(RefCell::new(MkvImportAction::None));
            let open_c = Rc::clone(&open);
            let act_c = Rc::clone(&last_action);
            let mut st = base_state;
            let cat = Catalog::for_locale(Locale::En);
            let mut harness = Harness::builder()
                .with_size(egui::vec2(820.0, 540.0))
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    let mut is_open = *open_c.borrow();
                    let act = show_mkv_import_window(ui.ctx(), &mut is_open, &mut st, &cat);
                    *open_c.borrow_mut() = is_open;
                    if act != MkvImportAction::None {
                        *act_c.borrow_mut() = act;
                    }
                });
            harness.run();
            harness.key_press(egui::Key::Escape);
            harness.run();
            assert!(!*open.borrow(), "Esc key must close the dialog");
            assert_eq!(*last_action.borrow(), MkvImportAction::Close);
        }
    }

    #[test]
    fn accesskit_labels_and_roles_present_for_fields_buttons_checkboxes_and_rows() {
        let mkv = build_synthetic_mkv_with_68_sub_tracks();
        let tracks = list_tracks(Cursor::new(&mkv)).expect("list_tracks");
        let mut st = MkvImportDialogState::from_picker(TrackPickerModel::from_tracks(&tracks));
        let cat = Catalog::for_locale(Locale::En);
        let filter_label = cat
            .get("mkv-import-filter")
            .unwrap_or("Filter by language or title...")
            .to_owned();
        let cancel_label = cat.get("btn-cancel").unwrap_or("Cancel").to_owned();
        let separate_label = cat
            .get("mkv-import-separate")
            .unwrap_or("Open selected tracks separately")
            .to_owned();
        let merge_label = cat
            .get("mkv-import-merge")
            .unwrap_or("Merge selected tracks into one script")
            .to_owned();
        let ok_prefix = cat.get("btn-ok").unwrap_or("OK").to_owned();
        let ok_label = format!("{ok_prefix} (1)");

        let mut harness = Harness::builder()
            .with_size(egui::vec2(820.0, 540.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let _ = show_mkv_import_dialog(ui, &mut st, &cat);
            });
        harness.run();

        // Filter text input
        let _ = harness.get_by_role_and_label(egui::accesskit::Role::TextInput, &filter_label);
        // Track checkbox and track row label
        let _ = harness.get_by_role_and_label(
            egui::accesskit::Role::CheckBox,
            "Select #1 S_TEXT/UTF8 | eng | Track 1 [Default]",
        );
        let _ = harness.get_by_label("#1 S_TEXT/UTF8 | eng | Track 1 [Default]");
        // Mode radio buttons
        let _ = harness.get_by_role_and_label(egui::accesskit::Role::RadioButton, &separate_label);
        let _ = harness.get_by_role_and_label(egui::accesskit::Role::RadioButton, &merge_label);
        // OK and Cancel buttons
        let _ = harness.get_by_role_and_label(egui::accesskit::Role::Button, &ok_label);
        let _ = harness.get_by_role_and_label(egui::accesskit::Role::Button, &cancel_label);
    }

    #[test]
    fn four_tracks_show_all_four_rows_without_scrolling() {
        let mut tracks = Vec::new();
        for idx in 1u64..=4u64 {
            tracks.push(mkv_subs::TrackInfo {
                number: idx,
                track_type: mkv_subs::TrackType::Subtitle,
                codec_id: "S_TEXT/UTF8".to_owned(),
                subtitle_codec: mkv_subs::SubtitleCodec::Srt,
                language: Some("eng".to_owned()),
                language_bcp47: None,
                name: Some(format!("Track {idx}")),
                is_default: idx == 1,
                is_forced: false,
                codec_private: None,
                encodings: Vec::new(),
            });
        }
        let mut st = MkvImportDialogState::from_picker(TrackPickerModel::from_tracks(&tracks));
        let cat = Catalog::for_locale(Locale::En);
        let mut harness = Harness::builder()
            .with_size(egui::vec2(820.0, 540.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let _ = show_mkv_import_dialog(ui, &mut st, &cat);
            });
        harness.run();

        for idx in 1u64..=4u64 {
            let suffix = if idx == 1 { " [Default]" } else { "" };
            let label = format!("#{idx} S_TEXT/UTF8 | eng | Track {idx}{suffix}");
            let node = harness.get_by_label(&label);
            let rect = node.rect();
            assert!(
                rect.height() > 0.0,
                "track {idx} should be visible without scrolling (rect={rect:?})"
            );
        }
    }

    #[test]
    fn vietnamese_locale_localizes_track_count_flags_and_checkbox_prefix() {
        let mkv = build_synthetic_mkv_with_68_sub_tracks();
        let tracks = list_tracks(Cursor::new(&mkv)).expect("list_tracks");
        let mut st = MkvImportDialogState::from_picker(TrackPickerModel::from_tracks(&tracks));
        let cat = Catalog::for_locale(Locale::Vi);
        let mut harness = Harness::builder()
            .with_size(egui::vec2(820.0, 540.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                ui.ctx()
                    .set_missing_glyph_policy(egui::MissingGlyphPolicy::Tofu);
                let _ = show_mkv_import_dialog(ui, &mut st, &cat);
            });
        harness.run();

        let _ = harness.get_by_label("(68 rãnh phụ đề)");
        assert!(
            harness
                .query_all_by_label_contains("[Mặc định]")
                .next()
                .is_some()
        );
        assert!(harness.query_by_label_contains("tracks").is_none());
        assert!(harness.query_by_label_contains("[Default]").is_none());
    }

    #[test]
    fn clicking_track_requests_preview_and_double_click_targets_unchecked_track() {
        let mkv = build_synthetic_mkv_with_68_sub_tracks();
        let tracks = list_tracks(Cursor::new(&mkv)).expect("list_tracks");
        let picker = TrackPickerModel::from_tracks(&tracks);
        let st = Rc::new(RefCell::new((
            MkvImportDialogState::from_picker(picker),
            Vec::<MkvImportAction>::new(),
        )));
        let st_ui = Rc::clone(&st);
        let cat = Catalog::for_locale(Locale::En);
        let mut h = Harness::builder()
            .with_size(egui::vec2(820.0, 540.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut g = st_ui.borrow_mut();
                let (ref mut s, ref mut actions) = *g;
                let act = show_mkv_import_dialog(ui, s, &cat);
                if act != MkvImportAction::None {
                    actions.push(act);
                }
            });
        h.run();

        // Click track 2 (unchecked by default) -> must emit RequestPreview(2).
        let row2 = h.get_by_label("#2 S_TEXT/UTF8 | vie | Track 2 [Default]");
        row2.click();
        h.run();
        assert!(
            st.borrow().1.contains(&MkvImportAction::RequestPreview(2)),
            "clicking track 2 must emit RequestPreview(2), got {:?}",
            st.borrow().1
        );

        // Double-click track 2 -> must emit ImportSelected { track_numbers: [2], .. }.
        st.borrow_mut().1.clear();
        let row2 = h.get_by_label("#2 S_TEXT/UTF8 | vie | Track 2 [Default]");
        let center = row2.rect().center();
        let raw = h.input_mut();
        raw.events.push(egui::Event::PointerMoved(center));
        for _ in 0..2 {
            raw.events.push(egui::Event::PointerButton {
                pos: center,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            });
            raw.events.push(egui::Event::PointerButton {
                pos: center,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            });
        }
        h.run();
        assert!(
            st.borrow().1.iter().any(|a| matches!(
                a,
                MkvImportAction::ImportSelected { track_numbers, .. } if track_numbers == &[2]
            )),
            "double-clicking unchecked track 2 must target [2], got {:?}",
            st.borrow().1
        );
    }

    #[test]
    fn multi_track_selection_defaults_to_merge_and_renders_import_warnings() {
        let mkv = build_synthetic_mkv_with_68_sub_tracks();
        let tracks = list_tracks(Cursor::new(&mkv)).expect("list_tracks");
        let mut picker = TrackPickerModel::from_tracks(&tracks);
        picker.toggle_select(2);
        let mut init_state = MkvImportDialogState::from_picker(picker);
        assert_eq!(init_state.multi_mode, MultiTrackMode::MergeSeparateStyles);

        let cat = Catalog::for_locale(Locale::En);
        let ok_out =
            mkv_import::import_tracks(Cursor::new(&mkv), &[1], MultiTrackMode::MergeSeparateStyles)
                .expect("import_tracks");
        init_state.record_import_result_with_warnings(
            Ok(&ok_out),
            &["Track 2: malformed timestamp clamped".to_owned()],
            &cat,
        );
        assert_eq!(
            init_state.import_warnings,
            vec!["Track 2: malformed timestamp clamped"]
        );

        let st = Rc::new(RefCell::new((init_state, Vec::<MkvImportAction>::new())));
        let st_ui = Rc::clone(&st);
        let cat_c = cat.clone();
        let mut h = Harness::builder()
            .with_size(egui::vec2(820.0, 560.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut g = st_ui.borrow_mut();
                let (ref mut s, ref mut actions) = *g;
                let act = show_mkv_import_dialog(ui, s, &cat_c);
                if act != MkvImportAction::None {
                    actions.push(act);
                }
            });
        h.run();

        assert!(
            h.query_by_label_contains("Track 2: malformed timestamp clamped")
                .is_some(),
            "warnings must be visible in MKV import UI"
        );
        assert!(
            h.query_by_label_contains("Selected tracks: #1").is_some(),
            "multi-track selection summary must display selected tracks"
        );

        let ok_lbl = st.borrow_mut().0.ok_button_text("OK", 2).to_owned();
        h.get_by_label(&ok_lbl).click();
        h.run();
        assert!(
            st.borrow().1.iter().any(|a| matches!(
                a,
                MkvImportAction::ImportSelected { track_numbers, mode }
                    if track_numbers == &[1, 2] && *mode == MultiTrackMode::MergeSeparateStyles
            )),
            "must emit all selected tracks [1, 2] losslessly, got {:?}",
            st.borrow().1
        );
        assert_eq!(st.borrow().0.selected_track_numbers(), vec![1, 2]);
    }

    #[test]
    fn in_progress_footer_cancel_and_escape_emit_cancel_reading_and_set_flag() {
        let mkv = build_synthetic_mkv_with_68_sub_tracks();
        let tracks = list_tracks(Cursor::new(&mkv)).expect("list_tracks");
        let mut base_state =
            MkvImportDialogState::from_picker(TrackPickerModel::from_tracks(&tracks));
        base_state.in_progress = true;
        base_state.progress = 0.4;

        // (a) Footer Cancel while reading -> emits CancelReading & sets cancel_flag, keeps open=true.
        {
            let open = Rc::new(RefCell::new(true));
            let last_action = Rc::new(RefCell::new(MkvImportAction::None));
            let cancel_flag = Arc::clone(&base_state.cancel_flag);
            let open_c = Rc::clone(&open);
            let act_c = Rc::clone(&last_action);
            let mut st = base_state.clone();
            let cat = Catalog::for_locale(Locale::En);
            let cancel_label = cat.get("btn-cancel").unwrap_or("Cancel").to_owned();
            let mut harness = Harness::builder()
                .with_size(egui::vec2(1024.0, 680.0))
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    let mut is_open = *open_c.borrow();
                    let act = show_mkv_import_window(ui.ctx(), &mut is_open, &mut st, &cat);
                    *open_c.borrow_mut() = is_open;
                    if act != MkvImportAction::None {
                        *act_c.borrow_mut() = act;
                    }
                });
            harness.run();
            harness.run();
            let mut cancel_btns: Vec<_> = harness
                .get_all_by_role_and_label(egui::accesskit::Role::Button, &cancel_label)
                .collect();
            assert_eq!(
                cancel_btns.len(),
                2,
                "expected inline progress Cancel and footer Cancel buttons while in_progress"
            );
            cancel_btns.pop().expect("footer cancel button").click();
            harness.run();
            assert!(cancel_flag.load(Ordering::Relaxed));
            assert_eq!(*last_action.borrow(), MkvImportAction::CancelReading);
            assert!(
                *open.borrow(),
                "CancelReading should keep window open until worker ack or close"
            );
        }

        // (b) Escape while reading -> emits CancelReading & sets cancel_flag.
        {
            let open = Rc::new(RefCell::new(true));
            let last_action = Rc::new(RefCell::new(MkvImportAction::None));
            let mut st = base_state;
            st.cancel_flag = Arc::new(AtomicBool::new(false));
            let cancel_flag = Arc::clone(&st.cancel_flag);
            let open_c = Rc::clone(&open);
            let act_c = Rc::clone(&last_action);
            let cat = Catalog::for_locale(Locale::En);
            let mut harness = Harness::builder()
                .with_size(egui::vec2(1024.0, 680.0))
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    let mut is_open = *open_c.borrow();
                    let act = show_mkv_import_window(ui.ctx(), &mut is_open, &mut st, &cat);
                    *open_c.borrow_mut() = is_open;
                    if act != MkvImportAction::None {
                        *act_c.borrow_mut() = act;
                    }
                });
            harness.run();
            harness.key_press(egui::Key::Escape);
            harness.run();
            assert!(cancel_flag.load(Ordering::Relaxed));
            assert_eq!(*last_action.borrow(), MkvImportAction::CancelReading);
        }
    }

    #[test]
    fn separate_mode_multi_track_hint_warns_about_secondary_subtitle_replacement_en_and_vi() {
        let mkv = build_synthetic_mkv_with_68_sub_tracks();
        let tracks = list_tracks(Cursor::new(&mkv)).expect("list_tracks");
        let mut st = MkvImportDialogState::from_picker(TrackPickerModel::from_tracks(&tracks));
        st.multi_mode = MultiTrackMode::SeparateScripts;
        for trk in tracks.iter().take(2) {
            if !st.picker.is_selected(trk.number) {
                st.picker.toggle_select(trk.number);
            }
        }

        let en = Catalog::for_locale(Locale::En);
        let vi = Catalog::for_locale(Locale::Vi);
        let fonts = ui_theme::build_fast_font_definitions();
        for (loc_name, cat, hint_needle) in
            [("en", en, "Secondary Subtitle"), ("vi", vi, "Phụ đề phụ")]
        {
            let summary_prefix = cat
                .get("mkv-import-selected-tracks")
                .unwrap_or("Selected tracks: ")
                .trim_end()
                .to_owned();
            let st_cell = Rc::new(RefCell::new(st.clone()));
            let st_ui = Rc::clone(&st_cell);
            let fonts_ui = fonts.clone();
            let mut inited = false;
            let mut harness = Harness::builder()
                .with_size(egui::vec2(800.0, 560.0))
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    if !inited {
                        ui.ctx().set_fonts(fonts_ui.clone());
                        inited = true;
                    }
                    let mut open = true;
                    let mut g = st_ui.borrow_mut();
                    let _ = show_mkv_import_window(ui.ctx(), &mut open, &mut g, &cat);
                });
            harness.run();
            assert!(
                harness
                    .query_by_label_contains(&format!("{summary_prefix} #1"))
                    .is_some(),
                "{loc_name}: missing selected track #1 summary"
            );
            assert!(
                harness.query_by_label_contains(hint_needle).is_some(),
                "{loc_name}: Separate-mode hint must warn about Secondary Subtitle replacement"
            );
        }
    }

    fn push_test_double_click(events: &mut Vec<egui::Event>, center: egui::Pos2) {
        events.push(egui::Event::PointerMoved(center));
        events.extend(
            [true, false, true, false].map(|pressed| egui::Event::PointerButton {
                pos: center,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            }),
        );
    }

    #[test]
    fn separate_over_capacity_disables_import_without_discarding_selection_en_and_vi() {
        use egui_kittest::kittest::NodeT;
        let mkv = build_synthetic_mkv_with_68_sub_tracks();
        let tracks = list_tracks(Cursor::new(&mkv)).expect("list tracks");
        for locale in [Locale::En, Locale::Vi] {
            let picker = TrackPickerModel::from_tracks(&tracks);
            let mut state = MkvImportDialogState::from_picker(picker);
            state.multi_mode = MultiTrackMode::SeparateScripts;
            state.picker.toggle_select(2);
            state.picker.toggle_select(3);
            let cat = Catalog::for_locale(locale);
            let ok = cat.get("btn-ok").expect("OK label");
            let ok3 = format!("{ok} (3)");
            let ok2 = format!("{ok} (2)");
            let shared = Rc::new(RefCell::new((state, Vec::new())));
            let captured = Rc::clone(&shared);
            let fonts = ui_theme::build_fast_font_definitions();
            let mut first_frame = true;
            let mut harness = Harness::builder()
                .with_size(egui::vec2(880.0, 600.0))
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    if first_frame {
                        ui.ctx().set_fonts(fonts.clone());
                        first_frame = false;
                    }
                    let (state, actions) = &mut *captured.borrow_mut();
                    let action = show_mkv_import_dialog(ui, state, &cat);
                    if matches!(action, MkvImportAction::ImportSelected { .. }) {
                        actions.push(action);
                    }
                });
            harness.run();
            let button = harness.get_by_label(&ok3);
            assert!(
                button.accesskit_node().is_disabled(),
                "{locale:?}: three Separate tracks must not be submitted"
            );
            button.click();
            harness.key_press(egui::Key::Enter);
            harness.run();
            assert!(shared.borrow().1.is_empty(), "{locale:?}: no import action");
            let notice = Catalog::for_locale(locale)
                .get("mkv-import-separate-limit")
                .expect("localized maximum-two warning")
                .to_owned();
            assert!(
                harness.query_by_label_contains(&notice).is_some(),
                "{locale:?}: preflight notice"
            );
            assert_eq!(shared.borrow().0.selected_track_numbers(), [1, 2, 3]);

            if locale == Locale::En {
                let center = harness
                    .get_by_label("#2 S_TEXT/UTF8 | vie | Track 2 [Default]")
                    .rect()
                    .center();
                push_test_double_click(&mut harness.input_mut().events, center);
                harness.run();
                assert!(
                    shared.borrow().1.is_empty(),
                    "double-click must not bypass the warning"
                );
            }

            // Switching to Merge can submit the same three without silent deselection.
            shared.borrow_mut().0.multi_mode = MultiTrackMode::MergeSeparateStyles;
            harness.run();
            let button = harness.get_by_label(&ok3);
            assert!(!button.accesskit_node().is_disabled());
            button.click();
            harness.run();
            assert_eq!(
                shared.borrow_mut().1.pop(),
                Some(MkvImportAction::ImportSelected {
                    track_numbers: vec![1, 2, 3],
                    mode: MultiTrackMode::MergeSeparateStyles,
                })
            );

            // Unticking down to two in Separate mode enables the footer again.
            let mut s = shared.borrow_mut();
            s.0.multi_mode = MultiTrackMode::SeparateScripts;
            s.0.picker.toggle_select(3);
            drop(s);
            harness.run();
            let button = harness.get_by_label(&ok2);
            assert!(!button.accesskit_node().is_disabled());
            button.click();
            harness.run();
            assert_eq!(
                shared.borrow_mut().1.pop(),
                Some(MkvImportAction::ImportSelected {
                    track_numbers: vec![1, 2],
                    mode: MultiTrackMode::SeparateScripts,
                })
            );
        }
    }

    #[test]
    fn w18_mkv_import_window_snaps_origin_and_settles_open_spring_across_dpi() {
        let mkv = build_synthetic_mkv_with_68_sub_tracks();
        let tracks = list_tracks(Cursor::new(&mkv)).expect("list_tracks");
        let cat = Catalog::for_locale(Locale::En);
        let fonts = ui_theme::build_fast_font_definitions();
        let tc = ThemeController::new(ThemeSpec::AquaSplash, FontConfig::default());

        for &ppp in &[1.0_f32, 1.25, 1.5, 2.0] {
            let ctx = egui::Context::default();
            ctx.set_fonts(fonts.clone());
            tc.apply_style(&ctx);
            ctx.set_pixels_per_point(ppp);

            let mut open = true;
            let mut st = MkvImportDialogState::from_picker(TrackPickerModel::from_tracks(&tracks));
            let mut needs_repaint = false;
            for step in 0..24 {
                let raw = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::Vec2::new(1024.0, 640.0),
                    )),
                    time: Some(f64::from(step) * 0.016),
                    ..Default::default()
                };
                let mut out = ctx.run_ui(raw, |ui| {
                    let _ = show_mkv_import_window(ui.ctx(), &mut open, &mut st, &cat);
                });
                out.textures_delta.clear();
                if step >= 18 {
                    needs_repaint = out.viewport_output[&egui::ViewportId::ROOT].repaint_delay
                        == std::time::Duration::ZERO;
                }
            }
            assert!(
                !needs_repaint,
                "MKV Import modal spring must settle with 0 idle repaints at ppp={ppp}"
            );
        }
    }

    #[test]
    fn w19_g6_filtered_keyboard_navigates_and_imports_only_text_tracks() {
        let tracks =
            list_tracks(Cursor::new(build_synthetic_mkv_with_68_sub_tracks())).expect("tracks");
        let mut picker = TrackPickerModel::from_tracks(&tracks);
        for row in picker.rows_mut() {
            row.selected = false;
        }
        let mut state = MkvImportDialogState::from_picker(picker);
        state.filter_text = "vie".into();
        let shared = Rc::new(RefCell::new((state, MkvImportAction::None)));
        let painter = Rc::clone(&shared);
        let cat = Catalog::for_locale(Locale::En);
        let mut h = Harness::builder()
            .with_size(egui::vec2(820.0, 540.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut pair = painter.borrow_mut();
                let act = show_mkv_import_dialog(ui, &mut pair.0, &cat);
                if act != MkvImportAction::None {
                    pair.1 = act;
                }
            });
        h.run();
        for (key, expected) in [
            (egui::Key::ArrowDown, 2),
            (egui::Key::ArrowDown, 4),
            (egui::Key::ArrowUp, 2),
        ] {
            h.key_press(key);
            h.run();
            assert_eq!(shared.borrow().1, MkvImportAction::RequestPreview(expected));
        }
        h.key_press(egui::Key::Space);
        h.run();
        assert_eq!(shared.borrow().0.selected_track_numbers(), [2]);
        h.key_press(egui::Key::Enter);
        h.run();
        assert_eq!(
            shared.borrow().1,
            MkvImportAction::ImportSelected {
                track_numbers: vec![2],
                mode: MultiTrackMode::MergeSeparateStyles,
            }
        );
    }

    #[test]
    fn w19_g6_bitmap_rows_and_footer_fit_a_small_high_dpi_window() {
        let mut tracks =
            list_tracks(Cursor::new(build_synthetic_mkv_with_68_sub_tracks())).expect("tracks");
        tracks.rotate_right(4);
        tracks[0].name = Some("long name ".repeat(40));
        let mut state = MkvImportDialogState::from_picker(TrackPickerModel::from_tracks(&tracks));
        let cat = Catalog::for_locale(Locale::Vi);
        let cancel = cat.get("btn-cancel").expect("cancel");
        let mut open = true;
        let mut fonts = Some(ui_theme::build_fast_font_definitions());
        let mut h = Harness::builder()
            .with_size(egui::vec2(683.0, 384.0))
            .with_pixels_per_point(2.0)
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if let Some(fonts) = fonts.take() {
                    ui.ctx().set_fonts(fonts);
                }
                let _ = show_mkv_import_window(ui.ctx(), &mut open, &mut state, &cat);
            });
        h.run();
        let footer = h.get_by_label(cancel).rect();
        assert!(
            footer.right() <= 683.0 && footer.bottom() <= 384.0,
            "footer {footer:?}"
        );
        let top = h
            .query_all_by_label_contains("#65 ")
            .next()
            .expect("first row")
            .rect();
        let next = h
            .query_all_by_label_contains("#66 ")
            .next()
            .expect("second row")
            .rect();
        assert!(
            (next.top() - top.top()).abs() <= 32.0,
            "uneven rows: {top:?} {next:?}"
        );
    }

    #[test]
    fn n17_mkv_hud_colors_eye_comfort_no_white_bypass_dark_unchanged_and_no_tier3_stripe() {
        for base in [
            theme::BaseTheme::Light,
            theme::BaseTheme::AquaSplash,
            theme::BaseTheme::Dark,
        ] {
            let pal = theme::palette(theme::ThemeSpec::EyeComfort {
                base,
                strength: 100,
            });
            let style = ui_theme::build_style(
                &pal,
                base == theme::BaseTheme::Dark,
                &ui_theme::FontConfig::default(),
            );
            let c = mkv_hud_colors(&style.visuals);
            assert!(
                c.top_highlight.b() < c.top_highlight.r(),
                "{base:?}@100: top_highlight {:?} bypassed EyeComfort warm filter",
                c.top_highlight
            );
            assert!(
                c.card_bg.b() <= c.card_bg.r(),
                "{base:?}@100: card_bg {:?} has blue > red",
                c.card_bg
            );
        }
        let dark = theme::palette(theme::ThemeSpec::Dark);
        let dark_style = ui_theme::build_style(&dark, true, &ui_theme::FontConfig::default());
        let dc = mkv_hud_colors(&dark_style.visuals);
        assert_eq!(
            dc.card_bg,
            blend_color(dark_style.visuals.window_fill, Color32::WHITE, 1, 18)
        );
        assert_eq!(
            dc.top_highlight,
            Color32::from_rgba_unmultiplied(255, 255, 255, 24)
        );
        assert_eq!(
            dc.inner_shadow,
            Color32::from_rgba_unmultiplied(0, 0, 0, 105)
        );

        // Tier-3 modal elevation edges must not paint the removed 24 dp blue top-left stripe.
        let ctx = egui::Context::default();
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            paint_mkv_elevation_edges_ppp(
                ui.painter(),
                Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(300.0, 200.0)),
                &dc,
                3,
                6.0,
                1.0,
            );
        });
        out.textures_delta.clear();
        let has_accent_stripe = out
            .shapes
            .iter()
            .any(|cs| matches!(&cs.shape, egui::Shape::Rect(r) if r.fill == dc.accent));
        assert!(
            !has_accent_stripe,
            "Tier-3 MKV elevation edges must not paint the removed 24 dp accent stripe"
        );
    }

    #[test]
    fn mkv_import_mode_toggle_clears_stale_grid_conflict_warning() {
        let mkv = build_synthetic_mkv_with_68_sub_tracks();
        let tracks = list_tracks(Cursor::new(&mkv)).expect("list_tracks");
        let mut picker = TrackPickerModel::from_tracks(&tracks);
        if !picker.is_selected(2) {
            picker.toggle_select(2);
        }
        let mut st = MkvImportDialogState::from_picker(picker);
        let cat = Catalog::for_locale(Locale::En);
        st.record_import_result(
            Err(&mkv_import::ImportError::IncompatibleAssGrid {
                first: 1,
                second: 2,
                key: "PlayResX",
            }),
            &cat,
        );
        assert!(st.status_warning.is_some());

        let separate_lbl = cat
            .get("mkv-import-separate")
            .unwrap_or("Open selected tracks separately")
            .to_owned();
        let state_rc = Rc::new(RefCell::new(st));
        let ui_state = Rc::clone(&state_rc);
        let cat_ui = cat.clone();
        let mut harness = Harness::builder()
            .with_size(egui::vec2(820.0, 540.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut g = ui_state.borrow_mut();
                let _ = show_mkv_import_dialog(ui, &mut g, &cat_ui);
            });
        harness.run();

        harness.get_by_label(&separate_lbl).click();
        harness.run();

        let final_state = state_rc.borrow();
        assert_eq!(final_state.multi_mode, MultiTrackMode::SeparateScripts);
        assert!(
            final_state.status_warning.is_none(),
            "toggling Merge -> Separate must clear stale grid-conflict warning: {:?}",
            final_state.status_warning
        );
    }

    fn mixed_playres_fixture_tracks() -> Vec<TrackInfo> {
        let ass_1080 = b"[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n";
        let ass_720 = b"[Script Info]\nScriptType: v4.00+\nPlayResX: 1280\nPlayResY: 720\n";
        vec![
            TrackInfo {
                number: 1,
                track_type: mkv_subs::TrackType::Subtitle,
                codec_id: "S_TEXT/ASS".to_owned(),
                subtitle_codec: SubtitleCodec::Ass,
                language: Some("eng".to_owned()),
                language_bcp47: None,
                name: Some("Main 1080p".to_owned()),
                is_default: true,
                is_forced: false,
                codec_private: Some(ass_1080.to_vec()),
                encodings: Vec::new(),
            },
            TrackInfo {
                number: 2,
                track_type: mkv_subs::TrackType::Subtitle,
                codec_id: "S_TEXT/ASS".to_owned(),
                subtitle_codec: SubtitleCodec::Ass,
                language: Some("vie".to_owned()),
                language_bcp47: None,
                name: Some("Sign 720p".to_owned()),
                is_default: false,
                is_forced: false,
                codec_private: Some(ass_720.to_vec()),
                encodings: Vec::new(),
            },
            TrackInfo {
                number: 3,
                track_type: mkv_subs::TrackType::Subtitle,
                codec_id: "S_TEXT/UTF8".to_owned(),
                subtitle_codec: SubtitleCodec::Srt,
                language: Some("jpn".to_owned()),
                language_bcp47: None,
                name: Some("SRT Comment".to_owned()),
                is_default: false,
                is_forced: false,
                codec_private: None,
                encodings: Vec::new(),
            },
        ]
    }

    #[test]
    fn live_mixed_playres_warns_and_disables_ok_until_mode_or_selection_compatible() {
        let tracks = mixed_playres_fixture_tracks();
        let mut st = MkvImportDialogState::from_tracks(&tracks);
        st.picker.toggle_select(2);
        assert!(matches!(
            st.live_grid_conflict(),
            Some(ImportError::IncompatibleAssGrid {
                first: 1,
                second: 2,
                key: "PlayResX"
            })
        ));

        let cat = Catalog::for_locale(Locale::En);
        let state_rc = Rc::new(RefCell::new((st, MkvImportAction::None)));
        let ui_state = Rc::clone(&state_rc);
        let cat_ui = cat.clone();
        let mut harness = Harness::builder()
            .with_size(egui::vec2(820.0, 540.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let (st, last_act) = &mut *ui_state.borrow_mut();
                let act = show_mkv_import_dialog(ui, st, &cat_ui);
                if act != MkvImportAction::None {
                    *last_act = act;
                }
            });
        harness.run();

        // Mixed-PlayRes warning appears live before any OK click, and OK is disabled + Enter blocked.
        assert!(
            harness.query_by_label_contains("PlayResX").is_some(),
            "live grid conflict warning should render immediately"
        );
        let ok_btn = harness.get_by_label("OK (2)");
        assert!(
            ok_btn.accesskit_node().is_disabled(),
            "OK must be disabled when selected ASS tracks have mixed PlayRes"
        );
        ok_btn.click();
        harness.key_press(egui::Key::Enter);
        harness.run();
        assert_eq!(state_rc.borrow().1, MkvImportAction::None);

        // Switching to Separate mode clears warning live and re-enables OK (2).
        let separate_lbl = cat
            .get("mkv-import-separate")
            .unwrap_or("Open selected tracks separately");
        harness.get_by_label(separate_lbl).click();
        harness.run();
        assert!(harness.query_by_label_contains("PlayResX").is_none());
        assert!(
            !harness
                .get_by_label("OK (2)")
                .accesskit_node()
                .is_disabled()
        );

        // Switching back to Merge restores warning, then deselecting #2 and selecting SRT #3 stays compatible.
        let merge_lbl = cat
            .get("mkv-import-merge")
            .unwrap_or("Merge selected tracks into one script");
        harness.get_by_label(merge_lbl).click();
        harness.run();
        assert!(harness.query_by_label_contains("PlayResX").is_some());
        assert!(
            harness
                .get_by_label("OK (2)")
                .accesskit_node()
                .is_disabled()
        );

        harness
            .get_by_role_and_label(
                egui::accesskit::Role::CheckBox,
                "Select #2 S_TEXT/ASS | vie | Sign 720p",
            )
            .click();
        harness.run();
        harness
            .get_by_role_and_label(
                egui::accesskit::Role::CheckBox,
                "Select #3 S_TEXT/UTF8 | jpn | SRT Comment",
            )
            .click();
        harness.run();
        assert!(harness.query_by_label_contains("PlayResX").is_none());
        assert!(
            !harness
                .get_by_label("OK (2)")
                .accesskit_node()
                .is_disabled()
        );
    }

    #[test]
    fn disabled_reason_distinguishes_encrypted_track_from_unsupported_format_en_and_vi() {
        let tracks = vec![
            TrackInfo {
                number: 1,
                track_type: mkv_subs::TrackType::Subtitle,
                codec_id: "S_TEXT/ASS".to_owned(),
                subtitle_codec: SubtitleCodec::Ass,
                language: Some("eng".to_owned()),
                language_bcp47: None,
                name: Some("Encrypted ASS".to_owned()),
                is_default: true,
                is_forced: false,
                codec_private: None,
                encodings: Vec::new(),
            },
            TrackInfo {
                number: 2,
                track_type: mkv_subs::TrackType::Subtitle,
                codec_id: "S_TEXT/UTF8".to_owned(),
                subtitle_codec: SubtitleCodec::Srt,
                language: Some("vie".to_owned()),
                language_bcp47: None,
                name: Some("Plain SRT".to_owned()),
                is_default: false,
                is_forced: false,
                codec_private: None,
                encodings: Vec::new(),
            },
        ];
        let mut picker = TrackPickerModel::from_tracks(&tracks);
        picker.rows_mut()[0].selectable = false;
        picker.rows_mut()[0].selected = false;
        picker.rows_mut()[0].unselectable_reason =
            Some("Encrypted Matroska track cannot be imported".to_owned());

        for (locale, expected, forbidden) in [
            (
                Locale::En,
                "Encrypted Matroska track cannot be imported",
                "Unsupported subtitle format",
            ),
            (
                Locale::Vi,
                "Không thể nhập rãnh Matroska đã mã hóa",
                "Định dạng phụ đề này chưa được hỗ trợ",
            ),
        ] {
            let state = Rc::new(RefCell::new(MkvImportDialogState::from_picker(
                picker.clone(),
            )));
            let ui_state = Rc::clone(&state);
            let cat = Catalog::for_locale(locale);
            let fonts = ui_theme::build_font_definitions(&FontConfig::default());
            let mut fonts_set = false;
            let mut harness = Harness::builder()
                .with_size(egui::vec2(820.0, 520.0))
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    if !fonts_set {
                        ui.ctx().set_fonts(fonts.clone());
                        fonts_set = true;
                    }
                    let mut g = ui_state.borrow_mut();
                    let _ = show_mkv_import_dialog(ui, &mut g, &cat);
                });
            harness.run();
            assert!(
                harness.query_by_label_contains(expected).is_some(),
                "{locale:?}: expected encrypted track reason `{expected}`"
            );
            assert!(
                harness.query_by_label_contains(forbidden).is_none(),
                "{locale:?}: must not show misleading unsupported-format text `{forbidden}`"
            );
            if locale == Locale::Vi {
                assert!(
                    harness.query_by_label_contains("track").is_none(),
                    "VI MKV picker must unify 'track' wording to 'rãnh'"
                );
            }
        }
    }
}
