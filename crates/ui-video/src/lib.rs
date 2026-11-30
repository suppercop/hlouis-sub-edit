//! Video preview panel + visual typesetting overlays (`egui 0.37`) built on [`video_geometry`],
//! [`visual_tools`], [`playback`], [`theme::Palette`], and [`i18n_catalog`].
//!
//! Mirrors Aegisub 3.2.2 / 3.5.1 `src/video_display.cpp` & `src/video_box.cpp`:
//! - Left column: 8 coloured 16×16 visual tool icons (Standard, Drag, Rotate Z, Rotate X/Y,
//!   Scale, Rect Clip, Vector Clip, plus `?` Help at the bottom) with pressed frame on selection.
//! - True-colour video frame filling the panel cleanly without oversized black margins.
//! - Dense seek bar with black keyframe tick marks and a crisp small slider thumb.
//! - Classic Aegisub playback row: Play, Play line (`[▶]`), Pause/Stop, `AUTO` scroll toggle,
//!   time/frame box (`0:05:13.897 - 7526`), offset box (`+3607ms; -23ms`), and Zoom combo
//!   (`37.5%`, `50%`, `75%`, `100%`, `150%`, `200%`).

#![forbid(unsafe_code)]
#![allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use egui::{
    Color32, ColorImage, FontId, Pos2, Rect, RichText, Sense, Stroke, TextureHandle, TextureId,
    TextureOptions, Ui, Vec2,
};
use i18n_catalog::Catalog;
use playback::{Clock, PlaybackController};
use std::fmt::Write as _;
use theme::Palette;
use ui_theme::icon_atlas::{IconAtlasBuilder, slot_uv};
use ui_theme::{rgba, snap_px};
pub use video_geometry::AspectRatioMode;
use video_geometry::VideoDisplayState;
pub mod overlay;

pub use overlay::{
    OverlayMoveTarget, VisualOverlayEvent, VisualOverlayState, drag_vector_clip_vertex_step,
};
pub use visual_tools::vector_clip::{VectorClipMode, VectorClipPath};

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
    Some(std::sync::Arc::new(ColorImage::from_rgba_unmultiplied(
        [raw.width as usize, raw.height as usize],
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoPanelAction {
    PlayToggle,
    PlayLine,
    Stop,
    StepFrame(i32),
    SeekFrame(u32),
    SeekKeyframe(bool),
    VisualOverlayEdited,
    ShowVisualHelp,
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
pub struct VideoPanelState {
    pub display: VideoDisplayState,
    pub active_tool: ActiveVisualTool,
    pub vclip_mode: VectorClipMode,
    pub vclip_path: VectorClipPath,
    pub rect_clip: [f64; 4],
    pub drag_pos: [f64; 2],
    pub rotate_z_deg: f64,
    pub rotate_xy_deg: [f64; 2],
    pub scale_pct: [f64; 2],
    pub perspective_quad: [[f64; 2]; 4],
    pub perspective_ref_half: [f64; 2],
    pub dragging_vertex: Option<usize>,
    pub show_overscan: bool,
    pub auto_scroll_video: bool,
    pub show_visual_help: bool,
    /// When `true`, scales video proportionally to fill the panel canvas; when `false`, uses
    /// [`Self::zoom_tenths`] directly.
    pub zoom_mode: ZoomMode,
    /// Zoom percentage × 10 (e.g. `375` = `37.5%`, `500` = `50%`, `1000` = `100%`).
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
    // Reusable scratch buffer for drawing 500+ vector clip segments without allocating.
    // Cached 13-slot icon atlas (0 per-frame allocations / tessellation).
    icon_atlas: Option<TextureHandle>,
    icon_atlas_key: Option<(u32, bool)>,
    poly_scratch: Vec<Pos2>,
    frame_time_buf: String,
    offset_buf: String,
    last_readout_key: Option<(i64, u32, i64, i64, bool)>,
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
            rotate_z_deg: 0.0,
            rotate_xy_deg: [0.0, 0.0],
            scale_pct: [100.0, 100.0],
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
            poly_scratch: Vec::with_capacity(1024),
            frame_time_buf: String::with_capacity(32),
            offset_buf: String::with_capacity(32),
            last_readout_key: None,
        }
    }

    /// Sets the sample aspect ratio of the stream (`num:den`, e.g. `32:27` for NTSC 4:3
    /// anamorphic DVD); invalid values mean square pixels.
    pub fn set_sar(&mut self, num: u32, den: u32) {
        let (n, d) = if num == 0 || den == 0 {
            (1.0, 1.0)
        } else {
            (num as f32, den as f32)
        };
        self.display_aspect =
            (self.display.video_w.max(1.0) as f32 * n) / (self.display.video_h.max(1.0) as f32 * d);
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
        let sx = video_rect.left() + (vx as f32 / video_w.max(1.0)) * video_rect.width();
        let sy = video_rect.top() + (vy as f32 / video_h.max(1.0)) * video_rect.height();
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
        let vx =
            f64::from((p.x - video_rect.left()) / video_rect.width().max(1.0)) * f64::from(video_w);
        let vy =
            f64::from((p.y - video_rect.top()) / video_rect.height().max(1.0)) * f64::from(video_h);
        visual_tools::Vec2::new(vx, vy)
    }
}

const VISUAL_ICON_SLOTS: usize = 13;
const SLOT_PLAY: usize = 8;
const SLOT_PLAY_LINE: usize = 9;
const SLOT_PAUSE: usize = 10;
const SLOT_AUTO_ON: usize = 11;
const SLOT_AUTO_OFF: usize = 12;

fn is_light_palette(pal: &Palette) -> bool {
    u16::from(pal.grid_bg.r) + u16::from(pal.grid_bg.g) + u16::from(pal.grid_bg.b) > 384
}

fn paint_visual_tool_icons(atlas: &mut IconAtlasBuilder, is_light: bool) {
    let blue = if is_light {
        Color32::from_rgb(38, 114, 206)
    } else {
        Color32::from_rgb(104, 168, 236)
    };
    let blue_soft = Color32::from_rgba_unmultiplied(blue.r(), blue.g(), blue.b(), 72);
    let red = if is_light {
        Color32::from_rgb(206, 68, 68)
    } else {
        Color32::from_rgb(228, 112, 112)
    };
    let green = if is_light {
        Color32::from_rgb(42, 156, 88)
    } else {
        Color32::from_rgb(98, 196, 134)
    };
    let amber = if is_light {
        Color32::from_rgb(206, 132, 32)
    } else {
        Color32::from_rgb(228, 168, 78)
    };
    let purple = if is_light {
        Color32::from_rgb(138, 76, 194)
    } else {
        Color32::from_rgb(176, 130, 224)
    };
    let purple_soft = Color32::from_rgba_unmultiplied(purple.r(), purple.g(), purple.b(), 64);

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
        let white = Color32::WHITE;
        s.arc(8.0, 6.1, 2.2, 2.0, -2.7, 0.9, 1.6, white);
        s.line(9.2, 7.6, 8.0, 9.2, 1.6, white);
        s.fill_circle(8.0, 11.7, 1.1, white);
    }
}

fn paint_playback_icons(atlas: &mut IconAtlasBuilder, is_light: bool) {
    let fg = if is_light {
        Color32::from_rgb(38, 42, 50)
    } else {
        Color32::from_rgb(218, 224, 232)
    };
    let muted = if is_light {
        Color32::from_rgb(112, 118, 128)
    } else {
        Color32::from_rgb(142, 148, 160)
    };
    let red = if is_light {
        Color32::from_rgb(196, 56, 56)
    } else {
        Color32::from_rgb(226, 108, 108)
    };
    let blue = if is_light {
        Color32::from_rgb(38, 114, 206)
    } else {
        Color32::from_rgb(104, 168, 236)
    };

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
    is_light: bool,
) -> TextureId {
    let key = (ppp.to_bits(), is_light);
    if state.icon_atlas_key == Some(key)
        && let Some(ref tex) = state.icon_atlas
    {
        return tex.id();
    }

    #[allow(clippy::cast_sign_loss)]
    let slot_px = (16.0 * ppp.max(1.0)).round().clamp(16.0, 48.0) as usize;
    let mut atlas = IconAtlasBuilder::new(VISUAL_ICON_SLOTS, slot_px);
    paint_visual_tool_icons(&mut atlas, is_light);
    paint_playback_icons(&mut atlas, is_light);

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
    let p = ui.painter();
    let is_light = is_light_palette(pal);
    let bg = if selected {
        if is_light {
            Color32::from_rgb(206, 228, 250)
        } else {
            rgba(pal.selection_bg)
        }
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
    let p = ui.painter();
    if active {
        let tint = if is_light_palette(pal) {
            Color32::from_rgb(208, 228, 248)
        } else {
            rgba(pal.selection_bg)
        };
        p.rect_filled(rect, 2.0, tint);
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

/// Paints the active visual tool overlay onto `painter` inside `video_rect` (0 allocations in
/// steady state; `< 0.3 ms` even for a 500-point vector clip).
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
        250 => Some("25%"),
        375 => Some("37.5%"),
        500 => Some("50%"),
        750 => Some("75%"),
        1000 => Some("100%"),
        1500 => Some("150%"),
        2000 => Some("200%"),
        _ => None,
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

/// Renders the complete Aegisub 3.5.1 video panel:
/// - 8 coloured visual tool icons on the left (7 tools + `?` help) with pressed frame
/// - Full-fill true-colour video canvas (minimal letterboxing)
/// - Dense seek bar with black keyframe tick marks and crisp small slider thumb
/// - Classic Aegisub playback row: Play, Play line (`[▶]`), Pause/Stop, `AUTO`, time-frame box,
///   offset box, and Zoom combo.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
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
    let total = supplier.total_frames().max(1);

    let _ = overlay::handle_visual_tool_hotkeys(ui, state);
    let extra_vclip_h = if matches!(
        state.active_tool,
        ActiveVisualTool::Drag | ActiveVisualTool::RectClip | ActiveVisualTool::VectorClip
    ) {
        22.0
    } else {
        0.0
    };
    let bottom_bars_h = 44.0 + extra_vclip_h;
    let canvas_h = (ui.available_height() - bottom_bars_h).max(72.0);
    let canvas_w = (ui.available_width() - 28.0).max(120.0);

    let is_light = is_light_palette(palette);
    let atlas_id = ensure_visual_icon_atlas(ui.ctx(), state, ppp, is_light);

    ui.horizontal(|ui| {
        // Left vertical visual tool toolbar: 8 cached duotone entries (7 tools + `?` help).
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            for (slot, tool, tip) in [
                (0usize, ActiveVisualTool::Cross, "Standard mode"),
                (1, ActiveVisualTool::Drag, "Drag subtitles (\\pos)"),
                (2, ActiveVisualTool::RotateZ, "Rotate on Z axis (\\frz)"),
                (
                    3,
                    ActiveVisualTool::RotateXY,
                    "Rotate on X/Y axes (\\frx/\\fry)",
                ),
                (
                    4,
                    ActiveVisualTool::Scale,
                    "Scale subtitles (\\fscx/\\fscy)",
                ),
                (5, ActiveVisualTool::RectClip, "Rectangular clip (\\clip)"),
                (6, ActiveVisualTool::VectorClip, "Vector clip (\\clip)"),
            ] {
                if visual_atlas_button(
                    ui,
                    atlas_id,
                    slot,
                    state.active_tool == tool,
                    palette,
                    ppp,
                    tip,
                ) {
                    state.active_tool = tool;
                }
            }
            {
                let active = state.active_tool == ActiveVisualTool::Perspective;
                let (pr, presp) = ui.allocate_exact_size(Vec2::splat(22.0), Sense::click());
                let pp = ui.painter();
                let bg = if active {
                    rgba(palette.grid_active_bg)
                } else if presp.hovered() {
                    rgba(palette.grid_selected_bg)
                } else {
                    rgba(palette.toolbar_bg)
                };
                pp.rect_filled(pr, 2.0, bg);
                pp.rect_stroke(
                    pr,
                    2.0,
                    Stroke::new(1.0, rgba(palette.border)),
                    egui::StrokeKind::Inside,
                );
                let fg = if active {
                    Color32::WHITE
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
                    state.active_tool = ActiveVisualTool::Perspective;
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
        let vw = state.display.video_w.max(1.0) as f32;
        let vh = state.display.video_h.max(1.0) as f32;
        let video_aspect = if state.display_aspect.is_finite() && state.display_aspect > 0.0 {
            state.display_aspect
        } else {
            vw / vh
        };
        let box_aspect = rect.width() / rect.height().max(1.0);
        let (draw_w, draw_h) = if state.zoom_mode == ZoomMode::Fit {
            if box_aspect > video_aspect {
                (rect.height() * video_aspect, rect.height())
            } else {
                (rect.width(), rect.width() / video_aspect)
            }
        } else {
            let scale = (f32::from(state.zoom_tenths.max(250)) / 1000.0).max(0.25);
            (vh * scale * video_aspect, vh * scale)
        };
        let video_rect = Rect::from_center_size(rect.center(), Vec2::new(draw_w, draw_h));
        state.last_canvas_rect = rect;
        state.last_video_rect = video_rect;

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
        painter.rect_filled(rect, 0.0, Color32::from_rgb(18, 20, 26));
        if let Some(id) = native.or_else(|| state.texture.as_ref().map(egui::TextureHandle::id)) {
            painter.image(
                id,
                video_rect,
                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                Color32::WHITE,
            );
        }

        if let Some(ov_act) = overlay::handle_video_canvas_interaction(ui, &resp, video_rect, state)
        {
            action = Some(ov_act);
        }

        paint_visual_overlay(&painter, video_rect, vw, vh, state, palette, ppp);
    });

    // Sub-toolbar for Drag / RectClip / VectorClip modes.
    overlay::show_tool_sub_toolbar(ui, state);

    // Row 1 below video: light track + dense black keyframe ticks + dark grey vertical handle.
    let seek_w = (ui.available_width() - 4.0).max(80.0);
    let (seek_rect, seek_resp) =
        ui.allocate_exact_size(Vec2::new(seek_w, 16.0), Sense::click_and_drag());
    let sp = ui.painter_at(seek_rect);
    let track_rect = Rect::from_min_max(
        Pos2::new(seek_rect.left() + 2.0, seek_rect.center().y - 3.5),
        Pos2::new(seek_rect.right() - 2.0, seek_rect.center().y + 3.5),
    );
    let track_fill = if is_light {
        Color32::from_rgb(242, 242, 244)
    } else {
        rgba(palette.grid_bg)
    };
    sp.rect_filled(track_rect, 0.5, track_fill);
    sp.rect_stroke(
        track_rect,
        0.5,
        Stroke::new(1.0, rgba(palette.border)),
        egui::StrokeKind::Inside,
    );

    // Draw purple keyframe tick marks across the seek track (external loaded keyframes take
    // precedence via `pb.keyframes()`, falling back to `supplier.keyframes()`).
    let max_f = total.saturating_sub(1).max(1);
    let tick_col = if is_light {
        Color32::from_rgb(176, 48, 214)
    } else {
        Color32::from_rgb(208, 108, 245)
    };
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
                    Stroke::new(1.0 / ppp.max(0.5), tick_col),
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
                    Stroke::new(1.0 / ppp.max(0.5), tick_col),
                );
            }
            kf_f = kf_f.saturating_add(kf_stride);
        }
    }

    // Small dark grey vertical handle thumb (matching Aegisub).
    let cur_frac = (frame as f32 / max_f as f32).clamp(0.0, 1.0);
    let thumb_x = snap_px(track_rect.left() + cur_frac * track_rect.width(), ppp);
    let thumb_r = Rect::from_center_size(
        Pos2::new(thumb_x, seek_rect.center().y),
        Vec2::new(6.0, 14.0),
    );
    let thumb_fill = if is_light {
        Color32::from_rgb(86, 90, 98)
    } else {
        Color32::from_rgb(138, 144, 156)
    };
    let thumb_bd = if is_light {
        Color32::from_rgb(44, 48, 54)
    } else {
        Color32::from_rgb(76, 82, 92)
    };
    sp.rect_filled(thumb_r, 1.0, thumb_fill);
    sp.rect_stroke(
        thumb_r,
        1.0,
        Stroke::new(1.0, thumb_bd),
        egui::StrokeKind::Inside,
    );
    if (seek_resp.clicked() || seek_resp.dragged())
        && let Some(pos) = seek_resp.interact_pointer_pos()
    {
        let frac = ((pos.x - track_rect.left()) / track_rect.width().max(1.0)).clamp(0.0, 1.0);
        #[allow(clippy::cast_sign_loss)]
        let target = (frac * (max_f as f32)).round() as u32;
        pb.scrub_to_frame(target);
        action = Some(VideoPanelAction::SeekFrame(target));
    }

    // Row 2 below seek bar (Aegisub exact order):
    // Plain Play | Play line | Pause icons | AUTO icon toggle | stretched time & offset | zoom.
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

        // Time box and offset box stretch to share the remaining row width; zoom stays at right.
        let zoom_w = 58.0;
        let boxes_w = (ui.available_width() - zoom_w - 14.0).max(96.0);
        let time_w = (boxes_w * 0.52).max(48.0);
        let offset_w = (boxes_w - time_w).max(48.0);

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

            let from_start = cur_ms - state.active_line_start_ms;
            let to_end = cur_ms - state.active_line_end_ms;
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
        .on_hover_text("Offset from active line start / end");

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
                for z in [250u16, 375, 500, 750, 1000, 1500, 2000] {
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
    let max_f = total_frames.saturating_sub(1);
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
    if parts.next().is_some() {
        return None;
    }
    let (sec_str, frac_str) = sec_part.split_once('.').unwrap_or((sec_part, "0"));
    let sec: i64 = sec_str.parse().ok()?;
    if !frac_str.is_ascii() {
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
    fn parse_video_seek_input_handles_tilde_non_ascii_and_overflow() {
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let pb = PlaybackController::new(tc, 240, vec![0], PlaybackConfig::default());
        assert_eq!(
            parse_video_seek_input("0:00:00.000 - ~100", 0, &pb, 240),
            Some(100)
        );
        assert_eq!(parse_video_seek_input("0:00:01.éé", 0, &pb, 240), None);
        assert_eq!(parse_video_seek_input("0:00:01.aé", 0, &pb, 240), None);
        assert_eq!(
            parse_video_seek_input("9999999999999999:00:00.000", 0, &pb, 240),
            None
        );
    }
}
