//! Bridge wiring [`ui_video::VideoPanelState`] visual typesetting tools to
//! [`document::DocumentController`] via [`edit_ops::visual`] with full undo/redo and a single
//! amend per drag (both single-line and multi-line selections).

use crate::EditorApp;
use ass_core::{AssEvent, EditCommand};
use document::CommitType;
use edit_ops::visual::{
    MoveDragTarget, Point2, RectClipSpec, ScriptCoords, VisualEditOp, apply_perspective_tags_into,
    apply_vector_clip_tag_into, apply_visual_op_into, build_visual_edit_command,
    evaluate_visual_state_with_text, solve_perspective_quad, upsert_tag_replacing_into,
};
use std::fmt::Write as _;
use ui_video::{
    ActiveVisualTool, EyedropperTarget, OverlayMoveTarget, VectorClipMode, VectorClipPath,
    VisualOverlayEvent,
};

type FastOverlayKey = (Option<usize>, u64, u32, u64, u64, u64);
type SyncedOverlayKey = (Option<usize>, u64, u64, u32, u64, u64, u64);

/// Persistent drag/amend session + O(1) per-frame caches stored inside [`EditorApp`] so:
/// - idle frames and typing frames on 200k-line scripts perform **zero** `EventsSection::get_event`
///   scans and **zero** heap allocations;
/// - continuous drags commit as one undo/redo step with zero per-frame allocations on the
///   single-line hot path.
pub struct VisualDragSession {
    active_drag: bool,
    baselines: Vec<(usize, String)>,
    multi_committed: bool,
    tag_scratch: String,
    text_scratch: String,
    persp_scratch: String,
    /// Cached `ScriptCoords` keyed by `(non_text_rev, video_w_bits, video_h_bits, aspect_bits)`.
    cached_coords: Option<(u64, u64, u64, u64, ScriptCoords)>,
    /// Cached active `AssEvent` metadata keyed by `(active_idx, non_text_rev)` so text-only
    /// revisions and single-line drags never scan `EventsSection::get_event`.
    cached_active_event: Option<(usize, u64, AssEvent)>,
    /// Fast-path key `(active, doc_revision, video_frame, aspect_bits, play_res_x_bits, play_res_y_bits)` for idle frames.
    last_fast_key: Option<FastOverlayKey>,
    /// Semantic overlay sync key `(active, non_text_rev, override_hash, video_frame, aspect_bits, play_res_x_bits, play_res_y_bits)`.
    last_synced_key: Option<SyncedOverlayKey>,
    /// Tracks whether `revision()` advanced via `amend_text` since `cached_active_event` was loaded.
    cached_rev_at_load: u64,
}

impl Default for VisualDragSession {
    fn default() -> Self {
        Self {
            active_drag: false,
            baselines: Vec::with_capacity(16),
            multi_committed: false,
            tag_scratch: String::with_capacity(128),
            text_scratch: String::with_capacity(8192),
            persp_scratch: String::with_capacity(256),
            cached_coords: None,
            cached_active_event: None,
            last_fast_key: None,
            last_synced_key: None,
            cached_rev_at_load: 0,
        }
    }
}

impl VisualDragSession {
    /// Invalidates all cached `PlayRes`/event/overlay state and aborts any in-progress drag
    /// session (must be called whenever the active script is replaced).
    pub fn invalidate(&mut self) {
        self.active_drag = false;
        self.multi_committed = false;
        self.baselines.clear();
        self.cached_coords = None;
        self.cached_active_event = None;
        self.last_fast_key = None;
        self.last_synced_key = None;
        self.cached_rev_at_load = 0;
        self.tag_scratch.clear();
        self.text_scratch.clear();
        self.persp_scratch.clear();
    }
}

/// Handles `tool/visual/*` command IDs from the command registry / hotkeys (including
/// Perspective and all hotkey-bindable Vector Clip sub-modes).
pub fn try_run_visual_command(app: &mut EditorApp, cmd_id: &str) -> bool {
    match cmd_id {
        "tool/visual/cross" => app.shell.video.active_tool = ActiveVisualTool::Cross,
        "tool/visual/drag" => app.shell.video.active_tool = ActiveVisualTool::Drag,
        "tool/visual/rotatez" => app.shell.video.active_tool = ActiveVisualTool::RotateZ,
        "tool/visual/rotatexy" => app.shell.video.active_tool = ActiveVisualTool::RotateXY,
        "tool/visual/scale" => app.shell.video.active_tool = ActiveVisualTool::Scale,
        "tool/visual/clip" => app.shell.video.active_tool = ActiveVisualTool::RectClip,
        "tool/visual/vector_clip" => app.shell.video.active_tool = ActiveVisualTool::VectorClip,
        "tool/visual/perspective" => app.shell.video.active_tool = ActiveVisualTool::Perspective,
        "tool/visual/vector_clip/drag" => {
            app.shell.video.active_tool = ActiveVisualTool::VectorClip;
            app.shell.video.vclip_mode = VectorClipMode::Drag;
        }
        "tool/visual/vector_clip/line" => {
            app.shell.video.active_tool = ActiveVisualTool::VectorClip;
            app.shell.video.vclip_mode = VectorClipMode::Line;
        }
        "tool/visual/vector_clip/bezier" => {
            app.shell.video.active_tool = ActiveVisualTool::VectorClip;
            app.shell.video.vclip_mode = VectorClipMode::Bicubic;
        }
        "tool/visual/vector_clip/convert" => {
            app.shell.video.active_tool = ActiveVisualTool::VectorClip;
            app.shell.video.vclip_mode = VectorClipMode::Convert;
        }
        "tool/visual/vector_clip/insert" => {
            app.shell.video.active_tool = ActiveVisualTool::VectorClip;
            app.shell.video.vclip_mode = VectorClipMode::Insert;
        }
        "tool/visual/vector_clip/delete" => {
            app.shell.video.active_tool = ActiveVisualTool::VectorClip;
            app.shell.video.vclip_mode = VectorClipMode::Remove;
        }
        "tool/visual/vector_clip/freehand" => {
            app.shell.video.active_tool = ActiveVisualTool::VectorClip;
            app.shell.video.vclip_mode = VectorClipMode::Freehand;
        }
        "tool/visual/vector_clip/freehand_smooth" => {
            app.shell.video.active_tool = ActiveVisualTool::VectorClip;
            app.shell.video.vclip_mode = VectorClipMode::FreehandSmooth;
        }
        _ => return false,
    }
    true
}

/// Returns the cached [`ScriptCoords`] (recomputing only when `non_text_revision`, video
/// dimensions, or effective display aspect ratio changes).
#[inline]
pub fn current_script_coords_cached(app: &mut EditorApp) -> ScriptCoords {
    let non_text_rev = app.shell.doc.non_text_revision();
    let vw = app.shell.video.display.video_w;
    let vh = app.shell.video.display.video_h;
    let aspect = app.shell.video.display.effective_aspect();
    let width_bits = vw.to_bits();
    let height_bits = vh.to_bits();
    let ar_b = aspect.to_bits();

    if let Some((r, w, h, a, coords)) = app.visual_drag.cached_coords
        && r == non_text_rev
        && w == width_bits
        && h == height_bits
        && a == ar_b
    {
        return coords;
    }

    let coords = ScriptCoords::from_script(app.shell.doc.script(), vw, vh, aspect);
    app.visual_drag.cached_coords = Some((non_text_rev, width_bits, height_bits, ar_b, coords));
    coords
}

/// Cheap FNV-1a 64-bit hash over all `{...}` override blocks in `text` (`O(line_len)`, 0 alloc).
#[inline]
fn hash_override_blocks(text: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    let mut in_block = false;
    for &b in text.as_bytes() {
        if b == b'{' {
            in_block = true;
        }
        if in_block {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            if b == b'}' {
                in_block = false;
            }
        }
    }
    hash
}

/// Ensures `app.visual_drag.cached_active_event` is populated for `(idx, non_text_rev)` so
/// subsequent frames never call `EventsSection::get_event(idx)`.
fn ensure_cached_active_event(app: &mut EditorApp, idx: usize, non_text_rev: u64) -> bool {
    if let Some((cached_idx, cached_rev, _)) = app.visual_drag.cached_active_event
        && cached_idx == idx
        && cached_rev == non_text_rev
    {
        return true;
    }
    let Some(ev) = app
        .shell
        .doc
        .script()
        .events_section()
        .and_then(|s| s.get_event(idx))
        .cloned()
    else {
        app.visual_drag.cached_active_event = None;
        return false;
    };
    app.visual_drag.cached_active_event = Some((idx, non_text_rev, ev));
    app.visual_drag.cached_rev_at_load = app.shell.doc.revision();
    true
}

/// Syncs active line visual tags (evaluated frame-accurately at the current video frame) into
/// `app.shell.video` before `AppShell::show_with_providers`.
///
/// Keyed on `(active_line, non_text_revision, hash_override_blocks(active_text), video_frame, aspect, play_res)`
/// with a fast-path check on `(active_line, revision, video_frame, aspect, play_res)` so typing outside
/// override blocks on a 200k-line script does **zero** `EventsSection::get_event` scans,
/// **zero** tag parsing, and **zero** heap allocations.
#[allow(clippy::too_many_lines)]
pub fn sync_video_overlay_from_doc(app: &mut EditorApp) {
    let coords = current_script_coords_cached(app);
    app.shell.video.overlay.play_res_x = coords.play_res_x;
    app.shell.video.overlay.play_res_y = coords.play_res_y;

    if app.shell.video.overlay.is_dragging() || app.visual_drag.active_drag {
        return;
    }

    let active = app.shell.doc.active_line();
    let rev = app.shell.doc.revision();
    let (frame, time_ms) = app
        .shell
        .playback
        .as_ref()
        .map_or((0, 0), |pb| (pb.current_frame(), pb.current_time_ms()));
    let aspect_bits = coords.display_aspect.to_bits();
    let play_res_bits = (coords.play_res_x.to_bits(), coords.play_res_y.to_bits());

    // O(1) idle-frame fast path: nothing changed since last sync.
    let fast_key = (
        active,
        rev,
        frame,
        aspect_bits,
        play_res_bits.0,
        play_res_bits.1,
    );
    if app.visual_drag.last_fast_key == Some(fast_key) {
        return;
    }

    let Some(idx) = active else {
        app.visual_drag.last_fast_key = Some(fast_key);
        app.visual_drag.last_synced_key = None;
        app.visual_drag.cached_active_event = None;
        return;
    };

    let non_text_rev = app.shell.doc.non_text_revision();

    // Ensure active event metadata is cached (O(1) hit on all text-only revisions!).
    if !ensure_cached_active_event(app, idx, non_text_rev) {
        app.visual_drag.last_fast_key = Some(fast_key);
        return;
    }

    // Active line text in O(1): when typing (`amend_text`), `effective_event_text` reads the
    // in-place `amend_cur_text` buffer directly without touching `EventsSection`; otherwise
    // fall back to the cached event's text (also O(1), zero `get_event` scan).
    let active_text_hash = {
        let cached_text = app
            .visual_drag
            .cached_active_event
            .as_ref()
            .map_or("", |(_, _, ev)| ev.text());
        let text = if rev != app.visual_drag.cached_rev_at_load
            && let Some(eff_txt) = app.shell.doc.effective_event_text(idx)
        {
            eff_txt
        } else {
            cached_text
        };
        hash_override_blocks(text)
    };

    let sync_key = (
        Some(idx),
        non_text_rev,
        active_text_hash,
        frame,
        aspect_bits,
        play_res_bits.0,
        play_res_bits.1,
    );
    app.visual_drag.last_fast_key = Some(fast_key);
    if app.visual_drag.last_synced_key == Some(sync_key) {
        return;
    }
    app.visual_drag.last_synced_key = Some(sync_key);

    // Evaluate visual state using cached AssEvent metadata + current effective text (zero get_event).
    let Some((_, _, ref cached_ev)) = app.visual_drag.cached_active_event else {
        return;
    };
    let eff_text = if rev == app.visual_drag.cached_rev_at_load {
        cached_ev.text()
    } else {
        app.shell
            .doc
            .effective_event_text(idx)
            .unwrap_or_else(|| cached_ev.text())
    };

    app.shell.video.active_line_start_ms = i64::from(cached_ev.start().as_cs()) * 10;
    app.shell.video.active_line_end_ms = i64::from(cached_ev.end().as_cs()) * 10;

    let eff = evaluate_visual_state_with_text(
        app.shell.doc.script(),
        cached_ev,
        eff_text,
        &coords,
        time_ms,
    );
    app.shell.video.drag_pos = [eff.pos.x, eff.pos.y];
    if let Some(mv) = eff.move_tag {
        app.shell.video.overlay.has_move = true;
        app.shell.video.overlay.move_p1 = [mv.p1.x, mv.p1.y];
        app.shell.video.overlay.move_p2 = [mv.p2.x, mv.p2.y];
        app.shell.video.overlay.move_t1 = mv.t1;
        app.shell.video.overlay.move_t2 = mv.t2;
    } else {
        app.shell.video.overlay.has_move = false;
        app.shell.video.overlay.move_p1 = [eff.pos.x, eff.pos.y];
        app.shell.video.overlay.move_p2 = [eff.pos.x + 100.0, eff.pos.y];
        app.shell.video.overlay.move_t1 = None;
        app.shell.video.overlay.move_t2 = None;
    }
    app.shell.video.overlay.origin_pos = [eff.org.x, eff.org.y];
    app.shell.video.overlay.rot_z = eff.frz;
    app.shell.video.overlay.rot_x = eff.frx;
    app.shell.video.overlay.rot_y = eff.fry;
    app.shell.video.overlay.scale_x = eff.fscx;
    app.shell.video.overlay.scale_y = eff.fscy;
    app.shell.video.rect_clip = [
        eff.rect_clip.x1,
        eff.rect_clip.y1,
        eff.rect_clip.x2,
        eff.rect_clip.y2,
    ];
    app.shell.video.overlay.rect_clip_inverted = eff.rect_clip.inverted;
    if let Some(vc) = eff.vector_clip {
        app.shell.video.overlay.vclip_inverted = vc.inverted;
        app.shell.video.vclip_path = VectorClipPath::parse(&vc.payload, vc.inverted);
    } else {
        app.shell.video.overlay.vclip_inverted = false;
        app.shell.video.vclip_path = VectorClipPath::default();
    }
}

/// Drains pending visual overlay events emitted during `AppShell::show_with_providers` and
/// applies them to `app.shell.doc` through `EditCommand` / `amend_text`.
///
/// Performs zero work and zero allocations on frames with no pending visual overlay events.
#[allow(clippy::too_many_lines)]
pub fn process_pending_visual_events(app: &mut EditorApp) {
    process_eyedropper_pick(app);
    if app.shell.video.overlay.pending_events.is_empty() {
        return;
    }
    let events = std::mem::take(&mut app.shell.video.overlay.pending_events);
    let coords = current_script_coords_cached(app);
    let time_ms = app
        .shell
        .playback
        .as_ref()
        .map_or(0, playback::PlaybackController::current_time_ms);

    for ev in &events {
        match *ev {
            VisualOverlayEvent::SetPos { x, y } => {
                commit_discrete_op(
                    app,
                    "visual position",
                    &coords,
                    time_ms,
                    &VisualEditOp::SetPos(Point2::new(x, y)),
                );
            }
            VisualOverlayEvent::SetMoveTimes { t1, t2 } => {
                app.shell.video.overlay.move_t1 = t1;
                app.shell.video.overlay.move_t2 = t2;
                commit_move_times(app, &coords, time_ms, t1, t2);
            }
            VisualOverlayEvent::ToggleMoveMode => {
                let p1 = Point2::new(app.shell.video.drag_pos[0], app.shell.video.drag_pos[1]);
                let p2 = Point2::new((p1.x + 120.0).min(coords.play_res_x), p1.y);
                let op = VisualEditOp::ToggleMove {
                    p1,
                    p2,
                    t1: app.shell.video.overlay.move_t1,
                    t2: app.shell.video.overlay.move_t2,
                };
                commit_discrete_op(app, "visual move mode", &coords, time_ms, &op);
            }
            VisualOverlayEvent::DragBegin { .. } => {
                begin_drag_session(app);
            }
            VisualOverlayEvent::DragPos {
                dx,
                dy,
                move_target,
            } => {
                let mt = match move_target {
                    OverlayMoveTarget::Start => MoveDragTarget::Start,
                    OverlayMoveTarget::End => MoveDragTarget::End,
                    OverlayMoveTarget::Both => MoveDragTarget::Both,
                };
                apply_live_drag_op(
                    app,
                    "visual drag",
                    &coords,
                    time_ms,
                    &VisualEditOp::DragDelta {
                        dx,
                        dy,
                        move_target: mt,
                    },
                );
            }
            VisualOverlayEvent::SetOrigin { x, y } => {
                apply_live_drag_op(
                    app,
                    "visual origin",
                    &coords,
                    time_ms,
                    &VisualEditOp::SetOrigin(Point2::new(x, y)),
                );
            }
            VisualOverlayEvent::RotateZ { abs_deg, delta_deg } => {
                apply_live_drag_op(
                    app,
                    "visual rotate Z",
                    &coords,
                    time_ms,
                    &VisualEditOp::RotateZ { abs_deg, delta_deg },
                );
            }
            VisualOverlayEvent::RotateXY {
                abs_x,
                abs_y,
                delta_x,
                delta_y,
            } => {
                apply_live_drag_op(
                    app,
                    "visual rotate X/Y",
                    &coords,
                    time_ms,
                    &VisualEditOp::RotateXY {
                        abs_x,
                        abs_y,
                        delta_x,
                        delta_y,
                    },
                );
            }
            VisualOverlayEvent::Scale {
                scale_x,
                scale_y,
                ratio_x,
                ratio_y,
            } => {
                apply_live_drag_op(
                    app,
                    "visual scale",
                    &coords,
                    time_ms,
                    &VisualEditOp::Scale {
                        scale_x,
                        scale_y,
                        ratio_x,
                        ratio_y,
                    },
                );
            }
            VisualOverlayEvent::RectClip {
                x1,
                y1,
                x2,
                y2,
                inverted,
                discrete,
            } => {
                let op = VisualEditOp::SetRectClip(RectClipSpec {
                    x1,
                    y1,
                    x2,
                    y2,
                    inverted,
                });
                let desc = if inverted {
                    "visual inverse rect clip"
                } else {
                    "visual rect clip"
                };
                if discrete {
                    commit_discrete_op(app, desc, &coords, time_ms, &op);
                } else {
                    apply_live_drag_op(app, desc, &coords, time_ms, &op);
                }
            }
            VisualOverlayEvent::VectorClipLive { inverted } => {
                apply_live_vector_clip(app, inverted, &coords, time_ms);
            }
            VisualOverlayEvent::VectorClipCommit { inverted } => {
                let tag = app.shell.video.overlay.vclip_tag_scratch.clone();
                let desc = if inverted {
                    "visual inverse vector clip"
                } else {
                    "visual vector clip"
                };
                commit_discrete_op(
                    app,
                    desc,
                    &coords,
                    time_ms,
                    &VisualEditOp::SetVectorClip { tag, inverted },
                );
            }
            VisualOverlayEvent::Perspective {
                quad,
                half_w,
                half_h,
            } => {
                let qpts = [
                    Point2::new(quad[0][0], quad[0][1]),
                    Point2::new(quad[1][0], quad[1][1]),
                    Point2::new(quad[2][0], quad[2][1]),
                    Point2::new(quad[3][0], quad[3][1]),
                ];
                if let Some(tags) = solve_perspective_quad(qpts, half_w, half_h, coords.play_res_y)
                {
                    apply_live_perspective(app, &tags);
                }
            }
            VisualOverlayEvent::DragEnd { .. } => {
                end_drag_session(app);
            }
        }
    }

    // Restore cleared buffer so future frames reuse its capacity.
    let mut reused = events;
    reused.clear();
    app.shell.video.overlay.pending_events = reused;
}

fn process_eyedropper_pick(app: &mut EditorApp) {
    let Some(pick) = app.shell.video.last_eyedropper_pick.take() else {
        return;
    };
    if pick.target == EyedropperTarget::Clipboard {
        app.clipboard.clone_from(&pick.ass_bgr);
        app.shell.pending_copy_text = Some(pick.ass_bgr.clone());
        app.notify_status(format!(
            "Copied eyedropper color {} ({})",
            pick.ass_bgr, pick.hex_rgb
        ));
        return;
    }

    let (tag_name, also_remove, desc) = match pick.target {
        EyedropperTarget::Primary => (r"\c", Some(r"\1c"), "eyedropper primary color"),
        EyedropperTarget::Outline => (r"\3c", None, "eyedropper outline color"),
        EyedropperTarget::Shadow => (r"\4c", None, "eyedropper shadow color"),
        EyedropperTarget::Clipboard => unreachable!(),
    };
    let mut tag_val = String::with_capacity(tag_name.len() + pick.ass_bgr.len() + 1);
    tag_val.push_str(tag_name);
    tag_val.push_str(&pick.ass_bgr);

    if let Err(err) = app.shell.doc.flush_amend() {
        app.notify_error(format!("Eyedropper edit flush failed: {err}"));
        return;
    }
    let mut baselines = Vec::new();
    let _ = collect_target_baselines(app, &mut baselines);
    let mut edits = Vec::with_capacity(baselines.len());
    let mut scratch = String::with_capacity(128);
    for (idx, before) in &baselines {
        upsert_tag_replacing_into(before, tag_name, also_remove, &tag_val, None, &mut scratch);
        if scratch != *before {
            edits.push(ass_core::EditCommand::ModifyEventText {
                index: *idx,
                before: before.clone(),
                after: scratch.clone(),
            });
        }
    }
    if !edits.is_empty() {
        let cmd = if edits.len() == 1 {
            edits.swap_remove(0)
        } else {
            ass_core::EditCommand::Batch(edits)
        };
        if let Err(err) = app.commit_and_sync(desc, cmd, CommitType::TEXT) {
            app.notify_error(format!("Eyedropper edit failed: {err}"));
            return;
        }
        app.visual_drag.last_fast_key = None;
        app.visual_drag.last_synced_key = None;
    }
    app.clipboard.clone_from(&pick.hex_rgb);
    app.shell.pending_copy_text = Some(pick.hex_rgb.clone());
    app.notify_status(format!("Picked {} ({})", pick.hex_rgb, tag_val));
}

fn collect_target_baselines(app: &EditorApp, out: &mut Vec<(usize, String)>) -> Option<usize> {
    out.clear();
    let active = app.shell.doc.active_line()?;
    let sel = app.shell.doc.selection();
    if sel.is_empty() {
        let txt = app.shell.doc.effective_event_text(active)?.to_owned();
        out.push((active, txt));
    } else {
        for &idx in sel {
            if let Some(txt) = app.shell.doc.effective_event_text(idx) {
                out.push((idx, txt.to_owned()));
            }
        }
        if !out.iter().any(|(i, _)| *i == active)
            && let Some(txt) = app.shell.doc.effective_event_text(active)
        {
            out.push((active, txt.to_owned()));
        }
    }
    Some(active)
}

fn begin_drag_session(app: &mut EditorApp) {
    if let Err(err) = app.shell.doc.flush_amend() {
        app.notify_error(format!("Visual edit flush failed: {err}"));
    }
    let non_text_rev = app.shell.doc.non_text_revision();
    if let Some(active) = app.shell.doc.active_line() {
        let _ = ensure_cached_active_event(app, active, non_text_rev);
    }
    let mut baselines = std::mem::take(&mut app.visual_drag.baselines);
    let _ = collect_target_baselines(app, &mut baselines);
    app.visual_drag.baselines = baselines;
    app.visual_drag.active_drag = true;
    app.visual_drag.multi_committed = false;
}

fn end_drag_session(app: &mut EditorApp) {
    if !app.visual_drag.active_drag {
        return;
    }
    if app.visual_drag.baselines.len() <= 1
        && let Err(err) = app.shell.doc.flush_amend()
    {
        app.notify_error(format!("Visual edit flush failed: {err}"));
    }
    app.visual_drag.active_drag = false;
    app.visual_drag.multi_committed = false;
    app.visual_drag.baselines.clear();
    app.visual_drag.last_fast_key = None;
    app.visual_drag.last_synced_key = None;
    app.sync_ui_from_doc();
}

fn commit_move_times(
    app: &mut EditorApp,
    coords: &ScriptCoords,
    time_ms: i64,
    t1: Option<i64>,
    t2: Option<i64>,
) {
    if let Err(err) = app.shell.doc.flush_amend() {
        app.notify_error(format!("Visual edit flush failed: {err}"));
        return;
    }
    let mut baselines = Vec::new();
    let Some(_active) = collect_target_baselines(app, &mut baselines) else {
        return;
    };
    let round2 = |v: f64| -> f64 { (v * 100.0).round() / 100.0 };
    let mut cmds = Vec::with_capacity(baselines.len());
    for (idx, base_text) in baselines {
        let Some(ev) = app
            .shell
            .doc
            .script()
            .events_section()
            .and_then(|s| s.get_event(idx))
        else {
            continue;
        };
        let eff = evaluate_visual_state_with_text(
            app.shell.doc.script(),
            ev,
            &base_text,
            coords,
            time_ms,
        );
        let (p1, p2) = eff.move_tag.map_or_else(
            || {
                (
                    eff.pos,
                    Point2::new((eff.pos.x + 120.0).min(coords.play_res_x), eff.pos.y),
                )
            },
            |mv| (mv.p1, mv.p2),
        );
        app.visual_drag.tag_scratch.clear();
        if let (Some(a), Some(b)) = (t1, t2) {
            let _ = write!(
                app.visual_drag.tag_scratch,
                "\\move({},{},{},{},{a},{b})",
                round2(p1.x),
                round2(p1.y),
                round2(p2.x),
                round2(p2.y),
            );
        } else {
            let _ = write!(
                app.visual_drag.tag_scratch,
                "\\move({},{},{},{})",
                round2(p1.x),
                round2(p1.y),
                round2(p2.x),
                round2(p2.y),
            );
        }
        upsert_tag_replacing_into(
            &base_text,
            "move",
            Some("pos"),
            &app.visual_drag.tag_scratch,
            None,
            &mut app.visual_drag.text_scratch,
        );
        if app.visual_drag.text_scratch != base_text {
            cmds.push(EditCommand::ModifyEventText {
                index: idx,
                before: base_text,
                after: app.visual_drag.text_scratch.clone(),
            });
        }
    }
    let cmd = match cmds.len() {
        0 => return,
        1 => match cmds.pop() {
            Some(c) => c,
            None => return,
        },
        _ => EditCommand::Batch(cmds),
    };
    if let Err(err) = app.commit_and_sync("visual move times", cmd, CommitType::TEXT) {
        app.notify_error(format!("Visual edit failed: {err}"));
        return;
    }
    app.visual_drag.last_fast_key = None;
    app.visual_drag.last_synced_key = None;
}

fn commit_discrete_op(
    app: &mut EditorApp,
    desc: &str,
    coords: &ScriptCoords,
    time_ms: i64,
    op: &VisualEditOp,
) {
    if let Err(err) = app.shell.doc.flush_amend() {
        app.notify_error(format!("Visual edit flush failed: {err}"));
        return;
    }
    let mut baselines = Vec::new();
    let Some(active) = collect_target_baselines(app, &mut baselines) else {
        return;
    };
    if let Some(cmd) = build_visual_edit_command(
        app.shell.doc.script(),
        &baselines,
        active,
        coords,
        time_ms,
        op,
    ) {
        if let Err(err) = app.commit_and_sync(desc, cmd, CommitType::TEXT) {
            app.notify_error(format!("Visual edit failed: {err}"));
            return;
        }
        app.visual_drag.last_fast_key = None;
        app.visual_drag.last_synced_key = None;
    }
}

fn apply_live_drag_op(
    app: &mut EditorApp,
    desc: &str,
    coords: &ScriptCoords,
    time_ms: i64,
    op: &VisualEditOp,
) {
    if !app.visual_drag.active_drag {
        begin_drag_session(app);
    }
    let Some(active) = app.shell.doc.active_line() else {
        return;
    };

    if app.visual_drag.baselines.len() == 1 {
        let (idx, ref base_text) = app.visual_drag.baselines[0];
        let Some((_, _, ref cached_ev)) = app.visual_drag.cached_active_event else {
            return;
        };
        apply_visual_op_into(
            app.shell.doc.script(),
            cached_ev,
            base_text,
            true,
            coords,
            time_ms,
            op,
            &mut app.visual_drag.tag_scratch,
            &mut app.visual_drag.text_scratch,
        );
        if let Err(err) = app
            .shell
            .doc
            .amend_text(idx, desc, &app.visual_drag.text_scratch)
        {
            app.notify_error(format!("Visual edit failed: {err}"));
            return;
        }
        app.shell
            .editbox
            .text_buf
            .clone_from(&app.visual_drag.text_scratch);
        return;
    }

    if app.visual_drag.baselines.len() > 1 {
        if app.visual_drag.multi_committed {
            if let Err(err) = app.shell.doc.undo() {
                app.notify_error(format!("Visual edit undo failed: {err}"));
                return;
            }
            app.visual_drag.multi_committed = false;
        }
        if let Some(cmd) = build_visual_edit_command(
            app.shell.doc.script(),
            &app.visual_drag.baselines,
            active,
            coords,
            time_ms,
            op,
        ) {
            match app.shell.doc.commit(desc, cmd, CommitType::TEXT) {
                Ok(_) => {
                    app.visual_drag.multi_committed = true;
                    app.sync_ui_from_doc();
                }
                Err(err) => {
                    app.notify_error(format!("Visual edit failed: {err}"));
                    app.sync_ui_from_doc();
                }
            }
        } else {
            app.sync_ui_from_doc();
        }
    }
}

fn apply_live_vector_clip(
    app: &mut EditorApp,
    inverted: bool,
    coords: &ScriptCoords,
    time_ms: i64,
) {
    if !app.visual_drag.active_drag {
        begin_drag_session(app);
    }
    let desc = if inverted {
        "visual inverse vector clip"
    } else {
        "visual vector clip"
    };

    if app.visual_drag.baselines.len() == 1 {
        let (idx, ref base_text) = app.visual_drag.baselines[0];
        let rel_window = app
            .visual_drag
            .cached_active_event
            .as_ref()
            .map(|(_, _, ev)| {
                let s = i64::from(ev.start().as_cs()) * 10;
                let e = i64::from(ev.end().as_cs()) * 10;
                (time_ms - s, (e - s).max(1))
            });
        // Zero-allocation hot path: reads `vclip_tag_scratch` directly into `text_scratch`.
        apply_vector_clip_tag_into(
            base_text,
            &app.shell.video.overlay.vclip_tag_scratch,
            inverted,
            rel_window,
            &mut app.visual_drag.text_scratch,
        );
        if let Err(err) = app
            .shell
            .doc
            .amend_text(idx, desc, &app.visual_drag.text_scratch)
        {
            app.notify_error(format!("Visual vector clip failed: {err}"));
            return;
        }
        app.shell
            .editbox
            .text_buf
            .clone_from(&app.visual_drag.text_scratch);
        return;
    }

    let tag = app.shell.video.overlay.vclip_tag_scratch.clone();
    apply_live_drag_op(
        app,
        desc,
        coords,
        time_ms,
        &VisualEditOp::SetVectorClip { tag, inverted },
    );
}

fn apply_live_perspective(app: &mut EditorApp, tags: &edit_ops::visual::PerspectiveTags) {
    if !app.visual_drag.active_drag {
        begin_drag_session(app);
    }
    let Some(active) = app.shell.doc.active_line() else {
        return;
    };
    let base_idx = app
        .visual_drag
        .baselines
        .iter()
        .position(|(idx, _)| *idx == active);
    if let Some(pos) = base_idx {
        let base_ref = &app.visual_drag.baselines[pos].1;
        apply_perspective_tags_into(
            base_ref,
            tags,
            &mut app.visual_drag.tag_scratch,
            &mut app.visual_drag.persp_scratch,
            &mut app.visual_drag.text_scratch,
        );
    } else {
        let Some(base) = app
            .shell
            .doc
            .effective_event_text(active)
            .map(str::to_owned)
        else {
            return;
        };
        apply_perspective_tags_into(
            &base,
            tags,
            &mut app.visual_drag.tag_scratch,
            &mut app.visual_drag.persp_scratch,
            &mut app.visual_drag.text_scratch,
        );
    }
    if let Err(err) =
        app.shell
            .doc
            .amend_text(active, "visual perspective", &app.visual_drag.text_scratch)
    {
        app.notify_error(format!("Visual perspective failed: {err}"));
        return;
    }
    app.shell
        .editbox
        .text_buf
        .clone_from(&app.visual_drag.text_scratch);
}
