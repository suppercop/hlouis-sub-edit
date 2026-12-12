//! Pure geometry and tag-edit engine for Aegisub 3.5.1 visual typesetting tools
//! (`src/visual_tool_drag.cpp`, `src/visual_tool_rotatez.cpp`, `src/visual_tool_rotatexy.cpp`,
//! `src/visual_tool_scale.cpp`, `src/visual_tool_clip.cpp`, `src/visual_tool_vector_clip.cpp`,
//! `src/visual_tool_cross.cpp`).
//!
//! Produces feature handles, hit-test results, and merged atomic [`ass_core::EditCommand`]s
//! (one command per drag, supporting multi-line selection drags).

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod motion_data;
pub mod perspective;
pub mod sign_tracker;
pub mod vector_clip;

use ass_core::{AssEvent, EditCommand};
pub use motion_data::{
    MotionApplyOptions, MotionDataFormat, MotionKeyframe, ParsedMotionData,
    apply_motion_data_to_script, export_after_effects_keyframe_data, parse_motion_data,
};
pub use perspective::{
    PerspectiveTags, PlanarHomography, apply_perspective_tags_into,
    constrain_perspective_corner_drag, decompose_homography_to_ass, is_valid_perspective_quad,
    libass_screen_z, project_perspective_point, rotate_quad_around_center, solve_perspective_quad,
    solve_planar_homography,
};
pub use sign_tracker::{
    FrameConfidence, SignExportConfig, SignMaskConfig, SignTrackConfig, SignTrackExportReport,
    SignTrackerSession, TrackModel, TrackProfile, TrackedFramePose, apply_sign_track_to_script,
    estimate_region_blur_sigma, rectify_quad_rgba, rgba_to_luma_u8, sample_quad_perimeter_colors,
};
use std::fmt::Write as _;
pub use vector_clip::{VectorClipMode, VectorClipPath, VectorVertex, VectorVertexKind};

/// 2D point / vector in script, video, or screen coordinates.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Vec2 {
    pub x: f64,
    pub y: f64,
}

impl Vec2 {
    /// Constructs a 2D point.
    #[must_use]
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }

    /// Euclidean distance squared to `other`.
    #[inline]
    #[must_use]
    pub fn dist_sq(self, other: Self) -> f64 {
        let dx = self.x - other.x;
        let dy = self.y - other.y;
        dx * dx + dy * dy
    }
}

#[inline]
fn round_2dec(v: f64) -> f64 {
    let r = (v * 100.0).round() / 100.0;
    if r.is_finite() && r != 0.0 { r } else { 0.0 }
}

/// Active Aegisub visual tool selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisualToolKind {
    Cross,
    Drag,
    RotateZ,
    RotateXY,
    Scale,
    RectClip,
    VectorClip(VectorClipMode),
}

/// Keyboard modifiers active during a visual drag (matches Aegisub Shift/Ctrl/Alt semantics).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
}

/// Script <-> Video <-> Screen coordinate transform (used by all visual tools).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CoordTransform {
    pub play_res_x: f64,
    pub play_res_y: f64,
    pub video_w: f64,
    pub video_h: f64,
    /// Top-left of the rendered video rect inside the viewport (includes letterbox + pan).
    pub viewport_offset: Vec2,
    /// Horizontal display zoom factor (screen pixels per video pixel).
    pub zoom: f64,
    /// Vertical display zoom factor (screen pixels per video pixel).
    pub zoom_y: f64,
    /// Mirrors horizontal video/script axes inside the display rect (`u -> 1 - u`).
    pub flip_h: bool,
    /// Mirrors vertical video/script axes inside the display rect (`v -> 1 - v`).
    pub flip_v: bool,
}

#[cold]
#[inline(never)]
fn apply_flip_axes(v: Vec2, max_x: f64, max_y: f64, flip_h: bool, flip_v: bool) -> Vec2 {
    Vec2::new(
        if flip_h { max_x - v.x } else { v.x },
        if flip_v { max_y - v.y } else { v.y },
    )
}

impl CoordTransform {
    /// Creates an isotropic coordinate transform with `play_res == (w, h)` and zero offset.
    #[inline]
    #[must_use]
    pub const fn new(w: f64, h: f64, zoom: f64) -> Self {
        Self {
            play_res_x: w,
            play_res_y: h,
            video_w: w,
            video_h: h,
            viewport_offset: Vec2::new(0.0, 0.0),
            zoom,
            zoom_y: zoom,
            flip_h: false,
            flip_v: false,
        }
    }

    /// Sets independent horizontal and vertical display zoom factors (for non-1:1 SAR,
    /// aspect overrides, or 90/270 rotations).
    #[inline]
    #[must_use]
    pub const fn with_zoom_xy(mut self, zoom_x: f64, zoom_y: f64) -> Self {
        self.zoom = zoom_x;
        self.zoom_y = zoom_y;
        self
    }

    /// Sets horizontal and vertical display axis mirroring flags.
    #[inline]
    #[must_use]
    pub const fn with_flip(mut self, flip_h: bool, flip_v: bool) -> Self {
        self.flip_h = flip_h;
        self.flip_v = flip_v;
        self
    }

    /// Converts a script-space coordinate to screen pixels.
    #[inline]
    #[must_use]
    #[allow(clippy::needless_bitwise_bool)]
    pub fn script_to_screen(&self, p: Vec2) -> Vec2 {
        let zx = self.zoom.max(1e-6);
        let zy = self.zoom_y.max(1e-6);
        let rx = self.play_res_x.max(1.0);
        let ry = self.play_res_y.max(1.0);
        let p_eff = if self.flip_h | self.flip_v {
            apply_flip_axes(p, rx, ry, self.flip_h, self.flip_v)
        } else {
            p
        };
        let sx = self.viewport_offset.x + p_eff.x * (self.video_w.max(1.0) * zx / rx);
        let sy = self.viewport_offset.y + p_eff.y * (self.video_h.max(1.0) * zy / ry);
        if (sx + sy + self.zoom + self.zoom_y).is_finite() {
            Vec2::new(sx, sy)
        } else {
            self.script_to_screen_sanitized(p)
        }
    }

    #[cold]
    #[inline(never)]
    fn script_to_screen_sanitized(&self, p: Vec2) -> Vec2 {
        if !p.x.is_finite() || !p.y.is_finite() {
            return Vec2::new(0.0, 0.0);
        }
        let vw = if self.video_w.is_finite() {
            self.video_w.max(1.0)
        } else {
            1.0
        };
        let vh = if self.video_h.is_finite() {
            self.video_h.max(1.0)
        } else {
            1.0
        };
        let rx = if self.play_res_x.is_finite() {
            self.play_res_x.max(1.0)
        } else {
            1.0
        };
        let ry = if self.play_res_y.is_finite() {
            self.play_res_y.max(1.0)
        } else {
            1.0
        };
        let zx = if self.zoom.is_finite() {
            self.zoom.max(1e-6)
        } else {
            1.0
        };
        let zy = if self.zoom_y.is_finite() {
            self.zoom_y.max(1e-6)
        } else {
            1.0
        };
        let ox = if self.viewport_offset.x.is_finite() {
            self.viewport_offset.x
        } else {
            0.0
        };
        let oy = if self.viewport_offset.y.is_finite() {
            self.viewport_offset.y
        } else {
            0.0
        };
        let px = if self.flip_h { rx - p.x } else { p.x };
        let py = if self.flip_v { ry - p.y } else { p.y };
        Vec2::new(ox + px * (vw * zx / rx), oy + py * (vh * zy / ry))
    }

    /// Converts a screen pixel coordinate to script coordinates.
    #[inline]
    #[must_use]
    #[allow(clippy::needless_bitwise_bool)]
    pub fn screen_to_script(&self, p: Vec2) -> Vec2 {
        let zx = self.zoom.max(1e-6);
        let zy = self.zoom_y.max(1e-6);
        let rx = self.play_res_x.max(1.0);
        let ry = self.play_res_y.max(1.0);
        let mut sx = (p.x - self.viewport_offset.x) * (rx / (self.video_w.max(1.0) * zx));
        let mut sy = (p.y - self.viewport_offset.y) * (ry / (self.video_h.max(1.0) * zy));
        if self.flip_h | self.flip_v {
            let flipped = apply_flip_axes(Vec2::new(sx, sy), rx, ry, self.flip_h, self.flip_v);
            sx = flipped.x;
            sy = flipped.y;
        }
        if (sx + sy + self.zoom + self.zoom_y).is_finite() {
            Vec2::new(sx, sy)
        } else {
            self.screen_to_script_sanitized(p)
        }
    }

    #[cold]
    #[inline(never)]
    fn screen_to_script_sanitized(&self, p: Vec2) -> Vec2 {
        if !p.x.is_finite() || !p.y.is_finite() {
            return Vec2::new(0.0, 0.0);
        }
        let zx = if self.zoom.is_finite() {
            self.zoom.max(1e-6)
        } else {
            1.0
        };
        let zy = if self.zoom_y.is_finite() {
            self.zoom_y.max(1e-6)
        } else {
            1.0
        };
        let vw = if self.video_w.is_finite() {
            self.video_w.max(1.0)
        } else {
            1.0
        };
        let vh = if self.video_h.is_finite() {
            self.video_h.max(1.0)
        } else {
            1.0
        };
        let rx = if self.play_res_x.is_finite() {
            self.play_res_x.max(1.0)
        } else {
            1.0
        };
        let ry = if self.play_res_y.is_finite() {
            self.play_res_y.max(1.0)
        } else {
            1.0
        };
        let ox = if self.viewport_offset.x.is_finite() {
            self.viewport_offset.x
        } else {
            0.0
        };
        let oy = if self.viewport_offset.y.is_finite() {
            self.viewport_offset.y
        } else {
            0.0
        };
        let raw_x = (p.x - ox) * (rx / (vw * zx));
        let raw_y = (p.y - oy) * (ry / (vh * zy));
        let sx = if self.flip_h { rx - raw_x } else { raw_x };
        let sy = if self.flip_v { ry - raw_y } else { raw_y };
        Vec2::new(sx, sy)
    }

    /// Converts a screen pixel coordinate to video pixels (for Cross tool readout).
    #[inline]
    #[must_use]
    #[allow(clippy::needless_bitwise_bool)]
    pub fn screen_to_video(&self, p: Vec2) -> Vec2 {
        let izx = 1.0 / self.zoom.max(1e-6);
        let izy = 1.0 / self.zoom_y.max(1e-6);
        let mut vx = (p.x - self.viewport_offset.x) * izx;
        let mut vy = (p.y - self.viewport_offset.y) * izy;
        if self.flip_h | self.flip_v {
            let flipped = apply_flip_axes(
                Vec2::new(vx, vy),
                self.video_w.max(1.0),
                self.video_h.max(1.0),
                self.flip_h,
                self.flip_v,
            );
            vx = flipped.x;
            vy = flipped.y;
        }
        if (vx + vy + self.zoom + self.zoom_y).is_finite() {
            Vec2::new(vx, vy)
        } else {
            self.screen_to_video_sanitized(p)
        }
    }

    #[cold]
    #[inline(never)]
    fn screen_to_video_sanitized(&self, p: Vec2) -> Vec2 {
        if !p.x.is_finite() || !p.y.is_finite() {
            return Vec2::new(0.0, 0.0);
        }
        let izx = 1.0
            / if self.zoom.is_finite() {
                self.zoom.max(1e-6)
            } else {
                1.0
            };
        let izy = 1.0
            / if self.zoom_y.is_finite() {
                self.zoom_y.max(1e-6)
            } else {
                1.0
            };
        let vw = if self.video_w.is_finite() {
            self.video_w.max(1.0)
        } else {
            1.0
        };
        let vh = if self.video_h.is_finite() {
            self.video_h.max(1.0)
        } else {
            1.0
        };
        let ox = if self.viewport_offset.x.is_finite() {
            self.viewport_offset.x
        } else {
            0.0
        };
        let oy = if self.viewport_offset.y.is_finite() {
            self.viewport_offset.y
        } else {
            0.0
        };
        let unflipped_x = (p.x - ox) * izx;
        let unflipped_y = (p.y - oy) * izy;
        let vx = if self.flip_h {
            vw - unflipped_x
        } else {
            unflipped_x
        };
        let vy = if self.flip_v {
            vh - unflipped_y
        } else {
            unflipped_y
        };
        Vec2::new(vx, vy)
    }
}

/// Computes the default ASS `\pos` anchor for alignment `\an1..=9` given `PlayRes` and margins
/// (matches Aegisub `VisualTool::GetLinePosition` in `src/visual_tool.cpp`).
#[must_use]
pub fn default_anchor_pos(
    an: u8,
    play_res_x: f64,
    play_res_y: f64,
    margin_l: f64,
    margin_r: f64,
    margin_v: f64,
) -> Vec2 {
    let x = match an {
        1 | 4 | 7 => margin_l,
        3 | 6 | 9 => play_res_x - margin_r,
        _ => f64::midpoint(margin_l, play_res_x - margin_r),
    };
    let y = match an {
        7..=9 => margin_v,
        4..=6 => play_res_y * 0.5,
        _ => play_res_y - margin_v,
    };
    Vec2::new(x, y)
}

/// Cross tool readout at a pointer position.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CrossReadout {
    pub video_pos: Vec2,
    pub script_pos: Vec2,
}

/// Computes Cross tool coordinates (`src/visual_tool_cross.cpp`).
#[inline]
#[must_use]
pub fn cross_readout(tf: &CoordTransform, screen_pos: Vec2) -> CrossReadout {
    CrossReadout {
        video_pos: tf.screen_to_video(screen_pos),
        script_pos: tf.screen_to_script(screen_pos),
    }
}

/// Interactive handle kind displayed on the video overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeatureKind {
    Pos,
    MoveStart,
    MoveEnd,
    Origin,
    RotateHandle,
    ScaleXHandle,
    ScaleYHandle,
    ClipCorner(u8),
    VectorVertex(usize),
}

/// Interactive visual handle in script coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FeaturePoint {
    pub kind: FeatureKind,
    pub pos: Vec2,
}

/// Rectangular clip coordinates (`\clip(x1,y1,x2,y2)` or `\iclip(...)`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RectClip {
    pub x1: f64,
    pub y1: f64,
    pub x2: f64,
    pub y2: f64,
    pub inverted: bool,
}

impl RectClip {
    /// Updates one corner (`0=TL, 1=TR, 2=BR, 3=BL`) during drag.
    pub fn drag_corner(&mut self, corner: u8, pos: Vec2) {
        if !pos.x.is_finite() || !pos.y.is_finite() {
            return;
        }
        match corner {
            0 => {
                self.x1 = pos.x;
                self.y1 = pos.y;
            }
            1 => {
                self.x2 = pos.x;
                self.y1 = pos.y;
            }
            2 => {
                self.x2 = pos.x;
                self.y2 = pos.y;
            }
            3 => {
                self.x1 = pos.x;
                self.y2 = pos.y;
            }
            _ => {}
        }
    }

    /// Formats as `\clip(x1,y1,x2,y2)` or `\iclip(...)`.
    #[must_use]
    pub fn to_tag(&self) -> String {
        let prefix = if self.inverted { r"\iclip" } else { r"\clip" };
        let finite_or_zero = |v: f64| if v.is_finite() { v } else { 0.0 };
        let x1 = finite_or_zero(self.x1);
        let x2 = finite_or_zero(self.x2);
        let y1 = finite_or_zero(self.y1);
        let y2 = finite_or_zero(self.y2);
        let (ax, bx) = if x1 <= x2 { (x1, x2) } else { (x2, x1) };
        let (ay, by) = if y1 <= y2 { (y1, y2) } else { (y2, y1) };
        #[allow(clippy::cast_possible_truncation)]
        {
            format!(
                "{prefix}({},{},{},{})",
                ax.round() as i32,
                ay.round() as i32,
                bx.round() as i32,
                by.round() as i32
            )
        }
    }
}

/// Computes constrained drag delta (Shift constrains to horizontal or vertical axis, matching
/// Aegisub `VisualToolDrag::UpdateDrag`).
#[inline]
#[must_use]
pub fn constrained_delta(start: Vec2, current: Vec2, mods: Modifiers) -> Vec2 {
    let dx = current.x - start.x;
    let dy = current.y - start.y;
    if !dx.is_finite() || !dy.is_finite() {
        return Vec2::new(0.0, 0.0);
    }
    if mods.shift {
        if dx.abs() >= dy.abs() {
            Vec2::new(dx, 0.0)
        } else {
            Vec2::new(0.0, dy)
        }
    } else {
        Vec2::new(dx, dy)
    }
}

/// Computes `\frz` angle in degrees from `origin` to `pointer` (ASS positive `\frz` is
/// counter-clockwise in screen space; Shift snaps to 30° increments as in Aegisub
/// `VisualToolRotateZ`).
#[inline]
#[must_use]
pub fn compute_frz_deg(origin: Vec2, pointer: Vec2, mods: Modifiers) -> f64 {
    if !origin.x.is_finite()
        || !origin.y.is_finite()
        || !pointer.x.is_finite()
        || !pointer.y.is_finite()
    {
        return 0.0;
    }
    let raw = -(pointer.y - origin.y)
        .atan2(pointer.x - origin.x)
        .to_degrees();
    let deg = if mods.shift {
        (raw / 30.0).round() * 30.0
    } else {
        raw
    };
    round_2dec(deg)
}

/// Computes `(\frx, \fry)` rotation degrees from drag delta around `origin` (Shift locks dominant
/// axis, matching Aegisub `VisualToolRotateXY`).
#[inline]
#[must_use]
pub fn compute_frxy_deg(
    start_rot_x: f64,
    start_rot_y: f64,
    drag_start: Vec2,
    pointer: Vec2,
    mods: Modifiers,
) -> (f64, f64) {
    let base_x = if start_rot_x.is_finite() {
        round_2dec(start_rot_x)
    } else {
        0.0
    };
    let base_y = if start_rot_y.is_finite() {
        round_2dec(start_rot_y)
    } else {
        0.0
    };
    if !drag_start.x.is_finite()
        || !drag_start.y.is_finite()
        || !pointer.x.is_finite()
        || !pointer.y.is_finite()
    {
        return (base_x, base_y);
    }
    let delta = constrained_delta(drag_start, pointer, mods);
    let scale = if mods.ctrl { 0.1 } else { 0.5 };
    (
        round_2dec(base_x - delta.y * scale),
        round_2dec(base_y + delta.x * scale),
    )
}

/// Computes `(\fscx, \fscy)` percentage scales from drag delta (Shift locks uniform aspect ratio,
/// matching Aegisub `VisualToolScale`).
#[inline]
#[must_use]
pub fn compute_scale_pct(
    initial_x: f64,
    initial_y: f64,
    drag_start: Vec2,
    pointer: Vec2,
    mods: Modifiers,
) -> (f64, f64) {
    let ix = if initial_x.is_finite() {
        initial_x.max(0.0)
    } else {
        100.0
    };
    let iy = if initial_y.is_finite() {
        initial_y.max(0.0)
    } else {
        100.0
    };
    if !drag_start.x.is_finite()
        || !drag_start.y.is_finite()
        || !pointer.x.is_finite()
        || !pointer.y.is_finite()
    {
        return (round_2dec(ix), round_2dec(iy));
    }
    let dx = pointer.x - drag_start.x;
    let dy = drag_start.y - pointer.y;
    let (sx, sy) = if mods.shift {
        if dx.abs() >= dy.abs() && ix > 1e-6 {
            let sx = (ix + dx * 0.5).max(0.0);
            let sy = (iy * (sx / ix)).max(0.0);
            (sx, sy)
        } else if iy > 1e-6 {
            let sy = (iy + dy * 0.5).max(0.0);
            let sx = (ix * (sy / iy)).max(0.0);
            (sx, sy)
        } else {
            let d = if dx.abs() >= dy.abs() { dx } else { dy };
            ((ix + d * 0.5).max(0.0), (iy + d * 0.5).max(0.0))
        }
    } else {
        ((ix + dx * 0.5).max(0.0), (iy + dy * 0.5).max(0.0))
    };
    (round_2dec(sx), round_2dec(sy))
}

/// Hit-tests `features` in screen space within `radius_px`.
#[inline]
#[must_use]
pub fn hit_test_features(
    features: &[FeaturePoint],
    tf: &CoordTransform,
    screen_pointer: Vec2,
    radius_px: f64,
) -> Option<usize> {
    if !radius_px.is_finite()
        || radius_px < 0.0
        || !screen_pointer.x.is_finite()
        || !screen_pointer.y.is_finite()
    {
        return None;
    }
    let mut best_d2 = radius_px * radius_px;
    let mut best_idx = None;
    for (i, feat) in features.iter().enumerate() {
        let sp = tf.script_to_screen(feat.pos);
        let d2 = sp.dist_sq(screen_pointer);
        if d2 <= best_d2 {
            best_d2 = d2;
            best_idx = Some(i);
        }
    }
    best_idx
}

/// Replaces or inserts a leading override tag (e.g. `pos`, `org`, `frz`, `fscx`, `clip`) inside
/// the first `{...}` block of `text`.
#[must_use]
pub fn upsert_leading_tag(text: &str, tag_name: &str, tag_with_value: &str) -> String {
    let prefix_len = ass_core::extradata::event_extradata_prefix_len(text);
    let (extradata_prefix, after_extradata) = text.split_at(prefix_len);
    if let Some(rest) = after_extradata.strip_prefix('{')
        && let Some(close) = rest.find('}')
    {
        let body = &rest[..close];
        if let Some((s, e)) = find_last_tag_span(body, tag_name) {
            let mut out = String::with_capacity(text.len() + tag_with_value.len());
            out.push_str(extradata_prefix);
            out.push('{');
            out.push_str(&body[..s]);
            out.push_str(tag_with_value);
            out.push_str(&body[e..]);
            out.push_str(&rest[close..]);
            return out;
        }
        let mut out = String::with_capacity(text.len() + tag_with_value.len());
        out.push_str(extradata_prefix);
        out.push('{');
        out.push_str(body);
        out.push_str(tag_with_value);
        out.push_str(&rest[close..]);
        return out;
    }
    let mut out = String::with_capacity(text.len() + tag_with_value.len() + 2);
    out.push_str(extradata_prefix);
    out.push('{');
    out.push_str(tag_with_value);
    out.push('}');
    out.push_str(after_extradata);
    out
}

/// Builds one merged atomic [`EditCommand::Batch`] moving multiple selected lines by `delta`
/// (each line's `\pos(x,y)` updated by `+delta`, or initialized from its anchor + `delta`).
#[must_use]
pub fn build_multi_line_drag_command(
    selected_events: &[(usize, &AssEvent, Vec2)],
    delta: Vec2,
) -> EditCommand {
    if !delta.x.is_finite() || !delta.y.is_finite() {
        return EditCommand::Batch(Vec::new());
    }
    let mut cmds = Vec::with_capacity(selected_events.len());
    let mut tag_buf = String::with_capacity(32);
    for &(line_idx, ev, initial_pos) in selected_events {
        let raw_x = initial_pos.x + delta.x;
        let raw_y = initial_pos.y + delta.y;
        if !raw_x.is_finite() || !raw_y.is_finite() {
            continue;
        }
        let nx = round_2dec(raw_x);
        let ny = round_2dec(raw_y);
        tag_buf.clear();
        let _ = write!(tag_buf, "\\pos({nx},{ny})");
        let after = upsert_leading_tag(ev.text(), "pos", &tag_buf);
        if after != ev.text() {
            cmds.push(EditCommand::ModifyEventText {
                index: line_idx,
                before: ev.text().to_owned(),
                after,
            });
        }
    }
    EditCommand::Batch(cmds)
}

/// Parsed `\move(x1,y1,x2,y2[,t1,t2])` tag from an ASS event's text.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MoveTag {
    pub p1: Vec2,
    pub p2: Vec2,
    pub t1: Option<i64>,
    pub t2: Option<i64>,
}

/// Parses the first `\move(x1,y1,x2,y2[,t1,t2])` tag from `text` (mirrors Aegisub
/// `VisualToolDrag::OnRefresh` in `src/visual_tool_drag.cpp`).
#[must_use]
pub fn parse_move_tag(text: &str) -> Option<MoveTag> {
    parse_move_tag_with_span(text).map(|(_, _, mv)| mv)
}

/// Evaluates the frame-accurate interpolated `\move` position at `rel_ms` (`video_time_ms -
/// line_start_ms`) within a dialogue event spanning `line_dur_ms` (`line_end_ms - line_start_ms`),
/// matching libass / `VSFilter`.
#[inline]
#[must_use]
pub fn interpolate_move_pos(mv: &MoveTag, rel_ms: i64, line_dur_ms: i64) -> Vec2 {
    let dur = line_dur_ms.max(1);
    let t1 = mv.t1.unwrap_or(0);
    let t2 = mv.t2.unwrap_or(dur);
    let frac = if rel_ms <= t1 {
        0.0
    } else if rel_ms >= t2 || t2 <= t1 {
        1.0
    } else {
        #[allow(clippy::cast_precision_loss)]
        {
            (rel_ms as f64 - t1 as f64) / (t2 as f64 - t1 as f64)
        }
    };
    Vec2::new(
        mv.p1.x + (mv.p2.x - mv.p1.x) * frac,
        mv.p1.y + (mv.p2.y - mv.p1.y) * frac,
    )
}

/// Formats `mv` as `\move(x1,y1,x2,y2[,t1,t2])` directly into `out`, reusing its allocation.
pub fn format_move_tag_into(mv: &MoveTag, out: &mut String) {
    out.clear();
    let x1 = round_2dec(mv.p1.x);
    let y1 = round_2dec(mv.p1.y);
    let x2 = round_2dec(mv.p2.x);
    let y2 = round_2dec(mv.p2.y);
    if let (Some(t1), Some(t2)) = (mv.t1, mv.t2) {
        let _ = write!(out, "\\move({x1},{y1},{x2},{y2},{t1},{t2})");
    } else {
        let _ = write!(out, "\\move({x1},{y1},{x2},{y2})");
    }
}

/// Updates a line's `\move` tag during drag (Shift = drag second point `p2`, otherwise drag
/// `p1` by `delta`, matching Aegisub `VisualToolDrag::UpdateDrag`).
#[must_use]
pub fn drag_move_tag(
    line_index: usize,
    event: &AssEvent,
    delta: Vec2,
    mods: Modifiers,
) -> Option<EditCommand> {
    if !delta.x.is_finite() || !delta.y.is_finite() {
        return None;
    }
    let (abs_start, abs_end, mut mv) = parse_move_tag_with_span(event.text())?;
    if mods.shift {
        let nx = mv.p2.x + delta.x;
        let ny = mv.p2.y + delta.y;
        if !nx.is_finite() || !ny.is_finite() {
            return None;
        }
        mv.p2.x = round_2dec(nx);
        mv.p2.y = round_2dec(ny);
    } else {
        let nx = mv.p1.x + delta.x;
        let ny = mv.p1.y + delta.y;
        if !nx.is_finite() || !ny.is_finite() {
            return None;
        }
        mv.p1.x = round_2dec(nx);
        mv.p1.y = round_2dec(ny);
    }
    let mut tag = String::with_capacity(48);
    if let (Some(t1), Some(t2)) = (mv.t1, mv.t2) {
        let _ = write!(
            tag,
            "\\move({},{},{},{},{t1},{t2})",
            mv.p1.x, mv.p1.y, mv.p2.x, mv.p2.y
        );
    } else {
        let _ = write!(
            tag,
            "\\move({},{},{},{})",
            mv.p1.x, mv.p1.y, mv.p2.x, mv.p2.y
        );
    }
    let text = event.text();
    let mut after = String::with_capacity(text.len() + tag.len());
    after.push_str(&text[..abs_start]);
    after.push_str(&tag);
    after.push_str(&text[abs_end..]);
    if after == event.text() {
        return None;
    }
    Some(EditCommand::ModifyEventText {
        index: line_index,
        before: event.text().to_owned(),
        after,
    })
}

fn parse_move_tag_with_span(text: &str) -> Option<(usize, usize, MoveTag)> {
    let bytes = text.as_bytes();
    let mut pos = 0usize;
    while pos < bytes.len() {
        let rel_open = bytes[pos..].iter().position(|&b| b == b'{')?;
        let b_start = pos + rel_open + 1;
        let rel_close = bytes[b_start..].iter().position(|&b| b == b'}')?;
        let body = &text[b_start..b_start + rel_close];
        if let Some((s, e)) = find_exact_tag_span(body, "move") {
            let tag = &body[s + 1..e];
            if let Some(after_move) = tag.strip_prefix("move")
                && let Some(inner) = after_move
                    .trim_start()
                    .strip_prefix('(')
                    .and_then(|r| r.trim_end().strip_suffix(')'))
            {
                let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
                if parts.len() == 4 || parts.len() == 6 {
                    let x1 = parts[0].parse::<f64>().ok().filter(|v| v.is_finite())?;
                    let y1 = parts[1].parse::<f64>().ok().filter(|v| v.is_finite())?;
                    let x2 = parts[2].parse::<f64>().ok().filter(|v| v.is_finite())?;
                    let y2 = parts[3].parse::<f64>().ok().filter(|v| v.is_finite())?;
                    let (t1, t2) = if parts.len() == 6 {
                        (
                            Some(parts[4].parse::<i64>().ok()?),
                            Some(parts[5].parse::<i64>().ok()?),
                        )
                    } else {
                        (None, None)
                    };
                    return Some((
                        b_start + s,
                        b_start + e,
                        MoveTag {
                            p1: Vec2::new(x1, y1),
                            p2: Vec2::new(x2, y2),
                            t1,
                            t2,
                        },
                    ));
                }
            }
        }
        pos = b_start + rel_close + 1;
    }
    None
}

pub(crate) fn find_last_tag_span(body: &str, name: &str) -> Option<(usize, usize)> {
    let aliases: &[&str] = match name {
        "clip" | "iclip" => &["clip", "iclip"],
        "frz" | "fr" => &["frz", "fr"],
        "pos" | "move" => &["pos", "move"],
        other => return find_last_exact_tag_span(body, other),
    };
    let mut best: Option<(usize, usize)> = None;
    for &alias in aliases {
        if let Some(span) = find_last_exact_tag_span(body, alias)
            && best.is_none_or(|(bs, _)| span.0 > bs)
        {
            best = Some(span);
        }
    }
    best
}

fn find_last_exact_tag_span(body: &str, name: &str) -> Option<(usize, usize)> {
    let mut offset = 0usize;
    let mut last = None;
    while let Some((s, e)) = find_exact_tag_span(&body[offset..], name) {
        last = Some((offset + s, offset + e));
        offset += e;
    }
    last
}

fn find_exact_tag_span(body: &str, name: &str) -> Option<(usize, usize)> {
    let bytes = body.as_bytes();
    let target = name.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        if bytes[i] != b'\\' {
            i += 1;
            continue;
        }
        let start = i;
        let mut j = i + 1;
        let mut parens = 0usize;
        let mut first_slash_in_unclosed = None;
        while j < len {
            let c = bytes[j];
            if c == b'(' {
                parens += 1;
            } else if c == b')' && parens > 0 {
                parens -= 1;
                if parens == 0 {
                    first_slash_in_unclosed = None;
                }
            } else if c == b'\\' {
                if parens == 0 {
                    break;
                }
                if first_slash_in_unclosed.is_none() {
                    first_slash_in_unclosed = Some(j);
                }
            }
            j += 1;
        }
        if parens > 0
            && let Some(slash_pos) = first_slash_in_unclosed
        {
            j = slash_pos;
        }
        let raw = &bytes[start + 1..j];
        if raw.starts_with(target) {
            let rest = &raw[target.len()..];
            let is_rnd = name == "r"
                && raw.len() >= 3
                && raw[1..3].eq_ignore_ascii_case(b"nd")
                && (raw.len() == 3
                    || matches!(
                        raw[3],
                        b'x' | b'y' | b'z' | b'X' | b'Y' | b'Z' | b'0'..=b'9' | b'-' | b'+'
                    ));
            let matches_tag = !is_rnd
                && (rest.is_empty()
                    || !rest[0].is_ascii_alphabetic()
                    || matches!(name, "r" | "fn"));
            if matches_tag {
                return Some((start, j));
            }
        }
        i = j;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use ass_core::AssTime;

    #[test]
    fn coord_transform_anchor_rotate_scale_rect_clip_and_multi_drag() {
        let tf = CoordTransform {
            play_res_x: 1920.0,
            play_res_y: 1080.0,
            video_w: 1920.0,
            video_h: 1080.0,
            viewport_offset: Vec2::new(10.0, 20.0),
            zoom: 0.5,
            zoom_y: 0.5,
            flip_h: false,
            flip_v: false,
        };
        let s = tf.script_to_screen(Vec2::new(100.0, 200.0));
        assert_eq!(s, Vec2::new(60.0, 120.0));
        assert_eq!(tf.screen_to_script(s), Vec2::new(100.0, 200.0));

        assert_eq!(
            default_anchor_pos(8, 1920.0, 1080.0, 10.0, 10.0, 20.0),
            Vec2::new(960.0, 20.0)
        );
        assert_eq!(
            compute_frz_deg(
                Vec2::new(0.0, 0.0),
                Vec2::new(0.0, -100.0),
                Modifiers {
                    shift: true,
                    ..Modifiers::default()
                }
            ),
            90.0
        );

        let (sx, sy) = compute_scale_pct(
            100.0,
            50.0,
            Vec2::new(0.0, 0.0),
            Vec2::new(40.0, 0.0),
            Modifiers {
                shift: true,
                ..Modifiers::default()
            },
        );
        assert_eq!((sx, sy), (120.0, 60.0));

        // Vertical Shift-drag also drives uniform scale.
        let (scale_w, scale_h) = compute_scale_pct(
            100.0,
            50.0,
            Vec2::new(0.0, 50.0),
            Vec2::new(0.0, 0.0),
            Modifiers {
                shift: true,
                ..Modifiers::default()
            },
        );
        assert_eq!((scale_w, scale_h), (150.0, 75.0));

        let mut rc = RectClip {
            x1: 10.0,
            y1: 20.0,
            x2: 100.0,
            y2: 200.0,
            inverted: false,
        };
        rc.drag_corner(2, Vec2::new(150.0, 250.0));
        assert_eq!(rc.to_tag(), r"\clip(10,20,150,250)");

        let ev = AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(100),
            r"{\pos(10,20)}Hi",
        );
        let cmd =
            build_multi_line_drag_command(&[(0, &ev, Vec2::new(10.0, 20.0))], Vec2::new(5.0, -5.0));
        match cmd {
            EditCommand::Batch(v) => {
                assert_eq!(v.len(), 1);
                assert!(
                    matches!(&v[0], EditCommand::ModifyEventText { after, .. } if after == r"{\pos(15,15)}Hi")
                );
            }
            _ => panic!("expected batch"),
        }
    }

    #[test]
    fn coord_transform_fast_path_matches_sanitized_for_nan_zoom() {
        let tf = CoordTransform {
            play_res_x: 1920.0,
            play_res_y: 1080.0,
            video_w: 1920.0,
            video_h: 1080.0,
            viewport_offset: Vec2::new(10.0, 20.0),
            zoom: f64::NAN,
            zoom_y: f64::NAN,
            flip_h: false,
            flip_v: false,
        };
        let p = Vec2::new(100.0, 200.0);
        assert_eq!(tf.script_to_screen(p), tf.script_to_screen_sanitized(p));
        assert_eq!(tf.screen_to_script(p), tf.screen_to_script_sanitized(p));
        assert_eq!(tf.screen_to_video(p), tf.screen_to_video_sanitized(p));
    }

    #[test]
    fn vector_clip_preserves_bspline_spc_and_roundtrips_byte_identically() {
        let payload = "m 0 0 s 10 20 30 40 50 60 p 70 80 c";
        let mut path = VectorClipPath::parse(payload, false);
        let mut tag = String::new();
        path.write_tag_into(&mut tag);
        // Untouched clip round-trips byte-identically
        assert_eq!(tag, format!(r"\clip({payload})"));

        // Dragging a B-spline control point edits it without dropping s/p/c
        let s_idx = path
            .hit_test_vertex(Vec2::new(10.0, 20.0), 3.0)
            .expect("hit s");
        path.drag_vertex(s_idx, Vec2::new(15.0, 25.0));
        path.write_tag_into(&mut tag);
        assert_eq!(tag, r"\clip(m 0 0 s 15 25 30 40 50 60 p 70 80 c)");
    }

    #[test]
    fn move_tag_parse_and_shift_second_point_drag() {
        let ev = AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(100),
            r"{\move(10,20,100,200,0,500)}Hi",
        );
        let mv = parse_move_tag(ev.text()).expect("move");
        assert_eq!(mv.p1, Vec2::new(10.0, 20.0));
        assert_eq!(mv.p2, Vec2::new(100.0, 200.0));
        assert_eq!((mv.t1, mv.t2), (Some(0), Some(500)));

        // \pos before \move in same block still parses \move, including optional space before `(`.
        let mv2 = parse_move_tag(r"{\pos(0,0)\move (10,20,30,40)}Hi").expect("move after pos");
        assert_eq!(mv2.p1, Vec2::new(10.0, 20.0));

        // Non-finite \move rejected.
        assert!(parse_move_tag(r"{\move(NaN,20,30,40)}Hi").is_none());

        let cmd = drag_move_tag(
            0,
            &ev,
            Vec2::new(25.0, -10.0),
            Modifiers {
                shift: true,
                ..Modifiers::default()
            },
        )
        .expect("cmd");
        assert!(matches!(
            cmd,
            EditCommand::ModifyEventText { after, .. } if after == r"{\move(10,20,125,190,0,500)}Hi"
        ));
    }

    #[test]
    fn upsert_handles_duplicates_r_tag_and_unclosed_parens() {
        assert_eq!(
            upsert_leading_tag(r"{\frz10\frz20}Hi", "frz", r"\frz30"),
            r"{\frz10\frz30}Hi"
        );
        assert_eq!(
            upsert_leading_tag(r"{\rDefault\pos(1,2)}Hi", "r", r"\rAlt"),
            r"{\rAlt\pos(1,2)}Hi"
        );
        assert_eq!(
            upsert_leading_tag(r"{\t(0,100,\fscx120\pos(1,2)}Hi", "pos", r"\pos(5,6)"),
            r"{\t(0,100,\fscx120\pos(5,6)}Hi"
        );
    }

    #[test]
    fn vector_clip_all_modes_work() {
        let mut path = VectorClipPath::parse("m 0 0 l 100 0 100 100", false);
        assert_eq!(path.vertices.len(), 3);
        assert_eq!(path.hit_test_vertex(Vec2::new(99.0, 1.0), 5.0), Some(1));
        path.drag_vertex(1, Vec2::new(120.0, 10.0));
        assert!(path.convert_segment_at(1)); // line -> bezier
        assert_eq!(path.vertices.len(), 5);
        assert!(path.convert_segment_at(3)); // bezier -> line
        assert_eq!(path.vertices.len(), 3);
        path.insert_on_nearest_segment(Vec2::new(60.0, 5.0));
        assert_eq!(path.vertices.len(), 4);
        assert!(path.remove_vertex(1));
        assert_eq!(path.vertices.len(), 3);

        let mut tag = String::new();
        path.write_tag_into(&mut tag);
        assert!(tag.starts_with(r"\clip(m 0 0 l 120 10 100 100)"));

        // Freehand smooth
        let mut fh = VectorClipPath::default();
        fh.append_freehand(
            &[
                Vec2::new(0.0, 0.0),
                Vec2::new(10.0, 1.0),
                Vec2::new(20.0, 20.0),
                Vec2::new(40.0, 0.0),
            ],
            2.0,
            true,
        );
        fh.write_tag_into(&mut tag);
        assert!(tag.contains(" b "));
    }

    #[test]
    fn bezier_insert_remove_empty_bicubic_clip_alias_and_zero_scale() {
        // Insert on cubic Bezier splits cleanly via de Casteljau preserving endpoint (100,0).
        let mut p = VectorClipPath::parse("m 0 0 b 10 50 90 50 100 0", false);
        assert!(p.insert_on_nearest_segment(Vec2::new(50.0, 37.5)).is_some());
        let mut out = String::new();
        p.write_tag_into(&mut out);
        assert!(out.ends_with("100 0)"));

        // Removing Move before a Bezier collapses orphaned control points instead of dropping endpoint.
        let mut p2 = VectorClipPath::parse("m 0 0 b 10 10 20 20 30 30 l 40 40", false);
        assert!(p2.remove_vertex(0));
        p2.write_tag_into(&mut out);
        assert_eq!(out, r"\clip(m 30 30 l 40 40)");

        // Empty parsed path + append_bicubic clears raw_original.
        let mut p3 = VectorClipPath::parse("", false);
        p3.append_bicubic(Vec2::new(10.0, 20.0));
        p3.write_tag_into(&mut out);
        assert_eq!(out, r"\clip(m 10 20)");

        // Non-finite coords ignored by parse.
        assert_eq!(VectorClipPath::parse("m NaN inf", false).vertices.len(), 0);

        // \clip <-> \iclip mutual exclusion, non-leading \move drag, zero scale, +0.0 frz.
        assert_eq!(
            upsert_leading_tag(r"{\clip(0,0,10,10)}Hi", "iclip", r"\iclip(0,0,20,20)"),
            r"{\iclip(0,0,20,20)}Hi"
        );
        let ev = AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(100),
            r"{\an8}Hi{\move(10,20,100,200)}",
        );
        let cmd = drag_move_tag(0, &ev, Vec2::new(5.0, 0.0), Modifiers::default()).expect("move");
        assert!(
            matches!(cmd, EditCommand::ModifyEventText { after, .. } if after == r"{\an8}Hi{\move(15,20,100,200)}")
        );
        assert!(
            compute_frz_deg(
                Vec2::new(5.0, 5.0),
                Vec2::new(5.0, 5.0),
                Modifiers::default()
            )
            .is_sign_positive()
        );
        assert_eq!(
            compute_scale_pct(
                0.0,
                100.0,
                Vec2::default(),
                Vec2::new(-50.0, 0.0),
                Modifiers::default()
            )
            .0,
            0.0
        );
    }

    #[test]
    fn h11_upsert_leading_tag_preserves_extradata_and_ignores_rnd() {
        assert_eq!(
            upsert_leading_tag(r"{=7}{\pos(1,2)}Hi", "pos", r"\pos(5,6)"),
            r"{=7}{\pos(5,6)}Hi"
        );
        assert_eq!(
            upsert_leading_tag(r"{=7}Hi", "pos", r"\pos(5,6)"),
            r"{=7}{\pos(5,6)}Hi"
        );
        assert_eq!(
            upsert_leading_tag(r"{\rnd10}Hi", "r", r"\rAlt"),
            r"{\rnd10\rAlt}Hi"
        );
    }

    #[test]
    fn move_interpolation_and_formatting_with_and_without_times() {
        let mv_full = MoveTag {
            p1: Vec2::new(100.0, 200.0),
            p2: Vec2::new(500.0, 600.0),
            t1: None,
            t2: None,
        };
        assert_eq!(
            interpolate_move_pos(&mv_full, 0, 2000),
            Vec2::new(100.0, 200.0)
        );
        assert_eq!(
            interpolate_move_pos(&mv_full, 1000, 2000),
            Vec2::new(300.0, 400.0)
        );
        assert_eq!(
            interpolate_move_pos(&mv_full, 2000, 2000),
            Vec2::new(500.0, 600.0)
        );

        let mv_timed = MoveTag {
            p1: Vec2::new(100.0, 100.0),
            p2: Vec2::new(300.0, 100.0),
            t1: Some(250),
            t2: Some(750),
        };
        assert_eq!(
            interpolate_move_pos(&mv_timed, 100, 2000),
            Vec2::new(100.0, 100.0)
        );
        assert_eq!(
            interpolate_move_pos(&mv_timed, 500, 2000),
            Vec2::new(200.0, 100.0)
        );
        assert_eq!(
            interpolate_move_pos(&mv_timed, 900, 2000),
            Vec2::new(300.0, 100.0)
        );

        let mut buf = String::new();
        format_move_tag_into(&mv_timed, &mut buf);
        assert_eq!(buf, r"\move(100,100,300,100,250,750)");
    }

    #[test]
    fn w14_guards_non_finite_drag_delta_and_anisotropic_coord_transform() {
        let ev_pos = AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(100), r"{\pos(100,200)}Hi");
        let sel = [(0usize, &ev_pos, Vec2::new(100.0, 200.0))];
        assert_eq!(
            build_multi_line_drag_command(&sel, Vec2::new(f64::NAN, 5.0)),
            EditCommand::Batch(Vec::new()),
            "NaN delta.x must emit empty Batch"
        );
        assert_eq!(
            build_multi_line_drag_command(&sel, Vec2::new(5.0, f64::INFINITY)),
            EditCommand::Batch(Vec::new()),
            "Inf delta.y must emit empty Batch"
        );
        let ev_move = AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            r"{\move(10,20,30,40)}Hi",
        );
        let mods = Modifiers {
            shift: true,
            ctrl: false,
            alt: false,
        };
        assert!(
            drag_move_tag(0, &ev_move, Vec2::new(f64::NAN, 1.0), mods).is_none(),
            "NaN delta in drag_move_tag must return None"
        );

        let ct_iso = CoordTransform::new(1920.0, 1080.0, 2.0);
        assert!((ct_iso.zoom - 2.0).abs() < 1e-12);
        assert!((ct_iso.zoom_y - 2.0).abs() < 1e-12);

        let mut ct = CoordTransform::new(1280.0, 720.0, 1.0).with_zoom_xy(2.0, 1.5);
        ct.viewport_offset = Vec2::new(10.0, 20.0);
        let p = Vec2::new(320.0, 180.0);
        let scr = ct.script_to_screen(p);
        assert!((scr.x - (10.0 + 320.0 * 2.0)).abs() < 1e-9);
        assert!((scr.y - (20.0 + 180.0 * 1.5)).abs() < 1e-9);
        let back = ct.screen_to_script(scr);
        assert!((back.x - p.x).abs() < 1e-9 && (back.y - p.y).abs() < 1e-9);
    }
}
