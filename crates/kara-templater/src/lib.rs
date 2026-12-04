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

mod parser;
mod sandbox;
#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::Write as _;
use std::rc::Rc;
use std::time::Duration;

use ass_core::{AssEvent, AssStyle, AssTime, EventKind, ScriptFile};
use karaskel::{
    FuriganaEntry, KaraskelOutput, KaraskelSyllable, PreprocessedLine, ScriptMeta, TemplateClass,
    TemplateKind, TextExtents, collect_head, preprocess_script_into,
};
use mlua::{Function, Lua, Table, Value};
use template_doctor::{Diagnostic, Severity, lint_script};
use thiserror::Error;

use crate::parser::{normalize_expr_vars_and_collect, parse_template_line};
use crate::sandbox::{
    LuaEnvTables, LuaTableUsage, SYL_FIELD_ALL, SYL_FIELD_CENTER, SYL_FIELD_DURATION,
    SYL_FIELD_END_TIME, SYL_FIELD_HEIGHT, SYL_FIELD_I, SYL_FIELD_INLINE_FX, SYL_FIELD_KDUR,
    SYL_FIELD_LEFT, SYL_FIELD_MID_TIME, SYL_FIELD_POSTSPACE, SYL_FIELD_PRESPACE, SYL_FIELD_RIGHT,
    SYL_FIELD_START_TIME, SYL_FIELD_TAG, SYL_FIELD_TEXT, SYL_FIELD_TEXT_SPACESTRIPPED,
    SYL_FIELD_TEXT_STRIPPED, SYL_FIELD_WIDTH, SYL_FIELD_X, SYL_FIELD_Y, create_sandbox,
    install_tenv_helpers, set_furi_globals, set_line_globals, set_syl_globals,
};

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
pub(crate) struct ParsedTemplate {
    pub(crate) line_index: usize,
    pub(crate) kind: TemplateKind,
    pub(crate) class: TemplateClass,
    pub(crate) style: String,
    pub(crate) layer: i32,
    pub(crate) start_ms: i64,
    pub(crate) end_ms: i64,
    pub(crate) text: String,
    pub(crate) is_line_mode: bool,
    pub(crate) is_syl_mode: bool,
    pub(crate) is_char: bool,
    pub(crate) is_furi: bool,
    pub(crate) is_multi: bool,
    pub(crate) noblank: bool,
    pub(crate) notext: bool,
    pub(crate) keeptags: bool,
    pub(crate) nobase: bool,
    pub(crate) notime: bool,
    pub(crate) nokeepbreak: bool,
    pub(crate) all: bool,
    pub(crate) loops: usize,
    pub(crate) fx: Option<String>,
    pub(crate) fxgroup: Option<String>,
    pub(crate) compiled_segments: Vec<TemplateSegment>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RetimeMode {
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
    pub(crate) fn from_str(s: &str) -> Option<Self> {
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
pub(crate) enum InlineVar {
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
    Center,
    Y,
    Middle,
    Left,
    Right,
    Top,
    Bottom,
    Width,
    Height,
    LX,
    LCenter,
    LY,
    LMiddle,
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
    pub(crate) fn from_str_ci(name: &str) -> Option<Self> {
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
            "x" => Self::X,
            "center" => Self::Center,
            "y" => Self::Y,
            "middle" => Self::Middle,
            "left" => Self::Left,
            "right" => Self::Right,
            "top" => Self::Top,
            "bottom" => Self::Bottom,
            "width" => Self::Width,
            "height" => Self::Height,
            "lx" => Self::LX,
            "lcenter" => Self::LCenter,
            "ly" => Self::LY,
            "lmiddle" => Self::LMiddle,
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

    pub(crate) const fn lua_global_ident(self) -> &'static str {
        match self {
            Self::Start => "__iv_start",
            Self::End => "__iv_end",
            Self::Dur => "__iv_dur",
            Self::Mid => "__iv_mid",
            Self::LStart => "__iv_lstart",
            Self::LEnd => "__iv_lend",
            Self::LDur => "__iv_ldur",
            Self::LMid => "__iv_lmid",
            Self::SStart => "__iv_sstart",
            Self::SEnd => "__iv_send",
            Self::SDur => "__iv_sdur",
            Self::SMid => "__iv_smid",
            Self::KDur => "__iv_kdur",
            Self::Si => "__iv_si",
            Self::Sn => "__iv_sn",
            Self::Li => "__iv_li",
            Self::Ln => "__iv_ln",
            Self::Ci => "__iv_ci",
            Self::Cn => "__iv_cn",
            Self::CStart => "__iv_cstart",
            Self::CEnd => "__iv_cend",
            Self::CMid => "__iv_cmid",
            Self::CDur => "__iv_cdur",
            Self::CX => "__iv_cx",
            Self::CY => "__iv_cy",
            Self::CLeft => "__iv_cleft",
            Self::CCenter => "__iv_ccenter",
            Self::CRight => "__iv_cright",
            Self::CTop => "__iv_ctop",
            Self::CMiddle => "__iv_cmiddle",
            Self::CBottom => "__iv_cbottom",
            Self::CWidth => "__iv_cwidth",
            Self::CHeight => "__iv_cheight",
            Self::Fi => "__iv_fi",
            Self::Fn => "__iv_fn",
            Self::FStart => "__iv_fstart",
            Self::FEnd => "__iv_fend",
            Self::FMid => "__iv_fmid",
            Self::FDur => "__iv_fdur",
            Self::FX => "__iv_fx",
            Self::FY => "__iv_fy",
            Self::FLeft => "__iv_fleft",
            Self::FCenter => "__iv_fcenter",
            Self::FRight => "__iv_fright",
            Self::FTop => "__iv_ftop",
            Self::FMiddle => "__iv_fmiddle",
            Self::FBottom => "__iv_fbottom",
            Self::FWidth => "__iv_fwidth",
            Self::FHeight => "__iv_fheight",
            Self::J => "j",
            Self::MaxJ => "maxj",
            Self::Layer => "__iv_layer",
            Self::Style => "__iv_style",
            Self::LStyle => "__iv_lstyle",
            Self::Actor => "__iv_actor",
            Self::Effect => "__iv_effect",
            Self::MarginL => "__iv_margin_l",
            Self::MarginR => "__iv_margin_r",
            Self::MarginV => "__iv_margin_v",
            Self::X => "__iv_x",
            Self::Center => "__iv_center",
            Self::Y => "__iv_y",
            Self::Middle => "__iv_middle",
            Self::Left => "__iv_left",
            Self::Right => "__iv_right",
            Self::Top => "__iv_top",
            Self::Bottom => "__iv_bottom",
            Self::Width => "__iv_width",
            Self::Height => "__iv_height",
            Self::LX => "__iv_lx",
            Self::LCenter => "__iv_lcenter",
            Self::LY => "__iv_ly",
            Self::LMiddle => "__iv_lmiddle",
            Self::LLeft => "__iv_lleft",
            Self::LRight => "__iv_lright",
            Self::LTop => "__iv_ltop",
            Self::LBottom => "__iv_lbottom",
            Self::LWidth => "__iv_lwidth",
            Self::LHeight => "__iv_lheight",
            Self::SX => "__iv_sx",
            Self::SY => "__iv_sy",
            Self::SLeft => "__iv_sleft",
            Self::SCenter => "__iv_scenter",
            Self::SRight => "__iv_sright",
            Self::STop => "__iv_stop",
            Self::SMiddle => "__iv_smiddle",
            Self::SBottom => "__iv_sbottom",
            Self::SWidth => "__iv_swidth",
            Self::SHeight => "__iv_sheight",
            Self::ResX => "__iv_resx",
            Self::ResY => "__iv_resy",
            Self::Ascent => "__iv_ascent",
            Self::Descent => "__iv_descent",
            Self::ExtLead => "__iv_extlead",
            Self::Text => "__iv_text",
        }
    }

    const fn is_string_var(self) -> bool {
        matches!(
            self,
            Self::Style | Self::LStyle | Self::Actor | Self::Effect | Self::Text
        )
    }

    const fn is_ctl_mutable(self) -> bool {
        matches!(
            self,
            Self::Start | Self::End | Self::Dur | Self::Mid | Self::Layer | Self::Style
        )
    }
}

#[derive(Debug, Clone)]
pub(crate) enum TemplateSegment {
    Literal(String),
    Var(InlineVar),
    UnknownVar(String),
    FastLoopVar {
        expr_index: usize,
        var: InlineVar,
        raw: String,
    },
    FastRetime {
        expr_index: usize,
        mode: RetimeMode,
        s_adj: f64,
        e_adj: f64,
    },
    Expr {
        expr_index: usize,
        raw: String,
    },
}

/// Mutable per-output-line state manipulated by `retime()`, `relayer()`, `restyle()`, `maxloop()`, `loopctl()`.
#[derive(Debug, Clone)]
pub(crate) struct LineControl {
    pub(crate) start_ms: i64,
    pub(crate) end_ms: i64,
    pub(crate) retimed: bool,
    pub(crate) layer: i32,
    pub(crate) style: String,
    pub(crate) max_loops: usize,
    pub(crate) next_j: Option<usize>,
    pub(crate) line_start_ms: i64,
    pub(crate) line_end_ms: i64,
    pub(crate) syl_start_ms: i64,
    pub(crate) syl_end_ms: i64,
    pub(crate) line_tbl_dirty_from_ctl: bool,
    pub(crate) loop_globals_dirty: bool,
}

/// Removes all previously generated `Effect == "fx"` lines and restores commented-out `karaoke`
/// source lines back to `Dialogue` (matching Aegisub 3.5.1 regeneration) in O(N).
pub fn strip_fx_lines(script: &mut ScriptFile) -> usize {
    let Some(ev_sec) = script.events_section_mut() else {
        return 0;
    };
    ev_sec.retain_events_in_place(|ev| {
        let raw_eff = ev.effect();
        let is_fx = if raw_eff.len() == 2 {
            raw_eff.eq_ignore_ascii_case("fx")
        } else {
            raw_eff.trim().eq_ignore_ascii_case("fx")
        };
        if is_fx {
            return false;
        }
        if ev.kind() == EventKind::Comment {
            let is_kara = if raw_eff.len() == 7 {
                raw_eff.eq_ignore_ascii_case("karaoke")
            } else {
                raw_eff.trim().eq_ignore_ascii_case("karaoke")
            };
            if is_kara {
                ev.set_kind(EventKind::Dialogue);
            }
        }
        true
    })
}

/// Appends decimal representation of `v` into `out` using a stack buffer (no `core::fmt`).
#[inline]
fn push_u64(out: &mut String, mut v: u64) {
    let mut buf = [0u8; 20];
    let mut pos = buf.len();
    loop {
        pos -= 1;
        #[allow(clippy::cast_possible_truncation)]
        let digit = (v % 10) as u8;
        buf[pos] = b'0' + digit;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    if let Ok(s) = std::str::from_utf8(&buf[pos..]) {
        out.push_str(s);
    }
}

#[inline]
fn push_i64(out: &mut String, v: i64) {
    if v < 0 {
        out.push('-');
        push_u64(out, v.unsigned_abs());
    } else {
        push_u64(out, v.cast_unsigned());
    }
}

#[inline]
fn push_usize(out: &mut String, v: usize) {
    push_u64(out, v as u64);
}

#[inline]
fn push_i32(out: &mut String, v: i32) {
    push_i64(out, i64::from(v));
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
    _maxj: usize,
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
    let s_mid = s_start.saturating_add(s_dur / 2);
    let l_mid = line.start_ms.saturating_add(line.duration_ms / 2);

    match var {
        InlineVar::Start => {
            if !ctl.retimed && (syl.is_some() || furi.is_some()) {
                push_i64(out, s_start);
            } else {
                push_i64(out, ctl.start_ms);
            }
        }
        InlineVar::End => {
            if !ctl.retimed && (syl.is_some() || furi.is_some()) {
                push_i64(out, s_end);
            } else {
                push_i64(out, ctl.end_ms);
            }
        }
        InlineVar::Dur => {
            if !ctl.retimed && (syl.is_some() || furi.is_some()) {
                push_i64(out, s_dur);
            } else {
                push_i64(out, ctl.end_ms.saturating_sub(ctl.start_ms));
            }
        }
        InlineVar::Mid => {
            if !ctl.retimed && (syl.is_some() || furi.is_some()) {
                push_i64(out, s_mid);
            } else {
                push_i64(out, i64::midpoint(ctl.start_ms, ctl.end_ms));
            }
        }
        InlineVar::LStart => push_i64(out, line.start_ms),
        InlineVar::LEnd => push_i64(out, line.end_ms),
        InlineVar::LDur => push_i64(out, line.duration_ms),
        InlineVar::LMid => push_i64(out, l_mid),
        InlineVar::SStart | InlineVar::CStart => push_i64(out, s_start),
        InlineVar::SEnd | InlineVar::CEnd => push_i64(out, s_end),
        InlineVar::SDur | InlineVar::CDur => push_i64(out, s_dur),
        InlineVar::SMid | InlineVar::CMid => push_i64(out, s_mid),
        InlineVar::KDur => push_i64(out, s_dur / 10),
        InlineVar::Si => push_usize(out, syl.map_or(0, |s| s.i)),
        InlineVar::Sn => push_usize(out, karaskel_out.line_kara_count(line)),
        InlineVar::Li => push_usize(out, li),
        InlineVar::Ln => push_usize(out, ln),
        InlineVar::Ci => push_usize(out, ci),
        InlineVar::Cn => push_usize(out, cn),
        InlineVar::Fi => push_usize(out, fi),
        InlineVar::Fn => push_usize(out, fn_count),
        InlineVar::FStart => push_i64(out, furi.map_or(s_start, |f| f.start_time)),
        InlineVar::FEnd => push_i64(out, furi.map_or(s_end, |f| f.end_time)),
        InlineVar::FMid => {
            let v = furi.map_or(s_mid, |f| f.start_time.saturating_add(f.duration / 2));
            push_i64(out, v);
        }
        InlineVar::FDur => push_i64(out, furi.map_or(s_dur, |f| f.duration)),
        InlineVar::FX => {
            format_floor_round(out, furi.map_or(line.x, |f| furi_x_coord(line, f)));
        }
        InlineVar::FCenter => {
            format_floor_round(out, furi.map_or(line.center, |f| line.left + f.center));
        }
        InlineVar::FY => {
            format_floor_round(out, syl_y_coord(line, furi));
        }
        InlineVar::FMiddle => {
            format_floor_round(out, furi.map_or(line.middle, |f| furi_middle(line, f)));
        }
        InlineVar::FLeft => {
            format_floor_round(out, furi.map_or(line.left, |f| line.left + f.left));
        }
        InlineVar::FRight => {
            format_floor_round(out, furi.map_or(line.right, |f| line.left + f.right));
        }
        InlineVar::FTop => format_floor_round(out, furi.map_or(line.top, |f| furi_top(line, f))),
        InlineVar::FBottom => {
            format_floor_round(out, furi.map_or(line.bottom, |_| (line.top + 0.5).floor()));
        }
        InlineVar::FWidth => format_floor_round(out, furi.map_or(line.width, |f| f.width)),
        InlineVar::FHeight => format_num(out, furi.map_or(line.height, |f| f.height)),
        InlineVar::J => push_usize(out, j),
        InlineVar::MaxJ => push_usize(out, ctl.max_loops),
        InlineVar::Layer => push_i32(out, ctl.layer),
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
            push_i32(out, m);
        }
        InlineVar::MarginR => {
            let m = if orig_ev.margin_r() > 0 {
                orig_ev.margin_r()
            } else {
                line_style.margin_r()
            };
            push_i32(out, m);
        }
        InlineVar::MarginV => {
            let m = if orig_ev.margin_v() > 0 {
                orig_ev.margin_v()
            } else {
                line_style.margin_v()
            };
            push_i32(out, m);
        }
        InlineVar::X => {
            let v = furi.map_or_else(
                || syl.map_or(line.x, |s| syl_x_coord(line, s)),
                |f| furi_x_coord(line, f),
            );
            format_floor_round(out, v);
        }
        InlineVar::Center => {
            let v = furi.map_or_else(
                || syl.map_or(line.center, |s| line.left + s.center),
                |f| line.left + f.center,
            );
            format_floor_round(out, v);
        }
        InlineVar::Y => {
            let v = if syl.is_some() || furi.is_some() {
                syl_y_coord(line, furi)
            } else {
                line.y
            };
            format_floor_round(out, v);
        }
        InlineVar::Middle => {
            format_floor_round(out, furi.map_or(line.middle, |f| furi_middle(line, f)));
        }
        InlineVar::Left => {
            let v = furi.map_or_else(
                || syl.map_or(line.left, |s| line.left + s.left),
                |f| line.left + f.left,
            );
            format_floor_round(out, v);
        }
        InlineVar::Right => {
            let v = furi.map_or_else(
                || syl.map_or(line.right, |s| line.left + s.right),
                |f| line.left + f.right,
            );
            format_floor_round(out, v);
        }
        InlineVar::Top => format_floor_round(out, furi.map_or(line.top, |f| furi_top(line, f))),
        InlineVar::Bottom => {
            format_floor_round(out, furi.map_or(line.bottom, |_| (line.top + 0.5).floor()));
        }
        InlineVar::Width => {
            let v = furi.map_or_else(|| syl.map_or(line.width, |s| s.width), |f| f.width);
            format_floor_round(out, v);
        }
        InlineVar::Height => {
            if let Some(f) = furi {
                format_num(out, f.height);
            } else if let Some(s) = syl {
                format_num(out, s.height);
            } else {
                format_floor_round(out, line.height);
            }
        }
        InlineVar::LX => format_floor_round(out, line.x),
        InlineVar::LCenter => format_floor_round(out, line.center),
        InlineVar::LY => format_floor_round(out, line.y),
        InlineVar::LMiddle => format_floor_round(out, line.middle),
        InlineVar::LLeft => format_floor_round(out, line.left),
        InlineVar::LRight => format_floor_round(out, line.right),
        InlineVar::LTop => format_floor_round(out, line.top),
        InlineVar::LBottom => format_floor_round(out, line.bottom),
        InlineVar::LWidth => format_floor_round(out, line.width),
        InlineVar::LHeight => format_floor_round(out, line.height),
        InlineVar::SX | InlineVar::CX => {
            format_floor_round(out, syl.map_or(line.x, |s| syl_x_coord(line, s)));
        }
        InlineVar::SCenter | InlineVar::CCenter => {
            format_floor_round(out, syl.map_or(line.center, |s| line.left + s.center));
        }
        InlineVar::SY | InlineVar::CY => format_floor_round(out, syl_y_coord(line, furi)),
        InlineVar::SMiddle | InlineVar::CMiddle => {
            format_floor_round(out, furi.map_or(line.middle, |f| furi_middle(line, f)));
        }
        InlineVar::STop | InlineVar::CTop => {
            format_floor_round(out, furi.map_or(line.top, |f| furi_top(line, f)));
        }
        InlineVar::SBottom | InlineVar::CBottom => {
            format_floor_round(out, furi.map_or(line.bottom, |_| (line.top + 0.5).floor()));
        }
        InlineVar::SLeft | InlineVar::CLeft => {
            format_floor_round(out, syl.map_or(line.left, |s| line.left + s.left));
        }
        InlineVar::SRight | InlineVar::CRight => {
            format_floor_round(out, syl.map_or(line.right, |s| line.left + s.right));
        }
        InlineVar::SWidth | InlineVar::CWidth => {
            format_floor_round(out, syl.map_or(line.width, |s| s.width));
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

#[allow(clippy::too_many_arguments)]
fn set_used_expr_inline_vars(
    lua: &Lua,
    used_vars: &[InlineVar],
    only_ctl_mutable: bool,
    iv_buf: &mut String,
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
    if used_vars.is_empty() {
        return;
    }
    let globals = lua.globals();
    for &var in used_vars {
        if only_ctl_mutable && !var.is_ctl_mutable() {
            continue;
        }
        iv_buf.clear();
        write_inline_var(
            var,
            iv_buf,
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
        let key = var.lua_global_ident();
        if var.is_string_var() {
            let _ = globals.raw_set(key, iv_buf.as_str());
        } else if let Ok(v) = iv_buf.parse::<i64>() {
            let _ = globals.raw_set(key, v);
        } else if let Ok(v) = iv_buf.parse::<f64>() {
            let _ = globals.raw_set(key, v);
        } else {
            let _ = globals.raw_set(key, iv_buf.as_str());
        }
    }
}

#[inline]
fn syl_x_coord(line: &PreprocessedLine, syl: &KaraskelSyllable) -> f64 {
    match line.alignment {
        1 | 4 | 7 => line.left + syl.left,
        3 | 6 | 9 => line.left + syl.right,
        _ => line.left + syl.center,
    }
}

#[inline]
fn furi_x_coord(line: &PreprocessedLine, furi: &FuriganaEntry) -> f64 {
    match line.alignment {
        1 | 4 | 7 => line.left + furi.left,
        3 | 6 | 9 => line.left + furi.right,
        _ => line.left + furi.center,
    }
}

#[inline]
fn furi_top(line: &PreprocessedLine, furi: &FuriganaEntry) -> f64 {
    (line.top + 0.5).floor() - furi.height
}

#[inline]
fn furi_middle(line: &PreprocessedLine, furi: &FuriganaEntry) -> f64 {
    (line.top + 0.5).floor() - furi.height * 0.5
}

#[inline]
fn syl_y_coord(line: &PreprocessedLine, furi: Option<&FuriganaEntry>) -> f64 {
    if let Some(f) = furi {
        let ltop = (line.top + 0.5).floor();
        match line.alignment {
            7..=9 => ltop - f.height,
            4..=6 => ltop - f.height * 0.5,
            _ => ltop,
        }
    } else {
        match line.alignment {
            7..=9 => line.top,
            4..=6 => line.middle,
            _ => line.bottom,
        }
    }
}

/// Formats `v` rounded with Aegisub `kara-templater.lua` `math.floor(v + 0.5)`.
#[inline]
fn format_floor_round(out: &mut String, v: f64) {
    let r = (v + 0.5).floor();
    if r.is_finite() && r.abs() < 1e15 {
        #[allow(clippy::cast_possible_truncation)]
        push_i64(out, r as i64);
    } else {
        format_num(out, v);
    }
}

/// Formats `v` with full precision into `out` using a stack buffer (no heap allocation).
#[inline]
fn format_num(out: &mut String, v: f64) {
    let rounded = v.round();
    if v.is_finite() && (v - rounded).abs() < 1e-9 && rounded.abs() < 1e15 {
        #[allow(clippy::cast_possible_truncation)]
        let i = rounded as i64;
        push_i64(out, i);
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

/// Applies `retime` mode to `ctl` directly in Rust.
#[inline]
pub(crate) fn apply_retime_ctl(ctl: &mut LineControl, mode: RetimeMode, s_adj: f64, e_adj: f64) {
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
            ctl.start_ms = ctl.line_start_ms.saturating_add(sa);
            ctl.end_ms = ctl.line_start_ms.saturating_add(ea);
        }
        RetimeMode::Line => {
            ctl.start_ms = ctl.line_start_ms.saturating_add(sa);
            ctl.end_ms = ctl.line_end_ms.saturating_add(ea);
        }
        RetimeMode::Start2Syl => {
            ctl.start_ms = ctl.line_start_ms.saturating_add(sa);
            ctl.end_ms = ctl
                .line_start_ms
                .saturating_add(ctl.syl_start_ms)
                .saturating_add(ea);
        }
        RetimeMode::Presyl => {
            let base = ctl.line_start_ms.saturating_add(ctl.syl_start_ms);
            ctl.start_ms = base.saturating_add(sa);
            ctl.end_ms = base.saturating_add(ea);
        }
        RetimeMode::Syl => {
            ctl.start_ms = ctl
                .line_start_ms
                .saturating_add(ctl.syl_start_ms)
                .saturating_add(sa);
            ctl.end_ms = ctl
                .line_start_ms
                .saturating_add(ctl.syl_end_ms)
                .saturating_add(ea);
        }
        RetimeMode::Postsyl => {
            let base = ctl.line_start_ms.saturating_add(ctl.syl_end_ms);
            ctl.start_ms = base.saturating_add(sa);
            ctl.end_ms = base.saturating_add(ea);
        }
        RetimeMode::Syl2End => {
            ctl.start_ms = ctl
                .line_start_ms
                .saturating_add(ctl.syl_end_ms)
                .saturating_add(sa);
            ctl.end_ms = ctl.line_end_ms.saturating_add(ea);
        }
        RetimeMode::Postline => {
            ctl.start_ms = ctl.line_end_ms.saturating_add(sa);
            ctl.end_ms = ctl.line_end_ms.saturating_add(ea);
        }
        RetimeMode::SylPct => {
            let sdur = ctl.syl_end_ms.saturating_sub(ctl.syl_start_ms) as f64;
            #[allow(clippy::cast_possible_truncation)]
            let p0 = (sdur * s_adj / 100.0).round() as i64;
            #[allow(clippy::cast_possible_truncation)]
            let p1 = (sdur * e_adj / 100.0).round() as i64;
            let base = ctl.line_start_ms.saturating_add(ctl.syl_start_ms);
            ctl.start_ms = base.saturating_add(p0);
            ctl.end_ms = base.saturating_add(p1);
        }
        RetimeMode::Delta => {
            ctl.start_ms = ctl.start_ms.saturating_add(sa);
            ctl.end_ms = ctl.end_ms.saturating_add(ea);
        }
    }
    ctl.retimed = true;
}

/// Main Karaoke Templater execution engine.
pub struct KaraTemplater {
    config: EngineConfig,
}

#[inline]
fn is_lua_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn contains_lua_ident(src: &str, ident: &str) -> bool {
    let bytes = src.as_bytes();
    let mut start = 0usize;
    while let Some(rel) = src[start..].find(ident) {
        let pos = start + rel;
        let end = pos + ident.len();
        let prev_ok = pos == 0 || !is_lua_ident_byte(bytes[pos - 1]);
        let next_ok = end == bytes.len() || !is_lua_ident_byte(bytes[end]);
        if prev_ok && next_ok {
            return true;
        }
        start = pos + 1;
    }
    false
}

fn may_mutate_env_globals(src: &str) -> bool {
    src.contains("retime")
        || src.contains("_G")
        || src.contains("rawset")
        || src.contains("setfenv")
        || src.contains("_ENV")
        || src.contains("tenv")
        || src.contains("set_temp")
}

fn may_mutate_loop_vars(src: &str) -> bool {
    may_mutate_env_globals(src)
        || contains_lua_ident(src, "j")
        || contains_lua_ident(src, "maxj")
        || contains_lua_ident(src, "ci")
        || contains_lua_ident(src, "cn")
        || contains_lua_ident(src, "maxloop")
        || contains_lua_ident(src, "loopctl")
        || contains_lua_ident(src, "relayer")
        || contains_lua_ident(src, "restyle")
        || contains_lua_ident(src, "line")
}

fn syl_field_bit(field: &str) -> u32 {
    match field {
        "i" => SYL_FIELD_I,
        "start_time" => SYL_FIELD_START_TIME,
        "end_time" => SYL_FIELD_END_TIME,
        "duration" => SYL_FIELD_DURATION,
        "mid_time" => SYL_FIELD_MID_TIME,
        "kdur" => SYL_FIELD_KDUR,
        "tag" => SYL_FIELD_TAG,
        "inline_fx" => SYL_FIELD_INLINE_FX,
        "left" => SYL_FIELD_LEFT,
        "center" => SYL_FIELD_CENTER,
        "right" => SYL_FIELD_RIGHT,
        "width" => SYL_FIELD_WIDTH,
        "height" => SYL_FIELD_HEIGHT,
        "x" => SYL_FIELD_X,
        "y" => SYL_FIELD_Y,
        "text" => SYL_FIELD_TEXT,
        "text_stripped" => SYL_FIELD_TEXT_STRIPPED,
        "prespace" => SYL_FIELD_PRESPACE,
        "postspace" => SYL_FIELD_POSTSPACE,
        "text_spacestripped" => SYL_FIELD_TEXT_SPACESTRIPPED,
        _ => SYL_FIELD_ALL,
    }
}

fn analyze_lua_table_usage<'a>(sources: impl Iterator<Item = &'a str>) -> LuaTableUsage {
    let mut usage = LuaTableUsage {
        need_line: false,
        need_orgline: false,
        need_basesyl: false,
        syl_fields: 0,
    };
    for src in sources {
        if src.contains("tenv")
            || src.contains("_G")
            || src.contains("_ENV")
            || src.contains("rawget")
            || src.contains("pairs")
            || src.contains("next")
            || src.contains("set_temp")
            || src.contains("getfenv")
            || src.contains("setfenv")
        {
            return LuaTableUsage::ALL;
        }
        if contains_lua_ident(src, "line") {
            usage.need_line = true;
        }
        if contains_lua_ident(src, "orgline") {
            usage.need_orgline = true;
        }
        if contains_lua_ident(src, "basesyl") {
            usage.need_basesyl = true;
        }
        let bytes = src.as_bytes();
        let mut start = 0usize;
        while let Some(rel) = src[start..].find("syl") {
            let pos = start + rel;
            let end = pos + 3;
            let prev_ok = pos == 0 || !is_lua_ident_byte(bytes[pos - 1]);
            let next_ok = end == bytes.len() || !is_lua_ident_byte(bytes[end]);
            if prev_ok && next_ok {
                if end < bytes.len() && bytes[end] == b'.' {
                    let fstart = end + 1;
                    let mut fend = fstart;
                    while fend < bytes.len() && is_lua_ident_byte(bytes[fend]) {
                        fend += 1;
                    }
                    usage.syl_fields |= syl_field_bit(&src[fstart..fend]);
                } else {
                    usage.syl_fields = SYL_FIELD_ALL;
                }
            }
            start = pos + 1;
        }
    }
    usage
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
    pub fn apply(
        &self,
        script: &mut ScriptFile,
        extents: &dyn TextExtents,
    ) -> Result<RunReport, KaraError> {
        self.apply_impl::<true>(script, extents)
    }

    #[allow(clippy::too_many_lines)]
    pub(crate) fn apply_impl<const FAST: bool>(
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

        let meta = collect_head(script, None);

        // 1. Collect and partition templates, code lines, and mixins.
        let mut parsed_templates: Vec<ParsedTemplate> = Vec::new();
        let mut expr_sources: Vec<(usize, String)> = Vec::new();
        if let Some(ev_sec) = script.events_section() {
            for (idx, ev) in ev_sec.events().enumerate() {
                if let Some(pt) = parse_template_line::<FAST>(idx, ev, &mut expr_sources) {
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
        let mut retime_redefined = !FAST;
        let mut loop_vars_may_mutate = !FAST;
        let mut any_expr_segment = false;

        for (i, pt) in parsed_templates.iter().enumerate() {
            match pt.kind {
                TemplateKind::Code => {
                    if may_mutate_loop_vars(&pt.text) {
                        loop_vars_may_mutate = true;
                    }
                    if may_mutate_env_globals(&pt.text) {
                        retime_redefined = true;
                    }
                    match pt.class {
                        TemplateClass::Once => code_once.push(i),
                        TemplateClass::Line | TemplateClass::PreLine => code_line.push(i),
                        TemplateClass::Syl => code_syl.push(i),
                        TemplateClass::Char => code_char.push(i),
                        TemplateClass::Furi => code_furi.push(i),
                    }
                }
                TemplateKind::Template => {
                    for seg in &pt.compiled_segments {
                        if let TemplateSegment::Expr { raw, .. } = seg {
                            any_expr_segment = true;
                            loop_vars_may_mutate = true;
                            if may_mutate_env_globals(raw) {
                                retime_redefined = true;
                            }
                        }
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
                    for seg in &pt.compiled_segments {
                        if let TemplateSegment::Expr { raw, .. } = seg {
                            any_expr_segment = true;
                            loop_vars_may_mutate = true;
                            if may_mutate_env_globals(raw) {
                                retime_redefined = true;
                            }
                        }
                    }
                    all_mixins.push(i);
                }
            }
        }

        let need_lua_tables = !FAST
            || !code_line.is_empty()
            || !code_syl.is_empty()
            || !code_char.is_empty()
            || !code_furi.is_empty()
            || retime_redefined
            || any_expr_segment;
        let needs_lua_vm = need_lua_tables || !code_once.is_empty();

        if !needs_lua_vm {
            for pt in &parsed_templates {
                if pt.loops > MAX_TEMPLATE_LOOPS {
                    return Err(KaraError::LuaError {
                        line_index: pt.line_index,
                        message: format!(
                            "template loop count {} exceeds limit ({MAX_TEMPLATE_LOOPS})",
                            pt.loops
                        ),
                    });
                }
            }
        }

        // When Lua runs, work on a staged clone so any Lua/sandbox error leaves `script` intact.
        // Pure-Rust runs are infallible past the loop-limit check above, so mutate in place.
        let mut staged: Option<ScriptFile> = needs_lua_vm.then(|| script.clone());
        let working: &mut ScriptFile = staged.as_mut().unwrap_or(script);
        let stripped_fx_lines = strip_fx_lines(working);

        // Case-insensitive style lookup (linear scan for small style tables avoids HashMap + String allocs).
        let styles_list: Vec<&AssStyle> = working.styles().collect();
        let fallback_style = AssStyle::default();
        let default_style_ref = styles_list.first().copied().unwrap_or(&fallback_style);
        let styles_map: Option<HashMap<String, &AssStyle>> = if styles_list.len() > 16 {
            let mut m = HashMap::with_capacity(styles_list.len());
            for &st in &styles_list {
                m.insert(st.name().to_ascii_lowercase(), st);
            }
            Some(m)
        } else {
            None
        };

        // 2. Preprocess karaoke lines via `karaskel`.
        let mut karaskel_out = KaraskelOutput::default();
        preprocess_script_into(
            working,
            extents,
            self.config.generate_furigana,
            &mut karaskel_out,
        );

        // 3. Lazily create sandboxed Lua VM only when Lua code or expressions actually run.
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
            line_tbl_dirty_from_ctl: false,
            loop_globals_dirty: false,
        }));

        let mut compiled_exprs: Vec<Function> = Vec::new();
        let mut compiled_codes: HashMap<usize, Function> = HashMap::new();
        let mut used_expr_vars: Vec<InlineVar> = Vec::new();
        let lua_ctx: Option<(Lua, LuaEnvTables)> = if needs_lua_vm {
            let lua = create_sandbox(&self.config)?;
            let lua_usage = if FAST {
                let code_iter = parsed_templates
                    .iter()
                    .filter(|pt| pt.kind == TemplateKind::Code)
                    .map(|pt| pt.text.as_str());
                let expr_iter = expr_sources.iter().map(|(_, s)| s.as_str());
                analyze_lua_table_usage(code_iter.chain(expr_iter))
            } else {
                LuaTableUsage::ALL
            };
            let tables = install_tenv_helpers(&lua, &meta, &ctl_state, lua_usage)?;

            // 4. Pre-compile every inline `!expr!` once.
            compiled_exprs.reserve(expr_sources.len());
            for (line_idx, expr) in &expr_sources {
                let normalized = normalize_expr_vars_and_collect(expr, &mut used_expr_vars);
                let chunk_src = format!("return ({normalized})");
                let func =
                    lua.load(&chunk_src)
                        .into_function()
                        .map_err(|e| KaraError::LuaError {
                            line_index: *line_idx,
                            message: format!("compile error in `!{expr}!`: {e}"),
                        })?;
                compiled_exprs.push(func);
            }

            // Pre-compile `code` lines once.
            for pt in &parsed_templates {
                if pt.kind == TemplateKind::Code {
                    let func =
                        lua.load(&pt.text)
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
                if fxgroup_enabled(Some(&tables.fxgroup), pt.fxgroup.as_deref())
                    && let Some(f) = compiled_codes.get(&pt.line_index)
                {
                    f.call::<()>(()).map_err(|e| KaraError::LuaError {
                        line_index: pt.line_index,
                        message: e.to_string(),
                    })?;
                }
            }

            Some((lua, tables))
        } else {
            None
        };

        let lua_ref = lua_ctx.as_ref().map(|(l, _)| l);
        let tables_ref = lua_ctx.as_ref().map(|(_, t)| t);
        let fxgroup_ref = tables_ref.map(|t| &t.fxgroup);

        // 6. Execute templates for each karaoke line (matching Aegisub 3.5.1 loop structure).
        let est_generated = if tpl_syl_group.is_empty() {
            let line_loops: usize = tpl_pre_line
                .iter()
                .chain(tpl_line.iter())
                .map(|&idx| parsed_templates[idx].loops.min(1024))
                .sum();
            karaskel_out
                .lines
                .len()
                .saturating_mul(line_loops)
                .min(65_536)
        } else {
            let total_syls: usize = karaskel_out
                .lines
                .iter()
                .map(|l| karaskel_out.line_syllables(l).len())
                .sum();
            let syl_loops: usize = tpl_syl_group
                .iter()
                .map(|&idx| parsed_templates[idx].loops.min(1024))
                .sum();
            total_syls.saturating_mul(syl_loops).min(65_536)
        };
        let mut generated: Vec<AssEvent> = Vec::with_capacity(est_generated);
        let mut processed_karaoke_lines = 0usize;
        let mut karaoke_source_indices: Vec<usize> = Vec::with_capacity(karaskel_out.lines.len());
        let mut out_buf = String::with_capacity(256);
        let mut iv_buf = String::with_capacity(64);
        let mut last_globals = (usize::MAX, usize::MAX, usize::MAX, usize::MAX);
        let ln = karaskel_out.lines.len();
        let mut mixins_buf: Vec<&ParsedTemplate> = Vec::new();
        let mut line_syl_tpls: Vec<usize> = Vec::with_capacity(tpl_syl_group.len());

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

            let line_style = if let Some(ref map) = styles_map {
                map.get(&orig_ev.style().to_ascii_lowercase())
                    .copied()
                    .unwrap_or(default_style_ref)
            } else {
                styles_list
                    .iter()
                    .rev()
                    .copied()
                    .find(|s| s.name().eq_ignore_ascii_case(orig_ev.style()))
                    .unwrap_or(default_style_ref)
            };

            let mut matched_any = false;
            let mut matched_non_nobase = false;
            if let Some(tables) = tables_ref
                && need_lua_tables
            {
                set_line_globals(tables, line, orig_ev, &karaskel_out);
                ctl_state.borrow_mut().line_tbl_dirty_from_ctl = false;
            }

            // Run matching `code line` blocks.
            for &cidx in &code_line {
                let pt = &parsed_templates[cidx];
                if style_matches(pt, orig_ev.style())
                    && fxgroup_enabled(fxgroup_ref, pt.fxgroup.as_deref())
                    && line_matches_fx(pt.fx.as_deref(), line, &karaskel_out)
                    && let Some(f) = compiled_codes.get(&pt.line_index)
                {
                    f.call::<()>(()).map_err(|e| KaraError::LuaError {
                        line_index: pt.line_index,
                        message: e.to_string(),
                    })?;
                    last_globals = (usize::MAX, usize::MAX, usize::MAX, usize::MAX);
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
                if !fxgroup_enabled(fxgroup_ref, pt.fxgroup.as_deref()) {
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
                        if let Some(tables) = tables_ref
                            && need_lua_tables
                        {
                            set_syl_globals(tables, line, &char_syl, ch_str, "", &karaskel_out);
                        }
                        matched_any = true;
                        if !pt.nobase {
                            matched_non_nobase = true;
                        }
                        run_template_unit::<FAST>(
                            lua_ref,
                            tables_ref,
                            pt,
                            &mixins_buf,
                            &compiled_exprs,
                            &used_expr_vars,
                            &mut iv_buf,
                            &ctl_state,
                            retime_redefined,
                            loop_vars_may_mutate,
                            need_lua_tables,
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
                    run_template_unit::<FAST>(
                        lua_ref,
                        tables_ref,
                        pt,
                        &mixins_buf,
                        &compiled_exprs,
                        &used_expr_vars,
                        &mut iv_buf,
                        &ctl_state,
                        retime_redefined,
                        loop_vars_may_mutate,
                        need_lua_tables,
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
            line_syl_tpls.clear();
            for &idx in &tpl_syl_group {
                if style_matches(&parsed_templates[idx], orig_ev.style()) {
                    line_syl_tpls.push(idx);
                }
            }
            let has_syl_rules = !line_syl_tpls.is_empty()
                || code_syl
                    .iter()
                    .chain(code_char.iter())
                    .chain(code_furi.iter())
                    .any(|&idx| style_matches(&parsed_templates[idx], orig_ev.style()));

            if has_syl_rules {
                for syl in karaskel_out.line_syllables(line) {
                    let syl_text = karaskel_out.syllable_text(syl);
                    let syl_fx = karaskel_out.syllable_fx(syl);
                    if let Some(tables) = tables_ref
                        && need_lua_tables
                    {
                        set_syl_globals(tables, line, syl, syl_text, syl_fx, &karaskel_out);
                    }

                    // Execute matching `code syl` blocks once per syllable.
                    for &cidx in &code_syl {
                        let cp = &parsed_templates[cidx];
                        if style_matches(cp, orig_ev.style())
                            && fxgroup_enabled(fxgroup_ref, cp.fxgroup.as_deref())
                            && cp.fx.as_deref().is_none_or(|req| syl_fx == req)
                            && let Some(f) = compiled_codes.get(&cp.line_index)
                        {
                            f.call::<()>(()).map_err(|e| KaraError::LuaError {
                                line_index: cp.line_index,
                                message: e.to_string(),
                            })?;
                            last_globals = (usize::MAX, usize::MAX, usize::MAX, usize::MAX);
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
                            if let Some(tables) = tables_ref
                                && need_lua_tables
                            {
                                set_syl_globals(
                                    tables,
                                    line,
                                    &char_syl,
                                    ch_str,
                                    syl_fx,
                                    &karaskel_out,
                                );
                            }
                            if let Some(lua) = lua_ref {
                                set_loop_globals::<FAST>(
                                    lua,
                                    &mut last_globals,
                                    1,
                                    1,
                                    cidx + 1,
                                    cn,
                                );
                            }
                            for &cc_idx in &code_char {
                                let cp = &parsed_templates[cc_idx];
                                if style_matches(cp, orig_ev.style())
                                    && fxgroup_enabled(fxgroup_ref, cp.fxgroup.as_deref())
                                    && let Some(f) = compiled_codes.get(&cp.line_index)
                                {
                                    f.call::<()>(()).map_err(|e| KaraError::LuaError {
                                        line_index: cp.line_index,
                                        message: e.to_string(),
                                    })?;
                                    last_globals = (usize::MAX, usize::MAX, usize::MAX, usize::MAX);
                                }
                            }
                        }
                        if let Some(tables) = tables_ref
                            && need_lua_tables
                        {
                            set_syl_globals(tables, line, syl, syl_text, syl_fx, &karaskel_out);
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
                            if let Some(tables) = tables_ref
                                && need_lua_tables
                            {
                                set_furi_globals(tables, line, syl.i, furi, ft);
                            }
                            for &cf_idx in &code_furi {
                                let cp = &parsed_templates[cf_idx];
                                if style_matches(cp, orig_ev.style())
                                    && fxgroup_enabled(fxgroup_ref, cp.fxgroup.as_deref())
                                    && let Some(f) = compiled_codes.get(&cp.line_index)
                                {
                                    f.call::<()>(()).map_err(|e| KaraError::LuaError {
                                        line_index: cp.line_index,
                                        message: e.to_string(),
                                    })?;
                                    last_globals = (usize::MAX, usize::MAX, usize::MAX, usize::MAX);
                                }
                            }
                        }
                        if let Some(tables) = tables_ref
                            && need_lua_tables
                        {
                            set_syl_globals(tables, line, syl, syl_text, syl_fx, &karaskel_out);
                        }
                    }

                    // Execute matching `template syl` / `char` / `furi` rules for this syllable.
                    for &t_idx in &line_syl_tpls {
                        let pt = &parsed_templates[t_idx];
                        if !fxgroup_enabled(fxgroup_ref, pt.fxgroup.as_deref()) {
                            continue;
                        }
                        if pt.noblank
                            && (syl.duration <= 0 || syl_text.trim().is_empty())
                            && !pt.is_furi
                        {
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
                                if let Some(tables) = tables_ref
                                    && need_lua_tables
                                {
                                    set_syl_globals(
                                        tables,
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
                                run_template_unit::<FAST>(
                                    lua_ref,
                                    tables_ref,
                                    pt,
                                    &mixins_buf,
                                    &compiled_exprs,
                                    &used_expr_vars,
                                    &mut iv_buf,
                                    &ctl_state,
                                    retime_redefined,
                                    loop_vars_may_mutate,
                                    need_lua_tables,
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
                            if let Some(tables) = tables_ref
                                && need_lua_tables
                            {
                                set_syl_globals(tables, line, syl, syl_text, syl_fx, &karaskel_out);
                            }
                        } else if pt.is_furi {
                            let furis = karaskel_out.syllable_furigana(syl);
                            let fn_count = furis.len();
                            for (fidx, furi) in furis.iter().enumerate() {
                                let ft = karaskel_out.furigana_text(furi);
                                if pt.noblank && ft.trim().is_empty() {
                                    continue;
                                }
                                if let Some(tables) = tables_ref
                                    && need_lua_tables
                                {
                                    set_furi_globals(tables, line, syl.i, furi, ft);
                                }
                                matched_any = true;
                                if !pt.nobase {
                                    matched_non_nobase = true;
                                }
                                run_template_unit::<FAST>(
                                    lua_ref,
                                    tables_ref,
                                    pt,
                                    &mixins_buf,
                                    &compiled_exprs,
                                    &used_expr_vars,
                                    &mut iv_buf,
                                    &ctl_state,
                                    retime_redefined,
                                    loop_vars_may_mutate,
                                    need_lua_tables,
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
                            if let Some(tables) = tables_ref
                                && need_lua_tables
                            {
                                set_syl_globals(tables, line, syl, syl_text, syl_fx, &karaskel_out);
                            }
                        } else if pt.is_multi {
                            let hls = karaskel_out.syllable_highlights(syl);
                            if hls.is_empty() {
                                matched_any = true;
                                if !pt.nobase {
                                    matched_non_nobase = true;
                                }
                                run_template_unit::<FAST>(
                                    lua_ref,
                                    tables_ref,
                                    pt,
                                    &mixins_buf,
                                    &compiled_exprs,
                                    &used_expr_vars,
                                    &mut iv_buf,
                                    &ctl_state,
                                    retime_redefined,
                                    loop_vars_may_mutate,
                                    need_lua_tables,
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
                                    if let Some(tables) = tables_ref
                                        && need_lua_tables
                                    {
                                        set_syl_globals(
                                            tables,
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
                                    run_template_unit::<FAST>(
                                        lua_ref,
                                        tables_ref,
                                        pt,
                                        &mixins_buf,
                                        &compiled_exprs,
                                        &used_expr_vars,
                                        &mut iv_buf,
                                        &ctl_state,
                                        retime_redefined,
                                        loop_vars_may_mutate,
                                        need_lua_tables,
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
                                if let Some(tables) = tables_ref
                                    && need_lua_tables
                                {
                                    set_syl_globals(
                                        tables,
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
                            run_template_unit::<FAST>(
                                lua_ref,
                                tables_ref,
                                pt,
                                &mixins_buf,
                                &compiled_exprs,
                                &used_expr_vars,
                                &mut iv_buf,
                                &ctl_state,
                                retime_redefined,
                                loop_vars_may_mutate,
                                need_lua_tables,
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
                    karaoke_source_indices.push(line.line_index);
                }
            }
        }

        // 7. Comment out processed karaoke lines & append generated `"fx"` lines, then commit.
        let generated_fx_lines = generated.len();
        if let Some(ev_sec) = working.events_section_mut() {
            for idx in karaoke_source_indices {
                if let Some(ev_mut) = ev_sec.get_event_mut(idx) {
                    ev_mut.set_kind(EventKind::Comment);
                    ev_mut.set_effect_str("karaoke");
                }
            }
            ev_sec.extend_events(generated);
        }
        if let Some(done) = staged {
            *script = done;
        }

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
fn fxgroup_enabled(fxgroup_tbl: Option<&Table>, name: Option<&str>) -> bool {
    let Some(g) = name else {
        return true;
    };
    let Some(tbl) = fxgroup_tbl else {
        return true;
    };
    // Aegisub 3.5.1: `fxgroup[name] ~= false` (nil defaults to true).
    !matches!(tbl.raw_get::<Value>(g), Ok(Value::Boolean(false)))
}

#[inline]
fn set_loop_globals<const FAST: bool>(
    lua: &Lua,
    last: &mut (usize, usize, usize, usize),
    j: usize,
    maxj: usize,
    ci: usize,
    cn: usize,
) {
    if FAST && *last == (j, maxj, ci, cn) {
        return;
    }
    let globals = lua.globals();
    if !FAST || last.0 != j {
        let _ = globals.raw_set("j", j);
        last.0 = j;
    }
    if !FAST || last.1 != maxj {
        let _ = globals.raw_set("maxj", maxj);
        last.1 = maxj;
    }
    if !FAST || last.2 != ci {
        last.2 = ci;
    }
    if !FAST || last.3 != cn {
        last.3 = cn;
    }
}

#[inline]
fn emit_fx_event(
    ctl: &LineControl,
    orig_ev: &AssEvent,
    text: String,
    generated: &mut Vec<AssEvent>,
) {
    let start_cs = u32::try_from(ctl.start_ms.max(0).saturating_add(5) / 10).unwrap_or(u32::MAX);
    let end_cs = u32::try_from(ctl.end_ms.max(0).saturating_add(5) / 10).unwrap_or(u32::MAX);
    generated.push(AssEvent::dialogue_fx(
        ctl.layer,
        AssTime::from_cs(start_cs),
        AssTime::from_cs(end_cs),
        &ctl.style,
        orig_ev.name(),
        orig_ev.margin_l(),
        orig_ev.margin_r(),
        orig_ev.margin_v(),
        text,
    ));
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn append_unit_text(
    pt: &ParsedTemplate,
    line: &PreprocessedLine,
    orig_ev: &AssEvent,
    syl: Option<&KaraskelSyllable>,
    furi: Option<&FuriganaEntry>,
    char_text: Option<&str>,
    karaskel_out: &KaraskelOutput,
    out_buf: &mut String,
) {
    if pt.notext {
        return;
    }
    if let Some(ch) = char_text {
        out_buf.push_str(ch);
    } else if let Some(f) = furi {
        out_buf.push_str(karaskel_out.furigana_text(f));
    } else if let Some(s) = syl {
        if pt.keeptags {
            append_syl_with_tags(orig_ev.text(), s.i, karaskel_out.syllable_text(s), out_buf);
        } else {
            out_buf.push_str(karaskel_out.syllable_text(s));
        }
    } else if pt.keeptags {
        if pt.nokeepbreak {
            append_without_linebreaks(orig_ev.text(), out_buf);
        } else {
            out_buf.push_str(orig_ev.text());
        }
    } else {
        out_buf.push_str(karaskel_out.line_text(line));
    }
}

#[allow(clippy::too_many_arguments)]
fn evaluate_segments_pure(
    pt: &ParsedTemplate,
    ctl: &mut LineControl,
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
) {
    for seg in &pt.compiled_segments {
        match seg {
            TemplateSegment::Literal(lit) => out_buf.push_str(lit),
            TemplateSegment::Var(v) | TemplateSegment::FastLoopVar { var: v, .. } => {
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
            }
            TemplateSegment::UnknownVar(name) => {
                out_buf.push('$');
                out_buf.push_str(name);
            }
            TemplateSegment::FastRetime {
                mode, s_adj, e_adj, ..
            } => {
                apply_retime_ctl(ctl, *mode, *s_adj, *e_adj);
            }
            TemplateSegment::Expr { .. } => {}
        }
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn run_template_unit<const FAST: bool>(
    lua: Option<&Lua>,
    tables: Option<&LuaEnvTables>,
    pt: &ParsedTemplate,
    mixins: &[&ParsedTemplate],
    compiled_exprs: &[Function],
    used_expr_vars: &[InlineVar],
    iv_buf: &mut String,
    ctl_state: &Rc<RefCell<LineControl>>,
    retime_redefined: bool,
    loop_vars_may_mutate: bool,
    need_lua_tables: bool,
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
    let line_tbl = tables.map(|t| &t.line);
    let fxgroup_tbl = tables.map(|t| &t.fxgroup);
    let unit_uses_lua = !FAST
        || retime_redefined
        || loop_vars_may_mutate
        || pt
            .compiled_segments
            .iter()
            .any(|s| matches!(s, TemplateSegment::Expr { .. }))
        || mixins.iter().any(|m| {
            m.compiled_segments
                .iter()
                .any(|s| matches!(s, TemplateSegment::Expr { .. }))
        });

    if !unit_uses_lua {
        // Pure Rust fast path: single RefCell borrow across all loop iterations, zero Lua calls.
        let mut ctl = ctl_state.borrow_mut();
        let syl_start_ms = furi.map_or_else(|| syl.map_or(0, |s| s.start_time), |f| f.start_time);
        let syl_end_ms = furi.map_or_else(
            || syl.map_or(line.duration_ms, |s| s.end_time),
            |f| f.end_time,
        );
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
        ctl.syl_start_ms = syl_start_ms;
        ctl.syl_end_ms = syl_end_ms;
        generated.reserve(maxj);

        let pre_unit_text: Option<&str> = if pt.notext {
            Some("")
        } else if let Some(ch) = char_text {
            Some(ch)
        } else if let Some(f) = furi {
            Some(karaskel_out.furigana_text(f))
        } else if let Some(s) = syl {
            (!pt.keeptags).then(|| karaskel_out.syllable_text(s))
        } else if !pt.keeptags {
            Some(karaskel_out.line_text(line))
        } else {
            None
        };

        while j <= maxj {
            if pt.notime {
                ctl.start_ms = pt.start_ms;
                ctl.end_ms = pt.end_ms;
            } else {
                ctl.start_ms = line.start_ms;
                ctl.end_ms = line.end_ms;
            }
            ctl.retimed = false;

            out_buf.clear();
            evaluate_segments_pure(
                pt,
                &mut ctl,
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
            );
            for m in mixins {
                if !fxgroup_enabled(fxgroup_tbl, m.fxgroup.as_deref()) {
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
                    evaluate_segments_pure(
                        m,
                        &mut ctl,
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
                    );
                }
            }
            if let Some(ut) = pre_unit_text {
                out_buf.push_str(ut);
            } else {
                append_unit_text(
                    pt,
                    line,
                    orig_ev,
                    syl,
                    furi,
                    char_text,
                    karaskel_out,
                    out_buf,
                );
            }
            emit_fx_event(&ctl, orig_ev, out_buf.clone(), generated);
            j += 1;
        }
        return Ok(());
    }

    while j <= maxj {
        iterations += 1;
        if iterations > MAX_TEMPLATE_LOOPS {
            return Err(KaraError::LuaError {
                line_index: pt.line_index,
                message: format!("template loop iterations exceeded limit ({MAX_TEMPLATE_LOOPS})"),
            });
        }
        let restore_line_tbl = {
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
            if ctl.loop_globals_dirty {
                *last_globals = (usize::MAX, usize::MAX, usize::MAX, usize::MAX);
                ctl.loop_globals_dirty = false;
            }
            let was_dirty = ctl.line_tbl_dirty_from_ctl;
            ctl.line_tbl_dirty_from_ctl = false;
            was_dirty
        };

        if let Some(lt) = line_tbl
            && need_lua_tables
            && restore_line_tbl
        {
            let ctl = ctl_state.borrow();
            let _ = lt.raw_set("start_time", ctl.start_ms);
            let _ = lt.raw_set("end_time", ctl.end_ms);
            let _ = lt.raw_set("duration", ctl.end_ms.saturating_sub(ctl.start_ms));
            let _ = lt.raw_set("layer", ctl.layer);
            let _ = lt.raw_set("style", ctl.style.as_str());
        }

        if let Some(lua) = lua {
            set_loop_globals::<FAST>(lua, last_globals, j, maxj, ci, cn);
            if !used_expr_vars.is_empty() {
                let ctl = ctl_state.borrow();
                set_used_expr_inline_vars(
                    lua,
                    used_expr_vars,
                    false,
                    iv_buf,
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
        }

        let mut line_tbl_dirty = false;
        out_buf.clear();
        evaluate_segments::<FAST>(
            lua,
            pt,
            compiled_exprs,
            used_expr_vars,
            iv_buf,
            ctl_state,
            line_tbl,
            &mut line_tbl_dirty,
            retime_redefined,
            loop_vars_may_mutate,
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
            if !fxgroup_enabled(fxgroup_tbl, m.fxgroup.as_deref()) {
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
                evaluate_segments::<FAST>(
                    lua,
                    m,
                    compiled_exprs,
                    used_expr_vars,
                    iv_buf,
                    ctl_state,
                    line_tbl,
                    &mut line_tbl_dirty,
                    retime_redefined,
                    loop_vars_may_mutate,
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

        append_unit_text(
            pt,
            line,
            orig_ev,
            syl,
            furi,
            char_text,
            karaskel_out,
            out_buf,
        );

        {
            let ctl = ctl_state.borrow();
            emit_fx_event(&ctl, orig_ev, out_buf.clone(), generated);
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

fn flush_line_tbl(
    ctl_state: &Rc<RefCell<LineControl>>,
    line_tbl: Option<&Table>,
    dirty: &mut bool,
) {
    let mut ctl = ctl_state.borrow_mut();
    if let Some(lt) = line_tbl {
        let _ = lt.raw_set("start_time", ctl.start_ms);
        let _ = lt.raw_set("end_time", ctl.end_ms);
        let _ = lt.raw_set("duration", ctl.end_ms.saturating_sub(ctl.start_ms));
    }
    ctl.line_tbl_dirty_from_ctl = true;
    *dirty = false;
}

fn write_scalar_lua_val(val: &Value, out: &mut String) {
    match val {
        Value::Boolean(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Integer(n) => push_i64(out, *n),
        Value::Number(n) => format_num(out, *n),
        _ => {}
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn evaluate_segments<const FAST: bool>(
    lua: Option<&Lua>,
    pt: &ParsedTemplate,
    compiled_exprs: &[Function],
    used_expr_vars: &[InlineVar],
    iv_buf: &mut String,
    ctl_state: &Rc<RefCell<LineControl>>,
    line_tbl: Option<&Table>,
    line_tbl_dirty: &mut bool,
    retime_redefined: bool,
    loop_vars_may_mutate: bool,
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
            TemplateSegment::FastLoopVar {
                expr_index,
                var,
                raw,
            } => {
                if FAST && !loop_vars_may_mutate {
                    let ctl = ctl_state.borrow();
                    write_inline_var(
                        *var,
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
                    if *line_tbl_dirty {
                        flush_line_tbl(ctl_state, line_tbl, line_tbl_dirty);
                    }
                    if let Some(func) = compiled_exprs.get(*expr_index) {
                        let val: Value = func.call(()).map_err(|e| KaraError::LuaError {
                            line_index: pt.line_index,
                            message: format!("runtime error in `!{raw}!`: {e}"),
                        })?;
                        write_scalar_lua_val(&val, out_buf);
                    }
                }
            }
            TemplateSegment::FastRetime {
                expr_index,
                mode,
                s_adj,
                e_adj,
            } => {
                if FAST && !retime_redefined {
                    let mut ctl = ctl_state.borrow_mut();
                    apply_retime_ctl(&mut ctl, *mode, *s_adj, *e_adj);
                    *line_tbl_dirty = true;
                } else if let Some(func) = compiled_exprs.get(*expr_index) {
                    let _val: Value = func.call(()).map_err(|e| KaraError::LuaError {
                        line_index: pt.line_index,
                        message: format!("runtime error in `retime`: {e}"),
                    })?;
                }
                if let Some(lua) = lua
                    && !used_expr_vars.is_empty()
                {
                    let ctl = ctl_state.borrow();
                    set_used_expr_inline_vars(
                        lua,
                        used_expr_vars,
                        true,
                        iv_buf,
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
            }
            TemplateSegment::Expr { expr_index, raw } => {
                if *line_tbl_dirty {
                    flush_line_tbl(ctl_state, line_tbl, line_tbl_dirty);
                }
                if let Some(func) = compiled_exprs.get(*expr_index) {
                    let val: Value = func.call(()).map_err(|e| KaraError::LuaError {
                        line_index: pt.line_index,
                        message: format!("runtime error in `!{raw}!`: {e}"),
                    })?;
                    if let Some(lua) = lua
                        && !used_expr_vars.is_empty()
                        && ctl_state.borrow().line_tbl_dirty_from_ctl
                    {
                        let ctl = ctl_state.borrow();
                        set_used_expr_inline_vars(
                            lua,
                            used_expr_vars,
                            true,
                            iv_buf,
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
