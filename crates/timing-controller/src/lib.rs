//! Pure state machine for Aegisub 3.5.1 dialogue audio timing mode
//! (`AudioTimingControllerDialogue` in `src/audio_timing_dialogue.cpp` and `src/audio_controller.cpp`).
//!
//! All internal times are in milliseconds (`i64`) and rounded to centiseconds on commit using
//! [`ass_core::AssTime::from_ms_rounded`]. Snap queries use O(log N) binary search over pre-sorted
//! keyframe and line-boundary indices so mouse-move drag updates stay sub-microsecond even on
//! 20,000-line scripts with 3,000 keyframes.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod vad;

use ass_core::{AssEvent, AssTime, EditCommand, EventKind, ScriptFile};
use keyframes::{TimeType, Timecodes};
pub use vad::{
    AsyncVadCache, SpeechSegment, VadConfig, detect_speech_segments, detect_speech_segments_i16,
    snap_next_speech_segment,
};

/// Which inactive lines' markers are displayed on the audio timeline (mirrors Aegisub
/// `Audio/Inactive Lines Display Mode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InactiveLinesMode {
    None,
    Previous,
    PreviousAndNext,
    All,
}

/// Which marker is currently being dragged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragTarget {
    Start,
    End,
    Both { anchor_offset_ms: i64 },
}

/// Source that a drag operation snapped to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapSource {
    Keyframe,
    VideoPosition,
    LineBoundary,
}

/// Result of a snap query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapResult {
    pub snapped_ms: i64,
    pub source: Option<SnapSource>,
}

/// Play-range presets matching Aegisub `src/command/audio.cpp`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayRangeKind {
    Selection,
    BeforeStart500ms,
    AfterStart500ms,
    BeforeEnd500ms,
    AfterEnd500ms,
    First500ms,
    Last500ms,
    ToEnd,
    CurrentLine,
    BetweenMarkers { start_ms: i64, end_ms: i64 },
}

/// Half-open playback range `[start_ms, end_ms]` in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeRangeMs {
    pub start_ms: i64,
    pub end_ms: i64,
}

/// Video position marker + its frame-duration highlight area (`[frame_start_ms, frame_end_ms]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoPositionMarker {
    pub position_ms: i64,
    pub frame_start_ms: i64,
    pub frame_end_ms: i64,
}

/// An inactive line's start/end span for display in the audio view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InactiveLineSpan {
    pub line_index: usize,
    pub start_ms: i64,
    pub end_ms: i64,
}

/// Configuration for [`DialogueTimingController`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct TimingControllerConfig {
    pub auto_commit: bool,
    pub go_to_next_on_commit: bool,
    pub inactive_mode: InactiveLinesMode,
    pub lead_in_ms: i64,
    pub lead_out_ms: i64,
    pub snap_to_keyframes: bool,
    pub snap_to_video: bool,
    pub snap_to_lines: bool,
}

impl Default for TimingControllerConfig {
    fn default() -> Self {
        Self {
            auto_commit: true,
            go_to_next_on_commit: false,
            inactive_mode: InactiveLinesMode::PreviousAndNext,
            lead_in_ms: 200,
            lead_out_ms: 300,
            snap_to_keyframes: true,
            snap_to_video: true,
            snap_to_lines: true,
        }
    }
}

/// Converts a pixel snap threshold (`distance_px`) at the current horizontal scale (`ms_per_px`)
/// into milliseconds (`>= 0`).
#[inline]
#[must_use]
#[allow(clippy::cast_possible_truncation)]
pub fn threshold_ms_from_px(distance_px: f32, ms_per_px: f64) -> i64 {
    if distance_px <= 0.0 || ms_per_px <= 0.0 {
        return 0;
    }
    (f64::from(distance_px) * ms_per_px).round().max(0.0) as i64
}

/// Pre-indexed sorted snap targets (rebuilt only when script/keyframes change, never per mouse move).
#[derive(Debug, Default, Clone)]
pub struct SnapIndex {
    keyframe_ms: Vec<i64>,
    /// Sorted unique line-boundary timestamps (ms) kept dense (8 B/entry) for cache-friendly
    /// binary search.
    line_boundary_ms: Vec<i64>,
    /// Parallel sole-owner line index per boundary (`usize::MAX` when shared by multiple lines or
    /// built via [`Self::from_raw`]).
    line_boundary_owner: Vec<usize>,
}

impl SnapIndex {
    /// Builds a sorted snap index from script dialogue events and keyframe timestamps (ms).
    #[must_use]
    pub fn build(script: &ScriptFile, keyframes_ms: &[i64]) -> Self {
        let mut kf = keyframes_ms.to_vec();
        kf.sort_unstable();
        kf.dedup();

        let mut raw_bounds: Vec<(i64, usize)> = Vec::with_capacity(script.events().count() * 2);
        for (idx, ev) in script.events().enumerate() {
            if ev.kind() != EventKind::Dialogue {
                continue;
            }
            raw_bounds.push((ev.start().as_ms().cast_signed(), idx));
            raw_bounds.push((ev.end().as_ms().cast_signed(), idx));
        }
        raw_bounds.sort_unstable_by_key(|&(ms, _)| ms);

        let mut bounds: Vec<i64> = Vec::with_capacity(raw_bounds.len());
        let mut owners: Vec<usize> = Vec::with_capacity(raw_bounds.len());
        for (ms, idx) in raw_bounds {
            if let Some(&last_ms) = bounds.last()
                && last_ms == ms
            {
                if let Some(last_owner) = owners.last_mut()
                    && *last_owner != idx
                {
                    // Shared by multiple lines -> stays eligible even when one of them is active.
                    *last_owner = usize::MAX;
                }
            } else {
                bounds.push(ms);
                owners.push(idx);
            }
        }

        Self {
            keyframe_ms: kf,
            line_boundary_ms: bounds,
            line_boundary_owner: owners,
        }
    }

    /// Builds a sorted snap index from raw sorted or unsorted slices (useful for tests/benches).
    #[must_use]
    pub fn from_raw(mut keyframe_ms: Vec<i64>, mut line_boundary_ms: Vec<i64>) -> Self {
        keyframe_ms.sort_unstable();
        keyframe_ms.dedup();
        line_boundary_ms.sort_unstable();
        line_boundary_ms.dedup();
        let owners = vec![usize::MAX; line_boundary_ms.len()];
        Self {
            keyframe_ms,
            line_boundary_ms,
            line_boundary_owner: owners,
        }
    }

    /// Finds the nearest value in a sorted slice within `threshold_ms`, in O(log N) with zero allocs.
    #[inline]
    fn nearest_in_sorted(sorted: &[i64], target_ms: i64, threshold_ms: i64) -> Option<(u64, i64)> {
        if sorted.is_empty() || threshold_ms < 0 {
            return None;
        }
        let max_d = threshold_ms.cast_unsigned();
        let pos = sorted.partition_point(|&t| t < target_ms);
        let mut best: Option<(u64, i64)> = None;
        if let Some(&right) = sorted.get(pos) {
            let d = right.abs_diff(target_ms);
            if d <= max_d {
                best = Some((d, right));
            }
        }
        if pos > 0 {
            let left = sorted[pos - 1];
            let d = target_ms.abs_diff(left);
            if d <= max_d && best.is_none_or(|(bd, _)| d < bd) {
                best = Some((d, left));
            }
        }
        best
    }

    /// Finds the nearest line boundary in `self.line_boundary_ms` excluding entries owned solely by
    /// `exclude_line`.
    #[inline]
    fn nearest_line_boundary(
        &self,
        target_ms: i64,
        threshold_ms: i64,
        exclude_line: Option<usize>,
    ) -> Option<(u64, i64)> {
        if self.line_boundary_ms.is_empty() || threshold_ms < 0 {
            return None;
        }
        let max_d = threshold_ms.cast_unsigned();
        let pos = self.line_boundary_ms.partition_point(|&t| t < target_ms);
        let excl = exclude_line.unwrap_or(usize::MAX);
        let mut best: Option<(u64, i64)> = None;

        // Scan rightward skipping at most entries owned solely by `exclude_line`.
        let mut i = pos;
        while i < self.line_boundary_ms.len() {
            let right = self.line_boundary_ms[i];
            let d = right.abs_diff(target_ms);
            if d > max_d {
                break;
            }
            if excl != usize::MAX && self.line_boundary_owner[i] == excl {
                i += 1;
                continue;
            }
            best = Some((d, right));
            break;
        }

        // Scan leftward skipping entries owned solely by `exclude_line`.
        let mut j = pos;
        while j > 0 {
            j -= 1;
            let left = self.line_boundary_ms[j];
            let d = target_ms.abs_diff(left);
            if d > max_d {
                break;
            }
            if excl != usize::MAX && self.line_boundary_owner[j] == excl {
                continue;
            }
            if best.is_none_or(|(bd, _)| d < bd) {
                best = Some((d, left));
            }
            break;
        }

        best
    }

    /// Snaps `target_ms` against enabled snap sources within `threshold_ms`.
    #[inline]
    #[must_use]
    pub fn snap(
        &self,
        target_ms: i64,
        threshold_ms: i64,
        video_pos_ms: Option<i64>,
        cfg: &TimingControllerConfig,
        disable_snap: bool,
    ) -> SnapResult {
        self.snap_excluding(
            target_ms,
            threshold_ms,
            video_pos_ms,
            cfg,
            disable_snap,
            None,
        )
    }

    /// Snaps `target_ms` against enabled snap sources within `threshold_ms`, ignoring line
    /// boundaries owned exclusively by `exclude_line`.
    #[inline]
    #[must_use]
    pub fn snap_excluding(
        &self,
        target_ms: i64,
        threshold_ms: i64,
        video_pos_ms: Option<i64>,
        cfg: &TimingControllerConfig,
        disable_snap: bool,
        exclude_line: Option<usize>,
    ) -> SnapResult {
        if disable_snap || threshold_ms <= 0 {
            return SnapResult {
                snapped_ms: target_ms,
                source: None,
            };
        }

        let max_d = threshold_ms.cast_unsigned();
        let mut best_dist = max_d.saturating_add(1);
        let mut best_val = target_ms;
        let mut best_src: Option<SnapSource> = None;

        if cfg.snap_to_keyframes
            && let Some((d, v)) =
                Self::nearest_in_sorted(&self.keyframe_ms, target_ms, threshold_ms)
            && d < best_dist
        {
            best_dist = d;
            best_val = v;
            best_src = Some(SnapSource::Keyframe);
        }
        if cfg.snap_to_video
            && let Some(vp) = video_pos_ms
        {
            let d = vp.abs_diff(target_ms);
            if d <= max_d && d < best_dist {
                best_dist = d;
                best_val = vp;
                best_src = Some(SnapSource::VideoPosition);
            }
        }
        if cfg.snap_to_lines
            && let Some((d, v)) = self.nearest_line_boundary(target_ms, threshold_ms, exclude_line)
            && d < best_dist
        {
            best_val = v;
            best_src = Some(SnapSource::LineBoundary);
        }

        SnapResult {
            snapped_ms: best_val,
            source: best_src,
        }
    }
}

/// Output actions emitted by [`DialogueTimingController`].
#[derive(Debug, Clone, PartialEq)]
pub struct CommitOutcome {
    pub edit_command: Option<EditCommand>,
    pub advance_to_line: Option<usize>,
}

/// Pure dialogue audio timing state machine.
#[derive(Debug, Clone)]
pub struct DialogueTimingController {
    pub config: TimingControllerConfig,
    active_line_index: usize,
    /// Original line start/end in ms (as loaded from the script).
    committed_start_ms: i64,
    committed_end_ms: i64,
    /// Live editable selection markers in ms.
    start_ms: i64,
    end_ms: i64,
    audio_duration_ms: i64,
    video_marker: Option<VideoPositionMarker>,
    active_drag: Option<DragTarget>,
    dirty: bool,
}

impl DialogueTimingController {
    /// Creates a new controller initialized to a line's start/end times.
    #[must_use]
    pub fn new(config: TimingControllerConfig, audio_duration_ms: i64) -> Self {
        Self {
            config,
            active_line_index: 0,
            committed_start_ms: 0,
            committed_end_ms: 0,
            start_ms: 0,
            end_ms: 0,
            audio_duration_ms: audio_duration_ms.max(0),
            video_marker: None,
            active_drag: None,
            dirty: false,
        }
    }

    /// Loads an active line from the script into the controller.
    pub fn select_line(&mut self, line_index: usize, event: &AssEvent) {
        self.active_line_index = line_index;
        let s = event.start().as_ms().cast_signed();
        let e = event.end().as_ms().cast_signed();
        self.committed_start_ms = s;
        self.committed_end_ms = e;
        self.start_ms = s;
        self.end_ms = e;
        self.active_drag = None;
        self.dirty = false;
    }

    /// Current active selection range `(start_ms, end_ms)`.
    #[must_use]
    pub const fn selection_ms(&self) -> TimeRangeMs {
        TimeRangeMs {
            start_ms: self.start_ms,
            end_ms: self.end_ms,
        }
    }

    /// Whether the markers have uncommitted edits.
    #[must_use]
    pub const fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Updates the video position marker and its frame-duration highlight rectangle using `timecodes`.
    pub fn set_video_frame(&mut self, frame: u32, timecodes: &Timecodes) {
        let pos = timecodes.frame_to_time_ms(frame, TimeType::Exact);
        let f_start = timecodes.frame_to_time_ms(frame, TimeType::Start);
        let f_end = timecodes.frame_to_time_ms(frame, TimeType::End);
        self.video_marker = Some(VideoPositionMarker {
            position_ms: pos,
            frame_start_ms: f_start,
            frame_end_ms: f_end.max(f_start),
        });
    }

    /// Returns the current video position marker, if any.
    #[must_use]
    pub const fn video_marker(&self) -> Option<VideoPositionMarker> {
        self.video_marker
    }

    /// Begins dragging a marker (`Start`, `End`, or `Both`).
    pub fn begin_drag(&mut self, target: DragTarget) {
        self.active_drag = Some(target);
    }

    /// Updates the dragged marker position with O(log N) snapping. Zero heap allocations.
    #[inline]
    pub fn update_drag(
        &mut self,
        pointer_ms: i64,
        snap_threshold_ms: i64,
        disable_snap: bool,
        snap_index: &SnapIndex,
    ) -> SnapResult {
        let clamped_ptr = pointer_ms.clamp(0, self.audio_duration_ms.max(pointer_ms.max(0)));
        let exclude = Some(self.active_line_index);

        let Some(target) = self.active_drag else {
            return SnapResult {
                snapped_ms: clamped_ptr,
                source: None,
            };
        };

        // Match Aegisub's Start/End frame midpoint boundary semantics so centisecond rounding
        // lands on the target video frame rather than slipping by 1 frame on ~50% of frames.
        let video_ms = match target {
            DragTarget::Start | DragTarget::Both { .. } => {
                self.video_marker.map(|v| v.frame_start_ms)
            }
            DragTarget::End => self.video_marker.map(|v| v.frame_end_ms),
        };

        match target {
            DragTarget::Start => {
                let mut snap = snap_index.snap_excluding(
                    clamped_ptr,
                    snap_threshold_ms,
                    video_ms,
                    &self.config,
                    disable_snap,
                    exclude,
                );
                let final_ms = snap.snapped_ms.clamp(0, self.end_ms);
                if final_ms != snap.snapped_ms {
                    snap.snapped_ms = final_ms;
                    snap.source = None;
                }
                self.start_ms = final_ms;
                self.dirty = true;
                snap
            }
            DragTarget::End => {
                let mut snap = snap_index.snap_excluding(
                    clamped_ptr,
                    snap_threshold_ms,
                    video_ms,
                    &self.config,
                    disable_snap,
                    exclude,
                );
                let final_ms = snap.snapped_ms.max(self.start_ms);
                if final_ms != snap.snapped_ms {
                    snap.snapped_ms = final_ms;
                    snap.source = None;
                }
                self.end_ms = final_ms;
                self.dirty = true;
                snap
            }
            DragTarget::Both { anchor_offset_ms } => {
                let dur = self.end_ms - self.start_ms;
                let desired_start = clamped_ptr.saturating_sub(anchor_offset_ms).max(0);
                let mut snapped = snap_index.snap_excluding(
                    desired_start,
                    snap_threshold_ms,
                    video_ms,
                    &self.config,
                    disable_snap,
                    exclude,
                );
                let final_start = snapped.snapped_ms.max(0);
                if final_start != snapped.snapped_ms {
                    snapped.snapped_ms = final_start;
                    snapped.source = None;
                }
                self.start_ms = final_start;
                self.end_ms = self.start_ms.saturating_add(dur);
                self.dirty = true;
                snapped
            }
        }
    }

    /// Ends the active drag; if `config.auto_commit` is enabled, commits immediately.
    pub fn end_drag(&mut self, script: &ScriptFile) -> Option<CommitOutcome> {
        self.active_drag = None;
        if self.config.auto_commit && self.dirty {
            Some(self.commit(script))
        } else {
            None
        }
    }

    /// Adds configured `lead_in_ms` to the start marker (clamped to `>= 0`).
    pub fn add_lead_in(&mut self) {
        self.start_ms = self.start_ms.saturating_sub(self.config.lead_in_ms).max(0);
        self.dirty = true;
    }

    /// Adds configured `lead_out_ms` to the end marker.
    pub fn add_lead_out(&mut self) {
        self.end_ms = self.end_ms.saturating_add(self.config.lead_out_ms);
        self.dirty = true;
    }

    /// Commits current ms markers to `AssTime` (centisecond-rounded) and emits an atomic
    /// [`EditCommand::ModifyEvent`] plus optional `advance_to_line`.
    pub fn commit(&mut self, script: &ScriptFile) -> CommitOutcome {
        let new_start = AssTime::from_ms_rounded(u64::try_from(self.start_ms.max(0)).unwrap_or(0));
        let new_end = AssTime::from_ms_rounded(u64::try_from(self.end_ms.max(0)).unwrap_or(0));

        let ev_count = script
            .events_section()
            .map_or(0, ass_core::EventsSection::event_count);
        let edit_command = script
            .events_section()
            .and_then(|sec| sec.get_event(self.active_line_index))
            .and_then(|before| {
                if before.start() == new_start && before.end() == new_end {
                    return None;
                }
                let mut after = before.clone();
                after.set_start(new_start);
                after.set_end(new_end);
                Some(EditCommand::ModifyEvent {
                    index: self.active_line_index,
                    before: Box::new(before.clone()),
                    after: Box::new(after),
                })
            });

        self.committed_start_ms = new_start.as_ms().cast_signed();
        self.committed_end_ms = new_end.as_ms().cast_signed();
        self.start_ms = self.committed_start_ms;
        self.end_ms = self.committed_end_ms;
        self.dirty = false;

        let advance_to_line =
            if self.config.go_to_next_on_commit && self.active_line_index + 1 < ev_count {
                Some(self.active_line_index + 1)
            } else {
                None
            };

        CommitOutcome {
            edit_command,
            advance_to_line,
        }
    }

    /// Resolves any Aegisub play-range command into a concrete `[start_ms, end_ms]` span.
    #[must_use]
    pub fn play_range(&self, kind: PlayRangeKind) -> TimeRangeMs {
        let (s, e) = (self.start_ms, self.end_ms);
        match kind {
            PlayRangeKind::Selection => TimeRangeMs {
                start_ms: s,
                end_ms: e,
            },
            PlayRangeKind::BeforeStart500ms => TimeRangeMs {
                start_ms: (s - 500).max(0),
                end_ms: s,
            },
            PlayRangeKind::AfterStart500ms => TimeRangeMs {
                start_ms: s,
                end_ms: s + 500,
            },
            PlayRangeKind::BeforeEnd500ms => TimeRangeMs {
                start_ms: (e - 500).max(0),
                end_ms: e,
            },
            PlayRangeKind::AfterEnd500ms => TimeRangeMs {
                start_ms: e,
                end_ms: e + 500,
            },
            PlayRangeKind::First500ms => TimeRangeMs {
                start_ms: s,
                end_ms: (s + 500).min(e),
            },
            PlayRangeKind::Last500ms => TimeRangeMs {
                start_ms: (e - 500).max(s),
                end_ms: e,
            },
            PlayRangeKind::ToEnd => TimeRangeMs {
                start_ms: s,
                end_ms: self.audio_duration_ms.max(e),
            },
            PlayRangeKind::CurrentLine => TimeRangeMs {
                start_ms: self.committed_start_ms,
                end_ms: self.committed_end_ms,
            },
            PlayRangeKind::BetweenMarkers { start_ms, end_ms } => TimeRangeMs {
                start_ms: start_ms.min(end_ms),
                end_ms: start_ms.max(end_ms),
            },
        }
    }

    /// Target timestamp (ms) to scroll the audio view to show the active line's start.
    #[must_use]
    pub const fn scroll_target_start(&self) -> i64 {
        self.start_ms
    }

    /// Target timestamp (ms) to scroll the audio view to show the active line's end.
    #[must_use]
    pub const fn scroll_target_end(&self) -> i64 {
        self.end_ms
    }

    /// Collects inactive line spans according to `config.inactive_mode` into `out` (reusing buffer).
    pub fn collect_inactive_lines(&self, script: &ScriptFile, out: &mut Vec<InactiveLineSpan>) {
        out.clear();
        let Some(sec) = script.events_section() else {
            return;
        };
        let active = self.active_line_index;
        match self.config.inactive_mode {
            InactiveLinesMode::None => {}
            InactiveLinesMode::Previous => {
                if active > 0
                    && let Some(ev) = sec.get_event(active - 1)
                {
                    out.push(InactiveLineSpan {
                        line_index: active - 1,
                        start_ms: ev.start().as_ms().cast_signed(),
                        end_ms: ev.end().as_ms().cast_signed(),
                    });
                }
            }
            InactiveLinesMode::PreviousAndNext => {
                if active > 0
                    && let Some(ev) = sec.get_event(active - 1)
                {
                    out.push(InactiveLineSpan {
                        line_index: active - 1,
                        start_ms: ev.start().as_ms().cast_signed(),
                        end_ms: ev.end().as_ms().cast_signed(),
                    });
                }
                if let Some(ev) = sec.get_event(active + 1) {
                    out.push(InactiveLineSpan {
                        line_index: active + 1,
                        start_ms: ev.start().as_ms().cast_signed(),
                        end_ms: ev.end().as_ms().cast_signed(),
                    });
                }
            }
            InactiveLinesMode::All => {
                for (i, ev) in sec.events().enumerate() {
                    if i != active {
                        out.push(InactiveLineSpan {
                            line_index: i,
                            start_ms: ev.start().as_ms().cast_signed(),
                            end_ms: ev.end().as_ms().cast_signed(),
                        });
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drag_snap_commit_and_play_ranges() {
        let mut script = ass_core::parse_ass(
            "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,Line 0\nDialogue: 0,0:00:05.00,0:00:07.00,Default,,0,0,0,,Line 1\n",
        )
        .value;

        let snap_idx = SnapIndex::build(&script, &[1250, 3500]);
        let mut ctrl = DialogueTimingController::new(
            TimingControllerConfig {
                go_to_next_on_commit: true,
                ..TimingControllerConfig::default()
            },
            60_000,
        );
        let ev0 = script.events().next().expect("ev0").clone();
        ctrl.select_line(0, &ev0);

        // Drag start near keyframe 1250 ms (within 30 ms threshold) -> snaps to 1250 ms
        ctrl.begin_drag(DragTarget::Start);
        let snap = ctrl.update_drag(1265, 30, false, &snap_idx);
        assert_eq!(snap.snapped_ms, 1250);
        assert_eq!(snap.source, Some(SnapSource::Keyframe));

        // Modifier disables snap
        let nosnap = ctrl.update_drag(1265, 30, true, &snap_idx);
        assert_eq!(nosnap.snapped_ms, 1265);
        assert_eq!(nosnap.source, None);

        // Snap back to 1250 and auto-commit on drag end
        ctrl.update_drag(1255, 30, false, &snap_idx);
        let outcome = ctrl.end_drag(&script).expect("auto commit");
        assert_eq!(outcome.advance_to_line, Some(1));
        outcome
            .edit_command
            .expect("cmd")
            .apply(&mut script)
            .expect("apply");
        assert_eq!(script.events().next().expect("ev0").start().as_cs(), 125);

        // Play ranges
        assert_eq!(
            ctrl.play_range(PlayRangeKind::BeforeStart500ms),
            TimeRangeMs {
                start_ms: 750,
                end_ms: 1250
            }
        );
        assert_eq!(
            ctrl.play_range(PlayRangeKind::First500ms),
            TimeRangeMs {
                start_ms: 1250,
                end_ms: 1750
            }
        );
    }

    #[test]
    fn snap_threshold_px_scales_with_zoom_and_respects_disable() {
        let idx = SnapIndex::from_raw(vec![2_000, 5_000], vec![1_500, 3_000]);
        let cfg = TimingControllerConfig::default();

        // Zoomed in: 2.0 ms/px -> 10 px = 20 ms threshold.
        let thresh_in = threshold_ms_from_px(10.0, 2.0);
        assert_eq!(thresh_in, 20);
        assert_eq!(
            idx.snap(2_018, thresh_in, None, &cfg, false),
            SnapResult {
                snapped_ms: 2_000,
                source: Some(SnapSource::Keyframe),
            }
        );
        // Outside 20 ms threshold at zoomed-in scale.
        assert_eq!(
            idx.snap(2_025, thresh_in, None, &cfg, false),
            SnapResult {
                snapped_ms: 2_025,
                source: None,
            }
        );

        // Zoomed out: 10.0 ms/px -> 10 px = 100 ms threshold.
        let thresh_out = threshold_ms_from_px(10.0, 10.0);
        assert_eq!(thresh_out, 100);
        assert_eq!(
            idx.snap(2_085, thresh_out, None, &cfg, false),
            SnapResult {
                snapped_ms: 2_000,
                source: Some(SnapSource::Keyframe),
            }
        );
        // Shift (disable_snap = true) disables snapping even inside threshold.
        assert_eq!(
            idx.snap(2_005, thresh_out, None, &cfg, true),
            SnapResult {
                snapped_ms: 2_005,
                source: None,
            }
        );
    }

    #[test]
    fn video_marker_snap_uses_start_end_midpoints_for_exact_frame_roundtrip() {
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        // Frame 27 at 23.976 fps: exact = 1126 ms (rounds to 1130 > 1126 = frame 28!),
        // Start midpoint = 1105 ms (rounds to 1110 = frame 27).
        let script = ass_core::parse_ass(
            "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:03.00,Default,,0,0,0,,Line 0\n",
        )
        .value;
        let ev0 = script.events().next().expect("ev0").clone();
        let snap_idx = SnapIndex::build(&script, &[]);
        let mut ctrl = DialogueTimingController::new(TimingControllerConfig::default(), 60_000);
        ctrl.select_line(0, &ev0);
        ctrl.set_video_frame(27, &tc);

        ctrl.begin_drag(DragTarget::Start);
        let expected_start = tc.frame_to_time_ms(27, TimeType::Start);
        let snap = ctrl.update_drag(expected_start + 5, 30, false, &snap_idx);
        assert_eq!(snap.source, Some(SnapSource::VideoPosition));
        assert_eq!(snap.snapped_ms, expected_start);

        let outcome = ctrl.commit(&script);
        let mut script_after = script.clone();
        outcome
            .edit_command
            .expect("cmd")
            .apply(&mut script_after)
            .expect("apply");
        let committed = script_after.events().next().expect("ev0");
        assert_eq!(
            tc.time_cs_to_frame(committed.start().as_cs(), TimeType::Start),
            27
        );
        // Live selection_ms must also stay synced to committed centiseconds.
        assert_eq!(
            ctrl.selection_ms().start_ms,
            committed.start().as_ms().cast_signed()
        );
    }

    #[test]
    fn snap_excludes_active_line_own_boundaries_and_comments_and_clamps_result() {
        let script = ass_core::parse_ass(
            "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,Active\nComment: 0,0:00:01.02,0:00:02.00,Default,,0,0,0,,Comment\nDialogue: 0,0:00:03.50,0:00:05.00,Default,,0,0,0,,Other\n",
        )
        .value;
        let ev0 = script.events().next().expect("ev0").clone();
        let snap_idx = SnapIndex::build(&script, &[3_050]);
        let mut ctrl = DialogueTimingController::new(TimingControllerConfig::default(), 60_000);
        ctrl.select_line(0, &ev0);

        // Nudging Start by +10 ms must NOT snap back to 1000 (own boundary) or 1020 (Comment).
        ctrl.begin_drag(DragTarget::Start);
        let nudge = ctrl.update_drag(1_010, 30, false, &snap_idx);
        assert_eq!(nudge.source, None);
        assert_eq!(nudge.snapped_ms, 1_010);

        // Dragging Start near a keyframe beyond End (3050 > 3000) clamps both start_ms and SnapResult.
        let clamped = ctrl.update_drag(3_040, 30, false, &snap_idx);
        assert_eq!(clamped.snapped_ms, 3_000);
        assert_eq!(clamped.source, None);
        assert_eq!(ctrl.selection_ms().start_ms, 3_000);
    }
}
