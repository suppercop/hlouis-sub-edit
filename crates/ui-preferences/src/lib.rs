//! Full 7-page Aegisub-style Preferences dialog (`egui 0.37`) bound to [`settings::AppSettings`]
//! and [`aegisub_config`], featuring injectable `%APPDATA%\Aegisub\config.json` import and live
//! theme / Eye Comfort preview.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod hotkeys_editor;

use aegisub_config::import_config_json;
use commands::CommandRegistry;
use egui::{Color32, Galley, Popup, PopupCloseBehavior, Sense, TextStyle, Ui, Vec2};
use i18n_catalog::{Catalog, Locale};
use settings::{
    AppSettings, AppearancePrefs, AudioPrefs, AutomationPrefs, AutosavePrefs, GeneralPrefs,
    HiddenTagMarker, PathsPrefs, SpellcheckPrefs, ThemeMode, TimingPrefs, VideoPrefs,
};
use std::fs;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use ui_theme::{
    GalleyEpoch, ThemeController, exact_color_edit_button_srgb_localized, resolve_theme_spec,
};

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
    undo_memory_label: Option<Arc<Galley>>,
    max_recent_label: Option<Arc<Galley>>,
    update_check: Option<Arc<Galley>>,
    autosave_heading: Option<Arc<Galley>>,
    autosave_enabled: Option<Arc<Galley>>,
    autosave_interval_label: Option<Arc<Galley>>,
    autosave_keep_label: Option<Arc<Galley>>,
    autosave_max_age_label: Option<Arc<Galley>>,
    autosave_on_every_change: Option<Arc<Galley>>,
    autosave_backup_enabled: Option<Arc<Galley>>,
    autosave_retention_info: Option<Arc<Galley>>,
    import_btn: Option<Arc<Galley>>,
    reset_page_btn: Option<Arc<Galley>>,
    ok_btn: Option<Arc<Galley>>,
    apply_btn: Option<Arc<Galley>>,
    cancel_btn: Option<Arc<Galley>>,
    /// Cached numeric display galleys across zero-alloc cached slots:
    /// - 0..=5 General: `[undo_levels, undo_memory_mb, max_recent_files, interval_s, keep_count, max_age_days]`
    /// - 6..=9 Interface HH:MM: `[from_h, from_m, to_h, to_m]` (2-digit zero-padded)
    /// - 10..=11 Interface typography: `[grid_font_size, edit_box_font_size]`
    num_galleys: [Option<(u64, Arc<Galley>)>; 12],
    /// Lazily populated galleys for the `Interface / Colours` page (`None` until visited).
    interface: Option<InterfaceGalleyCache>,
}

#[derive(Clone)]
struct InterfaceGalleyCache {
    heading: Arc<Galley>,
    follow_system: Arc<Galley>,
    eye_schedule: Arc<Galley>,
    eye_from: Arc<Galley>,
    eye_to: Arc<Galley>,
    colon: Arc<Galley>,
    perf_overlay: Arc<Galley>,
    grid_heading: Arc<Galley>,
    hidden_marker_lbl: Arc<Galley>,
    marker_labels: [&'static str; 4],
    hide_karaoke_markers: Arc<Galley>,
    columns_lbl: Arc<Galley>,
    col_checks: [Arc<Galley>; 5],
    header_tint_lbl: Arc<Galley>,
    linenum_tint_lbl: Arc<Galley>,
    reset_btn: Arc<Galley>,
    grid_font_lbl: Arc<Galley>,
    editbox_font_lbl: Arc<Galley>,
}

impl InterfaceGalleyCache {
    // Declarative table building all cached Interface/Colours label galleys once per epoch.
    #[allow(clippy::too_many_lines)]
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
                follow_system: layout(
                    catalog
                        .get("prefs-theme-follow-system")
                        .unwrap_or("Follow Windows System theme (Light / Dark)"),
                    &body_font,
                ),
                eye_schedule: layout(
                    catalog
                        .get("prefs-eye-comfort-schedule")
                        .unwrap_or("Schedule Eye Comfort automatically"),
                    &body_font,
                ),
                eye_from: layout(
                    catalog.get("prefs-eye-comfort-from").unwrap_or("From:"),
                    &body_font,
                ),
                eye_to: layout(
                    catalog.get("prefs-eye-comfort-to").unwrap_or("To:"),
                    &body_font,
                ),
                colon: layout(":", &button_font),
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
                columns_lbl: layout(
                    catalog
                        .get("prefs-iface-columns")
                        .unwrap_or("Default visible columns:"),
                    &body_font,
                ),
                col_checks: [
                    layout(
                        catalog.get("prefs-col-layer").unwrap_or("Layer"),
                        &body_font,
                    ),
                    layout(
                        catalog.get("prefs-col-actor").unwrap_or("Actor"),
                        &body_font,
                    ),
                    layout(
                        catalog.get("prefs-col-effect").unwrap_or("Effect"),
                        &body_font,
                    ),
                    layout(
                        catalog.get("prefs-col-margins").unwrap_or("Margins"),
                        &body_font,
                    ),
                    layout(catalog.get("prefs-col-cps").unwrap_or("CPS"), &body_font),
                ],
                header_tint_lbl: layout(
                    catalog
                        .get("prefs-iface-header-tint")
                        .unwrap_or("Grid header tint:"),
                    &body_font,
                ),
                linenum_tint_lbl: layout(
                    catalog
                        .get("prefs-iface-linenum-tint")
                        .unwrap_or("Line-number column tint:"),
                    &body_font,
                ),
                reset_btn: layout(
                    catalog.get("btn-reset-plain").unwrap_or("Reset"),
                    &button_font,
                ),
                grid_font_lbl: layout(
                    catalog
                        .get("prefs-iface-grid-font-size")
                        .unwrap_or("Grid font size (pt):"),
                    &body_font,
                ),
                editbox_font_lbl: layout(
                    catalog
                        .get("prefs-iface-editbox-font-size")
                        .unwrap_or("Edit Box font size (pt):"),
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
    // Declarative table building all cached General/Footer label galleys once per epoch.
    #[allow(clippy::too_many_lines)]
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
            self.undo_memory_label = Some(layout(
                catalog
                    .get("prefs-undo-memory")
                    .unwrap_or("Undo memory budget (MiB):"),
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
            self.autosave_max_age_label = Some(layout(
                catalog
                    .get("prefs-autosave-max-age")
                    .unwrap_or("Delete autosaves older than (days, 0 = never):"),
                &body_font,
            ));
            self.autosave_on_every_change = Some(layout(
                catalog
                    .get("prefs-autosave-on-every-change")
                    .unwrap_or("Autosave after every edit"),
                &body_font,
            ));
            self.autosave_backup_enabled = Some(layout(
                catalog
                    .get("prefs-autosave-backup-enabled")
                    .unwrap_or("Create automatic backup (.AUTOBACK) on open/save"),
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
            self.reset_page_btn = Some(layout(
                catalog.get("prefs-btn-reset-page").unwrap_or("Reset Page"),
                &button_font,
            ));
            self.ok_btn = Some(layout(catalog.get("btn-ok").unwrap_or("OK"), &button_font));
            self.apply_btn = Some(layout(
                catalog.get("btn-apply").unwrap_or("Apply"),
                &button_font,
            ));
            self.cancel_btn = Some(layout(
                catalog.get("btn-cancel").unwrap_or("Cancel"),
                &button_font,
            ));
        });
        self.num_galleys = Default::default();
        self.interface = None;
        self.generation = epoch_gen;
        self.locale = Some(loc);
        self.font_sizes = sizes;
    }

    /// Returns a cached numeric galley for `slot`, re-shaping only when `value` changes.
    fn numeric_galley_fmt(
        &mut self,
        ui: &Ui,
        slot: usize,
        value: u64,
        two_digit: bool,
    ) -> Arc<Galley> {
        if let Some((cached_val, ref g)) = self.num_galleys[slot]
            && cached_val == value
        {
            return Arc::clone(g);
        }
        let btn_font = TextStyle::Button.resolve(ui.style());
        let text = if two_digit {
            format!("{value:02}")
        } else {
            value.to_string()
        };
        let g = ui
            .ctx()
            .fonts_mut(|f| f.layout_no_wrap(text, btn_font, Color32::PLACEHOLDER));
        self.num_galleys[slot] = Some((value, Arc::clone(&g)));
        g
    }

    /// Returns a cached numeric galley for `slot`, re-shaping only when `value` changes.
    #[inline]
    fn numeric_galley(&mut self, ui: &Ui, slot: usize, value: u64) -> Arc<Galley> {
        self.numeric_galley_fmt(ui, slot, value, false)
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
    /// Live Windows dark/light polarity injected by the shell/app host (`None` falls back to
    /// `ui.visuals().dark_mode`).
    pub system_is_dark: Option<bool>,
    /// Current local minutes since midnight (`0..=1439`) injected by the host for Eye Comfort
    /// schedule live preview (`None` falls back to UTC/system clock minutes).
    pub now_minutes: Option<u16>,
    new_autoload_dir: String,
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
            system_is_dark: None,
            now_minutes: None,
            new_autoload_dir: String::new(),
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
            self.hotkey_filter.clear();
            self.hotkey_editor.status_message = None;
            self.import_status = None;
            self.new_autoload_dir.clear();
        }
    }

    /// Commits the active Preferences session and discards its rollback snapshot.
    pub fn commit_session(&mut self) {
        self.session_snapshot = None;
        self.hotkey_editor.capturing = false;
    }

    /// Snapshots current validated settings/hotkeys as the new rollback baseline after clicking
    /// `Apply` while leaving the dialog open.
    pub fn apply_session(&mut self, settings: &AppSettings, commands: &CommandRegistry) {
        self.session_snapshot = Some((settings.clone(), commands.clone()));
        self.hotkey_editor.capturing = false;
    }

    /// Reverts `settings` and `commands` back to the session snapshot captured on open (if any),
    /// clearing hotkey capture state and invalidating cached hotkey rows.
    pub fn cancel_session(
        &mut self,
        settings: &mut AppSettings,
        commands: &mut CommandRegistry,
    ) -> bool {
        self.hotkey_filter.clear();
        self.hotkey_editor.invalidate_cache();
        self.hotkey_editor.capturing = false;
        self.hotkey_editor.status_message = None;
        self.import_status = None;
        self.new_autoload_dir.clear();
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
    import_aegisub_settings_from_path_with_catalog(path, settings, &Catalog::for_locale(Locale::En))
}

/// Imports an Aegisub `config.json` file from `path` into `settings`, formatting localized status
/// and error messages via `catalog`.
///
/// # Errors
/// Returns a localized human-readable error if the file cannot be read or parsed.
pub fn import_aegisub_settings_from_path_with_catalog(
    path: &Path,
    settings: &mut AppSettings,
    catalog: &Catalog,
) -> Result<String, String> {
    let path_str = path.display().to_string();
    let fmt = |key: &str, args: &[(&str, &str)], fallback: String| {
        let mut out = String::new();
        if catalog.format_into(key, args, &mut out) {
            out
        } else {
            fallback
        }
    };
    let raw = fs::read_to_string(path).map_err(|e| {
        let err_str = e.to_string();
        fmt(
            "prefs-import-read-failed",
            &[("path", &path_str), ("err", &err_str)],
            format!("Failed to read {path_str}: {err_str}"),
        )
    })?;
    let imported = import_config_json(&raw).map_err(|e| {
        let err_str = e.to_string();
        fmt(
            "prefs-import-invalid-json",
            &[("err", &err_str)],
            format!("Invalid Aegisub config.json: {err_str}"),
        )
    })?;
    settings.import_from_aegisub(&imported);
    settings.validate_and_clamp();
    let lead_in = settings.audio.lead_in_ms.to_string();
    let lead_out = settings.audio.lead_out_ms.to_string();
    Ok(fmt(
        "prefs-import-done",
        &[
            ("path", &path_str),
            ("lead_in", &lead_in),
            ("lead_out", &lead_out),
        ],
        format!(
            "Imported Aegisub settings from {path_str} (lead-in={lead_in}ms, lead-out={lead_out}ms)"
        ),
    ))
}

/// Outcome returned by [`show_preferences_dialog`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrefsDialogAction {
    None,
    Apply,
    ApplyAndClose,
    Cancel,
}

/// Renders the 6-item sidebar strip as one widget when AccessKit is off, or individual
/// selectable buttons when AccessKit is active (keeping full accessibility & focus parity).
struct SidebarLayout {
    strip_rect: egui::Rect,
    strip_id: egui::Id,
    item_sizes: [Vec2; 6],
    y_offsets: [f32; 6],
    pad_x: f32,
}

fn show_sidebar_strip_a11y(
    ui: &mut Ui,
    layout: &SidebarLayout,
    sidebar: &[Arc<Galley>; 6],
    active_page: &mut PrefsPage,
    just_opened: bool,
) {
    let enabled = ui.is_enabled();
    for (i, (page, galley)) in PrefsPage::ALL
        .iter()
        .copied()
        .zip(sidebar.iter())
        .enumerate()
    {
        let item_rect = egui::Rect::from_min_size(
            egui::pos2(
                layout.strip_rect.min.x,
                layout.strip_rect.min.y + layout.y_offsets[i],
            ),
            layout.item_sizes[i],
        );
        let resp = ui.interact(
            item_rect,
            layout.strip_id.with(("pref_sb", i)),
            Sense::click(),
        );
        let selected = *active_page == page;
        resp.widget_info(|| {
            egui::WidgetInfo::selected(egui::Role::Button, enabled, selected, galley.text())
        });
        if just_opened && page == PrefsPage::General {
            resp.request_focus();
        }
        if resp.clicked() {
            *active_page = page;
        }
        if ui.is_rect_visible(item_rect) {
            let visuals = ui.style().interact_selectable(&resp, selected);
            let painter = ui.painter();
            if selected || resp.hovered() || resp.has_focus() {
                painter.rect(
                    item_rect,
                    visuals.corner_radius,
                    visuals.bg_fill,
                    visuals.bg_stroke,
                    egui::StrokeKind::Inside,
                );
            }
            let pos = egui::pos2(
                item_rect.min.x + layout.pad_x,
                item_rect.center().y - galley.size().y * 0.5,
            );
            painter.galley(pos, Arc::clone(galley), visuals.text_color());
        }
    }
}

fn paint_sidebar_strip(
    ui: &Ui,
    layout: &SidebarLayout,
    sidebar: &[Arc<Galley>; 6],
    active_page: PrefsPage,
    hovered_idx: Option<usize>,
) {
    let visuals = ui.visuals();
    let painter = ui.painter();
    let inactive_fg = visuals.widgets.inactive.fg_stroke.color;
    let active_sel = &visuals.selection;
    let hovered_w = &visuals.widgets.hovered;
    let inactive_cr = visuals.widgets.inactive.corner_radius;
    for (i, (page, galley)) in PrefsPage::ALL
        .iter()
        .copied()
        .zip(sidebar.iter())
        .enumerate()
    {
        let item_rect = egui::Rect::from_min_size(
            egui::pos2(
                layout.strip_rect.min.x,
                layout.strip_rect.min.y + layout.y_offsets[i],
            ),
            layout.item_sizes[i],
        );
        let selected = active_page == page;
        let hovered = hovered_idx == Some(i);
        let text_color = if selected {
            let (cr, stroke) = if hovered {
                (hovered_w.corner_radius, hovered_w.bg_stroke)
            } else {
                (inactive_cr, active_sel.stroke)
            };
            painter.rect(
                item_rect,
                cr,
                active_sel.bg_fill,
                stroke,
                egui::StrokeKind::Inside,
            );
            active_sel.stroke.color
        } else if hovered {
            painter.rect(
                item_rect,
                hovered_w.corner_radius,
                hovered_w.weak_bg_fill,
                hovered_w.bg_stroke,
                egui::StrokeKind::Inside,
            );
            hovered_w.fg_stroke.color
        } else {
            inactive_fg
        };
        let pos = egui::pos2(
            item_rect.min.x + layout.pad_x,
            item_rect.center().y - galley.size().y * 0.5,
        );
        painter.galley(pos, Arc::clone(galley), text_color);
    }
}

/// Renders the 6-item sidebar strip as one widget when AccessKit is off, or individual
/// selectable buttons when AccessKit is active (keeping full accessibility & focus parity).
fn show_sidebar_strip(
    ui: &mut Ui,
    sidebar: &[Arc<Galley>; 6],
    active_page: &mut PrefsPage,
    just_opened: bool,
    has_accesskit: bool,
) {
    let spacing = ui.spacing();
    let pad = spacing.button_padding;
    let gap_y = spacing.item_spacing.y;
    let min_h = spacing.interact_size.y;
    let mut item_sizes = [Vec2::ZERO; 6];
    let mut y_offsets = [0.0_f32; 6];
    let mut max_w = 150.0_f32;
    let mut total_h = 0.0_f32;
    for (i, g) in sidebar.iter().enumerate() {
        if i > 0 {
            total_h += gap_y;
        }
        y_offsets[i] = total_h;
        let sz = Vec2::new(
            (g.size().x + pad.x * 2.0).max(142.0),
            (g.size().y + pad.y * 2.0).max(min_h),
        );
        item_sizes[i] = sz;
        max_w = max_w.max(sz.x);
        total_h += sz.y;
    }

    let (strip_rect, strip_resp) =
        ui.allocate_exact_size(Vec2::new(max_w, total_h), Sense::click());
    let layout = SidebarLayout {
        strip_rect,
        strip_id: strip_resp.id,
        item_sizes,
        y_offsets,
        pad_x: pad.x,
    };

    if has_accesskit {
        show_sidebar_strip_a11y(ui, &layout, sidebar, active_page, just_opened);
        return;
    }

    if just_opened {
        strip_resp.request_focus();
    }
    let hit_idx = |pos: egui::Pos2| -> Option<usize> {
        let local_x = pos.x - strip_rect.min.x;
        let local_y = pos.y - strip_rect.min.y;
        if local_x < 0.0 || local_y < 0.0 || local_y > total_h {
            return None;
        }
        let idx = y_offsets
            .partition_point(|&y| y <= local_y)
            .saturating_sub(1);
        (idx < 6 && local_x <= item_sizes[idx].x && local_y <= y_offsets[idx] + item_sizes[idx].y)
            .then_some(idx)
    };
    let hovered_idx = strip_resp.hover_pos().and_then(hit_idx);
    if strip_resp.clicked()
        && let Some(idx) =
            hovered_idx.or_else(|| strip_resp.interact_pointer_pos().and_then(hit_idx))
    {
        *active_page = PrefsPage::ALL[idx];
    }

    if ui.is_rect_visible(strip_rect) {
        paint_sidebar_strip(ui, &layout, sidebar, *active_page, hovered_idx);
    }
}

struct FooterButtonsLayout {
    xs: [f32; 4],
    widths: [f32; 4],
    top: f32,
    btn_h: f32,
}

fn paint_prefs_footer_buttons(
    ui: &Ui,
    galleys: [&Arc<Galley>; 4],
    layout: &FooterButtonsLayout,
    hovered_idx: Option<usize>,
    down: bool,
) {
    let visuals = ui.visuals();
    let painter = ui.painter();
    let w_inactive = &visuals.widgets.inactive;
    let w_hovered = &visuals.widgets.hovered;
    let w_active = &visuals.widgets.active;
    let primary_col = if visuals.window_fill.r() > 128 {
        Color32::from_rgb(0, 103, 192)
    } else {
        visuals.hyperlink_color
    };
    for (i, galley) in galleys.iter().enumerate() {
        let btn_rect = egui::Rect::from_min_size(
            egui::pos2(layout.xs[i], layout.top),
            Vec2::new(layout.widths[i], layout.btn_h),
        );
        let is_hov = hovered_idx == Some(i);
        let is_act = is_hov && down;
        let wv = if is_act {
            w_active
        } else if is_hov {
            w_hovered
        } else {
            w_inactive
        };
        painter.rect(
            btn_rect,
            wv.corner_radius,
            wv.weak_bg_fill,
            wv.bg_stroke,
            egui::StrokeKind::Inside,
        );
        let text_pos = egui::pos2(
            btn_rect.center().x - galley.size().x * 0.5,
            btn_rect.center().y - galley.size().y * 0.5,
        );
        painter.galley(text_pos, Arc::clone(galley), wv.text_color());
        if i == 1 && !is_hov && !is_act {
            painter.rect_stroke(
                btn_rect,
                egui::CornerRadius::same(3),
                egui::Stroke::new(1.15, primary_col),
                egui::StrokeKind::Inside,
            );
        }
    }
}

/// Renders the right-aligned `[Reset Page] [OK] [Apply] [Cancel]` footer strip with zero child
/// `Ui` scopes and one batched interaction when AccessKit is inactive.
fn show_prefs_footer_strip(
    ui: &mut Ui,
    has_accesskit: bool,
    galleys: [&Arc<Galley>; 4],
) -> [bool; 4] {
    if has_accesskit {
        return ui_theme::fast_dialog_footer_buttons_a11y(
            ui,
            true,
            [
                (galleys[0], true, false),
                (galleys[1], true, true),
                (galleys[2], true, false),
                (galleys[3], true, false),
            ],
        );
    }

    ui.add_space(6.0);
    ui.separator();
    ui.add_space(6.0);
    let spacing = ui.spacing();
    let pad_x = spacing.button_padding.x * 2.0;
    let pad_y = spacing.button_padding.y * 2.0;
    let gap = spacing.item_spacing.x;
    let mut widths = [0.0_f32; 4];
    let mut strip_w = 0.0_f32;
    let mut btn_h = 25.0_f32;
    for (idx, galley) in galleys.iter().enumerate() {
        if idx > 0 {
            strip_w += gap;
        }
        let bw = (galley.size().x + pad_x).max(78.0);
        widths[idx] = bw;
        strip_w += bw;
        btn_h = btn_h.max(galley.size().y + pad_y);
    }
    let row_h = btn_h.max(27.0);
    let avail = if ui.is_sizing_pass() {
        strip_w
    } else {
        ui.available_width().max(strip_w)
    };
    let (strip_rect, strip_resp) = ui.allocate_exact_size(Vec2::new(avail, row_h), Sense::click());
    let start_x = (strip_rect.right() - strip_w).max(strip_rect.left());
    let top = strip_rect.center().y - btn_h * 0.5;
    let mut xs = [0.0_f32; 4];
    let mut cur_x = start_x;
    for i in 0..4 {
        xs[i] = cur_x;
        cur_x += widths[i] + gap;
    }

    let hit_idx = |pos: egui::Pos2| -> Option<usize> {
        if pos.y < top || pos.y > top + btn_h || pos.x < start_x {
            return None;
        }
        (0..4).find(|&i| pos.x >= xs[i] && pos.x <= xs[i] + widths[i])
    };

    let hovered_idx = strip_resp.hover_pos().and_then(hit_idx);
    let down = strip_resp.is_pointer_button_down_on();
    let mut clicked = [false; 4];
    if strip_resp.clicked()
        && let Some(idx) =
            hovered_idx.or_else(|| strip_resp.interact_pointer_pos().and_then(hit_idx))
    {
        clicked[idx] = true;
    }

    if ui.is_rect_visible(strip_rect) {
        let layout = FooterButtonsLayout {
            xs,
            widths,
            top,
            btn_h,
        };
        paint_prefs_footer_buttons(ui, galleys, &layout, hovered_idx, down);
    }
    clicked
}

/// Renders a cached checkbox directly without `WidgetText` overhead.
pub(crate) fn fast_checkbox(ui: &mut Ui, checked: &mut bool, galley: &Arc<Galley>) {
    let has_accesskit = ui.ctx().has_accesskit_node(egui::accesskit_root_id());
    fast_checkbox_a11y(ui, checked, galley, has_accesskit);
}

#[inline]
pub(crate) fn fast_checkbox_a11y(
    ui: &mut Ui,
    checked: &mut bool,
    galley: &Arc<Galley>,
    has_accesskit: bool,
) {
    let spacing = ui.spacing();
    let icon_w = spacing.icon_width;
    let icon_gap = spacing.icon_spacing;
    let size = Vec2::new(
        icon_w + icon_gap + galley.size().x,
        galley.size().y.max(icon_w).max(spacing.interact_size.y),
    );
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    if resp.clicked() {
        *checked = !*checked;
    }
    if has_accesskit || resp.clicked() || resp.gained_focus() {
        resp.widget_info(|| {
            egui::WidgetInfo::selected(
                egui::Role::CheckBox,
                ui.is_enabled(),
                *checked,
                galley.text(),
            )
        });
    }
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

/// Renders a cached label directly on `ui` without `WidgetText` or `Sense::hover()` overhead.
#[inline]
pub(crate) fn paint_galley(ui: &mut Ui, galley: &Arc<Galley>) {
    let (_, rect) = ui.allocate_space(galley.size());
    if ui.is_rect_visible(rect) {
        ui.painter()
            .galley(rect.min, Arc::clone(galley), ui.visuals().text_color());
    }
}

/// Renders a cached button directly on `ui` without `WidgetText` overhead.
pub(crate) fn fast_button(ui: &mut Ui, galley: &Arc<Galley>) -> bool {
    let has_accesskit = ui.ctx().has_accesskit_node(egui::accesskit_root_id());
    fast_button_a11y(ui, galley, has_accesskit)
}

#[inline]
pub(crate) fn fast_button_a11y(ui: &mut Ui, galley: &Arc<Galley>, has_accesskit: bool) -> bool {
    let pad = ui.spacing().button_padding;
    let size = Vec2::new(
        galley.size().x + pad.x * 2.0,
        (galley.size().y + pad.y * 2.0).max(ui.spacing().interact_size.y),
    );
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    if has_accesskit || resp.clicked() || resp.gained_focus() {
        resp.widget_info(|| {
            egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), galley.text())
        });
    }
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
    import_aegisub_hotkeys_from_path, import_aegisub_hotkeys_from_path_with_catalog,
    show_hotkeys_dialog,
};

fn fallback_now_minutes() -> u16 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    ((secs / 60) % 1_440) as u16
}

#[inline]
fn apply_live_theme(
    state: &PreferencesDialogState,
    ui: &Ui,
    settings: &AppSettings,
    theme_ctl: &mut ThemeController,
) {
    let sys_dark = state
        .system_is_dark
        .unwrap_or_else(|| ui.visuals().dark_mode);
    let now_min = state.now_minutes.unwrap_or_else(fallback_now_minutes);
    let spec = resolve_theme_spec(&settings.appearance, sys_dark, now_min);
    let _ = theme_ctl.set_spec(spec);
}

fn reset_active_page_to_defaults(
    page: PrefsPage,
    state: &mut PreferencesDialogState,
    settings: &mut AppSettings,
    commands: &mut CommandRegistry,
    theme_ctl: &mut ThemeController,
    ui: &Ui,
) {
    match page {
        PrefsPage::General => {
            let def_gen = GeneralPrefs::default();
            settings.general.undo_levels = def_gen.undo_levels;
            settings.general.undo_memory_mb = def_gen.undo_memory_mb;
            settings.general.max_recent_files = def_gen.max_recent_files;
            settings.general.check_for_updates = def_gen.check_for_updates;
            settings.autosave = AutosavePrefs::default();
        }
        PrefsPage::Audio => {
            let keep_spatial = settings.audio.spatial_audio;
            let keep_mode = settings.audio.spatial_mode;
            let keep_ram = settings.audio.cache_ram_mb;
            settings.audio = AudioPrefs {
                spatial_audio: keep_spatial,
                spatial_mode: keep_mode,
                cache_ram_mb: keep_ram,
                ..AudioPrefs::default()
            };
            settings.timing = TimingPrefs::default();
        }
        PrefsPage::Video => {
            let def_vid = VideoPrefs::default();
            settings.video.fast_jump_step = def_vid.fast_jump_step;
            settings.video.frame_cache_max_mb = def_vid.frame_cache_max_mb;
            settings.video.default_zoom_idx = def_vid.default_zoom_idx;
            settings.video.check_script_res = def_vid.check_script_res;
            settings.video.index_cache_max_mb = def_vid.index_cache_max_mb;
            settings.video.idle_preindex_siblings = def_vid.idle_preindex_siblings;
        }
        PrefsPage::InterfaceColours => {
            let def_app = AppearancePrefs::default();
            if settings.appearance.theme_mode == ThemeMode::System {
                settings.appearance.theme_mode = def_app.theme_mode;
            }
            settings.appearance.eye_comfort_schedule_enabled = def_app.eye_comfort_schedule_enabled;
            settings.appearance.eye_comfort_from_min = def_app.eye_comfort_from_min;
            settings.appearance.eye_comfort_to_min = def_app.eye_comfort_to_min;
            settings.appearance.show_performance_overlay = def_app.show_performance_overlay;
            settings.appearance.grid_font_size = def_app.grid_font_size;
            settings.appearance.edit_box_font_size = def_app.edit_box_font_size;

            let def_iface = settings::InterfacePrefs::default();
            settings.interface.hidden_tag_marker = def_iface.hidden_tag_marker;
            settings.interface.hide_karaoke_only_markers = def_iface.hide_karaoke_only_markers;
            settings.interface.show_col_layer = def_iface.show_col_layer;
            settings.interface.show_col_actor = def_iface.show_col_actor;
            settings.interface.show_col_effect = def_iface.show_col_effect;
            settings.interface.show_col_margins = def_iface.show_col_margins;
            settings.interface.show_col_cps = def_iface.show_col_cps;
            settings.interface.grid_header_color = def_iface.grid_header_color;
            settings.interface.grid_line_num_color = def_iface.grid_line_num_color;

            apply_live_theme(state, ui, settings, theme_ctl);
        }
        PrefsPage::Hotkeys => {
            commands.reset_to_defaults();
            state.hotkey_editor.invalidate_cache();
        }
        PrefsPage::Spelling => {
            let keep_enabled = settings.spellcheck.enabled;
            settings.spellcheck = SpellcheckPrefs {
                enabled: keep_enabled,
                ..SpellcheckPrefs::default()
            };
        }
        PrefsPage::Advanced => {
            let def_auto = AutomationPrefs::default();
            settings.automation.safe_sandbox = def_auto.safe_sandbox;
            settings.automation.trace_level = def_auto.trace_level;
            settings.automation.autoload_dirs = def_auto.autoload_dirs;
            settings.paths = PathsPrefs::default();
            settings.audio.cache_ram_mb = AudioPrefs::default().cache_ram_mb;
            settings.advanced = settings::AdvancedPrefs::default();
        }
    }
}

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
    let has_accesskit = ui.ctx().has_accesskit_node(egui::accesskit_root_id());

    ui.horizontal(|ui| {
        if let Some(sidebar) = state.chrome_cache.sidebar.take() {
            show_sidebar_strip(
                ui,
                &sidebar,
                &mut state.active_page,
                just_opened,
                has_accesskit,
            );
            state.chrome_cache.sidebar = Some(sidebar);
        }

        ui.separator();

        ui.vertical(|ui| {
            ui.set_min_width(430.0);
            match state.active_page {
                PrefsPage::General => {
                    show_general_page(ui, state, settings, catalog, has_accesskit);
                }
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
                PrefsPage::Advanced => show_advanced_page(ui, state, settings, catalog),
            }
        });
    });

    let mut reset_page_clicked = false;
    if let (Some(reset_g), Some(ok_g), Some(apply_g), Some(cancel_g)) = (
        state.chrome_cache.reset_page_btn.as_ref(),
        state.chrome_cache.ok_btn.as_ref(),
        state.chrome_cache.apply_btn.as_ref(),
        state.chrome_cache.cancel_btn.as_ref(),
    ) {
        let [reset_c, ok_c, apply_c, cancel_c] =
            show_prefs_footer_strip(ui, has_accesskit, [reset_g, ok_g, apply_g, cancel_g]);
        if reset_c {
            reset_page_clicked = true;
        }
        if ok_c {
            settings.validate_and_clamp();
            action = PrefsDialogAction::ApplyAndClose;
        }
        if apply_c {
            settings.validate_and_clamp();
            action = PrefsDialogAction::Apply;
        }
        if cancel_c {
            action = PrefsDialogAction::Cancel;
        }
    }
    if reset_page_clicked {
        reset_active_page_to_defaults(state.active_page, state, settings, commands, theme_ctl, ui);
    }
    match action {
        PrefsDialogAction::ApplyAndClose => state.commit_session(),
        PrefsDialogAction::Apply => state.apply_session(settings, commands),
        PrefsDialogAction::Cancel => {
            if state.cancel_session(settings, commands) {
                apply_live_theme(state, ui, settings, theme_ctl);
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
    if has_accesskit || box_resp.clicked() || box_resp.gained_focus() {
        box_resp.widget_info(|| egui::WidgetInfo::drag_value(enabled, val_f64));
    }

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
enum NumericTarget<'a> {
    Usize(&'a mut usize),
    U32(&'a mut u32),
    U64(&'a mut u64),
}

impl NumericTarget<'_> {
    #[inline]
    fn as_u64(&self) -> u64 {
        match self {
            Self::Usize(v) => **v as u64,
            Self::U32(v) => u64::from(**v),
            Self::U64(v) => **v,
        }
    }

    #[inline]
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn set_clamped(&mut self, val: f64, min: f64, max: f64) {
        let clamped = val.round().clamp(min, max).max(0.0);
        match self {
            Self::Usize(v) => **v = clamped as usize,
            Self::U32(v) => **v = clamped as u32,
            Self::U64(v) => **v = clamped as u64,
        }
    }
}

enum FastPrefRow<'a> {
    Check {
        label: Option<&'a Arc<Galley>>,
        checked: &'a mut bool,
        enabled: bool,
    },
    Drag {
        slot: usize,
        label: Option<&'a Arc<Galley>>,
        num_galley: Arc<Galley>,
        target: NumericTarget<'a>,
        min_f64: f64,
        max_f64: f64,
        enabled: bool,
    },
}

/// Batches a vertical stack of cached checkboxes and idle numeric `DragValue` rows into a single
/// `ui.allocate_exact_size(..., Sense::click_and_drag())` interaction, handing off cleanly to native
/// `egui::DragValue` on hover/click/drag.
#[allow(clippy::too_many_lines)]
fn show_fast_pref_rows<const N: usize>(
    ui: &mut Ui,
    active_drag_slot: &mut Option<usize>,
    pending_focus_slot: &mut Option<usize>,
    mut rows: [FastPrefRow<'_>; N],
) {
    let spacing = ui.spacing();
    let pad = spacing.button_padding;
    let gap_x = spacing.item_spacing.x;
    let gap_y = spacing.item_spacing.y;
    let interact_sz = spacing.interact_size;
    let icon_w = spacing.icon_width;
    let icon_gap = spacing.icon_spacing;
    let outer_enabled = ui.is_enabled();

    let mut row_sizes = [Vec2::ZERO; N];
    let mut y_offsets = [0.0_f32; N];
    let mut box_sizes = [Vec2::ZERO; N];
    let mut max_w = 0.0_f32;
    let mut total_h = 0.0_f32;

    for (i, row) in rows.iter().enumerate() {
        if i > 0 {
            total_h += gap_y;
        }
        y_offsets[i] = total_h;
        match row {
            FastPrefRow::Check { label, .. } => {
                let g_sz = label.map_or(Vec2::ZERO, |g| g.size());
                let sz = Vec2::new(
                    icon_w + icon_gap + g_sz.x,
                    g_sz.y.max(icon_w).max(interact_sz.y),
                );
                row_sizes[i] = sz;
                max_w = max_w.max(sz.x);
                total_h += sz.y;
            }
            FastPrefRow::Drag {
                label, num_galley, ..
            } => {
                let lbl_sz = label.map_or(Vec2::ZERO, |g| g.size());
                let bsz = Vec2::new(
                    (num_galley.size().x + pad.x * 2.0).max(interact_sz.x),
                    (num_galley.size().y + pad.y * 2.0).max(interact_sz.y),
                );
                let sz = Vec2::new(lbl_sz.x + gap_x + bsz.x, bsz.y.max(lbl_sz.y));
                box_sizes[i] = bsz;
                row_sizes[i] = sz;
                max_w = max_w.max(sz.x);
                total_h += sz.y;
            }
        }
    }

    let (strip_rect, strip_resp) =
        ui.allocate_exact_size(Vec2::new(max_w, total_h), Sense::click_and_drag());
    let hover_pos = strip_resp.hover_pos();
    let pointer_pos = strip_resp.interact_pointer_pos();
    let clicked = strip_resp.clicked();
    let dragging = strip_resp.dragged() || strip_resp.is_pointer_button_down_on();
    let drag_delta = if dragging {
        strip_resp.drag_delta()
    } else {
        Vec2::ZERO
    };

    let hit_row = |pos: egui::Pos2| -> Option<usize> {
        let local_y = pos.y - strip_rect.min.y;
        if local_y < 0.0 || local_y > total_h {
            return None;
        }
        let idx = y_offsets
            .partition_point(|&y| y <= local_y)
            .saturating_sub(1);
        (idx < N && local_y <= y_offsets[idx] + row_sizes[idx].y).then_some(idx)
    };

    let hovered_row = hover_pos.and_then(|pos| {
        let idx = hit_row(pos)?;
        let rx = strip_rect.min.x;
        let ry = strip_rect.min.y + y_offsets[idx];
        match &rows[idx] {
            FastPrefRow::Check { enabled, .. } => {
                (*enabled && outer_enabled && pos.x >= rx && pos.x <= rx + row_sizes[idx].x)
                    .then_some(idx)
            }
            FastPrefRow::Drag { label, enabled, .. } => {
                let lbl_w = label.map_or(0.0, |g| g.size().x);
                let bx = rx + lbl_w + gap_x;
                let by = ry + (row_sizes[idx].y - box_sizes[idx].y) * 0.5;
                let box_rect = egui::Rect::from_min_size(egui::pos2(bx, by), box_sizes[idx]);
                (*enabled && outer_enabled && box_rect.contains(pos)).then_some(idx)
            }
        }
    });

    if let Some(idx) = hovered_row
        && let FastPrefRow::Drag { slot, .. } = &rows[idx]
    {
        *active_drag_slot = Some(*slot);
        ui.ctx().request_repaint();
    }

    if clicked || dragging {
        let act_pos = hover_pos.or(pointer_pos);
        if let Some(pos) = act_pos
            && let Some(idx) = hit_row(pos)
        {
            let rx = strip_rect.min.x;
            let ry = strip_rect.min.y + y_offsets[idx];
            match &mut rows[idx] {
                FastPrefRow::Check {
                    checked, enabled, ..
                } => {
                    if clicked
                        && *enabled
                        && outer_enabled
                        && pos.x >= rx
                        && pos.x <= rx + row_sizes[idx].x
                    {
                        **checked = !**checked;
                    }
                }
                FastPrefRow::Drag {
                    slot,
                    label,
                    target,
                    min_f64,
                    max_f64,
                    enabled,
                    ..
                } => {
                    let lbl_w = label.map_or(0.0, |g| g.size().x);
                    let bx = rx + lbl_w + gap_x;
                    let by = ry + (row_sizes[idx].y - box_sizes[idx].y) * 0.5;
                    let box_rect = egui::Rect::from_min_size(egui::pos2(bx, by), box_sizes[idx]);
                    if *enabled && outer_enabled && box_rect.contains(pos) {
                        *active_drag_slot = Some(*slot);
                        if clicked {
                            *pending_focus_slot = Some(*slot);
                        }
                        if dragging {
                            let delta = f64::from(drag_delta.x - drag_delta.y);
                            if delta != 0.0 {
                                let box_id = ui.scope_id().with(("pref_drag_box", *slot));
                                let base = target.as_u64() as f64;
                                let precise =
                                    ui.data_mut(|d| d.get_temp::<f64>(box_id)).unwrap_or(base)
                                        + delta;
                                ui.data_mut(|d| d.insert_temp::<f64>(box_id, precise));
                                target.set_clamped(precise, *min_f64, *max_f64);
                            }
                        }
                        ui.ctx().request_repaint();
                    }
                }
            }
        }
    }

    if ui.is_rect_visible(strip_rect) {
        let visuals = ui.visuals();
        let painter = ui.painter();
        let text_enabled = visuals.text_color();
        let w_inactive = &visuals.widgets.inactive;
        let w_hovered = &visuals.widgets.hovered;
        let w_disabled = &visuals.widgets.noninteractive;
        let text_disabled = w_disabled.fg_stroke.color;

        for (i, row) in rows.iter().enumerate() {
            let rx = strip_rect.min.x;
            let ry = strip_rect.min.y + y_offsets[i];
            let rh = row_sizes[i].y;
            let is_hov = hovered_row == Some(i);
            match row {
                FastPrefRow::Check {
                    label,
                    checked,
                    enabled,
                } => {
                    let eff_en = *enabled && outer_enabled;
                    let wv = if !eff_en {
                        w_disabled
                    } else if is_hov {
                        w_hovered
                    } else {
                        w_inactive
                    };
                    let cy = ry + rh * 0.5;
                    let box_rect = egui::Rect::from_center_size(
                        egui::pos2(rx + icon_w * 0.5, cy),
                        Vec2::splat(icon_w),
                    );
                    painter.rect(
                        box_rect,
                        wv.corner_radius,
                        wv.bg_fill,
                        wv.bg_stroke,
                        egui::StrokeKind::Inside,
                    );
                    if **checked {
                        let s = box_rect.shrink(3.0);
                        painter.line_segment(
                            [
                                egui::pos2(s.min.x, s.center().y),
                                egui::pos2(s.center().x - 1.0, s.max.y),
                            ],
                            wv.fg_stroke,
                        );
                        painter.line_segment(
                            [
                                egui::pos2(s.center().x - 1.0, s.max.y),
                                egui::pos2(s.max.x, s.min.y),
                            ],
                            wv.fg_stroke,
                        );
                    }
                    if let Some(g) = label {
                        let text_pos = egui::pos2(rx + icon_w + icon_gap, cy - g.size().y * 0.5);
                        painter.galley(text_pos, Arc::clone(g), wv.text_color());
                    }
                }
                FastPrefRow::Drag {
                    label,
                    num_galley,
                    enabled,
                    ..
                } => {
                    let eff_en = *enabled && outer_enabled;
                    let wv = if !eff_en {
                        w_disabled
                    } else if is_hov {
                        w_hovered
                    } else {
                        w_inactive
                    };
                    let lbl_sz = label.map_or(Vec2::ZERO, |g| g.size());
                    if let Some(lbl) = label {
                        let lbl_y = ry + ((interact_sz.y.max(lbl_sz.y) - lbl_sz.y) * 0.5).floor();
                        painter.galley(
                            egui::pos2(rx, lbl_y),
                            Arc::clone(lbl),
                            if eff_en { text_enabled } else { text_disabled },
                        );
                    }
                    let box_rect = egui::Rect::from_min_size(
                        egui::pos2(rx + lbl_sz.x + gap_x, ry + (rh - box_sizes[i].y) * 0.5),
                        box_sizes[i],
                    );
                    painter.rect(
                        box_rect,
                        wv.corner_radius,
                        wv.weak_bg_fill,
                        wv.bg_stroke,
                        egui::StrokeKind::Inside,
                    );
                    let text_pos = egui::pos2(
                        box_rect.center().x - num_galley.size().x * 0.5,
                        box_rect.center().y - num_galley.size().y * 0.5,
                    );
                    painter.galley(text_pos, Arc::clone(num_galley), wv.text_color());
                }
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
        3,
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
        4,
        keep_lbl.as_ref(),
        &mut settings.autosave.keep_count,
        v_keep,
        1..=100,
    );
    state.chrome_cache.autosave_keep_label = keep_lbl;

    let v_age = u64::from(settings.autosave.max_age_days);
    let age_lbl = state.chrome_cache.autosave_max_age_label.take();
    show_labeled_cached_drag(
        ui,
        &mut state.chrome_cache,
        &mut state.active_drag_slot,
        &mut state.pending_drag_focus_slot,
        has_accesskit,
        focused_id,
        5,
        age_lbl.as_ref(),
        &mut settings.autosave.max_age_days,
        v_age,
        0..=365,
    );
    state.chrome_cache.autosave_max_age_label = age_lbl;

    if let Some(ref chk) = state.chrome_cache.autosave_on_every_change {
        fast_checkbox_a11y(
            ui,
            &mut settings.autosave.on_every_change,
            chk,
            has_accesskit,
        );
    }
    if let Some(ref chk) = state.chrome_cache.autosave_backup_enabled {
        fast_checkbox_a11y(
            ui,
            &mut settings.autosave.backup_enabled,
            chk,
            has_accesskit,
        );
    }

    if let Some(ref info) = state.chrome_cache.autosave_retention_info {
        paint_galley(ui, info);
    }
}

fn show_general_top_fast(
    ui: &mut Ui,
    state: &mut PreferencesDialogState,
    settings: &mut AppSettings,
) {
    let g_undo = state
        .chrome_cache
        .numeric_galley(ui, 0, u64::from(settings.general.undo_levels));
    let g_mem =
        state
            .chrome_cache
            .numeric_galley(ui, 1, u64::from(settings.general.undo_memory_mb));
    let g_rec =
        state
            .chrome_cache
            .numeric_galley(ui, 2, u64::from(settings.general.max_recent_files));
    let top_rows = [
        FastPrefRow::Drag {
            slot: 0,
            label: state.chrome_cache.undo_label.as_ref(),
            num_galley: g_undo,
            target: NumericTarget::U32(&mut settings.general.undo_levels),
            min_f64: 10.0,
            max_f64: 10_000.0,
            enabled: true,
        },
        FastPrefRow::Drag {
            slot: 1,
            label: state.chrome_cache.undo_memory_label.as_ref(),
            num_galley: g_mem,
            target: NumericTarget::U32(&mut settings.general.undo_memory_mb),
            min_f64: 16.0,
            max_f64: 4096.0,
            enabled: true,
        },
        FastPrefRow::Drag {
            slot: 2,
            label: state.chrome_cache.max_recent_label.as_ref(),
            num_galley: g_rec,
            target: NumericTarget::U32(&mut settings.general.max_recent_files),
            min_f64: 1.0,
            max_f64: 64.0,
            enabled: true,
        },
        FastPrefRow::Check {
            label: state.chrome_cache.update_check.as_ref(),
            checked: &mut settings.general.check_for_updates,
            enabled: true,
        },
    ];
    show_fast_pref_rows(
        ui,
        &mut state.active_drag_slot,
        &mut state.pending_drag_focus_slot,
        top_rows,
    );
}

fn show_general_autosave_fast(
    ui: &mut Ui,
    state: &mut PreferencesDialogState,
    settings: &mut AppSettings,
) {
    if let Some(ref heading) = state.chrome_cache.autosave_heading {
        paint_galley(ui, heading);
    }

    let as_en = settings.autosave.enabled;
    let g_int = state
        .chrome_cache
        .numeric_galley(ui, 3, settings.autosave.interval_seconds);
    let g_keep = state
        .chrome_cache
        .numeric_galley(ui, 4, settings.autosave.keep_count as u64);
    let g_age = state
        .chrome_cache
        .numeric_galley(ui, 5, u64::from(settings.autosave.max_age_days));
    let as_rows = [
        FastPrefRow::Check {
            label: state.chrome_cache.autosave_enabled.as_ref(),
            checked: &mut settings.autosave.enabled,
            enabled: true,
        },
        FastPrefRow::Drag {
            slot: 3,
            label: state.chrome_cache.autosave_interval_label.as_ref(),
            num_galley: g_int,
            target: NumericTarget::U64(&mut settings.autosave.interval_seconds),
            min_f64: 10.0,
            max_f64: 3600.0,
            enabled: as_en,
        },
        FastPrefRow::Drag {
            slot: 4,
            label: state.chrome_cache.autosave_keep_label.as_ref(),
            num_galley: g_keep,
            target: NumericTarget::Usize(&mut settings.autosave.keep_count),
            min_f64: 1.0,
            max_f64: 100.0,
            enabled: as_en,
        },
        FastPrefRow::Drag {
            slot: 5,
            label: state.chrome_cache.autosave_max_age_label.as_ref(),
            num_galley: g_age,
            target: NumericTarget::U32(&mut settings.autosave.max_age_days),
            min_f64: 0.0,
            max_f64: 365.0,
            enabled: as_en,
        },
        FastPrefRow::Check {
            label: state.chrome_cache.autosave_on_every_change.as_ref(),
            checked: &mut settings.autosave.on_every_change,
            enabled: as_en,
        },
        FastPrefRow::Check {
            label: state.chrome_cache.autosave_backup_enabled.as_ref(),
            checked: &mut settings.autosave.backup_enabled,
            enabled: as_en,
        },
    ];
    show_fast_pref_rows(
        ui,
        &mut state.active_drag_slot,
        &mut state.pending_drag_focus_slot,
        as_rows,
    );
    if let Some(ref info) = state.chrome_cache.autosave_retention_info {
        paint_galley(ui, info);
    }
}

fn show_general_page_fast(
    ui: &mut Ui,
    state: &mut PreferencesDialogState,
    settings: &mut AppSettings,
) {
    show_general_top_fast(ui, state, settings);
    ui.separator();
    show_general_autosave_fast(ui, state, settings);
}

fn show_general_page_a11y(
    ui: &mut Ui,
    state: &mut PreferencesDialogState,
    settings: &mut AppSettings,
    has_accesskit: bool,
) {
    let focused_id = ui.memory(egui::Memory::focused);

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

    let v_mem = u64::from(settings.general.undo_memory_mb);
    let mem_lbl = state.chrome_cache.undo_memory_label.take();
    show_labeled_cached_drag(
        ui,
        &mut state.chrome_cache,
        &mut state.active_drag_slot,
        &mut state.pending_drag_focus_slot,
        has_accesskit,
        focused_id,
        1,
        mem_lbl.as_ref(),
        &mut settings.general.undo_memory_mb,
        v_mem,
        16..=4096,
    );
    state.chrome_cache.undo_memory_label = mem_lbl;

    let v_recent = u64::from(settings.general.max_recent_files);
    let recent_lbl = state.chrome_cache.max_recent_label.take();
    show_labeled_cached_drag(
        ui,
        &mut state.chrome_cache,
        &mut state.active_drag_slot,
        &mut state.pending_drag_focus_slot,
        has_accesskit,
        focused_id,
        2,
        recent_lbl.as_ref(),
        &mut settings.general.max_recent_files,
        v_recent,
        1..=64,
    );
    state.chrome_cache.max_recent_label = recent_lbl;

    if let Some(ref chk) = state.chrome_cache.update_check {
        fast_checkbox_a11y(
            ui,
            &mut settings.general.check_for_updates,
            chk,
            has_accesskit,
        );
    }

    ui.separator();
    if let Some(ref heading) = state.chrome_cache.autosave_heading {
        paint_galley(ui, heading);
    }
    if let Some(ref chk) = state.chrome_cache.autosave_enabled {
        fast_checkbox_a11y(ui, &mut settings.autosave.enabled, chk, has_accesskit);
    }
    if settings.autosave.enabled {
        show_autosave_fields(ui, state, settings, has_accesskit, focused_id);
    } else {
        ui.add_enabled_ui(false, |ui| {
            show_autosave_fields(ui, state, settings, has_accesskit, focused_id);
        });
    }
}

fn show_general_page(
    ui: &mut Ui,
    state: &mut PreferencesDialogState,
    settings: &mut AppSettings,
    catalog: &Catalog,
    has_accesskit: bool,
) {
    if let Some(ref heading) = state.chrome_cache.general_heading {
        paint_galley(ui, heading);
    }

    if !has_accesskit && state.active_drag_slot.is_none() {
        show_general_page_fast(ui, state, settings);
    } else {
        show_general_page_a11y(ui, state, settings, has_accesskit);
    }

    ui.separator();
    let import_clicked = state
        .chrome_cache
        .import_btn
        .as_ref()
        .is_some_and(|g| fast_button_a11y(ui, g, has_accesskit));
    if import_clicked {
        match import_aegisub_settings_from_path_with_catalog(
            &state.aegisub_config_path,
            settings,
            catalog,
        ) {
            Ok(msg) => state.import_status = Some(msg),
            Err(err) => state.import_status = Some(err),
        }
    }
    if let Some(ref st) = state.import_status {
        ui.label(st);
    }
}

#[allow(clippy::too_many_lines)]
fn show_audio_page(ui: &mut Ui, settings: &mut AppSettings, catalog: &Catalog) {
    ui.heading(catalog.get("prefs-page-audio").unwrap_or("Audio"));
    egui::ScrollArea::vertical()
        .id_salt("prefs_audio_scroll")
        .max_height(390.0)
        .show(ui, |ui| {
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
            ui.horizontal(|ui| {
                let lbl = ui.label(
                    catalog
                        .get("prefs-audio-freq-scale")
                        .unwrap_or("Spectrum frequency scale:"),
                );
                let scales = [
                    (
                        0u8,
                        catalog.get("prefs-audio-freq-linear").unwrap_or("Linear"),
                    ),
                    (
                        1u8,
                        catalog.get("prefs-audio-freq-log").unwrap_or("Logarithmic"),
                    ),
                    (2u8, catalog.get("prefs-audio-freq-mel").unwrap_or("Mel")),
                ];
                let sel_lbl = scales
                    .iter()
                    .find(|(v, _)| *v == settings.audio.spectrum_freq_scale)
                    .map_or(scales[0].1, |(_, l)| *l);
                egui::ComboBox::from_id_salt("prefs_audio_freq_scale")
                    .selected_text(sel_lbl)
                    .show_ui(ui, |ui| {
                        for (val, text) in scales {
                            ui.selectable_value(&mut settings.audio.spectrum_freq_scale, val, text);
                        }
                    })
                    .response
                    .labelled_by(lbl.id);
            });
            ui.horizontal(|ui| {
                let lbl = ui.label(
                    catalog
                        .get("prefs-audio-cutoff")
                        .unwrap_or("Spectrum cutoff (Hz, 0 = full):"),
                );
                ui.add(egui::DragValue::new(&mut settings.audio.spectrum_cutoff).range(0..=24_000))
                    .labelled_by(lbl.id);
            });
            ui.horizontal(|ui| {
                let lbl = ui.label(
                    catalog
                        .get("prefs-audio-quality")
                        .unwrap_or("Spectrum render quality:"),
                );
                let quals = [
                    (
                        0u8,
                        catalog.get("prefs-audio-quality-fast").unwrap_or("Fast"),
                    ),
                    (
                        1u8,
                        catalog
                            .get("prefs-audio-quality-normal")
                            .unwrap_or("Normal"),
                    ),
                    (
                        2u8,
                        catalog.get("prefs-audio-quality-high").unwrap_or("High"),
                    ),
                    (
                        3u8,
                        catalog.get("prefs-audio-quality-ultra").unwrap_or("Ultra"),
                    ),
                ];
                let sel_lbl = quals
                    .iter()
                    .find(|(v, _)| *v == settings.audio.spectrum_quality)
                    .map_or(quals[1].1, |(_, l)| *l);
                egui::ComboBox::from_id_salt("prefs_audio_spectrum_quality")
                    .selected_text(sel_lbl)
                    .show_ui(ui, |ui| {
                        for (val, text) in quals {
                            ui.selectable_value(&mut settings.audio.spectrum_quality, val, text);
                        }
                    })
                    .response
                    .labelled_by(lbl.id);
            });
            ui.checkbox(
                &mut settings.audio.medusa_hotkeys,
                catalog
                    .get("prefs-audio-medusa")
                    .unwrap_or("Enable Medusa numpad hotkeys"),
            );
            ui.checkbox(
                &mut settings.audio.auto_focus,
                catalog
                    .get("prefs-audio-auto-focus")
                    .unwrap_or("Auto-scroll audio view to active line"),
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
            ui.separator();
            ui.strong(
                catalog
                    .get("prefs-timing-heading")
                    .unwrap_or("Timing & Post-Processor Defaults"),
            );
            ui.horizontal(|ui| {
                let lbl = ui.label(
                    catalog
                        .get("prefs-timing-default-dur")
                        .unwrap_or("Default new line duration (ms):"),
                );
                ui.add(
                    egui::DragValue::new(&mut settings.timing.default_duration_ms)
                        .range(100..=60_000),
                )
                .labelled_by(lbl.id);
            });
            ui.checkbox(
                &mut settings.timing.enable_lead_in,
                catalog
                    .get("prefs-timing-enable-lead-in")
                    .unwrap_or("Enable default lead-in"),
            );
            ui.checkbox(
                &mut settings.timing.enable_lead_out,
                catalog
                    .get("prefs-timing-enable-lead-out")
                    .unwrap_or("Enable default lead-out"),
            );
            ui.checkbox(
                &mut settings.timing.enable_adjacent,
                catalog
                    .get("prefs-timing-enable-adjacent")
                    .unwrap_or("Enable adjacent line snapping"),
            );
            ui.horizontal(|ui| {
                let lbl = ui.label(
                    catalog
                        .get("prefs-timing-adj-threshold")
                        .unwrap_or("Adjacent snap threshold (ms):"),
                );
                ui.add(
                    egui::DragValue::new(&mut settings.timing.adjacent_threshold_ms)
                        .range(0..=5_000),
                )
                .labelled_by(lbl.id);
            });
            ui.horizontal(|ui| {
                let lbl = ui.label(
                    catalog
                        .get("prefs-timing-adj-bias")
                        .unwrap_or("Adjacent gap bias:"),
                );
                ui.add(
                    egui::DragValue::new(&mut settings.timing.adjacent_bias)
                        .range(0.0..=1.0)
                        .speed(0.02),
                )
                .labelled_by(lbl.id);
            });
            ui.checkbox(
                &mut settings.timing.enable_keyframe,
                catalog
                    .get("prefs-timing-enable-keyframe")
                    .unwrap_or("Enable keyframe snapping"),
            );
            ui.horizontal(|ui| {
                let lbl = ui.label(
                    catalog
                        .get("prefs-timing-kf-start-before")
                        .unwrap_or("Keyframe start before (ms):"),
                );
                ui.add(
                    egui::DragValue::new(&mut settings.timing.key_start_before).range(0..=1_000),
                )
                .labelled_by(lbl.id);
            });
            ui.horizontal(|ui| {
                let lbl = ui.label(
                    catalog
                        .get("prefs-timing-kf-start-after")
                        .unwrap_or("Keyframe start after (ms):"),
                );
                ui.add(egui::DragValue::new(&mut settings.timing.key_start_after).range(0..=1_000))
                    .labelled_by(lbl.id);
            });
            ui.horizontal(|ui| {
                let lbl = ui.label(
                    catalog
                        .get("prefs-timing-kf-end-before")
                        .unwrap_or("Keyframe end before (ms):"),
                );
                ui.add(egui::DragValue::new(&mut settings.timing.key_end_before).range(0..=1_000))
                    .labelled_by(lbl.id);
            });
            ui.horizontal(|ui| {
                let lbl = ui.label(
                    catalog
                        .get("prefs-timing-kf-end-after")
                        .unwrap_or("Keyframe end after (ms):"),
                );
                ui.add(egui::DragValue::new(&mut settings.timing.key_end_after).range(0..=1_000))
                    .labelled_by(lbl.id);
            });
        });
}

fn show_video_res_check_combo(ui: &mut Ui, settings: &mut AppSettings, catalog: &Catalog) {
    ui.horizontal(|ui| {
        let lbl = ui.label(
            catalog
                .get("prefs-video-check-res")
                .unwrap_or("When script & video resolution differ:"),
        );
        let res_choices = [
            (
                0u8,
                catalog
                    .get("prefs-video-res-never")
                    .unwrap_or("Never check"),
            ),
            (
                1u8,
                catalog
                    .get("prefs-video-res-ask")
                    .unwrap_or("Ask to match or resample"),
            ),
            (
                2u8,
                catalog
                    .get("prefs-video-res-auto")
                    .unwrap_or("Auto-set on blank script, ask otherwise"),
            ),
            (
                3u8,
                catalog
                    .get("prefs-video-res-resample")
                    .unwrap_or("Auto-resample to video resolution"),
            ),
        ];
        let sel_lbl = res_choices
            .iter()
            .find(|(v, _)| *v == settings.video.check_script_res)
            .map_or(res_choices[2].1, |(_, t)| *t);
        egui::ComboBox::from_id_salt("prefs_video_check_res")
            .selected_text(sel_lbl)
            .show_ui(ui, |ui| {
                for (val, text) in res_choices {
                    ui.selectable_value(&mut settings.video.check_script_res, val, text);
                }
            })
            .response
            .labelled_by(lbl.id);
    });
}

fn show_video_page(ui: &mut Ui, settings: &mut AppSettings, catalog: &Catalog) {
    ui.heading(catalog.get("prefs-page-video").unwrap_or("Video"));
    ui.horizontal(|ui| {
        let lbl = ui.label(
            catalog
                .get("prefs-video-fast-jump")
                .unwrap_or("Fast jump step (frames):"),
        );
        ui.add(egui::DragValue::new(&mut settings.video.fast_jump_step).range(1..=1000))
            .labelled_by(lbl.id);
    });
    ui.horizontal(|ui| {
        let lbl = ui.label(
            catalog
                .get("prefs-video-frame-cache")
                .unwrap_or("Video frame cache (MiB):"),
        );
        ui.add(egui::DragValue::new(&mut settings.video.frame_cache_max_mb).range(32..=4096))
            .labelled_by(lbl.id);
    });
    ui.horizontal(|ui| {
        let lbl = ui.label(
            catalog
                .get("prefs-video-default-zoom")
                .unwrap_or("Default video zoom on open:"),
        );
        let fit_lbl = catalog.get("prefs-video-zoom-fit").unwrap_or("Fit to pane");
        let zoom_choices: [(u8, &str); 9] = [
            (8, fit_lbl),
            (0, "12.5%"),
            (1, "25%"),
            (2, "37.5%"),
            (3, "50%"),
            (4, "62.5%"),
            (5, "75%"),
            (6, "87.5%"),
            (7, "100%"),
        ];
        let cur_idx = if settings.video.default_zoom_idx > 8 {
            7
        } else {
            settings.video.default_zoom_idx
        };
        let sel_lbl = zoom_choices
            .iter()
            .find(|(idx, _)| *idx == cur_idx)
            .map_or("100%", |(_, t)| *t);
        egui::ComboBox::from_id_salt("prefs_video_default_zoom")
            .selected_text(sel_lbl)
            .show_ui(ui, |ui| {
                for (idx, text) in zoom_choices {
                    ui.selectable_value(&mut settings.video.default_zoom_idx, idx, text);
                }
            })
            .response
            .labelled_by(lbl.id);
    });
    show_video_res_check_combo(ui, settings, catalog);
    ui.horizontal(|ui| {
        let lbl = ui.label(
            catalog
                .get("prefs-video-index-cache")
                .unwrap_or("Persistent video index cache cap (MiB):"),
        );
        ui.add(egui::DragValue::new(&mut settings.video.index_cache_max_mb).range(128..=32_768))
            .labelled_by(lbl.id);
    });
    ui.checkbox(
        &mut settings.video.idle_preindex_siblings,
        catalog
            .get("prefs-video-preindex-siblings")
            .unwrap_or("Pre-index sibling videos in folder while idle"),
    );
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn show_cached_hh_mm_row(
    ui: &mut Ui,
    cache: &mut ChromeGalleyCache,
    active_slot: &mut Option<usize>,
    pending_focus_slot: &mut Option<usize>,
    has_accesskit: bool,
    focused_id: Option<egui::Id>,
    slot_h: usize,
    slot_m: usize,
    label: &Arc<Galley>,
    colon: &Arc<Galley>,
    minutes: &mut u16,
) -> bool {
    let before = *minutes;
    let mut hh = (before / 60).min(23);
    let mut mm = (before % 60).min(59);

    if *active_slot == Some(slot_h) || *active_slot == Some(slot_m) {
        let edit_slot = (*active_slot).unwrap_or(slot_h);
        let mut keep_native = false;
        ui.horizontal(|ui| {
            let lbl_id = ui.label(Arc::clone(label)).id;
            let rh = ui
                .add(egui::DragValue::new(&mut hh).range(0..=23).speed(0.25))
                .labelled_by(lbl_id);
            ui.label(Arc::clone(colon));
            let rm = ui
                .add(egui::DragValue::new(&mut mm).range(0..=59).speed(0.5))
                .labelled_by(lbl_id);
            if *pending_focus_slot == Some(slot_h) {
                *pending_focus_slot = None;
                rh.request_focus();
                ui.ctx().request_repaint();
            } else if *pending_focus_slot == Some(slot_m) {
                *pending_focus_slot = None;
                rm.request_focus();
                ui.ctx().request_repaint();
            }
            let active_r = if edit_slot == slot_m { &rm } else { &rh };
            let any_focus = rh.has_focus()
                || rm.has_focus()
                || ui.memory(|m| m.has_focus(rh.id) || m.has_focus(rm.id));
            let any_hover = rh.hovered()
                || rm.hovered()
                || ui.rect_contains_pointer(rh.rect)
                || ui.rect_contains_pointer(rm.rect);
            keep_native = any_focus || any_hover || active_r.dragged() || active_r.clicked();
        });
        if !keep_native {
            *active_slot = None;
        }
        *minutes = (hh.min(23) * 60 + mm.min(59)).min(1_439);
        return *minutes != before;
    }

    let gh = cache.numeric_galley_fmt(ui, slot_h, u64::from(hh), true);
    let gm = cache.numeric_galley_fmt(ui, slot_m, u64::from(mm), true);
    let pad = ui.spacing().button_padding;
    let gap = ui.spacing().item_spacing.x;
    let box_w_h = (gh.size().x + pad.x * 2.0).max(28.0);
    let box_w_m = (gm.size().x + pad.x * 2.0).max(28.0);
    let box_h = (gh.size().y.max(gm.size().y) + pad.y * 2.0).max(ui.spacing().interact_size.y);
    let row_w = label.size().x + gap + box_w_h + 2.0 + colon.size().x + 2.0 + box_w_m;
    let row_h = box_h.max(label.size().y);
    let (_, row_rect) = ui.allocate_space(Vec2::new(row_w, row_h));

    let mut x = row_rect.min.x;
    let lbl_pos = egui::pos2(x, row_rect.center().y - label.size().y * 0.5);
    x += label.size().x + gap;
    let h_rect = egui::Rect::from_min_size(
        egui::pos2(x, row_rect.center().y - box_h * 0.5),
        Vec2::new(box_w_h, box_h),
    );
    x += box_w_h + 2.0;
    let colon_pos = egui::pos2(x, row_rect.center().y - colon.size().y * 0.5);
    x += colon.size().x + 2.0;
    let m_rect = egui::Rect::from_min_size(
        egui::pos2(x, row_rect.center().y - box_h * 0.5),
        Vec2::new(box_w_m, box_h),
    );

    let h_id = ui.scope_id().with(("pref_time_box", slot_h));
    let m_id = ui.scope_id().with(("pref_time_box", slot_m));
    let h_resp = ui.interact(h_rect, h_id, Sense::click_and_drag());
    let m_resp = ui.interact(m_rect, m_id, Sense::click_and_drag());
    let enabled = ui.is_enabled();
    h_resp.widget_info(|| egui::WidgetInfo::drag_value(enabled, f64::from(hh)));
    m_resp.widget_info(|| egui::WidgetInfo::drag_value(enabled, f64::from(mm)));

    if has_accesskit {
        let lbl_id = ui.scope_id().with(("pref_time_lbl", slot_h));
        let lbl_r = ui.interact(
            egui::Rect::from_min_size(lbl_pos, label.size()),
            lbl_id,
            Sense::hover(),
        );
        lbl_r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, enabled, label.text()));
    }

    if ui.is_rect_visible(row_rect) {
        let painter = ui.painter();
        painter.galley(lbl_pos, Arc::clone(label), ui.visuals().text_color());
        let hv = ui.style().interact(&h_resp);
        painter.rect(
            h_rect,
            hv.corner_radius,
            hv.weak_bg_fill,
            hv.bg_stroke,
            egui::StrokeKind::Inside,
        );
        painter.galley(
            egui::pos2(
                h_rect.center().x - gh.size().x * 0.5,
                h_rect.center().y - gh.size().y * 0.5,
            ),
            gh,
            hv.text_color(),
        );
        painter.galley(colon_pos, Arc::clone(colon), ui.visuals().text_color());
        let mv = ui.style().interact(&m_resp);
        painter.rect(
            m_rect,
            mv.corner_radius,
            mv.weak_bg_fill,
            mv.bg_stroke,
            egui::StrokeKind::Inside,
        );
        painter.galley(
            egui::pos2(
                m_rect.center().x - gm.size().x * 0.5,
                m_rect.center().y - gm.size().y * 0.5,
            ),
            gm,
            mv.text_color(),
        );
    }

    for (resp, id, slot, val, max_v) in [
        (&h_resp, h_id, slot_h, &mut hh, 23u16),
        (&m_resp, m_id, slot_m, &mut mm, 59u16),
    ] {
        if resp.dragged() || resp.is_pointer_button_down_on() {
            let delta = f64::from(resp.drag_delta().x - resp.drag_delta().y);
            if delta != 0.0 {
                let p = ui
                    .data_mut(|d| d.get_temp::<f64>(id))
                    .unwrap_or(f64::from(*val))
                    + delta;
                ui.data_mut(|d| d.insert_temp::<f64>(id, p));
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                {
                    *val = p.round().clamp(0.0, f64::from(max_v)) as u16;
                }
            }
        } else {
            if resp.drag_stopped() {
                ui.data_mut(|d| d.remove::<f64>(id));
            }
            if resp.clicked() || focused_id == Some(id) {
                *active_slot = Some(slot);
                *pending_focus_slot = Some(slot);
                ui.ctx().request_repaint();
            } else if resp.hovered() {
                *active_slot = Some(slot);
            }
        }
    }

    *minutes = (hh.min(23) * 60 + mm.min(59)).min(1_439);
    *minutes != before
}

fn fast_checkbox_row(ui: &mut Ui, label: &Arc<Galley>, items: &mut [(&mut bool, &Arc<Galley>); 5]) {
    let icon_sz = ui.spacing().icon_width;
    let icon_gap = ui.spacing().icon_spacing;
    let gap = ui.spacing().item_spacing.x;
    let item_h = icon_sz
        .max(label.size().y)
        .max(ui.spacing().interact_size.y);
    let mut total_w = label.size().x + gap;
    for (idx, (_, g)) in items.iter().enumerate() {
        if idx > 0 {
            total_w += gap;
        }
        total_w += icon_sz + icon_gap + g.size().x;
    }
    let (_, row_rect) = ui.allocate_space(Vec2::new(total_w, item_h));
    let mut x = row_rect.min.x;
    let lbl_pos = egui::pos2(x, row_rect.center().y - label.size().y * 0.5);
    if ui.is_rect_visible(row_rect) {
        ui.painter()
            .galley(lbl_pos, Arc::clone(label), ui.visuals().text_color());
    }
    x += label.size().x + gap;

    let enabled = ui.is_enabled();
    for (checked, g) in items.iter_mut() {
        let w = icon_sz + icon_gap + g.size().x;
        let item_rect =
            egui::Rect::from_min_size(egui::pos2(x, row_rect.min.y), Vec2::new(w, item_h));
        x += w + gap;
        let id = ui.scope_id().with(("pref_col_chk", g.text()));
        let resp = ui.interact(item_rect, id, Sense::click());
        resp.widget_info(|| {
            egui::WidgetInfo::selected(egui::Role::CheckBox, enabled, **checked, g.text())
        });
        if resp.clicked() {
            **checked = !**checked;
        }
        if ui.is_rect_visible(item_rect) {
            let v = ui.style().interact(&resp);
            let box_rect = egui::Rect::from_center_size(
                egui::pos2(item_rect.min.x + icon_sz * 0.5, item_rect.center().y),
                Vec2::splat(icon_sz),
            );
            let painter = ui.painter();
            painter.rect(
                box_rect,
                v.corner_radius,
                v.bg_fill,
                v.bg_stroke,
                egui::StrokeKind::Inside,
            );
            if **checked {
                let s = box_rect.shrink(3.0);
                let p1 = egui::pos2(s.left(), s.center().y);
                let p2 = egui::pos2(
                    s.center().x - s.width() * 0.1,
                    s.bottom() - s.height() * 0.15,
                );
                let p3 = egui::pos2(s.right(), s.top() + s.height() * 0.15);
                painter.line_segment([p1, p2], v.fg_stroke);
                painter.line_segment([p2, p3], v.fg_stroke);
            }
            let text_pos = egui::pos2(
                item_rect.min.x + icon_sz + icon_gap,
                item_rect.center().y - g.size().y * 0.5,
            );
            painter.galley(text_pos, Arc::clone(g), v.text_color());
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_cached_tint_row(
    ui: &Ui,
    icon_sz: f32,
    icon_gap: f32,
    chk_rect: egui::Rect,
    chk_resp: &egui::Response,
    label: &Arc<Galley>,
    swatch_rect: egui::Rect,
    swatch_resp: &egui::Response,
    reset_rect: egui::Rect,
    reset_resp: &egui::Response,
    reset_lbl: &Arc<Galley>,
    eff: [u8; 4],
    active: bool,
) {
    let painter = ui.painter();
    let cv = ui.style().interact(chk_resp);
    let box_rect = egui::Rect::from_center_size(
        egui::pos2(chk_rect.min.x + icon_sz * 0.5, chk_rect.center().y),
        Vec2::splat(icon_sz),
    );
    painter.rect(
        box_rect,
        cv.corner_radius,
        cv.bg_fill,
        cv.bg_stroke,
        egui::StrokeKind::Inside,
    );
    if active {
        let s = box_rect.shrink(3.0);
        let p1 = egui::pos2(s.left(), s.center().y);
        let p2 = egui::pos2(
            s.center().x - s.width() * 0.1,
            s.bottom() - s.height() * 0.15,
        );
        let p3 = egui::pos2(s.right(), s.top() + s.height() * 0.15);
        painter.line_segment([p1, p2], cv.fg_stroke);
        painter.line_segment([p2, p3], cv.fg_stroke);
    }
    painter.galley(
        egui::pos2(
            chk_rect.min.x + icon_sz + icon_gap,
            chk_rect.center().y - label.size().y * 0.5,
        ),
        Arc::clone(label),
        cv.text_color(),
    );

    let sv = ui.style().interact(swatch_resp);
    let fill = Color32::from_rgba_unmultiplied(eff[0], eff[1], eff[2], eff[3]);
    painter.rect(
        swatch_rect,
        sv.corner_radius,
        fill,
        sv.bg_stroke,
        egui::StrokeKind::Inside,
    );

    let rv = if active {
        ui.style().interact(reset_resp)
    } else {
        &ui.visuals().widgets.noninteractive
    };
    painter.rect(
        reset_rect,
        rv.corner_radius,
        rv.weak_bg_fill,
        rv.bg_stroke,
        egui::StrokeKind::Inside,
    );
    painter.galley(
        egui::pos2(
            reset_rect.center().x - reset_lbl.size().x * 0.5,
            reset_rect.center().y - reset_lbl.size().y * 0.5,
        ),
        Arc::clone(reset_lbl),
        if active {
            rv.text_color()
        } else {
            ui.visuals().weak_text_color()
        },
    );
}

fn show_cached_tint_row(
    ui: &mut Ui,
    id_salt: &str,
    label: &Arc<Galley>,
    reset_lbl: &Arc<Galley>,
    default_rgba: [u8; 4],
    color_opt: &mut Option<[u8; 4]>,
    catalog: &Catalog,
) {
    let icon_sz = ui.spacing().icon_width;
    let icon_gap = ui.spacing().icon_spacing;
    let gap = ui.spacing().item_spacing.x;
    let pad = ui.spacing().button_padding;
    let swatch_w = 28.0_f32;
    let swatch_h = ui.spacing().interact_size.y.max(18.0);
    let reset_w = reset_lbl.size().x + pad.x * 2.0;
    let row_h = swatch_h.max(label.size().y);
    let total_w = icon_sz + icon_gap + label.size().x + gap + swatch_w + gap + reset_w;

    let (_, row_rect) = ui.allocate_space(Vec2::new(total_w, row_h));
    let mut x = row_rect.min.x;
    let chk_w = icon_sz + icon_gap + label.size().x;
    let chk_rect =
        egui::Rect::from_min_size(egui::pos2(x, row_rect.min.y), Vec2::new(chk_w, row_h));
    x += chk_w + gap;
    let swatch_rect = egui::Rect::from_min_size(
        egui::pos2(x, row_rect.center().y - swatch_h * 0.5),
        Vec2::new(swatch_w, swatch_h),
    );
    x += swatch_w + gap;
    let reset_rect = egui::Rect::from_min_size(
        egui::pos2(x, row_rect.center().y - swatch_h * 0.5),
        Vec2::new(reset_w, swatch_h),
    );

    let chk_id = ui.scope_id().with(("pref_tint_chk", id_salt));
    let chk_resp = ui.interact(chk_rect, chk_id, Sense::click());
    let mut active = color_opt.is_some();
    chk_resp.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::CheckBox, ui.is_enabled(), active, label.text())
    });
    if chk_resp.clicked() {
        active = !active;
        *color_opt = if active { Some(default_rgba) } else { None };
    }

    let swatch_id = ui.scope_id().with(("pref_tint_swatch", id_salt));
    let swatch_resp = ui.interact(swatch_rect, swatch_id, Sense::click());
    let reset_id = ui.scope_id().with(("pref_tint_reset", id_salt));
    let reset_resp = ui.interact(
        reset_rect,
        reset_id,
        if active {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    reset_resp
        .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, active, reset_lbl.text()));
    if active && reset_resp.clicked() {
        *color_opt = None;
        active = false;
    }

    let eff = color_opt.unwrap_or(default_rgba);
    if ui.is_rect_visible(row_rect) {
        paint_cached_tint_row(
            ui,
            icon_sz,
            icon_gap,
            chk_rect,
            &chk_resp,
            label,
            swatch_rect,
            &swatch_resp,
            reset_rect,
            &reset_resp,
            reset_lbl,
            eff,
            active,
        );
    }

    let popup_id = ui.make_persistent_id(("prefs_tint_popup", id_salt));
    if swatch_resp.clicked() {
        Popup::toggle_id(ui.ctx(), popup_id);
    }
    if Popup::is_id_open(ui.ctx(), popup_id) {
        Popup::menu(&swatch_resp)
            .id(popup_id)
            .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
            .show(|ui| {
                let mut cur = color_opt.unwrap_or(default_rgba);
                let mut srgb = [cur[0], cur[1], cur[2]];
                if exact_color_edit_button_srgb_localized(ui, id_salt, &mut srgb, catalog).changed()
                {
                    cur[0] = srgb[0];
                    cur[1] = srgb[1];
                    cur[2] = srgb[2];
                    *color_opt = Some(cur);
                }
            });
    }
}

#[allow(clippy::too_many_lines)]
fn show_interface_page(
    ui: &mut Ui,
    state: &mut PreferencesDialogState,
    settings: &mut AppSettings,
    theme_ctl: &mut ThemeController,
    catalog: &Catalog,
) {
    let has_accesskit = ui.ctx().has_accesskit_node(egui::accesskit_root_id());
    let focused_id = ui.memory(egui::Memory::focused);
    let iface_cache = state
        .chrome_cache
        .interface
        .take()
        .unwrap_or_else(|| InterfaceGalleyCache::build(ui, catalog));

    paint_galley(ui, &iface_cache.heading);
    let mut theme_changed = false;

    let mut follow_sys = settings.appearance.theme_mode == ThemeMode::System;
    let prev_follow = follow_sys;
    fast_checkbox(ui, &mut follow_sys, &iface_cache.follow_system);
    if follow_sys != prev_follow {
        if follow_sys {
            settings.appearance.theme_mode = ThemeMode::System;
        } else {
            let sys_dark = state
                .system_is_dark
                .unwrap_or_else(|| ui.visuals().dark_mode);
            settings.appearance.theme_mode = if sys_dark {
                ThemeMode::Dark
            } else {
                ThemeMode::Light
            };
        }
        theme_changed = true;
    }

    let prev_sched = settings.appearance.eye_comfort_schedule_enabled;
    fast_checkbox(
        ui,
        &mut settings.appearance.eye_comfort_schedule_enabled,
        &iface_cache.eye_schedule,
    );
    if settings.appearance.eye_comfort_schedule_enabled != prev_sched {
        theme_changed = true;
    }

    if settings.appearance.eye_comfort_schedule_enabled {
        if show_cached_hh_mm_row(
            ui,
            &mut state.chrome_cache,
            &mut state.active_drag_slot,
            &mut state.pending_drag_focus_slot,
            has_accesskit,
            focused_id,
            6,
            7,
            &iface_cache.eye_from,
            &iface_cache.colon,
            &mut settings.appearance.eye_comfort_from_min,
        ) {
            theme_changed = true;
        }
        if show_cached_hh_mm_row(
            ui,
            &mut state.chrome_cache,
            &mut state.active_drag_slot,
            &mut state.pending_drag_focus_slot,
            has_accesskit,
            focused_id,
            8,
            9,
            &iface_cache.eye_to,
            &iface_cache.colon,
            &mut settings.appearance.eye_comfort_to_min,
        ) {
            theme_changed = true;
        }
    }

    if theme_changed {
        apply_live_theme(state, ui, settings, theme_ctl);
    }

    fast_checkbox(
        ui,
        &mut settings.appearance.show_performance_overlay,
        &iface_cache.perf_overlay,
    );

    show_interface_grid_section(
        ui,
        state,
        &iface_cache,
        settings,
        catalog,
        has_accesskit,
        focused_id,
    );

    state.chrome_cache.interface = Some(iface_cache);
}

fn show_interface_grid_section(
    ui: &mut Ui,
    state: &mut PreferencesDialogState,
    cache: &InterfaceGalleyCache,
    settings: &mut AppSettings,
    catalog: &Catalog,
    has_accesskit: bool,
    focused_id: Option<egui::Id>,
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

    let mut col_items = [
        (&mut settings.interface.show_col_layer, &cache.col_checks[0]),
        (&mut settings.interface.show_col_actor, &cache.col_checks[1]),
        (
            &mut settings.interface.show_col_effect,
            &cache.col_checks[2],
        ),
        (
            &mut settings.interface.show_col_margins,
            &cache.col_checks[3],
        ),
        (&mut settings.interface.show_col_cps, &cache.col_checks[4]),
    ];
    fast_checkbox_row(ui, &cache.columns_lbl, &mut col_items);

    show_cached_tint_row(
        ui,
        "grid_hdr",
        &cache.header_tint_lbl,
        &cache.reset_btn,
        [165, 207, 231, 255],
        &mut settings.interface.grid_header_color,
        catalog,
    );
    show_cached_tint_row(
        ui,
        "grid_linenum",
        &cache.linenum_tint_lbl,
        &cache.reset_btn,
        [196, 236, 201, 255],
        &mut settings.interface.grid_line_num_color,
        catalog,
    );

    show_interface_grid_fonts(ui, state, cache, settings, has_accesskit, focused_id);
}

fn show_interface_grid_fonts(
    ui: &mut Ui,
    state: &mut PreferencesDialogState,
    cache: &InterfaceGalleyCache,
    settings: &mut AppSettings,
    has_accesskit: bool,
    focused_id: Option<egui::Id>,
) {
    let v_grid_pt = u64::from(settings.appearance.grid_font_size);
    show_labeled_cached_drag(
        ui,
        &mut state.chrome_cache,
        &mut state.active_drag_slot,
        &mut state.pending_drag_focus_slot,
        has_accesskit,
        focused_id,
        10,
        Some(&cache.grid_font_lbl),
        &mut settings.appearance.grid_font_size,
        v_grid_pt,
        7..=24,
    );
    let v_edit_pt = u64::from(settings.appearance.edit_box_font_size);
    show_labeled_cached_drag(
        ui,
        &mut state.chrome_cache,
        &mut state.active_drag_slot,
        &mut state.pending_drag_focus_slot,
        has_accesskit,
        focused_id,
        11,
        Some(&cache.editbox_font_lbl),
        &mut settings.appearance.edit_box_font_size,
        v_edit_pt,
        8..=28,
    );
}

/// Language choices of the Spelling page: persisted code, FTL key, and EN fallback.
const SPELL_LANGUAGES: [(&str, &str, &str); 3] = [
    (
        "auto",
        "prefs-spell-lang-auto",
        "Automatic (Vietnamese / English)",
    ),
    ("vi", "prefs-spell-lang-vi", "Vietnamese"),
    ("en", "prefs-spell-lang-en", "English"),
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
    ui.horizontal(|ui| {
        let lbl = ui.label(
            catalog
                .get("prefs-spell-dict-dir")
                .unwrap_or("Custom Hunspell dictionary folder (.aff/.dic):"),
        );
        let mut buf = settings.spellcheck.dict_dir.clone().unwrap_or_default();
        let resp = ui
            .add(egui::TextEdit::singleline(&mut buf).desired_width(220.0))
            .labelled_by(lbl.id);
        if resp.changed() {
            let trimmed = buf.trim();
            settings.spellcheck.dict_dir = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        }
        let clear_lbl = catalog.get("btn-clear").unwrap_or("Clear");
        if ui
            .add_enabled(
                settings.spellcheck.dict_dir.is_some(),
                egui::Button::new(clear_lbl),
            )
            .clicked()
        {
            settings.spellcheck.dict_dir = None;
        }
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

#[allow(clippy::too_many_lines)]
fn show_advanced_page(
    ui: &mut Ui,
    state: &mut PreferencesDialogState,
    settings: &mut AppSettings,
    catalog: &Catalog,
) {
    ui.heading(catalog.get("prefs-page-advanced").unwrap_or("Advanced"));
    egui::ScrollArea::vertical()
        .id_salt("prefs_advanced_scroll")
        .max_height(390.0)
        .show(ui, |ui| {
            ui.strong(
                catalog
                    .get("prefs-adv-auto-heading")
                    .unwrap_or("Automation 4 (.lua)"),
            );
            ui.checkbox(
                &mut settings.automation.safe_sandbox,
                catalog
                    .get("prefs-adv-safe-sandbox")
                    .unwrap_or("Safe Lua sandbox (block os.execute, raw io, external include)"),
            );
            ui.horizontal(|ui| {
                let lbl = ui.label(
                    catalog
                        .get("prefs-adv-trace-level")
                        .unwrap_or("Automation log trace level:"),
                );
                let trace_levels = [
                    (0u8, catalog.get("prefs-adv-trace-0").unwrap_or("0 - Fatal")),
                    (1u8, catalog.get("prefs-adv-trace-1").unwrap_or("1 - Error")),
                    (
                        2u8,
                        catalog.get("prefs-adv-trace-2").unwrap_or("2 - Warning"),
                    ),
                    (3u8, catalog.get("prefs-adv-trace-3").unwrap_or("3 - Info")),
                    (4u8, catalog.get("prefs-adv-trace-4").unwrap_or("4 - Debug")),
                    (5u8, catalog.get("prefs-adv-trace-5").unwrap_or("5 - Trace")),
                ];
                let sel_lbl = trace_levels
                    .iter()
                    .find(|(v, _)| *v == settings.automation.trace_level)
                    .map_or(trace_levels[3].1, |(_, l)| *l);
                egui::ComboBox::from_id_salt("prefs_adv_trace_level")
                    .selected_text(sel_lbl)
                    .show_ui(ui, |ui| {
                        for (val, text) in trace_levels {
                            ui.selectable_value(&mut settings.automation.trace_level, val, text);
                        }
                    })
                    .response
                    .labelled_by(lbl.id);
            });
            ui.label(
                catalog
                    .get("prefs-adv-autoload-dirs")
                    .unwrap_or("Extra .lua autoload folders:"),
            );
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut state.new_autoload_dir)
                        .hint_text(
                            catalog
                                .get("prefs-adv-autoload-hint")
                                .unwrap_or("Folder path..."),
                        )
                        .desired_width(240.0),
                );
                let add_lbl = catalog.get("btn-add").unwrap_or("Add");
                let trimmed = state.new_autoload_dir.trim();
                if ui
                    .add_enabled(!trimmed.is_empty(), egui::Button::new(add_lbl))
                    .clicked()
                {
                    let dir_str = trimmed.to_owned();
                    if !settings.automation.autoload_dirs.contains(&dir_str) {
                        settings.automation.autoload_dirs.push(dir_str);
                    }
                    state.new_autoload_dir.clear();
                }
            });
            let remove_lbl = catalog
                .get("prefs-spell-user-dict-remove")
                .unwrap_or("Remove");
            let mut remove_dir_idx = None;
            for (idx, dir) in settings.automation.autoload_dirs.iter().enumerate() {
                ui.horizontal(|ui| {
                    ui.label(dir);
                    if ui.small_button(remove_lbl).clicked() {
                        remove_dir_idx = Some(idx);
                    }
                });
            }
            if let Some(idx) = remove_dir_idx {
                settings.automation.autoload_dirs.remove(idx);
            }

            ui.separator();
            ui.strong(
                catalog
                    .get("prefs-adv-paths-heading")
                    .unwrap_or("Storage Directories"),
            );
            for (salt, key, fb, field) in [
                (
                    "autosave_dir",
                    "prefs-adv-autosave-dir",
                    "Autosave folder:",
                    &mut settings.paths.autosave_dir,
                ),
                (
                    "autobackup_dir",
                    "prefs-adv-autobackup-dir",
                    "Autobackup folder:",
                    &mut settings.paths.autobackup_dir,
                ),
                (
                    "styles_dir",
                    "prefs-adv-styles-dir",
                    "Styles catalog folder:",
                    &mut settings.paths.styles_catalog_dir,
                ),
            ] {
                ui.horizontal(|ui| {
                    let lbl = ui.label(catalog.get(key).unwrap_or(fb));
                    ui.add(
                        egui::TextEdit::singleline(field)
                            .id_salt(salt)
                            .desired_width(240.0),
                    )
                    .labelled_by(lbl.id);
                });
            }
            if ui
                .button(
                    catalog
                        .get("prefs-adv-reset-paths")
                        .unwrap_or("Reset Paths"),
                )
                .clicked()
            {
                settings.paths = PathsPrefs::default();
            }

            ui.separator();
            ui.strong(
                catalog
                    .get("prefs-adv-engine-heading")
                    .unwrap_or("Engine, Memory & Diagnostics"),
            );
            ui.horizontal(|ui| {
                let lbl = ui.label(
                    catalog
                        .get("prefs-adv-audio-ram")
                        .unwrap_or("Audio cache RAM (MiB):"),
                );
                ui.add(egui::DragValue::new(&mut settings.audio.cache_ram_mb).range(32..=4096))
                    .labelled_by(lbl.id);
            });
            ui.checkbox(
                &mut settings.advanced.hardware_decode,
                catalog
                    .get("prefs-adv-hw-decode")
                    .unwrap_or("Enable hardware video decoding (D3D11VA / DXVA2)"),
            );
            ui.horizontal(|ui| {
                let lbl = ui.label(
                    catalog
                        .get("prefs-adv-worker-threads")
                        .unwrap_or("Worker threads (0 = Auto):"),
                );
                ui.add(egui::DragValue::new(&mut settings.advanced.worker_threads).range(0..=64))
                    .labelled_by(lbl.id);
            });
            ui.horizontal(|ui| {
                let lbl = ui.label(
                    catalog
                        .get("prefs-adv-log-max")
                        .unwrap_or("Max retained event log entries:"),
                );
                ui.add(
                    egui::DragValue::new(&mut settings.advanced.log_max_entries)
                        .range(500..=100_000),
                )
                .labelled_by(lbl.id);
            });
        });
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
            system_is_dark: Some(false),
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

        // Switch to Interface / Colours and toggle Follow Windows System theme (system_is_dark = Some(false) -> ThemeSpec::Light),
        // then hit Cancel -> ThemeSpec::Dark must restore.
        state.borrow_mut().active_page = PrefsPage::InterfaceColours;
        harness.run();
        harness
            .get_by_label("Follow Windows System theme (Light / Dark)")
            .click();
        harness.run();
        assert_eq!(settings.borrow().appearance.theme_mode, ThemeMode::System);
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

    #[test]
    fn preferences_apply_snapshots_without_closing_and_reset_page_is_scoped() {
        use egui_kittest::kittest::Queryable;
        use std::cell::RefCell;
        use std::rc::Rc;

        let settings = Rc::new(RefCell::new(AppSettings::default()));
        let cmds = Rc::new(RefCell::new(CommandRegistry::new_default()));
        let state = Rc::new(RefCell::new(PreferencesDialogState {
            active_page: PrefsPage::Video,
            system_is_dark: Some(true),
            now_minutes: Some(21 * 60),
            ..Default::default()
        }));
        let theme = Rc::new(RefCell::new(ThemeController::new(
            ThemeSpec::Light,
            FontConfig::default(),
        )));
        let last_action = Rc::new(RefCell::new(PrefsDialogAction::None));
        let cat = Catalog::for_locale(Locale::En);
        let fonts = ui_theme::build_font_definitions(&FontConfig::default());

        let s_ui = Rc::clone(&settings);
        let c_ui = Rc::clone(&cmds);
        let dlg_ui = Rc::clone(&state);
        let t_ui = Rc::clone(&theme);
        let act_ui = Rc::clone(&last_action);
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
                let act = show_preferences_dialog(ui, &mut st, &mut s, &mut t, &mut c, &cat);
                if act != PrefsDialogAction::None {
                    *act_ui.borrow_mut() = act;
                }
            });
        harness.run();

        // Edit both Video and General pages, then hit Apply.
        settings.borrow_mut().video.fast_jump_step = 77;
        settings.borrow_mut().general.undo_levels = 999;
        harness.get_by_label("Apply").click();
        harness.run();
        assert_eq!(*last_action.borrow(), PrefsDialogAction::Apply);

        // Edit Video again, then click Reset Page while on Video -> resets Video ONLY, preserving General.
        settings.borrow_mut().video.fast_jump_step = 333;
        harness.get_by_label("Reset Page").click();
        harness.run();
        assert_eq!(settings.borrow().video.fast_jump_step, 10);
        assert_eq!(settings.borrow().general.undo_levels, 999);

        // Now Cancel reverts back to the post-Apply snapshot (fast_jump_step = 77, undo_levels = 999).
        harness.get_by_label("Cancel").click();
        harness.run();
        assert_eq!(*last_action.borrow(), PrefsDialogAction::Cancel);
        assert_eq!(settings.borrow().video.fast_jump_step, 77);
        assert_eq!(settings.borrow().general.undo_levels, 999);
    }

    #[test]
    fn preferences_interface_eye_comfort_schedule_and_columns_render_without_duplicates() {
        use egui_kittest::kittest::Queryable;
        use std::cell::RefCell;
        use std::rc::Rc;

        let mut init = AppSettings::default();
        init.appearance.eye_comfort_schedule_enabled = false;
        let settings = Rc::new(RefCell::new(init));
        let cmds = Rc::new(RefCell::new(CommandRegistry::new_default()));
        // Set clock to 21:30 (inside 20:00..06:00 Eye Comfort schedule).
        let state = Rc::new(RefCell::new(PreferencesDialogState {
            active_page: PrefsPage::InterfaceColours,
            system_is_dark: Some(false),
            now_minutes: Some(21 * 60 + 30),
            ..Default::default()
        }));
        let theme = Rc::new(RefCell::new(ThemeController::new(
            ThemeSpec::Light,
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

        // Top-menu duplicates removed from Interface & Spelling & Video & General.
        assert!(harness.query_by_label("Eye Comfort strength").is_none());
        assert!(harness.query_by_label("Aqua Splash").is_none());
        assert!(harness.query_by_label("Layer").is_some());
        harness
            .get_by_label("Schedule Eye Comfort automatically")
            .click();
        harness.run();
        assert!(theme.borrow().spec().is_eye_comfort());

        // Toggle Layer column off via Preferences -> Interface.
        harness.get_by_label("Layer").click();
        harness.run();
        assert!(!settings.borrow().interface.show_col_layer);
    }

    #[test]
    fn batched_non_accesskit_general_shape_parity() {
        use egui::epaint::{ClippedShape, Shape};
        use egui::{Pos2, RawInput, Rect, Vec2};

        fn collect_shapes(shapes: &[ClippedShape], out: &mut Vec<String>) {
            fn push(s: &Shape, out: &mut Vec<String>) {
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
                    Shape::LineSegment { points, stroke } => {
                        out.push(format!("line:{points:?}:{stroke:?}"));
                    }
                    Shape::Vec(v) => {
                        for child in v {
                            push(child, out);
                        }
                    }
                    other => out.push(format!("other:{other:?}")),
                }
            }
            for cs in shapes {
                push(&cs.shape, out);
            }
        }

        let cat = Catalog::for_locale(Locale::En);
        let raw = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(720.0, 520.0))),
            ..Default::default()
        };

        let ctx_fast = egui::Context::default();
        ctx_fast.set_fonts(ui_theme::build_font_definitions(&FontConfig::default()));
        let mut fast_dlg = PreferencesDialogState::default();
        let mut fast_cfg = AppSettings::default();

        let ctx_a11y = egui::Context::default();
        ctx_a11y.set_fonts(ui_theme::build_font_definitions(&FontConfig::default()));
        let mut a11y_dlg = PreferencesDialogState::default();
        let mut a11y_cfg = AppSettings::default();

        let mut out_fast = ctx_fast.run_ui(raw.clone(), |ui| {
            fast_dlg.chrome_cache.sync(ui, &cat);
            show_general_page(ui, &mut fast_dlg, &mut fast_cfg, &cat, false);
        });
        out_fast.textures_delta.clear();
        let mut out_a11y = ctx_a11y.run_ui(raw, |ui| {
            a11y_dlg.chrome_cache.sync(ui, &cat);
            show_general_page(ui, &mut a11y_dlg, &mut a11y_cfg, &cat, true);
        });
        out_a11y.textures_delta.clear();

        let mut fast_shapes = Vec::new();
        let mut a11y_shapes = Vec::new();
        collect_shapes(&out_fast.shapes, &mut fast_shapes);
        collect_shapes(&out_a11y.shapes, &mut a11y_shapes);
        assert_eq!(
            fast_shapes, a11y_shapes,
            "batched non-AccessKit General page shapes diverged from per-widget path"
        );
    }

    #[test]
    fn batched_non_accesskit_interactions_work() {
        use egui::epaint::{ClippedShape, Shape};
        use egui::{Event, Modifiers, PointerButton, Pos2, RawInput, Rect, Vec2};

        fn find_text_rect(shapes: &[ClippedShape], needle: &str) -> Option<Rect> {
            fn walk(s: &Shape, needle: &str) -> Option<Rect> {
                match s {
                    Shape::Text(t) if t.galley.text() == needle => {
                        Some(Rect::from_min_size(t.pos, t.galley.size()))
                    }
                    Shape::Vec(v) => v.iter().find_map(|c| walk(c, needle)),
                    _ => None,
                }
            }
            shapes.iter().find_map(|cs| walk(&cs.shape, needle))
        }

        let cat = Catalog::for_locale(Locale::En);
        let raw = |events: Vec<Event>| RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(720.0, 520.0))),
            events,
            ..Default::default()
        };
        let click_at = |p: Pos2| {
            vec![
                Event::PointerMoved(p),
                Event::PointerButton {
                    pos: p,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
                Event::PointerButton {
                    pos: p,
                    button: PointerButton::Primary,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                },
            ]
        };

        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(&FontConfig::default()));
        let mut state = PreferencesDialogState::default();
        let mut settings = AppSettings::default();
        let mut theme_ctl = ThemeController::new(ThemeSpec::Dark, FontConfig::default());
        let mut cmds = CommandRegistry::new_default();

        let mut step_frame = |state: &mut PreferencesDialogState,
                              settings: &mut AppSettings,
                              events: Vec<Event>|
         -> (PrefsDialogAction, Vec<ClippedShape>) {
            let mut act = PrefsDialogAction::None;
            let mut out = ctx.run_ui(raw(events), |ui| {
                act = show_preferences_dialog(ui, state, settings, &mut theme_ctl, &mut cmds, &cat);
            });
            out.textures_delta.clear();
            (act, out.shapes)
        };

        let (_, shapes1) = step_frame(&mut state, &mut settings, Vec::new());
        let check_pos = find_text_rect(&shapes1, "Opt-in update check")
            .expect("checkbox text")
            .center();
        let undo_str = settings.general.undo_levels.to_string();
        let undo_box_pos = find_text_rect(&shapes1, &undo_str)
            .expect("undo numeric text")
            .center();
        let sidebar_audio_pos = find_text_rect(&shapes1, "Audio")
            .expect("Audio sidebar item")
            .center();
        let apply_pos = find_text_rect(&shapes1, "Apply")
            .expect("Apply footer button")
            .center();

        let prev_chk = settings.general.check_for_updates;
        step_frame(&mut state, &mut settings, click_at(check_pos));
        assert_ne!(settings.general.check_for_updates, prev_chk);
        assert!(state.active_drag_slot.is_none());

        step_frame(
            &mut state,
            &mut settings,
            vec![Event::PointerMoved(undo_box_pos)],
        );
        assert_eq!(state.active_drag_slot, Some(0));

        step_frame(
            &mut state,
            &mut settings,
            vec![Event::PointerMoved(apply_pos)],
        );
        assert!(state.active_drag_slot.is_none());

        let (apply_act, _) = step_frame(&mut state, &mut settings, click_at(apply_pos));
        assert_eq!(apply_act, PrefsDialogAction::Apply);

        step_frame(&mut state, &mut settings, click_at(sidebar_audio_pos));
        assert_eq!(state.active_page, PrefsPage::Audio);
    }
}
