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
//!   combo (`0.25x`..`4x`, default `1x`), and Zoom combo (`Fit`, `12.5%`..`100%`).

#![forbid(unsafe_code)]
#![allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use egui::{
    Color32, ColorImage, FontId, Mesh, Pos2, Rect, RichText, Role, Sense, Shape, Stroke,
    TextureHandle, TextureId, TextureOptions, Ui, Vec2, WidgetInfo,
};
use i18n_catalog::Catalog;
use playback::{Clock, PlaybackController};
use std::fmt::Write as _;
use theme::{Palette, Rgba8};
use ui_theme::icon_atlas::{IconAtlasBuilder, slot_uv};
use ui_theme::{one_px_stroke, rgba, snap_px};
pub use video_geometry::AspectRatioMode;
use video_geometry::{Rotation, VideoDisplayState};
pub mod overlay;

pub use overlay::{
    OverlayMoveTarget, VisualOverlayEvent, VisualOverlayState, drag_vector_clip_vertex_step,
};
pub use visual_tools::vector_clip::{VectorClipMode, VectorClipPath};

const ZOOM_PRESETS_TENTHS: &[u16] = &[125, 250, 375, 500, 750, 1000];

/// Returns all fixed zoom preset percentages in tenths of a percent (`12.5%` .. `100%`).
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

fn prepare_frame_image(
    supplier: &dyn VideoFrameSupplier,
    frame: u32,
) -> Option<std::sync::Arc<ColorImage>> {
    let _trace = perf_metrics::frame_trace::span("ui.rgba_prepare");
    if let Some(image) = supplier.frame_image(frame) {
        return Some(std::sync::Arc::clone(image));
    }
    let raw = supplier.frame_rgba(frame)?;
    let w = usize::try_from(raw.width).ok()?;
    let h = usize::try_from(raw.height).ok()?;
    let expected_len = w.checked_mul(h)?.checked_mul(4)?;
    if w == 0 || h == 0 || raw.rgba.len() != expected_len {
        return None;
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
}

/// Action emitted by the video panel controls or visual tool drag.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum VideoPanelAction {
    PlayToggle,
    PlayLine,
    Stop,
    StepFrame(i32),
    SeekFrame(u32),
    SeekKeyframe(bool),
    VisualOverlayEdited,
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
    pub show_overscan: bool,
    pub auto_scroll_video: bool,
    pub show_visual_help: bool,
    /// When `ZoomMode::Fit`, scales video proportionally to fill the panel canvas; when
    /// `ZoomMode::Fixed`, uses [`Self::zoom_tenths`] directly.
    pub zoom_mode: ZoomMode,
    /// Zoom percentage × 10 (e.g. `125` = `12.5%`, `375` = `37.5%`, `500` = `50%`, `1000` = `100%`).
    pub zoom_tenths: u16,
    /// Preview is displaying an approximate frame while its source is being indexed or sought.
    pub frame_accuracy: FrameAccuracy,
    pub active_line_start_ms: i64,
    pub active_line_end_ms: i64,
    pub overlay: VisualOverlayState,
    /// Display aspect ratio (width / height) the frame is shown at: `video_w / video_h` times
    /// the stream's sample aspect ratio (anamorphic video is stretched, never cropped).
    pub display_aspect: f32,
    /// Canvas (whole drawing area) and the video rectangle painted inside it on the last frame.
    pub last_canvas_rect: Rect,
    pub last_video_rect: Rect,
    // Cached GPU texture + revision key (0 re-upload when unchanged).
    texture: Option<TextureHandle>,
    uploaded_key: Option<(u32, u64)>,
    texture_uploads: u64,
    // Cached 13-slot icon atlas (0 per-frame allocations / tessellation).
    icon_atlas: Option<TextureHandle>,
    icon_atlas_key: Option<(u32, Rgba8, Rgba8, Rgba8)>,
    frame_time_buf: String,
    offset_buf: String,
    speed_buf: String,
    speed_tip_buf: String,
    last_readout_key: Option<(i64, u32, i64, i64, bool)>,
    pub(crate) crosshair_buf: String,
    pub(crate) crosshair_epoch: ui_theme::GalleyEpoch,
    pub(crate) crosshair_galley:
        Option<(i64, i64, Color32, u32, u64, std::sync::Arc<egui::Galley>)>,
    /// Playback speed multiplier synced from settings (`1.0` = normal speed, badge hidden).
    pub playback_speed: f64,
    /// Whether the Mode B quick-switch (`Main` / `2nd`) is shown in the playback toolbar.
    pub second_sub_switch_visible: bool,
    /// When `true`, the video preview shows the second subtitle instead of the main subtitle.
    pub show_second_sub_on_video: bool,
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
        let (_vw, vh) = self.display_video_dims();
        let video_aspect = self.effective_display_aspect().max(0.01);
        let scale = (f32::from(self.zoom_tenths.clamp(125, 2000)) / 1000.0).max(0.125);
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
        if self.overlay.is_dragging() || self.dragging_vertex.is_some() {
            self.overlay.end_active_drag(prev);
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
            show_overscan: false,
            auto_scroll_video: true,
            show_visual_help: false,
            zoom_mode: ZoomMode::Fit,
            zoom_tenths: 375,
            frame_accuracy: FrameAccuracy::Exact,
            active_line_start_ms: 0,
            active_line_end_ms: 2_000,
            overlay: VisualOverlayState::new(f64::from(video_w.max(1)), f64::from(video_h.max(1))),
            display_aspect: video_w.max(1) as f32 / video_h.max(1) as f32,
            last_canvas_rect: Rect::NOTHING,
            last_video_rect: Rect::NOTHING,
            texture: None,
            uploaded_key: None,
            texture_uploads: 0,
            icon_atlas: None,
            icon_atlas_key: None,
            frame_time_buf: String::with_capacity(32),
            offset_buf: String::with_capacity(32),
            speed_buf: String::with_capacity(12),
            speed_tip_buf: String::with_capacity(32),
            last_readout_key: None,
            crosshair_buf: String::with_capacity(24),
            crosshair_epoch: ui_theme::GalleyEpoch::default(),
            crosshair_galley: None,
            playback_speed: 1.0,
            second_sub_switch_visible: false,
            show_second_sub_on_video: false,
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

const VISUAL_ICON_SLOTS: usize = 13;
const SLOT_PLAY: usize = 8;
const SLOT_PLAY_LINE: usize = 9;
const SLOT_PAUSE: usize = 10;
const SLOT_AUTO_ON: usize = 11;
const SLOT_AUTO_OFF: usize = 12;

#[inline]
pub(crate) fn with_alpha(c: Color32, a: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), a)
}

fn paint_visual_tool_icons(atlas: &mut IconAtlasBuilder, pal: &Palette) {
    let blue = rgba(pal.focus_ring);
    let blue_soft = with_alpha(blue, 72);
    let red = rgba(pal.error);
    let green = rgba(pal.grid_cps_ok);
    let amber = rgba(pal.warning);
    let purple = rgba(pal.audio_keyframe);
    let purple_soft = with_alpha(purple, 64);
    let inverse = rgba(pal.text_inverse);

    // 0: Standard pointer (Cross)
    {
        let mut s = atlas.slot(0);
        s.fill_tri([3.5, 2.0], [3.5, 13.5], [7.2, 10.2], blue);
        s.fill_tri([3.5, 2.0], [7.2, 10.2], [12.0, 10.2], blue);
        s.line(7.4, 10.0, 10.2, 14.2, 1.8, blue);
    }
    // 1: Drag subtitles (4-way move arrows)
    {
        let mut s = atlas.slot(1);
        s.line(3.5, 8.0, 12.5, 8.0, 1.7, blue);
        s.line(8.0, 3.5, 8.0, 12.5, 1.7, blue);
        s.fill_tri([8.0, 1.5], [5.4, 4.6], [10.6, 4.6], red);
        s.fill_tri([8.0, 14.5], [5.4, 11.4], [10.6, 11.4], red);
        s.fill_tri([1.5, 8.0], [4.6, 5.4], [4.6, 10.6], red);
        s.fill_tri([14.5, 8.0], [11.4, 5.4], [11.4, 10.6], red);
    }
    // 2: Rotate Z (circular arc + arrowhead + pivot)
    {
        let mut s = atlas.slot(2);
        s.arc(8.0, 8.0, 5.2, 5.2, -0.4, 4.3, 1.9, green);
        s.fill_tri([12.8, 3.6], [9.2, 2.8], [11.6, 6.4], green);
        s.fill_circle(8.0, 8.0, 2.1, red);
    }
    // 3: Rotate X/Y (3D orbit ellipse + tilted axis)
    {
        let mut s = atlas.slot(3);
        s.stroke_ellipse(8.0, 8.0, 6.0, 3.2, 1.6, amber);
        s.line(5.8, 2.2, 10.2, 13.8, 1.7, blue);
        s.fill_circle(8.0, 8.0, 1.8, red);
    }
    // 4: Scale (duotone box + expand arrow)
    {
        let mut s = atlas.slot(4);
        s.fill_rect(2.2, 2.2, 9.5, 9.5, 1.2, blue_soft);
        s.stroke_rect(2.2, 2.2, 9.5, 9.5, 1.2, 1.5, blue);
        s.line(8.8, 8.8, 13.4, 13.4, 1.8, green);
        s.fill_tri([14.2, 14.2], [10.2, 13.8], [13.8, 10.2], red);
    }
    // 5: Rect clip (duotone frame + 4 corner nodes)
    {
        let mut s = atlas.slot(5);
        s.fill_rect(3.0, 3.5, 13.0, 12.5, 0.8, purple_soft);
        s.stroke_rect(3.0, 3.5, 13.0, 12.5, 0.8, 1.5, purple);
        for (cx, cy) in [(3.0, 3.5), (13.0, 3.5), (3.0, 12.5), (13.0, 12.5)] {
            s.fill_rect(cx - 1.6, cy - 1.6, cx + 1.6, cy + 1.6, 0.4, red);
        }
    }
    // 6: Vector clip (bezier polygon + control nodes)
    {
        let mut s = atlas.slot(6);
        let pts = [(3.0, 12.0), (5.5, 3.2), (13.2, 6.0), (10.5, 12.8)];
        for i in 0..pts.len() {
            let a = pts[i];
            let b = pts[(i + 1) % pts.len()];
            s.line(a.0, a.1, b.0, b.1, 1.5, amber);
        }
        for (cx, cy) in pts {
            s.fill_rect(cx - 1.6, cy - 1.6, cx + 1.6, cy + 1.6, 0.5, blue);
        }
    }
    // 7: Help (`?` inside soft circle, pure vector)
    {
        let mut s = atlas.slot(7);
        s.fill_circle(8.0, 8.0, 6.4, blue);
        s.arc(8.0, 6.1, 2.2, 2.0, -2.7, 0.9, 1.6, inverse);
        s.line(9.2, 7.6, 8.0, 9.2, 1.6, inverse);
        s.fill_circle(8.0, 11.7, 1.1, inverse);
    }
}

fn paint_playback_icons(atlas: &mut IconAtlasBuilder, pal: &Palette) {
    let fg = rgba(pal.text_primary);
    let muted = rgba(pal.text_disabled);
    let red = rgba(pal.error);
    let blue = rgba(pal.focus_ring);

    // 8: Play
    {
        let mut s = atlas.slot(SLOT_PLAY);
        s.fill_tri([4.5, 3.0], [13.0, 8.0], [4.5, 13.0], fg);
    }
    // 9: Play current line (`[▶]`)
    {
        let mut s = atlas.slot(SLOT_PLAY_LINE);
        s.line(2.2, 3.2, 2.2, 12.8, 1.4, red);
        s.line(2.2, 3.2, 4.4, 3.2, 1.4, red);
        s.line(2.2, 12.8, 4.4, 12.8, 1.4, red);
        s.line(13.8, 3.2, 13.8, 12.8, 1.4, red);
        s.line(11.6, 3.2, 13.8, 3.2, 1.4, red);
        s.line(11.6, 12.8, 13.8, 12.8, 1.4, red);
        s.fill_tri([5.8, 4.6], [11.2, 8.0], [5.8, 11.4], fg);
    }
    // 10: Pause
    {
        let mut s = atlas.slot(SLOT_PAUSE);
        s.fill_rect(4.2, 3.4, 6.8, 12.6, 0.5, fg);
        s.fill_rect(9.2, 3.4, 11.8, 12.6, 0.5, fg);
    }
    // 11 & 12: AUTO sync icon (on / off)
    for (slot, col) in [(SLOT_AUTO_ON, blue), (SLOT_AUTO_OFF, muted)] {
        let mut s = atlas.slot(slot);
        s.arc(8.0, 8.0, 4.8, 4.8, -0.5, 4.6, 1.6, col);
        s.fill_tri([12.8, 4.2], [9.4, 3.2], [11.6, 6.8], col);
        s.fill_circle(8.0, 8.0, 1.8, col);
    }
}

fn ensure_visual_icon_atlas(
    ctx: &egui::Context,
    state: &mut VideoPanelState,
    ppp: f32,
    pal: &Palette,
) -> TextureId {
    let key = (
        ppp.to_bits(),
        pal.toolbar_bg,
        pal.text_primary,
        pal.focus_ring,
    );
    if state.icon_atlas_key == Some(key)
        && let Some(ref tex) = state.icon_atlas
    {
        return tex.id();
    }

    #[allow(clippy::cast_sign_loss)]
    let slot_px = (16.0 * ppp.max(1.0)).round().clamp(16.0, 48.0) as usize;
    let mut atlas = IconAtlasBuilder::new(VISUAL_ICON_SLOTS, slot_px);
    paint_visual_tool_icons(&mut atlas, pal);
    paint_playback_icons(&mut atlas, pal);

    let img = atlas.into_color_image();
    if let Some(ref mut tex) = state.icon_atlas {
        tex.set(img, TextureOptions::NEAREST);
        state.icon_atlas_key = Some(key);
        tex.id()
    } else {
        let tex = ctx.load_texture("hlouis_visual_icons", img, TextureOptions::NEAREST);
        let id = tex.id();
        state.icon_atlas = Some(tex);
        state.icon_atlas_key = Some(key);
        id
    }
}

fn visual_atlas_button(
    ui: &mut Ui,
    atlas_id: TextureId,
    slot: usize,
    selected: bool,
    pal: &Palette,
    ppp: f32,
    tooltip: &str,
) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(22.0), Sense::click());
    resp.widget_info(|| WidgetInfo::selected(Role::Button, ui.is_enabled(), selected, tooltip));
    let p = ui.painter();
    let bg = if selected {
        rgba(pal.selection_bg)
    } else if resp.hovered() {
        rgba(pal.hover)
    } else {
        rgba(pal.toolbar_bg)
    };
    p.rect_filled(rect, 2.5, bg);
    if selected || resp.hovered() {
        let bd_col = if selected {
            rgba(pal.focus_ring)
        } else {
            rgba(pal.border)
        };
        p.rect_stroke(
            rect,
            2.5,
            Stroke::new(if selected { 1.3 } else { 1.0 }, bd_col),
            egui::StrokeKind::Inside,
        );
    }
    let icon_min = Pos2::new(
        snap_px(rect.center().x - 8.0, ppp),
        snap_px(rect.center().y - 8.0, ppp),
    );
    let icon_rect = Rect::from_min_size(icon_min, Vec2::splat(16.0));
    p.image(
        atlas_id,
        icon_rect,
        slot_uv(slot, VISUAL_ICON_SLOTS),
        Color32::WHITE,
    );
    resp.on_hover_text(tooltip).clicked()
}

/// Paints a plain, borderless playback icon button from the cached atlas (0 allocations).
fn playback_atlas_button(
    ui: &mut Ui,
    atlas_id: TextureId,
    slot: usize,
    active: bool,
    pal: &Palette,
    ppp: f32,
    tooltip: &str,
) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(19.0, 18.0), Sense::click());
    resp.widget_info(|| WidgetInfo::selected(Role::Button, ui.is_enabled(), active, tooltip));
    let p = ui.painter();
    if active {
        p.rect_filled(rect, 2.0, rgba(pal.selection_bg));
        p.rect_stroke(
            rect,
            2.0,
            Stroke::new(1.0, rgba(pal.focus_ring)),
            egui::StrokeKind::Inside,
        );
    } else if resp.hovered() {
        p.rect_filled(rect, 2.0, rgba(pal.hover));
    }
    let icon_min = Pos2::new(
        snap_px(rect.center().x - 8.0, ppp),
        snap_px(rect.center().y - 8.0, ppp),
    );
    let icon_rect = Rect::from_min_size(icon_min, Vec2::splat(16.0));
    p.image(
        atlas_id,
        icon_rect,
        slot_uv(slot, VISUAL_ICON_SLOTS),
        Color32::WHITE,
    );
    resp.on_hover_text(tooltip).clicked()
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
    for (pos, mut u, mut v) in screen_corners {
        if display.flip_h {
            u = 1.0 - u;
        }
        if display.flip_v {
            v = 1.0 - v;
        }
        let (vu, vv) = match display.rotation {
            Rotation::Deg0 => (u, v),
            Rotation::Deg90 => (v, 1.0 - u),
            Rotation::Deg180 => (1.0 - u, 1.0 - v),
            Rotation::Deg270 => (1.0 - v, u),
        };
        mesh.vertices.push(egui::epaint::Vertex {
            pos,
            uv: Pos2::new(vu, vv),
            color: Color32::WHITE,
        });
    }
    mesh.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
    painter.add(Shape::mesh(mesh));
}

/// Paints the active visual tool overlay onto `painter` inside `video_rect`.
pub fn paint_visual_overlay(
    painter: &egui::Painter,
    video_rect: Rect,
    _video_w: f32,
    _video_h: f32,
    state: &mut VideoPanelState,
    palette: &Palette,
    pixels_per_point: f32,
) {
    overlay::paint_visual_overlay_impl(painter, video_rect, state, palette, pixels_per_point);
}

fn zoom_label_static(tenths: u16) -> Option<&'static str> {
    match tenths {
        125 => Some("12.5%"),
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
/// down, clamped cleanly to `[125 ..= 1000]` (`12.5% ..= 100%`).
#[must_use]
pub fn step_zoom_preset(current: u16, zoom_in: bool) -> u16 {
    if zoom_in {
        ZOOM_PRESETS_TENTHS
            .iter()
            .copied()
            .find(|&z| z > current)
            .unwrap_or(*ZOOM_PRESETS_TENTHS.last().unwrap_or(&1000))
    } else {
        ZOOM_PRESETS_TENTHS
            .iter()
            .rev()
            .copied()
            .find(|&z| z < current)
            .unwrap_or(ZOOM_PRESETS_TENTHS[0])
    }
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
    let ppp = ui.ctx().pixels_per_point();
    let frame = pb.current_frame();
    let raw_total = supplier.total_frames();
    let total = raw_total.max(1);

    let _ = overlay::handle_visual_tool_hotkeys(ui, state);
    let extra_vclip_h = state.extra_subtoolbar_height();
    let bottom_bars_h = 44.0 + extra_vclip_h;
    let canvas_h = (ui.available_height() - bottom_bars_h).max(72.0);
    let canvas_w = (ui.available_width() - 28.0).max(120.0);

    let atlas_id = ensure_visual_icon_atlas(ui.ctx(), state, ppp, palette);

    ui.horizontal(|ui| {
        // Left vertical visual tool toolbar: 8 tools + `?` help.
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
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
                    slot,
                    state.active_tool == tool,
                    palette,
                    ppp,
                    tip,
                ) {
                    state.set_active_tool(tool);
                }
            }
            {
                let active = state.active_tool == ActiveVisualTool::Perspective;
                let (pr, presp) = ui.allocate_exact_size(Vec2::splat(22.0), Sense::click());
                presp.widget_info(|| {
                    WidgetInfo::selected(
                        Role::Button,
                        ui.is_enabled(),
                        active,
                        r"Perspective quad (\frx/\fry/\frz/\fax/\fscx/\fscy/\org)",
                    )
                });
                let pp = ui.painter();
                let bg = if active {
                    rgba(palette.selection_bg)
                } else if presp.hovered() {
                    rgba(palette.hover)
                } else {
                    rgba(palette.toolbar_bg)
                };
                pp.rect_filled(pr, 2.5, bg);
                if active || presp.hovered() {
                    let bd_col = if active {
                        rgba(palette.focus_ring)
                    } else {
                        rgba(palette.border)
                    };
                    pp.rect_stroke(
                        pr,
                        2.5,
                        Stroke::new(if active { 1.3 } else { 1.0 }, bd_col),
                        egui::StrokeKind::Inside,
                    );
                }
                let fg = if active {
                    rgba(palette.selection_text)
                } else {
                    rgba(palette.text_primary)
                };
                let c = pr.center();
                let q = [
                    Pos2::new(c.x - 5.0, c.y - 5.0),
                    Pos2::new(c.x + 5.0, c.y - 3.5),
                    Pos2::new(c.x + 6.5, c.y + 5.5),
                    Pos2::new(c.x - 6.5, c.y + 4.5),
                ];
                for i in 0..4 {
                    pp.line_segment([q[i], q[(i + 1) % 4]], Stroke::new(1.3, fg));
                }
                if presp
                    .on_hover_text("Perspective quad (\\frx/\\fry/\\frz/\\fax/\\fscx/\\fscy/\\org)")
                    .clicked()
                {
                    state.set_active_tool(ActiveVisualTool::Perspective);
                }
            }
            if visual_atlas_button(
                ui,
                atlas_id,
                7,
                state.show_visual_help,
                palette,
                ppp,
                "Toggle visual typesetting tool help",
            ) {
                state.show_visual_help = !state.show_visual_help;
                action = Some(VideoPanelAction::ShowVisualHelp);
            }
        });

        // Main true-colour video canvas filling the panel cleanly at aspect ratio.
        let (rect, resp) =
            ui.allocate_exact_size(Vec2::new(canvas_w, canvas_h), Sense::click_and_drag());
        let (vw, vh) = state.display_video_dims();
        let (draw_w, draw_h) = if state.zoom_mode == ZoomMode::Fit {
            let video_aspect = state.effective_display_aspect();
            let box_aspect = rect.width() / rect.height().max(1.0);
            if box_aspect > video_aspect {
                (rect.height() * video_aspect, rect.height())
            } else {
                (rect.width(), rect.width() / video_aspect)
            }
        } else {
            state.fixed_zoom_draw_size()
        };
        let pan = Vec2::new(
            if state.display.pan.x.is_finite() {
                state.display.pan.x as f32
            } else {
                0.0
            },
            if state.display.pan.y.is_finite() {
                state.display.pan.y as f32
            } else {
                0.0
            },
        );
        let video_rect = Rect::from_center_size(rect.center() + pan, Vec2::new(draw_w, draw_h));
        state.last_canvas_rect = rect;
        state.last_video_rect = video_rect;

        // Mouse wheel on hovered video canvas: Ctrl+wheel zooms, plain wheel steps frames.
        if resp.hovered() {
            let (scroll_y, ctrl) = ui.ctx().input(|i| {
                (
                    i.smooth_scroll_delta.y,
                    i.modifiers.ctrl || i.modifiers.command,
                )
            });
            if scroll_y.abs() > 0.5 {
                if ctrl {
                    state.zoom_tenths = step_zoom_preset(state.zoom_tenths, scroll_y > 0.0);
                    state.zoom_mode = ZoomMode::Fixed;
                } else if total > 1 {
                    let delta = if scroll_y > 0.0 { -1i32 } else { 1i32 };
                    let target = if delta < 0 {
                        frame.saturating_sub(delta.unsigned_abs())
                    } else {
                        frame.saturating_add(delta.unsigned_abs()).min(total - 1)
                    };
                    pb.scrub_to_frame(target);
                    action = Some(VideoPanelAction::StepFrame(delta));
                }
            }
        }

        // Upload RGBA frame texture ONLY when `(frame, revision)` changes.
        let rev = supplier.frame_revision(frame);
        let native = supplier.frame_texture(frame);
        if native.is_some() {
            state.texture = None;
            state.uploaded_key = None;
        }
        if native.is_none()
            && state.uploaded_key != Some((frame, rev))
            && let Some(img) = prepare_frame_image(supplier, frame)
        {
            let _trace = perf_metrics::frame_trace::span("ui.rgba_upload");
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

        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 0.0, rgba(palette.audio_bg));
        if let Some(id) = native.or_else(|| state.texture.as_ref().map(egui::TextureHandle::id)) {
            paint_video_texture(&painter, id, video_rect, &state.display);
        }

        if let Some(ov_act) = overlay::handle_video_canvas_interaction(ui, &resp, video_rect, state)
        {
            action = Some(ov_act);
        }

        paint_visual_overlay(&painter, video_rect, vw, vh, state, palette, ppp);
    });

    // Sub-toolbar for Drag / RectClip / VectorClip modes.
    overlay::show_tool_sub_toolbar(ui, state, catalog);

    // Row 1 below video: seek track + keyframe ticks + vertical handle thumb.
    let seek_w = (ui.available_width() - 4.0).max(80.0);
    let (seek_rect, seek_resp) =
        ui.allocate_exact_size(Vec2::new(seek_w, 16.0), Sense::click_and_drag());
    seek_resp
        .widget_info(|| WidgetInfo::slider(ui.is_enabled(), f64::from(frame), "Video seek bar"));
    let sp = ui.painter_at(seek_rect);
    let track_rect = Rect::from_min_max(
        Pos2::new(seek_rect.left() + 2.0, seek_rect.center().y - 3.5),
        Pos2::new(seek_rect.right() - 2.0, seek_rect.center().y + 3.5),
    );
    sp.rect_filled(track_rect, 0.5, rgba(palette.grid_bg));
    sp.rect_stroke(
        track_rect,
        0.5,
        Stroke::new(1.0, rgba(palette.border)),
        egui::StrokeKind::Inside,
    );

    // Draw keyframe tick marks across the seek track (external loaded keyframes take
    // precedence via `pb.keyframes()`, falling back to `supplier.keyframes()`).
    let max_f = total.saturating_sub(1).max(1);
    let tick_stroke = one_px_stroke(palette.audio_keyframe, ppp);
    let pb_kfs = pb.keyframes();
    let kfs_slice: Option<&[u32]> = if pb_kfs.is_empty() {
        supplier.keyframes()
    } else {
        Some(pb_kfs)
    };
    if let Some(kfs) = kfs_slice {
        let step = (kfs.len() / 320).max(1);
        for &kf_f in kfs.iter().step_by(step) {
            if kf_f < total {
                let frac = (kf_f as f32) / (max_f as f32);
                let tx = snap_px(track_rect.left() + frac * track_rect.width(), ppp);
                sp.line_segment(
                    [
                        Pos2::new(tx, track_rect.top() + 1.0),
                        Pos2::new(tx, track_rect.bottom() - 1.0),
                    ],
                    tick_stroke,
                );
            }
        }
    } else {
        let kf_stride = (total / 160).max(1);
        let mut kf_f = 0u32;
        while kf_f < total {
            if supplier.is_keyframe(kf_f) {
                let frac = (kf_f as f32) / (max_f as f32);
                let tx = snap_px(track_rect.left() + frac * track_rect.width(), ppp);
                sp.line_segment(
                    [
                        Pos2::new(tx, track_rect.top() + 1.0),
                        Pos2::new(tx, track_rect.bottom() - 1.0),
                    ],
                    tick_stroke,
                );
            }
            kf_f = kf_f.saturating_add(kf_stride);
        }
    }

    // Small vertical handle thumb (matching Aegisub).
    let cur_frac = (frame as f32 / max_f as f32).clamp(0.0, 1.0);
    let thumb_x = snap_px(track_rect.left() + cur_frac * track_rect.width(), ppp);
    let thumb_r = Rect::from_center_size(
        Pos2::new(thumb_x, seek_rect.center().y),
        Vec2::new(6.0, 14.0),
    );
    sp.rect_filled(thumb_r, 1.0, rgba(palette.text_secondary));
    sp.rect_stroke(
        thumb_r,
        1.0,
        Stroke::new(1.0, rgba(palette.text_primary)),
        egui::StrokeKind::Inside,
    );
    let max_valid_frame = raw_total.saturating_sub(1);
    if raw_total > 0
        && (seek_resp.clicked() || seek_resp.dragged())
        && let Some(pos) = seek_resp.interact_pointer_pos()
    {
        let frac = ((pos.x - track_rect.left()) / track_rect.width().max(1.0)).clamp(0.0, 1.0);
        #[allow(clippy::cast_sign_loss)]
        let target = ((frac * (max_valid_frame as f32)).round() as u32).min(max_valid_frame);
        pb.scrub_to_frame(target);
        action = Some(VideoPanelAction::SeekFrame(target));
    }

    // Row 2 below seek bar (Aegisub exact order):
    // Play | Play line | Pause | AUTO | stretched time & offset | optional speed badge | zoom.
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 2.0;

        if playback_atlas_button(ui, atlas_id, SLOT_PLAY, false, palette, ppp, "Play video") {
            pb.toggle_play(clock);
            action = Some(VideoPanelAction::PlayToggle);
        }
        if playback_atlas_button(
            ui,
            atlas_id,
            SLOT_PLAY_LINE,
            false,
            palette,
            ppp,
            "Play current line",
        ) {
            action = Some(VideoPanelAction::PlayLine);
        }
        if playback_atlas_button(
            ui,
            atlas_id,
            SLOT_PAUSE,
            false,
            palette,
            ppp,
            "Pause / Stop video",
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
        if playback_atlas_button(
            ui,
            atlas_id,
            auto_slot,
            state.auto_scroll_video,
            palette,
            ppp,
            "Auto-seek video to active line",
        ) {
            state.auto_scroll_video = !state.auto_scroll_video;
        }

        let speed_w = 52.0;
        let second_sub_w = if state.second_sub_switch_visible {
            40.0
        } else {
            0.0
        };
        let zoom_w = 58.0;
        // Keep time and offset readouts compact (time ~124px, offset ~114px) on wide panels
        // and shrink proportionally on very narrow panes so Speed & Zoom never get clipped.
        let avail_boxes = (ui.available_width() - zoom_w - speed_w - second_sub_w - 16.0).max(88.0);
        let (time_w, offset_w, trailing_gap) = if avail_boxes >= 244.0 {
            let tw = 124.0_f32;
            let ow = 114.0_f32;
            (tw, ow, (avail_boxes - tw - ow).max(0.0))
        } else {
            let tw = (avail_boxes * 0.52).max(44.0);
            (tw, (avail_boxes - tw).max(44.0), 0.0)
        };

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
        let time_box_focused = ui.ctx().memory(|m| m.has_focus(time_box_id));
        if state.last_readout_key != Some(rkey) {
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
        let tf_resp = ui.add_enabled(
            can_seek,
            egui::TextEdit::singleline(&mut state.frame_time_buf)
                .id(time_box_id)
                .font(FontId::proportional(11.0))
                .desired_width(time_w),
        );
        tf_resp
            .widget_info(|| WidgetInfo::labeled(Role::TextInput, can_seek, "Video time and frame"));
        let tf_resp = if state.is_approximate() {
            tf_resp.on_hover_text(
                catalog
                    .get("status-video-approximate")
                    .unwrap_or("status-video-approximate"),
            )
        } else {
            tf_resp
        };
        let enter_pressed = ui.input(|i| i.key_pressed(egui::Key::Enter));
        if can_seek && enter_pressed && (tf_resp.lost_focus() || tf_resp.has_focus()) {
            if let Some(target_f) = parse_video_seek_input(&state.frame_time_buf, frame, pb, total)
            {
                pb.scrub_to_frame(target_f);
                action = Some(VideoPanelAction::SeekFrame(target_f));
            }
            state.last_readout_key = None;
        } else if tf_resp.lost_focus() {
            state.last_readout_key = None;
        }

        ui.add_enabled(
            false,
            egui::TextEdit::singleline(&mut state.offset_buf)
                .font(FontId::proportional(11.0))
                .desired_width(offset_w),
        )
        .on_hover_text("Offset from active line start / end")
        .widget_info(|| {
            WidgetInfo::labeled(
                Role::TextInput,
                false,
                "Offset from active line start / end",
            )
        });

        if trailing_gap > 0.0 {
            ui.add_space(trailing_gap);
        }

        if state.second_sub_switch_visible {
            let active = state.show_second_sub_on_video;
            let label = if active { "2nd" } else { "Main" };
            let bg = if active {
                rgba(palette.selection_bg)
            } else {
                rgba(palette.toolbar_bg)
            };
            let border_col = if active {
                rgba(palette.focus_ring)
            } else {
                rgba(palette.border)
            };
            let text_col = if active {
                rgba(palette.selection_text)
            } else {
                rgba(palette.text_primary)
            };
            let btn = egui::Button::new(RichText::new(label).size(10.5).color(text_col))
                .fill(bg)
                .stroke(Stroke::new(1.0, border_col))
                .min_size(Vec2::new(second_sub_w - 4.0, 18.0));
            if ui
                .add(btn)
                .on_hover_text("Switch video subtitle preview (Main / 2nd)")
                .clicked()
            {
                let next = !state.show_second_sub_on_video;
                state.show_second_sub_on_video = next;
                action = Some(VideoPanelAction::SetSecondSubVideo(next));
            }
        }

        let speed_text = format_speed_combo(state.playback_speed, &mut state.speed_buf);
        let speed_combo = egui::ComboBox::from_id_salt("video_playback_speed_combo")
            .width(speed_w)
            .selected_text(RichText::new(speed_text).small())
            .show_ui(ui, |ui| {
                for &(spd, lbl) in PLAYBACK_SPEED_PRESETS {
                    let selected =
                        (playback::snap_playback_speed(state.playback_speed) - spd).abs() < 1e-4;
                    if ui.selectable_label(selected, lbl).clicked() {
                        state.playback_speed = spd;
                        action = Some(VideoPanelAction::SetPlaybackSpeed(spd));
                    }
                }
            });
        if ui.ctx().has_accesskit_node(egui::accesskit_root_id()) {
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

        let zoom_text = if state.zoom_mode == ZoomMode::Fit {
            std::borrow::Cow::Borrowed("Fit")
        } else {
            format_zoom_tenths(state.zoom_tenths)
        };
        egui::ComboBox::from_id_salt("video_zoom_combo")
            .width(zoom_w)
            .selected_text(RichText::new(zoom_text).small())
            .show_ui(ui, |ui| {
                if ui
                    .selectable_label(state.zoom_mode == ZoomMode::Fit, "Fit")
                    .clicked()
                {
                    state.zoom_mode = ZoomMode::Fit;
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
    });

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
        assert!(prepare_frame_image(&short, 0).is_none());

        let zero_dim = BadRgbaSupplier {
            width: 0,
            height: 36,
            rgba: Vec::new(),
            total: 1,
        };
        assert!(prepare_frame_image(&zero_dim, 0).is_none());

        let valid = BadRgbaSupplier {
            width: 4,
            height: 2,
            rgba: vec![255u8; 4 * 2 * 4],
            total: 1,
        };
        assert!(prepare_frame_image(&valid, 0).is_some());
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
    fn zoom_presets_capped_at_100_percent_and_playback_speed_combo_emits_action() {
        use egui_kittest::kittest::Queryable as _;
        use std::cell::RefCell;
        use std::rc::Rc;

        assert_eq!(zoom_presets_tenths(), &[125, 250, 375, 500, 750, 1000]);
        assert_eq!(step_zoom_preset(1000, true), 1000);
        assert_eq!(step_zoom_preset(750, true), 1000);
        assert!(zoom_label_static(1500).is_none());
        assert!(zoom_label_static(2000).is_none());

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
        let g1 = std::sync::Arc::clone(&state.crosshair_galley.as_ref().expect("galley 1").5);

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
        let g2 = &state.crosshair_galley.as_ref().expect("galley 2").5;
        assert!(
            std::sync::Arc::ptr_eq(&g1, g2),
            "crosshair label Galley Arc must be reused when cursor coordinate is unchanged"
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
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0));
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
        let diff = state.last_video_rect.center() - state.last_canvas_rect.center();
        assert!(
            (diff.x - 25.0).abs() < 0.5 && (diff.y + 15.0).abs() < 0.5,
            "expected pan (25, -15) reflected in last_video_rect, got {diff:?}"
        );
    }
}
