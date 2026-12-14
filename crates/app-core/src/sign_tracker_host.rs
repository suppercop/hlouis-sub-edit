//! Background runner, manual keyframe inspection/correction, rectified thumbnail preview,
//! After Effects / Mocha data applier, and region blur sampler wiring `visual_tools` into `EditorApp`.

use crate::{AppError, EditorApp};
use ass_core::{RawOverrideItem, ScriptFile, scan_override_block};
use document::CommitType;
use keyframes::TimeType;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use ui_dialogs::{TrackedPoseRow, TrackerConfidenceTier, TrackerMotionMode, TrackerProfileKind};
use ui_video::visual_tools::{
    FrameConfidence, MotionApplyOptions, SignExportConfig, SignMaskConfig, SignTrackConfig,
    SignTrackerSession, TrackModel, TrackProfile, TrackedFramePose, Vec2 as VtVec2,
    apply_motion_data_to_script, apply_sign_track_to_script, estimate_region_blur_sigma,
    export_after_effects_keyframe_data, parse_motion_data, rectify_quad_rgba,
};

pub(crate) struct SignTrackerJob {
    pub(crate) progress_done: Arc<AtomicU32>,
    pub(crate) total: u32,
    pub(crate) cancel: Arc<AtomicBool>,
    pub(crate) rx: mpsc::Receiver<Result<SignTrackJobOutcome, String>>,
    pub(crate) join_handle: Option<JoinHandle<()>>,
}

pub(crate) struct SignTrackJobOutcome {
    pub(crate) poses: Vec<TrackedFramePose>,
    pub(crate) forward_session: SignTrackerSession,
    pub(crate) anchor_frame: u32,
    pub(crate) anchor_rgba: (Vec<u8>, u32, u32),
    pub(crate) frame_times_ms: Vec<(u32, i64, i64)>,
    pub(crate) verify_thumb: (u32, u32, Vec<u8>),
}

/// Host-side session state for `Automation -> Motion Data Tracker`.
#[derive(Default)]
pub(crate) struct SignTrackerHostState {
    pub(crate) active_job: Option<SignTrackerJob>,
    pub(crate) retired_handles: Vec<JoinHandle<()>>,
    pub(crate) forward_session: Option<SignTrackerSession>,
    pub(crate) anchor_frame: u32,
    pub(crate) anchor_rgba: Option<(Vec<u8>, u32, u32)>,
    pub(crate) frame_times_ms: Vec<(u32, i64, i64)>,
}

impl Drop for SignTrackerHostState {
    fn drop(&mut self) {
        if let Some(mut job) = self.active_job.take() {
            job.cancel.store(true, Ordering::Relaxed);
            if let Some(h) = job.join_handle.take() {
                let _ = h.join();
            }
        }
        for h in self.retired_handles.drain(..) {
            let _ = h.join();
        }
    }
}

fn retire_tracker_job(state: &mut SignTrackerHostState, mut prev: SignTrackerJob) {
    prev.cancel.store(true, Ordering::Relaxed);
    state.retired_handles.retain(|h| !h.is_finished());
    if let Some(h) = prev.join_handle.take() {
        state.retired_handles.push(h);
    }
}

#[inline]
const fn to_vt_model(m: TrackerMotionMode) -> TrackModel {
    match m {
        TrackerMotionMode::Translation => TrackModel::Translation,
        TrackerMotionMode::SimilarityScaleRotate => TrackModel::SimilarityScaleRotate,
        TrackerMotionMode::PerspectiveQuad => TrackModel::PerspectiveQuad,
    }
}

#[inline]
const fn to_vt_profile(p: TrackerProfileKind) -> TrackProfile {
    match p {
        TrackerProfileKind::StaticSign => TrackProfile::StaticSign,
        TrackerProfileKind::SmoothPan => TrackProfile::SmoothPan,
        TrackerProfileKind::FastMotion => TrackProfile::FastMotion,
        TrackerProfileKind::FadeTolerant => TrackProfile::FadeTolerant,
    }
}

#[inline]
fn to_vt_quad(q: [[f64; 2]; 4]) -> [VtVec2; 4] {
    [
        VtVec2::new(q[0][0], q[0][1]),
        VtVec2::new(q[1][0], q[1][1]),
        VtVec2::new(q[2][0], q[2][1]),
        VtVec2::new(q[3][0], q[3][1]),
    ]
}

#[inline]
fn from_vt_quad(q: [VtVec2; 4]) -> [[f64; 2]; 4] {
    [
        [q[0].x, q[0].y],
        [q[1].x, q[1].y],
        [q[2].x, q[2].y],
        [q[3].x, q[3].y],
    ]
}

#[inline]
fn pose_to_ui_row(p: TrackedFramePose) -> TrackedPoseRow {
    let confidence = match p.confidence {
        FrameConfidence::Tracked(sc) => TrackerConfidenceTier::Tracked(sc),
        FrameConfidence::Estimated(sc) => TrackerConfidenceTier::Estimated(sc),
        FrameConfidence::Occluded => TrackerConfidenceTier::Occluded,
    };
    TrackedPoseRow {
        frame: p.frame,
        time_ms: p.time_ms,
        quad: from_vt_quad(p.quad),
        center: [p.center.x, p.center.y],
        scale_x: p.scale_x,
        scale_y: p.scale_y,
        rotation_deg: p.rotation_deg,
        confidence,
    }
}

#[inline]
fn ui_row_to_pose(r: TrackedPoseRow) -> TrackedFramePose {
    let confidence = match r.confidence {
        TrackerConfidenceTier::Tracked(sc) => FrameConfidence::Tracked(sc),
        TrackerConfidenceTier::Estimated(sc) => FrameConfidence::Estimated(sc),
        TrackerConfidenceTier::Occluded => FrameConfidence::Occluded,
    };
    TrackedFramePose {
        frame: r.frame,
        time_ms: r.time_ms,
        quad: to_vt_quad(r.quad),
        center: VtVec2::new(r.center[0], r.center[1]),
        scale_x: r.scale_x,
        scale_y: r.scale_y,
        rotation_deg: r.rotation_deg,
        confidence,
    }
}

pub(crate) fn rotate_rgba_cw_u8(
    w: u32,
    h: u32,
    rgba: Vec<u8>,
    rot_deg: i32,
) -> (u32, u32, Vec<u8>) {
    let deg = rot_deg.rem_euclid(360);
    if deg == 0 || w == 0 || h == 0 {
        return (w, h, rgba);
    }
    let wu = w as usize;
    let hu = h as usize;
    if rgba.len() != wu.saturating_mul(hu).saturating_mul(4) {
        return (w, h, rgba);
    }
    let (out_w, out_h) = match deg {
        90 | 270 => (h, w),
        180 => (w, h),
        _ => return (w, h, rgba),
    };
    let ow = out_w as usize;
    let mut out = vec![0u8; rgba.len()];
    for y in 0..hu {
        for x in 0..wu {
            let (nx, ny) = match deg {
                90 => (hu - 1 - y, x),
                180 => (wu - 1 - x, hu - 1 - y),
                270 => (y, wu - 1 - x),
                _ => (x, y),
            };
            let src_i = (y * wu + x) * 4;
            let dst_i = (ny * ow + nx) * 4;
            out[dst_i..dst_i + 4].copy_from_slice(&rgba[src_i..src_i + 4]);
        }
    }
    (out_w, out_h, out)
}

/// Captures raw unsubtitled RGBA8 pixels `(rgba, upright_width, upright_height)` for `frame`,
/// supporting dummy buffers, software frames, and GPU-accelerated `BestSource`/`FFMS2` streams.
pub(crate) fn capture_raw_frame_rgba(
    app: &mut EditorApp,
    frame: u32,
) -> Option<(Vec<u8>, u32, u32)> {
    let w = app.video.width();
    let h = app.video.height();
    if w == 0 || h == 0 || app.shell.playback.is_none() {
        return None;
    }
    if let Some((sw, sh, rgba)) = app.video.capture_snapshot_rgba(frame, true) {
        return Some((rgba, sw, sh));
    }
    let rot_deg = app.effective_display_rotation_deg();
    if let Some(raw) = app.video.raw_frame_rgba(frame) {
        let (rw, rh, buf) = rotate_rgba_cw_u8(w, h, raw.to_vec(), rot_deg);
        return Some((buf, rw, rh));
    }
    if let Some(mut src) = app.video.raw_frame_source() {
        let mut buf = Vec::new();
        if src.read_raw_rgba_frame(frame, &mut buf) && !buf.is_empty() {
            let sw = src.width().max(1);
            let sh = src.height().max(1);
            let (rw, rh, rot_buf) = rotate_rgba_cw_u8(sw, sh, buf, rot_deg);
            return Some((rot_buf, rw, rh));
        }
    }
    app.video.frame_rgba(frame).map(|s| {
        let (rw, rh, rot_buf) = rotate_rgba_cw_u8(w, h, s.to_vec(), rot_deg);
        (rot_buf, rw, rh)
    })
}

fn script_play_res(script: &ScriptFile, fallback_w: f64, fallback_h: f64) -> (f64, f64) {
    let info = script.script_info();
    let parse_dim = |k: &str, fb: f64| -> f64 {
        info.and_then(|s| s.get(k))
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(fb)
    };
    (
        parse_dim("PlayResX", fallback_w.max(384.0)),
        parse_dim("PlayResY", fallback_h.max(288.0)),
    )
}

fn parse_clip_bounds_in_script(text: &str) -> Option<[f64; 4]> {
    let mut found: Option<[f64; 4]> = None;
    let mut i = 0usize;
    while let Some(rel_open) = text[i..].find('{') {
        let open = i + rel_open;
        let (after, _) = scan_override_block(text, open + 1, |item| {
            if let RawOverrideItem::Tag { name, raw_args } = item
                && (name == "clip" || name == "iclip")
            {
                let inner = raw_args
                    .trim()
                    .trim_start_matches('(')
                    .trim_end_matches(')');
                let nums: Vec<f64> = inner
                    .split(',')
                    .filter_map(|p| p.trim().parse::<f64>().ok())
                    .collect();
                if nums.len() >= 4 {
                    let x0 = nums[0].min(nums[2]);
                    let y0 = nums[1].min(nums[3]);
                    let x1 = nums[0].max(nums[2]);
                    let y1 = nums[1].max(nums[3]);
                    if x1 > x0 + 2.0 && y1 > y0 + 2.0 {
                        found = Some([x0, y0, x1, y1]);
                    }
                }
            }
        });
        i = after;
    }
    found
}

fn parse_pos_in_script(text: &str) -> Option<[f64; 2]> {
    let mut found = None;
    let mut i = 0usize;
    while let Some(rel_open) = text[i..].find('{') {
        let open = i + rel_open;
        let (after, _) = scan_override_block(text, open + 1, |item| {
            if let RawOverrideItem::Tag { name, raw_args } = item
                && name == "pos"
            {
                let inner = raw_args
                    .trim()
                    .trim_start_matches('(')
                    .trim_end_matches(')');
                let mut parts = inner.split(',');
                if let (Some(x), Some(y)) = (
                    parts.next().and_then(|s| s.trim().parse::<f64>().ok()),
                    parts.next().and_then(|s| s.trim().parse::<f64>().ok()),
                ) {
                    found = Some([x, y]);
                }
            }
        });
        i = after;
    }
    found
}

/// Half-extent of the default tracker box: `value` kept at least `min`, but never more than
/// `max_in_frame` (a fraction of the frame), which wins for frames smaller than the minimum box.
/// Unlike `f64::clamp` it never panics when `min > max_in_frame`, e.g. for the 2x2 no-video
/// placeholder or a tiny dummy video (`vw * 0.45 < 16`).
fn box_half_extent(value: f64, min: f64, max_in_frame: f64) -> f64 {
    value.max(min).min(max_in_frame)
}

/// Centre of the default tracker box on one axis: `value` kept `margin` away from the frame
/// edges. Frames narrower than two margins (or a non-finite `\pos`, e.g. `NaN`) use the frame
/// centre, so the box never lands outside the frame (the old clamp pinned it at `margin`).
fn box_center(value: f64, margin: f64, extent: f64) -> f64 {
    if value.is_finite() && extent > 2.0 * margin {
        value.clamp(margin, extent - margin)
    } else {
        extent * 0.5
    }
}

fn compute_selection_quad_in_video(app: &EditorApp) -> [[f64; 2]; 4] {
    let (uw, uh) = app.upright_video_dimensions();
    let vw = f64::from(uw.max(1));
    let vh = f64::from(uh.max(1));
    let script = app.shell.doc.script();
    let (rx, ry) = script_play_res(script, vw, vh);
    let sx = vw / rx;
    let sy = vh / ry;

    let active_ev = app
        .shell
        .doc
        .active_line()
        .and_then(|idx| script.events_section()?.get_event(idx));
    if let Some(ev) = active_ev {
        if let Some([x0, y0, x1, y1]) = parse_clip_bounds_in_script(ev.text()) {
            return [
                [x0 * sx, y0 * sy],
                [x1 * sx, y0 * sy],
                [x1 * sx, y1 * sy],
                [x0 * sx, y1 * sy],
            ];
        }
        if let Some([px, py]) = parse_pos_in_script(ev.text()) {
            let cx = box_center(px * sx, 24.0, vw);
            let cy = box_center(py * sy, 16.0, vh);
            let hw = box_half_extent(vw * 0.14, 16.0, vw * 0.45);
            let hh = box_half_extent(vh * 0.10, 12.0, vh * 0.45);
            return [
                [(cx - hw).max(0.0), (cy - hh).max(0.0)],
                [(cx + hw).min(vw), (cy - hh).max(0.0)],
                [(cx + hw).min(vw), (cy + hh).min(vh)],
                [(cx - hw).max(0.0), (cy + hh).min(vh)],
            ];
        }
    }
    [
        [vw * 0.25, vh * 0.25],
        [vw * 0.75, vh * 0.25],
        [vw * 0.75, vh * 0.75],
        [vw * 0.25, vh * 0.75],
    ]
}

fn quad_bbox_valid(q: [[f64; 2]; 4], vw: f64, vh: f64) -> bool {
    let mut min_x = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for [x, y] in q {
        if !x.is_finite() || !y.is_finite() {
            return false;
        }
        min_x = min_x.min(x);
        max_x = max_x.max(x);
        min_y = min_y.min(y);
        max_y = max_y.max(y);
    }
    max_x - min_x >= 4.0 && max_y - min_y >= 4.0 && max_x <= vw + 1.0 && max_y <= vh + 1.0
}

pub(crate) fn sync_motion_tracker_on_open(app: &mut EditorApp) {
    let has_vid = app.shell.playback.is_some() && app.video.width() > 0 && app.video.height() > 0;
    app.shell.dialogs.video_loaded = has_vid;
    let total = app.video.frame_count();
    let max_f = total.saturating_sub(1);
    let cur = app
        .shell
        .playback
        .as_ref()
        .map_or(0, playback::PlaybackController::current_frame)
        .min(max_f);
    let tc = app.active_video_timecodes();
    let active_span = app
        .shell
        .doc
        .active_line()
        .and_then(|idx| app.shell.doc.script().events_section()?.get_event(idx))
        .map(|ev| {
            let f0 = tc
                .time_ms_to_frame(i64::from(ev.start().as_cs()) * 10, TimeType::Start)
                .min(max_f);
            let f1 = tc
                .time_ms_to_frame(i64::from(ev.end().as_cs()) * 10, TimeType::End)
                .min(max_f)
                .max(f0);
            (f0, f1)
        });
    let default_quad = compute_selection_quad_in_video(app);
    let (uw, uh) = app.upright_video_dimensions();
    let vw = f64::from(uw.max(1));
    let vh = f64::from(uh.max(1));
    let mt = &mut app.shell.dialogs.motion_tracker;
    mt.total_frames = total;
    mt.current_frame = cur;
    if let Some((f0, f1)) = active_span {
        mt.start_frame = f0;
        mt.end_frame = f1;
        mt.ref_frame = cur.clamp(f0, f1);
    } else if has_vid {
        mt.start_frame = 0;
        mt.end_frame = max_f;
        mt.ref_frame = cur;
    }
    if mt.tracked_poses.is_empty() && !quad_bbox_valid(mt.region_quad, vw, vh) {
        mt.region_quad = default_quad;
    }
}

/// Clears transient tracking results and cancels any active background tracker job when video changes.
pub(crate) fn reset_for_video_change(app: &mut EditorApp) {
    if let Some(prev) = app.sign_tracker.active_job.take() {
        retire_tracker_job(&mut app.sign_tracker, prev);
    }
    app.sign_tracker.forward_session = None;
    app.sign_tracker.anchor_frame = 0;
    app.sign_tracker.anchor_rgba = None;
    app.sign_tracker.frame_times_ms.clear();
    let mt = &mut app.shell.dialogs.motion_tracker;
    mt.tracking_active = false;
    mt.progress_done = 0;
    mt.progress_total = 0;
    mt.tracked_poses.clear();
    mt.inspected_idx = 0;
    mt.verify_thumb_rgba = None;
    mt.status_msg = None;
    mt.region_quad = [[0.0; 2]; 4];
    app.shell.dialogs.blur_sampled_sigma = None;
}

pub(crate) fn set_region_from_selection(app: &mut EditorApp) {
    let q = compute_selection_quad_in_video(app);
    app.shell.dialogs.motion_tracker.region_quad = q;
    let msg = "Updated tracker quad from selected subtitle bounds / \\clip.";
    app.shell.dialogs.motion_tracker.status_msg = Some(msg.to_owned());
    app.notify_status(msg);
}

pub(crate) fn estimate_blur_for_app(app: &mut EditorApp) -> Result<(), AppError> {
    let frame = app
        .shell
        .playback
        .as_ref()
        .ok_or_else(|| app.no_video_error())?
        .current_frame();
    let (rgba, w, h) = capture_raw_frame_rgba(app, frame)
        .ok_or_else(|| AppError::Media("current video frame is not available".to_owned()))?;
    let vw = f64::from(w.max(1));
    let vh = f64::from(h.max(1));
    let raw_quad = if quad_bbox_valid(app.shell.dialogs.motion_tracker.region_quad, vw, vh) {
        app.shell.dialogs.motion_tracker.region_quad
    } else {
        compute_selection_quad_in_video(app)
    };
    let sigma = estimate_region_blur_sigma(&rgba, w, h, to_vt_quad(raw_quad));
    app.shell.dialogs.blur_sampled_sigma = Some(sigma);
    app.shell.dialogs.blur_glow.core_blur = sigma;
    app.shell.dialogs.blur_glow.border_blur = (sigma * 1.25).clamp(0.4, 8.0);
    let s_str = format!("{sigma:.2}");
    let mut msg = String::new();
    if !app
        .shell
        .catalog
        .format_into("dlg-auto-blur-sampled-hint", &[("sigma", &s_str)], &mut msg)
    {
        msg = format!("Estimated video blur sigma: {s_str}");
    }
    app.notify_status(msg);
    Ok(())
}

pub(crate) fn start_sign_tracker_job(app: &mut EditorApp) -> Result<(), AppError> {
    if let Some(prev) = app.sign_tracker.active_job.take() {
        retire_tracker_job(&mut app.sign_tracker, prev);
    }
    if app.shell.playback.is_none() || app.video.width() == 0 || app.video.height() == 0 {
        return Err(AppError::Media("Load a video before tracking.".to_owned()));
    }
    let frame_count = app.video.frame_count();
    let max_f = frame_count.saturating_sub(1);
    let (start, end, anchor, anchor_quad, model, profile) = {
        let mt = &app.shell.dialogs.motion_tracker;
        let start = mt.start_frame.min(max_f);
        let end = mt.end_frame.min(max_f).max(start);
        let anchor = mt.ref_frame.clamp(start, end);
        (
            start,
            end,
            anchor,
            to_vt_quad(mt.region_quad),
            mt.model_kind(),
            mt.profile,
        )
    };
    let total = (end - start).saturating_add(1);
    let cfg = SignTrackConfig {
        model: to_vt_model(model),
        profile: to_vt_profile(profile),
        ..SignTrackConfig::default()
    };

    let cancel = Arc::new(AtomicBool::new(false));
    let mut raw_source = app
        .video
        .raw_frame_source_with_cancel(Arc::clone(&cancel))
        .ok_or_else(|| AppError::Media("raw video frames unavailable for tracking".to_owned()))?;
    let w = raw_source.width();
    let h = raw_source.height();
    let rot_deg = app.effective_display_rotation_deg();

    let tc = app.active_video_timecodes();
    let mut frame_times_ms = Vec::with_capacity(total as usize);
    for f in start..=end {
        let st_ms = tc.frame_to_time_ms(f, TimeType::Start);
        let nx_ms = tc.frame_to_time_ms(f, TimeType::End).max(st_ms + 1);
        frame_times_ms.push((f, st_ms, nx_ms));
    }

    let progress_done = Arc::new(AtomicU32::new(0));
    let p_clone = Arc::clone(&progress_done);
    let c_clone = Arc::clone(&cancel);
    let (tx, rx) = mpsc::channel();

    let join = std::thread::Builder::new()
        .name("hlouis-sign-tracker".to_owned())
        .spawn(move || {
            let outcome = run_tracker_worker(
                raw_source.as_mut(),
                w,
                h,
                rot_deg,
                start,
                end,
                anchor,
                anchor_quad,
                cfg,
                &frame_times_ms,
                &p_clone,
                &c_clone,
            );
            let _ = tx.send(outcome);
        })
        .map_err(|e| AppError::Media(e.to_string()))?;

    let mt = &mut app.shell.dialogs.motion_tracker;
    mt.start_frame = start;
    mt.end_frame = end;
    mt.ref_frame = anchor;
    mt.tracking_active = true;
    mt.progress_done = 0;
    mt.progress_total = total;
    mt.tracked_poses.clear();
    mt.status_msg = Some(format!("Tracking frames {start}..{end}..."));
    app.sign_tracker.active_job = Some(SignTrackerJob {
        progress_done,
        total,
        cancel,
        rx,
        join_handle: Some(join),
    });
    Ok(())
}

trait TrackerUiExt {
    fn model_kind(&self) -> TrackerMotionMode;
}

impl TrackerUiExt for ui_dialogs::MotionTrackerUiState {
    fn model_kind(&self) -> TrackerMotionMode {
        self.motion_mode
    }
}

#[allow(clippy::too_many_arguments)]
fn run_tracker_worker(
    src: &mut dyn crate::media::RawFrameSource,
    coded_w: u32,
    coded_h: u32,
    rot_deg: i32,
    start: u32,
    end: u32,
    anchor: u32,
    anchor_quad: [VtVec2; 4],
    cfg: SignTrackConfig,
    frame_times_ms: &[(u32, i64, i64)],
    progress: &AtomicU32,
    cancel: &AtomicBool,
) -> Result<SignTrackJobOutcome, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Tracking cancelled.".to_owned());
    }
    let mut anchor_raw = Vec::new();
    if !src.read_raw_rgba_frame(anchor, &mut anchor_raw) {
        return Err(format!("Failed to decode anchor frame {anchor}"));
    }
    let (w, h, anchor_rgba) = rotate_rgba_cw_u8(coded_w, coded_h, anchor_raw, rot_deg);
    if cancel.load(Ordering::Relaxed) {
        return Err("Tracking cancelled.".to_owned());
    }
    let verify_pixels = rectify_quad_rgba(&anchor_rgba, w, h, anchor_quad, 160, 64);
    let mut forward_session =
        SignTrackerSession::new(anchor, anchor_quad, &anchor_rgba, w, h, cfg)?;
    let time_of = |f: u32| -> i64 { frame_times_ms.get((f - start) as usize).map_or(0, |t| t.1) };

    let mut poses = Vec::with_capacity((end - start + 1) as usize);
    let mut scratch = Vec::with_capacity(anchor_rgba.len());
    let needs_rot = rot_deg.rem_euclid(360) != 0;

    if start < anchor {
        let mut back_sess = forward_session.clone();
        let mut back_poses = Vec::with_capacity((anchor - start) as usize);
        for f in (start..anchor).rev() {
            if cancel.load(Ordering::Relaxed) {
                return Err("Tracking cancelled.".to_owned());
            }
            if src.read_raw_rgba_frame(f, &mut scratch) {
                if needs_rot {
                    let (_, _, rbuf) =
                        rotate_rgba_cw_u8(coded_w, coded_h, std::mem::take(&mut scratch), rot_deg);
                    back_poses.push(back_sess.track_step(f, time_of(f), &rbuf, w, h));
                    scratch = rbuf;
                } else {
                    back_poses.push(back_sess.track_step(f, time_of(f), &scratch, w, h));
                }
            }
            progress.fetch_add(1, Ordering::Relaxed);
        }
        back_poses.reverse();
        poses.extend(back_poses);
    }

    let anchor_pose = forward_session.track_step(anchor, time_of(anchor), &anchor_rgba, w, h);
    poses.push(anchor_pose);
    progress.fetch_add(1, Ordering::Relaxed);

    for f in (anchor + 1)..=end {
        if cancel.load(Ordering::Relaxed) {
            return Err("Tracking cancelled.".to_owned());
        }
        if src.read_raw_rgba_frame(f, &mut scratch) {
            if needs_rot {
                let (_, _, rbuf) =
                    rotate_rgba_cw_u8(coded_w, coded_h, std::mem::take(&mut scratch), rot_deg);
                poses.push(forward_session.track_step(f, time_of(f), &rbuf, w, h));
                scratch = rbuf;
            } else {
                poses.push(forward_session.track_step(f, time_of(f), &scratch, w, h));
            }
        }
        progress.fetch_add(1, Ordering::Relaxed);
    }

    Ok(SignTrackJobOutcome {
        poses,
        forward_session,
        anchor_frame: anchor,
        anchor_rgba: (anchor_rgba, w, h),
        frame_times_ms: frame_times_ms.to_vec(),
        verify_thumb: (160, 64, verify_pixels),
    })
}

pub(crate) fn poll_sign_tracker_job(app: &mut EditorApp, ctx: Option<&egui::Context>) {
    let Some(ref job) = app.sign_tracker.active_job else {
        return;
    };
    app.shell.dialogs.motion_tracker.progress_done = job.progress_done.load(Ordering::Relaxed);
    app.shell.dialogs.motion_tracker.progress_total = job.total;
    match job.rx.try_recv() {
        Ok(res) => {
            let cancelled = job.cancel.load(Ordering::Relaxed);
            if let Some(prev) = app.sign_tracker.active_job.take() {
                retire_tracker_job(&mut app.sign_tracker, prev);
            }
            if cancelled {
                app.shell.dialogs.motion_tracker.tracking_active = false;
                let msg = app
                    .shell
                    .catalog
                    .get("status-sign-tracker-cancelled")
                    .unwrap_or("Sign tracker cancelled.")
                    .to_owned();
                app.shell.dialogs.motion_tracker.status_msg = Some(msg);
            } else {
                apply_tracker_job_outcome(app, res);
            }
        }
        Err(mpsc::TryRecvError::Empty) => {
            if let Some(c) = ctx {
                c.request_repaint();
            }
        }
        Err(mpsc::TryRecvError::Disconnected) => {
            if let Some(prev) = app.sign_tracker.active_job.take() {
                retire_tracker_job(&mut app.sign_tracker, prev);
            }
            app.shell.dialogs.motion_tracker.tracking_active = false;
            app.shell.dialogs.motion_tracker.status_msg =
                Some("Sign tracker worker exited unexpectedly.".to_owned());
        }
    }
}

/// Blocks briefly until any running background sign-tracker job completes (for deterministic tests).
pub fn wait_for_sign_tracker_job(app: &mut EditorApp) {
    let Some(mut job) = app.sign_tracker.active_job.take() else {
        return;
    };
    if let Some(j) = job.join_handle.take() {
        let _ = j.join();
    }
    if let Ok(res) = job.rx.try_recv() {
        apply_tracker_job_outcome(app, res);
    } else {
        app.shell.dialogs.motion_tracker.tracking_active = false;
    }
}

fn apply_tracker_job_outcome(app: &mut EditorApp, res: Result<SignTrackJobOutcome, String>) {
    let mt = &mut app.shell.dialogs.motion_tracker;
    mt.tracking_active = false;
    match res {
        Ok(out) => {
            let tracked = out
                .poses
                .iter()
                .filter(|p| matches!(p.confidence, FrameConfidence::Tracked(_)))
                .count();
            let estimated = out
                .poses
                .iter()
                .filter(|p| matches!(p.confidence, FrameConfidence::Estimated(_)))
                .count();
            let occluded = out
                .poses
                .iter()
                .filter(|p| p.confidence.is_occluded())
                .count();
            let anchor_idx = out
                .poses
                .iter()
                .position(|p| p.frame == out.anchor_frame)
                .unwrap_or(0);
            mt.tracked_poses = out.poses.into_iter().map(pose_to_ui_row).collect();
            mt.inspected_idx = anchor_idx;
            if let Some(row) = mt.tracked_poses.get(anchor_idx) {
                mt.region_quad = row.quad;
            }
            mt.verify_thumb_rgba = Some(out.verify_thumb);
            mt.verify_thumb_rev = mt.verify_thumb_rev.wrapping_add(1);
            app.sign_tracker.forward_session = Some(out.forward_session);
            app.sign_tracker.anchor_frame = out.anchor_frame;
            app.sign_tracker.anchor_rgba = Some(out.anchor_rgba);
            app.sign_tracker.frame_times_ms = out.frame_times_ms;
            let msg = format!(
                "Tracked {} frame(s): {tracked} tracked, {estimated} estimated, {occluded} occluded.",
                mt.tracked_poses.len()
            );
            mt.status_msg = Some(msg.clone());
            app.notify_status(msg);
        }
        Err(err) => {
            mt.status_msg = Some(err.clone());
            app.notify_status(err);
        }
    }
}

pub(crate) fn cancel_sign_tracker_job(app: &mut EditorApp) {
    if let Some(prev) = app.sign_tracker.active_job.take() {
        retire_tracker_job(&mut app.sign_tracker, prev);
    }
    app.shell.dialogs.motion_tracker.tracking_active = false;
    let msg = app
        .shell
        .catalog
        .get("status-sign-tracker-cancelled")
        .unwrap_or("Sign tracker cancelled.")
        .to_owned();
    app.shell.dialogs.motion_tracker.status_msg = Some(msg);
}

pub(crate) fn inspect_tracked_frame(app: &mut EditorApp, idx: usize) {
    let (frame, quad) = {
        let mt = &mut app.shell.dialogs.motion_tracker;
        if idx >= mt.tracked_poses.len() {
            return;
        }
        mt.inspected_idx = idx;
        let row = mt.tracked_poses[idx];
        mt.region_quad = row.quad;
        mt.current_frame = row.frame;
        (row.frame, row.quad)
    };
    if let Some((f, ms)) = app.shell.playback.as_mut().map(|pb| {
        pb.seek_frame(frame);
        let f = pb
            .current_frame()
            .min(app.video.frame_count().saturating_sub(1));
        (f, pb.current_time_ms())
    }) {
        app.shell.set_video_marker_for_current_frame(ms);
        app.video.seek_and_present_frame(f);
        app.transport.requested_frame = Some(f);
    }
    if let Some((rgba, w, h)) = capture_raw_frame_rgba(app, frame) {
        let thumb = rectify_quad_rgba(&rgba, w, h, to_vt_quad(quad), 160, 64);
        let mt = &mut app.shell.dialogs.motion_tracker;
        mt.verify_thumb_rgba = Some((160, 64, thumb));
        mt.verify_thumb_rev = mt.verify_thumb_rev.wrapping_add(1);
    }
}

pub(crate) fn correct_inspected_frame_quad(app: &mut EditorApp) -> Result<(), AppError> {
    let (idx, frame, new_quad, downstream) = {
        let mt = &app.shell.dialogs.motion_tracker;
        let Some(row) = mt.tracked_poses.get(mt.inspected_idx) else {
            return Ok(());
        };
        let downstream: Vec<(usize, u32, i64)> = mt
            .tracked_poses
            .iter()
            .enumerate()
            .skip(mt.inspected_idx + 1)
            .map(|(r_idx, r)| (r_idx, r.frame, r.time_ms))
            .collect();
        (mt.inspected_idx, row.frame, mt.region_quad, downstream)
    };
    let (rgba, w, h) = capture_raw_frame_rgba(app, frame)
        .ok_or_else(|| AppError::Media(format!("Frame {frame} RGBA pixels unavailable")))?;
    let vt_q = to_vt_quad(new_quad);
    let mut sess_opt = app.sign_tracker.forward_session.take();
    let updated_pose_metrics = if let Some(ref mut sess) = sess_opt {
        match sess.try_correct_frame_quad(frame, vt_q, &rgba, w, h) {
            Ok(metrics) => Some(metrics),
            Err(err) => {
                app.sign_tracker.forward_session = sess_opt;
                return Err(AppError::Edit(err));
            }
        }
    } else {
        None
    };
    let mut retracked: Vec<(usize, TrackedPoseRow)> = Vec::new();
    if let Some(ref mut sess) = sess_opt {
        for (r_idx, df, dt_ms) in downstream {
            if let Some((df_rgba, dw, dh)) = capture_raw_frame_rgba(app, df) {
                let pose = sess.track_step(df, dt_ms, &df_rgba, dw, dh);
                retracked.push((r_idx, pose_to_ui_row(pose)));
            }
        }
    }
    app.sign_tracker.forward_session = sess_opt;
    let thumb = rectify_quad_rgba(&rgba, w, h, vt_q, 160, 64);
    let frame_s = frame.to_string();
    let mut msg = String::new();
    if !app.shell.catalog.format_into(
        "status-sign-tracker-quad-updated",
        &[("frame", frame_s.as_str())],
        &mut msg,
    ) {
        msg = format!("Updated quad at frame {frame}.");
    }
    let mt = &mut app.shell.dialogs.motion_tracker;
    if let Some(row) = mt.tracked_poses.get_mut(idx) {
        let cx = (new_quad[0][0] + new_quad[1][0] + new_quad[2][0] + new_quad[3][0]) * 0.25;
        let cy = (new_quad[0][1] + new_quad[1][1] + new_quad[2][1] + new_quad[3][1]) * 0.25;
        row.quad = new_quad;
        row.center = [cx, cy];
        if let Some((sx, sy, rot)) = updated_pose_metrics {
            row.scale_x = sx;
            row.scale_y = sy;
            row.rotation_deg = rot;
        }
        row.confidence = TrackerConfidenceTier::Tracked(1.0);
    }
    for (r_idx, updated_row) in retracked {
        if let Some(slot) = mt.tracked_poses.get_mut(r_idx) {
            *slot = updated_row;
        }
    }
    mt.verify_thumb_rgba = Some((160, 64, thumb));
    mt.verify_thumb_rev = mt.verify_thumb_rev.wrapping_add(1);
    mt.status_msg = Some(msg.clone());
    app.notify_status(msg);
    Ok(())
}

pub(crate) fn apply_sign_track_subtitles(app: &mut EditorApp) -> Result<(), AppError> {
    let (vw, vh) = if let Some((_, w, h)) = app.sign_tracker.anchor_rgba {
        (w, h)
    } else {
        app.upright_video_dimensions()
    };
    let no_poses_msg = app
        .shell
        .catalog
        .get("err-sign-tracker-no-poses")
        .unwrap_or("No tracked poses available.")
        .to_owned();
    let mt = &app.shell.dialogs.motion_tracker;
    if mt.tracked_poses.is_empty() {
        return Err(AppError::Edit(no_poses_msg));
    }
    let poses: Vec<TrackedFramePose> = mt
        .tracked_poses
        .iter()
        .copied()
        .map(ui_row_to_pose)
        .collect();
    let export = SignExportConfig {
        export_text: mt.export_text,
        export_mask: mt.export_mask,
        mask: SignMaskConfig {
            layer_offset: mt.mask.layer_offset,
            padding_px: mt.mask.padding_px,
            auto_blur: mt.mask.auto_blur,
            blur_sigma: mt.mask.blur_sigma,
            auto_perimeter_colors: mt.mask.auto_perimeter_colors,
            gradient: mt.mask.gradient,
            fallback_rgb: mt.mask.fallback_rgb,
        },
        track_clip_tags: mt.track_clip_tags,
        include_estimated: mt.include_estimated,
        video_width: vw,
        video_height: vh,
    };
    let sel: Vec<usize> = if app.shell.doc.selection().is_empty() {
        vec![app.shell.doc.active_line().unwrap_or(0)]
    } else {
        app.shell.doc.selection().to_vec()
    };
    let anchor_ref = app
        .sign_tracker
        .anchor_rgba
        .as_ref()
        .map(|(buf, w, h)| (buf.as_slice(), *w, *h));
    let (cmd, rep) = apply_sign_track_to_script(
        app.shell.doc.script(),
        &sel,
        &poses,
        &app.sign_tracker.frame_times_ms,
        anchor_ref,
        &export,
    )
    .map_err(AppError::Edit)?;

    app.commit_and_sync("Sign Tracker: apply to subtitles", cmd, CommitType::ORDER)?;
    let lines_s = rep.lines_emitted.to_string();
    let masks_s = rep.mask_lines_emitted.to_string();
    let tracked_s = rep.frames_tracked.to_string();
    let est_s = rep.frames_estimated.to_string();
    let mut msg = String::new();
    if !app.shell.catalog.format_into(
        "status-sign-tracker-applied",
        &[
            ("lines", lines_s.as_str()),
            ("masks", masks_s.as_str()),
            ("tracked", tracked_s.as_str()),
            ("estimated", est_s.as_str()),
        ],
        &mut msg,
    ) {
        msg = format!(
            "Applied track: {} subtitle line(s), {} mask line(s) ({} tracked, {} estimated).",
            rep.lines_emitted, rep.mask_lines_emitted, rep.frames_tracked, rep.frames_estimated
        );
    }
    app.shell.dialogs.motion_tracker.status_msg = Some(msg.clone());
    app.notify_status(msg);
    Ok(())
}

pub(crate) fn copy_ae_keyframes(app: &mut EditorApp) -> Result<(), AppError> {
    let fps = effective_video_fps_for_tracker(app);
    let (vid_w, vid_h) = app.upright_video_dimensions();
    let no_export_msg = app
        .shell
        .catalog
        .get("err-sign-tracker-no-export")
        .unwrap_or("No tracked poses to export.")
        .to_owned();
    let mt = &app.shell.dialogs.motion_tracker;
    if mt.tracked_poses.is_empty() {
        return Err(AppError::Edit(no_export_msg));
    }
    let poses: Vec<TrackedFramePose> = mt
        .tracked_poses
        .iter()
        .copied()
        .map(ui_row_to_pose)
        .collect();
    let ae_data = export_after_effects_keyframe_data(&poses, vid_w, vid_h, fps);
    app.clipboard.clone_from(&ae_data);
    app.shell.pending_copy_text = Some(ae_data.clone());
    let frames_s = poses.len().to_string();
    let mut msg = String::new();
    if !app.shell.catalog.format_into(
        "status-sign-tracker-ae-copied",
        &[("frames", frames_s.as_str())],
        &mut msg,
    ) {
        msg = format!(
            "Copied After Effects keyframe data ({} frames).",
            poses.len()
        );
    }
    let mt = &mut app.shell.dialogs.motion_tracker;
    mt.last_copied_ae_data = Some(ae_data);
    mt.status_msg = Some(msg.clone());
    app.notify_status(msg);
    Ok(())
}

pub(crate) fn paste_motion_from_clipboard(app: &mut EditorApp) {
    if app
        .shell
        .dialogs
        .motion_tracker
        .paste_text
        .trim()
        .is_empty()
        && !app.clipboard.is_empty()
    {
        app.shell.dialogs.motion_tracker.paste_text = app.clipboard.clone();
    }
}

pub(crate) fn apply_motion_data_cmd(app: &mut EditorApp) -> Result<(), AppError> {
    let (vid_w, vid_h) = if app.shell.playback.is_some() {
        app.upright_video_dimensions()
    } else {
        (0, 0)
    };
    let mt = &app.shell.dialogs.motion_tracker;
    let tc = app.active_video_timecodes();
    let fps = effective_video_fps_for_tracker(app);
    let origin = mt.start_frame;
    let start_time_ms = tc.frame_to_time_ms(origin, TimeType::Start);
    let parsed =
        parse_motion_data(&mt.paste_text, fps, origin, start_time_ms).map_err(AppError::Edit)?;

    let mut sorted_frames: Vec<u32> = parsed.keyframes.iter().map(|k| k.frame).collect();
    sorted_frames.sort_unstable();
    sorted_frames.dedup();
    let mut frame_times_ms = Vec::with_capacity(sorted_frames.len());
    for f in sorted_frames {
        let st = tc.frame_to_time_ms(f, TimeType::Start);
        let en = tc
            .frame_to_time_ms(f, TimeType::End)
            .max(st.saturating_add(1));
        frame_times_ms.push((f, st, en));
    }

    let opts = MotionApplyOptions {
        apply_position: mt.motion_opts.apply_position,
        apply_scale: mt.motion_opts.apply_scale,
        apply_rotation: mt.motion_opts.apply_rotation,
        apply_perspective: mt.motion_opts.apply_perspective,
        track_clip_tags: mt.motion_opts.track_clip_tags,
        relative_to_first_keyframe: mt.motion_opts.relative_to_first_keyframe,
        video_width: vid_w,
        video_height: vid_h,
    };
    let sel: Vec<usize> = if app.shell.doc.selection().is_empty() {
        vec![app.shell.doc.active_line().unwrap_or(0)]
    } else {
        app.shell.doc.selection().to_vec()
    };

    let (cmd, emitted) = apply_motion_data_to_script(
        app.shell.doc.script(),
        &sel,
        &parsed,
        &frame_times_ms,
        &opts,
    )
    .map_err(AppError::Edit)?;
    app.commit_and_sync("Apply Motion Data", cmd, CommitType::ORDER)?;
    let msg = format!(
        "Applied motion data ({} keyframe(s), {} line(s)).",
        parsed.keyframes.len(),
        emitted
    );
    app.shell.dialogs.motion_tracker.status_msg = Some(msg.clone());
    app.notify_status(msg);
    Ok(())
}

fn effective_video_fps_for_tracker(app: &EditorApp) -> f64 {
    if app.shell.playback.is_none() {
        return 24_000.0 / 1_001.0;
    }
    let tc = app.active_video_timecodes();
    if let Some((num, den)) = tc.cfr_rational() {
        (num as f64) / (den.max(1) as f64)
    } else {
        let d = (tc.frame_to_time_ms(1, TimeType::Exact) - tc.frame_to_time_ms(0, TimeType::Exact))
            .max(1) as f64;
        1_000.0 / d
    }
}

#[cfg(test)]
mod w14_6b_unit_tests {
    use super::*;
    use ass_core::parse_ass;

    #[test]
    fn w14_sparse_frame_times_with_one_billion_frame_gap_completes_instantly() {
        let raw = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,,Sign\n";
        let mut app = EditorApp::new_without_demo_media(parse_ass(raw).value);
        app.shell.doc.set_selection(Some(0), &[0]);
        app.shell.dialogs.motion_tracker.start_frame = 0;
        app.shell.dialogs.motion_tracker.paste_text = concat!(
            "Adobe After Effects 8.0 Keyframe Data\n\n",
            "\tUnits Per Second\t24\n",
            "\tSource Width\t1920\n",
            "\tSource Height\t1080\n",
            "\tSource Pixel Aspect Ratio\t1\n",
            "\tComp Pixel Aspect Ratio\t1\n\n",
            "Transform\tPosition\n",
            "\tFrame\tX pixels\tY pixels\tZ pixels\n",
            "\t0\t100\t200\t0\n",
            "\t1000000000\t300\t400\t0\n\n",
            "End of Keyframe Data\n"
        )
        .to_owned();

        let t0 = std::time::Instant::now();
        apply_motion_data_cmd(&mut app)
            .expect("sparse 1B frame gap must apply quickly without OOM");
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(2),
            "apply_motion_data_cmd must not iterate min_f..=max_f over 1B gap"
        );
        assert!(app.shell.doc.script().events().count() >= 1);
    }

    #[test]
    fn w14_reset_for_video_change_retires_active_job_and_joins_on_drop() {
        let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
        let flag = Arc::new(AtomicBool::new(false));
        let flag_bg = Arc::clone(&flag);
        let done_signal = Arc::new(AtomicBool::new(false));
        let done_bg = Arc::clone(&done_signal);
        let handle = std::thread::spawn(move || {
            while !flag_bg.load(Ordering::Acquire) {
                std::thread::yield_now();
            }
            done_bg.store(true, Ordering::Release);
        });
        let (_tx, rx) = mpsc::channel();
        app.sign_tracker.active_job = Some(SignTrackerJob {
            progress_done: Arc::new(AtomicU32::new(0)),
            total: 10,
            cancel: Arc::clone(&flag),
            rx,
            join_handle: Some(handle),
        });

        reset_for_video_change(&mut app);
        assert!(app.sign_tracker.active_job.is_none());
        assert!(flag.load(Ordering::Acquire));
        assert_eq!(app.sign_tracker.retired_handles.len(), 1);

        drop(app);
        assert!(
            done_signal.load(Ordering::Acquire),
            "Drop for SignTrackerHostState must join retired handles cleanly"
        );
    }

    /// PR #150 CI: opening the Motion Tracker (or "region from selection") with the active line at
    /// `\pos` and no video (2x2 placeholder) or a tiny dummy video panicked in `f64::clamp`
    /// ("min > max ... min = 16.0, max = 0.9"). The default box now stays inside the frame.
    #[test]
    fn w20_default_tracker_quad_never_panics_on_tiny_or_missing_video() {
        let script = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n\
[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{\\pos(1440,1080)}synthetic\n";
        for (w, h) in [(2u32, 2u32), (1, 1), (30, 400), (400, 20), (35, 26)] {
            let mut app = EditorApp::new_without_demo_media(ass_core::parse_ass(script).value);
            app.shell.doc.set_selection(Some(0), &[0]);
            if (w, h) == (2, 2) {
                app.close_video(); // the real "no video" state
            } else {
                app.video = Box::new(crate::media::DummyVideoProvider::new(w, h, 10, 2));
            }
            let (vw, vh) = app.upright_video_dimensions();
            let (vw, vh) = (f64::from(vw.max(1)), f64::from(vh.max(1)));
            let quad = compute_selection_quad_in_video(&app);
            for [x, y] in quad {
                assert!(x.is_finite() && y.is_finite(), "{w}x{h}: {quad:?}");
                assert!(
                    (0.0..=vw).contains(&x) && (0.0..=vh).contains(&y),
                    "{w}x{h}: {quad:?}"
                );
            }
            sync_motion_tracker_on_open(&mut app);
            set_region_from_selection(&mut app);
            // Blur sampling falls back to the same default box; it may report "no frame".
            if let Err(e) = estimate_blur_for_app(&mut app) {
                assert!(!e.to_string().is_empty(), "{w}x{h}: error has a reason");
            }
        }
        // Normal frames keep the exact previous box (16 px / 12 px minimum, 14% / 10% size).
        assert!((box_half_extent(1920.0 * 0.14, 16.0, 1920.0 * 0.45) - 268.8).abs() < 1e-9);
        assert!((box_half_extent(100.0 * 0.14, 16.0, 100.0 * 0.45) - 16.0).abs() < 1e-9);
        assert!((box_half_extent(2.0 * 0.14, 16.0, 2.0 * 0.45) - 0.9).abs() < 1e-9);
        assert!((box_center(1440.0, 24.0, 1920.0) - 1440.0).abs() < 1e-9);
        assert!((box_center(1919.0, 24.0, 1920.0) - 1896.0).abs() < 1e-9);
        assert!((box_center(5.0, 24.0, 1920.0) - 24.0).abs() < 1e-9);
        assert!((box_center(1440.0, 24.0, 2.0) - 1.0).abs() < 1e-9);
        assert!((box_center(f64::NAN, 16.0, 1080.0) - 540.0).abs() < 1e-9);
    }

    #[test]
    fn h08_01_h04_09_h08_06_rotated_tracker_cancel_and_quad_correction() {
        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        let tc = keyframes::Timecodes::from_cfr(24_000, 1_001).expect("tc");
        app.video = Box::new(crate::media::DummyVideoProvider::new(1920, 1080, 10, 2));
        app.shell.attach_video(tc, 10, vec![0], 1920, 1080);
        app.set_manual_video_rotation(video_geometry::Rotation::Deg90);
        assert_eq!(app.upright_video_dimensions(), (1080, 1920));
        let quad = compute_selection_quad_in_video(&app);
        assert!(quad[2][0] <= 1080.0 && quad[2][1] <= 1920.0);

        // H04-09: cancel_sign_tracker_job immediately takes and retires active_job.
        let cancel = Arc::new(AtomicBool::new(false));
        let (_tx, rx) = mpsc::channel();
        app.sign_tracker.active_job = Some(SignTrackerJob {
            progress_done: Arc::new(AtomicU32::new(0)),
            total: 5,
            cancel: Arc::clone(&cancel),
            rx,
            join_handle: None,
        });
        cancel_sign_tracker_job(&mut app);
        assert!(app.sign_tracker.active_job.is_none());
        assert!(cancel.load(Ordering::Acquire));

        // H08-06: invalid quad rejection does NOT mark Tracked(1.0) and preserves previous pose.
        let w = 128u32;
        let h = 96u32;
        let q0 = [
            VtVec2::new(20.0, 20.0),
            VtVec2::new(60.0, 20.0),
            VtVec2::new(60.0, 50.0),
            VtVec2::new(20.0, 50.0),
        ];
        let mut frame = vec![128u8; (w * h * 4) as usize];
        for y in 20..50u32 {
            for x in 20..60u32 {
                let i = ((y * w + x) * 4) as usize;
                frame[i] = ((x * 5 + y * 3) & 255) as u8;
                frame[i + 1] = ((x * 7) & 255) as u8;
                frame[i + 2] = ((y * 11) & 255) as u8;
                frame[i + 3] = 255;
            }
        }
        let sess = SignTrackerSession::new(0, q0, &frame, w, h, SignTrackConfig::default())
            .expect("session");
        app.sign_tracker.forward_session = Some(sess);
        app.video = Box::new(crate::media::DummyVideoProvider::new(w, h, 3, 2));
        app.shell.attach_video(
            keyframes::Timecodes::from_cfr(24_000, 1_001).expect("tc"),
            3,
            vec![0],
            w,
            h,
        );
        app.set_manual_video_rotation(video_geometry::Rotation::Deg0);
        app.shell.dialogs.motion_tracker.tracked_poses = vec![TrackedPoseRow {
            frame: 0,
            time_ms: 0,
            quad: from_vt_quad(q0),
            center: [40.0, 35.0],
            scale_x: 100.0,
            scale_y: 100.0,
            rotation_deg: 0.0,
            confidence: TrackerConfidenceTier::Occluded,
        }];
        app.shell.dialogs.motion_tracker.inspected_idx = 0;
        app.shell.dialogs.motion_tracker.region_quad = [[f64::NAN, 0.0]; 4];
        assert!(correct_inspected_frame_quad(&mut app).is_err());
        assert!(matches!(
            app.shell.dialogs.motion_tracker.tracked_poses[0].confidence,
            TrackerConfidenceTier::Occluded
        ));
    }
}
