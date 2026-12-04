//! Aegisub 3.5.1 Fonts Collector dialog wired through [`FontAvailability`]
//! (adapted directly to `app_core::media::FontProvider`), with cached text galleys and
//! lightweight flat painting for zero-allocation steady-state frames.

use ass_core::ScriptFile;
use egui::{Color32, Galley, ScrollArea, Sense, Shape, TextStyle, Ui, Vec2};
use fonts::{FontCheckReport, FontProvider as CoreFontProvider, FontSpec, check_fonts};
use i18n_catalog::{Catalog, Locale};
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::sync::Arc;
use ui_theme::GalleyEpoch;

/// Minimal font lookup trait implemented by `app_core::media::FontProvider` without circular deps.
pub trait FontAvailability {
    /// Returns `true` if `family` is installed on the system.
    fn has_font(&self, family: &str) -> bool;

    /// Returns any characters from `glyphs` not covered by `spec` (default empty for
    /// family-only providers).
    fn missing_glyphs(&self, _spec: &FontSpec, _glyphs: &BTreeSet<char>) -> Vec<char> {
        Vec::new()
    }
}

struct FamilyOnlyAdapter<'a>(&'a dyn FontAvailability);

impl CoreFontProvider for FamilyOnlyAdapter<'_> {
    fn has_font(&self, spec: &FontSpec) -> bool {
        self.0.has_font(&spec.family)
    }

    fn missing_glyphs(&self, spec: &FontSpec, glyphs: &BTreeSet<char>) -> Vec<char> {
        self.0.missing_glyphs(spec, glyphs)
    }
}

/// Collector action mode matching Aegisub 3.5.1's Fonts Collector radio group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FontsCollectorMode {
    #[default]
    CheckOnly,
    CopyToFolder,
    CopyToScriptFolder,
    CopyToZip,
    AttachToSubtitles,
}

/// One entry in the Fonts Collector log box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FontsLogLine {
    pub text: String,
    pub is_error: bool,
}

/// Outcome emitted by [`show_fonts_check`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FontsCheckAction {
    None,
    /// User clicked `Start!` to execute the selected collector action.
    Start,
    /// User clicked `Browse...` to pick a destination folder or zip archive.
    BrowseDestination,
    /// User clicked a missing font's first line to jump to it in the grid.
    JumpToLine(usize),
    /// User clicked `Help`.
    Help,
    Close,
}

/// Persistent UI state for the Fonts Collector dialog.
#[derive(Debug, Clone, Default)]
pub struct FontsCheckState {
    pub report: Option<FontCheckReport>,
    pub mode: FontsCollectorMode,
    pub destination: String,
    pub script_folder: Option<String>,
    pub is_untitled: bool,
    pub log_lines: Vec<FontsLogLine>,
}

impl FontsCheckState {
    /// Runs `fonts::check_fonts` against `provider`, caches the report, and updates `log_lines`.
    pub fn run_check(&mut self, script: &ScriptFile, provider: &dyn FontAvailability) {
        self.run_check_localized(script, provider, &Catalog::for_locale(Locale::En));
    }

    /// Localized variant of [`Self::run_check`].
    pub fn run_check_localized(
        &mut self,
        script: &ScriptFile,
        provider: &dyn FontAvailability,
        catalog: &Catalog,
    ) {
        let adapter = FamilyOnlyAdapter(provider);
        let report = check_fonts(script, &adapter);
        self.rebuild_log_from_report_localized(&report, catalog);
        self.report = Some(report);
    }

    fn rebuild_log_from_report_localized(&mut self, report: &FontCheckReport, catalog: &Catalog) {
        self.log_lines.clear();
        let total = report.used_fonts.len();
        let missing = report.missing_fonts.len();
        let glyph_issues = report.missing_glyphs.len();

        if !report.warnings.is_empty() {
            let prefix = catalog
                .get("dlg-fonts-warning-prefix")
                .unwrap_or("Warning: ");
            for warn in &report.warnings {
                self.log_lines.push(FontsLogLine {
                    text: format!("{prefix}{warn}"),
                    is_error: true,
                });
            }
        }

        if missing == 0 && glyph_issues == 0 && report.is_conclusive() {
            let count_str = total.to_string();
            let mut text = String::new();
            if !catalog.format_into("dlg-fonts-log-all-ok", &[("count", &count_str)], &mut text) {
                text = format!(
                    "All required fonts and glyphs are available ({total} font(s) checked)."
                );
            }
            self.log_lines.push(FontsLogLine {
                text,
                is_error: false,
            });
            return;
        }

        for usage in &report.missing_fonts {
            let style_flags = match (usage.spec.weight >= 700, usage.spec.italic) {
                (true, true) => catalog
                    .get("dlg-fonts-style-bold-italic")
                    .unwrap_or("Bold Italic"),
                (true, false) => catalog.get("dlg-fonts-style-bold").unwrap_or("Bold"),
                (false, true) => catalog.get("dlg-fonts-style-italic").unwrap_or("Italic"),
                (false, false) => catalog.get("dlg-fonts-style-regular").unwrap_or("Regular"),
            };
            let lines_str = usage.lines.len().to_string();
            let mut text = String::new();
            if !catalog.format_into(
                "dlg-fonts-log-missing-font",
                &[
                    ("family", &usage.spec.family),
                    ("style", style_flags),
                    ("lines", &lines_str),
                ],
                &mut text,
            ) {
                text = format!(
                    "Missing font: {} ({style_flags}) — used on {} line(s)",
                    usage.spec.family,
                    usage.lines.len()
                );
            }
            self.log_lines.push(FontsLogLine {
                text,
                is_error: true,
            });
        }

        for mg in &report.missing_glyphs {
            let chars: String = mg.missing.iter().copied().collect();
            let lines_str = mg.lines.len().to_string();
            let mut text = String::new();
            if !catalog.format_into(
                "dlg-fonts-log-missing-glyphs",
                &[
                    ("family", &mg.spec.family),
                    ("chars", &chars),
                    ("lines", &lines_str),
                ],
                &mut text,
            ) {
                text = format!(
                    "Missing glyphs in '{}': {} (on {} line(s))",
                    mg.spec.family,
                    chars,
                    mg.lines.len()
                );
            }
            self.log_lines.push(FontsLogLine {
                text,
                is_error: true,
            });
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct StaticCacheKey {
    epoch: u64,
    locale: Locale,
    body_size_bits: u32,
    btn_size_bits: u32,
    text_color: Color32,
    strong_color: Color32,
    weak_color: Color32,
    error_color: Color32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct DynamicCacheKey {
    locale: Locale,
    log_ptr: usize,
    log_len: usize,
    first_log_hash: u64,
    last_log_hash: u64,
    missing_ptr: usize,
    missing_len: usize,
    script_folder_ptr: usize,
    script_folder_len: usize,
}

#[inline]
fn hash_str_quick(s: &str) -> u64 {
    let mut h = 0x517C_C1B7_2722_0A95u64 ^ (s.len() as u64);
    let bytes = s.as_bytes();
    for &b in bytes.iter().take(16) {
        h = h.wrapping_mul(0x0100_0000_01B3) ^ u64::from(b);
    }
    if bytes.len() > 16 {
        for &b in &bytes[bytes.len() - 8..] {
            h = h.wrapping_mul(0x0100_0000_01B3) ^ u64::from(b);
        }
    }
    h
}

fn compute_dynamic_key(state: &FontsCheckState, locale: Locale) -> DynamicCacheKey {
    let first_log_hash = state
        .log_lines
        .first()
        .map_or(0, |l| hash_str_quick(&l.text) ^ u64::from(l.is_error));
    let last_log_hash = state
        .log_lines
        .last()
        .map_or(0, |l| hash_str_quick(&l.text) ^ u64::from(l.is_error));
    let (missing_ptr, missing_len) = state.report.as_ref().map_or((0, 0), |r| {
        (r.missing_fonts.as_ptr() as usize, r.missing_fonts.len())
    });
    let (script_folder_ptr, script_folder_len) = state
        .script_folder
        .as_deref()
        .map_or((0, 0), |s| (s.as_ptr() as usize, s.len()));
    DynamicCacheKey {
        locale,
        log_ptr: state.log_lines.as_ptr() as usize,
        log_len: state.log_lines.len(),
        first_log_hash,
        last_log_hash,
        missing_ptr,
        missing_len,
        script_folder_ptr,
        script_folder_len,
    }
}

struct StaticGalleys {
    action_group: Arc<Galley>,
    mode_check: Arc<Galley>,
    mode_folder: Arc<Galley>,
    mode_script_folder: Arc<Galley>,
    mode_zip: Arc<Galley>,
    mode_attach: Arc<Galley>,
    dest_group: Arc<Galley>,
    browse_btn: Arc<Galley>,
    na_text: Arc<Galley>,
    log_group: Arc<Galley>,
    ready_text: Arc<Galley>,
    start_btn: Arc<Galley>,
    cancel_btn: Arc<Galley>,
    help_btn: Arc<Galley>,
}

#[derive(Default)]
struct FontsCheckUiCache {
    epoch: GalleyEpoch,
    last_pass: u64,
    static_key: Option<StaticCacheKey>,
    statics: Option<StaticGalleys>,
    dynamic_key: Option<DynamicCacheKey>,
    script_folder_galley: Option<Arc<Galley>>,
    log_galleys: Vec<Arc<Galley>>,
    jump_galleys: Vec<(usize, Arc<Galley>)>,
}

thread_local! {
    static FONTS_CHECK_UI_CACHE: RefCell<FontsCheckUiCache> = RefCell::new(FontsCheckUiCache::default());
}

fn build_static_fonts_galleys(
    mut layout: impl FnMut(&str, &egui::FontId, Color32) -> Arc<Galley>,
    catalog: &Catalog,
    body_font: &egui::FontId,
    btn_font: &egui::FontId,
    strong_color: Color32,
    weak_color: Color32,
) -> StaticGalleys {
    StaticGalleys {
        action_group: layout(
            catalog.get("dlg-fc-action").unwrap_or("Action"),
            body_font,
            strong_color,
        ),
        mode_check: layout(
            catalog
                .get("dlg-fc-check")
                .unwrap_or("Check fonts for availability"),
            body_font,
            Color32::PLACEHOLDER,
        ),
        mode_folder: layout(
            catalog
                .get("dlg-fc-copy-folder")
                .unwrap_or("Copy fonts to folder"),
            body_font,
            Color32::PLACEHOLDER,
        ),
        mode_script_folder: layout(
            catalog
                .get("dlg-fc-copy-script-folder")
                .unwrap_or("Copy fonts to subtitle file's folder"),
            body_font,
            Color32::PLACEHOLDER,
        ),
        mode_zip: layout(
            catalog
                .get("dlg-fc-copy-zip")
                .unwrap_or("Copy fonts to zipped archive"),
            body_font,
            Color32::PLACEHOLDER,
        ),
        mode_attach: layout(
            catalog
                .get("dlg-fc-attach")
                .unwrap_or("Attach fonts to current subtitles"),
            body_font,
            Color32::PLACEHOLDER,
        ),
        dest_group: layout(
            catalog.get("dlg-fc-destination").unwrap_or("Destination"),
            body_font,
            strong_color,
        ),
        browse_btn: layout(
            catalog
                .get("dlg-fc-browse")
                .or_else(|| catalog.get("btn-browse"))
                .unwrap_or("Browse..."),
            btn_font,
            Color32::PLACEHOLDER,
        ),
        na_text: layout(
            catalog.get("dlg-fonts-na").unwrap_or("N/A"),
            body_font,
            weak_color,
        ),
        log_group: layout(
            catalog.get("dlg-fc-log").unwrap_or("Log"),
            body_font,
            strong_color,
        ),
        ready_text: layout(
            catalog
                .get("dlg-fonts-ready")
                .unwrap_or("Click Start! to check or collect fonts."),
            body_font,
            weak_color,
        ),
        start_btn: layout(
            catalog
                .get("dlg-fc-start")
                .or_else(|| catalog.get("btn-start"))
                .unwrap_or("Start!"),
            btn_font,
            Color32::PLACEHOLDER,
        ),
        cancel_btn: layout(
            catalog.get("btn-cancel").unwrap_or("Cancel"),
            btn_font,
            Color32::PLACEHOLDER,
        ),
        help_btn: layout(
            catalog.get("btn-help").unwrap_or("Help"),
            btn_font,
            Color32::PLACEHOLDER,
        ),
    }
}

impl FontsCheckUiCache {
    fn sync(&mut self, ui: &Ui, state: &FontsCheckState, catalog: &Catalog) {
        let epoch_gen = self.epoch.sync(ui.ctx());
        let style = ui.style();
        let body_font = TextStyle::Body.resolve(style);
        let btn_font = TextStyle::Button.resolve(style);
        let visuals = ui.visuals();
        let text_color = visuals.text_color();
        let strong_color = visuals.strong_text_color();
        let weak_color = visuals.weak_text_color();
        let error_color = visuals.error_fg_color;

        let sk = StaticCacheKey {
            epoch: epoch_gen,
            locale: catalog.locale(),
            body_size_bits: body_font.size.to_bits(),
            btn_size_bits: btn_font.size.to_bits(),
            text_color,
            strong_color,
            weak_color,
            error_color,
        };
        let dk = compute_dynamic_key(state, catalog.locale());

        let static_dirty = self.static_key != Some(sk) || self.statics.is_none();
        let dynamic_dirty = static_dirty || self.dynamic_key != Some(dk);
        if !static_dirty && !dynamic_dirty {
            return;
        }

        ui.ctx().fonts_mut(|f| {
            if static_dirty {
                self.statics = Some(build_static_fonts_galleys(
                    |text, font, color| f.layout_no_wrap(text.to_owned(), font.clone(), color),
                    catalog,
                    &body_font,
                    &btn_font,
                    strong_color,
                    weak_color,
                ));
                self.static_key = Some(sk);
            }

            if dynamic_dirty {
                let folder_str = state.script_folder.as_deref().unwrap_or_else(|| {
                    catalog.get("dlg-fonts-unsaved-script").unwrap_or("?script")
                });
                self.script_folder_galley =
                    Some(f.layout_no_wrap(folder_str.to_owned(), body_font.clone(), weak_color));

                self.log_galleys.clear();
                self.log_galleys.reserve(state.log_lines.len());
                for line in &state.log_lines {
                    let color = if line.is_error {
                        error_color
                    } else {
                        text_color
                    };
                    self.log_galleys.push(f.layout_no_wrap(
                        line.text.clone(),
                        body_font.clone(),
                        color,
                    ));
                }

                self.jump_galleys.clear();
                if let Some(ref report) = state.report {
                    let mut label = String::new();
                    for usage in &report.missing_fonts {
                        if let Some(&first_line) = usage.lines.first() {
                            let line_num = (first_line + 1).to_string();
                            if !catalog.format_into(
                                "dlg-fonts-goto-line",
                                &[("line", &line_num), ("family", &usage.spec.family)],
                                &mut label,
                            ) {
                                label.clear();
                                let _ = write!(
                                    label,
                                    "Go to line {} ({})",
                                    first_line + 1,
                                    usage.spec.family
                                );
                            }
                            let g = f.layout_no_wrap(
                                label.clone(),
                                btn_font.clone(),
                                Color32::PLACEHOLDER,
                            );
                            self.jump_galleys.push((first_line, g));
                        }
                    }
                }
                self.dynamic_key = Some(dk);
            }
        });
    }
}

/// Lightweight radio button rendered directly on `ui` using a cached `Galley`, avoiding
/// per-frame `WidgetText` wrapping and `add_enabled` child `Ui` scopes.
fn fast_radio(ui: &mut Ui, selected: bool, enabled: bool, galley: &Arc<Galley>) -> egui::Response {
    let icon_size = ui.spacing().icon_width;
    let icon_spacing = ui.spacing().icon_spacing;
    let size = Vec2::new(
        icon_size + icon_spacing + galley.size().x,
        galley.size().y.max(icon_size).max(18.0),
    );
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(size, sense);
    resp.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::RadioButton, enabled, selected, galley.text())
    });
    if ui.is_rect_visible(rect) {
        let visuals = if enabled {
            ui.style().interact_selectable(&resp, selected)
        } else {
            ui.visuals().widgets.noninteractive
        };
        let painter = ui.painter();
        let center = egui::pos2(rect.min.x + icon_size * 0.5, rect.center().y);
        let radius = icon_size * 0.45;
        painter.circle(center, radius, visuals.bg_fill, visuals.bg_stroke);
        if selected {
            painter.circle_filled(center, radius * 0.45, visuals.fg_stroke.color);
        }
        let text_pos = egui::pos2(
            rect.min.x + icon_size + icon_spacing,
            rect.center().y - galley.size().y * 0.5,
        );
        painter.galley(text_pos, Arc::clone(galley), visuals.text_color());
    }
    resp
}

/// Lightweight non-editable destination box painted directly without a nested `egui::Frame`.
fn paint_disabled_dest_box(ui: &mut Ui, galley: &Arc<Galley>) {
    let row_h = (galley.size().y + 6.0).max(22.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(340.0, row_h), Sense::hover());
    if ui.is_rect_visible(rect) {
        let visuals = ui.visuals();
        let painter = ui.painter();
        painter.rect(
            rect,
            visuals.widgets.noninteractive.corner_radius,
            visuals.extreme_bg_color,
            visuals.widgets.noninteractive.bg_stroke,
            egui::StrokeKind::Inside,
        );
        let text_pos = egui::pos2(rect.min.x + 6.0, rect.center().y - galley.size().y * 0.5);
        painter.galley(text_pos, Arc::clone(galley), visuals.weak_text_color());
    }
}

/// Paints a lightweight labeled button directly on `ui` using a cached `Galley`.
fn fast_button(ui: &mut Ui, enabled: bool, galley: &Arc<Galley>) -> bool {
    let pad = ui.spacing().button_padding;
    let size = Vec2::new(
        galley.size().x + pad.x * 2.0,
        (galley.size().y + pad.y * 2.0).max(ui.spacing().interact_size.y),
    );
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(size, sense);
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, galley.text()));
    if ui.is_rect_visible(rect) {
        let visuals = if enabled {
            ui.style().interact(&resp)
        } else {
            &ui.visuals().widgets.noninteractive
        };
        let painter = ui.painter();
        painter.rect(
            rect,
            visuals.corner_radius,
            visuals.weak_bg_fill,
            visuals.bg_stroke,
            egui::StrokeKind::Inside,
        );
        let text_pos = egui::pos2(
            rect.center().x - galley.size().x * 0.5,
            rect.center().y - galley.size().y * 0.5,
        );
        painter.galley(text_pos, Arc::clone(galley), visuals.text_color());
    }
    enabled && resp.clicked()
}

/// Paints a lightweight cached label directly on `ui` without `WidgetText` overhead.
fn paint_galley_line(ui: &mut Ui, galley: &Arc<Galley>) {
    let (rect, _) = ui.allocate_exact_size(galley.size(), Sense::hover());
    if ui.is_rect_visible(rect) {
        ui.painter()
            .galley(rect.min, Arc::clone(galley), ui.visuals().text_color());
    }
}

/// Renders the Aegisub 3.5.1 Fonts Collector dialog into `ui`.
#[allow(clippy::too_many_lines)]
pub fn show_fonts_check(
    ui: &mut Ui,
    state: &mut FontsCheckState,
    script: &ScriptFile,
    provider: Option<&dyn FontAvailability>,
    catalog: &Catalog,
) -> FontsCheckAction {
    let mut action = FontsCheckAction::None;

    if state.is_untitled && state.mode == FontsCollectorMode::CopyToScriptFolder {
        state.mode = FontsCollectorMode::CheckOnly;
    }
    if state.report.is_none()
        && state.mode == FontsCollectorMode::CheckOnly
        && let Some(prov) = provider
    {
        state.run_check(script, prov);
    }

    FONTS_CHECK_UI_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        cache.sync(ui, state, catalog);
        let cur_pass = ui.ctx().cumulative_pass_nr();
        let just_opened = cur_pass.saturating_sub(cache.last_pass) > 1;
        cache.last_pass = cur_pass;
        let Some(ref st) = cache.statics else {
            return;
        };

        let group_stroke = ui.visuals().widgets.noninteractive.bg_stroke;
        let group_radius = ui.visuals().widgets.noninteractive.corner_radius;
        let avail_w = ui.available_width().max(420.0);

        // 1. Action radio group (flat painted frame, zero child Ui scopes)
        let bg_action = ui.painter().add(Shape::Noop);
        let act_top = ui.cursor().min;
        paint_galley_line(ui, &st.action_group);
        let r0 = fast_radio(
            ui,
            state.mode == FontsCollectorMode::CheckOnly,
            true,
            &st.mode_check,
        );
        if just_opened {
            r0.request_focus();
        }
        if r0.clicked() {
            state.mode = FontsCollectorMode::CheckOnly;
        }
        if fast_radio(
            ui,
            state.mode == FontsCollectorMode::CopyToFolder,
            true,
            &st.mode_folder,
        )
        .clicked()
        {
            state.mode = FontsCollectorMode::CopyToFolder;
        }
        if fast_radio(
            ui,
            state.mode == FontsCollectorMode::CopyToScriptFolder,
            !state.is_untitled,
            &st.mode_script_folder,
        )
        .clicked()
            && !state.is_untitled
        {
            state.mode = FontsCollectorMode::CopyToScriptFolder;
        }
        if fast_radio(
            ui,
            state.mode == FontsCollectorMode::CopyToZip,
            true,
            &st.mode_zip,
        )
        .clicked()
        {
            state.mode = FontsCollectorMode::CopyToZip;
        }
        if fast_radio(
            ui,
            state.mode == FontsCollectorMode::AttachToSubtitles,
            true,
            &st.mode_attach,
        )
        .clicked()
        {
            state.mode = FontsCollectorMode::AttachToSubtitles;
        }
        let act_rect = egui::Rect::from_min_max(
            act_top - Vec2::splat(2.0),
            egui::pos2(act_top.x + avail_w, ui.cursor().min.y),
        );
        ui.painter().set(
            bg_action,
            Shape::rect_stroke(
                act_rect,
                group_radius,
                group_stroke,
                egui::StrokeKind::Inside,
            ),
        );
        ui.add_space(4.0);

        // 2. Destination group
        let bg_dest = ui.painter().add(Shape::Noop);
        let dest_top = ui.cursor().min;
        paint_galley_line(ui, &st.dest_group);
        let dest_enabled = matches!(
            state.mode,
            FontsCollectorMode::CopyToFolder | FontsCollectorMode::CopyToZip
        );
        ui.horizontal(|ui| {
            match state.mode {
                FontsCollectorMode::CopyToFolder | FontsCollectorMode::CopyToZip => {
                    ui.add(egui::TextEdit::singleline(&mut state.destination).desired_width(340.0));
                }
                FontsCollectorMode::CheckOnly | FontsCollectorMode::AttachToSubtitles => {
                    paint_disabled_dest_box(ui, &st.na_text);
                }
                FontsCollectorMode::CopyToScriptFolder => {
                    if let Some(ref fg) = cache.script_folder_galley {
                        paint_disabled_dest_box(ui, fg);
                    }
                }
            }
            if fast_button(ui, dest_enabled, &st.browse_btn) {
                action = FontsCheckAction::BrowseDestination;
            }
        });
        let dest_rect = egui::Rect::from_min_max(
            dest_top - Vec2::splat(2.0),
            egui::pos2(dest_top.x + avail_w, ui.cursor().min.y),
        );
        ui.painter().set(
            bg_dest,
            Shape::rect_stroke(
                dest_rect,
                group_radius,
                group_stroke,
                egui::StrokeKind::Inside,
            ),
        );
        ui.add_space(4.0);

        // 3. Log box (tall sunken panel matching Aegisub 3.5.1; zero ScrollArea when <= 8 items)
        paint_galley_line(ui, &st.log_group);
        let bg_log_fill = ui.painter().add(Shape::Noop);
        let bg_log = ui.painter().add(Shape::Noop);
        let log_top = ui.cursor().min;
        let total_log_items = cache.log_galleys.len() + cache.jump_galleys.len();
        if total_log_items <= 8 {
            if cache.log_galleys.is_empty() {
                if state.report.is_none() {
                    paint_galley_line(ui, &st.ready_text);
                }
            } else {
                for g in &cache.log_galleys {
                    paint_galley_line(ui, g);
                }
            }
            if !cache.jump_galleys.is_empty() {
                ui.add_space(4.0);
                for (line_idx, g) in &cache.jump_galleys {
                    if fast_button(ui, true, g) {
                        action = FontsCheckAction::JumpToLine(*line_idx);
                    }
                }
            }
            let min_bottom = log_top.y + 135.0;
            if ui.cursor().min.y < min_bottom {
                let _ = ui.allocate_exact_size(
                    Vec2::new(1.0, min_bottom - ui.cursor().min.y),
                    Sense::hover(),
                );
            }
        } else {
            ScrollArea::vertical()
                .id_salt("hlouis_missing_fonts_scroll")
                .min_scrolled_height(135.0)
                .max_height(190.0)
                .show(ui, |ui| {
                    ui.set_min_width(avail_w - 8.0);
                    for g in &cache.log_galleys {
                        paint_galley_line(ui, g);
                    }
                    if !cache.jump_galleys.is_empty() {
                        ui.add_space(4.0);
                        for (line_idx, g) in &cache.jump_galleys {
                            if fast_button(ui, true, g) {
                                action = FontsCheckAction::JumpToLine(*line_idx);
                            }
                        }
                    }
                });
        }
        let log_rect = egui::Rect::from_min_max(
            log_top - Vec2::splat(2.0),
            egui::pos2(
                log_top.x + avail_w,
                ui.cursor().min.y.max(log_top.y + 135.0),
            ),
        );
        ui.painter().set(
            bg_log_fill,
            Shape::rect_filled(log_rect, group_radius, ui.visuals().extreme_bg_color),
        );
        ui.painter().set(
            bg_log,
            Shape::rect_stroke(
                log_rect,
                group_radius,
                group_stroke,
                egui::StrokeKind::Inside,
            ),
        );

        ui_theme::fast_dialog_footer_right(
            ui,
            &[&st.start_btn, &st.cancel_btn, &st.help_btn],
            |ui| {
                if ui_theme::fast_dialog_button(ui, true, &st.start_btn, true).clicked() {
                    if let Some(prov) = provider {
                        state.run_check_localized(script, prov, catalog);
                    }
                    action = FontsCheckAction::Start;
                }
                if ui_theme::fast_dialog_button(ui, true, &st.cancel_btn, false).clicked() {
                    action = FontsCheckAction::Close;
                }
                if ui_theme::fast_dialog_button(ui, true, &st.help_btn, false).clicked() {
                    action = FontsCheckAction::Help;
                }
            },
        );
    });

    if action == FontsCheckAction::None && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        action = FontsCheckAction::Close;
    }

    action
}
