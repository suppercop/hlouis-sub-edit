//! Full 6-page responsive Aegisub-style Preferences dialog bound to
//! [`settings::AppSettings`] and [`aegisub_config`], featuring smart Aegisub conflict scanning
//! (`config.json` + sibling `hotkey.json`) and live theme / Eye Comfort preview.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

mod conflict;
pub mod hotkeys_editor;
mod pages;

use aegisub_config::import_config_json;
use commands::CommandRegistry;
use egui::{Color32, Galley, Popup, PopupCloseBehavior, Sense, TextStyle, Ui, Vec2};
use i18n_catalog::{Catalog, Locale};
use settings::{
    AppSettings, AppearancePrefs, AudioPrefs, AutomationPrefs, AutosavePrefs, GeneralPrefs,
    LinkedFilesMode, MAX_AUTOSAVE_AGE_DAYS, MAX_AUTOSAVE_INTERVAL_SECS, MAX_AUTOSAVE_KEEP,
    MAX_RECENT_FILES, MIN_AUTOSAVE_INTERVAL_SECS, MIN_AUTOSAVE_KEEP, MIN_RECENT_FILES, PathsPrefs,
    SpellcheckPrefs, TimingPrefs, VideoPrefs,
};
use std::fs;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use ui_theme::{
    GalleyEpoch, ThemeController, resolve_theme_spec, rgba, show_exact_color_picker_srgb_contents,
    snap_px, snap_rect_px,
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
pub(crate) struct ChromeGalleyCache {
    epoch: GalleyEpoch,
    last_pass: u64,
    generation: u64,
    modal_settled: bool,
    sidebar_settled_page: Option<PrefsPage>,
    /// Page whose content was taller than the body on the last frame: only that page is
    /// wrapped in a `ScrollArea` (its per-frame state costs allocations short pages skip).
    body_scroll_page: Option<PrefsPage>,
    /// Set once the user resizes the dialog by its edge or corner: from then on the page body
    /// keeps the height the user chose and scrolls, instead of the dialog growing to the page.
    user_sized: bool,
    locale: Option<Locale>,
    font_sizes: (u32, u32, u32),
    sidebar: Option<[Arc<Galley>; 6]>,
    general_heading: Option<Arc<Galley>>,
    undo_label: Option<Arc<Galley>>,
    /// W22 D17: hover hint of the undo row, rebuilt only when the value or locale changes.
    undo_hint: String,
    undo_hint_key: Option<(u32, Locale)>,
    undo_memory_label: Option<Arc<Galley>>,
    max_recent_label: Option<Arc<Galley>>,
    autoload_linked_label: Option<Arc<Galley>>,
    linked_galleys: Option<[Arc<Galley>; 3]>,
    update_check: Option<Arc<Galley>>,
    save_ui_state: Option<Arc<Galley>>,
    autosave_heading: Option<Arc<Galley>>,
    autosave_enabled: Option<Arc<Galley>>,
    autosave_interval_label: Option<Arc<Galley>>,
    autosave_keep_label: Option<Arc<Galley>>,
    autosave_max_age_label: Option<Arc<Galley>>,
    autosave_on_every_change: Option<Arc<Galley>>,
    autosave_backup_enabled: Option<Arc<Galley>>,
    import_btn: Option<Arc<Galley>>,
    reset_page_btn: Option<Arc<Galley>>,
    ok_btn: Option<Arc<Galley>>,
    apply_btn: Option<Arc<Galley>>,
    cancel_btn: Option<Arc<Galley>>,
    help_btn: Option<Arc<Galley>>,
    /// Cached numeric display galleys across zero-alloc cached slots:
    /// - 0..=5 General: `[undo_levels, undo_memory_mb, max_recent_files, interval_s, keep_count, max_age_days]`
    /// - 6..=9 Interface HH:MM: `[from_h, from_m, to_h, to_m]` (2-digit zero-padded)
    /// - 10..=14 Interface typography/edit: `[grid_font_size, edit_box_font_size, max_chars_per_line, cps_warn_threshold, cps_error_threshold]`
    num_galleys: [Option<(u64, Arc<Galley>)>; 15],
    /// Lazily populated galleys for the `Interface` page (`None` until visited).
    pub(crate) interface: Option<pages::InterfaceGalleyCache>,
    /// Reusable scratch buffer batching cyber cards, wells, and controls into one `painter.extend`.
    pub(crate) shapes_buf: Vec<egui::Shape>,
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
        let strong_font = egui::FontId::new(body_font.size, egui::FontFamily::Proportional);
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

        let linked_static: [&str; 3] = [
            pages::localized_fallback(catalog, "prefs-gen-linked-ask", "Ask", "Hỏi"),
            pages::localized_fallback(catalog, "prefs-gen-linked-always", "Always", "Luôn tải"),
            pages::localized_fallback(catalog, "prefs-gen-linked-never", "Never", "Không tải"),
        ];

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
                &strong_font,
            ));
            self.undo_label = Some(layout(
                catalog
                    .get("prefs-undo-levels")
                    .unwrap_or("Minimum undo steps:"),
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
            self.autoload_linked_label = Some(layout(
                catalog
                    .get("prefs-gen-autoload-linked")
                    .unwrap_or("Autoload linked files:"),
                &body_font,
            ));
            self.linked_galleys = Some([
                layout(linked_static[0], &button_font),
                layout(linked_static[1], &button_font),
                layout(linked_static[2], &button_font),
            ]);
            self.update_check = Some(layout(
                catalog
                    .get("prefs-update-check")
                    .unwrap_or("Opt-in update check"),
                &body_font,
            ));
            self.save_ui_state = Some(layout(
                catalog
                    .get("prefs-gen-save-ui-state")
                    .unwrap_or("Save UI state in subtitle script"),
                &body_font,
            ));
            self.autosave_heading = Some(layout(
                catalog
                    .get("prefs-autosave-heading")
                    .unwrap_or("Recovery & Backup"),
                &strong_font,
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
            self.help_btn = Some(layout(
                catalog.get("btn-help").unwrap_or("Help"),
                &button_font,
            ));
        });
        self.num_galleys = Default::default();
        self.interface = None;
        self.modal_settled = false;
        self.sidebar_settled_page = None;
        self.generation = epoch_gen;
        self.locale = Some(loc);
        self.font_sizes = sizes;
    }

    #[inline]
    pub(crate) fn numeric_galley_in_slots(
        num_galleys: &mut [Option<(u64, Arc<Galley>)>; 15],
        ui: &Ui,
        slot: usize,
        value: u64,
        two_digit: bool,
    ) -> Arc<Galley> {
        if let Some((cached_val, ref g)) = num_galleys[slot]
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
        num_galleys[slot] = Some((value, Arc::clone(&g)));
        g
    }

    /// Returns a cached numeric galley for `slot`, re-shaping only when `value` changes.
    pub(crate) fn numeric_galley_fmt(
        &mut self,
        ui: &Ui,
        slot: usize,
        value: u64,
        two_digit: bool,
    ) -> Arc<Galley> {
        Self::numeric_galley_in_slots(&mut self.num_galleys, ui, slot, value, two_digit)
    }

    /// Returns a cached numeric galley for `slot`, re-shaping only when `value` changes.
    #[inline]
    pub(crate) fn numeric_galley(&mut self, ui: &Ui, slot: usize, value: u64) -> Arc<Galley> {
        self.numeric_galley_fmt(ui, slot, value, false)
    }
}

/// Preferred minimum in logical points, clamped to the app viewport by the modal.
pub const PREFERENCES_MIN_SIZE: Vec2 = Vec2::new(620.0, 380.0);

/// Valid range for `AdvancedPrefs::log_max_entries` (mirrors `settings::AppSettings::validate_and_clamp`).
pub const LOG_MAX_ENTRIES_RANGE: std::ops::RangeInclusive<usize> = 100..=500_000;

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
    /// Pending Aegisub `config.json` + `hotkey.json` conflict payload when the conflict modal is open.
    pub pending_aegisub_import: Option<conflict::PendingAegisubImport>,
    /// Live Win32 owner `HWND` (`0` if unparented) passed to native file/folder pickers (`Opus #20`).
    pub owner_hwnd: isize,
    /// Host-provided parented folder picker callback `(owner_hwnd, title) -> Option<PathBuf>` (`Opus #20`).
    pub folder_picker_provider: Option<fn(isize, &str) -> Option<PathBuf>>,
    /// Test hook overriding native folder-picker dialogs (`None` delegates to `folder_picker_provider`).
    #[doc(hidden)]
    pub folder_picker_override: Option<fn(&str) -> Option<PathBuf>>,
    pub(crate) new_autoload_dir: String,
    pub(crate) dict_word_input: String,
    /// Raw text for the custom Hunspell folder, including spaces between keystrokes.
    dict_dir_draft: Option<String>,
    pub(crate) active_drag_slot: Option<usize>,
    pub(crate) pending_drag_focus_slot: Option<usize>,
    pub(crate) chrome_cache: ChromeGalleyCache,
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
            pending_aegisub_import: None,
            owner_hwnd: 0,
            folder_picker_provider: None,
            folder_picker_override: None,
            new_autoload_dir: String::new(),
            dict_word_input: String::new(),
            dict_dir_draft: None,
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
            self.pending_aegisub_import = None;
            self.new_autoload_dir.clear();
            self.dict_word_input.clear();
        }
    }

    /// Last applied settings while an editing session holds an unapplied draft (`None` when no
    /// session is active). Runtime consumers that must not act on a draft (autosave writing and
    /// pruning, settings persistence) read this instead of the live draft (`[UPGRADE]` W20).
    #[inline]
    #[must_use]
    pub fn applied_settings(&self) -> Option<&AppSettings> {
        self.session_snapshot.as_ref().map(|(settings, _)| settings)
    }

    /// Commits the active Preferences session and discards its rollback snapshot.
    pub fn commit_session(&mut self) {
        self.session_snapshot = None;
        self.hotkey_editor.capturing = false;
        self.pending_aegisub_import = None;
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
        self.pending_aegisub_import = None;
        self.new_autoload_dir.clear();
        self.dict_word_input.clear();
        self.dict_dir_draft = None;
        if let Some((saved_settings, saved_commands)) = self.session_snapshot.take() {
            *settings = saved_settings;
            *commands = saved_commands;
            true
        } else {
            false
        }
    }
}

pub(crate) fn pick_folder(state: &PreferencesDialogState, title: &str) -> Option<PathBuf> {
    if let Some(hook) = state.folder_picker_override {
        return hook(title);
    }
    if let Some(provider) = state.folder_picker_provider {
        return provider(state.owner_hwnd, title);
    }
    None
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
    OpenHelp(PrefsPage),
}

/// Builds the snapped Tier 2 card background [`egui::Shape::Rect`] (`0` heap allocations).
#[inline]
pub(crate) fn cyber_card_bg_shape(
    outer_rect: egui::Rect,
    palette: &theme::Palette,
    ppp: f32,
) -> egui::Shape {
    let card_rect = snap_rect_px(outer_rect, ppp);
    let one_px = 1.0 / ppp.clamp(0.5, 8.0);
    egui::Shape::Rect(egui::epaint::RectShape::new(
        card_rect,
        egui::CornerRadius::same(4),
        rgba(palette.elevated_card_bg),
        egui::Stroke::new(one_px, rgba(palette.border)),
        egui::StrokeKind::Inside,
    ))
}

/// Paints Tier 2 Cyber-HUD card elevation rims + crisp section header trim inside the
/// reserved `top_pad` header band of `outer_rect` (`0` heap allocations, `0` context locks).
#[inline]
pub(crate) fn paint_cyber_card_header_trim_snapped(
    painter: &egui::Painter,
    card_rect: egui::Rect,
    palette: &theme::Palette,
    title_galley: Option<&Arc<Galley>>,
    ppp: f32,
) {
    let ppp_safe = ppp.clamp(0.5, 8.0);
    let one_px = 1.0 / ppp_safe;
    ui_theme::paint_cyber_elevation_edges_ppp(painter, card_rect, ppp_safe, palette, 2, 4.0);

    let title_h = title_galley.map_or(14.0, |g| g.size().y.clamp(12.0, 32.0));
    let header_h = (title_h + 4.0).ceil();
    let header_bot = snap_px(card_rect.min.y + header_h - 1.0, ppp_safe);
    if header_bot < card_rect.max.y {
        let div_col = Color32::from_rgba_unmultiplied(
            palette.border.r,
            palette.border.g,
            palette.border.b,
            115,
        );
        painter.rect_filled(
            egui::Rect::from_min_max(
                egui::pos2(card_rect.min.x + 6.0, header_bot),
                egui::pos2(card_rect.max.x - 6.0, header_bot + one_px),
            ),
            egui::CornerRadius::ZERO,
            div_col,
        );
    }

    let accent = rgba(palette.cyber_header_accent);
    let bar_x = snap_px(card_rect.min.x + 6.0, ppp_safe);
    let bar_top = snap_px(card_rect.min.y + 3.0, ppp_safe);
    let bar_bot = snap_px(
        (card_rect.min.y + header_h - 3.0).max(bar_top + 4.0),
        ppp_safe,
    );
    let bar_rect = egui::Rect::from_min_max(
        egui::pos2(bar_x, bar_top),
        egui::pos2(snap_px(bar_x + 2.5, ppp_safe), bar_bot),
    );
    painter.rect_filled(bar_rect, egui::CornerRadius::ZERO, accent);

    if let Some(galley) = title_galley
        && !galley.text().is_empty()
    {
        let text_x = snap_px(bar_rect.max.x + 6.0, ppp_safe);
        let text_y = snap_px(
            card_rect.min.y + (header_h - 1.0 - galley.size().y) * 0.5,
            ppp_safe,
        );
        let max_w = (card_rect.max.x - text_x - 8.0).max(0.0);
        if galley.size().x <= max_w {
            painter.galley(
                egui::pos2(text_x, text_y),
                Arc::clone(galley),
                rgba(palette.text_primary),
            );
        } else {
            let clip = egui::Rect::from_min_max(
                egui::pos2(text_x, card_rect.min.y),
                egui::pos2(text_x + max_w, header_bot),
            );
            painter
                .with_clip_rect(painter.clip_rect().intersect(clip))
                .galley(
                    egui::Pos2::new(text_x, text_y),
                    Arc::clone(galley),
                    rgba(palette.text_primary),
                );
        }
    }
}

/// Paints Tier 2 Cyber-HUD card elevation rims + crisp section header trim inside the
/// reserved `top_pad` header band of `outer_rect` (`0` heap allocations).
#[inline]
pub(crate) fn paint_cyber_card_header_trim(
    painter: &egui::Painter,
    outer_rect: egui::Rect,
    palette: &theme::Palette,
    title_galley: Option<&Arc<Galley>>,
    ppp: f32,
) {
    paint_cyber_card_header_trim_snapped(
        painter,
        snap_rect_px(outer_rect, ppp),
        palette,
        title_galley,
        ppp,
    );
}

/// Convenience helper painting background + Tier 2 elevation + Cyber-HUD header in one call before
/// painting child cells over `outer_rect`.
#[inline]
pub(crate) fn paint_cyber_card_shell_and_title(
    painter: &egui::Painter,
    outer_rect: egui::Rect,
    palette: &theme::Palette,
    title_galley: Option<&Arc<Galley>>,
    ppp: f32,
) {
    let ppp_safe = if ppp.is_finite() {
        ppp.clamp(0.5, 8.0)
    } else {
        1.0
    };
    let card_rect = snap_rect_px(outer_rect, ppp_safe);
    let one_px = 1.0 / ppp_safe;
    painter.rect(
        card_rect,
        egui::CornerRadius::same(4),
        rgba(palette.elevated_card_bg),
        egui::Stroke::new(one_px, rgba(palette.border)),
        egui::StrokeKind::Inside,
    );
    paint_cyber_card_header_trim_snapped(painter, card_rect, palette, title_galley, ppp_safe);
}

#[allow(clippy::inline_always)]
#[inline(always)]
fn push_snapped_elevation_edges(
    out: &mut Vec<egui::Shape>,
    snapped_rect: egui::Rect,
    one_px: f32,
    top_col: Color32,
    bot_col: Color32,
) {
    if snapped_rect.width() > 2.0 && snapped_rect.height() > 2.0 {
        let half = one_px * 0.5;
        let x_pad = (4.0 * 0.45_f32).max(one_px);
        let x0 = snapped_rect.min.x + x_pad;
        let x1 = snapped_rect.max.x - x_pad;
        if x1 > x0 {
            let top_y = snapped_rect.min.y + one_px + half;
            let bot_y = snapped_rect.max.y - one_px * 2.0 + half;
            if bot_y > top_y {
                out.push(egui::Shape::line_segment(
                    [egui::Pos2::new(x0, top_y), egui::Pos2::new(x1, top_y)],
                    egui::Stroke::new(one_px, top_col),
                ));
                out.push(egui::Shape::line_segment(
                    [egui::Pos2::new(x0, bot_y), egui::Pos2::new(x1, bot_y)],
                    egui::Stroke::new(one_px, bot_col),
                ));
            }
        }
    }
}

/// Appends snapped Tier 2 Cyber-HUD card background + elevation rims + header trim into `out`.
/// Returns an optional clipped title `(clip_rect, text_pos, galley, text_col)` only when the
/// header text overflows `card_rect` (caller paints it right after flushing `out`).
#[allow(clippy::inline_always, clippy::too_many_arguments)]
#[inline(always)]
pub(crate) fn push_cyber_card_shell_and_title(
    out: &mut Vec<egui::Shape>,
    outer_rect: egui::Rect,
    palette: &theme::Palette,
    title_galley: Option<&Arc<Galley>>,
    ppp: f32,
) -> Option<(egui::Rect, egui::Pos2, Arc<Galley>, Color32)> {
    let ppp_safe = if ppp.is_finite() {
        ppp.clamp(0.5, 8.0)
    } else {
        1.0
    };
    let card_rect = snap_rect_px(outer_rect, ppp_safe);
    let one_px = 1.0 / ppp_safe;
    out.push(egui::Shape::Rect(egui::epaint::RectShape::new(
        card_rect,
        egui::CornerRadius::same(4),
        rgba(palette.elevated_card_bg),
        egui::Stroke::new(one_px, rgba(palette.border)),
        egui::StrokeKind::Inside,
    )));
    let s = palette.well_inner_shadow;
    #[allow(clippy::cast_possible_truncation)]
    let bot_a = ((u16::from(s.a) * 3) / 4).min(255) as u8;
    push_snapped_elevation_edges(
        out,
        card_rect,
        one_px,
        rgba(palette.elevated_top_highlight),
        Color32::from_rgba_unmultiplied(s.r, s.g, s.b, bot_a),
    );

    let title_h = title_galley.map_or(14.0, |g| g.size().y.clamp(12.0, 32.0));
    let header_h = (title_h + 4.0).ceil();
    let header_bot = snap_px(card_rect.min.y + header_h - 1.0, ppp_safe);
    if header_bot < card_rect.max.y {
        let div_col = Color32::from_rgba_unmultiplied(
            palette.border.r,
            palette.border.g,
            palette.border.b,
            115,
        );
        out.push(egui::Shape::rect_filled(
            egui::Rect::from_min_max(
                egui::pos2(card_rect.min.x + 6.0, header_bot),
                egui::pos2(card_rect.max.x - 6.0, header_bot + one_px),
            ),
            egui::CornerRadius::ZERO,
            div_col,
        ));
    }

    let accent = rgba(palette.cyber_header_accent);
    let bar_x = snap_px(card_rect.min.x + 6.0, ppp_safe);
    let bar_top = snap_px(card_rect.min.y + 3.0, ppp_safe);
    let bar_bot = snap_px(
        (card_rect.min.y + header_h - 3.0).max(bar_top + 4.0),
        ppp_safe,
    );
    let bar_rect = egui::Rect::from_min_max(
        egui::pos2(bar_x, bar_top),
        egui::pos2(snap_px(bar_x + 2.5, ppp_safe), bar_bot),
    );
    out.push(egui::Shape::rect_filled(
        bar_rect,
        egui::CornerRadius::ZERO,
        accent,
    ));

    if let Some(galley) = title_galley
        && !galley.text().is_empty()
    {
        let text_x = snap_px(bar_rect.max.x + 6.0, ppp_safe);
        let text_y = snap_px(
            card_rect.min.y + (header_h - 1.0 - galley.size().y) * 0.5,
            ppp_safe,
        );
        let text_col = rgba(palette.text_primary);
        let max_w = (card_rect.max.x - text_x - 8.0).max(0.0);
        if galley.size().x <= max_w {
            out.push(egui::Shape::galley(
                egui::pos2(text_x, text_y),
                Arc::clone(galley),
                text_col,
            ));
        } else {
            let clip = egui::Rect::from_min_max(
                egui::pos2(text_x, card_rect.min.y),
                egui::pos2(text_x + max_w, header_bot),
            );
            return Some((
                clip,
                egui::pos2(text_x, text_y),
                Arc::clone(galley),
                text_col,
            ));
        }
    }
    None
}

/// Appends a snapped Tier 0 recessed input/combo well box (`grid_bg` + top inner shadow) into `out`.
#[allow(clippy::inline_always)]
#[inline(always)]
pub(crate) fn push_cyber_well_box(
    out: &mut Vec<egui::Shape>,
    box_rect: egui::Rect,
    wv: &egui::style::WidgetVisuals,
    hovered: bool,
    enabled: bool,
    palette: &theme::Palette,
    ppp: f32,
) {
    let r = snap_rect_px(box_rect, ppp);
    let fill = if hovered && enabled {
        wv.weak_bg_fill
    } else {
        rgba(palette.grid_bg)
    };
    out.push(egui::Shape::Rect(egui::epaint::RectShape::new(
        r,
        wv.corner_radius,
        fill,
        wv.bg_stroke,
        egui::StrokeKind::Inside,
    )));
    if !hovered {
        let one_px = 1.0 / ppp.clamp(0.5, 8.0);
        let top_y = r.min.y + one_px;
        let x0 = r.min.x + 2.0;
        let x1 = r.max.x - 2.0;
        if x1 > x0 {
            out.push(egui::Shape::rect_filled(
                egui::Rect::from_min_max(egui::pos2(x0, top_y), egui::pos2(x1, top_y + one_px)),
                egui::CornerRadius::ZERO,
                rgba(palette.well_inner_shadow),
            ));
        }
    }
}

/// Paints a snapped Tier 0 recessed input/combo well box (`grid_bg` + top inner shadow when idle).
#[inline]
pub(crate) fn paint_cyber_well_box(
    painter: &egui::Painter,
    box_rect: egui::Rect,
    wv: &egui::style::WidgetVisuals,
    hovered: bool,
    enabled: bool,
    palette: &theme::Palette,
    ppp: f32,
) {
    let r = snap_rect_px(box_rect, ppp);
    let fill = if hovered && enabled {
        wv.weak_bg_fill
    } else {
        rgba(palette.grid_bg)
    };
    let box_shape = egui::Shape::Rect(egui::epaint::RectShape::new(
        r,
        wv.corner_radius,
        fill,
        wv.bg_stroke,
        egui::StrokeKind::Inside,
    ));
    if !hovered {
        let one_px = 1.0 / ppp.clamp(0.5, 8.0);
        let top_y = r.min.y + one_px;
        let x0 = r.min.x + 2.0;
        let x1 = r.max.x - 2.0;
        if x1 > x0 {
            painter.extend([
                box_shape,
                egui::Shape::rect_filled(
                    egui::Rect::from_min_max(egui::pos2(x0, top_y), egui::pos2(x1, top_y + one_px)),
                    egui::CornerRadius::ZERO,
                    rgba(palette.well_inner_shadow),
                ),
            ]);
            return;
        }
    }
    painter.add(box_shape);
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

#[allow(clippy::too_many_arguments)]
fn push_sidebar_well_and_active_pill(
    out: &mut Vec<egui::Shape>,
    ui: &Ui,
    layout: &SidebarLayout,
    active_page: PrefsPage,
    just_opened: bool,
    settled_page: &mut Option<PrefsPage>,
    palette: &theme::Palette,
    ppp: f32,
) {
    let one_px = 1.0 / ppp.clamp(0.5, 8.0);
    let well_rect = snap_rect_px(layout.strip_rect.expand2(Vec2::new(3.0, 3.0)), ppp);

    let active_idx = PrefsPage::ALL
        .iter()
        .position(|&p| p == active_page)
        .unwrap_or(0);
    #[allow(clippy::cast_precision_loss)]
    let (pill_y, pill_w, pill_h) = if !just_opened && *settled_page == Some(active_page) {
        (
            layout.strip_rect.min.y + layout.y_offsets[active_idx],
            layout.item_sizes[active_idx].x,
            layout.item_sizes[active_idx].y,
        )
    } else {
        let anim_pos = ui_theme::eval_tab_transition_spring(ui.ctx(), layout.strip_id, active_idx);
        if (anim_pos - active_idx as f32).abs() < 0.001 {
            *settled_page = Some(active_page);
        } else {
            *settled_page = None;
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let lo = (anim_pos.clamp(0.0, 5.0).floor() as usize).min(5);
        let hi = (lo + 1).min(5);
        let frac = (anim_pos - lo as f32).clamp(0.0, 1.0);
        let lerp = |a: f32, b: f32| a + (b - a) * frac;
        (
            layout.strip_rect.min.y + lerp(layout.y_offsets[lo], layout.y_offsets[hi]),
            lerp(layout.item_sizes[lo].x, layout.item_sizes[hi].x),
            lerp(layout.item_sizes[lo].y, layout.item_sizes[hi].y),
        )
    };
    let pill_rect = snap_rect_px(
        egui::Rect::from_min_size(
            egui::pos2(layout.strip_rect.min.x, pill_y),
            Vec2::new(pill_w, pill_h),
        ),
        ppp,
    );
    let active_sel = &ui.visuals().selection;
    let bar_rect = snap_rect_px(
        egui::Rect::from_min_max(
            egui::pos2(pill_rect.min.x + 1.0, pill_rect.min.y + 3.0),
            egui::pos2(pill_rect.min.x + 3.5, pill_rect.max.y - 3.0),
        ),
        ppp,
    );
    out.push(egui::Shape::Rect(egui::epaint::RectShape::new(
        well_rect,
        egui::CornerRadius::same(4),
        rgba(palette.well_bg),
        egui::Stroke::new(one_px, rgba(palette.border)),
        egui::StrokeKind::Inside,
    )));
    let hi = palette.elevated_top_highlight;
    push_snapped_elevation_edges(
        out,
        well_rect,
        one_px,
        rgba(palette.well_inner_shadow),
        Color32::from_rgba_unmultiplied(hi.r, hi.g, hi.b, hi.a / 2),
    );
    out.push(egui::Shape::Rect(egui::epaint::RectShape::new(
        pill_rect,
        ui.visuals().widgets.inactive.corner_radius,
        active_sel.bg_fill,
        active_sel.stroke,
        egui::StrokeKind::Inside,
    )));
    out.push(egui::Shape::rect_filled(
        bar_rect,
        egui::CornerRadius::ZERO,
        rgba(palette.cyber_header_accent),
    ));
}

#[allow(clippy::too_many_arguments)]
fn show_sidebar_strip_a11y(
    ui: &mut Ui,
    layout: &SidebarLayout,
    sidebar: &[Arc<Galley>; 6],
    active_page: &mut PrefsPage,
    just_opened: bool,
    settled_page: &mut Option<PrefsPage>,
    shapes_buf: &mut Vec<egui::Shape>,
    palette: &theme::Palette,
    ppp: f32,
) {
    let enabled = ui.is_enabled();
    if ui.is_rect_visible(layout.strip_rect) {
        shapes_buf.clear();
        push_sidebar_well_and_active_pill(
            shapes_buf,
            ui,
            layout,
            *active_page,
            just_opened,
            settled_page,
            palette,
            ppp,
        );
        ui.painter().extend(shapes_buf.drain(..));
    }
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
            if !selected && (resp.hovered() || resp.has_focus()) {
                painter.rect(
                    snap_rect_px(item_rect, ppp),
                    visuals.corner_radius,
                    visuals.bg_fill,
                    visuals.bg_stroke,
                    egui::StrokeKind::Inside,
                );
            }
            let pos = egui::pos2(
                snap_px(item_rect.min.x + layout.pad_x, ppp),
                snap_px(item_rect.center().y - galley.size().y * 0.5, ppp),
            );
            let text_col = if selected {
                ui.visuals().selection.stroke.color
            } else {
                visuals.text_color()
            };
            painter.galley(pos, Arc::clone(galley), text_col);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_sidebar_strip(
    ui: &Ui,
    layout: &SidebarLayout,
    sidebar: &[Arc<Galley>; 6],
    active_page: PrefsPage,
    just_opened: bool,
    settled_page: &mut Option<PrefsPage>,
    hovered_idx: Option<usize>,
    shapes_buf: &mut Vec<egui::Shape>,
    palette: &theme::Palette,
    ppp: f32,
) {
    shapes_buf.clear();
    push_sidebar_well_and_active_pill(
        shapes_buf,
        ui,
        layout,
        active_page,
        just_opened,
        settled_page,
        palette,
        ppp,
    );

    let visuals = ui.visuals();
    let inactive_fg = visuals.widgets.inactive.fg_stroke.color;
    let active_sel = &visuals.selection;
    let hovered_w = &visuals.widgets.hovered;
    for (i, (page, galley)) in PrefsPage::ALL
        .iter()
        .copied()
        .zip(sidebar.iter())
        .enumerate()
    {
        let raw_min_x = layout.strip_rect.min.x;
        let raw_min_y = layout.strip_rect.min.y + layout.y_offsets[i];
        let raw_sz = layout.item_sizes[i];
        let selected = active_page == page;
        let hovered = hovered_idx == Some(i);
        let text_color = if selected {
            active_sel.stroke.color
        } else if hovered {
            let item_rect = snap_rect_px(
                egui::Rect::from_min_size(egui::pos2(raw_min_x, raw_min_y), raw_sz),
                ppp,
            );
            shapes_buf.push(egui::Shape::Rect(egui::epaint::RectShape::new(
                item_rect,
                hovered_w.corner_radius,
                hovered_w.weak_bg_fill,
                hovered_w.bg_stroke,
                egui::StrokeKind::Inside,
            )));
            hovered_w.fg_stroke.color
        } else {
            inactive_fg
        };
        let pos = egui::pos2(
            snap_px(raw_min_x + layout.pad_x, ppp),
            snap_px(raw_min_y + (raw_sz.y - galley.size().y) * 0.5, ppp),
        );
        shapes_buf.push(egui::Shape::galley(pos, Arc::clone(galley), text_color));
    }
    ui.painter().extend(shapes_buf.drain(..));
}

/// Renders the 6-item sidebar strip as one widget when AccessKit is off, or individual
/// selectable buttons when AccessKit is active (keeping full accessibility & focus parity).
#[allow(clippy::too_many_arguments)]
fn show_sidebar_strip(
    ui: &mut Ui,
    sidebar: &[Arc<Galley>; 6],
    active_page: &mut PrefsPage,
    just_opened: bool,
    settled_page: &mut Option<PrefsPage>,
    shapes_buf: &mut Vec<egui::Shape>,
    has_accesskit: bool,
    palette: &theme::Palette,
    ppp: f32,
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
            (g.size().x + pad.x * 2.0 + 4.0).max(146.0),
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
        pad_x: pad.x + 2.0,
    };

    if has_accesskit {
        show_sidebar_strip_a11y(
            ui,
            &layout,
            sidebar,
            active_page,
            just_opened,
            settled_page,
            shapes_buf,
            palette,
            ppp,
        );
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
        paint_sidebar_strip(
            ui,
            &layout,
            sidebar,
            *active_page,
            just_opened,
            settled_page,
            hovered_idx,
            shapes_buf,
            palette,
            ppp,
        );
    }
}

struct FooterButtonsLayout {
    xs: [f32; 5],
    widths: [f32; 5],
    top: f32,
    btn_h: f32,
}

#[allow(clippy::too_many_arguments)]
fn paint_prefs_footer_buttons(
    ui: &Ui,
    galleys: [&Arc<Galley>; 5],
    layout: &FooterButtonsLayout,
    hovered_idx: Option<usize>,
    down: bool,
    shapes_buf: &mut Vec<egui::Shape>,
    palette: &theme::Palette,
    ppp: f32,
) {
    let visuals = ui.visuals();
    let w_inactive = &visuals.widgets.inactive;
    let w_hovered = &visuals.widgets.hovered;
    let w_active = &visuals.widgets.active;
    let primary_col = rgba(palette.cyber_header_accent);
    shapes_buf.clear();
    for (i, galley) in galleys.iter().enumerate() {
        let btn_rect = snap_rect_px(
            egui::Rect::from_min_size(
                egui::pos2(layout.xs[i], layout.top),
                Vec2::new(layout.widths[i], layout.btn_h),
            ),
            ppp,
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
        let (corner_radius, stroke) = if i == 1 && !is_hov && !is_act {
            (
                egui::CornerRadius::same(3),
                egui::Stroke::new(1.15, primary_col),
            )
        } else {
            (wv.corner_radius, wv.bg_stroke)
        };
        shapes_buf.push(egui::Shape::Rect(egui::epaint::RectShape::new(
            btn_rect,
            corner_radius,
            wv.weak_bg_fill,
            stroke,
            egui::StrokeKind::Inside,
        )));
        let text_pos = egui::pos2(
            snap_px(btn_rect.center().x - galley.size().x * 0.5, ppp),
            snap_px(btn_rect.center().y - galley.size().y * 0.5, ppp),
        );
        shapes_buf.push(egui::Shape::galley(
            text_pos,
            Arc::clone(galley),
            wv.text_color(),
        ));
    }
    ui.painter().extend(shapes_buf.drain(..));
}

/// Renders the footer strip with `[Reset Page]` anchored far-left and `[OK] [Apply] [Cancel] [Help]`
/// anchored far-right, using one batched interaction when AccessKit is inactive.
#[allow(clippy::too_many_lines)]
fn show_prefs_footer_strip(
    ui: &mut Ui,
    has_accesskit: bool,
    galleys: [&Arc<Galley>; 5],
    shapes_buf: &mut Vec<egui::Shape>,
    palette: &theme::Palette,
    ppp: f32,
) -> [bool; 5] {
    ui.add_space(6.0);
    ui.separator();
    ui.add_space(6.0);
    let spacing = ui.spacing();
    let pad_x = spacing.button_padding.x * 2.0;
    let pad_y = spacing.button_padding.y * 2.0;
    let gap = spacing.item_spacing.x;
    let mut widths = [0.0_f32; 5];
    let mut btn_h = 25.0_f32;
    for (idx, galley) in galleys.iter().enumerate() {
        let bw = (galley.size().x + pad_x).max(74.0);
        widths[idx] = bw;
        btn_h = btn_h.max(galley.size().y + pad_y);
    }
    let right_w = widths[1] + widths[2] + widths[3] + widths[4] + gap * 3.0;
    let min_strip_w = widths[0] + gap + right_w;
    let row_h = btn_h.max(27.0);
    let avail = if ui.is_sizing_pass() {
        min_strip_w
    } else {
        ui.available_width().max(min_strip_w)
    };
    let (strip_rect, strip_resp) = ui.allocate_exact_size(
        Vec2::new(avail, row_h),
        if has_accesskit {
            Sense::hover()
        } else {
            Sense::click()
        },
    );
    let top = strip_rect.center().y - btn_h * 0.5;
    let reset_x = strip_rect.left();
    let right_start = (strip_rect.right() - right_w).max(reset_x + widths[0] + gap);
    let mut xs = [0.0_f32; 5];
    xs[0] = reset_x;
    let mut cur_x = right_start;
    for i in 1..5 {
        xs[i] = cur_x;
        cur_x += widths[i] + gap;
    }

    if has_accesskit {
        let mut clicked = [false; 5];
        let mut hovered_idx = None;
        let mut down = false;
        let enabled = ui.is_enabled();
        for (i, galley) in galleys.iter().enumerate() {
            let btn_rect =
                egui::Rect::from_min_size(egui::pos2(xs[i], top), Vec2::new(widths[i], btn_h));
            let resp = ui.interact(
                btn_rect,
                strip_resp.id.with(("prefs_footer_btn", i)),
                Sense::click(),
            );
            resp.widget_info(|| {
                egui::WidgetInfo::labeled(egui::Role::Button, enabled, galley.text())
            });
            if resp.hovered() {
                hovered_idx = Some(i);
            }
            if resp.is_pointer_button_down_on() {
                down = true;
            }
            if resp.clicked() {
                clicked[i] = true;
            }
        }
        if ui.is_rect_visible(strip_rect) {
            let layout = FooterButtonsLayout {
                xs,
                widths,
                top,
                btn_h,
            };
            paint_prefs_footer_buttons(
                ui,
                galleys,
                &layout,
                hovered_idx,
                down,
                shapes_buf,
                palette,
                ppp,
            );
        }
        return clicked;
    }

    let hit_idx = |pos: egui::Pos2| -> Option<usize> {
        if pos.y < top || pos.y > top + btn_h {
            return None;
        }
        (0..5).find(|&i| pos.x >= xs[i] && pos.x <= xs[i] + widths[i])
    };

    let hovered_idx = strip_resp.hover_pos().and_then(hit_idx);
    let down = strip_resp.is_pointer_button_down_on();
    let mut clicked = [false; 5];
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
        paint_prefs_footer_buttons(
            ui,
            galleys,
            &layout,
            hovered_idx,
            down,
            shapes_buf,
            palette,
            ppp,
        );
    }
    clicked
}

/// Marks a widget completely outside its vertical scroll viewport as hidden with zero-area bounds
/// in AccessKit so off-screen scrolled controls never report coordinates over the pinned dialog
/// footer or outside the dialog frame (W22 G2). Horizontal overflow and visible controls are
/// left untouched.
#[inline]
pub(crate) fn clip_offscreen_scroll_a11y(ui: &Ui, resp: &egui::Response) {
    let clip = ui.clip_rect();
    if resp.rect.max.y <= clip.min.y || resp.rect.min.y >= clip.max.y {
        ui.ctx().accesskit_node_builder(resp.id, |node| {
            node.set_hidden();
            node.set_bounds(egui::accesskit::Rect::default());
        });
    }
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
    let enabled = ui.is_enabled();
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    if enabled && resp.clicked() {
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
        if has_accesskit {
            clip_offscreen_scroll_a11y(ui, &resp);
        }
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
pub(crate) fn apply_live_theme(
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
    ui_theme::register_custom_font_families(
        ui.ctx(),
        &settings.appearance.grid_font_face,
        &settings.appearance.edit_box_font_face,
        ui_theme::is_dark_spec(spec),
    );
}

fn reset_audio_page_prefs(settings: &mut AppSettings) {
    let def_aud = AudioPrefs::default();
    settings.audio.lead_in_ms = def_aud.lead_in_ms;
    settings.audio.lead_out_ms = def_aud.lead_out_ms;
    settings.audio.spectrum_cutoff = def_aud.spectrum_cutoff;
    settings.audio.spectrum_scheme = def_aud.spectrum_scheme;
    settings.audio.spectrum_quality = def_aud.spectrum_quality;
    settings.audio.smart_timing = def_aud.smart_timing;
    settings.audio.wheel_default_zoom = def_aud.wheel_default_zoom;
    settings.audio.lock_scroll_on_cursor = def_aud.lock_scroll_on_cursor;
    settings.audio.auto_snap_keyframes = def_aud.auto_snap_keyframes;
    settings.audio.snap_to_lines = def_aud.snap_to_lines;
    settings.audio.snap_distance_px = def_aud.snap_distance_px;
    settings.audio.play_on_video_step = def_aud.play_on_video_step;
    settings.audio.left_drag_moves_end = def_aud.left_drag_moves_end;
    settings.audio.medusa_hotkeys = def_aud.medusa_hotkeys;
    settings.audio.inactive_lines_mode = def_aud.inactive_lines_mode;
    settings.audio.include_commented_inactive = def_aud.include_commented_inactive;
    settings.audio.draw_keyframes_dialogue = def_aud.draw_keyframes_dialogue;
    settings.audio.draw_keyframes_karaoke = def_aud.draw_keyframes_karaoke;
    settings.audio.draw_cursor_time = def_aud.draw_cursor_time;
    settings.audio.draw_video_position = def_aud.draw_video_position;
    settings.timing.default_duration_ms = TimingPrefs::default().default_duration_ms;
}

fn reset_interface_page_prefs(settings: &mut AppSettings) {
    let def_app = AppearancePrefs::default();
    settings.appearance.eye_comfort_schedule_enabled = def_app.eye_comfort_schedule_enabled;
    settings.appearance.eye_comfort_from_min = def_app.eye_comfort_from_min;
    settings.appearance.eye_comfort_to_min = def_app.eye_comfort_to_min;
    settings.appearance.grid_font_face = def_app.grid_font_face;
    settings.appearance.grid_font_size = def_app.grid_font_size;
    settings.appearance.edit_box_font_face = def_app.edit_box_font_face;
    settings.appearance.edit_box_font_size = def_app.edit_box_font_size;

    let def_iface = settings::InterfacePrefs::default();
    settings.interface.enable_call_tips = def_iface.enable_call_tips;
    settings.interface.overwrite_time_boxes = def_iface.overwrite_time_boxes;
    settings.interface.shift_enter_adds_soft_break = def_iface.shift_enter_adds_soft_break;
    settings.interface.enable_syntax_highlighting = def_iface.enable_syntax_highlighting;
    settings.interface.skip_whitespace_translation = def_iface.skip_whitespace_translation;
    settings.interface.max_chars_per_line = def_iface.max_chars_per_line;
    settings.interface.cps_warn_threshold = def_iface.cps_warn_threshold;
    settings.interface.cps_error_threshold = def_iface.cps_error_threshold;
    settings.interface.ignore_whitespace = def_iface.ignore_whitespace;
    settings.interface.ignore_punctuation = def_iface.ignore_punctuation;
    settings.interface.highlight_visible_subtitles = def_iface.highlight_visible_subtitles;
    settings.interface.hide_karaoke_only_markers = def_iface.hide_karaoke_only_markers;
    settings.interface.hidden_tag_marker = def_iface.hidden_tag_marker;
    settings.interface.grid_header_color = def_iface.grid_header_color;
    settings.interface.grid_line_num_color = def_iface.grid_line_num_color;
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
            settings.general.autoload_linked_files = def_gen.autoload_linked_files;
            settings.general.check_for_updates = def_gen.check_for_updates;
            settings.general.save_ui_state_in_script = def_gen.save_ui_state_in_script;
            settings.autosave = AutosavePrefs::default();
        }
        PrefsPage::Audio => reset_audio_page_prefs(settings),
        PrefsPage::Video => {
            let def_vid = VideoPrefs::default();
            settings.video.default_zoom_idx = def_vid.default_zoom_idx;
            settings.video.fast_jump_step = def_vid.fast_jump_step;
            settings.video.auto_open_audio = def_vid.auto_open_audio;
            settings.video.show_keyframes_slider = def_vid.show_keyframes_slider;
            settings.video.visual_tools_on_hover_only = def_vid.visual_tools_on_hover_only;
            settings.video.screenshot_path = def_vid.screenshot_path;
            settings.video.use_first_video_res = def_vid.use_first_video_res;
            settings.video.default_res_x = def_vid.default_res_x;
            settings.video.default_res_y = def_vid.default_res_y;
            settings.video.check_script_res = def_vid.check_script_res;
        }
        PrefsPage::InterfaceColours => {
            reset_interface_page_prefs(settings);
            apply_live_theme(state, ui, settings, theme_ctl);
        }
        PrefsPage::Hotkeys => {
            commands.reset_to_defaults();
            state.hotkey_editor.invalidate_cache();
        }
        PrefsPage::Spelling => {
            settings.spellcheck = SpellcheckPrefs::default();
            state.dict_dir_draft = None;
        }
        PrefsPage::Advanced => {
            let def_vid = VideoPrefs::default();
            settings.video.frame_cache_max_mb = def_vid.frame_cache_max_mb;
            settings.video.index_cache_max_mb = def_vid.index_cache_max_mb;
            settings.video.idle_preindex_siblings = def_vid.idle_preindex_siblings;
            settings.audio.cache_ram_mb = AudioPrefs::default().cache_ram_mb;
            settings.advanced = settings::AdvancedPrefs::default();
            settings.appearance.show_performance_overlay =
                AppearancePrefs::default().show_performance_overlay;
            let def_auto = AutomationPrefs::default();
            settings.automation.safe_sandbox = def_auto.safe_sandbox;
            settings.automation.trace_level = def_auto.trace_level;
            settings.automation.autoload_dirs = def_auto.autoload_dirs;
            settings.paths = PathsPrefs::default();
        }
    }
}

/// Renders the 6-page Preferences dialog into `ui`, applying live theme previews to `theme_ctl`.
#[allow(clippy::too_many_lines)]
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
    let ppp = ui.ctx().pixels_per_point();
    let just_opened = cur_pass.saturating_sub(state.chrome_cache.last_pass) > 1;
    state.chrome_cache.last_pass = cur_pass;
    state.chrome_cache.sync(ui, catalog);
    let has_accesskit = ui.ctx().has_accesskit_node(egui::accesskit_root_id());
    let any_popup_open = Popup::is_any_open(ui.ctx());
    let conflict_open = state.pending_aegisub_import.is_some();

    if just_opened {
        let modal_spring_id = ui.make_persistent_id("hlouis_prefs_modal_open");
        state.chrome_cache.modal_settled = false;
        state.chrome_cache.sidebar_settled_page = None;
        state.chrome_cache.user_sized = false;
        let _ = ui_theme::eval_modal_open_spring(ui.ctx(), modal_spring_id, false);
    }
    if !state.chrome_cache.user_sized && !ui.is_sizing_pass() {
        state.chrome_cache.user_sized = resize_grab_pressed(ui);
    }
    let modal_accent_alpha: Option<u8> = if state.chrome_cache.modal_settled {
        None
    } else {
        let modal_spring_id = ui.make_persistent_id("hlouis_prefs_modal_open");
        let open_t = ui_theme::eval_modal_open_spring(ui.ctx(), modal_spring_id, true);
        if open_t >= 0.999 {
            state.chrome_cache.modal_settled = true;
            None
        } else {
            let base_a = f32::from(theme_ctl.palette().cyber_header_accent.a);
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            Some((base_a * (0.35 + 0.65 * open_t)).round().clamp(0.0, 255.0) as u8)
        }
    };

    let mut reset_page_clicked = false;
    let render_body = |ui: &mut Ui,
                       state: &mut PreferencesDialogState,
                       settings: &mut AppSettings,
                       theme_ctl: &mut ThemeController,
                       commands: &mut CommandRegistry,
                       modal_accent_alpha: Option<u8>,
                       action: &mut PrefsDialogAction,
                       reset_page_clicked: &mut bool| {
        let pal_override = modal_accent_alpha.map(|a| {
            let mut pal = theme_ctl.palette().clone();
            pal.cyber_header_accent.a = a;
            pal
        });
        // Leave the sidebar and actions reachable while only the selected page scrolls.
        let body_h = prefs_body_max_height(ui, state.chrome_cache.user_sized);
        ui.allocate_ui_with_layout(
            Vec2::new(ui.available_width(), body_h),
            egui::Layout::left_to_right(egui::Align::Min),
            |ui| {
                let ChromeGalleyCache {
                    ref sidebar,
                    ref mut sidebar_settled_page,
                    ref mut shapes_buf,
                    ..
                } = state.chrome_cache;
                if let Some(sidebar) = sidebar.as_ref() {
                    let pal = pal_override.as_ref().unwrap_or_else(|| theme_ctl.palette());
                    show_sidebar_strip(
                        ui,
                        sidebar,
                        &mut state.active_page,
                        just_opened,
                        sidebar_settled_page,
                        shapes_buf,
                        has_accesskit,
                        pal,
                        ppp,
                    );
                }

                // Hand-painted divider: `ui.separator()` would span the whole `body_h` and grow
                // the dialog to the screen-sized scroll cap even when the page is short.
                let sep_w = ui.spacing().item_spacing.x;
                let (sep_rect, _) = ui.allocate_exact_size(Vec2::new(sep_w, 0.0), Sense::hover());
                let sep_painter = ui.painter().clone();

                let page = state.active_page;
                let scrolls = state.chrome_cache.body_scroll_page == Some(page);
                let mut content_h = 0.0_f32;
                let page_resp = ui.vertical(|ui| {
                    let mut show_page = |ui: &mut Ui| match page {
                        PrefsPage::General => {
                            let pal = pal_override.as_ref().unwrap_or_else(|| theme_ctl.palette());
                            if show_general_page(
                                ui,
                                state,
                                settings,
                                commands,
                                pal,
                                ppp,
                                catalog,
                                has_accesskit,
                                any_popup_open,
                            ) {
                                apply_live_theme(state, ui, settings, theme_ctl);
                            }
                        }
                        PrefsPage::Audio => {
                            let pal = pal_override.as_ref().unwrap_or_else(|| theme_ctl.palette());
                            pages::show_audio_page(ui, settings, pal, catalog);
                        }
                        PrefsPage::Video => {
                            let pal = pal_override.as_ref().unwrap_or_else(|| theme_ctl.palette());
                            pages::show_video_page(ui, settings, pal, catalog);
                        }
                        PrefsPage::InterfaceColours => {
                            pages::show_interface_page(
                                ui,
                                state,
                                settings,
                                theme_ctl,
                                catalog,
                                ppp,
                                has_accesskit,
                                any_popup_open,
                            );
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
                        PrefsPage::Spelling => {
                            let pal = pal_override.as_ref().unwrap_or_else(|| theme_ctl.palette());
                            pages::show_spelling_page(ui, state, settings, pal, catalog);
                        }
                        PrefsPage::Advanced => {
                            let pal = pal_override.as_ref().unwrap_or_else(|| theme_ctl.palette());
                            pages::show_advanced_page(ui, state, settings, pal, catalog);
                        }
                    };
                    content_h = if scrolls {
                        let mut area = egui::ScrollArea::vertical()
                            .id_salt(("prefs_body", page as u8))
                            .max_height(body_h)
                            .auto_shrink([false, true]);
                        if just_opened {
                            area = area.vertical_scroll_offset(0.0);
                        }
                        area.show(ui, |ui| show_page(ui)).content_size.y
                    } else {
                        // No extra child `Ui` (each one allocates): the vertical holds only the page.
                        show_page(ui);
                        ui.min_rect().height()
                    };
                });
                // Decide for the next frame; the page always gets its full height when it fits.
                let next_scroll_page = (content_h > body_h + 0.5).then_some(page);
                if next_scroll_page != state.chrome_cache.body_scroll_page {
                    state.chrome_cache.body_scroll_page = next_scroll_page;
                    ui.ctx().request_repaint();
                }
                let sep_bottom = page_resp.response.rect.bottom().max(sep_rect.top());
                sep_painter.vline(
                    sep_rect.center().x,
                    sep_rect.top()..=sep_bottom,
                    ui.visuals().widgets.noninteractive.bg_stroke,
                );
            },
        );

        let footer_pal = theme_ctl.palette();
        let ChromeGalleyCache {
            ref reset_page_btn,
            ref ok_btn,
            ref apply_btn,
            ref cancel_btn,
            ref help_btn,
            ref mut shapes_buf,
            ..
        } = state.chrome_cache;
        if let (Some(reset_g), Some(ok_g), Some(apply_g), Some(cancel_g), Some(help_g)) =
            (reset_page_btn, ok_btn, apply_btn, cancel_btn, help_btn)
        {
            let [reset_c, ok_c, apply_c, cancel_c, help_c] = show_prefs_footer_strip(
                ui,
                has_accesskit,
                [reset_g, ok_g, apply_g, cancel_g, help_g],
                shapes_buf,
                footer_pal,
                ppp,
            );
            if reset_c {
                *reset_page_clicked = true;
            }
            if ok_c || apply_c {
                // Never normalize a stored directory just because Spelling was viewed.
                if let Some(draft) = state.dict_dir_draft.take()
                    && draft != settings.spellcheck.dict_dir.as_deref().unwrap_or_default()
                {
                    let path = draft.trim();
                    settings.spellcheck.dict_dir = (!path.is_empty()).then(|| path.to_owned());
                }
                settings.validate_and_clamp();
                *action = if ok_c {
                    PrefsDialogAction::ApplyAndClose
                } else {
                    PrefsDialogAction::Apply
                };
            }
            if cancel_c {
                *action = PrefsDialogAction::Cancel;
            }
            if help_c {
                *action = PrefsDialogAction::OpenHelp(state.active_page);
            }
        }
    };

    if conflict_open {
        ui.add_enabled_ui(false, |ui| {
            render_body(
                ui,
                state,
                settings,
                theme_ctl,
                commands,
                modal_accent_alpha,
                &mut action,
                &mut reset_page_clicked,
            );
        });
    } else {
        render_body(
            ui,
            state,
            settings,
            theme_ctl,
            commands,
            modal_accent_alpha,
            &mut action,
            &mut reset_page_clicked,
        );
    }

    if let Some(pending) = state.pending_aegisub_import.take() {
        match conflict::show_aegisub_conflict_modal(ui, &pending, theme_ctl.palette(), catalog) {
            Some(conflict::ConflictResolution::KeepHlouis) => {
                match conflict::apply_pending_aegisub_import(
                    &pending, true, settings, commands, catalog,
                ) {
                    Ok(msg) => state.import_status = Some(msg),
                    Err(err) => state.import_status = Some(err),
                }
                state.hotkey_editor.invalidate_cache();
                apply_live_theme(state, ui, settings, theme_ctl);
            }
            Some(conflict::ConflictResolution::OverwriteAll) => {
                match conflict::apply_pending_aegisub_import(
                    &pending, false, settings, commands, catalog,
                ) {
                    Ok(msg) => state.import_status = Some(msg),
                    Err(err) => state.import_status = Some(err),
                }
                state.hotkey_editor.invalidate_cache();
                apply_live_theme(state, ui, settings, theme_ctl);
            }
            Some(conflict::ConflictResolution::Cancel) => {}
            None => {
                state.pending_aegisub_import = Some(pending);
            }
        }
    }

    if reset_page_clicked {
        reset_active_page_to_defaults(state.active_page, state, settings, commands, theme_ctl, ui);
    }
    match action {
        PrefsDialogAction::ApplyAndClose => {
            state.commit_session();
            state.chrome_cache.modal_settled = false;
            let modal_spring_id = ui.make_persistent_id("hlouis_prefs_modal_open");
            let _ = ui_theme::eval_modal_open_spring(ui.ctx(), modal_spring_id, false);
        }
        PrefsDialogAction::Apply => state.apply_session(settings, commands),
        PrefsDialogAction::Cancel => {
            if state.cancel_session(settings, commands) {
                apply_live_theme(state, ui, settings, theme_ctl);
            }
            state.chrome_cache.modal_settled = false;
            let modal_spring_id = ui.make_persistent_id("hlouis_prefs_modal_open");
            let _ = ui_theme::eval_modal_open_spring(ui.ctx(), modal_spring_id, false);
        }
        PrefsDialogAction::OpenHelp(_) | PrefsDialogAction::None => {}
    }

    action
}

/// True while the primary button is held after a press on the dialog's resize edge or corner
/// (within egui's grab radius of the window border), i.e. the user is resizing the dialog.
fn resize_grab_pressed(ui: &Ui) -> bool {
    let Some(win) = ui.ctx().memory(|m| m.area_rect(ui.layer_id().id)) else {
        return false;
    };
    let Some(origin) = ui.ctx().input(|i| {
        i.pointer
            .primary_down()
            .then(|| i.pointer.press_origin())
            .flatten()
    }) else {
        return false;
    };
    let style = ui.style();
    let grab = style
        .interaction
        .resize_grab_radius_side
        .max(style.interaction.resize_grab_radius_corner);
    win.expand(grab).contains(origin) && !win.shrink(grab).contains(origin)
}

/// Tallest the page body may grow before it scrolls: the modal may grow up to the app window
/// (`ui_theme::clamped_modal_max_size`), minus the window chrome above this content, the modal's
/// bottom margin and the footer. A page that fits keeps the dialog growing to show it whole
/// (no scroll bar on large screens, as before); only a page taller than the screen allows scrolls,
/// so its last controls and the footer stay reachable.
fn prefs_body_max_height(ui: &Ui, user_sized: bool) -> f32 {
    // Footer: prior item gap + 6 pt + 6 pt separator + item gap + 6 pt + 27 pt button row.
    let footer_h = 45.0 + 2.0 * ui.spacing().item_spacing.y;
    let area = ui.ctx().memory(|m| m.area_rect(ui.layer_id().id));
    let Some(area) = area.filter(|_| !user_sized) else {
        // Outside a window (tests, a plain panel), or a dialog the user resized: the height
        // it has now is the limit, and a taller page scrolls.
        return (ui.available_height() - footer_h).max(0.0);
    };
    // Title bar + inner margin above this content, as laid out on the previous frame.
    let chrome_above = (ui.max_rect().top() - area.top()).clamp(0.0, 80.0);
    // Bottom inner margin (10 pt) plus the 1 pt frame stroke.
    let chrome_below = 11.0;
    let max_win_h =
        ui_theme::modal::clamped_modal_max_size(ui_theme::modal::client_rect(ui.ctx())).y;
    let cap = max_win_h - chrome_above - chrome_below - footer_h;
    cap.max(0.0)
}

/// Renders a labeled numeric `DragValue` row with zero child `Ui` scopes and zero per-frame
/// number formatting or text shaping while idle; seamlessly hands off to native `egui::DragValue`
/// on hover, click, drag, or focus.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(crate) fn show_labeled_cached_drag<T: egui::emath::Numeric>(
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
        clip_offscreen_scroll_a11y(ui, &box_resp);
    }

    if ui.is_rect_visible(row_rect) {
        let painter = ui.painter();
        let lbl_col = if enabled {
            ui.visuals().text_color()
        } else {
            ui.visuals().widgets.noninteractive.fg_stroke.color
        };
        if let Some(lbl) = label_galley {
            painter.galley(lbl_rect.min, Arc::clone(lbl), lbl_col);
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

    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn show_drag(&mut self, ui: &mut Ui, min: f64, max: f64) -> egui::Response {
        match self {
            Self::Usize(v) => ui.add(
                egui::DragValue::new(*v)
                    .range((min as usize)..=(max as usize))
                    .speed(1.0),
            ),
            Self::U32(v) => ui.add(
                egui::DragValue::new(*v)
                    .range((min as u32)..=(max as u32))
                    .speed(1.0),
            ),
            Self::U64(v) => ui.add(
                egui::DragValue::new(*v)
                    .range((min as u64)..=(max as u64))
                    .speed(1.0),
            ),
        }
    }
}

enum GenCell<'a> {
    Check {
        id_salt: &'static str,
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
        /// Hover hint on the label (W22 D17), `None` for most rows.
        hint: Option<&'a str>,
    },
    LinkedCombo {
        label: Option<&'a Arc<Galley>>,
        selected_galley: Option<&'a Arc<Galley>>,
        options: [&'a str; 3],
        mode: &'a mut LinkedFilesMode,
        popup_id: egui::Id,
        max_opt_w: f32,
        opt_h: f32,
    },
}

const LINKED_MODES: [LinkedFilesMode; 3] = [
    LinkedFilesMode::Ask,
    LinkedFilesMode::Always,
    LinkedFilesMode::Never,
];

fn linked_mode_idx(mode: LinkedFilesMode) -> usize {
    match mode {
        LinkedFilesMode::Ask => 0,
        LinkedFilesMode::Always => 1,
        LinkedFilesMode::Never => 2,
    }
}

#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn push_gen_check(
    out: &mut Vec<egui::Shape>,
    wv: &egui::style::WidgetVisuals,
    cell_min: egui::Pos2,
    row_h: f32,
    icon_w: f32,
    icon_gap: f32,
    checked: bool,
    label: Option<&Arc<Galley>>,
) {
    let cy = cell_min.y + row_h * 0.5;
    let (box_cy, text_top) = match label {
        Some(g) => {
            let t_top = cy - g.size().y * 0.5;
            let b_cy = if g.rows.len() > 1 {
                let first_h = g.rows[0].rect().height();
                t_top + (first_h * 0.5).max(icon_w * 0.5)
            } else {
                cy
            };
            (b_cy, t_top)
        }
        None => (cy, cy),
    };
    let box_rect = egui::Rect::from_center_size(
        egui::pos2(cell_min.x + icon_w * 0.5, box_cy),
        Vec2::splat(icon_w),
    );
    out.push(egui::Shape::Rect(egui::epaint::RectShape::new(
        box_rect,
        wv.corner_radius,
        wv.bg_fill,
        wv.bg_stroke,
        egui::StrokeKind::Inside,
    )));
    if checked {
        let s = box_rect.shrink(3.0);
        out.push(egui::Shape::line_segment(
            [
                egui::pos2(s.min.x, s.center().y),
                egui::pos2(s.center().x - 1.0, s.max.y),
            ],
            wv.fg_stroke,
        ));
        out.push(egui::Shape::line_segment(
            [
                egui::pos2(s.center().x - 1.0, s.max.y),
                egui::pos2(s.max.x, s.min.y),
            ],
            wv.fg_stroke,
        ));
    }
    if let Some(g) = label {
        let text_pos = egui::pos2(cell_min.x + icon_w + icon_gap, text_top);
        out.push(egui::Shape::galley(
            text_pos,
            Arc::clone(g),
            wv.text_color(),
        ));
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_gen_check(
    painter: &egui::Painter,
    wv: &egui::style::WidgetVisuals,
    cell_min: egui::Pos2,
    row_h: f32,
    icon_w: f32,
    icon_gap: f32,
    checked: bool,
    label: Option<&Arc<Galley>>,
) {
    let mut tmp = Vec::with_capacity(4);
    push_gen_check(
        &mut tmp, wv, cell_min, row_h, icon_w, icon_gap, checked, label,
    );
    painter.extend(tmp);
}

#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn push_gen_drag(
    out: &mut Vec<egui::Shape>,
    wv: &egui::style::WidgetVisuals,
    lbl_col: Color32,
    hovered: bool,
    enabled: bool,
    palette: &theme::Palette,
    ppp: f32,
    cell_min: egui::Pos2,
    row_h: f32,
    interact_y: f32,
    gap_x: f32,
    box_sz: Vec2,
    label: Option<&Arc<Galley>>,
    num_galley: &Arc<Galley>,
) {
    let lbl_sz = label.map_or(Vec2::ZERO, |g| g.size());
    if let Some(lbl) = label {
        let lbl_y = cell_min.y + ((interact_y.max(lbl_sz.y) - lbl_sz.y) * 0.5).floor();
        out.push(egui::Shape::galley(
            egui::pos2(cell_min.x, lbl_y),
            Arc::clone(lbl),
            lbl_col,
        ));
    }
    let box_rect = egui::Rect::from_min_size(
        egui::pos2(
            cell_min.x + lbl_sz.x + gap_x,
            cell_min.y + (row_h - box_sz.y) * 0.5,
        ),
        box_sz,
    );
    push_cyber_well_box(out, box_rect, wv, hovered, enabled, palette, ppp);
    let text_pos = egui::pos2(
        box_rect.center().x - num_galley.size().x * 0.5,
        box_rect.center().y - num_galley.size().y * 0.5,
    );
    out.push(egui::Shape::galley(
        text_pos,
        Arc::clone(num_galley),
        wv.text_color(),
    ));
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_gen_drag(
    painter: &egui::Painter,
    wv: &egui::style::WidgetVisuals,
    lbl_col: Color32,
    hovered: bool,
    enabled: bool,
    palette: &theme::Palette,
    ppp: f32,
    cell_min: egui::Pos2,
    row_h: f32,
    interact_y: f32,
    gap_x: f32,
    box_sz: Vec2,
    label: Option<&Arc<Galley>>,
    num_galley: &Arc<Galley>,
) {
    let lbl_sz = label.map_or(Vec2::ZERO, |g| g.size());
    if let Some(lbl) = label {
        let lbl_y = cell_min.y + ((interact_y.max(lbl_sz.y) - lbl_sz.y) * 0.5).floor();
        painter.galley(egui::pos2(cell_min.x, lbl_y), Arc::clone(lbl), lbl_col);
    }
    let box_rect = egui::Rect::from_min_size(
        egui::pos2(
            cell_min.x + lbl_sz.x + gap_x,
            cell_min.y + (row_h - box_sz.y) * 0.5,
        ),
        box_sz,
    );
    paint_cyber_well_box(painter, box_rect, wv, hovered, enabled, palette, ppp);
    let text_pos = egui::pos2(
        box_rect.center().x - num_galley.size().x * 0.5,
        box_rect.center().y - num_galley.size().y * 0.5,
    );
    painter.galley(text_pos, Arc::clone(num_galley), wv.text_color());
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn push_gen_combo(
    out: &mut Vec<egui::Shape>,
    wv: &egui::style::WidgetVisuals,
    lbl_col: Color32,
    hovered: bool,
    enabled: bool,
    palette: &theme::Palette,
    ppp: f32,
    cell_min: egui::Pos2,
    row_h: f32,
    gap_x: f32,
    pad_x: f32,
    box_sz: Vec2,
    label: Option<&Arc<Galley>>,
    selected_galley: Option<&Arc<Galley>>,
) {
    let lbl_sz = label.map_or(Vec2::ZERO, |g| g.size());
    if let Some(lbl) = label {
        let lbl_y = cell_min.y + (row_h - lbl_sz.y) * 0.5;
        out.push(egui::Shape::galley(
            egui::pos2(cell_min.x, lbl_y),
            Arc::clone(lbl),
            lbl_col,
        ));
    }
    let box_rect = egui::Rect::from_min_size(
        egui::pos2(
            cell_min.x + lbl_sz.x + gap_x,
            cell_min.y + (row_h - box_sz.y) * 0.5,
        ),
        box_sz,
    );
    push_cyber_well_box(out, box_rect, wv, hovered, enabled, palette, ppp);
    if let Some(sel) = selected_galley {
        let pos = egui::pos2(
            box_rect.left() + pad_x,
            box_rect.center().y - sel.size().y * 0.5,
        );
        out.push(egui::Shape::galley(pos, Arc::clone(sel), wv.text_color()));
    }
    let cx = box_rect.right() - 10.0;
    let cy = box_rect.center().y;
    let chevron_stroke = egui::Stroke::new(1.25, wv.text_color());
    out.push(egui::Shape::line_segment(
        [egui::pos2(cx - 3.5, cy - 1.5), egui::pos2(cx, cy + 2.0)],
        chevron_stroke,
    ));
    out.push(egui::Shape::line_segment(
        [egui::pos2(cx, cy + 2.0), egui::pos2(cx + 3.5, cy - 1.5)],
        chevron_stroke,
    ));
}

#[allow(clippy::too_many_arguments)]
fn paint_gen_combo(
    painter: &egui::Painter,
    wv: &egui::style::WidgetVisuals,
    lbl_col: Color32,
    hovered: bool,
    enabled: bool,
    palette: &theme::Palette,
    ppp: f32,
    cell_min: egui::Pos2,
    row_h: f32,
    gap_x: f32,
    pad_x: f32,
    box_sz: Vec2,
    label: Option<&Arc<Galley>>,
    selected_galley: Option<&Arc<Galley>>,
) {
    let lbl_sz = label.map_or(Vec2::ZERO, |g| g.size());
    if let Some(lbl) = label {
        let lbl_y = cell_min.y + (row_h - lbl_sz.y) * 0.5;
        painter.galley(egui::pos2(cell_min.x, lbl_y), Arc::clone(lbl), lbl_col);
    }
    let box_rect = egui::Rect::from_min_size(
        egui::pos2(
            cell_min.x + lbl_sz.x + gap_x,
            cell_min.y + (row_h - box_sz.y) * 0.5,
        ),
        box_sz,
    );
    paint_cyber_well_box(painter, box_rect, wv, hovered, enabled, palette, ppp);
    if let Some(sel) = selected_galley {
        let pos = egui::pos2(
            box_rect.left() + pad_x,
            box_rect.center().y - sel.size().y * 0.5,
        );
        painter.galley(pos, Arc::clone(sel), wv.text_color());
    }
    let cx = box_rect.right() - 10.0;
    let cy = box_rect.center().y;
    let chevron_stroke = egui::Stroke::new(1.25, wv.text_color());
    painter.line_segment(
        [egui::pos2(cx - 3.5, cy - 1.5), egui::pos2(cx, cy + 2.0)],
        chevron_stroke,
    );
    painter.line_segment(
        [egui::pos2(cx, cy + 2.0), egui::pos2(cx + 3.5, cy - 1.5)],
        chevron_stroke,
    );
}

/// Shows the hover hint of every Drag row that has one, over its label (W22 D17).
fn show_gen_drag_hints<const ROWS: usize>(
    ui: &Ui,
    grid: &[[GenCell<'_>; 2]; ROWS],
    origin_of: impl Fn(usize, usize) -> egui::Pos2,
    interact_h: f32,
) {
    for (r, row) in grid.iter().enumerate() {
        for (c, cell) in row.iter().enumerate() {
            if let GenCell::Drag {
                slot,
                label: Some(lbl),
                hint: Some(hint),
                ..
            } = cell
            {
                let origin = origin_of(r, c);
                let sz = lbl.size();
                let y = origin.y + ((interact_h.max(sz.y) - sz.y) * 0.5).floor();
                let rect = egui::Rect::from_min_size(egui::pos2(origin.x, y), sz);
                let id = ui.scope_id().with(("pref_drag_hint", *slot));
                ui.interact(rect, id, Sense::hover()).on_hover_text(*hint);
            }
        }
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn show_two_col_general_group<const ROWS: usize>(
    ui: &mut Ui,
    palette: &theme::Palette,
    ppp: f32,
    fallback_click_pos: Option<egui::Pos2>,
    fallback_interact_pos: Option<egui::Pos2>,
    title_galley: Option<&Arc<Galley>>,
    active_drag_slot: &mut Option<usize>,
    pending_focus_slot: &mut Option<usize>,
    has_accesskit: bool,
    focused_id: Option<egui::Id>,
    popup_open: bool,
    shapes_buf: &mut Vec<egui::Shape>,
    clipped_out: &mut Option<(egui::Rect, egui::Pos2, Arc<Galley>, Color32)>,
    mut grid: [[GenCell<'_>; 2]; ROWS],
) {
    let spacing = ui.spacing();
    let pad = spacing.button_padding;
    let gap_x = spacing.item_spacing.x;
    let gap_y = spacing.item_spacing.y;
    let col_gap = 14.0_f32;
    let interact_sz = spacing.interact_size;
    let icon_w = spacing.icon_width;
    let icon_gap = spacing.icon_spacing;
    let outer_enabled = ui.is_enabled();

    let mut cell_sizes = [[Vec2::ZERO; 2]; ROWS];
    let mut box_sizes = [[Vec2::ZERO; 2]; ROWS];
    let mut row_hs = [0.0_f32; ROWS];
    let mut col0_nat = 0.0_f32;
    let mut col1_nat = 0.0_f32;

    for (r, row) in grid.iter().enumerate() {
        for (c, cell) in row.iter().enumerate() {
            let (sz, bsz) = match cell {
                GenCell::Check { label, .. } => {
                    let g_sz = label.map_or(Vec2::ZERO, |g| g.size());
                    (
                        Vec2::new(
                            icon_w + icon_gap + g_sz.x,
                            g_sz.y.max(icon_w).max(interact_sz.y),
                        ),
                        Vec2::ZERO,
                    )
                }
                GenCell::Drag {
                    label, num_galley, ..
                } => {
                    let lbl_sz = label.map_or(Vec2::ZERO, |g| g.size());
                    let bsz = Vec2::new(
                        (num_galley.size().x + pad.x * 2.0).max(interact_sz.x),
                        (num_galley.size().y + pad.y * 2.0).max(interact_sz.y),
                    );
                    (
                        Vec2::new(lbl_sz.x + gap_x + bsz.x, bsz.y.max(lbl_sz.y)),
                        bsz,
                    )
                }
                GenCell::LinkedCombo {
                    label,
                    max_opt_w,
                    opt_h,
                    ..
                } => {
                    let lbl_sz = label.map_or(Vec2::ZERO, |g| g.size());
                    let bw = (*max_opt_w + pad.x * 2.0 + 18.0).max(96.0);
                    let bh = (*opt_h + pad.y * 2.0).max(interact_sz.y);
                    let bsz = Vec2::new(bw, bh);
                    (
                        Vec2::new(lbl_sz.x + gap_x + bsz.x, bsz.y.max(lbl_sz.y)),
                        bsz,
                    )
                }
            };
            cell_sizes[r][c] = sz;
            box_sizes[r][c] = bsz;
            row_hs[r] = row_hs[r].max(sz.y);
            if c == 0 {
                col0_nat = col0_nat.max(sz.x);
            } else {
                col1_nat = col1_nat.max(sz.x);
            }
        }
    }

    let title_w = title_galley.map_or(0.0, |g| g.size().x);
    let title_h = title_galley.map_or(14.0, |g| g.size().y.clamp(12.0, 32.0));
    let top_pad = (title_h + 4.0).ceil();

    let avail = ui.available_rect_before_wrap();
    let sizing = ui.is_sizing_pass() || !avail.right().is_finite();
    // A sizing pass (egui runs one when a resize drag starts) asks for the narrowest layout:
    // report the stacked width so the user can drag the dialog down to its minimum size.
    let stacked = sizing || col0_nat + col_gap + col1_nat + 16.0 > avail.width();
    let mut row_ys_rel = [0.0_f32; ROWS];
    let mut inner_h = 0.0_f32;
    for r in 0..ROWS {
        if r > 0 {
            inner_h += gap_y;
        }
        row_ys_rel[r] = inner_h;
        inner_h += row_hs[r];
        if stacked {
            inner_h += row_hs[r] + gap_y;
        }
    }
    let min_inner_w = title_w.max(if stacked {
        col0_nat.max(col1_nat)
    } else {
        col0_nat + col_gap + col1_nat
    });
    let outer_w = if sizing {
        min_inner_w + 16.0
    } else {
        avail.width().max(min_inner_w + 16.0)
    };
    let free = outer_w - 16.0 - col_gap;
    let col0_w = (free * 0.5).min(free - col1_nat).max(col0_nat);
    let outer_size = Vec2::new(outer_w, top_pad + inner_h + 8.0);
    let col0_off = 8.0_f32;
    let col1_off = 8.0 + col0_w + col_gap;

    let cell_origin = |outer_min: egui::Pos2, r: usize, c: usize| -> egui::Pos2 {
        egui::pos2(
            outer_min.x
                + if c == 0 || stacked {
                    col0_off
                } else {
                    col1_off
                },
            outer_min.y
                + top_pad
                + row_ys_rel[r]
                + if c == 1 && stacked {
                    row_hs[r] + gap_y
                } else {
                    0.0
                },
        )
    };

    if !has_accesskit && active_drag_slot.is_none() && !popup_open {
        let (outer_rect, group_resp) = ui.allocate_exact_size(outer_size, Sense::click_and_drag());
        let hover_pos = group_resp.hover_pos();
        let pointer_pos = group_resp.interact_pointer_pos();
        let act_pos_click = hover_pos.or(pointer_pos).or(fallback_interact_pos);
        let clicked = group_resp.clicked()
            || (!group_resp.dragged()
                && fallback_click_pos.is_some_and(|pos| {
                    outer_rect.contains(pos)
                        && ui.clip_rect().contains(pos)
                        && ui.ctx().layer_id_at(pos) == Some(ui.layer_id())
                }));
        let dragging = group_resp.dragged() || group_resp.is_pointer_button_down_on();
        let drag_delta = if dragging {
            group_resp.drag_delta()
        } else {
            Vec2::ZERO
        };

        let mut hovered_rc: Option<(usize, usize)> = None;
        if let Some(pos) = hover_pos {
            for r in 0..ROWS {
                for c in 0..2 {
                    let origin = cell_origin(outer_rect.min, r, c);
                    if pos.y < origin.y || pos.y > origin.y + row_hs[r] {
                        continue;
                    }
                    let rh = row_hs[r];
                    let bsz = box_sizes[r][c];
                    let hit = match &grid[r][c] {
                        GenCell::Check { enabled, .. } => {
                            *enabled
                                && outer_enabled
                                && pos.x >= origin.x
                                && pos.x <= origin.x + cell_sizes[r][c].x
                        }
                        GenCell::Drag { label, enabled, .. } => {
                            let lbl_w = label.map_or(0.0, |g| g.size().x);
                            let box_rect = egui::Rect::from_min_size(
                                egui::pos2(origin.x + lbl_w + gap_x, origin.y + (rh - bsz.y) * 0.5),
                                bsz,
                            );
                            *enabled && outer_enabled && box_rect.contains(pos)
                        }
                        GenCell::LinkedCombo { label, .. } => {
                            let lbl_w = label.map_or(0.0, |g| g.size().x);
                            let box_rect = egui::Rect::from_min_size(
                                egui::pos2(origin.x + lbl_w + gap_x, origin.y + (rh - bsz.y) * 0.5),
                                bsz,
                            );
                            outer_enabled && box_rect.contains(pos)
                        }
                    };
                    if hit {
                        hovered_rc = Some((r, c));
                        break;
                    }
                }
                if hovered_rc.is_some() {
                    break;
                }
            }
        }

        if let Some((hr, hc)) = hovered_rc
            && let GenCell::Drag { slot, .. } = &grid[hr][hc]
        {
            *active_drag_slot = Some(*slot);
            ui.ctx().request_repaint();
        }

        if clicked || dragging {
            let act_pos = if clicked {
                act_pos_click
            } else {
                hover_pos.or(pointer_pos)
            };
            if let Some(pos) = act_pos {
                for r in 0..ROWS {
                    for c in 0..2 {
                        let origin = cell_origin(outer_rect.min, r, c);
                        if pos.y < origin.y || pos.y > origin.y + row_hs[r] {
                            continue;
                        }
                        let rh = row_hs[r];
                        let bsz = box_sizes[r][c];
                        let sz_c = cell_sizes[r][c];
                        match &mut grid[r][c] {
                            GenCell::Check {
                                checked, enabled, ..
                            } => {
                                if clicked
                                    && *enabled
                                    && outer_enabled
                                    && pos.x >= origin.x
                                    && pos.x <= origin.x + sz_c.x
                                {
                                    **checked = !**checked;
                                }
                            }
                            GenCell::Drag {
                                slot,
                                label,
                                target,
                                min_f64,
                                max_f64,
                                enabled,
                                ..
                            } => {
                                let lbl_w = label.map_or(0.0, |g| g.size().x);
                                let box_rect = egui::Rect::from_min_size(
                                    egui::pos2(
                                        origin.x + lbl_w + gap_x,
                                        origin.y + (rh - bsz.y) * 0.5,
                                    ),
                                    bsz,
                                );
                                if *enabled && outer_enabled && box_rect.contains(pos) {
                                    *active_drag_slot = Some(*slot);
                                    if clicked {
                                        *pending_focus_slot = Some(*slot);
                                    }
                                    if dragging {
                                        let delta = f64::from(drag_delta.x - drag_delta.y);
                                        if delta != 0.0 {
                                            let box_id =
                                                ui.scope_id().with(("pref_drag_box", *slot));
                                            let base = target.as_u64() as f64;
                                            let precise = ui
                                                .data_mut(|d| d.get_temp::<f64>(box_id))
                                                .unwrap_or(base)
                                                + delta;
                                            ui.data_mut(|d| d.insert_temp::<f64>(box_id, precise));
                                            target.set_clamped(precise, *min_f64, *max_f64);
                                        }
                                    }
                                    ui.ctx().request_repaint();
                                }
                            }
                            GenCell::LinkedCombo {
                                label, popup_id, ..
                            } => {
                                let lbl_w = label.map_or(0.0, |g| g.size().x);
                                let box_rect = egui::Rect::from_min_size(
                                    egui::pos2(
                                        origin.x + lbl_w + gap_x,
                                        origin.y + (rh - bsz.y) * 0.5,
                                    ),
                                    bsz,
                                );
                                if clicked && outer_enabled && box_rect.contains(pos) {
                                    Popup::open_id(ui.ctx(), *popup_id);
                                    ui.ctx().request_repaint();
                                }
                            }
                        }
                    }
                }
            }
        }

        if ui.is_rect_visible(outer_rect) {
            let visuals = ui.visuals();
            *clipped_out =
                push_cyber_card_shell_and_title(shapes_buf, outer_rect, palette, title_galley, ppp);
            let text_enabled = visuals.text_color();
            let w_inactive = &visuals.widgets.inactive;
            let w_hovered = &visuals.widgets.hovered;
            let w_disabled = &visuals.widgets.noninteractive;
            let text_disabled = w_disabled.fg_stroke.color;

            for (r, row) in grid.iter().enumerate() {
                for (c, cell) in row.iter().enumerate() {
                    let origin = cell_origin(outer_rect.min, r, c);
                    let rh = row_hs[r];
                    let bsz = box_sizes[r][c];
                    let is_hov = hovered_rc == Some((r, c));
                    match cell {
                        GenCell::Check {
                            label,
                            checked,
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
                            push_gen_check(
                                shapes_buf, wv, origin, rh, icon_w, icon_gap, **checked, *label,
                            );
                        }
                        GenCell::Drag {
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
                            push_gen_drag(
                                shapes_buf,
                                wv,
                                if eff_en { text_enabled } else { text_disabled },
                                is_hov,
                                eff_en,
                                palette,
                                ppp,
                                origin,
                                rh,
                                interact_sz.y,
                                gap_x,
                                bsz,
                                *label,
                                num_galley,
                            );
                        }
                        GenCell::LinkedCombo {
                            label,
                            selected_galley,
                            ..
                        } => {
                            let wv = if !outer_enabled {
                                w_disabled
                            } else if is_hov {
                                w_hovered
                            } else {
                                w_inactive
                            };
                            push_gen_combo(
                                shapes_buf,
                                wv,
                                if outer_enabled {
                                    text_enabled
                                } else {
                                    text_disabled
                                },
                                is_hov,
                                outer_enabled,
                                palette,
                                ppp,
                                origin,
                                rh,
                                gap_x,
                                pad.x,
                                bsz,
                                *label,
                                *selected_galley,
                            );
                        }
                    }
                }
            }
        }
        show_gen_drag_hints(
            ui,
            &grid,
            |r, c| cell_origin(outer_rect.min, r, c),
            interact_sz.y,
        );
        return;
    }

    // AccessKit / interactive handoff path: flush any fast-path group shapes first so paint order
    // stays identical if Group 1 used fast path while Group 2 falls back to AccessKit/popup path.
    if !shapes_buf.is_empty() {
        ui.painter().extend(shapes_buf.drain(..));
    }
    let (_, outer_rect) = ui.allocate_space(outer_size);
    if ui.is_rect_visible(outer_rect) {
        paint_cyber_card_shell_and_title(ui.painter(), outer_rect, palette, title_galley, ppp);
    }
    for (r, row) in grid.iter_mut().enumerate() {
        for (c, cell) in row.iter_mut().enumerate() {
            let origin = cell_origin(outer_rect.min, r, c);
            let rh = row_hs[r];
            let bsz = box_sizes[r][c];
            let sz_c = cell_sizes[r][c];
            match cell {
                GenCell::Check {
                    id_salt,
                    label,
                    checked,
                    enabled,
                } => {
                    let eff_en = *enabled && outer_enabled;
                    let rect = egui::Rect::from_min_size(origin, sz_c);
                    let id = ui.scope_id().with(("pref_gen_chk", *id_salt));
                    let resp = ui.interact(rect, id, Sense::click());
                    if eff_en && resp.clicked() {
                        **checked = !**checked;
                    }
                    if let Some(g) = label
                        && (has_accesskit || resp.clicked() || resp.gained_focus())
                    {
                        resp.widget_info(|| {
                            egui::WidgetInfo::selected(
                                egui::Role::CheckBox,
                                eff_en,
                                **checked,
                                g.text(),
                            )
                        });
                    }
                    if ui.is_rect_visible(rect) {
                        let wv = if eff_en {
                            ui.style().interact(&resp)
                        } else {
                            &ui.visuals().widgets.noninteractive
                        };
                        paint_gen_check(
                            ui.painter(),
                            wv,
                            origin,
                            rh,
                            icon_w,
                            icon_gap,
                            **checked,
                            *label,
                        );
                    }
                }
                GenCell::Drag {
                    slot,
                    label,
                    num_galley,
                    target,
                    min_f64,
                    max_f64,
                    enabled,
                    ..
                } => {
                    let eff_en = *enabled && outer_enabled;
                    let lbl_sz = label.map_or(Vec2::ZERO, |g| g.size());
                    let lbl_y = origin.y + ((interact_sz.y.max(lbl_sz.y) - lbl_sz.y) * 0.5).floor();
                    let lbl_rect = egui::Rect::from_min_size(egui::pos2(origin.x, lbl_y), lbl_sz);
                    let box_rect = egui::Rect::from_min_size(
                        egui::pos2(origin.x + lbl_sz.x + gap_x, origin.y + (rh - bsz.y) * 0.5),
                        bsz,
                    );

                    if *active_drag_slot == Some(*slot) && eff_en {
                        if let Some(lbl) = label {
                            ui.painter().galley(
                                lbl_rect.min,
                                Arc::clone(lbl),
                                ui.visuals().text_color(),
                            );
                        }
                        let mut edit_rect = box_rect;
                        edit_rect.max.x = (box_rect.min.x + 80.0).max(box_rect.max.x);
                        let mut child = ui.new_child(
                            egui::UiBuilder::new()
                                .max_rect(edit_rect)
                                .layout(egui::Layout::left_to_right(egui::Align::Center)),
                        );
                        let mut resp = target.show_drag(&mut child, *min_f64, *max_f64);
                        if has_accesskit && let Some(lbl) = label {
                            let lbl_id = ui.scope_id().with(("pref_drag_lbl", *slot));
                            let lbl_r = ui.interact(lbl_rect, lbl_id, Sense::hover());
                            lbl_r.widget_info(|| {
                                egui::WidgetInfo::labeled(egui::Role::Label, eff_en, lbl.text())
                            });
                            resp = resp.labelled_by(lbl_id);
                        }
                        if *pending_focus_slot == Some(*slot) {
                            *pending_focus_slot = None;
                            resp.request_focus();
                            ui.ctx().request_repaint();
                        }
                        let has_focus = resp.has_focus()
                            || resp.gained_focus()
                            || ui.memory(|mem| mem.has_focus(resp.id));
                        let pointer_over = resp.hovered() || ui.rect_contains_pointer(resp.rect);
                        if !pointer_over
                            && !resp.dragged()
                            && !resp.clicked()
                            && !has_focus
                            && *active_drag_slot == Some(*slot)
                        {
                            *active_drag_slot = None;
                        }
                        continue;
                    }

                    let box_id = ui.scope_id().with(("pref_drag_box", *slot));
                    let box_resp = ui.interact(box_rect, box_id, Sense::click_and_drag());
                    let val_f64 = target.as_u64() as f64;
                    if has_accesskit || box_resp.clicked() || box_resp.gained_focus() {
                        box_resp.widget_info(|| egui::WidgetInfo::drag_value(eff_en, val_f64));
                    }
                    if has_accesskit {
                        let lbl_id = label.map(|lbl| {
                            let id = ui.scope_id().with(("pref_drag_lbl", *slot));
                            let lbl_resp = ui.interact(lbl_rect, id, Sense::hover());
                            lbl_resp.widget_info(|| {
                                egui::WidgetInfo::labeled(egui::Role::Label, eff_en, lbl.text())
                            });
                            id
                        });
                        ui.ctx().accesskit_node_builder(box_id, |builder| {
                            use egui::accesskit::Action;
                            if let Some(id) = lbl_id {
                                builder.clear_label();
                                builder.push_labelled_by(id.accesskit_id());
                            }
                            builder.set_min_numeric_value(*min_f64);
                            builder.set_max_numeric_value(*max_f64);
                            builder.set_numeric_value_step(1.0);
                            builder.add_action(Action::SetValue);
                            if val_f64 < *max_f64 {
                                builder.add_action(Action::Increment);
                            }
                            if val_f64 > *min_f64 {
                                builder.add_action(Action::Decrement);
                            }
                            builder.set_value(num_galley.text());
                        });
                    }

                    if ui.is_rect_visible(box_rect.union(lbl_rect)) {
                        let wv = if eff_en {
                            ui.style().interact(&box_resp)
                        } else {
                            &ui.visuals().widgets.noninteractive
                        };
                        let lbl_col = if eff_en {
                            ui.visuals().text_color()
                        } else {
                            ui.visuals().widgets.noninteractive.fg_stroke.color
                        };
                        paint_gen_drag(
                            ui.painter(),
                            wv,
                            lbl_col,
                            box_resp.hovered(),
                            eff_en,
                            palette,
                            ppp,
                            origin,
                            rh,
                            interact_sz.y,
                            gap_x,
                            bsz,
                            *label,
                            num_galley,
                        );
                    }

                    if eff_en {
                        let box_has_focus = focused_id == Some(box_id);
                        if has_accesskit || box_has_focus {
                            let mut next_val = val_f64;
                            let mut changed = false;
                            ui.input_mut(|input| {
                                if has_accesskit {
                                    use egui::accesskit::{Action, ActionData};
                                    let delta = input
                                        .num_accesskit_action_requests(box_id, Action::Increment)
                                        as f64
                                        - input.num_accesskit_action_requests(
                                            box_id,
                                            Action::Decrement,
                                        ) as f64;
                                    if delta != 0.0 {
                                        next_val += delta;
                                        changed = true;
                                    }
                                    for req in
                                        input.accesskit_action_requests(box_id, Action::SetValue)
                                    {
                                        if let Some(ActionData::NumericValue(v)) = req.data {
                                            next_val = v;
                                            changed = true;
                                        }
                                    }
                                }
                                if box_has_focus {
                                    let key_delta = input.count_and_consume_key(
                                        egui::Modifiers::NONE,
                                        egui::Key::ArrowUp,
                                    ) as f64
                                        - input.count_and_consume_key(
                                            egui::Modifiers::NONE,
                                            egui::Key::ArrowDown,
                                        ) as f64;
                                    if key_delta != 0.0 {
                                        next_val += key_delta;
                                        changed = true;
                                    }
                                }
                            });
                            if changed {
                                target.set_clamped(next_val, *min_f64, *max_f64);
                            }
                        }

                        if box_resp.dragged() || box_resp.is_pointer_button_down_on() {
                            let mdelta = box_resp.drag_delta();
                            let delta = f64::from(mdelta.x - mdelta.y);
                            if delta != 0.0 {
                                let precise = ui
                                    .data_mut(|d| d.get_temp::<f64>(box_id))
                                    .unwrap_or(val_f64)
                                    + delta;
                                ui.data_mut(|d| d.insert_temp::<f64>(box_id, precise));
                                target.set_clamped(precise, *min_f64, *max_f64);
                            }
                        } else {
                            if box_resp.drag_stopped() {
                                ui.data_mut(|d| d.remove::<f64>(box_id));
                            }
                            if box_resp.clicked() || box_has_focus {
                                *active_drag_slot = Some(*slot);
                                *pending_focus_slot = Some(*slot);
                                ui.ctx().request_repaint();
                            } else if box_resp.hovered() {
                                *active_drag_slot = Some(*slot);
                            }
                        }
                    }
                }
                GenCell::LinkedCombo {
                    label,
                    selected_galley,
                    options,
                    mode,
                    popup_id,
                    ..
                } => {
                    let lbl_sz = label.map_or(Vec2::ZERO, |g| g.size());
                    let lbl_rect = egui::Rect::from_min_size(
                        egui::pos2(origin.x, origin.y + (rh - lbl_sz.y) * 0.5),
                        lbl_sz,
                    );
                    let box_rect = egui::Rect::from_min_size(
                        egui::pos2(origin.x + lbl_sz.x + gap_x, origin.y + (rh - bsz.y) * 0.5),
                        bsz,
                    );
                    let combo_id = ui.scope_id().with("pref_linked_combo");
                    let combo_resp = ui.interact(box_rect, combo_id, Sense::click());
                    let cur_txt = selected_galley.map_or("", |g| g.text());
                    if has_accesskit || combo_resp.clicked() || combo_resp.gained_focus() {
                        combo_resp.widget_info(|| {
                            egui::WidgetInfo::labeled(egui::Role::ComboBox, outer_enabled, cur_txt)
                        });
                    }
                    if has_accesskit {
                        let lbl_id = label.map(|lbl| {
                            let id = ui.scope_id().with("pref_linked_lbl");
                            let r = ui.interact(lbl_rect, id, Sense::hover());
                            r.widget_info(|| {
                                egui::WidgetInfo::labeled(
                                    egui::Role::Label,
                                    outer_enabled,
                                    lbl.text(),
                                )
                            });
                            id
                        });
                        ui.ctx().accesskit_node_builder(combo_id, |builder| {
                            if let Some(id) = lbl_id {
                                builder.clear_label();
                                builder.push_labelled_by(id.accesskit_id());
                            }
                            builder.set_value(cur_txt);
                        });
                    }

                    if ui.is_rect_visible(box_rect.union(lbl_rect)) {
                        let wv = if outer_enabled {
                            ui.style().interact(&combo_resp)
                        } else {
                            &ui.visuals().widgets.noninteractive
                        };
                        let lbl_col = if outer_enabled {
                            ui.visuals().text_color()
                        } else {
                            ui.visuals().widgets.noninteractive.fg_stroke.color
                        };
                        paint_gen_combo(
                            ui.painter(),
                            wv,
                            lbl_col,
                            combo_resp.hovered(),
                            outer_enabled,
                            palette,
                            ppp,
                            origin,
                            rh,
                            gap_x,
                            pad.x,
                            bsz,
                            *label,
                            *selected_galley,
                        );
                    }
                    if outer_enabled {
                        Popup::menu(&combo_resp)
                            .id(*popup_id)
                            .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
                            .show(|ui| {
                                for (opt_idx, opt_txt) in options.iter().enumerate() {
                                    if ui
                                        .selectable_label(**mode == LINKED_MODES[opt_idx], *opt_txt)
                                        .clicked()
                                    {
                                        **mode = LINKED_MODES[opt_idx];
                                        Popup::close_id(ui.ctx(), *popup_id);
                                    }
                                }
                            });
                        if popup_open && !Popup::is_id_open(ui.ctx(), *popup_id) {
                            ui.ctx().request_repaint();
                        }
                    }
                }
            }
        }
    }
    show_gen_drag_hints(
        ui,
        &grid,
        |r, c| cell_origin(outer_rect.min, r, c),
        interact_sz.y,
    );
    if has_accesskit
        && let Some(title_g) = title_galley
        && !title_g.text().is_empty()
    {
        let title_h = title_g.size().y.clamp(12.0, 32.0);
        let title_a11y_rect = egui::Rect::from_min_size(
            egui::pos2(outer_rect.left() + 14.0, outer_rect.top() + 2.0),
            Vec2::new(
                (title_g.size().x).min((outer_rect.width() - 20.0).max(0.0)),
                title_h,
            ),
        );
        ui.interact(
            title_a11y_rect,
            ui.scope_id().with(("cyber_card_title", title_g.text())),
            Sense::hover(),
        )
        .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, title_g.text()));
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn show_general_page(
    ui: &mut Ui,
    state: &mut PreferencesDialogState,
    settings: &mut AppSettings,
    commands: &mut CommandRegistry,
    palette: &theme::Palette,
    ppp: f32,
    catalog: &Catalog,
    has_accesskit: bool,
    any_popup_open: bool,
) -> bool {
    let focused_id = if has_accesskit || state.active_drag_slot.is_some() {
        ui.memory(egui::Memory::focused)
    } else {
        None
    };
    let linked_popup_id = ui.make_persistent_id("prefs_gen_linked_popup");
    let linked_popup_open = any_popup_open && Popup::is_id_open(ui.ctx(), linked_popup_id);
    let (fallback_click_pos, fallback_interact_pos) =
        if !has_accesskit && state.active_drag_slot.is_none() {
            ui.input(|i| {
                let ip = i.pointer.interact_pos();
                (i.pointer.primary_clicked().then_some(ip).flatten(), ip)
            })
        } else {
            (None, None)
        };

    // W22 D17: "Minimum undo steps" hint with the current value; formatted only when the
    // value or the locale changes, so idle frames stay allocation-free.
    let undo_key = (settings.general.undo_levels, catalog.locale());
    if state.chrome_cache.undo_hint_key != Some(undo_key) {
        let n = settings.general.undo_levels.to_string();
        let hint = &mut state.chrome_cache.undo_hint;
        if !catalog.format_into("prefs-undo-levels-hint", &[("count", &n)], hint) {
            hint.clear();
            hint.push_str("Always keeps at least ");
            hint.push_str(&n);
            hint.push_str(" steps; keeps more while within the memory limit.");
        }
        state.chrome_cache.undo_hint_key = Some(undo_key);
    }

    let ChromeGalleyCache {
        ref mut num_galleys,
        ref mut shapes_buf,
        ref general_heading,
        ref undo_label,
        ref undo_hint,
        ref undo_memory_label,
        ref max_recent_label,
        ref autoload_linked_label,
        ref linked_galleys,
        ref update_check,
        ref save_ui_state,
        ref autosave_heading,
        ref autosave_enabled,
        ref autosave_interval_label,
        ref autosave_keep_label,
        ref autosave_max_age_label,
        ref autosave_on_every_change,
        ref autosave_backup_enabled,
        ref import_btn,
        ..
    } = state.chrome_cache;

    let g_undo = ChromeGalleyCache::numeric_galley_in_slots(
        num_galleys,
        ui,
        0,
        u64::from(settings.general.undo_levels),
        false,
    );
    let g_mem = ChromeGalleyCache::numeric_galley_in_slots(
        num_galleys,
        ui,
        1,
        u64::from(settings.general.undo_memory_mb),
        false,
    );
    let g_rec = ChromeGalleyCache::numeric_galley_in_slots(
        num_galleys,
        ui,
        2,
        u64::from(settings.general.max_recent_files),
        false,
    );
    let g_int = ChromeGalleyCache::numeric_galley_in_slots(
        num_galleys,
        ui,
        3,
        settings.autosave.interval_seconds,
        false,
    );
    let g_keep = ChromeGalleyCache::numeric_galley_in_slots(
        num_galleys,
        ui,
        4,
        settings.autosave.keep_count as u64,
        false,
    );
    let g_age = ChromeGalleyCache::numeric_galley_in_slots(
        num_galleys,
        ui,
        5,
        u64::from(settings.autosave.max_age_days),
        false,
    );

    let linked_idx = linked_mode_idx(settings.general.autoload_linked_files);
    let (linked_sel_g, linked_opts, linked_max_w, linked_opt_h) = linked_galleys.as_ref().map_or(
        (None, ["Ask", "Always", "Never"], 48.0_f32, 18.0_f32),
        |gs| {
            let max_w = gs[0].size().x.max(gs[1].size().x).max(gs[2].size().x);
            let max_h = gs[0].size().y.max(gs[1].size().y).max(gs[2].size().y);
            (
                Some(&gs[linked_idx]),
                [gs[0].text(), gs[1].text(), gs[2].text()],
                max_w,
                max_h,
            )
        },
    );

    let group1 = [
        [
            GenCell::Drag {
                slot: 0,
                label: undo_label.as_ref(),
                num_galley: g_undo,
                target: NumericTarget::U32(&mut settings.general.undo_levels),
                min_f64: 10.0,
                max_f64: 10_000.0,
                enabled: true,
                hint: Some(undo_hint.as_str()),
            },
            GenCell::Drag {
                slot: 1,
                label: undo_memory_label.as_ref(),
                num_galley: g_mem,
                target: NumericTarget::U32(&mut settings.general.undo_memory_mb),
                min_f64: 16.0,
                max_f64: 4096.0,
                enabled: true,
                hint: None,
            },
        ],
        [
            GenCell::Drag {
                slot: 2,
                label: max_recent_label.as_ref(),
                num_galley: g_rec,
                target: NumericTarget::U32(&mut settings.general.max_recent_files),
                min_f64: f64::from(MIN_RECENT_FILES),
                max_f64: f64::from(MAX_RECENT_FILES),
                enabled: true,
                hint: None,
            },
            GenCell::LinkedCombo {
                label: autoload_linked_label.as_ref(),
                selected_galley: linked_sel_g,
                options: linked_opts,
                mode: &mut settings.general.autoload_linked_files,
                popup_id: linked_popup_id,
                max_opt_w: linked_max_w,
                opt_h: linked_opt_h,
            },
        ],
        [
            GenCell::Check {
                id_salt: "update_chk",
                label: update_check.as_ref(),
                checked: &mut settings.general.check_for_updates,
                enabled: true,
            },
            GenCell::Check {
                id_salt: "save_ui_state",
                label: save_ui_state.as_ref(),
                checked: &mut settings.general.save_ui_state_in_script,
                enabled: true,
            },
        ],
    ];

    shapes_buf.clear();
    let mut clipped1 = None;
    let mut clipped2 = None;
    show_two_col_general_group(
        ui,
        palette,
        ppp,
        fallback_click_pos,
        fallback_interact_pos,
        general_heading.as_ref(),
        &mut state.active_drag_slot,
        &mut state.pending_drag_focus_slot,
        has_accesskit,
        focused_id,
        linked_popup_open,
        shapes_buf,
        &mut clipped1,
        group1,
    );

    ui.add_space(4.0);

    let as_en = settings.autosave.enabled;
    let interval_en = as_en && !settings.autosave.on_every_change;
    let group2 = [
        [
            GenCell::Check {
                id_salt: "autosave_en",
                label: autosave_enabled.as_ref(),
                checked: &mut settings.autosave.enabled,
                enabled: true,
            },
            GenCell::Drag {
                slot: 3,
                label: autosave_interval_label.as_ref(),
                num_galley: g_int,
                target: NumericTarget::U64(&mut settings.autosave.interval_seconds),
                min_f64: f64::from(MIN_AUTOSAVE_INTERVAL_SECS),
                max_f64: f64::from(MAX_AUTOSAVE_INTERVAL_SECS),
                enabled: interval_en,
                hint: None,
            },
        ],
        [
            GenCell::Drag {
                slot: 4,
                label: autosave_keep_label.as_ref(),
                num_galley: g_keep,
                target: NumericTarget::Usize(&mut settings.autosave.keep_count),
                min_f64: f64::from(MIN_AUTOSAVE_KEEP),
                max_f64: f64::from(MAX_AUTOSAVE_KEEP),
                enabled: as_en,
                hint: None,
            },
            GenCell::Drag {
                slot: 5,
                label: autosave_max_age_label.as_ref(),
                num_galley: g_age,
                target: NumericTarget::U32(&mut settings.autosave.max_age_days),
                min_f64: 0.0,
                max_f64: f64::from(MAX_AUTOSAVE_AGE_DAYS),
                enabled: as_en,
                hint: None,
            },
        ],
        [
            GenCell::Check {
                id_salt: "autosave_every",
                label: autosave_on_every_change.as_ref(),
                checked: &mut settings.autosave.on_every_change,
                enabled: as_en,
            },
            GenCell::Check {
                id_salt: "autosave_backup",
                label: autosave_backup_enabled.as_ref(),
                checked: &mut settings.autosave.backup_enabled,
                enabled: true,
            },
        ],
    ];

    show_two_col_general_group(
        ui,
        palette,
        ppp,
        fallback_click_pos,
        fallback_interact_pos,
        autosave_heading.as_ref(),
        &mut state.active_drag_slot,
        &mut state.pending_drag_focus_slot,
        has_accesskit,
        focused_id,
        false,
        shapes_buf,
        &mut clipped2,
        group2,
    );
    if !shapes_buf.is_empty() || clipped1.is_some() || clipped2.is_some() {
        let painter = ui.painter();
        if !shapes_buf.is_empty() {
            painter.extend(shapes_buf.drain(..));
        }
        let base_clip = painter.clip_rect();
        for (clip, pos, g, col) in [clipped1, clipped2].into_iter().flatten() {
            painter
                .with_clip_rect(base_clip.intersect(clip))
                .galley(pos, g, col);
        }
    }

    ui.add_space(4.0);
    let import_clicked = import_btn
        .as_ref()
        .is_some_and(|g| fast_button_a11y(ui, g, has_accesskit));
    let mut imported_without_conflicts = false;
    if import_clicked {
        match conflict::scan_and_prepare_aegisub_import(
            &state.aegisub_config_path,
            settings,
            commands,
            catalog,
        ) {
            Ok((Some(pending), _)) => {
                state.pending_aegisub_import = Some(pending);
            }
            Ok((None, msg)) => {
                state.hotkey_editor.invalidate_cache();
                state.import_status = Some(msg);
                imported_without_conflicts = true;
            }
            Err(err) => {
                state.import_status = Some(err);
            }
        }
    }
    if let Some(ref st) = state.import_status {
        ui.label(st);
    }
    imported_without_conflicts
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(crate) fn show_cached_hh_mm_row(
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
    let enabled = ui.is_enabled();

    if enabled && (*active_slot == Some(slot_h) || *active_slot == Some(slot_m)) {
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
    if has_accesskit || h_resp.clicked() || m_resp.clicked() {
        h_resp.widget_info(|| egui::WidgetInfo::drag_value(enabled, f64::from(hh)));
        m_resp.widget_info(|| egui::WidgetInfo::drag_value(enabled, f64::from(mm)));
    }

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
        let lbl_col = if enabled {
            ui.visuals().text_color()
        } else {
            ui.visuals().widgets.noninteractive.fg_stroke.color
        };
        painter.galley(lbl_pos, Arc::clone(label), lbl_col);
        let hv = if enabled {
            ui.style().interact(&h_resp)
        } else {
            &ui.visuals().widgets.noninteractive
        };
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
        painter.galley(colon_pos, Arc::clone(colon), lbl_col);
        let mv = if enabled {
            ui.style().interact(&m_resp)
        } else {
            &ui.visuals().widgets.noninteractive
        };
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

    if enabled {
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
    }

    *minutes = (hh.min(23) * 60 + mm.min(59)).min(1_439);
    *minutes != before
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

pub(crate) fn show_cached_tint_row(
    ui: &mut Ui,
    (id_salt, popup_id): (&str, egui::Id),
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
    clip_offscreen_scroll_a11y(ui, &chk_resp);
    if chk_resp.clicked() {
        active = !active;
        *color_opt = if active { Some(default_rgba) } else { None };
    }

    let swatch_id = ui.scope_id().with(("pref_tint_swatch", id_salt));
    let swatch_resp = ui.interact(swatch_rect, swatch_id, Sense::click());
    clip_offscreen_scroll_a11y(ui, &swatch_resp);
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
    clip_offscreen_scroll_a11y(ui, &reset_resp);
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

    Popup::menu(&swatch_resp)
        .id(popup_id)
        .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| {
            let mut cur = color_opt.unwrap_or(default_rgba);
            let mut srgb = [cur[0], cur[1], cur[2]];
            if show_exact_color_picker_srgb_contents(ui, popup_id, &mut srgb, Some(catalog)) {
                cur[0] = srgb[0];
                cur[1] = srgb[1];
                cur[2] = srgb[2];
                *color_opt = Some(cur);
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::Harness;
    use settings::{HiddenTagMarker, ThemeMode};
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
            ("Minimum undo steps:", 200.0_f64, 10.0_f64, 10_000.0_f64),
            ("Max recent files:", 10.0, 1.0, 64.0),
            ("Autosave interval (seconds):", 30.0, 5.0, 3600.0),
            ("Keep versions per file:", 10.0, 1.0, 200.0),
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
            ("Minimum undo steps:", "350", 350_u64),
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
            "Minimum undo steps:",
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
            "Minimum undo steps:",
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
                .get_by_label("Minimum undo steps:")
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
                let lbl = ui.label("Minimum undo steps:");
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

        // Switch to Interface, enable scheduled Eye Comfort (now_minutes = 21:30 inside 20:00..06:00),
        // then hit Cancel -> Eye Comfort & ThemeSpec::Dark must restore while Spellcheck dict stays intact.
        {
            let mut st = state.borrow_mut();
            st.active_page = PrefsPage::InterfaceColours;
            st.now_minutes = Some(21 * 60 + 30);
        }
        harness.run();
        harness
            .get_by_label("Schedule Eye Comfort automatically")
            .click();
        harness.run();
        assert!(settings.borrow().appearance.eye_comfort_schedule_enabled);
        assert!(theme.borrow().spec().is_eye_comfort());

        harness.get_by_label("Cancel").click();
        harness.run();
        assert!(!settings.borrow().appearance.eye_comfort_schedule_enabled);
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

        // Edit Video again, then click Reset Page while on Video -> resets Video ONLY (default fast_jump_step = 6), preserving General.
        settings.borrow_mut().video.fast_jump_step = 333;
        harness.get_by_label("Reset Page").click();
        harness.run();
        assert_eq!(settings.borrow().video.fast_jump_step, 6);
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

        // Top-menu & column duplicates removed from Interface (no Eye Comfort strength / Aqua Splash / Layer checkbox).
        assert!(harness.query_by_label("Eye Comfort strength").is_none());
        assert!(harness.query_by_label("Aqua Splash").is_none());
        assert!(harness.query_by_label("Layer").is_none());
        harness
            .get_by_label("Schedule Eye Comfort automatically")
            .click();
        harness.run();
        assert!(theme.borrow().spec().is_eye_comfort());

        // Toggle syntax highlighting on Interface -> updates interface setting live.
        let prev_syntax = settings.borrow().interface.enable_syntax_highlighting;
        harness
            .get_by_label("Enable ASS override syntax highlighting")
            .click();
        harness.run();
        assert_ne!(
            settings.borrow().interface.enable_syntax_highlighting,
            prev_syntax
        );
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
        let mut fast_cmds = CommandRegistry::new_default();

        let ctx_a11y = egui::Context::default();
        ctx_a11y.set_fonts(ui_theme::build_font_definitions(&FontConfig::default()));
        let mut a11y_dlg = PreferencesDialogState::default();
        let mut a11y_cfg = AppSettings::default();
        let mut a11y_cmds = CommandRegistry::new_default();

        let pal = theme::palette(ThemeSpec::Dark);
        let mut out_fast = ctx_fast.run_ui(raw.clone(), |ui| {
            fast_dlg.chrome_cache.sync(ui, &cat);
            show_general_page(
                ui,
                &mut fast_dlg,
                &mut fast_cfg,
                &mut fast_cmds,
                &pal,
                ui.ctx().pixels_per_point(),
                &cat,
                false,
                false,
            );
        });
        out_fast.textures_delta.clear();
        let mut out_a11y = ctx_a11y.run_ui(raw, |ui| {
            a11y_dlg.chrome_cache.sync(ui, &cat);
            show_general_page(
                ui,
                &mut a11y_dlg,
                &mut a11y_cfg,
                &mut a11y_cmds,
                &pal,
                ui.ctx().pixels_per_point(),
                &cat,
                true,
                false,
            );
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

    #[test]
    fn w16_all_six_pages_zero_scroll_in_en_and_vi() {
        let win_w = 880.0_f32;
        let win_h = 520.0_f32;
        for locale in [Locale::En, Locale::Vi] {
            let cat = Catalog::for_locale(locale);
            for page in PrefsPage::ALL {
                let ctx = egui::Context::default();
                ctx.set_fonts(ui_theme::build_font_definitions(&FontConfig::default()));
                let mut state = PreferencesDialogState {
                    active_page: page,
                    ..Default::default()
                };
                let mut settings = AppSettings::default();
                settings.spellcheck.user_dictionary =
                    vec!["kanji".to_owned(), "op".to_owned(), "ed".to_owned()];
                settings.automation.autoload_dirs = vec!["C:/scripts/extra".to_owned()];
                let mut theme_ctl = ThemeController::new(ThemeSpec::Dark, FontConfig::default());
                let mut cmds = CommandRegistry::new_default();
                let mut used_rect = egui::Rect::NOTHING;

                for _ in 0..2 {
                    let mut out = ctx.run_ui(
                        egui::RawInput {
                            screen_rect: Some(egui::Rect::from_min_size(
                                egui::Pos2::ZERO,
                                egui::Vec2::new(win_w, win_h),
                            )),
                            ..Default::default()
                        },
                        |ui| {
                            let _ = show_preferences_dialog(
                                ui,
                                &mut state,
                                &mut settings,
                                &mut theme_ctl,
                                &mut cmds,
                                &cat,
                            );
                            used_rect = ui.min_rect();
                        },
                    );
                    out.textures_delta.clear();
                }

                assert!(
                    used_rect.height() <= win_h + 1.0,
                    "Page {page:?} ({locale:?}) vertical overflowed {win_h}px: used height = {}",
                    used_rect.height()
                );
                assert!(
                    used_rect.width() <= win_w + 1.0,
                    "Page {page:?} ({locale:?}) horizontal overflowed {win_w}px: used width = {}",
                    used_rect.width()
                );
            }
        }
    }

    #[test]
    fn w16_help_button_emits_open_help_without_closing_or_clobbering_draft() {
        use egui_kittest::kittest::Queryable;
        use std::cell::RefCell;
        use std::rc::Rc;

        let settings = Rc::new(RefCell::new(AppSettings::default()));
        let cmds = Rc::new(RefCell::new(CommandRegistry::new_default()));
        let state = Rc::new(RefCell::new(PreferencesDialogState {
            active_page: PrefsPage::Audio,
            ..Default::default()
        }));
        let theme = Rc::new(RefCell::new(ThemeController::new(
            ThemeSpec::Dark,
            FontConfig::default(),
        )));
        let actions = Rc::new(RefCell::new(Vec::new()));
        let cat = Catalog::for_locale(Locale::En);
        let fonts = ui_theme::build_font_definitions(&FontConfig::default());

        let s_ui = Rc::clone(&settings);
        let c_ui = Rc::clone(&cmds);
        let dlg_ui = Rc::clone(&state);
        let t_ui = Rc::clone(&theme);
        let act_ui = Rc::clone(&actions);
        let mut inited = false;
        let mut harness = Harness::builder()
            .with_size(egui::Vec2::new(880.0, 520.0))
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
                    act_ui.borrow_mut().push(act);
                }
            });
        harness.run();

        settings.borrow_mut().audio.lead_in_ms = 444;
        harness.get_by_label("Help").click();
        harness.run();
        assert_eq!(
            actions.borrow().last().copied(),
            Some(PrefsDialogAction::OpenHelp(PrefsPage::Audio))
        );
        // Draft must remain modified while Help was emitted, AND session_snapshot must still allow Cancel rollback.
        assert_eq!(settings.borrow().audio.lead_in_ms, 444);

        harness.get_by_label("Cancel").click();
        harness.run();
        assert_eq!(
            settings.borrow().audio.lead_in_ms,
            AudioPrefs::default().lead_in_ms
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn w16_reset_page_isolation_across_all_six_pages() {
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(&FontConfig::default()));
        let mut state = PreferencesDialogState::default();
        let mut settings = AppSettings::default();
        let mut theme_ctl = ThemeController::new(ThemeSpec::Dark, FontConfig::default());
        let mut cmds = CommandRegistry::new_default();
        let _cat = Catalog::for_locale(Locale::En);

        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::Vec2::new(880.0, 520.0),
                )),
                ..Default::default()
            },
            |ui| {
                // Dirty fields across every page
                settings.general.undo_levels = 777;
                settings.general.autoload_linked_files = LinkedFilesMode::Never;
                settings.general.save_ui_state_in_script = false;
                settings.autosave.interval_seconds = 120;
                settings.audio.lead_in_ms = 999;
                settings.audio.cache_ram_mb = 2048; // belongs to Advanced!
                settings.timing.default_duration_ms = 4500;
                settings.video.fast_jump_step = 42;
                settings.video.frame_cache_max_mb = 1024; // belongs to Advanced!
                settings.appearance.eye_comfort_schedule_enabled = true;
                settings.appearance.show_performance_overlay = true; // belongs to Advanced!
                settings.appearance.theme_mode = ThemeMode::Light; // belongs to View menu!
                settings.interface.max_chars_per_line = 75;
                settings.spellcheck.enabled = false;
                settings.spellcheck.language = "vi".to_owned();
                settings.advanced.worker_threads = 8;

                // Reset General only
                reset_active_page_to_defaults(
                    PrefsPage::General,
                    &mut state,
                    &mut settings,
                    &mut cmds,
                    &mut theme_ctl,
                    ui,
                );
                assert_eq!(
                    settings.general.undo_levels,
                    GeneralPrefs::default().undo_levels
                );
                assert_eq!(settings.general.autoload_linked_files, LinkedFilesMode::Ask);
                assert!(settings.general.save_ui_state_in_script);
                assert_eq!(settings.audio.lead_in_ms, 999);
                assert_eq!(settings.video.fast_jump_step, 42);

                // Reset Audio only (keeps audio.cache_ram_mb = 2048!)
                reset_active_page_to_defaults(
                    PrefsPage::Audio,
                    &mut state,
                    &mut settings,
                    &mut cmds,
                    &mut theme_ctl,
                    ui,
                );
                assert_eq!(settings.audio.lead_in_ms, AudioPrefs::default().lead_in_ms);
                assert_eq!(
                    settings.timing.default_duration_ms,
                    TimingPrefs::default().default_duration_ms
                );
                assert_eq!(settings.audio.cache_ram_mb, 2048);

                // Reset Video only (keeps video.frame_cache_max_mb = 1024!)
                reset_active_page_to_defaults(
                    PrefsPage::Video,
                    &mut state,
                    &mut settings,
                    &mut cmds,
                    &mut theme_ctl,
                    ui,
                );
                assert_eq!(settings.video.fast_jump_step, 6);
                assert_eq!(settings.video.frame_cache_max_mb, 1024);

                // Reset Interface only (keeps show_performance_overlay = true & theme_mode = Light!)
                reset_active_page_to_defaults(
                    PrefsPage::InterfaceColours,
                    &mut state,
                    &mut settings,
                    &mut cmds,
                    &mut theme_ctl,
                    ui,
                );
                assert!(!settings.appearance.eye_comfort_schedule_enabled);
                assert_eq!(settings.interface.max_chars_per_line, 40);
                assert!(settings.appearance.show_performance_overlay);
                assert_eq!(settings.appearance.theme_mode, ThemeMode::Light);

                // Reset Spelling only (keeps advanced.worker_threads = 8!)
                reset_active_page_to_defaults(
                    PrefsPage::Spelling,
                    &mut state,
                    &mut settings,
                    &mut cmds,
                    &mut theme_ctl,
                    ui,
                );
                assert!(settings.spellcheck.enabled);
                assert_eq!(settings.spellcheck.language, "auto");
                assert_eq!(settings.advanced.worker_threads, 8);

                // Reset Advanced -> restores caches, perf overlay, worker_threads!
                reset_active_page_to_defaults(
                    PrefsPage::Advanced,
                    &mut state,
                    &mut settings,
                    &mut cmds,
                    &mut theme_ctl,
                    ui,
                );
                assert_eq!(
                    settings.audio.cache_ram_mb,
                    AudioPrefs::default().cache_ram_mb
                );
                assert_eq!(
                    settings.video.frame_cache_max_mb,
                    VideoPrefs::default().frame_cache_max_mb
                );
                assert!(!settings.appearance.show_performance_overlay);
                assert_eq!(settings.advanced.worker_threads, 0);
                assert_eq!(settings.appearance.theme_mode, ThemeMode::Light);
            },
        );
        out.textures_delta.clear();
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn w16_aegisub_conflict_scanner_zero_and_modal_resolutions() {
        struct TempDirGuard(PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let dir =
            std::env::temp_dir().join(format!("hlouis_w16_prefs_conflict_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let _guard = TempDirGuard(dir.clone());
        let cat = Catalog::for_locale(Locale::En);

        // 1. 0-conflict Aegisub config.json + non-conflicting hotkey.json imports directly.
        let clean_cfg = dir.join("clean_config.json");
        std::fs::write(
            &clean_cfg,
            r#"{
                "Audio": { "Provider": "BestSource", "Lead": { "IN": 350, "OUT": 450 } },
                "Tool": { "Auto Save": { "Every Seconds": 45 } },
                "Video": { "Provider": "BestSource", "Default Zoom": 7 },
                "Subtitle": {
                    "Edit Box": { "Font Face": "HLouis Sans" },
                    "Grid": { "Font Face": "HLouis Sans" }
                }
            }"#,
        )
        .expect("write clean config");
        let clean_hk = dir.join("hotkey.json");
        std::fs::write(
            &clean_hk,
            r#"{ "Always": { "app/about": [ { "modifiers": ["ctrl", "alt", "shift"], "key": "Q" } ] } }"#,
        )
        .expect("write clean hotkey");

        let mut s_clean = AppSettings::default();
        let mut c_clean = CommandRegistry::new_default();
        let (pending_opt, status) =
            conflict::scan_and_prepare_aegisub_import(&clean_cfg, &mut s_clean, &mut c_clean, &cat)
                .expect("0-conflict scan");
        assert!(pending_opt.is_none(), "0 conflicts must import directly");
        assert!(status.contains("350"));
        assert_eq!(s_clean.audio.lead_in_ms, 350);
        assert_eq!(s_clean.audio.lead_out_ms, 450);

        // 2. Conflicting config.json + conflicting hotkey.json triggers PendingAegisubImport.
        let conf_cfg = dir.join("conflict_config.json");
        std::fs::write(
            &conf_cfg,
            r#"{
                "Audio": { "Lead": { "IN": 375 } },
                "Video": { "Provider": "FFmpegSource", "Default Zoom": 0 },
                "Subtitle": { "Grid": { "Font Face": "Tahoma" } }
            }"#,
        )
        .expect("write conflict config");
        std::fs::write(
            &clean_hk,
            r#"{ "Always": { "app/exit": [ { "modifiers": ["ctrl"], "key": "S" } ] } }"#,
        )
        .expect("write conflict hotkey");

        let mut s_probe = AppSettings::default();
        let mut c_probe = CommandRegistry::new_default();
        let (pending_opt, _) =
            conflict::scan_and_prepare_aegisub_import(&conf_cfg, &mut s_probe, &mut c_probe, &cat)
                .expect("conflict scan");
        let pending = pending_opt.expect("conflicts should produce pending payload");
        assert!(pending.settings_conflict_count >= 1);
        assert!(pending.hotkey_conflict_count >= 1);
        assert_ne!(pending.rows, []);

        // 3a. Keep HLouisSub Defaults preserves HLouis upgrades (HLouis Sans / BestSource / zoom != 0) & skips Ctrl+S overwrite.
        let mut s_keep = AppSettings::default();
        s_keep.video.provider = "BestSource".to_owned();
        let mut c_keep = CommandRegistry::new_default();
        conflict::apply_pending_aegisub_import(&pending, true, &mut s_keep, &mut c_keep, &cat)
            .expect("apply keep_hlouis");
        assert_eq!(s_keep.audio.lead_in_ms, 375);
        assert_eq!(s_keep.appearance.grid_font_face, "HLouis Sans");
        assert_eq!(s_keep.video.default_zoom_idx, 8);
        assert_eq!(s_keep.video.provider, "BestSource");
        let ctrl_s = commands::KeyChord::from_parts(commands::KeyChord::CTRL, "S").expect("Ctrl+S");
        assert_eq!(
            c_keep.lookup(commands::HotkeyContext::Always, ctrl_s),
            Some("subtitle/save")
        );

        // 3b. Overwrite All overwrites with Aegisub values & hotkeys.
        let mut s_over = AppSettings::default();
        let mut c_over = CommandRegistry::new_default();
        conflict::apply_pending_aegisub_import(&pending, false, &mut s_over, &mut c_over, &cat)
            .expect("apply overwrite_all");
        assert_eq!(s_over.audio.lead_in_ms, 375);
        assert_eq!(s_over.appearance.grid_font_face, "Tahoma");
        assert_eq!(s_over.video.provider, "FFmpegSource");
        assert_eq!(
            c_over.lookup(commands::HotkeyContext::Always, ctrl_s),
            Some("app/exit")
        );

        // 4. UI conflict modal test: clicking Keep HLouisSub resolves and clears pending_aegisub_import.
        {
            use egui_kittest::kittest::Queryable;
            use std::cell::RefCell;
            use std::rc::Rc;

            let settings = Rc::new(RefCell::new(AppSettings::default()));
            let cmds = Rc::new(RefCell::new(CommandRegistry::new_default()));
            let state = Rc::new(RefCell::new(PreferencesDialogState {
                active_page: PrefsPage::General,
                aegisub_config_path: conf_cfg,
                ..Default::default()
            }));
            let theme = Rc::new(RefCell::new(ThemeController::new(
                ThemeSpec::Dark,
                FontConfig::default(),
            )));
            let s_ui = Rc::clone(&settings);
            let c_ui = Rc::clone(&cmds);
            let dlg_ui = Rc::clone(&state);
            let t_ui = Rc::clone(&theme);
            let cat_ui = Catalog::for_locale(Locale::En);
            let fonts = ui_theme::build_font_definitions(&FontConfig::default());
            let mut inited = false;
            let mut harness = Harness::builder()
                .with_size(egui::Vec2::new(880.0, 520.0))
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
                    let _ = show_preferences_dialog(ui, &mut st, &mut s, &mut t, &mut c, &cat_ui);
                });
            harness.run();
            harness
                .get_by_label("Import my Aegisub settings...")
                .click();
            harness.run();
            assert!(
                state.borrow().pending_aegisub_import.is_some(),
                "Conflict modal should open on conflicting import"
            );
            assert!(
                harness
                    .query_by_label("Keep HLouisSub Defaults (Recommended)")
                    .is_some()
            );
            harness
                .get_by_label("Keep HLouisSub Defaults (Recommended)")
                .click();
            harness.run();
            assert!(state.borrow().pending_aegisub_import.is_none());
            assert_eq!(settings.borrow().audio.lead_in_ms, 375);
            assert_eq!(settings.borrow().appearance.grid_font_face, "HLouis Sans");
            assert_eq!(settings.borrow().video.default_zoom_idx, 8);
        }
    }

    mod w19_spelling_hunspell_path {
        use super::*;
        use egui_kittest::kittest::Queryable;
        use std::cell::RefCell;
        use std::rc::Rc;

        const FIELD: &str = "Custom Hunspell dictionary folder (.aff/.dic):";

        fn build(initial: Option<&str>) -> (Harness<'static>, Rc<RefCell<AppSettings>>) {
            let mut state = PreferencesDialogState {
                active_page: PrefsPage::Spelling,
                folder_picker_override: Some(|_| {
                    Some(PathBuf::from(r"C:\Sample Folder\Tiếng Việt"))
                }),
                ..Default::default()
            };
            let settings = Rc::new(RefCell::new(AppSettings::default()));
            settings.borrow_mut().spellcheck.dict_dir = initial.map(str::to_owned);
            let mut fonts = Some(ui_theme::build_fast_font_definitions());
            let ui_settings = Rc::clone(&settings);
            let mut theme = ThemeController::new(ThemeSpec::Dark, FontConfig::default());
            let mut commands = CommandRegistry::new_default();
            let catalog = Catalog::for_locale(Locale::En);
            let mut harness = Harness::builder()
                .with_size(egui::Vec2::new(880.0, 520.0))
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    if let Some(fonts) = fonts.take() {
                        ui.ctx().set_fonts(fonts);
                    }
                    let _ = show_preferences_dialog(
                        ui,
                        &mut state,
                        &mut ui_settings.borrow_mut(),
                        &mut theme,
                        &mut commands,
                        &catalog,
                    );
                });
            harness.run();
            (harness, settings)
        }

        #[test]
        fn separate_keystrokes_survive_json_round_trip_and_cancel() {
            let (mut harness, settings) = build(None);
            harness
                .get_by_role_and_label(egui::accesskit::Role::TextInput, FIELD)
                .click();
            harness.run();
            // A single paste masks the bug: each space must survive a full repaint by itself.
            for input in [r"  C:\Test", " ", "Folder", " ", "Tiếng", " ", "Việt  "] {
                harness.event(egui::Event::Text(input.to_owned()));
                harness.run();
            }
            harness.get_by_label("Apply").click();
            harness.run();
            let expected = Some(r"C:\Test Folder Tiếng Việt");
            let json = settings.borrow().save_json().expect("save preferences");
            let saved = AppSettings::load_json(&json).expect("reload preferences");
            assert_eq!(saved.spellcheck.dict_dir.as_deref(), expected);

            harness.get_by_label("Clear").click();
            harness.run();
            assert_eq!(settings.borrow().spellcheck.dict_dir, None);
            harness.get_by_label("Cancel").click();
            harness.run();
            assert_eq!(settings.borrow().spellcheck.dict_dir.as_deref(), expected);

            harness
                .get_by_role_and_label(egui::accesskit::Role::TextInput, FIELD)
                .click();
            harness.run();
            harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
            harness.run();
            harness.event(egui::Event::Text("   ".to_owned()));
            harness.run();
            harness.get_by_label("OK").click();
            harness.run();
            assert_eq!(settings.borrow().spellcheck.dict_dir, None);
        }

        #[test]
        fn untouched_folder_is_not_trimmed_and_pending_text_yields_to_browse_and_reset() {
            let initial = Some(r"  C:\Dictionary Folder  ");
            let (mut harness, settings) = build(initial);
            harness.get_by_label("Apply").click();
            harness.run();
            assert_eq!(settings.borrow().spellcheck.dict_dir.as_deref(), initial);

            // A pending edit must not resurrect a replaced or reset folder.
            harness
                .get_by_role_and_label(egui::accesskit::Role::TextInput, FIELD)
                .click();
            harness.run();
            harness.event(egui::Event::Text("stale ".to_owned()));
            harness.run();
            harness.get_by_label("Browse...").click();
            harness.run();
            harness.get_by_label("Apply").click();
            harness.run();
            assert_eq!(
                settings.borrow().spellcheck.dict_dir.as_deref(),
                Some(r"C:\Sample Folder\Tiếng Việt")
            );
            harness.get_by_label("Reset Page").click();
            harness.run();
            harness.get_by_label("OK").click();
            harness.run();
            assert_eq!(settings.borrow().spellcheck.dict_dir, None);
        }
    }

    #[test]
    fn w16_spelling_personal_dict_add_dedup_remove_clear_and_browse() {
        use egui_kittest::kittest::Queryable;
        use std::cell::RefCell;
        use std::rc::Rc;

        #[allow(clippy::unnecessary_wraps)]
        fn fake_picker(_title: &str) -> Option<PathBuf> {
            Some(PathBuf::from("C:/dicts/vi_custom"))
        }

        let settings = Rc::new(RefCell::new(AppSettings::default()));
        settings.borrow_mut().spellcheck.user_dictionary = vec!["Alpha".to_owned()];
        let cmds = Rc::new(RefCell::new(CommandRegistry::new_default()));
        let state = Rc::new(RefCell::new(PreferencesDialogState {
            active_page: PrefsPage::Spelling,
            folder_picker_override: Some(fake_picker),
            ..Default::default()
        }));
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
            .with_size(egui::Vec2::new(880.0, 520.0))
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

        // Click Browse... for Custom Hunspell dict folder
        harness.get_by_label("Browse...").click();
        harness.run();
        assert_eq!(
            settings.borrow().spellcheck.dict_dir.as_deref(),
            Some("C:/dicts/vi_custom")
        );

        // Add new word from input box
        state.borrow_mut().dict_word_input = "newword".to_owned();
        harness.run();
        harness.get_by_label("Add").click();
        harness.run();
        assert_eq!(
            settings.borrow().spellcheck.user_dictionary,
            vec!["Alpha".to_owned(), "newword".to_owned()]
        );

        // Try case-insensitive duplicate "alpha" -> should NOT duplicate
        state.borrow_mut().dict_word_input = "alpha".to_owned();
        harness.run();
        harness.get_by_label("Add").click();
        harness.run();
        assert_eq!(settings.borrow().spellcheck.user_dictionary.len(), 2);

        // Clear all
        state.borrow_mut().dict_word_input.clear();
        harness.run();
        harness.get_by_label("Clear All").click();
        harness.run();
        assert_eq!(
            settings.borrow().spellcheck.user_dictionary,
            Vec::<String>::new()
        );
    }

    #[test]
    fn w16_font_families_and_dimmed_controls() {
        assert_ne!(ui_theme::installed_system_font_families(), &[] as &[String]);

        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(&FontConfig::default()));
        let mut state = PreferencesDialogState {
            active_page: PrefsPage::General,
            ..Default::default()
        };
        let mut settings = AppSettings::default();
        settings.autosave.enabled = false;
        let mut cmds = CommandRegistry::new_default();
        let cat = Catalog::for_locale(Locale::En);

        // Run a frame with autosave disabled & AccessKit enabled to ensure disabled AccessKit nodes work.
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::Vec2::new(880.0, 520.0),
                )),
                ..Default::default()
            },
            |ui| {
                let pal = theme::palette(ThemeSpec::Dark);
                show_general_page(
                    ui,
                    &mut state,
                    &mut settings,
                    &mut cmds,
                    &pal,
                    ui.ctx().pixels_per_point(),
                    &cat,
                    true,
                    false,
                );
            },
        );
        out.textures_delta.clear();
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn w16b_vi_preferences_grid_font_face_combo_never_truncates() {
        let cat_vi = Catalog::for_locale(Locale::Vi);
        let pal = theme::palette(ThemeSpec::Dark);
        let font_cfg = FontConfig::default();
        let style = ui_theme::build_style(&pal, true, &font_cfg);
        let fonts = ui_theme::build_font_definitions(&font_cfg);

        for (face_setting, expected_text) in [
            ("", "HLouis Sans (Tích hợp)"),
            ("HLouis Sans", "HLouis Sans (Tích hợp)"),
            ("Arial", "Arial"),
        ] {
            for enable_a11y in [false, true] {
                let ctx = egui::Context::default();
                ctx.set_fonts(fonts.clone());
                ctx.set_global_style(style.clone());
                if enable_a11y {
                    ctx.enable_accesskit();
                }

                let mut state = PreferencesDialogState {
                    active_page: PrefsPage::InterfaceColours,
                    ..Default::default()
                };
                let mut settings = AppSettings::default();
                settings.appearance.grid_font_face = face_setting.to_owned();
                let mut theme_ctl = ThemeController::new(ThemeSpec::Dark, font_cfg.clone());
                let mut cmds = CommandRegistry::new_default();

                let mut used_rect = egui::Rect::NOTHING;
                let mut out_final = None;
                for _ in 0..2 {
                    let mut out = ctx.run_ui(
                        egui::RawInput {
                            screen_rect: Some(egui::Rect::from_min_size(
                                egui::Pos2::ZERO,
                                egui::Vec2::new(860.0, 465.0),
                            )),
                            ..Default::default()
                        },
                        |ui| {
                            let _ = show_preferences_dialog(
                                ui,
                                &mut state,
                                &mut settings,
                                &mut theme_ctl,
                                &mut cmds,
                                &cat_vi,
                            );
                            used_rect = ui.min_rect();
                        },
                    );
                    out.textures_delta.clear();
                    out_final = Some(out);
                }

                assert!(
                    used_rect.width() <= 861.0 && used_rect.height() <= 466.0,
                    "VI Interface page overflowed 880x495 modal interior (a11y={enable_a11y}): {used_rect:?}"
                );
                let out = out_final.expect("frame output");
                let text_shape_clip = out.shapes.iter().find_map(|cs| {
                    fn find_galley(
                        s: &egui::epaint::Shape,
                        target: &str,
                    ) -> Option<std::sync::Arc<egui::Galley>> {
                        match s {
                            egui::epaint::Shape::Text(t) if t.galley.job.text == target => {
                                Some(std::sync::Arc::clone(&t.galley))
                            }
                            egui::epaint::Shape::Vec(v) => {
                                v.iter().find_map(|sub| find_galley(sub, target))
                            }
                            _ => None,
                        }
                    }
                    find_galley(&cs.shape, expected_text).map(|g| (cs.clip_rect, g))
                });
                let (clip_rect, galley) = text_shape_clip.unwrap_or_else(|| {
                    panic!("missing {expected_text:?} shape (a11y={enable_a11y})")
                });
                assert!(
                    clip_rect.width() >= galley.size().x - 0.5,
                    "VI grid_font_face {expected_text:?} truncated (a11y={enable_a11y}): clip_w={}, galley_w={}",
                    clip_rect.width(),
                    galley.size().x
                );

                if enable_a11y {
                    let update = out
                        .platform_output
                        .accesskit_update
                        .expect("AccessKit update emitted");
                    let (_, node) = update
                        .nodes
                        .iter()
                        .find(|(_, n)| {
                            n.role() == egui::accesskit::Role::ComboBox
                                && n.label() == Some(expected_text)
                        })
                        .expect("grid_font_face AccessKit ComboBox node");
                    let b = node.bounds().expect("combo bounds");
                    #[allow(clippy::cast_possible_truncation)]
                    let combo_w = (b.x1 - b.x0) as f32;
                    let pad_x = style.spacing.button_padding.x;
                    let arrow_w = 14.0_f32;
                    assert!(
                        combo_w >= galley.size().x + pad_x * 2.0 + arrow_w - 0.5,
                        "VI grid_font_face combo too narrow for {expected_text:?}: combo_w={combo_w}, needed={}",
                        galley.size().x + pad_x * 2.0 + arrow_w
                    );
                }
            }
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn w17_15_opus_08_preferences_popups_open_select_close_on_first_click() {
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

        fn count_text(shapes: &[ClippedShape], needle: &str) -> usize {
            fn walk(s: &Shape, needle: &str) -> usize {
                match s {
                    Shape::Text(t) => usize::from(t.galley.text() == needle),
                    Shape::Vec(v) => v.iter().map(|c| walk(c, needle)).sum(),
                    _ => 0,
                }
            }
            shapes.iter().map(|cs| walk(&cs.shape, needle)).sum()
        }

        fn has_rect_at(shapes: &[ClippedShape], pt: Pos2) -> bool {
            fn walk(s: &Shape, pt: Pos2) -> bool {
                match s {
                    Shape::Rect(r) => r.fill.a() > 0 && r.rect.contains(pt),
                    Shape::Vec(v) => v.iter().any(|c| walk(c, pt)),
                    _ => false,
                }
            }
            shapes.iter().any(|cs| walk(&cs.shape, pt))
        }

        let cat = Catalog::for_locale(Locale::En);
        let fonts = ui_theme::build_font_definitions(&FontConfig::default());
        let raw = |events: Vec<Event>| RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(880.0, 520.0))),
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

        for enable_a11y in [false, true] {
            let ctx = egui::Context::default();
            ctx.set_fonts(fonts.clone());
            if enable_a11y {
                ctx.enable_accesskit();
            }
            let mut state = PreferencesDialogState {
                active_page: PrefsPage::General,
                ..Default::default()
            };
            let mut settings = AppSettings::default();
            let mut theme_ctl = ThemeController::new(ThemeSpec::Dark, FontConfig::default());
            let mut cmds = CommandRegistry::new_default();

            let mut run_step = |st: &mut PreferencesDialogState,
                                cfg: &mut AppSettings,
                                events: Vec<Event>,
                                settle: bool|
             -> Vec<ClippedShape> {
                let mut out = ctx.run_ui(raw(events), |ui| {
                    let _ = show_preferences_dialog(ui, st, cfg, &mut theme_ctl, &mut cmds, &cat);
                });
                out.textures_delta.clear();
                let mut shapes = out.shapes;
                if settle {
                    // egui 0.37 Popup runs a 1-frame invisible Area sizing pass before painting shapes
                    // (and fast non-a11y path schedules 1 frame to switch into Popup::menu).
                    for _ in 0..4 {
                        if !ctx.has_requested_repaint() {
                            break;
                        }
                        let mut next = ctx.run_ui(raw(Vec::new()), |ui| {
                            let _ = show_preferences_dialog(
                                ui,
                                st,
                                cfg,
                                &mut theme_ctl,
                                &mut cmds,
                                &cat,
                            );
                        });
                        next.textures_delta.clear();
                        shapes = next.shapes;
                    }
                }
                shapes
            };

            // 1. General -> LinkedCombo ("Ask" -> single click opens -> click header closes -> click opens -> click "Always")
            let s0 = run_step(&mut state, &mut settings, Vec::new(), true);
            let linked_pos = find_text_rect(&s0, "Ask").expect("Ask combo").center();
            let s_open = run_step(&mut state, &mut settings, click_at(linked_pos), true);
            let always_pos = find_text_rect(&s_open, "Always")
                .expect("LinkedCombo Always option visible")
                .center();
            // Clicking header while open MUST close on first click (no double-toggle!).
            let s_closed = run_step(&mut state, &mut settings, click_at(linked_pos), false);
            assert!(
                find_text_rect(&s_closed, "Always").is_none(),
                "LinkedCombo must close on first click (a11y={enable_a11y})"
            );
            // Re-open and select Always.
            let s_reopen = run_step(&mut state, &mut settings, click_at(linked_pos), true);
            assert!(
                find_text_rect(&s_reopen, "Always").is_some(),
                "LinkedCombo must re-open on first click after closing (a11y={enable_a11y})"
            );
            let _ = run_step(&mut state, &mut settings, click_at(always_pos), true);
            assert_eq!(
                settings.general.autoload_linked_files,
                LinkedFilesMode::Always
            );

            // 2. Interface -> Hidden tag marker (`show_cached_closed_combo`) + Tint swatch (`show_cached_tint_row`)
            state.active_page = PrefsPage::InterfaceColours;
            let i0 = run_step(&mut state, &mut settings, Vec::new(), true);
            let marker_pos = find_text_rect(&i0, "Aegisub circle")
                .expect("marker combo")
                .center();
            let i_open = run_step(&mut state, &mut settings, click_at(marker_pos), true);
            let dot_pos = find_text_rect(&i_open, "Small dot")
                .expect("Small dot option visible")
                .center();
            // Click header to close cleanly on first click!
            let i_closed = run_step(&mut state, &mut settings, click_at(marker_pos), false);
            assert!(
                find_text_rect(&i_closed, "Small dot").is_none(),
                "marker combo must close on first click (a11y={enable_a11y})"
            );
            // Re-open & select Small dot!
            let _ = run_step(&mut state, &mut settings, click_at(marker_pos), true);
            let _ = run_step(&mut state, &mut settings, click_at(dot_pos), true);
            assert_eq!(
                settings.interface.hidden_tag_marker,
                HiddenTagMarker::SmallDot
            );

            // Tint swatch (Grid header tint): swatch starts ~8px right of label with width 28px.
            let i_hdr = run_step(&mut state, &mut settings, Vec::new(), true);
            let baseline_bundled_fonts = count_text(&i_hdr, "HLouis Sans (Bundled)");
            assert_eq!(baseline_bundled_fonts, 2);
            let hdr_lbl_rect =
                find_text_rect(&i_hdr, "Grid header tint:").expect("Grid header tint label");
            let swatch_pos = Pos2::new(hdr_lbl_rect.max.x + 20.0, hdr_lbl_rect.center().y);
            let i_hdr_open = run_step(&mut state, &mut settings, click_at(swatch_pos), true);
            // The full editor can open above or beside the swatch on a short screen.
            // Probe its real text input, not a fixed pixel below the swatch.
            let hex = find_text_rect(&i_hdr_open, "#A5CFE7").expect("direct tint hex editor");
            assert!(
                Popup::is_any_open(&ctx) && has_rect_at(&i_hdr_open, hex.center()),
                "tint popup must stay open and render the editor on first click (a11y={enable_a11y})"
            );
            let edit = run_step(&mut state, &mut settings, click_at(hex.center()), true);
            assert!(find_text_rect(&edit, "Hex:").is_some());
            let typed = run_step(
                &mut state,
                &mut settings,
                vec![
                    Event::Key {
                        key: egui::Key::A,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers: Modifiers::COMMAND,
                    },
                    Event::Text("#123456".to_owned()),
                ],
                true,
            );
            assert!(Popup::is_any_open(&ctx));
            assert!(find_text_rect(&typed, "#123456").is_some());
            assert_eq!(
                settings.interface.grid_header_color,
                Some([0x12, 0x34, 0x56, 255])
            );
            // Click swatch again to close on first click!
            let _ = run_step(&mut state, &mut settings, click_at(swatch_pos), false);
            assert!(
                !Popup::is_any_open(&ctx),
                "tint popup must close on first header click (a11y={enable_a11y})"
            );

            // Grid font combo (`grid_font_face`) opens & renders popup items + closes on first click.
            let gr_lbl_rect = find_text_rect(&i_hdr, "Grid font:").expect("Grid font label");
            let gr_box_pos = Pos2::new(gr_lbl_rect.max.x + 24.0, gr_lbl_rect.center().y);
            let i_gr_open = run_step(&mut state, &mut settings, click_at(gr_box_pos), true);
            assert!(
                Popup::is_any_open(&ctx)
                    && count_text(&i_gr_open, "HLouis Sans (Bundled)") > baseline_bundled_fonts,
                "grid_font_face combo must open and render options on first click (a11y={enable_a11y})"
            );
            let _ = run_step(&mut state, &mut settings, click_at(gr_box_pos), false);
            assert!(
                !Popup::is_any_open(&ctx),
                "grid_font_face combo must close on first click (a11y={enable_a11y})"
            );

            // Edit Box font combo (`edit_box_font_face`) opens & renders popup items + closes on first click.
            let eb_lbl_rect =
                find_text_rect(&i_hdr, "Edit Box font:").expect("Edit Box font label");
            let eb_box_pos = Pos2::new(eb_lbl_rect.max.x + 24.0, eb_lbl_rect.center().y);
            let i_eb_open = run_step(&mut state, &mut settings, click_at(eb_box_pos), true);
            assert!(
                Popup::is_any_open(&ctx)
                    && count_text(&i_eb_open, "HLouis Sans (Bundled)") > baseline_bundled_fonts,
                "edit_box_font_face combo must open and render options on first click (a11y={enable_a11y})"
            );
            let _ = run_step(&mut state, &mut settings, click_at(eb_box_pos), false);
            assert!(
                !Popup::is_any_open(&ctx),
                "edit_box_font_face combo must close on first click (a11y={enable_a11y})"
            );
        }
    }

    #[test]
    fn h00_12_h01_11_audio_spectrum_quality_exposed_and_reset_preserves_toolbar() {
        let cat = Catalog::for_locale(Locale::En);
        let fonts = ui_theme::build_font_definitions(&FontConfig::default());
        let ctx = egui::Context::default();
        ctx.set_fonts(fonts);

        let mut state = PreferencesDialogState {
            active_page: PrefsPage::Audio,
            ..Default::default()
        };
        let mut settings = AppSettings::default();
        // Flip the 4 Audio toolbar toggles & non-Audio-page fields.
        settings.audio.spectrum = false;
        settings.audio.spectrum_freq_scale = 2;
        settings.audio.auto_focus = false;
        settings.audio.auto_commit = false;
        settings.audio.provider = "BestSource".to_owned();
        settings.audio.cache_ram_mb = 1024;
        settings.audio.spatial_audio = false;
        settings.audio.spectrum_quality = 3; // Ultra (controlled on Audio page!)
        settings.audio.lead_in_ms = 777;

        let mut theme_ctl = ThemeController::new(ThemeSpec::Dark, FontConfig::default());
        let mut cmds = CommandRegistry::new_default();

        let mut found_quality_lbl = false;
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::Vec2::new(880.0, 520.0),
                )),
                ..Default::default()
            },
            |ui| {
                let _ = show_preferences_dialog(
                    ui,
                    &mut state,
                    &mut settings,
                    &mut theme_ctl,
                    &mut cmds,
                    &cat,
                );
                reset_active_page_to_defaults(
                    PrefsPage::Audio,
                    &mut state,
                    &mut settings,
                    &mut cmds,
                    &mut theme_ctl,
                    ui,
                );
            },
        );
        for cs in &out.shapes {
            fn walk_text(s: &egui::epaint::Shape, target: &str) -> bool {
                match s {
                    egui::epaint::Shape::Text(t) => t.galley.job.text.contains(target),
                    egui::epaint::Shape::Vec(v) => v.iter().any(|c| walk_text(c, target)),
                    _ => false,
                }
            }
            if walk_text(&cs.shape, "Spectrum render quality:") {
                found_quality_lbl = true;
            }
        }
        out.textures_delta.clear();
        assert!(
            found_quality_lbl,
            "Audio page must expose spectrum_quality selector"
        );

        // Reset Page resets Audio-page controls (incl. lead_in_ms & spectrum_quality) cleanly
        // while preserving all 4 toolbar toggles, provider, cache_ram_mb, and spatial audio!
        assert_eq!(settings.audio.lead_in_ms, AudioPrefs::default().lead_in_ms);
        assert_eq!(
            settings.audio.spectrum_quality,
            AudioPrefs::default().spectrum_quality
        );
        assert!(!settings.audio.spectrum);
        assert_eq!(settings.audio.spectrum_freq_scale, 2);
        assert!(!settings.audio.auto_focus);
        assert!(!settings.audio.auto_commit);
        assert_eq!(settings.audio.provider, "BestSource");
        assert_eq!(settings.audio.cache_ram_mb, 1024);
        assert!(!settings.audio.spatial_audio);
    }

    #[test]
    fn h01_04_h01_13_spellcheck_picker_title_unicode_dict_and_zoom_8_conflict() {
        use egui_kittest::kittest::Queryable;
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;

        thread_local! {
            static CAPTURED_TITLE: RefCell<Option<String>> = const { RefCell::new(None) };
            static CALLED: Cell<bool> = const { Cell::new(false) };
        }
        fn mock_picker(title: &str) -> Option<PathBuf> {
            CAPTURED_TITLE.with(|t| *t.borrow_mut() = Some(title.to_owned()));
            CALLED.with(|c| c.set(true));
            None
        }

        let cat = Catalog::for_locale(Locale::Vi);
        let fonts = ui_theme::build_font_definitions(&FontConfig::default());
        let state = Rc::new(RefCell::new(PreferencesDialogState {
            active_page: PrefsPage::Spelling,
            folder_picker_override: Some(mock_picker),
            ..Default::default()
        }));
        let settings = Rc::new(RefCell::new({
            let mut s = AppSettings::default();
            s.spellcheck.user_dictionary = vec!["Hòa".to_owned(), "An".to_owned()];
            s
        }));
        let cmds = Rc::new(RefCell::new(CommandRegistry::new_default()));
        let theme = Rc::new(RefCell::new(ThemeController::new(
            ThemeSpec::Dark,
            FontConfig::default(),
        )));

        let st_ui = Rc::clone(&state);
        let cfg_ui = Rc::clone(&settings);
        let cmd_ui = Rc::clone(&cmds);
        let th_ui = Rc::clone(&theme);
        let mut inited = false;
        let mut harness = Harness::builder()
            .with_size(egui::Vec2::new(880.0, 520.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                let mut st = st_ui.borrow_mut();
                let mut cfg = cfg_ui.borrow_mut();
                let mut th = th_ui.borrow_mut();
                let mut c = cmd_ui.borrow_mut();
                let _ = show_preferences_dialog(ui, &mut st, &mut cfg, &mut th, &mut c, &cat);
            });
        harness.run();
        harness.get_by_label("Chọn...").click();
        harness.run();

        let title = CAPTURED_TITLE
            .with(|t| t.borrow_mut().take())
            .expect("folder picker called");
        assert!(
            !title.chars().all(|c| c.is_ascii_digit()),
            "folder picker title must be localized text, not numeric widget id: {title:?}"
        );

        // Unicode filter & dedup on Spelling page: typing "hòa" filters to "Hòa" only and does not
        // add a duplicate when Add is clicked!
        state.borrow_mut().dict_word_input = "hòa".to_owned();
        harness.run();
        assert!(harness.query_by_label("Hòa").is_some());
        assert!(harness.query_by_label("An").is_none());
        harness.get_by_label("Thêm").click();
        harness.run();
        assert_eq!(settings.borrow().spellcheck.user_dictionary.len(), 2);

        // H01-13: Default Zoom = 8 (112.5%) triggers conflict and clamps to 7 (100%) on overwrite!
        let dir = std::env::temp_dir().join(format!("hlouis_h01_13_zoom8_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let cfg_path = dir.join("config.json");
        std::fs::write(&cfg_path, r#"{"Video": { "Default Zoom": 8 }}"#).expect("write");
        let mut s_scan = AppSettings::default();
        let mut c_scan = CommandRegistry::new_default();
        let (pending, _) = conflict::scan_and_prepare_aegisub_import(
            &cfg_path,
            &mut s_scan,
            &mut c_scan,
            &Catalog::for_locale(Locale::Vi),
        )
        .expect("scan");
        let pending = pending.expect("Default Zoom = 8 must produce conflict");
        assert!(pending.rows.iter().any(|r| r.aegisub_value == "112.5%"));
        let mut s_over = AppSettings::default();
        conflict::apply_pending_aegisub_import(
            &pending,
            false,
            &mut s_over,
            &mut c_scan,
            &Catalog::for_locale(Locale::Vi),
        )
        .expect("apply overwrite");
        assert_eq!(s_over.video.default_zoom_idx, 7);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn opus_15_16_20_54_and_w18_cyber_hud_preferences_regressions() {
        use egui_kittest::kittest::Queryable;
        use std::cell::RefCell;
        use std::rc::Rc;

        fn walk_texts(s: &egui::epaint::Shape, out: &mut Vec<String>) {
            match s {
                egui::epaint::Shape::Text(t) => out.push(t.galley.text().to_owned()),
                egui::epaint::Shape::Vec(v) => {
                    for c in v {
                        walk_texts(c, out);
                    }
                }
                _ => {}
            }
        }

        thread_local! {
            static CAPTURED_PICK: RefCell<Option<(isize, String)>> = const { RefCell::new(None) };
        }

        #[allow(clippy::unnecessary_wraps)]
        fn mock_parented_picker(hwnd: isize, title: &str) -> Option<PathBuf> {
            CAPTURED_PICK.with(|slot| *slot.borrow_mut() = Some((hwnd, title.to_owned())));
            Some(PathBuf::from("C:/parented/folder"))
        }

        // Opus #20 static invariant: zero unparented native file-dialog calls inside `ui-preferences` production code.
        let needle = ["rfd::", "FileDialog::new"].concat();
        for src in [
            include_str!("lib.rs"),
            include_str!("pages.rs"),
            include_str!("conflict.rs"),
            include_str!("hotkeys_editor.rs"),
        ] {
            let prod = src.split("#[cfg(test)]").next().unwrap_or(src);
            assert!(
                !prod.contains(&needle),
                "ui-preferences production code must not construct unparented native file dialogs"
            );
        }

        // Opus #15: Preferences -> General must not show a duplicate save-on-close checkbox.
        for locale in [Locale::En, Locale::Vi] {
            let ctx = egui::Context::default();
            ctx.set_fonts(ui_theme::build_font_definitions(&FontConfig::default()));
            let mut state = PreferencesDialogState::default();
            let mut settings = AppSettings::default();
            let mut theme_ctl = ThemeController::new(ThemeSpec::Dark, FontConfig::default());
            let mut cmds = CommandRegistry::new_default();
            let cat = Catalog::for_locale(locale);
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::Vec2::new(880.0, 520.0),
                    )),
                    ..Default::default()
                },
                |ui| {
                    let _ = show_preferences_dialog(
                        ui,
                        &mut state,
                        &mut settings,
                        &mut theme_ctl,
                        &mut cmds,
                        &cat,
                    );
                },
            );
            let mut texts = Vec::new();
            for cs in &out.shapes {
                walk_texts(&cs.shape, &mut texts);
            }
            out.textures_delta.clear();
            for t in texts {
                let low = t.to_lowercase();
                assert!(
                    !low.contains("auto-save on close") && !low.contains("tự động lưu khi đóng"),
                    "duplicate save-on-close label found in Preferences General ({locale:?}): {t:?}"
                );
            }
        }

        // Opus #20 + #54 + #16 + W18-UI-01/02:

        let settings = Rc::new(RefCell::new(AppSettings::default()));
        let cmds = Rc::new(RefCell::new(CommandRegistry::new_default()));
        let state = Rc::new(RefCell::new(PreferencesDialogState {
            active_page: PrefsPage::Spelling,
            owner_hwnd: 0x001A_2B3C,
            folder_picker_provider: Some(mock_parented_picker),
            ..Default::default()
        }));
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
            .with_size(egui::Vec2::new(880.0, 520.0))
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

        // Opus #20: Spelling Browse... calls folder_picker_provider with owner_hwnd.
        harness.get_by_label("Browse...").click();
        harness.run();
        let (got_hwnd, _) = CAPTURED_PICK
            .with(|slot| slot.borrow_mut().take())
            .expect("folder_picker_provider must fire");
        assert_eq!(got_hwnd, 0x001A_2B3C);
        assert_eq!(
            settings.borrow().spellcheck.dict_dir.as_deref(),
            Some("C:/parented/folder")
        );

        // Opus #54: NFD "Ho\u{0300}a" normalizes to NFC "Hòa", and adding NFC "Hòa" deduplicates!
        state.borrow_mut().dict_word_input = "Ho\u{0300}a".to_owned();
        harness.run();
        harness.get_by_label("Add").click();
        harness.run();
        assert_eq!(
            settings.borrow().spellcheck.user_dictionary,
            vec!["Hòa".to_owned()]
        );
        state.borrow_mut().dict_word_input = "Hòa".to_owned();
        harness.run();
        harness.get_by_label("Add").click();
        harness.run();
        assert_eq!(settings.borrow().spellcheck.user_dictionary.len(), 1);
        // NFD filter query matches stored NFC entry.
        state.borrow_mut().dict_word_input = "ho\u{0300}a".to_owned();
        harness.run();
        assert!(harness.query_by_label("Hòa").is_some());

        // Opus #16 + W18-UI-01/02: Switch to Advanced via sidebar, check Max log entries + Cyber-HUD tiers.
        harness.get_by_label("Advanced").click();
        harness.run();
        assert_eq!(state.borrow().active_page, PrefsPage::Advanced);
        assert!(harness.query_by_label("Max log entries:").is_some());

        // Verify Cyber-HUD Tier 2 cards & Tier 0 wells paint cleanly across Dark/Light/AquaSplash,
        // and verify `eval_modal_open_spring` fades in on Frame 1 then settles cleanly to opaque.
        for spec in [ThemeSpec::Dark, ThemeSpec::Light, ThemeSpec::AquaSplash] {
            let pal = theme::palette(spec);
            let ctx = egui::Context::default();
            ctx.set_fonts(ui_theme::build_font_definitions(&FontConfig::default()));
            let mut st = PreferencesDialogState {
                active_page: PrefsPage::General,
                ..Default::default()
            };
            let mut cfg = AppSettings::default();
            let mut tc = ThemeController::new(spec, FontConfig::default());
            let mut cm = CommandRegistry::new_default();
            let cat_en = Catalog::for_locale(Locale::En);
            let mut t_sec = 0.0_f64;
            let mut final_out = None;
            for _frame in 0..16 {
                let mut out = ctx.run_ui(
                    egui::RawInput {
                        time: Some(t_sec),
                        predicted_dt: 0.016,
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::Vec2::new(880.0, 520.0),
                        )),
                        ..Default::default()
                    },
                    |ui| {
                        let _ = show_preferences_dialog(
                            ui, &mut st, &mut cfg, &mut tc, &mut cm, &cat_en,
                        );
                    },
                );
                out.textures_delta.clear();
                final_out = Some(out);
                t_sec += 0.016;
            }
            let out = final_out.expect("settled frame output");
            let mut has_card = false;
            let mut has_well = false;
            let mut has_accent = false;
            let card_bg = rgba(pal.elevated_card_bg);
            let well_bg = rgba(pal.well_bg);
            let accent = rgba(pal.cyber_header_accent);
            for cs in &out.shapes {
                fn scan(
                    s: &egui::epaint::Shape,
                    card_bg: Color32,
                    well_bg: Color32,
                    accent: Color32,
                    has_card: &mut bool,
                    has_well: &mut bool,
                    has_accent: &mut bool,
                ) {
                    match s {
                        egui::epaint::Shape::Rect(r) => {
                            if r.fill == card_bg && r.rect.width() > 300.0 {
                                *has_card = true;
                            }
                            if r.fill == well_bg {
                                *has_well = true;
                            }
                            if r.fill == accent {
                                *has_accent = true;
                            }
                        }
                        egui::epaint::Shape::Vec(v) => {
                            for c in v {
                                scan(c, card_bg, well_bg, accent, has_card, has_well, has_accent);
                            }
                        }
                        _ => {}
                    }
                }
                scan(
                    &cs.shape,
                    card_bg,
                    well_bg,
                    accent,
                    &mut has_card,
                    &mut has_well,
                    &mut has_accent,
                );
            }
            assert!(has_card, "{spec:?}: Cyber-HUD Tier 2 card bg missing");
            assert!(has_well, "{spec:?}: Cyber-HUD Tier 0 well bg missing");
            assert!(has_accent, "{spec:?}: Cyber-HUD header accent bar missing");
        }
    }

    #[test]
    fn w19_t23_advanced_max_log_entries_preserves_valid_value_above_50k() {
        let ctx = egui::Context::default();
        let mut settings = AppSettings::default();
        settings.advanced.log_max_entries = 250_000;
        settings.validate_and_clamp();
        assert_eq!(settings.advanced.log_max_entries, 250_000);

        let mut state = PreferencesDialogState {
            active_page: PrefsPage::Advanced,
            ..Default::default()
        };
        let mut theme_ctl = ThemeController::new(ThemeSpec::Dark, FontConfig::default());
        let mut cmds = CommandRegistry::new_default();
        let cat = Catalog::for_locale(Locale::En);

        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            let _ = show_preferences_dialog(
                ui,
                &mut state,
                &mut settings,
                &mut theme_ctl,
                &mut cmds,
                &cat,
            );
        });
        out.textures_delta.clear();
        assert_eq!(
            settings.advanced.log_max_entries, 250_000,
            "Opening Advanced tab must not silently clamp valid log_max_entries (100..=500_000)"
        );
    }

    #[test]
    fn w19_t23_zero_conflict_aegisub_import_calls_apply_live_theme() {
        use egui_kittest::kittest::Queryable;
        use std::cell::RefCell;
        use std::rc::Rc;

        let dir = std::env::temp_dir().join(format!(
            "hlouis_w19_t23_zero_conflict_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let cfg_path = dir.join("config.json");
        // Synthetic Aegisub config with 0 conflicts (only Audio Lead In differs).
        std::fs::write(
            &cfg_path,
            r#"{
                "Audio": { "Provider": "BestSource", "Lead": { "IN": 325 } },
                "Video": { "Provider": "BestSource", "Default Zoom": 7 },
                "Subtitle": {
                    "Edit Box": { "Font Face": "HLouis Sans" },
                    "Grid": { "Font Face": "HLouis Sans" }
                }
            }"#,
        )
        .expect("write");

        let mut init_settings = AppSettings::default();
        init_settings.appearance.theme_mode = ThemeMode::Dark;
        let settings = Rc::new(RefCell::new(init_settings));
        let cmds = Rc::new(RefCell::new(CommandRegistry::new_default()));
        let state = Rc::new(RefCell::new(PreferencesDialogState {
            active_page: PrefsPage::General,
            aegisub_config_path: cfg_path,
            system_is_dark: Some(true),
            ..Default::default()
        }));
        // Start ThemeController out-of-sync (Light) vs settings (Dark) so apply_live_theme has
        // an immediately observable effect on theme_ctl.spec().
        let theme = Rc::new(RefCell::new(ThemeController::new(
            ThemeSpec::Light,
            FontConfig::default(),
        )));
        let cat = Catalog::for_locale(Locale::En);

        let s_ui = Rc::clone(&settings);
        let c_ui = Rc::clone(&cmds);
        let dlg_ui = Rc::clone(&state);
        let t_ui = Rc::clone(&theme);
        let mut inited = false;
        let mut harness = Harness::builder()
            .with_size(egui::Vec2::new(820.0, 560.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut t = t_ui.borrow_mut();
                if !inited {
                    t.install_fonts(ui.ctx());
                    inited = true;
                }
                let mut st = dlg_ui.borrow_mut();
                let mut s = s_ui.borrow_mut();
                let mut c = c_ui.borrow_mut();
                let _ = show_preferences_dialog(ui, &mut st, &mut s, &mut t, &mut c, &cat);
            });
        harness.run();
        harness
            .get_by_label("Import my Aegisub settings...")
            .click();
        harness.run();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(
            state.borrow().pending_aegisub_import.is_none(),
            "0-conflict import must not open conflict modal"
        );
        assert_eq!(settings.borrow().audio.lead_in_ms, 325);
        assert_eq!(
            theme.borrow().spec(),
            ThemeSpec::Dark,
            "0-conflict Aegisub config import must call apply_live_theme"
        );
    }

    /// W22 D17: the undo row is labelled as a minimum, and hovering the label shows the hint
    /// with the current value (EN and VI). The setting itself is unchanged.
    #[test]
    fn w22_d17_undo_row_label_and_hover_hint_show_the_minimum() {
        use egui_kittest::kittest::Queryable;
        for (loc, label, hint) in [
            (
                Locale::En,
                "Minimum undo steps:",
                "Always keeps at least 123 steps; keeps more while within the memory limit.",
            ),
            (
                Locale::Vi,
                "Số bước Undo tối thiểu:",
                "Luôn giữ ít nhất 123 bước; nếu còn trong giới hạn bộ nhớ thì giữ thêm.",
            ),
        ] {
            let settings = std::rc::Rc::new(std::cell::RefCell::new(AppSettings::default()));
            settings.borrow_mut().general.undo_levels = 123;
            let mut state = PreferencesDialogState::default();
            let mut theme = ThemeController::new(ThemeSpec::Dark, FontConfig::default());
            let mut cmds = CommandRegistry::new_default();
            let cat = Catalog::for_locale(loc);
            let s_ui = std::rc::Rc::clone(&settings);
            let mut harness = Harness::builder()
                .with_size(egui::Vec2::new(720.0, 520.0))
                .build_ui(move |ui| {
                    ui.ctx()
                        .set_missing_glyph_policy(egui::MissingGlyphPolicy::Tofu);
                    ui.ctx()
                        .global_style_mut(|s| s.interaction.tooltip_delay = 0.0);
                    let mut s = s_ui.borrow_mut();
                    let _ = show_preferences_dialog(
                        ui, &mut state, &mut s, &mut theme, &mut cmds, &cat,
                    );
                });
            harness.run();
            assert!(
                harness.query_by_label(hint).is_none(),
                "{loc:?}: hint before hover"
            );
            // The value box is labelled by the label painted just left of it.
            let value_box = harness.get_by_label(label).rect();
            harness.hover_at(egui::pos2(value_box.left() - 12.0, value_box.center().y));
            harness.run_steps(6);
            assert!(
                harness.query_by_label(hint).is_some(),
                "{loc:?}: hovering {label:?} must show {hint:?}"
            );
            assert_eq!(settings.borrow().general.undo_levels, 123);
        }
    }
}
