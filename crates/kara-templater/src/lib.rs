//! Karaoke Templater engine compatible with Aegisub 3.5.1's `kara-templater.lua` semantics,
//! powered by sandboxed vendored `LuaJIT` (`mlua`) and `karaskel` preprocessing.
//!
//! Reference: Aegisub `automation/autoload/kara-templater.lua` (classes `code`/`template`/`mixin`,
//! modifiers, inline `$variables`, inline `!expressions!`, `retime`/`relayer`/`restyle`/`maxloop`,
//! `fxgroup`, `"fx"` effect tagging, and regeneration).

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use ass_core::{AssEvent, AssStyle, AssTime, EventKind, ScriptFile};
use karaskel::{
    FuriganaEntry, KaraskelOutput, KaraskelSyllable, PreprocessedLine, ScriptMeta, TextExtents,
    collect_head, preprocess_script_into,
};
use mlua::{Function, HookTriggers, Lua, Table, Value, VmState};
use template_doctor::{Diagnostic, Severity, lint_script};
use thiserror::Error;

/// Configuration & sandbox limits for [`KaraTemplater`].
#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// Maximum `LuaJIT` heap memory in bytes (default: 64 MiB).
    pub memory_limit_bytes: usize,
    /// Maximum Lua VM instructions before aborting (default: 5,000,000).
    pub max_instructions: u64,
    /// Wall-clock execution timeout (default: 2 s).
    pub timeout: Duration,
    /// Run `template-doctor` before execution and abort on `Severity::Error` diagnostics.
    pub abort_on_lint_errors: bool,
    /// Generate furigana syllables during `karaskel` preprocessing.
    pub generate_furigana: bool,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            memory_limit_bytes: 64 * 1024 * 1024,
            max_instructions: 5_000_000,
            timeout: Duration::from_secs(2),
            abort_on_lint_errors: false,
            generate_furigana: true,
        }
    }
}

/// Errors produced by [`KaraTemplater`].
#[derive(Debug, Error)]
pub enum KaraError {
    /// `template-doctor` found blocking errors before execution.
    #[error("template-doctor found {0} error(s) before execution")]
    LintErrors(usize, Vec<Diagnostic>),

    /// Error executing a `code` block or `!expr!` on a specific template line.
    #[error("template line {line_index}: {message}")]
    LuaError {
        /// 0-based event index of the offending template/code line.
        line_index: usize,
        /// Human-readable error message.
        message: String,
    },

    /// Sandbox initialization error.
    #[error("failed to initialize `LuaJIT` sandbox: {0}")]
    SandboxInit(String),
}

/// Result of running [`KaraTemplater::apply`].
#[derive(Debug, Clone)]
pub struct RunReport {
    /// Diagnostics returned by `template-doctor` pre-flight check.
    pub lint_diagnostics: Vec<Diagnostic>,
    /// Number of previously generated `fx` lines stripped before regeneration.
    pub stripped_fx_lines: usize,
    /// Number of new `fx` lines generated.
    pub generated_fx_lines: usize,
    /// Number of karaoke source lines processed.
    pub processed_karaoke_lines: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RuleKind {
    Code,
    Template,
    Mixin,
}

/// Extended template modifiers parsed from the ASS `Effect` field.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
struct ParsedTemplate {
    line_index: usize,
    kind: RuleKind,
    style: String,
    layer: i32,
    text: String,
    once: bool,
    is_line: bool,
    is_pre_line: bool,
    is_syl: bool,
    is_char: bool,
    is_furi: bool,
    is_multi: bool,
    noblank: bool,
    notext: bool,
    keeptags: bool,
    repeat: bool,
    nokeepbreak: bool,
    all: bool,
    loops: usize,
    fx: Option<String>,
    fxgroup: Option<String>,
    compiled_segments: Vec<TemplateSegment>,
}

#[derive(Debug, Clone)]
enum TemplateSegment {
    Literal(String),
    Var(String),
    Expr { expr_index: usize, raw: String },
}

/// Mutable per-output-line state manipulated by `retime()`, `relayer()`, `restyle()`, `maxloop()`.
#[derive(Debug, Clone)]
struct LineControl {
    start_ms: i64,
    end_ms: i64,
    layer: i32,
    style: String,
    max_loops: usize,
    line_start_ms: i64,
    line_end_ms: i64,
    syl_start_ms: i64,
    syl_end_ms: i64,
}

/// Removes all previously generated `Effect == "fx"` lines and restores commented-out `karaoke`
/// source lines back to `Dialogue` (matching Aegisub 3.5.1 regeneration).
pub fn strip_fx_lines(script: &mut ScriptFile) -> usize {
    let Some(ev_sec) = script.events_section_mut() else {
        return 0;
    };
    let mut removed = 0usize;
    let mut i = ev_sec.event_count();
    while i > 0 {
        i -= 1;
        if let Some(ev) = ev_sec.get_event(i) {
            let eff = ev.effect().trim();
            if eff.eq_ignore_ascii_case("fx") {
                ev_sec.remove_event(i);
                removed += 1;
                continue;
            }
            if ev.kind() == EventKind::Comment
                && eff.eq_ignore_ascii_case("karaoke")
                && let Some(ev_mut) = ev_sec.get_event_mut(i)
            {
                ev_mut.set_kind(EventKind::Dialogue);
            }
        }
    }
    removed
}

/// Evaluates `inline_var` into `out` without allocating (fast path used by tests & engine).
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn write_inline_var(
    var: &str,
    out: &mut String,
    line: &PreprocessedLine,
    syl: Option<&KaraskelSyllable>,
    furi: Option<&FuriganaEntry>,
    ctl: &LineControl,
    j: usize,
    maxj: usize,
    ci: usize,
    cn: usize,
    char_text: Option<&str>,
    meta: &ScriptMeta,
    karaskel_out: &KaraskelOutput,
) -> bool {
    let s_start = furi.map_or_else(|| syl.map_or(0, |s| s.start_time), |f| f.start_time);
    let s_end = furi.map_or_else(
        || syl.map_or(line.duration_ms, |s| s.end_time),
        |f| f.end_time,
    );
    let s_dur = furi.map_or_else(
        || syl.map_or(line.duration_ms, |s| s.duration),
        |f| f.duration,
    );
    let s_mid = s_start + s_dur / 2;
    let l_mid = line.start_ms + line.duration_ms / 2;

    match var {
        "start" => {
            let _ = write!(out, "{}", ctl.start_ms);
        }
        "end" => {
            let _ = write!(out, "{}", ctl.end_ms);
        }
        "dur" => {
            let _ = write!(out, "{}", ctl.end_ms - ctl.start_ms);
        }
        "mid" => {
            let _ = write!(out, "{}", i64::midpoint(ctl.start_ms, ctl.end_ms));
        }
        "lstart" => {
            let _ = write!(out, "{}", line.start_ms);
        }
        "lend" => {
            let _ = write!(out, "{}", line.end_ms);
        }
        "ldur" => {
            let _ = write!(out, "{}", line.duration_ms);
        }
        "lmid" => {
            let _ = write!(out, "{l_mid}");
        }
        "sstart" => {
            let _ = write!(out, "{s_start}");
        }
        "send" => {
            let _ = write!(out, "{s_end}");
        }
        "sdur" => {
            let _ = write!(out, "{s_dur}");
        }
        "smid" => {
            let _ = write!(out, "{s_mid}");
        }
        "kdur" | "skdur" => {
            let _ = write!(out, "{}", s_dur / 10);
        }
        "si" => {
            let _ = write!(out, "{}", syl.map_or(0, |s| s.i));
        }
        "syln" => {
            let _ = write!(out, "{}", karaskel_out.line_syllables(line).len());
        }
        "ci" => {
            let _ = write!(out, "{ci}");
        }
        "cn" => {
            let _ = write!(out, "{cn}");
        }
        "j" => {
            let _ = write!(out, "{j}");
        }
        "maxj" => {
            let _ = write!(out, "{maxj}");
        }
        "layer" => {
            let _ = write!(out, "{}", ctl.layer);
        }
        "style" => {
            out.push_str(&ctl.style);
        }
        "x" | "center" => {
            let v = furi.map_or_else(
                || syl.map_or(line.center, |s| line.left + s.center),
                |f| line.left + f.center,
            );
            format_num(out, v);
        }
        "y" | "middle" => {
            let v = furi.map_or(line.middle, |f| f.middle);
            format_num(out, v);
        }
        "ly" | "lmiddle" => {
            format_num(out, line.middle);
        }
        "left" => {
            let v = furi.map_or_else(
                || syl.map_or(line.left, |s| line.left + s.left),
                |f| line.left + f.left,
            );
            format_num(out, v);
        }
        "right" => {
            let v = furi.map_or_else(
                || syl.map_or(line.right, |s| line.left + s.right),
                |f| line.left + f.right,
            );
            format_num(out, v);
        }
        "top" => {
            let v = furi.map_or(line.top, |f| f.top);
            format_num(out, v);
        }
        "ltop" => {
            format_num(out, line.top);
        }
        "bottom" => {
            let v = furi.map_or(line.bottom, |f| f.bottom);
            format_num(out, v);
        }
        "lbottom" => {
            format_num(out, line.bottom);
        }
        "width" => {
            let v = furi.map_or_else(|| syl.map_or(line.width, |s| s.width), |f| f.width);
            format_num(out, v);
        }
        "height" => {
            let v = furi.map_or_else(|| syl.map_or(line.height, |s| s.height), |f| f.height);
            format_num(out, v);
        }
        "lx" | "lcenter" => {
            format_num(out, line.center);
        }
        "lleft" => {
            format_num(out, line.left);
        }
        "lright" => {
            format_num(out, line.right);
        }
        "lwidth" => {
            format_num(out, line.width);
        }
        "lheight" => {
            format_num(out, line.height);
        }
        "resx" => {
            format_num(out, meta.res_x);
        }
        "resy" => {
            format_num(out, meta.res_y);
        }
        "text" => {
            if let Some(ch) = char_text {
                out.push_str(ch);
            } else if let Some(f) = furi {
                out.push_str(karaskel_out.furigana_text(f));
            } else if let Some(s) = syl {
                out.push_str(karaskel_out.syllable_text(s));
            } else {
                out.push_str(karaskel_out.line_text(line));
            }
        }
        _ => return false,
    }
    true
}

fn format_num(out: &mut String, v: f64) {
    let rounded = v.round();
    if (v - rounded).abs() < 1e-6 {
        #[allow(clippy::cast_possible_truncation)]
        let i = rounded as i64;
        let _ = write!(out, "{i}");
    } else {
        let _ = write!(out, "{v:.2}");
    }
}

/// Converts a Lua `f64` to a wrapping 32-bit signed integer matching `LuaJIT` `bit.tobit`.
#[inline]
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap
)]
fn lua_f64_to_i32(x: f64) -> i32 {
    if !x.is_finite() {
        return 0;
    }
    let wrapped = x.trunc().rem_euclid(4_294_967_296.0);
    (wrapped as u32) as i32
}

/// Main Karaoke Templater execution engine.
pub struct KaraTemplater {
    config: EngineConfig,
}

impl KaraTemplater {
    /// Creates a new engine with `config`.
    #[must_use]
    pub const fn new(config: EngineConfig) -> Self {
        Self { config }
    }

    /// Runs `template-doctor`, strips old `"fx"` lines, executes all `code`/`template`/`mixin`
    /// lines inside a sandboxed `LuaJIT` VM, and inserts the generated `"fx"` lines into `script`.
    ///
    /// Mutations are committed atomically to `script` only if all Lua execution succeeds, so a
    /// `LuaError` leaves `script` untouched.
    ///
    /// # Errors
    /// Returns [`KaraError::LintErrors`] when `abort_on_lint_errors` is enabled and `template-doctor`
    /// reports errors, or [`KaraError::LuaError`] / [`KaraError::SandboxInit`] on Lua/sandbox errors.
    #[allow(clippy::too_many_lines)]
    pub fn apply(
        &self,
        script: &mut ScriptFile,
        extents: &dyn TextExtents,
    ) -> Result<RunReport, KaraError> {
        let lint_diagnostics = lint_script(script);
        if self.config.abort_on_lint_errors {
            let err_count = lint_diagnostics
                .iter()
                .filter(|d| d.severity == Severity::Error)
                .count();
            if err_count > 0 {
                return Err(KaraError::LintErrors(err_count, lint_diagnostics));
            }
        }

        // Work on a staged clone so any Lua/sandbox error leaves the caller's `script` intact.
        let mut working = script.clone();
        let stripped_fx_lines = strip_fx_lines(&mut working);
        let meta = collect_head(&working, None);

        let default_style = AssStyle::default();
        let styles_by_name: HashMap<String, AssStyle> = working
            .styles()
            .map(|s| (s.name().to_owned(), s.clone()))
            .collect();
        let first_style = working.styles().next().cloned().unwrap_or(default_style);

        // 1. Collect templates, code lines, and mixins.
        let mut parsed_templates: Vec<ParsedTemplate> = Vec::new();
        let mut expr_sources: Vec<(usize, String)> = Vec::new();
        if let Some(ev_sec) = working.events_section() {
            for (idx, ev) in ev_sec.events().enumerate() {
                if let Some(pt) = parse_template_line(idx, ev, &mut expr_sources) {
                    parsed_templates.push(pt);
                }
            }
        }

        // 2. Preprocess karaoke lines via `karaskel`.
        let mut karaskel_out = KaraskelOutput::default();
        preprocess_script_into(
            &working,
            extents,
            self.config.generate_furigana,
            &mut karaskel_out,
        );

        // 3. Create sandboxed `LuaJIT` VM.
        let lua = create_sandbox(&self.config)?;
        let ctl_state = Rc::new(RefCell::new(LineControl {
            start_ms: 0,
            end_ms: 0,
            layer: 0,
            style: String::new(),
            max_loops: 1,
            line_start_ms: 0,
            line_end_ms: 0,
            syl_start_ms: 0,
            syl_end_ms: 0,
        }));
        install_tenv_helpers(&lua, &meta, &ctl_state)?;

        // 4. Pre-compile every inline `!expr!` once.
        let mut compiled_exprs: Vec<Function> = Vec::with_capacity(expr_sources.len());
        for (line_idx, expr) in &expr_sources {
            let normalized = expr
                .replace("$ci", "ci")
                .replace("$cn", "cn")
                .replace("$j", "j")
                .replace("$maxj", "maxj");
            let chunk_src = format!("return ({normalized})");
            let func = lua
                .load(&chunk_src)
                .into_function()
                .map_err(|e| KaraError::LuaError {
                    line_index: *line_idx,
                    message: format!("compile error in `!{expr}!`: {e}"),
                })?;
            compiled_exprs.push(func);
        }

        // Pre-compile `code` lines once.
        let mut compiled_codes: HashMap<usize, Function> = HashMap::new();
        for pt in &parsed_templates {
            if pt.kind == RuleKind::Code {
                let func = lua
                    .load(&pt.text)
                    .into_function()
                    .map_err(|e| KaraError::LuaError {
                        line_index: pt.line_index,
                        message: format!("compile error in code line: {e}"),
                    })?;
                compiled_codes.insert(pt.line_index, func);
            }
        }

        // 5. Execute `code once` lines.
        for pt in &parsed_templates {
            if pt.kind == RuleKind::Code
                && pt.once
                && let Some(f) = compiled_codes.get(&pt.line_index)
            {
                f.call::<()>(()).map_err(|e| KaraError::LuaError {
                    line_index: pt.line_index,
                    message: e.to_string(),
                })?;
            }
        }

        // 6. Execute templates for each karaoke line (matching Aegisub 3.5.1 loop structure).
        let mut generated: Vec<AssEvent> = Vec::new();
        let mut processed_karaoke_lines = 0usize;
        let mut karaoke_source_indices: HashSet<usize> = HashSet::new();
        let mut out_buf = String::with_capacity(256);

        let lines_snapshot: Vec<PreprocessedLine> = karaskel_out.lines.clone();
        for line in &lines_snapshot {
            let Some(orig_ev) = working
                .events_section()
                .and_then(|s| s.get_event(line.line_index))
                .cloned()
            else {
                continue;
            };
            if orig_ev.kind() != EventKind::Dialogue {
                continue;
            }
            let eff_trim = orig_ev.effect().trim();
            let is_kara_line = eff_trim.is_empty() || eff_trim.eq_ignore_ascii_case("karaoke");
            if !is_kara_line {
                continue;
            }

            let line_style = styles_by_name.get(orig_ev.style()).unwrap_or(&first_style);

            let mut matched_any = false;
            set_line_globals(&lua, line, &orig_ev, &karaskel_out)?;

            // Run matching `code line` blocks.
            for pt in &parsed_templates {
                if pt.kind == RuleKind::Code
                    && pt.is_line
                    && style_matches(pt, orig_ev.style())
                    && let Some(f) = compiled_codes.get(&pt.line_index)
                {
                    f.call::<()>(()).map_err(|e| KaraError::LuaError {
                        line_index: pt.line_index,
                        message: e.to_string(),
                    })?;
                }
            }

            // Collect mixins for this style.
            let mixins: Vec<&ParsedTemplate> = parsed_templates
                .iter()
                .filter(|m| m.kind == RuleKind::Mixin && style_matches(m, orig_ev.style()))
                .collect();

            // 6a. Run matching `template pre-line` and `template line` (including `template line char`).
            for pt in &parsed_templates {
                if pt.kind != RuleKind::Template
                    || !style_matches(pt, orig_ev.style())
                    || !(pt.is_line || pt.is_pre_line)
                {
                    continue;
                }
                if !fxgroup_enabled(&lua, pt.fxgroup.as_deref()) {
                    continue;
                }
                if pt.is_char {
                    let line_text = karaskel_out.line_text(line);
                    let chars: Vec<char> = line_text.chars().collect();
                    let cn = chars.len();
                    let mut char_cursor_x = 0.0;
                    for (cidx, ch) in chars.iter().enumerate() {
                        let mut ch_buf = [0u8; 4];
                        let ch_str = ch.encode_utf8(&mut ch_buf);
                        let cm = extents.extents(line_style, ch_str);
                        let char_syl = KaraskelSyllable {
                            i: cidx + 1,
                            start_time: 0,
                            end_time: line.duration_ms,
                            duration: line.duration_ms,
                            tag: "",
                            text_range: 0..0,
                            inline_fx_range: 0..0,
                            width: cm.width,
                            height: cm.height,
                            left: char_cursor_x,
                            center: char_cursor_x + cm.width * 0.5,
                            right: char_cursor_x + cm.width,
                            highlights_range: 0..0,
                            furigana_range: 0..0,
                        };
                        char_cursor_x += cm.width;
                        if pt.noblank && ch_str.trim().is_empty() {
                            continue;
                        }
                        set_syl_globals(&lua, line, &char_syl, ch_str)?;
                        matched_any = true;
                        run_template_unit(
                            &lua,
                            pt,
                            &mixins,
                            &compiled_exprs,
                            &ctl_state,
                            line,
                            &orig_ev,
                            Some(&char_syl),
                            None,
                            cidx + 1,
                            cn,
                            Some(ch_str),
                            &meta,
                            &karaskel_out,
                            &mut out_buf,
                            &mut generated,
                        )?;
                    }
                } else {
                    matched_any = true;
                    run_template_unit(
                        &lua,
                        pt,
                        &mixins,
                        &compiled_exprs,
                        &ctl_state,
                        line,
                        &orig_ev,
                        None,
                        None,
                        0,
                        0,
                        None,
                        &meta,
                        &karaskel_out,
                        &mut out_buf,
                        &mut generated,
                    )?;
                }
            }

            // 6b. Run `code syl` once per syllable, then all matching `template syl`/`char`/`furi`
            // rules for that syllable so `fxgroup` toggles set inside `code syl` take effect.
            let has_syl_rules = parsed_templates.iter().any(|p| {
                style_matches(p, orig_ev.style())
                    && ((p.kind == RuleKind::Code && p.is_syl)
                        || (p.kind == RuleKind::Template
                            && !p.is_line
                            && !p.is_pre_line
                            && (p.is_syl || p.is_char || p.is_furi)))
            });

            if has_syl_rules {
                let syls: Vec<KaraskelSyllable> = karaskel_out.line_syllables(line).to_vec();
                for syl in &syls {
                    let syl_text = karaskel_out.syllable_text(syl);
                    set_syl_globals(&lua, line, syl, syl_text)?;

                    // Execute matching `code syl` blocks once per syllable.
                    for cp in &parsed_templates {
                        if cp.kind == RuleKind::Code
                            && cp.is_syl
                            && style_matches(cp, orig_ev.style())
                            && cp
                                .fx
                                .as_deref()
                                .is_none_or(|req| karaskel_out.syllable_fx(syl) == req)
                            && let Some(f) = compiled_codes.get(&cp.line_index)
                        {
                            f.call::<()>(()).map_err(|e| KaraError::LuaError {
                                line_index: cp.line_index,
                                message: e.to_string(),
                            })?;
                        }
                    }

                    // Execute matching `template syl` / `char` / `furi` rules for this syllable.
                    for pt in &parsed_templates {
                        if pt.kind != RuleKind::Template
                            || !style_matches(pt, orig_ev.style())
                            || pt.is_line
                            || pt.is_pre_line
                            || !(pt.is_syl || pt.is_char || pt.is_furi)
                        {
                            continue;
                        }
                        if !fxgroup_enabled(&lua, pt.fxgroup.as_deref()) {
                            continue;
                        }
                        if pt.noblank && syl_text.trim().is_empty() && !pt.is_furi {
                            continue;
                        }
                        if let Some(ref req_fx) = pt.fx
                            && karaskel_out.syllable_fx(syl) != req_fx
                        {
                            continue;
                        }

                        if pt.is_char {
                            let chars: Vec<char> = syl_text.chars().collect();
                            let cn = chars.len();
                            let mut char_cursor_x = syl.left;
                            for (cidx, ch) in chars.iter().enumerate() {
                                let mut ch_buf = [0u8; 4];
                                let ch_str = ch.encode_utf8(&mut ch_buf);
                                let cm = extents.extents(line_style, ch_str);
                                let mut char_syl = syl.clone();
                                char_syl.width = cm.width;
                                char_syl.height = cm.height;
                                char_syl.left = char_cursor_x;
                                char_syl.center = char_cursor_x + cm.width * 0.5;
                                char_syl.right = char_cursor_x + cm.width;
                                char_cursor_x += cm.width;
                                if pt.noblank && ch_str.trim().is_empty() {
                                    continue;
                                }
                                set_syl_globals(&lua, line, &char_syl, ch_str)?;
                                matched_any = true;
                                run_template_unit(
                                    &lua,
                                    pt,
                                    &mixins,
                                    &compiled_exprs,
                                    &ctl_state,
                                    line,
                                    &orig_ev,
                                    Some(&char_syl),
                                    None,
                                    cidx + 1,
                                    cn,
                                    Some(ch_str),
                                    &meta,
                                    &karaskel_out,
                                    &mut out_buf,
                                    &mut generated,
                                )?;
                            }
                            // Restore parent `syl` globals after char loop.
                            set_syl_globals(&lua, line, syl, syl_text)?;
                        } else if pt.is_furi {
                            let furis = karaskel_out.syllable_furigana(syl);
                            for furi in furis {
                                let ft = karaskel_out.furigana_text(furi);
                                if pt.noblank && ft.trim().is_empty() {
                                    continue;
                                }
                                set_furi_globals(&lua, line, syl.i, furi, ft)?;
                                matched_any = true;
                                run_template_unit(
                                    &lua,
                                    pt,
                                    &mixins,
                                    &compiled_exprs,
                                    &ctl_state,
                                    line,
                                    &orig_ev,
                                    Some(syl),
                                    Some(furi),
                                    0,
                                    0,
                                    Some(ft),
                                    &meta,
                                    &karaskel_out,
                                    &mut out_buf,
                                    &mut generated,
                                )?;
                            }
                            set_syl_globals(&lua, line, syl, syl_text)?;
                        } else if pt.is_multi {
                            let hls = karaskel_out.syllable_highlights(syl);
                            if hls.is_empty() {
                                matched_any = true;
                                run_template_unit(
                                    &lua,
                                    pt,
                                    &mixins,
                                    &compiled_exprs,
                                    &ctl_state,
                                    line,
                                    &orig_ev,
                                    Some(syl),
                                    None,
                                    0,
                                    0,
                                    None,
                                    &meta,
                                    &karaskel_out,
                                    &mut out_buf,
                                    &mut generated,
                                )?;
                            } else {
                                for hl in hls {
                                    let mut hl_syl = syl.clone();
                                    hl_syl.start_time = hl.start_time;
                                    hl_syl.end_time = hl.end_time;
                                    hl_syl.duration = hl.duration;
                                    set_syl_globals(&lua, line, &hl_syl, syl_text)?;
                                    matched_any = true;
                                    run_template_unit(
                                        &lua,
                                        pt,
                                        &mixins,
                                        &compiled_exprs,
                                        &ctl_state,
                                        line,
                                        &orig_ev,
                                        Some(&hl_syl),
                                        None,
                                        0,
                                        0,
                                        None,
                                        &meta,
                                        &karaskel_out,
                                        &mut out_buf,
                                        &mut generated,
                                    )?;
                                }
                                set_syl_globals(&lua, line, syl, syl_text)?;
                            }
                        } else {
                            matched_any = true;
                            run_template_unit(
                                &lua,
                                pt,
                                &mixins,
                                &compiled_exprs,
                                &ctl_state,
                                line,
                                &orig_ev,
                                Some(syl),
                                None,
                                0,
                                0,
                                None,
                                &meta,
                                &karaskel_out,
                                &mut out_buf,
                                &mut generated,
                            )?;
                        }
                    }
                }
            }

            if matched_any {
                processed_karaoke_lines += 1;
                karaoke_source_indices.insert(line.line_index);
            }
        }

        // 7. Comment out processed karaoke lines & append generated `"fx"` lines, then commit.
        let generated_fx_lines = generated.len();
        if let Some(ev_sec) = working.events_section_mut() {
            for idx in karaoke_source_indices {
                if let Some(ev_mut) = ev_sec.get_event_mut(idx) {
                    ev_mut.set_kind(EventKind::Comment);
                    ev_mut.set_effect("karaoke");
                }
            }
            for fx_ev in generated {
                ev_sec.push_event(fx_ev);
            }
        }
        *script = working;

        Ok(RunReport {
            lint_diagnostics,
            stripped_fx_lines,
            generated_fx_lines,
            processed_karaoke_lines,
        })
    }
}

fn style_matches(pt: &ParsedTemplate, event_style: &str) -> bool {
    pt.all || pt.style.eq_ignore_ascii_case(event_style)
}

fn fxgroup_enabled(lua: &Lua, name: Option<&str>) -> bool {
    let Some(g) = name else {
        return true;
    };
    let Ok(tbl) = lua.globals().get::<Table>("fxgroup") else {
        return true;
    };
    match tbl.get::<Value>(g) {
        Ok(Value::Boolean(b)) => b,
        Ok(Value::Nil) | Err(_) => false,
        Ok(_) => true,
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn run_template_unit(
    lua: &Lua,
    pt: &ParsedTemplate,
    mixins: &[&ParsedTemplate],
    compiled_exprs: &[Function],
    ctl_state: &Rc<RefCell<LineControl>>,
    line: &PreprocessedLine,
    orig_ev: &AssEvent,
    syl: Option<&KaraskelSyllable>,
    furi: Option<&FuriganaEntry>,
    ci: usize,
    cn: usize,
    char_text: Option<&str>,
    meta: &ScriptMeta,
    karaskel_out: &KaraskelOutput,
    out_buf: &mut String,
    generated: &mut Vec<AssEvent>,
) -> Result<(), KaraError> {
    let mut j = 1usize;
    let mut maxj = pt.loops.max(1);
    while j <= maxj {
        {
            let mut ctl = ctl_state.borrow_mut();
            ctl.start_ms = line.start_ms;
            ctl.end_ms = line.end_ms;
            ctl.layer = pt.layer;
            if let Some(f) = furi
                && f.used_furigana_style
            {
                ctl.style.clear();
                ctl.style.push_str(orig_ev.style());
                ctl.style.push_str("-furigana");
            } else {
                orig_ev.style().clone_into(&mut ctl.style);
            }
            ctl.max_loops = maxj;
            ctl.line_start_ms = line.start_ms;
            ctl.line_end_ms = line.end_ms;
            ctl.syl_start_ms =
                furi.map_or_else(|| syl.map_or(0, |s| s.start_time), |f| f.start_time);
            ctl.syl_end_ms = furi.map_or_else(
                || syl.map_or(line.duration_ms, |s| s.end_time),
                |f| f.end_time,
            );
        }

        let globals = lua.globals();
        let _ = globals.set("j", j);
        let _ = globals.set("maxj", maxj);
        let _ = globals.set("ci", ci);
        let _ = globals.set("cn", cn);

        out_buf.clear();
        evaluate_segments(
            pt,
            compiled_exprs,
            ctl_state,
            line,
            syl,
            furi,
            j,
            maxj,
            ci,
            cn,
            char_text,
            meta,
            karaskel_out,
            out_buf,
        )?;

        // Apply matching mixins (prepend their evaluated tags).
        for m in mixins {
            if !fxgroup_enabled(lua, m.fxgroup.as_deref()) {
                continue;
            }
            let applies = (m.is_line && (pt.is_line || pt.is_pre_line))
                || (m.is_syl && (pt.is_syl || pt.is_char))
                || (m.is_furi && pt.is_furi)
                || (!m.is_line && !m.is_syl && !m.is_furi);
            if applies {
                let mut m_buf = String::new();
                evaluate_segments(
                    m,
                    compiled_exprs,
                    ctl_state,
                    line,
                    syl,
                    furi,
                    j,
                    maxj,
                    ci,
                    cn,
                    char_text,
                    meta,
                    karaskel_out,
                    &mut m_buf,
                )?;
                out_buf.push_str(&m_buf);
            }
        }

        // Append syllable / line / char text unless `notext` is set.
        if !pt.notext {
            if let Some(ch) = char_text {
                out_buf.push_str(ch);
            } else if let Some(f) = furi {
                out_buf.push_str(karaskel_out.furigana_text(f));
            } else if let Some(s) = syl {
                out_buf.push_str(karaskel_out.syllable_text(s));
            } else if pt.keeptags || pt.is_pre_line {
                out_buf.push_str(orig_ev.text());
            } else {
                out_buf.push_str(karaskel_out.line_text(line));
            }
        }

        let ctl = ctl_state.borrow().clone();
        maxj = ctl.max_loops.max(1);

        let start_cs = u32::try_from((ctl.start_ms.max(0) + 5) / 10).unwrap_or(0);
        let end_cs = u32::try_from((ctl.end_ms.max(0) + 5) / 10).unwrap_or(start_cs);
        let mut ev = AssEvent::dialogue(
            AssTime::from_cs(start_cs),
            AssTime::from_cs(end_cs),
            out_buf.as_str(),
        );
        ev.set_layer(ctl.layer);
        ev.set_style(&ctl.style);
        ev.set_effect("fx");
        generated.push(ev);

        j += 1;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn evaluate_segments(
    pt: &ParsedTemplate,
    compiled_exprs: &[Function],
    ctl_state: &Rc<RefCell<LineControl>>,
    line: &PreprocessedLine,
    syl: Option<&KaraskelSyllable>,
    furi: Option<&FuriganaEntry>,
    j: usize,
    maxj: usize,
    ci: usize,
    cn: usize,
    char_text: Option<&str>,
    meta: &ScriptMeta,
    karaskel_out: &KaraskelOutput,
    out_buf: &mut String,
) -> Result<(), KaraError> {
    for seg in &pt.compiled_segments {
        match seg {
            TemplateSegment::Literal(lit) => out_buf.push_str(lit),
            TemplateSegment::Var(v) => {
                let ctl = ctl_state.borrow();
                if !write_inline_var(
                    v,
                    out_buf,
                    line,
                    syl,
                    furi,
                    &ctl,
                    j,
                    maxj,
                    ci,
                    cn,
                    char_text,
                    meta,
                    karaskel_out,
                ) {
                    out_buf.push('$');
                    out_buf.push_str(v);
                }
            }
            TemplateSegment::Expr { expr_index, raw } => {
                if let Some(func) = compiled_exprs.get(*expr_index) {
                    let val: Value = func.call(()).map_err(|e| KaraError::LuaError {
                        line_index: pt.line_index,
                        message: format!("runtime error in `!{raw}!`: {e}"),
                    })?;
                    match val {
                        Value::Boolean(b) => {
                            let _ = write!(out_buf, "{b}");
                        }
                        Value::Integer(n) => {
                            let _ = write!(out_buf, "{n}");
                        }
                        Value::Number(n) => format_num(out_buf, n),
                        Value::String(s) => {
                            if let Ok(st) = s.to_str() {
                                out_buf.push_str(&st);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    Ok(())
}

fn create_sandbox(config: &EngineConfig) -> Result<Lua, KaraError> {
    let lua = Lua::new();
    let _ = lua.load("if jit then jit.off() end").exec();
    lua.set_memory_limit(config.memory_limit_bytes)
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;

    let globals = lua.globals();
    for forbidden in ["io", "os", "debug", "dofile", "loadfile"] {
        let _ = globals.set(forbidden, Value::Nil);
    }
    if let Ok(pkg) = globals.get::<Table>("package") {
        let _ = pkg.set("loadlib", Value::Nil);
    }

    let inst_counter = Arc::new(AtomicU64::new(0));
    let timed_out = Arc::new(AtomicBool::new(false));
    let start_time = Instant::now();
    let max_inst = config.max_instructions;
    let timeout = config.timeout;

    lua.set_hook(
        HookTriggers::new().every_nth_instruction(10_000),
        move |_lua, _debug| {
            let count = inst_counter.fetch_add(10_000, Ordering::Relaxed) + 10_000;
            if count > max_inst || start_time.elapsed() > timeout {
                timed_out.store(true, Ordering::Relaxed);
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
fn install_tenv_helpers(
    lua: &Lua,
    meta: &ScriptMeta,
    ctl_state: &Rc<RefCell<LineControl>>,
) -> Result<(), KaraError> {
    let globals = lua.globals();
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

    // `retime(mode, start_adj, end_adj)`
    let ctl_retime = Rc::clone(ctl_state);
    let retime_fn = lua
        .create_function(
            move |_, (mode, s_adj, e_adj): (String, Option<f64>, Option<f64>)| {
                let mut ctl = ctl_retime.borrow_mut();
                #[allow(clippy::cast_possible_truncation)]
                let sa = s_adj.unwrap_or(0.0).round() as i64;
                #[allow(clippy::cast_possible_truncation)]
                let ea = e_adj.unwrap_or(0.0).round() as i64;
                match mode.as_str() {
                    "abs" | "set" => {
                        ctl.start_ms = sa;
                        ctl.end_ms = ea;
                    }
                    "preline" => {
                        ctl.start_ms = ctl.line_start_ms + sa;
                        ctl.end_ms = ctl.line_start_ms + ea;
                    }
                    "line" => {
                        ctl.start_ms = ctl.line_start_ms + sa;
                        ctl.end_ms = ctl.line_end_ms + ea;
                    }
                    "start2syl" => {
                        ctl.start_ms = ctl.line_start_ms + sa;
                        ctl.end_ms = ctl.line_start_ms + ctl.syl_start_ms + ea;
                    }
                    "presyl" => {
                        let base = ctl.line_start_ms + ctl.syl_start_ms;
                        ctl.start_ms = base + sa;
                        ctl.end_ms = base + ea;
                    }
                    "syl" => {
                        ctl.start_ms = ctl.line_start_ms + ctl.syl_start_ms + sa;
                        ctl.end_ms = ctl.line_start_ms + ctl.syl_end_ms + ea;
                    }
                    "postsyl" => {
                        let base = ctl.line_start_ms + ctl.syl_end_ms;
                        ctl.start_ms = base + sa;
                        ctl.end_ms = base + ea;
                    }
                    "syl2end" => {
                        ctl.start_ms = ctl.line_start_ms + ctl.syl_end_ms + sa;
                        ctl.end_ms = ctl.line_end_ms + ea;
                    }
                    "postline" => {
                        ctl.start_ms = ctl.line_end_ms + sa;
                        ctl.end_ms = ctl.line_end_ms + ea;
                    }
                    "sylpct" => {
                        #[allow(clippy::cast_precision_loss)]
                        let sdur = (ctl.syl_end_ms - ctl.syl_start_ms) as f64;
                        #[allow(clippy::cast_possible_truncation)]
                        let p0 = (sdur * s_adj.unwrap_or(0.0) / 100.0).round() as i64;
                        #[allow(clippy::cast_possible_truncation)]
                        let p1 = (sdur * e_adj.unwrap_or(100.0) / 100.0).round() as i64;
                        ctl.start_ms = ctl.line_start_ms + ctl.syl_start_ms + p0;
                        ctl.end_ms = ctl.line_start_ms + ctl.syl_start_ms + p1;
                    }
                    _ => {}
                }
                Ok("")
            },
        )
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let _ = globals.set("retime", retime_fn);

    // `relayer(layer)`
    let ctl_relayer = Rc::clone(ctl_state);
    let relayer_fn = lua
        .create_function(move |_, layer: i32| {
            ctl_relayer.borrow_mut().layer = layer;
            Ok("")
        })
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let _ = globals.set("relayer", relayer_fn);

    // `restyle(style)`
    let ctl_restyle = Rc::clone(ctl_state);
    let restyle_fn = lua
        .create_function(move |_, style: String| {
            ctl_restyle.borrow_mut().style = style;
            Ok("")
        })
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let _ = globals.set("restyle", restyle_fn);

    // `maxloop(n)`
    let ctl_maxloop = Rc::clone(ctl_state);
    let maxloop_fn = lua
        .create_function(move |_, n: usize| {
            ctl_maxloop.borrow_mut().max_loops = n.max(1);
            Ok("")
        })
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let _ = globals.set("maxloop", maxloop_fn);

    // Install LuaJIT-compatible `bit` library when running under vendored PUC Lua 5.1.
    // All numeric inputs wrap modulo 2^32 (matching LuaJIT BitOp), so unsigned 32-bit values
    // like `0xFF0000FF` work identically to LuaJIT.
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
                #[allow(clippy::cast_sign_loss)]
                let shift = (lua_f64_to_i32(n) as u32) & 31;
                Ok(lua_f64_to_i32(x).wrapping_shl(shift))
            })
            .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        let rshift = lua
            .create_function(|_, (x, n): (f64, f64)| {
                #[allow(clippy::cast_sign_loss, clippy::cast_possible_wrap)]
                let shift = (lua_f64_to_i32(n) as u32) & 31;
                #[allow(clippy::cast_sign_loss, clippy::cast_possible_wrap)]
                Ok(((lua_f64_to_i32(x) as u32).wrapping_shr(shift)) as i32)
            })
            .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        let arshift = lua
            .create_function(|_, (x, n): (f64, f64)| {
                #[allow(clippy::cast_sign_loss)]
                let shift = (lua_f64_to_i32(n) as u32) & 31;
                Ok(lua_f64_to_i32(x).wrapping_shr(shift))
            })
            .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
        let tohex = lua
            .create_function(|_, (x, n): (f64, Option<i32>)| {
                #[allow(clippy::cast_sign_loss)]
                let u = lua_f64_to_i32(x) as u32;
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
        let _ = bit_tbl.set("tohex", tohex);
        let _ = globals.set("bit", bit_tbl);
    }

    Ok(())
}

fn set_line_globals(
    lua: &Lua,
    line: &PreprocessedLine,
    orig_ev: &AssEvent,
    karaskel_out: &KaraskelOutput,
) -> Result<(), KaraError> {
    let tbl = lua
        .create_table()
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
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
    let _ = tbl.set("style", orig_ev.style());
    let _ = tbl.set("text_stripped", karaskel_out.line_text(line));
    let _ = tbl.set("layer", orig_ev.layer());
    let globals = lua.globals();
    let _ = globals.set("line", tbl.clone());
    let _ = globals.set("orgline", tbl);
    Ok(())
}

fn set_syl_globals(
    lua: &Lua,
    line: &PreprocessedLine,
    syl: &KaraskelSyllable,
    syl_text: &str,
) -> Result<(), KaraError> {
    let tbl = lua
        .create_table()
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let _ = tbl.set("i", syl.i);
    let _ = tbl.set("start_time", syl.start_time);
    let _ = tbl.set("end_time", syl.end_time);
    let _ = tbl.set("duration", syl.duration);
    let _ = tbl.set("left", syl.left);
    let _ = tbl.set("center", syl.center);
    let _ = tbl.set("right", syl.right);
    let _ = tbl.set("width", syl.width);
    let _ = tbl.set("height", syl.height);
    let _ = tbl.set("x", line.left + syl.center);
    let _ = tbl.set("y", line.middle);
    let _ = tbl.set("text_stripped", syl_text);
    let globals = lua.globals();
    let _ = globals.set("syl", tbl.clone());
    let _ = globals.set("basesyl", tbl);
    Ok(())
}

fn set_furi_globals(
    lua: &Lua,
    line: &PreprocessedLine,
    syl_i: usize,
    furi: &FuriganaEntry,
    furi_text: &str,
) -> Result<(), KaraError> {
    let tbl = lua
        .create_table()
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let _ = tbl.set("i", syl_i);
    let _ = tbl.set("start_time", furi.start_time);
    let _ = tbl.set("end_time", furi.end_time);
    let _ = tbl.set("duration", furi.duration);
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
    let _ = tbl.set("text_stripped", furi_text);
    let globals = lua.globals();
    let _ = globals.set("syl", tbl.clone());
    let _ = globals.set("basesyl", tbl);
    Ok(())
}

fn parse_template_line(
    line_index: usize,
    ev: &AssEvent,
    expr_sources: &mut Vec<(usize, String)>,
) -> Option<ParsedTemplate> {
    if ev.kind() != EventKind::Comment {
        return None;
    }
    let first = ev.effect().split_whitespace().next()?;
    let kind = if first.eq_ignore_ascii_case("code") {
        RuleKind::Code
    } else if first.eq_ignore_ascii_case("template") {
        RuleKind::Template
    } else if first.eq_ignore_ascii_case("mixin") {
        RuleKind::Mixin
    } else {
        return None;
    };
    let mut pt = ParsedTemplate {
        line_index,
        kind,
        style: ev.style().to_owned(),
        layer: ev.layer(),
        text: ev.text().to_owned(),
        once: false,
        is_line: false,
        is_pre_line: false,
        is_syl: false,
        is_char: false,
        is_furi: false,
        is_multi: false,
        noblank: false,
        notext: false,
        keeptags: false,
        repeat: false,
        nokeepbreak: false,
        all: false,
        loops: 1,
        fx: None,
        fxgroup: None,
        compiled_segments: Vec::new(),
    };

    let tokens: Vec<&str> = ev.effect().split_whitespace().collect();
    let mut i = 1usize;
    while i < tokens.len() {
        match tokens[i].to_ascii_lowercase().as_str() {
            "once" => pt.once = true,
            "line" => pt.is_line = true,
            "pre-line" => pt.is_pre_line = true,
            "syl" => pt.is_syl = true,
            "char" => pt.is_char = true,
            "furi" => pt.is_furi = true,
            "multi" => pt.is_multi = true,
            "noblank" => pt.noblank = true,
            "notext" => pt.notext = true,
            "keeptags" => pt.keeptags = true,
            "repeat" => pt.repeat = true,
            "nokeepbreak" => pt.nokeepbreak = true,
            "all" => pt.all = true,
            "loop" => {
                if let Some(next) = tokens.get(i + 1)
                    && let Ok(n) = next.parse::<usize>()
                {
                    pt.loops = n.max(1);
                    i += 1;
                }
            }
            "fx" => {
                if let Some(next) = tokens.get(i + 1) {
                    pt.fx = Some((*next).to_owned());
                    i += 1;
                }
            }
            "fxgroup" => {
                if let Some(next) = tokens.get(i + 1) {
                    pt.fxgroup = Some((*next).to_owned());
                    i += 1;
                }
            }
            _ => {}
        }
        i += 1;
    }

    if pt.kind == RuleKind::Template
        && !pt.is_line
        && !pt.is_pre_line
        && !pt.is_syl
        && !pt.is_char
        && !pt.is_furi
    {
        pt.is_syl = true;
    }

    if pt.kind != RuleKind::Code {
        pt.compiled_segments = parse_template_segments(ev.text(), line_index, expr_sources);
    }

    Some(pt)
}

fn parse_template_segments(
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
            if let Some(rel_end) = text[i + 1..].find('!') {
                if i > lit_start {
                    segs.push(TemplateSegment::Literal(text[lit_start..i].to_owned()));
                }
                let raw = text[i + 1..i + 1 + rel_end].to_owned();
                let expr_index = expr_sources.len();
                expr_sources.push((line_index, raw.clone()));
                segs.push(TemplateSegment::Expr { expr_index, raw });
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
                    segs.push(TemplateSegment::Literal(text[lit_start..i].to_owned()));
                }
                segs.push(TemplateSegment::Var(text[i + 1..end].to_owned()));
                i = end;
                lit_start = i;
                continue;
            }
        }
        i += 1;
    }

    if lit_start < bytes.len() {
        segs.push(TemplateSegment::Literal(text[lit_start..].to_owned()));
    }
    segs
}

#[cfg(test)]
mod tests {
    use super::*;
    use ass_core::{AssStyle, parse_ass};
    use karaskel::TextMetric;

    struct MonoExtents;
    impl TextExtents for MonoExtents {
        fn extents(&self, _style: &AssStyle, text: &str) -> TextMetric {
            #[allow(clippy::cast_precision_loss)]
            let width = (text.chars().count() as f64) * 20.0;
            TextMetric {
                width,
                height: 40.0,
                descent: 8.0,
                ext_lead: 0.0,
            }
        }
    }

    fn run_ass(ass: &str) -> (ScriptFile, RunReport) {
        let mut script = parse_ass(ass).value;
        let engine = KaraTemplater::new(EngineConfig::default());
        let report = engine
            .apply(&mut script, &MonoExtents)
            .expect("kara-templater apply");
        (script, report)
    }

    fn fx_lines(script: &ScriptFile) -> Vec<&AssEvent> {
        script
            .events()
            .filter(|e| e.kind() == EventKind::Dialogue && e.effect() == "fx")
            .collect()
    }

    fn base_header() -> &'static str {
        "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n\
         [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Default,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\
         Style: Romaji,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\
         Style: Romaji-furigana,Arial,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,1,1,2,10,10,10,1\n\n\
         [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n"
    }

    #[test]
    #[allow(clippy::similar_names, clippy::too_many_lines)]
    fn corpus_of_16_classic_karaoke_templates() {
        // 1. Classic syl position + inline vars (verify no double `line.left` offset!)
        let ass1 = format!(
            "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,{{\\an5\\pos($x,$y)\\t($sstart,$send,\\fscx120)}}\n\
             Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,karaoke,{{\\k50}}ka{{\\k50}}ra\n",
            base_header()
        );
        let (s1, r1) = run_ass(&ass1);
        assert_eq!(r1.generated_fx_lines, 2);
        // PlayResX=1920, width=80 -> line.left=920 -> "ka" center=940, "ra" center=980.
        assert!(fx_lines(&s1)[0].text().contains("\\pos(940,1050)"));
        assert!(fx_lines(&s1)[0].text().contains("\\t(0,500,\\fscx120)}ka"));
        assert!(fx_lines(&s1)[1].text().contains("\\pos(980,1050)"));
        assert!(
            fx_lines(&s1)[1]
                .text()
                .contains("\\t(500,1000,\\fscx120)}ra")
        );

        // 2. retime("syl", 0, 0) + fade
        let ass2 = format!(
            "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,!retime(\"syl\",0,0)!{{\\fad(50,50)}}\n\
             Dialogue: 0,0:00:02.00,0:00:04.00,Default,,0,0,0,karaoke,{{\\k60}}A{{\\k40}}B\n",
            base_header()
        );
        let (s2, _) = run_ass(&ass2);
        let f2 = fx_lines(&s2);
        assert_eq!(f2[0].start().as_cs(), 200);
        assert_eq!(f2[0].end().as_cs(), 260);
        assert_eq!(f2[1].start().as_cs(), 260);
        assert_eq!(f2[1].end().as_cs(), 300);

        // 3. retime("preline", -300, 0) + retime("postline", 0, 300)
        let ass3 = format!(
            "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template line,!retime(\"preline\",-300,0)!{{\\fad(300,0)}}\n\
             Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template line,!retime(\"postline\",0,300)!{{\\fad(0,300)}}\n\
             Dialogue: 0,0:00:05.00,0:00:08.00,Default,,0,0,0,karaoke,{{\\k100}}Hello\n",
            base_header()
        );
        let (s3, r3) = run_ass(&ass3);
        assert_eq!(r3.generated_fx_lines, 2);
        assert_eq!(fx_lines(&s3)[0].start().as_cs(), 470);
        assert_eq!(fx_lines(&s3)[0].end().as_cs(), 500);
        assert_eq!(fx_lines(&s3)[1].start().as_cs(), 800);
        assert_eq!(fx_lines(&s3)[1].end().as_cs(), 830);

        // 4. char-by-char wave with $ci / $cn and advancing per-char $left
        let ass4 = format!(
            "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template char,{{\\pos($left,$y)\\bord!$ci*2!}}\n\
             Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}abc\n",
            base_header()
        );
        let (s4, r4) = run_ass(&ass4);
        assert_eq!(r4.generated_fx_lines, 3);
        // width=60 -> line.left=930; chars at 930, 950, 970.
        assert_eq!(fx_lines(&s4)[0].text(), "{\\pos(930,1050)\\bord2}a");
        assert_eq!(fx_lines(&s4)[1].text(), "{\\pos(950,1050)\\bord4}b");
        assert_eq!(fx_lines(&s4)[2].text(), "{\\pos(970,1050)\\bord6}c");

        // 5. loop 4 particles with !j! and !maxj!
        let ass5 = format!(
            "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl loop 4,{{\\blur!j!}}\n\
             Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}hi\n",
            base_header()
        );
        let (s5, r5) = run_ass(&ass5);
        assert_eq!(r5.generated_fx_lines, 4);
        assert_eq!(fx_lines(&s5)[3].text(), "{\\blur4}hi");

        // 6. maxloop(3) dynamic loop count
        let ass6 = format!(
            "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,!maxloop(3)!{{\\frz!j*10!}}\n\
             Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}yo\n",
            base_header()
        );
        let (_, r6) = run_ass(&ass6);
        assert_eq!(r6.generated_fx_lines, 3);

        // 7. code once helper function + expression call
        let ass7 = format!(
            "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,function dbl(v) return v * 2 end\n\
             Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,{{\\fs!dbl(24)!}}\n\
             Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}ok\n",
            base_header()
        );
        let (s7, _) = run_ass(&ass7);
        assert_eq!(fx_lines(&s7)[0].text(), "{\\fs48}ok");

        // 8. relayer + restyle
        let ass8 = format!(
            "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,!relayer(5)!!restyle(\"Romaji\")!{{\\b1}}\n\
             Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}x\n",
            base_header()
        );
        let (s8, _) = run_ass(&ass8);
        assert_eq!(fx_lines(&s8)[0].layer(), 5);
        assert_eq!(fx_lines(&s8)[0].style(), "Romaji");

        // 9. fxgroup conditional gating
        let ass9 = format!(
            "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,fxgroup.off = false; fxgroup.on = true\n\
             Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl fxgroup off,{{\\b1}}\n\
             Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl fxgroup on,{{\\i1}}\n\
             Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}z\n",
            base_header()
        );
        let (s9, r9) = run_ass(&ass9);
        assert_eq!(r9.generated_fx_lines, 1);
        assert_eq!(fx_lines(&s9)[0].text(), "{\\i1}z");

        // 10. noblank skips whitespace syllables
        let ass10 = format!(
            "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl noblank,{{\\b1}}\n\
             Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,karaoke,{{\\k30}}a{{\\k20}} {{\\k30}}b\n",
            base_header()
        );
        let (_, r10) = run_ass(&ass10);
        assert_eq!(r10.generated_fx_lines, 2);

        // 11. notext for vector drawing particles
        let ass11 = format!(
            "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl notext,{{\\p1}}m 0 0 l 10 0 10 10 0 10\n\
             Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}hidden\n",
            base_header()
        );
        let (s11, _) = run_ass(&ass11);
        assert!(!fx_lines(&s11)[0].text().contains("hidden"));

        // 12. mixin appends extra tags to template syl
        let ass12 = format!(
            "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,{{\\an5}}\n\
             Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,mixin syl,{{\\blur2}}\n\
             Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}m\n",
            base_header()
        );
        let (s12, _) = run_ass(&ass12);
        assert_eq!(fx_lines(&s12)[0].text(), "{\\an5}{\\blur2}m");

        // 13. template all matches any style
        let ass13 = format!(
            "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template line all,{{\\fad(100,100)}}\n\
             Dialogue: 0,0:00:01.00,0:00:02.00,Romaji,,0,0,0,karaoke,{{\\k50}}r\n",
            base_header()
        );
        let (_, r13) = run_ass(&ass13);
        assert_eq!(r13.generated_fx_lines, 1);

        // 14. keeptags preserves original line tags
        let ass14 = format!(
            "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template line keeptags,{{\\an8}}\n\
             Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\i1\\k50}}hi\n",
            base_header()
        );
        let (s14, _) = run_ass(&ass14);
        assert!(fx_lines(&s14)[0].text().contains("\\i1"));

        // 15. retime("start2syl", 0, 0) + retime("syl2end", 0, 0)
        let ass15 = format!(
            "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,!retime(\"start2syl\",0,0)!{{\\1c&HFFFFFF&}}\n\
             Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,!retime(\"syl2end\",0,0)!{{\\1c&H00FFFF&}}\n\
             Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,karaoke,{{\\k50}}a{{\\k50}}b\n",
            base_header()
        );
        let (s15, r15) = run_ass(&ass15);
        assert_eq!(r15.generated_fx_lines, 4);
        assert_eq!(fx_lines(&s15)[3].end().as_cs(), 300);

        // 16. Idempotent regeneration (strip old fx + restore karaoke + re-apply)
        let mut s16 = s1;
        let engine = KaraTemplater::new(EngineConfig::default());
        let r16 = engine.apply(&mut s16, &MonoExtents).expect("regen");
        assert_eq!(r16.stripped_fx_lines, 2);
        assert_eq!(r16.generated_fx_lines, 2);
        assert_eq!(fx_lines(&s16).len(), 2);
    }

    #[test]
    fn code_syl_runs_once_per_syllable_and_controls_fxgroup() {
        let ass = format!(
            "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code syl,n = (n or 0) + 1; fxgroup.even = (syl.i % 2 == 0)\n\
             Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,{{\\t(!n!,!n!,\\b1)}}\n\
             Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl fxgroup even,{{\\i1}}\n\
             Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,karaoke,{{\\k50}}a{{\\k50}}b\n",
            base_header()
        );
        let (script, report) = run_ass(&ass);
        let fxs = fx_lines(&script);
        assert_eq!(report.generated_fx_lines, 3);
        assert_eq!(fxs[0].text(), r"{\t(1,1,\b1)}a");
        assert_eq!(fxs[1].text(), r"{\t(2,2,\b1)}b");
        assert_eq!(fxs[2].text(), r"{\i1}b");
    }

    #[test]
    fn furi_preline_multi_retime_and_error_atomicity() {
        // Furigana uses Romaji-furigana style and Y above line.top (1030).
        let ass_furi = format!(
            "{}Comment: 0,0:00:00.00,0:00:00.00,Romaji,,0,0,0,template furi,{{\\pos($left,$y)}}\n\
             Dialogue: 0,0:00:01.00,0:00:02.00,Romaji,,0,0,0,karaoke,{{\\k50}}夢|<ゆめ\n",
            base_header()
        );
        let (sf, _) = run_ass(&ass_furi);
        let ff = fx_lines(&sf);
        assert_eq!(ff.len(), 1);
        assert_eq!(ff[0].style(), "Romaji-furigana");
        // line.top = 1080 - 10 - 40 = 1030; furi height = 40 -> furi.middle = 1010.
        assert_eq!(ff[0].text(), r"{\pos(950,1010)}ゆめ");

        // pre-line preserves original \k tags.
        let ass_pre = format!(
            "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template pre-line,{{\\fad(200,200)}}\n\
             Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}ka{{\\k50}}ra\n",
            base_header()
        );
        let (sp, _) = run_ass(&ass_pre);
        assert_eq!(fx_lines(&sp)[0].text(), r"{\fad(200,200)}{\k50}ka{\k50}ra");

        // template syl multi runs once per highlight slice.
        let ass_multi = format!(
            "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl multi,!retime(\"syl\",0,0)!{{\\b1}}\n\
             Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,karaoke,{{\\k50}}星{{\\k40}}#\n",
            base_header()
        );
        let (sm, rm) = run_ass(&ass_multi);
        assert_eq!(rm.generated_fx_lines, 2);
        let fm = fx_lines(&sm);
        assert_eq!((fm[0].start().as_cs(), fm[0].end().as_cs()), (100, 150));
        assert_eq!((fm[1].start().as_cs(), fm[1].end().as_cs()), (150, 190));

        // template line retime("syl", 0, 0) and $sstart/$send do not double-add line.start_ms.
        let ass_rt = format!(
            "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template line,!retime(\"syl\",0,0)!$sstart,$send,\n\
             Dialogue: 0,0:00:05.00,0:00:07.00,Default,,0,0,0,karaoke,{{\\k200}}hi\n",
            base_header()
        );
        let (sr, _) = run_ass(&ass_rt);
        let fr = fx_lines(&sr);
        assert_eq!((fr[0].start().as_cs(), fr[0].end().as_cs()), (500, 700));
        assert_eq!(fr[0].text(), "0,2000,hi");

        // Lua error must not strip existing fx lines from `script`.
        let ass_err = format!(
            "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,error(\"boom\")\n\
             Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,fx,existing_fx\n",
            base_header()
        );
        let mut s_err = parse_ass(&ass_err).value;
        assert!(
            KaraTemplater::new(EngineConfig::default())
                .apply(&mut s_err, &MonoExtents)
                .is_err()
        );
        assert_eq!(fx_lines(&s_err).len(), 1);
        assert_eq!(fx_lines(&s_err)[0].text(), "existing_fx");
    }

    #[test]
    fn sandbox_blocks_io_os_loadlib_and_infinite_loops() {
        // Blocked io/os
        let ass_io = format!(
            "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,io.open(\"secret\")\n\
             Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}a\n",
            base_header()
        );
        let mut s = parse_ass(&ass_io).value;
        let err = KaraTemplater::new(EngineConfig::default())
            .apply(&mut s, &MonoExtents)
            .expect_err("io must be blocked");
        assert!(matches!(err, KaraError::LuaError { line_index: 0, .. }));

        // Infinite loop aborted by instruction budget
        let ass_loop = format!(
            "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,while true do end\n\
             Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}a\n",
            base_header()
        );
        let mut s2 = parse_ass(&ass_loop).value;
        let cfg = EngineConfig {
            max_instructions: 50_000,
            ..EngineConfig::default()
        };
        let err2 = KaraTemplater::new(cfg)
            .apply(&mut s2, &MonoExtents)
            .expect_err("infinite loop must time out");
        assert!(matches!(err2, KaraError::LuaError { line_index: 0, .. }));
    }

    #[test]
    fn bit_library_compat_works_under_lua51_and_luajit() {
        let ass = format!(
            "{}{}",
            base_header(),
            r"Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,{\1c&H!bit.tohex(bit.bor(bit.lshift(0x12,8),0x34), -4)!&\2c&H!bit.tohex(bit.band(0xFF0000AB, 0xFF), -2)!&}
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{\k50}bit
"
        );
        let (script, report) = run_ass(&ass);
        assert_eq!(report.generated_fx_lines, 1);
        assert_eq!(fx_lines(&script)[0].text(), r"{\1c&H1234&\2c&HAB&}bit");
    }
}
