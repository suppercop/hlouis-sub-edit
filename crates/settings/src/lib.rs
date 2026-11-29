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

/// Current JSON schema version for `settings.json`.
pub const CURRENT_SCHEMA_VERSION: u32 = 2;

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
}

impl Default for GeneralPrefs {
    fn default() -> Self {
        Self {
            language: "en_US".to_owned(),
            check_for_updates: true,
            max_recent_files: 16,
            undo_levels: 200,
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
            show_col_layer: false,
            show_col_actor: false,
            show_col_effect: false,
            show_col_margins: false,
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

/// Root settings struct with schema versioning and unknown-field preservation.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default)]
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
    /// Unknown top-level fields from newer/custom versions preserved verbatim on save.
    #[serde(flatten)]
    pub unknown: Map<String, Value>,
}

impl Serialize for AppSettings {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap as _;
        let mut map = serializer.serialize_map(Some(11 + self.unknown.len()))?;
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

impl AppSettings {
    /// Loads settings from JSON, applies schema migrations, and clamps out-of-range values.
    ///
    /// # Errors
    /// Returns [`SettingsError::Json`] if `json` is syntactically invalid.
    pub fn load_json(json: &str) -> Result<Self, SettingsError> {
        let mut settings: Self = serde_json::from_str(json)?;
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

        let mut out = String::with_capacity(2048);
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
        out.push_str("\n  }");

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
            self.schema_version = CURRENT_SCHEMA_VERSION;
        }
    }

    /// Clamps all numeric settings into safe bounds.
    pub fn validate_and_clamp(&mut self) {
        self.general.max_recent_files = self.general.max_recent_files.clamp(1, 64);
        self.general.undo_levels = self.general.undo_levels.clamp(10, 10_000);
        self.appearance.eye_comfort_strength = self.appearance.eye_comfort_strength.min(100);
        self.appearance.eye_comfort_from_min %= 1440;
        self.appearance.eye_comfort_to_min %= 1440;
        self.appearance.grid_font_size = self.appearance.grid_font_size.clamp(6, 72);
        self.appearance.edit_box_font_size = self.appearance.edit_box_font_size.clamp(6, 72);
        self.interface.hide_overrides_mode = self.interface.hide_overrides_mode.min(2);
        self.audio.spectrum_quality = self.audio.spectrum_quality.min(3);
        self.audio.lead_in_ms = self.audio.lead_in_ms.clamp(0, 10_000);
        self.audio.lead_out_ms = self.audio.lead_out_ms.clamp(0, 10_000);
        self.audio.cache_ram_mb = self.audio.cache_ram_mb.clamp(32, 4096);
        self.audio.snap_distance_px = self.audio.snap_distance_px.clamp(1, 64);
        self.video.default_zoom_idx = self.video.default_zoom_idx.min(20);
        self.video.fast_jump_step = self.video.fast_jump_step.clamp(1, 1000);
        self.video.check_script_res = self.video.check_script_res.min(3);
        self.video.index_cache_max_mb = self.video.index_cache_max_mb.clamp(128, 65_536);
        self.timing.default_duration_ms = self.timing.default_duration_ms.clamp(100, 60_000);
        self.timing.adjacent_bias = self.timing.adjacent_bias.clamp(0.0, 1.0);
        self.autosave.interval_seconds = self.autosave.interval_seconds.clamp(5, 3600);
        self.autosave.keep_count = self.autosave.keep_count.clamp(1, 200);
        self.advanced.log_max_entries = self.advanced.log_max_entries.clamp(100, 500_000);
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
        custom.unknown.insert(
            "future_plugin".to_owned(),
            serde_json::json!({"enabled": true, "level": 3}),
        );
        assert_eq!(
            custom.save_json().expect("save custom"),
            serde_json::to_string_pretty(&custom).expect("serde custom"),
        );
    }
}
