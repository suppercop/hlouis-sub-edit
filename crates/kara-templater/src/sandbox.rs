use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use ass_core::AssEvent;
use karaskel::{FuriganaEntry, KaraskelOutput, KaraskelSyllable, PreprocessedLine, ScriptMeta};
use mlua::{HookTriggers, Lua, Table, Value, VmState};

use crate::{EngineConfig, KaraError, LineControl, RetimeMode, apply_retime_ctl};

#[derive(Clone)]
pub(crate) struct LuaEnvTables {
    pub(crate) line: Table,
    pub(crate) orgline: Table,
    pub(crate) syl: Table,
    pub(crate) basesyl: Table,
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
        let _ = globals.set(forbidden, Value::Nil);
    }
    #[cfg(feature = "luajit")]
    let _ = globals.set("jit", Value::Nil);

    if let Ok(pkg) = globals.get::<Table>("package") {
        for field in [
            "loadlib",
            "loaders",
            "searchers",
            "preload",
            "path",
            "cpath",
        ] {
            let _ = pkg.set(field, Value::Nil);
        }
    }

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
) -> Result<LuaEnvTables, KaraError> {
    let globals = lua.globals();
    let _ = globals.set("tenv", globals.clone());

    let meta_tbl = lua
        .create_table()
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let _ = meta_tbl.set("res_x", meta.res_x);
    let _ = meta_tbl.set("res_y", meta.res_y);
    let _ = meta_tbl.set("video_x_correct_factor", meta.video_x_correct_factor);
    let _ = globals.set("meta", meta_tbl);

    let fxgroup_tbl = lua
        .create_table()
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let _ = globals.set("fxgroup", fxgroup_tbl);

    let line_tbl = lua
        .create_table()
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let orgline_tbl = lua
        .create_table()
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let syl_tbl = lua
        .create_table()
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let basesyl_tbl = lua
        .create_table()
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let _ = globals.set("line", line_tbl.clone());
    let _ = globals.set("orgline", orgline_tbl.clone());
    let _ = globals.set("syl", syl_tbl.clone());
    let _ = globals.set("basesyl", basesyl_tbl.clone());

    // `retime(mode, start_adj, end_adj)`
    let ctl_retime = Rc::clone(ctl_state);
    let line_for_retime = line_tbl.clone();
    let retime_fn = lua
        .create_function(
            move |_, (mode, s_adj, e_adj): (String, Option<f64>, Option<f64>)| {
                let mut ctl = ctl_retime.borrow_mut();
                if let Some(m) = RetimeMode::from_str(&mode) {
                    apply_retime_ctl(&mut ctl, m, s_adj.unwrap_or(0.0), e_adj.unwrap_or(0.0));
                    let _ = line_for_retime.set("start_time", ctl.start_ms);
                    let _ = line_for_retime.set("end_time", ctl.end_ms);
                    let _ =
                        line_for_retime.set("duration", ctl.end_ms.saturating_sub(ctl.start_ms));
                    ctl.line_tbl_dirty_from_ctl = true;
                }
                Ok("")
            },
        )
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let _ = globals.set("retime", retime_fn);

    // `relayer(layer)`
    let ctl_relayer = Rc::clone(ctl_state);
    let line_for_relayer = line_tbl.clone();
    let relayer_fn = lua
        .create_function(move |_, layer: i32| {
            let mut ctl = ctl_relayer.borrow_mut();
            ctl.layer = layer;
            ctl.line_tbl_dirty_from_ctl = true;
            let _ = line_for_relayer.set("layer", layer);
            Ok("")
        })
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let _ = globals.set("relayer", relayer_fn);

    // `restyle(style)`
    let ctl_restyle = Rc::clone(ctl_state);
    let line_for_restyle = line_tbl.clone();
    let restyle_fn = lua
        .create_function(move |_, style: String| {
            let _ = line_for_restyle.set("style", style.as_str());
            let mut ctl = ctl_restyle.borrow_mut();
            ctl.style = style;
            ctl.line_tbl_dirty_from_ctl = true;
            Ok("")
        })
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let _ = globals.set("restyle", restyle_fn);

    // `maxloop(n)` (supports `0` to skip emission, and updates `maxj` immediately)
    let ctl_maxloop = Rc::clone(ctl_state);
    let maxloop_fn = lua
        .create_function(move |lua, n: usize| {
            let mut ctl = ctl_maxloop.borrow_mut();
            ctl.max_loops = n;
            ctl.loop_globals_dirty = true;
            let _ = lua.globals().set("maxj", n);
            Ok("")
        })
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let _ = globals.set("maxloop", maxloop_fn);

    // `loopctl(new_j, new_maxj)`
    let ctl_loopctl = Rc::clone(ctl_state);
    let loopctl_fn = lua
        .create_function(move |lua, (new_j, new_maxj): (usize, usize)| {
            let mut ctl = ctl_loopctl.borrow_mut();
            ctl.next_j = Some(new_j);
            ctl.max_loops = new_maxj;
            ctl.loop_globals_dirty = true;
            let g = lua.globals();
            let _ = g.set("j", new_j);
            let _ = g.set("maxj", new_maxj);
            Ok("")
        })
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let _ = globals.set("loopctl", loopctl_fn);

    // Install LuaJIT-compatible `bit` library when running under vendored PUC Lua 5.1.
    if globals.get::<Table>("bit").is_err() {
        let bit_tbl = lua
            .create_table()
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
        let _ = bit_tbl.set("tobit", tobit);
        let _ = bit_tbl.set("bnot", bnot);
        let _ = bit_tbl.set("band", band);
        let _ = bit_tbl.set("bor", bor);
        let _ = bit_tbl.set("bxor", bxor);
        let _ = bit_tbl.set("lshift", lshift);
        let _ = bit_tbl.set("rshift", rshift);
        let _ = bit_tbl.set("arshift", arshift);
        let _ = bit_tbl.set("rol", rol);
        let _ = bit_tbl.set("ror", ror);
        let _ = bit_tbl.set("bswap", bswap);
        let _ = bit_tbl.set("tohex", tohex);
        let _ = globals.set("bit", bit_tbl);
    }

    Ok(LuaEnvTables {
        line: line_tbl,
        orgline: orgline_tbl,
        syl: syl_tbl,
        basesyl: basesyl_tbl,
    })
}

fn populate_line_table(
    tbl: &Table,
    line: &PreprocessedLine,
    orig_ev: &AssEvent,
    karaskel_out: &KaraskelOutput,
) {
    let _ = tbl.set("i", line.line_index + 1);
    let _ = tbl.set("start_time", line.start_ms);
    let _ = tbl.set("end_time", line.end_ms);
    let _ = tbl.set("duration", line.duration_ms);
    let _ = tbl.set("left", line.left);
    let _ = tbl.set("center", line.center);
    let _ = tbl.set("right", line.right);
    let _ = tbl.set("top", line.top);
    let _ = tbl.set("middle", line.middle);
    let _ = tbl.set("bottom", line.bottom);
    let _ = tbl.set("width", line.width);
    let _ = tbl.set("height", line.height);
    let _ = tbl.set("x", line.x);
    let _ = tbl.set("y", line.y);
    let _ = tbl.set("style", orig_ev.style());
    let _ = tbl.set("actor", orig_ev.name());
    let _ = tbl.set("effect", orig_ev.effect());
    let _ = tbl.set("margin_l", orig_ev.margin_l());
    let _ = tbl.set("margin_r", orig_ev.margin_r());
    let _ = tbl.set("margin_v", orig_ev.margin_v());
    let _ = tbl.set("text", orig_ev.text());
    let _ = tbl.set("text_stripped", karaskel_out.line_text(line));
    let _ = tbl.set("layer", orig_ev.layer());
}

pub(crate) fn set_line_globals(
    tables: &LuaEnvTables,
    line: &PreprocessedLine,
    orig_ev: &AssEvent,
    karaskel_out: &KaraskelOutput,
) {
    populate_line_table(&tables.line, line, orig_ev, karaskel_out);
    populate_line_table(&tables.orgline, line, orig_ev, karaskel_out);
}

fn populate_syl_table(
    tbl: &Table,
    line: &PreprocessedLine,
    syl: &KaraskelSyllable,
    syl_text: &str,
    syl_fx: &str,
    karaskel_out: &KaraskelOutput,
) {
    let prespace = karaskel_out.syllable_prespace(syl);
    let postspace = karaskel_out.syllable_postspace(syl);
    let text_spacestripped = karaskel_out.syllable_text_spacestripped(syl);
    let _ = tbl.set("i", syl.i);
    let _ = tbl.set("start_time", syl.start_time);
    let _ = tbl.set("end_time", syl.end_time);
    let _ = tbl.set("duration", syl.duration);
    let _ = tbl.set("mid_time", syl.mid_time);
    let _ = tbl.set("kdur", syl.kdur);
    let _ = tbl.set("tag", syl.tag);
    let _ = tbl.set("inline_fx", syl_fx);
    let _ = tbl.set("left", syl.left);
    let _ = tbl.set("center", syl.center);
    let _ = tbl.set("right", syl.right);
    let _ = tbl.set("width", syl.width);
    let _ = tbl.set("height", syl.height);
    let _ = tbl.set("x", line.left + syl.center);
    let _ = tbl.set("y", line.middle);
    let _ = tbl.set("text", syl_text);
    let _ = tbl.set("text_stripped", syl_text);
    let _ = tbl.set("prespace", prespace);
    let _ = tbl.set("postspace", postspace);
    let _ = tbl.set("text_spacestripped", text_spacestripped);
}

pub(crate) fn set_syl_globals(
    tables: &LuaEnvTables,
    line: &PreprocessedLine,
    syl: &KaraskelSyllable,
    syl_text: &str,
    syl_fx: &str,
    karaskel_out: &KaraskelOutput,
) {
    populate_syl_table(&tables.syl, line, syl, syl_text, syl_fx, karaskel_out);
    populate_syl_table(&tables.basesyl, line, syl, syl_text, syl_fx, karaskel_out);
}

fn populate_furi_table(
    tbl: &Table,
    line: &PreprocessedLine,
    syl_i: usize,
    furi: &FuriganaEntry,
    furi_text: &str,
) {
    let _ = tbl.set("i", syl_i);
    let _ = tbl.set("start_time", furi.start_time);
    let _ = tbl.set("end_time", furi.end_time);
    let _ = tbl.set("duration", furi.duration);
    let _ = tbl.set("mid_time", furi.start_time + furi.duration / 2);
    let _ = tbl.set("kdur", furi.duration / 10);
    let _ = tbl.set("left", furi.left);
    let _ = tbl.set("center", furi.center);
    let _ = tbl.set("right", furi.right);
    let _ = tbl.set("top", furi.top);
    let _ = tbl.set("middle", furi.middle);
    let _ = tbl.set("bottom", furi.bottom);
    let _ = tbl.set("width", furi.width);
    let _ = tbl.set("height", furi.height);
    let _ = tbl.set("x", line.left + furi.center);
    let _ = tbl.set("y", furi.middle);
    let _ = tbl.set("text", furi_text);
    let _ = tbl.set("text_stripped", furi_text);
}

pub(crate) fn set_furi_globals(
    tables: &LuaEnvTables,
    line: &PreprocessedLine,
    syl_i: usize,
    furi: &FuriganaEntry,
    furi_text: &str,
) {
    populate_furi_table(&tables.syl, line, syl_i, furi, furi_text);
    populate_furi_table(&tables.basesyl, line, syl_i, furi, furi_text);
}
