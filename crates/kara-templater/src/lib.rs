//! Karaoke Templater engine compatible with Aegisub 3.5.1's `kara-templater.lua` semantics,
//! powered by sandboxed vendored `LuaJIT` / Lua 5.1 (`mlua`) and `karaskel` preprocessing.
//!
//! Reference: Aegisub `automation/autoload/kara-templater.lua` (classes `code`/`template`/`mixin`,
//! modifiers, inline `$variables`, inline `!expressions!`, `retime`/`relayer`/`restyle`/`maxloop`/
//! `loopctl`, `fxgroup`, `"fx"` effect tagging, and regeneration).

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

#[cfg(all(feature = "lua51", feature = "luajit"))]
compile_error!("Enable only one of `lua51` or `luajit`");

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::io::Write as _;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use ass_core::{AssEvent, AssStyle, AssTime, EventKind, ScriptFile};
use karaskel::{
    FuriganaEntry, KaraskelOutput, KaraskelSyllable, PreprocessedLine, ScriptMeta, TemplateClass,
    TemplateKind, TextExtents, classify_template_effect, collect_head, preprocess_script_into,
};
use mlua::{Function, HookTriggers, Lua, Table, Value, VmState};
use template_doctor::{Diagnostic, Severity, lint_script};
use thiserror::Error;

/// Maximum number of loop iterations permitted for a single template unit (`loop N`, `maxloop(N)`,
/// or `loopctl`) to prevent runaway / `DoS` templates.
pub const MAX_TEMPLATE_LOOPS: usize = 10_000;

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

    /// Karaoke Templater Apply was invoked targeting the second subtitle.
    #[error(
        "Karaoke Templater Apply is only available on the main subtitle and is disabled for the second subtitle"
    )]
    DisabledForSecondSubtitle,
}

/// Ensures Karaoke Templater Apply is only run against the main subtitle.
///
/// # Errors
/// Returns [`KaraError::DisabledForSecondSubtitle`] when `is_second_subtitle` is `true`.
pub const fn ensure_main_subtitle_target(is_second_subtitle: bool) -> Result<(), KaraError> {
    if is_second_subtitle {
        Err(KaraError::DisabledForSecondSubtitle)
    } else {
        Ok(())
    }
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

/// Extended template modifiers parsed from the ASS `Effect` field.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
struct ParsedTemplate {
    line_index: usize,
    kind: TemplateKind,
    class: TemplateClass,
    style: String,
    layer: i32,
    start_ms: i64,
    end_ms: i64,
    text: String,
    is_line_mode: bool,
    is_syl_mode: bool,
    is_char: bool,
    is_furi: bool,
    is_multi: bool,
    noblank: bool,
    notext: bool,
    keeptags: bool,
    nobase: bool,
    notime: bool,
    nokeepbreak: bool,
    all: bool,
    loops: usize,
    fx: Option<String>,
    fxgroup: Option<String>,
    compiled_segments: Vec<TemplateSegment>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RetimeMode {
    Abs,
    Preline,
    Line,
    Start2Syl,
    Presyl,
    Syl,
    Postsyl,
    Syl2End,
    Postline,
    SylPct,
    Delta,
}

impl RetimeMode {
    fn from_str(s: &str) -> Option<Self> {
        match s {
            "abs" | "set" => Some(Self::Abs),
            "preline" => Some(Self::Preline),
            "line" => Some(Self::Line),
            "start2syl" => Some(Self::Start2Syl),
            "presyl" => Some(Self::Presyl),
            "syl" => Some(Self::Syl),
            "postsyl" => Some(Self::Postsyl),
            "syl2end" => Some(Self::Syl2End),
            "postline" => Some(Self::Postline),
            "sylpct" => Some(Self::SylPct),
            "delta" => Some(Self::Delta),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InlineVar {
    Start,
    End,
    Dur,
    Mid,
    LStart,
    LEnd,
    LDur,
    LMid,
    SStart,
    SEnd,
    SDur,
    SMid,
    KDur,
    Si,
    Sn,
    Li,
    Ln,
    Ci,
    Cn,
    CStart,
    CEnd,
    CMid,
    CDur,
    CX,
    CY,
    CLeft,
    CCenter,
    CRight,
    CTop,
    CMiddle,
    CBottom,
    CWidth,
    CHeight,
    Fi,
    Fn,
    FStart,
    FEnd,
    FMid,
    FDur,
    FX,
    FY,
    FLeft,
    FCenter,
    FRight,
    FTop,
    FMiddle,
    FBottom,
    FWidth,
    FHeight,
    J,
    MaxJ,
    Layer,
    Style,
    LStyle,
    Actor,
    Effect,
    MarginL,
    MarginR,
    MarginV,
    X,
    Y,
    Left,
    Right,
    Top,
    Bottom,
    Width,
    Height,
    LX,
    LY,
    LLeft,
    LRight,
    LTop,
    LBottom,
    LWidth,
    LHeight,
    SX,
    SY,
    SLeft,
    SCenter,
    SRight,
    STop,
    SMiddle,
    SBottom,
    SWidth,
    SHeight,
    ResX,
    ResY,
    Ascent,
    Descent,
    ExtLead,
    Text,
}

impl InlineVar {
    #[allow(clippy::too_many_lines)]
    fn from_str_ci(name: &str) -> Option<Self> {
        let bytes = name.as_bytes();
        if bytes.len() > 24 {
            return None;
        }
        let mut buf = [0u8; 24];
        for (i, &b) in bytes.iter().enumerate() {
            buf[i] = b.to_ascii_lowercase();
        }
        let lower = std::str::from_utf8(&buf[..bytes.len()]).ok()?;
        Some(match lower {
            "start" => Self::Start,
            "end" => Self::End,
            "dur" => Self::Dur,
            "mid" => Self::Mid,
            "lstart" => Self::LStart,
            "lend" => Self::LEnd,
            "ldur" => Self::LDur,
            "lmid" => Self::LMid,
            "sstart" | "syl_start" => Self::SStart,
            "send" | "syl_end" => Self::SEnd,
            "sdur" | "syl_dur" => Self::SDur,
            "smid" | "syl_mid" => Self::SMid,
            "kdur" | "skdur" => Self::KDur,
            "si" | "syl_i" => Self::Si,
            "syln" | "sn" | "syl_n" => Self::Sn,
            "li" => Self::Li,
            "ln" => Self::Ln,
            "ci" => Self::Ci,
            "cn" => Self::Cn,
            "cstart" => Self::CStart,
            "cend" => Self::CEnd,
            "cmid" => Self::CMid,
            "cdur" => Self::CDur,
            "cx" => Self::CX,
            "cy" => Self::CY,
            "cleft" => Self::CLeft,
            "ccenter" => Self::CCenter,
            "cright" => Self::CRight,
            "ctop" => Self::CTop,
            "cmiddle" => Self::CMiddle,
            "cbottom" => Self::CBottom,
            "cwidth" => Self::CWidth,
            "cheight" => Self::CHeight,
            "fi" => Self::Fi,
            "fn" => Self::Fn,
            "fstart" => Self::FStart,
            "fend" => Self::FEnd,
            "fmid" => Self::FMid,
            "fdur" => Self::FDur,
            "fx" => Self::FX,
            "fy" => Self::FY,
            "fleft" => Self::FLeft,
            "fcenter" => Self::FCenter,
            "fright" => Self::FRight,
            "ftop" => Self::FTop,
            "fmiddle" => Self::FMiddle,
            "fbottom" => Self::FBottom,
            "fwidth" => Self::FWidth,
            "fheight" => Self::FHeight,
            "j" | "loop" => Self::J,
            "maxj" | "maxloop" => Self::MaxJ,
            "layer" => Self::Layer,
            "style" => Self::Style,
            "lstyle" => Self::LStyle,
            "actor" => Self::Actor,
            "effect" => Self::Effect,
            "margin_l" => Self::MarginL,
            "margin_r" => Self::MarginR,
            "margin_v" => Self::MarginV,
            "x" | "center" => Self::X,
            "y" | "middle" => Self::Y,
            "left" => Self::Left,
            "right" => Self::Right,
            "top" => Self::Top,
            "bottom" => Self::Bottom,
            "width" => Self::Width,
            "height" => Self::Height,
            "lx" | "lcenter" => Self::LX,
            "ly" | "lmiddle" => Self::LY,
            "lleft" => Self::LLeft,
            "lright" => Self::LRight,
            "ltop" => Self::LTop,
            "lbottom" => Self::LBottom,
            "lwidth" => Self::LWidth,
            "lheight" => Self::LHeight,
            "sx" => Self::SX,
            "sy" => Self::SY,
            "sleft" => Self::SLeft,
            "scenter" => Self::SCenter,
            "sright" => Self::SRight,
            "stop" => Self::STop,
            "smiddle" => Self::SMiddle,
            "sbottom" => Self::SBottom,
            "swidth" => Self::SWidth,
            "sheight" => Self::SHeight,
            "resx" | "xres" | "meta_res_x" => Self::ResX,
            "resy" | "yres" | "meta_res_y" => Self::ResY,
            "ascent" => Self::Ascent,
            "descent" => Self::Descent,
            "extlead" => Self::ExtLead,
            "text" | "syl_text" | "char_text" | "furi_text" => Self::Text,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone)]
enum TemplateSegment {
    Literal(String),
    Var(InlineVar),
    UnknownVar(String),
    FastRetime {
        expr_index: usize,
        mode: RetimeMode,
        s_adj: f64,
        e_adj: f64,
    },
    Expr {
        reads_line: bool,
        expr_index: usize,
        raw: String,
    },
}

/// Mutable per-output-line state manipulated by `retime()`, `relayer()`, `restyle()`, `maxloop()`, `loopctl()`.
#[derive(Debug, Clone)]
struct LineControl {
    start_ms: i64,
    end_ms: i64,
    retimed: bool,
    layer: i32,
    style: String,
    max_loops: usize,
    next_j: Option<usize>,
    line_start_ms: i64,
    line_end_ms: i64,
    syl_start_ms: i64,
    syl_end_ms: i64,
}

#[derive(Clone)]
struct LuaEnvTables {
    line: Table,
    orgline: Table,
    syl: Table,
    basesyl: Table,
}

/// Removes all previously generated `Effect == "fx"` lines and restores commented-out `karaoke`
/// source lines back to `Dialogue` (matching Aegisub 3.5.1 regeneration) in O(N).
pub fn strip_fx_lines(script: &mut ScriptFile) -> usize {
    let Some(ev_sec) = script.events_section_mut() else {
        return 0;
    };
    let mut to_remove = Vec::new();
    for (idx, ev) in ev_sec.events_mut().enumerate() {
        let eff = ev.effect().trim();
        if eff.eq_ignore_ascii_case("fx") {
            to_remove.push(idx);
        } else if ev.kind() == EventKind::Comment && eff.eq_ignore_ascii_case("karaoke") {
            ev.set_kind(EventKind::Dialogue);
        }
    }
    let removed = to_remove.len();
    if removed > 0 {
        let _ = ev_sec.remove_events_by_sorted_indices(&to_remove);
    }
    removed
}

/// Evaluates `inline_var` into `out` without allocating.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn write_inline_var(
    var: InlineVar,
    out: &mut String,
    line: &PreprocessedLine,
    orig_ev: &AssEvent,
    line_style: &AssStyle,
    li: usize,
    ln: usize,
    syl: Option<&KaraskelSyllable>,
    furi: Option<&FuriganaEntry>,
    ctl: &LineControl,
    j: usize,
    maxj: usize,
    ci: usize,
    cn: usize,
    fi: usize,
    fn_count: usize,
    char_text: Option<&str>,
    meta: &ScriptMeta,
    karaskel_out: &KaraskelOutput,
) {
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
        InlineVar::Start => {
            if !ctl.retimed && (syl.is_some() || furi.is_some()) {
                let _ = write!(out, "{s_start}");
            } else {
                let _ = write!(out, "{}", ctl.start_ms);
            }
        }
        InlineVar::End => {
            if !ctl.retimed && (syl.is_some() || furi.is_some()) {
                let _ = write!(out, "{s_end}");
            } else {
                let _ = write!(out, "{}", ctl.end_ms);
            }
        }
        InlineVar::Dur => {
            if !ctl.retimed && (syl.is_some() || furi.is_some()) {
                let _ = write!(out, "{s_dur}");
            } else {
                let _ = write!(out, "{}", ctl.end_ms - ctl.start_ms);
            }
        }
        InlineVar::Mid => {
            if !ctl.retimed && (syl.is_some() || furi.is_some()) {
                let _ = write!(out, "{s_mid}");
            } else {
                let _ = write!(out, "{}", i64::midpoint(ctl.start_ms, ctl.end_ms));
            }
        }
        InlineVar::LStart => {
            let _ = write!(out, "{}", line.start_ms);
        }
        InlineVar::LEnd => {
            let _ = write!(out, "{}", line.end_ms);
        }
        InlineVar::LDur => {
            let _ = write!(out, "{}", line.duration_ms);
        }
        InlineVar::LMid => {
            let _ = write!(out, "{l_mid}");
        }
        InlineVar::SStart | InlineVar::CStart => {
            let _ = write!(out, "{s_start}");
        }
        InlineVar::SEnd | InlineVar::CEnd => {
            let _ = write!(out, "{s_end}");
        }
        InlineVar::SDur | InlineVar::CDur => {
            let _ = write!(out, "{s_dur}");
        }
        InlineVar::SMid | InlineVar::CMid => {
            let _ = write!(out, "{s_mid}");
        }
        InlineVar::KDur => {
            let _ = write!(out, "{}", s_dur / 10);
        }
        InlineVar::Si => {
            let _ = write!(out, "{}", syl.map_or(0, |s| s.i));
        }
        InlineVar::Sn => {
            let _ = write!(out, "{}", karaskel_out.line_syllables(line).len());
        }
        InlineVar::Li => {
            let _ = write!(out, "{li}");
        }
        InlineVar::Ln => {
            let _ = write!(out, "{ln}");
        }
        InlineVar::Ci => {
            let _ = write!(out, "{ci}");
        }
        InlineVar::Cn => {
            let _ = write!(out, "{cn}");
        }
        InlineVar::Fi => {
            let _ = write!(out, "{fi}");
        }
        InlineVar::Fn => {
            let _ = write!(out, "{fn_count}");
        }
        InlineVar::FStart => {
            let _ = write!(out, "{}", furi.map_or(s_start, |f| f.start_time));
        }
        InlineVar::FEnd => {
            let _ = write!(out, "{}", furi.map_or(s_end, |f| f.end_time));
        }
        InlineVar::FMid => {
            let v = furi.map_or(s_mid, |f| f.start_time + f.duration / 2);
            let _ = write!(out, "{v}");
        }
        InlineVar::FDur => {
            let _ = write!(out, "{}", furi.map_or(s_dur, |f| f.duration));
        }
        InlineVar::FX | InlineVar::FCenter => {
            format_num(out, furi.map_or(line.center, |f| line.left + f.center));
        }
        InlineVar::FY | InlineVar::FMiddle => {
            format_num(out, furi.map_or(line.middle, |f| f.middle));
        }
        InlineVar::FLeft => {
            format_num(out, furi.map_or(line.left, |f| line.left + f.left));
        }
        InlineVar::FRight => {
            format_num(out, furi.map_or(line.right, |f| line.left + f.right));
        }
        InlineVar::FTop => format_num(out, furi.map_or(line.top, |f| f.top)),
        InlineVar::FBottom => format_num(out, furi.map_or(line.bottom, |f| f.bottom)),
        InlineVar::FWidth => format_num(out, furi.map_or(line.width, |f| f.width)),
        InlineVar::FHeight => format_num(out, furi.map_or(line.height, |f| f.height)),
        InlineVar::J => {
            let _ = write!(out, "{j}");
        }
        InlineVar::MaxJ => {
            let _ = write!(out, "{maxj}");
        }
        InlineVar::Layer => {
            let _ = write!(out, "{}", ctl.layer);
        }
        InlineVar::Style => out.push_str(&ctl.style),
        InlineVar::LStyle => out.push_str(orig_ev.style()),
        InlineVar::Actor => out.push_str(orig_ev.name()),
        InlineVar::Effect => out.push_str(orig_ev.effect()),
        InlineVar::MarginL => {
            let m = if orig_ev.margin_l() > 0 {
                orig_ev.margin_l()
            } else {
                line_style.margin_l()
            };
            let _ = write!(out, "{m}");
        }
        InlineVar::MarginR => {
            let m = if orig_ev.margin_r() > 0 {
                orig_ev.margin_r()
            } else {
                line_style.margin_r()
            };
            let _ = write!(out, "{m}");
        }
        InlineVar::MarginV => {
            let m = if orig_ev.margin_v() > 0 {
                orig_ev.margin_v()
            } else {
                line_style.margin_v()
            };
            let _ = write!(out, "{m}");
        }
        InlineVar::X => {
            let v = furi.map_or_else(
                || syl.map_or(line.x, |s| line.left + s.center),
                |f| line.left + f.center,
            );
            format_num(out, v);
        }
        InlineVar::Y => {
            let v = furi.map_or_else(
                || if syl.is_some() { line.middle } else { line.y },
                |f| f.middle,
            );
            format_num(out, v);
        }
        InlineVar::Left => {
            let v = furi.map_or_else(
                || syl.map_or(line.left, |s| line.left + s.left),
                |f| line.left + f.left,
            );
            format_num(out, v);
        }
        InlineVar::Right => {
            let v = furi.map_or_else(
                || syl.map_or(line.right, |s| line.left + s.right),
                |f| line.left + f.right,
            );
            format_num(out, v);
        }
        InlineVar::Top => format_num(out, furi.map_or(line.top, |f| f.top)),
        InlineVar::Bottom => format_num(out, furi.map_or(line.bottom, |f| f.bottom)),
        InlineVar::Width => {
            let v = furi.map_or_else(|| syl.map_or(line.width, |s| s.width), |f| f.width);
            format_num(out, v);
        }
        InlineVar::Height => {
            let v = furi.map_or_else(|| syl.map_or(line.height, |s| s.height), |f| f.height);
            format_num(out, v);
        }
        InlineVar::LX => format_num(out, line.center),
        InlineVar::LY | InlineVar::SY | InlineVar::SMiddle | InlineVar::CY | InlineVar::CMiddle => {
            format_num(out, line.middle);
        }
        InlineVar::LLeft => format_num(out, line.left),
        InlineVar::LRight => format_num(out, line.right),
        InlineVar::LTop | InlineVar::CTop | InlineVar::STop => format_num(out, line.top),
        InlineVar::LBottom | InlineVar::CBottom | InlineVar::SBottom => {
            format_num(out, line.bottom);
        }
        InlineVar::LWidth => format_num(out, line.width),
        InlineVar::LHeight => format_num(out, line.height),
        InlineVar::SX | InlineVar::SCenter | InlineVar::CX | InlineVar::CCenter => {
            format_num(out, syl.map_or(line.center, |s| line.left + s.center));
        }
        InlineVar::SLeft | InlineVar::CLeft => {
            format_num(out, syl.map_or(line.left, |s| line.left + s.left));
        }
        InlineVar::SRight | InlineVar::CRight => {
            format_num(out, syl.map_or(line.right, |s| line.left + s.right));
        }
        InlineVar::SWidth | InlineVar::CWidth => {
            format_num(out, syl.map_or(line.width, |s| s.width));
        }
        InlineVar::SHeight | InlineVar::CHeight => {
            format_num(out, syl.map_or(line.height, |s| s.height));
        }
        InlineVar::ResX => format_num(out, meta.res_x),
        InlineVar::ResY => format_num(out, meta.res_y),
        InlineVar::Ascent => format_num(out, line.height - line.descent),
        InlineVar::Descent => format_num(out, line.descent),
        InlineVar::ExtLead => format_num(out, line.ext_lead),
        InlineVar::Text => {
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
    }
}

/// Formats `v` with full precision into `out` using a stack buffer (no heap allocation).
#[inline]
fn format_num(out: &mut String, v: f64) {
    let rounded = v.round();
    if v.is_finite() && (v - rounded).abs() < 1e-9 && rounded.abs() < 1e15 {
        #[allow(clippy::cast_possible_truncation)]
        let i = rounded as i64;
        let _ = write!(out, "{i}");
        return;
    }
    let mut buf = [0u8; 64];
    let mut cur = std::io::Cursor::new(&mut buf[..]);
    if write!(cur, "{v}").is_ok() {
        let pos = usize::try_from(cur.position()).unwrap_or(0);
        if let Ok(s) = std::str::from_utf8(&buf[..pos]) {
            out.push_str(s);
            return;
        }
    }
    let _ = write!(out, "{v}");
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

/// Applies `retime` mode to `ctl` directly in Rust.
#[inline]
fn apply_retime_ctl(ctl: &mut LineControl, mode: RetimeMode, s_adj: f64, e_adj: f64) {
    #[allow(clippy::cast_possible_truncation)]
    let sa = s_adj.round() as i64;
    #[allow(clippy::cast_possible_truncation)]
    let ea = e_adj.round() as i64;
    match mode {
        RetimeMode::Abs => {
            ctl.start_ms = sa;
            ctl.end_ms = ea;
        }
        RetimeMode::Preline => {
            ctl.start_ms = ctl.line_start_ms + sa;
            ctl.end_ms = ctl.line_start_ms + ea;
        }
        RetimeMode::Line => {
            ctl.start_ms = ctl.line_start_ms + sa;
            ctl.end_ms = ctl.line_end_ms + ea;
        }
        RetimeMode::Start2Syl => {
            ctl.start_ms = ctl.line_start_ms + sa;
            ctl.end_ms = ctl.line_start_ms + ctl.syl_start_ms + ea;
        }
        RetimeMode::Presyl => {
            let base = ctl.line_start_ms + ctl.syl_start_ms;
            ctl.start_ms = base + sa;
            ctl.end_ms = base + ea;
        }
        RetimeMode::Syl => {
            ctl.start_ms = ctl.line_start_ms + ctl.syl_start_ms + sa;
            ctl.end_ms = ctl.line_start_ms + ctl.syl_end_ms + ea;
        }
        RetimeMode::Postsyl => {
            let base = ctl.line_start_ms + ctl.syl_end_ms;
            ctl.start_ms = base + sa;
            ctl.end_ms = base + ea;
        }
        RetimeMode::Syl2End => {
            ctl.start_ms = ctl.line_start_ms + ctl.syl_end_ms + sa;
            ctl.end_ms = ctl.line_end_ms + ea;
        }
        RetimeMode::Postline => {
            ctl.start_ms = ctl.line_end_ms + sa;
            ctl.end_ms = ctl.line_end_ms + ea;
        }
        RetimeMode::SylPct => {
            let sdur = (ctl.syl_end_ms - ctl.syl_start_ms) as f64;
            #[allow(clippy::cast_possible_truncation)]
            let p0 = (sdur * s_adj / 100.0).round() as i64;
            #[allow(clippy::cast_possible_truncation)]
            let p1 = (sdur * e_adj / 100.0).round() as i64;
            ctl.start_ms = ctl.line_start_ms + ctl.syl_start_ms + p0;
            ctl.end_ms = ctl.line_start_ms + ctl.syl_start_ms + p1;
        }
        RetimeMode::Delta => {
            ctl.start_ms += sa;
            ctl.end_ms += ea;
        }
    }
    ctl.retimed = true;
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

    /// Guarded variant of [`Self::apply`] that rejects execution on the second subtitle.
    ///
    /// # Errors
    /// Returns [`KaraError::DisabledForSecondSubtitle`] when `is_second_subtitle` is `true`, or
    /// propagates any error from [`Self::apply`].
    pub fn apply_checked(
        &self,
        script: &mut ScriptFile,
        is_second_subtitle: bool,
        extents: &dyn TextExtents,
    ) -> Result<RunReport, KaraError> {
        ensure_main_subtitle_target(is_second_subtitle)?;
        self.apply(script, extents)
    }

    /// Runs `template-doctor`, strips old `"fx"` lines, executes all `code`/`template`/`mixin`
    /// lines inside a sandboxed Lua VM, and inserts the generated `"fx"` lines into `script`.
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

        // 1. Collect and partition templates, code lines, and mixins.
        let mut parsed_templates: Vec<ParsedTemplate> = Vec::new();
        let mut expr_sources: Vec<(usize, String)> = Vec::new();
        if let Some(ev_sec) = working.events_section() {
            for (idx, ev) in ev_sec.events().enumerate() {
                if let Some(pt) = parse_template_line(idx, ev, &mut expr_sources) {
                    parsed_templates.push(pt);
                }
            }
        }

        let mut code_once: Vec<usize> = Vec::new();
        let mut code_line: Vec<usize> = Vec::new();
        let mut code_syl: Vec<usize> = Vec::new();
        let mut code_char: Vec<usize> = Vec::new();
        let mut code_furi: Vec<usize> = Vec::new();
        let mut tpl_pre_line: Vec<usize> = Vec::new();
        let mut tpl_line: Vec<usize> = Vec::new();
        let mut tpl_syl_group: Vec<usize> = Vec::new();
        let mut all_mixins: Vec<usize> = Vec::new();
        let mut any_char_tpl = false;
        let mut retime_redefined = false;

        for (i, pt) in parsed_templates.iter().enumerate() {
            match pt.kind {
                TemplateKind::Code => {
                    if pt.text.contains("retime") {
                        retime_redefined = true;
                    }
                    match pt.class {
                        TemplateClass::Once => code_once.push(i),
                        TemplateClass::Line | TemplateClass::PreLine => code_line.push(i),
                        TemplateClass::Syl => code_syl.push(i),
                        TemplateClass::Char => {
                            any_char_tpl = true;
                            code_char.push(i);
                        }
                        TemplateClass::Furi => code_furi.push(i),
                    }
                }
                TemplateKind::Template => {
                    if pt.is_char {
                        any_char_tpl = true;
                    }
                    match pt.class {
                        TemplateClass::PreLine => tpl_pre_line.push(i),
                        TemplateClass::Line | TemplateClass::Once => tpl_line.push(i),
                        TemplateClass::Syl | TemplateClass::Char | TemplateClass::Furi => {
                            tpl_syl_group.push(i);
                        }
                    }
                }
                TemplateKind::Mixin => {
                    all_mixins.push(i);
                }
            }
        }

        // Lazily build case-insensitive style lookup only if any `char` template/code exists.
        let mut styles_by_name: HashMap<String, &AssStyle> = HashMap::new();
        let mut first_style_ref: Option<&AssStyle> = None;
        let fallback_style = AssStyle::default();
        for st in working.styles() {
            if first_style_ref.is_none() {
                first_style_ref = Some(st);
            }
            if any_char_tpl {
                styles_by_name.insert(st.name().to_ascii_lowercase(), st);
            }
        }
        let default_style_ref = first_style_ref.unwrap_or(&fallback_style);

        // 2. Preprocess karaoke lines via `karaskel`.
        let mut karaskel_out = KaraskelOutput::default();
        preprocess_script_into(
            &working,
            extents,
            self.config.generate_furigana,
            &mut karaskel_out,
        );

        // 3. Create sandboxed Lua VM.
        let lua = create_sandbox(&self.config)?;
        let ctl_state = Rc::new(RefCell::new(LineControl {
            start_ms: 0,
            end_ms: 0,
            retimed: false,
            layer: 0,
            style: String::new(),
            max_loops: 1,
            next_j: None,
            line_start_ms: 0,
            line_end_ms: 0,
            syl_start_ms: 0,
            syl_end_ms: 0,
        }));
        let tables = install_tenv_helpers(&lua, &meta, &ctl_state)?;

        // 4. Pre-compile every inline `!expr!` once.
        let mut compiled_exprs: Vec<Function> = Vec::with_capacity(expr_sources.len());
        for (line_idx, expr) in &expr_sources {
            let normalized = normalize_expr_vars(expr);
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
            if pt.kind == TemplateKind::Code {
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
        for &idx in &code_once {
            let pt = &parsed_templates[idx];
            if let Some(f) = compiled_codes.get(&pt.line_index) {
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
        let mut last_globals = (usize::MAX, usize::MAX, usize::MAX, usize::MAX);
        let ln = karaskel_out.lines.len();
        let mut mixins_buf: Vec<&ParsedTemplate> = Vec::new();
        let need_lua_tables = !code_line.is_empty()
            || !code_syl.is_empty()
            || !code_furi.is_empty()
            || retime_redefined
            || parsed_templates.iter().any(|pt| {
                pt.compiled_segments
                    .iter()
                    .any(|s| matches!(s, TemplateSegment::Expr { .. }))
            });

        for (li_zero, line) in karaskel_out.lines.iter().enumerate() {
            let li = li_zero + 1;
            let Some(orig_ev) = working
                .events_section()
                .and_then(|s| s.get_event(line.line_index))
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

            let line_style = if any_char_tpl {
                styles_by_name
                    .get(&orig_ev.style().to_ascii_lowercase())
                    .copied()
                    .unwrap_or(default_style_ref)
            } else {
                default_style_ref
            };

            let mut matched_any = false;
            let mut matched_non_nobase = false;
            if need_lua_tables {
                set_line_globals(&tables, line, orig_ev, &karaskel_out);
            }

            // Run matching `code line` blocks.
            for &cidx in &code_line {
                let pt = &parsed_templates[cidx];
                if style_matches(pt, orig_ev.style())
                    && line_matches_fx(pt.fx.as_deref(), line, &karaskel_out)
                    && let Some(f) = compiled_codes.get(&pt.line_index)
                {
                    f.call::<()>(()).map_err(|e| KaraError::LuaError {
                        line_index: pt.line_index,
                        message: e.to_string(),
                    })?;
                }
            }

            // Collect mixins for this style.
            mixins_buf.clear();
            for &m_idx in &all_mixins {
                let m = &parsed_templates[m_idx];
                if style_matches(m, orig_ev.style()) {
                    mixins_buf.push(m);
                }
            }

            // 6a. Run matching `template pre-line` FIRST, then `template line`.
            for &t_idx in tpl_pre_line.iter().chain(tpl_line.iter()) {
                let pt = &parsed_templates[t_idx];
                if !style_matches(pt, orig_ev.style()) {
                    continue;
                }
                if !fxgroup_enabled(&lua, pt.fxgroup.as_deref()) {
                    continue;
                }
                if pt.noblank && karaskel_out.line_text(line).trim().is_empty() {
                    continue;
                }
                if !line_matches_fx(pt.fx.as_deref(), line, &karaskel_out) {
                    continue;
                }
                if pt.is_char {
                    let line_text = karaskel_out.line_text(line);
                    let cn = line_text.chars().count();
                    let mut char_cursor_x = 0.0;
                    for (cidx, ch) in line_text.chars().enumerate() {
                        let mut ch_buf = [0u8; 4];
                        let ch_str = ch.encode_utf8(&mut ch_buf);
                        let cm = extents.extents(line_style, ch_str);
                        let char_syl = KaraskelSyllable::synthetic_char(
                            cidx + 1,
                            line.duration_ms,
                            char_cursor_x,
                            cm.width,
                            cm.height,
                        );
                        char_cursor_x += cm.width;
                        if pt.noblank && ch_str.trim().is_empty() {
                            continue;
                        }
                        if need_lua_tables {
                            set_syl_globals(&tables, line, &char_syl, ch_str, "", &karaskel_out);
                        }
                        matched_any = true;
                        if !pt.nobase {
                            matched_non_nobase = true;
                        }
                        run_template_unit(
                            &lua,
                            &tables.line,
                            pt,
                            &mixins_buf,
                            &compiled_exprs,
                            &ctl_state,
                            retime_redefined,
                            line,
                            orig_ev,
                            line_style,
                            li,
                            ln,
                            Some(&char_syl),
                            None,
                            cidx + 1,
                            cn,
                            0,
                            0,
                            Some(ch_str),
                            &meta,
                            &karaskel_out,
                            &mut last_globals,
                            &mut out_buf,
                            &mut generated,
                        )?;
                    }
                } else {
                    matched_any = true;
                    if !pt.nobase {
                        matched_non_nobase = true;
                    }
                    run_template_unit(
                        &lua,
                        &tables.line,
                        pt,
                        &mixins_buf,
                        &compiled_exprs,
                        &ctl_state,
                        retime_redefined,
                        line,
                        orig_ev,
                        line_style,
                        li,
                        ln,
                        None,
                        None,
                        0,
                        0,
                        0,
                        0,
                        None,
                        &meta,
                        &karaskel_out,
                        &mut last_globals,
                        &mut out_buf,
                        &mut generated,
                    )?;
                }
            }

            // 6b. Run `code syl` once per syllable, then all matching `template syl`/`char`/`furi`
            // rules for that syllable so `fxgroup` toggles set inside `code syl` take effect.
            let has_syl_rules = code_syl
                .iter()
                .chain(code_char.iter())
                .chain(code_furi.iter())
                .chain(tpl_syl_group.iter())
                .any(|&idx| style_matches(&parsed_templates[idx], orig_ev.style()));

            if has_syl_rules {
                for syl in karaskel_out.line_syllables(line) {
                    let syl_text = karaskel_out.syllable_text(syl);
                    let syl_fx = karaskel_out.syllable_fx(syl);
                    if need_lua_tables {
                        set_syl_globals(&tables, line, syl, syl_text, syl_fx, &karaskel_out);
                    }

                    // Execute matching `code syl` blocks once per syllable.
                    for &cidx in &code_syl {
                        let cp = &parsed_templates[cidx];
                        if style_matches(cp, orig_ev.style())
                            && cp.fx.as_deref().is_none_or(|req| syl_fx == req)
                            && let Some(f) = compiled_codes.get(&cp.line_index)
                        {
                            f.call::<()>(()).map_err(|e| KaraError::LuaError {
                                line_index: cp.line_index,
                                message: e.to_string(),
                            })?;
                        }
                    }

                    // Execute matching `code char` blocks per character.
                    let has_code_char = code_char
                        .iter()
                        .any(|&idx| style_matches(&parsed_templates[idx], orig_ev.style()));
                    if has_code_char {
                        let cn = syl_text.chars().count();
                        let mut char_cursor_x = syl.left;
                        for (cidx, ch) in syl_text.chars().enumerate() {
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
                            if need_lua_tables {
                                set_syl_globals(
                                    &tables,
                                    line,
                                    &char_syl,
                                    ch_str,
                                    syl_fx,
                                    &karaskel_out,
                                );
                            }
                            set_loop_globals(&lua, &mut last_globals, 1, 1, cidx + 1, cn);
                            for &cc_idx in &code_char {
                                let cp = &parsed_templates[cc_idx];
                                if style_matches(cp, orig_ev.style())
                                    && let Some(f) = compiled_codes.get(&cp.line_index)
                                {
                                    f.call::<()>(()).map_err(|e| KaraError::LuaError {
                                        line_index: cp.line_index,
                                        message: e.to_string(),
                                    })?;
                                }
                            }
                        }
                        if need_lua_tables {
                            set_syl_globals(&tables, line, syl, syl_text, syl_fx, &karaskel_out);
                        }
                    }

                    // Execute matching `code furi` blocks per furigana entry.
                    let has_code_furi = code_furi
                        .iter()
                        .any(|&idx| style_matches(&parsed_templates[idx], orig_ev.style()));
                    if has_code_furi {
                        let furis = karaskel_out.syllable_furigana(syl);
                        for furi in furis {
                            let ft = karaskel_out.furigana_text(furi);
                            if need_lua_tables {
                                set_furi_globals(&tables, line, syl.i, furi, ft);
                            }
                            for &cf_idx in &code_furi {
                                let cp = &parsed_templates[cf_idx];
                                if style_matches(cp, orig_ev.style())
                                    && let Some(f) = compiled_codes.get(&cp.line_index)
                                {
                                    f.call::<()>(()).map_err(|e| KaraError::LuaError {
                                        line_index: cp.line_index,
                                        message: e.to_string(),
                                    })?;
                                }
                            }
                        }
                        if need_lua_tables {
                            set_syl_globals(&tables, line, syl, syl_text, syl_fx, &karaskel_out);
                        }
                    }

                    // Execute matching `template syl` / `char` / `furi` rules for this syllable.
                    for &t_idx in &tpl_syl_group {
                        let pt = &parsed_templates[t_idx];
                        if !style_matches(pt, orig_ev.style()) {
                            continue;
                        }
                        if !fxgroup_enabled(&lua, pt.fxgroup.as_deref()) {
                            continue;
                        }
                        if pt.noblank && syl_text.trim().is_empty() && !pt.is_furi {
                            continue;
                        }
                        if let Some(ref req_fx) = pt.fx
                            && syl_fx != req_fx
                        {
                            continue;
                        }

                        if pt.is_char {
                            let cn = syl_text.chars().count();
                            let mut char_cursor_x = syl.left;
                            for (cidx, ch) in syl_text.chars().enumerate() {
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
                                if need_lua_tables {
                                    set_syl_globals(
                                        &tables,
                                        line,
                                        &char_syl,
                                        ch_str,
                                        syl_fx,
                                        &karaskel_out,
                                    );
                                }
                                matched_any = true;
                                if !pt.nobase {
                                    matched_non_nobase = true;
                                }
                                run_template_unit(
                                    &lua,
                                    &tables.line,
                                    pt,
                                    &mixins_buf,
                                    &compiled_exprs,
                                    &ctl_state,
                                    retime_redefined,
                                    line,
                                    orig_ev,
                                    line_style,
                                    li,
                                    ln,
                                    Some(&char_syl),
                                    None,
                                    cidx + 1,
                                    cn,
                                    0,
                                    0,
                                    Some(ch_str),
                                    &meta,
                                    &karaskel_out,
                                    &mut last_globals,
                                    &mut out_buf,
                                    &mut generated,
                                )?;
                            }
                            if need_lua_tables {
                                set_syl_globals(
                                    &tables,
                                    line,
                                    syl,
                                    syl_text,
                                    syl_fx,
                                    &karaskel_out,
                                );
                            }
                        } else if pt.is_furi {
                            let furis = karaskel_out.syllable_furigana(syl);
                            let fn_count = furis.len();
                            for (fidx, furi) in furis.iter().enumerate() {
                                let ft = karaskel_out.furigana_text(furi);
                                if pt.noblank && ft.trim().is_empty() {
                                    continue;
                                }
                                if need_lua_tables {
                                    set_furi_globals(&tables, line, syl.i, furi, ft);
                                }
                                matched_any = true;
                                if !pt.nobase {
                                    matched_non_nobase = true;
                                }
                                run_template_unit(
                                    &lua,
                                    &tables.line,
                                    pt,
                                    &mixins_buf,
                                    &compiled_exprs,
                                    &ctl_state,
                                    retime_redefined,
                                    line,
                                    orig_ev,
                                    line_style,
                                    li,
                                    ln,
                                    Some(syl),
                                    Some(furi),
                                    0,
                                    0,
                                    fidx + 1,
                                    fn_count,
                                    Some(ft),
                                    &meta,
                                    &karaskel_out,
                                    &mut last_globals,
                                    &mut out_buf,
                                    &mut generated,
                                )?;
                            }
                            if need_lua_tables {
                                set_syl_globals(
                                    &tables,
                                    line,
                                    syl,
                                    syl_text,
                                    syl_fx,
                                    &karaskel_out,
                                );
                            }
                        } else if pt.is_multi {
                            let hls = karaskel_out.syllable_highlights(syl);
                            if hls.is_empty() {
                                matched_any = true;
                                if !pt.nobase {
                                    matched_non_nobase = true;
                                }
                                run_template_unit(
                                    &lua,
                                    &tables.line,
                                    pt,
                                    &mixins_buf,
                                    &compiled_exprs,
                                    &ctl_state,
                                    retime_redefined,
                                    line,
                                    orig_ev,
                                    line_style,
                                    li,
                                    ln,
                                    Some(syl),
                                    None,
                                    0,
                                    0,
                                    0,
                                    0,
                                    None,
                                    &meta,
                                    &karaskel_out,
                                    &mut last_globals,
                                    &mut out_buf,
                                    &mut generated,
                                )?;
                            } else {
                                for hl in hls {
                                    let mut hl_syl = syl.clone();
                                    hl_syl.start_time = hl.start_time;
                                    hl_syl.end_time = hl.end_time;
                                    hl_syl.duration = hl.duration;
                                    if need_lua_tables {
                                        set_syl_globals(
                                            &tables,
                                            line,
                                            &hl_syl,
                                            syl_text,
                                            syl_fx,
                                            &karaskel_out,
                                        );
                                    }
                                    matched_any = true;
                                    if !pt.nobase {
                                        matched_non_nobase = true;
                                    }
                                    run_template_unit(
                                        &lua,
                                        &tables.line,
                                        pt,
                                        &mixins_buf,
                                        &compiled_exprs,
                                        &ctl_state,
                                        retime_redefined,
                                        line,
                                        orig_ev,
                                        line_style,
                                        li,
                                        ln,
                                        Some(&hl_syl),
                                        None,
                                        0,
                                        0,
                                        0,
                                        0,
                                        None,
                                        &meta,
                                        &karaskel_out,
                                        &mut last_globals,
                                        &mut out_buf,
                                        &mut generated,
                                    )?;
                                }
                                if need_lua_tables {
                                    set_syl_globals(
                                        &tables,
                                        line,
                                        syl,
                                        syl_text,
                                        syl_fx,
                                        &karaskel_out,
                                    );
                                }
                            }
                        } else {
                            matched_any = true;
                            if !pt.nobase {
                                matched_non_nobase = true;
                            }
                            run_template_unit(
                                &lua,
                                &tables.line,
                                pt,
                                &mixins_buf,
                                &compiled_exprs,
                                &ctl_state,
                                retime_redefined,
                                line,
                                orig_ev,
                                line_style,
                                li,
                                ln,
                                Some(syl),
                                None,
                                0,
                                0,
                                0,
                                0,
                                None,
                                &meta,
                                &karaskel_out,
                                &mut last_globals,
                                &mut out_buf,
                                &mut generated,
                            )?;
                        }
                    }
                }
            }

            if matched_any {
                processed_karaoke_lines += 1;
                if matched_non_nobase {
                    karaoke_source_indices.insert(line.line_index);
                }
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

#[inline]
fn style_matches(pt: &ParsedTemplate, event_style: &str) -> bool {
    pt.all || pt.style.eq_ignore_ascii_case(event_style)
}

#[inline]
fn line_matches_fx(
    req_fx: Option<&str>,
    line: &PreprocessedLine,
    karaskel_out: &KaraskelOutput,
) -> bool {
    let Some(req) = req_fx else {
        return true;
    };
    karaskel_out
        .line_syllables(line)
        .iter()
        .any(|s| karaskel_out.syllable_fx(s) == req)
}

#[inline]
fn fxgroup_enabled(lua: &Lua, name: Option<&str>) -> bool {
    let Some(g) = name else {
        return true;
    };
    let Ok(tbl) = lua.globals().get::<Table>("fxgroup") else {
        return true;
    };
    // Aegisub 3.5.1: `fxgroup[name] ~= false` (nil defaults to true).
    !matches!(tbl.get::<Value>(g), Ok(Value::Boolean(false)))
}

#[inline]
fn set_loop_globals(
    lua: &Lua,
    last: &mut (usize, usize, usize, usize),
    j: usize,
    maxj: usize,
    ci: usize,
    cn: usize,
) {
    if *last == (j, maxj, ci, cn) {
        return;
    }
    let globals = lua.globals();
    if last.0 != j {
        let _ = globals.set("j", j);
        last.0 = j;
    }
    if last.1 != maxj {
        let _ = globals.set("maxj", maxj);
        last.1 = maxj;
    }
    if last.2 != ci {
        let _ = globals.set("ci", ci);
        last.2 = ci;
    }
    if last.3 != cn {
        let _ = globals.set("cn", cn);
        last.3 = cn;
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn run_template_unit(
    lua: &Lua,
    line_tbl: &Table,
    pt: &ParsedTemplate,
    mixins: &[&ParsedTemplate],
    compiled_exprs: &[Function],
    ctl_state: &Rc<RefCell<LineControl>>,
    retime_redefined: bool,
    line: &PreprocessedLine,
    orig_ev: &AssEvent,
    line_style: &AssStyle,
    li: usize,
    ln: usize,
    syl: Option<&KaraskelSyllable>,
    furi: Option<&FuriganaEntry>,
    ci: usize,
    cn: usize,
    fi: usize,
    fn_count: usize,
    char_text: Option<&str>,
    meta: &ScriptMeta,
    karaskel_out: &KaraskelOutput,
    last_globals: &mut (usize, usize, usize, usize),
    out_buf: &mut String,
    generated: &mut Vec<AssEvent>,
) -> Result<(), KaraError> {
    if pt.loops > MAX_TEMPLATE_LOOPS {
        return Err(KaraError::LuaError {
            line_index: pt.line_index,
            message: format!(
                "template loop count {} exceeds limit ({MAX_TEMPLATE_LOOPS})",
                pt.loops
            ),
        });
    }
    let mut j = 1usize;
    let mut maxj = pt.loops;
    let mut iterations = 0usize;
    while j <= maxj {
        iterations += 1;
        if iterations > MAX_TEMPLATE_LOOPS {
            return Err(KaraError::LuaError {
                line_index: pt.line_index,
                message: format!("template loop iterations exceeded limit ({MAX_TEMPLATE_LOOPS})"),
            });
        }
        {
            let mut ctl = ctl_state.borrow_mut();
            if pt.notime {
                ctl.start_ms = pt.start_ms;
                ctl.end_ms = pt.end_ms;
            } else {
                ctl.start_ms = line.start_ms;
                ctl.end_ms = line.end_ms;
            }
            ctl.retimed = false;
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
            ctl.next_j = None;
            ctl.line_start_ms = line.start_ms;
            ctl.line_end_ms = line.end_ms;
            ctl.syl_start_ms =
                furi.map_or_else(|| syl.map_or(0, |s| s.start_time), |f| f.start_time);
            ctl.syl_end_ms = furi.map_or_else(
                || syl.map_or(line.duration_ms, |s| s.end_time),
                |f| f.end_time,
            );
        }

        if retime_redefined
            || pt
                .compiled_segments
                .iter()
                .any(|s| matches!(s, TemplateSegment::Expr { .. }))
            || mixins.iter().any(|m| {
                m.compiled_segments
                    .iter()
                    .any(|s| matches!(s, TemplateSegment::Expr { .. }))
            })
        {
            set_loop_globals(lua, last_globals, j, maxj, ci, cn);
        }

        let mut line_tbl_dirty = false;
        out_buf.clear();
        evaluate_segments(
            pt,
            compiled_exprs,
            ctl_state,
            line_tbl,
            &mut line_tbl_dirty,
            retime_redefined,
            line,
            orig_ev,
            line_style,
            li,
            ln,
            syl,
            furi,
            j,
            maxj,
            ci,
            cn,
            fi,
            fn_count,
            char_text,
            meta,
            karaskel_out,
            out_buf,
        )?;

        // Apply matching mixins (prepend/append their evaluated tags).
        for m in mixins {
            if !fxgroup_enabled(lua, m.fxgroup.as_deref()) {
                continue;
            }
            if let Some(ref req_fx) = m.fx {
                let fx_ok = match syl {
                    Some(s) => karaskel_out.syllable_fx(s) == req_fx,
                    None => line_matches_fx(Some(req_fx), line, karaskel_out),
                };
                if !fx_ok {
                    continue;
                }
            }
            let applies = (m.is_line_mode
                && (pt.class == TemplateClass::Line || pt.class == TemplateClass::PreLine))
                || (m.is_syl_mode
                    && (pt.class == TemplateClass::Syl || pt.class == TemplateClass::Char))
                || (m.is_furi && pt.is_furi)
                || (!m.is_line_mode && !m.is_syl_mode && !m.is_furi);
            if applies {
                evaluate_segments(
                    m,
                    compiled_exprs,
                    ctl_state,
                    line_tbl,
                    &mut line_tbl_dirty,
                    retime_redefined,
                    line,
                    orig_ev,
                    line_style,
                    li,
                    ln,
                    syl,
                    furi,
                    j,
                    maxj,
                    ci,
                    cn,
                    fi,
                    fn_count,
                    char_text,
                    meta,
                    karaskel_out,
                    out_buf,
                )?;
            }
        }

        // Check `maxloop(0)` or `loopctl` updates before emitting.
        let (skip_emit, next_j, new_maxj) = {
            let ctl = ctl_state.borrow();
            (ctl.max_loops == 0, ctl.next_j, ctl.max_loops)
        };
        if new_maxj > MAX_TEMPLATE_LOOPS {
            return Err(KaraError::LuaError {
                line_index: pt.line_index,
                message: format!(
                    "template maxloop {new_maxj} exceeds limit ({MAX_TEMPLATE_LOOPS})"
                ),
            });
        }
        maxj = new_maxj;
        if skip_emit {
            break;
        }

        // Append syllable / line / char text unless `notext` is set.
        if !pt.notext {
            if let Some(ch) = char_text {
                out_buf.push_str(ch);
            } else if let Some(f) = furi {
                out_buf.push_str(karaskel_out.furigana_text(f));
            } else if let Some(s) = syl {
                if pt.keeptags {
                    append_syl_with_tags(
                        orig_ev.text(),
                        s.i,
                        karaskel_out.syllable_text(s),
                        out_buf,
                    );
                } else {
                    out_buf.push_str(karaskel_out.syllable_text(s));
                }
            } else if pt.keeptags || pt.class == TemplateClass::PreLine {
                if pt.nokeepbreak {
                    append_without_linebreaks(orig_ev.text(), out_buf);
                } else {
                    out_buf.push_str(orig_ev.text());
                }
            } else {
                out_buf.push_str(karaskel_out.line_text(line));
            }
        }

        {
            let ctl = ctl_state.borrow();
            let start_cs = u32::try_from((ctl.start_ms.max(0) + 5) / 10).unwrap_or(0);
            let end_cs = u32::try_from((ctl.end_ms.max(0) + 5) / 10).unwrap_or(start_cs);
            let mut ev = AssEvent::dialogue(
                AssTime::from_cs(start_cs),
                AssTime::from_cs(end_cs),
                out_buf.as_str(),
            );
            ev.set_layer(ctl.layer);
            ev.set_style(&ctl.style);
            ev.set_name(orig_ev.name());
            ev.set_margin_l(orig_ev.margin_l());
            ev.set_margin_r(orig_ev.margin_r());
            ev.set_margin_v(orig_ev.margin_v());
            ev.set_effect("fx");
            generated.push(ev);
        }

        // Match Aegisub `kara-templater.lua`: `loopctl(new_j, new_maxj)` sets `j = new_j`
        // before the loop-tail increment `j = j + 1`, so `loopctl(j, j)` exits after this pass.
        j = next_j.map_or(j + 1, |nj| nj.saturating_add(1));
    }
    Ok(())
}

fn append_without_linebreaks(s: &str, out: &mut String) {
    let bytes = s.as_bytes();
    let mut last = 0usize;
    let mut i = 0usize;
    while i + 1 < bytes.len() {
        if bytes[i] == b'\\' && (bytes[i + 1] == b'N' || bytes[i + 1] == b'n') {
            out.push_str(&s[last..i]);
            out.push(' ');
            i += 2;
            last = i;
            continue;
        }
        i += 1;
    }
    out.push_str(&s[last..]);
}

/// Preserves non-karaoke override tags belonging to syllable `target_syl_i` when `keeptags` is set.
fn append_syl_with_tags(raw_line: &str, target_syl_i: usize, stripped: &str, out: &mut String) {
    if target_syl_i == 0 {
        out.push_str(stripped);
        return;
    }
    let bytes = raw_line.as_bytes();
    let len = bytes.len();
    let mut pos = 0usize;
    let mut cur_syl = 0usize;
    let mut found = false;
    while pos < len {
        if bytes[pos] == b'{' {
            if let Some(rel_close) = bytes[pos + 1..].iter().position(|&c| c == b'}') {
                let block = &raw_line[pos + 1..pos + 1 + rel_close];
                let mut has_k = false;
                for part in block.split('\\').skip(1) {
                    if is_k_tag_prefix(part) {
                        has_k = true;
                        break;
                    }
                }
                if has_k {
                    cur_syl += 1;
                    if cur_syl > target_syl_i {
                        break;
                    }
                }
                if cur_syl == target_syl_i {
                    found = true;
                    let mut wrote_brace = false;
                    for part in block.split('\\').skip(1) {
                        if is_k_tag_prefix(part) || part.starts_with('-') {
                            continue;
                        }
                        if !wrote_brace {
                            out.push('{');
                            wrote_brace = true;
                        }
                        out.push('\\');
                        out.push_str(part);
                    }
                    if wrote_brace {
                        out.push('}');
                    }
                }
                pos += rel_close + 2;
                continue;
            }
            // Unclosed `{`: treat the remainder as literal text instead of looping forever.
            if cur_syl == target_syl_i {
                found = true;
                out.push_str(&raw_line[pos..]);
            }
            break;
        }
        let next_open = bytes[pos..]
            .iter()
            .position(|&c| c == b'{')
            .map_or(len, |r| pos + r);
        if cur_syl == target_syl_i {
            found = true;
            out.push_str(&raw_line[pos..next_open]);
        }
        pos = next_open;
    }
    if !found {
        out.push_str(stripped);
    }
}

#[inline]
fn is_k_tag_prefix(part: &str) -> bool {
    let b = part.as_bytes();
    let mut i = match b.first() {
        Some(b'k') => match b.get(1) {
            Some(b'f' | b'o') => 2,
            _ => 1,
        },
        Some(b'K') => 1,
        _ => return false,
    };
    while i < b.len() && (b[i] == b' ' || b[i] == b'\t') {
        i += 1;
    }
    if i < b.len() && (b[i] == b'-' || b[i] == b'+') {
        i += 1;
    }
    i < b.len() && b[i].is_ascii_digit()
}
fn flush_line_tbl(ctl_state: &Rc<RefCell<LineControl>>, line_tbl: &Table, dirty: &mut bool) {
    let ctl = ctl_state.borrow();
    let _ = line_tbl.raw_set("start_time", ctl.start_ms);
    let _ = line_tbl.raw_set("end_time", ctl.end_ms);
    let _ = line_tbl.raw_set("duration", ctl.end_ms - ctl.start_ms);
    *dirty = false;
}

fn write_scalar_lua_val(val: &Value, out: &mut String) {
    match val {
        Value::Boolean(b) => {
            let _ = write!(out, "{b}");
        }
        Value::Integer(n) => {
            let _ = write!(out, "{n}");
        }
        Value::Number(n) => format_num(out, *n),
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn evaluate_segments(
    pt: &ParsedTemplate,
    compiled_exprs: &[Function],
    ctl_state: &Rc<RefCell<LineControl>>,
    line_tbl: &Table,
    line_tbl_dirty: &mut bool,
    retime_redefined: bool,
    line: &PreprocessedLine,
    orig_ev: &AssEvent,
    line_style: &AssStyle,
    li: usize,
    ln: usize,
    syl: Option<&KaraskelSyllable>,
    furi: Option<&FuriganaEntry>,
    j: usize,
    maxj: usize,
    ci: usize,
    cn: usize,
    fi: usize,
    fn_count: usize,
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
                write_inline_var(
                    *v,
                    out_buf,
                    line,
                    orig_ev,
                    line_style,
                    li,
                    ln,
                    syl,
                    furi,
                    &ctl,
                    j,
                    maxj,
                    ci,
                    cn,
                    fi,
                    fn_count,
                    char_text,
                    meta,
                    karaskel_out,
                );
            }
            TemplateSegment::UnknownVar(name) => {
                out_buf.push('$');
                out_buf.push_str(name);
            }
            TemplateSegment::FastRetime {
                expr_index,
                mode,
                s_adj,
                e_adj,
            } => {
                if !retime_redefined {
                    let mut ctl = ctl_state.borrow_mut();
                    apply_retime_ctl(&mut ctl, *mode, *s_adj, *e_adj);
                    *line_tbl_dirty = true;
                } else if let Some(func) = compiled_exprs.get(*expr_index) {
                    let _val: Value = func.call(()).map_err(|e| KaraError::LuaError {
                        line_index: pt.line_index,
                        message: format!("runtime error in `retime`: {e}"),
                    })?;
                }
            }
            TemplateSegment::Expr {
                expr_index,
                raw,
                reads_line,
            } => {
                if *reads_line && *line_tbl_dirty {
                    flush_line_tbl(ctl_state, line_tbl, line_tbl_dirty);
                }
                if let Some(func) = compiled_exprs.get(*expr_index) {
                    let val: Value = func.call(()).map_err(|e| KaraError::LuaError {
                        line_index: pt.line_index,
                        message: format!("runtime error in `!{raw}!`: {e}"),
                    })?;
                    match val {
                        Value::String(s) => {
                            if let Ok(st) = s.to_str() {
                                if st.as_bytes().contains(&b'$') {
                                    let ctl = ctl_state.borrow();
                                    expand_inline_vars_in_str(
                                        &st,
                                        out_buf,
                                        line,
                                        orig_ev,
                                        line_style,
                                        li,
                                        ln,
                                        syl,
                                        furi,
                                        &ctl,
                                        j,
                                        maxj,
                                        ci,
                                        cn,
                                        fi,
                                        fn_count,
                                        char_text,
                                        meta,
                                        karaskel_out,
                                    );
                                } else {
                                    out_buf.push_str(&st);
                                }
                            }
                        }
                        _ => write_scalar_lua_val(&val, out_buf),
                    }
                }
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn expand_inline_vars_in_str(
    s: &str,
    out: &mut String,
    line: &PreprocessedLine,
    orig_ev: &AssEvent,
    line_style: &AssStyle,
    li: usize,
    ln: usize,
    syl: Option<&KaraskelSyllable>,
    furi: Option<&FuriganaEntry>,
    ctl: &LineControl,
    j: usize,
    maxj: usize,
    ci: usize,
    cn: usize,
    fi: usize,
    fn_count: usize,
    char_text: Option<&str>,
    meta: &ScriptMeta,
    karaskel_out: &KaraskelOutput,
) {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut last = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'$' {
            let mut end = i + 1;
            while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
                end += 1;
            }
            if end > i + 1 {
                let name = &s[i + 1..end];
                if let Some(var) = InlineVar::from_str_ci(name) {
                    out.push_str(&s[last..i]);
                    write_inline_var(
                        var,
                        out,
                        line,
                        orig_ev,
                        line_style,
                        li,
                        ln,
                        syl,
                        furi,
                        ctl,
                        j,
                        maxj,
                        ci,
                        cn,
                        fi,
                        fn_count,
                        char_text,
                        meta,
                        karaskel_out,
                    );
                    i = end;
                    last = i;
                    continue;
                }
            }
        }
        i += 1;
    }
    out.push_str(&s[last..]);
}

fn create_sandbox(config: &EngineConfig) -> Result<Lua, KaraError> {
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
fn install_tenv_helpers(
    lua: &Lua,
    meta: &ScriptMeta,
    ctl_state: &Rc<RefCell<LineControl>>,
) -> Result<LuaEnvTables, KaraError> {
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
                    let _ = line_for_retime.set("duration", ctl.end_ms - ctl.start_ms);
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
            ctl_relayer.borrow_mut().layer = layer;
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
            ctl_restyle.borrow_mut().style = style;
            Ok("")
        })
        .map_err(|e| KaraError::SandboxInit(e.to_string()))?;
    let _ = globals.set("restyle", restyle_fn);

    // `maxloop(n)` (supports `0` to skip emission, and updates `maxj` immediately)
    let ctl_maxloop = Rc::clone(ctl_state);
    let maxloop_fn = lua
        .create_function(move |lua, n: usize| {
            ctl_maxloop.borrow_mut().max_loops = n;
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

fn set_line_globals(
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

fn set_syl_globals(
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

fn set_furi_globals(
    tables: &LuaEnvTables,
    line: &PreprocessedLine,
    syl_i: usize,
    furi: &FuriganaEntry,
    furi_text: &str,
) {
    populate_furi_table(&tables.syl, line, syl_i, furi, furi_text);
    populate_furi_table(&tables.basesyl, line, syl_i, furi, furi_text);
}

fn parse_template_line(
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
        parse_template_segments(ev.text(), line_index, expr_sources)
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
        loops: mods.loop_count.unwrap_or(1).max(1) as usize,
        fx: mods.fx,
        fxgroup: mods.fxgroup,
        compiled_segments,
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

/// Replaces `$ci`, `$cn`, `$j`, `$maxj` outside Lua string literals without corrupting `$j2`.
fn normalize_expr_vars(expr: &str) -> String {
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
                if matches!(ident, "ci" | "cn" | "j" | "maxj") {
                    out.push_str(&expr[last..i]);
                    out.push_str(ident);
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
    let (a_str, b_str) = match rem.find(',') {
        Some(c) => (rem[..c].trim(), rem[c + 1..].trim()),
        None => (rem, ""),
    };
    let s_adj = a_str.parse::<f64>().ok()?;
    let e_adj = if b_str.is_empty() {
        0.0
    } else {
        b_str.parse::<f64>().ok()?
    };
    Some((mode, s_adj, e_adj))
}
fn try_parse_const_int_expr(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(v) = s.parse::<i64>() {
        return (v.abs() <= (1i64 << 53)).then_some(v);
    }
    let b = s.as_bytes();
    let mut i = usize::from(b[0] == b'-' || b[0] == b'+');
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
    let rhs = s[i..].trim().parse::<i64>().ok()?;
    let res = match op {
        b'+' => lhs.checked_add(rhs)?,
        b'-' => lhs.checked_sub(rhs)?,
        b'*' => lhs.checked_mul(rhs)?,
        _ => return None,
    };
    (res.abs() <= (1i64 << 53)).then_some(res)
}

fn try_parse_int_inline_var_expr(raw: &str) -> Option<InlineVar> {
    let s = raw.trim();
    let name = s.strip_prefix('$')?;
    if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return None;
    }
    let var = InlineVar::from_str_ci(name)?;
    matches!(
        var,
        InlineVar::Start
            | InlineVar::End
            | InlineVar::Dur
            | InlineVar::Mid
            | InlineVar::LStart
            | InlineVar::LEnd
            | InlineVar::LDur
            | InlineVar::LMid
            | InlineVar::SStart
            | InlineVar::SEnd
            | InlineVar::SDur
            | InlineVar::SMid
            | InlineVar::KDur
            | InlineVar::Si
            | InlineVar::Sn
            | InlineVar::Li
            | InlineVar::Ln
            | InlineVar::Ci
            | InlineVar::Cn
            | InlineVar::Fi
            | InlineVar::Fn
            | InlineVar::J
            | InlineVar::MaxJ
            | InlineVar::Layer
    )
    .then_some(var)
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
            if let Some(rel_end) = find_closing_bang(&text[i + 1..]) {
                if i > lit_start {
                    segs.push(TemplateSegment::Literal(text[lit_start..i].to_owned()));
                }
                let raw = text[i + 1..i + 1 + rel_end].to_owned();
                if let Some(v) = try_parse_const_int_expr(&raw) {
                    segs.push(TemplateSegment::Literal(v.to_string()));
                    i = i + 2 + rel_end;
                    lit_start = i;
                    continue;
                }
                if let Some(var) = try_parse_int_inline_var_expr(&raw) {
                    segs.push(TemplateSegment::Var(var));
                    i = i + 2 + rel_end;
                    lit_start = i;
                    continue;
                }
                let expr_index = expr_sources.len();
                expr_sources.push((line_index, raw.clone()));
                if let Some((mode, s_adj, e_adj)) = try_parse_literal_retime(&raw) {
                    segs.push(TemplateSegment::FastRetime {
                        expr_index,
                        mode,
                        s_adj,
                        e_adj,
                    });
                } else {
                    let reads_line = raw.contains("line")
                        || raw.contains('(')
                        || raw.contains("_G")
                        || raw.contains("tenv")
                        || raw.contains("_ENV")
                        || raw.contains('"')
                        || raw.contains('\'')
                        || raw.contains('{');
                    segs.push(TemplateSegment::Expr {
                        expr_index,
                        raw,
                        reads_line,
                    });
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
                    segs.push(TemplateSegment::Literal(text[lit_start..i].to_owned()));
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
        let ass_furi = format!(
            "{}Comment: 0,0:00:00.00,0:00:00.00,Romaji,,0,0,0,template furi,{{\\pos($left,$y)}}\n\
             Dialogue: 0,0:00:01.00,0:00:02.00,Romaji,,0,0,0,karaoke,{{\\k50}}夢|<ゆめ\n",
            base_header()
        );
        let (sf, _) = run_ass(&ass_furi);
        let ff = fx_lines(&sf);
        assert_eq!(ff.len(), 1);
        assert_eq!(ff[0].style(), "Romaji-furigana");
        assert_eq!(ff[0].text(), r"{\pos(950,1010)}ゆめ");

        let ass_pre = format!(
            "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template pre-line,{{\\fad(200,200)}}\n\
             Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}ka{{\\k50}}ra\n",
            base_header()
        );
        let (sp, _) = run_ass(&ass_pre);
        assert_eq!(fx_lines(&sp)[0].text(), r"{\fad(200,200)}{\k50}ka{\k50}ra");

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

        let ass_rt = format!(
            "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template line,!retime(\"syl\",0,0)!$sstart,$send,\n\
             Dialogue: 0,0:00:05.00,0:00:07.00,Default,,0,0,0,karaoke,{{\\k200}}hi\n",
            base_header()
        );
        let (sr, _) = run_ass(&ass_rt);
        let fr = fx_lines(&sr);
        assert_eq!((fr[0].start().as_cs(), fr[0].end().as_cs()), (500, 700));
        assert_eq!(fr[0].text(), "0,2000,hi");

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
    fn sandbox_blocks_io_os_loadlib_require_and_infinite_loops() {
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

        let ass_req = format!(
            "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,assert(require == nil and load == nil and loadstring == nil and collectgarbage == nil)\n\
             Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}a\n",
            base_header()
        );
        run_ass(&ass_req);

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
            r"Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,{\1c&H!bit.tohex(bit.bor(bit.lshift(0x12,8),0x34), -4)!&\2c&H!bit.tohex(bit.band(0xFF0000AB, 0xFF), -2)!&\r!bit.rol(1,4)!,!bit.ror(16,4)!,!bit.tohex(bit.bswap(0x12345678),-8)!}
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{\k50}bit
"
        );
        let (script, report) = run_ass(&ass);
        assert_eq!(report.generated_fx_lines, 1);
        assert_eq!(
            fx_lines(&script)[0].text(),
            r"{\1c&H1234&\2c&HAB&\r16,1,78563412}bit"
        );
    }

    #[test]
    fn parity_fixes_fxgroup_default_retime_delta_maxloop0_distinct_tables_and_vars() {
        // 1. fxgroup defaults to true, repeat N alias, pre-line before template line,
        //    distinct line/orgline & syl/basesyl tables, actor & margins preserved.
        let ass = format!(
            "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code,g_ran = (g_ran or 0) + 1\n\
             Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template line,L:$li/$ln/$actor/$lstyle/$xres/$yres\n\
             Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template pre-line,P:\n\
             Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl fxgroup unset_grp repeat 2,!retime(\"delta\",100,200)!$start,$end,$lstart,$lend,!\"hello!\"!,$J,\n\
             Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,!maxloop(0)!SKIP\n\
             Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code syl,line.start_time = 99999; assert(orgline.start_time ~= 99999); syl.i = 99; assert(basesyl.i ~= 99)\n\
             Dialogue: 0,0:00:01.00,0:00:03.00,Default,Lead,5,6,7,karaoke,{{\\k50}}yo\n",
            base_header()
        );
        let (script, report) = run_ass(&ass);
        let fxs = fx_lines(&script);
        // 1 pre-line + 1 line + 2 repeat syl = 4 (maxloop(0) skipped)
        assert_eq!(report.generated_fx_lines, 4);
        // pre-line runs BEFORE template line
        assert!(fxs[0].text().starts_with("P:"));
        assert!(fxs[1].text().starts_with("L:1/1/Lead/Default/1920/1080"));
        assert_eq!(fxs[1].name(), "Lead");
        assert_eq!(
            (fxs[1].margin_l(), fxs[1].margin_r(), fxs[1].margin_v()),
            (5, 6, 7)
        );
        // delta retime(100, 200) on 1000..3000 -> 1100..3200; !expr! with "!" inside string
        assert_eq!(fxs[2].text(), "1100,3200,1000,3000,hello!,1,yo");
        assert_eq!(fxs[3].text(), "1100,3200,1000,3000,hello!,2,yo");
    }

    #[test]
    fn syl_relative_times_full_float_precision_and_expr_var_expansion() {
        let ass = format!(
            "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,$start,$end,$dur,$mid,!1/4!,!\"$si\"!\n\
             Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,karaoke,{{\\k50}}a{{\\k30}}b\n",
            base_header()
        );
        let (script, _) = run_ass(&ass);
        let fxs = fx_lines(&script);
        assert_eq!(fxs[0].text(), "0,500,500,250,0.25,1a");
        assert_eq!(fxs[1].text(), "500,800,300,650,0.25,2b");
    }

    #[test]
    fn ensure_main_subtitle_target_rejects_second_subtitle() {
        assert!(ensure_main_subtitle_target(false).is_ok());
        let err =
            ensure_main_subtitle_target(true).expect_err("second subtitle target must be rejected");
        assert!(matches!(err, KaraError::DisabledForSecondSubtitle));
        assert_eq!(
            err.to_string(),
            "Karaoke Templater Apply is only available on the main subtitle and is disabled for the second subtitle"
        );

        let ass = format!(
            "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,{{\\b1}}\n\
             Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}a\n",
            base_header()
        );
        let mut script = parse_ass(&ass).value;
        let engine = KaraTemplater::new(EngineConfig::default());
        let checked_err = engine
            .apply_checked(&mut script, true, &MonoExtents)
            .expect_err("apply_checked must reject second subtitle");
        assert!(matches!(checked_err, KaraError::DisabledForSecondSubtitle));
        assert_eq!(fx_lines(&script), [] as [&AssEvent; 0]);
        assert!(
            engine
                .apply_checked(&mut script, false, &MonoExtents)
                .is_ok()
        );
    }

    #[test]
    fn keeptags_unclosed_brace_does_not_hang() {
        let ass = format!(
            "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl keeptags,{{\\an5}}\n\
             Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50\\i1}}hi {{unclosed\n",
            base_header()
        );
        let (script, report) = run_ass(&ass);
        assert_eq!(report.generated_fx_lines, 1);
        assert_eq!(fx_lines(&script)[0].text(), r"{\an5}{\i1}hi {unclosed");
    }

    #[test]
    fn loopctl_j_j_terminates_and_excessive_loop_count_returns_error() {
        // `loopctl(j, j)` must terminate after the current iteration (not loop forever).
        let ass = format!(
            "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl loop 5,!j == 2 and loopctl(j, j) or \"\"!J=!j!:\n\
             Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}a\n",
            base_header()
        );
        let (script, report) = run_ass(&ass);
        assert_eq!(report.generated_fx_lines, 2);
        let fxs = fx_lines(&script);
        assert_eq!(fxs[0].text(), "J=1:a");
        assert_eq!(fxs[1].text(), "J=2:a");

        // Unbounded `loop 999999` must return a template error instead of hanging/OOMing.
        let ass_big = format!(
            "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl loop 999999,{{\\b1}}\n\
             Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}a\n",
            base_header()
        );
        let mut s_big = parse_ass(&ass_big).value;
        let err = KaraTemplater::new(EngineConfig::default())
            .apply(&mut s_big, &MonoExtents)
            .expect_err("loop 999999 must be rejected");
        assert!(matches!(err, KaraError::LuaError { line_index: 0, .. }));
        assert!(err.to_string().contains("exceeds limit"));
    }

    #[test]
    fn fast_retime_updates_lua_line_table_for_subsequent_expressions() {
        let ass = format!(
            "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,!retime(\"syl\",0,0)!!line.start_time!,!line.end_time!,!line.duration!:\n\
             Dialogue: 0,0:00:02.00,0:00:05.00,Default,,0,0,0,karaoke,{{\\k60}}A{{\\k40}}B\n",
            base_header()
        );
        let (script, report) = run_ass(&ass);
        assert_eq!(report.generated_fx_lines, 2);
        let fxs = fx_lines(&script);
        assert_eq!(fxs[0].text(), "2000,2600,600:A");
        assert_eq!(fxs[1].text(), "2600,3000,400:B");
    }
}
