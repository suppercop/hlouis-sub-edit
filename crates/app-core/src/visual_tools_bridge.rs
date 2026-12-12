//! Bridge wiring [`ui_video::VideoPanelState`] visual typesetting tools to
//! [`document::DocumentController`] via [`edit_ops::visual`] with full undo/redo and a single
//! amend per drag (both single-line and multi-line selections).

use crate::EditorApp;
use ass_core::tags::RawOverrideItem;
use ass_core::{AssEvent, EditCommand, scan_override_block};
use document::CommitType;
use edit_ops::visual::{
    MoveDragTarget, PerspectiveTags, Point2, RectClipSpec, ScriptCoords, VisualEditOp,
    apply_perspective_tags_into, apply_vector_clip_tag_into, apply_visual_op_into,
    build_visual_edit_command, evaluate_visual_state_with_text, is_valid_perspective_quad,
    libass_screen_z, project_perspective_point, solve_perspective_quad, upsert_tag_replacing_into,
};
use std::fmt::Write as _;
use ui_video::{
    ActiveVisualTool, EyedropperTarget, OverlayMoveTarget, VectorClipMode, VectorClipPath,
    VisualOverlayEvent,
};

type FastOverlayKey = (u8, Option<usize>, u64, Option<u32>, u64, u64, u64);
type SyncedOverlayKey = (u8, Option<usize>, u64, u64, Option<u32>, u64, u64, u64);

/// Persistent drag/amend session + O(1) per-frame caches stored inside [`EditorApp`] so:
/// - idle frames and typing frames on 200k-line scripts perform **zero** `EventsSection::get_event`
///   scans and **zero** heap allocations;
/// - continuous drags commit as one undo/redo step with zero per-frame allocations on the
///   single-line hot path.
pub struct VisualDragSession {
    active_drag: bool,
    drag_target_second: bool,
    baselines: Vec<(usize, String)>,
    multi_preview: Vec<(usize, String)>,
    multi_preview_rev: u64,
    multi_preview_desc: String,
    tag_scratch: String,
    text_scratch: String,
    persp_scratch: String,
    /// Cached `ScriptCoords` keyed by `(doc_slot, non_text_rev, video_w_bits, video_h_bits, aspect_bits)`.
    cached_coords: Option<(u8, u64, u64, u64, u64, ScriptCoords)>,
    /// Cached active `AssEvent` metadata keyed by `(doc_slot, active_idx, non_text_rev)` so text-only
    /// revisions and single-line drags never scan `EventsSection::get_event`.
    cached_active_event: Option<(u8, usize, u64, AssEvent)>,
    /// Fast-path key `(doc_slot, active, doc_revision, opt_video_frame, aspect_bits, play_res_x_bits, play_res_y_bits)` for idle frames.
    last_fast_key: Option<FastOverlayKey>,
    /// Semantic overlay sync key `(doc_slot, active, non_text_rev, override_hash, opt_video_frame, aspect_bits, play_res_x_bits, play_res_y_bits)`.
    last_synced_key: Option<SyncedOverlayKey>,
    /// Cached `(doc_slot, active, rev, has_time_varying_tags)` indicating whether active text contains `\move` or `\t`.
    cached_time_varying_tags: Option<(u8, Option<usize>, u64, bool)>,
    /// Tracks whether `revision()` advanced via `amend_text` since `cached_active_event` was loaded.
    cached_rev_at_load: u64,
    /// Number of full overlay evaluations executed (used by perf regression tests).
    overlay_eval_count: u64,
}

impl Default for VisualDragSession {
    fn default() -> Self {
        Self {
            active_drag: false,
            drag_target_second: false,
            baselines: Vec::with_capacity(16),
            multi_preview: Vec::with_capacity(16),
            multi_preview_rev: 0,
            multi_preview_desc: String::with_capacity(64),
            tag_scratch: String::with_capacity(128),
            text_scratch: String::with_capacity(8192),
            persp_scratch: String::with_capacity(256),
            cached_coords: None,
            cached_active_event: None,
            last_fast_key: None,
            last_synced_key: None,
            cached_time_varying_tags: None,
            cached_rev_at_load: 0,
            overlay_eval_count: 0,
        }
    }
}

impl VisualDragSession {
    /// Returns `true` while a live visual-tool drag session is in progress.
    #[inline]
    #[must_use]
    pub const fn is_active(&self) -> bool {
        self.active_drag
    }

    /// Returns `true` when the active visual drag session targets the second subtitle (`Opus #34`).
    #[inline]
    #[must_use]
    pub const fn is_dragging_second(&self) -> bool {
        self.drag_target_second
    }

    /// Test hook: starts a drag on the main (`second = false`) or second subtitle with an uncommitted
    /// multi-line preview, as the visual tools do while dragging.
    #[cfg(test)]
    pub(crate) fn test_begin_preview(&mut self, second: bool, preview: Vec<(usize, String)>) {
        self.active_drag = true;
        self.drag_target_second = second;
        self.multi_preview = preview;
        self.multi_preview_rev = self.multi_preview_rev.wrapping_add(1);
    }

    /// Returns the cumulative number of full visual-overlay evaluations performed.
    #[inline]
    #[must_use]
    pub const fn overlay_eval_count(&self) -> u64 {
        self.overlay_eval_count
    }

    /// Returns a monotonic revision counter for multi-line drag previews.
    #[inline]
    #[must_use]
    pub const fn multi_preview_rev(&self) -> u64 {
        self.multi_preview_rev
    }

    /// Returns the uncommitted multi-line drag preview text for event `idx`, if active.
    #[inline]
    #[must_use]
    pub(crate) fn preview_text_for(&self, idx: usize) -> Option<&str> {
        if !self.active_drag || self.multi_preview.is_empty() {
            return None;
        }
        self.multi_preview
            .iter()
            .find(|(line_idx, _)| *line_idx == idx)
            .map(|(_, text)| text.as_str())
    }

    /// Aborts any active visual-tool drag session without committing stale baselines (e.g. on
    /// mid-drag `Ctrl+Z` / `Ctrl+Y` or external document change).
    pub fn cancel_active_drag(&mut self) {
        self.active_drag = false;
        self.drag_target_second = false;
        self.baselines.clear();
        if !self.multi_preview.is_empty() {
            self.multi_preview.clear();
            self.multi_preview_rev = self.multi_preview_rev.wrapping_add(1);
        }
        self.multi_preview_desc.clear();
        self.last_fast_key = None;
        self.last_synced_key = None;
        self.cached_time_varying_tags = None;
    }

    /// Invalidates all cached `PlayRes`/event/overlay state and aborts any in-progress drag
    /// session (must be called whenever the active script is replaced).
    pub fn invalidate(&mut self) {
        self.active_drag = false;
        self.drag_target_second = false;
        self.baselines.clear();
        if !self.multi_preview.is_empty() {
            self.multi_preview.clear();
            self.multi_preview_rev = self.multi_preview_rev.wrapping_add(1);
        }
        self.multi_preview_desc.clear();
        self.cached_coords = None;
        self.cached_active_event = None;
        self.last_fast_key = None;
        self.last_synced_key = None;
        self.cached_time_varying_tags = None;
        self.cached_rev_at_load = 0;
        self.tag_scratch.clear();
        self.text_scratch.clear();
        self.persp_scratch.clear();
    }
}

/// Returns `true` if `text` contains any `\move` or `\t` override tag (which makes visual-tool
/// handle positions time-dependent across video frames).
fn text_has_time_varying_tags(text: &str) -> bool {
    let bytes = text.as_bytes();
    if !bytes.contains(&b'\\') {
        return false;
    }
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            let mut found = false;
            let (end, _) = scan_override_block(text, i + 1, |item| {
                if let RawOverrideItem::Tag { name, .. } = item
                    && (name == "move" || name == "t")
                {
                    found = true;
                }
            });
            if found {
                return true;
            }
            i = end.max(i + 1);
        } else {
            i += 1;
        }
    }
    false
}

/// Handles `tool/visual/*` command IDs from the command registry / hotkeys (including
/// Perspective and all hotkey-bindable Vector Clip sub-modes).
pub fn try_run_visual_command(app: &mut EditorApp, cmd_id: &str) -> bool {
    let (tool, vclip_mode) = match cmd_id {
        "tool/visual/cross" => (ActiveVisualTool::Cross, None),
        "tool/visual/drag" => (ActiveVisualTool::Drag, None),
        "tool/visual/rotatez" => (ActiveVisualTool::RotateZ, None),
        "tool/visual/rotatexy" => (ActiveVisualTool::RotateXY, None),
        "tool/visual/scale" => (ActiveVisualTool::Scale, None),
        "tool/visual/clip" => (ActiveVisualTool::RectClip, None),
        "tool/visual/vector_clip" => (ActiveVisualTool::VectorClip, None),
        "tool/visual/perspective" => (ActiveVisualTool::Perspective, None),
        "tool/visual/vector_clip/drag" => {
            (ActiveVisualTool::VectorClip, Some(VectorClipMode::Drag))
        }
        "tool/visual/vector_clip/line" => {
            (ActiveVisualTool::VectorClip, Some(VectorClipMode::Line))
        }
        "tool/visual/vector_clip/bezier" => {
            (ActiveVisualTool::VectorClip, Some(VectorClipMode::Bicubic))
        }
        "tool/visual/vector_clip/convert" => {
            (ActiveVisualTool::VectorClip, Some(VectorClipMode::Convert))
        }
        "tool/visual/vector_clip/insert" => {
            (ActiveVisualTool::VectorClip, Some(VectorClipMode::Insert))
        }
        "tool/visual/vector_clip/delete" => {
            (ActiveVisualTool::VectorClip, Some(VectorClipMode::Remove))
        }
        "tool/visual/vector_clip/freehand" => {
            (ActiveVisualTool::VectorClip, Some(VectorClipMode::Freehand))
        }
        "tool/visual/vector_clip/freehand_smooth" => (
            ActiveVisualTool::VectorClip,
            Some(VectorClipMode::FreehandSmooth),
        ),
        _ => return false,
    };
    if active_visual_target_mismatch(app) {
        clear_visual_overlay_on_mismatch(app);
        return true;
    }
    app.shell.video.set_active_tool(tool);
    if let Some(mode) = vclip_mode {
        app.shell.video.vclip_mode = mode;
    }
    end_drag_session(app);
    true
}

#[inline]
fn active_visual_target_is_second(app: &EditorApp) -> bool {
    crate::second_sub_bridge::video_target_is_second(app)
        && crate::second_sub_bridge::edit_target_is_second(app)
}

#[inline]
fn active_visual_target_mismatch(app: &EditorApp) -> bool {
    crate::second_sub_bridge::video_target_is_second(app)
        != crate::second_sub_bridge::edit_target_is_second(app)
}

/// Clears/hides stale visual-tool handles and aborts any dangling drag/events when video preview
/// target and edit target point at different subtitles (`R-22`).
fn clear_visual_overlay_on_mismatch(app: &mut EditorApp) {
    if app.visual_drag.active_drag {
        rollback_drag_session(app);
    }
    if app.shell.video.overlay.is_dragging() || app.shell.video.dragging_vertex.is_some() {
        app.shell.video.cancel_active_drag();
    }
    app.shell.video.overlay.pending_drag_cancel = None;
    app.shell.video.overlay.pending_events.clear();
    app.shell.video.active_tool = ActiveVisualTool::Cross;
    app.shell.video.vclip_selected_vertex = None;
    app.shell.video.overlay.hover_script_pos = None;
    app.shell.video.overlay.has_move = false;
    app.shell.video.overlay.move_t1 = None;
    app.shell.video.overlay.move_t2 = None;
    app.shell.video.overlay.rot_z = 0.0;
    app.shell.video.overlay.rot_x = 0.0;
    app.shell.video.overlay.rot_y = 0.0;
    app.shell.video.overlay.scale_x = 100.0;
    app.shell.video.overlay.scale_y = 100.0;
    app.shell.video.overlay.rect_clip_inverted = false;
    app.shell.video.overlay.vclip_inverted = false;
    if !app.shell.video.vclip_path.vertices.is_empty() || app.shell.video.vclip_path.inverted {
        app.shell.video.vclip_path = VectorClipPath::default();
    }
    app.visual_drag.last_fast_key = None;
    app.visual_drag.last_synced_key = None;
    app.visual_drag.cached_active_event = None;
    app.visual_drag.cached_time_varying_tags = None;
}

#[inline]
fn visual_target_doc(app: &EditorApp, use_second: bool) -> Option<&document::DocumentController> {
    if use_second {
        app.second_sub.as_ref().map(|s| &s.doc)
    } else {
        Some(&app.shell.doc)
    }
}

fn commit_visual_edit(
    app: &mut EditorApp,
    use_second: bool,
    desc: &str,
    cmd: EditCommand,
) -> Result<(), crate::AppError> {
    if use_second {
        if let Some(ref mut sec) = app.second_sub {
            sec.commit_edit(cmd, CommitType::TEXT, desc)
                .map_err(|e| crate::AppError::Edit(e.to_string()))?;
            app.second_sub_range_sync_key = None;
            crate::second_sub_bridge::update_second_sub_dirty_menu_flags(app);
            app.shell.editbox.invalidate_cache();
            app.transport.invalidate();
        }
        Ok(())
    } else {
        app.commit_and_sync(desc, cmd, CommitType::TEXT)
    }
}

fn flush_visual_amend(app: &mut EditorApp, use_second: bool) -> Result<(), String> {
    if use_second {
        if let Some(ref mut sec) = app.second_sub {
            sec.doc.flush_amend().map_err(|e| e.to_string())?;
        }
        Ok(())
    } else {
        app.shell.doc.flush_amend().map_err(|e| e.to_string())
    }
}

/// Returns the cached [`ScriptCoords`] (recomputing only when `non_text_revision`, upright video
/// dimensions, active subtitle slot, or effective display aspect ratio changes).
#[inline]
pub fn current_script_coords_cached(app: &mut EditorApp) -> ScriptCoords {
    let use_second = crate::second_sub_bridge::video_target_is_second(app);
    let slot = u8::from(use_second);
    let doc = visual_target_doc(app, use_second).unwrap_or(&app.shell.doc);
    let non_text_rev = doc.non_text_revision();
    let (uvw, uvh) = app.upright_video_dimensions();
    let (vw, vh) = if uvw > 0 && uvh > 0 {
        (f64::from(uvw), f64::from(uvh))
    } else {
        (
            app.shell.video.display.video_w,
            app.shell.video.display.video_h,
        )
    };
    let aspect = app.shell.video.display.effective_aspect();
    let width_bits = vw.to_bits();
    let height_bits = vh.to_bits();
    let ar_b = aspect.to_bits();

    if let Some((s, r, w, h, a, coords)) = app.visual_drag.cached_coords
        && s == slot
        && r == non_text_rev
        && w == width_bits
        && h == height_bits
        && a == ar_b
    {
        return coords;
    }

    let coords = ScriptCoords::from_script(doc.script(), vw, vh, aspect);
    app.visual_drag.cached_coords =
        Some((slot, non_text_rev, width_bits, height_bits, ar_b, coords));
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

/// Ensures `app.visual_drag.cached_active_event` is populated for `(doc_slot, idx, non_text_rev)` so
/// subsequent frames never call `EventsSection::get_event(idx)`.
fn ensure_cached_active_event(
    app: &mut EditorApp,
    use_second: bool,
    idx: usize,
    non_text_rev: u64,
) -> bool {
    let slot = u8::from(use_second);
    if let Some((cached_slot, cached_idx, cached_rev, _)) = app.visual_drag.cached_active_event
        && cached_slot == slot
        && cached_idx == idx
        && cached_rev == non_text_rev
    {
        return true;
    }
    let Some(doc) = visual_target_doc(app, use_second) else {
        app.visual_drag.cached_active_event = None;
        return false;
    };
    let rev = doc.revision();
    let Some(ev) = doc
        .script()
        .events_section()
        .and_then(|s| s.get_event(idx))
        .cloned()
    else {
        app.visual_drag.cached_active_event = None;
        return false;
    };
    app.visual_drag.cached_active_event = Some((slot, idx, non_text_rev, ev));
    app.visual_drag.cached_rev_at_load = rev;
    true
}

/// Syncs active line visual tags (evaluated frame-accurately at the current video frame) into
/// `app.shell.video` before `AppShell::show_with_providers`.
///
/// Keyed on `(doc_slot, active_line, non_text_revision, hash_override_blocks(active_text), video_frame, aspect, play_res)`
/// with a fast-path check on `(doc_slot, active_line, revision, video_frame, aspect, play_res)` so typing outside
/// override blocks on a 200k-line script does **zero** `EventsSection::get_event` scans,
/// **zero** tag parsing, and **zero** heap allocations.
#[allow(clippy::too_many_lines)]
pub fn sync_video_overlay_from_doc(app: &mut EditorApp) {
    let coords = current_script_coords_cached(app);
    app.shell.video.overlay.play_res_x = coords.play_res_x;
    app.shell.video.overlay.play_res_y = coords.play_res_y;

    if active_visual_target_mismatch(app) {
        clear_visual_overlay_on_mismatch(app);
        return;
    }

    if app.shell.video.overlay.is_dragging() || app.visual_drag.active_drag {
        return;
    }

    let use_second = active_visual_target_is_second(app);
    let slot = u8::from(use_second);
    let Some(doc) = visual_target_doc(app, use_second) else {
        app.visual_drag.last_fast_key = None;
        app.visual_drag.last_synced_key = None;
        app.visual_drag.cached_active_event = None;
        return;
    };
    let active = doc.active_line();
    let rev = doc.revision();
    let non_text_rev = doc.non_text_revision();
    let (frame, time_ms) = app
        .shell
        .playback
        .as_ref()
        .map_or((0, 0), |pb| (pb.current_frame(), pb.current_time_ms()));
    let aspect_bits = coords.display_aspect.to_bits();
    let play_res_bits = (coords.play_res_x.to_bits(), coords.play_res_y.to_bits());

    // Omit `frame` in `Cross` mode (no animated visual handles painted) and for non-Cross tools
    // whenever the active line has no `\move` or `\t` tags (B27: 0 evals/frame during playback).
    let key_frame = if app.shell.video.active_tool == ActiveVisualTool::Cross {
        None
    } else {
        let has_time_tags = match app.visual_drag.cached_time_varying_tags {
            Some((c_slot, c_act, c_rev, flag))
                if c_slot == slot && c_act == active && c_rev == rev =>
            {
                flag
            }
            _ => {
                let flag = active
                    .and_then(|idx| doc.effective_event_text(idx))
                    .is_some_and(text_has_time_varying_tags);
                app.visual_drag.cached_time_varying_tags = Some((slot, active, rev, flag));
                flag
            }
        };
        has_time_tags.then_some(frame)
    };

    // O(1) idle-frame & playback fast path: nothing changed since last sync.
    let fast_key = (
        slot,
        active,
        rev,
        key_frame,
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

    // Ensure active event metadata is cached (O(1) hit on all text-only revisions!).
    if !ensure_cached_active_event(app, use_second, idx, non_text_rev) {
        app.visual_drag.last_fast_key = Some(fast_key);
        return;
    }

    let doc = if use_second {
        app.second_sub.as_ref().map_or(&app.shell.doc, |s| &s.doc)
    } else {
        &app.shell.doc
    };
    // in-place `amend_cur_text` buffer directly without touching `EventsSection`; otherwise
    // fall back to the cached event's text (also O(1), zero `get_event` scan).
    let active_text_hash = {
        let cached_text = app
            .visual_drag
            .cached_active_event
            .as_ref()
            .map_or("", |(_, _, _, ev)| ev.text());
        let text = if rev != app.visual_drag.cached_rev_at_load
            && let Some(eff_txt) = doc.effective_event_text(idx)
        {
            eff_txt
        } else {
            cached_text
        };
        hash_override_blocks(text)
    };

    let sync_key = (
        slot,
        Some(idx),
        non_text_rev,
        active_text_hash,
        key_frame,
        aspect_bits,
        play_res_bits.0,
        play_res_bits.1,
    );
    app.visual_drag.last_fast_key = Some(fast_key);
    if app.visual_drag.last_synced_key == Some(sync_key) {
        return;
    }
    app.visual_drag.last_synced_key = Some(sync_key);
    app.visual_drag.overlay_eval_count = app.visual_drag.overlay_eval_count.saturating_add(1);

    // Evaluate visual state using cached AssEvent metadata + current effective text (zero get_event).
    let Some((_, _, _, ref cached_ev)) = app.visual_drag.cached_active_event else {
        return;
    };
    let eff_text = if rev == app.visual_drag.cached_rev_at_load {
        cached_ev.text()
    } else {
        doc.effective_event_text(idx)
            .unwrap_or_else(|| cached_ev.text())
    };

    app.shell.video.active_line_start_ms = i64::from(cached_ev.start().as_cs()) * 10;
    app.shell.video.active_line_end_ms = i64::from(cached_ev.end().as_cs()) * 10;

    let eff = evaluate_visual_state_with_text(doc.script(), cached_ev, eff_text, &coords, time_ms);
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

    let (fax, fay) = parse_leading_shear(eff_text);
    let [hw, hh] = compute_perspective_ref_half(doc.script(), cached_ev, eff_text, &coords);
    app.shell.video.perspective_ref_half = [hw, hh];
    let ptags = PerspectiveTags {
        pos: eff.pos,
        org: eff.org,
        frx: eff.frx,
        fry: eff.fry,
        frz: eff.frz,
        fscx: eff.fscx,
        fscy: eff.fscy,
        fax,
        fay,
    };
    let screen_z = libass_screen_z(coords.play_res_y);
    let local_corners = [(-hw, -hh), (hw, -hh), (hw, hh), (-hw, hh)];
    let pos_org_delta = (eff.pos.x - eff.org.x).hypot(eff.pos.y - eff.org.y);
    let mut quad_pts = [Point2::new(0.0, 0.0); 4];
    let mut all_ok = true;
    for (i, &(lx, ly)) in local_corners.iter().enumerate() {
        let projected = if pos_org_delta <= 1e-4 {
            project_perspective_point(&ptags, lx, ly, screen_z)
        } else {
            // When \pos != \org, keep planar center anchored near eff.pos with orientation tags.
            let mut local_tags = ptags;
            local_tags.org = eff.pos;
            project_perspective_point(&local_tags, lx, ly, screen_z)
        };
        if let Some(pt) = projected {
            quad_pts[i] = pt;
        } else {
            all_ok = false;
            break;
        }
    }
    if all_ok && is_valid_perspective_quad(quad_pts) {
        for i in 0..4 {
            app.shell.video.perspective_quad[i] = [quad_pts[i].x, quad_pts[i].y];
        }
    } else {
        app.shell.video.perspective_quad = [
            [eff.pos.x - hw, eff.pos.y - hh],
            [eff.pos.x + hw, eff.pos.y - hh],
            [eff.pos.x + hw, eff.pos.y + hh],
            [eff.pos.x - hw, eff.pos.y + hh],
        ];
    }
}

fn parse_leading_shear(text: &str) -> (f64, f64) {
    let mut fax = 0.0;
    let mut fay = 0.0;
    if text.as_bytes().first() != Some(&b'{') {
        return (fax, fay);
    }
    let _ = scan_override_block(text, 1, |item| {
        if let RawOverrideItem::Tag { name, raw_args } = item {
            if name == "fax"
                && let Ok(v) = raw_args.trim().parse::<f64>()
                && v.is_finite()
            {
                fax = v;
            } else if name == "fay"
                && let Ok(v) = raw_args.trim().parse::<f64>()
                && v.is_finite()
            {
                fay = v;
            }
        }
    });
    (fax, fay)
}

fn compute_perspective_ref_half(
    script: &ass_core::ScriptFile,
    ev: &AssEvent,
    eff_text: &str,
    coords: &ScriptCoords,
) -> [f64; 2] {
    let font_size = script
        .styles_section()
        .and_then(|s| {
            s.styles()
                .find(|st| ev.style_matches_ignore_ascii_case(st.name().trim_start_matches('*')))
        })
        .map_or(
            (coords.play_res_y * 0.05).max(16.0),
            ass_core::AssStyle::fontsize,
        )
        .max(8.0);
    let mut max_line_chars = 0usize;
    let mut cur_line_chars = 0usize;
    let mut line_count = 1usize;
    let bytes = eff_text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'{'
            && let Some(close) = bytes[i + 1..].iter().position(|&b| b == b'}')
        {
            i += close + 2;
            continue;
        }
        if bytes[i] == b'\\' && i + 1 < bytes.len() && matches!(bytes[i + 1], b'N' | b'n') {
            max_line_chars = max_line_chars.max(cur_line_chars);
            cur_line_chars = 0;
            line_count += 1;
            i += 2;
            continue;
        }
        let ch = eff_text[i..].chars().next();
        let step = ch.map_or(1, char::len_utf8);
        cur_line_chars += 1;
        i += step;
    }
    max_line_chars = max_line_chars.max(cur_line_chars);
    #[allow(clippy::cast_precision_loss)]
    let approx_w = (max_line_chars.max(4) as f64) * font_size * 0.55;
    #[allow(clippy::cast_precision_loss)]
    let approx_h = (line_count.max(1) as f64) * font_size * 1.1;
    let hw = (approx_w * 0.5).clamp(16.0, (coords.play_res_x * 0.45).max(16.0));
    let hh = (approx_h * 0.5).clamp(12.0, (coords.play_res_y * 0.45).max(12.0));
    [hw, hh]
}

/// Drains pending visual overlay events emitted during `AppShell::show_with_providers` and
/// applies them to `app.shell.doc` through `EditCommand` / `amend_text`.
///
/// Performs zero work and zero allocations on frames with no pending visual overlay events.
#[allow(clippy::too_many_lines)]
pub fn process_pending_visual_events(app: &mut EditorApp) {
    process_eyedropper_pick(app);
    if app.shell.video.overlay.take_drag_cancel().is_some() {
        rollback_drag_session(app);
        app.shell.video.overlay.pending_events.clear();
        if active_visual_target_mismatch(app) {
            clear_visual_overlay_on_mismatch(app);
        }
        return;
    }
    if active_visual_target_mismatch(app) {
        clear_visual_overlay_on_mismatch(app);
        return;
    }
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
        let msg = app.fmt_msg(
            "status-eyedropper-copied",
            &[("bgr", &pick.ass_bgr), ("hex", &pick.hex_rgb)],
            &format!(
                "Copied eyedropper color {} ({})",
                pick.ass_bgr, pick.hex_rgb
            ),
        );
        app.notify_status(msg);
        return;
    }
    if active_visual_target_mismatch(app) {
        return;
    }

    let use_second = active_visual_target_is_second(app);
    let (tag_name, also_remove, desc) = match pick.target {
        EyedropperTarget::Primary => (r"\c", Some(r"\1c"), "eyedropper primary color"),
        EyedropperTarget::Outline => (r"\3c", None, "eyedropper outline color"),
        EyedropperTarget::Shadow => (r"\4c", None, "eyedropper shadow color"),
        EyedropperTarget::Clipboard => unreachable!(),
    };
    let mut tag_val = String::with_capacity(tag_name.len() + pick.ass_bgr.len() + 1);
    tag_val.push_str(tag_name);
    tag_val.push_str(&pick.ass_bgr);

    if let Err(err) = flush_visual_amend(app, use_second) {
        app.notify_error(format!("Eyedropper edit flush failed: {err}"));
        return;
    }
    let mut baselines = Vec::new();
    let _ = collect_target_baselines(app, use_second, &mut baselines);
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
        if let Err(err) = commit_visual_edit(app, use_second, desc, cmd) {
            app.notify_error(format!("Eyedropper edit failed: {err}"));
            return;
        }
        app.visual_drag.last_fast_key = None;
        app.visual_drag.last_synced_key = None;
    }
    app.clipboard.clone_from(&pick.hex_rgb);
    app.shell.pending_copy_text = Some(pick.hex_rgb.clone());
    let msg = app.fmt_msg(
        "status-eyedropper-picked",
        &[("hex", &pick.hex_rgb), ("tag", &tag_val)],
        &format!("Picked {} ({})", pick.hex_rgb, tag_val),
    );
    app.notify_status(msg);
}

fn collect_target_baselines(
    app: &EditorApp,
    use_second: bool,
    out: &mut Vec<(usize, String)>,
) -> Option<usize> {
    out.clear();
    let doc = visual_target_doc(app, use_second)?;
    let active = doc.active_line()?;
    let sel = doc.selection();
    if sel.is_empty() {
        let txt = doc.effective_event_text(active)?.to_owned();
        out.push((active, txt));
    } else {
        for &idx in sel {
            if let Some(txt) = doc.effective_event_text(idx) {
                out.push((idx, txt.to_owned()));
            }
        }
        if !out.iter().any(|(i, _)| *i == active)
            && let Some(txt) = doc.effective_event_text(active)
        {
            out.push((active, txt.to_owned()));
        }
    }
    Some(active)
}

fn begin_drag_session(app: &mut EditorApp) {
    let use_second = active_visual_target_is_second(app);
    if let Err(err) = flush_visual_amend(app, use_second) {
        app.notify_error(format!("Visual edit flush failed: {err}"));
    }
    if let Some(doc) = visual_target_doc(app, use_second) {
        let non_text_rev = doc.non_text_revision();
        if let Some(active) = doc.active_line() {
            let _ = ensure_cached_active_event(app, use_second, active, non_text_rev);
        }
    }
    let mut baselines = std::mem::take(&mut app.visual_drag.baselines);
    let _ = collect_target_baselines(app, use_second, &mut baselines);
    app.visual_drag.baselines = baselines;
    if !app.visual_drag.multi_preview.is_empty() {
        app.visual_drag.multi_preview.clear();
        app.visual_drag.multi_preview_rev = app.visual_drag.multi_preview_rev.wrapping_add(1);
    }
    app.visual_drag.multi_preview_desc.clear();
    app.visual_drag.drag_target_second = use_second;
    app.visual_drag.active_drag = true;
}

fn rollback_drag_session(app: &mut EditorApp) {
    let use_second = app.visual_drag.drag_target_second;
    let amend_info = visual_target_doc(app, use_second).and_then(|d| {
        d.amended_text_line()
            .map(|(i, _)| (i, d.undo_description().map(str::to_owned)))
    });
    if let Some((amend_idx, ref desc)) = amend_info {
        let orig = app
            .visual_drag
            .baselines
            .iter()
            .find(|(idx, _)| *idx == amend_idx)
            .map(|(_, text)| text.clone());
        let roll_res = if use_second {
            app.second_sub.as_mut().map(|sec| {
                if let (Some(orig_text), Some(desc_str)) = (orig.as_deref(), desc.as_deref()) {
                    sec.doc.amend_text(amend_idx, desc_str, orig_text)?;
                }
                sec.doc.flush_amend()
            })
        } else {
            Some({
                if let (Some(orig_text), Some(desc_str)) = (orig.as_deref(), desc.as_deref()) {
                    app.shell
                        .doc
                        .amend_text(amend_idx, desc_str, orig_text)
                        .and_then(|_| app.shell.doc.flush_amend())
                } else {
                    app.shell.doc.flush_amend()
                }
            })
        };
        if let Some(Err(err)) = roll_res {
            app.notify_error(format!("Visual edit rollback failed: {err}"));
        }
    }
    if use_second && let Some(ref mut sec) = app.second_sub {
        for &(row, _) in &app.visual_drag.baselines {
            sec.update_second_row(row);
        }
        if let Some((amend_idx, _)) = amend_info
            && !app
                .visual_drag
                .baselines
                .iter()
                .any(|&(r, _)| r == amend_idx)
        {
            sec.update_second_row(amend_idx);
        }
        sec.index.bump_revision();
    }
    app.visual_drag.cancel_active_drag();
    app.visual_drag.cached_active_event = None;
    if use_second {
        app.second_sub_range_sync_key = None;
        app.shell.second_sub_ui.panel_state.clear();
        crate::second_sub_bridge::update_second_sub_dirty_menu_flags(app);
        app.shell.editbox.invalidate_cache();
        if let Some(ref sec) = app.second_sub {
            let tc = app.shell.loaded_timecodes.as_ref().or_else(|| {
                app.shell
                    .playback
                    .as_ref()
                    .map(playback::PlaybackController::timecodes)
            });
            app.shell.editbox.sync_active_line(&sec.doc, tc);
        }
        app.transport.invalidate();
    } else {
        app.sync_ui_from_doc();
    }
}

fn end_drag_session(app: &mut EditorApp) {
    if !app.visual_drag.active_drag {
        return;
    }
    let use_second = app.visual_drag.drag_target_second;
    if app.visual_drag.baselines.len() <= 1 {
        let single_row = app.visual_drag.baselines.first().map(|&(i, _)| i);
        if let Err(err) = flush_visual_amend(app, use_second) {
            app.notify_error(format!("Visual edit flush failed: {err}"));
        }
        app.visual_drag.active_drag = false;
        app.visual_drag.drag_target_second = false;
        app.visual_drag.baselines.clear();
        if !app.visual_drag.multi_preview.is_empty() {
            app.visual_drag.multi_preview.clear();
            app.visual_drag.multi_preview_rev = app.visual_drag.multi_preview_rev.wrapping_add(1);
        }
        app.visual_drag.last_fast_key = None;
        app.visual_drag.last_synced_key = None;
        if use_second {
            if let (Some(row), Some(sec)) = (single_row, app.second_sub.as_mut()) {
                sec.update_second_row(row);
            }
            app.second_sub_range_sync_key = None;
            crate::second_sub_bridge::update_second_sub_dirty_menu_flags(app);
            app.shell.editbox.invalidate_cache();
            app.transport.invalidate();
        } else {
            app.sync_ui_from_doc();
        }
        return;
    }

    if let Err(err) = flush_visual_amend(app, use_second) {
        app.notify_error(format!("Visual edit flush failed: {err}"));
    }
    let baselines = std::mem::take(&mut app.visual_drag.baselines);
    let preview = std::mem::take(&mut app.visual_drag.multi_preview);
    if !preview.is_empty() {
        app.visual_drag.multi_preview_rev = app.visual_drag.multi_preview_rev.wrapping_add(1);
    }
    let desc = std::mem::take(&mut app.visual_drag.multi_preview_desc);
    app.visual_drag.active_drag = false;
    app.visual_drag.drag_target_second = false;
    app.visual_drag.last_fast_key = None;
    app.visual_drag.last_synced_key = None;

    let mut edits = Vec::with_capacity(baselines.len().min(preview.len()));
    for ((b_idx, before), (p_idx, after)) in baselines.into_iter().zip(preview) {
        if b_idx == p_idx && before != after {
            edits.push(EditCommand::ModifyEventText {
                index: b_idx,
                before,
                after,
            });
        }
    }
    if edits.is_empty() {
        if !use_second {
            app.sync_ui_from_doc();
        }
        return;
    }
    let cmd = if edits.len() == 1 {
        edits.swap_remove(0)
    } else {
        EditCommand::Batch(edits)
    };
    let label = if desc.is_empty() {
        "visual multi-line edit"
    } else {
        desc.as_str()
    };
    if let Err(err) = commit_visual_edit(app, use_second, label, cmd) {
        app.notify_error(format!("Visual edit failed: {err}"));
        if !use_second {
            app.sync_ui_from_doc();
        }
    }
}

fn commit_move_times(
    app: &mut EditorApp,
    coords: &ScriptCoords,
    time_ms: i64,
    t1: Option<i64>,
    t2: Option<i64>,
) {
    let use_second = active_visual_target_is_second(app);
    if let Err(err) = flush_visual_amend(app, use_second) {
        app.notify_error(format!("Visual edit flush failed: {err}"));
        return;
    }
    let mut baselines = Vec::new();
    let Some(_active) = collect_target_baselines(app, use_second, &mut baselines) else {
        return;
    };
    let round2 = |v: f64| -> f64 { (v * 100.0).round() / 100.0 };
    let mut cmds = Vec::with_capacity(baselines.len());
    let Some(doc) = (if use_second {
        app.second_sub.as_ref().map(|s| &s.doc)
    } else {
        Some(&app.shell.doc)
    }) else {
        return;
    };
    for (idx, base_text) in baselines {
        let Some(ev) = doc.script().events_section().and_then(|s| s.get_event(idx)) else {
            continue;
        };
        let eff = evaluate_visual_state_with_text(doc.script(), ev, &base_text, coords, time_ms);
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
    if let Err(err) = commit_visual_edit(app, use_second, "visual move times", cmd) {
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
    let use_second = active_visual_target_is_second(app);
    if let Err(err) = flush_visual_amend(app, use_second) {
        app.notify_error(format!("Visual edit flush failed: {err}"));
        return;
    }
    let mut baselines = Vec::new();
    let Some(active) = collect_target_baselines(app, use_second, &mut baselines) else {
        return;
    };
    let built = visual_target_doc(app, use_second).and_then(|doc| {
        build_visual_edit_command(doc.script(), &baselines, active, coords, time_ms, op)
    });
    if let Some(cmd) = built {
        if let Err(err) = commit_visual_edit(app, use_second, desc, cmd) {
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
    let use_second = app.visual_drag.drag_target_second;
    let Some(active) =
        visual_target_doc(app, use_second).and_then(document::DocumentController::active_line)
    else {
        return;
    };

    if app.visual_drag.baselines.len() == 1 {
        {
            let Some(doc) = (if use_second {
                app.second_sub.as_ref().map(|s| &s.doc)
            } else {
                Some(&app.shell.doc)
            }) else {
                return;
            };
            let VisualDragSession {
                baselines,
                cached_active_event,
                tag_scratch,
                text_scratch,
                ..
            } = &mut app.visual_drag;
            let (_idx, ref base_text) = baselines[0];
            let Some((_, _, _, ref cached_ev)) = *cached_active_event else {
                return;
            };
            apply_visual_op_into(
                doc.script(),
                cached_ev,
                base_text,
                true,
                coords,
                time_ms,
                op,
                tag_scratch,
                text_scratch,
            );
        }
        let idx = app.visual_drag.baselines[0].0;
        let amend_res = if use_second {
            app.second_sub
                .as_mut()
                .map(|sec| sec.doc.amend_text(idx, desc, &app.visual_drag.text_scratch))
        } else {
            Some(
                app.shell
                    .doc
                    .amend_text(idx, desc, &app.visual_drag.text_scratch),
            )
        };
        if let Some(Err(err)) = amend_res {
            app.notify_error(format!("Visual edit failed: {err}"));
            return;
        }
        if use_second {
            app.second_sub_range_sync_key = None;
            crate::second_sub_bridge::update_second_sub_dirty_menu_flags(app);
        }
        app.shell
            .editbox
            .text_buf
            .clone_from(&app.visual_drag.text_scratch);
        return;
    }

    if app.visual_drag.baselines.len() > 1 {
        apply_live_multi_drag_op(app, desc, coords, time_ms, op, use_second, active);
    }
}

fn apply_live_multi_drag_op(
    app: &mut EditorApp,
    desc: &str,
    coords: &ScriptCoords,
    time_ms: i64,
    op: &VisualEditOp,
    use_second: bool,
    active: usize,
) {
    app.visual_drag.multi_preview_desc.clear();
    app.visual_drag.multi_preview_desc.push_str(desc);
    let baseline_count = app.visual_drag.baselines.len();
    if app.visual_drag.multi_preview.len() != baseline_count {
        app.visual_drag.multi_preview.clear();
        app.visual_drag.multi_preview.extend(
            app.visual_drag
                .baselines
                .iter()
                .map(|(i, t)| (*i, t.clone())),
        );
    }
    let baselines = std::mem::take(&mut app.visual_drag.baselines);
    let mut preview = std::mem::take(&mut app.visual_drag.multi_preview);
    for (pos, (idx, base_text)) in baselines.iter().enumerate() {
        let ev_copy = {
            let Some(doc) = (if use_second {
                app.second_sub.as_ref().map(|s| &s.doc)
            } else {
                Some(&app.shell.doc)
            }) else {
                continue;
            };
            let Some(ev) = doc
                .script()
                .events_section()
                .and_then(|s| s.get_event(*idx))
            else {
                continue;
            };
            apply_visual_op_into(
                doc.script(),
                ev,
                base_text,
                *idx == active,
                coords,
                time_ms,
                op,
                &mut app.visual_drag.tag_scratch,
                &mut app.visual_drag.text_scratch,
            );
            (!use_second).then(|| ev.clone())
        };
        preview[pos].0 = *idx;
        preview[pos].1.clone_from(&app.visual_drag.text_scratch);
        if *idx == active {
            app.shell
                .editbox
                .text_buf
                .clone_from(&app.visual_drag.text_scratch);
        }
        if let Some(ev_copy) = ev_copy {
            app.shell
                .grid
                .sync_row_text_only(*idx, &ev_copy, &app.visual_drag.text_scratch);
        }
    }
    app.visual_drag.baselines = baselines;
    app.visual_drag.multi_preview = preview;
    app.visual_drag.multi_preview_rev = app.visual_drag.multi_preview_rev.wrapping_add(1);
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
    let use_second = app.visual_drag.drag_target_second;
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
            .map(|(_, _, _, ev)| {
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
        let amend_res = if use_second {
            app.second_sub
                .as_mut()
                .map(|sec| sec.doc.amend_text(idx, desc, &app.visual_drag.text_scratch))
        } else {
            Some(
                app.shell
                    .doc
                    .amend_text(idx, desc, &app.visual_drag.text_scratch),
            )
        };
        if let Some(Err(err)) = amend_res {
            app.notify_error(format!("Visual vector clip failed: {err}"));
            return;
        }
        if use_second {
            app.second_sub_range_sync_key = None;
            crate::second_sub_bridge::update_second_sub_dirty_menu_flags(app);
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

fn apply_live_perspective_multi(
    app: &mut EditorApp,
    use_second: bool,
    active: usize,
    tags: &edit_ops::visual::PerspectiveTags,
) {
    app.visual_drag.multi_preview_desc.clear();
    app.visual_drag
        .multi_preview_desc
        .push_str("visual perspective");
    let baseline_count = app.visual_drag.baselines.len();
    if app.visual_drag.multi_preview.len() != baseline_count {
        app.visual_drag.multi_preview.clear();
        app.visual_drag.multi_preview.extend(
            app.visual_drag
                .baselines
                .iter()
                .map(|(i, t)| (*i, t.clone())),
        );
    }
    let baselines = std::mem::take(&mut app.visual_drag.baselines);
    let mut preview = std::mem::take(&mut app.visual_drag.multi_preview);
    for (pos, (idx, base_text)) in baselines.iter().enumerate() {
        apply_perspective_tags_into(
            base_text,
            tags,
            &mut app.visual_drag.tag_scratch,
            &mut app.visual_drag.persp_scratch,
            &mut app.visual_drag.text_scratch,
        );
        preview[pos].0 = *idx;
        preview[pos].1.clone_from(&app.visual_drag.text_scratch);
        if *idx == active {
            app.shell
                .editbox
                .text_buf
                .clone_from(&app.visual_drag.text_scratch);
        }
        if !use_second
            && let Some(ev) = app
                .shell
                .doc
                .script()
                .events_section()
                .and_then(|s| s.get_event(*idx))
        {
            app.shell
                .grid
                .sync_row_text_only(*idx, ev, &app.visual_drag.text_scratch);
        }
    }
    app.visual_drag.baselines = baselines;
    app.visual_drag.multi_preview = preview;
    app.visual_drag.multi_preview_rev = app.visual_drag.multi_preview_rev.wrapping_add(1);
}

fn apply_live_perspective(app: &mut EditorApp, tags: &edit_ops::visual::PerspectiveTags) {
    if !app.visual_drag.active_drag {
        begin_drag_session(app);
    }
    let use_second = app.visual_drag.drag_target_second;
    let Some(active) =
        visual_target_doc(app, use_second).and_then(document::DocumentController::active_line)
    else {
        return;
    };

    if app.visual_drag.baselines.len() > 1 {
        apply_live_perspective_multi(app, use_second, active, tags);
        return;
    }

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
        let Some(base) = visual_target_doc(app, use_second)
            .and_then(|d| d.effective_event_text(active))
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
    let amend_res = if use_second {
        app.second_sub.as_mut().map(|sec| {
            sec.doc
                .amend_text(active, "visual perspective", &app.visual_drag.text_scratch)
        })
    } else {
        Some(
            app.shell
                .doc
                .amend_text(active, "visual perspective", &app.visual_drag.text_scratch),
        )
    };
    if let Some(Err(err)) = amend_res {
        app.notify_error(format!("Visual perspective failed: {err}"));
        return;
    }
    if use_second {
        app.second_sub_range_sync_key = None;
        crate::second_sub_bridge::update_second_sub_dirty_menu_flags(app);
    }
    app.shell
        .editbox
        .text_buf
        .clone_from(&app.visual_drag.text_scratch);
}

#[cfg(test)]
mod w14_6b_unit_tests {
    use super::*;
    use ass_core::parse_ass;

    #[test]
    fn w14_multiedit_drag_updates_preview_without_commit_then_batches_on_release() {
        let raw = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{\\pos(100,200)}A\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{\\pos(300,400)}B\n";
        let mut app = EditorApp::new_without_demo_media(parse_ass(raw).value);
        app.shell.grid.display_cfg.mode = syntax_highlight::TagDisplayMode::Show;
        app.shell.doc.set_selection(Some(0), &[0, 1]);
        app.sync_ui_from_doc();
        let commit_before = app.shell.doc.commit_id();
        let undo_before = app.shell.doc.undo_len();

        begin_drag_session(&mut app);
        let coords = current_script_coords_cached(&mut app);
        for step in 1..=3 {
            apply_live_drag_op(
                &mut app,
                "visual drag",
                &coords,
                1500,
                &VisualEditOp::DragDelta {
                    dx: f64::from(step) * 10.0,
                    dy: 0.0,
                    move_target: MoveDragTarget::Both,
                },
            );
            assert_eq!(
                app.shell.doc.commit_id(),
                commit_before,
                "multi-line visual drag must NOT commit/sync full doc on intermediate frames"
            );
        }
        assert!(app.shell.editbox.text_buf.contains("130"));
        let grid_row1 = app.shell.grid.row_display_text(1).expect("row 1");
        assert!(
            grid_row1.contains("330"),
            "grid preview updated in-place: {grid_row1}"
        );

        end_drag_session(&mut app);
        assert_ne!(app.shell.doc.commit_id(), commit_before);
        assert_eq!(
            app.shell.doc.undo_len(),
            undo_before + 1,
            "drag release must produce one atomic undoable Batch"
        );
        let ev0 = app
            .shell
            .doc
            .script()
            .events()
            .next()
            .expect("ev0")
            .text()
            .to_owned();
        let ev1 = app
            .shell
            .doc
            .script()
            .events()
            .nth(1)
            .expect("ev1")
            .text()
            .to_owned();
        assert!(ev0.contains("130") && ev1.contains("330"));

        app.execute_command("edit/undo").expect("single undo");
        let u0 = app
            .shell
            .doc
            .script()
            .events()
            .next()
            .expect("u0")
            .text()
            .to_owned();
        let u1 = app
            .shell
            .doc
            .script()
            .events()
            .nth(1)
            .expect("u1")
            .text()
            .to_owned();
        assert!(u0.contains("100") && u1.contains("300"));
    }

    #[test]
    fn w14_try_run_visual_command_and_perspective_quad_sync() {
        let raw = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1280\nPlayResY: 720\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,5,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{\\pos(640,360)\\frx10\\fry-5}Persp\n";
        let mut app = EditorApp::new_without_demo_media(parse_ass(raw).value);
        app.shell.doc.set_selection(Some(0), &[0]);
        begin_drag_session(&mut app);
        assert!(app.visual_drag.active_drag);

        assert!(try_run_visual_command(&mut app, "tool/visual/perspective"));
        assert!(!app.visual_drag.active_drag);
        assert_eq!(app.shell.video.active_tool, ActiveVisualTool::Perspective);

        sync_video_overlay_from_doc(&mut app);
        assert!(app.shell.video.perspective_ref_half[0] > 0.0);
        assert!(app.shell.video.perspective_ref_half[1] > 0.0);
        assert!(is_valid_perspective_quad([
            Point2::new(
                app.shell.video.perspective_quad[0][0],
                app.shell.video.perspective_quad[0][1]
            ),
            Point2::new(
                app.shell.video.perspective_quad[1][0],
                app.shell.video.perspective_quad[1][1]
            ),
            Point2::new(
                app.shell.video.perspective_quad[2][0],
                app.shell.video.perspective_quad[2][1]
            ),
            Point2::new(
                app.shell.video.perspective_quad[3][0],
                app.shell.video.perspective_quad[3][1]
            ),
        ]));
    }

    #[test]
    fn h08_02_and_h04_04_drag_cancel_rollback_and_multiline_preview_rev() {
        let raw = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1280\nPlayResY: 720\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,5,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,{\\pos(100,200)}A\nDialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,{\\pos(300,400)}B\n";
        let mut app = EditorApp::new_without_demo_media(parse_ass(raw).value);

        // Single-line drag then cancel via rollback_active_drag -> restores original text and leaves doc clean.
        app.shell.doc.set_selection(Some(0), &[0]);
        app.sync_ui_from_doc();
        app.shell.video.drag_pos = [100.0, 200.0];
        app.shell
            .video
            .overlay
            .pending_events
            .push(VisualOverlayEvent::DragBegin {
                tool: ActiveVisualTool::Drag,
            });
        app.shell
            .video
            .overlay
            .pending_events
            .push(VisualOverlayEvent::DragPos {
                dx: 40.0,
                dy: 50.0,
                move_target: ui_video::OverlayMoveTarget::Both,
            });
        process_pending_visual_events(&mut app);
        assert!(app.visual_drag.is_active());
        assert_ne!(
            app.shell.doc.effective_event_text(0),
            Some(r"{\pos(100,200)}A")
        );

        app.shell.video.overlay.pending_drag_cancel = Some(ActiveVisualTool::Drag);
        process_pending_visual_events(&mut app);
        assert!(!app.visual_drag.is_active());
        assert!(app.shell.doc.amended_text_line().is_none());
        assert!(!app.shell.doc.is_dirty());
        assert_eq!(app.shell.doc.undo_len(), 0);
        assert_eq!(
            app.shell.doc.effective_event_text(0),
            Some(r"{\pos(100,200)}A")
        );

        // Multi-line drag updates preview_text_for & multi_preview_rev live, then clears on cancel.
        app.shell.doc.set_selection(Some(0), &[0, 1]);
        app.sync_ui_from_doc();
        let rev0 = app.visual_drag.multi_preview_rev();
        app.shell
            .video
            .overlay
            .pending_events
            .push(VisualOverlayEvent::DragBegin {
                tool: ActiveVisualTool::Drag,
            });
        app.shell
            .video
            .overlay
            .pending_events
            .push(VisualOverlayEvent::DragPos {
                dx: 25.0,
                dy: 10.0,
                move_target: ui_video::OverlayMoveTarget::Both,
            });
        process_pending_visual_events(&mut app);
        let rev1 = app.visual_drag.multi_preview_rev();
        assert!(rev1 > rev0);
        assert!(app.visual_drag.preview_text_for(0).is_some());
        assert!(app.visual_drag.preview_text_for(1).is_some());

        app.shell.video.overlay.pending_drag_cancel = Some(ActiveVisualTool::Drag);
        process_pending_visual_events(&mut app);
        assert!(app.visual_drag.multi_preview_rev() > rev1);
        assert!(app.visual_drag.preview_text_for(0).is_none());
        assert_eq!(app.shell.doc.undo_len(), 0);
    }

    #[test]
    fn opus28_opus34_upright_coords_and_second_sub_visual_drag() {
        let main_raw = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1280\nPlayResY: 720\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,{\\pos(100,200)}MainLine\n";
        let sec_raw = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1280\nPlayResY: 720\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,{\\pos(400,500)}SecondLine\n";
        let mut app = EditorApp::new_without_demo_media(parse_ass(main_raw).value);
        app.open_second_subtitle_script(
            parse_ass(sec_raw).value,
            None,
            second_sub::SecondSubFormat::Ass,
        );
        app.set_second_subtitle_mode(second_sub::SecondSubMode::Editable);
        app.set_second_subtitle_video_target(second_sub::VideoSubTarget::Second);
        app.set_second_subtitle_edit_target(second_sub::EditTarget::Second);

        // Opus #28: Deg90 vertical video -> fallback ScriptCoords uses upright (1080, 1920).
        let unres_raw = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,Bare\n";
        let mut rot_app = EditorApp::new_without_demo_media(parse_ass(unres_raw).value);
        let vid = crate::media::DummyVideoProvider::new(1920, 1080, 24_000, 10);
        rot_app.attach_video_provider(Box::new(vid), None);
        rot_app.set_manual_video_rotation(video_geometry::Rotation::Deg90);
        let rot_coords = current_script_coords_cached(&mut rot_app);
        assert!(
            (rot_coords.play_res_x - 1080.0).abs() < 1e-3
                && (rot_coords.play_res_y - 1920.0).abs() < 1e-3,
            "Opus #28: expected upright 1080x1920 coords, got {rot_coords:?}"
        );

        // Opus #34: With VideoTarget::Second + EditTarget::Second, drag modifies SecondSub and leaves Main unchanged.
        sync_video_overlay_from_doc(&mut app);
        assert!((app.shell.video.drag_pos[0] - 400.0).abs() < 1e-3);
        app.shell
            .video
            .overlay
            .pending_events
            .push(VisualOverlayEvent::DragBegin {
                tool: ActiveVisualTool::Drag,
            });
        app.shell
            .video
            .overlay
            .pending_events
            .push(VisualOverlayEvent::DragPos {
                dx: 25.0,
                dy: 10.0,
                move_target: ui_video::OverlayMoveTarget::Both,
            });
        app.shell
            .video
            .overlay
            .pending_events
            .push(VisualOverlayEvent::DragEnd {
                tool: ActiveVisualTool::Drag,
            });
        process_pending_visual_events(&mut app);

        assert_eq!(
            app.shell.doc.effective_event_text(0),
            Some(r"{\pos(100,200)}MainLine")
        );
        assert!(!app.shell.doc.is_dirty());
        let sec_after = app
            .second_sub
            .as_ref()
            .expect("sec")
            .doc
            .effective_event_text(0)
            .expect("sec row 0")
            .to_owned();
        assert!(
            sec_after.contains("425") && sec_after.contains("510"),
            "{sec_after}"
        );
        assert!(app.shell.file_menu.second_sub_dirty);

        app.execute_command("edit/undo").expect("undo second sub");
        assert_eq!(
            app.second_sub
                .as_ref()
                .expect("sec")
                .doc
                .effective_event_text(0),
            Some(r"{\pos(400,500)}SecondLine")
        );
    }

    #[test]
    fn w19_r22_target_mismatch_clears_overlay_handles_and_rolls_back_dangling_drag() {
        let main_raw = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1280\nPlayResY: 720\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,{\\move(100,200,300,400)\\clip(m 0 0 l 100 0 100 100)}MainLine\n";
        let sec_raw = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1280\nPlayResY: 720\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,{\\pos(400,500)}SecondLine\n";
        let mut app = EditorApp::new_without_demo_media(parse_ass(main_raw).value);
        app.open_second_subtitle_script(
            parse_ass(sec_raw).value,
            None,
            second_sub::SecondSubFormat::Ass,
        );
        app.set_second_subtitle_mode(second_sub::SecondSubMode::Editable);
        app.set_second_subtitle_video_target(second_sub::VideoSubTarget::Main);
        app.set_second_subtitle_edit_target(second_sub::EditTarget::Main);

        app.shell.video.set_active_tool(ActiveVisualTool::Drag);
        sync_video_overlay_from_doc(&mut app);
        assert!(app.shell.video.overlay.has_move);
        assert_ne!(app.shell.video.vclip_path.vertices.as_slice(), &[]);

        // Start a live drag on Main, then create a video/edit target mismatch.
        app.shell
            .video
            .overlay
            .pending_events
            .push(VisualOverlayEvent::DragBegin {
                tool: ActiveVisualTool::Drag,
            });
        app.shell
            .video
            .overlay
            .pending_events
            .push(VisualOverlayEvent::DragPos {
                dx: 50.0,
                dy: 20.0,
                move_target: ui_video::OverlayMoveTarget::Both,
            });
        process_pending_visual_events(&mut app);
        assert!(app.visual_drag.is_active());

        // Switch video to Second while Edit stays on Main -> target mismatch!
        app.set_second_subtitle_video_target(second_sub::VideoSubTarget::Second);
        app.shell
            .video
            .overlay
            .pending_events
            .push(VisualOverlayEvent::SetPos { x: 999.0, y: 888.0 });
        sync_video_overlay_from_doc(&mut app);

        assert_eq!(
            app.shell.video.active_tool,
            ActiveVisualTool::Cross,
            "R-22: target mismatch must reset visual tool to Cross so stale handles disappear"
        );
        assert!(
            !app.shell.video.overlay.has_move,
            "R-22: stale move trajectory handles must be cleared on mismatch"
        );
        assert!(
            app.shell.video.vclip_path.vertices.is_empty(),
            "R-22: stale vector clip handles must be cleared on mismatch"
        );
        assert!(
            app.shell.video.overlay.pending_events.is_empty(),
            "R-22: stale pending visual events must be drained cleanly on mismatch"
        );
        assert!(
            !app.visual_drag.is_active(),
            "R-22: dangling drag session must be rolled back on mismatch"
        );
        assert_eq!(
            app.shell.doc.effective_event_text(0),
            Some(r"{\move(100,200,300,400)\clip(m 0 0 l 100 0 100 100)}MainLine"),
            "R-22: Main document must be cleanly rolled back without corruption"
        );

        // Selecting a visual tool via command during mismatch must keep Cross cleanly.
        assert!(try_run_visual_command(&mut app, "tool/visual/rotatez"));
        assert_eq!(app.shell.video.active_tool, ActiveVisualTool::Cross);
    }

    #[test]
    fn w19_r22_second_sub_drag_cancel_updates_second_row_and_reverts_ui_state() {
        let main_raw = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1280\nPlayResY: 720\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,MainLine\n";
        let sec_raw = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1280\nPlayResY: 720\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,{\\pos(400,500)}SecondLine\n";
        let mut app = EditorApp::new_without_demo_media(parse_ass(main_raw).value);
        app.open_second_subtitle_script(
            parse_ass(sec_raw).value,
            None,
            second_sub::SecondSubFormat::Ass,
        );
        app.set_second_subtitle_mode(second_sub::SecondSubMode::Editable);
        app.set_second_subtitle_video_target(second_sub::VideoSubTarget::Second);
        app.set_second_subtitle_edit_target(second_sub::EditTarget::Second);
        sync_video_overlay_from_doc(&mut app);

        // Start a live visual drag on SecondSub.
        app.shell
            .video
            .overlay
            .pending_events
            .push(VisualOverlayEvent::DragBegin {
                tool: ActiveVisualTool::Drag,
            });
        app.shell
            .video
            .overlay
            .pending_events
            .push(VisualOverlayEvent::DragPos {
                dx: 35.0,
                dy: 15.0,
                move_target: ui_video::OverlayMoveTarget::Both,
            });
        process_pending_visual_events(&mut app);
        assert!(app.visual_drag.is_active());
        assert!(app.visual_drag.is_dragging_second());
        assert!(app.shell.editbox.text_buf.contains("435"));
        let rev_before_cancel = app.second_sub.as_ref().expect("sec").index.revision();

        // Simulate Escape cancel -> rollback_drag_session on SecondSub.
        app.shell.video.overlay.pending_drag_cancel = Some(ActiveVisualTool::Drag);
        process_pending_visual_events(&mut app);

        assert!(!app.visual_drag.is_active());
        let sec = app.second_sub.as_ref().expect("sec");
        assert_eq!(
            sec.doc.effective_event_text(0),
            Some(r"{\pos(400,500)}SecondLine")
        );
        assert!(!sec.doc.is_dirty());
        assert_eq!(sec.doc.undo_len(), 0);
        assert!(
            sec.index.revision() > rev_before_cancel,
            "R-22: rollback_drag_session must refresh SecondSub row/index revision so SecondSub grid clears stale text"
        );
        assert_eq!(
            app.shell.editbox.text_buf, r"{\pos(400,500)}SecondLine",
            "R-22: rollback_drag_session must restore editbox text immediately"
        );
        assert!(
            !app.shell.file_menu.second_sub_dirty,
            "R-22: rollback to clean baseline must clear second_sub_dirty flag"
        );
    }
}
