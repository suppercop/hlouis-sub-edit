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

/// Navigation pages matching Aegisub 3.5.1's Preferences tree (minus legacy Automation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrefsPage {
    General,
    Audio,
    Video,
    InterfaceColours,
    Hotkeys,
    Spelling,
    Advanced,
}

impl PrefsPage {
    /// All pages in sidebar display order.
    pub const ALL: [Self; 7] = [
        Self::General,
        Self::Audio,
        Self::Video,
        Self::InterfaceColours,
        Self::Hotkeys,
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
    generation: u64,
    locale: Option<Locale>,
    font_sizes: (u32, u32, u32),
    sidebar: Option<[Arc<Galley>; 7]>,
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
    chrome_cache: ChromeGalleyCache,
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
            chrome_cache: ChromeGalleyCache::default(),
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

/// Renders a cached sidebar selectable row directly without `WidgetText` overhead.
fn fast_sidebar_item(ui: &mut Ui, selected: bool, galley: &Arc<Galley>) -> bool {
    let pad = ui.spacing().button_padding;
    let size = Vec2::new(
        (galley.size().x + pad.x * 2.0).max(142.0),
        (galley.size().y + pad.y * 2.0).max(ui.spacing().interact_size.y),
    );
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    resp.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::Button, true, selected, galley.text())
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
        let pos = egui::pos2(rect.min.x + pad.x, rect.center().y - galley.size().y * 0.5);
        painter.galley(pos, Arc::clone(galley), visuals.text_color());
    }
    resp.clicked()
}

/// Renders a cached checkbox directly without `WidgetText` overhead.
fn fast_checkbox(ui: &mut Ui, checked: &mut bool, galley: &Arc<Galley>) {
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
fn paint_galley(ui: &mut Ui, galley: &Arc<Galley>) {
    let (rect, _) = ui.allocate_exact_size(galley.size(), Sense::hover());
    if ui.is_rect_visible(rect) {
        ui.painter()
            .galley(rect.min, Arc::clone(galley), ui.visuals().text_color());
    }
}

/// Renders a cached button directly on `ui` without `WidgetText` overhead.
fn fast_button(ui: &mut Ui, galley: &Arc<Galley>) -> bool {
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

/// Renders the full 7-page Preferences dialog into `ui`, applying live theme previews to `theme_ctl`.
pub fn show_preferences_dialog(
    ui: &mut Ui,
    state: &mut PreferencesDialogState,
    settings: &mut AppSettings,
    theme_ctl: &mut ThemeController,
    commands: &mut CommandRegistry,
    catalog: &Catalog,
) -> PrefsDialogAction {
    let mut action = PrefsDialogAction::None;
    state.chrome_cache.sync(ui, catalog);

    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.set_min_width(150.0);
            if let Some(ref sidebar) = state.chrome_cache.sidebar {
                for (page, galley) in PrefsPage::ALL.iter().copied().zip(sidebar.iter()) {
                    if fast_sidebar_item(ui, state.active_page == page, galley) {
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
                    show_interface_page(ui, settings, theme_ctl, catalog);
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
                        "Native Rust tools & Karaoke Templater sandbox limits (no legacy Automation).",
                    );
                    ui.horizontal(|ui| {
                        let lbl = ui.label("Audio cache RAM (MiB):");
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

    ui.separator();
    ui.horizontal(|ui| {
        if state
            .chrome_cache
            .ok_btn
            .as_ref()
            .is_some_and(|g| fast_button(ui, g))
        {
            settings.validate_and_clamp();
            action = PrefsDialogAction::ApplyAndClose;
        }
        if state
            .chrome_cache
            .cancel_btn
            .as_ref()
            .is_some_and(|g| fast_button(ui, g))
        {
            action = PrefsDialogAction::Cancel;
        }
    });

    action
}

/// Renders a labeled numeric `DragValue` row with zero child `Ui` scopes and zero per-frame
/// number formatting or text shaping while idle; seamlessly hands off to native `egui::DragValue`
/// on hover, click, drag, or focus.
#[allow(clippy::too_many_arguments)]
fn show_labeled_cached_drag<T: egui::emath::Numeric>(
    ui: &mut Ui,
    cache: &mut ChromeGalleyCache,
    active_slot: &mut Option<usize>,
    slot: usize,
    label_galley: Option<Arc<Galley>>,
    value: &mut T,
    value_u64: u64,
    range: RangeInclusive<T>,
) {
    if *active_slot == Some(slot) {
        ui.horizontal(|ui| {
            let lbl_id = label_galley.map(|lbl| ui.label(lbl).id);
            let resp = ui.add(egui::DragValue::new(value).range(range));
            let resp = if let Some(id) = lbl_id {
                resp.labelled_by(id)
            } else {
                resp
            };
            if !resp.hovered() && !resp.dragged() && !resp.has_focus() && !resp.gained_focus() {
                *active_slot = None;
            }
        });
        return;
    }

    let num_galley = cache.numeric_galley(ui, slot, value_u64);
    let pad = ui.spacing().button_padding;
    let gap = ui.spacing().item_spacing.x;
    let lbl_size = label_galley.as_ref().map_or(Vec2::ZERO, |g| g.size());
    let box_w = (num_galley.size().x + pad.x * 2.0).max(ui.spacing().interact_size.x);
    let box_h = (num_galley.size().y + pad.y * 2.0).max(ui.spacing().interact_size.y);
    let row_size = Vec2::new(lbl_size.x + gap + box_w, box_h.max(lbl_size.y));

    let (row_rect, resp) = ui.allocate_exact_size(row_size, Sense::click_and_drag());
    let val_f64 = value.to_f64();
    resp.widget_info(|| egui::WidgetInfo::drag_value(ui.is_enabled(), val_f64));
    if ui.is_rect_visible(row_rect) {
        let painter = ui.painter();
        if let Some(ref lbl) = label_galley {
            let lbl_pos = egui::pos2(row_rect.min.x, row_rect.center().y - lbl.size().y * 0.5);
            painter.galley(lbl_pos, Arc::clone(lbl), ui.visuals().text_color());
        }
        let box_rect = egui::Rect::from_min_size(
            egui::pos2(
                row_rect.min.x + lbl_size.x + gap,
                row_rect.center().y - box_h * 0.5,
            ),
            Vec2::new(box_w, box_h),
        );
        let visuals = ui.style().interact(&resp);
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
    if resp.hovered() || resp.clicked() || resp.dragged() || resp.has_focus() {
        *active_slot = Some(slot);
    }
}

fn show_autosave_fields(
    ui: &mut Ui,
    state: &mut PreferencesDialogState,
    settings: &mut AppSettings,
) {
    let interval_lbl = state.chrome_cache.autosave_interval_label.clone();
    let v_int = settings.autosave.interval_seconds;
    show_labeled_cached_drag(
        ui,
        &mut state.chrome_cache,
        &mut state.active_drag_slot,
        2,
        interval_lbl,
        &mut settings.autosave.interval_seconds,
        v_int,
        10..=3600,
    );

    let keep_lbl = state.chrome_cache.autosave_keep_label.clone();
    let v_keep = settings.autosave.keep_count as u64;
    show_labeled_cached_drag(
        ui,
        &mut state.chrome_cache,
        &mut state.active_drag_slot,
        3,
        keep_lbl,
        &mut settings.autosave.keep_count,
        v_keep,
        1..=100,
    );

    if let Some(ref info) = state.chrome_cache.autosave_retention_info {
        paint_galley(ui, info);
    }
}

fn show_general_page(ui: &mut Ui, state: &mut PreferencesDialogState, settings: &mut AppSettings) {
    if let Some(ref heading) = state.chrome_cache.general_heading {
        paint_galley(ui, heading);
    }

    let undo_lbl = state.chrome_cache.undo_label.clone();
    let v_undo = u64::from(settings.general.undo_levels);
    show_labeled_cached_drag(
        ui,
        &mut state.chrome_cache,
        &mut state.active_drag_slot,
        0,
        undo_lbl,
        &mut settings.general.undo_levels,
        v_undo,
        10..=10_000,
    );

    let recent_lbl = state.chrome_cache.max_recent_label.clone();
    let v_recent = u64::from(settings.general.max_recent_files);
    show_labeled_cached_drag(
        ui,
        &mut state.chrome_cache,
        &mut state.active_drag_slot,
        1,
        recent_lbl,
        &mut settings.general.max_recent_files,
        v_recent,
        1..=64,
    );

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
        show_autosave_fields(ui, state, settings);
    } else {
        ui.add_enabled_ui(false, |ui| {
            show_autosave_fields(ui, state, settings);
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
        let lbl = ui.label("Lead-in (ms):");
        ui.add(egui::DragValue::new(&mut settings.audio.lead_in_ms).range(0..=5_000))
            .labelled_by(lbl.id);
    });
    ui.horizontal(|ui| {
        let lbl = ui.label("Lead-out (ms):");
        ui.add(egui::DragValue::new(&mut settings.audio.lead_out_ms).range(0..=5_000))
            .labelled_by(lbl.id);
    });
    ui.checkbox(&mut settings.audio.spectrum, "Default to Spectrum mode");
    ui.checkbox(
        &mut settings.audio.medusa_hotkeys,
        "Enable Medusa numpad hotkeys",
    );
    ui.checkbox(
        &mut settings.audio.auto_commit,
        "Auto-commit timing changes",
    );
    ui.checkbox(
        &mut settings.audio.smart_timing,
        "Smart timing (snap new/untimed lines to speech)",
    );
    ui.separator();
    ui.checkbox(
        &mut settings.audio.auto_snap_keyframes,
        "Auto-snap to keyframes",
    );
    ui.checkbox(
        &mut settings.audio.snap_to_lines,
        "Auto-snap to neighbouring line boundaries",
    );
    ui.horizontal(|ui| {
        let lbl = ui.label("Snap distance (px):");
        ui.add(egui::DragValue::new(&mut settings.audio.snap_distance_px).range(1..=64))
            .labelled_by(lbl.id);
    });
}

fn show_video_page(ui: &mut Ui, settings: &mut AppSettings, catalog: &Catalog) {
    ui.heading(catalog.get("prefs-page-video").unwrap_or("Video"));
    ui.checkbox(&mut settings.video.detached_video, "Detached video window");
    ui.horizontal(|ui| {
        let lbl = ui.label("Fast jump step (frames):");
        ui.add(egui::DragValue::new(&mut settings.video.fast_jump_step).range(1..=1000))
            .labelled_by(lbl.id);
    });
    ui.checkbox(
        &mut settings.video.scene_detection,
        "Background scene detection (auto-detect keyframes)",
    );
    ui.horizontal(|ui| {
        let lbl = ui.label("Video frame cache (MiB):");
        ui.add(egui::DragValue::new(&mut settings.video.frame_cache_max_mb).range(32..=4096))
            .labelled_by(lbl.id);
    });
}

fn show_interface_page(
    ui: &mut Ui,
    settings: &mut AppSettings,
    theme_ctl: &mut ThemeController,
    catalog: &Catalog,
) {
    ui.heading(
        catalog
            .get("prefs-page-interface")
            .unwrap_or("Interface / Colours"),
    );
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        for (mode, label) in [
            (ThemeMode::System, "System"),
            (ThemeMode::Light, "Light"),
            (ThemeMode::Dark, "Dark"),
            (ThemeMode::EyeComfortLight, "Eye Comfort (Light)"),
            (ThemeMode::EyeComfortDark, "Eye Comfort (Dark)"),
        ] {
            if ui
                .selectable_label(settings.appearance.theme_mode == mode, label)
                .clicked()
            {
                settings.appearance.theme_mode = mode;
                changed = true;
            }
        }
    });
    if ui
        .add(
            egui::Slider::new(&mut settings.appearance.eye_comfort_strength, 0..=100)
                .text("Eye Comfort strength")
                .suffix("%"),
        )
        .changed()
    {
        changed = true;
    }
    if ui
        .checkbox(
            &mut settings.appearance.eye_comfort_schedule_enabled,
            "Schedule Eye Comfort automatically",
        )
        .changed()
    {
        changed = true;
    }
    if changed {
        let system_is_dark = ui.visuals().dark_mode;
        let spec = resolve_theme_spec(&settings.appearance, system_is_dark, 0);
        let _ = theme_ctl.set_spec(spec);
    }
    ui.checkbox(
        &mut settings.appearance.show_performance_overlay,
        "Show performance overlay in status bar",
    );
    ui.separator();
    ui.strong("Grid");
    ui.horizontal(|ui| {
        let marker_lbl = ui.label("Hidden tag marker:");
        let current_label = match settings.interface.hidden_tag_marker {
            HiddenTagMarker::AegisubCircle => "Aegisub circle",
            HiddenTagMarker::SmallDot => "Small dot",
            HiddenTagMarker::AegisubSun => "Aegisub sun",
            HiddenTagMarker::None => "None",
        };
        egui::ComboBox::from_id_salt("prefs_hidden_tag_marker")
            .selected_text(current_label)
            .show_ui(ui, |ui| {
                ui.selectable_value(
                    &mut settings.interface.hidden_tag_marker,
                    HiddenTagMarker::AegisubCircle,
                    "Aegisub circle",
                );
                ui.selectable_value(
                    &mut settings.interface.hidden_tag_marker,
                    HiddenTagMarker::SmallDot,
                    "Small dot",
                );
                ui.selectable_value(
                    &mut settings.interface.hidden_tag_marker,
                    HiddenTagMarker::AegisubSun,
                    "Aegisub sun",
                );
                ui.selectable_value(
                    &mut settings.interface.hidden_tag_marker,
                    HiddenTagMarker::None,
                    "None",
                );
            })
            .response
            .labelled_by(marker_lbl.id);
    });
    ui.checkbox(
        &mut settings.interface.hide_karaoke_only_markers,
        r"Hide markers for karaoke-only blocks ({\k \kf \ko \K} with nothing else)",
    );
}

/// Language choices of the Spelling page: persisted code and label.
const SPELL_LANGUAGES: [(&str, &str); 4] = [
    ("auto", "Automatic (Vietnamese / English)"),
    ("vi", "Vietnamese"),
    ("en", "English"),
    ("none", "Off"),
];

/// Tone-mark style choices of the Spelling page: persisted code and label.
const TONE_STYLES: [(&str, &str); 3] = [
    ("traditional", "Traditional (hòa, hóa, khỏe, thủy, tùy)"),
    ("modern", "Modern (hoà, hoá, khoẻ, thuỷ, tuỳ)"),
    ("both", "Accept both"),
];

fn code_combo(
    ui: &mut Ui,
    id: &str,
    label_id: egui::Id,
    value: &mut String,
    choices: &[(&str, &str)],
) {
    let selected = choices
        .iter()
        .find(|(code, _)| code.eq_ignore_ascii_case(value))
        .map_or(value.as_str(), |(_, label)| *label);
    egui::ComboBox::from_id_salt(id)
        .selected_text(selected)
        .width(300.0)
        .show_ui(ui, |ui| {
            for (code, label) in choices {
                if ui
                    .selectable_label(code.eq_ignore_ascii_case(value), *label)
                    .clicked()
                {
                    (*code).clone_into(value);
                }
            }
        })
        .response
        .labelled_by(label_id);
}

fn show_spelling_page(ui: &mut Ui, settings: &mut AppSettings, catalog: &Catalog) {
    ui.heading(catalog.get("prefs-page-spelling").unwrap_or("Spelling"));
    ui.checkbox(
        &mut settings.spellcheck.enabled,
        "Check spelling while typing",
    );
    ui.horizontal(|ui| {
        let lbl = ui.label("Language:");
        code_combo(
            ui,
            "prefs_spell_language",
            lbl.id,
            &mut settings.spellcheck.language,
            &SPELL_LANGUAGES,
        );
    });
    ui.horizontal(|ui| {
        let lbl = ui.label("Vietnamese tone mark style:");
        code_combo(
            ui,
            "prefs_spell_tone_style",
            lbl.id,
            &mut settings.spellcheck.tone_style,
            &TONE_STYLES,
        );
    });
    ui.label(
        "Words written in the other style (oa / oe / uy syllables) get a soft amber underline; \
         Edit > Normalize tone marks converts them.",
    );
    ui.separator();
    ui.label(
        "Per script, [Script Info] keys \"Spellcheck Language\" and \"Spellcheck Tone Style\" \
         (traditional / modern / both) override these defaults.",
    );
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
    fn import_aegisub_config_and_render_all_7_pages() {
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

        assert_eq!(PrefsPage::ALL.len(), 7);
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
}
