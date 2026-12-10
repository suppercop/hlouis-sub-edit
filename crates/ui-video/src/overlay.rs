//! Interactive visual typesetting overlay state, coordinate transforms, input handling,
//! hotkeys, and painting for all 8 visual tools (`ui-video`).
//!
//! Zero heap allocations on the drag hot path: all scratch buffers (`vclip_tag_scratch`,
//! `freehand_scratch`) are pre-allocated and reused across frames.

use crate::{
    ActiveVisualTool, SLOT_SUB_CLEAR_T, SLOT_SUB_CLIP, SLOT_SUB_ICLIP, SLOT_SUB_MOVE, SLOT_SUB_POS,
    SLOT_SUB_T1, SLOT_SUB_T2, SLOT_VCLIP_BICUBIC, SLOT_VCLIP_CONVERT, SLOT_VCLIP_DRAG,
    SLOT_VCLIP_FREEHAND, SLOT_VCLIP_INSERT, SLOT_VCLIP_LINE, SLOT_VCLIP_REMOVE, SLOT_VCLIP_SMOOTH,
    VISUAL_ICON_SLOTS, VideoGuideMode, VideoPanelAction, VideoPanelState, with_alpha,
};
use egui::{
    Color32, FontId, Key, Mesh, Pos2, Rect, Response, Role, Sense, Shape, Stroke, TextureId, Ui,
    Vec2, WidgetInfo,
};
use i18n_catalog::Catalog;
use std::fmt::Write as _;
use theme::Palette;
use ui_theme::icon_atlas::slot_uv_inset;
use ui_theme::{
    paint_cyber_elevation_edges, paint_spring_pill, rgba, snap_px, snap_rect_px, spring_icon_rect,
    step_spring_button,
};
use video_geometry::{Rotation, VideoDisplayState};
use visual_tools::vector_clip::{
    VectorClipMode, VectorVertex, VectorVertexKind, visit_bspline_spans,
};
use visual_tools::{
    Modifiers, MoveTag, Vec2 as V2, compute_frxy_deg, compute_frz_deg, compute_scale_pct,
    constrain_perspective_corner_drag, constrained_delta, interpolate_move_pos,
    rotate_quad_around_center, solve_perspective_quad, solve_planar_homography,
};

#[inline]
pub(crate) fn rotate_z_screen_basis(
    overlay: &VisualOverlayState,
    display: &VideoDisplayState,
    video_rect: Rect,
) -> (Pos2, Vec2, Vec2) {
    let ox = overlay.origin_pos[0];
    let oy = overlay.origin_pos[1];
    let orig = overlay.script_to_screen_transformed(display, video_rect, ox, oy);
    let step = overlay.play_res_x.max(overlay.play_res_y).max(100.0) * 0.25;
    let dx = overlay.script_to_screen_transformed(display, video_rect, ox + step, oy) - orig;
    let dy = overlay.script_to_screen_transformed(display, video_rect, ox, oy + step) - orig;
    let ex = if dx.length_sq() > 1e-6 {
        dx.normalized()
    } else {
        Vec2::X
    };
    let ey = if dy.length_sq() > 1e-6 {
        dy.normalized()
    } else {
        Vec2::Y
    };
    (orig, ex, ey)
}

/// Precomputed 2D affine map from vector-clip coordinates directly to screen coordinates.
///
/// Subtitle rendering (`libass` + `paint_video_texture`) already outputs the video and subtitles
/// upright for `display.rotation` inside `video_rect`, so only `flip_h` / `flip_v` mirror axes
/// within `video_rect`.
#[derive(Clone, Copy)]
pub(crate) struct ClipToScreenAffine {
    ox: f32,
    oy: f32,
    sx: f32,
    sy: f32,
}

impl ClipToScreenAffine {
    #[inline]
    pub(crate) fn from_state(state: &VideoPanelState, video_rect: Rect) -> Self {
        let inv_clip_scale = 1.0 / state.vclip_path.coord_scale().max(1e-9);
        let rx = if state.overlay.play_res_x.is_finite() && state.overlay.play_res_x > 0.0 {
            state.overlay.play_res_x.max(1.0)
        } else {
            1.0
        };
        let ry = if state.overlay.play_res_y.is_finite() && state.overlay.play_res_y > 0.0 {
            state.overlay.play_res_y.max(1.0)
        } else {
            1.0
        };
        let scale_x = (inv_clip_scale / rx) as f32 * video_rect.width();
        let scale_y = (inv_clip_scale / ry) as f32 * video_rect.height();
        let (ox, sx) = if state.display.flip_h {
            (video_rect.right(), -scale_x)
        } else {
            (video_rect.left(), scale_x)
        };
        let (oy, sy) = if state.display.flip_v {
            (video_rect.bottom(), -scale_y)
        } else {
            (video_rect.top(), scale_y)
        };
        Self { ox, oy, sx, sy }
    }

    #[inline]
    pub(crate) fn map(self, pos: V2) -> Pos2 {
        Pos2::new(
            self.ox + (pos.x as f32) * self.sx,
            self.oy + (pos.y as f32) * self.sy,
        )
    }
}

/// Returns upright video pixel `(width, height)`, swapping coded dimensions under `Deg90`/`Deg270`.
#[inline]
fn upright_video_dims(display: &VideoDisplayState) -> (f64, f64) {
    let vw = if display.video_w.is_finite() && display.video_w > 0.0 {
        display.video_w.max(1.0)
    } else {
        1.0
    };
    let vh = if display.video_h.is_finite() && display.video_h > 0.0 {
        display.video_h.max(1.0)
    } else {
        1.0
    };
    match display.rotation {
        Rotation::Deg0 | Rotation::Deg180 => (vw, vh),
        Rotation::Deg90 | Rotation::Deg270 => (vh, vw),
    }
}

/// Projects an upright video-space `[vx, vy]` tracker corner directly into `video_rect` screen
/// coordinates (`0` extra rotation because frames & coordinates are already upright; only mirrors axes).
#[inline]
fn tracker_quad_to_screen(display: &VideoDisplayState, video_rect: Rect, pt: [f64; 2]) -> Pos2 {
    let (uw, uh) = upright_video_dims(display);
    let u = pt[0] / uw;
    let v = pt[1] / uh;
    let u = if display.flip_h { 1.0 - u } else { u };
    let v = if display.flip_v { 1.0 - v } else { v };
    Pos2::new(
        video_rect.left() + u as f32 * video_rect.width(),
        video_rect.top() + v as f32 * video_rect.height(),
    )
}

/// Maps screen `pos` inside `video_rect` back into upright video pixel coordinates `[vx, vy]`
/// (inverting only `flip_h`/`flip_v` without clamping).
#[inline]
fn screen_to_tracker_quad_unclamped(
    display: &VideoDisplayState,
    video_rect: Rect,
    pos: Pos2,
) -> [f64; 2] {
    let (uw, uh) = upright_video_dims(display);
    let u = f64::from((pos.x - video_rect.left()) / video_rect.width().max(1.0));
    let v = f64::from((pos.y - video_rect.top()) / video_rect.height().max(1.0));
    let u = if display.flip_h { 1.0 - u } else { u };
    let v = if display.flip_v { 1.0 - v } else { v };
    [u * uw, v * uh]
}

/// Which endpoint(s) of a `\move` tag are dragged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OverlayMoveTarget {
    Start,
    End,
    #[default]
    Both,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum OverlayRectHandle {
    #[default]
    None,
    Corner(usize),
    Body,
    NewRect,
}

/// Event emitted by the video overlay to be committed via `EditCommand` in `app-core`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum VisualOverlayEvent {
    /// Cross tool double-click sets `\pos(x,y)`.
    SetPos { x: f64, y: f64 },
    /// Drag gesture started (capture multi-line baselines).
    DragBegin { tool: ActiveVisualTool },
    /// Live drag delta for `\pos` or `\move`.
    DragPos {
        dx: f64,
        dy: f64,
        move_target: OverlayMoveTarget,
    },
    /// Toggle `\pos` <-> `\move` on active line(s).
    ToggleMoveMode,
    /// Set or clear `\move` timestamp endpoints `(t1, t2)` in line-relative milliseconds.
    SetMoveTimes { t1: Option<i64>, t2: Option<i64> },
    /// Live drag of `\org(x,y)` origin handle.
    SetOrigin { x: f64, y: f64 },
    /// Live Rotate Z angle (`\frz`).
    RotateZ { abs_deg: f64, delta_deg: f64 },
    /// Live Rotate X/Y angles (`\frx`, `\fry`).
    RotateXY {
        abs_x: f64,
        abs_y: f64,
        delta_x: f64,
        delta_y: f64,
    },
    /// Live Scale (`\fscx`, `\fscy`).
    Scale {
        scale_x: f64,
        scale_y: f64,
        ratio_x: f64,
        ratio_y: f64,
    },
    /// Live or discrete Rectangular `\clip` / `\iclip`.
    RectClip {
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        inverted: bool,
        discrete: bool,
    },
    /// Live vector clip drag frame (formatted tag resides in `overlay.vclip_tag_scratch`).
    VectorClipLive { inverted: bool },
    /// Discrete vector clip edit (line/bezier/convert/insert/remove/freehand/invert).
    VectorClipCommit { inverted: bool },
    /// Live perspective quad update (`[TL, TR, BR, BL]` in script coords).
    Perspective {
        quad: [[f64; 2]; 4],
        half_w: f64,
        half_h: f64,
    },
    /// Drag gesture stopped (flush single amend / finalize undo step).
    DragEnd { tool: ActiveVisualTool },
}

/// Overlay interaction state and pre-allocated drag buffers stored inside [`VideoPanelState`].
#[allow(clippy::struct_excessive_bools)]
pub struct VisualOverlayState {
    pub play_res_x: f64,
    pub play_res_y: f64,
    pub has_move: bool,
    pub move_p1: [f64; 2],
    pub move_p2: [f64; 2],
    pub move_t1: Option<i64>,
    pub move_t2: Option<i64>,
    pub origin_pos: [f64; 2],
    pub rot_z: f64,
    pub rot_x: f64,
    pub rot_y: f64,
    pub scale_x: f64,
    pub scale_y: f64,
    pub rect_clip_inverted: bool,
    pub vclip_inverted: bool,
    pub last_video_rect: Rect,
    pub hover_script_pos: Option<[f64; 2]>,
    pub pending_events: Vec<VisualOverlayEvent>,
    /// Set when `Esc` or a mid-drag mode switch aborts an active drag gesture and the document
    /// must be rolled back to its pre-drag baselines instead of committed via `DragEnd`.
    pub pending_drag_cancel: Option<ActiveVisualTool>,
    /// Reusable buffer holding the formatted `\clip(...)` / `\iclip(...)` vector tag.
    pub vclip_tag_scratch: String,

    pub(crate) drag_active: bool,
    pub(crate) drag_start_script: V2,
    pub(crate) drag_start_pos: [f64; 2],
    pub(crate) drag_start_move_p1: [f64; 2],
    pub(crate) drag_start_move_p2: [f64; 2],
    drag_move_target: OverlayMoveTarget,
    drag_origin_mode: bool,
    pub(crate) drag_start_origin: [f64; 2],
    pub(crate) drag_start_rot: [f64; 3],
    pub(crate) drag_start_scale: [f64; 2],
    drag_rect_handle: OverlayRectHandle,
    pub(crate) drag_start_rect: [f64; 4],
    drag_persp_corner: Option<usize>,
    drag_persp_ring: bool,
    drag_persp_start_angle: f64,
    pub(crate) drag_start_quad: [[f64; 2]; 4],
    pub(crate) drag_start_vclip_vertex: Option<(usize, V2)>,
    pub(crate) drag_start_vclip_opposite: Option<(usize, V2)>,
    pub(crate) tracker_drag_start_quad: Option<[[f64; 2]; 4]>,
    pub(crate) freehand_scratch: Vec<V2>,
    move_time_buf: String,
}

impl Default for VisualOverlayState {
    fn default() -> Self {
        Self::new(1920.0, 1080.0)
    }
}

impl VisualOverlayState {
    /// Creates an overlay state initialized for `play_res_x x play_res_y`.
    #[must_use]
    pub fn new(play_res_x: f64, play_res_y: f64) -> Self {
        let rx = if play_res_x.is_finite() && play_res_x > 0.0 {
            play_res_x.max(1.0)
        } else {
            1.0
        };
        let ry = if play_res_y.is_finite() && play_res_y > 0.0 {
            play_res_y.max(1.0)
        } else {
            1.0
        };
        Self {
            play_res_x: rx,
            play_res_y: ry,
            has_move: false,
            move_p1: [rx * 0.25, ry * 0.5],
            move_p2: [rx * 0.75, ry * 0.5],
            move_t1: None,
            move_t2: None,
            origin_pos: [rx * 0.5, ry * 0.5],
            rot_z: 0.0,
            rot_x: 0.0,
            rot_y: 0.0,
            scale_x: 100.0,
            scale_y: 100.0,
            rect_clip_inverted: false,
            vclip_inverted: false,
            last_video_rect: Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 360.0)),
            hover_script_pos: None,
            pending_events: Vec::with_capacity(16),
            pending_drag_cancel: None,
            vclip_tag_scratch: String::with_capacity(8192),
            drag_active: false,
            drag_start_script: V2::new(0.0, 0.0),
            drag_start_pos: [rx * 0.5, ry * 0.5],
            drag_start_move_p1: [rx * 0.25, ry * 0.5],
            drag_start_move_p2: [rx * 0.75, ry * 0.5],
            drag_move_target: OverlayMoveTarget::Both,
            drag_origin_mode: false,
            drag_start_origin: [rx * 0.5, ry * 0.5],
            drag_start_rot: [0.0; 3],
            drag_start_scale: [100.0, 100.0],
            drag_rect_handle: OverlayRectHandle::None,
            drag_start_rect: [0.0, 0.0, rx, ry],
            drag_persp_corner: None,
            drag_persp_ring: false,
            drag_persp_start_angle: 0.0,
            drag_start_quad: [
                [rx * 0.35, ry * 0.40],
                [rx * 0.65, ry * 0.40],
                [rx * 0.65, ry * 0.60],
                [rx * 0.35, ry * 0.60],
            ],
            drag_start_vclip_vertex: None,
            drag_start_vclip_opposite: None,
            tracker_drag_start_quad: None,
            freehand_scratch: Vec::with_capacity(256),
            move_time_buf: String::with_capacity(32),
        }
    }

    #[inline]
    pub(crate) fn safe_play_res(&self) -> (f64, f64) {
        let rx = if self.play_res_x.is_finite() && self.play_res_x > 0.0 {
            self.play_res_x.max(1.0)
        } else {
            1.0
        };
        let ry = if self.play_res_y.is_finite() && self.play_res_y > 0.0 {
            self.play_res_y.max(1.0)
        } else {
            1.0
        };
        (rx, ry)
    }

    /// Consumes any pending drag-cancel signal produced by `Esc` or mid-drag mode switches.
    #[must_use]
    pub fn take_drag_cancel(&mut self) -> Option<ActiveVisualTool> {
        self.pending_drag_cancel.take()
    }

    /// Returns `true` while a pointer drag gesture is actively in progress.
    #[inline]
    #[must_use]
    pub const fn is_dragging(&self) -> bool {
        self.drag_active
    }

    /// Cancels/finalizes an active drag gesture when switching tools mid-drag, emitting
    /// [`VisualOverlayEvent::DragEnd`] for `prev_tool` (skipped for freehand strokes which
    /// commit discretely and never emit `DragBegin`).
    pub(crate) fn end_active_drag(&mut self, prev_tool: ActiveVisualTool) {
        let was_freehand = !self.freehand_scratch.is_empty();
        self.drag_active = false;
        self.drag_origin_mode = false;
        self.drag_rect_handle = OverlayRectHandle::None;
        self.drag_persp_corner = None;
        self.drag_persp_ring = false;
        self.freehand_scratch.clear();
        if !was_freehand {
            self.pending_events
                .push(VisualOverlayEvent::DragEnd { tool: prev_tool });
        }
    }

    /// Aborts any active pointer drag on this overlay (e.g. when Undo/Redo or `Esc` fires
    /// mid-drag), clearing internal drag flags, scratch state, and queued events without
    /// emitting `DragEnd`.
    pub fn cancel_active_drag(&mut self) {
        self.drag_active = false;
        self.drag_origin_mode = false;
        self.drag_rect_handle = OverlayRectHandle::None;
        self.drag_persp_corner = None;
        self.drag_persp_ring = false;
        self.drag_start_vclip_vertex = None;
        self.drag_start_vclip_opposite = None;
        self.tracker_drag_start_quad = None;
        self.freehand_scratch.clear();
        self.pending_events.clear();
        self.pending_drag_cancel = None;
    }

    #[cfg(test)]
    pub(crate) fn set_drag_active_for_test(&mut self, active: bool) {
        self.drag_active = active;
    }

    #[cfg(test)]
    pub(crate) fn set_freehand_active_for_test(&mut self) {
        self.drag_active = true;
        self.freehand_scratch.push(V2::new(10.0, 10.0));
    }

    /// Maps script `(sx, sy)` into screen coordinates inside `video_rect` (0 allocations).
    #[inline]
    #[must_use]
    pub fn script_to_screen(&self, video_rect: Rect, sx: f64, sy: f64) -> Pos2 {
        let rx = if self.play_res_x.is_finite() && self.play_res_x > 0.0 {
            self.play_res_x.max(1.0)
        } else {
            1.0
        };
        let ry = if self.play_res_y.is_finite() && self.play_res_y > 0.0 {
            self.play_res_y.max(1.0)
        } else {
            1.0
        };
        let px = video_rect.left() + (sx / rx) as f32 * video_rect.width();
        let py = video_rect.top() + (sy / ry) as f32 * video_rect.height();
        Pos2::new(px, py)
    }

    /// Maps screen `pos` inside `video_rect` back to script coordinates (0 allocations).
    #[inline]
    #[must_use]
    pub fn screen_to_script(&self, video_rect: Rect, pos: Pos2) -> V2 {
        let rx = if self.play_res_x.is_finite() && self.play_res_x > 0.0 {
            self.play_res_x.max(1.0)
        } else {
            1.0
        };
        let ry = if self.play_res_y.is_finite() && self.play_res_y > 0.0 {
            self.play_res_y.max(1.0)
        } else {
            1.0
        };
        let sx = f64::from((pos.x - video_rect.left()) / video_rect.width().max(1.0)) * rx;
        let sy = f64::from((pos.y - video_rect.top()) / video_rect.height().max(1.0)) * ry;
        V2::new(sx, sy)
    }

    /// Maps script `(sx, sy)` into screen coordinates inside `video_rect`, applying any active
    /// horizontal/vertical flip from `display` (0 allocations).
    ///
    /// Subtitle frames are already rendered upright for `display.rotation` before
    /// `paint_video_texture` rotates the coded surface onto `video_rect`, so `display.rotation`
    /// must not be applied a second time here.
    #[inline]
    #[must_use]
    pub fn script_to_screen_transformed(
        &self,
        display: &VideoDisplayState,
        video_rect: Rect,
        sx: f64,
        sy: f64,
    ) -> Pos2 {
        if !display.flip_h && !display.flip_v {
            return self.script_to_screen(video_rect, sx, sy);
        }
        let rx = if self.play_res_x.is_finite() && self.play_res_x > 0.0 {
            self.play_res_x.max(1.0)
        } else {
            1.0
        };
        let ry = if self.play_res_y.is_finite() && self.play_res_y > 0.0 {
            self.play_res_y.max(1.0)
        } else {
            1.0
        };
        let u = sx / rx;
        let v = sy / ry;
        let u = if display.flip_h { 1.0 - u } else { u };
        let v = if display.flip_v { 1.0 - v } else { v };
        let px = video_rect.left() + u as f32 * video_rect.width();
        let py = video_rect.top() + v as f32 * video_rect.height();
        Pos2::new(px, py)
    }

    /// Maps screen `pos` inside `video_rect` back to script coordinates, inverting any active
    /// horizontal/vertical flip from `display` (0 allocations).
    #[inline]
    #[must_use]
    pub fn screen_to_script_transformed(
        &self,
        display: &VideoDisplayState,
        video_rect: Rect,
        pos: Pos2,
    ) -> V2 {
        if !display.flip_h && !display.flip_v {
            return self.screen_to_script(video_rect, pos);
        }
        let rx = if self.play_res_x.is_finite() && self.play_res_x > 0.0 {
            self.play_res_x.max(1.0)
        } else {
            1.0
        };
        let ry = if self.play_res_y.is_finite() && self.play_res_y > 0.0 {
            self.play_res_y.max(1.0)
        } else {
            1.0
        };
        let u = f64::from((pos.x - video_rect.left()) / video_rect.width().max(1.0));
        let v = f64::from((pos.y - video_rect.top()) / video_rect.height().max(1.0));
        let u = if display.flip_h { 1.0 - u } else { u };
        let v = if display.flip_v { 1.0 - v } else { v };
        V2::new(u * rx, v * ry)
    }
}

/// Handles visual tool keyboard shortcuts when the video panel is enabled and no modal/popup
/// or focused text input owns keyboard focus.
#[allow(clippy::too_many_lines)]
pub(crate) fn handle_visual_tool_hotkeys(ui: &Ui, state: &mut VideoPanelState) -> bool {
    if !ui.is_enabled()
        || egui::Popup::is_any_open(ui.ctx())
        || ui.ctx().egui_wants_keyboard_input()
        || ui.ctx().memory(|m| m.focused().is_some())
    {
        return false;
    }
    let mut handled = false;
    ui.ctx().input(|inp| {
        if inp.modifiers.shift
            && !inp.modifiers.ctrl
            && !inp.modifiers.alt
            && !inp.modifiers.command
            && inp.key_pressed(Key::I)
        {
            state.eyedropper_active = !state.eyedropper_active;
            handled = true;
            return;
        }
        if inp.modifiers.ctrl || inp.modifiers.alt || inp.modifiers.command || inp.modifiers.shift {
            return;
        }
        if inp.key_pressed(Key::Escape) {
            if state.tracker_drag_idx.is_some()
                || state.overlay.is_dragging()
                || state.dragging_vertex.is_some()
            {
                state.rollback_active_drag();
                handled = true;
            }
            return;
        }
        if inp.key_pressed(Key::G) {
            state.guide_mode = state.guide_mode.next();
            handled = true;
        } else if inp.key_pressed(Key::S) {
            state.set_active_tool(ActiveVisualTool::Cross);
            handled = true;
        } else if inp.key_pressed(Key::D) {
            state.set_active_tool(ActiveVisualTool::Drag);
            handled = true;
        } else if inp.key_pressed(Key::Z) {
            state.set_active_tool(ActiveVisualTool::RotateZ);
            handled = true;
        } else if inp.key_pressed(Key::X) {
            state.set_active_tool(ActiveVisualTool::RotateXY);
            handled = true;
        } else if inp.key_pressed(Key::F) {
            state.set_active_tool(ActiveVisualTool::Scale);
            handled = true;
        } else if inp.key_pressed(Key::C) {
            state.set_active_tool(ActiveVisualTool::RectClip);
            handled = true;
        } else if inp.key_pressed(Key::V) {
            state.set_active_tool(ActiveVisualTool::VectorClip);
            handled = true;
        } else if inp.key_pressed(Key::P) {
            state.set_active_tool(ActiveVisualTool::Perspective);
            handled = true;
        } else if inp.key_pressed(Key::I)
            && !matches!(
                state.active_tool,
                ActiveVisualTool::RectClip | ActiveVisualTool::VectorClip
            )
        {
            state.eyedropper_active = !state.eyedropper_active;
            handled = true;
        } else if state.active_tool == ActiveVisualTool::Drag && inp.key_pressed(Key::M) {
            state
                .overlay
                .pending_events
                .push(VisualOverlayEvent::ToggleMoveMode);
            handled = true;
        } else if state.active_tool == ActiveVisualTool::RectClip && inp.key_pressed(Key::I) {
            state.overlay.rect_clip_inverted = !state.overlay.rect_clip_inverted;
            let rc = state.rect_clip;
            state
                .overlay
                .pending_events
                .push(VisualOverlayEvent::RectClip {
                    x1: rc[0],
                    y1: rc[1],
                    x2: rc[2],
                    y2: rc[3],
                    inverted: state.overlay.rect_clip_inverted,
                    discrete: true,
                });
            handled = true;
        } else if state.active_tool == ActiveVisualTool::VectorClip {
            let prev_vclip = state.vclip_mode;
            if inp.key_pressed(Key::Num1) {
                state.vclip_mode = VectorClipMode::Drag;
                handled = true;
            } else if inp.key_pressed(Key::Num2) {
                state.vclip_mode = VectorClipMode::Line;
                handled = true;
            } else if inp.key_pressed(Key::Num3) {
                state.vclip_mode = VectorClipMode::Bicubic;
                handled = true;
            } else if inp.key_pressed(Key::Num4) {
                state.vclip_mode = VectorClipMode::Convert;
                handled = true;
            } else if inp.key_pressed(Key::Num5) {
                state.vclip_mode = VectorClipMode::Insert;
                handled = true;
            } else if inp.key_pressed(Key::Num6) {
                state.vclip_mode = VectorClipMode::Remove;
                handled = true;
            } else if inp.key_pressed(Key::Num7) {
                state.vclip_mode = VectorClipMode::Freehand;
                handled = true;
            } else if inp.key_pressed(Key::Num8) {
                state.vclip_mode = VectorClipMode::FreehandSmooth;
                handled = true;
            } else if inp.key_pressed(Key::I) {
                state.overlay.vclip_inverted = !state.overlay.vclip_inverted;
                state.vclip_path.inverted = state.overlay.vclip_inverted;
                state
                    .vclip_path
                    .write_tag_into(&mut state.overlay.vclip_tag_scratch);
                state
                    .overlay
                    .pending_events
                    .push(VisualOverlayEvent::VectorClipCommit {
                        inverted: state.overlay.vclip_inverted,
                    });
                handled = true;
            } else if (inp.key_pressed(Key::Delete) || inp.key_pressed(Key::Backspace))
                && let Some(sel) = state.vclip_selected_vertex
                && state.vclip_path.remove_vertex(sel)
            {
                let rem = state.vclip_path.vertices.len();
                state.vclip_selected_vertex = if rem == 0 {
                    None
                } else {
                    Some(sel.min(rem - 1))
                };
                state.vclip_path.inverted = state.overlay.vclip_inverted;
                state
                    .vclip_path
                    .write_tag_into(&mut state.overlay.vclip_tag_scratch);
                state
                    .overlay
                    .pending_events
                    .push(VisualOverlayEvent::VectorClipCommit {
                        inverted: state.overlay.vclip_inverted,
                    });
                handled = true;
            }
            if state.vclip_mode != prev_vclip
                && (state.overlay.is_dragging() || state.dragging_vertex.is_some())
            {
                state.rollback_active_drag();
            }
        }
    });
    if state.eyedropper_active && (state.overlay.is_dragging() || state.dragging_vertex.is_some()) {
        state.rollback_active_drag();
    }
    handled
}

/// Executes a single zero-allocation vector-clip vertex drag step (used both live during
/// pointer drags and by the 500-point benchmark).
#[inline]
pub fn drag_vector_clip_vertex_step(
    state: &mut VideoPanelState,
    video_rect: Rect,
    screen_pos: Pos2,
) -> bool {
    drag_vector_clip_vertex_step_with_mods(state, video_rect, screen_pos, false)
}

/// Executes a single zero-allocation vector-clip vertex drag step with optional smooth Bezier
/// tangent mirroring (`mirror_tangent = !alt`).
#[inline]
pub fn drag_vector_clip_vertex_step_with_mods(
    state: &mut VideoPanelState,
    video_rect: Rect,
    screen_pos: Pos2,
    mirror_tangent: bool,
) -> bool {
    let Some(idx) = state.dragging_vertex else {
        return false;
    };
    let spos = state
        .overlay
        .screen_to_script_transformed(&state.display, video_rect, screen_pos);
    let cpos = state.vclip_path.script_to_clip(spos);
    state
        .vclip_path
        .drag_vertex_with_mods(idx, cpos, mirror_tangent);
    state
        .vclip_path
        .write_tag_into(&mut state.overlay.vclip_tag_scratch);
    true
}

/// Processes pointer interactions on the video canvas for the active visual tool.
#[allow(clippy::too_many_lines)]
pub(crate) fn handle_video_canvas_interaction(
    ui: &Ui,
    resp: &Response,
    video_rect: Rect,
    state: &mut VideoPanelState,
) -> Option<VideoPanelAction> {
    state.overlay.last_video_rect = video_rect;
    let mut action = None;

    if let Some(hover) = resp.hover_pos() {
        let sp = state
            .overlay
            .screen_to_script_transformed(&state.display, video_rect, hover);
        state.overlay.hover_script_pos = Some([sp.x, sp.y]);
    } else {
        state.overlay.hover_script_pos = None;
    }

    let (mods, press_origin, primary_down, primary_pressed) = ui.ctx().input(|i| {
        let mut sh = i.modifiers.shift;
        let mut ct = i.modifiers.ctrl || i.modifiers.command;
        let mut al = i.modifiers.alt;
        for ev in &i.events {
            if let egui::Event::PointerButton {
                button: egui::PointerButton::Primary,
                modifiers,
                ..
            } = ev
            {
                sh |= modifiers.shift;
                ct |= modifiers.ctrl || modifiers.command;
                al |= modifiers.alt;
            }
        }
        (
            Modifiers {
                shift: sh,
                ctrl: ct,
                alt: al,
            },
            i.pointer.press_origin(),
            i.pointer.primary_down(),
            i.pointer.primary_pressed(),
        )
    });
    let same_frame_drag = primary_pressed
        && primary_down
        && !state.overlay.drag_active
        && state.tracker_drag_idx.is_none()
        && resp.is_pointer_button_down_on()
        && press_origin.is_some_and(|orig| {
            resp.interact_pointer_pos()
                .is_some_and(|cur| orig.distance(cur) >= 6.0)
        });
    let drag_started = resp.drag_started() || same_frame_drag;
    let dragged = resp.dragged() || same_frame_drag;
    let drag_ended = resp.drag_stopped() || (!dragged && !primary_down);

    if state.tracker_overlay.is_some()
        && let Some(act) = handle_tracker_quad_interaction(
            resp,
            press_origin,
            drag_started,
            dragged,
            drag_ended,
            video_rect,
            state,
        )
    {
        return Some(act);
    }

    match state.active_tool {
        ActiveVisualTool::Cross => {
            if resp.double_clicked()
                && let Some(pos) = resp.interact_pointer_pos()
            {
                let sp =
                    state
                        .overlay
                        .screen_to_script_transformed(&state.display, video_rect, pos);
                state.drag_pos = [sp.x, sp.y];
                state
                    .overlay
                    .pending_events
                    .push(VisualOverlayEvent::SetPos { x: sp.x, y: sp.y });
                action = Some(VideoPanelAction::VisualOverlayEdited);
            }
        }
        ActiveVisualTool::Drag => {
            if drag_started && let Some(cur_pos) = resp.interact_pointer_pos() {
                let pos = press_origin.unwrap_or(cur_pos);
                let sp =
                    state
                        .overlay
                        .screen_to_script_transformed(&state.display, video_rect, pos);
                state.overlay.drag_active = true;
                state.overlay.drag_start_script = sp;
                state.overlay.drag_start_pos = state.drag_pos;
                state.overlay.drag_start_move_p1 = state.overlay.move_p1;
                state.overlay.drag_start_move_p2 = state.overlay.move_p2;
                state.overlay.drag_move_target = if state.overlay.has_move {
                    let s1 = state.overlay.script_to_screen_transformed(
                        &state.display,
                        video_rect,
                        state.overlay.move_p1[0],
                        state.overlay.move_p1[1],
                    );
                    let s2 = state.overlay.script_to_screen_transformed(
                        &state.display,
                        video_rect,
                        state.overlay.move_p2[0],
                        state.overlay.move_p2[1],
                    );
                    let d1 = pos.distance(s1);
                    let d2 = pos.distance(s2);
                    if mods.alt {
                        OverlayMoveTarget::Both
                    } else if d1 <= 14.0 && d1 <= d2 {
                        OverlayMoveTarget::Start
                    } else if d2 <= 14.0 {
                        OverlayMoveTarget::End
                    } else {
                        OverlayMoveTarget::Both
                    }
                } else {
                    OverlayMoveTarget::Both
                };
                state
                    .overlay
                    .pending_events
                    .push(VisualOverlayEvent::DragBegin {
                        tool: ActiveVisualTool::Drag,
                    });
            }
            if dragged
                && state.overlay.drag_active
                && let Some(pos) = resp.interact_pointer_pos()
            {
                let sp =
                    state
                        .overlay
                        .screen_to_script_transformed(&state.display, video_rect, pos);
                let delta = constrained_delta(state.overlay.drag_start_script, sp, mods);
                if state.overlay.has_move {
                    match state.overlay.drag_move_target {
                        OverlayMoveTarget::Start => {
                            state.overlay.move_p1 = [
                                state.overlay.drag_start_move_p1[0] + delta.x,
                                state.overlay.drag_start_move_p1[1] + delta.y,
                            ];
                        }
                        OverlayMoveTarget::End => {
                            state.overlay.move_p2 = [
                                state.overlay.drag_start_move_p2[0] + delta.x,
                                state.overlay.drag_start_move_p2[1] + delta.y,
                            ];
                        }
                        OverlayMoveTarget::Both => {
                            state.overlay.move_p1 = [
                                state.overlay.drag_start_move_p1[0] + delta.x,
                                state.overlay.drag_start_move_p1[1] + delta.y,
                            ];
                            state.overlay.move_p2 = [
                                state.overlay.drag_start_move_p2[0] + delta.x,
                                state.overlay.drag_start_move_p2[1] + delta.y,
                            ];
                        }
                    }
                } else {
                    state.drag_pos = [
                        state.overlay.drag_start_pos[0] + delta.x,
                        state.overlay.drag_start_pos[1] + delta.y,
                    ];
                }
                state
                    .overlay
                    .pending_events
                    .push(VisualOverlayEvent::DragPos {
                        dx: delta.x,
                        dy: delta.y,
                        move_target: state.overlay.drag_move_target,
                    });
                action = Some(VideoPanelAction::VisualOverlayEdited);
            }
            if drag_ended && state.overlay.drag_active {
                state.overlay.drag_active = false;
                state
                    .overlay
                    .pending_events
                    .push(VisualOverlayEvent::DragEnd {
                        tool: ActiveVisualTool::Drag,
                    });
            }
        }
        ActiveVisualTool::RotateZ => {
            if drag_started && let Some(cur_pos) = resp.interact_pointer_pos() {
                let pos = press_origin.unwrap_or(cur_pos);
                let sp =
                    state
                        .overlay
                        .screen_to_script_transformed(&state.display, video_rect, pos);
                let orig_scr = state.overlay.script_to_screen_transformed(
                    &state.display,
                    video_rect,
                    state.overlay.origin_pos[0],
                    state.overlay.origin_pos[1],
                );
                state.overlay.drag_active = true;
                state.overlay.drag_start_script = sp;
                state.overlay.drag_origin_mode = pos.distance(orig_scr) <= 12.0;
                state.overlay.drag_start_origin = state.overlay.origin_pos;
                state.overlay.drag_start_rot = [
                    state.overlay.rot_z,
                    state.overlay.rot_x,
                    state.overlay.rot_y,
                ];
                state
                    .overlay
                    .pending_events
                    .push(VisualOverlayEvent::DragBegin {
                        tool: ActiveVisualTool::RotateZ,
                    });
            }
            if dragged
                && state.overlay.drag_active
                && let Some(pos) = resp.interact_pointer_pos()
            {
                if state.overlay.drag_origin_mode {
                    let sp =
                        state
                            .overlay
                            .screen_to_script_transformed(&state.display, video_rect, pos);
                    state.overlay.origin_pos = [sp.x, sp.y];
                    state
                        .overlay
                        .pending_events
                        .push(VisualOverlayEvent::SetOrigin { x: sp.x, y: sp.y });
                } else {
                    // Project screen-space delta onto rotated/flipped screen basis around origin
                    // so anamorphic DAR AND VideoDisplayState rotation/flip both stay visually exact.
                    let (orig_scr, ex, ey) =
                        rotate_z_screen_basis(&state.overlay, &state.display, video_rect);
                    let d = pos - orig_scr;
                    let deg = compute_frz_deg(
                        V2::new(0.0, 0.0),
                        V2::new(f64::from(d.dot(ex)), f64::from(d.dot(ey))),
                        mods,
                    );
                    let delta_deg = deg - state.overlay.drag_start_rot[0];
                    state.overlay.rot_z = deg;
                    state
                        .overlay
                        .pending_events
                        .push(VisualOverlayEvent::RotateZ {
                            abs_deg: deg,
                            delta_deg,
                        });
                }
                action = Some(VideoPanelAction::VisualOverlayEdited);
            }
            if drag_ended && state.overlay.drag_active {
                state.overlay.drag_active = false;
                state.overlay.drag_origin_mode = false;
                state
                    .overlay
                    .pending_events
                    .push(VisualOverlayEvent::DragEnd {
                        tool: ActiveVisualTool::RotateZ,
                    });
            }
        }
        ActiveVisualTool::RotateXY => {
            if drag_started && let Some(cur_pos) = resp.interact_pointer_pos() {
                let pos = press_origin.unwrap_or(cur_pos);
                let sp =
                    state
                        .overlay
                        .screen_to_script_transformed(&state.display, video_rect, pos);
                let orig_scr = state.overlay.script_to_screen_transformed(
                    &state.display,
                    video_rect,
                    state.overlay.origin_pos[0],
                    state.overlay.origin_pos[1],
                );
                state.overlay.drag_active = true;
                state.overlay.drag_start_script = sp;
                state.overlay.drag_origin_mode = pos.distance(orig_scr) <= 12.0;
                state.overlay.drag_start_origin = state.overlay.origin_pos;
                state.overlay.drag_start_rot = [
                    state.overlay.rot_z,
                    state.overlay.rot_x,
                    state.overlay.rot_y,
                ];
                state
                    .overlay
                    .pending_events
                    .push(VisualOverlayEvent::DragBegin {
                        tool: ActiveVisualTool::RotateXY,
                    });
            }
            if dragged
                && state.overlay.drag_active
                && let Some(pos) = resp.interact_pointer_pos()
            {
                let sp =
                    state
                        .overlay
                        .screen_to_script_transformed(&state.display, video_rect, pos);
                if state.overlay.drag_origin_mode {
                    state.overlay.origin_pos = [sp.x, sp.y];
                    state
                        .overlay
                        .pending_events
                        .push(VisualOverlayEvent::SetOrigin { x: sp.x, y: sp.y });
                } else {
                    let (frx, fry) = compute_frxy_deg(
                        state.overlay.drag_start_rot[1],
                        state.overlay.drag_start_rot[2],
                        state.overlay.drag_start_script,
                        sp,
                        mods,
                    );
                    let dx = frx - state.overlay.drag_start_rot[1];
                    let dy = fry - state.overlay.drag_start_rot[2];
                    state.overlay.rot_x = frx;
                    state.overlay.rot_y = fry;
                    state
                        .overlay
                        .pending_events
                        .push(VisualOverlayEvent::RotateXY {
                            abs_x: frx,
                            abs_y: fry,
                            delta_x: dx,
                            delta_y: dy,
                        });
                }
                action = Some(VideoPanelAction::VisualOverlayEdited);
            }
            if drag_ended && state.overlay.drag_active {
                state.overlay.drag_active = false;
                state.overlay.drag_origin_mode = false;
                state
                    .overlay
                    .pending_events
                    .push(VisualOverlayEvent::DragEnd {
                        tool: ActiveVisualTool::RotateXY,
                    });
            }
        }
        ActiveVisualTool::Scale => {
            if drag_started && let Some(cur_pos) = resp.interact_pointer_pos() {
                let pos = press_origin.unwrap_or(cur_pos);
                let sp =
                    state
                        .overlay
                        .screen_to_script_transformed(&state.display, video_rect, pos);
                state.overlay.drag_active = true;
                state.overlay.drag_start_script = sp;
                state.overlay.drag_start_scale = [state.overlay.scale_x, state.overlay.scale_y];
                state
                    .overlay
                    .pending_events
                    .push(VisualOverlayEvent::DragBegin {
                        tool: ActiveVisualTool::Scale,
                    });
            }
            if dragged
                && state.overlay.drag_active
                && let Some(pos) = resp.interact_pointer_pos()
            {
                let sp =
                    state
                        .overlay
                        .screen_to_script_transformed(&state.display, video_rect, pos);
                let (sx, sy) = compute_scale_pct(
                    state.overlay.drag_start_scale[0],
                    state.overlay.drag_start_scale[1],
                    state.overlay.drag_start_script,
                    sp,
                    mods,
                );
                let rx = sx / state.overlay.drag_start_scale[0].max(1.0);
                let ry = sy / state.overlay.drag_start_scale[1].max(1.0);
                state.overlay.scale_x = sx;
                state.overlay.scale_y = sy;
                state
                    .overlay
                    .pending_events
                    .push(VisualOverlayEvent::Scale {
                        scale_x: sx,
                        scale_y: sy,
                        ratio_x: rx,
                        ratio_y: ry,
                    });
                action = Some(VideoPanelAction::VisualOverlayEdited);
            }
            if drag_ended && state.overlay.drag_active {
                state.overlay.drag_active = false;
                state
                    .overlay
                    .pending_events
                    .push(VisualOverlayEvent::DragEnd {
                        tool: ActiveVisualTool::Scale,
                    });
            }
        }
        ActiveVisualTool::RectClip => {
            if drag_started && let Some(cur_pos) = resp.interact_pointer_pos() {
                let pos = press_origin.unwrap_or(cur_pos);
                let sp =
                    state
                        .overlay
                        .screen_to_script_transformed(&state.display, video_rect, pos);
                let rc = state.rect_clip;
                let pre_rect = state.rect_clip;
                let corners = [
                    state.overlay.script_to_screen_transformed(
                        &state.display,
                        video_rect,
                        rc[0],
                        rc[1],
                    ),
                    state.overlay.script_to_screen_transformed(
                        &state.display,
                        video_rect,
                        rc[2],
                        rc[1],
                    ),
                    state.overlay.script_to_screen_transformed(
                        &state.display,
                        video_rect,
                        rc[2],
                        rc[3],
                    ),
                    state.overlay.script_to_screen_transformed(
                        &state.display,
                        video_rect,
                        rc[0],
                        rc[3],
                    ),
                ];
                let mut hit = OverlayRectHandle::None;
                for (i, c) in corners.iter().enumerate() {
                    if pos.distance(*c) <= 12.0 {
                        hit = OverlayRectHandle::Corner(i);
                        break;
                    }
                }
                if hit == OverlayRectHandle::None {
                    let r = Rect::from_two_pos(corners[0], corners[2]);
                    if r.contains(pos) {
                        hit = OverlayRectHandle::Body;
                    } else {
                        hit = OverlayRectHandle::NewRect;
                        state.rect_clip = [sp.x, sp.y, sp.x, sp.y];
                    }
                }
                state.overlay.drag_active = true;
                state.overlay.drag_start_script = sp;
                state.overlay.drag_start_rect = pre_rect;
                state.overlay.drag_rect_handle = hit;
                state
                    .overlay
                    .pending_events
                    .push(VisualOverlayEvent::DragBegin {
                        tool: ActiveVisualTool::RectClip,
                    });
            }
            if dragged
                && state.overlay.drag_active
                && let Some(pos) = resp.interact_pointer_pos()
            {
                let sp =
                    state
                        .overlay
                        .screen_to_script_transformed(&state.display, video_rect, pos);
                match state.overlay.drag_rect_handle {
                    OverlayRectHandle::Corner(0) => {
                        state.rect_clip[0] = sp.x;
                        state.rect_clip[1] = sp.y;
                    }
                    OverlayRectHandle::Corner(1) => {
                        state.rect_clip[2] = sp.x;
                        state.rect_clip[1] = sp.y;
                    }
                    OverlayRectHandle::Corner(2) | OverlayRectHandle::NewRect => {
                        state.rect_clip[2] = sp.x;
                        state.rect_clip[3] = sp.y;
                    }
                    OverlayRectHandle::Corner(3) => {
                        state.rect_clip[0] = sp.x;
                        state.rect_clip[3] = sp.y;
                    }
                    OverlayRectHandle::Body => {
                        let dx = sp.x - state.overlay.drag_start_script.x;
                        let dy = sp.y - state.overlay.drag_start_script.y;
                        let b = state.overlay.drag_start_rect;
                        state.rect_clip = [b[0] + dx, b[1] + dy, b[2] + dx, b[3] + dy];
                    }
                    OverlayRectHandle::Corner(_) | OverlayRectHandle::None => {}
                }
                let rc = state.rect_clip;
                state
                    .overlay
                    .pending_events
                    .push(VisualOverlayEvent::RectClip {
                        x1: rc[0],
                        y1: rc[1],
                        x2: rc[2],
                        y2: rc[3],
                        inverted: state.overlay.rect_clip_inverted,
                        discrete: false,
                    });
                action = Some(VideoPanelAction::VisualOverlayEdited);
            }
            if drag_ended && state.overlay.drag_active {
                state.overlay.drag_active = false;
                state.overlay.drag_rect_handle = OverlayRectHandle::None;
                state
                    .overlay
                    .pending_events
                    .push(VisualOverlayEvent::DragEnd {
                        tool: ActiveVisualTool::RectClip,
                    });
            }
        }
        ActiveVisualTool::VectorClip => {
            action = handle_vector_clip_interaction(
                resp,
                video_rect,
                press_origin,
                drag_started,
                dragged,
                drag_ended,
                mods,
                state,
            );
        }
        ActiveVisualTool::Perspective => {
            action = handle_perspective_input(
                state,
                video_rect,
                resp,
                press_origin,
                drag_started,
                dragged,
                drag_ended,
                mods,
            );
        }
    }

    if drag_ended && (state.overlay.drag_active || state.dragging_vertex.is_some()) {
        state.overlay.end_active_drag(state.active_tool);
        state.dragging_vertex = None;
    }

    action
}

fn hit_test_vclip_screen(
    state: &VideoPanelState,
    video_rect: Rect,
    screen_pos: Pos2,
) -> Option<usize> {
    let mut best_d2 = 14.0_f32 * 14.0_f32;
    let mut best_idx = None;
    let affine = ClipToScreenAffine::from_state(state, video_rect);

    for (i, v) in state.vclip_path.vertices.iter().enumerate() {
        if v.kind == VectorVertexKind::SplineClose {
            continue;
        }
        let sp = affine.map(v.pos);
        let d2 = sp.distance_sq(screen_pos);
        if d2 <= best_d2 {
            best_d2 = d2;
            best_idx = Some(i);
        }
    }
    best_idx
}

#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
fn handle_vector_clip_interaction(
    resp: &Response,
    video_rect: Rect,
    press_origin: Option<Pos2>,
    drag_started: bool,
    dragged: bool,
    drag_ended: bool,
    mods: Modifiers,
    state: &mut VideoPanelState,
) -> Option<VideoPanelAction> {
    let mut action = None;
    let inverted = state.overlay.vclip_inverted;
    state.vclip_path.inverted = inverted;

    let clicked_pos = if resp.clicked() {
        resp.interact_pointer_pos()
    } else {
        None
    };

    match state.vclip_mode {
        VectorClipMode::Drag => {
            if let Some(pos) = clicked_pos {
                if let Some(hit) = hit_test_vclip_screen(state, video_rect, pos) {
                    state.vclip_selected_vertex = Some(hit);
                } else if (mods.shift || resp.double_clicked()) && !state.overlay.drag_active {
                    let sp =
                        state
                            .overlay
                            .screen_to_script_transformed(&state.display, video_rect, pos);
                    let cp = state.vclip_path.script_to_clip(sp);
                    if let Some(ins) = state.vclip_path.insert_on_nearest_segment(cp) {
                        state.vclip_selected_vertex = Some(ins);
                        state
                            .vclip_path
                            .write_tag_into(&mut state.overlay.vclip_tag_scratch);
                        state
                            .overlay
                            .pending_events
                            .push(VisualOverlayEvent::VectorClipCommit { inverted });
                        action = Some(VideoPanelAction::VisualOverlayEdited);
                    }
                } else {
                    state.vclip_selected_vertex = None;
                }
            } else if resp.double_clicked()
                && let Some(pos) = resp.interact_pointer_pos()
            {
                let sp =
                    state
                        .overlay
                        .screen_to_script_transformed(&state.display, video_rect, pos);
                let cp = state.vclip_path.script_to_clip(sp);
                if let Some(ins) = state.vclip_path.insert_on_nearest_segment(cp) {
                    state.vclip_selected_vertex = Some(ins);
                    state
                        .vclip_path
                        .write_tag_into(&mut state.overlay.vclip_tag_scratch);
                    state
                        .overlay
                        .pending_events
                        .push(VisualOverlayEvent::VectorClipCommit { inverted });
                    action = Some(VideoPanelAction::VisualOverlayEdited);
                }
            }
            if drag_started && let Some(cur_pos) = resp.interact_pointer_pos() {
                let pos = press_origin.unwrap_or(cur_pos);
                state.dragging_vertex = hit_test_vclip_screen(state, video_rect, pos);
                if let Some(idx) = state.dragging_vertex {
                    state.vclip_selected_vertex = Some(idx);
                    state.overlay.drag_start_vclip_vertex =
                        state.vclip_path.vertices.get(idx).map(|v| (idx, v.pos));
                    state.overlay.drag_start_vclip_opposite = state
                        .vclip_path
                        .paired_bezier_handle(idx)
                        .and_then(|(_, opp)| {
                            state.vclip_path.vertices.get(opp).map(|v| (opp, v.pos))
                        });
                    state.overlay.drag_active = true;
                    state
                        .overlay
                        .pending_events
                        .push(VisualOverlayEvent::DragBegin {
                            tool: ActiveVisualTool::VectorClip,
                        });
                }
            }
            if dragged
                && state.overlay.drag_active
                && let Some(pos) = resp.interact_pointer_pos()
                && drag_vector_clip_vertex_step_with_mods(state, video_rect, pos, !mods.alt)
            {
                state
                    .overlay
                    .pending_events
                    .push(VisualOverlayEvent::VectorClipLive { inverted });
                action = Some(VideoPanelAction::VisualOverlayEdited);
            }
            if drag_ended && state.overlay.drag_active {
                state.overlay.drag_active = false;
                state.dragging_vertex = None;
                state
                    .overlay
                    .pending_events
                    .push(VisualOverlayEvent::DragEnd {
                        tool: ActiveVisualTool::VectorClip,
                    });
            }
        }
        VectorClipMode::Line => {
            if let Some(pos) = clicked_pos {
                let sp =
                    state
                        .overlay
                        .screen_to_script_transformed(&state.display, video_rect, pos);
                let cp = state.vclip_path.script_to_clip(sp);
                state.vclip_path.append_line(cp);
                state
                    .vclip_path
                    .write_tag_into(&mut state.overlay.vclip_tag_scratch);
                state
                    .overlay
                    .pending_events
                    .push(VisualOverlayEvent::VectorClipCommit { inverted });
                action = Some(VideoPanelAction::VisualOverlayEdited);
            }
        }
        VectorClipMode::Bicubic => {
            if let Some(pos) = clicked_pos {
                let sp =
                    state
                        .overlay
                        .screen_to_script_transformed(&state.display, video_rect, pos);
                let cp = state.vclip_path.script_to_clip(sp);
                state.vclip_path.append_bicubic(cp);
                state
                    .vclip_path
                    .write_tag_into(&mut state.overlay.vclip_tag_scratch);
                state
                    .overlay
                    .pending_events
                    .push(VisualOverlayEvent::VectorClipCommit { inverted });
                action = Some(VideoPanelAction::VisualOverlayEdited);
            }
        }
        VectorClipMode::Convert => {
            if let Some(pos) = clicked_pos
                && let Some(idx) = hit_test_vclip_screen(state, video_rect, pos)
                && state.vclip_path.convert_segment_at(idx)
            {
                state
                    .vclip_path
                    .write_tag_into(&mut state.overlay.vclip_tag_scratch);
                state
                    .overlay
                    .pending_events
                    .push(VisualOverlayEvent::VectorClipCommit { inverted });
                action = Some(VideoPanelAction::VisualOverlayEdited);
            }
        }
        VectorClipMode::Insert => {
            if let Some(pos) = clicked_pos {
                let sp =
                    state
                        .overlay
                        .screen_to_script_transformed(&state.display, video_rect, pos);
                let cp = state.vclip_path.script_to_clip(sp);
                if let Some(ins) = state.vclip_path.insert_on_nearest_segment(cp) {
                    state.vclip_selected_vertex = Some(ins);
                    state
                        .vclip_path
                        .write_tag_into(&mut state.overlay.vclip_tag_scratch);
                    state
                        .overlay
                        .pending_events
                        .push(VisualOverlayEvent::VectorClipCommit { inverted });
                    action = Some(VideoPanelAction::VisualOverlayEdited);
                }
            }
        }
        VectorClipMode::Remove => {
            if let Some(pos) = clicked_pos
                && let Some(idx) = hit_test_vclip_screen(state, video_rect, pos)
                && state.vclip_path.remove_vertex(idx)
            {
                state.vclip_selected_vertex = None;
                state
                    .vclip_path
                    .write_tag_into(&mut state.overlay.vclip_tag_scratch);
                state
                    .overlay
                    .pending_events
                    .push(VisualOverlayEvent::VectorClipCommit { inverted });
                action = Some(VideoPanelAction::VisualOverlayEdited);
            }
        }
        VectorClipMode::Freehand | VectorClipMode::FreehandSmooth => {
            let smooth = state.vclip_mode == VectorClipMode::FreehandSmooth;
            let (rx, ry) = state.overlay.safe_play_res();
            let px_per_script = (f64::from(video_rect.width().max(1.0)) / rx)
                .min(f64::from(video_rect.height().max(1.0)) / ry)
                .max(1e-4);
            if drag_started && let Some(cur_pos) = resp.interact_pointer_pos() {
                let pos = press_origin.unwrap_or(cur_pos);
                let sp =
                    state
                        .overlay
                        .screen_to_script_transformed(&state.display, video_rect, pos);
                state.overlay.freehand_scratch.clear();
                state.overlay.freehand_scratch.push(sp);
                state.overlay.drag_active = true;
            }
            if dragged
                && state.overlay.drag_active
                && let Some(pos) = resp.interact_pointer_pos()
            {
                let sp =
                    state
                        .overlay
                        .screen_to_script_transformed(&state.display, video_rect, pos);
                // Sample every ~3 logical screen pixels (converted to script coords, clamped >= 0.25)
                // so SD scripts and zoomed-in canvases retain smooth detail.
                let min_script_dist = (3.0 / px_per_script).max(0.25);
                let push_pt = state
                    .overlay
                    .freehand_scratch
                    .last()
                    .is_none_or(|prev| (prev.x - sp.x).hypot(prev.y - sp.y) >= min_script_dist);
                if push_pt {
                    state.overlay.freehand_scratch.push(sp);
                }
            }
            if drag_ended && state.overlay.drag_active {
                state.overlay.drag_active = false;
                if state.overlay.freehand_scratch.len() >= 2 {
                    let scale = state.vclip_path.coord_scale();
                    if state.vclip_path.scale > 1 {
                        for pt in &mut state.overlay.freehand_scratch {
                            *pt = state.vclip_path.script_to_clip(*pt);
                        }
                    }
                    let screen_tol = if smooth { 2.5 } else { 1.5 };
                    let tol = (screen_tol / px_per_script).max(0.25) * scale;
                    state
                        .vclip_path
                        .append_freehand(&state.overlay.freehand_scratch, tol, smooth);
                    state
                        .vclip_path
                        .write_tag_into(&mut state.overlay.vclip_tag_scratch);
                    state
                        .overlay
                        .pending_events
                        .push(VisualOverlayEvent::VectorClipCommit { inverted });
                    action = Some(VideoPanelAction::VisualOverlayEdited);
                }
                state.overlay.freehand_scratch.clear();
            }
        }
    }

    action
}

#[inline]
fn perspective_screen_center_and_ring_r(
    state: &VideoPanelState,
    video_rect: Rect,
) -> ([Pos2; 4], Pos2, f32) {
    let qs: [Pos2; 4] = std::array::from_fn(|i| {
        let q = state.perspective_quad[i];
        state
            .overlay
            .script_to_screen_transformed(&state.display, video_rect, q[0], q[1])
    });
    let center = Pos2::new(
        0.25 * (qs[0].x + qs[1].x + qs[2].x + qs[3].x),
        0.25 * (qs[0].y + qs[1].y + qs[2].y + qs[3].y),
    );
    let max_d = qs
        .iter()
        .map(|p| p.distance(center))
        .fold(0.0_f32, f32::max);
    let ring_r = (max_d + 16.0).clamp(28.0, 260.0);
    (qs, center, ring_r)
}

#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
fn handle_perspective_input(
    state: &mut VideoPanelState,
    video_rect: Rect,
    resp: &Response,
    press_origin: Option<Pos2>,
    drag_started: bool,
    dragged: bool,
    drag_ended: bool,
    mods: Modifiers,
) -> Option<VideoPanelAction> {
    let mut action = None;
    let pointer_pos = resp.interact_pointer_pos();
    if drag_started && let Some(pos) = press_origin.or(pointer_pos) {
        let (qs, center_scr, ring_r) = perspective_screen_center_and_ring_r(state, video_rect);
        let mut hit = None;
        let mut best = 16.0_f32;
        for (i, sp) in qs.iter().enumerate() {
            let d = sp.distance(pos);
            if d < best {
                best = d;
                hit = Some(i);
            }
        }
        let ring_hit = hit.is_none() && (pos.distance(center_scr) - ring_r).abs() <= 14.0;
        let sp = state
            .overlay
            .screen_to_script_transformed(&state.display, video_rect, pos);
        let cx = 0.25
            * (state.perspective_quad[0][0]
                + state.perspective_quad[1][0]
                + state.perspective_quad[2][0]
                + state.perspective_quad[3][0]);
        let cy = 0.25
            * (state.perspective_quad[0][1]
                + state.perspective_quad[1][1]
                + state.perspective_quad[2][1]
                + state.perspective_quad[3][1]);
        state.overlay.drag_active = true;
        state.overlay.drag_persp_corner = hit;
        state.overlay.drag_persp_ring = ring_hit;
        state.overlay.drag_persp_start_angle = (sp.y - cy).atan2(sp.x - cx);
        state.overlay.drag_start_quad = state.perspective_quad;
        state.overlay.drag_start_script = sp;
        state
            .overlay
            .pending_events
            .push(VisualOverlayEvent::DragBegin {
                tool: ActiveVisualTool::Perspective,
            });
    }
    if dragged
        && state.overlay.drag_active
        && let Some(pos) = pointer_pos
    {
        let cur = state
            .overlay
            .screen_to_script_transformed(&state.display, video_rect, pos);
        let start_q: [V2; 4] = std::array::from_fn(|i| {
            V2::new(
                state.overlay.drag_start_quad[i][0],
                state.overlay.drag_start_quad[i][1],
            )
        });
        let candidate: [V2; 4] = if state.overlay.drag_persp_ring {
            let cx = 0.25 * (start_q[0].x + start_q[1].x + start_q[2].x + start_q[3].x);
            let cy = 0.25 * (start_q[0].y + start_q[1].y + start_q[2].y + start_q[3].y);
            let cur_angle = (cur.y - cy).atan2(cur.x - cx);
            let mut delta_rad = cur_angle - state.overlay.drag_persp_start_angle;
            if mods.shift {
                let step = 15.0_f64.to_radians();
                delta_rad = (delta_rad / step).round() * step;
            }
            rotate_quad_around_center(start_q, delta_rad)
        } else if let Some(ci) = state.overlay.drag_persp_corner {
            constrain_perspective_corner_drag(
                start_q,
                ci,
                state.overlay.drag_start_script,
                cur,
                mods,
            )
        } else {
            let delta = constrained_delta(state.overlay.drag_start_script, cur, mods);
            std::array::from_fn(|i| V2::new(start_q[i].x + delta.x, start_q[i].y + delta.y))
        };

        let hw = state.perspective_ref_half[0];
        let hh = state.perspective_ref_half[1];
        if solve_perspective_quad(candidate, hw, hh, state.overlay.play_res_y).is_some() {
            for (i, pt) in candidate.iter().enumerate() {
                state.perspective_quad[i] = [pt.x, pt.y];
            }
            state
                .overlay
                .pending_events
                .push(VisualOverlayEvent::Perspective {
                    quad: state.perspective_quad,
                    half_w: hw,
                    half_h: hh,
                });
            action = Some(VideoPanelAction::VisualOverlayEdited);
        }
    }
    if drag_ended && state.overlay.drag_active {
        state.overlay.drag_active = false;
        state.overlay.drag_persp_corner = None;
        state.overlay.drag_persp_ring = false;
        state
            .overlay
            .pending_events
            .push(VisualOverlayEvent::DragEnd {
                tool: ActiveVisualTool::Perspective,
            });
    }
    action
}

#[allow(clippy::too_many_arguments)]
fn sub_toolbar_button(
    ui: &mut Ui,
    atlas_id: TextureId,
    cell_px: usize,
    slot: usize,
    active: bool,
    pal: &Palette,
    label: &str,
    tooltip: &str,
) -> bool {
    let fg = rgba(pal.text_primary);
    let text_w = if label.is_empty() {
        0.0
    } else {
        label.chars().count() as f32 * 5.8 + 6.0
    };
    let hit_w = (20.0 + text_w).clamp(20.0, 124.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(hit_w, 19.0), Sense::click());
    let a11y_lbl = if label.is_empty() { tooltip } else { label };
    resp.widget_info(|| WidgetInfo::selected(Role::Button, ui.is_enabled(), active, a11y_lbl));
    let enabled = ui.is_enabled();
    let hovered = enabled && resp.hovered();
    let pressed = enabled
        && (resp.is_pointer_button_down_on()
            || (resp.has_focus() && ui.input(|i| i.key_down(Key::Space))));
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
    let icon_anchor = Rect::from_min_size(rect.min + Vec2::new(3.0, 1.5), Vec2::splat(16.0));
    let icon_rect = spring_icon_rect(icon_anchor, Vec2::splat(14.0), spring);
    #[allow(clippy::cast_sign_loss)]
    let alpha = (spring.opacity * 255.0).round().clamp(0.0, 255.0) as u8;
    ui.painter().image(
        atlas_id,
        icon_rect,
        slot_uv_inset(slot, VISUAL_ICON_SLOTS, cell_px),
        Color32::from_rgba_unmultiplied(255, 255, 255, alpha),
    );
    if !label.is_empty() {
        ui.painter().text(
            Pos2::new(rect.left() + 20.0, rect.center().y + spring.press_sink_y),
            egui::Align2::LEFT_CENTER,
            label,
            FontId::proportional(11.0),
            fg,
        );
    }
    let clicked = resp.clicked();
    if resp.hovered() && !tooltip.is_empty() {
        let _ = resp.on_hover_text(tooltip);
    }
    clicked
}

/// Renders the sub-toolbar for tools that have sub-modes (`Drag`, `RectClip`, `VectorClip`).
#[allow(clippy::too_many_lines)]
pub(crate) fn show_tool_sub_toolbar(
    ui: &mut Ui,
    state: &mut VideoPanelState,
    atlas_id: TextureId,
    cell_px: usize,
    pal: &Palette,
    catalog: &Catalog,
) -> Option<VideoPanelAction> {
    let mut action = None;
    if matches!(
        state.active_tool,
        ActiveVisualTool::Drag | ActiveVisualTool::RectClip | ActiveVisualTool::VectorClip
    ) {
        let ppp = ui.ctx().pixels_per_point();
        let sub_rect = snap_rect_px(
            Rect::from_min_size(
                ui.cursor().min,
                Vec2::new(ui.available_width().max(80.0), 21.0),
            ),
            ppp,
        );
        ui.painter()
            .rect_filled(sub_rect, 2.0, rgba(pal.elevated_card_bg));
        ui.painter().rect_stroke(
            sub_rect,
            2.0,
            Stroke::new(1.0 / ppp.max(0.5), rgba(pal.border)),
            egui::StrokeKind::Inside,
        );
        paint_cyber_elevation_edges(ui.painter(), sub_rect, pal, 2, 2.0);
    }
    match state.active_tool {
        ActiveVisualTool::Drag => {
            ui.horizontal(|ui| {
                let (mode_slot, mode_lbl) = if state.overlay.has_move {
                    (
                        SLOT_SUB_MOVE,
                        catalog
                            .get("tb-vis-mode-move")
                            .unwrap_or("Mode: \\move (M)"),
                    )
                } else {
                    (
                        SLOT_SUB_POS,
                        catalog.get("tb-vis-mode-pos").unwrap_or("Mode: \\pos (M)"),
                    )
                };
                if sub_toolbar_button(
                    ui,
                    atlas_id,
                    cell_px,
                    mode_slot,
                    state.overlay.has_move,
                    pal,
                    mode_lbl,
                    mode_lbl,
                ) {
                    state
                        .overlay
                        .pending_events
                        .push(VisualOverlayEvent::ToggleMoveMode);
                    action = Some(VideoPanelAction::VisualOverlayEdited);
                }
                ui.separator();
                let rel_ms = state
                    .current_video_time_ms
                    .saturating_sub(state.active_line_start_ms)
                    .max(0);
                let t1_tip = catalog
                    .get("tb-vis-move-t1-tip")
                    .unwrap_or("Stamp \\move t1 from current video frame timestamp");
                if sub_toolbar_button(
                    ui,
                    atlas_id,
                    cell_px,
                    SLOT_SUB_T1,
                    state.overlay.move_t1.is_some(),
                    pal,
                    "t1",
                    t1_tip,
                ) {
                    state.overlay.move_t1 = Some(rel_ms);
                    if state.overlay.move_t2.is_some_and(|t2| t2 < rel_ms) {
                        state.overlay.move_t2 = Some(rel_ms);
                    }
                    state
                        .overlay
                        .pending_events
                        .push(VisualOverlayEvent::SetMoveTimes {
                            t1: state.overlay.move_t1,
                            t2: state.overlay.move_t2,
                        });
                    action = Some(VideoPanelAction::VisualOverlayEdited);
                }
                let t2_tip = catalog
                    .get("tb-vis-move-t2-tip")
                    .unwrap_or("Stamp \\move t2 from current video frame timestamp");
                if sub_toolbar_button(
                    ui,
                    atlas_id,
                    cell_px,
                    SLOT_SUB_T2,
                    state.overlay.move_t2.is_some(),
                    pal,
                    "t2",
                    t2_tip,
                ) {
                    if state.overlay.move_t1.is_none() {
                        state.overlay.move_t1 = Some(0);
                    }
                    state.overlay.move_t2 = Some(rel_ms);
                    state
                        .overlay
                        .pending_events
                        .push(VisualOverlayEvent::SetMoveTimes {
                            t1: state.overlay.move_t1,
                            t2: state.overlay.move_t2,
                        });
                    action = Some(VideoPanelAction::VisualOverlayEdited);
                }
                if state.overlay.move_t1.is_some() || state.overlay.move_t2.is_some() {
                    state.overlay.move_time_buf.clear();
                    let _ = write!(
                        state.overlay.move_time_buf,
                        "{}..{}ms",
                        state.overlay.move_t1.unwrap_or(0),
                        state.overlay.move_t2.unwrap_or(0)
                    );
                    ui.label(egui::RichText::new(state.overlay.move_time_buf.as_str()).small());
                    let clr_tip = catalog
                        .get("tb-vis-move-clear-tip")
                        .unwrap_or("Clear \\move timestamps");
                    if sub_toolbar_button(
                        ui,
                        atlas_id,
                        cell_px,
                        SLOT_SUB_CLEAR_T,
                        false,
                        pal,
                        "×t",
                        clr_tip,
                    ) {
                        state.overlay.move_t1 = None;
                        state.overlay.move_t2 = None;
                        state
                            .overlay
                            .pending_events
                            .push(VisualOverlayEvent::SetMoveTimes { t1: None, t2: None });
                        action = Some(VideoPanelAction::VisualOverlayEdited);
                    }
                }
            });
        }
        ActiveVisualTool::RectClip => {
            ui.horizontal(|ui| {
                let inv = state.overlay.rect_clip_inverted;
                let clip_lbl = catalog.get("tb-vis-rect-clip").unwrap_or("Clip");
                let clip_tip = catalog
                    .get("tb-vis-rect-clip-tip")
                    .unwrap_or("Rectangular clip (\\clip)");
                if sub_toolbar_button(
                    ui,
                    atlas_id,
                    cell_px,
                    SLOT_SUB_CLIP,
                    !inv,
                    pal,
                    clip_lbl,
                    clip_tip,
                ) && inv
                {
                    state.overlay.rect_clip_inverted = false;
                    let rc = state.rect_clip;
                    state
                        .overlay
                        .pending_events
                        .push(VisualOverlayEvent::RectClip {
                            x1: rc[0],
                            y1: rc[1],
                            x2: rc[2],
                            y2: rc[3],
                            inverted: false,
                            discrete: true,
                        });
                    action = Some(VideoPanelAction::VisualOverlayEdited);
                }
                let inv_lbl = catalog.get("tb-vis-clip-inverse").unwrap_or("Inverse (I)");
                let inv_tip = catalog
                    .get("tb-vis-clip-inverse-tip")
                    .unwrap_or("Toggle inverted clip (\\iclip)");
                if sub_toolbar_button(
                    ui,
                    atlas_id,
                    cell_px,
                    SLOT_SUB_ICLIP,
                    inv,
                    pal,
                    inv_lbl,
                    inv_tip,
                ) && !inv
                {
                    state.overlay.rect_clip_inverted = true;
                    let rc = state.rect_clip;
                    state
                        .overlay
                        .pending_events
                        .push(VisualOverlayEvent::RectClip {
                            x1: rc[0],
                            y1: rc[1],
                            x2: rc[2],
                            y2: rc[3],
                            inverted: true,
                            discrete: true,
                        });
                    action = Some(VideoPanelAction::VisualOverlayEdited);
                }
            });
        }
        ActiveVisualTool::VectorClip => {
            ui.horizontal(|ui| {
                for (slot, mode, lbl_key, fallback_lbl, tip_key) in [
                    (
                        SLOT_VCLIP_DRAG,
                        VectorClipMode::Drag,
                        "tb-vclip-mode-drag-lbl",
                        "Drag",
                        "tb-vclip-drag",
                    ),
                    (
                        SLOT_VCLIP_LINE,
                        VectorClipMode::Line,
                        "tb-vclip-mode-line-lbl",
                        "Line",
                        "tb-vclip-line",
                    ),
                    (
                        SLOT_VCLIP_BICUBIC,
                        VectorClipMode::Bicubic,
                        "tb-vclip-mode-bicubic-lbl",
                        "Curve",
                        "tb-vclip-bicubic",
                    ),
                    (
                        SLOT_VCLIP_CONVERT,
                        VectorClipMode::Convert,
                        "tb-vclip-mode-convert-lbl",
                        "Conv",
                        "tb-vclip-convert",
                    ),
                    (
                        SLOT_VCLIP_INSERT,
                        VectorClipMode::Insert,
                        "tb-vclip-mode-insert-lbl",
                        "Ins",
                        "tb-vclip-insert",
                    ),
                    (
                        SLOT_VCLIP_REMOVE,
                        VectorClipMode::Remove,
                        "tb-vclip-mode-remove-lbl",
                        "Del",
                        "tb-vclip-remove",
                    ),
                    (
                        SLOT_VCLIP_FREEHAND,
                        VectorClipMode::Freehand,
                        "tb-vclip-mode-freehand-lbl",
                        "Free",
                        "tb-vclip-freehand",
                    ),
                    (
                        SLOT_VCLIP_SMOOTH,
                        VectorClipMode::FreehandSmooth,
                        "tb-vclip-mode-smooth-lbl",
                        "Smooth",
                        "tb-vclip-smooth",
                    ),
                ] {
                    let lbl = catalog.get(lbl_key).unwrap_or(fallback_lbl);
                    let tip = catalog.get(tip_key).unwrap_or(lbl);
                    if sub_toolbar_button(
                        ui,
                        atlas_id,
                        cell_px,
                        slot,
                        state.vclip_mode == mode,
                        pal,
                        lbl,
                        tip,
                    ) && state.vclip_mode != mode
                    {
                        state.vclip_mode = mode;
                        if state.overlay.is_dragging() || state.dragging_vertex.is_some() {
                            state.rollback_active_drag();
                        }
                    }
                }
                ui.separator();
                let inv = state.overlay.vclip_inverted;
                let inv_lbl = catalog.get("tb-vis-clip-inverse").unwrap_or("Inverse (I)");
                let inv_tip = catalog
                    .get("tb-vis-clip-inverse-tip")
                    .unwrap_or("Toggle inverted clip (\\iclip)");
                if sub_toolbar_button(
                    ui,
                    atlas_id,
                    cell_px,
                    SLOT_SUB_ICLIP,
                    inv,
                    pal,
                    inv_lbl,
                    inv_tip,
                ) {
                    state.overlay.vclip_inverted = !inv;
                    state.vclip_path.inverted = state.overlay.vclip_inverted;
                    state
                        .vclip_path
                        .write_tag_into(&mut state.overlay.vclip_tag_scratch);
                    state
                        .overlay
                        .pending_events
                        .push(VisualOverlayEvent::VectorClipCommit {
                            inverted: state.overlay.vclip_inverted,
                        });
                    action = Some(VideoPanelAction::VisualOverlayEdited);
                }
            });
        }
        _ => {}
    }
    action
}

#[inline]
fn push_handle_quad(mesh: &mut Mesh, center: Pos2, half: f32, color: Color32) {
    let base = mesh.vertices.len() as u32;
    let uv = egui::epaint::WHITE_UV;
    mesh.vertices.push(egui::epaint::Vertex {
        pos: Pos2::new(center.x - half, center.y - half),
        uv,
        color,
    });
    mesh.vertices.push(egui::epaint::Vertex {
        pos: Pos2::new(center.x + half, center.y - half),
        uv,
        color,
    });
    mesh.vertices.push(egui::epaint::Vertex {
        pos: Pos2::new(center.x + half, center.y + half),
        uv,
        color,
    });
    mesh.vertices.push(egui::epaint::Vertex {
        pos: Pos2::new(center.x - half, center.y + half),
        uv,
        color,
    });
    mesh.indices
        .extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
}

#[inline]
fn push_cubic_bezier_samples(out: &mut Vec<Pos2>, p0: Pos2, p1: Pos2, p2: Pos2, p3: Pos2) {
    const STEPS: usize = 12;
    for step in 1..=STEPS {
        let t = step as f32 / STEPS as f32;
        let u = 1.0 - t;
        let u2 = u * u;
        let t2 = t * t;
        let x = u2 * u * p0.x + 3.0 * u2 * t * p1.x + 3.0 * u * t2 * p2.x + t2 * t * p3.x;
        let y = u2 * u * p0.y + 3.0 * u2 * t * p1.y + 3.0 * u * t2 * p2.y + t2 * t * p3.y;
        out.push(Pos2::new(x, y));
    }
}

fn paint_overscan_mask(painter: &egui::Painter, video_rect: Rect, palette: &Palette, inv_ppp: f32) {
    // SMPTE/EBU broadcast safe zones: 5% Action Safe (90%) and 10% Title Safe (80%).
    let action_inset = Vec2::new(video_rect.width() * 0.05, video_rect.height() * 0.05);
    let title_inset = Vec2::new(video_rect.width() * 0.10, video_rect.height() * 0.10);
    let action_rect = video_rect.shrink2(action_inset);
    let title_rect = video_rect.shrink2(title_inset);
    painter.rect_stroke(
        action_rect,
        0.0,
        Stroke::new(1.0 * inv_ppp, with_alpha(rgba(palette.focus_ring), 175)),
        egui::StrokeKind::Inside,
    );
    painter.rect_stroke(
        title_rect,
        0.0,
        Stroke::new(1.0 * inv_ppp, with_alpha(rgba(palette.warning), 175)),
        egui::StrokeKind::Inside,
    );
}

#[inline]
fn paint_dashed_segment(
    painter: &egui::Painter,
    a: Pos2,
    b: Pos2,
    dash_len: f32,
    gap_len: f32,
    stroke: Stroke,
) {
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    let total = dx.hypot(dy);
    if !total.is_finite() || total <= 1e-3 {
        return;
    }
    let step = (dash_len + gap_len).max(1.0);
    let ux = dx / total;
    let uy = dy / total;
    let mut t = 0.0_f32;
    let mut iters = 0usize;
    while t < total && iters < 256 {
        let t_end = (t + dash_len).min(total);
        painter.line_segment(
            [
                Pos2::new(a.x + ux * t, a.y + uy * t),
                Pos2::new(a.x + ux * t_end, a.y + uy * t_end),
            ],
            stroke,
        );
        t += step;
        iters += 1;
    }
}

/// Paints toggleable script-space typesetting guides (`Crosshair`, `RuleOfThirds`, `SafeTitle`),
/// respecting active rotation, flip, zoom, and pan. Zero heap allocations.
#[inline]
fn paint_script_guides(
    painter: &egui::Painter,
    video_rect: Rect,
    state: &VideoPanelState,
    palette: &Palette,
    inv_ppp: f32,
) {
    if state.guide_mode == VideoGuideMode::None {
        return;
    }
    let rx = if state.overlay.play_res_x.is_finite() && state.overlay.play_res_x > 0.0 {
        state.overlay.play_res_x
    } else {
        1.0
    };
    let ry = if state.overlay.play_res_y.is_finite() && state.overlay.play_res_y > 0.0 {
        state.overlay.play_res_y
    } else {
        1.0
    };
    let map = |sx: f64, sy: f64| -> Pos2 {
        state
            .overlay
            .script_to_screen_transformed(&state.display, video_rect, sx, sy)
    };
    let stroke = Stroke::new(1.0 * inv_ppp, with_alpha(rgba(palette.focus_ring), 140));
    match state.guide_mode {
        VideoGuideMode::None => {}
        VideoGuideMode::Crosshair => {
            painter.line_segment([map(rx * 0.5, 0.0), map(rx * 0.5, ry)], stroke);
            painter.line_segment([map(0.0, ry * 0.5), map(rx, ry * 0.5)], stroke);
        }
        VideoGuideMode::RuleOfThirds => {
            for frac in [1.0 / 3.0, 2.0 / 3.0] {
                painter.line_segment([map(rx * frac, 0.0), map(rx * frac, ry)], stroke);
                painter.line_segment([map(0.0, ry * frac), map(rx, ry * frac)], stroke);
            }
        }
        VideoGuideMode::SafeTitle => {
            let safe_action = stroke;
            let safe_title = Stroke::new(1.0 * inv_ppp, with_alpha(rgba(palette.warning), 160));
            for (margin, st) in [(0.05, safe_action), (0.10, safe_title)] {
                let x0 = rx * margin;
                let x1 = rx * (1.0 - margin);
                let y0 = ry * margin;
                let y1 = ry * (1.0 - margin);
                let c = [map(x0, y0), map(x1, y0), map(x1, y1), map(x0, y1)];
                for i in 0..4 {
                    paint_dashed_segment(painter, c[i], c[(i + 1) % 4], 5.0, 3.0, st);
                }
            }
        }
    }
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn paint_bspline_run_cold(
    painter: &egui::Painter,
    verts: &[VectorVertex],
    run_start: usize,
    affine: ClipToScreenAffine,
    outline_stroke: Stroke,
    ctrl_col: Color32,
    ctrl_border: Stroke,
    tangent_stroke: Stroke,
    contour_pts: &mut Vec<Pos2>,
    last_anchor: &mut Option<Pos2>,
    pending_c1: &mut Option<Pos2>,
    pending_c2: &mut Option<Pos2>,
) -> usize {
    let anchor_idx = (run_start > 0 && verts[run_start - 1].kind != VectorVertexKind::SplineClose)
        .then_some(run_start - 1);
    let mut run_end = run_start + 1;
    while run_end < verts.len()
        && matches!(
            verts[run_end].kind,
            VectorVertexKind::Spline | VectorVertexKind::SplineExtend
        )
    {
        run_end += 1;
    }
    let closed = verts
        .get(run_end)
        .is_some_and(|nx| nx.kind == VectorVertexKind::SplineClose);

    let mut prev_ctrl = anchor_idx.map(|a| affine.map(verts[a].pos));
    for ctrl_v in &verts[run_start..run_end] {
        let sp = affine.map(ctrl_v.pos);
        painter.circle_filled(sp, 3.5, ctrl_col);
        painter.circle_stroke(sp, 3.5, ctrl_border);
        if let Some(pc) = prev_ctrl {
            paint_dashed_segment(painter, pc, sp, 4.0, 3.0, tangent_stroke);
        }
        prev_ctrl = Some(sp);
    }
    if closed && let (Some(anc), Some(pc)) = (anchor_idx, prev_ctrl) {
        paint_dashed_segment(
            painter,
            pc,
            affine.map(verts[anc].pos),
            4.0,
            3.0,
            tangent_stroke,
        );
    }

    let tail_len = run_end - run_start;
    if let Some(anc) = anchor_idx
        && 1 + tail_len >= 4
    {
        if closed {
            if contour_pts.len() == 1 && anc == run_start - 1 {
                contour_pts.clear();
            } else if contour_pts.len() >= 2 {
                let pts = std::mem::take(contour_pts);
                painter.add(Shape::closed_line(pts, outline_stroke));
            } else {
                contour_pts.clear();
            }
        }
        contour_pts.reserve(tail_len.saturating_mul(12).saturating_add(16));
        let mut pushed_first = false;
        visit_bspline_spans(verts, anc, run_start, run_end, closed, |span| {
            let b0 = affine.map(span.bezier[0]);
            let b1 = affine.map(span.bezier[1]);
            let b2 = affine.map(span.bezier[2]);
            let b3 = affine.map(span.bezier[3]);
            if !pushed_first {
                contour_pts.push(b0);
                pushed_first = true;
            }
            push_cubic_bezier_samples(contour_pts, b0, b1, b2, b3);
        });
        if closed {
            if contour_pts.len() >= 2 {
                let pts = std::mem::take(contour_pts);
                painter.add(Shape::closed_line(pts, outline_stroke));
            } else {
                contour_pts.clear();
            }
            *last_anchor = None;
        } else {
            let end_sp = affine.map(verts[run_end - 1].pos);
            contour_pts.push(end_sp);
            *last_anchor = Some(end_sp);
        }
    } else {
        for ctrl_v in &verts[run_start..run_end] {
            let sp = affine.map(ctrl_v.pos);
            contour_pts.push(sp);
            *last_anchor = Some(sp);
        }
        if closed && contour_pts.len() >= 2 {
            let pts = std::mem::take(contour_pts);
            painter.add(Shape::closed_line(pts, outline_stroke));
            *last_anchor = None;
        }
    }
    *pending_c1 = None;
    *pending_c2 = None;
    if closed { run_end + 1 } else { run_end }
}

#[allow(clippy::too_many_lines)]
fn paint_vector_clip_overlay(
    painter: &egui::Painter,
    video_rect: Rect,
    state: &mut VideoPanelState,
    palette: &Palette,
    outline_stroke: Stroke,
    handle_col: Color32,
    inv_ppp: f32,
) {
    if !state.vclip_path.vertices.is_empty() {
        let affine = ClipToScreenAffine::from_state(state, video_rect);
        let selected_vertex = state.vclip_selected_vertex;
        let verts = &state.vclip_path.vertices;
        let is_single_polyline = matches!(
            verts[0].kind,
            VectorVertexKind::Move | VectorVertexKind::Line
        ) && verts[1..].iter().all(|v| v.kind == VectorVertexKind::Line);

        if is_single_polyline {
            let n = verts.len();
            let mut contour_pts = vec![Pos2::ZERO; n];
            let mesh_arc = state
                .vclip_handles_mesh
                .get_or_insert_with(|| std::sync::Arc::new(Mesh::default()));
            if std::sync::Arc::strong_count(mesh_arc) != 1 {
                *mesh_arc = std::sync::Arc::new(Mesh::default());
            }
            let mesh = std::sync::Arc::make_mut(mesh_arc);
            mesh.texture_id = TextureId::default();
            let uv = egui::epaint::WHITE_UV;
            let blank_v = egui::epaint::Vertex {
                pos: Pos2::ZERO,
                uv,
                color: handle_col,
            };
            mesh.vertices.resize(n * 4, blank_v);

            let target_indices = n * 6;
            if mesh.indices.len() > target_indices {
                mesh.indices.truncate(target_indices);
            } else if mesh.indices.len() < target_indices {
                let old_quads = mesh.indices.len() / 6;
                mesh.indices.truncate(old_quads * 6);
                mesh.indices.reserve(target_indices - mesh.indices.len());
                for q in old_quads..n {
                    let b = (q * 4) as u32;
                    mesh.indices
                        .extend_from_slice(&[b, b + 1, b + 2, b, b + 2, b + 3]);
                }
            }

            let (quads, _) = mesh.vertices.as_chunks_mut::<4>();
            for ((v, dst_pt), quad) in verts.iter().zip(&mut contour_pts).zip(quads) {
                let sp = affine.map(v.pos);
                *dst_pt = sp;
                let x0 = sp.x - 2.5;
                let x1 = sp.x + 2.5;
                let y0 = sp.y - 2.5;
                let y1 = sp.y + 2.5;
                *quad = [
                    egui::epaint::Vertex {
                        pos: Pos2::new(x0, y0),
                        uv,
                        color: handle_col,
                    },
                    egui::epaint::Vertex {
                        pos: Pos2::new(x1, y0),
                        uv,
                        color: handle_col,
                    },
                    egui::epaint::Vertex {
                        pos: Pos2::new(x1, y1),
                        uv,
                        color: handle_col,
                    },
                    egui::epaint::Vertex {
                        pos: Pos2::new(x0, y1),
                        uv,
                        color: handle_col,
                    },
                ];
            }

            if contour_pts.len() >= 2 {
                painter.add(Shape::closed_line(contour_pts, outline_stroke));
            }
            painter.add(Shape::mesh(std::sync::Arc::clone(mesh_arc)));
        } else {
            let ctrl_col = rgba(palette.warning);
            let ctrl_border = Stroke::new(1.0 * inv_ppp, outline_stroke.color);
            let tangent_stroke = Stroke::new(1.0 * inv_ppp, with_alpha(ctrl_col, 170));

            let mesh_arc = state
                .vclip_handles_mesh
                .get_or_insert_with(|| std::sync::Arc::new(Mesh::default()));
            if std::sync::Arc::strong_count(mesh_arc) != 1 {
                *mesh_arc = std::sync::Arc::new(Mesh::default());
            }
            let handles_mesh = std::sync::Arc::make_mut(mesh_arc);
            handles_mesh.texture_id = TextureId::default();
            handles_mesh.vertices.clear();
            handles_mesh.indices.clear();
            handles_mesh.vertices.reserve(verts.len() * 4);
            handles_mesh.indices.reserve(verts.len() * 6);

            let mut contour_pts: Vec<Pos2> = Vec::with_capacity(verts.len() + 1);
            let mut pending_c1: Option<Pos2> = None;
            let mut pending_c2: Option<Pos2> = None;
            let mut last_anchor: Option<Pos2> = None;

            let mut i = 0usize;
            while let Some(&v) = verts.get(i) {
                match v.kind {
                    VectorVertexKind::Line => {
                        let sp = affine.map(v.pos);
                        push_handle_quad(handles_mesh, sp, 2.5, handle_col);
                        contour_pts.push(sp);
                        last_anchor = Some(sp);
                        pending_c1 = None;
                        pending_c2 = None;
                    }
                    VectorVertexKind::Move => {
                        let sp = affine.map(v.pos);
                        push_handle_quad(handles_mesh, sp, 2.5, handle_col);
                        if contour_pts.len() >= 2 {
                            let pts = std::mem::take(&mut contour_pts);
                            painter.add(Shape::closed_line(pts, outline_stroke));
                        } else {
                            contour_pts.clear();
                        }
                        contour_pts.push(sp);
                        last_anchor = Some(sp);
                        pending_c1 = None;
                        pending_c2 = None;
                    }
                    VectorVertexKind::BezierCtrl1 => {
                        let sp = affine.map(v.pos);
                        painter.circle_filled(sp, 3.5, ctrl_col);
                        painter.circle_stroke(sp, 3.5, ctrl_border);
                        if let Some(anchor) = last_anchor {
                            paint_dashed_segment(painter, anchor, sp, 4.0, 3.0, tangent_stroke);
                        }
                        pending_c1 = Some(sp);
                    }
                    VectorVertexKind::BezierCtrl2 => {
                        let sp = affine.map(v.pos);
                        painter.circle_filled(sp, 3.5, ctrl_col);
                        painter.circle_stroke(sp, 3.5, ctrl_border);
                        pending_c2 = Some(sp);
                    }
                    VectorVertexKind::BezierEnd => {
                        let sp = affine.map(v.pos);
                        push_handle_quad(handles_mesh, sp, 2.5, handle_col);
                        if let Some(c2) = pending_c2 {
                            paint_dashed_segment(painter, c2, sp, 4.0, 3.0, tangent_stroke);
                        }
                        if let (Some(p0), Some(c1), Some(c2)) =
                            (last_anchor, pending_c1, pending_c2)
                        {
                            push_cubic_bezier_samples(&mut contour_pts, p0, c1, c2, sp);
                        } else {
                            contour_pts.push(sp);
                        }
                        last_anchor = Some(sp);
                        pending_c1 = None;
                        pending_c2 = None;
                    }
                    VectorVertexKind::Spline | VectorVertexKind::SplineExtend => {
                        i = paint_bspline_run_cold(
                            painter,
                            verts,
                            i,
                            affine,
                            outline_stroke,
                            ctrl_col,
                            ctrl_border,
                            tangent_stroke,
                            &mut contour_pts,
                            &mut last_anchor,
                            &mut pending_c1,
                            &mut pending_c2,
                        );
                        continue;
                    }
                    VectorVertexKind::SplineClose => {}
                }
                i += 1;
            }

            if contour_pts.len() >= 2 {
                painter.add(Shape::closed_line(contour_pts, outline_stroke));
            }
            if !handles_mesh.indices.is_empty() {
                painter.add(Shape::mesh(std::sync::Arc::clone(mesh_arc)));
            }
        }
        if let Some(sel) = selected_vertex
            && let Some(v) = verts.get(sel)
            && v.kind != VectorVertexKind::SplineClose
        {
            let sp = affine.map(v.pos);
            painter.circle_stroke(
                sp,
                6.0,
                Stroke::new(1.5 * inv_ppp, rgba(palette.focus_ring)),
            );
        }
    }

    // Live freehand preview stroke.
    if state.overlay.freehand_scratch.len() >= 2 {
        let pts: Vec<Pos2> = state
            .overlay
            .freehand_scratch
            .iter()
            .map(|p| {
                state
                    .overlay
                    .script_to_screen_transformed(&state.display, video_rect, p.x, p.y)
            })
            .collect();
        painter.add(Shape::line(pts, outline_stroke));
    }
}

const CROSSHAIR_ATLAS_CHARS: [u8; 13] = *b"0123456789-, ";

pub(crate) struct CrosshairGlyph {
    advance: f32,
    vertices: Vec<egui::epaint::Vertex>,
    indices: Vec<u32>,
}

pub(crate) struct CrosshairGlyphAtlas {
    key: (u32, u64, Color32),
    _texture: egui::TextureHandle,
    texture_id: TextureId,
    line_height: f32,
    glyphs: [CrosshairGlyph; 13],
}

pub(crate) struct CrosshairMeshCache {
    ix: i64,
    iy: i64,
    color: Color32,
    ppp_bits: u32,
    epoch: u64,
    left_bits: u32,
    top_bits: u32,
    pub(crate) mesh: std::sync::Arc<Mesh>,
}

#[inline]
const fn crosshair_glyph_index(b: u8) -> Option<usize> {
    match b {
        b'0'..=b'9' => Some((b - b'0') as usize),
        b'-' => Some(10),
        b',' => Some(11),
        b' ' => Some(12),
        _ => None,
    }
}

#[allow(clippy::too_many_lines)]
fn ensure_crosshair_glyph_atlas(
    painter: &egui::Painter,
    slot: &mut Option<std::sync::Arc<CrosshairGlyphAtlas>>,
    ppp_bits: u32,
    epoch: u64,
    text_col: Color32,
) -> std::sync::Arc<CrosshairGlyphAtlas> {
    #[derive(Clone, Copy)]
    struct PackedCell {
        u0: usize,
        v0: usize,
        gw: usize,
        gh: usize,
        dst_x: usize,
        dst_y: usize,
    }

    let key = (ppp_bits, epoch, text_col);
    if let Some(atlas) = slot.as_ref()
        && atlas.key == key
    {
        return std::sync::Arc::clone(atlas);
    }
    let font = egui::FontId::monospace(11.0);
    let mut line_height = 12.0_f32;
    let galleys: [std::sync::Arc<egui::Galley>; 13] = std::array::from_fn(|i| {
        let mut s = String::with_capacity(1);
        s.push(char::from(CROSSHAIR_ATLAS_CHARS[i]));
        let g = painter.layout_no_wrap(s, font.clone(), text_col);
        line_height = line_height.max(g.size().y);
        g
    });

    let font_img = painter.ctx().fonts_mut(|f| f.image());
    let [fw, fh] = font_img.size;
    let valid_font_img = fw > 0 && fh > 0 && font_img.pixels.len() >= fw.saturating_mul(fh);

    let mut cells: [Option<PackedCell>; 13] = [None; 13];
    let mut cur_x = 0usize;
    let mut max_cell_h = 0usize;

    if valid_font_img {
        for (i, g) in galleys.iter().enumerate() {
            let mut min_u = f32::INFINITY;
            let mut min_v = f32::INFINITY;
            let mut max_u = f32::NEG_INFINITY;
            let mut max_v = f32::NEG_INFINITY;
            let mut has_verts = false;
            for row in &g.rows {
                for v in &row.row.visuals.mesh.vertices {
                    has_verts = true;
                    min_u = min_u.min(v.uv.x);
                    min_v = min_v.min(v.uv.y);
                    max_u = max_u.max(v.uv.x);
                    max_v = max_v.max(v.uv.y);
                }
            }
            if has_verts && min_u.is_finite() && min_v.is_finite() && max_u > min_u && max_v > min_v
            {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let u0 = (min_u.floor().max(0.0) as usize).min(fw);
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let v0 = (min_v.floor().max(0.0) as usize).min(fh);
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let u1 = (max_u.ceil().max(0.0) as usize).min(fw);
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let v1 = (max_v.ceil().max(0.0) as usize).min(fh);
                let gw = u1.saturating_sub(u0);
                let gh = v1.saturating_sub(v0);
                if gw > 0 && gh > 0 {
                    // 1 px transparent margin on all sides -> 2 px gutter between cells.
                    let dst_x = cur_x + 1;
                    let dst_y = 1;
                    cur_x += gw + 2;
                    max_cell_h = max_cell_h.max(gh + 2);
                    cells[i] = Some(PackedCell {
                        u0,
                        v0,
                        gw,
                        gh,
                        dst_x,
                        dst_y,
                    });
                }
            }
        }
    }

    let packed_w = cur_x.max(16);
    let packed_h = max_cell_h.max(16);
    let mut packed_img = egui::ColorImage::filled([packed_w, packed_h], Color32::TRANSPARENT);
    if valid_font_img {
        for cell in cells.iter().flatten() {
            for sy in 0..cell.gh {
                let src_row = (cell.v0 + sy) * fw + cell.u0;
                let dst_row = (cell.dst_y + sy) * packed_w + cell.dst_x;
                packed_img.pixels[dst_row..dst_row + cell.gw]
                    .copy_from_slice(&font_img.pixels[src_row..src_row + cell.gw]);
            }
        }
    }

    let tex = painter.ctx().load_texture(
        "hlouis_crosshair_glyph_atlas",
        packed_img,
        egui::TextureOptions::LINEAR,
    );
    let texture_id = tex.id();
    let atlas_width = packed_w as f32;
    let atlas_height = packed_h as f32;

    let glyphs = std::array::from_fn(|i| {
        let g = &galleys[i];
        let advance = g.size().x;
        let mut vertices = Vec::new();
        let mut indices = Vec::new();
        if let Some(cell) = cells[i] {
            let src_left = cell.u0 as f32;
            let src_top = cell.v0 as f32;
            let dst_left = cell.dst_x as f32;
            let dst_top = cell.dst_y as f32;
            for row in &g.rows {
                let row_mesh = &row.row.visuals.mesh;
                if !row_mesh.vertices.is_empty() {
                    let base = u32::try_from(vertices.len()).unwrap_or(0);
                    let row_off = row.pos.to_vec2();
                    for v in &row_mesh.vertices {
                        let uv = Pos2::new(
                            ((dst_left + (v.uv.x - src_left)) / atlas_width).clamp(0.0, 1.0),
                            ((dst_top + (v.uv.y - src_top)) / atlas_height).clamp(0.0, 1.0),
                        );
                        vertices.push(egui::epaint::Vertex {
                            pos: v.pos + row_off,
                            uv,
                            color: if v.color == Color32::PLACEHOLDER {
                                text_col
                            } else {
                                v.color
                            },
                        });
                    }
                    for &ix in &row_mesh.indices {
                        indices.push(base + ix);
                    }
                }
            }
        }
        CrosshairGlyph {
            advance,
            vertices,
            indices,
        }
    });
    let atlas = std::sync::Arc::new(CrosshairGlyphAtlas {
        key,
        _texture: tex,
        texture_id,
        line_height,
        glyphs,
    });
    *slot = Some(std::sync::Arc::clone(&atlas));
    atlas
}

/// Paints the active visual tool overlay onto `painter` inside `video_rect`.
#[allow(clippy::too_many_lines)]
pub(crate) fn paint_visual_overlay_impl(
    painter: &egui::Painter,
    video_rect: Rect,
    state: &mut VideoPanelState,
    palette: &Palette,
    pixels_per_point: f32,
    draw_tools: bool,
) {
    if !video_rect.is_finite() || video_rect.width() <= 0.0 || video_rect.height() <= 0.0 {
        return;
    }
    let ppp = if pixels_per_point.is_finite() {
        pixels_per_point.clamp(0.5, 16.0)
    } else {
        1.0
    };
    let inv_ppp = 1.0 / ppp;
    let outline_stroke = Stroke::new(1.5 * inv_ppp, rgba(palette.overlay_clip_outline));
    let handle_col = rgba(palette.overlay_handle);
    let cross_stroke = Stroke::new(1.0 * inv_ppp, rgba(palette.overlay_cross));

    if state.show_overscan {
        paint_overscan_mask(painter, video_rect, palette, inv_ppp);
    }
    paint_script_guides(painter, video_rect, state, palette, inv_ppp);
    if state.tracker_overlay.is_some() {
        paint_tracker_quad_overlay(painter, video_rect, state, palette, inv_ppp);
    }
    if !draw_tools {
        return;
    }

    match state.active_tool {
        ActiveVisualTool::Cross => {
            // Aegisub Standard mode: draw crosshair + script coordinates ONLY while hovering
            // over the video frame; draw nothing when the pointer leaves.
            if let Some([sx, sy]) = state.overlay.hover_script_pos {
                let center =
                    state
                        .overlay
                        .script_to_screen_transformed(&state.display, video_rect, sx, sy);
                if video_rect.contains(center) {
                    let cx = snap_px(center.x, ppp);
                    let cy = snap_px(center.y, ppp);
                    painter.line_segment(
                        [
                            Pos2::new(video_rect.left(), cy),
                            Pos2::new(video_rect.right(), cy),
                        ],
                        cross_stroke,
                    );
                    painter.line_segment(
                        [
                            Pos2::new(cx, video_rect.top()),
                            Pos2::new(cx, video_rect.bottom()),
                        ],
                        cross_stroke,
                    );
                    let ix = sx.round() as i64;
                    let iy = sy.round() as i64;
                    let text_col = rgba(palette.text_primary);
                    let epoch = state.crosshair_epoch.sync(painter.ctx());
                    let ppp_bits = ppp.to_bits();
                    let atlas = ensure_crosshair_glyph_atlas(
                        painter,
                        &mut state.crosshair_glyph_atlas,
                        ppp_bits,
                        epoch,
                        text_col,
                    );
                    state.crosshair_buf.clear();
                    let _ = write!(state.crosshair_buf, "{ix}, {iy}");
                    let mut text_w = 0.0_f32;
                    let mut vert_count = 0usize;
                    let mut idx_count = 0usize;
                    for &b in state.crosshair_buf.as_bytes() {
                        if let Some(gi) = crosshair_glyph_index(b) {
                            let gl = &atlas.glyphs[gi];
                            text_w += gl.advance;
                            vert_count += gl.vertices.len();
                            idx_count += gl.indices.len();
                        }
                    }
                    let pad = Vec2::new(4.0, 2.0);
                    let box_size = Vec2::new(text_w, atlas.line_height) + pad * 2.0;
                    let mut lx = cx + 8.0;
                    if lx + box_size.x > video_rect.right() - 2.0 {
                        lx = (cx - 8.0 - box_size.x).max(video_rect.left() + 2.0);
                    }
                    let mut ly = cy + 8.0;
                    if ly + box_size.y > video_rect.bottom() - 2.0 {
                        ly = (cy - 8.0 - box_size.y).max(video_rect.top() + 2.0);
                    }
                    let bg_rect = Rect::from_min_size(Pos2::new(lx, ly), box_size);
                    painter.rect_filled(bg_rect, 2.0, with_alpha(rgba(palette.window_bg), 220));
                    let text_origin = bg_rect.min + pad;
                    let left_bits = text_origin.x.to_bits();
                    let top_bits = text_origin.y.to_bits();
                    let mesh_arc = match &state.crosshair_mesh_cache {
                        Some(cached)
                            if cached.ix == ix
                                && cached.iy == iy
                                && cached.color == text_col
                                && cached.ppp_bits == ppp_bits
                                && cached.epoch == epoch
                                && cached.left_bits == left_bits
                                && cached.top_bits == top_bits =>
                        {
                            std::sync::Arc::clone(&cached.mesh)
                        }
                        _ => {
                            let mut mesh = Mesh::with_texture(atlas.texture_id);
                            mesh.vertices.reserve(vert_count);
                            mesh.indices.reserve(idx_count);
                            let mut pen_x = text_origin.x;
                            let pen_y = text_origin.y;
                            for &b in state.crosshair_buf.as_bytes() {
                                if let Some(gi) = crosshair_glyph_index(b) {
                                    let gl = &atlas.glyphs[gi];
                                    if !gl.vertices.is_empty() {
                                        let base = u32::try_from(mesh.vertices.len()).unwrap_or(0);
                                        let offset = Vec2::new(pen_x, pen_y);
                                        for v in &gl.vertices {
                                            mesh.vertices.push(egui::epaint::Vertex {
                                                pos: v.pos + offset,
                                                uv: v.uv,
                                                color: v.color,
                                            });
                                        }
                                        for &idx in &gl.indices {
                                            mesh.indices.push(base + idx);
                                        }
                                    }
                                    pen_x += gl.advance;
                                }
                            }
                            let arc = std::sync::Arc::new(mesh);
                            state.crosshair_mesh_cache = Some(CrosshairMeshCache {
                                ix,
                                iy,
                                color: text_col,
                                ppp_bits,
                                epoch,
                                left_bits,
                                top_bits,
                                mesh: std::sync::Arc::clone(&arc),
                            });
                            arc
                        }
                    };
                    if !mesh_arc.indices.is_empty() {
                        painter.add(Shape::Mesh(mesh_arc));
                    }
                }
            }
        }
        ActiveVisualTool::Drag => {
            if state.overlay.has_move {
                let p1 = state.overlay.script_to_screen_transformed(
                    &state.display,
                    video_rect,
                    state.overlay.move_p1[0],
                    state.overlay.move_p1[1],
                );
                let p2 = state.overlay.script_to_screen_transformed(
                    &state.display,
                    video_rect,
                    state.overlay.move_p2[0],
                    state.overlay.move_p2[1],
                );
                let dur_ms = state
                    .active_line_end_ms
                    .saturating_sub(state.active_line_start_ms);
                let cur_script = if dur_ms > 0 {
                    let mv = MoveTag {
                        p1: V2::new(state.overlay.move_p1[0], state.overlay.move_p1[1]),
                        p2: V2::new(state.overlay.move_p2[0], state.overlay.move_p2[1]),
                        t1: state.overlay.move_t1,
                        t2: state.overlay.move_t2,
                    };
                    let rel_ms = state
                        .current_video_time_ms
                        .saturating_sub(state.active_line_start_ms);
                    interpolate_move_pos(&mv, rel_ms, dur_ms)
                } else {
                    V2::new(state.drag_pos[0], state.drag_pos[1])
                };
                let cur = state.overlay.script_to_screen_transformed(
                    &state.display,
                    video_rect,
                    cur_script.x,
                    cur_script.y,
                );
                let start_col = rgba(palette.grid_cps_ok);
                let end_col = rgba(palette.error);
                paint_dashed_segment(painter, p1, p2, 6.0, 4.0, outline_stroke);
                // Arrowhead at P2 showing trajectory direction P1 -> P2.
                let dir_x = p2.x - p1.x;
                let dir_y = p2.y - p1.y;
                let dist = dir_x.hypot(dir_y);
                if dist > 14.0 && dist.is_finite() {
                    let ux = dir_x / dist;
                    let uy = dir_y / dist;
                    let px = -uy;
                    let py = ux;
                    let tip = Pos2::new(p2.x - ux * 6.0, p2.y - uy * 6.0);
                    let wing_a =
                        Pos2::new(tip.x - ux * 8.0 + px * 4.5, tip.y - uy * 8.0 + py * 4.5);
                    let wing_b =
                        Pos2::new(tip.x - ux * 8.0 - px * 4.5, tip.y - uy * 8.0 - py * 4.5);
                    painter.line_segment([tip, wing_a], outline_stroke);
                    painter.line_segment([tip, wing_b], outline_stroke);
                }
                painter.circle_stroke(p1, 6.0, Stroke::new(1.5 * inv_ppp, start_col));
                painter.circle_filled(p1, 3.0, start_col);
                painter.circle_stroke(p2, 6.0, Stroke::new(1.5 * inv_ppp, end_col));
                painter.circle_filled(p2, 3.0, end_col);
                painter.circle_stroke(cur, 5.0, Stroke::new(1.2 * inv_ppp, handle_col));
                painter.circle_filled(cur, 3.0, handle_col);
            } else {
                let p = state.overlay.script_to_screen_transformed(
                    &state.display,
                    video_rect,
                    state.drag_pos[0],
                    state.drag_pos[1],
                );
                painter.circle_stroke(p, 6.0, outline_stroke);
                painter.circle_filled(p, 3.0, handle_col);
            }
        }
        ActiveVisualTool::RotateZ => {
            let (orig, ex, ey) = rotate_z_screen_basis(&state.overlay, &state.display, video_rect);
            let rad = (video_rect.height().min(video_rect.width()) * 0.22).clamp(24.0, 96.0);
            painter.circle_stroke(orig, rad, outline_stroke);
            let theta = (state.overlay.rot_z as f32).to_radians();
            let arm = orig + (ex * theta.cos() - ey * theta.sin()) * rad;
            painter.line_segment([orig, arm], outline_stroke);
            painter.circle_filled(orig, 4.0, rgba(palette.warning));
            painter.circle_filled(arm, 3.5, handle_col);
        }
        ActiveVisualTool::RotateXY => {
            let orig = state.overlay.script_to_screen_transformed(
                &state.display,
                video_rect,
                state.overlay.origin_pos[0],
                state.overlay.origin_pos[1],
            );
            let r = 42.0_f32;
            painter.line_segment(
                [Pos2::new(orig.x - r, orig.y), Pos2::new(orig.x + r, orig.y)],
                Stroke::new(1.4 * inv_ppp, rgba(palette.error)),
            );
            painter.line_segment(
                [Pos2::new(orig.x, orig.y - r), Pos2::new(orig.x, orig.y + r)],
                Stroke::new(1.4 * inv_ppp, rgba(palette.grid_cps_ok)),
            );
            painter.circle_stroke(orig, 6.0, outline_stroke);
            painter.circle_filled(orig, 3.5, rgba(palette.warning));
        }
        ActiveVisualTool::Scale => {
            let p = state.overlay.script_to_screen_transformed(
                &state.display,
                video_rect,
                state.drag_pos[0],
                state.drag_pos[1],
            );
            let sx = ((state.overlay.scale_x as f32) * 0.4).clamp(12.0, 120.0);
            let sy = ((state.overlay.scale_y as f32) * 0.4).clamp(12.0, 120.0);
            let box_r = Rect::from_center_size(p, Vec2::new(sx, sy));
            painter.rect_stroke(box_r, 0.0, outline_stroke, egui::StrokeKind::Inside);
            painter.circle_filled(box_r.right_bottom(), 4.0, handle_col);
        }
        ActiveVisualTool::RectClip => {
            let tl = state.overlay.script_to_screen_transformed(
                &state.display,
                video_rect,
                state.rect_clip[0],
                state.rect_clip[1],
            );
            let br = state.overlay.script_to_screen_transformed(
                &state.display,
                video_rect,
                state.rect_clip[2],
                state.rect_clip[3],
            );
            let r = Rect::from_two_pos(tl, br);
            if state.overlay.rect_clip_inverted {
                painter.rect_filled(r, 0.0, with_alpha(rgba(palette.error), 42));
            }
            painter.rect_stroke(r, 0.0, outline_stroke, egui::StrokeKind::Inside);
            for corner in [
                r.left_top(),
                r.right_top(),
                r.right_bottom(),
                r.left_bottom(),
            ] {
                painter.circle_filled(corner, 3.5, handle_col);
            }
        }
        ActiveVisualTool::VectorClip => {
            paint_vector_clip_overlay(
                painter,
                video_rect,
                state,
                palette,
                outline_stroke,
                handle_col,
                inv_ppp,
            );
        }
        ActiveVisualTool::Perspective => {
            let (qs, center_scr, ring_r) = perspective_screen_center_and_ring_r(state, video_rect);
            let qpts: [V2; 4] = std::array::from_fn(|i| {
                V2::new(state.perspective_quad[i][0], state.perspective_quad[i][1])
            });
            let hw = state.perspective_ref_half[0].max(1.0);
            let hh = state.perspective_ref_half[1].max(1.0);
            let homog = solve_planar_homography(qpts, hw, hh);
            let edge_stroke = if homog.is_some() {
                outline_stroke
            } else {
                Stroke::new(1.5 * inv_ppp, rgba(palette.error))
            };
            let fill_col = with_alpha(rgba(palette.focus_ring), 24);
            let mut fill_mesh = Mesh::default();
            let uv = egui::epaint::WHITE_UV;
            for p in qs {
                fill_mesh.vertices.push(egui::epaint::Vertex {
                    pos: p,
                    uv,
                    color: fill_col,
                });
            }
            fill_mesh.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
            painter.add(Shape::mesh(fill_mesh));

            // 3x3 inner perspective grid subdivisions via true 2D projective homography.
            let grid_stroke = Stroke::new(1.0 * inv_ppp, with_alpha(rgba(palette.focus_ring), 130));
            if let Some(h) = homog {
                for frac in [-1.0 / 3.0, 1.0 / 3.0] {
                    let ly = hh * frac;
                    if let (Some(a), Some(b)) = (h.project(-hw, ly), h.project(hw, ly)) {
                        let pa = state.overlay.script_to_screen_transformed(
                            &state.display,
                            video_rect,
                            a.x,
                            a.y,
                        );
                        let pb = state.overlay.script_to_screen_transformed(
                            &state.display,
                            video_rect,
                            b.x,
                            b.y,
                        );
                        painter.line_segment([pa, pb], grid_stroke);
                    }
                    let lx = hw * frac;
                    if let (Some(a), Some(b)) = (h.project(lx, -hh), h.project(lx, hh)) {
                        let pa = state.overlay.script_to_screen_transformed(
                            &state.display,
                            video_rect,
                            a.x,
                            a.y,
                        );
                        let pb = state.overlay.script_to_screen_transformed(
                            &state.display,
                            video_rect,
                            b.x,
                            b.y,
                        );
                        painter.line_segment([pa, pb], grid_stroke);
                    }
                }
            } else {
                let lerp2 = |a: Pos2, b: Pos2, t: f32| {
                    Pos2::new(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t)
                };
                for step in 1..3 {
                    let t = step as f32 / 3.0;
                    painter.line_segment(
                        [lerp2(qs[0], qs[1], t), lerp2(qs[3], qs[2], t)],
                        grid_stroke,
                    );
                    painter.line_segment(
                        [lerp2(qs[0], qs[3], t), lerp2(qs[1], qs[2], t)],
                        grid_stroke,
                    );
                }
            }
            // Outer quad wireframe.
            for i in 0..4 {
                painter.line_segment([qs[i], qs[(i + 1) % 4]], edge_stroke);
            }
            // Outer Z-rotation ring around projected center + rotation handle.
            let ring_col = if state.overlay.drag_persp_ring {
                rgba(palette.warning)
            } else {
                with_alpha(rgba(palette.focus_ring), 150)
            };
            painter.circle_stroke(center_scr, ring_r, Stroke::new(1.2 * inv_ppp, ring_col));
            let top_edge_mid = Pos2::new(
                f32::midpoint(qs[0].x, qs[1].x),
                f32::midpoint(qs[0].y, qs[1].y),
            );
            let dx = top_edge_mid.x - center_scr.x;
            let dy = top_edge_mid.y - center_scr.y;
            let dlen = dx.hypot(dy).max(1e-3);
            let ring_handle = Pos2::new(
                center_scr.x + (dx / dlen) * ring_r,
                center_scr.y + (dy / dlen) * ring_r,
            );
            painter.circle_filled(ring_handle, 4.0, ring_col);
            // 4 draggable corner handles.
            for (i, p) in qs.iter().enumerate() {
                let r = if state.overlay.drag_persp_corner == Some(i) {
                    5.5
                } else {
                    4.0
                };
                painter.circle_filled(*p, r, handle_col);
            }
        }
    }
}

fn point_in_quad_screen(p: Pos2, qs: [Pos2; 4]) -> bool {
    let mut pos_sign = false;
    let mut neg_sign = false;
    for i in 0..4 {
        let a = qs[i];
        let b = qs[(i + 1) % 4];
        let cross = (b.x - a.x) * (p.y - a.y) - (b.y - a.y) * (p.x - a.x);
        if cross > 1e-3 {
            pos_sign = true;
        } else if cross < -1e-3 {
            neg_sign = true;
        }
    }
    !(pos_sign && neg_sign)
}

#[allow(clippy::too_many_arguments)]
fn handle_tracker_quad_interaction(
    resp: &Response,
    press_origin: Option<Pos2>,
    drag_started: bool,
    dragged: bool,
    drag_ended: bool,
    video_rect: Rect,
    state: &mut VideoPanelState,
) -> Option<VideoPanelAction> {
    let mut ov = state.tracker_overlay?;
    let (uw, uh) = upright_video_dims(&state.display);
    let mut action = None;

    if drag_started && let Some(cur) = resp.interact_pointer_pos() {
        let pos = press_origin.unwrap_or(cur);
        let qs: [Pos2; 4] =
            std::array::from_fn(|i| tracker_quad_to_screen(&state.display, video_rect, ov.quad[i]));
        let mut hit = None;
        for (i, &c) in qs.iter().enumerate() {
            if pos.distance(c) <= 12.0 {
                hit = Some(i);
                break;
            }
        }
        if hit.is_none() && point_in_quad_screen(pos, qs) {
            hit = Some(4);
        }
        state.tracker_drag_idx = hit;
        state.overlay.tracker_drag_start_quad = hit.map(|_| ov.quad);
        let vp = screen_to_tracker_quad_unclamped(&state.display, video_rect, pos);
        state.tracker_drag_last_video = Some([vp[0].clamp(0.0, uw), vp[1].clamp(0.0, uh)]);
    }

    if dragged
        && let Some(drag_idx) = state.tracker_drag_idx
        && let Some(pos) = resp.interact_pointer_pos()
    {
        let vp = screen_to_tracker_quad_unclamped(&state.display, video_rect, pos);
        let vx = vp[0].clamp(0.0, uw);
        let vy = vp[1].clamp(0.0, uh);
        if drag_idx < 4 {
            ov.quad[drag_idx] = [vx, vy];
        } else if let Some([lx, ly]) = state.tracker_drag_last_video {
            let dx = vx - lx;
            let dy = vy - ly;
            for pt in &mut ov.quad {
                pt[0] = (pt[0] + dx).clamp(0.0, uw);
                pt[1] = (pt[1] + dy).clamp(0.0, uh);
            }
        }
        state.tracker_drag_last_video = Some([vx, vy]);
        ov.confidence_tier = None;
        state.tracker_overlay = Some(ov);
        action = Some(VideoPanelAction::SignTrackerQuadEdited);
    }

    if drag_ended && state.tracker_drag_idx.is_some() {
        state.tracker_drag_idx = None;
        state.tracker_drag_last_video = None;
    }

    action
}

fn paint_tracker_quad_overlay(
    painter: &egui::Painter,
    video_rect: Rect,
    state: &VideoPanelState,
    palette: &Palette,
    inv_ppp: f32,
) {
    let Some(ov) = state.tracker_overlay else {
        return;
    };
    let qs: [Pos2; 4] =
        std::array::from_fn(|i| tracker_quad_to_screen(&state.display, video_rect, ov.quad[i]));
    let col = match ov.confidence_tier {
        Some(0) => rgba(palette.grid_cps_ok),
        Some(1) => rgba(palette.warning),
        Some(2) => rgba(palette.error),
        _ => rgba(palette.focus_ring),
    };
    let mut fill_mesh = Mesh::default();
    let fill_col = with_alpha(col, 24);
    for p in qs {
        fill_mesh.vertices.push(egui::epaint::Vertex {
            pos: p,
            uv: egui::epaint::WHITE_UV,
            color: fill_col,
        });
    }
    fill_mesh.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
    painter.add(Shape::mesh(fill_mesh));

    let edge_stroke = Stroke::new(1.75 * inv_ppp, col);
    for i in 0..4 {
        painter.line_segment([qs[i], qs[(i + 1) % 4]], edge_stroke);
    }
    for (i, &p) in qs.iter().enumerate() {
        let r = if state.tracker_drag_idx == Some(i) {
            5.5
        } else {
            4.2
        };
        painter.rect_filled(Rect::from_center_size(p, Vec2::splat(r * 2.0)), 1.5, col);
        painter.rect_stroke(
            Rect::from_center_size(p, Vec2::splat(r * 2.0)),
            1.5,
            Stroke::new(1.0 * inv_ppp, rgba(palette.text_primary)),
            egui::StrokeKind::Inside,
        );
    }
}
