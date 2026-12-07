//! Step-budgeted pure-Rust implementation of Lua 5.1 pattern matching (`string.find`,
//! `string.match`, `string.gsub`, `string.gmatch`) to prevent 0-allocation C backtracking `DoS`
//! under `safe_sandbox`.

use std::cell::RefCell;
use std::rc::Rc;

use mlua::{Function, Lua, LuaString, MultiValue, Table, Value, Variadic};

use crate::stdlib::{CancelledSentinel, RuntimeState};

const LUA_MAXCAPTURES: usize = 32;
const MAX_MATCH_DEPTH: usize = 200;
const MAX_PATTERN_STEPS: usize = 2_000_000;
const MAX_GSUB_OUTPUT_BYTES: usize = 32 * 1024 * 1024;
const PATTERN_SPECIALS: &[u8] = b"^$*+?.([%-";

#[derive(Clone, Copy)]
enum CaptureState {
    Unfinished,
    Position,
    Finished(usize),
}

struct MatchState<'a> {
    src: &'a [u8],
    pat: &'a [u8],
    level: usize,
    captures: [(usize, CaptureState); LUA_MAXCAPTURES],
    steps_remaining: usize,
    rt: &'a Rc<RefCell<RuntimeState>>,
}

impl<'a> MatchState<'a> {
    fn new(src: &'a [u8], pat: &'a [u8], rt: &'a Rc<RefCell<RuntimeState>>) -> Self {
        Self {
            src,
            pat,
            level: 0,
            captures: [(0, CaptureState::Unfinished); LUA_MAXCAPTURES],
            steps_remaining: MAX_PATTERN_STEPS,
            rt,
        }
    }

    #[inline]
    fn charge_step(&mut self) -> mlua::Result<()> {
        if self.steps_remaining == 0 {
            return Err(mlua::Error::RuntimeError(
                "sandbox pattern match step budget exceeded".to_owned(),
            ));
        }
        self.steps_remaining -= 1;
        if self.steps_remaining.trailing_zeros() >= 10
            && let Ok(mut st) = self.rt.try_borrow_mut()
        {
            st.instructions_executed = st.instructions_executed.saturating_add(1_024);
            if st.is_cancelled() {
                st.aborted = true;
                return Err(mlua::Error::external(CancelledSentinel));
            }
            if st.aborted || st.instructions_executed > st.max_instructions {
                st.aborted = true;
                let msg = st.abort_reason.clone().unwrap_or_else(|| {
                    format!(
                        "sandbox instruction budget exceeded ({})",
                        st.max_instructions
                    )
                });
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
        Ok(())
    }

    fn check_capture(&self, l: u8) -> mlua::Result<usize> {
        let Some(idx_u8) = l.checked_sub(b'1') else {
            return Err(mlua::Error::RuntimeError(
                "invalid capture index".to_owned(),
            ));
        };
        let idx = usize::from(idx_u8);
        if idx >= self.level || matches!(self.captures[idx].1, CaptureState::Unfinished) {
            return Err(mlua::Error::RuntimeError(
                "invalid capture index".to_owned(),
            ));
        }
        Ok(idx)
    }

    fn capture_to_close(&self) -> mlua::Result<usize> {
        for idx in (0..self.level).rev() {
            if matches!(self.captures[idx].1, CaptureState::Unfinished) {
                return Ok(idx);
            }
        }
        Err(mlua::Error::RuntimeError(
            "invalid pattern capture".to_owned(),
        ))
    }

    fn match_balance(&mut self, mut s: usize, p: usize) -> mlua::Result<Option<usize>> {
        if p + 1 >= self.pat.len() {
            return Err(mlua::Error::RuntimeError("unbalanced pattern".to_owned()));
        }
        let b = self.pat[p];
        let e = self.pat[p + 1];
        if self.src.get(s) != Some(&b) {
            return Ok(None);
        }
        let mut cont = 1usize;
        s += 1;
        while s < self.src.len() {
            self.charge_step()?;
            let ch = self.src[s];
            if ch == e {
                cont -= 1;
                if cont == 0 {
                    return Ok(Some(s + 1));
                }
            } else if ch == b {
                cont += 1;
            }
            s += 1;
        }
        Ok(None)
    }

    fn match_capture(&self, s: usize, l: u8) -> mlua::Result<Option<usize>> {
        let idx = self.check_capture(l)?;
        let (init, state) = self.captures[idx];
        let CaptureState::Finished(len) = state else {
            return Ok(None);
        };
        if self.src.len().saturating_sub(s) >= len
            && self.src[init..init + len] == self.src[s..s + len]
        {
            Ok(Some(s + len))
        } else {
            Ok(None)
        }
    }

    fn start_capture(
        &mut self,
        s: usize,
        p: usize,
        is_pos: bool,
        depth: usize,
    ) -> mlua::Result<Option<usize>> {
        let level = self.level;
        if level >= LUA_MAXCAPTURES {
            return Err(mlua::Error::RuntimeError("too many captures".to_owned()));
        }
        self.captures[level] = (
            s,
            if is_pos {
                CaptureState::Position
            } else {
                CaptureState::Unfinished
            },
        );
        self.level = level + 1;
        let res = self.match_pat(s, p, depth + 1)?;
        if res.is_none() {
            self.level = level;
        }
        Ok(res)
    }

    fn end_capture(&mut self, s: usize, p: usize, depth: usize) -> mlua::Result<Option<usize>> {
        let l = self.capture_to_close()?;
        self.captures[l].1 = CaptureState::Finished(s - self.captures[l].0);
        let res = self.match_pat(s, p, depth + 1)?;
        if res.is_none() {
            self.captures[l].1 = CaptureState::Unfinished;
        }
        Ok(res)
    }

    fn max_expand(
        &mut self,
        s: usize,
        p: usize,
        ep: usize,
        depth: usize,
    ) -> mlua::Result<Option<usize>> {
        let mut count = 0usize;
        while s + count < self.src.len() && single_match(self.src[s + count], self.pat, p, ep) {
            if (count & 1023) == 1023 {
                self.charge_step()?;
            }
            count += 1;
        }
        loop {
            if let Some(res) = self.match_pat(s + count, ep + 1, depth + 1)? {
                return Ok(Some(res));
            }
            if count == 0 {
                return Ok(None);
            }
            count -= 1;
        }
    }

    fn min_expand(
        &mut self,
        mut s: usize,
        p: usize,
        ep: usize,
        depth: usize,
    ) -> mlua::Result<Option<usize>> {
        loop {
            if let Some(res) = self.match_pat(s, ep + 1, depth + 1)? {
                return Ok(Some(res));
            }
            if s < self.src.len() && single_match(self.src[s], self.pat, p, ep) {
                self.charge_step()?;
                s += 1;
            } else {
                return Ok(None);
            }
        }
    }

    fn match_pat(
        &mut self,
        mut s: usize,
        mut p: usize,
        depth: usize,
    ) -> mlua::Result<Option<usize>> {
        if depth > MAX_MATCH_DEPTH {
            return Err(mlua::Error::RuntimeError("pattern too complex".to_owned()));
        }
        loop {
            self.charge_step()?;
            if p >= self.pat.len() {
                return Ok(Some(s));
            }
            match self.pat[p] {
                b'(' => {
                    if self.pat.get(p + 1) == Some(&b')') {
                        return self.start_capture(s, p + 2, true, depth);
                    }
                    return self.start_capture(s, p + 1, false, depth);
                }
                b')' => return self.end_capture(s, p + 1, depth),
                b'%' => match self.pat.get(p + 1).copied() {
                    Some(b'b') => {
                        let Some(next_s) = self.match_balance(s, p + 2)? else {
                            return Ok(None);
                        };
                        s = next_s;
                        p += 4;
                    }
                    Some(b'f') => {
                        p += 2;
                        if self.pat.get(p) != Some(&b'[') {
                            return Err(mlua::Error::RuntimeError(
                                "missing '[' after '%f' in pattern".to_owned(),
                            ));
                        }
                        let ep = classend(self.pat, p)?;
                        let prev = if s == 0 { 0 } else { self.src[s - 1] };
                        let curr = self.src.get(s).copied().unwrap_or(0);
                        if match_bracket_class(prev, self.pat, p, ep - 1)
                            || !match_bracket_class(curr, self.pat, p, ep - 1)
                        {
                            return Ok(None);
                        }
                        p = ep;
                    }
                    Some(d) if d.is_ascii_digit() => {
                        let Some(next_s) = self.match_capture(s, d)? else {
                            return Ok(None);
                        };
                        s = next_s;
                        p += 2;
                    }
                    _ => match self.match_default_item(s, p, depth)? {
                        ItemStep::Done(res) => return Ok(res),
                        ItemStep::Continue { next_s, next_p } => {
                            s = next_s;
                            p = next_p;
                        }
                    },
                },
                b'$' if p + 1 == self.pat.len() => {
                    return Ok((s == self.src.len()).then_some(s));
                }
                _ => match self.match_default_item(s, p, depth)? {
                    ItemStep::Done(res) => return Ok(res),
                    ItemStep::Continue { next_s, next_p } => {
                        s = next_s;
                        p = next_p;
                    }
                },
            }
        }
    }

    fn match_default_item(&mut self, s: usize, p: usize, depth: usize) -> mlua::Result<ItemStep> {
        let ep = classend(self.pat, p)?;
        let m = s < self.src.len() && single_match(self.src[s], self.pat, p, ep);
        match self.pat.get(ep).copied() {
            Some(b'?') => {
                if m && let Some(res) = self.match_pat(s + 1, ep + 1, depth + 1)? {
                    return Ok(ItemStep::Done(Some(res)));
                }
                Ok(ItemStep::Continue {
                    next_s: s,
                    next_p: ep + 1,
                })
            }
            Some(b'*') => Ok(ItemStep::Done(self.max_expand(s, p, ep, depth)?)),
            Some(b'+') => Ok(ItemStep::Done(if m {
                self.max_expand(s + 1, p, ep, depth)?
            } else {
                None
            })),
            Some(b'-') => Ok(ItemStep::Done(self.min_expand(s, p, ep, depth)?)),
            _ => {
                if m {
                    Ok(ItemStep::Continue {
                        next_s: s + 1,
                        next_p: ep,
                    })
                } else {
                    Ok(ItemStep::Done(None))
                }
            }
        }
    }

    fn capture_value(&self, lua: &Lua, i: usize, s: usize, e: usize) -> mlua::Result<Value> {
        if i >= self.level {
            if i == 0 {
                return Ok(Value::String(lua.create_string(&self.src[s..e])?));
            }
            return Err(mlua::Error::RuntimeError(
                "invalid capture index".to_owned(),
            ));
        }
        let (init, state) = self.captures[i];
        match state {
            CaptureState::Unfinished => {
                Err(mlua::Error::RuntimeError("unfinished capture".to_owned()))
            }
            CaptureState::Position => {
                Ok(Value::Integer(i64::try_from(init + 1).unwrap_or(i64::MAX)))
            }
            CaptureState::Finished(len) => Ok(Value::String(
                lua.create_string(&self.src[init..init + len])?,
            )),
        }
    }

    fn push_captures(&self, lua: &Lua, s: usize, e: usize) -> mlua::Result<MultiValue> {
        let nlevels = if self.level == 0 { 1 } else { self.level };
        let mut mv = MultiValue::new();
        for i in 0..nlevels {
            mv.push_back(self.capture_value(lua, i, s, e)?);
        }
        Ok(mv)
    }
}

enum ItemStep {
    Done(Option<usize>),
    Continue { next_s: usize, next_p: usize },
}

fn classend(pat: &[u8], p: usize) -> mlua::Result<usize> {
    match pat[p] {
        b'%' => {
            if p + 1 >= pat.len() {
                return Err(mlua::Error::RuntimeError(
                    "malformed pattern (ends with '%')".to_owned(),
                ));
            }
            Ok(p + 2)
        }
        b'[' => {
            let mut cur = p + 1;
            if pat.get(cur) == Some(&b'^') {
                cur += 1;
            }
            loop {
                let Some(&ch) = pat.get(cur) else {
                    return Err(mlua::Error::RuntimeError(
                        "malformed pattern (missing ']')".to_owned(),
                    ));
                };
                cur += 1;
                if ch == b'%' && cur < pat.len() {
                    cur += 1;
                }
                if pat.get(cur) == Some(&b']') {
                    return Ok(cur + 1);
                }
            }
        }
        _ => Ok(p + 1),
    }
}

#[inline]
fn match_class(c: u8, cl: u8) -> bool {
    let res = match cl.to_ascii_lowercase() {
        b'a' => c.is_ascii_alphabetic(),
        b'c' => c.is_ascii_control(),
        b'd' => c.is_ascii_digit(),
        b'l' => c.is_ascii_lowercase(),
        b'p' => c.is_ascii_punctuation(),
        b's' => matches!(c, b' ' | b'\t' | b'\n' | b'\r' | 0x0B | 0x0C),
        b'u' => c.is_ascii_uppercase(),
        b'w' => c.is_ascii_alphanumeric(),
        b'x' => c.is_ascii_hexdigit(),
        b'z' => c == 0,
        _ => return cl == c,
    };
    if cl.is_ascii_lowercase() { res } else { !res }
}

fn match_bracket_class(c: u8, pat: &[u8], p: usize, ec: usize) -> bool {
    let mut sig = true;
    let mut cur = p + 1;
    if pat.get(cur) == Some(&b'^') {
        sig = false;
        cur += 1;
    }
    while cur < ec {
        if pat[cur] == b'%' {
            cur += 1;
            if cur < ec && match_class(c, pat[cur]) {
                return sig;
            }
        } else if cur + 2 < ec && pat[cur + 1] == b'-' {
            if pat[cur] <= c && c <= pat[cur + 2] {
                return sig;
            }
            cur += 2;
        } else if pat[cur] == c {
            return sig;
        }
        cur += 1;
    }
    !sig
}

#[inline]
fn single_match(c: u8, pat: &[u8], p: usize, ep: usize) -> bool {
    match pat[p] {
        b'.' => true,
        b'%' => match_class(c, pat[p + 1]),
        b'[' => match_bracket_class(c, pat, p, ep - 1),
        other => other == c,
    }
}

#[inline]
fn check_runtime_not_aborted(rt: &Rc<RefCell<RuntimeState>>) -> mlua::Result<()> {
    if let Ok(st) = rt.try_borrow() {
        if st.is_cancelled() {
            return Err(mlua::Error::external(CancelledSentinel));
        }
        if st.aborted {
            let msg = st.abort_reason.clone().unwrap_or_else(|| {
                format!(
                    "sandbox instruction budget exceeded ({})",
                    st.max_instructions
                )
            });
            return Err(mlua::Error::RuntimeError(msg));
        }
    }
    Ok(())
}

fn check_string_arg(
    lua: &Lua,
    val: Option<Value>,
    fn_name: &str,
    arg_idx: usize,
) -> mlua::Result<LuaString> {
    let v = val.unwrap_or(Value::Nil);
    let tname = v.type_name();
    lua.coerce_string(v)?.ok_or_else(|| {
        mlua::Error::RuntimeError(format!(
            "bad argument #{arg_idx} to '{fn_name}' (string expected, got {tname})"
        ))
    })
}

fn opt_int_arg(
    lua: &Lua,
    val: Option<Value>,
    default: i64,
    fn_name: &str,
    arg_idx: usize,
) -> mlua::Result<i64> {
    let Some(v) = val else {
        return Ok(default);
    };
    if matches!(v, Value::Nil) {
        return Ok(default);
    }
    match v {
        Value::Integer(i) => Ok(i),
        Value::Number(f) if f.is_finite() =>
        {
            #[allow(clippy::cast_possible_truncation)]
            Ok(f.trunc() as i64)
        }
        other => {
            let tname = other.type_name();
            if let Some(n) = lua.coerce_number(other)?
                && n.is_finite()
            {
                #[allow(clippy::cast_possible_truncation)]
                return Ok(n.trunc() as i64);
            }
            Err(mlua::Error::RuntimeError(format!(
                "bad argument #{arg_idx} to '{fn_name}' (number expected, got {tname})"
            )))
        }
    }
}

fn resolve_init_offset(init_1: i64, len: usize) -> usize {
    let len_i = i128::try_from(len).unwrap_or(i128::MAX);
    let pos = if init_1 < 0 {
        i128::from(init_1) + len_i + 1
    } else {
        i128::from(init_1)
    };
    let zero_based = (pos - 1).clamp(0, len_i);
    usize::try_from(zero_based).unwrap_or(len)
}

fn lua_is_truthy(val: Option<&Value>) -> bool {
    !matches!(val, None | Some(Value::Nil | Value::Boolean(false)))
}

fn find_plain_subslice(haystack: &[u8], needle: &[u8], start: usize) -> Option<usize> {
    if needle.is_empty() {
        return Some(start);
    }
    if needle.len() > haystack.len().saturating_sub(start) {
        return None;
    }
    let first = needle[0];
    let tail = &needle[1..];
    let mut pos = start;
    let limit = haystack.len() - needle.len();
    while pos <= limit {
        let rel = haystack[pos..=limit].iter().position(|&b| b == first)?;
        let cand = pos + rel;
        if &haystack[cand + 1..cand + needle.len()] == tail {
            return Some(cand);
        }
        pos = cand + 1;
    }
    None
}

fn str_find_aux(
    lua: &Lua,
    rt: &Rc<RefCell<RuntimeState>>,
    args: Variadic<Value>,
    is_find: bool,
) -> mlua::Result<MultiValue> {
    check_runtime_not_aborted(rt)?;
    let fn_name = if is_find { "find" } else { "match" };
    let vals: Vec<Value> = args.into_iter().collect();
    let s_lua = check_string_arg(lua, vals.first().cloned(), fn_name, 1)?;
    let p_lua = check_string_arg(lua, vals.get(1).cloned(), fn_name, 2)?;
    let src = s_lua.as_bytes();
    let pat = p_lua.as_bytes();
    let init_arg = opt_int_arg(lua, vals.get(2).cloned(), 1, fn_name, 3)?;
    let init = resolve_init_offset(init_arg, src.len());

    if is_find && (lua_is_truthy(vals.get(3)) || !pat.iter().any(|b| PATTERN_SPECIALS.contains(b)))
    {
        if let Some(found) = find_plain_subslice(&src, &pat, init) {
            let mut mv = MultiValue::new();
            mv.push_back(Value::Integer(i64::try_from(found + 1).unwrap_or(i64::MAX)));
            mv.push_back(Value::Integer(
                i64::try_from(found + pat.len()).unwrap_or(i64::MAX),
            ));
            return Ok(mv);
        }
        return Ok(MultiValue::from_vec(vec![Value::Nil]));
    }

    let (anchor, pat_slice) = if pat.first() == Some(&b'^') {
        (true, &pat[1..])
    } else {
        (false, &pat[..])
    };

    let mut ms = MatchState::new(&src, pat_slice, rt);
    let mut s1 = init;
    loop {
        ms.level = 0;
        if let Some(res) = ms.match_pat(s1, 0, 0)? {
            if is_find {
                let mut mv = MultiValue::new();
                mv.push_back(Value::Integer(i64::try_from(s1 + 1).unwrap_or(i64::MAX)));
                mv.push_back(Value::Integer(i64::try_from(res).unwrap_or(i64::MAX)));
                if ms.level > 0 {
                    for cap in ms.push_captures(lua, s1, res)? {
                        mv.push_back(cap);
                    }
                }
                return Ok(mv);
            }
            return ms.push_captures(lua, s1, res);
        }
        if anchor || s1 >= src.len() {
            break;
        }
        s1 += 1;
    }
    Ok(MultiValue::from_vec(vec![Value::Nil]))
}

fn push_checked_bytes(out: &mut Vec<u8>, bytes: &[u8]) -> mlua::Result<()> {
    if out.len().saturating_add(bytes.len()) > MAX_GSUB_OUTPUT_BYTES {
        return Err(mlua::Error::RuntimeError(format!(
            "string.gsub output exceeds {} MiB limit",
            MAX_GSUB_OUTPUT_BYTES / (1024 * 1024)
        )));
    }
    out.extend_from_slice(bytes);
    Ok(())
}

fn gsub_append_string_repl(
    ms: &MatchState<'_>,
    out: &mut Vec<u8>,
    repl: &[u8],
    s: usize,
    e: usize,
) -> mlua::Result<()> {
    let mut i = 0usize;
    while i < repl.len() {
        if repl[i] == b'%' {
            i += 1;
            let Some(&next) = repl.get(i) else {
                return Err(mlua::Error::RuntimeError(
                    "invalid use of '%' in replacement string".to_owned(),
                ));
            };
            i += 1;
            if !next.is_ascii_digit() {
                push_checked_bytes(out, &[next])?;
            } else if next == b'0' {
                push_checked_bytes(out, &ms.src[s..e])?;
            } else {
                let cap_idx = usize::from(next - b'1');
                if cap_idx >= ms.level {
                    if cap_idx == 0 {
                        push_checked_bytes(out, &ms.src[s..e])?;
                    } else {
                        return Err(mlua::Error::RuntimeError(
                            "invalid capture index".to_owned(),
                        ));
                    }
                } else {
                    let (init, state) = ms.captures[cap_idx];
                    match state {
                        CaptureState::Unfinished => {
                            return Err(mlua::Error::RuntimeError("unfinished capture".to_owned()));
                        }
                        CaptureState::Position => {
                            let pos_str = (init + 1).to_string();
                            push_checked_bytes(out, pos_str.as_bytes())?;
                        }
                        CaptureState::Finished(len) => {
                            push_checked_bytes(out, &ms.src[init..init + len])?;
                        }
                    }
                }
            }
        } else {
            let start = i;
            while i < repl.len() && repl[i] != b'%' {
                i += 1;
            }
            push_checked_bytes(out, &repl[start..i])?;
        }
    }
    Ok(())
}

fn gsub_append_value(
    lua: &Lua,
    ms: &MatchState<'_>,
    out: &mut Vec<u8>,
    repl: &Value,
    s: usize,
    e: usize,
) -> mlua::Result<()> {
    match repl {
        Value::String(rs) => gsub_append_string_repl(ms, out, &rs.as_bytes(), s, e),
        Value::Integer(_) | Value::Number(_) => {
            let Some(rs) = lua.coerce_string(repl.clone())? else {
                return Ok(());
            };
            gsub_append_string_repl(ms, out, &rs.as_bytes(), s, e)
        }
        Value::Function(f) => {
            let mv = ms.push_captures(lua, s, e)?;
            let ret: Value = f.call(mv)?;
            apply_lua_repl_result(lua, ms, out, ret, s, e)
        }
        Value::Table(t) => {
            let key = ms.capture_value(lua, 0, s, e)?;
            let ret: Value = t.get(key)?;
            apply_lua_repl_result(lua, ms, out, ret, s, e)
        }
        other => Err(mlua::Error::RuntimeError(format!(
            "bad argument #3 to 'gsub' (string/function/table expected, got {})",
            other.type_name()
        ))),
    }
}

fn apply_lua_repl_result(
    lua: &Lua,
    ms: &MatchState<'_>,
    out: &mut Vec<u8>,
    ret: Value,
    s: usize,
    e: usize,
) -> mlua::Result<()> {
    if matches!(ret, Value::Nil | Value::Boolean(false)) {
        return push_checked_bytes(out, &ms.src[s..e]);
    }
    let tname = ret.type_name();
    let Some(s_val) = lua.coerce_string(ret)? else {
        return Err(mlua::Error::RuntimeError(format!(
            "invalid replacement value (a {tname})"
        )));
    };
    push_checked_bytes(out, &s_val.as_bytes())
}

fn str_gsub_impl(
    lua: &Lua,
    rt: &Rc<RefCell<RuntimeState>>,
    args: Variadic<Value>,
) -> mlua::Result<(LuaString, i64)> {
    check_runtime_not_aborted(rt)?;
    let vals: Vec<Value> = args.into_iter().collect();
    let s_lua = check_string_arg(lua, vals.first().cloned(), "gsub", 1)?;
    let p_lua = check_string_arg(lua, vals.get(1).cloned(), "gsub", 2)?;
    let repl = vals.get(2).cloned().unwrap_or(Value::Nil);
    if !matches!(
        repl,
        Value::String(_)
            | Value::Integer(_)
            | Value::Number(_)
            | Value::Function(_)
            | Value::Table(_)
    ) {
        return Err(mlua::Error::RuntimeError(format!(
            "bad argument #3 to 'gsub' (string/function/table expected, got {})",
            repl.type_name()
        )));
    }
    let src = s_lua.as_bytes();
    let pat = p_lua.as_bytes();
    let default_max = i64::try_from(src.len().saturating_add(1)).unwrap_or(i64::MAX);
    let max_s_raw = opt_int_arg(lua, vals.get(3).cloned(), default_max, "gsub", 4)?;
    let max_s = usize::try_from(max_s_raw.max(0)).unwrap_or(0);

    let (anchor, pat_slice) = if pat.first() == Some(&b'^') {
        (true, &pat[1..])
    } else {
        (false, &pat[..])
    };

    let mut ms = MatchState::new(&src, pat_slice, rt);
    let mut out = Vec::with_capacity(src.len().min(64 * 1024));
    let mut n = 0usize;
    let mut pos = 0usize;

    while n < max_s {
        ms.level = 0;
        if let Some(e) = ms.match_pat(pos, 0, 0)? {
            n += 1;
            gsub_append_value(lua, &ms, &mut out, &repl, pos, e)?;
            if e > pos {
                pos = e;
            } else if pos < src.len() {
                push_checked_bytes(&mut out, &[src[pos]])?;
                pos += 1;
            } else {
                break;
            }
        } else if pos < src.len() {
            push_checked_bytes(&mut out, &[src[pos]])?;
            pos += 1;
        } else {
            break;
        }
        if anchor {
            break;
        }
    }
    if pos < src.len() {
        push_checked_bytes(&mut out, &src[pos..])?;
    }

    let lua_out = lua.create_string(&out)?;
    Ok((lua_out, i64::try_from(n).unwrap_or(i64::MAX)))
}

fn str_gmatch_impl(
    lua: &Lua,
    rt: &Rc<RefCell<RuntimeState>>,
    args: Variadic<Value>,
) -> mlua::Result<Function> {
    check_runtime_not_aborted(rt)?;
    let vals: Vec<Value> = args.into_iter().collect();
    let s_lua = check_string_arg(lua, vals.first().cloned(), "gmatch", 1)?;
    let p_lua = check_string_arg(lua, vals.get(1).cloned(), "gmatch", 2)?;
    let rt_c = Rc::clone(rt);
    let mut next_start = 0usize;
    lua.create_function_mut(move |l, ()| -> mlua::Result<MultiValue> {
        check_runtime_not_aborted(&rt_c)?;
        let src = s_lua.as_bytes();
        let pat = p_lua.as_bytes();
        let mut ms = MatchState::new(&src, &pat, &rt_c);
        while next_start <= src.len() {
            ms.level = 0;
            if let Some(e) = ms.match_pat(next_start, 0, 0)? {
                let s = next_start;
                next_start = if e == s { e + 1 } else { e };
                return ms.push_captures(l, s, e);
            }
            next_start += 1;
        }
        Ok(MultiValue::new())
    })
}

pub(crate) fn install_safe_string_patterns(
    lua: &Lua,
    str_tbl: &Table,
    runtime: &Rc<RefCell<RuntimeState>>,
) -> mlua::Result<()> {
    let rt_find = Rc::clone(runtime);
    str_tbl.raw_set(
        "find",
        lua.create_function(move |l, args: Variadic<Value>| str_find_aux(l, &rt_find, args, true))?,
    )?;
    let rt_single_m = Rc::clone(runtime);
    str_tbl.raw_set(
        "match",
        lua.create_function(move |l, args: Variadic<Value>| {
            str_find_aux(l, &rt_single_m, args, false)
        })?,
    )?;
    let rt_gsub = Rc::clone(runtime);
    str_tbl.raw_set(
        "gsub",
        lua.create_function(move |l, args: Variadic<Value>| str_gsub_impl(l, &rt_gsub, args))?,
    )?;
    let rt_iter_gm = Rc::clone(runtime);
    str_tbl.raw_set(
        "gmatch",
        lua.create_function(move |l, args: Variadic<Value>| str_gmatch_impl(l, &rt_iter_gm, args))?,
    )?;
    Ok(())
}
