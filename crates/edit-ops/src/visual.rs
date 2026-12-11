//! Visual typesetting ASS tag parsing, frame-accurate `\move` / `\t` evaluation,
//! `PlayRes` + anamorphic coordinate mapping, and atomic [`ass_core::EditCommand`] builders.
//!
//! Designed for zero-allocation hot-path updates during interactive video overlay drags:
//! tag formatting writes into caller-supplied reusable `String` buffers, and multi-line
//! drags build a single [`EditCommand::Batch`] from drag-start baselines so each drag
//! commits as one undo/redo step.

use ass_core::{AssEvent, EditCommand, ScriptFile};
use std::fmt::Write as _;

/// 2D point or vector in script or screen coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Point2 {
    pub x: f64,
    pub y: f64,
}

impl Point2 {
    #[inline]
    #[must_use]
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

/// Script-to-display coordinate transform handling `PlayRes` vs video resolution mismatch
/// and anamorphic display aspect ratio (DAR != SAR).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScriptCoords {
    pub play_res_x: f64,
    pub play_res_y: f64,
    pub video_w: f64,
    pub video_h: f64,
    /// Effective display aspect ratio (DAR), e.g. `16.0 / 9.0` for anamorphic 720x480.
    pub display_aspect: f64,
}

impl Default for ScriptCoords {
    fn default() -> Self {
        Self {
            play_res_x: 1920.0,
            play_res_y: 1080.0,
            video_w: 1920.0,
            video_h: 1080.0,
            display_aspect: 16.0 / 9.0,
        }
    }
}

impl ScriptCoords {
    /// Extracts `PlayResX` / `PlayResY` from `script`'s `[Script Info]` section (falling back
    /// to video dimensions or Aegisub's `384x288` default when omitted).
    #[must_use]
    pub fn from_script(
        script: &ScriptFile,
        video_w: f64,
        video_h: f64,
        display_aspect: f64,
    ) -> Self {
        let mut rx = 0.0_f64;
        let mut ry = 0.0_f64;
        if let Some(info) = script.script_info() {
            if let Some(v) = info
                .get("PlayResX")
                .and_then(|s| s.trim().parse::<f64>().ok())
                && v.is_finite()
                && v > 0.0
            {
                rx = v;
            }
            if let Some(v) = info
                .get("PlayResY")
                .and_then(|s| s.trim().parse::<f64>().ok())
                && v.is_finite()
                && v > 0.0
            {
                ry = v;
            }
        }
        let vw = video_w.max(1.0);
        let vh = video_h.max(1.0);
        let dar = if display_aspect.is_finite() && display_aspect > 0.01 {
            display_aspect
        } else {
            vw / vh
        };
        let play_res_x = if rx > 0.0 { rx } else { vw };
        let play_res_y = if ry > 0.0 { ry } else { vh };
        Self {
            play_res_x,
            play_res_y,
            video_w: vw,
            video_h: vh,
            display_aspect: dar,
        }
    }

    /// Fits the video frame at `self.display_aspect` inside a viewport rectangle
    /// `(vp_left, vp_top, vp_w, vp_h)`, returning `(left, top, width, height)`.
    #[inline]
    #[must_use]
    pub fn fit_display_rect(
        &self,
        vp_left: f64,
        vp_top: f64,
        vp_w: f64,
        vp_h: f64,
    ) -> (f64, f64, f64, f64) {
        let w = vp_w.max(1.0);
        let h = vp_h.max(1.0);
        let dar = self.display_aspect.max(0.01);
        let box_ar = w / h;
        let (fit_w, fit_h) = if box_ar > dar {
            (h * dar, h)
        } else {
            (w, w / dar)
        };
        let left = vp_left + (w - fit_w) * 0.5;
        let top = vp_top + (h - fit_h) * 0.5;
        (left, top, fit_w, fit_h)
    }

    /// Maps script `(sx, sy)` into screen coordinates inside a DAR-fitted `display_rect`.
    #[inline]
    #[must_use]
    pub fn script_to_screen(&self, rect: (f64, f64, f64, f64), p: Point2) -> Point2 {
        let (left, top, w, h) = rect;
        Point2::new(
            left + (p.x / self.play_res_x.max(1.0)) * w,
            top + (p.y / self.play_res_y.max(1.0)) * h,
        )
    }

    /// Maps screen coordinates inside a DAR-fitted `display_rect` back to script `(sx, sy)`.
    #[inline]
    #[must_use]
    pub fn screen_to_script(&self, rect: (f64, f64, f64, f64), p: Point2) -> Point2 {
        let (left, top, w, h) = rect;
        Point2::new(
            ((p.x - left) / w.max(1.0)) * self.play_res_x,
            ((p.y - top) / h.max(1.0)) * self.play_res_y,
        )
    }

    /// Maps script `(sx, sy)` into raw storage video pixel coordinates.
    #[inline]
    #[must_use]
    pub fn script_to_video_px(&self, p: Point2) -> Point2 {
        Point2::new(
            p.x * (self.video_w / self.play_res_x.max(1.0)),
            p.y * (self.video_h / self.play_res_y.max(1.0)),
        )
    }

    /// Pixel aspect ratio (`DAR / SAR`). `1.0` for square-pixel video; `!= 1.0` for anamorphic.
    #[inline]
    #[must_use]
    pub fn pixel_aspect_ratio(&self) -> f64 {
        let sar = self.video_w / self.video_h.max(1.0);
        self.display_aspect / sar.max(0.01)
    }
}

/// Parsed `\move(x1,y1,x2,y2[,t1,t2])` parameters.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MoveSpec {
    pub p1: Point2,
    pub p2: Point2,
    pub t1: Option<i64>,
    pub t2: Option<i64>,
}

impl MoveSpec {
    /// Evaluates the frame-accurate interpolated position at `video_time_ms` for a line
    /// spanning `[line_start_ms, line_end_ms]`.
    #[inline]
    #[must_use]
    pub fn position_at(&self, video_time_ms: i64, line_start_ms: i64, line_end_ms: i64) -> Point2 {
        let rel = video_time_ms - line_start_ms;
        let dur = (line_end_ms - line_start_ms).max(1);
        let t1 = self.t1.unwrap_or(0);
        let t2 = self.t2.unwrap_or(dur);
        let frac = if rel <= t1 {
            0.0
        } else if rel >= t2 || t2 <= t1 {
            1.0
        } else {
            #[allow(clippy::cast_precision_loss)]
            {
                (rel as f64 - t1 as f64) / (t2 as f64 - t1 as f64)
            }
        };
        Point2::new(
            self.p1.x + (self.p2.x - self.p1.x) * frac,
            self.p1.y + (self.p2.y - self.p1.y) * frac,
        )
    }
}

/// Parsed rectangular `\clip(x1,y1,x2,y2)` or `\iclip(x1,y1,x2,y2)`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RectClipSpec {
    pub x1: f64,
    pub y1: f64,
    pub x2: f64,
    pub y2: f64,
    pub inverted: bool,
}

/// Parsed vector `\clip([scale,]<commands>)` or `\iclip(...)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VectorClipSpec {
    pub payload: String,
    pub inverted: bool,
}

/// Parsed `\t([t1,t2,][accel,]<tags>)` block inside the first override block.
#[derive(Debug, Clone, PartialEq)]
pub struct TransformBlock {
    /// Byte span of the entire `\t(...)` inside the first `{...}` body.
    pub span: (usize, usize),
    /// Byte span of the inner `<tags>` substring inside the first `{...}` body.
    pub tags_span: (usize, usize),
    pub t1: Option<i64>,
    pub t2: Option<i64>,
    pub accel: f64,
}

impl TransformBlock {
    /// Evaluates the interpolation factor `[0.0, 1.0]` at `rel_ms` for line duration `dur_ms`.
    #[inline]
    #[must_use]
    pub fn factor_at(&self, rel_ms: i64, dur_ms: i64) -> f64 {
        let t1 = self.t1.unwrap_or(0);
        let t2 = self.t2.unwrap_or(dur_ms.max(1));
        let u = if rel_ms <= t1 {
            0.0
        } else if rel_ms >= t2 || t2 <= t1 {
            1.0
        } else {
            #[allow(clippy::cast_precision_loss)]
            {
                (rel_ms as f64 - t1 as f64) / (t2 as f64 - t1 as f64)
            }
        };
        if (self.accel - 1.0).abs() < 1e-9 {
            u
        } else {
            u.powf(self.accel.max(1e-6))
        }
    }
}

/// All visual-tool-relevant tags extracted from an ASS event's leading override block.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ParsedVisualTags {
    pub pos: Option<Point2>,
    pub move_tag: Option<MoveSpec>,
    pub org: Option<Point2>,
    pub frz: Option<f64>,
    pub frx: Option<f64>,
    pub fry: Option<f64>,
    pub fscx: Option<f64>,
    pub fscy: Option<f64>,
    pub an: Option<u8>,
    pub rect_clip: Option<RectClipSpec>,
    pub vector_clip: Option<VectorClipSpec>,
    pub transforms: Vec<TransformBlock>,
}

/// Effective evaluated visual state of a line at a specific `video_time_ms`.
#[derive(Debug, Clone, PartialEq)]
pub struct EffectiveVisualState {
    pub pos: Point2,
    pub move_tag: Option<MoveSpec>,
    pub org: Point2,
    pub frz: f64,
    pub frx: f64,
    pub fry: f64,
    pub fscx: f64,
    pub fscy: f64,
    pub rect_clip: RectClipSpec,
    pub vector_clip: Option<VectorClipSpec>,
}

/// Parses visual tags across all leading contiguous `{...}` blocks of `text`.
#[must_use]
pub fn parse_visual_tags(text: &str) -> ParsedVisualTags {
    parse_visual_tags_with_reset(text).0
}

fn parse_visual_tags_with_reset<'a>(text: &'a str) -> (ParsedVisualTags, Option<&'a str>) {
    let mut out = ParsedVisualTags::default();
    let mut reset_style: Option<&'a str> = None;
    let prefix_len = ass_core::extradata::event_extradata_prefix_len(text);
    let after_extradata = &text[prefix_len..];
    let Some(blocks_end) = leading_blocks_span_end(after_extradata) else {
        return (out, reset_style);
    };
    for_each_leading_block(after_extradata, blocks_end, |bs, body| {
        let t_start = out.transforms.len();
        parse_tags_in_body(body, &mut out, &mut reset_style, true);
        for tb in &mut out.transforms[t_start..] {
            tb.span.0 += bs;
            tb.span.1 += bs;
            tb.tags_span.0 += bs;
            tb.tags_span.1 += bs;
        }
    });
    (out, reset_style)
}

/// Computes the default alignment anchor position in script coordinates when neither `\pos`
/// nor `\move` is present.
#[must_use]
pub fn default_anchor(
    an: u8,
    play_res_x: f64,
    play_res_y: f64,
    margin_l: f64,
    margin_r: f64,
    margin_v: f64,
) -> Point2 {
    let x = match an {
        1 | 4 | 7 => margin_l,
        3 | 6 | 9 => play_res_x - margin_r,
        _ => (play_res_x + margin_l - margin_r) * 0.5,
    };
    let y = match an {
        7..=9 => margin_v,
        4..=6 => play_res_y * 0.5,
        _ => play_res_y - margin_v,
    };
    Point2::new(x, y)
}

/// Evaluates the frame-accurate visual state of `event` in `script` at `video_time_ms`,
/// resolving style defaults, `\move` interpolation, and all `\t(...)` transforms.
#[must_use]
pub fn evaluate_visual_state(
    script: &ScriptFile,
    event: &AssEvent,
    coords: &ScriptCoords,
    video_time_ms: i64,
) -> EffectiveVisualState {
    evaluate_visual_state_with_text(script, event, event.text(), coords, video_time_ms)
}

const MIN_TRANSFORM_FACTOR: f64 = 1e-4;

#[derive(Debug, Clone, Copy, Default)]
struct ActiveTagTransforms {
    frz: Option<(f64, f64)>,
    frx: Option<(f64, f64)>,
    fry: Option<(f64, f64)>,
    fscx: Option<(f64, f64)>,
    fscy: Option<(f64, f64)>,
}

#[inline]
fn solve_transform_target(
    desired: f64,
    active: Option<(f64, f64)>,
    min_target_floor: Option<f64>,
) -> f64 {
    let mut target = if let Some((base, factor)) = active {
        // Guard tiny `factor` just past `t1` against division blow-up / Inf / NaN.
        let safe_factor = if factor.is_finite() {
            factor.max(MIN_TRANSFORM_FACTOR)
        } else {
            1.0
        };
        let solved = base + (desired - base) / safe_factor;
        if solved.is_finite() { solved } else { desired }
    } else {
        desired
    };
    if let Some(floor) = min_target_floor {
        target = target.max(floor);
    }
    round2(target)
}

/// Evaluates the frame-accurate visual state using an explicit `text` slice (avoiding cloning
/// `event` when evaluating live un-flushed amend text).
#[allow(clippy::similar_names)]
#[must_use]
pub fn evaluate_visual_state_with_text(
    script: &ScriptFile,
    event: &AssEvent,
    text: &str,
    coords: &ScriptCoords,
    video_time_ms: i64,
) -> EffectiveVisualState {
    evaluate_visual_state_core(script, event, text, coords, video_time_ms).0
}

#[allow(clippy::similar_names)]
fn evaluate_visual_state_core(
    script: &ScriptFile,
    event: &AssEvent,
    text: &str,
    coords: &ScriptCoords,
    video_time_ms: i64,
) -> (EffectiveVisualState, ActiveTagTransforms) {
    let (tags, reset_style_name) = parse_visual_tags_with_reset(text);
    // Match Aegisub / libass style resolution: ASCII case-insensitive with leading `*` stripped.
    let style = script.styles_section().and_then(|s| {
        s.styles()
            .find(|st| event.style_matches_ignore_ascii_case(st.name().trim_start_matches('*')))
    });
    let active_style = reset_style_name
        .and_then(|rname| {
            script.styles_section().and_then(|s| {
                s.styles().find(|st| {
                    st.name()
                        .trim_start_matches('*')
                        .eq_ignore_ascii_case(rname)
                })
            })
        })
        .or(style);
    let an = tags
        .an
        .unwrap_or_else(|| style.map_or(2, |s| u8::try_from(s.alignment()).unwrap_or(2)));
    let ml = if event.margin_l() > 0 {
        f64::from(event.margin_l())
    } else {
        f64::from(style.map_or(10, ass_core::AssStyle::margin_l))
    };
    let mr = if event.margin_r() > 0 {
        f64::from(event.margin_r())
    } else {
        f64::from(style.map_or(10, ass_core::AssStyle::margin_r))
    };
    let mv_margin = if event.margin_v() > 0 {
        f64::from(event.margin_v())
    } else {
        f64::from(style.map_or(10, ass_core::AssStyle::margin_v))
    };

    let line_start_ms = i64::from(event.start().as_cs()) * 10;
    let line_end_ms = i64::from(event.end().as_cs()) * 10;
    let rel_ms = video_time_ms - line_start_ms;
    let dur_ms = (line_end_ms - line_start_ms).max(1);

    let pos = if let Some(mv) = tags.move_tag {
        mv.position_at(video_time_ms, line_start_ms, line_end_ms)
    } else if let Some(p) = tags.pos {
        p
    } else {
        default_anchor(an, coords.play_res_x, coords.play_res_y, ml, mr, mv_margin)
    };
    let org = tags.org.unwrap_or(pos);

    let frz = tags
        .frz
        .unwrap_or_else(|| active_style.map_or(0.0, ass_core::AssStyle::angle));
    let frx = tags.frx.unwrap_or(0.0);
    let fry = tags.fry.unwrap_or(0.0);
    let fscx = tags
        .fscx
        .unwrap_or_else(|| active_style.map_or(100.0, ass_core::AssStyle::scale_x));
    let fscy = tags
        .fscy
        .unwrap_or_else(|| active_style.map_or(100.0, ass_core::AssStyle::scale_y));
    let rect_clip = tags.rect_clip.unwrap_or(RectClipSpec {
        x1: 0.0,
        y1: 0.0,
        x2: coords.play_res_x,
        y2: coords.play_res_y,
        inverted: false,
    });
    let mut state = EffectiveVisualState {
        pos,
        move_tag: tags.move_tag,
        org,
        frz,
        frx,
        fry,
        fscx,
        fscy,
        rect_clip,
        vector_clip: tags.vector_clip,
    };
    let active_transforms =
        apply_active_transforms(text, &tags.transforms, rel_ms, dur_ms, &mut state);
    (state, active_transforms)
}

fn apply_active_transforms(
    text: &str,
    transforms: &[TransformBlock],
    rel_ms: i64,
    dur_ms: i64,
    state: &mut EffectiveVisualState,
) -> ActiveTagTransforms {
    let mut active_transforms = ActiveTagTransforms::default();
    let prefix_len = ass_core::extradata::event_extradata_prefix_len(text);
    let after_extradata = &text[prefix_len..];
    if after_extradata.is_empty() {
        return active_transforms;
    }
    for tb in transforms {
        let f = tb.factor_at(rel_ms, dur_ms);
        if f <= 0.0 {
            continue;
        }
        let Some(inner) = after_extradata.get(tb.tags_span.0..tb.tags_span.1) else {
            continue;
        };
        let mut sub = ParsedVisualTags::default();
        let mut ignored_reset = None;
        parse_tags_in_body(inner, &mut sub, &mut ignored_reset, false);
        if let Some(target) = sub.frz {
            active_transforms.frz = Some((state.frz, f));
            state.frz += (target - state.frz) * f;
        }
        if let Some(target) = sub.frx {
            active_transforms.frx = Some((state.frx, f));
            state.frx += (target - state.frx) * f;
        }
        if let Some(target) = sub.fry {
            active_transforms.fry = Some((state.fry, f));
            state.fry += (target - state.fry) * f;
        }
        if let Some(target) = sub.fscx {
            active_transforms.fscx = Some((state.fscx, f));
            state.fscx += (target - state.fscx) * f;
        }
        if let Some(target) = sub.fscy {
            active_transforms.fscy = Some((state.fscy, f));
            state.fscy += (target - state.fscy) * f;
        }
        if let Some(target) = sub.rect_clip {
            state.rect_clip.x1 += (target.x1 - state.rect_clip.x1) * f;
            state.rect_clip.y1 += (target.y1 - state.rect_clip.y1) * f;
            state.rect_clip.x2 += (target.x2 - state.rect_clip.x2) * f;
            state.rect_clip.y2 += (target.y2 - state.rect_clip.y2) * f;
            state.rect_clip.inverted = target.inverted;
        }
    }
    active_transforms
}

/// Which endpoint(s) of a `\move` tag are being dragged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveDragTarget {
    Start,
    End,
    Both,
}

/// Visual edit operation produced by the video overlay tools.
#[derive(Debug, Clone, PartialEq)]
pub enum VisualEditOp {
    /// Cross tool double-click: set `\pos(x,y)` (removing `\move` if present).
    SetPos(Point2),
    /// Drag tool delta: shifts `\pos` (or `\move` endpoint(s)) on all selected lines.
    DragDelta {
        dx: f64,
        dy: f64,
        move_target: MoveDragTarget,
    },
    /// Converts `\pos` <-> `\move` on the active line(s).
    ToggleMove {
        p1: Point2,
        p2: Point2,
        t1: Option<i64>,
        t2: Option<i64>,
    },
    /// Sets `\org(x,y)` origin.
    SetOrigin(Point2),
    /// Rotate Z: sets `abs_deg` on active line and applies `delta_deg` to other selected lines.
    RotateZ { abs_deg: f64, delta_deg: f64 },
    /// Rotate X/Y: sets `(abs_x, abs_y)` on active line and applies `(delta_x, delta_y)` to others.
    RotateXY {
        abs_x: f64,
        abs_y: f64,
        delta_x: f64,
        delta_y: f64,
    },
    /// Scale: sets `(scale_x, scale_y)` on active line and multiplies others by `(ratio_x, ratio_y)`.
    Scale {
        scale_x: f64,
        scale_y: f64,
        ratio_x: f64,
        ratio_y: f64,
    },
    /// Rectangular `\clip` or `\iclip`.
    SetRectClip(RectClipSpec),
    /// Vector `\clip` or `\iclip` formatted tag (e.g. `\clip(m 0 0 l 100 0 100 100)`).
    SetVectorClip { tag: String, inverted: bool },
}

/// Applies `op` to a single baseline event text into `out` (reusing `out` and `tag_scratch`
/// for zero-allocation single-line drags).
struct StackTagBuf {
    buf: [u8; 64],
    len: usize,
}

impl StackTagBuf {
    #[inline]
    fn new() -> Self {
        Self {
            buf: [0u8; 64],
            len: 0,
        }
    }

    #[inline]
    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
}

impl std::fmt::Write for StackTagBuf {
    #[inline]
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let bytes = s.as_bytes();
        let avail = self.buf.len().saturating_sub(self.len);
        let take = bytes.len().min(avail);
        self.buf[self.len..self.len + take].copy_from_slice(&bytes[..take]);
        self.len += take;
        if take == bytes.len() {
            Ok(())
        } else {
            Err(std::fmt::Error)
        }
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub fn apply_visual_op_into(
    script: &ScriptFile,
    event: &AssEvent,
    baseline_text: &str,
    is_active: bool,
    coords: &ScriptCoords,
    video_time_ms: i64,
    op: &VisualEditOp,
    tag_scratch: &mut String,
    out: &mut String,
) {
    let line_start_ms = i64::from(event.start().as_cs()) * 10;
    let line_end_ms = i64::from(event.end().as_cs()) * 10;
    let rel_window = Some((
        video_time_ms - line_start_ms,
        (line_end_ms - line_start_ms).max(1),
    ));

    let (eff, active_tf) =
        evaluate_visual_state_core(script, event, baseline_text, coords, video_time_ms);

    match op {
        VisualEditOp::SetPos(p) => {
            tag_scratch.clear();
            let _ = write!(tag_scratch, "\\pos({},{})", round2(p.x), round2(p.y));
            upsert_tag_replacing_into(baseline_text, "pos", Some("move"), tag_scratch, None, out);
        }
        VisualEditOp::DragDelta {
            dx,
            dy,
            move_target,
        } => {
            if let Some(mut mv) = eff.move_tag {
                match move_target {
                    MoveDragTarget::Start => {
                        mv.p1.x += dx;
                        mv.p1.y += dy;
                    }
                    MoveDragTarget::End => {
                        mv.p2.x += dx;
                        mv.p2.y += dy;
                    }
                    MoveDragTarget::Both => {
                        mv.p1.x += dx;
                        mv.p1.y += dy;
                        mv.p2.x += dx;
                        mv.p2.y += dy;
                    }
                }
                tag_scratch.clear();
                if let (Some(t1), Some(t2)) = (mv.t1, mv.t2) {
                    let _ = write!(
                        tag_scratch,
                        "\\move({},{},{},{},{t1},{t2})",
                        round2(mv.p1.x),
                        round2(mv.p1.y),
                        round2(mv.p2.x),
                        round2(mv.p2.y),
                    );
                } else {
                    let _ = write!(
                        tag_scratch,
                        "\\move({},{},{},{})",
                        round2(mv.p1.x),
                        round2(mv.p1.y),
                        round2(mv.p2.x),
                        round2(mv.p2.y),
                    );
                }
                upsert_tag_replacing_into(
                    baseline_text,
                    "move",
                    Some("pos"),
                    tag_scratch,
                    None,
                    out,
                );
            } else {
                let nx = round2(eff.pos.x + dx);
                let ny = round2(eff.pos.y + dy);
                tag_scratch.clear();
                let _ = write!(tag_scratch, "\\pos({nx},{ny})");
                upsert_tag_replacing_into(baseline_text, "pos", None, tag_scratch, None, out);
            }
        }
        VisualEditOp::ToggleMove { p1, p2, t1, t2 } => {
            if eff.move_tag.is_some() {
                tag_scratch.clear();
                let _ = write!(
                    tag_scratch,
                    "\\pos({},{})",
                    round2(eff.pos.x),
                    round2(eff.pos.y)
                );
                upsert_tag_replacing_into(
                    baseline_text,
                    "pos",
                    Some("move"),
                    tag_scratch,
                    None,
                    out,
                );
            } else {
                tag_scratch.clear();
                if let (Some(a), Some(b)) = (t1, t2) {
                    let _ = write!(
                        tag_scratch,
                        "\\move({},{},{},{},{a},{b})",
                        round2(p1.x),
                        round2(p1.y),
                        round2(p2.x),
                        round2(p2.y),
                    );
                } else {
                    let _ = write!(
                        tag_scratch,
                        "\\move({},{},{},{})",
                        round2(p1.x),
                        round2(p1.y),
                        round2(p2.x),
                        round2(p2.y),
                    );
                }
                upsert_tag_replacing_into(
                    baseline_text,
                    "move",
                    Some("pos"),
                    tag_scratch,
                    None,
                    out,
                );
            }
        }
        VisualEditOp::SetOrigin(p) => {
            tag_scratch.clear();
            let _ = write!(tag_scratch, "\\org({},{})", round2(p.x), round2(p.y));
            upsert_tag_replacing_into(baseline_text, "org", None, tag_scratch, None, out);
        }
        VisualEditOp::RotateZ { abs_deg, delta_deg } => {
            let desired = if is_active {
                *abs_deg
            } else {
                eff.frz + delta_deg
            };
            let deg = solve_transform_target(desired, active_tf.frz, None);
            tag_scratch.clear();
            let _ = write!(tag_scratch, "\\frz{deg}");
            upsert_tag_replacing_into(
                baseline_text,
                "frz",
                Some("fr"),
                tag_scratch,
                rel_window,
                out,
            );
        }
        VisualEditOp::RotateXY {
            abs_x,
            abs_y,
            delta_x,
            delta_y,
        } => {
            let desired_x = if is_active { *abs_x } else { eff.frx + delta_x };
            let desired_y = if is_active { *abs_y } else { eff.fry + delta_y };
            let rx = solve_transform_target(desired_x, active_tf.frx, None);
            let ry = solve_transform_target(desired_y, active_tf.fry, None);
            tag_scratch.clear();
            let _ = write!(tag_scratch, "\\frx{rx}");
            let mut tag2_buf = StackTagBuf::new();
            let _ = write!(tag2_buf, "\\fry{ry}");
            upsert_two_tags_replacing_into(
                baseline_text,
                "frx",
                tag_scratch,
                "fry",
                tag2_buf.as_str(),
                rel_window,
                out,
            );
        }
        VisualEditOp::Scale {
            scale_x,
            scale_y,
            ratio_x,
            ratio_y,
        } => {
            let desired_x = if is_active {
                scale_x.max(1.0)
            } else {
                (eff.fscx * ratio_x).max(1.0)
            };
            let desired_y = if is_active {
                scale_y.max(1.0)
            } else {
                (eff.fscy * ratio_y).max(1.0)
            };
            let sx = solve_transform_target(
                desired_x,
                active_tf.fscx,
                Some(if active_tf.fscx.is_some() { 0.0 } else { 1.0 }),
            );
            let sy = solve_transform_target(
                desired_y,
                active_tf.fscy,
                Some(if active_tf.fscy.is_some() { 0.0 } else { 1.0 }),
            );
            tag_scratch.clear();
            let _ = write!(tag_scratch, "\\fscx{sx}");
            let mut tag2_buf = StackTagBuf::new();
            let _ = write!(tag2_buf, "\\fscy{sy}");
            upsert_two_tags_replacing_into(
                baseline_text,
                "fscx",
                tag_scratch,
                "fscy",
                tag2_buf.as_str(),
                rel_window,
                out,
            );
        }
        VisualEditOp::SetRectClip(rc) => {
            let (ax, bx) = if rc.x1 <= rc.x2 {
                (rc.x1, rc.x2)
            } else {
                (rc.x2, rc.x1)
            };
            let (ay, by) = if rc.y1 <= rc.y2 {
                (rc.y1, rc.y2)
            } else {
                (rc.y2, rc.y1)
            };
            let (tag_name, alt_name, prefix) = if rc.inverted {
                ("iclip", "clip", r"\iclip")
            } else {
                ("clip", "iclip", r"\clip")
            };
            tag_scratch.clear();
            #[allow(clippy::cast_possible_truncation)]
            let _ = write!(
                tag_scratch,
                "{prefix}({},{},{},{})",
                ax.round() as i32,
                ay.round() as i32,
                bx.round() as i32,
                by.round() as i32,
            );
            upsert_tag_replacing_into(
                baseline_text,
                tag_name,
                Some(alt_name),
                tag_scratch,
                rel_window,
                out,
            );
        }
        VisualEditOp::SetVectorClip { tag, inverted } => {
            let (tag_name, alt_name) = if *inverted {
                ("iclip", "clip")
            } else {
                ("clip", "iclip")
            };
            upsert_tag_replacing_into(
                baseline_text,
                tag_name,
                Some(alt_name),
                tag,
                rel_window,
                out,
            );
        }
    }
}

/// Fast zero-allocation vector clip update for a single line (reuses `out` buffer).
pub fn apply_vector_clip_tag_into(
    baseline_text: &str,
    tag_str: &str,
    inverted: bool,
    rel_window: Option<(i64, i64)>,
    out: &mut String,
) {
    let (tag_name, alt_name) = if inverted {
        ("iclip", "clip")
    } else {
        ("clip", "iclip")
    };
    upsert_tag_replacing_into(
        baseline_text,
        tag_name,
        Some(alt_name),
        tag_str,
        rel_window,
        out,
    );
}

/// Builds a single atomic [`EditCommand`] across all `(line_index, baseline_text)` entries.
#[must_use]
pub fn build_visual_edit_command(
    script: &ScriptFile,
    baselines: &[(usize, String)],
    active_index: usize,
    coords: &ScriptCoords,
    video_time_ms: i64,
    op: &VisualEditOp,
) -> Option<EditCommand> {
    let sec = script.events_section()?;
    let mut cmds = Vec::with_capacity(baselines.len());
    let mut tag_scratch = String::with_capacity(64);
    let mut out = String::with_capacity(256);

    for (idx, base_text) in baselines {
        let Some(ev) = sec.get_event(*idx) else {
            continue;
        };
        apply_visual_op_into(
            script,
            ev,
            base_text,
            *idx == active_index,
            coords,
            video_time_ms,
            op,
            &mut tag_scratch,
            &mut out,
        );
        if out != *base_text {
            cmds.push(EditCommand::ModifyEventText {
                index: *idx,
                before: base_text.clone(),
                after: out.clone(),
            });
        }
    }

    match cmds.len() {
        0 => None,
        1 => cmds.pop(),
        _ => Some(EditCommand::Batch(cmds)),
    }
}

fn find_top_level_target_span(
    after_extradata: &str,
    blocks_end: usize,
    tag_name: &str,
    also_remove: Option<&str>,
) -> (Option<(usize, usize)>, bool, usize) {
    let keep_first = matches!(tag_name, "pos" | "move" | "org" | "an");
    let respect_reset = !keep_first && !matches!(tag_name, "clip" | "iclip");
    let mut target_abs: Option<(usize, usize)> = None;
    let mut has_dup = false;
    let mut last_block_start = 0usize;
    for_each_leading_block(after_extradata, blocks_end, |bs, body| {
        last_block_start = bs;
        if keep_first {
            let mut local_first: Option<(usize, usize)> = None;
            let mut local_dup = false;
            scan_first_top_level_span(
                body,
                tag_name,
                also_remove,
                &mut local_first,
                &mut local_dup,
            );
            if let Some((fs, fe)) = local_first {
                if target_abs.is_some() || local_dup {
                    has_dup = true;
                }
                if target_abs.is_none() {
                    target_abs = Some((bs + fs, bs + fe));
                }
            }
        } else {
            let mut local_last: Option<(usize, usize)> = None;
            let mut local_dup = false;
            let saw_reset = scan_last_two_top_level_spans(
                body,
                tag_name,
                also_remove,
                None,
                respect_reset,
                &mut local_last,
                &mut local_dup,
                &mut None,
                &mut false,
            );
            if saw_reset {
                target_abs = None;
                has_dup = false;
            }
            if let Some((ls, le)) = local_last {
                if target_abs.is_some() || local_dup {
                    has_dup = true;
                }
                target_abs = Some((bs + ls, bs + le));
            }
        }
    });
    (target_abs, has_dup, last_block_start)
}

/// Upserts `tag_with_value` (replacing `tag_name` or `also_remove` if present) across all
/// leading contiguous `{...}` blocks, or inside an active `\t(...)` block when `rel_window`
/// matches an animated block containing `tag_name`. Writes directly into `out`.
pub fn upsert_tag_replacing_into(
    src: &str,
    tag_name: &str,
    also_remove: Option<&str>,
    tag_with_value: &str,
    rel_window: Option<(i64, i64)>,
    out: &mut String,
) {
    let tag_name = tag_name.strip_prefix('\\').unwrap_or(tag_name);
    let also_remove = also_remove.map(|alt| alt.strip_prefix('\\').unwrap_or(alt));
    out.clear();
    // Preserve any leading Aegisub `{=<id>}` extradata/fold prefix untouched before editing tags.
    let prefix_len = ass_core::extradata::event_extradata_prefix_len(src);
    let (extradata_prefix, after_extradata) = src.split_at(prefix_len);
    if let Some(blocks_end) = leading_blocks_span_end(after_extradata) {
        out.push_str(extradata_prefix);

        // Frame-accurate `\t(...)` handling across all leading blocks (later block wins).
        if let Some((rel_ms, _dur_ms)) = rel_window {
            let mut active_abs: Option<(usize, usize)> = None;
            for_each_leading_block(after_extradata, blocks_end, |bs, body| {
                if let Some((s, e)) =
                    find_active_transform_tag_span(body, tag_name, also_remove, rel_ms)
                {
                    active_abs = Some((bs + s, bs + e));
                }
            });
            if let Some((abs_s, abs_e)) = active_abs {
                out.push_str(&after_extradata[..abs_s]);
                out.push_str(tag_with_value);
                out.push_str(&after_extradata[abs_e..]);
                return;
            }
        }

        // Top-level tag replacement across all contiguous leading `{...}` blocks:
        // first-wins tags (`pos`, `move`, `org`, `an`) update FIRST occurrence and drop duplicates;
        // other override tags replace LAST occurrence and drop earlier duplicates.
        let (target_abs, has_dup, last_block_start) =
            find_top_level_target_span(after_extradata, blocks_end, tag_name, also_remove);

        for_each_leading_block(after_extradata, blocks_end, |bs, body| {
            let be = bs + body.len();
            let is_last_block = bs == last_block_start;
            let block_open = out.len();
            out.push('{');
            let local_rep = target_abs.and_then(|(ls, le)| {
                (ls >= bs && le <= be).then(|| ((ls - bs, le - bs), tag_with_value))
            });
            if has_dup {
                emit_body_stripping_earlier_and_replacing(
                    body,
                    out,
                    (tag_name, also_remove),
                    local_rep,
                    None,
                    None,
                    &[],
                );
            } else if let Some(((ls, le), rep)) = local_rep {
                out.push_str(&body[..ls]);
                out.push_str(rep);
                out.push_str(&body[le..]);
            } else {
                out.push_str(body);
                if is_last_block && target_abs.is_none() {
                    out.push_str(tag_with_value);
                }
            }
            if out.len() == block_open + 1 {
                out.truncate(block_open);
            } else {
                out.push('}');
            }
        });
        out.push_str(&after_extradata[blocks_end..]);
        return;
    }

    out.push_str(extradata_prefix);
    out.push('{');
    out.push_str(tag_with_value);
    out.push('}');
    out.push_str(after_extradata);
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn upsert_two_tags_replacing_into(
    text: &str,
    tag1: &str,
    tag1_with_value: &str,
    tag2: &str,
    tag2_with_value: &str,
    rel_window: Option<(i64, i64)>,
    out: &mut String,
) {
    let tag1 = tag1.strip_prefix('\\').unwrap_or(tag1);
    let tag2 = tag2.strip_prefix('\\').unwrap_or(tag2);
    out.clear();
    let prefix_len = ass_core::extradata::event_extradata_prefix_len(text);
    let (extradata_prefix, after_extradata) = text.split_at(prefix_len);
    if let Some(blocks_end) = leading_blocks_span_end(after_extradata) {
        out.push_str(extradata_prefix);

        let mut active_1: Option<(usize, usize)> = None;
        let mut active_2: Option<(usize, usize)> = None;
        let mut last1_abs: Option<(usize, usize)> = None;
        let mut last2_abs: Option<(usize, usize)> = None;
        let mut last_block_start = 0usize;

        for_each_leading_block(after_extradata, blocks_end, |bs, body| {
            last_block_start = bs;
            if let Some((rel_ms, _)) = rel_window {
                if let Some((s, e)) = find_active_transform_tag_span(body, tag1, None, rel_ms) {
                    active_1 = Some((bs + s, bs + e));
                }
                if let Some((s, e)) = find_active_transform_tag_span(body, tag2, None, rel_ms) {
                    active_2 = Some((bs + s, bs + e));
                }
            }
            let mut l1 = None;
            let mut d1 = false;
            let mut l2 = None;
            let mut d2 = false;
            let saw_reset = scan_last_two_top_level_spans(
                body,
                tag1,
                None,
                Some(tag2),
                true,
                &mut l1,
                &mut d1,
                &mut l2,
                &mut d2,
            );
            if saw_reset {
                last1_abs = None;
                last2_abs = None;
            }
            if let Some((s, e)) = l1 {
                last1_abs = Some((bs + s, bs + e));
            }
            if let Some((s, e)) = l2 {
                last2_abs = Some((bs + s, bs + e));
            }
        });

        let rep1 = active_1.or(last1_abs);
        let rep2 = active_2.or(last2_abs);

        for_each_leading_block(after_extradata, blocks_end, |bs, body| {
            let be = bs + body.len();
            let is_last_block = bs == last_block_start;
            let block_open = out.len();
            out.push('{');

            let act1_loc =
                active_1.and_then(|(s, e)| (s >= bs && e <= be).then_some((s - bs, e - bs)));
            let act2_loc =
                active_2.and_then(|(s, e)| (s >= bs && e <= be).then_some((s - bs, e - bs)));
            let last1_loc =
                last1_abs.and_then(|(s, e)| (s >= bs && e <= be).then_some((s - bs, e - bs)));
            let last2_loc =
                last2_abs.and_then(|(s, e)| (s >= bs && e <= be).then_some((s - bs, e - bs)));

            let top1 = if active_1.is_some() {
                last1_loc.map(|sp| (sp, &body[sp.0..sp.1]))
            } else {
                last1_loc.map(|sp| (sp, tag1_with_value))
            };
            let top2 = if active_2.is_some() {
                last2_loc.map(|sp| (sp, &body[sp.0..sp.1]))
            } else {
                last2_loc.map(|sp| (sp, tag2_with_value))
            };

            let mut inline_edits: [((usize, usize), &str); 2] = [((0, 0), ""), ((0, 0), "")];
            let mut inline_count = 0usize;
            if let Some(sp1) = act1_loc {
                inline_edits[inline_count] = (sp1, tag1_with_value);
                inline_count += 1;
            }
            if let Some(sp2) = act2_loc {
                inline_edits[inline_count] = (sp2, tag2_with_value);
                inline_count += 1;
            }
            if inline_count == 2 && inline_edits[1].0.0 < inline_edits[0].0.0 {
                inline_edits.swap(0, 1);
            }

            emit_body_stripping_earlier_and_replacing(
                body,
                out,
                (tag1, None),
                top1,
                Some(tag2),
                top2,
                &inline_edits[..inline_count],
            );

            if is_last_block {
                if rep1.is_none() {
                    out.push_str(tag1_with_value);
                }
                if rep2.is_none() {
                    out.push_str(tag2_with_value);
                }
            }
            if out.len() == block_open + 1 {
                out.truncate(block_open);
            } else {
                out.push('}');
            }
        });
        out.push_str(&after_extradata[blocks_end..]);
        return;
    }

    out.push_str(extradata_prefix);
    out.push('{');
    out.push_str(tag1_with_value);
    out.push_str(tag2_with_value);
    out.push('}');
    out.push_str(after_extradata);
}

#[inline]
const fn ssa_to_ass_alignment(ssa: u8) -> Option<u8> {
    match ssa {
        1..=3 => Some(ssa),
        5..=7 => Some(ssa + 2),
        9..=11 => Some(ssa - 5),
        _ => None,
    }
}

#[inline]
fn is_vsfiltermod_rnd_tag(raw: &[u8]) -> bool {
    if raw.len() < 4 || !raw[..3].eq_ignore_ascii_case(b"rnd") {
        return false;
    }
    if matches!(raw[3], b'0'..=b'9' | b'-' | b'+') {
        return true;
    }
    matches!(raw[3], b'x' | b'y' | b'z' | b's') && (raw.len() == 4 || !raw[4].is_ascii_alphabetic())
}

#[inline]
fn tag_raw_matches(raw: &[u8], target: &[u8]) -> bool {
    raw.starts_with(target)
        && (raw.len() == target.len() || !raw[target.len()].is_ascii_alphabetic())
}

#[allow(clippy::too_many_arguments)]
fn scan_first_top_level_span(
    body: &str,
    tag1: &str,
    also1: Option<&str>,
    first1: &mut Option<(usize, usize)>,
    dup1: &mut bool,
) {
    let bytes = body.as_bytes();
    let t1 = tag1.as_bytes();
    let a1 = also1.map(str::as_bytes);
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        if bytes[i] != b'\\' {
            i += 1;
            continue;
        }
        let start = i;
        let j = scan_tag_end(bytes, start);
        let raw = &bytes[start + 1..j];
        if tag_raw_matches(raw, t1) || a1.is_some_and(|alt| tag_raw_matches(raw, alt)) {
            if first1.is_none() {
                *first1 = Some((start, j));
            } else {
                *dup1 = true;
            }
        }
        i = j;
    }
}

#[allow(clippy::too_many_arguments)]
fn scan_last_two_top_level_spans(
    body: &str,
    tag1: &str,
    also1: Option<&str>,
    tag2: Option<&str>,
    respect_reset: bool,
    last1: &mut Option<(usize, usize)>,
    dup1: &mut bool,
    last2: &mut Option<(usize, usize)>,
    dup2: &mut bool,
) -> bool {
    let bytes = body.as_bytes();
    let t1 = tag1.as_bytes();
    let a1 = also1.map(str::as_bytes);
    let t2 = tag2.map(str::as_bytes);
    let len = bytes.len();
    let mut saw_reset = false;
    let mut i = 0usize;
    while i < len {
        if bytes[i] != b'\\' {
            i += 1;
            continue;
        }
        let start = i;
        let j = scan_tag_end(bytes, start);
        let raw = &bytes[start + 1..j];
        if respect_reset && raw.starts_with(b"r") && !is_vsfiltermod_rnd_tag(raw) {
            *last1 = None;
            *dup1 = false;
            *last2 = None;
            *dup2 = false;
            saw_reset = true;
        }
        if tag_raw_matches(raw, t1) || a1.is_some_and(|alt| tag_raw_matches(raw, alt)) {
            if last1.is_some() {
                *dup1 = true;
            }
            *last1 = Some((start, j));
        } else if t2.is_some_and(|alt| tag_raw_matches(raw, alt)) {
            if last2.is_some() {
                *dup2 = true;
            }
            *last2 = Some((start, j));
        }
        i = j;
    }
    saw_reset
}

#[inline]
fn push_span_with_inline_edits(
    body: &str,
    from: usize,
    to: usize,
    inline_edits: &[((usize, usize), &str)],
    out: &mut String,
) {
    if inline_edits.is_empty() {
        out.push_str(&body[from..to]);
        return;
    }
    let mut cursor = from;
    for &((s, e), rep) in inline_edits {
        if s >= cursor && e <= to {
            if s > cursor {
                out.push_str(&body[cursor..s]);
            }
            out.push_str(rep);
            cursor = e;
        }
    }
    if cursor < to {
        out.push_str(&body[cursor..to]);
    }
}

fn emit_body_stripping_earlier_and_replacing(
    body: &str,
    out: &mut String,
    primary_names: (&str, Option<&str>),
    primary_rep: Option<((usize, usize), &str)>,
    secondary_name: Option<&str>,
    secondary_rep: Option<((usize, usize), &str)>,
    inline_edits: &[((usize, usize), &str)],
) {
    let bytes = body.as_bytes();
    let t1 = primary_names.0.as_bytes();
    let a1 = primary_names.1.map(str::as_bytes);
    let t2 = secondary_name.map(str::as_bytes);
    let len = bytes.len();
    let mut copy_from = 0usize;
    let mut i = 0usize;
    while i < len {
        if bytes[i] != b'\\' {
            i += 1;
            continue;
        }
        let start = i;
        let j = scan_tag_end(bytes, start);
        let raw = &bytes[start + 1..j];
        let is_one = tag_raw_matches(raw, t1) || a1.is_some_and(|alt| tag_raw_matches(raw, alt));
        let is_two = !is_one && t2.is_some_and(|alt| tag_raw_matches(raw, alt));
        if is_one || is_two {
            if copy_from < start {
                push_span_with_inline_edits(body, copy_from, start, inline_edits, out);
            }
            if is_one
                && let Some(((ls, le), rep)) = primary_rep
                && (start, j) == (ls, le)
            {
                out.push_str(rep);
            } else if is_two
                && let Some(((ls, le), rep)) = secondary_rep
                && (start, j) == (ls, le)
            {
                out.push_str(rep);
            }
            copy_from = j;
        }
        i = j;
    }
    if copy_from < len {
        push_span_with_inline_edits(body, copy_from, len, inline_edits, out);
    }
}

#[inline]
fn round2(v: f64) -> f64 {
    let r = (v * 100.0).round() / 100.0;
    if r == 0.0 { 0.0 } else { r }
}

fn leading_blocks_span_end(after_extradata: &str) -> Option<usize> {
    let mut pos = 0usize;
    let mut any = false;
    while let Some(rest) = after_extradata[pos..].strip_prefix('{') {
        let Some(close) = rest.find('}') else {
            break;
        };
        any = true;
        pos += 1 + close + 1;
    }
    any.then_some(pos)
}

#[inline]
fn for_each_leading_block<'a>(
    after_extradata: &'a str,
    blocks_end: usize,
    mut f: impl FnMut(usize, &'a str),
) {
    let mut pos = 0usize;
    while pos < blocks_end {
        if let Some(rest) = after_extradata[pos..blocks_end].strip_prefix('{')
            && let Some(close) = rest.find('}')
        {
            f(pos + 1, &rest[..close]);
            pos += 1 + close + 1;
        } else {
            break;
        }
    }
}

fn find_active_transform_tag_span(
    body: &str,
    tag_name: &str,
    also_remove: Option<&str>,
    rel_ms: i64,
) -> Option<(usize, usize)> {
    let mut parsed = ParsedVisualTags::default();
    let mut ignored_reset = None;
    parse_tags_in_body(body, &mut parsed, &mut ignored_reset, true);
    let mut best: Option<(usize, usize)> = None;
    for tb in &parsed.transforms {
        let t1 = tb.t1.unwrap_or(0);
        if rel_ms <= t1 {
            continue;
        }
        let inner = &body[tb.tags_span.0..tb.tags_span.1];
        let span_primary = find_last_top_level_tag_span(inner, tag_name);
        let span_alt = also_remove.and_then(|a| find_last_top_level_tag_span(inner, a));
        let chosen = match (span_primary, span_alt) {
            (Some(a), Some(b)) => Some(if a.1 >= b.1 { a } else { b }),
            (a, b) => a.or(b),
        };
        if let Some((s, e)) = chosen {
            best = Some((tb.tags_span.0 + s, tb.tags_span.0 + e));
        }
    }
    best
}

/// Given `bytes[start] == b'\\'`, returns the end byte index of this override tag inside a `{...}`
/// body. Only `\t(...)` may contain nested `\` override tags inside parentheses (matching Aegisub
/// and libass).
#[inline]
fn scan_tag_end(bytes: &[u8], start: usize) -> usize {
    let len = bytes.len();
    let mut j = start + 1;
    let is_transform =
        bytes.get(j) == Some(&b't') && !bytes.get(j + 1).is_some_and(u8::is_ascii_alphabetic);
    if is_transform {
        let mut parens = 0usize;
        let mut saw_open = false;
        while j < len {
            let c = bytes[j];
            if c == b'(' {
                parens += 1;
                saw_open = true;
            } else if c == b')' {
                if parens > 0 {
                    parens -= 1;
                    if saw_open && parens == 0 {
                        return j + 1;
                    }
                }
            } else if parens == 0 && c == b'\\' {
                break;
            }
            j += 1;
        }
    } else {
        while j < len && bytes[j] != b'\\' {
            j += 1;
        }
    }
    j
}

#[inline]
fn strip_tag_parens<'a>(trimmed_raw: &'a str, name: &str) -> Option<&'a str> {
    trimmed_raw
        .strip_prefix(name)?
        .trim_start()
        .strip_prefix('(')?
        .strip_suffix(')')
}

#[inline]
fn parse_finite_f64(s: &str) -> Option<f64> {
    s.trim().parse::<f64>().ok().filter(|v| v.is_finite())
}

fn find_last_top_level_tag_span(body: &str, name: &str) -> Option<(usize, usize)> {
    let bytes = body.as_bytes();
    let target = name.as_bytes();
    let len = bytes.len();
    let mut last = None;
    let mut i = 0usize;
    while i < len {
        if bytes[i] != b'\\' {
            i += 1;
            continue;
        }
        let start = i;
        let j = scan_tag_end(bytes, start);
        let raw = &bytes[start + 1..j];
        if tag_raw_matches(raw, target) {
            last = Some((start, j));
        }
        i = j;
    }
    last
}

#[allow(clippy::too_many_lines)]
fn parse_tags_in_body<'a>(
    body: &'a str,
    out: &mut ParsedVisualTags,
    reset_style: &mut Option<&'a str>,
    collect_transforms: bool,
) {
    let bytes = body.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        if bytes[i] != b'\\' {
            i += 1;
            continue;
        }
        let start = i;
        let j = scan_tag_end(bytes, start);
        let raw = body[start + 1..j].trim_end();
        if let Some(inner) = strip_tag_parens(raw, "pos") {
            if out.pos.is_none()
                && out.move_tag.is_none()
                && let Some((a, b)) = inner.split_once(',')
                && let (Some(x), Some(y)) = (parse_finite_f64(a), parse_finite_f64(b))
            {
                out.pos = Some(Point2::new(x, y));
            }
        } else if let Some(inner) = strip_tag_parens(raw, "move") {
            if out.pos.is_none() && out.move_tag.is_none() {
                let mut parts = [""; 6];
                let mut n = 0usize;
                let mut overflow = false;
                for p in inner.split(',') {
                    if n < 6 {
                        parts[n] = p.trim();
                        n += 1;
                    } else {
                        overflow = true;
                        break;
                    }
                }
                if !overflow
                    && (n == 4 || n == 6)
                    && let (Some(x1), Some(y1), Some(x2), Some(y2)) = (
                        parse_finite_f64(parts[0]),
                        parse_finite_f64(parts[1]),
                        parse_finite_f64(parts[2]),
                        parse_finite_f64(parts[3]),
                    )
                {
                    let (t1, t2) = if n == 6 {
                        (parts[4].parse::<i64>().ok(), parts[5].parse::<i64>().ok())
                    } else {
                        (None, None)
                    };
                    out.move_tag = Some(MoveSpec {
                        p1: Point2::new(x1, y1),
                        p2: Point2::new(x2, y2),
                        t1,
                        t2,
                    });
                }
            }
        } else if let Some(inner) = strip_tag_parens(raw, "org") {
            if out.org.is_none()
                && let Some((a, b)) = inner.split_once(',')
                && let (Some(x), Some(y)) = (parse_finite_f64(a), parse_finite_f64(b))
            {
                out.org = Some(Point2::new(x, y));
            }
        } else if let Some(val) = raw.strip_prefix("frz") {
            if let Some(v) = parse_finite_f64(val) {
                out.frz = Some(v);
            }
        } else if let Some(val) = raw.strip_prefix("frx") {
            if let Some(v) = parse_finite_f64(val) {
                out.frx = Some(v);
            }
        } else if let Some(val) = raw.strip_prefix("fry") {
            if let Some(v) = parse_finite_f64(val) {
                out.fry = Some(v);
            }
        } else if let Some(val) = raw
            .strip_prefix("fr")
            .filter(|v| !v.starts_with(|c: char| c.is_ascii_alphabetic()))
        {
            if let Some(v) = parse_finite_f64(val) {
                out.frz = Some(v);
            }
        } else if let Some(val) = raw.strip_prefix("fscx") {
            if let Some(v) = parse_finite_f64(val) {
                out.fscx = Some(v);
            }
        } else if let Some(val) = raw.strip_prefix("fscy") {
            if let Some(v) = parse_finite_f64(val) {
                out.fscy = Some(v);
            }
        } else if let Some(val) = raw
            .strip_prefix("an")
            .filter(|v| !v.starts_with(|c: char| c.is_ascii_alphabetic()))
        {
            if out.an.is_none()
                && let Ok(v) = val.trim().parse::<u8>()
                && (1..=9).contains(&v)
            {
                out.an = Some(v);
            }
        } else if let Some(val) = raw
            .strip_prefix('a')
            .filter(|v| !v.starts_with(|c: char| c.is_ascii_alphabetic()))
        {
            if out.an.is_none()
                && let Ok(ssa) = val.trim().parse::<u8>()
                && let Some(v) = ssa_to_ass_alignment(ssa)
            {
                out.an = Some(v);
            }
        } else if raw.starts_with('r') && !is_vsfiltermod_rnd_tag(raw.as_bytes()) {
            out.frz = None;
            out.frx = None;
            out.fry = None;
            out.fscx = None;
            out.fscy = None;
            let val = raw[1..].trim();
            *reset_style = if val.is_empty() {
                None
            } else {
                Some(val.strip_prefix('*').unwrap_or(val))
            };
        } else if let Some(inner) = strip_tag_parens(raw, "clip") {
            parse_clip_payload(inner, false, out);
        } else if let Some(inner) = strip_tag_parens(raw, "iclip") {
            parse_clip_payload(inner, true, out);
        } else if collect_transforms
            && raw.starts_with("t(")
            && raw.ends_with(')')
            && let Some(tb) = parse_transform_block(body, start, start + 1 + raw.len())
        {
            out.transforms.push(tb);
        }
        i = j;
    }
}

fn parse_clip_payload(inner: &str, inverted: bool, out: &mut ParsedVisualTags) {
    let mut parts = [""; 4];
    let mut n = 0usize;
    let mut overflow = false;
    for p in inner.split(',') {
        if n < 4 {
            parts[n] = p.trim();
            n += 1;
        } else {
            overflow = true;
            break;
        }
    }
    if !overflow
        && n == 4
        && let (Some(x1), Some(y1), Some(x2), Some(y2)) = (
            parse_finite_f64(parts[0]),
            parse_finite_f64(parts[1]),
            parse_finite_f64(parts[2]),
            parse_finite_f64(parts[3]),
        )
    {
        out.rect_clip = Some(RectClipSpec {
            x1,
            y1,
            x2,
            y2,
            inverted,
        });
        out.vector_clip = None;
        return;
    }
    if !overflow && n == 4 && parts.iter().all(|p| p.parse::<f64>().is_ok()) {
        // Reject non-finite 4-tuple numeric clip (e.g. `\clip(NaN,0,10,10)`) rather than treating
        // it as a vector clip.
        return;
    }
    if !inner.trim().is_empty() {
        out.vector_clip = Some(VectorClipSpec {
            payload: inner.trim().to_owned(),
            inverted,
        });
        out.rect_clip = None;
    }
}

fn parse_transform_block(body: &str, start: usize, end: usize) -> Option<TransformBlock> {
    // `body[start..end]` is `\t(...)`
    let inner_start = start + 3; // after `\t(`
    let inner_end = end.checked_sub(1)?; // before `)`
    if inner_start > inner_end {
        return None;
    }
    let inner = &body[inner_start..inner_end];
    // Split top-level commas (outside nested parens like `\clip(...)`).
    let mut commas = [0usize; 3];
    let mut comma_count = 0usize;
    let mut parens = 0usize;
    for (idx, b) in inner.bytes().enumerate() {
        if b == b'(' {
            parens += 1;
        } else if b == b')' && parens > 0 {
            parens -= 1;
        } else if parens == 0 && b == b'\\' {
            break;
        } else if parens == 0 && b == b',' && comma_count < 3 {
            commas[comma_count] = idx;
            comma_count += 1;
        }
    }

    let (t1, t2, accel, tags_rel_start) = match comma_count {
        0 => (None, None, 1.0, 0),
        1 => {
            let a = parse_finite_f64(&inner[..commas[0]]).unwrap_or(1.0);
            (None, None, a, commas[0] + 1)
        }
        2 => {
            let t1 = inner[..commas[0]].trim().parse::<i64>().ok();
            let t2 = inner[commas[0] + 1..commas[1]].trim().parse::<i64>().ok();
            (t1, t2, 1.0, commas[1] + 1)
        }
        _ => {
            let t1 = inner[..commas[0]].trim().parse::<i64>().ok();
            let t2 = inner[commas[0] + 1..commas[1]].trim().parse::<i64>().ok();
            let a = parse_finite_f64(&inner[commas[1] + 1..commas[2]]).unwrap_or(1.0);
            (t1, t2, a, commas[2] + 1)
        }
    };

    Some(TransformBlock {
        span: (start, end),
        tags_span: (inner_start + tags_rel_start, inner_end),
        t1,
        t2,
        accel,
    })
}

/// Libass / `VSFilter` virtual camera distance `screen_z` for a given `PlayResY`.
#[inline]
#[must_use]
pub fn libass_screen_z(play_res_y: f64) -> f64 {
    312.5 * (play_res_y.max(1.0) / 200.0)
}

/// ASS perspective override tags produced by [`solve_perspective_quad`], matching
/// `arch.Perspective` / `arch1t3cht/Aegisub`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PerspectiveTags {
    pub pos: Point2,
    pub org: Point2,
    pub frx: f64,
    pub fry: f64,
    pub frz: f64,
    pub fscx: f64,
    pub fscy: f64,
    pub fax: f64,
    pub fay: f64,
}

/// Forward-projects a local point `(lx, ly)` (relative to text center) through the libass /
/// `VSFilter` 3D transform (`fscx`, `fscy`, `fax`, `fay`, `frz`, `fry`, `frx`, `org`, `screen_z`).
#[must_use]
pub fn project_perspective_point(
    tags: &PerspectiveTags,
    lx: f64,
    ly: f64,
    screen_z: f64,
) -> Option<Point2> {
    let sx = tags.fscx / 100.0;
    let sy = tags.fscy / 100.0;
    let x1 = sx * (lx + tags.fax * ly);
    let y1 = sy * (tags.fay * lx + ly);

    let (sin_z, cos_z) = tags.frz.to_radians().sin_cos();
    let xz = x1 * cos_z + y1 * sin_z;
    let yz = -x1 * sin_z + y1 * cos_z;

    let (sin_pitch_y, cos_pitch_y) = tags.fry.to_radians().sin_cos();
    let xy = xz * cos_pitch_y;
    let yy = yz;
    let zy = -xz * sin_pitch_y;

    let (sin_roll_x, cos_roll_x) = tags.frx.to_radians().sin_cos();
    let xx = xy;
    let yx = yy * cos_roll_x - zy * sin_roll_x;
    let zx = yy * sin_roll_x + zy * cos_roll_x;

    let w = screen_z + zx;
    if w.abs() < 1e-6 {
        return None;
    }
    let scale = screen_z / w;
    Some(Point2::new(
        tags.org.x + xx * scale,
        tags.org.y + yx * scale,
    ))
}

/// Validates `[TL, TR, BR, BL]` finiteness and non-collinear convexity (rejecting zero-area,
/// collinear, or self-intersecting bowtie quads).
#[must_use]
pub fn is_valid_perspective_quad(quad: [Point2; 4]) -> bool {
    for p in quad {
        if !p.x.is_finite() || !p.y.is_finite() {
            return false;
        }
    }
    let mut positive: Option<bool> = None;
    for i in 0..4 {
        let p0 = quad[i];
        let p1 = quad[(i + 1) % 4];
        let p2 = quad[(i + 2) % 4];
        let cross = (p1.x - p0.x) * (p2.y - p1.y) - (p1.y - p0.y) * (p2.x - p1.x);
        if !cross.is_finite() || cross.abs() < 1e-4 {
            return false;
        }
        let is_pos = cross > 0.0;
        match positive {
            None => positive = Some(is_pos),
            Some(prev) if prev != is_pos => return false,
            _ => {}
        }
    }
    true
}

/// Solves an 8x8 linear system `A x = b` via Gaussian elimination with partial pivoting.
fn solve_linear_8(mut a: [[f64; 9]; 8]) -> Option<[f64; 8]> {
    for col in 0..8 {
        let mut pivot = col;
        let mut max_val = a[col][col].abs();
        for (row, r_vals) in a.iter().enumerate().skip(col + 1) {
            let v = r_vals[col].abs();
            if v > max_val {
                max_val = v;
                pivot = row;
            }
        }
        if !max_val.is_finite() || max_val < 1e-12 {
            return None;
        }
        if pivot != col {
            a.swap(col, pivot);
        }
        let diag = a[col][col];
        for entry in &mut a[col][col..=8] {
            *entry /= diag;
        }
        for row in 0..8 {
            if row == col {
                continue;
            }
            let factor = a[row][col];
            if factor.abs() < 1e-15 {
                continue;
            }
            let pivot_row = a[col];
            for c in col..=8 {
                a[row][c] -= factor * pivot_row[c];
            }
        }
    }
    let mut x = [0.0; 8];
    for (i, row) in a.iter().enumerate() {
        let val = row[8];
        if !val.is_finite() {
            return None;
        }
        x[i] = val;
    }
    Some(x)
}

/// Solves for the ASS 3D perspective tags (`\pos`, `\org`, `\frx`, `\fry`, `\frz`, `\fscx`,
/// `\fscy`, `\fax`, `\fay`) that map the local rectangle `[-half_w, half_w] x [-half_h, half_h]`
/// onto the 4 screen/script quad corners `[TL, TR, BR, BL]` under libass projection
/// (`screen_z = libass_screen_z(play_res_y)`), matching `arch.Perspective` / `arch1t3cht/Aegisub`.
#[must_use]
pub fn solve_perspective_quad(
    quad: [Point2; 4],
    half_w: f64,
    half_h: f64,
    play_res_y: f64,
) -> Option<PerspectiveTags> {
    if !half_w.is_finite() || !half_h.is_finite() || half_w <= 0.0 || half_h <= 0.0 {
        return None;
    }
    if !is_valid_perspective_quad(quad) {
        return None;
    }
    let hw = half_w.max(1.0);
    let hh = half_h.max(1.0);
    let src = [
        Point2::new(-hw, -hh),
        Point2::new(hw, -hh),
        Point2::new(hw, hh),
        Point2::new(-hw, hh),
    ];

    // Planar homography H (H[2][2] = 1):
    //   x' = (h0*x + h1*y + h2) / (h6*x + h7*y + 1)
    //   y' = (h3*x + h4*y + h5) / (h6*x + h7*y + 1)
    let mut m = [[0.0_f64; 9]; 8];
    for i in 0..4 {
        let sx = src[i].x;
        let sy = src[i].y;
        let dx = quad[i].x;
        let dy = quad[i].y;
        m[2 * i] = [sx, sy, 1.0, 0.0, 0.0, 0.0, -dx * sx, -dx * sy, dx];
        m[2 * i + 1] = [0.0, 0.0, 0.0, sx, sy, 1.0, -dy * sx, -dy * sy, dy];
    }
    let h = solve_linear_8(m)?;
    // Ensure every quad corner stays in front of the camera singularity (w > 0).
    for corner in src {
        let w = h[6] * corner.x + h[7] * corner.y + 1.0;
        if !w.is_finite() || w <= 1e-5 {
            return None;
        }
    }
    let screen_z = libass_screen_z(play_res_y);

    // Center (0, 0) maps directly to (h[2], h[5]) = org = pos.
    let ox = h[2];
    let oy = h[5];
    if !ox.is_finite() || !oy.is_finite() {
        return None;
    }

    // 3D basis vectors of the projected plane shifted to origin (ox, oy, 0).
    let u = [h[0] - ox * h[6], h[3] - oy * h[6], screen_z * h[6]];
    let v = [h[1] - ox * h[7], h[4] - oy * h[7], screen_z * h[7]];

    // Keep true oriented normal `u x v` (without forcing `nz >= 0`) so both CW and
    // flipped CCW quads yield strictly positive `fscx > 0` and `fscy > 0`.
    let mut nx = u[1] * v[2] - u[2] * v[1];
    let mut ny = u[2] * v[0] - u[0] * v[2];
    let mut nz = u[0] * v[1] - u[1] * v[0];
    let nlen = (nx * nx + ny * ny + nz * nz).sqrt();
    if !nlen.is_finite() || nlen < 1e-12 {
        return None;
    }
    nx /= nlen;
    ny /= nlen;
    nz /= nlen;

    // Decompose n = Rx(frx) * Ry(fry) * (0, 0, 1) = (sin(ry), -sin(rx)*cos(ry), cos(rx)*cos(ry)).
    let yaw_y = nx.clamp(-1.0, 1.0).asin();
    let pitch_x = (-ny).atan2(nz);

    // Un-rotate u and v by Ry(-fry) * Rx(-frx) into the z = 0 plane.
    let (sin_pitch, cos_pitch) = pitch_x.sin_cos();
    let (sin_yaw, cos_yaw) = yaw_y.sin_cos();
    let unrot = |w: [f64; 3]| -> (f64, f64) {
        let x1 = w[0];
        let y1 = w[1] * cos_pitch + w[2] * sin_pitch;
        let z1 = -w[1] * sin_pitch + w[2] * cos_pitch;
        let x2 = x1 * cos_yaw - z1 * sin_yaw;
        (x2, y1)
    };
    let (ux, uy) = unrot(u);
    let (vx, vy) = unrot(v);

    // Decompose [[ux, vx], [uy, vy]] = Rz(frz) * [[sx, sx*fax], [0, sy]].
    let sx = ux.hypot(uy);
    if !sx.is_finite() || sx < 1e-6 {
        return None;
    }
    let roll_z = (-uy).atan2(ux);
    let (sin_roll, cos_roll) = roll_z.sin_cos();
    let shear_x = vx * cos_roll - vy * sin_roll;
    let sy = vx * sin_roll + vy * cos_roll;
    if !sy.is_finite() || sy <= 1e-6 {
        return None;
    }
    let fax = shear_x / sx;
    if !fax.is_finite() {
        return None;
    }

    let clean = |v: f64| if v.abs() < 1e-4 { 0.0 } else { v };
    let tags = PerspectiveTags {
        pos: Point2::new(ox, oy),
        org: Point2::new(ox, oy),
        frx: clean(pitch_x.to_degrees()),
        fry: clean(yaw_y.to_degrees()),
        frz: clean(roll_z.to_degrees()),
        fscx: sx * 100.0,
        fscy: sy * 100.0,
        fax: clean(fax),
        fay: 0.0,
    };
    if !(tags.frx.is_finite()
        && tags.fry.is_finite()
        && tags.frz.is_finite()
        && tags.fscx.is_finite()
        && tags.fscy.is_finite()
        && tags.fax.is_finite())
    {
        return None;
    }
    Some(tags)
}

/// Writes all ASS override tags from `tags` (`\pos`, `\org`, `\frz`, `\fry`, `\frx`, `\fscx`,
/// `\fscy`, `\fax`, `\fay`) into `out`, reusing caller scratch buffers.
pub fn apply_perspective_tags_into(
    base_text: &str,
    tags: &PerspectiveTags,
    tag_buf: &mut String,
    scratch: &mut String,
    out: &mut String,
) {
    out.clear();
    out.push_str(base_text);

    let mut apply_one = |name: &str, alt: Option<&str>, formatted: &str| {
        scratch.clear();
        upsert_tag_replacing_into(out, name, alt, formatted, None, scratch);
        std::mem::swap(out, scratch);
    };

    tag_buf.clear();
    let _ = write!(tag_buf, r"\pos({:.2},{:.2})", tags.pos.x, tags.pos.y);
    apply_one("pos", Some("move"), tag_buf);

    tag_buf.clear();
    let _ = write!(tag_buf, r"\org({:.2},{:.2})", tags.org.x, tags.org.y);
    apply_one("org", None, tag_buf);

    tag_buf.clear();
    let _ = write!(tag_buf, r"\frz{:.2}", tags.frz);
    apply_one("frz", Some("fr"), tag_buf);

    tag_buf.clear();
    let _ = write!(tag_buf, r"\fry{:.2}", tags.fry);
    apply_one("fry", None, tag_buf);

    tag_buf.clear();
    let _ = write!(tag_buf, r"\frx{:.2}", tags.frx);
    apply_one("frx", None, tag_buf);

    tag_buf.clear();
    let _ = write!(tag_buf, r"\fscx{:.2}", tags.fscx);
    apply_one("fscx", None, tag_buf);

    tag_buf.clear();
    let _ = write!(tag_buf, r"\fscy{:.2}", tags.fscy);
    apply_one("fscy", None, tag_buf);

    tag_buf.clear();
    let _ = write!(tag_buf, r"\fax{:.4}", tags.fax);
    apply_one("fax", None, tag_buf);

    tag_buf.clear();
    let _ = write!(tag_buf, r"\fay{:.4}", tags.fay);
    apply_one("fay", None, tag_buf);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ass_core::{AssTime, parse_ass};

    fn sample_script(line: &str) -> ScriptFile {
        let src = format!(
            "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n\
             [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
             Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
             [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
             Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,{line}\n"
        );
        parse_ass(&src).value
    }

    #[test]
    fn move_and_transform_are_frame_accurate() {
        let script = sample_script(r"{\move(100,200,500,600,0,1000)\frz0\t(0,1000,\frz90)}Hi");
        let ev = script.events_section().unwrap().get_event(0).unwrap();
        let coords = ScriptCoords::from_script(&script, 1920.0, 1080.0, 16.0 / 9.0);

        // At line start (1000 ms) -> rel = 0
        let s0 = evaluate_visual_state(&script, ev, &coords, 1000);
        assert!((s0.pos.x - 100.0).abs() < 1e-6);
        assert!((s0.frz - 0.0).abs() < 1e-6);

        // At midpoint (1500 ms) -> rel = 500 -> halfway
        let s1 = evaluate_visual_state(&script, ev, &coords, 1500);
        assert!((s1.pos.x - 300.0).abs() < 1e-6);
        assert!((s1.pos.y - 400.0).abs() < 1e-6);
        assert!((s1.frz - 45.0).abs() < 1e-6);

        // Editing `\frz` at rel=800 updates the `\t(..., \frz...)` target, not the base tag.
        let mut tag = String::new();
        let mut out = String::new();
        apply_visual_op_into(
            &script,
            ev,
            ev.text(),
            true,
            &coords,
            1800,
            &VisualEditOp::RotateZ {
                abs_deg: 120.0,
                delta_deg: 0.0,
            },
            &mut tag,
            &mut out,
        );
        // Editing `\frz` at rel=800 updates `\t(..., \frz...)` inverting factor f=0.8 so
        // evaluating at rel=800 yields the dragged 120 deg (`0 + (120 - 0) / 0.8 = 150`).
        assert_eq!(
            out,
            r"{\move(100,200,500,600,0,1000)\frz0\t(0,1000,\frz150)}Hi"
        );
        let after = evaluate_visual_state_with_text(&script, ev, &out, &coords, 1800);
        assert!((after.frz - 120.0).abs() < 1e-3);

        // Editing `\frz` at rel=0 updates the base `\frz` tag.
        apply_visual_op_into(
            &script,
            ev,
            ev.text(),
            true,
            &coords,
            1000,
            &VisualEditOp::RotateZ {
                abs_deg: 15.0,
                delta_deg: 0.0,
            },
            &mut tag,
            &mut out,
        );
        assert_eq!(
            out,
            r"{\move(100,200,500,600,0,1000)\frz15\t(0,1000,\frz90)}Hi"
        );
    }

    #[test]
    fn playres_mismatch_and_anamorphic_roundtrip() {
        // 720x480 DVD stretched to 16:9 anamorphic with PlayRes 1920x1080
        let coords = ScriptCoords {
            play_res_x: 1920.0,
            play_res_y: 1080.0,
            video_w: 720.0,
            video_h: 480.0,
            display_aspect: 16.0 / 9.0,
        };
        assert!((coords.pixel_aspect_ratio() - (16.0 / 9.0) / 1.5).abs() < 1e-6);
        let rect = coords.fit_display_rect(0.0, 0.0, 640.0, 480.0);
        assert!((rect.2 / rect.3 - 16.0 / 9.0).abs() < 1e-6);

        let pt = Point2::new(960.0, 540.0);
        let scr = coords.script_to_screen(rect, pt);
        let back = coords.screen_to_script(rect, scr);
        assert!((back.x - pt.x).abs() < 1e-6 && (back.y - pt.y).abs() < 1e-6);

        // Video px mapping scales by video_w/play_res_x
        let vpx = coords.script_to_video_px(pt);
        assert!((vpx.x - 360.0).abs() < 1e-6 && (vpx.y - 240.0).abs() < 1e-6);
    }

    #[test]
    fn clip_and_iclip_replace_each_other_cleanly() {
        let mut out = String::new();
        upsert_tag_replacing_into(
            r"{\clip(10,20,30,40)}Hi",
            "iclip",
            Some("clip"),
            r"\iclip(10,20,30,40)",
            None,
            &mut out,
        );
        assert_eq!(out, r"{\iclip(10,20,30,40)}Hi");

        let ev = AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(200), r"{\pos(10,20)}A");
        assert_eq!(
            parse_visual_tags(ev.text()).pos,
            Some(Point2::new(10.0, 20.0))
        );
    }

    #[test]
    fn perspective_quad_known_values_and_3d_roundtrip() {
        let play_res_y = 1080.0;
        let screen_z = libass_screen_z(play_res_y);
        let hw = 200.0;
        let hh = 100.0;

        // 1. Identity rectangle centered at (960, 540).
        let id_quad = [
            Point2::new(760.0, 440.0),
            Point2::new(1160.0, 440.0),
            Point2::new(1160.0, 640.0),
            Point2::new(760.0, 640.0),
        ];
        let id = solve_perspective_quad(id_quad, hw, hh, play_res_y).expect("identity solve");
        assert!((id.pos.x - 960.0).abs() < 1e-4 && (id.pos.y - 540.0).abs() < 1e-4);
        assert!((id.fscx - 100.0).abs() < 1e-4 && (id.fscy - 100.0).abs() < 1e-4);
        assert!(id.frx.abs() < 1e-4 && id.fry.abs() < 1e-4 && id.frz.abs() < 1e-4);
        assert!(id.fax.abs() < 1e-4 && id.fay.abs() < 1e-4);

        // 2. Pure 2x X / 1.5x Y scale.
        let sc_quad = [
            Point2::new(960.0 - 400.0, 540.0 - 150.0),
            Point2::new(960.0 + 400.0, 540.0 - 150.0),
            Point2::new(960.0 + 400.0, 540.0 + 150.0),
            Point2::new(960.0 - 400.0, 540.0 + 150.0),
        ];
        let sc = solve_perspective_quad(sc_quad, hw, hh, play_res_y).expect("scale solve");
        assert!((sc.fscx - 200.0).abs() < 1e-3 && (sc.fscy - 150.0).abs() < 1e-3);
        assert!(sc.frx.abs() < 1e-3 && sc.fry.abs() < 1e-3 && sc.frz.abs() < 1e-3);

        // 3. 3D tilted perspective trapezoid with non-zero frx, fry, frz, fax.
        let trap_quad = [
            Point2::new(740.0, 380.0),
            Point2::new(1120.0, 410.0),
            Point2::new(1240.0, 690.0),
            Point2::new(680.0, 640.0),
        ];
        let solved = solve_perspective_quad(trap_quad, hw, hh, play_res_y).expect("3d solve");
        assert!(
            solved.frx.abs() > 1.0,
            "expected non-zero frx, got {}",
            solved.frx
        );
        let local_corners = [(-hw, -hh), (hw, -hh), (hw, hh), (-hw, hh)];
        for (i, &(lx, ly)) in local_corners.iter().enumerate() {
            let proj = project_perspective_point(&solved, lx, ly, screen_z).expect("project");
            assert!(
                (proj.x - trap_quad[i].x).abs() < 1e-3 && (proj.y - trap_quad[i].y).abs() < 1e-3,
                "corner {i} mismatch: got ({:.4}, {:.4}), want ({:.4}, {:.4})",
                proj.x,
                proj.y,
                trap_quad[i].x,
                trap_quad[i].y
            );
        }

        // 4. Tag serialization produces all expected ASS perspective tags cleanly.
        let mut tag_buf = String::new();
        let mut scratch = String::new();
        let mut out = String::new();
        apply_perspective_tags_into("Sign", &solved, &mut tag_buf, &mut scratch, &mut out);
        for needle in [
            r"\pos(", r"\org(", r"\frx", r"\fry", r"\frz", r"\fscx", r"\fscy", r"\fax", r"\fay",
        ] {
            assert!(out.contains(needle), "missing {needle} in {out}");
        }
        assert!(out.ends_with("}Sign"), "unexpected tail: {out}");
    }

    #[test]
    fn visual_rotation_leaves_inverted_transform_intact_before_t1() {
        let script = ass_core::ScriptFile::new_default();
        let coords = ScriptCoords::from_script(&script, 1920.0, 1080.0, 16.0 / 9.0);
        let ev = ass_core::AssEvent::dialogue(
            ass_core::AssTime::ZERO,
            ass_core::AssTime::from_cs(200),
            r"{\frz10\t(1000,500,\frz90)}Hi",
        );
        let mut scratch = String::new();
        let mut out = String::new();
        apply_visual_op_into(
            &script,
            &ev,
            ev.text(),
            true,
            &coords,
            700,
            &VisualEditOp::RotateZ {
                abs_deg: 45.0,
                delta_deg: 0.0,
            },
            &mut scratch,
            &mut out,
        );
        assert_eq!(out, r"{\frz45\t(1000,500,\frz90)}Hi");

        // After `t1` (`1200 > 1000`), `TransformBlock::factor_at` evaluates to `1.0`, so `\t` updates.
        apply_visual_op_into(
            &script,
            &ev,
            ev.text(),
            true,
            &coords,
            1200,
            &VisualEditOp::RotateZ {
                abs_deg: 45.0,
                delta_deg: 0.0,
            },
            &mut scratch,
            &mut out,
        );
        assert_eq!(out, r"{\frz10\t(1000,500,\frz45)}Hi");
    }

    #[test]
    fn h12_h25_duplicate_top_level_tags_strip_earlier_and_rotate_xy_scale_fused() {
        let script = ass_core::ScriptFile::new_default();
        let coords = ScriptCoords::from_script(&script, 1920.0, 1080.0, 16.0 / 9.0);
        let ev = ass_core::AssEvent::dialogue(
            ass_core::AssTime::ZERO,
            ass_core::AssTime::from_cs(200),
            r"{\frz10\frz20}Hi",
        );
        let mut scratch = String::new();
        let mut out = String::new();
        apply_visual_op_into(
            &script,
            &ev,
            ev.text(),
            true,
            &coords,
            0,
            &VisualEditOp::RotateZ {
                abs_deg: 45.0,
                delta_deg: 0.0,
            },
            &mut scratch,
            &mut out,
        );
        assert_eq!(out, r"{\frz45}Hi");
        let st = evaluate_visual_state(
            &script,
            &ass_core::AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(200), out.clone()),
            &coords,
            0,
        );
        assert!((st.frz - 45.0).abs() < 1e-6);

        let dup_scale = ass_core::AssEvent::dialogue(
            ass_core::AssTime::ZERO,
            ass_core::AssTime::from_cs(200),
            r"{\fscx80\fscy80\fscx90}Hi",
        );
        apply_visual_op_into(
            &script,
            &dup_scale,
            dup_scale.text(),
            true,
            &coords,
            0,
            &VisualEditOp::Scale {
                scale_x: 150.0,
                scale_y: 120.0,
                ratio_x: 1.0,
                ratio_y: 1.0,
            },
            &mut scratch,
            &mut out,
        );
        assert_eq!(out, r"{\fscy120\fscx150}Hi");
    }

    #[test]
    fn w14_round2_no_neg_zero_transform_later_alt_and_two_tag_dedup_with_transform() {
        assert_eq!(round2(-0.001).to_bits(), 0.0_f64.to_bits());
        assert_eq!(round2(-0.0).to_bits(), 0.0_f64.to_bits());

        // When both `tag_name` (`\frz`) and `also_remove` (`\fr`) appear inside `\t`, pick whichever
        // occurs later (`\fr10`), since libass evaluates tags left-to-right.
        let body = r"\frz0\t(0,500,\frz45\fr10)";
        let span = find_active_transform_tag_span(body, "frz", Some("fr"), 250).expect("active");
        assert_eq!(&body[span.0..span.1], r"\fr10");

        // Earlier duplicate top-level `\fscx`/`\fscy` must still be stripped even when an active
        // `\t(...)` transform is also being edited in `upsert_two_tags_replacing_into`.
        let mut out = String::new();
        upsert_two_tags_replacing_into(
            r"{\fscx50\fscx80\t(0,500,\fscx100\fscy100)\fscy50\fscy80}Hi",
            "fscx",
            r"\fscx140",
            "fscy",
            r"\fscy120",
            Some((250, 500)),
            &mut out,
        );
        assert_eq!(out, r"{\fscx80\t(0,500,\fscx140\fscy120)\fscy80}Hi");
    }

    #[test]
    fn w14_p1_73_83_and_p2_163_165_eyedropper_slash_bowtie_flipped_and_move_overflow() {
        // #73: leading backslash in tag_name (`r"\1c"`, `r"\c"`) normalizes and replaces cleanly.
        let mut out = String::new();
        upsert_tag_replacing_into(
            r"{\pos(10,20)\1c&HFF0000&}Hi",
            r"\1c",
            Some(r"\c"),
            r"\1c&H00FF00&",
            None,
            &mut out,
        );
        assert_eq!(out, r"{\pos(10,20)\1c&H00FF00&}Hi");
        assert_eq!(out.matches(r"\1c").count(), 1);

        // #163: bowtie (self-intersecting) and non-finite half dimensions return None cleanly.
        let bowtie = [
            Point2::new(0.0, 0.0),
            Point2::new(100.0, 100.0),
            Point2::new(100.0, 0.0),
            Point2::new(0.0, 100.0),
        ];
        assert!(solve_perspective_quad(bowtie, 50.0, 50.0, 1080.0).is_none());
        assert!(solve_perspective_quad(bowtie, 0.0, 50.0, 1080.0).is_none());

        // #83: vertically flipped quad solves with positive fscx/fscy and exact 4-corner roundtrip.
        let vflip = [
            Point2::new(860.0, 590.0),
            Point2::new(1060.0, 590.0),
            Point2::new(1060.0, 490.0),
            Point2::new(860.0, 490.0),
        ];
        let vtags = solve_perspective_quad(vflip, 100.0, 50.0, 1080.0).expect("vflip");
        assert!(vtags.fscx > 0.0 && vtags.fscy > 0.0, "{vtags:?}");
        let sz = libass_screen_z(1080.0);
        for (i, &(lx, ly)) in [
            (-100.0, -50.0),
            (100.0, -50.0),
            (100.0, 50.0),
            (-100.0, 50.0),
        ]
        .iter()
        .enumerate()
        {
            let p = project_perspective_point(&vtags, lx, ly, sz).expect("proj");
            assert!((p.x - vflip[i].x).abs() < 1e-3 && (p.y - vflip[i].y).abs() < 1e-3);
        }

        // #165: MoveSpec & TransformBlock avoid signed i64 overflow on extreme [i64::MIN, i64::MAX].
        let mv = MoveSpec {
            p1: Point2::new(0.0, 0.0),
            p2: Point2::new(100.0, 200.0),
            t1: Some(i64::MIN),
            t2: Some(i64::MAX),
        };
        let pos = mv.position_at(0, 0, 1000);
        assert!(pos.x.is_finite() && (pos.x - 50.0).abs() < 1e-6);
        let tb = TransformBlock {
            span: (0, 1),
            tags_span: (0, 1),
            t1: Some(i64::MIN),
            t2: Some(i64::MAX),
            accel: 1.0,
        };
        let f = tb.factor_at(0, 1000);
        assert!(f.is_finite() && (f - 0.5).abs() < 1e-6);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn transform_drag_inverts_factor_for_rotate_z_rotate_xy_and_scale_with_and_without_accel() {
        let script = ScriptFile::new_default();
        let coords = ScriptCoords::default();
        let mut tag = String::new();
        let mut out = String::new();

        // 1. RotateZ at midpoint f=0.5: base 45 deg, desired 50 deg -> target 55 deg -> eval 50 deg.
        let ev_z = AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            r"{\frz45\t(0,1000,\frz90)}Z",
        );
        apply_visual_op_into(
            &script,
            &ev_z,
            ev_z.text(),
            true,
            &coords,
            500,
            &VisualEditOp::RotateZ {
                abs_deg: 50.0,
                delta_deg: 0.0,
            },
            &mut tag,
            &mut out,
        );
        assert_eq!(out, r"{\frz45\t(0,1000,\frz55)}Z");
        let st_z = evaluate_visual_state_with_text(&script, &ev_z, &out, &coords, 500);
        assert!((st_z.frz - 50.0).abs() < 1e-3, "got {}", st_z.frz);

        // 2. RotateZ with accel=2.0 at midpoint (u=0.5 -> f=0.25): base 0, desired 20 -> target 80.
        let ev_acc = AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            r"{\frz0\t(0,1000,2,\frz40)}Zacc",
        );
        apply_visual_op_into(
            &script,
            &ev_acc,
            ev_acc.text(),
            true,
            &coords,
            500,
            &VisualEditOp::RotateZ {
                abs_deg: 20.0,
                delta_deg: 0.0,
            },
            &mut tag,
            &mut out,
        );
        assert_eq!(out, r"{\frz0\t(0,1000,2,\frz80)}Zacc");
        let st_acc = evaluate_visual_state_with_text(&script, &ev_acc, &out, &coords, 500);
        assert!((st_acc.frz - 20.0).abs() < 1e-3, "got {}", st_acc.frz);

        // 3. RotateXY inside \t with accel=2.0 (f=0.25) & mixed top-level/transform delta (is_active=false).
        let ev_xy = AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            r"{\frx10\fry20\t(0,1000,2,\frx50\fry60)}XY",
        );
        apply_visual_op_into(
            &script,
            &ev_xy,
            ev_xy.text(),
            true,
            &coords,
            500,
            &VisualEditOp::RotateXY {
                abs_x: 25.0,
                abs_y: 40.0,
                delta_x: 0.0,
                delta_y: 0.0,
            },
            &mut tag,
            &mut out,
        );
        assert_eq!(out, r"{\frx10\fry20\t(0,1000,2,\frx70\fry100)}XY");
        let st_xy = evaluate_visual_state_with_text(&script, &ev_xy, &out, &coords, 500);
        assert!((st_xy.frx - 25.0).abs() < 1e-3);
        assert!((st_xy.fry - 40.0).abs() < 1e-3);

        // 4. Scale inside \t(0,1000, ...) linear (f=0.5) & non-linear accel=0.5 (f=sqrt(0.5)).
        let ev_sc = AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            r"{\fscx100\fscy100\t(0,1000,\fscx150\fscy200)}S",
        );
        apply_visual_op_into(
            &script,
            &ev_sc,
            ev_sc.text(),
            true,
            &coords,
            500,
            &VisualEditOp::Scale {
                scale_x: 130.0,
                scale_y: 180.0,
                ratio_x: 1.0,
                ratio_y: 1.0,
            },
            &mut tag,
            &mut out,
        );
        assert_eq!(out, r"{\fscx100\fscy100\t(0,1000,\fscx160\fscy260)}S");
        let st_sc = evaluate_visual_state_with_text(&script, &ev_sc, &out, &coords, 500);
        assert!((st_sc.fscx - 130.0).abs() < 1e-3);
        assert!((st_sc.fscy - 180.0).abs() < 1e-3);

        // Scale with accel=0.5 at rel=250 (u=0.25 -> f=0.5), multi-select ratio (is_active=false).
        let ev_sc_acc = AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            r"{\fscx100\fscy100\t(0,1000,0.5,\fscx200\fscy140)}Sacc",
        );
        // At t=250, eff.fscx = 150, eff.fscy = 120. Ratio 1.1 -> desired = (165, 132).
        // Solved targets at f=0.5: 100 + (165-100)/0.5 = 230, 100 + (132-100)/0.5 = 164.
        apply_visual_op_into(
            &script,
            &ev_sc_acc,
            ev_sc_acc.text(),
            false,
            &coords,
            250,
            &VisualEditOp::Scale {
                scale_x: 0.0,
                scale_y: 0.0,
                ratio_x: 1.1,
                ratio_y: 1.1,
            },
            &mut tag,
            &mut out,
        );
        assert_eq!(
            out,
            r"{\fscx100\fscy100\t(0,1000,0.5,\fscx230\fscy164)}Sacc"
        );
        let st_sc_acc = evaluate_visual_state_with_text(&script, &ev_sc_acc, &out, &coords, 250);
        assert!((st_sc_acc.fscx - 165.0).abs() < 1e-3);
        assert!((st_sc_acc.fscy - 132.0).abs() < 1e-3);

        // 5. Tiny positive factor guard (u = 1e-3, accel = 10 -> f = 1e-30) never yields Inf/NaN.
        let ev_tiny = AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            r"{\frz0\t(0,1000,10,\frz90)}Tiny",
        );
        apply_visual_op_into(
            &script,
            &ev_tiny,
            ev_tiny.text(),
            true,
            &coords,
            1,
            &VisualEditOp::RotateZ {
                abs_deg: 10.0,
                delta_deg: 0.0,
            },
            &mut tag,
            &mut out,
        );
        assert!(!out.contains("inf") && !out.contains("NaN"), "{out}");
    }

    #[test]
    fn visual_tags_parse_evaluate_and_update_across_multiple_leading_override_blocks() {
        let script = ScriptFile::new_default();
        let coords = ScriptCoords::from_script(&script, 1280.0, 720.0, 1280.0 / 720.0);
        let ev = AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            r"{\k100}{\frz45\pos(100,200)}text",
        );

        let parsed = parse_visual_tags(ev.text());
        assert_eq!(parsed.frz, Some(45.0));
        assert_eq!(parsed.pos, Some(Point2::new(100.0, 200.0)));

        let mut tag = String::new();
        let mut out = String::new();
        apply_visual_op_into(
            &script,
            &ev,
            ev.text(),
            true,
            &coords,
            0,
            &VisualEditOp::SetPos(Point2::new(320.0, 440.0)),
            &mut tag,
            &mut out,
        );
        assert_eq!(out, r"{\k100}{\frz45\pos(320,440)}text");

        let after_pos = out.clone();
        apply_visual_op_into(
            &script,
            &ev,
            &after_pos,
            true,
            &coords,
            0,
            &VisualEditOp::RotateZ {
                abs_deg: 90.0,
                delta_deg: 0.0,
            },
            &mut tag,
            &mut out,
        );
        assert_eq!(out, r"{\k100}{\frz90\pos(320,440)}text");
    }

    #[test]
    fn opus_44_first_wins_pos_move_org_an_legacy_a_and_r_resets() {
        let script = ScriptFile::new_default();
        let coords = ScriptCoords::from_script(&script, 1920.0, 1080.0, 16.0 / 9.0);

        // 1. `\pos` before `\move`: `\pos` wins cleanly over later `\move`.
        let ev1 = AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(200),
            r"{\pos(100,200)}{\move(300,400,500,600)}Sign",
        );
        let st1 = evaluate_visual_state(&script, &ev1, &coords, 1000);
        assert_eq!(st1.pos, Point2::new(100.0, 200.0));
        assert!(st1.move_tag.is_none());

        // Rewriting `\pos` on conflicting `\pos`+`\move` keeps the first tag updated and strips dup.
        let mut out = String::new();
        upsert_tag_replacing_into(
            ev1.text(),
            "pos",
            Some("move"),
            r"\pos(120,220)",
            None,
            &mut out,
        );
        assert_eq!(out, r"{\pos(120,220)}Sign");

        // 2. Legacy `\a6` (top-center == \an8) and first-wins `\org` / `\an` + `\r` reset.
        let ev2 = AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(200),
            r"{\a6\an1\org(11,22)\org(99,88)\frz45\rndx5\r\fscx150}Sign",
        );
        let tags2 = parse_visual_tags(ev2.text());
        assert_eq!(tags2.an, Some(8));
        assert_eq!(tags2.org, Some(Point2::new(11.0, 22.0)));
        assert_eq!(tags2.frz, None);
        assert_eq!(tags2.fscx, Some(150.0));
    }
}
