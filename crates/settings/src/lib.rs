//! Typed application preferences model covering Aegisub 3.5.1 preference pages plus
//! `hlouis-sub-edit` additions (theme / Eye Comfort strength & schedule, performance overlay,
//! layout), with JSON schema versioning/migrations, validation & clamping, unknown-key
//! preservation, `aegisub-config` import, and key-based change notifications.
//!
//! Mirrors Aegisub `src/preferences.cpp` and `src/libresrc/default_config.json`.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use aegisub_config::ImportedSettings;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashMap;
use thiserror::Error;

mod persistence;
pub use persistence::merge_settings_file;

/// Current JSON schema version for `settings.json`.
pub const CURRENT_SCHEMA_VERSION: u32 = 3;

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

/// Advanced preference page.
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
                })
            }
        }

        deserializer.deserialize_map(AppSettingsVisitor)
    }
}

impl Serialize for AppSettings {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap as _;
        let mut map = serializer.serialize_map(Some(12 + self.unknown.len()))?;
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

const DEFAULT_UI_STATE_JSON: &str = concat!(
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
    "    \"recent_video_for_sub\": {}\n",
    "  }"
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
}

/// Zero-buffering byte-slice fast path for `AppSettings::load_json`.
/// Returns `None` on any backslash escape, unknown key, or unusual syntax so the caller falls
/// back to `serde_json::from_str` with 100% identical semantics and error reporting.
mod fast_load {
    use super::{
        AdvancedPrefs, AppSettings, AppearancePrefs, AudioPrefs, AutosavePrefs,
        CURRENT_SCHEMA_VERSION, GeneralPrefs, HiddenTagMarker, InterfacePrefs, PathsPrefs,
        SpellcheckPrefs, ThemeMode, TimingPrefs, UiStatePrefs, VideoPrefs,
    };
    use serde_json::Map;
    use std::collections::BTreeMap;

    struct Scanner<'a> {
        src: &'a str,
        b: &'a [u8],
        pos: usize,
    }

    impl<'a> Scanner<'a> {
        #[inline]
        const fn new(s: &'a str) -> Self {
            Self {
                src: s,
                b: s.as_bytes(),
                pos: 0,
            }
        }

        #[inline]
        fn skip_ws(&mut self) {
            let b = self.b;
            let mut p = self.pos;
            while p < b.len() {
                let c = b[p];
                if c == b' ' || c == b'\n' || c == b'\r' || c == b'\t' {
                    p += 1;
                } else {
                    break;
                }
            }
            self.pos = p;
        }

        #[inline]
        fn eat(&mut self, ch: u8) -> bool {
            self.skip_ws();
            if self.pos < self.b.len() && self.b[self.pos] == ch {
                self.pos += 1;
                true
            } else {
                false
            }
        }

        #[inline]
        fn peek(&mut self) -> Option<u8> {
            self.skip_ws();
            self.b.get(self.pos).copied()
        }

        /// Single-pass plain unescaped JSON string slice (returns `None` on `\` or control chars).
        #[inline]
        fn str_slice(&mut self) -> Option<&'a str> {
            self.skip_ws();
            let b = self.b;
            let mut p = self.pos;
            if p >= b.len() || b[p] != b'"' {
                return None;
            }
            p += 1;
            let start = p;
            while p < b.len() {
                let c = b[p];
                if c == b'"' {
                    self.pos = p + 1;
                    return Some(&self.src[start..p]);
                }
                if c == b'\\' || c < 0x20 {
                    return None;
                }
                p += 1;
            }
            None
        }

        #[inline]
        fn set_string(&mut self, dst: &mut String) -> Option<()> {
            let s = self.str_slice()?;
            s.clone_into(dst);
            Some(())
        }

        #[inline]
        fn parse_opt_string(&mut self, dst: &mut Option<String>) -> Option<()> {
            self.skip_ws();
            let rest = self.b.get(self.pos..)?;
            if rest.len() >= 4 && &rest[..4] == b"null" {
                self.pos += 4;
                *dst = None;
                return Some(());
            }
            *dst = Some(self.str_slice()?.to_owned());
            Some(())
        }

        #[inline]
        fn bool_val(&mut self) -> Option<bool> {
            self.skip_ws();
            let rest = self.b.get(self.pos..)?;
            match *rest.first()? {
                b't' if rest.len() >= 4 && &rest[..4] == b"true" => {
                    self.pos += 4;
                    Some(true)
                }
                b'f' if rest.len() >= 5 && &rest[..5] == b"false" => {
                    self.pos += 5;
                    Some(false)
                }
                _ => None,
            }
        }

        #[inline]
        fn u64_val(&mut self) -> Option<u64> {
            self.skip_ws();
            self.u64_val_no_ws()
        }

        #[inline]
        fn u64_val_no_ws(&mut self) -> Option<u64> {
            let b = self.b;
            let mut p = self.pos;
            if p >= b.len() {
                return None;
            }
            let d0 = b[p].wrapping_sub(b'0');
            if d0 >= 10 {
                return None;
            }
            let mut v = u64::from(d0);
            p += 1;
            // RFC 8259 forbids leading zeros on multi-digit integers.
            if d0 == 0 && p < b.len() && b[p].is_ascii_digit() {
                return None;
            }
            while p < b.len() {
                let d = b[p].wrapping_sub(b'0');
                if d >= 10 {
                    break;
                }
                v = v.checked_mul(10)?.checked_add(u64::from(d))?;
                p += 1;
            }
            self.pos = p;
            Some(v)
        }

        #[inline]
        fn i64_val(&mut self) -> Option<i64> {
            self.skip_ws();
            let neg = if self.pos < self.b.len() && self.b[self.pos] == b'-' {
                self.pos += 1;
                true
            } else {
                false
            };
            let u = self.u64_val_no_ws()?;
            if neg {
                i64::try_from(u).ok().and_then(i64::checked_neg)
            } else {
                i64::try_from(u).ok()
            }
        }

        #[inline]
        fn json_number_slice(&mut self) -> Option<&'a str> {
            self.skip_ws();
            let b = self.b;
            let start = self.pos;
            let mut p = start;
            if p < b.len() && b[p] == b'-' {
                p += 1;
            }
            if p >= b.len() {
                return None;
            }
            match b[p] {
                b'0' => {
                    p += 1;
                    if p < b.len() && b[p].is_ascii_digit() {
                        return None;
                    }
                }
                b'1'..=b'9' => {
                    p += 1;
                    while p < b.len() && b[p].is_ascii_digit() {
                        p += 1;
                    }
                }
                _ => return None,
            }
            if p < b.len() && b[p] == b'.' {
                p += 1;
                let frac_start = p;
                while p < b.len() && b[p].is_ascii_digit() {
                    p += 1;
                }
                if p == frac_start {
                    return None;
                }
            }
            if p < b.len() && (b[p] == b'e' || b[p] == b'E') {
                p += 1;
                if p < b.len() && (b[p] == b'+' || b[p] == b'-') {
                    p += 1;
                }
                let exp_start = p;
                while p < b.len() && b[p].is_ascii_digit() {
                    p += 1;
                }
                if p == exp_start {
                    return None;
                }
            }
            self.pos = p;
            Some(&self.src[start..p])
        }

        #[inline]
        fn f64_val(&mut self) -> Option<f64> {
            let s = self.json_number_slice()?;
            if s == "1.0" {
                return Some(1.0);
            }
            if s == "0.0" {
                return Some(0.0);
            }
            s.parse::<f64>().ok().filter(|v| v.is_finite())
        }

        #[inline]
        fn f32_val(&mut self) -> Option<f32> {
            let s = self.json_number_slice()?;
            if s == "1.0" {
                return Some(1.0);
            }
            if s == "0.0" {
                return Some(0.0);
            }
            s.parse::<f32>().ok().filter(|v| v.is_finite())
        }

        #[inline]
        fn parse_opt_f32(&mut self, dst: &mut Option<f32>) -> Option<()> {
            self.skip_ws();
            let rest = self.b.get(self.pos..)?;
            if rest.len() >= 4 && &rest[..4] == b"null" {
                self.pos += 4;
                *dst = None;
                return Some(());
            }
            *dst = Some(self.f32_val()?);
            Some(())
        }

        fn parse_string_map(&mut self, dst: &mut BTreeMap<String, String>) -> Option<()> {
            dst.clear();
            self.object(|k, s| {
                let v = s.str_slice()?;
                dst.insert(k.to_owned(), v.to_owned());
                Some(())
            })
        }

        fn parse_opt_rgba(&mut self, dst: &mut Option<[u8; 4]>) -> Option<()> {
            self.skip_ws();
            let rest = self.b.get(self.pos..)?;
            if rest.len() >= 4 && &rest[..4] == b"null" {
                self.pos += 4;
                *dst = None;
                return Some(());
            }
            if !self.eat(b'[') {
                return None;
            }
            let r = u8::try_from(self.u64_val()?).ok()?;
            if !self.eat(b',') {
                return None;
            }
            let g = u8::try_from(self.u64_val()?).ok()?;
            if !self.eat(b',') {
                return None;
            }
            let b = u8::try_from(self.u64_val()?).ok()?;
            if !self.eat(b',') {
                return None;
            }
            let a = u8::try_from(self.u64_val()?).ok()?;
            if !self.eat(b']') {
                return None;
            }
            *dst = Some([r, g, b, a]);
            Some(())
        }

        fn parse_string_vec(&mut self, dst: &mut Vec<String>) -> Option<()> {
            if !self.eat(b'[') {
                return None;
            }
            dst.clear();
            if self.eat(b']') {
                return Some(());
            }
            loop {
                dst.push(self.str_slice()?.to_owned());
                self.skip_ws();
                let c = *self.b.get(self.pos)?;
                self.pos += 1;
                if c == b',' {
                    continue;
                }
                if c == b']' {
                    return Some(());
                }
                return None;
            }
        }

        #[inline]
        fn object(
            &mut self,
            mut on_field: impl FnMut(&str, &mut Self) -> Option<()>,
        ) -> Option<()> {
            if !self.eat(b'{') {
                return None;
            }
            if self.eat(b'}') {
                return Some(());
            }
            loop {
                let key = self.str_slice()?;
                if !self.eat(b':') {
                    return None;
                }
                on_field(key, self)?;
                self.skip_ws();
                let c = *self.b.get(self.pos)?;
                self.pos += 1;
                if c == b',' {
                    continue;
                }
                if c == b'}' {
                    return Some(());
                }
                return None;
            }
        }
    }

    #[inline]
    fn mark_seen(seen: &mut u32, bit: u32) -> Option<()> {
        let mask = 1u32 << bit;
        if *seen & mask != 0 {
            return None;
        }
        *seen |= mask;
        Some(())
    }

    fn parse_general(sc: &mut Scanner<'_>, dst: &mut GeneralPrefs) -> Option<()> {
        let mut seen = 0u32;
        let mut has_lang = false;
        sc.object(|k, s| {
            match k {
                "language" => {
                    mark_seen(&mut seen, 0)?;
                    s.set_string(&mut dst.language)?;
                    has_lang = true;
                }
                "check_for_updates" => {
                    mark_seen(&mut seen, 1)?;
                    dst.check_for_updates = s.bool_val()?;
                }
                "max_recent_files" => {
                    mark_seen(&mut seen, 2)?;
                    dst.max_recent_files = u32::try_from(s.u64_val()?).ok()?;
                }
                "undo_levels" => {
                    mark_seen(&mut seen, 3)?;
                    dst.undo_levels = u32::try_from(s.u64_val()?).ok()?;
                }
                "undo_memory_mb" => {
                    mark_seen(&mut seen, 4)?;
                    dst.undo_memory_mb = u32::try_from(s.u64_val()?).ok()?;
                }
                "save_on_close" => {
                    mark_seen(&mut seen, 5)?;
                    dst.save_on_close = s.bool_val()?;
                }
                _ => return None,
            }
            Some(())
        })?;
        if !has_lang {
            "en_US".clone_into(&mut dst.language);
        }
        Some(())
    }

    fn parse_appearance(sc: &mut Scanner<'_>, dst: &mut AppearancePrefs) -> Option<()> {
        let mut seen = 0u32;
        let mut has_grid_font = false;
        let mut has_edit_font = false;
        sc.object(|k, s| {
            match k {
                "theme_mode" => {
                    mark_seen(&mut seen, 0)?;
                    dst.theme_mode = match s.str_slice()? {
                        "System" => ThemeMode::System,
                        "Light" => ThemeMode::Light,
                        "Dark" => ThemeMode::Dark,
                        "EyeComfortLight" => ThemeMode::EyeComfortLight,
                        "EyeComfortDark" => ThemeMode::EyeComfortDark,
                        _ => return None,
                    };
                }
                "eye_comfort_strength" => {
                    mark_seen(&mut seen, 1)?;
                    dst.eye_comfort_strength = u8::try_from(s.u64_val()?).ok()?;
                }
                "eye_comfort_schedule_enabled" => {
                    mark_seen(&mut seen, 2)?;
                    dst.eye_comfort_schedule_enabled = s.bool_val()?;
                }
                "eye_comfort_from_min" => {
                    mark_seen(&mut seen, 3)?;
                    dst.eye_comfort_from_min = u16::try_from(s.u64_val()?).ok()?;
                }
                "eye_comfort_to_min" => {
                    mark_seen(&mut seen, 4)?;
                    dst.eye_comfort_to_min = u16::try_from(s.u64_val()?).ok()?;
                }
                "show_performance_overlay" => {
                    mark_seen(&mut seen, 5)?;
                    dst.show_performance_overlay = s.bool_val()?;
                }
                "grid_font_face" => {
                    mark_seen(&mut seen, 6)?;
                    s.set_string(&mut dst.grid_font_face)?;
                    has_grid_font = true;
                }
                "grid_font_size" => {
                    mark_seen(&mut seen, 7)?;
                    dst.grid_font_size = u32::try_from(s.u64_val()?).ok()?;
                }
                "edit_box_font_face" => {
                    mark_seen(&mut seen, 8)?;
                    s.set_string(&mut dst.edit_box_font_face)?;
                    has_edit_font = true;
                }
                "edit_box_font_size" => {
                    mark_seen(&mut seen, 9)?;
                    dst.edit_box_font_size = u32::try_from(s.u64_val()?).ok()?;
                }
                _ => return None,
            }
            Some(())
        })?;
        if !has_grid_font {
            "Tahoma".clone_into(&mut dst.grid_font_face);
        }
        if !has_edit_font {
            "Consolas".clone_into(&mut dst.edit_box_font_face);
        }
        Some(())
    }

    fn parse_interface(sc: &mut Scanner<'_>, dst: &mut InterfacePrefs) -> Option<()> {
        let mut seen = 0u32;
        sc.object(|k, s| {
            match k {
                "show_toolbar" => {
                    mark_seen(&mut seen, 0)?;
                    dst.show_toolbar = s.bool_val()?;
                }
                "show_video" => {
                    mark_seen(&mut seen, 1)?;
                    dst.show_video = s.bool_val()?;
                }
                "show_audio" => {
                    mark_seen(&mut seen, 2)?;
                    dst.show_audio = s.bool_val()?;
                }
                "hide_overrides_mode" => {
                    mark_seen(&mut seen, 3)?;
                    dst.hide_overrides_mode = u8::try_from(s.u64_val()?).ok()?;
                }
                "hidden_tag_marker" => {
                    mark_seen(&mut seen, 4)?;
                    dst.hidden_tag_marker = match s.str_slice()? {
                        "AegisubCircle" => HiddenTagMarker::AegisubCircle,
                        "SmallDot" => HiddenTagMarker::SmallDot,
                        "AegisubSun" => HiddenTagMarker::AegisubSun,
                        "None" => HiddenTagMarker::None,
                        _ => return None,
                    };
                }
                "hide_karaoke_only_markers" => {
                    mark_seen(&mut seen, 5)?;
                    dst.hide_karaoke_only_markers = s.bool_val()?;
                }
                "show_col_layer" => {
                    mark_seen(&mut seen, 6)?;
                    dst.show_col_layer = s.bool_val()?;
                }
                "show_col_actor" => {
                    mark_seen(&mut seen, 7)?;
                    dst.show_col_actor = s.bool_val()?;
                }
                "show_col_effect" => {
                    mark_seen(&mut seen, 8)?;
                    dst.show_col_effect = s.bool_val()?;
                }
                "show_col_margins" => {
                    mark_seen(&mut seen, 9)?;
                    dst.show_col_margins = s.bool_val()?;
                }
                "show_col_cps" => {
                    mark_seen(&mut seen, 10)?;
                    dst.show_col_cps = s.bool_val()?;
                }
                "grid_header_color" => {
                    mark_seen(&mut seen, 11)?;
                    s.parse_opt_rgba(&mut dst.grid_header_color)?;
                }
                "grid_line_num_color" => {
                    mark_seen(&mut seen, 12)?;
                    s.parse_opt_rgba(&mut dst.grid_line_num_color)?;
                }
                _ => return None,
            }
            Some(())
        })
    }

    fn parse_audio(sc: &mut Scanner<'_>, dst: &mut AudioPrefs) -> Option<()> {
        let mut seen = 0u32;
        let mut has_prov = false;
        sc.object(|k, s| {
            match k {
                "provider" => {
                    mark_seen(&mut seen, 0)?;
                    s.set_string(&mut dst.provider)?;
                    has_prov = true;
                }
                "spectrum" => {
                    mark_seen(&mut seen, 1)?;
                    dst.spectrum = s.bool_val()?;
                }
                "spectrum_quality" => {
                    mark_seen(&mut seen, 2)?;
                    dst.spectrum_quality = u8::try_from(s.u64_val()?).ok()?;
                }
                "spectrum_freq_scale" => {
                    mark_seen(&mut seen, 3)?;
                    dst.spectrum_freq_scale = u8::try_from(s.u64_val()?).ok()?;
                }
                "spectrum_cutoff" => {
                    mark_seen(&mut seen, 4)?;
                    dst.spectrum_cutoff = s.i64_val()?;
                }
                "medusa_hotkeys" => {
                    mark_seen(&mut seen, 5)?;
                    dst.medusa_hotkeys = s.bool_val()?;
                }
                "auto_focus" => {
                    mark_seen(&mut seen, 6)?;
                    dst.auto_focus = s.bool_val()?;
                }
                "auto_commit" => {
                    mark_seen(&mut seen, 7)?;
                    dst.auto_commit = s.bool_val()?;
                }
                "lead_in_ms" => {
                    mark_seen(&mut seen, 8)?;
                    dst.lead_in_ms = s.i64_val()?;
                }
                "lead_out_ms" => {
                    mark_seen(&mut seen, 9)?;
                    dst.lead_out_ms = s.i64_val()?;
                }
                "cache_ram_mb" => {
                    mark_seen(&mut seen, 10)?;
                    dst.cache_ram_mb = u32::try_from(s.u64_val()?).ok()?;
                }
                "auto_snap_keyframes" => {
                    mark_seen(&mut seen, 11)?;
                    dst.auto_snap_keyframes = s.bool_val()?;
                }
                "snap_to_lines" => {
                    mark_seen(&mut seen, 12)?;
                    dst.snap_to_lines = s.bool_val()?;
                }
                "snap_distance_px" => {
                    mark_seen(&mut seen, 13)?;
                    dst.snap_distance_px = u32::try_from(s.u64_val()?).ok()?;
                }
                "smart_timing" => {
                    mark_seen(&mut seen, 14)?;
                    dst.smart_timing = s.bool_val()?;
                }
                _ => return None,
            }
            Some(())
        })?;
        if !has_prov {
            "FFmpegSource".clone_into(&mut dst.provider);
        }
        Some(())
    }

    fn parse_video(sc: &mut Scanner<'_>, dst: &mut VideoPrefs) -> Option<()> {
        let mut seen = 0u32;
        let mut has_prov = false;
        let mut has_sub = false;
        sc.object(|k, s| {
            match k {
                "provider" => {
                    mark_seen(&mut seen, 0)?;
                    s.set_string(&mut dst.provider)?;
                    has_prov = true;
                }
                "subtitle_provider" => {
                    mark_seen(&mut seen, 1)?;
                    s.set_string(&mut dst.subtitle_provider)?;
                    has_sub = true;
                }
                "default_zoom_idx" => {
                    mark_seen(&mut seen, 2)?;
                    dst.default_zoom_idx = u8::try_from(s.u64_val()?).ok()?;
                }
                "fast_jump_step" => {
                    mark_seen(&mut seen, 3)?;
                    dst.fast_jump_step = s.i64_val()?;
                }
                "check_script_res" => {
                    mark_seen(&mut seen, 4)?;
                    dst.check_script_res = u8::try_from(s.u64_val()?).ok()?;
                }
                "detached_video" => {
                    mark_seen(&mut seen, 5)?;
                    dst.detached_video = s.bool_val()?;
                }
                "detached_video_x" => {
                    mark_seen(&mut seen, 6)?;
                    dst.detached_video_x = i32::try_from(s.i64_val()?).ok()?;
                }
                "detached_video_y" => {
                    mark_seen(&mut seen, 7)?;
                    dst.detached_video_y = i32::try_from(s.i64_val()?).ok()?;
                }
                "detached_video_w" => {
                    mark_seen(&mut seen, 8)?;
                    dst.detached_video_w = u32::try_from(s.u64_val()?).ok()?;
                }
                "detached_video_h" => {
                    mark_seen(&mut seen, 9)?;
                    dst.detached_video_h = u32::try_from(s.u64_val()?).ok()?;
                }
                "idle_preindex_siblings" => {
                    mark_seen(&mut seen, 10)?;
                    dst.idle_preindex_siblings = s.bool_val()?;
                }
                "index_cache_max_mb" => {
                    mark_seen(&mut seen, 11)?;
                    dst.index_cache_max_mb = s.u64_val()?;
                }
                "scene_detection" => {
                    mark_seen(&mut seen, 12)?;
                    dst.scene_detection = s.bool_val()?;
                }
                "frame_cache_max_mb" => {
                    mark_seen(&mut seen, 13)?;
                    dst.frame_cache_max_mb = s.u64_val()?;
                }
                _ => return None,
            }
            Some(())
        })?;
        if !has_prov {
            "FFmpegSource".clone_into(&mut dst.provider);
        }
        if !has_sub {
            "libass".clone_into(&mut dst.subtitle_provider);
        }
        Some(())
    }

    fn parse_timing(sc: &mut Scanner<'_>, dst: &mut TimingPrefs) -> Option<()> {
        let mut seen = 0u32;
        sc.object(|k, s| {
            match k {
                "default_duration_ms" => {
                    mark_seen(&mut seen, 0)?;
                    dst.default_duration_ms = s.i64_val()?;
                }
                "enable_lead_in" => {
                    mark_seen(&mut seen, 1)?;
                    dst.enable_lead_in = s.bool_val()?;
                }
                "enable_lead_out" => {
                    mark_seen(&mut seen, 2)?;
                    dst.enable_lead_out = s.bool_val()?;
                }
                "enable_adjacent" => {
                    mark_seen(&mut seen, 3)?;
                    dst.enable_adjacent = s.bool_val()?;
                }
                "enable_keyframe" => {
                    mark_seen(&mut seen, 4)?;
                    dst.enable_keyframe = s.bool_val()?;
                }
                "adjacent_threshold_ms" => {
                    mark_seen(&mut seen, 5)?;
                    dst.adjacent_threshold_ms = s.i64_val()?;
                }
                "adjacent_bias" => {
                    mark_seen(&mut seen, 6)?;
                    dst.adjacent_bias = s.f64_val()?;
                }
                "key_start_before" => {
                    mark_seen(&mut seen, 7)?;
                    dst.key_start_before = s.i64_val()?;
                }
                "key_start_after" => {
                    mark_seen(&mut seen, 8)?;
                    dst.key_start_after = s.i64_val()?;
                }
                "key_end_before" => {
                    mark_seen(&mut seen, 9)?;
                    dst.key_end_before = s.i64_val()?;
                }
                "key_end_after" => {
                    mark_seen(&mut seen, 10)?;
                    dst.key_end_after = s.i64_val()?;
                }
                _ => return None,
            }
            Some(())
        })
    }

    fn parse_autosave(sc: &mut Scanner<'_>, dst: &mut AutosavePrefs) -> Option<()> {
        let mut seen = 0u32;
        sc.object(|k, s| {
            match k {
                "enabled" => {
                    mark_seen(&mut seen, 0)?;
                    dst.enabled = s.bool_val()?;
                }
                "interval_seconds" => {
                    mark_seen(&mut seen, 1)?;
                    dst.interval_seconds = s.u64_val()?;
                }
                "on_every_change" => {
                    mark_seen(&mut seen, 2)?;
                    dst.on_every_change = s.bool_val()?;
                }
                "backup_enabled" => {
                    mark_seen(&mut seen, 3)?;
                    dst.backup_enabled = s.bool_val()?;
                }
                "keep_count" => {
                    mark_seen(&mut seen, 4)?;
                    dst.keep_count = usize::try_from(s.u64_val()?).ok()?;
                }
                _ => return None,
            }
            Some(())
        })
    }

    fn parse_paths(sc: &mut Scanner<'_>, dst: &mut PathsPrefs) -> Option<()> {
        let mut seen = 0u32;
        let mut m = 0u8;
        sc.object(|k, s| {
            match k {
                "autosave_dir" => {
                    mark_seen(&mut seen, 0)?;
                    s.set_string(&mut dst.autosave_dir)?;
                    m |= 1;
                }
                "autobackup_dir" => {
                    mark_seen(&mut seen, 1)?;
                    s.set_string(&mut dst.autobackup_dir)?;
                    m |= 2;
                }
                "styles_catalog_dir" => {
                    mark_seen(&mut seen, 2)?;
                    s.set_string(&mut dst.styles_catalog_dir)?;
                    m |= 4;
                }
                _ => return None,
            }
            Some(())
        })?;
        if m & 1 == 0 {
            "?user/autosave".clone_into(&mut dst.autosave_dir);
        }
        if m & 2 == 0 {
            "?user/autoback".clone_into(&mut dst.autobackup_dir);
        }
        if m & 4 == 0 {
            "?user/catalog".clone_into(&mut dst.styles_catalog_dir);
        }
        Some(())
    }

    fn parse_spellcheck(sc: &mut Scanner<'_>, dst: &mut SpellcheckPrefs) -> Option<()> {
        let mut seen = 0u32;
        let mut m = 0u8;
        sc.object(|k, s| {
            match k {
                "enabled" => {
                    mark_seen(&mut seen, 0)?;
                    dst.enabled = s.bool_val()?;
                }
                "language" => {
                    mark_seen(&mut seen, 1)?;
                    s.set_string(&mut dst.language)?;
                    m |= 1;
                }
                "tone_style" => {
                    mark_seen(&mut seen, 2)?;
                    s.set_string(&mut dst.tone_style)?;
                    m |= 2;
                }
                "dict_dir" => {
                    mark_seen(&mut seen, 3)?;
                    s.parse_opt_string(&mut dst.dict_dir)?;
                }
                "user_dictionary" => {
                    mark_seen(&mut seen, 4)?;
                    s.parse_string_vec(&mut dst.user_dictionary)?;
                }
                _ => return None,
            }
            Some(())
        })?;
        if m & 1 == 0 {
            "auto".clone_into(&mut dst.language);
        }
        if m & 2 == 0 {
            "traditional".clone_into(&mut dst.tone_style);
        }
        Some(())
    }

    fn parse_advanced(sc: &mut Scanner<'_>, dst: &mut AdvancedPrefs) -> Option<()> {
        let mut seen = 0u32;
        sc.object(|k, s| {
            match k {
                "worker_threads" => {
                    mark_seen(&mut seen, 0)?;
                    dst.worker_threads = u16::try_from(s.u64_val()?).ok()?;
                }
                "hardware_decode" => {
                    mark_seen(&mut seen, 1)?;
                    dst.hardware_decode = s.bool_val()?;
                }
                "log_max_entries" => {
                    mark_seen(&mut seen, 2)?;
                    dst.log_max_entries = usize::try_from(s.u64_val()?).ok()?;
                }
                _ => return None,
            }
            Some(())
        })
    }

    #[allow(clippy::too_many_lines)]
    fn parse_ui_state(sc: &mut Scanner<'_>, dst: &mut UiStatePrefs) -> Option<()> {
        let mut seen = 0u32;
        let mut m = 0u8;
        sc.object(|k, s| {
            match k {
                "audio_h_zoom_ms_per_px" => {
                    mark_seen(&mut seen, 0)?;
                    dst.audio_h_zoom_ms_per_px = s.f64_val()?;
                }
                "audio_v_zoom" => {
                    mark_seen(&mut seen, 1)?;
                    dst.audio_v_zoom = s.f32_val()?;
                }
                "audio_volume" => {
                    mark_seen(&mut seen, 2)?;
                    dst.audio_volume = s.f32_val()?;
                }
                "audio_spectrum_mode" => {
                    mark_seen(&mut seen, 3)?;
                    dst.audio_spectrum_mode = s.bool_val()?;
                }
                "top_height_ratio" => {
                    mark_seen(&mut seen, 4)?;
                    dst.top_height_ratio = s.f32_val()?;
                }
                "video_width_ratio" => {
                    mark_seen(&mut seen, 5)?;
                    dst.video_width_ratio = s.f32_val()?;
                }
                "audio_height_ratio" => {
                    mark_seen(&mut seen, 6)?;
                    dst.audio_height_ratio = s.f32_val()?;
                }
                "video_zoom_fit" => {
                    mark_seen(&mut seen, 7)?;
                    dst.video_zoom_fit = s.bool_val()?;
                }
                "video_zoom_tenths" => {
                    mark_seen(&mut seen, 8)?;
                    dst.video_zoom_tenths = u16::try_from(s.u64_val()?).ok()?;
                }
                "window_width" => {
                    mark_seen(&mut seen, 9)?;
                    s.parse_opt_f32(&mut dst.window_width)?;
                }
                "window_height" => {
                    mark_seen(&mut seen, 10)?;
                    s.parse_opt_f32(&mut dst.window_height)?;
                }
                "window_x" => {
                    mark_seen(&mut seen, 11)?;
                    s.parse_opt_f32(&mut dst.window_x)?;
                }
                "window_y" => {
                    mark_seen(&mut seen, 12)?;
                    s.parse_opt_f32(&mut dst.window_y)?;
                }
                "window_maximized" => {
                    mark_seen(&mut seen, 13)?;
                    dst.window_maximized = s.bool_val()?;
                }
                "dialogs_json" => {
                    mark_seen(&mut seen, 14)?;
                    s.parse_opt_string(&mut dst.dialogs_json)?;
                }
                "sort_key" => {
                    mark_seen(&mut seen, 15)?;
                    s.set_string(&mut dst.sort_key)?;
                    m |= 1;
                }
                "sort_reverse" => {
                    mark_seen(&mut seen, 16)?;
                    dst.sort_reverse = s.bool_val()?;
                }
                "sort_selected_only" => {
                    mark_seen(&mut seen, 17)?;
                    dst.sort_selected_only = s.bool_val()?;
                }
                "export_format" => {
                    mark_seen(&mut seen, 18)?;
                    s.set_string(&mut dst.export_format)?;
                    m |= 2;
                }
                "export_fps_enabled" => {
                    mark_seen(&mut seen, 19)?;
                    dst.export_fps_enabled = s.bool_val()?;
                }
                "export_fps_mode" => {
                    mark_seen(&mut seen, 20)?;
                    s.set_string(&mut dst.export_fps_mode)?;
                    m |= 4;
                }
                "export_input_fps" => {
                    mark_seen(&mut seen, 21)?;
                    dst.export_input_fps = s.f64_val()?;
                }
                "export_output_fps" => {
                    mark_seen(&mut seen, 22)?;
                    dst.export_output_fps = s.f64_val()?;
                }
                "export_fps_reverse" => {
                    mark_seen(&mut seen, 23)?;
                    dst.export_fps_reverse = s.bool_val()?;
                }
                "export_clean_enabled" => {
                    mark_seen(&mut seen, 24)?;
                    dst.export_clean_enabled = s.bool_val()?;
                }
                "export_strip_garbage" => {
                    mark_seen(&mut seen, 25)?;
                    dst.export_strip_garbage = s.bool_val()?;
                }
                "export_strip_extra_info" => {
                    mark_seen(&mut seen, 26)?;
                    dst.export_strip_extra_info = s.bool_val()?;
                }
                "export_strip_unused_styles" => {
                    mark_seen(&mut seen, 27)?;
                    dst.export_strip_unused_styles = s.bool_val()?;
                }
                "export_strip_comments" => {
                    mark_seen(&mut seen, 28)?;
                    dst.export_strip_comments = s.bool_val()?;
                }
                "recent_video_for_sub" => {
                    mark_seen(&mut seen, 29)?;
                    s.parse_string_map(&mut dst.recent_video_for_sub)?;
                }
                _ => return None,
            }
            Some(())
        })?;
        if m & 1 == 0 {
            "Start".clone_into(&mut dst.sort_key);
        }
        if m & 2 == 0 {
            "Ass".clone_into(&mut dst.export_format);
        }
        if m & 4 == 0 {
            "CfrToCfr".clone_into(&mut dst.export_fps_mode);
        }
        Some(())
    }

    /// Constructs a blank `AppSettings` with all scalar defaults set and all `String` fields empty
    /// (zero heap allocations) so present JSON strings allocate only once.
    #[allow(clippy::too_many_lines)]
    fn empty_strings_default() -> AppSettings {
        AppSettings {
            schema_version: CURRENT_SCHEMA_VERSION,
            general: GeneralPrefs {
                language: String::new(),
                check_for_updates: true,
                max_recent_files: 16,
                undo_levels: 200,
                undo_memory_mb: 256,
                save_on_close: true,
            },
            appearance: AppearancePrefs {
                theme_mode: ThemeMode::System,
                eye_comfort_strength: 60,
                eye_comfort_schedule_enabled: false,
                eye_comfort_from_min: 1200,
                eye_comfort_to_min: 360,
                show_performance_overlay: false,
                grid_font_face: String::new(),
                grid_font_size: 9,
                edit_box_font_face: String::new(),
                edit_box_font_size: 11,
            },
            interface: InterfacePrefs::default(),
            audio: AudioPrefs {
                provider: String::new(),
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
            },
            video: VideoPrefs {
                provider: String::new(),
                subtitle_provider: String::new(),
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
            },
            timing: TimingPrefs::default(),
            autosave: AutosavePrefs::default(),
            paths: PathsPrefs {
                autosave_dir: String::new(),
                autobackup_dir: String::new(),
                styles_catalog_dir: String::new(),
            },
            spellcheck: SpellcheckPrefs {
                enabled: true,
                language: String::new(),
                tone_style: String::new(),
                dict_dir: None,
                user_dictionary: Vec::new(),
            },
            advanced: AdvancedPrefs::default(),
            ui_state: UiStatePrefs {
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
                sort_key: String::new(),
                sort_reverse: false,
                sort_selected_only: false,
                export_format: String::new(),
                export_fps_enabled: false,
                export_fps_mode: String::new(),
                export_input_fps: 24_000.0 / 1_001.0,
                export_output_fps: 25.0,
                export_fps_reverse: false,
                export_clean_enabled: true,
                export_strip_garbage: true,
                export_strip_extra_info: true,
                export_strip_unused_styles: false,
                export_strip_comments: false,
                recent_video_for_sub: BTreeMap::new(),
            },
            unknown: Map::new(),
        }
    }

    impl Scanner<'_> {
        /// Matches `"key"` followed by optional whitespace and `:` in one slice prefix check.
        #[inline]
        fn key_colon(&mut self, quoted_key: &[u8]) -> bool {
            self.skip_ws();
            let b = self.b;
            let p = self.pos;
            let klen = quoted_key.len();
            if p + klen <= b.len() && &b[p..p + klen] == quoted_key {
                self.pos = p + klen;
                return self.eat(b':');
            }
            false
        }

        #[inline]
        fn comma_key_colon(&mut self, quoted_key: &[u8]) -> bool {
            let b = self.b;
            let p = self.pos;
            let klen = quoted_key.len();
            if p + 6 + klen + 2 <= b.len()
                && &b[p..p + 6] == b",\n    "
                && &b[p + 6..p + 6 + klen] == quoted_key
                && b[p + 6 + klen] == b':'
                && b[p + 6 + klen + 1] == b' '
            {
                self.pos = p + 6 + klen + 2;
                return true;
            }
            self.eat(b',') && self.key_colon(quoted_key)
        }
    }

    #[allow(clippy::too_many_lines)]
    fn try_parse_canonical(json: &str) -> Option<AppSettings> {
        let mut s = Scanner::new(json);
        let mut out = empty_strings_default();

        if !s.eat(b'{') || !s.key_colon(br#""schema_version""#) {
            return None;
        }
        out.schema_version = u32::try_from(s.u64_val()?).ok()?;

        // general
        if !s.comma_key_colon(br#""general""#) || !s.eat(b'{') || !s.key_colon(br#""language""#) {
            return None;
        }
        s.set_string(&mut out.general.language)?;
        if !s.comma_key_colon(br#""check_for_updates""#) {
            return None;
        }
        out.general.check_for_updates = s.bool_val()?;
        if !s.comma_key_colon(br#""max_recent_files""#) {
            return None;
        }
        out.general.max_recent_files = u32::try_from(s.u64_val()?).ok()?;
        if !s.comma_key_colon(br#""undo_levels""#) {
            return None;
        }
        out.general.undo_levels = u32::try_from(s.u64_val()?).ok()?;
        if !s.comma_key_colon(br#""undo_memory_mb""#) {
            return None;
        }
        out.general.undo_memory_mb = u32::try_from(s.u64_val()?).ok()?;
        if !s.comma_key_colon(br#""save_on_close""#) {
            return None;
        }
        out.general.save_on_close = s.bool_val()?;
        if !s.eat(b'}') {
            return None;
        }

        // appearance
        if !s.comma_key_colon(br#""appearance""#)
            || !s.eat(b'{')
            || !s.key_colon(br#""theme_mode""#)
        {
            return None;
        }
        out.appearance.theme_mode = match s.str_slice()? {
            "System" => ThemeMode::System,
            "Light" => ThemeMode::Light,
            "Dark" => ThemeMode::Dark,
            "EyeComfortLight" => ThemeMode::EyeComfortLight,
            "EyeComfortDark" => ThemeMode::EyeComfortDark,
            _ => return None,
        };
        if !s.comma_key_colon(br#""eye_comfort_strength""#) {
            return None;
        }
        out.appearance.eye_comfort_strength = u8::try_from(s.u64_val()?).ok()?;
        if !s.comma_key_colon(br#""eye_comfort_schedule_enabled""#) {
            return None;
        }
        out.appearance.eye_comfort_schedule_enabled = s.bool_val()?;
        if !s.comma_key_colon(br#""eye_comfort_from_min""#) {
            return None;
        }
        out.appearance.eye_comfort_from_min = u16::try_from(s.u64_val()?).ok()?;
        if !s.comma_key_colon(br#""eye_comfort_to_min""#) {
            return None;
        }
        out.appearance.eye_comfort_to_min = u16::try_from(s.u64_val()?).ok()?;
        if !s.comma_key_colon(br#""show_performance_overlay""#) {
            return None;
        }
        out.appearance.show_performance_overlay = s.bool_val()?;
        if !s.comma_key_colon(br#""grid_font_face""#) {
            return None;
        }
        s.set_string(&mut out.appearance.grid_font_face)?;
        if !s.comma_key_colon(br#""grid_font_size""#) {
            return None;
        }
        out.appearance.grid_font_size = u32::try_from(s.u64_val()?).ok()?;
        if !s.comma_key_colon(br#""edit_box_font_face""#) {
            return None;
        }
        s.set_string(&mut out.appearance.edit_box_font_face)?;
        if !s.comma_key_colon(br#""edit_box_font_size""#) {
            return None;
        }
        out.appearance.edit_box_font_size = u32::try_from(s.u64_val()?).ok()?;
        if !s.eat(b'}') {
            return None;
        }

        // interface
        if !s.comma_key_colon(br#""interface""#)
            || !s.eat(b'{')
            || !s.key_colon(br#""show_toolbar""#)
        {
            return None;
        }
        out.interface.show_toolbar = s.bool_val()?;
        if !s.comma_key_colon(br#""show_video""#) {
            return None;
        }
        out.interface.show_video = s.bool_val()?;
        if !s.comma_key_colon(br#""show_audio""#) {
            return None;
        }
        out.interface.show_audio = s.bool_val()?;
        if !s.comma_key_colon(br#""hide_overrides_mode""#) {
            return None;
        }
        out.interface.hide_overrides_mode = u8::try_from(s.u64_val()?).ok()?;
        if !s.comma_key_colon(br#""hidden_tag_marker""#) {
            return None;
        }
        out.interface.hidden_tag_marker = match s.str_slice()? {
            "AegisubCircle" => HiddenTagMarker::AegisubCircle,
            "SmallDot" => HiddenTagMarker::SmallDot,
            "AegisubSun" => HiddenTagMarker::AegisubSun,
            "None" => HiddenTagMarker::None,
            _ => return None,
        };
        if !s.comma_key_colon(br#""hide_karaoke_only_markers""#) {
            return None;
        }
        out.interface.hide_karaoke_only_markers = s.bool_val()?;
        if !s.comma_key_colon(br#""show_col_layer""#) {
            return None;
        }
        out.interface.show_col_layer = s.bool_val()?;
        if !s.comma_key_colon(br#""show_col_actor""#) {
            return None;
        }
        out.interface.show_col_actor = s.bool_val()?;
        if !s.comma_key_colon(br#""show_col_effect""#) {
            return None;
        }
        out.interface.show_col_effect = s.bool_val()?;
        if !s.comma_key_colon(br#""show_col_margins""#) {
            return None;
        }
        out.interface.show_col_margins = s.bool_val()?;
        if !s.comma_key_colon(br#""show_col_cps""#) {
            return None;
        }
        out.interface.show_col_cps = s.bool_val()?;
        if !s.comma_key_colon(br#""grid_header_color""#) {
            return None;
        }
        s.parse_opt_rgba(&mut out.interface.grid_header_color)?;
        if !s.comma_key_colon(br#""grid_line_num_color""#) {
            return None;
        }
        s.parse_opt_rgba(&mut out.interface.grid_line_num_color)?;
        if !s.eat(b'}') {
            return None;
        }

        // audio
        if !s.comma_key_colon(br#""audio""#) || !s.eat(b'{') || !s.key_colon(br#""provider""#) {
            return None;
        }
        s.set_string(&mut out.audio.provider)?;
        if !s.comma_key_colon(br#""spectrum""#) {
            return None;
        }
        out.audio.spectrum = s.bool_val()?;
        if !s.comma_key_colon(br#""spectrum_quality""#) {
            return None;
        }
        out.audio.spectrum_quality = u8::try_from(s.u64_val()?).ok()?;
        if !s.comma_key_colon(br#""spectrum_freq_scale""#) {
            return None;
        }
        out.audio.spectrum_freq_scale = u8::try_from(s.u64_val()?).ok()?;
        if !s.comma_key_colon(br#""spectrum_cutoff""#) {
            return None;
        }
        out.audio.spectrum_cutoff = s.i64_val()?;
        if !s.comma_key_colon(br#""medusa_hotkeys""#) {
            return None;
        }
        out.audio.medusa_hotkeys = s.bool_val()?;
        if !s.comma_key_colon(br#""auto_focus""#) {
            return None;
        }
        out.audio.auto_focus = s.bool_val()?;
        if !s.comma_key_colon(br#""auto_commit""#) {
            return None;
        }
        out.audio.auto_commit = s.bool_val()?;
        if !s.comma_key_colon(br#""lead_in_ms""#) {
            return None;
        }
        out.audio.lead_in_ms = s.i64_val()?;
        if !s.comma_key_colon(br#""lead_out_ms""#) {
            return None;
        }
        out.audio.lead_out_ms = s.i64_val()?;
        if !s.comma_key_colon(br#""cache_ram_mb""#) {
            return None;
        }
        out.audio.cache_ram_mb = u32::try_from(s.u64_val()?).ok()?;
        if !s.comma_key_colon(br#""auto_snap_keyframes""#) {
            return None;
        }
        out.audio.auto_snap_keyframes = s.bool_val()?;
        if !s.comma_key_colon(br#""snap_to_lines""#) {
            return None;
        }
        out.audio.snap_to_lines = s.bool_val()?;
        if !s.comma_key_colon(br#""snap_distance_px""#) {
            return None;
        }
        out.audio.snap_distance_px = u32::try_from(s.u64_val()?).ok()?;
        if !s.comma_key_colon(br#""smart_timing""#) {
            return None;
        }
        out.audio.smart_timing = s.bool_val()?;
        if !s.eat(b'}') {
            return None;
        }

        // video
        if !s.comma_key_colon(br#""video""#) || !s.eat(b'{') || !s.key_colon(br#""provider""#) {
            return None;
        }
        s.set_string(&mut out.video.provider)?;
        if !s.comma_key_colon(br#""subtitle_provider""#) {
            return None;
        }
        s.set_string(&mut out.video.subtitle_provider)?;
        if !s.comma_key_colon(br#""default_zoom_idx""#) {
            return None;
        }
        out.video.default_zoom_idx = u8::try_from(s.u64_val()?).ok()?;
        if !s.comma_key_colon(br#""fast_jump_step""#) {
            return None;
        }
        out.video.fast_jump_step = s.i64_val()?;
        if !s.comma_key_colon(br#""check_script_res""#) {
            return None;
        }
        out.video.check_script_res = u8::try_from(s.u64_val()?).ok()?;
        if !s.comma_key_colon(br#""detached_video""#) {
            return None;
        }
        out.video.detached_video = s.bool_val()?;
        if !s.comma_key_colon(br#""detached_video_x""#) {
            return None;
        }
        out.video.detached_video_x = i32::try_from(s.i64_val()?).ok()?;
        if !s.comma_key_colon(br#""detached_video_y""#) {
            return None;
        }
        out.video.detached_video_y = i32::try_from(s.i64_val()?).ok()?;
        if !s.comma_key_colon(br#""detached_video_w""#) {
            return None;
        }
        out.video.detached_video_w = u32::try_from(s.u64_val()?).ok()?;
        if !s.comma_key_colon(br#""detached_video_h""#) {
            return None;
        }
        out.video.detached_video_h = u32::try_from(s.u64_val()?).ok()?;
        if !s.comma_key_colon(br#""idle_preindex_siblings""#) {
            return None;
        }
        out.video.idle_preindex_siblings = s.bool_val()?;
        if !s.comma_key_colon(br#""index_cache_max_mb""#) {
            return None;
        }
        out.video.index_cache_max_mb = s.u64_val()?;
        if !s.comma_key_colon(br#""scene_detection""#) {
            return None;
        }
        out.video.scene_detection = s.bool_val()?;
        if !s.comma_key_colon(br#""frame_cache_max_mb""#) {
            return None;
        }
        out.video.frame_cache_max_mb = s.u64_val()?;
        if !s.eat(b'}') {
            return None;
        }

        // timing
        if !s.comma_key_colon(br#""timing""#)
            || !s.eat(b'{')
            || !s.key_colon(br#""default_duration_ms""#)
        {
            return None;
        }
        out.timing.default_duration_ms = s.i64_val()?;
        if !s.comma_key_colon(br#""enable_lead_in""#) {
            return None;
        }
        out.timing.enable_lead_in = s.bool_val()?;
        if !s.comma_key_colon(br#""enable_lead_out""#) {
            return None;
        }
        out.timing.enable_lead_out = s.bool_val()?;
        if !s.comma_key_colon(br#""enable_adjacent""#) {
            return None;
        }
        out.timing.enable_adjacent = s.bool_val()?;
        if !s.comma_key_colon(br#""enable_keyframe""#) {
            return None;
        }
        out.timing.enable_keyframe = s.bool_val()?;
        if !s.comma_key_colon(br#""adjacent_threshold_ms""#) {
            return None;
        }
        out.timing.adjacent_threshold_ms = s.i64_val()?;
        if !s.comma_key_colon(br#""adjacent_bias""#) {
            return None;
        }
        out.timing.adjacent_bias = s.f64_val()?;
        if !s.comma_key_colon(br#""key_start_before""#) {
            return None;
        }
        out.timing.key_start_before = s.i64_val()?;
        if !s.comma_key_colon(br#""key_start_after""#) {
            return None;
        }
        out.timing.key_start_after = s.i64_val()?;
        if !s.comma_key_colon(br#""key_end_before""#) {
            return None;
        }
        out.timing.key_end_before = s.i64_val()?;
        if !s.comma_key_colon(br#""key_end_after""#) {
            return None;
        }
        out.timing.key_end_after = s.i64_val()?;
        if !s.eat(b'}') {
            return None;
        }

        // autosave
        if !s.comma_key_colon(br#""autosave""#) || !s.eat(b'{') || !s.key_colon(br#""enabled""#) {
            return None;
        }
        out.autosave.enabled = s.bool_val()?;
        if !s.comma_key_colon(br#""interval_seconds""#) {
            return None;
        }
        out.autosave.interval_seconds = s.u64_val()?;
        if !s.comma_key_colon(br#""on_every_change""#) {
            return None;
        }
        out.autosave.on_every_change = s.bool_val()?;
        if !s.comma_key_colon(br#""backup_enabled""#) {
            return None;
        }
        out.autosave.backup_enabled = s.bool_val()?;
        if !s.comma_key_colon(br#""keep_count""#) {
            return None;
        }
        out.autosave.keep_count = usize::try_from(s.u64_val()?).ok()?;
        if !s.eat(b'}') {
            return None;
        }

        // paths
        if !s.comma_key_colon(br#""paths""#) || !s.eat(b'{') || !s.key_colon(br#""autosave_dir""#) {
            return None;
        }
        s.set_string(&mut out.paths.autosave_dir)?;
        if !s.comma_key_colon(br#""autobackup_dir""#) {
            return None;
        }
        s.set_string(&mut out.paths.autobackup_dir)?;
        if !s.comma_key_colon(br#""styles_catalog_dir""#) {
            return None;
        }
        s.set_string(&mut out.paths.styles_catalog_dir)?;
        if !s.eat(b'}') {
            return None;
        }

        // spellcheck
        if !s.comma_key_colon(br#""spellcheck""#) || !s.eat(b'{') || !s.key_colon(br#""enabled""#) {
            return None;
        }
        out.spellcheck.enabled = s.bool_val()?;
        if !s.comma_key_colon(br#""language""#) {
            return None;
        }
        s.set_string(&mut out.spellcheck.language)?;
        if !s.comma_key_colon(br#""tone_style""#) {
            return None;
        }
        s.set_string(&mut out.spellcheck.tone_style)?;
        if !s.comma_key_colon(br#""dict_dir""#) {
            return None;
        }
        s.parse_opt_string(&mut out.spellcheck.dict_dir)?;
        if !s.comma_key_colon(br#""user_dictionary""#) {
            return None;
        }
        s.parse_string_vec(&mut out.spellcheck.user_dictionary)?;
        if !s.eat(b'}') {
            return None;
        }

        // advanced
        if !s.comma_key_colon(br#""advanced""#)
            || !s.eat(b'{')
            || !s.key_colon(br#""worker_threads""#)
        {
            return None;
        }
        out.advanced.worker_threads = u16::try_from(s.u64_val()?).ok()?;
        if !s.comma_key_colon(br#""hardware_decode""#) {
            return None;
        }
        out.advanced.hardware_decode = s.bool_val()?;
        if !s.comma_key_colon(br#""log_max_entries""#) {
            return None;
        }
        out.advanced.log_max_entries = usize::try_from(s.u64_val()?).ok()?;
        if !s.eat(b'}') {
            return None;
        }

        // ui_state
        if s.b
            .get(s.pos..)
            .is_some_and(|rest| rest.starts_with(super::DEFAULT_UI_STATE_JSON.as_bytes()))
        {
            s.pos += super::DEFAULT_UI_STATE_JSON.len();
            "Start".clone_into(&mut out.ui_state.sort_key);
            "Ass".clone_into(&mut out.ui_state.export_format);
            "CfrToCfr".clone_into(&mut out.ui_state.export_fps_mode);
            if !s.eat(b'}') || s.peek().is_some() {
                return None;
            }
            return Some(out);
        }

        // ui_state (non-default field-by-field)
        if !s.comma_key_colon(br#""ui_state""#)
            || !s.eat(b'{')
            || !s.key_colon(br#""audio_h_zoom_ms_per_px""#)
        {
            return None;
        }
        out.ui_state.audio_h_zoom_ms_per_px = s.f64_val()?;
        if !s.comma_key_colon(br#""audio_v_zoom""#) {
            return None;
        }
        out.ui_state.audio_v_zoom = s.f32_val()?;
        if !s.comma_key_colon(br#""audio_volume""#) {
            return None;
        }
        out.ui_state.audio_volume = s.f32_val()?;
        if !s.comma_key_colon(br#""audio_spectrum_mode""#) {
            return None;
        }
        out.ui_state.audio_spectrum_mode = s.bool_val()?;
        if !s.comma_key_colon(br#""top_height_ratio""#) {
            return None;
        }
        out.ui_state.top_height_ratio = s.f32_val()?;
        if !s.comma_key_colon(br#""video_width_ratio""#) {
            return None;
        }
        out.ui_state.video_width_ratio = s.f32_val()?;
        if !s.comma_key_colon(br#""audio_height_ratio""#) {
            return None;
        }
        out.ui_state.audio_height_ratio = s.f32_val()?;
        if !s.comma_key_colon(br#""video_zoom_fit""#) {
            return None;
        }
        out.ui_state.video_zoom_fit = s.bool_val()?;
        if !s.comma_key_colon(br#""video_zoom_tenths""#) {
            return None;
        }
        out.ui_state.video_zoom_tenths = u16::try_from(s.u64_val()?).ok()?;
        if !s.comma_key_colon(br#""window_width""#) {
            return None;
        }
        s.parse_opt_f32(&mut out.ui_state.window_width)?;
        if !s.comma_key_colon(br#""window_height""#) {
            return None;
        }
        s.parse_opt_f32(&mut out.ui_state.window_height)?;
        if !s.comma_key_colon(br#""window_x""#) {
            return None;
        }
        s.parse_opt_f32(&mut out.ui_state.window_x)?;
        if !s.comma_key_colon(br#""window_y""#) {
            return None;
        }
        s.parse_opt_f32(&mut out.ui_state.window_y)?;
        if !s.comma_key_colon(br#""window_maximized""#) {
            return None;
        }
        out.ui_state.window_maximized = s.bool_val()?;
        if !s.comma_key_colon(br#""dialogs_json""#) {
            return None;
        }
        s.parse_opt_string(&mut out.ui_state.dialogs_json)?;
        if !s.comma_key_colon(br#""sort_key""#) {
            return None;
        }
        s.set_string(&mut out.ui_state.sort_key)?;
        if !s.comma_key_colon(br#""sort_reverse""#) {
            return None;
        }
        out.ui_state.sort_reverse = s.bool_val()?;
        if !s.comma_key_colon(br#""sort_selected_only""#) {
            return None;
        }
        out.ui_state.sort_selected_only = s.bool_val()?;
        if !s.comma_key_colon(br#""export_format""#) {
            return None;
        }
        s.set_string(&mut out.ui_state.export_format)?;
        if !s.comma_key_colon(br#""export_fps_enabled""#) {
            return None;
        }
        out.ui_state.export_fps_enabled = s.bool_val()?;
        if !s.comma_key_colon(br#""export_fps_mode""#) {
            return None;
        }
        s.set_string(&mut out.ui_state.export_fps_mode)?;
        if !s.comma_key_colon(br#""export_input_fps""#) {
            return None;
        }
        out.ui_state.export_input_fps = s.f64_val()?;
        if !s.comma_key_colon(br#""export_output_fps""#) {
            return None;
        }
        out.ui_state.export_output_fps = s.f64_val()?;
        if !s.comma_key_colon(br#""export_fps_reverse""#) {
            return None;
        }
        out.ui_state.export_fps_reverse = s.bool_val()?;
        if !s.comma_key_colon(br#""export_clean_enabled""#) {
            return None;
        }
        out.ui_state.export_clean_enabled = s.bool_val()?;
        if !s.comma_key_colon(br#""export_strip_garbage""#) {
            return None;
        }
        out.ui_state.export_strip_garbage = s.bool_val()?;
        if !s.comma_key_colon(br#""export_strip_extra_info""#) {
            return None;
        }
        out.ui_state.export_strip_extra_info = s.bool_val()?;
        if !s.comma_key_colon(br#""export_strip_unused_styles""#) {
            return None;
        }
        out.ui_state.export_strip_unused_styles = s.bool_val()?;
        if !s.comma_key_colon(br#""export_strip_comments""#) {
            return None;
        }
        out.ui_state.export_strip_comments = s.bool_val()?;
        if !s.comma_key_colon(br#""recent_video_for_sub""#) {
            return None;
        }
        s.parse_string_map(&mut out.ui_state.recent_video_for_sub)?;
        if !s.eat(b'}') || !s.eat(b'}') || s.peek().is_some() {
            return None;
        }
        Some(out)
    }

    #[allow(clippy::too_many_lines)]
    pub fn try_parse(json: &str) -> Option<AppSettings> {
        if let Some(parsed) = try_parse_canonical(json) {
            return Some(parsed);
        }
        let mut sc = Scanner::new(json);
        let mut out = empty_strings_default();
        let mut seen_sections = 0u16;
        let mut seen_top = 0u32;

        sc.object(|k, s| {
            match k {
                "schema_version" => {
                    mark_seen(&mut seen_top, 0)?;
                    out.schema_version = u32::try_from(s.u64_val()?).ok()?;
                }
                "general" => {
                    mark_seen(&mut seen_top, 1)?;
                    parse_general(s, &mut out.general)?;
                    seen_sections |= 1 << 0;
                }
                "appearance" => {
                    mark_seen(&mut seen_top, 2)?;
                    parse_appearance(s, &mut out.appearance)?;
                    seen_sections |= 1 << 1;
                }
                "interface" => {
                    mark_seen(&mut seen_top, 3)?;
                    parse_interface(s, &mut out.interface)?;
                }
                "audio" => {
                    mark_seen(&mut seen_top, 4)?;
                    parse_audio(s, &mut out.audio)?;
                    seen_sections |= 1 << 2;
                }
                "video" => {
                    mark_seen(&mut seen_top, 5)?;
                    parse_video(s, &mut out.video)?;
                    seen_sections |= 1 << 3;
                }
                "timing" => {
                    mark_seen(&mut seen_top, 6)?;
                    parse_timing(s, &mut out.timing)?;
                }
                "autosave" => {
                    mark_seen(&mut seen_top, 7)?;
                    parse_autosave(s, &mut out.autosave)?;
                }
                "paths" => {
                    mark_seen(&mut seen_top, 8)?;
                    parse_paths(s, &mut out.paths)?;
                    seen_sections |= 1 << 4;
                }
                "spellcheck" => {
                    mark_seen(&mut seen_top, 9)?;
                    parse_spellcheck(s, &mut out.spellcheck)?;
                    seen_sections |= 1 << 5;
                }
                "advanced" => {
                    mark_seen(&mut seen_top, 10)?;
                    parse_advanced(s, &mut out.advanced)?;
                }
                "ui_state" => {
                    mark_seen(&mut seen_top, 11)?;
                    parse_ui_state(s, &mut out.ui_state)?;
                    seen_sections |= 1 << 6;
                }
                _ => return None,
            }
            Some(())
        })?;
        if sc.peek().is_some() {
            return None;
        }
        // Populate default Strings only for omitted sections (never on full settings files).
        if seen_sections != 0b111_1111 {
            if seen_sections & (1 << 0) == 0 {
                "en_US".clone_into(&mut out.general.language);
            }
            if seen_sections & (1 << 1) == 0 {
                "Tahoma".clone_into(&mut out.appearance.grid_font_face);
                "Consolas".clone_into(&mut out.appearance.edit_box_font_face);
            }
            if seen_sections & (1 << 2) == 0 {
                "FFmpegSource".clone_into(&mut out.audio.provider);
            }
            if seen_sections & (1 << 3) == 0 {
                "FFmpegSource".clone_into(&mut out.video.provider);
                "libass".clone_into(&mut out.video.subtitle_provider);
            }
            if seen_sections & (1 << 4) == 0 {
                "?user/autosave".clone_into(&mut out.paths.autosave_dir);
                "?user/autoback".clone_into(&mut out.paths.autobackup_dir);
                "?user/catalog".clone_into(&mut out.paths.styles_catalog_dir);
            }
            if seen_sections & (1 << 5) == 0 {
                "auto".clone_into(&mut out.spellcheck.language);
                "traditional".clone_into(&mut out.spellcheck.tone_style);
            }
            if seen_sections & (1 << 6) == 0 {
                "Start".clone_into(&mut out.ui_state.sort_key);
                "Ass".clone_into(&mut out.ui_state.export_format);
                "CfrToCfr".clone_into(&mut out.ui_state.export_fps_mode);
            }
        }
        Some(out)
    }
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
    #[allow(clippy::too_many_lines)]
    pub fn save_json(&self) -> Result<String, SettingsError> {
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

        let mut out = String::with_capacity(2600);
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
            out.push_str("}\n  }");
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
            clamp_f64(self.ui_state.audio_h_zoom_ms_per_px, 0.25, 200.0, 10.0);
        self.ui_state.audio_v_zoom = clamp_f32(self.ui_state.audio_v_zoom, 0.1, 8.0, 1.4);
        self.ui_state.audio_volume = clamp_f32(self.ui_state.audio_volume, 0.0, 2.0, 1.2);
        self.ui_state.top_height_ratio =
            clamp_f32(self.ui_state.top_height_ratio, 0.15, 0.88, 0.42);
        self.ui_state.video_width_ratio =
            clamp_f32(self.ui_state.video_width_ratio, 0.15, 0.88, 0.50);
        self.ui_state.audio_height_ratio =
            clamp_f32(self.ui_state.audio_height_ratio, 0.15, 0.88, 0.55);
        if !self.ui_state.export_input_fps.is_finite() {
            self.ui_state.export_input_fps = UiStatePrefs::default().export_input_fps;
        }
        if !self.ui_state.export_output_fps.is_finite() {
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

        let saved = loaded.save_json().expect("save");
        assert!(saved.contains("future_plugin"));

        let clamped =
            AppSettings::load_json(r#"{"video":{"index_cache_max_mb":1}}"#).expect("clamp");
        assert_eq!(clamped.video.index_cache_max_mb, 128);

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
