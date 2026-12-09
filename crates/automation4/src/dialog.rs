//! Aegisub 3.5.1 `aegisub.dialog.display` types, Lua parser, and macro step state machine.

use std::collections::HashMap;
use std::fmt::Write as _;

use ass_core::ScriptFile;
use mlua::{Lua, MultiValue, Table, Value};

use crate::error::AutomationError;

const MAX_DIALOG_CONTROLS: usize = 4_096;
const MAX_DIALOG_ITEMS: usize = 16_384;
const MAX_TOTAL_DIALOG_ITEMS: usize = 65_536;
const MAX_DIALOG_BUTTONS: usize = 64;

/// Aegisub Automation 4 dialog control class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LuaControlClass {
    Label,
    Edit,
    IntEdit,
    FloatEdit,
    Textbox,
    Dropdown,
    Checkbox,
    Color,
    ColorAlpha,
    Alpha,
}

impl LuaControlClass {
    /// Parses Aegisub dialog control `class` string.
    pub fn parse(raw: &str) -> Result<Self, AutomationError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "label" => Ok(Self::Label),
            "edit" => Ok(Self::Edit),
            "intedit" => Ok(Self::IntEdit),
            "floatedit" => Ok(Self::FloatEdit),
            "textbox" => Ok(Self::Textbox),
            "dropdown" => Ok(Self::Dropdown),
            "checkbox" => Ok(Self::Checkbox),
            "color" => Ok(Self::Color),
            "coloralpha" => Ok(Self::ColorAlpha),
            "alpha" => Ok(Self::Alpha),
            other => Err(AutomationError::InvalidDialogSpec(format!(
                "unsupported control class '{other}'"
            ))),
        }
    }

    /// Canonical lowercase class name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Label => "label",
            Self::Edit => "edit",
            Self::IntEdit => "intedit",
            Self::FloatEdit => "floatedit",
            Self::Textbox => "textbox",
            Self::Dropdown => "dropdown",
            Self::Checkbox => "checkbox",
            Self::Color => "color",
            Self::ColorAlpha => "coloralpha",
            Self::Alpha => "alpha",
        }
    }
}

/// Typed control value stored in `LuaDialogControl` and returned to Lua scripts.
#[derive(Debug, Clone, PartialEq)]
pub enum LuaDialogValue {
    None,
    Text(String),
    Int(i64),
    Float(f64),
    Bool(bool),
}

impl LuaDialogValue {
    /// Converts value into a Lua `Value`.
    pub fn to_lua(&self, lua: &Lua) -> mlua::Result<Value> {
        match self {
            Self::None => Ok(Value::Nil),
            Self::Text(s) => Ok(Value::String(lua.create_string(s)?)),
            Self::Int(i) => Ok(Value::Integer(*i)),
            Self::Float(f) => Ok(Value::Number(*f)),
            Self::Bool(b) => Ok(Value::Boolean(*b)),
        }
    }
}

/// Single grid control definition from Aegisub `aegisub.dialog.display(dialog_config)`.
#[derive(Debug, Clone, PartialEq)]
pub struct LuaDialogControl {
    pub class: LuaControlClass,
    pub name: Option<String>,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub label: String,
    pub hint: Option<String>,
    pub value: LuaDialogValue,
    pub min_int: Option<i64>,
    pub max_int: Option<i64>,
    pub min_float: Option<f64>,
    pub max_float: Option<f64>,
    pub step: Option<f64>,
    pub items: Vec<String>,
}

/// Button definition in an Automation 4 modal dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LuaDialogButton {
    /// Raw label passed by Lua (returned verbatim unless mapped as cancel/close).
    pub raw_label: String,
    /// Display text with Aegisub `&` mnemonic marker stripped cleanly.
    pub display_label: String,
    /// Optional symbolic role from `button_ids` (`"ok"`, `"cancel"`, `"close"`, etc.).
    pub role: Option<String>,
    /// True if pressing this button should behave as dialogue cancellation (`false`).
    pub is_cancel: bool,
    /// True if Enter key activates this button.
    pub is_default: bool,
}

/// Complete modal dialog description emitted by `aegisub.dialog.display`.
#[derive(Debug, Clone, PartialEq)]
pub struct LuaDialogSpec {
    pub title: String,
    pub controls: Vec<LuaDialogControl>,
    pub buttons: Vec<LuaDialogButton>,
    pub custom_buttons_provided: bool,
}

/// User submission returned to resume a yielded Lua macro coroutine.
#[derive(Debug, Clone, PartialEq)]
pub struct LuaDialogResult {
    /// Pressed button label, or `None` for Esc / `[X]` / cancel button.
    pub pressed_button: Option<String>,
    /// Keyed control values matching `control.name`.
    pub values: HashMap<String, LuaDialogValue>,
}

/// Log severity emitted by `aegisub.log` / `aegisub.debug.out`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacroLogLevel {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
}

/// Single log line recorded during Lua script execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacroLogEntry {
    pub level: MacroLogLevel,
    pub message: String,
}

/// Final outcome produced when a macro completes without cancelling.
#[derive(Debug, Clone, PartialEq)]
pub struct MacroOutcome {
    pub macro_id: String,
    pub macro_name: String,
    pub script: ScriptFile,
    /// Updated 0-based event selection if the macro returned `selected_lines`.
    pub selected_events: Option<Vec<usize>>,
    /// Updated 0-based active event if the macro returned `active_line`.
    pub active_event: Option<usize>,
    pub logs: Vec<MacroLogEntry>,
    pub progress_title: Option<String>,
    pub progress_task: Option<String>,
    pub summary: String,
}

/// Step result returned by coroutine execution (`start_macro` / `resume_dialog`).
#[derive(Debug, Clone, PartialEq)]
pub enum MacroStep {
    /// Macro called `aegisub.dialog.display(...)` and awaits user UI input.
    ShowDialog(LuaDialogSpec),
    /// Macro finished cleanly; `script` contains any atomic subtitle changes.
    Finished(Box<MacroOutcome>),
    /// Macro called `aegisub.cancel()`, clicked Cancel/`[X]`, or was aborted cleanly.
    Cancelled { logs: Vec<MacroLogEntry> },
}

/// Strips Aegisub `&` mnemonic markers (`&Apply` -> `Apply`, `&&` -> `&`).
#[must_use]
pub fn strip_mnemonic_ampersand(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '&' {
            if chars.peek() == Some(&'&') {
                out.push('&');
                let _ = chars.next();
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Parses `#RRGGBB` / `#RRGGBBAA` / `&HBBGGRR&` / `&HAABBGGRR&` color string into RGBA bytes.
#[must_use]
pub fn parse_lua_color_rgba(raw: &str) -> [u8; 4] {
    let s = raw.trim();
    if let Some(hex) = s.strip_prefix('#') {
        let b = hex.as_bytes();
        if hex.is_ascii()
            && b.len() == 6
            && let (Ok(r), Ok(g), Ok(bl)) = (
                u8::from_str_radix(&hex[0..2], 16),
                u8::from_str_radix(&hex[2..4], 16),
                u8::from_str_radix(&hex[4..6], 16),
            )
        {
            return [r, g, bl, 0];
        }
        if hex.is_ascii()
            && b.len() == 8
            && let (Ok(r), Ok(g), Ok(bl), Ok(a)) = (
                u8::from_str_radix(&hex[0..2], 16),
                u8::from_str_radix(&hex[2..4], 16),
                u8::from_str_radix(&hex[4..6], 16),
                u8::from_str_radix(&hex[6..8], 16),
            )
        {
            return [r, g, bl, a];
        }
    }
    let clean = s
        .strip_prefix("&H")
        .or_else(|| s.strip_prefix("&h"))
        .unwrap_or(s)
        .trim_end_matches('&');
    if clean.is_ascii()
        && clean.len() == 6
        && let (Ok(bl), Ok(g), Ok(r)) = (
            u8::from_str_radix(&clean[0..2], 16),
            u8::from_str_radix(&clean[2..4], 16),
            u8::from_str_radix(&clean[4..6], 16),
        )
    {
        return [r, g, bl, 0];
    }
    if clean.is_ascii()
        && clean.len() == 8
        && let (Ok(a), Ok(bl), Ok(g), Ok(r)) = (
            u8::from_str_radix(&clean[0..2], 16),
            u8::from_str_radix(&clean[2..4], 16),
            u8::from_str_radix(&clean[4..6], 16),
            u8::from_str_radix(&clean[6..8], 16),
        )
    {
        return [r, g, bl, a];
    }
    [255, 255, 255, 0]
}

/// Formats `[r, g, b, a]` back to Aegisub `#RRGGBB` / `#RRGGBBAA` / `#AA` strings.
#[must_use]
pub fn format_lua_color(rgba: [u8; 4], class: LuaControlClass) -> String {
    let mut out = String::with_capacity(9);
    match class {
        LuaControlClass::Color => {
            let _ = write!(out, "#{:02X}{:02X}{:02X}", rgba[0], rgba[1], rgba[2]);
        }
        LuaControlClass::ColorAlpha => {
            let _ = write!(
                out,
                "#{:02X}{:02X}{:02X}{:02X}",
                rgba[0], rgba[1], rgba[2], rgba[3]
            );
        }
        LuaControlClass::Alpha => {
            let _ = write!(out, "#{:02X}", rgba[3]);
        }
        _ => {}
    }
    out
}

/// Parses `#AA` / `&HAA&` alpha string into byte `0..=255`.
#[must_use]
pub fn parse_lua_alpha(raw: &str) -> u8 {
    let s = raw
        .trim()
        .trim_start_matches('#')
        .strip_prefix("&H")
        .or_else(|| raw.trim().strip_prefix("&h"))
        .unwrap_or_else(|| raw.trim().trim_start_matches('#'))
        .trim_end_matches('&');
    if s.len() >= 2
        && s.is_ascii()
        && let Ok(v) = u8::from_str_radix(&s[..2], 16)
    {
        return v;
    }
    0
}

fn lua_opt_string(tbl: &Table, key: &str) -> mlua::Result<Option<String>> {
    match tbl.get::<Value>(key)? {
        Value::Nil => Ok(None),
        Value::String(s) => Ok(Some(s.to_str()?.to_owned())),
        Value::Integer(i) => Ok(Some(i.to_string())),
        Value::Number(f) => Ok(Some(f.to_string())),
        Value::Boolean(b) => Ok(Some(b.to_string())),
        other => Err(mlua::Error::FromLuaConversionError {
            from: other.type_name(),
            to: format!("string for dialog field '{key}'"),
            message: Some("expected string or nil".to_owned()),
        }),
    }
}

fn lua_opt_i64(tbl: &Table, key: &str) -> mlua::Result<Option<i64>> {
    match tbl.get::<Value>(key)? {
        Value::Nil => Ok(None),
        Value::Integer(i) => Ok(Some(i)),
        Value::Number(f) if f.is_finite() =>
        {
            #[allow(clippy::cast_possible_truncation)]
            Ok(Some(f.round() as i64))
        }
        other => Err(mlua::Error::FromLuaConversionError {
            from: other.type_name(),
            to: format!("integer for dialog field '{key}'"),
            message: Some("expected number or nil".to_owned()),
        }),
    }
}

fn lua_opt_f64(tbl: &Table, key: &str) -> mlua::Result<Option<f64>> {
    match tbl.get::<Value>(key)? {
        Value::Nil => Ok(None),
        Value::Integer(i) => Ok(Some(i as f64)),
        Value::Number(f) => Ok(Some(f)),
        other => Err(mlua::Error::FromLuaConversionError {
            from: other.type_name(),
            to: format!("number for dialog field '{key}'"),
            message: Some("expected number or nil".to_owned()),
        }),
    }
}

fn clamp_i32(v: i64) -> i32 {
    #[allow(clippy::cast_possible_truncation)]
    {
        v.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
    }
}

fn parse_control_items(
    ctrl_tbl: &Table,
    total_items: &mut usize,
) -> Result<Vec<String>, AutomationError> {
    let mut items = Vec::new();
    if let Ok(Value::Table(items_tbl)) = ctrl_tbl.get::<Value>("items") {
        let len = items_tbl.raw_len();
        if len > MAX_DIALOG_ITEMS {
            return Err(AutomationError::InvalidDialogSpec(format!(
                "dialog dropdown item count {len} exceeds limit {MAX_DIALOG_ITEMS}"
            )));
        }
        if total_items.saturating_add(len) > MAX_TOTAL_DIALOG_ITEMS {
            return Err(AutomationError::InvalidDialogSpec(format!(
                "total dialog items across controls exceeds limit {MAX_TOTAL_DIALOG_ITEMS}"
            )));
        }
        *total_items += len;
        items.reserve(len.min(256));
        for idx in 1..=len {
            if let Ok(val) = items_tbl.raw_get::<Value>(idx) {
                match val {
                    Value::String(s) => items.push(s.to_str()?.to_owned()),
                    Value::Integer(i) => items.push(i.to_string()),
                    Value::Number(f) => items.push(f.to_string()),
                    _ => {}
                }
            }
        }
    }
    Ok(items)
}

fn parse_control_value(
    ctrl_tbl: &Table,
    class: LuaControlClass,
    min_int: Option<i64>,
    max_int: Option<i64>,
    min_float: Option<f64>,
    max_float: Option<f64>,
) -> mlua::Result<LuaDialogValue> {
    match class {
        LuaControlClass::Label => Ok(LuaDialogValue::None),
        LuaControlClass::Edit | LuaControlClass::Textbox => {
            let s = lua_opt_string(ctrl_tbl, "text")?
                .or(lua_opt_string(ctrl_tbl, "value")?)
                .unwrap_or_default();
            Ok(LuaDialogValue::Text(s))
        }
        LuaControlClass::IntEdit => {
            let mut v = lua_opt_i64(ctrl_tbl, "value")?.unwrap_or(0);
            if let Some(lo) = min_int {
                v = v.max(lo);
            }
            if let Some(hi) = max_int {
                v = v.min(hi);
            }
            Ok(LuaDialogValue::Int(v))
        }
        LuaControlClass::FloatEdit => {
            let mut v = lua_opt_f64(ctrl_tbl, "value")?.unwrap_or(0.0);
            if let Some(lo) = min_float {
                v = v.max(lo);
            }
            if let Some(hi) = max_float {
                v = v.min(hi);
            }
            Ok(LuaDialogValue::Float(v))
        }
        LuaControlClass::Dropdown => {
            let v = lua_opt_string(ctrl_tbl, "value")?.unwrap_or_default();
            Ok(LuaDialogValue::Text(v))
        }
        LuaControlClass::Checkbox => {
            let b = match ctrl_tbl.get::<Value>("value")? {
                Value::Boolean(b) => b,
                Value::Integer(i) => i != 0,
                _ => false,
            };
            Ok(LuaDialogValue::Bool(b))
        }
        LuaControlClass::Color => {
            let raw = lua_opt_string(ctrl_tbl, "value")?.unwrap_or_else(|| "#FFFFFF".to_owned());
            let rgba = parse_lua_color_rgba(&raw);
            Ok(LuaDialogValue::Text(format_lua_color(
                rgba,
                LuaControlClass::Color,
            )))
        }
        LuaControlClass::ColorAlpha => {
            let raw = lua_opt_string(ctrl_tbl, "value")?.unwrap_or_else(|| "#FFFFFF00".to_owned());
            let rgba = parse_lua_color_rgba(&raw);
            Ok(LuaDialogValue::Text(format_lua_color(
                rgba,
                LuaControlClass::ColorAlpha,
            )))
        }
        LuaControlClass::Alpha => {
            let raw = lua_opt_string(ctrl_tbl, "value")?.unwrap_or_else(|| "#00".to_owned());
            let a = parse_lua_alpha(&raw);
            Ok(LuaDialogValue::Text(format!("#{a:02X}")))
        }
    }
}

fn parse_control(
    ctrl_tbl: &Table,
    fallback_y: i32,
    total_items: &mut usize,
) -> Result<LuaDialogControl, AutomationError> {
    let class_str = lua_opt_string(ctrl_tbl, "class")?.ok_or_else(|| {
        AutomationError::InvalidDialogSpec("control missing 'class' field".to_owned())
    })?;
    let class = LuaControlClass::parse(&class_str)?;
    let name = lua_opt_string(ctrl_tbl, "name")?;
    let x = clamp_i32(lua_opt_i64(ctrl_tbl, "x")?.unwrap_or(0));
    let y = clamp_i32(lua_opt_i64(ctrl_tbl, "y")?.unwrap_or(i64::from(fallback_y)));
    let width = clamp_i32(lua_opt_i64(ctrl_tbl, "width")?.unwrap_or(1)).max(1);
    let height = clamp_i32(lua_opt_i64(ctrl_tbl, "height")?.unwrap_or(1)).max(1);
    let label = lua_opt_string(ctrl_tbl, "label")?.unwrap_or_default();
    let hint = lua_opt_string(ctrl_tbl, "hint")?;

    let items = parse_control_items(ctrl_tbl, total_items)?;
    let min_int = lua_opt_i64(ctrl_tbl, "min")?;
    let max_int = lua_opt_i64(ctrl_tbl, "max")?;
    let min_float = lua_opt_f64(ctrl_tbl, "min")?;
    let max_float = lua_opt_f64(ctrl_tbl, "max")?;
    let step = lua_opt_f64(ctrl_tbl, "step")?;
    let value = parse_control_value(ctrl_tbl, class, min_int, max_int, min_float, max_float)?;

    Ok(LuaDialogControl {
        class,
        name,
        x,
        y,
        width,
        height,
        label,
        hint,
        value,
        min_int,
        max_int,
        min_float,
        max_float,
        step,
        items,
    })
}

/// Parses `(dialog_config, buttons, button_ids)` yielded by `aegisub.dialog.display`.
#[allow(clippy::too_many_lines)]
pub(crate) fn parse_dialog_yield_args(
    title: String,
    cfg: Value,
    buttons_val: Value,
    button_ids_val: Value,
) -> Result<LuaDialogSpec, AutomationError> {
    let Value::Table(cfg_tbl) = cfg else {
        return Err(AutomationError::InvalidDialogSpec(
            "first argument to aegisub.dialog.display must be a table".to_owned(),
        ));
    };

    let len = cfg_tbl.raw_len();
    if len > MAX_DIALOG_CONTROLS {
        return Err(AutomationError::InvalidDialogSpec(format!(
            "dialog control count {len} exceeds limit {MAX_DIALOG_CONTROLS}"
        )));
    }
    let mut controls = Vec::with_capacity(len.min(256));
    let mut total_items = 0usize;
    for idx in 1..=len {
        let entry = cfg_tbl.raw_get::<Value>(idx)?;
        let Value::Table(ctrl_tbl) = entry else {
            return Err(AutomationError::InvalidDialogSpec(format!(
                "control #{idx} in dialog config must be a table"
            )));
        };
        let fallback_y = i32::try_from(idx.saturating_sub(1)).unwrap_or(i32::MAX);
        controls.push(parse_control(&ctrl_tbl, fallback_y, &mut total_items)?);
    }

    let mut role_by_label: HashMap<String, String> = HashMap::new();
    let mut cancel_label: Option<String> = None;
    let mut ok_label: Option<String> = None;

    if let Value::Table(ids_tbl) = button_ids_val {
        let mut pairs_seen = 0usize;
        for pair in ids_tbl.pairs::<Value, Value>() {
            pairs_seen += 1;
            if pairs_seen > MAX_DIALOG_BUTTONS {
                return Err(AutomationError::InvalidDialogSpec(format!(
                    "dialog button_ids entry count exceeds limit {MAX_DIALOG_BUTTONS}"
                )));
            }
            let (k, v) = pair?;
            if let (Value::String(ks), Value::String(vs)) = (k, v) {
                let role = ks.to_str()?.to_owned();
                let label = vs.to_str()?.to_owned();
                if role.eq_ignore_ascii_case("cancel") || role.eq_ignore_ascii_case("close") {
                    cancel_label = Some(label.clone());
                } else if role.eq_ignore_ascii_case("ok")
                    || role.eq_ignore_ascii_case("yes")
                    || role.eq_ignore_ascii_case("apply")
                {
                    ok_label = Some(label.clone());
                }
                role_by_label.insert(label, role);
            }
        }
    }

    let mut buttons = Vec::new();
    let mut custom_buttons_provided = false;
    if let Value::Table(btns_tbl) = buttons_val {
        let btn_len = btns_tbl.raw_len();
        if btn_len > MAX_DIALOG_BUTTONS {
            return Err(AutomationError::InvalidDialogSpec(format!(
                "dialog button count {btn_len} exceeds limit {MAX_DIALOG_BUTTONS}"
            )));
        }
        if btn_len > 0 {
            custom_buttons_provided = true;
            buttons.reserve(btn_len.min(16));
            for idx in 1..=btn_len {
                if let Value::String(s) = btns_tbl.raw_get::<Value>(idx)? {
                    let raw_label = s.to_str()?.to_owned();
                    let role = role_by_label.get(&raw_label).cloned();
                    let is_cancel = cancel_label.as_deref().is_some_and(|c| c == raw_label)
                        || role
                            .as_deref()
                            .is_some_and(|r| r == "cancel" || r == "close");
                    let is_default = ok_label.as_deref().is_some_and(|o| o == raw_label);
                    let display_label = strip_mnemonic_ampersand(&raw_label);
                    buttons.push(LuaDialogButton {
                        raw_label,
                        display_label,
                        role,
                        is_cancel,
                        is_default,
                    });
                }
            }
        }
    }

    if buttons.is_empty() {
        buttons.push(LuaDialogButton {
            raw_label: "OK".to_owned(),
            display_label: "OK".to_owned(),
            role: Some("ok".to_owned()),
            is_cancel: false,
            is_default: true,
        });
        buttons.push(LuaDialogButton {
            raw_label: "Cancel".to_owned(),
            display_label: "Cancel".to_owned(),
            role: Some("cancel".to_owned()),
            is_cancel: true,
            is_default: false,
        });
    } else if !buttons.iter().any(|b| b.is_default)
        && let Some(first_non_cancel) = buttons.iter_mut().find(|b| !b.is_cancel)
    {
        first_non_cancel.is_default = true;
    }

    Ok(LuaDialogSpec {
        title,
        controls,
        buttons,
        custom_buttons_provided,
    })
}

/// Encodes `(pressed_button, result_table)` to resume `coroutine.yield("__hlouis_dialog__", ...)`.
pub(crate) fn encode_dialog_resume(
    lua: &Lua,
    spec: &LuaDialogSpec,
    response: Option<&LuaDialogResult>,
) -> mlua::Result<MultiValue> {
    let mut mv = MultiValue::new();
    let res_tbl = lua.create_table_with_capacity(0, spec.controls.len())?;

    if let Some(resp) = response {
        for ctrl in &spec.controls {
            let Some(name) = &ctrl.name else {
                continue;
            };
            let val = resp.values.get(name).unwrap_or(&ctrl.value);
            res_tbl.raw_set(name.as_str(), val.to_lua(lua)?)?;
        }
        match &resp.pressed_button {
            None => mv.push_back(Value::Boolean(false)),
            Some(label) => {
                let matched = spec.buttons.iter().find(|b| b.raw_label == *label);
                if matched.is_some_and(|b| b.is_cancel) {
                    mv.push_back(Value::Boolean(false));
                } else if !spec.custom_buttons_provided {
                    mv.push_back(Value::Boolean(true));
                } else {
                    mv.push_back(Value::String(lua.create_string(label)?));
                }
            }
        }
    } else {
        for ctrl in &spec.controls {
            if let Some(name) = &ctrl.name {
                res_tbl.raw_set(name.as_str(), ctrl.value.to_lua(lua)?)?;
            }
        }
        mv.push_back(Value::Boolean(false));
    }

    mv.push_back(Value::Table(res_tbl));
    Ok(mv)
}
