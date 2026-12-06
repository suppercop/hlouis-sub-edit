//! Full 7-page Aegisub-style Preferences dialog (`egui 0.37`) bound to [`settings::AppSettings`]
//! and [`aegisub_config`], featuring injectable `%APPDATA%\Aegisub\config.json` import and live
//! theme / Eye Comfort preview.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod hotkeys_editor;

use aegisub_config::import_config_json;
use commands::CommandRegistry;
use egui::{Color32, Galley, Sense, TextStyle, Ui, Vec2};
use i18n_catalog::{Catalog, Locale};
use settings::{AppSettings, HiddenTagMarker, ThemeMode};
use std::fs;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use ui_theme::{GalleyEpoch, ThemeController, resolve_theme_spec};

/// Navigation pages matching Aegisub 3.5.1's Preferences tree (minus legacy Automation and
/// standalone Hotkeys).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::manual_non_exhaustive)]
pub enum PrefsPage {
    General,
    Audio,
    Video,
    InterfaceColours,
    #[doc(hidden)]
    Hotkeys,
    Spelling,
    Advanced,
}

impl PrefsPage {
    /// All 6 visible pages in sidebar display order.
    pub const ALL: [Self; 6] = [
        Self::General,
        Self::Audio,
        Self::Video,
        Self::InterfaceColours,
        Self::Spelling,
        Self::Advanced,
    ];

    /// Fluent key for this page's sidebar label.
    #[must_use]
    pub const fn ftl_key(self) -> &'static str {
        match self {
            Self::General => "prefs-page-general",
            Self::Audio => "prefs-page-audio",
            Self::Video => "prefs-page-video",
            Self::InterfaceColours => "prefs-page-interface",
            Self::Hotkeys => "prefs-page-hotkeys",
            Self::Spelling => "prefs-page-spelling",
            Self::Advanced => "prefs-page-advanced",
        }
    }
}

/// Cached text galleys for the Preferences shell & General page so steady-state frames avoid
/// re-allocating `String` / `LayoutJob` for static labels, numeric values, and sidebar buttons.
#[derive(Clone, Default)]
struct ChromeGalleyCache {
    epoch: GalleyEpoch,
    last_pass: u64,
    generation: u64,
    locale: Option<Locale>,
    font_sizes: (u32, u32, u32),
    sidebar: Option<[Arc<Galley>; 6]>,
    general_heading: Option<Arc<Galley>>,
    undo_label: Option<Arc<Galley>>,
    max_recent_label: Option<Arc<Galley>>,
    update_check: Option<Arc<Galley>>,
    autosave_heading: Option<Arc<Galley>>,
    autosave_enabled: Option<Arc<Galley>>,
    autosave_interval_label: Option<Arc<Galley>>,
    autosave_keep_label: Option<Arc<Galley>>,
    autosave_retention_info: Option<Arc<Galley>>,
    import_btn: Option<Arc<Galley>>,
    ok_btn: Option<Arc<Galley>>,
    cancel_btn: Option<Arc<Galley>>,
    /// Cached numeric display galleys for the 4 General-page `DragValue` controls:
    /// `[undo_levels, max_recent_files, autosave.interval_seconds, autosave.keep_count]`.
    num_galleys: [Option<(u64, Arc<Galley>)>; 4],
    /// Lazily populated galleys for the `Interface / Colours` page (`None` until visited).
    interface: Option<InterfaceGalleyCache>,
}

#[derive(Clone)]
struct InterfaceGalleyCache {
    heading: Arc<Galley>,
    theme_modes: [Arc<Galley>; 7],
    eye_strength_text: &'static str,
    eye_schedule: Arc<Galley>,
    perf_overlay: Arc<Galley>,
    grid_heading: Arc<Galley>,
    hidden_marker_lbl: Arc<Galley>,
    marker_labels: [&'static str; 4],
    hide_karaoke_markers: Arc<Galley>,
}

const THEME_MODE_ITEMS: [(ThemeMode, &str, &str); 7] = [
    (ThemeMode::System, "prefs-theme-system", "System"),
    (ThemeMode::Light, "theme-light", "Light"),
    (ThemeMode::Dark, "theme-dark", "Dark"),
    (ThemeMode::AquaSplash, "theme-aqua-splash", "Aqua Splash"),
    (
        ThemeMode::EyeComfortLight,
        "prefs-theme-eye-light-paren",
        "Eye Comfort (Light)",
    ),
    (
        ThemeMode::EyeComfortDark,
        "prefs-theme-eye-dark-paren",
        "Eye Comfort (Dark)",
    ),
    (
        ThemeMode::EyeComfortAquaSplash,
        "prefs-theme-eye-aqua-paren",
        "Eye Comfort (Aqua Splash)",
    ),
];

impl InterfaceGalleyCache {
    fn build(ui: &Ui, catalog: &Catalog) -> Self {
        let style = ui.style();
        let body_font = TextStyle::Body.resolve(style);
        let button_font = TextStyle::Button.resolve(style);
        let heading_font = TextStyle::Heading.resolve(style);
        let strong_font = egui::FontId::new(body_font.size, egui::FontFamily::Proportional);
        ui.ctx().fonts_mut(|f| {
            let mut layout = |text: &str, font: &egui::FontId| {
                f.layout_no_wrap(text.to_owned(), font.clone(), Color32::PLACEHOLDER)
            };
            Self {
                heading: layout(
                    catalog
                        .get("prefs-page-interface")
                        .unwrap_or("Interface / Colours"),
                    &heading_font,
                ),
                theme_modes: THEME_MODE_ITEMS
                    .map(|(_, key, fb)| layout(catalog.get(key).unwrap_or(fb), &button_font)),
                eye_strength_text: catalog
                    .get("prefs-eye-comfort-strength")
                    .unwrap_or("Eye Comfort strength"),
                eye_schedule: layout(
                    catalog
                        .get("prefs-eye-comfort-schedule")
                        .unwrap_or("Schedule Eye Comfort automatically"),
                    &body_font,
                ),
                perf_overlay: layout(
                    catalog
                        .get("prefs-iface-perf-overlay")
                        .unwrap_or("Show performance overlay in status bar"),
                    &body_font,
                ),
                grid_heading: layout(
                    catalog.get("prefs-iface-grid").unwrap_or("Grid"),
                    &strong_font,
                ),
                hidden_marker_lbl: layout(
                    catalog
                        .get("prefs-iface-hidden-marker")
                        .unwrap_or("Hidden tag marker:"),
                    &body_font,
                ),
                marker_labels: [
                    catalog
                        .get("prefs-iface-marker-circle")
                        .unwrap_or("Aegisub circle"),
                    catalog.get("prefs-iface-marker-dot").unwrap_or("Small dot"),
                    catalog
                        .get("prefs-iface-marker-sun")
                        .unwrap_or("Aegisub sun"),
                    catalog.get("prefs-iface-marker-none").unwrap_or("None"),
                ],
                hide_karaoke_markers: layout(
                    catalog.get("prefs-iface-hide-karaoke-markers").unwrap_or(
                        r"Hide markers for karaoke-only blocks ({\k \kf \ko \K} with nothing else)",
                    ),
                    &body_font,
                ),
            }
        })
    }
}

impl std::fmt::Debug for ChromeGalleyCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChromeGalleyCache")
            .field("generation", &self.generation)
            .field("locale", &self.locale)
            .finish_non_exhaustive()
    }
}

impl ChromeGalleyCache {
    fn sync(&mut self, ui: &Ui, catalog: &Catalog) {
        let epoch_gen = self.epoch.sync(ui.ctx());
        let loc = catalog.locale();
        let style = ui.style();
        let body_font = TextStyle::Body.resolve(style);
        let button_font = TextStyle::Button.resolve(style);
        let heading_font = TextStyle::Heading.resolve(style);
        let sizes = (
            body_font.size.to_bits(),
            button_font.size.to_bits(),
            heading_font.size.to_bits(),
        );
        if self.generation == epoch_gen
            && self.locale == Some(loc)
            && self.font_sizes == sizes
            && self.sidebar.is_some()
        {
            return;
        }

        ui.ctx().fonts_mut(|f| {
            let mut layout = |text: &str, font: &egui::FontId| {
                f.layout_no_wrap(text.to_owned(), font.clone(), Color32::PLACEHOLDER)
            };
            self.sidebar = Some(PrefsPage::ALL.map(|p| {
                let label = catalog.get(p.ftl_key()).unwrap_or(p.ftl_key());
                layout(label, &button_font)
            }));
            self.general_heading = Some(layout(
                catalog.get("prefs-page-general").unwrap_or("General"),
                &heading_font,
            ));
            self.undo_label = Some(layout(
                catalog.get("prefs-undo-levels").unwrap_or("Undo levels:"),
                &body_font,
            ));
            self.max_recent_label = Some(layout(
                catalog
                    .get("prefs-max-recent-files")
                    .unwrap_or("Max recent files:"),
                &body_font,
            ));
            self.update_check = Some(layout(
                catalog
                    .get("prefs-update-check")
                    .unwrap_or("Opt-in update check"),
                &body_font,
            ));
            self.autosave_heading = Some(layout(
                catalog.get("prefs-autosave-heading").unwrap_or("Autosave"),
                &heading_font,
            ));
            self.autosave_enabled = Some(layout(
                catalog
                    .get("prefs-autosave-enabled")
                    .unwrap_or("Enable autosave"),
                &body_font,
            ));
            self.autosave_interval_label = Some(layout(
                catalog
                    .get("prefs-autosave-interval")
                    .unwrap_or("Autosave interval (seconds):"),
                &body_font,
            ));
            self.autosave_keep_label = Some(layout(
                catalog
                    .get("prefs-autosave-keep-count")
                    .unwrap_or("Keep versions per file:"),
                &body_font,
            ));
            self.autosave_retention_info = Some(layout(
                catalog.get("prefs-autosave-retention").unwrap_or(
                    "Snapshots are kept per file up to keep count (File > Open Autosaved Subtitles).",
                ),
                &body_font,
            ));
            self.import_btn = Some(layout(
                catalog
                    .get("prefs-import-aegisub")
                    .unwrap_or("Import my Aegisub settings..."),
                &button_font,
            ));
            self.ok_btn = Some(layout(catalog.get("btn-ok").unwrap_or("OK"), &button_font));
            self.cancel_btn = Some(layout(
                catalog.get("btn-cancel").unwrap_or("Cancel"),
                &button_font,
            ));
        });
        self.num_galleys = [None, None, None, None];
        self.interface = None;
        self.generation = epoch_gen;
        self.locale = Some(loc);
        self.font_sizes = sizes;
    }

    /// Returns a cached numeric galley for `slot`, re-shaping only when `value` changes.
    fn numeric_galley(&mut self, ui: &Ui, slot: usize, value: u64) -> Arc<Galley> {
        if let Some((cached_val, ref g)) = self.num_galleys[slot]
            && cached_val == value
        {
            return Arc::clone(g);
        }
        let btn_font = TextStyle::Button.resolve(ui.style());
        let g = ui
            .ctx()
            .fonts_mut(|f| f.layout_no_wrap(value.to_string(), btn_font, Color32::PLACEHOLDER));
        self.num_galleys[slot] = Some((value, Arc::clone(&g)));
        g
    }
}

/// Persistent UI state for the Preferences dialog.
#[derive(Debug, Clone)]
pub struct PreferencesDialogState {
    pub active_page: PrefsPage,
    pub aegisub_config_path: PathBuf,
    pub hotkey_filter: String,
    pub hotkey_editor: hotkeys_editor::HotkeyEditorState,
    pub import_status: Option<String>,
    active_drag_slot: Option<usize>,
    pending_drag_focus_slot: Option<usize>,
    chrome_cache: ChromeGalleyCache,
    session_snapshot: Option<(AppSettings, CommandRegistry)>,
}

impl Default for PreferencesDialogState {
    fn default() -> Self {
        Self {
            active_page: PrefsPage::General,
            aegisub_config_path: default_aegisub_config_path(),
            hotkey_filter: String::new(),
            hotkey_editor: hotkeys_editor::HotkeyEditorState::default(),
            import_status: None,
            active_drag_slot: None,
            pending_drag_focus_slot: None,
            chrome_cache: ChromeGalleyCache::default(),
            session_snapshot: None,
        }
    }
}

impl PreferencesDialogState {
    /// Captures the initial `(AppSettings, CommandRegistry)` before an editing session if not
    /// already active so Cancel / X / Esc can revert every live preference and hotkey edit.
    pub fn begin_session(&mut self, settings: &AppSettings, commands: &CommandRegistry) {
        if self.session_snapshot.is_none() {
            self.session_snapshot = Some((settings.clone(), commands.clone()));
        }
    }

    /// Commits the active Preferences session and discards its rollback snapshot.
    pub fn commit_session(&mut self) {
        self.session_snapshot = None;
        self.hotkey_editor.capturing = false;
    }

    /// Reverts `settings` and `commands` back to the session snapshot captured on open (if any),
    /// clearing hotkey capture state and invalidating cached hotkey rows.
    pub fn cancel_session(
        &mut self,
        settings: &mut AppSettings,
        commands: &mut CommandRegistry,
    ) -> bool {
        self.hotkey_editor.invalidate_cache();
        self.hotkey_editor.capturing = false;
        self.hotkey_editor.status_message = None;
        if let Some((saved_settings, saved_commands)) = self.session_snapshot.take() {
            *settings = saved_settings;
            *commands = saved_commands;
            true
        } else {
            false
        }
    }
}

/// Resolves the default Aegisub `config.json` path (`%APPDATA%\Aegisub\config.json` on Windows,
/// `~/.aegisub/config.json` on Unix).
#[must_use]
pub fn default_aegisub_config_path() -> PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA") {
        return PathBuf::from(appdata).join("Aegisub").join("config.json");
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".aegisub").join("config.json");
    }
    PathBuf::from("Aegisub").join("config.json")
}

/// Imports an Aegisub `config.json` file from `path` into `settings`, returning a summary string.
///
/// # Errors
/// Returns a human-readable error if the file cannot be read or parsed.
pub fn import_aegisub_settings_from_path(
    path: &Path,
    settings: &mut AppSettings,
) -> Result<String, String> {
    let raw =
        fs::read_to_string(path).map_err(|e| format!("Failed to read {}: {e}", path.display()))?;
    let imported =
        import_config_json(&raw).map_err(|e| format!("Invalid Aegisub config.json: {e}"))?;
    settings.import_from_aegisub(&imported);
    settings.validate_and_clamp();
    Ok(format!(
        "Imported Aegisub settings from {} (lead-in={}ms, lead-out={}ms)",
        path.display(),
        settings.audio.lead_in_ms,
        settings.audio.lead_out_ms
    ))
}

/// Outcome returned by [`show_preferences_dialog`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrefsDialogAction {
    None,
    ApplyAndClose,
    Cancel,
}

pub(crate) fn fast_selectable_inner(
    ui: &mut Ui,
    selected: bool,
    galley: &Arc<Galley>,
    min_width: f32,
    center_text: bool,
) -> egui::Response {
    let pad = ui.spacing().button_padding;
    let size = Vec2::new(
        (galley.size().x + pad.x * 2.0).max(min_width),
        (galley.size().y + pad.y * 2.0).max(ui.spacing().interact_size.y),
    );
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    resp.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::Button, ui.is_enabled(), selected, galley.text())
    });
    if ui.is_rect_visible(rect) {
        let visuals = ui.style().interact_selectable(&resp, selected);
        let painter = ui.painter();
        if selected || resp.hovered() || resp.has_focus() {
            painter.rect(
                rect,
                visuals.corner_radius,
                visuals.bg_fill,
                visuals.bg_stroke,
                egui::StrokeKind::Inside,
            );
        }
        let x = if center_text {
            rect.center().x - galley.size().x * 0.5
        } else {
            rect.min.x + pad.x
        };
        let pos = egui::pos2(x, rect.center().y - galley.size().y * 0.5);
        painter.galley(pos, Arc::clone(galley), visuals.text_color());
    }
    resp
}

/// Renders a cached selectable chip directly without `WidgetText` overhead.
fn fast_selectable_chip(ui: &mut Ui, selected: bool, galley: &Arc<Galley>) -> bool {
    fast_selectable_inner(ui, selected, galley, 0.0, true).clicked()
}

/// Renders a cached sidebar selectable row directly without `WidgetText` overhead.
fn fast_sidebar_item(ui: &mut Ui, selected: bool, galley: &Arc<Galley>) -> egui::Response {
    fast_selectable_inner(ui, selected, galley, 142.0, false)
}

/// Renders a cached checkbox directly without `WidgetText` overhead.
pub(crate) fn fast_checkbox(ui: &mut Ui, checked: &mut bool, galley: &Arc<Galley>) {
    let icon_w = ui.spacing().icon_width;
    let icon_gap = ui.spacing().icon_spacing;
    let size = Vec2::new(
        icon_w + icon_gap + galley.size().x,
        galley
            .size()
            .y
            .max(icon_w)
            .max(ui.spacing().interact_size.y),
    );
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    if resp.clicked() {
        *checked = !*checked;
    }
    resp.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::Role::CheckBox,
            ui.is_enabled(),
            *checked,
            galley.text(),
        )
    });
    if ui.is_rect_visible(rect) {
        let visuals = ui.style().interact(&resp);
        let painter = ui.painter();
        let box_rect = egui::Rect::from_center_size(
            egui::pos2(rect.min.x + icon_w * 0.5, rect.center().y),
            Vec2::splat(icon_w),
        );
        painter.rect(
            box_rect,
            visuals.corner_radius,
            visuals.bg_fill,
            visuals.bg_stroke,
            egui::StrokeKind::Inside,
        );
        if *checked {
            let s = box_rect.shrink(3.0);
            painter.line_segment(
                [
                    egui::pos2(s.min.x, s.center().y),
                    egui::pos2(s.center().x - 1.0, s.max.y),
                ],
                visuals.fg_stroke,
            );
            painter.line_segment(
                [
                    egui::pos2(s.center().x - 1.0, s.max.y),
                    egui::pos2(s.max.x, s.min.y),
                ],
                visuals.fg_stroke,
            );
        }
        let text_pos = egui::pos2(
            rect.min.x + icon_w + icon_gap,
            rect.center().y - galley.size().y * 0.5,
        );
        painter.galley(text_pos, Arc::clone(galley), visuals.text_color());
    }
}

/// Renders a cached label directly on `ui` without `WidgetText` overhead.
pub(crate) fn paint_galley(ui: &mut Ui, galley: &Arc<Galley>) {
    let (rect, _) = ui.allocate_exact_size(galley.size(), Sense::hover());
    if ui.is_rect_visible(rect) {
        ui.painter()
            .galley(rect.min, Arc::clone(galley), ui.visuals().text_color());
    }
}

/// Renders a cached button directly on `ui` without `WidgetText` overhead.
pub(crate) fn fast_button(ui: &mut Ui, galley: &Arc<Galley>) -> bool {
    let pad = ui.spacing().button_padding;
    let size = Vec2::new(
        galley.size().x + pad.x * 2.0,
        (galley.size().y + pad.y * 2.0).max(ui.spacing().interact_size.y),
    );
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    resp.widget_info(|| {
        egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), galley.text())
    });
    if ui.is_rect_visible(rect) {
        let visuals = ui.style().interact(&resp);
        let painter = ui.painter();
        painter.rect(
            rect,
            visuals.corner_radius,
            visuals.weak_bg_fill,
            visuals.bg_stroke,
            egui::StrokeKind::Inside,
        );
        let pos = egui::pos2(
            rect.center().x - galley.size().x * 0.5,
            rect.center().y - galley.size().y * 0.5,
        );
        painter.galley(pos, Arc::clone(galley), visuals.text_color());
    }
    resp.clicked()
}

pub use hotkeys_editor::{
    HotkeyFilterKind, HotkeysDialogAction, StandaloneHotkeysState, default_aegisub_hotkey_path,
    import_aegisub_hotkeys_from_path, show_hotkeys_dialog,
};

/// Renders the 6-page Preferences dialog into `ui`, applying live theme previews to `theme_ctl`.
pub fn show_preferences_dialog(
    ui: &mut Ui,
    state: &mut PreferencesDialogState,
    settings: &mut AppSettings,
    theme_ctl: &mut ThemeController,
    commands: &mut CommandRegistry,
    catalog: &Catalog,
) -> PrefsDialogAction {
    let mut action = PrefsDialogAction::None;
    state.begin_session(settings, commands);
    let cur_pass = ui.ctx().cumulative_pass_nr();
    let just_opened = cur_pass.saturating_sub(state.chrome_cache.last_pass) > 1;
    state.chrome_cache.last_pass = cur_pass;
    state.chrome_cache.sync(ui, catalog);

    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.set_min_width(150.0);
            if let Some(ref sidebar) = state.chrome_cache.sidebar {
                for (page, galley) in PrefsPage::ALL.iter().copied().zip(sidebar.iter()) {
                    let resp = fast_sidebar_item(ui, state.active_page == page, galley);
                    if just_opened && page == PrefsPage::General {
                        resp.request_focus();
                    }
                    if resp.clicked() {
                        state.active_page = page;
                    }
                }
            }
        });

        ui.separator();

        ui.vertical(|ui| {
            ui.set_min_width(420.0);
            match state.active_page {
                PrefsPage::General => show_general_page(ui, state, settings),
                PrefsPage::Audio => show_audio_page(ui, settings, catalog),
                PrefsPage::Video => show_video_page(ui, settings, catalog),
                PrefsPage::InterfaceColours => {
                    show_interface_page(ui, state, settings, theme_ctl, catalog);
                }
                PrefsPage::Hotkeys => {
                    hotkeys_editor::show_hotkeys_editor_page(
                        ui,
                        &mut state.hotkey_filter,
                        &mut state.hotkey_editor,
                        commands,
                        catalog,
                    );
                }
                PrefsPage::Spelling => show_spelling_page(ui, settings, catalog),
                PrefsPage::Advanced => {
                    ui.heading(catalog.get("prefs-page-advanced").unwrap_or("Advanced"));
                    ui.label(
                        catalog.get("prefs-adv-desc").unwrap_or(
                            "Native Rust tools & Karaoke Templater sandbox limits (no legacy Automation).",
                        ),
                    );
                    ui.horizontal(|ui| {
                        let lbl = ui.label(
                            catalog
                                .get("prefs-adv-audio-ram")
                                .unwrap_or("Audio cache RAM (MiB):"),
                        );
                        ui.add(
                            egui::DragValue::new(&mut settings.audio.cache_ram_mb)
                                .range(32..=4096),
                        )
                        .labelled_by(lbl.id);
                    });
                }
            }
        });
    });

    if let (Some(ok_g), Some(cancel_g)) = (
        state.chrome_cache.ok_btn.as_ref(),
        state.chrome_cache.cancel_btn.as_ref(),
    ) {
        ui_theme::fast_dialog_footer_right(ui, &[ok_g, cancel_g], |ui| {
            if ui_theme::fast_dialog_button(ui, true, ok_g, true).clicked() {
                settings.validate_and_clamp();
                action = PrefsDialogAction::ApplyAndClose;
            }
            if ui_theme::fast_dialog_button(ui, true, cancel_g, false).clicked() {
                action = PrefsDialogAction::Cancel;
            }
        });
    }
    match action {
        PrefsDialogAction::ApplyAndClose => state.commit_session(),
        PrefsDialogAction::Cancel => {
            if state.cancel_session(settings, commands) {
                let system_is_dark = ui.visuals().dark_mode;
                let spec = resolve_theme_spec(&settings.appearance, system_is_dark, 0);
                let _ = theme_ctl.set_spec(spec);
            }
        }
        PrefsDialogAction::None => {}
    }

    action
}

/// Renders a labeled numeric `DragValue` row with zero child `Ui` scopes and zero per-frame
/// number formatting or text shaping while idle; seamlessly hands off to native `egui::DragValue`
/// on hover, click, drag, or focus.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn show_labeled_cached_drag<T: egui::emath::Numeric>(
    ui: &mut Ui,
    cache: &mut ChromeGalleyCache,
    active_slot: &mut Option<usize>,
    pending_focus_slot: &mut Option<usize>,
    has_accesskit: bool,
    focused_id: Option<egui::Id>,
    slot: usize,
    label_galley: Option<&Arc<Galley>>,
    value: &mut T,
    value_u64: u64,
    range: RangeInclusive<T>,
) {
    if *active_slot == Some(slot) {
        ui.horizontal(|ui| {
            let lbl_id = label_galley.map(|lbl| ui.label(Arc::clone(lbl)).id);
            let resp = ui.add(egui::DragValue::new(value).range(range).speed(1.0));
            let resp = if let Some(id) = lbl_id {
                resp.labelled_by(id)
            } else {
                resp
            };
            if *pending_focus_slot == Some(slot) {
                *pending_focus_slot = None;
                if ui.is_enabled() {
                    resp.request_focus();
                    ui.ctx().request_repaint();
                }
            }
            let has_focus =
                resp.has_focus() || resp.gained_focus() || ui.memory(|mem| mem.has_focus(resp.id));
            let pointer_over = resp.hovered() || ui.rect_contains_pointer(resp.rect);
            if !pointer_over
                && !resp.dragged()
                && !resp.clicked()
                && !has_focus
                && *active_slot == Some(slot)
            {
                *active_slot = None;
            }
        });
        return;
    }

    let num_galley = cache.numeric_galley(ui, slot, value_u64);
    let pad = ui.spacing().button_padding;
    let gap = ui.spacing().item_spacing.x;
    let lbl_size = label_galley.map_or(Vec2::ZERO, |g| g.size());
    let box_w = (num_galley.size().x + pad.x * 2.0).max(ui.spacing().interact_size.x);
    let box_h = (num_galley.size().y + pad.y * 2.0).max(ui.spacing().interact_size.y);
    let row_size = Vec2::new(lbl_size.x + gap + box_w, box_h.max(lbl_size.y));

    let (_, row_rect) = ui.allocate_space(row_size);
    let lbl_y = row_rect.min.y
        + ((ui.spacing().interact_size.y.max(lbl_size.y) - lbl_size.y) * 0.5).floor();
    let lbl_rect = egui::Rect::from_min_size(egui::pos2(row_rect.min.x, lbl_y), lbl_size);
    let box_rect = egui::Rect::from_min_size(
        egui::pos2(
            row_rect.min.x + lbl_size.x + gap,
            row_rect.center().y - box_h * 0.5,
        ),
        Vec2::new(box_w, box_h),
    );

    let enabled = ui.is_enabled();
    let box_id = ui.scope_id().with(("pref_drag_box", slot));
    let box_resp = ui.interact(box_rect, box_id, Sense::click_and_drag());

    let val_f64 = value.to_f64();
    box_resp.widget_info(|| egui::WidgetInfo::drag_value(enabled, val_f64));

    if has_accesskit {
        let min_f64 = range.start().to_f64();
        let max_f64 = range.end().to_f64();
        let lbl_id = label_galley.map(|lbl| {
            let id = ui.scope_id().with(("pref_drag_lbl", slot));
            let lbl_resp = ui.interact(lbl_rect, id, Sense::hover());
            lbl_resp
                .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, enabled, lbl.text()));
            id
        });
        ui.ctx().accesskit_node_builder(box_id, |builder| {
            use egui::accesskit::Action;
            if let Some(id) = lbl_id {
                builder.clear_label();
                builder.push_labelled_by(id.accesskit_id());
            }
            if min_f64.is_finite() {
                builder.set_min_numeric_value(min_f64);
            }
            if max_f64.is_finite() {
                builder.set_max_numeric_value(max_f64);
            }
            builder.set_numeric_value_step(1.0);
            builder.add_action(Action::SetValue);
            if val_f64 < max_f64 {
                builder.add_action(Action::Increment);
            }
            if val_f64 > min_f64 {
                builder.add_action(Action::Decrement);
            }
            builder.set_value(num_galley.text());
        });
    }

    if ui.is_rect_visible(row_rect) {
        let painter = ui.painter();
        if let Some(lbl) = label_galley {
            painter.galley(lbl_rect.min, Arc::clone(lbl), ui.visuals().text_color());
        }
        let visuals = ui.style().interact(&box_resp);
        painter.rect(
            box_rect,
            visuals.corner_radius,
            visuals.weak_bg_fill,
            visuals.bg_stroke,
            egui::StrokeKind::Inside,
        );
        let text_pos = egui::pos2(
            box_rect.center().x - num_galley.size().x * 0.5,
            box_rect.center().y - num_galley.size().y * 0.5,
        );
        painter.galley(text_pos, num_galley, visuals.text_color());
    }

    if enabled {
        let box_has_focus = focused_id == Some(box_id);
        if has_accesskit || box_has_focus {
            let min_f64 = range.start().to_f64();
            let max_f64 = range.end().to_f64();
            let mut next_val = val_f64;
            let mut changed = false;
            ui.input_mut(|input| {
                if has_accesskit {
                    use egui::accesskit::{Action, ActionData};
                    let delta = input.num_accesskit_action_requests(box_id, Action::Increment)
                        as f64
                        - input.num_accesskit_action_requests(box_id, Action::Decrement) as f64;
                    if delta != 0.0 {
                        next_val += delta;
                        changed = true;
                    }
                    for req in input.accesskit_action_requests(box_id, Action::SetValue) {
                        if let Some(ActionData::NumericValue(v)) = req.data {
                            next_val = v;
                            changed = true;
                        }
                    }
                }
                if box_has_focus {
                    let key_delta = input
                        .count_and_consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp)
                        as f64
                        - input.count_and_consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown)
                            as f64;
                    if key_delta != 0.0 {
                        next_val += key_delta;
                        changed = true;
                    }
                }
            });
            if changed {
                let clamped = next_val.round().clamp(min_f64, max_f64);
                *value = T::from_f64(clamped);
            }
        }

        if box_resp.dragged() || box_resp.is_pointer_button_down_on() {
            let mdelta = box_resp.drag_delta();
            let delta = f64::from(mdelta.x - mdelta.y);
            if delta != 0.0 {
                let min_f64 = range.start().to_f64();
                let max_f64 = range.end().to_f64();
                let precise = ui
                    .data_mut(|d| d.get_temp::<f64>(box_id))
                    .unwrap_or(val_f64)
                    + delta;
                ui.data_mut(|d| d.insert_temp::<f64>(box_id, precise));
                let clamped = precise.round().clamp(min_f64, max_f64);
                *value = T::from_f64(clamped);
            }
        } else {
            if box_resp.drag_stopped() {
                ui.data_mut(|d| d.remove::<f64>(box_id));
            }
            if box_resp.clicked() || box_has_focus {
                *active_slot = Some(slot);
                *pending_focus_slot = Some(slot);
                ui.ctx().request_repaint();
            } else if box_resp.hovered() {
                *active_slot = Some(slot);
            }
        }
    }
}
fn show_autosave_fields(
    ui: &mut Ui,
    state: &mut PreferencesDialogState,
    settings: &mut AppSettings,
    has_accesskit: bool,
    focused_id: Option<egui::Id>,
) {
    let v_int = settings.autosave.interval_seconds;
    let interval_lbl = state.chrome_cache.autosave_interval_label.take();
    show_labeled_cached_drag(
        ui,
        &mut state.chrome_cache,
        &mut state.active_drag_slot,
        &mut state.pending_drag_focus_slot,
        has_accesskit,
        focused_id,
        2,
        interval_lbl.as_ref(),
        &mut settings.autosave.interval_seconds,
        v_int,
        10..=3600,
    );
    state.chrome_cache.autosave_interval_label = interval_lbl;

    let v_keep = settings.autosave.keep_count as u64;
    let keep_lbl = state.chrome_cache.autosave_keep_label.take();
    show_labeled_cached_drag(
        ui,
        &mut state.chrome_cache,
        &mut state.active_drag_slot,
        &mut state.pending_drag_focus_slot,
        has_accesskit,
        focused_id,
        3,
        keep_lbl.as_ref(),
        &mut settings.autosave.keep_count,
        v_keep,
        1..=100,
    );
    state.chrome_cache.autosave_keep_label = keep_lbl;

    if let Some(ref info) = state.chrome_cache.autosave_retention_info {
        paint_galley(ui, info);
    }
}

fn show_general_page(ui: &mut Ui, state: &mut PreferencesDialogState, settings: &mut AppSettings) {
    let has_accesskit = ui.ctx().has_accesskit_node(egui::accesskit_root_id());
    let focused_id = ui.memory(egui::Memory::focused);
    if let Some(ref heading) = state.chrome_cache.general_heading {
        paint_galley(ui, heading);
    }

    let v_undo = u64::from(settings.general.undo_levels);
    let undo_lbl = state.chrome_cache.undo_label.take();
    show_labeled_cached_drag(
        ui,
        &mut state.chrome_cache,
        &mut state.active_drag_slot,
        &mut state.pending_drag_focus_slot,
        has_accesskit,
        focused_id,
        0,
        undo_lbl.as_ref(),
        &mut settings.general.undo_levels,
        v_undo,
        10..=10_000,
    );
    state.chrome_cache.undo_label = undo_lbl;

    let v_recent = u64::from(settings.general.max_recent_files);
    let recent_lbl = state.chrome_cache.max_recent_label.take();
    show_labeled_cached_drag(
        ui,
        &mut state.chrome_cache,
        &mut state.active_drag_slot,
        &mut state.pending_drag_focus_slot,
        has_accesskit,
        focused_id,
        1,
        recent_lbl.as_ref(),
        &mut settings.general.max_recent_files,
        v_recent,
        1..=64,
    );
    state.chrome_cache.max_recent_label = recent_lbl;

    if let Some(ref chk) = state.chrome_cache.update_check {
        fast_checkbox(ui, &mut settings.general.check_for_updates, chk);
    }

    ui.separator();
    if let Some(ref heading) = state.chrome_cache.autosave_heading {
        paint_galley(ui, heading);
    }
    if let Some(ref chk) = state.chrome_cache.autosave_enabled {
        fast_checkbox(ui, &mut settings.autosave.enabled, chk);
    }
    if settings.autosave.enabled {
        show_autosave_fields(ui, state, settings, has_accesskit, focused_id);
    } else {
        ui.add_enabled_ui(false, |ui| {
            show_autosave_fields(ui, state, settings, has_accesskit, focused_id);
        });
    }

    ui.separator();
    let import_clicked = state
        .chrome_cache
        .import_btn
        .as_ref()
        .is_some_and(|g| fast_button(ui, g));
    if import_clicked {
        match import_aegisub_settings_from_path(&state.aegisub_config_path, settings) {
            Ok(msg) => state.import_status = Some(msg),
            Err(err) => state.import_status = Some(err),
        }
    }
    if let Some(ref st) = state.import_status {
        ui.label(st);
    }
}

fn show_audio_page(ui: &mut Ui, settings: &mut AppSettings, catalog: &Catalog) {
    ui.heading(catalog.get("prefs-page-audio").unwrap_or("Audio"));
    ui.horizontal(|ui| {
        let lbl = ui.label(
            catalog
                .get("prefs-audio-lead-in")
                .unwrap_or("Lead-in (ms):"),
        );
        ui.add(egui::DragValue::new(&mut settings.audio.lead_in_ms).range(0..=5_000))
            .labelled_by(lbl.id);
    });
    ui.horizontal(|ui| {
        let lbl = ui.label(
            catalog
                .get("prefs-audio-lead-out")
                .unwrap_or("Lead-out (ms):"),
        );
        ui.add(egui::DragValue::new(&mut settings.audio.lead_out_ms).range(0..=5_000))
            .labelled_by(lbl.id);
    });
    ui.checkbox(
        &mut settings.audio.spectrum,
        catalog
            .get("prefs-audio-spectrum")
            .unwrap_or("Default to Spectrum mode"),
    );
    ui.checkbox(
        &mut settings.audio.medusa_hotkeys,
        catalog
            .get("prefs-audio-medusa")
            .unwrap_or("Enable Medusa numpad hotkeys"),
    );
    ui.checkbox(
        &mut settings.audio.auto_commit,
        catalog
            .get("prefs-audio-auto-commit")
            .unwrap_or("Auto-commit timing changes"),
    );
    ui.checkbox(
        &mut settings.audio.smart_timing,
        catalog
            .get("prefs-audio-smart-timing")
            .unwrap_or("Smart timing (snap new/untimed lines to speech)"),
    );
    ui.separator();
    ui.checkbox(
        &mut settings.audio.auto_snap_keyframes,
        catalog
            .get("prefs-audio-snap-keyframes")
            .unwrap_or("Auto-snap to keyframes"),
    );
    ui.checkbox(
        &mut settings.audio.snap_to_lines,
        catalog
            .get("prefs-audio-snap-lines")
            .unwrap_or("Auto-snap to neighbouring line boundaries"),
    );
    ui.horizontal(|ui| {
        let lbl = ui.label(
            catalog
                .get("prefs-audio-snap-dist")
                .unwrap_or("Snap distance (px):"),
        );
        ui.add(egui::DragValue::new(&mut settings.audio.snap_distance_px).range(1..=64))
            .labelled_by(lbl.id);
    });
}

fn show_video_page(ui: &mut Ui, settings: &mut AppSettings, catalog: &Catalog) {
    ui.heading(catalog.get("prefs-page-video").unwrap_or("Video"));
    ui.checkbox(
        &mut settings.video.detached_video,
        catalog
            .get("prefs-video-detached")
            .unwrap_or("Detached video window"),
    );
    ui.horizontal(|ui| {
        let lbl = ui.label(
            catalog
                .get("prefs-video-fast-jump")
                .unwrap_or("Fast jump step (frames):"),
        );
        ui.add(egui::DragValue::new(&mut settings.video.fast_jump_step).range(1..=1000))
            .labelled_by(lbl.id);
    });
    ui.checkbox(
        &mut settings.video.scene_detection,
        catalog
            .get("prefs-video-scene-detect")
            .unwrap_or("Background scene detection (auto-detect keyframes)"),
    );
    ui.horizontal(|ui| {
        let lbl = ui.label(
            catalog
                .get("prefs-video-frame-cache")
                .unwrap_or("Video frame cache (MiB):"),
        );
        ui.add(egui::DragValue::new(&mut settings.video.frame_cache_max_mb).range(32..=4096))
            .labelled_by(lbl.id);
    });
}

fn show_interface_page(
    ui: &mut Ui,
    state: &mut PreferencesDialogState,
    settings: &mut AppSettings,
    theme_ctl: &mut ThemeController,
    catalog: &Catalog,
) {
    let cache = state
        .chrome_cache
        .interface
        .get_or_insert_with(|| InterfaceGalleyCache::build(ui, catalog));
    paint_galley(ui, &cache.heading);
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        for ((mode, _, _), galley) in THEME_MODE_ITEMS.iter().zip(cache.theme_modes.iter()) {
            if fast_selectable_chip(ui, settings.appearance.theme_mode == *mode, galley) {
                settings.appearance.theme_mode = *mode;
                changed = true;
            }
        }
    });
    if ui
        .add(
            egui::Slider::new(&mut settings.appearance.eye_comfort_strength, 0..=100)
                .text(cache.eye_strength_text)
                .suffix("%"),
        )
        .changed()
    {
        changed = true;
    }
    let prev_sched = settings.appearance.eye_comfort_schedule_enabled;
    fast_checkbox(
        ui,
        &mut settings.appearance.eye_comfort_schedule_enabled,
        &cache.eye_schedule,
    );
    if settings.appearance.eye_comfort_schedule_enabled != prev_sched {
        changed = true;
    }
    if changed {
        let system_is_dark = ui.visuals().dark_mode;
        let spec = resolve_theme_spec(&settings.appearance, system_is_dark, 0);
        let _ = theme_ctl.set_spec(spec);
    }
    fast_checkbox(
        ui,
        &mut settings.appearance.show_performance_overlay,
        &cache.perf_overlay,
    );
    show_interface_grid_section(ui, cache, settings);
}

fn show_interface_grid_section(
    ui: &mut Ui,
    cache: &InterfaceGalleyCache,
    settings: &mut AppSettings,
) {
    ui.separator();
    paint_galley(ui, &cache.grid_heading);
    ui.horizontal(|ui| {
        let (lbl_rect, lbl_resp) =
            ui.allocate_exact_size(cache.hidden_marker_lbl.size(), Sense::hover());
        lbl_resp.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::Role::Label,
                ui.is_enabled(),
                cache.hidden_marker_lbl.text(),
            )
        });
        if ui.is_rect_visible(lbl_rect) {
            ui.painter().galley(
                lbl_rect.min,
                Arc::clone(&cache.hidden_marker_lbl),
                ui.visuals().text_color(),
            );
        }
        let marker_lbl_id = lbl_resp.id;
        let marker_text = |m: HiddenTagMarker| match m {
            HiddenTagMarker::AegisubCircle => cache.marker_labels[0],
            HiddenTagMarker::SmallDot => cache.marker_labels[1],
            HiddenTagMarker::AegisubSun => cache.marker_labels[2],
            HiddenTagMarker::None => cache.marker_labels[3],
        };
        let current_label = marker_text(settings.interface.hidden_tag_marker);
        egui::ComboBox::from_id_salt("prefs_hidden_tag_marker")
            .selected_text(current_label)
            .show_ui(ui, |ui| {
                for m in [
                    HiddenTagMarker::AegisubCircle,
                    HiddenTagMarker::SmallDot,
                    HiddenTagMarker::AegisubSun,
                    HiddenTagMarker::None,
                ] {
                    ui.selectable_value(
                        &mut settings.interface.hidden_tag_marker,
                        m,
                        marker_text(m),
                    );
                }
            })
            .response
            .labelled_by(marker_lbl_id);
    });
    fast_checkbox(
        ui,
        &mut settings.interface.hide_karaoke_only_markers,
        &cache.hide_karaoke_markers,
    );
}

/// Language choices of the Spelling page: persisted code, FTL key, and EN fallback.
const SPELL_LANGUAGES: [(&str, &str, &str); 4] = [
    (
        "auto",
        "prefs-spell-lang-auto",
        "Automatic (Vietnamese / English)",
    ),
    ("vi", "prefs-spell-lang-vi", "Vietnamese"),
    ("en", "prefs-spell-lang-en", "English"),
    ("none", "prefs-spell-lang-none", "Off"),
];

/// Tone-mark style choices of the Spelling page: persisted code, FTL key, and EN fallback.
const TONE_STYLES: [(&str, &str, &str); 3] = [
    (
        "traditional",
        "prefs-spell-tone-trad",
        "Traditional (hòa, hóa, khỏe, thủy, tùy)",
    ),
    (
        "modern",
        "prefs-spell-tone-modern",
        "Modern (hoà, hoá, khoẻ, thuỷ, tuỳ)",
    ),
    ("both", "prefs-spell-tone-both", "Accept both"),
];

fn code_combo(
    ui: &mut Ui,
    id: &str,
    label_id: egui::Id,
    value: &mut String,
    choices: &[(&str, &str, &str)],
    catalog: &Catalog,
) {
    let selected = choices
        .iter()
        .find(|(code, _, _)| code.eq_ignore_ascii_case(value))
        .map_or(value.as_str(), |&(_, key, fallback)| {
            catalog.get(key).unwrap_or(fallback)
        });
    egui::ComboBox::from_id_salt(id)
        .selected_text(selected)
        .width(300.0)
        .show_ui(ui, |ui| {
            for &(code, key, fallback) in choices {
                let label = catalog.get(key).unwrap_or(fallback);
                if ui
                    .selectable_label(code.eq_ignore_ascii_case(value), label)
                    .clicked()
                {
                    code.clone_into(value);
                }
            }
        })
        .response
        .labelled_by(label_id);
}

fn show_spelling_user_dict(ui: &mut Ui, settings: &mut AppSettings, catalog: &Catalog) {
    let count_str = settings.spellcheck.user_dictionary.len().to_string();
    let mut dict_hdr = String::new();
    if !catalog.format_into(
        "prefs-spell-user-dict-count",
        &[("count", &count_str)],
        &mut dict_hdr,
    ) {
        dict_hdr = format!(
            "Personal dictionary ({} words)",
            settings.spellcheck.user_dictionary.len()
        );
    }
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new(dict_hdr).strong());
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let clear_lbl = catalog
                .get("prefs-spell-user-dict-clear")
                .unwrap_or("Clear All");
            if ui
                .add_enabled(
                    !settings.spellcheck.user_dictionary.is_empty(),
                    egui::Button::new(clear_lbl),
                )
                .clicked()
            {
                settings.spellcheck.user_dictionary.clear();
            }
        });
    });
    if settings.spellcheck.user_dictionary.is_empty() {
        ui.label(
            egui::RichText::new(
                catalog.get("prefs-spell-user-dict-empty").unwrap_or(
                    "No custom words saved yet. Right-click a highlighted word in the Edit Box to add it.",
                ),
            )
            .small()
            .weak(),
        );
        return;
    }
    let remove_lbl = catalog
        .get("prefs-spell-user-dict-remove")
        .unwrap_or("Remove");
    let mut remove_idx: Option<usize> = None;
    egui::ScrollArea::vertical()
        .id_salt("prefs_spell_user_dict_scroll")
        .max_height(130.0)
        .show(ui, |ui| {
            for (idx, word) in settings.spellcheck.user_dictionary.iter().enumerate() {
                ui.horizontal(|ui| {
                    ui.label(word);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button(remove_lbl).clicked() {
                            remove_idx = Some(idx);
                        }
                    });
                });
            }
        });
    if let Some(idx) = remove_idx {
        settings.spellcheck.user_dictionary.remove(idx);
    }
}

fn show_spelling_page(ui: &mut Ui, settings: &mut AppSettings, catalog: &Catalog) {
    ui.heading(catalog.get("prefs-page-spelling").unwrap_or("Spelling"));
    ui.checkbox(
        &mut settings.spellcheck.enabled,
        catalog
            .get("prefs-spell-enabled")
            .unwrap_or("Check spelling while typing"),
    );
    ui.horizontal(|ui| {
        let lbl = ui.label(catalog.get("prefs-spell-language").unwrap_or("Language:"));
        code_combo(
            ui,
            "prefs_spell_language",
            lbl.id,
            &mut settings.spellcheck.language,
            &SPELL_LANGUAGES,
            catalog,
        );
    });
    ui.horizontal(|ui| {
        let lbl = ui.label(
            catalog
                .get("prefs-spell-tone-style")
                .unwrap_or("Vietnamese tone mark style:"),
        );
        code_combo(
            ui,
            "prefs_spell_tone_style",
            lbl.id,
            &mut settings.spellcheck.tone_style,
            &TONE_STYLES,
            catalog,
        );
    });
    ui.label(
        catalog.get("prefs-spell-note-1").unwrap_or(
            "Words written in the other style (oa / oe / uy syllables) get a soft amber underline; Edit > Normalize tone marks converts them.",
        ),
    );
    ui.separator();
    ui.label(
        catalog.get("prefs-spell-note-2").unwrap_or(
            "Per script, [Script Info] keys \"Spellcheck Language\" and \"Spellcheck Tone Style\" (traditional / modern / both) override these defaults.",
        ),
    );
    ui.separator();
    show_spelling_user_dict(ui, settings, catalog);
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::Harness;
    use theme::ThemeSpec;
    use ui_theme::FontConfig;

    #[test]
    fn preferences_settings_save_restart_restored() {
        let mut settings = AppSettings::default();
        settings.general.undo_levels = 500;
        settings.general.max_recent_files = 24;
        settings.general.check_for_updates = true;
        settings.autosave.interval_seconds = 120;
        settings.autosave.keep_count = 15;
        settings.audio.lead_in_ms = 180;
        settings.audio.lead_out_ms = 240;
        settings.audio.snap_distance_px = 14;
        settings.video.fast_jump_step = 48;
        settings.appearance.theme_mode = ThemeMode::EyeComfortDark;
        settings.appearance.eye_comfort_strength = 75;
        settings.appearance.eye_comfort_schedule_enabled = true;
        settings.interface.hidden_tag_marker = HiddenTagMarker::SmallDot;
        settings.spellcheck.language = "vi".to_owned();
        settings.spellcheck.tone_style = "modern".to_owned();

        let json = settings.save_json().expect("serialize settings");
        let mut restored = AppSettings::load_json(&json).expect("reload settings");

        assert_eq!(restored.general.undo_levels, 500);
        assert_eq!(restored.general.max_recent_files, 24);
        assert!(restored.general.check_for_updates);
        assert_eq!(restored.autosave.interval_seconds, 120);
        assert_eq!(restored.autosave.keep_count, 15);
        assert_eq!(restored.audio.lead_in_ms, 180);
        assert_eq!(restored.audio.lead_out_ms, 240);
        assert_eq!(restored.audio.snap_distance_px, 14);
        assert_eq!(restored.video.fast_jump_step, 48);
        assert_eq!(restored.appearance.theme_mode, ThemeMode::EyeComfortDark);
        assert_eq!(restored.appearance.eye_comfort_strength, 75);
        assert!(restored.appearance.eye_comfort_schedule_enabled);
        assert_eq!(
            restored.interface.hidden_tag_marker,
            HiddenTagMarker::SmallDot
        );
        assert_eq!(restored.spellcheck.language, "vi");
        assert_eq!(restored.spellcheck.tone_style, "modern");

        // Render Preferences dialog on fresh state with restored settings to confirm live sync.
        let mut state = PreferencesDialogState {
            active_page: PrefsPage::InterfaceColours,
            ..Default::default()
        };
        let mut theme_ctl = ThemeController::new(ThemeSpec::Dark, FontConfig::default());
        let mut commands = CommandRegistry::new_default();
        let cat = Catalog::for_locale(Locale::En);
        let mut harness = Harness::builder()
            .with_accessibility_check(false)
            .build_ui(|ui| {
                let _ = show_preferences_dialog(
                    ui,
                    &mut state,
                    &mut restored,
                    &mut theme_ctl,
                    &mut commands,
                    &cat,
                );
            });
        harness.run();
    }

    #[test]
    fn import_aegisub_config_and_render_all_6_pages() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg_path = dir.path().join("config.json");
        fs::write(
            &cfg_path,
            r#"{"Audio":{"Lead":{"IN":250,"OUT":350}},"Subtitle":{"Grid":{"Hide Overrides":"*"}}}"#,
        )
        .expect("write config.json");

        let mut settings = AppSettings::default();
        let msg = import_aegisub_settings_from_path(&cfg_path, &mut settings).expect("import");
        assert!(msg.contains("250"));
        assert_eq!(settings.audio.lead_in_ms, 250);
        assert_eq!(settings.audio.lead_out_ms, 350);

        let mut theme_ctl = ThemeController::new(ThemeSpec::Dark, FontConfig::default());
        let mut commands = CommandRegistry::new_default();
        let cat = Catalog::for_locale(Locale::En);
        let mut state = PreferencesDialogState {
            aegisub_config_path: cfg_path,
            ..Default::default()
        };

        assert_eq!(PrefsPage::ALL.len(), 6);
        assert!(!PrefsPage::ALL.contains(&PrefsPage::Hotkeys));
        for page in PrefsPage::ALL {
            state.active_page = page;
            let builder = Harness::builder().with_accessibility_check(false);
            let mut harness = builder.build_ui(|ui| {
                // The test harness only ships Latin fonts; Vietnamese examples render as tofu.
                ui.ctx()
                    .set_missing_glyph_policy(egui::MissingGlyphPolicy::Tofu);
                let _ = show_preferences_dialog(
                    ui,
                    &mut state,
                    &mut settings,
                    &mut theme_ctl,
                    &mut commands,
                    &cat,
                );
            });
            harness.run();
        }
    }

    #[test]
    fn chrome_galley_cache_has_zero_stale_galleys_after_ppp_change() {
        let mut state = PreferencesDialogState::default();
        let mut settings = AppSettings::default();
        let mut theme_ctl = ThemeController::new(ThemeSpec::Dark, FontConfig::default());
        let mut commands = CommandRegistry::new_default();
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(&FontConfig::default()));

        for ppp in [1.0_f32, 2.0_f32] {
            ctx.set_pixels_per_point(ppp);
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::Vec2::new(720.0, 520.0),
                )),
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| {
                let _ = show_preferences_dialog(
                    ui,
                    &mut state,
                    &mut settings,
                    &mut theme_ctl,
                    &mut commands,
                    &cat,
                );
            });
            assert_eq!(ui_theme::galley_check::count_stale(&ctx, &out.shapes), 0);
            out.textures_delta.clear();
        }
    }

    #[test]
    fn chrome_galley_cache_rebuilds_when_font_size_changes() {
        let mut state = PreferencesDialogState::default();
        let mut settings = AppSettings::default();
        let mut theme_ctl = ThemeController::new(ThemeSpec::Dark, FontConfig::default());
        let mut commands = CommandRegistry::new_default();
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(&FontConfig::default()));
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::Vec2::new(720.0, 520.0),
            )),
            ..Default::default()
        };

        let mut out1 = ctx.run_ui(raw.clone(), |ui| {
            let _ = show_preferences_dialog(
                ui,
                &mut state,
                &mut settings,
                &mut theme_ctl,
                &mut commands,
                &cat,
            );
        });
        out1.textures_delta.clear();
        let h1 = state
            .chrome_cache
            .undo_label
            .as_ref()
            .expect("cached undo label")
            .size()
            .y;

        let bigger = FontConfig {
            ui_size: 20.0,
            ..FontConfig::default()
        };
        theme_ctl.set_fonts(bigger);
        theme_ctl.apply_style(&ctx);

        let mut out2 = ctx.run_ui(raw, |ui| {
            let _ = show_preferences_dialog(
                ui,
                &mut state,
                &mut settings,
                &mut theme_ctl,
                &mut commands,
                &cat,
            );
        });
        out2.textures_delta.clear();
        let h2 = state
            .chrome_cache
            .undo_label
            .as_ref()
            .expect("rebuilt undo label")
            .size()
            .y;
        assert!(
            h2 > h1,
            "expected larger galley height after font size bump: {h1} -> {h2}"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn general_numeric_fields_accesskit_keyboard_drag_and_persist() {
        use egui::{Event, Key, Modifiers, PointerButton};
        use egui_kittest::kittest::{NodeT, Queryable};
        use std::cell::RefCell;
        use std::rc::Rc;

        struct App {
            state: PreferencesDialogState,
            settings: Rc<RefCell<AppSettings>>,
            theme_ctl: ThemeController,
            commands: CommandRegistry,
            cat: Catalog,
            last_action: Rc<RefCell<PrefsDialogAction>>,
        }

        let settings = Rc::new(RefCell::new(AppSettings::default()));
        let last_action = Rc::new(RefCell::new(PrefsDialogAction::None));

        let mut app = App {
            state: PreferencesDialogState::default(),
            settings: Rc::clone(&settings),
            theme_ctl: ThemeController::new(ThemeSpec::Dark, FontConfig::default()),
            commands: CommandRegistry::new_default(),
            cat: Catalog::for_locale(Locale::En),
            last_action: Rc::clone(&last_action),
        };

        let mut harness = Harness::builder()
            .with_size(egui::Vec2::new(720.0, 520.0))
            .build_ui(move |ui| {
                let mut s = app.settings.borrow_mut();
                let act = show_preferences_dialog(
                    ui,
                    &mut app.state,
                    &mut s,
                    &mut app.theme_ctl,
                    &mut app.commands,
                    &app.cat,
                );
                if act != PrefsDialogAction::None {
                    *app.last_action.borrow_mut() = act;
                }
            });
        harness.run();

        // 1. Verify all 4 numeric fields are exposed to AccessKit with their labels & values.
        let expected_fields = [
            ("Undo levels:", 200.0_f64, 10.0_f64, 10_000.0_f64),
            ("Max recent files:", 10.0, 1.0, 64.0),
            ("Autosave interval (seconds):", 30.0, 10.0, 3600.0),
            ("Keep versions per file:", 10.0, 1.0, 100.0),
        ];
        for (label, expected_val, min_v, max_v) in expected_fields {
            let node = harness.get_by_label(label);
            let ak = node.accesskit_node();
            assert_eq!(
                ak.numeric_value(),
                Some(expected_val),
                "AccessKit numeric_value mismatch for {label}"
            );
            assert_eq!(ak.min_numeric_value(), Some(min_v));
            assert_eq!(ak.max_numeric_value(), Some(max_v));
        }

        // 2. Edit each field via click + type + Enter (direct click without prior hover).
        let edits = [
            ("Undo levels:", "350", 350_u64),
            ("Max recent files:", "22", 22_u64),
            ("Autosave interval (seconds):", "120", 120_u64),
            ("Keep versions per file:", "15", 15_u64),
        ];
        for (label, typed, _expected) in edits {
            let pos = harness.get_by_label(label).rect().center();
            harness.hover_at(pos);
            harness.run();
            harness.event(Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            });
            harness.step();
            harness.event(Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            });
            harness.run();
            harness.key_press_modifiers(Modifiers::COMMAND, Key::A);
            harness.run();
            harness.event(Event::Text(typed.to_owned()));
            harness.run();
            harness.key_press(Key::Enter);
            harness.run();
        }
        {
            let s = settings.borrow();
            assert_eq!(s.general.undo_levels, 350);
            assert_eq!(s.general.max_recent_files, 22);
            assert_eq!(s.autosave.interval_seconds, 120);
            assert_eq!(s.autosave.keep_count, 15);
        }

        // 3. Edit each field via Up / Down arrow keys.
        for label in [
            "Undo levels:",
            "Max recent files:",
            "Autosave interval (seconds):",
            "Keep versions per file:",
        ] {
            let pos = harness.get_by_label(label).rect().center();
            harness.hover_at(pos);
            harness.run();
            harness.event(Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            });
            harness.step();
            harness.event(Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            });
            harness.run();
            harness.key_press(Key::ArrowUp);
            harness.run();
            harness.key_press(Key::ArrowUp);
            harness.run();
            harness.key_press(Key::ArrowDown);
            harness.run();
            harness.key_press(Key::Enter);
            harness.run();
        }
        {
            let s = settings.borrow();
            assert_eq!(s.general.undo_levels, 351);
            assert_eq!(s.general.max_recent_files, 23);
            assert_eq!(s.autosave.interval_seconds, 121);
            assert_eq!(s.autosave.keep_count, 16);
        }

        // 4. Edit each field via mouse drag.
        for label in [
            "Undo levels:",
            "Max recent files:",
            "Autosave interval (seconds):",
            "Keep versions per file:",
        ] {
            let rect = harness.get_by_label(label).rect();
            let start = rect.center();
            harness.hover_at(start);
            harness.run();
            harness.drag_at(start);
            harness.run();
            for step in 1..=5 {
                let p = egui::pos2(start.x + (step as f32) * 2.0, start.y);
                harness.event(Event::PointerMoved(p));
                harness.run();
            }
            harness.drop_at(egui::pos2(start.x + 10.0, start.y));
            harness.run();
        }
        {
            let s = settings.borrow();
            assert!(s.general.undo_levels > 351, "undo_levels did not drag");
            assert!(
                s.general.max_recent_files > 23,
                "max_recent_files did not drag"
            );
            assert!(
                s.autosave.interval_seconds > 121,
                "interval_seconds did not drag"
            );
            assert!(s.autosave.keep_count > 16, "keep_count did not drag");
        }

        let expected_undo = settings.borrow().general.undo_levels;
        let expected_recent = settings.borrow().general.max_recent_files;
        let expected_interval = settings.borrow().autosave.interval_seconds;
        let expected_keep = settings.borrow().autosave.keep_count;

        // 5. Click OK and verify save -> reopen persistence.
        harness.get_by_label("OK").click();
        harness.run();
        assert_eq!(*last_action.borrow(), PrefsDialogAction::ApplyAndClose);

        let saved_json = settings.borrow().save_json().expect("save_json");
        let reopened_settings = Rc::new(RefCell::new(
            AppSettings::load_json(&saved_json).expect("load_json"),
        ));
        let mut reopened_state = PreferencesDialogState::default();
        let mut reopened_theme = ThemeController::new(ThemeSpec::Dark, FontConfig::default());
        let mut reopened_cmds = CommandRegistry::new_default();
        let reopened_cat = Catalog::for_locale(Locale::En);
        let reopened_ref = Rc::clone(&reopened_settings);
        let mut harness2 = Harness::builder()
            .with_size(egui::Vec2::new(720.0, 520.0))
            .build_ui(move |ui| {
                let mut s = reopened_ref.borrow_mut();
                let _ = show_preferences_dialog(
                    ui,
                    &mut reopened_state,
                    &mut s,
                    &mut reopened_theme,
                    &mut reopened_cmds,
                    &reopened_cat,
                );
            });
        harness2.run();

        assert_eq!(
            harness2
                .get_by_label("Undo levels:")
                .accesskit_node()
                .numeric_value(),
            Some(f64::from(expected_undo))
        );
        assert_eq!(
            harness2
                .get_by_label("Max recent files:")
                .accesskit_node()
                .numeric_value(),
            Some(f64::from(expected_recent))
        );
        assert_eq!(
            harness2
                .get_by_label("Autosave interval (seconds):")
                .accesskit_node()
                .numeric_value(),
            Some(expected_interval as f64)
        );
        assert_eq!(
            harness2
                .get_by_label("Keep versions per file:")
                .accesskit_node()
                .numeric_value(),
            Some(expected_keep as f64)
        );
    }

    #[test]
    fn cached_drag_renders_identical_pixels_to_native_drag_value() {
        use egui::epaint::{ClippedShape, Shape};

        fn normalize_shapes(shapes: &[ClippedShape]) -> Vec<String> {
            fn push_shape(s: &Shape, out: &mut Vec<String>) {
                match s {
                    Shape::Rect(r) => out.push(format!(
                        "rect:{:?}:{:?}:{:?}:{:?}",
                        r.rect, r.corner_radius, r.fill, r.stroke
                    )),
                    Shape::Text(t) => out.push(format!(
                        "text:{:?}:{}:{}",
                        t.pos,
                        t.galley.text(),
                        t.override_text_color
                            .map_or_else(|| "none".to_owned(), |c| format!("{c:?}"))
                    )),
                    Shape::Vec(v) => {
                        for child in v {
                            push_shape(child, out);
                        }
                    }
                    other => out.push(format!("other:{other:?}")),
                }
            }
            let mut out = Vec::new();
            for cs in shapes {
                push_shape(&cs.shape, &mut out);
            }
            out
        }

        let cat = Catalog::for_locale(Locale::En);
        let raw = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::Vec2::new(400.0, 200.0),
            )),
            ..Default::default()
        };

        // Render cached path
        let ctx_cached = egui::Context::default();
        ctx_cached.set_fonts(ui_theme::build_font_definitions(&FontConfig::default()));
        let mut cache = ChromeGalleyCache::default();
        let mut active_slot = None;
        let mut pending_focus = None;
        let mut val_cached: u32 = 200;
        let mut out_cached = ctx_cached.run_ui(raw(), |ui| {
            cache.sync(ui, &cat);
            let lbl = cache.undo_label.take();
            let v_u64 = u64::from(val_cached);
            show_labeled_cached_drag(
                ui,
                &mut cache,
                &mut active_slot,
                &mut pending_focus,
                false,
                None,
                0,
                lbl.as_ref(),
                &mut val_cached,
                v_u64,
                10..=10_000,
            );
            cache.undo_label = lbl;
        });
        out_cached.textures_delta.clear();

        // Render native horizontal(label + DragValue) path
        let ctx_native = egui::Context::default();
        ctx_native.set_fonts(ui_theme::build_font_definitions(&FontConfig::default()));
        let mut val_native: u32 = 200;
        let mut out_native = ctx_native.run_ui(raw(), |ui| {
            ui.horizontal(|ui| {
                let lbl = ui.label("Undo levels:");
                ui.add(egui::DragValue::new(&mut val_native).range(10..=10_000))
                    .labelled_by(lbl.id);
            });
        });
        out_native.textures_delta.clear();

        assert_eq!(
            normalize_shapes(&out_cached.shapes),
            normalize_shapes(&out_native.shapes),
            "cached drag path shapes/pixels diverged from native DragValue"
        );
    }

    #[test]
    fn preferences_cancel_restores_settings_and_hotkeys_snapshot() {
        use egui_kittest::kittest::Queryable;
        use std::cell::RefCell;
        use std::rc::Rc;

        let initial_settings = AppSettings::default();
        let expected_undo = initial_settings.general.undo_levels;
        let expected_toolbar = initial_settings.interface.show_toolbar;
        let settings = Rc::new(RefCell::new(initial_settings));
        let cmds = Rc::new(RefCell::new(CommandRegistry::new_default()));
        let chord = commands::KeyChord::from_parts(commands::KeyChord::CTRL, "S")
            .expect("valid Ctrl+S chord");
        assert_eq!(
            cmds.borrow().lookup(commands::HotkeyContext::Always, chord),
            Some("subtitle/save")
        );
        let state = Rc::new(RefCell::new(PreferencesDialogState::default()));
        let theme = Rc::new(RefCell::new(ThemeController::new(
            ThemeSpec::Dark,
            FontConfig::default(),
        )));
        let last_action = Rc::new(RefCell::new(PrefsDialogAction::None));
        let open = Rc::new(RefCell::new(true));
        let cat = Catalog::for_locale(Locale::En);
        let fonts = ui_theme::build_font_definitions(&FontConfig::default());

        let s_ui = Rc::clone(&settings);
        let c_ui = Rc::clone(&cmds);
        let dlg_ui = Rc::clone(&state);
        let t_ui = Rc::clone(&theme);
        let act_ui = Rc::clone(&last_action);
        let open_ui = Rc::clone(&open);
        let mut inited = false;
        let mut harness = Harness::builder()
            .with_size(egui::Vec2::new(740.0, 560.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                if *open_ui.borrow() {
                    let mut st = dlg_ui.borrow_mut();
                    let mut s = s_ui.borrow_mut();
                    let mut t = t_ui.borrow_mut();
                    let mut c = c_ui.borrow_mut();
                    let act = show_preferences_dialog(ui, &mut st, &mut s, &mut t, &mut c, &cat);
                    if act != PrefsDialogAction::None {
                        *act_ui.borrow_mut() = act;
                        *open_ui.borrow_mut() = false;
                    }
                }
            });
        harness.run();

        // Simulate user edits to both AppSettings and CommandRegistry before clicking Cancel.
        {
            let mut s = settings.borrow_mut();
            s.general.undo_levels = expected_undo + 123;
            s.interface.show_toolbar = !expected_toolbar;
            cmds.borrow_mut()
                .bind(commands::HotkeyContext::Always, chord, "app/exit");
        }
        assert_eq!(
            cmds.borrow().lookup(commands::HotkeyContext::Always, chord),
            Some("app/exit")
        );

        harness.get_by_label("Cancel").click();
        harness.run();
        assert_eq!(*last_action.borrow(), PrefsDialogAction::Cancel);
        assert_eq!(settings.borrow().general.undo_levels, expected_undo);
        assert_eq!(settings.borrow().interface.show_toolbar, expected_toolbar);
        assert_eq!(
            cmds.borrow().lookup(commands::HotkeyContext::Always, chord),
            Some("subtitle/save")
        );
    }

    #[test]
    fn preferences_spelling_user_dictionary_remove_and_theme_cancel_rollback() {
        use egui_kittest::kittest::Queryable;
        use std::cell::RefCell;
        use std::rc::Rc;

        let mut initial_settings = AppSettings::default();
        initial_settings.appearance.theme_mode = ThemeMode::Dark;
        initial_settings.spellcheck.user_dictionary = vec!["alpha".to_owned(), "beta".to_owned()];

        let settings = Rc::new(RefCell::new(initial_settings));
        let cmds = Rc::new(RefCell::new(CommandRegistry::new_default()));
        let st_init = PreferencesDialogState {
            active_page: PrefsPage::Spelling,
            ..Default::default()
        };
        let state = Rc::new(RefCell::new(st_init));
        let theme = Rc::new(RefCell::new(ThemeController::new(
            ThemeSpec::Dark,
            FontConfig::default(),
        )));
        let cat = Catalog::for_locale(Locale::En);
        let fonts = ui_theme::build_font_definitions(&FontConfig::default());

        let s_ui = Rc::clone(&settings);
        let c_ui = Rc::clone(&cmds);
        let dlg_ui = Rc::clone(&state);
        let t_ui = Rc::clone(&theme);
        let mut inited = false;
        let mut harness = Harness::builder()
            .with_size(egui::Vec2::new(760.0, 560.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                let mut st = dlg_ui.borrow_mut();
                let mut s = s_ui.borrow_mut();
                let mut t = t_ui.borrow_mut();
                let mut c = c_ui.borrow_mut();
                let _ = show_preferences_dialog(ui, &mut st, &mut s, &mut t, &mut c, &cat);
            });
        harness.run();
        assert!(harness.query_by_label("alpha").is_some());
        assert!(harness.query_by_label("beta").is_some());

        // Switch to Interface / Colours and preview Light, then hit Cancel -> ThemeSpec::Dark must restore.
        state.borrow_mut().active_page = PrefsPage::InterfaceColours;
        harness.run();
        harness.get_by_label("Light").click();
        harness.run();
        assert_eq!(theme.borrow().spec(), ThemeSpec::Light);

        harness.get_by_label("Cancel").click();
        harness.run();
        assert_eq!(settings.borrow().appearance.theme_mode, ThemeMode::Dark);
        assert_eq!(theme.borrow().spec(), ThemeSpec::Dark);
        assert_eq!(
            settings.borrow().spellcheck.user_dictionary,
            vec!["alpha".to_owned(), "beta".to_owned()]
        );
    }
}
