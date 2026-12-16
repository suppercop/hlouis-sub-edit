//! Resolution resampling matching Aegisub 3.5.1 `Subtitle -> Resample Resolution`.
//!
//! Reference behaviour (Aegisub 3.5.1 `src/resolution_resampler.cpp`):
//! - Resolves source resolution from `[Script Info]` (`PlayResX`/`PlayResY`, defaulting to 640×480
//!   if missing/zero, or explicit `source_override`).
//! - Computes horizontal/vertical scale factors (`rx`, `ry`), aspect-ratio stretch `ar = rx / ry`,
//!   and coordinate offsets (`shift_x`, `shift_right`, `shift_y`, `shift_bottom`) according to
//!   `AspectRatioMode` and margin offsets:
//!   - `Stretch` (anamorphic): scales X by `rx`, Y by `ry`, font/spacing/borders/shadows by `ry`,
//!     and multiplies `ScaleX` and `\fscx` by `ar`.
//!   - `AddBorders` (letterbox/pillarbox): uniform scale `r = min(rx, ry)`, centering content by
//!     adding symmetric X or Y shift.
//!   - `RemoveBorders` (crop): uniform scale `r = max(rx, ry)`, cropping symmetrically.
//! - Scales `[Script Info]` (`PlayResX`, `PlayResY`, `LayoutResX`/`LayoutResY` if present,
//!   `ScaledBorderAndShadow` `no -> yes`, optional `YCbCr Matrix`), all `[V4+ Styles]` (fontsize,
//!   outline, shadow, spacing, `scale_x`, margins), and all event override tags (`\pos`, `\move`,
//!   `\org`, `\clip`/`\iclip` rect & vector, `\fs`, `\fsp`, `\bord`, `\xbord`, `\ybord`, `\shad`,
//!   `\xshad`, `\fscx`, `\pbo`, including tags nested inside `\t(...)`; `\blur` and `\be`
//!   are never scaled!) plus `\p>0` vector drawing coordinates.
//! - `[UPGRADE]`: Accurately reads, computes, and updates `LayoutResX`/`LayoutResY` alongside
//!   `PlayResX`/`PlayResY` and never scales `\blur` or `\be`. The editor uses [`resample_resolution_for_video`]
//!   to keep explicit renderer units on uniform resizes, including letterboxing and cropping.
//!   Templater source comments are programs, not rendered ASS; generated dialogue is resampled.

use crate::{ToolsError, scan_override_block_fast, update_drawing_level};
use ass_core::{AssStyle, EditCommand, EventEntry, RawOverrideItem, ScriptFile};
use std::collections::HashMap;
use std::fmt::Write as _;

/// Aspect-ratio handling mode matching Aegisub 3.5.1's Resample Resolution dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AspectRatioMode {
    /// Anamorphic stretch: independent X/Y scaling, adjusting `ScaleX` and `\fscx` by `rx / ry`.
    Stretch,
    /// Keep aspect ratio by letterboxing/pillarboxing (`r = min(rx, ry)` + centering offset).
    #[default]
    AddBorders,
    /// Keep aspect ratio by cropping (`r = max(rx, ry)` + negative centering offset).
    RemoveBorders,
    /// Manual aspect handling using user-specified margin offsets and independent X/Y scaling.
    Manual,
}

/// Configuration for [`resample_resolution`].
#[derive(Debug, Clone)]
pub struct ResampleOptions {
    pub dest_x: u32,
    pub dest_y: u32,
    pub source_override: Option<(u32, u32)>,
    pub ar_mode: AspectRatioMode,
    pub margin_left: i32,
    pub margin_right: i32,
    pub margin_top: i32,
    pub margin_bottom: i32,
    /// Optional new `YCbCr Matrix` header value (e.g. `"TV.709"`).
    pub ycbcr_matrix: Option<String>,
}

impl ResampleOptions {
    /// Creates standard keep-aspect (`AddBorders`) resample options to `dest_x × dest_y`.
    #[must_use]
    pub const fn new(dest_x: u32, dest_y: u32) -> Self {
        Self {
            dest_x,
            dest_y,
            source_override: None,
            ar_mode: AspectRatioMode::AddBorders,
            margin_left: 0,
            margin_right: 0,
            margin_top: 0,
            margin_bottom: 0,
            ycbcr_matrix: None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct ResampleState {
    rx: f64,
    ry: f64,
    ar: f64,
    border_rx: f64,
    border_ry: f64,
    shift_x: f64,
    shift_right: f64,
    shift_y: f64,
    shift_bottom: f64,
    color_conv: Option<YcbcrConverter>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum YcbcrMatrix {
    Bt601,
    Bt709,
    Bt2020,
    Fcc,
    Smpte240m,
}

impl YcbcrMatrix {
    const fn coefficients(self) -> [f64; 3] {
        match self {
            Self::Bt601 => [0.299, 0.587, 0.114],
            Self::Bt709 => [0.2126, 0.7152, 0.0722],
            Self::Bt2020 => [0.2627, 0.6780, 0.0593],
            Self::Fcc => [0.3, 0.59, 0.11],
            Self::Smpte240m => [0.212, 0.701, 0.087],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum YcbcrRange {
    Tv,
    Pc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct YcbcrColorspace {
    matrix: YcbcrMatrix,
    range: YcbcrRange,
}

/// Linear + offset RGB->YCbCr->RGB converter matching Aegisub's `agi::ycbcr_converter`.
#[derive(Debug, Clone, Copy)]
struct YcbcrConverter {
    to_ycbcr: [f64; 9],
    from_ycbcr: [f64; 9],
    shift_to: [f64; 3],
    shift_from: [f64; 3],
}

impl YcbcrConverter {
    fn new(src: YcbcrColorspace, dst: YcbcrColorspace) -> Self {
        let [src_red, src_green, src_blue] = src.matrix.coefficients();
        let mut to_ycbcr = [
            src_red,
            src_green,
            src_blue,
            -src_red / (1.0 - src_blue),
            -src_green / (1.0 - src_blue),
            1.0,
            1.0,
            -src_green / (1.0 - src_red),
            -src_blue / (1.0 - src_red),
        ];
        let (row_scale, shift_to) = match src.range {
            YcbcrRange::Pc => ([1.0, 0.5, 0.5], [0.0, 128.0, 128.0]),
            YcbcrRange::Tv => (
                [219.0 / 255.0, 112.0 / 255.0, 112.0 / 255.0],
                [16.0, 128.0, 128.0],
            ),
        };
        for row in 0..3 {
            for col in 0..3 {
                to_ycbcr[row * 3 + col] *= row_scale[row];
            }
        }

        let [dst_red, dst_green, dst_blue] = dst.matrix.coefficients();
        let mut from_ycbcr = [
            1.0,
            0.0,
            1.0 - dst_red,
            1.0,
            -(1.0 - dst_blue) * dst_blue / dst_green,
            -(1.0 - dst_red) * dst_red / dst_green,
            1.0,
            1.0 - dst_blue,
            0.0,
        ];
        let (col_scale, shift_from) = match dst.range {
            YcbcrRange::Pc => ([1.0, 2.0, 2.0], [0.0, -128.0, -128.0]),
            YcbcrRange::Tv => (
                [255.0 / 219.0, 255.0 / 112.0, 255.0 / 112.0],
                [-16.0, -128.0, -128.0],
            ),
        };
        for row in 0..3 {
            for col in 0..3 {
                from_ycbcr[row * 3 + col] *= col_scale[col];
            }
        }

        Self {
            to_ycbcr,
            from_ycbcr,
            shift_to,
            shift_from,
        }
    }

    fn rgb_to_rgb(self, r: u8, g: u8, b: u8) -> (u8, u8, u8) {
        let input = [f64::from(r), f64::from(g), f64::from(b)];
        let ycbcr = [
            self.to_ycbcr[0] * input[0]
                + self.to_ycbcr[1] * input[1]
                + self.to_ycbcr[2] * input[2]
                + self.shift_to[0]
                + self.shift_from[0],
            self.to_ycbcr[3] * input[0]
                + self.to_ycbcr[4] * input[1]
                + self.to_ycbcr[5] * input[2]
                + self.shift_to[1]
                + self.shift_from[1],
            self.to_ycbcr[6] * input[0]
                + self.to_ycbcr[7] * input[1]
                + self.to_ycbcr[8] * input[2]
                + self.shift_to[2]
                + self.shift_from[2],
        ];
        let rgb = [
            self.from_ycbcr[0] * ycbcr[0]
                + self.from_ycbcr[1] * ycbcr[1]
                + self.from_ycbcr[2] * ycbcr[2],
            self.from_ycbcr[3] * ycbcr[0]
                + self.from_ycbcr[4] * ycbcr[1]
                + self.from_ycbcr[5] * ycbcr[2],
            self.from_ycbcr[6] * ycbcr[0]
                + self.from_ycbcr[7] * ycbcr[1]
                + self.from_ycbcr[8] * ycbcr[2],
        ];
        (clamp_u8(rgb[0]), clamp_u8(rgb[1]), clamp_u8(rgb[2]))
    }
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn clamp_u8(v: f64) -> u8 {
    // Matches Aegisub `clamp(v + 0.5)` into [0, 255].
    let shifted = (v + 0.5).clamp(0.0, 255.0);
    shifted as u8
}

fn parse_ycbcr_colorspace(s: &str) -> Option<YcbcrColorspace> {
    let trimmed = s.trim();
    if trimmed.eq_ignore_ascii_case("TV.601") {
        Some(YcbcrColorspace {
            matrix: YcbcrMatrix::Bt601,
            range: YcbcrRange::Tv,
        })
    } else if trimmed.eq_ignore_ascii_case("PC.601") {
        Some(YcbcrColorspace {
            matrix: YcbcrMatrix::Bt601,
            range: YcbcrRange::Pc,
        })
    } else if trimmed.eq_ignore_ascii_case("TV.709") {
        Some(YcbcrColorspace {
            matrix: YcbcrMatrix::Bt709,
            range: YcbcrRange::Tv,
        })
    } else if trimmed.eq_ignore_ascii_case("PC.709") {
        Some(YcbcrColorspace {
            matrix: YcbcrMatrix::Bt709,
            range: YcbcrRange::Pc,
        })
    } else if trimmed.eq_ignore_ascii_case("TV.2020") {
        Some(YcbcrColorspace {
            matrix: YcbcrMatrix::Bt2020,
            range: YcbcrRange::Tv,
        })
    } else if trimmed.eq_ignore_ascii_case("PC.2020") {
        Some(YcbcrColorspace {
            matrix: YcbcrMatrix::Bt2020,
            range: YcbcrRange::Pc,
        })
    } else if trimmed.eq_ignore_ascii_case("TV.FCC") {
        Some(YcbcrColorspace {
            matrix: YcbcrMatrix::Fcc,
            range: YcbcrRange::Tv,
        })
    } else if trimmed.eq_ignore_ascii_case("PC.FCC") {
        Some(YcbcrColorspace {
            matrix: YcbcrMatrix::Fcc,
            range: YcbcrRange::Pc,
        })
    } else if trimmed.eq_ignore_ascii_case("TV.240M") {
        Some(YcbcrColorspace {
            matrix: YcbcrMatrix::Smpte240m,
            range: YcbcrRange::Tv,
        })
    } else if trimmed.eq_ignore_ascii_case("PC.240M") {
        Some(YcbcrColorspace {
            matrix: YcbcrMatrix::Smpte240m,
            range: YcbcrRange::Pc,
        })
    } else {
        None
    }
}

fn resolve_color_converter(
    script: &ScriptFile,
    opts: &ResampleOptions,
    source_ycbcr_matrix: Option<&str>,
) -> Option<YcbcrConverter> {
    let dst = parse_ycbcr_colorspace(opts.ycbcr_matrix.as_deref()?)?;
    let override_src = source_ycbcr_matrix
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("None"));
    let src = if let Some(s) = override_src {
        parse_ycbcr_colorspace(s)?
    } else {
        let existing = script.script_info().and_then(|s| s.get("YCbCr Matrix"));
        match existing.map(str::trim) {
            None | Some("") => YcbcrColorspace {
                // Matches Aegisub's Header::to_effective() default on missing header.
                matrix: YcbcrMatrix::Bt601,
                range: YcbcrRange::Tv,
            },
            Some(s) if s.eq_ignore_ascii_case("None") => return None,
            Some(s) => parse_ycbcr_colorspace(s)?,
        }
    };
    if src == dst {
        None
    } else {
        Some(YcbcrConverter::new(src, dst))
    }
}

/// Resamples `script` to the target resolution in `opts`.
///
/// Returns one atomic [`EditCommand::Batch`] updating `[Script Info]` (`PlayResX`, `PlayResY`,
/// `LayoutResX`/`LayoutResY` when present, `ScaledBorderAndShadow` when `"no"`, and `YCbCr Matrix`
/// when requested), all `[V4+ Styles]`, and all `[Events]`. Does not mutate `script` until the
/// returned command is executed.
///
/// # Errors
/// Returns [`ToolsError`] if the source, effective manual canvas, or destination has invalid dimensions.
pub fn resample_resolution(
    script: &ScriptFile,
    opts: &ResampleOptions,
) -> Result<EditCommand, ToolsError> {
    resample_resolution_with_source_matrix(script, opts, None)
}

/// Resamples `script` to the target resolution in `opts`, honoring an optional non-empty,
/// non-`"None"` `source_ycbcr_matrix` override when resolving color conversion (falling back to
/// `[Script Info] YCbCr Matrix` when `None`, empty, or `"None"`).
///
/// # Errors
/// Returns [`ToolsError`] if the source, effective manual canvas, or destination has invalid dimensions.
pub fn resample_resolution_with_source_matrix(
    script: &ScriptFile,
    opts: &ResampleOptions,
    source_ycbcr_matrix: Option<&str>,
) -> Result<EditCommand, ToolsError> {
    Ok(build_resample(
        script,
        opts,
        source_ycbcr_matrix,
        LayoutMode::Destination,
        None,
    )?
    .command)
}

/// Atomic document edit plus a warning for the editor when automation must be retuned.
pub struct VideoResample {
    pub command: EditCommand,
    pub unscaled_templates: bool,
}

/// Editor variant of [`resample_resolution_with_source_matrix`]. For uniform video resizes keep
/// the authored layout pixel density, so libass blur, perspective and unscaled borders follow
/// the image. Never invent a layout when the video supplies it. Manual and anamorphic changes
/// retain the destination-layout convention of the compatibility API.
///
/// # Errors
/// Returns [`ToolsError`] if the source, effective manual canvas, or destination has invalid dimensions.
pub fn resample_resolution_for_video(
    script: &ScriptFile,
    opts: &ResampleOptions,
    source_ycbcr_matrix: Option<&str>,
) -> Result<VideoResample, ToolsError> {
    build_resample(script, opts, source_ycbcr_matrix, LayoutMode::Video, None)
}

/// Resamples with an explicitly established original display size. This supplies the
/// missing layout, not the authored `PlayRes` coordinate grid.
///
/// # Errors
/// Returns [`ToolsError`] if the source, effective manual canvas, or destination has invalid dimensions.
pub fn resample_resolution_for_video_with_display_layout(
    script: &ScriptFile,
    opts: &ResampleOptions,
    source_ycbcr_matrix: Option<&str>,
    source_display_layout: (u32, u32),
) -> Result<VideoResample, ToolsError> {
    build_resample(
        script,
        opts,
        source_ycbcr_matrix,
        LayoutMode::Video,
        Some(source_display_layout),
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LayoutMode {
    Destination,
    Video,
}

#[allow(clippy::too_many_lines)]
fn build_resample(
    script: &ScriptFile,
    opts: &ResampleOptions,
    source_ycbcr_matrix: Option<&str>,
    layout_mode: LayoutMode,
    source_display_layout: Option<(u32, u32)>,
) -> Result<VideoResample, ToolsError> {
    if opts.dest_x == 0 || opts.dest_y == 0 {
        return Err(ToolsError::InvalidResolution(opts.dest_x, opts.dest_y));
    }

    let SourceAndLayout {
        play: (play_x, play_y),
        layout: (layout_x, layout_y),
    } = resolve_source_and_layout(script, opts.source_override, source_display_layout)?;
    let info = script.script_info();
    let scaled_border_and_shadow = info
        .and_then(|s| s.get("ScaledBorderAndShadow"))
        .is_none_or(|v| {
            let t = v.trim();
            t.eq_ignore_ascii_case("yes") || t == "1"
        });

    let mut state = compute_state(
        play_x,
        play_y,
        layout_x,
        layout_y,
        opts,
        scaled_border_and_shadow,
    )?;
    state.color_conv = resolve_color_converter(script, opts, source_ycbcr_matrix);

    let ev_cap = script
        .events_section()
        .map_or(0, ass_core::EventsSection::event_count);
    let st_cap = script.styles_section().map_or(0, |s| s.entries.len());
    let mut cmds = Vec::with_capacity(ev_cap + st_cap + 6);
    let mut templates = false;

    let push_info = |cmds: &mut Vec<EditCommand>, key: &str, next: String| {
        let prev = info.and_then(|s| s.get(key)).map(str::to_owned);
        if prev.as_deref() != Some(next.as_str()) {
            cmds.push(EditCommand::SetScriptInfo {
                key: key.to_owned(),
                before: prev,
                after: Some(next),
            });
        }
    };

    push_info(&mut cmds, "PlayResX", opts.dest_x.to_string());
    push_info(&mut cmds, "PlayResY", opts.dest_y.to_string());
    let has_x = source_display_layout.is_some() || info.and_then(|s| s.get("LayoutResX")).is_some();
    let has_y = source_display_layout.is_some() || info.and_then(|s| s.get("LayoutResY")).is_some();
    let preserve = layout_mode == LayoutMode::Video
        && has_x
        && has_y
        && opts.ar_mode != AspectRatioMode::Manual
        && (state.ar - 1.0).abs() < 1e-9
        && opts.source_override.is_none_or(|(x, y)| {
            let read = |k| info.and_then(|s| s.get(k))?.trim().parse::<u32>().ok();
            read("PlayResX") == Some(x)
                && read("PlayResY") == Some(y)
                && (source_display_layout.is_some()
                    || (read("LayoutResX") == Some(layout_x)
                        && read("LayoutResY") == Some(layout_y)))
        });
    // PlayRes is the new coordinate grid. LayoutRes counts the original display units
    // spanning the new canvas, including the added (or removed) borders. E.g. 1920x960
    // fitted into 3840x2160 at 2x has 60 extra source units on each side vertically.
    let layout_dim = |dest: u32| {
        if preserve {
            let scale = state.ry * f64::from(play_y) / f64::from(layout_y);
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let units = (f64::from(dest) / scale).round().max(1.0) as u32;
            units.to_string()
        } else {
            dest.to_string()
        }
    };
    if has_x {
        push_info(&mut cmds, "LayoutResX", layout_dim(opts.dest_x));
    }
    if has_y {
        push_info(&mut cmds, "LayoutResY", layout_dim(opts.dest_y));
    }
    if !scaled_border_and_shadow && !preserve {
        push_info(&mut cmds, "ScaledBorderAndShadow", "yes".to_owned());
    }
    if let Some(ref matrix) = opts.ycbcr_matrix {
        push_info(&mut cmds, "YCbCr Matrix", matrix.clone());
    }

    // Scale all styles and record style alignments for event MarginV shift.
    let mut style_alignments: HashMap<&str, i32> = HashMap::with_capacity(st_cap);
    let mut style_alignments_list: Vec<(&str, i32)> = Vec::with_capacity(st_cap);
    if let Some(styles_sec) = script.styles_section() {
        for (idx, st) in styles_sec.styles().enumerate() {
            style_alignments.insert(st.name(), st.alignment());
            style_alignments_list.push((st.name(), st.alignment()));
            let after = resample_style(st, &state);
            if after != *st {
                cmds.push(EditCommand::ModifyStyle {
                    index: idx,
                    before: Box::new(st.clone()),
                    after: Box::new(after),
                });
            }
        }
    }

    // Scale all events (margins + override tags + drawings), reusing one scratch buffer.
    // Note (Aegisub resolution_resampler.cpp): non-zero per-line margins receive the margin/border
    // shift just like styles, whereas 0 means "use style margin" and stays 0.
    if let Some(events_sec) = script.events_section() {
        let mut scratch = String::with_capacity(256);
        let mut process_ev = |idx: usize, ev: &ass_core::AssEvent| {
            // Match the templater's exact class token, not a substring or the actor name.
            // Lua and inline expressions can contain ASS-looking fragments at mixed scales.
            if ev.kind() == ass_core::EventKind::Comment
                && ev.effect().split_whitespace().next().is_some_and(|kind| {
                    kind.eq_ignore_ascii_case("code")
                        || kind.eq_ignore_ascii_case("template")
                        || kind.eq_ignore_ascii_case("mixin")
                })
            {
                templates = true;
                return;
            }
            let (margin_left, margin_right, margin_vert) =
                if ev.margin_l() == 0 && ev.margin_r() == 0 && ev.margin_v() == 0 {
                    (0, 0, 0)
                } else {
                    let ml = scale_event_margin(ev.margin_l(), state.rx, state.shift_x);
                    let mr = scale_event_margin(ev.margin_r(), state.rx, state.shift_right);
                    let mv = if ev.margin_v() == 0 {
                        0
                    } else {
                        let align = resolve_event_alignment(
                            ev.text(),
                            ev.style(),
                            &style_alignments,
                            &style_alignments_list,
                        );
                        let v_shift = vertical_shift_for_alignment(align, &state);
                        scale_event_margin(ev.margin_v(), state.ry, v_shift)
                    };
                    (ml, mr, mv)
                };

            // Fast path: skip tag parser when text contains no `{` override block.
            let text = ev.text();
            let changed_text = if text.find('{').is_some() {
                resample_event_text_into(text, &state, &mut scratch)
            } else {
                false
            };

            let margins_changed = margin_left != ev.margin_l()
                || margin_right != ev.margin_r()
                || margin_vert != ev.margin_v();

            if margins_changed {
                let mut after = ev.clone();
                after.set_margin_l(margin_left);
                after.set_margin_r(margin_right);
                after.set_margin_v(margin_vert);
                if changed_text {
                    after.set_text(scratch.clone());
                }
                cmds.push(EditCommand::ModifyEvent {
                    index: idx,
                    before: Box::new(ev.clone()),
                    after: Box::new(after),
                });
            } else if changed_text && scratch != text {
                cmds.push(EditCommand::ModifyEventText {
                    index: idx,
                    before: text.to_owned(),
                    after: scratch.clone(),
                });
            }
        };

        let entries = events_sec.entries();
        if entries.len() == ev_cap {
            for (idx, entry) in entries.iter().enumerate() {
                if let EventEntry::Event(ev) = entry {
                    process_ev(idx, ev);
                }
            }
        } else {
            for (idx, ev) in events_sec.events().enumerate() {
                process_ev(idx, ev);
            }
        }
    }

    let geometry_changed = (state.rx - 1.0).abs() > 1e-9
        || (state.ry - 1.0).abs() > 1e-9
        || state.shift_x.abs() > 1e-9
        || state.shift_y.abs() > 1e-9;
    Ok(VideoResample {
        command: EditCommand::Batch(cmds),
        unscaled_templates: templates && geometry_changed,
    })
}

#[inline]
const fn vertical_shift_for_alignment(alignment: i32, s: &ResampleState) -> f64 {
    match alignment {
        7..=9 => s.shift_y,
        4..=6 => 0.0,
        _ => s.shift_bottom,
    }
}

fn resolve_event_alignment(
    text: &str,
    style_name: &str,
    style_alignments: &HashMap<&str, i32>,
    style_alignments_list: &[(&str, i32)],
) -> i32 {
    if text.contains(r"\a") {
        let bytes = text.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'{' {
                let mut found: Option<i32> = None;
                let (next, _) = scan_override_block_fast(text, i + 1, |item| {
                    if found.is_some() {
                        return;
                    }
                    if let RawOverrideItem::Tag { name, raw_args } = item {
                        if name == "an"
                            && let Ok(n) = raw_args.trim().parse::<i32>()
                            && (1..=9).contains(&n)
                        {
                            found = Some(n);
                        } else if name == "a"
                            && let Ok(n) = raw_args.trim().parse::<i32>()
                        {
                            found = Some(match n {
                                1..=3 => n,
                                5..=7 => n + 2,
                                9..=11 => n - 5,
                                _ => 2,
                            });
                        }
                    }
                });
                if let Some(al) = found {
                    return al;
                }
                i = next;
            } else {
                i = text[i..].find('{').map_or(bytes.len(), |rel| i + rel);
            }
        }
    }
    let trimmed = style_name.strip_prefix('*').unwrap_or(style_name);
    if let Some(&align) = style_alignments.get(trimmed) {
        return align;
    }
    style_alignments_list
        .iter()
        .rev()
        .find(|(name, _)| name.eq_ignore_ascii_case(trimmed))
        .map_or(2, |&(_, align)| align)
}

struct SourceAndLayout {
    play: (u32, u32),
    layout: (u32, u32),
}

/// Resolves source script (`PlayRes`) and display layout (`LayoutRes`) dimensions.
/// Missing `PlayRes` falls back to `LayoutRes` when present, else Aegisub's 640x480 default;
/// invalid values present in `[Script Info]` return an explicit error unless `override_res` is set.
fn resolve_source_and_layout(
    script: &ScriptFile,
    override_res: Option<(u32, u32)>,
    source_display_layout: Option<(u32, u32)>,
) -> Result<SourceAndLayout, ToolsError> {
    let info = script.script_info();
    if let Some((x, y)) = source_display_layout
        && (x == 0 || y == 0)
    {
        return Err(ToolsError::InvalidResolution(x, y));
    }
    if let Some((x, y)) = override_res {
        if x == 0 || y == 0 {
            return Err(ToolsError::InvalidResolution(x, y));
        }
        let read_soft = |key: &'static str| -> Option<u32> {
            info.and_then(|s| s.get(key))
                .and_then(|v| v.trim().parse::<u32>().ok())
                .filter(|&n| n > 0)
        };
        let same_as_play = read_soft("PlayResX") == Some(x) && read_soft("PlayResY") == Some(y);
        let layout = if let Some(layout) = source_display_layout {
            layout
        } else if same_as_play {
            (
                read_soft("LayoutResX").unwrap_or(x),
                read_soft("LayoutResY").unwrap_or(y),
            )
        } else {
            (x, y)
        };
        return Ok(SourceAndLayout {
            play: (x, y),
            layout,
        });
    }
    let read_opt = |key: &'static str| -> Result<Option<u32>, ToolsError> {
        match info.and_then(|s| s.get(key)) {
            None => Ok(None),
            Some(v) => match v.trim().parse::<u32>() {
                Ok(n) if n > 0 => Ok(Some(n)),
                _ => Err(ToolsError::InvalidSourceResolution {
                    key,
                    value: v.to_owned(),
                }),
            },
        }
    };
    let horiz_play = read_opt("PlayResX")?;
    let vert_play = read_opt("PlayResY")?;
    let read_layout = |key| {
        let value = read_opt(key);
        if source_display_layout.is_some() {
            // A confirmed source size replaces malformed LayoutRes metadata.
            Ok(value.ok().flatten())
        } else {
            value
        }
    };
    let horiz_layout = read_layout("LayoutResX")?;
    let vert_layout = read_layout("LayoutResY")?;
    let play_x = horiz_play.or(horiz_layout).unwrap_or(640);
    let play_y = vert_play.or(vert_layout).unwrap_or(480);
    Ok(SourceAndLayout {
        play: (play_x, play_y),
        layout: source_display_layout.unwrap_or((
            horiz_layout.unwrap_or(play_x),
            vert_layout.unwrap_or(play_y),
        )),
    })
}

fn compute_state(
    play_x: u32,
    play_y: u32,
    layout_x: u32,
    layout_y: u32,
    opts: &ResampleOptions,
    scaled_border_and_shadow: bool,
) -> Result<ResampleState, ToolsError> {
    let (margin_left, margin_right, margin_top, margin_bottom) =
        if opts.ar_mode == AspectRatioMode::Manual {
            (
                opts.margin_left,
                opts.margin_right,
                opts.margin_top,
                opts.margin_bottom,
            )
        } else {
            (0, 0, 0, 0)
        };
    let eff_layout_x = f64::from(layout_x) + f64::from(margin_left) + f64::from(margin_right);
    let eff_layout_y = f64::from(layout_y) + f64::from(margin_top) + f64::from(margin_bottom);
    if eff_layout_x <= 0.0 || eff_layout_y <= 0.0 {
        return Err(ToolsError::InvalidManualCanvas);
    }
    let lx = f64::from(opts.dest_x) / eff_layout_x;
    let ly = f64::from(opts.dest_y) / eff_layout_y;

    let (scale_horiz, scale_vert, ar, border_x, border_y) = match opts.ar_mode {
        AspectRatioMode::Stretch | AspectRatioMode::Manual => (lx, ly, lx / ly, 0.0, 0.0),
        AspectRatioMode::AddBorders => {
            let r = lx.min(ly);
            let bx = (f64::from(opts.dest_x) - eff_layout_x * r) * 0.5;
            let by = (f64::from(opts.dest_y) - eff_layout_y * r) * 0.5;
            (r, r, 1.0, bx, by)
        }
        AspectRatioMode::RemoveBorders => {
            let r = lx.max(ly);
            let bx = (f64::from(opts.dest_x) - eff_layout_x * r) * 0.5;
            let by = (f64::from(opts.dest_y) - eff_layout_y * r) * 0.5;
            (r, r, 1.0, bx, by)
        }
    };

    let rx = scale_horiz * (f64::from(layout_x) / f64::from(play_x).max(1.0));
    let ry = scale_vert * (f64::from(layout_y) / f64::from(play_y).max(1.0));

    let (bscale_x, bscale_y) = if scaled_border_and_shadow {
        (rx, ry)
    } else {
        (ar, 1.0)
    };

    Ok(ResampleState {
        rx,
        ry,
        ar,
        border_rx: bscale_x,
        border_ry: bscale_y,
        shift_x: f64::from(margin_left) * scale_horiz + border_x,
        shift_right: f64::from(margin_right) * scale_horiz + border_x,
        shift_y: f64::from(margin_top) * scale_vert + border_y,
        shift_bottom: f64::from(margin_bottom) * scale_vert + border_y,
        color_conv: None,
    })
}

fn resample_style(st: &AssStyle, s: &ResampleState) -> AssStyle {
    let mut out = st.clone();
    out.set_fontsize(round_2(st.fontsize() * s.ry));
    out.set_outline(round_2(st.outline() * s.border_ry));
    out.set_shadow(round_2(st.shadow() * s.border_ry));
    out.set_spacing(round_2(st.spacing() * s.ry));
    if (s.ar - 1.0).abs() > 1e-6 {
        out.set_scale_x(round_2(st.scale_x() * s.ar));
    }
    out.set_margin_l(scale_margin(st.margin_l(), s.rx, s.shift_x));
    out.set_margin_r(scale_margin(st.margin_r(), s.rx, s.shift_right));
    let v_shift = vertical_shift_for_alignment(st.alignment(), s);
    out.set_margin_v(scale_margin(st.margin_v(), s.ry, v_shift));
    if let Some(conv) = s.color_conv {
        if let Some(c) = convert_ass_style_colour(st.primary_colour(), conv) {
            out.set_primary_colour(c);
        }
        if let Some(c) = convert_ass_style_colour(st.secondary_colour(), conv) {
            out.set_secondary_colour(c);
        }
        if let Some(c) = convert_ass_style_colour(st.outline_colour(), conv) {
            out.set_outline_colour(c);
        }
        if let Some(c) = convert_ass_style_colour(st.back_colour(), conv) {
            out.set_back_colour(c);
        }
    }
    out
}

// Only event margins reserve zero for "inherit". Keep a positive subpixel
// result explicit without changing the handling of off-canvas or signed margins.
fn scale_event_margin(val: i32, factor: f64, shift: f64) -> i32 {
    if val == 0 {
        return 0;
    }
    let target = f64::from(val) * factor + shift;
    let minimum = i32::from(val > 0 && target > 0.0);
    #[allow(clippy::cast_possible_truncation)]
    let rounded = target.round() as i32;
    rounded.max(minimum)
}

fn scale_margin(val: i32, factor: f64, shift: f64) -> i32 {
    if val == 0 && shift == 0.0 {
        return 0;
    }
    #[allow(clippy::cast_possible_truncation)]
    let res = (f64::from(val) * factor + shift).round() as i32;
    res.max(0)
}

fn resample_event_text_into(text: &str, state: &ResampleState, out: &mut String) -> bool {
    out.clear();
    out.reserve(text.len() + 32);
    let bytes = text.as_bytes();
    let mut changed = false;
    let mut drawing_level = 0u32;
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'{' {
            out.push('{');
            let (next, closed) = scan_override_block_fast(text, i + 1, |item| match item {
                RawOverrideItem::Comment(c) => out.push_str(c),
                RawOverrideItem::Tag { name, raw_args } => {
                    if name == "p" {
                        update_drawing_level(raw_args, &mut drawing_level);
                    } else if name == "r" {
                        drawing_level = 0;
                    }
                    write_resampled_tag(out, name, raw_args, state, &mut changed, 0);
                }
            });
            if closed {
                out.push('}');
            }
            i = next;
        } else {
            let end = text[i..].find('{').map_or(bytes.len(), |rel| i + rel);
            let segment = &text[i..end];
            if drawing_level > 0 {
                // Aegisub resolution_resampler.cpp passes shift=(0, 0) and rx/ar for \p>0 drawings:
                // drawings are positioned by \pos or alignment/margins (not screen borders), and
                // dividing X by ar avoids double-stretching when Stretch scales ScaleX/\fscx by ar.
                let drawing_rx = state.rx / state.ar;
                let before = out.len();
                if !scale_drawing_commands(
                    out,
                    segment,
                    drawing_rx,
                    state.ry,
                    0.0,
                    0.0,
                    drawing_level,
                ) {
                    out.truncate(before);
                    out.push_str(segment);
                } else if out[before..] != *segment {
                    changed = true;
                }
            } else {
                out.push_str(segment);
            }
            i = end;
        }
    }

    changed
}

fn write_resampled_tag(
    out: &mut String,
    name: &str,
    raw_args: &str,
    s: &ResampleState,
    changed: &mut bool,
    depth: u8,
) {
    out.push('\\');
    out.push_str(name);

    match name {
        "pos" | "org" => {
            if let Some((x, y)) = parse_paren_f64_2(raw_args) {
                *changed = true;
                out.push('(');
                write_num(out, x * s.rx + s.shift_x);
                out.push(',');
                write_num(out, y * s.ry + s.shift_y);
                out.push(')');
                return;
            }
        }
        "move" => {
            if let Some((vals, times)) = parse_move(raw_args) {
                *changed = true;
                out.push('(');
                write_num(out, vals[0] * s.rx + s.shift_x);
                out.push(',');
                write_num(out, vals[1] * s.ry + s.shift_y);
                out.push(',');
                write_num(out, vals[2] * s.rx + s.shift_x);
                out.push(',');
                write_num(out, vals[3] * s.ry + s.shift_y);
                if let Some(times) = times {
                    out.push(',');
                    out.push_str(times);
                }
                out.push(')');
                return;
            }
        }
        "clip" | "iclip" => {
            if write_resampled_clip(out, raw_args, s, changed) {
                return;
            }
        }
        "t" if depth < 16 => {
            if let Some(inner) = strip_outer_parens(raw_args) {
                write_resampled_transform(out, raw_args, inner, s, changed, depth);
                return;
            }
        }
        "c" | "1c" | "2c" | "3c" | "4c" => {
            if let Some(conv) = s.color_conv
                && write_converted_override_colour(out, raw_args, conv, changed)
            {
                return;
            }
        }
        "fs" => {
            // Signed \fs is relative to the current font size, not script pixels.
            if !raw_args.trim_start().starts_with(['+', '-'])
                && write_scaled_scalar(out, raw_args, s.ry, changed)
            {
                return;
            }
        }
        "fsp" => {
            if write_scaled_scalar(out, raw_args, s.ry, changed) {
                return;
            }
        }
        "bord" | "ybord" | "shad" | "yshad" => {
            if write_scaled_scalar(out, raw_args, s.border_ry, changed) {
                return;
            }
        }
        "xbord" | "xshad" => {
            if write_scaled_scalar(out, raw_args, s.border_rx, changed) {
                return;
            }
        }
        "pbo" => {
            if write_scaled_int(out, raw_args, s.ry, changed) {
                return;
            }
        }
        "fscx"
            if (s.ar - 1.0).abs() > 1e-6 && write_scaled_scalar(out, raw_args, s.ar, changed) =>
        {
            return;
        }
        _ => {}
    }

    out.push_str(raw_args);
}

fn write_resampled_clip(
    out: &mut String,
    raw_args: &str,
    s: &ResampleState,
    changed: &mut bool,
) -> bool {
    let Some(inner) = strip_outer_parens(raw_args) else {
        return false;
    };
    let before = out.len();
    out.push('(');
    if let Some([x1, y1, x2, y2]) = parse_csv_f64_4(inner) {
        write_num(out, x1 * s.rx + s.shift_x);
        out.push(',');
        write_num(out, y1 * s.ry + s.shift_y);
        out.push(',');
        write_num(out, x2 * s.rx + s.shift_x);
        out.push(',');
        write_num(out, y2 * s.ry + s.shift_y);
    } else {
        let (scale, cmds) = inner
            .split_once(',')
            .and_then(|(sc, cmds)| sc.trim().parse::<u32>().ok().map(|v| (v, cmds.trim())))
            .unwrap_or((1, inner.trim()));
        if scale != 1 {
            write_i64_ascii(out, i64::from(scale));
            out.push(',');
        }
        if scale == 0
            || !cmds.starts_with(['m', 'n'])
            || !scale_drawing_commands(out, cmds, s.rx, s.ry, s.shift_x, s.shift_y, scale)
        {
            // Fall through to the original raw arguments, never a partial rewrite.
            out.truncate(before);
            return false;
        }
    }
    out.push(')');
    *changed = true;
    true
}

fn write_resampled_transform(
    out: &mut String,
    raw_args: &str,
    inner: &str,
    s: &ResampleState,
    changed: &mut bool,
    depth: u8,
) {
    // The scanner emits everything before the first backslash verbatim. Timing and
    // acceleration slots aren't coordinates; neither parse nor round them.
    let save_len = out.len();
    out.push('(');
    let mut inner_changed = false;
    scan_override_block_fast(inner, 0, |item| match item {
        RawOverrideItem::Comment(c) => out.push_str(c),
        RawOverrideItem::Tag { name, raw_args } => {
            write_resampled_tag(out, name, raw_args, s, &mut inner_changed, depth + 1);
        }
    });
    if inner_changed {
        out.push(')');
        *changed = true;
    } else {
        out.truncate(save_len);
        out.push_str(raw_args);
    }
}

#[inline]
fn write_scaled_scalar(out: &mut String, raw: &str, factor: f64, changed: &mut bool) -> bool {
    let trimmed = raw.trim();
    let Some(val) = fast_parse_f64(trimmed) else {
        return false;
    };
    if !val.is_finite() {
        return false;
    }
    *changed = true;
    write_num(out, val * factor);
    true
}

#[inline]
fn write_scaled_int(out: &mut String, raw: &str, factor: f64, changed: &mut bool) -> bool {
    let Some(val) = fast_parse_f64(raw) else {
        return false;
    };
    if !val.is_finite() {
        return false;
    }
    *changed = true;
    #[allow(clippy::cast_possible_truncation)]
    let rounded = (val * factor).round() as i64;
    write_i64_ascii(out, rounded);
    true
}

#[inline]
fn write_converted_override_colour(
    out: &mut String,
    raw: &str,
    conv: YcbcrConverter,
    changed: &mut bool,
) -> bool {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let Some((_, b, g, r)) = parse_ass_hex_abgr(raw) else {
        return false;
    };
    let (nr, ng, nb) = conv.rgb_to_rgb(r, g, b);
    let buf = [
        b'&',
        b'H',
        HEX[(nb >> 4) as usize],
        HEX[(nb & 0x0F) as usize],
        HEX[(ng >> 4) as usize],
        HEX[(ng & 0x0F) as usize],
        HEX[(nr >> 4) as usize],
        HEX[(nr & 0x0F) as usize],
        b'&',
    ];
    if raw.as_bytes() != buf {
        *changed = true;
    }
    if let Ok(s) = std::str::from_utf8(&buf) {
        out.push_str(s);
    }
    true
}

#[inline]
fn strip_outer_parens(s: &str) -> Option<&str> {
    let trimmed = s.trim();
    trimmed.strip_prefix('(')?.strip_suffix(')')
}

/// Fast-path ASCII `f64` parser for common ASS numbers (`[-+]?[0-9]+(\.[0-9]+)?`),
/// falling back to `str::parse::<f64>()` for scientific notation or long digit runs.
#[inline]
fn fast_parse_f64(s: &str) -> Option<f64> {
    let mut bytes = s.as_bytes();
    while let Some(&b) = bytes.first() {
        if b.is_ascii_whitespace() {
            bytes = &bytes[1..];
        } else {
            break;
        }
    }
    while let Some(&b) = bytes.last() {
        if b.is_ascii_whitespace() {
            bytes = &bytes[..bytes.len() - 1];
        } else {
            break;
        }
    }
    if bytes.is_empty() {
        return None;
    }
    let mut i = 0usize;
    let neg = match bytes[0] {
        b'-' => {
            i = 1;
            true
        }
        b'+' => {
            i = 1;
            false
        }
        _ => false,
    };
    if i >= bytes.len() {
        return None;
    }
    let mut int_val = 0u64;
    let mut digits = 0u32;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        digits += 1;
        if digits > 15 {
            return s.trim().parse::<f64>().ok().filter(|v| v.is_finite());
        }
        int_val = int_val * 10 + u64::from(bytes[i] - b'0');
        i += 1;
    }
    if i == bytes.len() {
        #[allow(clippy::cast_precision_loss)]
        let v = int_val as f64;
        return Some(if neg { -v } else { v });
    }
    if bytes[i] == b'.' {
        i += 1;
        let mut frac_val = 0u64;
        let mut frac_div = 1.0f64;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            digits += 1;
            if digits > 15 {
                return s.trim().parse::<f64>().ok().filter(|v| v.is_finite());
            }
            frac_val = frac_val * 10 + u64::from(bytes[i] - b'0');
            frac_div *= 10.0;
            i += 1;
        }
        if i == bytes.len() && digits > 0 {
            #[allow(clippy::cast_precision_loss)]
            let v = (int_val as f64) + (frac_val as f64) / frac_div;
            return Some(if neg { -v } else { v });
        }
    }
    s.trim().parse::<f64>().ok().filter(|v| v.is_finite())
}

#[inline]
fn parse_paren_f64_2(raw: &str) -> Option<(f64, f64)> {
    let inner = strip_outer_parens(raw)?;
    let (a, b) = inner.split_once(',')?;
    if b.contains(',') {
        return None;
    }
    let x = fast_parse_f64(a)?;
    let y = fast_parse_f64(b)?;
    Some((x, y))
}

#[inline]
fn parse_csv_f64_4(inner: &str) -> Option<[f64; 4]> {
    let mut vals = [0.0f64; 4];
    let mut count = 0usize;
    for part in inner.split(',') {
        if count >= 4 {
            return None;
        }
        let v = fast_parse_f64(part)?;
        vals[count] = v;
        count += 1;
    }
    (count == 4).then_some(vals)
}

#[inline]
fn parse_move(raw: &str) -> Option<([f64; 4], Option<&str>)> {
    let mut parts = strip_outer_parens(raw)?.splitn(5, ',');
    let mut vals = [0.0; 4];
    for val in &mut vals {
        *val = fast_parse_f64(parts.next()?)?;
    }
    let times = parts.next();
    if let Some(times) = times {
        let (start, end) = times.split_once(',')?;
        fast_parse_f64(start)?;
        fast_parse_f64(end)?;
    }
    Some((vals, times))
}

fn parse_ass_hex_abgr(raw: &str) -> Option<(u8, u8, u8, u8)> {
    let trimmed = raw.trim();
    let rest = trimmed
        .strip_prefix("&H")
        .or_else(|| trimmed.strip_prefix("&h"))?;
    let body = rest.trim_end_matches('&');
    if body.is_empty() || !body.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let val = u32::from_str_radix(body, 16).ok()?;
    #[allow(clippy::cast_possible_truncation)]
    let a = ((val >> 24) & 0xFF) as u8;
    #[allow(clippy::cast_possible_truncation)]
    let b = ((val >> 16) & 0xFF) as u8;
    #[allow(clippy::cast_possible_truncation)]
    let g = ((val >> 8) & 0xFF) as u8;
    #[allow(clippy::cast_possible_truncation)]
    let r = (val & 0xFF) as u8;
    Some((a, b, g, r))
}

fn convert_ass_style_colour(raw: &str, conv: YcbcrConverter) -> Option<String> {
    let (a, b, g, r) = parse_ass_hex_abgr(raw)?;
    let (nr, ng, nb) = conv.rgb_to_rgb(r, g, b);
    Some(format!("&H{a:02X}{nb:02X}{ng:02X}{nr:02X}"))
}

/// Scales `(x, y)` coordinate pairs inside an ASS vector drawing string (`m`, `n`, `l`, `b`, `s`, `p`, `c`),
/// including adjacent commands (e.g. `m0 0 l100 50`), appending to `out`.
/// On malformed input, returns false so the caller can roll back the entire path.
fn scale_drawing_commands(
    out: &mut String,
    cmds: &str,
    rx: f64,
    ry: f64,
    shift_x: f64,
    shift_y: f64,
    scale_level: u32,
) -> bool {
    let scale_mul = f64::from(1u32 << scale_level.saturating_sub(1).min(16));
    let sx = shift_x * scale_mul;
    let sy = shift_y * scale_mul;

    // A command delimits numbers on BOTH sides (e.g. "m0 0l48 0"). Only
    // ASCII commands and whitespace split tokens, preserving UTF-8 boundaries.
    let is_command = |b| matches!(b, b'm' | b'n' | b'l' | b'b' | b's' | b'p' | b'c');
    let complete = |command, count: usize| match command {
        None => count.is_multiple_of(2), // continuation after an override block
        Some(b'c') => count == 0,
        Some(b'b') => count >= 6 && count.is_multiple_of(6),
        Some(b's') => count >= 6 && count.is_multiple_of(2),
        _ => count >= 2 && count.is_multiple_of(2),
    };
    let bytes = cmds.as_bytes();
    let before = out.len();
    let mut command = None;
    let mut count = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        let sep = i;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i == bytes.len() {
            break;
        }
        if sep != i && out.len() != before {
            out.push(' ');
        }
        if is_command(bytes[i]) {
            if !complete(command, count) {
                return false;
            }
            command = Some(bytes[i]);
            count = 0;
            out.push(char::from(bytes[i]));
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && !is_command(bytes[i]) {
            i += 1;
        }
        let Some(value) = fast_parse_f64(&cmds[start..i]) else {
            return false;
        };
        let scaled = if count.is_multiple_of(2) {
            value * rx + sx
        } else {
            value * ry + sy
        };
        if !scaled.is_finite() {
            return false;
        }
        write_num(out, scaled);
        count += 1;
    }
    complete(command, count)
}

fn round_2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

const TWO_DIGITS_STR: &str = concat!(
    "0001020304050607080910111213141516171819",
    "2021222324252627282930313233343536373839",
    "4041424344454647484950515253545556575859",
    "6061626364656667686970717273747576777879",
    "8081828384858687888990919293949596979899",
);

#[inline]
#[allow(clippy::cast_possible_truncation)]
fn push_u64_digits(out: &mut String, mut v: u64) {
    if v < 10 {
        out.push(char::from(b'0' + (v as u8)));
        return;
    }
    if v < 100 {
        let idx = (v as usize) * 2;
        out.push_str(&TWO_DIGITS_STR[idx..idx + 2]);
        return;
    }
    let mut pairs = [0usize; 10];
    let mut len = 0usize;
    while v >= 100 {
        pairs[len] = ((v % 100) as usize) * 2;
        v /= 100;
        len += 1;
    }
    if v < 10 {
        out.push(char::from(b'0' + (v as u8)));
    } else {
        let idx = (v as usize) * 2;
        out.push_str(&TWO_DIGITS_STR[idx..idx + 2]);
    }
    while len > 0 {
        len -= 1;
        let idx = pairs[len];
        out.push_str(&TWO_DIGITS_STR[idx..idx + 2]);
    }
}

#[inline]
fn write_i64_ascii(out: &mut String, val: i64) {
    if val < 0 {
        out.push('-');
    }
    push_u64_digits(out, val.unsigned_abs());
}

/// Appends `v` rounded to 2 decimals with trailing zeroes trimmed (integers print without a point).
#[inline]
fn write_num(out: &mut String, v: f64) {
    let scaled_f = (v * 100.0).round();
    if !scaled_f.is_finite() || scaled_f.abs() >= 1e14 {
        let r = round_2(v);
        let _ = write!(out, "{r}");
        return;
    }
    #[allow(clippy::cast_possible_truncation)]
    let scaled = scaled_f as i64;
    if scaled == 0 {
        out.push('0');
        return;
    }
    if scaled < 0 {
        out.push('-');
    }
    let abs = scaled.unsigned_abs();
    let whole = abs / 100;
    let frac = abs % 100;
    push_u64_digits(out, whole);
    if frac != 0 {
        out.push('.');
        #[allow(clippy::cast_possible_truncation)]
        let tens = (frac / 10) as u8;
        #[allow(clippy::cast_possible_truncation)]
        let ones = (frac % 10) as u8;
        out.push(char::from(b'0' + tens));
        if ones != 0 {
            out.push(char::from(b'0' + ones));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ass_core::{AssEvent, AssTime, UndoHistory, parse_ass};

    #[test]
    fn resamples_720p_to_1080p_styles_tags_and_drawings_and_undoes() {
        let raw = "\
[Script Info]
ScriptType: v4.00+
PlayResX: 1280
PlayResY: 720
LayoutResX: 1280
LayoutResY: 720

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,2,0,1,2,1,2,20,20,30,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:04.00,Default,,0,0,0,,{\\pos(640,360)\\fs40\\bord2\\shad1\\blur2\\be1\\t(0,500,\\fs60)\\clip(0,0,100,50)}Hello
Dialogue: 0,0:00:05.00,0:00:08.00,Default,,0,0,0,,{\\p1\\pbo10}m 0 0 l 100 0 100 50{\\p0}
";
        let mut script = parse_ass(raw).value;
        let mut opts = ResampleOptions::new(1920, 1080);
        opts.ycbcr_matrix = Some("TV.709".to_owned());

        let cmd = resample_resolution(&script, &opts).expect("resample");
        // Generating the command must not mutate [Script Info] prematurely.
        assert_eq!(script.script_info().unwrap().get("PlayResX"), Some("1280"));
        assert_eq!(script.script_info().unwrap().get("YCbCr Matrix"), None);

        let mut history = UndoHistory::default();
        history.execute(&mut script, cmd).expect("exec");

        assert_eq!(script.script_info().unwrap().get("PlayResX"), Some("1920"));
        assert_eq!(
            script.script_info().unwrap().get("LayoutResY"),
            Some("1080")
        );
        assert_eq!(
            script.script_info().unwrap().get("YCbCr Matrix"),
            Some("TV.709")
        );

        let st = script.styles().next().unwrap();
        assert!((st.fontsize() - 60.0).abs() < 1e-6);
        assert!((st.outline() - 3.0).abs() < 1e-6);
        assert!((st.shadow() - 1.5).abs() < 1e-6);
        assert_eq!(st.margin_l(), 30);
        assert_eq!(st.margin_v(), 45);

        let evs: Vec<_> = script.events().collect();
        assert_eq!(
            evs[0].text(),
            r"{\pos(960,540)\fs60\bord3\shad1.5\blur2\be1\t(0,500,\fs90)\clip(0,0,150,75)}Hello"
        );
        assert_eq!(evs[1].text(), r"{\p1\pbo15}m 0 0 l 150 0 150 75{\p0}");

        // Undo reverts [Script Info], styles, and events in one step.
        history.undo(&mut script).expect("undo");
        assert_eq!(script.script_info().unwrap().get("PlayResX"), Some("1280"));
        assert_eq!(script.script_info().unwrap().get("PlayResY"), Some("720"));
        assert_eq!(script.script_info().unwrap().get("LayoutResY"), Some("720"));
        assert_eq!(script.script_info().unwrap().get("YCbCr Matrix"), None);
        assert!((script.styles().next().unwrap().fontsize() - 40.0).abs() < 1e-6);
        assert!(
            script
                .events()
                .next()
                .unwrap()
                .text()
                .contains(r"\pos(640,360)")
        );

        // Redo restores all header, style, and event mutations.
        history.redo(&mut script).expect("redo");
        assert_eq!(script.script_info().unwrap().get("PlayResX"), Some("1920"));
        assert_eq!(
            script.script_info().unwrap().get("YCbCr Matrix"),
            Some("TV.709")
        );
    }

    #[test]
    fn anamorphic_stretch_scales_scale_x_and_fscx() {
        // 4:3 (640x480) stretched to 16:9 (1920x1080): rx=3.0, ry=2.25, ar=4/3.
        let raw = "\
[Script Info]
ScriptType: v4.00+
PlayResX: 640
PlayResY: 480

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,2,0,1,2,1,2,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{\\fscx100\\fsp2\\pos(320,240)}Wide
";
        let mut script = parse_ass(raw).value;
        let mut opts = ResampleOptions::new(1920, 1080);
        opts.ar_mode = AspectRatioMode::Stretch;
        let cmd = resample_resolution(&script, &opts).expect("stretch");
        cmd.apply(&mut script).expect("apply");

        let st = script.styles().next().unwrap();
        assert!((st.scale_x() - 133.33).abs() < 0.02);
        assert!((st.spacing() - 4.5).abs() < 1e-6);
        let ev = script.events().next().unwrap();
        assert_eq!(ev.text(), r"{\fscx133.33\fsp4.5\pos(960,540)}Wide");
    }

    #[test]
    fn ycbcr_matrix_change_converts_style_and_override_colours_including_transform_and_undoes() {
        let raw = "\
[Script Info]
ScriptType: v4.00+
PlayResX: 1280
PlayResY: 720
YCbCr Matrix: TV.601

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,40,&H0000FF00,&H400000FF,&H00FFFFFF,&H80000000,0,0,0,0,100,100,0,0,1,2,1,2,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{\\c&H00FF00&\\1c&H0000FF&\\2c&HFF0000&\\3c&HFFFFFF&\\4c&H000000&\\t(0,500,\\3c&H00FF00&)\\c}Green
";
        let mut script = parse_ass(raw).value;
        let mut opts = ResampleOptions::new(1280, 720);
        opts.ycbcr_matrix = Some("TV.709".to_owned());

        let mut history = UndoHistory::default();
        let cmd = resample_resolution(&script, &opts).expect("resample matrix");
        history.execute(&mut script, cmd).expect("exec");

        assert_eq!(
            script.script_info().unwrap().get("YCbCr Matrix"),
            Some("TV.709")
        );

        // Pure green (0,255,0) TV.601 -> TV.709 shifts channels; alpha byte 0x40 on red preserved.
        let expected_green_601_to_709 = YcbcrConverter::new(
            parse_ycbcr_colorspace("TV.601").unwrap(),
            parse_ycbcr_colorspace("TV.709").unwrap(),
        )
        .rgb_to_rgb(0, 255, 0);
        assert_ne!(expected_green_601_to_709, (0, 255, 0));

        let st = script.styles().next().unwrap();
        let expected_st_primary = format!(
            "&H00{:02X}{:02X}{:02X}",
            expected_green_601_to_709.2, expected_green_601_to_709.1, expected_green_601_to_709.0
        );
        assert_eq!(st.primary_colour(), expected_st_primary);
        assert!(st.secondary_colour().starts_with("&H40"));
        assert_ne!(st.secondary_colour(), "&H400000FF");
        // White and black stay neutral.
        assert_eq!(st.outline_colour(), "&H00FFFFFF");
        assert_eq!(st.back_colour(), "&H80000000");

        let ev_text = script.events().next().unwrap().text();
        let expected_override_green = format!(
            "&H{:02X}{:02X}{:02X}&",
            expected_green_601_to_709.2, expected_green_601_to_709.1, expected_green_601_to_709.0
        );
        assert!(ev_text.contains(&format!(r"\c{expected_override_green}")));
        assert!(ev_text.contains(&format!(r"\t(0,500,\3c{expected_override_green})")));
        assert!(ev_text.ends_with(r"\c}Green"));
        assert!(!ev_text.contains(r"\1c&H0000FF&"));
        assert!(!ev_text.contains(r"\2c&HFF0000&"));
        // White/black overrides untouched.
        assert!(ev_text.contains(r"\3c&HFFFFFF&"));
        assert!(ev_text.contains(r"\4c&H000000&"));

        // Round-trip back TV.709 -> TV.601 and verify undo restores exact originals.
        history.undo(&mut script).expect("undo");
        assert_eq!(
            script.script_info().unwrap().get("YCbCr Matrix"),
            Some("TV.601")
        );
        let st_restored = script.styles().next().unwrap();
        assert_eq!(st_restored.primary_colour(), "&H0000FF00");
        assert_eq!(st_restored.secondary_colour(), "&H400000FF");
        assert!(
            script
                .events()
                .next()
                .unwrap()
                .text()
                .contains(r"\t(0,500,\3c&H00FF00&)")
        );

        // In-gamut colours (80, 160, 120) round-trip TV.601 -> TV.709 -> TV.601 within <= 2/255.
        let conv_601_709 = YcbcrConverter::new(
            parse_ycbcr_colorspace("TV.601").unwrap(),
            parse_ycbcr_colorspace("TV.709").unwrap(),
        );
        let conv_709_601 = YcbcrConverter::new(
            parse_ycbcr_colorspace("TV.709").unwrap(),
            parse_ycbcr_colorspace("TV.601").unwrap(),
        );
        let (r1, g1, b1) = conv_601_709.rgb_to_rgb(80, 160, 120);
        let (r2, g2, b2) = conv_709_601.rgb_to_rgb(r1, g1, b1);
        assert!(
            r2.abs_diff(80) <= 2 && g2.abs_diff(160) <= 2 && b2.abs_diff(120) <= 2,
            "in-gamut round-trip=({r2},{g2},{b2})"
        );
    }

    #[test]
    fn drawings_omit_border_shift_and_stretch_uncompensated_while_clips_and_nonzero_event_margins_shift()
     {
        // 4:3 (640x480) -> 16:9 (1280x720) AddBorders: r = 1.5, border_x = 160, border_y = 0.
        let raw = "\
[Script Info]
ScriptType: v4.00+
PlayResX: 640
PlayResY: 480

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,1,2,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,20,0,0,,{\\clip(m 0 0 l 100 50)}Clipped
Dialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,{\\p1}m 0 0 l 100 50{\\p0}
";
        let mut script_ab = parse_ass(raw).value;
        let opts_ab = ResampleOptions::new(1280, 720);
        resample_resolution(&script_ab, &opts_ab)
            .expect("resample")
            .apply(&mut script_ab)
            .expect("apply");

        let evs: Vec<_> = script_ab.events().collect();
        // Vector \clip gets border_x=160 shift; non-zero MarginL=20 shifts (20*1.5 + 160 = 190); 0 MarginR stays 0.
        assert_eq!(evs[0].text(), r"{\clip(m 160 0 l 310 75)}Clipped");
        assert_eq!(evs[0].margin_l(), 190);
        assert_eq!(evs[0].margin_r(), 0);
        // \p1 drawing does NOT get the border_x=160 shift (matches Aegisub resolution_resampler.cpp).
        assert_eq!(evs[1].text(), r"{\p1}m 0 0 l 150 75{\p0}");

        // In Stretch mode (640x480 -> 1920x1080: rx=3.0, ry=2.25, ar=4/3), \p1 X uses rx/ar == ry == 2.25.
        let mut script_st = parse_ass(raw).value;
        let mut opts_st = ResampleOptions::new(1920, 1080);
        opts_st.ar_mode = AspectRatioMode::Stretch;
        resample_resolution(&script_st, &opts_st)
            .expect("stretch")
            .apply(&mut script_st)
            .expect("apply");
        let st_evs: Vec<_> = script_st.events().collect();
        assert_eq!(st_evs[1].text(), r"{\p1}m 0 0 l 225 112.5{\p0}");
    }

    #[test]
    fn invalid_play_res_is_an_error_not_a_silent_default() {
        let script = parse_ass(
            "[Script Info]
ScriptType: v4.00+
PlayResX: abc
PlayResY: 480
",
        )
        .value;
        let err = resample_resolution(&script, &ResampleOptions::new(1920, 1080)).unwrap_err();
        assert!(
            matches!(
                err,
                ToolsError::InvalidSourceResolution {
                    key: "PlayResX",
                    ..
                }
            ),
            "{err:?}"
        );
        assert!(err.to_string().contains("PlayResX"));
        // An explicit override still works.
        let mut opts = ResampleOptions::new(1920, 1080);
        opts.source_override = Some((640, 480));
        assert!(resample_resolution(&script, &opts).is_ok());

        // Invalid source_override returns ToolsError::InvalidResolution.
        opts.source_override = Some((0, 480));
        assert!(matches!(
            resample_resolution(&script, &opts),
            Err(ToolsError::InvalidResolution(0, 480))
        ));
    }

    #[test]
    fn parity_fixes_fs_sign_be_pbo_int_compact_drawing_margin_bottom_scaled_border_bt2020_and_transform()
     {
        let raw = "\
[Script Info]
ScriptType: v4.00+
PlayResX: 1280
PlayResY: 720
ScaledBorderAndShadow: no

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Top,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,1,8,10,10,10,1
Style: Mid,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,1,5,10,10,10,1
Style: Bot,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,1,2,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:02.00,Bot,,0,0,10,,{\\fs+10\\fs-4\\be1\\pbo3\\t(0,500,1,\\fs20,extra)}Hi
Dialogue: 0,0:00:02.00,0:00:03.00,Bot,,0,0,0,,{\\p1}m0 0 l100 50{\\p}plain
";
        let mut script = parse_ass(raw).value;
        let mut opts = ResampleOptions::new(1920, 1080);
        opts.ar_mode = AspectRatioMode::Manual;
        opts.margin_top = 20;
        opts.margin_bottom = 40;
        let cmd = resample_resolution(&script, &opts).expect("resample");
        cmd.apply(&mut script).expect("apply");

        // ScaledBorderAndShadow updated no -> yes; borders/shadows stayed unscaled.
        assert_eq!(
            script.script_info().unwrap().get("ScaledBorderAndShadow"),
            Some("yes")
        );
        let styles: Vec<_> = script.styles().collect();
        assert!((styles[0].outline() - 2.0).abs() < 1e-6);
        // MarginV: eff_src_y = 720 + 60 = 780, ry = 1080/780 = 1.384615...,
        // Top (an8) uses margin_top=20, Mid (an5) uses 0, Bot (an2) uses margin_bottom=40.
        assert!(styles[2].margin_v() > styles[0].margin_v());
        assert!(styles[0].margin_v() > styles[1].margin_v());

        let evs: Vec<_> = script.events().collect();
        assert!(evs[0].text().contains(r"\fs+"));
        assert!(evs[0].text().contains(r"\fs-"));
        // \be1 stays integer 1 (ScaledBorderAndShadow=no), \pbo3 rounds to integer 4.
        assert!(evs[0].text().contains(r"\be1"));
        assert!(evs[0].text().contains(r"\pbo4"));
        // Compact drawing `m0 0 l100 50` scaled and bare `{\p}` resets drawing mode.
        assert!(!evs[1].text().contains("l100 "));
        assert!(evs[1].text().ends_with(r"{\p}plain"));

        // BT.2020 colorspace & strict `&H` hex prefix.
        assert!(parse_ycbcr_colorspace("TV.2020").is_some());
        assert!(parse_ycbcr_colorspace("PC.2020").is_some());
        assert!(parse_ass_hex_abgr("00FF00").is_none());
        assert!(parse_ass_hex_abgr("&H00FF00&").is_some());
    }

    #[test]
    fn blur_and_be_are_never_scaled_by_resample() {
        let raw = "\
[Script Info]
ScriptType: v4.00+
PlayResX: 1280
PlayResY: 720
ScaledBorderAndShadow: yes

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,1,2,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{\\blur2.5\\be3\\bord2\\shad1\\t(0,500,\\blur6\\be2)}Soft
";
        let mut up = parse_ass(raw).value;
        resample_resolution(&up, &ResampleOptions::new(3840, 2160))
            .expect("upscale")
            .apply(&mut up)
            .expect("apply up");
        assert_eq!(
            up.events().next().unwrap().text(),
            r"{\blur2.5\be3\bord6\shad3\t(0,500,\blur6\be2)}Soft"
        );

        let mut down = parse_ass(raw).value;
        resample_resolution(&down, &ResampleOptions::new(640, 360))
            .expect("downscale")
            .apply(&mut down)
            .expect("apply down");
        assert_eq!(
            down.events().next().unwrap().text(),
            r"{\blur2.5\be3\bord1\shad0.5\t(0,500,\blur6\be2)}Soft"
        );
    }

    #[test]
    fn layout_res_read_compute_and_update_works_accurately() {
        // Case 1: Anamorphic storage PlayRes (720x480) + 16:9 LayoutRes (854x480) -> 1920x1080 AddBorders
        // keeps ScaleX=100 (LayoutRes reflects 16:9 DAR) and avoids false pillarbox bars.
        let anamorphic = "\
[Script Info]
ScriptType: v4.00+
PlayResX: 720
PlayResY: 480
LayoutResX: 854
LayoutResY: 480

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,1,2,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{\\pos(360,240)\\fs40}DVD16x9
";
        let mut script_a = parse_ass(anamorphic).value;
        resample_resolution(&script_a, &ResampleOptions::new(1920, 1080))
            .expect("anamorphic layoutres")
            .apply(&mut script_a)
            .expect("apply");
        let info_a = script_a.script_info().unwrap();
        assert_eq!(info_a.get("PlayResX"), Some("1920"));
        assert_eq!(info_a.get("PlayResY"), Some("1080"));
        assert_eq!(info_a.get("LayoutResX"), Some("1920"));
        assert_eq!(info_a.get("LayoutResY"), Some("1080"));
        let st_a = script_a.styles().next().unwrap();
        assert!((st_a.scale_x() - 100.0).abs() < 1e-6);
        let text_a = script_a.events().next().unwrap().text();
        assert!(text_a.contains(r"\pos(960,"), "got {text_a}");

        // Case 2: Only LayoutRes present (PlayRes omitted) -> uses LayoutRes instead of 640x480 default.
        let layout_only = "\
[Script Info]
ScriptType: v4.00+
LayoutResX: 1280
LayoutResY: 720

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{\\pos(640,360)}Center
";
        let mut script_b = parse_ass(layout_only).value;
        resample_resolution(&script_b, &ResampleOptions::new(1920, 1080))
            .expect("layout only")
            .apply(&mut script_b)
            .expect("apply b");
        assert_eq!(
            script_b.script_info().unwrap().get("PlayResX"),
            Some("1920")
        );
        assert_eq!(
            script_b.script_info().unwrap().get("LayoutResX"),
            Some("1920")
        );
        assert_eq!(
            script_b.events().next().unwrap().text(),
            r"{\pos(960,540)}Center"
        );

        // Case 3: Manual aspect mode applies asymmetric margins and updates LayoutRes cleanly.
        let mut script_c = parse_ass(layout_only).value;
        let mut opts_m = ResampleOptions::new(1920, 1080);
        opts_m.ar_mode = AspectRatioMode::Manual;
        opts_m.margin_left = 100;
        opts_m.margin_right = 100;
        resample_resolution(&script_c, &opts_m)
            .expect("manual")
            .apply(&mut script_c)
            .expect("apply manual");
        assert_eq!(
            script_c.script_info().unwrap().get("LayoutResX"),
            Some("1920")
        );
    }

    #[test]
    fn h16_case_insensitive_style_alignment_on_marginv_resample() {
        let raw = "\
[Script Info]
ScriptType: v4.00+
PlayResX: 1280
PlayResY: 720

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: TopSign,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,8,10,10,20,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:00.00,0:00:02.00,topsign,,0,0,40,,Top with mixed case
Dialogue: 0,0:00:00.00,0:00:02.00,*TOPSIGN,,0,0,40,,Top with star prefix
";
        let mut script_ci = parse_ass(raw).value;
        let mut script_exact = parse_ass(
            &raw.replace("topsign", "TopSign")
                .replace("*TOPSIGN", "TopSign"),
        )
        .value;
        let opts_asym = ResampleOptions {
            dest_x: 1920,
            dest_y: 1080,
            source_override: None,
            ar_mode: AspectRatioMode::Manual,
            margin_left: 0,
            margin_right: 0,
            margin_top: 100,
            margin_bottom: 0,
            ycbcr_matrix: None,
        };
        let cmd1 = resample_resolution(&script_ci, &opts_asym).expect("resample asym ci");
        let cmd2 = resample_resolution(&script_exact, &opts_asym).expect("resample asym exact");
        cmd1.apply(&mut script_ci).expect("apply1");
        cmd2.apply(&mut script_exact).expect("apply2");
        let mv_ci: Vec<i32> = script_ci
            .events()
            .map(ass_core::AssEvent::margin_v)
            .collect();
        let mv_ex: Vec<i32> = script_exact
            .events()
            .map(ass_core::AssEvent::margin_v)
            .collect();
        assert_eq!(mv_ci, mv_ex);
        // Alignment 8 (top) picks up top shift (`margin_top = 100`), whereas fallback alignment 2
        // would use `margin_bottom = 0` (`40 * 1.5 = 60`).
        assert_ne!(
            mv_ci[0], 60,
            "expected top alignment 8 MarginV shift, got {mv_ci:?}"
        );
    }

    #[test]
    fn transform_preserves_tags_before_commas_and_unparsed_prefix_slots() {
        let raw = "\
[Script Info]
ScriptType: v4.00+
PlayResX: 1280
PlayResY: 720

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,1,2,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{\\t(0,500,\\fnArial, Bold\\fs20)\\t(\\fnComic, Sans\\fs24)\\t(0,500,bad,\\fs30)\\t(bad,slot,\\fs40)}Hi
";
        let mut script = parse_ass(raw).value;
        resample_resolution(&script, &ResampleOptions::new(1920, 1080))
            .expect("resample")
            .apply(&mut script)
            .expect("apply");
        let text = script.events().next().unwrap().text();
        assert_eq!(
            text,
            r"{\t(0,500,\fnArial, Bold\fs30)\t(\fnComic, Sans\fs36)\t(0,500,bad,\fs45)\t(bad,slot,\fs60)}Hi"
        );
    }

    #[test]
    fn resample_with_source_ycbcr_matrix_overrides_none_header() {
        let raw = "\
[Script Info]
ScriptType: v4.00+
PlayResX: 1280
PlayResY: 720
YCbCr Matrix: None

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,40,&H0000FF00,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,1,2,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{\\c&H00FF00&}Green
";
        let mut opts = ResampleOptions::new(1280, 720);
        opts.ycbcr_matrix = Some("TV.709".to_owned());

        // Without source override (or with None / "None"), `[Script Info] YCbCr Matrix: None` disables color conversion.
        let mut no_override = parse_ass(raw).value;
        resample_resolution_with_source_matrix(&no_override, &opts, Some("None"))
            .expect("no override")
            .apply(&mut no_override)
            .expect("apply no override");
        assert_eq!(
            no_override.styles().next().unwrap().primary_colour(),
            "&H0000FF00"
        );
        assert_eq!(
            no_override.events().next().unwrap().text(),
            r"{\c&H00FF00&}Green"
        );

        // With `source_ycbcr_matrix = Some("TV.601")` -> `dest = "TV.709"`, colours convert even when header is `None`.
        let mut with_override = parse_ass(raw).value;
        resample_resolution_with_source_matrix(&with_override, &opts, Some("TV.601"))
            .expect("with override")
            .apply(&mut with_override)
            .expect("apply with override");
        assert_eq!(
            with_override.script_info().unwrap().get("YCbCr Matrix"),
            Some("TV.709")
        );
        assert_ne!(
            with_override.styles().next().unwrap().primary_colour(),
            "&H0000FF00"
        );
        assert_ne!(
            with_override.events().next().unwrap().text(),
            r"{\c&H00FF00&}Green"
        );
    }

    #[test]
    fn resample_resets_drawing_mode_on_r_but_not_rnd() {
        let mut script = ScriptFile::new_default();
        let info = script.ensure_script_info_mut();
        info.set("PlayResX", "1000");
        info.set("PlayResY", "1000");
        script.ensure_events_section_mut().set_entries(vec![
            EventEntry::Event(AssEvent::dialogue(
                AssTime::ZERO,
                AssTime::from_cs(100),
                r"{\p1}m 10 20 l 30 40{\r}Score 100 200",
            )),
            EventEntry::Event(AssEvent::dialogue(
                AssTime::ZERO,
                AssTime::from_cs(100),
                r"{\p1}m 10 20{\rnd5} l 30 40",
            )),
        ]);
        let mut opts = ResampleOptions::new(2000, 2000);
        opts.ar_mode = AspectRatioMode::Stretch;
        let cmd = resample_resolution(&script, &opts).expect("resample");
        cmd.apply(&mut script).expect("apply");
        let texts: Vec<&str> = script.events().map(AssEvent::text).collect();
        assert_eq!(texts[0], r"{\p1}m 20 40 l 60 80{\r}Score 100 200");
        assert_eq!(texts[1], r"{\p1}m 20 40{\rnd5}l 60 80");
    }

    #[test]
    fn accel_precision_manual_only_margins_and_scaled_border_truthiness() {
        let raw = "[Script Info]\nScriptType: v4.00+\nPlayResX: 640\nPlayResY: 360\nScaledBorderAndShadow: false\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,1,2,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{\\t(0,500,0.004,\\fs40)\\pos(320,180)}Hi\n";
        let mut script = parse_ass(raw).value;
        // Non-Manual ar_mode (AddBorders) must ignore opts.margin_* offsets.
        let mut opts = ResampleOptions::new(1280, 720);
        opts.margin_left = 100;
        opts.margin_top = 50;
        let cmd = resample_resolution(&script, &opts).expect("resample");
        cmd.apply(&mut script).expect("apply");

        // ScaledBorderAndShadow=false -> treated as false (borders NOT scaled by ry=2.0).
        let st = script.styles().next().unwrap();
        assert!((st.outline() - 2.0).abs() < 1e-6);
        assert_eq!(
            script.script_info().unwrap().get("ScaledBorderAndShadow"),
            Some("yes")
        );

        let text = script.events().next().unwrap().text();
        // `\t` accel 0.004 must not round to 0; `\pos` ignores margins when not Manual (320*2=640, 180*2=360).
        assert!(text.contains(r"\t(0,500,0.004,\fs80)"), "got: {text}");
        assert!(text.contains(r"\pos(640,360)"), "got: {text}");
    }

    fn video_script(layout: &str) -> ScriptFile {
        parse_ass(&format!(r"[Script Info]
ScriptType: v4.00+
PlayResX: 1920
PlayResY: 960
ScaledBorderAndShadow: no
{layout}
[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 1,0:00:01.00,0:00:03.00,Default,,0,0,0,,{{\pos(960,480)\bord2\shad3\blur4\fry30\fs+4\t(1.002345678,\fs-2\fs20)}}Test
")).value
    }

    #[test]
    fn video_resample_preserves_explicit_units_across_fit_crop_and_refit() {
        let mut script = video_script("LayoutResX: 1920\nLayoutResY: 960\n");
        for (width, height, mode, layout_x, layout_y, pos) in [
            (
                3840,
                1920,
                AspectRatioMode::AddBorders,
                "1920",
                "960",
                r"\pos(1920,960)",
            ),
            (
                3840,
                2160,
                AspectRatioMode::AddBorders,
                "1920",
                "1080",
                r"\pos(1920,1080)",
            ),
            (
                1920,
                960,
                AspectRatioMode::RemoveBorders,
                "1920",
                "960",
                r"\pos(960,480)",
            ),
            (
                1920,
                1080,
                AspectRatioMode::RemoveBorders,
                "1707",
                "960",
                r"\pos(960,540)",
            ),
        ] {
            let mut opts = ResampleOptions::new(width, height);
            opts.ar_mode = mode;
            resample_resolution_for_video(&script, &opts, None)
                .expect("resample")
                .command
                .apply(&mut script)
                .expect("apply");
            let info = script.script_info().expect("info");
            assert_eq!(info.get("LayoutResX"), Some(layout_x));
            assert_eq!(info.get("LayoutResY"), Some(layout_y));
            assert_eq!(info.get("ScaledBorderAndShadow"), Some("no"));
            let text = script.events().next().expect("event").text();
            assert!(text.contains(pos), "{text}");
            assert!(
                text.contains(r"\bord2\shad3\blur4\fry30\fs+4\t(1.002345678,\fs-2"),
                "{text}"
            );
        }
    }

    #[test]
    fn video_resample_uses_authored_layout_not_playres_and_never_invents_one() {
        for (layout, expected) in [
            ("", (None, None)),
            (
                "LayoutResX: 960\nLayoutResY: 480\n",
                (Some("960"), Some("540")),
            ),
        ] {
            let mut script = video_script(layout);
            let opts = ResampleOptions::new(3840, 2160);
            resample_resolution_for_video(&script, &opts, None)
                .expect("resample")
                .command
                .apply(&mut script)
                .expect("apply");
            let info = script.script_info().expect("info");
            assert_eq!((info.get("LayoutResX"), info.get("LayoutResY")), expected);
            let text = script.events().next().expect("event").text();
            assert!(text.contains(r"\pos(1920,1080)"), "{text}");
            assert!(text.contains(r"\fs40"), "{text}");
        }
    }

    #[test]
    fn video_resample_scales_compact_paths_like_spaced_paths() {
        for (src, expected) in [
            (
                r"{\pos(50,70)\clip(2,m40 100l60 100 60 300 40 300)\p2}m0 0l48 0 48 32 0 32{\p0}",
                r"{\pos(100,260)\clip(2,m80 440l120 440 120 840 80 840)\p2}m0 0l96 0 96 64 0 64{\p0}",
            ),
            (
                r"{\t(0100,0900,1.125,\iclip(m 20 50 l 30 50 30 150 20 150))\p1}m 0 0 l 48 0 48 32 0 32{\r}Times 100 200",
                r"{\t(0100,0900,1.125,\iclip(m 40 220 l 60 220 60 420 40 420))\p1}m 0 0 l 96 0 96 64 0 64{\r}Times 100 200",
            ),
            (
                r"{\t(005,0200,\iclip(m-1 2l3.5 -4))\p1}m.5 2b1 2 3 4 5 6n-1 3s1 2 3 4 5 6p7 8c",
                r"{\t(005,0200,\iclip(m-2 124l7 112))\p1}m1 4b2 4 6 8 10 12n-2 6s2 4 6 8 10 12p14 16c",
            ),
        ] {
            let mut script = video_script("");
            script
                .ensure_events_section_mut()
                .get_event_mut(0)
                .unwrap()
                .set_text(src);
            let before = script.clone();
            let plan =
                resample_resolution_for_video(&script, &ResampleOptions::new(3840, 2160), None)
                    .unwrap();
            plan.command.apply(&mut script).unwrap();
            let event = script.events().next().unwrap();
            assert_eq!(event.text(), expected);
            let old = before.events().next().unwrap();
            assert_eq!((event.start(), event.end()), (old.start(), old.end()));
            plan.command.revert(&mut script).unwrap();
            assert_eq!(script, before);
        }
    }

    #[test]
    fn video_resample_never_partially_rewrites_unrecognized_vectors() {
        for bad in [
            "m1 2l3",
            "m1 2 q 3 4",
            "m1 2b3 4",
            "m1 2l3 4文字",
            "m1 2l. 3",
            "m1 2l3 4,5 6",
        ] {
            let mut script = video_script("");
            let src = format!(r"{{\pos(1,2)\clip(2,{bad})\p1}}{bad}");
            script
                .ensure_events_section_mut()
                .get_event_mut(0)
                .unwrap()
                .set_text(src);
            resample_resolution_for_video(&script, &ResampleOptions::new(3840, 2160), None)
                .unwrap()
                .command
                .apply(&mut script)
                .unwrap();
            assert_eq!(
                script.events().next().unwrap().text(),
                format!(r"{{\pos(2,124)\clip(2,{bad})\p1}}{bad}")
            );
        }
    }

    #[test]
    fn manual_offsets_require_positive_effective_layout_before_planning() {
        // PlayRes is larger and cannot be used to validate the layout-space offsets.
        let script = video_script("LayoutResX: 640\nLayoutResY: 360\n");
        let mut opts = ResampleOptions::new(960, 540);
        for (left, right, top, bottom) in [
            (-320, -320, 0, 0),
            (-691, 50, 0, 0),
            (0, 0, -200, -160),
            (0, 0, -181, -181),
            (i32::MIN, i32::MIN, 0, 0),
        ] {
            opts.margin_left = left;
            opts.margin_right = right;
            opts.margin_top = top;
            opts.margin_bottom = bottom;
            opts.ar_mode = AspectRatioMode::AddBorders;
            assert!(resample_resolution_for_video(&script, &opts, None).is_ok());
            opts.ar_mode = AspectRatioMode::Manual;
            assert!(matches!(
                resample_resolution_for_video(&script, &opts, None),
                Err(ToolsError::InvalidManualCanvas)
            ));
            assert!(matches!(
                resample_resolution(&script, &opts),
                Err(ToolsError::InvalidManualCanvas)
            ));
        }
        opts.margin_left = -320;
        opts.margin_right = -319;
        opts.margin_top = -180;
        opts.margin_bottom = -179;
        assert!(resample_resolution_for_video(&script, &opts, None).is_ok());
    }

    #[test]
    fn positive_event_margins_do_not_turn_into_inheritance_on_downscale() {
        let raw = r"[Script Info]
ScriptType: v4.00+
PlayResX: 960
PlayResY: 540
LayoutResX: 960
LayoutResY: 540

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,30,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,1,2,60,60,60,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,1,1,1,,{\an7}Left
Dialogue: 0,0:00:02.00,0:00:03.00,Default,,0,1,1,,{\an3}Right
Dialogue: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,Inherit
Dialogue: 0,0:00:04.00,0:00:05.00,Default,,4,5,6,,Mixed
";
        let mut script = parse_ass(raw).value;
        let before = script.clone();
        let plan =
            resample_resolution_for_video(&script, &ResampleOptions::new(320, 180), None).unwrap();
        plan.command.apply(&mut script).unwrap();
        let style = script.styles().next().unwrap();
        assert_eq!(
            (style.margin_l(), style.margin_r(), style.margin_v()),
            (20, 20, 20)
        );
        let margins: Vec<_> = script
            .events()
            .map(|e| (e.margin_l(), e.margin_r(), e.margin_v()))
            .collect();
        assert_eq!(margins, [(1, 1, 1), (0, 1, 1), (0, 0, 0), (1, 2, 2)]);
        assert_eq!(scale_margin(1, 0.25, 0.0), 0); // styles do not inherit
        assert_eq!(scale_event_margin(0, 0.25, 10.0), 0);
        assert_eq!(scale_event_margin(1, 0.25, -0.25), 0);
        assert_eq!(scale_event_margin(1, 0.25, -1.0), 0);
        assert_eq!(scale_event_margin(-1, 0.25, 0.5), 0);
        plan.command.revert(&mut script).unwrap();
        assert_eq!(script, before);
    }
}
