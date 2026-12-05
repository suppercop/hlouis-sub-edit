//! Interactive visual typesetting overlay state, coordinate transforms, input handling,
//! hotkeys, and painting for all 8 visual tools (`ui-video`).
//!
//! Zero heap allocations on the drag hot path: all scratch buffers (`vclip_tag_scratch`,
//! `freehand_scratch`) are pre-allocated and reused across frames.

use crate::{ActiveVisualTool, VideoPanelAction, VideoPanelState, with_alpha};
use egui::{Color32, Key, Mesh, Pos2, Rect, Response, Shape, Stroke, Ui, Vec2};
use i18n_catalog::Catalog;
use theme::Palette;
use ui_theme::{rgba, snap_px};
use video_geometry::{AspectRatioMode, Rotation, VideoDisplayState};
use visual_tools::vector_clip::{VectorClipMode, VectorVertexKind};
use visual_tools::{
    Modifiers, Vec2 as V2, compute_frxy_deg, compute_frz_deg, compute_scale_pct, constrained_delta,
};

#[inline]
const fn has_view_transform(display: &VideoDisplayState) -> bool {
    !matches!(display.rotation, Rotation::Deg0) || display.flip_h || display.flip_v
}

/// Precomputed 2D affine map from vector-clip coordinates directly to screen coordinates.
#[derive(Clone, Copy)]
pub(crate) struct ClipToScreenAffine {
    ox: f32,
    oy: f32,
    m00: f32,
    m01: f32,
    m10: f32,
    m11: f32,
}

impl ClipToScreenAffine {
    #[inline]
    pub(crate) fn from_state(state: &VideoPanelState, video_rect: Rect) -> Self {
        let inv_clip_scale = 1.0 / state.vclip_path.coord_scale().max(1e-9);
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
        if !has_view_transform(&state.display) {
            let sx = (inv_clip_scale / rx) as f32 * video_rect.width();
            let sy = (inv_clip_scale / ry) as f32 * video_rect.height();
            return Self {
                ox: video_rect.left(),
                oy: video_rect.top(),
                m00: sx,
                m01: 0.0,
                m10: 0.0,
                m11: sy,
            };
        }
        let aligned = display_aligned_to_rect(&state.display, video_rect);
        let p0 = aligned.video_to_screen(V2::new(0.0, 0.0));
        let px = aligned.video_to_screen(V2::new(aligned.video_w, 0.0));
        let py = aligned.video_to_screen(V2::new(0.0, aligned.video_h));
        let sx = inv_clip_scale / rx;
        let sy = inv_clip_scale / ry;
        Self {
            ox: p0.x as f32,
            oy: p0.y as f32,
            m00: ((px.x - p0.x) * sx) as f32,
            m01: ((py.x - p0.x) * sy) as f32,
            m10: ((px.y - p0.y) * sx) as f32,
            m11: ((py.y - p0.y) * sy) as f32,
        }
    }

    #[inline]
    pub(crate) fn map(self, pos: V2) -> Pos2 {
        let x = pos.x as f32;
        let y = pos.y as f32;
        Pos2::new(
            self.ox + x * self.m00 + y * self.m01,
            self.oy + x * self.m10 + y * self.m11,
        )
    }
}

/// Builds a [`VideoDisplayState`] whose rendered `video_rect` matches `video_rect` exactly so
/// [`VideoDisplayState::video_to_screen`] and [`VideoDisplayState::screen_to_video`] map
/// video coordinates into `video_rect` with full rotation and horizontal/vertical flip support.
#[inline]
fn display_aligned_to_rect(display: &VideoDisplayState, video_rect: Rect) -> VideoDisplayState {
    let vw = if display.video_w.is_finite() && display.video_w > 0.0 {
        display.video_w
    } else {
        1.0
    };
    let vh = if display.video_h.is_finite() && display.video_h > 0.0 {
        display.video_h
    } else {
        1.0
    };
    let rw = f64::from(video_rect.width().max(1.0));
    let rh = f64::from(video_rect.height().max(1.0));

    let (aspect, zoom) = match display.rotation {
        Rotation::Deg0 | Rotation::Deg180 => (rw / rh, rh / vh),
        Rotation::Deg90 | Rotation::Deg270 => (rh / rw, rw / vh),
    };

    let mut aligned = VideoDisplayState::new(vw, vh, rw, rh);
    aligned.aspect_mode = AspectRatioMode::Custom(aspect);
    aligned.zoom = zoom;
    aligned.pan = V2::new(f64::from(video_rect.left()), f64::from(video_rect.top()));
    aligned.rotation = display.rotation;
    aligned.flip_h = display.flip_h;
    aligned.flip_v = display.flip_v;
    aligned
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
    /// Reusable buffer holding the formatted `\clip(...)` / `\iclip(...)` vector tag.
    pub vclip_tag_scratch: String,

    drag_active: bool,
    drag_start_script: V2,
    drag_start_pos: [f64; 2],
    drag_start_move_p1: [f64; 2],
    drag_start_move_p2: [f64; 2],
    drag_move_target: OverlayMoveTarget,
    drag_origin_mode: bool,
    drag_start_rot: [f64; 3],
    drag_start_scale: [f64; 2],
    drag_rect_handle: OverlayRectHandle,
    drag_start_rect: [f64; 4],
    drag_persp_corner: Option<usize>,
    drag_start_quad: [[f64; 2]; 4],
    freehand_scratch: Vec<V2>,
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
            vclip_tag_scratch: String::with_capacity(8192),
            drag_active: false,
            drag_start_script: V2::new(0.0, 0.0),
            drag_start_pos: [rx * 0.5, ry * 0.5],
            drag_start_move_p1: [rx * 0.25, ry * 0.5],
            drag_start_move_p2: [rx * 0.75, ry * 0.5],
            drag_move_target: OverlayMoveTarget::Both,
            drag_origin_mode: false,
            drag_start_rot: [0.0; 3],
            drag_start_scale: [100.0, 100.0],
            drag_rect_handle: OverlayRectHandle::None,
            drag_start_rect: [0.0, 0.0, rx, ry],
            drag_persp_corner: None,
            drag_start_quad: [
                [rx * 0.35, ry * 0.40],
                [rx * 0.65, ry * 0.40],
                [rx * 0.65, ry * 0.60],
                [rx * 0.35, ry * 0.60],
            ],
            freehand_scratch: Vec::with_capacity(256),
        }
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
        self.freehand_scratch.clear();
        if !was_freehand {
            self.pending_events
                .push(VisualOverlayEvent::DragEnd { tool: prev_tool });
        }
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
    /// rotation and horizontal/vertical flip from `display` via [`VideoDisplayState::video_to_screen`].
    #[inline]
    #[must_use]
    pub fn script_to_screen_transformed(
        &self,
        display: &VideoDisplayState,
        video_rect: Rect,
        sx: f64,
        sy: f64,
    ) -> Pos2 {
        if !has_view_transform(display) {
            return self.script_to_screen(video_rect, sx, sy);
        }
        let aligned = display_aligned_to_rect(display, video_rect);
        let rx = self.play_res_x.max(1.0);
        let ry = self.play_res_y.max(1.0);
        let vp = V2::new((sx / rx) * aligned.video_w, (sy / ry) * aligned.video_h);
        let sp = aligned.video_to_screen(vp);
        Pos2::new(sp.x as f32, sp.y as f32)
    }

    /// Maps screen `pos` inside `video_rect` back to script coordinates, inverting any active
    /// rotation and horizontal/vertical flip from `display` via [`VideoDisplayState::screen_to_video`].
    #[inline]
    #[must_use]
    pub fn screen_to_script_transformed(
        &self,
        display: &VideoDisplayState,
        video_rect: Rect,
        pos: Pos2,
    ) -> V2 {
        if !has_view_transform(display) {
            return self.screen_to_script(video_rect, pos);
        }
        let aligned = display_aligned_to_rect(display, video_rect);
        let vp = aligned.screen_to_video(V2::new(f64::from(pos.x), f64::from(pos.y)));
        let rx = self.play_res_x.max(1.0);
        let ry = self.play_res_y.max(1.0);
        V2::new((vp.x / aligned.video_w) * rx, (vp.y / aligned.video_h) * ry)
    }
}

/// Handles visual tool keyboard shortcuts when no text box or focusable widget owns keyboard focus.
pub(crate) fn handle_visual_tool_hotkeys(ui: &Ui, state: &mut VideoPanelState) -> bool {
    if ui.ctx().egui_wants_keyboard_input() || ui.ctx().memory(|m| m.focused().is_some()) {
        return false;
    }
    let mut handled = false;
    ui.ctx().input(|inp| {
        if inp.modifiers.ctrl || inp.modifiers.alt || inp.modifiers.command || inp.modifiers.shift {
            return;
        }
        if inp.key_pressed(Key::S) {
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
            }
        }
    });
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
    let Some(idx) = state.dragging_vertex else {
        return false;
    };
    let spos = state
        .overlay
        .screen_to_script_transformed(&state.display, video_rect, screen_pos);
    let cpos = state.vclip_path.script_to_clip(spos);
    state.vclip_path.drag_vertex(idx, cpos);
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

    let (mods, press_origin) = ui.ctx().input(|i| {
        (
            Modifiers {
                shift: i.modifiers.shift,
                ctrl: i.modifiers.ctrl,
                alt: i.modifiers.alt,
            },
            i.pointer.press_origin(),
        )
    });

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
            if resp.drag_started()
                && let Some(cur_pos) = resp.interact_pointer_pos()
            {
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
            if resp.dragged()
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
            if resp.drag_stopped() && state.overlay.drag_active {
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
            if resp.drag_started()
                && let Some(cur_pos) = resp.interact_pointer_pos()
            {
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
            if resp.dragged()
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
                    // Use screen-space vectors around origin so anamorphic DAR stays visually accurate.
                    let orig_scr = state.overlay.script_to_screen_transformed(
                        &state.display,
                        video_rect,
                        state.overlay.origin_pos[0],
                        state.overlay.origin_pos[1],
                    );
                    let deg = compute_frz_deg(
                        V2::new(f64::from(orig_scr.x), f64::from(orig_scr.y)),
                        V2::new(f64::from(pos.x), f64::from(pos.y)),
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
            if resp.drag_stopped() && state.overlay.drag_active {
                state.overlay.drag_active = false;
                state
                    .overlay
                    .pending_events
                    .push(VisualOverlayEvent::DragEnd {
                        tool: ActiveVisualTool::RotateZ,
                    });
            }
        }
        ActiveVisualTool::RotateXY => {
            if resp.drag_started()
                && let Some(cur_pos) = resp.interact_pointer_pos()
            {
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
            if resp.dragged()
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
            if resp.drag_stopped() && state.overlay.drag_active {
                state.overlay.drag_active = false;
                state
                    .overlay
                    .pending_events
                    .push(VisualOverlayEvent::DragEnd {
                        tool: ActiveVisualTool::RotateXY,
                    });
            }
        }
        ActiveVisualTool::Scale => {
            if resp.drag_started()
                && let Some(cur_pos) = resp.interact_pointer_pos()
            {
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
            if resp.dragged()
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
            if resp.drag_stopped() && state.overlay.drag_active {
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
            if resp.drag_started()
                && let Some(cur_pos) = resp.interact_pointer_pos()
            {
                let pos = press_origin.unwrap_or(cur_pos);
                let sp =
                    state
                        .overlay
                        .screen_to_script_transformed(&state.display, video_rect, pos);
                let rc = state.rect_clip;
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
                state.overlay.drag_start_rect = state.rect_clip;
                state.overlay.drag_rect_handle = hit;
                state
                    .overlay
                    .pending_events
                    .push(VisualOverlayEvent::DragBegin {
                        tool: ActiveVisualTool::RectClip,
                    });
            }
            if resp.dragged()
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
            if resp.drag_stopped() && state.overlay.drag_active {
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
            action = handle_vector_clip_interaction(resp, video_rect, press_origin, state);
        }
        ActiveVisualTool::Perspective => {
            action = handle_perspective_input(state, video_rect, resp, press_origin);
        }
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

#[allow(clippy::too_many_lines)]
fn handle_vector_clip_interaction(
    resp: &Response,
    video_rect: Rect,
    press_origin: Option<Pos2>,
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
            if resp.drag_started()
                && let Some(cur_pos) = resp.interact_pointer_pos()
            {
                let pos = press_origin.unwrap_or(cur_pos);
                state.dragging_vertex = hit_test_vclip_screen(state, video_rect, pos);
                if state.dragging_vertex.is_some() {
                    state.overlay.drag_active = true;
                    state
                        .overlay
                        .pending_events
                        .push(VisualOverlayEvent::DragBegin {
                            tool: ActiveVisualTool::VectorClip,
                        });
                }
            }
            if resp.dragged()
                && state.overlay.drag_active
                && let Some(pos) = resp.interact_pointer_pos()
                && drag_vector_clip_vertex_step(state, video_rect, pos)
            {
                state
                    .overlay
                    .pending_events
                    .push(VisualOverlayEvent::VectorClipLive { inverted });
                action = Some(VideoPanelAction::VisualOverlayEdited);
            }
            if resp.drag_stopped() && state.overlay.drag_active {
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
                if state.vclip_path.insert_on_nearest_segment(cp).is_some() {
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
            if resp.drag_started()
                && let Some(cur_pos) = resp.interact_pointer_pos()
            {
                let pos = press_origin.unwrap_or(cur_pos);
                let sp =
                    state
                        .overlay
                        .screen_to_script_transformed(&state.display, video_rect, pos);
                state.overlay.freehand_scratch.clear();
                state.overlay.freehand_scratch.push(sp);
                state.overlay.drag_active = true;
            }
            if resp.dragged()
                && state.overlay.drag_active
                && let Some(pos) = resp.interact_pointer_pos()
            {
                let sp =
                    state
                        .overlay
                        .screen_to_script_transformed(&state.display, video_rect, pos);
                let push_pt = state
                    .overlay
                    .freehand_scratch
                    .last()
                    .is_none_or(|prev| (prev.x - sp.x).hypot(prev.y - sp.y) >= 4.0);
                if push_pt {
                    state.overlay.freehand_scratch.push(sp);
                }
            }
            if resp.drag_stopped() && state.overlay.drag_active {
                state.overlay.drag_active = false;
                if state.overlay.freehand_scratch.len() >= 2 {
                    let scale = state.vclip_path.coord_scale();
                    if state.vclip_path.scale > 1 {
                        for pt in &mut state.overlay.freehand_scratch {
                            *pt = state.vclip_path.script_to_clip(*pt);
                        }
                    }
                    let tol = if smooth { 3.0 } else { 2.0 } * scale;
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

fn handle_perspective_input(
    state: &mut VideoPanelState,
    video_rect: Rect,
    resp: &Response,
    press_origin: Option<Pos2>,
) -> Option<VideoPanelAction> {
    let mut action = None;
    let pointer_pos = resp.interact_pointer_pos();
    if resp.drag_started()
        && let Some(pos) = press_origin.or(pointer_pos)
    {
        let mut hit = None;
        let mut best = 16.0_f32;
        for (i, q) in state.perspective_quad.iter().enumerate() {
            let sp =
                state
                    .overlay
                    .script_to_screen_transformed(&state.display, video_rect, q[0], q[1]);
            let d = sp.distance(pos);
            if d < best {
                best = d;
                hit = Some(i);
            }
        }
        state.overlay.drag_active = true;
        state.overlay.drag_persp_corner = hit;
        state.overlay.drag_start_quad = state.perspective_quad;
        state.overlay.drag_start_script =
            state
                .overlay
                .screen_to_script_transformed(&state.display, video_rect, pos);
        state
            .overlay
            .pending_events
            .push(VisualOverlayEvent::DragBegin {
                tool: ActiveVisualTool::Perspective,
            });
    }
    if resp.dragged()
        && state.overlay.drag_active
        && let Some(pos) = pointer_pos
    {
        let cur = state
            .overlay
            .screen_to_script_transformed(&state.display, video_rect, pos);
        let dx = cur.x - state.overlay.drag_start_script.x;
        let dy = cur.y - state.overlay.drag_start_script.y;
        if let Some(ci) = state.overlay.drag_persp_corner {
            state.perspective_quad[ci] = [
                state.overlay.drag_start_quad[ci][0] + dx,
                state.overlay.drag_start_quad[ci][1] + dy,
            ];
        } else {
            for i in 0..4 {
                state.perspective_quad[i] = [
                    state.overlay.drag_start_quad[i][0] + dx,
                    state.overlay.drag_start_quad[i][1] + dy,
                ];
            }
        }
        state
            .overlay
            .pending_events
            .push(VisualOverlayEvent::Perspective {
                quad: state.perspective_quad,
                half_w: state.perspective_ref_half[0],
                half_h: state.perspective_ref_half[1],
            });
        action = Some(VideoPanelAction::VisualOverlayEdited);
    }
    if resp.drag_stopped() && state.overlay.drag_active {
        state.overlay.drag_active = false;
        state.overlay.drag_persp_corner = None;
        state
            .overlay
            .pending_events
            .push(VisualOverlayEvent::DragEnd {
                tool: ActiveVisualTool::Perspective,
            });
    }
    action
}

/// Renders the sub-toolbar for tools that have sub-modes (`Drag`, `RectClip`, `VectorClip`).
pub(crate) fn show_tool_sub_toolbar(ui: &mut Ui, state: &mut VideoPanelState, catalog: &Catalog) {
    match state.active_tool {
        ActiveVisualTool::Drag => {
            ui.horizontal(|ui| {
                let lbl = if state.overlay.has_move {
                    "Mode: \\move (M)"
                } else {
                    "Mode: \\pos (M)"
                };
                if ui.selectable_label(state.overlay.has_move, lbl).clicked() {
                    state
                        .overlay
                        .pending_events
                        .push(VisualOverlayEvent::ToggleMoveMode);
                }
            });
        }
        ActiveVisualTool::RectClip => {
            ui.horizontal(|ui| {
                let inv = state.overlay.rect_clip_inverted;
                if ui.selectable_label(!inv, "Clip").clicked() && inv {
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
                }
                if ui.selectable_label(inv, "Inverse (I)").clicked() && !inv {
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
                }
            });
        }
        ActiveVisualTool::VectorClip => {
            ui.horizontal(|ui| {
                for (mode, lbl, tip_key) in [
                    (VectorClipMode::Drag, "Drag", "tb-vclip-drag"),
                    (VectorClipMode::Line, "Line", "tb-vclip-line"),
                    (VectorClipMode::Bicubic, "Curve", "tb-vclip-bicubic"),
                    (VectorClipMode::Convert, "Conv", "tb-vclip-convert"),
                    (VectorClipMode::Insert, "Ins", "tb-vclip-insert"),
                    (VectorClipMode::Remove, "Del", "tb-vclip-remove"),
                    (VectorClipMode::Freehand, "Free", "tb-vclip-freehand"),
                    (VectorClipMode::FreehandSmooth, "Smooth", "tb-vclip-smooth"),
                ] {
                    let tip = catalog.get(tip_key).unwrap_or(lbl);
                    if ui
                        .selectable_label(state.vclip_mode == mode, lbl)
                        .on_hover_text(tip)
                        .clicked()
                    {
                        state.vclip_mode = mode;
                    }
                }
                ui.separator();
                let inv = state.overlay.vclip_inverted;
                if ui.selectable_label(inv, "Inverse (I)").clicked() {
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
                }
            });
        }
        _ => {}
    }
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

#[allow(clippy::too_many_lines)]
fn paint_vector_clip_overlay(
    painter: &egui::Painter,
    video_rect: Rect,
    state: &VideoPanelState,
    palette: &Palette,
    outline_stroke: Stroke,
    handle_col: Color32,
    inv_ppp: f32,
) {
    let verts = &state.vclip_path.vertices;
    if !verts.is_empty() {
        let ctrl_col = rgba(palette.warning);
        let tangent_stroke = Stroke::new(1.0 * inv_ppp, with_alpha(ctrl_col, 140));
        let affine = ClipToScreenAffine::from_state(state, video_rect);

        let mut handles_mesh = Mesh::default();
        handles_mesh.vertices.reserve(verts.len() * 4);
        handles_mesh.indices.reserve(verts.len() * 6);

        let mut contour_pts: Vec<Pos2> = Vec::with_capacity(verts.len() + 1);
        let mut pending_c1: Option<Pos2> = None;
        let mut pending_c2: Option<Pos2> = None;
        let mut last_anchor: Option<Pos2> = None;

        for v in verts {
            if v.kind == VectorVertexKind::SplineClose {
                continue;
            }
            let sp = affine.map(v.pos);
            let col = match v.kind {
                VectorVertexKind::BezierCtrl1 | VectorVertexKind::BezierCtrl2 => ctrl_col,
                _ => handle_col,
            };
            push_handle_quad(&mut handles_mesh, sp, 2.5, col);

            match v.kind {
                VectorVertexKind::Move => {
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
                    if let Some(anchor) = last_anchor {
                        painter.line_segment([anchor, sp], tangent_stroke);
                    }
                    pending_c1 = Some(sp);
                }
                VectorVertexKind::BezierCtrl2 => {
                    pending_c2 = Some(sp);
                }
                VectorVertexKind::BezierEnd => {
                    if let Some(c2) = pending_c2 {
                        painter.line_segment([c2, sp], tangent_stroke);
                    }
                    if let (Some(p0), Some(c1), Some(c2)) = (last_anchor, pending_c1, pending_c2) {
                        push_cubic_bezier_samples(&mut contour_pts, p0, c1, c2, sp);
                    } else {
                        contour_pts.push(sp);
                    }
                    last_anchor = Some(sp);
                    pending_c1 = None;
                    pending_c2 = None;
                }
                VectorVertexKind::Line
                | VectorVertexKind::Spline
                | VectorVertexKind::SplineExtend => {
                    contour_pts.push(sp);
                    last_anchor = Some(sp);
                    pending_c1 = None;
                    pending_c2 = None;
                }
                VectorVertexKind::SplineClose => {}
            }
        }

        if contour_pts.len() >= 2 {
            painter.add(Shape::closed_line(contour_pts, outline_stroke));
        }
        if !handles_mesh.indices.is_empty() {
            painter.add(Shape::mesh(handles_mesh));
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

/// Paints the active visual tool overlay onto `painter` inside `video_rect`.
#[allow(clippy::too_many_lines)]
pub(crate) fn paint_visual_overlay_impl(
    painter: &egui::Painter,
    video_rect: Rect,
    state: &mut VideoPanelState,
    palette: &Palette,
    pixels_per_point: f32,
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
                    let galley = match &state.crosshair_galley {
                        Some((hx, hy, c, pb, ep, g))
                            if *hx == ix
                                && *hy == iy
                                && *c == text_col
                                && *pb == ppp_bits
                                && *ep == epoch =>
                        {
                            std::sync::Arc::clone(g)
                        }
                        _ => {
                            use std::fmt::Write as _;
                            state.crosshair_buf.clear();
                            let _ = write!(state.crosshair_buf, "{ix}, {iy}");
                            let g = painter.layout_no_wrap(
                                state.crosshair_buf.clone(),
                                egui::FontId::monospace(11.0),
                                text_col,
                            );
                            state.crosshair_galley = Some((
                                ix,
                                iy,
                                text_col,
                                ppp_bits,
                                epoch,
                                std::sync::Arc::clone(&g),
                            ));
                            g
                        }
                    };
                    let pad = Vec2::new(4.0, 2.0);
                    let box_size = galley.size() + pad * 2.0;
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
                    painter.galley(bg_rect.min + pad, galley, rgba(palette.text_primary));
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
                let cur = state.overlay.script_to_screen_transformed(
                    &state.display,
                    video_rect,
                    state.drag_pos[0],
                    state.drag_pos[1],
                );
                let start_col = rgba(palette.grid_cps_ok);
                let end_col = rgba(palette.error);
                painter.line_segment([p1, p2], outline_stroke);
                painter.circle_stroke(p1, 6.0, Stroke::new(1.5 * inv_ppp, start_col));
                painter.circle_filled(p1, 3.0, start_col);
                painter.circle_stroke(p2, 6.0, Stroke::new(1.5 * inv_ppp, end_col));
                painter.circle_filled(p2, 3.0, end_col);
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
            let orig = state.overlay.script_to_screen_transformed(
                &state.display,
                video_rect,
                state.overlay.origin_pos[0],
                state.overlay.origin_pos[1],
            );
            let rad = (video_rect.height().min(video_rect.width()) * 0.22).clamp(24.0, 96.0);
            painter.circle_stroke(orig, rad, outline_stroke);
            let theta = -(state.overlay.rot_z as f32).to_radians();
            let arm = Pos2::new(orig.x + rad * theta.cos(), orig.y + rad * theta.sin());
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
            let qs: [Pos2; 4] = std::array::from_fn(|i| {
                let q = state.perspective_quad[i];
                state
                    .overlay
                    .script_to_screen_transformed(&state.display, video_rect, q[0], q[1])
            });
            // Draw 4x4 interior grid inside the quad.
            let grid_stroke = Stroke::new(1.0 * inv_ppp, with_alpha(rgba(palette.focus_ring), 110));
            let lerp2 =
                |a: Pos2, b: Pos2, t: f32| Pos2::new(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t);
            for step in 1..4 {
                let t = step as f32 / 4.0;
                painter.line_segment(
                    [lerp2(qs[0], qs[1], t), lerp2(qs[3], qs[2], t)],
                    grid_stroke,
                );
                painter.line_segment(
                    [lerp2(qs[0], qs[3], t), lerp2(qs[1], qs[2], t)],
                    grid_stroke,
                );
            }
            // Outer quad edges.
            for i in 0..4 {
                painter.line_segment([qs[i], qs[(i + 1) % 4]], outline_stroke);
            }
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
