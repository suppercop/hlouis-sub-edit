//! Clean-room pure-Rust planar sign & motion tracking engine.
//!
//! Implements pyramidal Zero-Mean Normalized Cross-Correlation (`ZNCC`), parabolic sub-pixel peak
//! refinement, gain-normalized Lucas-Kanade (`2-DOF` translation, `4-DOF` similarity, and `8-DOF`
//! analytical planar homography), temporal velocity prediction, and occlusion recovery without
//! external CV dependencies or `unsafe` code.

use std::fmt::Write as _;

use ass_core::{AssEvent, AssTime, EditCommand, ScriptFile};

use crate::perspective::{
    PlanarHomography, apply_perspective_tags_into, is_valid_perspective_quad,
    solve_perspective_quad, solve_planar_homography,
};
use crate::vector_clip::{VectorClipPath, VectorVertexKind};
use crate::{Vec2, find_last_tag_span, round_2dec, upsert_leading_tag};

const CORNER_UV: [Vec2; 4] = [
    Vec2::new(-1.0, -1.0),
    Vec2::new(1.0, -1.0),
    Vec2::new(1.0, 1.0),
    Vec2::new(-1.0, 1.0),
];

/// Motion parameterization solved per frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TrackModel {
    /// 2-DOF screen translation `(dx, dy)` using pyramidal `ZNCC` + 2-DOF Lucas-Kanade.
    Translation,
    /// 4-DOF similarity `(cx, cy, scale, rotation)` using gain-normalized Lucas-Kanade.
    #[default]
    SimilarityScaleRotate,
    /// 8-DOF planar homography (`[TL, TR, BR, BL]` quad warp) with 4-DOF similarity pre-alignment.
    PerspectiveQuad,
}

/// Motion dynamics preset controlling search radius, pyramid depth, and fade sensitivity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TrackProfile {
    /// Nearly stationary sign with tiny sub-pixel jitter.
    StaticSign,
    /// Smooth camera pans and gentle scaling/rotation.
    #[default]
    SmoothPan,
    /// Fast handheld pans and large inter-frame motion.
    FastMotion,
    /// Strong brightness/contrast fades where template contrast drops sharply.
    FadeTolerant,
}

/// Per-frame match quality classification derived from `ZNCC` correlation score.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FrameConfidence {
    /// Directly aligned with strong `ZNCC >= 0.72` correlation.
    Tracked(f32),
    /// Weak or predicted pose (`0.45 <= ZNCC < 0.72`).
    Estimated(f32),
    /// Target missing or occluded (`ZNCC < 0.45`); pose is held at last valid coordinates.
    Occluded,
}

impl FrameConfidence {
    /// Converts a correlation score into [`FrameConfidence`] using configured thresholds.
    #[inline]
    #[must_use]
    pub fn from_score(score: f32, tracked_thresh: f32, occluded_thresh: f32) -> Self {
        if !score.is_finite() || score < occluded_thresh {
            Self::Occluded
        } else if score >= tracked_thresh {
            Self::Tracked(score.clamp(0.0, 1.0))
        } else {
            Self::Estimated(score.clamp(0.0, 1.0))
        }
    }

    /// Returns the correlation score (`0.0` when [`Self::Occluded`]).
    #[inline]
    #[must_use]
    pub const fn score(self) -> f32 {
        match self {
            Self::Tracked(val) | Self::Estimated(val) => val,
            Self::Occluded => 0.0,
        }
    }

    /// Returns `true` when the frame was classified as occluded.
    #[inline]
    #[must_use]
    pub const fn is_occluded(self) -> bool {
        matches!(self, Self::Occluded)
    }
}

/// Solved pose for a single video frame in video pixel coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrackedFramePose {
    pub frame: u32,
    pub time_ms: i64,
    /// Tracked region corners `[TL, TR, BR, BL]` in video pixels.
    pub quad: [Vec2; 4],
    /// Centroid of [`Self::quad`] in video pixels.
    pub center: Vec2,
    /// Horizontal scale ratio relative to the anchor quad (`1.0` at anchor).
    pub scale_x: f64,
    /// Vertical scale ratio relative to the anchor quad (`1.0` at anchor).
    pub scale_y: f64,
    /// Counter-clockwise screen rotation delta in degrees (ASS `\frz` sign convention).
    pub rotation_deg: f64,
    pub confidence: FrameConfidence,
}

/// Configuration for [`SignTrackerSession`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SignTrackConfig {
    pub model: TrackModel,
    pub profile: TrackProfile,
    /// Optional coarse search radius override in level-0 pixels.
    pub search_radius_px: Option<f32>,
    /// Temporal velocity prediction blend factor in `[0.0, 1.0]`.
    pub velocity_weight: f32,
    /// Whether to run a widened re-acquisition search after occlusion.
    pub reacquire_on_occlusion: bool,
    pub tracked_threshold: f32,
    pub occluded_threshold: f32,
}

impl Default for SignTrackConfig {
    fn default() -> Self {
        Self {
            model: TrackModel::SimilarityScaleRotate,
            profile: TrackProfile::SmoothPan,
            search_radius_px: None,
            velocity_weight: 0.85,
            reacquire_on_occlusion: true,
            tracked_threshold: 0.72,
            occluded_threshold: 0.45,
        }
    }
}

/// Appearance options for optional generated ASS `\p1` background mask lines.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SignMaskConfig {
    /// ASS layer offset relative to the source subtitle line (usually `-1` to sit behind text).
    pub layer_offset: i32,
    /// Extra border expansion around the tracked quad in script coordinates.
    pub padding_px: f64,
    /// Automatically estimate `\blur` via [`estimate_region_blur_sigma`] when `anchor_rgba` exists.
    pub auto_blur: bool,
    /// Fallback `\blur` used when `auto_blur` is disabled or no frame buffer is supplied.
    pub blur_sigma: f32,
    /// Automatically sample top/bottom border colors from `anchor_rgba` when available.
    pub auto_perimeter_colors: bool,
    /// Emit a vertical two-tone gradient mask when top and bottom perimeter colors differ.
    pub gradient: bool,
    /// Fallback solid RGB color when `anchor_rgba` is omitted or sampling is disabled.
    pub fallback_rgb: [u8; 3],
}

impl Default for SignMaskConfig {
    fn default() -> Self {
        Self {
            layer_offset: -1,
            padding_px: 4.0,
            auto_blur: true,
            blur_sigma: 0.6,
            auto_perimeter_colors: true,
            gradient: true,
            fallback_rgb: [24, 24, 24],
        }
    }
}

/// Export configuration for [`apply_sign_track_to_script`].
#[derive(Debug, Clone, Copy, PartialEq)]
#[allow(clippy::struct_excessive_bools)]
pub struct SignExportConfig {
    /// Replace selected template line(s) with per-frame tracked subtitle events.
    pub export_text: bool,
    /// Emit per-frame ASS `\p1` background mask events covering the tracked quad.
    pub export_mask: bool,
    pub mask: SignMaskConfig,
    /// Transform existing `\clip(...)` / `\iclip(...)` tags along with tracked geometry.
    pub track_clip_tags: bool,
    /// Emit [`FrameConfidence::Estimated`] frames alongside [`FrameConfidence::Tracked`].
    pub include_estimated: bool,
    /// Optional video pixel width override (`0` infers from `anchor_rgba` or `PlayResX`).
    pub video_width: u32,
    /// Optional video pixel height override (`0` infers from `anchor_rgba` or `PlayResY`).
    pub video_height: u32,
}

impl Default for SignExportConfig {
    fn default() -> Self {
        Self {
            export_text: true,
            export_mask: false,
            mask: SignMaskConfig::default(),
            track_clip_tags: true,
            include_estimated: true,
            video_width: 0,
            video_height: 0,
        }
    }
}

/// Summary statistics returned by [`apply_sign_track_to_script`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SignTrackExportReport {
    pub lines_emitted: usize,
    pub mask_lines_emitted: usize,
    pub frames_tracked: usize,
    pub frames_estimated: usize,
    pub frames_occluded_skipped: usize,
    pub estimated_blur: f32,
    pub perimeter_top_rgb: [u8; 3],
    pub perimeter_bottom_rgb: [u8; 3],
}

#[derive(Debug, Clone, Default)]
struct GrayPlane {
    width: u32,
    height: u32,
    data: Vec<u8>,
}

impl GrayPlane {
    fn downsample_from(&mut self, src: &Self) {
        let next_w = (src.width / 2).max(1);
        let next_h = (src.height / 2).max(1);
        self.width = next_w;
        self.height = next_h;
        let len = (next_w as usize).saturating_mul(next_h as usize);
        self.data.resize(len, 0);
        let sw = src.width as usize;
        let sh = src.height as usize;
        for row in 0..next_h as usize {
            let r0 = (row * 2).min(sh.saturating_sub(1));
            let r1 = (row * 2 + 1).min(sh.saturating_sub(1));
            let row0 = &src.data[r0 * sw..(r0 + 1) * sw];
            let row1 = &src.data[r1 * sw..(r1 + 1) * sw];
            let dst_row = &mut self.data[row * next_w as usize..(row + 1) * next_w as usize];
            for (col, dst) in dst_row.iter_mut().enumerate() {
                let c0 = (col * 2).min(sw.saturating_sub(1));
                let c1 = (col * 2 + 1).min(sw.saturating_sub(1));
                let sum = u32::from(row0[c0])
                    + u32::from(row0[c1])
                    + u32::from(row1[c0])
                    + u32::from(row1[c1])
                    + 2;
                #[allow(clippy::cast_possible_truncation)]
                {
                    *dst = (sum >> 2) as u8;
                }
            }
        }
    }

    #[inline]
    fn sample_bilinear(&self, px: f64, py: f64) -> f64 {
        if self.width == 0
            || self.height == 0
            || self.data.is_empty()
            || !px.is_finite()
            || !py.is_finite()
        {
            return 0.0;
        }
        let max_x = f64::from(self.width - 1);
        let max_y = f64::from(self.height - 1);
        let cx = px.clamp(0.0, max_x);
        let cy = py.clamp(0.0, max_y);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let x0 = (cx.floor() as usize).min(self.width as usize - 1);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let y0 = (cy.floor() as usize).min(self.height as usize - 1);
        let x1 = (x0 + 1).min(self.width as usize - 1);
        let y1 = (y0 + 1).min(self.height as usize - 1);
        let fx = cx - x0 as f64;
        let fy = cy - y0 as f64;
        let stride = self.width as usize;
        let v00 = f64::from(self.data[y0 * stride + x0]);
        let v10 = f64::from(self.data[y0 * stride + x1]);
        let v01 = f64::from(self.data[y1 * stride + x0]);
        let v11 = f64::from(self.data[y1 * stride + x1]);
        let top = v00 + (v10 - v00) * fx;
        let bot = v01 + (v11 - v01) * fx;
        top + (bot - top) * fy
    }

    #[inline]
    fn sample_with_grad(&self, px: f64, py: f64) -> (f64, f64, f64) {
        let val = self.sample_bilinear(px, py);
        let gx = (self.sample_bilinear(px + 1.0, py) - self.sample_bilinear(px - 1.0, py)) * 0.5;
        let gy = (self.sample_bilinear(px, py + 1.0) - self.sample_bilinear(px, py - 1.0)) * 0.5;
        (val, gx, gy)
    }
}

#[derive(Debug, Clone)]
struct TemplateSample {
    u: f64,
    v: f64,
    lx: f64,
    ly: f64,
    intensity: f64,
    unit_norm: f64,
}

#[derive(Debug, Clone, Copy)]
struct CoarseTemplateSample {
    lx: f64,
    ly: f64,
    unit_norm: f64,
}

#[derive(Debug, Clone)]
struct TemplateGrid {
    samples: Vec<TemplateSample>,
    pyr_samples: [Vec<CoarseTemplateSample>; 2],
    mean: f64,
    std_dev: f64,
}

/// Converts an `RGBA8` frame buffer to `BT.709` luminance bytes, reusing `out`'s allocation.
pub fn rgba_to_luma_u8(rgba: &[u8], w: u32, h: u32, out: &mut Vec<u8>) {
    let pixel_count = (w as usize).saturating_mul(h as usize);
    out.resize(pixel_count, 0);
    if pixel_count == 0 {
        return;
    }
    let available = (rgba.len() / 4).min(pixel_count);
    for (dst, px) in out[..available]
        .iter_mut()
        .zip(rgba.as_chunks::<4>().0.iter().take(available))
    {
        let luma =
            (54 * u32::from(px[0]) + 183 * u32::from(px[1]) + 19 * u32::from(px[2]) + 128) >> 8;
        #[allow(clippy::cast_possible_truncation)]
        {
            *dst = luma.min(255) as u8;
        }
    }
    if available < pixel_count {
        out[available..pixel_count].fill(0);
    }
}

#[inline]
fn quad_center(quad: [Vec2; 4]) -> Vec2 {
    Vec2::new(
        (quad[0].x + quad[1].x + quad[2].x + quad[3].x) * 0.25,
        (quad[0].y + quad[1].y + quad[2].y + quad[3].y) * 0.25,
    )
}

fn quad_metrics(anchor: [Vec2; 4], current: [Vec2; 4]) -> (f64, f64, f64) {
    let anc_u = Vec2::new(
        f64::midpoint(anchor[1].x - anchor[0].x, anchor[2].x - anchor[3].x),
        f64::midpoint(anchor[1].y - anchor[0].y, anchor[2].y - anchor[3].y),
    );
    let anc_v = Vec2::new(
        f64::midpoint(anchor[3].x - anchor[0].x, anchor[2].x - anchor[1].x),
        f64::midpoint(anchor[3].y - anchor[0].y, anchor[2].y - anchor[1].y),
    );
    let cur_u = Vec2::new(
        f64::midpoint(current[1].x - current[0].x, current[2].x - current[3].x),
        f64::midpoint(current[1].y - current[0].y, current[2].y - current[3].y),
    );
    let cur_v = Vec2::new(
        f64::midpoint(current[3].x - current[0].x, current[2].x - current[1].x),
        f64::midpoint(current[3].y - current[0].y, current[2].y - current[1].y),
    );
    let anc_horiz_len = anc_u.x.hypot(anc_u.y).max(1e-6);
    let anc_vert_len = anc_v.x.hypot(anc_v.y).max(1e-6);
    let scale_x = cur_u.x.hypot(cur_u.y) / anc_horiz_len;
    let scale_y = cur_v.x.hypot(cur_v.y) / anc_vert_len;
    let rot_cur = (-cur_u.y).atan2(cur_u.x);
    let rot_anc = (-anc_u.y).atan2(anc_u.x);
    let mut deg = (rot_cur - rot_anc).to_degrees();
    while deg <= -180.0 {
        deg += 360.0;
    }
    while deg > 180.0 {
        deg -= 360.0;
    }
    (scale_x, scale_y, deg)
}

fn validate_frame_buffer(rgba: &[u8], w: u32, h: u32) -> Result<usize, String> {
    if w < 4 || h < 4 {
        return Err("video frame dimensions must be at least 4x4".to_owned());
    }
    let needed = (w as usize)
        .checked_mul(h as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| "video frame dimensions overflow buffer size".to_owned())?;
    if rgba.len() < needed {
        return Err(format!(
            "frame RGBA buffer too small: got {} bytes, expected {needed}",
            rgba.len()
        ));
    }
    Ok(needed)
}

fn build_pyramid(rgba: &[u8], w: u32, h: u32, levels: &mut [GrayPlane; 3]) {
    levels[0].width = w;
    levels[0].height = h;
    rgba_to_luma_u8(rgba, w, h, &mut levels[0].data);
    let (head, tail) = levels.split_at_mut(1);
    tail[0].downsample_from(&head[0]);
    let (mid, leaf) = tail.split_at_mut(1);
    leaf[0].downsample_from(&mid[0]);
}

fn build_coarse_level(
    plane: &GrayPlane,
    homog: &PlanarHomography,
    center: Vec2,
    level: usize,
    cols: usize,
    rows: usize,
) -> Option<Vec<CoarseTemplateSample>> {
    let scale_f = f64::from(1u32 << level);
    let offset = 0.5 * (scale_f - 1.0);
    let total = cols * rows;
    let mut raw = Vec::with_capacity(total);
    let mut sum = 0.0;
    for r in 0..rows {
        let v = -0.90 + 1.80 * (r as f64 + 0.5) / (rows as f64);
        for c in 0..cols {
            let u = -0.90 + 1.80 * (c as f64 + 0.5) / (cols as f64);
            let pt = homog.project(u, v)?;
            let level_x = (pt.x - offset) / scale_f;
            let level_y = (pt.y - offset) / scale_f;
            let val = plane.sample_bilinear(level_x, level_y);
            sum += val;
            raw.push((pt.x - center.x, pt.y - center.y, val));
        }
    }
    let mean = sum / (total as f64);
    let var_sum: f64 = raw.iter().map(|(_, _, val)| (val - mean).powi(2)).sum();
    let norm = var_sum.sqrt();
    if norm < 1e-4 {
        return None;
    }
    let inv_norm = 1.0 / norm;
    Some(
        raw.into_iter()
            .map(|(lx, ly, val)| CoarseTemplateSample {
                lx,
                ly,
                unit_norm: (val - mean) * inv_norm,
            })
            .collect(),
    )
}

fn build_template_grid(pyr: &[GrayPlane; 3], quad: [Vec2; 4]) -> Result<TemplateGrid, String> {
    if !is_valid_perspective_quad(quad) {
        return Err("anchor quad must be non-degenerate and convex".to_owned());
    }
    let plane = &pyr[0];
    let center = quad_center(quad);
    let homog = solve_planar_homography(quad, 1.0, 1.0)
        .ok_or_else(|| "unable to solve homography for anchor quad".to_owned())?;

    let edge_w = f64::midpoint(
        (quad[1].x - quad[0].x).hypot(quad[1].y - quad[0].y),
        (quad[2].x - quad[3].x).hypot(quad[2].y - quad[3].y),
    );
    let edge_h = f64::midpoint(
        (quad[3].x - quad[0].x).hypot(quad[3].y - quad[0].y),
        (quad[2].x - quad[1].x).hypot(quad[2].y - quad[1].y),
    );

    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let cols = if edge_w.is_finite() {
        edge_w.round().clamp(10.0, 28.0) as usize
    } else {
        10
    };
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let rows = if edge_h.is_finite() {
        edge_h.round().clamp(10.0, 24.0) as usize
    } else {
        10
    };

    let total = cols * rows;
    let mut samples = Vec::with_capacity(total);
    let mut sum = 0.0;
    for r in 0..rows {
        let v = -0.86 + 1.72 * (r as f64 + 0.5) / (rows as f64);
        for c in 0..cols {
            let u = -0.86 + 1.72 * (c as f64 + 0.5) / (cols as f64);
            let Some(pt) = homog.project(u, v) else {
                return Err("degenerate anchor homography".to_owned());
            };
            let val = plane.sample_bilinear(pt.x, pt.y);
            sum += val;
            samples.push(TemplateSample {
                u,
                v,
                lx: pt.x - center.x,
                ly: pt.y - center.y,
                intensity: val,
                unit_norm: 0.0,
            });
        }
    }

    let mean = sum / (total as f64);
    let mut var_sum = 0.0;
    for s in &samples {
        let d = s.intensity - mean;
        var_sum += d * d;
    }
    let norm = var_sum.sqrt();
    if norm < 1e-4 {
        return Err("anchor quad region is uniform and has insufficient texture".to_owned());
    }
    let inv_norm = 1.0 / norm;
    for s in &mut samples {
        s.unit_norm = (s.intensity - mean) * inv_norm;
    }
    let std_dev = (var_sum / (total as f64)).sqrt();

    let lvl1 = build_coarse_level(
        &pyr[1],
        &homog,
        center,
        1,
        (cols / 2).max(6),
        (rows / 2).max(6),
    )
    .unwrap_or_default();
    let lvl2 = build_coarse_level(
        &pyr[2],
        &homog,
        center,
        2,
        (cols / 4).max(5),
        (rows / 4).max(5),
    )
    .unwrap_or_default();

    Ok(TemplateGrid {
        samples,
        pyr_samples: [lvl1, lvl2],
        mean,
        std_dev,
    })
}

/// Stateful pyramidal planar tracker maintaining anchor template, pyramid scratch buffers, and motion state.
#[derive(Debug, Clone)]
pub struct SignTrackerSession {
    cfg: SignTrackConfig,
    width: u32,
    height: u32,
    anchor_quad: [Vec2; 4],
    anchor_center: Vec2,
    anchor_offsets: [Vec2; 4],
    template: TemplateGrid,
    last_good_frame: u32,
    last_good_quad: [Vec2; 4],
    last_good_center: Vec2,
    last_sim_ab: (f64, f64),
    last_homog: Option<PlanarHomography>,
    velocity: Vec2,
    was_occluded: bool,
    work_pyr: [GrayPlane; 3],
    sample_buf: Vec<f64>,
    grad_x_buf: Vec<f64>,
    grad_y_buf: Vec<f64>,
}

impl SignTrackerSession {
    /// Initializes a tracker session on the given `anchor_frame` and `[TL, TR, BR, BL]` `anchor_quad`.
    pub fn new(
        anchor_frame: u32,
        anchor_quad: [Vec2; 4],
        anchor_rgba: &[u8],
        w: u32,
        h: u32,
        cfg: SignTrackConfig,
    ) -> Result<Self, String> {
        let _ = validate_frame_buffer(anchor_rgba, w, h)?;
        let mut work_pyr = [
            GrayPlane::default(),
            GrayPlane::default(),
            GrayPlane::default(),
        ];
        build_pyramid(anchor_rgba, w, h, &mut work_pyr);
        let template = build_template_grid(&work_pyr, anchor_quad)?;
        let anchor_center = quad_center(anchor_quad);
        let anchor_offsets = [
            Vec2::new(
                anchor_quad[0].x - anchor_center.x,
                anchor_quad[0].y - anchor_center.y,
            ),
            Vec2::new(
                anchor_quad[1].x - anchor_center.x,
                anchor_quad[1].y - anchor_center.y,
            ),
            Vec2::new(
                anchor_quad[2].x - anchor_center.x,
                anchor_quad[2].y - anchor_center.y,
            ),
            Vec2::new(
                anchor_quad[3].x - anchor_center.x,
                anchor_quad[3].y - anchor_center.y,
            ),
        ];
        let last_homog = solve_planar_homography(anchor_quad, 1.0, 1.0);
        let sample_len = template.samples.len();

        Ok(Self {
            cfg,
            width: w,
            height: h,
            anchor_quad,
            anchor_center,
            anchor_offsets,
            template,
            last_good_frame: anchor_frame,
            last_good_quad: anchor_quad,
            last_good_center: anchor_center,
            last_sim_ab: (1.0, 0.0),
            last_homog,
            velocity: Vec2::new(0.0, 0.0),
            was_occluded: false,
            work_pyr,
            sample_buf: vec![0.0; sample_len],
            grad_x_buf: vec![0.0; sample_len],
            grad_y_buf: vec![0.0; sample_len],
        })
    }

    /// Returns the original anchor `[TL, TR, BR, BL]` quad with which this session was initialized
    /// (scale & rotation metrics remain relative to this initial anchor across manual re-anchors).
    #[inline]
    #[must_use]
    pub const fn anchor_quad(&self) -> [Vec2; 4] {
        self.anchor_quad
    }

    /// Computes `(scale_x, scale_y, rotation_deg)` of `current` quad relative to `anchor` quad.
    #[inline]
    #[must_use]
    pub fn compute_quad_metrics(anchor: [Vec2; 4], current: [Vec2; 4]) -> (f64, f64, f64) {
        quad_metrics(anchor, current)
    }

    /// Re-anchors tracking at an intermediate keyframe after a manual user quad correction,
    /// returning the updated `(scale_x, scale_y, rotation_deg)` relative to [`Self::anchor_quad`].
    ///
    /// Returns an `Err` if `frame_rgba` is invalid, `corrected_quad` is non-convex / degenerate,
    /// or the region has insufficient texture contrast (leaving the session unmodified on error).
    pub fn try_correct_frame_quad(
        &mut self,
        frame: u32,
        corrected_quad: [Vec2; 4],
        frame_rgba: &[u8],
        w: u32,
        h: u32,
    ) -> Result<(f64, f64, f64), String> {
        validate_frame_buffer(frame_rgba, w, h)?;
        build_pyramid(frame_rgba, w, h, &mut self.work_pyr);
        let new_template = build_template_grid(&self.work_pyr, corrected_quad)?;
        self.width = w;
        self.height = h;
        self.anchor_center = quad_center(corrected_quad);
        self.anchor_offsets = [
            Vec2::new(
                corrected_quad[0].x - self.anchor_center.x,
                corrected_quad[0].y - self.anchor_center.y,
            ),
            Vec2::new(
                corrected_quad[1].x - self.anchor_center.x,
                corrected_quad[1].y - self.anchor_center.y,
            ),
            Vec2::new(
                corrected_quad[2].x - self.anchor_center.x,
                corrected_quad[2].y - self.anchor_center.y,
            ),
            Vec2::new(
                corrected_quad[3].x - self.anchor_center.x,
                corrected_quad[3].y - self.anchor_center.y,
            ),
        ];
        self.template = new_template;
        let len = self.template.samples.len();
        self.sample_buf.resize(len, 0.0);
        self.grad_x_buf.resize(len, 0.0);
        self.grad_y_buf.resize(len, 0.0);
        self.last_good_frame = frame;
        self.last_good_quad = corrected_quad;
        self.last_good_center = self.anchor_center;
        self.last_sim_ab = (1.0, 0.0);
        self.last_homog = solve_planar_homography(corrected_quad, 1.0, 1.0);
        self.velocity = Vec2::new(0.0, 0.0);
        self.was_occluded = false;
        Ok(quad_metrics(self.anchor_quad, corrected_quad))
    }

    /// Legacy infallible compatibility wrapper; new callers should prefer
    /// [`Self::try_correct_frame_quad`] so degenerate quads / flat patches can be reported.
    pub fn correct_frame_quad(
        &mut self,
        frame: u32,
        corrected_quad: [Vec2; 4],
        frame_rgba: &[u8],
        w: u32,
        h: u32,
    ) {
        if self
            .try_correct_frame_quad(frame, corrected_quad, frame_rgba, w, h)
            .is_err()
        {
            // Compatibility wrapper preserves session state on invalid re-anchor.
        }
    }

    fn predict_and_coarse_search(&self) -> (Vec2, (f64, f64), f64) {
        let pred_weight = self.effective_velocity_weight();
        let pred_center = if self.was_occluded {
            self.last_good_center
        } else {
            let raw_x = self.last_good_center.x + self.velocity.x * pred_weight;
            let raw_y = self.last_good_center.y + self.velocity.y * pred_weight;
            let px = if raw_x.is_finite() {
                raw_x
            } else if self.last_good_center.x.is_finite() {
                self.last_good_center.x
            } else {
                0.0
            };
            let py = if raw_y.is_finite() {
                raw_y
            } else if self.last_good_center.y.is_finite() {
                self.last_good_center.y
            } else {
                0.0
            };
            Vec2::new(
                px.clamp(0.0, f64::from(self.width.saturating_sub(1))),
                py.clamp(0.0, f64::from(self.height.saturating_sub(1))),
            )
        };

        let base_radius = self.effective_search_radius();
        let mut best_sim =
            self.search_similarity_coarse(pred_center, base_radius, self.last_sim_ab);

        if best_sim.2 < f64::from(self.cfg.occluded_threshold) && self.cfg.reacquire_on_occlusion {
            let wide_radius = if base_radius.is_finite() {
                (base_radius * 2.5).clamp(64.0, 160.0)
            } else {
                64.0
            };
            let re_last =
                self.search_similarity_coarse(self.last_good_center, wide_radius, (1.0, 0.0));
            if re_last.2 > best_sim.2 {
                best_sim = re_last;
            }
            if best_sim.2 < f64::from(self.cfg.occluded_threshold)
                && self.last_good_center.dist_sq(self.anchor_center) > 4.0
            {
                let re_anc =
                    self.search_similarity_coarse(self.anchor_center, wide_radius, (1.0, 0.0));
                if re_anc.2 > best_sim.2 {
                    best_sim = re_anc;
                }
            }
        }
        best_sim
    }

    /// Tracks the anchor region into `frame_rgba` (`w x h`), reusing internal pyramid buffers.
    pub fn track_step(
        &mut self,
        frame: u32,
        time_ms: i64,
        frame_rgba: &[u8],
        w: u32,
        h: u32,
    ) -> TrackedFramePose {
        if validate_frame_buffer(frame_rgba, w, h).is_err() || w != self.width || h != self.height {
            return self.held_occluded_pose(frame, time_ms);
        }
        build_pyramid(frame_rgba, w, h, &mut self.work_pyr);

        let best_sim = self.predict_and_coarse_search();
        if best_sim.2 < f64::from(self.cfg.occluded_threshold) {
            self.was_occluded = true;
            return self.held_occluded_pose(frame, time_ms);
        }

        let (center, sim_ab, zncc, final_quad, final_homog) = match self.cfg.model {
            TrackModel::Translation => {
                let (cx, cy, score) = self.refine_translation_lk(best_sim.0);
                let quad = [
                    Vec2::new(cx + self.anchor_offsets[0].x, cy + self.anchor_offsets[0].y),
                    Vec2::new(cx + self.anchor_offsets[1].x, cy + self.anchor_offsets[1].y),
                    Vec2::new(cx + self.anchor_offsets[2].x, cy + self.anchor_offsets[2].y),
                    Vec2::new(cx + self.anchor_offsets[3].x, cy + self.anchor_offsets[3].y),
                ];
                (Vec2::new(cx, cy), (1.0, 0.0), score, quad, None)
            }
            TrackModel::SimilarityScaleRotate => {
                let (cx, cy, sa, sb, score) = self.refine_similarity_lk(best_sim.0, best_sim.1);
                let quad = self.quad_from_similarity(cx, cy, sa, sb);
                (Vec2::new(cx, cy), (sa, sb), score, quad, None)
            }
            TrackModel::PerspectiveQuad => {
                let (cx, cy, sa, sb, sim_score) = self.refine_similarity_lk(best_sim.0, best_sim.1);
                let sim_quad = self.quad_from_similarity(cx, cy, sa, sb);
                let (quad, homog, p_score) =
                    self.refine_perspective_lk(sim_quad, sim_score, best_sim.0);
                (quad_center(quad), (sa, sb), p_score, quad, Some(homog))
            }
        };

        #[allow(clippy::cast_possible_truncation)]
        let confidence = FrameConfidence::from_score(
            zncc as f32,
            self.cfg.tracked_threshold,
            self.cfg.occluded_threshold,
        );
        if confidence.is_occluded() {
            self.was_occluded = true;
            return self.held_occluded_pose(frame, time_ms);
        }

        let delta_vel = Vec2::new(
            center.x - self.last_good_center.x,
            center.y - self.last_good_center.y,
        );
        if self.was_occluded || frame == self.last_good_frame {
            self.velocity = Vec2::new(0.0, 0.0);
        } else {
            self.velocity = Vec2::new(
                f64::midpoint(self.velocity.x, delta_vel.x),
                f64::midpoint(self.velocity.y, delta_vel.y),
            );
        }
        self.was_occluded = false;
        self.last_good_frame = frame;
        self.last_good_quad = final_quad;
        self.last_good_center = center;
        self.last_sim_ab = sim_ab;
        self.last_homog = final_homog.or_else(|| solve_planar_homography(final_quad, 1.0, 1.0));

        let (scale_x, scale_y, rotation_deg) = quad_metrics(self.anchor_quad, final_quad);
        TrackedFramePose {
            frame,
            time_ms,
            quad: final_quad,
            center,
            scale_x,
            scale_y,
            rotation_deg,
            confidence,
        }
    }

    fn held_occluded_pose(&self, frame: u32, time_ms: i64) -> TrackedFramePose {
        let (scale_x, scale_y, rotation_deg) = quad_metrics(self.anchor_quad, self.last_good_quad);
        TrackedFramePose {
            frame,
            time_ms,
            quad: self.last_good_quad,
            center: self.last_good_center,
            scale_x,
            scale_y,
            rotation_deg,
            confidence: FrameConfidence::Occluded,
        }
    }

    fn effective_search_radius(&self) -> f64 {
        if let Some(custom) = self.cfg.search_radius_px
            && custom.is_finite()
        {
            return f64::from(custom.clamp(4.0, 320.0));
        }
        match self.cfg.profile {
            TrackProfile::StaticSign => 14.0,
            TrackProfile::SmoothPan => 32.0,
            TrackProfile::FastMotion => 72.0,
            TrackProfile::FadeTolerant => 40.0,
        }
    }

    fn effective_velocity_weight(&self) -> f64 {
        let base = if self.cfg.velocity_weight.is_finite() {
            f64::from(self.cfg.velocity_weight.clamp(0.0, 1.0))
        } else {
            0.0
        };
        match self.cfg.profile {
            TrackProfile::StaticSign => base * 0.25,
            TrackProfile::SmoothPan | TrackProfile::FadeTolerant => base,
            TrackProfile::FastMotion => base.max(0.85),
        }
    }

    fn min_patch_std(&self) -> f64 {
        match self.cfg.profile {
            TrackProfile::FadeTolerant => 0.75,
            _ => 1.5,
        }
    }

    fn quad_from_similarity(&self, cx: f64, cy: f64, sa: f64, sb: f64) -> [Vec2; 4] {
        [
            Vec2::new(
                cx + sa * self.anchor_offsets[0].x - sb * self.anchor_offsets[0].y,
                cy + sb * self.anchor_offsets[0].x + sa * self.anchor_offsets[0].y,
            ),
            Vec2::new(
                cx + sa * self.anchor_offsets[1].x - sb * self.anchor_offsets[1].y,
                cy + sb * self.anchor_offsets[1].x + sa * self.anchor_offsets[1].y,
            ),
            Vec2::new(
                cx + sa * self.anchor_offsets[2].x - sb * self.anchor_offsets[2].y,
                cy + sb * self.anchor_offsets[2].x + sa * self.anchor_offsets[2].y,
            ),
            Vec2::new(
                cx + sa * self.anchor_offsets[3].x - sb * self.anchor_offsets[3].y,
                cy + sb * self.anchor_offsets[3].x + sa * self.anchor_offsets[3].y,
            ),
        ]
    }

    fn eval_zncc_similarity_level(
        &self,
        level: usize,
        center_lvl: Vec2,
        sa: f64,
        sb: f64,
        use_coarse_pyr: bool,
    ) -> f64 {
        let plane = &self.work_pyr[level];
        let inv_scale: f64 = match level {
            0 => 1.0,
            1 => 0.5,
            _ => 0.25,
        };
        let min_std = self.min_patch_std() * inv_scale.max(0.5);

        let mut sum_i = 0.0;
        let mut sum_ii = 0.0;
        let mut dot_ti = 0.0;
        let mut count = 0usize;

        if use_coarse_pyr && level > 0 && !self.template.pyr_samples[level - 1].is_empty() {
            for s in &self.template.pyr_samples[level - 1] {
                let px = center_lvl.x + (sa * s.lx - sb * s.ly) * inv_scale;
                let py = center_lvl.y + (sb * s.lx + sa * s.ly) * inv_scale;
                let val = plane.sample_bilinear(px, py);
                sum_i += val;
                sum_ii += val * val;
                dot_ti += s.unit_norm * val;
                count += 1;
            }
        } else {
            for s in &self.template.samples {
                let px = center_lvl.x + (sa * s.lx - sb * s.ly) * inv_scale;
                let py = center_lvl.y + (sb * s.lx + sa * s.ly) * inv_scale;
                let val = plane.sample_bilinear(px, py);
                sum_i += val;
                sum_ii += val * val;
                dot_ti += s.unit_norm * val;
                count += 1;
            }
        }

        if count == 0 {
            return -1.0;
        }
        let n = count as f64;
        let mean_i = sum_i / n;
        let var_i = (sum_ii - sum_i * mean_i).max(0.0);
        if (var_i / n).sqrt() < min_std {
            return -1.0;
        }
        let denom = var_i.sqrt();
        if denom > 1e-9 {
            (dot_ti / denom).clamp(-1.0, 1.0)
        } else {
            -1.0
        }
    }

    fn search_level_grid(
        &self,
        level: usize,
        center_lvl: Vec2,
        max_offset: i32,
        stride: i32,
        sim_ab: (f64, f64),
        coarse_only: bool,
    ) -> (i32, i32, f64) {
        let (sa, sb) = sim_ab;
        let mut best_col = 0i32;
        let mut best_row = 0i32;
        let mut best_score = -2.0;
        let mut row = -max_offset;
        while row <= max_offset {
            let mut col = -max_offset;
            while col <= max_offset {
                let score = self.eval_zncc_similarity_level(
                    level,
                    Vec2::new(center_lvl.x + f64::from(col), center_lvl.y + f64::from(row)),
                    sa,
                    sb,
                    coarse_only,
                );
                if score > best_score {
                    best_score = score;
                    best_col = col;
                    best_row = row;
                }
                col += stride;
            }
            row += stride;
        }
        (best_col, best_row, best_score)
    }

    #[allow(clippy::cast_possible_truncation)]
    fn search_similarity_coarse(
        &self,
        center_guess: Vec2,
        radius_px: f64,
        sim_ab: (f64, f64),
    ) -> (Vec2, (f64, f64), f64) {
        let (sa, sb) = sim_ab;
        let start_lvl = if radius_px >= 24.0 { 2 } else { 1 };
        let scale_f = f64::from(1u32 << start_lvl);
        let start_offset = 0.5 * (scale_f - 1.0);
        let max_dx = (radius_px / scale_f).ceil() as i32;
        let stride = if max_dx > 12 { 2 } else { 1 };
        let start_base = Vec2::new(
            (center_guess.x - start_offset) / scale_f,
            (center_guess.y - start_offset) / scale_f,
        );

        let (mut best_col, mut best_row, mut best_score) =
            self.search_level_grid(start_lvl, start_base, max_dx, stride, sim_ab, true);

        if stride > 1 {
            let (fx, fy, f_score) = self.search_level_grid(
                start_lvl,
                Vec2::new(
                    start_base.x + f64::from(best_col),
                    start_base.y + f64::from(best_row),
                ),
                1,
                1,
                sim_ab,
                true,
            );
            if f_score >= best_score {
                best_col += fx;
                best_row += fy;
                best_score = f_score;
            }
        }

        let mut cur_x = (start_base.x + f64::from(best_col)) * scale_f + start_offset;
        let mut cur_y = (start_base.y + f64::from(best_row)) * scale_f + start_offset;
        for lvl in (0..start_lvl).rev() {
            let lvl_scale = f64::from(1u32 << lvl);
            let lvl_offset = 0.5 * (lvl_scale - 1.0);
            let lvl_base = Vec2::new(
                (cur_x - lvl_offset) / lvl_scale,
                (cur_y - lvl_offset) / lvl_scale,
            );
            let (odx, ody, l_score) = self.search_level_grid(lvl, lvl_base, 3, 1, sim_ab, lvl > 0);
            cur_x = (lvl_base.x + f64::from(odx)) * lvl_scale + lvl_offset;
            cur_y = (lvl_base.y + f64::from(ody)) * lvl_scale + lvl_offset;
            best_score = l_score;
        }

        let s_l = self.eval_zncc_similarity_level(0, Vec2::new(cur_x - 1.0, cur_y), sa, sb, false);
        let s_r = self.eval_zncc_similarity_level(0, Vec2::new(cur_x + 1.0, cur_y), sa, sb, false);
        let s_u = self.eval_zncc_similarity_level(0, Vec2::new(cur_x, cur_y - 1.0), sa, sb, false);
        let s_d = self.eval_zncc_similarity_level(0, Vec2::new(cur_x, cur_y + 1.0), sa, sb, false);
        let denom_x = 2.0 * (s_l - 2.0 * best_score + s_r);
        let denom_y = 2.0 * (s_u - 2.0 * best_score + s_d);
        let sub_x = if denom_x < -1e-6 {
            ((s_l - s_r) / denom_x).clamp(-0.5, 0.5)
        } else {
            0.0
        };
        let sub_y = if denom_y < -1e-6 {
            ((s_u - s_d) / denom_y).clamp(-0.5, 0.5)
        } else {
            0.0
        };
        let refined_s = self.eval_zncc_similarity_level(
            0,
            Vec2::new(cur_x + sub_x, cur_y + sub_y),
            sa,
            sb,
            false,
        );
        if refined_s > best_score {
            (Vec2::new(cur_x + sub_x, cur_y + sub_y), sim_ab, refined_s)
        } else {
            (Vec2::new(cur_x, cur_y), sim_ab, best_score)
        }
    }

    fn refine_translation_lk(&mut self, start: Vec2) -> (f64, f64, f64) {
        let mut cx = start.x;
        let mut cy = start.y;
        let mut best_zncc = self.eval_zncc_similarity_level(0, Vec2::new(cx, cy), 1.0, 0.0, false);
        let min_std = self.min_patch_std();

        for _ in 0..8 {
            let Some((gain, mean_i)) = self.fill_sim_samples(cx, cy, 1.0, 0.0, min_std) else {
                break;
            };
            let mut h00 = 1e-4;
            let mut h01 = 0.0;
            let mut h11 = 1e-4;
            let mut b0 = 0.0;
            let mut b1 = 0.0;

            for (idx, s) in self.template.samples.iter().enumerate() {
                let i_match = (self.sample_buf[idx] - mean_i) * gain + self.template.mean;
                let err = s.intensity - i_match;
                let gx = self.grad_x_buf[idx] * gain;
                let gy = self.grad_y_buf[idx] * gain;
                h00 += gx * gx;
                h01 += gx * gy;
                h11 += gy * gy;
                b0 += gx * err;
                b1 += gy * err;
            }
            let det = h00 * h11 - h01 * h01;
            if det.abs() < 1e-9 {
                break;
            }
            let dx = ((b0 * h11 - b1 * h01) / det).clamp(-2.5, 2.5);
            let dy = ((h00 * b1 - h01 * b0) / det).clamp(-2.5, 2.5);
            if dx.hypot(dy) < 1e-3 {
                break;
            }
            let mut accepted = false;
            for step in [1.0, 0.5, 0.25] {
                let cand_s = self.eval_zncc_similarity_level(
                    0,
                    Vec2::new(cx + dx * step, cy + dy * step),
                    1.0,
                    0.0,
                    false,
                );
                if cand_s > best_zncc {
                    cx += dx * step;
                    cy += dy * step;
                    best_zncc = cand_s;
                    accepted = true;
                    break;
                }
            }
            if !accepted {
                break;
            }
        }
        (cx, cy, best_zncc)
    }

    fn refine_similarity_lk(
        &mut self,
        start: Vec2,
        sim_ab: (f64, f64),
    ) -> (f64, f64, f64, f64, f64) {
        let mut cx = start.x;
        let mut cy = start.y;
        let mut sa = sim_ab.0;
        let mut sb = sim_ab.1;
        let mut best_zncc = self.eval_zncc_similarity_level(0, Vec2::new(cx, cy), sa, sb, false);
        let min_std = self.min_patch_std();

        for _ in 0..12 {
            let Some((gain, mean_i)) = self.fill_sim_samples(cx, cy, sa, sb, min_std) else {
                break;
            };
            let mut mat = [[0.0_f64; 4]; 4];
            let mut rhs = [0.0_f64; 4];
            for (idx, s) in self.template.samples.iter().enumerate() {
                let i_match = (self.sample_buf[idx] - mean_i) * gain + self.template.mean;
                let err = s.intensity - i_match;
                let gx = self.grad_x_buf[idx] * gain;
                let gy = self.grad_y_buf[idx] * gain;
                let sd = [gx, gy, gx * s.lx + gy * s.ly, -gx * s.ly + gy * s.lx];
                for r in 0..4 {
                    rhs[r] += sd[r] * err;
                    for c in 0..4 {
                        mat[r][c] += sd[r] * sd[c];
                    }
                }
            }
            for (r, row) in mat.iter_mut().enumerate() {
                row[r] += row[r].max(1.0) * 1e-3;
            }
            let Some(delta) = solve_linear_system::<4>(mat, rhs) else {
                break;
            };
            let dx = delta[0].clamp(-3.0, 3.0);
            let dy = delta[1].clamp(-3.0, 3.0);
            let da = delta[2].clamp(-0.08, 0.08);
            let db = delta[3].clamp(-0.08, 0.08);
            if !(0.25..=4.0).contains(&(sa + da).hypot(sb + db)) {
                break;
            }
            let cand_s = self.eval_zncc_similarity_level(
                0,
                Vec2::new(cx + dx, cy + dy),
                sa + da,
                sb + db,
                false,
            );
            if cand_s + 1e-5 >= best_zncc {
                cx += dx;
                cy += dy;
                sa += da;
                sb += db;
                best_zncc = cand_s;
                if dx.hypot(dy) < 5e-3 && da.hypot(db) < 2e-4 {
                    break;
                }
            } else {
                let half_s = self.eval_zncc_similarity_level(
                    0,
                    Vec2::new(cx + 0.5 * dx, cy + 0.5 * dy),
                    sa + 0.5 * da,
                    sb + 0.5 * db,
                    false,
                );
                if half_s > best_zncc {
                    cx += 0.5 * dx;
                    cy += 0.5 * dy;
                    sa += 0.5 * da;
                    sb += 0.5 * db;
                    best_zncc = half_s;
                } else {
                    break;
                }
            }
        }
        (cx, cy, sa, sb, best_zncc)
    }

    fn init_perspective_guess(
        &self,
        sim_quad: [Vec2; 4],
        sim_score: f64,
        coarse_center: Vec2,
    ) -> Option<([Vec2; 4], PlanarHomography, f64)> {
        let mut best_quad = sim_quad;
        let mut best_homog = solve_planar_homography(sim_quad, 1.0, 1.0)?;
        let mut best_score = self.eval_zncc_homography(&best_homog).max(sim_score);

        if self.last_homog.is_some() {
            let dx = coarse_center.x - self.last_good_center.x;
            let dy = coarse_center.y - self.last_good_center.y;
            let shifted_quad = [
                Vec2::new(self.last_good_quad[0].x + dx, self.last_good_quad[0].y + dy),
                Vec2::new(self.last_good_quad[1].x + dx, self.last_good_quad[1].y + dy),
                Vec2::new(self.last_good_quad[2].x + dx, self.last_good_quad[2].y + dy),
                Vec2::new(self.last_good_quad[3].x + dx, self.last_good_quad[3].y + dy),
            ];
            if let Some(shifted_h) = solve_planar_homography(shifted_quad, 1.0, 1.0) {
                let shifted_s = self.eval_zncc_homography(&shifted_h);
                if shifted_s > best_score {
                    best_score = shifted_s;
                    best_quad = shifted_quad;
                    best_homog = shifted_h;
                }
            }
        }
        Some((best_quad, best_homog, best_score))
    }

    fn refine_perspective_lk(
        &mut self,
        sim_quad: [Vec2; 4],
        sim_score: f64,
        coarse_center: Vec2,
    ) -> ([Vec2; 4], PlanarHomography, f64) {
        let Some((mut best_quad, mut best_homog, mut best_score)) =
            self.init_perspective_guess(sim_quad, sim_score, coarse_center)
        else {
            return (
                sim_quad,
                PlanarHomography {
                    h: [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0],
                },
                sim_score,
            );
        };

        let min_std = self.min_patch_std();
        let mut lambda = 1e-3;
        for _ in 0..14 {
            let Some((gain, mean_i)) = self.fill_homog_samples(&best_homog, min_std) else {
                break;
            };
            let mut mat = [[0.0_f64; 8]; 8];
            let mut rhs = [0.0_f64; 8];
            let h = &best_homog.h;
            for (idx, s) in self.template.samples.iter().enumerate() {
                let denom = h[6] * s.u + h[7] * s.v + 1.0;
                if denom.abs() < 1e-4 {
                    continue;
                }
                let inv_d = 1.0 / denom;
                let px = (h[0] * s.u + h[1] * s.v + h[2]) * inv_d;
                let py = (h[3] * s.u + h[4] * s.v + h[5]) * inv_d;
                let err =
                    s.intensity - ((self.sample_buf[idx] - mean_i) * gain + self.template.mean);
                let grad_u = self.grad_x_buf[idx] * gain * inv_d;
                let grad_v = self.grad_y_buf[idx] * gain * inv_d;
                let p_dot = grad_u * px + grad_v * py;
                let sd = [
                    grad_u * s.u,
                    grad_u * s.v,
                    grad_u,
                    grad_v * s.u,
                    grad_v * s.v,
                    grad_v,
                    -p_dot * s.u,
                    -p_dot * s.v,
                ];
                for r in 0..8 {
                    rhs[r] += sd[r] * err;
                    for c in 0..8 {
                        mat[r][c] += sd[r] * sd[c];
                    }
                }
            }
            for (r, row) in mat.iter_mut().enumerate() {
                row[r] += row[r].max(1e-6) * lambda;
            }
            let Some(delta) = solve_linear_system::<8>(mat, rhs) else {
                break;
            };
            let cand_h = PlanarHomography {
                h: [
                    h[0] + delta[0],
                    h[1] + delta[1],
                    h[2] + delta[2],
                    h[3] + delta[3],
                    h[4] + delta[4],
                    h[5] + delta[5],
                    h[6] + delta[6],
                    h[7] + delta[7],
                ],
            };
            let (Some(c0), Some(c1), Some(c2), Some(c3)) = (
                cand_h.project(CORNER_UV[0].x, CORNER_UV[0].y),
                cand_h.project(CORNER_UV[1].x, CORNER_UV[1].y),
                cand_h.project(CORNER_UV[2].x, CORNER_UV[2].y),
                cand_h.project(CORNER_UV[3].x, CORNER_UV[3].y),
            ) else {
                lambda *= 10.0;
                continue;
            };
            let cand_quad = [c0, c1, c2, c3];
            if !homog_corners_valid(&cand_h) || !is_valid_perspective_quad(cand_quad) {
                lambda *= 10.0;
                continue;
            }
            let cand_s = self.eval_zncc_homography(&cand_h);
            if cand_s > best_score {
                best_score = cand_s;
                best_homog = cand_h;
                best_quad = cand_quad;
                lambda = (lambda * 0.5).max(1e-5);
                if delta[2].hypot(delta[5]) < 1e-2 && delta[6].hypot(delta[7]) < 1e-5 {
                    break;
                }
            } else {
                lambda *= 5.0;
                if lambda > 1e2 {
                    break;
                }
            }
        }
        (best_quad, best_homog, best_score)
    }

    fn fill_sim_samples(
        &mut self,
        cx: f64,
        cy: f64,
        sa: f64,
        sb: f64,
        min_std: f64,
    ) -> Option<(f64, f64)> {
        let plane = &self.work_pyr[0];
        let n = self.template.samples.len() as f64;
        let mut sum = 0.0;
        let mut sum_sq = 0.0;
        for (idx, s) in self.template.samples.iter().enumerate() {
            let px = cx + sa * s.lx - sb * s.ly;
            let py = cy + sb * s.lx + sa * s.ly;
            let (val, gx, gy) = plane.sample_with_grad(px, py);
            self.sample_buf[idx] = val;
            self.grad_x_buf[idx] = gx;
            self.grad_y_buf[idx] = gy;
            sum += val;
            sum_sq += val * val;
        }
        let mean_i = sum / n;
        let std_i = ((sum_sq - sum * mean_i).max(0.0) / n).sqrt();
        if std_i < min_std {
            return None;
        }
        Some((self.template.std_dev / std_i, mean_i))
    }

    fn fill_homog_samples(&mut self, homog: &PlanarHomography, min_std: f64) -> Option<(f64, f64)> {
        let plane = &self.work_pyr[0];
        let n = self.template.samples.len() as f64;
        let mut sum = 0.0;
        let mut sum_sq = 0.0;
        for (idx, s) in self.template.samples.iter().enumerate() {
            let pt = homog.project(s.u, s.v)?;
            let (val, gx, gy) = plane.sample_with_grad(pt.x, pt.y);
            self.sample_buf[idx] = val;
            self.grad_x_buf[idx] = gx;
            self.grad_y_buf[idx] = gy;
            sum += val;
            sum_sq += val * val;
        }
        let mean_i = sum / n;
        let std_i = ((sum_sq - sum * mean_i).max(0.0) / n).sqrt();
        if std_i < min_std {
            return None;
        }
        Some((self.template.std_dev / std_i, mean_i))
    }

    fn eval_zncc_homography(&self, homog: &PlanarHomography) -> f64 {
        let plane = &self.work_pyr[0];
        let min_std = self.min_patch_std();
        let n = self.template.samples.len() as f64;
        let mut sum_i = 0.0;
        let mut sum_ii = 0.0;
        let mut dot_ti = 0.0;
        for s in &self.template.samples {
            let Some(pt) = homog.project(s.u, s.v) else {
                return -1.0;
            };
            let val = plane.sample_bilinear(pt.x, pt.y);
            sum_i += val;
            sum_ii += val * val;
            dot_ti += s.unit_norm * val;
        }
        let mean_i = sum_i / n;
        let var_i = (sum_ii - sum_i * mean_i).max(0.0);
        if (var_i / n).sqrt() < min_std {
            return -1.0;
        }
        let denom = var_i.sqrt();
        if denom > 1e-9 {
            (dot_ti / denom).clamp(-1.0, 1.0)
        } else {
            -1.0
        }
    }
}

#[inline]
fn homog_corners_valid(homog: &PlanarHomography) -> bool {
    let h = &homog.h;
    for c in CORNER_UV {
        let w = h[6] * c.x + h[7] * c.y + 1.0;
        if !w.is_finite() || w <= 1e-3 {
            return false;
        }
    }
    true
}

fn solve_linear_system<const N: usize>(mut a: [[f64; N]; N], mut b: [f64; N]) -> Option<[f64; N]> {
    for col in 0..N {
        let mut piv_row = col;
        let mut max_abs = a[col][col].abs();
        for (row_idx, row) in a.iter().enumerate().skip(col + 1) {
            let val = row[col].abs();
            if val > max_abs {
                max_abs = val;
                piv_row = row_idx;
            }
        }
        if !max_abs.is_finite() || max_abs < 1e-12 {
            return None;
        }
        if piv_row != col {
            a.swap(col, piv_row);
            b.swap(col, piv_row);
        }
        let inv_piv = 1.0 / a[col][col];
        for elem in a[col].iter_mut().skip(col) {
            *elem *= inv_piv;
        }
        b[col] *= inv_piv;
        for row_idx in 0..N {
            if row_idx == col {
                continue;
            }
            let factor = a[row_idx][col];
            if factor.abs() < 1e-15 {
                continue;
            }
            for k in col..N {
                a[row_idx][k] -= factor * a[col][k];
            }
            b[row_idx] -= factor * b[col];
        }
    }
    if b.iter().all(|v| v.is_finite()) {
        Some(b)
    } else {
        None
    }
}

#[inline]
fn map_uv_to_quad(quad: [Vec2; 4], homog: Option<&PlanarHomography>, u: f64, v: f64) -> Vec2 {
    if let Some(h_mat) = homog
        && let Some(pt) = h_mat.project(u, v)
    {
        return pt;
    }
    let tx = f64::midpoint(u, 1.0);
    let ty = f64::midpoint(v, 1.0);
    let top_x = quad[0].x + (quad[1].x - quad[0].x) * tx;
    let top_y = quad[0].y + (quad[1].y - quad[0].y) * tx;
    let bot_x = quad[3].x + (quad[2].x - quad[3].x) * tx;
    let bot_y = quad[3].y + (quad[2].y - quad[3].y) * tx;
    Vec2::new(top_x + (bot_x - top_x) * ty, top_y + (bot_y - top_y) * ty)
}

fn sample_rgba_bilinear(rgba: &[u8], w: u32, h: u32, px: f64, py: f64) -> [u8; 4] {
    if w == 0
        || h == 0
        || rgba.len() < (w as usize) * (h as usize) * 4
        || !px.is_finite()
        || !py.is_finite()
    {
        return [0, 0, 0, 0];
    }
    let max_x = f64::from(w - 1);
    let max_y = f64::from(h - 1);
    let cx = px.clamp(0.0, max_x);
    let cy = py.clamp(0.0, max_y);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let x0 = (cx.floor() as usize).min(w as usize - 1);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let y0 = (cy.floor() as usize).min(h as usize - 1);
    let x1 = (x0 + 1).min(w as usize - 1);
    let y1 = (y0 + 1).min(h as usize - 1);
    let fx = cx - x0 as f64;
    let fy = cy - y0 as f64;
    let stride = w as usize * 4;
    let i00 = y0 * stride + x0 * 4;
    let i10 = y0 * stride + x1 * 4;
    let i01 = y1 * stride + x0 * 4;
    let i11 = y1 * stride + x1 * 4;
    let mut out = [0u8; 4];
    for ch in 0..4 {
        let v00 = f64::from(rgba[i00 + ch]);
        let v10 = f64::from(rgba[i10 + ch]);
        let v01 = f64::from(rgba[i01 + ch]);
        let v11 = f64::from(rgba[i11 + ch]);
        let top = v00 + (v10 - v00) * fx;
        let bot = v01 + (v11 - v01) * fx;
        let val = top + (bot - top) * fy;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        {
            out[ch] = val.round().clamp(0.0, 255.0) as u8;
        }
    }
    out
}

/// Rectifies a perspective `quad` (`[TL, TR, BR, BL]`) into a flat `out_w x out_h` `RGBA8` thumbnail.
#[must_use]
pub fn rectify_quad_rgba(
    frame_rgba: &[u8],
    w: u32,
    h: u32,
    quad: [Vec2; 4],
    out_w: u32,
    out_h: u32,
) -> Vec<u8> {
    if out_w == 0 || out_h == 0 || validate_frame_buffer(frame_rgba, w, h).is_err() {
        return Vec::new();
    }
    let out_len = (out_w as usize)
        .saturating_mul(out_h as usize)
        .saturating_mul(4);
    let mut out = Vec::with_capacity(out_len);
    let homog = solve_planar_homography(quad, 1.0, 1.0);
    for oy in 0..out_h {
        let v = 2.0 * (f64::from(oy) + 0.5) / f64::from(out_h) - 1.0;
        for ox in 0..out_w {
            let u = 2.0 * (f64::from(ox) + 0.5) / f64::from(out_w) - 1.0;
            let src = map_uv_to_quad(quad, homog.as_ref(), u, v);
            let px = sample_rgba_bilinear(frame_rgba, w, h, src.x, src.y);
            out.extend_from_slice(&px);
        }
    }
    out
}

/// Estimates ASS `\blur` sigma in `0.4..=6.0` from edge sharpness inside `quad`.
#[must_use]
pub fn estimate_region_blur_sigma(frame_rgba: &[u8], w: u32, h: u32, quad: [Vec2; 4]) -> f32 {
    const GRID: usize = 40;
    if validate_frame_buffer(frame_rgba, w, h).is_err() {
        return 0.6;
    }
    let homog = solve_planar_homography(quad, 1.0, 1.0);
    let mut patch = [0.0_f64; GRID * GRID];
    for r in 0..GRID {
        let v = 2.0 * ((r as f64) + 0.5) / (GRID as f64) - 1.0;
        for c in 0..GRID {
            let u = 2.0 * ((c as f64) + 0.5) / (GRID as f64) - 1.0;
            let pt = map_uv_to_quad(quad, homog.as_ref(), u, v);
            let px = sample_rgba_bilinear(frame_rgba, w, h, pt.x, pt.y);
            let luma =
                (54.0 * f64::from(px[0]) + 183.0 * f64::from(px[1]) + 19.0 * f64::from(px[2]))
                    / 256.0;
            patch[r * GRID + c] = luma;
        }
    }

    let mut grad_sq_sum = 0.0;
    let mut lap_sq_sum = 0.0;
    let mut count = 0usize;
    for r in 1..(GRID - 1) {
        for c in 1..(GRID - 1) {
            let center = patch[r * GRID + c];
            let left = patch[r * GRID + c - 1];
            let right = patch[r * GRID + c + 1];
            let up = patch[(r - 1) * GRID + c];
            let down = patch[(r + 1) * GRID + c];
            let gx = (right - left) * 0.5;
            let gy = (down - up) * 0.5;
            let lap = left + right + up + down - 4.0 * center;
            grad_sq_sum += gx * gx + gy * gy;
            lap_sq_sum += lap * lap;
            count += 1;
        }
    }
    if count == 0 || grad_sq_sum < 1.0 {
        return 0.6;
    }
    let rms_grad = (grad_sq_sum / (count as f64)).sqrt();
    if rms_grad < 1.0 {
        return 0.6;
    }
    let rms_lap = (lap_sq_sum / (count as f64)).sqrt();
    let ratio = (rms_lap / rms_grad).max(0.05);
    #[allow(clippy::cast_possible_truncation)]
    let sigma = (0.85 / ratio).clamp(0.4, 6.0) as f32;
    sigma
}

fn sample_edge_median_rgb(
    frame_rgba: &[u8],
    w: u32,
    h: u32,
    p0: Vec2,
    p1: Vec2,
    center: Vec2,
    margin_px: f64,
) -> [u8; 3] {
    const N: usize = 17;
    let mid = Vec2::new(f64::midpoint(p0.x, p1.x), f64::midpoint(p0.y, p1.y));
    let dx = mid.x - center.x;
    let dy = mid.y - center.y;
    let len = dx.hypot(dy);
    let (nx, ny) = if len > 1e-6 {
        (dx / len, dy / len)
    } else {
        (0.0, 0.0)
    };
    let mut rs = [0u8; N];
    let mut gs = [0u8; N];
    let mut bs = [0u8; N];
    for idx in 0..N {
        let t = 0.05 + 0.90 * (idx as f64) / ((N - 1) as f64);
        let sx = p0.x + (p1.x - p0.x) * t + nx * margin_px;
        let sy = p0.y + (p1.y - p0.y) * t + ny * margin_px;
        let px = sample_rgba_bilinear(frame_rgba, w, h, sx, sy);
        rs[idx] = px[0];
        gs[idx] = px[1];
        bs[idx] = px[2];
    }
    rs.sort_unstable();
    gs.sort_unstable();
    bs.sort_unstable();
    [rs[N / 2], gs[N / 2], bs[N / 2]]
}

/// Samples median-filtered top and bottom perimeter RGB colors just outside `quad`.
#[must_use]
pub fn sample_quad_perimeter_colors(
    frame_rgba: &[u8],
    w: u32,
    h: u32,
    quad: [Vec2; 4],
    margin_px: f32,
) -> ([u8; 3], [u8; 3]) {
    if validate_frame_buffer(frame_rgba, w, h).is_err() {
        return ([0, 0, 0], [0, 0, 0]);
    }
    let margin = f64::from(margin_px.max(0.5));
    let center = quad_center(quad);
    let top = sample_edge_median_rgb(frame_rgba, w, h, quad[0], quad[1], center, margin);
    let bottom = sample_edge_median_rgb(frame_rgba, w, h, quad[3], quad[2], center, margin);
    (top, bottom)
}

#[inline]
pub(crate) fn play_res_from_script(script: &ScriptFile) -> (f64, f64) {
    let info = script.script_info();
    let parse_dim = |key: &str, default_val: f64| -> f64 {
        info.and_then(|s| s.get(key))
            .and_then(|raw| raw.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(default_val)
    };
    (parse_dim("PlayResX", 384.0), parse_dim("PlayResY", 288.0))
}

#[inline]
pub(crate) fn ms_to_ass_time(ms: i64) -> AssTime {
    let clamped = u64::try_from(ms.max(0)).unwrap_or(0);
    AssTime::from_ms_rounded(clamped)
}

#[inline]
pub(crate) fn ms_to_ass_time_floor(ms: i64) -> AssTime {
    let cs = u32::try_from(ms.max(0) / 10).unwrap_or(u32::MAX);
    AssTime::from_cs(cs)
}

pub(crate) fn frame_time_window_cs(
    frame: u32,
    fallback_time_ms: i64,
    frame_times_ms: &[(u32, i64, i64)],
    frame_times_sorted: bool,
    default_frame_dur_ms: i64,
) -> (AssTime, AssTime) {
    let found = if frame_times_sorted {
        frame_times_ms
            .binary_search_by_key(&frame, |item| item.0)
            .ok()
            .map(|idx| frame_times_ms[idx])
    } else {
        frame_times_ms.iter().copied().find(|item| item.0 == frame)
    };

    if let Some((_, s_ms, e_ms)) = found {
        let start_ms = s_ms.max(0);
        let end_ms = e_ms.max(start_ms);
        let start = ms_to_ass_time(start_ms);
        let mut end = ms_to_ass_time(end_ms);
        if end_ms > start_ms && end <= start {
            end = AssTime::from_cs(start.as_cs().saturating_add(1));
        }
        (start, end)
    } else {
        // Fallback exact PTS: truncate down to centisecond so ASS `start_cs * 10 <= pts_ms < end_cs * 10`
        // holds even when `pts_ms` ends in `*5..*9 ms` (e.g. `1045 ms -> 104 cs`, never `105 cs`).
        let start_ms = fallback_time_ms.max(0);
        let end_ms = start_ms.saturating_add(default_frame_dur_ms.max(10));
        let start = ms_to_ass_time_floor(start_ms);
        let mut end = ms_to_ass_time_floor(end_ms);
        if end <= start {
            end = AssTime::from_cs(start.as_cs().saturating_add(1));
        }
        (start, end)
    }
}

pub(crate) fn find_tag_payload(text: &str, tag_name: &str) -> Option<(String, String)> {
    let prefix_len = ass_core::extradata::event_extradata_prefix_len(text);
    let rest = text[prefix_len..].strip_prefix('{')?;
    let close = rest.find('}')?;
    let body = &rest[..close];
    let (s, e) = find_last_tag_span(body, tag_name)?;
    let full = &body[s..e];
    let open_p = full.find('(')?;
    let close_p = full.rfind(')')?;
    if close_p <= open_p {
        return None;
    }
    let matched_name = full[1..open_p].trim().to_owned();
    let payload = full[open_p + 1..close_p].trim().to_owned();
    Some((matched_name, payload))
}

pub(crate) fn parse_leading_scalar_tag(text: &str, tag_name: &str) -> Option<f64> {
    let prefix_len = ass_core::extradata::event_extradata_prefix_len(text);
    let rest = text[prefix_len..].strip_prefix('{')?;
    let close = rest.find('}')?;
    let body = &rest[..close];
    let (s, e) = find_last_tag_span(body, tag_name)?;
    let raw = &body[s + 1..e];
    let val_str = if tag_name == "frz" {
        raw.strip_prefix("frz").or_else(|| raw.strip_prefix("fr"))?
    } else {
        raw.strip_prefix(tag_name)?
    }
    .trim();
    val_str.parse::<f64>().ok().filter(|v| v.is_finite())
}

#[inline]
#[allow(clippy::cast_possible_truncation)]
pub(crate) fn finite_clamp_i32(v: f64) -> i32 {
    if !v.is_finite() {
        return 0;
    }
    v.clamp(-1_000_000.0, 1_000_000.0).round() as i32
}

pub(crate) fn parse_leading_pos_tag(text: &str) -> Option<Vec2> {
    let (_, payload) = find_tag_payload(text, "pos")?;
    let (x_s, y_s) = payload.split_once(',')?;
    let x = x_s.trim().parse::<f64>().ok()?;
    let y = y_s.trim().parse::<f64>().ok()?;
    (x.is_finite() && y.is_finite()).then_some(Vec2::new(x, y))
}

pub(crate) fn transform_clip_tags_with<F>(
    text: &str,
    mut warp_pt: F,
    scratch: &mut String,
) -> String
where
    F: FnMut(Vec2) -> Vec2,
{
    let Some((tag_name, payload)) = find_tag_payload(text, "clip") else {
        return text.to_owned();
    };
    let inverted = tag_name.eq_ignore_ascii_case("iclip");
    let parts: Vec<&str> = payload.split(',').collect();
    if parts.len() == 4
        && let (Ok(x1), Ok(y1), Ok(x2), Ok(y2)) = (
            parts[0].trim().parse::<f64>(),
            parts[1].trim().parse::<f64>(),
            parts[2].trim().parse::<f64>(),
            parts[3].trim().parse::<f64>(),
        )
        && x1.is_finite()
        && y1.is_finite()
        && x2.is_finite()
        && y2.is_finite()
    {
        let tl = warp_pt(Vec2::new(x1, y1));
        let tr = warp_pt(Vec2::new(x2, y1));
        let br = warp_pt(Vec2::new(x2, y2));
        let bl = warp_pt(Vec2::new(x1, y2));
        let axis_aligned = (tl.y - tr.y).abs() < 1e-2
            && (bl.y - br.y).abs() < 1e-2
            && (tl.x - bl.x).abs() < 1e-2
            && (tr.x - br.x).abs() < 1e-2;
        scratch.clear();
        let prefix = if inverted { r"\iclip" } else { r"\clip" };
        if axis_aligned {
            let min_x = tl.x.min(br.x);
            let min_y = tl.y.min(br.y);
            let max_x = tl.x.max(br.x);
            let max_y = tl.y.max(br.y);
            let _ = write!(
                scratch,
                "{prefix}({},{},{},{})",
                finite_clamp_i32(min_x),
                finite_clamp_i32(min_y),
                finite_clamp_i32(max_x),
                finite_clamp_i32(max_y)
            );
        } else {
            let _ = write!(
                scratch,
                "{prefix}(m {} {} l {} {} {} {} {} {})",
                finite_clamp_i32(tl.x),
                finite_clamp_i32(tl.y),
                finite_clamp_i32(tr.x),
                finite_clamp_i32(tr.y),
                finite_clamp_i32(br.x),
                finite_clamp_i32(br.y),
                finite_clamp_i32(bl.x),
                finite_clamp_i32(bl.y),
            );
        }
        return upsert_leading_tag(text, "clip", scratch);
    }

    let mut path = VectorClipPath::parse(&payload, inverted);
    if path.vertices.is_empty() {
        return text.to_owned();
    }
    for idx in 0..path.vertices.len() {
        if path.vertices[idx].kind == VectorVertexKind::SplineClose {
            continue;
        }
        let script_pt = path.clip_to_script(path.vertices[idx].pos);
        let next_script = warp_pt(script_pt);
        let next_clip = path.script_to_clip(next_script);
        path.drag_vertex(idx, next_clip);
    }
    path.write_tag_into(scratch);
    upsert_leading_tag(text, "clip", scratch)
}

pub(crate) fn validate_and_sort_rows(
    script: &ScriptFile,
    selected_rows: &[usize],
) -> Result<Vec<usize>, String> {
    if selected_rows.is_empty() {
        return Err("at least one subtitle row must be selected".to_owned());
    }
    let count = script
        .events_section()
        .map_or(0, ass_core::model::EventsSection::event_count);
    let mut rows = selected_rows.to_vec();
    rows.sort_unstable();
    rows.dedup();
    for &idx in &rows {
        if idx >= count {
            return Err(format!("selected row {idx} out of range ({count} events)"));
        }
    }
    Ok(rows)
}

#[inline]
fn quad_expand(quad: [Vec2; 4], pad: f64) -> [Vec2; 4] {
    if pad.abs() < 1e-6 {
        return quad;
    }
    let ctr = quad_center(quad);
    let mut out = quad;
    for (dst, corner) in out.iter_mut().zip(quad) {
        let dx = corner.x - ctr.x;
        let dy = corner.y - ctr.y;
        let len = dx.hypot(dy);
        if len > 1e-6 {
            *dst = Vec2::new(corner.x + dx / len * pad, corner.y + dy / len * pad);
        }
    }
    out
}

fn format_mask_line_text(quad: [Vec2; 4], blur: f32, rgb: [u8; 3]) -> String {
    format!(
        r"{{\an7\pos(0,0)\bord0\shad0\blur{:.2}\1c&H{:02X}{:02X}{:02X}&\p1}}m {} {} l {} {} {} {} {} {}",
        blur,
        rgb[2],
        rgb[1],
        rgb[0],
        finite_clamp_i32(quad[0].x),
        finite_clamp_i32(quad[0].y),
        finite_clamp_i32(quad[1].x),
        finite_clamp_i32(quad[1].y),
        finite_clamp_i32(quad[2].x),
        finite_clamp_i32(quad[2].y),
        finite_clamp_i32(quad[3].x),
        finite_clamp_i32(quad[3].y),
    )
}

#[derive(Clone, Copy)]
struct MaskFrameStyle {
    blur: f32,
    top_rgb: [u8; 3],
    bottom_rgb: [u8; 3],
    config: SignMaskConfig,
}

fn push_mask_events(
    src_ev: &AssEvent,
    start: AssTime,
    end: AssTime,
    script_quad: [Vec2; 4],
    style: &MaskFrameStyle,
    emitted: &mut Vec<AssEvent>,
) -> usize {
    let padded = quad_expand(script_quad, style.config.padding_px);
    let layer = src_ev
        .layer()
        .saturating_add(style.config.layer_offset)
        .max(0);
    let mut count = 0usize;

    if style.config.gradient && style.top_rgb != style.bottom_rgb {
        let mid_l = Vec2::new(
            f64::midpoint(padded[0].x, padded[3].x),
            f64::midpoint(padded[0].y, padded[3].y),
        );
        let mid_r = Vec2::new(
            f64::midpoint(padded[1].x, padded[2].x),
            f64::midpoint(padded[1].y, padded[2].y),
        );
        let top_quad = [padded[0], padded[1], mid_r, mid_l];
        let bot_quad = [mid_l, mid_r, padded[2], padded[3]];
        for (q, col) in [(top_quad, style.top_rgb), (bot_quad, style.bottom_rgb)] {
            let mut ev = src_ev.clone_with_new_id();
            ev.set_layer(layer);
            ev.set_start(start);
            ev.set_end(end);
            ev.set_text(format_mask_line_text(q, style.blur, col));
            emitted.push(ev);
            count += 1;
        }
    } else {
        let mut ev = src_ev.clone_with_new_id();
        ev.set_layer(layer);
        ev.set_start(start);
        ev.set_end(end);
        ev.set_text(format_mask_line_text(padded, style.blur, style.top_rgb));
        emitted.push(ev);
        count += 1;
    }
    count
}

struct AnchorExportGeom {
    center: Vec2,
    homog: Option<PlanarHomography>,
    half_w: f64,
    half_h: f64,
}

struct PoseExportGeom {
    cur_center: Vec2,
    cur_homog: Option<PlanarHomography>,
    persp_tags: Option<crate::perspective::PerspectiveTags>,
}

#[allow(clippy::too_many_arguments)]
fn apply_pose_tags_to_text_into(
    base_text: &str,
    pose: &TrackedFramePose,
    anchor: &AnchorExportGeom,
    pose_geom: &PoseExportGeom,
    track_clip: bool,
    scratch: &mut String,
    tag_buf: &mut String,
    tmp_buf: &mut String,
    out_buf: &mut String,
) {
    let anc_center = anchor.center;
    let cur_center = pose_geom.cur_center;

    let map_script_pt = |pt: Vec2| -> Vec2 {
        if let (Some(ah), Some(ch)) = (anchor.homog.as_ref(), pose_geom.cur_homog.as_ref())
            && let Some(uv) = ah.unproject(pt.x, pt.y)
            && let Some(proj) = ch.project(uv.x, uv.y)
        {
            return proj;
        }
        let dx = pt.x - anc_center.x;
        let dy = pt.y - anc_center.y;
        let rad = (-pose.rotation_deg).to_radians();
        let (s, c) = rad.sin_cos();
        let sx = dx * pose.scale_x;
        let sy = dy * pose.scale_y;
        Vec2::new(
            cur_center.x + c * sx - s * sy,
            cur_center.y + s * sx + c * sy,
        )
    };

    let base_pos = parse_leading_pos_tag(base_text);
    let orig_scale_x = parse_leading_scalar_tag(base_text, "fscx").unwrap_or(100.0);
    let orig_scale_y = parse_leading_scalar_tag(base_text, "fscy").unwrap_or(100.0);
    let base_frz = parse_leading_scalar_tag(base_text, "frz").unwrap_or(0.0);

    if let Some(tags) = pose_geom.persp_tags.as_ref() {
        let mut composed = *tags;
        composed.fscx *= orig_scale_x / 100.0;
        composed.fscy *= orig_scale_y / 100.0;
        composed.frz += base_frz;
        if let Some(bp) = base_pos {
            let mapped = map_script_pt(bp);
            let dx = mapped.x - composed.pos.x;
            let dy = mapped.y - composed.pos.y;
            composed.pos = mapped;
            composed.org.x += dx;
            composed.org.y += dy;
        }
        if track_clip {
            let clipped = transform_clip_tags_with(base_text, map_script_pt, scratch);
            apply_perspective_tags_into(&clipped, &composed, tag_buf, tmp_buf, out_buf);
        } else {
            apply_perspective_tags_into(base_text, &composed, tag_buf, tmp_buf, out_buf);
        }
        return;
    }

    let mut out = if track_clip {
        transform_clip_tags_with(base_text, map_script_pt, scratch)
    } else {
        base_text.to_owned()
    };

    let target_pos = base_pos.map_or(cur_center, map_script_pt);
    let _ = write!(
        {
            scratch.clear();
            &mut *scratch
        },
        r"\pos({:.2},{:.2})",
        round_2dec(target_pos.x),
        round_2dec(target_pos.y)
    );
    out = upsert_leading_tag(&out, "pos", scratch);

    if (pose.scale_x - 1.0).abs() > 1e-3 || parse_leading_scalar_tag(base_text, "fscx").is_some() {
        scratch.clear();
        let _ = write!(
            scratch,
            r"\fscx{:.2}",
            round_2dec(orig_scale_x * pose.scale_x)
        );
        out = upsert_leading_tag(&out, "fscx", scratch);
    }
    if (pose.scale_y - 1.0).abs() > 1e-3 || parse_leading_scalar_tag(base_text, "fscy").is_some() {
        scratch.clear();
        let _ = write!(
            scratch,
            r"\fscy{:.2}",
            round_2dec(orig_scale_y * pose.scale_y)
        );
        out = upsert_leading_tag(&out, "fscy", scratch);
    }
    if pose.rotation_deg.abs() > 1e-3 || parse_leading_scalar_tag(base_text, "frz").is_some() {
        scratch.clear();
        let _ = write!(
            scratch,
            r"\frz{:.2}",
            round_2dec(base_frz + pose.rotation_deg)
        );
        out = upsert_leading_tag(&out, "frz", scratch);
    }
    out_buf.clear();
    out_buf.push_str(&out);
}

fn resolve_mask_frame_style(
    anchor_rgba: Option<(&[u8], u32, u32)>,
    anchor_quad: [Vec2; 4],
    mask: SignMaskConfig,
) -> MaskFrameStyle {
    if let Some((buf, vw, vh)) = anchor_rgba {
        let blur = if mask.auto_blur {
            estimate_region_blur_sigma(buf, vw, vh, anchor_quad)
        } else {
            mask.blur_sigma
        };
        let (top_rgb, bottom_rgb) = if mask.auto_perimeter_colors {
            sample_quad_perimeter_colors(buf, vw, vh, anchor_quad, 2.0)
        } else {
            (mask.fallback_rgb, mask.fallback_rgb)
        };
        MaskFrameStyle {
            blur,
            top_rgb,
            bottom_rgb,
            config: mask,
        }
    } else {
        MaskFrameStyle {
            blur: mask.blur_sigma,
            top_rgb: mask.fallback_rgb,
            bottom_rgb: mask.fallback_rgb,
            config: mask,
        }
    }
}

fn video_to_script_scale(
    export: &SignExportConfig,
    anchor_rgba: Option<(&[u8], u32, u32)>,
    play_res_x: f64,
    play_res_y: f64,
) -> (f64, f64) {
    let (video_w, video_h) = if export.video_width > 0 && export.video_height > 0 {
        (
            f64::from(export.video_width),
            f64::from(export.video_height),
        )
    } else if let Some((_, vw, vh)) = anchor_rgba
        && vw > 0
        && vh > 0
    {
        (f64::from(vw), f64::from(vh))
    } else {
        (play_res_x, play_res_y)
    };
    (play_res_x / video_w, play_res_y / video_h)
}

#[inline]
fn scale_quad(q: [Vec2; 4], sx: f64, sy: f64) -> [Vec2; 4] {
    [
        Vec2::new(q[0].x * sx, q[0].y * sy),
        Vec2::new(q[1].x * sx, q[1].y * sy),
        Vec2::new(q[2].x * sx, q[2].y * sy),
        Vec2::new(q[3].x * sx, q[3].y * sy),
    ]
}

/// Applies tracked poses onto `selected_rows` inside `script`, returning one atomic [`EditCommand`].
#[allow(clippy::too_many_lines)]
pub fn apply_sign_track_to_script(
    script: &ScriptFile,
    selected_rows: &[usize],
    poses: &[TrackedFramePose],
    frame_times_ms: &[(u32, i64, i64)],
    anchor_rgba: Option<(&[u8], u32, u32)>,
    export: &SignExportConfig,
) -> Result<(EditCommand, SignTrackExportReport), String> {
    const MAX_EMITTED_EVENTS: usize = 500_000;
    if poses.is_empty() {
        return Err("no tracked poses provided".to_owned());
    }
    if !export.export_text && !export.export_mask {
        return Err("at least one of export_text or export_mask must be enabled".to_owned());
    }
    let rows = validate_and_sort_rows(script, selected_rows)?;
    let (play_res_x, play_res_y) = play_res_from_script(script);
    let (sx, sy) = video_to_script_scale(export, anchor_rgba, play_res_x, play_res_y);

    let anchor_pose = poses
        .iter()
        .find(|p| !p.confidence.is_occluded())
        .unwrap_or(&poses[0]);
    let anchor_quad_script = scale_quad(anchor_pose.quad, sx, sy);
    let anc_w = f64::midpoint(
        (anchor_quad_script[1].x - anchor_quad_script[0].x)
            .hypot(anchor_quad_script[1].y - anchor_quad_script[0].y),
        (anchor_quad_script[2].x - anchor_quad_script[3].x)
            .hypot(anchor_quad_script[2].y - anchor_quad_script[3].y),
    );
    let anc_h = f64::midpoint(
        (anchor_quad_script[3].x - anchor_quad_script[0].x)
            .hypot(anchor_quad_script[3].y - anchor_quad_script[0].y),
        (anchor_quad_script[2].x - anchor_quad_script[1].x)
            .hypot(anchor_quad_script[2].y - anchor_quad_script[1].y),
    );
    let anchor_geom = AnchorExportGeom {
        center: quad_center(anchor_quad_script),
        homog: solve_planar_homography(anchor_quad_script, 1.0, 1.0),
        half_w: (anc_w * 0.5).max(1.0),
        half_h: (anc_h * 0.5).max(1.0),
    };
    let mask_style = resolve_mask_frame_style(anchor_rgba, anchor_pose.quad, export.mask);

    let sec = script
        .events_section()
        .ok_or_else(|| "script has no [Events] section".to_owned())?;
    let source_events: Vec<(usize, AssEvent)> = rows
        .iter()
        .filter_map(|&idx| sec.get_event(idx).cloned().map(|ev| (idx, ev)))
        .collect();

    let frame_times_sorted = frame_times_ms.windows(2).all(|w| w[0].0 <= w[1].0);
    let active_poses = poses
        .iter()
        .filter(|p| match p.confidence {
            FrameConfidence::Occluded => false,
            FrameConfidence::Estimated(_) => export.include_estimated,
            FrameConfidence::Tracked(_) => true,
        })
        .count();
    let per_pair = if export.export_mask {
        if mask_style.config.gradient && mask_style.top_rgb != mask_style.bottom_rgb {
            2usize
        } else {
            1usize
        }
    } else {
        0usize
    } + usize::from(export.export_text);
    let expected_emitted = active_poses
        .checked_mul(source_events.len())
        .and_then(|n| n.checked_mul(per_pair))
        .filter(|&n| n <= MAX_EMITTED_EVENTS)
        .ok_or_else(|| {
            format!(
                "sign tracker export ({active_poses} poses * {} rows * {per_pair}) exceeds maximum {MAX_EMITTED_EVENTS} events",
                source_events.len()
            )
        })?;
    let mut emitted = Vec::with_capacity(expected_emitted);
    let mut frames_tracked = 0usize;
    let mut frames_estimated = 0usize;
    let mut frames_occluded_skipped = 0usize;
    let mut mask_lines_emitted = 0usize;
    let mut scratch = String::with_capacity(128);
    let mut tag_buf = String::with_capacity(128);
    let mut tmp_buf = String::with_capacity(128);
    let mut out_buf = String::with_capacity(256);

    for pose in poses {
        match pose.confidence {
            FrameConfidence::Occluded => {
                frames_occluded_skipped += 1;
                continue;
            }
            FrameConfidence::Estimated(_) if !export.include_estimated => {
                frames_occluded_skipped += 1;
                continue;
            }
            FrameConfidence::Tracked(_) => frames_tracked += 1,
            FrameConfidence::Estimated(_) => frames_estimated += 1,
        }
        let (start, end) = frame_time_window_cs(
            pose.frame,
            pose.time_ms,
            frame_times_ms,
            frame_times_sorted,
            42,
        );
        let pose_quad_script = scale_quad(pose.quad, sx, sy);
        let pose_geom = if export.export_text {
            let persp_tags = solve_perspective_quad(
                pose_quad_script,
                anchor_geom.half_w,
                anchor_geom.half_h,
                play_res_y,
            )
            .filter(|tags| tags.frx.abs() > 0.05 || tags.fry.abs() > 0.05 || tags.fax.abs() > 1e-3);
            Some(PoseExportGeom {
                cur_center: quad_center(pose_quad_script),
                cur_homog: solve_planar_homography(pose_quad_script, 1.0, 1.0),
                persp_tags,
            })
        } else {
            None
        };

        for (_, src_ev) in &source_events {
            if export.export_mask {
                mask_lines_emitted += push_mask_events(
                    src_ev,
                    start,
                    end,
                    pose_quad_script,
                    &mask_style,
                    &mut emitted,
                );
            }
            if export.export_text
                && let Some(ref pg) = pose_geom
            {
                apply_pose_tags_to_text_into(
                    src_ev.text(),
                    pose,
                    &anchor_geom,
                    pg,
                    export.track_clip_tags,
                    &mut scratch,
                    &mut tag_buf,
                    &mut tmp_buf,
                    &mut out_buf,
                );
                let mut ev = src_ev.clone_with_new_id();
                ev.set_start(start);
                ev.set_end(end);
                ev.set_text(out_buf.clone());
                emitted.push(ev);
            }
        }
    }

    let insert_base = rows[0];
    let lines_emitted = emitted.len();
    let cmd_cap = lines_emitted
        .checked_add(1)
        .filter(|&n| n <= MAX_EMITTED_EVENTS + 1)
        .ok_or_else(|| {
            format!(
                "sign tracker command count {lines_emitted} exceeds maximum {MAX_EMITTED_EVENTS}"
            )
        })?;
    let mut cmds = Vec::with_capacity(cmd_cap);
    if export.export_text {
        cmds.push(EditCommand::DeleteEvents(source_events));
    }
    for (offset, ev) in emitted.into_iter().enumerate() {
        cmds.push(EditCommand::InsertEvent {
            index: insert_base + offset,
            event: ev,
        });
    }

    let report = SignTrackExportReport {
        lines_emitted,
        mask_lines_emitted,
        frames_tracked,
        frames_estimated,
        frames_occluded_skipped,
        estimated_blur: mask_style.blur,
        perimeter_top_rgb: mask_style.top_rgb,
        perimeter_bottom_rgb: mask_style.bottom_rgb,
    };

    Ok((EditCommand::Batch(cmds), report))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn w14_bilinear_samplers_and_session_helpers_guard_nan() {
        let gray = GrayPlane {
            width: 2,
            height: 2,
            data: vec![10, 20, 30, 40],
        };
        assert_eq!(gray.sample_bilinear(f64::NAN, 0.5), 0.0);
        assert_eq!(gray.sample_bilinear(0.5, f64::INFINITY), 0.0);
        assert!((gray.sample_bilinear(0.0, 0.0) - 10.0).abs() < 1e-9);

        let rgba = [
            100u8, 120, 140, 255, 200, 220, 240, 255, 10, 20, 30, 255, 40, 50, 60, 255,
        ];
        assert_eq!(
            sample_rgba_bilinear(&rgba, 2, 2, f64::NAN, 0.5),
            [0, 0, 0, 0]
        );
        assert_eq!(
            sample_rgba_bilinear(&rgba, 2, 2, 0.5, f64::NEG_INFINITY),
            [0, 0, 0, 0]
        );
        assert_eq!(
            sample_rgba_bilinear(&rgba, 2, 2, 0.0, 0.0),
            [100, 120, 140, 255]
        );
    }
}
