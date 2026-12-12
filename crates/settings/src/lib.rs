//! Typed application preferences model covering Aegisub 3.5.1 preference pages plus
//! `hlouis-sub-edit` additions (theme / Eye Comfort strength & schedule, performance overlay,
//! layout, playback speed, and 10-band audio equalizer), with JSON schema versioning/migrations,
//! validation & clamping, unknown-key preservation, `aegisub-config` import, and key-based
//! change notifications.
//!
//! Mirrors Aegisub `src/preferences.cpp` and `src/libresrc/default_config.json`.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use aegisub_config::ImportedSettings;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use thiserror::Error;

mod fast_load;
mod fast_save;
mod persistence;
pub use persistence::merge_settings_file;

/// Current JSON schema version for `settings.json`.
pub const CURRENT_SCHEMA_VERSION: u32 = 4;

/// Supported discrete playback speed multipliers (`0.25x` .. `4.0x`).
pub const PLAYBACK_SPEED_STEPS: [f64; 9] = [0.25, 0.5, 0.75, 1.0, 1.25, 1.5, 2.0, 3.0, 4.0];

/// Minimum equalizer band gain in decibels.
pub const AUDIO_EQ_MIN_DB: f32 = -12.0;
/// Maximum equalizer band gain in decibels.
pub const AUDIO_EQ_MAX_DB: f32 = 12.0;

/// Snaps `speed` to the nearest allowed playback speed step in [`PLAYBACK_SPEED_STEPS`].
/// Non-finite values fall back to `1.0`.
#[must_use]
pub fn snap_playback_speed(speed: f64) -> f64 {
    if !speed.is_finite() {
        return 1.0;
    }
    let mut best = PLAYBACK_SPEED_STEPS[0];
    let mut best_dist = (speed - best).abs();
    for &step in &PLAYBACK_SPEED_STEPS[1..] {
        let dist = (speed - step).abs();
        if dist < best_dist {
            best = step;
            best_dist = dist;
        }
    }
    best
}

/// Steps playback speed up by one discrete step (clamped at `4.0`).
#[must_use]
pub fn step_playback_speed_up(speed: f64) -> f64 {
    let snapped = snap_playback_speed(speed);
    for &step in &PLAYBACK_SPEED_STEPS {
        if step > snapped + 1e-6 {
            return step;
        }
    }
    PLAYBACK_SPEED_STEPS[PLAYBACK_SPEED_STEPS.len() - 1]
}

/// Steps playback speed down by one discrete step (clamped at `0.25`).
#[must_use]
pub fn step_playback_speed_down(speed: f64) -> f64 {
    let snapped = snap_playback_speed(speed);
    for &step in PLAYBACK_SPEED_STEPS.iter().rev() {
        if step < snapped - 1e-6 {
            return step;
        }
    }
    PLAYBACK_SPEED_STEPS[0]
}

/// User-saved 10-band graphic equalizer profile.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioEqProfile {
    pub name: String,
    pub bands_db: [f32; 10],
}

/// Errors returned by `settings`.
#[derive(Debug, Error)]
pub enum SettingsError {
    /// JSON serialization or deserialization failure.
    #[error("settings JSON error: {0}")]
    Json(#[from] serde_json::Error),
    /// Filesystem I/O failure.
    #[error("settings I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Top-level theme mode preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ThemeMode {
    System,
    #[default]
    Light,
    Dark,
    EyeComfortLight,
    EyeComfortDark,
    AquaSplash,
    EyeComfortAquaSplash,
}

/// Policy for automatically loading linked media files referenced by a subtitle script.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum LinkedFilesMode {
    Never,
    #[default]
    Ask,
    Always,
}

impl LinkedFilesMode {
    /// Returns `true` when `mode` is [`Self::Ask`] (used with `serde(skip_serializing_if)`).
    #[must_use]
    pub const fn is_ask(mode: &Self) -> bool {
        matches!(mode, Self::Ask)
    }
}

/// General preference page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralPrefs {
    pub language: String,
    pub check_for_updates: bool,
    pub max_recent_files: u32,
    pub undo_levels: u32,
    /// Maximum undo/redo history memory in MiB (default 256 MiB; always retains last N steps).
    pub undo_memory_mb: u32,
    /// Save automatically on close when the script already has a file path (untitled still asks).
    pub save_on_close: bool,
    /// Policy for autoloading linked video/audio/keyframe/timecode files (`Never` / `Ask` / `Always`).
    #[serde(skip_serializing_if = "LinkedFilesMode::is_ask")]
    pub autoload_linked_files: LinkedFilesMode,
    /// Persist active UI state inside `[Aegisub Project Garbage]` when saving ASS scripts.
    #[serde(skip_serializing_if = "is_true")]
    pub save_ui_state_in_script: bool,
}

/// Minimum number of recent files kept across file-menu & media MRU lists.
pub const MIN_RECENT_FILES: u32 = 1;
/// Maximum number of recent files kept across file-menu & media MRU lists (`Opus-#10`).
pub const MAX_RECENT_FILES: u32 = 64;
/// Minimum autosave interval in seconds (`settings::validate_and_clamp` & `ui-preferences`).
pub const MIN_AUTOSAVE_INTERVAL_SECS: u32 = 5;
/// Maximum autosave interval in seconds.
pub const MAX_AUTOSAVE_INTERVAL_SECS: u32 = 3600;
/// Minimum retained autosave generations per document.
pub const MIN_AUTOSAVE_KEEP: u32 = 1;
/// Maximum retained autosave generations per document.
pub const MAX_AUTOSAVE_KEEP: u32 = 200;
/// Maximum autosave retention age in days (`0` disables age-based pruning).
pub const MAX_AUTOSAVE_AGE_DAYS: u32 = 3650;
/// Minimum video zoom in tenths of a percent (`25.0%`; `12.5%` / `125` removed in W16).
pub const MIN_VIDEO_ZOOM_TENTHS: u16 = 250;
/// Maximum video zoom in tenths of a percent (`100.0%` locked owner ceiling).
pub const MAX_VIDEO_ZOOM_TENTHS: u16 = 1000;

impl GeneralPrefs {
    /// Returns [`Self::max_recent_files`] clamped into `[MIN_RECENT_FILES, MAX_RECENT_FILES]` (`1..=64`).
    #[must_use]
    pub const fn clamped_max_recent_files(&self) -> usize {
        let v = if self.max_recent_files < MIN_RECENT_FILES {
            MIN_RECENT_FILES
        } else if self.max_recent_files > MAX_RECENT_FILES {
            MAX_RECENT_FILES
        } else {
            self.max_recent_files
        };
        v as usize
    }
}

impl Default for GeneralPrefs {
    fn default() -> Self {
        Self {
            language: "en_US".to_owned(),
            check_for_updates: true,
            max_recent_files: 10,
            undo_levels: 200,
            undo_memory_mb: 256,
            save_on_close: true,
            autoload_linked_files: LinkedFilesMode::Ask,
            save_ui_state_in_script: true,
        }
    }
}

/// Appearance & Eye Comfort preference page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppearancePrefs {
    pub theme_mode: ThemeMode,
    pub eye_comfort_strength: u8,
    pub eye_comfort_schedule_enabled: bool,
    /// Schedule start in minutes from midnight (default 20:00 = 1200).
    pub eye_comfort_from_min: u16,
    /// Schedule end in minutes from midnight (default 06:00 = 360).
    pub eye_comfort_to_min: u16,
    pub show_performance_overlay: bool,
    pub grid_font_face: String,
    pub grid_font_size: u32,
    pub edit_box_font_face: String,
    pub edit_box_font_size: u32,
}

impl Default for AppearancePrefs {
    fn default() -> Self {
        Self {
            theme_mode: ThemeMode::Light,
            eye_comfort_strength: 60,
            eye_comfort_schedule_enabled: false,
            eye_comfort_from_min: 1200,
            eye_comfort_to_min: 360,
            show_performance_overlay: false,
            grid_font_face: "HLouis Sans".to_owned(),
            grid_font_size: 9,
            edit_box_font_face: "HLouis Sans".to_owned(),
            edit_box_font_size: 11,
        }
    }
}

/// Visual marker drawn in the subtitle grid where an override `{...}` block was hidden.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum HiddenTagMarker {
    /// Hollow vector circle (~0.55x cap height, theme text colour at ~70% alpha), one per override
    /// block (default, matching Aegisub).
    #[default]
    AegisubCircle,
    /// Small low-contrast vector dot.
    SmallDot,
    /// Compact low-contrast vector sun (Aegisub style).
    AegisubSun,
    /// Do not draw any marker for hidden override blocks.
    None,
}

/// Interface & grid preference page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[allow(clippy::struct_excessive_bools)]
pub struct InterfacePrefs {
    pub show_toolbar: bool,
    pub show_video: bool,
    pub show_audio: bool,
    pub hide_overrides_mode: u8,
    pub hidden_tag_marker: HiddenTagMarker,
    pub hide_karaoke_only_markers: bool,
    pub show_col_layer: bool,
    pub show_col_actor: bool,
    pub show_col_effect: bool,
    pub show_col_margins: bool,
    pub show_col_cps: bool,
    pub grid_header_color: Option<[u8; 4]>,
    pub grid_line_num_color: Option<[u8; 4]>,
    #[serde(skip_serializing_if = "is_true")]
    pub enable_call_tips: bool,
    #[serde(skip_serializing_if = "is_true")]
    pub overwrite_time_boxes: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub shift_enter_adds_soft_break: bool,
    #[serde(skip_serializing_if = "is_true")]
    pub enable_syntax_highlighting: bool,
    #[serde(skip_serializing_if = "is_true")]
    pub skip_whitespace_translation: bool,
    #[serde(skip_serializing_if = "is_u32_40")]
    pub max_chars_per_line: u32,
    #[serde(skip_serializing_if = "is_u32_16")]
    pub cps_warn_threshold: u32,
    #[serde(skip_serializing_if = "is_u32_25")]
    pub cps_error_threshold: u32,
    #[serde(skip_serializing_if = "is_true")]
    pub ignore_whitespace: bool,
    #[serde(skip_serializing_if = "is_true")]
    pub ignore_punctuation: bool,
    #[serde(skip_serializing_if = "is_true")]
    pub highlight_visible_subtitles: bool,
}

impl Default for InterfacePrefs {
    fn default() -> Self {
        Self {
            show_toolbar: true,
            show_video: true,
            show_audio: true,
            hide_overrides_mode: 1,
            hidden_tag_marker: HiddenTagMarker::AegisubCircle,
            hide_karaoke_only_markers: false,
            show_col_layer: true,
            show_col_actor: true,
            show_col_effect: true,
            show_col_margins: true,
            show_col_cps: true,
            grid_header_color: Some([165, 207, 231, 255]),
            grid_line_num_color: Some([196, 236, 201, 255]),
            enable_call_tips: true,
            overwrite_time_boxes: true,
            shift_enter_adds_soft_break: false,
            enable_syntax_highlighting: true,
            skip_whitespace_translation: true,
            max_chars_per_line: 40,
            cps_warn_threshold: 16,
            cps_error_threshold: 25,
            ignore_whitespace: true,
            ignore_punctuation: true,
            highlight_visible_subtitles: true,
        }
    }
}

/// Spatial audio rendering engine preference for multi-channel (`>= 2` ch) playback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SpatialSoundMode {
    /// Uses Windows Spatial Audio (`ISpatialAudioClient`: Dolby Atmos / Windows Sonic) when
    /// active in Windows settings, and transparently engages pure-Rust `HLouis` Spatial Sound
    /// when Windows Spatial Sound is off or unavailable.
    #[default]
    Auto,
    /// Forces Windows OS Spatial Audio (`ISpatialAudioClient`) with calibrated WASAPI fallback.
    System,
    /// Always renders through pure-Rust 6-stage `HLouis` Spatial Sound binaural DSP.
    HLouis,
    /// Disables spatial sound rendering (`CalibratedSurroundDownmix` for surround, `1.0` unity
    /// pass-through for stereo/mono).
    Off,
}

impl SpatialSoundMode {
    /// Returns `true` when `mode` is [`Self::Auto`] (used with `serde(skip_serializing_if)`).
    #[must_use]
    pub const fn is_auto(mode: &Self) -> bool {
        matches!(mode, Self::Auto)
    }
}

/// Audio preference page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[allow(clippy::struct_excessive_bools)]
pub struct AudioPrefs {
    pub provider: String,
    pub spectrum: bool,
    pub spectrum_quality: u8,
    /// 0 = Linear, 1 = Log, 2 = Mel-like frequency axis.
    pub spectrum_freq_scale: u8,
    pub spectrum_cutoff: i64,
    pub medusa_hotkeys: bool,
    pub auto_focus: bool,
    pub auto_commit: bool,
    pub lead_in_ms: i64,
    pub lead_out_ms: i64,
    pub cache_ram_mb: u32,
    pub auto_snap_keyframes: bool,
    pub snap_to_lines: bool,
    pub snap_distance_px: u32,
    /// Smart timing: snap newly inserted or untimed lines to the next speech segment via VAD.
    pub smart_timing: bool,
    /// Enable Windows spatial audio (Windows Sonic / Dolby Atmos) for surround tracks when available.
    pub spatial_audio: bool,
    /// Spectrum colour scheme (`0` = `IcyBlue` [default], `1` = Green, `2` = Perceptual, `3` = `ThemePalette`).
    #[serde(skip_serializing_if = "is_zero_u8")]
    pub spectrum_scheme: u8,
    /// Whether bare mouse wheel defaults to horizontal zoom instead of scroll.
    #[serde(skip_serializing_if = "is_false")]
    pub wheel_default_zoom: bool,
    /// Keep audio viewport locked to playback cursor while playing.
    #[serde(skip_serializing_if = "is_false")]
    pub lock_scroll_on_cursor: bool,
    /// Play brief audio snippet when stepping video frames.
    #[serde(skip_serializing_if = "is_false")]
    pub play_on_video_step: bool,
    /// Dragging left mouse button adjusts selection end time (Aegisub style).
    #[serde(skip_serializing_if = "is_true")]
    pub left_drag_moves_end: bool,
    /// Inactive lines overlay mode (`0` = None, `1` = Previous [default], `2` = `NextAndPrev`, `3` = All).
    #[serde(skip_serializing_if = "is_one_u8")]
    pub inactive_lines_mode: u8,
    /// Include commented lines when rendering inactive line boundaries.
    #[serde(skip_serializing_if = "is_false")]
    pub include_commented_inactive: bool,
    /// Draw video keyframe lines in dialogue mode.
    #[serde(skip_serializing_if = "is_true")]
    pub draw_keyframes_dialogue: bool,
    /// Draw video keyframe lines in karaoke mode.
    #[serde(skip_serializing_if = "is_true")]
    pub draw_keyframes_karaoke: bool,
    /// Draw hovered cursor time label on the audio canvas.
    #[serde(skip_serializing_if = "is_true")]
    pub draw_cursor_time: bool,
    /// Draw current video frame position line on the audio canvas.
    #[serde(skip_serializing_if = "is_true")]
    pub draw_video_position: bool,
    /// Preferred spatial audio rendering engine mode (`Auto`, `System`, `HLouis`, or `Off`).
    #[serde(default, skip_serializing_if = "SpatialSoundMode::is_auto")]
    pub spatial_mode: SpatialSoundMode,
}

impl AudioPrefs {
    /// Returns the effective [`SpatialSoundMode`], treating legacy `spatial_audio: false` with
    /// default `Auto` as [`SpatialSoundMode::Off`].
    #[must_use]
    pub const fn effective_spatial_mode(&self) -> SpatialSoundMode {
        if !self.spatial_audio && matches!(self.spatial_mode, SpatialSoundMode::Auto) {
            SpatialSoundMode::Off
        } else {
            self.spatial_mode
        }
    }

    /// Updates `spatial_mode` and synchronizes the legacy `spatial_audio` boolean toggle.
    pub const fn set_spatial_mode(&mut self, mode: SpatialSoundMode) {
        self.spatial_mode = mode;
        self.spatial_audio = !matches!(mode, SpatialSoundMode::Off);
    }
}

impl Default for AudioPrefs {
    fn default() -> Self {
        Self {
            provider: "BestSource".to_owned(),
            spectrum: true,
            spectrum_quality: 1,
            spectrum_freq_scale: 0,
            spectrum_cutoff: 0,
            medusa_hotkeys: false,
            auto_focus: true,
            auto_commit: true,
            lead_in_ms: 200,
            lead_out_ms: 300,
            cache_ram_mb: 512,
            auto_snap_keyframes: true,
            snap_to_lines: true,
            snap_distance_px: 10,
            smart_timing: true,
            spatial_audio: true,
            spectrum_scheme: 0,
            wheel_default_zoom: false,
            lock_scroll_on_cursor: false,
            play_on_video_step: false,
            left_drag_moves_end: true,
            inactive_lines_mode: 1,
            include_commented_inactive: false,
            draw_keyframes_dialogue: true,
            draw_keyframes_karaoke: true,
            draw_cursor_time: true,
            draw_video_position: true,
            spatial_mode: SpatialSoundMode::Auto,
        }
    }
}

/// HDR display tone-mapping / passthrough preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum HdrDisplayMode {
    #[default]
    Auto,
    HdrPassthrough,
    ToneMapSdr,
}

impl HdrDisplayMode {
    #[inline]
    #[must_use]
    pub const fn is_auto(&self) -> bool {
        matches!(self, Self::Auto)
    }
}

/// Video deinterlacing field-order mode preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum DeinterlaceMode {
    #[default]
    Off,
    TopFieldFirst,
    BottomFieldFirst,
    Auto,
}

impl DeinterlaceMode {
    #[inline]
    #[must_use]
    pub const fn is_off(&self) -> bool {
        matches!(self, Self::Off)
    }
}

/// Video preference page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[allow(clippy::struct_excessive_bools)]
pub struct VideoPrefs {
    pub provider: String,
    pub subtitle_provider: String,
    pub default_zoom_idx: u8,
    pub fast_jump_step: i64,
    pub check_script_res: u8,
    pub detached_video: bool,
    pub detached_video_x: i32,
    pub detached_video_y: i32,
    pub detached_video_w: u32,
    pub detached_video_h: u32,
    /// Opt-in idle-time pre-indexing of sibling video files in the same folder (default off).
    pub idle_preindex_siblings: bool,
    /// Persistent `BestSource` index cache size cap in MiB (default 2048 = 2 GiB).
    pub index_cache_max_mb: u64,
    /// Opt-in background scene-cut detection for progressive keyframe markers (default off).
    pub scene_detection: bool,
    /// In-memory decoded video frame cache budget in MiB (default 256).
    pub frame_cache_max_mb: u64,
    /// Automatically open audio from video when opening a video file.
    #[serde(skip_serializing_if = "is_true")]
    pub auto_open_audio: bool,
    /// Show keyframe ticks along the video seek slider.
    #[serde(skip_serializing_if = "is_true")]
    pub show_keyframes_slider: bool,
    /// Show visual typesetting tool overlays only while hovering the video viewport.
    #[serde(skip_serializing_if = "is_true")]
    pub visual_tools_on_hover_only: bool,
    /// Default output directory template for video snapshots (`"?video"` by default).
    #[serde(skip_serializing_if = "is_default_screenshot_path")]
    pub screenshot_path: String,
    /// Match newly created script resolution to the first opened video.
    #[serde(skip_serializing_if = "is_true")]
    pub use_first_video_res: bool,
    /// Default script `PlayResX` for new scripts (`1920` by default).
    #[serde(skip_serializing_if = "is_u32_1920")]
    pub default_res_x: u32,
    /// Default script `PlayResY` for new scripts (`1080` by default).
    #[serde(skip_serializing_if = "is_u32_1080")]
    pub default_res_y: u32,
    /// HDR display handling mode (`Auto` by default).
    #[serde(default, skip_serializing_if = "HdrDisplayMode::is_auto")]
    pub hdr_mode: HdrDisplayMode,
    /// Deinterlacing mode (`Off` by default).
    #[serde(default, skip_serializing_if = "DeinterlaceMode::is_off")]
    pub deinterlace_mode: DeinterlaceMode,
}

impl Default for VideoPrefs {
    fn default() -> Self {
        Self {
            provider: "BestSource".to_owned(),
            subtitle_provider: "libass".to_owned(),
            default_zoom_idx: 8,
            fast_jump_step: 6,
            check_script_res: 2,
            detached_video: false,
            detached_video_x: 80,
            detached_video_y: 80,
            detached_video_w: 854,
            detached_video_h: 480,
            idle_preindex_siblings: false,
            index_cache_max_mb: 2048,
            scene_detection: false,
            frame_cache_max_mb: 256,
            auto_open_audio: true,
            show_keyframes_slider: true,
            visual_tools_on_hover_only: true,
            screenshot_path: "?video".to_owned(),
            use_first_video_res: true,
            default_res_x: 1920,
            default_res_y: 1080,
            hdr_mode: HdrDisplayMode::Auto,
            deinterlace_mode: DeinterlaceMode::Off,
        }
    }
}

/// Timing & karaoke preference page.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
#[allow(clippy::struct_excessive_bools)]
pub struct TimingPrefs {
    pub default_duration_ms: i64,
    pub enable_lead_in: bool,
    pub enable_lead_out: bool,
    pub enable_adjacent: bool,
    pub enable_keyframe: bool,
    pub adjacent_threshold_ms: i64,
    pub adjacent_bias: f64,
    pub key_start_before: i64,
    pub key_start_after: i64,
    pub key_end_before: i64,
    pub key_end_after: i64,
}

impl Default for TimingPrefs {
    fn default() -> Self {
        Self {
            default_duration_ms: 3000,
            enable_lead_in: true,
            enable_lead_out: true,
            enable_adjacent: true,
            enable_keyframe: true,
            adjacent_threshold_ms: 300,
            adjacent_bias: 1.0,
            key_start_before: 6,
            key_start_after: 5,
            key_end_before: 15,
            key_end_after: 10,
        }
    }
}

/// Autosave & autobackup preference page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AutosavePrefs {
    pub enabled: bool,
    pub interval_seconds: u64,
    pub on_every_change: bool,
    pub backup_enabled: bool,
    pub keep_count: usize,
    /// Maximum age in days for retained autosave files (`0` = no age limit; default 14 days).
    #[serde(
        default = "default_max_age_days",
        skip_serializing_if = "is_default_max_age_days"
    )]
    pub max_age_days: u32,
}

#[inline]
const fn default_max_age_days() -> u32 {
    14
}

#[inline]
#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_default_max_age_days(v: &u32) -> bool {
    *v == 14
}

impl Default for AutosavePrefs {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_seconds: 30,
            on_every_change: false,
            backup_enabled: true,
            keep_count: 10,
            max_age_days: 14,
        }
    }
}

/// Paths preference page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PathsPrefs {
    pub autosave_dir: String,
    pub autobackup_dir: String,
    pub styles_catalog_dir: String,
}

impl Default for PathsPrefs {
    fn default() -> Self {
        Self {
            autosave_dir: "?user/autosave".to_owned(),
            autobackup_dir: "?user/autoback".to_owned(),
            styles_catalog_dir: "?user/catalog".to_owned(),
        }
    }
}

/// Spell-checker preferences (enabled toggle, default language, user dictionary, custom dict folder).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SpellcheckPrefs {
    pub enabled: bool,
    /// `"auto"`, `"vi"`, `"en"`, `"none"`, or a custom Hunspell code.
    pub language: String,
    /// Vietnamese tone-mark style: `"traditional"` (hòa, thủy), `"modern"` (hoà, thuỷ) or `"both"`.
    pub tone_style: String,
    /// Optional user directory containing additional Hunspell `.aff`/`.dic` files.
    pub dict_dir: Option<String>,
    /// Persistent per-user dictionary words.
    pub user_dictionary: Vec<String>,
}

impl Default for SpellcheckPrefs {
    fn default() -> Self {
        Self {
            enabled: true,
            language: "auto".to_owned(),
            tone_style: "traditional".to_owned(),
            dict_dir: None,
            user_dictionary: Vec::new(),
        }
    }
}

/// Automation 4 `.lua` macro and autoload script settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AutomationPrefs {
    /// Additional directories scanned for `.lua` autoload scripts.
    pub autoload_dirs: Vec<String>,
    /// Explicit `.lua` script paths loaded by user in Automation Manager.
    pub extra_scripts: Vec<String>,
    /// Minimum log level (`0..=5`, default `3`).
    pub trace_level: u8,
    /// Restrict dangerous stdlib APIs (`os.execute`, `io`, off-sandbox `include`).
    pub safe_sandbox: bool,
}

impl Default for AutomationPrefs {
    fn default() -> Self {
        Self {
            autoload_dirs: Vec::new(),
            extra_scripts: Vec::new(),
            trace_level: 3,
            safe_sandbox: true,
        }
    }
}

impl AutomationPrefs {
    /// Returns true if all fields match defaults (zero serialization overhead when unused).
    #[inline]
    #[must_use]
    pub fn is_default(&self) -> bool {
        self.autoload_dirs.is_empty()
            && self.extra_scripts.is_empty()
            && self.trace_level == 3
            && self.safe_sandbox
    }
}

/// Advanced preference page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AdvancedPrefs {
    pub worker_threads: u16,
    pub hardware_decode: bool,
    pub log_max_entries: usize,
}

impl Default for AdvancedPrefs {
    fn default() -> Self {
        Self {
            worker_threads: 0,
            hardware_decode: true,
            log_max_entries: 10_000,
        }
    }
}

/// Persisted custom workspace layout preset under [`UiStatePrefs::layout_presets`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedLayoutPreset {
    pub name: String,
    #[serde(default = "default_preset_mode")]
    pub mode: String,
    #[serde(default = "default_top_ratio")]
    pub top_height_ratio: f32,
    #[serde(default = "default_video_ratio")]
    pub video_width_ratio: f32,
    #[serde(default = "default_audio_ratio")]
    pub audio_height_ratio: f32,
    #[serde(default)]
    pub detached_video: bool,
}

fn default_preset_mode() -> String {
    "Full".to_owned()
}

const fn default_top_ratio() -> f32 {
    0.62
}

const fn default_video_ratio() -> f32 {
    0.52
}

const fn default_audio_ratio() -> f32 {
    0.52
}

/// Persisted UI workspace state (restored on start, debounced on change).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
#[allow(clippy::struct_excessive_bools)]
pub struct UiStatePrefs {
    pub audio_h_zoom_ms_per_px: f64,
    pub audio_v_zoom: f32,
    pub audio_volume: f32,
    pub audio_spectrum_mode: bool,
    pub top_height_ratio: f32,
    pub video_width_ratio: f32,
    pub audio_height_ratio: f32,
    pub video_zoom_fit: bool,
    pub video_zoom_tenths: u16,
    pub window_width: Option<f32>,
    pub window_height: Option<f32>,
    pub window_x: Option<f32>,
    pub window_y: Option<f32>,
    pub window_maximized: bool,
    /// Last-used options for shift times, TPP, resample, find/replace, select, and jump dialogs.
    pub dialogs_json: Option<String>,
    pub sort_key: String,
    pub sort_reverse: bool,
    pub sort_selected_only: bool,
    pub export_format: String,
    pub export_fps_enabled: bool,
    pub export_fps_mode: String,
    pub export_input_fps: f64,
    pub export_output_fps: f64,
    pub export_fps_reverse: bool,
    pub export_clean_enabled: bool,
    pub export_strip_garbage: bool,
    pub export_strip_extra_info: bool,
    pub export_strip_unused_styles: bool,
    pub export_strip_comments: bool,
    /// Map of subtitle file path -> last opened video file path (capped at 64 entries).
    pub recent_video_for_sub: std::collections::BTreeMap<String, String>,
    /// Map of subtitle file path -> last grid line filter (`"all"` / `"dialogue"` / `"karaoke"`).
    pub recent_line_filter_for_sub: std::collections::BTreeMap<String, String>,
    /// Persisted audio horizontal zoom slider value (`0.1..=24.0`); `None` migrates from `audio_h_zoom_ms_per_px`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_h_zoom: Option<f32>,
    /// Persisted audio link vertical-zoom-to-volume toggle (defaults to `true`, matching Aegisub and `AudioPanelState::default`).
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub audio_link_zoom_volume: bool,
    /// Persisted subtitle grid column widths (`12` columns); `None` uses default widths.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grid_column_widths: Option<[f32; 12]>,
    /// Persisted layout view mode (`"Full"`, `"VideoAndSubs"`, `"AudioAndSubs"`, `"SubsOnly"`, or `""` for default `"Full"`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub layout_view_mode: String,
    /// Most recently opened video files (MRU, max 10, newest first).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_videos: Vec<String>,
    /// Most recently opened external timecodes files (MRU, max 10, newest first).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_timecodes: Vec<String>,
    /// Most recently opened external keyframes files (MRU, max 10, newest first).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_keyframes: Vec<String>,
    /// Most recently opened audio files (MRU, max 10, newest first).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_audios: Vec<String>,
    /// User-saved custom layout presets (`View -> Layout Presets`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub layout_presets: Vec<SavedLayoutPreset>,
    /// Remembered secondary subtitle state keyed by normalized primary subtitle path (`#157`).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub second_sub_per_file: std::collections::BTreeMap<String, SecondSubFilePrefs>,
    /// Least-to-most recently used order for [`Self::recent_video_for_sub`] (oldest first, newest last).
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        rename = "_recent_video_for_sub_mru"
    )]
    pub recent_video_for_sub_mru: Vec<String>,
    /// Least-to-most recently used order for [`Self::recent_line_filter_for_sub`] (oldest first, newest last).
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        rename = "_recent_line_filter_for_sub_mru"
    )]
    pub recent_line_filter_for_sub_mru: Vec<String>,
    /// Least-to-most recently used order for [`Self::second_sub_per_file`] (oldest first, newest last).
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        rename = "_second_sub_per_file_mru"
    )]
    pub second_sub_per_file_mru: Vec<String>,
}

/// Remembered secondary-subtitle configuration associated with a primary subtitle file (`#157`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SecondSubFilePrefs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mkv_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mkv_track: Option<u64>,
    #[serde(default)]
    pub editable: bool,
    #[serde(default)]
    pub show_column: bool,
}

#[inline]
const fn default_true() -> bool {
    true
}

#[inline]
#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_true(v: &bool) -> bool {
    *v
}

#[inline]
#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_false(v: &bool) -> bool {
    !*v
}

#[inline]
#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_zero_u8(v: &u8) -> bool {
    *v == 0
}

#[inline]
#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_one_u8(v: &u8) -> bool {
    *v == 1
}

#[inline]
#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_u32_40(v: &u32) -> bool {
    *v == 40
}

#[inline]
#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_u32_16(v: &u32) -> bool {
    *v == 16
}

#[inline]
#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_u32_25(v: &u32) -> bool {
    *v == 25
}

#[inline]
#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_u32_1920(v: &u32) -> bool {
    *v == 1920
}

#[inline]
#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_u32_1080(v: &u32) -> bool {
    *v == 1080
}

#[inline]
fn is_default_screenshot_path(s: &str) -> bool {
    s == "?video"
}

impl UiStatePrefs {
    /// Clamps the persisted audio zoom, grid column widths and layout view mode to valid values.
    fn clamp_view_prefs_with_limit(&mut self, cap_recent_maps: bool, max_recent_files: usize) {
        if let Some(hz) = self.audio_h_zoom {
            self.audio_h_zoom = if hz.is_finite() {
                Some(hz.clamp(0.1, 24.0))
            } else {
                None
            };
        }
        if let Some(ref mut widths) = self.grid_column_widths {
            for w in widths.iter_mut() {
                // Same rule as `validate_and_clamp`'s `clamp_f32`: non-finite -> fallback.
                *w = if w.is_finite() {
                    w.clamp(18.0, 2000.0)
                } else {
                    80.0
                };
            }
        }
        if !matches!(
            self.layout_view_mode.as_str(),
            "" | "Full" | "VideoAndSubs" | "AudioAndSubs" | "SubsOnly"
        ) {
            self.layout_view_mode.clear();
        }
        for recent in [
            &mut self.recent_videos,
            &mut self.recent_timecodes,
            &mut self.recent_keyframes,
            &mut self.recent_audios,
        ] {
            sanitize_recent_mru(recent, max_recent_files);
        }
        if cap_recent_maps {
            cap_sub_mru_map(
                &mut self.recent_video_for_sub,
                &mut self.recent_video_for_sub_mru,
                64,
            );
            cap_sub_mru_map(
                &mut self.recent_line_filter_for_sub,
                &mut self.recent_line_filter_for_sub_mru,
                64,
            );
            cap_sub_mru_map(
                &mut self.second_sub_per_file,
                &mut self.second_sub_per_file_mru,
                64,
            );
        }
        if !self.layout_presets.is_empty() {
            let mut clean = Vec::with_capacity(self.layout_presets.len().min(64));
            for mut preset in self.layout_presets.drain(..) {
                let end_trimmed = preset.name.trim_end().len();
                preset.name.truncate(end_trimmed);
                let start_trimmed = preset.name.len() - preset.name.trim_start().len();
                if start_trimmed > 0 {
                    preset.name.drain(..start_trimmed);
                }
                if preset.name.is_empty()
                    || clean
                        .iter()
                        .any(|p: &SavedLayoutPreset| p.name == preset.name)
                {
                    continue;
                }
                if !matches!(
                    preset.mode.as_str(),
                    "Full" | "VideoAndSubs" | "AudioAndSubs" | "SubsOnly"
                ) {
                    "Full".clone_into(&mut preset.mode);
                }
                let clamp_ratio = |v: f32, fallback: f32| {
                    if v.is_finite() {
                        v.clamp(0.15, 0.88)
                    } else {
                        fallback
                    }
                };
                preset.top_height_ratio = clamp_ratio(preset.top_height_ratio, 0.62);
                preset.video_width_ratio = clamp_ratio(preset.video_width_ratio, 0.52);
                preset.audio_height_ratio = clamp_ratio(preset.audio_height_ratio, 0.52);
                clean.push(preset);
                if clean.len() >= 64 {
                    break;
                }
            }
            self.layout_presets = clean;
        }
    }
}

fn sanitize_recent_mru(list: &mut Vec<String>, max_recent_files: usize) {
    if list.is_empty() {
        return;
    }
    let cap = max_recent_files.clamp(1, 64);
    let mut out = Vec::with_capacity(list.len().min(cap));
    for item in list.drain(..) {
        if item.is_empty() || out.contains(&item) {
            continue;
        }
        out.push(item);
        if out.len() >= cap {
            break;
        }
    }
    *list = out;
}

impl Default for UiStatePrefs {
    fn default() -> Self {
        Self {
            audio_h_zoom_ms_per_px: 5.0,
            audio_v_zoom: 1.0,
            audio_volume: 1.0,
            audio_spectrum_mode: true,
            top_height_ratio: 0.62,
            video_width_ratio: 0.52,
            audio_height_ratio: 0.52,
            video_zoom_fit: true,
            video_zoom_tenths: 1000,
            window_width: None,
            window_height: None,
            window_x: None,
            window_y: None,
            window_maximized: false,
            dialogs_json: None,
            sort_key: "Start".to_owned(),
            sort_reverse: false,
            sort_selected_only: false,
            export_format: "Ass".to_owned(),
            export_fps_enabled: false,
            export_fps_mode: "CfrToCfr".to_owned(),
            export_input_fps: 24_000.0 / 1_001.0,
            export_output_fps: 25.0,
            export_fps_reverse: false,
            export_clean_enabled: true,
            export_strip_garbage: true,
            export_strip_extra_info: true,
            export_strip_unused_styles: false,
            export_strip_comments: false,
            recent_video_for_sub: std::collections::BTreeMap::new(),
            recent_line_filter_for_sub: std::collections::BTreeMap::new(),
            audio_h_zoom: None,
            audio_link_zoom_volume: true,
            grid_column_widths: None,
            layout_view_mode: String::new(),
            recent_videos: Vec::new(),
            recent_timecodes: Vec::new(),
            recent_keyframes: Vec::new(),
            recent_audios: Vec::new(),
            layout_presets: Vec::new(),
            second_sub_per_file: std::collections::BTreeMap::new(),
            recent_video_for_sub_mru: Vec::new(),
            recent_line_filter_for_sub_mru: Vec::new(),
            second_sub_per_file_mru: Vec::new(),
        }
    }
}

impl UiStatePrefs {
    /// Records `(sub_key, video_path)` in [`Self::recent_video_for_sub`], updating its MRU
    /// order and evicting the least-recently-used entry if capacity exceeds 64.
    pub fn record_video_for_sub(&mut self, sub_key: String, video_path: String) {
        record_sub_map_entry(
            &mut self.recent_video_for_sub,
            &mut self.recent_video_for_sub_mru,
            sub_key,
            video_path,
            64,
        );
    }

    /// Records `(sub_key, filter)` in [`Self::recent_line_filter_for_sub`], updating its MRU
    /// order and evicting the least-recently-used entry if capacity exceeds 64.
    pub fn record_line_filter_for_sub(&mut self, sub_key: String, filter: String) {
        record_sub_map_entry(
            &mut self.recent_line_filter_for_sub,
            &mut self.recent_line_filter_for_sub_mru,
            sub_key,
            filter,
            64,
        );
    }

    /// Records `(sub_key, entry)` in [`Self::second_sub_per_file`], updating its MRU
    /// order and evicting the least-recently-used entry if capacity exceeds 64.
    pub fn record_second_sub_for_sub(&mut self, sub_key: String, entry: SecondSubFilePrefs) {
        record_sub_map_entry(
            &mut self.second_sub_per_file,
            &mut self.second_sub_per_file_mru,
            sub_key,
            entry,
            64,
        );
    }

    /// Marks `sub_key` as most-recently-used across any per-file maps containing it so future
    /// evictions drop the oldest untouched entry rather than lexicographically smallest keys.
    pub fn touch_sub_mru(&mut self, sub_key: &str) {
        touch_sub_map_key(
            &self.recent_video_for_sub,
            &mut self.recent_video_for_sub_mru,
            sub_key,
        );
        touch_sub_map_key(
            &self.recent_line_filter_for_sub,
            &mut self.recent_line_filter_for_sub_mru,
            sub_key,
        );
        touch_sub_map_key(
            &self.second_sub_per_file,
            &mut self.second_sub_per_file_mru,
            sub_key,
        );
    }
}

fn sync_sub_mru<V>(map: &std::collections::BTreeMap<String, V>, mru: &mut Vec<String>) {
    let mut seen = std::collections::HashSet::with_capacity(map.len());
    mru.retain(|k| map.contains_key(k) && seen.insert(k.clone()));
    if seen.len() < map.len() {
        for k in map.keys() {
            if !seen.contains(k) {
                mru.push(k.clone());
                seen.insert(k.clone());
            }
        }
    }
}

fn touch_sub_map_key<V>(
    map: &std::collections::BTreeMap<String, V>,
    mru: &mut Vec<String>,
    sub_key: &str,
) {
    if !map.contains_key(sub_key) {
        if !mru.is_empty() {
            sync_sub_mru(map, mru);
        }
        return;
    }
    sync_sub_mru(map, mru);
    if let Some(pos) = mru.iter().position(|existing| existing == sub_key) {
        mru.remove(pos);
    }
    mru.push(sub_key.to_owned());
}

fn record_sub_map_entry<V>(
    map: &mut std::collections::BTreeMap<String, V>,
    mru: &mut Vec<String>,
    sub_key: String,
    value: V,
    max_entries: usize,
) {
    let existed = map.contains_key(&sub_key);
    sync_sub_mru(map, mru);
    map.insert(sub_key.clone(), value);
    if existed && let Some(pos) = mru.iter().position(|existing| existing == &sub_key) {
        mru.remove(pos);
    }
    mru.push(sub_key);
    while map.len() > max_entries {
        if mru.is_empty() {
            map.pop_first();
        } else {
            let oldest = mru.remove(0);
            map.remove(&oldest);
        }
    }
}

fn cap_sub_mru_map<V>(
    map: &mut std::collections::BTreeMap<String, V>,
    mru: &mut Vec<String>,
    max_entries: usize,
) {
    if mru.is_empty() && map.len() <= max_entries {
        return;
    }
    sync_sub_mru(map, mru);
    while map.len() > max_entries {
        if mru.is_empty() {
            map.pop_first();
        } else {
            let oldest = mru.remove(0);
            map.remove(&oldest);
        }
    }
}

/// Root settings struct with schema versioning and unknown-field preservation.
#[derive(Debug, Clone, PartialEq)]
pub struct AppSettings {
    pub schema_version: u32,
    pub general: GeneralPrefs,
    pub appearance: AppearancePrefs,
    pub interface: InterfacePrefs,
    pub audio: AudioPrefs,
    pub video: VideoPrefs,
    pub timing: TimingPrefs,
    pub autosave: AutosavePrefs,
    pub paths: PathsPrefs,
    pub spellcheck: SpellcheckPrefs,
    pub advanced: AdvancedPrefs,
    pub ui_state: UiStatePrefs,
    /// Unknown top-level fields from newer/custom versions preserved verbatim on save.
    pub unknown: Map<String, Value>,
    /// Playback speed multiplier (`0.5 / 0.75 / 1.0 / 1.25 / 1.5 / 2.0`, default `1.0`).
    pub playback_speed: f64,
    /// Whether the 10-band audio equalizer is enabled (default `false`).
    pub audio_eq_enabled: bool,
    /// Active audio equalizer preset or profile name (default `"flat"`).
    pub audio_eq_active_preset: String,
    /// Per-band audio equalizer gains in dB (`[-12.0, +12.0]`, default all `0.0`).
    pub audio_eq_bands_db: [f32; 10],
    /// User-saved audio equalizer profiles (default empty).
    pub audio_eq_profiles: Vec<AudioEqProfile>,
    /// Automation 4 `.lua` script paths & sandbox settings.
    pub automation: AutomationPrefs,
}

impl<'de> Deserialize<'de> for AppSettings {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct AppSettingsVisitor;

        impl<'de> serde::de::Visitor<'de> for AppSettingsVisitor {
            type Value = AppSettings;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an AppSettings JSON object")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut schema_version: Option<u32> = None;
                let mut general: Option<GeneralPrefs> = None;
                let mut appearance: Option<AppearancePrefs> = None;
                let mut interface: Option<InterfacePrefs> = None;
                let mut audio: Option<AudioPrefs> = None;
                let mut video: Option<VideoPrefs> = None;
                let mut timing: Option<TimingPrefs> = None;
                let mut autosave: Option<AutosavePrefs> = None;
                let mut paths: Option<PathsPrefs> = None;
                let mut spellcheck: Option<SpellcheckPrefs> = None;
                let mut advanced: Option<AdvancedPrefs> = None;
                let mut ui_state: Option<UiStatePrefs> = None;
                let mut playback_speed: Option<f64> = None;
                let mut audio_eq_enabled: Option<bool> = None;
                let mut audio_eq_active_preset: Option<String> = None;
                let mut audio_eq_bands_db: Option<[f32; 10]> = None;
                let mut audio_eq_profiles: Option<Vec<AudioEqProfile>> = None;
                let mut automation: Option<AutomationPrefs> = None;
                let mut unknown = Map::new();

                while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                    match key.as_ref() {
                        "schema_version" => schema_version = Some(map.next_value()?),
                        "general" => general = Some(map.next_value()?),
                        "appearance" => appearance = Some(map.next_value()?),
                        "interface" => interface = Some(map.next_value()?),
                        "audio" => audio = Some(map.next_value()?),
                        "video" => video = Some(map.next_value()?),
                        "timing" => timing = Some(map.next_value()?),
                        "autosave" => autosave = Some(map.next_value()?),
                        "paths" => paths = Some(map.next_value()?),
                        "spellcheck" => spellcheck = Some(map.next_value()?),
                        "advanced" => advanced = Some(map.next_value()?),
                        "ui_state" => ui_state = Some(map.next_value()?),
                        "playback_speed" => playback_speed = Some(map.next_value()?),
                        "audio_eq_enabled" => audio_eq_enabled = Some(map.next_value()?),
                        "audio_eq_active_preset" => {
                            audio_eq_active_preset = Some(map.next_value()?);
                        }
                        "audio_eq_bands_db" => audio_eq_bands_db = Some(map.next_value()?),
                        "audio_eq_profiles" => audio_eq_profiles = Some(map.next_value()?),
                        "automation" => automation = Some(map.next_value()?),
                        _ => {
                            let val: Value = map.next_value()?;
                            unknown.insert(key.into_owned(), val);
                        }
                    }
                }
                Ok(AppSettings {
                    schema_version: schema_version.unwrap_or(CURRENT_SCHEMA_VERSION),
                    general: general.unwrap_or_default(),
                    appearance: appearance.unwrap_or_default(),
                    interface: interface.unwrap_or_default(),
                    audio: audio.unwrap_or_default(),
                    video: video.unwrap_or_default(),
                    timing: timing.unwrap_or_default(),
                    autosave: autosave.unwrap_or_default(),
                    paths: paths.unwrap_or_default(),
                    spellcheck: spellcheck.unwrap_or_default(),
                    advanced: advanced.unwrap_or_default(),
                    ui_state: ui_state.unwrap_or_default(),
                    unknown,
                    playback_speed: playback_speed.unwrap_or(1.0),
                    audio_eq_enabled: audio_eq_enabled.unwrap_or(false),
                    audio_eq_active_preset: audio_eq_active_preset
                        .unwrap_or_else(|| "flat".to_owned()),
                    audio_eq_bands_db: audio_eq_bands_db.unwrap_or([0.0; 10]),
                    audio_eq_profiles: audio_eq_profiles.unwrap_or_default(),
                    automation: automation.unwrap_or_default(),
                })
            }
        }

        deserializer.deserialize_map(AppSettingsVisitor)
    }
}

impl Serialize for AppSettings {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap as _;
        let extra = usize::from(!self.automation.is_default());
        let mut map = serializer.serialize_map(Some(17 + extra + self.unknown.len()))?;
        map.serialize_entry("schema_version", &self.schema_version)?;
        map.serialize_entry("general", &self.general)?;
        map.serialize_entry("appearance", &self.appearance)?;
        map.serialize_entry("interface", &self.interface)?;
        map.serialize_entry("audio", &self.audio)?;
        map.serialize_entry("video", &self.video)?;
        map.serialize_entry("timing", &self.timing)?;
        map.serialize_entry("autosave", &self.autosave)?;
        map.serialize_entry("paths", &self.paths)?;
        map.serialize_entry("spellcheck", &self.spellcheck)?;
        map.serialize_entry("advanced", &self.advanced)?;
        map.serialize_entry("ui_state", &self.ui_state)?;
        map.serialize_entry("playback_speed", &self.playback_speed)?;
        map.serialize_entry("audio_eq_enabled", &self.audio_eq_enabled)?;
        map.serialize_entry("audio_eq_active_preset", &self.audio_eq_active_preset)?;
        map.serialize_entry("audio_eq_bands_db", &self.audio_eq_bands_db)?;
        map.serialize_entry("audio_eq_profiles", &self.audio_eq_profiles)?;
        if !self.automation.is_default() {
            map.serialize_entry("automation", &self.automation)?;
        }
        for (k, v) in &self.unknown {
            map.serialize_entry(k, v)?;
        }
        map.end()
    }
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            schema_version: CURRENT_SCHEMA_VERSION,
            general: GeneralPrefs::default(),
            appearance: AppearancePrefs::default(),
            interface: InterfacePrefs::default(),
            audio: AudioPrefs::default(),
            video: VideoPrefs::default(),
            timing: TimingPrefs::default(),
            autosave: AutosavePrefs::default(),
            paths: PathsPrefs::default(),
            spellcheck: SpellcheckPrefs::default(),
            advanced: AdvancedPrefs::default(),
            ui_state: UiStatePrefs::default(),
            unknown: Map::new(),
            playback_speed: 1.0,
            audio_eq_enabled: false,
            audio_eq_active_preset: "flat".to_owned(),
            audio_eq_bands_db: [0.0; 10],
            audio_eq_profiles: Vec::new(),
            automation: AutomationPrefs::default(),
        }
    }
}

fn diff_json(
    path: &str,
    before: &serde_json::Value,
    after: &serde_json::Value,
    out: &mut Vec<String>,
) {
    use serde_json::Value;
    match (before, after) {
        (Value::Object(old), Value::Object(new)) => {
            for (key, old_val) in old {
                let child = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                if let Some(new_val) = new.get(key) {
                    diff_json(&child, old_val, new_val, out);
                } else {
                    out.push(format!("{child}: {old_val} -> (default)"));
                }
            }
            for (key, new_val) in new {
                if !old.contains_key(key) {
                    let child = if path.is_empty() {
                        key.clone()
                    } else {
                        format!("{path}.{key}")
                    };
                    out.push(format!("{child}: (default) -> {new_val}"));
                }
            }
        }
        _ if before != after => out.push(format!("{path}: {before} -> {after}")),
        _ => {}
    }
}

pub(crate) const DEFAULT_UI_STATE_JSON: &str = concat!(
    ",\n  \"ui_state\": {\n",
    "    \"audio_h_zoom_ms_per_px\": 5.0,\n",
    "    \"audio_v_zoom\": 1.0,\n",
    "    \"audio_volume\": 1.0,\n",
    "    \"audio_spectrum_mode\": true,\n",
    "    \"top_height_ratio\": 0.62,\n",
    "    \"video_width_ratio\": 0.52,\n",
    "    \"audio_height_ratio\": 0.52,\n",
    "    \"video_zoom_fit\": true,\n",
    "    \"video_zoom_tenths\": 1000,\n",
    "    \"window_width\": null,\n",
    "    \"window_height\": null,\n",
    "    \"window_x\": null,\n",
    "    \"window_y\": null,\n",
    "    \"window_maximized\": false,\n",
    "    \"dialogs_json\": null,\n",
    "    \"sort_key\": \"Start\",\n",
    "    \"sort_reverse\": false,\n",
    "    \"sort_selected_only\": false,\n",
    "    \"export_format\": \"Ass\",\n",
    "    \"export_fps_enabled\": false,\n",
    "    \"export_fps_mode\": \"CfrToCfr\",\n",
    "    \"export_input_fps\": 23.976023976023978,\n",
    "    \"export_output_fps\": 25.0,\n",
    "    \"export_fps_reverse\": false,\n",
    "    \"export_clean_enabled\": true,\n",
    "    \"export_strip_garbage\": true,\n",
    "    \"export_strip_extra_info\": true,\n",
    "    \"export_strip_unused_styles\": false,\n",
    "    \"export_strip_comments\": false,\n",
    "    \"recent_video_for_sub\": {},\n",
    "    \"recent_line_filter_for_sub\": {}\n",
    "  }"
);

pub(crate) const DEFAULT_WAVE2_TAIL_JSON: &str = concat!(
    ",\n  \"playback_speed\": 1.0,\n",
    "  \"audio_eq_enabled\": false,\n",
    "  \"audio_eq_active_preset\": \"flat\",\n",
    "  \"audio_eq_bands_db\": [\n",
    "    0.0,\n",
    "    0.0,\n",
    "    0.0,\n",
    "    0.0,\n",
    "    0.0,\n",
    "    0.0,\n",
    "    0.0,\n",
    "    0.0,\n",
    "    0.0,\n",
    "    0.0\n",
    "  ],\n",
    "  \"audio_eq_profiles\": []"
);

pub(crate) const DEFAULT_SETTINGS_JSON: &str = concat!(
    "{\n",
    "  \"schema_version\": 4,\n",
    "  \"general\": {\n",
    "    \"language\": \"en_US\",\n",
    "    \"check_for_updates\": true,\n",
    "    \"max_recent_files\": 10,\n",
    "    \"undo_levels\": 200,\n",
    "    \"undo_memory_mb\": 256,\n",
    "    \"save_on_close\": true\n",
    "  },\n",
    "  \"appearance\": {\n",
    "    \"theme_mode\": \"Light\",\n",
    "    \"eye_comfort_strength\": 60,\n",
    "    \"eye_comfort_schedule_enabled\": false,\n",
    "    \"eye_comfort_from_min\": 1200,\n",
    "    \"eye_comfort_to_min\": 360,\n",
    "    \"show_performance_overlay\": false,\n",
    "    \"grid_font_face\": \"HLouis Sans\",\n",
    "    \"grid_font_size\": 9,\n",
    "    \"edit_box_font_face\": \"HLouis Sans\",\n",
    "    \"edit_box_font_size\": 11\n",
    "  },\n",
    "  \"interface\": {\n",
    "    \"show_toolbar\": true,\n",
    "    \"show_video\": true,\n",
    "    \"show_audio\": true,\n",
    "    \"hide_overrides_mode\": 1,\n",
    "    \"hidden_tag_marker\": \"AegisubCircle\",\n",
    "    \"hide_karaoke_only_markers\": false,\n",
    "    \"show_col_layer\": true,\n",
    "    \"show_col_actor\": true,\n",
    "    \"show_col_effect\": true,\n",
    "    \"show_col_margins\": true,\n",
    "    \"show_col_cps\": true,\n",
    "    \"grid_header_color\": [\n",
    "      165,\n",
    "      207,\n",
    "      231,\n",
    "      255\n",
    "    ],\n",
    "    \"grid_line_num_color\": [\n",
    "      196,\n",
    "      236,\n",
    "      201,\n",
    "      255\n",
    "    ]\n",
    "  },\n",
    "  \"audio\": {\n",
    "    \"provider\": \"BestSource\",\n",
    "    \"spectrum\": true,\n",
    "    \"spectrum_quality\": 1,\n",
    "    \"spectrum_freq_scale\": 0,\n",
    "    \"spectrum_cutoff\": 0,\n",
    "    \"medusa_hotkeys\": false,\n",
    "    \"auto_focus\": true,\n",
    "    \"auto_commit\": true,\n",
    "    \"lead_in_ms\": 200,\n",
    "    \"lead_out_ms\": 300,\n",
    "    \"cache_ram_mb\": 512,\n",
    "    \"auto_snap_keyframes\": true,\n",
    "    \"snap_to_lines\": true,\n",
    "    \"snap_distance_px\": 10,\n",
    "    \"smart_timing\": true,\n",
    "    \"spatial_audio\": true\n",
    "  },\n",
    "  \"video\": {\n",
    "    \"provider\": \"BestSource\",\n",
    "    \"subtitle_provider\": \"libass\",\n",
    "    \"default_zoom_idx\": 8,\n",
    "    \"fast_jump_step\": 6,\n",
    "    \"check_script_res\": 2,\n",
    "    \"detached_video\": false,\n",
    "    \"detached_video_x\": 80,\n",
    "    \"detached_video_y\": 80,\n",
    "    \"detached_video_w\": 854,\n",
    "    \"detached_video_h\": 480,\n",
    "    \"idle_preindex_siblings\": false,\n",
    "    \"index_cache_max_mb\": 2048,\n",
    "    \"scene_detection\": false,\n",
    "    \"frame_cache_max_mb\": 256\n",
    "  },\n",
    "  \"timing\": {\n",
    "    \"default_duration_ms\": 3000,\n",
    "    \"enable_lead_in\": true,\n",
    "    \"enable_lead_out\": true,\n",
    "    \"enable_adjacent\": true,\n",
    "    \"enable_keyframe\": true,\n",
    "    \"adjacent_threshold_ms\": 300,\n",
    "    \"adjacent_bias\": 1.0,\n",
    "    \"key_start_before\": 6,\n",
    "    \"key_start_after\": 5,\n",
    "    \"key_end_before\": 15,\n",
    "    \"key_end_after\": 10\n",
    "  },\n",
    "  \"autosave\": {\n",
    "    \"enabled\": true,\n",
    "    \"interval_seconds\": 30,\n",
    "    \"on_every_change\": false,\n",
    "    \"backup_enabled\": true,\n",
    "    \"keep_count\": 10\n",
    "  },\n",
    "  \"paths\": {\n",
    "    \"autosave_dir\": \"?user/autosave\",\n",
    "    \"autobackup_dir\": \"?user/autoback\",\n",
    "    \"styles_catalog_dir\": \"?user/catalog\"\n",
    "  },\n",
    "  \"spellcheck\": {\n",
    "    \"enabled\": true,\n",
    "    \"language\": \"auto\",\n",
    "    \"tone_style\": \"traditional\",\n",
    "    \"dict_dir\": null,\n",
    "    \"user_dictionary\": []\n",
    "  },\n",
    "  \"advanced\": {\n",
    "    \"worker_threads\": 0,\n",
    "    \"hardware_decode\": true,\n",
    "    \"log_max_entries\": 10000\n",
    "  },\n",
    "  \"ui_state\": {\n",
    "    \"audio_h_zoom_ms_per_px\": 5.0,\n",
    "    \"audio_v_zoom\": 1.0,\n",
    "    \"audio_volume\": 1.0,\n",
    "    \"audio_spectrum_mode\": true,\n",
    "    \"top_height_ratio\": 0.62,\n",
    "    \"video_width_ratio\": 0.52,\n",
    "    \"audio_height_ratio\": 0.52,\n",
    "    \"video_zoom_fit\": true,\n",
    "    \"video_zoom_tenths\": 1000,\n",
    "    \"window_width\": null,\n",
    "    \"window_height\": null,\n",
    "    \"window_x\": null,\n",
    "    \"window_y\": null,\n",
    "    \"window_maximized\": false,\n",
    "    \"dialogs_json\": null,\n",
    "    \"sort_key\": \"Start\",\n",
    "    \"sort_reverse\": false,\n",
    "    \"sort_selected_only\": false,\n",
    "    \"export_format\": \"Ass\",\n",
    "    \"export_fps_enabled\": false,\n",
    "    \"export_fps_mode\": \"CfrToCfr\",\n",
    "    \"export_input_fps\": 23.976023976023978,\n",
    "    \"export_output_fps\": 25.0,\n",
    "    \"export_fps_reverse\": false,\n",
    "    \"export_clean_enabled\": true,\n",
    "    \"export_strip_garbage\": true,\n",
    "    \"export_strip_extra_info\": true,\n",
    "    \"export_strip_unused_styles\": false,\n",
    "    \"export_strip_comments\": false,\n",
    "    \"recent_video_for_sub\": {},\n",
    "    \"recent_line_filter_for_sub\": {}\n",
    "  },\n",
    "  \"playback_speed\": 1.0,\n",
    "  \"audio_eq_enabled\": false,\n",
    "  \"audio_eq_active_preset\": \"flat\",\n",
    "  \"audio_eq_bands_db\": [\n",
    "    0.0,\n",
    "    0.0,\n",
    "    0.0,\n",
    "    0.0,\n",
    "    0.0,\n",
    "    0.0,\n",
    "    0.0,\n",
    "    0.0,\n",
    "    0.0,\n",
    "    0.0\n",
    "  ],\n",
    "  \"audio_eq_profiles\": []\n",
    "}"
);

/// Describes a preference setting from Aegisub `config.json` that conflicts with an
/// `HLouisSub`-upgraded default or currently active preference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AegisubImportConflict {
    pub category: String,
    pub label: String,
    pub aegisub_value: String,
    pub hlouis_value: String,
}

impl AegisubImportConflict {
    /// Returns the FTL key for [`Self::category`] when one exists in `i18n-catalog`.
    #[must_use]
    pub fn category_ftl_key(&self) -> Option<&'static str> {
        match self.category.as_str() {
            "Interface" => Some("prefs-cat-interface"),
            "Video" => Some("prefs-cat-video"),
            "Audio" => Some("prefs-cat-audio"),
            _ => None,
        }
    }

    /// Returns the FTL key for [`Self::label`] when one exists in `i18n-catalog`.
    #[must_use]
    pub fn label_ftl_key(&self) -> Option<&'static str> {
        match self.label.as_str() {
            "Grid Font" => Some("prefs-conflict-grid-font"),
            "Edit Box Font" => Some("prefs-conflict-edit-box-font"),
            "Default Video Zoom" => Some("prefs-conflict-default-zoom"),
            "Video Provider" => Some("prefs-conflict-video-provider"),
            "Audio Provider" => Some("prefs-conflict-audio-provider"),
            _ => None,
        }
    }

    /// Returns the FTL key for special translatable value labels such as `"Fit to pane"`.
    #[must_use]
    pub fn value_ftl_key(value: &str) -> Option<&'static str> {
        match value {
            "Fit to pane" => Some("prefs-video-zoom-fit"),
            _ => None,
        }
    }
}

fn format_zoom_idx_label(idx: u8) -> String {
    match idx {
        0 => "12.5%".to_owned(),
        1 => "25%".to_owned(),
        2 => "37.5%".to_owned(),
        3 => "50%".to_owned(),
        4 => "62.5%".to_owned(),
        5 => "75%".to_owned(),
        6 => "87.5%".to_owned(),
        7 => "100%".to_owned(),
        8 => "Fit to pane".to_owned(),
        other => format!("{}%", f64::from(other + 1) * 12.5),
    }
}

fn format_aegisub_zoom_label(idx: i64) -> String {
    if idx < 0 {
        return format!("{idx}");
    }
    if let Ok(u) = u8::try_from(idx)
        && u <= 7
    {
        return format_zoom_idx_label(u);
    }
    let pct = (idx.saturating_add(1) as f64) * 12.5;
    if pct.fract() == 0.0 {
        format!("{pct:.0}%")
    } else {
        format!("{pct:.1}%")
    }
}

impl AppSettings {
    /// Reads an optional boolean entry from [`Self::unknown`] by key.
    #[must_use]
    pub fn unknown_bool(&self, key: &str) -> Option<bool> {
        self.unknown.get(key).and_then(serde_json::Value::as_bool)
    }

    /// Stores a boolean entry in [`Self::unknown`] under `key`.
    pub fn set_unknown_bool(&mut self, key: &str, value: bool) {
        self.unknown
            .insert(key.to_owned(), serde_json::Value::Bool(value));
    }

    /// Loads settings from JSON, applies schema migrations, and clamps out-of-range values.
    ///
    /// # Errors
    /// Returns [`SettingsError::Json`] if `json` is syntactically invalid.
    pub fn load_json(json: &str) -> Result<Self, SettingsError> {
        let clean = json.strip_prefix('\u{FEFF}').unwrap_or(json);
        let mut settings: Self = match fast_load::try_parse(clean) {
            Some(parsed) => parsed,
            None => serde_json::from_str(clean)?,
        };
        settings.migrate();
        settings.validate_and_clamp();
        Ok(settings)
    }

    /// Like [`AppSettings::load_json`] but also lists every value that migration or clamping
    /// changed (`"general.undo_levels: 5 -> 10"`), so the UI can tell the user their config
    /// was adjusted instead of silently rewriting it.
    ///
    /// # Errors
    /// Returns [`SettingsError::Json`] if `json` is syntactically invalid.
    pub fn load_json_with_report(json: &str) -> Result<(Self, Vec<String>), SettingsError> {
        let clean = json.strip_prefix('\u{FEFF}').unwrap_or(json);
        let mut settings: Self = serde_json::from_str(clean)?;
        let before = serde_json::to_value(&settings)?;
        settings.migrate();
        settings.validate_and_clamp();
        let after = serde_json::to_value(&settings)?;
        let mut changes = Vec::new();
        diff_json("", &before, &after, &mut changes);
        Ok((settings, changes))
    }

    /// Serializes settings to pretty JSON (preserving unknown keys).
    ///
    /// # Errors
    /// Returns [`SettingsError::Json`] if serialization fails.
    pub fn save_json(&self) -> Result<String, SettingsError> {
        fast_save::save_json(self)
    }

    /// Applies forward schema migrations (e.g. v1 -> v2).
    pub fn migrate(&mut self) {
        if self.schema_version < 2 {
            // v1 -> v2: ensure eye_comfort_strength defaults to 60 if unset/0 on EyeComfort mode.
            if matches!(
                self.appearance.theme_mode,
                ThemeMode::EyeComfortLight
                    | ThemeMode::EyeComfortDark
                    | ThemeMode::EyeComfortAquaSplash
            ) && self.appearance.eye_comfort_strength == 0
            {
                self.appearance.eye_comfort_strength = 60;
            }
            self.schema_version = 2;
        }
        if self.schema_version < 3 {
            // v2 -> v3: enable optional grid columns by default because they now auto-hide when empty.
            self.interface.show_col_layer = true;
            self.interface.show_col_actor = true;
            self.interface.show_col_effect = true;
            self.interface.show_col_margins = true;
            self.interface.show_col_cps = true;
            self.schema_version = 3;
        }
        if self.schema_version < 4 {
            // v3 -> v4: enable Layer/Actor/Effect/Margins columns by default, enforce zoom >= 25%,
            // and migrate legacy Tahoma/Consolas defaults to bundled HLouis Sans.
            self.interface.show_col_layer = true;
            self.interface.show_col_actor = true;
            self.interface.show_col_effect = true;
            self.interface.show_col_margins = true;
            self.ui_state.video_zoom_tenths = self
                .ui_state
                .video_zoom_tenths
                .clamp(MIN_VIDEO_ZOOM_TENTHS, MAX_VIDEO_ZOOM_TENTHS);
            if self.video.default_zoom_idx == 0 {
                self.video.default_zoom_idx = 1;
            }
            if self.appearance.grid_font_face == "Tahoma" {
                "HLouis Sans".clone_into(&mut self.appearance.grid_font_face);
            }
            if self.appearance.edit_box_font_face == "Consolas" {
                "HLouis Sans".clone_into(&mut self.appearance.edit_box_font_face);
            }
            self.schema_version = CURRENT_SCHEMA_VERSION;
        }
        // Migrate legacy `unknown["second_sub_per_file"]` into typed `ui_state.second_sub_per_file`.
        if let Some(serde_json::Value::Object(legacy_map)) =
            self.unknown.remove("second_sub_per_file")
        {
            for (k, v) in legacy_map {
                if let Ok(parsed) = serde_json::from_value::<SecondSubFilePrefs>(v) {
                    self.ui_state.second_sub_per_file.entry(k).or_insert(parsed);
                }
            }
        }
    }

    /// Clamps all numeric settings into safe bounds.
    pub fn validate_and_clamp(&mut self) {
        self.validate_and_clamp_inner(true);
    }

    pub(crate) fn validate_and_clamp_for_merge(&mut self) {
        self.validate_and_clamp_inner(false);
    }

    fn validate_and_clamp_inner(&mut self, cap_recent_maps: bool) {
        self.general.max_recent_files = self
            .general
            .max_recent_files
            .clamp(MIN_RECENT_FILES, MAX_RECENT_FILES);
        self.general.undo_levels = self.general.undo_levels.clamp(10, 10_000);
        self.general.undo_memory_mb = self.general.undo_memory_mb.clamp(16, 4096);
        self.appearance.eye_comfort_strength = self.appearance.eye_comfort_strength.min(100);
        self.appearance.eye_comfort_from_min %= 1440;
        self.appearance.eye_comfort_to_min %= 1440;
        self.appearance.grid_font_size = self.appearance.grid_font_size.clamp(6, 72);
        self.appearance.edit_box_font_size = self.appearance.edit_box_font_size.clamp(6, 72);
        self.interface.hide_overrides_mode = self.interface.hide_overrides_mode.min(2);
        self.interface.max_chars_per_line = self.interface.max_chars_per_line.clamp(1, 500);
        self.interface.cps_warn_threshold = self.interface.cps_warn_threshold.clamp(1, 100);
        self.interface.cps_error_threshold = self
            .interface
            .cps_error_threshold
            .clamp(self.interface.cps_warn_threshold, 200);
        self.audio.spectrum_quality = self.audio.spectrum_quality.min(3);
        self.audio.spectrum_freq_scale = self.audio.spectrum_freq_scale.min(2);
        self.audio.spectrum_scheme = self.audio.spectrum_scheme.min(3);
        self.audio.inactive_lines_mode = self.audio.inactive_lines_mode.min(3);
        self.audio.lead_in_ms = self.audio.lead_in_ms.clamp(0, 10_000);
        self.audio.lead_out_ms = self.audio.lead_out_ms.clamp(0, 10_000);
        self.audio.cache_ram_mb = self.audio.cache_ram_mb.clamp(32, 4096);
        self.audio.snap_distance_px = self.audio.snap_distance_px.clamp(1, 64);
        self.video.default_zoom_idx = self.video.default_zoom_idx.clamp(1, 8);
        self.video.fast_jump_step = self.video.fast_jump_step.clamp(1, 1000);
        self.video.check_script_res = self.video.check_script_res.min(3);
        self.video.index_cache_max_mb = self.video.index_cache_max_mb.clamp(128, 65_536);
        self.video.frame_cache_max_mb = self.video.frame_cache_max_mb.clamp(32, 4096);
        self.video.default_res_x = self.video.default_res_x.clamp(64, 16_384);
        self.video.default_res_y = self.video.default_res_y.clamp(64, 16_384);
        self.timing.default_duration_ms = self.timing.default_duration_ms.clamp(100, 60_000);
        self.timing.adjacent_threshold_ms = self.timing.adjacent_threshold_ms.max(0);
        self.timing.key_start_before = self.timing.key_start_before.max(0);
        self.timing.key_start_after = self.timing.key_start_after.max(0);
        self.timing.key_end_before = self.timing.key_end_before.max(0);
        self.timing.key_end_after = self.timing.key_end_after.max(0);
        self.timing.adjacent_bias = if self.timing.adjacent_bias.is_finite() {
            self.timing.adjacent_bias.clamp(0.0, 1.0)
        } else {
            TimingPrefs::default().adjacent_bias
        };
        self.autosave.interval_seconds = self.autosave.interval_seconds.clamp(
            u64::from(MIN_AUTOSAVE_INTERVAL_SECS),
            u64::from(MAX_AUTOSAVE_INTERVAL_SECS),
        );
        self.autosave.keep_count = self
            .autosave
            .keep_count
            .clamp(MIN_AUTOSAVE_KEEP as usize, MAX_AUTOSAVE_KEEP as usize);
        self.autosave.max_age_days = self.autosave.max_age_days.min(MAX_AUTOSAVE_AGE_DAYS);
        self.advanced.log_max_entries = self.advanced.log_max_entries.clamp(100, 500_000);
        self.automation.trace_level = self.automation.trace_level.min(5);
        self.clamp_ui_state_and_audio_eq(cap_recent_maps);
    }

    fn clamp_ui_state_and_audio_eq(&mut self, cap_recent_maps: bool) {
        let clamp_f64 = |v: f64, lo: f64, hi: f64, fallback: f64| {
            if v.is_finite() {
                v.clamp(lo, hi)
            } else {
                fallback
            }
        };
        let clamp_f32 = |v: f32, lo: f32, hi: f32, fallback: f32| {
            if v.is_finite() {
                v.clamp(lo, hi)
            } else {
                fallback
            }
        };
        self.ui_state.audio_h_zoom_ms_per_px =
            clamp_f64(self.ui_state.audio_h_zoom_ms_per_px, 0.25, 200.0, 5.0);
        self.ui_state.audio_v_zoom = clamp_f32(self.ui_state.audio_v_zoom, 0.1, 8.0, 1.0);
        self.ui_state.audio_volume = clamp_f32(self.ui_state.audio_volume, 0.0, 2.0, 1.0);
        self.ui_state.top_height_ratio =
            clamp_f32(self.ui_state.top_height_ratio, 0.15, 0.88, 0.62);
        self.ui_state.video_width_ratio =
            clamp_f32(self.ui_state.video_width_ratio, 0.15, 0.88, 0.52);
        self.ui_state.audio_height_ratio =
            clamp_f32(self.ui_state.audio_height_ratio, 0.15, 0.88, 0.52);
        if !self.ui_state.export_input_fps.is_finite() || self.ui_state.export_input_fps <= 0.0 {
            self.ui_state.export_input_fps = UiStatePrefs::default().export_input_fps;
        }
        if !self.ui_state.export_output_fps.is_finite() || self.ui_state.export_output_fps <= 0.0 {
            self.ui_state.export_output_fps = UiStatePrefs::default().export_output_fps;
        }
        for opt in [
            &mut self.ui_state.window_width,
            &mut self.ui_state.window_height,
            &mut self.ui_state.window_x,
            &mut self.ui_state.window_y,
        ] {
            if opt.is_some_and(|v| !v.is_finite()) {
                *opt = None;
            }
        }
        self.ui_state.video_zoom_tenths = self
            .ui_state
            .video_zoom_tenths
            .clamp(MIN_VIDEO_ZOOM_TENTHS, MAX_VIDEO_ZOOM_TENTHS);
        self.ui_state
            .clamp_view_prefs_with_limit(cap_recent_maps, self.general.max_recent_files as usize);

        // Wave 2 — Playback speed & Audio Equalizer validation/clamping.
        self.playback_speed = snap_playback_speed(self.playback_speed);
        if self.audio_eq_active_preset.trim().is_empty() {
            "flat".clone_into(&mut self.audio_eq_active_preset);
        }
        for db in &mut self.audio_eq_bands_db {
            *db = clamp_f32(*db, AUDIO_EQ_MIN_DB, AUDIO_EQ_MAX_DB, 0.0);
        }
        for profile in &mut self.audio_eq_profiles {
            for db in &mut profile.bands_db {
                *db = clamp_f32(*db, AUDIO_EQ_MIN_DB, AUDIO_EQ_MAX_DB, 0.0);
            }
        }
    }

    /// Scans an imported Aegisub configuration for items that would overwrite `HLouisSub`-upgraded
    /// defaults (such as bundled `HLouis Sans` font faces, removed `12.5%` / `>100%` video zoom,
    /// or `BestSource` media providers).
    #[must_use]
    pub fn scan_aegisub_settings_conflicts(
        &self,
        imported: &ImportedSettings,
    ) -> Vec<AegisubImportConflict> {
        let mut conflicts = Vec::new();
        if self
            .appearance
            .grid_font_face
            .eq_ignore_ascii_case("HLouis Sans")
            && !imported.grid.font_face.is_empty()
            && !imported.grid.font_face.eq_ignore_ascii_case("HLouis Sans")
        {
            conflicts.push(AegisubImportConflict {
                category: "Interface".to_owned(),
                label: "Grid Font".to_owned(),
                aegisub_value: imported.grid.font_face.clone(),
                hlouis_value: self.appearance.grid_font_face.clone(),
            });
        }
        if self
            .appearance
            .edit_box_font_face
            .eq_ignore_ascii_case("HLouis Sans")
            && !imported.layout.edit_box_font_face.is_empty()
            && !imported
                .layout
                .edit_box_font_face
                .eq_ignore_ascii_case("HLouis Sans")
        {
            conflicts.push(AegisubImportConflict {
                category: "Interface".to_owned(),
                label: "Edit Box Font".to_owned(),
                aegisub_value: imported.layout.edit_box_font_face.clone(),
                hlouis_value: self.appearance.edit_box_font_face.clone(),
            });
        }
        if imported.video.default_zoom <= 0 || imported.video.default_zoom >= 8 {
            conflicts.push(AegisubImportConflict {
                category: "Video".to_owned(),
                label: "Default Video Zoom".to_owned(),
                aegisub_value: format_aegisub_zoom_label(imported.video.default_zoom),
                hlouis_value: format_zoom_idx_label(self.video.default_zoom_idx),
            });
        }
        if self.video.provider.eq_ignore_ascii_case("BestSource")
            && !imported.video.provider.is_empty()
            && !imported.video.provider.eq_ignore_ascii_case("BestSource")
        {
            conflicts.push(AegisubImportConflict {
                category: "Video".to_owned(),
                label: "Video Provider".to_owned(),
                aegisub_value: imported.video.provider.clone(),
                hlouis_value: self.video.provider.clone(),
            });
        }
        if self.audio.provider.eq_ignore_ascii_case("BestSource")
            && !imported.audio.provider.is_empty()
            && !imported.audio.provider.eq_ignore_ascii_case("BestSource")
        {
            conflicts.push(AegisubImportConflict {
                category: "Audio".to_owned(),
                label: "Audio Provider".to_owned(),
                aegisub_value: imported.audio.provider.clone(),
                hlouis_value: self.audio.provider.clone(),
            });
        }
        conflicts
    }

    /// Imports preferences from an [`aegisub_config::ImportedSettings`] snapshot, overwriting
    /// current values (keeping `video.default_zoom_idx >= 1`).
    pub fn import_from_aegisub(&mut self, imported: &ImportedSettings) {
        self.import_from_aegisub_inner(imported, false);
    }

    /// Imports preferences from an [`aegisub_config::ImportedSettings`] snapshot while keeping
    /// `HLouisSub`-upgraded items (`HLouis Sans` font faces, non-`12.5%` / supported video zoom,
    /// and `BestSource` providers) intact.
    pub fn import_from_aegisub_keep_hlouis(&mut self, imported: &ImportedSettings) {
        self.import_from_aegisub_inner(imported, true);
    }

    fn import_from_aegisub_inner(&mut self, imported: &ImportedSettings, keep_hlouis: bool) {
        imported
            .layout
            .language
            .clone_into(&mut self.general.language);
        self.general.autoload_linked_files = match imported.autosave.load_linked_files {
            0 => LinkedFilesMode::Never,
            2 => LinkedFilesMode::Always,
            _ => LinkedFilesMode::Ask,
        };
        self.interface.show_toolbar = imported.layout.show_toolbar;
        self.interface.show_video = imported.layout.show_video;
        self.interface.show_audio = imported.layout.show_audio;
        if !(keep_hlouis
            && self
                .appearance
                .edit_box_font_face
                .eq_ignore_ascii_case("HLouis Sans"))
        {
            imported
                .layout
                .edit_box_font_face
                .clone_into(&mut self.appearance.edit_box_font_face);
        }
        self.appearance.edit_box_font_size = imported.layout.edit_box_font_size;
        if !(keep_hlouis
            && self
                .appearance
                .grid_font_face
                .eq_ignore_ascii_case("HLouis Sans"))
        {
            imported
                .grid
                .font_face
                .clone_into(&mut self.appearance.grid_font_face);
        }
        self.appearance.grid_font_size = imported.grid.font_size;
        self.interface.hide_overrides_mode =
            u8::try_from(imported.grid.hide_overrides_mode.clamp(0, 2)).unwrap_or(1);
        self.interface.show_col_layer = imported.grid.columns.layer;
        self.interface.show_col_actor = imported.grid.columns.actor;
        self.interface.show_col_effect = imported.grid.columns.effect;
        self.interface.show_col_margins = imported.grid.columns.margin_l
            || imported.grid.columns.margin_r
            || imported.grid.columns.margin_v;
        self.interface.show_col_cps = imported.grid.columns.cps;
        let hc = imported.colors.header;
        self.interface.grid_header_color = Some([hc.r, hc.g, hc.b, hc.a]);
        if !(keep_hlouis && self.audio.provider.eq_ignore_ascii_case("BestSource")) {
            imported.audio.provider.clone_into(&mut self.audio.provider);
        }
        self.audio.spectrum = imported.audio.spectrum;
        self.audio.spectrum_quality =
            u8::try_from(imported.audio.spectrum_quality.clamp(0, 3)).unwrap_or(1);
        self.audio.spectrum_cutoff = imported.audio.spectrum_cutoff;
        self.audio.medusa_hotkeys = imported.audio.medusa_hotkeys;
        self.audio.lead_in_ms = imported.audio.lead_in_ms;
        self.audio.lead_out_ms = imported.audio.lead_out_ms;
        self.audio.auto_focus = imported.audio.auto_focus;
        self.audio.auto_commit = imported.audio.auto_commit;
        if !(keep_hlouis && self.video.provider.eq_ignore_ascii_case("BestSource")) {
            imported.video.provider.clone_into(&mut self.video.provider);
        }
        imported
            .video
            .subtitle_provider
            .clone_into(&mut self.video.subtitle_provider);
        if !(keep_hlouis && (imported.video.default_zoom <= 0 || imported.video.default_zoom >= 8))
        {
            self.video.default_zoom_idx =
                u8::try_from(imported.video.default_zoom.clamp(1, 7)).unwrap_or(7);
        }
        self.video.fast_jump_step = imported.video.fast_jump_step;
        self.video.check_script_res =
            u8::try_from(imported.video.check_script_res.clamp(0, 3)).unwrap_or(2);
        self.timing.default_duration_ms = imported.timing.default_duration_ms;
        self.timing.enable_lead_in = imported.timing.enable_lead_in;
        self.timing.enable_lead_out = imported.timing.enable_lead_out;
        self.timing.enable_adjacent = imported.timing.enable_adjacent;
        self.timing.enable_keyframe = imported.timing.enable_keyframe;
        self.timing.adjacent_threshold_ms = imported.timing.adjacent_threshold_ms;
        self.timing.adjacent_bias = imported.timing.adjacent_bias;
        self.timing.key_start_before = imported.timing.key_start_before;
        self.timing.key_start_after = imported.timing.key_start_after;
        self.timing.key_end_before = imported.timing.key_end_before;
        self.timing.key_end_after = imported.timing.key_end_after;
        self.autosave.enabled = imported.autosave.enabled;
        self.autosave.interval_seconds = imported.autosave.interval_seconds;
        self.autosave.on_every_change = imported.autosave.on_every_change;
        self.autosave.backup_enabled = imported.autosave.backup_enabled;
        imported
            .autosave
            .autosave_dir
            .clone_into(&mut self.paths.autosave_dir);
        imported
            .autosave
            .autobackup_dir
            .clone_into(&mut self.paths.autobackup_dir);
        self.validate_and_clamp();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_defaults_30s_keep_10_14d_recent_10_fresh_and_legacy_load() {
        let def = AppSettings::default();
        assert_eq!(def.autosave.interval_seconds, 30);
        assert_eq!(def.autosave.keep_count, 10);
        assert_eq!(def.autosave.max_age_days, 14);
        assert_eq!(def.general.max_recent_files, 10);

        let fresh_json = def.save_json().expect("save default");
        let fresh_loaded = AppSettings::load_json(&fresh_json).expect("load fresh");
        assert_eq!(fresh_loaded.autosave.interval_seconds, 30);
        assert_eq!(fresh_loaded.autosave.keep_count, 10);
        assert_eq!(fresh_loaded.autosave.max_age_days, 14);
        assert_eq!(fresh_loaded.general.max_recent_files, 10);

        // Old settings file without max_age_days key loads with default 14 days.
        let legacy_json = r#"{"schema_version":3,"autosave":{"enabled":true,"interval_seconds":30,"on_every_change":false,"backup_enabled":true,"keep_count":10}}"#;
        let legacy_loaded = AppSettings::load_json(legacy_json).expect("load legacy");
        assert_eq!(legacy_loaded.autosave.interval_seconds, 30);
        assert_eq!(legacy_loaded.autosave.keep_count, 10);
        assert_eq!(legacy_loaded.autosave.max_age_days, 14);
        assert_eq!(legacy_loaded.general.max_recent_files, 10);
    }

    #[test]
    fn spellcheck_tone_style_defaults_to_traditional_and_roundtrips() {
        let old: AppSettings =
            serde_json::from_str(r#"{"spellcheck":{"enabled":true,"language":"vi"}}"#)
                .expect("parse");
        assert_eq!(old.spellcheck.tone_style, "traditional");
        let mut s = AppSettings::default();
        s.spellcheck.tone_style = "modern".to_owned();
        let json = serde_json::to_string(&s).expect("ser");
        let back: AppSettings = serde_json::from_str(&json).expect("de");
        assert_eq!(back.spellcheck.tone_style, "modern");
    }

    #[test]
    fn load_migrate_clamp_preserve_unknown_and_notify() {
        let v1_json = r#"{
            "schema_version": 1,
            "appearance": { "theme_mode": "EyeComfortDark", "eye_comfort_strength": 0, "grid_font_size": 999 },
            "autosave": { "interval_seconds": 1 },
            "future_plugin": { "enabled": true }
        }"#;
        let loaded = AppSettings::load_json(v1_json).expect("load");
        assert_eq!(loaded.schema_version, CURRENT_SCHEMA_VERSION);
        assert_eq!(loaded.appearance.eye_comfort_strength, 60);
        assert_eq!(loaded.appearance.grid_font_size, 72);
        assert_eq!(loaded.autosave.interval_seconds, 5);
        assert!(loaded.unknown.contains_key("future_plugin"));

        assert!(!loaded.video.idle_preindex_siblings);
        assert_eq!(loaded.video.index_cache_max_mb, 2048);
        assert!(!loaded.video.scene_detection);
        assert_eq!(loaded.video.frame_cache_max_mb, 256);

        let saved = loaded.save_json().expect("save");
        assert!(saved.contains("future_plugin"));

        let clamped =
            AppSettings::load_json(r#"{"video":{"index_cache_max_mb":1,"frame_cache_max_mb":8}}"#)
                .expect("clamp");
        assert_eq!(clamped.video.index_cache_max_mb, 128);
        assert_eq!(clamped.video.frame_cache_max_mb, 32);
        let clamped_hi =
            AppSettings::load_json(r#"{"video":{"frame_cache_max_mb":99999}}"#).expect("clamp hi");
        assert_eq!(clamped_hi.video.frame_cache_max_mb, 4096);
    }

    #[test]
    fn diff_json_reports_skip_serializing_resets_and_per_sub_maps_are_capped_to_64() {
        let mut s = AppSettings::default();
        s.automation.trace_level = 99;
        let json = serde_json::to_string(&s).expect("serialize invalid trace_level");
        let (loaded, changes) = AppSettings::load_json_with_report(&json).expect("load report");
        assert_eq!(loaded.automation.trace_level, 5);
        assert!(
            changes
                .iter()
                .any(|c| c.starts_with("automation.trace_level")),
            "expected diff_json report for clamped automation.trace_level, got {changes:?}"
        );

        let mut reset_s = AppSettings::default();
        reset_s.automation.trace_level = 9;
        reset_s.validate_and_clamp();
        // Manually test skip_serializing_if reset (automation omitted after reset to default).
        let raw_with_auto_reset = r#"{"automation":{"autoload_dirs":[],"extra_scripts":[],"trace_level":1,"safe_sandbox":true},"ui_state":{"recent_videos":["bad"]}}"#;
        let mut parsed = serde_json::from_str::<AppSettings>(raw_with_auto_reset).unwrap();
        let before = serde_json::to_value(&parsed).unwrap();
        parsed.ui_state.recent_videos.clear();
        let after = serde_json::to_value(&parsed).unwrap();
        let mut rep = Vec::new();
        diff_json("", &before, &after, &mut rep);
        assert!(
            rep.iter().any(|c| c.contains("ui_state.recent_videos")),
            "diff_json must report fields removed via skip_serializing_if: {rep:?}"
        );

        let mut capped = AppSettings::default();
        for i in 0..80 {
            capped
                .ui_state
                .recent_video_for_sub
                .insert(format!("sub_{i:03}.ass"), format!("vid_{i:03}.mkv"));
            capped
                .ui_state
                .recent_line_filter_for_sub
                .insert(format!("sub_{i:03}.ass"), "dialogue".to_owned());
        }
        capped.validate_and_clamp();
        assert_eq!(capped.ui_state.recent_video_for_sub.len(), 64);
        assert_eq!(capped.ui_state.recent_line_filter_for_sub.len(), 64);
        for i in 0..70 {
            capped.ui_state.second_sub_per_file.insert(
                format!("s_{i}.ass"),
                SecondSubFilePrefs {
                    path: Some(format!("sec_{i}.srt")),
                    ..SecondSubFilePrefs::default()
                },
            );
        }
        capped.validate_and_clamp();
        assert_eq!(capped.ui_state.second_sub_per_file.len(), 64);

        capped.ui_state.layout_presets.push(SavedLayoutPreset {
            name: "  Stream Setup  ".to_owned(),
            mode: "InvalidMode".to_owned(),
            top_height_ratio: 0.99,
            video_width_ratio: f32::NAN,
            audio_height_ratio: 0.55,
            detached_video: true,
        });
        capped.validate_and_clamp();
        assert_eq!(capped.ui_state.layout_presets.len(), 1);
        assert_eq!(capped.ui_state.layout_presets[0].name, "Stream Setup");
        assert_eq!(capped.ui_state.layout_presets[0].mode, "Full");
        assert!((capped.ui_state.layout_presets[0].top_height_ratio - 0.88).abs() < 1e-6);
        assert!((capped.ui_state.layout_presets[0].video_width_ratio - 0.52).abs() < 1e-6);
        let preset_json = capped.save_json().expect("save with preset");
        let back = AppSettings::load_json(&preset_json).expect("reload preset");
        assert_eq!(back.ui_state.layout_presets, capped.ui_state.layout_presets);
    }

    #[test]
    fn clamped_values_are_reported() {
        let mut s = AppSettings::default();
        s.general.undo_levels = 5;
        let json = s.save_json().unwrap();
        let (loaded, changes) = AppSettings::load_json_with_report(&json).unwrap();
        assert_eq!(loaded.general.undo_levels, 10);
        assert!(
            changes.iter().any(|c| c.starts_with("general.undo_levels")),
            "{changes:?}"
        );
        let (_, none) =
            AppSettings::load_json_with_report(&AppSettings::default().save_json().unwrap())
                .unwrap();
        assert!(none.is_empty(), "{none:?}");
    }

    #[test]
    fn audio_snap_defaults_and_clamping() {
        let mut s = AppSettings::default();
        assert!(s.audio.auto_snap_keyframes);
        assert!(s.audio.snap_to_lines);
        assert_eq!(s.audio.snap_distance_px, 10);

        s.audio.snap_distance_px = 0;
        s.validate_and_clamp();
        assert_eq!(s.audio.snap_distance_px, 1);

        s.audio.snap_distance_px = 500;
        s.validate_and_clamp();
        assert_eq!(s.audio.snap_distance_px, 64);
    }

    #[test]
    fn w19_g4_t06_horizontal_audio_zoom_roundtrips_entire_viewport_range() {
        for (input, expected) in [(0.1, 0.1), (24.0, 24.0), (-1.0, 0.1), (40.0, 24.0)] {
            let mut settings = AppSettings::default();
            settings.ui_state.audio_h_zoom = Some(input);
            let json = settings.save_json().expect("save horizontal zoom");
            let back = AppSettings::load_json(&json).expect("load horizontal zoom");
            assert_eq!(back.ui_state.audio_h_zoom, Some(expected));
            let mut serde_back: AppSettings = serde_json::from_str(&json).expect("serde load");
            serde_back.validate_and_clamp();
            assert_eq!(serde_back.ui_state.audio_h_zoom, Some(expected));
        }
    }

    #[test]
    fn ui_state_view_prefs_save_restart_restore() {
        let mut s = AppSettings::default();
        s.ui_state.audio_h_zoom = Some(2.5);
        s.ui_state.audio_link_zoom_volume = false;
        s.ui_state.grid_column_widths = Some([40.0; 12]);
        s.ui_state.layout_view_mode = "AudioAndSubs".to_owned();
        let json = s.save_json().expect("save");
        assert_eq!(json, serde_json::to_string_pretty(&s).expect("serde"));
        assert!(
            json.contains("\"audio_link_zoom_volume\": false"),
            "false audio_link_zoom_volume must be explicitly written to JSON"
        );
        let back = AppSettings::load_json(&json).expect("load");
        assert_eq!(back.ui_state.audio_h_zoom, Some(2.5));
        assert!(!back.ui_state.audio_link_zoom_volume);
        assert_eq!(back.ui_state.grid_column_widths, Some([40.0; 12]));
        assert_eq!(back.ui_state.layout_view_mode, "AudioAndSubs");
        // Defaults stay off the wire and come back as defaults.
        let def = AppSettings::load_json(&AppSettings::default().save_json().expect("save"))
            .expect("load default");
        assert_eq!(def.ui_state.audio_h_zoom, None);
        assert!(def.ui_state.audio_link_zoom_volume);
        assert_eq!(def.ui_state.layout_view_mode, "");
    }

    #[test]
    fn ui_state_all_fields_roundtrip_default_and_non_default() {
        // 1. Default values round-trip identically (and match serde output).
        let def = AppSettings::default();
        let def_json = def.save_json().expect("save default");
        assert_eq!(
            def_json,
            serde_json::to_string_pretty(&def).expect("serde default")
        );
        let def_back = AppSettings::load_json(&def_json).expect("load default");
        assert_eq!(def_back.ui_state, def.ui_state);

        // 2. Every single UiStatePrefs field set to a non-default value round-trips identically.
        let mut s = AppSettings::default();
        let mut recent_vid = std::collections::BTreeMap::new();
        recent_vid.insert("a.ass".to_owned(), "a.mkv".to_owned());
        let mut recent_flt = std::collections::BTreeMap::new();
        recent_flt.insert("a.ass".to_owned(), "karaoke".to_owned());
        s.ui_state = UiStatePrefs {
            audio_h_zoom_ms_per_px: 12.5,
            audio_v_zoom: 2.25,
            audio_volume: 0.65,
            audio_spectrum_mode: false,
            top_height_ratio: 0.45,
            video_width_ratio: 0.38,
            audio_height_ratio: 0.64,
            video_zoom_fit: false,
            video_zoom_tenths: 750,
            window_width: Some(1440.0),
            window_height: Some(900.0),
            window_x: Some(120.0),
            window_y: Some(80.0),
            window_maximized: true,
            dialogs_json: Some("{\"shift_ms\":1500}".to_owned()),
            sort_key: "Style".to_owned(),
            sort_reverse: true,
            sort_selected_only: true,
            export_format: "Srt".to_owned(),
            export_fps_enabled: true,
            export_fps_mode: "VfrToCfr".to_owned(),
            export_input_fps: 29.97,
            export_output_fps: 24.0,
            export_fps_reverse: true,
            export_clean_enabled: false,
            export_strip_garbage: false,
            export_strip_extra_info: false,
            export_strip_unused_styles: true,
            export_strip_comments: true,
            recent_video_for_sub: recent_vid,
            recent_line_filter_for_sub: recent_flt,
            audio_h_zoom: Some(3.25),
            audio_link_zoom_volume: false,
            grid_column_widths: Some([
                36.0, 42.0, 88.0, 88.0, 62.0, 92.0, 74.0, 74.0, 44.0, 44.0, 44.0, 420.0,
            ]),
            layout_view_mode: "VideoAndSubs".to_owned(),
            recent_videos: vec!["sample_video.mkv".to_owned()],
            recent_timecodes: vec!["sample_timecodes.txt".to_owned()],
            recent_keyframes: vec!["sample_keyframes.txt".to_owned()],
            recent_audios: vec!["sample_audio.flac".to_owned()],
            layout_presets: Vec::new(),
            second_sub_per_file: std::collections::BTreeMap::from([(
                "C:/subs/main.ass".to_owned(),
                SecondSubFilePrefs {
                    path: Some("C:/subs/ref.srt".to_owned()),
                    mkv_path: None,
                    mkv_track: None,
                    editable: true,
                    show_column: true,
                },
            )]),
            recent_video_for_sub_mru: Vec::new(),
            recent_line_filter_for_sub_mru: Vec::new(),
            second_sub_per_file_mru: Vec::new(),
        };
        let nondef_json = s.save_json().expect("save non-default");
        assert_eq!(
            nondef_json,
            serde_json::to_string_pretty(&s).expect("serde non-default")
        );
        let nondef_back = AppSettings::load_json(&nondef_json).expect("load non-default");
        assert_eq!(nondef_back.ui_state, s.ui_state);
    }

    #[test]
    fn save_json_matches_serde_pretty_output() {
        let def = AppSettings::default();
        assert_eq!(
            def.save_json().expect("save default"),
            serde_json::to_string_pretty(&def).expect("serde default"),
        );

        let mut custom = AppSettings::default();
        custom.general.language = "vi_VN \"quoted\"\\path\n\x08\x0c\x01".to_owned();
        custom.interface.grid_header_color = None;
        custom.spellcheck.dict_dir = Some(r"C:\dicts\vi".to_owned());
        custom.spellcheck.user_dictionary = vec!["Aegisub".to_owned(), "hlouis".to_owned()];
        custom.ui_state.window_width = Some(1440.0);
        custom.ui_state.dialogs_json = Some(r#"{"shift":100}"#.to_owned());
        custom.autosave.max_age_days = 7;
        custom.playback_speed = 1.5;
        custom.audio_eq_enabled = true;
        custom.audio_eq_active_preset = "dialogue_clarity".to_owned();
        custom.audio_eq_bands_db = [-3.0, -2.0, -1.0, 0.5, 2.0, 3.5, 4.0, 3.0, 1.0, -1.0];
        custom.audio_eq_profiles.push(AudioEqProfile {
            name: "Late Night".to_owned(),
            bands_db: [-2.0, -1.0, 0.0, 1.0, 2.0, 2.0, 1.0, 0.0, -1.0, -2.0],
        });
        custom.unknown.insert(
            "future_plugin".to_owned(),
            serde_json::json!({"enabled": true, "level": 3}),
        );
        assert_eq!(
            custom.save_json().expect("save custom"),
            serde_json::to_string_pretty(&custom).expect("serde custom"),
        );
    }

    #[test]
    fn wave2_playback_speed_and_eq_defaults_snapping_and_backcompat() {
        // Legacy JSON missing all Wave 2 fields must load with clean defaults.
        let legacy = r#"{"schema_version":3,"general":{"language":"vi_VN"}}"#;
        let loaded = AppSettings::load_json(legacy).expect("load legacy");
        assert!((loaded.playback_speed - 1.0).abs() < f64::EPSILON);
        assert!(!loaded.audio_eq_enabled);
        assert_eq!(loaded.audio_eq_active_preset, "flat");
        assert_eq!(loaded.audio_eq_bands_db, [0.0; 10]);
        assert_eq!(loaded.audio_eq_profiles.len(), 0);

        // Speed snapping & stepping.
        assert!((snap_playback_speed(f64::NAN) - 1.0).abs() < f64::EPSILON);
        assert!((snap_playback_speed(0.1) - 0.25).abs() < f64::EPSILON);
        assert!((snap_playback_speed(0.8) - 0.75).abs() < f64::EPSILON);
        assert!((snap_playback_speed(1.3) - 1.25).abs() < f64::EPSILON);
        assert!((snap_playback_speed(1.8) - 2.0).abs() < f64::EPSILON);
        assert!((snap_playback_speed(2.8) - 3.0).abs() < f64::EPSILON);
        assert!((snap_playback_speed(5.0) - 4.0).abs() < f64::EPSILON);
        assert!((step_playback_speed_up(1.0) - 1.25).abs() < f64::EPSILON);
        assert!((step_playback_speed_up(2.0) - 3.0).abs() < f64::EPSILON);
        assert!((step_playback_speed_up(3.0) - 4.0).abs() < f64::EPSILON);
        assert!((step_playback_speed_up(4.0) - 4.0).abs() < f64::EPSILON);
        assert!((step_playback_speed_down(1.0) - 0.75).abs() < f64::EPSILON);
        assert!((step_playback_speed_down(0.5) - 0.25).abs() < f64::EPSILON);
        assert!((step_playback_speed_down(0.25) - 0.25).abs() < f64::EPSILON);

        // EQ clamping & round-trip.
        let mut s = AppSettings {
            playback_speed: 1.48,
            audio_eq_enabled: true,
            audio_eq_active_preset: "   ".to_owned(),
            audio_eq_bands_db: [20.0, -25.0, f32::NAN, 3.5, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            ..AppSettings::default()
        };
        s.validate_and_clamp();
        assert!((s.playback_speed - 1.5).abs() < f64::EPSILON);
        assert_eq!(s.audio_eq_active_preset, "flat");
        assert!((s.audio_eq_bands_db[0] - 12.0).abs() < f32::EPSILON);
        assert!((s.audio_eq_bands_db[1] - (-12.0)).abs() < f32::EPSILON);
        assert!((s.audio_eq_bands_db[2] - 0.0).abs() < f32::EPSILON);
        assert!((s.audio_eq_bands_db[3] - 3.5).abs() < f32::EPSILON);
        let saved = s.save_json().expect("save");
        let reloaded = AppSettings::load_json(&saved).expect("reload");
        assert_eq!(reloaded, s);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn fast_load_matches_serde_across_all_cases_and_seeded_fuzz() {
        let check_equiv = |label: &str, json: &str, expect_fast_hit: Option<bool>| {
            let mut serde_val: AppSettings =
                serde_json::from_str(json).unwrap_or_else(|e| panic!("{label}: serde failed: {e}"));
            if let Some(fast_raw) = fast_load::try_parse(json) {
                assert_ne!(expect_fast_hit, Some(false), "{label}: expected fallback");
                assert_eq!(fast_raw, serde_val, "{label}: raw fast_load != serde");
            } else {
                assert_ne!(expect_fast_hit, Some(true), "{label}: expected fast hit");
            }
            serde_val.migrate();
            serde_val.validate_and_clamp();
            let loaded = AppSettings::load_json(json)
                .unwrap_or_else(|e| panic!("{label}: load_json failed: {e}"));
            assert_eq!(
                loaded, serde_val,
                "{label}: load_json != serde+migrate+clamp"
            );
        };

        // 1. Default settings.
        let def = AppSettings::default();
        let def_json = def.save_json().expect("save def");
        check_equiv("default", &def_json, Some(true));

        // 2. Full non-default settings (every field non-default, including Unicode).
        let mut full = AppSettings {
            schema_version: 2,
            ..AppSettings::default()
        };
        full.general.language = "vi_VN".to_owned();
        full.general.check_for_updates = false;
        full.general.max_recent_files = 32;
        full.general.undo_levels = 1234;
        full.appearance.theme_mode = ThemeMode::EyeComfortDark;
        full.appearance.eye_comfort_strength = 75;
        full.appearance.eye_comfort_schedule_enabled = true;
        full.appearance.eye_comfort_from_min = 1320;
        full.appearance.eye_comfort_to_min = 420;
        full.appearance.show_performance_overlay = true;
        full.appearance.grid_font_face = "Noto Sans Tiếng Việt".to_owned();
        full.appearance.grid_font_size = 13;
        full.appearance.edit_box_font_face = "JetBrains Mono".to_owned();
        full.appearance.edit_box_font_size = 14;
        full.interface.show_toolbar = false;
        full.interface.show_video = false;
        full.interface.show_audio = false;
        full.interface.hide_overrides_mode = 2;
        full.interface.hidden_tag_marker = HiddenTagMarker::AegisubSun;
        full.interface.hide_karaoke_only_markers = true;
        full.interface.show_col_layer = true;
        full.interface.show_col_actor = true;
        full.interface.show_col_effect = true;
        full.interface.show_col_margins = true;
        full.interface.show_col_cps = false;
        full.interface.grid_header_color = Some([10, 20, 30, 255]);
        full.interface.grid_line_num_color = None;
        full.audio.provider = "FFmpegSource".to_owned();
        full.audio.spectrum = false;
        full.audio.spectrum_quality = 3;
        full.audio.spectrum_cutoff = -12;
        full.audio.medusa_hotkeys = true;
        full.audio.auto_focus = false;
        full.audio.auto_commit = false;
        full.audio.lead_in_ms = 150;
        full.audio.lead_out_ms = 250;
        full.audio.cache_ram_mb = 1024;
        full.audio.auto_snap_keyframes = false;
        full.audio.snap_to_lines = false;
        full.audio.snap_distance_px = 18;
        full.audio.smart_timing = false;
        full.audio.spatial_audio = false;
        full.video.provider = "FFmpegSource".to_owned();
        full.video.subtitle_provider = "libass".to_owned();
        full.video.default_zoom_idx = 3;
        full.video.fast_jump_step = 25;
        full.video.check_script_res = 1;
        full.video.detached_video = true;
        full.video.detached_video_x = -40;
        full.video.detached_video_y = 120;
        full.video.detached_video_w = 1280;
        full.video.detached_video_h = 720;
        full.video.idle_preindex_siblings = true;
        full.video.index_cache_max_mb = 4096;
        full.video.scene_detection = true;
        full.video.frame_cache_max_mb = 512;
        full.video.hdr_mode = HdrDisplayMode::ToneMapSdr;
        full.video.deinterlace_mode = DeinterlaceMode::TopFieldFirst;
        full.timing.default_duration_ms = 3500;
        full.timing.enable_lead_in = false;
        full.timing.enable_lead_out = false;
        full.timing.enable_adjacent = false;
        full.timing.enable_keyframe = false;
        full.timing.adjacent_threshold_ms = 450;
        full.timing.adjacent_bias = 0.625;
        full.timing.key_start_before = 8;
        full.timing.key_start_after = 4;
        full.timing.key_end_before = 12;
        full.timing.key_end_after = 9;
        full.autosave.enabled = false;
        full.autosave.interval_seconds = 120;
        full.autosave.on_every_change = true;
        full.autosave.backup_enabled = false;
        full.autosave.keep_count = 25;
        full.autosave.max_age_days = 30;
        full.paths.autosave_dir = "D:/subs/autosave".to_owned();
        full.paths.autobackup_dir = "D:/subs/backup".to_owned();
        full.paths.styles_catalog_dir = "D:/subs/catalog".to_owned();
        full.spellcheck.enabled = false;
        full.spellcheck.language = "vi".to_owned();
        full.spellcheck.tone_style = "modern".to_owned();
        full.spellcheck.dict_dir = Some("D:/dicts/Tiếng Việt".to_owned());
        full.spellcheck.user_dictionary = vec![
            "Naozumi".to_owned(),
            "Kurosaka".to_owned(),
            "Ầữỗ".to_owned(),
        ];
        full.advanced.worker_threads = 8;
        full.advanced.hardware_decode = false;
        full.advanced.log_max_entries = 25_000;
        full.playback_speed = 1.25;
        full.audio_eq_enabled = true;
        full.audio_eq_active_preset = "action_dramatic".to_owned();
        full.audio_eq_bands_db = [4.5, 3.5, 2.0, 0.5, -0.5, 0.5, 2.0, 3.0, 3.5, 2.5];
        full.audio_eq_profiles.push(AudioEqProfile {
            name: "Studio".to_owned(),
            bands_db: [0.0, 1.0, 2.0, 1.0, 0.0, -1.0, 0.0, 1.0, 2.0, 1.0],
        });
        let full_json = full.save_json().expect("save full");
        check_equiv("full_non_default", &full_json, Some(true));

        // 3. Old v1/v2 files with missing fields + empty sub-objects.
        check_equiv(
            "v1_missing_fields",
            r#"{"schema_version":1,"appearance":{"theme_mode":"EyeComfortDark","eye_comfort_strength":0},"autosave":{"interval_seconds":2}}"#,
            Some(true),
        );
        check_equiv(
            "empty_subobjects",
            r#"{"general":{},"appearance":{},"interface":{},"audio":{},"video":{},"timing":{},"autosave":{},"paths":{},"spellcheck":{},"advanced":{}}"#,
            Some(true),
        );

        // 4. Unknown keys -> must fall back cleanly to serde_json.
        check_equiv(
            "unknown_top_level",
            r#"{"schema_version":2,"future_plugin":{"enabled":true,"n":7}}"#,
            Some(false),
        );
        check_equiv(
            "unknown_nested_field",
            r#"{"general":{"language":"vi","future_flag":true}}"#,
            Some(false),
        );

        // 5. Escapes & Unicode escapes -> must fall back cleanly to serde_json.
        check_equiv(
            "escaped_strings",
            r#"{"general":{"language":"vi \"quoted\" \\path\n\u0041"}}"#,
            Some(false),
        );

        // 6. Extra whitespace, tabs, and CRLF.
        let crlf_json = format!("  \t\r\n{}\r\n  ", full_json.replace('\n', "\r\n\t "));
        check_equiv("extra_ws_crlf", &crlf_json, Some(true));

        // 7. 300 seeded randomly generated settings.
        let mut seed = 0x1234_5678u32;
        let mut next_u32 = || -> u32 {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let themes = [
            ThemeMode::System,
            ThemeMode::Light,
            ThemeMode::Dark,
            ThemeMode::EyeComfortLight,
            ThemeMode::EyeComfortDark,
            ThemeMode::AquaSplash,
            ThemeMode::EyeComfortAquaSplash,
        ];
        let markers = [
            HiddenTagMarker::AegisubCircle,
            HiddenTagMarker::SmallDot,
            HiddenTagMarker::AegisubSun,
            HiddenTagMarker::None,
        ];
        let langs = ["en_US", "vi_VN", "auto", "ja_JP", "Tiếng Việt"];
        let tones = ["traditional", "modern"];

        for case in 0..300usize {
            let mut s = AppSettings {
                schema_version: if next_u32() % 5 == 0 { 1 } else { 2 },
                ..AppSettings::default()
            };
            s.general.language =
                langs[usize::try_from(next_u32()).unwrap_or(0) % langs.len()].to_owned();
            s.general.check_for_updates = next_u32() % 2 == 0;
            s.general.max_recent_files = next_u32() % 80;
            s.general.undo_levels = next_u32() % 2000;
            s.appearance.theme_mode =
                themes[usize::try_from(next_u32()).unwrap_or(0) % themes.len()];
            s.appearance.eye_comfort_strength = u8::try_from(next_u32() % 120).unwrap_or(0);
            s.appearance.eye_comfort_schedule_enabled = next_u32() % 2 == 0;
            s.appearance.eye_comfort_from_min = u16::try_from(next_u32() % 1600).unwrap_or(0);
            s.appearance.eye_comfort_to_min = u16::try_from(next_u32() % 1600).unwrap_or(0);
            s.appearance.show_performance_overlay = next_u32() % 2 == 0;
            s.appearance.grid_font_size = next_u32() % 80;
            s.appearance.edit_box_font_size = next_u32() % 80;
            s.interface.hide_overrides_mode = u8::try_from(next_u32() % 4).unwrap_or(0);
            s.interface.hidden_tag_marker =
                markers[usize::try_from(next_u32()).unwrap_or(0) % markers.len()];
            s.interface.hide_karaoke_only_markers = next_u32() % 2 == 0;
            s.interface.grid_header_color = if next_u32() % 3 == 0 {
                None
            } else {
                Some([
                    u8::try_from(next_u32() & 0xff).unwrap_or(0),
                    u8::try_from(next_u32() & 0xff).unwrap_or(0),
                    u8::try_from(next_u32() & 0xff).unwrap_or(0),
                    255,
                ])
            };
            s.audio.spectrum = next_u32() % 2 == 0;
            s.audio.spectrum_cutoff = i64::from(next_u32() % 100) - 50;
            s.audio.smart_timing = next_u32() % 2 == 0;
            s.audio.spatial_audio = next_u32() % 2 == 0;
            s.video.detached_video = next_u32() % 2 == 0;
            s.video.detached_video_x = i32::try_from(next_u32() % 400).unwrap_or(0) - 200;
            s.video.detached_video_y = i32::try_from(next_u32() % 400).unwrap_or(0) - 200;
            s.timing.adjacent_bias = f64::from(next_u32() % 100) / 100.0;
            s.autosave.max_age_days = if next_u32() % 3 == 0 {
                14
            } else {
                next_u32() % 60
            };
            s.spellcheck.enabled = next_u32() % 2 == 0;
            s.spellcheck.tone_style =
                tones[usize::try_from(next_u32()).unwrap_or(0) % tones.len()].to_owned();
            s.spellcheck.dict_dir = if next_u32() % 2 == 0 {
                None
            } else {
                Some(format!("dicts/case_{case}"))
            };
            let n_words = usize::try_from(next_u32() % 4).unwrap_or(0);
            s.spellcheck.user_dictionary =
                (0..n_words).map(|w| format!("Word{case}_{w}")).collect();
            s.playback_speed = PLAYBACK_SPEED_STEPS
                [usize::try_from(next_u32()).unwrap_or(0) % PLAYBACK_SPEED_STEPS.len()];
            s.audio_eq_enabled = next_u32() % 2 == 0;
            let mut j = s.save_json().expect("save random");
            if case % 4 == 0 {
                j = j.replace('\n', "\r\n");
            }
            check_equiv(&format!("seeded_{case}"), &j, Some(true));
        }
    }

    #[test]
    fn fast_load_matches_serde_on_duplicates_non_rfc_numbers_and_non_finite_clamp() {
        // Duplicate top-level sections must replace, not merge.
        let dup_top = r#"{"general":{"max_recent_files":5},"general":{"undo_levels":50}}"#;
        let loaded = AppSettings::load_json(dup_top).expect("dup top");
        let expected: AppSettings = serde_json::from_str(dup_top).expect("serde dup top");
        assert_eq!(
            loaded.general.max_recent_files,
            expected.general.max_recent_files
        );
        assert_eq!(loaded.general.undo_levels, expected.general.undo_levels);

        // Duplicate keys inside a section must error like serde_json.
        assert!(
            AppSettings::load_json(r#"{"general":{"undo_levels":50,"undo_levels":60}}"#).is_err()
        );

        // Overflowing floats and non-RFC-8259 numbers must error like serde_json.
        for bad in [
            r#"{"ui_state":{"export_input_fps":1e400}}"#,
            r#"{"timing":{"adjacent_bias":+0.5}}"#,
            r#"{"timing":{"adjacent_bias":.5}}"#,
            r#"{"timing":{"adjacent_bias":1.}}"#,
            r#"{"schema_version":01}"#,
            r#"{"audio":{"spectrum_cutoff":- 5}}"#,
        ] {
            assert!(
                AppSettings::load_json(bad).is_err(),
                "expected Err for {bad}"
            );
        }

        // Non-finite floats are sanitized by validate_and_clamp so save_json stays reloadable.
        let mut s = AppSettings::default();
        s.timing.adjacent_bias = f64::NAN;
        s.ui_state.export_input_fps = f64::INFINITY;
        s.ui_state.window_width = Some(f32::NAN);
        s.validate_and_clamp();
        assert!(AppSettings::load_json(&s.save_json().expect("save")).is_ok());
    }

    #[test]
    fn import_from_aegisub_preserves_audio_video_and_tpp_settings_and_handles_bom() {
        let mut imported = ImportedSettings::default();
        imported.audio.provider = "BestSource".to_owned();
        imported.audio.spectrum_quality = 3;
        imported.audio.spectrum_cutoff = -10;
        imported.audio.medusa_hotkeys = true;
        imported.video.provider = "BestSource".to_owned();
        imported.video.subtitle_provider = "libass".to_owned();
        imported.video.default_zoom = 11;
        imported.video.fast_jump_step = 25;
        imported.video.check_script_res = 1;
        imported.timing.enable_lead_in = false;
        imported.timing.enable_lead_out = false;
        imported.timing.enable_adjacent = false;
        imported.timing.enable_keyframe = false;
        imported.timing.adjacent_threshold_ms = 450;
        imported.timing.adjacent_bias = 0.75;
        imported.timing.key_start_before = 8;
        imported.timing.key_start_after = 4;
        imported.timing.key_end_before = 12;
        imported.timing.key_end_after = 9;

        let mut settings = AppSettings::default();
        settings.import_from_aegisub(&imported);
        assert_eq!(settings.audio.provider, "BestSource");
        assert_eq!(settings.audio.spectrum_quality, 3);
        assert_eq!(settings.audio.spectrum_cutoff, -10);
        assert!(settings.audio.medusa_hotkeys);
        assert_eq!(settings.video.provider, "BestSource");
        assert_eq!(settings.video.default_zoom_idx, 7);
        assert_eq!(settings.video.fast_jump_step, 25);
        assert_eq!(settings.video.check_script_res, 1);
        assert!(!settings.timing.enable_lead_in);
        assert!(!settings.timing.enable_adjacent);
        assert_eq!(settings.timing.adjacent_threshold_ms, 450);
        assert!((settings.timing.adjacent_bias - 0.75).abs() < f64::EPSILON);
        assert_eq!(settings.timing.key_start_before, 8);
        assert_eq!(settings.timing.key_end_after, 9);

        // UTF-8 BOM prefix is accepted cleanly on load_json and load_json_with_report.
        let bom_json = format!("\u{FEFF}{DEFAULT_SETTINGS_JSON}");
        assert_eq!(
            AppSettings::load_json(&bom_json).expect("bom load"),
            AppSettings::default()
        );
        let (rep_loaded, changes) =
            AppSettings::load_json_with_report(&bom_json).expect("bom report");
        assert_eq!(rep_loaded, AppSettings::default());
        assert_eq!(changes, Vec::<String>::new());

        // Negative timing thresholds are clamped to >= 0.
        let neg = AppSettings::load_json(
            r#"{"timing":{"adjacent_threshold_ms":-10,"key_start_before":-5}}"#,
        )
        .expect("neg clamp");
        assert_eq!(neg.timing.adjacent_threshold_ms, 0);
        assert_eq!(neg.timing.key_start_before, 0);
    }

    #[test]
    fn hdr_and_deinterlace_settings_roundtrip_and_backward_compat() {
        // Older settings files omitting hdr_mode/deinterlace_mode default to Auto and Off.
        let legacy = AppSettings::load_json(r#"{"video":{"provider":"BestSource"}}"#)
            .expect("legacy video settings");
        assert_eq!(legacy.video.hdr_mode, HdrDisplayMode::Auto);
        assert_eq!(legacy.video.deinterlace_mode, DeinterlaceMode::Off);

        for hdr in [
            HdrDisplayMode::Auto,
            HdrDisplayMode::HdrPassthrough,
            HdrDisplayMode::ToneMapSdr,
        ] {
            for deint in [
                DeinterlaceMode::Auto,
                DeinterlaceMode::TopFieldFirst,
                DeinterlaceMode::BottomFieldFirst,
                DeinterlaceMode::Off,
            ] {
                let mut s = AppSettings::default();
                s.video.hdr_mode = hdr;
                s.video.deinterlace_mode = deint;
                let fast = s.save_json().expect("fast save");
                let serde_pretty = serde_json::to_string_pretty(&s).expect("serde pretty");
                assert_eq!(fast, serde_pretty);
                let back = AppSettings::load_json(&fast).expect("reload");
                assert_eq!(back.video.hdr_mode, hdr);
                assert_eq!(back.video.deinterlace_mode, deint);
            }
        }
    }

    #[test]
    fn fast_load_roundtrips_all_six_wave_5_to_9_non_default_fields() {
        let mut s = AppSettings::default();
        s.video.hdr_mode = HdrDisplayMode::ToneMapSdr;
        s.video.deinterlace_mode = DeinterlaceMode::BottomFieldFirst;
        s.ui_state.audio_h_zoom = Some(2.75);
        s.ui_state.audio_link_zoom_volume = false;
        s.ui_state.grid_column_widths = Some([
            32.0, 72.0, 72.0, 96.0, 96.0, 96.0, 48.0, 48.0, 48.0, 44.0, 320.0, 80.0,
        ]);
        s.ui_state.layout_view_mode = "VideoAndSubs".to_owned();
        s.ui_state.recent_videos = vec!["clip_a.mkv".to_owned(), "clip_b.mkv".to_owned()];
        s.ui_state.recent_timecodes = vec!["tc_v2.txt".to_owned()];
        s.ui_state.recent_keyframes = vec!["kf_v1.txt".to_owned()];
        s.ui_state.recent_audios = vec!["audio_a.ogg".to_owned(), "audio_b.wav".to_owned()];

        let saved = s.save_json().expect("save");
        let parsed = fast_load::try_parse(&saved).expect(
            "canonical save_json with all 6 Wave 5-9 non-default fields must hit fast_load",
        );
        assert_eq!(parsed, s);

        let compact = serde_json::to_string(&s).expect("compact serde");
        let parsed_compact = fast_load::try_parse(&compact).expect(
            "general fast_load path with all 6 Wave 5-9 non-default fields must hit fast_load",
        );
        assert_eq!(parsed_compact, s);

        let mut dup = AppSettings::default();
        dup.ui_state.recent_videos = (0..15).map(|i| format!("v{}.mkv", i % 12)).collect();
        dup.validate_and_clamp();
        assert_eq!(dup.ui_state.recent_videos.len(), 10);
        assert_eq!(dup.ui_state.recent_videos[0], "v0.mkv");

        // #136-ui: recent_videos / timecodes / keyframes / audios honor `general.max_recent_files`.
        let mut custom_max = AppSettings::default();
        custom_max.general.max_recent_files = 25;
        custom_max.ui_state.recent_videos = (0..40).map(|i| format!("rv_{i}.mkv")).collect();
        custom_max.validate_and_clamp();
        assert_eq!(custom_max.ui_state.recent_videos.len(), 25);
        assert_eq!(custom_max.ui_state.recent_videos[24], "rv_24.mkv");
    }

    #[test]
    fn automation_settings_roundtrip_and_default_fast_path() {
        let def = AppSettings::default();
        let def_json = def.save_json().expect("default save");
        assert!(!def_json.contains("\"automation\""));

        let mut custom = def;
        custom
            .automation
            .autoload_dirs
            .push("macros/autoload".to_owned());
        custom
            .automation
            .extra_scripts
            .push("custom/fade.lua".to_owned());
        custom.automation.trace_level = 4;
        custom.automation.safe_sandbox = false;
        let saved = custom.save_json().expect("save custom");
        let serde_pretty = serde_json::to_string_pretty(&custom).expect("serde pretty");
        assert_eq!(saved, serde_pretty);
        let fast_parsed = fast_load::try_parse(&saved).expect("fast_load automation");
        assert_eq!(fast_parsed, custom);
        let loaded = AppSettings::load_json(&saved).expect("load_json");
        assert_eq!(loaded, custom);
    }

    #[test]
    fn spatial_sound_mode_defaults_legacy_compat_and_serde_roundtrip() {
        let mut prefs = AudioPrefs::default();
        assert_eq!(prefs.spatial_mode, SpatialSoundMode::Auto);
        assert_eq!(prefs.effective_spatial_mode(), SpatialSoundMode::Auto);

        // Legacy spatial_audio=false with default spatial_mode maps to Off cleanly.
        prefs.spatial_audio = false;
        assert_eq!(prefs.effective_spatial_mode(), SpatialSoundMode::Off);

        for mode in [
            SpatialSoundMode::Auto,
            SpatialSoundMode::System,
            SpatialSoundMode::HLouis,
            SpatialSoundMode::Off,
        ] {
            prefs.set_spatial_mode(mode);
            assert_eq!(prefs.spatial_mode, mode);
            assert_eq!(prefs.effective_spatial_mode(), mode);
            assert_eq!(prefs.spatial_audio, !matches!(mode, SpatialSoundMode::Off));

            let json = serde_json::to_string(&prefs).expect("serialize AudioPrefs");
            let back: AudioPrefs = serde_json::from_str(&json).expect("deserialize AudioPrefs");
            assert_eq!(back, prefs);
            assert_eq!(back.effective_spatial_mode(), mode);
        }
    }

    #[test]
    fn theme_mode_defaults_to_light_and_aqua_splash_roundtrips() {
        assert_eq!(ThemeMode::default(), ThemeMode::Light);
        let def = AppSettings::default();
        assert_eq!(def.appearance.theme_mode, ThemeMode::Light);

        for mode in [ThemeMode::AquaSplash, ThemeMode::EyeComfortAquaSplash] {
            let mut s = AppSettings::default();
            s.appearance.theme_mode = mode;
            let saved = s.save_json().expect("save");
            assert_eq!(
                saved,
                serde_json::to_string_pretty(&s).expect("serde"),
                "pretty json mismatch for {mode:?}"
            );
            let fast = fast_load::try_parse(&saved).expect("fast_load");
            assert_eq!(fast.appearance.theme_mode, mode);
            let loaded = AppSettings::load_json(&saved).expect("load_json");
            assert_eq!(loaded.appearance.theme_mode, mode);
        }
    }

    #[test]
    fn w14_6b_ui_157_legacy_unknown_second_sub_per_file_migrates_to_typed_ui_state() {
        let raw = r#"{
  "schema_version": 3,
  "second_sub_per_file": {
    "d:/show/ep01.ass": {
      "path": "d:/show/ep01.en.srt",
      "editable": true,
      "show_column": true
    },
    "d:/show/ep02.ass": {
      "mkv_path": "d:/show/ep02.mkv",
      "mkv_track": 3,
      "editable": false,
      "show_column": true
    }
  }
}"#;
        let loaded = AppSettings::load_json(raw).expect("load legacy second_sub_per_file");
        assert!(!loaded.unknown.contains_key("second_sub_per_file"));
        assert_eq!(loaded.ui_state.second_sub_per_file.len(), 2);
        let ep1 = loaded
            .ui_state
            .second_sub_per_file
            .get("d:/show/ep01.ass")
            .expect("ep1");
        assert_eq!(ep1.path.as_deref(), Some("d:/show/ep01.en.srt"));
        assert!(ep1.editable);
        assert!(ep1.show_column);
        let ep2 = loaded
            .ui_state
            .second_sub_per_file
            .get("d:/show/ep02.ass")
            .expect("ep2");
        assert_eq!(ep2.mkv_path.as_deref(), Some("d:/show/ep02.mkv"));
        assert_eq!(ep2.mkv_track, Some(3));
        let round = AppSettings::load_json(&loaded.save_json().expect("save")).expect("reload");
        assert_eq!(round, loaded);
    }

    #[test]
    fn w16_schema_v4_defaults_and_fast_path_parity() {
        // 1. Default values & exact byte parity with serde_json + fast_load hit.
        let def = AppSettings::default();
        assert_eq!(def.schema_version, 4);
        assert_eq!(def.general.autoload_linked_files, LinkedFilesMode::Ask);
        assert!(def.general.save_ui_state_in_script);
        assert_eq!(def.appearance.grid_font_face, "HLouis Sans");
        assert_eq!(def.appearance.edit_box_font_face, "HLouis Sans");
        assert_eq!(def.timing.default_duration_ms, 3000);
        assert_eq!(def.video.default_zoom_idx, 8);
        assert_eq!(def.video.fast_jump_step, 6);
        assert!(def.video.auto_open_audio);
        assert!(def.video.show_keyframes_slider);
        assert!(def.video.visual_tools_on_hover_only);
        assert_eq!(def.video.screenshot_path, "?video");
        assert!(def.video.use_first_video_res);
        assert_eq!(def.video.default_res_x, 1920);
        assert_eq!(def.video.default_res_y, 1080);
        assert_eq!(def.audio.spectrum_scheme, 0);
        assert!(!def.audio.wheel_default_zoom);
        assert!(!def.audio.lock_scroll_on_cursor);
        assert!(!def.audio.play_on_video_step);
        assert!(def.audio.left_drag_moves_end);
        assert_eq!(def.audio.inactive_lines_mode, 1);
        assert!(!def.audio.include_commented_inactive);
        assert!(def.audio.draw_keyframes_dialogue);
        assert!(def.audio.draw_keyframes_karaoke);
        assert!(def.audio.draw_cursor_time);
        assert!(def.audio.draw_video_position);
        assert!(def.interface.enable_call_tips);
        assert!(def.interface.overwrite_time_boxes);
        assert!(!def.interface.shift_enter_adds_soft_break);
        assert!(def.interface.enable_syntax_highlighting);
        assert!(def.interface.skip_whitespace_translation);
        assert_eq!(def.interface.max_chars_per_line, 40);
        assert_eq!(def.interface.cps_warn_threshold, 16);
        assert_eq!(def.interface.cps_error_threshold, 25);
        assert!(def.interface.ignore_whitespace);
        assert!(def.interface.ignore_punctuation);
        assert!(def.interface.highlight_visible_subtitles);

        let def_saved = def.save_json().expect("save default v4");
        assert_eq!(def_saved, DEFAULT_SETTINGS_JSON);
        assert_eq!(
            def_saved,
            serde_json::to_string_pretty(&def).expect("serde default v4")
        );
        assert_eq!(
            fast_load::try_parse(&def_saved).expect("fast_load default v4"),
            def
        );

        // 2. Every new v4 field mutated hits both canonical and compact fast_load + matches serde.
        let mut custom = AppSettings::default();
        custom.general.autoload_linked_files = LinkedFilesMode::Always;
        custom.general.save_ui_state_in_script = false;
        custom.audio.spectrum_scheme = 2;
        custom.audio.wheel_default_zoom = true;
        custom.audio.lock_scroll_on_cursor = true;
        custom.audio.play_on_video_step = true;
        custom.audio.left_drag_moves_end = false;
        custom.audio.inactive_lines_mode = 3;
        custom.audio.include_commented_inactive = true;
        custom.audio.draw_keyframes_dialogue = false;
        custom.audio.draw_keyframes_karaoke = false;
        custom.audio.draw_cursor_time = false;
        custom.audio.draw_video_position = false;
        custom.video.auto_open_audio = false;
        custom.video.show_keyframes_slider = false;
        custom.video.visual_tools_on_hover_only = false;
        custom.video.screenshot_path = "C:/shots".to_owned();
        custom.video.use_first_video_res = false;
        custom.video.default_res_x = 1280;
        custom.video.default_res_y = 720;
        custom.interface.enable_call_tips = false;
        custom.interface.overwrite_time_boxes = false;
        custom.interface.shift_enter_adds_soft_break = true;
        custom.interface.enable_syntax_highlighting = false;
        custom.interface.skip_whitespace_translation = false;
        custom.interface.max_chars_per_line = 55;
        custom.interface.cps_warn_threshold = 18;
        custom.interface.cps_error_threshold = 28;
        custom.interface.ignore_whitespace = false;
        custom.interface.ignore_punctuation = false;
        custom.interface.highlight_visible_subtitles = false;

        let custom_saved = custom.save_json().expect("save custom v4");
        assert_eq!(
            custom_saved,
            serde_json::to_string_pretty(&custom).expect("serde custom v4")
        );
        assert_eq!(
            fast_load::try_parse(&custom_saved).expect("canonical fast_load custom v4"),
            custom
        );
        let compact = serde_json::to_string(&custom).expect("compact serde v4");
        assert_eq!(
            fast_load::try_parse(&compact).expect("general fast_load custom v4"),
            custom
        );
    }

    #[test]
    fn w16_schema_v4_migration_and_clamping() {
        // 1. v3 -> v4 migration.
        let v3_raw = r#"{
            "schema_version": 3,
            "appearance": { "grid_font_face": "Tahoma", "edit_box_font_face": "Consolas" },
            "interface": { "show_col_layer": false, "show_col_actor": false, "show_col_effect": false, "show_col_margins": false },
            "video": { "default_zoom_idx": 0 },
            "ui_state": { "video_zoom_tenths": 125 }
        }"#;
        let migrated = AppSettings::load_json(v3_raw).expect("migrate v3 -> v4");
        assert_eq!(migrated.schema_version, 4);
        assert!(migrated.interface.show_col_layer);
        assert!(migrated.interface.show_col_actor);
        assert!(migrated.interface.show_col_effect);
        assert!(migrated.interface.show_col_margins);
        assert_eq!(migrated.ui_state.video_zoom_tenths, 250);
        assert_eq!(migrated.video.default_zoom_idx, 1);
        assert_eq!(migrated.appearance.grid_font_face, "HLouis Sans");
        assert_eq!(migrated.appearance.edit_box_font_face, "HLouis Sans");

        // Custom non-Tahoma/non-Consolas fonts survive v3 -> v4 migration.
        let v3_custom_fonts = r#"{
            "schema_version": 3,
            "appearance": { "grid_font_face": "Segoe UI", "edit_box_font_face": "JetBrains Mono" }
        }"#;
        let migrated_custom = AppSettings::load_json(v3_custom_fonts).expect("migrate custom");
        assert_eq!(migrated_custom.appearance.grid_font_face, "Segoe UI");
        assert_eq!(
            migrated_custom.appearance.edit_box_font_face,
            "JetBrains Mono"
        );

        // 4. validate_and_clamp bounds for all new fields.
        let mut bad = AppSettings::default();
        bad.ui_state.video_zoom_tenths = 100;
        bad.video.default_zoom_idx = 0;
        bad.audio.spectrum_scheme = 9;
        bad.audio.inactive_lines_mode = 9;
        bad.video.default_res_x = 16;
        bad.video.default_res_y = 99_999;
        bad.interface.max_chars_per_line = 0;
        bad.interface.cps_warn_threshold = 40;
        bad.interface.cps_error_threshold = 20; // below warn -> clamped to >= warn
        bad.validate_and_clamp();
        assert_eq!(bad.ui_state.video_zoom_tenths, 250);
        assert_eq!(bad.video.default_zoom_idx, 1);
        assert_eq!(bad.audio.spectrum_scheme, 3);
        assert_eq!(bad.audio.inactive_lines_mode, 3);
        assert_eq!(bad.video.default_res_x, 64);
        assert_eq!(bad.video.default_res_y, 16_384);
        assert_eq!(bad.interface.max_chars_per_line, 1);
        assert_eq!(bad.interface.cps_warn_threshold, 40);
        assert_eq!(bad.interface.cps_error_threshold, 40);
    }

    #[test]
    fn w16_aegisub_settings_conflict_scanner_and_keep_hlouis_import() {
        let mut current = AppSettings::default();
        current.video.provider = "BestSource".to_owned();
        current.audio.provider = "BestSource".to_owned();

        let mut imported = ImportedSettings::default();
        imported.grid.font_face = "Tahoma".to_owned();
        imported.layout.edit_box_font_face = "Consolas".to_owned();
        imported.video.default_zoom = 0; // 12.5% removed in HLouisSub
        imported.video.provider = "FFmpegSource".to_owned();
        imported.audio.provider = "FFmpegSource".to_owned();
        imported.autosave.load_linked_files = 2; // Always
        imported.audio.lead_in_ms = 123;

        let conflicts = current.scan_aegisub_settings_conflicts(&imported);
        assert_eq!(conflicts.len(), 5, "conflicts={conflicts:?}");
        assert!(
            conflicts
                .iter()
                .any(|c| c.label == "Grid Font" && c.aegisub_value == "Tahoma")
        );
        assert!(
            conflicts
                .iter()
                .any(|c| c.label == "Edit Box Font" && c.aegisub_value == "Consolas")
        );
        assert!(
            conflicts
                .iter()
                .any(|c| c.label == "Default Video Zoom" && c.aegisub_value == "12.5%")
        );
        assert!(
            conflicts
                .iter()
                .any(|c| c.label == "Video Provider" && c.hlouis_value == "BestSource")
        );
        assert!(
            conflicts
                .iter()
                .any(|c| c.label == "Audio Provider" && c.hlouis_value == "BestSource")
        );

        // Keep HLouis defaults: protects fonts, zoom, BestSource while still importing lead-in & linked files.
        let mut kept = current.clone();
        kept.import_from_aegisub_keep_hlouis(&imported);
        assert_eq!(kept.appearance.grid_font_face, "HLouis Sans");
        assert_eq!(kept.appearance.edit_box_font_face, "HLouis Sans");
        assert_eq!(kept.video.default_zoom_idx, 8);
        assert_eq!(kept.video.provider, "BestSource");
        assert_eq!(kept.audio.provider, "BestSource");
        assert_eq!(kept.audio.lead_in_ms, 123);
        assert_eq!(kept.general.autoload_linked_files, LinkedFilesMode::Always);

        // Full overwrite import still clamps 12.5% (0) up to 25% (1).
        let mut overwritten = current;
        overwritten.import_from_aegisub(&imported);
        assert_eq!(overwritten.appearance.grid_font_face, "Tahoma");
        assert_eq!(overwritten.appearance.edit_box_font_face, "Consolas");
        assert_eq!(overwritten.video.default_zoom_idx, 1);
        assert_eq!(overwritten.video.provider, "FFmpegSource");
        assert_eq!(overwritten.audio.provider, "FFmpegSource");
    }

    #[test]
    fn per_file_maps_evict_least_recently_used_not_alphabetical() {
        let mut s = AppSettings::default();
        let kept_key = r"C:\A\ep01.ass".to_owned();

        // Populate 64 entries starting with `C:\A\ep01.ass` (alphabetically smallest!), then
        // `C:\B\ep02.ass` through `C:\B\ep64.ass`.
        s.ui_state
            .record_video_for_sub(kept_key.clone(), r"C:\A\ep01.mkv".to_owned());
        s.ui_state
            .record_line_filter_for_sub(kept_key.clone(), "dialogue".to_owned());
        s.ui_state.record_second_sub_for_sub(
            kept_key.clone(),
            SecondSubFilePrefs {
                path: Some(r"C:\A\ep01.en.srt".to_owned()),
                ..SecondSubFilePrefs::default()
            },
        );
        let oldest_untouched = r"C:\B\ep02.ass".to_owned();
        for idx in 2..=64u32 {
            let key = format!(r"C:\B\ep{idx:02}.ass");
            s.ui_state
                .record_video_for_sub(key.clone(), format!(r"C:\B\ep{idx:02}.mkv"));
            s.ui_state
                .record_line_filter_for_sub(key.clone(), "all".to_owned());
            s.ui_state.record_second_sub_for_sub(
                key,
                SecondSubFilePrefs {
                    show_column: true,
                    ..SecondSubFilePrefs::default()
                },
            );
        }

        // Touch `C:\A\ep01.ass` so it becomes most-recently-used while `C:\B\ep02.ass` is oldest.
        s.ui_state.touch_sub_mru(&kept_key);

        // Insert a 65th key (alphabetically after both `kept_key` and `oldest_untouched`), then
        // validate_and_clamp + save/reload: `kept_key` MUST survive and `oldest_untouched` MUST be
        // evicted rather than alphabetically first `C:\A\ep01.ass`.
        let extra_key = r"C:\Z\ep65.ass".to_owned();
        s.ui_state
            .record_video_for_sub(extra_key.clone(), r"C:\Z\ep65.mkv".to_owned());
        s.ui_state
            .record_line_filter_for_sub(extra_key.clone(), "karaoke".to_owned());
        s.ui_state.record_second_sub_for_sub(
            extra_key.clone(),
            SecondSubFilePrefs {
                editable: true,
                ..SecondSubFilePrefs::default()
            },
        );

        s.validate_and_clamp();
        let saved = s.save_json().expect("save mru settings");
        let reloaded = AppSettings::load_json(&saved).expect("reload mru settings");

        for map_len in [
            reloaded.ui_state.recent_video_for_sub.len(),
            reloaded.ui_state.recent_line_filter_for_sub.len(),
            reloaded.ui_state.second_sub_per_file.len(),
        ] {
            assert_eq!(map_len, 64);
        }
        assert!(
            reloaded
                .ui_state
                .recent_video_for_sub
                .contains_key(&kept_key)
        );
        assert!(
            !reloaded
                .ui_state
                .recent_video_for_sub
                .contains_key(&oldest_untouched)
        );
        assert!(
            reloaded
                .ui_state
                .recent_video_for_sub
                .contains_key(&extra_key)
        );

        assert!(
            reloaded
                .ui_state
                .recent_line_filter_for_sub
                .contains_key(&kept_key)
        );
        assert!(
            !reloaded
                .ui_state
                .recent_line_filter_for_sub
                .contains_key(&oldest_untouched)
        );
        assert!(
            reloaded
                .ui_state
                .second_sub_per_file
                .contains_key(&kept_key)
        );
        assert!(
            !reloaded
                .ui_state
                .second_sub_per_file
                .contains_key(&oldest_untouched)
        );
    }

    #[test]
    fn validate_and_clamp_retains_touched_mru_entry_on_direct_map_insert() {
        let kept_key = r"C:\A\ep01.ass".to_owned();
        let mut direct = AppSettings::default();
        direct
            .ui_state
            .recent_video_for_sub
            .insert(kept_key.clone(), r"C:\A\ep01.mkv".to_owned());
        for idx in 2..=65u32 {
            let key = format!(r"C:\B\ep{idx:02}.ass");
            direct
                .ui_state
                .recent_video_for_sub
                .insert(key, format!(r"C:\B\ep{idx:02}.mkv"));
        }
        direct.ui_state.touch_sub_mru(&kept_key);
        direct.validate_and_clamp();
        assert_eq!(direct.ui_state.recent_video_for_sub.len(), 64);
        assert!(direct.ui_state.recent_video_for_sub.contains_key(&kept_key));
    }

    #[test]
    fn h01_13_opus_10_max_recent_64_and_aegisub_zoom_8_clamps_to_100_not_fit() {
        let mut s = AppSettings::default();
        assert!(
            s.general.save_on_close,
            "H01-07 locked default must remain true"
        );
        s.general.max_recent_files = 64;
        s.ui_state.video_zoom_tenths = 125;
        s.validate_and_clamp();
        assert_eq!(s.general.max_recent_files, 64);
        assert_eq!(s.general.clamped_max_recent_files(), 64);
        assert_eq!(s.ui_state.video_zoom_tenths, 250);

        // Aegisub Default Zoom = 8 is 112.5% (exceeds 100% zoom ceiling): must conflict & clamp to 7 (100%).
        let mut imp8 = ImportedSettings::default();
        imp8.video.default_zoom = 8;
        let conflicts = s.scan_aegisub_settings_conflicts(&imp8);
        let zoom_c = conflicts
            .iter()
            .find(|c| c.label == "Default Video Zoom")
            .expect("zoom=8 must flag conflict");
        assert_eq!(zoom_c.aegisub_value, "112.5%");
        assert_eq!(zoom_c.category_ftl_key(), Some("prefs-cat-video"));
        assert_eq!(zoom_c.label_ftl_key(), Some("prefs-conflict-default-zoom"));
        assert_eq!(
            AegisubImportConflict::value_ftl_key(&zoom_c.hlouis_value),
            Some("prefs-video-zoom-fit")
        );

        let mut kept = s.clone();
        kept.import_from_aegisub_keep_hlouis(&imp8);
        assert_eq!(
            kept.video.default_zoom_idx, 8,
            "keep_hlouis keeps Fit to pane"
        );

        let mut over = s.clone();
        over.import_from_aegisub(&imp8);
        assert_eq!(
            over.video.default_zoom_idx, 7,
            "112.5% must clamp to 100% (7), not Fit (8)"
        );

        assert_eq!(
            over.video.default_zoom_idx, 7,
            "112.5% must clamp to 100% (7), not Fit (8)"
        );

        // Aegisub Default Zoom = 7 is 100%: 0 zoom conflict and imports 7.
        let mut imp7 = ImportedSettings::default();
        imp7.video.default_zoom = 7;
        assert!(
            !s.scan_aegisub_settings_conflicts(&imp7)
                .iter()
                .any(|c| c.label == "Default Video Zoom")
        );
        let mut over7 = s;
        over7.import_from_aegisub(&imp7);
        assert_eq!(over7.video.default_zoom_idx, 7);
    }

    #[test]
    fn opus_15_16_legacy_auto_save_key_ignored_and_log_max_entries_clamped() {
        let legacy_json = r#"{
            "schema_version": 2,
            "general": {
                "language": "vi",
                "auto_save": false,
                "save_on_close": false
            },
            "editbox": {
                "auto_save": false
            },
            "advanced": {
                "log_max_entries": 25000
            }
        }"#;
        let mut loaded = AppSettings::load_json(legacy_json).expect("legacy JSON must load");
        assert!(!loaded.general.save_on_close);
        assert_eq!(loaded.advanced.log_max_entries, 25_000);
        loaded.advanced.log_max_entries = 12;
        loaded.validate_and_clamp();
        assert_eq!(loaded.advanced.log_max_entries, 100);
        assert!(
            AppSettings::default().general.save_on_close,
            "default save_on_close remains true"
        );
    }

    #[test]
    fn w19_t23_default_providers_are_bestsource_and_trigger_aegisub_conflict_by_default() {
        let def = AppSettings::default();
        assert_eq!(def.video.provider, "BestSource");
        assert_eq!(def.audio.provider, "BestSource");

        // On untouched default settings, importing Aegisub's default FFmpegSource config must
        // immediately surface both Video Provider and Audio Provider conflicts.
        let imported = ImportedSettings::default();
        assert_eq!(imported.video.provider, "FFmpegSource");
        assert_eq!(imported.audio.provider, "FFmpegSource");
        let conflicts = def.scan_aegisub_settings_conflicts(&imported);
        assert!(
            conflicts.iter().any(|c| {
                c.label == "Video Provider"
                    && c.aegisub_value == "FFmpegSource"
                    && c.hlouis_value == "BestSource"
            }),
            "default settings must flag Video Provider conflict: {conflicts:?}"
        );
        assert!(
            conflicts.iter().any(|c| {
                c.label == "Audio Provider"
                    && c.aegisub_value == "FFmpegSource"
                    && c.hlouis_value == "BestSource"
            }),
            "default settings must flag Audio Provider conflict: {conflicts:?}"
        );

        // fast_save / fast_load must agree with DEFAULT_SETTINGS_JSON and non-default FFmpegSource.
        let saved_default = def.save_json().expect("save default");
        assert_eq!(saved_default, DEFAULT_SETTINGS_JSON);
        assert_eq!(
            AppSettings::load_json(&saved_default).expect("load default"),
            def
        );
        assert_eq!(AppSettings::load_json("{}").expect("load empty"), def);
        assert_eq!(
            AppSettings::load_json(r#"{"audio":{},"video":{}}"#).expect("load empty sections"),
            def
        );

        let mut ff = def;
        ff.video.provider = "FFmpegSource".to_owned();
        ff.audio.provider = "FFmpegSource".to_owned();
        let saved_ff = ff.save_json().expect("save ff");
        assert_ne!(saved_ff, DEFAULT_SETTINGS_JSON);
        assert_eq!(AppSettings::load_json(&saved_ff).expect("load ff"), ff);
    }
}
