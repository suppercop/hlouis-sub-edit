//! Pure state machine for Aegisub 3.5.1 dialogue audio timing mode
//! (`AudioTimingControllerDialogue` in `src/audio_timing_dialogue.cpp` and `src/audio_controller.cpp`).
//!
//! All internal times are in milliseconds (`i64`) and rounded to centiseconds on commit using
//! [`ass_core::AssTime::from_ms_rounded`]. Snap queries use O(log N) binary search over pre-sorted
//! keyframe and line-boundary indices with per-drag temporal locality hints so mouse-move
//! drag updates stay well under 50 ns even on 20,000-line scripts with 3,000 keyframes.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod quick_timing;
pub mod vad;

use ass_core::{AssEvent, AssTime, EditCommand, EventKind, ScriptFile};
use keyframes::{TimeType, Timecodes};
pub use quick_timing::{
    QuickTimingConfig, QuickTimingResult, align_lines_to_consecutive_speech,
    compute_quick_timing_next_speech,
};
pub use vad::{
    AsyncVadCache, SpeechSegment, VadConfig, detect_speech_segments, detect_speech_segments_i16,
    snap_next_speech_segment,
};

#[cold]
#[inline(never)]
fn partition_point_cold(sorted: &[i64], target_ms: i64) -> usize {
    sorted.partition_point(|&t| t < target_ms)
}

#[inline(always)]
#[allow(clippy::inline_always)]
fn partition_point_hinted(sorted: &[i64], target_ms: i64, hint: &mut usize) -> usize {
    let n = sorted.len();
    if n == 0 {
        return 0;
    }
    let h = (*hint).min(n - 1);
    let pos = if sorted[h] < target_ms {
        let end = (h + 5).min(n);
        let mut i = h + 1;
        while i < end && sorted[i] < target_ms {
            i += 1;
        }
        if i < end || end == n {
            i
        } else {
            end + partition_point_cold(&sorted[end..], target_ms)
        }
    } else if h == 0 || sorted[h - 1] < target_ms {
        return h;
    } else {
        let start = h.saturating_sub(4);
        let mut i = h - 1;
        while i > start && sorted[i - 1] >= target_ms {
            i -= 1;
        }
        if i > start || start == 0 {
            i
        } else {
            partition_point_cold(&sorted[..start], target_ms)
        }
    };
    *hint = pos;
    pos
}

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
    if !distance_px.is_finite() || !ms_per_px.is_finite() || distance_px <= 0.0 || ms_per_px <= 0.0
    {
        return 0;
    }
    let prod = (f64::from(distance_px) * ms_per_px).round();
    if !prod.is_finite() || prod >= 9_223_372_036_854_775_808.0 {
        return i64::MAX;
    }
    prod.max(0.0) as i64
}

/// Pre-indexed sorted snap targets (rebuilt only when script/keyframes change, never per mouse move).
#[derive(Debug, Default, Clone)]
pub struct SnapIndex {
    keyframe_start_ms: Vec<i64>,
    /// End-midpoint keyframe timestamps when built with [`Self::build_with_timecodes`];
    /// empty when identical to `keyframe_start_ms`.
    keyframe_end_ms: Vec<i64>,
    /// Sorted unique line-boundary timestamps (ms) kept dense (8 B/entry) for cache-friendly
    /// binary search.
    line_boundary_ms: Vec<i64>,
    /// Parallel compact sole-owner line index per boundary (`u32::MAX` when shared by multiple
    /// lines; empty when built via [`Self::from_raw`]).
    line_boundary_owner: Vec<u32>,
}

impl SnapIndex {
    /// Builds a sorted snap index from script dialogue events and keyframe timestamps (ms).
    #[must_use]
    pub fn build(script: &ScriptFile, keyframes_ms: &[i64]) -> Self {
        let mut kf = keyframes_ms.to_vec();
        let mut strictly_sorted = true;
        let mut prev_kf = i64::MIN;
        for &t in &kf {
            if t <= prev_kf {
                strictly_sorted = false;
                break;
            }
            prev_kf = t;
        }
        if !strictly_sorted {
            if !kf.is_sorted() {
                kf.sort_unstable();
            }
            kf.dedup();
        }

        let (bounds, owners) = Self::build_line_boundaries(script);

        Self {
            keyframe_start_ms: kf,
            keyframe_end_ms: Vec::new(),
            line_boundary_ms: bounds,
            line_boundary_owner: owners,
        }
    }

    /// Builds a sorted snap index from script dialogue events and 0-based keyframe indices using
    /// Aegisub's `Start` / `End` frame-midpoint semantics.
    #[must_use]
    pub fn build_with_timecodes(
        script: &ScriptFile,
        keyframe_frames: &[u32],
        timecodes: &Timecodes,
    ) -> Self {
        let mut kf_start: Vec<i64> = keyframe_frames
            .iter()
            .map(|&f| timecodes.frame_to_time_ms(f, TimeType::Start))
            .collect();
        if !kf_start.is_sorted() {
            kf_start.sort_unstable();
        }
        kf_start.dedup();

        let mut kf_end: Vec<i64> = keyframe_frames
            .iter()
            .filter_map(|&f| {
                f.checked_sub(1)
                    .map(|prev| timecodes.frame_to_time_ms(prev, TimeType::End))
            })
            .collect();
        if !kf_end.is_sorted() {
            kf_end.sort_unstable();
        }
        kf_end.dedup();

        let (bounds, owners) = Self::build_line_boundaries(script);

        Self {
            keyframe_start_ms: kf_start,
            keyframe_end_ms: kf_end,
            line_boundary_ms: bounds,
            line_boundary_owner: owners,
        }
    }

    fn build_line_boundaries(script: &ScriptFile) -> (Vec<i64>, Vec<u32>) {
        let Some(sec) = script.events_section() else {
            return (Vec::new(), Vec::new());
        };
        let cap = sec.event_count().saturating_mul(2);
        let mut bounds: Vec<i64> = Vec::with_capacity(cap);
        let mut owners: Vec<u32> = Vec::with_capacity(cap);
        let mut last_ms = i64::MIN;
        let mut idx = 0usize;

        let status = sec.events().try_for_each(|ev| {
            let cur_idx = idx;
            idx += 1;
            if ev.kind() != EventKind::Dialogue {
                return std::ops::ControlFlow::Continue(());
            }
            let owner = u32::try_from(cur_idx).unwrap_or(u32::MAX);
            let s_ms = i64::from(ev.start().as_cs()) * 10;
            let e_ms = i64::from(ev.end().as_cs()) * 10;

            if s_ms > last_ms && e_ms > s_ms {
                last_ms = e_ms;
                bounds.push(s_ms);
                bounds.push(e_ms);
                owners.push(owner);
                owners.push(owner);
                return std::ops::ControlFlow::Continue(());
            }

            if s_ms < last_ms || e_ms < s_ms {
                return std::ops::ControlFlow::Break(());
            }

            // Monotonically non-decreasing with an equal boundary (`s_ms == last_ms` or `e_ms == s_ms`).
            if s_ms == last_ms && !bounds.is_empty() {
                if let Some(last_owner) = owners.last_mut()
                    && *last_owner != owner
                {
                    *last_owner = u32::MAX;
                }
            } else {
                last_ms = s_ms;
                bounds.push(s_ms);
                owners.push(owner);
            }
            if e_ms == last_ms {
                if let Some(last_owner) = owners.last_mut()
                    && *last_owner != owner
                {
                    *last_owner = u32::MAX;
                }
            } else {
                last_ms = e_ms;
                bounds.push(e_ms);
                owners.push(owner);
            }
            std::ops::ControlFlow::Continue(())
        });
        if status.is_break() {
            return Self::build_line_boundaries_unsorted(script, cap, bounds, owners);
        }
        (bounds, owners)
    }

    #[cold]
    #[inline(never)]
    fn build_line_boundaries_unsorted(
        script: &ScriptFile,
        cap: usize,
        mut bounds: Vec<i64>,
        mut owners: Vec<u32>,
    ) -> (Vec<i64>, Vec<u32>) {
        let Some(sec) = script.events_section() else {
            return (Vec::new(), Vec::new());
        };
        let mut raw_bounds = Vec::with_capacity(cap);
        for (idx, ev) in sec.events().enumerate() {
            if ev.kind() != EventKind::Dialogue {
                continue;
            }
            let owner = u32::try_from(idx).unwrap_or(u32::MAX);
            raw_bounds.push((i64::from(ev.start().as_cs()) * 10, owner));
            raw_bounds.push((i64::from(ev.end().as_cs()) * 10, owner));
        }
        raw_bounds.sort_unstable_by_key(|&(ms, _)| ms);
        bounds.clear();
        owners.clear();
        let mut prev = i64::MIN;
        for (ms, owner) in raw_bounds {
            if ms == prev && !bounds.is_empty() {
                if let Some(last_owner) = owners.last_mut()
                    && *last_owner != owner
                {
                    *last_owner = u32::MAX;
                }
            } else {
                prev = ms;
                bounds.push(ms);
                owners.push(owner);
            }
        }
        (bounds, owners)
    }

    /// Builds a sorted snap index from raw sorted or unsorted slices (useful for tests/benches).
    #[must_use]
    pub fn from_raw(mut keyframe_ms: Vec<i64>, mut line_boundary_ms: Vec<i64>) -> Self {
        if !keyframe_ms.is_sorted() {
            keyframe_ms.sort_unstable();
        }
        keyframe_ms.dedup();
        if !line_boundary_ms.is_sorted() {
            line_boundary_ms.sort_unstable();
        }
        line_boundary_ms.dedup();
        Self {
            keyframe_start_ms: keyframe_ms,
            keyframe_end_ms: Vec::new(),
            line_boundary_ms,
            line_boundary_owner: Vec::new(),
        }
    }

    /// Nearest start-midpoint keyframe timestamp within `threshold_ms`, if any.
    #[inline]
    #[must_use]
    pub fn nearest_keyframe_start(&self, target_ms: i64, threshold_ms: i64) -> Option<i64> {
        if threshold_ms < 0 {
            return None;
        }
        Self::nearest_in_sorted_max_d(
            &self.keyframe_start_ms,
            target_ms,
            threshold_ms.cast_unsigned(),
            None,
        )
        .map(|(_, ms)| ms)
    }

    /// Nearest end-midpoint keyframe timestamp within `threshold_ms`, if any.
    #[inline]
    #[must_use]
    pub fn nearest_keyframe_end(&self, target_ms: i64, threshold_ms: i64) -> Option<i64> {
        if threshold_ms < 0 {
            return None;
        }
        let kf_ms = if self.keyframe_end_ms.is_empty() {
            &self.keyframe_start_ms
        } else {
            &self.keyframe_end_ms
        };
        Self::nearest_in_sorted_max_d(kf_ms, target_ms, threshold_ms.cast_unsigned(), None)
            .map(|(_, ms)| ms)
    }

    /// Nearest start-midpoint keyframe timestamp within `threshold_ms`, initializing `hint`.
    #[inline]
    pub(crate) fn nearest_keyframe_start_init_hint(
        &self,
        target_ms: i64,
        threshold_ms: i64,
        hint: &mut usize,
    ) -> Option<i64> {
        if threshold_ms < 0 || self.keyframe_start_ms.is_empty() {
            return None;
        }
        let pos = self.keyframe_start_ms.partition_point(|&t| t < target_ms);
        *hint = pos;
        Self::pick_nearest_at(
            &self.keyframe_start_ms,
            pos,
            target_ms,
            threshold_ms.cast_unsigned(),
        )
        .map(|(_, ms)| ms)
    }

    /// Nearest start-midpoint keyframe timestamp within `threshold_ms`, updating `hint`.
    #[inline]
    pub(crate) fn nearest_keyframe_start_hinted(
        &self,
        target_ms: i64,
        threshold_ms: i64,
        hint: &mut usize,
    ) -> Option<i64> {
        if threshold_ms < 0 {
            return None;
        }
        Self::nearest_in_sorted_max_d(
            &self.keyframe_start_ms,
            target_ms,
            threshold_ms.cast_unsigned(),
            Some(hint),
        )
        .map(|(_, ms)| ms)
    }

    /// Nearest end-midpoint keyframe timestamp within `threshold_ms`, updating `hint`.
    #[inline]
    pub(crate) fn nearest_keyframe_end_hinted(
        &self,
        target_ms: i64,
        threshold_ms: i64,
        hint: &mut usize,
    ) -> Option<i64> {
        if threshold_ms < 0 {
            return None;
        }
        let kf_ms = if self.keyframe_end_ms.is_empty() {
            &self.keyframe_start_ms
        } else {
            &self.keyframe_end_ms
        };
        Self::nearest_in_sorted_max_d(kf_ms, target_ms, threshold_ms.cast_unsigned(), Some(hint))
            .map(|(_, ms)| ms)
    }

    /// Finds the nearest value in a sorted slice within `max_d`, in O(log N) (or O(1) with
    /// locality hint) with zero allocs.
    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn nearest_in_sorted_max_d(
        sorted: &[i64],
        target_ms: i64,
        max_d: u64,
        hint: Option<&mut usize>,
    ) -> Option<(u64, i64)> {
        let n = sorted.len();
        if n == 0 {
            return None;
        }
        if let Some(h_ref) = hint {
            let h = (*h_ref).min(n - 1);
            let right = sorted[h];
            if right >= target_ms {
                if h == 0 {
                    let dr = right.abs_diff(target_ms);
                    return if dr <= max_d { Some((dr, right)) } else { None };
                }
                let left = sorted[h - 1];
                if left < target_ms {
                    // Hot path: hint already brackets `target_ms` (`sorted[h-1] < target <= sorted[h]`).
                    let dr = right.abs_diff(target_ms);
                    let dl = target_ms.abs_diff(left);
                    return if dl < dr {
                        if dl <= max_d { Some((dl, left)) } else { None }
                    } else if dr <= max_d {
                        Some((dr, right))
                    } else {
                        None
                    };
                }
            }
            let pos = partition_point_hinted(sorted, target_ms, h_ref);
            return Self::pick_nearest_at(sorted, pos, target_ms, max_d);
        }
        let pos = sorted.partition_point(|&t| t < target_ms);
        Self::pick_nearest_at(sorted, pos, target_ms, max_d)
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn pick_nearest_at(
        sorted: &[i64],
        pos: usize,
        target_ms: i64,
        max_d: u64,
    ) -> Option<(u64, i64)> {
        let mut best: Option<(u64, i64)> = None;
        if let Some(&right) = sorted.get(pos) {
            let d = right.abs_diff(target_ms);
            if d == 0 {
                return Some((0, right));
            }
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
    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn nearest_line_boundary_max_d(
        &self,
        target_ms: i64,
        max_d: u64,
        exclude_line: Option<usize>,
        hint: Option<&mut usize>,
    ) -> Option<(u64, i64)> {
        if self.line_boundary_owner.is_empty() || exclude_line.is_none() {
            return Self::nearest_in_sorted_max_d(&self.line_boundary_ms, target_ms, max_d, hint);
        }
        self.nearest_line_boundary_with_owner(target_ms, max_d, exclude_line, hint)
    }

    #[cold]
    fn nearest_line_boundary_with_owner(
        &self,
        target_ms: i64,
        max_d: u64,
        exclude_line: Option<usize>,
        hint: Option<&mut usize>,
    ) -> Option<(u64, i64)> {
        if self.line_boundary_ms.is_empty() {
            return None;
        }
        let pos = match hint {
            Some(h) => partition_point_hinted(&self.line_boundary_ms, target_ms, h),
            None => self.line_boundary_ms.partition_point(|&t| t < target_ms),
        };
        let excl = exclude_line
            .and_then(|i| u32::try_from(i).ok())
            .unwrap_or(u32::MAX);
        let check_owner = excl != u32::MAX;
        let mut best: Option<(u64, i64)> = None;

        // Scan rightward skipping entries owned solely by `exclude_line`.
        let mut i = pos;
        while i < self.line_boundary_ms.len() {
            let right = self.line_boundary_ms[i];
            let d = right.abs_diff(target_ms);
            if d > max_d {
                break;
            }
            if check_owner && self.line_boundary_owner[i] == excl {
                i += 1;
                continue;
            }
            if d == 0 {
                return Some((0, right));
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
            if check_owner && self.line_boundary_owner[j] == excl {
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
        self.snap_excluding_kind_max_d(
            target_ms,
            threshold_ms.cast_unsigned(),
            video_pos_ms,
            cfg,
            exclude_line,
            false,
            None,
            None,
        )
    }

    /// Snaps an end-marker `target_ms` against enabled snap sources within `threshold_ms`,
    /// using end-midpoint keyframes and ignoring line boundaries owned exclusively by `exclude_line`.
    #[inline]
    #[must_use]
    pub fn snap_excluding_end(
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
        self.snap_excluding_kind_max_d(
            target_ms,
            threshold_ms.cast_unsigned(),
            video_pos_ms,
            cfg,
            exclude_line,
            true,
            None,
            None,
        )
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    #[allow(clippy::too_many_arguments)]
    fn snap_excluding_kind_max_d(
        &self,
        target_ms: i64,
        max_d: u64,
        video_pos_ms: Option<i64>,
        cfg: &TimingControllerConfig,
        exclude_line: Option<usize>,
        is_end: bool,
        kf_hint: Option<&mut usize>,
        bound_hint: Option<&mut usize>,
    ) -> SnapResult {
        let mut best_dist = max_d.saturating_add(1);
        let mut best_val = target_ms;
        let mut best_src: Option<SnapSource> = None;

        if cfg.snap_to_keyframes {
            let kf_ms = if is_end && !self.keyframe_end_ms.is_empty() {
                &self.keyframe_end_ms
            } else {
                &self.keyframe_start_ms
            };
            if let Some((d, v)) = Self::nearest_in_sorted_max_d(kf_ms, target_ms, max_d, kf_hint)
                && d < best_dist
            {
                best_dist = d;
                best_val = v;
                best_src = Some(SnapSource::Keyframe);
                if best_dist == 0 {
                    return SnapResult {
                        snapped_ms: best_val,
                        source: best_src,
                    };
                }
            }
        }
        if cfg.snap_to_video
            && let Some(vp) = video_pos_ms
        {
            let d = vp.abs_diff(target_ms);
            if d <= max_d && d < best_dist {
                best_dist = d;
                best_val = vp;
                best_src = Some(SnapSource::VideoPosition);
                if best_dist == 0 {
                    return SnapResult {
                        snapped_ms: best_val,
                        source: best_src,
                    };
                }
            }
        }
        if cfg.snap_to_lines {
            let tight_max_d = best_dist.saturating_sub(1).min(max_d);
            if let Some((d, v)) =
                self.nearest_line_boundary_max_d(target_ms, tight_max_d, exclude_line, bound_hint)
                && d < best_dist
            {
                best_val = v;
                best_src = Some(SnapSource::LineBoundary);
            }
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
    /// Temporal locality hints for O(1) sequential drag snapping.
    kf_hint_start: usize,
    kf_hint_end: usize,
    bound_hint_start: usize,
    bound_hint_end: usize,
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
            kf_hint_start: 0,
            kf_hint_end: 0,
            bound_hint_start: 0,
            bound_hint_end: 0,
        }
    }

    #[inline]
    const fn upper_bound_ms(&self) -> i64 {
        if self.audio_duration_ms > 0 {
            self.audio_duration_ms
        } else {
            i64::MAX
        }
    }

    /// Updates the known audio duration in milliseconds.
    pub fn set_audio_duration_ms(&mut self, audio_duration_ms: i64) {
        self.audio_duration_ms = audio_duration_ms.max(0);
    }

    /// Index of the active line loaded into this controller.
    #[must_use]
    pub const fn active_line_index(&self) -> usize {
        self.active_line_index
    }

    /// Currently active drag target, if a drag is in progress.
    #[must_use]
    pub const fn active_drag(&self) -> Option<DragTarget> {
        self.active_drag
    }

    /// Pre-selects an uncommitted `[start_ms, end_ms]` range (e.g., from quick timing / VAD jump)
    /// so the user can audition and commit in a single undo step, or press Escape to revert.
    pub fn set_uncommitted_selection(&mut self, start_ms: i64, end_ms: i64) {
        let upper = self.upper_bound_ms();
        let s = start_ms.clamp(0, upper);
        let e = end_ms.clamp(s, upper);
        self.start_ms = s;
        self.end_ms = e;
        self.active_drag = None;
        self.dirty = s != self.committed_start_ms || e != self.committed_end_ms;
    }

    /// Loads an active line from the script into the controller.
    pub fn select_line(&mut self, line_index: usize, event: &AssEvent) {
        self.active_line_index = line_index;
        let s = i64::try_from(event.start().as_ms()).unwrap_or(i64::MAX);
        let e = i64::try_from(event.end().as_ms())
            .unwrap_or(i64::MAX)
            .max(s);
        self.committed_start_ms = s;
        self.committed_end_ms = e;
        self.start_ms = s;
        self.end_ms = e;
        self.active_drag = None;
        self.dirty = false;
    }

    /// Reverts uncommitted marker edits back to the last committed/loaded line boundaries.
    pub fn revert(&mut self) {
        self.start_ms = self.committed_start_ms;
        self.end_ms = self.committed_end_ms;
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

    /// Clears the video position marker (call when video is closed).
    pub fn clear_video_marker(&mut self) {
        self.video_marker = None;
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
    ///
    /// Note: Dragging `Start` past `End` (or `End` before `Start`) intentionally clamps to the
    /// opposite marker rather than swapping `Start`/`End` so selection invariants never invert.
    #[inline]
    #[allow(clippy::too_many_lines)]
    pub fn update_drag(
        &mut self,
        pointer_ms: i64,
        snap_threshold_ms: i64,
        disable_snap: bool,
        snap_index: &SnapIndex,
    ) -> SnapResult {
        let upper = self.upper_bound_ms();
        let clamped_ptr = pointer_ms.clamp(0, upper);
        let exclude = Some(self.active_line_index);
        let can_snap = !disable_snap && snap_threshold_ms > 0;
        let max_d = if can_snap {
            snap_threshold_ms.cast_unsigned()
        } else {
            0
        };

        let Some(target) = self.active_drag else {
            return SnapResult {
                snapped_ms: clamped_ptr,
                source: None,
            };
        };

        match target {
            DragTarget::Start => {
                let mut snap = if can_snap {
                    let video_ms = self.video_marker.map(|v| v.frame_start_ms);
                    snap_index.snap_excluding_kind_max_d(
                        clamped_ptr,
                        max_d,
                        video_ms,
                        &self.config,
                        exclude,
                        false,
                        Some(&mut self.kf_hint_start),
                        Some(&mut self.bound_hint_start),
                    )
                } else {
                    SnapResult {
                        snapped_ms: clamped_ptr,
                        source: None,
                    }
                };
                let final_ms = snap.snapped_ms.clamp(0, self.end_ms.max(0));
                if final_ms != snap.snapped_ms {
                    snap.snapped_ms = final_ms;
                    snap.source = None;
                }
                self.start_ms = final_ms;
                self.dirty = true;
                snap
            }
            DragTarget::End => {
                let mut snap = if can_snap {
                    let video_ms = self.video_marker.map(|v| v.frame_end_ms);
                    snap_index.snap_excluding_kind_max_d(
                        clamped_ptr,
                        max_d,
                        video_ms,
                        &self.config,
                        exclude,
                        true,
                        Some(&mut self.kf_hint_end),
                        Some(&mut self.bound_hint_end),
                    )
                } else {
                    SnapResult {
                        snapped_ms: clamped_ptr,
                        source: None,
                    }
                };
                let lo = self.start_ms.max(0);
                let hi = upper.max(lo);
                let final_ms = snap.snapped_ms.clamp(lo, hi);
                if final_ms != snap.snapped_ms {
                    snap.snapped_ms = final_ms;
                    snap.source = None;
                }
                self.end_ms = final_ms;
                self.dirty = true;
                snap
            }
            DragTarget::Both { anchor_offset_ms } => {
                let dur = self.end_ms.saturating_sub(self.start_ms).max(0);
                let max_start = upper.saturating_sub(dur);
                let desired_start = clamped_ptr
                    .saturating_sub(anchor_offset_ms)
                    .clamp(0, max_start);
                let desired_end = desired_start.saturating_add(dur);

                let in_bounds = |s: i64| (0..=max_start).contains(&s);
                let (mut winner, raw_start) = if can_snap {
                    let snap_start = snap_index.snap_excluding_kind_max_d(
                        desired_start,
                        max_d,
                        self.video_marker.map(|v| v.frame_start_ms),
                        &self.config,
                        exclude,
                        false,
                        Some(&mut self.kf_hint_start),
                        Some(&mut self.bound_hint_start),
                    );
                    let start_ok = snap_start.source.is_some() && in_bounds(snap_start.snapped_ms);
                    if start_ok {
                        let d_start = snap_start.snapped_ms.abs_diff(desired_start);
                        if d_start == 0 {
                            (snap_start, snap_start.snapped_ms)
                        } else {
                            // End edge only beats start edge if strictly closer (`d_end < d_start`)
                            // AND the resulting start stays within `[0..=max_start]`.
                            let end_max_d = (d_start - 1).min(max_d);
                            let snap_end = snap_index.snap_excluding_kind_max_d(
                                desired_end,
                                end_max_d,
                                self.video_marker.map(|v| v.frame_end_ms),
                                &self.config,
                                exclude,
                                true,
                                Some(&mut self.kf_hint_end),
                                Some(&mut self.bound_hint_end),
                            );
                            let end_cand_start = snap_end.snapped_ms.saturating_sub(dur);
                            if snap_end.source.is_some() && in_bounds(end_cand_start) {
                                (snap_end, end_cand_start)
                            } else {
                                (snap_start, snap_start.snapped_ms)
                            }
                        }
                    } else {
                        let snap_end = snap_index.snap_excluding_kind_max_d(
                            desired_end,
                            max_d,
                            self.video_marker.map(|v| v.frame_end_ms),
                            &self.config,
                            exclude,
                            true,
                            Some(&mut self.kf_hint_end),
                            Some(&mut self.bound_hint_end),
                        );
                        let end_cand_start = snap_end.snapped_ms.saturating_sub(dur);
                        if snap_end.source.is_some() && in_bounds(end_cand_start) {
                            (snap_end, end_cand_start)
                        } else {
                            (
                                SnapResult {
                                    snapped_ms: desired_start,
                                    source: None,
                                },
                                desired_start,
                            )
                        }
                    }
                } else {
                    (
                        SnapResult {
                            snapped_ms: desired_start,
                            source: None,
                        },
                        desired_start,
                    )
                };

                let final_start = raw_start.clamp(0, max_start);
                if final_start != raw_start {
                    winner.snapped_ms = final_start;
                    winner.source = None;
                }
                self.start_ms = final_start;
                self.end_ms = final_start.saturating_add(dur);
                self.dirty = true;
                winner
            }
        }
    }

    /// Ends the active drag; if `config.auto_commit` is enabled, commits immediately without
    /// advancing to the next line (matching Aegisub drag auto-commit semantics).
    pub fn end_drag(&mut self, script: &ScriptFile) -> Option<CommitOutcome> {
        self.active_drag = None;
        if self.config.auto_commit && self.dirty {
            Some(self.commit_inner(script, false))
        } else {
            None
        }
    }

    /// Adds configured `lead_in_ms` to the start marker (clamped to `>= 0`).
    pub fn add_lead_in(&mut self) {
        self.start_ms = self
            .start_ms
            .saturating_sub(self.config.lead_in_ms.max(0))
            .max(0);
        self.dirty = true;
    }

    /// Adds configured `lead_out_ms` to the end marker (clamped to `audio_duration_ms` when set).
    pub fn add_lead_out(&mut self) {
        let raw = self.end_ms.saturating_add(self.config.lead_out_ms.max(0));
        self.end_ms = if self.audio_duration_ms > 0 {
            raw.min(self.audio_duration_ms.max(self.start_ms))
        } else {
            raw
        };
        self.dirty = true;
    }

    /// Commits current ms markers to `AssTime` (centisecond-rounded) and emits an atomic
    /// [`EditCommand::ModifyEvent`] plus optional `advance_to_line`.
    pub fn commit(&mut self, script: &ScriptFile) -> CommitOutcome {
        self.commit_inner(script, self.config.go_to_next_on_commit)
    }

    fn commit_inner(&mut self, script: &ScriptFile, allow_advance: bool) -> CommitOutcome {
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

        self.committed_start_ms = i64::try_from(new_start.as_ms()).unwrap_or(i64::MAX);
        self.committed_end_ms = i64::try_from(new_end.as_ms()).unwrap_or(i64::MAX);
        self.start_ms = self.committed_start_ms;
        self.end_ms = self.committed_end_ms;
        self.dirty = false;

        let advance_to_line = if allow_advance {
            self.active_line_index
                .checked_add(1)
                .filter(|&next| next < ev_count)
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
        let s = self.start_ms.max(0);
        let e = self.end_ms.max(s);
        let clamp_after = |start: i64| -> i64 {
            let end = start.saturating_add(500);
            if self.audio_duration_ms > 0 {
                end.min(self.audio_duration_ms.max(start))
            } else {
                end
            }
        };
        match kind {
            PlayRangeKind::Selection => TimeRangeMs {
                start_ms: s,
                end_ms: e,
            },
            PlayRangeKind::BeforeStart500ms => TimeRangeMs {
                start_ms: s.saturating_sub(500).max(0),
                end_ms: s,
            },
            PlayRangeKind::AfterStart500ms => TimeRangeMs {
                start_ms: s,
                end_ms: clamp_after(s),
            },
            PlayRangeKind::BeforeEnd500ms => TimeRangeMs {
                start_ms: e.saturating_sub(500).max(0),
                end_ms: e,
            },
            PlayRangeKind::AfterEnd500ms => TimeRangeMs {
                start_ms: e,
                end_ms: clamp_after(e),
            },
            PlayRangeKind::First500ms => TimeRangeMs {
                start_ms: s,
                end_ms: s.saturating_add(500).min(e),
            },
            PlayRangeKind::Last500ms => TimeRangeMs {
                start_ms: e.saturating_sub(500).max(s),
                end_ms: e,
            },
            PlayRangeKind::ToEnd => TimeRangeMs {
                start_ms: s,
                end_ms: self.audio_duration_ms.max(e),
            },
            PlayRangeKind::CurrentLine => {
                let cs = self.committed_start_ms.max(0);
                let ce = self.committed_end_ms.max(cs);
                TimeRangeMs {
                    start_ms: cs,
                    end_ms: ce,
                }
            }
            PlayRangeKind::BetweenMarkers { start_ms, end_ms } => {
                let a = start_ms.max(0);
                let b = end_ms.max(0);
                TimeRangeMs {
                    start_ms: a.min(b),
                    end_ms: a.max(b),
                }
            }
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

    /// Collects inactive `Dialogue` line spans according to `config.inactive_mode` into `out`
    /// (reusing buffer and skipping `Comment` lines).
    pub fn collect_inactive_lines(&self, script: &ScriptFile, out: &mut Vec<InactiveLineSpan>) {
        out.clear();
        let Some(sec) = script.events_section() else {
            return;
        };
        let active = self.active_line_index;
        let ev_count = sec.event_count();
        match self.config.inactive_mode {
            InactiveLinesMode::None => {}
            InactiveLinesMode::Previous => {
                for i in (0..active.min(ev_count)).rev() {
                    if let Some(ev) = sec.get_event(i)
                        && ev.kind() == EventKind::Dialogue
                    {
                        out.push(InactiveLineSpan {
                            line_index: i,
                            start_ms: i64::try_from(ev.start().as_ms()).unwrap_or(i64::MAX),
                            end_ms: i64::try_from(ev.end().as_ms()).unwrap_or(i64::MAX),
                        });
                        break;
                    }
                }
            }
            InactiveLinesMode::PreviousAndNext => {
                for i in (0..active.min(ev_count)).rev() {
                    if let Some(ev) = sec.get_event(i)
                        && ev.kind() == EventKind::Dialogue
                    {
                        out.push(InactiveLineSpan {
                            line_index: i,
                            start_ms: i64::try_from(ev.start().as_ms()).unwrap_or(i64::MAX),
                            end_ms: i64::try_from(ev.end().as_ms()).unwrap_or(i64::MAX),
                        });
                        break;
                    }
                }
                if let Some(next_start) = active.checked_add(1) {
                    for i in next_start..ev_count {
                        if let Some(ev) = sec.get_event(i)
                            && ev.kind() == EventKind::Dialogue
                        {
                            out.push(InactiveLineSpan {
                                line_index: i,
                                start_ms: i64::try_from(ev.start().as_ms()).unwrap_or(i64::MAX),
                                end_ms: i64::try_from(ev.end().as_ms()).unwrap_or(i64::MAX),
                            });
                            break;
                        }
                    }
                }
            }
            InactiveLinesMode::All => {
                for (i, ev) in sec.events().enumerate() {
                    if i != active && ev.kind() == EventKind::Dialogue {
                        out.push(InactiveLineSpan {
                            line_index: i,
                            start_ms: i64::try_from(ev.start().as_ms()).unwrap_or(i64::MAX),
                            end_ms: i64::try_from(ev.end().as_ms()).unwrap_or(i64::MAX),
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

        // Snap back to 1250 and auto-commit on drag end (must NOT advance to next line on drag).
        ctrl.update_drag(1255, 30, false, &snap_idx);
        let outcome = ctrl.end_drag(&script).expect("auto commit");
        assert_eq!(outcome.advance_to_line, None);
        outcome
            .edit_command
            .expect("cmd")
            .apply(&mut script)
            .expect("apply");
        assert_eq!(script.events().next().expect("ev0").start().as_cs(), 125);

        // Explicit commit DOES advance when go_to_next_on_commit is enabled.
        let explicit = ctrl.commit(&script);
        assert_eq!(explicit.advance_to_line, Some(1));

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

        // Inf / NaN guards.
        assert_eq!(threshold_ms_from_px(f32::NAN, 2.0), 0);
        assert_eq!(threshold_ms_from_px(10.0, f64::NAN), 0);
        assert_eq!(threshold_ms_from_px(f32::INFINITY, 2.0), 0);
        assert_eq!(threshold_ms_from_px(10.0, f64::INFINITY), 0);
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

    #[test]
    fn drag_upper_bound_both_snap_keyframe_midpoints_revert_and_inactive_comments() {
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let script = ass_core::parse_ass(
            "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Line 0\nComment: 0,0:00:02.50,0:00:03.00,Default,,0,0,0,,Skip Comment\nDialogue: 0,0:00:04.00,0:00:05.00,Default,,0,0,0,,Line 2\n",
        )
        .value;
        let ev0 = script.events().next().expect("ev0").clone();
        let snap_idx = SnapIndex::build_with_timecodes(&script, &[27, 120], &tc);
        let mut ctrl = DialogueTimingController::new(TimingControllerConfig::default(), 10_000);
        ctrl.select_line(0, &ev0);

        // collect_inactive_lines skips Comment at index 1 and finds Dialogue at index 2.
        let mut inactive = Vec::new();
        ctrl.collect_inactive_lines(&script, &mut inactive);
        assert_eq!(inactive.len(), 1);
        assert_eq!(inactive[0].line_index, 2);

        // End drag clamps to audio_duration_ms (10_000).
        ctrl.begin_drag(DragTarget::End);
        let end_clamped = ctrl.update_drag(25_000, 30, false, &snap_idx);
        assert_eq!(end_clamped.snapped_ms, 10_000);
        assert_eq!(ctrl.selection_ms().end_ms, 10_000);

        // add_lead_out also clamps to audio_duration_ms.
        ctrl.add_lead_out();
        assert_eq!(ctrl.selection_ms().end_ms, 10_000);

        // revert restores original committed boundaries and clears dirty.
        ctrl.revert();
        assert!(!ctrl.is_dirty());
        assert_eq!(
            ctrl.selection_ms(),
            TimeRangeMs {
                start_ms: 1_000,
                end_ms: 2_000
            }
        );

        // DragTarget::Both snaps end edge to keyframe 120's End midpoint (around 5026 ms).
        let kf120_end = tc.frame_to_time_ms(119, TimeType::End);
        ctrl.begin_drag(DragTarget::Both {
            anchor_offset_ms: 0,
        });
        let both_snap = ctrl.update_drag(kf120_end - 1_000 + 5, 30, false, &snap_idx);
        assert_eq!(both_snap.source, Some(SnapSource::Keyframe));
        assert_eq!(ctrl.selection_ms().end_ms, kf120_end);
        assert_eq!(ctrl.selection_ms().start_ms, kf120_end - 1_000);
    }

    #[test]
    fn inverted_line_and_play_range_extremes_do_not_panic() {
        let mut ev = AssEvent::default();
        ev.set_start(AssTime::from_ms_rounded(5_000));
        ev.set_end(AssTime::from_ms_rounded(2_000));
        let snap_idx = SnapIndex::from_raw(vec![], vec![]);
        let mut ctrl = DialogueTimingController::new(TimingControllerConfig::default(), 10_000);
        ctrl.select_line(usize::MAX, &ev);
        assert_eq!(ctrl.selection_ms().start_ms, 5_000);
        assert_eq!(ctrl.selection_ms().end_ms, 5_000);

        ctrl.begin_drag(DragTarget::Start);
        let _ = ctrl.update_drag(3_000, 30, false, &snap_idx);
        let _ = ctrl.play_range(PlayRangeKind::AfterStart500ms);
        let _ = ctrl.play_range(PlayRangeKind::BetweenMarkers {
            start_ms: i64::MAX,
            end_ms: -100,
        });
        let script = ScriptFile::default();
        let outcome = ctrl.commit(&script);
        assert_eq!(outcome.advance_to_line, None);
    }

    #[test]
    fn aegisub_351_keyframe_midpoint_snap_table() {
        // Table-driven parity check against Aegisub 3.5.1 Start/End keyframe midpoint snapping
        // for CFR 23.976, 24, 25, 29.97 and a VFR v2 file across first, interior, and last frames.
        let vfr =
            keyframes::parse_timecodes("# timecode format v2\n0\n42\n83\n125\n158\n192\n225\n")
                .expect("vfr v2");
        let cases: [(&str, Timecodes, &[u32]); 5] = [
            (
                "CFR 23.976",
                Timecodes::from_cfr(24_000, 1_001).expect("23.976"),
                &[0, 1, 27, 120],
            ),
            (
                "CFR 24",
                Timecodes::from_cfr(24, 1).expect("24"),
                &[0, 1, 24, 100],
            ),
            (
                "CFR 25",
                Timecodes::from_cfr(25, 1).expect("25"),
                &[0, 1, 25, 100],
            ),
            (
                "CFR 29.97",
                Timecodes::from_cfr(30_000, 1_001).expect("29.97"),
                &[0, 1, 30, 150],
            ),
            ("VFR v2", vfr, &[0, 1, 3, 6]),
        ];

        let script = ass_core::parse_ass(
            "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:10.00,Default,,0,0,0,,Line 0\n",
        )
        .value;
        let ev0 = script.events().next().expect("ev0").clone();

        for (label, tc, frames) in cases {
            let snap_idx = SnapIndex::build_with_timecodes(&script, frames, &tc);
            for &frame in frames {
                let expected_start = tc.frame_to_time_ms(frame, TimeType::Start);
                if frame == 0 {
                    continue;
                }
                let expected_end = tc.frame_to_time_ms(frame - 1, TimeType::End);

                let mut ctrl =
                    DialogueTimingController::new(TimingControllerConfig::default(), 60_000);
                ctrl.select_line(0, &ev0);
                ctrl.begin_drag(DragTarget::Start);
                let s = ctrl.update_drag(expected_start + 3, 10, false, &snap_idx);
                assert_eq!(
                    s.source,
                    Some(SnapSource::Keyframe),
                    "{label} start f={frame}"
                );
                assert_eq!(s.snapped_ms, expected_start, "{label} start ms f={frame}");
                let start_cs =
                    AssTime::from_ms_rounded(u64::try_from(s.snapped_ms.max(0)).unwrap_or(0))
                        .as_cs();
                assert_eq!(
                    tc.time_cs_to_frame(start_cs, TimeType::Start),
                    frame,
                    "{label} start cs roundtrip f={frame}"
                );

                // Reset and test End midpoint snap (with start = 0 so End isn't clamped).
                ctrl.select_line(0, &ev0);
                ctrl.begin_drag(DragTarget::End);
                let e = ctrl.update_drag(expected_end + 3, 10, false, &snap_idx);
                assert_eq!(
                    e.source,
                    Some(SnapSource::Keyframe),
                    "{label} end f={frame}"
                );
                assert_eq!(e.snapped_ms, expected_end, "{label} end ms f={frame}");
                let end_cs =
                    AssTime::from_ms_rounded(u64::try_from(e.snapped_ms.max(0)).unwrap_or(0))
                        .as_cs();
                assert_eq!(
                    tc.time_cs_to_frame(end_cs, TimeType::End),
                    frame - 1,
                    "{label} end cs roundtrip f={frame}"
                );
            }
        }
    }
    #[test]
    fn end_marker_keyframe_snap_matches_aegisub_88_088_to_88_07() {
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("23.976");
        let script = ass_core::parse_ass(
            "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:01:27.90,0:01:28.65,Default,,0,0,0,,Line 10\n",
        ).value;
        let ev = script.events().next().expect("ev").clone();
        let snap_idx = SnapIndex::build_with_timecodes(&script, &[2112], &tc);
        let mut ctrl = DialogueTimingController::new(TimingControllerConfig::default(), 120_000);
        ctrl.select_line(0, &ev);
        ctrl.begin_drag(DragTarget::End);
        let res = ctrl.update_drag(88_050, 30, false, &snap_idx);
        assert_eq!(res.source, Some(SnapSource::Keyframe));
        let cs =
            AssTime::from_ms_rounded(u64::try_from(res.snapped_ms.max(0)).unwrap_or(0)).as_cs();
        assert_eq!(cs, 8807, "88.088 end snap must be 1:28.07, not 1:28.11");
    }

    #[test]
    fn drag_both_does_not_let_out_of_bounds_end_snap_discard_valid_start_snap() {
        let script = ass_core::parse_ass(
            "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.20,0:00:01.20,Default,,0,0,0,,Line 0\n",
        )
        .value;
        let ev = script.events().next().expect("ev").clone();
        // Keyframes at 15 ms and 999 ms; desired_start = 5 -> start snap=15 (d=10),
        // end target = 1005 -> closer end snap=999 (d=6), but 999 - 1000 = -1 (< 0)!
        let snap_idx = SnapIndex::build(&script, &[15, 999]);
        let mut ctrl = DialogueTimingController::new(TimingControllerConfig::default(), 10_000);
        ctrl.select_line(0, &ev);
        ctrl.begin_drag(DragTarget::Both {
            anchor_offset_ms: 0,
        });
        let res = ctrl.update_drag(5, 25, false, &snap_idx);
        assert_eq!(res.source, Some(SnapSource::Keyframe));
        assert_eq!(res.snapped_ms, 15);
        assert_eq!(
            ctrl.selection_ms(),
            TimeRangeMs {
                start_ms: 15,
                end_ms: 1_015
            }
        );
    }
}
