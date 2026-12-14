//! Video preview panel + visual typesetting overlays (`egui 0.37`) built on [`video_geometry`],
//! [`visual_tools`], [`playback`], [`theme::Palette`], and [`i18n_catalog`].
//!
//! Mirrors Aegisub 3.2.2 / 3.5.1 `src/video_display.cpp` & `src/video_box.cpp`:
//! - Left column: 9 coloured 16×16 visual tool icons (Standard, Drag, Rotate Z, Rotate X/Y,
//!   Scale, Rect Clip, Vector Clip, Perspective, plus `?` Help at the bottom) with pressed frame
//!   on selection.
//! - True-colour video frame filling the panel cleanly without oversized black margins.
//! - Dense seek bar with keyframe tick marks and a crisp small slider thumb.
//! - Classic Aegisub playback row: Play, Play line (`[▶]`), Pause/Stop, `AUTO` scroll toggle,
//!   compact time/frame box (`0:05:13.897 - 7526`), offset box (`+3607ms; -23ms`), playback-speed
//!   combo (`0.25x`..`4x`, default `1x`), and Zoom combo (`Fit`, `25%`..`100%`).

#![forbid(unsafe_code)]
#![allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use egui::{
    Color32, ColorImage, CornerRadius, FontId, Margin, Mesh, Pos2, Rect, RichText, Role, Sense,
    Shape, Stroke, TextureHandle, TextureId, TextureOptions, Ui, Vec2, WidgetInfo,
};
use i18n_catalog::Catalog;
use playback::{Clock, PlaybackController};
use std::fmt::Write as _;
use theme::{Palette, Rgba8};
use ui_theme::icon_atlas::{IconAtlasBuilder, IconColors, slot_uv_inset};
use ui_theme::{
    eval_popup_open_spring, eval_toggle_spring, paint_spring_pill, rgba, snap_px, snap_rect_px,
    spring_icon_rect, step_spring_button,
};
pub use video_geometry::AspectRatioMode;
use video_geometry::{AEGISUB_ZOOM_TENTHS, Rotation, VideoDisplayState};
pub mod overlay;

pub use overlay::{
    OverlayMoveTarget, VisualOverlayEvent, VisualOverlayState, drag_vector_clip_vertex_step,
    drag_vector_clip_vertex_step_with_mods,
};
pub use visual_tools;
pub use visual_tools::vector_clip::{VectorClipMode, VectorClipPath};

const ZOOM_PRESETS_TENTHS: &[u16] = AEGISUB_ZOOM_TENTHS;

/// Returns all fixed zoom preset percentages in tenths of a percent (`25%` .. `100%`).
#[must_use]
pub const fn zoom_presets_tenths() -> &'static [u16] {
    ZOOM_PRESETS_TENTHS
}

const PLAYBACK_SPEED_PRESETS: &[(f64, &str)] = &[
    (0.25, "0.25x"),
    (0.5, "0.5x"),
    (0.75, "0.75x"),
    (1.0, "1x"),
    (1.25, "1.25x"),
    (1.5, "1.5x"),
    (2.0, "2x"),
    (3.0, "3x"),
    (4.0, "4x"),
];

/// Active visual typesetting tool (matches Aegisub's left video toolbar).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ActiveVisualTool {
    #[default]
    Cross,
    Drag,
    RotateZ,
    RotateXY,
    Scale,
    RectClip,
    VectorClip,
    Perspective,
}

/// Borrowed RGBA8 video frame returned by [`VideoFrameSupplier`].
#[derive(Debug, Clone, Copy)]
pub struct RgbaFrameRef<'a> {
    pub width: u32,
    pub height: u32,
    pub rgba: &'a [u8],
}

fn clamped_scaled_dims(w: usize, h: usize, max_side: usize) -> Option<(usize, usize)> {
    if max_side == 0 || (w <= max_side && h <= max_side) {
        return None;
    }
    let w128 = u128::try_from(w).ok()?;
    let h128 = u128::try_from(h).ok()?;
    let m128 = u128::try_from(max_side).ok()?;
    let long = w128.max(h128);
    let nw = usize::try_from(((w128 * m128) / long).max(1).min(m128)).ok()?;
    let nh = usize::try_from(((h128 * m128) / long).max(1).min(m128)).ok()?;
    Some((nw, nh))
}

fn downscale_src_x_map(src_w: usize, dst_w: usize) -> Option<Vec<usize>> {
    let sw = u128::try_from(src_w).ok()?;
    let dw = u128::try_from(dst_w.max(1)).ok()?;
    let mut map = Vec::with_capacity(dst_w);
    for x in 0..dst_w {
        let sx = usize::try_from((u128::try_from(x).ok()? * sw) / dw)
            .ok()?
            .min(src_w.saturating_sub(1));
        map.push(sx);
    }
    Some(map)
}

fn downscale_rgba_frame(
    rgba: &[u8],
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
) -> Option<std::sync::Arc<ColorImage>> {
    let x_map = downscale_src_x_map(src_w, dst_w)?;
    let sh = u128::try_from(src_h).ok()?;
    let dh = u128::try_from(dst_h.max(1)).ok()?;
    let mut out = vec![0u8; dst_w.checked_mul(dst_h)?.checked_mul(4)?];
    for (y, dst_row) in out.chunks_exact_mut(dst_w * 4).enumerate() {
        let sy = usize::try_from((u128::try_from(y).ok()? * sh) / dh)
            .ok()?
            .min(src_h.saturating_sub(1));
        let src_row = &rgba[(sy * src_w * 4)..((sy + 1) * src_w * 4)];
        for (dst_px, &sx) in dst_row.as_chunks_mut::<4>().0.iter_mut().zip(x_map.iter()) {
            let off = sx * 4;
            dst_px.copy_from_slice(&src_row[off..off + 4]);
        }
    }
    Some(std::sync::Arc::new(ColorImage::from_rgba_unmultiplied(
        [dst_w, dst_h],
        &out,
    )))
}

fn downscale_color_image(
    img: &ColorImage,
    dst_w: usize,
    dst_h: usize,
) -> Option<std::sync::Arc<ColorImage>> {
    let [src_w, src_h] = img.resolution();
    if src_w == 0 || src_h == 0 || img.pixels().len() != src_w.checked_mul(src_h)? {
        return None;
    }
    let x_map = downscale_src_x_map(src_w, dst_w)?;
    let sh = u128::try_from(src_h).ok()?;
    let dh = u128::try_from(dst_h.max(1)).ok()?;
    let mut pixels = Vec::with_capacity(dst_w.checked_mul(dst_h)?);
    let src_pixels = img.pixels();
    for y in 0..dst_h {
        let sy = usize::try_from((u128::try_from(y).ok()? * sh) / dh)
            .ok()?
            .min(src_h.saturating_sub(1));
        let row_off = sy * src_w;
        for &sx in &x_map {
            pixels.push(src_pixels[row_off + sx]);
        }
    }
    Some(std::sync::Arc::new(ColorImage::new([dst_w, dst_h], pixels)))
}

fn prepare_frame_image(
    supplier: &dyn VideoFrameSupplier,
    frame: u32,
    max_texture_side: usize,
) -> Option<std::sync::Arc<ColorImage>> {
    let _trace = perf_metrics::frame_trace::span("ui.rgba_prepare");
    if let Some(image) = supplier.frame_image(frame) {
        let [w, h] = image.resolution();
        if let Some((nw, nh)) = clamped_scaled_dims(w, h, max_texture_side) {
            return downscale_color_image(image, nw, nh);
        }
        return Some(std::sync::Arc::clone(image));
    }
    let raw = supplier.frame_rgba(frame)?;
    let w = usize::try_from(raw.width).ok()?;
    let h = usize::try_from(raw.height).ok()?;
    let expected_len = w.checked_mul(h)?.checked_mul(4)?;
    if w == 0 || h == 0 || raw.rgba.len() != expected_len {
        return None;
    }
    if let Some((nw, nh)) = clamped_scaled_dims(w, h, max_texture_side) {
        return downscale_rgba_frame(raw.rgba, w, h, nw, nh);
    }
    Some(std::sync::Arc::new(ColorImage::from_rgba_unmultiplied(
        [w, h],
        raw.rgba,
    )))
}

/// Trait supplying decoded RGBA8 video frames (plus optional composited subtitles) to the UI.
pub trait VideoFrameSupplier {
    /// Total frame count of the video.
    fn total_frames(&self) -> u32;
    /// Returns `true` if `frame` is a keyframe.
    fn is_keyframe(&self, frame: u32) -> bool;
    /// Optional sorted slice of keyframe indices so seek bar ticks render without stride misses.
    fn keyframes(&self) -> Option<&[u32]> {
        None
    }
    /// Revision token for `frame` (bump when subtitle overlay changes to trigger re-upload).
    fn frame_revision(&self, frame: u32) -> u64;
    /// Native GPU texture for providers that handle conversion and upload.
    fn frame_texture(&self, _frame: u32) -> Option<egui::TextureId> {
        None
    }
    /// Already prepared egui image for a software frame.
    fn frame_image(&self, _frame: u32) -> Option<&std::sync::Arc<ColorImage>> {
        None
    }
    /// Borrows the RGBA8 pixels for `frame`.
    fn frame_rgba(&self, frame: u32) -> Option<RgbaFrameRef<'_>>;
    /// Preferred per-pixel sampler at normalized video UV `(u, v)` in `[0.0, 1.0)` when software
    /// RGBA frames are absent (e.g. hardware-decoded native textures).
    fn sample_uv_rgba(&self, _u: f32, _v: f32) -> Option<[u8; 4]> {
        None
    }
    /// Optional 9x9 neighborhood sampler centered at normalized video UV `(u, v)` in `[0.0, 1.0)`,
    /// returning row-major `81` RGBA pixels (`y * 9 + x`) for the 8x loupe.
    fn sample_uv_patch_9x9(&self, _u: f32, _v: f32) -> Option<[[u8; 4]; 81]> {
        None
    }
    /// Fallback per-pixel sampler at normalized video UV `(u, v)` in `[0.0, 1.0)` for GPU/zero-copy
    /// backends where [`Self::frame_rgba`] and [`Self::frame_image`] return `None`.
    fn sample_pixel_uv_rgba(&self, _frame: u32, _u: f64, _v: f64) -> Option<[u8; 4]> {
        None
    }
}

/// Action emitted by the video panel controls or visual tool drag.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum VideoPanelAction {
    PlayToggle,
    PlayLine,
    Stop,
    StepFrame(i32),
    WheelStep(i32),
    SeekFrame(u32),
    SeekDragStart,
    SeekDrag(i64),
    SeekDragEnd(i64),
    SeekKeyframe(bool),
    VisualOverlayEdited,
    SignTrackerQuadEdited,
    ShowVisualHelp,
    SetSecondSubVideo(bool),
    SetPlaybackSpeed(f64),
}

/// How the video is scaled inside the panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZoomMode {
    /// Scale proportionally to fill the panel.
    Fit,
    /// Use `VideoPanelState::zoom_tenths` directly.
    Fixed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrameAccuracy {
    Exact,
    Approximate,
}

/// Color target selected by modifiers when clicking with the video eyedropper.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum EyedropperTarget {
    /// No modifier: primary fill color (`\1c&HBBGGRR&`).
    #[default]
    Primary,
    /// `Shift` held: border/outline color (`\3c&HBBGGRR&`).
    Outline,
    /// `Alt` held: shadow color (`\4c&HBBGGRR&`).
    Shadow,
    /// `Ctrl` held: copy ASS BGR `&HBBGGRR&` directly to clipboard.
    Clipboard,
}

/// Captured pixel sample from the video eyedropper tool.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EyedropperPick {
    pub target: EyedropperTarget,
    pub script_x: i64,
    pub script_y: i64,
    pub rgba: [u8; 4],
    pub hex_rgb: String,
    pub ass_bgr: String,
    pub ass_tag: String,
}

/// Formats `[r, g, b, _]` as `#RRGGBB` and ASS `&HBBGGRR&` into pre-allocated buffers.
pub fn format_eyedropper_colors_into(
    rgba: [u8; 4],
    hex_out: &mut String,
    ass_bgr_out: &mut String,
) {
    hex_out.clear();
    ass_bgr_out.clear();
    let [r, g, b, _] = rgba;
    let _ = write!(hex_out, "#{r:02X}{g:02X}{b:02X}");
    let _ = write!(ass_bgr_out, "&H{b:02X}{g:02X}{r:02X}&");
}

/// Formats an ASS color override tag (`\1c`, `\3c`, `\4c`) into `out` for `target` and `ass_bgr`.
pub fn format_ass_color_tag_into(target: EyedropperTarget, ass_bgr: &str, out: &mut String) {
    out.clear();
    match target {
        EyedropperTarget::Primary => {
            let _ = write!(out, "\\1c{ass_bgr}");
        }
        EyedropperTarget::Outline => {
            let _ = write!(out, "\\3c{ass_bgr}");
        }
        EyedropperTarget::Shadow => {
            let _ = write!(out, "\\4c{ass_bgr}");
        }
        EyedropperTarget::Clipboard => {}
    }
}

/// Script-space typesetting guide overlay mode.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum VideoGuideMode {
    #[default]
    None,
    Crosshair,
    RuleOfThirds,
    SafeTitle,
}

impl VideoGuideMode {
    /// Cycles `None -> Crosshair -> RuleOfThirds -> SafeTitle -> None`.
    #[inline]
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::None => Self::Crosshair,
            Self::Crosshair => Self::RuleOfThirds,
            Self::RuleOfThirds => Self::SafeTitle,
            Self::SafeTitle => Self::None,
        }
    }
}

type LoupeGalleyCache = (
    i64,
    i64,
    [u8; 4],
    Color32,
    u32,
    u64,
    std::sync::Arc<egui::Galley>,
);

/// Interactive 4-corner sign-tracker overlay (`[TL, TR, BR, BL]` in video pixel coordinates).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrackerQuadOverlay {
    pub quad: [[f64; 2]; 4],
    /// `None` = manual region selection, `Some(0)` = Tracked (green), `Some(1)` = Estimated
    /// (amber), `Some(2)` = Occluded (red).
    pub confidence_tier: Option<u8>,
}

/// Persistent UI state for the video panel + visual tool overlay.
#[allow(clippy::struct_excessive_bools)]
pub struct VideoPanelState {
    pub display: VideoDisplayState,
    pub active_tool: ActiveVisualTool,
    pub vclip_mode: VectorClipMode,
    pub vclip_path: VectorClipPath,
    pub rect_clip: [f64; 4],
    pub drag_pos: [f64; 2],
    pub perspective_quad: [[f64; 2]; 4],
    pub perspective_ref_half: [f64; 2],
    pub dragging_vertex: Option<usize>,
    /// Last selected vertex index in `VectorClip` mode (removed on `Delete`/`Backspace`).
    pub vclip_selected_vertex: Option<usize>,
    pub show_overscan: bool,
    pub auto_scroll_video: bool,
    pub show_visual_help: bool,
    /// Interactive pixel eyedropper + 8x magnifier loupe toggle.
    pub eyedropper_active: bool,
    /// Most recent eyedropper click sample (`Primary`/`Outline`/`Shadow`/`Clipboard`).
    pub last_eyedropper_pick: Option<EyedropperPick>,
    /// Active script-space typesetting guide overlay (`None` / `Crosshair` / `Thirds` / `SafeTitle`).
    pub guide_mode: VideoGuideMode,
    /// When `ZoomMode::Fit`, scales video proportionally to fill the panel canvas; when
    /// `ZoomMode::Fixed`, uses [`Self::zoom_tenths`] directly.
    pub zoom_mode: ZoomMode,
    /// Zoom percentage × 10 (e.g. `250` = `25%`, `375` = `37.5%`, `1000` = `100%`).
    pub zoom_tenths: u16,
    /// Preview is displaying an approximate frame while its source is being indexed or sought.
    pub frame_accuracy: FrameAccuracy,
    pub active_line_start_ms: i64,
    pub active_line_end_ms: i64,
    /// Current playback timestamp in ms synced during `show_video_panel`.
    pub current_video_time_ms: i64,
    pub overlay: VisualOverlayState,
    /// Display aspect ratio (width / height) the frame is shown at: `video_w / video_h` times
    /// the stream's sample aspect ratio (anamorphic video is stretched, never cropped).
    pub display_aspect: f32,
    /// Canvas (whole drawing area) and the video rectangle painted inside it on the last frame.
    pub last_canvas_rect: Rect,
    pub last_video_rect: Rect,
    /// Last rendered screen-space rect of the left visual-tools strip.
    pub left_toolbar_rect: Option<Rect>,
    /// Last rendered screen-space rect of the bottom seek + transport control bar.
    pub seek_transport_rect: Option<Rect>,
    // Cached GPU texture + revision key (0 re-upload when unchanged).
    texture: Option<TextureHandle>,
    uploaded_key: Option<(u32, u64)>,
    texture_uploads: u64,
    last_sampled_image: Option<std::sync::Arc<ColorImage>>,
    // Cached 32-slot padded Cyber-HUD icon atlas (`LINEAR` + 0.5 px UV inset, 0 allocs/frame).
    icon_atlas: Option<TextureHandle>,
    icon_atlas_key: Option<(u32, Rgba8, Rgba8, Rgba8, Rgba8)>,
    icon_atlas_cell_px: usize,
    frame_time_buf: String,
    offset_buf: String,
    pos_tip_buf: String,
    speed_buf: String,
    speed_tip_buf: String,
    last_readout_key: Option<(i64, u32, i64, i64, bool)>,
    offset_galley: Option<std::sync::Arc<egui::Galley>>,
    offset_galley_key: Option<(i64, i64, Color32, u32, u64)>,
    max_texture_side: Option<usize>,
    seek_drag_active: bool,
    pub(crate) crosshair_buf: String,
    pub(crate) crosshair_epoch: ui_theme::GalleyEpoch,
    pub(crate) crosshair_glyph_atlas: Option<std::sync::Arc<overlay::CrosshairGlyphAtlas>>,
    pub(crate) crosshair_mesh_cache: Option<overlay::CrosshairMeshCache>,
    pub(crate) vclip_handles_mesh: Option<std::sync::Arc<Mesh>>,
    loupe_buf: String,
    loupe_galley: Option<LoupeGalleyCache>,
    middle_pan_active: bool,
    /// Playback speed multiplier synced from settings (`1.0` = normal speed, badge hidden).
    pub playback_speed: f64,
    /// Whether the Mode B quick-switch (`Main` / `2nd`) is shown in the playback toolbar.
    pub second_sub_switch_visible: bool,
    /// When `true`, the video preview shows the second subtitle instead of the main subtitle.
    pub show_second_sub_on_video: bool,
    second_sub_spring_target: bool,
    second_sub_spring_active: bool,
    seek_thumb_spring_active: bool,
    speed_popup_anim_active: bool,
    zoom_popup_anim_active: bool,
    seek_shapes_buf: Vec<Shape>,
    /// Optional interactive 4-corner sign tracker quad drawn/dragged directly over video.
    pub tracker_overlay: Option<TrackerQuadOverlay>,
    pub(crate) tracker_drag_idx: Option<usize>,
    pub(crate) tracker_drag_last_video: Option<[f64; 2]>,
    /// Explicit width of the left visual-tools strip in logical pixels (`20.85` default).
    pub left_toolbar_width: f32,
    /// Optional video indexing progress in `0.0..=1.0` (`None` when idle or complete).
    pub indexing_progress: Option<f32>,
    /// Show in-canvas visual typesetting handles only while hovering canvas/toolbar or dragging.
    pub visual_tools_on_hover_only: bool,
    /// Show keyframe tick marks along the video seek slider.
    pub show_keyframes_slider: bool,
    /// One-shot focus request for the video seekbar (`"video/focus_seek"`).
    pub request_seek_focus: bool,
}

impl Default for VideoPanelState {
    fn default() -> Self {
        Self::new(1920, 1080)
    }
}

impl VideoPanelState {
    #[must_use]
    pub fn is_approximate(&self) -> bool {
        self.frame_accuracy == FrameAccuracy::Approximate
    }

    /// Extra vertical height occupied when an active visual tool renders a sub-toolbar.
    #[inline]
    #[must_use]
    pub const fn extra_subtoolbar_height(&self) -> f32 {
        if matches!(
            self.active_tool,
            ActiveVisualTool::Drag | ActiveVisualTool::RectClip | ActiveVisualTool::VectorClip
        ) {
            22.0
        } else {
            0.0
        }
    }

    /// Sanitized `(video_w, video_h)` in logical video pixels (always `>= 1.0`).
    #[must_use]
    pub fn display_video_dims(&self) -> (f32, f32) {
        let vw = if self.display.video_w.is_finite() {
            self.display.video_w.max(1.0) as f32
        } else {
            1.0
        };
        let vh = if self.display.video_h.is_finite() {
            self.display.video_h.max(1.0) as f32
        } else {
            1.0
        };
        (vw, vh)
    }

    /// Effective display aspect ratio of the current video, honoring rotation and SAR overrides.
    #[must_use]
    pub fn effective_display_aspect(&self) -> f32 {
        let (vw, vh) = self.display_video_dims();
        if self.display.aspect_mode != AspectRatioMode::Default
            || self.display.rotation != Rotation::Deg0
        {
            let eff = self.display.effective_aspect() as f32;
            if eff.is_finite() && eff > 0.0 {
                eff
            } else {
                vw / vh
            }
        } else if self.display_aspect.is_finite() && self.display_aspect > 0.0 {
            self.display_aspect
        } else {
            vw / vh
        }
    }

    /// Logical `(width, height)` of the video picture at the current fixed zoom preset, accounting
    /// for rotation and display aspect ratio.
    #[must_use]
    pub fn fixed_zoom_draw_size(&self) -> (f32, f32) {
        self.draw_size_for_tenths(self.zoom_tenths)
    }

    /// Logical `(width, height)` of the video picture at an explicit `tenths` zoom (`250..=1000`).
    #[must_use]
    pub fn draw_size_for_tenths(&self, tenths: u16) -> (f32, f32) {
        let (_vw, vh) = self.display_video_dims();
        let video_aspect = self.effective_display_aspect().max(0.01);
        let clamped = tenths.clamp(
            video_geometry::MIN_ZOOM_TENTHS,
            video_geometry::MAX_ZOOM_TENTHS,
        );
        let scale = (f32::from(clamped) / 1000.0).clamp(0.25, 1.0);
        match self.display.rotation {
            Rotation::Deg0 | Rotation::Deg180 => (vh * scale * video_aspect, vh * scale),
            Rotation::Deg90 | Rotation::Deg270 => (vh * scale, (vh / video_aspect) * scale),
        }
    }

    /// Switches the active visual tool, finalizing any in-progress overlay drag with a
    /// [`VisualOverlayEvent::DragEnd`] for the previous tool so undo transactions never dangle.
    pub fn set_active_tool(&mut self, tool: ActiveVisualTool) {
        if self.active_tool == tool {
            return;
        }
        let prev = self.active_tool;
        self.active_tool = tool;
        self.vclip_selected_vertex = None;
        if self.overlay.is_dragging() || self.dragging_vertex.is_some() {
            self.overlay.end_active_drag(prev);
            self.dragging_vertex = None;
        }
    }

    /// Cancels any active visual tool, tracker quad, or seekbar drag without emitting `DragEnd`
    /// (called when Undo/Redo or document replacement interrupts an in-progress gesture).
    pub fn cancel_active_drag(&mut self) {
        self.overlay.cancel_active_drag();
        self.dragging_vertex = None;
        self.tracker_drag_idx = None;
        self.tracker_drag_last_video = None;
        self.seek_drag_active = false;
    }

    /// Cancels any active visual tool or tracker drag, restores UI coordinates back to their
    /// pre-drag baselines, and signals `overlay.pending_drag_cancel` for non-freehand drags so
    /// callers roll back the document instead of committing half-dragged state (`Esc` / mode switch).
    pub fn rollback_active_drag(&mut self) {
        if self.tracker_drag_idx.is_some() {
            self.tracker_drag_idx = None;
            self.tracker_drag_last_video = None;
            if let Some(baseline) = self.overlay.tracker_drag_start_quad.take()
                && let Some(ov) = &mut self.tracker_overlay
            {
                ov.quad = baseline;
            }
        }
        if self.overlay.is_dragging() || self.dragging_vertex.is_some() {
            let was_freehand = !self.overlay.freehand_scratch.is_empty();
            let tool = self.active_tool;
            match tool {
                ActiveVisualTool::Drag => {
                    self.drag_pos = self.overlay.drag_start_pos;
                    self.overlay.move_p1 = self.overlay.drag_start_move_p1;
                    self.overlay.move_p2 = self.overlay.drag_start_move_p2;
                }
                ActiveVisualTool::RotateZ | ActiveVisualTool::RotateXY => {
                    self.overlay.rot_z = self.overlay.drag_start_rot[0];
                    self.overlay.rot_x = self.overlay.drag_start_rot[1];
                    self.overlay.rot_y = self.overlay.drag_start_rot[2];
                    self.overlay.origin_pos = self.overlay.drag_start_origin;
                }
                ActiveVisualTool::Scale => {
                    self.overlay.scale_x = self.overlay.drag_start_scale[0];
                    self.overlay.scale_y = self.overlay.drag_start_scale[1];
                }
                ActiveVisualTool::RectClip => {
                    self.rect_clip = self.overlay.drag_start_rect;
                }
                ActiveVisualTool::VectorClip => {
                    if let Some((idx, pos)) = self.overlay.drag_start_vclip_vertex.take()
                        && let Some(v) = self.vclip_path.vertices.get_mut(idx)
                    {
                        v.pos = pos;
                        if let Some((opp_idx, opp_pos)) =
                            self.overlay.drag_start_vclip_opposite.take()
                            && let Some(ov) = self.vclip_path.vertices.get_mut(opp_idx)
                        {
                            ov.pos = opp_pos;
                        }
                        self.vclip_path.invalidate_raw_original();
                        self.vclip_path.inverted = self.overlay.vclip_inverted;
                        self.vclip_path
                            .write_tag_into(&mut self.overlay.vclip_tag_scratch);
                    }
                }
                ActiveVisualTool::Perspective => {
                    self.perspective_quad = self.overlay.drag_start_quad;
                }
                ActiveVisualTool::Cross => {}
            }
            self.overlay.cancel_active_drag();
            if !was_freehand {
                self.overlay.pending_drag_cancel = Some(tool);
            }
            self.dragging_vertex = None;
        }
    }

    /// Creates a video panel state initialized for a `video_w × video_h` stream.
    #[must_use]
    pub fn new(video_w: u32, video_h: u32) -> Self {
        Self {
            display: VideoDisplayState::new(
                f64::from(video_w.max(1)),
                f64::from(video_h.max(1)),
                640.0,
                360.0,
            ),
            active_tool: ActiveVisualTool::Cross,
            vclip_mode: VectorClipMode::Drag,
            vclip_path: VectorClipPath::default(),
            rect_clip: [160.0, 120.0, 1760.0, 960.0],
            drag_pos: [960.0, 540.0],
            perspective_quad: [
                [
                    f64::from(video_w.max(1)) * 0.35,
                    f64::from(video_h.max(1)) * 0.40,
                ],
                [
                    f64::from(video_w.max(1)) * 0.65,
                    f64::from(video_h.max(1)) * 0.40,
                ],
                [
                    f64::from(video_w.max(1)) * 0.65,
                    f64::from(video_h.max(1)) * 0.60,
                ],
                [
                    f64::from(video_w.max(1)) * 0.35,
                    f64::from(video_h.max(1)) * 0.60,
                ],
            ],
            perspective_ref_half: [
                f64::from(video_w.max(1)) * 0.15,
                f64::from(video_h.max(1)) * 0.10,
            ],
            dragging_vertex: None,
            vclip_selected_vertex: None,
            show_overscan: false,
            auto_scroll_video: true,
            show_visual_help: false,
            eyedropper_active: false,
            last_eyedropper_pick: None,
            guide_mode: VideoGuideMode::None,
            zoom_mode: ZoomMode::Fit,
            zoom_tenths: 375,
            frame_accuracy: FrameAccuracy::Exact,
            active_line_start_ms: 0,
            active_line_end_ms: 2_000,
            current_video_time_ms: 0,
            overlay: VisualOverlayState::new(f64::from(video_w.max(1)), f64::from(video_h.max(1))),
            display_aspect: video_w.max(1) as f32 / video_h.max(1) as f32,
            last_canvas_rect: Rect::NOTHING,
            last_video_rect: Rect::NOTHING,
            left_toolbar_rect: None,
            seek_transport_rect: None,
            texture: None,
            uploaded_key: None,
            texture_uploads: 0,
            last_sampled_image: None,
            icon_atlas: None,
            icon_atlas_key: None,
            icon_atlas_cell_px: 22,
            frame_time_buf: String::with_capacity(32),
            offset_buf: String::with_capacity(32),
            pos_tip_buf: String::with_capacity(96),
            speed_buf: String::with_capacity(12),
            speed_tip_buf: String::with_capacity(32),
            last_readout_key: None,
            offset_galley: None,
            offset_galley_key: None,
            max_texture_side: None,
            seek_drag_active: false,
            crosshair_buf: String::with_capacity(24),
            crosshair_epoch: ui_theme::GalleyEpoch::default(),
            crosshair_glyph_atlas: None,
            crosshair_mesh_cache: None,
            vclip_handles_mesh: None,
            loupe_buf: String::with_capacity(64),
            loupe_galley: None,
            middle_pan_active: false,
            playback_speed: 1.0,
            second_sub_switch_visible: false,
            show_second_sub_on_video: false,
            second_sub_spring_target: false,
            second_sub_spring_active: false,
            seek_thumb_spring_active: false,
            speed_popup_anim_active: false,
            zoom_popup_anim_active: false,
            seek_shapes_buf: Vec::new(),
            tracker_overlay: None,
            tracker_drag_idx: None,
            tracker_drag_last_video: None,
            left_toolbar_width: 20.85,
            indexing_progress: None,
            visual_tools_on_hover_only: true,
            show_keyframes_slider: true,
            request_seek_focus: false,
        }
    }

    /// Sets the sample aspect ratio of the stream (`num:den`, e.g. `32:27` for NTSC 4:3
    /// anamorphic DVD); invalid values mean square pixels.
    pub fn set_sar(&mut self, num: u32, den: u32) {
        let (n, d) = if num == 0 || den == 0 {
            (1.0, 1.0)
        } else {
            (f64::from(num), f64::from(den))
        };
        self.display = self.display.with_sar(n, d);
        self.display_aspect =
            ((self.display.video_w.max(1.0) * n) / (self.display.video_h.max(1.0) * d)) as f32;
    }

    #[inline]
    #[must_use]
    pub const fn texture_uploads(&self) -> u64 {
        self.texture_uploads
    }

    /// Maps a script/video coordinate `(vx, vy)` into screen coordinates inside `video_rect`
    /// with zero heap allocations.
    #[inline]
    #[must_use]
    pub fn video_to_screen(video_rect: Rect, video_w: f32, video_h: f32, vx: f64, vy: f64) -> Pos2 {
        let vw = if video_w.is_finite() {
            video_w.max(1.0)
        } else {
            1.0
        };
        let vh = if video_h.is_finite() {
            video_h.max(1.0)
        } else {
            1.0
        };
        let sx = video_rect.left() + (vx as f32 / vw) * video_rect.width();
        let sy = video_rect.top() + (vy as f32 / vh) * video_rect.height();
        Pos2::new(sx, sy)
    }

    /// Maps a screen position inside `video_rect` back to video coordinates (0 allocations).
    #[inline]
    #[must_use]
    pub fn screen_to_video(
        video_rect: Rect,
        video_w: f32,
        video_h: f32,
        p: Pos2,
    ) -> visual_tools::Vec2 {
        let vw = if video_w.is_finite() {
            video_w.max(1.0)
        } else {
            1.0
        };
        let vh = if video_h.is_finite() {
            video_h.max(1.0)
        } else {
            1.0
        };
        let rw = if video_rect.width().is_finite() {
            video_rect.width().max(1.0)
        } else {
            1.0
        };
        let rh = if video_rect.height().is_finite() {
            video_rect.height().max(1.0)
        } else {
            1.0
        };
        let vx = f64::from((p.x - video_rect.left()) / rw) * f64::from(vw);
        let vy = f64::from((p.y - video_rect.top()) / rh) * f64::from(vh);
        visual_tools::Vec2::new(vx, vy)
    }
}

pub(crate) const VISUAL_ICON_SLOTS: usize = 32;
const SLOT_PLAY: usize = 8;
const SLOT_PLAY_LINE: usize = 9;
const SLOT_PAUSE: usize = 10;
const SLOT_AUTO_ON: usize = 11;
const SLOT_AUTO_OFF: usize = 12;
const SLOT_EYEDROPPER: usize = 13;
const SLOT_GUIDES: usize = 14;
const SLOT_PERSPECTIVE: usize = 15;
pub(crate) const SLOT_SUB_POS: usize = 16;
pub(crate) const SLOT_SUB_MOVE: usize = 17;
pub(crate) const SLOT_SUB_T1: usize = 18;
pub(crate) const SLOT_SUB_T2: usize = 19;
pub(crate) const SLOT_SUB_CLEAR_T: usize = 20;
pub(crate) const SLOT_SUB_CLIP: usize = 21;
pub(crate) const SLOT_SUB_ICLIP: usize = 22;
pub(crate) const SLOT_VCLIP_DRAG: usize = 23;
pub(crate) const SLOT_VCLIP_LINE: usize = 24;
pub(crate) const SLOT_VCLIP_BICUBIC: usize = 25;
pub(crate) const SLOT_VCLIP_CONVERT: usize = 26;
pub(crate) const SLOT_VCLIP_INSERT: usize = 27;
pub(crate) const SLOT_VCLIP_REMOVE: usize = 28;
pub(crate) const SLOT_VCLIP_FREEHAND: usize = 29;
pub(crate) const SLOT_VCLIP_SMOOTH: usize = 30;

#[inline]
pub(crate) fn with_alpha(c: Color32, a: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), a)
}

#[inline]
const fn is_light_palette(pal: &Palette) -> bool {
    (pal.panel_bg.r as u16 + pal.panel_bg.g as u16 + pal.panel_bg.b as u16) >= 384
}

#[inline]
#[allow(clippy::cast_sign_loss)]
fn shade_color(c: Color32, delta: i16) -> Color32 {
    let clamp = |v: u8| -> u8 { (i16::from(v) + delta).clamp(0, 255) as u8 };
    Color32::from_rgba_unmultiplied(clamp(c.r()), clamp(c.g()), clamp(c.b()), c.a())
}

#[inline]
#[allow(clippy::cast_sign_loss)]
fn blend_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |ca: u8, cb: u8| -> u8 {
        (f32::from(ca) + (f32::from(cb) - f32::from(ca)) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Color32::from_rgba_unmultiplied(
        mix(a.r(), b.r()),
        mix(a.g(), b.g()),
        mix(a.b(), b.b()),
        a.a(),
    )
}

fn paint_visual_tool_icons(atlas: &mut IconAtlasBuilder, pal: &Palette) {
    let ic = IconColors::from_palette(pal);
    let inverse = rgba(pal.text_inverse);

    // 0: Standard pointer (Cross) — crisp Cyber-HUD cursor + handle tail
    {
        let mut s = atlas.slot(0);
        s.fill_tri([3.4, 2.0], [3.4, 12.8], [7.2, 9.8], ic.cyber);
        s.fill_tri([3.4, 2.0], [7.2, 9.8], [12.0, 9.6], ic.blue);
        s.line(7.4, 9.8, 10.6, 14.2, 1.75, ic.fg);
    }
    // 1: Drag subtitles (4-way move arrows)
    {
        let mut s = atlas.slot(1);
        s.line(3.6, 8.0, 12.4, 8.0, 1.65, ic.cyber);
        s.line(8.0, 3.6, 8.0, 12.4, 1.65, ic.cyber);
        s.fill_tri([8.0, 1.4], [5.4, 4.6], [10.6, 4.6], ic.warn);
        s.fill_tri([8.0, 14.6], [5.4, 11.4], [10.6, 11.4], ic.warn);
        s.fill_tri([1.4, 8.0], [4.6, 5.4], [4.6, 10.6], ic.blue);
        s.fill_tri([14.6, 8.0], [11.4, 5.4], [11.4, 10.6], ic.blue);
        s.fill_circle(8.0, 8.0, 1.4, ic.fg);
    }
    // 2: Rotate Z (circular arc + arrowhead + pivot)
    {
        let mut s = atlas.slot(2);
        s.arc(8.0, 8.0, 5.2, 5.2, -0.4, 4.3, 1.85, ic.emerald);
        s.fill_tri([13.0, 3.5], [9.3, 2.6], [11.8, 6.4], ic.cyber);
        s.fill_circle(8.0, 8.0, 2.0, ic.err);
    }
    // 3: Rotate X/Y (3D orbit ellipse + tilted axis)
    {
        let mut s = atlas.slot(3);
        s.stroke_ellipse(8.0, 8.0, 6.0, 3.2, 1.55, ic.warn);
        s.line(5.8, 2.2, 10.2, 13.8, 1.65, ic.cyber);
        s.fill_circle(8.0, 8.0, 1.75, ic.err);
    }
    // 4: Scale (duotone box + expand arrow)
    {
        let mut s = atlas.slot(4);
        s.fill_rect(2.2, 2.2, 9.6, 9.6, 1.2, ic.blue_fill);
        s.stroke_rect(2.2, 2.2, 9.6, 9.6, 1.2, 1.45, ic.blue);
        s.line(8.8, 8.8, 13.2, 13.2, 1.75, ic.emerald);
        s.fill_tri([14.2, 14.2], [10.2, 13.8], [13.8, 10.2], ic.warn);
    }
    // 5: Rect clip (duotone frame + 4 corner nodes)
    {
        let mut s = atlas.slot(5);
        s.fill_rect(3.0, 3.5, 13.0, 12.5, 0.8, ic.violet_fill);
        s.stroke_rect(3.0, 3.5, 13.0, 12.5, 0.8, 1.45, ic.violet);
        for (cx, cy) in [(3.0, 3.5), (13.0, 3.5), (3.0, 12.5), (13.0, 12.5)] {
            s.fill_rect(cx - 1.55, cy - 1.55, cx + 1.55, cy + 1.55, 0.4, ic.cyber);
        }
    }
    // 6: Vector clip (bezier polygon + control nodes)
    {
        let mut s = atlas.slot(6);
        let pts = [(3.0, 12.0), (5.5, 3.2), (13.2, 6.0), (10.5, 12.8)];
        for i in 0..pts.len() {
            let a = pts[i];
            let b = pts[(i + 1) % pts.len()];
            s.line(a.0, a.1, b.0, b.1, 1.45, ic.warn);
        }
        for (cx, cy) in pts {
            s.fill_rect(cx - 1.55, cy - 1.55, cx + 1.55, cy + 1.55, 0.45, ic.cyber);
        }
    }
    // 7: Help (`?` inside Cyber-HUD badge, pure vector)
    {
        let mut s = atlas.slot(7);
        s.fill_circle(8.0, 8.0, 6.3, ic.blue);
        s.stroke_circle(8.0, 8.0, 6.3, 1.0, ic.cyber);
        s.arc(8.0, 6.0, 2.1, 1.9, -2.7, 0.9, 1.55, inverse);
        s.line(9.2, 7.5, 8.0, 9.1, 1.55, inverse);
        s.fill_circle(8.0, 11.7, 1.1, ic.warn);
    }
}

fn paint_playback_icons(atlas: &mut IconAtlasBuilder, pal: &Palette) {
    let ic = IconColors::from_palette(pal);

    // 8: Play
    {
        let mut s = atlas.slot(SLOT_PLAY);
        s.fill_tri([4.4, 2.8], [13.2, 8.0], [4.4, 13.2], ic.emerald);
    }
    // 9: Play current line (`[▶]`)
    {
        let mut s = atlas.slot(SLOT_PLAY_LINE);
        s.line(2.2, 3.2, 2.2, 12.8, 1.4, ic.cyber);
        s.line(2.2, 3.2, 4.4, 3.2, 1.4, ic.cyber);
        s.line(2.2, 12.8, 4.4, 12.8, 1.4, ic.cyber);
        s.line(13.8, 3.2, 13.8, 12.8, 1.4, ic.cyber);
        s.line(11.6, 3.2, 13.8, 3.2, 1.4, ic.cyber);
        s.line(11.6, 12.8, 13.8, 12.8, 1.4, ic.cyber);
        s.fill_tri([5.6, 4.6], [11.2, 8.0], [5.6, 11.4], ic.emerald);
    }
    // 10: Pause
    {
        let mut s = atlas.slot(SLOT_PAUSE);
        s.fill_rect(4.2, 3.4, 6.8, 12.6, 0.6, ic.warn);
        s.fill_rect(9.2, 3.4, 11.8, 12.6, 0.6, ic.warn);
    }
    // 11 & 12: AUTO sync icon (on / off)
    for (slot, ring, dot) in [
        (SLOT_AUTO_ON, ic.cyber, ic.emerald),
        (SLOT_AUTO_OFF, ic.muted, ic.muted),
    ] {
        let mut s = atlas.slot(slot);
        s.arc(8.0, 8.0, 4.8, 4.8, -0.5, 4.6, 1.55, ring);
        s.fill_tri([12.8, 4.2], [9.4, 3.2], [11.6, 6.8], ring);
        s.fill_circle(8.0, 8.0, 1.85, dot);
    }
    // 13: Eyedropper pipette
    {
        let mut s = atlas.slot(SLOT_EYEDROPPER);
        s.line(3.2, 12.8, 10.6, 5.4, 1.75, ic.fg);
        s.line(8.8, 3.6, 12.4, 7.2, 1.55, ic.cyber);
        s.fill_circle(11.8, 4.2, 2.3, ic.err);
        s.fill_circle(3.0, 13.2, 1.2, ic.cyber);
    }
    // 14: Script guides grid
    {
        let mut s = atlas.slot(SLOT_GUIDES);
        s.fill_rect(2.5, 2.5, 13.5, 13.5, 0.6, ic.cyber_fill);
        s.stroke_rect(2.5, 2.5, 13.5, 13.5, 0.6, 1.35, ic.cyber);
        s.line(8.0, 2.5, 8.0, 13.5, 1.15, ic.warn);
        s.line(2.5, 8.0, 13.5, 8.0, 1.15, ic.warn);
    }
    // 15: Perspective quad
    {
        let mut s = atlas.slot(SLOT_PERSPECTIVE);
        let q = [[3.2, 3.2], [12.8, 4.6], [14.0, 13.2], [2.0, 12.4]];
        for i in 0..4 {
            let a = q[i];
            let b = q[(i + 1) % 4];
            s.line(a[0], a[1], b[0], b[1], 1.45, ic.cyber);
        }
        for pt in q {
            s.fill_circle(pt[0], pt[1], 1.45, ic.warn);
        }
    }
}

fn paint_subtoolbar_icons(atlas: &mut IconAtlasBuilder, pal: &Palette) {
    let ic = IconColors::from_palette(pal);
    // 16: Drag \pos pin
    {
        let mut s = atlas.slot(SLOT_SUB_POS);
        s.stroke_circle(8.0, 8.0, 4.4, 1.35, ic.cyber);
        s.line(2.2, 8.0, 13.8, 8.0, 1.2, ic.fg);
        s.line(8.0, 2.2, 8.0, 13.8, 1.2, ic.fg);
        s.fill_circle(8.0, 8.0, 1.8, ic.warn);
    }
    // 17: Drag \move arrow
    {
        let mut s = atlas.slot(SLOT_SUB_MOVE);
        s.fill_circle(3.4, 11.4, 2.1, ic.emerald);
        s.line(4.8, 10.0, 11.2, 4.4, 1.6, ic.cyber);
        s.fill_tri([13.2, 2.8], [8.8, 3.6], [11.8, 6.8], ic.warn);
    }
    // 18: t1 start bracket
    {
        let mut s = atlas.slot(SLOT_SUB_T1);
        s.line(3.4, 3.0, 3.4, 13.0, 1.7, ic.emerald);
        s.line(3.4, 3.0, 6.2, 3.0, 1.5, ic.emerald);
        s.line(3.4, 13.0, 6.2, 13.0, 1.5, ic.emerald);
        s.fill_tri([8.0, 5.0], [13.2, 8.0], [8.0, 11.0], ic.cyber);
    }
    // 19: t2 end bracket
    {
        let mut s = atlas.slot(SLOT_SUB_T2);
        s.line(12.6, 3.0, 12.6, 13.0, 1.7, ic.warn);
        s.line(9.8, 3.0, 12.6, 3.0, 1.5, ic.warn);
        s.line(9.8, 13.0, 12.6, 13.0, 1.5, ic.warn);
        s.fill_tri([8.0, 5.0], [2.8, 8.0], [8.0, 11.0], ic.cyber);
    }
    // 20: Clear move timestamps
    {
        let mut s = atlas.slot(SLOT_SUB_CLEAR_T);
        s.stroke_circle(8.0, 8.0, 5.4, 1.35, ic.muted);
        s.line(5.2, 5.2, 10.8, 10.8, 1.65, ic.err);
        s.line(10.8, 5.2, 5.2, 10.8, 1.65, ic.err);
    }
    // 21: Standard Clip
    {
        let mut s = atlas.slot(SLOT_SUB_CLIP);
        s.fill_rect(3.0, 3.0, 13.0, 13.0, 1.0, ic.cyber_fill);
        s.stroke_rect(3.0, 3.0, 13.0, 13.0, 1.0, 1.5, ic.cyber);
    }
    // 22: Inverse Clip (\iclip)
    {
        let mut s = atlas.slot(SLOT_SUB_ICLIP);
        s.stroke_rect(2.4, 2.4, 13.6, 13.6, 0.8, 1.4, ic.violet);
        s.line(3.2, 12.8, 12.8, 3.2, 1.65, ic.err);
    }
    // 23: VClip Drag
    {
        let mut s = atlas.slot(SLOT_VCLIP_DRAG);
        s.line(2.8, 12.4, 8.2, 7.0, 1.5, ic.cyber);
        s.fill_rect(6.8, 5.4, 11.4, 10.0, 0.7, ic.warn);
        s.fill_circle(12.2, 3.8, 1.4, ic.emerald);
    }
    // 24: VClip Line
    {
        let mut s = atlas.slot(SLOT_VCLIP_LINE);
        s.line(3.2, 12.4, 12.8, 3.6, 1.65, ic.cyber);
        s.fill_circle(3.2, 12.4, 1.8, ic.warn);
        s.fill_circle(12.8, 3.6, 1.8, ic.warn);
    }
    // 25: VClip Bicubic
    {
        let mut s = atlas.slot(SLOT_VCLIP_BICUBIC);
        s.arc(8.0, 12.0, 5.5, 7.2, -3.0, -0.15, 1.6, ic.emerald);
        s.fill_circle(2.8, 11.4, 1.6, ic.cyber);
        s.fill_circle(13.2, 11.4, 1.6, ic.cyber);
        s.fill_circle(8.0, 4.6, 1.5, ic.warn);
    }
    // 26: VClip Convert
    {
        let mut s = atlas.slot(SLOT_VCLIP_CONVERT);
        s.line(3.0, 5.2, 12.0, 5.2, 1.5, ic.cyber);
        s.fill_tri([13.6, 5.2], [10.4, 3.0], [10.4, 7.4], ic.cyber);
        s.line(4.0, 10.8, 13.0, 10.8, 1.5, ic.violet);
        s.fill_tri([2.4, 10.8], [5.6, 8.6], [5.6, 13.0], ic.violet);
    }
    // 27: VClip Insert
    {
        let mut s = atlas.slot(SLOT_VCLIP_INSERT);
        s.line(2.2, 10.0, 13.8, 10.0, 1.4, ic.muted);
        s.line(8.0, 2.8, 8.0, 9.6, 1.7, ic.emerald);
        s.line(4.6, 6.2, 11.4, 6.2, 1.7, ic.emerald);
    }
    // 28: VClip Remove
    {
        let mut s = atlas.slot(SLOT_VCLIP_REMOVE);
        s.line(2.2, 10.6, 13.8, 10.6, 1.4, ic.muted);
        s.line(5.0, 3.4, 11.0, 8.6, 1.7, ic.err);
        s.line(11.0, 3.4, 5.0, 8.6, 1.7, ic.err);
    }
    // 29: VClip Freehand
    {
        let mut s = atlas.slot(SLOT_VCLIP_FREEHAND);
        s.line(3.2, 12.8, 11.6, 4.4, 1.8, ic.warn);
        s.fill_tri([2.2, 13.8], [3.0, 10.6], [5.4, 13.0], ic.cyber);
    }
    // 30: VClip Smooth
    {
        let mut s = atlas.slot(SLOT_VCLIP_SMOOTH);
        s.arc(5.5, 8.2, 3.2, 3.8, -3.1, 0.0, 1.55, ic.cyber);
        s.arc(10.8, 7.8, 3.2, 3.8, 0.0, 3.1, 1.55, ic.emerald);
    }
}

pub(crate) fn ensure_visual_icon_atlas(
    ctx: &egui::Context,
    state: &mut VideoPanelState,
    ppp: f32,
    pal: &Palette,
) -> (TextureId, usize) {
    let safe_ppp = if ppp.is_finite() {
        ppp.clamp(0.5, 4.0)
    } else {
        1.0
    };
    #[allow(clippy::cast_sign_loss)]
    let inner_px = ((18.0 * safe_ppp).round() as usize).clamp(18, 48);
    let pad_px = 2usize;
    let key = (
        safe_ppp.to_bits(),
        pal.panel_bg,
        pal.toolbar_bg,
        pal.text_primary,
        pal.focus_ring,
    );
    if state.icon_atlas_key == Some(key)
        && let Some(ref tex) = state.icon_atlas
    {
        return (tex.id(), state.icon_atlas_cell_px);
    }

    let mut atlas = IconAtlasBuilder::new_padded(VISUAL_ICON_SLOTS, inner_px, pad_px);
    let cell_px = atlas.cell_px();
    paint_visual_tool_icons(&mut atlas, pal);
    paint_playback_icons(&mut atlas, pal);
    paint_subtoolbar_icons(&mut atlas, pal);

    let img = atlas.into_color_image();
    let id = if let Some(ref mut tex) = state.icon_atlas {
        tex.set(img, TextureOptions::LINEAR);
        tex.id()
    } else {
        let tex = ctx.load_texture("hlouis_visual_icons", img, TextureOptions::LINEAR);
        let tid = tex.id();
        state.icon_atlas = Some(tex);
        tid
    };
    state.icon_atlas_key = Some(key);
    state.icon_atlas_cell_px = cell_px;
    (id, cell_px)
}

#[allow(clippy::too_many_arguments)]
fn visual_atlas_button(
    ui: &mut Ui,
    atlas_id: TextureId,
    cell_px: usize,
    slot: usize,
    selected: bool,
    pal: &Palette,
    tooltip: &str,
    btn_side: f32,
) -> bool {
    let side = if btn_side.is_finite() {
        btn_side.clamp(11.0, 28.0)
    } else {
        18.85
    };
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(side), Sense::click());
    resp.widget_info(|| WidgetInfo::selected(Role::Button, ui.is_enabled(), selected, tooltip));
    let enabled = ui.is_enabled();
    let hovered = enabled && resp.hovered();
    let pressed = enabled
        && (resp.is_pointer_button_down_on()
            || (resp.has_focus() && ui.input(|i| i.key_down(egui::Key::Space))));
    let spring = step_spring_button(ui, resp.id.with("spring"), enabled, hovered, pressed);
    paint_spring_pill(
        ui.painter(),
        rect,
        3.0,
        pal,
        spring.hover_t,
        selected,
        enabled,
    );
    let icon_side = side.min(16.0);
    let icon_rect = spring_icon_rect(rect, Vec2::splat(icon_side), spring);
    #[allow(clippy::cast_sign_loss)]
    let alpha = (spring.opacity * 255.0).round().clamp(0.0, 255.0) as u8;
    ui.painter().image(
        atlas_id,
        icon_rect,
        slot_uv_inset(slot, VISUAL_ICON_SLOTS, cell_px),
        Color32::from_rgba_unmultiplied(255, 255, 255, alpha),
    );
    let clicked = resp.clicked();
    if resp.hovered() {
        let _ = resp.on_hover_text(tooltip);
    }
    clicked
}

/// Paints a spring-animated playback icon button from the cached LINEAR UV-inset atlas (0 allocs).
#[allow(clippy::too_many_arguments)]
fn playback_atlas_button(
    ui: &mut Ui,
    atlas_id: TextureId,
    cell_px: usize,
    slot: usize,
    active: bool,
    pal: &Palette,
    btn_size: Vec2,
    tooltip: &str,
) -> bool {
    let (rect, resp) = ui.allocate_exact_size(btn_size, Sense::click());
    resp.widget_info(|| WidgetInfo::selected(Role::Button, ui.is_enabled(), active, tooltip));
    let enabled = ui.is_enabled();
    let hovered = enabled && resp.hovered();
    let pressed = enabled
        && (resp.is_pointer_button_down_on()
            || (resp.has_focus() && ui.input(|i| i.key_down(egui::Key::Space))));
    let spring = step_spring_button(ui, resp.id.with("spring"), enabled, hovered, pressed);
    paint_spring_pill(
        ui.painter(),
        rect,
        3.0,
        pal,
        spring.hover_t,
        active,
        enabled,
    );
    let icon_rect = spring_icon_rect(rect, Vec2::splat(16.0), spring);
    #[allow(clippy::cast_sign_loss)]
    let alpha = (spring.opacity * 255.0).round().clamp(0.0, 255.0) as u8;
    ui.painter().image(
        atlas_id,
        icon_rect,
        slot_uv_inset(slot, VISUAL_ICON_SLOTS, cell_px),
        Color32::from_rgba_unmultiplied(255, 255, 255, alpha),
    );
    let clicked = resp.clicked();
    if resp.hovered() {
        let _ = resp.on_hover_text(tooltip);
    }
    clicked
}

/// Maps normalized screen UV `(u, v)` inside `video_rect` to texture UV `(vu, vv)`
/// honoring `display.flip_h`, `display.flip_v`, and quarter-turn rotation.
#[inline]
#[must_use]
fn screen_uv_to_video_uv(display: &VideoDisplayState, mut u: f32, mut v: f32) -> (f32, f32) {
    if display.flip_h {
        u = 1.0 - u;
    }
    if display.flip_v {
        v = 1.0 - v;
    }
    match display.rotation {
        Rotation::Deg0 => (u, v),
        Rotation::Deg90 => (v, 1.0 - u),
        Rotation::Deg180 => (1.0 - u, 1.0 - v),
        Rotation::Deg270 => (1.0 - v, u),
    }
}

/// Paints the video texture into `video_rect`, applying rotation and horizontal/vertical flip
/// when active on `display`.
fn paint_video_texture(
    painter: &egui::Painter,
    id: TextureId,
    video_rect: Rect,
    display: &VideoDisplayState,
) {
    if matches!(display.rotation, Rotation::Deg0) && !display.flip_h && !display.flip_v {
        painter.image(
            id,
            video_rect,
            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
            Color32::WHITE,
        );
        return;
    }

    // Screen corners [TL, TR, BR, BL] -> normalized screen UVs.
    let screen_corners = [
        (video_rect.left_top(), 0.0_f32, 0.0_f32),
        (video_rect.right_top(), 1.0_f32, 0.0_f32),
        (video_rect.right_bottom(), 1.0_f32, 1.0_f32),
        (video_rect.left_bottom(), 0.0_f32, 1.0_f32),
    ];
    let mut mesh = Mesh::with_texture(id);
    for (pos, u, v) in screen_corners {
        let (vu, vv) = screen_uv_to_video_uv(display, u, v);
        mesh.vertices.push(egui::epaint::Vertex {
            pos,
            uv: Pos2::new(vu, vv),
            color: Color32::WHITE,
        });
    }
    mesh.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
    painter.add(Shape::mesh(mesh));
}

#[inline]
fn uv_to_pixel_coords(w: usize, h: usize, vu: f32, vv: f32) -> Option<(usize, usize)> {
    if w == 0 || h == 0 {
        return None;
    }
    let ix = ((vu.clamp(0.0, 0.999_999) * w as f32).floor() as i64).max(0);
    let iy = ((vv.clamp(0.0, 0.999_999) * h as f32).floor() as i64).max(0);
    let px = usize::try_from(ix).unwrap_or(w - 1).min(w - 1);
    let py = usize::try_from(iy).unwrap_or(h - 1).min(h - 1);
    Some((px, py))
}

#[inline]
fn sample_frame_pixel_at_uv(rgba: &[u8], w: usize, h: usize, vu: f32, vv: f32) -> Option<[u8; 4]> {
    if rgba.len() < w.saturating_mul(h).saturating_mul(4) {
        return None;
    }
    let (px, py) = uv_to_pixel_coords(w, h, vu, vv)?;
    let off = (py * w + px) * 4;
    Some([rgba[off], rgba[off + 1], rgba[off + 2], rgba[off + 3]])
}

#[inline]
fn sample_color_image_at_uv(img: &ColorImage, vu: f32, vv: f32) -> Option<[u8; 4]> {
    let [w, h] = img.resolution();
    if img.pixels().len() != w.saturating_mul(h) {
        return None;
    }
    let (px, py) = uv_to_pixel_coords(w, h, vu, vv)?;
    Some(img.pixels()[py * w + px].to_array())
}

/// Samples a pixel `(px_rgba)` from either `supplier.frame_rgba`, `supplier.frame_image`, or the
/// cached `ColorImage` at normalized screen UV `(u, v)`. Zero heap allocations.
fn sample_screen_uv_rgba(
    supplier: &dyn VideoFrameSupplier,
    frame: u32,
    cached_img: Option<&ColorImage>,
    display: &VideoDisplayState,
    u: f32,
    v: f32,
) -> Option<([u8; 4], usize, usize)> {
    let (vu, vv) = screen_uv_to_video_uv(display, u, v);
    if let Some(raw) = supplier.frame_rgba(frame) {
        let w = raw.width as usize;
        let h = raw.height as usize;
        if let Some(px) = sample_frame_pixel_at_uv(raw.rgba, w, h, vu, vv) {
            return Some((px, w, h));
        }
    }
    if let Some(img) = supplier
        .frame_image(frame)
        .map(std::sync::Arc::as_ref)
        .or(cached_img)
        && let Some(px) = sample_color_image_at_uv(img, vu, vv)
    {
        let [w, h] = img.resolution();
        return Some((px, w, h));
    }
    if let Some(px) = supplier
        .sample_uv_rgba(vu, vv)
        .or_else(|| supplier.sample_pixel_uv_rgba(frame, f64::from(vu), f64::from(vv)))
    {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let fw = display.video_w.round().max(1.0) as usize;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let fh = display.video_h.round().max(1.0) as usize;
        return Some((px, fw, fh));
    }
    None
}

#[inline]
fn screen_delta_to_patch_index(display: &VideoDisplayState, dx: i32, dy: i32) -> usize {
    let sx = if display.flip_h { -dx } else { dx };
    let sy = if display.flip_v { -dy } else { dy };
    let (tx, ty) = match display.rotation {
        Rotation::Deg0 => (sx, sy),
        Rotation::Deg90 => (sy, -sx),
        Rotation::Deg180 => (-sx, -sy),
        Rotation::Deg270 => (-sy, sx),
    };
    let px = usize::try_from((4 + tx).clamp(0, 8)).unwrap_or(4);
    let py = usize::try_from((4 + ty).clamp(0, 8)).unwrap_or(4);
    py * 9 + px
}

/// Paints the 8x magnifier pixel-grid loupe + script/hex/ASS BGR readout beside `cursor_pos` with
/// zero per-frame heap allocations once cached.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn paint_eyedropper_loupe(
    painter: &egui::Painter,
    canvas_rect: Rect,
    video_rect: Rect,
    cursor_pos: Pos2,
    supplier: &dyn VideoFrameSupplier,
    frame: u32,
    state: &mut VideoPanelState,
    palette: &Palette,
    ppp: f32,
) {
    const GRID: i32 = 9;
    const CELL: f32 = 8.0; // True 8x magnifier grid per pixel!

    let rw = video_rect.width().max(1.0);
    let rh = video_rect.height().max(1.0);
    let u_c = ((cursor_pos.x - video_rect.left()) / rw).clamp(0.0, 0.999_999);
    let v_c = ((cursor_pos.y - video_rect.top()) / rh).clamp(0.0, 0.999_999);
    let (tex_u, tex_v) = screen_uv_to_video_uv(&state.display, u_c, v_c);

    let raw_opt = supplier.frame_rgba(frame);
    let img_opt = if raw_opt.is_none() {
        supplier
            .frame_image(frame)
            .map(std::sync::Arc::as_ref)
            .or(state.last_sampled_image.as_deref())
    } else {
        None
    };

    let mut patch_9x9: Option<[[u8; 4]; 81]> = None;
    let (center_rgba, fw, fh) = if let Some(ref raw) = raw_opt {
        let w = raw.width as usize;
        let h = raw.height as usize;
        let Some(px) = sample_frame_pixel_at_uv(raw.rgba, w, h, tex_u, tex_v) else {
            return;
        };
        (px, w, h)
    } else if let Some(img) = img_opt {
        let Some(px) = sample_color_image_at_uv(img, tex_u, tex_v) else {
            return;
        };
        let [w, h] = img.resolution();
        (px, w, h)
    } else {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let fw = state.display.video_w.round().max(1.0) as usize;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let fh = state.display.video_h.round().max(1.0) as usize;
        if let Some(patch) = supplier.sample_uv_patch_9x9(tex_u, tex_v) {
            let center = patch[4 * 9 + 4];
            patch_9x9 = Some(patch);
            (center, fw, fh)
        } else if let Some(px) = supplier
            .sample_uv_rgba(tex_u, tex_v)
            .or_else(|| supplier.sample_pixel_uv_rgba(frame, f64::from(tex_u), f64::from(tex_v)))
        {
            (px, fw, fh)
        } else {
            return;
        }
    };

    let grid_side = GRID as f32 * CELL;

    let sp = state
        .overlay
        .screen_to_script_transformed(&state.display, video_rect, cursor_pos);
    let sx = sp.x.round() as i64;
    let sy = sp.y.round() as i64;

    let text_col = rgba(palette.text_primary);
    let epoch = state.crosshair_epoch.sync(painter.ctx());
    let ppp_bits = ppp.to_bits();
    let galley = match &state.loupe_galley {
        Some((cx, cy, px, c, pb, ep, g))
            if *cx == sx
                && *cy == sy
                && *px == center_rgba
                && *c == text_col
                && *pb == ppp_bits
                && *ep == epoch =>
        {
            std::sync::Arc::clone(g)
        }
        _ => {
            let [r, g_ch, b, _] = center_rgba;
            state.loupe_buf.clear();
            let _ = write!(
                state.loupe_buf,
                "({sx}, {sy})\n#{r:02X}{g_ch:02X}{b:02X}\n&H{b:02X}{g_ch:02X}{r:02X}&"
            );
            let g =
                painter.layout_no_wrap(state.loupe_buf.clone(), FontId::monospace(10.0), text_col);
            state.loupe_galley = Some((
                sx,
                sy,
                center_rgba,
                text_col,
                ppp_bits,
                epoch,
                std::sync::Arc::clone(&g),
            ));
            g
        }
    };

    let pad = 4.0;
    let footer_h = galley.size().y + pad * 2.0;
    let box_w = grid_side.max(galley.size().x) + pad * 2.0;
    let box_h = grid_side + footer_h + pad * 2.0;

    let mut bx = cursor_pos.x + 16.0;
    if bx + box_w > canvas_rect.right() - 2.0 {
        bx = (cursor_pos.x - 16.0 - box_w).max(canvas_rect.left() + 2.0);
    }
    let mut by = cursor_pos.y + 16.0;
    if by + box_h > canvas_rect.bottom() - 2.0 {
        by = (cursor_pos.y - 16.0 - box_h).max(canvas_rect.top() + 2.0);
    }

    let outer = Rect::from_min_size(Pos2::new(bx, by), Vec2::new(box_w, box_h));
    let grid_min = Pos2::new(outer.center().x - grid_side * 0.5, outer.top() + pad);
    let grid_rect = Rect::from_min_size(grid_min, Vec2::splat(grid_side));

    painter.rect_filled(outer, 3.0, with_alpha(rgba(palette.window_bg), 240));
    painter.rect_stroke(
        outer,
        3.0,
        Stroke::new(1.0, rgba(palette.border)),
        egui::StrokeKind::Inside,
    );

    let step_u = 1.0 / (fw.max(1) as f32);
    let step_v = 1.0 / (fh.max(1) as f32);
    // Align grid sampling axis scale to screen-mapped pixel steps.
    let (du, dv) = match state.display.rotation {
        Rotation::Deg0 | Rotation::Deg180 => (step_u, step_v),
        Rotation::Deg90 | Rotation::Deg270 => (step_v, step_u),
    };
    let half = GRID / 2;

    for gy in 0..GRID {
        for gx in 0..GRID {
            let rgba_cell = if let Some(ref patch) = patch_9x9 {
                Some(patch[screen_delta_to_patch_index(&state.display, gx - half, gy - half)])
            } else if let Some(ref raw) = raw_opt {
                let su = (u_c + (gx - half) as f32 * du).clamp(0.0, 0.999_999);
                let sv = (v_c + (gy - half) as f32 * dv).clamp(0.0, 0.999_999);
                let (vu, vv) = screen_uv_to_video_uv(&state.display, su, sv);
                sample_frame_pixel_at_uv(raw.rgba, raw.width as usize, raw.height as usize, vu, vv)
            } else if let Some(img) = img_opt {
                let su = (u_c + (gx - half) as f32 * du).clamp(0.0, 0.999_999);
                let sv = (v_c + (gy - half) as f32 * dv).clamp(0.0, 0.999_999);
                let (vu, vv) = screen_uv_to_video_uv(&state.display, su, sv);
                sample_color_image_at_uv(img, vu, vv)
            } else {
                Some(center_rgba)
            }
            .unwrap_or(center_rgba);
            let cell_r = Rect::from_min_size(
                Pos2::new(
                    grid_rect.left() + gx as f32 * CELL,
                    grid_rect.top() + gy as f32 * CELL,
                ),
                Vec2::splat(CELL),
            );
            painter.rect_filled(
                cell_r,
                0.0,
                Color32::from_rgba_unmultiplied(rgba_cell[0], rgba_cell[1], rgba_cell[2], 255),
            );
        }
    }

    // Center pixel crosshair & crisp loupe grid border.
    painter.rect_stroke(
        grid_rect,
        0.0,
        Stroke::new(1.0, rgba(palette.border)),
        egui::StrokeKind::Inside,
    );
    let center_cell = Rect::from_min_size(
        Pos2::new(
            grid_rect.left() + half as f32 * CELL,
            grid_rect.top() + half as f32 * CELL,
        ),
        Vec2::splat(CELL),
    );
    let luma =
        u16::from(center_rgba[0]) * 3 + u16::from(center_rgba[1]) * 6 + u16::from(center_rgba[2]);
    let ch_col = if luma > 1280 {
        Color32::BLACK
    } else {
        Color32::WHITE
    };
    painter.rect_stroke(
        center_cell,
        0.0,
        Stroke::new(1.2, ch_col),
        egui::StrokeKind::Inside,
    );

    // Info swatch & text readout.
    let swatch = Rect::from_min_size(
        Pos2::new(outer.left() + pad, grid_rect.bottom() + pad),
        Vec2::new(10.0, 10.0),
    );
    painter.rect_filled(
        swatch,
        1.5,
        Color32::from_rgb(center_rgba[0], center_rgba[1], center_rgba[2]),
    );
    painter.rect_stroke(
        swatch,
        1.5,
        Stroke::new(1.0, rgba(palette.border)),
        egui::StrokeKind::Inside,
    );
    painter.galley(
        Pos2::new(swatch.right() + 5.0, grid_rect.bottom() + pad),
        galley,
        text_col,
    );
}

/// Paints the active visual tool overlay onto `painter` inside `video_rect`.
#[inline]
pub fn paint_visual_overlay(
    painter: &egui::Painter,
    video_rect: Rect,
    _video_w: f32,
    _video_h: f32,
    state: &mut VideoPanelState,
    palette: &Palette,
    pixels_per_point: f32,
) {
    overlay::paint_visual_overlay_impl(painter, video_rect, state, palette, pixels_per_point, true);
}

fn paint_indexing_shimmer_mesh(
    painter: &egui::Painter,
    rect: Rect,
    time_sec: f64,
    palette: &Palette,
) {
    const SEGMENTS: usize = 12;
    if !rect.is_finite() || rect.width() <= 0.5 || rect.height() <= 0.5 {
        return;
    }
    let mut mesh = egui::Mesh::default();
    mesh.vertices.reserve((SEGMENTS + 1) * 2);
    mesh.indices.reserve(SEGMENTS * 6);
    let uv = egui::epaint::WHITE_UV;
    let safe_t = if time_sec.is_finite() { time_sec } else { 0.0 };
    let wave_pos = ((safe_t * 1.15).fract() as f32) * 1.4 - 0.2;

    let accent = rgba(palette.focus_ring);
    let bright_accent = rgba(palette.overlay_handle);
    let surface = rgba(palette.panel_bg);
    let hi_tint = if is_light_palette(palette) {
        rgba(palette.text_inverse)
    } else {
        rgba(palette.text_primary)
    };
    let c0 = blend_color(surface, accent, 0.72);
    let c1 = blend_color(accent, bright_accent, 0.45);
    let c2 = blend_color(bright_accent, hi_tint, 0.35);
    let c3 = blend_color(bright_accent, hi_tint, 0.65);

    for i in 0..=SEGMENTS {
        let u = (i as f32) / (SEGMENTS as f32);
        let x = rect.left() + u * rect.width();
        let base = if u < 0.42 {
            blend_color(c0, c1, u / 0.42)
        } else if u < 0.85 {
            blend_color(c1, c2, (u - 0.42) / 0.43)
        } else {
            blend_color(c2, c3, (u - 0.85) / 0.15)
        };
        let d = ((u - wave_pos) / 0.18).abs();
        let shimmer = if d < 1.0 {
            0.5 + 0.5 * (d * std::f32::consts::PI).cos()
        } else {
            0.0
        };
        let top_col = blend_color(base, hi_tint, shimmer * 0.72 + 0.12);
        let bot_col = blend_color(base, hi_tint, shimmer * 0.48);
        #[allow(clippy::cast_possible_truncation)]
        let idx = (i * 2) as u32;
        mesh.vertices.push(egui::epaint::Vertex {
            pos: Pos2::new(x, rect.top()),
            uv,
            color: top_col,
        });
        mesh.vertices.push(egui::epaint::Vertex {
            pos: Pos2::new(x, rect.bottom()),
            uv,
            color: bot_col,
        });
        if i > 0 {
            let p = idx - 2;
            mesh.indices
                .extend_from_slice(&[p, idx, p + 1, p + 1, idx, idx + 1]);
        }
    }
    painter.add(egui::Shape::Mesh(std::sync::Arc::new(mesh)));
}

fn zoom_label_static(tenths: u16) -> Option<&'static str> {
    match tenths {
        250 => Some("25%"),
        375 => Some("37.5%"),
        500 => Some("50%"),
        750 => Some("75%"),
        1000 => Some("100%"),
        _ => None,
    }
}

fn speed_label_static(speed: f64) -> Option<&'static str> {
    let snapped = playback::snap_playback_speed(speed);
    for &(preset, lbl) in PLAYBACK_SPEED_PRESETS {
        if (snapped - preset).abs() <= 1e-4 {
            return Some(lbl);
        }
    }
    None
}

fn format_speed_combo(speed: f64, scratch: &mut String) -> std::borrow::Cow<'static, str> {
    if let Some(s) = speed_label_static(speed) {
        return std::borrow::Cow::Borrowed(s);
    }
    if format_playback_speed_into(speed, scratch) {
        std::borrow::Cow::Owned(scratch.clone())
    } else {
        std::borrow::Cow::Borrowed("1x")
    }
}

fn format_zoom_tenths(tenths: u16) -> std::borrow::Cow<'static, str> {
    if let Some(s) = zoom_label_static(tenths) {
        return std::borrow::Cow::Borrowed(s);
    }
    if tenths.is_multiple_of(10) {
        std::borrow::Cow::Owned(format!("{}%", tenths / 10))
    } else {
        std::borrow::Cow::Owned(format!("{}.{}%", tenths / 10, tenths % 10))
    }
}

/// Formats a playback speed multiplier cleanly without unnecessary trailing zeros (e.g. `1.5` ->
/// `"1.5x"`, `0.75` -> `"0.75x"`, `2.0` -> `"2x"`). Returns `false` when speed is invalid or
/// effectively `1.0`.
#[must_use]
pub fn format_playback_speed_into(speed: f64, buf: &mut String) -> bool {
    buf.clear();
    if !speed.is_finite() || speed <= 0.0 || (speed - 1.0).abs() <= 1e-3 {
        return false;
    }
    let hundredths = (speed * 100.0).round() as i64;
    if hundredths <= 0 || hundredths == 100 {
        return false;
    }
    let whole = hundredths / 100;
    let frac = (hundredths % 100).unsigned_abs();
    if frac == 0 {
        let _ = write!(buf, "{whole}x");
    } else if frac.is_multiple_of(10) {
        let _ = write!(buf, "{whole}.{}x", frac / 10);
    } else {
        let _ = write!(buf, "{whole}.{frac:02}x");
    }
    true
}

/// Steps `current` zoom (in tenths of a percent, e.g. `500` = `50%`) to the next preset up or
/// down, clamped cleanly to `[250 ..= 1000]` (`25% ..= 100%`).
#[must_use]
pub fn step_zoom_preset(current: u16, zoom_in: bool) -> u16 {
    video_geometry::step_zoom_tenths(current, zoom_in)
}

/// Paints a Tier 2 Cyber-HUD surface (`elevated_card_bg`, crisp `1 px` border, `1 px` top glass
/// highlight, and `3/4`-alpha bottom shadow) in a single `painter.extend` batch (`0` extra `ctx` locks).
#[inline]
pub(crate) fn paint_cyber_tier2_bar(
    painter: &egui::Painter,
    snapped: Rect,
    ppp: f32,
    one_px: f32,
    pal: &Palette,
) {
    let rect_shape = Shape::Rect(egui::epaint::RectShape::new(
        snapped,
        0.0,
        rgba(pal.elevated_card_bg),
        Stroke::new(one_px, rgba(pal.border)),
        egui::StrokeKind::Inside,
    ));
    let x0 = snapped.min.x + one_px;
    let x1 = snapped.max.x - one_px;
    let top_y = snap_px(snapped.min.y + one_px * 1.5, ppp);
    let bot_y = snap_px(snapped.max.y - one_px * 1.5, ppp);
    if x1 <= x0 || bot_y <= top_y {
        painter.add(rect_shape);
        return;
    }
    let sh = pal.well_inner_shadow;
    let bot_col =
        Color32::from_rgba_unmultiplied(sh.r, sh.g, sh.b, ((u16::from(sh.a) * 3) / 4) as u8);
    painter.extend([
        rect_shape,
        Shape::line_segment(
            [Pos2::new(x0, top_y), Pos2::new(x1, top_y)],
            Stroke::new(one_px, rgba(pal.elevated_top_highlight)),
        ),
        Shape::line_segment(
            [Pos2::new(x0, bot_y), Pos2::new(x1, bot_y)],
            Stroke::new(one_px, bot_col),
        ),
    ]);
}

/// Renders the complete Aegisub 3.5.1 video panel:
/// - 9 visual tool icons on the left (8 tools + `?` help) with pressed frame
/// - Full-fill true-colour video canvas (minimal letterboxing, rotation/flip aware)
/// - Dense seek bar with keyframe tick marks and crisp small slider thumb
/// - Classic Aegisub playback row: Play, Play line (`[▶]`), Pause/Stop, `AUTO`, time-frame box,
///   offset box, optional playback-speed indicator when `speed != 1.0`, and Zoom combo.
#[allow(clippy::too_many_lines)]
pub fn show_video_panel(
    ui: &mut Ui,
    state: &mut VideoPanelState,
    supplier: &dyn VideoFrameSupplier,
    pb: &mut PlaybackController,
    clock: &dyn Clock,
    palette: &Palette,
    catalog: &Catalog,
) -> Option<VideoPanelAction> {
    let mut action: Option<VideoPanelAction> = None;
    state.left_toolbar_rect = None;
    state.seek_transport_rect = None;
    let ppp = ui.ctx().pixels_per_point();
    let one_px = 1.0 / ppp.max(0.5);
    let panel_enabled = ui.is_enabled();
    let frame = pb.current_frame();
    state.current_video_time_ms = pb.current_time_ms();
    let raw_total = supplier.total_frames();
    let total = raw_total.max(1);

    let _ = overlay::handle_visual_tool_hotkeys(ui, state);
    let extra_vclip_h = state.extra_subtoolbar_height();
    // Reserve complete transport rows before sizing the canvas. Base the breaks on panel
    // width, not on the current frame's digits, so controls never move during playback.
    let control_h = ui.spacing().interact_size.y.clamp(22.0, 23.0);
    let transport_w = ui.available_width().max(80.0);
    let gap_x = 3.0;
    let second_sub_w = 40.0;
    let switch_w = if state.second_sub_switch_visible {
        second_sub_w + gap_x
    } else {
        0.0
    };
    let selectors_w = switch_w + 62.0 * 2.0 + gap_x;
    let button_w = 20.0;
    let play_w = 4.0 * (button_w + gap_x);
    // Allow six frame digits and signed, seven-digit millisecond offsets at 11 pt.
    let wrap_time = transport_w < play_w + 144.0;
    let wrap_offset = transport_w < play_w + 2.0 * (164.0 + gap_x) + selectors_w;
    let wrap_selectors = transport_w < 164.0 + gap_x + selectors_w;
    let extra_rows = u8::from(wrap_time) + u8::from(wrap_offset) + u8::from(wrap_selectors);
    let extra_h = f32::from(extra_rows) * (control_h + ui.spacing().item_spacing.y);
    let bottom_bars_h = 48.0 + extra_vclip_h + extra_h;
    let canvas_h = (ui.available_height() - bottom_bars_h).max(72.0);
    let left_w = if state.left_toolbar_width.is_finite() {
        state.left_toolbar_width.clamp(16.0, 36.0)
    } else {
        20.85
    };
    let max_btn_pitch = ((canvas_h - 6.0) / 11.0).floor();
    let base_side = (left_w - 2.0).clamp(14.0, 28.0);
    let tool_btn_side = base_side.min((max_btn_pitch - 1.0).max(11.0));
    let btn_gap_y = (max_btn_pitch - tool_btn_side).clamp(1.0, (24.0 - tool_btn_side).max(2.0));
    let gap = ui.spacing().item_spacing.x;
    let canvas_w = (ui.available_width() - left_w - gap).max(120.0);

    let (atlas_id, cell_px) = ensure_visual_icon_atlas(ui.ctx(), state, ppp, palette);

    ui.horizontal(|ui| {
        // Left vertical visual tool toolbar: Tier 2 Cyber-HUD strip behind Group A + divider + Group B.
        let left_strip_rect = snap_rect_px(
            Rect::from_min_size(ui.cursor().min, Vec2::new(left_w, canvas_h)),
            ppp,
        );
        state.left_toolbar_rect = Some(left_strip_rect);
        paint_cyber_tier2_bar(ui.painter(), left_strip_rect, ppp, one_px, palette);
        let left_tb_inner = ui.allocate_ui_with_layout(
            Vec2::new(left_w, canvas_h),
            egui::Layout::top_down(egui::Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.y = btn_gap_y;
                for (slot, tool, key, fallback) in [
                    (
                        0usize,
                        ActiveVisualTool::Cross,
                        "tb-vis-standard",
                        "Standard mode",
                    ),
                    (
                        1,
                        ActiveVisualTool::Drag,
                        "tb-vis-drag",
                        "Drag subtitles (\\pos)",
                    ),
                    (
                        2,
                        ActiveVisualTool::RotateZ,
                        "tb-vis-rotate-z",
                        "Rotate on Z axis (\\frz)",
                    ),
                    (
                        3,
                        ActiveVisualTool::RotateXY,
                        "tb-vis-rotate-xy",
                        "Rotate on X/Y axes (\\frx/\\fry)",
                    ),
                    (
                        4,
                        ActiveVisualTool::Scale,
                        "tb-vis-scale",
                        "Scale subtitles (\\fscx/\\fscy)",
                    ),
                    (
                        5,
                        ActiveVisualTool::RectClip,
                        "tb-vis-clip",
                        "Rectangular clip (\\clip)",
                    ),
                    (
                        6,
                        ActiveVisualTool::VectorClip,
                        "tb-vis-vector-clip",
                        "Vector clip (\\clip)",
                    ),
                ] {
                    let tip = catalog.get(key).unwrap_or(fallback);
                    if visual_atlas_button(
                        ui,
                        atlas_id,
                        cell_px,
                        slot,
                        state.active_tool == tool,
                        palette,
                        tip,
                        tool_btn_side,
                    ) {
                        state.set_active_tool(tool);
                    }
                }
                let persp_tip = catalog
                    .get("tb-vis-perspective")
                    .unwrap_or("Perspective Quad (\\frx/\\fry/\\frz/\\fax/\\fscx/\\fscy/\\org)");
                if visual_atlas_button(
                    ui,
                    atlas_id,
                    cell_px,
                    SLOT_PERSPECTIVE,
                    state.active_tool == ActiveVisualTool::Perspective,
                    palette,
                    persp_tip,
                    tool_btn_side,
                ) {
                    state.set_active_tool(ActiveVisualTool::Perspective);
                }

                // 1 px subtle horizontal divider (6 px vertical gap) separating Group A (tools 1..=8)
                // from Group B (Eyedropper, Guides, Quick Help).
                let (div_rect, _) = ui.allocate_exact_size(Vec2::new(left_w, 6.0), Sense::hover());
                let div_y = snap_px(div_rect.center().y, ppp);
                ui.painter().line_segment(
                    [
                        Pos2::new(div_rect.left() + 3.0, div_y),
                        Pos2::new(div_rect.right() - 3.0, div_y),
                    ],
                    Stroke::new(one_px, rgba(palette.border)),
                );

                let eye_tip = catalog
                    .get("tb-vis-eyedropper")
                    .unwrap_or("Color Eyedropper (I)");
                if visual_atlas_button(
                    ui,
                    atlas_id,
                    cell_px,
                    SLOT_EYEDROPPER,
                    state.eyedropper_active,
                    palette,
                    eye_tip,
                    tool_btn_side,
                ) {
                    state.eyedropper_active = !state.eyedropper_active;
                }
                let (guide_key, guide_fallback) = match state.guide_mode {
                    VideoGuideMode::None => ("tb-vis-guides-none", "Toggle Typesetting Guides (G)"),
                    VideoGuideMode::Crosshair => {
                        ("tb-vis-guides-crosshair", "Guides: Crosshair (G)")
                    }
                    VideoGuideMode::RuleOfThirds => {
                        ("tb-vis-guides-thirds", "Guides: Rule of Thirds (G)")
                    }
                    VideoGuideMode::SafeTitle => {
                        ("tb-vis-guides-safetitle", "Guides: Safe Title 90%/80% (G)")
                    }
                };
                let mode_lbl = catalog.get(guide_key).unwrap_or(guide_fallback);
                if visual_atlas_button(
                    ui,
                    atlas_id,
                    cell_px,
                    SLOT_GUIDES,
                    state.guide_mode != VideoGuideMode::None,
                    palette,
                    mode_lbl,
                    tool_btn_side,
                ) {
                    state.guide_mode = state.guide_mode.next();
                }
                let help_tip = catalog
                    .get("tb-vis-help")
                    .unwrap_or("Toggle Visual Typesetting Tool Help");
                if visual_atlas_button(
                    ui,
                    atlas_id,
                    cell_px,
                    7,
                    state.show_visual_help,
                    palette,
                    help_tip,
                    tool_btn_side,
                ) {
                    state.show_visual_help = !state.show_visual_help;
                    action = Some(VideoPanelAction::ShowVisualHelp);
                }
            },
        );

        // Main true-colour video canvas filling the panel cleanly at aspect ratio.
        let (rect, resp) =
            ui.allocate_exact_size(Vec2::new(canvas_w, canvas_h), Sense::click_and_drag());
        let compute_draw_size = |st: &VideoPanelState| -> (f32, f32) {
            if st.zoom_mode == ZoomMode::Fit {
                let video_aspect = st.effective_display_aspect();
                let box_aspect = rect.width() / rect.height().max(1.0);
                if box_aspect > video_aspect {
                    (rect.height() * video_aspect, rect.height())
                } else {
                    (rect.width(), rect.width() / video_aspect)
                }
            } else {
                st.fixed_zoom_draw_size()
            }
        };
        let (mut draw_w, mut draw_h) = compute_draw_size(state);

        // Middle-mouse drag panning & cursor-anchored Ctrl+Wheel zoom up to 100%.
        if !ui.is_enabled() {
            state.middle_pan_active = false;
        }
        let mut hover_pos: Option<Pos2> = None;
        if ui.is_enabled() && (resp.hovered() || state.middle_pan_active) {
            let (scroll_y, ctrl, hp, middle_down, middle_released, pointer_delta) =
                ui.ctx().input(|i| {
                    let mut mw_ctrl = i.modifiers.ctrl || i.modifiers.command;
                    let mut raw_y = 0.0_f32;
                    for ev in &i.events {
                        if let egui::Event::MouseWheel {
                            unit,
                            delta,
                            modifiers,
                            ..
                        } = ev
                        {
                            mw_ctrl |= modifiers.ctrl || modifiers.command;
                            let scale = match unit {
                                egui::MouseWheelUnit::Point => 1.0,
                                egui::MouseWheelUnit::Line => 40.0,
                                egui::MouseWheelUnit::Page => 240.0,
                            };
                            raw_y += delta.y * scale;
                        }
                    }
                    let eff_y = if raw_y.abs() > 0.01 {
                        raw_y
                    } else {
                        i.smooth_scroll_delta.y
                    };
                    (
                        eff_y,
                        mw_ctrl,
                        i.pointer.hover_pos(),
                        i.pointer.button_down(egui::PointerButton::Middle),
                        i.pointer.button_released(egui::PointerButton::Middle),
                        i.pointer.delta(),
                    )
                });
            hover_pos = hp;
            if middle_down || (state.middle_pan_active && middle_released) {
                if state.middle_pan_active {
                    state.display.pan_by(visual_tools::Vec2::new(
                        f64::from(pointer_delta.x),
                        f64::from(pointer_delta.y),
                    ));
                    if middle_released && !middle_down {
                        state.middle_pan_active = false;
                    }
                } else if middle_down && resp.hovered() {
                    state.middle_pan_active = true;
                }
            } else {
                state.middle_pan_active = false;
            }

            if resp.hovered() && scroll_y.abs() > 0.5 {
                if ctrl {
                    let (base_1x_w, _) = state.draw_size_for_tenths(1000);
                    let base_logical_1x_w = base_1x_w.max(1.0);
                    let old_raw_scale = f64::from(draw_w) / f64::from(base_logical_1x_w);
                    // Keep `old_scale` unclamped (even when Fit exceeds 100% on a small video or
                    // drops below 25% on a large one) so cursor-anchored zoom does not jump pan.
                    let old_scale = old_raw_scale.max(1e-4);
                    let cur_tenths = if state.zoom_mode == ZoomMode::Fixed {
                        state.zoom_tenths.clamp(
                            video_geometry::MIN_ZOOM_TENTHS,
                            video_geometry::MAX_ZOOM_TENTHS,
                        )
                    } else {
                        video_geometry::zoom_factor_to_tenths(old_raw_scale)
                    };
                    let next_tenths = if state.zoom_mode == ZoomMode::Fit
                        && old_raw_scale > video_geometry::MAX_ZOOM_FACTOR + 0.01
                        && scroll_y < 0.0
                    {
                        video_geometry::MAX_ZOOM_TENTHS
                    } else if state.zoom_mode == ZoomMode::Fit
                        && old_raw_scale < video_geometry::MIN_ZOOM_FACTOR - 0.01
                        && scroll_y > 0.0
                    {
                        video_geometry::MIN_ZOOM_TENTHS
                    } else {
                        step_zoom_preset(cur_tenths, scroll_y > 0.0)
                    };
                    let anchor = hp.unwrap_or_else(|| rect.center());
                    state.zoom_tenths = next_tenths;
                    state.zoom_mode = ZoomMode::Fixed;
                    let (nw, nh) = compute_draw_size(state);
                    let next_scale = (f64::from(nw) / f64::from(base_logical_1x_w)).clamp(
                        video_geometry::MIN_ZOOM_FACTOR,
                        video_geometry::MAX_ZOOM_FACTOR,
                    );
                    state.display.viewport_w = f64::from(rect.width().max(1.0));
                    state.display.viewport_h = f64::from(rect.height().max(1.0));
                    state.display.dpi_scale = 1.0;
                    state.display.zoom = old_scale;
                    state.display.zoom_around_point(
                        next_scale,
                        visual_tools::Vec2::new(
                            f64::from(anchor.x - rect.left()),
                            f64::from(anchor.y - rect.top()),
                        ),
                    );
                    draw_w = nw;
                    draw_h = nh;
                } else if total > 1 {
                    let delta = if scroll_y > 0.0 { -1i32 } else { 1i32 };
                    let target = if delta < 0 {
                        frame.saturating_sub(delta.unsigned_abs())
                    } else {
                        frame.saturating_add(delta.unsigned_abs()).min(total - 1)
                    };
                    pb.scrub_to_frame_paused(target);
                    action = Some(VideoPanelAction::WheelStep(delta));
                }
            }
        }

        if !state.display.pan.x.is_finite() {
            state.display.pan.x = 0.0;
        }
        if !state.display.pan.y.is_finite() {
            state.display.pan.y = 0.0;
        }
        let max_pan = ((Vec2::new(draw_w, draw_h) - rect.size()) * 0.5).max(Vec2::ZERO);
        state.display.pan.x = state
            .display
            .pan
            .x
            .clamp(-f64::from(max_pan.x), f64::from(max_pan.x));
        state.display.pan.y = state
            .display
            .pan
            .y
            .clamp(-f64::from(max_pan.y), f64::from(max_pan.y));
        let pan = Vec2::new(state.display.pan.x as f32, state.display.pan.y as f32);
        let video_rect = Rect::from_center_size(rect.center() + pan, Vec2::new(draw_w, draw_h));
        state.last_canvas_rect = rect;
        state.last_video_rect = video_rect;

        // Upload RGBA frame texture ONLY when `(frame, revision)` changes.
        let rev = supplier.frame_revision(frame);
        let native = supplier.frame_texture(frame);
        if native.is_some() {
            state.texture = None;
            if state.uploaded_key != Some((frame, rev)) {
                state.last_sampled_image = None;
                state.uploaded_key = Some((frame, rev));
            }
        }
        if native.is_none() && state.uploaded_key != Some((frame, rev)) {
            let max_side = *state
                .max_texture_side
                .get_or_insert_with(|| ui.ctx().input(|i| i.max_texture_side));
            if let Some(img) = prepare_frame_image(supplier, frame, max_side) {
                let _trace = perf_metrics::frame_trace::span("ui.rgba_upload");
                state.last_sampled_image = Some(std::sync::Arc::clone(&img));
                if let Some(ref mut tex) = state.texture {
                    tex.set(img, TextureOptions::LINEAR);
                } else {
                    state.texture = Some(ui.ctx().load_texture(
                        "hlouis_video_frame",
                        img,
                        TextureOptions::LINEAR,
                    ));
                }
                state.uploaded_key = Some((frame, rev));
                state.texture_uploads += 1;
            }
        }

        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 0.0, rgba(palette.audio_bg));
        if let Some(id) = native.or_else(|| state.texture.as_ref().map(egui::TextureHandle::id)) {
            paint_video_texture(&painter, id, video_rect, &state.display);
        }

        if !ui.is_enabled() {
            state.overlay.hover_script_pos = None;
        } else if state.eyedropper_active && !state.middle_pan_active {
            if let Some(pos) = hover_pos
                && rect.contains(pos)
            {
                let sp =
                    state
                        .overlay
                        .screen_to_script_transformed(&state.display, video_rect, pos);
                state.overlay.hover_script_pos = Some([sp.x, sp.y]);
            } else {
                state.overlay.hover_script_pos = None;
            }
            if resp.clicked_by(egui::PointerButton::Primary)
                && let Some(click_p) = resp.interact_pointer_pos()
                && video_rect.contains(click_p)
            {
                let u = ((click_p.x - video_rect.left()) / video_rect.width().max(1.0))
                    .clamp(0.0, 0.999_999);
                let v = ((click_p.y - video_rect.top()) / video_rect.height().max(1.0))
                    .clamp(0.0, 0.999_999);
                let cached_ref = state.last_sampled_image.as_deref();
                if let Some((px, _, _)) =
                    sample_screen_uv_rgba(supplier, frame, cached_ref, &state.display, u, v)
                {
                    let target = ui.ctx().input(|i| {
                        let mut mods = i.modifiers;
                        for ev in &i.events {
                            if let egui::Event::PointerButton {
                                button: egui::PointerButton::Primary,
                                modifiers,
                                ..
                            } = ev
                            {
                                mods.shift |= modifiers.shift;
                                mods.alt |= modifiers.alt;
                                mods.ctrl |= modifiers.ctrl;
                                mods.command |= modifiers.command;
                            }
                        }
                        if mods.ctrl || mods.command {
                            EyedropperTarget::Clipboard
                        } else if mods.shift {
                            EyedropperTarget::Outline
                        } else if mods.alt {
                            EyedropperTarget::Shadow
                        } else {
                            EyedropperTarget::Primary
                        }
                    });
                    let sp = state.overlay.screen_to_script_transformed(
                        &state.display,
                        video_rect,
                        click_p,
                    );
                    let mut hex_rgb = String::with_capacity(8);
                    let mut ass_bgr = String::with_capacity(12);
                    let mut ass_tag = String::with_capacity(16);
                    format_eyedropper_colors_into(px, &mut hex_rgb, &mut ass_bgr);
                    format_ass_color_tag_into(target, &ass_bgr, &mut ass_tag);
                    if target == EyedropperTarget::Clipboard {
                        ui.ctx().copy_text(ass_bgr.clone());
                    }
                    state.last_eyedropper_pick = Some(EyedropperPick {
                        target,
                        script_x: sp.x.round() as i64,
                        script_y: sp.y.round() as i64,
                        rgba: px,
                        hex_rgb,
                        ass_bgr,
                        ass_tag,
                    });
                    action = Some(VideoPanelAction::VisualOverlayEdited);
                }
            }
        } else if ui.is_enabled()
            && !state.middle_pan_active
            && let Some(ov_act) =
                overlay::handle_video_canvas_interaction(ui, &resp, video_rect, state)
        {
            action = Some(ov_act);
        }
        if (state.eyedropper_active || state.middle_pan_active)
            && (state.overlay.is_dragging() || state.dragging_vertex.is_some())
        {
            state.rollback_active_drag();
        }

        let ptr_hover = hover_pos.or_else(|| ui.ctx().input(|i| i.pointer.hover_pos()));
        let left_tb_rect = left_tb_inner.response.rect;
        let canvas_or_tb_hovered = resp.hovered()
            || left_tb_inner.response.hovered()
            || ptr_hover.is_some_and(|p| rect.contains(p) || left_tb_rect.contains(p));
        let active_tool_interaction = state.overlay.is_dragging()
            || state.dragging_vertex.is_some()
            || state.tracker_drag_idx.is_some()
            || state.tracker_overlay.is_some()
            || state.eyedropper_active
            || resp.is_pointer_button_down_on()
            || resp.dragged();
        let draw_tools =
            !state.visual_tools_on_hover_only || canvas_or_tb_hovered || active_tool_interaction;
        overlay::paint_visual_overlay_impl(&painter, video_rect, state, palette, ppp, draw_tools);

        if state.eyedropper_active
            && let Some(pos) = hover_pos
            && rect.contains(pos)
            && video_rect.contains(pos)
        {
            paint_eyedropper_loupe(
                &painter, rect, video_rect, pos, supplier, frame, state, palette, ppp,
            );
        }
    });

    // Sub-toolbar for Drag / RectClip / VectorClip modes.
    if let Some(sub_act) =
        overlay::show_tool_sub_toolbar(ui, state, atlas_id, cell_px, palette, catalog)
    {
        action = action.or(Some(sub_act));
    }

    // Elevate seek + playback transport area to Tier 2 Cyber-HUD bar while keeping seek groove Tier 0.
    let seek_w = (ui.available_width() - 4.0).max(80.0);
    let transport_strip_h = 16.0 + ui.spacing().item_spacing.y + control_h + extra_h;
    let transport_strip_rect = snap_rect_px(
        Rect::from_min_size(ui.cursor().min, Vec2::new(transport_w, transport_strip_h)),
        ppp,
    );
    state.seek_transport_rect = Some(transport_strip_rect);
    paint_cyber_tier2_bar(ui.painter(), transport_strip_rect, ppp, one_px, palette);

    // Row 1 below video: seek track (Tier 0 recessed well) + keyframe ticks + vertical handle thumb.
    let (seek_rect, seek_resp) =
        ui.allocate_exact_size(Vec2::new(seek_w, 16.0), Sense::click_and_drag());
    if state.request_seek_focus {
        state.request_seek_focus = false;
        if panel_enabled {
            seek_resp.request_focus();
        }
    }
    let seek_label = catalog.get("vid-seek-bar").unwrap_or("Video seek bar");
    seek_resp.widget_info(|| WidgetInfo::slider(panel_enabled, f64::from(frame), seek_label));
    let seek_resp = if seek_resp.hovered() {
        seek_resp.on_hover_text(seek_label)
    } else {
        seek_resp
    };
    let sp = ui.painter_at(seek_rect);
    let track_rect = snap_rect_px(
        Rect::from_min_max(
            Pos2::new(seek_rect.left() + 2.0, seek_rect.center().y - 3.5),
            Pos2::new(seek_rect.right() - 2.0, seek_rect.center().y + 3.5),
        ),
        ppp,
    );
    state.seek_shapes_buf.clear();
    if let Some(raw_frac) = state.indexing_progress {
        sp.rect_filled(track_rect, 0.5, rgba(palette.well_bg));
        let frac = if raw_frac.is_finite() {
            raw_frac.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let fill_w = (track_rect.width() * frac).clamp(0.0, track_rect.width());
        if fill_w > 0.5 {
            let prog_rect =
                Rect::from_min_size(track_rect.min, Vec2::new(fill_w, track_rect.height()));
            paint_indexing_shimmer_mesh(&sp, prog_rect, ui.input(|i| i.time), palette);
        }
        ui.ctx().request_repaint();
        sp.rect_stroke(
            track_rect,
            0.5,
            Stroke::new(one_px, rgba(palette.border)),
            egui::StrokeKind::Inside,
        );
    } else {
        state
            .seek_shapes_buf
            .push(Shape::Rect(egui::epaint::RectShape::new(
                track_rect,
                0.5,
                rgba(palette.well_bg),
                Stroke::new(one_px, rgba(palette.border)),
                egui::StrokeKind::Inside,
            )));
    }
    if seek_resp.has_focus() {
        ui.memory_mut(|m| {
            m.set_focus_lock_filter(
                seek_resp.id,
                egui::EventFilter {
                    horizontal_arrows: true,
                    ..Default::default()
                },
            );
        });
        state
            .seek_shapes_buf
            .push(Shape::Rect(egui::epaint::RectShape::new(
                track_rect.expand(2.0),
                1.5,
                Color32::TRANSPARENT,
                Stroke::new(1.5, rgba(palette.focus_ring)),
                egui::StrokeKind::Outside,
            )));
    }

    // Draw keyframe tick marks across the seek track (external loaded keyframes take
    // precedence via `pb.keyframes()`, falling back to `supplier.keyframes()`).
    let max_f = total.saturating_sub(1).max(1);
    if state.show_keyframes_slider {
        let tick_stroke = Stroke::new(one_px, rgba(palette.audio_keyframe));
        let pb_kfs = pb.keyframes();
        let kfs_slice: Option<&[u32]> = if pb_kfs.is_empty() {
            supplier.keyframes()
        } else {
            Some(pb_kfs)
        };
        if let Some(kfs) = kfs_slice {
            let step = (kfs.len() / 320).max(1);
            let tick_top = track_rect.top() + 1.0;
            let tick_bot = track_rect.bottom() - 1.0;
            let inv_max_f = 1.0 / (max_f as f32);
            let tr_left = track_rect.left();
            let tr_w = track_rect.width();
            for &kf_f in kfs.iter().step_by(step) {
                if kf_f < total {
                    let tx = snap_px(tr_left + ((kf_f as f32) * inv_max_f) * tr_w, ppp);
                    state.seek_shapes_buf.push(Shape::line_segment(
                        [Pos2::new(tx, tick_top), Pos2::new(tx, tick_bot)],
                        tick_stroke,
                    ));
                }
            }
        } else {
            let kf_stride = (total / 160).max(1);
            let tick_top = track_rect.top() + 1.0;
            let tick_bot = track_rect.bottom() - 1.0;
            let inv_max_f = 1.0 / (max_f as f32);
            let tr_left = track_rect.left();
            let tr_w = track_rect.width();
            let mut kf_f = 0u32;
            while kf_f < total {
                if supplier.is_keyframe(kf_f) {
                    let tx = snap_px(tr_left + ((kf_f as f32) * inv_max_f) * tr_w, ppp);
                    state.seek_shapes_buf.push(Shape::line_segment(
                        [Pos2::new(tx, tick_top), Pos2::new(tx, tick_bot)],
                        tick_stroke,
                    ));
                }
                kf_f = kf_f.saturating_add(kf_stride);
            }
        }
    }

    // Small vertical handle thumb (matching Aegisub, snapped to integer physical pixels + hover spring).
    let cur_frac = (frame as f32 / max_f as f32).clamp(0.0, 1.0);
    let thumb_x = snap_px(track_rect.left() + cur_frac * track_rect.width(), ppp);
    let thumb_r = snap_rect_px(
        Rect::from_center_size(
            Pos2::new(thumb_x, seek_rect.center().y),
            Vec2::new(6.0, 14.0),
        ),
        ppp,
    );
    let seek_hovered =
        panel_enabled && (seek_resp.hovered() || seek_resp.dragged() || seek_resp.has_focus());
    let seek_down = panel_enabled && seek_resp.is_pointer_button_down_on();
    let seek_active_t = if seek_hovered || seek_down || state.seek_thumb_spring_active {
        let sv = step_spring_button(
            ui,
            seek_resp.id.with("thumb_spring"),
            panel_enabled,
            seek_hovered,
            seek_down,
        );
        state.seek_thumb_spring_active =
            sv.animating || sv.hover_t > 0.0 || seek_hovered || seek_down;
        sv.hover_t
    } else {
        0.0
    };
    let thumb_fill = if seek_active_t > 0.0 {
        blend_color(
            rgba(palette.text_secondary),
            rgba(palette.focus_ring),
            seek_active_t * 0.65,
        )
    } else {
        rgba(palette.text_secondary)
    };
    state
        .seek_shapes_buf
        .push(Shape::Rect(egui::epaint::RectShape::new(
            thumb_r,
            1.0,
            thumb_fill,
            Stroke::new(one_px, rgba(palette.text_primary)),
            egui::StrokeKind::Inside,
        )));
    sp.extend(state.seek_shapes_buf.drain(..));
    let max_valid_frame = raw_total.saturating_sub(1);
    let seek_pos_target = |pos: Pos2| -> u32 {
        let frac = ((pos.x - track_rect.left()) / track_rect.width().max(1.0)).clamp(0.0, 1.0);
        #[allow(clippy::cast_sign_loss)]
        let target = ((frac * (max_valid_frame as f32)).round() as u32).min(max_valid_frame);
        target
    };
    if panel_enabled && raw_total > 0 {
        if seek_resp.drag_started() {
            state.seek_drag_active = true;
            pb.pause();
            if let Some(pos) = seek_resp.interact_pointer_pos() {
                pb.scrub_to_frame(seek_pos_target(pos));
            }
            action = Some(VideoPanelAction::SeekDragStart);
        } else if seek_resp.drag_stopped()
            || (state.seek_drag_active
                && !seek_resp.dragged()
                && !ui.input(|i| i.pointer.primary_down()))
        {
            state.seek_drag_active = false;
            let target = seek_resp
                .interact_pointer_pos()
                .or_else(|| seek_resp.hover_pos())
                .map_or_else(|| pb.current_frame().min(max_valid_frame), seek_pos_target);
            pb.scrub_to_frame(target);
            action = Some(VideoPanelAction::SeekDragEnd(i64::from(target)));
        } else if seek_resp.dragged() {
            if let Some(pos) = seek_resp.interact_pointer_pos() {
                let target = seek_pos_target(pos);
                pb.scrub_to_frame_paused(target);
                action = Some(VideoPanelAction::SeekDrag(i64::from(target)));
            }
        } else if seek_resp.clicked()
            && let Some(pos) = seek_resp.interact_pointer_pos()
        {
            let target = seek_pos_target(pos);
            pb.scrub_to_frame(target);
            let _ = pb.commit_scrub(clock);
            action = Some(VideoPanelAction::SeekFrame(target));
        } else if seek_resp.has_focus() {
            let step = ui.input(|i| {
                if i.key_pressed(egui::Key::ArrowLeft) {
                    -1_i32
                } else {
                    i32::from(i.key_pressed(egui::Key::ArrowRight))
                }
            });
            if step != 0 {
                // Prevent first-frame arrow press right after `request_focus()` from moving focus away.
                ui.memory_mut(|m| m.move_focus(egui::FocusDirection::None));
                let target = if step < 0 {
                    frame.saturating_sub(1)
                } else {
                    frame.saturating_add(1).min(max_valid_frame)
                };
                pb.scrub_to_frame(target);
                let _ = pb.commit_scrub(clock);
                action = Some(VideoPanelAction::SeekFrame(target));
            }
        }
    } else {
        state.seek_drag_active = false;
    }

    // Row 2 below seek bar: Play | Play line | Pause | AUTO | equal-height time & offset boxes | combos.
    ui.allocate_ui_with_layout(
        Vec2::new(transport_w, control_h),
        egui::Layout::left_to_right(egui::Align::Center).with_main_wrap(wrap_offset),
        |ui| {
            ui.spacing_mut().item_spacing.x = gap_x;
            ui.spacing_mut().interact_size.y = control_h;
            ui.spacing_mut().button_padding.y = 2.0;

            // In two rows the play group and the selectors get equal space. Keep the
            // two readouts equally wide and fill the rest with larger button hit targets.
            let play_size = Vec2::new(
                if wrap_offset && !wrap_selectors {
                    ((selectors_w - 3.0 * gap_x) * 0.25).floor()
                } else {
                    button_w
                },
                control_h,
            );
            let play_tip = catalog.get("vid-play-tip").unwrap_or("Play video");
            if playback_atlas_button(
                ui, atlas_id, cell_px, SLOT_PLAY, false, palette, play_size, play_tip,
            ) {
                pb.toggle_play(clock);
                action = Some(VideoPanelAction::PlayToggle);
            }
            let play_line_tip = catalog
                .get("vid-play-line-tip")
                .unwrap_or("Play current line");
            if playback_atlas_button(
                ui,
                atlas_id,
                cell_px,
                SLOT_PLAY_LINE,
                false,
                palette,
                play_size,
                play_line_tip,
            ) {
                action = Some(VideoPanelAction::PlayLine);
            }
            let pause_tip = catalog.get("vid-pause-tip").unwrap_or("Pause / Stop video");
            if playback_atlas_button(
                ui, atlas_id, cell_px, SLOT_PAUSE, false, palette, play_size, pause_tip,
            ) {
                if pb.is_playing() {
                    pb.toggle_play(clock);
                }
                action = Some(VideoPanelAction::Stop);
            }
            let auto_slot = if state.auto_scroll_video {
                SLOT_AUTO_ON
            } else {
                SLOT_AUTO_OFF
            };
            let autoscroll_tip = catalog
                .get("vid-autoscroll-tip")
                .unwrap_or("Autoscroll video to active line");
            if playback_atlas_button(
                ui,
                atlas_id,
                cell_px,
                auto_slot,
                state.auto_scroll_video,
                palette,
                play_size,
                autoscroll_tip,
            ) {
                state.auto_scroll_video = !state.auto_scroll_video;
            }

            if wrap_time {
                ui.end_row();
            }
            // Leave a small rounding allowance at the right edge on fractional DPI.
            let (time_w, offset_w) = if wrap_selectors {
                (
                    ui.available_rect_before_wrap().width() - 2.0,
                    transport_w - 2.0,
                )
            } else if wrap_offset {
                let available = transport_w - selectors_w - gap_x - 2.0;
                (available, available)
            } else {
                let half = ((ui.available_width() - selectors_w - 2.0 * gap_x) * 0.5).floor();
                (half, half)
            };
            let box_h = control_h;

            let has_accesskit = ui.ctx().has_accesskit_node(egui::accesskit_root_id());
            let can_seek = supplier.total_frames() > 1;
            let cur_ms = pb.current_time_ms();
            let rkey = (
                cur_ms,
                frame,
                state.active_line_start_ms,
                state.active_line_end_ms,
                state.is_approximate(),
            );
            let time_box_id = ui.make_persistent_id("hlouis_video_time_frame_box");
            if state.last_readout_key != Some(rkey) {
                let time_box_focused = ui.ctx().memory(|m| m.has_focus(time_box_id));
                if !time_box_focused {
                    state.frame_time_buf.clear();
                    let clamped = cur_ms.max(0);
                    let millis = clamped % 1_000;
                    let total_secs = clamped / 1_000;
                    let secs = total_secs % 60;
                    let total_mins = total_secs / 60;
                    let mins = total_mins % 60;
                    let hrs = total_mins / 60;
                    let _ = write!(
                        state.frame_time_buf,
                        "{hrs}:{mins:02}:{secs:02}.{millis:03} - {}{frame}",
                        if state.is_approximate() { "~" } else { "" }
                    );
                }

                let from_start = cur_ms.saturating_sub(state.active_line_start_ms);
                let to_end = cur_ms.saturating_sub(state.active_line_end_ms);
                state.offset_buf.clear();
                let _ = write!(state.offset_buf, "{from_start:+}ms; {to_end:+}ms");
                state.last_readout_key = Some(rkey);
            }
            let pos_tip = catalog
                .get("vid-pos-frame-tip")
                .unwrap_or("Video position and frame number");
            let tf_resp = ui
                .allocate_ui_with_layout(
                    Vec2::new(time_w, box_h),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.add_enabled(
                            can_seek,
                            egui::TextEdit::singleline(&mut state.frame_time_buf)
                                .id(time_box_id)
                                .font(FontId::proportional(11.0))
                                .min_size(Vec2::new(time_w, box_h))
                                .align(egui::Align2::LEFT_CENTER)
                                .margin(Margin::symmetric(6, 2))
                                .desired_width(f32::INFINITY),
                        )
                    },
                )
                .inner;
            tf_resp.widget_info(|| WidgetInfo::labeled(Role::TextInput, can_seek, pos_tip));
            let tf_resp = if tf_resp.hovered() {
                let hover_msg = if state.is_approximate() {
                    let approx = catalog
                        .get("status-video-approximate")
                        .unwrap_or("status-video-approximate");
                    state.pos_tip_buf.clear();
                    let _ = write!(state.pos_tip_buf, "{pos_tip}\n{approx}");
                    state.pos_tip_buf.as_str()
                } else {
                    pos_tip
                };
                tf_resp.on_hover_text(hover_msg)
            } else {
                tf_resp
            };
            if can_seek
                && (tf_resp.lost_focus() || tf_resp.has_focus())
                && ui.input(|i| i.key_pressed(egui::Key::Enter))
            {
                if let Some(target_f) =
                    parse_video_seek_input(&state.frame_time_buf, frame, pb, total)
                {
                    pb.scrub_to_frame(target_f);
                    let _ = pb.commit_scrub(clock);
                    action = Some(VideoPanelAction::SeekFrame(target_f));
                }
                state.last_readout_key = None;
            } else if tf_resp.lost_focus() {
                state.last_readout_key = None;
            }

            // Offset readout shares the time box height, even on its own row.
            if wrap_offset {
                ui.end_row();
            }
            let (off_rect, off_resp) =
                ui.allocate_exact_size(Vec2::new(offset_w, box_h), Sense::hover());
            let offset_tip = catalog
                .get("vid-offset-subs-tip")
                .unwrap_or("Time of this frame relative to start and end of current subs");
            off_resp.widget_info(|| WidgetInfo::labeled(Role::TextInput, false, offset_tip));
            if has_accesskit {
                let off_val = state.offset_buf.as_str();
                ui.ctx().accesskit_node_builder(off_resp.id, |node| {
                    node.set_label(offset_tip);
                    node.set_value(off_val);
                });
            }
            if ui.is_rect_visible(off_rect) {
                let is_light = is_light_palette(palette);
                let panel_bg = rgba(palette.panel_bg);
                let card_fill = if is_light {
                    shade_color(panel_bg, 10)
                } else {
                    shade_color(panel_bg, 14)
                };
                let top_bevel = if is_light {
                    with_alpha(rgba(palette.text_inverse), 185)
                } else {
                    with_alpha(rgba(palette.text_primary), 34)
                };
                let card_bd = blend_color(rgba(palette.border), rgba(palette.text_primary), 0.16);
                let text_col = rgba(palette.text_primary);
                let p = ui.painter();
                let cr = CornerRadius::same(3);
                // Top & left crisp inner highlight bevel so the readout card rises subtly off the dock.
                let bevel_y = snap_px(off_rect.top() + 1.0, ppp);
                let bevel_x = snap_px(off_rect.left() + 1.0, ppp);
                p.extend([
                    Shape::Rect(egui::epaint::RectShape::new(
                        off_rect,
                        cr,
                        card_fill,
                        Stroke::new(1.0, card_bd),
                        egui::StrokeKind::Inside,
                    )),
                    Shape::line_segment(
                        [
                            Pos2::new(off_rect.left() + 2.0, bevel_y),
                            Pos2::new(off_rect.right() - 2.0, bevel_y),
                        ],
                        Stroke::new(1.0, top_bevel),
                    ),
                    Shape::line_segment(
                        [
                            Pos2::new(bevel_x, off_rect.top() + 2.0),
                            Pos2::new(bevel_x, off_rect.bottom() - 2.0),
                        ],
                        Stroke::new(1.0, top_bevel),
                    ),
                ]);
                let from_start = cur_ms.saturating_sub(state.active_line_start_ms);
                let to_end = cur_ms.saturating_sub(state.active_line_end_ms);
                let epoch = state.crosshair_epoch.sync(ui.ctx());
                let gkey = (from_start, to_end, text_col, ppp.to_bits(), epoch);
                let galley = if state.offset_galley_key == Some(gkey)
                    && let Some(ref existing) = state.offset_galley
                {
                    std::sync::Arc::clone(existing)
                } else {
                    let built = ui.fonts_mut(|f| {
                        f.layout_no_wrap(
                            state.offset_buf.clone(),
                            FontId::proportional(11.0),
                            text_col,
                        )
                    });
                    state.offset_galley = Some(std::sync::Arc::clone(&built));
                    state.offset_galley_key = Some(gkey);
                    built
                };
                // At the fixed-zoom pane floor (160 pt), reclaim padding, not font size.
                let inset = if offset_w < 168.0 { 2.0 } else { 6.0 };
                let text_clip = off_rect.shrink2(Vec2::new(inset, 2.0));
                let ty = off_rect.center().y - galley.size().y * 0.5;
                p.with_clip_rect(text_clip).galley(
                    Pos2::new(off_rect.left() + inset, ty),
                    galley,
                    text_col,
                );
            }
            if off_resp.hovered() {
                let _ = off_resp.on_hover_text(offset_tip);
            }

            let combo_w = if wrap_selectors {
                ui.end_row();
                ui.spacing_mut().button_padding.x = 2.0;
                ((transport_w - switch_w - gap_x - 2.0) * 0.5).floor()
            } else {
                62.0
            };
            if state.second_sub_switch_visible {
                let active = state.show_second_sub_on_video;
                let sec_t = if active == state.second_sub_spring_target
                    && !state.second_sub_spring_active
                {
                    if active { 1.0 } else { 0.0 }
                } else {
                    let sec_id = ui.make_persistent_id("vid_second_sub_toggle");
                    if !state.second_sub_spring_active {
                        let _ =
                            eval_toggle_spring(ui.ctx(), sec_id, state.second_sub_spring_target);
                        state.second_sub_spring_target = active;
                        state.second_sub_spring_active = true;
                    }
                    let t = eval_toggle_spring(ui.ctx(), sec_id, active);
                    let target_f = if active { 1.0 } else { 0.0 };
                    if (t - target_f).abs() == 0.0 {
                        state.second_sub_spring_active = false;
                    }
                    t
                };
                let label = if active {
                    catalog.get("vid-second-sub-second").unwrap_or("2nd")
                } else {
                    catalog.get("vid-second-sub-main").unwrap_or("Main")
                };
                let bg = blend_color(rgba(palette.toolbar_bg), rgba(palette.selection_bg), sec_t);
                let border_col = blend_color(rgba(palette.border), rgba(palette.focus_ring), sec_t);
                let text_col = blend_color(
                    rgba(palette.text_primary),
                    rgba(palette.selection_text),
                    sec_t,
                );
                let btn = egui::Button::new(RichText::new(label).size(10.5).color(text_col))
                    .fill(bg)
                    .stroke(Stroke::new(one_px, border_col))
                    .min_size(Vec2::new(second_sub_w, control_h));
                let switch_tip = catalog
                    .get("vid-second-sub-switch-tip")
                    .unwrap_or("Switch video subtitle preview (Main / 2nd)");
                if ui.add(btn).on_hover_text(switch_tip).clicked() {
                    let next = !state.show_second_sub_on_video;
                    state.show_second_sub_on_video = next;
                    action = Some(VideoPanelAction::SetSecondSubVideo(next));
                }
            }

            let toolbar_id = ui.scope_id();
            let speed_text = format_speed_combo(state.playback_speed, &mut state.speed_buf);
            let speed_combo = egui::ComboBox::from_id_salt("video_playback_speed_combo")
                .width(combo_w)
                .height(260.0)
                .selected_text(RichText::new(speed_text).size(11.0))
                .show_ui(ui, |ui| {
                    let speed_spring_id = toolbar_id.with("video_playback_speed_popup_spring");
                    let t = eval_popup_open_spring(ui.ctx(), speed_spring_id, true);
                    if t < 1.0 {
                        ui.add_space((1.0 - t) * 4.0);
                        ui.multiply_opacity(t.max(0.05));
                    }
                    for &(spd, lbl) in PLAYBACK_SPEED_PRESETS {
                        let selected = (playback::snap_playback_speed(state.playback_speed) - spd)
                            .abs()
                            < 1e-4;
                        if ui.selectable_label(selected, lbl).clicked() {
                            state.playback_speed = spd;
                            action = Some(VideoPanelAction::SetPlaybackSpeed(spd));
                        }
                    }
                });
            if speed_combo.inner.is_some() {
                state.speed_popup_anim_active = true;
            } else if state.speed_popup_anim_active {
                let speed_spring_id = toolbar_id.with("video_playback_speed_popup_spring");
                let t = eval_popup_open_spring(ui.ctx(), speed_spring_id, false);
                if t <= 0.0 {
                    state.speed_popup_anim_active = false;
                }
            }
            if has_accesskit {
                let speed_a11y_label = catalog
                    .get("menu-playback-speed")
                    .unwrap_or("Playback Speed");
                let speed_cur_val = speed_label_static(state.playback_speed).unwrap_or("1x");
                ui.ctx()
                    .accesskit_node_builder(speed_combo.response.id, |node| {
                        node.set_label(speed_a11y_label);
                        node.set_value(speed_cur_val);
                    });
            }
            if speed_combo.response.hovered() {
                let cur_lbl = speed_label_static(state.playback_speed).unwrap_or("1x");
                let speed_num = cur_lbl.trim_end_matches('x');
                if !catalog.format_into(
                    "status-playback-speed",
                    &[("speed", speed_num)],
                    &mut state.speed_tip_buf,
                ) {
                    state.speed_tip_buf.clear();
                    let _ = write!(state.speed_tip_buf, "Playback speed: {cur_lbl}");
                }
                let _ = speed_combo
                    .response
                    .on_hover_text(state.speed_tip_buf.as_str());
            }

            let fit_label = catalog.get("vid-zoom-fit").unwrap_or("Fit");
            let zoom_text = if state.zoom_mode == ZoomMode::Fit {
                std::borrow::Cow::Borrowed(fit_label)
            } else {
                format_zoom_tenths(state.zoom_tenths)
            };
            let zoom_a11y_val = zoom_text.clone();
            let zoom_combo = egui::ComboBox::from_id_salt("video_zoom_combo")
                .width(combo_w)
                .selected_text(RichText::new(zoom_text).size(11.0))
                .show_ui(ui, |ui| {
                    let zoom_spring_id = toolbar_id.with("video_zoom_popup_spring");
                    let t = eval_popup_open_spring(ui.ctx(), zoom_spring_id, true);
                    if t < 1.0 {
                        ui.add_space((1.0 - t) * 4.0);
                        ui.multiply_opacity(t.max(0.05));
                    }
                    if ui
                        .selectable_label(state.zoom_mode == ZoomMode::Fit, fit_label)
                        .clicked()
                    {
                        state.zoom_mode = ZoomMode::Fit;
                        state.display.pan = visual_tools::Vec2::default();
                    }
                    for &z in ZOOM_PRESETS_TENTHS {
                        if ui
                            .selectable_label(
                                state.zoom_mode == ZoomMode::Fixed && state.zoom_tenths == z,
                                format_zoom_tenths(z),
                            )
                            .clicked()
                        {
                            state.zoom_tenths = z;
                            state.zoom_mode = ZoomMode::Fixed;
                        }
                    }
                });
            if zoom_combo.inner.is_some() {
                state.zoom_popup_anim_active = true;
            } else if state.zoom_popup_anim_active {
                let zoom_spring_id = toolbar_id.with("video_zoom_popup_spring");
                let t = eval_popup_open_spring(ui.ctx(), zoom_spring_id, false);
                if t <= 0.0 {
                    state.zoom_popup_anim_active = false;
                }
            }
            let zoom_tip = catalog.get("vid-zoom-tip").unwrap_or("Video zoom");
            if has_accesskit {
                ui.ctx()
                    .accesskit_node_builder(zoom_combo.response.id, |node| {
                        node.set_label(zoom_tip);
                        node.set_value(zoom_a11y_val.as_ref());
                    });
            }
            if zoom_combo.response.hovered() {
                let _ = zoom_combo.response.on_hover_text(zoom_tip);
            }
        },
    );

    action
}

/// Parses user input in the video time/frame box (`"123"`, `"0:01:23.456"`, `"0:01:23.45"`, or
/// `"0:01:23.456 - 123"`), returning the clamped target frame index.
#[must_use]
pub fn parse_video_seek_input(
    input: &str,
    current_frame: u32,
    pb: &PlaybackController,
    total_frames: u32,
) -> Option<u32> {
    if total_frames == 0 {
        return None;
    }
    let max_f = total_frames - 1;
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(f) = trimmed.parse::<u32>() {
        return Some(f.min(max_f));
    }
    if let Some((left, right)) = trimmed.split_once(" - ") {
        let parsed_frame = right
            .trim()
            .trim_start_matches('~')
            .trim()
            .parse::<u32>()
            .ok();
        let parsed_time = parse_hms_ms(left.trim());
        if let Some(f) = parsed_frame
            && f != current_frame
        {
            return Some(f.min(max_f));
        }
        if let Some(ms) = parsed_time {
            return Some(pb.frame_for_time_ms(ms).min(max_f));
        }
        return parsed_frame.map(|f| f.min(max_f));
    }
    let ms = parse_hms_ms(trimmed)?;
    Some(pb.frame_for_time_ms(ms).min(max_f))
}

fn parse_hms_ms(s: &str) -> Option<i64> {
    let mut parts = s.split(':');
    let h: i64 = parts.next()?.trim().parse().ok()?;
    let m: i64 = parts.next()?.trim().parse().ok()?;
    let sec_part = parts.next()?.trim();
    if parts.next().is_some() || h < 0 || !(0..60).contains(&m) {
        return None;
    }
    let (sec_str, frac_str) = sec_part.split_once('.').unwrap_or((sec_part, "0"));
    let sec: i64 = sec_str.parse().ok()?;
    if !(0..60).contains(&sec) || !frac_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let frac_ms: i64 = match frac_str.len() {
        0 => 0,
        1 => frac_str.parse::<i64>().ok()? * 100,
        2 => frac_str.parse::<i64>().ok()? * 10,
        _ => frac_str[..3].parse::<i64>().ok()?,
    };
    let total_secs = h
        .checked_mul(3600)?
        .checked_add(m.checked_mul(60)?)?
        .checked_add(sec)?;
    total_secs.checked_mul(1_000)?.checked_add(frac_ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::Harness;
    use i18n_catalog::Locale;
    use keyframes::Timecodes;
    use playback::PlaybackConfig;
    use theme::ThemeSpec;
    use visual_tools::Vec2 as V2;

    struct DummySupplier {
        rgba: Vec<u8>,
    }
    impl DummySupplier {
        fn new() -> Self {
            Self {
                rgba: vec![40; 64 * 36 * 4],
            }
        }
    }
    impl VideoFrameSupplier for DummySupplier {
        fn total_frames(&self) -> u32 {
            240
        }
        fn is_keyframe(&self, frame: u32) -> bool {
            frame.is_multiple_of(24)
        }
        fn frame_revision(&self, _frame: u32) -> u64 {
            1
        }
        fn frame_rgba(&self, _frame: u32) -> Option<RgbaFrameRef<'_>> {
            Some(RgbaFrameRef {
                width: 64,
                height: 36,
                rgba: &self.rgba,
            })
        }
    }

    struct ZeroClock;
    impl Clock for ZeroClock {
        fn now_ns(&self) -> u64 {
            0
        }
    }

    #[test]
    fn video_panel_renders_with_kittest_and_caches_frame_texture() {
        let mut state = VideoPanelState::new(1280, 720);
        state.active_tool = ActiveVisualTool::VectorClip;
        state.vclip_path = VectorClipPath::parse("m 100 100 l 400 100 l 400 300 l 100 300", false);
        let sup = DummySupplier::new();
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let mut pb = PlaybackController::new(tc, 240, vec![0, 24, 48], PlaybackConfig::default());
        let pal = theme::palette(ThemeSpec::Light);
        let cat = Catalog::for_locale(Locale::En);
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let mut inited = false;

        let mut harness = Harness::builder()
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
                assert_eq!(state.texture_uploads(), 1);
            });
        harness.run();
        harness.step();
    }

    #[test]
    fn parse_video_seek_input_handles_tilde_non_ascii_negative_and_overflow() {
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let pb = PlaybackController::new(tc, 240, vec![0], PlaybackConfig::default());
        assert_eq!(
            parse_video_seek_input("0:00:00.000 - ~100", 0, &pb, 240),
            Some(100)
        );
        assert_eq!(parse_video_seek_input("0:00:01.éé", 0, &pb, 240), None);
        assert_eq!(parse_video_seek_input("0:00:01.aé", 0, &pb, 240), None);
        assert_eq!(parse_video_seek_input("-1:00:00.000", 0, &pb, 240), None);
        assert_eq!(parse_video_seek_input("0:-5:00.000", 0, &pb, 240), None);
        assert_eq!(parse_video_seek_input("0:00:01.-5", 0, &pb, 240), None);
        assert_eq!(parse_video_seek_input("0:65:00.000", 0, &pb, 240), None);
        assert_eq!(
            parse_video_seek_input("9999999999999999:00:00.000", 0, &pb, 240),
            None
        );
        assert_eq!(parse_video_seek_input("10", 0, &pb, 0), None);
    }

    #[test]
    fn rotated_and_flipped_overlay_coords_roundtrip_and_drag() {
        let mut state = VideoPanelState::new(1920, 1080);
        let vr = Rect::from_min_size(Pos2::new(40.0, 20.0), Vec2::new(360.0, 640.0));
        for rot in [
            Rotation::Deg0,
            Rotation::Deg90,
            Rotation::Deg180,
            Rotation::Deg270,
        ] {
            for flip_h in [false, true] {
                for flip_v in [false, true] {
                    state.display.rotation = rot;
                    state.display.flip_h = flip_h;
                    state.display.flip_v = flip_v;
                    let scr = state.overlay.script_to_screen_transformed(
                        &state.display,
                        vr,
                        480.0,
                        270.0,
                    );
                    let back = state
                        .overlay
                        .screen_to_script_transformed(&state.display, vr, scr);
                    assert!(
                        (back.x - 480.0).abs() < 1e-3 && (back.y - 270.0).abs() < 1e-3,
                        "roundtrip failed for {rot:?} fh={flip_h} fv={flip_v}: {back:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn affine_vclip_transform_matches_script_to_screen_all_orientations() {
        let mut state = VideoPanelState::new(1920, 1080);
        state.vclip_path.scale = 3;
        let vr = Rect::from_min_size(Pos2::new(40.0, 20.0), Vec2::new(360.0, 640.0));
        let sample_clip = V2::new(1920.0, 1080.0); // clip coords (scale 3 -> script 480, 270)
        for rot in [
            Rotation::Deg0,
            Rotation::Deg90,
            Rotation::Deg180,
            Rotation::Deg270,
        ] {
            for flip_h in [false, true] {
                for flip_v in [false, true] {
                    state.display.rotation = rot;
                    state.display.flip_h = flip_h;
                    state.display.flip_v = flip_v;
                    let script = state.vclip_path.clip_to_script(sample_clip);
                    let expected = state.overlay.script_to_screen_transformed(
                        &state.display,
                        vr,
                        script.x,
                        script.y,
                    );
                    let affine = overlay::ClipToScreenAffine::from_state(&state, vr);
                    let actual = affine.map(sample_clip);
                    assert!(
                        (actual.x - expected.x).abs() < 1e-3
                            && (actual.y - expected.y).abs() < 1e-3,
                        "affine mismatch for {rot:?} fh={flip_h} fv={flip_v}: actual={actual:?} expected={expected:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn vector_clip_coord_scale_maps_drag_and_paint_accurately() {
        let mut state = VideoPanelState::new(1920, 1080);
        state.active_tool = ActiveVisualTool::VectorClip;
        // scale = 3 -> coord_scale = 2^(3-1) = 4.0; clip (400, 400) == script (100, 100).
        state.vclip_path = VectorClipPath::parse("3, m 400 400 l 800 400 l 800 800", false);
        assert!((state.vclip_path.coord_scale() - 4.0).abs() < 1e-9);

        let vr = Rect::from_min_size(Pos2::new(0.0, 0.0), Vec2::new(960.0, 540.0));
        // Drag vertex 0 to screen center (480, 270) == script (960, 540) == clip (3840, 2160).
        state.dragging_vertex = Some(0);
        assert!(drag_vector_clip_vertex_step(
            &mut state,
            vr,
            Pos2::new(480.0, 270.0)
        ));
        let moved = state.vclip_path.vertices[0].pos;
        assert!((moved.x - 3840.0).abs() < 1e-3);
        assert!((moved.y - 2160.0).abs() < 1e-3);
        let back_script = state.vclip_path.clip_to_script(moved);
        assert!((back_script.x - 960.0).abs() < 1e-3);
        assert!((back_script.y - 540.0).abs() < 1e-3);
        assert!(state.overlay.vclip_tag_scratch.starts_with(r"\clip(3,"));
    }

    #[test]
    fn playback_speed_formatting_and_toolbar_badge() {
        let mut buf = String::new();
        assert!(!format_playback_speed_into(1.0, &mut buf));
        assert!(!format_playback_speed_into(f64::NAN, &mut buf));
        assert!(!format_playback_speed_into(0.0, &mut buf));

        assert!(format_playback_speed_into(1.5, &mut buf));
        assert_eq!(buf, "1.5x");
        assert!(format_playback_speed_into(0.75, &mut buf));
        assert_eq!(buf, "0.75x");
        assert!(format_playback_speed_into(2.0, &mut buf));
        assert_eq!(buf, "2x");
        assert!(format_playback_speed_into(0.5, &mut buf));
        assert_eq!(buf, "0.5x");

        // Verify toolbar renders cleanly with non-1.0 playback speed and overscan enabled.
        let mut state = VideoPanelState::new(1280, 720);
        state.playback_speed = 1.5;
        state.show_overscan = true;
        state.display.rotation = Rotation::Deg90;
        let sup = DummySupplier::new();
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let mut pb = PlaybackController::new(tc, 240, vec![0, 24, 48], PlaybackConfig::default());
        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let mut harness = Harness::builder()
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
            });
        harness.run();
    }

    #[test]
    fn set_sar_syncs_display_effective_aspect_and_bezier_overlay_paints() {
        let mut state = VideoPanelState::new(720, 480);
        state.set_sar(32, 27);
        let expected = (720.0 * 32.0) / (480.0 * 27.0);
        assert!((state.display.effective_aspect() - expected).abs() < 1e-6);
        assert!((f64::from(state.display_aspect) - expected).abs() < 1e-5);

        state.active_tool = ActiveVisualTool::VectorClip;
        state.vclip_path.append_line(V2::new(100.0, 100.0));
        state.vclip_path.append_bicubic(V2::new(500.0, 300.0));
        let pal = theme::palette(ThemeSpec::Dark);
        let ctx = egui::Context::default();
        let vr = Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 360.0));
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(vr),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let painter = ui.painter_at(vr);
                    paint_visual_overlay(&painter, vr, 720.0, 480.0, &mut state, &pal, 1.0);
                });
            },
        );
        out.textures_delta.clear();
        assert!(out.shapes.len() >= 2);
    }

    #[test]
    fn overscan_mask_emits_two_single_rect_strokes() {
        let mut state = VideoPanelState::new(1280, 720);
        state.show_overscan = true;
        let pal = theme::palette(ThemeSpec::Dark);
        let ctx = egui::Context::default();
        let vr = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 720.0));
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(vr),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let painter = ui.painter_at(vr);
                    paint_visual_overlay(&painter, vr, 1280.0, 720.0, &mut state, &pal, 1.0);
                });
            },
        );
        out.textures_delta.clear();
        // CentralPanel bg + 2 single rect_stroke calls for 5% Action Safe and 10% Title Safe
        // (regression guard against ~800 dashed line_segment primitives).
        assert!(
            out.shapes.len() <= 6,
            "expected single rect_stroke per safe zone, got {} shapes",
            out.shapes.len()
        );
    }

    #[test]
    fn second_sub_video_switch_hidden_when_disabled_and_toggles_when_visible() {
        use egui_kittest::kittest::Queryable as _;
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;

        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let pal = theme::palette(ThemeSpec::Light);
        let cat = Catalog::for_locale(Locale::En);

        // 1. Hidden when second_sub_switch_visible == false.
        let mut state_off = VideoPanelState::new(1280, 720);
        assert!(!state_off.second_sub_switch_visible);
        assert!(!state_off.show_second_sub_on_video);
        let sup_off = DummySupplier::new();
        let mut pb_off =
            PlaybackController::new(tc.clone(), 240, vec![0], PlaybackConfig::default());
        let pal_off = pal.clone();
        let cat_off = cat.clone();
        let mut harness_off = Harness::builder()
            .with_size(Vec2::new(640.0, 360.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let _ = show_video_panel(
                    ui,
                    &mut state_off,
                    &sup_off,
                    &mut pb_off,
                    &ZeroClock,
                    &pal_off,
                    &cat_off,
                );
            });
        harness_off.run();
        assert!(harness_off.query_by_label("Main").is_none());
        assert!(harness_off.query_by_label("2nd").is_none());

        // 2. Visible and toggles cleanly when second_sub_switch_visible == true.
        let mut state_on = VideoPanelState::new(1280, 720);
        state_on.second_sub_switch_visible = true;
        let sup_on = DummySupplier::new();
        let mut pb_on = PlaybackController::new(tc, 240, vec![0], PlaybackConfig::default());
        let actions: Rc<RefCell<Vec<VideoPanelAction>>> = Rc::new(RefCell::new(Vec::new()));
        let actions_ui = actions.clone();
        let show_flag = Rc::new(Cell::new(false));
        let show_flag_ui = show_flag.clone();
        let mut harness_on = Harness::builder()
            .with_size(Vec2::new(640.0, 360.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if let Some(act) = show_video_panel(
                    ui,
                    &mut state_on,
                    &sup_on,
                    &mut pb_on,
                    &ZeroClock,
                    &pal,
                    &cat,
                ) {
                    actions_ui.borrow_mut().push(act);
                }
                show_flag_ui.set(state_on.show_second_sub_on_video);
            });
        harness_on.run();
        assert!(!show_flag.get());
        harness_on.get_by_label("Main").click();
        harness_on.run();
        assert!(show_flag.get());
        assert_eq!(
            *actions.borrow(),
            vec![VideoPanelAction::SetSecondSubVideo(true)]
        );
        harness_on.get_by_label("2nd").click();
        harness_on.run();
        assert!(!show_flag.get());
        assert_eq!(
            *actions.borrow(),
            vec![
                VideoPanelAction::SetSecondSubVideo(true),
                VideoPanelAction::SetSecondSubVideo(false),
            ]
        );
    }

    struct BadRgbaSupplier {
        width: u32,
        height: u32,
        rgba: Vec<u8>,
        total: u32,
    }
    impl VideoFrameSupplier for BadRgbaSupplier {
        fn total_frames(&self) -> u32 {
            self.total
        }
        fn is_keyframe(&self, _frame: u32) -> bool {
            true
        }
        fn frame_revision(&self, _frame: u32) -> u64 {
            1
        }
        fn frame_rgba(&self, _frame: u32) -> Option<RgbaFrameRef<'_>> {
            Some(RgbaFrameRef {
                width: self.width,
                height: self.height,
                rgba: &self.rgba,
            })
        }
    }

    #[test]
    fn prepare_frame_image_rejects_mismatched_rgba_len_without_panicking() {
        let short = BadRgbaSupplier {
            width: 64,
            height: 36,
            rgba: vec![0u8; 10],
            total: 1,
        };
        assert!(prepare_frame_image(&short, 0, 8192).is_none());

        let zero_dim = BadRgbaSupplier {
            width: 0,
            height: 36,
            rgba: Vec::new(),
            total: 1,
        };
        assert!(prepare_frame_image(&zero_dim, 0, 8192).is_none());

        let valid = BadRgbaSupplier {
            width: 4,
            height: 2,
            rgba: vec![255u8; 4 * 2 * 4],
            total: 1,
        };
        assert!(prepare_frame_image(&valid, 0, 8192).is_some());

        let oversized = BadRgbaSupplier {
            width: 8194,
            height: 64,
            rgba: vec![180u8; 8194 * 64 * 4],
            total: 1,
        };
        let clamped = prepare_frame_image(&oversized, 0, 8192).expect("clamped image");
        let [cw, ch] = clamped.resolution();
        assert!(
            cw <= 8192 && ch <= 8192,
            "oversized RGBA frame must downscale within max_texture_side=8192, got {:?}",
            [cw, ch]
        );
        assert_eq!(cw, 8192);
        assert_eq!(ch, 63);
    }

    #[test]
    fn one_frame_video_seek_clamps_to_zero_without_oob() {
        let mut state = VideoPanelState::new(320, 180);
        let sup = BadRgbaSupplier {
            width: 4,
            height: 2,
            rgba: vec![0u8; 4 * 2 * 4],
            total: 1,
        };
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let mut pb = PlaybackController::new(tc, 1, vec![0], PlaybackConfig::default());
        let pal = theme::palette(ThemeSpec::Light);
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 360.0));

        // Frame 1: lay out seek bar and locate its approximate Y position near bottom.
        let mut out1 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
                });
            },
        );
        out1.textures_delta.clear();

        // Click on the right side of the seek bar (below canvas_rect).
        let click_pos = Pos2::new(
            screen.right() - 20.0,
            state.last_canvas_rect.bottom() + 10.0,
        );
        let mut seen_seek: Option<u32> = None;
        for pressed in [true, false] {
            let mut input = egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            };
            input.events.push(egui::Event::PointerMoved(click_pos));
            input.events.push(egui::Event::PointerButton {
                pos: click_pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            });
            let mut out = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    if let Some(VideoPanelAction::SeekFrame(f)) =
                        show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat)
                    {
                        seen_seek = Some(f);
                    }
                });
            });
            out.textures_delta.clear();
        }
        assert_eq!(pb.current_frame(), 0);
        if let Some(f) = seen_seek {
            assert_eq!(f, 0, "1-frame video seek must clamp to 0, got {f}");
        }
    }

    #[test]
    fn visual_hotkeys_ignore_focused_text_field_and_tool_switch_emits_drag_end() {
        let mut state = VideoPanelState::new(1280, 720);
        state.active_tool = ActiveVisualTool::Drag;
        state.overlay.set_drag_active_for_test(true);

        // Switching tool mid-drag must emit DragEnd for the previous tool and clear drag_active.
        state.set_active_tool(ActiveVisualTool::RotateZ);
        assert_eq!(state.active_tool, ActiveVisualTool::RotateZ);
        assert!(!state.overlay.is_dragging());
        assert_eq!(
            state.overlay.pending_events,
            vec![VisualOverlayEvent::DragEnd {
                tool: ActiveVisualTool::Drag
            }]
        );

        // Focused text field must suppress single-letter visual tool hotkeys.
        let ctx = egui::Context::default();
        let mut text_buf = String::from("hello");
        let text_id = egui::Id::unique("focused_text_field");
        let mut out1 = ctx.run_ui(egui::RawInput::default(), |ui| {
            let resp = ui.add(egui::TextEdit::singleline(&mut text_buf).id(text_id));
            resp.request_focus();
        });
        out1.textures_delta.clear();

        let mut input = egui::RawInput::default();
        input.events.push(egui::Event::Key {
            key: egui::Key::F,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        let mut hotkey_fired = false;
        let mut out2 = ctx.run_ui(input, |ui| {
            let _ = ui.add(egui::TextEdit::singleline(&mut text_buf).id(text_id));
            hotkey_fired = overlay::handle_visual_tool_hotkeys(ui, &mut state);
        });
        out2.textures_delta.clear();
        assert!(
            !hotkey_fired,
            "hotkey must not fire while text field is focused"
        );
        assert_eq!(state.active_tool, ActiveVisualTool::RotateZ);
    }

    #[test]
    fn freehand_tool_switch_does_not_emit_stray_drag_end() {
        let mut state = VideoPanelState::new(1280, 720);
        state.active_tool = ActiveVisualTool::VectorClip;
        state.vclip_mode = VectorClipMode::Freehand;
        state.overlay.set_freehand_active_for_test();

        state.set_active_tool(ActiveVisualTool::Cross);
        assert!(!state.overlay.is_dragging());
        assert!(
            state.overlay.pending_events.is_empty(),
            "freehand never emitted DragBegin, so cancelling must not emit stray DragEnd"
        );
    }

    #[test]
    fn zero_size_viewport_inf_ppp_and_extreme_timestamps_do_not_panic() {
        let mut state = VideoPanelState::new(1280, 720);
        state.active_line_start_ms = i64::MIN;
        state.active_line_end_ms = i64::MAX;
        state.active_tool = ActiveVisualTool::Perspective;
        let pal = theme::palette(ThemeSpec::Dark);
        let ctx = egui::Context::default();
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 360.0))),
                ..Default::default()
            },
            |ui| {
                let painter =
                    ui.painter_at(Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 360.0)));
                paint_visual_overlay(
                    &painter,
                    Rect::NOTHING,
                    1280.0,
                    720.0,
                    &mut state,
                    &pal,
                    f32::INFINITY,
                );
                paint_visual_overlay(
                    &painter,
                    Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 360.0)),
                    1280.0,
                    720.0,
                    &mut state,
                    &pal,
                    f32::INFINITY,
                );
            },
        );
        out.textures_delta.clear();

        // Render full video panel with extreme timestamps (must not overflow on cur_ms - start_ms).
        let sup = DummySupplier::new();
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let mut pb = PlaybackController::new(tc, 240, vec![0], PlaybackConfig::default());
        let cat = Catalog::for_locale(Locale::En);
        let mut out2 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 360.0))),
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
            },
        );
        out2.textures_delta.clear();
    }

    #[test]
    fn zoom_presets_up_to_800_percent_and_playback_speed_combo_emits_action() {
        use egui_kittest::kittest::Queryable as _;
        use std::cell::RefCell;
        use std::rc::Rc;

        assert_eq!(zoom_presets_tenths(), &[250, 375, 500, 750, 1000]);
        assert_eq!(step_zoom_preset(750, true), 1000);
        assert_eq!(step_zoom_preset(1000, true), 1000);
        assert_eq!(step_zoom_preset(1000, false), 750);
        assert_eq!(step_zoom_preset(250, false), 250);
        assert_eq!(step_zoom_preset(125, false), 250);
        assert_eq!(zoom_label_static(125), None);
        assert_eq!(zoom_label_static(250), Some("25%"));
        assert_eq!(zoom_label_static(500), Some("50%"));
        assert_eq!(zoom_label_static(1000), Some("100%"));
        assert_eq!(zoom_label_static(2000), None);

        let mut buf = String::new();
        assert!(format_playback_speed_into(0.25, &mut buf));
        assert_eq!(buf, "0.25x");
        assert!(format_playback_speed_into(3.0, &mut buf));
        assert_eq!(buf, "3x");
        assert!(format_playback_speed_into(4.0, &mut buf));
        assert_eq!(buf, "4x");

        let mut state = VideoPanelState::new(1280, 720);
        let sup = DummySupplier::new();
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let mut pb = PlaybackController::new(tc, 240, vec![0], PlaybackConfig::default());
        let pal = theme::palette(ThemeSpec::Light);
        let cat = Catalog::for_locale(Locale::En);
        let actions: Rc<RefCell<Vec<VideoPanelAction>>> = Rc::new(RefCell::new(Vec::new()));
        let actions_ui = actions.clone();

        let mut harness = Harness::builder()
            .with_size(Vec2::new(720.0, 420.0))
            .with_max_steps(16)
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if let Some(act) =
                    show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat)
                {
                    actions_ui.borrow_mut().push(act);
                }
            });
        harness.run();
        let speed_combo_node =
            harness.get_by_role_and_label(egui::accesskit::Role::ComboBox, "Playback Speed");
        assert_eq!(
            speed_combo_node.value().as_deref(),
            Some("1x"),
            "default playback speed dropdown must display 1x"
        );
        speed_combo_node.click();
        harness.run();
        assert!(harness.query_by_label("4x").is_some());
        harness.get_by_label("4x").click();
        harness.run();
        assert!(
            actions.borrow().iter().any(
                |a| matches!(a, VideoPanelAction::SetPlaybackSpeed(s) if (*s - 4.0).abs() < 1e-6)
            ),
            "expected SetPlaybackSpeed(4.0), got {:?}",
            *actions.borrow()
        );
    }

    #[test]
    fn p1_2_crosshair_galley_reused_when_cursor_fixed() {
        let mut state = VideoPanelState::new(1280, 720);
        state.active_tool = ActiveVisualTool::Cross;
        let sup = DummySupplier::new();
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let mut pb = PlaybackController::new(tc, 240, vec![0], PlaybackConfig::default());
        let pal = theme::palette(ThemeSpec::Light);
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(720.0, 420.0));
        let hover = Pos2::new(360.0, 210.0);

        for _ in 0..2 {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events: vec![egui::Event::PointerMoved(hover)],
                    ..Default::default()
                },
                |ui| {
                    let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
                },
            );
            out.textures_delta.clear();
        }
        let a1 =
            std::sync::Arc::clone(state.crosshair_glyph_atlas.as_ref().expect("glyph atlas 1"));
        let m1 = std::sync::Arc::clone(
            &state
                .crosshair_mesh_cache
                .as_ref()
                .expect("mesh cache 1")
                .mesh,
        );

        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![egui::Event::PointerMoved(hover)],
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
            },
        );
        out.textures_delta.clear();
        let a2 = state.crosshair_glyph_atlas.as_ref().expect("glyph atlas 2");
        let m2 = &state
            .crosshair_mesh_cache
            .as_ref()
            .expect("mesh cache 2")
            .mesh;
        assert!(
            std::sync::Arc::ptr_eq(&a1, a2),
            "crosshair 13-glyph atlas Arc must be reused when cursor coordinate is unchanged"
        );
        assert!(
            std::sync::Arc::ptr_eq(&m1, m2),
            "crosshair Mesh Arc must be reused when cursor coordinate is unchanged"
        );
    }

    #[test]
    fn b11_fixed_zoom_rotated_anamorphic_and_pan_match_display_geometry() {
        let mut state = VideoPanelState::new(720, 480);
        state.set_sar(32, 27); // ~16:9 DAR -> unrotated ~853.33 x 480
        state.zoom_mode = ZoomMode::Fixed;
        state.zoom_tenths = 1000;
        state.display.rotation = Rotation::Deg90;
        let (dw, dh) = state.fixed_zoom_draw_size();
        let expected_h = 720.0_f32 * (32.0 / 27.0);
        assert!(
            (dw - 480.0).abs() < 0.1 && (dh - expected_h).abs() < 0.2,
            "expected rotated fixed-zoom draw size (480, {expected_h}), got ({dw}, {dh})"
        );

        state.display.pan = V2::new(25.0, -15.0);
        let sup = DummySupplier::new();
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let mut pb = PlaybackController::new(tc, 240, vec![0], PlaybackConfig::default());
        let pal = theme::palette(ThemeSpec::Light);
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(440.0, 600.0));
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
            },
        );
        out.textures_delta.clear();
        assert!(
            (state.last_video_rect.width() - 480.0).abs() < 0.2
                && (state.last_video_rect.height() - expected_h).abs() < 0.2,
            "fixed zoom must not cap to canvas_rect: {:?}",
            state.last_video_rect.size()
        );
        let diff = state.last_video_rect.center() - state.last_canvas_rect.center();
        assert!(
            (diff.x - 25.0).abs() < 0.5 && (diff.y + 15.0).abs() < 0.5,
            "expected pan (25, -15) reflected in last_video_rect, got {diff:?}"
        );
    }

    #[test]
    fn eyedropper_ass_bgr_sampling_modifiers_loupe_and_guides() {
        struct ColorGridSupplier {
            rgba: Vec<u8>,
        }
        impl VideoFrameSupplier for ColorGridSupplier {
            fn total_frames(&self) -> u32 {
                10
            }
            fn is_keyframe(&self, frame: u32) -> bool {
                frame == 0
            }
            fn frame_revision(&self, _frame: u32) -> u64 {
                1
            }
            fn frame_rgba(&self, _frame: u32) -> Option<RgbaFrameRef<'_>> {
                Some(RgbaFrameRef {
                    width: 64,
                    height: 36,
                    rgba: &self.rgba,
                })
            }
        }

        let mut rgba = vec![0u8; 64 * 36 * 4];
        for p in rgba.as_chunks_mut::<4>().0 {
            p[0] = 0x12; // R
            p[1] = 0x34; // G
            p[2] = 0xAB; // B
            p[3] = 255;
        }
        let sup = ColorGridSupplier { rgba };
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let mut pb = PlaybackController::new(tc, 10, vec![0], PlaybackConfig::default());
        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(720.0, 420.0));

        let mut state = VideoPanelState::new(1280, 720);
        state.eyedropper_active = true;
        state.guide_mode = VideoGuideMode::SafeTitle;

        // Hover to warm video_rect and render 8x loupe + guides.
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![egui::Event::PointerMoved(Pos2::new(360.0, 200.0))],
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
            },
        );
        out.textures_delta.clear();
        let click_pt = state.last_video_rect.center();

        // Click with Shift held -> Outline color (\3c&HAB3412&).
        let shift_mods = egui::Modifiers {
            shift: true,
            ..Default::default()
        };
        let mut out2 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![
                    egui::Event::PointerMoved(click_pt),
                    egui::Event::PointerButton {
                        pos: click_pt,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: shift_mods,
                    },
                    egui::Event::PointerButton {
                        pos: click_pt,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: shift_mods,
                    },
                ],
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
            },
        );
        out2.textures_delta.clear();

        let pick = state
            .last_eyedropper_pick
            .as_ref()
            .expect("eyedropper pick");
        assert_eq!(pick.target, EyedropperTarget::Outline);
        assert_eq!(pick.hex_rgb, "#1234AB");
        assert_eq!(pick.ass_bgr, "&HAB3412&");
        assert_eq!(pick.ass_tag, r"\3c&HAB3412&");
    }

    #[test]
    fn gpu_uv_sampler_fallback_drives_eyedropper_without_frame_rgba_or_image() {
        struct GpuOnlySupplier;
        impl VideoFrameSupplier for GpuOnlySupplier {
            fn total_frames(&self) -> u32 {
                10
            }
            fn is_keyframe(&self, _f: u32) -> bool {
                true
            }
            fn frame_revision(&self, _f: u32) -> u64 {
                1
            }
            fn frame_rgba(&self, _f: u32) -> Option<RgbaFrameRef<'_>> {
                None
            }
            fn sample_pixel_uv_rgba(&self, _frame: u32, u: f64, v: f64) -> Option<[u8; 4]> {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                Some([
                    (u.clamp(0.0, 1.0) * 200.0).round() as u8,
                    (v.clamp(0.0, 1.0) * 150.0).round() as u8,
                    77,
                    255,
                ])
            }
        }
        let mut display = VideoDisplayState::new(1280.0, 720.0, 1280.0, 720.0);
        display.rotation = Rotation::Deg90;
        let (px, fw, fh) = sample_screen_uv_rgba(&GpuOnlySupplier, 0, None, &display, 0.5, 0.25)
            .expect("GPU UV fallback must resolve pixel");
        assert_eq!((fw, fh), (1280, 720));
        assert_eq!(px[2], 77);
    }

    #[test]
    fn rotate_z_drag_and_arm_stay_consistent_under_flip_and_rotation() {
        let mut state = VideoPanelState::new(1280, 720);
        state.active_tool = ActiveVisualTool::RotateZ;
        state.overlay.origin_pos = [640.0, 360.0];
        state.overlay.rot_z = 90.0;
        let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 360.0));
        for (rot, fh, fv) in [
            (Rotation::Deg0, false, false),
            (Rotation::Deg0, true, false),
            (Rotation::Deg0, false, true),
            (Rotation::Deg90, false, false),
            (Rotation::Deg180, true, true),
            (Rotation::Deg270, true, false),
        ] {
            state.display.rotation = rot;
            state.display.flip_h = fh;
            state.display.flip_v = fv;
            let (orig, ex, ey) =
                overlay::rotate_z_screen_basis(&state.overlay, &state.display, rect);
            let theta = (state.overlay.rot_z as f32).to_radians();
            let arm = orig + (ex * theta.cos() - ey * theta.sin()) * 48.0;
            let d = arm - orig;
            let computed = visual_tools::compute_frz_deg(
                visual_tools::Vec2::new(0.0, 0.0),
                visual_tools::Vec2::new(f64::from(d.dot(ex)), f64::from(d.dot(ey))),
                visual_tools::Modifiers::default(),
            );
            assert!(
                (computed - 90.0).abs() < 0.01,
                "RotateZ handle/drag mismatch for {rot:?} flip=({fh},{fv}): {computed}"
            );
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn ctrl_wheel_cursor_anchored_zoom_to_100pct_and_middle_pan_work() {
        let mut state = VideoPanelState::new(2560, 1440);
        state.zoom_mode = ZoomMode::Fixed;
        state.zoom_tenths = 250;
        let sup = DummySupplier::new();
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let mut pb = PlaybackController::new(tc, 240, vec![0], PlaybackConfig::default());
        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(600.0, 400.0));

        // Frame 1: initialize canvas/video_rect at 25%.
        let mut out0 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
            },
        );
        out0.textures_delta.clear();
        let anchor = state.last_video_rect.lerp_inside(Vec2::new(0.75, 0.35));
        let before_uv = Pos2::new(
            (anchor.x - state.last_video_rect.left()) / state.last_video_rect.width(),
            (anchor.y - state.last_video_rect.top()) / state.last_video_rect.height(),
        );
        let ctrl_mods = egui::Modifiers {
            ctrl: true,
            ..Default::default()
        };

        // Zoom in repeatedly via Ctrl+Wheel from 250 (25%) up to 1000 (100%) and clamp there.
        for _ in 0..8 {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events: vec![
                        egui::Event::PointerMoved(anchor),
                        egui::Event::MouseWheel {
                            unit: egui::MouseWheelUnit::Point,
                            delta: Vec2::new(0.0, 40.0),
                            phase: egui::TouchPhase::Move,
                            source: egui::MouseWheelSource::Unknown,
                            modifiers: ctrl_mods,
                        },
                    ],
                    ..Default::default()
                },
                |ui| {
                    let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
                },
            );
            out.textures_delta.clear();
        }
        assert_eq!(state.zoom_mode, ZoomMode::Fixed);
        assert_eq!(state.zoom_tenths, 1000);
        let after_uv = Pos2::new(
            (anchor.x - state.last_video_rect.left()) / state.last_video_rect.width(),
            (anchor.y - state.last_video_rect.top()) / state.last_video_rect.height(),
        );
        assert!(
            (before_uv.x - after_uv.x).abs() < 1e-3 && (before_uv.y - after_uv.y).abs() < 1e-3,
            "cursor-anchored video pixel drifted across zoom to 100%: {before_uv:?} -> {after_uv:?}"
        );

        // Middle-mouse drag pans viewport cleanly without modifying active tool state.
        let pan_before = state.display.pan;
        let pan_start = state.last_canvas_rect.center();
        let pan_end = pan_start + Vec2::new(35.0, -20.0);
        let mut out_p1 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![
                    egui::Event::PointerMoved(pan_start),
                    egui::Event::PointerButton {
                        pos: pan_start,
                        button: egui::PointerButton::Middle,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
            },
        );
        out_p1.textures_delta.clear();
        let mut out_p2 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![
                    egui::Event::PointerMoved(pan_end),
                    egui::Event::PointerButton {
                        pos: pan_end,
                        button: egui::PointerButton::Middle,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
            },
        );
        out_p2.textures_delta.clear();
        assert!((state.display.pan.x - (pan_before.x + 35.0)).abs() < 1.0);
        assert!((state.display.pan.y - (pan_before.y - 20.0)).abs() < 1.0);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn perspective_vector_bezier_and_move_stamp_regressions() {
        use egui_kittest::kittest::Queryable as _;
        let mut state = VideoPanelState::new(1280, 720);
        state.active_tool = ActiveVisualTool::VectorClip;
        state.vclip_path = VectorClipPath::parse(
            "m 100 100 b 130 100 220 100 250 100 b 280 100 350 100 400 100",
            false,
        );
        let vr = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 720.0));
        // Smooth Bezier mirroring via drag_vector_clip_vertex_step_with_mods
        state.dragging_vertex = Some(4); // Ctrl1 after End at index 3 (250, 100)
        assert!(drag_vector_clip_vertex_step_with_mods(
            &mut state,
            vr,
            Pos2::new(250.0, 140.0),
            true
        ));
        // Opposite handle index 2 (was (220, 100), arm len 30) mirrors to (250, 70)
        let opp = state.vclip_path.vertices[2].pos;
        assert!((opp.x - 250.0).abs() < 1e-4);
        assert!((opp.y - 70.0).abs() < 1e-4);

        // Alt breaks tangent (mirror_tangent = false)
        assert!(drag_vector_clip_vertex_step_with_mods(
            &mut state,
            vr,
            Pos2::new(290.0, 100.0),
            false
        ));
        assert!((state.vclip_path.vertices[2].pos.y - 70.0).abs() < 1e-4);

        // Delete removes selected anchor vertex via hotkey in VectorClip mode
        state.vclip_selected_vertex = Some(3);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let prev_len = state.vclip_path.vertices.len();
        let sup = DummySupplier::new();
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let mut pb = PlaybackController::new(tc, 240, vec![0], PlaybackConfig::default());
        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(720.0, 420.0));
        let mut out_del = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![egui::Event::Key {
                    key: egui::Key::Delete,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
            },
        );
        out_del.textures_delta.clear();
        assert!(state.vclip_path.vertices.len() < prev_len);

        // Drag sub-toolbar stamp t1/t2 updates staged_move_tag cleanly
        let mut move_state = VideoPanelState::new(1280, 720);
        move_state.active_tool = ActiveVisualTool::Drag;
        move_state.overlay.has_move = true;
        move_state.active_line_start_ms = 1_000;
        move_state.active_line_end_ms = 3_000;
        pb.scrub_to_frame(48); // ~2002 ms -> rel ~1002 ms
        let state_cell = std::rc::Rc::new(std::cell::RefCell::new(move_state));
        let state_ui = state_cell.clone();
        let pb_cell = std::rc::Rc::new(std::cell::RefCell::new(pb));
        let pb_ui = pb_cell.clone();
        let mut harness = Harness::builder()
            .with_size(Vec2::new(720.0, 420.0))
            .with_max_steps(16)
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut st = state_ui.borrow_mut();
                let mut p = pb_ui.borrow_mut();
                let _ = show_video_panel(ui, &mut st, &sup, &mut p, &ZeroClock, &pal, &cat);
            });
        harness.run();
        harness.get_by_label("t1").click();
        harness.run();
        assert!(state_cell.borrow().overlay.move_t1.is_some());
        assert!(
            state_cell
                .borrow()
                .overlay
                .pending_events
                .iter()
                .any(|ev| matches!(ev, VisualOverlayEvent::SetMoveTimes { t1: Some(_), .. })),
            "clicking t1 must emit VisualOverlayEvent::SetMoveTimes"
        );
        state_cell.borrow_mut().overlay.pending_events.clear();
        harness.get_by_label("×t").click();
        harness.run();
        assert!(state_cell.borrow().overlay.move_t1.is_none());
        assert!(
            state_cell
                .borrow()
                .overlay
                .pending_events
                .iter()
                .any(|ev| matches!(ev, VisualOverlayEvent::SetMoveTimes { t1: None, t2: None })),
            "clicking ×t must emit VisualOverlayEvent::SetMoveTimes(None, None)"
        );

        // Perspective overlay renders 3x3 homography grid + Z-rotation ring + rejects degenerate quad drag cleanly.
        {
            let mut st = state_cell.borrow_mut();
            st.active_tool = ActiveVisualTool::Perspective;
            st.perspective_ref_half = [180.0, 60.0];
            st.perspective_quad = [
                [460.0, 260.0],
                [820.0, 260.0],
                [860.0, 380.0],
                [420.0, 380.0],
            ];
        }
        harness.run();
        {
            let st = state_cell.borrow();
            let q: [V2; 4] = std::array::from_fn(|i| {
                V2::new(st.perspective_quad[i][0], st.perspective_quad[i][1])
            });
            assert!(visual_tools::solve_planar_homography(q, 180.0, 60.0).is_some());
        }

        // Interactive Ctrl aspect-locked corner drag inside Perspective tool.
        let p_sup = DummySupplier::new();
        let p_tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let mut p_pb = PlaybackController::new(p_tc, 240, vec![0], PlaybackConfig::default());
        let p_pal = theme::palette(ThemeSpec::Dark);
        let p_cat = Catalog::for_locale(Locale::En);
        let mut p_state = VideoPanelState::new(1280, 720);
        p_state.active_tool = ActiveVisualTool::Perspective;
        p_state.perspective_ref_half = [180.0, 60.0];
        p_state.perspective_quad = [
            [440.0, 300.0],
            [840.0, 300.0],
            [840.0, 420.0],
            [440.0, 420.0],
        ];
        let mut out_w = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(
                    ui,
                    &mut p_state,
                    &p_sup,
                    &mut p_pb,
                    &ZeroClock,
                    &p_pal,
                    &p_cat,
                );
            },
        );
        out_w.textures_delta.clear();
        let br_scr = p_state.overlay.script_to_screen_transformed(
            &p_state.display,
            p_state.last_video_rect,
            840.0,
            420.0,
        );
        let init_br = br_scr + Vec2::new(8.0, 8.0);
        let end_br = br_scr + Vec2::new(40.0, 40.0);
        let ctrl_mods = egui::Modifiers {
            ctrl: true,
            ..Default::default()
        };
        let mut o1 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![
                    egui::Event::ModifiersChanged(ctrl_mods),
                    egui::Event::PointerMoved(br_scr),
                    egui::Event::PointerButton {
                        pos: br_scr,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: ctrl_mods,
                    },
                ],
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(
                    ui,
                    &mut p_state,
                    &p_sup,
                    &mut p_pb,
                    &ZeroClock,
                    &p_pal,
                    &p_cat,
                );
            },
        );
        o1.textures_delta.clear();
        let mut o2 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![egui::Event::PointerMoved(init_br)],
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(
                    ui,
                    &mut p_state,
                    &p_sup,
                    &mut p_pb,
                    &ZeroClock,
                    &p_pal,
                    &p_cat,
                );
            },
        );
        o2.textures_delta.clear();
        let mut o3 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![egui::Event::PointerMoved(end_br)],
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(
                    ui,
                    &mut p_state,
                    &p_sup,
                    &mut p_pb,
                    &ZeroClock,
                    &p_pal,
                    &p_cat,
                );
            },
        );
        o3.textures_delta.clear();
        let mut o4 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![
                    egui::Event::PointerButton {
                        pos: end_br,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: ctrl_mods,
                    },
                    egui::Event::ModifiersChanged(egui::Modifiers::NONE),
                ],
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(
                    ui,
                    &mut p_state,
                    &p_sup,
                    &mut p_pb,
                    &ZeroClock,
                    &p_pal,
                    &p_cat,
                );
            },
        );
        o4.textures_delta.clear();
        assert!(
            p_state
                .overlay
                .pending_events
                .iter()
                .any(|ev| matches!(ev, VisualOverlayEvent::Perspective { .. }))
        );
        let w = p_state.perspective_quad[1][0] - p_state.perspective_quad[0][0];
        let h = p_state.perspective_quad[2][1] - p_state.perspective_quad[1][1];
        assert!(
            (w / h - (400.0 / 120.0)).abs() < 0.05,
            "Ctrl drag must keep quad aspect ratio: w={w}, h={h}"
        );
    }

    #[test]
    fn w12_bottom_row_equal_readouts_equal_combos_and_zero_dead_gap() {
        use egui_kittest::kittest::Queryable as _;

        for panel_w in [900.0_f32, 420.0_f32] {
            let mut state = VideoPanelState::new(1280, 720);
            let sup = DummySupplier::new();
            let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
            let mut pb = PlaybackController::new(tc, 240, vec![0], PlaybackConfig::default());
            let pal = theme::palette(ThemeSpec::Dark);
            let cat = Catalog::for_locale(Locale::En);
            let mut harness = Harness::builder()
                .with_size(Vec2::new(panel_w, 420.0))
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
                });
            harness.run_steps(2);

            let time_rect = harness
                .get_by_role_and_label(
                    egui::accesskit::Role::TextInput,
                    "Video position and frame number",
                )
                .rect();
            let offset_rect = harness
                .get_by_role_and_label(
                    egui::accesskit::Role::TextInput,
                    "Time of this frame relative to start and end of current subs",
                )
                .rect();
            let speed_rect = harness
                .get_by_role_and_label(egui::accesskit::Role::ComboBox, "Playback Speed")
                .rect();
            let zoom_rect = harness
                .get_by_role_and_label(egui::accesskit::Role::ComboBox, "Video zoom")
                .rect();

            assert!(
                (speed_rect.width() - zoom_rect.width()).abs() <= 0.5,
                "panel_w={panel_w}: speed width ({}) != zoom width ({})",
                speed_rect.width(),
                zoom_rect.width()
            );
            assert!(
                (time_rect.width() - offset_rect.width()).abs() <= 1.0,
                "panel_w={panel_w}: time width ({}) != offset width ({})",
                time_rect.width(),
                offset_rect.width()
            );
            assert!(
                speed_rect.left() - offset_rect.right() <= 6.0,
                "panel_w={panel_w}: dead gap too large ({})",
                speed_rect.left() - offset_rect.right()
            );
        }
    }

    #[test]
    fn tracker_quad_overlay_paints_and_corner_drag_emits_action() {
        let mut state = VideoPanelState::new(1280, 720);
        state.tracker_overlay = Some(TrackerQuadOverlay {
            quad: [
                [320.0, 180.0],
                [640.0, 180.0],
                [640.0, 360.0],
                [320.0, 360.0],
            ],
            confidence_tier: Some(0),
        });
        let sup = DummySupplier::new();
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let mut pb = PlaybackController::new(tc, 240, vec![0], PlaybackConfig::default());
        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(960.0, 560.0));

        // Frame 1: lay out video panel and discover exact `last_video_rect`.
        let mut out1 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
            },
        );
        out1.textures_delta.clear();
        let vr = state.last_video_rect;
        let corner0_scr = VideoPanelState::video_to_screen(vr, 1280.0, 720.0, 320.0, 180.0);
        let drag_to = Pos2::new(corner0_scr.x + 24.0, corner0_scr.y + 18.0);

        // Press on corner [0] -> Drag -> Verify SignTrackerQuadEdited emitted & quad updated.
        let mut out2 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![
                    egui::Event::PointerMoved(corner0_scr),
                    egui::Event::PointerButton {
                        pos: corner0_scr,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
            },
        );
        out2.textures_delta.clear();

        let mut last_action = None;
        let mut out3 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![egui::Event::PointerMoved(drag_to)],
                ..Default::default()
            },
            |ui| {
                last_action =
                    show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
            },
        );
        out3.textures_delta.clear();

        let mut out4 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![egui::Event::PointerButton {
                    pos: drag_to,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
            },
        );
        out4.textures_delta.clear();

        assert_eq!(last_action, Some(VideoPanelAction::SignTrackerQuadEdited));
        let ov = state.tracker_overlay.expect("overlay remains active");
        assert_eq!(
            ov.confidence_tier, None,
            "manual drag switches confidence tier to None (cyan edit)"
        );
        assert!(
            ov.quad[0][0] > 340.0 && ov.quad[0][1] > 195.0,
            "dragged corner should move rightward/downward in video coords: {:?}",
            ov.quad[0]
        );
    }

    struct NativeUvSupplier {
        total: u32,
        patch_calls: std::cell::Cell<usize>,
        uv_calls: std::cell::Cell<usize>,
    }

    impl VideoFrameSupplier for NativeUvSupplier {
        fn total_frames(&self) -> u32 {
            self.total
        }
        fn is_keyframe(&self, _frame: u32) -> bool {
            true
        }
        fn frame_revision(&self, _frame: u32) -> u64 {
            1
        }
        fn frame_texture(&self, _frame: u32) -> Option<egui::TextureId> {
            Some(egui::TextureId::Managed(1))
        }
        fn frame_rgba(&self, _frame: u32) -> Option<RgbaFrameRef<'_>> {
            None
        }
        fn sample_uv_rgba(&self, _u: f32, _v: f32) -> Option<[u8; 4]> {
            self.uv_calls.set(self.uv_calls.get() + 1);
            Some([0x12, 0x34, 0x56, 0xFF])
        }
        fn sample_uv_patch_9x9(&self, _u: f32, _v: f32) -> Option<[[u8; 4]; 81]> {
            self.patch_calls.set(self.patch_calls.get() + 1);
            Some([[0xAB, 0xCD, 0xEF, 0xFF]; 81])
        }
    }

    #[test]
    fn w14_6b_ui_93_sample_screen_uv_and_loupe_use_native_uv_hooks() {
        let sup = NativeUvSupplier {
            total: 10,
            patch_calls: std::cell::Cell::new(0),
            uv_calls: std::cell::Cell::new(0),
        };
        let mut state = VideoPanelState::new(640, 360);
        let sampled = sample_screen_uv_rgba(&sup, 0, None, &state.display, 0.5, 0.5);
        assert_eq!(sampled, Some(([0x12, 0x34, 0x56, 0xFF], 640, 360)));
        assert_eq!(sup.uv_calls.get(), 1);

        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let pal = theme::palette(ThemeSpec::Dark);
        let canvas = Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 360.0));
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(canvas),
                ..Default::default()
            },
            |ui| {
                let painter = ui.painter_at(canvas);
                paint_eyedropper_loupe(
                    &painter,
                    canvas,
                    canvas,
                    Pos2::new(320.0, 180.0),
                    &sup,
                    0,
                    &mut state,
                    &pal,
                    1.0,
                );
            },
        );
        out.textures_delta.clear();
        assert_eq!(
            sup.patch_calls.get(),
            1,
            "8x loupe must batch 9x9 read through sample_uv_patch_9x9 once"
        );
        assert_eq!(
            sup.uv_calls.get(),
            1,
            "loupe must reuse patch center with 0 sample_uv_rgba calls when patch_9x9 succeeds"
        );
    }

    struct PatternPatchSupplier {
        patch: [[u8; 4]; 81],
        patch_calls: std::cell::Cell<usize>,
        uv_calls: std::cell::Cell<usize>,
        return_patch: bool,
    }

    impl VideoFrameSupplier for PatternPatchSupplier {
        fn total_frames(&self) -> u32 {
            10
        }
        fn is_keyframe(&self, _frame: u32) -> bool {
            true
        }
        fn frame_revision(&self, _frame: u32) -> u64 {
            1
        }
        fn frame_texture(&self, _frame: u32) -> Option<egui::TextureId> {
            Some(egui::TextureId::Managed(1))
        }
        fn frame_rgba(&self, _frame: u32) -> Option<RgbaFrameRef<'_>> {
            None
        }
        fn sample_uv_rgba(&self, _u: f32, _v: f32) -> Option<[u8; 4]> {
            self.uv_calls.set(self.uv_calls.get() + 1);
            Some([0x55, 0x66, 0x77, 0xFF])
        }
        fn sample_uv_patch_9x9(&self, _u: f32, _v: f32) -> Option<[[u8; 4]; 81]> {
            self.patch_calls.set(self.patch_calls.get() + 1);
            self.return_patch.then_some(self.patch)
        }
    }

    fn collect_loupe_rects(shape: &egui::epaint::Shape, out: &mut Vec<egui::epaint::RectShape>) {
        match shape {
            egui::epaint::Shape::Rect(r) => out.push(r.clone()),
            egui::epaint::Shape::Vec(v) => {
                for s in v {
                    collect_loupe_rects(s, out);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn b08_loupe_rotated_flipped_calls_patch_once_and_maps_exact_pixels() {
        let mut patch = [[0u8; 4]; 81];
        for py in 0..9u8 {
            for px in 0..9u8 {
                let idx = usize::from(py) * 9 + usize::from(px);
                patch[idx] = [px * 25 + 10, py * 25 + 10, px + py * 10, 255];
            }
        }

        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let pal = theme::palette(ThemeSpec::Dark);
        let canvas = Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 360.0));

        // Test rotated + flipped cases: patch_calls == 1, uv_calls == 0, exact remapped cells.
        for (rot, fh, fv) in [
            (Rotation::Deg90, true, false),
            (Rotation::Deg180, true, true),
            (Rotation::Deg270, false, true),
            (Rotation::Deg0, true, false),
        ] {
            let sup = PatternPatchSupplier {
                patch,
                patch_calls: std::cell::Cell::new(0),
                uv_calls: std::cell::Cell::new(0),
                return_patch: true,
            };
            let mut state = VideoPanelState::new(640, 360);
            state.display.rotation = rot;
            state.display.flip_h = fh;
            state.display.flip_v = fv;
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(canvas),
                    ..Default::default()
                },
                |ui| {
                    let painter = ui.painter_at(canvas);
                    paint_eyedropper_loupe(
                        &painter,
                        canvas,
                        canvas,
                        Pos2::new(320.0, 180.0),
                        &sup,
                        0,
                        &mut state,
                        &pal,
                        1.0,
                    );
                },
            );
            out.textures_delta.clear();
            assert_eq!(sup.patch_calls.get(), 1, "{rot:?} fh={fh} fv={fv}");
            assert_eq!(sup.uv_calls.get(), 0, "{rot:?} fh={fh} fv={fv}");

            let mut rects = Vec::new();
            for cs in &out.shapes {
                collect_loupe_rects(&cs.shape, &mut rects);
            }
            // The 81 8x8 cell rects precede the swatch (10x10); verify an asymmetric screen offset
            // (gx=6, gy=3 -> dx=+2, dy=-1).
            let cell_rects: Vec<_> = rects
                .into_iter()
                .filter(|r| {
                    r.fill != Color32::TRANSPARENT
                        && (r.rect.width() - 8.0).abs() < 0.01
                        && (r.rect.height() - 8.0).abs() < 0.01
                })
                .collect();
            assert_eq!(cell_rects.len(), 81);
            let expected_idx = screen_delta_to_patch_index(&state.display, 2, -1);
            let exp_px = patch[expected_idx];
            let expected_col =
                Color32::from_rgba_unmultiplied(exp_px[0], exp_px[1], exp_px[2], 255);
            assert_eq!(
                cell_rects[3 * 9 + 6].fill,
                expected_col,
                "cell (6,3) mismatch for {rot:?} fh={fh} fv={fv}"
            );
            let center_px = patch[4 * 9 + 4];
            assert_eq!(
                cell_rects[4 * 9 + 4].fill,
                Color32::from_rgba_unmultiplied(center_px[0], center_px[1], center_px[2], 255)
            );
        }
    }

    #[test]
    fn b08_loupe_none_patch_falls_back_to_single_sample_uv_rgba() {
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let pal = theme::palette(ThemeSpec::Dark);
        let canvas = Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 360.0));
        let sup_none = PatternPatchSupplier {
            patch: [[0u8; 4]; 81],
            patch_calls: std::cell::Cell::new(0),
            uv_calls: std::cell::Cell::new(0),
            return_patch: false,
        };
        let mut st_none = VideoPanelState::new(640, 360);
        st_none.display.rotation = Rotation::Deg90;
        st_none.display.flip_h = true;
        let mut out_none = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(canvas),
                ..Default::default()
            },
            |ui| {
                let painter = ui.painter_at(canvas);
                paint_eyedropper_loupe(
                    &painter,
                    canvas,
                    canvas,
                    Pos2::new(320.0, 180.0),
                    &sup_none,
                    0,
                    &mut st_none,
                    &pal,
                    1.0,
                );
            },
        );
        out_none.textures_delta.clear();
        assert_eq!(sup_none.patch_calls.get(), 1);
        assert!(sup_none.uv_calls.get() <= 1);
    }

    #[test]
    fn w14_6b_ui_94_wheel_step_and_seek_drag_emit_dedicated_actions_and_pause() {
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let mut state = VideoPanelState::new(320, 180);
        let sup = BadRgbaSupplier {
            width: 320,
            height: 180,
            rgba: vec![0u8; 320 * 180 * 4],
            total: 100,
        };
        let tc = Timecodes::from_cfr(24, 1).expect("cfr tc");
        let mut pb = PlaybackController::new(tc, 100, vec![0], PlaybackConfig::default());
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 420.0));

        // Initial layout frame to record canvas + seekbar geometry.
        let mut out0 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
                });
            },
        );
        out0.textures_delta.clear();

        pb.play(&ZeroClock);
        assert!(pb.is_playing());

        // Mouse wheel scroll over canvas must pause playback and emit WheelStep.
        let mut wheel_in = egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };
        wheel_in
            .events
            .push(egui::Event::PointerMoved(state.last_canvas_rect.center()));
        wheel_in.events.push(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: Vec2::new(0.0, -1.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
            modifiers: egui::Modifiers::NONE,
        });
        let mut wheel_act = None;
        let mut out_w = ctx.run_ui(wheel_in, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                wheel_act = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
            });
        });
        out_w.textures_delta.clear();
        assert_eq!(wheel_act, Some(VideoPanelAction::WheelStep(1)));
        assert!(!pb.is_playing(), "wheel scroll must pause active playback");

        // Seekbar drag lifecycle: SeekDragStart -> SeekDrag -> SeekDragEnd.
        pb.play(&ZeroClock);
        assert!(pb.is_playing());
        let drag_start_pos = Pos2::new(
            state.last_canvas_rect.left() + 80.0,
            state.last_canvas_rect.bottom() + 10.0,
        );
        let drag_mid_pos = Pos2::new(drag_start_pos.x + 60.0, drag_start_pos.y);
        let drag_end_pos = Pos2::new(drag_start_pos.x + 120.0, drag_start_pos.y);

        let mut actions = Vec::new();
        for (pos, pressed_opt) in [
            (drag_start_pos, Some(true)),
            (drag_mid_pos, None),
            (drag_end_pos, Some(false)),
        ] {
            let mut input = egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            };
            input.events.push(egui::Event::PointerMoved(pos));
            if let Some(pressed) = pressed_opt {
                input.events.push(egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                });
            }
            let mut out = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    if let Some(a) =
                        show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat)
                    {
                        actions.push(a);
                    }
                });
            });
            out.textures_delta.clear();
        }
        assert!(
            matches!(actions.first(), Some(VideoPanelAction::SeekDragStart)),
            "expected SeekDragStart first, got {actions:?}"
        );
        assert!(
            matches!(actions.last(), Some(VideoPanelAction::SeekDragEnd(_))),
            "expected SeekDragEnd last, got {actions:?}"
        );
        assert!(!pb.is_playing(), "seekbar drag must pause active playback");
    }

    #[test]
    fn w15_video_left_toolbar_width_and_row2_centering() {
        use egui_kittest::kittest::Queryable as _;

        let state = VideoPanelState::new(1280, 720);
        assert!((state.left_toolbar_width - 20.85).abs() < 1e-3);
        assert_eq!(state.indexing_progress, None);

        let sup = DummySupplier::new();
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr tc");
        let pb = PlaybackController::new(tc, 240, vec![0, 48], PlaybackConfig::default());
        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let state_rc = std::rc::Rc::new(std::cell::RefCell::new(state));
        let pb_rc = std::rc::Rc::new(std::cell::RefCell::new(pb));
        let state_ui = std::rc::Rc::clone(&state_rc);
        let pb_ui = std::rc::Rc::clone(&pb_rc);
        let pal_ui = pal.clone();
        let cat_ui = cat.clone();
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let mut inited = false;

        let mut harness = Harness::builder()
            .with_size(Vec2::new(720.0, 420.0))
            .with_max_steps(16)
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                let mut st = state_ui.borrow_mut();
                let mut pbc = pb_ui.borrow_mut();
                let _ = show_video_panel(ui, &mut st, &sup, &mut pbc, &ZeroClock, &pal_ui, &cat_ui);
            });
        harness.run_steps(2);

        // #4: left toolbar fits inside left_toolbar_width (20.85) cleanly.
        let std_btn = harness
            .get_by_role_and_label(
                egui::accesskit::Role::Button,
                cat.get("tb-vis-standard").unwrap_or("Standard mode"),
            )
            .rect();
        assert!(
            std_btn.width() <= 20.85 && (std_btn.width() - 18.85).abs() < 0.5,
            "left toolbar button width {} must fit 20.85 strip",
            std_btn.width()
        );
        let play_r = harness
            .get_by_role_and_label(egui::accesskit::Role::Button, "Play video")
            .rect();
        let tf_r = harness
            .get_by_role_and_label(
                egui::accesskit::Role::TextInput,
                "Video position and frame number",
            )
            .rect();
        // #7: Row 2 controls vertically centered together.
        assert!(
            (play_r.center().y - tf_r.center().y).abs() <= 2.5,
            "Row 2 controls not vertically aligned: play={}, tf={}",
            play_r.center().y,
            tf_r.center().y
        );
    }

    #[test]
    fn w15_video_seekbar_indexing_sweep() {
        fn flatten_shapes(shape: &egui::epaint::Shape, out: &mut Vec<egui::epaint::Shape>) {
            if let egui::epaint::Shape::Vec(v) = shape {
                for s in v {
                    flatten_shapes(s, out);
                }
            } else {
                out.push(shape.clone());
            }
        }

        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(720.0, 420.0));
        let mut state = VideoPanelState::new(1280, 720);
        let sup = DummySupplier::new();
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr tc");
        let mut pb = PlaybackController::new(tc, 240, vec![0, 48], PlaybackConfig::default());

        let collect = |st: &mut VideoPanelState, pb_c: &mut PlaybackController| {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        let _ = show_video_panel(ui, st, &sup, pb_c, &ZeroClock, &pal, &cat);
                    });
                },
            );
            out.textures_delta.clear();
            let mut shapes = Vec::new();
            for cs in &out.shapes {
                flatten_shapes(&cs.shape, &mut shapes);
            }
            shapes
        };

        let shapes_none = collect(&mut state, &mut pb);
        let is_cyan_mesh = |s: &egui::epaint::Shape| {
            matches!(
                s,
                egui::epaint::Shape::Mesh(m)
                    if m.vertices.len() >= 10
                        && m.vertices.iter().any(|v| v.color.b() > 200 && v.color.g() >= 96)
            )
        };
        assert!(
            !shapes_none.iter().any(is_cyan_mesh),
            "indexing_progress=None must not paint seekbar indexing shimmer mesh"
        );

        state.indexing_progress = Some(0.6);
        let shapes_some = collect(&mut state, &mut pb);
        assert!(
            shapes_some.iter().any(is_cyan_mesh),
            "indexing_progress=Some(0.6) must paint vivid cyan/azure shimmer egui::Mesh"
        );
        assert!(
            ctx.has_requested_repaint(),
            "indexing_progress=Some(_) must request repaint for shimmer wave"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn b16_b18_escape_and_lost_pointer_up_reset_drag_and_seekbar_cleanly() {
        let mut state = VideoPanelState::new(1280, 720);
        state.active_tool = ActiveVisualTool::Drag;
        let sup = DummySupplier::new();
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let mut pb = PlaybackController::new(tc, 240, vec![0], PlaybackConfig::default());
        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(720.0, 420.0));

        // Frame 1: discover rects.
        let mut out0 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
            },
        );
        out0.textures_delta.clear();
        let start_pos = state.last_video_rect.center();
        let drag_pos = Pos2::new(start_pos.x + 25.0, start_pos.y + 15.0);

        // 1. Escape during active Drag resets is_dragging() and emits DragEnd.
        let mut out_down = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![
                    egui::Event::PointerMoved(start_pos),
                    egui::Event::PointerButton {
                        pos: start_pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
            },
        );
        out_down.textures_delta.clear();
        let mut out_mv = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![egui::Event::PointerMoved(drag_pos)],
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
            },
        );
        out_mv.textures_delta.clear();
        assert!(state.overlay.is_dragging());
        state.overlay.pending_events.clear();

        let mut out_esc = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![egui::Event::Key {
                    key: egui::Key::Escape,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
            },
        );
        out_esc.textures_delta.clear();
        assert!(!state.overlay.is_dragging());
        assert_eq!(state.overlay.pending_events.len(), 0);
        assert_eq!(
            state.overlay.take_drag_cancel(),
            Some(ActiveVisualTool::Drag)
        );
        assert!(
            (state.drag_pos[0] - 960.0).abs() < 1e-6 && (state.drag_pos[1] - 540.0).abs() < 1e-6,
            "Escape mid-drag must roll back drag_pos to baseline, got {:?}",
            state.drag_pos
        );

        let mut out_up = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![egui::Event::PointerButton {
                    pos: drag_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
            },
        );
        out_up.textures_delta.clear();

        // 2. Lost pointer-up across visual tools (e.g., RotateZ while !primary_down && !dragged())
        // resets is_dragging() and emits DragEnd.
        state.active_tool = ActiveVisualTool::RotateZ;
        state.overlay.set_drag_active_for_test(true);
        state.overlay.pending_events.clear();
        let mut out_lost = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
            },
        );
        out_lost.textures_delta.clear();
        assert!(!state.overlay.is_dragging());
        assert_eq!(
            state.overlay.pending_events,
            vec![VisualOverlayEvent::DragEnd {
                tool: ActiveVisualTool::RotateZ
            }]
        );

        // 3. cancel_active_drag() aborts mid-drag without emitting DragEnd (for Ctrl+Z).
        state.overlay.set_drag_active_for_test(true);
        state.dragging_vertex = Some(0);
        state.overlay.pending_events.clear();
        state.overlay.cancel_active_drag();
        assert!(!state.overlay.is_dragging());
        assert_eq!(state.overlay.pending_events, []);
        state.cancel_active_drag();
        assert_eq!(state.dragging_vertex, None);

        // 4. Seekbar lost pointer capture emits SeekDragEnd and clears seek_drag_active.
        state.seek_drag_active = true;
        let mut seek_lost_act = None;
        let mut out_seek_lost = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                seek_lost_act =
                    show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
            },
        );
        out_seek_lost.textures_delta.clear();
        assert!(!state.seek_drag_active);
        assert!(matches!(
            seek_lost_act,
            Some(VideoPanelAction::SeekDragEnd(_))
        ));
    }

    #[test]
    fn b35_crosshair_hover_move_reuses_13_glyph_atlas_with_zero_shaping() {
        let mut state = VideoPanelState::new(1280, 720);
        state.active_tool = ActiveVisualTool::Cross;
        let sup = DummySupplier::new();
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let mut pb = PlaybackController::new(tc, 240, vec![0], PlaybackConfig::default());
        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(720.0, 420.0));

        // Warm first hover position inside `video_rect` (center of 720x420 panel).
        for _ in 0..2 {
            let mut out0 = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events: vec![egui::Event::PointerMoved(Pos2::new(360.0, 210.0))],
                    ..Default::default()
                },
                |ui| {
                    let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
                },
            );
            out0.textures_delta.clear();
        }
        let atlas_0 = std::sync::Arc::clone(
            state
                .crosshair_glyph_atlas
                .as_ref()
                .expect("glyph atlas built"),
        );

        // Move across multiple distinct cursor positions -> same atlas Arc reused & Shape::mesh emitted.
        for dx in 1..=8 {
            let pos = Pos2::new(360.0 + dx as f32 * 3.0, 210.0 + dx as f32 * 2.0);
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events: vec![egui::Event::PointerMoved(pos)],
                    ..Default::default()
                },
                |ui| {
                    let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
                },
            );
            out.textures_delta.clear();
            let atlas_cur = state
                .crosshair_glyph_atlas
                .as_ref()
                .expect("glyph atlas persists");
            assert!(std::sync::Arc::ptr_eq(&atlas_0, atlas_cur));
            // Verify Shape::Text is NOT emitted for the coordinate label (Shape::Mesh is used).
            let text_galleys = ui_theme::galley_check::text_galleys(&out.shapes);
            assert!(
                !text_galleys
                    .iter()
                    .any(|g| g.job.text == state.crosshair_buf),
                "crosshair readout must not emit Shape::Text / HarfRust galley"
            );
        }
    }

    #[test]
    fn w17_fixed_zoom_logical_dips_match_across_dpi_and_clamp_pan() {
        let mut state = VideoPanelState::new(1920, 1080);
        state.zoom_mode = ZoomMode::Fixed;
        state.zoom_tenths = 1000;
        let sup = DummySupplier::new();
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let mut pb = PlaybackController::new(tc, 240, vec![0], PlaybackConfig::default());
        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        ctx.set_pixels_per_point(2.0);
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0));

        // W17-01: 100% on ppp=2.0 renders at 1920x1080 logical DIPs (1:1 Aegisub parity), NOT / ppp.
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
            },
        );
        out.textures_delta.clear();
        assert!((state.last_video_rect.width() - 1920.0).abs() < 0.5);
        assert!((state.last_video_rect.height() - 1080.0).abs() < 0.5);
        let w_100 = state.last_video_rect.width();

        // Pan within 100% overflow bounds, then check 75% (1440x810) and 37.5% (720x405 -> clamps pan).
        state.display.pan = V2::new(400.0, -100.0);
        let mut out2 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
            },
        );
        out2.textures_delta.clear();
        assert!(state.display.pan.x > 100.0);

        state.zoom_tenths = 750;
        let mut out3 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
            },
        );
        out3.textures_delta.clear();
        assert!((state.last_video_rect.width() - 1440.0).abs() < 0.5);
        assert!((state.last_video_rect.height() - 810.0).abs() < 0.5);
        assert!(state.last_video_rect.width() < w_100);

        state.zoom_tenths = 375;
        let mut out4 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
            },
        );
        out4.textures_delta.clear();
        assert!((state.last_video_rect.width() - 720.0).abs() < 0.5);
        assert!((state.last_video_rect.height() - 405.0).abs() < 0.5);
        assert!((state.display.pan.x).abs() < 1e-4 && (state.display.pan.y).abs() < 1e-4);
    }

    #[test]
    fn w16_left_toolbar_uses_24pt_vertical_pitch() {
        use egui_kittest::kittest::Queryable as _;

        let state = VideoPanelState::new(1280, 720);
        let sup = DummySupplier::new();
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let pb = PlaybackController::new(tc, 240, vec![0], PlaybackConfig::default());
        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let state_rc = std::rc::Rc::new(std::cell::RefCell::new(state));
        let pb_rc = std::rc::Rc::new(std::cell::RefCell::new(pb));
        let state_ui = std::rc::Rc::clone(&state_rc);
        let pb_ui = std::rc::Rc::clone(&pb_rc);
        let pal_ui = pal.clone();
        let cat_ui = cat.clone();
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let mut inited = false;

        let mut harness = Harness::builder()
            .with_size(Vec2::new(720.0, 420.0))
            .with_max_steps(16)
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                let mut st = state_ui.borrow_mut();
                let mut pbc = pb_ui.borrow_mut();
                let _ = show_video_panel(ui, &mut st, &sup, &mut pbc, &ZeroClock, &pal_ui, &cat_ui);
            });
        harness.run_steps(2);

        let r0 = harness
            .get_by_role_and_label(
                egui::accesskit::Role::Button,
                cat.get("tb-vis-standard").unwrap_or("Standard mode"),
            )
            .rect();
        let r1 = harness
            .get_by_role_and_label(
                egui::accesskit::Role::Button,
                cat.get("tb-vis-drag").unwrap_or("Drag subtitles (\\pos)"),
            )
            .rect();
        let pitch = r1.center().y - r0.center().y;
        assert!(
            (pitch - 24.0).abs() <= 0.5,
            "expected 24.0 pt vertical pitch on left toolbar, got {pitch}"
        );
    }

    #[test]
    fn w16_visual_tools_hover_only_and_keyframes_slider_flags() {
        fn flatten_shapes(shape: &egui::epaint::Shape, out: &mut Vec<egui::epaint::Shape>) {
            if let egui::epaint::Shape::Vec(v) = shape {
                for s in v {
                    flatten_shapes(s, out);
                }
            } else {
                out.push(shape.clone());
            }
        }

        let mut state = VideoPanelState::new(1280, 720);
        assert!(state.visual_tools_on_hover_only);
        assert!(state.show_keyframes_slider);
        state.active_tool = ActiveVisualTool::Drag;
        let sup = DummySupplier::new();
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let mut pb = PlaybackController::new(tc, 240, vec![0, 48, 96], PlaybackConfig::default());
        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(720.0, 420.0));
        let handle_col = rgba(pal.overlay_handle);
        let kf_col = rgba(pal.audio_keyframe);

        let run_shapes =
            |st: &mut VideoPanelState, pb_c: &mut PlaybackController, hover: Option<Pos2>| {
                let events = hover.map_or_default(|p| vec![egui::Event::PointerMoved(p)]);
                let mut out = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(screen),
                        events,
                        ..Default::default()
                    },
                    |ui| {
                        egui::CentralPanel::default().show(ui, |ui| {
                            let _ = show_video_panel(ui, st, &sup, pb_c, &ZeroClock, &pal, &cat);
                        });
                    },
                );
                out.textures_delta.clear();
                let mut shapes = Vec::new();
                for cs in &out.shapes {
                    flatten_shapes(&cs.shape, &mut shapes);
                }
                shapes
            };

        // Not hovered + visual_tools_on_hover_only=true -> Drag handle is hidden, keyframe ticks shown.
        let s_idle = run_shapes(&mut state, &mut pb, None);
        assert!(
            !s_idle.iter().any(|s| matches!(s, egui::epaint::Shape::Circle(c) if c.fill == handle_col || c.stroke.color == handle_col)),
            "visual tool handles must be hidden when pointer is outside canvas/toolbar"
        );
        assert!(
            s_idle.iter().any(|s| matches!(s, egui::epaint::Shape::LineSegment { stroke, .. } if stroke.color == kf_col)),
            "show_keyframes_slider=true must paint seekbar keyframe ticks"
        );

        // Hover over canvas -> Drag handle appears.
        let center = state.last_canvas_rect.center();
        let s_hover = run_shapes(&mut state, &mut pb, Some(center));
        assert!(
            s_hover.iter().any(|s| matches!(s, egui::epaint::Shape::Circle(c) if c.fill == handle_col || c.stroke.color == handle_col)),
            "visual tool handles must paint when pointer hovers canvas"
        );

        // Disable hover-only and keyframes slider -> handles always paint, keyframe ticks suppressed.
        state.visual_tools_on_hover_only = false;
        state.show_keyframes_slider = false;
        let s_always = run_shapes(&mut state, &mut pb, Some(Pos2::new(715.0, 415.0)));
        assert!(
            s_always.iter().any(|s| matches!(s, egui::epaint::Shape::Circle(c) if c.fill == handle_col || c.stroke.color == handle_col)),
            "visual_tools_on_hover_only=false must always paint handles"
        );
        assert!(
            !s_always.iter().any(|s| matches!(s, egui::epaint::Shape::LineSegment { stroke, .. } if stroke.color == kf_col)),
            "show_keyframes_slider=false must suppress seekbar keyframe ticks"
        );
    }

    #[test]
    fn w16_video_toolbar_spring_divider_equal_height_and_raised_offset_card() {
        use egui_kittest::kittest::Queryable as _;
        use std::cell::RefCell;
        use std::rc::Rc;

        for (spec, locale) in [
            (ThemeSpec::Light, Locale::En),
            (ThemeSpec::Dark, Locale::Vi),
        ] {
            let state = Rc::new(RefCell::new(VideoPanelState::new(1280, 720)));
            let sup = DummySupplier::new();
            let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
            let pb = Rc::new(RefCell::new(PlaybackController::new(
                tc,
                240,
                vec![0, 24],
                PlaybackConfig::default(),
            )));
            let pal = theme::palette(spec);
            let cat = Catalog::for_locale(locale);
            let cat_ui = cat.clone();
            let st_ui = Rc::clone(&state);
            let pb_ui = Rc::clone(&pb);
            let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
            let mut inited_fonts = false;
            let mut harness = Harness::builder()
                .with_size(Vec2::new(760.0, 440.0))
                .with_max_steps(16)
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    if !inited_fonts {
                        ui.ctx().set_fonts(fonts.clone());
                        inited_fonts = true;
                    }
                    let mut st = st_ui.borrow_mut();
                    let mut pbc = pb_ui.borrow_mut();
                    let _ =
                        show_video_panel(ui, &mut st, &sup, &mut pbc, &ZeroClock, &pal, &cat_ui);
                });
            harness.run_steps(2);

            let pos_lbl = cat
                .get("vid-pos-frame-tip")
                .unwrap_or("Video position and frame number");
            let off_lbl = cat
                .get("vid-offset-subs-tip")
                .unwrap_or("Time of this frame relative to start and end of current subs");
            let zoom_lbl = cat.get("vid-zoom-tip").unwrap_or("Video zoom");
            let speed_lbl = cat.get("menu-playback-speed").unwrap_or("Playback Speed");

            let r_time = harness
                .get_by_role_and_label(egui::accesskit::Role::TextInput, pos_lbl)
                .rect();
            let r_off = harness
                .get_by_role_and_label(egui::accesskit::Role::TextInput, off_lbl)
                .rect();
            let r_speed = harness
                .get_by_role_and_label(egui::accesskit::Role::ComboBox, speed_lbl)
                .rect();
            let r_zoom = harness
                .get_by_role_and_label(egui::accesskit::Role::ComboBox, zoom_lbl)
                .rect();

            for (name, r) in [("offset", r_off), ("speed", r_speed), ("zoom", r_zoom)] {
                assert!(
                    (r_time.height() - r.height()).abs() <= 0.5,
                    "{spec:?}/{locale:?}: time height ({}) vs {name} height ({}) > 0.5 px",
                    r_time.height(),
                    r.height()
                );
                assert!(
                    (r_time.center().y - r.center().y).abs() <= 0.6,
                    "{spec:?}/{locale:?}: time center_y ({}) vs {name} center_y ({})",
                    r_time.center().y,
                    r.center().y
                );
            }

            // Divider sits between Group A (Perspective = #8) and Group B (Eyedropper = #9).
            let persp_tip = cat
                .get("tb-vis-perspective")
                .unwrap_or("Perspective Quad (\\frx/\\fry/\\frz/\\fax/\\fscx/\\fscy/\\org)");
            let eye_tip = cat
                .get("tb-vis-eyedropper")
                .unwrap_or("Color Eyedropper (I)");
            let r_persp = harness
                .get_by_role_and_label(egui::accesskit::Role::Button, persp_tip)
                .rect();
            let r_eye = harness
                .get_by_role_and_label(egui::accesskit::Role::Button, eye_tip)
                .rect();
            assert!(
                r_eye.top() - r_persp.bottom() >= 7.0,
                "expected 1 px divider gap between Perspective and Eyedropper, got {}",
                r_eye.top() - r_persp.bottom()
            );

            // Settle check: idle frame after initial pass requests 0 repaints.
            harness.run();
            assert!(
                !harness.ctx.has_requested_repaint(),
                "settled VideoPanel must request 0 idle repaints"
            );
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn w16b_video_panel_fits_within_384x320_and_320x250_without_overflow() {
        use egui_kittest::kittest::Queryable as _;
        use std::cell::RefCell;
        use std::rc::Rc;

        for panel_size in [Vec2::new(384.0, 320.0), Vec2::new(320.0, 250.0)] {
            let mut init_st = VideoPanelState::new(1920, 1080);
            init_st.left_toolbar_width = 24.0;
            let state = Rc::new(RefCell::new(init_st));
            let sup = DummySupplier::new();
            let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
            let pb = Rc::new(RefCell::new(PlaybackController::new(
                tc,
                240,
                vec![0, 24],
                PlaybackConfig::default(),
            )));
            let pal = theme::palette(ThemeSpec::Dark);
            let cat = Catalog::for_locale(Locale::En);
            let st_ui = Rc::clone(&state);
            let pb_ui = Rc::clone(&pb);
            let cat_ui = cat.clone();
            let pal_ui = pal.clone();
            let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
            let mut inited = false;
            let panel_rect_rc = Rc::new(RefCell::new(Rect::NOTHING));
            let panel_rect_ui = Rc::clone(&panel_rect_rc);

            let mut harness = Harness::builder()
                .with_size(panel_size)
                .with_max_steps(8)
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    if !inited {
                        ui.ctx().set_fonts(fonts.clone());
                        inited = true;
                    }
                    let mut st = st_ui.borrow_mut();
                    let mut pbc = pb_ui.borrow_mut();
                    let avail = ui.available_rect_before_wrap();
                    *panel_rect_ui.borrow_mut() = avail;
                    let _ =
                        show_video_panel(ui, &mut st, &sup, &mut pbc, &ZeroClock, &pal_ui, &cat_ui);
                });
            harness.run_steps(2);

            let panel_rect = *panel_rect_rc.borrow();
            let mut checked_controls = 0usize;
            for (role, key, fallback) in [
                (
                    egui::accesskit::Role::Button,
                    "tb-vis-standard",
                    "Standard mode",
                ),
                (
                    egui::accesskit::Role::Button,
                    "tb-vis-drag",
                    "Drag subtitles (\\pos)",
                ),
                (
                    egui::accesskit::Role::Button,
                    "tb-vis-rotate-z",
                    "Rotate on Z axis (\\frz)",
                ),
                (
                    egui::accesskit::Role::Button,
                    "tb-vis-rotate-xy",
                    "Rotate on X/Y axes (\\frx/\\fry)",
                ),
                (
                    egui::accesskit::Role::Button,
                    "tb-vis-scale",
                    "Scale subtitles (\\fscx/\\fscy)",
                ),
                (
                    egui::accesskit::Role::Button,
                    "tb-vis-clip",
                    "Rectangular clip (\\clip)",
                ),
                (
                    egui::accesskit::Role::Button,
                    "tb-vis-vector-clip",
                    "Vector clip (\\clip)",
                ),
                (
                    egui::accesskit::Role::Button,
                    "tb-vis-perspective",
                    "Perspective Quad (\\frx/\\fry/\\frz/\\fax/\\fscx/\\fscy/\\org)",
                ),
                (
                    egui::accesskit::Role::Button,
                    "tb-vis-eyedropper",
                    "Color Eyedropper (I)",
                ),
                (
                    egui::accesskit::Role::Button,
                    "tb-vis-guides-none",
                    "Toggle Typesetting Guides (G)",
                ),
                (
                    egui::accesskit::Role::Button,
                    "tb-vis-help",
                    "Toggle Visual Typesetting Tool Help",
                ),
                (
                    egui::accesskit::Role::Slider,
                    "vid-seek-bar",
                    "Video seek bar",
                ),
                (egui::accesskit::Role::Button, "vid-play-tip", "Play video"),
                (
                    egui::accesskit::Role::TextInput,
                    "vid-pos-frame-tip",
                    "Video position and frame number",
                ),
                (
                    egui::accesskit::Role::TextInput,
                    "vid-offset-subs-tip",
                    "Time of this frame relative to start and end of current subs",
                ),
                (
                    egui::accesskit::Role::ComboBox,
                    "vid-zoom-tip",
                    "Video zoom",
                ),
            ] {
                let lbl = cat.get(key).unwrap_or(fallback);
                let rect = harness.get_by_role_and_label(role, lbl).rect();
                assert!(
                    rect.top() >= panel_rect.top() - 0.5
                        && rect.bottom() <= panel_rect.bottom() + 0.5,
                    "control {key:?} overflowed vertically in {panel_size:?}: rect={rect:?}, panel={panel_rect:?}"
                );
                checked_controls += 1;
            }
            assert_eq!(checked_controls, 16);
        }
    }

    #[test]
    fn w16b_crosshair_mesh_has_normalized_uvs_and_dedicated_atlas_texture() {
        let mut state = VideoPanelState::new(1280, 720);
        state.active_tool = ActiveVisualTool::Cross;
        let sup = DummySupplier::new();
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let mut pb = PlaybackController::new(tc, 240, vec![0], PlaybackConfig::default());
        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(720.0, 420.0));

        for _ in 0..2 {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events: vec![egui::Event::PointerMoved(Pos2::new(360.0, 210.0))],
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        let _ =
                            show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
                    });
                },
            );
            out.textures_delta.clear();
        }

        let mesh = &state
            .crosshair_mesh_cache
            .as_ref()
            .expect("crosshair mesh cache populated")
            .mesh;
        assert!(
            !mesh.vertices.is_empty(),
            "crosshair mesh must have vertices"
        );
        assert_ne!(
            mesh.texture_id,
            egui::TextureId::default(),
            "crosshair mesh must use dedicated glyph atlas texture, not default font atlas"
        );
        let mut min_u = f32::INFINITY;
        let mut max_u = f32::NEG_INFINITY;
        let mut min_v = f32::INFINITY;
        let mut max_v = f32::NEG_INFINITY;
        for v in &mesh.vertices {
            assert!(
                (0.0..=1.0).contains(&v.uv.x) && (0.0..=1.0).contains(&v.uv.y),
                "crosshair vertex UV must be normalized in 0.0..=1.0, got {:?}",
                v.uv
            );
            min_u = min_u.min(v.uv.x);
            max_u = max_u.max(v.uv.x);
            min_v = min_v.min(v.uv.y);
            max_v = max_v.max(v.uv.y);
        }
        assert!(
            max_u - min_u > 0.0 && max_v - min_v > 0.0,
            "crosshair UVs must cover non-zero glyph pixels: u=({min_u}..{max_u}), v=({min_v}..{max_v})"
        );
    }

    #[test]
    fn w16b_offset_galley_refreshes_across_theme_font_polarity_switch() {
        let mut state = VideoPanelState::new(1280, 720);
        state.active_line_start_ms = 1_000;
        state.active_line_end_ms = 3_500;
        let sup = DummySupplier::new();
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let mut pb = PlaybackController::new(tc, 240, vec![0], PlaybackConfig::default());
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        let cfg = ui_theme::FontConfig::default();
        ctx.set_fonts(ui_theme::build_font_definitions_for_polarity(&cfg, false));
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(720.0, 420.0));
        let light_pal = theme::palette(ThemeSpec::Light);

        // Render in Light mode first so `offset_galley` caches a Light-atlas galley.
        let mut out_light = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let _ = show_video_panel(
                        ui, &mut state, &sup, &mut pb, &ZeroClock, &light_pal, &cat,
                    );
                });
            },
        );
        out_light.textures_delta.clear();

        // Switch ThemeController to Dark inside pass 1 so `apply_style` applies the Dark
        // palette immediately while queuing `set_fonts(...)`, which wipes the Light font atlas on
        // pass 2 while `(from_start, to_end, text_col, ppp)` stay identical.
        let ctl = ui_theme::ThemeController::new(ThemeSpec::Dark, cfg.clone());
        let mut last_out = None;
        for pass in 0..2 {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    if pass == 0 {
                        ctl.apply_style(ui.ctx());
                        ui.ctx()
                            .set_fonts(ui_theme::build_font_definitions_for_polarity(&cfg, false));
                    }
                    egui::CentralPanel::default().show(ui, |ui| {
                        let _ = show_video_panel(
                            ui,
                            &mut state,
                            &sup,
                            &mut pb,
                            &ZeroClock,
                            ctl.palette(),
                            &cat,
                        );
                    });
                },
            );
            out.textures_delta.clear();
            last_out = Some(out);
        }
        let out_final = last_out.expect("pass 2 output");
        assert_eq!(
            ui_theme::galley_check::count_stale(&ctx, &out_final.shapes),
            0,
            "offset_galley must not become stale after theme font-atlas rebuild"
        );
        let galleys = ui_theme::galley_check::text_galleys(&out_final.shapes);
        assert!(
            galleys
                .iter()
                .any(|g| g.job.text.contains("ms; ") && g.job.text.ends_with("ms")),
            "expected painted `+...ms; ...ms` offset galley in output shapes, got {:?}",
            galleys
                .iter()
                .map(|g| g.job.text.as_str())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn h08_01_rotated_video_overlay_and_affine_no_double_rotation() {
        let mut state = VideoPanelState::new(1920, 1080);
        let portrait_vr = Rect::from_min_size(Pos2::new(40.0, 20.0), Vec2::new(270.0, 480.0));
        for rot in [Rotation::Deg90, Rotation::Deg270] {
            state.display.rotation = rot;
            state.display.flip_h = false;
            state.display.flip_v = false;
            state.overlay.play_res_x = 1080.0;
            state.overlay.play_res_y = 1920.0;
            state.vclip_path.scale = 1;
            // Upright bottom-center (540, 1700) on 1080x1920 must land at x=40+135=175,
            // y=20+(1700/1920)*480=445 without a second 90° rotation!
            let p = state.overlay.script_to_screen_transformed(
                &state.display,
                portrait_vr,
                540.0,
                1700.0,
            );
            assert!(
                (p.x - 175.0).abs() < 1e-3 && (p.y - 445.0).abs() < 1e-3,
                "{rot:?} double-rotated overlay: {p:?}"
            );
            let back = state
                .overlay
                .screen_to_script_transformed(&state.display, portrait_vr, p);
            assert!(
                (back.x - 540.0).abs() < 1e-3 && (back.y - 1700.0).abs() < 1e-3,
                "{rot:?} roundtrip: {back:?}"
            );
            let aff = overlay::ClipToScreenAffine::from_state(&state, portrait_vr);
            let mapped = aff.map(V2::new(540.0, 1700.0));
            assert!((mapped.x - p.x).abs() < 1e-3 && (mapped.y - p.y).abs() < 1e-3);
        }

        // Deg180 with flip_h + flip_v mirrors script axes cleanly inside landscape video_rect.
        state.display.rotation = Rotation::Deg180;
        state.display.flip_h = true;
        state.display.flip_v = false;
        state.overlay.play_res_x = 1920.0;
        state.overlay.play_res_y = 1080.0;
        let land_vr = Rect::from_min_size(Pos2::new(0.0, 0.0), Vec2::new(960.0, 540.0));
        let pf = state
            .overlay
            .script_to_screen_transformed(&state.display, land_vr, 480.0, 270.0);
        // u = 0.25 -> flip_h = 0.75 -> 720.0; v = 0.25 -> 135.0
        assert!((pf.x - 720.0).abs() < 1e-3 && (pf.y - 135.0).abs() < 1e-3);
    }

    #[test]
    fn h08_01_rotated_video_eyedropper_upright_pixel_and_coords() {
        // Eyedropper on 4x2 coded frame rotated Deg90 (displayed 2x4 upright):
        // coded (0, 0) = bright red rotates 90° CW to upright top-right corner.
        struct Rot4x2Supplier(std::sync::Arc<ColorImage>);
        impl VideoFrameSupplier for Rot4x2Supplier {
            fn total_frames(&self) -> u32 {
                10
            }
            fn is_keyframe(&self, frame: u32) -> bool {
                frame == 0
            }
            fn frame_rgba(&self, _frame: u32) -> Option<RgbaFrameRef<'_>> {
                None
            }
            fn frame_image(&self, _frame: u32) -> Option<&std::sync::Arc<ColorImage>> {
                Some(&self.0)
            }
            fn frame_revision(&self, _frame: u32) -> u64 {
                1
            }
        }
        let mut pixels = vec![Color32::from_rgb(10, 20, 30); 8];
        pixels[0] = Color32::from_rgb(255, 0, 0);
        let sup = Rot4x2Supplier(std::sync::Arc::new(ColorImage::new([4, 2], pixels)));
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let mut pb = PlaybackController::new(tc, 10, vec![0], PlaybackConfig::default());
        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(600.0, 600.0));
        let mut ed_state = VideoPanelState::new(4, 2);
        ed_state.display.rotation = Rotation::Deg90;
        ed_state.overlay.play_res_x = 200.0;
        ed_state.overlay.play_res_y = 400.0;
        ed_state.eyedropper_active = true;

        let mut out0 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(ui, &mut ed_state, &sup, &mut pb, &ZeroClock, &pal, &cat);
            },
        );
        out0.textures_delta.clear();
        let vr = ed_state.last_video_rect;
        let click_pos = Pos2::new(
            vr.left() + vr.width() * 0.75,
            vr.top() + vr.height() * 0.125,
        );
        let mut out1 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![
                    egui::Event::PointerMoved(click_pos),
                    egui::Event::PointerButton {
                        pos: click_pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                    egui::Event::PointerButton {
                        pos: click_pos,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(ui, &mut ed_state, &sup, &mut pb, &ZeroClock, &pal, &cat);
            },
        );
        out1.textures_delta.clear();
        let pick = ed_state
            .last_eyedropper_pick
            .as_ref()
            .expect("eyedropper pick");
        assert_eq!(pick.rgba, [255, 0, 0, 255]);
        assert!(
            pick.script_x >= 140 && pick.script_y <= 60,
            "upright script coords expected top-right (~150, 50), got ({}, {})",
            pick.script_x,
            pick.script_y
        );
    }

    #[test]
    fn h08_04_fit_outside_100_or_25_ctrl_wheel_keeps_anchor_stationary() {
        let sup = DummySupplier::new();
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));

        // 1) Small 640x360 fitted into large 1200x700 viewport -> Fit scale > 100%.
        // First Ctrl+Wheel down steps to 100% (1000) cleanly without skipping 100%.
        let mut small = VideoPanelState::new(640, 360);
        let mut pb1 = PlaybackController::new(tc.clone(), 120, vec![0], PlaybackConfig::default());
        let big_screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1200.0, 700.0));
        let mut o0 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(big_screen),
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(ui, &mut small, &sup, &mut pb1, &ZeroClock, &pal, &cat);
            },
        );
        o0.textures_delta.clear();
        let fit_anchor = small.last_canvas_rect.left_top() + Vec2::new(280.0, 140.0);
        let mut o1 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(big_screen),
                events: vec![
                    egui::Event::PointerMoved(fit_anchor),
                    egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Line,
                        delta: Vec2::new(0.0, -1.0),
                        phase: egui::TouchPhase::Move,
                        source: egui::MouseWheelSource::Unknown,
                        modifiers: egui::Modifiers::CTRL,
                    },
                ],
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(ui, &mut small, &sup, &mut pb1, &ZeroClock, &pal, &cat);
            },
        );
        o1.textures_delta.clear();
        assert_eq!(small.zoom_mode, ZoomMode::Fixed);
        assert_eq!(small.zoom_tenths, 1000);

        // 2) Large 3840x2160 fitted into compact 640x480 viewport -> Fit < 25%.
        // Ctrl+Wheel UP at off-center cursor scales up to 25% (960x540 > canvas) keeping the
        // video UV under the cursor stationary instead of clamping old_scale to 0.25!
        let mut huge = VideoPanelState::new(3840, 2160);
        let mut pb2 = PlaybackController::new(tc, 120, vec![0], PlaybackConfig::default());
        let small_screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(720.0, 520.0));
        let mut h0 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(small_screen),
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(ui, &mut huge, &sup, &mut pb2, &ZeroClock, &pal, &cat);
            },
        );
        h0.textures_delta.clear();
        let vr_before = huge.last_video_rect;
        let anchor = Pos2::new(
            vr_before.left() + vr_before.width() * 0.22,
            vr_before.top() + vr_before.height() * 0.31,
        );
        let u_before = (anchor.x - vr_before.left()) / vr_before.width();
        let uv_y_before = (anchor.y - vr_before.top()) / vr_before.height();

        let mut h1 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(small_screen),
                events: vec![
                    egui::Event::PointerMoved(anchor),
                    egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Line,
                        delta: Vec2::new(0.0, 1.0),
                        phase: egui::TouchPhase::Move,
                        source: egui::MouseWheelSource::Unknown,
                        modifiers: egui::Modifiers::CTRL,
                    },
                ],
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(ui, &mut huge, &sup, &mut pb2, &ZeroClock, &pal, &cat);
            },
        );
        h1.textures_delta.clear();
        assert_eq!(huge.zoom_tenths, 250);
        let vr_after = huge.last_video_rect;
        let u_after = (anchor.x - vr_after.left()) / vr_after.width();
        let uv_y_after = (anchor.y - vr_after.top()) / vr_after.height();
        assert!(
            (u_after - u_before).abs() < 0.01 && (uv_y_after - uv_y_before).abs() < 0.01,
            "cursor-anchored zoom jumped UV from ({u_before:.4},{uv_y_before:.4}) to ({u_after:.4},{uv_y_after:.4})"
        );
    }

    #[test]
    fn h04_12_request_seek_focus_focuses_seekbar_and_scrubs_on_arrows() {
        let mut state = VideoPanelState::new(1280, 720);
        state.request_seek_focus = true;
        let sup = DummySupplier::new();
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let mut pb = PlaybackController::new(tc, 240, vec![0], PlaybackConfig::default());
        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(720.0, 420.0));

        let mut o0 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
            },
        );
        o0.textures_delta.clear();
        assert!(!state.request_seek_focus);

        let mut seek_act = None;
        let mut o1 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![egui::Event::Key {
                    key: egui::Key::ArrowRight,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            },
            |ui| {
                seek_act = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
            },
        );
        o1.textures_delta.clear();
        assert_eq!(pb.current_frame(), 1);
        assert_eq!(seek_act, Some(VideoPanelAction::SeekFrame(1)));
    }

    #[test]
    fn h08_02_vclip_submode_switch_rolls_back_dragged_vertex() {
        let mut state = VideoPanelState::new(1280, 720);
        let sup = DummySupplier::new();
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let mut pb = PlaybackController::new(tc, 120, vec![0], PlaybackConfig::default());
        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(720.0, 420.0));

        state.active_tool = ActiveVisualTool::VectorClip;
        state.vclip_mode = VectorClipMode::Drag;
        state.vclip_path = VectorClipPath::parse("m 100 100 l 960 540 l 1400 800", false);
        let mut o0 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
            },
        );
        o0.textures_delta.clear();
        let v1_scr = state.overlay.script_to_screen_transformed(
            &state.display,
            state.last_video_rect,
            960.0,
            540.0,
        );
        let v1_drag = Pos2::new(v1_scr.x + 30.0, v1_scr.y + 20.0);
        let mut o1 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![
                    egui::Event::PointerMoved(v1_scr),
                    egui::Event::PointerButton {
                        pos: v1_scr,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                    egui::Event::PointerMoved(v1_drag),
                ],
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
            },
        );
        o1.textures_delta.clear();
        assert!(state.overlay.is_dragging());
        assert!((state.vclip_path.vertices[1].pos.x - 960.0).abs() > 5.0);

        let mut o2 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![egui::Event::Key {
                    key: egui::Key::Num2,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
            },
        );
        o2.textures_delta.clear();
        assert_eq!(state.vclip_mode, VectorClipMode::Line);
        assert!(!state.overlay.is_dragging());
        assert_eq!(
            state.overlay.take_drag_cancel(),
            Some(ActiveVisualTool::VectorClip)
        );
        assert!((state.vclip_path.vertices[1].pos.x - 960.0).abs() < 1e-6);
        assert!((state.vclip_path.vertices[1].pos.y - 540.0).abs() < 1e-6);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn h08_02_rect_clip_new_rect_escape_and_eyedropper_roll_back_baseline() {
        let mut state = VideoPanelState::new(1280, 720);
        let sup = DummySupplier::new();
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let mut pb = PlaybackController::new(tc, 120, vec![0], PlaybackConfig::default());
        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(720.0, 420.0));

        state.active_tool = ActiveVisualTool::RectClip;
        state.rect_clip = [200.0, 200.0, 400.0, 350.0];
        let mut o0 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
            },
        );
        o0.textures_delta.clear();
        let outside_pos = state.overlay.script_to_screen_transformed(
            &state.display,
            state.last_video_rect,
            900.0,
            500.0,
        );
        let mut r_drag = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![
                    egui::Event::PointerMoved(outside_pos),
                    egui::Event::PointerButton {
                        pos: outside_pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                    egui::Event::PointerMoved(Pos2::new(
                        outside_pos.x + 25.0,
                        outside_pos.y + 20.0,
                    )),
                ],
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
            },
        );
        r_drag.textures_delta.clear();
        assert!(state.overlay.is_dragging());
        let mut r_esc = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![egui::Event::Key {
                    key: egui::Key::Escape,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
            },
        );
        r_esc.textures_delta.clear();
        assert_eq!(
            state.overlay.take_drag_cancel(),
            Some(ActiveVisualTool::RectClip)
        );
        assert_eq!(state.rect_clip, [200.0, 200.0, 400.0, 350.0]);

        // Shift+I eyedropper toggle mid-Drag rolls back drag_pos instead of committing DragEnd.
        state.active_tool = ActiveVisualTool::Drag;
        state.drag_pos = [320.0, 180.0];
        state.overlay.drag_start_pos = [320.0, 180.0];
        state.overlay.drag_active = true;
        state.drag_pos = [500.0, 300.0];
        let mut o_eye = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![egui::Event::Key {
                    key: egui::Key::I,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::SHIFT,
                }],
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
            },
        );
        o_eye.textures_delta.clear();
        assert!(state.eyedropper_active);
        assert!(!state.overlay.is_dragging());
        assert_eq!(
            state.overlay.take_drag_cancel(),
            Some(ActiveVisualTool::Drag)
        );
        assert_eq!(state.drag_pos, [320.0, 180.0]);
    }

    #[test]
    fn h08_03_disabled_panel_and_open_popup_block_visual_tool_hotkeys_and_wheel() {
        let mut state = VideoPanelState::new(1280, 720);
        state.active_tool = ActiveVisualTool::Cross;
        let sup = DummySupplier::new();
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let mut pb = PlaybackController::new(tc, 240, vec![0], PlaybackConfig::default());
        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(720.0, 420.0));

        // Frame 1: discover canvas rect while disabled.
        let mut o0 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                ui.add_enabled_ui(false, |ui| {
                    let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
                });
            },
        );
        o0.textures_delta.clear();
        let center = state.last_canvas_rect.center();

        // Disabled UI (e.g. behind modal) must ignore hotkeys AND wheel scrub.
        let mut o1 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![
                    egui::Event::PointerMoved(center),
                    egui::Event::Key {
                        key: egui::Key::D,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                    egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Line,
                        delta: Vec2::new(0.0, -1.0),
                        phase: egui::TouchPhase::Move,
                        source: egui::MouseWheelSource::Unknown,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ui| {
                ui.add_enabled_ui(false, |ui| {
                    let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
                });
            },
        );
        o1.textures_delta.clear();
        assert_eq!(state.active_tool, ActiveVisualTool::Cross);
        assert_eq!(pb.current_frame(), 0);
        assert_eq!(state.overlay.pending_events.len(), 0);

        // Open popup also suppresses visual hotkeys.
        let popup_id = egui::Id::unique("h08_03_test_popup");
        let mut o2 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![egui::Event::Key {
                    key: egui::Key::D,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            },
            |ui| {
                egui::Popup::open_id(ui.ctx(), popup_id);
                let _ = overlay::handle_visual_tool_hotkeys(ui, &mut state);
            },
        );
        o2.textures_delta.clear();
        assert_eq!(state.active_tool, ActiveVisualTool::Cross);
    }

    fn flatten_shapes<'a>(shape: &'a egui::epaint::Shape, out: &mut Vec<&'a egui::epaint::Shape>) {
        match shape {
            egui::epaint::Shape::Vec(v) => {
                for s in v {
                    flatten_shapes(s, out);
                }
            }
            other => out.push(other),
        }
    }

    #[test]
    fn h08_07_bspline_overlay_paints_smooth_sampled_curve() {
        let mut state = VideoPanelState::new(1920, 1080);
        state.active_tool = ActiveVisualTool::VectorClip;
        state.vclip_path = VectorClipPath::parse("m 100 100 s 300 100 300 300 100 300 c", false);
        let pal = theme::palette(ThemeSpec::Dark);
        let ctx = egui::Context::default();
        let vr = Rect::from_min_size(Pos2::ZERO, Vec2::new(960.0, 540.0));
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(vr),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let painter = ui.painter_at(vr);
                    paint_visual_overlay(&painter, vr, 1920.0, 1080.0, &mut state, &pal, 1.0);
                });
            },
        );
        out.textures_delta.clear();
        let mut shapes = Vec::new();
        for cs in &out.shapes {
            flatten_shapes(&cs.shape, &mut shapes);
        }
        let max_path_pts = shapes
            .iter()
            .filter_map(|s| match s {
                egui::epaint::Shape::Path(p) => Some(p.points.len()),
                _ => None,
            })
            .max()
            .unwrap_or(0);
        assert!(
            max_path_pts >= 40,
            "closed cubic B-spline must render smooth curve spans (>= 40 sampled points), got {max_path_pts}"
        );
    }

    #[test]
    fn h08_10_freehand_samples_in_screen_pixels_across_sd_playres() {
        let mut fh = VideoPanelState::new(384, 288);
        fh.overlay.play_res_x = 384.0;
        fh.overlay.play_res_y = 288.0;
        fh.zoom_mode = ZoomMode::Fit;
        fh.active_tool = ActiveVisualTool::VectorClip;
        fh.vclip_mode = VectorClipMode::Freehand;
        let sup = DummySupplier::new();
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let mut pb = PlaybackController::new(tc, 120, vec![0], PlaybackConfig::default());
        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let fh_ctx = egui::Context::default();
        fh_ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let big_screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1020.0, 820.0));
        let mut f0 = fh_ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(big_screen),
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(ui, &mut fh, &sup, &mut pb, &ZeroClock, &pal, &cat);
            },
        );
        f0.textures_delta.clear();
        let fvr = fh.last_video_rect;
        let cx = fvr.center().x;
        let cy = fvr.center().y;
        // Diameter ~20 script units (~50 screen px): 12 steps of ~4.5 screen px (< 4 script units each!)
        let pts: Vec<Pos2> = (0..=12)
            .map(|k| {
                let th = (k as f32 / 12.0) * std::f32::consts::PI;
                Pos2::new(cx + th.cos() * 25.0, cy + th.sin() * 25.0)
            })
            .collect();
        let mut f1 = fh_ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(big_screen),
                events: vec![
                    egui::Event::PointerMoved(pts[0]),
                    egui::Event::PointerButton {
                        pos: pts[0],
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(ui, &mut fh, &sup, &mut pb, &ZeroClock, &pal, &cat);
            },
        );
        f1.textures_delta.clear();
        for p in &pts[1..] {
            let mut fm = fh_ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(big_screen),
                    events: vec![egui::Event::PointerMoved(*p)],
                    ..Default::default()
                },
                |ui| {
                    let _ = show_video_panel(ui, &mut fh, &sup, &mut pb, &ZeroClock, &pal, &cat);
                },
            );
            fm.textures_delta.clear();
        }
        let mut fend = fh_ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(big_screen),
                events: vec![egui::Event::PointerButton {
                    pos: pts[12],
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            },
            |ui| {
                let _ = show_video_panel(ui, &mut fh, &sup, &mut pb, &ZeroClock, &pal, &cat);
            },
        );
        fend.textures_delta.clear();
        assert!(
            fh.vclip_path.vertices.len() >= 5,
            "screen-space Freehand sampling must preserve curved arc on zoomed SD PlayRes, got {} vertices",
            fh.vclip_path.vertices.len()
        );
    }

    #[test]
    fn h08_09_indexing_shimmer_tracks_palette_and_warms_in_eye_comfort() {
        let sup = DummySupplier::new();
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let cat = Catalog::for_locale(Locale::En);
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 360.0));

        let sample_mesh_mean_rgb = |spec: ThemeSpec| -> (f64, f64, f64) {
            let ctx = egui::Context::default();
            ctx.set_fonts(ui_theme::build_font_definitions(
                &ui_theme::FontConfig::default(),
            ));
            let pal = theme::palette(spec);
            let mut st = VideoPanelState::new(1280, 720);
            st.indexing_progress = Some(0.6);
            let mut pb =
                PlaybackController::new(tc.clone(), 120, vec![0], PlaybackConfig::default());
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    let _ = show_video_panel(ui, &mut st, &sup, &mut pb, &ZeroClock, &pal, &cat);
                },
            );
            out.textures_delta.clear();
            let mut shapes = Vec::new();
            for cs in &out.shapes {
                flatten_shapes(&cs.shape, &mut shapes);
            }
            let mesh = shapes
                .iter()
                .find_map(|s| match s {
                    egui::epaint::Shape::Mesh(m) if m.vertices.len() >= 20 => Some(m),
                    _ => None,
                })
                .expect("indexing shimmer mesh");
            let n = mesh.vertices.len() as f64;
            let sr: f64 = mesh.vertices.iter().map(|v| f64::from(v.color.r())).sum();
            let sg: f64 = mesh.vertices.iter().map(|v| f64::from(v.color.g())).sum();
            let sb: f64 = mesh.vertices.iter().map(|v| f64::from(v.color.b())).sum();
            (sr / n, sg / n, sb / n)
        };

        let dark = sample_mesh_mean_rgb(ThemeSpec::Dark);
        let warm = sample_mesh_mean_rgb(ThemeSpec::EyeComfort {
            base: theme::BaseTheme::Dark,
            strength: 100,
        });
        assert!(
            warm.2 < dark.2 - 10.0 && warm.0 >= dark.0 - 5.0,
            "EyeComfort must warm shimmer blue relative to Dark: dark={dark:?} warm={warm:?}"
        );
    }

    #[test]
    fn vector_clip_handles_mesh_reuses_arc_in_place_and_is_cow_safe_when_retained() {
        let mut state = VideoPanelState::new(1920, 1080);
        state.active_tool = ActiveVisualTool::VectorClip;
        for i in 0..8u32 {
            state
                .vclip_path
                .append_line(visual_tools::Vec2::new(f64::from(i) * 80.0, 200.0));
        }
        state.dragging_vertex = Some(3);
        let pal = theme::palette(ThemeSpec::Dark);
        let ctx = egui::Context::default();
        let vr = Rect::from_min_size(Pos2::new(40.0, 20.0), Vec2::new(640.0, 360.0));
        let raw_input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 500.0))),
            ..Default::default()
        };

        let extract_handles_mesh = |out: &egui::FullOutput| -> std::sync::Arc<egui::Mesh> {
            let mut shapes = Vec::new();
            for cs in &out.shapes {
                flatten_shapes(&cs.shape, &mut shapes);
            }
            shapes
                .into_iter()
                .find_map(|s| match s {
                    egui::epaint::Shape::Mesh(m) if m.vertices.len() == 32 => {
                        Some(std::sync::Arc::clone(m))
                    }
                    _ => None,
                })
                .expect("expected 8-handle vector clip mesh (32 vertices)")
        };

        // Frame 1 -> dropped before Frame 2: must reuse the exact same Arc allocation in-place.
        let (ptr1, v3_before) = {
            let mut out1 = ctx.run_ui(raw_input.clone(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let painter = ui.painter_at(vr);
                    paint_visual_overlay(&painter, vr, 1920.0, 1080.0, &mut state, &pal, 1.0);
                });
            });
            out1.textures_delta.clear();
            let m1 = extract_handles_mesh(&out1);
            (std::sync::Arc::as_ptr(&m1) as usize, m1.vertices[12].pos)
        };

        assert!(drag_vector_clip_vertex_step(
            &mut state,
            vr,
            Pos2::new(vr.left() + 300.0, vr.top() + 260.0)
        ));

        let mut out2 = ctx.run_ui(raw_input.clone(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let painter = ui.painter_at(vr);
                paint_visual_overlay(&painter, vr, 1920.0, 1080.0, &mut state, &pal, 1.0);
            });
        });
        out2.textures_delta.clear();
        let m2 = extract_handles_mesh(&out2);
        let ptr2 = std::sync::Arc::as_ptr(&m2) as usize;
        let v3_after_drag1 = m2.vertices[12].pos;
        assert_eq!(
            ptr1, ptr2,
            "dropped prior frame must reuse cached Arc<Mesh> allocation in place"
        );
        assert!(
            v3_after_drag1.distance(v3_before) > 10.0,
            "reused mesh must reflect updated vertex coordinates"
        );

        // Keep `out2` / `m2` alive while dragging again and rendering Frame 3:
        // must COW-allocate a fresh Arc<Mesh> without mutating `m2`.
        assert!(drag_vector_clip_vertex_step(
            &mut state,
            vr,
            Pos2::new(vr.left() + 500.0, vr.top() + 80.0)
        ));
        let mut out3 = ctx.run_ui(raw_input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let painter = ui.painter_at(vr);
                paint_visual_overlay(&painter, vr, 1920.0, 1080.0, &mut state, &pal, 1.0);
            });
        });
        out3.textures_delta.clear();
        let m3 = extract_handles_mesh(&out3);
        let ptr3 = std::sync::Arc::as_ptr(&m3) as usize;
        assert_ne!(
            ptr2, ptr3,
            "retained prior frame mesh must trigger fresh Arc<Mesh> allocation"
        );
        assert_eq!(
            m2.vertices[12].pos, v3_after_drag1,
            "retained prior frame mesh must never be mutated by subsequent frames"
        );
        assert!(
            m3.vertices[12].pos.distance(v3_after_drag1) > 10.0,
            "new frame mesh must reflect second drag step"
        );
    }

    fn flatten_test_shapes(s: &egui::epaint::Shape, dst: &mut Vec<egui::epaint::Shape>) {
        if let egui::epaint::Shape::Vec(v) = s {
            for x in v {
                flatten_test_shapes(x, dst);
            }
        } else {
            dst.push(s.clone());
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn opus_28_sign_tracker_quad_upright_mapping_and_drag_on_rotated_90_270_videos() {
        let sup = DummySupplier::new();
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(720.0, 620.0));

        for (rot, flip_h, flip_v) in [
            (Rotation::Deg90, false, false),
            (Rotation::Deg270, false, false),
            (Rotation::Deg90, true, true),
        ] {
            let ctx = egui::Context::default();
            ctx.set_fonts(ui_theme::build_font_definitions(
                &ui_theme::FontConfig::default(),
            ));
            let mut pb =
                PlaybackController::new(tc.clone(), 240, vec![0], PlaybackConfig::default());
            let mut state = VideoPanelState::new(1920, 1080);
            state.display.rotation = rot;
            state.display.flip_h = flip_h;
            state.display.flip_v = flip_v;
            // Upright portrait 1080x1920 quad corner [540, 1600] below 1080.
            state.tracker_overlay = Some(TrackerQuadOverlay {
                quad: [
                    [340.0, 1300.0],
                    [740.0, 1300.0],
                    [740.0, 1600.0],
                    [340.0, 1600.0],
                ],
                confidence_tier: Some(0),
            });

            let mut out1 = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
                },
            );
            out1.textures_delta.clear();
            let vr = state.last_video_rect;
            assert!(
                vr.height() > vr.width() * 1.5,
                "{rot:?}: rotated 1920x1080 must lay out vertical upright video_rect={vr:?}"
            );

            // Verify every painted corner handle sits strictly inside `vr`.
            let handle_col = rgba(pal.grid_cps_ok);
            let mut shapes = Vec::new();
            for cs in &out1.shapes {
                flatten_test_shapes(&cs.shape, &mut shapes);
            }
            let handle_centers: Vec<Pos2> = shapes
                .iter()
                .filter_map(|s| match s {
                    egui::epaint::Shape::Rect(r) if r.fill == handle_col => Some(r.rect.center()),
                    _ => None,
                })
                .collect();
            assert_eq!(handle_centers.len(), 4);
            for c in &handle_centers {
                assert!(
                    vr.expand(2.0).contains(*c),
                    "Opus #28 ({rot:?} flip_h={flip_h} flip_v={flip_v}): tracker corner {c:?} escaped upright video_rect={vr:?}"
                );
            }

            // Compute exact screen position of corner [2] (`[740, 1600]`) and drag toward y=1850.
            let u2 = if flip_h {
                1.0 - 740.0 / 1080.0
            } else {
                740.0 / 1080.0
            };
            let v2 = if flip_v {
                1.0 - 1600.0 / 1920.0
            } else {
                1600.0 / 1920.0
            };
            let c2_scr = Pos2::new(vr.left() + u2 * vr.width(), vr.top() + v2 * vr.height());
            let target_v = if flip_v {
                1.0 - 1850.0 / 1920.0
            } else {
                1850.0 / 1920.0
            };
            let drag_to = Pos2::new(c2_scr.x, vr.top() + target_v * vr.height());

            let mut out2 = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events: vec![
                        egui::Event::PointerMoved(c2_scr),
                        egui::Event::PointerButton {
                            pos: c2_scr,
                            button: egui::PointerButton::Primary,
                            pressed: true,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                    ..Default::default()
                },
                |ui| {
                    let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
                },
            );
            out2.textures_delta.clear();

            let mut drag_act = None;
            let mut out3 = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events: vec![egui::Event::PointerMoved(drag_to)],
                    ..Default::default()
                },
                |ui| {
                    drag_act =
                        show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
                },
            );
            out3.textures_delta.clear();
            let mut out4 = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events: vec![egui::Event::PointerButton {
                        pos: drag_to,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    }],
                    ..Default::default()
                },
                |ui| {
                    let _ = show_video_panel(ui, &mut state, &sup, &mut pb, &ZeroClock, &pal, &cat);
                },
            );
            out4.textures_delta.clear();

            assert_eq!(drag_act, Some(VideoPanelAction::SignTrackerQuadEdited));
            let ov = state.tracker_overlay.expect("overlay active");
            assert!(
                ov.quad[2][1] > 1800.0 && ov.quad[2][1] <= 1920.0,
                "Opus #28 ({rot:?}): dragged upright y ({}) must exceed 1080 and approach 1850",
                ov.quad[2][1]
            );
        }
    }

    #[test]
    fn w18_ui_01_02_video_cyber_hud_elevation_and_combo_toggle_springs_settle() {
        let mut state = VideoPanelState::new(1280, 720);
        state.active_tool = ActiveVisualTool::VectorClip;
        state.second_sub_switch_visible = true;
        let sup = DummySupplier::new();
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let mut pb = PlaybackController::new(tc, 240, vec![0], PlaybackConfig::default());
        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 480.0));

        let mut run = |st: &mut VideoPanelState| {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    predicted_dt: 1.0 / 60.0,
                    ..Default::default()
                },
                |ui| {
                    let _ = show_video_panel(ui, st, &sup, &mut pb, &ZeroClock, &pal, &cat);
                },
            );
            out.textures_delta.clear();
            let mut shapes = Vec::new();
            for cs in &out.shapes {
                flatten_test_shapes(&cs.shape, &mut shapes);
            }
            (
                shapes,
                out.viewport_output
                    .values()
                    .any(|v| v.repaint_delay.is_zero()),
            )
        };

        let (shapes1, _) = run(&mut state);
        assert!(state.left_toolbar_rect.is_some());
        assert!(state.seek_transport_rect.is_some());
        assert!(
            shapes1
                .iter()
                .filter(|s| matches!(s, egui::epaint::Shape::Rect(r) if r.fill == rgba(pal.elevated_card_bg)))
                .count()
                >= 3,
            "W18-UI-01: left tool strip, sub-toolbar, and bottom seek+transport bar must elevate to Tier 2"
        );
        assert!(
            shapes1
                .iter()
                .any(|s| matches!(s, egui::epaint::Shape::Rect(r) if r.fill == rgba(pal.well_bg))),
            "W18-UI-01: video seek track must sit in Tier 0 well_bg"
        );

        state.show_second_sub_on_video = true;
        let mut settled_repaint = true;
        for _ in 0..12 {
            let (_, rep) = run(&mut state);
            settled_repaint = rep;
        }
        assert!(
            !settled_repaint,
            "W18-UI-02: video toggle spring must settle cleanly with 0 idle repaints"
        );
    }
}
