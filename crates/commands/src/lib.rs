//! Command registry, Fluent `en`/`vi` resources, default Aegisub 3.5.1 menus/toolbars, and
//! sub-50ns hotkey lookup engine.
//!
//! Mirrors Aegisub:
//! - `src/command/*.cpp` (`app.cpp`, `audio.cpp`, `edit.cpp`, `subtitle.cpp`, `time.cpp`,
//!   `tool.cpp`, `video.cpp`, `vis_tool.cpp`)
//! - `src/libresrc/default_menu.json` and `src/libresrc/default_hotkey.json`

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

mod catalog;
pub use catalog::COMMANDS;

use aegisub_config::HotkeySettings;
use std::borrow::Cow;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::OnceLock;

/// Embedded English Fluent resource (`locales/en.ftl`).
pub const EN_FTL: &str = include_str!("../locales/en.ftl");
/// Embedded Vietnamese Fluent resource (`locales/vi.ftl`).
pub const VI_FTL: &str = include_str!("../locales/vi.ftl");

/// Metadata for one registered command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandMeta {
    /// Canonical Aegisub command ID (e.g. `"subtitle/open"`, `"time/snap/scene"`).
    pub id: &'static str,
    /// Fluent message ID for display name.
    pub ftl_name: &'static str,
    /// Fluent message ID for status-bar help text.
    pub ftl_help: &'static str,
    /// Origin Aegisub source file reference.
    pub aegisub_source: &'static str,
}

/// Menu item entry (either a command ID or a separator).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuItem {
    Command(&'static str),
    Separator,
}

/// Top-level menu group (matches Aegisub `default_menu.json`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuGroup {
    pub title: &'static str,
    pub items: Vec<MenuItem>,
}

/// Toolbar group of command IDs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolbarGroup {
    pub name: &'static str,
    pub commands: Vec<&'static str>,
}

/// Hotkey dispatch context (mirrors Aegisub `hotkey::Context`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum HotkeyContext {
    Always = 0,
    Default = 1,
    MainFrame = 2,
    SubtitleGrid = 3,
    SubtitleEditBox = 4,
    Audio = 5,
    Video = 6,
    Timing = 7,
    Karaoke = 8,
    StylingAssistant = 9,
}

impl HotkeyContext {
    /// All 10 hotkey contexts in canonical slot order.
    pub const ALL: [Self; 10] = [
        Self::Always,
        Self::Default,
        Self::MainFrame,
        Self::SubtitleGrid,
        Self::SubtitleEditBox,
        Self::Audio,
        Self::Video,
        Self::Timing,
        Self::Karaoke,
        Self::StylingAssistant,
    ];

    /// Parses Aegisub `hotkey.json` context names.
    #[must_use]
    pub fn from_aegisub_name(name: &str) -> Option<Self> {
        match name {
            "Always" => Some(Self::Always),
            "Default" => Some(Self::Default),
            "Main Frame" => Some(Self::MainFrame),
            "Subtitle Grid" => Some(Self::SubtitleGrid),
            "Subtitle Edit Box" => Some(Self::SubtitleEditBox),
            "Audio" => Some(Self::Audio),
            "Video" => Some(Self::Video),
            "Timing" => Some(Self::Timing),
            "Karaoke" => Some(Self::Karaoke),
            "Styling Assistant" => Some(Self::StylingAssistant),
            _ => None,
        }
    }

    /// Returns the canonical Aegisub context name.
    #[must_use]
    pub const fn as_aegisub_name(self) -> &'static str {
        match self {
            Self::Always => "Always",
            Self::Default => "Default",
            Self::MainFrame => "Main Frame",
            Self::SubtitleGrid => "Subtitle Grid",
            Self::SubtitleEditBox => "Subtitle Edit Box",
            Self::Audio => "Audio",
            Self::Video => "Video",
            Self::Timing => "Timing",
            Self::Karaoke => "Karaoke",
            Self::StylingAssistant => "Styling Assistant",
        }
    }
}

/// Compact key chord packed into a single `u32` (`(mods << 16) | key_code`) for O(1) lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeyChord(u32);

impl KeyChord {
    /// Modifier bitflags.
    pub const CTRL: u8 = 1 << 0;
    pub const SHIFT: u8 = 1 << 1;
    pub const ALT: u8 = 1 << 2;

    /// Constructs a compact [`KeyChord`] from modifier bitmask and raw key code (const).
    #[must_use]
    const fn from_code(mods: u8, code: u16) -> Self {
        let clean_mods = mods & (Self::CTRL | Self::SHIFT | Self::ALT);
        Self(((clean_mods as u32) << 16) | (code as u32))
    }

    /// Constructs a compact [`KeyChord`] from modifier bitmask and canonical key name.
    #[must_use]
    pub fn from_parts(mods: u8, key_name: &str) -> Option<Self> {
        let code = encode_key_name(key_name)?;
        Some(Self::from_code(mods, code))
    }

    /// Parses Aegisub modifier strings (`"Ctrl"`, `"Shift"`, `"Alt"`) + key name.
    #[must_use]
    pub fn from_aegisub(modifiers: &[String], key_name: &str) -> Option<Self> {
        let mut mask = 0u8;
        for m in modifiers {
            match m.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => mask |= Self::CTRL,
                "shift" => mask |= Self::SHIFT,
                "alt" => mask |= Self::ALT,
                _ => return None,
            }
        }
        Self::from_parts(mask, key_name)
    }

    /// Formats the chord for English UI display (e.g. `Ctrl+Shift+Numpad 5`).
    #[must_use]
    pub fn display_en(self) -> String {
        self.format_display(false)
    }

    /// Formats the chord for Vietnamese UI display (e.g. `Ctrl+Shift+Phím số 5`).
    #[must_use]
    pub fn display_vi(self) -> String {
        self.format_display(true)
    }

    /// Raw packed `(mods << 16) | key_code` representation.
    #[must_use]
    pub const fn raw_code(self) -> u32 {
        self.0
    }

    fn to_aegisub_parts(self) -> (Vec<&'static str>, String) {
        let mods = ((self.0 >> 16) & 0xFF) as u8;
        let code = (self.0 & 0xFFFF) as u16;
        let mut m = Vec::with_capacity(3);
        if mods & Self::CTRL != 0 {
            m.push("Ctrl");
        }
        if mods & Self::ALT != 0 {
            m.push("Alt");
        }
        if mods & Self::SHIFT != 0 {
            m.push("Shift");
        }
        let key = if (32..127).contains(&code)
            && let Ok(b) = u8::try_from(code)
        {
            char::from(b).to_string()
        } else {
            match code {
                257 => "Return".to_owned(),
                258 => "Escape".to_owned(),
                259 => "Tab".to_owned(),
                260 => "Back".to_owned(),
                261 => "Delete".to_owned(),
                262 => "Insert".to_owned(),
                263 => "Home".to_owned(),
                264 => "End".to_owned(),
                265 => "PageUp".to_owned(),
                266 => "PageDown".to_owned(),
                267 => "Left".to_owned(),
                268 => "Right".to_owned(),
                269 => "Up".to_owned(),
                270 => "Down".to_owned(),
                281..=292 => format!("F{}", code - 280),
                300..=309 => format!("KP_{}", code - 300),
                310 => "KP_Enter".to_owned(),
                311 => "KP_Add".to_owned(),
                312 => "KP_Subtract".to_owned(),
                313 => "KP_Multiply".to_owned(),
                314 => "KP_Divide".to_owned(),
                315 => "KP_Decimal".to_owned(),
                _ => "Space".to_owned(),
            }
        };
        (m, key)
    }

    fn format_display(self, vietnamese: bool) -> String {
        let mods = ((self.0 >> 16) & 0xFF) as u8;
        let code = (self.0 & 0xFFFF) as u16;
        let mut out = String::new();
        if mods & Self::CTRL != 0 {
            out.push_str("Ctrl+");
        }
        if mods & Self::ALT != 0 {
            out.push_str("Alt+");
        }
        if mods & Self::SHIFT != 0 {
            out.push_str("Shift+");
        }
        out.push_str(&decode_key_name(code, vietnamese));
        out
    }
}

fn encode_key_name(name: &str) -> Option<u16> {
    let b = name.as_bytes();
    if b.len() == 1 {
        if !b[0].is_ascii_graphic() {
            return None;
        }
        return Some(u16::from(b[0].to_ascii_uppercase()));
    }
    match name.to_ascii_lowercase().as_str() {
        "space" => Some(256),
        "return" | "enter" => Some(257),
        "escape" | "esc" => Some(258),
        "tab" => Some(259),
        "backspace" | "back" => Some(260),
        "delete" => Some(261),
        "insert" => Some(262),
        "home" => Some(263),
        "end" => Some(264),
        "pageup" | "page_up" | "page up" => Some(265),
        "pagedown" | "page_down" | "page down" => Some(266),
        "left" => Some(267),
        "right" => Some(268),
        "up" => Some(269),
        "down" => Some(270),
        "plus" => Some(u16::from(b'+')),
        "minus" => Some(u16::from(b'-')),
        "equal" | "equals" => Some(u16::from(b'=')),
        "comma" => Some(u16::from(b',')),
        "period" => Some(u16::from(b'.')),
        "slash" => Some(u16::from(b'/')),
        "backslash" => Some(u16::from(b'\\')),
        "semicolon" => Some(u16::from(b';')),
        "bracketleft" => Some(u16::from(b'[')),
        "bracketright" => Some(u16::from(b']')),
        "grave" | "backquote" => Some(u16::from(b'`')),
        "apostrophe" => Some(u16::from(b'\'')),
        "f1" => Some(281),
        "f2" => Some(282),
        "f3" => Some(283),
        "f4" => Some(284),
        "f5" => Some(285),
        "f6" => Some(286),
        "f7" => Some(287),
        "f8" => Some(288),
        "f9" => Some(289),
        "f10" => Some(290),
        "f11" => Some(291),
        "f12" => Some(292),
        "kp_0" | "numpad0" => Some(300),
        "kp_1" | "numpad1" => Some(301),
        "kp_2" | "numpad2" => Some(302),
        "kp_3" | "numpad3" => Some(303),
        "kp_4" | "numpad4" => Some(304),
        "kp_5" | "numpad5" => Some(305),
        "kp_6" | "numpad6" => Some(306),
        "kp_7" | "numpad7" => Some(307),
        "kp_8" | "numpad8" => Some(308),
        "kp_9" | "numpad9" => Some(309),
        "kp_enter" | "numpadenter" => Some(310),
        "kp_add" | "numpadadd" => Some(311),
        "kp_subtract" | "numpadsubtract" => Some(312),
        "kp_multiply" | "numpadmultiply" => Some(313),
        "kp_divide" | "numpaddivide" => Some(314),
        "kp_decimal" | "numpaddecimal" => Some(315),
        _ => None,
    }
}

/// Normalizes legacy Aegisub or alternate spec command IDs onto canonical catalog IDs
/// (for instance `"grid/tags/cycle"` -> `"grid/tag_cycle_hiding"`).
#[must_use]
pub fn canonicalize_command_id(name: &str) -> &str {
    canonicalize_aegisub_command(name)
}

fn canonicalize_aegisub_command(name: &str) -> &str {
    // Only remap legacy Aegisub names whose catalog ID intentionally differs. Distinct split
    // variants (`edit/line/split/before`, `edit/line/split/after`, `edit/line/split/video`) map
    // 1-to-1 to their own registered commands.
    match name {
        "subtitle/save_as" => "subtitle/save/as",
        "tool/style_manager" => "tool/styles_manager",
        "grid/tags/cycle" => "grid/tag_cycle_hiding",
        other => other,
    }
}

fn decode_key_name(code: u16, vietnamese: bool) -> String {
    if (32..127).contains(&code)
        && let Ok(b) = u8::try_from(code)
    {
        return char::from(b).to_string();
    }
    match code {
        256 => (if vietnamese { "Phím cách" } else { "Space" }).to_owned(),
        257 => "Enter".to_owned(),
        258 => "Esc".to_owned(),
        259 => "Tab".to_owned(),
        260 => "Backspace".to_owned(),
        261 => "Delete".to_owned(),
        262 => "Insert".to_owned(),
        263 => "Home".to_owned(),
        264 => "End".to_owned(),
        265 => "PageUp".to_owned(),
        266 => "PageDown".to_owned(),
        267 => (if vietnamese { "Trái" } else { "Left" }).to_owned(),
        268 => (if vietnamese { "Phải" } else { "Right" }).to_owned(),
        269 => (if vietnamese { "Lên" } else { "Up" }).to_owned(),
        270 => (if vietnamese { "Xuống" } else { "Down" }).to_owned(),
        281..=292 => format!("F{}", code - 280),
        300..=309 => {
            if vietnamese {
                format!("Phím số {}", code - 300)
            } else {
                format!("Numpad {}", code - 300)
            }
        }
        310 => (if vietnamese {
            "Phím số Enter"
        } else {
            "Numpad Enter"
        })
        .to_owned(),
        311 => (if vietnamese {
            "Phím số +"
        } else {
            "Numpad +"
        })
        .to_owned(),
        312 => (if vietnamese {
            "Phím số -"
        } else {
            "Numpad -"
        })
        .to_owned(),
        313 => (if vietnamese {
            "Phím số *"
        } else {
            "Numpad *"
        })
        .to_owned(),
        314 => (if vietnamese {
            "Phím số /"
        } else {
            "Numpad /"
        })
        .to_owned(),
        315 => (if vietnamese {
            "Phím số ."
        } else {
            "Numpad ."
        })
        .to_owned(),
        _ => format!("Key({code})"),
    }
}

/// Detected duplicate chord binding within the same context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeyConflict {
    pub context: HotkeyContext,
    pub chord: KeyChord,
    pub commands: Vec<String>,
}

/// Fast multiplicative hasher optimized for `KeyChord(u32)` keys.
#[derive(Default)]
struct ChordHasher {
    hash: u64,
}

impl Hasher for ChordHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.hash
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.hash =
                (self.hash.rotate_left(5) ^ u64::from(b)).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.hash = u64::from(i).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
}

/// Fast deterministic hasher for static command ID strings.
#[derive(Default)]
struct FastStrHasher {
    hash: u64,
}

impl Hasher for FastStrHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.hash
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let (chunks, rem) = bytes.as_chunks::<8>();
        for chunk in chunks {
            self.hash = (self.hash.rotate_left(5) ^ u64::from_ne_bytes(*chunk))
                .wrapping_mul(0x517c_c1b7_2722_0a95);
        }
        for &b in rem {
            self.hash =
                (self.hash.rotate_left(5) ^ u64::from(b)).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.hash = (self.hash.rotate_left(5) ^ (i as u64)).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

type ChordMap<V> = HashMap<KeyChord, V, BuildHasherDefault<ChordHasher>>;
type BindingTables = [ChordMap<Cow<'static, str>>; 10];
type StaticBindingTables = [ChordMap<&'static str>; 10];

static COMMANDS_BY_ID: OnceLock<
    HashMap<&'static str, &'static CommandMeta, BuildHasherDefault<FastStrHasher>>,
> = OnceLock::new();
static DEFAULT_BINDINGS: OnceLock<StaticBindingTables> = OnceLock::new();
static DEFAULT_EFFECTIVE: OnceLock<StaticBindingTables> = OnceLock::new();

#[inline]
fn commands_by_id()
-> &'static HashMap<&'static str, &'static CommandMeta, BuildHasherDefault<FastStrHasher>> {
    COMMANDS_BY_ID.get_or_init(|| {
        let mut by_id =
            HashMap::with_capacity_and_hasher(COMMANDS.len(), BuildHasherDefault::default());
        for meta in COMMANDS {
            by_id.insert(meta.id, meta);
        }
        by_id
    })
}

const KEY_SPACE: u16 = 256;
const KEY_RETURN: u16 = 257;
const KEY_DELETE: u16 = 261;
const KEY_LEFT: u16 = 267;
const KEY_RIGHT: u16 = 268;
const KEY_UP: u16 = 269;
const KEY_DOWN: u16 = 270;
const KEY_F2: u16 = 282;
const KEY_F3: u16 = 283;
const KEY_KP_0: u16 = 300;
const KEY_KP_1: u16 = 301;
const KEY_KP_2: u16 = 302;
const KEY_KP_3: u16 = 303;
const KEY_KP_5: u16 = 305;
const KEY_KP_7: u16 = 307;
const KEY_KP_8: u16 = 308;
const KEY_KP_9: u16 = 309;
const KEY_KP_ENTER: u16 = 310;

const DEFAULT_HOTKEYS: &[(HotkeyContext, KeyChord, &str)] = &[
    (
        HotkeyContext::Always,
        KeyChord::from_code(KeyChord::CTRL, b'N' as u16),
        "subtitle/new",
    ),
    (
        HotkeyContext::Always,
        KeyChord::from_code(KeyChord::CTRL, b'O' as u16),
        "subtitle/open",
    ),
    (
        HotkeyContext::Always,
        KeyChord::from_code(KeyChord::CTRL, b'S' as u16),
        "subtitle/save",
    ),
    (
        HotkeyContext::Always,
        KeyChord::from_code(0, KEY_F2),
        "subtitle/save",
    ),
    (
        HotkeyContext::Always,
        KeyChord::from_code(KeyChord::CTRL | KeyChord::SHIFT, b'S' as u16),
        "subtitle/save/as",
    ),
    (
        HotkeyContext::Always,
        KeyChord::from_code(KeyChord::CTRL, b'Q' as u16),
        "app/exit",
    ),
    (
        HotkeyContext::Default,
        KeyChord::from_code(KeyChord::ALT, b'O' as u16),
        "app/options",
    ),
    (
        HotkeyContext::Default,
        KeyChord::from_code(KeyChord::CTRL, b'Z' as u16),
        "edit/undo",
    ),
    (
        HotkeyContext::Default,
        KeyChord::from_code(KeyChord::CTRL, b'Y' as u16),
        "edit/redo",
    ),
    (
        HotkeyContext::Default,
        KeyChord::from_code(KeyChord::CTRL, b'H' as u16),
        "edit/find_replace",
    ),
    (
        HotkeyContext::Default,
        KeyChord::from_code(KeyChord::CTRL, b'I' as u16),
        "time/shift",
    ),
    (
        HotkeyContext::Default,
        KeyChord::from_code(KeyChord::CTRL, KEY_SPACE),
        "video/focus_seek",
    ),
    (
        HotkeyContext::SubtitleGrid,
        KeyChord::from_code(KeyChord::CTRL, b'C' as u16),
        "edit/line/copy",
    ),
    (
        HotkeyContext::SubtitleGrid,
        KeyChord::from_code(KeyChord::CTRL, b'X' as u16),
        "edit/line/cut",
    ),
    (
        HotkeyContext::SubtitleGrid,
        KeyChord::from_code(KeyChord::CTRL, b'V' as u16),
        "edit/line/paste",
    ),
    (
        HotkeyContext::SubtitleGrid,
        KeyChord::from_code(KeyChord::CTRL | KeyChord::SHIFT, b'V' as u16),
        "edit/line/paste/over",
    ),
    (
        HotkeyContext::SubtitleGrid,
        KeyChord::from_code(KeyChord::CTRL, KEY_DELETE),
        "edit/line/delete",
    ),
    (
        HotkeyContext::SubtitleGrid,
        KeyChord::from_code(0, KEY_DELETE),
        "edit/line/delete",
    ),
    (
        HotkeyContext::SubtitleGrid,
        KeyChord::from_code(KeyChord::CTRL, b'A' as u16),
        "subtitle/select/all",
    ),
    (
        HotkeyContext::Default,
        KeyChord::from_code(KeyChord::CTRL | KeyChord::SHIFT, b'Z' as u16),
        "edit/redo",
    ),
    (
        HotkeyContext::Default,
        KeyChord::from_code(KeyChord::CTRL, b'G' as u16),
        "video/jump",
    ),
    (
        HotkeyContext::SubtitleGrid,
        KeyChord::from_code(KeyChord::CTRL, b'D' as u16),
        "edit/line/split/before",
    ),
    (
        HotkeyContext::SubtitleGrid,
        KeyChord::from_code(KeyChord::CTRL | KeyChord::SHIFT, b'D' as u16),
        "edit/line/split/after",
    ),
    (
        HotkeyContext::Audio,
        KeyChord::from_code(0, b'S' as u16),
        "audio/play/selection",
    ),
    (
        HotkeyContext::Audio,
        KeyChord::from_code(0, KEY_SPACE),
        "audio/play/selection",
    ),
    (
        HotkeyContext::Audio,
        KeyChord::from_code(0, b'5' as u16),
        "audio/play/selection",
    ),
    (
        HotkeyContext::Audio,
        KeyChord::from_code(0, b'G' as u16),
        "audio/commit",
    ),
    (
        HotkeyContext::Audio,
        KeyChord::from_code(0, KEY_RETURN),
        "audio/commit",
    ),
    (
        HotkeyContext::Audio,
        KeyChord::from_code(0, b'A' as u16),
        "audio/go_to",
    ),
    (
        HotkeyContext::Video,
        KeyChord::from_code(0, KEY_SPACE),
        "video/play",
    ),
    (
        HotkeyContext::Video,
        KeyChord::from_code(0, KEY_RIGHT),
        "video/frame/next",
    ),
    (
        HotkeyContext::Video,
        KeyChord::from_code(0, KEY_LEFT),
        "video/frame/prev",
    ),
    (
        HotkeyContext::Video,
        KeyChord::from_code(KeyChord::SHIFT, KEY_RIGHT),
        "video/frame/next/keyframe",
    ),
    (
        HotkeyContext::Video,
        KeyChord::from_code(KeyChord::SHIFT, KEY_LEFT),
        "video/frame/prev/keyframe",
    ),
    (
        HotkeyContext::Default,
        KeyChord::from_code(KeyChord::CTRL, b'F' as u16),
        "edit/find",
    ),
    (
        HotkeyContext::Default,
        KeyChord::from_code(0, KEY_F3),
        "edit/find_next",
    ),
    (
        HotkeyContext::Default,
        KeyChord::from_code(KeyChord::CTRL, b'A' as u16),
        "subtitle/select/all",
    ),
    (
        HotkeyContext::Default,
        KeyChord::from_code(KeyChord::CTRL, b'P' as u16),
        "video/play",
    ),
    (
        HotkeyContext::Default,
        KeyChord::from_code(KeyChord::CTRL, b'1' as u16),
        "video/jump/start",
    ),
    (
        HotkeyContext::Default,
        KeyChord::from_code(KeyChord::CTRL, b'2' as u16),
        "video/jump/end",
    ),
    (
        HotkeyContext::Default,
        KeyChord::from_code(KeyChord::CTRL, b'3' as u16),
        "time/snap/start_video",
    ),
    (
        HotkeyContext::Default,
        KeyChord::from_code(KeyChord::CTRL, b'4' as u16),
        "time/snap/end_video",
    ),
    (
        HotkeyContext::Default,
        KeyChord::from_code(KeyChord::CTRL, b'5' as u16),
        "time/snap/scene",
    ),
    (
        HotkeyContext::Default,
        KeyChord::from_code(KeyChord::CTRL, b'6' as u16),
        "time/frame/current",
    ),
    (
        HotkeyContext::Default,
        KeyChord::from_code(KeyChord::CTRL | KeyChord::SHIFT, b'P' as u16),
        "app/command_palette",
    ),
    (
        HotkeyContext::Default,
        KeyChord::from_code(KeyChord::CTRL | KeyChord::SHIFT, b'S' as u16),
        "subtitle/save/as",
    ),
    (
        HotkeyContext::SubtitleGrid,
        KeyChord::from_code(KeyChord::ALT, KEY_UP),
        "grid/move/up",
    ),
    (
        HotkeyContext::SubtitleGrid,
        KeyChord::from_code(KeyChord::ALT, KEY_DOWN),
        "grid/move/down",
    ),
    (
        HotkeyContext::SubtitleGrid,
        KeyChord::from_code(KeyChord::CTRL, b'K' as u16),
        "time/snap/scene",
    ),
    (
        HotkeyContext::Audio,
        KeyChord::from_code(0, b'Q' as u16),
        "audio/play/selection/before",
    ),
    (
        HotkeyContext::Audio,
        KeyChord::from_code(0, b'W' as u16),
        "audio/play/selection/after",
    ),
    (
        HotkeyContext::Audio,
        KeyChord::from_code(0, b'E' as u16),
        "audio/play/selection/begin",
    ),
    (
        HotkeyContext::Audio,
        KeyChord::from_code(0, b'D' as u16),
        "audio/play/selection/end",
    ),
    (
        HotkeyContext::Audio,
        KeyChord::from_code(0, b'R' as u16),
        "audio/play/line",
    ),
    (
        HotkeyContext::Audio,
        KeyChord::from_code(0, b'T' as u16),
        "audio/play/to_end",
    ),
    (
        HotkeyContext::Audio,
        KeyChord::from_code(0, b'Z' as u16),
        "time/prev",
    ),
    (
        HotkeyContext::Audio,
        KeyChord::from_code(0, b'X' as u16),
        "time/next",
    ),
    (
        HotkeyContext::Audio,
        KeyChord::from_code(0, b'C' as u16),
        "audio/lead_in/add",
    ),
    (
        HotkeyContext::Audio,
        KeyChord::from_code(0, b'V' as u16),
        "audio/lead_out/add",
    ),
    (
        HotkeyContext::Audio,
        KeyChord::from_code(0, b'H' as u16),
        "audio/stop",
    ),
    (
        HotkeyContext::SubtitleEditBox,
        KeyChord::from_code(KeyChord::CTRL, b'B' as u16),
        "edit/style/bold",
    ),
    (
        HotkeyContext::SubtitleEditBox,
        KeyChord::from_code(KeyChord::CTRL, b'I' as u16),
        "edit/style/italic",
    ),
    (
        HotkeyContext::SubtitleEditBox,
        KeyChord::from_code(KeyChord::CTRL, b'U' as u16),
        "edit/style/underline",
    ),
    (
        HotkeyContext::SubtitleEditBox,
        KeyChord::from_code(KeyChord::CTRL | KeyChord::SHIFT, b'K' as u16),
        "edit/line/split/by_karaoke",
    ),
    (
        HotkeyContext::SubtitleGrid,
        KeyChord::from_code(KeyChord::CTRL | KeyChord::ALT, b'S' as u16),
        "hlouis/select_by_style",
    ),
    (
        HotkeyContext::SubtitleGrid,
        KeyChord::from_code(
            KeyChord::CTRL | KeyChord::ALT | KeyChord::SHIFT,
            b'S' as u16,
        ),
        "hlouis/select_by_style_dialog",
    ),
    (
        HotkeyContext::SubtitleGrid,
        KeyChord::from_code(KeyChord::CTRL | KeyChord::ALT, b'W' as u16),
        "hlouis/clean_whitespace",
    ),
    // Wave 2 — Playback Speed hotkeys
    (
        HotkeyContext::Default,
        KeyChord::from_code(KeyChord::CTRL, b']' as u16),
        "playback/speed_up",
    ),
    (
        HotkeyContext::Default,
        KeyChord::from_code(KeyChord::CTRL, b'[' as u16),
        "playback/speed_down",
    ),
    (
        HotkeyContext::Default,
        KeyChord::from_code(KeyChord::CTRL, b'0' as u16),
        "playback/speed_reset",
    ),
    // Wave 2 — H additions
    (
        HotkeyContext::SubtitleGrid,
        KeyChord::from_code(KeyChord::CTRL | KeyChord::ALT, b'J' as u16),
        "timing/jump_to_next_speech",
    ),
    // [OWN] Second subtitle shortcuts (append-only)
    (
        HotkeyContext::Default,
        KeyChord::from_code(KeyChord::ALT | KeyChord::SHIFT, b'1' as u16),
        "subtitle/second/copy_text",
    ),
    (
        HotkeyContext::Default,
        KeyChord::from_code(KeyChord::ALT | KeyChord::SHIFT, b'2' as u16),
        "subtitle/second/use_second_timing",
    ),
    (
        HotkeyContext::Default,
        KeyChord::from_code(KeyChord::ALT | KeyChord::SHIFT, b'3' as u16),
        "subtitle/second/use_main_timing",
    ),
    (
        HotkeyContext::Default,
        KeyChord::from_code(KeyChord::CTRL | KeyChord::ALT, b'K' as u16),
        "view/filter/cycle",
    ),
    // Aegisub 3.5.1 default_hotkey.json Always numpad (Medusa) bindings
    (
        HotkeyContext::Always,
        KeyChord::from_code(0, KEY_KP_5),
        "audio/play/selection",
    ),
    (
        HotkeyContext::Always,
        KeyChord::from_code(0, KEY_KP_ENTER),
        "audio/commit",
    ),
    (
        HotkeyContext::Always,
        KeyChord::from_code(0, KEY_KP_1),
        "audio/play/selection/before",
    ),
    (
        HotkeyContext::Always,
        KeyChord::from_code(0, KEY_KP_3),
        "audio/play/selection/after",
    ),
    (
        HotkeyContext::Always,
        KeyChord::from_code(0, KEY_KP_8),
        "audio/stop",
    ),
    (
        HotkeyContext::Always,
        KeyChord::from_code(0, KEY_KP_7),
        "time/length/decrease",
    ),
    (
        HotkeyContext::Always,
        KeyChord::from_code(0, KEY_KP_9),
        "time/length/increase",
    ),
    (
        HotkeyContext::Always,
        KeyChord::from_code(0, KEY_KP_2),
        "time/next",
    ),
    (
        HotkeyContext::Always,
        KeyChord::from_code(0, KEY_KP_0),
        "time/prev",
    ),
];

#[inline]
fn default_bindings() -> &'static StaticBindingTables {
    DEFAULT_BINDINGS.get_or_init(|| {
        let mut tables: StaticBindingTables =
            std::array::from_fn(|_| HashMap::with_hasher(BuildHasherDefault::default()));
        for &(ctx, chord, cmd) in DEFAULT_HOTKEYS {
            tables[ctx as usize].insert(chord, cmd);
        }
        tables
    })
}

#[inline]
fn default_effective() -> &'static StaticBindingTables {
    DEFAULT_EFFECTIVE.get_or_init(|| {
        let bindings = default_bindings();
        let always_idx = HotkeyContext::Always as usize;
        let default_idx = HotkeyContext::Default as usize;
        std::array::from_fn(|ctx_idx| {
            let mut map = HashMap::with_hasher(BuildHasherDefault::default());
            if ctx_idx != always_idx {
                for (&k, &v) in &bindings[default_idx] {
                    map.insert(k, v);
                }
                if ctx_idx != default_idx {
                    for (&k, &v) in &bindings[ctx_idx] {
                        map.insert(k, v);
                    }
                }
            }
            for (&k, &v) in &bindings[always_idx] {
                map.insert(k, v);
            }
            map
        })
    })
}

/// Command registry + fast hotkey dispatch engine.
#[derive(Debug, Clone)]
pub struct CommandRegistry {
    /// Custom per-context bindings allocated lazily only on `bind`/`unbind`.
    /// When `None`, reads directly from the shared process-wide `DEFAULT_BINDINGS` with zero alloc.
    custom_bindings: Option<Box<BindingTables>>,
    /// Custom effective tables (`Always -> context -> Default`), allocated only after `bind`/`unbind`.
    /// When `None`, `lookup` reads the shared process-wide `DEFAULT_EFFECTIVE` table with zero alloc.
    custom_effective: Option<Box<BindingTables>>,
    /// Tracks multi-bound chords for conflict reporting.
    conflicts: Vec<HotkeyConflict>,
    /// Incrementally maintained O(1) order-independent hash of `custom_bindings` (`0` when None).
    custom_bindings_hash: u64,
}

const CUSTOM_BINDINGS_HASH_SEED: u64 = 0xcbf2_9ce4_8422_2325;

#[inline]
fn custom_binding_entry_mix(ctx_idx: usize, code: u32, cmd: &str) -> u64 {
    let mut h = CUSTOM_BINDINGS_HASH_SEED;
    h ^= ctx_idx as u64;
    h = h.wrapping_mul(0x0100_0000_01b3);
    h ^= u64::from(code);
    h = h.wrapping_mul(0x0100_0000_01b3);
    for &b in cmd.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

impl CommandRegistry {
    /// Builds the default Aegisub 3.5.1 command registry and default hotkey table.
    #[inline]
    #[must_use]
    pub fn new_default() -> Self {
        let _ = commands_by_id();
        let _ = default_bindings();
        let _ = default_effective();
        Self {
            custom_bindings: None,
            custom_effective: None,
            conflicts: Vec::new(),
            custom_bindings_hash: 0,
        }
    }

    /// Looks up standalone command or dynamic menu route metadata by ID.
    #[inline]
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&'static CommandMeta> {
        commands_by_id().get(id).copied().or_else(|| {
            catalog::RECENT_TIMING_ROUTES
                .iter()
                .find(|meta| meta.id == id)
        })
    }

    fn ensure_custom_bindings(&mut self) -> &mut BindingTables {
        if self.custom_bindings.is_none() {
            let defaults = default_bindings();
            let mut sum = CUSTOM_BINDINGS_HASH_SEED;
            let tables = Box::new(std::array::from_fn(|ctx_idx| {
                let src = &defaults[ctx_idx];
                let mut map =
                    HashMap::with_capacity_and_hasher(src.len(), BuildHasherDefault::default());
                for (&k, &v) in src {
                    sum = sum.wrapping_add(custom_binding_entry_mix(ctx_idx, k.raw_code(), v));
                    map.insert(k, Cow::Borrowed(v));
                }
                map
            }));
            self.custom_bindings = Some(tables);
            self.custom_bindings_hash = if sum == 0 {
                CUSTOM_BINDINGS_HASH_SEED
            } else {
                sum
            };
        }
        // Unreachable fallback satisfies `deny(clippy::unwrap_used)` safely.
        self.custom_bindings.get_or_insert_with(|| {
            Box::new(std::array::from_fn(|_| {
                HashMap::with_hasher(BuildHasherDefault::default())
            }))
        })
    }

    #[inline]
    fn insert_custom_binding(&mut self, context: HotkeyContext, chord: KeyChord, command_id: &str) {
        let ctx_idx = context as usize;
        let _ = self.ensure_custom_bindings();
        let mut sum = self.custom_bindings_hash;
        if let Some(ref mut bindings) = self.custom_bindings {
            if let Some(old) = bindings[ctx_idx].insert(chord, Cow::Owned(command_id.to_owned())) {
                sum = sum.wrapping_sub(custom_binding_entry_mix(
                    ctx_idx,
                    chord.raw_code(),
                    old.as_ref(),
                ));
            }
            sum = sum.wrapping_add(custom_binding_entry_mix(
                ctx_idx,
                chord.raw_code(),
                command_id,
            ));
        }
        self.custom_bindings_hash = if sum == 0 {
            CUSTOM_BINDINGS_HASH_SEED
        } else {
            sum
        };
    }

    /// Returns existing bindings that conflict with binding `command_id` to `chord` in `context`,
    /// including cross-context shadowing with [`HotkeyContext::Always`].
    #[must_use]
    pub fn cross_context_conflicts(
        &self,
        context: HotkeyContext,
        chord: KeyChord,
        command_id: &str,
    ) -> Vec<(HotkeyContext, String)> {
        let mut out = Vec::new();
        if let Some(existing) = self.lookup_in_context(context, chord)
            && existing != command_id
        {
            out.push((context, existing.to_owned()));
        }
        if context == HotkeyContext::Always {
            for other in HotkeyContext::ALL {
                if other != HotkeyContext::Always
                    && let Some(existing) = self.lookup_in_context(other, chord)
                    && existing != command_id
                {
                    out.push((other, existing.to_owned()));
                }
            }
        } else if let Some(existing) = self.lookup_in_context(HotkeyContext::Always, chord)
            && existing != command_id
        {
            out.push((HotkeyContext::Always, existing.to_owned()));
        }
        out
    }

    /// Registers a hotkey binding in `context`, recording conflicts if `chord` is already mapped
    /// to a different command in `context` or shadowed across contexts by [`HotkeyContext::Always`].
    pub fn bind(&mut self, context: HotkeyContext, chord: KeyChord, command_id: &str) {
        let conflicting = self.cross_context_conflicts(context, chord, command_id);
        for (conflict_ctx, prev) in conflicting {
            if let Some(existing) = self
                .conflicts
                .iter_mut()
                .find(|c| c.context == conflict_ctx && c.chord == chord)
            {
                if !existing.commands.iter().any(|c| c == &prev) {
                    existing.commands.push(prev);
                }
                if !existing.commands.iter().any(|c| c == command_id) {
                    existing.commands.push(command_id.to_owned());
                }
            } else {
                self.conflicts.push(HotkeyConflict {
                    context: conflict_ctx,
                    chord,
                    commands: vec![prev, command_id.to_owned()],
                });
            }
        }
        self.insert_custom_binding(context, chord, command_id);
        self.sync_custom_effective_chord(chord);
    }

    /// Explicitly overwrites `chord` in `context` with `command_id` (from user hotkey editing)
    /// and prunes any resolved [`HotkeyConflict`] entries for `(context, chord)` (`D-26`).
    pub fn rebind(&mut self, context: HotkeyContext, chord: KeyChord, command_id: &str) {
        self.conflicts
            .retain(|c| !(c.context == context && c.chord == chord));
        self.insert_custom_binding(context, chord, command_id);
        self.sync_custom_effective_chord(chord);
    }

    /// Applies user hotkey overrides imported by `aegisub-config`.
    pub fn apply_aegisub_hotkeys(&mut self, hotkeys: &HotkeySettings) {
        let _ = self.apply_aegisub_hotkeys_counted(hotkeys);
    }

    fn apply_aegisub_hotkeys_counted(&mut self, hotkeys: &HotkeySettings) -> usize {
        let mut applied = 0usize;
        for (ctx_name, entries) in &hotkeys.by_context {
            let Some(ctx) = HotkeyContext::from_aegisub_name(ctx_name) else {
                continue;
            };
            for entry in entries {
                let cmd_id = canonicalize_aegisub_command(&entry.aegisub_name);
                for combo in &entry.combos {
                    if let Some(chord) = KeyChord::from_aegisub(&combo.modifiers, &combo.key) {
                        self.bind(ctx, chord, cmd_id);
                        applied += 1;
                    }
                }
            }
        }
        // Also apply any Aegisub commands that were not in `aegisub_config::CommandId`
        // but ARE registered in this crate's full 120+ command catalog.
        let catalog = commands_by_id();
        for entry in &hotkeys.unmapped {
            let cmd_id = canonicalize_aegisub_command(&entry.aegisub_name);
            if !catalog.contains_key(cmd_id) {
                continue;
            }
            let Some(ctx) = HotkeyContext::from_aegisub_name(&entry.context) else {
                continue;
            };
            for combo in &entry.combos {
                if let Some(chord) = KeyChord::from_aegisub(&combo.modifiers, &combo.key) {
                    self.bind(ctx, chord, cmd_id);
                    applied += 1;
                }
            }
        }
        applied
    }

    /// Looks up the command ID bound to `chord` strictly in `context` (no fallback).
    #[inline]
    #[must_use]
    pub fn lookup_in_context(&self, context: HotkeyContext, chord: KeyChord) -> Option<&str> {
        if let Some(ref custom) = self.custom_bindings {
            custom[context as usize].get(&chord).map(Cow::as_ref)
        } else {
            default_bindings()[context as usize].get(&chord).copied()
        }
    }

    /// Looks up the command ID bound to `chord` following Aegisub 3.5.1 `hotkey::Hotkey::Scan`
    /// precedence: `Always` -> active `context` -> `Default`. Zero heap allocations, < 50 ns.
    #[inline]
    #[must_use]
    pub fn lookup(&self, context: HotkeyContext, chord: KeyChord) -> Option<&str> {
        if let Some(ref custom) = self.custom_effective {
            custom[context as usize].get(&chord).map(Cow::as_ref)
        } else {
            default_effective()[context as usize].get(&chord).copied()
        }
    }

    /// Removes the binding for `chord` in `context` (if any).
    pub fn unbind(&mut self, context: HotkeyContext, chord: KeyChord) -> bool {
        self.conflicts
            .retain(|c| !(c.context == context && c.chord == chord));
        let ctx_idx = context as usize;
        let _ = self.ensure_custom_bindings();
        let mut removed = false;
        let mut sum = self.custom_bindings_hash;
        if let Some(ref mut bindings) = self.custom_bindings
            && let Some(old) = bindings[ctx_idx].remove(&chord)
        {
            sum = sum.wrapping_sub(custom_binding_entry_mix(
                ctx_idx,
                chord.raw_code(),
                old.as_ref(),
            ));
            removed = true;
        }
        if removed {
            self.custom_bindings_hash = if sum == 0 {
                CUSTOM_BINDINGS_HASH_SEED
            } else {
                sum
            };
            self.sync_custom_effective_chord(chord);
        }
        removed
    }

    /// Clears all custom bindings and restores the default Aegisub hotkey table.
    pub fn reset_to_defaults(&mut self) {
        self.custom_bindings = None;
        self.custom_effective = None;
        self.custom_bindings_hash = 0;
        self.conflicts.clear();
    }

    fn sync_custom_effective_chord(&mut self, chord: KeyChord) {
        let Some(ref bindings) = self.custom_bindings else {
            return;
        };
        let custom = self.custom_effective.get_or_insert_with(|| {
            let always_idx = HotkeyContext::Always as usize;
            let default_idx = HotkeyContext::Default as usize;
            Box::new(std::array::from_fn(|ctx_idx| {
                let mut map = HashMap::with_hasher(BuildHasherDefault::default());
                if ctx_idx != always_idx {
                    for (&k, v) in &bindings[default_idx] {
                        map.insert(k, v.clone());
                    }
                    if ctx_idx != default_idx {
                        for (&k, v) in &bindings[ctx_idx] {
                            map.insert(k, v.clone());
                        }
                    }
                }
                for (&k, v) in &bindings[always_idx] {
                    map.insert(k, v.clone());
                }
                map
            }))
        });
        let always = bindings[HotkeyContext::Always as usize]
            .get(&chord)
            .cloned();
        let default = bindings[HotkeyContext::Default as usize]
            .get(&chord)
            .cloned();
        for (ctx_idx, table) in custom.iter_mut().enumerate() {
            let resolved = if ctx_idx == HotkeyContext::Always as usize {
                always.clone()
            } else if let Some(ref a) = always {
                Some(a.clone())
            } else if let Some(c) = bindings[ctx_idx].get(&chord) {
                Some(c.clone())
            } else {
                default.clone()
            };
            if let Some(cmd) = resolved {
                table.insert(chord, cmd);
            } else {
                table.remove(&chord);
            }
        }
    }

    /// Returns all `(KeyChord, command_id)` bindings registered in `context`.
    #[must_use]
    pub fn bindings_for_context(&self, context: HotkeyContext) -> Vec<(KeyChord, String)> {
        if let Some(ref custom) = self.custom_bindings {
            custom[context as usize]
                .iter()
                .map(|(k, v)| (*k, v.as_ref().to_owned()))
                .collect()
        } else {
            default_bindings()[context as usize]
                .iter()
                .map(|(&k, &v)| (k, v.to_owned()))
                .collect()
        }
    }

    /// Returns all built-in default [`KeyChord`]s bound to `command_id` inside `context`, sorted
    /// deterministically by raw chord code.
    #[must_use]
    pub fn default_chords_for_command(
        &self,
        context: HotkeyContext,
        command_id: &str,
    ) -> Vec<KeyChord> {
        let mut chords: Vec<KeyChord> = default_bindings()[context as usize]
            .iter()
            .filter_map(|(&chord, &cmd)| (cmd == command_id).then_some(chord))
            .collect();
        chords.sort_unstable_by_key(|c| c.raw_code());
        chords
    }

    /// Returns all `(HotkeyContext, KeyChord)` pairs bound by default to `command_id` across all
    /// contexts, sorted deterministically by `(context_index, chord)`.
    #[must_use]
    pub fn all_default_chords_for_command(
        &self,
        command_id: &str,
    ) -> Vec<(HotkeyContext, KeyChord)> {
        let defaults = default_bindings();
        let mut out = Vec::new();
        for ctx in HotkeyContext::ALL {
            let mut per_ctx: Vec<KeyChord> = defaults[ctx as usize]
                .iter()
                .filter_map(|(&chord, &cmd)| (cmd == command_id).then_some(chord))
                .collect();
            per_ctx.sort_unstable_by_key(|c| c.raw_code());
            for chord in per_ctx {
                out.push((ctx, chord));
            }
        }
        out
    }

    /// Returns the active [`KeyChord`]s currently bound to `command_id` inside `context`, sorted
    /// deterministically by raw chord code.
    #[must_use]
    pub fn current_chords_for_command(
        &self,
        context: HotkeyContext,
        command_id: &str,
    ) -> Vec<KeyChord> {
        let mut chords: Vec<KeyChord> = if let Some(ref custom) = self.custom_bindings {
            custom[context as usize]
                .iter()
                .filter_map(|(&chord, cmd)| (cmd.as_ref() == command_id).then_some(chord))
                .collect()
        } else {
            default_bindings()[context as usize]
                .iter()
                .filter_map(|(&chord, &cmd)| (cmd == command_id).then_some(chord))
                .collect()
        };
        chords.sort_unstable_by_key(|c| c.raw_code());
        chords
    }

    /// Returns the primary human-facing [`KeyChord`] bound to `command_id` across active
    /// contexts (preserving `DEFAULT_HOTKEYS` canonical preference order when multiple bindings
    /// exist, e.g. `Ctrl+S` before `F2`), or `None` when unbound.
    #[must_use]
    pub fn primary_chord_for_command(&self, command_id: &str) -> Option<KeyChord> {
        if let Some(ref custom) = self.custom_bindings {
            for &(_, def_chord, def_cmd) in DEFAULT_HOTKEYS {
                if def_cmd == command_id
                    && custom
                        .iter()
                        .any(|m| m.get(&def_chord).map(Cow::as_ref) == Some(command_id))
                {
                    return Some(def_chord);
                }
            }
            for ctx in HotkeyContext::ALL {
                let chords = self.current_chords_for_command(ctx, command_id);
                if let Some(&ch) = chords.first() {
                    return Some(ch);
                }
            }
            return None;
        }
        DEFAULT_HOTKEYS
            .iter()
            .find(|&&(_, _, cmd)| cmd == command_id)
            .map(|&(_, chord, _)| chord)
    }

    /// Formats the primary active hotkey for `command_id` (`display_en` / `display_vi`), or
    /// `None` if no hotkey is bound.
    #[must_use]
    pub fn primary_shortcut_label(&self, command_id: &str, vi: bool) -> Option<String> {
        let chord = self.primary_chord_for_command(command_id)?;
        Some(if vi {
            chord.display_vi()
        } else {
            chord.display_en()
        })
    }

    /// Returns `true` when `command_id`'s bindings in `context` differ from the built-in defaults.
    #[must_use]
    pub fn is_command_customized(&self, context: HotkeyContext, command_id: &str) -> bool {
        let Some(ref custom) = self.custom_bindings else {
            return false;
        };
        let def_map = &default_bindings()[context as usize];
        let cur_map = &custom[context as usize];
        let mut def_count = 0usize;
        for (&chord, &cmd) in def_map {
            if cmd == command_id {
                def_count += 1;
                if cur_map.get(&chord).map(Cow::as_ref) != Some(command_id) {
                    return true;
                }
            }
        }
        let cur_count = cur_map
            .values()
            .filter(|cmd| cmd.as_ref() == command_id)
            .count();
        cur_count != def_count
    }

    /// Unbinds every chord currently mapped to `command_id` inside `context`, returning the number
    /// of removed bindings.
    pub fn clear_command_bindings(&mut self, context: HotkeyContext, command_id: &str) -> usize {
        let chords = self.current_chords_for_command(context, command_id);
        let mut removed = 0usize;
        for chord in chords {
            if self.unbind(context, chord) {
                removed += 1;
            }
        }
        removed
    }

    /// Restores `command_id`'s bindings in `context` back to built-in defaults, returning `true`
    /// when any binding changed.
    pub fn reset_command_to_default(&mut self, context: HotkeyContext, command_id: &str) -> bool {
        if !self.is_command_customized(context, command_id) {
            return false;
        }
        let _ = self.clear_command_bindings(context, command_id);
        for chord in self.default_chords_for_command(context, command_id) {
            self.rebind(context, chord, command_id);
        }
        true
    }

    /// Returns all detected hotkey conflicts.
    #[must_use]
    pub fn conflicts(&self) -> &[HotkeyConflict] {
        &self.conflicts
    }

    /// Imports an Aegisub 3.5.1 `hotkey.json` payload (including Medusa numpad bindings)
    /// directly into this registry, returning the number of applied bindings.
    ///
    /// # Errors
    /// Propagates [`aegisub_config::ConfigImportError`] on invalid JSON.
    pub fn import_aegisub_hotkey_json(
        &mut self,
        hotkey_json: &str,
    ) -> Result<usize, aegisub_config::ConfigImportError> {
        let parsed = aegisub_config::import_hotkey_json(hotkey_json)?;
        Ok(self.apply_aegisub_hotkeys_counted(&parsed))
    }

    fn conflicting_existing_command(
        &self,
        ctx: HotkeyContext,
        chord: KeyChord,
        incoming_cmd: &str,
    ) -> Option<&str> {
        if let Some(same) = self.lookup_in_context(ctx, chord) {
            return (same != incoming_cmd).then_some(same);
        }
        if ctx != HotkeyContext::Always
            && let Some(always_cmd) = self.lookup_in_context(HotkeyContext::Always, chord)
            && always_cmd != incoming_cmd
        {
            return Some(always_cmd);
        }
        if ctx == HotkeyContext::Always {
            for other in HotkeyContext::ALL {
                if other == HotkeyContext::Always {
                    continue;
                }
                if let Some(existing) = self.lookup_in_context(other, chord)
                    && existing != incoming_cmd
                {
                    return Some(existing);
                }
            }
            return None;
        }
        if ctx != HotkeyContext::Default
            && let Some(def_cmd) = self.lookup_in_context(HotkeyContext::Default, chord)
            && def_cmd != incoming_cmd
        {
            return Some(def_cmd);
        }
        None
    }

    /// Scans an Aegisub `hotkey.json` payload for chords that collide with an existing
    /// `HLouisSub` or different command in the same or overlapping dispatch context, returning
    /// `(context_name, chord_display, aegisub_cmd, hlouis_cmd)` tuples.
    ///
    /// # Errors
    /// Propagates [`aegisub_config::ConfigImportError`] on invalid JSON.
    pub fn scan_aegisub_hotkey_conflicts(
        &self,
        raw_json: &str,
    ) -> Result<Vec<(String, String, String, String)>, aegisub_config::ConfigImportError> {
        let parsed = aegisub_config::import_hotkey_json(raw_json)?;
        let mut conflicts = Vec::new();
        let catalog = commands_by_id();

        let mut check_entry =
            |ctx: HotkeyContext, cmd_id: &str, combos: &[aegisub_config::KeyCombo]| {
                for combo in combos {
                    let Some(chord) = KeyChord::from_aegisub(&combo.modifiers, &combo.key) else {
                        continue;
                    };
                    if let Some(existing) = self.conflicting_existing_command(ctx, chord, cmd_id) {
                        let row = (
                            ctx.as_aegisub_name().to_owned(),
                            chord.display_en(),
                            cmd_id.to_owned(),
                            existing.to_owned(),
                        );
                        if !conflicts.contains(&row) {
                            conflicts.push(row);
                        }
                    }
                }
            };

        for (ctx_name, entries) in &parsed.by_context {
            let Some(ctx) = HotkeyContext::from_aegisub_name(ctx_name) else {
                continue;
            };
            for entry in entries {
                let cmd_id = canonicalize_aegisub_command(&entry.aegisub_name);
                check_entry(ctx, cmd_id, &entry.combos);
            }
        }
        for entry in &parsed.unmapped {
            let cmd_id = canonicalize_aegisub_command(&entry.aegisub_name);
            if !catalog.contains_key(cmd_id) {
                continue;
            }
            let Some(ctx) = HotkeyContext::from_aegisub_name(&entry.context) else {
                continue;
            };
            check_entry(ctx, cmd_id, &entry.combos);
        }

        Ok(conflicts)
    }

    /// Imports an Aegisub `hotkey.json` payload while skipping any binding that conflicts with an
    /// existing command in the same or overlapping dispatch context, returning the number of
    /// non-conflicting bindings applied.
    ///
    /// # Errors
    /// Propagates [`aegisub_config::ConfigImportError`] on invalid JSON.
    pub fn import_aegisub_hotkey_json_skip_conflicts(
        &mut self,
        raw_json: &str,
    ) -> Result<usize, aegisub_config::ConfigImportError> {
        let parsed = aegisub_config::import_hotkey_json(raw_json)?;
        let catalog = commands_by_id();
        let mut applied = 0usize;

        for (ctx_name, entries) in &parsed.by_context {
            let Some(ctx) = HotkeyContext::from_aegisub_name(ctx_name) else {
                continue;
            };
            for entry in entries {
                let cmd_id = canonicalize_aegisub_command(&entry.aegisub_name);
                for combo in &entry.combos {
                    let Some(chord) = KeyChord::from_aegisub(&combo.modifiers, &combo.key) else {
                        continue;
                    };
                    if self
                        .conflicting_existing_command(ctx, chord, cmd_id)
                        .is_some()
                    {
                        continue;
                    }
                    self.bind(ctx, chord, cmd_id);
                    applied += 1;
                }
            }
        }
        for entry in &parsed.unmapped {
            let cmd_id = canonicalize_aegisub_command(&entry.aegisub_name);
            if !catalog.contains_key(cmd_id) {
                continue;
            }
            let Some(ctx) = HotkeyContext::from_aegisub_name(&entry.context) else {
                continue;
            };
            for combo in &entry.combos {
                let Some(chord) = KeyChord::from_aegisub(&combo.modifiers, &combo.key) else {
                    continue;
                };
                if self
                    .conflicting_existing_command(ctx, chord, cmd_id)
                    .is_some()
                {
                    continue;
                }
                self.bind(ctx, chord, cmd_id);
                applied += 1;
            }
        }
        Ok(applied)
    }

    /// Returns `true` if any custom bindings override the default table (`D-10`).
    #[must_use]
    pub const fn has_custom_bindings(&self) -> bool {
        self.custom_bindings.is_some()
    }

    /// O(1) zero-allocation hash over custom bindings (`0` when using unaltered defaults).
    #[inline]
    #[must_use]
    pub const fn custom_bindings_hash(&self) -> u64 {
        self.custom_bindings_hash
    }

    /// Replaces the complete hotkey table from an Aegisub `hotkey.json` snapshot (preserving
    /// unbindings cleanly across restarts for `D-10`).
    ///
    /// # Errors
    /// Propagates [`aegisub_config::ConfigImportError`] on invalid JSON.
    pub fn replace_from_aegisub_hotkey_json(
        &mut self,
        hotkey_json: &str,
    ) -> Result<usize, aegisub_config::ConfigImportError> {
        let parsed = aegisub_config::import_hotkey_json(hotkey_json)?;
        self.reset_to_defaults();
        {
            let bindings = self.ensure_custom_bindings();
            for m in bindings.iter_mut() {
                m.clear();
            }
        }
        self.custom_bindings_hash = CUSTOM_BINDINGS_HASH_SEED;
        let empty_eff = Box::new(std::array::from_fn(|_| {
            HashMap::with_hasher(BuildHasherDefault::default())
        }));
        self.custom_effective = Some(empty_eff);
        Ok(self.apply_aegisub_hotkeys_counted(&parsed))
    }

    /// Exports all active bindings in Aegisub `hotkey.json` format (round-trippable by
    /// [`Self::import_aegisub_hotkey_json`] and [`Self::replace_from_aegisub_hotkey_json`]).
    #[must_use]
    pub fn export_aegisub_hotkeys_json(&self) -> String {
        use std::collections::BTreeMap;
        use std::fmt::Write as _;

        let mut grouped: BTreeMap<&'static str, BTreeMap<&str, Vec<KeyChord>>> = BTreeMap::new();
        let ctx_names = [
            "Always",
            "Default",
            "Main Frame",
            "Subtitle Grid",
            "Subtitle Edit Box",
            "Audio",
            "Video",
            "Timing",
            "Karaoke",
            "Styling Assistant",
        ];
        if let Some(ref custom) = self.custom_bindings {
            for (idx, map) in custom.iter().enumerate() {
                let ctx_map = grouped.entry(ctx_names[idx]).or_default();
                for (&chord, cmd) in map {
                    ctx_map.entry(cmd.as_ref()).or_default().push(chord);
                }
            }
        } else {
            for (idx, map) in default_bindings().iter().enumerate() {
                let ctx_map = grouped.entry(ctx_names[idx]).or_default();
                for (&chord, &cmd) in map {
                    ctx_map.entry(cmd).or_default().push(chord);
                }
            }
        }

        let mut out = String::from("{\n");
        let mut first_ctx = true;
        for (ctx_name, cmd_map) in grouped {
            if !first_ctx {
                out.push_str(",\n");
            }
            first_ctx = false;
            let _ = writeln!(out, "  \"{}\": {{", escape_json_str(ctx_name));
            let total_cmds = cmd_map.len();
            for (ci, (cmd, mut chords)) in cmd_map.into_iter().enumerate() {
                chords.sort_by_key(|c| c.raw_code());
                let _ = write!(out, "    \"{}\": [", escape_json_str(cmd));
                for (ki, chord) in chords.iter().enumerate() {
                    let (mods, key) = chord.to_aegisub_parts();
                    if ki > 0 {
                        out.push_str(", ");
                    }
                    out.push_str("{\"modifiers\": [");
                    for (mi, m) in mods.iter().enumerate() {
                        if mi > 0 {
                            out.push_str(", ");
                        }
                        let _ = write!(out, "\"{m}\"");
                    }
                    let _ = write!(out, "], \"key\": \"{}\"}}", escape_json_str(&key));
                }
                let comma = if ci + 1 < total_cmds { "," } else { "" };
                let _ = writeln!(out, "]{comma}");
            }
            out.push_str("  }");
        }
        out.push_str("\n}\n");
        out
    }
}

fn escape_json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = std::fmt::Write::write_fmt(&mut out, format_args!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

/// Returns Aegisub's default top-level menu layout (`src/libresrc/default_menu.json`).
#[must_use]
pub fn default_menus() -> Vec<MenuGroup> {
    vec![
        MenuGroup {
            title: "File",
            items: vec![
                MenuItem::Command("subtitle/new"),
                MenuItem::Command("subtitle/open"),
                MenuItem::Command("subtitle/open/charset"),
                MenuItem::Command("subtitle/open/video"),
                MenuItem::Command("subtitle/open/autosave"),
                MenuItem::Command("subtitle/save"),
                MenuItem::Command("subtitle/save/as"),
                MenuItem::Command("subtitle/export"),
                // (Recent submenu is populated dynamically by the UI shell)
                MenuItem::Separator,
                MenuItem::Command("subtitle/properties"),
                MenuItem::Command("subtitle/attachment"),
                MenuItem::Command("tool/fonts_collector"),
                MenuItem::Separator,
                MenuItem::Command("app/new_window"),
                MenuItem::Command("app/exit"),
            ],
        },
        MenuGroup {
            title: "Edit",
            items: vec![
                MenuItem::Command("edit/undo"),
                MenuItem::Command("edit/redo"),
                MenuItem::Separator,
                MenuItem::Command("edit/find"),
                MenuItem::Command("edit/find_replace"),
                MenuItem::Separator,
                MenuItem::Command("edit/normalize_tone_marks"),
                MenuItem::Command("edit/normalize_tone_marks_selection"),
                MenuItem::Separator,
                MenuItem::Command("hlouis/select_by_style_dialog"),
                MenuItem::Command("hlouis/select_by_style"),
                MenuItem::Command("hlouis/clean_whitespace"),
            ],
        },
        MenuGroup {
            title: "Subtitle",
            items: vec![
                MenuItem::Command("tool/styles_manager"),
                MenuItem::Command("tool/styling_assistant"),
                MenuItem::Command("tool/translation_assistant"),
                MenuItem::Command("tool/resample"),
                MenuItem::Separator,
                MenuItem::Command("edit/line/split/by_karaoke"),
                MenuItem::Command("subtitle/select/all"),
                MenuItem::Command("subtitle/select/visible"),
            ],
        },
        MenuGroup {
            title: "Timing",
            items: vec![
                MenuItem::Command("time/shift"),
                MenuItem::Command("tool/timing_processor"),
                MenuItem::Command("tool/kanji_timer"),
                MenuItem::Separator,
                MenuItem::Command("time/snap/start_video"),
                MenuItem::Command("time/snap/end_video"),
                MenuItem::Command("time/snap/scene"),
                MenuItem::Command("time/frame/current"),
                MenuItem::Separator,
                MenuItem::Command("time/continuous/start"),
                MenuItem::Command("time/continuous/end"),
                MenuItem::Command("timing/jump_to_next_speech"),
            ],
        },
        MenuGroup {
            title: "Video",
            items: vec![
                MenuItem::Command("video/play"),
                MenuItem::Command("video/frame/prev"),
                MenuItem::Command("video/frame/next"),
                MenuItem::Command("video/frame/prev/keyframe"),
                MenuItem::Command("video/frame/next/keyframe"),
            ],
        },
        MenuGroup {
            title: "Audio",
            items: vec![
                MenuItem::Command("audio/play/selection"),
                MenuItem::Command("audio/commit"),
                MenuItem::Command("audio/go_to"),
                MenuItem::Separator,
                MenuItem::Command("playback/speed_up"),
                MenuItem::Command("playback/speed_down"),
                MenuItem::Command("playback/speed_reset"),
                MenuItem::Separator,
                MenuItem::Command("audio/equalizer"),
            ],
        },
        MenuGroup {
            title: "View",
            items: vec![MenuItem::Command("app/options")],
        },
    ]
}

#[derive(Default)]
struct FastFtlHasher {
    hash: u64,
}

impl FastFtlHasher {
    const K: u64 = 0x517c_c1b7_2722_0a95;

    #[inline]
    const fn mix(&mut self, word: u64) {
        self.hash = (self.hash.rotate_left(5) ^ word).wrapping_mul(Self::K);
    }
}

impl Hasher for FastFtlHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.hash
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.mix(u64::from(b));
        }
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.mix(i as u64);
    }
}

type FastFtlMap = HashMap<&'static str, &'static str, BuildHasherDefault<FastFtlHasher>>;

fn parse_ftl_map(src: &'static str) -> FastFtlMap {
    let mut map = FastFtlMap::with_capacity_and_hasher(600, BuildHasherDefault::default());
    for raw_line in src.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let key = k.trim();
            let val = v.trim();
            if !key.is_empty() {
                map.insert(key, val);
            }
        }
    }
    map
}

/// Zero-copy localized command string lookup from embedded [`EN_FTL`] / [`VI_FTL`].
#[must_use]
pub fn ftl_get(key: &str, is_vi: bool) -> Option<&'static str> {
    static EN_MAP: OnceLock<FastFtlMap> = OnceLock::new();
    static VI_MAP: OnceLock<FastFtlMap> = OnceLock::new();
    let map = if is_vi {
        VI_MAP.get_or_init(|| parse_ftl_map(VI_FTL))
    } else {
        EN_MAP.get_or_init(|| parse_ftl_map(EN_FTL))
    };
    map.get(key).copied()
}

/// Returns Aegisub's default toolbar groups.
#[must_use]
pub fn default_toolbars() -> Vec<ToolbarGroup> {
    vec![
        ToolbarGroup {
            name: "main",
            commands: vec![
                "subtitle/new",
                "subtitle/open",
                "subtitle/save",
                "edit/undo",
                "edit/redo",
                "tool/styles_manager",
                "subtitle/properties",
                "app/options",
            ],
        },
        ToolbarGroup {
            name: "visual_tools",
            commands: vec![
                "tool/visual/cross",
                "tool/visual/drag",
                "tool/visual/rotatez",
                "tool/visual/rotatexy",
                "tool/visual/scale",
                "tool/visual/clip",
                "tool/visual/vector_clip",
            ],
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_timing_routes_have_localized_metadata_but_are_not_shortcut_actions() {
        let reg = CommandRegistry::new_default();
        for id in ["video/timecodes/open/recent", "video/keyframes/open/recent"] {
            let meta = reg
                .get(id)
                .expect("the selected menu row has a registered route");
            for is_vi in [false, true] {
                assert!(ftl_get(meta.ftl_name, is_vi).is_some_and(|s| !s.is_empty()));
                assert!(ftl_get(meta.ftl_help, is_vi).is_some_and(|s| !s.is_empty()));
            }
            assert!(!COMMANDS.iter().any(|cmd| cmd.id == id));
            // The shortcut importer uses the standalone map, not the metadata fallback.
            assert!(!commands_by_id().contains_key(id));
        }
    }

    #[test]
    fn registry_lookup_fallback_conflicts_and_ftl_completeness() {
        let mut reg = CommandRegistry::new_default();
        assert!(reg.get("time/snap/scene").is_some());
        assert!(reg.get("video/frame/next/keyframe").is_some());
        assert!(reg.get("playback/speed_up").is_some());
        assert!(reg.get("playback/speed_down").is_some());
        assert!(reg.get("playback/speed_reset").is_some());
        assert!(reg.get("audio/equalizer").is_some());

        // Context-specific lookup
        let space = KeyChord::from_parts(0, "Space").expect("space");
        assert_eq!(reg.lookup(HotkeyContext::Video, space), Some("video/play"));

        // Wave 2 playback speed hotkeys
        let speed_up_chord = KeyChord::from_parts(KeyChord::CTRL, "]").expect("ctrl+]");
        let speed_down_chord = KeyChord::from_parts(KeyChord::CTRL, "[").expect("ctrl+[");
        let speed_reset_chord = KeyChord::from_parts(KeyChord::CTRL, "0").expect("ctrl+0");
        assert_eq!(
            reg.lookup(HotkeyContext::SubtitleGrid, speed_up_chord),
            Some("playback/speed_up")
        );
        assert_eq!(
            reg.lookup(HotkeyContext::SubtitleGrid, speed_down_chord),
            Some("playback/speed_down")
        );
        assert_eq!(
            reg.lookup(HotkeyContext::SubtitleGrid, speed_reset_chord),
            Some("playback/speed_reset")
        );

        // Fallback to Default and Always
        let ctrl_s = KeyChord::from_parts(KeyChord::CTRL, "S").expect("ctrl+s");
        assert_eq!(
            reg.lookup(HotkeyContext::SubtitleGrid, ctrl_s),
            Some("subtitle/save")
        );

        // Conflict detection
        reg.bind(HotkeyContext::Video, space, "audio/play/selection");
        assert_eq!(reg.conflicts().len(), 1);

        // Every registered command's FTL keys exist in both EN_FTL and VI_FTL
        for cmd in COMMANDS {
            assert!(EN_FTL.contains(cmd.ftl_name), "missing EN {}", cmd.ftl_name);
            assert!(VI_FTL.contains(cmd.ftl_name), "missing VI {}", cmd.ftl_name);
            assert!(EN_FTL.contains(cmd.ftl_help), "missing EN {}", cmd.ftl_help);
            assert!(VI_FTL.contains(cmd.ftl_help), "missing VI {}", cmd.ftl_help);
            assert!(
                ftl_get(cmd.ftl_name, false).is_some(),
                "ftl_get EN {}",
                cmd.ftl_name
            );
            assert!(
                ftl_get(cmd.ftl_name, true).is_some(),
                "ftl_get VI {}",
                cmd.ftl_name
            );
        }
        assert_eq!(ftl_get("cmd-subtitle-save", false), Some("Save Subtitles"));
        assert_eq!(ftl_get("cmd-subtitle-save", true), Some("Lưu phụ đề"));
        assert!(default_menus().len() >= 5);
        assert!(default_toolbars().len() >= 2);
    }

    #[test]
    fn file_menu_matches_aegisub_3_5_1_order_and_hotkeys() {
        let reg = CommandRegistry::new_default();
        let menus = default_menus();
        let file_menu = menus
            .iter()
            .find(|g| g.title == "File")
            .expect("File menu group");
        let expected = vec![
            MenuItem::Command("subtitle/new"),
            MenuItem::Command("subtitle/open"),
            MenuItem::Command("subtitle/open/charset"),
            MenuItem::Command("subtitle/open/video"),
            MenuItem::Command("subtitle/open/autosave"),
            MenuItem::Command("subtitle/save"),
            MenuItem::Command("subtitle/save/as"),
            MenuItem::Command("subtitle/export"),
            MenuItem::Separator,
            MenuItem::Command("subtitle/properties"),
            MenuItem::Command("subtitle/attachment"),
            MenuItem::Command("tool/fonts_collector"),
            MenuItem::Separator,
            MenuItem::Command("app/new_window"),
            MenuItem::Command("app/exit"),
        ];
        assert_eq!(file_menu.items, expected);

        for item in &file_menu.items {
            if let MenuItem::Command(id) = item {
                assert!(reg.get(id).is_some(), "File menu command missing: {id}");
            }
        }

        let f2 = KeyChord::from_parts(0, "F2").expect("F2");
        assert_eq!(
            reg.lookup(HotkeyContext::Default, f2),
            Some("subtitle/save")
        );
    }

    #[test]
    fn all_aegisub_in_scope_commands_fixture_registered() {
        let reg = CommandRegistry::new_default();
        let fixture = include_str!("../tests/fixtures/aegisub_in_scope_commands.txt");
        let mut count = 0usize;
        for line in fixture.lines() {
            let id = line.trim();
            if id.is_empty() || id.starts_with('#') {
                continue;
            }
            assert!(
                reg.get(id).is_some(),
                "missing in-scope Aegisub command from fixture: {id}"
            );
            count += 1;
        }
        assert!(
            count >= 120,
            "expected >= 120 in-scope commands, got {count}"
        );
    }

    #[test]
    fn medusa_numpad_hotkey_json_import_conflicts_display_and_export() {
        let json = r#"{
            "Audio": {
                "audio/play/selection": [{"modifiers": [], "key": "KP_5"}],
                "audio/commit": [{"modifiers": [], "key": "KP_Enter"}],
                "audio/prev": [{"modifiers": ["Ctrl"], "key": "KP_4"}]
            },
            "Video": {
                "video/frame/next/keyframe": [{"modifiers": ["Alt"], "key": "Plus"}]
            },
            "Styling Assistant": {
                "edit/undo": [{"modifiers": ["Ctrl"], "key": "Z"}]
            }
        }"#;
        let mut reg = CommandRegistry::new_default();
        let count = reg.import_aegisub_hotkey_json(json).expect("import");
        assert!(
            count >= 4,
            "expected catalog commands to import too, got {count}"
        );

        let kp5 = KeyChord::from_parts(0, "KP_5").expect("KP_5");
        assert_eq!(kp5.display_en(), "Numpad 5");
        assert_eq!(kp5.display_vi(), "Phím số 5");
        assert_eq!(
            reg.lookup(HotkeyContext::Audio, kp5),
            Some("audio/play/selection")
        );

        // Regression: registered Aegisub commands outside `aegisub_config::CommandId`
        // (and named punctuation keys like `Plus`) must import into the registry.
        let alt_plus = KeyChord::from_parts(KeyChord::ALT, "+").expect("Alt++");
        assert_eq!(
            reg.lookup(HotkeyContext::Video, alt_plus),
            Some("video/frame/next/keyframe")
        );

        let ctrl_z = KeyChord::from_parts(KeyChord::CTRL, "Z").expect("Ctrl+Z");
        assert_eq!(
            reg.lookup(HotkeyContext::StylingAssistant, ctrl_z),
            Some("edit/undo")
        );

        // Verify export JSON contains both Audio and Styling Assistant sections.
        let exported = reg.export_aegisub_hotkeys_json();
        assert!(exported.contains("\"Audio\""));
        assert!(exported.contains("\"Styling Assistant\""));
    }

    #[test]
    fn default_hotkeys_match_owner_fixture_and_space_bindings() {
        let fixture = include_str!("../../aegisub-config/tests/fixtures/hotkey.json");
        let parsed = aegisub_config::import_hotkey_json(fixture).expect("parse owner hotkey.json");
        let reg = CommandRegistry::new_default();

        for (ctx_name, entries) in &parsed.by_context {
            let ctx = HotkeyContext::from_aegisub_name(ctx_name)
                .unwrap_or_else(|| panic!("unknown context {ctx_name}"));
            for entry in entries {
                if reg.get(&entry.aegisub_name).is_none() {
                    continue;
                }
                for combo in &entry.combos {
                    let chord = KeyChord::from_aegisub(&combo.modifiers, &combo.key)
                        .unwrap_or_else(|| panic!("invalid combo {combo:?}"));
                    // W18-UI-13: Subtitle Grid Ctrl+D intentionally binds `edit/line/split/before`
                    // (matching owner workflow) instead of stock Aegisub's `edit/line/duplicate`.
                    if ctx == HotkeyContext::SubtitleGrid
                        && entry.aegisub_name == "edit/line/duplicate"
                        && chord == KeyChord::from_code(KeyChord::CTRL, u16::from(b'D'))
                    {
                        assert_eq!(
                            reg.lookup_in_context(ctx, chord),
                            Some("edit/line/split/before")
                        );
                        continue;
                    }
                    assert_eq!(
                        reg.lookup_in_context(ctx, chord),
                        Some(entry.aegisub_name.as_str()),
                        "default binding mismatch for {ctx_name} {combo:?}"
                    );
                }
            }
        }

        // Audio context: audio/play/selection = S and Space.
        let s = KeyChord::from_parts(0, "S").expect("S");
        let space = KeyChord::from_parts(0, "Space").expect("Space");
        assert_eq!(
            reg.lookup_in_context(HotkeyContext::Audio, s),
            Some("audio/play/selection")
        );
        assert_eq!(
            reg.lookup_in_context(HotkeyContext::Audio, space),
            Some("audio/play/selection")
        );

        // Default context: video/focus_seek = Ctrl-Space.
        let ctrl_space = KeyChord::from_parts(KeyChord::CTRL, "Space").expect("Ctrl+Space");
        assert_eq!(
            reg.lookup_in_context(HotkeyContext::Default, ctrl_space),
            Some("video/focus_seek")
        );
    }

    #[test]
    fn always_precedence_import_count_json_escape_chord_validation_and_conflict_dedup() {
        let mut reg = CommandRegistry::new_default();
        let ctrl_f = KeyChord::from_parts(KeyChord::CTRL, "F").expect("Ctrl+F");
        reg.bind(HotkeyContext::Always, ctrl_f, "cmd/always");
        reg.bind(HotkeyContext::SubtitleGrid, ctrl_f, "cmd/grid");
        assert_eq!(
            reg.lookup(HotkeyContext::SubtitleGrid, ctrl_f),
            Some("cmd/always")
        );

        // Unknown modifier and control-byte key rejected; high modifier bits masked.
        assert!(KeyChord::from_aegisub(&["Meta".into()], "S").is_none());
        assert!(KeyChord::from_parts(0, "\n").is_none());
        assert_eq!(
            KeyChord::from_parts(0xFF, "S"),
            KeyChord::from_parts(KeyChord::CTRL | KeyChord::SHIFT | KeyChord::ALT, "S")
        );

        // Export escapes backslash and quote cleanly.
        reg.bind(
            HotkeyContext::Video,
            KeyChord::from_parts(0, "\\").expect("bs"),
            "cmd/bs",
        );
        reg.bind(
            HotkeyContext::Video,
            KeyChord::from_parts(0, "\"").expect("q"),
            "cmd/q",
        );
        let exported = reg.export_aegisub_hotkeys_json();
        assert!(exported.contains("\"key\": \"\\\\\""));
        assert!(exported.contains("\"key\": \"\\\"\""));

        // Conflict deduplication on repeated rebinds.
        let mut r2 = CommandRegistry::new_default();
        let k = KeyChord::from_parts(KeyChord::ALT, "Z").expect("Alt+Z");
        r2.bind(HotkeyContext::Video, k, "a");
        r2.bind(HotkeyContext::Video, k, "b");
        r2.bind(HotkeyContext::Video, k, "c");
        r2.bind(HotkeyContext::Video, k, "a");
        let matching: Vec<_> = r2.conflicts().iter().filter(|c| c.chord == k).collect();
        assert_eq!(matching.len(), 1);
        assert_eq!(matching[0].commands, vec!["a", "b", "c"]);
    }

    #[test]
    fn aegisub_import_canonicalizes_aliases_and_named_punctuation_keys() {
        let json = r#"{
            "Default": {
                "subtitle/save_as": [{"modifiers": ["Ctrl"], "key": "Semicolon"}],
                "tool/style_manager": [{"modifiers": ["Alt"], "key": "BracketLeft"}],
                "playback/speed_up": [{"modifiers": ["Ctrl"], "key": "BracketRight"}],
                "video/jump": [{"modifiers": ["Alt"], "key": "Grave"}],
                "edit/undo": [{"modifiers": ["Alt"], "key": "Apostrophe"}]
            }
        }"#;
        let mut reg = CommandRegistry::new_default();
        let count = reg.import_aegisub_hotkey_json(json).expect("import");
        assert_eq!(count, 5);
        assert_eq!(
            reg.lookup(
                HotkeyContext::Default,
                KeyChord::from_parts(KeyChord::CTRL, ";").expect(";")
            ),
            Some("subtitle/save/as")
        );
        assert_eq!(
            reg.lookup(
                HotkeyContext::Default,
                KeyChord::from_parts(KeyChord::ALT, "[").expect("[")
            ),
            Some("tool/styles_manager")
        );
        assert_eq!(
            reg.lookup(
                HotkeyContext::Default,
                KeyChord::from_parts(KeyChord::CTRL, "]").expect("]")
            ),
            Some("playback/speed_up")
        );
        assert_eq!(
            reg.lookup(
                HotkeyContext::Default,
                KeyChord::from_parts(KeyChord::ALT, "`").expect("`")
            ),
            Some("video/jump")
        );
        assert_eq!(
            reg.lookup(
                HotkeyContext::Default,
                KeyChord::from_parts(KeyChord::ALT, "'").expect("'")
            ),
            Some("edit/undo")
        );
    }

    #[test]
    fn fresh_profile_default_audio_and_numpad_hotkeys() {
        let reg = CommandRegistry::new_default();

        let kp5 = KeyChord::from_parts(0, "KP_5").expect("KP_5");
        for ctx in [
            HotkeyContext::Always,
            HotkeyContext::Audio,
            HotkeyContext::SubtitleGrid,
            HotkeyContext::Video,
        ] {
            assert_eq!(reg.lookup(ctx, kp5), Some("audio/play/selection"));
        }

        let always_numpad = [
            ("KP_Enter", "audio/commit"),
            ("KP_1", "audio/play/selection/before"),
            ("KP_3", "audio/play/selection/after"),
            ("KP_8", "audio/stop"),
            ("KP_7", "time/length/decrease"),
            ("KP_9", "time/length/increase"),
            ("KP_2", "time/next"),
            ("KP_0", "time/prev"),
        ];
        for (key, expected_cmd) in always_numpad {
            let chord = KeyChord::from_parts(0, key).unwrap_or_else(|| panic!("bad key {key}"));
            assert_eq!(reg.lookup(HotkeyContext::Always, chord), Some(expected_cmd));
            assert_eq!(reg.lookup(HotkeyContext::Audio, chord), Some(expected_cmd));
        }

        let audio_keys = [
            ("S", "audio/play/selection"),
            ("Space", "audio/play/selection"),
            ("5", "audio/play/selection"),
            ("R", "audio/play/line"),
            ("Q", "audio/play/selection/before"),
            ("W", "audio/play/selection/after"),
            ("E", "audio/play/selection/begin"),
            ("D", "audio/play/selection/end"),
            ("T", "audio/play/to_end"),
            ("H", "audio/stop"),
            ("G", "audio/commit"),
            ("Return", "audio/commit"),
            ("A", "audio/go_to"),
        ];
        for (key, expected_cmd) in audio_keys {
            let chord = KeyChord::from_parts(0, key).unwrap_or_else(|| panic!("bad key {key}"));
            assert_eq!(
                reg.lookup_in_context(HotkeyContext::Audio, chord),
                Some(expected_cmd)
            );
        }
    }

    #[test]
    fn ctrl_f_f3_and_ctrl_h_are_separated_cleanly() {
        let reg = CommandRegistry::new_default();
        let ctrl_f = KeyChord::from_parts(KeyChord::CTRL, "F").expect("Ctrl+F");
        let ctrl_h = KeyChord::from_parts(KeyChord::CTRL, "H").expect("Ctrl+H");
        let f3 = KeyChord::from_parts(0, "F3").expect("F3");

        for ctx in [
            HotkeyContext::Default,
            HotkeyContext::SubtitleGrid,
            HotkeyContext::SubtitleEditBox,
            HotkeyContext::Video,
            HotkeyContext::Audio,
        ] {
            assert_eq!(reg.lookup(ctx, ctrl_f), Some("edit/find"), "ctx={ctx:?}");
            assert_eq!(reg.lookup(ctx, f3), Some("edit/find_next"), "ctx={ctx:?}");
            assert_eq!(
                reg.lookup(ctx, ctrl_h),
                Some("edit/find_replace"),
                "ctx={ctx:?}"
            );
        }
        assert!(reg.get("tool/styling_assistant").is_some());
        assert!(reg.get("tool/translation_assistant").is_some());
        assert!(reg.get("tool/kanji_timer").is_some());

        let alt_o = KeyChord::from_parts(KeyChord::ALT, "O").expect("Alt+O");
        assert_eq!(
            reg.lookup(HotkeyContext::Default, alt_o),
            Some("app/options")
        );
        assert_eq!(reg.conflicts(), []);
    }

    #[test]
    fn rebind_overwrites_chord_and_prunes_stale_conflicts() {
        let mut reg = CommandRegistry::new_default();
        let k = KeyChord::from_parts(KeyChord::ALT, "Z").expect("Alt+Z");
        reg.bind(HotkeyContext::Video, k, "cmd/a");
        reg.bind(HotkeyContext::Video, k, "cmd/b");
        assert!(
            reg.conflicts()
                .iter()
                .any(|c| c.context == HotkeyContext::Video && c.chord == k)
        );
        reg.rebind(HotkeyContext::Video, k, "cmd/c");
        assert_eq!(
            reg.lookup_in_context(HotkeyContext::Video, k),
            Some("cmd/c")
        );
        assert!(
            !reg.conflicts()
                .iter()
                .any(|c| c.context == HotkeyContext::Video && c.chord == k)
        );
    }

    #[test]
    fn default_query_and_per_command_reset_restore_exact_defaults() {
        let mut reg = CommandRegistry::new_default();
        assert!(!reg.is_command_customized(HotkeyContext::Always, "subtitle/save"));
        let def_chords = reg.default_chords_for_command(HotkeyContext::Always, "subtitle/save");
        assert!(def_chords.contains(&KeyChord::from_parts(KeyChord::CTRL, "S").expect("Ctrl+S")));
        let all_defaults = reg.all_default_chords_for_command("subtitle/save");
        assert_ne!(all_defaults, Vec::new());

        let custom =
            KeyChord::from_parts(KeyChord::CTRL | KeyChord::ALT, "F8").expect("Ctrl+Alt+F8");
        reg.rebind(HotkeyContext::Always, custom, "subtitle/save");
        assert!(reg.is_command_customized(HotkeyContext::Always, "subtitle/save"));
        assert!(
            reg.current_chords_for_command(HotkeyContext::Always, "subtitle/save")
                .contains(&custom)
        );

        assert!(reg.reset_command_to_default(HotkeyContext::Always, "subtitle/save"));
        assert!(!reg.is_command_customized(HotkeyContext::Always, "subtitle/save"));
        assert_eq!(
            reg.current_chords_for_command(HotkeyContext::Always, "subtitle/save"),
            def_chords
        );
        assert!(!reg.reset_command_to_default(HotkeyContext::Always, "subtitle/save"));
    }

    #[test]
    fn replace_from_aegisub_hotkey_json_with_zero_valid_bindings_clears_effective_defaults() {
        let mut reg = CommandRegistry::new_default();
        let ctrl_s = KeyChord::from_parts(KeyChord::CTRL, "S").expect("Ctrl+S");
        assert_eq!(
            reg.lookup(HotkeyContext::Always, ctrl_s),
            Some("subtitle/save")
        );

        let count = reg
            .replace_from_aegisub_hotkey_json(
                r#"{"Default":{"unknown/cmd":[{"modifiers":["Ctrl"],"key":"S"}]}}"#,
            )
            .expect("valid json");
        assert_eq!(count, 0);
        assert_eq!(
            reg.lookup(HotkeyContext::Always, ctrl_s),
            None,
            "0-binding replacement must clear custom_effective rather than resurrecting defaults"
        );
        assert!(
            reg.get("audio/commit/prev").is_some(),
            "audio/commit/prev must be registered in COMMANDS"
        );
    }

    #[test]
    fn w14_6b_ui_126_and_158_live_commands_registered_and_bindings_hash_order_invariant() {
        let mut a = CommandRegistry::new_default();
        assert_eq!(a.custom_bindings_hash(), 0);
        let k1 = KeyChord::from_parts(KeyChord::ALT, "F6").expect("Alt+F6");
        let k2 = KeyChord::from_parts(KeyChord::ALT, "F7").expect("Alt+F7");
        a.rebind(HotkeyContext::SubtitleGrid, k1, "subtitle/save");
        a.rebind(HotkeyContext::Video, k2, "video/play");
        assert_ne!(a.custom_bindings_hash(), 0);

        let mut b = CommandRegistry::new_default();
        b.rebind(HotkeyContext::Video, k2, "video/play");
        b.rebind(HotkeyContext::SubtitleGrid, k1, "subtitle/save");
        assert_eq!(a.custom_bindings_hash(), b.custom_bindings_hash());

        assert!(b.unbind(HotkeyContext::Video, k2));
        assert_ne!(a.custom_bindings_hash(), b.custom_bindings_hash());
        b.reset_to_defaults();
        assert_eq!(b.custom_bindings_hash(), 0);

        for id in [
            "app/hotkeys",
            "tool/style_editor",
            "video/details",
            "video/ycbcr_check",
            "subtitle/sort/dialog",
            "video/keyframes/open",
            "video/keyframes/save",
            "video/keyframes/close",
            "video/timecodes/open",
            "video/timecodes/save",
            "video/timecodes/close",
        ] {
            assert!(a.get(id).is_some(), "missing command `{id}`");
        }
    }

    #[test]
    fn w16_smart_insert_command_and_aegisub_hotkey_conflict_scanner() {
        let mut reg = CommandRegistry::new_default();
        let meta = reg
            .get("subtitle/insert/after/smart")
            .expect("subtitle/insert/after/smart registered");
        assert_eq!(meta.ftl_name, "cmd-sub-insert-after-smart");
        assert_eq!(meta.ftl_help, "cmd-sub-insert-after-smart-help");
        assert_eq!(
            ftl_get("cmd-sub-insert-after-smart", false),
            Some("Insert (smart timing)")
        );
        assert_eq!(
            ftl_get("cmd-sub-insert-after-smart", true),
            Some("Chèn dòng (canh giờ thông minh)")
        );

        // Stock Aegisub fixture has only the intentional W18-UI-13 `Ctrl+D` difference on
        // Subtitle Grid (`edit/line/split/before` vs stock `edit/line/duplicate`).
        let stock = include_str!("../../aegisub-config/tests/fixtures/hotkey.json");
        let stock_conflicts = reg
            .scan_aegisub_hotkey_conflicts(stock)
            .expect("scan stock fixture");
        assert_eq!(
            stock_conflicts,
            vec![(
                "Subtitle Grid".to_owned(),
                "Ctrl+D".to_owned(),
                "edit/line/duplicate".to_owned(),
                "edit/line/split/before".to_owned(),
            )],
            "unexpected conflict in stock fixture: {stock_conflicts:?}"
        );

        // Conflicting Aegisub hotkeys vs HLouis-exclusive & overlapping contexts + 1 clean binding.
        let raw = r#"{
            "Default": {
                "time/snap/scene": [{"modifiers": ["Ctrl", "Alt"], "key": "K"}],
                "subtitle/insert/after/smart": [{"modifiers": ["Ctrl", "Alt"], "key": "F9"}]
            },
            "Subtitle Grid": {
                "edit/line/duplicate": [{"modifiers": ["Ctrl"], "key": "BracketRight"}]
            },
            "Always": {
                "audio/stop": [{"modifiers": [], "key": "Space"}]
            }
        }"#;
        let conflicts = reg.scan_aegisub_hotkey_conflicts(raw).expect("scan raw");
        assert_eq!(conflicts.len(), 3, "conflicts={conflicts:?}");
        assert!(conflicts.iter().any(|(ctx, chord, aeg, hl)| {
            ctx == "Default"
                && chord == "Ctrl+Alt+K"
                && aeg == "time/snap/scene"
                && hl == "view/filter/cycle"
        }));
        assert!(conflicts.iter().any(|(ctx, chord, aeg, hl)| {
            ctx == "Subtitle Grid"
                && chord == "Ctrl+]"
                && aeg == "edit/line/duplicate"
                && hl == "playback/speed_up"
        }));
        assert!(conflicts.iter().any(|(ctx, chord, aeg, hl)| {
            ctx == "Always"
                && chord == "Space"
                && aeg == "audio/stop"
                && (hl == "video/play" || hl == "audio/play/selection")
        }));

        // Skip-conflicts import preserves all HLouis bindings and applies only the clean binding.
        let applied = reg
            .import_aegisub_hotkey_json_skip_conflicts(raw)
            .expect("skip conflicts import");
        assert_eq!(applied, 1);
        assert_eq!(
            reg.lookup(
                HotkeyContext::Default,
                KeyChord::from_parts(KeyChord::CTRL | KeyChord::ALT, "K").expect("chord")
            ),
            Some("view/filter/cycle")
        );
        assert_eq!(
            reg.lookup(
                HotkeyContext::SubtitleGrid,
                KeyChord::from_parts(KeyChord::CTRL, "]").expect("chord")
            ),
            Some("playback/speed_up")
        );
        assert_eq!(
            reg.lookup(
                HotkeyContext::Default,
                KeyChord::from_parts(KeyChord::CTRL | KeyChord::ALT, "F9").expect("chord")
            ),
            Some("subtitle/insert/after/smart")
        );
    }

    #[test]
    fn import_aegisub_split_after_maps_to_after() {
        let raw = r#"{
            "Default": {
                "edit/line/split/before": [{"modifiers": ["Ctrl", "Alt"], "key": "B"}],
                "edit/line/split/after": [{"modifiers": ["Ctrl", "Alt"], "key": "A"}],
                "edit/line/split/video": [{"modifiers": ["Ctrl", "Alt"], "key": "V"}]
            }
        }"#;
        let mut reg = CommandRegistry::new_default();
        let count = reg
            .import_aegisub_hotkey_json(raw)
            .expect("import split cmds");
        assert_eq!(count, 3);

        let k_before = KeyChord::from_parts(KeyChord::CTRL | KeyChord::ALT, "B").expect("before");
        let k_after = KeyChord::from_parts(KeyChord::CTRL | KeyChord::ALT, "A").expect("after");
        let k_video = KeyChord::from_parts(KeyChord::CTRL | KeyChord::ALT, "V").expect("video");

        assert_eq!(
            reg.lookup(HotkeyContext::Default, k_before),
            Some("edit/line/split/before")
        );
        assert_eq!(
            reg.lookup(HotkeyContext::Default, k_after),
            Some("edit/line/split/after")
        );
        assert_eq!(
            reg.lookup(HotkeyContext::Default, k_video),
            Some("edit/line/split/video")
        );

        let before_meta = reg.get("edit/line/split/before").expect("before meta");
        let after_meta = reg.get("edit/line/split/after").expect("after meta");
        assert_eq!(before_meta.ftl_name, "cmd-edit-line-split-before");
        assert_eq!(after_meta.ftl_name, "cmd-edit-line-split-after");
        assert!(ftl_get(before_meta.ftl_name, false).is_some());
        assert!(ftl_get(after_meta.ftl_name, true).is_some());
    }

    #[test]
    fn h05_20_cycle_tag_hiding_command_unified_and_aliased() {
        let reg = CommandRegistry::new_default();
        assert!(
            reg.get("grid/tag_cycle_hiding").is_some(),
            "canonical command grid/tag_cycle_hiding must exist"
        );
        assert!(
            reg.get("grid/tags/cycle").is_none(),
            "alias grid/tags/cycle must not create duplicate catalog entry"
        );
        assert_eq!(
            canonicalize_command_id("grid/tags/cycle"),
            "grid/tag_cycle_hiding"
        );
        assert_eq!(
            COMMANDS
                .iter()
                .filter(|c| c.id == "grid/tag_cycle_hiding" || c.id == "grid/tags/cycle")
                .count(),
            1
        );
        let raw = r#"{
            "Always": {
                "grid/tags/cycle": [{"modifiers": ["Ctrl", "Alt"], "key": "T"}]
            }
        }"#;
        let mut custom = CommandRegistry::new_default();
        assert_eq!(custom.import_aegisub_hotkey_json(raw).expect("import"), 1);
        let chord = KeyChord::from_parts(KeyChord::CTRL | KeyChord::ALT, "T").expect("chord");
        assert_eq!(
            custom.lookup(HotkeyContext::Always, chord),
            Some("grid/tag_cycle_hiding")
        );
    }

    #[test]
    fn w18_ui_13_grid_ctrl_d_and_ctrl_shift_d_bind_split_leaving_duplicate_unbound() {
        let reg = CommandRegistry::new_default();
        let ctrl_d = KeyChord::from_parts(KeyChord::CTRL, "D").expect("Ctrl+D");
        let ctrl_shift_d =
            KeyChord::from_parts(KeyChord::CTRL | KeyChord::SHIFT, "D").expect("Ctrl+Shift+D");
        let ctrl_shift_v =
            KeyChord::from_parts(KeyChord::CTRL | KeyChord::SHIFT, "V").expect("Ctrl+Shift+V");
        let ctrl_del = KeyChord::from_parts(KeyChord::CTRL, "Delete").expect("Ctrl+Delete");

        assert_eq!(
            reg.lookup_in_context(HotkeyContext::SubtitleGrid, ctrl_d),
            Some("edit/line/split/before")
        );
        assert_eq!(
            reg.lookup_in_context(HotkeyContext::SubtitleGrid, ctrl_shift_d),
            Some("edit/line/split/after")
        );
        assert_eq!(
            reg.all_default_chords_for_command("edit/line/duplicate"),
            [],
            "edit/line/duplicate must have no default shortcut"
        );
        assert_eq!(
            reg.lookup_in_context(HotkeyContext::SubtitleGrid, ctrl_shift_v),
            Some("edit/line/paste/over")
        );
        assert_eq!(
            reg.lookup_in_context(HotkeyContext::SubtitleGrid, ctrl_del),
            Some("edit/line/delete")
        );
    }
}

#[cfg(test)]
mod w19_n24_tests {
    use super::*;

    #[test]
    fn w19_n24_split_before_after_ftl_wording_describes_splitting_into_two_lines() {
        let en = include_str!("../locales/en.ftl");
        let vi = include_str!("../locales/vi.ftl");
        assert!(
            !en.contains("keeping the portion before") && !en.contains("keeping the portion after"),
            "en.ftl must not claim split-before/after discards half the line"
        );
        assert!(
            !vi.contains("giữ phần trước") && !vi.contains("giữ phần sau"),
            "vi.ftl must not claim split-before/after discards half the line"
        );
        assert!(en.contains("cmd-edit-line-split-before = Split lines before current frame"));
        assert!(en.contains("cmd-edit-line-split-after = Split lines after current frame"));
        assert!(vi.contains("cmd-edit-line-split-before = Tách dòng trước khung hình hiện tại"));
        assert!(vi.contains("cmd-edit-line-split-after = Tách dòng sau khung hình hiện tại"));
    }

    #[test]
    fn w19_n24_bind_detects_cross_context_always_shadowing_conflict() {
        let mut reg = CommandRegistry::new_default();
        let ctrl_d = KeyChord::from_parts(KeyChord::CTRL, "D").expect("Ctrl+D");
        assert_eq!(
            reg.lookup_in_context(HotkeyContext::SubtitleGrid, ctrl_d),
            Some("edit/line/split/before")
        );
        // Binding Ctrl+D in Always shadows SubtitleGrid's Ctrl+D -> must record a conflict
        reg.bind(HotkeyContext::Always, ctrl_d, "file/save");
        assert!(
            reg.conflicts().iter().any(|c| {
                c.chord == ctrl_d
                    && c.commands.iter().any(|id| id == "edit/line/split/before")
                    && c.commands.iter().any(|id| id == "file/save")
            }),
            "bind in Always must record cross-context conflict with SubtitleGrid Ctrl+D: {:?}",
            reg.conflicts()
        );
    }

    #[test]
    fn w24_host_commands_revert_and_vi_glossary() {
        let en = include_str!("../locales/en.ftl");
        let vi = include_str!("../locales/vi.ftl");

        // #10: cmd-edit-revert descriptions must describe whole-file reload, not active-line revert
        let en_help = ftl_get("cmd-edit-revert-help", false).expect("en revert help");
        assert!(
            !en_help.to_ascii_lowercase().contains("active line"),
            "EN cmd-edit-revert-help should describe file reload: {en_help}"
        );
        let vi_name = ftl_get("cmd-edit-revert", true).expect("vi revert name");
        let vi_help = ftl_get("cmd-edit-revert-help", true).expect("vi revert help");
        assert!(
            !vi_name.contains("dòng") && !vi_help.contains("dòng hiện tại"),
            "VI cmd-edit-revert* should describe whole-file reload: name={vi_name}, help={vi_help}"
        );

        // #L8: VI glossary unification across commands/locales/vi.ftl
        for forbidden in [
            "phụ đề thứ hai",
            "Phụ đề thứ hai",
            "nhóm gập",
            "Gộp dòng",
            "Ghép lại dòng",
            "Nhân bản",
            "(Smart timing)",
        ] {
            assert!(
                !vi.contains(forbidden),
                "commands vi.ftl still contains deprecated term `{forbidden}`"
            );
        }
        for line in vi.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if let Some((_, val)) = trimmed.split_once('=') {
                assert!(
                    !val.to_ascii_lowercase().contains("timecode"),
                    "commands vi.ftl value still contains untranslated `timecode`: {trimmed}"
                );
            }
        }
        assert!(en.contains("cmd-edit-revert ="));
    }
}
