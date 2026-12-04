use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use ass_core::AssEvent;
use karaskel::{FuriganaEntry, KaraskelOutput, KaraskelSyllable, PreprocessedLine, ScriptMeta};
use mlua::{HookTriggers, Lua, Table, Value, VmState};

use crate::{EngineConfig, KaraError, LineControl, RetimeMode, apply_retime_ctl};

/// Pure-Lua Aegisub 3.5.1 `kara-templater.lua` & `utils.lua` helper definitions installed once
/// per sandbox VM.
const AEGISUB_HELPERS_LUA: &str = r#"
local _remember = {}
local _floor = math.floor
local _format = string.format
local _match = string.match
local _tonumber = tonumber

function remember(name, value, default)
    if value ~= nil then
        if name ~= nil then _remember[name] = value end
        return value
    elseif default ~= nil then
        if name ~= nil then _remember[name] = default end
        return default
    end
    return nil
end

function recall(name, default)
    if name ~= nil and _remember[name] ~= nil then
        return _remember[name]
    end
    return default
end

function set_temp(name, value)
    if name ~= nil then
        tenv[name] = value
    end
    return ""
end

function clamp(val, min, max)
    if val < min then
        return min
    elseif val > max then
        return max
    else
        return val
    end
end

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

local function _parse_color(c)
    if type(c) ~= "string" then
        return 0, 0, 0
    end
    local _, b, g, r = _match(c, "&[Hh](%x%x)(%x%x)(%x%x)(%x%x)&?")
    if r then
        return _tonumber(r, 16), _tonumber(g, 16), _tonumber(b, 16)
    end
    local b6, g6, r6 = _match(c, "&[Hh](%x%x)(%x%x)(%x%x)&?")
    if r6 then
        return _tonumber(r6, 16), _tonumber(g6, 16), _tonumber(b6, 16)
    end
    return 0, 0, 0
end

local function _parse_alpha(a)
    if type(a) ~= "string" then
        return 0
    end
    local aa = _match(a, "&[Hh](%x%x)%x%x%x%x%x%x&?")
    if aa then
        return _tonumber(aa, 16)
    end
    aa = _match(a, "&[Hh](%x%x)&?")
    if aa then
        return _tonumber(aa, 16)
    end
    return 0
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
"#;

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
pub(crate) const SYL_FIELD_ALL: u32 = (1 << 20) - 1;

/// Static Lua-table access summary used by the fast path to skip populating unreferenced
/// `line`/`orgline`/`syl`/`basesyl` fields when no dynamic environment access is present.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LuaTableUsage {
    pub(crate) need_line: bool,
    pub(crate) need_orgline: bool,
    pub(crate) need_basesyl: bool,
    pub(crate) syl_fields: u32,
}

impl LuaTableUsage {
    pub(crate) const ALL: Self = Self {
        need_line: true,
        need_orgline: true,
        need_basesyl: true,
        syl_fields: SYL_FIELD_ALL,
    };
}

#[derive(Clone)]
pub(crate) struct LuaEnvTables {
    pub(crate) line: Table,
    pub(crate) orgline: Table,
    pub(crate) syl: Table,
    pub(crate) basesyl: Table,
    pub(crate) fxgroup: Table,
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
pub(crate) fn create_sandbox(config: &EngineConfig) -> Result<Lua, KaraError> {
    let lua = Lua::new();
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
    ] {
        let _ = globals.raw_set(forbidden, Value::Nil);
    }
    #[cfg(feature = "luajit")]
    let _ = globals.raw_set("jit", Value::Nil);

    if let Ok(pkg) = globals.raw_get::<Table>("package") {
        for field in [
            "loadlib",
            "loaders",
            "searchers",
            "preload",
            "path",
            "cpath",
        ] {
            let _ = pkg.raw_set(field, Value::Nil);
        }
    }

    // Install safe `os` subset (`os.time`, `os.clock`, `os.difftime`) for Aegisub templates
    // (e.g. `math.randomseed(_G.os.time())`) without exposing process/filesystem APIs.
    let os_tbl = lua
        .create_table_with_capacity(0, 3)
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let os_time = lua
        .create_function(|_, ()| {
            let secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            #[allow(clippy::cast_possible_wrap)]
            Ok(secs as i64)
        })
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let clock_start = Instant::now();
    let os_clock = lua
        .create_function(move |_, ()| Ok(clock_start.elapsed().as_secs_f64()))
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let os_difftime = lua
        .create_function(|_, (t2, t1): (f64, f64)| Ok(t2 - t1))
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let _ = os_tbl.raw_set("time", os_time);
    let _ = os_tbl.raw_set("clock", os_clock);
    let _ = os_tbl.raw_set("difftime", os_difftime);
    let _ = globals.raw_set("os", os_tbl);

    // Install Aegisub `unicode` library (`unicode.len`, `unicode.chars`, `unicode.sub`,
    // `unicode.to_upper_case`, `unicode.to_lower_case`).
    let unicode_tbl = lua
        .create_table_with_capacity(0, 5)
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let u_len = lua
        .create_function(|_, s: mlua::LuaString| {
            let text = s.to_str().map_err(mlua::Error::external)?;
            #[allow(clippy::cast_possible_wrap)]
            Ok(text.chars().count() as i64)
        })
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let u_sub = lua
        .create_function(|_, (s, i, j): (mlua::LuaString, isize, Option<isize>)| {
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
        })
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let u_upper = lua
        .create_function(|_, s: mlua::LuaString| {
            let text = s.to_str().map_err(mlua::Error::external)?;
            Ok(text.to_uppercase())
        })
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let u_lower = lua
        .create_function(|_, s: mlua::LuaString| {
            let text = s.to_str().map_err(mlua::Error::external)?;
            Ok(text.to_lowercase())
        })
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let u_chars = lua
        .create_function(|lua, s: mlua::LuaString| {
            let owned = s.to_str().map_err(mlua::Error::external)?.to_owned();
            let mut byte_idx = 0usize;
            lua.create_function_mut(move |_, ()| {
                if byte_idx >= owned.len() {
                    return Ok(None);
                }
                let ch = owned[byte_idx..].chars().next();
                if let Some(c) = ch {
                    let next = byte_idx + c.len_utf8();
                    let slice = owned[byte_idx..next].to_owned();
                    byte_idx = next;
                    Ok(Some(slice))
                } else {
                    Ok(None)
                }
            })
        })
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let _ = unicode_tbl.raw_set("len", u_len);
    let _ = unicode_tbl.raw_set("sub", u_sub);
    let _ = unicode_tbl.raw_set("to_upper_case", u_upper);
    let _ = unicode_tbl.raw_set("to_lower_case", u_lower);
    let _ = unicode_tbl.raw_set("chars", u_chars);
    let _ = globals.raw_set("unicode", unicode_tbl);

    let inst_counter = Arc::new(AtomicU64::new(0));
    let start_time = Instant::now();
    let max_inst = config.max_instructions;
    let timeout = config.timeout;

    lua.set_hook(
        HookTriggers::new().every_nth_instruction(10_000),
        move |_lua, _debug| {
            let count = inst_counter.fetch_add(10_000, Ordering::Relaxed) + 10_000;
            if count > max_inst || start_time.elapsed() > timeout {
                return Err(mlua::Error::RuntimeError(
                    "`LuaJIT` sandbox limit exceeded (timeout or instruction budget)".to_owned(),
                ));
            }
            Ok(VmState::Continue)
        },
    )
    .map_err(|e| KaraError::SandboxInit(e.to_string()))?;

    Ok(lua)
}

#[allow(clippy::too_many_lines, clippy::similar_names)]
pub(crate) fn install_tenv_helpers(
    lua: &Lua,
    meta: &ScriptMeta,
    ctl_state: &Rc<RefCell<LineControl>>,
    usage: LuaTableUsage,
) -> Result<LuaEnvTables, KaraError> {
    let globals = lua.globals();
    let _ = globals.raw_set("tenv", globals.clone());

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

    let line_tbl = lua
        .create_table_with_capacity(0, 24)
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let orgline_tbl = lua
        .create_table_with_capacity(0, 24)
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let syl_tbl = lua
        .create_table_with_capacity(0, 20)
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let basesyl_tbl = lua
        .create_table_with_capacity(0, 20)
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let _ = globals.raw_set("line", line_tbl.clone());
    let _ = globals.raw_set("orgline", orgline_tbl.clone());
    let _ = globals.raw_set("syl", syl_tbl.clone());
    let _ = globals.raw_set("basesyl", basesyl_tbl.clone());

    // `retime(mode, start_adj, end_adj)`
    let ctl_retime = Rc::clone(ctl_state);
    let line_for_retime = line_tbl.clone();
    let need_line_tbl = usage.need_line;
    let retime_fn = lua
        .create_function(
            move |_, (mode, s_adj, e_adj): (String, Option<f64>, Option<f64>)| {
                let mut ctl = ctl_retime.borrow_mut();
                if let Some(m) = RetimeMode::from_str(&mode) {
                    apply_retime_ctl(&mut ctl, m, s_adj.unwrap_or(0.0), e_adj.unwrap_or(0.0));
                    if need_line_tbl {
                        let _ = line_for_retime.raw_set("start_time", ctl.start_ms);
                        let _ = line_for_retime.raw_set("end_time", ctl.end_ms);
                        let _ = line_for_retime
                            .raw_set("duration", ctl.end_ms.saturating_sub(ctl.start_ms));
                        ctl.line_tbl_dirty_from_ctl = true;
                    }
                }
                Ok("")
            },
        )
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let _ = globals.raw_set("retime", retime_fn);

    // `relayer(layer)`
    let ctl_relayer = Rc::clone(ctl_state);
    let line_for_relayer = line_tbl.clone();
    let relayer_fn = lua
        .create_function(move |_, layer: i32| {
            let mut ctl = ctl_relayer.borrow_mut();
            ctl.layer = layer;
            if need_line_tbl {
                ctl.line_tbl_dirty_from_ctl = true;
                let _ = line_for_relayer.raw_set("layer", layer);
            }
            Ok("")
        })
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let _ = globals.raw_set("relayer", relayer_fn);

    // `restyle(style)`
    let ctl_restyle = Rc::clone(ctl_state);
    let line_for_restyle = line_tbl.clone();
    let restyle_fn = lua
        .create_function(move |_, style: String| {
            if need_line_tbl {
                let _ = line_for_restyle.raw_set("style", style.as_str());
            }
            let mut ctl = ctl_restyle.borrow_mut();
            ctl.style = style;
            ctl.line_tbl_dirty_from_ctl = need_line_tbl;
            Ok("")
        })
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let _ = globals.raw_set("restyle", restyle_fn);

    // `maxloop(n)` (supports `0` to skip emission, and updates `maxj` immediately)
    let ctl_maxloop = Rc::clone(ctl_state);
    let maxloop_fn = lua
        .create_function(move |lua, n: usize| {
            let mut ctl = ctl_maxloop.borrow_mut();
            ctl.max_loops = n;
            ctl.loop_globals_dirty = true;
            let _ = lua.globals().raw_set("maxj", n);
            Ok("")
        })
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let _ = globals.raw_set("maxloop", maxloop_fn);

    // `loopctl(new_j, new_maxj)`
    let ctl_loopctl = Rc::clone(ctl_state);
    let loopctl_fn = lua
        .create_function(move |lua, (new_j, new_maxj): (usize, usize)| {
            let mut ctl = ctl_loopctl.borrow_mut();
            ctl.next_j = Some(new_j);
            ctl.max_loops = new_maxj;
            ctl.loop_globals_dirty = true;
            let g = lua.globals();
            let _ = g.raw_set("j", new_j);
            let _ = g.raw_set("maxj", new_maxj);
            Ok("")
        })
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let _ = globals.raw_set("loopctl", loopctl_fn);

    // Install Aegisub 3.5.1 `kara-templater.lua` / `utils.lua` helpers in one pure-Lua chunk.
    lua.load(AEGISUB_HELPERS_LUA)
        .exec()
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;

    // Install LuaJIT-compatible `bit` library when running under vendored PUC Lua 5.1.
    if globals.raw_get::<Table>("bit").is_err() {
        let bit_tbl = lua
            .create_table_with_capacity(0, 12)
            .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        let tobit = lua
            .create_function(|_, x: f64| Ok(lua_f64_to_i32(x)))
            .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        let bnot = lua
            .create_function(|_, x: f64| Ok(!lua_f64_to_i32(x)))
            .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        let band = lua
            .create_function(|_, args: mlua::Variadic<f64>| {
                Ok(args
                    .into_iter()
                    .fold(!0i32, |acc, v| acc & lua_f64_to_i32(v)))
            })
            .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        let bor = lua
            .create_function(|_, args: mlua::Variadic<f64>| {
                Ok(args
                    .into_iter()
                    .fold(0i32, |acc, v| acc | lua_f64_to_i32(v)))
            })
            .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        let bxor = lua
            .create_function(|_, args: mlua::Variadic<f64>| {
                Ok(args
                    .into_iter()
                    .fold(0i32, |acc, v| acc ^ lua_f64_to_i32(v)))
            })
            .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        let lshift = lua
            .create_function(|_, (x, n): (f64, f64)| {
                let shift = lua_f64_to_i32(n).cast_unsigned() & 31;
                Ok(lua_f64_to_i32(x).wrapping_shl(shift))
            })
            .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        let rshift = lua
            .create_function(|_, (x, n): (f64, f64)| {
                let shift = lua_f64_to_i32(n).cast_unsigned() & 31;
                Ok(lua_f64_to_i32(x)
                    .cast_unsigned()
                    .wrapping_shr(shift)
                    .cast_signed())
            })
            .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        let arshift = lua
            .create_function(|_, (x, n): (f64, f64)| {
                let shift = lua_f64_to_i32(n).cast_unsigned() & 31;
                Ok(lua_f64_to_i32(x).wrapping_shr(shift))
            })
            .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        let rol = lua
            .create_function(|_, (x, n): (f64, f64)| {
                let shift = lua_f64_to_i32(n).cast_unsigned() & 31;
                Ok(lua_f64_to_i32(x)
                    .cast_unsigned()
                    .rotate_left(shift)
                    .cast_signed())
            })
            .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        let ror = lua
            .create_function(|_, (x, n): (f64, f64)| {
                let shift = lua_f64_to_i32(n).cast_unsigned() & 31;
                Ok(lua_f64_to_i32(x)
                    .cast_unsigned()
                    .rotate_right(shift)
                    .cast_signed())
            })
            .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        let bswap = lua
            .create_function(|_, x: f64| Ok(lua_f64_to_i32(x).swap_bytes()))
            .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        let tohex = lua
            .create_function(|_, (x, n): (f64, Option<i32>)| {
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
            })
            .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        let _ = bit_tbl.raw_set("tobit", tobit);
        let _ = bit_tbl.raw_set("bnot", bnot);
        let _ = bit_tbl.raw_set("band", band);
        let _ = bit_tbl.raw_set("bor", bor);
        let _ = bit_tbl.raw_set("bxor", bxor);
        let _ = bit_tbl.raw_set("lshift", lshift);
        let _ = bit_tbl.raw_set("rshift", rshift);
        let _ = bit_tbl.raw_set("arshift", arshift);
        let _ = bit_tbl.raw_set("rol", rol);
        let _ = bit_tbl.raw_set("ror", ror);
        let _ = bit_tbl.raw_set("bswap", bswap);
        let _ = bit_tbl.raw_set("tohex", tohex);
        let _ = globals.raw_set("bit", bit_tbl);
    }

    Ok(LuaEnvTables {
        line: line_tbl,
        orgline: orgline_tbl,
        syl: syl_tbl,
        basesyl: basesyl_tbl,
        fxgroup: fxgroup_tbl,
        usage,
    })
}

fn populate_line_table(
    tbl: &Table,
    line: &PreprocessedLine,
    orig_ev: &AssEvent,
    karaskel_out: &KaraskelOutput,
) {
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
    let _ = tbl.raw_set("text", orig_ev.text());
    let _ = tbl.raw_set("text_stripped", karaskel_out.line_text(line));
    let _ = tbl.raw_set("layer", orig_ev.layer());
}

pub(crate) fn set_line_globals(
    tables: &LuaEnvTables,
    line: &PreprocessedLine,
    orig_ev: &AssEvent,
    karaskel_out: &KaraskelOutput,
) {
    if tables.usage.need_line {
        populate_line_table(&tables.line, line, orig_ev, karaskel_out);
    }
    if tables.usage.need_orgline {
        populate_line_table(&tables.orgline, line, orig_ev, karaskel_out);
    }
}

fn populate_syl_table(
    tbl: &Table,
    line: &PreprocessedLine,
    syl: &KaraskelSyllable,
    syl_text: &str,
    syl_fx: &str,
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
        let _ = tbl.raw_set("x", line.left + syl.center);
    }
    if fields & SYL_FIELD_Y != 0 {
        let _ = tbl.raw_set("y", line.middle);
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
}

pub(crate) fn set_syl_globals(
    tables: &LuaEnvTables,
    line: &PreprocessedLine,
    syl: &KaraskelSyllable,
    syl_text: &str,
    syl_fx: &str,
    karaskel_out: &KaraskelOutput,
) {
    let fields = tables.usage.syl_fields;
    if fields != 0 {
        populate_syl_table(
            &tables.syl,
            line,
            syl,
            syl_text,
            syl_fx,
            karaskel_out,
            fields,
        );
    }
    if tables.usage.need_basesyl {
        populate_syl_table(
            &tables.basesyl,
            line,
            syl,
            syl_text,
            syl_fx,
            karaskel_out,
            SYL_FIELD_ALL,
        );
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
    let _ = tbl.raw_set("x", line.left + furi.center);
    let _ = tbl.raw_set("y", furi.middle);
    let _ = tbl.raw_set("text", furi_text);
    let _ = tbl.raw_set("text_stripped", furi_text);
}

pub(crate) fn set_furi_globals(
    tables: &LuaEnvTables,
    line: &PreprocessedLine,
    syl_i: usize,
    furi: &FuriganaEntry,
    furi_text: &str,
) {
    populate_furi_table(&tables.syl, line, syl_i, furi, furi_text);
    if tables.usage.need_basesyl {
        populate_furi_table(&tables.basesyl, line, syl_i, furi, furi_text);
    }
}
