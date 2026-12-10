use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use ass_core::{AssEvent, AssStyle};
use karaskel::{FuriganaEntry, KaraskelOutput, KaraskelSyllable, PreprocessedLine, ScriptMeta};
use mlua::{HookTriggers, Lua, MultiValue, Table, Value, Variadic, VmState};

use crate::lua_pattern::{KaraPatternRuntime, install_safe_string_patterns};
use crate::{EngineConfig, KaraError, LineControl, RetimeMode, VideoContext, apply_retime_ctl};

const MAX_STRING_REP_COUNT: i64 = 1_000_000;
const MAX_STRING_REP_BYTES: usize = 32 * 1024 * 1024;
const MAX_SAFE_TABLE_LEN: usize = 1_000_000;

const RECALL_HELPERS_LUA: &str = r#"
recall = setmetatable({}, {
    __call = function(t, name, default)
        if name ~= nil and t[name] ~= nil then
            return t[name]
        end
        return default
    end,
})

function remember(name, value, default)
    if value ~= nil then
        if name ~= nil then recall[name] = value end
        return value
    elseif default ~= nil then
        if name ~= nil then recall[name] = default end
        return default
    end
    return nil
end

function set_temp(name, value)
    if name ~= nil then
        tenv[name] = value
    end
    return ""
end
"#;

const STRING_EXT_LUA: &str = r#"
do
    local _match = string.match
    local _gmatch = string.gmatch
    local _type = type
    function string.trim(s)
        if _type(s) ~= "string" then return "" end
        return _match(s, "^%s*(.-)%s*$") or ""
    end
    function string.headtail(s)
        if _type(s) ~= "string" then return "", "" end
        local a, b = _match(s, "^%s*([^%s]+)%s*(.*)$")
        if a then return a, b end
        return "", ""
    end
    function string.words(s)
        if _type(s) ~= "string" then return function() return nil end end
        return _gmatch(s, "[^%s]+")
    end
end
"#;

const TABLE_EXT_LUA: &str = r#"
do
    local _type = type
    function table.copy(t)
        if _type(t) ~= "table" then return t end
        local out = {}
        for k, v in pairs(t) do
            out[k] = v
        end
        return out
    end
    function table.copy_deep(t, seen)
        if _type(t) ~= "table" then return t end
        seen = seen or {}
        if seen[t] then return seen[t] end
        local out = {}
        seen[t] = out
        for k, v in pairs(t) do
            local nk = _type(k) == "table" and table.copy_deep(k, seen) or k
            local nv = _type(v) == "table" and table.copy_deep(v, seen) or v
            out[nk] = nv
        end
        return out
    end
end
"#;

/// Pure-Lua Aegisub 3.5.1 `utils.lua` / `karaskel` helper definitions loaded lazily on first
/// access (`utils`, `karaskel`, `clamp`, `interpolate`, `ass_color`, etc.).
const UTILS_HELPERS_LUA: &str = r##"
local _floor = math.floor
local _ceil = math.ceil
local _format = string.format
local _match = string.match
local _tonumber = tonumber
local _type = type

function clamp(val, min, max)
    if val < min then
        return min
    elseif val > max then
        return max
    else
        return val
    end
end

math.trim = clamp

function interpolate(pct, min, max)
    if pct <= 0 then
        return min
    elseif pct >= 1 then
        return max
    else
        return pct * (max - min) + min
    end
end

function ass_color(r, g, b)
    r = _floor(clamp(r, 0, 255) + 0.5)
    g = _floor(clamp(g, 0, 255) + 0.5)
    b = _floor(clamp(b, 0, 255) + 0.5)
    return _format("&H%02X%02X%02X&", b, g, r)
end

function ass_alpha(a)
    a = _floor(clamp(a, 0, 255) + 0.5)
    return _format("&H%02X&", a)
end

function ass_style_color(r, g, b, a)
    r = _floor(clamp(r, 0, 255) + 0.5)
    g = _floor(clamp(g, 0, 255) + 0.5)
    b = _floor(clamp(b, 0, 255) + 0.5)
    a = _floor(clamp(a or 0, 0, 255) + 0.5)
    return _format("&H%02X%02X%02X%02X&", a, b, g, r)
end

local function extract_color(c)
    if _type(c) ~= "string" then
        return nil
    end
    local a, b, g, r = _match(c, "&[Hh](%x%x)(%x%x)(%x%x)(%x%x)&?")
    if r then
        return _tonumber(r, 16), _tonumber(g, 16), _tonumber(b, 16), _tonumber(a, 16)
    end
    local b6, g6, r6 = _match(c, "&[Hh](%x%x)(%x%x)(%x%x)&?")
    if r6 then
        return _tonumber(r6, 16), _tonumber(g6, 16), _tonumber(b6, 16), 0
    end
    local aa = _match(c, "&[Hh](%x%x)&?")
    if aa then
        return 0, 0, 0, _tonumber(aa, 16)
    end
    local hr, hg, hb, ha = _match(c, "#(%x%x)(%x%x)(%x%x)(%x%x)")
    if hr then
        return _tonumber(hr, 16), _tonumber(hg, 16), _tonumber(hb, 16), _tonumber(ha, 16)
    end
    local hr6, hg6, hb6 = _match(c, "#(%x%x)(%x%x)(%x%x)")
    if hr6 then
        return _tonumber(hr6, 16), _tonumber(hg6, 16), _tonumber(hb6, 16), 0
    end
    return nil
end

local function _parse_color(c)
    local r, g, b = extract_color(c)
    return r or 0, g or 0, b or 0
end

local function _parse_alpha(a)
    local _, _, _, aa = extract_color(a)
    return aa or 0
end

function interpolate_color(pct, color1, color2)
    local r1, g1, b1 = _parse_color(color1)
    local r2, g2, b2 = _parse_color(color2)
    return ass_color(
        interpolate(pct, r1, r2),
        interpolate(pct, g1, g2),
        interpolate(pct, b1, b2)
    )
end

function interpolate_alpha(pct, alpha1, alpha2)
    local a1 = _parse_alpha(alpha1)
    local a2 = _parse_alpha(alpha2)
    return ass_alpha(interpolate(pct, a1, a2))
end

local function _hsv_to_rgb(h, s, v)
    h = (h % 360) / 60
    s = clamp(s, 0, 1)
    v = clamp(v, 0, 1)
    local i = _floor(h)
    local f = h - i
    local p = v * (1 - s)
    local q = v * (1 - s * f)
    local t = v * (1 - s * (1 - f))
    local r, g, b
    if i == 0 then r, g, b = v, t, p
    elseif i == 1 then r, g, b = q, v, p
    elseif i == 2 then r, g, b = p, v, t
    elseif i == 3 then r, g, b = p, q, v
    elseif i == 4 then r, g, b = t, p, v
    else r, g, b = v, p, q
    end
    return _floor(r * 255 + 0.5), _floor(g * 255 + 0.5), _floor(b * 255 + 0.5)
end

local function _hsl_to_rgb(h, s, l)
    h = (h % 360) / 360
    s = clamp(s, 0, 1)
    l = clamp(l, 0, 1)
    if s == 0 then
        local g = _floor(l * 255 + 0.5)
        return g, g, g
    end
    local function hue2rgb(p, q, t)
        if t < 0 then t = t + 1 end
        if t > 1 then t = t - 1 end
        if t < 1/6 then return p + (q - p) * 6 * t end
        if t < 1/2 then return q end
        if t < 2/3 then return p + (q - p) * (2/3 - t) * 6 end
        return p
    end
    local q = l < 0.5 and (l * (1 + s)) or (l + s - l * s)
    local p = 2 * l - q
    local r = hue2rgb(p, q, h + 1/3)
    local g = hue2rgb(p, q, h)
    local b = hue2rgb(p, q, h - 1/3)
    return _floor(r * 255 + 0.5), _floor(g * 255 + 0.5), _floor(b * 255 + 0.5)
end

head_tail_split = string.headtail

utils = {
    clamp = clamp,
    round = function(x) return _floor(x + 0.5) end,
    interpolate = interpolate,
    interpolate_color = interpolate_color,
    interpolate_alpha = interpolate_alpha,
    ass_color = ass_color,
    ass_alpha = ass_alpha,
    ass_style_color = ass_style_color,
    extract_color = extract_color,
    alpha_from_style = function(sc)
        local _, _, _, a = extract_color(sc)
        return ass_alpha(a or 0)
    end,
    color_from_style = function(sc)
        local r, g, b = extract_color(sc)
        return ass_color(r or 0, g or 0, b or 0)
    end,
    HSV_to_RGB = _hsv_to_rgb,
    HSL_to_RGB = _hsl_to_rgb,
    copy = table.copy,
    copy_deep = table.copy_deep,
    headtail = string.headtail,
    trim = string.trim,
    words = string.words,
    frames = function(starts, ends, step)
        if _type(starts) ~= "number" or _type(ends) ~= "number" or _type(step) ~= "number"
            or not (step > 0) or not (starts < ends) or not ((ends - starts) < (1 / 0)) then
            return function() return nil end
        end
        local cur = starts
        local i = 0
        local n = _ceil((ends - starts) / step)
        return function()
            if not (cur < ends) then
                return nil
            end
            i = i + 1
            local s = cur
            local e = cur + step
            if e > ends then e = ends end
            cur = e
            return s, e, i, n
        end
    end,
}

karaskel = {
    headtail = string.headtail,
    preproc_line = function(_, _, l) return l end,
    collect_head = function() return meta end,
}
"##;

pub(crate) const SYL_FIELD_I: u32 = 1 << 0;
pub(crate) const SYL_FIELD_START_TIME: u32 = 1 << 1;
pub(crate) const SYL_FIELD_END_TIME: u32 = 1 << 2;
pub(crate) const SYL_FIELD_DURATION: u32 = 1 << 3;
pub(crate) const SYL_FIELD_MID_TIME: u32 = 1 << 4;
pub(crate) const SYL_FIELD_KDUR: u32 = 1 << 5;
pub(crate) const SYL_FIELD_TAG: u32 = 1 << 6;
pub(crate) const SYL_FIELD_INLINE_FX: u32 = 1 << 7;
pub(crate) const SYL_FIELD_LEFT: u32 = 1 << 8;
pub(crate) const SYL_FIELD_CENTER: u32 = 1 << 9;
pub(crate) const SYL_FIELD_RIGHT: u32 = 1 << 10;
pub(crate) const SYL_FIELD_WIDTH: u32 = 1 << 11;
pub(crate) const SYL_FIELD_HEIGHT: u32 = 1 << 12;
pub(crate) const SYL_FIELD_X: u32 = 1 << 13;
pub(crate) const SYL_FIELD_Y: u32 = 1 << 14;
pub(crate) const SYL_FIELD_TEXT: u32 = 1 << 15;
pub(crate) const SYL_FIELD_TEXT_STRIPPED: u32 = 1 << 16;
pub(crate) const SYL_FIELD_PRESPACE: u32 = 1 << 17;
pub(crate) const SYL_FIELD_POSTSPACE: u32 = 1 << 18;
pub(crate) const SYL_FIELD_TEXT_SPACESTRIPPED: u32 = 1 << 19;
pub(crate) const SYL_FIELD_HIGHLIGHTS: u32 = 1 << 20;
pub(crate) const SYL_FIELD_STYLE: u32 = 1 << 21;
pub(crate) const SYL_FIELD_ALL: u32 = (1 << 22) - 1;

/// Static Lua-table access summary used by the fast path to skip populating unreferenced
/// `line`/`orgline`/`syl`/`basesyl`/`char`/`kara`/`furi`/`styleref` fields when no dynamic
/// environment access is present.
#[derive(Debug, Clone, Copy)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct LuaTableUsage {
    pub(crate) need_line: bool,
    pub(crate) need_orgline: bool,
    pub(crate) need_basesyl: bool,
    pub(crate) need_char: bool,
    pub(crate) need_styleref: bool,
    pub(crate) need_line_kara: bool,
    pub(crate) need_line_furi: bool,
    pub(crate) syl_fields: u32,
}

impl LuaTableUsage {
    pub(crate) const ALL: Self = Self {
        need_line: true,
        need_orgline: true,
        need_basesyl: true,
        need_char: true,
        need_styleref: true,
        need_line_kara: true,
        need_line_furi: true,
        syl_fields: SYL_FIELD_ALL,
    };
}

#[derive(Default)]
struct LazyFlags {
    os: Cell<bool>,
    unicode: Cell<bool>,
    yutils: Cell<bool>,
    bit: Cell<bool>,
    recall: Cell<bool>,
    utils: Cell<bool>,
    string_ext: Cell<bool>,
    table_ext: Cell<bool>,
    math_ext: Cell<bool>,
    line_ctl: Cell<bool>,
    require_fn: Cell<bool>,
}

pub(crate) struct SandboxState {
    pub(crate) logs: Rc<RefCell<Vec<String>>>,
    pub(crate) cancelled: Rc<Cell<bool>>,
    video: Option<VideoContext>,
    font_bytes: Arc<HashMap<String, Vec<u8>>>,
    font_loader: Option<crate::FontBytesLoader>,
    aegisub_tbl: Rc<RefCell<Option<Table>>>,
    pending_text_extents: Rc<RefCell<Option<mlua::Function>>>,
    flags: Rc<LazyFlags>,
    pattern_rt: KaraPatternRuntime,
}

impl SandboxState {
    pub(crate) fn attach_text_extents(&self, f: mlua::Function) -> Result<(), mlua::Error> {
        if let Some(ref tbl) = *self.aegisub_tbl.borrow() {
            tbl.raw_set("text_extents", f)?;
        } else {
            *self.pending_text_extents.borrow_mut() = Some(f);
        }
        Ok(())
    }

    pub(crate) fn detach_text_extents(&self) {
        *self.pending_text_extents.borrow_mut() = None;
        if let Some(ref tbl) = *self.aegisub_tbl.borrow() {
            let _ = tbl.raw_set("text_extents", Value::Nil);
        }
    }
}

#[derive(Clone)]
struct LazyLoaderCtx {
    video: Option<VideoContext>,
    font_bytes: Arc<HashMap<String, Vec<u8>>>,
    font_loader: Option<crate::FontBytesLoader>,
    logs: Rc<RefCell<Vec<String>>>,
    aegisub_tbl: Rc<RefCell<Option<Table>>>,
    pending_text_extents: Rc<RefCell<Option<mlua::Function>>>,
    ctl_state: Rc<RefCell<LineControl>>,
    line_tbl: Option<Table>,
    flags: Rc<LazyFlags>,
    pattern_rt: KaraPatternRuntime,
}

#[derive(Clone)]
pub(crate) struct LuaEnvTables {
    pub(crate) line: Option<Table>,
    pub(crate) orgline: Option<Table>,
    pub(crate) syl: Option<Table>,
    pub(crate) basesyl: Option<Table>,
    pub(crate) char_tbl: Option<Table>,
    pub(crate) char_parent_syl_tbl: Option<Table>,
    pub(crate) furi_tbl: Option<Table>,
    pub(crate) fxgroup: Table,
    pub(crate) style_tbls: Vec<(String, Table)>,
    pub(crate) default_style_tbl: Option<Table>,
    pub(crate) current_style_tbl: RefCell<Option<Table>>,
    pub(crate) need_style_tables: bool,
    pub(crate) usage: LuaTableUsage,
}

/// Converts a Lua `f64` to a wrapping 32-bit signed integer matching `LuaJIT` `bit.tobit`.
#[inline]
fn lua_f64_to_i32(x: f64) -> i32 {
    if !x.is_finite() {
        return 0;
    }
    let wrapped = x.trunc().rem_euclid(4_294_967_296.0);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let u = wrapped as u32;
    u.cast_signed()
}

#[allow(clippy::too_many_lines)]
fn format_lua_log_args(lua: &Lua, args: Variadic<Value>) -> String {
    let mut iter = args.into_iter();
    let Some(first) = iter.next() else {
        return String::new();
    };
    let rest: Vec<Value> = iter.collect();
    let (fmt_val, fmt_args): (Value, &[Value]) =
        if matches!(first, Value::Integer(_) | Value::Number(_)) && !rest.is_empty() {
            (rest[0].clone(), &rest[1..])
        } else {
            (first, &rest[..])
        };
    if !fmt_args.is_empty()
        && let Ok(str_tbl) = lua.globals().raw_get::<Table>("string")
        && let Ok(fmt_fn) = str_tbl.raw_get::<mlua::Function>("format")
    {
        let mut mv = MultiValue::new();
        mv.push_back(fmt_val.clone());
        for a in fmt_args {
            mv.push_back(a.clone());
        }
        if let Ok(formatted) = fmt_fn.call::<String>(mv) {
            return formatted;
        }
    }
    match fmt_val {
        Value::String(s) => s
            .to_str()
            .map_or_else(|_| String::new(), |st| st.to_owned()),
        Value::Integer(n) => n.to_string(),
        Value::Number(n) => n.to_string(),
        Value::Boolean(b) => b.to_string(),
        Value::Nil => "nil".to_owned(),
        other => lua
            .coerce_string(other)
            .ok()
            .flatten()
            .and_then(|s| s.to_str().ok().map(|st| st.to_owned()))
            .unwrap_or_default(),
    }
}

fn cfr_ms_from_frame(frame: i64, fps_num: u32, fps_den: u32) -> i64 {
    let num = i64::from(fps_num);
    let den = i64::from(fps_den);
    (frame
        .saturating_mul(den)
        .saturating_mul(1000)
        .saturating_add(num / 2))
        / num
}

fn cfr_frame_from_ms(ms: i64, fps_num: u32, fps_den: u32) -> i64 {
    let num = i64::from(fps_num);
    let den = i64::from(fps_den);
    if ms < 0 {
        return 0;
    }
    (ms.saturating_add(1)
        .saturating_mul(num)
        .saturating_sub(1)
        .saturating_sub(num / 2))
    .div_euclid(den.saturating_mul(1000))
    .max(0)
}

#[allow(clippy::too_many_lines, clippy::cast_precision_loss)]
#[inline]
fn lua_val_to_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Integer(i) =>
        {
            #[allow(clippy::cast_precision_loss)]
            Some(*i as f64)
        }
        Value::Number(f) => Some(*f),
        Value::String(s) => s.to_str().ok().and_then(|st| st.trim().parse::<f64>().ok()),
        _ => None,
    }
}

fn ensure_string_ext(lua: &Lua, flags: &LazyFlags) -> mlua::Result<()> {
    if flags.string_ext.get() {
        return Ok(());
    }
    flags.string_ext.set(true);
    if let Ok(str_tbl) = lua.globals().raw_get::<Table>("string") {
        let _ = str_tbl.set_metatable(None);
    }
    lua.load(STRING_EXT_LUA).exec()
}

fn ensure_table_ext(lua: &Lua, flags: &LazyFlags) -> mlua::Result<()> {
    if flags.table_ext.get() {
        return Ok(());
    }
    flags.table_ext.set(true);
    if let Ok(tbl) = lua.globals().raw_get::<Table>("table") {
        let _ = tbl.set_metatable(None);
    }
    lua.load(TABLE_EXT_LUA).exec()
}

fn ensure_math_ext(lua: &Lua, flags: &LazyFlags) -> mlua::Result<()> {
    if flags.math_ext.get() {
        return Ok(());
    }
    flags.math_ext.set(true);
    if let Ok(math_tbl) = lua.globals().raw_get::<Table>("math") {
        let _ = math_tbl.set_metatable(None);
        let trim_fn = lua.create_function(|_, (val, min, max): (Value, Value, Value)| {
            if let (Some(vf), Some(min_f), Some(max_f)) = (
                lua_val_to_f64(&val),
                lua_val_to_f64(&min),
                lua_val_to_f64(&max),
            ) {
                if vf < min_f {
                    return Ok(min);
                }
                if vf > max_f {
                    return Ok(max);
                }
            }
            Ok(val)
        })?;
        math_tbl.raw_set("trim", trim_fn)?;
    }
    Ok(())
}

fn ensure_os(lua: &Lua, ctx: &LazyLoaderCtx) -> mlua::Result<Table> {
    if ctx.flags.os.get()
        && let Ok(tbl) = lua.globals().raw_get::<Table>("os")
    {
        return Ok(tbl);
    }
    ctx.flags.os.set(true);
    let os_tbl = lua.create_table_with_capacity(0, 3)?;
    let os_time = lua.create_function(|_, ()| {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        #[allow(clippy::cast_possible_wrap)]
        Ok(secs as i64)
    })?;
    let clock_start = Instant::now();
    let os_clock = lua.create_function(move |_, ()| Ok(clock_start.elapsed().as_secs_f64()))?;
    let os_difftime = lua.create_function(|_, (t2, t1): (f64, f64)| Ok(t2 - t1))?;
    os_tbl.raw_set("time", os_time)?;
    os_tbl.raw_set("clock", os_clock)?;
    os_tbl.raw_set("difftime", os_difftime)?;
    lua.globals().raw_set("os", os_tbl.clone())?;
    Ok(os_tbl)
}

#[allow(clippy::too_many_lines)]
fn ensure_unicode(lua: &Lua, ctx: &LazyLoaderCtx) -> mlua::Result<Table> {
    if ctx.flags.unicode.get()
        && let Ok(tbl) = lua.globals().raw_get::<Table>("unicode")
    {
        return Ok(tbl);
    }
    ctx.flags.unicode.set(true);
    let unicode_tbl = lua.create_table_with_capacity(0, 8)?;
    let u_len = lua.create_function(|_, s: mlua::LuaString| {
        let text = s.to_str().map_err(mlua::Error::external)?;
        #[allow(clippy::cast_possible_wrap)]
        Ok(text.chars().count() as i64)
    })?;
    let u_sub = lua.create_function(|_, (s, i, j): (mlua::LuaString, isize, Option<isize>)| {
        let text = s.to_str().map_err(mlua::Error::external)?;
        let count = text.chars().count().cast_signed();
        let start = if i < 0 {
            (count + i + 1).max(1)
        } else {
            i.max(1)
        };
        let end = match j {
            None => count,
            Some(jv) if jv < 0 => count + jv + 1,
            Some(jv) => jv.min(count),
        };
        if start > end || start > count {
            return Ok(String::new());
        }
        let skip = (start - 1).cast_unsigned();
        let take = (end - start + 1).cast_unsigned();
        Ok(text.chars().skip(skip).take(take).collect::<String>())
    })?;
    let u_upper = lua.create_function(|_, s: mlua::LuaString| {
        let text = s.to_str().map_err(mlua::Error::external)?;
        Ok(text.to_uppercase())
    })?;
    let u_lower = lua.create_function(|_, s: mlua::LuaString| {
        let text = s.to_str().map_err(mlua::Error::external)?;
        Ok(text.to_lowercase())
    })?;
    let u_fold = lua.create_function(|_, s: mlua::LuaString| {
        let text = s.to_str().map_err(mlua::Error::external)?;
        Ok(text.to_lowercase())
    })?;
    let u_chars = lua.create_function(|lua, s: mlua::LuaString| {
        let owned = s.to_str().map_err(mlua::Error::external)?.to_owned();
        let mut byte_idx = 0usize;
        lua.create_function_mut(move |l, ()| {
            if byte_idx >= owned.len() {
                return Ok(None);
            }
            let ch = owned[byte_idx..].chars().next();
            if let Some(c) = ch {
                let next = byte_idx + c.len_utf8();
                let lua_str = l.create_string(&owned.as_bytes()[byte_idx..next])?;
                byte_idx = next;
                Ok(Some(lua_str))
            } else {
                Ok(None)
            }
        })
    })?;
    let u_codepoint = lua.create_function(|_, (s, idx): (mlua::LuaString, Option<usize>)| {
        let text = s.to_str().map_err(mlua::Error::external)?;
        let pos = idx.unwrap_or(1);
        if pos == 0 {
            return Ok(None);
        }
        Ok(text.chars().nth(pos - 1).map(|c| i64::from(u32::from(c))))
    })?;
    let u_charwidth = lua.create_function(|_, (s, idx): (mlua::LuaString, Option<isize>)| {
        let bytes = s.as_bytes();
        let len = bytes.len();
        let b_opt = match idx.unwrap_or(1) {
            i if i >= 1 => (i - 1).cast_unsigned(),
            i if i < 0 => len.saturating_sub(i.unsigned_abs()),
            _ => usize::MAX,
        };
        let w = bytes.get(b_opt).map_or(1i64, |&b| {
            if b < 0x80 {
                1
            } else if b < 0xE0 {
                2
            } else if b < 0xF0 {
                3
            } else if b < 0xF8 {
                4
            } else {
                1
            }
        });
        Ok(w)
    })?;
    unicode_tbl.raw_set("len", u_len)?;
    unicode_tbl.raw_set("sub", u_sub)?;
    unicode_tbl.raw_set("to_upper_case", u_upper)?;
    unicode_tbl.raw_set("to_lower_case", u_lower)?;
    unicode_tbl.raw_set("to_fold_case", u_fold)?;
    unicode_tbl.raw_set("chars", u_chars)?;
    unicode_tbl.raw_set("codepoint", u_codepoint)?;
    unicode_tbl.raw_set("charwidth", u_charwidth)?;
    lua.globals().raw_set("unicode", unicode_tbl.clone())?;
    Ok(unicode_tbl)
}

#[allow(clippy::too_many_lines)]
fn ensure_aegisub(lua: &Lua, ctx: &LazyLoaderCtx) -> mlua::Result<Table> {
    if let Some(tbl) = ctx.aegisub_tbl.borrow().clone() {
        return Ok(tbl);
    }
    let aegisub_tbl = lua.create_table_with_capacity(0, 11)?;
    let video_ctx = ctx.video.clone();

    let v_for_size = video_ctx.clone();
    let ae_video_size = lua.create_function(move |_, ()| {
        if let Some(ref v) = v_for_size
            && v.width > 0
            && v.height > 0
        {
            let ar = if v.aspect_ratio > 0.0 {
                v.aspect_ratio
            } else {
                f64::from(v.width) / f64::from(v.height)
            };
            return Ok(Variadic::from_iter([
                Value::Integer(i64::from(v.width)),
                Value::Integer(i64::from(v.height)),
                Value::Number(ar),
                Value::Integer(i64::from(v.aspect_ratio_type)),
            ]));
        }
        Ok(Variadic::new())
    })?;

    let v_for_ms = video_ctx.clone();
    let ae_ms_from_frame =
        lua.create_function(move |_, frame: i64| -> Result<Option<i64>, mlua::Error> {
            let Some(ref v) = v_for_ms else {
                return Ok(None);
            };
            if frame < 0 {
                return Ok(None);
            }
            let f_idx = usize::try_from(frame).unwrap_or(usize::MAX);
            if !v.frame_times_ms.is_empty() {
                if let Some(&t) = v.frame_times_ms.get(f_idx) {
                    return Ok(Some(t));
                }
                if v.fps_num > 0 && v.fps_den > 0 {
                    let last_idx = v.frame_times_ms.len() - 1;
                    let last_t = v.frame_times_ms[last_idx];
                    #[allow(clippy::cast_possible_wrap)]
                    let delta_frames = frame - (last_idx as i64);
                    let ms = last_t.saturating_add(cfr_ms_from_frame(
                        delta_frames,
                        v.fps_num,
                        v.fps_den,
                    ));
                    return Ok(Some(ms));
                }
                return Ok(None);
            }
            if v.fps_num > 0 && v.fps_den > 0 {
                return Ok(Some(cfr_ms_from_frame(frame, v.fps_num, v.fps_den)));
            }
            Ok(None)
        })?;

    let v_for_frame = video_ctx.clone();
    let ae_frame_from_ms =
        lua.create_function(move |_, ms: i64| -> Result<Option<i64>, mlua::Error> {
            let Some(ref v) = v_for_frame else {
                return Ok(None);
            };
            if !v.frame_times_ms.is_empty() {
                let f = v
                    .frame_times_ms
                    .partition_point(|&t| t <= ms)
                    .saturating_sub(1);
                #[allow(clippy::cast_possible_wrap)]
                return Ok(Some(f as i64));
            }
            if v.fps_num > 0 && v.fps_den > 0 {
                return Ok(Some(cfr_frame_from_ms(ms, v.fps_num, v.fps_den)));
            }
            Ok(None)
        })?;

    let ae_keyframes = lua.create_function(move |lua, ()| {
        let kfs = video_ctx.as_ref().map_or(&[][..], |v| &v.keyframes);
        let tbl = lua.create_table_with_capacity(kfs.len(), 0)?;
        for (idx, &kf) in kfs.iter().enumerate() {
            tbl.raw_set(idx + 1, i64::from(kf))?;
        }
        Ok(tbl)
    })?;

    let logs_out = Rc::clone(&ctx.logs);
    let ae_debug_out = lua.create_function(move |lua, args: Variadic<Value>| {
        let msg = format_lua_log_args(lua, args);
        let mut l = logs_out.borrow_mut();
        if l.len() < 1024 {
            l.push(msg);
        }
        Ok(())
    })?;
    let debug_tbl = lua.create_table_with_capacity(0, 1)?;
    debug_tbl.raw_set("out", ae_debug_out.clone())?;

    let cancel_rt = ctx.pattern_rt.clone();
    let ae_cancel = lua.create_function(move |_, ()| -> Result<(), mlua::Error> {
        cancel_rt.cancelled.set(true);
        cancel_rt.aborted.store(true, Ordering::Relaxed);
        Err(mlua::Error::RuntimeError("__AEGISUB_CANCEL__".to_owned()))
    })?;

    let progress_tbl = lua.create_table_with_capacity(0, 4)?;
    let noop_str = lua.create_function(|_, _v: Variadic<Value>| Ok(()))?;
    let cancel_check = ctx.pattern_rt.clone();
    let is_cancelled_fn = lua.create_function(move |_, ()| Ok(cancel_check.is_cancelled_flag()))?;
    progress_tbl.raw_set("task", noop_str.clone())?;
    progress_tbl.raw_set("set", noop_str.clone())?;
    progress_tbl.raw_set("title", noop_str)?;
    progress_tbl.raw_set("is_cancelled", is_cancelled_fn)?;

    let ae_gettext = lua.create_function(|_, s: String| Ok(s))?;
    let ae_proj_props = lua.create_function(|lua, ()| lua.create_table())?;

    aegisub_tbl.raw_set("video_size", ae_video_size)?;
    aegisub_tbl.raw_set("ms_from_frame", ae_ms_from_frame)?;
    aegisub_tbl.raw_set("frame_from_ms", ae_frame_from_ms)?;
    aegisub_tbl.raw_set("keyframes", ae_keyframes)?;
    aegisub_tbl.raw_set("debug", debug_tbl)?;
    aegisub_tbl.raw_set("log", ae_debug_out)?;
    aegisub_tbl.raw_set("cancel", ae_cancel)?;
    aegisub_tbl.raw_set("progress", progress_tbl)?;
    aegisub_tbl.raw_set("gettext", ae_gettext)?;
    aegisub_tbl.raw_set("project_properties", ae_proj_props)?;

    if let Some(ext_fn) = ctx.pending_text_extents.borrow_mut().take() {
        aegisub_tbl.raw_set("text_extents", ext_fn)?;
    }

    *ctx.aegisub_tbl.borrow_mut() = Some(aegisub_tbl.clone());
    lua.globals().raw_set("aegisub", aegisub_tbl.clone())?;
    Ok(aegisub_tbl)
}

fn ensure_yutils(lua: &Lua, ctx: &LazyLoaderCtx) -> mlua::Result<Table> {
    if ctx.flags.yutils.get()
        && let Ok(tbl) = lua.globals().raw_get::<Table>("Yutils")
    {
        return Ok(tbl);
    }
    ctx.flags.yutils.set(true);
    let _ = ensure_unicode(lua, ctx)?;
    crate::yutils::install_yutils(lua, &ctx.font_bytes, ctx.font_loader.as_ref())
}

fn ensure_bit(lua: &Lua, ctx: &LazyLoaderCtx) -> mlua::Result<Table> {
    let globals = lua.globals();
    if let Ok(existing) = globals.raw_get::<Table>("bit") {
        if !ctx.flags.bit.get() {
            ctx.flags.bit.set(true);
            let _ = globals.raw_set("bit32", existing.clone());
        }
        return Ok(existing);
    }
    ctx.flags.bit.set(true);
    let bit_tbl = lua.create_table_with_capacity(0, 12)?;
    bit_tbl.raw_set(
        "tobit",
        lua.create_function(|_, x: f64| Ok(lua_f64_to_i32(x)))?,
    )?;
    bit_tbl.raw_set(
        "bnot",
        lua.create_function(|_, x: f64| Ok(!lua_f64_to_i32(x)))?,
    )?;
    bit_tbl.raw_set(
        "band",
        lua.create_function(|_, args: mlua::Variadic<f64>| {
            Ok(args
                .into_iter()
                .fold(!0i32, |acc, v| acc & lua_f64_to_i32(v)))
        })?,
    )?;
    bit_tbl.raw_set(
        "bor",
        lua.create_function(|_, args: mlua::Variadic<f64>| {
            Ok(args
                .into_iter()
                .fold(0i32, |acc, v| acc | lua_f64_to_i32(v)))
        })?,
    )?;
    bit_tbl.raw_set(
        "bxor",
        lua.create_function(|_, args: mlua::Variadic<f64>| {
            Ok(args
                .into_iter()
                .fold(0i32, |acc, v| acc ^ lua_f64_to_i32(v)))
        })?,
    )?;
    register_bit_shifts_and_hex(lua, &bit_tbl)?;
    globals.raw_set("bit", bit_tbl.clone())?;
    globals.raw_set("bit32", bit_tbl.clone())?;
    Ok(bit_tbl)
}

fn register_bit_shifts_and_hex(lua: &Lua, bit_tbl: &Table) -> mlua::Result<()> {
    bit_tbl.raw_set(
        "lshift",
        lua.create_function(|_, (x, n): (f64, f64)| {
            let shift = lua_f64_to_i32(n).cast_unsigned() & 31;
            Ok(lua_f64_to_i32(x).wrapping_shl(shift))
        })?,
    )?;
    bit_tbl.raw_set(
        "rshift",
        lua.create_function(|_, (x, n): (f64, f64)| {
            let shift = lua_f64_to_i32(n).cast_unsigned() & 31;
            Ok(lua_f64_to_i32(x)
                .cast_unsigned()
                .wrapping_shr(shift)
                .cast_signed())
        })?,
    )?;
    bit_tbl.raw_set(
        "arshift",
        lua.create_function(|_, (x, n): (f64, f64)| {
            let shift = lua_f64_to_i32(n).cast_unsigned() & 31;
            Ok(lua_f64_to_i32(x).wrapping_shr(shift))
        })?,
    )?;
    bit_tbl.raw_set(
        "rol",
        lua.create_function(|_, (x, n): (f64, f64)| {
            let shift = lua_f64_to_i32(n).cast_unsigned() & 31;
            Ok(lua_f64_to_i32(x)
                .cast_unsigned()
                .rotate_left(shift)
                .cast_signed())
        })?,
    )?;
    bit_tbl.raw_set(
        "ror",
        lua.create_function(|_, (x, n): (f64, f64)| {
            let shift = lua_f64_to_i32(n).cast_unsigned() & 31;
            Ok(lua_f64_to_i32(x)
                .cast_unsigned()
                .rotate_right(shift)
                .cast_signed())
        })?,
    )?;
    bit_tbl.raw_set(
        "bswap",
        lua.create_function(|_, x: f64| Ok(lua_f64_to_i32(x).swap_bytes()))?,
    )?;
    bit_tbl.raw_set(
        "tohex",
        lua.create_function(|_, (x, n): (f64, Option<i32>)| {
            let u = lua_f64_to_i32(x).cast_unsigned();
            let width = n.unwrap_or(8);
            let upper = width < 0;
            let digits = usize::try_from(width.unsigned_abs())
                .unwrap_or(8)
                .clamp(1, 8);
            let full = if upper {
                format!("{u:08X}")
            } else {
                format!("{u:08x}")
            };
            Ok(full[8 - digits..].to_owned())
        })?,
    )?;
    Ok(())
}

fn ensure_recall_helpers(lua: &Lua, ctx: &LazyLoaderCtx) -> mlua::Result<()> {
    if ctx.flags.recall.get() {
        return Ok(());
    }
    ctx.flags.recall.set(true);
    lua.load(RECALL_HELPERS_LUA).exec()
}

fn ensure_utils_extras(lua: &Lua, ctx: &LazyLoaderCtx) -> mlua::Result<()> {
    if ctx.flags.utils.get() {
        return Ok(());
    }
    ctx.flags.utils.set(true);
    ensure_string_ext(lua, &ctx.flags)?;
    ensure_table_ext(lua, &ctx.flags)?;
    ensure_math_ext(lua, &ctx.flags)?;
    lua.load(UTILS_HELPERS_LUA).exec()
}

fn ensure_line_ctl_fns(lua: &Lua, ctx: &LazyLoaderCtx) -> mlua::Result<()> {
    if ctx.flags.line_ctl.get() {
        return Ok(());
    }
    ctx.flags.line_ctl.set(true);
    let globals = lua.globals();

    let ctl_retime = Rc::clone(&ctx.ctl_state);
    let line_for_retime = ctx.line_tbl.clone();
    let retime_fn = lua.create_function(
        move |_, (mode, s_adj, e_adj): (String, Option<f64>, Option<f64>)| {
            let mut ctl = ctl_retime.borrow_mut();
            if let Some(m) = RetimeMode::from_str(&mode) {
                apply_retime_ctl(&mut ctl, m, s_adj.unwrap_or(0.0), e_adj.unwrap_or(0.0));
                ctl.line_tbl_dirty_from_ctl = true;
                if let Some(ref line_tbl) = line_for_retime {
                    let _ = line_tbl.raw_set("start_time", ctl.start_ms);
                    let _ = line_tbl.raw_set("end_time", ctl.end_ms);
                    let _ = line_tbl.raw_set("duration", ctl.end_ms.saturating_sub(ctl.start_ms));
                }
            }
            Ok("")
        },
    )?;
    globals.raw_set("retime", retime_fn)?;

    let ctl_relayer = Rc::clone(&ctx.ctl_state);
    let line_for_relayer = ctx.line_tbl.clone();
    let relayer_fn = lua.create_function(move |_, layer: i32| {
        let mut ctl = ctl_relayer.borrow_mut();
        ctl.layer = layer;
        ctl.line_tbl_dirty_from_ctl = true;
        if let Some(ref line_tbl) = line_for_relayer {
            let _ = line_tbl.raw_set("layer", layer);
        }
        Ok("")
    })?;
    globals.raw_set("relayer", relayer_fn)?;

    let ctl_restyle = Rc::clone(&ctx.ctl_state);
    let line_for_restyle = ctx.line_tbl.clone();
    let restyle_fn = lua.create_function(move |_, style: String| {
        if let Some(ref line_tbl) = line_for_restyle {
            let _ = line_tbl.raw_set("style", style.as_str());
        }
        let mut ctl = ctl_restyle.borrow_mut();
        ctl.style = style;
        ctl.line_tbl_dirty_from_ctl = true;
        Ok("")
    })?;
    globals.raw_set("restyle", restyle_fn)?;

    let ctl_maxloop = Rc::clone(&ctx.ctl_state);
    let maxloop_fn = lua.create_function(move |lua, n: usize| {
        let mut ctl = ctl_maxloop.borrow_mut();
        ctl.max_loops = n;
        ctl.loop_globals_dirty = true;
        let _ = lua.globals().raw_set("maxj", n);
        Ok("")
    })?;
    globals.raw_set("maxloop", maxloop_fn)?;

    let ctl_loopctl = Rc::clone(&ctx.ctl_state);
    let loopctl_fn = lua.create_function(move |lua, (new_j, new_maxj): (usize, usize)| {
        let mut ctl = ctl_loopctl.borrow_mut();
        ctl.next_j = Some(new_j);
        ctl.max_loops = new_maxj;
        ctl.loop_globals_dirty = true;
        let g = lua.globals();
        let _ = g.raw_set("j", new_j);
        let _ = g.raw_set("maxj", new_maxj);
        Ok("")
    })?;
    globals.raw_set("loopctl", loopctl_fn)?;
    Ok(())
}

fn ensure_require_fn(lua: &Lua, ctx: &LazyLoaderCtx) -> mlua::Result<mlua::Function> {
    if ctx.flags.require_fn.get()
        && let Ok(f) = lua.globals().raw_get::<mlua::Function>("require")
    {
        return Ok(f);
    }
    ctx.flags.require_fn.set(true);
    let req_ctx = ctx.clone();
    let require_fn =
        lua.create_function(move |lua, mod_name: String| -> Result<Value, mlua::Error> {
            let trimmed = mod_name.trim();
            let norm = trimmed.strip_suffix(".lua").unwrap_or(trimmed);
            let g = lua.globals();
            match norm {
                "unicode" => Ok(Value::Table(ensure_unicode(lua, &req_ctx)?)),
                "utils" => {
                    ensure_utils_extras(lua, &req_ctx)?;
                    g.raw_get("utils")
                }
                "Yutils" | "yutils" => Ok(Value::Table(ensure_yutils(lua, &req_ctx)?)),
                "karaskel" => {
                    ensure_utils_extras(lua, &req_ctx)?;
                    g.raw_get("karaskel")
                }
                "bit" | "bit32" => Ok(Value::Table(ensure_bit(lua, &req_ctx)?)),
                _ => Err(mlua::Error::RuntimeError(format!(
                    "module `{mod_name}` is blocked or unavailable in sandbox"
                ))),
            }
        })?;
    let globals = lua.globals();
    globals.raw_set("require", require_fn.clone())?;
    globals.raw_set("include", require_fn.clone())?;
    Ok(require_fn)
}

fn materialize_all_lazy_globals(lua: &Lua, ctx: &LazyLoaderCtx) -> mlua::Result<()> {
    let _ = ensure_os(lua, ctx)?;
    let _ = ensure_unicode(lua, ctx)?;
    let _ = ensure_aegisub(lua, ctx)?;
    let _ = ensure_bit(lua, ctx)?;
    let _ = ensure_yutils(lua, ctx)?;
    ensure_recall_helpers(lua, ctx)?;
    ensure_utils_extras(lua, ctx)?;
    ensure_line_ctl_fns(lua, ctx)?;
    let _ = ensure_require_fn(lua, ctx)?;
    Ok(())
}

#[inline]
fn check_table_budget_tick(rt: &KaraPatternRuntime, ops: u64) -> mlua::Result<()> {
    if ops.trailing_zeros() >= 10 {
        rt.charge_periodic()
    } else {
        rt.check_not_aborted()
    }
}

#[allow(clippy::too_many_lines)]
fn install_safe_string_and_table_guards(
    lua: &Lua,
    globals: &Table,
    rt: &KaraPatternRuntime,
) -> Result<(), KaraError> {
    if let Ok(str_tbl) = globals.raw_get::<Table>("string") {
        if let Ok(Value::Function(orig_rep)) = str_tbl.raw_get::<Value>("rep") {
            let rep_rt = rt.clone();
            str_tbl
                .raw_set(
                    "rep",
                    lua.create_function(move |lua, args: Variadic<Value>| {
                        rep_rt.check_not_aborted()?;
                        let vals: Vec<Value> = args.into_iter().collect();
                        let s_val = vals.first().cloned().unwrap_or(Value::Nil);
                        let Some(s_str) = lua.coerce_string(s_val)? else {
                            return Err(mlua::Error::RuntimeError(
                                "bad argument #1 to 'rep' (string expected)".to_owned(),
                            ));
                        };
                        let n_val = vals.get(1).cloned().unwrap_or(Value::Nil);
                        let Some(n_f) = lua.coerce_number(n_val)? else {
                            return Err(mlua::Error::RuntimeError(
                                "bad argument #2 to 'rep' (number expected)".to_owned(),
                            ));
                        };
                        if !n_f.is_finite() {
                            return Err(mlua::Error::RuntimeError(
                                "string.rep count must be finite".to_owned(),
                            ));
                        }
                        #[allow(clippy::cast_possible_truncation)]
                        let n = if n_f >= (i64::MAX as f64) {
                            i64::MAX
                        } else if n_f <= (i64::MIN as f64) {
                            i64::MIN
                        } else {
                            n_f.trunc() as i64
                        };
                        if n <= 0 {
                            return Ok(Value::String(lua.create_string("")?));
                        }
                        let sep_opt = match vals.get(2) {
                            None | Some(Value::Nil) => None,
                            Some(v) => Some(lua.coerce_string(v.clone())?.ok_or_else(|| {
                                mlua::Error::RuntimeError(
                                    "bad argument #3 to 'rep' (string expected)".to_owned(),
                                )
                            })?),
                        };
                        let s_len = s_str.as_bytes().len();
                        let sep_len = sep_opt.as_ref().map_or(0, |sep| sep.as_bytes().len());
                        if s_len == 0 && (sep_len == 0 || n <= 1) {
                            return Ok(Value::String(lua.create_string("")?));
                        }
                        if n > MAX_STRING_REP_COUNT {
                            return Err(mlua::Error::RuntimeError(format!(
                                "string.rep count {n} exceeds limit {MAX_STRING_REP_COUNT}"
                            )));
                        }
                        let n_u = u128::try_from(n).unwrap_or(0);
                        let total_bytes =
                            n_u * (s_len as u128) + (n_u.saturating_sub(1)) * (sep_len as u128);
                        if total_bytes > (MAX_STRING_REP_BYTES as u128) {
                            return Err(mlua::Error::RuntimeError(format!(
                                "string.rep output exceeds {} MiB limit",
                                MAX_STRING_REP_BYTES / (1024 * 1024)
                            )));
                        }
                        if let Some(sep) = sep_opt {
                            orig_rep.call::<Value>((s_str, n, sep))
                        } else {
                            orig_rep.call::<Value>((s_str, n))
                        }
                    })
                    .map_err(|e| KaraError::SandboxInit(e.to_string()))?,
                )
                .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        }
        str_tbl
            .raw_set("dump", Value::Nil)
            .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    }

    // Lock the shared metatable on Lua strings (`getmetatable("")`) and strip `dump`.
    lua.load("local mt = getmetatable(\"\"); if type(mt) == \"table\" then if type(mt.__index) == \"table\" then mt.__index.dump = nil end; mt.__metatable = false end")
        .set_name("=kara_lock_string_mt")
        .set_mode(mlua::chunk::ChunkMode::Text)
        .exec()
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;

    if let Ok(tbl_tbl) = globals.raw_get::<Table>("table") {
        if let Ok(Value::Function(orig_insert)) = tbl_tbl.raw_get::<Value>("insert") {
            let ins_rt = rt.clone();
            tbl_tbl
                .raw_set(
                    "insert",
                    lua.create_function(move |lua, args: Variadic<Value>| {
                        ins_rt.check_not_aborted()?;
                        let vals: Vec<Value> = args.into_iter().collect();
                        if let Some(Value::Table(t)) = vals.first() {
                            let len = t.raw_len();
                            if len > MAX_SAFE_TABLE_LEN {
                                return Err(mlua::Error::RuntimeError(format!(
                                    "table.insert table length {len} exceeds limit {MAX_SAFE_TABLE_LEN}"
                                )));
                            }
                            if vals.len() == 3 {
                                let pos_val = vals[1].clone();
                                let Some(pos_f) = lua.coerce_number(pos_val)? else {
                                    return Err(mlua::Error::RuntimeError(
                                        "bad argument #2 to 'insert' (number expected)".to_owned(),
                                    ));
                                };
                                if !pos_f.is_finite() {
                                    return Err(mlua::Error::RuntimeError(
                                        "table.insert position must be finite".to_owned(),
                                    ));
                                }
                                let pos = pos_f.trunc();
                                #[allow(clippy::cast_precision_loss)]
                                if pos < 1.0 || pos > ((len + 1) as f64) {
                                    return Err(mlua::Error::RuntimeError(format!(
                                        "table.insert position out of range (1..={})",
                                        len + 1
                                    )));
                                }
                            }
                        }
                        orig_insert.call::<MultiValue>(MultiValue::from_vec(vals))
                    })
                    .map_err(|e| KaraError::SandboxInit(e.to_string()))?,
                )
                .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        }

        if let Ok(Value::Function(orig_remove)) = tbl_tbl.raw_get::<Value>("remove") {
            let rem_rt = rt.clone();
            tbl_tbl
                .raw_set(
                    "remove",
                    lua.create_function(move |lua, args: Variadic<Value>| {
                        rem_rt.check_not_aborted()?;
                        let vals: Vec<Value> = args.into_iter().collect();
                        if let Some(Value::Table(t)) = vals.first() {
                            let len = t.raw_len();
                            if len > MAX_SAFE_TABLE_LEN {
                                return Err(mlua::Error::RuntimeError(format!(
                                    "table.remove table length {len} exceeds limit {MAX_SAFE_TABLE_LEN}"
                                )));
                            }
                            if vals.len() >= 2 && !matches!(vals[1], Value::Nil) {
                                let Some(pos_f) = lua.coerce_number(vals[1].clone())? else {
                                    return Err(mlua::Error::RuntimeError(
                                        "bad argument #2 to 'remove' (number expected)".to_owned(),
                                    ));
                                };
                                if !pos_f.is_finite() {
                                    return Err(mlua::Error::RuntimeError(
                                        "table.remove position must be finite".to_owned(),
                                    ));
                                }
                            }
                        }
                        orig_remove.call::<MultiValue>(MultiValue::from_vec(vals))
                    })
                    .map_err(|e| KaraError::SandboxInit(e.to_string()))?,
                )
                .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        }

        if let Ok(Value::Function(orig_concat)) = tbl_tbl.raw_get::<Value>("concat") {
            let cat_rt = rt.clone();
            tbl_tbl
                .raw_set(
                    "concat",
                    lua.create_function(move |lua, args: Variadic<Value>| {
                        cat_rt.check_not_aborted()?;
                        let vals: Vec<Value> = args.into_iter().collect();
                        if let Some(Value::Table(t)) = vals.first() {
                            let raw_len = t.raw_len();
                            let sep_len = match vals.get(1) {
                                None | Some(Value::Nil) => 0usize,
                                Some(v) => lua
                                    .coerce_string(v.clone())?
                                    .map_or(0, |s| s.as_bytes().len()),
                            };
                            if sep_len > MAX_STRING_REP_BYTES {
                                return Err(mlua::Error::RuntimeError(format!(
                                    "table.concat separator exceeds {} MiB limit",
                                    MAX_STRING_REP_BYTES / (1024 * 1024)
                                )));
                            }
                            let i_start: i64 = match vals.get(2) {
                                None | Some(Value::Nil) => 1,
                                Some(v) => {
                                    let Some(f) = lua.coerce_number(v.clone())? else {
                                        return Err(mlua::Error::RuntimeError(
                                            "bad argument #3 to 'concat' (number expected)"
                                                .to_owned(),
                                        ));
                                    };
                                    if !f.is_finite() {
                                        return Err(mlua::Error::RuntimeError(
                                            "table.concat start index must be finite".to_owned(),
                                        ));
                                    }
                                    #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
                                    {
                                        f.trunc().clamp(i64::MIN as f64, i64::MAX as f64) as i64
                                    }
                                }
                            };
                            let j_end: i64 = match vals.get(3) {
                                None | Some(Value::Nil) => {
                                    i64::try_from(raw_len).unwrap_or(i64::MAX)
                                }
                                Some(v) => {
                                    let Some(f) = lua.coerce_number(v.clone())? else {
                                        return Err(mlua::Error::RuntimeError(
                                            "bad argument #4 to 'concat' (number expected)"
                                                .to_owned(),
                                        ));
                                    };
                                    if !f.is_finite() {
                                        return Err(mlua::Error::RuntimeError(
                                            "table.concat end index must be finite".to_owned(),
                                        ));
                                    }
                                    #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
                                    {
                                        f.trunc().clamp(i64::MIN as f64, i64::MAX as f64) as i64
                                    }
                                }
                            };
                            if i_start <= j_end {
                                let span = i128::from(j_end) - i128::from(i_start) + 1;
                                if span > MAX_SAFE_TABLE_LEN as i128 {
                                    return Err(mlua::Error::RuntimeError(format!(
                                        "table.concat range {span} exceeds limit {MAX_SAFE_TABLE_LEN}"
                                    )));
                                }
                                let mut est_bytes = 0usize;
                                let mut ops = 0u64;
                                for k in i_start..=j_end {
                                    ops = ops.wrapping_add(1);
                                    check_table_budget_tick(&cat_rt, ops)?;
                                    let item_len = match t.raw_get::<Value>(k)? {
                                        Value::String(s) => s.as_bytes().len(),
                                        Value::Integer(_) | Value::Number(_) => 24,
                                        other => {
                                            return Err(mlua::Error::RuntimeError(format!(
                                                "invalid value ({}) at index {k} in table for 'concat'",
                                                other.type_name()
                                            )));
                                        }
                                    };
                                    let sep_add = if k < j_end { sep_len } else { 0 };
                                    est_bytes =
                                        est_bytes.saturating_add(item_len).saturating_add(sep_add);
                                    if est_bytes > MAX_STRING_REP_BYTES {
                                        return Err(mlua::Error::RuntimeError(format!(
                                            "table.concat output exceeds {} MiB limit",
                                            MAX_STRING_REP_BYTES / (1024 * 1024)
                                        )));
                                    }
                                }
                            }
                        }
                        orig_concat.call::<MultiValue>(MultiValue::from_vec(vals))
                    })
                    .map_err(|e| KaraError::SandboxInit(e.to_string()))?,
                )
                .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        }

        if let Ok(Value::Function(orig_sort)) = tbl_tbl.raw_get::<Value>("sort") {
            let sort_rt = rt.clone();
            tbl_tbl
                .raw_set(
                    "sort",
                    lua.create_function(move |lua, args: Variadic<Value>| {
                        sort_rt.check_not_aborted()?;
                        let mut vals: Vec<Value> = args.into_iter().collect();
                        if let Some(Value::Table(t)) = vals.first() {
                            let len = t.raw_len();
                            if len > MAX_SAFE_TABLE_LEN {
                                return Err(mlua::Error::RuntimeError(format!(
                                    "table.sort table length {len} exceeds limit {MAX_SAFE_TABLE_LEN}"
                                )));
                            }
                        }
                        if let Some(Value::Function(comp)) = vals.get(1).cloned() {
                            let cmp_rt = sort_rt.clone();
                            let mut cmp_ops = 0u64;
                            let wrapped_comp =
                                lua.create_function_mut(move |_, (a, b): (Value, Value)| {
                                    cmp_ops = cmp_ops.wrapping_add(1);
                                    check_table_budget_tick(&cmp_rt, cmp_ops)?;
                                    comp.call::<Value>((a, b))
                                })?;
                            vals[1] = Value::Function(wrapped_comp);
                        }
                        orig_sort.call::<MultiValue>(MultiValue::from_vec(vals))
                    })
                    .map_err(|e| KaraError::SandboxInit(e.to_string()))?,
                )
                .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        }

        if let Ok(Value::Function(orig_foreach)) = tbl_tbl.raw_get::<Value>("foreach") {
            let fe_rt = rt.clone();
            tbl_tbl
                .raw_set(
                    "foreach",
                    lua.create_function(move |lua, args: Variadic<Value>| {
                        fe_rt.check_not_aborted()?;
                        let mut vals: Vec<Value> = args.into_iter().collect();
                        if let Some(Value::Table(t)) = vals.first() {
                            let len = t.raw_len();
                            if len > MAX_SAFE_TABLE_LEN {
                                return Err(mlua::Error::RuntimeError(format!(
                                    "table.foreach table length {len} exceeds limit {MAX_SAFE_TABLE_LEN}"
                                )));
                            }
                        }
                        if let Some(Value::Function(cb)) = vals.get(1).cloned() {
                            let cb_rt = fe_rt.clone();
                            let mut cb_ops = 0u64;
                            let wrapped_cb =
                                lua.create_function_mut(move |_, cb_args: Variadic<Value>| {
                                    cb_ops = cb_ops.wrapping_add(1);
                                    if cb_ops > MAX_SAFE_TABLE_LEN as u64 {
                                        return Err(mlua::Error::RuntimeError(format!(
                                            "table.foreach iteration count exceeds limit {MAX_SAFE_TABLE_LEN}"
                                        )));
                                    }
                                    check_table_budget_tick(&cb_rt, cb_ops)?;
                                    cb.call::<MultiValue>(MultiValue::from_iter(cb_args))
                                })?;
                            vals[1] = Value::Function(wrapped_cb);
                        }
                        orig_foreach.call::<MultiValue>(MultiValue::from_vec(vals))
                    })
                    .map_err(|e| KaraError::SandboxInit(e.to_string()))?,
                )
                .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        }

        if let Ok(Value::Function(orig_foreachi)) = tbl_tbl.raw_get::<Value>("foreachi") {
            let fe_rt = rt.clone();
            tbl_tbl
                .raw_set(
                    "foreachi",
                    lua.create_function(move |lua, args: Variadic<Value>| {
                        fe_rt.check_not_aborted()?;
                        let mut vals: Vec<Value> = args.into_iter().collect();
                        if let Some(Value::Table(t)) = vals.first() {
                            let len = t.raw_len();
                            if len > MAX_SAFE_TABLE_LEN {
                                return Err(mlua::Error::RuntimeError(format!(
                                    "table.foreachi table length {len} exceeds limit {MAX_SAFE_TABLE_LEN}"
                                )));
                            }
                        }
                        if let Some(Value::Function(cb)) = vals.get(1).cloned() {
                            let cb_rt = fe_rt.clone();
                            let mut cb_ops = 0u64;
                            let wrapped_cb =
                                lua.create_function_mut(move |_, cb_args: Variadic<Value>| {
                                    cb_ops = cb_ops.wrapping_add(1);
                                    check_table_budget_tick(&cb_rt, cb_ops)?;
                                    cb.call::<MultiValue>(MultiValue::from_iter(cb_args))
                                })?;
                            vals[1] = Value::Function(wrapped_cb);
                        }
                        orig_foreachi.call::<MultiValue>(MultiValue::from_vec(vals))
                    })
                    .map_err(|e| KaraError::SandboxInit(e.to_string()))?,
                )
                .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        }

        if let Ok(Value::Function(orig_maxn)) = tbl_tbl.raw_get::<Value>("maxn") {
            let maxn_rt = rt.clone();
            tbl_tbl
                .raw_set(
                    "maxn",
                    lua.create_function(move |_, args: Variadic<Value>| {
                        maxn_rt.check_not_aborted()?;
                        let vals: Vec<Value> = args.into_iter().collect();
                        if let Some(Value::Table(t)) = vals.first() {
                            let len = t.raw_len();
                            if len > MAX_SAFE_TABLE_LEN {
                                return Err(mlua::Error::RuntimeError(format!(
                                    "table.maxn table length {len} exceeds limit {MAX_SAFE_TABLE_LEN}"
                                )));
                            }
                        }
                        let res = orig_maxn.call::<MultiValue>(MultiValue::from_vec(vals))?;
                        maxn_rt.check_not_aborted()?;
                        Ok(res)
                    })
                    .map_err(|e| KaraError::SandboxInit(e.to_string()))?,
                )
                .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        }
    }

    Ok(())
}

#[allow(dead_code)]
pub(crate) fn create_sandbox(config: &EngineConfig) -> Result<(Lua, SandboxState), KaraError> {
    create_sandbox_with_cancel(config, config.cancel.clone())
}

#[allow(clippy::too_many_lines)]
pub(crate) fn create_sandbox_with_cancel(
    config: &EngineConfig,
    ext_cancel: Option<Arc<AtomicBool>>,
) -> Result<(Lua, SandboxState), KaraError> {
    let lua = Lua::new_with(
        mlua::StdLib::TABLE | mlua::StdLib::STRING | mlua::StdLib::MATH,
        mlua::LuaOptions::default(),
    )
    .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    #[cfg(feature = "luajit")]
    let _ = lua.load("if jit then jit.off() end").exec();
    lua.set_memory_limit(config.memory_limit_bytes)
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;

    let globals = lua.globals();
    for forbidden in [
        "io",
        "os",
        "debug",
        "dofile",
        "loadfile",
        "require",
        "load",
        "loadstring",
        "collectgarbage",
        "newproxy",
        "coroutine",
        "module",
        "package",
    ] {
        let _ = globals.raw_set(forbidden, Value::Nil);
    }
    #[cfg(feature = "luajit")]
    let _ = globals.raw_set("jit", Value::Nil);

    if let Ok(loaded) = lua.named_registry_value::<Table>("_LOADED") {
        for k in ["io", "os", "debug", "coroutine", "package", "jit", "ffi"] {
            let _ = loaded.raw_set(k, Value::Nil);
        }
    }

    if let Ok(pkg) = globals.raw_get::<Table>("package") {
        for field in [
            "loadlib",
            "loaders",
            "searchers",
            "searchpath",
            "preload",
            "path",
            "cpath",
            "loaded",
        ] {
            let _ = pkg.raw_set(field, Value::Nil);
        }
    }

    let flags = Rc::new(LazyFlags::default());
    let cancelled = Rc::new(Cell::new(false));
    let inst_counter = Arc::new(AtomicU64::new(0));
    let aborted = Arc::new(AtomicBool::new(false));
    let start_time = Instant::now();
    let max_inst = config.max_instructions;
    let timeout = config.timeout;
    let pattern_rt = KaraPatternRuntime {
        inst_counter: Arc::clone(&inst_counter),
        aborted: Arc::clone(&aborted),
        start_time,
        max_inst,
        timeout,
        cancelled: Rc::clone(&cancelled),
        ext_cancel,
    };

    // Patch `math.random` in Rust (handles `< 1 => 0` and inverted `a > b` swaps) with zero Lua
    // parsing overhead, and attach lightweight lazy `__index` loaders to `math`/`string`/`table`.
    if let Ok(math_tbl) = globals.raw_get::<Table>("math") {
        if let Ok(orig_random) = math_tbl.raw_get::<mlua::Function>("random") {
            let safe_random = lua
                .create_function(move |_, (a, b): (Value, Value)| -> mlua::Result<Value> {
                    if matches!(a, Value::Nil) {
                        return orig_random.call(());
                    }
                    if matches!(b, Value::Nil) {
                        if let Some(av) = lua_val_to_f64(&a)
                            && av < 1.0
                        {
                            return Ok(Value::Integer(0));
                        }
                        return orig_random.call(a);
                    }
                    if let (Some(av), Some(bv)) = (lua_val_to_f64(&a), lua_val_to_f64(&b))
                        && av > bv
                    {
                        return orig_random.call((b, a));
                    }
                    orig_random.call((a, b))
                })
                .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
            let _ = math_tbl.raw_set("random", safe_random);
        }
        let math_mt = lua
            .create_table_with_capacity(0, 1)
            .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        let math_flags = Rc::clone(&flags);
        let math_idx = lua
            .create_function(move |lua, (tbl, key): (Table, Value)| {
                ensure_math_ext(lua, &math_flags)?;
                tbl.raw_get::<Value>(key)
            })
            .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        let _ = math_mt.raw_set("__index", math_idx);
        let _ = math_tbl.set_metatable(Some(math_mt));
    }

    if let Ok(str_tbl) = globals.raw_get::<Table>("string") {
        install_safe_string_patterns(&lua, &str_tbl, &pattern_rt)
            .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        let str_mt = lua
            .create_table_with_capacity(0, 1)
            .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        let str_flags = Rc::clone(&flags);
        let str_idx = lua
            .create_function(move |lua, (tbl, key): (Table, Value)| {
                ensure_string_ext(lua, &str_flags)?;
                tbl.raw_get::<Value>(key)
            })
            .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        let _ = str_mt.raw_set("__index", str_idx);
        let _ = str_tbl.set_metatable(Some(str_mt));
    }

    if let Ok(tbl_tbl) = globals.raw_get::<Table>("table") {
        let tbl_mt = lua
            .create_table_with_capacity(0, 1)
            .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        let tbl_flags = Rc::clone(&flags);
        let tbl_idx = lua
            .create_function(move |lua, (tbl, key): (Table, Value)| {
                ensure_table_ext(lua, &tbl_flags)?;
                tbl.raw_get::<Value>(key)
            })
            .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        let _ = tbl_mt.raw_set("__index", tbl_idx);
        let _ = tbl_tbl.set_metatable(Some(tbl_mt));
    }

    install_safe_string_and_table_guards(&lua, &globals, &pattern_rt)?;

    for fn_name in ["pcall", "xpcall"] {
        if let Ok(Value::Function(orig)) = globals.raw_get::<Value>(fn_name) {
            let rt_c = pattern_rt.clone();
            let wrapped = lua
                .create_function(move |_, args: Variadic<Value>| {
                    rt_c.check_not_aborted()?;
                    let res = orig.call::<MultiValue>(MultiValue::from_iter(args));
                    rt_c.check_not_aborted()?;
                    res
                })
                .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
            let _ = globals.raw_set(fn_name, wrapped);
        }
    }

    let hook_rt = pattern_rt.clone();
    lua.set_global_hook(
        HookTriggers::new().every_nth_instruction(10_000),
        move |_lua, _debug| {
            let count = inst_counter.fetch_add(10_000, Ordering::Relaxed) + 10_000;
            if hook_rt.is_cancelled_flag() {
                hook_rt.aborted.store(true, Ordering::Relaxed);
                return Err(mlua::Error::RuntimeError("__AEGISUB_CANCEL__".to_owned()));
            }
            if hook_rt.aborted.load(Ordering::Relaxed)
                || count > max_inst
                || start_time.elapsed() > timeout
            {
                hook_rt.aborted.store(true, Ordering::Relaxed);
                return Err(mlua::Error::RuntimeError(
                    "`LuaJIT` sandbox limit exceeded (timeout or instruction budget)".to_owned(),
                ));
            }
            Ok(VmState::Continue)
        },
    )
    .map_err(|e| KaraError::SandboxInit(e.to_string()))?;

    Ok((
        lua,
        SandboxState {
            logs: Rc::new(RefCell::new(Vec::new())),
            cancelled,
            video: config.video.clone(),
            font_bytes: if config.font_bytes.is_empty() {
                static EMPTY_FONT_BYTES: std::sync::OnceLock<Arc<HashMap<String, Vec<u8>>>> =
                    std::sync::OnceLock::new();
                Arc::clone(EMPTY_FONT_BYTES.get_or_init(|| Arc::new(HashMap::new())))
            } else {
                Arc::new(config.font_bytes.clone())
            },
            font_loader: config.font_loader.clone(),
            aegisub_tbl: Rc::new(RefCell::new(None)),
            pending_text_extents: Rc::new(RefCell::new(None)),
            flags,
            pattern_rt,
        },
    ))
}

fn normalize_style_color(raw: &str) -> String {
    let s = raw.trim();
    let hex = s
        .strip_prefix("&H")
        .or_else(|| s.strip_prefix("&h"))
        .unwrap_or(s);
    let hex = hex.strip_suffix('&').unwrap_or(hex);
    if !hex.is_empty() && hex.len() <= 8 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        let mut out = String::with_capacity(11);
        out.push_str("&H");
        for _ in 0..(8 - hex.len()) {
            out.push('0');
        }
        for b in hex.bytes() {
            out.push(char::from(b.to_ascii_uppercase()));
        }
        out.push('&');
        return out;
    }
    s.to_owned()
}

fn create_style_lua_table(lua: &Lua, style: &AssStyle) -> Result<Table, KaraError> {
    let tbl = lua
        .create_table_with_capacity(0, 26)
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let _ = tbl.raw_set("class", "style");
    let _ = tbl.raw_set("section", "[V4+ Styles]");
    let _ = tbl.raw_set("name", style.name());
    let _ = tbl.raw_set("fontname", style.fontname());
    let _ = tbl.raw_set("fontsize", style.fontsize());
    let _ = tbl.raw_set("color1", normalize_style_color(style.primary_colour()));
    let _ = tbl.raw_set("color2", normalize_style_color(style.secondary_colour()));
    let _ = tbl.raw_set("color3", normalize_style_color(style.outline_colour()));
    let _ = tbl.raw_set("color4", normalize_style_color(style.back_colour()));
    let _ = tbl.raw_set("bold", style.bold() != 0);
    let _ = tbl.raw_set("italic", style.italic() != 0);
    let _ = tbl.raw_set("underline", style.underline() != 0);
    let _ = tbl.raw_set("strikeout", style.strike_out() != 0);
    let _ = tbl.raw_set("scale_x", style.scale_x());
    let _ = tbl.raw_set("scale_y", style.scale_y());
    let _ = tbl.raw_set("spacing", style.spacing());
    let _ = tbl.raw_set("angle", style.angle());
    let _ = tbl_set_compat_i32(&tbl, "borderstyle", "border_style", style.border_style());
    let _ = tbl.raw_set("outline", style.outline());
    let _ = tbl.raw_set("shadow", style.shadow());
    let _ = tbl_set_compat_i32(&tbl, "align", "alignment", style.alignment());
    let _ = tbl.raw_set("margin_l", style.margin_l());
    let _ = tbl.raw_set("margin_r", style.margin_r());
    let _ = tbl.raw_set("margin_t", style.margin_v());
    let _ = tbl.raw_set("margin_b", style.margin_v());
    let _ = tbl.raw_set("margin_v", style.margin_v());
    let _ = tbl.raw_set("encoding", style.encoding());
    Ok(tbl)
}

#[inline]
fn tbl_set_compat_i32(tbl: &Table, k1: &str, k2: &str, v: i32) -> mlua::Result<()> {
    tbl.raw_set(k1, v)?;
    tbl.raw_set(k2, v)
}

#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    clippy::similar_names
)]
pub(crate) fn install_tenv_helpers(
    lua: &Lua,
    sb: &SandboxState,
    meta: &ScriptMeta,
    ctl_state: &Rc<RefCell<LineControl>>,
    usage: LuaTableUsage,
    has_furi_tpl: bool,
    materialize_all: bool,
    styles_list: &[&AssStyle],
    default_style: &AssStyle,
) -> Result<LuaEnvTables, KaraError> {
    let globals = lua.globals();
    let _ = globals.raw_set("tenv", globals.clone());
    let _ = globals.raw_set("_G", globals.clone());

    let meta_tbl = lua
        .create_table_with_capacity(0, 3)
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let _ = meta_tbl.raw_set("res_x", meta.res_x);
    let _ = meta_tbl.raw_set("res_y", meta.res_y);
    let _ = meta_tbl.raw_set("video_x_correct_factor", meta.video_x_correct_factor);
    let _ = globals.raw_set("meta", meta_tbl);

    let fxgroup_tbl = lua
        .create_table()
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let _ = globals.raw_set("fxgroup", fxgroup_tbl.clone());

    let need_style_tables = usage.need_styleref
        || usage.need_line_kara
        || usage.need_char
        || usage.need_basesyl
        || (usage.syl_fields & SYL_FIELD_STYLE != 0);
    let mut style_tbls: Vec<(String, Table)> = Vec::new();
    let default_style_tbl = if need_style_tables {
        let def_tbl = create_style_lua_table(lua, default_style)?;
        let styles_tbl = lua
            .create_table_with_capacity(styles_list.len(), styles_list.len() + 1)
            .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        style_tbls.reserve(styles_list.len());
        for (idx, st) in styles_list.iter().enumerate() {
            let st_tbl = create_style_lua_table(lua, st)?;
            let _ = styles_tbl.raw_set(idx + 1, st_tbl.clone());
            let _ = styles_tbl.raw_set(st.name(), st_tbl.clone());
            style_tbls.push((st.name().to_owned(), st_tbl));
        }
        let _ = styles_tbl.raw_set("n", styles_list.len());
        let _ = globals.raw_set("styles", styles_tbl);
        Some(def_tbl)
    } else {
        None
    };
    let current_style_tbl = RefCell::new(default_style_tbl.clone());

    let line_tbl = if usage.need_line {
        let tbl = lua
            .create_table_with_capacity(0, 32)
            .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        let _ = globals.raw_set("line", tbl.clone());
        Some(tbl)
    } else {
        None
    };
    let orgline_tbl = if usage.need_orgline {
        let tbl = lua
            .create_table_with_capacity(0, 32)
            .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        let _ = globals.raw_set("orgline", tbl.clone());
        Some(tbl)
    } else {
        None
    };
    let syl_tbl = if usage.syl_fields != 0 || has_furi_tpl || usage.need_char {
        let tbl = lua
            .create_table_with_capacity(0, 24)
            .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        let _ = tbl.raw_set("isfuri", false);
        let _ = globals.raw_set("syl", tbl.clone());
        Some(tbl)
    } else {
        None
    };
    let basesyl_tbl = if usage.need_basesyl {
        let tbl = lua
            .create_table_with_capacity(0, 24)
            .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        let _ = tbl.raw_set("isfuri", false);
        let _ = globals.raw_set("basesyl", tbl.clone());
        Some(tbl)
    } else {
        None
    };
    let (char_tbl, char_parent_syl_tbl) = if usage.need_char {
        let ctbl = lua
            .create_table_with_capacity(0, 22)
            .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        let psyl = lua
            .create_table_with_capacity(0, 22)
            .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        let _ = globals.raw_set("char", ctbl.clone());
        (Some(ctbl), Some(psyl))
    } else {
        (None, None)
    };
    let furi_tbl = if has_furi_tpl || usage.need_line_furi {
        let tbl = lua
            .create_table_with_capacity(0, 22)
            .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        let _ = globals.raw_set("furi", tbl.clone());
        Some(tbl)
    } else {
        None
    };

    let lazy_ctx = LazyLoaderCtx {
        video: sb.video.clone(),
        font_bytes: Arc::clone(&sb.font_bytes),
        font_loader: sb.font_loader.clone(),
        logs: Rc::clone(&sb.logs),
        aegisub_tbl: Rc::clone(&sb.aegisub_tbl),
        pending_text_extents: Rc::clone(&sb.pending_text_extents),
        ctl_state: Rc::clone(ctl_state),
        line_tbl: line_tbl.clone(),
        flags: Rc::clone(&sb.flags),
        pattern_rt: sb.pattern_rt.clone(),
    };

    if materialize_all {
        materialize_all_lazy_globals(lua, &lazy_ctx)
            .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    } else {
        let g_mt = lua
            .create_table_with_capacity(0, 1)
            .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        let lazy_for_g = lazy_ctx;
        let g_index = lua
            .create_function(
                move |lua, (tbl, key): (Table, Value)| -> mlua::Result<Value> {
                    let Value::String(ref key_s) = key else {
                        return Ok(Value::Nil);
                    };
                    match key_s.as_bytes().as_ref() {
                        b"Yutils" | b"yutils" => Ok(Value::Table(ensure_yutils(lua, &lazy_for_g)?)),
                        b"unicode" => Ok(Value::Table(ensure_unicode(lua, &lazy_for_g)?)),
                        b"aegisub" => Ok(Value::Table(ensure_aegisub(lua, &lazy_for_g)?)),
                        b"os" => Ok(Value::Table(ensure_os(lua, &lazy_for_g)?)),
                        b"bit" | b"bit32" => Ok(Value::Table(ensure_bit(lua, &lazy_for_g)?)),
                        b"recall" | b"remember" | b"set_temp" => {
                            ensure_recall_helpers(lua, &lazy_for_g)?;
                            tbl.raw_get(key)
                        }
                        b"utils" | b"karaskel" | b"clamp" | b"interpolate" | b"ass_color"
                        | b"ass_alpha" | b"ass_style_color" | b"interpolate_color"
                        | b"interpolate_alpha" | b"head_tail_split" => {
                            ensure_utils_extras(lua, &lazy_for_g)?;
                            tbl.raw_get(key)
                        }
                        b"retime" | b"relayer" | b"restyle" | b"maxloop" | b"loopctl" => {
                            ensure_line_ctl_fns(lua, &lazy_for_g)?;
                            tbl.raw_get(key)
                        }
                        b"require" | b"include" => {
                            Ok(Value::Function(ensure_require_fn(lua, &lazy_for_g)?))
                        }
                        _ => Ok(Value::Nil),
                    }
                },
            )
            .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        let _ = g_mt.raw_set("__index", g_index);
        let _ = globals.set_metatable(Some(g_mt));
    }

    Ok(LuaEnvTables {
        line: line_tbl,
        orgline: orgline_tbl,
        syl: syl_tbl,
        basesyl: basesyl_tbl,
        char_tbl,
        char_parent_syl_tbl,
        furi_tbl,
        fxgroup: fxgroup_tbl,
        style_tbls,
        default_style_tbl,
        current_style_tbl,
        need_style_tables,
        usage,
    })
}

fn find_style_table<'a>(tables: &'a LuaEnvTables, style_name: &str) -> Option<&'a Table> {
    for (name, tbl) in &tables.style_tbls {
        if name.eq_ignore_ascii_case(style_name) {
            return Some(tbl);
        }
    }
    tables.default_style_tbl.as_ref()
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn populate_line_table(
    lua: &Lua,
    tbl: &Table,
    line: &PreprocessedLine,
    orig_ev: &AssEvent,
    line_style: &AssStyle,
    style_tbl: Option<&Table>,
    karaskel_out: &KaraskelOutput,
    usage: LuaTableUsage,
) {
    let _ = tbl.raw_set("class", "dialogue");
    let _ = tbl.raw_set("comment", false);
    let _ = tbl.raw_set("i", line.line_index + 1);
    let _ = tbl.raw_set("start_time", line.start_ms);
    let _ = tbl.raw_set("end_time", line.end_ms);
    let _ = tbl.raw_set("duration", line.duration_ms);
    let _ = tbl.raw_set("left", line.left);
    let _ = tbl.raw_set("center", line.center);
    let _ = tbl.raw_set("right", line.right);
    let _ = tbl.raw_set("top", line.top);
    let _ = tbl.raw_set("middle", line.middle);
    let _ = tbl.raw_set("bottom", line.bottom);
    let _ = tbl.raw_set("width", line.width);
    let _ = tbl.raw_set("height", line.height);
    let _ = tbl.raw_set("x", line.x);
    let _ = tbl.raw_set("y", line.y);
    let _ = tbl.raw_set("halign", line.halign());
    let _ = tbl.raw_set("valign", line.valign());
    let _ = tbl.raw_set("hcenter", line.center);
    let _ = tbl.raw_set("vcenter", line.middle);
    let _ = tbl.raw_set("style", orig_ev.style());
    let _ = tbl.raw_set("actor", orig_ev.name());
    let _ = tbl.raw_set("effect", orig_ev.effect());
    let _ = tbl.raw_set("margin_l", orig_ev.margin_l());
    let _ = tbl.raw_set("margin_r", orig_ev.margin_r());
    let _ = tbl.raw_set("margin_v", orig_ev.margin_v());
    let _ = tbl.raw_set("margin_t", orig_ev.margin_v());
    let _ = tbl.raw_set("margin_b", orig_ev.margin_v());
    let eff_l = if orig_ev.margin_l() > 0 {
        orig_ev.margin_l()
    } else {
        line_style.margin_l()
    };
    let eff_r = if orig_ev.margin_r() > 0 {
        orig_ev.margin_r()
    } else {
        line_style.margin_r()
    };
    let eff_v = if orig_ev.margin_v() > 0 {
        orig_ev.margin_v()
    } else {
        line_style.margin_v()
    };
    let _ = tbl.raw_set("eff_margin_l", eff_l);
    let _ = tbl.raw_set("eff_margin_r", eff_r);
    let _ = tbl.raw_set("eff_margin_t", eff_v);
    let _ = tbl.raw_set("eff_margin_b", eff_v);
    let _ = tbl.raw_set("eff_margin_v", eff_v);
    let _ = tbl.raw_set("ascent", line.height - line.descent);
    let _ = tbl.raw_set("descent", line.descent);
    let _ = tbl.raw_set("extlead", line.ext_lead);
    let _ = tbl.raw_set("ext_lead", line.ext_lead);
    let _ = tbl.raw_set("text", orig_ev.text());
    let _ = tbl.raw_set("text_stripped", karaskel_out.line_text(line));
    let _ = tbl.raw_set("layer", orig_ev.layer());
    if usage.need_styleref
        && let Some(st) = style_tbl
    {
        let _ = tbl.raw_set("styleref", st.clone());
    }
    if usage.need_line_kara {
        let syls = karaskel_out.line_syllables(line);
        if let Ok(kara_tbl) = lua.create_table_with_capacity(syls.len() + 1, 2) {
            let mut has_zero = false;
            for syl in syls {
                if syl.i == 0 {
                    has_zero = true;
                }
                if let Ok(stbl) = lua.create_table_with_capacity(0, 22) {
                    populate_syl_table(
                        lua,
                        &stbl,
                        line,
                        syl,
                        karaskel_out.syllable_text(syl),
                        karaskel_out.syllable_fx(syl),
                        style_tbl,
                        karaskel_out,
                        SYL_FIELD_ALL,
                    );
                    let _ = kara_tbl.raw_set(syl.i, stbl);
                }
            }
            if !has_zero && let Ok(zero_tbl) = lua.create_table_with_capacity(0, 18) {
                let sentinel = KaraskelSyllable::synthetic_char(0, 0, 0.0, 0.0, line.height);
                populate_syl_table(
                    lua,
                    &zero_tbl,
                    line,
                    &sentinel,
                    "",
                    "",
                    style_tbl,
                    karaskel_out,
                    SYL_FIELD_ALL,
                );
                let _ = kara_tbl.raw_set(0usize, zero_tbl);
            }
            let _ = kara_tbl.raw_set("n", karaskel_out.line_kara_count(line));
            let _ = tbl.raw_set("kara", kara_tbl);
        }
    }
    if usage.need_line_furi {
        let syls = karaskel_out.line_syllables(line);
        if let Ok(furi_arr) = lua.create_table() {
            let mut idx = 0usize;
            for syl in syls {
                for f in karaskel_out.syllable_furigana(syl) {
                    idx += 1;
                    if let Ok(ftbl) = lua.create_table_with_capacity(0, 18) {
                        populate_furi_table(&ftbl, line, syl.i, f, karaskel_out.furigana_text(f));
                        let _ = furi_arr.raw_set(idx, ftbl);
                    }
                }
            }
            let _ = furi_arr.raw_set("n", idx);
            let _ = tbl.raw_set("furi", furi_arr);
        }
    }
}

pub(crate) fn set_line_globals(
    lua: &Lua,
    tables: &LuaEnvTables,
    line: &PreprocessedLine,
    orig_ev: &AssEvent,
    line_style: &AssStyle,
    karaskel_out: &KaraskelOutput,
) {
    let style_tbl = if tables.need_style_tables {
        let st = find_style_table(tables, line_style.name()).cloned();
        (*tables.current_style_tbl.borrow_mut()).clone_from(&st);
        st
    } else {
        None
    };
    if let Some(ref line_tbl) = tables.line {
        populate_line_table(
            lua,
            line_tbl,
            line,
            orig_ev,
            line_style,
            style_tbl.as_ref(),
            karaskel_out,
            tables.usage,
        );
    }
    if let Some(ref org_tbl) = tables.orgline {
        populate_line_table(
            lua,
            org_tbl,
            line,
            orig_ev,
            line_style,
            style_tbl.as_ref(),
            karaskel_out,
            tables.usage,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn populate_syl_table(
    lua: &Lua,
    tbl: &Table,
    line: &PreprocessedLine,
    syl: &KaraskelSyllable,
    syl_text: &str,
    syl_fx: &str,
    style_tbl: Option<&Table>,
    karaskel_out: &KaraskelOutput,
    fields: u32,
) {
    if fields == 0 {
        return;
    }
    if fields & SYL_FIELD_I != 0 {
        let _ = tbl.raw_set("i", syl.i);
    }
    if fields & SYL_FIELD_START_TIME != 0 {
        let _ = tbl.raw_set("start_time", syl.start_time);
    }
    if fields & SYL_FIELD_END_TIME != 0 {
        let _ = tbl.raw_set("end_time", syl.end_time);
    }
    if fields & SYL_FIELD_DURATION != 0 {
        let _ = tbl.raw_set("duration", syl.duration);
    }
    if fields & SYL_FIELD_MID_TIME != 0 {
        let _ = tbl.raw_set("mid_time", syl.mid_time);
    }
    if fields & SYL_FIELD_KDUR != 0 {
        let _ = tbl.raw_set("kdur", syl.kdur);
    }
    if fields & SYL_FIELD_TAG != 0 {
        let _ = tbl.raw_set("tag", syl.tag);
    }
    if fields & SYL_FIELD_INLINE_FX != 0 {
        let _ = tbl.raw_set("inline_fx", syl_fx);
    }
    if fields & SYL_FIELD_LEFT != 0 {
        let _ = tbl.raw_set("left", syl.left);
    }
    if fields & SYL_FIELD_CENTER != 0 {
        let _ = tbl.raw_set("center", syl.center);
    }
    if fields & SYL_FIELD_RIGHT != 0 {
        let _ = tbl.raw_set("right", syl.right);
    }
    if fields & SYL_FIELD_WIDTH != 0 {
        let _ = tbl.raw_set("width", syl.width);
    }
    if fields & SYL_FIELD_HEIGHT != 0 {
        let _ = tbl.raw_set("height", syl.height);
    }
    if fields & SYL_FIELD_X != 0 {
        let _ = tbl.raw_set("x", crate::syl_x_coord(line, syl));
    }
    if fields & SYL_FIELD_Y != 0 {
        let _ = tbl.raw_set("y", crate::syl_y_coord(line, None));
    }
    if fields & SYL_FIELD_TEXT != 0 {
        let _ = tbl.raw_set("text", syl_text);
    }
    if fields & SYL_FIELD_TEXT_STRIPPED != 0 {
        let _ = tbl.raw_set("text_stripped", syl_text);
    }
    if fields & SYL_FIELD_PRESPACE != 0 {
        let _ = tbl.raw_set("prespace", karaskel_out.syllable_prespace(syl));
    }
    if fields & SYL_FIELD_POSTSPACE != 0 {
        let _ = tbl.raw_set("postspace", karaskel_out.syllable_postspace(syl));
    }
    if fields & SYL_FIELD_TEXT_SPACESTRIPPED != 0 {
        let _ = tbl.raw_set(
            "text_spacestripped",
            karaskel_out.syllable_text_spacestripped(syl),
        );
    }
    if fields & SYL_FIELD_STYLE != 0
        && let Some(st) = style_tbl
    {
        let _ = tbl.raw_set("style", st.clone());
    }
    if fields & SYL_FIELD_HIGHLIGHTS != 0 {
        let hls = karaskel_out.syllable_highlights(syl);
        if let Ok(hl_tbl) = lua.create_table_with_capacity(hls.len(), 1) {
            for (idx, hl) in hls.iter().enumerate() {
                if let Ok(item) = lua.create_table_with_capacity(0, 3) {
                    let _ = item.raw_set("start_time", hl.start_time);
                    let _ = item.raw_set("end_time", hl.end_time);
                    let _ = item.raw_set("duration", hl.duration);
                    let _ = hl_tbl.raw_set(idx + 1, item);
                }
            }
            let _ = hl_tbl.raw_set("n", hls.len());
            let _ = tbl.raw_set("highlights", hl_tbl);
        }
    }
}

pub(crate) fn reset_syl_isfuri(tables: &LuaEnvTables) {
    if let Some(ref syl_tbl) = tables.syl {
        let _ = syl_tbl.raw_set("isfuri", false);
    }
    if let Some(ref basesyl_tbl) = tables.basesyl {
        let _ = basesyl_tbl.raw_set("isfuri", false);
    }
}

pub(crate) fn set_syl_globals(
    lua: &Lua,
    tables: &LuaEnvTables,
    line: &PreprocessedLine,
    syl: &KaraskelSyllable,
    syl_text: &str,
    syl_fx: &str,
    karaskel_out: &KaraskelOutput,
) {
    set_syl_globals_inner(lua, tables, line, syl, syl_text, syl_fx, karaskel_out, true);
}

#[allow(clippy::too_many_arguments)]
fn set_syl_globals_inner(
    lua: &Lua,
    tables: &LuaEnvTables,
    line: &PreprocessedLine,
    syl: &KaraskelSyllable,
    syl_text: &str,
    syl_fx: &str,
    karaskel_out: &KaraskelOutput,
    update_basesyl: bool,
) {
    let fields = tables.usage.syl_fields;
    let need_style =
        (fields & SYL_FIELD_STYLE != 0) || (update_basesyl && tables.usage.need_basesyl);
    let style_guard = need_style.then(|| tables.current_style_tbl.borrow());
    let style_ref = style_guard.as_ref().and_then(|g| g.as_ref());
    if fields != 0
        && let Some(ref syl_tbl) = tables.syl
    {
        populate_syl_table(
            lua,
            syl_tbl,
            line,
            syl,
            syl_text,
            syl_fx,
            style_ref,
            karaskel_out,
            fields,
        );
    }
    if update_basesyl
        && tables.usage.need_basesyl
        && let Some(ref basesyl_tbl) = tables.basesyl
    {
        populate_syl_table(
            lua,
            basesyl_tbl,
            line,
            syl,
            syl_text,
            syl_fx,
            style_ref,
            karaskel_out,
            SYL_FIELD_ALL,
        );
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn set_char_globals(
    lua: &Lua,
    tables: &LuaEnvTables,
    line: &PreprocessedLine,
    char_syl: &KaraskelSyllable,
    ci: usize,
    cn: usize,
    char_text: &str,
    parent_syl: Option<&KaraskelSyllable>,
    syl_fx: &str,
    karaskel_out: &KaraskelOutput,
) {
    // For `template char` / `code char` (`parent_syl` present), bind `syl` to the character unit
    // while keeping `basesyl` bound to `parent_syl` (matching Aegisub `basesyl` semantics; callers
    // restore `syl` via `set_syl_globals` afterwards). For `template line char` (`parent_syl` is
    // `None`), never overwrite `syl` or `basesyl`; only `char` receives the per-character metrics.
    if let Some(ps) = parent_syl {
        if tables.usage.need_basesyl
            && let Some(ref basesyl_tbl) = tables.basesyl
        {
            let ps_text = karaskel_out.syllable_text(ps);
            let ps_fx = karaskel_out.syllable_fx(ps);
            let style_tbl = tables.current_style_tbl.borrow();
            let style_ref = style_tbl.as_ref();
            populate_syl_table(
                lua,
                basesyl_tbl,
                line,
                ps,
                ps_text,
                ps_fx,
                style_ref,
                karaskel_out,
                SYL_FIELD_ALL,
            );
        }
        set_syl_globals_inner(
            lua,
            tables,
            line,
            char_syl,
            char_text,
            syl_fx,
            karaskel_out,
            false,
        );
    }
    if !tables.usage.need_char {
        return;
    }
    let Some(ref char_tbl) = tables.char_tbl else {
        return;
    };
    let style_tbl = tables.current_style_tbl.borrow();
    let style_ref = style_tbl.as_ref();
    let _ = char_tbl.raw_set("i", ci);
    let _ = char_tbl.raw_set("n", cn);
    let _ = char_tbl.raw_set("start_time", char_syl.start_time);
    let _ = char_tbl.raw_set("end_time", char_syl.end_time);
    let _ = char_tbl.raw_set("duration", char_syl.duration);
    let _ = char_tbl.raw_set("mid_time", char_syl.mid_time);
    let _ = char_tbl.raw_set("kdur", char_syl.kdur);
    let _ = char_tbl.raw_set("left", char_syl.left);
    let _ = char_tbl.raw_set("center", char_syl.center);
    let _ = char_tbl.raw_set("right", char_syl.right);
    let _ = char_tbl.raw_set("top", line.top);
    let _ = char_tbl.raw_set("middle", line.middle);
    let _ = char_tbl.raw_set("bottom", line.bottom);
    let _ = char_tbl.raw_set("width", char_syl.width);
    let _ = char_tbl.raw_set("height", char_syl.height);
    let _ = char_tbl.raw_set("x", crate::syl_x_coord(line, char_syl));
    let _ = char_tbl.raw_set("y", crate::syl_y_coord(line, None));
    let _ = char_tbl.raw_set("text", char_text);
    let _ = char_tbl.raw_set("text_stripped", char_text);
    let _ = char_tbl.raw_set("inline_fx", syl_fx);
    if let Some(st) = style_ref {
        let _ = char_tbl.raw_set("style", st.clone());
    }
    if let Some(ps) = parent_syl {
        let ps_text = karaskel_out.syllable_text(ps);
        let ps_fx = karaskel_out.syllable_fx(ps);
        if let Some(ref ps_tbl) = tables.char_parent_syl_tbl {
            populate_syl_table(
                lua,
                ps_tbl,
                line,
                ps,
                ps_text,
                ps_fx,
                style_ref,
                karaskel_out,
                SYL_FIELD_ALL,
            );
            let _ = char_tbl.raw_set("syl", ps_tbl.clone());
        }
    } else {
        let _ = char_tbl.raw_set("syl", Value::Nil);
    }
}

fn populate_furi_table(
    tbl: &Table,
    line: &PreprocessedLine,
    syl_i: usize,
    furi: &FuriganaEntry,
    furi_text: &str,
) {
    let _ = tbl.raw_set("i", syl_i);
    let _ = tbl.raw_set("start_time", furi.start_time);
    let _ = tbl.raw_set("end_time", furi.end_time);
    let _ = tbl.raw_set("duration", furi.duration);
    let _ = tbl.raw_set("mid_time", furi.start_time + furi.duration / 2);
    let _ = tbl.raw_set("kdur", furi.duration / 10);
    let _ = tbl.raw_set("left", furi.left);
    let _ = tbl.raw_set("center", furi.center);
    let _ = tbl.raw_set("right", furi.right);
    let _ = tbl.raw_set("top", furi.top);
    let _ = tbl.raw_set("middle", furi.middle);
    let _ = tbl.raw_set("bottom", furi.bottom);
    let _ = tbl.raw_set("width", furi.width);
    let _ = tbl.raw_set("height", furi.height);
    let _ = tbl.raw_set("x", crate::furi_x_coord(line, furi));
    let _ = tbl.raw_set("y", crate::syl_y_coord(line, Some(furi)));
    let _ = tbl.raw_set("text", furi_text);
    let _ = tbl.raw_set("text_stripped", furi_text);
    let _ = tbl.raw_set("isfuri", true);
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn set_furi_globals(
    tables: &LuaEnvTables,
    line: &PreprocessedLine,
    syl_i: usize,
    fi: usize,
    fn_count: usize,
    furi: &FuriganaEntry,
    furi_text: &str,
) {
    if let Some(ref syl_tbl) = tables.syl {
        populate_furi_table(syl_tbl, line, syl_i, furi, furi_text);
    }
    if let Some(ref furi_tbl) = tables.furi_tbl {
        populate_furi_table(furi_tbl, line, fi, furi, furi_text);
        let _ = furi_tbl.raw_set("n", fn_count);
        let _ = furi_tbl.raw_set("syl_i", syl_i);
    }
}
