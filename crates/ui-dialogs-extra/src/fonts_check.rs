//! Aegisub 3.5.1 Fonts Collector dialog wired through [`FontAvailability`]
//! (adapted directly to `app_core::media::FontProvider`), with cached text galleys and
//! lightweight flat painting for zero-allocation steady-state frames.

use ass_core::ScriptFile;
use egui::{Color32, Galley, ScrollArea, Sense, Shape, TextStyle, Ui, Vec2, epaint::RectShape};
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

    /// Returns `true` if a font matching `family`, `weight`, and `italic` style is installed.
    fn has_font_styled(&self, family: &str, _weight: u16, _italic: bool) -> bool {
        self.has_font(family)
    }

    /// Returns any characters from `glyphs` not covered by `spec` (default empty for
    /// family-only providers).
    fn missing_glyphs(&self, _spec: &FontSpec, _glyphs: &BTreeSet<char>) -> Vec<char> {
        Vec::new()
    }

    /// Forces a fresh live disk scan of installed font families when supported by the provider.
    fn refresh_available_fonts(&self) -> Option<Vec<String>> {
        None
    }
}

struct StyledProviderAdapter<'a>(&'a dyn FontAvailability);

impl CoreFontProvider for StyledProviderAdapter<'_> {
    fn has_font(&self, spec: &FontSpec) -> bool {
        self.0
            .has_font_styled(&spec.family, spec.weight, spec.italic)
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
    SymlinkToFolder,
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
    /// User clicked `Open Destination Folder` to reveal collected output in file explorer.
    OpenDestinationFolder(String),
    /// User clicked `Cancel` while an off-thread collection job is running.
    CancelRunning,
    /// User clicked a missing font's or missing glyph's line chip to jump to it in the grid.
    JumpToLine(usize),
    /// User clicked `Help`.
    Help,
    Close,
}

/// Persistent UI state for the Fonts Collector dialog.
#[derive(Debug, Clone, Default)]
#[allow(clippy::struct_excessive_bools)]
pub struct FontsCheckState {
    pub report: Option<FontCheckReport>,
    pub mode: FontsCollectorMode,
    pub destination: String,
    pub script_folder: Option<String>,
    pub is_untitled: bool,
    pub log_lines: Vec<FontsLogLine>,
    /// Monotonic generation bumped whenever `log_lines`, `report`, or `progress` changes (`F-11`).
    pub generation: u64,
    /// `true` while an off-thread collector worker is active.
    pub running: bool,
    /// Normalized progress `0.0..=1.0` reported by the off-thread worker.
    pub progress: f32,
    /// Localized status label shown next to the progress bar while running.
    pub progress_status: String,
    /// Set by UI Cancel button to abort an active off-thread job cleanly.
    pub cancel_requested: bool,
    /// Destination directory created/updated by the latest collection run.
    pub last_output_dir: Option<String>,
    /// Locale used to format cached `log_lines` from `report` (`None` if populated manually).
    pub report_locale: Option<Locale>,
    /// When `true`, clicking `Start!` delegates scanning solely to the host's background worker
    /// instead of ALSO blocking the UI thread with a duplicate synchronous `check_fonts` pass.
    pub defer_start_check_to_host: bool,
}

impl FontsCheckState {
    /// Resets `log_lines`, `report`, `report_locale`, and `last_output_dir` for a new run.
    pub fn prepare_new_run(&mut self) {
        self.log_lines.clear();
        self.report = None;
        self.report_locale = None;
        self.last_output_dir = None;
        self.bump_generation();
    }

    /// Increments the cache invalidation generation so the UI refreshes immediately even when
    /// `log_lines` reuses the same buffer address or retains the same length.
    pub fn bump_generation(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }

    /// Returns the folder path to open when the user clicks `Open Destination Folder`, if any.
    #[must_use]
    pub fn resolved_output_folder(&self) -> Option<&str> {
        if let Some(ref dir) = self.last_output_dir
            && !dir.trim().is_empty()
        {
            return Some(dir.as_str());
        }
        match self.mode {
            FontsCollectorMode::CopyToFolder | FontsCollectorMode::SymlinkToFolder => {
                (!self.destination.trim().is_empty()).then_some(self.destination.trim())
            }
            FontsCollectorMode::CopyToScriptFolder => self
                .script_folder
                .as_deref()
                .filter(|s| !s.trim().is_empty()),
            FontsCollectorMode::CopyToZip => {
                let trimmed = self.destination.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    std::path::Path::new(trimmed)
                        .parent()
                        .and_then(|p| p.to_str())
                        .filter(|s| !s.is_empty())
                }
            }
            FontsCollectorMode::CheckOnly | FontsCollectorMode::AttachToSubtitles => None,
        }
    }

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
        let attached = fonts::collect_attached_fonts(script);
        let adapter = StyledProviderAdapter(provider);
        let mut report = check_fonts(script, &adapter);
        if !attached.is_empty() {
            report
                .missing_fonts
                .retain(|usage| !fonts::is_font_attached(&usage.spec, &attached));
        }
        self.rebuild_log_from_report_localized(&report, catalog);
        self.report_locale = Some(catalog.locale());
        self.report = Some(report);
        self.bump_generation();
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
                let detail = format_localized_warning(warn, catalog);
                self.log_lines.push(FontsLogLine {
                    text: format!("{prefix}{detail}"),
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
            let mut chars = String::new();
            for (idx, &ch) in mg.missing.iter().take(6).enumerate() {
                if idx > 0 {
                    chars.push_str(", ");
                }
                let _ = write!(chars, "'{ch}' U+{:04X}", ch as u32);
            }
            if mg.missing.len() > 6 {
                let _ = write!(chars, " (+{})", mg.missing.len() - 6);
            }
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
        self.bump_generation();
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DynamicCacheKey {
    locale: Locale,
    generation: u64,
    log_len: usize,
    all_logs_hash: u64,
    missing_len: usize,
    missing_glyphs_len: usize,
    script_folder_hash: u64,
    log_wrap_w_half: u32,
}

#[inline]
fn hash_str_quick(s: &str) -> u64 {
    let mut h = 0x517C_C1B7_2722_0A95u64 ^ (s.len() as u64);
    for &b in s.as_bytes() {
        h = h.wrapping_mul(0x0100_0000_01B3) ^ u64::from(b);
    }
    h
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn compute_dynamic_key(
    state: &FontsCheckState,
    locale: Locale,
    log_wrap_w: f32,
) -> DynamicCacheKey {
    let mut all_logs_hash = 0x517C_C1B7_2722_0A95u64;
    for l in &state.log_lines {
        all_logs_hash = all_logs_hash.wrapping_mul(0x0100_0000_01B3)
            ^ hash_str_quick(&l.text)
            ^ u64::from(l.is_error);
    }
    let (missing_len, missing_glyphs_len) = state
        .report
        .as_ref()
        .map_or((0, 0), |r| (r.missing_fonts.len(), r.missing_glyphs.len()));
    let script_folder_hash = state.script_folder.as_deref().map_or(0, hash_str_quick);
    let log_wrap_w_half = (log_wrap_w.max(100.0) * 2.0).round() as u32;
    DynamicCacheKey {
        locale,
        generation: state.generation,
        log_len: state.log_lines.len(),
        all_logs_hash,
        missing_len,
        missing_glyphs_len,
        script_folder_hash,
        log_wrap_w_half,
    }
}

struct StaticGalleys {
    action_group: Arc<Galley>,
    mode_check: Arc<Galley>,
    mode_folder: Arc<Galley>,
    mode_script_folder: Arc<Galley>,
    mode_zip: Arc<Galley>,
    mode_attach: Arc<Galley>,
    mode_symlink: Arc<Galley>,
    dest_group: Arc<Galley>,
    browse_btn: Arc<Galley>,
    open_dest_btn: Arc<Galley>,
    na_text: Arc<Galley>,
    log_group: Arc<Galley>,
    ready_text: Arc<Galley>,
    start_btn: Arc<Galley>,
    cancel_btn: Arc<Galley>,
    help_btn: Arc<Galley>,
}

#[derive(Clone, Copy, PartialEq)]
struct HudColorsKey {
    panel_fill: Color32,
    window_fill: Color32,
    extreme_bg: Color32,
    border: Color32,
    hyperlink: Color32,
    text_primary: Color32,
}

#[derive(Clone, Copy, PartialEq)]
struct HudQuadKey {
    hdr0: crate::hud::HeaderQuadSpec,
    hdr1: crate::hud::HeaderQuadSpec,
    hdr2: crate::hud::HeaderQuadSpec,
    act_rect_raw: egui::Rect,
    dest_rect_raw: egui::Rect,
    log_rect_raw: egui::Rect,
    ppp_bits: u32,
    colors: crate::hud::VisualsHudColors,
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
    hud_colors_key: Option<HudColorsKey>,
    hud_colors: Option<crate::hud::VisualsHudColors>,
    hud_quad_key: Option<HudQuadKey>,
    hdr_pos_cached: Option<[(crate::hud::HeaderQuadSpec, egui::Pos2, f32); 3]>,
    bg_shapes_cached: [Option<RectShape>; 3],
    hud_shapes: Vec<Shape>,
    frame_shapes: Vec<Shape>,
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
    let lbl = |k, fb| catalog.get(k).unwrap_or(fb);
    let ph = Color32::PLACEHOLDER;
    StaticGalleys {
        action_group: layout(lbl("dlg-fc-action", "Action"), body_font, strong_color),
        mode_check: layout(
            lbl("dlg-fc-check", "Check fonts for availability"),
            body_font,
            ph,
        ),
        mode_folder: layout(
            lbl("dlg-fc-copy-folder", "Copy fonts to folder"),
            body_font,
            ph,
        ),
        mode_script_folder: layout(
            lbl(
                "dlg-fc-copy-script-folder",
                "Copy fonts to subtitle file's folder",
            ),
            body_font,
            ph,
        ),
        mode_zip: layout(
            lbl("dlg-fc-copy-zip", "Copy fonts to zipped archive"),
            body_font,
            ph,
        ),
        mode_attach: layout(
            lbl("dlg-fc-attach", "Attach fonts to current subtitles"),
            body_font,
            ph,
        ),
        mode_symlink: layout(
            lbl(
                "dlg-fc-symlink-folder",
                "Create links in folder (fallback copy)",
            ),
            body_font,
            ph,
        ),
        dest_group: layout(
            lbl("dlg-fc-destination", "Destination"),
            body_font,
            strong_color,
        ),
        browse_btn: layout(
            catalog
                .get("dlg-fc-browse")
                .or_else(|| catalog.get("btn-browse"))
                .unwrap_or("Browse..."),
            btn_font,
            ph,
        ),
        open_dest_btn: layout(lbl("dlg-fc-open-dest", "Open Folder"), btn_font, ph),
        na_text: layout(lbl("dlg-fonts-na", "N/A"), body_font, weak_color),
        log_group: layout(lbl("dlg-fc-log", "Log"), body_font, strong_color),
        ready_text: layout(
            lbl("dlg-fonts-ready", "Click Start! to check or collect fonts."),
            body_font,
            weak_color,
        ),
        start_btn: layout(
            catalog
                .get("dlg-fc-start")
                .or_else(|| catalog.get("btn-start"))
                .unwrap_or("Start!"),
            btn_font,
            ph,
        ),
        cancel_btn: layout(lbl("btn-cancel", "Cancel"), btn_font, ph),
        help_btn: layout(lbl("btn-help", "Help"), btn_font, ph),
    }
}

impl FontsCheckUiCache {
    fn sync(&mut self, ui: &Ui, state: &FontsCheckState, catalog: &Catalog, log_wrap_w: f32) {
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
        let dk = compute_dynamic_key(state, catalog.locale(), log_wrap_w);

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
                    self.log_galleys.push(f.layout(
                        line.text.clone(),
                        body_font.clone(),
                        color,
                        log_wrap_w,
                    ));
                }

                self.jump_galleys.clear();
                if let Some(ref report) = state.report {
                    let mut label = String::new();
                    let mut seen_jumps: BTreeSet<(usize, String)> = BTreeSet::new();
                    let mut push_jump = |first_line: usize, family: &str| {
                        if !seen_jumps.insert((first_line, family.to_owned())) {
                            return;
                        }
                        let line_num = (first_line + 1).to_string();
                        if !catalog.format_into(
                            "dlg-fonts-goto-line",
                            &[("line", &line_num), ("family", family)],
                            &mut label,
                        ) {
                            label.clear();
                            let _ = write!(label, "Jump to Line {} ({})", first_line + 1, family);
                        }
                        let g =
                            f.layout_no_wrap(label.clone(), btn_font.clone(), Color32::PLACEHOLDER);
                        self.jump_galleys.push((first_line, g));
                    };
                    for usage in &report.missing_fonts {
                        if let Some(&first_line) = usage.lines.first() {
                            push_jump(first_line, &usage.spec.family);
                        }
                    }
                    for mg in &report.missing_glyphs {
                        if let Some(&first_line) = mg.lines.first() {
                            push_jump(first_line, &mg.spec.family);
                        }
                    }
                }
                self.dynamic_key = Some(dk);
            }
        });
    }
}

/// Lightweight radio button rendered directly on `ui` using a cached `Galley`, avoiding
/// per-frame `WidgetText` wrapping, `add_enabled` child `Ui` scopes, and redundant AccessKit locks.
#[inline]
#[allow(clippy::too_many_arguments)]
fn fast_radio(
    ui: &mut Ui,
    current: &mut FontsCollectorMode,
    option: FontsCollectorMode,
    enabled: bool,
    galley: &Arc<Galley>,
    a11y: bool,
    out_shapes: &mut Vec<Shape>,
) -> Option<egui::Id> {
    let mut selected = *current == option;
    let icon_size = ui.spacing().icon_width;
    let icon_spacing = ui.spacing().icon_spacing;
    let size = Vec2::new(
        icon_size + icon_spacing + galley.size().x,
        galley.size().y.max(icon_size).max(18.0),
    );
    let (id, rect) = ui.allocate_space(size);
    let visuals = if enabled || a11y {
        let sense = if enabled {
            Sense::click()
        } else {
            Sense::hover()
        };
        let resp = ui.interact(rect, id, sense);
        let clicked = enabled && resp.clicked();
        if clicked {
            *current = option;
            selected = true;
        }
        if a11y || clicked || resp.gained_focus() {
            resp.widget_info(|| {
                egui::WidgetInfo::selected(
                    egui::Role::RadioButton,
                    enabled,
                    selected,
                    galley.text(),
                )
            });
        }
        if !ui.is_rect_visible(rect) {
            return enabled.then_some(id);
        }
        if enabled {
            ui.style().interact_selectable(&resp, selected)
        } else {
            ui.visuals().widgets.noninteractive
        }
    } else {
        if !ui.is_rect_visible(rect) {
            return None;
        }
        ui.visuals().widgets.noninteractive
    };
    let center = egui::pos2(rect.min.x + icon_size * 0.5, rect.center().y);
    let radius = icon_size * 0.45;
    let text_pos = egui::pos2(
        rect.min.x + icon_size + icon_spacing,
        rect.center().y - galley.size().y * 0.5,
    );
    out_shapes.push(Shape::Circle(egui::epaint::CircleShape {
        center,
        radius,
        fill: visuals.bg_fill,
        stroke: visuals.bg_stroke,
    }));
    if selected {
        out_shapes.push(Shape::circle_filled(
            center,
            radius * 0.45,
            visuals.fg_stroke.color,
        ));
    }
    if !galley.is_empty() {
        out_shapes.push(Shape::galley(
            text_pos,
            Arc::clone(galley),
            visuals.text_color(),
        ));
    }
    enabled.then_some(id)
}

#[inline]
fn paint_disabled_dest_box_in_rect(
    ui: &Ui,
    rect: egui::Rect,
    galley: &Arc<Galley>,
    out_shapes: &mut Vec<Shape>,
) {
    if ui.is_rect_visible(rect) {
        let visuals = ui.visuals();
        out_shapes.push(Shape::Rect(RectShape::new(
            rect,
            visuals.widgets.noninteractive.corner_radius,
            visuals.extreme_bg_color,
            visuals.widgets.noninteractive.bg_stroke,
            egui::StrokeKind::Inside,
        )));
        if !galley.is_empty() {
            let text_pos = egui::pos2(rect.min.x + 6.0, rect.center().y - galley.size().y * 0.5);
            out_shapes.push(Shape::galley(
                text_pos,
                Arc::clone(galley),
                visuals.weak_text_color(),
            ));
        }
    }
}

#[inline]
fn fast_button_size(ui: &Ui, galley: &Galley) -> Vec2 {
    let pad = ui.spacing().button_padding;
    Vec2::new(
        galley.size().x + pad.x * 2.0,
        (galley.size().y + pad.y * 2.0).max(ui.spacing().interact_size.y),
    )
}

#[inline]
fn fast_button_in_rect(
    ui: &mut Ui,
    rect: egui::Rect,
    id: egui::Id,
    enabled: bool,
    galley: &Arc<Galley>,
    a11y: bool,
    out_shapes: Option<&mut Vec<Shape>>,
) -> bool {
    let (clicked, visuals) = if enabled || a11y {
        let sense = if enabled {
            Sense::click()
        } else {
            Sense::hover()
        };
        let resp = ui.interact(rect, id, sense);
        let clicked = enabled && resp.clicked();
        if a11y || clicked || resp.gained_focus() {
            resp.widget_info(|| {
                egui::WidgetInfo::labeled(egui::Role::Button, enabled, galley.text())
            });
        }
        if !ui.is_rect_visible(rect) {
            return clicked;
        }
        let v = if enabled {
            ui.style().interact(&resp)
        } else {
            &ui.visuals().widgets.noninteractive
        };
        (clicked, v)
    } else {
        if !ui.is_rect_visible(rect) {
            return false;
        }
        (false, &ui.visuals().widgets.noninteractive)
    };
    let bg_shape = Shape::Rect(RectShape::new(
        rect,
        visuals.corner_radius,
        visuals.weak_bg_fill,
        visuals.bg_stroke,
        egui::StrokeKind::Inside,
    ));
    if let Some(shapes) = out_shapes {
        shapes.push(bg_shape);
        if !galley.is_empty() {
            let text_pos = egui::pos2(
                rect.center().x - galley.size().x * 0.5,
                rect.center().y - galley.size().y * 0.5,
            );
            shapes.push(Shape::galley(
                text_pos,
                Arc::clone(galley),
                visuals.text_color(),
            ));
        }
    } else {
        let painter = ui.painter();
        if galley.is_empty() {
            painter.add(bg_shape);
        } else {
            let text_pos = egui::pos2(
                rect.center().x - galley.size().x * 0.5,
                rect.center().y - galley.size().y * 0.5,
            );
            let text_shape = Shape::galley(text_pos, Arc::clone(galley), visuals.text_color());
            painter.extend([bg_shape, text_shape]);
        }
    }
    clicked
}

/// Paints a lightweight labeled button directly on `ui` using a cached `Galley`.
#[inline]
fn fast_button(
    ui: &mut Ui,
    enabled: bool,
    galley: &Arc<Galley>,
    a11y: bool,
    out_shapes: Option<&mut Vec<Shape>>,
) -> bool {
    let size = fast_button_size(ui, galley);
    let (id, rect) = ui.allocate_space(size);
    fast_button_in_rect(ui, rect, id, enabled, galley, a11y, out_shapes)
}

/// Paints a lightweight cached label directly on `ui` without `WidgetText` overhead or `interact` locks.
#[inline]
fn paint_galley_line(ui: &mut Ui, galley: &Arc<Galley>) {
    let (_, rect) = ui.allocate_space(galley.size());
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
    if state.report.is_none() {
        if state.mode == FontsCollectorMode::CheckOnly
            && !state.defer_start_check_to_host
            && let Some(prov) = provider
        {
            state.run_check_localized(script, prov, catalog);
        }
    } else if !state.running && state.report.is_some() {
        match state.report_locale {
            Some(loc) if loc != catalog.locale() => {
                if let Some(report) = state.report.clone() {
                    state.rebuild_log_from_report_localized(&report, catalog);
                    state.report_locale = Some(catalog.locale());
                }
            }
            None => {
                // External workers (`poll_fonts_collector`) can populate `report` + detailed logs
                // without recording `report_locale`; capture active UI locale so later toggles
                // re-translate cleanly.
                state.report_locale = Some(catalog.locale());
            }
            Some(_) => {}
        }
    }

    let raw_avail = ui.available_width();
    let avail_w = if raw_avail.is_finite() {
        raw_avail.clamp(420.0, 640.0)
    } else {
        540.0
    };
    let log_wrap_w = (avail_w - 16.0).max(240.0);

    let popup_was_open = egui::Popup::is_any_open(ui.ctx());
    let ppp = ui.input(|i| i.pixels_per_point.clamp(0.5, 16.0));
    let inv_ppp = 1.0 / ppp;

    FONTS_CHECK_UI_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        cache.sync(ui, state, catalog, log_wrap_w);
        let FontsCheckUiCache {
            statics: Some(ref st),
            ref mut last_pass,
            ref script_folder_galley,
            ref log_galleys,
            ref jump_galleys,
            ref mut hud_colors_key,
            ref mut hud_colors,
            ref mut hud_quad_key,
            ref mut hdr_pos_cached,
            ref mut bg_shapes_cached,
            ref mut hud_shapes,
            ref mut frame_shapes,
            ..
        } = *cache
        else {
            return;
        };
        let cur_pass = ui.ctx().cumulative_pass_nr();
        let just_opened = cur_pass.saturating_sub(*last_pass) > 1;
        *last_pass = cur_pass;

        let a11y = cfg!(debug_assertions) || ui.ctx().has_accesskit_node(egui::accesskit_root_id());
        let visuals = ui.visuals();
        let group_stroke = visuals.widgets.noninteractive.bg_stroke;
        let text_color = visuals.text_color();
        let colors_key = HudColorsKey {
            panel_fill: visuals.panel_fill,
            window_fill: visuals.window_fill,
            extreme_bg: visuals.extreme_bg_color,
            border: group_stroke.color,
            hyperlink: visuals.hyperlink_color,
            text_primary: visuals.override_text_color.unwrap_or(text_color),
        };
        let hud_colors = if *hud_colors_key == Some(colors_key)
            && let Some(cached_colors) = *hud_colors
        {
            cached_colors
        } else {
            let computed = crate::hud::hud_colors_from_visuals(visuals);
            *hud_colors_key = Some(colors_key);
            *hud_colors = Some(computed);
            computed
        };

        frame_shapes.clear();
        if frame_shapes.capacity() < 48 {
            frame_shapes.reserve(48);
        }

        // 1. Action radio group (Tier 2 raised Cyber-HUD card, zero child Ui scopes / allocs)
        let bg_action = ui.painter().add(Shape::Noop);
        let act_top = ui.cursor().min;
        ui.add_space(2.0);
        let hdr0_entry = crate::hud::fast_prepare_visuals_header_text_cached(
            ui,
            &st.action_group,
            &hud_colors,
            a11y,
            ppp,
            inv_ppp,
            hdr_pos_cached.as_ref().map(|a| a[0]),
            frame_shapes,
        );
        let hdr0 = hdr0_entry.0;
        let first_id = fast_radio(
            ui,
            &mut state.mode,
            FontsCollectorMode::CheckOnly,
            true,
            &st.mode_check,
            a11y,
            frame_shapes,
        );
        if just_opened && let Some(id) = first_id {
            ui.ctx().memory_mut(|m| m.request_focus(id));
        }
        fast_radio(
            ui,
            &mut state.mode,
            FontsCollectorMode::CopyToFolder,
            true,
            &st.mode_folder,
            a11y,
            frame_shapes,
        );
        fast_radio(
            ui,
            &mut state.mode,
            FontsCollectorMode::CopyToScriptFolder,
            !state.is_untitled,
            &st.mode_script_folder,
            a11y,
            frame_shapes,
        );
        fast_radio(
            ui,
            &mut state.mode,
            FontsCollectorMode::CopyToZip,
            true,
            &st.mode_zip,
            a11y,
            frame_shapes,
        );
        fast_radio(
            ui,
            &mut state.mode,
            FontsCollectorMode::AttachToSubtitles,
            !state.running,
            &st.mode_attach,
            a11y,
            frame_shapes,
        );
        fast_radio(
            ui,
            &mut state.mode,
            FontsCollectorMode::SymlinkToFolder,
            !state.running,
            &st.mode_symlink,
            a11y,
            frame_shapes,
        );
        ui.add_space(2.0);
        let act_rect = egui::Rect::from_min_max(
            act_top - Vec2::new(2.0, 0.0),
            egui::pos2(act_top.x + avail_w, ui.cursor().min.y),
        );
        ui.add_space(4.0);

        // 2. Destination group (Tier 2 raised Cyber-HUD card)
        let bg_dest = ui.painter().add(Shape::Noop);
        let dest_top = ui.cursor().min;
        ui.add_space(2.0);
        let hdr1_entry = crate::hud::fast_prepare_visuals_header_text_cached(
            ui,
            &st.dest_group,
            &hud_colors,
            a11y,
            ppp,
            inv_ppp,
            hdr_pos_cached.as_ref().map(|a| a[1]),
            frame_shapes,
        );
        let hdr1 = hdr1_entry.0;
        let dest_enabled = !state.running
            && matches!(
                state.mode,
                FontsCollectorMode::CopyToFolder
                    | FontsCollectorMode::CopyToZip
                    | FontsCollectorMode::SymlinkToFolder
            );
        let open_folder_path = state.resolved_output_folder().map(str::to_owned);
        match state.mode {
            FontsCollectorMode::CopyToFolder
            | FontsCollectorMode::CopyToZip
            | FontsCollectorMode::SymlinkToFolder => {
                ui.horizontal(|ui| {
                    let edit_w = (avail_w - 190.0).clamp(180.0, 340.0);
                    ui.add_enabled(
                        !state.running,
                        egui::TextEdit::singleline(&mut state.destination).desired_width(edit_w),
                    );
                    if fast_button(ui, dest_enabled, &st.browse_btn, a11y, None) {
                        action = FontsCheckAction::BrowseDestination;
                    }
                    if fast_button(
                        ui,
                        !state.running && open_folder_path.is_some(),
                        &st.open_dest_btn,
                        a11y,
                        None,
                    ) && let Some(dir) = open_folder_path
                    {
                        action = FontsCheckAction::OpenDestinationFolder(dir);
                    }
                });
            }
            FontsCollectorMode::CheckOnly
            | FontsCollectorMode::AttachToSubtitles
            | FontsCollectorMode::CopyToScriptFolder => {
                let box_galley = if state.mode == FontsCollectorMode::CopyToScriptFolder {
                    script_folder_galley.as_ref()
                } else {
                    Some(&st.na_text)
                };
                let box_h = box_galley.map_or(0.0, |g| (g.size().y + 6.0).max(22.0));
                let browse_sz = fast_button_size(ui, &st.browse_btn);
                let open_sz = fast_button_size(ui, &st.open_dest_btn);
                let gap = ui.spacing().item_spacing.x;
                let box_w = if box_galley.is_some() {
                    (avail_w - browse_sz.x - open_sz.x - gap * 2.0).clamp(160.0, 380.0)
                } else {
                    0.0
                };
                let row_w = if box_galley.is_some() {
                    box_w + gap + browse_sz.x + gap + open_sz.x
                } else {
                    browse_sz.x + gap + open_sz.x
                };
                let row_h = box_h.max(browse_sz.y).max(open_sz.y);
                let (_, row_rect) = ui.allocate_space(Vec2::new(row_w, row_h));
                let mut x = row_rect.min.x;
                if let Some(bg) = box_galley {
                    let box_rect = egui::Rect::from_min_size(
                        egui::pos2(x, row_rect.center().y - box_h * 0.5),
                        Vec2::new(box_w, box_h),
                    );
                    paint_disabled_dest_box_in_rect(ui, box_rect, bg, frame_shapes);
                    x += box_w + gap;
                }
                let browse_rect = egui::Rect::from_min_size(
                    egui::pos2(x, row_rect.center().y - browse_sz.y * 0.5),
                    browse_sz,
                );
                if fast_button_in_rect(
                    ui,
                    browse_rect,
                    ui.auto_id_with("fc_browse"),
                    dest_enabled,
                    &st.browse_btn,
                    a11y,
                    Some(frame_shapes),
                ) {
                    action = FontsCheckAction::BrowseDestination;
                }
                x += browse_sz.x + gap;
                let open_rect = egui::Rect::from_min_size(
                    egui::pos2(x, row_rect.center().y - open_sz.y * 0.5),
                    open_sz,
                );
                if fast_button_in_rect(
                    ui,
                    open_rect,
                    ui.auto_id_with("fc_open_dest"),
                    !state.running && open_folder_path.is_some(),
                    &st.open_dest_btn,
                    a11y,
                    Some(frame_shapes),
                ) && let Some(dir) = open_folder_path
                {
                    action = FontsCheckAction::OpenDestinationFolder(dir);
                }
            }
        }
        if state.running {
            ui.add_space(3.0);
            let mut pb = egui::ProgressBar::new(state.progress.clamp(0.0, 1.0)).show_percentage();
            if !state.progress_status.is_empty() {
                pb = pb.text(state.progress_status.as_str());
            }
            ui.add(pb);
        }
        ui.add_space(2.0);
        let dest_rect = egui::Rect::from_min_max(
            dest_top - Vec2::new(2.0, 0.0),
            egui::pos2(dest_top.x + avail_w, ui.cursor().min.y),
        );
        ui.add_space(4.0);

        // 3. Log box (Tier 0 recessed well; zero ScrollArea when <= 8 items)
        let hdr2_entry = crate::hud::fast_prepare_visuals_header_text_cached(
            ui,
            &st.log_group,
            &hud_colors,
            a11y,
            ppp,
            inv_ppp,
            hdr_pos_cached.as_ref().map(|a| a[2]),
            frame_shapes,
        );
        let hdr2 = hdr2_entry.0;
        let bg_log = ui.painter().add(Shape::Noop);
        let log_top = ui.cursor().min;
        let total_log_items = log_galleys.len() + jump_galleys.len();
        let line_gap = ui.spacing().item_spacing.y;
        let mut total_log_h = 0.0_f32;
        for (idx, g) in log_galleys.iter().enumerate() {
            if idx > 0 {
                total_log_h += line_gap;
            }
            total_log_h += g.size().y;
        }
        if !jump_galleys.is_empty() {
            #[allow(clippy::cast_precision_loss)]
            let jumps_h = (jump_galleys.len() as f32) * (ui.spacing().interact_size.y + line_gap);
            total_log_h += 4.0 + jumps_h;
        }
        if total_log_items <= 8 && total_log_h <= 185.0 {
            if log_galleys.is_empty() {
                if state.report.is_none() {
                    let (_, rect) = ui.allocate_space(st.ready_text.size());
                    if ui.is_rect_visible(rect) && !st.ready_text.is_empty() {
                        frame_shapes.push(Shape::galley(
                            rect.min,
                            Arc::clone(&st.ready_text),
                            text_color,
                        ));
                    }
                }
            } else {
                for g in log_galleys {
                    let (_, rect) = ui.allocate_space(g.size());
                    if ui.is_rect_visible(rect) && !g.is_empty() {
                        frame_shapes.push(Shape::galley(rect.min, Arc::clone(g), text_color));
                    }
                }
            }
            if !jump_galleys.is_empty() {
                ui.add_space(4.0);
                for (line_idx, g) in jump_galleys {
                    if fast_button(ui, true, g, a11y, Some(frame_shapes)) {
                        action = FontsCheckAction::JumpToLine(*line_idx);
                    }
                }
            }
            ui.add_space(6.0);
            let min_bottom = log_top.y + 135.0;
            if ui.cursor().min.y < min_bottom {
                ui.add_space(min_bottom - ui.cursor().min.y);
            }
        } else {
            ScrollArea::vertical()
                .id_salt("hlouis_missing_fonts_scroll")
                .min_scrolled_height(135.0)
                .max_height(185.0)
                .show(ui, |ui| {
                    ui.set_min_width((avail_w - 8.0).min(log_wrap_w));
                    ui.set_max_width(avail_w - 4.0);
                    for g in log_galleys {
                        paint_galley_line(ui, g);
                    }
                    if !jump_galleys.is_empty() {
                        ui.add_space(4.0);
                        for (line_idx, g) in jump_galleys {
                            if fast_button(ui, true, g, a11y, None) {
                                action = FontsCheckAction::JumpToLine(*line_idx);
                            }
                        }
                    }
                    ui.add_space(6.0);
                });
            ui.add_space(4.0);
        }
        let log_rect_raw = egui::Rect::from_min_max(
            log_top - Vec2::splat(2.0),
            egui::pos2(
                log_top.x + avail_w,
                ui.cursor().min.y.max(log_top.y + 135.0),
            ),
        );
        let new_quad_key = HudQuadKey {
            hdr0,
            hdr1,
            hdr2,
            act_rect_raw: act_rect,
            dest_rect_raw: dest_rect,
            log_rect_raw,
            ppp_bits: ppp.to_bits(),
            colors: hud_colors,
        };
        if hud_quad_key.as_ref() != Some(&new_quad_key) {
            let act_snapped = crate::hud::snap_rect_px_inv(act_rect, ppp, inv_ppp);
            let dest_snapped = crate::hud::snap_rect_px_inv(dest_rect, ppp, inv_ppp);
            let log_snapped = crate::hud::snap_rect_px_inv(log_rect_raw, ppp, inv_ppp);
            let card_stroke = egui::Stroke::new(inv_ppp, hud_colors.border);
            let card_cr = egui::CornerRadius::same(4);
            bg_shapes_cached[0] = Some(RectShape::new(
                act_snapped,
                card_cr,
                hud_colors.card_bg,
                card_stroke,
                egui::StrokeKind::Inside,
            ));
            bg_shapes_cached[1] = Some(RectShape::new(
                dest_snapped,
                card_cr,
                hud_colors.card_bg,
                card_stroke,
                egui::StrokeKind::Inside,
            ));
            bg_shapes_cached[2] = Some(RectShape::new(
                log_snapped,
                egui::CornerRadius::same(3),
                hud_colors.well_bg,
                group_stroke,
                egui::StrokeKind::Inside,
            ));
            *hdr_pos_cached = Some([hdr0_entry, hdr1_entry, hdr2_entry]);
            hud_shapes.clear();
            if hud_shapes.capacity() < 16 {
                hud_shapes.reserve(16);
            }
            crate::hud::push_visuals_section_header_quads_shapes(
                hud_shapes,
                hdr0,
                &hud_colors,
                ppp,
                inv_ppp,
            );
            crate::hud::push_visuals_section_header_quads_shapes(
                hud_shapes,
                hdr1,
                &hud_colors,
                ppp,
                inv_ppp,
            );
            crate::hud::push_visuals_section_header_quads_shapes(
                hud_shapes,
                hdr2,
                &hud_colors,
                ppp,
                inv_ppp,
            );
            crate::hud::push_visuals_elevation_edges_shapes(
                hud_shapes,
                act_snapped,
                &hud_colors,
                2,
                4.0,
                ppp,
                inv_ppp,
            );
            crate::hud::push_visuals_elevation_edges_shapes(
                hud_shapes,
                dest_snapped,
                &hud_colors,
                2,
                4.0,
                ppp,
                inv_ppp,
            );
            crate::hud::push_visuals_elevation_edges_shapes(
                hud_shapes,
                log_snapped,
                &hud_colors,
                0,
                3.0,
                ppp,
                inv_ppp,
            );
            *hud_quad_key = Some(new_quad_key);
        }
        let painter = ui.painter();
        if let Some(ref s0) = bg_shapes_cached[0] {
            painter.set(bg_action, Shape::Rect(s0.clone()));
        }
        if let Some(ref s1) = bg_shapes_cached[1] {
            painter.set(bg_dest, Shape::Rect(s1.clone()));
        }
        if let Some(ref s2) = bg_shapes_cached[2] {
            painter.set(bg_log, Shape::Rect(s2.clone()));
        }
        if !frame_shapes.is_empty() || !hud_shapes.is_empty() {
            painter.extend(frame_shapes.drain(..).chain(hud_shapes.iter().cloned()));
        }

        let [start_clicked, cancel_clicked, help_clicked] =
            ui_theme::fast_dialog_footer_buttons_a11y(
                ui,
                a11y,
                [
                    (&st.start_btn, !state.running, true),
                    (&st.cancel_btn, true, false),
                    (&st.help_btn, true, false),
                ],
            );
        if start_clicked {
            if !state.defer_start_check_to_host
                && let Some(prov) = provider
            {
                state.run_check_localized(script, prov, catalog);
            } else if state.defer_start_check_to_host {
                state.prepare_new_run();
            }
            action = FontsCheckAction::Start;
        } else if cancel_clicked {
            if state.running {
                state.cancel_requested = true;
                action = FontsCheckAction::CancelRunning;
            } else {
                action = FontsCheckAction::Close;
            }
        } else if help_clicked {
            action = FontsCheckAction::Help;
        }
    });

    if action == FontsCheckAction::None
        && ui_theme::modal::consume_dialog_key(ui, popup_was_open, egui::Key::Escape)
    {
        if state.running {
            state.cancel_requested = true;
            action = FontsCheckAction::CancelRunning;
        } else {
            action = FontsCheckAction::Close;
        }
    }

    action
}

fn format_localized_warning(warn: &fonts::FontCheckWarning, catalog: &Catalog) -> String {
    match warn {
        fonts::FontCheckWarning::NoEventsSection => catalog
            .get("dlg-fonts-warn-no-events")
            .unwrap_or("the script has no [Events] section; no fonts were checked")
            .to_owned(),
        fonts::FontCheckWarning::NoRenderedText => catalog
            .get("dlg-fonts-warn-no-text")
            .unwrap_or("no dialogue line contains visible text; no fonts were checked")
            .to_owned(),
        fonts::FontCheckWarning::UnknownStyle { line, style } => {
            let line_s = (line + 1).to_string();
            let mut out = String::new();
            if catalog.format_into(
                "dlg-fonts-warn-unknown-style",
                &[("line", line_s.as_str()), ("style", style.as_str())],
                &mut out,
            ) {
                out
            } else {
                format!(
                    "line {line_s} uses undefined style `{style}`; the default style's font was assumed"
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ass_core::{AssEvent, AssStyle, AssTime};

    #[test]
    fn fonts_check_dynamic_cache_invalidates_across_same_len_log_generation_and_formats_u_codepoint()
     {
        struct GlyphMissProv;
        impl FontAvailability for GlyphMissProv {
            fn has_font(&self, _family: &str) -> bool {
                true
            }
            fn missing_glyphs(&self, _spec: &FontSpec, glyphs: &BTreeSet<char>) -> Vec<char> {
                glyphs.iter().copied().filter(|&c| c == '字').collect()
            }
        }
        let mut script = ScriptFile::new_default();
        let mut st_def = AssStyle::default();
        st_def.set_name("Default");
        st_def.set_fontname("TestFont");
        script.ensure_styles_section_mut().insert_style(0, st_def);
        script
            .ensure_events_section_mut()
            .push_event(AssEvent::dialogue(
                AssTime::from_cs(0),
                AssTime::from_cs(200),
                "字",
            ));

        let mut st = FontsCheckState::default();
        st.run_check(&script, &GlyphMissProv);
        assert!(
            st.log_lines.iter().any(|l| l.text.contains("'字' U+5B57")),
            "expected `'字' U+5B57` format in {:?}",
            st.log_lines
        );
        let gen1 = st.generation;
        st.log_lines = vec![FontsLogLine {
            text: "Line B".to_owned(),
            is_error: false,
        }];
        st.bump_generation();
        assert_ne!(st.generation, gen1);
        let dk1 = compute_dynamic_key(&st, Locale::En, 520.0);
        st.log_lines = vec![FontsLogLine {
            text: "Line C".to_owned(),
            is_error: false,
        }];
        st.bump_generation();
        let dk2 = compute_dynamic_key(&st, Locale::En, 520.0);
        assert_ne!(dk1, dk2);
    }

    #[test]
    fn fonts_check_vi_auto_check_and_locale_switch_use_vietnamese_logs() {
        struct MixedProv;
        impl FontAvailability for MixedProv {
            fn has_font(&self, family: &str) -> bool {
                family.eq_ignore_ascii_case("Arial")
            }
            fn missing_glyphs(&self, _spec: &FontSpec, glyphs: &BTreeSet<char>) -> Vec<char> {
                glyphs.iter().copied().filter(|&c| c == '字').collect()
            }
        }

        let mut script = ScriptFile::new_default();
        let mut st_def = AssStyle::default();
        st_def.set_name("Default");
        st_def.set_fontname("Arial");
        let mut st_miss = AssStyle::default();
        st_miss.set_name("MissStyle");
        st_miss.set_fontname("MissingCollectorFont");
        script.ensure_styles_section_mut().insert_style(0, st_def);
        script.ensure_styles_section_mut().insert_style(1, st_miss);
        let evs = script.ensure_events_section_mut();
        evs.push_event(AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(200),
            "字",
        ));
        let mut ev2 = AssEvent::dialogue(
            AssTime::from_cs(200),
            AssTime::from_cs(400),
            "Missing font line",
        );
        ev2.set_style("MissStyle");
        evs.push_event(ev2);

        let cat_vi = Catalog::for_locale(Locale::Vi);
        let cat_en = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        ctx.set_missing_glyph_policy(egui::MissingGlyphPolicy::Tofu);
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                Vec2::new(720.0, 540.0),
            )),
            ..Default::default()
        };

        let mut state = FontsCheckState::default();
        let mut out = ctx.run_ui(raw.clone(), |ui| {
            let _ = show_fonts_check(ui, &mut state, &script, Some(&MixedProv), &cat_vi);
        });
        out.textures_delta.clear();
        let joined_vi: String = state
            .log_lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            joined_vi.contains("Thiếu phông:") && joined_vi.contains("Thiếu ký tự trong"),
            "expected Vietnamese missing font/glyph logs, got:\n{joined_vi}"
        );
        assert!(
            !joined_vi.contains("Missing font:") && !joined_vi.contains("Missing glyphs in"),
            "found English log leak in vi_VN:\n{joined_vi}"
        );

        // Switching locale EN -> VI re-localizes existing report logs immediately.
        let mut state_en = FontsCheckState::default();
        let mut out_en = ctx.run_ui(raw.clone(), |ui| {
            let _ = show_fonts_check(ui, &mut state_en, &script, Some(&MixedProv), &cat_en);
        });
        out_en.textures_delta.clear();
        assert!(
            state_en
                .log_lines
                .iter()
                .any(|l| l.text.contains("Missing font:"))
        );
        let mut out_vi2 = ctx.run_ui(raw, |ui| {
            let _ = show_fonts_check(ui, &mut state_en, &script, Some(&MixedProv), &cat_vi);
        });
        out_vi2.textures_delta.clear();
        assert!(
            state_en
                .log_lines
                .iter()
                .all(|l| !l.text.contains("Missing font:") && !l.text.contains("Missing glyphs in")),
            "switching EN -> VI left English logs: {:?}",
            state_en.log_lines
        );
    }

    #[test]
    fn fonts_check_wraps_long_log_lines_and_keeps_modal_width_compact() {
        let script = ScriptFile::new_default();
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        ctx.set_missing_glyph_policy(egui::MissingGlyphPolicy::Tofu);
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                Vec2::new(1600.0, 900.0),
            )),
            ..Default::default()
        };

        let mut state = FontsCheckState {
            log_lines: vec![FontsLogLine {
                text: format!("Missing glyphs in 'Arial': {}", "'字' U+5B57, ".repeat(28)),
                is_error: true,
            }],
            ..FontsCheckState::default()
        };
        state.bump_generation();

        let mut win_width = 0.0_f32;
        for _ in 0..3 {
            let mut out = ctx.run_ui(raw.clone(), |ui| {
                let resp = egui::Window::new("Fonts Collector")
                    .default_size(Vec2::new(560.0, 475.0))
                    .resizable(false)
                    .show(ui.ctx(), |ui| {
                        let _ = show_fonts_check(ui, &mut state, &script, None, &cat);
                    });
                if let Some(inner) = resp {
                    win_width = inner.response.rect.width();
                }
            });
            out.textures_delta.clear();
        }
        assert!(
            win_width > 400.0 && win_width <= 720.0,
            "Fonts Collector stretched modal to {win_width} px with 300+ char log line"
        );
    }

    #[test]
    fn fonts_check_honors_weight_italic_embedded_fonts_and_localized_warnings() {
        struct StyledOnlyRegular;
        impl FontAvailability for StyledOnlyRegular {
            fn has_font(&self, family: &str) -> bool {
                family.eq_ignore_ascii_case("CustomSans")
            }

            fn has_font_styled(&self, family: &str, weight: u16, italic: bool) -> bool {
                family.eq_ignore_ascii_case("CustomSans") && weight < 700 && !italic
            }
        }

        // 1. Bold style variant must fail when only Regular (weight 400) is installed.
        let bold_script = ass_core::parse_ass(
            "[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
             Style: Default,CustomSans,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,-1,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
             [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
             Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,Bold line\n",
        )
        .value;
        let cat_en = Catalog::for_locale(Locale::En);
        let cat_vi = Catalog::for_locale(Locale::Vi);
        let mut fc_state = FontsCheckState::default();
        fc_state.run_check_localized(&bold_script, &StyledOnlyRegular, &cat_en);
        let rep = fc_state.report.as_ref().expect("report");
        assert_eq!(rep.missing_fonts.len(), 1);
        assert!(fc_state.log_lines.iter().any(|l| l.text.contains("Bold")));

        // 2. Embedded [Fonts] attachment prevents missing_fonts false positive.
        let attached_script = ass_core::parse_ass(
            "[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
             Style: Default,EmbeddedOnly,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
             [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
             Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,Hello\n\n\
             [Fonts]\nfontname: EmbeddedOnly.ttf\n!!##\n",
        )
        .value;
        fc_state.run_check_localized(&attached_script, &StyledOnlyRegular, &cat_en);
        assert!(
            fc_state
                .report
                .as_ref()
                .expect("report")
                .missing_fonts
                .is_empty(),
            "attached [Fonts] font must not be reported as missing"
        );

        // 3. Localized FontCheckWarning formatting works cleanly without panic.
        let empty_script = ScriptFile::new_default();
        fc_state.run_check_localized(&empty_script, &StyledOnlyRegular, &cat_vi);
        assert_ne!(fc_state.log_lines.len(), 0);
        assert!(
            format_localized_warning(
                &fonts::FontCheckWarning::UnknownStyle {
                    line: 2,
                    style: "Ghost".to_owned(),
                },
                &cat_en
            )
            .contains("Ghost")
        );
    }

    #[test]
    fn file_new08_fonts_check_external_report_tracks_locale_and_start_clears_stale_log() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable;
        use std::cell::RefCell;
        use std::rc::Rc;

        struct MissProv;
        impl FontAvailability for MissProv {
            fn has_font(&self, _family: &str) -> bool {
                false
            }
        }

        let mut script = ScriptFile::new_default();
        let mut st_def = AssStyle::default();
        st_def.set_name("Default");
        st_def.set_fontname("MissingHostFont");
        script.ensure_styles_section_mut().insert_style(0, st_def);
        script
            .ensure_events_section_mut()
            .push_event(AssEvent::dialogue(
                AssTime::from_cs(0),
                AssTime::from_cs(200),
                "Sample",
            ));

        let cat_en = Catalog::for_locale(Locale::En);
        let cat_vi = Catalog::for_locale(Locale::Vi);

        let mut host_tmp = FontsCheckState::default();
        host_tmp.run_check_localized(&script, &MissProv, &cat_en);
        // Simulate host `poll_fonts_collector` populating `report` + `log_lines` with `report_locale: None`.
        let seeded_state = FontsCheckState {
            report: host_tmp.report.clone(),
            log_lines: host_tmp.log_lines.clone(),
            report_locale: None,
            defer_start_check_to_host: true,
            ..FontsCheckState::default()
        };
        assert!(
            seeded_state
                .log_lines
                .iter()
                .any(|l| l.text.contains("Missing font:")),
            "expected seeded English font log"
        );

        let shared = Rc::new(RefCell::new((
            seeded_state,
            cat_en.clone(),
            FontsCheckAction::None,
        )));
        let ui_shared = Rc::clone(&shared);
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let mut fonts_set = false;
        let mut h = Harness::builder()
            .with_size(Vec2::new(560.0, 520.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !fonts_set {
                    ui.ctx().set_fonts(fonts.clone());
                    fonts_set = true;
                }
                let mut g = ui_shared.borrow_mut();
                let cat = g.1.clone();
                let act = show_fonts_check(ui, &mut g.0, &script, None, &cat);
                if act != FontsCheckAction::None {
                    g.2 = act;
                }
            });
        h.run();

        // Switching EN -> VI must re-translate even when host initially left `report_locale == None`.
        shared.borrow_mut().1 = cat_vi.clone();
        h.run();
        assert!(
            shared
                .borrow()
                .0
                .log_lines
                .iter()
                .any(|l| l.text.contains("Thiếu phông:")),
            "expected Vietnamese font log after EN->VI switch, got: {:?}",
            shared.borrow().0.log_lines
        );

        // Clicking Start! in deferred host mode must clear stale previous-run log lines immediately.
        let start_lbl = cat_vi
            .get("dlg-fc-start")
            .or_else(|| cat_vi.get("btn-start"))
            .unwrap_or("Start!")
            .to_owned();
        h.get_by_label(&start_lbl).click();
        h.run();
        assert_eq!(shared.borrow().2, FontsCheckAction::Start);
        assert!(
            shared.borrow().0.log_lines.is_empty(),
            "Start! must clear stale previous-run log_lines: {:?}",
            shared.borrow().0.log_lines
        );
    }

    #[test]
    fn fonts_check_log_well_reserves_bottom_padding_past_last_line() {
        let script = ScriptFile::new_default();
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                Vec2::new(640.0, 560.0),
            )),
            ..Default::default()
        };

        // 7 log lines exceed 135 px height while staying in the <= 8 non-scrolling well branch.
        let mut state = FontsCheckState {
            log_lines: (0..7)
                .map(|i| FontsLogLine {
                    text: format!("Missing font: SampleFont{i} (Regular)"),
                    is_error: true,
                })
                .collect(),
            ..FontsCheckState::default()
        };
        state.bump_generation();

        let mut well_rect = None;
        let mut last_shapes = Vec::new();
        for _ in 0..3 {
            let mut out = ctx.run_ui(raw.clone(), |ui| {
                let _ = show_fonts_check(ui, &mut state, &script, None, &cat);
            });
            last_shapes = out.shapes.clone();
            out.textures_delta.clear();
        }
        let well_fill = ctx.global_style().visuals.extreme_bg_color;
        let mut max_text_bottom = f32::NEG_INFINITY;
        for cs in &last_shapes {
            if let Shape::Rect(r) = &cs.shape
                && r.fill == well_fill
                && r.rect.height() >= 130.0
            {
                well_rect = Some(r.rect);
            }
        }
        let well = well_rect.expect("fonts collector log well rect");
        for cs in &last_shapes {
            if let Shape::Text(ts) = &cs.shape
                && well.x_range().contains(ts.pos.x)
                && well.y_range().contains(ts.pos.y)
            {
                let bottom = ts.pos.y + ts.galley.rect.max.y;
                if bottom > max_text_bottom {
                    max_text_bottom = bottom;
                }
            }
        }
        assert!(max_text_bottom.is_finite(), "expected painted log text");
        let gap = well.max.y - max_text_bottom;
        assert!(
            gap >= 6.0,
            "expected >= 6 px bottom padding below last log line (well bottom {}, text bottom {}, gap {})",
            well.max.y,
            max_text_bottom,
            gap
        );
    }
}
