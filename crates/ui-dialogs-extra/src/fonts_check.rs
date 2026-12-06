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
}

impl FontsCheckState {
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
        let adapter = FamilyOnlyAdapter(provider);
        let report = check_fonts(script, &adapter);
        self.rebuild_log_from_report_localized(&report, catalog);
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
}

#[inline]
fn hash_str_quick(s: &str) -> u64 {
    let mut h = 0x517C_C1B7_2722_0A95u64 ^ (s.len() as u64);
    for &b in s.as_bytes() {
        h = h.wrapping_mul(0x0100_0000_01B3) ^ u64::from(b);
    }
    h
}

fn compute_dynamic_key(state: &FontsCheckState, locale: Locale) -> DynamicCacheKey {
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
    DynamicCacheKey {
        locale,
        generation: state.generation,
        log_len: state.log_lines.len(),
        all_logs_hash,
        missing_len,
        missing_glyphs_len,
        script_folder_hash,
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
fn fast_radio(
    ui: &mut Ui,
    current: &mut FontsCollectorMode,
    option: FontsCollectorMode,
    enabled: bool,
    galley: &Arc<Galley>,
    a11y: bool,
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
    enabled.then_some(id)
}

#[inline]
fn paint_disabled_dest_box_in_rect(ui: &Ui, rect: egui::Rect, galley: &Arc<Galley>) {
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
    clicked
}

/// Paints a lightweight labeled button directly on `ui` using a cached `Galley`.
#[inline]
fn fast_button(ui: &mut Ui, enabled: bool, galley: &Arc<Galley>, a11y: bool) -> bool {
    let size = fast_button_size(ui, galley);
    let (id, rect) = ui.allocate_space(size);
    fast_button_in_rect(ui, rect, id, enabled, galley, a11y)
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

        let a11y = cfg!(debug_assertions) || ui.ctx().has_accesskit_node(egui::accesskit_root_id());
        let group_stroke = ui.visuals().widgets.noninteractive.bg_stroke;
        let group_radius = ui.visuals().widgets.noninteractive.corner_radius;
        let avail_w = ui.available_width().max(420.0);

        // 1. Action radio group (flat painted frame, zero child Ui scopes)
        let bg_action = ui.painter().add(Shape::Noop);
        let act_top = ui.cursor().min;
        paint_galley_line(ui, &st.action_group);
        let first_id = fast_radio(
            ui,
            &mut state.mode,
            FontsCollectorMode::CheckOnly,
            true,
            &st.mode_check,
            a11y,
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
        );
        fast_radio(
            ui,
            &mut state.mode,
            FontsCollectorMode::CopyToScriptFolder,
            !state.is_untitled,
            &st.mode_script_folder,
            a11y,
        );
        fast_radio(
            ui,
            &mut state.mode,
            FontsCollectorMode::CopyToZip,
            true,
            &st.mode_zip,
            a11y,
        );
        fast_radio(
            ui,
            &mut state.mode,
            FontsCollectorMode::AttachToSubtitles,
            !state.running,
            &st.mode_attach,
            a11y,
        );
        fast_radio(
            ui,
            &mut state.mode,
            FontsCollectorMode::SymlinkToFolder,
            !state.running,
            &st.mode_symlink,
            a11y,
        );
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
                    ui.add_enabled(
                        !state.running,
                        egui::TextEdit::singleline(&mut state.destination).desired_width(250.0),
                    );
                    if fast_button(ui, dest_enabled, &st.browse_btn, a11y) {
                        action = FontsCheckAction::BrowseDestination;
                    }
                    if fast_button(
                        ui,
                        !state.running && open_folder_path.is_some(),
                        &st.open_dest_btn,
                        a11y,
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
                    cache.script_folder_galley.as_ref()
                } else {
                    Some(&st.na_text)
                };
                let box_w = if box_galley.is_some() { 340.0 } else { 0.0 };
                let box_h = box_galley.map_or(0.0, |g| (g.size().y + 6.0).max(22.0));
                let browse_sz = fast_button_size(ui, &st.browse_btn);
                let open_sz = fast_button_size(ui, &st.open_dest_btn);
                let gap = ui.spacing().item_spacing.x;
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
                    paint_disabled_dest_box_in_rect(ui, box_rect, bg);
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
                    if fast_button(ui, true, g, a11y) {
                        action = FontsCheckAction::JumpToLine(*line_idx);
                    }
                }
            }
            let min_bottom = log_top.y + 135.0;
            if ui.cursor().min.y < min_bottom {
                ui.add_space(min_bottom - ui.cursor().min.y);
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
                            if fast_button(ui, true, g, a11y) {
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
            bg_log,
            Shape::Rect(RectShape::new(
                log_rect,
                group_radius,
                ui.visuals().extreme_bg_color,
                group_stroke,
                egui::StrokeKind::Inside,
            )),
        );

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
            if let Some(prov) = provider {
                state.run_check_localized(script, prov, catalog);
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

    if action == FontsCheckAction::None && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        if state.running {
            state.cancel_requested = true;
            action = FontsCheckAction::CancelRunning;
        } else {
            action = FontsCheckAction::Close;
        }
    }

    action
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
        let dk1 = compute_dynamic_key(&st, Locale::En);
        st.log_lines = vec![FontsLogLine {
            text: "Line C".to_owned(),
            is_error: false,
        }];
        st.bump_generation();
        let dk2 = compute_dynamic_key(&st, Locale::En);
        assert_ne!(dk1, dk2);
    }
}
