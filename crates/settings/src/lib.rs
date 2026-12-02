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
use std::collections::HashMap;
use thiserror::Error;

mod fast_load;
mod persistence;
pub use persistence::merge_settings_file;

/// Current JSON schema version for `settings.json`.
pub const CURRENT_SCHEMA_VERSION: u32 = 3;

/// Supported discrete playback speed multipliers (`0.5x` .. `2.0x`).
pub const PLAYBACK_SPEED_STEPS: [f64; 6] = [0.5, 0.75, 1.0, 1.25, 1.5, 2.0];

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

/// Steps playback speed up by one discrete step (clamped at `2.0`).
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

/// Steps playback speed down by one discrete step (clamped at `0.5`).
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
    #[default]
    System,
    Light,
    Dark,
    EyeComfortLight,
    EyeComfortDark,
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
}

impl Default for GeneralPrefs {
    fn default() -> Self {
        Self {
            language: "en_US".to_owned(),
            check_for_updates: true,
            max_recent_files: 16,
            undo_levels: 200,
            undo_memory_mb: 256,
            save_on_close: true,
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
            theme_mode: ThemeMode::System,
            eye_comfort_strength: 60,
            eye_comfort_schedule_enabled: false,
            eye_comfort_from_min: 1200,
            eye_comfort_to_min: 360,
            show_performance_overlay: false,
            grid_font_face: "Tahoma".to_owned(),
            grid_font_size: 9,
            edit_box_font_face: "Consolas".to_owned(),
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
        }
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
}

impl Default for AudioPrefs {
    fn default() -> Self {
        Self {
            provider: "FFmpegSource".to_owned(),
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
        }
    }
}

/// Video preference page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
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
}

impl Default for VideoPrefs {
    fn default() -> Self {
        Self {
            provider: "FFmpegSource".to_owned(),
            subtitle_provider: "libass".to_owned(),
            default_zoom_idx: 7,
            fast_jump_step: 10,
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
            default_duration_ms: 2000,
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
}

impl Default for AutosavePrefs {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_seconds: 60,
            on_every_change: false,
            backup_enabled: true,
            keep_count: 10,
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
    /// Persisted audio horizontal zoom slider value (`0.25..=8.0`); `None` migrates from `audio_h_zoom_ms_per_px`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_h_zoom: Option<f32>,
    /// Persisted audio link vertical-zoom-to-volume toggle.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub audio_link_zoom_volume: bool,
    /// Persisted subtitle grid column widths (`12` columns); `None` uses default widths.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grid_column_widths: Option<[f32; 12]>,
    /// Persisted layout view mode (`"Full"`, `"VideoAndSubs"`, `"AudioAndSubs"`, `"SubsOnly"`, or `""` for default `"Full"`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub layout_view_mode: String,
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
            audio_link_zoom_volume: false,
            grid_column_widths: None,
            layout_view_mode: String::new(),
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
                })
            }
        }

        deserializer.deserialize_map(AppSettingsVisitor)
    }
}

impl Serialize for AppSettings {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap as _;
        let mut map = serializer.serialize_map(Some(17 + self.unknown.len()))?;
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
    "  \"schema_version\": 3,\n",
    "  \"general\": {\n",
    "    \"language\": \"en_US\",\n",
    "    \"check_for_updates\": true,\n",
    "    \"max_recent_files\": 16,\n",
    "    \"undo_levels\": 200,\n",
    "    \"undo_memory_mb\": 256,\n",
    "    \"save_on_close\": true\n",
    "  },\n",
    "  \"appearance\": {\n",
    "    \"theme_mode\": \"System\",\n",
    "    \"eye_comfort_strength\": 60,\n",
    "    \"eye_comfort_schedule_enabled\": false,\n",
    "    \"eye_comfort_from_min\": 1200,\n",
    "    \"eye_comfort_to_min\": 360,\n",
    "    \"show_performance_overlay\": false,\n",
    "    \"grid_font_face\": \"Tahoma\",\n",
    "    \"grid_font_size\": 9,\n",
    "    \"edit_box_font_face\": \"Consolas\",\n",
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
    "    \"provider\": \"FFmpegSource\",\n",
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
    "    \"smart_timing\": true\n",
    "  },\n",
    "  \"video\": {\n",
    "    \"provider\": \"FFmpegSource\",\n",
    "    \"subtitle_provider\": \"libass\",\n",
    "    \"default_zoom_idx\": 7,\n",
    "    \"fast_jump_step\": 10,\n",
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
    "    \"default_duration_ms\": 2000,\n",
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
    "    \"interval_seconds\": 60,\n",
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

#[inline]
fn is_default_ui_state(u: &UiStatePrefs) -> bool {
    const DEF_INPUT_FPS_BITS: u64 = (24_000.0_f64 / 1_001.0).to_bits();
    u.audio_h_zoom_ms_per_px.to_bits() == 5.0_f64.to_bits()
        && u.audio_v_zoom.to_bits() == 1.0_f32.to_bits()
        && u.audio_volume.to_bits() == 1.0_f32.to_bits()
        && u.audio_spectrum_mode
        && u.top_height_ratio.to_bits() == 0.62_f32.to_bits()
        && u.video_width_ratio.to_bits() == 0.52_f32.to_bits()
        && u.audio_height_ratio.to_bits() == 0.52_f32.to_bits()
        && u.video_zoom_fit
        && u.video_zoom_tenths == 1000
        && u.window_width.is_none()
        && u.window_height.is_none()
        && u.window_x.is_none()
        && u.window_y.is_none()
        && !u.window_maximized
        && u.dialogs_json.is_none()
        && u.sort_key == "Start"
        && !u.sort_reverse
        && !u.sort_selected_only
        && u.export_format == "Ass"
        && !u.export_fps_enabled
        && u.export_fps_mode == "CfrToCfr"
        && u.export_input_fps.to_bits() == DEF_INPUT_FPS_BITS
        && u.export_output_fps.to_bits() == 25.0_f64.to_bits()
        && !u.export_fps_reverse
        && u.export_clean_enabled
        && u.export_strip_garbage
        && u.export_strip_extra_info
        && !u.export_strip_unused_styles
        && !u.export_strip_comments
        && u.recent_video_for_sub.is_empty()
        && u.recent_line_filter_for_sub.is_empty()
        && u.audio_h_zoom.is_none()
        && !u.audio_link_zoom_volume
        && u.grid_column_widths.is_none()
        && u.layout_view_mode.is_empty()
}

#[inline]
fn is_default_wave2_tail(s: &AppSettings) -> bool {
    s.playback_speed.to_bits() == 1.0_f64.to_bits()
        && !s.audio_eq_enabled
        && s.audio_eq_active_preset == "flat"
        && s.audio_eq_bands_db
            .iter()
            .all(|v| v.to_bits() == 0.0_f32.to_bits())
        && s.audio_eq_profiles.is_empty()
}

#[inline]
fn is_exact_default(s: &AppSettings) -> bool {
    s.schema_version == CURRENT_SCHEMA_VERSION
        && s.unknown.is_empty()
        && is_default_wave2_tail(s)
        && is_default_ui_state(&s.ui_state)
        && s.general.language == "en_US"
        && s.general.check_for_updates
        && s.general.max_recent_files == 16
        && s.general.undo_levels == 200
        && s.general.undo_memory_mb == 256
        && s.general.save_on_close
        && s.appearance.theme_mode == ThemeMode::System
        && s.appearance.eye_comfort_strength == 60
        && !s.appearance.eye_comfort_schedule_enabled
        && s.appearance.eye_comfort_from_min == 1200
        && s.appearance.eye_comfort_to_min == 360
        && !s.appearance.show_performance_overlay
        && s.appearance.grid_font_face == "Tahoma"
        && s.appearance.grid_font_size == 9
        && s.appearance.edit_box_font_face == "Consolas"
        && s.appearance.edit_box_font_size == 11
        && s.interface == InterfacePrefs::default()
        && s.audio.provider == "FFmpegSource"
        && s.audio.spectrum
        && s.audio.spectrum_quality == 1
        && s.audio.spectrum_freq_scale == 0
        && s.audio.spectrum_cutoff == 0
        && !s.audio.medusa_hotkeys
        && s.audio.auto_focus
        && s.audio.auto_commit
        && s.audio.lead_in_ms == 200
        && s.audio.lead_out_ms == 300
        && s.audio.cache_ram_mb == 512
        && s.audio.auto_snap_keyframes
        && s.audio.snap_to_lines
        && s.audio.snap_distance_px == 10
        && s.audio.smart_timing
        && s.video.provider == "FFmpegSource"
        && s.video.subtitle_provider == "libass"
        && s.video.default_zoom_idx == 7
        && s.video.fast_jump_step == 10
        && s.video.check_script_res == 2
        && !s.video.detached_video
        && s.video.detached_video_x == 80
        && s.video.detached_video_y == 80
        && s.video.detached_video_w == 854
        && s.video.detached_video_h == 480
        && !s.video.idle_preindex_siblings
        && s.video.index_cache_max_mb == 2048
        && !s.video.scene_detection
        && s.video.frame_cache_max_mb == 256
        && s.timing.default_duration_ms == 2000
        && s.timing.enable_lead_in
        && s.timing.enable_lead_out
        && s.timing.enable_adjacent
        && s.timing.enable_keyframe
        && s.timing.adjacent_threshold_ms == 300
        && s.timing.adjacent_bias.to_bits() == 1.0_f64.to_bits()
        && s.timing.key_start_before == 6
        && s.timing.key_start_after == 5
        && s.timing.key_end_before == 15
        && s.timing.key_end_after == 10
        && s.autosave == AutosavePrefs::default()
        && s.paths.autosave_dir == "?user/autosave"
        && s.paths.autobackup_dir == "?user/autoback"
        && s.paths.styles_catalog_dir == "?user/catalog"
        && s.spellcheck.enabled
        && s.spellcheck.language == "auto"
        && s.spellcheck.tone_style == "traditional"
        && s.spellcheck.dict_dir.is_none()
        && s.spellcheck.user_dictionary.is_empty()
        && s.advanced == AdvancedPrefs::default()
}

impl AppSettings {
    /// Loads settings from JSON, applies schema migrations, and clamps out-of-range values.
    ///
    /// # Errors
    /// Returns [`SettingsError::Json`] if `json` is syntactically invalid.
    pub fn load_json(json: &str) -> Result<Self, SettingsError> {
        let mut settings: Self = match fast_load::try_parse(json) {
            Some(parsed) => parsed,
            None => serde_json::from_str(json)?,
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
        let mut settings: Self = serde_json::from_str(json)?;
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
    #[inline]
    pub fn save_json(&self) -> Result<String, SettingsError> {
        if is_exact_default(self) {
            return Ok(DEFAULT_SETTINGS_JSON.to_owned());
        }
        self.save_json_custom()
    }

    #[cold]
    #[allow(clippy::too_many_lines)]
    fn save_json_custom(&self) -> Result<String, SettingsError> {
        use std::fmt::Write as _;

        #[inline]
        fn push_bool(out: &mut String, v: bool) {
            out.push_str(if v { "true" } else { "false" });
        }

        #[inline]
        fn push_opt_str(out: &mut String, v: Option<&str>) -> Result<(), SettingsError> {
            if let Some(s) = v {
                push_str_json(out, s)
            } else {
                out.push_str("null");
                Ok(())
            }
        }

        #[inline]
        fn push_u64(out: &mut String, mut v: u64) {
            if v < 10 {
                #[allow(clippy::cast_possible_truncation)]
                {
                    out.push((b'0' + v as u8) as char);
                }
                return;
            }
            let mut buf = [0u8; 20];
            let mut i = buf.len();
            loop {
                i -= 1;
                #[allow(clippy::cast_possible_truncation)]
                {
                    buf[i] = b'0' + (v % 10) as u8;
                }
                v /= 10;
                if v == 0 {
                    break;
                }
            }
            if let Ok(s) = std::str::from_utf8(&buf[i..]) {
                out.push_str(s);
            }
        }

        #[inline]
        fn push_i64(out: &mut String, v: i64) {
            if v < 0 {
                out.push('-');
                push_u64(out, v.unsigned_abs());
            } else {
                push_u64(out, v.unsigned_abs());
            }
        }

        #[inline]
        fn push_str_json(out: &mut String, s: &str) -> Result<(), SettingsError> {
            if !s.bytes().any(|b| b < 0x20 || b == b'"' || b == b'\\') {
                out.push('"');
                out.push_str(s);
                out.push('"');
                return Ok(());
            }
            out.push_str(&serde_json::to_string(s)?);
            Ok(())
        }

        #[inline]
        fn push_f64(out: &mut String, v: f64) {
            if !v.is_finite() {
                out.push_str("null");
                return;
            }
            if v.to_bits() == 0.5_f64.to_bits() {
                out.push_str("0.5");
                return;
            }
            if v.fract() == 0.0
                && (-1e15..=1e15).contains(&v)
                && v.to_bits() != (-0.0_f64).to_bits()
            {
                #[allow(clippy::cast_possible_truncation)]
                push_i64(out, v as i64);
                out.push_str(".0");
                return;
            }
            let start = out.len();
            let _ = write!(out, "{v}");
            if !out.as_bytes()[start..]
                .iter()
                .any(|&b| b == b'.' || b == b'e' || b == b'E')
            {
                out.push_str(".0");
            }
        }

        #[inline]
        fn push_f32(out: &mut String, v: f32) {
            if !v.is_finite() {
                out.push_str("null");
                return;
            }
            if v.fract() == 0.0 && (-1e7..=1e7).contains(&v) && v.to_bits() != (-0.0_f32).to_bits()
            {
                #[allow(clippy::cast_possible_truncation)]
                push_i64(out, v as i64);
                out.push_str(".0");
                return;
            }
            let start = out.len();
            let _ = write!(out, "{v}");
            if !out.as_bytes()[start..]
                .iter()
                .any(|&b| b == b'.' || b == b'e' || b == b'E')
            {
                out.push_str(".0");
            }
        }

        #[inline]
        fn push_opt_f32(out: &mut String, v: Option<f32>) {
            if let Some(x) = v {
                push_f32(out, x);
            } else {
                out.push_str("null");
            }
        }

        #[inline]
        fn push_opt_rgba(out: &mut String, v: Option<[u8; 4]>) {
            if let Some([r, g, b, a]) = v {
                out.push_str("[\n      ");
                push_u64(out, u64::from(r));
                out.push_str(",\n      ");
                push_u64(out, u64::from(g));
                out.push_str(",\n      ");
                push_u64(out, u64::from(b));
                out.push_str(",\n      ");
                push_u64(out, u64::from(a));
                out.push_str("\n    ]");
            } else {
                out.push_str("null");
            }
        }

        let mut out = String::with_capacity(2800);
        out.push_str("{\n  \"schema_version\": ");
        push_u64(&mut out, u64::from(self.schema_version));
        out.push_str(",\n  \"general\": {\n    \"language\": ");
        push_str_json(&mut out, &self.general.language)?;
        out.push_str(",\n    \"check_for_updates\": ");
        push_bool(&mut out, self.general.check_for_updates);
        out.push_str(",\n    \"max_recent_files\": ");
        push_u64(&mut out, u64::from(self.general.max_recent_files));
        out.push_str(",\n    \"undo_levels\": ");
        push_u64(&mut out, u64::from(self.general.undo_levels));
        out.push_str(",\n    \"undo_memory_mb\": ");
        push_u64(&mut out, u64::from(self.general.undo_memory_mb));
        out.push_str(",\n    \"save_on_close\": ");
        push_bool(&mut out, self.general.save_on_close);
        out.push_str("\n  },\n  \"appearance\": {\n    \"theme_mode\": \"");
        out.push_str(match self.appearance.theme_mode {
            ThemeMode::System => "System",
            ThemeMode::Light => "Light",
            ThemeMode::Dark => "Dark",
            ThemeMode::EyeComfortLight => "EyeComfortLight",
            ThemeMode::EyeComfortDark => "EyeComfortDark",
        });
        out.push_str("\",\n    \"eye_comfort_strength\": ");
        push_u64(&mut out, u64::from(self.appearance.eye_comfort_strength));
        out.push_str(",\n    \"eye_comfort_schedule_enabled\": ");
        push_bool(&mut out, self.appearance.eye_comfort_schedule_enabled);
        out.push_str(",\n    \"eye_comfort_from_min\": ");
        push_u64(&mut out, u64::from(self.appearance.eye_comfort_from_min));
        out.push_str(",\n    \"eye_comfort_to_min\": ");
        push_u64(&mut out, u64::from(self.appearance.eye_comfort_to_min));
        out.push_str(",\n    \"show_performance_overlay\": ");
        push_bool(&mut out, self.appearance.show_performance_overlay);
        out.push_str(",\n    \"grid_font_face\": ");
        push_str_json(&mut out, &self.appearance.grid_font_face)?;
        out.push_str(",\n    \"grid_font_size\": ");
        push_u64(&mut out, u64::from(self.appearance.grid_font_size));
        out.push_str(",\n    \"edit_box_font_face\": ");
        push_str_json(&mut out, &self.appearance.edit_box_font_face)?;
        out.push_str(",\n    \"edit_box_font_size\": ");
        push_u64(&mut out, u64::from(self.appearance.edit_box_font_size));
        out.push_str("\n  },\n  \"interface\": {\n    \"show_toolbar\": ");
        push_bool(&mut out, self.interface.show_toolbar);
        out.push_str(",\n    \"show_video\": ");
        push_bool(&mut out, self.interface.show_video);
        out.push_str(",\n    \"show_audio\": ");
        push_bool(&mut out, self.interface.show_audio);
        out.push_str(",\n    \"hide_overrides_mode\": ");
        push_u64(&mut out, u64::from(self.interface.hide_overrides_mode));
        out.push_str(",\n    \"hidden_tag_marker\": \"");
        out.push_str(match self.interface.hidden_tag_marker {
            HiddenTagMarker::AegisubCircle => "AegisubCircle",
            HiddenTagMarker::SmallDot => "SmallDot",
            HiddenTagMarker::AegisubSun => "AegisubSun",
            HiddenTagMarker::None => "None",
        });
        out.push_str("\",\n    \"hide_karaoke_only_markers\": ");
        push_bool(&mut out, self.interface.hide_karaoke_only_markers);
        out.push_str(",\n    \"show_col_layer\": ");
        push_bool(&mut out, self.interface.show_col_layer);
        out.push_str(",\n    \"show_col_actor\": ");
        push_bool(&mut out, self.interface.show_col_actor);
        out.push_str(",\n    \"show_col_effect\": ");
        push_bool(&mut out, self.interface.show_col_effect);
        out.push_str(",\n    \"show_col_margins\": ");
        push_bool(&mut out, self.interface.show_col_margins);
        out.push_str(",\n    \"show_col_cps\": ");
        push_bool(&mut out, self.interface.show_col_cps);
        out.push_str(",\n    \"grid_header_color\": ");
        push_opt_rgba(&mut out, self.interface.grid_header_color);
        out.push_str(",\n    \"grid_line_num_color\": ");
        push_opt_rgba(&mut out, self.interface.grid_line_num_color);

        out.push_str("\n  },\n  \"audio\": {\n    \"provider\": ");
        push_str_json(&mut out, &self.audio.provider)?;
        out.push_str(",\n    \"spectrum\": ");
        push_bool(&mut out, self.audio.spectrum);
        out.push_str(",\n    \"spectrum_quality\": ");
        push_u64(&mut out, u64::from(self.audio.spectrum_quality));
        out.push_str(",\n    \"spectrum_freq_scale\": ");
        push_u64(&mut out, u64::from(self.audio.spectrum_freq_scale));
        out.push_str(",\n    \"spectrum_cutoff\": ");
        push_i64(&mut out, self.audio.spectrum_cutoff);
        out.push_str(",\n    \"medusa_hotkeys\": ");
        push_bool(&mut out, self.audio.medusa_hotkeys);
        out.push_str(",\n    \"auto_focus\": ");
        push_bool(&mut out, self.audio.auto_focus);
        out.push_str(",\n    \"auto_commit\": ");
        push_bool(&mut out, self.audio.auto_commit);
        out.push_str(",\n    \"lead_in_ms\": ");
        push_i64(&mut out, self.audio.lead_in_ms);
        out.push_str(",\n    \"lead_out_ms\": ");
        push_i64(&mut out, self.audio.lead_out_ms);
        out.push_str(",\n    \"cache_ram_mb\": ");
        push_u64(&mut out, u64::from(self.audio.cache_ram_mb));
        out.push_str(",\n    \"auto_snap_keyframes\": ");
        push_bool(&mut out, self.audio.auto_snap_keyframes);
        out.push_str(",\n    \"snap_to_lines\": ");
        push_bool(&mut out, self.audio.snap_to_lines);
        out.push_str(",\n    \"snap_distance_px\": ");
        push_u64(&mut out, u64::from(self.audio.snap_distance_px));
        out.push_str(",\n    \"smart_timing\": ");
        push_bool(&mut out, self.audio.smart_timing);
        out.push_str("\n  },\n  \"video\": {\n    \"provider\": ");
        push_str_json(&mut out, &self.video.provider)?;
        out.push_str(",\n    \"subtitle_provider\": ");
        push_str_json(&mut out, &self.video.subtitle_provider)?;
        out.push_str(",\n    \"default_zoom_idx\": ");
        push_u64(&mut out, u64::from(self.video.default_zoom_idx));
        out.push_str(",\n    \"fast_jump_step\": ");
        push_i64(&mut out, self.video.fast_jump_step);
        out.push_str(",\n    \"check_script_res\": ");
        push_u64(&mut out, u64::from(self.video.check_script_res));
        out.push_str(",\n    \"detached_video\": ");
        push_bool(&mut out, self.video.detached_video);
        out.push_str(",\n    \"detached_video_x\": ");
        push_i64(&mut out, i64::from(self.video.detached_video_x));
        out.push_str(",\n    \"detached_video_y\": ");
        push_i64(&mut out, i64::from(self.video.detached_video_y));
        out.push_str(",\n    \"detached_video_w\": ");
        push_u64(&mut out, u64::from(self.video.detached_video_w));
        out.push_str(",\n    \"detached_video_h\": ");
        push_u64(&mut out, u64::from(self.video.detached_video_h));
        out.push_str(",\n    \"idle_preindex_siblings\": ");
        push_bool(&mut out, self.video.idle_preindex_siblings);
        out.push_str(",\n    \"index_cache_max_mb\": ");
        push_u64(&mut out, self.video.index_cache_max_mb);
        out.push_str(",\n    \"scene_detection\": ");
        push_bool(&mut out, self.video.scene_detection);
        out.push_str(",\n    \"frame_cache_max_mb\": ");
        push_u64(&mut out, self.video.frame_cache_max_mb);
        out.push_str("\n  },\n  \"timing\": {\n    \"default_duration_ms\": ");
        push_i64(&mut out, self.timing.default_duration_ms);
        out.push_str(",\n    \"enable_lead_in\": ");
        push_bool(&mut out, self.timing.enable_lead_in);
        out.push_str(",\n    \"enable_lead_out\": ");
        push_bool(&mut out, self.timing.enable_lead_out);
        out.push_str(",\n    \"enable_adjacent\": ");
        push_bool(&mut out, self.timing.enable_adjacent);
        out.push_str(",\n    \"enable_keyframe\": ");
        push_bool(&mut out, self.timing.enable_keyframe);
        out.push_str(",\n    \"adjacent_threshold_ms\": ");
        push_i64(&mut out, self.timing.adjacent_threshold_ms);
        out.push_str(",\n    \"adjacent_bias\": ");
        push_f64(&mut out, self.timing.adjacent_bias);
        out.push_str(",\n    \"key_start_before\": ");
        push_i64(&mut out, self.timing.key_start_before);
        out.push_str(",\n    \"key_start_after\": ");
        push_i64(&mut out, self.timing.key_start_after);
        out.push_str(",\n    \"key_end_before\": ");
        push_i64(&mut out, self.timing.key_end_before);
        out.push_str(",\n    \"key_end_after\": ");
        push_i64(&mut out, self.timing.key_end_after);
        out.push_str("\n  },\n  \"autosave\": {\n    \"enabled\": ");
        push_bool(&mut out, self.autosave.enabled);
        out.push_str(",\n    \"interval_seconds\": ");
        push_u64(&mut out, self.autosave.interval_seconds);
        out.push_str(",\n    \"on_every_change\": ");
        push_bool(&mut out, self.autosave.on_every_change);
        out.push_str(",\n    \"backup_enabled\": ");
        push_bool(&mut out, self.autosave.backup_enabled);
        out.push_str(",\n    \"keep_count\": ");
        push_u64(&mut out, self.autosave.keep_count as u64);
        out.push_str("\n  },\n  \"paths\": {\n    \"autosave_dir\": ");
        push_str_json(&mut out, &self.paths.autosave_dir)?;
        out.push_str(",\n    \"autobackup_dir\": ");
        push_str_json(&mut out, &self.paths.autobackup_dir)?;
        out.push_str(",\n    \"styles_catalog_dir\": ");
        push_str_json(&mut out, &self.paths.styles_catalog_dir)?;
        out.push_str("\n  },\n  \"spellcheck\": {\n    \"enabled\": ");
        push_bool(&mut out, self.spellcheck.enabled);
        out.push_str(",\n    \"language\": ");
        push_str_json(&mut out, &self.spellcheck.language)?;
        out.push_str(",\n    \"tone_style\": ");
        push_str_json(&mut out, &self.spellcheck.tone_style)?;
        out.push_str(",\n    \"dict_dir\": ");
        push_opt_str(&mut out, self.spellcheck.dict_dir.as_deref())?;
        out.push_str(",\n    \"user_dictionary\": ");
        if self.spellcheck.user_dictionary.is_empty() {
            out.push_str("[]");
        } else {
            out.push_str("[\n");
            for (idx, word) in self.spellcheck.user_dictionary.iter().enumerate() {
                if idx > 0 {
                    out.push_str(",\n");
                }
                out.push_str("      ");
                push_str_json(&mut out, word)?;
            }
            out.push_str("\n    ]");
        }
        out.push_str("\n  },\n  \"advanced\": {\n    \"worker_threads\": ");
        push_u64(&mut out, u64::from(self.advanced.worker_threads));
        out.push_str(",\n    \"hardware_decode\": ");
        push_bool(&mut out, self.advanced.hardware_decode);
        out.push_str(",\n    \"log_max_entries\": ");
        push_u64(&mut out, self.advanced.log_max_entries as u64);
        if is_default_ui_state(&self.ui_state) {
            out.push_str("\n  }");
            out.push_str(DEFAULT_UI_STATE_JSON);
        } else {
            out.push_str("\n  },\n  \"ui_state\": {\n    \"audio_h_zoom_ms_per_px\": ");
            push_f64(&mut out, self.ui_state.audio_h_zoom_ms_per_px);
            out.push_str(",\n    \"audio_v_zoom\": ");
            push_f32(&mut out, self.ui_state.audio_v_zoom);
            out.push_str(",\n    \"audio_volume\": ");
            push_f32(&mut out, self.ui_state.audio_volume);
            out.push_str(",\n    \"audio_spectrum_mode\": ");
            push_bool(&mut out, self.ui_state.audio_spectrum_mode);
            out.push_str(",\n    \"top_height_ratio\": ");
            push_f32(&mut out, self.ui_state.top_height_ratio);
            out.push_str(",\n    \"video_width_ratio\": ");
            push_f32(&mut out, self.ui_state.video_width_ratio);
            out.push_str(",\n    \"audio_height_ratio\": ");
            push_f32(&mut out, self.ui_state.audio_height_ratio);
            out.push_str(",\n    \"video_zoom_fit\": ");
            push_bool(&mut out, self.ui_state.video_zoom_fit);
            out.push_str(",\n    \"video_zoom_tenths\": ");
            push_u64(&mut out, u64::from(self.ui_state.video_zoom_tenths));
            out.push_str(",\n    \"window_width\": ");
            push_opt_f32(&mut out, self.ui_state.window_width);
            out.push_str(",\n    \"window_height\": ");
            push_opt_f32(&mut out, self.ui_state.window_height);
            out.push_str(",\n    \"window_x\": ");
            push_opt_f32(&mut out, self.ui_state.window_x);
            out.push_str(",\n    \"window_y\": ");
            push_opt_f32(&mut out, self.ui_state.window_y);
            out.push_str(",\n    \"window_maximized\": ");
            push_bool(&mut out, self.ui_state.window_maximized);
            out.push_str(",\n    \"dialogs_json\": ");
            push_opt_str(&mut out, self.ui_state.dialogs_json.as_deref())?;
            out.push_str(",\n    \"sort_key\": ");
            push_str_json(&mut out, &self.ui_state.sort_key)?;
            out.push_str(",\n    \"sort_reverse\": ");
            push_bool(&mut out, self.ui_state.sort_reverse);
            out.push_str(",\n    \"sort_selected_only\": ");
            push_bool(&mut out, self.ui_state.sort_selected_only);
            out.push_str(",\n    \"export_format\": ");
            push_str_json(&mut out, &self.ui_state.export_format)?;
            out.push_str(",\n    \"export_fps_enabled\": ");
            push_bool(&mut out, self.ui_state.export_fps_enabled);
            out.push_str(",\n    \"export_fps_mode\": ");
            push_str_json(&mut out, &self.ui_state.export_fps_mode)?;
            out.push_str(",\n    \"export_input_fps\": ");
            push_f64(&mut out, self.ui_state.export_input_fps);
            out.push_str(",\n    \"export_output_fps\": ");
            push_f64(&mut out, self.ui_state.export_output_fps);
            out.push_str(",\n    \"export_fps_reverse\": ");
            push_bool(&mut out, self.ui_state.export_fps_reverse);
            out.push_str(",\n    \"export_clean_enabled\": ");
            push_bool(&mut out, self.ui_state.export_clean_enabled);
            out.push_str(",\n    \"export_strip_garbage\": ");
            push_bool(&mut out, self.ui_state.export_strip_garbage);
            out.push_str(",\n    \"export_strip_extra_info\": ");
            push_bool(&mut out, self.ui_state.export_strip_extra_info);
            out.push_str(",\n    \"export_strip_unused_styles\": ");
            push_bool(&mut out, self.ui_state.export_strip_unused_styles);
            out.push_str(",\n    \"export_strip_comments\": ");
            push_bool(&mut out, self.ui_state.export_strip_comments);
            out.push_str(",\n    \"recent_video_for_sub\": {");
            for (idx, (k, v)) in self.ui_state.recent_video_for_sub.iter().enumerate() {
                if idx == 0 {
                    out.push_str("\n      ");
                } else {
                    out.push_str(",\n      ");
                }
                push_str_json(&mut out, k)?;
                out.push_str(": ");
                push_str_json(&mut out, v)?;
            }
            if !self.ui_state.recent_video_for_sub.is_empty() {
                out.push_str("\n    ");
            }
            out.push_str("},\n    \"recent_line_filter_for_sub\": {");
            for (idx, (k, v)) in self.ui_state.recent_line_filter_for_sub.iter().enumerate() {
                if idx == 0 {
                    out.push_str("\n      ");
                } else {
                    out.push_str(",\n      ");
                }
                push_str_json(&mut out, k)?;
                out.push_str(": ");
                push_str_json(&mut out, v)?;
            }
            if !self.ui_state.recent_line_filter_for_sub.is_empty() {
                out.push_str("\n    ");
            }
            out.push('}');
            if let Some(hz) = self.ui_state.audio_h_zoom {
                out.push_str(",\n    \"audio_h_zoom\": ");
                push_f32(&mut out, hz);
            }
            if self.ui_state.audio_link_zoom_volume {
                out.push_str(",\n    \"audio_link_zoom_volume\": true");
            }
            if let Some(ref widths) = self.ui_state.grid_column_widths {
                out.push_str(",\n    \"grid_column_widths\": [\n");
                for (idx, &w) in widths.iter().enumerate() {
                    if idx > 0 {
                        out.push_str(",\n");
                    }
                    out.push_str("      ");
                    push_f32(&mut out, w);
                }
                out.push_str("\n    ]");
            }
            if !self.ui_state.layout_view_mode.is_empty() {
                out.push_str(",\n    \"layout_view_mode\": ");
                push_str_json(&mut out, &self.ui_state.layout_view_mode)?;
            }
            out.push_str("\n  }");
        }

        if is_default_wave2_tail(self) {
            out.push_str(DEFAULT_WAVE2_TAIL_JSON);
        } else {
            out.push_str(",\n  \"playback_speed\": ");
            push_f64(&mut out, self.playback_speed);
            out.push_str(",\n  \"audio_eq_enabled\": ");
            push_bool(&mut out, self.audio_eq_enabled);
            out.push_str(",\n  \"audio_eq_active_preset\": ");
            push_str_json(&mut out, &self.audio_eq_active_preset)?;
            out.push_str(",\n  \"audio_eq_bands_db\": [\n");
            for (idx, &db) in self.audio_eq_bands_db.iter().enumerate() {
                if idx > 0 {
                    out.push_str(",\n");
                }
                out.push_str("    ");
                push_f32(&mut out, db);
            }
            out.push_str("\n  ],\n  \"audio_eq_profiles\": ");
            if self.audio_eq_profiles.is_empty() {
                out.push_str("[]");
            } else {
                out.push_str("[\n");
                for (pidx, profile) in self.audio_eq_profiles.iter().enumerate() {
                    if pidx > 0 {
                        out.push_str(",\n");
                    }
                    out.push_str("    {\n      \"name\": ");
                    push_str_json(&mut out, &profile.name)?;
                    out.push_str(",\n      \"bands_db\": [\n");
                    for (bidx, &db) in profile.bands_db.iter().enumerate() {
                        if bidx > 0 {
                            out.push_str(",\n");
                        }
                        out.push_str("        ");
                        push_f32(&mut out, db);
                    }
                    out.push_str("\n      ]\n    }");
                }
                out.push_str("\n  ]");
            }
        }

        for (k, v) in &self.unknown {
            out.push_str(",\n  ");
            push_str_json(&mut out, k)?;
            out.push_str(": ");
            let rendered = serde_json::to_string_pretty(v)?;
            for (li, line) in rendered.lines().enumerate() {
                if li > 0 {
                    out.push_str("\n  ");
                }
                out.push_str(line);
            }
        }
        out.push_str("\n}");
        Ok(out)
    }

    /// Applies forward schema migrations (e.g. v1 -> v2).
    pub fn migrate(&mut self) {
        if self.schema_version < 2 {
            // v1 -> v2: ensure eye_comfort_strength defaults to 60 if unset/0 on EyeComfort mode.
            if matches!(
                self.appearance.theme_mode,
                ThemeMode::EyeComfortLight | ThemeMode::EyeComfortDark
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
            self.schema_version = CURRENT_SCHEMA_VERSION;
        }
    }

    /// Clamps all numeric settings into safe bounds.
    pub fn validate_and_clamp(&mut self) {
        self.general.max_recent_files = self.general.max_recent_files.clamp(1, 64);
        self.general.undo_levels = self.general.undo_levels.clamp(10, 10_000);
        self.general.undo_memory_mb = self.general.undo_memory_mb.clamp(16, 4096);
        self.appearance.eye_comfort_strength = self.appearance.eye_comfort_strength.min(100);
        self.appearance.eye_comfort_from_min %= 1440;
        self.appearance.eye_comfort_to_min %= 1440;
        self.appearance.grid_font_size = self.appearance.grid_font_size.clamp(6, 72);
        self.appearance.edit_box_font_size = self.appearance.edit_box_font_size.clamp(6, 72);
        self.interface.hide_overrides_mode = self.interface.hide_overrides_mode.min(2);
        self.audio.spectrum_quality = self.audio.spectrum_quality.min(3);
        self.audio.spectrum_freq_scale = self.audio.spectrum_freq_scale.min(2);
        self.audio.lead_in_ms = self.audio.lead_in_ms.clamp(0, 10_000);
        self.audio.lead_out_ms = self.audio.lead_out_ms.clamp(0, 10_000);
        self.audio.cache_ram_mb = self.audio.cache_ram_mb.clamp(32, 4096);
        self.audio.snap_distance_px = self.audio.snap_distance_px.clamp(1, 64);
        self.video.default_zoom_idx = self.video.default_zoom_idx.min(20);
        self.video.fast_jump_step = self.video.fast_jump_step.clamp(1, 1000);
        self.video.check_script_res = self.video.check_script_res.min(3);
        self.video.index_cache_max_mb = self.video.index_cache_max_mb.clamp(128, 65_536);
        self.video.frame_cache_max_mb = self.video.frame_cache_max_mb.clamp(32, 4096);
        self.timing.default_duration_ms = self.timing.default_duration_ms.clamp(100, 60_000);
        self.timing.adjacent_bias = if self.timing.adjacent_bias.is_finite() {
            self.timing.adjacent_bias.clamp(0.0, 1.0)
        } else {
            TimingPrefs::default().adjacent_bias
        };
        self.autosave.interval_seconds = self.autosave.interval_seconds.clamp(5, 3600);
        self.autosave.keep_count = self.autosave.keep_count.clamp(1, 200);
        self.advanced.log_max_entries = self.advanced.log_max_entries.clamp(100, 500_000);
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
        self.ui_state.video_zoom_tenths = self.ui_state.video_zoom_tenths.clamp(250, 4000);
        if let Some(hz) = self.ui_state.audio_h_zoom {
            self.ui_state.audio_h_zoom = if hz.is_finite() {
                Some(hz.clamp(0.25, 8.0))
            } else {
                None
            };
        }
        if let Some(ref mut widths) = self.ui_state.grid_column_widths {
            for w in widths.iter_mut() {
                *w = clamp_f32(*w, 18.0, 2000.0, 80.0);
            }
        }
        if !matches!(
            self.ui_state.layout_view_mode.as_str(),
            "" | "Full" | "VideoAndSubs" | "AudioAndSubs" | "SubsOnly"
        ) {
            self.ui_state.layout_view_mode.clear();
        }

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

    /// Imports preferences from an [`aegisub_config::ImportedSettings`] snapshot.
    pub fn import_from_aegisub(&mut self, imported: &ImportedSettings) {
        imported
            .layout
            .language
            .clone_into(&mut self.general.language);
        self.interface.show_toolbar = imported.layout.show_toolbar;
        self.interface.show_video = imported.layout.show_video;
        self.interface.show_audio = imported.layout.show_audio;
        imported
            .layout
            .edit_box_font_face
            .clone_into(&mut self.appearance.edit_box_font_face);
        self.appearance.edit_box_font_size = imported.layout.edit_box_font_size;
        imported
            .grid
            .font_face
            .clone_into(&mut self.appearance.grid_font_face);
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
        self.audio.spectrum = imported.audio.spectrum;
        self.audio.lead_in_ms = imported.audio.lead_in_ms;
        self.audio.lead_out_ms = imported.audio.lead_out_ms;
        self.audio.auto_focus = imported.audio.auto_focus;
        self.audio.auto_commit = imported.audio.auto_commit;
        self.timing.default_duration_ms = imported.timing.default_duration_ms;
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

/// Callback type invoked when a subscribed preference key changes.
pub type ChangeListener = Box<dyn FnMut(&AppSettings)>;

/// Live settings holder with key-based change subscriptions.
#[derive(Default)]
pub struct SettingsStore {
    current: AppSettings,
    listeners: HashMap<String, Vec<ChangeListener>>,
}

impl SettingsStore {
    /// Creates a store wrapping `initial`.
    #[must_use]
    pub fn new(mut initial: AppSettings) -> Self {
        initial.validate_and_clamp();
        Self {
            current: initial,
            listeners: HashMap::new(),
        }
    }

    /// Borrows the active settings.
    #[must_use]
    pub const fn get(&self) -> &AppSettings {
        &self.current
    }

    /// Registers a listener for a dot-delimited preference key (e.g. `"appearance.theme_mode"`).
    pub fn subscribe(&mut self, key: impl Into<String>, listener: ChangeListener) {
        self.listeners.entry(key.into()).or_default().push(listener);
    }

    /// Mutates settings, re-validates, and fires listeners registered for `changed_key`.
    pub fn update<F>(&mut self, changed_key: &str, f: F)
    where
        F: FnOnce(&mut AppSettings),
    {
        f(&mut self.current);
        self.current.validate_and_clamp();
        if let Some(cbs) = self.listeners.get_mut(changed_key) {
            for cb in cbs {
                cb(&self.current);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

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

        let hits = Rc::new(Cell::new(0u32));
        let hits_clone = Rc::clone(&hits);
        let mut store = SettingsStore::new(loaded);
        store.subscribe(
            "appearance.theme_mode",
            Box::new(move |_| hits_clone.set(hits_clone.get() + 1)),
        );
        store.update("appearance.theme_mode", |s| {
            s.appearance.theme_mode = ThemeMode::Light;
        });
        assert_eq!(hits.get(), 1);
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
    fn save_json_matches_serde_pretty_output() {
        let def = AppSettings::default();
        assert_eq!(
            def.save_json().expect("save default"),
            serde_json::to_string_pretty(&def).expect("serde default"),
        );

        let mut custom = AppSettings::default();
        custom.general.language = "vi_VN \"quoted\"\\path\n".to_owned();
        custom.interface.grid_header_color = None;
        custom.spellcheck.dict_dir = Some(r"C:\dicts\vi".to_owned());
        custom.spellcheck.user_dictionary = vec!["Aegisub".to_owned(), "hlouis".to_owned()];
        custom.ui_state.window_width = Some(1440.0);
        custom.ui_state.dialogs_json = Some(r#"{"shift":100}"#.to_owned());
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
        assert!((snap_playback_speed(0.1) - 0.5).abs() < f64::EPSILON);
        assert!((snap_playback_speed(0.8) - 0.75).abs() < f64::EPSILON);
        assert!((snap_playback_speed(1.3) - 1.25).abs() < f64::EPSILON);
        assert!((snap_playback_speed(1.8) - 2.0).abs() < f64::EPSILON);
        assert!((step_playback_speed_up(1.0) - 1.25).abs() < f64::EPSILON);
        assert!((step_playback_speed_up(2.0) - 2.0).abs() < f64::EPSILON);
        assert!((step_playback_speed_down(1.0) - 0.75).abs() < f64::EPSILON);
        assert!((step_playback_speed_down(0.5) - 0.5).abs() < f64::EPSILON);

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
        full.audio.provider = "BestSource".to_owned();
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
        full.video.provider = "BestSource".to_owned();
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
            s.video.detached_video = next_u32() % 2 == 0;
            s.video.detached_video_x = i32::try_from(next_u32() % 400).unwrap_or(0) - 200;
            s.video.detached_video_y = i32::try_from(next_u32() % 400).unwrap_or(0) - 200;
            s.timing.adjacent_bias = f64::from(next_u32() % 100) / 100.0;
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
            s.playback_speed = PLAYBACK_SPEED_STEPS[usize::try_from(next_u32()).unwrap_or(0) % 6];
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
}
