//! Importer for Aegisub 3.5.1 `config.json` and `hotkey.json` into a typed settings model.
//!
//! Mirrors Aegisub `libaegisub/common/option.cpp`, `src/libresrc/default_config.json`, and
//! `libaegisub/common/hotkey.cpp`. Uses single-pass streaming `serde` visitors to avoid
//! intermediate `serde_json::Value` trees while tolerating missing, unknown, or differently
//! typed fields without panicking, and collects unmapped hotkey commands for user inspection.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

mod command_id;
mod fast_parse;

pub use command_id::CommandId;
pub(crate) use command_id::map_aegisub_command;

use serde::de::{self, DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::Path;
use thiserror::Error;

/// Errors returned by `aegisub-config`.
#[derive(Debug, Error)]
pub enum ConfigImportError {
    /// Filesystem I/O failure.
    #[error("config I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// Invalid JSON syntax.
    #[error("JSON parse error: {0}")]
    Json(#[from] serde_json::Error),
    /// Valid JSON whose top level is not an object, so nothing could be imported.
    #[error("{file} must contain a JSON object at the top level, found {found}")]
    NotAnObject {
        file: &'static str,
        found: &'static str,
    },
}

/// RGBA color parsed from Aegisub's `rgb(r, g, b)`, `rgba(r, g, b, a)`, `#RRGGBB`, `#RRGGBBAA`,
/// or ASS `&HBBGGRR&` / `&HAABBGGRR&` strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RgbaColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl RgbaColor {
    /// Creates an opaque RGB color.
    #[must_use]
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    /// Parses Aegisub color strings (`rgb(r, g, b)`, `rgba(r, g, b, a)`, `#RRGGBB`, `#RRGGBBAA`,
    /// or ASS `&HBBGGRR&` / `&HAABBGGRR&`).
    #[must_use]
    pub fn parse_aegisub(raw: &str) -> Option<Self> {
        fast_parse::parse_aegisub_color(raw)
    }
}

/// Workspace layout preferences.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutSettings {
    pub language: String,
    pub show_toolbar: bool,
    pub show_video: bool,
    pub show_audio: bool,
    pub edit_box_font_face: String,
    pub edit_box_font_size: u32,
}

impl Default for LayoutSettings {
    fn default() -> Self {
        Self {
            language: "en_US".to_owned(),
            show_toolbar: true,
            show_video: true,
            show_audio: true,
            edit_box_font_face: "Consolas".to_owned(),
            edit_box_font_size: 11,
        }
    }
}

/// Grid column visibility toggles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct GridColumns {
    pub layer: bool,
    pub start: bool,
    pub end: bool,
    pub style: bool,
    pub actor: bool,
    pub effect: bool,
    pub margin_l: bool,
    pub margin_r: bool,
    pub margin_v: bool,
    pub cps: bool,
}

impl Default for GridColumns {
    fn default() -> Self {
        Self {
            layer: true,
            start: true,
            end: true,
            style: true,
            actor: true,
            effect: false,
            margin_l: false,
            margin_r: false,
            margin_v: false,
            cps: true,
        }
    }
}

/// Subtitle grid appearance & override-tag display settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GridSettings {
    pub font_face: String,
    pub font_size: u32,
    pub hide_overrides_mode: i64,
    pub columns: GridColumns,
}

impl Default for GridSettings {
    fn default() -> Self {
        Self {
            font_face: "Tahoma".to_owned(),
            font_size: 9,
            hide_overrides_mode: 1,
            columns: GridColumns::default(),
        }
    }
}

/// Subtitle grid color palette imported from `Colour/Subtitle Grid`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GridColors {
    pub background: RgbaColor,
    pub selection: RgbaColor,
    pub comment: RgbaColor,
    pub selected_comment: RgbaColor,
    pub inframe: RgbaColor,
    pub standard_text: RgbaColor,
    pub collision_text: RgbaColor,
    pub header: RgbaColor,
    pub active_border: RgbaColor,
}

impl Default for GridColors {
    fn default() -> Self {
        Self {
            background: RgbaColor::rgb(255, 255, 255),
            selection: RgbaColor::rgb(206, 255, 231),
            comment: RgbaColor::rgb(216, 222, 245),
            selected_comment: RgbaColor::rgb(211, 238, 238),
            inframe: RgbaColor::rgb(255, 253, 234),
            standard_text: RgbaColor::rgb(0, 0, 0),
            collision_text: RgbaColor::rgb(255, 0, 0),
            header: RgbaColor::rgb(165, 207, 231),
            active_border: RgbaColor::rgb(45, 207, 42),
        }
    }
}

/// Video & subtitle renderer defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoSettings {
    pub provider: String,
    pub subtitle_provider: String,
    pub default_zoom: i64,
    pub fast_jump_step: i64,
    pub check_script_res: i64,
}

impl Default for VideoSettings {
    fn default() -> Self {
        Self {
            provider: "FFmpegSource".to_owned(),
            subtitle_provider: "libass".to_owned(),
            default_zoom: 7,
            fast_jump_step: 10,
            check_script_res: 2,
        }
    }
}

/// Audio display & timing defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct AudioSettings {
    pub provider: String,
    pub spectrum: bool,
    pub spectrum_quality: i64,
    pub spectrum_cutoff: i64,
    pub medusa_hotkeys: bool,
    pub auto_focus: bool,
    pub auto_commit: bool,
    pub lead_in_ms: i64,
    pub lead_out_ms: i64,
}

impl Default for AudioSettings {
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
        }
    }
}

/// Timing & post-processor defaults.
#[derive(Debug, Clone, Copy, PartialEq)]
#[allow(clippy::struct_excessive_bools)]
pub struct TimingSettings {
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

impl Default for TimingSettings {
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

/// Autosave & autobackup defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutosaveSettings {
    pub enabled: bool,
    pub interval_seconds: u64,
    pub on_every_change: bool,
    pub backup_enabled: bool,
    /// Aegisub `App/Auto/Load Linked Files` (`0` = Never, `1` = Ask [default], `2` = Always).
    pub load_linked_files: i64,
    pub autosave_dir: String,
    pub autobackup_dir: String,
}

impl Default for AutosaveSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_seconds: 60,
            on_every_change: false,
            backup_enabled: true,
            load_linked_files: 1,
            autosave_dir: "?user/autosave".to_owned(),
            autobackup_dir: "?user/autoback".to_owned(),
        }
    }
}

/// Key combination from `hotkey.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyCombo {
    pub modifiers: Vec<String>,
    pub key: String,
}

/// A mapped hotkey entry within an Aegisub context (`"Default"`, `"Subtitle Grid"`, etc.).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MappedHotkey {
    pub command: CommandId,
    pub aegisub_name: String,
    pub combos: Vec<KeyCombo>,
}

/// An unrecognized or custom hotkey command preserved for reporting to the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnmappedHotkey {
    pub context: String,
    pub aegisub_name: String,
    pub combos: Vec<KeyCombo>,
}

/// Imported hotkey map grouped by context name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HotkeySettings {
    pub by_context: BTreeMap<String, Vec<MappedHotkey>>,
    pub unmapped: Vec<UnmappedHotkey>,
}

/// Complete typed settings imported from Aegisub 3.5.1 `config.json` + `hotkey.json`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ImportedSettings {
    pub layout: LayoutSettings,
    pub grid: GridSettings,
    pub colors: GridColors,
    pub video: VideoSettings,
    pub audio: AudioSettings,
    pub timing: TimingSettings,
    pub autosave: AutosaveSettings,
    pub hotkeys: HotkeySettings,
    /// Top-level keys present in `config.json` that were not recognized (informational).
    pub unknown_top_level_keys: Vec<String>,
}

/// Imports both Aegisub `config.json` and `hotkey.json` from JSON strings.
///
/// # Errors
/// Returns [`ConfigImportError::Json`] if either string is not valid JSON.
pub fn import_aegisub_json(
    config_json: &str,
    hotkey_json: &str,
) -> Result<ImportedSettings, ConfigImportError> {
    let mut settings = import_config_json(config_json)?;
    settings.hotkeys = import_hotkey_json(hotkey_json)?;
    Ok(settings)
}

/// Imports both `config.json` and `hotkey.json` from paths on disk.
///
/// # Errors
/// Returns [`ConfigImportError`] on I/O or JSON parse failure.
pub fn import_aegisub_files(
    config_path: &Path,
    hotkey_path: &Path,
) -> Result<ImportedSettings, ConfigImportError> {
    let cfg_text = fs::read_to_string(config_path)?;
    let hk_text = fs::read_to_string(hotkey_path)?;
    import_aegisub_json(&cfg_text, &hk_text)
}

/// Imports only `config.json` into [`ImportedSettings`] (hotkeys left empty).
///
/// # Errors
/// Returns [`ConfigImportError::Json`] if `config_json` is invalid JSON and
/// [`ConfigImportError::NotAnObject`] if its top level is not an object.
pub fn import_config_json(config_json: &str) -> Result<ImportedSettings, ConfigImportError> {
    let clean = config_json.strip_prefix('\u{FEFF}').unwrap_or(config_json);
    if let Some(parsed) = fast_parse::try_parse_config(clean) {
        return Ok(parsed);
    }
    import_config_json_serde(clean)
}

fn import_config_json_serde(config_json: &str) -> Result<ImportedSettings, ConfigImportError> {
    let mut de = serde_json::Deserializer::from_str(config_json);
    let mut out = ImportedSettings::default();
    let result = RootConfigSeed(&mut out).deserialize(&mut de)?;
    de.end()?;
    match result {
        RootResult::Object => Ok(out),
        RootResult::NotAnObject(found) => Err(ConfigImportError::NotAnObject {
            file: "config.json",
            found,
        }),
    }
}

/// Imports `hotkey.json` into [`HotkeySettings`], mapping known Aegisub commands to [`CommandId`]
/// and recording unknown/custom commands in `unmapped`.
///
/// # Errors
/// Returns [`ConfigImportError::Json`] if `hotkey_json` is invalid JSON and
/// [`ConfigImportError::NotAnObject`] if its top level is not an object.
pub fn import_hotkey_json(hotkey_json: &str) -> Result<HotkeySettings, ConfigImportError> {
    let clean = hotkey_json.strip_prefix('\u{FEFF}').unwrap_or(hotkey_json);
    if let Some(parsed) = fast_parse::try_parse_hotkey(clean) {
        return Ok(parsed);
    }
    import_hotkey_json_serde(clean)
}

fn import_hotkey_json_serde(hotkey_json: &str) -> Result<HotkeySettings, ConfigImportError> {
    let mut de = serde_json::Deserializer::from_str(hotkey_json);
    let mut out = HotkeySettings::default();
    let result = RootHotkeySeed(&mut out).deserialize(&mut de)?;
    de.end()?;
    match result {
        RootResult::Object => Ok(out),
        RootResult::NotAnObject(found) => Err(ConfigImportError::NotAnObject {
            file: "hotkey.json",
            found,
        }),
    }
}

// ---------------------------------------------------------------------------
// Zero-Value streaming serde visitors
// ---------------------------------------------------------------------------

enum RootResult {
    Object,
    NotAnObject(&'static str),
}

/// Reads any JSON value, returning `Some(T)` if the JSON type matches and silently skipping
/// mismatched types (arrays, objects, null, etc.) without erroring.
struct TolerantStr;
impl<'de> DeserializeSeed<'de> for TolerantStr {
    type Value = Option<Cow<'de, str>>;
    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Option<Cow<'de, str>>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_borrowed_str<E: de::Error>(self, v: &'de str) -> Result<Self::Value, E> {
                Ok(Some(Cow::Borrowed(v)))
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(Some(Cow::Owned(v.to_owned())))
            }
            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(Some(Cow::Owned(v)))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(None)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(None)
            }
        }
        d.deserialize_any(V)
    }
}

struct TolerantBool;
impl<'de> DeserializeSeed<'de> for TolerantBool {
    type Value = Option<bool>;
    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Option<bool>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_bool<E: de::Error>(self, v: bool) -> Result<Self::Value, E> {
                Ok(Some(v))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(None)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(None)
            }
        }
        d.deserialize_any(V)
    }
}

struct TolerantI64;
impl<'de> DeserializeSeed<'de> for TolerantI64 {
    type Value = Option<i64>;
    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Option<i64>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(Some(v))
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(i64::try_from(v).ok())
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(None)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(None)
            }
        }
        d.deserialize_any(V)
    }
}

struct TolerantU64;
impl<'de> DeserializeSeed<'de> for TolerantU64 {
    type Value = Option<u64>;
    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Option<u64>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(Some(v))
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(u64::try_from(v).ok())
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(None)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(None)
            }
        }
        d.deserialize_any(V)
    }
}

struct TolerantF64;
impl<'de> DeserializeSeed<'de> for TolerantF64 {
    type Value = Option<f64>;
    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Option<f64>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
                Ok(Some(v))
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(Some(v as f64))
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(Some(v as f64))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(None)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(None)
            }
        }
        d.deserialize_any(V)
    }
}

/// Macro defining a zero-allocation tolerant object seed that dispatches keys to arms.
macro_rules! tolerant_object_seed {
    ($name:ident, $state_ty:ty, |$state:ident, $key:ident, $map:ident| { $($arms:tt)* }) => {
        struct $name<'a>(&'a mut $state_ty);
        impl<'de> DeserializeSeed<'de> for $name<'_> {
            type Value = ();
            fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
                struct V<'a>(&'a mut $state_ty);
                impl<'de> Visitor<'de> for V<'_> {
                    type Value = ();
                    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                        f.write_str("a JSON object")
                    }
                    fn visit_map<A: MapAccess<'de>>(self, mut $map: A) -> Result<(), A::Error> {
                        let $state = self.0;
                        while let Some(key) = $map.next_key::<Cow<'de, str>>()? {
                            let $key: &str = &key;
                            match $key {
                                $($arms)*
                                _ => {
                                    let _ = $map.next_value::<IgnoredAny>()?;
                                }
                            }
                        }
                        Ok(())
                    }
                    fn visit_bool<E: de::Error>(self, _: bool) -> Result<(), E> { Ok(()) }
                    fn visit_i64<E: de::Error>(self, _: i64) -> Result<(), E> { Ok(()) }
                    fn visit_u64<E: de::Error>(self, _: u64) -> Result<(), E> { Ok(()) }
                    fn visit_f64<E: de::Error>(self, _: f64) -> Result<(), E> { Ok(()) }
                    fn visit_str<E: de::Error>(self, _: &str) -> Result<(), E> { Ok(()) }
                    fn visit_unit<E: de::Error>(self) -> Result<(), E> { Ok(()) }
                    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
                        while seq.next_element::<IgnoredAny>()?.is_some() {}
                        Ok(())
                    }
                }
                d.deserialize_any(V(self.0))
            }
        }
    };
}

fn assign_cow(target: &mut String, val: Cow<'_, str>) {
    match val {
        Cow::Borrowed(s) => s.clone_into(target),
        Cow::Owned(s) => *target = s,
    }
}

tolerant_object_seed!(AppAutoSeed, AutosaveSettings, |st, key, map| {
    "Save" => if let Some(v) = map.next_value_seed(TolerantBool)? { st.enabled = v; },
    "Save Every Seconds" => if let Some(v) = map.next_value_seed(TolerantU64)? { st.interval_seconds = v; },
    "Save on Every Change" => if let Some(v) = map.next_value_seed(TolerantBool)? { st.on_every_change = v; },
    "Backup" => if let Some(v) = map.next_value_seed(TolerantBool)? { st.backup_enabled = v; },
    "Load Linked Files" => if let Some(v) = map.next_value_seed(TolerantI64)? { st.load_linked_files = v; },
});

tolerant_object_seed!(AppSeed, ImportedSettings, |st, key, map| {
    "Language" => if let Some(v) = map.next_value_seed(TolerantStr)? { assign_cow(&mut st.layout.language, v); },
    "Show Toolbar" => if let Some(v) = map.next_value_seed(TolerantBool)? { st.layout.show_toolbar = v; },
    "Show Video" => if let Some(v) = map.next_value_seed(TolerantBool)? { st.layout.show_video = v; },
    "Show Audio" => if let Some(v) = map.next_value_seed(TolerantBool)? { st.layout.show_audio = v; },
    "Auto" => { map.next_value_seed(AppAutoSeed(&mut st.autosave))?; },
});

tolerant_object_seed!(PathAutoSeed, AutosaveSettings, |st, key, map| {
    "Save" => if let Some(v) = map.next_value_seed(TolerantStr)? { assign_cow(&mut st.autosave_dir, v); },
    "Backup" => if let Some(v) = map.next_value_seed(TolerantStr)? { assign_cow(&mut st.autobackup_dir, v); },
});

tolerant_object_seed!(PathSeed, AutosaveSettings, |st, key, map| {
    "Auto" => { map.next_value_seed(PathAutoSeed(st))?; },
});

tolerant_object_seed!(EditBoxSeed, LayoutSettings, |st, key, map| {
    "Font Face" => if let Some(v) = map.next_value_seed(TolerantStr)? { assign_cow(&mut st.edit_box_font_face, v); },
    "Font Size" => if let Some(v) = map.next_value_seed(TolerantU64)? && let Ok(v32) = u32::try_from(v) { st.edit_box_font_size = v32; },
});

tolerant_object_seed!(GridColumnSeed, GridColumns, |st, key, map| {
    "Layer" => if let Some(v) = map.next_value_seed(TolerantBool)? { st.layer = v; },
    "Start" => if let Some(v) = map.next_value_seed(TolerantBool)? { st.start = v; },
    "End" => if let Some(v) = map.next_value_seed(TolerantBool)? { st.end = v; },
    "Style" => if let Some(v) = map.next_value_seed(TolerantBool)? { st.style = v; },
    "Actor" => if let Some(v) = map.next_value_seed(TolerantBool)? { st.actor = v; },
    "Effect" => if let Some(v) = map.next_value_seed(TolerantBool)? { st.effect = v; },
    "MarginL" => if let Some(v) = map.next_value_seed(TolerantBool)? { st.margin_l = v; },
    "MarginR" => if let Some(v) = map.next_value_seed(TolerantBool)? { st.margin_r = v; },
    "MarginV" => if let Some(v) = map.next_value_seed(TolerantBool)? { st.margin_v = v; },
    "CPS" => if let Some(v) = map.next_value_seed(TolerantBool)? { st.cps = v; },
});

tolerant_object_seed!(GridSeed, GridSettings, |st, key, map| {
    "Font Face" => if let Some(v) = map.next_value_seed(TolerantStr)? { assign_cow(&mut st.font_face, v); },
    "Font Size" => if let Some(v) = map.next_value_seed(TolerantU64)? && let Ok(v32) = u32::try_from(v) { st.font_size = v32; },
    "Hide Overrides" => if let Some(v) = map.next_value_seed(TolerantI64)? { st.hide_overrides_mode = v; },
    "Column" => { map.next_value_seed(GridColumnSeed(&mut st.columns))?; },
});

tolerant_object_seed!(SubtitleSeed, ImportedSettings, |st, key, map| {
    "Edit Box" => { map.next_value_seed(EditBoxSeed(&mut st.layout))?; },
    "Grid" => { map.next_value_seed(GridSeed(&mut st.grid))?; },
    "Provider" => if let Some(v) = map.next_value_seed(TolerantStr)? { assign_cow(&mut st.video.subtitle_provider, v); },
});

tolerant_object_seed!(GridColorBgSeed, GridColors, |st, key, map| {
    "Background" => if let Some(v) = map.next_value_seed(TolerantStr)? && let Some(c) = RgbaColor::parse_aegisub(&v) { st.background = c; },
    "Selection" => if let Some(v) = map.next_value_seed(TolerantStr)? && let Some(c) = RgbaColor::parse_aegisub(&v) { st.selection = c; },
    "Comment" => if let Some(v) = map.next_value_seed(TolerantStr)? && let Some(c) = RgbaColor::parse_aegisub(&v) { st.comment = c; },
    "Selected Comment" => if let Some(v) = map.next_value_seed(TolerantStr)? && let Some(c) = RgbaColor::parse_aegisub(&v) { st.selected_comment = c; },
    "Inframe" => if let Some(v) = map.next_value_seed(TolerantStr)? && let Some(c) = RgbaColor::parse_aegisub(&v) { st.inframe = c; },
});

tolerant_object_seed!(GridColorSeed, GridColors, |st, key, map| {
    "Background" => { map.next_value_seed(GridColorBgSeed(st))?; },
    "Standard" => if let Some(v) = map.next_value_seed(TolerantStr)? && let Some(c) = RgbaColor::parse_aegisub(&v) { st.standard_text = c; },
    "Collision" => if let Some(v) = map.next_value_seed(TolerantStr)? && let Some(c) = RgbaColor::parse_aegisub(&v) { st.collision_text = c; },
    "Header" => if let Some(v) = map.next_value_seed(TolerantStr)? && let Some(c) = RgbaColor::parse_aegisub(&v) { st.header = c; },
    "Active Border" => if let Some(v) = map.next_value_seed(TolerantStr)? && let Some(c) = RgbaColor::parse_aegisub(&v) { st.active_border = c; },
});

tolerant_object_seed!(ColourSeed, GridColors, |st, key, map| {
    "Subtitle Grid" => { map.next_value_seed(GridColorSeed(st))?; },
});

tolerant_object_seed!(VideoSliderSeed, VideoSettings, |st, key, map| {
    "Fast Jump Step" => if let Some(v) = map.next_value_seed(TolerantI64)? { st.fast_jump_step = v; },
});

tolerant_object_seed!(VideoSeed, VideoSettings, |st, key, map| {
    "Provider" => if let Some(v) = map.next_value_seed(TolerantStr)? { assign_cow(&mut st.provider, v); },
    "Default Zoom" => if let Some(v) = map.next_value_seed(TolerantI64)? { st.default_zoom = v; },
    "Check Script Res" => if let Some(v) = map.next_value_seed(TolerantI64)? { st.check_script_res = v; },
    "Slider" => { map.next_value_seed(VideoSliderSeed(st))?; },
});

tolerant_object_seed!(AudioAutoSeed, AudioSettings, |st, key, map| {
    "Focus" => if let Some(v) = map.next_value_seed(TolerantBool)? { st.auto_focus = v; },
    "Commit" => if let Some(v) = map.next_value_seed(TolerantBool)? { st.auto_commit = v; },
});

tolerant_object_seed!(AudioLeadSeed, AudioSettings, |st, key, map| {
    "IN" => if let Some(v) = map.next_value_seed(TolerantI64)? { st.lead_in_ms = v; },
    "OUT" => if let Some(v) = map.next_value_seed(TolerantI64)? { st.lead_out_ms = v; },
});

tolerant_object_seed!(AudioSeed, AudioSettings, |st, key, map| {
    "Provider" => if let Some(v) = map.next_value_seed(TolerantStr)? { assign_cow(&mut st.provider, v); },
    "Spectrum" => if let Some(v) = map.next_value_seed(TolerantBool)? { st.spectrum = v; },
    "Spectrum Quality" => if let Some(v) = map.next_value_seed(TolerantI64)? { st.spectrum_quality = v; },
    "Spectrum Cutoff" => if let Some(v) = map.next_value_seed(TolerantI64)? { st.spectrum_cutoff = v; },
    "Medusa Timing Hotkeys" => if let Some(v) = map.next_value_seed(TolerantBool)? { st.medusa_hotkeys = v; },
    "Auto" => { map.next_value_seed(AudioAutoSeed(st))?; },
    "Lead" => { map.next_value_seed(AudioLeadSeed(st))?; },
});

tolerant_object_seed!(TimingSeed, TimingSettings, |st, key, map| {
    "Default Duration" => if let Some(v) = map.next_value_seed(TolerantI64)? { st.default_duration_ms = v; },
});

tolerant_object_seed!(TppEnableLeadSeed, TimingSettings, |st, key, map| {
    "IN" => if let Some(v) = map.next_value_seed(TolerantBool)? { st.enable_lead_in = v; },
    "OUT" => if let Some(v) = map.next_value_seed(TolerantBool)? { st.enable_lead_out = v; },
});

tolerant_object_seed!(TppEnableSeed, TimingSettings, |st, key, map| {
    "Lead" => { map.next_value_seed(TppEnableLeadSeed(st))?; },
    "Adjacent" => if let Some(v) = map.next_value_seed(TolerantBool)? { st.enable_adjacent = v; },
    "Keyframe" => if let Some(v) = map.next_value_seed(TolerantBool)? { st.enable_keyframe = v; },
});

tolerant_object_seed!(TppThresholdSeed, TimingSettings, |st, key, map| {
    "Adjacent" => if let Some(v) = map.next_value_seed(TolerantI64)? { st.adjacent_threshold_ms = v; },
    "Key Start Before" => if let Some(v) = map.next_value_seed(TolerantI64)? { st.key_start_before = v; },
    "Key Start After" => if let Some(v) = map.next_value_seed(TolerantI64)? { st.key_start_after = v; },
    "Key End Before" => if let Some(v) = map.next_value_seed(TolerantI64)? { st.key_end_before = v; },
    "Key End After" => if let Some(v) = map.next_value_seed(TolerantI64)? { st.key_end_after = v; },
});

tolerant_object_seed!(TppSeed, TimingSettings, |st, key, map| {
    "Enable" => { map.next_value_seed(TppEnableSeed(st))?; },
    "Threshold" => { map.next_value_seed(TppThresholdSeed(st))?; },
    "Adjacent Bias" => if let Some(v) = map.next_value_seed(TolerantF64)? { st.adjacent_bias = v; },
});

tolerant_object_seed!(ToolSeed, TimingSettings, |st, key, map| {
    "Timing Post Processor" => { map.next_value_seed(TppSeed(st))?; },
});

struct RootConfigSeed<'a>(&'a mut ImportedSettings);

impl<'de> DeserializeSeed<'de> for RootConfigSeed<'_> {
    type Value = RootResult;
    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<RootResult, D::Error> {
        struct V<'a>(&'a mut ImportedSettings);
        impl<'de> Visitor<'de> for V<'_> {
            type Value = RootResult;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<RootResult, A::Error> {
                let st = self.0;
                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    match key.as_ref() {
                        "App" => map.next_value_seed(AppSeed(st))?,
                        "Audio" => map.next_value_seed(AudioSeed(&mut st.audio))?,
                        "Colour" => map.next_value_seed(ColourSeed(&mut st.colors))?,
                        "Path" => map.next_value_seed(PathSeed(&mut st.autosave))?,
                        "Subtitle" => map.next_value_seed(SubtitleSeed(st))?,
                        "Timing" => map.next_value_seed(TimingSeed(&mut st.timing))?,
                        "Tool" => map.next_value_seed(ToolSeed(&mut st.timing))?,
                        "Video" => map.next_value_seed(VideoSeed(&mut st.video))?,
                        _ => {
                            st.unknown_top_level_keys.push(key.into_owned());
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(RootResult::Object)
            }
            fn visit_unit<E: de::Error>(self) -> Result<RootResult, E> {
                Ok(RootResult::NotAnObject("null"))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<RootResult, E> {
                Ok(RootResult::NotAnObject("a boolean"))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<RootResult, E> {
                Ok(RootResult::NotAnObject("a number"))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<RootResult, E> {
                Ok(RootResult::NotAnObject("a number"))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<RootResult, E> {
                Ok(RootResult::NotAnObject("a number"))
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<RootResult, E> {
                Ok(RootResult::NotAnObject("a string"))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<RootResult, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(RootResult::NotAnObject("an array"))
            }
        }
        d.deserialize_any(V(self.0))
    }
}

// ---------------------------------------------------------------------------
// Hotkey streaming visitors
// ---------------------------------------------------------------------------

struct ModifiersSeed;
impl<'de> DeserializeSeed<'de> for ModifiersSeed {
    type Value = Vec<String>;
    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<Vec<String>, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Vec<String>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a modifier array")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<String>, A::Error> {
                let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0));
                while let Some(item) = seq.next_element_seed(TolerantStr)? {
                    if let Some(s) = item {
                        out.push(s.into_owned());
                    }
                }
                Ok(out)
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Vec<String>, E> {
                Ok(Vec::new())
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Vec<String>, E> {
                Ok(Vec::new())
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Vec<String>, E> {
                Ok(Vec::new())
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Vec<String>, E> {
                Ok(Vec::new())
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Vec<String>, E> {
                Ok(Vec::new())
            }
            fn visit_unit<E: de::Error>(self) -> Result<Vec<String>, E> {
                Ok(Vec::new())
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Vec<String>, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(Vec::new())
            }
        }
        d.deserialize_any(V)
    }
}

struct SingleComboSeed;
impl<'de> DeserializeSeed<'de> for SingleComboSeed {
    type Value = Option<KeyCombo>;
    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<Option<KeyCombo>, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Option<KeyCombo>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a hotkey binding object")
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Option<KeyCombo>, A::Error> {
                let mut key: Option<String> = None;
                let mut modifiers: Vec<String> = Vec::new();
                while let Some(k) = map.next_key::<Cow<'de, str>>()? {
                    match k.as_ref() {
                        "key" => {
                            if let Some(s) = map.next_value_seed(TolerantStr)?
                                && !s.trim().is_empty()
                            {
                                key = Some(s.into_owned());
                            }
                        }
                        "modifiers" => {
                            modifiers = map.next_value_seed(ModifiersSeed)?;
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(key.map(|k| KeyCombo { modifiers, key: k }))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Option<KeyCombo>, E> {
                Ok(None)
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Option<KeyCombo>, E> {
                Ok(None)
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Option<KeyCombo>, E> {
                Ok(None)
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Option<KeyCombo>, E> {
                Ok(None)
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Option<KeyCombo>, E> {
                Ok(None)
            }
            fn visit_unit<E: de::Error>(self) -> Result<Option<KeyCombo>, E> {
                Ok(None)
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Option<KeyCombo>, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(None)
            }
        }
        d.deserialize_any(V)
    }
}

struct CombosSeed;
impl<'de> DeserializeSeed<'de> for CombosSeed {
    type Value = Vec<KeyCombo>;
    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<Vec<KeyCombo>, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Vec<KeyCombo>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an array of hotkey bindings")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<KeyCombo>, A::Error> {
                let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(1));
                while let Some(item) = seq.next_element_seed(SingleComboSeed)? {
                    if let Some(combo) = item {
                        out.push(combo);
                    }
                }
                Ok(out)
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Vec<KeyCombo>, E> {
                Ok(Vec::new())
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Vec<KeyCombo>, E> {
                Ok(Vec::new())
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Vec<KeyCombo>, E> {
                Ok(Vec::new())
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Vec<KeyCombo>, E> {
                Ok(Vec::new())
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Vec<KeyCombo>, E> {
                Ok(Vec::new())
            }
            fn visit_unit<E: de::Error>(self) -> Result<Vec<KeyCombo>, E> {
                Ok(Vec::new())
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Vec<KeyCombo>, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(Vec::new())
            }
        }
        d.deserialize_any(V)
    }
}

struct HotkeyContextSeed<'a> {
    ctx_name: &'a str,
    mapped: &'a mut Vec<MappedHotkey>,
    unmapped: &'a mut Vec<UnmappedHotkey>,
}

impl<'de> DeserializeSeed<'de> for HotkeyContextSeed<'_> {
    type Value = ();
    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        struct V<'a> {
            ctx_name: &'a str,
            mapped: &'a mut Vec<MappedHotkey>,
            unmapped: &'a mut Vec<UnmappedHotkey>,
        }
        impl<'de> Visitor<'de> for V<'_> {
            type Value = ();
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a hotkey context object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
                while let Some(cmd_name) = map.next_key::<Cow<'de, str>>()? {
                    let combos = map.next_value_seed(CombosSeed)?;
                    if let Some(command) = map_aegisub_command(&cmd_name) {
                        self.mapped.push(MappedHotkey {
                            command,
                            aegisub_name: cmd_name.into_owned(),
                            combos,
                        });
                    } else {
                        self.unmapped.push(UnmappedHotkey {
                            context: self.ctx_name.to_owned(),
                            aegisub_name: cmd_name.into_owned(),
                            combos,
                        });
                    }
                }
                Ok(())
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<(), E> {
                Ok(())
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<(), E> {
                Ok(())
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<(), E> {
                Ok(())
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<(), E> {
                Ok(())
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<(), E> {
                Ok(())
            }
            fn visit_unit<E: de::Error>(self) -> Result<(), E> {
                Ok(())
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(())
            }
        }
        d.deserialize_any(V {
            ctx_name: self.ctx_name,
            mapped: self.mapped,
            unmapped: self.unmapped,
        })
    }
}

struct RootHotkeySeed<'a>(&'a mut HotkeySettings);

impl<'de> DeserializeSeed<'de> for RootHotkeySeed<'_> {
    type Value = RootResult;
    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<RootResult, D::Error> {
        struct V<'a>(&'a mut HotkeySettings);
        impl<'de> Visitor<'de> for V<'_> {
            type Value = RootResult;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<RootResult, A::Error> {
                let out = self.0;
                while let Some(ctx_name) = map.next_key::<Cow<'de, str>>()? {
                    let mut mapped_list = Vec::new();
                    map.next_value_seed(HotkeyContextSeed {
                        ctx_name: &ctx_name,
                        mapped: &mut mapped_list,
                        unmapped: &mut out.unmapped,
                    })?;
                    if !mapped_list.is_empty() {
                        out.by_context.insert(ctx_name.into_owned(), mapped_list);
                    }
                }
                Ok(RootResult::Object)
            }
            fn visit_unit<E: de::Error>(self) -> Result<RootResult, E> {
                Ok(RootResult::NotAnObject("null"))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<RootResult, E> {
                Ok(RootResult::NotAnObject("a boolean"))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<RootResult, E> {
                Ok(RootResult::NotAnObject("a number"))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<RootResult, E> {
                Ok(RootResult::NotAnObject("a number"))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<RootResult, E> {
                Ok(RootResult::NotAnObject("a number"))
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<RootResult, E> {
                Ok(RootResult::NotAnObject("a string"))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<RootResult, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(RootResult::NotAnObject("an array"))
            }
        }
        d.deserialize_any(V(self.0))
    }
}

/// Summary report produced when importing an Aegisub 3.5.1 config + hotkey directory.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AegisubImportReport {
    pub config_loaded: bool,
    pub hotkeys_loaded: bool,
    pub mapped_hotkeys: usize,
    pub unmapped_hotkeys: Vec<UnmappedHotkey>,
    pub unmapped_keys: Vec<String>,
}

/// Detects the user's existing Aegisub config directory (`%APPDATA%\Aegisub` on Windows,
/// `~/.aegisub` / `$XDG_CONFIG_HOME/aegisub` on Unix, or `~/Library/Application Support/Aegisub`
/// on macOS) if `config.json` or `hotkey.json` exists.
#[must_use]
pub fn detect_aegisub_config_dir() -> Option<std::path::PathBuf> {
    let mut candidates = Vec::new();
    if let Some(appdata) = std::env::var_os("APPDATA") {
        candidates.push(std::path::PathBuf::from(appdata).join("Aegisub"));
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        candidates.push(std::path::PathBuf::from(xdg).join("aegisub"));
    }
    if let Some(home) = std::env::var_os("HOME") {
        let home_path = std::path::PathBuf::from(home);
        candidates.push(home_path.join(".aegisub"));
        candidates.push(
            home_path
                .join("Library")
                .join("Application Support")
                .join("Aegisub"),
        );
    }
    candidates
        .into_iter()
        .find(|d| d.join("config.json").is_file() || d.join("hotkey.json").is_file())
}

/// Imports `config.json` and optional `hotkey.json` from `dir`, returning both the typed
/// [`ImportedSettings`] and an [`AegisubImportReport`] listing any unmapped hotkeys or keys.
///
/// # Errors
/// Returns [`ConfigImportError`] if reading or parsing `config.json` or `hotkey.json` fails.
pub fn import_aegisub_dir(
    dir: &Path,
) -> Result<(ImportedSettings, AegisubImportReport), ConfigImportError> {
    let cfg_path = dir.join("config.json");
    let hk_path = dir.join("hotkey.json");
    let mut report = AegisubImportReport::default();

    let mut imported = if cfg_path.is_file() {
        let raw = fs::read_to_string(&cfg_path)?;
        report.config_loaded = true;
        let parsed = import_config_json(&raw)?;
        report
            .unmapped_keys
            .clone_from(&parsed.unknown_top_level_keys);
        parsed
    } else {
        ImportedSettings::default()
    };

    if hk_path.is_file() {
        let raw_hk = fs::read_to_string(&hk_path)?;
        let hk = import_hotkey_json(&raw_hk)?;
        report.hotkeys_loaded = true;
        report.mapped_hotkeys = hk.by_context.values().map(Vec::len).sum();
        report.unmapped_hotkeys.clone_from(&hk.unmapped);
        imported.hotkeys = hk;
    }

    Ok((imported, report))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG_FIXTURE: &str = include_str!("../tests/fixtures/config.json");
    const HOTKEY_FIXTURE: &str = include_str!("../tests/fixtures/hotkey.json");

    #[test]
    fn imports_aegisub_config_and_hotkeys_tolerating_unknown_fields() {
        let imported = import_aegisub_json(CONFIG_FIXTURE, HOTKEY_FIXTURE).expect("import");

        assert_eq!(imported.layout.edit_box_font_face, "Consolas");
        assert_eq!(imported.grid.font_face, "Tahoma");
        assert_eq!(imported.grid.font_size, 9);
        assert!(imported.grid.columns.cps);
        assert!(!imported.grid.columns.effect);
        assert_eq!(imported.colors.selection, RgbaColor::rgb(206, 255, 231));
        assert_eq!(imported.colors.collision_text, RgbaColor::rgb(255, 0, 0));
        assert_eq!(imported.audio.lead_in_ms, 200);
        assert_eq!(imported.timing.default_duration_ms, 2000);
        assert_eq!(imported.autosave.interval_seconds, 60);
        assert_eq!(
            imported.unknown_top_level_keys,
            vec!["UnknownCustomSection"]
        );

        // Mapped hotkeys
        let grid_hks = imported
            .hotkeys
            .by_context
            .get("Subtitle Grid")
            .expect("grid context");
        assert!(
            grid_hks
                .iter()
                .any(|h| h.command == CommandId::EditLineDuplicate && h.combos[0].key == "D")
        );

        // Unmapped custom automation macro preserved in unmapped list
        assert_eq!(imported.hotkeys.unmapped.len(), 1);
        assert_eq!(
            imported.hotkeys.unmapped[0].aegisub_name,
            "automation/lua/custom_macro_xyz"
        );
    }

    #[test]
    fn handles_empty_or_partial_json_gracefully() {
        let imported = import_aegisub_json("{}", "{}").expect("empty");
        assert_eq!(imported.autosave.interval_seconds, 60);
        assert!(imported.hotkeys.by_context.is_empty());
        assert_eq!(imported.hotkeys.unmapped.len(), 0);
    }

    #[test]
    fn non_object_json_is_an_error_not_empty_settings() {
        assert!(matches!(
            import_config_json("[]"),
            Err(ConfigImportError::NotAnObject {
                file: "config.json",
                ..
            })
        ));
        let err = import_hotkey_json("42").unwrap_err();
        assert!(err.to_string().contains("hotkey.json"));
    }

    #[test]
    fn rgba_color_parse_rejects_utf8_panic_and_trailing_components() {
        // Regression: 6-byte non-ASCII UTF-8 string after `#` must return None, never panic.
        assert_eq!(RgbaColor::parse_aegisub("#€€"), None);
        assert_eq!(RgbaColor::parse_aegisub("#ééé"), None);
        // Trailing components rejected.
        assert_eq!(RgbaColor::parse_aegisub("rgb(1, 2, 3, 4)"), None);
        assert_eq!(RgbaColor::parse_aegisub("rgba(1, 2, 3, 255, 99)"), None);
        // Valid 8-digit hex and ASS BGR/ABGR forms.
        assert_eq!(
            RgbaColor::parse_aegisub("#11223380"),
            Some(RgbaColor {
                r: 0x11,
                g: 0x22,
                b: 0x33,
                a: 0x80
            })
        );
        assert_eq!(
            RgbaColor::parse_aegisub("&H00332211&"),
            Some(RgbaColor {
                r: 0x11,
                g: 0x22,
                b: 0x33,
                a: 0xFF
            })
        );
        // Fractional alpha and byte alpha in rgba().
        assert_eq!(
            RgbaColor::parse_aegisub("rgba(216, 222, 245, 0.85)"),
            Some(RgbaColor {
                r: 216,
                g: 222,
                b: 245,
                a: 217
            })
        );
        assert_eq!(
            RgbaColor::parse_aegisub("rgba(10, 20, 30, 128)"),
            Some(RgbaColor {
                r: 10,
                g: 20,
                b: 30,
                a: 128
            })
        );
    }

    #[test]
    fn fast_parse_matches_serde_and_handles_utf8_bom() {
        // Fixture equivalence (fast path must hit and match serde_json identically).
        let fast_cfg = fast_parse::try_parse_config(CONFIG_FIXTURE).expect("fast config hit");
        let serde_cfg = import_config_json_serde(CONFIG_FIXTURE).expect("serde config");
        assert_eq!(fast_cfg, serde_cfg);

        let fast_hk = fast_parse::try_parse_hotkey(HOTKEY_FIXTURE).expect("fast hotkey hit");
        let serde_hk = import_hotkey_json_serde(HOTKEY_FIXTURE).expect("serde hotkey");
        assert_eq!(fast_hk, serde_hk);

        // Edge cases: mismatched types, partial objects, Unicode, CRLF.
        let tricky_cfg = "{\r\n  \"App\": {\"Language\": \"vi_VN Tiếng Việt\", \"Show Video\": \"not_a_bool\", \"Auto\": {\"Save Every Seconds\": -5}},\r\n  \"Tool\": {\"Timing Post Processor\": {\"Adjacent Bias\": 0.5, \"Threshold\": {\"Adjacent\": 12.5}}},\r\n  \"Extra\": [1, true, null, {\"nested\": \"ok\"}]\r\n}";
        assert_eq!(
            fast_parse::try_parse_config(tricky_cfg).expect("fast tricky cfg"),
            import_config_json_serde(tricky_cfg).expect("serde tricky cfg")
        );

        let tricky_hk = "{\r\n  \"Always\": {\"subtitle/save/as\": [{\"modifiers\": [\"Ctrl\", \"Shift\"], \"key\": \"S\"}]},\r\n  \"BadCtx\": [1, 2, 3]\r\n}";
        assert_eq!(
            fast_parse::try_parse_hotkey(tricky_hk).expect("fast tricky hk"),
            import_hotkey_json_serde(tricky_hk).expect("serde tricky hk")
        );

        // Escaped strings fall back cleanly to serde_json.
        let escaped_cfg = r#"{"Path":{"Auto":{"Save":"C:\\Users\\Aegisub\\autosave"}}}"#;
        assert!(fast_parse::try_parse_config(escaped_cfg).is_none());
        let parsed = import_config_json(escaped_cfg).expect("escaped fallback");
        assert_eq!(parsed.autosave.autosave_dir, r"C:\Users\Aegisub\autosave");

        // UTF-8 BOM prefix is accepted cleanly.
        let bom_cfg = format!("\u{FEFF}{CONFIG_FIXTURE}");
        let bom_hk = format!("\u{FEFF}{HOTKEY_FIXTURE}");
        assert_eq!(
            import_aegisub_json(&bom_cfg, &bom_hk).expect("bom import"),
            import_aegisub_json(CONFIG_FIXTURE, HOTKEY_FIXTURE).expect("plain import")
        );
    }

    #[test]
    fn import_aegisub_dir_populates_unmapped_keys_and_ignores_empty_hotkey_keys() {
        let dir = std::env::temp_dir().join(format!("aegisub_cfg_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        fs::write(dir.join("config.json"), CONFIG_FIXTURE).expect("write config");
        fs::write(
            dir.join("hotkey.json"),
            r#"{"Audio":{"audio/commit/stay":[{"modifiers":[],"key":""},{"modifiers":[],"key":"Return"}]}}"#,
        )
        .expect("write hotkey");

        let (imported, report) = import_aegisub_dir(&dir).expect("import dir");
        assert!(report.config_loaded);
        assert!(report.hotkeys_loaded);
        assert_eq!(report.unmapped_keys, vec!["UnknownCustomSection"]);
        assert_eq!(report.mapped_hotkeys, 1);
        let audio = imported.hotkeys.by_context.get("Audio").expect("audio");
        assert_eq!(audio[0].command, CommandId::AudioCommitStay);
        assert_eq!(audio[0].combos.len(), 1);
        assert_eq!(audio[0].combos[0].key, "Return");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn deeply_nested_json_returns_safely_without_stack_overflow() {
        let deep_valid = format!("{{\"Extra\":{}{}}}", "[".repeat(10_000), "]".repeat(10_000));
        assert!(fast_parse::try_parse_config(&deep_valid).is_none());
        let imported = import_config_json(&deep_valid).expect("serde IgnoredAny skips iteratively");
        assert_eq!(imported.unknown_top_level_keys, vec!["Extra"]);

        let deep_unclosed = format!("{{\"Extra\":{}", "[".repeat(10_000));
        assert!(fast_parse::try_parse_config(&deep_unclosed).is_none());
        assert!(matches!(
            import_config_json(&deep_unclosed),
            Err(ConfigImportError::Json(_))
        ));
    }

    #[test]
    fn fast_parse_matches_serde_on_negative_zero_and_f64_overflow_numbers() {
        let neg_zero_cfg = r#"{"App":{"Auto":{"Save Every Seconds":-0}},"Subtitle":{"Grid":{"Font Size":-0.0,"Hide Overrides":-0}}}"#;
        let fast = fast_parse::try_parse_config(neg_zero_cfg).expect("fast neg zero hit");
        let serde = import_config_json_serde(neg_zero_cfg).expect("serde neg zero");
        assert_eq!(fast.autosave.interval_seconds, 60);
        assert_eq!(fast.grid.hide_overrides_mode, 1);
        assert_eq!(fast, serde);

        let huge_int_400 = "9".repeat(400);
        let overflow_err_cases = [
            r#"{"App":{"Language":1e500}}"#.to_owned(),
            r#"{"App":{"Show Video":1e500}}"#.to_owned(),
            r#"{"Subtitle":{"Grid":{"Font Size":1e500}}}"#.to_owned(),
            r#"{"Subtitle":{"Grid":{"Font Size":-1e500}}}"#.to_owned(),
            r#"{"Subtitle":{"Grid":{"Hide Overrides":1e500}}}"#.to_owned(),
            r#"{"Tool":{"Timing Post Processor":{"Adjacent Bias":1e500}}}"#.to_owned(),
            format!("{{\"Subtitle\":{{\"Grid\":{{\"Font Size\":{huge_int_400}}}}}}}"),
            format!("{{\"Subtitle\":{{\"Grid\":{{\"Hide Overrides\":{huge_int_400}}}}}}}"),
        ];
        for json in &overflow_err_cases {
            assert!(
                fast_parse::try_parse_config(json).is_none(),
                "fast_parse must reject overflowing number like serde: {json}"
            );
            assert!(
                matches!(import_config_json(json), Err(ConfigImportError::Json(_))),
                "import_config_json must reject overflowing number: {json}"
            );
            assert!(
                matches!(
                    import_config_json_serde(json),
                    Err(ConfigImportError::Json(_))
                ),
                "serde reference check: {json}"
            );
        }

        // Unknown-key `1e500` falls back cleanly to serde (IgnoredAny).
        let extra_overflow = r#"{"Extra":1e500}"#;
        assert_eq!(
            import_config_json(extra_overflow).expect("extra overflow import"),
            import_config_json_serde(extra_overflow).expect("extra overflow serde")
        );

        // Valid finite huge/zero exponents still hit fast path cleanly and match serde.
        let finite_exp_cfg =
            r#"{"Extra":0e500,"App":{"Auto":{"Save Every Seconds":18446744073709551616}}}"#;
        assert_eq!(
            fast_parse::try_parse_config(finite_exp_cfg).expect("fast finite exp"),
            import_config_json_serde(finite_exp_cfg).expect("serde finite exp")
        );
    }

    #[test]
    fn w16_parses_app_auto_load_linked_files_in_fast_and_serde_paths() {
        let raw = r#"{"App":{"Auto":{"Load Linked Files":2}}}"#;
        let fast = fast_parse::try_parse_config(raw).expect("fast hit");
        let via_serde = import_config_json_serde(raw).expect("serde");
        assert_eq!(fast, via_serde);
        assert_eq!(fast.autosave.load_linked_files, 2);

        let def = import_config_json("{}").expect("empty");
        assert_eq!(def.autosave.load_linked_files, 1);
    }
}
