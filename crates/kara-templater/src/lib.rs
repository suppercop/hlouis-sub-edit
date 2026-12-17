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

mod lua_pattern;
mod parser;
mod sandbox;
#[cfg(test)]
mod tests;
mod yutils;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::Write as _;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ass_core::{AssEvent, AssStyle, AssTime, EventKind, ScriptFile};
use karaskel::{
    FuriganaEntry, KaraskelOutput, KaraskelSyllable, PreprocessedLine, ScriptMeta, TemplateClass,
    TemplateKind, TextExtents, collect_head, compute_line_pos, preprocess_script_into,
};
use mlua::{Function, Lua, Table, Value};
use template_doctor::{Diagnostic, Severity, lint_script};
use thiserror::Error;

use crate::parser::{normalize_expr_vars_and_collect, parse_template_line};
use crate::sandbox::{
    LuaEnvTables, LuaTableUsage, SYL_FIELD_ALL, SYL_FIELD_CENTER, SYL_FIELD_DURATION,
    SYL_FIELD_END_TIME, SYL_FIELD_HEIGHT, SYL_FIELD_HIGHLIGHTS, SYL_FIELD_I, SYL_FIELD_INLINE_FX,
    SYL_FIELD_KDUR, SYL_FIELD_LEFT, SYL_FIELD_MID_TIME, SYL_FIELD_POSTSPACE, SYL_FIELD_PRESPACE,
    SYL_FIELD_RIGHT, SYL_FIELD_START_TIME, SYL_FIELD_STYLE, SYL_FIELD_TAG, SYL_FIELD_TEXT,
    SYL_FIELD_TEXT_SPACESTRIPPED, SYL_FIELD_TEXT_STRIPPED, SYL_FIELD_WIDTH, SYL_FIELD_X,
    SYL_FIELD_Y, SandboxState, create_sandbox_with_cancel, install_tenv_helpers, reset_syl_isfuri,
    set_char_globals, set_furi_globals, set_line_globals, set_syl_globals,
};

/// Maximum number of loop iterations permitted for a single template unit (`loop N`, `maxloop(N)`,
/// or `loopctl`) to prevent runaway / `DoS` templates.
pub const MAX_TEMPLATE_LOOPS: usize = 10_000;

/// Optional video timing/resolution/keyframe metadata exposed to Lua `aegisub.*` helpers.
#[derive(Debug, Clone, Default)]
pub struct VideoContext {
    /// Video frame width in pixels.
    pub width: u32,
    /// Video frame height in pixels.
    pub height: u32,
    /// Display aspect ratio (if `<= 0.0`, derived from `width / height`).
    pub aspect_ratio: f64,
    /// Aegisub aspect ratio type (`0` = square, `1` = 4:3, `2` = 16:9, `3` = 2.35, `4` = custom).
    pub aspect_ratio_type: i32,
    /// Nominal framerate numerator (used when `frame_times_ms` is empty).
    pub fps_num: u32,
    /// Nominal framerate denominator.
    pub fps_den: u32,
    /// Optional VFR per-frame start timestamps in milliseconds (sorted).
    pub frame_times_ms: Vec<i64>,
    /// Keyframe frame numbers.
    pub keyframes: Vec<u32>,
}

#[inline]
pub(crate) const fn cfr_ms_from_frame(frame: i64, fps_num: u32, fps_den: u32) -> i64 {
    let num = fps_num as i64;
    let den = fps_den as i64;
    (frame
        .saturating_mul(den)
        .saturating_mul(1000)
        .saturating_add(num / 2))
        / num
}

#[inline]
pub(crate) fn cfr_frame_from_ms(ms: i64, fps_num: u32, fps_den: u32) -> i64 {
    let num = i64::from(fps_num);
    let den = i64::from(fps_den);
    if ms < 0 {
        return 0;
    }
    (ms.saturating_add(1)
        .saturating_mul(num)
        .saturating_sub(1)
        .saturating_sub(num / 2))
    .div_euclid(den.saturating_mul(1000))
    .max(0)
}

/// Derives a nominal `(fps_num, fps_den)` rational framerate from sorted VFR frame timestamps,
/// avoiding a hardcoded 23.976 fps fallback on VFR 25/29.97/59.94 fps streams.
#[must_use]
pub fn nominal_fps_from_frame_times(frame_times_ms: &[i64]) -> (u32, u32) {
    if frame_times_ms.len() >= 2 {
        let first = frame_times_ms[0];
        let last = frame_times_ms[frame_times_ms.len() - 1];
        let span_ms = (last - first).max(1);
        let frames = u128::try_from(frame_times_ms.len() - 1).unwrap_or(1);
        let num = u32::try_from(
            (frames * 1_000_000 / u128::from(span_ms.cast_unsigned()))
                .clamp(1, u128::from(u32::MAX)),
        )
        .unwrap_or(24_000);
        (num, 1_000)
    } else {
        (24_000, 1_001)
    }
}

impl VideoContext {
    /// Effective `(fps_num, fps_den)`: uses explicit CFR rate if valid, otherwise derives nominal
    /// average FPS from [`Self::frame_times_ms`] when at least 2 timestamps are present.
    #[must_use]
    pub fn effective_fps(&self) -> Option<(u32, u32)> {
        if self.fps_num > 0 && self.fps_den > 0 {
            Some((self.fps_num, self.fps_den))
        } else if self.frame_times_ms.len() >= 2 {
            Some(nominal_fps_from_frame_times(&self.frame_times_ms))
        } else {
            None
        }
    }

    /// Maps a 0-based video frame index to its timestamp in milliseconds (Aegisub `ms_from_frame`).
    #[must_use]
    pub fn ms_from_frame(&self, frame: i64) -> Option<i64> {
        if frame < 0 {
            return None;
        }
        let f_idx = usize::try_from(frame).unwrap_or(usize::MAX);
        if !self.frame_times_ms.is_empty() {
            if let Some(&t) = self.frame_times_ms.get(f_idx) {
                return Some(t);
            }
            if let Some((num, den)) = self.effective_fps() {
                let last_idx = self.frame_times_ms.len() - 1;
                let last_t = self.frame_times_ms[last_idx];
                #[allow(clippy::cast_possible_wrap)]
                let delta_frames = frame - (last_idx as i64);
                return Some(last_t.saturating_add(cfr_ms_from_frame(delta_frames, num, den)));
            }
            return None;
        }
        let (num, den) = self.effective_fps()?;
        Some(cfr_ms_from_frame(frame, num, den))
    }

    /// Maps a timestamp in milliseconds to its 0-based video frame index (`frame_from_ms`).
    #[must_use]
    pub fn frame_from_ms(&self, ms: i64) -> Option<i64> {
        if !self.frame_times_ms.is_empty() {
            let last_idx = self.frame_times_ms.len() - 1;
            let last_t = self.frame_times_ms[last_idx];
            if ms > last_t
                && let Some((num, den)) = self.effective_fps()
            {
                let delta_frames = cfr_frame_from_ms(ms - last_t, num, den);
                #[allow(clippy::cast_possible_wrap)]
                return Some((last_idx as i64).saturating_add(delta_frames));
            }
            let f = self
                .frame_times_ms
                .partition_point(|&t| t <= ms)
                .saturating_sub(1);
            #[allow(clippy::cast_possible_wrap)]
            return Some(f as i64);
        }
        let (num, den) = self.effective_fps()?;
        Some(cfr_frame_from_ms(ms, num, den))
    }
}

/// Lazy font byte loader callback invoked on demand by `Yutils` (`(family_lower, weight, italic)`).
pub type FontBytesLoader = Arc<dyn Fn(&str, u16, bool) -> Option<Arc<Vec<u8>>> + Send + Sync>;

/// Shared font file bytes and the selected face index (zero for single-face files).
pub type FontFace = (Arc<Vec<u8>>, u32);
/// Lazy collection-aware loader with the same lookup key as [`FontBytesLoader`].
pub type FontFaceLoader = Arc<dyn Fn(&str, u16, bool) -> Option<FontFace> + Send + Sync>;

/// Configuration & sandbox limits for [`KaraTemplater`].
#[derive(Clone)]
pub struct EngineConfig {
    /// Maximum `LuaJIT` heap memory in bytes (default: 128 MiB).
    pub memory_limit_bytes: usize,
    /// Maximum Lua VM instructions before aborting (default: 50,000,000).
    pub max_instructions: u64,
    /// Wall-clock execution timeout (default: 10 s).
    pub timeout: Duration,
    /// Run `template-doctor` before execution and abort on `Severity::Error` diagnostics.
    pub abort_on_lint_errors: bool,
    /// Generate furigana syllables during `karaskel` preprocessing.
    pub generate_furigana: bool,
    /// Optional video metadata for `aegisub.video_size`, `ms_from_frame`, `frame_from_ms`, `keyframes`.
    pub video: Option<VideoContext>,
    /// Optional raw TTF/OTF/TTC font bytes keyed by lowercase family name for `Yutils.shape.text`.
    pub font_bytes: HashMap<String, Vec<u8>>,
    /// Optional lazy callback to load font bytes only when `Yutils` looks up a font.
    pub font_loader: Option<FontBytesLoader>,
    /// Collection-aware alternative, preferred over [`Self::font_loader`] when supplied.
    pub font_face_loader: Option<FontFaceLoader>,
    /// Optional external cancellation signal checked in Lua hooks, stdlib loops, and line loops.
    pub cancel: Option<Arc<AtomicBool>>,
}

impl std::fmt::Debug for EngineConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineConfig")
            .field("memory_limit_bytes", &self.memory_limit_bytes)
            .field("max_instructions", &self.max_instructions)
            .field("timeout", &self.timeout)
            .field("abort_on_lint_errors", &self.abort_on_lint_errors)
            .field("generate_furigana", &self.generate_furigana)
            .field("video", &self.video)
            .field("font_bytes_len", &self.font_bytes.len())
            .field(
                "has_font_loader",
                &(self.font_loader.is_some() || self.font_face_loader.is_some()),
            )
            .field("has_cancel", &self.cancel.is_some())
            .finish()
    }
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            memory_limit_bytes: 128 * 1024 * 1024,
            max_instructions: 50_000_000,
            timeout: Duration::from_secs(10),
            abort_on_lint_errors: false,
            generate_furigana: true,
            video: None,
            font_bytes: HashMap::new(),
            font_loader: None,
            font_face_loader: None,
            cancel: None,
        }
    }
}

#[derive(Clone, Copy)]
struct CancelToken<'a> {
    lua: &'a Cell<bool>,
    ext: Option<&'a AtomicBool>,
    deadline: Option<Instant>,
}

impl CancelToken<'_> {
    #[inline]
    fn is_cancelled(self) -> bool {
        self.lua.get() || self.ext.is_some_and(|c| c.load(Ordering::Relaxed))
    }

    #[inline]
    fn check(self, line_index: usize) -> Result<(), KaraError> {
        if self.is_cancelled() {
            return Err(KaraError::Cancelled);
        }
        if let Some(dl) = self.deadline
            && Instant::now() >= dl
        {
            return Err(KaraError::LuaError {
                line_index,
                message: "`LuaJIT` sandbox limit exceeded (timeout or instruction budget)"
                    .to_owned(),
            });
        }
        Ok(())
    }

    #[inline]
    fn check_lightweight(self) -> Result<(), KaraError> {
        if self.is_cancelled() {
            Err(KaraError::Cancelled)
        } else {
            Ok(())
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

    /// Execution aborted cleanly via `aegisub.cancel()`.
    #[error("karaoke templater execution cancelled by script")]
    Cancelled,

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
    /// Diagnostic messages recorded via `aegisub.debug.out` / `aegisub.log`.
    pub logs: Vec<String>,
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
    pub(crate) used_vars: Vec<InlineVar>,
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

    pub(crate) const fn is_string_var(self) -> bool {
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

#[derive(Debug, Clone, Copy)]
pub(crate) enum FastRpnOp {
    Const(f64),
    Var(InlineVar),
    Neg,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
}

#[derive(Debug, Clone)]
pub(crate) enum TemplateSegment {
    Literal(String),
    Var(InlineVar),
    UnknownVar(String),
    FastLoopVar {
        expr_index: usize,
        var: InlineVar,
    },
    FastRetime {
        expr_index: usize,
        mode: RetimeMode,
        s_adj: f64,
        e_adj: f64,
    },
    FastExpr {
        expr_index: usize,
        rpn: Box<[FastRpnOp]>,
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

/// Explicit Strip removes generated FX and restores commented karaoke sources in O(N).
pub fn strip_fx_lines(script: &mut ScriptFile) -> usize {
    remove_fx(script, true)
}

fn remove_fx(script: &mut ScriptFile, restore_sources: bool) -> usize {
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
        if restore_sources && ev.kind() == EventKind::Comment {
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

#[derive(Clone, Copy)]
enum InlineVal<'a> {
    Int(i64),
    Float(f64),
    Str(&'a str),
}

impl InlineVal<'_> {
    #[inline]
    #[allow(clippy::cast_precision_loss)]
    fn as_f64(self) -> f64 {
        match self {
            Self::Int(i) => i as f64,
            Self::Float(f) => f,
            Self::Str(_) => 0.0,
        }
    }
}

#[inline]
fn floor_round_val(v: f64) -> InlineVal<'static> {
    let r = (v + 0.5).floor();
    if r.is_finite() && r.abs() < 1e15 {
        #[allow(clippy::cast_possible_truncation)]
        InlineVal::Int(r as i64)
    } else {
        InlineVal::Float(v)
    }
}

#[inline]
fn unit_start_ms(unit_syl: Option<&KaraskelSyllable>, furi: Option<&FuriganaEntry>) -> i64 {
    furi.map_or_else(|| unit_syl.map_or(0, |s| s.start_time), |f| f.start_time)
}

#[inline]
fn unit_end_ms(
    line: &PreprocessedLine,
    unit_syl: Option<&KaraskelSyllable>,
    furi: Option<&FuriganaEntry>,
) -> i64 {
    furi.map_or_else(
        || unit_syl.map_or(line.duration_ms, |s| s.end_time),
        |f| f.end_time,
    )
}

#[inline]
fn unit_dur_ms(
    line: &PreprocessedLine,
    unit_syl: Option<&KaraskelSyllable>,
    furi: Option<&FuriganaEntry>,
) -> i64 {
    furi.map_or_else(
        || unit_syl.map_or(line.duration_ms, |s| s.duration),
        |f| f.duration,
    )
}

/// Evaluates `inline_var` into a strongly typed scalar/string value with zero allocations.
#[inline]
#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    clippy::cast_possible_wrap
)]
fn eval_inline_var<'a>(
    var: InlineVar,
    line: &PreprocessedLine,
    orig_ev: &'a AssEvent,
    line_style: &AssStyle,
    li: usize,
    ln: usize,
    parent_syl: Option<&KaraskelSyllable>,
    char_syl: Option<&KaraskelSyllable>,
    furi: Option<&FuriganaEntry>,
    ctl: &'a LineControl,
    j: usize,
    ci: usize,
    cn: usize,
    fi: usize,
    fn_count: usize,
    char_text: Option<&'a str>,
    meta: &ScriptMeta,
    karaskel_out: &'a KaraskelOutput,
) -> InlineVal<'a> {
    let unit_syl = char_syl.or(parent_syl);

    match var {
        InlineVar::Start => {
            if !ctl.retimed && (unit_syl.is_some() || furi.is_some()) {
                InlineVal::Int(unit_start_ms(unit_syl, furi))
            } else {
                InlineVal::Int(ctl.start_ms)
            }
        }
        InlineVar::End => {
            if !ctl.retimed && (unit_syl.is_some() || furi.is_some()) {
                InlineVal::Int(unit_end_ms(line, unit_syl, furi))
            } else {
                InlineVal::Int(ctl.end_ms)
            }
        }
        InlineVar::Dur => {
            if !ctl.retimed && (unit_syl.is_some() || furi.is_some()) {
                InlineVal::Int(unit_dur_ms(line, unit_syl, furi))
            } else {
                InlineVal::Int(ctl.end_ms.saturating_sub(ctl.start_ms))
            }
        }
        InlineVar::Mid => {
            if !ctl.retimed && (unit_syl.is_some() || furi.is_some()) {
                let st = unit_start_ms(unit_syl, furi);
                let d = unit_dur_ms(line, unit_syl, furi);
                InlineVal::Int(st.saturating_add(d / 2))
            } else {
                InlineVal::Int(i64::midpoint(ctl.start_ms, ctl.end_ms))
            }
        }
        InlineVar::LStart => InlineVal::Int(line.start_ms),
        InlineVar::LEnd => InlineVal::Int(line.end_ms),
        InlineVar::LDur => InlineVal::Int(line.duration_ms),
        InlineVar::LMid => InlineVal::Int(line.start_ms.saturating_add(line.duration_ms / 2)),
        InlineVar::SStart => InlineVal::Int(
            furi.map_or_else(|| parent_syl.map_or(0, |s| s.start_time), |f| f.start_time),
        ),
        InlineVar::SEnd => InlineVal::Int(furi.map_or_else(
            || parent_syl.map_or(line.duration_ms, |s| s.end_time),
            |f| f.end_time,
        )),
        InlineVar::SDur => InlineVal::Int(furi.map_or_else(
            || parent_syl.map_or(line.duration_ms, |s| s.duration),
            |f| f.duration,
        )),
        InlineVar::SMid => {
            let st = furi.map_or_else(|| parent_syl.map_or(0, |s| s.start_time), |f| f.start_time);
            let d = furi.map_or_else(
                || parent_syl.map_or(line.duration_ms, |s| s.duration),
                |f| f.duration,
            );
            InlineVal::Int(st.saturating_add(d / 2))
        }
        InlineVar::CStart => InlineVal::Int(unit_start_ms(unit_syl, furi)),
        InlineVar::CEnd => InlineVal::Int(unit_end_ms(line, unit_syl, furi)),
        InlineVar::CDur => InlineVal::Int(unit_dur_ms(line, unit_syl, furi)),
        InlineVar::CMid => {
            let st = unit_start_ms(unit_syl, furi);
            let d = unit_dur_ms(line, unit_syl, furi);
            InlineVal::Int(st.saturating_add(d / 2))
        }
        InlineVar::KDur => InlineVal::Int(unit_dur_ms(line, unit_syl, furi) / 10),
        InlineVar::Si => InlineVal::Int(parent_syl.map_or(0, |s| s.i as i64)),
        InlineVar::Sn => InlineVal::Int(karaskel_out.line_kara_count(line) as i64),
        InlineVar::Li => InlineVal::Int(li as i64),
        InlineVar::Ln => InlineVal::Int(ln as i64),
        InlineVar::Ci => InlineVal::Int(ci as i64),
        InlineVar::Cn => InlineVal::Int(cn as i64),
        InlineVar::Fi => InlineVal::Int(fi as i64),
        InlineVar::Fn => InlineVal::Int(fn_count as i64),
        InlineVar::FStart => {
            InlineVal::Int(furi.map_or_else(|| unit_start_ms(unit_syl, None), |f| f.start_time))
        }
        InlineVar::FEnd => {
            InlineVal::Int(furi.map_or_else(|| unit_end_ms(line, unit_syl, None), |f| f.end_time))
        }
        InlineVar::FMid => InlineVal::Int(furi.map_or_else(
            || unit_start_ms(unit_syl, None).saturating_add(unit_dur_ms(line, unit_syl, None) / 2),
            |f| f.start_time.saturating_add(f.duration / 2),
        )),
        InlineVar::FDur => {
            InlineVal::Int(furi.map_or_else(|| unit_dur_ms(line, unit_syl, None), |f| f.duration))
        }
        InlineVar::FX => floor_round_val(furi.map_or(line.x, |f| furi_x_coord(line, f))),
        InlineVar::FCenter => floor_round_val(furi.map_or(line.center, |f| line.left + f.center)),
        InlineVar::FY | InlineVar::SY | InlineVar::CY => floor_round_val(syl_y_coord(line, furi)),
        InlineVar::FMiddle | InlineVar::SMiddle | InlineVar::CMiddle => {
            floor_round_val(furi.map_or(line.middle, |f| furi_middle(line, f)))
        }
        InlineVar::FLeft => floor_round_val(furi.map_or(line.left, |f| line.left + f.left)),
        InlineVar::FRight => floor_round_val(furi.map_or(line.right, |f| line.left + f.right)),
        InlineVar::FTop | InlineVar::STop | InlineVar::CTop => {
            floor_round_val(furi.map_or(line.top, |f| furi_top(line, f)))
        }
        InlineVar::FBottom | InlineVar::SBottom | InlineVar::CBottom => {
            floor_round_val(furi.map_or(line.bottom, |_| (line.top + 0.5).floor()))
        }
        InlineVar::FWidth => floor_round_val(furi.map_or(line.width, |f| f.width)),
        InlineVar::FHeight => InlineVal::Float(furi.map_or(line.height, |f| f.height)),
        InlineVar::J => InlineVal::Int(j as i64),
        InlineVar::MaxJ => InlineVal::Int(ctl.max_loops as i64),
        InlineVar::Layer => InlineVal::Int(i64::from(ctl.layer)),
        InlineVar::Style => InlineVal::Str(&ctl.style),
        InlineVar::LStyle => InlineVal::Str(orig_ev.style()),
        InlineVar::Actor => InlineVal::Str(orig_ev.name()),
        InlineVar::Effect => InlineVal::Str(orig_ev.effect()),
        InlineVar::MarginL => {
            let m = if orig_ev.margin_l() > 0 {
                orig_ev.margin_l()
            } else {
                line_style.margin_l()
            };
            InlineVal::Int(i64::from(m))
        }
        InlineVar::MarginR => {
            let m = if orig_ev.margin_r() > 0 {
                orig_ev.margin_r()
            } else {
                line_style.margin_r()
            };
            InlineVal::Int(i64::from(m))
        }
        InlineVar::MarginV => {
            let m = if orig_ev.margin_v() > 0 {
                orig_ev.margin_v()
            } else {
                line_style.margin_v()
            };
            InlineVal::Int(i64::from(m))
        }
        InlineVar::X => {
            let v = furi.map_or_else(
                || unit_syl.map_or(line.x, |s| syl_x_coord(line, s)),
                |f| furi_x_coord(line, f),
            );
            floor_round_val(v)
        }
        InlineVar::Center => {
            let v = furi.map_or_else(
                || unit_syl.map_or(line.center, |s| line.left + s.center),
                |f| line.left + f.center,
            );
            floor_round_val(v)
        }
        InlineVar::Y => {
            let v = if unit_syl.is_some() || furi.is_some() {
                syl_y_coord(line, furi)
            } else {
                line.y
            };
            floor_round_val(v)
        }
        InlineVar::Middle => floor_round_val(furi.map_or(line.middle, |f| furi_middle(line, f))),
        InlineVar::Left => {
            let v = furi.map_or_else(
                || unit_syl.map_or(line.left, |s| line.left + s.left),
                |f| line.left + f.left,
            );
            floor_round_val(v)
        }
        InlineVar::Right => {
            let v = furi.map_or_else(
                || unit_syl.map_or(line.right, |s| line.left + s.right),
                |f| line.left + f.right,
            );
            floor_round_val(v)
        }
        InlineVar::Top => floor_round_val(furi.map_or(line.top, |f| furi_top(line, f))),
        InlineVar::Bottom => {
            floor_round_val(furi.map_or(line.bottom, |_| (line.top + 0.5).floor()))
        }
        InlineVar::Width => {
            let v = furi.map_or_else(|| unit_syl.map_or(line.width, |s| s.width), |f| f.width);
            floor_round_val(v)
        }
        InlineVar::Height => {
            if let Some(f) = furi {
                InlineVal::Float(f.height)
            } else if let Some(s) = unit_syl {
                InlineVal::Float(s.height)
            } else {
                floor_round_val(line.height)
            }
        }
        InlineVar::LX => floor_round_val(line.x),
        InlineVar::LCenter => floor_round_val(line.center),
        InlineVar::LY => floor_round_val(line.y),
        InlineVar::LMiddle => floor_round_val(line.middle),
        InlineVar::LLeft => floor_round_val(line.left),
        InlineVar::LRight => floor_round_val(line.right),
        InlineVar::LTop => floor_round_val(line.top),
        InlineVar::LBottom => floor_round_val(line.bottom),
        InlineVar::LWidth => floor_round_val(line.width),
        InlineVar::LHeight => floor_round_val(line.height),
        InlineVar::SX => floor_round_val(parent_syl.map_or(line.x, |s| syl_x_coord(line, s))),
        InlineVar::SCenter => {
            floor_round_val(parent_syl.map_or(line.center, |s| line.left + s.center))
        }
        InlineVar::SLeft => floor_round_val(parent_syl.map_or(line.left, |s| line.left + s.left)),
        InlineVar::SRight => {
            floor_round_val(parent_syl.map_or(line.right, |s| line.left + s.right))
        }
        InlineVar::SWidth => floor_round_val(parent_syl.map_or(line.width, |s| s.width)),
        InlineVar::SHeight => InlineVal::Float(parent_syl.map_or(line.height, |s| s.height)),
        InlineVar::CX => floor_round_val(unit_syl.map_or(line.x, |s| syl_x_coord(line, s))),
        InlineVar::CCenter => {
            floor_round_val(unit_syl.map_or(line.center, |s| line.left + s.center))
        }
        InlineVar::CLeft => floor_round_val(unit_syl.map_or(line.left, |s| line.left + s.left)),
        InlineVar::CRight => floor_round_val(unit_syl.map_or(line.right, |s| line.left + s.right)),
        InlineVar::CWidth => floor_round_val(unit_syl.map_or(line.width, |s| s.width)),
        InlineVar::CHeight => InlineVal::Float(unit_syl.map_or(line.height, |s| s.height)),
        InlineVar::ResX => InlineVal::Float(meta.res_x),
        InlineVar::ResY => InlineVal::Float(meta.res_y),
        InlineVar::Ascent => InlineVal::Float(line.height - line.descent),
        InlineVar::Descent => InlineVal::Float(line.descent),
        InlineVar::ExtLead => InlineVal::Float(line.ext_lead),
        InlineVar::Text => {
            if let Some(ch) = char_text {
                InlineVal::Str(ch)
            } else if let Some(f) = furi {
                InlineVal::Str(karaskel_out.furigana_text(f))
            } else if let Some(s) = unit_syl {
                InlineVal::Str(karaskel_out.syllable_text(s))
            } else {
                InlineVal::Str(karaskel_out.line_text(line))
            }
        }
    }
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn eval_fast_expr(
    rpn: &[FastRpnOp],
    line: &PreprocessedLine,
    orig_ev: &AssEvent,
    line_style: &AssStyle,
    li: usize,
    ln: usize,
    parent_syl: Option<&KaraskelSyllable>,
    char_syl: Option<&KaraskelSyllable>,
    furi: Option<&FuriganaEntry>,
    ctl: &LineControl,
    j: usize,
    ci: usize,
    cn: usize,
    fi: usize,
    fn_count: usize,
    char_text: Option<&str>,
    meta: &ScriptMeta,
    karaskel_out: &KaraskelOutput,
) -> Option<f64> {
    let mut stack = [0.0f64; 64];
    let mut sp = 0usize;
    for &op in rpn {
        match op {
            FastRpnOp::Const(v) => {
                if sp >= stack.len() {
                    return None;
                }
                stack[sp] = v;
                sp += 1;
            }
            FastRpnOp::Var(v) => {
                if sp >= stack.len() {
                    return None;
                }
                stack[sp] = eval_inline_var(
                    v,
                    line,
                    orig_ev,
                    line_style,
                    li,
                    ln,
                    parent_syl,
                    char_syl,
                    furi,
                    ctl,
                    j,
                    ci,
                    cn,
                    fi,
                    fn_count,
                    char_text,
                    meta,
                    karaskel_out,
                )
                .as_f64();
                sp += 1;
            }
            FastRpnOp::Neg => {
                if sp == 0 {
                    return None;
                }
                stack[sp - 1] = -stack[sp - 1];
            }
            FastRpnOp::Add => {
                if sp < 2 {
                    return None;
                }
                sp -= 1;
                stack[sp - 1] += stack[sp];
            }
            FastRpnOp::Sub => {
                if sp < 2 {
                    return None;
                }
                sp -= 1;
                stack[sp - 1] -= stack[sp];
            }
            FastRpnOp::Mul => {
                if sp < 2 {
                    return None;
                }
                sp -= 1;
                stack[sp - 1] *= stack[sp];
            }
            FastRpnOp::Div => {
                if sp < 2 {
                    return None;
                }
                sp -= 1;
                stack[sp - 1] /= stack[sp];
            }
            FastRpnOp::Mod => {
                if sp < 2 {
                    return None;
                }
                sp -= 1;
                let a = stack[sp - 1];
                let b = stack[sp];
                stack[sp - 1] = a - (a / b).floor() * b;
            }
        }
    }
    (sp == 1).then_some(stack[0])
}

/// Evaluates `inline_var` into `out` without allocating.
#[inline]
#[allow(clippy::too_many_arguments)]
fn write_inline_var(
    var: InlineVar,
    out: &mut String,
    line: &PreprocessedLine,
    orig_ev: &AssEvent,
    line_style: &AssStyle,
    li: usize,
    ln: usize,
    parent_syl: Option<&KaraskelSyllable>,
    char_syl: Option<&KaraskelSyllable>,
    furi: Option<&FuriganaEntry>,
    ctl: &LineControl,
    j: usize,
    ci: usize,
    cn: usize,
    fi: usize,
    fn_count: usize,
    char_text: Option<&str>,
    meta: &ScriptMeta,
    karaskel_out: &KaraskelOutput,
) {
    match eval_inline_var(
        var,
        line,
        orig_ev,
        line_style,
        li,
        ln,
        parent_syl,
        char_syl,
        furi,
        ctl,
        j,
        ci,
        cn,
        fi,
        fn_count,
        char_text,
        meta,
        karaskel_out,
    ) {
        InlineVal::Int(i) => push_i64(out, i),
        InlineVal::Float(f) => format_num(out, f),
        InlineVal::Str(s) => out.push_str(s),
    }
}

#[allow(clippy::too_many_arguments)]
fn set_used_expr_inline_vars(
    lua: &Lua,
    used_vars: &[InlineVar],
    only_ctl_mutable: bool,
    line: &PreprocessedLine,
    orig_ev: &AssEvent,
    line_style: &AssStyle,
    li: usize,
    ln: usize,
    parent_syl: Option<&KaraskelSyllable>,
    char_syl: Option<&KaraskelSyllable>,
    furi: Option<&FuriganaEntry>,
    ctl: &LineControl,
    j: usize,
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
        let key = var.lua_global_ident();
        match eval_inline_var(
            var,
            line,
            orig_ev,
            line_style,
            li,
            ln,
            parent_syl,
            char_syl,
            furi,
            ctl,
            j,
            ci,
            cn,
            fi,
            fn_count,
            char_text,
            meta,
            karaskel_out,
        ) {
            InlineVal::Int(i) => {
                let _ = globals.raw_set(key, i);
            }
            InlineVal::Float(f) => {
                let _ = globals.raw_set(key, f);
            }
            InlineVal::Str(s) => {
                let _ = globals.raw_set(key, s);
            }
        }
    }
}

#[inline]
pub(crate) fn syl_x_coord(line: &PreprocessedLine, syl: &KaraskelSyllable) -> f64 {
    match line.alignment {
        1 | 4 | 7 => line.left + syl.left,
        3 | 6 | 9 => line.left + syl.right,
        _ => line.left + syl.center,
    }
}

#[inline]
pub(crate) fn furi_x_coord(line: &PreprocessedLine, furi: &FuriganaEntry) -> f64 {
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
pub(crate) fn syl_y_coord(line: &PreprocessedLine, furi: Option<&FuriganaEntry>) -> f64 {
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

#[inline]
fn is_safe_g_dot_stdlib(src: &str, g_end: usize) -> bool {
    const SAFE_MODULES: &[&str] = &[
        "unicode", "aegisub", "math", "string", "table", "utils", "Yutils", "yutils", "bit",
        "bit32", "os",
    ];
    let rest = &src[g_end..];
    let Some(after_dot) = rest.strip_prefix('.') else {
        return false;
    };
    for m in SAFE_MODULES {
        if let Some(after_mod) = after_dot.strip_prefix(m)
            && after_mod.starts_with('.')
        {
            // Skip past chained identifier segments (`a.b.c`) and check next non-space byte != `=`.
            let bytes = after_mod.as_bytes();
            let mut k = 0usize;
            while k < bytes.len() && (bytes[k] == b'.' || is_lua_ident_byte(bytes[k])) {
                k += 1;
            }
            while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                k += 1;
            }
            return k >= bytes.len() || bytes[k] != b'=' || bytes.get(k + 1) == Some(&b'=');
        }
    }
    false
}

fn has_unsafe_g_access(src: &str) -> bool {
    let bytes = src.as_bytes();
    let mut start = 0usize;
    while let Some(rel) = src[start..].find("_G") {
        let pos = start + rel;
        let end = pos + 2;
        let prev_ok = pos == 0 || !is_lua_ident_byte(bytes[pos - 1]);
        let next_ok = end == bytes.len() || !is_lua_ident_byte(bytes[end]);
        if prev_ok && next_ok && !is_safe_g_dot_stdlib(src, end) {
            return true;
        }
        start = pos + 1;
    }
    false
}

fn may_redefine_retime(src: &str) -> bool {
    let bytes = src.as_bytes();
    let mut start = 0usize;
    while let Some(rel) = src[start..].find("retime") {
        let pos = start + rel;
        let end = pos + 6;
        let prev_ok = pos == 0 || !is_lua_ident_byte(bytes[pos - 1]);
        let next_ok = end == bytes.len() || !is_lua_ident_byte(bytes[end]);
        if prev_ok && next_ok {
            let prefix = src[..pos].trim_end();
            let is_func_def = prefix.ends_with("function")
                && (prefix.len() == 8 || !is_lua_ident_byte(prefix.as_bytes()[prefix.len() - 9]));
            if is_func_def {
                return true;
            }
            let mut k = end;
            while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                k += 1;
            }
            if k >= bytes.len() || bytes[k] != b'(' {
                return true;
            }
        }
        start = pos + 1;
    }
    false
}

fn may_mutate_env_globals(src: &str) -> bool {
    may_redefine_retime(src)
        || has_unsafe_g_access(src)
        || src.contains("rawset")
        || src.contains("setfenv")
        || contains_lua_ident(src, "getfenv")
        || src.contains("_ENV")
        || src.contains("tenv")
        || src.contains("set_temp")
}

fn may_mutate_loop_vars_code(src: &str) -> bool {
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

fn may_mutate_loop_vars_expr(src: &str) -> bool {
    may_mutate_env_globals(src)
        || contains_lua_ident(src, "maxloop")
        || contains_lua_ident(src, "loopctl")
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
        "highlights" => SYL_FIELD_HIGHLIGHTS,
        "style" => SYL_FIELD_STYLE,
        _ => SYL_FIELD_ALL,
    }
}

struct LuaAnalysis {
    usage: LuaTableUsage,
    need_aegisub_scope: bool,
    need_materialize_all: bool,
}

impl LuaAnalysis {
    const ALL: Self = Self {
        usage: LuaTableUsage::ALL,
        need_aegisub_scope: true,
        need_materialize_all: true,
    };
}

#[inline]
fn match_long_bracket_open(bytes: &[u8], pos: usize) -> Option<(usize, usize)> {
    if bytes.get(pos) != Some(&b'[') {
        return None;
    }
    let mut eqs = 0usize;
    let mut p = pos + 1;
    while p < bytes.len() && bytes[p] == b'=' {
        eqs += 1;
        p += 1;
    }
    (bytes.get(p) == Some(&b'[')).then_some((eqs, p + 1))
}

#[inline]
fn skip_long_bracket_body(bytes: &[u8], body_start: usize, eqs: usize) -> Option<usize> {
    let mut i = body_start;
    while i < bytes.len() {
        if bytes[i] == b']' {
            let mut k = i + 1;
            let mut ceq = 0usize;
            while k < bytes.len() && bytes[k] == b'=' && ceq < eqs {
                ceq += 1;
                k += 1;
            }
            if ceq == eqs && bytes.get(k) == Some(&b']') {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

#[inline]
fn apply_line_bracket_key(key: &str, usage: &mut LuaTableUsage) {
    match key {
        "kara" => usage.need_line_kara = true,
        "furi" => usage.need_line_furi = true,
        "styleref" => usage.need_styleref = true,
        _ => {}
    }
}

#[inline]
fn scan_line_bracket_access(
    src: &str,
    bytes: &[u8],
    after_ident: usize,
    usage: &mut LuaTableUsage,
) {
    let len = bytes.len();
    let mut p = after_ident;
    while p < len && bytes[p].is_ascii_whitespace() {
        p += 1;
    }
    if bytes.get(p) != Some(&b'[') {
        return;
    }
    if matches!(bytes.get(p + 1), Some(&b'[' | &b'=')) {
        return;
    }
    p += 1;
    while p < len && bytes[p].is_ascii_whitespace() {
        p += 1;
    }

    let literal_key: Option<(&str, usize)> = match bytes.get(p).copied() {
        Some(q @ (b'\'' | b'"')) => {
            p += 1;
            let key_start = p;
            let mut has_escape = false;
            let mut closed_end = None;
            while p < len {
                if bytes[p] == b'\\' {
                    has_escape = true;
                    p = (p + 2).min(len);
                    continue;
                }
                if bytes[p] == q {
                    closed_end = Some(p);
                    p += 1;
                    break;
                }
                p += 1;
            }
            match closed_end {
                Some(end) if !has_escape => Some((&src[key_start..end], p)),
                _ => None,
            }
        }
        Some(b'[') => match_long_bracket_open(bytes, p).and_then(|(eqs, body_start)| {
            let body_end = skip_long_bracket_body(bytes, body_start, eqs)?;
            Some((&src[body_start..body_end], body_end + eqs + 2))
        }),
        _ => None,
    };

    if let Some((key, mut after_str)) = literal_key {
        while after_str < len && bytes[after_str].is_ascii_whitespace() {
            after_str += 1;
        }
        if bytes.get(after_str) == Some(&b']') {
            apply_line_bracket_key(key, usage);
            return;
        }
    }

    // Dynamic or concatenated index (`line[k]`, `line["k".."ara"]`, etc.).
    usage.need_line_kara = true;
    usage.need_line_furi = true;
    usage.need_styleref = true;
}

#[allow(clippy::too_many_lines)]
fn analyze_lua_sources<'a>(sources: impl Iterator<Item = &'a str>) -> LuaAnalysis {
    let mut usage = LuaTableUsage {
        need_line: false,
        need_orgline: false,
        need_basesyl: false,
        need_char: false,
        need_styleref: false,
        need_line_kara: false,
        need_line_furi: false,
        syl_fields: 0,
    };
    let mut need_aegisub_scope = false;

    for src in sources {
        let bytes = src.as_bytes();
        let len = bytes.len();
        let mut i = 0usize;
        while i < len {
            match bytes[i] {
                b'\'' | b'"' => {
                    let q = bytes[i];
                    i += 1;
                    while i < len {
                        if bytes[i] == b'\\' {
                            i += 2;
                            continue;
                        }
                        if bytes[i] == q {
                            i += 1;
                            break;
                        }
                        i += 1;
                    }
                }
                b'-' if bytes.get(i + 1) == Some(&b'-') => {
                    i += 2;
                    if bytes.get(i) == Some(&b'[') {
                        let mut eqs = 0usize;
                        let mut p = i + 1;
                        while p < len && bytes[p] == b'=' {
                            eqs += 1;
                            p += 1;
                        }
                        if bytes.get(p) == Some(&b'[') {
                            i = p + 1;
                            while i < len {
                                if bytes[i] == b']' {
                                    let mut k = i + 1;
                                    let mut ceq = 0usize;
                                    while k < len && bytes[k] == b'=' && ceq < eqs {
                                        ceq += 1;
                                        k += 1;
                                    }
                                    if ceq == eqs && bytes.get(k) == Some(&b']') {
                                        i = k + 1;
                                        break;
                                    }
                                }
                                i += 1;
                            }
                            continue;
                        }
                    }
                    while i < len && bytes[i] != b'\n' {
                        i += 1;
                    }
                }
                b'[' if i + 1 < len && (bytes[i + 1] == b'[' || bytes[i + 1] == b'=') => {
                    let mut eqs = 0usize;
                    let mut p = i + 1;
                    while p < len && bytes[p] == b'=' {
                        eqs += 1;
                        p += 1;
                    }
                    if bytes.get(p) == Some(&b'[') {
                        i = p + 1;
                        while i < len {
                            if bytes[i] == b']' {
                                let mut k = i + 1;
                                let mut ceq = 0usize;
                                while k < len && bytes[k] == b'=' && ceq < eqs {
                                    ceq += 1;
                                    k += 1;
                                }
                                if ceq == eqs && bytes.get(k) == Some(&b']') {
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
                b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                    let start = i;
                    i += 1;
                    while i < len && is_lua_ident_byte(bytes[i]) {
                        i += 1;
                    }
                    match &src[start..i] {
                        "tenv" | "_ENV" | "rawget" | "pairs" | "next" | "set_temp" | "getfenv"
                        | "setfenv" => {
                            return LuaAnalysis::ALL;
                        }
                        "_G" if !is_safe_g_dot_stdlib(src, i) => {
                            return LuaAnalysis::ALL;
                        }
                        "aegisub" => need_aegisub_scope = true,
                        "line" => {
                            usage.need_line = true;
                            scan_line_bracket_access(src, bytes, i, &mut usage);
                        }
                        "orgline" => {
                            usage.need_orgline = true;
                            scan_line_bracket_access(src, bytes, i, &mut usage);
                        }
                        "basesyl" => usage.need_basesyl = true,
                        "char" => usage.need_char = true,
                        "styleref" | "styles" => usage.need_styleref = true,
                        "kara" => usage.need_line_kara = true,
                        "furi" => usage.need_line_furi = true,
                        "syl" => {
                            if bytes.get(i) == Some(&b'.') {
                                let fstart = i + 1;
                                let mut fend = fstart;
                                while fend < len && is_lua_ident_byte(bytes[fend]) {
                                    fend += 1;
                                }
                                usage.syl_fields |= syl_field_bit(&src[fstart..fend]);
                                i = fend;
                            } else {
                                usage.syl_fields = SYL_FIELD_ALL;
                            }
                        }
                        _ => {}
                    }
                }
                _ => i += 1,
            }
        }
    }

    LuaAnalysis {
        usage,
        need_aegisub_scope,
        need_materialize_all: false,
    }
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

    /// Runs Karaoke Templater with an explicit external cancellation token.
    ///
    /// Mutations are committed atomically to `script` only on completion; flipping `cancel` to
    /// `true` returns [`KaraError::Cancelled`] and leaves `script` untouched.
    ///
    /// # Errors
    /// Returns [`KaraError::Cancelled`] if cancelled, or any lint/Lua/sandbox error from [`Self::apply`].
    pub fn apply_with_cancel(
        &self,
        script: &mut ScriptFile,
        extents: &dyn TextExtents,
        cancel: Option<Arc<AtomicBool>>,
    ) -> Result<RunReport, KaraError> {
        self.apply_impl_with_cancel::<true>(script, extents, cancel)
    }

    pub(crate) fn apply_impl<const FAST: bool>(
        &self,
        script: &mut ScriptFile,
        extents: &dyn TextExtents,
    ) -> Result<RunReport, KaraError> {
        self.apply_impl_with_cancel::<FAST>(script, extents, None)
    }

    #[allow(clippy::too_many_lines)]
    pub(crate) fn apply_impl_with_cancel<const FAST: bool>(
        &self,
        script: &mut ScriptFile,
        extents: &dyn TextExtents,
        ext_cancel: Option<Arc<AtomicBool>>,
    ) -> Result<RunReport, KaraError> {
        let effective_cancel = ext_cancel.or_else(|| self.config.cancel.clone());
        if effective_cancel
            .as_ref()
            .is_some_and(|c| c.load(Ordering::Relaxed))
        {
            return Err(KaraError::Cancelled);
        }
        let lint_diagnostics = if self.config.abort_on_lint_errors {
            let diags = lint_script(script);
            let err_count = diags
                .iter()
                .filter(|d| d.severity == Severity::Error)
                .count();
            if err_count > 0 {
                return Err(KaraError::LintErrors(err_count, diags));
            }
            diags
        } else {
            Vec::new()
        };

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
        let mut tpl_once: Vec<usize> = Vec::new();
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
                    if may_mutate_loop_vars_code(&pt.text) {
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
                            if may_mutate_loop_vars_expr(raw) {
                                loop_vars_may_mutate = true;
                            }
                            if may_mutate_env_globals(raw) {
                                retime_redefined = true;
                            }
                        }
                    }
                    match pt.class {
                        TemplateClass::Once => tpl_once.push(i),
                        TemplateClass::PreLine => tpl_pre_line.push(i),
                        TemplateClass::Line => tpl_line.push(i),
                        TemplateClass::Syl | TemplateClass::Char | TemplateClass::Furi => {
                            tpl_syl_group.push(i);
                        }
                    }
                }
                TemplateKind::Mixin => {
                    for seg in &pt.compiled_segments {
                        if let TemplateSegment::Expr { raw, .. } = seg {
                            any_expr_segment = true;
                            if may_mutate_loop_vars_expr(raw) {
                                loop_vars_may_mutate = true;
                            }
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

        // When Lua runs, external cancellation is active, or a short timeout can abort mid-run,
        // work on a staged clone so any abort leaves `script` intact. Pure-Rust zero-cancel runs
        // with default timeouts mutate in place.
        let deadline = (self.config.timeout < Duration::from_secs(3600))
            .then(|| Instant::now() + self.config.timeout);
        let short_timeout = self.config.timeout < Duration::from_secs(5);
        let mut staged: Option<ScriptFile> =
            (needs_lua_vm || effective_cancel.is_some() || short_timeout).then(|| script.clone());
        let working: &mut ScriptFile = staged.as_mut().unwrap_or(script);
        // [AEGISUB] Apply reads commented sources, but only writes back lines
        // matched by a template. Unrelated timing tracks must stay hidden.
        let stripped_fx_lines = remove_fx(working, false);
        // W18-UI-16: Never synthesize or insert `<Style>-furigana` into `[V4+ Styles]`.
        // Pre-existing user `-furigana` styles still resolve in `karaskel`, and missing ones
        // already fall back cleanly to 0.5x base metrics without polluting Current script.

        // Case-insensitive style lookup (linear scan for small style tables avoids allocation;
        // zero-alloc ASCII case-insensitive map avoids per-line / per-text_extents String allocs).
        let styles_list: Vec<&AssStyle> = working.styles().collect();
        let fallback_style = AssStyle::default();
        let default_style_ref = styles_list.first().copied().unwrap_or(&fallback_style);
        let styles_map: Option<AsciiCiStyleMap<'_>> =
            (styles_list.len() > 16).then(|| AsciiCiStyleMap::from_styles(&styles_list));

        // 2. Preprocess karaoke lines via `karaskel`.
        let mut karaskel_out = KaraskelOutput::for_templater();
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

        let mut compiled_exprs: Vec<Option<Function>> = Vec::new();
        let mut compiled_codes: HashMap<usize, Function> = HashMap::new();
        let has_furi_tpl = parsed_templates
            .iter()
            .any(|pt| pt.is_furi || pt.class == TemplateClass::Furi);
        let compile_all_exprs = !FAST || retime_redefined || loop_vars_may_mutate;
        let mut expr_needs_compile = vec![compile_all_exprs; expr_sources.len()];
        if !compile_all_exprs {
            for pt in &parsed_templates {
                for seg in &pt.compiled_segments {
                    if let TemplateSegment::Expr { expr_index, .. } = seg {
                        expr_needs_compile[*expr_index] = true;
                    }
                }
            }
        }
        let mut need_aegisub_scope = !FAST;
        let lua_ctx: Option<(Lua, LuaEnvTables, SandboxState)> = if needs_lua_vm {
            let (lua, sb) = create_sandbox_with_cancel(&self.config, effective_cancel.clone())?;
            let analysis = if FAST {
                let code_iter = parsed_templates
                    .iter()
                    .filter(|pt| pt.kind == TemplateKind::Code)
                    .map(|pt| pt.text.as_str());
                let expr_iter = expr_sources
                    .iter()
                    .enumerate()
                    .filter(|(idx, _)| expr_needs_compile[*idx])
                    .map(|(_, (_, s))| s.as_str());
                analyze_lua_sources(code_iter.chain(expr_iter))
            } else {
                LuaAnalysis::ALL
            };
            need_aegisub_scope = analysis.need_aegisub_scope;
            let tables = install_tenv_helpers(
                &lua,
                &sb,
                &meta,
                &ctl_state,
                analysis.usage,
                has_furi_tpl,
                analysis.need_materialize_all,
                &styles_list,
                default_style_ref,
            )?;

            // 4. Pre-compile only Lua `!expr!` entries (skipping pure Rust FastRetime/FastLoopVar/FastExpr).
            compiled_exprs.reserve(expr_sources.len());
            let mut expr_vars_by_idx: Vec<Vec<InlineVar>> = Vec::with_capacity(expr_sources.len());
            let mut scratch_vars: Vec<InlineVar> = Vec::with_capacity(8);
            for (idx, (line_idx, expr)) in expr_sources.iter().enumerate() {
                if !expr_needs_compile[idx] {
                    compiled_exprs.push(None);
                    expr_vars_by_idx.push(Vec::new());
                    continue;
                }
                scratch_vars.clear();
                let normalized = normalize_expr_vars_and_collect(expr, &mut scratch_vars);
                let chunk_src = format!("return ({normalized})");
                let func = lua
                    .load(&chunk_src)
                    .set_mode(mlua::chunk::ChunkMode::Text)
                    .into_function()
                    .map_err(|e| KaraError::LuaError {
                        line_index: *line_idx,
                        message: format!("compile error in `!{expr}!`: {e}"),
                    })?;
                compiled_exprs.push(Some(func));
                expr_vars_by_idx.push(scratch_vars.clone());
            }
            for pt in &mut parsed_templates {
                for seg in &pt.compiled_segments {
                    let expr_idx = match seg {
                        TemplateSegment::Expr { expr_index, .. }
                        | TemplateSegment::FastExpr { expr_index, .. }
                        | TemplateSegment::FastLoopVar { expr_index, .. }
                        | TemplateSegment::FastRetime { expr_index, .. } => *expr_index,
                        TemplateSegment::Literal(_)
                        | TemplateSegment::Var(_)
                        | TemplateSegment::UnknownVar(_) => continue,
                    };
                    if let Some(vars) = expr_vars_by_idx.get(expr_idx) {
                        for &v in vars {
                            if !pt.used_vars.contains(&v) {
                                pt.used_vars.push(v);
                            }
                        }
                    }
                }
            }

            // Pre-compile `code` lines once.
            for pt in &parsed_templates {
                if pt.kind == TemplateKind::Code {
                    let func = lua
                        .load(&pt.text)
                        .set_mode(mlua::chunk::ChunkMode::Text)
                        .into_function()
                        .map_err(|e| KaraError::LuaError {
                            line_index: pt.line_index,
                            message: format!("compile error in code line: {e}"),
                        })?;
                    compiled_codes.insert(pt.line_index, func);
                }
            }

            Some((lua, tables, sb))
        } else {
            None
        };

        // 5-6. Execute `code once` and template line loop (wrapping in `lua.scope` only when
        // `aegisub.text_extents` / dynamic Lua access may run so minimal code scripts skip scope overhead).
        let ext_cancel_ref = effective_cancel.as_deref();
        let (generated, source_edits, processed_karaoke_lines, logs) =
            if let Some((ref lua, ref tables, ref sb)) = lua_ctx {
                let cancel_tok = CancelToken {
                    lua: &sb.cancelled,
                    ext: ext_cancel_ref,
                    deadline,
                };
                let run_once_and_lines =
                    || -> Result<(Vec<AssEvent>, SourceEdits, usize), KaraError> {
                        for &idx in &code_once {
                            let pt = &parsed_templates[idx];
                            if fxgroup_enabled(Some(&tables.fxgroup), pt.fxgroup.as_deref())
                                && let Some(f) = compiled_codes.get(&pt.line_index)
                            {
                                call_code_fn(f, pt.line_index, cancel_tok)?;
                            }
                        }
                        run_line_loop::<FAST>(
                            working,
                            extents,
                            &karaskel_out,
                            &meta,
                            &styles_list,
                            default_style_ref,
                            styles_map.as_ref(),
                            &parsed_templates,
                            &code_line,
                            &code_syl,
                            &code_char,
                            &code_furi,
                            &tpl_once,
                            &tpl_pre_line,
                            &tpl_line,
                            &tpl_syl_group,
                            &all_mixins,
                            Some(lua),
                            Some(tables),
                            cancel_tok,
                            &compiled_exprs,
                            &expr_sources,
                            &compiled_codes,
                            &ctl_state,
                            retime_redefined,
                            loop_vars_may_mutate,
                            need_lua_tables,
                        )
                    };

                let (gen_events, src_idx, proc_lines) = if need_aegisub_scope {
                    let scoped_res = lua
                        .scope(|scope| {
                            let text_ext_fn = scope.create_function(
                                |_, (style_arg, text): (Value, String)| {
                                    let resolved = match style_arg {
                                        Value::String(s) => {
                                            let name = s.to_str().map_err(mlua::Error::external)?;
                                            let st = if let Some(ref map) = styles_map {
                                                map.get(&name).unwrap_or(default_style_ref)
                                            } else {
                                                styles_list
                                                    .iter()
                                                    .rev()
                                                    .copied()
                                                    .find(|st| {
                                                        st.name().eq_ignore_ascii_case(&name)
                                                    })
                                                    .unwrap_or(default_style_ref)
                                            };
                                            let m = extents.extents(st, &text);
                                            return Ok((m.width, m.height, m.descent, m.ext_lead));
                                        }
                                        Value::Table(tbl) => {
                                            let mut tmp = if let Ok(name) =
                                                tbl.raw_get::<String>("name")
                                            {
                                                styles_list
                                                    .iter()
                                                    .rev()
                                                    .copied()
                                                    .find(|s| s.name().eq_ignore_ascii_case(&name))
                                                    .cloned()
                                                    .unwrap_or_else(|| default_style_ref.clone())
                                            } else {
                                                default_style_ref.clone()
                                            };
                                            if let Ok(fn_name) = tbl.raw_get::<String>("fontname") {
                                                tmp.set_fontname(fn_name);
                                            }
                                            if let Ok(fs) = tbl.raw_get::<f64>("fontsize") {
                                                tmp.set_fontsize(fs);
                                            }
                                            if let Ok(v) = tbl.get::<Value>("bold") {
                                                let raw = tbl.get::<Value>("__bold_weight").ok();
                                                tmp.set_bold(lua_style_bold(&v, raw.as_ref()));
                                            }
                                            if let Ok(v) = tbl.raw_get::<Value>("italic") {
                                                tmp.set_italic(lua_style_flag(&v));
                                            }
                                            if let Ok(v) = tbl.raw_get::<Value>("underline") {
                                                tmp.set_underline(lua_style_flag(&v));
                                            }
                                            if let Ok(v) = tbl.raw_get::<Value>("strikeout") {
                                                tmp.set_strike_out(lua_style_flag(&v));
                                            }
                                            if let Ok(sx) = tbl.raw_get::<f64>("scale_x") {
                                                tmp.set_scale_x(sx);
                                            }
                                            if let Ok(sy) = tbl.raw_get::<f64>("scale_y") {
                                                tmp.set_scale_y(sy);
                                            }
                                            if let Ok(sp) = tbl.raw_get::<f64>("spacing") {
                                                tmp.set_spacing(sp);
                                            }
                                            tmp
                                        }
                                        _ => default_style_ref.clone(),
                                    };
                                    let m = extents.extents(&resolved, &text);
                                    Ok((m.width, m.height, m.descent, m.ext_lead))
                                },
                            )?;
                            sb.attach_text_extents(text_ext_fn)?;
                            let res = run_once_and_lines();
                            sb.detach_text_extents();
                            Ok(res)
                        })
                        .map_err(|e| {
                            if cancel_tok.is_cancelled() {
                                KaraError::Cancelled
                            } else {
                                KaraError::SandboxInit(e.to_string())
                            }
                        })?;
                    scoped_res?
                } else {
                    run_once_and_lines()?
                };
                let collected_logs = sb.logs.borrow().clone();
                (gen_events, src_idx, proc_lines, collected_logs)
            } else {
                let no_cancel = Cell::new(false);
                let cancel_tok = CancelToken {
                    lua: &no_cancel,
                    ext: ext_cancel_ref,
                    deadline,
                };
                let (gen_events, src_idx, proc_lines) = run_line_loop::<FAST>(
                    working,
                    extents,
                    &karaskel_out,
                    &meta,
                    &styles_list,
                    default_style_ref,
                    styles_map.as_ref(),
                    &parsed_templates,
                    &code_line,
                    &code_syl,
                    &code_char,
                    &code_furi,
                    &tpl_once,
                    &tpl_pre_line,
                    &tpl_line,
                    &tpl_syl_group,
                    &all_mixins,
                    None,
                    None,
                    cancel_tok,
                    &compiled_exprs,
                    &expr_sources,
                    &compiled_codes,
                    &ctl_state,
                    retime_redefined,
                    loop_vars_may_mutate,
                    need_lua_tables,
                )?;
                (gen_events, src_idx, proc_lines, Vec::new())
            };

        // 7. Apply source edits & append generated `"fx"` lines, then commit.
        let generated_fx_lines = generated.len();
        if let Some(ev_sec) = working.events_section_mut() {
            for (idx, kind) in source_edits {
                if let Some(ev_mut) = ev_sec.get_event_mut(idx) {
                    ev_mut.set_kind(kind);
                    if kind == EventKind::Comment {
                        ev_mut.set_effect_str("karaoke");
                    }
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
            logs,
        })
    }
}

// Furigana style auto-synthesis removed per W18-UI-16.

#[inline]
const fn ass_bold_is_on(weight: i32) -> bool {
    weight < 0 || weight == 1 || weight >= 700
}

#[inline]
fn lua_style_bold(val: &Value, raw_weight: Option<&Value>) -> i32 {
    match *val {
        Value::Boolean(b) => {
            if let Some(rw) = raw_weight {
                let raw = match *rw {
                    Value::Integer(i) => i32::try_from(i).ok(),
                    Value::Number(f) if f.is_finite() =>
                    {
                        #[allow(clippy::cast_possible_truncation)]
                        Some(f.round().clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32)
                    }
                    _ => None,
                };
                if let Some(w) = raw
                    && b == ass_bold_is_on(w)
                {
                    return w;
                }
            }
            if b { -1 } else { 0 }
        }
        Value::Integer(n) => {
            #[allow(clippy::cast_possible_truncation)]
            {
                n.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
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

#[inline]
fn lua_style_flag(val: &Value) -> i32 {
    let on = match *val {
        Value::Boolean(b) => b,
        Value::Integer(n) => n != 0,
        Value::Number(n) => n != 0.0,
        _ => false,
    };
    if on { -1 } else { 0 }
}

#[inline]
fn call_code_fn(
    f: &Function,
    line_index: usize,
    cancelled: CancelToken<'_>,
) -> Result<(), KaraError> {
    if cancelled.is_cancelled() {
        return Err(KaraError::Cancelled);
    }
    f.call::<()>(()).map_err(|e| {
        if cancelled.is_cancelled() {
            KaraError::Cancelled
        } else {
            KaraError::LuaError {
                line_index,
                message: e.to_string(),
            }
        }
    })
}

struct AsciiCiStyleMap<'a> {
    slots: Box<[Option<(&'a str, &'a AssStyle)>]>,
    mask: usize,
}

impl<'a> AsciiCiStyleMap<'a> {
    #[inline]
    fn hash_ci(s: &str) -> usize {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in s.bytes() {
            h ^= u64::from(b.to_ascii_lowercase());
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        #[allow(clippy::cast_possible_truncation)]
        {
            (h ^ (h >> 32)) as usize
        }
    }

    fn from_styles(styles: &[&'a AssStyle]) -> Self {
        let cap = (styles.len().saturating_mul(2)).max(4).next_power_of_two();
        let mask = cap - 1;
        let mut slots: Box<[Option<(&'a str, &'a AssStyle)>]> = vec![None; cap].into_boxed_slice();
        for &st in styles {
            let name = st.name();
            let mut idx = Self::hash_ci(name) & mask;
            loop {
                match slots[idx] {
                    Some((k, _)) if k.eq_ignore_ascii_case(name) => {
                        slots[idx] = Some((name, st));
                        break;
                    }
                    None => {
                        slots[idx] = Some((name, st));
                        break;
                    }
                    Some(_) => idx = (idx + 1) & mask,
                }
            }
        }
        Self { slots, mask }
    }

    #[inline]
    fn get(&self, name: &str) -> Option<&'a AssStyle> {
        let mut idx = Self::hash_ci(name) & self.mask;
        while let Some((k, st)) = self.slots[idx] {
            if k.eq_ignore_ascii_case(name) {
                return Some(st);
            }
            idx = (idx + 1) & self.mask;
        }
        None
    }
}

#[inline]
fn cached_char_extent(
    cache: &mut HashMap<char, karaskel::TextMetric>,
    extents: &dyn TextExtents,
    style: &AssStyle,
    ch: char,
    ch_str: &str,
) -> karaskel::TextMetric {
    if let Some(&metric) = cache.get(&ch) {
        return metric;
    }
    let metric = extents.extents(style, ch_str);
    cache.insert(ch, metric);
    metric
}

type SourceEdits = Vec<(usize, EventKind)>;

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn run_line_loop<const FAST: bool>(
    working: &ScriptFile,
    extents: &dyn TextExtents,
    karaskel_out: &KaraskelOutput,
    meta: &ScriptMeta,
    styles_list: &[&AssStyle],
    default_style_ref: &AssStyle,
    styles_map: Option<&AsciiCiStyleMap<'_>>,
    parsed_templates: &[ParsedTemplate],
    code_line: &[usize],
    code_syl: &[usize],
    code_char: &[usize],
    code_furi: &[usize],
    tpl_once: &[usize],
    tpl_pre_line: &[usize],
    tpl_line: &[usize],
    tpl_syl_group: &[usize],
    all_mixins: &[usize],
    lua_ref: Option<&Lua>,
    tables_ref: Option<&LuaEnvTables>,
    cancelled: CancelToken<'_>,
    compiled_exprs: &[Option<Function>],
    expr_sources: &[(usize, String)],
    compiled_codes: &HashMap<usize, Function>,
    ctl_state: &Rc<RefCell<LineControl>>,
    retime_redefined: bool,
    loop_vars_may_mutate: bool,
    need_lua_tables: bool,
) -> Result<(Vec<AssEvent>, SourceEdits, usize), KaraError> {
    let fxgroup_ref = tables_ref.map(|t| &t.fxgroup);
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
    let mut source_edits = SourceEdits::new();
    let mut out_buf = String::with_capacity(256);
    let mut unit_vars_buf: Vec<InlineVar> = Vec::with_capacity(16);
    let mut last_globals = (usize::MAX, usize::MAX, usize::MAX, usize::MAX);
    let ln = karaskel_out.lines.len();
    let mut mixins_buf: Vec<&ParsedTemplate> = Vec::new();
    let mut line_syl_tpls: Vec<usize> = Vec::with_capacity(tpl_syl_group.len());
    let mut style_char_cache: HashMap<String, HashMap<char, karaskel::TextMetric>> = HashMap::new();

    // Execute `template once` rules ONCE per script (outside the dialogue line loop).
    for &t_idx in tpl_once {
        let pt = &parsed_templates[t_idx];
        cancelled.check(pt.line_index)?;
        if !fxgroup_enabled(fxgroup_ref, pt.fxgroup.as_deref()) {
            continue;
        }
        let Some(orig_ev) = working
            .events_section()
            .and_then(|s| s.get_event(pt.line_index))
        else {
            continue;
        };
        let line_style = if let Some(map) = styles_map {
            map.get(orig_ev.style()).unwrap_or(default_style_ref)
        } else {
            styles_list
                .iter()
                .rev()
                .copied()
                .find(|s| s.name().eq_ignore_ascii_case(orig_ev.style()))
                .unwrap_or(default_style_ref)
        };
        let pos = compute_line_pos(
            meta.res_x,
            meta.res_y,
            line_style.alignment(),
            f64::from(line_style.margin_l()),
            f64::from(line_style.margin_r()),
            f64::from(line_style.margin_v()),
            f64::from(line_style.margin_v()),
            0.0,
            0.0,
        );
        let once_line =
            PreprocessedLine::synthetic_blank(pt.line_index, pt.start_ms, pt.end_ms, pos);
        if let Some(lua) = lua_ref
            && let Some(tables) = tables_ref
            && need_lua_tables
        {
            set_line_globals(lua, tables, &once_line, orig_ev, line_style, karaskel_out);
            ctl_state.borrow_mut().line_tbl_dirty_from_ctl = false;
        }
        mixins_buf.clear();
        for &m_idx in all_mixins {
            let m = &parsed_templates[m_idx];
            if style_matches(m, orig_ev.style()) {
                mixins_buf.push(m);
            }
        }
        run_template_unit::<FAST>(
            lua_ref,
            tables_ref,
            cancelled,
            pt,
            &mixins_buf,
            compiled_exprs,
            expr_sources,
            &mut unit_vars_buf,
            ctl_state,
            retime_redefined,
            loop_vars_may_mutate,
            need_lua_tables,
            &once_line,
            orig_ev,
            line_style,
            1,
            ln.max(1),
            None,
            None,
            None,
            0,
            0,
            0,
            0,
            None,
            meta,
            karaskel_out,
            &mut last_globals,
            &mut out_buf,
            &mut generated,
        )?;
    }

    for (li_zero, line) in karaskel_out.lines.iter().enumerate() {
        if li_zero.trailing_zeros() >= 7 {
            cancelled.check(line.line_index)?;
        } else {
            cancelled.check_lightweight()?;
        }
        let li = li_zero + 1;
        let Some(orig_ev) = working
            .events_section()
            .and_then(|s| s.get_event(line.line_index))
        else {
            continue;
        };
        let eff_trim = orig_ev.effect().trim();
        let is_kara_line = (eff_trim.is_empty() && orig_ev.kind() == EventKind::Dialogue)
            || eff_trim.eq_ignore_ascii_case("karaoke");
        if !is_kara_line {
            continue;
        }

        let line_style = if let Some(map) = styles_map {
            map.get(orig_ev.style()).unwrap_or(default_style_ref)
        } else {
            styles_list
                .iter()
                .rev()
                .copied()
                .find(|s| s.name().eq_ignore_ascii_case(orig_ev.style()))
                .unwrap_or(default_style_ref)
        };
        if !style_char_cache.contains_key(line_style.name()) {
            style_char_cache.insert(line_style.name().to_owned(), HashMap::with_capacity(64));
        }
        let mut char_metrics = style_char_cache.get_mut(line_style.name());

        let mut matched_any = false;
        let mut matched_non_nobase = false;
        if let Some(lua) = lua_ref
            && let Some(tables) = tables_ref
            && need_lua_tables
        {
            set_line_globals(lua, tables, line, orig_ev, line_style, karaskel_out);
            ctl_state.borrow_mut().line_tbl_dirty_from_ctl = false;
        }

        // Run matching `code line` blocks.
        for &cidx in code_line {
            let pt = &parsed_templates[cidx];
            if style_matches(pt, orig_ev.style())
                && fxgroup_enabled(fxgroup_ref, pt.fxgroup.as_deref())
                && line_matches_fx(pt.fx.as_deref(), line, karaskel_out)
                && let Some(f) = compiled_codes.get(&pt.line_index)
            {
                call_code_fn(f, pt.line_index, cancelled)?;
                last_globals = (usize::MAX, usize::MAX, usize::MAX, usize::MAX);
            }
        }

        // Collect mixins for this style.
        mixins_buf.clear();
        for &m_idx in all_mixins {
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
            if !line_matches_fx(pt.fx.as_deref(), line, karaskel_out) {
                continue;
            }
            if pt.is_char {
                let line_text = karaskel_out.line_text(line);
                let cn = line_text.chars().count();
                let mut char_cursor_x = 0.0;
                for (cidx, ch) in line_text.chars().enumerate() {
                    let mut ch_buf = [0u8; 4];
                    let ch_str = ch.encode_utf8(&mut ch_buf);
                    let cm = if let Some(ref mut cm_cache) = char_metrics {
                        cached_char_extent(cm_cache, extents, line_style, ch, ch_str)
                    } else {
                        extents.extents(line_style, ch_str)
                    };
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
                    if let Some(lua) = lua_ref
                        && let Some(tables) = tables_ref
                        && need_lua_tables
                    {
                        set_char_globals(
                            lua,
                            tables,
                            line,
                            &char_syl,
                            cidx + 1,
                            cn,
                            ch_str,
                            None,
                            "",
                            karaskel_out,
                        );
                    }
                    matched_any = true;
                    if !pt.nobase {
                        matched_non_nobase = true;
                    }
                    run_template_unit::<FAST>(
                        lua_ref,
                        tables_ref,
                        cancelled,
                        pt,
                        &mixins_buf,
                        compiled_exprs,
                        expr_sources,
                        &mut unit_vars_buf,
                        ctl_state,
                        retime_redefined,
                        loop_vars_may_mutate,
                        need_lua_tables,
                        line,
                        orig_ev,
                        line_style,
                        li,
                        ln,
                        None,
                        Some(&char_syl),
                        None,
                        cidx + 1,
                        cn,
                        0,
                        0,
                        Some(ch_str),
                        meta,
                        karaskel_out,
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
                    cancelled,
                    pt,
                    &mixins_buf,
                    compiled_exprs,
                    expr_sources,
                    &mut unit_vars_buf,
                    ctl_state,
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
                    None,
                    0,
                    0,
                    0,
                    0,
                    None,
                    meta,
                    karaskel_out,
                    &mut last_globals,
                    &mut out_buf,
                    &mut generated,
                )?;
            }
        }

        // 6b. Run `code syl` once per syllable, then all matching `template syl`/`char`/`furi`
        // rules for that syllable so `fxgroup` toggles set inside `code syl` take effect.
        line_syl_tpls.clear();
        for &idx in tpl_syl_group {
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
                if let Some(lua) = lua_ref
                    && let Some(tables) = tables_ref
                    && need_lua_tables
                {
                    set_syl_globals(lua, tables, line, syl, syl_text, syl_fx, karaskel_out);
                }

                // Execute matching `code syl` blocks once per syllable.
                for &cidx in code_syl {
                    let cp = &parsed_templates[cidx];
                    if style_matches(cp, orig_ev.style())
                        && fxgroup_enabled(fxgroup_ref, cp.fxgroup.as_deref())
                        && cp.fx.as_deref().is_none_or(|req| syl_fx == req)
                        && let Some(f) = compiled_codes.get(&cp.line_index)
                    {
                        call_code_fn(f, cp.line_index, cancelled)?;
                        last_globals = (usize::MAX, usize::MAX, usize::MAX, usize::MAX);
                    }
                }

                // Execute matching `code char` blocks per character.
                let has_code_char = code_char
                    .iter()
                    .any(|&idx| style_matches(&parsed_templates[idx], orig_ev.style()));
                let has_tpl_char = line_syl_tpls.iter().any(|&idx| {
                    let pt = &parsed_templates[idx];
                    pt.is_char && pt.fx.as_deref().is_none_or(|req| syl_fx == req)
                });
                let interleave_char = has_code_char && has_tpl_char;

                if has_code_char {
                    let cn = syl_text.chars().count();
                    let prespace = karaskel_out.syllable_prespace(syl);
                    let prespace_w = if prespace.is_empty() {
                        0.0
                    } else if prespace == " "
                        && let Some(ref mut cm_cache) = char_metrics
                    {
                        cached_char_extent(cm_cache, extents, line_style, ' ', " ").width
                    } else {
                        extents.extents(line_style, prespace).width
                    };
                    let mut char_cursor_x = syl.left - prespace_w;
                    let mut char_syl = syl.clone();
                    for (cidx, ch) in syl_text.chars().enumerate() {
                        let mut ch_buf = [0u8; 4];
                        let ch_str = ch.encode_utf8(&mut ch_buf);
                        let cm = if let Some(ref mut cm_cache) = char_metrics {
                            cached_char_extent(cm_cache, extents, line_style, ch, ch_str)
                        } else {
                            extents.extents(line_style, ch_str)
                        };
                        char_syl.width = cm.width;
                        char_syl.height = cm.height;
                        char_syl.left = char_cursor_x;
                        char_syl.center = char_cursor_x + cm.width * 0.5;
                        char_syl.right = char_cursor_x + cm.width;
                        char_cursor_x += cm.width;
                        if let Some(lua) = lua_ref
                            && let Some(tables) = tables_ref
                            && need_lua_tables
                        {
                            set_char_globals(
                                lua,
                                tables,
                                line,
                                &char_syl,
                                cidx + 1,
                                cn,
                                ch_str,
                                Some(syl),
                                syl_fx,
                                karaskel_out,
                            );
                        }
                        if let Some(lua) = lua_ref {
                            set_loop_globals::<FAST>(lua, &mut last_globals, 1, 1, cidx + 1, cn);
                        }
                        for &cc_idx in code_char {
                            let cp = &parsed_templates[cc_idx];
                            if style_matches(cp, orig_ev.style())
                                && fxgroup_enabled(fxgroup_ref, cp.fxgroup.as_deref())
                                && cp.fx.as_deref().is_none_or(|req| syl_fx == req)
                                && !(cp.noblank && ch_str.trim().is_empty())
                                && let Some(f) = compiled_codes.get(&cp.line_index)
                            {
                                call_code_fn(f, cp.line_index, cancelled)?;
                                last_globals = (usize::MAX, usize::MAX, usize::MAX, usize::MAX);
                            }
                        }
                        if interleave_char {
                            for &t_idx in &line_syl_tpls {
                                let pt = &parsed_templates[t_idx];
                                if !pt.is_char
                                    || !fxgroup_enabled(fxgroup_ref, pt.fxgroup.as_deref())
                                    || (pt.noblank
                                        && (syl.duration <= 0 || syl_text.trim().is_empty()))
                                    || pt.fx.as_deref().is_some_and(|req| syl_fx != req)
                                    || (pt.noblank && ch_str.trim().is_empty())
                                {
                                    continue;
                                }
                                matched_any = true;
                                if !pt.nobase {
                                    matched_non_nobase = true;
                                }
                                run_template_unit::<FAST>(
                                    lua_ref,
                                    tables_ref,
                                    cancelled,
                                    pt,
                                    &mixins_buf,
                                    compiled_exprs,
                                    expr_sources,
                                    &mut unit_vars_buf,
                                    ctl_state,
                                    retime_redefined,
                                    loop_vars_may_mutate,
                                    need_lua_tables,
                                    line,
                                    orig_ev,
                                    line_style,
                                    li,
                                    ln,
                                    Some(syl),
                                    Some(&char_syl),
                                    None,
                                    cidx + 1,
                                    cn,
                                    0,
                                    0,
                                    Some(ch_str),
                                    meta,
                                    karaskel_out,
                                    &mut last_globals,
                                    &mut out_buf,
                                    &mut generated,
                                )?;
                            }
                        }
                    }
                    if let Some(lua) = lua_ref
                        && let Some(tables) = tables_ref
                        && need_lua_tables
                    {
                        set_syl_globals(lua, tables, line, syl, syl_text, syl_fx, karaskel_out);
                    }
                }

                // Execute matching `code furi` blocks per furigana entry (interleaving `template furi`
                // per furigana entry when matching `template furi` rules exist, with fallback when none exist).
                let has_code_furi = code_furi
                    .iter()
                    .any(|&idx| style_matches(&parsed_templates[idx], orig_ev.style()));
                let has_tpl_furi = line_syl_tpls.iter().any(|&idx| {
                    let pt = &parsed_templates[idx];
                    pt.is_furi && pt.fx.as_deref().is_none_or(|req| syl_fx == req)
                });
                let interleave_furi = has_code_furi && has_tpl_furi;
                if has_code_furi {
                    let furis = karaskel_out.syllable_furigana(syl);
                    let fn_count = furis.len();
                    for (fidx, furi) in furis.iter().enumerate() {
                        let ft = karaskel_out.furigana_text(furi);
                        if let Some(tables) = tables_ref
                            && need_lua_tables
                        {
                            set_furi_globals(tables, line, syl.i, fidx + 1, fn_count, furi, ft);
                        }
                        for &cf_idx in code_furi {
                            let cp = &parsed_templates[cf_idx];
                            if style_matches(cp, orig_ev.style())
                                && fxgroup_enabled(fxgroup_ref, cp.fxgroup.as_deref())
                                && cp.fx.as_deref().is_none_or(|req| syl_fx == req)
                                && let Some(f) = compiled_codes.get(&cp.line_index)
                            {
                                call_code_fn(f, cp.line_index, cancelled)?;
                                last_globals = (usize::MAX, usize::MAX, usize::MAX, usize::MAX);
                            }
                        }
                        if interleave_furi {
                            for &t_idx in &line_syl_tpls {
                                let pt = &parsed_templates[t_idx];
                                if !pt.is_furi
                                    || !fxgroup_enabled(fxgroup_ref, pt.fxgroup.as_deref())
                                    || pt.fx.as_deref().is_some_and(|req| syl_fx != req)
                                    || (pt.noblank && ft.trim().is_empty())
                                {
                                    continue;
                                }
                                matched_any = true;
                                if !pt.nobase {
                                    matched_non_nobase = true;
                                }
                                run_template_unit::<FAST>(
                                    lua_ref,
                                    tables_ref,
                                    cancelled,
                                    pt,
                                    &mixins_buf,
                                    compiled_exprs,
                                    expr_sources,
                                    &mut unit_vars_buf,
                                    ctl_state,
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
                                    Some(furi),
                                    0,
                                    0,
                                    fidx + 1,
                                    fn_count,
                                    Some(ft),
                                    meta,
                                    karaskel_out,
                                    &mut last_globals,
                                    &mut out_buf,
                                    &mut generated,
                                )?;
                            }
                        }
                    }
                    if let Some(lua) = lua_ref
                        && let Some(tables) = tables_ref
                        && need_lua_tables
                    {
                        reset_syl_isfuri(tables);
                        set_syl_globals(lua, tables, line, syl, syl_text, syl_fx, karaskel_out);
                    }
                }

                // Execute matching `template syl` / `char` / `furi` rules for this syllable.
                for &t_idx in &line_syl_tpls {
                    let pt = &parsed_templates[t_idx];
                    if (interleave_char && pt.is_char) || (interleave_furi && pt.is_furi) {
                        continue;
                    }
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
                        let prespace = karaskel_out.syllable_prespace(syl);
                        let prespace_w = if prespace.is_empty() {
                            0.0
                        } else if prespace == " "
                            && let Some(ref mut cm_cache) = char_metrics
                        {
                            cached_char_extent(cm_cache, extents, line_style, ' ', " ").width
                        } else {
                            extents.extents(line_style, prespace).width
                        };
                        let mut char_cursor_x = syl.left - prespace_w;
                        let mut char_syl = syl.clone();
                        for (cidx, ch) in syl_text.chars().enumerate() {
                            let mut ch_buf = [0u8; 4];
                            let ch_str = ch.encode_utf8(&mut ch_buf);
                            let cm = if let Some(ref mut cm_cache) = char_metrics {
                                cached_char_extent(cm_cache, extents, line_style, ch, ch_str)
                            } else {
                                extents.extents(line_style, ch_str)
                            };
                            char_syl.width = cm.width;
                            char_syl.height = cm.height;
                            char_syl.left = char_cursor_x;
                            char_syl.center = char_cursor_x + cm.width * 0.5;
                            char_syl.right = char_cursor_x + cm.width;
                            char_cursor_x += cm.width;
                            if pt.noblank && ch_str.trim().is_empty() {
                                continue;
                            }
                            if let Some(lua) = lua_ref
                                && let Some(tables) = tables_ref
                                && need_lua_tables
                            {
                                set_char_globals(
                                    lua,
                                    tables,
                                    line,
                                    &char_syl,
                                    cidx + 1,
                                    cn,
                                    ch_str,
                                    Some(syl),
                                    syl_fx,
                                    karaskel_out,
                                );
                            }
                            matched_any = true;
                            if !pt.nobase {
                                matched_non_nobase = true;
                            }
                            run_template_unit::<FAST>(
                                lua_ref,
                                tables_ref,
                                cancelled,
                                pt,
                                &mixins_buf,
                                compiled_exprs,
                                expr_sources,
                                &mut unit_vars_buf,
                                ctl_state,
                                retime_redefined,
                                loop_vars_may_mutate,
                                need_lua_tables,
                                line,
                                orig_ev,
                                line_style,
                                li,
                                ln,
                                Some(syl),
                                Some(&char_syl),
                                None,
                                cidx + 1,
                                cn,
                                0,
                                0,
                                Some(ch_str),
                                meta,
                                karaskel_out,
                                &mut last_globals,
                                &mut out_buf,
                                &mut generated,
                            )?;
                        }
                        if let Some(lua) = lua_ref
                            && let Some(tables) = tables_ref
                            && need_lua_tables
                        {
                            set_syl_globals(lua, tables, line, syl, syl_text, syl_fx, karaskel_out);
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
                                set_furi_globals(tables, line, syl.i, fidx + 1, fn_count, furi, ft);
                            }
                            matched_any = true;
                            if !pt.nobase {
                                matched_non_nobase = true;
                            }
                            run_template_unit::<FAST>(
                                lua_ref,
                                tables_ref,
                                cancelled,
                                pt,
                                &mixins_buf,
                                compiled_exprs,
                                expr_sources,
                                &mut unit_vars_buf,
                                ctl_state,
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
                                Some(furi),
                                0,
                                0,
                                fidx + 1,
                                fn_count,
                                Some(ft),
                                meta,
                                karaskel_out,
                                &mut last_globals,
                                &mut out_buf,
                                &mut generated,
                            )?;
                        }
                        if let Some(lua) = lua_ref
                            && let Some(tables) = tables_ref
                            && need_lua_tables
                        {
                            reset_syl_isfuri(tables);
                            set_syl_globals(lua, tables, line, syl, syl_text, syl_fx, karaskel_out);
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
                                cancelled,
                                pt,
                                &mixins_buf,
                                compiled_exprs,
                                expr_sources,
                                &mut unit_vars_buf,
                                ctl_state,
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
                                None,
                                0,
                                0,
                                0,
                                0,
                                None,
                                meta,
                                karaskel_out,
                                &mut last_globals,
                                &mut out_buf,
                                &mut generated,
                            )?;
                        } else {
                            let mut hl_syl = syl.clone();
                            for hl in hls {
                                hl_syl.start_time = hl.start_time;
                                hl_syl.end_time = hl.end_time;
                                hl_syl.duration = hl.duration;
                                hl_syl.mid_time = hl.start_time.saturating_add(hl.duration / 2);
                                hl_syl.kdur = hl.duration / 10;
                                if let Some(lua) = lua_ref
                                    && let Some(tables) = tables_ref
                                    && need_lua_tables
                                {
                                    set_syl_globals(
                                        lua,
                                        tables,
                                        line,
                                        &hl_syl,
                                        syl_text,
                                        syl_fx,
                                        karaskel_out,
                                    );
                                }
                                matched_any = true;
                                if !pt.nobase {
                                    matched_non_nobase = true;
                                }
                                run_template_unit::<FAST>(
                                    lua_ref,
                                    tables_ref,
                                    cancelled,
                                    pt,
                                    &mixins_buf,
                                    compiled_exprs,
                                    expr_sources,
                                    &mut unit_vars_buf,
                                    ctl_state,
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
                                    None,
                                    0,
                                    0,
                                    0,
                                    0,
                                    None,
                                    meta,
                                    karaskel_out,
                                    &mut last_globals,
                                    &mut out_buf,
                                    &mut generated,
                                )?;
                            }
                            if let Some(lua) = lua_ref
                                && let Some(tables) = tables_ref
                                && need_lua_tables
                            {
                                set_syl_globals(
                                    lua,
                                    tables,
                                    line,
                                    syl,
                                    syl_text,
                                    syl_fx,
                                    karaskel_out,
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
                            cancelled,
                            pt,
                            &mixins_buf,
                            compiled_exprs,
                            expr_sources,
                            &mut unit_vars_buf,
                            ctl_state,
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
                            None,
                            0,
                            0,
                            0,
                            0,
                            None,
                            meta,
                            karaskel_out,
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
                if orig_ev.kind() != EventKind::Comment || orig_ev.effect() != "karaoke" {
                    source_edits.push((line.line_index, EventKind::Comment));
                }
            } else if orig_ev.kind() == EventKind::Comment {
                // A matching nobase-only template explicitly keeps its source visible.
                source_edits.push((line.line_index, EventKind::Dialogue));
            }
        }
    }

    Ok((generated, source_edits, processed_karaoke_lines))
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

#[inline]
fn mixin_applies(
    m: &ParsedTemplate,
    pt: &ParsedTemplate,
    fxgroup_tbl: Option<&Table>,
    line: &PreprocessedLine,
    unit_syl: Option<&KaraskelSyllable>,
    karaskel_out: &KaraskelOutput,
) -> bool {
    if !fxgroup_enabled(fxgroup_tbl, m.fxgroup.as_deref()) {
        return false;
    }
    if let Some(ref req_fx) = m.fx {
        let fx_ok = match unit_syl {
            Some(s) => karaskel_out.syllable_fx(s) == req_fx,
            None => line_matches_fx(Some(req_fx), line, karaskel_out),
        };
        if !fx_ok {
            return false;
        }
    }
    (m.is_line_mode && (pt.class == TemplateClass::Line || pt.class == TemplateClass::PreLine))
        || (m.is_syl_mode && (pt.class == TemplateClass::Syl || pt.class == TemplateClass::Char))
        || (m.is_furi && pt.is_furi)
        || (!m.is_line_mode && !m.is_syl_mode && !m.is_furi)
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
    parent_syl: Option<&KaraskelSyllable>,
    char_syl: Option<&KaraskelSyllable>,
    furi: Option<&FuriganaEntry>,
    j: usize,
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
                    parent_syl,
                    char_syl,
                    furi,
                    ctl,
                    j,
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
            TemplateSegment::FastExpr { rpn, .. } => {
                if let Some(val) = eval_fast_expr(
                    rpn,
                    line,
                    orig_ev,
                    line_style,
                    li,
                    ln,
                    parent_syl,
                    char_syl,
                    furi,
                    ctl,
                    j,
                    ci,
                    cn,
                    fi,
                    fn_count,
                    char_text,
                    meta,
                    karaskel_out,
                ) {
                    format_num(out_buf, val);
                }
            }
            TemplateSegment::Expr { .. } => {}
        }
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn run_template_unit<const FAST: bool>(
    lua: Option<&Lua>,
    tables: Option<&LuaEnvTables>,
    cancelled: CancelToken<'_>,
    pt: &ParsedTemplate,
    mixins: &[&ParsedTemplate],
    compiled_exprs: &[Option<Function>],
    expr_sources: &[(usize, String)],
    unit_vars_buf: &mut Vec<InlineVar>,
    ctl_state: &Rc<RefCell<LineControl>>,
    retime_redefined: bool,
    loop_vars_may_mutate: bool,
    need_lua_tables: bool,
    line: &PreprocessedLine,
    orig_ev: &AssEvent,
    line_style: &AssStyle,
    li: usize,
    ln: usize,
    parent_syl: Option<&KaraskelSyllable>,
    char_syl: Option<&KaraskelSyllable>,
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
    let line_tbl = tables.and_then(|t| t.line.as_ref());
    let fxgroup_tbl = tables.map(|t| &t.fxgroup);
    let unit_syl = char_syl.or(parent_syl);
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
                && mixin_applies(m, pt, fxgroup_tbl, line, unit_syl, karaskel_out)
        });

    if !unit_uses_lua {
        // Pure Rust fast path: single RefCell borrow across all loop iterations, zero Lua calls.
        let mut ctl = ctl_state.borrow_mut();
        let syl_start_ms =
            furi.map_or_else(|| unit_syl.map_or(0, |s| s.start_time), |f| f.start_time);
        let syl_end_ms = furi.map_or_else(
            || unit_syl.map_or(line.duration_ms, |s| s.end_time),
            |f| f.end_time,
        );
        ctl.layer = pt.layer;
        if let Some(f) = furi
            && f.used_furigana_style
        {
            ctl.style.clear();
            ctl.style.push_str(orig_ev.style());
            ctl.style.push_str("-furigana");
        } else if ctl.style != orig_ev.style() {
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
        } else if let Some(s) = unit_syl {
            (!pt.keeptags).then(|| karaskel_out.syllable_text(s))
        } else if !pt.keeptags {
            Some(karaskel_out.line_text(line))
        } else {
            None
        };

        while j <= maxj {
            if j.trailing_zeros() >= 9 {
                cancelled.check(pt.line_index)?;
            } else {
                cancelled.check_lightweight()?;
            }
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
                parent_syl,
                char_syl,
                furi,
                j,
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
                if mixin_applies(m, pt, fxgroup_tbl, line, unit_syl, karaskel_out) {
                    evaluate_segments_pure(
                        m,
                        &mut ctl,
                        line,
                        orig_ev,
                        line_style,
                        li,
                        ln,
                        parent_syl,
                        char_syl,
                        furi,
                        j,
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
                    unit_syl,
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

    let unit_vars: &[InlineVar] = if mixins.is_empty() {
        &pt.used_vars
    } else {
        unit_vars_buf.clear();
        unit_vars_buf.extend_from_slice(&pt.used_vars);
        for m in mixins {
            if mixin_applies(m, pt, fxgroup_tbl, line, unit_syl, karaskel_out) {
                for &v in &m.used_vars {
                    if !unit_vars_buf.contains(&v) {
                        unit_vars_buf.push(v);
                    }
                }
            }
        }
        unit_vars_buf.as_slice()
    };

    let mut prev_ctl_changed = false;
    while j <= maxj {
        if iterations.trailing_zeros() >= 9 {
            cancelled.check(pt.line_index)?;
        } else {
            cancelled.check_lightweight()?;
        }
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
                furi.map_or_else(|| unit_syl.map_or(0, |s| s.start_time), |f| f.start_time);
            ctl.syl_end_ms = furi.map_or_else(
                || unit_syl.map_or(line.duration_ms, |s| s.end_time),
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
            if !unit_vars.is_empty() && (j == 1 || prev_ctl_changed) {
                let ctl = ctl_state.borrow();
                set_used_expr_inline_vars(
                    lua,
                    unit_vars,
                    j > 1,
                    line,
                    orig_ev,
                    line_style,
                    li,
                    ln,
                    parent_syl,
                    char_syl,
                    furi,
                    &ctl,
                    j,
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
            cancelled,
            pt,
            compiled_exprs,
            expr_sources,
            unit_vars,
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
            parent_syl,
            char_syl,
            furi,
            j,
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
            if mixin_applies(m, pt, fxgroup_tbl, line, unit_syl, karaskel_out) {
                evaluate_segments::<FAST>(
                    lua,
                    cancelled,
                    m,
                    compiled_exprs,
                    expr_sources,
                    unit_vars,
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
                    parent_syl,
                    char_syl,
                    furi,
                    j,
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
        let (skip_emit, next_j, new_maxj, ctl_retimed, ctl_dirty) = {
            let ctl = ctl_state.borrow();
            (
                ctl.max_loops == 0,
                ctl.next_j,
                ctl.max_loops,
                ctl.retimed,
                ctl.line_tbl_dirty_from_ctl,
            )
        };
        prev_ctl_changed = ctl_retimed || line_tbl_dirty || ctl_dirty || restore_line_tbl;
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
            unit_syl,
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

/// Preserves non-karaoke override tags belonging to syllable `target_syl_i` when `keeptags` is set,
/// syncing multi-highlight `#`/`＃` segments with `karaskel` and stripping `|furigana` suffixes.
#[inline]
fn append_extracted_tag_blocks(src: &str, dst: &mut String) {
    let bytes = src.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'{'
            && let Some(rel) = bytes[i + 1..].iter().position(|&c| c == b'}')
        {
            dst.push_str(&src[i..=i + 1 + rel]);
            i += rel + 2;
            continue;
        }
        i += 1;
    }
}

#[allow(clippy::too_many_lines)]
fn append_syl_with_tags(raw_line: &str, target_syl_i: usize, stripped: &str, out: &mut String) {
    #[derive(Clone, Copy)]
    enum TagTarget {
        PendingFirst,
        Prev,
        Cur,
    }
    if target_syl_i == 0 {
        out.push_str(stripped);
        return;
    }
    let bytes = raw_line.as_bytes();
    let len = bytes.len();
    let mut pos = 0usize;
    let mut syl_counter = 1usize;
    let mut have_started = true;
    let mut cur_has_k = false;
    let mut prev_syl_num: Option<usize> = None;
    let mut prev_buf = String::with_capacity(32);
    let mut pending_first_tags = String::new();
    let mut cur_buf = String::with_capacity(32);
    let mut cur_plain = String::with_capacity(32);
    let mut saw_pipe = false;

    let mut flush_cur = |syl_counter: &mut usize,
                         cur_has_k: &mut bool,
                         prev_syl_num: &mut Option<usize>,
                         prev_buf: &mut String,
                         pending_first_tags: &mut String,
                         cur_buf: &mut String,
                         cur_plain: &mut String,
                         saw_pipe: &mut bool|
     -> bool {
        if !*cur_has_k {
            cur_buf.clear();
            cur_plain.clear();
            *saw_pipe = false;
            return false;
        }
        let trimmed = cur_plain.trim();
        if prev_syl_num.is_some() && (trimmed == "#" || trimmed == "＃") {
            if prev_syl_num.is_some() {
                append_extracted_tag_blocks(cur_buf, prev_buf);
            } else {
                append_extracted_tag_blocks(cur_buf, pending_first_tags);
            }
            cur_buf.clear();
            cur_plain.clear();
            *saw_pipe = false;
            *cur_has_k = false;
            return false;
        }
        if *prev_syl_num == Some(target_syl_i) {
            out.push_str(prev_buf);
            return true;
        }
        prev_buf.clear();
        if *syl_counter == 1 && !pending_first_tags.is_empty() {
            prev_buf.push_str(pending_first_tags);
            pending_first_tags.clear();
        }
        prev_buf.push_str(cur_buf);
        *prev_syl_num = Some(*syl_counter);
        *syl_counter += 1;
        cur_buf.clear();
        cur_plain.clear();
        *saw_pipe = false;
        *cur_has_k = false;
        false
    };

    while pos < len {
        if bytes[pos] == b'{' {
            if let Some(rel_close) = bytes[pos + 1..].iter().position(|&c| c == b'}') {
                let block = &raw_line[pos + 1..pos + 1 + rel_close];
                let mut wrote_target: Option<TagTarget> = None;
                for part in block.split('\\').skip(1) {
                    if is_k_tag_prefix(part) {
                        if let Some(t) = wrote_target.take() {
                            match t {
                                TagTarget::PendingFirst => pending_first_tags.push('}'),
                                TagTarget::Prev => prev_buf.push('}'),
                                TagTarget::Cur => cur_buf.push('}'),
                            }
                        }
                        if have_started
                            && flush_cur(
                                &mut syl_counter,
                                &mut cur_has_k,
                                &mut prev_syl_num,
                                &mut prev_buf,
                                &mut pending_first_tags,
                                &mut cur_buf,
                                &mut cur_plain,
                                &mut saw_pipe,
                            )
                        {
                            return;
                        }
                        if part.starts_with("kt") {
                            have_started = false;
                            cur_has_k = false;
                        } else {
                            have_started = true;
                            cur_has_k = true;
                            saw_pipe = false;
                        }
                        continue;
                    }
                    if part.starts_with('-') {
                        continue;
                    }
                    let target = if cur_has_k {
                        TagTarget::Cur
                    } else if prev_syl_num.is_some() {
                        TagTarget::Prev
                    } else {
                        TagTarget::PendingFirst
                    };
                    let dst = match target {
                        TagTarget::PendingFirst => &mut pending_first_tags,
                        TagTarget::Prev => &mut prev_buf,
                        TagTarget::Cur => &mut cur_buf,
                    };
                    if wrote_target.is_none() {
                        dst.push('{');
                        wrote_target = Some(target);
                    }
                    dst.push('\\');
                    dst.push_str(part);
                }
                if let Some(t) = wrote_target {
                    match t {
                        TagTarget::PendingFirst => pending_first_tags.push('}'),
                        TagTarget::Prev => prev_buf.push('}'),
                        TagTarget::Cur => cur_buf.push('}'),
                    }
                }
                pos += rel_close + 2;
                continue;
            }
            let rem = &raw_line[pos..];
            cur_plain.push_str(rem);
            if !saw_pipe {
                if let Some(pipe_idx) = rem.find('|') {
                    cur_buf.push_str(&rem[..pipe_idx]);
                } else {
                    cur_buf.push_str(rem);
                }
            }
            have_started = true;
            break;
        }
        let next_open = bytes[pos..]
            .iter()
            .position(|&c| c == b'{')
            .map_or(len, |r| pos + r);
        let chunk = &raw_line[pos..next_open];
        cur_plain.push_str(chunk);
        if !saw_pipe {
            if let Some(pipe_idx) = chunk.find('|') {
                cur_buf.push_str(&chunk[..pipe_idx]);
                saw_pipe = true;
            } else {
                cur_buf.push_str(chunk);
            }
        }
        have_started = true;
        pos = next_open;
    }

    if have_started
        && flush_cur(
            &mut syl_counter,
            &mut cur_has_k,
            &mut prev_syl_num,
            &mut prev_buf,
            &mut pending_first_tags,
            &mut cur_buf,
            &mut cur_plain,
            &mut saw_pipe,
        )
    {
        return;
    }
    if prev_syl_num == Some(target_syl_i) {
        out.push_str(&prev_buf);
    } else {
        out.push_str(stripped);
    }
}
#[inline]
fn is_k_tag_prefix(part: &str) -> bool {
    let b = part.as_bytes();
    let mut i = match b.first() {
        Some(b'k') => match b.get(1) {
            Some(b'f' | b'o' | b't') => 2,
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

#[inline]
fn map_lua_exec_err(
    cancelled: CancelToken<'_>,
    line_index: usize,
    ctx: &str,
    err: &mlua::Error,
) -> KaraError {
    if cancelled.is_cancelled() {
        KaraError::Cancelled
    } else {
        KaraError::LuaError {
            line_index,
            message: format!("runtime error in {ctx}: {err}"),
        }
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn evaluate_segments<const FAST: bool>(
    lua: Option<&Lua>,
    cancelled: CancelToken<'_>,
    pt: &ParsedTemplate,
    compiled_exprs: &[Option<Function>],
    expr_sources: &[(usize, String)],
    used_expr_vars: &[InlineVar],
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
    parent_syl: Option<&KaraskelSyllable>,
    char_syl: Option<&KaraskelSyllable>,
    furi: Option<&FuriganaEntry>,
    j: usize,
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
                    parent_syl,
                    char_syl,
                    furi,
                    &ctl,
                    j,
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
            TemplateSegment::FastLoopVar { expr_index, var } => {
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
                        parent_syl,
                        char_syl,
                        furi,
                        &ctl,
                        j,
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
                    if let Some(Some(func)) = compiled_exprs.get(*expr_index) {
                        let val: Value = func.call(()).map_err(|e| {
                            let raw = expr_sources
                                .get(*expr_index)
                                .map_or("", |(_, s)| s.as_str());
                            map_lua_exec_err(cancelled, pt.line_index, &format!("`!{raw}!`"), &e)
                        })?;
                        write_scalar_lua_val(&val, out_buf);
                    }
                }
            }
            TemplateSegment::FastExpr { expr_index, rpn } => {
                if FAST && !loop_vars_may_mutate {
                    let ctl = ctl_state.borrow();
                    if let Some(val) = eval_fast_expr(
                        rpn,
                        line,
                        orig_ev,
                        line_style,
                        li,
                        ln,
                        parent_syl,
                        char_syl,
                        furi,
                        &ctl,
                        j,
                        ci,
                        cn,
                        fi,
                        fn_count,
                        char_text,
                        meta,
                        karaskel_out,
                    ) {
                        format_num(out_buf, val);
                        continue;
                    }
                }
                if *line_tbl_dirty {
                    flush_line_tbl(ctl_state, line_tbl, line_tbl_dirty);
                }
                if let Some(Some(func)) = compiled_exprs.get(*expr_index) {
                    let val: Value = func.call(()).map_err(|e| {
                        let raw = expr_sources
                            .get(*expr_index)
                            .map_or("", |(_, s)| s.as_str());
                        map_lua_exec_err(cancelled, pt.line_index, &format!("`!{raw}!`"), &e)
                    })?;
                    write_scalar_lua_val(&val, out_buf);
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
                } else if let Some(Some(func)) = compiled_exprs.get(*expr_index) {
                    let _val: Value = func
                        .call(())
                        .map_err(|e| map_lua_exec_err(cancelled, pt.line_index, "`retime`", &e))?;
                }
                if let Some(lua) = lua
                    && !used_expr_vars.is_empty()
                {
                    let ctl = ctl_state.borrow();
                    set_used_expr_inline_vars(
                        lua,
                        used_expr_vars,
                        true,
                        line,
                        orig_ev,
                        line_style,
                        li,
                        ln,
                        parent_syl,
                        char_syl,
                        furi,
                        &ctl,
                        j,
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
                if let Some(Some(func)) = compiled_exprs.get(*expr_index) {
                    let val: Value = func.call(()).map_err(|e| {
                        map_lua_exec_err(cancelled, pt.line_index, &format!("`!{raw}!`"), &e)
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
                            line,
                            orig_ev,
                            line_style,
                            li,
                            ln,
                            parent_syl,
                            char_syl,
                            furi,
                            &ctl,
                            j,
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
                                        parent_syl,
                                        char_syl,
                                        furi,
                                        &ctl,
                                        j,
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
    parent_syl: Option<&KaraskelSyllable>,
    char_syl: Option<&KaraskelSyllable>,
    furi: Option<&FuriganaEntry>,
    ctl: &LineControl,
    j: usize,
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
                        parent_syl,
                        char_syl,
                        furi,
                        ctl,
                        j,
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
