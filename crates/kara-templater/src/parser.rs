use ass_core::{AssEvent, EventKind};
use karaskel::{TemplateClass, TemplateKind, classify_template_effect};

use crate::{FastRpnOp, InlineVar, ParsedTemplate, RetimeMode, TemplateSegment};

pub(crate) fn parse_template_line<const FAST: bool>(
    line_index: usize,
    ev: &AssEvent,
    expr_sources: &mut Vec<(usize, String)>,
) -> Option<ParsedTemplate> {
    if ev.kind() != EventKind::Comment {
        return None;
    }
    let (kind, mut class, mods) = classify_template_effect(ev.effect())?;
    let has_explicit_class = mods.line_mode
        || mods.syl_mode
        || mods.char_mode
        || mods.furi_mode
        || class == TemplateClass::PreLine
        || class == TemplateClass::Once;
    if kind == TemplateKind::Template && !has_explicit_class {
        class = TemplateClass::Syl;
    }
    let compiled_segments = if kind == TemplateKind::Code {
        Vec::new()
    } else {
        parse_template_segments::<FAST>(ev.text(), line_index, expr_sources)
    };
    Some(ParsedTemplate {
        line_index,
        kind,
        class,
        style: ev.style().to_owned(),
        layer: ev.layer(),
        start_ms: ev.start().as_ms().cast_signed(),
        end_ms: ev.end().as_ms().cast_signed(),
        text: ev.text().to_owned(),
        is_line_mode: mods.line_mode,
        is_syl_mode: mods.syl_mode,
        is_char: mods.char_mode,
        is_furi: mods.furi_mode,
        is_multi: mods.multi,
        noblank: mods.noblank,
        notext: mods.notext,
        keeptags: mods.keeptags,
        nobase: mods.nobase,
        notime: mods.notime,
        nokeepbreak: mods.nokeepbreak,
        all: mods.all,
        loops: mods.loop_count.unwrap_or(1) as usize,
        fx: mods.fx,
        fxgroup: mods.fxgroup,
        compiled_segments,
        used_vars: Vec::new(),
    })
}

/// Finds the closing `!` of an inline `!expr!` while skipping Lua string literals.
fn find_closing_bang(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    let len = b.len();
    let mut i = 0usize;
    while i < len {
        match b[i] {
            b'!' => return Some(i),
            b'\'' | b'"' => {
                let q = b[i];
                i += 1;
                while i < len {
                    if b[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if b[i] == q {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'[' if i + 1 < len && (b[i + 1] == b'[' || b[i + 1] == b'=') => {
                let mut eqs = 0usize;
                let mut eq_idx = i + 1;
                while eq_idx < len && b[eq_idx] == b'=' {
                    eqs += 1;
                    eq_idx += 1;
                }
                if eq_idx < len && b[eq_idx] == b'[' {
                    i = eq_idx + 1;
                    while i < len {
                        if b[i] == b']' {
                            let mut close_idx = i + 1;
                            let mut close_eqs = 0usize;
                            while close_idx < len && b[close_idx] == b'=' && close_eqs < eqs {
                                close_eqs += 1;
                                close_idx += 1;
                            }
                            if close_eqs == eqs && close_idx < len && b[close_idx] == b']' {
                                i = close_idx + 1;
                                break;
                            }
                        }
                        i += 1;
                    }
                } else {
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
    None
}

/// Replaces inline `$var` references outside Lua string literals with their Lua global
/// identifiers (`j`/`maxj` for loop globals, `__iv_<name>` for all other `InlineVar`s) and
/// records the non-loop `InlineVar`s referenced in `used_vars`.
pub(crate) fn normalize_expr_vars_and_collect(
    expr: &str,
    used_vars: &mut Vec<InlineVar>,
) -> String {
    let b = expr.as_bytes();
    let len = b.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;
    let mut last = 0usize;
    while i < len {
        match b[i] {
            b'\'' | b'"' => {
                let q = b[i];
                i += 1;
                while i < len {
                    if b[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if b[i] == q {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'[' if i + 1 < len && (b[i + 1] == b'[' || b[i + 1] == b'=') => {
                let mut eqs = 0usize;
                let mut j = i + 1;
                while j < len && b[j] == b'=' {
                    eqs += 1;
                    j += 1;
                }
                if j < len && b[j] == b'[' {
                    i = j + 1;
                    while i < len {
                        if b[i] == b']' {
                            let mut k = i + 1;
                            let mut close_eqs = 0usize;
                            while k < len && b[k] == b'=' && close_eqs < eqs {
                                close_eqs += 1;
                                k += 1;
                            }
                            if close_eqs == eqs && k < len && b[k] == b']' {
                                i = k + 1;
                                break;
                            }
                        }
                        i += 1;
                    }
                } else {
                    i += 1;
                }
            }
            b'$' => {
                let mut end = i + 1;
                while end < len && (b[end].is_ascii_alphanumeric() || b[end] == b'_') {
                    end += 1;
                }
                let ident = &expr[i + 1..end];
                if let Some(var) = InlineVar::from_str_ci(ident) {
                    out.push_str(&expr[last..i]);
                    match var {
                        InlineVar::J => out.push('j'),
                        InlineVar::MaxJ => out.push_str("maxj"),
                        other => {
                            out.push_str(other.lua_global_ident());
                            if !used_vars.contains(&other) {
                                used_vars.push(other);
                            }
                        }
                    }
                    last = end;
                }
                i = end;
            }
            _ => i += 1,
        }
    }
    out.push_str(&expr[last..]);
    out
}

/// Attempts to parse a literal `retime("mode", a, b)` call for Rust fast-path execution.
/// Rejects unary `+`, non-finite floats (`inf`/`NaN`), and trailing commas so every invalid
/// Lua 5.1 call falls back to the Lua VM and produces the exact same error/result.
fn try_parse_literal_retime(raw: &str) -> Option<(RetimeMode, f64, f64)> {
    let s = raw.trim();
    let rest = s.strip_prefix("retime")?.trim_start();
    let inner = rest.strip_prefix('(')?.strip_suffix(')')?.trim();
    let quote = inner.as_bytes().first().copied()?;
    if quote != b'"' && quote != b'\'' {
        return None;
    }
    let after_q = &inner[1..];
    let q_end = after_q.find(char::from(quote))?;
    let mode = RetimeMode::from_str(&after_q[..q_end])?;
    let rem = after_q[q_end + 1..].trim();
    if rem.is_empty() {
        return Some((mode, 0.0, 0.0));
    }
    let rem = rem.strip_prefix(',')?.trim();
    let (a_str, b_opt) = match rem.find(',') {
        Some(c) => {
            let b_str = rem[c + 1..].trim();
            if b_str.is_empty() {
                return None;
            }
            (rem[..c].trim(), Some(b_str))
        }
        None => (rem, None),
    };
    if a_str.starts_with('+') {
        return None;
    }
    let s_adj = a_str.parse::<f64>().ok()?;
    let e_adj = match b_opt {
        None => 0.0,
        Some(b_str) => {
            if b_str.starts_with('+') {
                return None;
            }
            b_str.parse::<f64>().ok()?
        }
    };
    if !s_adj.is_finite() || !e_adj.is_finite() {
        return None;
    }
    Some((mode, s_adj, e_adj))
}

/// Folds constant integer arithmetic expressions (`N`, `A + B`, `A - B`, `A * B`) strictly
/// matching Lua 5.1 syntax: rejects unary `+` (syntax error in Lua 5.1) and `--` (Lua comment).
fn try_parse_const_int_expr(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.is_empty() || s.starts_with('+') {
        return None;
    }
    if let Ok(v) = s.parse::<i64>() {
        return (v.abs() <= (1i64 << 53)).then_some(v);
    }
    let b = s.as_bytes();
    let mut i = usize::from(b[0] == b'-');
    let lhs_start = 0;
    let mut any_lhs = false;
    while i < b.len() && b[i].is_ascii_digit() {
        any_lhs = true;
        i += 1;
    }
    if !any_lhs {
        return None;
    }
    let lhs = s[lhs_start..i].parse::<i64>().ok()?;
    while i < b.len() && b[i].is_ascii_whitespace() {
        i += 1;
    }
    if i >= b.len() {
        return None;
    }
    let op = b[i];
    if !matches!(op, b'+' | b'-' | b'*') {
        return None;
    }
    i += 1;
    // In Lua, `--` starts a line comment, so `1--2` is a syntax error, not `1 - (-2)`.
    if op == b'-' && b.get(i) == Some(&b'-') {
        return None;
    }
    let rhs_str = s[i..].trim();
    if rhs_str.is_empty() || rhs_str.starts_with('+') {
        return None;
    }
    let rhs = rhs_str.parse::<i64>().ok()?;
    let res = match op {
        b'+' => lhs.checked_add(rhs)?,
        b'-' => lhs.checked_sub(rhs)?,
        b'*' => lhs.checked_mul(rhs)?,
        _ => return None,
    };
    (res.abs() <= (1i64 << 53)).then_some(res)
}

/// Matches the four loop/char variables (`ci`, `cn`, `j`, `maxj`, with or without `$`)
/// for zero-Lua-call evaluation when no `code` or expression can mutate them.
fn try_parse_fast_loop_var(raw: &str) -> Option<InlineVar> {
    let s = raw.trim();
    let name = s.strip_prefix('$').unwrap_or(s);
    match name {
        "ci" => Some(InlineVar::Ci),
        "cn" => Some(InlineVar::Cn),
        "j" => Some(InlineVar::J),
        "maxj" => Some(InlineVar::MaxJ),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum FastTok {
    Num(f64),
    Var(InlineVar),
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    LParen,
    RParen,
}

struct FastExprParser<'a> {
    tokens: &'a [FastTok],
    pos: usize,
    rpn: Vec<FastRpnOp>,
}

impl FastExprParser<'_> {
    #[inline]
    fn peek(&self) -> Option<FastTok> {
        self.tokens.get(self.pos).copied()
    }

    fn parse_expr(&mut self) -> bool {
        if !self.parse_term() {
            return false;
        }
        while let Some(tok) = self.peek() {
            match tok {
                FastTok::Plus => {
                    self.pos += 1;
                    if !self.parse_term() {
                        return false;
                    }
                    self.rpn.push(FastRpnOp::Add);
                }
                FastTok::Minus => {
                    self.pos += 1;
                    if !self.parse_term() {
                        return false;
                    }
                    self.rpn.push(FastRpnOp::Sub);
                }
                _ => break,
            }
        }
        true
    }

    fn parse_term(&mut self) -> bool {
        if !self.parse_unary() {
            return false;
        }
        while let Some(tok) = self.peek() {
            match tok {
                FastTok::Star => {
                    self.pos += 1;
                    if !self.parse_unary() {
                        return false;
                    }
                    self.rpn.push(FastRpnOp::Mul);
                }
                FastTok::Slash => {
                    self.pos += 1;
                    if !self.parse_unary() {
                        return false;
                    }
                    self.rpn.push(FastRpnOp::Div);
                }
                FastTok::Percent => {
                    self.pos += 1;
                    if !self.parse_unary() {
                        return false;
                    }
                    self.rpn.push(FastRpnOp::Mod);
                }
                _ => break,
            }
        }
        true
    }

    fn parse_unary(&mut self) -> bool {
        match self.peek() {
            // Lua 5.1 rejects unary `+`.
            Some(FastTok::Plus) => false,
            Some(FastTok::Minus) => {
                self.pos += 1;
                if !self.parse_unary() {
                    return false;
                }
                self.rpn.push(FastRpnOp::Neg);
                true
            }
            _ => self.parse_primary(),
        }
    }

    fn parse_primary(&mut self) -> bool {
        match self.peek() {
            Some(FastTok::Num(v)) => {
                self.pos += 1;
                self.rpn.push(FastRpnOp::Const(v));
                true
            }
            Some(FastTok::Var(v)) => {
                self.pos += 1;
                self.rpn.push(FastRpnOp::Var(v));
                true
            }
            Some(FastTok::LParen) => {
                self.pos += 1;
                if !self.parse_expr() {
                    return false;
                }
                if self.peek() == Some(FastTok::RParen) {
                    self.pos += 1;
                    true
                } else {
                    false
                }
            }
            _ => false,
        }
    }
}

/// Parses pure numeric arithmetic inline expressions (`+ - * / %`, unary `-`, parens, literals,
/// numeric `$var`s, `j`, `maxj`) into an allocation-free RPN stack for fast Rust evaluation.
#[allow(clippy::too_many_lines)]
fn try_parse_fast_expr(raw: &str) -> Option<Box<[FastRpnOp]>> {
    let s = raw.trim();
    if s.is_empty() || s.contains("--") {
        return None;
    }
    let b = s.as_bytes();
    let len = b.len();
    let mut tokens: Vec<FastTok> = Vec::with_capacity(16);
    let mut i = 0usize;
    while i < len {
        let ch = b[i];
        if ch.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        match ch {
            b'+' => {
                tokens.push(FastTok::Plus);
                i += 1;
            }
            b'-' => {
                tokens.push(FastTok::Minus);
                i += 1;
            }
            b'*' => {
                tokens.push(FastTok::Star);
                i += 1;
            }
            b'/' => {
                tokens.push(FastTok::Slash);
                i += 1;
            }
            b'%' => {
                tokens.push(FastTok::Percent);
                i += 1;
            }
            b'(' => {
                tokens.push(FastTok::LParen);
                i += 1;
            }
            b')' => {
                tokens.push(FastTok::RParen);
                i += 1;
            }
            b'$' => {
                let mut end = i + 1;
                while end < len && (b[end].is_ascii_alphanumeric() || b[end] == b'_') {
                    end += 1;
                }
                if end == i + 1 {
                    return None;
                }
                let var = InlineVar::from_str_ci(&s[i + 1..end])?;
                if var.is_string_var() {
                    return None;
                }
                tokens.push(FastTok::Var(var));
                i = end;
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                let start = i;
                i += 1;
                while i < len && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                    i += 1;
                }
                match &s[start..i] {
                    "j" => tokens.push(FastTok::Var(InlineVar::J)),
                    "maxj" => tokens.push(FastTok::Var(InlineVar::MaxJ)),
                    _ => return None,
                }
            }
            b'0'..=b'9' | b'.' => {
                if ch == b'.' && !b.get(i + 1).is_some_and(u8::is_ascii_digit) {
                    return None;
                }
                let num_start = i;
                let mut has_dot = false;
                let mut has_digits = false;
                while i < len {
                    if b[i].is_ascii_digit() {
                        has_digits = true;
                        i += 1;
                    } else if b[i] == b'.' && !has_dot {
                        has_dot = true;
                        i += 1;
                    } else {
                        break;
                    }
                }
                if !has_digits {
                    return None;
                }
                if i < len && (b[i] == b'e' || b[i] == b'E') {
                    i += 1;
                    if i < len && (b[i] == b'+' || b[i] == b'-') {
                        i += 1;
                    }
                    let exp_start = i;
                    while i < len && b[i].is_ascii_digit() {
                        i += 1;
                    }
                    if i == exp_start {
                        return None;
                    }
                }
                if i < len && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'.') {
                    return None;
                }
                let v = s[num_start..i].parse::<f64>().ok()?;
                if !v.is_finite() {
                    return None;
                }
                tokens.push(FastTok::Num(v));
            }
            _ => return None,
        }
    }

    if tokens.is_empty() || tokens.len() > 64 {
        return None;
    }
    let mut parser = FastExprParser {
        tokens: &tokens,
        pos: 0,
        rpn: Vec::with_capacity(tokens.len()),
    };
    if !parser.parse_expr() || parser.pos != tokens.len() || parser.rpn.len() > 64 {
        return None;
    }
    Some(parser.rpn.into_boxed_slice())
}

fn push_literal_segment(segs: &mut Vec<TemplateSegment>, s: &str) {
    if let Some(TemplateSegment::Literal(prev)) = segs.last_mut() {
        prev.push_str(s);
    } else {
        segs.push(TemplateSegment::Literal(s.to_owned()));
    }
}

fn parse_template_segments<const FAST: bool>(
    text: &str,
    line_index: usize,
    expr_sources: &mut Vec<(usize, String)>,
) -> Vec<TemplateSegment> {
    let mut segs = Vec::new();
    let bytes = text.as_bytes();
    let mut lit_start = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'!' {
            if let Some(rel_end) = find_closing_bang(&text[i + 1..]) {
                if i > lit_start {
                    push_literal_segment(&mut segs, &text[lit_start..i]);
                }
                let raw = text[i + 1..i + 1 + rel_end].to_owned();
                if FAST && let Some(v) = try_parse_const_int_expr(&raw) {
                    push_literal_segment(&mut segs, &v.to_string());
                    i = i + 2 + rel_end;
                    lit_start = i;
                    continue;
                }
                let expr_index = expr_sources.len();
                if FAST && let Some(var) = try_parse_fast_loop_var(&raw) {
                    expr_sources.push((line_index, raw));
                    segs.push(TemplateSegment::FastLoopVar { expr_index, var });
                } else if FAST && let Some((mode, s_adj, e_adj)) = try_parse_literal_retime(&raw) {
                    expr_sources.push((line_index, raw));
                    segs.push(TemplateSegment::FastRetime {
                        expr_index,
                        mode,
                        s_adj,
                        e_adj,
                    });
                } else if FAST && let Some(rpn) = try_parse_fast_expr(&raw) {
                    expr_sources.push((line_index, raw));
                    segs.push(TemplateSegment::FastExpr { expr_index, rpn });
                } else {
                    expr_sources.push((line_index, raw.clone()));
                    segs.push(TemplateSegment::Expr { expr_index, raw });
                }
                i = i + 2 + rel_end;
                lit_start = i;
                continue;
            }
        } else if bytes[i] == b'$' {
            let mut end = i + 1;
            while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
                end += 1;
            }
            if end > i + 1 {
                if i > lit_start {
                    push_literal_segment(&mut segs, &text[lit_start..i]);
                }
                let name = &text[i + 1..end];
                if let Some(var) = InlineVar::from_str_ci(name) {
                    segs.push(TemplateSegment::Var(var));
                } else {
                    segs.push(TemplateSegment::UnknownVar(name.to_owned()));
                }
                i = end;
                lit_start = i;
                continue;
            }
        }
        i += 1;
    }

    if lit_start < bytes.len() {
        push_literal_segment(&mut segs, &text[lit_start..]);
    }
    segs
}
