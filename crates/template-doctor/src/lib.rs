//! Karaoke Template Doctor: linter and safe auto-fixer for Aegisub 3.5.1 `kara-templater.lua`
//! (`template`, `code`, `mixin`) lines and karaoke `\k` lines.
//!
//! Reference: Aegisub 3.5.1 `automation/autoload/kara-templater.lua` & `automation/include/karaskel.lua`.
//!
//! Performs:
//! - ASS override tag & brace/paren validation (missing/doubled `\`, numeric comma typos,
//!   argument counts, empty `{}`, empty `\t()`, unknown tag suggestions, tags inside `\t(...)`).
//! - Template language validation (`$var` suggestions, unbalanced `!expr!`, Effect modifier typos,
//!   `loop`/`repeat` argument validation, and conflicting modifiers).
//! - Real Lua 5.1 / `LuaJIT` syntax checking via `full_moon` (detects `!=`, `&&`, `||`, missing
//!   `end`/`then`/`do`, top-level `local` misuse in `code` lines, unknown global calls).
//! - Safe, unambiguous, idempotent auto-fixes (`fix_all_safe`) returned as ONE undoable
//!   [`EditCommand::Batch`], never touching non-template lines.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use ass_core::{AssEvent, EditCommand, EventKind, ScriptFile};
use karaskel::{TemplateKind, classify_template_effect};
use std::collections::HashSet;

mod lua_guard;

/// Diagnostic severity level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
    Info,
}

/// Which field of the ASS line a diagnostic/fix targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticTarget {
    Effect,
    Text,
}

/// Optional replacement fix for a diagnostic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuggestedFix {
    pub target: DiagnosticTarget,
    /// Byte span in the target field (`Effect` or `Text`).
    pub start: usize,
    pub end: usize,
    pub replacement: String,
    /// `true` only when the fix is completely unambiguous and safe for [`fix_all_safe`].
    pub is_safe: bool,
}

/// One lint diagnostic produced by Template Doctor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub line_index: usize,
    /// 1-based column inside the target field.
    pub column: usize,
    pub severity: Severity,
    pub code: &'static str,
    pub target: DiagnosticTarget,
    pub message_en: String,
    pub message_vi: String,
    pub fix: Option<SuggestedFix>,
}

/// Before/after diff for one fixed line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineDiff {
    pub line_index: usize,
    pub before_effect: String,
    pub after_effect: String,
    pub before_text: String,
    pub after_text: String,
}

/// Output of [`fix_all_safe`].
#[derive(Debug, Clone, PartialEq)]
pub struct FixResult {
    pub command: EditCommand,
    pub fixed_lines: usize,
    pub applied_fixes: usize,
    pub diffs: Vec<LineDiff>,
}

// ===========================================================================
// Canonical Aegisub / kara-templater tables (sorted for binary_search)
// ===========================================================================

const KNOWN_ASS_TAGS: &[&str] = &[
    "an", "a", "alpha", "1a", "2a", "3a", "4a", "c", "1c", "2c", "3c", "4c", "1vc", "2vc", "3vc",
    "4vc", "1va", "2va", "3va", "4va", "b", "i", "u", "s", "bord", "xbord", "ybord", "shad",
    "xshad", "yshad", "be", "blur", "fn", "fs", "fscx", "fscy", "fsp", "fr", "frx", "fry", "frz",
    "fax", "fay", "fe", "k", "K", "kf", "ko", "kt", "q", "r", "pos", "move", "org", "fad", "fade",
    "t", "clip", "iclip", "p", "pbo",
];

/// Sorted ASCII-lowercase template/code/mixin modifiers for O(log N) `binary_search`.
const KNOWN_TEMPLATE_MODS: &[&str] = &[
    "all",
    "char",
    "furi",
    "fx",
    "fxgroup",
    "keeptags",
    "line",
    "loop",
    "multi",
    "nobase",
    "noblank",
    "nokeepbreak",
    "notext",
    "notime",
    "once",
    "pre-line",
    "repeat",
    "syl",
];

/// Sorted ASCII-lowercase inline `$var` names for O(log N) `binary_search`.
const KNOWN_INLINE_VARS: &[&str] = &[
    "actor",
    "ascent",
    "bottom",
    "cbottom",
    "ccenter",
    "cdur",
    "cend",
    "center",
    "char_text",
    "cheight",
    "ci",
    "cleft",
    "cmid",
    "cmiddle",
    "cn",
    "cright",
    "cstart",
    "ctop",
    "cwidth",
    "cx",
    "cy",
    "descent",
    "dur",
    "effect",
    "end",
    "extlead",
    "fbottom",
    "fcenter",
    "fdur",
    "fend",
    "fheight",
    "fi",
    "fleft",
    "fmid",
    "fmiddle",
    "fn",
    "fright",
    "fstart",
    "ftop",
    "furi_text",
    "fwidth",
    "fx",
    "fy",
    "height",
    "j",
    "kdur",
    "layer",
    "lbottom",
    "lcenter",
    "ldur",
    "left",
    "lend",
    "lheight",
    "li",
    "lleft",
    "lmid",
    "lmiddle",
    "ln",
    "loop",
    "lright",
    "lstart",
    "lstyle",
    "ltop",
    "lwidth",
    "lx",
    "ly",
    "margin_l",
    "margin_r",
    "margin_v",
    "maxj",
    "maxloop",
    "meta_res_x",
    "meta_res_y",
    "mid",
    "middle",
    "resx",
    "resy",
    "right",
    "sbottom",
    "scenter",
    "sdur",
    "send",
    "sheight",
    "si",
    "skdur",
    "sleft",
    "smid",
    "smiddle",
    "sn",
    "sright",
    "sstart",
    "start",
    "stop",
    "style",
    "swidth",
    "sx",
    "sy",
    "syl_dur",
    "syl_end",
    "syl_i",
    "syl_mid",
    "syl_n",
    "syl_start",
    "syl_text",
    "syln",
    "text",
    "top",
    "width",
    "x",
    "xres",
    "y",
    "yres",
];

const KNOWN_LUA_GLOBALS: &[&str] = &[
    // Lua 5.1 standard library
    "assert",
    "collectgarbage",
    "dofile",
    "error",
    "getfenv",
    "getmetatable",
    "ipairs",
    "load",
    "loadfile",
    "loadstring",
    "next",
    "pairs",
    "pcall",
    "print",
    "rawequal",
    "rawget",
    "rawset",
    "select",
    "setfenv",
    "setmetatable",
    "tonumber",
    "tostring",
    "type",
    "unpack",
    "xpcall",
    "math",
    "string",
    "table",
    "os",
    "io",
    "coroutine",
    "bit",
    "bit32",
    "_G",
    "_ENV",
    "require",
    "include",
    "Yutils",
    "yutils",
    // kara-templater / karaskel / Aegisub utils
    "retime",
    "relayer",
    "restyle",
    "maxloop",
    "loopctl",
    "remember",
    "recall",
    "set_temp",
    "aegisub",
    "karaskel",
    "utils",
    "unicode",
    "ass_color",
    "ass_alpha",
    "ass_style_color",
    "interpolate",
    "interpolate_color",
    "interpolate_alpha",
    "clamp",
    "color_from_style",
    "alpha_from_style",
    "extract_color",
    "head_tail_split",
    "line",
    "orgline",
    "syl",
    "basesyl",
    "char",
    "furi",
    "meta",
    "styles",
    "tenv",
    "fxgroup",
    "j",
    "maxj",
];

/// Returns `true` if `event` is a `template`, `code`, or `mixin` comment line.
#[inline]
#[must_use]
pub fn is_template_or_code_line(event: &AssEvent) -> bool {
    event.kind() == EventKind::Comment && classify_template_effect(event.effect()).is_some()
}

#[inline]
fn is_lua_string_start(bytes: &[u8], i: usize) -> bool {
    let b = bytes[i];
    b == b'\''
        || b == b'"'
        || (b == b'[' && i + 1 < bytes.len() && (bytes[i + 1] == b'[' || bytes[i + 1] == b'='))
}

/// Fast O(N) check whether a single Lua `code` line has balanced strings/comments, delimiters,
/// and block keywords so it cannot accidentally cancel a syntax error in a neighbouring line
/// when combined into `batch_lua`.
fn is_lua_chunk_self_contained(code: &str) -> bool {
    let bytes = code.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut block_depth: i32 = 0;
    let mut paren_depth: i32 = 0;
    let mut bracket_depth: i32 = 0;
    let mut brace_depth: i32 = 0;
    while i < len {
        let b = bytes[i];
        if b == b'"' || b == b'\'' {
            let q = b;
            i += 1;
            let mut closed = false;
            while i < len {
                if bytes[i] == b'\n' || bytes[i] == b'\r' {
                    return false;
                }
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == q {
                    closed = true;
                    i += 1;
                    break;
                }
                i += 1;
            }
            if !closed {
                return false;
            }
            continue;
        }
        if b == b'[' && i + 1 < len && (bytes[i + 1] == b'[' || bytes[i + 1] == b'=') {
            return false;
        }
        if b == b'-' && i + 1 < len && bytes[i + 1] == b'-' {
            if i + 2 < len && bytes[i + 2] == b'[' {
                return false;
            }
            i = skip_lua_comment(bytes, i);
            continue;
        }
        match b {
            b'(' => paren_depth += 1,
            b')' => {
                paren_depth -= 1;
                if paren_depth < 0 {
                    return false;
                }
            }
            b'[' => bracket_depth += 1,
            b']' => {
                bracket_depth -= 1;
                if bracket_depth < 0 {
                    return false;
                }
            }
            b'{' => brace_depth += 1,
            b'}' => {
                brace_depth -= 1;
                if brace_depth < 0 {
                    return false;
                }
            }
            _ if b.is_ascii_alphabetic() || b == b'_' => {
                let start = i;
                while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                let preceded_by_dot = start > 0 && matches!(bytes[start - 1], b'.' | b':');
                let kw_len = i - start;
                if !preceded_by_dot
                    && (2..=8).contains(&kw_len)
                    && matches!(b, b'f' | b'i' | b'd' | b'r' | b'e' | b'u')
                {
                    match &code[start..i] {
                        "function" | "if" | "do" | "repeat" => block_depth += 1,
                        "end" | "until" => {
                            block_depth -= 1;
                            if block_depth < 0 {
                                return false;
                            }
                        }
                        _ => {}
                    }
                }
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    block_depth == 0 && paren_depth == 0 && bracket_depth == 0 && brace_depth == 0
}

/// Lints an entire [`ScriptFile`] (all template/code/mixin lines and karaoke `\k` lines).
#[must_use]
pub fn lint_script(script: &ScriptFile) -> Vec<Diagnostic> {
    let mut diags = Vec::new();
    lint_script_into(script, &mut diags);
    diags
}

/// Lints `script` into a reusable `out` vector (0 allocations when no diagnostics are produced).
pub fn lint_script_into(script: &ScriptFile, out: &mut Vec<Diagnostic>) {
    lint_script_into_impl::<true>(script, out);
}

fn push_batch_lua_chunk(batch_lua: &mut String, text: &str) {
    if text.contains("return") {
        batch_lua.push_str("do\n");
        batch_lua.push_str(text);
        batch_lua.push_str("\nend;\n");
    } else {
        batch_lua.push_str(text);
        batch_lua.push_str("\n;\n");
    }
}

fn lint_script_into_impl<const FAST: bool>(script: &ScriptFile, out: &mut Vec<Diagnostic>) {
    out.clear();
    let Some(ev_sec) = script.events_section() else {
        return;
    };

    // Pass 1: Collect user-defined globals/functions from `code` lines and (when `FAST`)
    // batch-parse all self-contained `code` lines in one `full_moon::parse` call by wrapping
    // each chunk in `function _(...)\n<chunk>\nend\n` so top-level `return` / `...` are valid
    // and chunks stay completely isolated from one another.
    let mut user_defined: HashSet<&str> = HashSet::new();
    let mut seen_batch_code: HashSet<&str> = HashSet::new();
    let mut batch_lua = if FAST {
        String::with_capacity(512)
    } else {
        String::new()
    };
    let mut all_chunks_balanced = FAST;
    let mut any_code = false;

    for ev in ev_sec.events() {
        if ev.kind() == EventKind::Comment {
            let eff = ev.effect().trim_start();
            if eff.len() >= 4
                && eff.as_bytes()[..4].eq_ignore_ascii_case(b"code")
                && let Some((TemplateKind::Code, _, _)) = classify_template_effect(eff)
            {
                any_code = true;
                let text = ev.text();
                if seen_batch_code.insert(text) {
                    collect_defined_functions(text, &mut user_defined);
                    if FAST && all_chunks_balanced && !is_lua_chunk_self_contained(text) {
                        all_chunks_balanced = false;
                    }
                    if FAST && all_chunks_balanced {
                        push_batch_lua_chunk(&mut batch_lua, text);
                    }
                }
            }
        }
    }

    let batch_lua_ok = if !FAST {
        false
    } else if !any_code {
        true
    } else if !all_chunks_balanced {
        false
    } else {
        lua_guard::safe_full_moon_parse(&batch_lua, 0).is_ok()
    };

    let mut lua_parse_cache: LuaParseCache<'_> = std::collections::HashMap::new();
    let mut clean_effects: HashSet<(&str, bool)> = HashSet::new();
    let mut clean_template_texts: HashSet<&str> = HashSet::new();
    let mut wrapped_buf = String::new();

    // Pass 2: Lint template/code/mixin lines and karaoke lines.
    for (idx, ev) in ev_sec.events().enumerate() {
        if ev.kind() == EventKind::Comment
            && let Some((kind, _, _)) = classify_template_effect(ev.effect())
        {
            let is_code = kind == TemplateKind::Code;
            let eff = ev.effect();
            if !FAST || !clean_effects.contains(&(eff, is_code)) {
                let before_len = out.len();
                lint_effect_modifiers(idx, eff, is_code, out);
                if FAST && out.len() == before_len {
                    clean_effects.insert((eff, is_code));
                }
            }
            if is_code {
                let text = ev.text();
                lint_lua_code::<FAST>(
                    idx,
                    text,
                    text,
                    0,
                    false,
                    batch_lua_ok,
                    &user_defined,
                    &mut lua_parse_cache,
                    &mut wrapped_buf,
                    out,
                );
            } else {
                let text = ev.text();
                if !FAST || !clean_template_texts.contains(text) {
                    let before_len = out.len();
                    lint_template_text::<FAST>(
                        idx,
                        text,
                        &user_defined,
                        &mut lua_parse_cache,
                        &mut wrapped_buf,
                        out,
                    );
                    if FAST && out.len() == before_len {
                        clean_template_texts.insert(text);
                    }
                }
            }
        } else if ev.kind() == EventKind::Dialogue {
            lint_dialogue_karaoke(idx, ev.text(), out);
        }
    }
}

/// Applies all safe, unambiguous fixes across template/code/mixin lines (never touches
/// non-template lines) and returns ONE undoable [`EditCommand::Batch`] plus before/after diffs.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn fix_all_safe(script: &ScriptFile) -> FixResult {
    let Some(ev_sec) = script.events_section() else {
        return FixResult {
            command: EditCommand::Batch(Vec::new()),
            fixed_lines: 0,
            applied_fixes: 0,
            diffs: Vec::new(),
        };
    };

    // Pre-check before cloning `ScriptFile` so scripts with 0 safe fixes do zero clones.
    let initial_diags = lint_script(script);
    if !initial_diags
        .iter()
        .any(|d| d.fix.as_ref().is_some_and(|f| f.is_safe))
    {
        return FixResult {
            command: EditCommand::Batch(Vec::new()),
            fixed_lines: 0,
            applied_fixes: 0,
            diffs: Vec::new(),
        };
    }

    let mut working = script.clone();
    let mut touched: std::collections::BTreeSet<usize> = std::collections::BTreeSet::new();
    let mut applied_fixes = 0usize;
    let mut diags = initial_diags;

    for pass in 0..3 {
        if pass > 0 {
            lint_script_into(&working, &mut diags);
        }
        let mut by_line: std::collections::BTreeMap<usize, Vec<&SuggestedFix>> =
            std::collections::BTreeMap::new();
        for d in &diags {
            if let Some(ref fix) = d.fix
                && fix.is_safe
            {
                by_line.entry(d.line_index).or_default().push(fix);
            }
        }
        if by_line.is_empty() {
            break;
        }
        let mut updates: Vec<(usize, String, String)> = Vec::new();
        if let Some(cur_sec) = working.events_section() {
            for (line_idx, fixes) in by_line {
                let Some(ev) = cur_sec.get_event(line_idx) else {
                    continue;
                };
                if !is_template_or_code_line(ev) {
                    continue;
                }
                let (new_eff, eff_applied) =
                    apply_non_overlapping(ev.effect(), &fixes, DiagnosticTarget::Effect);
                let (new_text, text_applied) =
                    apply_non_overlapping(ev.text(), &fixes, DiagnosticTarget::Text);
                if new_eff != ev.effect() || new_text != ev.text() {
                    applied_fixes += eff_applied + text_applied;
                    touched.insert(line_idx);
                    updates.push((line_idx, new_eff, new_text));
                }
            }
        }
        if updates.is_empty() {
            break;
        }
        if let Some(cur_sec_mut) = working.events_section_mut() {
            for (line_idx, new_eff, new_text) in updates {
                if let Some(ev) = cur_sec_mut.get_event_mut(line_idx) {
                    ev.set_effect(new_eff);
                    ev.set_text(new_text);
                }
            }
        }
    }

    let mut cmds = Vec::with_capacity(touched.len());
    let mut diffs = Vec::with_capacity(touched.len());
    for line_idx in touched {
        let (Some(before_ev), Some(after_ev)) = (
            ev_sec.get_event(line_idx),
            working.events_section().and_then(|s| s.get_event(line_idx)),
        ) else {
            continue;
        };
        if before_ev.effect() == after_ev.effect() && before_ev.text() == after_ev.text() {
            continue;
        }
        cmds.push(EditCommand::ModifyEvent {
            index: line_idx,
            before: Box::new(before_ev.clone()),
            after: Box::new(after_ev.clone()),
        });
        diffs.push(LineDiff {
            line_index: line_idx,
            before_effect: before_ev.effect().to_owned(),
            after_effect: after_ev.effect().to_owned(),
            before_text: before_ev.text().to_owned(),
            after_text: after_ev.text().to_owned(),
        });
    }

    let fixed_lines = cmds.len();
    FixResult {
        command: EditCommand::Batch(cmds),
        fixed_lines,
        applied_fixes,
        diffs,
    }
}

fn apply_non_overlapping(
    src: &str,
    fixes: &[&SuggestedFix],
    target: DiagnosticTarget,
) -> (String, usize) {
    let mut relevant: Vec<&SuggestedFix> = fixes
        .iter()
        .copied()
        .filter(|f| f.target == target && f.start <= f.end && f.end <= src.len())
        .collect();
    if relevant.is_empty() {
        return (src.to_owned(), 0);
    }
    relevant.sort_by_key(|f| (f.start, f.end));
    let mut out = String::with_capacity(src.len() + 16);
    let mut cursor = 0usize;
    let mut count = 0usize;
    for f in relevant {
        if f.start < cursor {
            continue;
        }
        out.push_str(&src[cursor..f.start]);
        out.push_str(&f.replacement);
        cursor = f.end;
        count += 1;
    }
    out.push_str(&src[cursor..]);
    (out, count)
}

#[inline]
fn ascii_lower_stack<'a>(s: &str, buf: &'a mut [u8; 32]) -> Option<&'a str> {
    let bytes = s.as_bytes();
    if bytes.len() > 32 {
        return None;
    }
    for (i, &b) in bytes.iter().enumerate() {
        buf[i] = b.to_ascii_lowercase();
    }
    std::str::from_utf8(&buf[..bytes.len()]).ok()
}

// ===========================================================================
// Per-line linters
// ===========================================================================

#[allow(clippy::too_many_lines)]
fn lint_effect_modifiers(
    line_index: usize,
    effect: &str,
    is_code: bool,
    out: &mut Vec<Diagnostic>,
) {
    let bytes = effect.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut token_idx = 0usize;
    let mut expect_arg_kind: u8 = 0; // 0 = none, 1 = numeric (loop/repeat), 2 = string (fx/fxgroup)
    let mut expect_arg_col = 0usize;
    let mut expect_arg_tok = "";
    let mut seen_once = false;
    let mut seen_syl = false;
    let mut seen_notext = false;
    let mut lower_buf = [0u8; 32];

    while i < len {
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len {
            break;
        }
        let start = i;
        while i < len && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let tok = &effect[start..i];
        token_idx += 1;
        if token_idx == 1 {
            continue; // "template" | "code" | "mixin"
        }
        if expect_arg_kind != 0 {
            if expect_arg_kind == 1 && tok.parse::<u32>().is_err() {
                out.push(Diagnostic {
                    line_index,
                    column: byte_to_col(effect, start),
                    severity: Severity::Error,
                    code: "E_INVALID_MOD_ARG",
                    target: DiagnosticTarget::Effect,
                    message_en: format!(
                        "Modifier `{expect_arg_tok}` requires a non-negative integer, found `{tok}`."
                    ),
                    message_vi: format!(
                        "Tham số `{expect_arg_tok}` yêu cầu số nguyên không âm, nhận được `{tok}`."
                    ),
                    fix: None,
                });
            }
            expect_arg_kind = 0;
            continue;
        }

        let lower_opt = ascii_lower_stack(tok, &mut lower_buf);
        let is_known = match lower_opt {
            Some(l) => {
                match l {
                    "loop" | "repeat" => {
                        expect_arg_kind = 1;
                        expect_arg_col = byte_to_col(effect, start);
                        expect_arg_tok = tok;
                        continue;
                    }
                    "fx" | "fxgroup" => {
                        expect_arg_kind = 2;
                        expect_arg_col = byte_to_col(effect, start);
                        expect_arg_tok = tok;
                        continue;
                    }
                    "once" => seen_once = true,
                    "syl" => seen_syl = true,
                    "notext" => seen_notext = true,
                    _ => {}
                }
                KNOWN_TEMPLATE_MODS.binary_search(&l).is_ok()
            }
            None => false,
        };

        if !is_known {
            let owned_lower;
            let query = if let Some(l) = lower_opt {
                l
            } else {
                owned_lower = tok.to_ascii_lowercase();
                owned_lower.as_str()
            };
            let suggestion = closest_match(query, KNOWN_TEMPLATE_MODS, 2);
            let fix = suggestion.map(|best| SuggestedFix {
                target: DiagnosticTarget::Effect,
                start,
                end: i,
                replacement: best.to_owned(),
                is_safe: false,
            });
            let sug_txt =
                suggestion.map_or_else(String::new, |s| format!(" (did you mean `{s}`?)"));
            let sug_vi = suggestion.map_or_else(String::new, |s| format!(" (ý bạn là `{s}`?)"));
            out.push(Diagnostic {
                line_index,
                column: byte_to_col(effect, start),
                severity: Severity::Error,
                code: "E_UNKNOWN_MODIFIER",
                target: DiagnosticTarget::Effect,
                message_en: format!("Unknown template modifier `{tok}`{sug_txt}"),
                message_vi: format!("Tham số template không hợp lệ `{tok}`{sug_vi}"),
                fix,
            });
        }
    }

    if expect_arg_kind == 1 {
        out.push(Diagnostic {
            line_index,
            column: expect_arg_col,
            severity: Severity::Error,
            code: "E_INVALID_MOD_ARG",
            target: DiagnosticTarget::Effect,
            message_en: format!("Modifier `{expect_arg_tok}` is missing its integer argument."),
            message_vi: format!("Tham số `{expect_arg_tok}` bị thiếu giá trị số nguyên."),
            fix: None,
        });
    } else if expect_arg_kind == 2 {
        out.push(Diagnostic {
            line_index,
            column: expect_arg_col,
            severity: Severity::Error,
            code: "E_INVALID_MOD_ARG",
            target: DiagnosticTarget::Effect,
            message_en: format!("Modifier `{expect_arg_tok}` is missing its name argument."),
            message_vi: format!("Tham số `{expect_arg_tok}` bị thiếu tên đối số."),
            fix: None,
        });
    }

    if seen_once && seen_syl {
        out.push(Diagnostic {
            line_index,
            column: 1,
            severity: Severity::Warning,
            code: "W_CONFLICT_MODS",
            target: DiagnosticTarget::Effect,
            message_en: "Conflicting modifiers: `once` cannot be combined with `syl`.".to_owned(),
            message_vi: "Xung đột tham số: `once` không thể dùng chung với `syl`.".to_owned(),
            fix: None,
        });
    }
    if is_code && seen_notext {
        out.push(Diagnostic {
            line_index,
            column: 1,
            severity: Severity::Warning,
            code: "W_CONFLICT_MODS",
            target: DiagnosticTarget::Effect,
            message_en: "Modifier `notext` has no effect on `code` lines.".to_owned(),
            message_vi: "Tham số `notext` không có tác dụng trên dòng `code`.".to_owned(),
            fix: None,
        });
    }
}

/// Advances `i` past a Lua string literal starting at `bytes[i]` (`'`, `"`, or `[[...]]`).
/// Returns the new index after the closing delimiter, or `bytes.len()` if unclosed.
#[inline]
fn skip_lua_string(bytes: &[u8], mut i: usize) -> usize {
    let len = bytes.len();
    if i >= len {
        return i;
    }
    match bytes[i] {
        b'\'' | b'"' => {
            let q = bytes[i];
            i += 1;
            while i < len {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(len);
                    continue;
                }
                if bytes[i] == q {
                    return i + 1;
                }
                i += 1;
            }
            len
        }
        b'[' if i + 1 < len && (bytes[i + 1] == b'[' || bytes[i + 1] == b'=') => {
            let mut eqs = 0usize;
            let mut j = i + 1;
            while j < len && bytes[j] == b'=' {
                eqs += 1;
                j += 1;
            }
            if j < len && bytes[j] == b'[' {
                i = j + 1;
                while i < len {
                    if bytes[i] == b']' {
                        let mut k = i + 1;
                        let mut close_eqs = 0usize;
                        while k < len && bytes[k] == b'=' && close_eqs < eqs {
                            close_eqs += 1;
                            k += 1;
                        }
                        if close_eqs == eqs && k < len && bytes[k] == b']' {
                            return k + 1;
                        }
                    }
                    i += 1;
                }
                len
            } else {
                i + 1
            }
        }
        _ => i + 1,
    }
}

/// Fused single-pass scanner for `{...}` override blocks, `!expr!` inline Lua expressions,
/// and `$var` inline variables.
#[allow(clippy::too_many_lines)]
fn lint_template_text<'a, const FAST: bool>(
    line_index: usize,
    text: &'a str,
    user_defined: &HashSet<&str>,
    lua_parse_cache: &mut LuaParseCache<'a>,
    wrapped_buf: &mut String,
    out: &mut Vec<Diagnostic>,
) {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut open_brace: Option<usize> = None;
    let mut bang_start: Option<usize> = None;
    let mut var_buf = [0u8; 32];

    while i < len {
        if let Some(b_start) = bang_start {
            // Inside `!expr!`: respect Lua string literals so `!` inside quotes doesn't close it.
            match bytes[i] {
                b'!' => {
                    let expr = &text[b_start + 1..i];
                    if expr.trim().is_empty() {
                        out.push(Diagnostic {
                            line_index,
                            column: byte_to_col(text, b_start),
                            severity: Severity::Warning,
                            code: "W_EMPTY_INLINE_LUA",
                            target: DiagnosticTarget::Text,
                            message_en: "Empty `!!` inline Lua expression.".to_owned(),
                            message_vi: "Biểu thức Lua nội tuyến `!!` rỗng.".to_owned(),
                            fix: None,
                        });
                    } else {
                        lint_lua_code::<FAST>(
                            line_index,
                            text,
                            expr,
                            b_start + 1,
                            true,
                            false,
                            user_defined,
                            lua_parse_cache,
                            wrapped_buf,
                            out,
                        );
                    }
                    bang_start = None;
                    i += 1;
                }
                _ if is_lua_string_start(bytes, i) => {
                    i = skip_lua_string(bytes, i);
                }
                _ => i += 1,
            }
            continue;
        }

        match bytes[i] {
            b'!' => {
                bang_start = Some(i);
                i += 1;
            }
            b'{' => {
                if let Some(prev) = open_brace {
                    out.push(Diagnostic {
                        line_index,
                        column: byte_to_col(text, prev),
                        severity: Severity::Error,
                        code: "E_UNCLOSED_BRACE",
                        target: DiagnosticTarget::Text,
                        message_en: "Unclosed `{` before next `{`.".to_owned(),
                        message_vi: "Thiếu dấu `}` trước dấu `{` tiếp theo.".to_owned(),
                        fix: Some(SuggestedFix {
                            target: DiagnosticTarget::Text,
                            start: i,
                            end: i,
                            replacement: "}".to_owned(),
                            is_safe: true,
                        }),
                    });
                }
                open_brace = Some(i);
                i += 1;
            }
            b'}' => {
                if let Some(start) = open_brace.take() {
                    let inner = &text[start + 1..i];
                    if inner.trim().is_empty() {
                        out.push(Diagnostic {
                            line_index,
                            column: byte_to_col(text, start),
                            severity: Severity::Warning,
                            code: "W_EMPTY_BLOCK",
                            target: DiagnosticTarget::Text,
                            message_en: "Empty `{}` override block.".to_owned(),
                            message_vi: "Khối thẻ `{}` rỗng.".to_owned(),
                            fix: None,
                        });
                    } else {
                        lint_override_block(line_index, text, inner, start + 1, 0, out);
                    }
                } else {
                    out.push(Diagnostic {
                        line_index,
                        column: byte_to_col(text, i),
                        severity: Severity::Error,
                        code: "E_STRAY_BRACE",
                        target: DiagnosticTarget::Text,
                        message_en: "Stray closing `}` with no matching `{`.".to_owned(),
                        message_vi: "Dư dấu đóng `}` không có `{` tương ứng.".to_owned(),
                        fix: None,
                    });
                }
                i += 1;
            }
            b'$' => {
                let var_start = i + 1;
                let mut var_end = var_start;
                while var_end < len
                    && (bytes[var_end].is_ascii_alphanumeric() || bytes[var_end] == b'_')
                {
                    var_end += 1;
                }
                if var_end > var_start {
                    let name = &text[var_start..var_end];
                    let lower_opt = ascii_lower_stack(name, &mut var_buf);
                    let is_known =
                        lower_opt.is_some_and(|l| KNOWN_INLINE_VARS.binary_search(&l).is_ok());
                    if !is_known {
                        let owned_lower;
                        let query = if let Some(l) = lower_opt {
                            l
                        } else {
                            owned_lower = name.to_ascii_lowercase();
                            owned_lower.as_str()
                        };
                        let suggestion = closest_match(query, KNOWN_INLINE_VARS, 2);
                        let sug_en = suggestion
                            .map_or_else(String::new, |s| format!(" (did you mean `${s}`?)"));
                        let sug_vi =
                            suggestion.map_or_else(String::new, |s| format!(" (ý bạn là `${s}`?)"));
                        out.push(Diagnostic {
                            line_index,
                            column: byte_to_col(text, i),
                            severity: Severity::Warning,
                            code: "W_UNKNOWN_VAR",
                            target: DiagnosticTarget::Text,
                            message_en: format!(
                                "Unknown template inline variable `${name}`{sug_en}"
                            ),
                            message_vi: format!("Biến template không xác định `${name}`{sug_vi}"),
                            fix: suggestion.map(|s| SuggestedFix {
                                target: DiagnosticTarget::Text,
                                start: var_start,
                                end: var_end,
                                replacement: s.to_owned(),
                                is_safe: false,
                            }),
                        });
                    }
                    i = var_end;
                } else {
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }

    if let Some(start) = open_brace {
        out.push(Diagnostic {
            line_index,
            column: byte_to_col(text, start),
            severity: Severity::Error,
            code: "E_UNCLOSED_BRACE",
            target: DiagnosticTarget::Text,
            message_en: "Unclosed `{` override block at end of line.".to_owned(),
            message_vi: "Thiếu dấu đóng `}` ở cuối dòng.".to_owned(),
            fix: bang_start.is_none().then(|| SuggestedFix {
                target: DiagnosticTarget::Text,
                start: len,
                end: len,
                replacement: "}".to_owned(),
                is_safe: true,
            }),
        });
    }
    if let Some(start) = bang_start {
        out.push(Diagnostic {
            line_index,
            column: byte_to_col(text, start),
            severity: Severity::Error,
            code: "E_UNBALANCED_BANG",
            target: DiagnosticTarget::Text,
            message_en: "Unclosed `!` inline Lua expression.".to_owned(),
            message_vi: "Thiếu dấu `!` đóng biểu thức Lua nội tuyến.".to_owned(),
            fix: None,
        });
    }
}

#[allow(clippy::too_many_lines)]
fn lint_override_block(
    line_index: usize,
    full_text: &str,
    inner: &str,
    base_offset: usize,
    depth: u8,
    out: &mut Vec<Diagnostic>,
) {
    let bytes = inner.as_bytes();
    let len = bytes.len();

    // Check missing backslash directly after `{` (e.g. `{fs20}` or `{blur2}`).
    // Skip single-letter ambiguous tags (`a`, `k`, `K`, etc.) so ASS comments like `{a1}` or
    // `{k1}` are never corrupted by `fix_all_safe`.
    if depth == 0 {
        let trimmed_start = bytes
            .iter()
            .position(|b| !b.is_ascii_whitespace())
            .unwrap_or(len);
        if trimmed_start < len && bytes[trimmed_start] != b'\\' && bytes[trimmed_start] != b'!' {
            let rest = &inner[trimmed_start..];
            if let Some(tag_name) = match_known_tag_prefix(rest)
                && tag_name.len() >= 2
            {
                let after_tag = &rest[tag_name.len()..];
                if after_tag.starts_with(|c: char| {
                    c.is_ascii_digit() || c == '(' || c == '-' || c == '&' || c == '$' || c == '!'
                }) {
                    out.push(Diagnostic {
                        line_index,
                        column: byte_to_col(full_text, base_offset + trimmed_start),
                        severity: Severity::Error,
                        code: "E_MISSING_BACKSLASH",
                        target: DiagnosticTarget::Text,
                        message_en: format!("Missing `\\` before tag `{tag_name}`."),
                        message_vi: format!("Thiếu dấu `\\` trước thẻ `{tag_name}`."),
                        fix: Some(SuggestedFix {
                            target: DiagnosticTarget::Text,
                            start: base_offset + trimmed_start,
                            end: base_offset + trimmed_start,
                            replacement: "\\".to_owned(),
                            is_safe: true,
                        }),
                    });
                }
            }
        }
    }

    // Fused single pass for paren balance + `\` tag walking (respecting `!expr!` strings).
    let mut paren_depth = 0i32;
    let mut last_open_paren = 0usize;
    let mut last_open_is_transform = false;
    let mut i = 0usize;
    let mut in_bang = false;

    while i < len {
        let b = bytes[i];
        if in_bang {
            if b == b'!' {
                in_bang = false;
                i += 1;
            } else if is_lua_string_start(bytes, i) {
                i = skip_lua_string(bytes, i);
            } else {
                i += 1;
            }
            continue;
        }
        match b {
            b'!' => {
                in_bang = true;
                i += 1;
            }
            b'(' => {
                if paren_depth == 0 {
                    last_open_paren = i;
                    last_open_is_transform = false;
                }
                paren_depth += 1;
                i += 1;
            }
            b')' => {
                if paren_depth == 0 {
                    out.push(Diagnostic {
                        line_index,
                        column: byte_to_col(full_text, base_offset + i),
                        severity: Severity::Error,
                        code: "E_UNBALANCED_PAREN",
                        target: DiagnosticTarget::Text,
                        message_en: "Stray closing `)` inside override block.".to_owned(),
                        message_vi: "Dư dấu đóng `)` trong khối thẻ override.".to_owned(),
                        fix: None,
                    });
                } else {
                    paren_depth -= 1;
                }
                i += 1;
            }
            b'\\' => {
                if i + 1 < len && bytes[i + 1] == b'\\' {
                    out.push(Diagnostic {
                        line_index,
                        column: byte_to_col(full_text, base_offset + i),
                        severity: Severity::Error,
                        code: "E_DOUBLE_BACKSLASH",
                        target: DiagnosticTarget::Text,
                        message_en: "Doubled backslash `\\\\` before override tag.".to_owned(),
                        message_vi: "Dư dấu gạch chéo ngược kép `\\\\` trước thẻ.".to_owned(),
                        fix: Some(SuggestedFix {
                            target: DiagnosticTarget::Text,
                            start: base_offset + i,
                            end: base_offset + i + 2,
                            replacement: "\\".to_owned(),
                            is_safe: true,
                        }),
                    });
                    i += 2;
                    continue;
                }
                let tag_start = i + 1;
                let rest = &inner[tag_start..];
                if let Some(tag) = match_known_tag_prefix(rest) {
                    let arg_start = tag_start + tag.len();
                    let arg_end = find_tag_arg_end(inner, arg_start);
                    let arg = &inner[arg_start..arg_end];
                    // Update paren_depth for any parens inside `arg` before jumping to `arg_end`.
                    let mut k = arg_start;
                    let mut arg_bang = false;
                    while k < arg_end {
                        if arg_bang {
                            if bytes[k] == b'!' {
                                arg_bang = false;
                            } else if is_lua_string_start(bytes, k) {
                                k = skip_lua_string(bytes, k);
                                continue;
                            }
                            k += 1;
                            continue;
                        }
                        match bytes[k] {
                            b'!' => arg_bang = true,
                            b'(' => {
                                if paren_depth == 0 {
                                    last_open_paren = k;
                                    last_open_is_transform = tag == "t";
                                }
                                paren_depth += 1;
                            }
                            b')' => {
                                if paren_depth == 0 {
                                    out.push(Diagnostic {
                                        line_index,
                                        column: byte_to_col(full_text, base_offset + k),
                                        severity: Severity::Error,
                                        code: "E_UNBALANCED_PAREN",
                                        target: DiagnosticTarget::Text,
                                        message_en: "Stray closing `)` inside override block."
                                            .to_owned(),
                                        message_vi: "Dư dấu đóng `)` trong khối thẻ override."
                                            .to_owned(),
                                        fix: None,
                                    });
                                } else {
                                    paren_depth -= 1;
                                }
                            }
                            _ => {}
                        }
                        k += 1;
                    }
                    lint_known_tag_args(
                        line_index,
                        full_text,
                        tag,
                        arg,
                        base_offset + arg_start,
                        depth,
                        out,
                    );
                    i = arg_end;
                } else {
                    let mut end = tag_start;
                    while end < len && bytes[end].is_ascii_alphabetic() {
                        end += 1;
                    }
                    if end > tag_start {
                        let unknown = &inner[tag_start..end];
                        let suggestion = closest_match(unknown, KNOWN_ASS_TAGS, 2);
                        let sug_en = suggestion
                            .map_or_else(String::new, |s| format!(" (did you mean `\\{s}`?)"));
                        let sug_vi = suggestion
                            .map_or_else(String::new, |s| format!(" (ý bạn là `\\{s}`?)"));
                        out.push(Diagnostic {
                            line_index,
                            column: byte_to_col(full_text, base_offset + i),
                            severity: Severity::Warning,
                            code: "W_UNKNOWN_TAG",
                            target: DiagnosticTarget::Text,
                            message_en: format!("Unknown ASS tag `\\{unknown}`{sug_en}"),
                            message_vi: format!("Thẻ ASS không xác định `\\{unknown}`{sug_vi}"),
                            fix: suggestion.map(|s| SuggestedFix {
                                target: DiagnosticTarget::Text,
                                start: base_offset + tag_start,
                                end: base_offset + end,
                                replacement: s.to_owned(),
                                is_safe: false,
                            }),
                        });
                        i = end;
                    } else {
                        i += 1;
                    }
                }
            }
            _ => i += 1,
        }
    }

    if paren_depth > 0 {
        let safe_fix = (paren_depth == 1).then(|| {
            // Place `)` right before the next `\` after `last_open_paren` (outside `!expr!`)
            // so `{\pos(100,200\blur2}` becomes `{\pos(100,200)\blur2}` instead of swallowing `\blur2`.
            let mut insert_pos = len;
            let mut scan = last_open_paren + 1;
            let mut scan_bang = false;
            while scan < len {
                if scan_bang {
                    if bytes[scan] == b'!' {
                        scan_bang = false;
                    } else if is_lua_string_start(bytes, scan) {
                        scan = skip_lua_string(bytes, scan);
                        continue;
                    }
                    scan += 1;
                    continue;
                }
                if bytes[scan] == b'!' {
                    scan_bang = true;
                } else if bytes[scan] == b'\\' && !last_open_is_transform {
                    insert_pos = scan;
                    while insert_pos > last_open_paren + 1
                        && bytes[insert_pos - 1].is_ascii_whitespace()
                    {
                        insert_pos -= 1;
                    }
                    break;
                }
                scan += 1;
            }
            SuggestedFix {
                target: DiagnosticTarget::Text,
                start: base_offset + insert_pos,
                end: base_offset + insert_pos,
                replacement: ")".to_owned(),
                is_safe: true,
            }
        });
        out.push(Diagnostic {
            line_index,
            column: byte_to_col(full_text, base_offset + last_open_paren),
            severity: Severity::Error,
            code: "E_UNBALANCED_PAREN",
            target: DiagnosticTarget::Text,
            message_en: "Unclosed `(` inside override block.".to_owned(),
            message_vi: "Thiếu dấu đóng `)` trong khối thẻ override.".to_owned(),
            fix: safe_fix,
        });
    }
}

fn find_tag_arg_end(inner: &str, start: usize) -> usize {
    let bytes = inner.as_bytes();
    let len = bytes.len();
    let mut i = start;
    let mut paren = 0i32;
    let mut in_bang = false;
    while i < len {
        if in_bang {
            if bytes[i] == b'!' {
                in_bang = false;
            } else if is_lua_string_start(bytes, i) {
                i = skip_lua_string(bytes, i);
                continue;
            }
            i += 1;
            continue;
        }
        match bytes[i] {
            b'!' => in_bang = true,
            b'(' => paren += 1,
            b')' => paren = (paren - 1).max(0),
            b'\\' if paren == 0 => break,
            _ => {}
        }
        i += 1;
    }
    i
}

fn find_top_level_backslash(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut in_bang = false;
    while i < len {
        if in_bang {
            if bytes[i] == b'!' {
                in_bang = false;
            } else if is_lua_string_start(bytes, i) {
                i = skip_lua_string(bytes, i);
                continue;
            }
            i += 1;
            continue;
        }
        match bytes[i] {
            b'!' => in_bang = true,
            b'\\' => return Some(i),
            _ => {}
        }
        i += 1;
    }
    None
}

#[allow(clippy::too_many_lines)]
fn lint_known_tag_args(
    line_index: usize,
    full_text: &str,
    tag: &str,
    arg: &str,
    arg_offset: usize,
    depth: u8,
    out: &mut Vec<Diagnostic>,
) {
    if matches!(
        tag,
        "fs" | "fscx"
            | "fscy"
            | "fsp"
            | "fr"
            | "frx"
            | "fry"
            | "frz"
            | "fax"
            | "fay"
            | "bord"
            | "xbord"
            | "ybord"
            | "shad"
            | "xshad"
            | "yshad"
            | "be"
            | "blur"
    ) && !arg.contains('$')
        && !arg.contains('!')
    {
        if let Some(comma_pos) = arg.find(',') {
            let before = &arg[..comma_pos];
            let after = &arg[comma_pos + 1..];
            if !before.is_empty()
                && !after.is_empty()
                && before.bytes().all(|b| b.is_ascii_digit() || b == b'-')
                && after.bytes().all(|b| b.is_ascii_digit())
            {
                out.push(Diagnostic {
                    line_index,
                    column: byte_to_col(full_text, arg_offset + comma_pos),
                    severity: Severity::Error,
                    code: "E_COMMA_DECIMAL",
                    target: DiagnosticTarget::Text,
                    message_en: format!("Decimal comma in `\\{tag}{arg}`; ASS requires a dot `.`."),
                    message_vi: format!(
                        "Dùng dấu phẩy thập phân trong `\\{tag}{arg}`; ASS yêu cầu dấu chấm `.`."
                    ),
                    fix: Some(SuggestedFix {
                        target: DiagnosticTarget::Text,
                        start: arg_offset + comma_pos,
                        end: arg_offset + comma_pos + 1,
                        replacement: ".".to_owned(),
                        is_safe: true,
                    }),
                });
                return;
            }
        }
        if !arg.is_empty() && arg.trim().parse::<f64>().is_err() {
            out.push(Diagnostic {
                line_index,
                column: byte_to_col(full_text, arg_offset),
                severity: Severity::Error,
                code: "E_NON_NUMERIC_ARG",
                target: DiagnosticTarget::Text,
                message_en: format!("Tag `\\{tag}` expects a numeric argument, found `{arg}`."),
                message_vi: format!("Thẻ `\\{tag}` yêu cầu tham số số, nhận được `{arg}`."),
                fix: None,
            });
        }
        return;
    }

    if !matches!(
        tag,
        "pos" | "org" | "move" | "fad" | "fade" | "t" | "clip" | "iclip"
    ) {
        return;
    }
    let trimmed = arg.trim();
    if !trimmed.starts_with('(') {
        if !trimmed.starts_with('!') {
            out.push(Diagnostic {
                line_index,
                column: byte_to_col(full_text, arg_offset),
                severity: Severity::Error,
                code: "E_MISSING_PAREN",
                target: DiagnosticTarget::Text,
                message_en: format!(
                    "Tag `\\{tag}` requires arguments enclosed in parentheses `(...)`."
                ),
                message_vi: format!(
                    "Thẻ `\\{tag}` yêu cầu tham số đặt trong cặp ngoặc đơn `(...)`."
                ),
                fix: None,
            });
        }
        return;
    }
    let lead_ws = arg.len() - arg.trim_start().len();
    let inner_offset = arg_offset + lead_ws + 1;
    let inner = if trimmed.ends_with(')') {
        &trimmed[1..trimmed.len() - 1]
    } else if let Some(close_pos) = find_matching_close_paren(trimmed) {
        let trailing = &trimmed[close_pos + 1..];
        if !is_trailing_inline_lua_only(trailing) {
            out.push(Diagnostic {
                line_index,
                column: byte_to_col(full_text, arg_offset + lead_ws + close_pos + 1),
                severity: Severity::Error,
                code: "E_TRAILING_TAG_TEXT",
                target: DiagnosticTarget::Text,
                message_en: format!("Unexpected trailing text after `)` in `\\{tag}`."),
                message_vi: format!("Dư ký tự sau dấu `)` trong thẻ `\\{tag}`."),
                fix: None,
            });
        }
        &trimmed[1..close_pos]
    } else {
        // Unclosed `(` (already reported as `E_UNBALANCED_PAREN` by `lint_override_block`):
        // skip arg validation if it spans into a following `\tag` so safe autofixes stay clean.
        let unclosed_inner = &trimmed[1..];
        if find_top_level_backslash(unclosed_inner).is_some() {
            return;
        }
        unclosed_inner
    };
    let parts_enum = split_top_level_commas(inner);
    let parts = parts_enum.as_slice();

    match tag {
        "pos" | "org" | "fad" => {
            if parts.len() == 2 {
                check_numeric_tuple(line_index, full_text, tag, parts, arg_offset, out);
            } else {
                out.push(Diagnostic {
                    line_index,
                    column: byte_to_col(full_text, arg_offset),
                    severity: Severity::Error,
                    code: "E_TAG_ARG_COUNT",
                    target: DiagnosticTarget::Text,
                    message_en: format!(
                        "`\\{tag}` requires exactly 2 arguments, found {}.",
                        parts.len()
                    ),
                    message_vi: format!("`\\{tag}` cần đúng 2 tham số, hiện có {}.", parts.len()),
                    fix: None,
                });
            }
        }
        "move" => {
            if parts.len() != 4 && parts.len() != 6 {
                out.push(Diagnostic {
                    line_index,
                    column: byte_to_col(full_text, arg_offset),
                    severity: Severity::Error,
                    code: "E_TAG_ARG_COUNT",
                    target: DiagnosticTarget::Text,
                    message_en: format!(
                        "`\\move` requires 4 or 6 arguments, found {}.",
                        parts.len()
                    ),
                    message_vi: format!("`\\move` cần 4 hoặc 6 tham số, hiện có {}.", parts.len()),
                    fix: None,
                });
            } else {
                check_numeric_tuple(line_index, full_text, tag, parts, arg_offset, out);
            }
        }
        "fade" => {
            if parts.len() == 7 {
                check_numeric_tuple(line_index, full_text, tag, parts, arg_offset, out);
            } else {
                out.push(Diagnostic {
                    line_index,
                    column: byte_to_col(full_text, arg_offset),
                    severity: Severity::Error,
                    code: "E_TAG_ARG_COUNT",
                    target: DiagnosticTarget::Text,
                    message_en: format!("`\\fade` requires 7 arguments, found {}.", parts.len()),
                    message_vi: format!("`\\fade` cần 7 tham số, hiện có {}.", parts.len()),
                    fix: None,
                });
            }
        }
        "t" => {
            if let Some(bs_pos) = find_top_level_backslash(inner) {
                let prefix = &inner[..bs_pos];
                let prefix_trim = prefix.trim();
                if !prefix_trim.is_empty() {
                    let prefix_end = prefix.trim_end();
                    let has_comma_sep = prefix_end.ends_with(',');
                    let num_slice = if has_comma_sep {
                        &prefix_end[..prefix_end.len() - 1]
                    } else {
                        prefix_end
                    };
                    let prefix_parts = split_top_level_commas(num_slice);
                    let ps = prefix_parts.as_slice();
                    if ps.len() > 3 {
                        out.push(Diagnostic {
                            line_index,
                            column: byte_to_col(full_text, arg_offset),
                            severity: Severity::Error,
                            code: "E_TAG_ARG_COUNT",
                            target: DiagnosticTarget::Text,
                            message_en: format!(
                                "`\\t` expects at most 3 timing/accel arguments before tags, found {}.",
                                ps.len()
                            ),
                            message_vi: format!(
                                "`\\t` chỉ nhận tối đa 3 tham số thời gian/gia tốc trước thẻ, hiện có {}.",
                                ps.len()
                            ),
                            fix: None,
                        });
                    } else {
                        check_numeric_tuple(line_index, full_text, "t", ps, inner_offset, out);
                        if !has_comma_sep {
                            out.push(Diagnostic {
                                line_index,
                                column: byte_to_col(full_text, inner_offset + prefix_end.len()),
                                severity: Severity::Error,
                                code: "E_MISSING_COMMA",
                                target: DiagnosticTarget::Text,
                                message_en: "Missing `,` before override tags inside `\\t(...)`."
                                    .to_owned(),
                                message_vi: "Thiếu dấu `,` trước thẻ override trong `\\t(...)`."
                                    .to_owned(),
                                fix: None,
                            });
                        }
                    }
                }
                if depth < 2 {
                    lint_override_block(
                        line_index,
                        full_text,
                        &inner[bs_pos..],
                        inner_offset + bs_pos,
                        depth + 1,
                        out,
                    );
                }
            } else if parts.is_empty() || parts.len() > 4 {
                out.push(Diagnostic {
                    line_index,
                    column: byte_to_col(full_text, arg_offset),
                    severity: Severity::Error,
                    code: "E_TAG_ARG_COUNT",
                    target: DiagnosticTarget::Text,
                    message_en: format!("`\\t` expects 1 to 4 arguments, found {}.", parts.len()),
                    message_vi: format!("`\\t` cần từ 1 đến 4 tham số, hiện có {}.", parts.len()),
                    fix: None,
                });
            } else if let Some(&last) = parts.last()
                && !last.contains('!')
                && !last.contains('$')
            {
                out.push(Diagnostic {
                    line_index,
                    column: byte_to_col(full_text, arg_offset),
                    severity: Severity::Warning,
                    code: "W_EMPTY_T",
                    target: DiagnosticTarget::Text,
                    message_en: "`\\t(...)` contains no override tags to animate.".to_owned(),
                    message_vi: "`\\t(...)` không chứa thẻ override nào để tạo chuyển động."
                        .to_owned(),
                    fix: None,
                });
            }
        }
        "clip" | "iclip" => {
            if parts.len() == 4 {
                check_numeric_tuple(line_index, full_text, tag, parts, arg_offset, out);
            } else if parts.len() != 1 && parts.len() != 2 {
                out.push(Diagnostic {
                    line_index,
                    column: byte_to_col(full_text, arg_offset),
                    severity: Severity::Error,
                    code: "E_TAG_ARG_COUNT",
                    target: DiagnosticTarget::Text,
                    message_en: format!(
                        "`\\{tag}` expects 4 coordinates or a vector drawing, found {} arguments.",
                        parts.len()
                    ),
                    message_vi: format!(
                        "`\\{tag}` cần 4 tọa độ hoặc đường vẽ vector, hiện có {} tham số.",
                        parts.len()
                    ),
                    fix: None,
                });
            }
        }
        _ => {}
    }
}

fn find_matching_close_paren(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.first() != Some(&b'(') {
        return None;
    }
    let mut depth = 0usize;
    let mut in_bang = false;
    let mut i = 0usize;
    while i < bytes.len() {
        if in_bang {
            if bytes[i] == b'!' {
                in_bang = false;
            } else if is_lua_string_start(bytes, i) {
                i = skip_lua_string(bytes, i);
                continue;
            }
            i += 1;
            continue;
        }
        match bytes[i] {
            b'!' => in_bang = true,
            b'(' => depth += 1,
            b')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Returns `true` when `tail` after a closed tag `(...)` contains only whitespace and balanced
/// inline `!expr!` Lua blocks (e.g. `\t(...)!(cond) and "\\fad(0,40)" or ""!`).
fn is_trailing_inline_lua_only(tail: &str) -> bool {
    let bytes = tail.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if bytes[i] != b'!' {
            return false;
        }
        i += 1;
        let mut closed = false;
        while i < len {
            if bytes[i] == b'!' {
                i += 1;
                closed = true;
                break;
            }
            if is_lua_string_start(bytes, i) {
                i = skip_lua_string(bytes, i);
                continue;
            }
            i += 1;
        }
        if !closed {
            return false;
        }
    }
    true
}

fn check_numeric_tuple(
    line_index: usize,
    full_text: &str,
    tag: &str,
    parts: &[&str],
    arg_offset: usize,
    out: &mut Vec<Diagnostic>,
) {
    for p in parts {
        let t = p.trim();
        if t.contains('$') || t.contains('!') {
            continue;
        }
        if t.parse::<f64>().is_err() {
            out.push(Diagnostic {
                line_index,
                column: byte_to_col(full_text, arg_offset),
                severity: Severity::Error,
                code: "E_NON_NUMERIC_ARG",
                target: DiagnosticTarget::Text,
                message_en: format!("Non-numeric argument `{t}` in `\\{tag}`."),
                message_vi: format!("Tham số không phải số `{t}` trong `\\{tag}`."),
                fix: None,
            });
        }
    }
}

enum SmallParts<'a> {
    Stack([&'a str; 8], usize),
    Heap(Vec<&'a str>),
}

impl<'a> SmallParts<'a> {
    #[inline]
    fn as_slice(&self) -> &[&'a str] {
        match self {
            Self::Stack(arr, len) => &arr[..*len],
            Self::Heap(v) => v.as_slice(),
        }
    }
}

fn split_top_level_commas(s: &str) -> SmallParts<'_> {
    fn push_part<'a>(
        part: &'a str,
        stack: &mut [&'a str; 8],
        stack_len: &mut usize,
        heap: &mut Option<Vec<&'a str>>,
    ) {
        if let Some(v) = heap {
            v.push(part);
        } else if *stack_len < 8 {
            stack[*stack_len] = part;
            *stack_len += 1;
        } else {
            let mut v = Vec::with_capacity(12);
            v.extend_from_slice(stack);
            v.push(part);
            *heap = Some(v);
        }
    }

    let mut stack = [""; 8];
    let mut stack_len = 0usize;
    let mut heap: Option<Vec<&str>> = None;
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut start = 0usize;
    let mut paren = 0i32;
    let mut in_bang = false;
    let mut i = 0usize;

    while i < len {
        if in_bang {
            if bytes[i] == b'!' {
                in_bang = false;
                i += 1;
            } else if is_lua_string_start(bytes, i) {
                i = skip_lua_string(bytes, i);
            } else {
                i += 1;
            }
            continue;
        }
        match bytes[i] {
            b'!' => in_bang = true,
            b'(' => paren += 1,
            b')' => paren = (paren - 1).max(0),
            b',' if paren == 0 => {
                push_part(&s[start..i], &mut stack, &mut stack_len, &mut heap);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if !s.is_empty() || stack_len > 0 || heap.is_some() {
        push_part(&s[start..], &mut stack, &mut stack_len, &mut heap);
    }
    match heap {
        Some(v) => SmallParts::Heap(v),
        None => SmallParts::Stack(stack, stack_len),
    }
}

// ===========================================================================
// Lua 5.1 / `LuaJIT` syntax & semantic checker (via `full_moon`)
// ===========================================================================

/// Advances past a Lua comment (`--...` or `--[[...]]`) starting at `bytes[i] == b'-'`.
#[inline]
fn skip_lua_comment(bytes: &[u8], i: usize) -> usize {
    let len = bytes.len();
    if i + 1 >= len || bytes[i] != b'-' || bytes[i + 1] != b'-' {
        return i + 1;
    }
    if i + 2 < len && bytes[i + 2] == b'[' {
        let after = skip_lua_string(bytes, i + 2);
        if after > i + 3 {
            return after;
        }
    }
    let mut k = i + 2;
    while k < len && bytes[k] != b'\n' {
        k += 1;
    }
    k
}

#[inline]
fn is_known_inline_var(ident: &str) -> bool {
    let mut buf = [0u8; 32];
    if let Some(lower) = ascii_lower_stack(ident, &mut buf) {
        KNOWN_INLINE_VARS.binary_search(&lower).is_ok()
    } else {
        let owned = ident.to_ascii_lowercase();
        KNOWN_INLINE_VARS.binary_search(&owned.as_str()).is_ok()
    }
}

/// Replaces known inline `$var`s outside string literals and comments with valid Lua
/// identifiers while preserving exact character column offsets for diagnostics.
fn normalize_inline_expr_vars_for_parse(expr: &str) -> String {
    let b = expr.as_bytes();
    let len = b.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;
    let mut last = 0usize;
    while i < len {
        match b[i] {
            b'\'' | b'"' => {
                i = skip_lua_string(b, i);
            }
            b'[' if i + 1 < len && (b[i + 1] == b'[' || b[i + 1] == b'=') => {
                i = skip_lua_string(b, i);
            }
            b'-' if i + 1 < len && b[i + 1] == b'-' => {
                i = skip_lua_comment(b, i);
            }
            b'$' => {
                let mut end = i + 1;
                while end < len && (b[end].is_ascii_alphanumeric() || b[end] == b'_') {
                    end += 1;
                }
                let ident = &expr[i + 1..end];
                if !ident.is_empty() && is_known_inline_var(ident) {
                    out.push_str(&expr[last..i]);
                    if ident.eq_ignore_ascii_case("end") {
                        out.push_str("_end");
                    } else {
                        out.push(' ');
                        out.push_str(ident);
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

type LuaParseError = (usize, usize, String);
type LuaParseCache<'a> = std::collections::HashMap<(&'a str, bool), Vec<LuaParseError>>;

#[cfg(test)]
fn parse_lua_errors(
    code: &str,
    is_inline_expr: bool,
    wrapped_buf: &mut String,
) -> Vec<(usize, String)> {
    parse_lua_errors_with_lines(code, is_inline_expr, wrapped_buf)
        .into_iter()
        .map(|(_, col, msg)| (col, msg))
        .collect()
}

fn parse_lua_errors_with_lines(
    code: &str,
    is_inline_expr: bool,
    wrapped_buf: &mut String,
) -> Vec<LuaParseError> {
    let prefix_len = if is_inline_expr { 8 } else { 0 };
    let input = if is_inline_expr {
        wrapped_buf.clear();
        wrapped_buf.push_str("return (");
        if code.as_bytes().contains(&b'$') {
            wrapped_buf.push_str(&normalize_inline_expr_vars_for_parse(code));
        } else {
            wrapped_buf.push_str(code);
        }
        wrapped_buf.push(')');
        wrapped_buf.as_str()
    } else {
        code
    };
    match lua_guard::safe_full_moon_parse_with_lines(input, prefix_len) {
        Ok(()) => Vec::new(),
        Err(errs) => errs,
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn lint_lua_code<'a, const FAST: bool>(
    line_index: usize,
    full_text: &str,
    code: &'a str,
    base_offset: usize,
    is_inline_expr: bool,
    skip_full_moon: bool,
    user_defined: &HashSet<&str>,
    lua_parse_cache: &mut LuaParseCache<'a>,
    wrapped_buf: &mut String,
    out: &mut Vec<Diagnostic>,
) {
    // 1. Scan for C-style operators (`!=`, `&&`, `||`) and top-level `local` in `code` lines.
    let bytes = code.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut block_depth = 0usize;

    while i < len {
        let b = bytes[i];
        if is_lua_string_start(bytes, i) {
            i = skip_lua_string(bytes, i);
            continue;
        }
        if b == b'-' && i + 1 < len && bytes[i + 1] == b'-' {
            i = skip_lua_comment(bytes, i);
            continue;
        }
        if b.is_ascii_whitespace() || b == b';' {
            i += 1;
            continue;
        }
        if i + 1 < len {
            let pair = &bytes[i..i + 2];
            let (code_id, repl, en, vi) = match pair {
                b"!=" => (
                    "E_LUA_C_NEQ",
                    "~=",
                    "Lua uses `~=` instead of `!=`.",
                    "Lua dùng `~=` thay cho `!=`.",
                ),
                b"&&" => (
                    "E_LUA_C_AND",
                    " and ",
                    "Lua uses `and` instead of `&&`.",
                    "Lua dùng `and` thay cho `&&`.",
                ),
                b"||" => (
                    "E_LUA_C_OR",
                    " or ",
                    "Lua uses `or` instead of `||`.",
                    "Lua dùng `or` thay cho `||`.",
                ),
                _ => ("", "", "", ""),
            };
            if !code_id.is_empty() {
                out.push(Diagnostic {
                    line_index,
                    column: byte_to_col(full_text, base_offset + i),
                    severity: Severity::Error,
                    code: code_id,
                    target: DiagnosticTarget::Text,
                    message_en: en.to_owned(),
                    message_vi: vi.to_owned(),
                    fix: Some(SuggestedFix {
                        target: DiagnosticTarget::Text,
                        start: base_offset + i,
                        end: base_offset + i + 2,
                        replacement: repl.to_owned(),
                        is_safe: true,
                    }),
                });
                i += 2;
                continue;
            }
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let preceded_by_dot = start > 0 && matches!(bytes[start - 1], b'.' | b':');
            let ident = &code[start..i];
            if !is_inline_expr
                && block_depth == 0
                && !preceded_by_dot
                && ident == "local"
                && should_warn_top_level_local(code, i)
            {
                out.push(Diagnostic {
                    line_index,
                    column: byte_to_col(full_text, base_offset + start),
                    severity: Severity::Warning,
                    code: "W_LUA_TOP_LOCAL",
                    target: DiagnosticTarget::Text,
                    message_en: "`local` at top level of a `code` line is not visible to `template` lines.".to_owned(),
                    message_vi: "Khai báo `local` ở đầu dòng `code` sẽ không dùng được trong các dòng `template`.".to_owned(),
                    fix: None,
                });
            }
            // Note: `for` and `while` always pair with `do ... end`, so counting `do` (and NOT
            // `for`/`while`) avoids double-incrementing `block_depth`. `repeat ... until` pairs
            // without `end`.
            if !preceded_by_dot {
                if matches!(ident, "function" | "if" | "do" | "repeat") {
                    block_depth += 1;
                } else if matches!(ident, "end" | "until") {
                    block_depth = block_depth.saturating_sub(1);
                }
            }
            continue;
        }
        i += 1;
    }

    // 2. Real Lua 5.1 syntax parse with `full_moon` (never hidden when `found_c_op` is true).
    if !skip_full_moon {
        let emit_errs = |errs: &[(usize, usize, String)], out: &mut Vec<Diagnostic>| {
            let base_col_offset = if base_offset == 0 {
                0
            } else {
                byte_to_col(full_text, base_offset).saturating_sub(1)
            };
            for (line_no, adj_col, err_msg) in errs {
                let column = if *line_no <= 1 {
                    base_col_offset + *adj_col
                } else {
                    *adj_col
                };
                out.push(Diagnostic {
                    line_index,
                    column,
                    severity: Severity::Error,
                    code: "E_LUA_SYNTAX",
                    target: DiagnosticTarget::Text,
                    message_en: format!("Lua syntax error: {err_msg}"),
                    message_vi: format!("Lỗi cú pháp Lua: {err_msg}"),
                    fix: None,
                });
            }
        };
        if FAST {
            let cached = lua_parse_cache
                .entry((code, is_inline_expr))
                .or_insert_with(|| parse_lua_errors_with_lines(code, is_inline_expr, wrapped_buf));
            emit_errs(cached, out);
        } else {
            let errs = parse_lua_errors_with_lines(code, is_inline_expr, wrapped_buf);
            emit_errs(&errs, out);
        }
    }
    check_unknown_lua_calls(line_index, full_text, code, base_offset, user_defined, out);
}

fn skip_ws_and_lua_comments(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
        } else if bytes[i] == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
            i = skip_lua_comment(bytes, i);
        } else {
            break;
        }
    }
    i
}

/// Returns `true` when a top-level `local` declaration is likely an unintended shadow rather than
/// a `local function` helper or an upvalue captured by a closure/function in the same chunk.
fn should_warn_top_level_local(code: &str, after_local: usize) -> bool {
    let bytes = code.as_bytes();
    let len = bytes.len();
    let mut p = skip_ws_and_lua_comments(bytes, after_local);
    if p >= len || !(bytes[p].is_ascii_alphabetic() || bytes[p] == b'_') {
        return true;
    }
    let first_start = p;
    while p < len && (bytes[p].is_ascii_alphanumeric() || bytes[p] == b'_') {
        p += 1;
    }
    let first_ident = &code[first_start..p];
    if first_ident == "function" {
        return false;
    }

    let mut names: [&str; 8] = [""; 8];
    names[0] = first_ident;
    let mut n_names = 1usize;
    loop {
        p = skip_ws_and_lua_comments(bytes, p);
        if p < len && bytes[p] == b',' {
            p = skip_ws_and_lua_comments(bytes, p + 1);
            if p < len && (bytes[p].is_ascii_alphabetic() || bytes[p] == b'_') {
                let s = p;
                while p < len && (bytes[p].is_ascii_alphanumeric() || bytes[p] == b'_') {
                    p += 1;
                }
                if n_names < names.len() {
                    names[n_names] = &code[s..p];
                    n_names += 1;
                }
                continue;
            }
        }
        break;
    }

    // Scan remaining chunk for any reference to the declared local(s) inside a `function ... end`.
    let mut i = p;
    let mut depth = 0u32;
    let mut fn_mask = 0u64;
    while i < len {
        let b = bytes[i];
        if is_lua_string_start(bytes, i) {
            i = skip_lua_string(bytes, i);
            continue;
        }
        if b == b'-' && i + 1 < len && bytes[i + 1] == b'-' {
            i = skip_lua_comment(bytes, i);
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let preceded_by_dot = start > 0 && matches!(bytes[start - 1], b'.' | b':');
            let ident = &code[start..i];
            if !preceded_by_dot {
                if fn_mask != 0 && names[..n_names].contains(&ident) {
                    return false;
                }
                if ident == "function" {
                    if depth < 64 {
                        fn_mask |= 1u64 << depth;
                    }
                    depth += 1;
                } else if matches!(ident, "if" | "do" | "repeat") {
                    if depth < 64 {
                        fn_mask &= !(1u64 << depth);
                    }
                    depth += 1;
                } else if matches!(ident, "end" | "until") {
                    depth = depth.saturating_sub(1);
                    if depth < 64 {
                        fn_mask &= !(1u64 << depth);
                    }
                }
            }
            continue;
        }
        i += 1;
    }
    true
}

fn collect_defined_functions<'a>(code: &'a str, out: &mut HashSet<&'a str>) {
    let bytes = code.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        let b = bytes[i];
        if is_lua_string_start(bytes, i) {
            i = skip_lua_string(bytes, i);
            continue;
        }
        if b == b'-' && i + 1 < len && bytes[i + 1] == b'-' {
            i = skip_lua_comment(bytes, i);
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let ident = &code[start..i];
            if ident == "function" {
                let mut k = i;
                while k < len && bytes[k].is_ascii_whitespace() {
                    k += 1;
                }
                if k < len && (bytes[k].is_ascii_alphabetic() || bytes[k] == b'_') {
                    let fn_start = k;
                    while k < len && (bytes[k].is_ascii_alphanumeric() || bytes[k] == b'_') {
                        k += 1;
                    }
                    out.insert(&code[fn_start..k]);
                    i = k;
                }
            } else {
                // Check `ident = ...` or `ident, ident2, ... = ...` (single or multi-target
                // assignment, global or local closure).
                let mut k = i;
                while k < len && bytes[k].is_ascii_whitespace() {
                    k += 1;
                }
                if k < len && bytes[k] == b'=' && (k + 1 >= len || bytes[k + 1] != b'=') {
                    out.insert(ident);
                } else if k < len && bytes[k] == b',' {
                    // Look ahead across `, ident` chains without allocating; commit all LHS
                    // targets only if the chain terminates at a single `=`.
                    let comma_start = k;
                    let mut valid_chain = true;
                    while k < len && bytes[k] == b',' {
                        k += 1;
                        while k < len && bytes[k].is_ascii_whitespace() {
                            k += 1;
                        }
                        if k < len && (bytes[k].is_ascii_alphabetic() || bytes[k] == b'_') {
                            while k < len && (bytes[k].is_ascii_alphanumeric() || bytes[k] == b'_')
                            {
                                k += 1;
                            }
                            while k < len && bytes[k].is_ascii_whitespace() {
                                k += 1;
                            }
                        } else {
                            valid_chain = false;
                            break;
                        }
                    }
                    if valid_chain
                        && k < len
                        && bytes[k] == b'='
                        && (k + 1 >= len || bytes[k + 1] != b'=')
                    {
                        out.insert(ident);
                        let mut p = comma_start;
                        while p < k {
                            if bytes[p] == b',' {
                                p += 1;
                                while p < k && bytes[p].is_ascii_whitespace() {
                                    p += 1;
                                }
                                let s2 = p;
                                while p < k
                                    && (bytes[p].is_ascii_alphanumeric() || bytes[p] == b'_')
                                {
                                    p += 1;
                                }
                                if p > s2 {
                                    out.insert(&code[s2..p]);
                                }
                            } else {
                                p += 1;
                            }
                        }
                        i = k + 1;
                    }
                }
            }
            continue;
        }
        i += 1;
    }
}

#[allow(clippy::too_many_lines)]
fn check_unknown_lua_calls(
    line_index: usize,
    full_text: &str,
    code: &str,
    base_offset: usize,
    user_defined: &HashSet<&str>,
    out: &mut Vec<Diagnostic>,
) {
    let bytes = code.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut local_names: Vec<&str> = Vec::new();
    let mut after_local = false;
    let mut after_for = false;
    let mut in_params = false;

    while i < len {
        let b = bytes[i];
        if is_lua_string_start(bytes, i) {
            i = skip_lua_string(bytes, i);
            after_local = false;
            after_for = false;
            continue;
        }
        if b == b'-' && i + 1 < len && bytes[i + 1] == b'-' {
            i = skip_lua_comment(bytes, i);
            continue;
        }
        if b == b')' && in_params {
            in_params = false;
            i += 1;
            continue;
        }
        if b == b';' || b == b'\n' || b == b'=' {
            after_local = false;
            after_for = false;
            i += 1;
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let ident = &code[start..i];
            if ident == "local" {
                after_local = true;
                continue;
            }
            if ident == "for" {
                after_for = true;
                continue;
            }
            if matches!(ident, "in" | "do") {
                after_for = false;
                continue;
            }
            if ident == "function" {
                after_local = false;
                after_for = false;
                // Skip optional function name and enter parameter list if `(` follows.
                let mut k = i;
                while k < len && bytes[k].is_ascii_whitespace() {
                    k += 1;
                }
                if k < len && (bytes[k].is_ascii_alphabetic() || bytes[k] == b'_') {
                    let fn_start = k;
                    while k < len && (bytes[k].is_ascii_alphanumeric() || bytes[k] == b'_') {
                        k += 1;
                    }
                    local_names.push(&code[fn_start..k]);
                    while k < len && bytes[k].is_ascii_whitespace() {
                        k += 1;
                    }
                }
                if k < len && bytes[k] == b'(' {
                    in_params = true;
                    i = k + 1;
                }
                continue;
            }
            if in_params || after_local || after_for {
                local_names.push(ident);
                continue;
            }

            // Skip member accesses `.foo(` or `:foo(`.
            let prev_non_ws = bytes[..start]
                .iter()
                .rposition(|c| !c.is_ascii_whitespace())
                .map(|p| bytes[p]);
            if matches!(prev_non_ws, Some(b'.' | b':')) {
                continue;
            }
            let next_non_ws = bytes[i..]
                .iter()
                .position(|c| !c.is_ascii_whitespace())
                .map(|p| bytes[i + p]);
            if next_non_ws == Some(b'(')
                && !matches!(
                    ident,
                    "if" | "elseif"
                        | "while"
                        | "until"
                        | "return"
                        | "not"
                        | "and"
                        | "or"
                        | "function"
                )
                && !KNOWN_LUA_GLOBALS.contains(&ident)
                && !user_defined.contains(ident)
                && !local_names.contains(&ident)
            {
                let suggestion = closest_match(ident, KNOWN_LUA_GLOBALS, 2);
                let sug_en =
                    suggestion.map_or_else(String::new, |s| format!(" (did you mean `{s}`?)"));
                let sug_vi = suggestion.map_or_else(String::new, |s| format!(" (ý bạn là `{s}`?)"));
                out.push(Diagnostic {
                    line_index,
                    column: byte_to_col(full_text, base_offset + start),
                    severity: Severity::Warning,
                    code: "W_LUA_UNKNOWN_FN",
                    target: DiagnosticTarget::Text,
                    message_en: format!("Call to unknown Lua function `{ident}`{sug_en}"),
                    message_vi: format!("Gọi hàm Lua không xác định `{ident}`{sug_vi}"),
                    fix: None,
                });
            }
            continue;
        }
        i += 1;
    }
}

// ===========================================================================
// Karaoke `\k` line checker
// ===========================================================================

#[cold]
#[inline(never)]
fn handle_nonfast_kara_tag(
    line_index: usize,
    text: &str,
    bytes: &[u8],
    open_pos: usize,
    tag_pos: usize,
    scan: &mut usize,
    out: &mut Vec<Diagnostic>,
) -> bool {
    let len = bytes.len();
    let mut close_probe = *scan;
    while close_probe < len && bytes[close_probe] != b'}' {
        close_probe += 1;
    }
    if close_probe == len {
        out.push(Diagnostic {
            line_index,
            column: byte_to_col(text, open_pos),
            severity: Severity::Error,
            code: "E_KARA_UNCLOSED_BRACE",
            target: DiagnosticTarget::Text,
            message_en: "Unclosed `{` in karaoke line.".to_owned(),
            message_vi: "Thiếu dấu `}` trong dòng karaoke.".to_owned(),
            fix: None,
        });
        return false;
    }

    let mut arg_end = *scan;
    while arg_end < close_probe && bytes[arg_end] != b'\\' {
        arg_end += 1;
    }
    let mut arg_start = tag_pos + 2;
    if bytes[tag_pos + 1] == b'k'
        && arg_start < arg_end
        && matches!(bytes[arg_start], b'f' | b'o' | b't')
    {
        arg_start += 1;
    }
    let arg = text[arg_start..arg_end].trim();
    if arg.is_empty() || !matches!(arg.parse::<i64>(), Ok(val) if val >= 0) {
        out.push(Diagnostic {
            line_index,
            column: byte_to_col(text, tag_pos),
            severity: Severity::Error,
            code: "E_KARA_BAD_K",
            target: DiagnosticTarget::Text,
            message_en: format!("Invalid karaoke duration `\\k` argument `{arg}`."),
            message_vi: format!("Thời lượng karaoke `\\k` không hợp lệ: `{arg}`."),
            fix: None,
        });
    }
    *scan = arg_end;
    true
}

fn lint_dialogue_karaoke(line_index: usize, text: &str, out: &mut Vec<Diagnostic>) {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut saw_karaoke = false;
    let mut pos = 0usize;

    while pos < len {
        while pos < len && bytes[pos] != b'{' {
            pos += 1;
        }
        if pos >= len {
            return;
        }
        let open_pos = pos;
        pos += 1;
        let mut closed = false;
        while pos < len {
            let byte = bytes[pos];
            if byte == b'}' {
                pos += 1;
                closed = true;
                break;
            }
            if byte == b'\\' && pos + 1 < len && matches!(bytes[pos + 1], b'k' | b'K') {
                saw_karaoke = true;
                let tag_pos = pos;
                let mut scan = pos + 2;
                if bytes[pos + 1] == b'k' && scan < len && matches!(bytes[scan], b'f' | b'o' | b't')
                {
                    scan += 1;
                }
                while scan < len && bytes[scan].is_ascii_whitespace() {
                    scan += 1;
                }
                let digit_start = scan;
                while scan < len && bytes[scan].is_ascii_digit() {
                    scan += 1;
                }
                let digits = scan - digit_start;
                while scan < len && bytes[scan].is_ascii_whitespace() {
                    scan += 1;
                }
                let at_tag_end = scan == len || matches!(bytes[scan], b'\\' | b'}');
                if (digits == 0 || digits > 18 || !at_tag_end)
                    && !handle_nonfast_kara_tag(
                        line_index, text, bytes, open_pos, tag_pos, &mut scan, out,
                    )
                {
                    return;
                }
                pos = scan;
                continue;
            }
            pos += 1;
        }
        if !closed {
            if saw_karaoke {
                out.push(Diagnostic {
                    line_index,
                    column: byte_to_col(text, open_pos),
                    severity: Severity::Error,
                    code: "E_KARA_UNCLOSED_BRACE",
                    target: DiagnosticTarget::Text,
                    message_en: "Unclosed `{` in karaoke line.".to_owned(),
                    message_vi: "Thiếu dấu `}` trong dòng karaoke.".to_owned(),
                    fix: None,
                });
            }
            return;
        }
    }
}

// ===========================================================================
// Helpers: first-byte dispatch tag matcher & bounded Levenshtein closest match
// ===========================================================================

#[inline]
fn match_known_tag_prefix(s: &str) -> Option<&'static str> {
    let first = *s.as_bytes().first()?;
    let candidates: &[&'static str] = match first {
        b'1' => &["1vc", "1va", "1a", "1c"],
        b'2' => &["2vc", "2va", "2a", "2c"],
        b'3' => &["3vc", "3va", "3a", "3c"],
        b'4' => &["4vc", "4va", "4a", "4c"],
        b'a' => &["alpha", "an", "a"],
        b'b' => &["bord", "blur", "be", "b"],
        b'c' => &["clip", "c"],
        b'f' => &[
            "fade", "fad", "fscx", "fscy", "fsp", "frx", "fry", "frz", "fr", "fax", "fay", "fn",
            "fs", "fe",
        ],
        b'i' => &["iclip", "i"],
        b'k' => &["kf", "ko", "kt", "k"],
        b'K' => &["K"],
        b'm' => &["move"],
        b'o' => &["org"],
        b'p' => &["pbo", "pos", "p"],
        b'q' => &["q"],
        b'r' => &["r"],
        b's' => &["shad", "s"],
        b't' => &["t"],
        b'u' => &["u"],
        b'x' => &["xbord", "xshad"],
        b'y' => &["ybord", "yshad"],
        _ => return None,
    };

    for &tag in candidates {
        if s.starts_with(tag) {
            if tag == "fn" || tag == "r" {
                return Some(tag);
            }
            let next = s.as_bytes().get(tag.len()).copied();
            if next.is_none_or(|b| !b.is_ascii_alphabetic()) {
                return Some(tag);
            }
        }
    }
    None
}

/// Returns the unique closest match in `candidates` within Levenshtein distance `<= max_dist`.
fn closest_match(
    query: &str,
    candidates: &[&'static str],
    max_dist: usize,
) -> Option<&'static str> {
    let mut best: Option<&'static str> = None;
    let mut best_d = max_dist + 1;
    let mut ties = 0usize;
    for &cand in candidates {
        let d = levenshtein(query, cand);
        if d < best_d {
            best_d = d;
            best = Some(cand);
            ties = 1;
        } else if d == best_d {
            ties += 1;
        }
    }
    if best_d <= max_dist && ties == 1 {
        best
    } else {
        None
    }
}

#[cold]
#[inline]
fn byte_to_col(src: &str, byte_pos: usize) -> usize {
    let mut pos = byte_pos.min(src.len());
    while pos > 0 && !src.is_char_boundary(pos) {
        pos -= 1;
    }
    let line_start = src[..pos].rfind('\n').map_or(0, |p| p + 1);
    let line_slice = &src[line_start..pos];
    if line_slice.is_ascii() {
        line_slice.len() + 1
    } else {
        1 + line_slice.chars().count()
    }
}

fn levenshtein(a: &str, b: &str) -> usize {
    let a = a.as_bytes();
    let b = b.as_bytes();
    if a.len().abs_diff(b.len()) > 3 {
        return 4;
    }
    let mut prev: [usize; 32] = [0; 32];
    let mut cur: [usize; 32] = [0; 32];
    let n = b.len().min(31);
    for (j, slot) in prev.iter_mut().enumerate().take(n + 1) {
        *slot = j;
    }
    for (i, &ca) in a.iter().take(31).enumerate() {
        cur[0] = i + 1;
        for (j, &cb) in b.iter().take(n).enumerate() {
            let cost = usize::from(ca != cb);
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
        }
        prev[..=n].copy_from_slice(&cur[..=n]);
    }
    prev[n]
}

#[cfg(test)]
mod tests {
    use super::*;
    use ass_core::parse_ass;
    use std::fmt::Write as _;

    fn script_from_events(events: &[(&str, &str, &str)]) -> ScriptFile {
        let mut s = String::from(
            "[Script Info]\nPlayResX: 1920\nPlayResY: 1080\n\n\
             [V4+ Styles]\n\
             Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
             Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
             [Events]\n\
             Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
        );
        for (kind, effect, text) in events {
            let _ = writeln!(
                s,
                "{kind}: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,{effect},{text}"
            );
        }
        parse_ass(&s).value
    }

    fn lint_script_plain(script: &ScriptFile) -> Vec<Diagnostic> {
        let mut out = Vec::new();
        lint_script_into_impl::<false>(script, &mut out);
        out
    }

    #[test]
    fn valid_templates_produce_zero_diagnostics() {
        let script = script_from_events(&[
            ("Comment", "code once", "function ease(t) return t * t end"),
            (
                "Comment",
                "template syl noblank",
                r"{\an5\pos($scenter,$smiddle)\fad(100,150)\t($start,$end,\fscx120\fscy120\blur2)}!ease(0.5)!",
            ),
            (
                "Comment",
                "template line all",
                r"{\pos($center,$middle)\clip(0,0,1920,1080)\fade(255,0,255,0,200,800,1000)}",
            ),
            ("Comment", "mixin syl", r"{\be1\bord2\shad1\c&H00FFFF&}"),
            ("Dialogue", "karaoke", r"{\k25}Ka{\kf30}ra{\ko20}o{\K15}ke"),
        ]);
        let diags = lint_script(&script);
        assert!(diags.is_empty(), "expected 0 diagnostics, got: {diags:#?}");
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn corpus_of_44_broken_templates_diagnostics_safe_fixes_and_idempotence() {
        let broken: &[(&str, &str, &str, &str)] = &[
            (
                "Comment",
                "template syl",
                r"{\pos(100,200)",
                "E_UNCLOSED_BRACE",
            ),
            (
                "Comment",
                "template syl",
                r"{\pos(100,200)}text}",
                "E_STRAY_BRACE",
            ),
            (
                "Comment",
                "template syl",
                r"{\pos(100,200{\blur2}",
                "E_UNCLOSED_BRACE",
            ),
            (
                "Comment",
                "template syl",
                r"{\pos(100,200}",
                "E_UNBALANCED_PAREN",
            ),
            (
                "Comment",
                "template syl",
                r"{\pos(100,200))}",
                "E_UNBALANCED_PAREN",
            ),
            ("Comment", "template syl", r"{\\fs30}", "E_DOUBLE_BACKSLASH"),
            (
                "Comment",
                "template syl",
                r"{\\blur3}",
                "E_DOUBLE_BACKSLASH",
            ),
            ("Comment", "template syl", r"{fs30}", "E_MISSING_BACKSLASH"),
            ("Comment", "template syl", r"{blur2}", "E_MISSING_BACKSLASH"),
            ("Comment", "template syl", r"{\fs20,5}", "E_COMMA_DECIMAL"),
            ("Comment", "template syl", r"{\blur1,25}", "E_COMMA_DECIMAL"),
            (
                "Comment",
                "template syl",
                r"{\fscx120,5}",
                "E_COMMA_DECIMAL",
            ),
            ("Comment", "template syl", r"{\bord2,5}", "E_COMMA_DECIMAL"),
            ("Comment", "template syl", r"{\fs20px}", "E_NON_NUMERIC_ARG"),
            ("Comment", "template syl", r"{\pos(100)}", "E_TAG_ARG_COUNT"),
            (
                "Comment",
                "template syl",
                r"{\pos(100,200,300)}",
                "E_TAG_ARG_COUNT",
            ),
            ("Comment", "template syl", r"{\org(100)}", "E_TAG_ARG_COUNT"),
            ("Comment", "template syl", r"{\fad(100)}", "E_TAG_ARG_COUNT"),
            (
                "Comment",
                "template syl",
                r"{\move(0,0,100)}",
                "E_TAG_ARG_COUNT",
            ),
            (
                "Comment",
                "template syl",
                r"{\move(0,0,100,100,50)}",
                "E_TAG_ARG_COUNT",
            ),
            (
                "Comment",
                "template syl",
                r"{\fade(255,0,255,0,100)}",
                "E_TAG_ARG_COUNT",
            ),
            (
                "Comment",
                "template syl",
                r"{\clip(0,0,100)}",
                "E_TAG_ARG_COUNT",
            ),
            (
                "Comment",
                "template syl",
                r"{\pos(100,foo)}",
                "E_NON_NUMERIC_ARG",
            ),
            ("Comment", "template syl", r"{\t(0,500)}", "W_EMPTY_T"),
            (
                "Comment",
                "template syl",
                r"{\t(0,1,2,3,4)}",
                "E_TAG_ARG_COUNT",
            ),
            ("Comment", "template syl", r"{}", "W_EMPTY_BLOCK"),
            ("Comment", "template syl", r"{\blru2}", "W_UNKNOWN_TAG"),
            ("Comment", "template syl", r"{\fscz100}", "W_UNKNOWN_TAG"),
            (
                "Comment",
                "template syl",
                r"{\pos($scentr,$smiddle)}",
                "W_UNKNOWN_VAR",
            ),
            (
                "Comment",
                "template syl",
                r"{\t($strt,$end,\blur2)}",
                "W_UNKNOWN_VAR",
            ),
            (
                "Comment",
                "template syl",
                r"{\pos(!100 + 20,200)}",
                "E_UNBALANCED_BANG",
            ),
            (
                "Comment",
                "template syl",
                r"{\pos(!!,200)}",
                "W_EMPTY_INLINE_LUA",
            ),
            ("Comment", "template sly", r"{\blur2}", "E_UNKNOWN_MODIFIER"),
            (
                "Comment",
                "template syl notex",
                r"{\blur2}",
                "E_UNKNOWN_MODIFIER",
            ),
            (
                "Comment",
                "template syl keeptag",
                r"{\blur2}",
                "E_UNKNOWN_MODIFIER",
            ),
            (
                "Comment",
                "template once syl",
                r"{\blur2}",
                "W_CONFLICT_MODS",
            ),
            ("Comment", "code once notext", "x = 1", "W_CONFLICT_MODS"),
            (
                "Comment",
                "code syl",
                "if x != 0 then y = 1 end",
                "E_LUA_C_NEQ",
            ),
            (
                "Comment",
                "code syl",
                "if a && b then y = 1 end",
                "E_LUA_C_AND",
            ),
            (
                "Comment",
                "code syl",
                "if a || b then y = 1 end",
                "E_LUA_C_OR",
            ),
            (
                "Comment",
                "code once",
                "local helper = 10",
                "W_LUA_TOP_LOCAL",
            ),
            (
                "Comment",
                "code syl",
                "if x == 1 then y = 2",
                "E_LUA_SYNTAX",
            ),
            (
                "Comment",
                "code syl",
                "x = nonExistentFunc(1)",
                "W_LUA_UNKNOWN_FN",
            ),
            (
                "Dialogue",
                "karaoke",
                r"{\k-10}Bad{\k}Empty",
                "E_KARA_BAD_K",
            ),
        ];
        assert!(broken.len() >= 44);

        let ev_tuples: Vec<(&str, &str, &str)> =
            broken.iter().map(|&(k, e, t, _)| (k, e, t)).collect();
        let mut script = script_from_events(&ev_tuples);
        let diags = lint_script(&script);
        assert_eq!(
            diags,
            lint_script_plain(&script),
            "batched/cached fast path must equal plain path on corpus"
        );

        for (idx, &(_, _, _, expected_code)) in broken.iter().enumerate() {
            assert!(
                diags
                    .iter()
                    .any(|d| d.line_index == idx && d.code == expected_code),
                "line {idx} missing expected diagnostic {expected_code}; got: {:?}",
                diags
                    .iter()
                    .filter(|d| d.line_index == idx)
                    .collect::<Vec<_>>()
            );
        }

        let first = fix_all_safe(&script);
        assert!(
            first.fixed_lines >= 14,
            "expected >= 14 safely fixed lines, got {}",
            first.fixed_lines
        );
        first.command.apply(&mut script).expect("apply safe fixes");

        let last_idx = broken.len() - 1;
        assert_eq!(
            script
                .events_section()
                .unwrap()
                .get_event(last_idx)
                .unwrap()
                .text(),
            r"{\k-10}Bad{\k}Empty"
        );

        let second = fix_all_safe(&script);
        assert_eq!(
            second.fixed_lines, 0,
            "fix_all_safe must be idempotent, second pass changed: {:?}",
            second.diffs
        );
    }

    #[test]
    fn parity_fixes_fn_r_char_notext_lua_comments_paren_fix_and_loop_arg() {
        // Valid cases that must produce 0 diagnostics:
        // - \fnArial and \rDefault
        // - template char notext
        // - $resx, $resy, $margin_l
        // - !expr! with "!" inside string literal
        // - Lua -- comment with !=, [[ != ]], function\tmyfn, local closure & param call
        let clean = script_from_events(&[
            (
                "Comment",
                "code once",
                "function\tmyfn(cb) return cb() end -- x != 1\nlocal s = [[a != b]]",
            ),
            (
                "Comment",
                "template char notext",
                r#"{\fnArial\rDefault\pos($resx,$resy)\bord$margin_l}!"hi!"!"#,
            ),
            (
                "Comment",
                "template syl",
                r"!myfn(function() return 1 end)!",
            ),
        ]);
        let clean_diags = lint_script(&clean);
        assert!(
            clean_diags.is_empty(),
            "expected 0 diagnostics, got: {clean_diags:#?}"
        );

        // Broken cases:
        // - E_UNBALANCED_PAREN safe fix before `\blur2`
        // - E_INVALID_MOD_ARG on `loop abc`
        // - W_LUA_TOP_LOCAL on `x = 1; local y = 2`
        // - E_COMMA_DECIMAL inside `\t(0,500,\blur1,5)`
        // - ASS comment `{a1}` not flagged as E_MISSING_BACKSLASH
        let mut dirty = script_from_events(&[
            ("Comment", "template syl", r"{\pos(100,200\blur2}"),
            ("Comment", "template syl loop abc", r"{\blur2}"),
            ("Comment", "code syl", "x = 1; local y = 2"),
            ("Comment", "template syl", r"{\t(0,500,\blur1,5)}"),
            ("Comment", "template syl", r"{a1}{\blur2}"),
        ]);
        let diags = lint_script(&dirty);
        assert!(
            diags
                .iter()
                .any(|d| d.line_index == 0 && d.code == "E_UNBALANCED_PAREN")
        );
        assert!(
            diags
                .iter()
                .any(|d| d.line_index == 1 && d.code == "E_INVALID_MOD_ARG")
        );
        assert!(
            diags
                .iter()
                .any(|d| d.line_index == 2 && d.code == "W_LUA_TOP_LOCAL")
        );
        assert!(
            diags
                .iter()
                .any(|d| d.line_index == 3 && d.code == "E_COMMA_DECIMAL")
        );
        assert!(
            !diags
                .iter()
                .any(|d| d.line_index == 4 && d.code == "E_MISSING_BACKSLASH")
        );

        let fixed = fix_all_safe(&dirty);
        fixed.command.apply(&mut dirty).unwrap();
        let after0 = dirty.events_section().unwrap().get_event(0).unwrap().text();
        assert_eq!(after0, r"{\pos(100,200)\blur2}");
    }

    #[test]
    fn split_line_lua_syntax_inline_vars_block_depth_and_trailing_fx_arg() {
        // 1. Split-across-line Lua syntax errors must not cancel out in batch_lua_ok.
        let split = script_from_events(&[
            ("Comment", "code once", "function broken()"),
            ("Comment", "code once", "end"),
        ]);
        let split_diags = lint_script(&split);
        assert!(
            split_diags
                .iter()
                .any(|d| d.line_index == 0 && d.code == "E_LUA_SYNTAX"),
            "line 0 unclosed function must be flagged: {split_diags:?}"
        );
        assert!(
            split_diags
                .iter()
                .any(|d| d.line_index == 1 && d.code == "E_LUA_SYNTAX"),
            "line 1 stray end must be flagged: {split_diags:?}"
        );

        // 2. Inline !$ci!, !$cn!, !$j!, !$maxj! must not trigger false E_LUA_SYNTAX.
        let inline_vars = script_from_events(&[(
            "Comment",
            "template char loop 3",
            r"{\bord!$ci * 2!\blur!$j + $maxj - $cn!}",
        )]);
        let iv_diags = lint_script(&inline_vars);
        assert!(
            iv_diags.is_empty(),
            "valid inline $ci/$j/$maxj/$cn expressions must not fail lint: {iv_diags:#?}"
        );

        // 3. `for ... do ... end` and `repeat ... until` must return block_depth to 0 so a
        //    subsequent top-level `local` still triggers W_LUA_TOP_LOCAL.
        let depth_script = script_from_events(&[
            (
                "Comment",
                "code syl",
                "for k = 1, 3 do x = k end; local leaked = 1",
            ),
            (
                "Comment",
                "code syl",
                "repeat x = x + 1 until x > 5; local leaked2 = 2",
            ),
        ]);
        let depth_diags = lint_script(&depth_script);
        assert!(
            depth_diags
                .iter()
                .any(|d| d.line_index == 0 && d.code == "W_LUA_TOP_LOCAL"),
            "expected W_LUA_TOP_LOCAL after for..do..end: {depth_diags:?}"
        );
        assert!(
            depth_diags
                .iter()
                .any(|d| d.line_index == 1 && d.code == "W_LUA_TOP_LOCAL"),
            "expected W_LUA_TOP_LOCAL after repeat..until: {depth_diags:?}"
        );

        // 4. Trailing `fx` / `fxgroup` without an argument must emit E_INVALID_MOD_ARG.
        let trailing = script_from_events(&[
            ("Comment", "template syl fx", r"{\b1}"),
            ("Comment", "template syl fxgroup", r"{\i1}"),
        ]);
        let tr_diags = lint_script(&trailing);
        assert!(
            tr_diags
                .iter()
                .any(|d| d.line_index == 0 && d.code == "E_INVALID_MOD_ARG"),
            "missing fx arg must emit E_INVALID_MOD_ARG: {tr_diags:?}"
        );
        assert!(
            tr_diags
                .iter()
                .any(|d| d.line_index == 1 && d.code == "E_INVALID_MOD_ARG"),
            "missing fxgroup arg must emit E_INVALID_MOD_ARG: {tr_diags:?}"
        );
    }

    #[test]
    fn fast_path_batch_and_cache_match_plain_path_across_edge_cases() {
        let cases: &[Vec<(&str, &str, &str)>] = &[
            // 1. Multiple `return` code lines + normal code lines (function-wrapped batching).
            vec![
                ("Comment", "code once", "return 1"),
                ("Comment", "code syl", "x = 2; return x"),
                ("Comment", "code syl", "y = 3"),
            ],
            // 2. Syntax error in one statement must not mask syntax error in another.
            vec![
                ("Comment", "code once", "a = 1 +"),
                ("Comment", "code once", "b = 2"),
                ("Comment", "code once", "c = (1 + 2"),
                ("Comment", "code once", "a = 1 +"), // duplicate broken line tests parse cache
            ],
            // 3. Multiline strings & comments `--[[ ... ]]` and `[=[ ... ]=]`.
            vec![
                (
                    "Comment",
                    "code once",
                    "s = [[hello\nworld]] --[[ comment ]]",
                ),
                ("Comment", "code once", "t = [=[a != b]=]"),
                ("Comment", "code once", "u = [[unclosed"),
            ],
            // 4. Top-level `local` without semicolon (`x = 1 local y = 2`).
            vec![("Comment", "code syl", "x = 1 local y = 2")],
            // 5. Inline `!expr!` with `!` and `,` inside Lua strings inside `\pos(...)`.
            vec![
                (
                    "Comment",
                    "template syl",
                    r#"{\pos(!("1,2!")!, !([[3,4!]])!)}"#,
                ),
                (
                    "Comment",
                    "template syl",
                    r#"{\pos(!("1,2!")!, !([[3,4!]])!)}"#,
                ),
            ],
            // 6. Uppercase `\Kf50` is invalid karaoke tag; lowercase `\kf50` is valid.
            vec![("Dialogue", "karaoke", r"{\Kf50}bad{\kf50}ok")],
        ];

        for (case_idx, evs) in cases.iter().enumerate() {
            let script = script_from_events(evs);
            let fast = lint_script(&script);
            let plain = lint_script_plain(&script);
            assert_eq!(
                fast, plain,
                "case {case_idx}: fast path diverged from plain path"
            );
        }

        // Verify specific targeted diagnostics:
        // Case 0: valid `return` lines produce 0 diagnostics.
        assert_eq!(
            lint_script(&script_from_events(&cases[0])),
            [] as [Diagnostic; 0]
        );
        // Case 3: `x = 1 local y = 2` flags W_LUA_TOP_LOCAL.
        assert!(
            lint_script(&script_from_events(&cases[3]))
                .iter()
                .any(|d| d.code == "W_LUA_TOP_LOCAL")
        );
        // Case 4: `!` and `,` inside Lua string literals in `\pos(...)` produce 0 diagnostics.
        assert_eq!(
            lint_script(&script_from_events(&cases[4])),
            [] as [Diagnostic; 0]
        );
        // Case 5: `\Kf50` flags E_KARA_BAD_K.
        assert!(
            lint_script(&script_from_events(&cases[5]))
                .iter()
                .any(|d| d.code == "E_KARA_BAD_K")
        );
    }

    #[test]
    fn newly_supported_constructs_and_vsfiltermod_produce_zero_false_positives() {
        let script = script_from_events(&[
            (
                "Comment",
                "code once",
                r#"require("Yutils"); include("utils.lua"); recall.time = 0; do local u = _G.unicode.len("a"); local w, h = _G.aegisub.video_size(); _G.aegisub.debug.out(2, "ok %d", 1) end"#,
            ),
            ("Comment", "code syl", "fxgroup.first_syl = (syl.i == 1)"),
            (
                "Comment",
                "template char fxgroup first_syl",
                r"{\an5\pos($left,$y)\1vc(&HFF0000&,&H00FF00&,&H0000FF&,&HFFFFFF&)\1va(&H00&,&H10&,&H20&,&H30&)}!retime('line')!",
            ),
            (
                "Comment",
                "template furi noblank",
                r"{\an5\pos($fleft,$fmiddle)\2vc(&HFF&,&H00&,&HFF&,&H00&)\t(0,100,\1vc(&H00&,&HFF&,&H00&,&HFF&))}!Yutils.shape.move('m 0 0 l 10 0', 1, 2)!",
            ),
            (
                "Comment",
                "template syl",
                r"{\bord!utils.interpolate(0.5, 1, 5)!}!char.i!",
            ),
            // Literal `\k` outside `{...}` in a regular dialogue line must not trigger karaoke errors.
            ("Dialogue", "", r"path C:\karaoke\test"),
            ("Dialogue", "", r"{\i1}ok{\b0} path C:\karaoke\test"),
            ("Dialogue", "karaoke", r"{\k50}漢字|かんじ"),
        ]);
        let diags = lint_script(&script);
        let plain = lint_script_plain(&script);
        assert_eq!(diags, plain);
        assert_eq!(
            diags,
            [] as [Diagnostic; 0],
            "unexpected doctor diagnostics: {diags:?}"
        );

        let edge_kara = script_from_events(&[
            ("Dialogue", "karaoke", r"{\k20}ok {unclosed"),
            ("Dialogue", "karaoke", r"{\\k}"),
            ("Dialogue", "karaoke", r"{\k20 unclosed"),
            ("Dialogue", "karaoke", r"{\k-5"),
        ]);
        let edge_diags = lint_script(&edge_kara);
        assert_eq!(edge_diags, lint_script_plain(&edge_kara));
        assert_eq!(
            edge_diags
                .iter()
                .filter(|d| d.code == "E_KARA_UNCLOSED_BRACE")
                .count(),
            3
        );
        assert_eq!(
            edge_diags
                .iter()
                .filter(|d| d.code == "E_KARA_BAD_K")
                .count(),
            1
        );
    }

    #[test]
    fn h13_h23_transform_paren_autofix_and_until_and_for_loop_lua_lint() {
        // H-13: safe autofix on unclosed `\t(` closes after nested `\blur2` instead of before `\blur2`.
        let mut t_script =
            script_from_events(&[("Comment", "template syl", r"{\t(0,500,\blur2}a")]);
        let diags = lint_script(&t_script);
        assert!(diags.iter().any(|d| d.code == "E_UNBALANCED_PAREN"));
        let fix_res = fix_all_safe(&t_script);
        assert_eq!(fix_res.applied_fixes, 1);
        fix_res.command.apply(&mut t_script).expect("apply fix");
        assert_eq!(
            t_script.events().next().expect("ev").text(),
            r"{\t(0,500,\blur2)}a"
        );

        // H-23: `until(cond)` and callable `for _, f in ipairs(t) do f() end` emit 0 warnings.
        let lua_script = script_from_events(&[(
            "Comment",
            "code once",
            "function h23_check(t) local i = 0; repeat i = i + 1 until(i > 3); for _, f in ipairs(t) do f() end end",
        )]);
        let lua_diags = lint_script(&lua_script);
        assert!(
            lua_diags.is_empty(),
            "expected zero warnings for until() and for-loop var call: {lua_diags:?}"
        );
    }

    #[test]
    fn w14_multi_target_lua_assignments_record_all_lhs_identifiers() {
        let s = script_from_events(&[
            (
                "Comment",
                "code once",
                "a, b = 10, 20; function make_sum() local f, g = function() return a end, function() return b end; return f() + g() end",
            ),
            ("Comment", "template syl noblank", "!make_sum()!"),
            ("Dialogue", "karaoke", r"{\k50}hi"),
        ]);
        let diags = lint_script(&s);
        assert!(
            diags.is_empty(),
            "multi-target assignments should satisfy declared globals/functions: {diags:?}"
        );
    }

    #[test]
    fn h12_10_missing_parens_t_prefix_args_and_local_fn_upvalue() {
        // 1) Missing parens (`\pos100,200`) and trailing text (`\pos(100,200)bad`) emit errors,
        //    and unclosed `(\pos(100}` validates arg count as well as `E_UNBALANCED_PAREN`.
        let missing = script_from_events(&[
            ("Comment", "template syl", r"{\pos100,200}hi"),
            ("Comment", "template syl", r"{\pos(100,200)bad}hi"),
            ("Comment", "template syl", r"{\pos(100}hi"),
        ]);
        let missing_diags = lint_script(&missing);
        assert!(
            missing_diags
                .iter()
                .any(|d| d.line_index == 0 && d.code == "E_MISSING_PAREN"),
            "missing parens on \\pos must error: {missing_diags:?}"
        );
        assert!(
            missing_diags
                .iter()
                .any(|d| d.line_index == 1 && d.code == "E_TRAILING_TAG_TEXT"),
            "trailing text after \\pos(...) must error: {missing_diags:?}"
        );
        assert!(
            missing_diags
                .iter()
                .any(|d| d.line_index == 2 && d.code == "E_UNBALANCED_PAREN")
                && missing_diags
                    .iter()
                    .any(|d| d.line_index == 2 && d.code == "E_TAG_ARG_COUNT"),
            "unclosed \\pos(100 must flag unbalanced paren and arg count: {missing_diags:?}"
        );

        // 2) Non-numeric prefix args or missing comma in `\t(...)` emit errors; valid numeric passes.
        let bad_t = script_from_events(&[
            ("Comment", "template syl", r"{\t(abc,500,\blur2)}hi"),
            ("Comment", "template syl", r"{\t(0,500,fast,\blur2)}hi"),
            ("Comment", "template syl", r"{\t(0,500\blur2)}hi"),
            ("Comment", "template syl", r"{\t(0,500,1.5,\blur2)}hi"),
        ]);
        let t_diags = lint_script(&bad_t);
        assert!(
            t_diags
                .iter()
                .any(|d| d.line_index == 0 && d.code == "E_NON_NUMERIC_ARG"),
            "{t_diags:?}"
        );
        assert!(
            t_diags
                .iter()
                .any(|d| d.line_index == 1 && d.code == "E_NON_NUMERIC_ARG"),
            "{t_diags:?}"
        );
        assert!(
            t_diags
                .iter()
                .any(|d| d.line_index == 2 && d.code == "E_MISSING_COMMA"),
            "{t_diags:?}"
        );
        assert!(
            !t_diags.iter().any(|d| d.line_index == 3),
            "valid \\t(0,500,1.5,\\blur2) must have 0 diagnostics: {t_diags:?}"
        );

        // 3) Upvalue locals and `local function` helpers must NOT trigger `W_LUA_TOP_LOCAL`.
        let upvalue = script_from_events(&[
            (
                "Comment",
                "code once",
                "local cache = {}; local function add_one(x) return x + 1 end; pub_fn = function(v) if v > 0 then cache[1] = add_one(v) end; return cache[1] end",
            ),
            ("Comment", "template syl", "!pub_fn(2)!"),
        ]);
        let uv_diags = lint_script(&upvalue);
        assert!(
            !uv_diags.iter().any(|d| d.code == "W_LUA_TOP_LOCAL"),
            "upvalue & local function must not trigger W_LUA_TOP_LOCAL: {uv_diags:?}"
        );
    }

    #[test]
    fn t1_backtick_fast_batch_matches_per_line_path() {
        let s = script_from_events(&[
            ("Comment", "code once", "x = 1"),
            ("Comment", "code once", "y = `a`"),
            ("Comment", "code once", "z = \"`\""),
            ("Comment", "template syl", r"{\pos(!`!,10)}hi"),
        ]);
        let mut fast = Vec::new();
        let mut slow = Vec::new();
        lint_script_into_impl::<true>(&s, &mut fast);
        lint_script_into_impl::<false>(&s, &mut slow);
        assert_eq!(fast, slow, "FAST batch path and per-line path must match");
        assert!(
            fast.iter()
                .any(|d| d.line_index == 1 && d.code == "E_LUA_SYNTAX" && d.column == 5)
        );
        assert!(
            fast.iter()
                .any(|d| d.line_index == 3 && d.code == "E_LUA_SYNTAX")
        );
    }

    #[test]
    fn t1_unclosed_multiline_string_with_newline_and_backtick() {
        let mut wrapped = String::new();
        let errs = parse_lua_errors("x = \"unclosed\ny = `a`", false, &mut wrapped);
        assert_eq!(errs.len(), 2);
        assert_eq!(errs[0].0, 5);
        // Escaped newline keeps backtick inside the string
        let errs_esc = parse_lua_errors("x = \"escaped\\\n`\"", false, &mut wrapped);
        assert!(
            errs_esc.is_empty(),
            "escaped newline keeps backtick inside string: {errs_esc:?}"
        );
    }

    #[test]
    fn t1_escaped_crlf_ends_string_before_backtick_without_panic() {
        let mut wrapped = String::new();
        for code in ["x = \"\\\r\n`", "x = '\\\r\n`"] {
            let errs = parse_lua_errors(code, false, &mut wrapped);
            assert_eq!(errs.first().map(|e| e.0), Some(1), "{code:?}: {errs:?}");
        }
    }

    #[test]
    fn auto11_fheight_recognized_and_non_ascii_columns_use_char_indices() {
        let mut script = script_from_events(&[
            (
                "Comment",
                "template syl",
                r"{\pos($x,$y)\fs$fheight}$fheight",
            ),
            ("Comment", "template syl", r"Thử {\blub2} $lcentr"),
            (
                "Comment",
                "code once",
                r#"s = "Tiếng"; if 1 != 2 then y = unknown_fn_xyz(1) end"#,
            ),
            ("Dialogue", "karaoke", r"{\k20}Tiếng{\k-5}bad"),
            ("Comment", "template Tiếng bogusmod", "hi"),
            ("Comment", "template syl", r#"Tiếng !"Việt" + (!"#),
            ("Comment", "template syl", r#"Tieng !"Viet" + (!"#),
            ("Comment", "code once", r#"local s = "Tiếng" + (!"#),
            ("Comment", "code once", r#"local s = "Tieng" + (!"#),
        ]);

        let fast = lint_script(&script);
        let plain = lint_script_plain(&script);
        assert_eq!(fast, plain, "FAST and plain paths must match");
        assert!(
            !fast.iter().any(|d| d.line_index == 0),
            "$fheight: {fast:?}"
        );

        let col_of = |line: usize, code: &str| {
            fast.iter()
                .find(|d| d.line_index == line && d.code == code)
                .map(|d| d.column)
        };
        assert_eq!(col_of(1, "W_UNKNOWN_TAG"), Some(6));
        assert_eq!(col_of(1, "W_UNKNOWN_VAR"), Some(14));
        assert_eq!(col_of(2, "E_LUA_C_NEQ"), Some(19));
        assert_eq!(col_of(2, "W_LUA_UNKNOWN_FN"), Some(33));
        assert_eq!(col_of(3, "E_KARA_BAD_K"), Some(13));
        let bad_mod = fast
            .iter()
            .find(|d| {
                d.line_index == 4
                    && d.code == "E_UNKNOWN_MODIFIER"
                    && d.target == DiagnosticTarget::Effect
                    && d.message_en.contains("bogusmod")
            })
            .expect("E_UNKNOWN_MODIFIER");
        assert_eq!(bad_mod.column, 16);

        assert_eq!(col_of(5, "E_LUA_SYNTAX"), col_of(6, "E_LUA_SYNTAX"));
        assert!(col_of(5, "E_LUA_SYNTAX").is_some());
        assert_eq!(col_of(7, "E_LUA_SYNTAX"), col_of(8, "E_LUA_SYNTAX"));
        assert!(col_of(7, "E_LUA_SYNTAX").is_some());

        let fix = fix_all_safe(&script);
        assert_eq!(fix.applied_fixes, 1);
        fix.command.apply(&mut script).expect("apply safe fix");
        assert_eq!(
            script.events().nth(2).expect("ev2").text(),
            r#"s = "Tiếng"; if 1 ~= 2 then y = unknown_fn_xyz(1) end"#
        );
    }
}
