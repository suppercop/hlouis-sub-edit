//! Embedded Aegisub Automation 4 Lua libraries (`aegisub.*`, `re`, `unicode`, `utils`,
//! `karaskel`, `cleantags`, `bit`, `clipboard`) and sandboxed `include`/`require` resolution.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ass_core::{
    AssStyle, OverrideItem, RawOverrideItem, TextBlock, parse_text_blocks, scan_override_block,
};
use karaskel::{KaraskelOutput, TextExtents, TextMetric, compute_line_pos, resolve_play_res};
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
const RE_FLAG_NOT_BOL: i64 = 8;
const RE_FLAG_NOT_EOL: i64 = 16;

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

fn map_fancy_err(err: &fancy_regex::Error) -> mlua::Error {
    mlua::Error::RuntimeError(format!("aegisub.re execution error: {err}"))
}

trait CaptureLike {
    fn group_len(&self) -> usize;
    fn group_span(&self, idx: usize) -> Option<(usize, usize)>;
}

impl CaptureLike for regex::Captures<'_> {
    #[inline]
    fn group_len(&self) -> usize {
        self.len()
    }

    #[inline]
    fn group_span(&self, idx: usize) -> Option<(usize, usize)> {
        self.get(idx).map(|m| (m.start(), m.end()))
    }
}

impl CaptureLike for fancy_regex::Captures<'_, str> {
    #[inline]
    fn group_len(&self) -> usize {
        self.len()
    }

    #[inline]
    fn group_span(&self, idx: usize) -> Option<(usize, usize)> {
        self.get(idx).map(|m| (m.start(), m.end()))
    }
}

const MAX_RE_CACHE: usize = 64;
const MAX_RE_CACHE_TOTAL_BYTES: usize = 8 * 1024 * 1024;
const MAX_RE_CACHE_PATTERN_LEN: usize = 4096;
const FANCY_BACKTRACK_LIMIT: usize = 250_000;
const FANCY_SIZE_LIMIT: usize = 2 * 1024 * 1024;
const RE_COMPILED_SIZE_LIMIT: usize = 2 * 1024 * 1024;

#[derive(Clone)]
enum CompiledRegexKind {
    Linear(regex::Regex),
    Fancy(fancy_regex::Regex),
}

struct ReCacheEntry {
    pattern: String,
    flags: i64,
    compiled: CompiledRegexKind,
    est_bytes: usize,
}

#[derive(Default)]
struct BoundedReCache {
    entries: Vec<ReCacheEntry>,
    total_bytes: usize,
}

thread_local! {
    static RE_CACHE: RefCell<BoundedReCache> = RefCell::new(BoundedReCache::default());
}

fn check_re_runtime(rt: &Rc<RefCell<RuntimeState>>) -> mlua::Result<()> {
    if let Ok(mut st) = rt.try_borrow_mut() {
        if st.is_cancelled() {
            st.aborted = true;
            return Err(mlua::Error::external(CancelledSentinel));
        }
        if st.aborted {
            return Err(st.abort_lua_error());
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
    Ok(())
}

fn apply_anchor_flags(pattern: &str, flags: i64) -> Cow<'_, str> {
    let no_line_start = (flags & RE_FLAG_NOT_BOL) != 0;
    let no_line_end = (flags & RE_FLAG_NOT_EOL) != 0;
    let newline_alt = (flags & RE_FLAG_NEWLINE_ALT) != 0;
    if (!no_line_start && !no_line_end)
        || !pattern
            .as_bytes()
            .iter()
            .any(|&b| b == b'^' || b == b'$' || b == b'\\')
    {
        return Cow::Borrowed(pattern);
    }

    let mut out = String::with_capacity(pattern.len() + 16);
    let mut chars = pattern.chars().peekable();
    let mut in_class = false;
    let mut class_head = false;
    let mut in_quoted = false;

    while let Some(ch) = chars.next() {
        if in_quoted {
            out.push(ch);
            if ch == '\\' && chars.peek() == Some(&'E') {
                if let Some(e) = chars.next() {
                    out.push(e);
                }
                in_quoted = false;
            }
            continue;
        }
        if ch == '\\' {
            if let Some(next) = chars.next() {
                if in_class {
                    out.push('\\');
                    out.push(next);
                    class_head = false;
                } else if next == 'Q' {
                    in_quoted = true;
                    out.push_str("\\Q");
                } else if (next == 'A' && no_line_start)
                    || ((next == 'z' || next == 'Z') && no_line_end)
                {
                    out.push_str("(?!)");
                } else {
                    out.push('\\');
                    out.push(next);
                }
            } else {
                out.push('\\');
            }
            continue;
        }
        if in_class {
            out.push(ch);
            if class_head && ch == '^' {
                continue;
            }
            if class_head && ch == ']' {
                class_head = false;
                continue;
            }
            class_head = false;
            if ch == ']' {
                in_class = false;
            }
            continue;
        }
        if ch == '[' {
            in_class = true;
            class_head = true;
            out.push('[');
        } else if ch == '^' && no_line_start {
            out.push_str(if newline_alt { "(?<=\\n)" } else { "(?!)" });
        } else if ch == '$' && no_line_end {
            out.push_str(if newline_alt { "(?=\\n)" } else { "(?!)" });
        } else {
            out.push(ch);
        }
    }
    Cow::Owned(out)
}

fn compile_lua_regex(pattern: &str, flags: i64) -> mlua::Result<CompiledRegexKind> {
    if pattern.len() <= MAX_RE_CACHE_PATTERN_LEN
        && let Some(cached) = RE_CACHE.with(|cache| {
            cache
                .borrow()
                .entries
                .iter()
                .find(|e| e.flags == flags && e.pattern == pattern)
                .map(|e| e.compiled.clone())
        })
    {
        return Ok(cached);
    }

    let effective_pat = apply_anchor_flags(pattern, flags);
    let compiled = match RegexBuilder::new(&effective_pat)
        .case_insensitive((flags & RE_FLAG_ICASE) != 0)
        .multi_line((flags & RE_FLAG_NEWLINE_ALT) != 0)
        .size_limit(RE_COMPILED_SIZE_LIMIT)
        .build()
    {
        Ok(rx) => CompiledRegexKind::Linear(rx),
        Err(regex::Error::Syntax(_)) => fancy_regex::RegexBuilder::new(&effective_pat)
            .case_insensitive((flags & RE_FLAG_ICASE) != 0)
            .multi_line((flags & RE_FLAG_NEWLINE_ALT) != 0)
            .backtrack_limit(FANCY_BACKTRACK_LIMIT)
            .delegate_size_limit(FANCY_SIZE_LIMIT)
            .build()
            .map(CompiledRegexKind::Fancy)
            .map_err(|e| mlua::Error::RuntimeError(format!("aegisub.re invalid regex: {e}")))?,
        Err(err) => {
            return Err(mlua::Error::RuntimeError(format!(
                "aegisub.re invalid regex: {err}"
            )));
        }
    };

    if pattern.len() <= MAX_RE_CACHE_PATTERN_LEN {
        let est_bytes = match &compiled {
            CompiledRegexKind::Linear(_) => pattern
                .len()
                .saturating_mul(128)
                .clamp(8_192, RE_COMPILED_SIZE_LIMIT),
            CompiledRegexKind::Fancy(_) => pattern
                .len()
                .saturating_mul(512)
                .clamp(32_768, FANCY_SIZE_LIMIT),
        };
        if est_bytes <= MAX_RE_CACHE_TOTAL_BYTES {
            RE_CACHE.with(|cache| {
                let mut cache = cache.borrow_mut();
                while cache.entries.len() >= MAX_RE_CACHE
                    || cache.total_bytes.saturating_add(est_bytes) > MAX_RE_CACHE_TOTAL_BYTES
                {
                    if cache.entries.is_empty() {
                        break;
                    }
                    let evicted = cache.entries.remove(0);
                    cache.total_bytes = cache.total_bytes.saturating_sub(evicted.est_bytes);
                }
                cache.total_bytes = cache.total_bytes.saturating_add(est_bytes);
                cache.entries.push(ReCacheEntry {
                    pattern: pattern.to_owned(),
                    flags,
                    compiled: compiled.clone(),
                    est_bytes,
                });
            });
        }
    }

    Ok(compiled)
}

#[derive(Clone)]
struct CompiledRegex {
    rx: CompiledRegexKind,
    nosub: bool,
    runtime: Rc<RefCell<RuntimeState>>,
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

fn regex_find_lua(
    lua: &Lua,
    rt: &Rc<RefCell<RuntimeState>>,
    rx: &CompiledRegexKind,
    text: &str,
) -> mlua::Result<Value> {
    check_re_runtime(rt)?;
    if text.len() > MAX_RE_BYTES {
        return Err(mlua::Error::RuntimeError(format!(
            "aegisub.re.find input exceeds {} MiB limit",
            MAX_RE_BYTES / (1024 * 1024)
        )));
    }
    let mut results = Vec::new();
    let mut step = 0usize;
    let mut push_span = |start: usize, end: usize| -> mlua::Result<()> {
        step += 1;
        if step.trailing_zeros() >= 6 {
            check_re_runtime(rt)?;
        }
        if results.len() >= MAX_RE_MATCHES {
            return Err(mlua::Error::RuntimeError(format!(
                "aegisub.re.find match count exceeds {MAX_RE_MATCHES} limit"
            )));
        }
        results.push(make_match_entry(lua, text, start, end)?);
        Ok(())
    };
    match rx {
        CompiledRegexKind::Linear(r) => {
            for m in r.find_iter(text) {
                push_span(m.start(), m.end())?;
            }
        }
        CompiledRegexKind::Fancy(r) => {
            for res in r.find_iter(text) {
                let m = res.map_err(|e| map_fancy_err(&e))?;
                push_span(m.start(), m.end())?;
            }
        }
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

fn captures_to_lua_table(
    lua: &Lua,
    text: &str,
    caps: &impl CaptureLike,
    nosub: bool,
) -> mlua::Result<Table> {
    let count = if nosub { 1 } else { caps.group_len() };
    let out = lua.create_table_with_capacity(count, 0)?;
    for idx in 0..count {
        if let Some((start, end)) = caps.group_span(idx) {
            out.raw_set(idx + 1, make_match_entry(lua, text, start, end)?)?;
        } else {
            out.raw_set(idx + 1, false)?;
        }
    }
    Ok(out)
}

fn regex_match_lua(
    lua: &Lua,
    rx: &CompiledRegexKind,
    nosub: bool,
    text: &str,
    start_pos: Option<usize>,
) -> mlua::Result<Value> {
    let mut byte_start = start_pos.map_or(0, |p| p.saturating_sub(1)).min(text.len());
    while byte_start > 0 && !text.is_char_boundary(byte_start) {
        byte_start -= 1;
    }
    let tbl = match rx {
        CompiledRegexKind::Linear(r) => {
            let Some(caps) = r.captures_at(text, byte_start) else {
                return Ok(Value::Nil);
            };
            captures_to_lua_table(lua, text, &caps, nosub)?
        }
        CompiledRegexKind::Fancy(r) => {
            let Some(caps) = r
                .captures_from_pos(text, byte_start)
                .map_err(|e| map_fancy_err(&e))?
            else {
                return Ok(Value::Nil);
            };
            captures_to_lua_table(lua, text, &caps, nosub)?
        }
    };
    Ok(Value::Table(tbl))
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
    text: &str,
    caps: &impl CaptureLike,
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
            if next == b'&' {
                push_re_checked(out, "&")?;
                i += 2;
                continue;
            }
            if next.is_ascii_digit() {
                let grp = usize::from(next - b'0');
                if let Some((start, end)) = caps.group_span(grp) {
                    push_re_checked(out, &text[start..end])?;
                }
                i += 2;
                continue;
            }
        } else if bytes[i] == b'&' {
            if let Some((start, end)) = caps.group_span(0) {
                push_re_checked(out, &text[start..end])?;
            }
            i += 1;
            continue;
        }
        let mut chunk_end = i + 1;
        while chunk_end < bytes.len() && bytes[chunk_end] != b'\\' && bytes[chunk_end] != b'&' {
            chunk_end += 1;
        }
        push_re_checked(out, &repl_tpl[i..chunk_end])?;
        i = chunk_end;
    }
    Ok(())
}

struct ReSubState {
    out: String,
    last_end: usize,
    count: usize,
    limit: usize,
}

impl ReSubState {
    fn new(capacity: usize, limit: usize) -> Self {
        Self {
            out: String::with_capacity(capacity),
            last_end: 0,
            count: 0,
            limit,
        }
    }

    #[inline]
    fn poll_runtime(&self, rt: &Rc<RefCell<RuntimeState>>) -> mlua::Result<()> {
        if self.count.trailing_zeros() >= 6 {
            check_re_runtime(rt)?;
        }
        Ok(())
    }

    #[inline]
    fn can_step(&self) -> mlua::Result<bool> {
        if self.count >= self.limit {
            return Ok(false);
        }
        if self.count >= MAX_RE_MATCHES {
            return Err(mlua::Error::RuntimeError(format!(
                "aegisub.re.sub match count exceeds {MAX_RE_MATCHES} limit"
            )));
        }
        Ok(true)
    }

    #[inline]
    fn step_literal(
        &mut self,
        text: &str,
        m_start: usize,
        m_end: usize,
        lit: &str,
    ) -> mlua::Result<bool> {
        if !self.can_step()? {
            return Ok(false);
        }
        push_re_checked(&mut self.out, &text[self.last_end..m_start])?;
        push_re_checked(&mut self.out, lit)?;
        self.last_end = m_end;
        self.count += 1;
        Ok(true)
    }

    fn step_capture(
        &mut self,
        lua: &Lua,
        text: &str,
        caps: &impl CaptureLike,
        repl_str: Option<&str>,
        repl_fn: Option<&Function>,
    ) -> mlua::Result<bool> {
        if !self.can_step()? {
            return Ok(false);
        }
        let Some((m0_start, m0_end)) = caps.group_span(0) else {
            return Ok(false);
        };
        let whole_match = &text[m0_start..m0_end];
        push_re_checked(&mut self.out, &text[self.last_end..m0_start])?;
        if let Some(tpl) = repl_str {
            expand_re_replacement(tpl, text, caps, &mut self.out)?;
        } else if let Some(f) = repl_fn {
            let mut mv = MultiValue::new();
            let grp_len = caps.group_len();
            if grp_len > 1 {
                for idx in 1..grp_len {
                    match caps.group_span(idx) {
                        Some((gs, ge)) => {
                            mv.push_back(Value::String(lua.create_string(&text[gs..ge])?));
                        }
                        None => mv.push_back(Value::Nil),
                    }
                }
            } else {
                mv.push_back(Value::String(lua.create_string(whole_match)?));
            }
            match f.call::<Value>(mv)? {
                Value::String(s) => push_re_checked(&mut self.out, &s.to_str()?)?,
                Value::Integer(i) => push_re_checked(&mut self.out, &i.to_string())?,
                Value::Number(n) => push_re_checked(&mut self.out, &n.to_string())?,
                _ => push_re_checked(&mut self.out, whole_match)?,
            }
        }
        self.last_end = m0_end;
        self.count += 1;
        Ok(true)
    }
}

fn run_re_sub_literal(
    rt: &Rc<RefCell<RuntimeState>>,
    rx: &CompiledRegexKind,
    text: &str,
    lit: &str,
    state: &mut ReSubState,
) -> mlua::Result<()> {
    match rx {
        CompiledRegexKind::Linear(r) => {
            for m in r.find_iter(text) {
                state.poll_runtime(rt)?;
                if !state.step_literal(text, m.start(), m.end(), lit)? {
                    break;
                }
            }
        }
        CompiledRegexKind::Fancy(r) => {
            for res in r.find_iter(text) {
                state.poll_runtime(rt)?;
                let m = res.map_err(|e| map_fancy_err(&e))?;
                if !state.step_literal(text, m.start(), m.end(), lit)? {
                    break;
                }
            }
        }
    }
    Ok(())
}

fn run_re_sub_captures(
    lua: &Lua,
    rt: &Rc<RefCell<RuntimeState>>,
    rx: &CompiledRegexKind,
    text: &str,
    repl_str: Option<&str>,
    repl_fn: Option<&Function>,
    state: &mut ReSubState,
) -> mlua::Result<()> {
    match rx {
        CompiledRegexKind::Linear(r) => {
            for caps in r.captures_iter(text) {
                state.poll_runtime(rt)?;
                if !state.step_capture(lua, text, &caps, repl_str, repl_fn)? {
                    break;
                }
            }
        }
        CompiledRegexKind::Fancy(r) => {
            for res in r.captures_iter(text) {
                state.poll_runtime(rt)?;
                let caps = res.map_err(|e| map_fancy_err(&e))?;
                if !state.step_capture(lua, text, &caps, repl_str, repl_fn)? {
                    break;
                }
            }
        }
    }
    Ok(())
}

fn regex_sub_lua(
    lua: &Lua,
    rt: &Rc<RefCell<RuntimeState>>,
    rx: &CompiledRegexKind,
    text: &str,
    repl: &Value,
    max_count: Option<usize>,
) -> mlua::Result<(String, usize)> {
    check_re_runtime(rt)?;
    if text.len() > MAX_RE_BYTES {
        return Err(mlua::Error::RuntimeError(format!(
            "aegisub.re.sub input exceeds {} MiB limit",
            MAX_RE_BYTES / (1024 * 1024)
        )));
    }
    let (repl_cow, repl_fn) = match repl {
        Value::String(s) => (Some(s.to_str()?), None),
        Value::Function(f) => (None, Some(f)),
        _ => {
            return Err(mlua::Error::RuntimeError(
                "aegisub.re.sub replacement must be string or function".to_owned(),
            ));
        }
    };
    let repl_str = repl_cow.as_deref();
    let is_literal_repl =
        repl_str.filter(|tpl| !tpl.as_bytes().iter().any(|&b| b == b'\\' || b == b'&'));
    let mut state = ReSubState::new(text.len().min(64 * 1024), max_count.unwrap_or(usize::MAX));
    if let Some(lit) = is_literal_repl {
        run_re_sub_literal(rt, rx, text, lit, &mut state)?;
    } else {
        run_re_sub_captures(lua, rt, rx, text, repl_str, repl_fn, &mut state)?;
    }
    push_re_checked(&mut state.out, &text[state.last_end..])?;
    Ok((state.out, state.count))
}

fn regex_split_lua(
    lua: &Lua,
    rt: &Rc<RefCell<RuntimeState>>,
    rx: &CompiledRegexKind,
    text: &str,
    skip_empty: bool,
    max_split: Option<usize>,
) -> mlua::Result<Table> {
    check_re_runtime(rt)?;
    if text.len() > MAX_RE_BYTES {
        return Err(mlua::Error::RuntimeError(format!(
            "aegisub.re.split input exceeds {} MiB limit",
            MAX_RE_BYTES / (1024 * 1024)
        )));
    }
    let mut parts = Vec::new();
    let mut last = 0usize;
    let limit = max_split.unwrap_or(usize::MAX);
    let mut step = 0usize;
    let mut push_match = |m_start: usize, m_end: usize| -> mlua::Result<bool> {
        step += 1;
        if step.trailing_zeros() >= 6 {
            check_re_runtime(rt)?;
        }
        if parts.len() >= limit {
            return Ok(false);
        }
        if parts.len() >= MAX_RE_MATCHES {
            return Err(mlua::Error::RuntimeError(format!(
                "aegisub.re.split segment count exceeds {MAX_RE_MATCHES} limit"
            )));
        }
        let seg = &text[last..m_start];
        if !skip_empty || !seg.is_empty() {
            parts.push(seg);
        }
        last = m_end;
        Ok(true)
    };
    match rx {
        CompiledRegexKind::Linear(r) => {
            for m in r.find_iter(text) {
                if !push_match(m.start(), m.end())? {
                    break;
                }
            }
        }
        CompiledRegexKind::Fancy(r) => {
            for res in r.find_iter(text) {
                let m = res.map_err(|e| map_fancy_err(&e))?;
                if !push_match(m.start(), m.end())? {
                    break;
                }
            }
        }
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

fn regex_gfind_iter(
    lua: &Lua,
    rt: &Rc<RefCell<RuntimeState>>,
    rx: &CompiledRegexKind,
    text: &str,
) -> mlua::Result<Function> {
    check_re_runtime(rt)?;
    if text.len() > MAX_RE_BYTES {
        return Err(mlua::Error::RuntimeError(format!(
            "aegisub.re.gfind input exceeds {} MiB limit",
            MAX_RE_BYTES / (1024 * 1024)
        )));
    }
    let mut spans: Vec<(String, usize, usize)> = Vec::new();
    let mut total_bytes = 0usize;
    let mut step = 0usize;
    let mut push_span = |start: usize, end: usize| -> mlua::Result<()> {
        step += 1;
        if step.trailing_zeros() >= 6 {
            check_re_runtime(rt)?;
        }
        if spans.len() >= MAX_RE_MATCHES {
            return Err(mlua::Error::RuntimeError(format!(
                "aegisub.re.gfind match count exceeds {MAX_RE_MATCHES} limit"
            )));
        }
        let s = &text[start..end];
        total_bytes = total_bytes.saturating_add(s.len());
        if total_bytes > MAX_RE_BYTES {
            return Err(mlua::Error::RuntimeError(format!(
                "aegisub.re.gfind collected bytes exceed {} MiB limit",
                MAX_RE_BYTES / (1024 * 1024)
            )));
        }
        spans.push((s.to_owned(), start + 1, end));
        Ok(())
    };
    match rx {
        CompiledRegexKind::Linear(r) => {
            for m in r.find_iter(text) {
                push_span(m.start(), m.end())?;
            }
        }
        CompiledRegexKind::Fancy(r) => {
            for res in r.find_iter(text) {
                let m = res.map_err(|e| map_fancy_err(&e))?;
                push_span(m.start(), m.end())?;
            }
        }
    }
    let rt_iter = Rc::clone(rt);
    let mut pos = 0usize;
    lua.create_function_mut(move |l, ()| {
        check_re_runtime(&rt_iter)?;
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

fn push_gmatch_row(
    rows: &mut Vec<Vec<Option<String>>>,
    total_bytes: &mut usize,
    text: &str,
    caps: &impl CaptureLike,
    nosub: bool,
) -> mlua::Result<()> {
    if rows.len() >= MAX_RE_MATCHES {
        return Err(mlua::Error::RuntimeError(format!(
            "aegisub.re.gmatch match count exceeds {MAX_RE_MATCHES} limit"
        )));
    }
    let grp_len = if nosub { 1 } else { caps.group_len() };
    let row: Vec<Option<String>> = if grp_len > 1 {
        (1..grp_len)
            .map(|idx| {
                caps.group_span(idx).map(|(gs, ge)| {
                    let s = &text[gs..ge];
                    *total_bytes = total_bytes.saturating_add(s.len());
                    s.to_owned()
                })
            })
            .collect()
    } else {
        vec![caps.group_span(0).map(|(gs, ge)| {
            let s = &text[gs..ge];
            *total_bytes = total_bytes.saturating_add(s.len());
            s.to_owned()
        })]
    };
    if *total_bytes > MAX_RE_BYTES {
        return Err(mlua::Error::RuntimeError(format!(
            "aegisub.re.gmatch collected bytes exceed {} MiB limit",
            MAX_RE_BYTES / (1024 * 1024)
        )));
    }
    rows.push(row);
    Ok(())
}

fn regex_gmatch_iter(
    lua: &Lua,
    rt: &Rc<RefCell<RuntimeState>>,
    rx: &CompiledRegexKind,
    nosub: bool,
    text: &str,
) -> mlua::Result<Function> {
    check_re_runtime(rt)?;
    if text.len() > MAX_RE_BYTES {
        return Err(mlua::Error::RuntimeError(format!(
            "aegisub.re.gmatch input exceeds {} MiB limit",
            MAX_RE_BYTES / (1024 * 1024)
        )));
    }
    let mut rows: Vec<Vec<Option<String>>> = Vec::new();
    let mut total_bytes = 0usize;
    let mut step = 0usize;
    match rx {
        CompiledRegexKind::Linear(r) => {
            for caps in r.captures_iter(text) {
                step += 1;
                if step.trailing_zeros() >= 6 {
                    check_re_runtime(rt)?;
                }
                push_gmatch_row(&mut rows, &mut total_bytes, text, &caps, nosub)?;
            }
        }
        CompiledRegexKind::Fancy(r) => {
            for res in r.captures_iter(text) {
                step += 1;
                if step.trailing_zeros() >= 6 {
                    check_re_runtime(rt)?;
                }
                let caps = res.map_err(|e| map_fancy_err(&e))?;
                push_gmatch_row(&mut rows, &mut total_bytes, text, &caps, nosub)?;
            }
        }
    }
    let rt_iter = Rc::clone(rt);
    let mut pos = 0usize;
    lua.create_function_mut(move |l, ()| {
        check_re_runtime(&rt_iter)?;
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
            regex_find_lua(lua, &this.runtime, &this.rx, &text)
        });
        methods.add_method(
            "match",
            |lua, this, (text, start): (String, Option<usize>)| {
                check_re_runtime(&this.runtime)?;
                regex_match_lua(lua, &this.rx, this.nosub, &text, start)
            },
        );
        methods.add_method("gfind", |lua, this, text: String| {
            regex_gfind_iter(lua, &this.runtime, &this.rx, &text)
        });
        methods.add_method("gmatch", |lua, this, text: String| {
            regex_gmatch_iter(lua, &this.runtime, &this.rx, this.nosub, &text)
        });
        methods.add_method(
            "sub",
            |lua, this, (text, repl, max_count): (String, Value, Option<usize>)| {
                let (out, cnt) =
                    regex_sub_lua(lua, &this.runtime, &this.rx, &text, &repl, max_count)?;
                #[allow(clippy::cast_possible_wrap)]
                Ok((out, cnt as i64))
            },
        );
        methods.add_method(
            "split",
            |lua, this, (text, skip_empty, max_split): (String, Option<bool>, Option<usize>)| {
                regex_split_lua(
                    lua,
                    &this.runtime,
                    &this.rx,
                    &text,
                    skip_empty.unwrap_or(false),
                    max_split,
                )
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

pub(crate) fn build_re_table(
    lua: &Lua,
    runtime: &Rc<RefCell<RuntimeState>>,
) -> mlua::Result<Table> {
    let tbl = lua.create_table_with_capacity(0, 14)?;
    tbl.raw_set("ICASE", ReFlag(RE_FLAG_ICASE))?;
    tbl.raw_set("NOSUB", ReFlag(RE_FLAG_NOSUB))?;
    tbl.raw_set("NEWLINE_ALT", ReFlag(RE_FLAG_NEWLINE_ALT))?;
    tbl.raw_set("NOT_BOL", ReFlag(RE_FLAG_NOT_BOL))?;
    tbl.raw_set("NOT_EOL", ReFlag(RE_FLAG_NOT_EOL))?;
    register_re_search(&tbl, lua, runtime)?;
    register_re_transform(&tbl, lua, runtime)?;
    Ok(tbl)
}

fn register_re_search(
    tbl: &Table,
    lua: &Lua,
    runtime: &Rc<RefCell<RuntimeState>>,
) -> mlua::Result<()> {
    let rt_c = Rc::clone(runtime);
    tbl.raw_set(
        "compile",
        lua.create_function(move |_, args: Variadic<Value>| {
            check_re_runtime(&rt_c)?;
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
                runtime: Rc::clone(&rt_c),
            })
        })?,
    )?;
    let find_runtime = Rc::clone(runtime);
    tbl.raw_set(
        "find",
        lua.create_function(move |lua, args: Variadic<Value>| {
            let vals: Vec<Value> = args.into_iter().collect();
            let (Some(Value::String(s)), Some(Value::String(pat))) = (vals.first(), vals.get(1))
            else {
                return Err(mlua::Error::RuntimeError(
                    "aegisub.re.find expects (str, pattern, ...)".to_owned(),
                ));
            };
            let flags = parse_re_flags(&vals[2..]);
            let rx = compile_lua_regex(&pat.to_str()?, flags)?;
            regex_find_lua(lua, &find_runtime, &rx, &s.to_str()?)
        })?,
    )?;
    let match_runtime = Rc::clone(runtime);
    tbl.raw_set(
        "match",
        lua.create_function(move |lua, args: Variadic<Value>| {
            check_re_runtime(&match_runtime)?;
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
    let iter_find_runtime = Rc::clone(runtime);
    tbl.raw_set(
        "gfind",
        lua.create_function(move |lua, args: Variadic<Value>| {
            let vals: Vec<Value> = args.into_iter().collect();
            let (Some(Value::String(s)), Some(Value::String(pat))) = (vals.first(), vals.get(1))
            else {
                return Err(mlua::Error::RuntimeError(
                    "aegisub.re.gfind expects (str, pattern, ...)".to_owned(),
                ));
            };
            let flags = parse_re_flags(&vals[2..]);
            let rx = compile_lua_regex(&pat.to_str()?, flags)?;
            regex_gfind_iter(lua, &iter_find_runtime, &rx, &s.to_str()?)
        })?,
    )?;
    let iter_match_runtime = Rc::clone(runtime);
    tbl.raw_set(
        "gmatch",
        lua.create_function(move |lua, args: Variadic<Value>| {
            let vals: Vec<Value> = args.into_iter().collect();
            let (Some(Value::String(s)), Some(Value::String(pat))) = (vals.first(), vals.get(1))
            else {
                return Err(mlua::Error::RuntimeError(
                    "aegisub.re.gmatch expects (str, pattern, ...)".to_owned(),
                ));
            };
            let flags = parse_re_flags(&vals[2..]);
            let rx = compile_lua_regex(&pat.to_str()?, flags)?;
            regex_gmatch_iter(
                lua,
                &iter_match_runtime,
                &rx,
                (flags & RE_FLAG_NOSUB) != 0,
                &s.to_str()?,
            )
        })?,
    )
}

fn register_re_transform(
    tbl: &Table,
    lua: &Lua,
    runtime: &Rc<RefCell<RuntimeState>>,
) -> mlua::Result<()> {
    let rt_s = Rc::clone(runtime);
    tbl.raw_set(
        "sub",
        lua.create_function(move |lua, args: Variadic<Value>| {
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
            let (out, cnt) = regex_sub_lua(lua, &rt_s, &rx, &s.to_str()?, repl, max_count)?;
            #[allow(clippy::cast_possible_wrap)]
            Ok((out, cnt as i64))
        })?,
    )?;
    let rt_sp = Rc::clone(runtime);
    tbl.raw_set(
        "split",
        lua.create_function(move |lua, args: Variadic<Value>| {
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
            regex_split_lua(lua, &rt_sp, &rx, &s.to_str()?, skip_empty, max_split)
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
    local head, tail = _match(s, "^%s*(%S+)%s*(.*)$")
    if head then
        return head, tail
    end
    return "", ""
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

math.trim = clamp

function interpolate(pct, min_v, max_v)
    if pct <= 0 then
        return min_v
    elseif pct >= 1 then
        return max_v
    else
        return min_v + (max_v - min_v) * pct
    end
end

function ass_color(r, g, b)
    return _format("&H%02X%02X%02X&", clamp(_floor(b + 0.5), 0, 255), clamp(_floor(g + 0.5), 0, 255), clamp(_floor(r + 0.5), 0, 255))
end

function ass_alpha(a)
    return _format("&H%02X&", clamp(_floor(a + 0.5), 0, 255))
end

function ass_style_color(r, g, b, a)
    a = a or 0
    return _format("&H%02X%02X%02X%02X&", clamp(_floor(a + 0.5), 0, 255), clamp(_floor(b + 0.5), 0, 255), clamp(_floor(g + 0.5), 0, 255), clamp(_floor(r + 0.5), 0, 255))
end

function extract_color(c)
    if _type(c) ~= "string" then return nil end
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

fn read_bold_from_lua_table(tbl: &Table) -> i32 {
    let Ok(v) = tbl.get::<Value>("bold") else {
        return 0;
    };
    match v {
        Value::Boolean(b) => {
            let raw = tbl
                .get::<Value>("__bold_weight")
                .ok()
                .and_then(|rw| match rw {
                    Value::Integer(i) => i32::try_from(i).ok(),
                    Value::Number(f) if f.is_finite() =>
                    {
                        #[allow(clippy::cast_possible_truncation)]
                        Some(f.round().clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32)
                    }
                    _ => None,
                });
            match raw {
                Some(w) if b == (w < 0 || w == 1 || w >= 700) => w,
                _ => {
                    if b {
                        -1
                    } else {
                        0
                    }
                }
            }
        }
        Value::Integer(i) => {
            #[allow(clippy::cast_possible_truncation)]
            {
                i.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
            }
        }
        Value::Number(f) if f.is_finite() => {
            #[allow(clippy::cast_possible_truncation)]
            {
                f.round().clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
            }
        }
        _ => 0,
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
    st.set_bold(read_bold_from_lua_table(tbl));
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
    if let Ok(v) = tbl
        .get::<i32>("borderstyle")
        .or_else(|_| tbl.get::<i32>("border_style"))
    {
        st.set_border_style(v);
    }
    if let Ok(v) = tbl
        .get::<i32>("align")
        .or_else(|_| tbl.get::<i32>("alignment"))
    {
        st.set_alignment(v);
    }
    if let Ok(v) = tbl.get::<i32>("encoding") {
        st.set_encoding(v);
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
    register_karaskel_pos(&tbl, lua)?;
    let preproc_line_text: Function = tbl.raw_get("preproc_line_text")?;
    let preproc_line_size: Function = tbl.raw_get("preproc_line_size")?;
    let preproc_line_pos: Function = tbl.raw_get("preproc_line_pos")?;
    tbl.raw_set(
        "preproc_line",
        lua.create_function(move |_, args: Variadic<Value>| {
            let (meta_v, styles_v, line_v) = extract_karaskel_args(args);
            let mv = MultiValue::from_iter([meta_v, styles_v, line_v]);
            let _ = preproc_line_text.call::<Value>(mv.clone())?;
            let _ = preproc_line_size.call::<Value>(mv.clone())?;
            let out: Value = preproc_line_pos.call(mv)?;
            Ok(out)
        })?,
    )?;
    Ok(tbl)
}

fn extract_karaskel_args(args: Variadic<Value>) -> (Value, Value, Value) {
    let mut vals: Vec<Value> = args.into_iter().collect();
    match vals.len() {
        0 => (Value::Nil, Value::Nil, Value::Nil),
        1 => (Value::Nil, Value::Nil, vals.swap_remove(0)),
        2 => {
            let line = vals.swap_remove(1);
            let first = vals.swap_remove(0);
            let is_meta = matches!(&first, Value::Table(t) if t.raw_get::<Value>("res_x").is_ok_and(|v| !v.is_nil()) || t.raw_get::<Value>("res_y").is_ok_and(|v| !v.is_nil()));
            if is_meta {
                (first, Value::Nil, line)
            } else {
                (Value::Nil, first, line)
            }
        }
        3 => (vals[0].clone(), vals[1].clone(), vals[2].clone()),
        _ => (vals[1].clone(), vals[2].clone(), vals[3].clone()),
    }
}

fn parse_positive_res_f64(s: &str) -> Option<f64> {
    s.trim()
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v > 0.0)
}

fn ends_with_ascii_ci(s: &str, suffix: &str) -> bool {
    s.len() >= suffix.len()
        && s.as_bytes()[s.len() - suffix.len()..].eq_ignore_ascii_case(suffix.as_bytes())
}

fn has_style_ascii_ci(styles: &Table, count: usize, target: &str) -> bool {
    if matches!(styles.raw_get::<Value>(target), Ok(Value::Table(_))) {
        return true;
    }
    for i in 1..=count {
        if let Ok(Value::Table(st)) = styles.raw_get::<Value>(i)
            && let Ok(name) = st.raw_get::<String>("name")
            && name.eq_ignore_ascii_case(target)
        {
            return true;
        }
    }
    false
}

fn synthesize_missing_furi_styles(
    lua: &Lua,
    styles: &Table,
    base_count: usize,
) -> mlua::Result<usize> {
    let mut count = base_count;
    for i in 1..=base_count {
        let Ok(Value::Table(base_t)) = styles.raw_get::<Value>(i) else {
            continue;
        };
        let base_name = base_t.get::<String>("name").unwrap_or_default();
        if base_name.is_empty() || ends_with_ascii_ci(&base_name, "-furigana") {
            continue;
        }
        let furi_name = format!("{base_name}-furigana");
        if has_style_ascii_ci(styles, count, &furi_name) {
            continue;
        }
        let furi_t = lua.create_table_with_capacity(0, 27)?;
        for pair in base_t.pairs::<Value, Value>() {
            let (k, v) = pair?;
            furi_t.raw_set(k, v)?;
        }
        furi_t.raw_set("name", furi_name.as_str())?;
        if let Some(fs) = read_opt_finite_f64(&base_t, "fontsize")? {
            furi_t.raw_set("fontsize", fs * 0.5)?;
        }
        if let Some(ol) = read_opt_finite_f64(&base_t, "outline")? {
            furi_t.raw_set("outline", ol * 0.5)?;
        }
        if let Some(sh) = read_opt_finite_f64(&base_t, "shadow")? {
            furi_t.raw_set("shadow", sh * 0.5)?;
        }
        count += 1;
        styles.raw_set(count, furi_t.clone())?;
        styles.raw_set(furi_name, furi_t)?;
    }
    Ok(count)
}

fn collect_head_from_indexed_rows<F>(
    meta: &Table,
    styles: &Table,
    total: usize,
    mut fetch_row: F,
) -> mlua::Result<(Option<f64>, Option<f64>, usize)>
where
    F: FnMut(usize) -> mlua::Result<Value>,
{
    let mut parsed_x: Option<f64> = None;
    let mut parsed_y: Option<f64> = None;
    let mut style_idx = 0usize;
    for i in 1..=total {
        let Value::Table(rt) = fetch_row(i)? else {
            continue;
        };
        let Ok(class_s) = rt.get::<String>("class") else {
            continue;
        };
        if class_s == "info" {
            let key = rt.get::<String>("key").unwrap_or_default();
            let val = rt.get::<String>("value").unwrap_or_default();
            if key.eq_ignore_ascii_case("PlayResX") {
                if let Some(x) = parse_positive_res_f64(&val) {
                    parsed_x = Some(x);
                }
            } else if key.eq_ignore_ascii_case("PlayResY")
                && let Some(y) = parse_positive_res_f64(&val)
            {
                parsed_y = Some(y);
            }
            if !key.is_empty() {
                meta.raw_set(key.to_ascii_lowercase(), val)?;
            }
        } else if class_s == "style" {
            style_idx += 1;
            let name = rt.get::<String>("name").unwrap_or_default();
            styles.raw_set(style_idx, rt.clone())?;
            if !name.is_empty() {
                styles.raw_set(name, rt)?;
            }
        }
    }
    Ok((parsed_x, parsed_y, style_idx))
}

fn register_karaskel_head(tbl: &Table, lua: &Lua) -> mlua::Result<()> {
    tbl.raw_set(
        "collect_head",
        lua.create_function(|lua, (subs, gen_furi): (Value, Option<bool>)| {
            let meta = lua.create_table()?;
            let styles = lua.create_table()?;
            let mut parsed_x: Option<f64> = None;
            let mut parsed_y: Option<f64> = None;
            let mut style_count = 0usize;

            match subs {
                Value::UserData(ud) => {
                    if let Ok(handle) = ud.borrow::<SubsHandle>() {
                        let st = handle.state().borrow();
                        for row in st.info_rows() {
                            if row.key.eq_ignore_ascii_case("PlayResX") {
                                if let Some(x) = parse_positive_res_f64(&row.value) {
                                    parsed_x = Some(x);
                                }
                            } else if row.key.eq_ignore_ascii_case("PlayResY")
                                && let Some(y) = parse_positive_res_f64(&row.value)
                            {
                                parsed_y = Some(y);
                            }
                            if !row.key.is_empty() {
                                meta.raw_set(row.key.to_ascii_lowercase(), row.value.as_str())?;
                            }
                        }
                        let style_rows = st.style_rows();
                        for (idx, srow) in style_rows.iter().enumerate() {
                            let st_val = style_to_lua(lua, &srow.style)?;
                            styles.raw_set(idx + 1, st_val.clone())?;
                            styles.raw_set(srow.style.name(), st_val)?;
                        }
                        style_count = style_rows.len();
                    } else {
                        let total =
                            usize::try_from(ud.get::<i64>("n").unwrap_or(0).clamp(0, 100_000))
                                .unwrap_or(0);
                        (parsed_x, parsed_y, style_count) =
                            collect_head_from_indexed_rows(&meta, &styles, total, |i| ud.get(i))?;
                    }
                }
                Value::Table(tbl) => {
                    let total = tbl.raw_len().min(100_000);
                    (parsed_x, parsed_y, style_count) =
                        collect_head_from_indexed_rows(&meta, &styles, total, |i| tbl.raw_get(i))?;
                }
                _ => {}
            }

            if gen_furi.unwrap_or(false) && style_count > 0 {
                style_count = synthesize_missing_furi_styles(lua, &styles, style_count)?;
            }
            styles.raw_set("n", style_count)?;

            let (res_x, res_y) = resolve_play_res(parsed_x, parsed_y);
            meta.raw_set("res_x", res_x)?;
            meta.raw_set("res_y", res_y)?;
            meta.raw_set("video_x_offset", 0i64)?;
            meta.raw_set("video_x_correct_factor", 1.0_f64)?;
            Ok((meta, styles))
        })?,
    )
}

fn find_style_in_map(st_map: &Table, target: &str) -> Option<Table> {
    if let Ok(Value::Table(t)) = st_map.get::<Value>(target) {
        return Some(t);
    }
    let count = st_map
        .raw_get::<i64>("n")
        .ok()
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or_else(|| st_map.raw_len())
        .min(10_000);
    for i in 1..=count {
        if let Ok(Value::Table(t)) = st_map.raw_get::<Value>(i)
            && let Ok(name) = t.raw_get::<String>("name")
            && name.eq_ignore_ascii_case(target)
        {
            return Some(t);
        }
    }
    None
}

fn resolve_line_styles(styles_v: &Value, line: &Table) -> (Option<Table>, Option<Table>) {
    let style_name = line
        .get::<String>("style")
        .unwrap_or_else(|_| "Default".to_owned());
    let styleref_tbl = match line.get::<Value>("styleref") {
        Ok(Value::Table(t)) => Some(t),
        _ => match styles_v {
            Value::Table(st_map) => find_style_in_map(st_map, &style_name).or_else(|| {
                st_map.get::<Value>(1).ok().and_then(|v| match v {
                    Value::Table(t) => Some(t),
                    _ => None,
                })
            }),
            _ => None,
        },
    };
    let base_name = styleref_tbl
        .as_ref()
        .and_then(|t| t.raw_get::<String>("name").ok())
        .filter(|s| !s.is_empty())
        .unwrap_or(style_name);
    let furi_tbl = if let Value::Table(st_map) = styles_v {
        let furi_name = format!("{base_name}-furigana");
        find_style_in_map(st_map, &furi_name)
    } else {
        None
    };
    (styleref_tbl, furi_tbl)
}

fn read_lua_i64(tbl: &Table, key: &str, default: i64) -> i64 {
    match tbl.get::<Value>(key) {
        Ok(Value::Integer(i)) => i,
        Ok(Value::Number(f)) if f.is_finite() => {
            #[allow(clippy::cast_possible_truncation)]
            {
                f.round() as i64
            }
        }
        _ => default,
    }
}

fn populate_karaskel_line_tables(
    lua: &Lua,
    line: &Table,
    kout: &KaraskelOutput,
    styleref_tbl: Option<&Table>,
    furi_style_tbl: Option<&Table>,
) -> mlua::Result<()> {
    let kline = &kout.lines[0];
    let line_stripped = kout.line_text(kline);
    line.raw_set("text_stripped", line_stripped)?;
    line.raw_set("text_spacestripped", line_stripped.trim())?;

    let syls = kout.line_syllables(kline);
    let kara_tbl = lua.create_table_with_capacity(syls.len(), 2)?;
    let furi_tbl = lua.create_table()?;
    let mut furi_idx = 0usize;

    for syl in syls {
        let st_tbl = lua.create_table_with_capacity(0, 18)?;
        let syl_text = kout.syllable_text(syl);
        st_tbl.raw_set("i", syl.i)?;
        st_tbl.raw_set("start_time", syl.start_time)?;
        st_tbl.raw_set("end_time", syl.end_time)?;
        st_tbl.raw_set("duration", syl.duration)?;
        st_tbl.raw_set("mid_time", syl.mid_time)?;
        st_tbl.raw_set("kdur", syl.kdur)?;
        st_tbl.raw_set("tag", syl.tag)?;
        st_tbl.raw_set("text", syl_text)?;
        st_tbl.raw_set("text_stripped", syl_text)?;
        st_tbl.raw_set("text_spacestripped", kout.syllable_text_spacestripped(syl))?;
        st_tbl.raw_set("prespace", kout.syllable_prespace(syl))?;
        st_tbl.raw_set("postspace", kout.syllable_postspace(syl))?;
        st_tbl.raw_set("inline_fx", kout.syllable_fx(syl))?;
        st_tbl.raw_set("isfuri", false)?;
        st_tbl.raw_set("line", line.clone())?;
        if let Some(st_t) = styleref_tbl {
            st_tbl.raw_set("style", st_t.clone())?;
        }

        let hls = kout.syllable_highlights(syl);
        let hl_tbl = lua.create_table_with_capacity(hls.len(), 1)?;
        for (hi, hl) in hls.iter().enumerate() {
            let item = lua.create_table_with_capacity(0, 3)?;
            item.raw_set("start_time", hl.start_time)?;
            item.raw_set("end_time", hl.end_time)?;
            item.raw_set("duration", hl.duration)?;
            hl_tbl.raw_set(hi + 1, item)?;
        }
        hl_tbl.raw_set("n", hls.len())?;
        st_tbl.raw_set("highlights", hl_tbl)?;

        for f in kout.syllable_furigana(syl) {
            furi_idx += 1;
            let ftbl = lua.create_table_with_capacity(0, 17)?;
            let ft = kout.furigana_text(f);
            ftbl.raw_set("i", syl.i)?;
            ftbl.raw_set("start_time", f.start_time)?;
            ftbl.raw_set("end_time", f.end_time)?;
            ftbl.raw_set("duration", f.duration)?;
            ftbl.raw_set("mid_time", f.start_time.saturating_add(f.duration / 2))?;
            ftbl.raw_set("kdur", f.duration / 10)?;
            ftbl.raw_set("text", ft)?;
            ftbl.raw_set("text_stripped", ft)?;
            ftbl.raw_set("text_spacestripped", ft.trim())?;
            ftbl.raw_set("prespace", "")?;
            ftbl.raw_set("postspace", "")?;
            ftbl.raw_set("isfuri", true)?;
            ftbl.raw_set("syl", st_tbl.clone())?;
            ftbl.raw_set("line", line.clone())?;
            let falign = match f.align {
                karaskel::FuriganaAlign::Default => "default",
                karaskel::FuriganaAlign::ForceCenter => "center",
                karaskel::FuriganaAlign::Left => "left",
                karaskel::FuriganaAlign::Right => "right",
            };
            ftbl.raw_set("align", falign)?;
            if let Some(fst_t) = furi_style_tbl {
                ftbl.raw_set("style", fst_t.clone())?;
            }
            furi_tbl.raw_set(furi_idx, ftbl)?;
        }

        kara_tbl.raw_set(syl.i, st_tbl)?;
    }

    kara_tbl.raw_set("n", kout.line_kara_count(kline))?;
    furi_tbl.raw_set("n", furi_idx)?;
    line.raw_set("kara", kara_tbl)?;
    line.raw_set("furi", furi_tbl)?;
    Ok(())
}

fn register_karaskel_text(tbl: &Table, lua: &Lua) -> mlua::Result<()> {
    let scratch = Rc::new(RefCell::new(KaraskelOutput::default()));
    tbl.raw_set(
        "preproc_line_text",
        lua.create_function(move |lua, args: Variadic<Value>| {
            let (_meta_v, styles_v, line_v) = extract_karaskel_args(args);
            let Value::Table(line) = line_v else {
                return Ok(Value::Nil);
            };
            let (styleref_tbl, furi_style_tbl) = resolve_line_styles(&styles_v, &line);
            if let Some(ref st_t) = styleref_tbl {
                line.raw_set("styleref", st_t.clone())?;
            }

            let raw_text = line.get::<String>("text").unwrap_or_default();
            let start = read_lua_i64(&line, "start_time", 0);
            let end = read_lua_i64(&line, "end_time", 0);
            line.raw_set("duration", end.saturating_sub(start).max(0))?;
            line.raw_set("mid_time", start.midpoint(end))?;

            let has_furi = furi_style_tbl.is_some();
            let mut kout = scratch.borrow_mut();
            kout.parse_line_text(&raw_text, has_furi, has_furi);
            populate_karaskel_line_tables(
                lua,
                &line,
                &kout,
                styleref_tbl.as_ref(),
                furi_style_tbl.as_ref(),
            )?;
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
            let (_meta_v, styles_v, line_v) = extract_karaskel_args(args);
            let Value::Table(line) = line_v else {
                return Ok(Value::Nil);
            };
            compute_karaskel_line_size(&styles_v, &line, &rt_text)
        })?,
    )
}

fn register_karaskel_pos(tbl: &Table, lua: &Lua) -> mlua::Result<()> {
    tbl.raw_set(
        "preproc_line_pos",
        lua.create_function(|_, args: Variadic<Value>| {
            let (meta_v, styles_v, line_v) = extract_karaskel_args(args);
            let Value::Table(line) = line_v else {
                return Ok(Value::Nil);
            };
            compute_karaskel_line_pos(&meta_v, &styles_v, &line)
        })?,
    )
}

fn effective_line_margin(
    line: &Table,
    line_key: &str,
    styleref_tbl: Option<&Table>,
    style_key: &str,
    style_fallback: i32,
) -> f64 {
    let v = read_opt_finite_f64(line, line_key)
        .ok()
        .flatten()
        .unwrap_or(0.0);
    if v > 0.0 {
        return v;
    }
    styleref_tbl
        .and_then(|st| read_opt_finite_f64(st, style_key).ok().flatten())
        .unwrap_or_else(|| f64::from(style_fallback))
}

fn compute_karaskel_line_size(
    styles_v: &Value,
    line: &Table,
    rt_text: &Rc<RefCell<RuntimeState>>,
) -> mlua::Result<Value> {
    let (styleref_tbl, furi_style_tbl) = resolve_line_styles(styles_v, line);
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
    line.raw_set("ext_lead", metric.ext_lead)?;
    line.raw_set("ascent", metric.height - metric.descent)?;

    let ml = effective_line_margin(
        line,
        "margin_l",
        styleref_tbl.as_ref(),
        "margin_l",
        style.margin_l(),
    );
    let mr = effective_line_margin(
        line,
        "margin_r",
        styleref_tbl.as_ref(),
        "margin_r",
        style.margin_r(),
    );
    let mv = effective_line_margin(
        line,
        "margin_v",
        styleref_tbl.as_ref(),
        "margin_v",
        style.margin_v(),
    );
    let eff_top = effective_vertical_edge_margin(line, "margin_t", styleref_tbl.as_ref(), mv)?;
    let eff_bottom = effective_vertical_edge_margin(line, "margin_b", styleref_tbl.as_ref(), mv)?;
    line.raw_set("eff_margin_l", ml)?;
    line.raw_set("eff_margin_r", mr)?;
    line.raw_set("eff_margin_t", eff_top)?;
    line.raw_set("eff_margin_b", eff_bottom)?;
    line.raw_set("eff_margin_v", mv)?;

    if let Ok(Value::Table(kara_tbl)) = line.raw_get::<Value>("kara") {
        size_line_syllables(&kara_tbl, &style, &metric, rt_text)?;
    }

    if let Ok(Value::Table(furi_tbl)) = line.raw_get::<Value>("furi") {
        size_line_furigana(&furi_tbl, &style, furi_style_tbl.as_ref(), rt_text)?;
    }

    Ok(Value::Table(line.clone()))
}

fn effective_vertical_edge_margin(
    line: &Table,
    edge_key: &str,
    styleref_tbl: Option<&Table>,
    mv: f64,
) -> mlua::Result<f64> {
    let raw = read_opt_finite_f64(line, edge_key)?.unwrap_or(0.0);
    if raw > 0.0 {
        return Ok(raw);
    }
    if mv > 0.0 && read_opt_finite_f64(line, "margin_v")?.unwrap_or(0.0) > 0.0 {
        return Ok(mv);
    }
    Ok(styleref_tbl
        .and_then(|st| read_opt_finite_f64(st, edge_key).ok().flatten())
        .unwrap_or(mv))
}

fn size_line_syllables(
    kara_tbl: &Table,
    style: &AssStyle,
    line_metric: &TextMetric,
    rt_text: &Rc<RefCell<RuntimeState>>,
) -> mlua::Result<()> {
    let kara_n = kara_tbl
        .raw_get::<i64>("n")
        .ok()
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or_else(|| kara_tbl.raw_len())
        .min(100_000);
    let rt = rt_text.borrow();
    let mut cursor_x = 0.0_f64;
    for idx in 0..=kara_n {
        let Ok(Value::Table(syl)) = kara_tbl.raw_get::<Value>(idx) else {
            continue;
        };
        let pre = syl.raw_get::<String>("prespace").unwrap_or_default();
        let post = syl.raw_get::<String>("postspace").unwrap_or_default();
        let core = syl
            .raw_get::<String>("text_spacestripped")
            .or_else(|_| syl.raw_get::<String>("text_stripped"))
            .or_else(|_| syl.raw_get::<String>("text"))
            .unwrap_or_default();
        if idx == 0 && pre.is_empty() && core.is_empty() && post.is_empty() {
            syl.raw_set("width", 0.0_f64)?;
            syl.raw_set("height", line_metric.height)?;
            syl.raw_set("prewidth", 0.0_f64)?;
            syl.raw_set("postwidth", 0.0_f64)?;
            syl.raw_set("left", 0.0_f64)?;
            syl.raw_set("center", 0.0_f64)?;
            syl.raw_set("right", 0.0_f64)?;
            continue;
        }
        let pre_w = if pre.is_empty() {
            0.0
        } else {
            rt.text_extents.extents(style, &pre).width
        };
        let sm = if core.is_empty() {
            TextMetric {
                width: 0.0,
                height: line_metric.height,
                descent: line_metric.descent,
                ext_lead: line_metric.ext_lead,
            }
        } else {
            rt.text_extents.extents(style, &core)
        };
        let post_w = if post.is_empty() {
            0.0
        } else {
            rt.text_extents.extents(style, &post).width
        };
        let syl_left = cursor_x + pre_w;
        let syl_center = syl_left + sm.width * 0.5;
        let syl_right = syl_left + sm.width;
        syl.raw_set("width", sm.width)?;
        syl.raw_set("height", sm.height)?;
        syl.raw_set("prewidth", pre_w)?;
        syl.raw_set("postwidth", post_w)?;
        syl.raw_set("left", syl_left)?;
        syl.raw_set("center", syl_center)?;
        syl.raw_set("right", syl_right)?;
        cursor_x += pre_w + sm.width + post_w;
    }
    Ok(())
}

fn size_line_furigana(
    furi_tbl: &Table,
    base_style: &AssStyle,
    default_furi_style_tbl: Option<&Table>,
    rt_text: &Rc<RefCell<RuntimeState>>,
) -> mlua::Result<()> {
    let furi_n = furi_tbl
        .raw_get::<i64>("n")
        .ok()
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or_else(|| furi_tbl.raw_len())
        .min(100_000);
    if furi_n == 0 {
        return Ok(());
    }
    let default_furi_style = match default_furi_style_tbl {
        Some(t) => Some(style_table_to_ass_style(t)?),
        None => None,
    };

    let mut entries: Vec<(Table, usize, f64, f64, String)> = Vec::with_capacity(furi_n.min(256));
    {
        let rt = rt_text.borrow();
        for idx in 1..=furi_n {
            let Ok(Value::Table(ft)) = furi_tbl.raw_get::<Value>(idx) else {
                continue;
            };
            let ftext = ft
                .raw_get::<String>("text_stripped")
                .or_else(|_| ft.raw_get::<String>("text"))
                .unwrap_or_default();
            let entry_style = match ft.raw_get::<Value>("style") {
                Ok(Value::Table(st)) => Some(style_table_to_ass_style(&st)?),
                _ => default_furi_style.clone(),
            };
            let (fw, fh) = if let Some(ref fst) = entry_style {
                let fm = rt.text_extents.extents(fst, &ftext);
                (fm.width, fm.height)
            } else {
                let fm = rt.text_extents.extents(base_style, &ftext);
                (fm.width * 0.5, fm.height * 0.5)
            };
            ft.raw_set("width", fw)?;
            ft.raw_set("height", fh)?;
            let parent_i = ft
                .raw_get::<i64>("i")
                .ok()
                .and_then(|v| usize::try_from(v).ok())
                .unwrap_or(0);
            let align = ft.raw_get::<String>("align").unwrap_or_default();
            entries.push((ft, parent_i, fw, fh, align));
        }
    }

    let mut start = 0usize;
    while start < entries.len() {
        let parent_i = entries[start].1;
        let mut end = start + 1;
        while end < entries.len() && entries[end].1 == parent_i {
            end += 1;
        }
        let (syl_left, syl_center, syl_right) = match entries[start].0.raw_get::<Value>("syl") {
            Ok(Value::Table(syl_t)) => (
                read_opt_finite_f64(&syl_t, "left")?.unwrap_or(0.0),
                read_opt_finite_f64(&syl_t, "center")?.unwrap_or(0.0),
                read_opt_finite_f64(&syl_t, "right")?.unwrap_or(0.0),
            ),
            _ => (0.0, 0.0, 0.0),
        };
        let group = &entries[start..end];
        let mut default_total_w = 0.0_f64;
        let mut default_count = 0usize;
        if group.len() > 1 {
            for (_, _, fw, _, align) in group {
                if align != "left" && align != "right" && align != "center" {
                    default_total_w += *fw;
                    default_count += 1;
                }
            }
        }
        let mut default_cursor = syl_center - default_total_w * 0.5;
        for (ft, _, fw, _, align) in group {
            let (fl, fc, fr) = match align.as_str() {
                "left" => (syl_left, syl_left + fw * 0.5, syl_left + fw),
                "right" => (syl_right - fw, syl_right - fw * 0.5, syl_right),
                "center" => (syl_center - fw * 0.5, syl_center, syl_center + fw * 0.5),
                _ if default_count > 1 => {
                    let l = default_cursor;
                    default_cursor += fw;
                    (l, l + fw * 0.5, l + fw)
                }
                _ => (syl_center - fw * 0.5, syl_center, syl_center + fw * 0.5),
            };
            ft.raw_set("left", fl)?;
            ft.raw_set("center", fc)?;
            ft.raw_set("right", fr)?;
        }
        start = end;
    }
    Ok(())
}

fn parse_inline_alignment_override(text: &str) -> Option<i32> {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    let mut found: Option<i32> = None;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            let (next_i, _) = scan_override_block(text, i + 1, |item| {
                if found.is_some() {
                    return;
                }
                if let RawOverrideItem::Tag { name, raw_args } = item {
                    let trimmed = raw_args.trim();
                    if name == "an" {
                        if let Ok(v) = trimmed.parse::<i32>()
                            && (1..=9).contains(&v)
                        {
                            found = Some(v);
                        }
                    } else if name == "a"
                        && let Ok(ssa) = trimmed.parse::<i32>()
                    {
                        found = match ssa {
                            1..=3 => Some(ssa),
                            5..=7 => Some(ssa + 2),
                            9..=11 => Some(ssa - 5),
                            _ => None,
                        };
                    }
                }
            });
            if found.is_some() {
                return found;
            }
            i = next_i;
        } else {
            i += 1;
        }
    }
    found
}

fn compute_karaskel_line_pos(
    meta_v: &Value,
    styles_v: &Value,
    line: &Table,
) -> mlua::Result<Value> {
    let (parsed_x, parsed_y) = if let Value::Table(mt) = meta_v {
        (
            read_opt_finite_f64(mt, "res_x")?.filter(|v| *v > 0.0),
            read_opt_finite_f64(mt, "res_y")?.filter(|v| *v > 0.0),
        )
    } else {
        (None, None)
    };
    let (res_x, res_y) = resolve_play_res(parsed_x, parsed_y);

    let (styleref_tbl, _) = resolve_line_styles(styles_v, line);
    if let Some(ref st_t) = styleref_tbl
        && line.raw_get::<Value>("styleref").is_ok_and(|v| v.is_nil())
    {
        line.raw_set("styleref", st_t.clone())?;
    }
    let style_align = styleref_tbl
        .as_ref()
        .and_then(|st| {
            st.get::<i32>("align")
                .or_else(|_| st.get::<i32>("alignment"))
                .ok()
        })
        .filter(|&a| (1..=9).contains(&a))
        .unwrap_or(2);
    let raw_text = line.get::<String>("text").unwrap_or_default();
    let effective_align = parse_inline_alignment_override(&raw_text).unwrap_or(style_align);

    let fallback_margin = |field: &str, style_field: &str| -> f64 {
        read_opt_finite_f64(line, field)
            .ok()
            .flatten()
            .filter(|v| *v > 0.0)
            .or_else(|| {
                styleref_tbl
                    .as_ref()
                    .and_then(|st| read_opt_finite_f64(st, style_field).ok().flatten())
            })
            .unwrap_or(0.0)
    };
    let ml = read_opt_finite_f64(line, "eff_margin_l")?
        .unwrap_or_else(|| fallback_margin("margin_l", "margin_l"));
    let mr = read_opt_finite_f64(line, "eff_margin_r")?
        .unwrap_or_else(|| fallback_margin("margin_r", "margin_r"));
    let mv = read_opt_finite_f64(line, "eff_margin_v")?
        .unwrap_or_else(|| fallback_margin("margin_v", "margin_v"));
    let mt = read_opt_finite_f64(line, "eff_margin_t")?.unwrap_or_else(|| {
        read_opt_finite_f64(line, "margin_t")
            .ok()
            .flatten()
            .filter(|v| *v > 0.0)
            .unwrap_or(mv)
    });
    let mb = read_opt_finite_f64(line, "eff_margin_b")?.unwrap_or_else(|| {
        read_opt_finite_f64(line, "margin_b")
            .ok()
            .flatten()
            .filter(|v| *v > 0.0)
            .unwrap_or(mv)
    });

    let width = read_opt_finite_f64(line, "width")?.unwrap_or(0.0);
    let height = read_opt_finite_f64(line, "height")?.unwrap_or(0.0);

    let layout = compute_line_pos(res_x, res_y, effective_align, ml, mr, mt, mb, width, height);
    line.raw_set("halign", layout.halign)?;
    line.raw_set("valign", layout.valign)?;
    line.raw_set("left", layout.left)?;
    line.raw_set("center", layout.center)?;
    line.raw_set("right", layout.right)?;
    line.raw_set("top", layout.top)?;
    line.raw_set("middle", layout.middle)?;
    line.raw_set("bottom", layout.bottom)?;
    line.raw_set("x", layout.x)?;
    line.raw_set("y", layout.y)?;
    let vmargin = match layout.valign {
        "top" => mt,
        "bottom" => mb,
        _ => mv,
    };
    line.raw_set("vmargin", vmargin)?;

    if let Ok(Value::Table(furi_tbl)) = line.raw_get::<Value>("furi") {
        let furi_n = furi_tbl
            .raw_get::<i64>("n")
            .ok()
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or_else(|| furi_tbl.raw_len())
            .min(100_000);
        for idx in 1..=furi_n {
            if let Ok(Value::Table(ft)) = furi_tbl.raw_get::<Value>(idx) {
                let fh = read_opt_finite_f64(&ft, "height")?.unwrap_or(0.0);
                ft.raw_set("bottom", layout.top)?;
                ft.raw_set("middle", layout.top - fh * 0.5)?;
                ft.raw_set("top", layout.top - fh)?;
            }
        }
    }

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

fn check_table_budget_tick(rt: &Rc<RefCell<RuntimeState>>, ops: u64) -> mlua::Result<()> {
    if let Ok(mut st) = rt.try_borrow_mut() {
        if st.is_cancelled() {
            st.aborted = true;
            return Err(mlua::Error::external(CancelledSentinel));
        }
        if st.aborted {
            return Err(st.abort_lua_error());
        }
        if ops.trailing_zeros() >= 10 {
            st.instructions_executed = st.instructions_executed.saturating_add(1_024);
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
        str_tbl.raw_set("dump", Value::Nil)?;
        install_safe_string_patterns(lua, &str_tbl, runtime)?;
    }

    lua.load("local mt = getmetatable(\"\"); if type(mt) == \"table\" then if type(mt.__index) == \"table\" then mt.__index.dump = nil end; mt.__metatable = false end")
        .set_name("=sandbox_lock_string_mt")
        .set_mode(ChunkMode::Text)
        .exec()?;

    if let Ok(tbl_tbl) = globals.raw_get::<Table>("table") {
        if let Ok(Value::Function(orig_insert)) = tbl_tbl.raw_get::<Value>("insert") {
            let ins_rt = Rc::clone(runtime);
            tbl_tbl.raw_set(
                "insert",
                lua.create_function(move |lua, args: Variadic<Value>| {
                    check_re_runtime(&ins_rt)?;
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

        if let Ok(Value::Function(orig_remove)) = tbl_tbl.raw_get::<Value>("remove") {
            let rem_rt = Rc::clone(runtime);
            tbl_tbl.raw_set(
                "remove",
                lua.create_function(move |lua, args: Variadic<Value>| {
                    check_re_runtime(&rem_rt)?;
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
                })?,
            )?;
        }

        if let Ok(Value::Function(orig_concat)) = tbl_tbl.raw_get::<Value>("concat") {
            let cat_rt = Rc::clone(runtime);
            tbl_tbl.raw_set(
                "concat",
                lua.create_function(move |lua, args: Variadic<Value>| {
                    check_re_runtime(&cat_rt)?;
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
                                        "bad argument #3 to 'concat' (number expected)".to_owned(),
                                    ));
                                };
                                if !f.is_finite() {
                                    return Err(mlua::Error::RuntimeError(
                                        "table.concat start index must be finite".to_owned(),
                                    ));
                                }
                                #[allow(clippy::cast_possible_truncation)]
                                {
                                    f.trunc().clamp(i64::MIN as f64, i64::MAX as f64) as i64
                                }
                            }
                        };
                        let j_end: i64 = match vals.get(3) {
                            None | Some(Value::Nil) => i64::try_from(raw_len).unwrap_or(i64::MAX),
                            Some(v) => {
                                let Some(f) = lua.coerce_number(v.clone())? else {
                                    return Err(mlua::Error::RuntimeError(
                                        "bad argument #4 to 'concat' (number expected)".to_owned(),
                                    ));
                                };
                                if !f.is_finite() {
                                    return Err(mlua::Error::RuntimeError(
                                        "table.concat end index must be finite".to_owned(),
                                    ));
                                }
                                #[allow(clippy::cast_possible_truncation)]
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
                })?,
            )?;
        }

        if let Ok(Value::Function(orig_sort)) = tbl_tbl.raw_get::<Value>("sort") {
            let sort_rt = Rc::clone(runtime);
            tbl_tbl.raw_set(
                "sort",
                lua.create_function(move |lua, args: Variadic<Value>| {
                    check_re_runtime(&sort_rt)?;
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
                                check_table_budget_tick(&cmp_rt, cmp_ops)?;
                                comp.call::<Value>((a, b))
                            })?;
                        vals[1] = Value::Function(wrapped_comp);
                    }
                    orig_sort.call::<MultiValue>(MultiValue::from_vec(vals))
                })?,
            )?;
        }

        if let Ok(Value::Function(orig_foreach)) = tbl_tbl.raw_get::<Value>("foreach") {
            let fe_rt = Rc::clone(runtime);
            tbl_tbl.raw_set(
                "foreach",
                lua.create_function(move |lua, args: Variadic<Value>| {
                    check_re_runtime(&fe_rt)?;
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
                        let cb_rt = Rc::clone(&fe_rt);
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
                })?,
            )?;
        }

        if let Ok(Value::Function(orig_foreachi)) = tbl_tbl.raw_get::<Value>("foreachi") {
            let fe_rt = Rc::clone(runtime);
            tbl_tbl.raw_set(
                "foreachi",
                lua.create_function(move |lua, args: Variadic<Value>| {
                    check_re_runtime(&fe_rt)?;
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
                                check_table_budget_tick(&cb_rt, cb_ops)?;
                                cb.call::<MultiValue>(MultiValue::from_iter(cb_args))
                            })?;
                        vals[1] = Value::Function(wrapped_cb);
                    }
                    orig_foreachi.call::<MultiValue>(MultiValue::from_vec(vals))
                })?,
            )?;
        }

        if let Ok(Value::Function(orig_maxn)) = tbl_tbl.raw_get::<Value>("maxn") {
            let maxn_rt = Rc::clone(runtime);
            tbl_tbl.raw_set(
                "maxn",
                lua.create_function(move |_, args: Variadic<Value>| {
                    check_re_runtime(&maxn_rt)?;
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
                    check_re_runtime(&maxn_rt)?;
                    Ok(res)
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
    let re_tbl = build_re_table(lua, runtime)?;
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
            if include_rt.borrow().loaded_includes.contains(&path) {
                return Ok(Value::Boolean(true));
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
            include_rt.borrow_mut().loaded_includes.insert(path.clone());
            match lua
                .load(&src)
                .set_name(name)
                .set_mode(ChunkMode::Text)
                .call::<Value>(())
            {
                Ok(val) => Ok(val),
                Err(err) => {
                    include_rt.borrow_mut().loaded_includes.remove(&path);
                    Err(err)
                }
            }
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
