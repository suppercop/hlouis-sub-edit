//! Main window shell composing the classic Aegisub 3.2.2 workspace layout (`egui 0.37`):
//! video top-left, audio top-right, edit box under audio, virtualised 200k-line grid at the
//! bottom, classic 9 top-level menus + single-row 16Ãƒâ€”16 vector icon toolbar + command palette
//! from [`commands`], draggable splitters, strict per-pane clip rects, full `ui-preferences` &
//! `ui-mkv-import` wiring, localized opaque foreground dialog chrome, live Light/Dark/EyeComfort
//! theme switching, and strict `request_repaint` discipline (zero continuous repaint when idle).

#![forbid(unsafe_code)]
#![allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

mod attachment_conflicts;
mod audio_commands;
mod dialogs_dispatch;
pub mod file_menu_state;
pub mod layout_presets;
mod line_filter_ui;
mod menus;
#[cfg(test)]
mod tests;
mod tone_marks;
mod toolbar;
pub mod undo_i18n;
pub use tone_marks::SCRIPT_INFO_TONE_STYLE_KEY;
pub use undo_i18n::localize_undo_description;

/// Default Win32 custom caption bar logical height (`30.0 * 1.05 * 1.03`, `W17b-01`) shared with `app`.
pub const CAPTION_BAR_HEIGHT: f32 = 31.5 * 1.03;

/// Minimum cooldown between consecutive `on_every_change` autosave writes (`1.5 s`, `BUG-S6-1`)
/// so rapid typing bursts coalesce instead of wiping the 10-version recovery ring buffer.
pub const ON_EVERY_CHANGE_MIN_GAP_NS: u64 = 1_500_000_000;

/// Dynamic logical caption bar height (`+3%` vs Wave 17) matching `app::render_windows_caption_bar`.
#[must_use]
pub fn caption_bar_height(grid_row_height: f32) -> f32 {
    (grid_row_height.max(12.0) * 1.05 * 1.05 * 1.03).clamp(16.0 * 1.05 * 1.03, 42.0 * 1.05 * 1.03)
}

use ass_core::{AssTime, EventKind, ScriptFile};
use audio_view::TimelineMarkerIndex;
use commands::{CommandRegistry, HotkeyContext, KeyChord};
use document::DocumentController;
use egui::{CursorIcon, Key, Panel, Pos2, Rect, Sense, Stroke, Ui, Vec2};
use hlouis_tools::{build_style_counts, preview_clean_in_scope, quick_select_by_style};
use i18n_catalog::{Catalog, Locale};
use keyframes::Timecodes;
use layout::{ComputedLayout, LayoutState, ViewMode};
use log_window::{LogWindowAction, LogWindowState, RingLogBuffer, show_log_window};
use menus::CachedMenuLabels;
use playback::{Clock, PlaybackConfig, PlaybackController};
use settings::{AppSettings, ThemeMode};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use template_doctor::lint_script;
use theme::{BaseTheme, Palette, ThemeSpec};
use timing_controller::{
    DialogueTimingController, QuickTimingConfig, SnapIndex, TimingControllerConfig,
    align_lines_to_consecutive_speech, compute_quick_timing_next_speech,
};
use toolbar::{ToolbarContextFlags, ToolbarStripCache};
use ui_audio::{AudioColumnProvider, AudioPanelState, show_audio_panel_with_snap};
use ui_dialogs::kanji_timer::KanjiTimerInputLine;
use ui_dialogs::{
    ActiveDialog, AutoMacroProgress, DialogAction, DialogHostState, HelpTopic, TrackerTab,
    show_active_dialog_with_timecodes, show_auto_macro_progress_modal, show_help_overlay_modal,
};
use ui_dialogs_extra::{
    AttachmentsAction, AttachmentsDialogState, ChooseEncodingAction, ChooseEncodingState,
    DummyVideoAction, DummyVideoConfig, DummyVideoDialogState, ExportDialogAction,
    ExportDialogState, ExportFilterRunners, FontAvailability, FontsCheckAction, FontsCheckState,
    MismatchPromptAction, PasteOverAction, PasteOverState, SortDialogAction, SortDialogState,
    VideoDetailsInfo, YCbCrMismatchInfo, build_set_ycbcr_command, detect_ycbcr_mismatch,
    resolve_split_byte_offset, show_attachments_manager, show_choose_encoding,
    show_dummy_video_dialog, show_export_dialog_with_runners, show_fonts_check,
    show_mismatch_prompt, show_paste_over, show_sort_dialog, show_video_details,
};
use ui_editbox::{
    EditBoxState, SecondSubPanelAction, SecondSubPanelState, show_edit_box,
    show_second_sub_panel_localized,
};
use ui_grid::{GridAction, SubtitleGridState, show_subtitle_grid_with_second_sub};
use ui_mkv_import::{MkvImportAction, MkvImportDialogState, show_mkv_import_dialog};
use ui_preferences::{
    HotkeysDialogAction, PreferencesDialogState, PrefsDialogAction, PrefsPage,
    StandaloneHotkeysState, import_aegisub_hotkeys_from_path_with_catalog, show_hotkeys_dialog,
    show_preferences_dialog,
};
use ui_style_manager::{
    StyleEditorAction, StyleEditorState, StyleManagerState, StyleManagerUiAction,
    StylePreviewTarget, show_style_editor, show_styles_manager,
};
use ui_theme::{FontConfig, ThemeController, clamp_window_pos, rgba};
use ui_video::{VideoFrameSupplier, VideoPanelAction, VideoPanelState, show_video_panel};

/// Per-`egui::Context` temp-data key recording whether bundled fonts have been installed onto it.
const SHELL_CTX_FONTS_READY_ID: &str = "hlouis_shell_ctx_fonts_ready";
const DETACHED_LOGO_64_RGBA: &[u8] = include_bytes!("../../../assets/icons/hlouis-logo-64.rgba");

fn detached_video_logo_icon() -> Arc<egui::IconData> {
    static ICON: std::sync::OnceLock<Arc<egui::IconData>> = std::sync::OnceLock::new();
    Arc::clone(ICON.get_or_init(|| {
        Arc::new(egui::IconData {
            rgba: DETACHED_LOGO_64_RGBA.to_vec(),
            width: 64,
            height: 64,
        })
    }))
}

#[derive(Debug, Clone)]
struct StatusTemplate {
    rendered: String,
    key: String,
    args: Vec<(String, String)>,
}

impl StatusTemplate {
    fn format_into(catalog: &Catalog, key: &str, args: &[(&str, &str)], out: &mut String) -> bool {
        // Only preset ratios carry a menu label key. Custom ratios and user text are literals.
        if let ("status-ar-override", [("mode-key", label_key)]) = (key, args) {
            let Some(label) = catalog.get(label_key) else {
                return false;
            };
            return catalog.format_into(key, &[("mode", label)], out);
        }
        catalog.format_into(key, args, out)
    }
}

/// Snapshot of the last computed logical pane rectangles (used for layout & zero-overlap checks).
#[derive(Debug, Clone, Copy)]
pub struct LastPaneRects {
    pub workspace: Rect,
    pub video: Option<Rect>,
    pub audio: Option<Rect>,
    pub edit_box: Option<Rect>,
    pub grid: Option<Rect>,
}

impl Default for LastPaneRects {
    fn default() -> Self {
        Self {
            workspace: Rect::NOTHING,
            video: None,
            audio: None,
            edit_box: None,
            grid: None,
        }
    }
}

/// Who controls the width of the video panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoSplit {
    /// The panel width follows the video display aspect (Fit mode).
    Auto,
    /// The user dragged the splitter.
    Manual,
}

/// Append-only UI bridge state for the optional second subtitle.
#[derive(Default)]
#[allow(clippy::struct_excessive_bools)]
pub struct SecondSubShellUi {
    pub open: bool,
    pub editable: bool,
    pub panel_state: SecondSubPanelState,
    pub pending_panel_action: SecondSubPanelAction,
    pub pending_copy_style: Option<(ass_core::AssStyle, bool)>,
    pub pending_second_style_edit: Option<(String, ass_core::EditCommand)>,
    /// Set whenever `StyleEditorAction::CommitScriptEdit` applies directly onto `second_sub` so
    /// `app-core` invalidates video/render caches immediately (`Opus #17`).
    pub second_style_committed: bool,
    /// Tracks whether `ActiveDialog::StyleEditor` is currently editing the second subtitle's styles.
    pub style_editor_targets_second: bool,
    /// Queued Second-Sub sort options (`(key, reverse, selected_only)`) for `app-core` (`Part A #2`).
    pub pending_second_sort: Option<(edit_ops::SortKey, bool, bool)>,
    /// Set when main styles changed so `app-core` syncs any open `second_sub` style list (`E-12`).
    pub styles_need_second_sync: bool,
}

/// Narrowest video panel the edit box takes width from (W22 D6, = `MinPanelSizes::video_w`).
const VIDEO_FLOOR_FOR_EDIT_W: f32 = 240.0;
/// Lowest height the audio panel gives up to the edit box (W22 D7): its toolbar plus a short
/// waveform stay usable when audio is loaded; an empty placeholder can compact further on small screens.
const AUDIO_FLOOR_FOR_EDIT_H: f32 = 84.0;
const EMPTY_AUDIO_FLOOR_FOR_EDIT_H: f32 = 32.0;
/// Lowest height the grid gives up to the edit box (W22 D7): header plus two rows, the same
/// floor the layout keeps for a fixed video zoom (`grid_h.min(72.0)`).
const GRID_FLOOR_FOR_EDIT_H: f32 = 72.0;

/// Positive shortfall `need - have`, or `0.0` (also for `NaN`).
#[inline]
fn shortfall(need: f32, have: f32) -> f32 {
    let s = need - have;
    if s > 0.5 { s } else { 0.0 }
}

/// W22 D6 / D7: in a small window the proportional split left the edit box too narrow for its
/// toolbar rows (they ran past its right edge) and too low for them (the subtitle text area
/// shrank to one cut line). Like Aegisub, whose edit box keeps its natural size while the
/// video / audio / grid take the rest, the edit box takes what it measured it needs
/// (`need_w`, `need_h`): width from the video panel (down to [`VIDEO_FLOOR_FOR_EDIT_W`]; not
/// at a fixed video zoom, `video_width_free == false`), then height from the audio panel
/// (down to [`AUDIO_FLOOR_FOR_EDIT_H`]) and last from the grid (down to
/// [`GRID_FLOOR_FOR_EDIT_H`]). Layouts that already give the edit box enough are unchanged.
#[must_use]
fn grow_edit_box(
    mut c: layout::ComputedLayout,
    need_w: f32,
    need_h: f32,
    video_width_free: bool,
    audio_floor_h: f32,
) -> layout::ComputedLayout {
    // Width: move the video | right-column splitter left.
    let short_w = shortfall(need_w, c.edit_box.w);
    if short_w > 0.0
        && video_width_free
        && let (Some(mut video), Some(mut tv)) = (c.video, c.top_v_splitter)
        && tv.x + tv.w <= c.edit_box.x + 0.5
    {
        let give = short_w.min(video.w - VIDEO_FLOOR_FOR_EDIT_W);
        if give > 0.0 {
            video.w -= give;
            tv.x -= give;
            c.edit_box.x -= give;
            c.edit_box.w += give;
            if let Some(a) = c.audio.as_mut() {
                a.x -= give;
                a.w += give;
            }
            if let Some(s) = c.audio_edit_splitter.as_mut() {
                s.x -= give;
                s.w += give;
            }
            c.video = Some(video);
            c.top_v_splitter = Some(tv);
        }
    }
    // Height, first from the audio panel above the edit box.
    let short_h = shortfall(need_h, c.edit_box.h);
    if short_h > 0.0
        && let (Some(mut audio), Some(mut split)) = (c.audio, c.audio_edit_splitter)
        && split.y + split.h <= c.edit_box.y + 0.5
    {
        let give = short_h.min(audio.h - audio_floor_h);
        if give > 0.0 {
            audio.h -= give;
            split.y -= give;
            c.edit_box.y -= give;
            c.edit_box.h += give;
            c.audio = Some(audio);
            c.audio_edit_splitter = Some(split);
        }
    }
    // Then from the grid below the top row (the whole top row grows).
    let short_h = shortfall(need_h, c.edit_box.h);
    if short_h > 0.0 {
        let give = short_h.min(c.grid.h - GRID_FLOOR_FOR_EDIT_H);
        if give > 0.0 {
            c.edit_box.h += give;
            if let Some(v) = c.video.as_mut() {
                v.h += give;
            }
            if let Some(tv) = c.top_v_splitter.as_mut() {
                tv.h += give;
            }
            c.main_h_splitter.y += give;
            c.grid.y += give;
            c.grid.h -= give;
        }
    }
    c
}

#[inline]
fn palette_is_light(pal: &Palette) -> bool {
    u16::from(pal.grid_bg.r) + u16::from(pal.grid_bg.g) + u16::from(pal.grid_bg.b) > 384
}

// Revisions restart at zero on document replacement, even while the video stays open.
#[derive(Clone, Copy, PartialEq, Eq)]
struct ActiveTimingKey {
    document: u64,
    line: usize,
    revision: u64,
}

impl ActiveTimingKey {
    fn new(doc: &DocumentController, line: usize) -> Self {
        Self {
            document: doc.instance_id(),
            line,
            revision: doc.non_text_revision(),
        }
    }

    fn same_line(self, other: Self) -> bool {
        self.document == other.document && self.line == other.line
    }
}

/// Full application shell state combining all UI panels, document, playback, settings, and telemetry.
#[allow(clippy::struct_excessive_bools)]
pub struct AppShell {
    pub doc: DocumentController,
    pub settings: AppSettings,
    pub layout_state: LayoutState,
    /// Whether the video panel sizes itself to the video aspect or the user took over the
    /// splitter (until the next video is attached).
    pub video_split: VideoSplit,
    pub theme: ThemeController,
    pub catalog: Catalog,
    pub commands: CommandRegistry,
    pub playback: Option<PlaybackController>,
    pub grid: SubtitleGridState,
    pub editbox: EditBoxState,
    pub audio: AudioPanelState,
    pub audio_markers: TimelineMarkerIndex,
    /// Available audio tracks `(stream_index, display_label)` in the open container.
    pub audio_tracks: Vec<(i32, String)>,
    /// Active audio `stream_index` currently playing/displayed (`None` when single/untracked).
    pub active_audio_track: Option<i32>,
    /// Deferred audio track switch selected from the `Audio -> Audio Track` menu.
    pub pending_audio_track_select: Option<i32>,
    /// Deferred spatial audio mode switch selected from `Audio -> Spatial Sound` (`app` drains every frame).
    pub pending_spatial_mode: Option<settings::SpatialSoundMode>,
    /// Available video tracks `(stream_index, display_label)` discovered on the open video container.
    pub video_tracks: Vec<(i32, String)>,
    /// Active video `stream_index` currently playing/displayed (`None` when single/untracked).
    pub active_video_track: Option<i32>,
    /// Deferred video track switch selected from the `Video -> Video Track` menu.
    pub pending_video_track_select: Option<i32>,
    /// Persistent state for the "Use Dummy Video" dialog (`Video -> Use Dummy Video...`).
    pub dummy_video_dialog: DummyVideoDialogState,
    /// Pending dummy-video configuration confirmed via the dialog (`app-core` consumes each frame).
    pub pending_dummy_video: Option<DummyVideoConfig>,
    pub dialogue_timing: DialogueTimingController,
    dialogue_timing_sync_key: Option<ActiveTimingKey>,
    last_video_marker_key: Option<(u32, u64)>,
    last_video_marker_pb_key: Option<(u32, u64)>,
    pub snap_index: SnapIndex,
    snap_index_key: Option<(u64, u64, u64, usize, bool)>,
    snap_index_epoch: u64,
    pub karaoke: Option<ui_audio::KaraokeTimingController>,
    karaoke_sync_key: Option<(u64, usize, u64, u32, u32)>,
    pub video: VideoPanelState,
    pub dialogs: DialogHostState,
    pub prefs_dialog: PreferencesDialogState,
    pub hotkeys_dialog: StandaloneHotkeysState,
    pub mkv_dialog: MkvImportDialogState,
    pub style_manager: StyleManagerState,
    pub style_editor: StyleEditorState,
    pub available_fonts: Vec<String>,
    pub attachments_dialog: AttachmentsDialogState,
    pending_attachment_batch: Option<attachment_conflicts::PendingAttachmentBatch>,
    pub fonts_check: FontsCheckState,
    pub choose_encoding: ChooseEncodingState,
    pub paste_over: PasteOverState,
    pub sort_dialog: SortDialogState,
    pub video_details: VideoDetailsInfo,
    pub ycbcr_mismatch: YCbCrMismatchInfo,
    pub export_dialog: ExportDialogState,
    pub loaded_timecodes: Option<Timecodes>,
    pub loaded_keyframes: Vec<u32>,
    pub keyframes_path: Option<PathBuf>,
    pub timecodes_path: Option<PathBuf>,
    loaded_video_frames: u32,
    loaded_audio_duration_ms: i64,
    pub layout_presets: layout_presets::LayoutPresetManager,
    pub headless_no_rfd: bool,
    pub clipboard_preview_lines: usize,
    pub pending_paste_over: Option<edit_ops::PasteOverMask>,
    pub pending_encoding_open: Option<(PathBuf, String)>,
    pub command_palette_open: bool,
    pub command_palette_query: String,
    command_palette_selected: usize,
    /// Optional host-supplied cross-document Undo/Redo descriptions (e.g. `Alt+Shift+3`
    /// applied to Second Subtitles while `EditTarget` is Main, `#S4`).
    pub cross_doc_undo_desc: Option<&'static str>,
    pub cross_doc_redo_desc: Option<&'static str>,
    pub script_name: String,
    pub status_message: String,
    status_template: Option<StatusTemplate>,
    /// Last non-silent error message (e.g. failed keyframe load/save), inspectable by hosts/tests.
    pub pending_error: Option<String>,
    /// Optional audio/video indexing progress shown to the right of the app name in the title bar.
    pub indexing_progress: Option<String>,
    /// Independent video indexing progress (e.g. `"Video 45%"`), cleared when video indexing finishes.
    pub video_indexing_progress: Option<String>,
    /// Independent audio indexing progress (e.g. `"Audio 30%"`), cleared when audio indexing finishes.
    pub audio_indexing_progress: Option<String>,
    /// Normalized video indexing progress in `0.0..=1.0` when active (displayed on video viewport).
    pub video_indexing_ratio: Option<f32>,
    /// Normalized audio indexing progress in `0.0..=1.0` when active (displayed on audio viewport).
    pub audio_indexing_ratio: Option<f32>,
    pub dropped_files: Vec<PathBuf>,
    pub last_autosave_ns: u64,
    pub autosave_interval_ns: u64,
    pub system_is_dark: bool,
    /// Current local minutes since midnight (`0..=1439`) pushed by host (`None` falls back to
    /// UTC system clock minutes).
    pub local_now_minutes: Option<u16>,
    pub last_pane_rects: LastPaneRects,
    /// Command IDs the shell does not handle itself (open video/audio, save, ...), drained by the
    /// application layer every frame.
    pub pending_commands: Vec<String>,
    /// System clipboard text supplied by `egui::Event::Paste` when pasting lines in the grid.
    pub pending_paste_text: Option<String>,
    /// Text queued by `edit/line/copy` or `edit/line/cut` to write to the system clipboard.
    pub pending_copy_text: Option<String>,
    /// Last action emitted by the video panel this frame (cleared by the host after handling).
    pub last_video_action: Option<ui_video::VideoPanelAction>,
    /// Last action emitted by the audio panel this frame (cleared by the host after handling).
    pub last_audio_action: Option<ui_audio::AudioPanelAction>,
    fonts_installed: bool,
    async_startup_fonts: bool,
    pending_font_defs: Option<std::sync::mpsc::Receiver<egui::FontDefinitions>>,
    needs_custom_font_sync: bool,
    needs_style_editor_font_refresh: bool,
    last_theme_rev: u64,
    cached_palette: Arc<Palette>,
    cached_is_light: bool,
    cached_palette_rev: u64,
    cached_menu_labels: CachedMenuLabels,
    cached_file_dropdown_inner_w: f32,
    chrome_shapes_buf: Vec<egui::Shape>,
    pub(crate) menu_bar_btn_rects: [Option<Rect>; 9],
    pub(crate) default_video_pane_right_x: Option<f32>,
    cached_layout: Option<(u32, u32, LayoutState, ComputedLayout)>,
    cached_active_timing: Option<(ActiveTimingKey, i64, i64)>,
    active_timing_lookups: u64,
    toolbar_strip: ToolbarStripCache,
    pub second_sub_ui: SecondSubShellUi,
    cached_filter_status: line_filter_ui::CachedFilterStatus,
    pub file_menu: file_menu_state::FileMenuState,
    /// Whether the main top vector-icon toolbar strip is shown (`View -> Show Main Toolbar`).
    pub show_main_toolbar: bool,
    /// When `true` (set by `app_core::EditorApp`), `"edit/undo"` and `"edit/redo"` are queued into
    /// `pending_commands` so `EditorApp` handles `second_sub`, `stage1_tracker`, and full UI/audio
    /// synchronization on the same frame.
    pub hosted_by_app_core: bool,
    /// Set by host layers (e.g. `app-core` modal prompts) so global hotkeys are suspended while an
    /// external modal prompt is open.
    pub external_modal_open: bool,
    /// Shared in-memory ring buffer rendered by `ActiveDialog::LogWindow` (`F-09`).
    pub ring_log: Arc<RingLogBuffer>,
    /// Cached render/filter state for `ActiveDialog::LogWindow` (`F-08`, `F-09`).
    pub log_window_state: LogWindowState,
    /// Clean Whitespace options forwarded to `app-core` when `hosted_by_app_core` is true (`E-02`).
    pub pending_hlouis_clean: Option<hlouis_tools::CleanOptions>,
    /// Selected MKV tracks and mode queued by `ActiveDialog::MkvImport` (`F-01`).
    pub pending_mkv_import: Option<(Vec<u64>, ui_mkv_import::MultiTrackMode)>,
    /// MKV track number whose 5-line preview was requested (`F-04`).
    pub pending_mkv_preview_track: Option<u64>,
    /// Most recently focused workspace pane for `HotkeyContext` routing (`E-06`).
    pub focused_pane: HotkeyContext,
    /// Pre-resolved `KP_*` numpad chords forwarded from platform `KeyLocation::Numpad` events
    /// before egui collapses them into `Key::Num0..9`/`Key::Enter` (`#61-ui`).
    pub pending_numpad_chords: Vec<KeyChord>,
    /// Modal progress + Cancel state for an in-flight background Automation 4 macro (`#31-ui`).
    pub auto_running_macro: Option<AutoMacroProgress>,
    /// Queued `SortLines` apply parameters `(key, reverse, selected_only, targets_second)` drained
    /// by `app-core` (`#116-ui`).
    pub pending_sort_request: Option<(edit_ops::SortKey, bool, bool, bool)>,
    /// Explicit target flag recorded when `ActiveDialog::SortLines` opens (`#126`).
    pub sort_targets_second: bool,
    pub(crate) sort_from_second_menu: bool,
    /// Plain-text problem report queued from `Event Log` (`#124-ui`).
    pub pending_problem_report_export: Option<String>,
    had_modal_open: bool,
    /// Dynamically registered Automation 4 `.lua` macro menu entries.
    pub automation_macros: Vec<AutomationMenuEntry>,
    /// Selected Automation 4 macro ID queued by clicking an entry in the Automation menu.
    pub pending_automation_macro_id: Option<String>,
    /// Pressed Lua dialog button label queued for coroutine resumption (`dialog/automation_lua/submit`).
    pub pending_automation_lua_submit: Option<String>,
    /// Script ID targeted by Automation Manager Reload/Remove actions.
    pub automation_script_action_id: Option<String>,
    /// True strictly on frames when the Automation dropdown menu is open (drives lazy load/validation).
    pub automation_menu_opened_this_frame: bool,
    /// Cached `(doc_instance_id, commit_id, has_karaoke_templates)` check for
    /// `Automation -> Apply Karaoke Template...`.
    kara_tpl_cache: Option<(u64, u64, bool)>,
    /// Cached FNV-1a signature for Tab 2 live AE/Mocha motion data parsing.
    last_motion_parse_key: Option<(u64, u64)>,
    /// Live scene-detection indicator displayed right-aligned on the main icon toolbar (`#18`).
    pub scene_detect_status: SceneDetectUiStatus,
    cached_toolbar_status_badge: CachedToolbarStatusBadge,
    cached_bottom_status: CachedBottomStatusGalley,
    /// Optional host-supplied process RSS in MiB rendered on the status bar when
    /// `settings.appearance.show_performance_overlay` is `true` (`W17-15` / `Opus-#13`).
    pub host_memory_mib: Option<f64>,
    perf_last_frame_ns: u64,
    perf_last_text_ns: u64,
    perf_last_has_ram: bool,
    perf_ema_dt_ms: f32,
    cached_perf_overlay: CachedBottomStatusGalley,
    palette_last_query: String,
    palette_matches: Vec<usize>,
    detached_pos_applied: bool,
    last_detached_theme_dark: Option<bool>,
    last_detached_title_locale: Option<Locale>,
    last_second_sub_main_doc_id: Option<u64>,
    last_second_sub_panel_h: f32,
    grid_ctx_shortcuts_key: Option<(Locale, u64)>,
    hlouis_clean_preview_key: Option<(u64, u64, u64, u64, hlouis_tools::CleanOptions)>,
    /// Undo budget last applied from Preferences. Every document installed through
    /// [`Self::install_doc`] (and every second subtitle) gets it, so New / Open / import never fall
    /// back to the `DocumentController` default while Settings say otherwise.
    undo_budget: UndoBudget,
}

/// Applied undo history budget: memory cap in bytes plus the minimum steps always kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UndoBudget {
    /// Approximate memory cap of the undo + redo stacks in bytes.
    pub max_bytes: usize,
    /// Minimum number of undo steps retained even when the memory cap is exceeded.
    pub min_steps: usize,
}

impl UndoBudget {
    /// Budget derived from `general.undo_memory_mb` / `general.undo_levels`.
    #[must_use]
    pub fn from_settings(settings: &AppSettings) -> Self {
        let max_bytes = usize::try_from(settings.general.undo_memory_mb)
            .unwrap_or(256)
            .saturating_mul(1024 * 1024);
        let min_steps = usize::try_from(settings.general.undo_levels.max(1)).unwrap_or(200);
        Self {
            max_bytes,
            min_steps,
        }
    }

    /// Applies this budget to `doc` (cheap: O(evicted steps), nothing evicted on a fresh doc).
    pub fn apply_to(self, doc: &mut DocumentController) {
        doc.set_undo_budget(self.max_bytes, self.min_steps);
    }
}

/// Live UI state of background scene-cut detection rendered right-aligned on the main toolbar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SceneDetectUiStatus {
    #[default]
    Hidden,
    Running(u8),
    Stopped(u8),
    Completed,
}

#[derive(Default)]
struct CachedToolbarStatusBadge {
    key: Option<(SceneDetectUiStatus, Locale, u32, u32, egui::Color32, u64)>,
    epoch: ui_theme::GalleyEpoch,
    text: String,
    galley: Option<Arc<egui::Galley>>,
}

#[derive(Default)]
struct CachedBottomStatusGalley {
    key: Option<(u64, u32, u32, egui::Color32, u64)>,
    epoch: ui_theme::GalleyEpoch,
    scratch: String,
    galley: Option<Arc<egui::Galley>>,
}

/// Discovered Automation 4 Lua macro entry displayed dynamically in the Automation menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutomationMenuEntry {
    pub macro_id: String,
    pub menu_path: String,
    pub description: String,
    pub enabled: bool,
    pub is_bundled: bool,
}

struct ShellInitParts {
    grid: SubtitleGridState,
    dialogs: DialogHostState,
    theme: ThemeController,
    cached_palette: Arc<Palette>,
    cached_is_light: bool,
    cached_palette_rev: u64,
    catalog: Catalog,
    cached_menu_labels: CachedMenuLabels,
    prefs_dialog: PreferencesDialogState,
    hotkeys_dialog: StandaloneHotkeysState,
    mkv_dialog: MkvImportDialogState,
    style_manager: StyleManagerState,
    style_editor: StyleEditorState,
    attachments_dialog: AttachmentsDialogState,
    fonts_check: FontsCheckState,
    choose_encoding: ChooseEncodingState,
    paste_over: PasteOverState,
    sort_dialog: SortDialogState,
    export_dialog: ExportDialogState,
}

/// Playback, seeking and view commands never edit the document, so `Select Color` stays open.
#[must_use]
pub fn command_keeps_colour_preview(cmd_id: &str) -> bool {
    ["video/", "playback/", "view/", "audio/play/"]
        .iter()
        .any(|p| cmd_id.starts_with(p))
        || matches!(cmd_id, "audio/stop" | "audio/go_to")
}

impl AppShell {
    /// Initializes grid, dialogs, theme, and localized menu labels from `script`.
    fn init_parts(script: &ScriptFile) -> ShellInitParts {
        let mut grid = SubtitleGridState::default();
        grid.sync_from_script(script);
        grid.model.set_folds(ass_core::extract_folds(script));
        let mut dialogs = DialogHostState::new();
        let script_style_names: Vec<String> =
            script.styles().map(|st| st.name().to_owned()).collect();
        if !script_style_names.is_empty() {
            dialogs.script_styles = script_style_names;
        }
        let theme = ThemeController::new(ThemeSpec::Light, FontConfig::default());
        let cached_palette = Arc::new(theme.palette().clone());
        let cached_is_light = palette_is_light(&cached_palette);
        let cached_palette_rev = theme.revision();
        let catalog = Catalog::for_locale(Locale::En);
        let cached_menu_labels = CachedMenuLabels::from_catalog(&catalog);
        ShellInitParts {
            grid,
            dialogs,
            theme,
            cached_palette,
            cached_is_light,
            cached_palette_rev,
            catalog,
            cached_menu_labels,
            prefs_dialog: PreferencesDialogState::default(),
            hotkeys_dialog: StandaloneHotkeysState::default(),
            mkv_dialog: MkvImportDialogState::default(),
            style_manager: StyleManagerState::default(),
            style_editor: StyleEditorState::default(),
            attachments_dialog: AttachmentsDialogState::default(),
            fonts_check: FontsCheckState::default(),
            choose_encoding: ChooseEncodingState::default(),
            paste_over: PasteOverState::default(),
            sort_dialog: SortDialogState::default(),
            export_dialog: ExportDialogState::default(),
        }
    }

    /// Creates a new shell initialized with `script` and no media attached.
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn new(script: ScriptFile) -> Self {
        let p = Self::init_parts(&script);
        let mut shell = Self {
            doc: DocumentController::new(script),
            settings: AppSettings::default(),
            layout_state: LayoutState::default(),
            video_split: VideoSplit::Auto,
            theme: p.theme,
            catalog: p.catalog,
            commands: CommandRegistry::new_default(),
            playback: None,
            grid: p.grid,
            editbox: EditBoxState::default(),
            audio: AudioPanelState::new(0),
            audio_markers: TimelineMarkerIndex::new(Vec::new(), Vec::new()),
            audio_tracks: Vec::new(),
            active_audio_track: None,
            pending_audio_track_select: None,
            pending_spatial_mode: None,
            video_tracks: Vec::new(),
            active_video_track: None,
            pending_video_track_select: None,
            dummy_video_dialog: DummyVideoDialogState::default(),
            pending_dummy_video: None,
            dialogue_timing: DialogueTimingController::new(TimingControllerConfig::default(), 0),
            dialogue_timing_sync_key: None,
            last_video_marker_key: None,
            last_video_marker_pb_key: None,
            snap_index: SnapIndex::default(),
            snap_index_key: None,
            snap_index_epoch: 0,
            karaoke: None,
            karaoke_sync_key: None,
            video: VideoPanelState::new(0, 0),
            dialogs: p.dialogs,
            prefs_dialog: p.prefs_dialog,
            hotkeys_dialog: p.hotkeys_dialog,
            mkv_dialog: p.mkv_dialog,
            style_manager: p.style_manager,
            style_editor: p.style_editor,
            available_fonts: Vec::new(),
            attachments_dialog: p.attachments_dialog,
            pending_attachment_batch: None,
            fonts_check: p.fonts_check,
            choose_encoding: p.choose_encoding,
            paste_over: p.paste_over,
            sort_dialog: p.sort_dialog,
            video_details: VideoDetailsInfo::default(),
            ycbcr_mismatch: YCbCrMismatchInfo::default(),
            export_dialog: p.export_dialog,
            loaded_timecodes: None,
            loaded_keyframes: Vec::new(),
            keyframes_path: None,
            timecodes_path: None,
            loaded_video_frames: 0,
            loaded_audio_duration_ms: 0,
            layout_presets: layout_presets::LayoutPresetManager::default(),
            headless_no_rfd: false,
            clipboard_preview_lines: 0,
            pending_paste_over: None,
            pending_encoding_open: None,
            command_palette_open: false,
            command_palette_query: String::new(),
            command_palette_selected: 0,
            cross_doc_undo_desc: None,
            cross_doc_redo_desc: None,
            script_name: "Untitled.ass".to_owned(),
            status_message: String::new(),
            status_template: None,
            pending_error: None,
            indexing_progress: None,
            video_indexing_progress: None,
            audio_indexing_progress: None,
            video_indexing_ratio: None,
            audio_indexing_ratio: None,
            dropped_files: Vec::new(),
            last_autosave_ns: 0,
            autosave_interval_ns: 0,
            system_is_dark: true,
            local_now_minutes: None,
            last_pane_rects: LastPaneRects::default(),
            pending_commands: Vec::new(),
            pending_paste_text: None,
            pending_copy_text: None,
            last_video_action: None,
            last_audio_action: None,
            fonts_installed: false,
            async_startup_fonts: false,
            pending_font_defs: None,
            needs_custom_font_sync: false,
            needs_style_editor_font_refresh: false,
            last_theme_rev: 0,
            cached_palette: p.cached_palette,
            cached_is_light: p.cached_is_light,
            cached_palette_rev: p.cached_palette_rev,
            cached_menu_labels: p.cached_menu_labels,
            cached_file_dropdown_inner_w: 250.0,
            chrome_shapes_buf: Vec::with_capacity(32),
            menu_bar_btn_rects: [None; 9],
            default_video_pane_right_x: None,
            automation_macros: Vec::new(),
            pending_automation_macro_id: None,
            pending_automation_lua_submit: None,
            automation_script_action_id: None,
            automation_menu_opened_this_frame: false,
            kara_tpl_cache: None,
            last_motion_parse_key: None,
            scene_detect_status: SceneDetectUiStatus::Hidden,
            cached_toolbar_status_badge: CachedToolbarStatusBadge::default(),
            cached_bottom_status: CachedBottomStatusGalley::default(),
            host_memory_mib: None,
            perf_last_frame_ns: 0,
            perf_last_text_ns: 0,
            perf_last_has_ram: false,
            perf_ema_dt_ms: 0.0,
            cached_perf_overlay: CachedBottomStatusGalley::default(),
            palette_last_query: String::new(),
            palette_matches: Vec::new(),
            cached_layout: None,
            cached_active_timing: None,
            active_timing_lookups: 0,
            toolbar_strip: ToolbarStripCache::default(),
            second_sub_ui: SecondSubShellUi::default(),
            cached_filter_status: line_filter_ui::CachedFilterStatus::default(),
            file_menu: file_menu_state::FileMenuState::default(),
            show_main_toolbar: true,
            hosted_by_app_core: false,
            external_modal_open: false,
            ring_log: Arc::new(RingLogBuffer::new(4096)),
            log_window_state: LogWindowState::default(),
            pending_hlouis_clean: None,
            pending_mkv_import: None,
            pending_mkv_preview_track: None,
            focused_pane: HotkeyContext::SubtitleGrid,
            pending_numpad_chords: Vec::new(),
            auto_running_macro: None,
            pending_sort_request: None,
            sort_targets_second: false,
            sort_from_second_menu: false,
            pending_problem_report_export: None,
            had_modal_open: false,
            detached_pos_applied: false,
            last_detached_theme_dark: None,
            last_detached_title_locale: None,
            last_second_sub_main_doc_id: None,
            last_second_sub_panel_h: 0.0,
            grid_ctx_shortcuts_key: None,
            hlouis_clean_preview_key: None,
            undo_budget: UndoBudget::from_settings(&AppSettings::default()),
        };
        shell.undo_budget.apply_to(&mut shell.doc);
        shell.file_menu.max_recent_files =
            usize::try_from(shell.settings.general.max_recent_files.clamp(1, 64)).unwrap_or(64);
        shell.sync_autosave_interval_from_settings();
        shell.sync_audio_from_prefs();
        shell.sync_grid_theme_overrides();
        shell
    }

    /// Classifies the currently focused keyboard text input (`[C2]` / `#6` / `#L4`),
    /// distinguishing Row 4 `Subtitle Text`, non-Row-4 `EditBox` sub-fields (`Start`, `End`,
    /// `Duration`, `Layer`, `Margin L/R/V`, `Actor`, `Effect`), and the Quick Filter bar from
    /// floating/modal dialogs (`Order::Middle`+).
    fn detect_text_input_focus(&self, ctx: &egui::Context) -> TextInputFocus {
        if !ctx.egui_wants_keyboard_input() {
            return TextInputFocus::None;
        }
        if self.editbox.text_has_focus {
            return TextInputFocus::EditBox;
        }
        if let Some(fid) = ctx.memory(egui::Memory::focused)
            && let Some(resp) = ctx.read_response(fid)
            && resp.layer_id.order == egui::Order::Background
        {
            let center = resp.rect.center();
            if self
                .last_pane_rects
                .edit_box
                .is_some_and(|r| r.contains(center))
            {
                return TextInputFocus::EditBoxField;
            }
            if self.grid.filter.open
                && self
                    .last_pane_rects
                    .grid
                    .is_some_and(|r| r.contains(center))
            {
                return TextInputFocus::QuickFilter;
            }
        }
        TextInputFocus::OtherText
    }

    fn resolve_chord_command(
        &self,
        chord: KeyChord,
        raw_key: Option<(egui::Modifiers, Key)>,
        text_focus: TextInputFocus,
        audio_ok: bool,
        video_ok: bool,
    ) -> Option<&str> {
        if is_numpad_key_chord(chord) && !self.settings.audio.medusa_hotkeys {
            return None;
        }
        if text_focus != TextInputFocus::None {
            if let Some((mods, key)) = raw_key {
                let is_find_next_f3 = key == Key::F3 && !mods.alt;
                if matches!(
                    text_focus,
                    TextInputFocus::EditBox | TextInputFocus::EditBoxField
                ) {
                    let is_text_clip_or_sel = mods.ctrl
                        && !mods.shift
                        && !mods.alt
                        && matches!(key, Key::A | Key::C | Key::X | Key::V);
                    if is_text_clip_or_sel {
                        return None;
                    }
                    if (mods.ctrl || mods.alt) || is_find_next_f3 {
                        let editbox_cmd = (text_focus == TextInputFocus::EditBox)
                            .then(|| {
                                self.commands
                                    .lookup_in_context(HotkeyContext::SubtitleEditBox, chord)
                            })
                            .flatten();
                        return editbox_cmd
                            .or_else(|| {
                                self.commands
                                    .lookup_in_context(HotkeyContext::Always, chord)
                            })
                            .or_else(|| {
                                self.commands
                                    .lookup_in_context(HotkeyContext::Default, chord)
                            })
                            .or_else(|| {
                                self.commands
                                    .lookup_in_context(HotkeyContext::SubtitleGrid, chord)
                                    .filter(|&id| id == "edit/line/paste/over")
                            });
                    }
                    if is_non_printable_always_key(chord, raw_key) {
                        return self
                            .commands
                            .lookup_in_context(HotkeyContext::Always, chord);
                    }
                    return None;
                }
                let is_native_edit = mods.ctrl
                    && !mods.alt
                    && !mods.shift
                    && matches!(key, Key::A | Key::C | Key::X | Key::V | Key::Y | Key::Z);
                if is_native_edit {
                    return None;
                }
                if (mods.ctrl || mods.alt)
                    || is_find_next_f3
                    || is_non_printable_always_key(chord, raw_key)
                {
                    if text_focus == TextInputFocus::QuickFilter {
                        return self
                            .commands
                            .lookup_in_context(HotkeyContext::Always, chord)
                            .or_else(|| {
                                self.commands
                                    .lookup_in_context(HotkeyContext::Default, chord)
                                    .filter(|&id| id == "edit/find_replace")
                            });
                    }
                    return self
                        .commands
                        .lookup_in_context(HotkeyContext::Always, chord);
                }
                return None;
            }
            return self
                .commands
                .lookup_in_context(HotkeyContext::Always, chord);
        }

        match self.focused_pane {
            HotkeyContext::Audio if audio_ok => self.commands.lookup(HotkeyContext::Audio, chord),
            HotkeyContext::Video if video_ok => self.commands.lookup(HotkeyContext::Video, chord),
            _ => self
                .commands
                .lookup(HotkeyContext::SubtitleGrid, chord)
                .or_else(|| {
                    let is_plain_space = matches!(
                        raw_key,
                        Some((m, Key::Space))
                            if !m.ctrl && !m.alt && !m.shift && !m.mac_cmd && !m.command
                    );
                    (audio_ok && is_plain_space)
                        .then(|| self.commands.lookup_in_context(HotkeyContext::Audio, chord))
                        .flatten()
                }),
        }
    }

    #[allow(
        clippy::too_many_arguments,
        clippy::fn_params_excessive_bools,
        clippy::too_many_lines
    )]
    fn dispatch_viewport_input_events(
        &mut self,
        ctx: &egui::Context,
        pressed: &[(egui::Modifiers, Key, Option<Key>)],
        saw_copy: bool,
        saw_cut: bool,
        pasted_text: Option<String>,
        audio_ok: bool,
        video_ok: bool,
    ) {
        let in_text = ctx.egui_wants_keyboard_input();
        let text_focus = self.detect_text_input_focus(ctx);
        let in_editbox_any = matches!(
            text_focus,
            TextInputFocus::EditBox | TextInputFocus::EditBoxField
        );
        let mut handled_copy = false;
        let mut handled_cut = false;
        let mut handled_paste = false;
        if !in_text {
            if saw_copy {
                self.execute_command("edit/line/copy");
                handled_copy = true;
            }
            if saw_cut {
                self.execute_command("edit/line/cut");
                handled_cut = true;
            }
            if let Some(txt) = pasted_text {
                self.pending_paste_text = Some(txt);
                self.execute_command("edit/line/paste");
                handled_paste = true;
            }
        }
        for &(mods, key, physical_key) in pressed {
            if self.any_modal_open() {
                break;
            }
            // `#S4`: Windows egui-winit maps Alt+Shift+1 to `Key::Exclamationmark` with
            // `physical_key: Some(Key::Num1)`. Resolve shifted digit fallback cleanly.
            let effective_key = if key == Key::Exclamationmark && mods.shift {
                Key::Num1
            } else {
                key
            };
            let Some(chord) = ui_preferences::hotkeys_editor::egui_key_to_chord(
                effective_key,
                mods,
            )
            .or_else(|| {
                physical_key
                    .and_then(|pk| ui_preferences::hotkeys_editor::egui_key_to_chord(pk, mods))
            }) else {
                continue;
            };
            if is_numpad_key_chord(chord) && !self.settings.audio.medusa_hotkeys {
                continue;
            }
            let cmd = self.resolve_chord_command(
                chord,
                Some((mods, effective_key)),
                text_focus,
                audio_ok,
                video_ok,
            );
            if let Some(cmd_id) = cmd {
                if mods.alt && !mods.ctrl && !mods.command && !mods.mac_cmd {
                    // egui-winit may also send Text for Alt/Alt+Shift shortcuts (incl. `!`, `@`, `#`).
                    // Only consume the adjacent matching pair, not AltGr, IME or other typing this frame.
                    ctx.input_mut(|i| {
                        if let Some(at) = i.events.windows(2).position(|pair| {
                            matches!(&pair[0], egui::Event::Key { key: k, modifiers: m, pressed: true, .. }
                                if *k == key && *m == mods)
                                && matches!(&pair[1], egui::Event::Text(t)
                                    if t.len() == 1
                                        && (Key::from_name(t) == Some(key)
                                            || Key::from_name(t) == Some(effective_key)
                                            || (mods.shift
                                                && matches!(
                                                    (effective_key, t.as_str()),
                                                    (Key::Num1, "!")
                                                        | (Key::Num2, "@")
                                                        | (Key::Num3, "#")
                                                ))))
                        }) {
                            i.events.drain(at..at + 2);
                        }
                    });
                }
                let already_handled_clipboard = (cmd_id == "edit/line/copy" && handled_copy)
                    || (cmd_id == "edit/line/cut" && handled_cut)
                    || (cmd_id == "edit/line/paste" && handled_paste);
                if already_handled_clipboard {
                    ctx.input_mut(|i| {
                        let _ = i.consume_key(mods, key);
                    });
                    continue;
                }
                let owned = cmd_id.to_owned();
                match owned.as_str() {
                    "edit/line/copy" => handled_copy = true,
                    "edit/line/cut" => handled_cut = true,
                    "edit/line/paste" => handled_paste = true,
                    _ => {}
                }
                if (in_editbox_any
                    && matches!(
                        owned.as_str(),
                        "edit/undo" | "edit/redo" | "edit/line/paste/over"
                    ))
                    || (text_focus == TextInputFocus::QuickFilter
                        && matches!(
                            owned.as_str(),
                            "edit/find" | "edit/find_replace" | "edit/find_next"
                        ))
                    || (!in_text
                        && matches!(
                            owned.as_str(),
                            "edit/line/copy" | "edit/line/cut" | "edit/line/paste"
                        ))
                {
                    ctx.input_mut(|i| {
                        let _ = i.consume_key(mods, key);
                    });
                }
                if self.would_duplicate_modal_picker_command(&owned) {
                    continue;
                }
                self.execute_command(&owned);
            }
        }
    }

    /// Unconditionally resets audio waveform markers, snap hints, `dialogue_timing`, and edit-box
    /// cache to match the active document event (used after Undo/Redo even when an uncommitted
    /// sub-centisecond audio marker offset was present).
    pub fn sync_audio_selection_on_undo_redo(&mut self) {
        self.editbox.invalidate_cache();
        self.cached_active_timing = None;
        self.dialogue_timing_sync_key = None;
        self.audio.dragging = None;
        self.audio.start_snapped_keyframe_ms = None;
        self.audio.end_snapped_keyframe_ms = None;
        self.audio.active_snap_hint = None;
        self.karaoke = None;
        self.karaoke_sync_key = None;
        if let Some(active) = self.doc.active_line()
            && let Some(ev) = self
                .doc
                .script()
                .events_section()
                .and_then(|s| s.get_event(active))
        {
            let s = i64::from(ev.start().as_cs()) * 10;
            let e = (i64::from(ev.end().as_cs()) * 10).max(s);
            self.audio.active_selection = timing_controller::TimeRangeMs {
                start_ms: s,
                end_ms: e,
            };
            self.dialogue_timing.select_line(active, ev);
            self.dialogue_timing_sync_key = Some(ActiveTimingKey::new(&self.doc, active));
        } else {
            self.audio.active_selection = timing_controller::TimeRangeMs {
                start_ms: 0,
                end_ms: 0,
            };
        }
    }

    pub fn scroll_audio_viewport_to_fit_ms(
        &mut self,
        start_ms: i64,
        end_ms: i64,
        edited_end_only: bool,
    ) {
        let vis = self.audio.viewport.visible_range_ms();
        let (s, e) = if start_ms <= end_ms {
            (start_ms, end_ms)
        } else {
            (end_ms, start_ms)
        };
        if s < vis.start_ms || e > vis.end_ms {
            let vis_span = f64::from(self.audio.viewport.width_px.max(1.0))
                * self.audio.viewport.ms_per_px.max(0.01);
            if vis_span > 0.0 {
                let target = if (e - s) as f64 <= vis_span {
                    (((s + e) as f64) * 0.5 - vis_span * 0.5).max(0.0)
                } else if edited_end_only {
                    ((e as f64) - vis_span * 0.85).max(0.0)
                } else {
                    ((s as f64) - (vis_span * 0.15).min(500.0)).max(0.0)
                };
                self.audio.viewport.scroll_to_ms(target, true);
            }
        }
    }

    /// Immediately mirrors an `EditBox` non-text timing change onto audio selection, dialogue
    /// timing controller, video overlay timing, and audio viewport scroll (`#17`).
    pub fn sync_after_editbox_timing_change(&mut self) {
        self.cached_active_timing = None;
        self.dialogue_timing_sync_key = None;
        let edited_end_only = self
            .editbox
            .last_committed_time_edit
            .is_some_and(|(_, cs, ce)| !cs && ce);
        if let Some(active) = self.doc.active_line()
            && let Some(ev) = self
                .doc
                .script()
                .events_section()
                .and_then(|s| s.get_event(active))
        {
            let timing_key = ActiveTimingKey::new(&self.doc, active);
            let start_ms = i64::from(ev.start().as_cs()) * 10;
            let end_ms = (i64::from(ev.end().as_cs()) * 10).max(start_ms);
            self.cached_active_timing = Some((timing_key, start_ms, end_ms));
            self.video.active_line_start_ms = start_ms;
            self.video.active_line_end_ms = end_ms;
            self.dialogue_timing.select_line(active, ev);
            self.dialogue_timing_sync_key = Some(timing_key);
            self.audio.active_selection = timing_controller::TimeRangeMs { start_ms, end_ms };
            self.audio.start_snapped_keyframe_ms = None;
            self.audio.end_snapped_keyframe_ms = None;
            self.scroll_audio_viewport_to_fit_ms(start_ms, end_ms, edited_end_only);
        }
    }

    /// Returns local minutes since midnight (`local_now_minutes` if set, else UTC fallback).
    #[must_use]
    pub fn effective_now_minutes(&self) -> u16 {
        self.local_now_minutes.unwrap_or_else(|| {
            let secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            ((secs / 60) % 1_440) as u16
        })
    }

    fn tick_eye_comfort(&mut self, ctx: &egui::Context) {
        let prefs = &self.settings.appearance;
        if !prefs.eye_comfort_schedule_enabled
            || prefs.eye_comfort_from_min == prefs.eye_comfort_to_min
            || !matches!(
                prefs.theme_mode,
                ThemeMode::System | ThemeMode::Light | ThemeMode::Dark | ThemeMode::AquaSplash
            )
        {
            return;
        }

        // Update only the live palette (including a Preferences preview), not saved settings.
        let minute = self.effective_now_minutes();
        self.theme
            .sync_from_prefs(prefs, self.system_is_dark, minute);

        // Wake an idle window on the next minute boundary, not 60 s after the last input.
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        ctx.request_repaint_after(std::time::Duration::from_millis(
            60_000 - (ms % 60_000) as u64,
        ));
    }

    /// Synchronizes Edit Box & Grid spellcheck enabled state directly from `settings.spellcheck.enabled`.
    pub fn sync_spellcheck_enabled(&mut self) {
        let sc_enabled = self.settings.spellcheck.enabled;
        if self.editbox.spellcheck_enabled != sc_enabled {
            self.editbox.spellcheck_enabled = sc_enabled;
            self.editbox.spell_errors_key = None;
            if !sc_enabled {
                self.editbox.spell_errors.clear();
            }
        }
        self.grid.spell.enabled = sc_enabled;
        if !sc_enabled {
            self.grid.spell.clear();
        }
    }

    /// Applies `settings.video.default_zoom_idx` (`8` = Fit, `1..=7` = `25%..=100%`) onto `self.video`.
    pub fn apply_default_video_zoom_from_prefs(&mut self) {
        let idx = self.settings.video.default_zoom_idx;
        if idx == 8 {
            self.video.zoom_mode = ui_video::ZoomMode::Fit;
            self.video.zoom_tenths = 1000;
        } else {
            self.video.zoom_mode = ui_video::ZoomMode::Fixed;
            self.video.zoom_tenths = if (1..=7).contains(&idx) {
                (u16::from(idx) + 1) * 125
            } else if idx == 0 {
                250
            } else {
                1000
            };
        }
        self.video_split = VideoSplit::Auto;
    }

    /// Persists current custom workspace layout presets into `self.settings.ui_state.layout_presets`.
    pub fn sync_layout_presets_to_settings(&mut self) {
        self.settings.ui_state.layout_presets = self.layout_presets.to_saved_presets();
    }

    /// Loads custom workspace layout presets from `self.settings.ui_state.layout_presets`.
    pub fn apply_layout_presets_from_settings(&mut self) {
        self.layout_presets
            .load_custom_presets(&self.settings.ui_state.layout_presets);
    }

    /// Undo budget last applied from Preferences (what every new / opened document gets).
    #[must_use]
    pub const fn undo_budget(&self) -> UndoBudget {
        self.undo_budget
    }

    /// Applies the applied Preferences undo budget to `doc` (used for second subtitles).
    pub fn apply_undo_budget_to(&self, doc: &mut DocumentController) {
        self.undo_budget.apply_to(doc);
    }

    /// Replaces the main document with `doc`, giving it the applied undo budget first. Every path
    /// that creates or replaces the main document (New, Open, import, recovery, ...) must go
    /// through here so none can fall back to the `DocumentController` default budget.
    pub fn install_doc(&mut self, mut doc: DocumentController) {
        self.pending_attachment_batch = None;
        if self.dialogs.open == Some(ActiveDialog::AttachmentConflicts) {
            self.dialogs.open = None;
        }
        self.undo_budget.apply_to(&mut doc);
        self.doc = doc;
        if self.editbox.target_doc_slot == 0 {
            self.editbox.invalidate_cache();
        }
        self.kara_tpl_cache = None;
        self.hlouis_clean_preview_key = None;
        self.dialogs.hlouis_clean_preview = None;
        self.karaoke = None;
        self.karaoke_sync_key = None;
        self.cached_active_timing = None;
        self.dialogue_timing_sync_key = None;
        self.snap_index_key = None;
        self.last_second_sub_main_doc_id = None;
        self.second_sub_ui.panel_state.clear();
        self.sync_script_style_names();
        // Only the custom destination and preferred mode survive a document switch.
        // In particular, never let a previous source override scale this script.
        self.dialogs.restore_resample_snapshot();
        if self.dialogs.open == Some(ActiveDialog::Resample) {
            self.dialogs.open = None;
        }
        let d = &mut self.dialogs.models.resample;
        *d = dialogs_model::ResampleDialog {
            dest_x: d.dest_x,
            dest_y: d.dest_y,
            ar_mode: d.ar_mode,
            ..dialogs_model::ResampleDialog::default()
        };
        self.dialogs.resample_extra = ui_dialogs::ResampleExtraState::default();
    }

    /// Synchronizes all live UI, typography, theme, audio, and layout runtime state from `self.settings`.
    pub fn sync_runtime_from_prefs(&mut self) {
        if self
            .settings
            .general
            .language
            .to_ascii_lowercase()
            .starts_with("vi")
        {
            self.set_locale(Locale::Vi);
        } else {
            self.set_locale(Locale::En);
        }
        let now_min = self.effective_now_minutes();
        self.theme
            .sync_from_prefs(&self.settings.appearance, self.system_is_dark, now_min);

        let grid_px = if self.settings.appearance.grid_font_size == 9 {
            12.0
        } else {
            (self.settings.appearance.grid_font_size as f32 * (4.0 / 3.0)).clamp(8.0, 96.0)
        };
        let edit_px = if self.settings.appearance.edit_box_font_size == 11 {
            13.0
        } else {
            (self.settings.appearance.edit_box_font_size as f32 + 2.0).clamp(8.0, 96.0)
        };
        let mut fc = self.theme.fonts().clone();
        if (fc.grid_size - grid_px).abs() > 0.01 || (fc.edit_box_size - edit_px).abs() > 0.01 {
            fc.grid_size = grid_px;
            fc.edit_box_size = edit_px;
            let _ = self.theme.set_fonts(fc);
        }

        self.sync_grid_theme_overrides();
        if let Some(show_style) = self.settings.unknown_bool("grid_show_col_style") {
            self.grid.model.columns.style = show_style;
        }
        if let Some(show_second) = self.settings.unknown_bool("grid_show_col_second") {
            self.grid.model.columns.second = show_second;
        }
        let iface = &self.settings.interface;
        self.grid.model.columns.layer = iface.show_col_layer;
        self.grid.model.columns.actor = iface.show_col_actor;
        self.grid.model.columns.effect = iface.show_col_effect;
        self.grid.model.columns.cps = iface.show_col_cps;
        self.grid.model.columns.margin_l = self
            .settings
            .unknown_bool("grid_show_col_margin_l")
            .unwrap_or(iface.show_col_margins);
        self.grid.model.columns.margin_r = self
            .settings
            .unknown_bool("grid_show_col_margin_r")
            .unwrap_or(iface.show_col_margins);
        self.grid.model.columns.margin_v = self
            .settings
            .unknown_bool("grid_show_col_margin_v")
            .unwrap_or(iface.show_col_margins);
        self.grid.cps_warn_threshold = iface.cps_warn_threshold;
        self.grid.cps_error_threshold = iface.cps_error_threshold;
        self.grid.highlight_visible_subtitles = iface.highlight_visible_subtitles;
        self.grid.smart_timing_enabled = self.settings.audio.smart_timing;
        self.grid.apply_interface_prefs(iface, self.doc.script());
        self.show_main_toolbar = iface.show_toolbar;
        self.editbox.enable_call_tips = iface.enable_call_tips;
        self.editbox.overwrite_time_boxes = iface.overwrite_time_boxes;
        if self.editbox.shift_enter_mode != ui_editbox::ShiftEnterMode::CommitAndNextLine {
            self.editbox.shift_enter_mode = if iface.shift_enter_adds_soft_break {
                ui_editbox::ShiftEnterMode::InsertSoftNewline
            } else {
                ui_editbox::ShiftEnterMode::InsertHardNewline
            };
        }
        self.editbox.enable_syntax_highlighting = iface.enable_syntax_highlighting;
        self.editbox.max_chars_per_line = iface.max_chars_per_line;
        self.editbox.cps_warn_threshold = iface.cps_warn_threshold;
        self.editbox.cps_error_threshold = iface.cps_error_threshold;
        self.editbox.ignore_whitespace = iface.ignore_whitespace;
        self.editbox.ignore_punctuation = iface.ignore_punctuation;
        self.dialogs.translation_assistant.skip_whitespace = iface.skip_whitespace_translation;
        self.needs_custom_font_sync = true;
        self.file_menu.max_recent_files =
            usize::try_from(self.settings.general.max_recent_files.clamp(1, 64)).unwrap_or(64);
        self.sync_spellcheck_enabled();
        self.undo_budget = UndoBudget::from_settings(&self.settings);
        self.undo_budget.apply_to(&mut self.doc);
        self.sync_audio_from_prefs();
        self.sync_video_prefs();
        self.sync_autosave_interval_from_settings();
        self.apply_layout_presets_from_settings();
    }

    fn rollback_preferences_session(&mut self) {
        self.prefs_dialog
            .cancel_session(&mut self.settings, &mut self.commands);
        self.sync_runtime_from_prefs();
    }

    /// Requests a custom Grid/`EditBox` font family re-registration on the next frame.
    pub fn request_custom_font_sync(&mut self) {
        self.needs_custom_font_sync = true;
    }

    /// Clears the pending Style Editor font-list refresh flag once `app-core` has already refreshed.
    pub fn clear_style_editor_font_refresh(&mut self) {
        self.needs_style_editor_font_refresh = false;
    }

    /// Enables non-blocking background system/CJK font loading on Frame 1 (for interactive GUI
    /// startup; tests and headless benchmarks keep synchronous deterministic font installation).
    pub fn enable_fast_startup_fonts(&mut self) {
        self.async_startup_fonts = true;
    }

    fn format_scene_detect_label(catalog: &Catalog, status: SceneDetectUiStatus, out: &mut String) {
        out.clear();
        let pct = match status {
            SceneDetectUiStatus::Running(p) | SceneDetectUiStatus::Stopped(p) => p,
            SceneDetectUiStatus::Completed | SceneDetectUiStatus::Hidden => 100,
        };
        let mut pct_buf = [0u8; 3];
        let pct_str = if pct >= 100 {
            "100"
        } else if pct >= 10 {
            pct_buf[0] = b'0' + (pct / 10);
            pct_buf[1] = b'0' + (pct % 10);
            std::str::from_utf8(&pct_buf[..2]).unwrap_or("0")
        } else {
            pct_buf[0] = b'0' + pct;
            std::str::from_utf8(&pct_buf[..1]).unwrap_or("0")
        };
        let ok = match status {
            SceneDetectUiStatus::Running(_) => {
                catalog.format_into("scene-detect-running", &[("pct", pct_str)], out)
            }
            SceneDetectUiStatus::Stopped(_) => {
                catalog.format_into("scene-detect-stopped", &[("pct", pct_str)], out)
            }
            SceneDetectUiStatus::Completed => {
                if let Some(lbl) = catalog.get("scene-detect-completed") {
                    out.push_str(lbl);
                    true
                } else {
                    false
                }
            }
            SceneDetectUiStatus::Hidden => true,
        };
        if !ok {
            use std::fmt::Write as _;
            match status {
                SceneDetectUiStatus::Running(_) => {
                    let _ = write!(out, "Scene Detect: {pct_str}%");
                }
                SceneDetectUiStatus::Stopped(_) => {
                    let _ = write!(out, "Scene Detect: Stopped ({pct_str}%)");
                }
                SceneDetectUiStatus::Completed => out.push_str("Scene Detect: Done"),
                SceneDetectUiStatus::Hidden => {}
            }
        }
    }

    fn paint_toolbar_scene_detect_status(
        &mut self,
        ui: &Ui,
        strip_row_rect: Rect,
        strip_rect: Rect,
        pal: &Palette,
        ppp: f32,
    ) {
        let status = self.scene_detect_status;
        if status == SceneDetectUiStatus::Hidden {
            return;
        }
        let avail_left = strip_rect.right() + 8.0;
        let target_right = self
            .last_pane_rects
            .audio
            .map_or(strip_row_rect.right(), |r| r.right())
            .min(strip_row_rect.right())
            - 8.0;
        if target_right <= avail_left + 12.0 {
            return;
        }

        let fg = match status {
            SceneDetectUiStatus::Hidden => return,
            SceneDetectUiStatus::Running(_) => rgba(pal.text_secondary),
            SceneDetectUiStatus::Stopped(_) => rgba(pal.warning),
            SceneDetectUiStatus::Completed => rgba(pal.grid_cps_ok),
        };
        let font_size = (strip_row_rect.height() - 7.0).clamp(9.0, 12.0);
        let locale = self.catalog.locale();
        let epoch = self.cached_toolbar_status_badge.epoch.sync(ui.ctx());
        let key = (
            status,
            locale,
            font_size.to_bits(),
            ppp.to_bits(),
            fg,
            epoch,
        );
        if self.cached_toolbar_status_badge.key != Some(key)
            || self.cached_toolbar_status_badge.galley.is_none()
        {
            let mut text = std::mem::take(&mut self.cached_toolbar_status_badge.text);
            Self::format_scene_detect_label(&self.catalog, status, &mut text);
            let mut font_id = egui::TextStyle::Small.resolve(ui.style());
            font_id.size = font_size;
            let g = ui.fonts_mut(|f| f.layout_no_wrap(text.clone(), font_id, fg));
            self.cached_toolbar_status_badge.text = text;
            self.cached_toolbar_status_badge.galley = Some(g);
            self.cached_toolbar_status_badge.key = Some(key);
        }
        if let Some(ref g) = self.cached_toolbar_status_badge.galley {
            let x = (target_right - g.size().x).max(avail_left);
            let y = strip_rect.center().y - g.size().y * 0.5;
            let clip = Rect::from_min_max(
                Pos2::new(avail_left, strip_row_rect.top()),
                Pos2::new(target_right, strip_row_rect.bottom()),
            );
            ui.painter()
                .with_clip_rect(clip)
                .galley(Pos2::new(x, y), Arc::clone(g), fg);
        }
    }

    /// Synchronizes live audio panel and timing controller options from `self.settings.audio`.
    pub fn sync_audio_from_prefs(&mut self) {
        let aud = &self.settings.audio;
        self.audio.spectrum_mode = aud.spectrum;
        self.audio.set_spectrum_quality(aud.spectrum_quality);
        self.audio.spectrum_freq_scale =
            ui_audio::SpectrumFreqScale::from_u8(aud.spectrum_freq_scale);
        self.audio.set_spectrum_scheme_idx(aud.spectrum_scheme);
        self.audio.auto_commit = aud.auto_commit;
        self.audio.auto_scroll = aud.auto_focus;
        self.audio.auto_snap_keyframes = aud.auto_snap_keyframes;
        self.audio.snap_to_lines = aud.snap_to_lines;
        self.audio.snap_distance_px = aud.snap_distance_px as f32;
        self.audio.spectrum_cutoff_hz = aud.spectrum_cutoff.max(0) as f32;
        self.audio.wheel_default_zoom = aud.wheel_default_zoom;
        self.audio.lock_scroll_on_cursor = aud.lock_scroll_on_cursor;
        self.audio.left_drag_moves_end = aud.left_drag_moves_end;
        self.audio.inactive_lines_mode = aud.inactive_lines_mode;
        self.audio.include_commented_inactive = aud.include_commented_inactive;
        self.audio.draw_keyframes_dialogue = aud.draw_keyframes_dialogue;
        self.audio.draw_keyframes_karaoke = aud.draw_keyframes_karaoke;
        self.audio.draw_cursor_time = aud.draw_cursor_time;
        self.audio.draw_video_position = aud.draw_video_position;
        self.dialogue_timing.config.auto_commit = aud.auto_commit;
        self.dialogue_timing.config.lead_in_ms = aud.lead_in_ms;
        self.dialogue_timing.config.lead_out_ms = aud.lead_out_ms;
        self.dialogue_timing.config.snap_to_keyframes = aud.auto_snap_keyframes;
        self.dialogue_timing.config.snap_to_lines = aud.snap_to_lines;
        if let Some(auto_next) = self.settings.unknown_bool("audio_auto_next") {
            self.audio.auto_next = auto_next;
            self.dialogue_timing.config.go_to_next_on_commit = auto_next;
        }
    }

    /// Synchronizes live video panel preferences from `self.settings.video`.
    pub fn sync_video_prefs(&mut self) {
        self.video.show_keyframes_slider = self.settings.video.show_keyframes_slider;
        self.video.visual_tools_on_hover_only = self.settings.video.visual_tools_on_hover_only;
    }

    /// Registers custom Grid and `EditBox` font families (`hlouis_grid`, `hlouis_editbox`) onto `ctx`
    /// using the active theme polarity.
    pub fn sync_custom_font_families(&self, ctx: &egui::Context) {
        ui_theme::register_custom_font_families(
            ctx,
            &self.settings.appearance.grid_font_face,
            &self.settings.appearance.edit_box_font_face,
            self.is_dark_theme(),
        );
    }

    /// Number of times active-line start/end timings were queried from the script.
    #[must_use]
    pub const fn active_timing_lookups(&self) -> u64 {
        self.active_timing_lookups
    }

    /// Application display name shared with the dialogs.
    pub const APP_NAME: &'static str = ui_dialogs::APP_NAME;
    /// Application version label shared with the dialogs.
    pub const APP_VERSION_LABEL: &'static str = ui_dialogs::APP_VERSION_LABEL;
    /// Legacy alias kept in sync with [`Self::APP_VERSION_LABEL`].
    pub const APP_VERSION: &'static str = Self::APP_VERSION_LABEL;

    /// Returns `true` when the active resolved theme is dark (used to sync native titlebar theme).
    #[must_use]
    pub fn is_dark_theme(&self) -> bool {
        !palette_is_light(self.theme.palette())
    }

    /// Returns `true` when an uncommitted `EditBox` time draft or `Karaoke` split draft exists
    /// (`Opus #2`, `Opus #54`).
    #[must_use]
    pub fn has_unsaved_draft(&self) -> bool {
        self.editbox.has_pending_time_edit()
            || self
                .karaoke
                .as_ref()
                .is_some_and(ui_audio::KaraokeTimingController::is_dirty)
    }

    /// Upright square-pixel target for script properties and resampling.
    #[must_use]
    pub fn upright_video_details_dimensions(&self) -> (u32, u32) {
        self.video
            .display
            .script_dimensions(self.video_details.width, self.video_details.height)
    }

    /// Formats the window title into `out` without allocating intermediate `Vec` or `String`
    /// buffers once `out` has sufficient capacity.
    pub fn window_title_into(&self, out: &mut String) {
        use std::fmt::Write as _;

        out.clear();
        if self.doc.is_dirty() || self.file_menu.second_sub_dirty || self.has_unsaved_draft() {
            out.push('*');
        }
        let _ = write!(
            out,
            "{} - {} {}",
            self.script_name,
            Self::APP_NAME,
            Self::APP_VERSION_LABEL
        );
    }

    /// Returns the window title (`"<script name> - HLouisSub Beta 18"`, prefixed with `"*"` when
    /// modified). Indexing progress is rendered in the media viewports rather than the title bar.
    #[must_use]
    pub fn window_title(&self) -> String {
        let mut out = String::with_capacity(64);
        self.window_title_into(&mut out);
        out
    }

    /// The host may replace keyframes or refine timecodes without changing their count.
    /// Refresh drag targets, but don't move a paused sub-frame playhead.
    pub const fn invalidate_timing_cache(&mut self) {
        self.snap_index_key = None;
        self.last_video_marker_key = None;
    }

    /// Lazily rebuilds the snap index when the document, its non-text revision, keyframes,
    /// or timecodes change.
    pub fn ensure_snap_index(&mut self) {
        let key = (
            self.doc.instance_id(),
            self.doc.non_text_revision(),
            self.snap_index_epoch,
            self.loaded_keyframes.len(),
            self.loaded_timecodes.is_some(),
        );
        if self.snap_index_key == Some(key) {
            return;
        }
        self.snap_index = if let Some(tc) = self.loaded_timecodes.as_ref() {
            SnapIndex::build_with_timecodes(self.doc.script(), &self.loaded_keyframes, tc)
        } else if !self.loaded_keyframes.is_empty()
            && let Ok(fallback_tc) = Timecodes::from_cfr(24_000, 1_001)
        {
            SnapIndex::build_with_timecodes(self.doc.script(), &self.loaded_keyframes, &fallback_tc)
        } else {
            SnapIndex::build(self.doc.script(), &[])
        };
        self.snap_index_key = Some(key);
    }

    fn selection_fingerprint(&self) -> u64 {
        let sel = self.doc.selection();
        let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ (sel.len() as u64);
        if let Some(a) = self.doc.active_line() {
            h ^= (a as u64).rotate_left(17);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        for &idx in sel {
            h ^= idx as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        h
    }

    fn visible_filter_fingerprint(&self) -> u64 {
        let Some(vis) = self.grid.model.visible_slice() else {
            return 0;
        };
        let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ (vis.len() as u64).rotate_left(17) ^ 1;
        for &idx in vis {
            h ^= idx as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        h | 1
    }

    fn refresh_hlouis_clean_preview_if_needed(&mut self) -> bool {
        if self.doc.amended_text_line().is_some() {
            let _ = self.doc.flush_amend();
        }
        let key = (
            self.doc.instance_id(),
            self.doc.commit_id(),
            self.selection_fingerprint(),
            self.visible_filter_fingerprint(),
            self.dialogs.hlouis_clean_opts,
        );
        if self.hlouis_clean_preview_key == Some(key) && self.dialogs.hlouis_clean_preview.is_some()
        {
            return false;
        }
        let sel: BTreeSet<usize> = self.doc.selection().iter().copied().collect();
        self.dialogs.hlouis_clean_preview = Some(preview_clean_in_scope(
            self.doc.script(),
            &sel,
            self.dialogs.hlouis_clean_opts,
            self.grid.model.visible_slice(),
        ));
        self.hlouis_clean_preview_key = Some(key);
        true
    }

    /// Quick-timing "Jump to Next Speech": locates the next VAD speech span after the previous
    /// dialogue line, snaps its boundaries against keyframes/ticks/neighbours, pre-selects the
    /// uncommitted range in [`Self::dialogue_timing`] and [`Self::audio`], and centers the audio
    /// viewport and playhead there without committing yet.
    pub fn quick_timing_jump_to_next_speech(&mut self) -> bool {
        self.ensure_snap_index();
        let active = self.doc.active_line().unwrap_or(0);
        let (prev_end_ms, next_line_start_ms) =
            if let Some(sec) = self.doc.script().events_section() {
                let count = sec.event_count();
                let mut prev_end = 0i64;
                for idx in (0..active.min(count)).rev() {
                    if let Some(ev) = sec.get_event(idx)
                        && ev.kind() == EventKind::Dialogue
                    {
                        prev_end = i64::from(ev.end().as_cs()) * 10;
                        break;
                    }
                }
                let mut next_start = None;
                for idx in (active + 1)..count {
                    if let Some(ev) = sec.get_event(idx)
                        && ev.kind() == EventKind::Dialogue
                        && (ev.start().as_cs() > 0 || ev.end().as_cs() > 0)
                    {
                        next_start = Some(i64::from(ev.start().as_cs()) * 10);
                        break;
                    }
                }
                (prev_end, next_start)
            } else {
                (0, None)
            };

        let Some(res) = compute_quick_timing_next_speech(
            &self.audio.vad_segments,
            prev_end_ms,
            next_line_start_ms,
            &self.snap_index,
            self.audio.viewport.total_duration_ms,
            QuickTimingConfig::default(),
        ) else {
            return false;
        };

        let sync_key = ActiveTimingKey::new(&self.doc, active);
        if self.dialogue_timing_sync_key != Some(sync_key)
            && let Some(ev) = self
                .doc
                .script()
                .events_section()
                .and_then(|s| s.get_event(active))
        {
            self.dialogue_timing.select_line(active, ev);
            self.dialogue_timing_sync_key = Some(sync_key);
        }

        self.dialogue_timing
            .set_uncommitted_selection(res.range.start_ms, res.range.end_ms);
        self.audio.active_selection = res.range;
        self.audio.start_snapped_keyframe_ms =
            res.start_snapped_to_keyframe.then_some(res.range.start_ms);
        self.audio.end_snapped_keyframe_ms =
            res.end_snapped_to_keyframe.then_some(res.range.end_ms);

        self.center_audio_on_range(res.range.start_ms, res.range.end_ms);
        self.audio.play_cursor_ms = Some(res.range.start_ms);
        true
    }

    fn center_audio_on_range(&mut self, start_ms: i64, end_ms: i64) {
        let center_ms = i64::midpoint(start_ms, end_ms);
        let vis_span = f64::from(self.audio.viewport.width_px.max(1.0))
            * self.audio.viewport.ms_per_px.max(0.01);
        self.audio
            .viewport
            .scroll_to_ms((center_ms as f64) - vis_span * 0.5, true);
    }

    /// Consecutively aligns all currently selected subtitle rows to sequential VAD speech segments
    /// (with keyframe snapping and non-overlapping fallback via `timing_controller::align_lines_to_consecutive_speech`)
    /// in a single undoable transaction (`Ctrl+Alt+J` on multi-line selection, W16 `#10`).
    ///
    /// # Errors
    /// Returns an error string if the document commit fails.
    pub fn quick_timing_align_selected_lines(&mut self) -> Result<usize, String> {
        let count = self
            .doc
            .script()
            .events_section()
            .map_or(0, ass_core::EventsSection::event_count);
        let mut selected: Vec<usize> = self
            .doc
            .selection()
            .iter()
            .copied()
            .filter(|&i| i < count)
            .collect();
        selected.sort_unstable();
        selected.dedup();
        if selected.len() < 2 {
            return Ok(0);
        }

        self.ensure_snap_index();
        let (initial_prev_end_ms, next_bound_ms) =
            if let Some(sec) = self.doc.script().events_section() {
                let first_idx = selected[0];
                let last_idx = selected[selected.len() - 1];
                let mut prev_end = 0_i64;
                for idx in (0..first_idx).rev() {
                    if let Some(ev) = sec.get_event(idx)
                        && ev.kind() == EventKind::Dialogue
                    {
                        prev_end = i64::from(ev.end().as_cs()) * 10;
                        break;
                    }
                }
                let mut next_start = None;
                for idx in (last_idx + 1)..count {
                    if let Some(ev) = sec.get_event(idx)
                        && ev.kind() == EventKind::Dialogue
                        && (ev.start().as_cs() > 0 || ev.end().as_cs() > 0)
                    {
                        next_start = Some(i64::from(ev.start().as_cs()) * 10);
                        break;
                    }
                }
                (prev_end, next_start)
            } else {
                (0, None)
            };

        let aligned = align_lines_to_consecutive_speech(
            &self.audio.vad_segments,
            selected.len(),
            initial_prev_end_ms,
            next_bound_ms,
            self.settings.timing.default_duration_ms,
            &self.snap_index,
            self.audio.viewport.total_duration_ms,
            QuickTimingConfig::default(),
        );

        let mut cmds = Vec::with_capacity(selected.len());
        if let Some(sec) = self.doc.script().events_section() {
            for (&row_idx, &(s_ms, e_ms)) in selected.iter().zip(aligned.iter()) {
                if let Some(ev) = sec.get_event(row_idx) {
                    let new_start = AssTime::from_ms_rounded(s_ms.max(0).cast_unsigned());
                    let new_end = AssTime::from_ms_rounded(e_ms.max(s_ms).max(0).cast_unsigned());
                    // No space left at ASS precision: keep the entire batch unchanged.
                    if new_end <= new_start {
                        return Ok(0);
                    }
                    if ev.start() != new_start || ev.end() != new_end {
                        let before = ev.clone();
                        let mut after = ev.clone();
                        after.set_start(new_start);
                        after.set_end(new_end);
                        cmds.push(ass_core::EditCommand::ModifyEvent {
                            index: row_idx,
                            before: Box::new(before),
                            after: Box::new(after),
                        });
                    }
                }
            }
        }
        let changed = cmds.len();
        if changed > 0 {
            let batch = ass_core::EditCommand::Batch(cmds);
            self.doc
                .commit("align lines to speech", batch, document::CommitType::TIMES)
                .map_err(|e| e.to_string())?;
            self.sync_grid_after_structural_edit();
            self.editbox.invalidate_cache();
            if let Some(&(first_s, first_e)) = aligned.first() {
                let first_s = first_s.max(0);
                let first_e = first_e.max(first_s);
                self.audio.active_selection = timing_controller::TimeRangeMs {
                    start_ms: first_s,
                    end_ms: first_e,
                };
                self.audio.play_cursor_ms = Some(first_s);
                self.center_audio_on_range(first_s, first_e);
            }
        }
        Ok(changed)
    }

    /// Attaches real video timing metadata (timecodes, frame count, keyframes, dimensions).
    pub fn attach_video(
        &mut self,
        timecodes: Timecodes,
        frame_count: u32,
        keyframes: Vec<u32>,
        width: u32,
        height: u32,
    ) {
        self.loaded_timecodes = Some(timecodes.clone());
        self.loaded_keyframes.clone_from(&keyframes);
        self.loaded_video_frames = frame_count;
        self.snap_index_epoch = self.snap_index_epoch.wrapping_add(1);
        self.last_video_marker_key = None;
        self.last_video_marker_pb_key = None;
        self.playback = Some(PlaybackController::new(
            timecodes,
            frame_count,
            keyframes,
            PlaybackConfig::default(),
        ));
        self.sync_video_marker_if_frame_changed();
        self.video = VideoPanelState::new(width, height);
        self.sync_video_prefs();
        self.video_split = VideoSplit::Auto;
        self.editbox.invalidate_cache();
    }

    /// Keeps Audio's cyan `video_marker_ms` aligned with the paused video frame whenever playback
    /// moves to a different frame or a new video/timecode epoch attaches, while preserving
    /// explicit sub-frame `JumpToMode::Time` markers until the video frame changes.
    pub fn sync_video_marker_if_frame_changed(&mut self) -> bool {
        let Some(pb) = self.playback.as_ref() else {
            return false;
        };
        let key = (pb.current_frame(), self.snap_index_epoch);
        if self.last_video_marker_pb_key != Some(key) || self.audio.video_marker_ms.is_none() {
            self.last_video_marker_pb_key = Some(key);
            let ms = pb.current_time_ms();
            let changed = self.audio.video_marker_ms != Some(ms);
            self.audio.video_marker_ms = Some(ms);
            return changed;
        }
        false
    }

    /// Sets Audio's cyan `video_marker_ms` anchored to the current playback frame so subsequent
    /// paused ticks preserve explicit sub-frame `JumpToMode::Time` seeks until the frame moves.
    pub fn set_video_marker_for_current_frame(&mut self, marker_ms: i64) {
        self.audio.video_marker_ms = Some(marker_ms);
        self.last_video_marker_pb_key = self
            .playback
            .as_ref()
            .map(|pb| (pb.current_frame(), self.snap_index_epoch));
    }

    /// Sets the stream's sample aspect ratio (anamorphic video is displayed at `DAR = w/h * SAR`).
    pub fn set_video_sar(&mut self, num: u32, den: u32) {
        self.video.set_sar(num, den);
        self.video_details.display_size = Some(self.upright_video_details_dimensions());
    }

    /// Detaches the active video source and clears playback state.
    pub fn detach_video(&mut self) {
        self.loaded_timecodes = None;
        self.loaded_keyframes.clear();
        self.keyframes_path = None;
        self.timecodes_path = None;
        self.loaded_video_frames = 0;
        self.snap_index_epoch = self.snap_index_epoch.wrapping_add(1);
        self.last_video_marker_key = None;
        self.last_video_marker_pb_key = None;
        self.dialogue_timing.clear_video_marker();
        self.playback = None;
        self.video = VideoPanelState::new(0, 0);
        // The old video's details must not outlive it (the next attach re-syncs them).
        self.video_details = VideoDetailsInfo::default();
        self.dialogs.video_loaded = false;
        self.dialogs.frame_check.video_loaded = false;
        if matches!(
            self.dialogs.open,
            Some(ActiveDialog::MismatchPrompt | ActiveDialog::VideoDetails | ActiveDialog::JumpTo)
        ) {
            self.dialogs.open = None;
        }
        self.sync_video_prefs();
        self.audio.video_marker_ms = None;
        self.video_tracks.clear();
        self.active_video_track = None;
        self.pending_video_track_select = None;
        self.editbox.invalidate_cache();
    }

    /// Attaches real audio duration and timeline markers while preserving the user's zoom,
    /// volume, and spectrum/waveform mode.
    pub fn attach_audio(&mut self, duration_ms: i64, markers: TimelineMarkerIndex) {
        let prev_ms_per_px = self.audio.viewport.ms_per_px;
        let prev_horiz_zoom = self.audio.h_zoom;
        let prev_vert_zoom = self.audio.v_zoom;
        let prev_volume = self.audio.volume;
        let prev_spectrum = self.audio.spectrum_mode;
        let prev_spectrum_scheme = self.audio.spectrum_scheme;
        let prev_gpu_spectrum = self.audio.use_gpu_spectrum;
        let prev_gpu_target_format = self.audio.gpu_target_format;
        let prev_freq_scale = self.audio.spectrum_freq_scale;
        let prev_cutoff_hz = self.audio.spectrum_cutoff_hz;
        let prev_toolbar_height = self.audio.toolbar_height;
        let prev_auto_commit = self.audio.auto_commit;
        let prev_auto_next = self.audio.auto_next;
        let prev_auto_scroll = self.audio.auto_scroll;
        let prev_link = self.audio.link_zoom_volume;
        let prev_karaoke = self.audio.karaoke_mode;
        let prev_auto_snap = self.audio.auto_snap_keyframes;
        let prev_snap_lines = self.audio.snap_to_lines;
        let prev_snap_px = self.audio.snap_distance_px;
        let prev_vad_segments = std::mem::take(&mut self.audio.vad_segments);
        let dur = duration_ms.max(0);
        self.loaded_audio_duration_ms = dur;
        self.audio = AudioPanelState::new(dur);
        self.sync_audio_from_prefs();
        self.audio.viewport.ms_per_px = prev_ms_per_px;
        self.audio.h_zoom = prev_horiz_zoom;
        self.audio.v_zoom = prev_vert_zoom;
        self.audio.volume = prev_volume;
        self.audio.spectrum_mode = prev_spectrum;
        self.audio.spectrum_scheme = prev_spectrum_scheme;
        self.audio.use_gpu_spectrum = prev_gpu_spectrum;
        self.audio.gpu_target_format = prev_gpu_target_format;
        self.audio.spectrum_freq_scale = prev_freq_scale;
        self.audio.spectrum_cutoff_hz = prev_cutoff_hz;
        self.audio.toolbar_height = prev_toolbar_height;
        self.audio.auto_commit = prev_auto_commit;
        self.audio.auto_next = prev_auto_next;
        self.audio.auto_scroll = prev_auto_scroll;
        self.audio.link_zoom_volume = prev_link;
        self.audio.karaoke_mode = prev_karaoke;
        self.audio.auto_snap_keyframes = prev_auto_snap;
        self.audio.snap_to_lines = prev_snap_lines;
        self.audio.snap_distance_px = prev_snap_px;
        self.audio.vad_segments = prev_vad_segments;
        self.audio_markers = markers;
        self.dialogue_timing.set_audio_duration_ms(dur);
    }

    /// Loads external keyframes (Aegisub/XviD/x264/x265) from `path`.
    ///
    /// # Errors
    /// Returns an error string if reading or parsing `path` fails (and records it in
    /// [`Self::status_message`] and [`Self::pending_error`] so failures are never silent).
    pub fn open_keyframes_from_path(&mut self, path: &Path) -> Result<usize, String> {
        let raw = match fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) => {
                let err_s = e.to_string();
                let msg =
                    self.format_catalog("err-read-keyframes-failed", &[("error", &err_s)], || {
                        format!("read keyframes failed: {err_s}")
                    });
                self.status_message.clone_from(&msg);
                self.pending_error = Some(msg.clone());
                return Err(msg);
            }
        };
        let (kfs, _fmt) = match keyframes::parse_keyframes(&raw) {
            Ok(parsed) => parsed,
            Err(e) => {
                let err_s = e.to_string();
                let msg =
                    self.format_catalog("err-parse-keyframes-failed", &[("error", &err_s)], || {
                        format!("parse keyframes failed: {err_s}")
                    });
                self.status_message.clone_from(&msg);
                self.pending_error = Some(msg.clone());
                return Err(msg);
            }
        };
        let count = kfs.len();
        if let Some(pb) = self.playback.as_mut() {
            pb.set_keyframes(kfs.clone());
        }
        let fallback_tc = keyframes::Timecodes::from_cfr(24_000, 1_001).ok();
        let tc = self.loaded_timecodes.as_ref().or(fallback_tc.as_ref());
        let kf_ms: Vec<i64> = if let Some(tc) = tc {
            kfs.iter()
                .map(|&f| tc.frame_to_time_ms(f, keyframes::TimeType::Start))
                .collect()
        } else {
            Vec::new()
        };
        let mut bounds = Vec::new();
        for ev in self.doc.script().events() {
            bounds.push(i64::from(ev.start().as_cs()) * 10);
            bounds.push(i64::from(ev.end().as_cs()) * 10);
        }
        self.audio_markers = TimelineMarkerIndex::new(kf_ms, bounds);
        self.loaded_keyframes = kfs;
        self.keyframes_path = Some(path.to_path_buf());
        self.record_recent_keyframes(path.to_path_buf());
        self.snap_index_epoch = self.snap_index_epoch.wrapping_add(1);
        self.pending_error = None;
        let cnt_s = count.to_string();
        let path_s = path.display().to_string();
        self.status_message = self.format_catalog(
            "status-keyframes-loaded",
            &[("count", &cnt_s), ("path", &path_s)],
            || format!("Loaded {count} keyframe(s) from {path_s}"),
        );
        Ok(count)
    }

    /// Saves current loaded keyframes to `path` in Aegisub `# keyframe format v1`.
    ///
    /// # Errors
    /// Returns an error string if no keyframes are loaded or writing `path` fails.
    pub fn save_keyframes_to_path(&self, path: &Path) -> Result<usize, String> {
        if self.loaded_keyframes.is_empty() {
            return Err(self
                .catalog
                .get("err-no-keyframes-loaded")
                .unwrap_or("no keyframes loaded")
                .to_owned());
        }
        let content = keyframes::write_aegisub_keyframes(&self.loaded_keyframes, None);
        write_bytes_atomic(path, content.as_bytes()).map_err(|e| {
            let err_s = e.to_string();
            self.format_catalog("err-save-keyframes-failed", &[("error", &err_s)], || {
                format!("save keyframes failed: {err_s}")
            })
        })?;
        Ok(self.loaded_keyframes.len())
    }

    /// Forces the detached video OS window to re-apply its clamped coordinates on the next frame
    /// (for example after a display geometry change, `Opus #36`).
    pub fn reset_detached_video_position(&mut self) {
        self.detached_pos_applied = false;
    }

    /// Applies a layout preset by name (or legacy alias), syncing `settings.video.detached_video`,
    /// keeping the current `detached_video_{x,y,w,h}` when the preset does not carry custom
    /// detached geometry, and resetting `detached_pos_applied`.
    pub fn apply_layout_preset(&mut self, name: &str) -> bool {
        let prev_dv = self.layout_state.detached_video;
        if !self
            .layout_presets
            .apply_preset(name, &mut self.layout_state)
        {
            return false;
        }
        let default_dv = layout::DetachedVideoState::default();
        let preset_has_custom_geom = (self.layout_state.detached_video.x - prev_dv.x).abs() > 1e-3
            || (self.layout_state.detached_video.y - prev_dv.y).abs() > 1e-3
            || (self.layout_state.detached_video.w - prev_dv.w).abs() > 1e-3
            || (self.layout_state.detached_video.h - prev_dv.h).abs() > 1e-3;
        let detached = self.layout_state.detached_video.detached;
        self.settings.video.detached_video = detached;
        self.detached_pos_applied = false;
        self.last_detached_theme_dark = None;
        self.last_detached_title_locale = None;
        if detached && !preset_has_custom_geom {
            let raw_x = self.settings.video.detached_video_x as f32;
            let raw_y = self.settings.video.detached_video_y as f32;
            let raw_w = (self.settings.video.detached_video_w as f32).max(240.0);
            let raw_h = (self.settings.video.detached_video_h as f32).max(180.0);
            self.layout_state.detached_video.x = if raw_x.is_finite() && raw_x > -30_000.0 {
                raw_x
            } else {
                default_dv.x
            };
            self.layout_state.detached_video.y = if raw_y.is_finite() && raw_y > -30_000.0 {
                raw_y
            } else {
                default_dv.y
            };
            self.layout_state.detached_video.w = raw_w;
            self.layout_state.detached_video.h = raw_h;
        }
        if crate::layout_presets::canonical_preset_name(name)
            == crate::layout_presets::BUILTIN_CLASSIC
        {
            self.video_split = VideoSplit::Auto;
            self.video.zoom_mode = ui_video::ZoomMode::Fit;
        } else {
            self.video_split = VideoSplit::Manual;
        }
        self.layout_state.video_aspect = None;
        self.layout_state.preferred_video_size = None;
        self.cached_layout = None;
        true
    }

    /// The native host owns physical OS placement. Suppress geometry capture until
    /// the HWND exists, so a freshly created viewport cannot overwrite the saved rect.
    pub fn take_native_detached_placement(&mut self) -> bool {
        !std::mem::replace(&mut self.detached_pos_applied, true)
    }

    /// Closes/clears external keyframes.
    pub fn close_keyframes(&mut self) {
        self.loaded_keyframes.clear();
        self.keyframes_path = None;
        self.snap_index_epoch = self.snap_index_epoch.wrapping_add(1);
        if let Some(pb) = self.playback.as_mut() {
            pb.set_keyframes(Vec::new());
        }
        let mut bounds = Vec::new();
        for ev in self.doc.script().events() {
            bounds.push(i64::from(ev.start().as_cs()) * 10);
            bounds.push(i64::from(ev.end().as_cs()) * 10);
        }
        self.audio_markers = TimelineMarkerIndex::new(Vec::new(), bounds);
        self.set_status_localized("status-keyframes-closed", &[], "Closed keyframes.");
    }

    /// Loads external VFR/CFR timecodes (`v1`/`v2`) from `path`.
    ///
    /// # Errors
    /// Returns an error string if reading or parsing `path` fails.
    pub fn open_timecodes_from_path(&mut self, path: &Path) -> Result<(), String> {
        let raw = match fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) => {
                let err_s = e.to_string();
                let msg =
                    self.format_catalog("err-read-timecodes-failed", &[("error", &err_s)], || {
                        format!("read timecodes failed: {err_s}")
                    });
                self.status_message.clone_from(&msg);
                self.pending_error = Some(msg.clone());
                return Err(msg);
            }
        };
        let tc = match keyframes::parse_timecodes(&raw) {
            Ok(parsed) => parsed,
            Err(e) => {
                let err_s = e.to_string();
                let msg =
                    self.format_catalog("err-parse-timecodes-failed", &[("error", &err_s)], || {
                        format!("parse timecodes failed: {err_s}")
                    });
                self.status_message.clone_from(&msg);
                self.pending_error = Some(msg.clone());
                return Err(msg);
            }
        };
        self.loaded_timecodes = Some(tc.clone());
        let kfs = self.loaded_keyframes.clone();
        if let Some(pb) = self.playback.as_mut() {
            let frames = self.loaded_video_frames.max(1);
            let pts = pb.current_time_ms();
            let f = tc.time_ms_to_frame(pts, keyframes::TimeType::Exact);
            pb.replace_timeline(tc, frames, kfs, pts, f);
        }
        self.timecodes_path = Some(path.to_path_buf());
        self.record_recent_timecodes(path.to_path_buf());
        self.snap_index_epoch = self.snap_index_epoch.wrapping_add(1);
        self.last_video_marker_key = None;
        self.editbox.invalidate_cache();
        self.pending_error = None;
        let path_s = path.display().to_string();
        self.status_message =
            self.format_catalog("status-timecodes-loaded", &[("path", &path_s)], || {
                format!("Loaded timecodes from {path_s}")
            });
        Ok(())
    }

    /// Total frame count of the currently attached video (`0` when no video is loaded).
    #[inline]
    #[must_use]
    pub const fn loaded_video_frames(&self) -> u32 {
        self.loaded_video_frames
    }

    /// Saves loaded timecodes to `path` in Matroska timecode format v2.
    ///
    /// # Errors
    /// Returns an error string if no timecodes are loaded or writing fails.
    pub fn save_timecodes_to_path(&self, path: &Path) -> Result<usize, String> {
        let tc = self.loaded_timecodes.as_ref().ok_or_else(|| {
            self.catalog
                .get("err-no-timecodes-loaded")
                .unwrap_or("no timecodes loaded")
                .to_owned()
        })?;
        let frame_count = if self.video_details.frame_count > 0 {
            self.video_details.frame_count
        } else {
            self.loaded_video_frames
        };
        let frames = tc.vfr_len().unwrap_or_else(|| frame_count.max(1) as usize);
        let content = tc.write_v2(frames);
        write_bytes_atomic(path, content.as_bytes()).map_err(|e| {
            let err_s = e.to_string();
            self.format_catalog("err-save-timecodes-failed", &[("error", &err_s)], || {
                format!("save timecodes failed: {err_s}")
            })
        })?;
        Ok(frames)
    }

    /// Closes/clears external timecodes.
    pub fn close_timecodes(&mut self) {
        self.loaded_timecodes = None;
        self.timecodes_path = None;
        self.snap_index_epoch = self.snap_index_epoch.wrapping_add(1);
        self.last_video_marker_key = None;
        self.editbox.invalidate_cache();
        self.set_status_localized("status-timecodes-closed", &[], "Closed timecodes.");
    }

    /// Detaches the active audio source and clears timeline markers.
    pub fn detach_audio(&mut self) {
        self.loaded_audio_duration_ms = 0;
        let prev_spectrum_scheme = self.audio.spectrum_scheme;
        let prev_gpu_spectrum = self.audio.use_gpu_spectrum;
        let prev_gpu_target_format = self.audio.gpu_target_format;
        let prev_freq_scale = self.audio.spectrum_freq_scale;
        let prev_cutoff_hz = self.audio.spectrum_cutoff_hz;
        let prev_toolbar_height = self.audio.toolbar_height;
        let prev_auto_scroll = self.audio.auto_scroll;
        let prev_auto_next = self.audio.auto_next;
        let prev_vad_segments = std::mem::take(&mut self.audio.vad_segments);
        self.audio = AudioPanelState::new(0);
        self.sync_audio_from_prefs();
        self.audio.spectrum_scheme = prev_spectrum_scheme;
        self.audio.use_gpu_spectrum = prev_gpu_spectrum;
        self.audio.gpu_target_format = prev_gpu_target_format;
        self.audio.spectrum_freq_scale = prev_freq_scale;
        self.audio.spectrum_cutoff_hz = prev_cutoff_hz;
        self.audio.toolbar_height = prev_toolbar_height;
        self.audio.auto_scroll = prev_auto_scroll;
        self.audio.auto_next = prev_auto_next;
        self.audio.vad_segments = prev_vad_segments;
        self.audio_markers = TimelineMarkerIndex::new(Vec::new(), Vec::new());
        self.audio_tracks.clear();
        self.active_audio_track = None;
        self.pending_audio_track_select = None;
        self.dialogue_timing.set_audio_duration_ms(0);
    }

    /// Synchronizes grid light/AquaSplash colors and warm-adapted header / `#` column overrides
    /// from the active theme and [`InterfacePrefs`].
    pub fn sync_grid_theme_overrides(&mut self) {
        const LIGHT_DEFAULT_HEADER: [u8; 4] = [165, 207, 231, 255];
        const LIGHT_DEFAULT_LINE_NUM: [u8; 4] = [196, 236, 201, 255];

        let spec = self.theme.spec();
        let (is_light_base, is_aqua, warm_strength) = match spec {
            ThemeSpec::Light => (true, false, 0u8),
            ThemeSpec::Dark => (false, false, 0u8),
            ThemeSpec::AquaSplash => (true, true, 0u8),
            ThemeSpec::EyeComfort { base, strength } => (
                matches!(base, BaseTheme::Light | BaseTheme::AquaSplash),
                matches!(base, BaseTheme::AquaSplash),
                strength.min(100),
            ),
        };
        self.grid.classic_light_colors = !is_aqua && warm_strength == 0;

        let warm_c32 = |c: [u8; 4]| {
            let mut rgba8 = theme::Rgba8::rgba(c[0], c[1], c[2], c[3]);
            if warm_strength > 0 {
                rgba8 = theme::warm(rgba8, warm_strength);
            }
            egui::Color32::from_rgba_unmultiplied(rgba8.r, rgba8.g, rgba8.b, rgba8.a)
        };

        self.grid.header_bg_override = match self.settings.interface.grid_header_color {
            Some(c) if is_aqua && c == LIGHT_DEFAULT_HEADER => {
                Some(warm_c32([0xBB, 0xE4, 0xE6, 255]))
            }
            Some(c) if c != LIGHT_DEFAULT_HEADER || (is_light_base && warm_strength > 0) => {
                Some(warm_c32(c))
            }
            _ => None,
        };
        self.grid.line_num_bg_override = match self.settings.interface.grid_line_num_color {
            Some(c) if is_aqua && c == LIGHT_DEFAULT_LINE_NUM => {
                Some(warm_c32([0xE2, 0xE9, 0xC5, 255]))
            }
            Some(c) if c != LIGHT_DEFAULT_LINE_NUM || (is_light_base && warm_strength > 0) => {
                Some(warm_c32(c))
            }
            _ => None,
        };
    }

    /// Switches theme specification live at runtime and updates `settings.appearance`.
    pub fn set_theme(&mut self, spec: ThemeSpec) {
        self.settings.appearance.theme_mode = match spec {
            ThemeSpec::Light => ThemeMode::Light,
            ThemeSpec::Dark => ThemeMode::Dark,
            ThemeSpec::AquaSplash => ThemeMode::AquaSplash,
            ThemeSpec::EyeComfort {
                base: BaseTheme::Light,
                strength,
            } => {
                self.settings.appearance.eye_comfort_strength = strength.min(100);
                ThemeMode::EyeComfortLight
            }
            ThemeSpec::EyeComfort {
                base: BaseTheme::Dark,
                strength,
            } => {
                self.settings.appearance.eye_comfort_strength = strength.min(100);
                ThemeMode::EyeComfortDark
            }
            ThemeSpec::EyeComfort {
                base: BaseTheme::AquaSplash,
                strength,
            } => {
                self.settings.appearance.eye_comfort_strength = strength.min(100);
                ThemeMode::EyeComfortAquaSplash
            }
        };
        let _ = self.theme.set_spec(spec);
        self.sync_grid_theme_overrides();
    }

    /// Sets [`Self::status_message`] from an i18n key and arguments, retaining the template so
    /// switching locale (`EN <-> VI`) via [`Self::set_locale`] translates it live (`Opus #57`).
    pub fn set_status_localized(&mut self, key: &str, args: &[(&str, &str)], fallback: &str) {
        let mut msg = String::new();
        if !StatusTemplate::format_into(&self.catalog, key, args, &mut msg) {
            fallback.clone_into(&mut msg);
        }
        self.status_message.clone_from(&msg);
        self.status_template = Some(StatusTemplate {
            rendered: msg,
            key: key.to_owned(),
            args: args
                .iter()
                .map(|&(k, v)| (k.to_owned(), v.to_owned()))
                .collect(),
        });
    }

    /// Clears [`Self::status_message`] only when it still shows the localized status stored for
    /// `key` (leaving any newer status untouched). Returns `true` if a message was cleared.
    pub fn clear_status_localized(&mut self, key: &str) -> bool {
        let matches = self
            .status_template
            .as_ref()
            .is_some_and(|tmpl| tmpl.key == key && self.status_message == tmpl.rendered);
        if matches {
            self.status_message.clear();
            self.status_template = None;
        }
        matches
    }

    /// Sets [`Self::status_message`] to a plain (non-templated) string and clears any stored
    /// localization template so a later locale switch cannot overwrite it with a stale key.
    pub fn set_status_plain(&mut self, msg: impl Into<String>) {
        self.status_message = msg.into();
        self.status_template = None;
    }

    /// Switches UI locale (`En` / `Vi`) live at runtime and updates `settings.general.language`.
    pub fn set_locale(&mut self, locale: Locale) {
        self.settings.general.language = match locale {
            Locale::Vi => "vi_VN".to_owned(),
            Locale::En => "en_US".to_owned(),
        };
        if self.catalog.locale() != locale {
            let new_catalog = Catalog::for_locale(locale);
            if !self.status_message.is_empty() {
                let mut relocalized = None;
                if let Some(ref tmpl) = self.status_template
                    && self.status_message == tmpl.rendered
                {
                    let mut arg_pairs: Vec<(&str, &str)> = Vec::with_capacity(tmpl.args.len());
                    for (k, v) in &tmpl.args {
                        arg_pairs.push((k.as_str(), v.as_str()));
                    }
                    let mut rendered = String::new();
                    if StatusTemplate::format_into(
                        &new_catalog,
                        &tmpl.key,
                        &arg_pairs,
                        &mut rendered,
                    ) {
                        relocalized = Some(rendered);
                    }
                } else if self.status_template.is_some() {
                    self.status_template = None;
                }
                if relocalized.is_none() {
                    const KNOWN_STATUS_KEYS: &[(&str, &str)] = &[
                        ("status-spellcheck-on", "Spell Checker: ON"),
                        ("status-spellcheck-off", "Spell Checker: OFF"),
                        ("status-override-tags-shown", "Override tags: shown"),
                        (
                            "status-override-tags-simplified",
                            "Override tags: simplified",
                        ),
                        ("status-override-tags-hidden", "Override tags: hidden"),
                        (
                            "status-audio-next-line-enabled",
                            "Next line on commit enabled",
                        ),
                        (
                            "status-audio-next-line-disabled",
                            "Next line on commit disabled",
                        ),
                    ];
                    for &(key, fallback_en) in KNOWN_STATUS_KEYS {
                        let old_txt = self.catalog.get(key).unwrap_or(fallback_en);
                        if self.status_message == old_txt || self.status_message == fallback_en {
                            relocalized =
                                Some(new_catalog.get(key).unwrap_or(fallback_en).to_owned());
                            break;
                        }
                    }
                }
                if let Some(next_msg) = relocalized {
                    if let Some(ref mut tmpl) = self.status_template {
                        tmpl.rendered.clone_from(&next_msg);
                    }
                    self.status_message = next_msg;
                }
            }
            self.catalog = new_catalog;
            self.cached_menu_labels.sync(&self.catalog);
            self.toolbar_strip.sync_tooltips(
                &self.catalog,
                &self.commands,
                self.settings.interface.hide_overrides_mode,
                false,
                self.doc.undo_description(),
                self.doc.redo_description(),
            );
            self.editbox.set_locale(locale);
            self.palette_matches.clear();
            self.palette_last_query.clear();
            self.perf_last_text_ns = 0;
            self.cached_perf_overlay.galley = None;
        }
    }

    /// Settings the runtime must obey: the last APPLIED preferences while Preferences holds an
    /// unapplied draft in `settings`, otherwise `settings` itself (`[UPGRADE]` W20: recovery
    /// snapshots are never written or pruned from a draft that Cancel would discard).
    #[inline]
    #[must_use]
    pub fn applied_settings(&self) -> &AppSettings {
        if self.dialogs.open == Some(ActiveDialog::Preferences)
            && let Some(applied) = self.prefs_dialog.applied_settings()
        {
            applied
        } else {
            &self.settings
        }
    }

    /// Discards an unapplied Preferences draft exactly like Cancel and closes the dialog. Returns
    /// `true` if a draft session was open. Used before settings are persisted on app exit so a
    /// draft never survives a restart.
    pub fn discard_unapplied_preferences(&mut self) -> bool {
        if self.dialogs.open != Some(ActiveDialog::Preferences) {
            return false;
        }
        self.rollback_preferences_session();
        self.cleanup_active_dialog_on_close();
        self.dialogs.open = None;
        true
    }

    /// Re-bases an open Preferences session on the current settings right after they were
    /// applied and the host snapshotted UI state into them, so Cancel rolls back to exactly the
    /// state that was just persisted (W20). No-op without an open Preferences session.
    pub fn rebase_open_preferences_session(&mut self) {
        if self.dialogs.open == Some(ActiveDialog::Preferences)
            && self.prefs_dialog.applied_settings().is_some()
        {
            self.prefs_dialog
                .apply_session(&self.settings, &self.commands);
        }
    }

    /// Synchronizes `autosave_interval_ns` from the applied `settings.autosave`.
    pub fn sync_autosave_interval_from_settings(&mut self) {
        let auto = &self.applied_settings().autosave;
        self.autosave_interval_ns = if auto.enabled {
            auto.interval_seconds.saturating_mul(1_000_000_000)
        } else {
            0
        };
    }

    /// Returns `true` when the autosave timer interval has elapsed and the document has unsaved
    /// changes (0 heap allocations). Reads the applied settings, never a Preferences draft.
    #[inline]
    #[must_use]
    pub fn should_autosave(&self, now_ns: u64) -> bool {
        self.doc.is_autosave_dirty() && self.autosave_clock_due(now_ns)
    }

    /// Timer policy shared by committed edits and buffered recovery drafts.
    #[must_use]
    pub fn autosave_clock_due(&self, now_ns: u64) -> bool {
        let auto = &self.applied_settings().autosave;
        if !auto.enabled {
            return false;
        }
        if auto.on_every_change {
            return self.last_autosave_ns == 0
                || now_ns.saturating_sub(self.last_autosave_ns) >= ON_EVERY_CHANGE_MIN_GAP_NS;
        }
        self.autosave_interval_ns > 0
            && now_ns.saturating_sub(self.last_autosave_ns) >= self.autosave_interval_ns
    }

    /// Open the active line's style from the actual edit target, not the video target.
    pub fn open_active_style_editor(&mut self, second: Option<&second_sub::SecondSubController>) {
        let doc = second.map_or(&self.doc, |sec| &sec.doc);
        let style = doc
            .active_line()
            .and_then(|i| doc.script().events_section()?.get_event(i))
            .map(ass_core::AssEvent::style);
        self.second_sub_ui.style_editor_targets_second = second.is_some();
        self.style_editor
            .load_from_script(doc.script(), style, false);
        self.needs_style_editor_font_refresh = true;
        self.dialogs.open = Some(ActiveDialog::StyleEditor);
    }

    /// Returns `true` when a Quick Filter or Line Filter mask is active and hides every row (`#1`).
    #[inline]
    #[must_use]
    pub fn is_filtered_empty(&self) -> bool {
        (self.grid.model.has_filter_mask()
            || (self.grid.model.is_filtered() && self.grid.model.row_count() > 0))
            && self.grid.model.visible_row_count() == 0
    }

    /// Returns `true` for Automation and batch-rewrite commands that must refuse to run while the
    /// user has an uncommitted Karaoke syllable split/timing draft (`AUTO-01`).
    #[must_use]
    pub fn command_requires_clean_karaoke_draft(cmd_id: &str) -> bool {
        matches!(
            cmd_id,
            "automation/kara_templater/apply"
                | "automation/kara_templater/strip_fx"
                | "automation/auto_leadin"
                | "automation/clean_tags"
                | "automation/strip_tags"
                | "automation/select_overlaps"
                | "automation/template_doctor/fix_all"
                | "dialog/template_doctor/fix_all_safe"
                | "dialog/automation/fadeworks"
                | "dialog/automation/blur_glow"
                | "dialog/automation/clip_shape"
                | "dialog/automation/svg_import"
                | "dialog/automation/apply_sign_track"
                | "dialog/automation/apply_motion_data"
                | "dialog/kanji_timer/apply"
        ) || cmd_id.starts_with("dialog/template_doctor/fix_one/")
    }

    /// Rejects an operation in standalone mode when an uncommitted karaoke timing draft exists.
    pub(crate) fn require_clean_karaoke_draft(&mut self) -> bool {
        if self
            .karaoke
            .as_ref()
            .is_some_and(ui_audio::KaraokeTimingController::is_dirty)
        {
            let msg = self
                .catalog
                .get("err-auto-pending-karaoke")
                .unwrap_or(
                    "Commit or discard the pending karaoke timing before running Automation.",
                )
                .to_owned();
            self.record_dialog_error(msg);
            return false;
        }
        true
    }

    /// Returns `true` for commands that act on the active or selected subtitle row(s) and must
    /// abort cleanly with a localized status message when a Quick Filter hides all rows (`#1`).
    #[must_use]
    pub fn command_requires_visible_row(cmd_id: &str) -> bool {
        matches!(
            cmd_id,
            "subtitle/insert/before"
                | "subtitle/insert/after"
                | "subtitle/insert/after/smart"
                | "subtitle/insert/before/videotime"
                | "subtitle/insert/after/videotime"
                | "grid/line/next/create"
                | "edit/line/duplicate"
                | "edit/line/duplicate/shift"
                | "edit/line/duplicate/shift_back"
                | "edit/line/delete"
                | "edit/line/cut"
                | "edit/line/copy"
                | "edit/line/paste"
                | "edit/line/paste/over"
                | "edit/line/join/concatenate"
                | "edit/line/join/keep_first"
                | "edit/line/join/as_karaoke"
                | "edit/line/recombine"
                | "edit/line/split/before"
                | "edit/line/split/after"
                | "edit/line/split/by_karaoke"
                | "edit/line/split/by_newline"
                | "edit/line/split/estimate"
                | "edit/line/split/preserve"
                | "edit/line/split/video"
                | "edit/line/comment/toggle"
                | "grid/swap"
                | "grid/move/up"
                | "grid/move/down"
                | "grid/fold/create"
                | "grid/fold/toggle"
                | "grid/fold/remove"
                | "time/snap/start_video"
                | "time/snap/end_video"
                | "time/snap/scene"
                | "time/frame/current"
                | "time/continuous/start"
                | "time/continuous/end"
                | "time/add_lead/in"
                | "time/add_lead/out"
                | "time/add/lead_in"
                | "time/add/lead_out"
                | "time/length/decrease"
                | "time/length/increase"
                | "time/length/decrease/shift"
                | "time/length/increase/shift"
                | "time/shift"
                | "tool/timing_processor"
                | "time/postprocess"
                | "edit/style/bold"
                | "edit/style/italic"
                | "edit/style/underline"
                | "edit/style/strikeout"
                | "edit/normalize_tone_marks"
                | "edit/normalize_tone_marks_selection"
                | "hlouis/select_by_style"
                | "hlouis/select_by_style_dialog"
                | "hlouis/clean_whitespace"
                | "automation/auto_leadin"
                | "automation/clean_tags"
                | "automation/strip_tags"
                | "automation/select_overlaps"
                | "automation/fadeworks"
                | "automation/blur_glow"
                | "automation/clip_shape"
                | "automation/template_doctor/fix_all"
                | "dialog/template_doctor/fix_all_safe"
                | "tool/styling_assistant"
                | "tool/styling"
                | "tool/translation_assistant"
                | "tool/translation"
                | "subtitle/sort/selected/start"
                | "subtitle/sort/selected/end"
                | "subtitle/sort/selected/style"
                | "subtitle/sort/selected/actor"
                | "subtitle/sort/selected/effect"
                | "subtitle/sort/selected/layer"
                | "subtitle/second/copy_text"
                | "subtitle/second/use_second_timing"
                | "subtitle/second/use_main_timing"
        ) || cmd_id.starts_with("dialog/template_doctor/fix_one/")
    }

    /// Sets the localized status bar message explaining why a row command aborted on a 0-row filter.
    pub fn notify_filter_no_visible_rows(&mut self) {
        self.set_status_localized(
            "status-filter-no-visible-rows",
            &[],
            "No visible lines match the current Quick Filter.",
        );
    }

    /// Synchronizes `sec.doc`'s selection and `editbox.target_row_unmapped` to the active Main Grid
    /// row when Mode B (`Editable` + `EditTarget::Second`) is active (`[C3]` / `#E1`).
    pub fn sync_second_sub_edit_target_for_main(
        &mut self,
        sec: &mut second_sub::SecondSubController,
    ) {
        let is_mode_b = sec.mode == second_sub::SecondSubMode::Editable
            && sec.edit_target == second_sub::EditTarget::Second;
        if !is_mode_b {
            self.editbox.target_row_unmapped = false;
            return;
        }
        let matched = self
            .doc
            .active_line()
            .and_then(|row| {
                let ev = self.doc.script().events_section()?.get_event(row)?;
                sec.best_match_for_main_event(row, ev)
            })
            .map(|m| m.second_row);
        if let Some(sec_row) = matched {
            let was_unmapped = self.editbox.target_row_unmapped;
            self.editbox.target_row_unmapped = false;
            if sec.doc.active_line() != Some(sec_row) || was_unmapped {
                self.flush_editbox_for_target(Some(sec));
                sec.doc.set_selection(Some(sec_row), &[sec_row]);
                self.editbox.invalidate_cache();
            }
        } else if !self.editbox.target_row_unmapped {
            self.flush_editbox_for_target(Some(sec));
            self.editbox.target_row_unmapped = true;
            self.editbox.invalidate_cache();
        }
    }

    /// Dispatches a canonical command ID (from menus, toolbar, context menu, palette, or hotkey).
    #[allow(clippy::too_many_lines)]
    pub fn execute_command(&mut self, cmd_id: &str) {
        let cmd_id = commands::canonicalize_command_id(cmd_id);
        if (self.auto_running_macro.is_some()
            || self.dialogs.open == Some(ActiveDialog::AutomationLuaDialog))
            && !matches!(
                cmd_id,
                "automation/cancel_running"
                    | "dialog/automation_lua/submit"
                    | "dialog/automation_lua/cancel"
            )
        {
            return;
        }
        if !command_keeps_colour_preview(cmd_id) {
            self.rollback_main_colour_preview();
        }
        if self.is_filtered_empty() && Self::command_requires_visible_row(cmd_id) {
            self.notify_filter_no_visible_rows();
            return;
        }
        if self.video.is_approximate()
            && (cmd_id.starts_with("time/snap/")
                || cmd_id.starts_with("video/frame/")
                || cmd_id == "edit/line/split/video")
        {
            self.set_status_localized("status-video-approximate", &[], "status-video-approximate");
            return;
        }
        match cmd_id {
            "edit/undo" | "edit/redo" if self.hosted_by_app_core => {
                self.pending_commands.push(cmd_id.to_owned());
            }
            "edit/undo" => {
                self.flush_editbox_before_dialog();
                if let Ok(Some(desc)) = self.doc.undo() {
                    self.editbox.clear_pending_input_flags();
                    self.sync_grid_after_structural_edit();
                    self.sync_audio_selection_on_undo_redo();
                    if let Some(txt) = self
                        .doc
                        .active_line()
                        .and_then(|r| self.doc.script().events_section()?.get_event(r))
                        .map(ass_core::AssEvent::text)
                    {
                        self.editbox.refresh_original_snapshot(txt);
                    }
                    self.grid.scroll_to_active();
                    let loc = localize_undo_description(&desc, &self.catalog).into_owned();
                    let fallback = format!("Undo: {loc}");
                    self.set_status_localized("status-undo", &[("desc", &loc)], &fallback);
                }
            }
            "edit/redo" => {
                self.flush_editbox_before_dialog();
                if let Ok(Some(desc)) = self.doc.redo() {
                    self.editbox.clear_pending_input_flags();
                    self.sync_grid_after_structural_edit();
                    self.sync_audio_selection_on_undo_redo();
                    if let Some(txt) = self
                        .doc
                        .active_line()
                        .and_then(|r| self.doc.script().events_section()?.get_event(r))
                        .map(ass_core::AssEvent::text)
                    {
                        self.editbox.refresh_original_snapshot(txt);
                    }
                    self.grid.scroll_to_active();
                    let loc = localize_undo_description(&desc, &self.catalog).into_owned();
                    let fallback = format!("Redo: {loc}");
                    self.set_status_localized("status-redo", &[("desc", &loc)], &fallback);
                }
            }
            "time/shift" => {
                self.flush_editbox_before_dialog();
                self.dialogs.video_loaded = self.playback.is_some();
                self.dialogs.sync_shift_times_video_state();
                self.dialogs.open = Some(ActiveDialog::ShiftTimes);
            }
            "tool/timing_processor" | "time/postprocess" => {
                self.flush_editbox_before_dialog();
                self.sync_script_style_names();
                self.dialogs.keyframes_loaded = !self.loaded_keyframes.is_empty();
                self.dialogs.video_loaded = self.playback.is_some();
                self.dialogs.tpp_none_selected = self.doc.selection().is_empty();
                ui_dialogs::reset_tpp_ui_cache();
                self.dialogs.open = Some(ActiveDialog::TimingPostProcessor);
            }
            "tool/kanji_timer" | "time/kanji" => {
                self.flush_editbox_before_dialog();
                let lines: Vec<KanjiTimerInputLine> = self
                    .doc
                    .script()
                    .events()
                    .enumerate()
                    .map(|(event_index, ev)| KanjiTimerInputLine {
                        event_index,
                        style: ev.style().to_owned(),
                        start_cs: ev.start().as_cs(),
                        end_cs: ev.end().as_cs(),
                        text: ev.text().to_owned(),
                        is_comment: ev.kind() == EventKind::Comment,
                    })
                    .collect();
                self.dialogs.kanji_timer.load_lines(lines);
                self.dialogs.open = Some(ActiveDialog::KanjiTimer);
            }
            "edit/style/bold"
            | "edit/style/italic"
            | "edit/style/underline"
            | "edit/style/strikeout" => {
                if self.hosted_by_app_core {
                    self.pending_commands.push(cmd_id.to_owned());
                } else {
                    self.toggle_inline_style_tag(cmd_id);
                }
            }
            "time/length/decrease" => {
                if self.hosted_by_app_core {
                    self.pending_commands.push(cmd_id.to_owned());
                } else {
                    self.adjust_selected_line_length_cs(-10);
                }
            }
            "time/length/increase" => {
                if self.hosted_by_app_core {
                    self.pending_commands.push(cmd_id.to_owned());
                } else {
                    self.adjust_selected_line_length_cs(10);
                }
            }
            "time/length/decrease/shift" => {
                if self.hosted_by_app_core {
                    self.pending_commands.push(cmd_id.to_owned());
                } else {
                    self.adjust_selected_line_length_cs(-100);
                }
            }
            "time/length/increase/shift" => {
                if self.hosted_by_app_core {
                    self.pending_commands.push(cmd_id.to_owned());
                } else {
                    self.adjust_selected_line_length_cs(100);
                }
            }
            "tool/transform_framerate" => {
                self.flush_editbox_before_dialog();
                let video_fps = self.playback.as_ref().map(|pb| {
                    let tc = pb.timecodes();
                    if let Some((num, den)) = tc.cfr_rational() {
                        (num as f64) / (den.max(1) as f64)
                    } else {
                        let d = (tc.frame_to_time_ms(1, keyframes::TimeType::Exact)
                            - tc.frame_to_time_ms(0, keyframes::TimeType::Exact))
                        .max(1) as f64;
                        1_000.0 / d
                    }
                });
                let has_vfr = self
                    .loaded_timecodes
                    .as_ref()
                    .or_else(|| self.playback.as_ref().map(PlaybackController::timecodes))
                    .is_some_and(|tc| tc.cfr_rational().is_none());
                self.dialogs.transform_fps.sync_video(video_fps, has_vfr);
                if let Some(fps) = video_fps
                    && fps.is_finite()
                    && fps > 0.0
                {
                    self.dialogs.transform_fps.input_fps = fps;
                }
                self.dialogs.open = Some(ActiveDialog::TransformFramerate);
            }
            "video/frame_check" => {
                self.dialogs.frame_check.video_loaded = self.playback.is_some();
                self.dialogs.open = Some(ActiveDialog::FrameCheck);
            }
            "app/check_updates" => {
                self.dialogs.open = Some(ActiveDialog::UpdateChecker);
            }
            "app/command_palette" => {
                self.command_palette_query.clear();
                self.command_palette_selected = 0;
                self.palette_matches.clear();
                self.palette_last_query.clear();
                self.command_palette_open = true;
            }
            "app/toggle/toolbar" => {
                self.show_main_toolbar = !self.show_main_toolbar;
                self.settings.interface.show_toolbar = self.show_main_toolbar;
            }
            "grid/tags/show" => {
                self.settings.interface.hide_overrides_mode = 0;
                self.grid
                    .apply_interface_prefs(&self.settings.interface, self.doc.script());
                self.set_status_localized(
                    "status-override-tags-shown",
                    &[],
                    "Override tags: shown",
                );
            }
            "grid/tags/simplify" => {
                self.settings.interface.hide_overrides_mode = 1;
                self.grid
                    .apply_interface_prefs(&self.settings.interface, self.doc.script());
                self.set_status_localized(
                    "status-override-tags-simplified",
                    &[],
                    "Override tags: simplified",
                );
            }
            "grid/tags/hide" => {
                self.settings.interface.hide_overrides_mode = 2;
                self.grid
                    .apply_interface_prefs(&self.settings.interface, self.doc.script());
                self.set_status_localized(
                    "status-override-tags-hidden",
                    &[],
                    "Override tags: hidden",
                );
            }
            "grid/tag_cycle_hiding" => {
                let next = (self.settings.interface.hide_overrides_mode + 1) % 3;
                self.settings.interface.hide_overrides_mode = next;
                self.grid
                    .apply_interface_prefs(&self.settings.interface, self.doc.script());
                let (key, fallback) = match next {
                    0 => ("status-override-tags-shown", "Override tags: shown"),
                    1 => (
                        "status-override-tags-simplified",
                        "Override tags: simplified",
                    ),
                    _ => ("status-override-tags-hidden", "Override tags: hidden"),
                };
                self.set_status_localized(key, &[], fallback);
                if self.hosted_by_app_core {
                    self.pending_commands
                        .push("app/grid_cols_changed".to_owned());
                }
            }
            "video/opt/autoscroll" => {
                self.video.auto_scroll_video = !self.video.auto_scroll_video;
            }
            "video/show_overscan" => {
                self.video.show_overscan = !self.video.show_overscan;
            }
            "video/opt/ar/default"
            | "video/opt/ar/full"
            | "video/opt/ar/wide"
            | "video/opt/ar/cinematic" => {
                use ui_video::AspectRatioMode;
                let (mode, label_key, fallback) = match cmd_id {
                    "video/opt/ar/full" => (
                        AspectRatioMode::Fullscreen4x3,
                        "menu-vid-ar-full",
                        "Fullscreen (4:3)",
                    ),
                    "video/opt/ar/wide" => (
                        AspectRatioMode::Widescreen16x9,
                        "menu-vid-ar-wide",
                        "Widescreen (16:9)",
                    ),
                    "video/opt/ar/cinematic" => (
                        AspectRatioMode::Cinematic235,
                        "menu-vid-ar-cinematic",
                        "Cinematic (2.35:1)",
                    ),
                    _ => (AspectRatioMode::Default, "menu-vid-ar-default", "Default"),
                };
                self.video.display.aspect_mode = mode;
                self.set_status_localized(
                    "status-ar-override",
                    &[("mode-key", label_key)],
                    &format!("Aspect ratio override: {fallback}"),
                );
            }
            "video/opt/ar/custom" => {
                if let ui_video::AspectRatioMode::Custom(r) = self.video.display.aspect_mode {
                    self.dialogs.custom_ar_input = format!("{r:.3}");
                }
                self.dialogs.custom_ar_error = None;
                self.dialogs.open = Some(ActiveDialog::CustomAspectRatio);
            }
            "video/pan/reset" => {
                self.video.display.pan.x = 0.0;
                self.video.display.pan.y = 0.0;
                self.video.zoom_mode = ui_video::ZoomMode::Fit;
                self.video_split = VideoSplit::Auto;
            }
            "timing/jump_to_next_speech" => {
                if self.doc.selection().len() >= 2 {
                    if self.audio.vad_segments.is_empty() && self.hosted_by_app_core {
                        self.pending_commands.push(cmd_id.to_owned());
                    } else {
                        match self.quick_timing_align_selected_lines() {
                            Ok(n) if n > 0 => {
                                let n_s = n.to_string();
                                let fallback =
                                    format!("Aligned {n} line(s) to consecutive speech.");
                                self.set_status_localized(
                                    "status-quick-timing-aligned",
                                    &[("count", &n_s)],
                                    &fallback,
                                );
                            }
                            Ok(_) => {
                                self.set_status_localized(
                                    "status-quick-timing-no-update",
                                    &[],
                                    "No lines updated.",
                                );
                            }
                            Err(err) => self.record_dialog_error(err),
                        }
                    }
                } else if self.audio.vad_segments.is_empty() {
                    self.pending_commands.push(cmd_id.to_owned());
                } else if self.quick_timing_jump_to_next_speech() {
                    self.set_status_localized(
                        "status-quick-timing-next",
                        &[],
                        "Jumped to next speech.",
                    );
                } else {
                    self.set_status_localized(
                        "status-quick-timing-no-next",
                        &[],
                        "No next speech segment found.",
                    );
                }
            }
            "subtitle/insert/after/smart" | "grid/line/next/create" => {
                if self.hosted_by_app_core {
                    self.pending_commands.push(cmd_id.to_owned());
                } else {
                    let count = self
                        .doc
                        .script()
                        .events_section()
                        .map_or(0, ass_core::EventsSection::event_count);
                    let active = self.doc.active_line().unwrap_or(0);
                    let mut commit_ok = true;
                    let new_idx = if count == 0 {
                        let ev = edit_ops::build_inserted_event(
                            self.doc.script(),
                            0,
                            true,
                            self.settings.timing.default_duration_ms,
                        );
                        match edit_ops::insert_before(self.doc.script(), 0, ev) {
                            Ok(cmd) => {
                                if let Err(err) =
                                    self.doc
                                        .commit("insert line", cmd, document::CommitType::ORDER)
                                {
                                    self.record_dialog_error(err.to_string());
                                    commit_ok = false;
                                }
                            }
                            Err(err) => {
                                self.record_dialog_error(err.to_string());
                                commit_ok = false;
                            }
                        }
                        0
                    } else {
                        let target_idx = active.min(count - 1);
                        let ev = edit_ops::build_inserted_event(
                            self.doc.script(),
                            target_idx,
                            true,
                            self.settings.timing.default_duration_ms,
                        );
                        match edit_ops::insert_after(self.doc.script(), target_idx, ev) {
                            Ok(cmd) => {
                                if let Err(err) =
                                    self.doc
                                        .commit("insert line", cmd, document::CommitType::ORDER)
                                {
                                    self.record_dialog_error(err.to_string());
                                    commit_ok = false;
                                }
                            }
                            Err(err) => {
                                self.record_dialog_error(err.to_string());
                                commit_ok = false;
                            }
                        }
                        target_idx + 1
                    };
                    if commit_ok {
                        self.sync_grid_after_structural_edit();
                        self.doc.set_selection(Some(new_idx), &[new_idx]);
                        self.prune_and_sync_selection_to_visible();
                        self.grid.scroll_to_active();
                    }
                }
            }
            "edit/find" | "subtitle/find" => {
                self.flush_editbox_before_dialog();
                self.dialogs.find_status_msg = None;
                self.dialogs.open = Some(ActiveDialog::Find);
            }
            "edit/find_replace" => {
                self.flush_editbox_before_dialog();
                self.dialogs.find_status_msg = None;
                self.dialogs.open = Some(ActiveDialog::FindReplace);
            }
            "edit/find_next" | "subtitle/find/next" => {
                self.flush_editbox_before_dialog();
                self.dialogs.find_status_msg = None;
                if self.dialogs.models.find_replace.query.is_empty() {
                    self.dialogs.open = Some(ActiveDialog::Find);
                } else if self.hosted_by_app_core {
                    self.pending_commands.push("dialog/find/next".to_owned());
                } else {
                    let model = self.dialogs.models.find_replace.clone();
                    let sel_set: BTreeSet<usize> = if model.selected_only {
                        self.doc.selection().iter().copied().collect()
                    } else if let Some(vis) = self.grid.model.visible_slice() {
                        vis.iter().copied().collect()
                    } else {
                        BTreeSet::new()
                    };
                    if let Ok(mut opts) = model.to_find_replace_options(&sel_set) {
                        if !model.selected_only && self.grid.model.visible_slice().is_some() {
                            opts.scope = ass_tools::SearchScope::Selected(&sel_set);
                        }
                        if let Ok(found) = ass_tools::find_next_matching_event(
                            self.doc.script(),
                            opts,
                            self.doc.active_line(),
                            self.dialogs.find_skip_comments,
                        ) {
                            if let Some(hit) = found {
                                self.doc.set_selection(Some(hit), &[hit]);
                                self.grid.model.set_selection(Some(hit), &[hit]);
                                self.grid.scroll_to_active();
                                self.editbox.invalidate_cache();
                                let line_str = (hit + 1).to_string();
                                let fallback = format!("Found match on line {line_str}");
                                self.set_status_localized(
                                    "dlg-find-found-line",
                                    &[("line", &line_str)],
                                    &fallback,
                                );
                            } else {
                                self.set_status_localized(
                                    "dlg-find-no-matches",
                                    &[],
                                    "No matches found.",
                                );
                            }
                        } else {
                            self.dialogs.open = Some(ActiveDialog::Find);
                        }
                    } else {
                        self.dialogs.open = Some(ActiveDialog::Find);
                    }
                }
            }
            "tool/style_editor"
            | "edit/normalize_tone_marks"
            | "edit/normalize_tone_marks_selection" => {
                // The host owns the second document and its pending timing edit. Keep
                // standalone / main-only shell commands synchronous.
                if self.hosted_by_app_core
                    && (self.second_sub_ui.open || self.editbox.target_doc_slot == 1)
                {
                    self.pending_commands.push(cmd_id.to_owned());
                } else {
                    self.flush_editbox_before_dialog();
                    if cmd_id == "tool/style_editor" {
                        self.open_active_style_editor(None);
                    } else {
                        self.normalize_tone_marks_command(
                            cmd_id == "edit/normalize_tone_marks_selection",
                        );
                    }
                }
            }
            "tool/line/select" | "subtitle/select" => {
                self.flush_editbox_before_dialog();
                self.dialogs.open = Some(ActiveDialog::SelectLines);
            }
            "tool/resample" => {
                self.flush_editbox_before_dialog();
                self.sync_resample_extra_from_doc();
                self.dialogs.snapshot_resample_on_open();
                self.dialogs.open = Some(ActiveDialog::Resample);
            }
            "tool/styling_assistant" | "tool/styling" => {
                self.flush_editbox_before_dialog();
                self.sync_styling_assistant_from_doc(true);
                self.dialogs.open = Some(ActiveDialog::StylingAssistant);
            }
            "tool/translation_assistant" | "tool/translation" => {
                self.flush_editbox_before_dialog();
                if !self.can_open_translation_assistant() {
                    self.set_status_localized(
                        "status-translation-no-dialogue",
                        &[],
                        "Translation Assistant: no visible dialogue lines to translate.",
                    );
                    return;
                }
                self.sync_translation_assistant_from_doc(true);
                self.dialogs.open = Some(ActiveDialog::TranslationAssistant);
            }
            "tool/styles_manager" | "subtitle/styles" => {
                self.flush_editbox_before_dialog();
                self.second_sub_ui.style_editor_targets_second = false;
                self.dialogs.open = Some(ActiveDialog::StyleManager);
            }
            "subtitle/properties" => {
                self.flush_editbox_before_dialog();
                self.open_properties_dialog();
            }
            "tool/fonts_collector" => {
                self.flush_editbox_before_dialog();
                self.open_fonts_collector_dialog();
            }
            "subtitle/attachment" | "subtitle/attachments" => {
                self.flush_editbox_before_dialog();
                self.attachments_dialog.clear_status();
                self.dialogs.open = Some(ActiveDialog::Attachments);
            }
            "subtitle/spellcheck" => {
                self.settings.spellcheck.enabled = !self.settings.spellcheck.enabled;
                self.sync_spellcheck_enabled();
                if self.settings.spellcheck.enabled {
                    self.set_status_localized("status-spellcheck-on", &[], "Spell Checker: ON");
                } else {
                    self.set_status_localized("status-spellcheck-off", &[], "Spell Checker: OFF");
                }
            }
            "file/save" | "subtitle/save" => {
                self.flush_editbox_before_dialog();
                self.push_pending_command_dedup("subtitle/save");
            }
            "subtitle/save/as" => {
                self.flush_editbox_before_dialog();
                self.push_pending_command_dedup("subtitle/save/as");
            }
            "edit/line/paste/over" => {
                self.flush_editbox_before_dialog();
                self.dialogs.open = Some(ActiveDialog::PasteOver);
                if self.hosted_by_app_core {
                    self.pending_commands.push(cmd_id.to_owned());
                }
            }
            "subtitle/sort/dialog" => {
                self.flush_editbox_before_dialog();
                let from_second = std::mem::take(&mut self.sort_from_second_menu);
                self.sort_targets_second = from_second
                    || (self.second_sub_ui.open
                        && self.second_sub_ui.editable
                        && self.editbox.target_doc_slot == 1);
                self.dialogs.open = Some(ActiveDialog::SortLines);
            }
            "subtitle/export" => {
                self.flush_editbox_before_dialog();
                if !self.commit_dirty_karaoke_before_dialog() {
                    return;
                }
                self.dialogs.open = Some(ActiveDialog::Export);
            }
            "video/details" | "video/jump"
                if !self.has_loaded_video() && self.playback.is_none() =>
            {
                self.set_status_localized("status-no-video-loaded", &[], "No video loaded");
            }
            "video/details" => self.dialogs.open = Some(ActiveDialog::VideoDetails),
            "video/open/dummy" => self.dialogs.open = Some(ActiveDialog::DummyVideo),
            "video/hdr_mode/auto" => {
                self.settings.video.hdr_mode = settings::HdrDisplayMode::Auto;
                self.pending_commands.push(cmd_id.to_owned());
            }
            "video/hdr_mode/passthrough" => {
                self.settings.video.hdr_mode = settings::HdrDisplayMode::HdrPassthrough;
                self.pending_commands.push(cmd_id.to_owned());
            }
            "video/hdr_mode/tone_map" => {
                self.settings.video.hdr_mode = settings::HdrDisplayMode::ToneMapSdr;
                self.pending_commands.push(cmd_id.to_owned());
            }
            "video/deinterlace/auto" => {
                self.settings.video.deinterlace_mode = settings::DeinterlaceMode::Auto;
                self.pending_commands.push(cmd_id.to_owned());
            }
            "video/deinterlace/tff" => {
                self.settings.video.deinterlace_mode = settings::DeinterlaceMode::TopFieldFirst;
                self.pending_commands.push(cmd_id.to_owned());
            }
            "video/deinterlace/bff" => {
                self.settings.video.deinterlace_mode = settings::DeinterlaceMode::BottomFieldFirst;
                self.pending_commands.push(cmd_id.to_owned());
            }
            "video/deinterlace/off" => {
                self.settings.video.deinterlace_mode = settings::DeinterlaceMode::Off;
                self.pending_commands.push(cmd_id.to_owned());
            }
            "subtitle/second/mode_reference" => {
                self.second_sub_ui.editable = false;
                self.pending_commands.push(cmd_id.to_owned());
            }
            "subtitle/second/mode_editable" => {
                self.second_sub_ui.editable = true;
                self.pending_commands.push(cmd_id.to_owned());
            }
            "video/align" | "video/ycbcr_check" if self.playback.is_none() => {
                // Never queue an alignment or offer the placeholder TV.709 matrix.
                self.set_status_localized("status-no-video-loaded", &[], "No video loaded");
            }
            "video/ycbcr_check" => {
                let (w, h) = self.upright_video_details_dimensions();
                if self.hosted_by_app_core {
                    self.pending_commands.push(cmd_id.to_owned());
                } else if self.video_details.ass_matrix_target().is_empty() {
                    self.set_status_localized(
                        "status-video-color-unknown",
                        &[],
                        "Video matrix or range unknown. Script colors unchanged.",
                    );
                } else if let Some(info) =
                    detect_ycbcr_mismatch(self.doc.script(), self.video_details.ycbcr_matrix, w, h)
                {
                    self.ycbcr_mismatch = info;
                    self.dialogs.open = Some(ActiveDialog::MismatchPrompt);
                } else {
                    self.set_status_localized(
                        "status-ycbcr-matches",
                        &[],
                        "YCbCr Matrix matches video.",
                    );
                }
            }
            "edit/line/join/concatenate"
            | "edit/line/join/keep_first"
            | "edit/line/join/as_karaoke" => {
                if self.hosted_by_app_core {
                    self.pending_commands.push(cmd_id.to_owned());
                } else {
                    let _ = self.doc.flush_amend();
                    let sel: BTreeSet<usize> = self.doc.selection().iter().copied().collect();
                    let mode = match cmd_id {
                        "edit/line/join/keep_first" => ass_tools::JoinMode::KeepFirst,
                        "edit/line/join/as_karaoke" => ass_tools::JoinMode::AsKaraoke,
                        _ => ass_tools::JoinMode::Concatenate {
                            separator: r"\N".to_owned(),
                        },
                    };
                    if let Ok(cmd) = ass_tools::join_lines(self.doc.script(), &sel, &mode) {
                        let _ = self
                            .doc
                            .commit("join lines", cmd, document::CommitType::ORDER);
                        self.sync_grid_after_structural_edit();
                    }
                }
            }
            "edit/line/split/by_karaoke" => {
                if self.hosted_by_app_core {
                    self.pending_commands.push(cmd_id.to_owned());
                } else {
                    let _ = self.doc.flush_amend();
                    let mut sel: BTreeSet<usize> = self.doc.selection().iter().copied().collect();
                    if sel.is_empty() {
                        sel.insert(self.doc.active_line().unwrap_or(0));
                    }
                    if let Ok(cmd) = ass_tools::split_selected_by_karaoke(self.doc.script(), &sel)
                        && !matches!(&cmd, ass_core::EditCommand::Batch(v) if v.is_empty())
                    {
                        let _ = self.doc.commit(
                            "split lines by karaoke",
                            cmd,
                            document::CommitType::ORDER,
                        );
                        self.sync_grid_after_structural_edit();
                    }
                }
            }
            "edit/line/split/video" => {
                if self.hosted_by_app_core {
                    self.pending_commands.push(cmd_id.to_owned());
                } else if let Some(pb) = self.playback.as_ref() {
                    let _ = self.doc.flush_amend();
                    let active = self.doc.active_line().unwrap_or(0);
                    let tc = self
                        .loaded_timecodes
                        .as_ref()
                        .unwrap_or_else(|| pb.timecodes());
                    let split_time = ass_core::AssTime::from_cs(
                        tc.frame_to_time_cs(pb.current_frame(), keyframes::TimeType::Start),
                    );
                    if let Ok(cmd) = ass_tools::split_line(
                        self.doc.script(),
                        active,
                        ass_tools::SplitMode::AtTime(split_time),
                    ) && !matches!(&cmd, ass_core::EditCommand::Batch(v) if v.is_empty())
                    {
                        let _ = self.doc.commit(
                            "split line at video",
                            cmd,
                            document::CommitType::ORDER,
                        );
                        self.sync_grid_after_structural_edit();
                    }
                } else {
                    self.set_status_localized("status-no-video-loaded", &[], "No video loaded");
                }
            }
            "edit/line/split/by_newline"
            | "edit/line/split/estimate"
            | "edit/line/split/preserve" => {
                if self.hosted_by_app_core {
                    self.pending_commands.push(cmd_id.to_owned());
                } else {
                    let _ = self.doc.flush_amend();
                    let active = self.doc.active_line().unwrap_or(0);
                    let mode = match cmd_id {
                        "edit/line/split/estimate" => {
                            let text = self
                                .doc
                                .script()
                                .events_section()
                                .and_then(|s| s.get_event(active))
                                .map_or("", ass_core::AssEvent::text);
                            let byte_pos =
                                resolve_split_byte_offset(text, self.editbox.cursor_char_index());
                            ass_tools::SplitMode::AtCursor(byte_pos)
                        }
                        "edit/line/split/preserve" => {
                            let text = self
                                .doc
                                .script()
                                .events_section()
                                .and_then(|s| s.get_event(active))
                                .map_or("", ass_core::AssEvent::text);
                            let byte_pos =
                                resolve_split_byte_offset(text, self.editbox.cursor_char_index());
                            ass_tools::SplitMode::PreserveTimes(byte_pos)
                        }
                        _ => ass_tools::SplitMode::ByHardNewline,
                    };
                    if let Ok(cmd) = ass_tools::split_line(self.doc.script(), active, mode) {
                        let _ = self
                            .doc
                            .commit("split line", cmd, document::CommitType::ORDER);
                        self.sync_grid_after_structural_edit();
                    }
                }
            }
            "video/zoom/fit" => {
                self.video.zoom_mode = ui_video::ZoomMode::Fit;
                self.video.display.pan = ui_video::visual_tools::Vec2::default();
                self.video_split = VideoSplit::Auto;
            }
            "video/zoom/25" => {
                self.video.zoom_tenths = 250;
                self.video.zoom_mode = ui_video::ZoomMode::Fixed;
                self.video_split = VideoSplit::Auto;
            }
            "video/zoom/37.5" => {
                self.video.zoom_tenths = 375;
                self.video.zoom_mode = ui_video::ZoomMode::Fixed;
                self.video_split = VideoSplit::Auto;
            }
            "video/zoom/50" => {
                self.video.zoom_tenths = 500;
                self.video.zoom_mode = ui_video::ZoomMode::Fixed;
                self.video_split = VideoSplit::Auto;
            }
            "video/zoom/75" => {
                self.video.zoom_tenths = 750;
                self.video.zoom_mode = ui_video::ZoomMode::Fixed;
                self.video_split = VideoSplit::Auto;
            }
            "video/zoom/100" | "video/zoom/200" => {
                self.video.zoom_tenths = 1000;
                self.video.zoom_mode = ui_video::ZoomMode::Fixed;
                self.video_split = VideoSplit::Auto;
            }
            "video/zoom/in" => self.step_video_zoom_command(true),
            "video/zoom/out" => self.step_video_zoom_command(false),
            "video/jump" => {
                let total_frames = if self.loaded_video_frames > 0 {
                    self.loaded_video_frames
                } else {
                    self.video_details.frame_count
                };
                self.dialogs.models.jump_to.total_frames = total_frames;
                if let Some(pb) = self.playback.as_ref() {
                    self.dialogs.models.jump_to.frame = pb.current_frame();
                    self.dialogs.models.jump_to.time_ms = pb.current_time_ms();
                } else if let Some(ms) = self.audio.video_marker_ms {
                    self.dialogs.models.jump_to.time_ms = ms;
                }
                self.dialogs.reset_jump_to_buffers();
                self.dialogs.open = Some(ActiveDialog::JumpTo);
            }
            "app/options" => {
                ui_theme::refresh_installed_system_font_families();
                self.needs_custom_font_sync = true;
                self.prefs_dialog.active_page = PrefsPage::General;
                self.prefs_dialog.system_is_dark = Some(self.system_is_dark);
                self.prefs_dialog.now_minutes = Some(self.effective_now_minutes());
                self.prefs_dialog
                    .begin_session(&self.settings, &self.commands);
                self.dialogs.open = Some(ActiveDialog::Preferences);
            }
            "app/hotkeys" | "help/shortcuts" => {
                self.hotkeys_dialog.begin_session(&self.commands);
                self.dialogs.open = Some(ActiveDialog::Hotkeys);
            }
            "video/detach" => {
                let next = !self.layout_state.detached_video.detached;
                self.layout_state.detached_video.detached = next;
                self.settings.video.detached_video = next;
                self.detached_pos_applied = false;
                self.last_detached_theme_dark = None;
                self.last_detached_title_locale = None;
                if next {
                    let raw_x = self.settings.video.detached_video_x as f32;
                    let raw_y = self.settings.video.detached_video_y as f32;
                    let raw_w = (self.settings.video.detached_video_w as f32).max(240.0);
                    let raw_h = (self.settings.video.detached_video_h as f32).max(180.0);
                    self.layout_state.detached_video.x = if raw_x.is_finite() && raw_x > -30_000.0 {
                        raw_x
                    } else {
                        60.0
                    };
                    self.layout_state.detached_video.y = if raw_y.is_finite() && raw_y > -30_000.0 {
                        raw_y
                    } else {
                        60.0
                    };
                    self.layout_state.detached_video.w = raw_w;
                    self.layout_state.detached_video.h = raw_h;
                }
                if next {
                    self.set_status_localized(
                        "status-detached-video",
                        &[],
                        "Detached video window.",
                    );
                } else {
                    self.set_status_localized(
                        "status-reattached-video",
                        &[],
                        "Re-attached video panel.",
                    );
                }
            }
            "app/layout/reset" => {
                let _ = self.apply_layout_preset(crate::layout_presets::BUILTIN_CLASSIC);
                self.set_status_localized("status-layout-reset", &[], "Restored Classic layout.");
            }
            "video/keyframes/open" | "keyframe/open" => {
                if self.hosted_by_app_core {
                    self.pending_commands.push(cmd_id.to_owned());
                } else if !self.headless_no_rfd {
                    let title = self
                        .catalog
                        .get("dlg-pick-open-keyframes")
                        .unwrap_or("Open Keyframes");
                    let filter_lbl = self
                        .catalog
                        .get("dlg-filter-keyframes")
                        .unwrap_or("Keyframes");
                    if let Some(hook) = ui_dialogs_extra::native_file_dialog_hook()
                        && let Some(p) = hook
                            .pick_files(title, &[(filter_lbl, &["txt", "log", "stats", "pass"])])
                            .into_iter()
                            .next()
                        && let Err(e) = self.open_keyframes_from_path(&p)
                    {
                        self.status_message.clone_from(&e);
                        self.pending_error = Some(e);
                    }
                }
            }
            "video/keyframes/save" | "keyframe/save" => {
                if self.loaded_keyframes.is_empty() {
                    let msg = self
                        .catalog
                        .get("err-no-keyframes-loaded")
                        .unwrap_or("no keyframes loaded")
                        .to_owned();
                    self.status_message.clone_from(&msg);
                    self.pending_error = Some(msg);
                } else if self.hosted_by_app_core {
                    self.pending_commands.push(cmd_id.to_owned());
                } else if !self.headless_no_rfd {
                    let title = self
                        .catalog
                        .get("dlg-pick-save-keyframes")
                        .unwrap_or("Save Keyframes");
                    let filter_lbl = self
                        .catalog
                        .get("dlg-filter-aegisub-keyframes")
                        .unwrap_or("Aegisub Keyframes");
                    if let Some(hook) = ui_dialogs_extra::native_file_dialog_hook()
                        && let Some(p) = hook.save_file(title, None, &[(filter_lbl, &["txt"])])
                    {
                        match self.save_keyframes_to_path(&p) {
                            Ok(n) => {
                                self.pending_error = None;
                                let n_s = n.to_string();
                                let fallback = format!("Saved {n} keyframe(s).");
                                self.set_status_localized(
                                    "status-keyframes-saved",
                                    &[("count", &n_s)],
                                    &fallback,
                                );
                            }
                            Err(e) => {
                                self.status_message.clone_from(&e);
                                self.pending_error = Some(e);
                            }
                        }
                    }
                }
            }
            "video/keyframes/close" | "keyframe/close"
                if self.hosted_by_app_core && self.keyframes_path.is_some() =>
            {
                self.pending_commands.push(cmd_id.to_owned());
            }
            "video/keyframes/close" | "keyframe/close" => self.close_keyframes(),
            "video/timecodes/open" => {
                if self.hosted_by_app_core {
                    self.pending_commands.push(cmd_id.to_owned());
                } else if !self.headless_no_rfd {
                    let title = self
                        .catalog
                        .get("dlg-pick-open-timecodes")
                        .unwrap_or("Open Timecodes");
                    let filter_lbl = self
                        .catalog
                        .get("dlg-filter-timecodes")
                        .unwrap_or("Timecodes");
                    if let Some(hook) = ui_dialogs_extra::native_file_dialog_hook()
                        && let Some(p) = hook
                            .pick_files(title, &[(filter_lbl, &["txt"])])
                            .into_iter()
                            .next()
                        && let Err(e) = self.open_timecodes_from_path(&p)
                    {
                        self.status_message.clone_from(&e);
                        self.pending_error = Some(e);
                    }
                }
            }
            "video/timecodes/save" => {
                if self.hosted_by_app_core {
                    self.pending_commands.push(cmd_id.to_owned());
                } else if !self.headless_no_rfd {
                    let title = self
                        .catalog
                        .get("dlg-pick-save-timecodes")
                        .unwrap_or("Save Timecodes");
                    let filter_lbl = self
                        .catalog
                        .get("dlg-filter-timecodes-v2")
                        .unwrap_or("Timecodes v2");
                    if let Some(hook) = ui_dialogs_extra::native_file_dialog_hook()
                        && let Some(p) = hook.save_file(title, None, &[(filter_lbl, &["txt"])])
                    {
                        match self.save_timecodes_to_path(&p) {
                            Ok(n) => {
                                let n_s = n.to_string();
                                let fallback = format!("Saved {n} frame timecodes.");
                                self.set_status_localized(
                                    "status-timecodes-saved",
                                    &[("count", &n_s)],
                                    &fallback,
                                );
                            }
                            Err(e) => {
                                self.status_message.clone_from(&e);
                                self.pending_error = Some(e);
                            }
                        }
                    }
                }
            }
            "video/timecodes/close" if self.hosted_by_app_core && self.timecodes_path.is_some() => {
                self.pending_commands.push(cmd_id.to_owned());
            }
            "video/timecodes/close" => self.close_timecodes(),
            "subtitle/open/video" => {
                if self.hosted_by_app_core
                    || self.doc.is_dirty()
                    || self.file_menu.second_sub_dirty
                    || self.has_unsaved_draft()
                {
                    let _ = self.try_handle_file_menu_command(cmd_id);
                } else {
                    self.dialogs.open = Some(ActiveDialog::MkvImport);
                }
            }
            "app/about" => self.dialogs.open = Some(ActiveDialog::About),
            "app/log" => self.dialogs.open = Some(ActiveDialog::LogWindow),
            "automation/manager" => {
                if self.hosted_by_app_core {
                    self.pending_commands.push("automation/manager".to_owned());
                } else {
                    self.dialogs.open = Some(ActiveDialog::AutomationManager);
                }
            }
            "automation/reload" => {
                if self.hosted_by_app_core {
                    self.pending_commands.push("automation/reload".to_owned());
                } else {
                    self.set_status_localized("menu-auto-reload", &[], "Reload Autoload Scripts");
                }
            }
            "automation/run_macro" => {
                if self.hosted_by_app_core {
                    self.pending_commands
                        .push("automation/run_macro".to_owned());
                }
            }
            "automation/kara_templater" | "automation/karaoke_templater" => {
                self.flush_editbox_before_dialog();
                let (tpl_cnt, code_cnt) =
                    dialogs_dispatch::count_karaoke_templates(self.doc.script());
                self.dialogs.kara_template_count = tpl_cnt;
                self.dialogs.kara_code_count = code_cnt;
                self.dialogs.open = Some(ActiveDialog::KaraokeTemplater);
            }
            "automation/kara_templater/apply" => {
                self.flush_editbox_before_dialog();
                self.pending_commands
                    .push("automation/kara_templater/apply".to_owned());
            }
            "automation/auto_leadin"
            | "automation/clean_tags"
            | "automation/select_overlaps"
            | "automation/strip_tags" => {
                self.flush_editbox_before_dialog();
                self.run_automation_builtin_command(cmd_id);
            }
            "automation/fadeworks" => {
                self.flush_editbox_before_dialog();
                self.dialogs.fadeworks_fps = self.effective_video_fps();
                self.dialogs.open = Some(ActiveDialog::FadeWorks);
            }
            "automation/blur_glow" => {
                self.flush_editbox_before_dialog();
                self.dialogs.video_loaded = self.playback.is_some();
                self.dialogs.open = Some(ActiveDialog::BlurGlow);
            }
            "automation/motion_tracker" | "video/tracker" => {
                self.flush_editbox_before_dialog();
                self.dialogs.video_loaded = self.playback.is_some();
                self.dialogs.motion_tracker.total_frames = self.loaded_video_frames;
                let cur = self
                    .playback
                    .as_ref()
                    .map_or(0, PlaybackController::current_frame);
                self.dialogs.motion_tracker.current_frame = cur;
                if self.dialogs.motion_tracker.end_frame == 0 && self.loaded_video_frames > 0 {
                    self.dialogs.motion_tracker.end_frame = self.loaded_video_frames - 1;
                }
                if self.dialogs.motion_tracker.tracked_poses.is_empty() {
                    self.dialogs.motion_tracker.ref_frame = cur;
                    let vw = self.video.display.video_w.max(1.0);
                    let vh = self.video.display.video_h.max(1.0);
                    if vw > 4.0 && vh > 4.0 {
                        let x0 = vw * 0.25;
                        let x1 = vw * 0.75;
                        let y0 = vh * 0.25;
                        let y1 = vh * 0.75;
                        self.dialogs.motion_tracker.region_quad =
                            [[x0, y0], [x1, y0], [x1, y1], [x0, y1]];
                    }
                }
                self.dialogs.open = Some(ActiveDialog::MotionTracker);
            }
            "automation/clip_shape" => {
                self.flush_editbox_before_dialog();
                self.dialogs.open = Some(ActiveDialog::ClipShape);
            }
            "automation/svg_import" => {
                self.flush_editbox_before_dialog();
                self.dialogs.open = Some(ActiveDialog::SvgImport);
            }
            "app/display/full" => self.layout_state.mode = ViewMode::Full,
            "app/display/standard" => self.layout_state.mode = ViewMode::VideoAndSubs,
            "app/display/audio_subs" => self.layout_state.mode = ViewMode::AudioAndSubs,
            "app/display/subs" => self.layout_state.mode = ViewMode::SubsOnly,
            "view/filter/all" => self.set_line_filter(ui_grid::LineFilter::All),
            "view/filter/dialogue" => self.set_line_filter(ui_grid::LineFilter::Dialogue),
            "view/filter/karaoke" => self.set_line_filter(ui_grid::LineFilter::Karaoke),
            "view/filter/cycle" => self.cycle_line_filter(),
            "subtitle/sort/start"
            | "subtitle/sort/end"
            | "subtitle/sort/style"
            | "subtitle/sort/actor"
            | "subtitle/sort/effect"
            | "subtitle/sort/layer"
            | "grid/sort/start"
            | "grid/sort/end"
            | "grid/sort/style"
            | "grid/sort/actor"
            | "grid/sort/effect"
            | "grid/sort/layer"
            | "grid/sort/text"
            | "subtitle/sort/selected/start"
            | "subtitle/sort/selected/end"
            | "subtitle/sort/selected/style"
            | "subtitle/sort/selected/actor"
            | "subtitle/sort/selected/effect"
            | "subtitle/sort/selected/layer" => {
                if self.hosted_by_app_core {
                    self.pending_commands.push(cmd_id.to_owned());
                } else {
                    let _ = self.doc.flush_amend();
                    let (key, selected_only) = sort_spec_for_cmd(cmd_id);
                    let scope = selected_only.then_some(self.doc.selection());
                    if let Ok(cmd) = edit_ops::stable_sort(self.doc.script(), key, false, scope)
                        && !matches!(&cmd, ass_core::EditCommand::Batch(v) if v.is_empty())
                    {
                        let _ = self
                            .doc
                            .commit("sort lines", cmd, document::CommitType::ORDER);
                        self.sync_grid_after_structural_edit();
                    }
                }
            }
            "subtitle/select/all" => {
                if self.hosted_by_app_core {
                    self.pending_commands.push(cmd_id.to_owned());
                } else if let Some(vis) = self.grid.model.visible_slice() {
                    let all = vis.to_vec();
                    let active = self
                        .doc
                        .active_line()
                        .filter(|a| all.binary_search(a).is_ok())
                        .or_else(|| all.first().copied());
                    self.doc.set_selection(active, &all);
                    self.grid
                        .model
                        .set_selection(self.doc.active_line(), self.doc.selection());
                } else {
                    self.doc.select_all_rows();
                    self.grid
                        .model
                        .set_selection(self.doc.active_line(), self.doc.selection());
                }
            }
            "subtitle/select/visible" => {
                if self.hosted_by_app_core {
                    self.pending_commands.push(cmd_id.to_owned());
                } else {
                    let cur_cs = self.playback.as_ref().map(|pb| {
                        let tc = self
                            .loaded_timecodes
                            .as_ref()
                            .unwrap_or_else(|| pb.timecodes());
                        tc.frame_to_time_cs(pb.current_frame(), keyframes::TimeType::Start)
                    });
                    let mut vis_hits = Vec::new();
                    if let Some(sec) = self.doc.script().events_section() {
                        let check_row = |idx: usize| -> bool {
                            let Some(ev) = sec.get_event(idx) else {
                                return false;
                            };
                            match cur_cs {
                                Some(t) => ev.start().as_cs() <= t && t < ev.end().as_cs(),
                                None => true,
                            }
                        };
                        if let Some(vis) = self.grid.model.visible_slice() {
                            for &idx in vis {
                                if check_row(idx) {
                                    vis_hits.push(idx);
                                }
                            }
                        } else {
                            for idx in 0..sec.event_count() {
                                if check_row(idx) {
                                    vis_hits.push(idx);
                                }
                            }
                        }
                    }
                    if !vis_hits.is_empty() {
                        let first = vis_hits.first().copied();
                        self.doc.set_selection_presorted(first, vis_hits);
                        self.prune_and_sync_selection_to_visible();
                    }
                }
            }
            "hlouis/select_by_style" => {
                if self.hosted_by_app_core {
                    self.pending_commands.push(cmd_id.to_owned());
                } else {
                    let active = self.doc.active_line().unwrap_or(0);
                    let report = quick_select_by_style(self.doc.script(), active, false);
                    let filtered_sel: Vec<usize> =
                        if let Some(vis) = self.grid.model.visible_slice() {
                            report
                                .selection
                                .iter()
                                .copied()
                                .filter(|r| vis.binary_search(r).is_ok())
                                .collect()
                        } else {
                            report.selection
                        };
                    if !filtered_sel.is_empty() {
                        let next_active = report
                            .active_line
                            .filter(|a| filtered_sel.binary_search(a).is_ok())
                            .or_else(|| filtered_sel.first().copied());
                        self.doc.set_selection(next_active, &filtered_sel);
                        self.grid.model.set_selection(next_active, &filtered_sel);
                    }
                    let msg = if self.catalog.locale() == Locale::Vi {
                        report.message_vi
                    } else {
                        report.message_en
                    };
                    self.set_status_plain(msg);
                }
            }
            "hlouis/select_by_style_dialog" => {
                self.flush_editbox_before_dialog();
                self.dialogs.hlouis_styles = build_style_counts(self.doc.script());
                self.dialogs.open = Some(ActiveDialog::HlouisSelectByStyle);
            }
            "hlouis/clean_whitespace" => {
                self.flush_editbox_before_dialog();
                self.hlouis_clean_preview_key = None;
                self.refresh_hlouis_clean_preview_if_needed();
                self.dialogs.open = Some(ActiveDialog::HlouisCleanWhitespace);
            }
            "automation/template_doctor" => {
                self.flush_editbox_before_dialog();
                self.dialogs.template_diags = lint_script(self.doc.script());
                self.dialogs.open = Some(ActiveDialog::TemplateDoctor);
            }
            "playback/speed_up" => {
                let next = settings::step_playback_speed_up(self.settings.playback_speed);
                self.settings.playback_speed = next;
                self.video.playback_speed = next;
                let speed_str = format!("{next:.2}");
                let trimmed = speed_str.trim_end_matches('0').trim_end_matches('.');
                let fallback = format!("Playback speed: {trimmed}x");
                self.set_status_localized(
                    "status-playback-speed",
                    &[("speed", trimmed)],
                    &fallback,
                );
            }
            "playback/speed_down" => {
                let next = settings::step_playback_speed_down(self.settings.playback_speed);
                self.settings.playback_speed = next;
                self.video.playback_speed = next;
                let speed_str = format!("{next:.2}");
                let trimmed = speed_str.trim_end_matches('0').trim_end_matches('.');
                let fallback = format!("Playback speed: {trimmed}x");
                self.set_status_localized(
                    "status-playback-speed",
                    &[("speed", trimmed)],
                    &fallback,
                );
            }
            "playback/speed_reset" => {
                self.settings.playback_speed = 1.0;
                self.video.playback_speed = 1.0;
                self.set_status_localized(
                    "status-playback-speed",
                    &[("speed", "1.0")],
                    "Playback speed: 1.0x",
                );
            }
            "audio/opt/next_line_commit" => {
                self.audio.auto_next = !self.audio.auto_next;
                self.dialogue_timing.config.go_to_next_on_commit = self.audio.auto_next;
                self.settings
                    .set_unknown_bool("audio_auto_next", self.audio.auto_next);
                if self.audio.auto_next {
                    self.set_status_localized(
                        "status-audio-next-line-enabled",
                        &[],
                        "Next line on commit enabled",
                    );
                } else {
                    self.set_status_localized(
                        "status-audio-next-line-disabled",
                        &[],
                        "Next line on commit disabled",
                    );
                }
                if self.hosted_by_app_core {
                    self.pending_commands
                        .push("app/grid_cols_changed".to_owned());
                }
            }
            "audio/equalizer" => {
                self.dialogs.reset_audio_eq_on_open(&self.settings);
                self.dialogs.open = Some(ActiveDialog::AudioEqualizer);
                self.set_status_localized("dlg-eq-title", &[], "Audio Equalizer");
            }
            cmd if self.try_handle_file_menu_command(cmd) => {}
            _ => {
                if self.hosted_by_app_core {
                    if is_app_core_owned_command(cmd_id) {
                        self.push_pending_command_dedup(cmd_id);
                    } else {
                        let msg =
                            self.format_catalog("err-unknown-command", &[("cmd", cmd_id)], || {
                                format!("Unknown command: {cmd_id}")
                            });
                        self.status_message.clone_from(&msg);
                        self.pending_error = Some(msg);
                    }
                } else {
                    let fallback = format!("Command: {cmd_id}");
                    self.set_status_localized(
                        "status-command-executed",
                        &[("cmd", cmd_id)],
                        &fallback,
                    );
                    self.push_pending_command_dedup(cmd_id);
                }
            }
        }
    }

    /// Renders one complete application frame into `ui` with strict repaint discipline.
    pub fn show(
        &mut self,
        ui: &mut Ui,
        video_supplier: Option<&dyn VideoFrameSupplier>,
        audio_provider: Option<&dyn AudioColumnProvider>,
        clock: &dyn Clock,
    ) {
        self.show_with_providers(ui, video_supplier, audio_provider, None, None, clock);
    }

    /// Renders one complete application frame into `ui`, wiring optional `style_preview` and
    /// `font_provider` into the Style Editor and Missing Fonts Check dialogs.
    #[allow(clippy::too_many_lines)]
    pub fn show_with_providers(
        &mut self,
        ui: &mut Ui,
        video_supplier: Option<&dyn VideoFrameSupplier>,
        audio_provider: Option<&dyn AudioColumnProvider>,
        style_preview: Option<&dyn StylePreviewTarget>,
        font_provider: Option<&dyn FontAvailability>,
        clock: &dyn Clock,
    ) {
        self.show_with_providers_and_second_sub(
            ui,
            video_supplier,
            audio_provider,
            style_preview,
            font_provider,
            None,
            clock,
        );
    }

    /// Renders the full shell with optional providers and an optional open second subtitle.
    #[allow(clippy::too_many_lines, clippy::too_many_arguments)]
    pub fn show_with_providers_and_second_sub(
        &mut self,
        ui: &mut Ui,
        video_supplier: Option<&dyn VideoFrameSupplier>,
        audio_provider: Option<&dyn AudioColumnProvider>,
        style_preview: Option<&dyn StylePreviewTarget>,
        font_provider: Option<&dyn FontAvailability>,
        second_sub: Option<&mut second_sub::SecondSubController>,
        clock: &dyn Clock,
    ) {
        self.show_with_providers_second_sub_and_export(
            ui,
            video_supplier,
            audio_provider,
            style_preview,
            font_provider,
            second_sub,
            ExportFilterRunners::default(),
            clock,
        );
    }

    /// Renders the full shell with optional providers, optional second subtitle, and Export filter
    /// runners (`ExportFilterRunners` for `KaraokeTemplater` and registered Automation 4 filters).
    #[allow(clippy::too_many_lines, clippy::too_many_arguments)]
    pub fn show_with_providers_second_sub_and_export(
        &mut self,
        ui: &mut Ui,
        video_supplier: Option<&dyn VideoFrameSupplier>,
        audio_provider: Option<&dyn AudioColumnProvider>,
        style_preview: Option<&dyn StylePreviewTarget>,
        font_provider: Option<&dyn FontAvailability>,
        mut second_sub: Option<&mut second_sub::SecondSubController>,
        export_runners: ExportFilterRunners<'_>,
        clock: &dyn Clock,
    ) {
        // W22 K2: dialogs and menus stay inside what the shell gets, i.e. under the host's
        // caption bar (drawn as a top panel before `show`), never over its native buttons.
        ui_theme::modal::set_client_rect(ui.ctx(), ui.available_rect_before_wrap());
        self.file_menu.poll_and_prefetch_recent_probes(ui.ctx());
        let frame_now_ns = clock.now_ns();
        let dt_ms = if self.perf_last_frame_ns > 0 && frame_now_ns > self.perf_last_frame_ns {
            ((frame_now_ns - self.perf_last_frame_ns) as f32 * 1.0e-6).clamp(0.1, 2_000.0)
        } else {
            ui.input(|i| (i.unstable_dt * 1000.0).clamp(0.1, 2_000.0))
        };
        self.perf_last_frame_ns = frame_now_ns;
        self.perf_ema_dt_ms = if self.perf_ema_dt_ms <= 0.0 {
            dt_ms
        } else {
            self.perf_ema_dt_ms * 0.85 + dt_ms * 0.15
        };
        let ctx_fonts_id = egui::Id::unique(SHELL_CTX_FONTS_READY_ID);
        let ctx_fonts_ready = ui
            .ctx()
            .data(|d| d.get_temp::<bool>(ctx_fonts_id))
            .unwrap_or(false);
        if !self.fonts_installed || !ctx_fonts_ready {
            if self.async_startup_fonts {
                self.pending_font_defs = Some(self.theme.install_fast_startup_fonts(ui.ctx()));
            } else {
                self.theme.install_fonts(ui.ctx());
            }
            self.sync_custom_font_families(ui.ctx());
            self.needs_custom_font_sync = false;
            self.fonts_installed = true;
            ui.ctx().data_mut(|d| d.insert_temp(ctx_fonts_id, true));
        } else if !self.any_modal_open()
            && let Some(ref rx) = self.pending_font_defs
        {
            match rx.try_recv() {
                Ok(defs) => {
                    if defs.font_data.keys().any(|k| k.starts_with("hlouis_")) {
                        self.theme.apply_received_fonts(ui.ctx(), defs);
                        self.sync_custom_font_families(ui.ctx());
                        self.needs_custom_font_sync = false;
                    }
                    self.pending_font_defs = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.pending_font_defs = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        self.second_sub_ui.open = second_sub.is_some();
        if let Some(ref sec) = second_sub {
            self.second_sub_ui.editable = sec.mode == second_sub::SecondSubMode::Editable;
        }
        self.tick_eye_comfort(ui.ctx());
        let pal_rev = self.theme.revision();
        if self.last_theme_rev != pal_rev || !ctx_fonts_ready {
            self.theme.apply_style(ui.ctx());
            ui.set_style(ui.ctx().global_style());
            self.last_theme_rev = pal_rev;
            self.needs_custom_font_sync = true;
        }
        if self.needs_custom_font_sync {
            self.sync_custom_font_families(ui.ctx());
            self.needs_custom_font_sync = false;
        }
        if self.cached_palette_rev != pal_rev {
            let p = self.theme.palette().clone();
            self.cached_is_light = palette_is_light(&p);
            self.cached_palette = Arc::new(p);
            self.cached_palette_rev = pal_rev;
            self.sync_grid_theme_overrides();
        }
        self.video.playback_speed = self.settings.playback_speed;

        // Single merged input pass: collect OS drag-and-drop files AND keyboard/clipboard events
        // in one lock acquisition, exiting early on idle frames.
        if let Some(copy_txt) = self.pending_copy_text.take() {
            ui.ctx().copy_text(copy_txt);
        }
        let modal_open_now = self.any_modal_open();
        if self.had_modal_open && !modal_open_now {
            ui.ctx().memory_mut(|m| {
                if let Some(id) = m.focused() {
                    m.surrender_focus(id);
                }
            });
        }
        let handle_hotkeys = !modal_open_now && !egui::Popup::is_any_open(ui.ctx());
        let mut pressed = [(egui::Modifiers::NONE, Key::Space, None::<Key>); 8];
        let mut n_pressed = 0usize;
        let mut saw_copy = false;
        let mut saw_cut = false;
        let mut pasted_text: Option<String> = None;
        let mut has_input_events = false;
        ui.ctx().input(|i| {
            if i.raw.dropped_files.is_empty() && i.events.is_empty() {
                return;
            }
            if handle_hotkeys {
                for f in &i.raw.dropped_files {
                    self.dropped_files.push(f.path().to_path_buf());
                }
            }
            if !handle_hotkeys || i.events.is_empty() {
                return;
            }
            has_input_events = true;
            for ev in &i.events {
                match ev {
                    egui::Event::Key {
                        key,
                        physical_key,
                        pressed: true,
                        modifiers,
                        ..
                    } if n_pressed < pressed.len() => {
                        pressed[n_pressed] = (*modifiers, *key, *physical_key);
                        n_pressed += 1;
                    }
                    egui::Event::Copy => saw_copy = true,
                    egui::Event::Cut => saw_cut = true,
                    egui::Event::Paste(text) => {
                        pasted_text = Some(text.clone());
                    }
                    _ => {}
                }
            }
        });

        if self.dialogs.open.is_none()
            && !self.external_modal_open
            && self.auto_running_macro.is_none()
            && !egui::Popup::is_any_open(ui.ctx())
            && let Some(pos) = ui.input(|i| {
                (i.pointer.button_pressed(egui::PointerButton::Primary)
                    || i.pointer.button_pressed(egui::PointerButton::Secondary))
                .then(|| i.pointer.interact_pos())
                .flatten()
            })
        {
            if self.last_pane_rects.video.is_some_and(|r| r.contains(pos)) {
                self.focused_pane = HotkeyContext::Video;
            } else if self.last_pane_rects.audio.is_some_and(|r| r.contains(pos)) {
                self.focused_pane = HotkeyContext::Audio;
            } else if self
                .last_pane_rects
                .edit_box
                .is_some_and(|r| r.contains(pos))
            {
                self.focused_pane = HotkeyContext::SubtitleEditBox;
            } else if self.last_pane_rects.grid.is_some_and(|r| r.contains(pos)) {
                self.focused_pane = HotkeyContext::SubtitleGrid;
            }
        }
        if self.editbox.text_has_focus {
            self.focused_pane = HotkeyContext::SubtitleEditBox;
        }

        // Drain pre-resolved platform numpad chords (`#61-ui`).
        if !self.pending_numpad_chords.is_empty() {
            let mut drained = std::mem::take(&mut self.pending_numpad_chords);
            if self.dialogs.open == Some(ActiveDialog::Preferences)
                && self.prefs_dialog.hotkey_editor.capturing
            {
                let _ = self
                    .prefs_dialog
                    .hotkey_editor
                    .capture_chord(drained[0], self.catalog.locale());
            } else if self.dialogs.open == Some(ActiveDialog::Hotkeys)
                && self.hotkeys_dialog.capturing
            {
                let _ = self
                    .hotkeys_dialog
                    .capture_chord(drained[0], self.catalog.locale());
            } else if handle_hotkeys && self.settings.audio.medusa_hotkeys {
                let text_focus = self.detect_text_input_focus(ui.ctx());
                let audio_ok = audio_provider.is_some() && self.layout_state.mode.shows_audio();
                let video_ok = self.layout_state.mode.shows_video()
                    || self.layout_state.detached_video.detached;
                for &chord in &drained {
                    if let Some(cmd_id) =
                        self.resolve_chord_command(chord, None, text_focus, audio_ok, video_ok)
                    {
                        let owned = cmd_id.to_owned();
                        if self.would_duplicate_modal_picker_command(&owned) {
                            continue;
                        }
                        self.execute_command(&owned);
                    }
                }
            }
            drained.clear();
            self.pending_numpad_chords = drained;
        }

        // Global hotkey dispatch with Aegisub-like focus routing (only when events arrived).
        let audio_ok_frame = audio_provider.is_some() && self.layout_state.mode.shows_audio();
        let video_ok_frame =
            self.layout_state.mode.shows_video() || self.layout_state.detached_video.detached;
        if has_input_events && (n_pressed > 0 || saw_copy || saw_cut || pasted_text.is_some()) {
            self.dispatch_viewport_input_events(
                ui.ctx(),
                &pressed[..n_pressed],
                saw_copy,
                saw_cut,
                pasted_text,
                audio_ok_frame,
                video_ok_frame,
            );
        }

        // Advance playback tick ONLY if playing (repaint discipline: never continuous when idle!),
        // and keep Audio's cyan `video_marker_ms` line synced whenever the paused frame changes.
        let mut played_tick = false;
        if let Some(ref mut pb) = self.playback
            && pb.is_playing()
        {
            let mut decode_q = [0u32; 4];
            let dec = pb.tick(clock, &mut decode_q);
            self.audio.video_marker_ms = Some(dec.current_time_ms);
            self.last_video_marker_pb_key = Some((dec.current_frame, self.snap_index_epoch));
            ui.ctx().request_repaint();
            played_tick = true;
        }
        if !played_tick {
            self.sync_video_marker_if_frame_changed();
        }

        // Sync active line start/end to video panel AND dialogue timing controller in one lookup
        // (cache per document, non-text revision and line so idle frames and text amends skip scans).
        if let Some(active) = self.doc.active_line() {
            let timing_key = ActiveTimingKey::new(&self.doc, active);
            let need_timing_sync = self.dialogue_timing.active_drag().is_none()
                && self.dialogue_timing_sync_key != Some(timing_key);
            match self.cached_active_timing {
                Some((key, start_ms, end_ms)) if key == timing_key && !need_timing_sync => {
                    self.video.active_line_start_ms = start_ms;
                    self.video.active_line_end_ms = end_ms;
                }
                prev_cached => {
                    if !matches!(prev_cached, Some((key, _, _)) if key == timing_key) {
                        self.active_timing_lookups = self.active_timing_lookups.saturating_add(1);
                    }
                    if let Some(ev) = self
                        .doc
                        .script()
                        .events_section()
                        .and_then(|s| s.get_event(active))
                    {
                        let start_ms = i64::from(ev.start().as_cs()) * 10;
                        let end_ms = i64::from(ev.end().as_cs()) * 10;
                        let same_line_same_times = matches!(
                            prev_cached,
                            Some((prev_key, prev_s, prev_e))
                                if prev_key.same_line(timing_key) && prev_s == start_ms && prev_e == end_ms
                        ) && self
                            .dialogue_timing_sync_key
                            .is_some_and(|key| key.same_line(timing_key));
                        self.video.active_line_start_ms = start_ms;
                        self.video.active_line_end_ms = end_ms;
                        self.cached_active_timing = Some((timing_key, start_ms, end_ms));
                        if need_timing_sync {
                            if !same_line_same_times {
                                self.dialogue_timing.select_line(active, ev);
                            }
                            self.dialogue_timing_sync_key = Some(timing_key);
                        }
                    } else {
                        self.cached_active_timing = None;
                    }
                }
            }
        } else {
            self.cached_active_timing = None;
        }

        // 1. Combined top chrome panel: (2/3)*H menu bar + 1.0*H 29-icon toolbar strip.
        let ppp = ui.ctx().pixels_per_point();
        let mut toolbar_cmd: Option<&'static str> = None;
        let mut pal = Arc::clone(&self.cached_palette);
        let mut pal_rev = self.cached_palette_rev;
        let grid_row_h = self.grid.row_height.max(12.0);
        self.audio.indexing_progress = self.audio_indexing_ratio;
        self.audio.toolbar_height = (grid_row_h * 1.48 * 0.98).clamp(32.0 * 0.98, 40.0 * 0.98);
        self.video.left_toolbar_width = self.grid.row_height;
        self.video.indexing_progress = self.video_indexing_ratio;
        let menu_h = (grid_row_h * (2.0 / 3.0) * 1.05 * 1.05 * 1.05 * 1.05).max(12.0);
        let toolbar_h =
            (grid_row_h * 1.35 * 0.98 * 0.97).clamp(31.0 * 0.98 * 0.97, 40.0 * 0.98 * 0.97);
        let top_h = if self.show_main_toolbar {
            menu_h + toolbar_h + 2.0
        } else {
            menu_h + 1.0
        };
        Panel::top("hlouis_top_chrome")
            .exact_size(top_h)
            .show_separator_line(false)
            .frame(egui::Frame::side_top_panel(ui.style()).inner_margin(egui::Margin::ZERO))
            .show(ui, |ui| {
                let chrome_rect = ui.max_rect();
                ui.spacing_mut().item_spacing.y = 0.0;
                self.show_menu_bar(ui, pal_rev, menu_h, ppp, second_sub.as_deref());
                let cur_rev = self.theme.revision();
                if self.cached_palette_rev != cur_rev {
                    let p = self.theme.palette().clone();
                    self.cached_is_light = palette_is_light(&p);
                    self.cached_palette = Arc::new(p);
                    self.cached_palette_rev = cur_rev;
                    pal = Arc::clone(&self.cached_palette);
                    pal_rev = cur_rev;
                }
                if self.show_main_toolbar {
                    let (div_rect, _) = ui
                        .allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
                    let sep_y = ui_theme::snap_px(div_rect.top(), ppp);
                    let bar_rect = ui.available_rect_before_wrap();
                    let strip_row_rect =
                        Rect::from_min_size(bar_rect.min, Vec2::new(bar_rect.width(), toolbar_h));
                    let snapped_strip = ui_theme::snap_rect_px(strip_row_rect, ppp);
                    self.chrome_shapes_buf.clear();
                    self.chrome_shapes_buf.push(egui::Shape::line_segment(
                        [
                            Pos2::new(div_rect.left(), sep_y),
                            Pos2::new(div_rect.right(), sep_y),
                        ],
                        Stroke::new(1.0, rgba(pal.border)),
                    ));
                    self.chrome_shapes_buf.push(egui::Shape::rect_filled(
                        snapped_strip,
                        egui::CornerRadius::ZERO,
                        rgba(pal.elevated_card_bg),
                    ));
                    ui_theme::push_cyber_elevation_edges_ppp(
                        &mut self.chrome_shapes_buf,
                        snapped_strip,
                        ppp,
                        &pal,
                        2,
                        0.0,
                    );
                    ui.painter().extend(self.chrome_shapes_buf.drain(..));
                    let target_second = second_sub.as_deref().is_some_and(|sec| {
                        sec.mode == second_sub::SecondSubMode::Editable
                            && sec.edit_target == second_sub::EditTarget::Second
                    });
                    let (tb_can_undo, tb_can_redo, tb_has_active) =
                        if target_second && let Some(sec) = second_sub.as_deref() {
                            (
                                sec.doc.can_undo(),
                                sec.doc.can_redo(),
                                sec.doc.active_line().is_some(),
                            )
                        } else {
                            (
                                self.doc.can_undo(),
                                self.doc.can_redo(),
                                self.doc.active_line().is_some(),
                            )
                        };
                    let flags = ToolbarContextFlags {
                        can_save: self.can_save_subtitles(),
                        can_undo: tb_can_undo,
                        can_redo: tb_can_redo,
                        has_video: self.has_loaded_video() || self.playback.is_some(),
                        has_active_line: tb_has_active,
                        has_keyframes: !self.loaded_keyframes.is_empty(),
                        spellcheck_enabled: self.settings.spellcheck.enabled,
                        hide_overrides_mode: self.settings.interface.hide_overrides_mode,
                        target_second,
                    };
                    let paint_light_keycaps =
                        self.theme.spec().base_theme() == theme::BaseTheme::Light;
                    ui.allocate_ui_with_layout(
                        Vec2::new(bar_rect.width(), toolbar_h),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.spacing_mut().item_spacing = Vec2::ZERO;
                            let (cmd, strip_rect) = {
                                let (undo_desc, redo_desc) =
                                    if target_second && let Some(sec) = second_sub.as_deref() {
                                        (sec.doc.undo_description(), sec.doc.redo_description())
                                    } else {
                                        (
                                            self.cross_doc_undo_desc
                                                .or_else(|| self.doc.undo_description()),
                                            self.cross_doc_redo_desc
                                                .or_else(|| self.doc.redo_description()),
                                        )
                                    };
                                self.toolbar_strip.show(
                                    ui,
                                    &self.catalog,
                                    &self.commands,
                                    &pal,
                                    ppp,
                                    self.cached_is_light,
                                    paint_light_keycaps,
                                    toolbar_h,
                                    flags,
                                    undo_desc,
                                    redo_desc,
                                )
                            };
                            toolbar_cmd = cmd;
                            self.paint_toolbar_scene_detect_status(
                                ui,
                                strip_row_rect,
                                strip_rect,
                                &pal,
                                ppp,
                            );
                        },
                    );
                }
                let bot_y = ui_theme::snap_px(chrome_rect.bottom() - 0.5, ppp);
                ui.painter().line_segment(
                    [
                        Pos2::new(chrome_rect.left(), bot_y),
                        Pos2::new(chrome_rect.right(), bot_y),
                    ],
                    Stroke::new(1.0, rgba(pal.border)),
                );
            });
        if let Some(cmd) = toolbar_cmd {
            self.execute_command(cmd);
        }

        // 2. Compact 0.5*H bottom status bar (centered vertically, left-aligned, 0 steady-frame allocs).
        let status_h = (grid_row_h * 0.5).max(10.0);
        Panel::bottom("hlouis_statusbar")
            .exact_size(status_h)
            .show_separator_line(false)
            .frame(egui::Frame::side_top_panel(ui.style()).inner_margin(egui::Margin::ZERO))
            .show(ui, |ui| {
                let bar_rect = ui.max_rect();
                let mut left_max_x = bar_rect.right() - 6.0;
                if self.settings.appearance.show_performance_overlay {
                    let perf_left_x =
                        self.paint_perf_overlay(ui, bar_rect, status_h, &pal, ppp, frame_now_ns);
                    left_max_x = left_max_x.min(perf_left_x - 8.0);
                }
                let has_filter = self.grid.model.line_filter() != ui_grid::LineFilter::All;
                let has_status = !self.status_message.is_empty();
                if (has_filter || has_status) && left_max_x > bar_rect.left() + 8.0 {
                    let fg = rgba(pal.text_secondary);
                    let font_size = (status_h - 1.5).clamp(7.5, 10.5);
                    let mut scratch = std::mem::take(&mut self.cached_bottom_status.scratch);
                    scratch.clear();
                    if let Some(ftxt) = self.filter_status_text() {
                        scratch.push_str(ftxt);
                        if has_status {
                            scratch.push_str("  |  ");
                        }
                    }
                    if has_status {
                        scratch.push_str(&self.status_message);
                    }
                    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
                    for &b in scratch.as_bytes() {
                        h ^= u64::from(b);
                        h = h.wrapping_mul(0x0100_0000_01b3);
                    }
                    h ^= (scratch.len() as u64).rotate_left(32);
                    let epoch = self.cached_bottom_status.epoch.sync(ui.ctx());
                    let key = (h, font_size.to_bits(), ppp.to_bits(), fg, epoch);
                    let rebuild = self.cached_bottom_status.key != Some(key)
                        || self
                            .cached_bottom_status
                            .galley
                            .as_ref()
                            .is_none_or(|g| g.job.text != scratch);
                    if rebuild {
                        let mut font_id = egui::TextStyle::Small.resolve(ui.style());
                        font_id.size = font_size;
                        let g = ui.fonts_mut(|f| f.layout_no_wrap(scratch.clone(), font_id, fg));
                        self.cached_bottom_status.galley = Some(g);
                        self.cached_bottom_status.key = Some(key);
                    }
                    self.cached_bottom_status.scratch = scratch;
                    if let Some(ref g) = self.cached_bottom_status.galley {
                        let gx = bar_rect.left() + 6.0;
                        let gy = bar_rect.center().y - g.size().y * 0.5;
                        let left_clip = Rect::from_min_max(
                            bar_rect.min,
                            Pos2::new(left_max_x.max(gx), bar_rect.bottom()),
                        );
                        ui.painter().with_clip_rect(left_clip).galley(
                            Pos2::new(gx, gy),
                            Arc::clone(g),
                            fg,
                        );
                    }
                }
            });

        // 3. Central Aegisub 3.2.2 workspace layout (computed directly in logical points Ã¢â‚¬â€ zero
        //    double-DPI division at 200% scaling!).
        egui::CentralPanel::default()
            .frame(egui::Frame::central_panel(ui.style()).inner_margin(egui::Margin::same(2)))
            .show(ui, |ui| {
                self.sync_motion_tracker_live_state();
                let avail = ui.available_rect_before_wrap();
                let avail_w = avail.width().max(320.0);
                let avail_h = avail.height().max(240.0);
                // Keep `self.layout_state.top_height_ratio` untouched while temporarily growing
                // top height for Fixed zooms (`50%`, `75%`, `100%`) so switching back to `Fit`
                // restores the user's exact base split ratio cleanly.
                let mut effective_layout = self.layout_state;
                let vid_chrome_w =
                    self.video.left_toolbar_width.clamp(16.0, 36.0) + ui.spacing().item_spacing.x;
                effective_layout.video_chrome_w = vid_chrome_w;
                let eff_aspect = self.video.effective_display_aspect();
                effective_layout.video_aspect = (self.playback.is_some()
                    && self.video_split == VideoSplit::Auto
                    && self.video.zoom_mode == ui_video::ZoomMode::Fit
                    && eff_aspect.is_finite()
                    && eff_aspect > 0.0)
                    .then_some(eff_aspect);
                effective_layout.preferred_video_size = if self.playback.is_some()
                    && self.video_split == VideoSplit::Auto
                    && self.video.zoom_mode == ui_video::ZoomMode::Fixed
                {
                    let (draw_w, draw_h) = self.video.fixed_zoom_draw_size();
                    let extra_bar_h = self.video.extra_subtoolbar_height();
                    let sp = self.layout_state.mins.splitter.max(0.0);
                    let eff_grid_min_h = self.layout_state.mins.grid_h.min(72.0);
                    let right_min_w = if self.layout_state.mode.shows_audio() {
                        self.layout_state.mins.audio_w.min(220.0)
                    } else {
                        180.0
                    };
                    let max_canvas_w = (avail_w - sp - right_min_w - vid_chrome_w).max(120.0);
                    let max_canvas_h = (avail_h
                        - sp
                        - eff_grid_min_h
                        - layout::VIDEO_PANEL_CHROME_H
                        - extra_bar_h)
                        .max(72.0);
                    Some((
                        vid_chrome_w + draw_w.min(max_canvas_w),
                        layout::VIDEO_PANEL_CHROME_H + extra_bar_h + draw_h.min(max_canvas_h),
                    ))
                } else {
                    None
                };
                self.layout_state.video_chrome_w = effective_layout.video_chrome_w;
                self.layout_state.video_aspect = effective_layout.video_aspect;
                self.layout_state.preferred_video_size = effective_layout.preferred_video_size;
                let comp = match self.cached_layout {
                    Some((wb, hb, st, cached))
                        if wb == avail_w.to_bits()
                            && hb == avail_h.to_bits()
                            && st == effective_layout =>
                    {
                        cached
                    }
                    _ => {
                        let computed = effective_layout.compute_logical(avail_w, avail_h);
                        self.default_video_pane_right_x = LayoutState::default()
                            .compute_logical(avail_w, avail_h)
                            .video
                            .map(|v| avail.left() + v.x + v.w);
                        self.cached_layout = Some((
                            avail_w.to_bits(),
                            avail_h.to_bits(),
                            effective_layout,
                            computed,
                        ));
                        computed
                    }
                };
                let (need_w, base_need_h) = self.editbox.min_panel_size();
                if second_sub.is_none() {
                    self.last_second_sub_panel_h = 0.0;
                }
                let sec_panel_h = if second_sub.is_some() {
                    if self.last_second_sub_panel_h > 0.5 {
                        self.last_second_sub_panel_h
                    } else {
                        60.0
                    }
                } else {
                    0.0
                };
                let need_h = if base_need_h > 0.5 {
                    base_need_h + sec_panel_h
                } else if sec_panel_h > 0.5 {
                    164.0 + sec_panel_h
                } else {
                    0.0
                };
                let audio_floor_h = if self.has_loaded_audio() {
                    AUDIO_FLOOR_FOR_EDIT_H
                } else {
                    EMPTY_AUDIO_FLOOR_FOR_EDIT_H
                };
                let comp = grow_edit_box(
                    comp,
                    need_w,
                    need_h,
                    effective_layout.preferred_video_size.is_none(),
                    audio_floor_h,
                );

                let mut rects = LastPaneRects {
                    workspace: avail,
                    ..LastPaneRects::default()
                };

                // Top-left: Video panel (strict clip rect).
                if let Some(v) = comp.video
                    && v.is_visible()
                {
                    let vr = Rect::from_min_size(
                        Pos2::new(avail.left() + v.x, avail.top() + v.y),
                        Vec2::new(v.w, v.h),
                    );
                    rects.video = Some(vr);
                    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(vr));
                    child.set_clip_rect(vr);
                    if let (Some(vs), Some(pb)) = (video_supplier, self.playback.as_mut()) {
                        let (prev_zoom_mode, prev_zoom_tenths) =
                            (self.video.zoom_mode, self.video.zoom_tenths);
                        let other_modal_over_tracker = self.dialogs.open_help.is_some()
                            || self.file_menu.modal.is_some()
                            || self.command_palette_open
                            || self.external_modal_open
                            || self.auto_running_macro.is_some();
                        let allow_video_input = !modal_open_now
                            || (!other_modal_over_tracker
                                && self.dialogs.open == Some(ActiveDialog::MotionTracker)
                                && self.dialogs.motion_tracker.active_tab
                                    == TrackerTab::VideoTrack);
                        let act = child
                            .add_enabled_ui(allow_video_input, |child| {
                                show_video_panel(
                                    child,
                                    &mut self.video,
                                    vs,
                                    pb,
                                    clock,
                                    &pal,
                                    &self.catalog,
                                )
                            })
                            .inner;
                        if (self.video.zoom_mode, self.video.zoom_tenths)
                            != (prev_zoom_mode, prev_zoom_tenths)
                        {
                            self.video_split = VideoSplit::Auto;
                            child.ctx().request_repaint();
                        }
                        self.on_video_panel_action(act, clock);
                        let committed_ms = self
                            .playback
                            .as_mut()
                            .and_then(|pb| pb.commit_scrub(clock).map(|_| pb.current_time_ms()));
                        if let Some(ms) = committed_ms {
                            self.set_video_marker_for_current_frame(ms);
                            child.ctx().request_repaint();
                        }
                    } else {
                        child.centered_and_justified(|ui| {
                            ui.label(
                                self.catalog
                                    .get("video-no-video")
                                    .unwrap_or("No video loaded"),
                            );
                        });
                    }
                }

                let keep_dirty_karaoke = self
                    .karaoke
                    .as_ref()
                    .is_some_and(ui_audio::KaraokeTimingController::is_dirty);
                if (!self.audio.karaoke_mode
                    || self.doc.active_line().is_none()
                    || (!keep_dirty_karaoke
                        && (!self.layout_state.mode.shows_audio()
                            || comp.audio.is_none_or(|a| !a.is_visible()))))
                    && self.karaoke.is_some()
                {
                    self.karaoke = None;
                    self.karaoke_sync_key = None;
                }

                // Top-right: Audio panel (strict clip rect).
                if let Some(a) = comp.audio
                    && a.is_visible()
                {
                    let ar = Rect::from_min_size(
                        Pos2::new(avail.left() + a.x, avail.top() + a.y),
                        Vec2::new(a.w, a.h),
                    );
                    rects.audio = Some(ar);
                    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(ar));
                    child.set_clip_rect(ar);
                    if self.any_modal_open() {
                        child.disable();
                        child.set_opacity(ui.opacity());
                    }
                    if self.audio.karaoke_mode && self.layout_state.mode.shows_audio() {
                        if let Some(active_idx) = self.doc.active_line() {
                            if let Some(ev) = self
                                .doc
                                .script()
                                .events_section()
                                .and_then(|s| s.get_event(active_idx))
                            {
                                let eff_txt = self
                                    .doc
                                    .effective_event_text(active_idx)
                                    .unwrap_or_else(|| ev.text());
                                let key = (
                                    self.doc.instance_id(),
                                    active_idx,
                                    str_fnv_hash(eff_txt),
                                    ev.start().as_cs(),
                                    ev.end().as_cs(),
                                );
                                let dirty_same_line = self.karaoke.as_ref().is_some_and(|k| {
                                    k.is_dirty()
                                        && k.line_index() == active_idx
                                        && (self.karaoke_sync_key.is_none()
                                            || self.karaoke_sync_key == Some(key))
                                });
                                if dirty_same_line {
                                    self.karaoke_sync_key = Some(key);
                                } else if self.karaoke.is_none()
                                    || self.karaoke_sync_key != Some(key)
                                {
                                    self.karaoke = Some(
                                        ui_audio::KaraokeTimingController::from_event_with_text(
                                            active_idx, ev, eff_txt,
                                        ),
                                    );
                                    self.karaoke_sync_key = Some(key);
                                }
                            } else {
                                self.karaoke = None;
                                self.karaoke_sync_key = None;
                            }
                        } else if self.karaoke.is_some() {
                            self.karaoke = None;
                            self.karaoke_sync_key = None;
                        }
                    } else if self.karaoke.is_some() {
                        self.karaoke = None;
                        self.karaoke_sync_key = None;
                    }
                    if let Some(ap) = audio_provider {
                        self.ensure_snap_index();
                        self.dialogue_timing.config.auto_commit = self.audio.auto_commit;
                        self.dialogue_timing.config.lead_in_ms = self.settings.audio.lead_in_ms;
                        self.dialogue_timing.config.lead_out_ms = self.settings.audio.lead_out_ms;
                        self.dialogue_timing.config.snap_to_keyframes =
                            self.audio.auto_snap_keyframes;
                        self.dialogue_timing.config.snap_to_lines = self.audio.snap_to_lines;
                        self.dialogue_timing.config.go_to_next_on_commit = self.audio.auto_next;
                        self.audio.spectrum_cutoff_hz =
                            self.settings.audio.spectrum_cutoff.max(0) as f32;

                        self.sync_video_marker_if_frame_changed();
                        if let Some(pb) = self.playback.as_ref()
                            && let Some(tc) = self.loaded_timecodes.as_ref()
                        {
                            let vkey = (pb.current_frame(), self.snap_index_epoch);
                            if self.last_video_marker_key != Some(vkey) {
                                self.dialogue_timing.set_video_frame(vkey.0, tc);
                                self.last_video_marker_key = Some(vkey);
                            }
                        }

                        self.audio.defer_background_spectrum = modal_open_now;
                        self.last_audio_action = show_audio_panel_with_snap(
                            &mut child,
                            &mut self.audio,
                            ap,
                            &self.audio_markers,
                            Some(&self.snap_index),
                            Some(&mut self.dialogue_timing),
                            self.karaoke.as_mut(),
                            &pal,
                            pal_rev,
                            &self.catalog,
                        );
                        self.dialogue_timing.config.snap_to_keyframes =
                            self.audio.auto_snap_keyframes;
                        self.settings.audio.auto_snap_keyframes = self.audio.auto_snap_keyframes;
                        self.dialogue_timing.config.auto_commit = self.audio.auto_commit;
                        self.settings.audio.auto_commit = self.audio.auto_commit;
                        self.dialogue_timing.config.go_to_next_on_commit = self.audio.auto_next;
                        if self.settings.unknown_bool("audio_auto_next")
                            != Some(self.audio.auto_next)
                        {
                            self.settings
                                .set_unknown_bool("audio_auto_next", self.audio.auto_next);
                        }
                        self.settings.audio.spectrum = self.audio.spectrum_mode;
                        self.settings.audio.spectrum_freq_scale =
                            self.audio.spectrum_freq_scale.as_u8();
                        if !self.hosted_by_app_core {
                            match self.last_audio_action {
                                Some(ui_audio::AudioPanelAction::TransportCommand(cmd)) => {
                                    self.handle_standalone_audio_toolbar(cmd);
                                    self.last_audio_action = None;
                                }
                                Some(ui_audio::AudioPanelAction::OpenEqualizer) => {
                                    self.dialogs.reset_audio_eq_on_open(&self.settings);
                                    self.dialogs.open = Some(ActiveDialog::AudioEqualizer);
                                    self.last_audio_action = None;
                                }
                                Some(ui_audio::AudioPanelAction::GoToSelection) => {
                                    self.execute_command("audio/go_to");
                                    self.last_audio_action = None;
                                }
                                _ => {}
                            }
                        }
                    } else {
                        child.centered_and_justified(|ui| {
                            ui.label(
                                self.catalog
                                    .get("audio-no-audio")
                                    .unwrap_or("No audio loaded"),
                            );
                        });
                    }
                }

                // Middle-right (under audio): Edit Box (strict clip rect).
                if comp.edit_box.is_visible() {
                    let er = Rect::from_min_size(
                        Pos2::new(
                            avail.left() + comp.edit_box.x,
                            avail.top() + comp.edit_box.y,
                        ),
                        Vec2::new(comp.edit_box.w, comp.edit_box.h),
                    );
                    rects.edit_box = Some(er);
                    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(er));
                    child.set_clip_rect(er);
                    // egui keeps a tooltip alive under a stationary pointer even after
                    // Ctrl+I opens a modal. Block the editor, leaving dimming to the backdrop.
                    if self.any_modal_open() {
                        child.disable();
                        child.set_opacity(ui.opacity());
                    }
                    if let Some(ref sec) = second_sub {
                        let main_doc_id = self.doc.instance_id();
                        if self.last_second_sub_main_doc_id != Some(main_doc_id) {
                            self.second_sub_ui.panel_state.clear();
                            self.last_second_sub_main_doc_id = Some(main_doc_id);
                        }
                        let compact_sec = er.height()
                            < (base_need_h.max(140.0) + self.last_second_sub_panel_h.max(48.0));
                        let (panel_act, measured_sec_h) = if compact_sec {
                            let max_sec_h = (er.height() * 0.34).clamp(40.0, 80.0);
                            let mut act = SecondSubPanelAction::None;
                            let mut natural_h = 0.0_f32;
                            egui::ScrollArea::vertical()
                                .id_salt("second_sub_panel_compact_scroll")
                                .min_scrolled_height(0.0)
                                .max_height(max_sec_h)
                                .auto_shrink([false, true])
                                .show(&mut child, |ui| {
                                    let inner_top = ui.cursor().top();
                                    act = show_second_sub_panel_localized(
                                        ui,
                                        self.doc.script(),
                                        self.doc.active_line(),
                                        self.doc.non_text_revision(),
                                        sec,
                                        &mut self.second_sub_ui.panel_state,
                                        &pal,
                                        &self.catalog,
                                    );
                                    natural_h = (ui.cursor().top() - inner_top).max(0.0);
                                });
                            (act, natural_h)
                        } else {
                            let act = show_second_sub_panel_localized(
                                &mut child,
                                self.doc.script(),
                                self.doc.active_line(),
                                self.doc.non_text_revision(),
                                sec,
                                &mut self.second_sub_ui.panel_state,
                                &pal,
                                &self.catalog,
                            );
                            let h = (child.cursor().top() - er.top()).max(0.0);
                            (act, h)
                        };
                        if (measured_sec_h - self.last_second_sub_panel_h).abs() > 0.5 {
                            self.last_second_sub_panel_h = measured_sec_h;
                            child.ctx().request_repaint();
                        }
                        if panel_act != SecondSubPanelAction::None {
                            self.second_sub_ui.pending_panel_action = panel_act;
                        }
                    }
                    let edit_second = second_sub.as_ref().is_some_and(|sec| {
                        sec.mode == second_sub::SecondSubMode::Editable
                            && sec.edit_target == second_sub::EditTarget::Second
                    });
                    if !edit_second {
                        self.editbox.target_row_unmapped = false;
                    }
                    let edit_tc = self
                        .loaded_timecodes
                        .as_ref()
                        .or_else(|| self.playback.as_ref().map(PlaybackController::timecodes));
                    self.editbox.set_target_doc_slot(u8::from(edit_second));
                    if edit_second {
                        self.editbox.use_visible_row_hint = false;
                        self.editbox.next_visible_row_hint = None;
                    } else {
                        self.editbox.use_visible_row_hint = true;
                        self.editbox.next_visible_row_hint = self
                            .doc
                            .active_line()
                            .and_then(|r| self.grid.model.next_visible_row(r));
                    }
                    self.editbox.bar_row_height = self.grid.row_height.max(24.0);
                    let prev_eb_min = self.editbox.min_panel_size();
                    if edit_second {
                        let prev_active_sec = second_sub.as_ref().and_then(|s| s.doc.active_line());
                        if let Some(ref mut sec) = second_sub
                            && show_edit_box(
                                &mut child,
                                &mut sec.doc,
                                &mut self.editbox,
                                edit_tc,
                                &pal,
                                &self.catalog,
                            )
                        {
                            if let Some(dirty_idx) =
                                self.editbox.pending_dirty_time_commit_idx.take()
                                && Some(dirty_idx) != prev_active_sec
                            {
                                sec.update_second_row(dirty_idx);
                            }
                            let sel_len = sec.doc.selection().len();
                            if sel_len > 64 {
                                sec.sync_index();
                            } else {
                                if let Some(prev) = prev_active_sec {
                                    sec.update_second_row(prev);
                                }
                                for idx in 0..sel_len {
                                    let row = sec.doc.selection()[idx];
                                    if Some(row) != prev_active_sec {
                                        sec.update_second_row(row);
                                    }
                                }
                                if prev_active_sec.is_none() && sel_len == 0 {
                                    sec.sync_index();
                                }
                            }
                            self.file_menu.second_sub_dirty = sec.has_unsaved_changes();
                            if let Some((_, cs, ce)) = self.editbox.last_committed_time_edit.take()
                            {
                                let edited_end_only = !cs && ce;
                                if let Some(active_sec) = sec.doc.active_line()
                                    && let Some(ev) = sec
                                        .doc
                                        .script()
                                        .events_section()
                                        .and_then(|s| s.get_event(active_sec))
                                {
                                    let s_ms = i64::from(ev.start().as_cs()) * 10;
                                    let e_ms = (i64::from(ev.end().as_cs()) * 10).max(s_ms);
                                    self.audio.second_sub_range_ms = Some((s_ms, e_ms));
                                    self.scroll_audio_viewport_to_fit_ms(
                                        s_ms,
                                        e_ms,
                                        edited_end_only,
                                    );
                                }
                            }
                            child.ctx().request_repaint();
                        }
                        let adv_only = self.editbox.commit_advance_requested
                            && !self.editbox.commit_create_next_requested;
                        self.editbox.commit_advance_requested = false;
                        if adv_only
                            && let Some(ref mut sec) = second_sub
                            && let Some(next_main) = self
                                .doc
                                .active_line()
                                .and_then(|r| self.grid.model.next_visible_row(r))
                        {
                            self.doc.set_selection(Some(next_main), &[next_main]);
                            self.grid.model.set_selection(Some(next_main), &[next_main]);
                            self.grid.scroll_to_active();
                            self.sync_second_sub_edit_target_for_main(sec);
                            child.ctx().request_repaint();
                        }
                        if self.editbox.commit_create_next_requested {
                            self.editbox.commit_create_next_requested = false;
                            if let Some(ref mut sec) = second_sub {
                                let _ = sec.doc.flush_amend();
                                let main_count = self
                                    .doc
                                    .script()
                                    .events_section()
                                    .map_or(0, ass_core::EventsSection::event_count);
                                let next_main = self
                                    .doc
                                    .active_line()
                                    .and_then(|r| self.grid.model.next_visible_row(r));
                                let count = sec
                                    .doc
                                    .script()
                                    .events_section()
                                    .map_or(0, ass_core::EventsSection::event_count);
                                if next_main.is_none() && (main_count > 0 || count > 0) {
                                    // Already on the last Main Grid row: never append an unmapped
                                    // orphan row to `sec.doc` beyond Main Grid's end (`BUG 5A`).
                                    self.file_menu.second_sub_dirty = sec.has_unsaved_changes();
                                    self.editbox.request_focus = true;
                                    child.ctx().request_repaint();
                                } else {
                                    let existing_for_next = next_main.and_then(|m_row| {
                                        let ev =
                                            self.doc.script().events_section()?.get_event(m_row)?;
                                        sec.best_match_for_main_event(m_row, ev)
                                            .map(|m| m.second_row)
                                    });
                                    if let (Some(m_row), Some(sec_row)) =
                                        (next_main, existing_for_next)
                                    {
                                        self.doc.set_selection(Some(m_row), &[m_row]);
                                        self.grid.model.set_selection(Some(m_row), &[m_row]);
                                        self.grid.scroll_to_active();
                                        sec.doc.set_selection(Some(sec_row), &[sec_row]);
                                        self.file_menu.second_sub_dirty = sec.has_unsaved_changes();
                                        self.editbox.target_row_unmapped = false;
                                        self.editbox.invalidate_cache();
                                        self.editbox.request_focus = true;
                                        child.ctx().request_repaint();
                                    } else {
                                        let main_next_times = next_main.and_then(|m_row| {
                                            let ev = self
                                                .doc
                                                .script()
                                                .events_section()?
                                                .get_event(m_row)?;
                                            Some((ev.start(), ev.end()))
                                        });
                                        let active = sec.doc.active_line().unwrap_or(0);
                                        let inserted = if count == 0 {
                                            let mut ev = edit_ops::build_inserted_event(
                                                sec.doc.script(),
                                                0,
                                                true,
                                                self.settings.timing.default_duration_ms,
                                            );
                                            if let Some((ms, me)) = main_next_times {
                                                ev.set_start(ms);
                                                ev.set_end(me);
                                            }
                                            edit_ops::insert_before(sec.doc.script(), 0, ev)
                                                .map(|cmd| (0usize, cmd))
                                        } else {
                                            let target_idx = active.min(count - 1);
                                            let mut ev = edit_ops::build_inserted_event(
                                                sec.doc.script(),
                                                target_idx,
                                                true,
                                                self.settings.timing.default_duration_ms,
                                            );
                                            if let Some((ms, me)) = main_next_times {
                                                ev.set_start(ms);
                                                ev.set_end(me);
                                            }
                                            edit_ops::insert_after(sec.doc.script(), target_idx, ev)
                                                .map(|cmd| (target_idx + 1, cmd))
                                        };
                                        match inserted {
                                            Ok((new_idx, cmd)) => {
                                                if let Err(err) = sec.commit_edit(
                                                    cmd,
                                                    document::CommitType::ORDER,
                                                    "insert after",
                                                ) {
                                                    self.record_dialog_error(err.to_string());
                                                } else {
                                                    if let Some(m_row) = next_main {
                                                        self.doc
                                                            .set_selection(Some(m_row), &[m_row]);
                                                        self.grid
                                                            .model
                                                            .set_selection(Some(m_row), &[m_row]);
                                                        self.grid.scroll_to_active();
                                                    }
                                                    sec.sync_index();
                                                    sec.doc
                                                        .set_selection(Some(new_idx), &[new_idx]);
                                                    self.file_menu.second_sub_dirty =
                                                        sec.has_unsaved_changes();
                                                    self.editbox.target_row_unmapped = false;
                                                    self.editbox.invalidate_cache();
                                                    self.editbox.request_focus = true;
                                                    child.ctx().request_repaint();
                                                }
                                            }
                                            Err(err) => self.record_dialog_error(err.to_string()),
                                        }
                                    }
                                }
                            }
                        }
                    } else {
                        let prev_active_main = self.doc.active_line();
                        let color_dlg_row = self.editbox.open_color_dialog_line_for(&self.doc, 0);
                        if show_edit_box(
                            &mut child,
                            &mut self.doc,
                            &mut self.editbox,
                            edit_tc,
                            &pal,
                            &self.catalog,
                        ) {
                            let cur_active_main = self.doc.active_line();
                            if self.editbox.last_edit_kind
                                == ui_editbox::EditBoxChangeKind::ActiveTextOnly
                                && cur_active_main == prev_active_main
                                && let Some(prev) = prev_active_main
                            {
                                if let Some(ev) = self
                                    .doc
                                    .script()
                                    .events_section()
                                    .and_then(|s| s.get_event(prev))
                                {
                                    let txt = self
                                        .doc
                                        .effective_event_text(prev)
                                        .unwrap_or_else(|| ev.text());
                                    self.grid.sync_row_text_only(prev, ev, txt);
                                }
                            } else if self.doc.selection().len() > 64 {
                                let _ = self.editbox.pending_dirty_time_commit_idx.take();
                                self.grid.sync_from_script(self.doc.script());
                                self.grid
                                    .model
                                    .set_folds(ass_core::extract_folds(self.doc.script()));
                                self.prune_and_sync_selection_to_visible();
                                if cur_active_main != prev_active_main
                                    || self.editbox.commit_advance_requested
                                {
                                    self.grid.scroll_to_active();
                                }
                            } else {
                                let sync_one = |grid: &mut SubtitleGridState, row: usize| {
                                    if let Some(ev) = self
                                        .doc
                                        .script()
                                        .events_section()
                                        .and_then(|s| s.get_event(row))
                                    {
                                        let txt = self
                                            .doc
                                            .effective_event_text(row)
                                            .unwrap_or_else(|| ev.text());
                                        grid.sync_row_with_text(row, ev, txt);
                                    }
                                };
                                let dirty_idx = self.editbox.pending_dirty_time_commit_idx.take();
                                if let Some(prev) = prev_active_main {
                                    sync_one(&mut self.grid, prev);
                                }
                                let selected = self.doc.selection();
                                if let Some(dirty_row) = dirty_idx
                                    && Some(dirty_row) != prev_active_main
                                    && !selected.contains(&dirty_row)
                                {
                                    sync_one(&mut self.grid, dirty_row);
                                }
                                for &row in selected {
                                    if Some(row) != prev_active_main {
                                        sync_one(&mut self.grid, row);
                                    }
                                }
                                if let Some(old_row) = color_dlg_row
                                    && self
                                        .editbox
                                        .open_color_dialog_line_for(&self.doc, 0)
                                        .is_none()
                                    && Some(old_row) != prev_active_main
                                    && !selected.contains(&old_row)
                                {
                                    sync_one(&mut self.grid, old_row);
                                    let _ = self.grid.update_quick_filter_row(
                                        self.doc.script(),
                                        old_row,
                                        None,
                                    );
                                }
                                if cur_active_main != prev_active_main
                                    || self.editbox.commit_advance_requested
                                {
                                    self.grid
                                        .model
                                        .set_selection(cur_active_main, self.doc.selection());
                                    self.grid.scroll_to_active();
                                }
                            }
                            // One edit can reclassify sibling lines. Sync once per batch, O(1)
                            // while a keystroke leaves all classes unchanged.
                            if let Some(ref mut sec) = second_sub {
                                self.grid.ensure_line_class_fresh(self.doc.script());
                                sec.sync_main_classes_if_changed(
                                    self.grid.model.line_class_rev(),
                                    self.grid.model.line_class_index().classes(),
                                );
                            }
                            if self.grid.filter.is_active() {
                                if let Some((amend_row, amend_txt)) = self.doc.amended_text_line() {
                                    let _ = self.grid.update_quick_filter_row(
                                        self.doc.script(),
                                        amend_row,
                                        Some(amend_txt),
                                    );
                                } else if self.doc.selection().len() <= 1
                                    && let Some(row) = prev_active_main
                                {
                                    let _ = self.grid.update_quick_filter_row(
                                        self.doc.script(),
                                        row,
                                        None,
                                    );
                                } else {
                                    self.grid.apply_quick_filter_with_text_override(
                                        self.doc.script(),
                                        None,
                                    );
                                }
                            }
                            self.sync_diverged_grid_selection_to_doc();
                            if self.editbox.last_committed_time_edit.is_some() {
                                self.sync_after_editbox_timing_change();
                                if !self.hosted_by_app_core {
                                    self.editbox.last_committed_time_edit = None;
                                }
                                child.ctx().request_repaint();
                            }
                            self.editbox.commit_advance_requested = false;
                        }
                        if self.editbox.commit_create_next_requested {
                            self.editbox.commit_create_next_requested = false;
                            self.execute_command("grid/line/next/create");
                            self.editbox.request_focus = true;
                            child.ctx().request_repaint();
                        }
                    }
                    let next_eb_min = self.editbox.min_panel_size();
                    if (next_eb_min.0 - prev_eb_min.0).abs() > 0.5
                        || (next_eb_min.1 - prev_eb_min.1).abs() > 0.5
                    {
                        child.ctx().request_repaint();
                    }
                    if self.editbox.request_paste {
                        self.editbox.request_paste = false;
                        self.pending_commands
                            .push("internal/editbox_paste".to_owned());
                    }
                    if self.editbox.edit_style_requested {
                        self.editbox.edit_style_requested = false;
                        self.flush_editbox_for_target(second_sub.as_deref_mut());
                        let target_name = self.editbox.style_buf.clone();
                        let targets_sec = edit_second && second_sub.is_some();
                        self.second_sub_ui.style_editor_targets_second = targets_sec;
                        let target_script = if targets_sec && let Some(sec) = second_sub.as_deref()
                        {
                            sec.doc.script()
                        } else {
                            self.doc.script()
                        };
                        self.style_editor.load_from_script(
                            target_script,
                            Some(target_name.as_str()),
                            false,
                        );
                        self.needs_style_editor_font_refresh = true;
                        self.dialogs.open = Some(ActiveDialog::StyleEditor);
                    }
                }

                // Bottom: Virtualised Subtitle Grid (strict clip rect).
                if comp.grid.is_visible() {
                    let gr = Rect::from_min_size(
                        Pos2::new(avail.left() + comp.grid.x, avail.top() + comp.grid.y),
                        Vec2::new(comp.grid.w, comp.grid.h),
                    );
                    rects.grid = Some(gr);
                    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(gr));
                    child.set_clip_rect(gr);
                    if self.any_modal_open() {
                        child.disable();
                        child.set_opacity(ui.opacity());
                    }
                    let vid_cs = self.playback.as_ref().and_then(|pb| {
                        u64::try_from(pb.current_time_ms().max(0))
                            .ok()
                            .map(|ms| u32::try_from(ms / 10).unwrap_or(u32::MAX))
                    });
                    self.grid.context_menu_inner_w = self.cached_file_dropdown_inner_w;
                    self.grid.menu_icon_atlas =
                        Some(self.file_menu.ensure_menu_icon_atlas(&child, pal_rev, &pal));
                    self.grid.has_video = self.has_loaded_video() || self.playback.is_some();
                    self.grid.has_audio = self.has_loaded_audio();
                    self.grid.has_clipboard = Some(self.clipboard_preview_lines > 0);
                    let sc_key = (self.catalog.locale(), self.commands.custom_bindings_hash());
                    if self.grid_ctx_shortcuts_key != Some(sc_key) {
                        self.grid_ctx_shortcuts_key = Some(sc_key);
                        let is_vi = sc_key.0 == Locale::Vi;
                        let s = &mut self.grid.ctx_shortcuts;
                        s.duplicate = self
                            .commands
                            .primary_shortcut_label("edit/line/duplicate", is_vi)
                            .unwrap_or_default();
                        s.split_before = self
                            .commands
                            .primary_shortcut_label("edit/line/split/before", is_vi)
                            .unwrap_or_default();
                        s.split_after = self
                            .commands
                            .primary_shortcut_label("edit/line/split/after", is_vi)
                            .unwrap_or_default();
                        s.cut = self
                            .commands
                            .primary_shortcut_label("edit/line/cut", is_vi)
                            .unwrap_or_default();
                        s.copy = self
                            .commands
                            .primary_shortcut_label("edit/line/copy", is_vi)
                            .unwrap_or_default();
                        s.paste = self
                            .commands
                            .primary_shortcut_label("edit/line/paste", is_vi)
                            .unwrap_or_default();
                        s.paste_over = self
                            .commands
                            .primary_shortcut_label("edit/line/paste/over", is_vi)
                            .unwrap_or_default();
                        s.delete = self
                            .commands
                            .primary_shortcut_label("edit/line/delete", is_vi)
                            .unwrap_or_default();
                    }
                    self.grid.is_second_sub = second_sub.as_deref().is_some_and(|sec| {
                        sec.mode == second_sub::SecondSubMode::Editable
                            && sec.edit_target == second_sub::EditTarget::Second
                    });
                    if let Some(act) = show_subtitle_grid_with_second_sub(
                        &mut child,
                        self.doc.script(),
                        &mut self.grid,
                        vid_cs,
                        second_sub.as_deref(),
                        &pal,
                        &self.catalog,
                    ) {
                        match act {
                            GridAction::SelectionChanged { active } => {
                                // Clicking any grid line while video is playing stops playback (Aegisub).
                                if let Some(ref mut pb) = self.playback
                                    && pb.is_playing()
                                {
                                    pb.toggle_play(clock);
                                    if self.last_video_action.is_none() {
                                        self.last_video_action =
                                            Some(ui_video::VideoPanelAction::Stop);
                                    } else {
                                        self.pending_commands.push("audio/stop".to_owned());
                                    }
                                }
                                if let Some(old_row) =
                                    self.editbox.open_color_dialog_line_for(&self.doc, 0)
                                    && self.editbox.rollback_color_dialog_on(&mut self.doc)
                                {
                                    self.refresh_main_grid_row_after_color_rollback(
                                        old_row,
                                        &mut second_sub,
                                    );
                                }
                                if let Some(row) = self.grid.model.single_selected_active() {
                                    self.doc.set_selection(Some(row), &[row]);
                                } else if self.grid.model.selected_count()
                                    == self.grid.model.row_count()
                                    && self.grid.model.row_count() > 0
                                {
                                    self.doc.select_all_rows();
                                } else {
                                    let sel = self.grid.model.selected_indices();
                                    let act_row = active.or_else(|| sel.first().copied());
                                    if !sel.is_empty() {
                                        self.doc.set_selection(act_row, &sel);
                                    } else if let Some(row) = act_row {
                                        self.doc.set_selection(Some(row), &[row]);
                                    } else if self.grid.model.visible_row_count() == 0 {
                                        // A zero-result filter clears the document's selection too.
                                        self.sync_diverged_grid_selection_to_doc();
                                    }
                                }
                                if let Some(ref mut sec) = second_sub {
                                    self.sync_second_sub_edit_target_for_main(sec);
                                }
                            }
                            GridAction::Command(cmd) => self.execute_command(cmd),
                            GridAction::InsertAfterSmart => {
                                self.execute_command("subtitle/insert/after/smart");
                            }
                            GridAction::FoldChanged => {
                                if let Err(err) =
                                    self.doc.sync_folds_to_script(self.grid.model.folds())
                                {
                                    let err_s = err.to_string();
                                    let msg = self.format_catalog(
                                        "err-fold-sync-failed",
                                        &[("error", &err_s)],
                                        || format!("Fold sync failed: {err_s}"),
                                    );
                                    self.record_dialog_error(msg);
                                }
                                if let Some(old_row) =
                                    self.editbox.open_color_dialog_line_for(&self.doc, 0)
                                    && self.editbox.rollback_color_dialog_on(&mut self.doc)
                                {
                                    self.refresh_main_grid_row_after_color_rollback(
                                        old_row,
                                        &mut second_sub,
                                    );
                                }
                                let sel = self.grid.model.selected_indices();
                                let act_row = self
                                    .grid
                                    .model
                                    .active_row()
                                    .or_else(|| sel.first().copied());
                                if !sel.is_empty() {
                                    self.doc.set_selection(act_row, &sel);
                                } else if let Some(row) = act_row {
                                    self.doc.set_selection(Some(row), &[row]);
                                }
                            }
                        }
                    }
                    if self.grid.col_visibility_changed_by_user {
                        self.grid.col_visibility_changed_by_user = false;
                        self.settings.interface.show_col_layer = self.grid.model.columns.layer;
                        self.settings.interface.show_col_actor = self.grid.model.columns.actor;
                        self.settings.interface.show_col_effect = self.grid.model.columns.effect;
                        self.settings.interface.show_col_cps = self.grid.model.columns.cps;
                        self.settings.interface.show_col_margins = self.grid.model.columns.margin_l
                            || self.grid.model.columns.margin_r
                            || self.grid.model.columns.margin_v;
                        self.settings.set_unknown_bool(
                            "grid_show_col_margin_l",
                            self.grid.model.columns.margin_l,
                        );
                        self.settings.set_unknown_bool(
                            "grid_show_col_margin_r",
                            self.grid.model.columns.margin_r,
                        );
                        self.settings.set_unknown_bool(
                            "grid_show_col_margin_v",
                            self.grid.model.columns.margin_v,
                        );
                        self.settings
                            .set_unknown_bool("grid_show_col_style", self.grid.model.columns.style);
                        self.settings.set_unknown_bool(
                            "grid_show_col_second",
                            self.grid.model.columns.second,
                        );
                        self.pending_commands
                            .push("app/grid_cols_changed".to_owned());
                    }
                }

                // Clear 1.0 px perimeter frames + 6.0 px tactile sash splitters batched into one extend.
                self.chrome_shapes_buf.clear();
                push_panel_perimeter_frames(&mut self.chrome_shapes_buf, &rects, &pal, ppp);

                // Interactive draggable 6.0 px tactile sash splitters (channel + edge hairlines +
                // centered pill grip highlighting on hover/drag).
                let mh_rect = Rect::from_min_size(
                    Pos2::new(
                        avail.left() + comp.main_h_splitter.x,
                        avail.top() + comp.main_h_splitter.y,
                    ),
                    Vec2::new(comp.main_h_splitter.w, comp.main_h_splitter.h),
                );
                let mh_resp =
                    ui.interact(mh_rect, ui.scope_id().with("split_main_h"), Sense::drag());
                let mh_active = mh_resp.hovered() || mh_resp.dragged();
                push_tactile_sash_splitter(
                    &mut self.chrome_shapes_buf,
                    mh_rect,
                    true,
                    mh_active,
                    &pal,
                    ppp,
                );
                if mh_active {
                    ui.ctx().set_cursor_icon(CursorIcon::ResizeVertical);
                }
                if mh_resp.dragged() {
                    if self.video_split == VideoSplit::Auto {
                        self.layout_state.top_height_ratio =
                            (comp.main_h_splitter.y / avail.height().max(1.0)).clamp(0.25, 0.80);
                        if let Some(tv) = comp.top_v_splitter {
                            self.layout_state.video_width_ratio =
                                (tv.x / avail.width().max(1.0)).clamp(0.25, 0.75);
                        }
                        self.video_split = VideoSplit::Manual;
                    }
                    let dy = mh_resp.drag_delta().y / avail.height().max(1.0);
                    self.layout_state.top_height_ratio =
                        (self.layout_state.top_height_ratio + dy).clamp(0.25, 0.80);
                }

                if let Some(tv) = comp.top_v_splitter {
                    let tv_rect = Rect::from_min_size(
                        Pos2::new(avail.left() + tv.x, avail.top() + tv.y),
                        Vec2::new(tv.w, tv.h),
                    );
                    let tv_resp =
                        ui.interact(tv_rect, ui.scope_id().with("split_top_v"), Sense::drag());
                    let tv_active = tv_resp.hovered() || tv_resp.dragged();
                    push_tactile_sash_splitter(
                        &mut self.chrome_shapes_buf,
                        tv_rect,
                        false,
                        tv_active,
                        &pal,
                        ppp,
                    );
                    if tv_active {
                        ui.ctx().set_cursor_icon(CursorIcon::ResizeHorizontal);
                    }
                    if tv_resp.dragged() {
                        if self.video_split == VideoSplit::Auto {
                            self.layout_state.top_height_ratio = (comp.main_h_splitter.y
                                / avail.height().max(1.0))
                            .clamp(0.25, 0.80);
                            self.layout_state.video_width_ratio =
                                (tv.x / avail.width().max(1.0)).clamp(0.25, 0.75);
                            self.video_split = VideoSplit::Manual;
                        }
                        let dx = tv_resp.drag_delta().x / avail.width().max(1.0);
                        self.layout_state.video_width_ratio =
                            (self.layout_state.video_width_ratio + dx).clamp(0.25, 0.75);
                    }
                }

                if let Some(ae) = comp.audio_edit_splitter {
                    let ae_rect = Rect::from_min_size(
                        Pos2::new(avail.left() + ae.x, avail.top() + ae.y),
                        Vec2::new(ae.w, ae.h),
                    );
                    let ae_resp =
                        ui.interact(ae_rect, ui.scope_id().with("split_ae_h"), Sense::drag());
                    let ae_active = ae_resp.hovered() || ae_resp.dragged();
                    push_tactile_sash_splitter(
                        &mut self.chrome_shapes_buf,
                        ae_rect,
                        true,
                        ae_active,
                        &pal,
                        ppp,
                    );
                    if ae_active {
                        ui.ctx().set_cursor_icon(CursorIcon::ResizeVertical);
                    }
                    if ae_resp.dragged() {
                        let top_h = comp.main_h_splitter.y.max(1.0);
                        let dy = ae_resp.drag_delta().y / top_h;
                        self.layout_state.audio_height_ratio =
                            (self.layout_state.audio_height_ratio + dy).clamp(0.25, 0.75);
                    }
                }
                if !self.chrome_shapes_buf.is_empty() {
                    ui.painter().extend(self.chrome_shapes_buf.drain(..));
                }

                self.last_pane_rects = rects;
            });

        // 3b. Detached video OS window (multi-viewport) with in-canvas fallback for headless/kittest.
        if self.layout_state.detached_video.detached {
            let dv = self.layout_state.detached_video;
            let modal_blocking = self.any_modal_open();
            let other_modal_over_tracker = self.dialogs.open_help.is_some()
                || self.file_menu.modal.is_some()
                || self.command_palette_open
                || self.external_modal_open
                || self.auto_running_macro.is_some();
            let allow_detached_video_input = !modal_blocking
                || (!other_modal_over_tracker
                    && self.dialogs.open == Some(ActiveDialog::MotionTracker)
                    && self.dialogs.motion_tracker.active_tab == TrackerTab::VideoTrack);
            let win_size = Vec2::new(dv.w.max(240.0), dv.h.max(180.0));
            if ui.ctx().embed_viewports() {
                let clamped_pos = clamp_window_pos(
                    ui_theme::modal::client_rect(ui.ctx()),
                    Pos2::new(dv.x, dv.y),
                    win_size,
                );
                let mut detached_open = true;
                let frame = egui::Frame::window(ui.style())
                    .fill(rgba(pal.dialog_bg))
                    .stroke(Stroke::new(1.0, rgba(pal.border)));
                egui::Window::new(self.catalog.get("video-detached-title").unwrap_or("Video"))
                    .id(ui.make_persistent_id("hlouis_detached_video_win"))
                    .open(&mut detached_open)
                    .frame(frame)
                    .default_pos(clamped_pos)
                    .default_size(Vec2::new(dv.w.min(640.0), dv.h.min(380.0)))
                    .resizable(true)
                    .show(ui.ctx(), |ui| {
                        ui.add_enabled_ui(allow_detached_video_input, |ui| {
                            if let (Some(vs), Some(pb)) = (video_supplier, self.playback.as_mut()) {
                                let (prev_zoom_mode, prev_zoom_tenths) =
                                    (self.video.zoom_mode, self.video.zoom_tenths);
                                let act = show_video_panel(
                                    ui,
                                    &mut self.video,
                                    vs,
                                    pb,
                                    clock,
                                    &pal,
                                    &self.catalog,
                                );
                                if (self.video.zoom_mode, self.video.zoom_tenths)
                                    != (prev_zoom_mode, prev_zoom_tenths)
                                {
                                    self.video_split = VideoSplit::Auto;
                                    ui.ctx().request_repaint();
                                }
                                self.on_video_panel_action(act, clock);
                                let committed_ms = self.playback.as_mut().and_then(|pb| {
                                    pb.commit_scrub(clock).map(|_| pb.current_time_ms())
                                });
                                if let Some(ms) = committed_ms {
                                    self.set_video_marker_for_current_frame(ms);
                                    ui.ctx().request_repaint();
                                }
                            } else {
                                ui.centered_and_justified(|ui| {
                                    ui.label(
                                        self.catalog
                                            .get("video-no-video")
                                            .unwrap_or("No video loaded"),
                                    );
                                });
                            }
                        });
                    });
                if !detached_open && !modal_blocking {
                    self.layout_state.detached_video.detached = false;
                    self.settings.video.detached_video = false;
                    self.detached_pos_applied = false;
                    self.last_detached_theme_dark = None;
                    self.last_detached_title_locale = None;
                }
            } else {
                // Multi-monitor OS viewports legitimately live at negative or beyond-main-window
                // desktop coordinates; only guard against NaN / Windows -32000 minimized sentinels.
                let os_pos = Pos2::new(
                    if dv.x.is_finite() && dv.x > -30_000.0 && dv.x < 32_768.0 {
                        dv.x
                    } else {
                        60.0
                    },
                    if dv.y.is_finite() && dv.y > -30_000.0 && dv.y < 32_768.0 {
                        dv.y
                    } else {
                        60.0
                    },
                );
                let is_dark = !self.cached_is_light;
                let vp_theme = if is_dark {
                    egui::SystemTheme::Dark
                } else {
                    egui::SystemTheme::Light
                };
                let vp_id = egui::ViewportId::from_hash_of("hlouis_detached_video_viewport");
                let native_placement = cfg!(windows) && self.hosted_by_app_core;
                let cur_locale = self.catalog.locale();
                let detached_title = self.catalog.get("video-detached-title").unwrap_or("Video");
                let prev_detached_title_locale = self.last_detached_title_locale;
                let mut builder = egui::ViewportBuilder::default()
                    .with_title(detached_title)
                    .with_icon(detached_video_logo_icon())
                    .with_min_inner_size([240.0, 180.0])
                    .with_drag_and_drop(true);
                if !native_placement {
                    builder = builder.with_inner_size(win_size);
                    if !self.detached_pos_applied {
                        builder = builder.with_position(os_pos);
                    }
                }
                let mut reattach = false;
                let mut new_rect: Option<(f32, f32, f32, f32)> = None;
                let mut scrub_committed = false;
                let mut vp_pressed = [(egui::Modifiers::NONE, Key::Space, None::<Key>); 8];
                let mut vp_n_pressed = 0usize;
                let mut vp_saw_copy = false;
                let mut vp_saw_cut = false;
                let mut vp_pasted_text: Option<String> = None;
                let mut vp_focused_video = false;
                let handle_detached_hotkeys =
                    !modal_blocking && !egui::Popup::is_any_open(ui.ctx());
                let prev_detached_dark = self.last_detached_theme_dark;
                let prev_pos_applied = self.detached_pos_applied;
                ui.ctx()
                    .show_viewport_immediate(vp_id, builder, |vp_ui, _class| {
                        if prev_detached_dark != Some(is_dark) {
                            vp_ui.ctx().send_viewport_cmd_to(
                                vp_id,
                                egui::ViewportCommand::SetTheme(vp_theme),
                            );
                        }
                        if !native_placement && !prev_pos_applied {
                            vp_ui.ctx().send_viewport_cmd_to(
                                vp_id,
                                egui::ViewportCommand::OuterPosition(os_pos),
                            );
                            vp_ui.ctx().send_viewport_cmd_to(
                                vp_id,
                                egui::ViewportCommand::InnerSize(win_size),
                            );
                        }
                        let mut cancel_vp_close = false;
                        let scale = if native_placement {
                            vp_ui.ctx().pixels_per_point()
                        } else {
                            1.0
                        };
                        vp_ui.ctx().input(|i| {
                            let vp = i.viewport();
                            if vp.close_requested() {
                                if modal_blocking {
                                    cancel_vp_close = true;
                                } else {
                                    reattach = true;
                                }
                            }
                            if handle_detached_hotkeys {
                                for f in &i.raw.dropped_files {
                                    self.dropped_files.push(f.path().to_path_buf());
                                }
                                if i.pointer.button_pressed(egui::PointerButton::Primary)
                                    || i.pointer.button_pressed(egui::PointerButton::Secondary)
                                {
                                    vp_focused_video = true;
                                }
                                for ev in &i.events {
                                    match ev {
                                        egui::Event::Key {
                                            key,
                                            physical_key,
                                            pressed: true,
                                            modifiers,
                                            ..
                                        } if vp_n_pressed < vp_pressed.len() => {
                                            vp_pressed[vp_n_pressed] =
                                                (*modifiers, *key, *physical_key);
                                            vp_n_pressed += 1;
                                            vp_focused_video = true;
                                        }
                                        egui::Event::Copy => {
                                            vp_saw_copy = true;
                                            vp_focused_video = true;
                                        }
                                        egui::Event::Cut => {
                                            vp_saw_cut = true;
                                            vp_focused_video = true;
                                        }
                                        egui::Event::Paste(text) => {
                                            vp_pasted_text = Some(text.clone());
                                            vp_focused_video = true;
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            if (!native_placement || prev_pos_applied)
                                && vp.minimized != Some(true)
                                && vp.maximized != Some(true)
                                && let Some(outer) = vp.outer_rect
                                && let Some(inner) = vp.inner_rect
                                && outer.min.x.is_finite()
                                && outer.min.y.is_finite()
                                && outer.min.x > -30_000.0
                                && outer.min.y > -30_000.0
                                && inner.width().is_finite()
                                && inner.height().is_finite()
                            {
                                new_rect = Some((
                                    outer.min.x * scale,
                                    outer.min.y * scale,
                                    inner.width().max(240.0) * scale,
                                    inner.height().max(180.0) * scale,
                                ));
                            }
                        });
                        if cancel_vp_close {
                            vp_ui
                                .ctx()
                                .send_viewport_cmd_to(vp_id, egui::ViewportCommand::CancelClose);
                        }
                        egui::CentralPanel::default().show(vp_ui, |ui| {
                            ui.add_enabled_ui(allow_detached_video_input, |ui| {
                                if let (Some(vs), Some(pb)) =
                                    (video_supplier, self.playback.as_mut())
                                {
                                    let (prev_zoom_mode, prev_zoom_tenths) =
                                        (self.video.zoom_mode, self.video.zoom_tenths);
                                    let act = show_video_panel(
                                        ui,
                                        &mut self.video,
                                        vs,
                                        pb,
                                        clock,
                                        &pal,
                                        &self.catalog,
                                    );
                                    if (self.video.zoom_mode, self.video.zoom_tenths)
                                        != (prev_zoom_mode, prev_zoom_tenths)
                                    {
                                        self.video_split = VideoSplit::Auto;
                                        ui.ctx().request_repaint();
                                    }
                                    self.on_video_panel_action(act, clock);
                                    let committed_ms = self.playback.as_mut().and_then(|pb| {
                                        pb.commit_scrub(clock).map(|_| pb.current_time_ms())
                                    });
                                    if let Some(ms) = committed_ms {
                                        self.set_video_marker_for_current_frame(ms);
                                        scrub_committed = true;
                                    }
                                } else {
                                    ui.centered_and_justified(|ui| {
                                        ui.label(
                                            self.catalog
                                                .get("video-no-video")
                                                .unwrap_or("No video loaded"),
                                        );
                                    });
                                }
                            });
                        });
                    });
                if !native_placement {
                    self.detached_pos_applied = true;
                }
                if prev_detached_title_locale != Some(cur_locale) {
                    ui.ctx().send_viewport_cmd_to(
                        vp_id,
                        egui::ViewportCommand::Title(detached_title.to_owned()),
                    );
                }
                self.last_detached_theme_dark = Some(is_dark);
                self.last_detached_title_locale = Some(cur_locale);
                if vp_focused_video {
                    self.focused_pane = HotkeyContext::Video;
                }
                if handle_detached_hotkeys
                    && (vp_n_pressed > 0 || vp_saw_copy || vp_saw_cut || vp_pasted_text.is_some())
                {
                    self.dispatch_viewport_input_events(
                        ui.ctx(),
                        &vp_pressed[..vp_n_pressed],
                        vp_saw_copy,
                        vp_saw_cut,
                        vp_pasted_text,
                        audio_ok_frame,
                        true,
                    );
                }
                if scrub_committed {
                    ui.ctx().request_repaint();
                }
                if let Some((x, y, w, h)) = new_rect {
                    self.layout_state.detached_video.x = x;
                    self.layout_state.detached_video.y = y;
                    self.layout_state.detached_video.w = w;
                    self.layout_state.detached_video.h = h;
                    self.settings.video.detached_video_x = x.round() as i32;
                    self.settings.video.detached_video_y = y.round() as i32;
                    #[allow(clippy::cast_sign_loss)]
                    {
                        self.settings.video.detached_video_w = w.round().max(240.0) as u32;
                        self.settings.video.detached_video_h = h.round().max(180.0) as u32;
                    }
                }
                if reattach {
                    self.layout_state.detached_video.detached = false;
                    self.settings.video.detached_video = false;
                    self.detached_pos_applied = false;
                    self.last_detached_theme_dark = None;
                    self.last_detached_title_locale = None;
                }
            }
        } else {
            self.detached_pos_applied = false;
            self.last_detached_theme_dark = None;
            self.last_detached_title_locale = None;
        }

        self.maybe_open_attachment_prompt();
        // 4. Active modal dialog window (localized title, centered, opaque foreground frame).
        if let Some(active_dlg) = self.dialogs.open {
            let help_was_open = self.dialogs.open_help.is_some();
            let mut export_runners_slot = Some(export_runners);
            let mut help_overlay_handled = false;
            let popup_was_open = egui::Popup::is_any_open(ui.ctx());
            let was_capturing_hotkey = (active_dlg == ActiveDialog::Preferences
                && self.prefs_dialog.hotkey_editor.capturing)
                || (active_dlg == ActiveDialog::Hotkeys && self.hotkeys_dialog.capturing);
            let title = if active_dlg == ActiveDialog::AutomationLuaDialog
                && !self.dialogs.lua_dialog.spec.title.is_empty()
            {
                self.dialogs.lua_dialog.spec.title.clone()
            } else if active_dlg == ActiveDialog::SortLines && !self.sort_targets_second {
                self.catalog
                    .get("dlg-sort-title-main")
                    .unwrap_or("Arrange Lines")
                    .to_owned()
            } else {
                active_dlg.title(&self.catalog)
            };
            let close_label = self
                .catalog
                .get("dlg-close-window")
                .unwrap_or("Close window")
                .to_owned();
            let def_size = active_dlg.default_size();
            let mut dialog_action: Option<DialogAction> = None;
            let mut prefs_action = PrefsDialogAction::None;
            let mut hotkeys_action = HotkeysDialogAction::None;
            let mut mkv_action = MkvImportAction::None;
            let mut style_mgr_action = StyleManagerUiAction::None;
            let mut style_ed_action = StyleEditorAction::None;
            let mut att_action = AttachmentsAction::None;
            let mut attachment_answer = None;
            let mut fonts_action = FontsCheckAction::None;
            let mut enc_action = ChooseEncodingAction::None;
            let mut paste_over_action = PasteOverAction::None;
            let mut sort_action = SortDialogAction::None;
            let mut video_details_close = false;
            let mut dummy_video_action = DummyVideoAction::None;
            let mut ycbcr_action = MismatchPromptAction::None;
            let mut export_action = ExportDialogAction::None;
            let mut open_autosave_action = recovery::OpenAutosaveAction::None;

            if active_dlg == ActiveDialog::HlouisCleanWhitespace {
                self.refresh_hlouis_clean_preview_if_needed();
            }
            let min_size = match active_dlg {
                ActiveDialog::Preferences => ui_preferences::PREFERENCES_MIN_SIZE,
                ActiveDialog::Hotkeys => egui::Vec2::new(720.0, 500.0),
                ActiveDialog::StyleEditor => egui::Vec2::new(600.0, 360.0),
                ActiveDialog::MkvImport => egui::Vec2::new(480.0, 300.0),
                _ => egui::Vec2::ZERO,
            };
            let (_, closed_x) = ui_theme::show_modal_dialog_window_with_min(
                ui.ctx(),
                ui.make_persistent_id(("hlouis_dialog_win", active_dlg)),
                &title,
                &close_label,
                def_size,
                min_size,
                active_dlg.is_resizable(),
                &pal,
                |ui| {
                    ui.add_enabled_ui(!self.external_modal_open && !help_was_open, |ui| {
                        match active_dlg {
                            ActiveDialog::Preferences => {
                                let now_min = self.effective_now_minutes();
                                self.prefs_dialog.system_is_dark = Some(self.system_is_dark);
                                self.prefs_dialog.now_minutes = Some(now_min);
                                prefs_action = show_preferences_dialog(
                                    ui,
                                    &mut self.prefs_dialog,
                                    &mut self.settings,
                                    &mut self.theme,
                                    &mut self.commands,
                                    &self.catalog,
                                );
                            }
                            ActiveDialog::Hotkeys => {
                                hotkeys_action = show_hotkeys_dialog(
                                    ui,
                                    &mut self.hotkeys_dialog,
                                    &mut self.commands,
                                    &self.catalog,
                                );
                            }
                            ActiveDialog::MkvImport => {
                                mkv_action =
                                    show_mkv_import_dialog(ui, &mut self.mkv_dialog, &self.catalog);
                            }
                            ActiveDialog::StyleManager => {
                                let targets_sec = self.style_manager.second_sub_available
                                    && self.style_manager.target_second_sub;
                                let style_doc =
                                    if targets_sec && let Some(sec) = second_sub.as_deref() {
                                        &sec.doc
                                    } else {
                                        &self.doc
                                    };
                                self.style_manager.bind_script_document(
                                    style_doc.instance_id(),
                                    style_doc.revision(),
                                );
                                self.style_manager.host_handles_import_browse =
                                    self.hosted_by_app_core && !self.headless_no_rfd;
                                self.style_manager.headless_import_fallback = self.headless_no_rfd;
                                style_mgr_action = show_styles_manager(
                                    ui,
                                    &mut self.style_manager,
                                    style_doc.script(),
                                    &self.catalog,
                                );
                            }
                            ActiveDialog::StyleEditor => {
                                if self.needs_style_editor_font_refresh {
                                    self.needs_style_editor_font_refresh = false;
                                    if let Some(fresh) = font_provider
                                        .and_then(FontAvailability::refresh_available_fonts)
                                    {
                                        self.available_fonts = fresh;
                                    }
                                }
                                let ed_script = if self.second_sub_ui.style_editor_targets_second
                                    && self.second_sub_ui.open
                                {
                                    second_sub
                                        .as_deref()
                                        .map_or_else(|| self.doc.script(), |s| s.doc.script())
                                } else {
                                    self.doc.script()
                                };
                                style_ed_action = show_style_editor(
                                    ui,
                                    &mut self.style_editor,
                                    ed_script,
                                    &self.available_fonts,
                                    style_preview,
                                    &pal,
                                    &self.catalog,
                                );
                            }
                            ActiveDialog::AttachmentConflicts => {
                                attachment_answer = attachment_conflicts::show_attachment_prompt(
                                    ui,
                                    self.pending_attachment_batch.as_ref(),
                                    &self.catalog,
                                );
                            }
                            ActiveDialog::Attachments => {
                                att_action = show_attachments_manager(
                                    ui,
                                    &mut self.attachments_dialog,
                                    self.doc.script(),
                                    &self.catalog,
                                );
                            }
                            ActiveDialog::FontsCheck => {
                                fonts_action = show_fonts_check(
                                    ui,
                                    &mut self.fonts_check,
                                    self.doc.script(),
                                    font_provider,
                                    &self.catalog,
                                );
                            }
                            ActiveDialog::ChooseEncoding => {
                                enc_action = show_choose_encoding(
                                    ui,
                                    &mut self.choose_encoding,
                                    &self.catalog,
                                );
                            }
                            ActiveDialog::PasteOver => {
                                paste_over_action = show_paste_over(
                                    ui,
                                    &mut self.paste_over,
                                    self.clipboard_preview_lines,
                                    self.doc.selection().len(),
                                    &self.catalog,
                                );
                            }
                            ActiveDialog::SortLines => {
                                let sort_sel_count = if self.sort_targets_second {
                                    second_sub.as_deref().map_or(0, |s| s.doc.selection().len())
                                } else {
                                    self.doc.selection().len()
                                };
                                sort_action = show_sort_dialog(
                                    ui,
                                    &mut self.sort_dialog,
                                    sort_sel_count,
                                    &self.catalog,
                                );
                            }
                            ActiveDialog::VideoDetails => {
                                video_details_close =
                                    show_video_details(ui, &self.video_details, &self.catalog);
                                if !video_details_close
                                    && ui.is_enabled()
                                    && ui.input_mut(|i| {
                                        i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)
                                    })
                                {
                                    video_details_close = true;
                                }
                            }
                            ActiveDialog::DummyVideo => {
                                dummy_video_action = show_dummy_video_dialog(
                                    ui,
                                    &mut self.dummy_video_dialog,
                                    &self.catalog,
                                );
                            }
                            ActiveDialog::MismatchPrompt => {
                                ycbcr_action =
                                    show_mismatch_prompt(ui, &self.ycbcr_mismatch, &self.catalog);
                            }
                            ActiveDialog::Export => {
                                let export_timecodes =
                                    self.loaded_timecodes.as_ref().or_else(|| {
                                        self.playback.as_ref().map(PlaybackController::timecodes)
                                    });
                                export_action = show_export_dialog_with_runners(
                                    ui,
                                    &mut self.export_dialog,
                                    self.doc.script(),
                                    export_timecodes,
                                    &self.catalog,
                                    export_runners_slot.take().unwrap_or_default(),
                                );
                            }
                            ActiveDialog::UnsavedChangesPrompt => {
                                dialog_action = self.show_unsaved_prompt_in_shell(ui);
                            }
                            ActiveDialog::OpenAutosave => {
                                open_autosave_action = self.show_open_autosave_in_shell(ui);
                            }
                            ActiveDialog::LogWindow => {
                                if let Some(LogWindowAction::ExportProblemReport(report)) =
                                    show_log_window(
                                        ui,
                                        &mut self.log_window_state,
                                        &self.ring_log,
                                        &self.settings,
                                        Self::APP_VERSION_LABEL,
                                        &self.catalog,
                                    )
                                {
                                    self.pending_problem_report_export = Some(report);
                                    self.pending_commands
                                        .push("app/export_problem_report".to_owned());
                                }
                                ui.add_space(6.0);
                                let close_lbl = self.catalog.get("btn-close").unwrap_or("Close");
                                if ui_theme::dialog_footer_buttons(ui, [(close_lbl, true, true)])[0]
                                {
                                    dialog_action = Some(DialogAction::Close);
                                }
                            }
                            _ => {
                                help_overlay_handled = true;
                                dialog_action = show_active_dialog_with_timecodes(
                                    ui,
                                    &mut self.dialogs,
                                    &mut self.settings,
                                    &self.commands,
                                    None,
                                    &pal,
                                    &self.catalog,
                                    self.loaded_timecodes.as_ref().or_else(|| {
                                        self.playback.as_ref().map(PlaybackController::timecodes)
                                    }),
                                );
                            }
                        }
                    });
                },
            );

            if active_dlg == ActiveDialog::HlouisCleanWhitespace
                && !closed_x
                && dialog_action.is_none()
                && self.refresh_hlouis_clean_preview_if_needed()
            {
                ui.ctx().request_repaint();
            }
            if closed_x
                && !self.external_modal_open
                && !help_was_open
                && active_dlg == ActiveDialog::AttachmentConflicts
            {
                self.finish_attachment_prompt(attachment_conflicts::AttachmentAnswer::Cancel);
            } else if closed_x && !self.external_modal_open && !help_was_open {
                match active_dlg {
                    ActiveDialog::UnsavedChangesPrompt => {
                        self.file_menu.pending_unsaved_action = None;
                    }
                    ActiveDialog::LossyEncodingPrompt => {
                        self.pending_commands
                            .push("dialog/lossy_encoding/cancel".to_owned());
                    }
                    ActiveDialog::AutomationLuaDialog => {
                        self.pending_automation_lua_submit = None;
                        self.pending_commands
                            .push("dialog/automation_lua/cancel".to_owned());
                    }
                    ActiveDialog::Preferences => {
                        self.rollback_preferences_session();
                        self.sync_custom_font_families(ui.ctx());
                    }
                    ActiveDialog::Hotkeys => {
                        let _ = self.hotkeys_dialog.cancel_session(&mut self.commands);
                    }
                    ActiveDialog::SortLines => {
                        self.sort_targets_second = false;
                    }
                    ActiveDialog::FontsCheck => {
                        if self.fonts_check.running {
                            self.fonts_check.cancel_requested = true;
                            self.pending_commands
                                .push("file/fonts_collector/cancel".to_owned());
                        }
                    }
                    ActiveDialog::MkvImport => {
                        self.mkv_dialog
                            .cancel_flag
                            .store(true, std::sync::atomic::Ordering::Relaxed);
                        self.mkv_dialog.in_progress = false;
                        self.pending_commands.push("mkv/cancel_reading".to_owned());
                    }
                    ActiveDialog::MotionTracker => {
                        if self.dialogs.motion_tracker.tracking_active {
                            self.dialogs.motion_tracker.tracking_active = false;
                            dialog_action = Some(DialogAction::CancelSignTracker);
                        }
                    }
                    ActiveDialog::ChooseAudioTrack => {
                        dialog_action = Some(DialogAction::CancelAudioTrack);
                    }
                    _ => {}
                }
                if active_dlg == ActiveDialog::StyleEditor && self.style_editor.return_to_manager {
                    self.dialogs.open = Some(ActiveDialog::StyleManager);
                } else {
                    self.cleanup_active_dialog_on_close_with_ctx(Some(ui.ctx()));
                    self.dialogs.open = None;
                }
            }
            match prefs_action {
                PrefsDialogAction::Apply => {
                    self.sync_runtime_from_prefs();
                    self.sync_custom_font_families(ui.ctx());
                    self.pending_commands.push("app/prefs/applied".to_owned());
                }
                PrefsDialogAction::ApplyAndClose => {
                    self.sync_runtime_from_prefs();
                    self.sync_custom_font_families(ui.ctx());
                    self.pending_commands.push("app/prefs/applied".to_owned());
                    self.dialogs.open = None;
                }
                PrefsDialogAction::Cancel => {
                    self.rollback_preferences_session();
                    self.sync_custom_font_families(ui.ctx());
                    self.dialogs.open = None;
                }
                PrefsDialogAction::OpenHelp(page) => {
                    let topic = match page {
                        PrefsPage::General => HelpTopic::PrefsGeneral,
                        PrefsPage::Audio => HelpTopic::PrefsAudio,
                        PrefsPage::Video => HelpTopic::PrefsVideo,
                        PrefsPage::InterfaceColours => HelpTopic::PrefsInterface,
                        PrefsPage::Spelling => HelpTopic::PrefsSpelling,
                        PrefsPage::Advanced => HelpTopic::PrefsAdvanced,
                        PrefsPage::Hotkeys => HelpTopic::Hotkeys,
                    };
                    self.dialogs.open_help = Some(topic);
                }
                PrefsDialogAction::None => {}
            }
            match hotkeys_action {
                HotkeysDialogAction::Ok => {
                    self.hotkeys_dialog.commit_session();
                    self.pending_commands.push("app/hotkeys/applied".to_owned());
                    self.dialogs.open = None;
                }
                HotkeysDialogAction::Cancel => {
                    let _ = self.hotkeys_dialog.cancel_session(&mut self.commands);
                    self.dialogs.open = None;
                }
                HotkeysDialogAction::Apply => {
                    self.hotkeys_dialog.apply_session(&self.commands);
                    self.pending_commands.push("app/hotkeys/applied".to_owned());
                    self.set_status_localized(
                        "status-hotkeys-applied",
                        &[],
                        "Applied hotkey changes.",
                    );
                }
                HotkeysDialogAction::Help => {
                    self.dialogs.open_help = Some(HelpTopic::Hotkeys);
                }
                HotkeysDialogAction::ImportAegisub => {
                    let chosen = if self.headless_no_rfd {
                        Some(self.hotkeys_dialog.aegisub_hotkey_path.clone())
                    } else {
                        let pick_title = self
                            .catalog
                            .get("dlg-pick-import-aegisub-hotkeys")
                            .unwrap_or("Import Aegisub Hotkeys");
                        let filter_lbl = self
                            .catalog
                            .get("dlg-filter-aegisub-hotkeys")
                            .unwrap_or("Aegisub hotkey.json");
                        ui_dialogs_extra::native_file_dialog_hook().and_then(|hook| {
                            hook.pick_files(pick_title, &[(filter_lbl, &["json"])])
                                .into_iter()
                                .next()
                        })
                    };
                    if let Some(path) = chosen {
                        match import_aegisub_hotkeys_from_path_with_catalog(
                            &path,
                            &mut self.commands,
                            &self.catalog,
                        ) {
                            Ok(msg) => {
                                self.hotkeys_dialog.invalidate_cache();
                                self.hotkeys_dialog.status_is_error = false;
                                self.hotkeys_dialog.status_message = Some(msg);
                            }
                            Err(err) => {
                                self.hotkeys_dialog.status_is_error = true;
                                self.hotkeys_dialog.status_message = Some(err);
                            }
                        }
                    }
                }
                HotkeysDialogAction::None => {}
            }
            self.handle_mkv_import_action(mkv_action);
            if let Some(act) = dialog_action {
                self.handle_dialog_action(&act);
            }
            let target_sec_mgr =
                self.style_manager.second_sub_available && self.style_manager.target_second_sub;
            match style_mgr_action {
                StyleManagerUiAction::CommitScriptEdit {
                    description,
                    command,
                } if target_sec_mgr => {
                    if self.hosted_by_app_core {
                        self.second_sub_ui.pending_second_style_edit = Some((description, command));
                    } else if let Some(ref mut sec) = second_sub {
                        if let Err(err) =
                            sec.commit_edit(command, document::CommitType::STYLES, &description)
                        {
                            let err_s = err.to_string();
                            let msg = self.format_catalog(
                                "err-style-update-failed",
                                &[("error", &err_s)],
                                || format!("Style update failed: {err_s}"),
                            );
                            self.record_dialog_error(msg);
                        } else {
                            self.file_menu.second_sub_dirty = sec.has_unsaved_changes();
                        }
                    }
                }
                StyleManagerUiAction::OpenScriptStyleEditor(name) => {
                    let targets_sec = target_sec_mgr && second_sub.is_some();
                    self.second_sub_ui.style_editor_targets_second = targets_sec;
                    let target_script = if targets_sec && let Some(sec) = second_sub.as_deref() {
                        sec.doc.script()
                    } else {
                        self.doc.script()
                    };
                    self.style_editor
                        .load_from_script(target_script, Some(name.as_str()), true);
                    self.needs_style_editor_font_refresh = true;
                    self.dialogs.open = Some(ActiveDialog::StyleEditor);
                }
                StyleManagerUiAction::OpenStorageStyleEditor { .. } => {
                    self.second_sub_ui.style_editor_targets_second = false;
                    self.needs_style_editor_font_refresh = true;
                    self.handle_style_manager_action(style_mgr_action);
                }
                StyleManagerUiAction::Close => {
                    self.second_sub_ui.style_editor_targets_second = false;
                    self.handle_style_manager_action(style_mgr_action);
                }
                other => {
                    self.handle_style_manager_action(other);
                }
            }
            if self.second_sub_ui.style_editor_targets_second {
                match style_ed_action {
                    StyleEditorAction::CommitScriptEdit {
                        description,
                        command,
                        updated_name,
                        close,
                    } => {
                        let committed = if let Some(ref mut sec) = second_sub {
                            match sec.commit_edit(
                                command,
                                document::CommitType::STYLES,
                                &description,
                            ) {
                                Ok(_) => {
                                    self.file_menu.second_sub_dirty = sec.has_unsaved_changes();
                                    true
                                }
                                Err(err) => {
                                    let err_s = err.to_string();
                                    self.style_editor.error_message = Some(err_s.clone());
                                    let msg = self.format_catalog(
                                        "err-style-update-failed",
                                        &[("error", &err_s)],
                                        || format!("Style update failed: {err_s}"),
                                    );
                                    self.record_dialog_error(msg);
                                    false
                                }
                            }
                        } else {
                            // Never silently fall back to Main if the target closed while editing.
                            let key = "err-no-second-subtitle";
                            let msg = self.catalog.get(key).unwrap_or(key).to_owned();
                            self.style_editor.error_message = Some(msg.clone());
                            self.record_dialog_error(msg);
                            false
                        };
                        if committed {
                            self.style_editor.confirm_commit_succeeded(&updated_name);
                            self.style_editor.error_message = None;
                            self.pending_error = None;
                            self.editbox.invalidate_cache();
                            self.second_sub_ui.second_style_committed = true;
                            let fallback = format!("Updated style '{updated_name}'");
                            self.set_status_localized(
                                "status-updated-style",
                                &[("name", &updated_name)],
                                &fallback,
                            );
                            if close {
                                if self.style_editor.return_to_manager {
                                    self.dialogs.open = Some(ActiveDialog::StyleManager);
                                } else {
                                    self.second_sub_ui.style_editor_targets_second = false;
                                    self.dialogs.open = None;
                                }
                            }
                        }
                    }
                    StyleEditorAction::Cancel => {
                        if self.style_editor.return_to_manager {
                            self.dialogs.open = Some(ActiveDialog::StyleManager);
                        } else {
                            self.second_sub_ui.style_editor_targets_second = false;
                            self.dialogs.open = None;
                        }
                    }
                    other => self.handle_style_editor_action(other),
                }
            } else {
                self.handle_style_editor_action(style_ed_action);
            }
            if !closed_x && let Some(answer) = attachment_answer {
                self.finish_attachment_prompt(answer);
            }
            self.handle_extra_dialog_actions(
                att_action,
                &fonts_action,
                enc_action,
                paste_over_action,
                sort_action,
            );
            if video_details_close {
                self.dialogs.open = None;
            }
            match dummy_video_action {
                DummyVideoAction::None => {}
                DummyVideoAction::Apply(cfg) => {
                    self.pending_dummy_video = Some(cfg);
                    self.dialogs.open = None;
                }
                DummyVideoAction::Cancel => {
                    self.dialogs.open = None;
                }
            }
            match ycbcr_action {
                MismatchPromptAction::None => {}
                MismatchPromptAction::SetHeaderToVideo(mat) => {
                    let cmd = build_set_ycbcr_command(self.doc.script(), mat);
                    match self.doc.commit(
                        "update YCbCr Matrix",
                        cmd,
                        document::CommitType::SCRIPT_INFO,
                    ) {
                        Ok(_) => {
                            self.pending_error = None;
                            let fallback = format!("Set YCbCr Matrix to {}", mat.as_str());
                            self.set_status_localized(
                                "status-set-ycbcr-matrix",
                                &[("matrix", mat.as_str())],
                                &fallback,
                            );
                            self.dialogs.open = None;
                        }
                        Err(err) => self.record_dialog_error(err.to_string()),
                    }
                }
                MismatchPromptAction::SetHeaderNone => {
                    let cmd =
                        build_set_ycbcr_command(self.doc.script(), script_props::YCbCrMatrix::None);
                    match self.doc.commit(
                        "clear YCbCr Matrix",
                        cmd,
                        document::CommitType::SCRIPT_INFO,
                    ) {
                        Ok(_) => {
                            self.pending_error = None;
                            self.set_status_localized(
                                "status-set-ycbcr-matrix",
                                &[("matrix", "None")],
                                "Set YCbCr Matrix to None",
                            );
                            self.dialogs.open = None;
                        }
                        Err(err) => self.record_dialog_error(err.to_string()),
                    }
                }
                MismatchPromptAction::ResampleToVideo => {
                    self.forward_dialog_command("dialog/mismatch/resample", true);
                }
                MismatchPromptAction::MatchHeaderResolution => {
                    if self.hosted_by_app_core {
                        self.forward_dialog_command("dialog/mismatch/header_only", true);
                    } else {
                        let (uw, uh) = self.upright_video_details_dimensions();
                        let (w, h) = if uw > 0 && uh > 0 {
                            (uw, uh)
                        } else {
                            parse_resolution_pair(&self.ycbcr_mismatch.video_res)
                                .unwrap_or((1920, 1080))
                        };
                        let mut props =
                            script_props::ScriptProperties::from_script(self.doc.script());
                        props.play_res_x = w.max(1);
                        props.play_res_y = h.max(1);
                        if self.ycbcr_mismatch.video_matrix != script_props::YCbCrMatrix::None {
                            props.ycbcr_matrix = Some(self.ycbcr_mismatch.video_matrix);
                        }
                        match props.build_edit(self.doc.script()) {
                            Ok(edit) => {
                                if let Some(cmd) = edit.to_command() {
                                    match self.doc.commit(
                                        "update script header to match video",
                                        cmd,
                                        document::CommitType::SCRIPT_INFO,
                                    ) {
                                        Ok(_) => {
                                            self.sync_grid_after_structural_edit();
                                            self.pending_error = None;
                                            self.set_status_localized(
                                                "status-mismatch-header-updated",
                                                &[],
                                                "Updated script header to match video.",
                                            );
                                            self.dialogs.open = None;
                                        }
                                        Err(err) => self.record_dialog_error(err.to_string()),
                                    }
                                } else {
                                    self.dialogs.open = None;
                                }
                            }
                            Err(err) => self.record_dialog_error(err.to_string()),
                        }
                    }
                }
                MismatchPromptAction::KeepScript => self.dialogs.open = None,
            }
            self.handle_export_dialog_action(export_action);
            self.handle_open_autosave_action(open_autosave_action);
            if self.dialogs.open.is_some()
                && !self.external_modal_open
                && !help_was_open
                && self.dialogs.open_help.is_none()
                && !popup_was_open
                && !was_capturing_hotkey
                && ui
                    .ctx()
                    .input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape))
            {
                match active_dlg {
                    ActiveDialog::AttachmentConflicts => {
                        self.finish_attachment_prompt(
                            attachment_conflicts::AttachmentAnswer::Cancel,
                        );
                    }
                    ActiveDialog::StyleEditor if self.style_editor.return_to_manager => {
                        self.dialogs.open = Some(ActiveDialog::StyleManager);
                    }
                    ActiveDialog::Preferences => {
                        self.rollback_preferences_session();
                        self.sync_custom_font_families(ui.ctx());
                        self.dialogs.open = None;
                    }
                    ActiveDialog::Hotkeys => {
                        let _ = self.hotkeys_dialog.cancel_session(&mut self.commands);
                        self.dialogs.open = None;
                    }
                    ActiveDialog::UnsavedChangesPrompt => {
                        self.file_menu.pending_unsaved_action = None;
                        self.dialogs.open = None;
                    }
                    ActiveDialog::LossyEncodingPrompt => {
                        self.pending_commands
                            .push("dialog/lossy_encoding/cancel".to_owned());
                        self.dialogs.open = None;
                    }
                    ActiveDialog::AutomationLuaDialog => {
                        self.pending_automation_lua_submit = None;
                        self.pending_commands
                            .push("dialog/automation_lua/cancel".to_owned());
                        self.dialogs.open = None;
                    }
                    ActiveDialog::StyleEditor | ActiveDialog::StyleManager => {
                        self.second_sub_ui.style_editor_targets_second = false;
                        self.style_manager.pending_delete = None;
                        self.dialogs.open = None;
                    }
                    ActiveDialog::SortLines => {
                        self.sort_targets_second = false;
                        self.dialogs.open = None;
                    }
                    ActiveDialog::FontsCheck => {
                        if self.fonts_check.running {
                            self.fonts_check.cancel_requested = true;
                            self.pending_commands
                                .push("file/fonts_collector/cancel".to_owned());
                        }
                        self.dialogs.open = None;
                    }
                    ActiveDialog::MkvImport => {
                        self.mkv_dialog
                            .cancel_flag
                            .store(true, std::sync::atomic::Ordering::Relaxed);
                        self.mkv_dialog.in_progress = false;
                        self.pending_commands.push("mkv/cancel_reading".to_owned());
                        self.dialogs.open = None;
                    }
                    ActiveDialog::MotionTracker => {
                        if self.dialogs.motion_tracker.tracking_active {
                            self.dialogs.motion_tracker.tracking_active = false;
                            self.pending_commands
                                .push("dialog/automation/cancel_sign_tracker".to_owned());
                        }
                        self.dialogs.open = None;
                    }
                    _ => {
                        self.cleanup_active_dialog_on_close_with_ctx(Some(ui.ctx()));
                        self.dialogs.open = None;
                    }
                }
            }
            if !help_overlay_handled && self.dialogs.open_help.is_some() {
                show_help_overlay_modal(ui.ctx(), &mut self.dialogs, &pal, &self.catalog);
            }
        } else {
            self.dialogs.reset_modal_reveal();
            if self.dialogs.open_help.is_some() {
                show_help_overlay_modal(ui.ctx(), &mut self.dialogs, &pal, &self.catalog);
            }
        }

        if !self.external_modal_open {
            self.show_file_modal_in_shell(ui, &pal);
        }

        if let Some(ref mut prog) = self.auto_running_macro
            && show_auto_macro_progress_modal(ui.ctx(), prog, &self.catalog)
        {
            self.pending_commands
                .push("automation/cancel_running".to_owned());
        }

        // 5. Command Palette (Ctrl+Shift+P) incl. HLouis & Template Doctor commands.
        if self.command_palette_open
            && !self.external_modal_open
            && self.auto_running_macro.is_none()
            && self.dialogs.open != Some(ActiveDialog::AutomationLuaDialog)
        {
            let popup_was_open = egui::Popup::is_any_open(ui.ctx());
            let mut palette_open = true;
            let mut chosen: Option<&'static str> = None;
            let pal_title = self
                .catalog
                .get("dlg-cmd-palette-title")
                .unwrap_or("Command Palette")
                .to_owned();
            let close_win_lbl = self
                .catalog
                .get("dlg-close-window")
                .unwrap_or("Close window")
                .to_owned();
            let close_btn_lbl = self.catalog.get("btn-close").unwrap_or("Close").to_owned();
            let search_hint = self
                .catalog
                .get("dlg-cmd-palette-search")
                .unwrap_or("Search commands")
                .to_owned();
            let (_, closed_x) = ui_theme::show_modal_dialog_window(
                ui.ctx(),
                ui.make_persistent_id("hlouis_command_palette_win"),
                &pal_title,
                &close_win_lbl,
                Vec2::new(460.0, 420.0),
                false,
                &pal,
                |ui| {
                    let cur_pass = ui.ctx().cumulative_pass_nr();
                    let pass_id = egui::Id::unique("hlouis_cmd_palette_last_pass");
                    let prev_pass: Option<u64> = ui.ctx().data(|d| d.get_temp(pass_id));
                    let just_opened = prev_pass.is_none_or(|p| cur_pass.saturating_sub(p) > 1);
                    ui.ctx().data_mut(|d| d.insert_temp(pass_id, cur_pass));

                    // Consume Up/Down/Enter BEFORE TextEdit so keyboard selection & Enter confirm
                    // work directly from the search box (`#16`).
                    let (nav_up, nav_down, nav_enter) = ui.input_mut(|i| {
                        (
                            i.consume_key(egui::Modifiers::NONE, Key::ArrowUp),
                            i.consume_key(egui::Modifiers::NONE, Key::ArrowDown),
                            i.consume_key(egui::Modifiers::NONE, Key::Enter),
                        )
                    });

                    let search_resp = ui.add(
                        egui::TextEdit::singleline(&mut self.command_palette_query)
                            .desired_width(ui.available_width())
                            .hint_text(&search_hint),
                    );
                    if just_opened {
                        search_resp.request_focus();
                    }
                    search_resp.widget_info(|| {
                        egui::WidgetInfo::labeled(
                            egui::Role::TextInput,
                            ui.is_enabled(),
                            &search_hint,
                        )
                    });
                    let label_for = |cmd: &commands::CommandMeta| {
                        self.catalog
                            .get(cmd.ftl_name)
                            .or_else(|| {
                                commands::ftl_get(cmd.ftl_name, self.catalog.locale() == Locale::Vi)
                            })
                            .unwrap_or(cmd.id)
                    };
                    let q_raw = self.command_palette_query.trim();
                    let q_lower = q_raw.to_lowercase();
                    if self.palette_last_query != q_lower
                        || (self.palette_matches.is_empty() && q_lower.is_empty())
                    {
                        self.palette_matches.clear();
                        for (idx, cmd) in commands::COMMANDS.iter().enumerate() {
                            if q_lower.is_empty()
                                || cmd.id.to_ascii_lowercase().contains(&q_lower)
                                || label_for(cmd).to_lowercase().contains(&q_lower)
                            {
                                self.palette_matches.push(idx);
                            }
                        }
                        self.palette_last_query = q_lower;
                        self.command_palette_selected = 0;
                    }
                    let total_rows = self.palette_matches.len();
                    let mut scrolled_nav = false;
                    if total_rows == 0 {
                        self.command_palette_selected = 0;
                    } else {
                        if self.command_palette_selected >= total_rows {
                            self.command_palette_selected = total_rows - 1;
                        }
                        if nav_down {
                            self.command_palette_selected =
                                (self.command_palette_selected + 1).min(total_rows - 1);
                            scrolled_nav = true;
                        } else if nav_up {
                            self.command_palette_selected =
                                self.command_palette_selected.saturating_sub(1);
                            scrolled_nav = true;
                        } else if nav_enter
                            && let Some(&cmd_idx) =
                                self.palette_matches.get(self.command_palette_selected)
                        {
                            chosen = Some(commands::COMMANDS[cmd_idx].id);
                        }
                    }

                    ui.add_space(4.0);
                    let row_h = ui.spacing().interact_size.y.max(24.0);
                    let selected_row = self.command_palette_selected;
                    let matches_ref = &self.palette_matches;
                    let mut hovered_row: Option<usize> = None;
                    let sel_bg = ui.visuals().selection.bg_fill;
                    let hover_bg = ui.visuals().widgets.hovered.weak_bg_fill;
                    let primary_col = ui.visuals().text_color();
                    let secondary_col = ui.visuals().weak_text_color();
                    let body_font = egui::TextStyle::Body.resolve(ui.style());
                    let mono_font = egui::FontId::monospace((body_font.size - 1.5).max(10.0));
                    egui::ScrollArea::vertical()
                        .id_salt("hlouis_cmd_palette_scroll")
                        .max_height(300.0)
                        .show_rows(ui, row_h, total_rows, |ui, range| {
                            for (row_idx, &cmd_idx) in matches_ref[range.clone()].iter().enumerate()
                            {
                                let abs_idx = range.start + row_idx;
                                let cmd = &commands::COMMANDS[cmd_idx];
                                let lbl = label_for(cmd);
                                let is_sel = abs_idx == selected_row;
                                let (rect, resp) = ui.allocate_exact_size(
                                    Vec2::new(ui.available_width(), row_h),
                                    Sense::click(),
                                );
                                if is_sel && scrolled_nav {
                                    resp.scroll_to_me(Some(egui::Align::Center));
                                }
                                if resp.hovered() {
                                    hovered_row = Some(abs_idx);
                                }
                                let a11y_label = if lbl == cmd.id {
                                    cmd.id.to_owned()
                                } else {
                                    format!("{lbl}  ({})", cmd.id)
                                };
                                resp.widget_info(|| {
                                    egui::WidgetInfo::labeled(
                                        egui::Role::Button,
                                        true,
                                        a11y_label.clone(),
                                    )
                                });
                                if ui.is_rect_visible(rect) {
                                    let painter = ui.painter();
                                    if is_sel {
                                        painter.rect_filled(
                                            rect,
                                            egui::CornerRadius::same(3),
                                            egui::Color32::from_rgba_unmultiplied(
                                                sel_bg.r(),
                                                sel_bg.g(),
                                                sel_bg.b(),
                                                72,
                                            ),
                                        );
                                    } else if resp.hovered() {
                                        painter.rect_filled(
                                            rect,
                                            egui::CornerRadius::same(3),
                                            hover_bg,
                                        );
                                    }
                                    let text_y = rect.center().y;
                                    if lbl == cmd.id {
                                        let id_galley = painter.layout_no_wrap(
                                            cmd.id.to_owned(),
                                            body_font.clone(),
                                            primary_col,
                                        );
                                        painter.galley(
                                            Pos2::new(
                                                rect.left() + 8.0,
                                                text_y - id_galley.size().y * 0.5,
                                            ),
                                            id_galley,
                                            primary_col,
                                        );
                                    } else {
                                        let id_galley = painter.layout_no_wrap(
                                            cmd.id.to_owned(),
                                            mono_font.clone(),
                                            secondary_col,
                                        );
                                        let id_w = id_galley.size().x;
                                        let id_x = (rect.right() - 8.0 - id_w)
                                            .max(rect.left() + rect.width() * 0.45);
                                        let max_lbl_w = (id_x - rect.left() - 16.0).max(40.0);
                                        let lbl_galley = ui.fonts_mut(|f| {
                                            let mut job = egui::text::LayoutJob::single_section(
                                                lbl.to_owned(),
                                                egui::TextFormat::simple(
                                                    body_font.clone(),
                                                    primary_col,
                                                ),
                                            );
                                            job.wrap.max_width = max_lbl_w;
                                            job.wrap.max_rows = 1;
                                            job.wrap.break_anywhere = true;
                                            f.layout_job(job)
                                        });
                                        painter.galley(
                                            Pos2::new(
                                                rect.left() + 8.0,
                                                text_y - lbl_galley.size().y * 0.5,
                                            ),
                                            lbl_galley,
                                            primary_col,
                                        );
                                        painter.galley(
                                            Pos2::new(id_x, text_y - id_galley.size().y * 0.5),
                                            id_galley,
                                            secondary_col,
                                        );
                                    }
                                }
                                if resp.clicked() {
                                    chosen = Some(cmd.id);
                                }
                            }
                        });
                    if let Some(h_idx) = hovered_row {
                        self.command_palette_selected = h_idx;
                    }
                    if ui_theme::dialog_footer_buttons(ui, [(&close_btn_lbl, true, true)])[0] {
                        palette_open = false;
                    }
                },
            );
            if closed_x || !palette_open {
                self.command_palette_open = false;
            }
            if let Some(id) = chosen {
                self.command_palette_open = false;
                self.execute_command(id);
            } else if self.command_palette_open
                && !popup_was_open
                && ui
                    .ctx()
                    .input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape))
            {
                self.command_palette_open = false;
            }
            if !self.command_palette_open {
                ui.ctx().data_mut(|d| {
                    d.remove::<u64>(egui::Id::unique("hlouis_cmd_palette_last_pass"));
                });
            }
        }
        let modal_open_end = self.any_modal_open();
        if self.had_modal_open && !modal_open_end {
            ui.ctx().memory_mut(|m| {
                if let Some(id) = m.focused() {
                    m.surrender_focus(id);
                }
            });
        }
        self.had_modal_open = modal_open_end;
    }

    /// Returns `true` when any modal dialog, help sheet, prompt, or macro runner is open.
    #[must_use]
    pub const fn any_modal_open(&self) -> bool {
        self.dialogs.open.is_some()
            || self.dialogs.open_help.is_some()
            || self.file_menu.modal.is_some()
            || self.command_palette_open
            || self.external_modal_open
            || self.auto_running_macro.is_some()
    }

    /// Closes `Select Color` on the main document, drops its live preview and refreshes the grid row.
    pub fn rollback_main_colour_preview(&mut self) {
        if let Some(old_row) = self.editbox.open_color_dialog_line_for(&self.doc, 0)
            && self.editbox.rollback_color_dialog_on(&mut self.doc)
        {
            self.refresh_main_grid_row_after_color_rollback(old_row, &mut None);
        }
    }

    fn refresh_main_grid_row_after_color_rollback(
        &mut self,
        row: usize,
        second_sub: &mut Option<&mut second_sub::SecondSubController>,
    ) {
        if let Some(ev) = self
            .doc
            .script()
            .events_section()
            .and_then(|s| s.get_event(row))
        {
            let txt = self
                .doc
                .effective_event_text(row)
                .unwrap_or_else(|| ev.text());
            self.grid.sync_row_with_text(row, ev, txt);
            if let Some(sec) = second_sub.as_deref_mut() {
                self.grid.ensure_line_class_fresh(self.doc.script());
                sec.sync_main_classes_if_changed(
                    self.grid.model.line_class_rev(),
                    self.grid.model.line_class_index().classes(),
                );
            }
            if self.grid.filter.is_active() {
                let _ = self
                    .grid
                    .update_quick_filter_row(self.doc.script(), row, None);
            }
        }
    }

    pub(crate) fn handle_mkv_import_action(&mut self, action: MkvImportAction) {
        match action {
            MkvImportAction::ImportSelected {
                track_numbers,
                mode,
            } => {
                self.pending_mkv_import = Some((track_numbers, mode));
                self.pending_commands.push("mkv/import".to_owned());
                self.dialogs.open = None;
            }
            MkvImportAction::Close => {
                self.mkv_dialog
                    .cancel_flag
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                self.mkv_dialog.in_progress = false;
                self.pending_commands.push("mkv/cancel_reading".to_owned());
                self.dialogs.open = None;
            }
            MkvImportAction::RequestPreview(track_num) => {
                self.pending_mkv_preview_track = Some(track_num);
                self.pending_commands.push("mkv/request_preview".to_owned());
            }
            MkvImportAction::CancelReading => {
                self.mkv_dialog
                    .cancel_flag
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                self.mkv_dialog.in_progress = false;
                self.pending_commands.push("mkv/cancel_reading".to_owned());
            }
            MkvImportAction::None => {}
        }
    }

    fn sync_motion_tracker_live_state(&mut self) {
        if self.dialogs.open != Some(ActiveDialog::MotionTracker) {
            self.video.tracker_overlay = None;
            return;
        }
        let active_tab = self.dialogs.motion_tracker.active_tab;
        if active_tab == TrackerTab::VideoTrack
            && let Some(ref pb) = self.playback
        {
            let cur_f = pb.current_frame();
            let mt = &mut self.dialogs.motion_tracker;
            if mt.current_frame != cur_f {
                mt.current_frame = cur_f;
                if let Some((idx, row)) = mt
                    .tracked_poses
                    .iter()
                    .enumerate()
                    .find(|(_, p)| p.frame == cur_f)
                {
                    mt.inspected_idx = idx;
                    mt.region_quad = row.quad;
                }
            }
            let tier = mt
                .tracked_poses
                .iter()
                .find(|p| p.frame == cur_f && p.quad == mt.region_quad)
                .map(|row| match row.confidence {
                    ui_dialogs::TrackerConfidenceTier::Tracked(_) => 0,
                    ui_dialogs::TrackerConfidenceTier::Estimated(_) => 1,
                    ui_dialogs::TrackerConfidenceTier::Occluded => 2,
                });
            self.video.tracker_overlay = Some(ui_video::TrackerQuadOverlay {
                quad: mt.region_quad,
                confidence_tier: tier,
            });
        } else {
            self.video.tracker_overlay = None;
        }

        if active_tab == TrackerTab::ImportData {
            self.sync_motion_tracker_import_parse();
        }
    }

    fn sync_motion_tracker_import_parse(&mut self) {
        let fps = self.effective_video_fps();
        let start_ms = self
            .doc
            .active_line()
            .and_then(|idx| self.doc.script().events_section()?.get_event(idx))
            .map_or(0_i64, |ev| i64::from(ev.start().as_cs()) * 10);
        let origin_frame = self.playback.as_ref().map_or(0_u32, |pb| {
            pb.timecodes()
                .time_ms_to_frame(start_ms, keyframes::TimeType::Start)
        });
        let mt = &mut self.dialogs.motion_tracker;
        let text_bytes = mt.paste_text.as_bytes();
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for &b in text_bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        let key0 = h ^ ((text_bytes.len() as u64) << 32);
        let key1 = fps.to_bits()
            ^ (u64::from(origin_frame) << 32)
            ^ start_ms.cast_unsigned().rotate_left(17);
        if self.last_motion_parse_key != Some((key0, key1)) {
            self.last_motion_parse_key = Some((key0, key1));
            if mt.paste_text.trim().is_empty() {
                mt.parsed_valid = false;
                mt.parsed_summary = None;
                mt.parsed_error = None;
            } else {
                match ui_video::visual_tools::parse_motion_data(
                    &mt.paste_text,
                    fps,
                    origin_frame,
                    start_ms,
                ) {
                    Ok(parsed) => {
                        let fmt = match parsed.format {
                            ui_video::visual_tools::MotionDataFormat::AfterEffectsTransform => {
                                "AE Transform"
                            }
                            ui_video::visual_tools::MotionDataFormat::MochaCornerPin => {
                                "Mocha Corner Pin"
                            }
                        };
                        mt.parsed_valid = true;
                        mt.parsed_error = None;
                        mt.parsed_summary = if let (Some(w), Some(h)) =
                            (parsed.source_width, parsed.source_height)
                        {
                            Some(format!(
                                "{fmt} · {} keyframes · {:.3} fps · {w}x{h}",
                                parsed.keyframes.len(),
                                parsed.units_per_second
                            ))
                        } else {
                            Some(format!(
                                "{fmt} · {} keyframes · {:.3} fps",
                                parsed.keyframes.len(),
                                parsed.units_per_second
                            ))
                        };
                    }
                    Err(err) => {
                        mt.parsed_valid = false;
                        mt.parsed_summary = None;
                        mt.parsed_error = Some(err);
                    }
                }
            }
        }
    }

    fn on_video_panel_action(&mut self, action: Option<VideoPanelAction>, clock: &dyn Clock) {
        self.last_video_action = action;
        match action {
            Some(VideoPanelAction::SetPlaybackSpeed(speed)) => {
                let snapped = settings::snap_playback_speed(speed);
                self.settings.playback_speed = snapped;
                self.video.playback_speed = snapped;
                if let Some(pb) = self.playback.as_mut() {
                    pb.set_speed_at(snapped, clock);
                }
            }
            Some(VideoPanelAction::SignTrackerQuadEdited) => {
                if let Some(ov) = self.video.tracker_overlay {
                    self.dialogs.motion_tracker.region_quad = ov.quad;
                }
            }
            _ => {}
        }
    }

    /// Synchronizes `ResampleExtraState` source/script metadata from the active script header.
    pub fn sync_resample_extra_from_doc(&mut self) {
        let info = self.doc.script().script_info();
        let parse_dim = |key: &str| -> Option<u32> {
            info.and_then(|s| s.get(key))
                .and_then(|v| v.trim().parse::<u32>().ok())
                .filter(|&v| v > 0)
        };
        let play_x = parse_dim("PlayResX")
            .or_else(|| parse_dim("LayoutResX"))
            .unwrap_or(640);
        let play_y = parse_dim("PlayResY")
            .or_else(|| parse_dim("LayoutResY"))
            .unwrap_or(480);
        let ycbcr = info
            .and_then(|s| s.get("YCbCr Matrix"))
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .unwrap_or("None")
            .to_owned();
        let (uw, uh) = self.upright_video_details_dimensions();
        let has_video_dims = self.playback.is_some() && uw > 0 && uh > 0;
        let re = &mut self.dialogs.resample_extra;
        re.script_width = play_x;
        re.script_height = play_y;
        re.script_ycbcr_matrix.clone_from(&ycbcr);
        if !re.source_override_active {
            self.dialogs.models.resample.source_override = None;
            re.source_x = play_x;
            re.source_y = play_y;
            re.source_ycbcr_matrix.clone_from(&ycbcr);
        }
        re.video_loaded = has_video_dims;
        re.video_width = uw;
        re.video_height = uh;
        self.video_details
            .ass_matrix_target()
            .clone_into(&mut re.video_ycbcr_matrix);
        if self.dialogs.models.resample.dest_x == 0 || self.dialogs.models.resample.dest_y == 0 {
            self.dialogs.models.resample.dest_x = play_x;
            self.dialogs.models.resample.dest_y = play_y;
        }
        if self.dialogs.models.resample.ycbcr_matrix.is_none() && ycbcr != "None" {
            self.dialogs.models.resample.ycbcr_matrix = Some(ycbcr);
        }
    }

    /// Synchronizes Styling Assistant fields from the active document line and script styles
    /// (filter-scoped when a Quick Filter mask is active, `[H3]`).
    pub fn sync_styling_assistant_from_doc(&mut self, request_focus: bool) {
        let styles: Vec<String> = self
            .doc
            .script()
            .styles()
            .map(|st| st.name().to_owned())
            .collect();
        let vis = self.grid.model.visible_slice();
        let (active_row, display_idx, total) = if let Some(v) = vis {
            let act = self
                .doc
                .active_line()
                .filter(|r| v.binary_search(r).is_ok())
                .or_else(|| v.first().copied());
            let disp = act.and_then(|r| v.binary_search(&r).ok()).unwrap_or(0);
            (act, disp, v.len())
        } else {
            let count = self
                .doc
                .script()
                .events_section()
                .map_or(0, ass_core::EventsSection::event_count);
            let act = self.doc.active_line().or_else(|| (count > 0).then_some(0));
            (act, act.unwrap_or(0), count)
        };
        let sa = &mut self.dialogs.styling_assistant;
        sa.available_styles = if styles.is_empty() {
            vec!["Default".to_owned()]
        } else {
            styles
        };
        sa.error_message = None;
        sa.total_lines = total;
        if let Some(row) = active_row
            && let Some(ev) = self
                .doc
                .script()
                .events_section()
                .and_then(|s| s.get_event(row))
        {
            sa.line_index = display_idx;
            sa.current_line_text = ev.text().to_owned();
            sa.current_style = ev.style().to_owned();
            sa.set_style_buf = ev.style().to_owned();
        } else {
            sa.line_index = 0;
            sa.current_line_text.clear();
            sa.current_style.clear();
            sa.set_style_buf = sa.available_styles.first().cloned().unwrap_or_default();
        }
        sa.request_focus = request_focus;
    }

    /// Synchronizes Translation Assistant fields from the active document line
    /// (filter-scoped when a Quick Filter mask is active, `[H3]`).
    pub fn sync_translation_assistant_from_doc(&mut self, request_focus: bool) {
        let vis = self.grid.model.visible_slice();
        let (active_row, display_idx, total) = if let Some(v) = vis {
            let act = self
                .doc
                .active_line()
                .filter(|r| v.binary_search(r).is_ok())
                .or_else(|| v.first().copied());
            let disp = act.and_then(|r| v.binary_search(&r).ok()).unwrap_or(0);
            (act, disp, v.len())
        } else {
            let count = self
                .doc
                .script()
                .events_section()
                .map_or(0, ass_core::EventsSection::event_count);
            let act = self.doc.active_line().or_else(|| (count > 0).then_some(0));
            (act, act.unwrap_or(0), count)
        };
        let ta = &mut self.dialogs.translation_assistant;
        ta.skip_whitespace = self.settings.interface.skip_whitespace_translation;
        if let Some(row) = active_row
            && let Some(ev) = self
                .doc
                .script()
                .events_section()
                .and_then(|s| s.get_event(row))
        {
            ta.load_line_text(display_idx, total, ev.text());
        } else {
            ta.load_line_text(0, total, "");
        }
        ta.request_focus = request_focus;
    }

    /// Returns `true` when `Translation Assistant...` can operate on the active visible line
    /// (must be visible under any active Quick Filter and a `Dialogue` line with non-empty visible
    /// text outside override `{...}` blocks).
    #[must_use]
    pub fn can_open_translation_assistant(&self) -> bool {
        if self.is_filtered_empty() {
            return false;
        }
        let Some(active) = self.doc.active_line() else {
            return false;
        };
        if let Some(vis) = self.grid.model.visible_slice()
            && vis.binary_search(&active).is_err()
        {
            return false;
        }
        let Some(ev) = self
            .doc
            .script()
            .events_section()
            .and_then(|s| s.get_event(active))
        else {
            return false;
        };
        ev.kind() == EventKind::Dialogue && has_non_whitespace_outside_tags(ev.text())
    }
}

fn has_non_whitespace_outside_tags(mut s: &str) -> bool {
    loop {
        if let Some(open) = s.find('{') {
            if !s[..open].trim().is_empty() {
                return true;
            }
            let after = &s[open + 1..];
            if let Some(close) = after.find('}') {
                s = &after[close + 1..];
            } else {
                return !after.trim().is_empty();
            }
        } else {
            return !s.trim().is_empty();
        }
    }
}

fn sort_spec_for_cmd(cmd_id: &str) -> (edit_ops::SortKey, bool) {
    match cmd_id {
        "subtitle/sort/end" | "grid/sort/end" => (edit_ops::SortKey::End, false),
        "subtitle/sort/style" | "grid/sort/style" => (edit_ops::SortKey::Style, false),
        "subtitle/sort/actor" | "grid/sort/actor" => (edit_ops::SortKey::Actor, false),
        "subtitle/sort/effect" | "grid/sort/effect" => (edit_ops::SortKey::Effect, false),
        "subtitle/sort/layer" | "grid/sort/layer" => (edit_ops::SortKey::Layer, false),
        "grid/sort/text" => (edit_ops::SortKey::Text, false),
        "subtitle/sort/selected/start" => (edit_ops::SortKey::Start, true),
        "subtitle/sort/selected/end" => (edit_ops::SortKey::End, true),
        "subtitle/sort/selected/style" => (edit_ops::SortKey::Style, true),
        "subtitle/sort/selected/actor" => (edit_ops::SortKey::Actor, true),
        "subtitle/sort/selected/effect" => (edit_ops::SortKey::Effect, true),
        "subtitle/sort/selected/layer" => (edit_ops::SortKey::Layer, true),
        _ => (edit_ops::SortKey::Start, false),
    }
}

fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    autosave::write_atomic_with_durability(path, bytes, true)
        .map(|_| ())
        .map_err(|e| std::io::Error::other(e.to_string()))
}

fn parse_resolution_pair(text: &str) -> Option<(u32, u32)> {
    let (lw, rh) = text.split_once(['x', 'X'])?;
    let w = lw.trim().parse::<u32>().ok().filter(|&v| v > 0)?;
    let h = rh.trim().parse::<u32>().ok().filter(|&v| v > 0)?;
    Some((w, h))
}

fn fmt_one_decimal(val: f32, buf: &mut [u8; 20]) -> &str {
    let clamped = if val.is_finite() && val >= 0.0 {
        val.min(99_999.9)
    } else {
        0.0
    };
    #[allow(clippy::cast_sign_loss)]
    let tenths = (clamped * 10.0).round() as u32;
    let whole = tenths / 10;
    let frac = tenths % 10;
    let mut pos = buf.len();
    pos -= 1;
    buf[pos] = b'0' + (frac as u8);
    pos -= 1;
    buf[pos] = b'.';
    let mut n = whole;
    loop {
        pos -= 1;
        buf[pos] = b'0' + ((n % 10) as u8);
        n /= 10;
        if n == 0 {
            break;
        }
    }
    std::str::from_utf8(&buf[pos..]).unwrap_or("0.0")
}

fn fmt_whole_u32(val: u32, buf: &mut [u8; 16]) -> &str {
    let mut pos = buf.len();
    let mut n = val;
    loop {
        pos -= 1;
        buf[pos] = b'0' + ((n % 10) as u8);
        n /= 10;
        if n == 0 {
            break;
        }
    }
    std::str::from_utf8(&buf[pos..]).unwrap_or("0")
}

#[allow(clippy::too_many_lines)]
fn is_app_core_owned_command(cmd_id: &str) -> bool {
    matches!(
        cmd_id,
        "app/exit"
            | "app/exit/force"
            | "app/export_problem_report"
            | "app/grid_cols_changed"
            | "app/hotkeys/applied"
            | "app/language"
            | "app/new_window"
            | "app/prefs/applied"
            | "app/toggle/global_hotkeys"
            | "audio/close"
            | "audio/commit"
            | "audio/commit/default"
            | "audio/commit/next"
            | "audio/commit/prev"
            | "audio/commit/stay"
            | "audio/equalizer"
            | "audio/go_to"
            | "audio/karaoke/toggle"
            | "audio/lead_in/add"
            | "audio/lead_out/add"
            | "audio/open"
            | "audio/open/blank"
            | "audio/open/noise"
            | "audio/open/recent"
            | "audio/open/video"
            | "audio/opt/auto_commit"
            | "audio/opt/auto_focus"
            | "audio/opt/auto_goto"
            | "audio/opt/next_line_commit"
            | "audio/opt/spectrum"
            | "audio/opt/vertical_link"
            | "audio/play/line"
            | "audio/play/selection"
            | "audio/play/selection/after"
            | "audio/play/selection/before"
            | "audio/play/selection/begin"
            | "audio/play/selection/end"
            | "audio/play/to_end"
            | "audio/play/toggle"
            | "audio/prev"
            | "audio/save/clip"
            | "audio/scroll/left"
            | "audio/scroll/right"
            | "audio/stop"
            | "audio/timing/revert"
            | "audio/view/zoom/in"
            | "audio/view/zoom/out"
            | "automation/cancel_running"
            | "automation/kara_templater/apply"
            | "automation/kara_templater/strip_fx"
            | "automation/manager"
            | "automation/reload"
            | "automation/run_macro"
            | "dialog/audio_eq/changed"
            | "dialog/automation/add"
            | "dialog/automation/apply_motion_data"
            | "dialog/automation/apply_sign_track"
            | "dialog/automation/blur_glow"
            | "dialog/automation/browse_svg"
            | "dialog/automation/cancel_sign_tracker"
            | "dialog/automation/clip_shape"
            | "dialog/automation/copy_ae_keyframes"
            | "dialog/automation/correct_frame_quad"
            | "dialog/automation/fadeworks"
            | "dialog/automation/open_folder"
            | "dialog/automation/paste_motion"
            | "dialog/automation/reload_one"
            | "dialog/automation/remove"
            | "dialog/automation/run_sign_tracker"
            | "dialog/automation/sample_blur"
            | "dialog/automation/svg_import"
            | "dialog/automation/tracker_region_from_selection"
            | "dialog/automation_lua/cancel"
            | "dialog/automation_lua/submit"
            | "dialog/check_updates/run"
            | "dialog/choose_audio/cancel"
            | "dialog/choose_audio/confirm"
            | "dialog/find/next"
            | "dialog/find/replace_all"
            | "dialog/find/replace_one"
            | "dialog/frame_check/run"
            | "dialog/hlouis_clean/apply"
            | "dialog/hlouis_select_by_style/apply"
            | "dialog/jump_to/apply"
            | "dialog/kanji_timer/apply"
            | "dialog/mismatch/header_only"
            | "dialog/mismatch/resample"
            | "dialog/properties/apply"
            | "dialog/recovery/discard"
            | "dialog/recovery/recover"
            | "dialog/resample/apply"
            | "dialog/select_lines/apply"
            | "dialog/select_lines/apply_and_close"
            | "dialog/shift_times/apply"
            | "dialog/sort/apply"
            | "dialog/styling/apply"
            | "dialog/styling/next"
            | "dialog/styling/play_audio"
            | "dialog/styling/play_video"
            | "dialog/styling/prev"
            | "dialog/template_doctor/fix_all_safe"
            | "dialog/tpp/apply"
            | "dialog/transform_framerate/apply"
            | "dialog/translation/commit"
            | "dialog/translation/delete"
            | "dialog/translation/next"
            | "dialog/translation/play_audio"
            | "dialog/translation/play_video"
            | "dialog/translation/prev"
            | "edit/color/outline"
            | "edit/color/primary"
            | "edit/color/secondary"
            | "edit/color/shadow"
            | "edit/find_next"
            | "edit/font"
            | "edit/line/comment/toggle"
            | "edit/line/copy"
            | "edit/line/cut"
            | "edit/line/delete"
            | "edit/line/duplicate"
            | "edit/line/duplicate/shift"
            | "edit/line/duplicate/shift_back"
            | "edit/line/join/as_karaoke"
            | "edit/line/join/concatenate"
            | "edit/line/join/keep_first"
            | "edit/line/paste"
            | "edit/line/paste/over"
            | "edit/line/recombine"
            | "edit/line/split/after"
            | "edit/line/split/before"
            | "edit/line/split/by_karaoke"
            | "edit/line/split/by_newline"
            | "edit/line/split/estimate"
            | "edit/line/split/preserve"
            | "edit/line/split/video"
            | "edit/redo"
            | "edit/revert"
            | "edit/revert_confirmed"
            | "edit/undo"
            | "file/fonts_collector/browse"
            | "file/fonts_collector/cancel"
            | "file/fonts_collector/open_dest"
            | "file/fonts_collector/start"
            | "file/microdvd_fps_confirmed"
            | "file/non_ass_save_confirmed"
            | "file/open_autosave_selected"
            | "file/txt_import_confirmed"
            | "file/unsaved/save_and_continue"
            | "grid/filter/toggle"
            | "grid/fold/collapse_all"
            | "grid/fold/create"
            | "grid/fold/expand_all"
            | "grid/fold/remove"
            | "grid/fold/toggle"
            | "grid/line/next"
            | "grid/line/next/create"
            | "grid/line/prev"
            | "grid/move/down"
            | "grid/move/up"
            | "grid/sort/actor"
            | "grid/sort/effect"
            | "grid/sort/end"
            | "grid/sort/layer"
            | "grid/sort/start"
            | "grid/sort/style"
            | "grid/sort/text"
            | "grid/swap"
            | "grid/tag_cycle_hiding"
            | "internal/editbox_paste"
            | "keyframe/close"
            | "keyframe/open"
            | "keyframe/save"
            | "mkv/cancel_reading"
            | "mkv/import"
            | "mkv/replace_confirmed"
            | "mkv/request_preview"
            | "playback/speed_sync"
            | "subtitle/find/next"
            | "subtitle/insert/after"
            | "subtitle/insert/after/smart"
            | "subtitle/insert/after/videotime"
            | "subtitle/insert/before"
            | "subtitle/insert/before/videotime"
            | "subtitle/new"
            | "subtitle/open"
            | "subtitle/open/autosave"
            | "subtitle/open/charset"
            | "subtitle/open/recent"
            | "subtitle/open/video"
            | "subtitle/save"
            | "subtitle/save/as"
            | "subtitle/second/close"
            | "subtitle/second/copy_text"
            | "subtitle/second/mode_editable"
            | "subtitle/second/mode_reference"
            | "subtitle/second/open"
            | "subtitle/second/open_video"
            | "subtitle/second/save"
            | "subtitle/second/toggle_column"
            | "subtitle/second/toggle_edit_target"
            | "subtitle/second/toggle_video_target"
            | "subtitle/second/use_main_timing"
            | "subtitle/second/use_second_timing"
            | "subtitle/sort/selected/actor"
            | "subtitle/sort/selected/effect"
            | "subtitle/sort/selected/end"
            | "subtitle/sort/selected/layer"
            | "subtitle/sort/selected/start"
            | "subtitle/sort/selected/style"
            | "time/add/lead_in"
            | "time/add/lead_out"
            | "time/continuous/end"
            | "time/continuous/start"
            | "time/frame/current"
            | "time/length/decrease"
            | "time/length/decrease/shift"
            | "time/length/increase"
            | "time/length/increase/shift"
            | "time/next"
            | "time/prev"
            | "timecode/close"
            | "timecode/open"
            | "timecode/save"
            | "timing/jump_to_next_speech"
            | "tool/visual/clip"
            | "tool/visual/cross"
            | "tool/visual/drag"
            | "tool/visual/perspective"
            | "tool/visual/rotatexy"
            | "tool/visual/rotatez"
            | "tool/visual/scale"
            | "tool/visual/vector_clip"
            | "tool/visual/vector_clip/bezier"
            | "tool/visual/vector_clip/convert"
            | "tool/visual/vector_clip/delete"
            | "tool/visual/vector_clip/drag"
            | "tool/visual/vector_clip/freehand"
            | "tool/visual/vector_clip/freehand_smooth"
            | "tool/visual/vector_clip/insert"
            | "tool/visual/vector_clip/line"
            | "video/align"
            | "video/close"
            | "video/focus_seek"
            | "video/jump/end"
            | "video/jump/start"
            | "video/keyframes/open"
            | "video/keyframes/save"
            | "video/open"
            | "video/open/recent"
            | "video/play"
            | "video/play/line"
            | "video/scene_detection/toggle"
            | "video/timecodes/close"
            | "video/timecodes/open"
            | "video/timecodes/save"
            | "video/ycbcr_check"
    ) || cmd_id.starts_with("dialog/automation/inspect_frame/")
        || cmd_id.starts_with("dialog/template_doctor/fix_one/")
        || cmd_id.starts_with("time/snap/")
        || cmd_id.starts_with("video/frame/")
}

impl AppShell {
    /// Flushes uncommitted `EditBox` text amendments and Frame/Time timing edits for the active
    /// target (`Main` and optionally `Second` when in Mode B) before opening dialogs, saving,
    /// sorting, or running undo/redo (`[C4]` / `[H2]` / `#7`).
    pub fn flush_editbox_for_target(
        &mut self,
        second: Option<&mut second_sub::SecondSubController>,
    ) {
        if let Err(err) = self.doc.flush_amend() {
            self.record_dialog_error(err.to_string());
        }
        if self.editbox.has_pending_time_edit() && self.editbox.target_doc_slot == 0 {
            let committed = {
                let tc = self
                    .loaded_timecodes
                    .as_ref()
                    .or_else(|| self.playback.as_ref().map(PlaybackController::timecodes));
                self.editbox.commit_pending_time_field(&mut self.doc, tc)
            };
            if committed {
                self.sync_after_editbox_timing_change();
                self.grid.sync_times_from_script(self.doc.script());
            }
        }
        if let Some(sec) = second {
            if let Err(err) = sec.doc.flush_amend() {
                self.record_dialog_error(err.to_string());
            }
            if self.editbox.has_pending_time_edit() && self.editbox.target_doc_slot == 1 {
                let committed = {
                    let tc = self
                        .loaded_timecodes
                        .as_ref()
                        .or_else(|| self.playback.as_ref().map(PlaybackController::timecodes));
                    self.editbox.commit_pending_time_field(&mut sec.doc, tc)
                };
                if committed {
                    sec.sync_index();
                    self.file_menu.second_sub_dirty = sec.has_unsaved_changes();
                }
            }
        }
    }

    /// Flushes uncommitted `EditBox` text amendments and main Frame/Time timing edits before opening
    /// a modal dialog or triggering a file save (`H06-04` / `H10A-13`).
    pub(crate) fn flush_editbox_before_dialog(&mut self) {
        self.flush_editbox_for_target(None);
    }

    /// Commits any dirty manual karaoke syllable split into [`Self::doc`] before Export reads it.
    /// Returns `false` if a dirty karaoke draft remains uncommitted so Export never emits stale
    /// `\k` timings.
    pub(crate) fn commit_dirty_karaoke_before_dialog(&mut self) -> bool {
        let Some(k) = self.karaoke.as_ref() else {
            return true;
        };
        if !k.is_dirty() {
            return true;
        }
        let line_idx = k.line_index();
        let Some(orig_text) = self.doc.effective_event_text(line_idx).map(str::to_owned) else {
            self.set_status_localized(
                "err-auto-pending-karaoke",
                &[],
                "Commit or discard the pending karaoke timing before continuing.",
            );
            return false;
        };
        let Some(cmd) = self
            .karaoke
            .as_mut()
            .and_then(|kara| kara.commit(&orig_text))
        else {
            if self
                .karaoke
                .as_ref()
                .is_some_and(ui_audio::KaraokeTimingController::is_dirty)
            {
                self.set_status_localized(
                    "err-auto-pending-karaoke",
                    &[],
                    "Commit or discard the pending karaoke timing before continuing.",
                );
                return false;
            }
            return true;
        };
        let ct = if matches!(cmd, ass_core::EditCommand::ModifyEventText { .. }) {
            document::CommitType::TEXT
        } else {
            document::CommitType::TEXT.union(document::CommitType::TIMES)
        };
        match self.doc.commit("karaoke timing", cmd, ct) {
            Ok(_) => {
                self.sync_after_editbox_timing_change();
                self.sync_grid_after_structural_edit();
                self.karaoke_sync_key = None;
                true
            }
            Err(err) => {
                self.record_dialog_error(err.to_string());
                false
            }
        }
    }

    #[inline]
    pub(crate) fn is_modal_picker_command(&self, cmd_id: &str) -> bool {
        let cmd_id = commands::canonicalize_command_id(cmd_id);
        match cmd_id {
            "subtitle/open"
            | "file/open"
            | "subtitle/open/charset"
            | "subtitle/open/video"
            | "subtitle/save/as"
            | "subtitle/second/open"
            | "subtitle/second/open_video" => true,
            "subtitle/save" | "file/save" => {
                let main_dirty = self.doc.is_dirty()
                    || (self.editbox.target_doc_slot == 0 && self.editbox.has_pending_time_edit())
                    || self
                        .karaoke
                        .as_ref()
                        .is_some_and(ui_audio::KaraokeTimingController::is_dirty);
                let second_dirty = self.file_menu.second_sub_dirty
                    || (self.editbox.target_doc_slot == 1 && self.editbox.has_pending_time_edit());
                let target_is_second = if self.editbox.target_doc_slot == 1 {
                    second_dirty || !main_dirty
                } else {
                    !main_dirty && second_dirty
                };
                if target_is_second {
                    !self.file_menu.second_sub_has_path
                } else {
                    self.doc.path().is_none()
                }
            }
            "subtitle/second/save" => !self.file_menu.second_sub_has_path,
            _ => false,
        }
    }

    #[inline]
    pub(crate) fn would_duplicate_modal_picker_command(&self, cmd_id: &str) -> bool {
        self.is_modal_picker_command(cmd_id)
            && self
                .pending_commands
                .iter()
                .any(|queued| self.is_modal_picker_command(queued))
    }

    pub(crate) fn push_pending_command_dedup(&mut self, cmd_id: &str) {
        if self.would_duplicate_modal_picker_command(cmd_id) {
            return;
        }
        self.pending_commands.push(cmd_id.to_owned());
    }

    /// Cleans up transient dialog caches/snapshots when closing the active dialog (`Cancel`/`[X]`/`Esc`).
    pub(crate) fn cleanup_active_dialog_on_close(&mut self) {
        self.cleanup_active_dialog_on_close_with_ctx(None);
    }

    /// Like [`Self::cleanup_active_dialog_on_close`], also clearing egui context focus-on-open
    /// tracking (`"hlouis_dialog_last_open"`) when `ctx` is available.
    pub(crate) fn cleanup_active_dialog_on_close_with_ctx(&mut self, ctx: Option<&egui::Context>) {
        let timecodes = self
            .loaded_timecodes
            .as_ref()
            .or_else(|| self.playback.as_ref().map(PlaybackController::timecodes));
        self.dialogs.cleanup_on_close(ctx, timecodes);
        match self.dialogs.open {
            Some(ActiveDialog::AttachmentConflicts) => self.pending_attachment_batch = None,
            Some(ActiveDialog::Export) => self.export_dialog.clear_status(),
            Some(ActiveDialog::SortLines) => self.sort_targets_second = false,
            Some(ActiveDialog::StyleManager | ActiveDialog::StyleEditor) => {
                self.second_sub_ui.style_editor_targets_second = false;
                self.style_manager.pending_delete = None;
            }
            Some(
                ActiveDialog::ShiftTimes
                | ActiveDialog::TimingPostProcessor
                | ActiveDialog::KanjiTimer
                | ActiveDialog::TransformFramerate
                | ActiveDialog::Find
                | ActiveDialog::FindReplace
                | ActiveDialog::SelectLines
                | ActiveDialog::Resample
                | ActiveDialog::StylingAssistant
                | ActiveDialog::TranslationAssistant
                | ActiveDialog::Properties
                | ActiveDialog::FontsCheck
                | ActiveDialog::JumpTo
                | ActiveDialog::Preferences
                | ActiveDialog::Hotkeys
                | ActiveDialog::MkvImport
                | ActiveDialog::CrashRecovery
                | ActiveDialog::MismatchPrompt
                | ActiveDialog::About
                | ActiveDialog::LogWindow
                | ActiveDialog::HlouisSelectByStyle
                | ActiveDialog::HlouisCleanWhitespace
                | ActiveDialog::KaraokeTemplater
                | ActiveDialog::TemplateDoctor
                | ActiveDialog::Attachments
                | ActiveDialog::ChooseEncoding
                | ActiveDialog::PasteOver
                | ActiveDialog::VideoDetails
                | ActiveDialog::DummyVideo
                | ActiveDialog::FrameCheck
                | ActiveDialog::AudioEqualizer
                | ActiveDialog::OpenAutosave
                | ActiveDialog::UpdateChecker
                | ActiveDialog::Help(_)
                | ActiveDialog::UnsavedChangesPrompt
                | ActiveDialog::AutomationManager
                | ActiveDialog::AutomationLuaDialog
                | ActiveDialog::FadeWorks
                | ActiveDialog::BlurGlow
                | ActiveDialog::MotionTracker
                | ActiveDialog::ClipShape
                | ActiveDialog::SvgImport
                | ActiveDialog::ChooseAudioTrack
                | ActiveDialog::CustomAspectRatio
                | ActiveDialog::LossyEncodingPrompt,
            )
            | None => {}
        }
    }

    /// Consumes and returns any queued "Import from script..." native browse request (`V02-NEW-02`).
    #[must_use]
    pub fn take_pending_style_import_browse(&mut self) -> bool {
        std::mem::take(&mut self.style_manager.pending_import_browse)
    }

    fn step_video_zoom_command(&mut self, zoom_in: bool) {
        if self.video.zoom_mode == ui_video::ZoomMode::Fit {
            let mut draw_w = self.video.last_video_rect.width();
            if draw_w <= 0.0
                && let Some(vr) = self.last_pane_rects.video
                && vr.width() > 0.0
                && vr.height() > 0.0
            {
                let left_w = self.video.left_toolbar_width.clamp(16.0, 36.0);
                let cw = (vr.width() - left_w).max(120.0);
                let ch = (vr.height()
                    - layout::VIDEO_PANEL_CHROME_H
                    - self.video.extra_subtoolbar_height())
                .max(72.0);
                let va = self.video.effective_display_aspect().max(0.01);
                let ba = cw / ch;
                draw_w = if ba > va { ch * va } else { cw };
            }
            if draw_w > 0.0 {
                let (base_1x_w, _) = self.video.draw_size_for_tenths(1000);
                let raw_scale = f64::from(draw_w) / f64::from(base_1x_w.max(1.0));
                self.video.zoom_tenths = if raw_scale > 1.01 && !zoom_in {
                    1000
                } else if raw_scale < 0.24 && zoom_in {
                    250
                } else {
                    #[allow(clippy::cast_sign_loss)]
                    let cur = (raw_scale.clamp(0.25, 1.0) * 1000.0).round() as u16;
                    ui_video::step_zoom_preset(cur.clamp(250, 1000), zoom_in)
                };
            } else {
                self.video.zoom_tenths =
                    ui_video::step_zoom_preset(self.video.zoom_tenths, zoom_in);
            }
        } else {
            self.video.zoom_tenths = ui_video::step_zoom_preset(self.video.zoom_tenths, zoom_in);
        }
        self.video.zoom_mode = ui_video::ZoomMode::Fixed;
        self.video_split = VideoSplit::Auto;
    }

    fn paint_perf_overlay(
        &mut self,
        ui: &Ui,
        bar_rect: Rect,
        status_h: f32,
        pal: &Palette,
        ppp: f32,
        now_ns: u64,
    ) -> f32 {
        let fg = rgba(pal.text_secondary);
        let font_size = (status_h - 1.5).clamp(7.5, 10.5);
        let ram_mib = self.host_memory_mib.filter(|v| v.is_finite() && *v >= 0.0);
        let has_ram = ram_mib.is_some();
        let need_text_refresh = self.cached_perf_overlay.galley.is_none()
            || has_ram != self.perf_last_has_ram
            || now_ns == 0
            || now_ns.saturating_sub(self.perf_last_text_ns) >= 250_000_000;
        let mut scratch = std::mem::take(&mut self.cached_perf_overlay.scratch);
        if need_text_refresh {
            self.perf_last_text_ns = now_ns;
            self.perf_last_has_ram = has_ram;
            let dt_ms = self.perf_ema_dt_ms.clamp(0.1, 2_000.0);
            let fps = (1_000.0 / dt_ms).clamp(0.0, 999.9);
            let mut fps_buf = [0u8; 20];
            let mut ms_buf = [0u8; 20];
            let fps_s = fmt_one_decimal(fps, &mut fps_buf);
            let ms_s = fmt_one_decimal(dt_ms, &mut ms_buf);
            scratch.clear();
            if let Some(ram) = ram_mib {
                #[allow(clippy::cast_sign_loss)]
                let rounded_rss = ram.min(1_048_576.0).round() as u32;
                let mut ram_buf = [0u8; 16];
                let ram_s = fmt_whole_u32(rounded_rss, &mut ram_buf);
                if !self.catalog.format_into(
                    "status-perf-overlay",
                    &[("fps", fps_s), ("ms", ms_s), ("ram", ram_s)],
                    &mut scratch,
                ) {
                    scratch.push_str("FPS ");
                    scratch.push_str(fps_s);
                    scratch.push_str(" · ");
                    scratch.push_str(ms_s);
                    scratch.push_str(" ms · RAM ");
                    scratch.push_str(ram_s);
                    scratch.push_str(" MB");
                }
            } else if !self.catalog.format_into(
                "status-perf-overlay-no-ram",
                &[("fps", fps_s), ("ms", ms_s)],
                &mut scratch,
            ) {
                scratch.push_str("FPS ");
                scratch.push_str(fps_s);
                scratch.push_str(" · ");
                scratch.push_str(ms_s);
                scratch.push_str(" ms");
            }
        }
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for &b in scratch.as_bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        h ^= (scratch.len() as u64).rotate_left(32);
        let epoch = self.cached_perf_overlay.epoch.sync(ui.ctx());
        let key = (h, font_size.to_bits(), ppp.to_bits(), fg, epoch);
        let rebuild = self.cached_perf_overlay.key != Some(key)
            || self
                .cached_perf_overlay
                .galley
                .as_ref()
                .is_none_or(|g| g.job.text != scratch);
        if rebuild {
            let mut font_id = egui::TextStyle::Small.resolve(ui.style());
            font_id.size = font_size;
            let g = ui.fonts_mut(|f| f.layout_no_wrap(scratch.clone(), font_id, fg));
            self.cached_perf_overlay.galley = Some(g);
            self.cached_perf_overlay.key = Some(key);
        }
        self.cached_perf_overlay.scratch = scratch;
        if let Some(ref g) = self.cached_perf_overlay.galley {
            let gx = (bar_rect.right() - 6.0 - g.size().x).max(bar_rect.left() + 6.0);
            let gy = bar_rect.center().y - g.size().y * 0.5;
            ui.painter()
                .with_clip_rect(bar_rect)
                .galley(Pos2::new(gx, gy), Arc::clone(g), fg);
            return gx;
        }
        bar_rect.right()
    }

    /// Returns whether the document contains at least one `template` or `mixin` comment row,
    /// cached by document commit ID for O(1) menu queries.
    pub fn has_karaoke_templates(&mut self) -> bool {
        dialogs_dispatch::has_karaoke_templates_cached(&self.doc, &mut self.kara_tpl_cache)
    }

    /// Returns whether `Automation -> Automatic karaoke lead-in` can operate on the current
    /// document and selection (zero heap allocations).
    #[must_use]
    pub fn can_run_auto_leadin(&self) -> bool {
        hlouis_tools::can_run_auto_leadin(self.doc.script(), self.doc.selection())
    }

    fn effective_video_fps(&self) -> f64 {
        let tc = self
            .loaded_timecodes
            .as_ref()
            .or_else(|| self.playback.as_ref().map(PlaybackController::timecodes));
        if let Some(tc) = tc {
            if let Some((num, den)) = tc.cfr_rational() {
                (num as f64) / (den.max(1) as f64)
            } else {
                let d = (tc.frame_to_time_ms(1, keyframes::TimeType::Exact)
                    - tc.frame_to_time_ms(0, keyframes::TimeType::Exact))
                .max(1) as f64;
                1_000.0 / d
            }
        } else {
            24_000.0 / 1_001.0
        }
    }

    /// Synchronizes `grid.model`'s active row and selection back to `doc` when a filter/line-class
    /// update moved Grid selection off hidden rows (zero allocations when already aligned, B13/B38).
    pub fn sync_diverged_grid_selection_to_doc(&mut self) -> bool {
        let selection_diverged = self.grid.model.active_row() != self.doc.active_line()
            || self.grid.model.selected_count() != self.doc.selection().len()
            || self
                .doc
                .selection()
                .iter()
                .any(|&r| !self.grid.model.is_selected(r));
        if selection_diverged {
            let grid_active = self.grid.model.active_row();
            let grid_sel = self.grid.model.selected_indices();
            self.doc.set_selection(grid_active, &grid_sel);
            self.editbox.invalidate_cache();
            true
        } else {
            false
        }
    }

    /// Intersects `doc`'s selection/active line with `grid.model.visible_slice()` when a filter
    /// or fold hides rows, keeping `doc` and `grid.model` identically aligned on visible rows.
    pub fn prune_and_sync_selection_to_visible(&mut self) {
        let prev_active = self.doc.active_line();
        let prev_sel = self.doc.selection();
        if prev_active.is_none() && prev_sel.is_empty() {
            self.grid.model.set_selection(None, &[]);
            return;
        }
        if let Some(vis) = self.grid.model.visible_slice() {
            let mut kept: Vec<usize> = prev_sel
                .iter()
                .copied()
                .filter(|r| vis.binary_search(r).is_ok())
                .collect();
            kept.sort_unstable();
            kept.dedup();
            let next_active = prev_active
                .filter(|a| vis.binary_search(a).is_ok())
                .or_else(|| kept.first().copied())
                .or_else(|| {
                    if vis.is_empty() {
                        None
                    } else if let Some(prev_a) = prev_active {
                        let pos = vis.partition_point(|&r| r < prev_a);
                        if pos == 0 {
                            Some(vis[0])
                        } else if pos >= vis.len() {
                            Some(vis[vis.len() - 1])
                        } else {
                            let p = vis[pos - 1];
                            let n = vis[pos];
                            Some(if prev_a - p <= n - prev_a { p } else { n })
                        }
                    } else {
                        Some(vis[0])
                    }
                });
            if let Some(a) = next_active
                && kept.binary_search(&a).is_err()
            {
                kept.push(a);
                kept.sort_unstable();
            }
            if next_active != prev_active || kept.as_slice() != prev_sel {
                self.doc.set_selection(next_active, &kept);
            }
        }
        self.grid
            .model
            .set_selection(self.doc.active_line(), self.doc.selection());
    }

    pub(crate) fn sync_grid_after_structural_edit(&mut self) {
        self.grid.sync_from_script(self.doc.script());
        self.grid
            .model
            .set_folds(ass_core::extract_folds(self.doc.script()));
        if self.grid.filter.is_active() {
            self.grid.apply_quick_filter_with_text_override(
                self.doc.script(),
                self.doc.amended_text_line(),
            );
        }
        self.prune_and_sync_selection_to_visible();
        self.editbox.invalidate_cache();
    }

    fn toggle_inline_style_tag(&mut self, cmd_id: &str) {
        let _ = self.doc.flush_amend();
        let Some(active) = self.doc.active_line() else {
            return;
        };
        let Some((cmd, sel_start, sel_end, after_char)) = build_inline_style_tag_edit(
            self.doc.script(),
            active,
            cmd_id,
            self.editbox.last_sel_start_byte,
            self.editbox.last_sel_end_byte,
        ) else {
            return;
        };
        if self
            .doc
            .commit("toggle style tag", cmd, document::CommitType::TEXT)
            .is_ok()
        {
            self.editbox.last_sel_start_byte = sel_start;
            self.editbox.last_sel_end_byte = sel_end;
            self.editbox.last_cursor_byte = sel_end;
            self.editbox.set_cursor_char_index(Some(after_char));
            self.editbox.invalidate_cache();
            if let Some(ev) = self
                .doc
                .script()
                .events_section()
                .and_then(|s| s.get_event(active))
            {
                let eff = self
                    .doc
                    .effective_event_text(active)
                    .unwrap_or_else(|| ev.text());
                self.grid.sync_row_text_only(active, ev, eff);
            }
        }
    }

    fn adjust_selected_line_length_cs(&mut self, delta_cs: i64) {
        let _ = self.doc.flush_amend();
        let sel = self.doc.selection();
        let active = self.doc.active_line();
        let indices: &[usize] = if !sel.is_empty() {
            sel
        } else if let Some(ref a) = active {
            std::slice::from_ref(a)
        } else {
            &[]
        };
        let Some(cmd) = build_adjust_length_cmd(self.doc.script(), indices, delta_cs) else {
            return;
        };
        if self
            .doc
            .commit("adjust line length", cmd, document::CommitType::TIMES)
            .is_ok()
        {
            self.sync_grid_after_structural_edit();
            self.sync_audio_selection_on_undo_redo();
        }
    }
}

/// Builds an atomic [`ass_core::EditCommand::ModifyEventText`] toggling `\b`/`\i`/`\u`/`\s`
/// on `index` inside `script`, returning `(command, new_sel_start, new_sel_end, after_char)`.
#[must_use]
pub fn build_inline_style_tag_edit(
    script: &ScriptFile,
    index: usize,
    cmd_id: &str,
    sel_start_byte: usize,
    sel_end_byte: usize,
) -> Option<(ass_core::EditCommand, usize, usize, usize)> {
    let styles: Vec<ass_core::AssStyle> = script.styles().cloned().collect();
    let ev = script.events_section().and_then(|s| s.get_event(index))?;
    let before = ev.text().to_owned();
    let style_name = ev.style().to_owned();
    let sel = edit_box_ops::TextSelection::clamped(sel_start_byte, sel_end_byte, &before);
    let res = match cmd_id {
        "edit/style/bold" => edit_box_ops::toggle_bold(&before, sel, &style_name, &styles),
        "edit/style/italic" => edit_box_ops::toggle_italic(&before, sel, &style_name, &styles),
        "edit/style/underline" => {
            edit_box_ops::toggle_underline(&before, sel, &style_name, &styles)
        }
        "edit/style/strikeout" => {
            edit_box_ops::toggle_strikeout(&before, sel, &style_name, &styles)
        }
        "edit/font" => {
            let font_name = styles
                .iter()
                .find(|st| st.name().eq_ignore_ascii_case(&style_name))
                .map_or("Arial", ass_core::AssStyle::fontname)
                .to_owned();
            edit_box_ops::set_tag_with_styles(&before, sel, "fn", &font_name, &styles)
        }
        _ => return None,
    };
    if res.text == before {
        return None;
    }
    let after_char = res.text[..res.selection.end.min(res.text.len())]
        .chars()
        .count();
    let cmd = ass_core::EditCommand::ModifyEventText {
        index,
        before,
        after: res.text,
    };
    Some((cmd, res.selection.start, res.selection.end, after_char))
}

/// Builds an atomic [`ass_core::EditCommand::ModifyEventText`] applying one of the four ASS
/// colour override channels (`\1c`..`\4c`) from `colour_swatches` (`Opus #22`).
#[must_use]
pub fn build_inline_color_tag_edit(
    script: &ScriptFile,
    index: usize,
    cmd_id: &str,
    colour_swatches: [egui::Color32; 4],
    sel_start_byte: usize,
    sel_end_byte: usize,
) -> Option<(ass_core::EditCommand, usize, usize, usize)> {
    let (idx, channel) = match cmd_id {
        "edit/color/primary" => (0usize, 1u8),
        "edit/color/secondary" => (1, 2),
        "edit/color/outline" => (2, 3),
        "edit/color/shadow" => (3, 4),
        _ => return None,
    };
    let styles: Vec<ass_core::AssStyle> = script.styles().cloned().collect();
    let ev = script.events_section().and_then(|s| s.get_event(index))?;
    let before = ev.text().to_owned();
    let sel = edit_box_ops::TextSelection::clamped(sel_start_byte, sel_end_byte, &before);
    let sw = colour_swatches[idx];
    let res =
        edit_box_ops::set_color_with_styles(&before, sel, channel, sw.r(), sw.g(), sw.b(), &styles)
            .ok()?;
    if res.text == before {
        return None;
    }
    let after_char = res.text[..res.selection.end.min(res.text.len())]
        .chars()
        .count();
    let cmd = ass_core::EditCommand::ModifyEventText {
        index,
        before,
        after: res.text,
    };
    Some((cmd, res.selection.start, res.selection.end, after_char))
}

/// Builds an atomic [`ass_core::EditCommand::ModifyEventTimes`] adjusting line durations by
/// `delta_cs` centiseconds across `indices` (clamped at start time).
#[must_use]
pub fn build_adjust_length_cmd(
    script: &ScriptFile,
    indices: &[usize],
    delta_cs: i64,
) -> Option<ass_core::EditCommand> {
    let sec = script.events_section()?;
    let mut changes = Vec::new();
    for &idx in indices {
        if let Some(ev) = sec.get_event(idx) {
            let start = ev.start().as_cs();
            let old_end = ev.end().as_cs();
            let new_end = u32::try_from((i64::from(old_end) + delta_cs).max(i64::from(start)))
                .unwrap_or(start);
            if new_end != old_end {
                changes.push(ass_core::EventTimeChange {
                    index: idx,
                    before_start: ev.start(),
                    before_end: ev.end(),
                    after_start: ev.start(),
                    after_end: ass_core::AssTime::from_cs(new_end),
                });
            }
        }
    }
    (!changes.is_empty()).then_some(ass_core::EditCommand::ModifyEventTimes(changes))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TextInputFocus {
    None,
    EditBox,
    EditBoxField,
    QuickFilter,
    OtherText,
}

const fn str_fnv_hash(s: &str) -> u64 {
    let bytes = s.as_bytes();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut i = 0;
    while i < bytes.len() {
        h ^= bytes[i] as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
        i += 1;
    }
    h ^ ((bytes.len() as u64).rotate_left(32))
}

const fn is_numpad_key_chord(chord: KeyChord) -> bool {
    let code = chord.raw_code() & 0xFFFF;
    code >= 300 && code <= 315
}

#[inline]
const fn mix_palette_rgb(a: theme::Rgba8, b: theme::Rgba8, num: u16, den: u16) -> egui::Color32 {
    let inv = den.saturating_sub(num);
    let safe_den = if den == 0 { 1 } else { den };
    egui::Color32::from_rgb(
        ((a.r as u16 * inv + b.r as u16 * num) / safe_den) as u8,
        ((a.g as u16 * inv + b.g as u16 * num) / safe_den) as u8,
        ((a.b as u16 * inv + b.b as u16 * num) / safe_den) as u8,
    )
}

fn push_panel_perimeter_frames(
    out: &mut Vec<egui::Shape>,
    rects: &LastPaneRects,
    pal: &Palette,
    ppp: f32,
) {
    let safe_ppp = if ppp.is_finite() {
        ppp.clamp(0.5, 8.0)
    } else {
        1.0
    };
    let frame_col = mix_palette_rgb(pal.border, pal.text_secondary, 1, 4);
    let frame_stroke = Stroke::new(1.0 / safe_ppp, frame_col);
    let half = 0.5 / safe_ppp;
    let ws = rects.workspace;
    let eps = 0.75;
    for (pane_rect, is_grid) in [
        (rects.video, false),
        (rects.audio, false),
        (rects.edit_box, false),
        (rects.grid, true),
    ] {
        let Some(r) = pane_rect else {
            continue;
        };
        if r.width() <= 0.0 || r.height() <= 0.0 {
            continue;
        }
        let top_y = ui_theme::snap_px(r.top() + half, safe_ppp);
        let bot_y = ui_theme::snap_px(r.bottom() - half, safe_ppp);
        let left_x = ui_theme::snap_px(r.left() + half, safe_ppp);
        let right_x = ui_theme::snap_px(r.right() - half, safe_ppp);

        // Top edge inside the workspace panel; skip when flush with `ws.top()` because
        // `hlouis_top_chrome` already strokes the separator directly above (`BUG-S1-5`).
        if (r.top() - ws.top()).abs() > eps {
            out.push(egui::Shape::line_segment(
                [Pos2::new(r.left(), top_y), Pos2::new(r.right(), top_y)],
                frame_stroke,
            ));
        }
        // Never stroke outer left/right/bottom app edges touching `workspace` (`W17-08`),
        // and never stroke `rects.grid`'s bottom edge (`W17-09`).
        if !is_grid && (r.bottom() - ws.bottom()).abs() > eps {
            out.push(egui::Shape::line_segment(
                [Pos2::new(r.left(), bot_y), Pos2::new(r.right(), bot_y)],
                frame_stroke,
            ));
        }
        if (r.left() - ws.left()).abs() > eps {
            out.push(egui::Shape::line_segment(
                [Pos2::new(left_x, r.top()), Pos2::new(left_x, r.bottom())],
                frame_stroke,
            ));
        }
        if (r.right() - ws.right()).abs() > eps {
            out.push(egui::Shape::line_segment(
                [Pos2::new(right_x, r.top()), Pos2::new(right_x, r.bottom())],
                frame_stroke,
            ));
        }
    }
}

fn push_tactile_sash_splitter(
    out: &mut Vec<egui::Shape>,
    rect: Rect,
    horizontal: bool,
    active: bool,
    pal: &Palette,
    ppp: f32,
) {
    let safe_ppp = if ppp.is_finite() {
        ppp.clamp(0.5, 8.0)
    } else {
        1.0
    };
    let channel_bg = if active {
        mix_palette_rgb(pal.hover, pal.focus_ring, 3, 20)
    } else {
        mix_palette_rgb(pal.window_bg, pal.border, 2, 5)
    };
    out.push(egui::Shape::rect_filled(rect, 0.0, channel_bg));

    let edge_col = if active {
        mix_palette_rgb(pal.border, pal.focus_ring, 1, 2)
    } else {
        mix_palette_rgb(pal.border, pal.text_secondary, 1, 4)
    };
    let edge_stroke = Stroke::new(1.0 / safe_ppp, edge_col);
    if horizontal {
        let top = ui_theme::snap_px(rect.top(), safe_ppp);
        let bot = ui_theme::snap_px(rect.bottom() - 1.0 / safe_ppp, safe_ppp);
        out.push(egui::Shape::line_segment(
            [Pos2::new(rect.left(), top), Pos2::new(rect.right(), top)],
            edge_stroke,
        ));
        out.push(egui::Shape::line_segment(
            [Pos2::new(rect.left(), bot), Pos2::new(rect.right(), bot)],
            edge_stroke,
        ));
    } else {
        let left = ui_theme::snap_px(rect.left(), safe_ppp);
        let right = ui_theme::snap_px(rect.right() - 1.0 / safe_ppp, safe_ppp);
        out.push(egui::Shape::line_segment(
            [Pos2::new(left, rect.top()), Pos2::new(left, rect.bottom())],
            edge_stroke,
        ));
        out.push(egui::Shape::line_segment(
            [
                Pos2::new(right, rect.top()),
                Pos2::new(right, rect.bottom()),
            ],
            edge_stroke,
        ));
    }
}

const fn is_non_printable_always_key(
    chord: KeyChord,
    raw_key: Option<(egui::Modifiers, Key)>,
) -> bool {
    if is_numpad_key_chord(chord) {
        return true;
    }
    if let Some((_, key)) = raw_key {
        return matches!(
            key,
            Key::F1
                | Key::F2
                | Key::F3
                | Key::F4
                | Key::F5
                | Key::F6
                | Key::F7
                | Key::F8
                | Key::F9
                | Key::F10
                | Key::F11
                | Key::F12
        );
    }
    false
}
