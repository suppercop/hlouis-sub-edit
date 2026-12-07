//! Embedded Aegisub Automation 4 Lua libraries (`aegisub.*`, `re`, `unicode`, `utils`,
//! `karaskel`, `cleantags`, `bit`, `clipboard`) and sandboxed `include`/`require` resolution.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ass_core::{
    AssStyle, KaraokeKind, OverrideItem, TextBlock, parse_karaoke_tag, parse_text_blocks,
};
use karaskel::TextExtents;
use mlua::chunk::ChunkMode;
use mlua::{
    Function, Lua, LuaString, MultiValue, ObjectLike, Table, UserData, UserDataMethods, Value,
    Variadic,
};
use regex::RegexBuilder;

use crate::dialog::MacroLogLevel;
use crate::error::AutomationError;
use crate::host::{AutomationPathContext, AutomationVideoContext};
use crate::lua_pattern::install_safe_string_patterns;
use crate::subs::{SubsHandle, style_to_lua};

const MAX_LOG_BYTES: usize = 4 * 1024 * 1024;
const MAX_RE_MATCHES: usize = 100_000;
const MAX_RE_BYTES: usize = 32 * 1024 * 1024;
const MAX_SAFE_TABLE_LEN: usize = 1_000_000;
const MAX_STRING_REP_COUNT: i64 = 1_000_000;
const MAX_STRING_REP_BYTES: usize = 32 * 1024 * 1024;

/// Shared runtime state accessible across `aegisub.*` bindings and coroutine execution.
pub(crate) struct RuntimeState {
    pub logs: Vec<crate::dialog::MacroLogEntry>,
    pub log_bytes: usize,
    pub trace_level: u8,
    pub cancelled: bool,
    pub aborted: bool,
    pub abort_reason: Option<String>,
    pub cancel_flag: Arc<AtomicBool>,
    pub progress_pct: f64,
    pub progress_task: Option<String>,
    pub progress_title: Option<String>,
    pub progress_sink: Option<Arc<std::sync::Mutex<crate::host::MacroProgressSnapshot>>>,
    pub progress_wakeup: Option<Arc<dyn Fn() + Send + Sync>>,
    pub last_wakeup_pct_q4: i32,
    pub active_execution_ns: u64,
    pub active_slice_start: Option<Instant>,
    pub max_wall_time: Duration,
    pub instructions_executed: u64,
    pub max_instructions: u64,
    pub video: Option<AutomationVideoContext>,
    pub paths: AutomationPathContext,
    pub allowed_include_dirs: Vec<PathBuf>,
    pub loaded_includes: HashSet<PathBuf>,
    pub text_extents: Rc<dyn TextExtents>,
    pub clipboard: Arc<std::sync::Mutex<String>>,
    pub safe_sandbox: bool,
}

impl RuntimeState {
    #[inline]
    pub fn record_log(
        &mut self,
        level: MacroLogLevel,
        message: String,
    ) -> Result<(), AutomationError> {
        let next = self.log_bytes.saturating_add(message.len());
        if next > MAX_LOG_BYTES {
            return Err(AutomationError::ResourceLimit(format!(
                "automation log output exceeds {} MiB limit",
                MAX_LOG_BYTES / (1024 * 1024)
            )));
        }
        self.log_bytes = next;
        self.logs
            .push(crate::dialog::MacroLogEntry { level, message });
        Ok(())
    }

    #[inline]
    pub fn abort_lua_error(&self) -> mlua::Error {
        if self.is_cancelled() {
            mlua::Error::external(CancelledSentinel)
        } else {
            mlua::Error::RuntimeError(self.abort_reason.clone().unwrap_or_else(|| {
                format!(
                    "sandbox instruction budget exceeded ({})",
                    self.max_instructions
                )
            }))
        }
    }

    #[inline]
    pub fn begin_exec_slice(&mut self) {
        self.active_slice_start = Some(Instant::now());
    }

    #[inline]
    pub fn pause_exec_slice(&mut self) {
        if let Some(started) = self.active_slice_start.take() {
            let elapsed_ns = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
            self.active_execution_ns = self.active_execution_ns.saturating_add(elapsed_ns);
        }
    }

    #[inline]
    pub fn total_exec_elapsed(&self) -> Duration {
        let running_ns = self.active_slice_start.map_or(0u64, |s| {
            u64::try_from(s.elapsed().as_nanos()).unwrap_or(u64::MAX)
        });
        Duration::from_nanos(self.active_execution_ns.saturating_add(running_ns))
    }

    #[inline]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled || self.cancel_flag.load(Ordering::Relaxed)
    }

    pub fn notify_progress(&mut self, update_pct: bool, force_wakeup: bool) {
        #[allow(clippy::cast_possible_truncation)]
        let norm = ((self.progress_pct / 100.0) as f32).clamp(0.0, 1.0);
        #[allow(clippy::cast_possible_truncation)]
        let q4 = (norm * 400.0) as i32;
        let should_wake =
            force_wakeup || self.last_wakeup_pct_q4 < 0 || q4 != self.last_wakeup_pct_q4;
        if let Some(ref sink) = self.progress_sink {
            let mut guard = sink
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if update_pct {
                guard.progress = Some(norm);
            }
            if guard.title.as_deref() != self.progress_title.as_deref() {
                guard.title.clone_from(&self.progress_title);
            }
            if guard.task.as_deref() != self.progress_task.as_deref() {
                guard.task.clone_from(&self.progress_task);
            }
        }
        if should_wake {
            self.last_wakeup_pct_q4 = q4;
            if let Some(ref wake) = self.progress_wakeup {
                wake();
            }
        }
    }
}

/// Sentinel error raised by `aegisub.cancel()` to unwind cleanly out of Lua execution.
#[derive(Debug, Clone)]
pub(crate) struct CancelledSentinel;

impl std::fmt::Display for CancelledSentinel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("automation4: cancelled")
    }
}

impl std::error::Error for CancelledSentinel {}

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

pub(crate) fn install_bit_library(lua: &Lua) -> mlua::Result<Table> {
    let bit_tbl = lua.create_table_with_capacity(0, 12)?;
    register_bit_logic(&bit_tbl, lua)?;
    register_bit_shifts(&bit_tbl, lua)?;
    let globals = lua.globals();
    globals.raw_set("bit", bit_tbl.clone())?;
    globals.raw_set("bit32", bit_tbl.clone())?;
    Ok(bit_tbl)
}

fn register_bit_logic(bit_tbl: &Table, lua: &Lua) -> mlua::Result<()> {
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
        lua.create_function(|_, vals: Variadic<f64>| {
            let mut iter = vals.into_iter();
            let first = iter.next().map_or(0, lua_f64_to_i32);
            Ok(iter.fold(first, |acc, v| acc & lua_f64_to_i32(v)))
        })?,
    )?;
    bit_tbl.raw_set(
        "bor",
        lua.create_function(|_, vals: Variadic<f64>| {
            Ok(vals
                .into_iter()
                .fold(0i32, |acc, v| acc | lua_f64_to_i32(v)))
        })?,
    )?;
    bit_tbl.raw_set(
        "bxor",
        lua.create_function(|_, vals: Variadic<f64>| {
            Ok(vals
                .into_iter()
                .fold(0i32, |acc, v| acc ^ lua_f64_to_i32(v)))
        })?,
    )
}

fn register_bit_shifts(bit_tbl: &Table, lua: &Lua) -> mlua::Result<()> {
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
            let digits = usize::try_from(width.unsigned_abs())
                .unwrap_or(8)
                .clamp(1, 8);
            let full = if width < 0 {
                format!("{u:08X}")
            } else {
                format!("{u:08x}")
            };
            Ok(full[8 - digits..].to_owned())
        })?,
    )
}

pub(crate) fn build_unicode_table(lua: &Lua) -> mlua::Result<Table> {
    let tbl = lua.create_table_with_capacity(0, 8)?;
    register_unicode_basic(&tbl, lua)?;
    register_unicode_codepoints(&tbl, lua)?;
    Ok(tbl)
}

fn register_unicode_basic(tbl: &Table, lua: &Lua) -> mlua::Result<()> {
    tbl.raw_set(
        "len",
        lua.create_function(|_, s: LuaString| {
            let text = s.to_str()?;
            #[allow(clippy::cast_possible_wrap)]
            Ok(text.chars().count() as i64)
        })?,
    )?;
    tbl.raw_set(
        "sub",
        lua.create_function(|_, (s, i, j): (LuaString, isize, Option<isize>)| {
            let text = s.to_str()?;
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
        })?,
    )?;
    tbl.raw_set(
        "to_upper_case",
        lua.create_function(|_, s: LuaString| Ok(s.to_str()?.to_uppercase()))?,
    )?;
    tbl.raw_set(
        "to_lower_case",
        lua.create_function(|_, s: LuaString| Ok(s.to_str()?.to_lowercase()))?,
    )?;
    tbl.raw_set(
        "to_fold_case",
        lua.create_function(|_, s: LuaString| Ok(s.to_str()?.to_lowercase()))?,
    )
}

fn register_unicode_codepoints(tbl: &Table, lua: &Lua) -> mlua::Result<()> {
    tbl.raw_set(
        "chars",
        lua.create_function(|lua, s: LuaString| {
            let owned = s.to_str()?.to_owned();
            let mut byte_idx = 0usize;
            lua.create_function_mut(move |l, ()| {
                if byte_idx >= owned.len() {
                    return Ok(None);
                }
                if let Some(c) = owned[byte_idx..].chars().next() {
                    let next = byte_idx + c.len_utf8();
                    let lua_str = l.create_string(&owned.as_bytes()[byte_idx..next])?;
                    byte_idx = next;
                    Ok(Some(lua_str))
                } else {
                    Ok(None)
                }
            })
        })?,
    )?;
    tbl.raw_set(
        "codepoint",
        lua.create_function(|_, (s, idx): (LuaString, Option<usize>)| {
            let text = s.to_str()?;
            let pos = idx.unwrap_or(1);
            if pos == 0 {
                return Ok(None);
            }
            Ok(text.chars().nth(pos - 1).map(|c| i64::from(u32::from(c))))
        })?,
    )?;
    tbl.raw_set(
        "charwidth",
        lua.create_function(|_, (s, idx): (LuaString, Option<isize>)| {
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
        })?,
    )
}

const RE_FLAG_ICASE: i64 = 1;
const RE_FLAG_NOSUB: i64 = 2;
const RE_FLAG_NEWLINE_ALT: i64 = 4;

#[derive(Clone, Copy)]
struct ReFlag(i64);

impl UserData for ReFlag {}

fn parse_re_flags(args: &[Value]) -> i64 {
    let mut flags = 0i64;
    for v in args {
        if let Value::UserData(ud) = v
            && let Ok(rf) = ud.borrow::<ReFlag>()
        {
            flags |= rf.0;
        } else if let Value::Integer(i) = v {
            flags |= *i;
        } else if let Value::Number(f) = v
            && f.is_finite()
        {
            #[allow(clippy::cast_possible_truncation)]
            {
                flags |= f.trunc() as i64;
            }
        }
    }
    flags
}

fn compile_lua_regex(pattern: &str, flags: i64) -> mlua::Result<regex::Regex> {
    RegexBuilder::new(pattern)
        .case_insensitive((flags & RE_FLAG_ICASE) != 0)
        .multi_line((flags & RE_FLAG_NEWLINE_ALT) != 0)
        .build()
        .map_err(|e| mlua::Error::RuntimeError(format!("aegisub.re invalid regex: {e}")))
}

#[derive(Clone)]
struct CompiledRegex {
    rx: regex::Regex,
    nosub: bool,
}

fn make_match_entry(lua: &Lua, text: &str, start: usize, end: usize) -> mlua::Result<Table> {
    let tbl = lua.create_table_with_capacity(0, 3)?;
    tbl.raw_set("str", &text[start..end])?;
    let first = start + 1;
    let last = end;
    #[allow(clippy::cast_possible_wrap)]
    {
        tbl.raw_set("first", first as i64)?;
        tbl.raw_set("last", last as i64)?;
    }
    Ok(tbl)
}

fn regex_find_lua(lua: &Lua, rx: &regex::Regex, text: &str) -> mlua::Result<Value> {
    if text.len() > MAX_RE_BYTES {
        return Err(mlua::Error::RuntimeError(format!(
            "aegisub.re.find input exceeds {} MiB limit",
            MAX_RE_BYTES / (1024 * 1024)
        )));
    }
    let mut results = Vec::new();
    for m in rx.find_iter(text) {
        if results.len() >= MAX_RE_MATCHES {
            return Err(mlua::Error::RuntimeError(format!(
                "aegisub.re.find match count exceeds {MAX_RE_MATCHES} limit"
            )));
        }
        results.push(make_match_entry(lua, text, m.start(), m.end())?);
    }
    if results.is_empty() {
        return Ok(Value::Nil);
    }
    let out = lua.create_table_with_capacity(results.len(), 0)?;
    for (idx, tbl) in results.into_iter().enumerate() {
        out.raw_set(idx + 1, tbl)?;
    }
    Ok(Value::Table(out))
}

fn regex_match_lua(
    lua: &Lua,
    rx: &regex::Regex,
    nosub: bool,
    text: &str,
    start_pos: Option<usize>,
) -> mlua::Result<Value> {
    let byte_start = start_pos.map_or(0, |p| p.saturating_sub(1)).min(text.len());
    let Some(caps) = rx.captures_at(text, byte_start) else {
        return Ok(Value::Nil);
    };
    let count = if nosub { 1 } else { caps.len() };
    let out = lua.create_table_with_capacity(count, 0)?;
    for idx in 0..count {
        if let Some(m) = caps.get(idx) {
            out.raw_set(idx + 1, make_match_entry(lua, text, m.start(), m.end())?)?;
        } else {
            out.raw_set(idx + 1, false)?;
        }
    }
    Ok(Value::Table(out))
}

#[inline]
fn push_re_checked(out: &mut String, s: &str) -> mlua::Result<()> {
    if out.len().saturating_add(s.len()) > MAX_RE_BYTES {
        return Err(mlua::Error::RuntimeError(format!(
            "aegisub.re output exceeds {} MiB limit",
            MAX_RE_BYTES / (1024 * 1024)
        )));
    }
    out.push_str(s);
    Ok(())
}

fn expand_re_replacement(
    repl_tpl: &str,
    caps: &regex::Captures<'_>,
    out: &mut String,
) -> mlua::Result<()> {
    let bytes = repl_tpl.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            let next = bytes[i + 1];
            if next == b'\\' {
                push_re_checked(out, "\\")?;
                i += 2;
                continue;
            }
            if next.is_ascii_digit() {
                let grp = usize::from(next - b'0');
                if let Some(m) = caps.get(grp) {
                    push_re_checked(out, m.as_str())?;
                }
                i += 2;
                continue;
            }
        } else if bytes[i] == b'&' {
            if let Some(m) = caps.get(0) {
                push_re_checked(out, m.as_str())?;
            }
            i += 1;
            continue;
        }
        let ch_len = repl_tpl[i..].chars().next().map_or(1, char::len_utf8);
        push_re_checked(out, &repl_tpl[i..i + ch_len])?;
        i += ch_len;
    }
    Ok(())
}

fn regex_sub_lua(
    lua: &Lua,
    rx: &regex::Regex,
    text: &str,
    repl: &Value,
    max_count: Option<usize>,
) -> mlua::Result<(String, usize)> {
    if text.len() > MAX_RE_BYTES {
        return Err(mlua::Error::RuntimeError(format!(
            "aegisub.re.sub input exceeds {} MiB limit",
            MAX_RE_BYTES / (1024 * 1024)
        )));
    }
    let limit = max_count.unwrap_or(usize::MAX);
    let mut out = String::with_capacity(text.len().min(64 * 1024));
    let mut last_end = 0usize;
    let mut count = 0usize;

    for caps in rx.captures_iter(text) {
        if count >= limit {
            break;
        }
        if count >= MAX_RE_MATCHES {
            return Err(mlua::Error::RuntimeError(format!(
                "aegisub.re.sub match count exceeds {MAX_RE_MATCHES} limit"
            )));
        }
        let Some(m0) = caps.get(0) else {
            break;
        };
        push_re_checked(&mut out, &text[last_end..m0.start()])?;
        match repl {
            Value::String(s) => expand_re_replacement(&s.to_str()?, &caps, &mut out)?,
            Value::Function(f) => {
                let mut mv = MultiValue::new();
                if caps.len() > 1 {
                    for idx in 1..caps.len() {
                        match caps.get(idx) {
                            Some(g) => mv.push_back(Value::String(lua.create_string(g.as_str())?)),
                            None => mv.push_back(Value::Nil),
                        }
                    }
                } else {
                    mv.push_back(Value::String(lua.create_string(m0.as_str())?));
                }
                let res: Value = f.call(mv)?;
                match res {
                    Value::String(s) => push_re_checked(&mut out, &s.to_str()?)?,
                    Value::Integer(i) => {
                        let tmp = i.to_string();
                        push_re_checked(&mut out, &tmp)?;
                    }
                    Value::Number(n) => {
                        let tmp = n.to_string();
                        push_re_checked(&mut out, &tmp)?;
                    }
                    _ => push_re_checked(&mut out, m0.as_str())?,
                }
            }
            _ => {
                return Err(mlua::Error::RuntimeError(
                    "aegisub.re.sub replacement must be string or function".to_owned(),
                ));
            }
        }
        last_end = m0.end();
        count += 1;
    }
    push_re_checked(&mut out, &text[last_end..])?;
    Ok((out, count))
}

fn regex_split_lua(
    lua: &Lua,
    rx: &regex::Regex,
    text: &str,
    skip_empty: bool,
    max_split: Option<usize>,
) -> mlua::Result<Table> {
    if text.len() > MAX_RE_BYTES {
        return Err(mlua::Error::RuntimeError(format!(
            "aegisub.re.split input exceeds {} MiB limit",
            MAX_RE_BYTES / (1024 * 1024)
        )));
    }
    let mut parts = Vec::new();
    let mut last = 0usize;
    let limit = max_split.unwrap_or(usize::MAX);
    for m in rx.find_iter(text) {
        if parts.len() >= limit {
            break;
        }
        if parts.len() >= MAX_RE_MATCHES {
            return Err(mlua::Error::RuntimeError(format!(
                "aegisub.re.split segment count exceeds {MAX_RE_MATCHES} limit"
            )));
        }
        let seg = &text[last..m.start()];
        if !skip_empty || !seg.is_empty() {
            parts.push(seg);
        }
        last = m.end();
    }
    let tail = &text[last..];
    if !skip_empty || !tail.is_empty() {
        if parts.len() >= MAX_RE_MATCHES {
            return Err(mlua::Error::RuntimeError(format!(
                "aegisub.re.split segment count exceeds {MAX_RE_MATCHES} limit"
            )));
        }
        parts.push(tail);
    }
    let out = lua.create_table_with_capacity(parts.len(), 0)?;
    for (i, p) in parts.into_iter().enumerate() {
        out.raw_set(i + 1, p)?;
    }
    Ok(out)
}

fn regex_gfind_iter(lua: &Lua, rx: &regex::Regex, text: &str) -> mlua::Result<Function> {
    if text.len() > MAX_RE_BYTES {
        return Err(mlua::Error::RuntimeError(format!(
            "aegisub.re.gfind input exceeds {} MiB limit",
            MAX_RE_BYTES / (1024 * 1024)
        )));
    }
    let mut spans: Vec<(String, usize, usize)> = Vec::new();
    let mut total_bytes = 0usize;
    for m in rx.find_iter(text) {
        if spans.len() >= MAX_RE_MATCHES {
            return Err(mlua::Error::RuntimeError(format!(
                "aegisub.re.gfind match count exceeds {MAX_RE_MATCHES} limit"
            )));
        }
        let s = m.as_str();
        total_bytes = total_bytes.saturating_add(s.len());
        if total_bytes > MAX_RE_BYTES {
            return Err(mlua::Error::RuntimeError(format!(
                "aegisub.re.gfind collected bytes exceed {} MiB limit",
                MAX_RE_BYTES / (1024 * 1024)
            )));
        }
        spans.push((s.to_owned(), m.start() + 1, m.end()));
    }
    let mut pos = 0usize;
    lua.create_function_mut(move |l, ()| {
        if pos >= spans.len() {
            return Ok(MultiValue::new());
        }
        let (ref matched, first, last) = spans[pos];
        pos += 1;
        let mut mv = MultiValue::new();
        mv.push_back(Value::String(l.create_string(matched)?));
        #[allow(clippy::cast_possible_wrap)]
        {
            mv.push_back(Value::Integer(first as i64));
            mv.push_back(Value::Integer(last as i64));
        }
        Ok(mv)
    })
}

fn regex_gmatch_iter(lua: &Lua, rx: &regex::Regex, text: &str) -> mlua::Result<Function> {
    if text.len() > MAX_RE_BYTES {
        return Err(mlua::Error::RuntimeError(format!(
            "aegisub.re.gmatch input exceeds {} MiB limit",
            MAX_RE_BYTES / (1024 * 1024)
        )));
    }
    let mut rows: Vec<Vec<Option<String>>> = Vec::new();
    let mut total_bytes = 0usize;
    for caps in rx.captures_iter(text) {
        if rows.len() >= MAX_RE_MATCHES {
            return Err(mlua::Error::RuntimeError(format!(
                "aegisub.re.gmatch match count exceeds {MAX_RE_MATCHES} limit"
            )));
        }
        let row: Vec<Option<String>> = if caps.len() > 1 {
            (1..caps.len())
                .map(|idx| {
                    caps.get(idx).map(|m| {
                        let s = m.as_str();
                        total_bytes = total_bytes.saturating_add(s.len());
                        s.to_owned()
                    })
                })
                .collect()
        } else {
            vec![caps.get(0).map(|m| {
                let s = m.as_str();
                total_bytes = total_bytes.saturating_add(s.len());
                s.to_owned()
            })]
        };
        if total_bytes > MAX_RE_BYTES {
            return Err(mlua::Error::RuntimeError(format!(
                "aegisub.re.gmatch collected bytes exceed {} MiB limit",
                MAX_RE_BYTES / (1024 * 1024)
            )));
        }
        rows.push(row);
    }
    let mut pos = 0usize;
    lua.create_function_mut(move |l, ()| {
        if pos >= rows.len() {
            return Ok(MultiValue::new());
        }
        let row = &rows[pos];
        pos += 1;
        let mut mv = MultiValue::new();
        for item in row {
            match item {
                Some(s) => mv.push_back(Value::String(l.create_string(s)?)),
                None => mv.push_back(Value::Nil),
            }
        }
        Ok(mv)
    })
}

impl UserData for CompiledRegex {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("find", |lua, this, text: String| {
            regex_find_lua(lua, &this.rx, &text)
        });
        methods.add_method(
            "match",
            |lua, this, (text, start): (String, Option<usize>)| {
                regex_match_lua(lua, &this.rx, this.nosub, &text, start)
            },
        );
        methods.add_method("gfind", |lua, this, text: String| {
            regex_gfind_iter(lua, &this.rx, &text)
        });
        methods.add_method("gmatch", |lua, this, text: String| {
            regex_gmatch_iter(lua, &this.rx, &text)
        });
        methods.add_method(
            "sub",
            |lua, this, (text, repl, max_count): (String, Value, Option<usize>)| {
                let (out, cnt) = regex_sub_lua(lua, &this.rx, &text, &repl, max_count)?;
                #[allow(clippy::cast_possible_wrap)]
                Ok((out, cnt as i64))
            },
        );
        methods.add_method(
            "split",
            |lua, this, (text, skip_empty, max_split): (String, Option<bool>, Option<usize>)| {
                regex_split_lua(lua, &this.rx, &text, skip_empty.unwrap_or(false), max_split)
            },
        );
    }
}

fn value_to_nonneg_usize(v: &Value) -> Option<usize> {
    match v {
        Value::Integer(i) => usize::try_from(*i).ok(),
        Value::Number(f) if f.is_finite() && *f >= 0.0 =>
        {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            Some(f.trunc() as usize)
        }
        _ => None,
    }
}

pub(crate) fn build_re_table(lua: &Lua) -> mlua::Result<Table> {
    let tbl = lua.create_table_with_capacity(0, 14)?;
    tbl.raw_set("ICASE", ReFlag(RE_FLAG_ICASE))?;
    tbl.raw_set("NOSUB", ReFlag(RE_FLAG_NOSUB))?;
    tbl.raw_set("NEWLINE_ALT", ReFlag(RE_FLAG_NEWLINE_ALT))?;
    tbl.raw_set("NOT_BOL", ReFlag(8))?;
    tbl.raw_set("NOT_EOL", ReFlag(16))?;
    register_re_search(&tbl, lua)?;
    register_re_transform(&tbl, lua)?;
    Ok(tbl)
}

fn register_re_search(tbl: &Table, lua: &Lua) -> mlua::Result<()> {
    tbl.raw_set(
        "compile",
        lua.create_function(|_, args: Variadic<Value>| {
            let mut it = args.into_iter();
            let Some(Value::String(pat_s)) = it.next() else {
                return Err(mlua::Error::RuntimeError(
                    "aegisub.re.compile requires pattern string".to_owned(),
                ));
            };
            let rest: Vec<Value> = it.collect();
            let flags = parse_re_flags(&rest);
            let rx = compile_lua_regex(&pat_s.to_str()?, flags)?;
            Ok(CompiledRegex {
                rx,
                nosub: (flags & RE_FLAG_NOSUB) != 0,
            })
        })?,
    )?;
    tbl.raw_set(
        "find",
        lua.create_function(|lua, args: Variadic<Value>| {
            let vals: Vec<Value> = args.into_iter().collect();
            let (Some(Value::String(s)), Some(Value::String(pat))) = (vals.first(), vals.get(1))
            else {
                return Err(mlua::Error::RuntimeError(
                    "aegisub.re.find expects (str, pattern, ...)".to_owned(),
                ));
            };
            let flags = parse_re_flags(&vals[2..]);
            let rx = compile_lua_regex(&pat.to_str()?, flags)?;
            regex_find_lua(lua, &rx, &s.to_str()?)
        })?,
    )?;
    tbl.raw_set(
        "match",
        lua.create_function(|lua, args: Variadic<Value>| {
            let vals: Vec<Value> = args.into_iter().collect();
            let (Some(Value::String(s)), Some(Value::String(pat))) = (vals.first(), vals.get(1))
            else {
                return Err(mlua::Error::RuntimeError(
                    "aegisub.re.match expects (str, pattern, ...)".to_owned(),
                ));
            };
            let flags = parse_re_flags(&vals[2..]);
            let rx = compile_lua_regex(&pat.to_str()?, flags)?;
            regex_match_lua(lua, &rx, (flags & RE_FLAG_NOSUB) != 0, &s.to_str()?, None)
        })?,
    )?;
    tbl.raw_set(
        "gfind",
        lua.create_function(|lua, args: Variadic<Value>| {
            let vals: Vec<Value> = args.into_iter().collect();
            let (Some(Value::String(s)), Some(Value::String(pat))) = (vals.first(), vals.get(1))
            else {
                return Err(mlua::Error::RuntimeError(
                    "aegisub.re.gfind expects (str, pattern, ...)".to_owned(),
                ));
            };
            let flags = parse_re_flags(&vals[2..]);
            let rx = compile_lua_regex(&pat.to_str()?, flags)?;
            regex_gfind_iter(lua, &rx, &s.to_str()?)
        })?,
    )?;
    tbl.raw_set(
        "gmatch",
        lua.create_function(|lua, args: Variadic<Value>| {
            let vals: Vec<Value> = args.into_iter().collect();
            let (Some(Value::String(s)), Some(Value::String(pat))) = (vals.first(), vals.get(1))
            else {
                return Err(mlua::Error::RuntimeError(
                    "aegisub.re.gmatch expects (str, pattern, ...)".to_owned(),
                ));
            };
            let flags = parse_re_flags(&vals[2..]);
            let rx = compile_lua_regex(&pat.to_str()?, flags)?;
            regex_gmatch_iter(lua, &rx, &s.to_str()?)
        })?,
    )
}

fn register_re_transform(tbl: &Table, lua: &Lua) -> mlua::Result<()> {
    tbl.raw_set(
        "sub",
        lua.create_function(|lua, args: Variadic<Value>| {
            let vals: Vec<Value> = args.into_iter().collect();
            let (Some(Value::String(s)), Some(Value::String(pat)), Some(repl)) =
                (vals.first(), vals.get(1), vals.get(2))
            else {
                return Err(mlua::Error::RuntimeError(
                    "aegisub.re.sub expects (str, pattern, repl, ...)".to_owned(),
                ));
            };
            let (max_count, flags) = match vals.get(3) {
                Some(v @ (Value::Integer(_) | Value::Number(_))) => {
                    (value_to_nonneg_usize(v), parse_re_flags(&vals[4..]))
                }
                Some(Value::Nil) => (None, parse_re_flags(&vals[4..])),
                Some(_) => (None, parse_re_flags(&vals[3..])),
                None => (None, 0),
            };
            let rx = compile_lua_regex(&pat.to_str()?, flags)?;
            let (out, cnt) = regex_sub_lua(lua, &rx, &s.to_str()?, repl, max_count)?;
            #[allow(clippy::cast_possible_wrap)]
            Ok((out, cnt as i64))
        })?,
    )?;
    tbl.raw_set(
        "split",
        lua.create_function(|lua, args: Variadic<Value>| {
            let vals: Vec<Value> = args.into_iter().collect();
            let (Some(Value::String(s)), Some(Value::String(pat))) = (vals.first(), vals.get(1))
            else {
                return Err(mlua::Error::RuntimeError(
                    "aegisub.re.split expects (str, pattern, ...)".to_owned(),
                ));
            };
            let is_re_flag =
                |v: Option<&Value>| matches!(v, Some(Value::UserData(ud)) if ud.is::<ReFlag>());
            let (skip_empty, max_split, flags_start) = if is_re_flag(vals.get(2)) {
                (false, None, 2)
            } else if is_re_flag(vals.get(3)) {
                (matches!(vals.get(2), Some(Value::Boolean(true))), None, 3)
            } else {
                (
                    matches!(vals.get(2), Some(Value::Boolean(true))),
                    vals.get(3).and_then(value_to_nonneg_usize),
                    4,
                )
            };
            let flags = if vals.len() > flags_start {
                parse_re_flags(&vals[flags_start..])
            } else {
                0
            };
            let rx = compile_lua_regex(&pat.to_str()?, flags)?;
            regex_split_lua(lua, &rx, &s.to_str()?, skip_empty, max_split)
        })?,
    )
}

/// Pure-Rust implementation backing `cleantags(text)`.
#[must_use]
pub fn clean_ass_tags(text: &str) -> String {
    let blocks = parse_text_blocks(text);
    let mut out = String::with_capacity(text.len());
    let mut merged_tags = String::new();

    for block in blocks {
        match block {
            TextBlock::Plain(s) => {
                if !merged_tags.is_empty() {
                    out.push('{');
                    out.push_str(&merged_tags);
                    out.push('}');
                    merged_tags.clear();
                }
                out.push_str(&s);
            }
            TextBlock::Escape(esc) => {
                if !merged_tags.is_empty() {
                    out.push('{');
                    out.push_str(&merged_tags);
                    out.push('}');
                    merged_tags.clear();
                }
                out.push_str(esc.as_str());
            }
            TextBlock::Drawing { commands, .. } => {
                if !merged_tags.is_empty() {
                    out.push('{');
                    out.push_str(&merged_tags);
                    out.push('}');
                    merged_tags.clear();
                }
                out.push_str(&commands);
            }
            TextBlock::Override { items, .. } => {
                let has_tag = items.iter().any(|it| matches!(it, OverrideItem::Tag(_)));
                if !has_tag {
                    if !merged_tags.is_empty() {
                        out.push('{');
                        out.push_str(&merged_tags);
                        out.push('}');
                        merged_tags.clear();
                    }
                    let mut comment_buf = String::new();
                    for item in items {
                        if let OverrideItem::Comment(c) = item
                            && !c.trim().is_empty()
                        {
                            comment_buf.push_str(&c);
                        }
                    }
                    if !comment_buf.is_empty() {
                        out.push('{');
                        out.push_str(&comment_buf);
                        out.push('}');
                    }
                    continue;
                }
                let leading_comment = matches!(
                    items.first(),
                    Some(OverrideItem::Comment(c)) if !c.trim().is_empty()
                );
                if leading_comment && !merged_tags.is_empty() {
                    out.push('{');
                    out.push_str(&merged_tags);
                    out.push('}');
                    merged_tags.clear();
                }
                let mut block_buf = String::new();
                for item in items {
                    match item {
                        OverrideItem::Tag(t) => {
                            block_buf.push('\\');
                            block_buf.push_str(&t.name);
                            block_buf.push_str(&t.raw_args);
                        }
                        OverrideItem::Comment(c) => {
                            if !c.trim().is_empty() {
                                block_buf.push_str(&c);
                            }
                        }
                    }
                }
                if !block_buf.is_empty() {
                    merged_tags.push_str(&block_buf);
                }
            }
        }
    }
    if !merged_tags.is_empty() {
        out.push('{');
        out.push_str(&merged_tags);
        out.push('}');
    }
    out
}

const UTILS_LUA_SRC: &str = r##"
local _floor = math.floor
local _ceil = math.ceil
local _sub = string.sub
local _gsub = string.gsub
local _match = string.match
local _gmatch = string.gmatch
local _format = string.format
local _tonumber = tonumber
local _tostring = tostring
local _type = type

function string.trim(s)
    return (_gsub(s, "^%s*(.-)%s*$", "%1"))
end

function string.headtail(s)
    local head, tail = _match(s, "^(%S+)%s+(.*)$")
    if head then
        return head, tail
    end
    return s, ""
end

function string.words(s)
    return _gmatch(s, "%S+")
end

function table.copy(t)
    local out = {}
    for k, v in pairs(t) do
        out[k] = v
    end
    return out
end

function table.copy_deep(t, seen)
    if _type(t) ~= "table" then
        return t
    end
    seen = seen or {}
    if seen[t] then
        return seen[t]
    end
    local out = {}
    seen[t] = out
    for k, v in pairs(t) do
        out[table.copy_deep(k, seen)] = table.copy_deep(v, seen)
    end
    return out
end

function clamp(val, min_v, max_v)
    if val < min_v then return min_v end
    if val > max_v then return max_v end
    return val
end

function interpolate(pct, a, b)
    return a + (b - a) * pct
end

function ass_color(r, g, b)
    return _format("&H%02X%02X%02X&", clamp(_floor(b + 0.5), 0, 255), clamp(_floor(g + 0.5), 0, 255), clamp(_floor(r + 0.5), 0, 255))
end

function ass_alpha(a)
    return _format("&H%02X&", clamp(_floor(a + 0.5), 0, 255))
end

function ass_style_color(r, g, b, a)
    return _format("&H%02X%02X%02X%02X", clamp(_floor(a + 0.5), 0, 255), clamp(_floor(b + 0.5), 0, 255), clamp(_floor(g + 0.5), 0, 255), clamp(_floor(r + 0.5), 0, 255))
end

function extract_color(c)
    if _type(c) ~= "string" then return nil end
    local a, b, g, r = _match(c, "&[Hh](%x%x)(%x%x)(%x%x)(%x%x)")
    if r then
        return _tonumber(r, 16), _tonumber(g, 16), _tonumber(b, 16), _tonumber(a, 16)
    end
    local b6, g6, r6 = _match(c, "&[Hh](%x%x)(%x%x)(%x%x)&?")
    if r6 then
        return _tonumber(r6, 16), _tonumber(g6, 16), _tonumber(b6, 16), 0
    end
    local aa = _match(c, "&[Hh](%x%x)&?")
    if aa then
        return nil, nil, nil, _tonumber(aa, 16)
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

function interpolate_color(pct, c1, c2)
    local r1, g1, b1 = extract_color(c1)
    local r2, g2, b2 = extract_color(c2)
    return ass_color(
        interpolate(pct, r1 or 0, r2 or 0),
        interpolate(pct, g1 or 0, g2 or 0),
        interpolate(pct, b1 or 0, b2 or 0)
    )
end

function interpolate_alpha(pct, a1, a2)
    local _, _, _, x1 = extract_color(a1)
    local _, _, _, x2 = extract_color(a2)
    return ass_alpha(interpolate(pct, x1 or 0, x2 or 0))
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
    return _floor(hue2rgb(p, q, h + 1/3) * 255 + 0.5),
           _floor(hue2rgb(p, q, h) * 255 + 0.5),
           _floor(hue2rgb(p, q, h - 1/3) * 255 + 0.5)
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
            if not (cur < ends) then return nil end
            i = i + 1
            local s = cur
            local e = cur + step
            if e > ends then e = ends end
            cur = e
            return s, e, i, n
        end
    end,
}
"##;

fn read_opt_finite_f64(tbl: &Table, key: &str) -> mlua::Result<Option<f64>> {
    match tbl.get::<Value>(key)? {
        Value::Nil => Ok(None),
        Value::Integer(i) => Ok(Some(i as f64)),
        Value::Number(f) if f.is_finite() => Ok(Some(f)),
        Value::Number(_) => Err(mlua::Error::FromLuaConversionError {
            from: "number",
            to: format!("finite float field '{key}'"),
            message: Some("expected finite float".to_owned()),
        }),
        other => Err(mlua::Error::FromLuaConversionError {
            from: other.type_name(),
            to: format!("float field '{key}'"),
            message: None,
        }),
    }
}

fn style_table_to_ass_style(tbl: &Table) -> mlua::Result<AssStyle> {
    let mut st = AssStyle::default();
    if let Ok(Value::String(s)) = tbl.get::<Value>("name") {
        st.set_name(&*s.to_str()?);
    }
    if let Ok(Value::String(s)) = tbl.get::<Value>("fontname") {
        st.set_fontname(&*s.to_str()?);
    }
    if let Some(v) = read_opt_finite_f64(tbl, "fontsize")? {
        st.set_fontsize(v);
    }
    if let Ok(v) = tbl.get::<Value>("bold") {
        let on = matches!(v, Value::Boolean(true))
            || matches!(v, Value::Integer(i) if i != 0)
            || matches!(v, Value::Number(f) if f != 0.0);
        st.set_bold(if on { -1 } else { 0 });
    }
    if let Ok(v) = tbl.get::<Value>("italic") {
        let on = matches!(v, Value::Boolean(true))
            || matches!(v, Value::Integer(i) if i != 0)
            || matches!(v, Value::Number(f) if f != 0.0);
        st.set_italic(if on { -1 } else { 0 });
    }
    if let Ok(v) = tbl.get::<Value>("underline") {
        let on = matches!(v, Value::Boolean(true)) || matches!(v, Value::Integer(i) if i != 0);
        st.set_underline(if on { -1 } else { 0 });
    }
    if let Ok(v) = tbl.get::<Value>("strikeout") {
        let on = matches!(v, Value::Boolean(true)) || matches!(v, Value::Integer(i) if i != 0);
        st.set_strike_out(if on { -1 } else { 0 });
    }
    if let Some(v) = read_opt_finite_f64(tbl, "scale_x")? {
        st.set_scale_x(v);
    }
    if let Some(v) = read_opt_finite_f64(tbl, "scale_y")? {
        st.set_scale_y(v);
    }
    if let Some(v) = read_opt_finite_f64(tbl, "spacing")? {
        st.set_spacing(v);
    }
    if let Some(v) = read_opt_finite_f64(tbl, "outline")? {
        st.set_outline(v);
    }
    if let Some(v) = read_opt_finite_f64(tbl, "shadow")? {
        st.set_shadow(v);
    }
    if let Ok(v) = tbl.get::<i32>("align") {
        st.set_alignment(v);
    }
    if let Ok(v) = tbl.get::<i32>("margin_l") {
        st.set_margin_l(v);
    }
    if let Ok(v) = tbl.get::<i32>("margin_r") {
        st.set_margin_r(v);
    }
    match (tbl.get::<i32>("margin_t"), tbl.get::<i32>("margin_v")) {
        (Ok(mt), Ok(mv)) => st.set_margin_v(if mt == mv { mv } else { mt }),
        (Ok(mt), Err(_)) => st.set_margin_v(mt),
        (Err(_), Ok(mv)) => st.set_margin_v(mv),
        (Err(_), Err(_)) => {}
    }
    Ok(st)
}

fn build_karaskel_table(lua: &Lua, runtime: &Rc<RefCell<RuntimeState>>) -> mlua::Result<Table> {
    let tbl = lua.create_table_with_capacity(0, 8)?;
    register_karaskel_head(&tbl, lua)?;
    register_karaskel_text(&tbl, lua)?;
    register_karaskel_size(&tbl, lua, runtime)?;
    let preproc_line_text: Function = tbl.raw_get("preproc_line_text")?;
    let preproc_line_size: Function = tbl.raw_get("preproc_line_size")?;
    tbl.raw_set(
        "preproc_line",
        lua.create_function(move |_, args: Variadic<Value>| {
            let vals: Vec<Value> = args.into_iter().collect();
            let mut mv = MultiValue::new();
            for v in vals {
                mv.push_back(v);
            }
            let _ = preproc_line_text.call::<Value>(mv.clone())?;
            let out: Value = preproc_line_size.call(mv)?;
            Ok(out)
        })?,
    )?;
    tbl.raw_set(
        "preproc_line_pos",
        lua.create_function(|_, (_m, _s, l): (Value, Value, Value)| Ok(l))?,
    )?;
    Ok(tbl)
}

fn register_karaskel_head(tbl: &Table, lua: &Lua) -> mlua::Result<()> {
    tbl.raw_set(
        "collect_head",
        lua.create_function(|lua, (subs, _gen_furi): (Value, Option<bool>)| {
            let meta = lua.create_table()?;
            let styles = lua.create_table()?;
            meta.raw_set("res_x", 1920i64)?;
            meta.raw_set("res_y", 1080i64)?;
            meta.raw_set("video_x_offset", 0i64)?;
            let Value::UserData(ud) = subs else {
                return Ok((meta, styles));
            };
            if let Ok(handle) = ud.borrow::<SubsHandle>() {
                let st = handle.state().borrow();
                for row in st.info_rows() {
                    if row.key.eq_ignore_ascii_case("PlayResX")
                        && let Ok(n) = row.value.trim().parse::<i64>()
                    {
                        meta.raw_set("res_x", n)?;
                    } else if row.key.eq_ignore_ascii_case("PlayResY")
                        && let Ok(n) = row.value.trim().parse::<i64>()
                    {
                        meta.raw_set("res_y", n)?;
                    }
                    meta.raw_set(row.key.to_ascii_lowercase(), row.value.as_str())?;
                }
                let style_rows = st.style_rows();
                for (idx, srow) in style_rows.iter().enumerate() {
                    let st_val = style_to_lua(lua, &srow.style)?;
                    styles.raw_set(idx + 1, st_val.clone())?;
                    styles.raw_set(srow.style.name(), st_val)?;
                }
                styles.raw_set("n", style_rows.len())?;
                return Ok((meta, styles));
            }
            let total = ud.get::<i64>("n").unwrap_or(0).clamp(0, 100_000);
            let mut style_idx = 0usize;
            for i in 1..=total {
                let row: Value = ud.get(i)?;
                let Value::Table(rt) = row else { continue };
                let Ok(class_s) = rt.get::<String>("class") else {
                    continue;
                };
                if class_s == "info" {
                    let key = rt.get::<String>("key").unwrap_or_default();
                    let val = rt.get::<String>("value").unwrap_or_default();
                    if key.eq_ignore_ascii_case("PlayResX")
                        && let Ok(n) = val.trim().parse::<i64>()
                    {
                        meta.raw_set("res_x", n)?;
                    } else if key.eq_ignore_ascii_case("PlayResY")
                        && let Ok(n) = val.trim().parse::<i64>()
                    {
                        meta.raw_set("res_y", n)?;
                    }
                    meta.raw_set(key.to_ascii_lowercase(), val)?;
                } else if class_s == "style" {
                    style_idx += 1;
                    let name = rt.get::<String>("name").unwrap_or_default();
                    styles.raw_set(style_idx, rt.clone())?;
                    styles.raw_set(name, rt)?;
                }
            }
            styles.raw_set("n", style_idx)?;
            Ok((meta, styles))
        })?,
    )
}

fn register_karaskel_text(tbl: &Table, lua: &Lua) -> mlua::Result<()> {
    tbl.raw_set(
        "preproc_line_text",
        lua.create_function(|lua, args: Variadic<Value>| {
            let line_val = args.into_iter().last().unwrap_or(Value::Nil);
            let Value::Table(line) = line_val else {
                return Ok(Value::Nil);
            };
            let raw_text = line.get::<String>("text").unwrap_or_default();
            let mut stripped = String::with_capacity(raw_text.len());
            let mut kara: Vec<(String, u32, &'static str)> = Vec::new();
            let mut cur_text = String::new();
            let mut cur_dur_cs: u32 = 0;
            let mut cur_tag: &'static str = "k";
            let mut has_kara = false;
            for block in parse_text_blocks(&raw_text) {
                match block {
                    TextBlock::Plain(s) => {
                        stripped.push_str(&s);
                        cur_text.push_str(&s);
                    }
                    TextBlock::Escape(esc) => {
                        let es = esc.as_str();
                        stripped.push_str(es);
                        cur_text.push_str(es);
                    }
                    TextBlock::Drawing { .. } => {}
                    TextBlock::Override { items, .. } => {
                        for item in items {
                            if let OverrideItem::Tag(tag) = item
                                && let Some((kind, dur_cs)) =
                                    parse_karaoke_tag(&tag.name, &tag.raw_args)
                            {
                                if has_kara {
                                    kara.push((std::mem::take(&mut cur_text), cur_dur_cs, cur_tag));
                                } else {
                                    cur_text.clear();
                                    has_kara = true;
                                }
                                cur_dur_cs = u32::try_from(dur_cs.max(0)).unwrap_or(0);
                                cur_tag = match kind {
                                    KaraokeKind::K => "k",
                                    KaraokeKind::Kf => "kf",
                                    KaraokeKind::CapitalK => "K",
                                    KaraokeKind::Ko => "ko",
                                    KaraokeKind::Kt => "kt",
                                };
                            }
                        }
                    }
                }
            }
            if has_kara {
                kara.push((cur_text, cur_dur_cs, cur_tag));
            }
            line.raw_set("text_stripped", stripped)?;
            let start = line.get::<i64>("start_time").unwrap_or(0);
            let end = line.get::<i64>("end_time").unwrap_or(0);
            line.raw_set("duration", end.saturating_sub(start).max(0))?;
            line.raw_set("mid_time", start.midpoint(end))?;

            let kara_tbl = lua.create_table_with_capacity(kara.len(), 1)?;
            let mut acc_ms = 0i64;
            for (idx, (ktext, dur_cs, tag_name)) in kara.into_iter().enumerate() {
                let dur_ms = i64::from(dur_cs) * 10;
                let st_tbl = lua.create_table_with_capacity(0, 10)?;
                st_tbl.raw_set("i", i64::try_from(idx + 1).unwrap_or(i64::MAX))?;
                st_tbl.raw_set("duration", dur_ms)?;
                st_tbl.raw_set("start_time", acc_ms)?;
                st_tbl.raw_set("end_time", acc_ms.saturating_add(dur_ms))?;
                st_tbl.raw_set("tag", tag_name)?;
                st_tbl.raw_set("text", ktext.as_str())?;
                st_tbl.raw_set("text_stripped", ktext.trim())?;
                kara_tbl.raw_set(idx + 1, st_tbl)?;
                acc_ms = acc_ms.saturating_add(dur_ms);
            }
            kara_tbl.raw_set("n", kara_tbl.raw_len())?;
            line.raw_set("kara", kara_tbl)?;
            Ok(Value::Table(line))
        })?,
    )
}

fn register_karaskel_size(
    tbl: &Table,
    lua: &Lua,
    runtime: &Rc<RefCell<RuntimeState>>,
) -> mlua::Result<()> {
    let rt_text = Rc::clone(runtime);
    tbl.raw_set(
        "preproc_line_size",
        lua.create_function(move |_lua, args: Variadic<Value>| {
            let vals: Vec<Value> = args.into_iter().collect();
            let (meta_v, styles_v, line_v) = match vals.len() {
                3 => (&vals[0], &vals[1], &vals[2]),
                4.. => (&vals[1], &vals[2], &vals[3]),
                _ => return Ok(Value::Nil),
            };
            let Value::Table(line) = line_v else {
                return Ok(Value::Nil);
            };
            compute_karaskel_line_size(meta_v, styles_v, line, &rt_text)
        })?,
    )
}

fn compute_karaskel_line_size(
    meta_v: &Value,
    styles_v: &Value,
    line: &Table,
    rt_text: &Rc<RefCell<RuntimeState>>,
) -> mlua::Result<Value> {
    let style_name = line
        .get::<String>("style")
        .unwrap_or_else(|_| "Default".to_owned());
    let styleref_tbl = match line.get::<Value>("styleref") {
        Ok(Value::Table(t)) => Some(t),
        _ => match styles_v {
            Value::Table(st_map) => match st_map.get::<Value>(style_name.as_str()) {
                Ok(Value::Table(t)) => Some(t),
                _ => st_map.get::<Value>(1).ok().and_then(|v| match v {
                    Value::Table(t) => Some(t),
                    _ => None,
                }),
            },
            _ => None,
        },
    };
    if let Some(ref st_t) = styleref_tbl {
        line.raw_set("styleref", st_t.clone())?;
    }
    let style = match styleref_tbl {
        Some(ref st_t) => style_table_to_ass_style(st_t)?,
        None => AssStyle::default(),
    };
    let text_stripped = line
        .get::<String>("text_stripped")
        .or_else(|_| line.get::<String>("text"))
        .unwrap_or_default();
    let metric = rt_text
        .borrow()
        .text_extents
        .extents(&style, &text_stripped);
    line.raw_set("width", metric.width)?;
    line.raw_set("height", metric.height)?;
    line.raw_set("descent", metric.descent)?;
    line.raw_set("extlead", metric.ext_lead)?;

    let (res_x, res_y) = if let Value::Table(mt) = meta_v {
        (
            mt.get::<f64>("res_x").unwrap_or(1920.0),
            mt.get::<f64>("res_y").unwrap_or(1080.0),
        )
    } else {
        (1920.0, 1080.0)
    };
    let align = style.alignment();
    let eff_margin = |field: &str, style_def: i32| {
        let v = line.get::<f64>(field).unwrap_or(0.0);
        if v > 0.0 { v } else { f64::from(style_def) }
    };
    let ml = eff_margin("margin_l", style.margin_l());
    let mr = eff_margin("margin_r", style.margin_r());
    let mv = eff_margin("margin_v", style.margin_v());
    let left = match align % 3 {
        1 => ml,
        2 => (res_x - ml - mr - metric.width) * 0.5 + ml,
        _ => res_x - mr - metric.width,
    };
    let top = match align {
        7..=9 => mv,
        4..=6 => (res_y - metric.height) * 0.5,
        _ => res_y - mv - metric.height,
    };
    let (right, center) = (left + metric.width, left + metric.width * 0.5);
    let (middle, bottom) = (top + metric.height * 0.5, top + metric.height);
    line.raw_set("left", left)?;
    line.raw_set("center", center)?;
    line.raw_set("right", right)?;
    line.raw_set("top", top)?;
    line.raw_set("middle", middle)?;
    line.raw_set("bottom", bottom)?;
    line.raw_set(
        "x",
        match align % 3 {
            1 => left,
            2 => center,
            _ => right,
        },
    )?;
    line.raw_set(
        "y",
        match align {
            7..=9 => top,
            4..=6 => middle,
            _ => bottom,
        },
    )?;
    line.raw_set("eff_margin_l", ml)?;
    line.raw_set("eff_margin_r", mr)?;
    line.raw_set("eff_margin_v", mv)?;
    Ok(Value::Table(line.clone()))
}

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
        && let Ok(fmt_fn) = str_tbl.raw_get::<Function>("format")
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

fn canonicalize_allowed_include(
    allowed_dirs: &[PathBuf],
    requested: &str,
) -> Result<Option<PathBuf>, AutomationError> {
    let req_path = Path::new(requested);
    let has_drive_prefix = requested.len() >= 2
        && requested.as_bytes()[1] == b':'
        && requested.as_bytes()[0].is_ascii_alphabetic();
    if requested.is_empty()
        || requested.contains('\0')
        || has_drive_prefix
        || req_path.is_absolute()
        || req_path.has_root()
        || requested.contains("..")
        || req_path.components().any(|c| {
            matches!(
                c,
                Component::Prefix(_) | Component::RootDir | Component::ParentDir
            )
        })
    {
        return Err(AutomationError::SandboxViolation(format!(
            "blocked include outside sandbox directories: '{requested}'"
        )));
    }
    for dir in allowed_dirs {
        let Ok(canon_dir) = fs::canonicalize(dir) else {
            continue;
        };
        let candidate = canon_dir.join(req_path);
        if candidate.is_file() {
            let canon_file =
                fs::canonicalize(&candidate).map_err(|source| AutomationError::Io {
                    path: candidate,
                    source,
                })?;
            if !canon_file.starts_with(&canon_dir) {
                return Err(AutomationError::SandboxViolation(format!(
                    "blocked include traversal outside '{}': '{requested}'",
                    canon_dir.display()
                )));
            }
            return Ok(Some(canon_file));
        }
    }
    Ok(None)
}

fn install_safe_load_wrappers(lua: &Lua, globals: &Table) -> mlua::Result<()> {
    if let Ok(Value::Function(orig_loadstring)) = globals.raw_get::<Value>("loadstring") {
        globals.raw_set(
            "loadstring",
            lua.create_function(move |lua, args: Variadic<Value>| {
                let vals: Vec<Value> = args.into_iter().collect();
                if let Some(Value::String(s)) = vals.first()
                    && s.as_bytes().first() == Some(&0x1B)
                {
                    let mut mv = MultiValue::new();
                    mv.push_back(Value::Nil);
                    mv.push_back(Value::String(
                        lua.create_string("binary bytecode chunk blocked in sandbox")?,
                    ));
                    return Ok(mv);
                }
                let mut mv = MultiValue::new();
                for v in vals {
                    mv.push_back(v);
                }
                orig_loadstring.call::<MultiValue>(mv)
            })?,
        )?;
    }

    if let Ok(Value::Function(orig_load)) = globals.raw_get::<Value>("load") {
        globals.raw_set(
            "load",
            lua.create_function(move |lua, args: Variadic<Value>| {
                let mut vals: Vec<Value> = args.into_iter().collect();
                if let Some(Value::String(s)) = vals.first()
                    && s.as_bytes().first() == Some(&0x1B)
                {
                    let mut mv = MultiValue::new();
                    mv.push_back(Value::Nil);
                    mv.push_back(Value::String(
                        lua.create_string("binary bytecode chunk blocked in sandbox")?,
                    ));
                    return Ok(mv);
                }
                if let Some(Value::String(mode)) = vals.get(2)
                    && mode.as_bytes().contains(&b'b')
                {
                    let mut mv = MultiValue::new();
                    mv.push_back(Value::Nil);
                    mv.push_back(Value::String(
                        lua.create_string("binary bytecode chunk blocked in sandbox")?,
                    ));
                    return Ok(mv);
                }
                if let Some(Value::Function(reader)) = vals.first().cloned() {
                    let seen_non_empty = Rc::new(Cell::new(false));
                    let blocked = Rc::new(Cell::new(false));
                    let seen_c = Rc::clone(&seen_non_empty);
                    let blocked_c = Rc::clone(&blocked);
                    let wrapped_reader =
                        lua.create_function(move |_, ()| -> mlua::Result<Value> {
                            let chunk = reader.call::<Value>(())?;
                            if let Value::String(ref s) = chunk
                                && !s.as_bytes().is_empty()
                                && !seen_c.get()
                            {
                                seen_c.set(true);
                                if s.as_bytes()[0] == 0x1B {
                                    blocked_c.set(true);
                                    return Ok(Value::Nil);
                                }
                            }
                            Ok(chunk)
                        })?;
                    vals[0] = Value::Function(wrapped_reader);
                    let mut mv = MultiValue::new();
                    for v in vals {
                        mv.push_back(v);
                    }
                    let res = orig_load.call::<MultiValue>(mv)?;
                    if blocked.get() {
                        let mut err_mv = MultiValue::new();
                        err_mv.push_back(Value::Nil);
                        err_mv.push_back(Value::String(
                            lua.create_string("binary bytecode chunk blocked in sandbox")?,
                        ));
                        return Ok(err_mv);
                    }
                    return Ok(res);
                }
                let mut mv = MultiValue::new();
                for v in vals {
                    mv.push_back(v);
                }
                orig_load.call::<MultiValue>(mv)
            })?,
        )?;
    }

    Ok(())
}

fn wrap_abort_gate(
    lua: &Lua,
    orig: Function,
    runtime: &Rc<RefCell<RuntimeState>>,
) -> mlua::Result<Function> {
    let rt = Rc::clone(runtime);
    lua.create_function(move |_, args: Variadic<Value>| {
        if let Ok(st) = rt.try_borrow()
            && (st.aborted || st.is_cancelled())
        {
            return Err(st.abort_lua_error());
        }
        let mv = MultiValue::from_iter(args);
        let res = orig.call::<MultiValue>(mv);
        if let Ok(st) = rt.try_borrow()
            && (st.aborted || st.is_cancelled())
        {
            return Err(st.abort_lua_error());
        }
        res
    })
}

fn install_abort_wrappers(
    lua: &Lua,
    globals: &Table,
    runtime: &Rc<RefCell<RuntimeState>>,
) -> mlua::Result<()> {
    for name in ["pcall", "xpcall"] {
        if let Ok(Value::Function(orig)) = globals.raw_get::<Value>(name) {
            globals.raw_set(name, wrap_abort_gate(lua, orig, runtime)?)?;
        }
    }
    if let Ok(Value::Table(co_tbl)) = globals.raw_get::<Value>("coroutine")
        && let Ok(Value::Function(orig_resume)) = co_tbl.raw_get::<Value>("resume")
    {
        co_tbl.raw_set("resume", wrap_abort_gate(lua, orig_resume, runtime)?)?;
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn install_safe_stdlib_dos_guards(
    lua: &Lua,
    globals: &Table,
    runtime: &Rc<RefCell<RuntimeState>>,
) -> mlua::Result<()> {
    if let Ok(str_tbl) = globals.raw_get::<Table>("string") {
        if let Ok(Value::Function(orig_rep)) = str_tbl.raw_get::<Value>("rep") {
            str_tbl.raw_set(
                "rep",
                lua.create_function(move |lua, args: Variadic<Value>| {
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
                })?,
            )?;
        }
        install_safe_string_patterns(lua, &str_tbl, runtime)?;
    }

    if let Ok(tbl_tbl) = globals.raw_get::<Table>("table") {
        if let Ok(Value::Function(orig_insert)) = tbl_tbl.raw_get::<Value>("insert") {
            tbl_tbl.raw_set(
                "insert",
                lua.create_function(move |lua, args: Variadic<Value>| {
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
                })?,
            )?;
        }

        if let Ok(Value::Function(orig_sort)) = tbl_tbl.raw_get::<Value>("sort") {
            let sort_rt = Rc::clone(runtime);
            tbl_tbl.raw_set(
                "sort",
                lua.create_function(move |lua, args: Variadic<Value>| {
                    if let Ok(st) = sort_rt.try_borrow()
                        && (st.aborted || st.is_cancelled())
                    {
                        return Err(st.abort_lua_error());
                    }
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
                        let cmp_rt = Rc::clone(&sort_rt);
                        let mut cmp_ops = 0u64;
                        let wrapped_comp =
                            lua.create_function_mut(move |_, (a, b): (Value, Value)| {
                                cmp_ops = cmp_ops.wrapping_add(1);
                                if let Ok(mut st) = cmp_rt.try_borrow_mut() {
                                    if st.is_cancelled() {
                                        st.aborted = true;
                                        return Err(mlua::Error::external(CancelledSentinel));
                                    }
                                    if st.aborted {
                                        return Err(st.abort_lua_error());
                                    }
                                    if cmp_ops.trailing_zeros() >= 10 {
                                        st.instructions_executed =
                                            st.instructions_executed.saturating_add(1_024);
                                        if st.instructions_executed > st.max_instructions {
                                            st.aborted = true;
                                            let msg = format!(
                                                "sandbox instruction budget exceeded ({})",
                                                st.max_instructions
                                            );
                                            st.abort_reason.get_or_insert_with(|| msg.clone());
                                            return Err(mlua::Error::RuntimeError(msg));
                                        }
                                        if st.total_exec_elapsed() > st.max_wall_time {
                                            st.aborted = true;
                                            let msg = format!(
                                                "sandbox wall-clock timeout exceeded ({:?})",
                                                st.max_wall_time
                                            );
                                            st.abort_reason.get_or_insert_with(|| msg.clone());
                                            return Err(mlua::Error::RuntimeError(msg));
                                        }
                                    }
                                }
                                comp.call::<Value>((a, b))
                            })?;
                        vals[1] = Value::Function(wrapped_comp);
                    }
                    orig_sort.call::<MultiValue>(MultiValue::from_vec(vals))
                })?,
            )?;
        }

        if let Ok(Value::Function(orig_foreachi)) = tbl_tbl.raw_get::<Value>("foreachi") {
            let fe_rt = Rc::clone(runtime);
            tbl_tbl.raw_set(
                "foreachi",
                lua.create_function(move |lua, args: Variadic<Value>| {
                    if let Ok(st) = fe_rt.try_borrow()
                        && (st.aborted || st.is_cancelled())
                    {
                        return Err(st.abort_lua_error());
                    }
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
                        let cb_rt = Rc::clone(&fe_rt);
                        let mut cb_ops = 0u64;
                        let wrapped_cb =
                            lua.create_function_mut(move |_, cb_args: Variadic<Value>| {
                                cb_ops = cb_ops.wrapping_add(1);
                                if let Ok(mut st) = cb_rt.try_borrow_mut() {
                                    if st.is_cancelled() {
                                        st.aborted = true;
                                        return Err(mlua::Error::external(CancelledSentinel));
                                    }
                                    if st.aborted {
                                        return Err(st.abort_lua_error());
                                    }
                                    if cb_ops.trailing_zeros() >= 10 {
                                        st.instructions_executed =
                                            st.instructions_executed.saturating_add(1_024);
                                        if st.instructions_executed > st.max_instructions {
                                            st.aborted = true;
                                            let msg = format!(
                                                "sandbox instruction budget exceeded ({})",
                                                st.max_instructions
                                            );
                                            st.abort_reason.get_or_insert_with(|| msg.clone());
                                            return Err(mlua::Error::RuntimeError(msg));
                                        }
                                        if st.total_exec_elapsed() > st.max_wall_time {
                                            st.aborted = true;
                                            let msg = format!(
                                                "sandbox wall-clock timeout exceeded ({:?})",
                                                st.max_wall_time
                                            );
                                            st.abort_reason.get_or_insert_with(|| msg.clone());
                                            return Err(mlua::Error::RuntimeError(msg));
                                        }
                                    }
                                }
                                cb.call::<MultiValue>(MultiValue::from_iter(cb_args))
                            })?;
                        vals[1] = Value::Function(wrapped_cb);
                    }
                    orig_foreachi.call::<MultiValue>(MultiValue::from_vec(vals))
                })?,
            )?;
        }
    }

    Ok(())
}

/// Applies Aegisub globals, sandbox stdlib restrictions, and `include` / `require`.
#[allow(clippy::too_many_lines)]
pub(crate) fn install_aegisub_runtime(
    lua: &Lua,
    aegisub_tbl: &Table,
    runtime: &Rc<RefCell<RuntimeState>>,
) -> Result<(), AutomationError> {
    let globals = lua.globals();

    if runtime.borrow().safe_sandbox {
        let mut safe_os_opt: Option<Table> = None;
        if let Ok(os_tbl) = globals.raw_get::<Table>("os") {
            let safe_os = lua.create_table_with_capacity(0, 3)?;
            for allowed in ["clock", "time", "difftime"] {
                if let Ok(val) = os_tbl.raw_get::<Value>(allowed)
                    && !matches!(val, Value::Nil)
                {
                    safe_os.raw_set(allowed, val)?;
                }
            }
            globals.raw_set("os", safe_os.clone())?;
            safe_os_opt = Some(safe_os);
        }
        globals.raw_set("io", Value::Nil)?;
        globals.raw_set("debug", Value::Nil)?;
        globals.raw_set("jit", Value::Nil)?;
        globals.raw_set("dofile", Value::Nil)?;
        globals.raw_set("loadfile", Value::Nil)?;
        globals.raw_set("newproxy", Value::Nil)?;
        install_safe_load_wrappers(lua, &globals)?;
        install_safe_stdlib_dos_guards(lua, &globals, runtime)?;
        if let Ok(pkg_tbl) = globals.raw_get::<Table>("package") {
            pkg_tbl.raw_set("loadlib", Value::Nil)?;
            pkg_tbl.raw_set("searchpath", Value::Nil)?;
            pkg_tbl.raw_set("cpath", "")?;
            pkg_tbl.raw_set("path", "")?;
            if let Ok(loaded) = pkg_tbl.raw_get::<Table>("loaded") {
                if let Some(safe_os) = safe_os_opt {
                    loaded.raw_set("os", safe_os)?;
                } else {
                    loaded.raw_set("os", Value::Nil)?;
                }
                loaded.raw_set("io", Value::Nil)?;
                loaded.raw_set("jit", Value::Nil)?;
                loaded.raw_set("debug", Value::Nil)?;
            }
            if let Ok(preload) = pkg_tbl.raw_get::<Table>("preload") {
                for mod_name in ["os", "io", "jit", "debug", "ffi"] {
                    preload.raw_set(mod_name, Value::Nil)?;
                }
            }
        }
    }

    install_abort_wrappers(lua, &globals, runtime)?;
    install_bit_library(lua)?;
    let unicode_tbl = build_unicode_table(lua)?;
    let re_tbl = build_re_table(lua)?;
    let karaskel_tbl = build_karaskel_table(lua, runtime)?;
    lua.load(UTILS_LUA_SRC)
        .set_name("utils.lua")
        .set_mode(ChunkMode::Text)
        .exec()?;

    globals.raw_set("unicode", unicode_tbl.clone())?;
    globals.raw_set("karaskel", karaskel_tbl.clone())?;
    globals.raw_set(
        "cleantags",
        lua.create_function(|_, text: String| Ok(clean_ass_tags(&text)))?,
    )?;

    let util_tbl: Table = globals.raw_get("utils")?;
    aegisub_tbl.raw_set("util", util_tbl.clone())?;
    aegisub_tbl.raw_set("unicode", unicode_tbl.clone())?;
    aegisub_tbl.raw_set("re", re_tbl.clone())?;

    install_progress_and_logging(lua, aegisub_tbl, runtime)?;
    install_media_and_clipboard(
        lua,
        aegisub_tbl,
        runtime,
        &util_tbl,
        &unicode_tbl,
        &re_tbl,
        &karaskel_tbl,
    )
}

fn install_progress_table(
    lua: &Lua,
    aegisub_tbl: &Table,
    runtime: &Rc<RefCell<RuntimeState>>,
) -> Result<(), AutomationError> {
    let progress = lua.create_table_with_capacity(0, 4)?;
    let (p_set, p_task, p_title, p_cancel) = (
        Rc::clone(runtime),
        Rc::clone(runtime),
        Rc::clone(runtime),
        Rc::clone(runtime),
    );
    progress.raw_set(
        "set",
        lua.create_function(move |_, pct: f64| {
            let clamped = if pct.is_finite() {
                pct.clamp(0.0, 100.0)
            } else {
                0.0
            };
            let mut st = p_set.borrow_mut();
            st.progress_pct = clamped;
            st.notify_progress(true, false);
            Ok(())
        })?,
    )?;
    progress.raw_set(
        "task",
        lua.create_function(move |_, msg: String| {
            let mut st = p_task.borrow_mut();
            st.progress_task = Some(msg);
            st.notify_progress(false, true);
            Ok(())
        })?,
    )?;
    progress.raw_set(
        "title",
        lua.create_function(move |_, msg: String| {
            let mut st = p_title.borrow_mut();
            st.progress_title = Some(msg);
            st.notify_progress(false, true);
            Ok(())
        })?,
    )?;
    progress.raw_set(
        "is_cancelled",
        lua.create_function(move |_, ()| Ok(p_cancel.borrow().is_cancelled()))?,
    )?;
    aegisub_tbl.raw_set("progress", progress)?;
    Ok(())
}

fn install_progress_and_logging(
    lua: &Lua,
    aegisub_tbl: &Table,
    runtime: &Rc<RefCell<RuntimeState>>,
) -> Result<(), AutomationError> {
    install_progress_table(lua, aegisub_tbl, runtime)?;

    let (cancel_rt, log_rt, dbg_rt) = (Rc::clone(runtime), Rc::clone(runtime), Rc::clone(runtime));
    aegisub_tbl.raw_set(
        "cancel",
        lua.create_function(move |_, ()| -> mlua::Result<()> {
            let mut st = cancel_rt.borrow_mut();
            st.cancelled = true;
            st.aborted = true;
            Err(mlua::Error::external(CancelledSentinel))
        })?,
    )?;
    aegisub_tbl.raw_set(
        "log",
        lua.create_function(move |lua, args: Variadic<Value>| {
            let level_hint = if args.len() > 1 {
                match args.first() {
                    Some(Value::Integer(n)) => Some(*n),
                    Some(Value::Number(f)) if f.is_finite() =>
                    {
                        #[allow(clippy::cast_possible_truncation)]
                        Some(f.trunc() as i64)
                    }
                    _ => None,
                }
            } else {
                None
            };
            let msg = format_lua_log_args(lua, args);
            let mut st = log_rt.borrow_mut();
            let lvl = match level_hint {
                Some(0) => MacroLogLevel::Error,
                Some(1) => MacroLogLevel::Warn,
                Some(2 | 3) | None => MacroLogLevel::Info,
                Some(_) => MacroLogLevel::Debug,
            };
            if !msg.is_empty() && level_hint.is_none_or(|l| l <= i64::from(st.trace_level)) {
                st.record_log(lvl, msg).map_err(mlua::Error::external)?;
            }
            Ok(())
        })?,
    )?;
    let debug_tbl = lua.create_table_with_capacity(0, 2)?;
    debug_tbl.raw_set(
        "out",
        lua.create_function(move |lua, args: Variadic<Value>| {
            let msg = format_lua_log_args(lua, args);
            if !msg.is_empty() {
                dbg_rt
                    .borrow_mut()
                    .record_log(MacroLogLevel::Debug, msg)
                    .map_err(mlua::Error::external)?;
            }
            Ok(())
        })?,
    )?;
    aegisub_tbl.raw_set("debug", debug_tbl)?;

    lua.load(
        r#"
        aegisub.dialog = {
            display = function(config, buttons, button_ids)
                return coroutine.yield("__hlouis_dialog__", config, buttons, button_ids)
            end
        }
        "#,
    )
    .set_name("aegisub_dialog.lua")
    .set_mode(ChunkMode::Text)
    .exec()?;
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn install_media_and_clipboard(
    lua: &Lua,
    aegisub_tbl: &Table,
    runtime: &Rc<RefCell<RuntimeState>>,
    util_tbl: &Table,
    unicode_tbl: &Table,
    re_tbl: &Table,
    karaskel_tbl: &Table,
) -> Result<(), AutomationError> {
    let globals = lua.globals();
    let path_rt = Rc::clone(runtime);
    aegisub_tbl.raw_set(
        "decode_path",
        lua.create_function(move |_, raw: String| Ok(path_rt.borrow().paths.decode_path(&raw)))?,
    )?;

    let vs_rt = Rc::clone(runtime);
    aegisub_tbl.raw_set(
        "video_size",
        lua.create_function(move |_, ()| -> mlua::Result<MultiValue> {
            let st = vs_rt.borrow();
            let Some(ref v) = st.video else {
                return Ok(MultiValue::new());
            };
            let mut mv = MultiValue::new();
            mv.push_back(Value::Integer(i64::from(v.width)));
            mv.push_back(Value::Integer(i64::from(v.height)));
            mv.push_back(Value::Number(v.aspect_ratio));
            mv.push_back(Value::Integer(i64::from(v.aspect_ratio_type)));
            Ok(mv)
        })?,
    )?;
    let ffm_rt = Rc::clone(runtime);
    aegisub_tbl.raw_set(
        "frame_from_ms",
        lua.create_function(move |_, ms: f64| {
            let st = ffm_rt.borrow();
            #[allow(clippy::cast_possible_truncation)]
            let ms_i = if ms.is_finite() { ms.round() as i64 } else { 0 };
            Ok(st.video.as_ref().map(|v| v.frame_from_ms(ms_i)))
        })?,
    )?;
    let mff_rt = Rc::clone(runtime);
    aegisub_tbl.raw_set(
        "ms_from_frame",
        lua.create_function(move |_, frame: i64| {
            let st = mff_rt.borrow();
            Ok(st.video.as_ref().map(|v| v.ms_from_frame(frame)))
        })?,
    )?;
    let kf_rt = Rc::clone(runtime);
    aegisub_tbl.raw_set(
        "keyframes",
        lua.create_function(move |lua, ()| {
            let st = kf_rt.borrow();
            let tbl = lua.create_table()?;
            if let Some(ref v) = st.video {
                for (i, &kf) in v.keyframes.iter().enumerate() {
                    tbl.raw_set(i + 1, kf)?;
                }
            }
            Ok(tbl)
        })?,
    )?;

    let ext_rt = Rc::clone(runtime);
    aegisub_tbl.raw_set(
        "text_extents",
        lua.create_function(move |_, (style_tbl, text): (Table, String)| {
            let st = style_table_to_ass_style(&style_tbl)?;
            let m = ext_rt.borrow().text_extents.extents(&st, &text);
            Ok((m.width, m.height, m.descent, m.ext_lead))
        })?,
    )?;

    let clip_tbl = lua.create_table_with_capacity(0, 2)?;
    let clip_get_rt = Rc::clone(runtime);
    clip_tbl.raw_set(
        "get",
        lua.create_function(move |_, ()| {
            let text = clip_get_rt
                .borrow()
                .clipboard
                .lock()
                .map_or_else(|_| String::new(), |g| g.clone());
            Ok(text)
        })?,
    )?;
    let set_clip_rt = Rc::clone(runtime);
    clip_tbl.raw_set(
        "set",
        lua.create_function(move |_, text: String| {
            if let Ok(mut guard) = set_clip_rt.borrow().clipboard.lock() {
                *guard = text;
                Ok(true)
            } else {
                Ok(false)
            }
        })?,
    )?;
    aegisub_tbl.raw_set("clipboard", clip_tbl.clone())?;

    let include_rt = Rc::clone(runtime);
    let util_for_inc = util_tbl.clone();
    let unicode_for_inc = unicode_tbl.clone();
    let re_for_inc = re_tbl.clone();
    let kara_for_inc = karaskel_tbl.clone();
    globals.raw_set(
        "include",
        lua.create_function(move |lua, name: String| -> mlua::Result<Value> {
            let norm = name.trim().replace('\\', "/");
            match norm.to_ascii_lowercase().as_str() {
                "utils.lua" | "utils-auto4.lua" | "utils" => {
                    return Ok(Value::Table(util_for_inc.clone()));
                }
                "unicode.lua" | "unicode" => return Ok(Value::Table(unicode_for_inc.clone())),
                "karaskel.lua" | "karaskel" => return Ok(Value::Table(kara_for_inc.clone())),
                "cleantags.lua" | "cleantags" => {
                    return lua.globals().raw_get("cleantags");
                }
                "re.lua" | "re" => return Ok(Value::Table(re_for_inc.clone())),
                _ => {}
            }
            let resolved = {
                let st = include_rt.borrow();
                canonicalize_allowed_include(&st.allowed_include_dirs, &name)
                    .map_err(mlua::Error::external)?
            };
            let Some(path) = resolved else {
                return Err(mlua::Error::RuntimeError(format!(
                    "include '{name}' not found in allowed include directories"
                )));
            };
            {
                let mut st = include_rt.borrow_mut();
                if st.loaded_includes.contains(&path) {
                    return Ok(Value::Boolean(true));
                }
                st.loaded_includes.insert(path.clone());
            }
            let src = fs::read_to_string(&path).map_err(|e| {
                mlua::Error::external(AutomationError::Io {
                    path: path.clone(),
                    source: e,
                })
            })?;
            if include_rt.borrow().safe_sandbox && src.as_bytes().starts_with(b"\x1b") {
                return Err(mlua::Error::external(AutomationError::SandboxViolation(
                    format!("blocked binary bytecode include: '{name}'"),
                )));
            }
            lua.load(&src)
                .set_name(name)
                .set_mode(ChunkMode::Text)
                .call::<Value>(())
        })?,
    )?;

    if let Ok(pkg_tbl) = globals.raw_get::<Table>("package")
        && let Ok(preload) = pkg_tbl.raw_get::<Table>("preload")
    {
        let u1 = util_tbl.clone();
        preload.raw_set(
            "aegisub.util",
            lua.create_function(move |_, ()| Ok(u1.clone()))?,
        )?;
        let u1b = util_tbl.clone();
        preload.raw_set(
            "aegisub.utils",
            lua.create_function(move |_, ()| Ok(u1b.clone()))?,
        )?;
        let u2 = unicode_tbl.clone();
        preload.raw_set(
            "aegisub.unicode",
            lua.create_function(move |_, ()| Ok(u2.clone()))?,
        )?;
        let r1 = re_tbl.clone();
        preload.raw_set(
            "aegisub.re",
            lua.create_function(move |_, ()| Ok(r1.clone()))?,
        )?;
        let c1 = clip_tbl;
        preload.raw_set(
            "aegisub.clipboard",
            lua.create_function(move |_, ()| Ok(c1.clone()))?,
        )?;
        let k1 = karaskel_tbl.clone();
        preload.raw_set(
            "karaskel",
            lua.create_function(move |_, ()| Ok(k1.clone()))?,
        )?;
    }

    let require_rt = Rc::clone(runtime);
    if let Ok(pkg_tbl) = globals.raw_get::<Table>("package")
        && let Ok(loaders) = pkg_tbl.raw_get::<Table>("loaders")
    {
        let custom_loader =
            lua.create_function(move |lua, modname: String| -> mlua::Result<Value> {
                let rel = format!("{}.lua", modname.replace('.', "/"));
                let (resolved, safe_sandbox) = {
                    let st = require_rt.borrow();
                    let p = match canonicalize_allowed_include(&st.allowed_include_dirs, &rel) {
                        Ok(p) => p,
                        Err(err) => {
                            return Err(mlua::Error::external(err));
                        }
                    };
                    (p, st.safe_sandbox)
                };
                let Some(path) = resolved else {
                    return Ok(Value::String(
                        lua.create_string(format!("\n\tno sandbox module '{rel}'"))?,
                    ));
                };
                let src = fs::read_to_string(&path).map_err(mlua::Error::external)?;
                if safe_sandbox && src.as_bytes().starts_with(b"\x1b") {
                    return Err(mlua::Error::external(AutomationError::SandboxViolation(
                        format!("blocked binary bytecode module: '{modname}'"),
                    )));
                }
                let chunk = lua
                    .load(&src)
                    .set_name(modname)
                    .set_mode(ChunkMode::Text)
                    .into_function()?;
                Ok(Value::Function(chunk))
            })?;
        if runtime.borrow().safe_sandbox {
            let new_loaders = lua.create_table_with_capacity(2, 0)?;
            if let Ok(preload_loader) = loaders.raw_get::<Value>(1)
                && !matches!(preload_loader, Value::Nil)
            {
                new_loaders.raw_set(1, preload_loader)?;
                new_loaders.raw_set(2, custom_loader)?;
            } else {
                new_loaders.raw_set(1, custom_loader)?;
            }
            pkg_tbl.raw_set("loaders", new_loaders)?;
        } else {
            loaders.raw_set(loaders.raw_len() + 1, custom_loader)?;
        }
    }

    Ok(())
}
