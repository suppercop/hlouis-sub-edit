//! Stage-1 timing provenance tracking and Stage-2 verified timeline reconciliation.
//!
//! - Lines timed by audio or manual typing are never touched.
//! - Lines timed via keyframe-snapping or frame-locking during Stage 1 are re-checked when
//!   Stage 2 (`BestSource` verified timing) swaps in, using the existing Aegisub Start/End
//!   rules in [`keyframes::Timecodes`].
//! - If any tracked boundary moved by more than 5 ms, a non-blocking banner proposes updating
//!   them as a single undo step via the existing `ass-core` [`EditCommand::ModifyEventTimes`]
//!   command. Untouched lines keep their cached `raw_line` (lossless).

#![forbid(unsafe_code)]

use ass_core::{AssTime, EditCommand, EventTimeChange, ScriptFile};
use document::{CommitType, DocumentController, DocumentError};
use keyframes::{FrameTimeMap, TimeType, Timecodes, TimelineDiffReport, classify_timeline_diff};
use std::collections::{BTreeMap, HashMap};

/// Minimum shift (in milliseconds) required before proposing a reconciliation update.
pub const RECONCILE_THRESHOLD_MS: i64 = 5;

/// How a subtitle boundary (`Start` or `End`) was timed during Stage 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimingProvenance {
    /// Timed via audio waveform/spectrum or manually typed: never reconciled.
    AudioOrTyped,
    /// Snapped to a Stage-1 keyframe index.
    KeyframeSnapped { frame: u32 },
    /// Locked to a Stage-1 video frame index (e.g. `time/snap/start_video` / `end_video`).
    FrameLocked { frame: u32 },
}

/// Which boundary of a subtitle line was recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoundaryKind {
    Start,
    End,
}

impl BoundaryKind {
    #[must_use]
    const fn to_time_type(self) -> TimeType {
        match self {
            Self::Start => TimeType::Start,
            Self::End => TimeType::End,
        }
    }
}

/// Recorded Stage-1 boundary provenance and expected time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackedBoundary {
    pub provenance: TimingProvenance,
    pub expected_old: AssTime,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct TrackedLine {
    start: Option<TrackedBoundary>,
    end: Option<TrackedBoundary>,
}

/// Tracks lines edited while Stage-1 (packet-derived) video timing is active.
///
/// Keyed by [`ass_core::AssEvent::stable_id`] so folding, filtering, insertions, deletions,
/// and reordering never misaddress lines.
type TrackerDelta = Vec<(u64, Option<TrackedLine>, Option<TrackedLine>)>;

#[derive(Debug, Default, Clone)]
pub struct Stage1TimingTracker {
    active: bool,
    lines: BTreeMap<u64, TrackedLine>,
    undo_stack: Vec<(usize, TrackerDelta)>,
    redo_stack: Vec<(usize, TrackerDelta)>,
}

impl Stage1TimingTracker {
    /// Creates an inactive tracker.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            active: false,
            lines: BTreeMap::new(),
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
        }
    }

    /// Starts tracking Stage-1 edits (clears any stale records from an earlier video).
    pub fn begin_stage1(&mut self) {
        self.active = true;
        self.lines.clear();
        self.undo_stack.clear();
        self.redo_stack.clear();
    }

    /// Stops tracking and clears recorded entries.
    pub fn clear(&mut self) {
        self.active = false;
        self.lines.clear();
        self.undo_stack.clear();
        self.redo_stack.clear();
    }

    /// Clears recorded lines and undo/redo history (e.g. when opening a new subtitle script)
    /// while preserving whether Stage-1 video tracking is active.
    pub fn reset_lines(&mut self) {
        self.lines.clear();
        self.undo_stack.clear();
        self.redo_stack.clear();
    }

    /// Discards pending redo deltas (e.g. when a non-tracked edit cleared the document redo stack).
    pub fn clear_redo(&mut self) {
        self.redo_stack.clear();
    }

    /// Records a batch of boundary provenance updates as a single undoable step aligned
    /// with a [`DocumentController`] commit (clearing any pending redo entries).
    pub fn record_commit(&mut self, edits: &[(u64, BoundaryKind, TimingProvenance, AssTime)]) {
        let next_depth = self
            .undo_stack
            .last()
            .map_or(1, |(d, _)| d.saturating_add(1));
        self.record_commit_at_depth(next_depth, edits);
    }

    /// Records a batch of boundary provenance updates tagged with `doc_undo_depth`
    /// (`DocumentController::undo_len()` right after the commit), so intervening non-tracked
    /// commits (typing amends, style/shell edits) never desynchronise undo/redo.
    pub fn record_commit_at_depth(
        &mut self,
        doc_undo_depth: usize,
        edits: &[(u64, BoundaryKind, TimingProvenance, AssTime)],
    ) {
        if !self.active {
            return;
        }
        let mut before_map: BTreeMap<u64, Option<TrackedLine>> = BTreeMap::new();
        for &(stable_id, boundary, provenance, time) in edits {
            before_map
                .entry(stable_id)
                .or_insert_with(|| self.lines.get(&stable_id).copied());
            self.record(stable_id, boundary, provenance, time);
        }
        let mut delta = Vec::with_capacity(before_map.len());
        for (stable_id, before) in before_map {
            let after = self.lines.get(&stable_id).copied();
            if before != after {
                delta.push((stable_id, before, after));
            }
        }
        if !delta.is_empty() {
            self.undo_stack.push((doc_undo_depth, delta));
        }
        self.redo_stack.clear();
    }

    /// Reverts the most recent tracked commit.
    pub fn on_undo(&mut self) {
        if !self.active {
            return;
        }
        let Some((depth, delta)) = self.undo_stack.pop() else {
            return;
        };
        self.apply_undo_delta(&delta);
        self.redo_stack.push((depth, delta));
    }

    /// Reverts all tracked commits recorded above `new_doc_undo_depth` (mirrors
    /// `DocumentController::undo` without drifting on non-tracked text/UI commits).
    pub fn on_undo_to_depth(&mut self, new_doc_undo_depth: usize) {
        if !self.active {
            return;
        }
        while self
            .undo_stack
            .last()
            .is_some_and(|(d, _)| *d > new_doc_undo_depth)
        {
            if let Some((depth, delta)) = self.undo_stack.pop() {
                self.apply_undo_delta(&delta);
                self.redo_stack.push((depth, delta));
            }
        }
    }

    /// Re-applies the most recently undone tracked commit.
    pub fn on_redo(&mut self) {
        if !self.active {
            return;
        }
        let Some((depth, delta)) = self.redo_stack.pop() else {
            return;
        };
        self.apply_redo_delta(&delta);
        self.undo_stack.push((depth, delta));
    }

    /// Re-applies all undone tracked commits at or below `new_doc_undo_depth` (mirrors
    /// `DocumentController::redo` without drifting on non-tracked text/UI commits).
    pub fn on_redo_to_depth(&mut self, new_doc_undo_depth: usize) {
        if !self.active {
            return;
        }
        while self
            .redo_stack
            .last()
            .is_some_and(|(d, _)| *d <= new_doc_undo_depth)
        {
            if let Some((depth, delta)) = self.redo_stack.pop() {
                self.apply_redo_delta(&delta);
                self.undo_stack.push((depth, delta));
            }
        }
    }

    fn apply_undo_delta(&mut self, delta: &TrackerDelta) {
        for &(stable_id, before, _) in delta.iter().rev() {
            match before {
                Some(line) => {
                    self.lines.insert(stable_id, line);
                }
                None => {
                    self.lines.remove(&stable_id);
                }
            }
        }
    }

    fn apply_redo_delta(&mut self, delta: &TrackerDelta) {
        for &(stable_id, _, after) in delta {
            match after {
                Some(line) => {
                    self.lines.insert(stable_id, line);
                }
                None => {
                    self.lines.remove(&stable_id);
                }
            }
        }
    }

    /// Whether Stage-1 tracking is currently active.
    #[must_use]
    pub const fn is_active(&self) -> bool {
        self.active
    }

    /// Number of distinct lines currently carrying at least one tracked boundary.
    #[must_use]
    pub fn tracked_line_count(&self) -> usize {
        self.lines.len()
    }

    /// Records how `boundary` of `stable_id` was timed.
    ///
    /// Recording [`TimingProvenance::AudioOrTyped`] removes any prior keyframe-snapped or
    /// frame-locked record on that boundary so audio/typed edits are never touched.
    pub fn record(
        &mut self,
        stable_id: u64,
        boundary: BoundaryKind,
        provenance: TimingProvenance,
        time: AssTime,
    ) {
        if !self.active {
            return;
        }
        match provenance {
            TimingProvenance::AudioOrTyped => {
                if let Some(entry) = self.lines.get_mut(&stable_id) {
                    match boundary {
                        BoundaryKind::Start => entry.start = None,
                        BoundaryKind::End => entry.end = None,
                    }
                    if entry.start.is_none() && entry.end.is_none() {
                        self.lines.remove(&stable_id);
                    }
                }
            }
            TimingProvenance::KeyframeSnapped { .. } | TimingProvenance::FrameLocked { .. } => {
                let entry = self.lines.entry(stable_id).or_default();
                let rec = Some(TrackedBoundary {
                    provenance,
                    expected_old: time,
                });
                match boundary {
                    BoundaryKind::Start => entry.start = rec,
                    BoundaryKind::End => entry.end = rec,
                }
            }
        }
    }
}

/// Merged per-line reconciliation update (Start + End merged before validation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingLineUpdate {
    pub stable_id: u64,
    /// Expected Start time when `new_start.is_some()` (staleness guard).
    pub expected_start: Option<AssTime>,
    /// Expected End time when `new_end.is_some()` (staleness guard).
    pub expected_end: Option<AssTime>,
    pub new_start: Option<AssTime>,
    pub new_end: Option<AssTime>,
    /// Absolute frame shift observed for banner reporting.
    pub frame_delta: u32,
}

/// Non-blocking proposal presented to the user when Stage 2 shifts Stage-1 snapped timings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcileProposal {
    pub diff: TimelineDiffReport,
    pub updates: Vec<PendingLineUpdate>,
    pub min_frame_delta: u32,
    pub max_frame_delta: u32,
}

impl ReconcileProposal {
    /// Number of lines proposed for update.
    #[must_use]
    pub fn line_count(&self) -> usize {
        self.updates.len()
    }

    /// Formats the frame-shift range string (e.g. `"1"` or `"1-2"`).
    #[must_use]
    pub fn frame_range_label(&self) -> String {
        if self.min_frame_delta == self.max_frame_delta {
            self.min_frame_delta.to_string()
        } else {
            format!("{}-{}", self.min_frame_delta, self.max_frame_delta)
        }
    }
}

/// Result of applying a [`ReconcileProposal`] through [`DocumentController`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcileApplyResult {
    /// Number of lines updated in the single undo step.
    pub applied: usize,
    /// Number of proposed lines skipped because the user edited or deleted them first.
    pub skipped_stale: usize,
    /// Logical event indices whose timings changed (for incremental overlap/CPS refresh).
    pub affected_rows: Vec<usize>,
}

/// Plans reconciliation updates for tracked Stage-1 lines when Stage 2 (`verified`) swaps in.
///
/// Returns `None` if no tracked keyframe-snapped or frame-locked boundary moved by more than
/// [`RECONCILE_THRESHOLD_MS`] (5 ms). Never mutates `script`.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn plan_reconciliation(
    tracker: &Stage1TimingTracker,
    stage1_map: &FrameTimeMap,
    stage1_tc: &Timecodes,
    verified_map: &FrameTimeMap,
    verified_tc: &Timecodes,
    script: &ScriptFile,
) -> Option<ReconcileProposal> {
    if tracker.lines.is_empty() || verified_map.pts_ns.is_empty() {
        return None;
    }
    let has_movable = tracker.lines.values().any(|t| {
        t.start
            .is_some_and(|b| b.provenance != TimingProvenance::AudioOrTyped)
            || t.end
                .is_some_and(|b| b.provenance != TimingProvenance::AudioOrTyped)
    });
    if !has_movable {
        return None;
    }

    let diff = classify_timeline_diff(stage1_map, verified_map);
    if diff.kind == keyframes::TimelineDiffKind::ExactMatch {
        return None;
    }

    let id_to_idx = build_id_index_map_for(script, tracker.lines.keys().copied());
    let sec = script.events_section()?;
    let mut updates = Vec::new();
    let mut min_frame_delta = u32::MAX;
    let mut max_frame_delta = 0u32;

    for (&stable_id, tracked) in &tracker.lines {
        let Some(&row_idx) = id_to_idx.get(&stable_id) else {
            continue;
        };
        let Some(ev) = sec.get_event(row_idx) else {
            continue;
        };

        let mut expected_start = None;
        let mut new_start = None;
        let mut expected_end = None;
        let mut new_end = None;
        let mut line_frame_delta = 0u32;

        if let Some(sb) = tracked.start
            && ev.start() == sb.expected_old
            && let Some((target_cs, f_delta)) = compute_reconciled_boundary(
                sb.provenance,
                BoundaryKind::Start,
                stage1_map,
                stage1_tc,
                verified_map,
                verified_tc,
                &diff,
            )
        {
            expected_start = Some(sb.expected_old);
            new_start = Some(target_cs);
            line_frame_delta = line_frame_delta.max(f_delta);
        }

        if let Some(eb) = tracked.end
            && ev.end() == eb.expected_old
            && let Some((target_cs, f_delta)) = compute_reconciled_boundary(
                eb.provenance,
                BoundaryKind::End,
                stage1_map,
                stage1_tc,
                verified_map,
                verified_tc,
                &diff,
            )
        {
            expected_end = Some(eb.expected_old);
            new_end = Some(target_cs);
            line_frame_delta = line_frame_delta.max(f_delta);
        }

        if new_start.is_none() && new_end.is_none() {
            continue;
        }

        // Merge Start + End per line before validating `end >= start` after 10 ms rounding.
        let eff_start = new_start.unwrap_or_else(|| ev.start());
        let mut eff_end = new_end.unwrap_or_else(|| ev.end());
        if eff_end < eff_start {
            eff_end = eff_start;
            if new_end.is_some() {
                new_end = Some(eff_end);
            } else {
                // Start moved past untouched End: clamp End to Start too, guarded by old End.
                expected_end = Some(ev.end());
                new_end = Some(eff_end);
            }
        }

        if eff_start == ev.start() && eff_end == ev.end() {
            continue;
        }

        min_frame_delta = min_frame_delta.min(line_frame_delta);
        max_frame_delta = max_frame_delta.max(line_frame_delta);
        updates.push(PendingLineUpdate {
            stable_id,
            expected_start,
            expected_end,
            new_start,
            new_end,
            frame_delta: line_frame_delta,
        });
    }

    if updates.is_empty() {
        return None;
    }
    Some(ReconcileProposal {
        diff,
        updates,
        min_frame_delta: if min_frame_delta == u32::MAX {
            0
        } else {
            min_frame_delta
        },
        max_frame_delta,
    })
}

/// Applies `proposal` to `doc` as a **single undo step** via the existing `ass-core`
/// [`EditCommand::ModifyEventTimes`] command and its existing undo/redo stack & byte budget.
///
/// - Addresses lines by [`ass_core::AssEvent::stable_id`] (folding/filter/reorder safe).
/// - Enforces the staleness guard: skips any line whose expected old Start/End changed.
/// - Enforces `end >= start` after 10 ms centisecond rounding.
/// - Leaves untouched lines completely untouched (preserving their cached `raw_line`).
/// - Returns `affected_rows` so callers can refresh overlap/CPS incrementally.
///
/// # Errors
/// Returns [`DocumentError`] if the underlying document commit fails.
pub fn apply_reconciliation(
    doc: &mut DocumentController,
    proposal: &ReconcileProposal,
) -> Result<ReconcileApplyResult, DocumentError> {
    if proposal.updates.is_empty() {
        return Ok(ReconcileApplyResult {
            applied: 0,
            skipped_stale: 0,
            affected_rows: Vec::new(),
        });
    }
    let id_to_idx =
        build_id_index_map_for(doc.script(), proposal.updates.iter().map(|u| u.stable_id));
    let mut changes = Vec::with_capacity(proposal.updates.len());
    let mut affected_rows = Vec::with_capacity(proposal.updates.len());
    let mut skipped_stale = 0usize;

    if let Some(sec) = doc.script().events_section() {
        for upd in &proposal.updates {
            let Some(&row_idx) = id_to_idx.get(&upd.stable_id) else {
                skipped_stale += 1;
                continue;
            };
            let Some(ev) = sec.get_event(row_idx) else {
                skipped_stale += 1;
                continue;
            };

            let start_stale = upd.expected_start.is_some_and(|exp| ev.start() != exp);
            let end_stale = upd.expected_end.is_some_and(|exp| ev.end() != exp);
            if start_stale || end_stale {
                skipped_stale += 1;
                continue;
            }

            let after_start = upd.new_start.unwrap_or_else(|| ev.start());
            let mut after_end = upd.new_end.unwrap_or_else(|| ev.end());
            if after_end < after_start {
                after_end = after_start;
            }
            if after_start == ev.start() && after_end == ev.end() {
                continue;
            }

            changes.push(EventTimeChange {
                index: row_idx,
                before_start: ev.start(),
                before_end: ev.end(),
                after_start,
                after_end,
            });
            affected_rows.push(row_idx);
        }
    }

    if changes.is_empty() {
        return Ok(ReconcileApplyResult {
            applied: 0,
            skipped_stale,
            affected_rows,
        });
    }

    let applied = changes.len();
    doc.commit(
        "Reconcile video timings",
        EditCommand::ModifyEventTimes(changes),
        CommitType::TIMES,
    )?;

    Ok(ReconcileApplyResult {
        applied,
        skipped_stale,
        affected_rows,
    })
}

fn build_id_index_map_for(
    script: &ScriptFile,
    target_ids: impl IntoIterator<Item = u64>,
) -> HashMap<u64, usize> {
    let Some(sec) = script.events_section() else {
        return HashMap::new();
    };
    let mut map: HashMap<u64, usize> = target_ids.into_iter().map(|id| (id, usize::MAX)).collect();
    if map.is_empty() {
        return map;
    }
    let mut remaining = map.len();
    for (idx, ev) in sec.events().enumerate() {
        if let Some(slot) = map.get_mut(&ev.stable_id())
            && *slot == usize::MAX
        {
            *slot = idx;
            remaining -= 1;
            if remaining == 0 {
                break;
            }
        }
    }
    map.retain(|_, idx| *idx != usize::MAX);
    map
}

fn compute_reconciled_boundary(
    provenance: TimingProvenance,
    boundary: BoundaryKind,
    stage1_map: &FrameTimeMap,
    stage1_tc: &Timecodes,
    verified_map: &FrameTimeMap,
    verified_tc: &Timecodes,
    diff: &TimelineDiffReport,
) -> Option<(AssTime, u32)> {
    let time_type = boundary.to_time_type();
    let max_v = u32::try_from(verified_map.pts_ns.len().saturating_sub(1)).unwrap_or(0);

    let (old_frame, new_frame) = match provenance {
        TimingProvenance::AudioOrTyped => return None,
        TimingProvenance::KeyframeSnapped { frame } => {
            let vf = resolve_verified_keyframe(frame, stage1_map, verified_map, diff).min(max_v);
            (frame, vf)
        }
        TimingProvenance::FrameLocked { frame } => {
            let vf = resolve_verified_frame(frame, stage1_map, verified_map, diff).min(max_v);
            (frame, vf)
        }
    };

    let old_ms = stage1_tc.frame_to_time_ms(old_frame, time_type);
    let new_ms = verified_tc.frame_to_time_ms(new_frame, time_type);
    if (new_ms - old_ms).abs() <= RECONCILE_THRESHOLD_MS {
        return None;
    }

    let target_cs = verified_tc.frame_to_time_cs(new_frame, time_type);
    let prev_cs = stage1_tc.frame_to_time_cs(old_frame, time_type);
    if target_cs == prev_cs {
        return None;
    }

    let frame_delta = if new_frame == old_frame {
        let step_ms = (verified_tc.frame_to_time_ms(new_frame.saturating_add(1), TimeType::Exact)
            - verified_tc.frame_to_time_ms(new_frame, TimeType::Exact))
        .abs();
        if step_ms > 0 {
            let shift_ms = (new_ms - old_ms).abs();
            u32::try_from((shift_ms + step_ms / 2) / step_ms)
                .unwrap_or(u32::MAX)
                .max(1)
        } else {
            1
        }
    } else {
        new_frame.abs_diff(old_frame)
    };
    Some((AssTime::from_cs(target_cs), frame_delta))
}

fn resolve_verified_keyframe(
    stage1_frame: u32,
    stage1_map: &FrameTimeMap,
    verified_map: &FrameTimeMap,
    diff: &TimelineDiffReport,
) -> u32 {
    let s1_idx = stage1_frame as usize;
    // If both maps have the same keyframe count, match by keyframe ordinal directly.
    if !stage1_map.keyframes.is_empty()
        && stage1_map.keyframes.len() == verified_map.keyframes.len()
        && let Ok(kf_ord) = stage1_map.keyframes.binary_search(&s1_idx)
        && let Some(&vf) = verified_map.keyframes.get(kf_ord)
    {
        return u32::try_from(vf).unwrap_or(u32::MAX);
    }

    // Otherwise find the verified keyframe closest to `stage1_pts + median_delta_ns`.
    if !verified_map.keyframes.is_empty()
        && let Some(&s1_pts) = stage1_map.pts_ns.get(s1_idx)
        && s1_pts != i64::MIN
    {
        let target_pts = s1_pts.saturating_add(diff.median_delta_ns);
        let mut best_kf = verified_map.keyframes[0];
        let mut best_dist = i64::MAX;
        for &kf in &verified_map.keyframes {
            if let Some(&vp) = verified_map.pts_ns.get(kf)
                && vp != i64::MIN
            {
                let d = vp.saturating_sub(target_pts).saturating_abs();
                if d < best_dist {
                    best_dist = d;
                    best_kf = kf;
                }
            }
        }
        return u32::try_from(best_kf).unwrap_or(u32::MAX);
    }

    resolve_verified_frame(stage1_frame, stage1_map, verified_map, diff)
}

fn resolve_verified_frame(
    stage1_frame: u32,
    stage1_map: &FrameTimeMap,
    verified_map: &FrameTimeMap,
    diff: &TimelineDiffReport,
) -> u32 {
    match diff.kind {
        keyframes::TimelineDiffKind::RffExpansion { .. } => {
            if let Some(&s1_pts) = stage1_map.pts_ns.get(stage1_frame as usize)
                && s1_pts != i64::MIN
                && !verified_map.pts_ns.is_empty()
            {
                let last = verified_map.pts_ns.len() - 1;
                let pos = verified_map.pts_ns.partition_point(|&p| p < s1_pts);
                let idx = if pos == 0 {
                    0
                } else if pos > last {
                    last
                } else {
                    let prev = verified_map.pts_ns[pos - 1];
                    let next = verified_map.pts_ns[pos];
                    if prev != i64::MIN
                        && s1_pts.saturating_sub(prev) <= next.saturating_sub(s1_pts)
                    {
                        pos - 1
                    } else {
                        pos
                    }
                };
                return u32::try_from(idx).unwrap_or(u32::MAX);
            }
            stage1_frame
        }
        keyframes::TimelineDiffKind::ExactMatch
        | keyframes::TimelineDiffKind::GlobalOffset { .. }
        | keyframes::TimelineDiffKind::LocalVfrDrift { .. } => stage1_frame,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ass_core::{AssEvent, parse_ass};
    use keyframes::TimelineDiffKind;
    use std::fmt::Write as _;

    const FRAME_23976_NS: i64 = 41_708_333;
    const FRAME_2997_NS: i64 = 33_366_667;

    fn cfr_map(frames: usize, step_ns: i64, start_ns: i64, key_step: usize) -> FrameTimeMap {
        FrameTimeMap {
            pts_ns: (0..frames)
                .map(|i| start_ns + i64::try_from(i).expect("i") * step_ns)
                .collect(),
            keyframes: (0..frames).step_by(key_step.max(1)).collect(),
            duration_ns: i64::try_from(frames).expect("frames") * step_ns,
        }
    }

    fn vfr_from_map(map: &FrameTimeMap) -> Timecodes {
        let ms: Vec<i64> = map
            .pts_ns
            .iter()
            .map(|&ns| (ns + 500_000) / 1_000_000)
            .collect();
        Timecodes::from_vfr_ms(ms).expect("vfr")
    }

    fn parsed_script_with_lines(times: &[(u32, u32)]) -> ScriptFile {
        let mut raw = String::from(
            "[Script Info]\r\nScriptType: v4.00+\r\n\r\n\
             [V4+ Styles]\r\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, \
             OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, \
             Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, \
             MarginV, Encoding\r\n\
             Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,\
             100,100,0,0,1,2,2,2,10,10,10,1\r\n\r\n\
             [Events]\r\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, \
             Effect, Text\r\n",
        );
        for (i, &(s_cs, e_cs)) in times.iter().enumerate() {
            let s = AssTime::from_cs(s_cs);
            let e = AssTime::from_cs(e_cs);
            let _ = write!(
                raw,
                "Dialogue: 0,{s},{e},Default,,0000,0000,0000,,Line {i}\r\n"
            );
        }
        parse_ass(&raw).value
    }

    #[test]
    fn exact_match_produces_no_proposal() {
        let s1 = cfr_map(200, FRAME_23976_NS, 0, 24);
        let tc1 = vfr_from_map(&s1);
        let t_start = AssTime::from_cs(tc1.frame_to_time_cs(24, TimeType::Start));
        let t_end = AssTime::from_cs(tc1.frame_to_time_cs(48, TimeType::End));
        let script = parsed_script_with_lines(&[(t_start.as_cs(), t_end.as_cs())]);
        let id0 = script.events().next().expect("ev").stable_id();

        let mut tracker = Stage1TimingTracker::new();
        tracker.begin_stage1();
        tracker.record(
            id0,
            BoundaryKind::Start,
            TimingProvenance::KeyframeSnapped { frame: 24 },
            t_start,
        );
        assert!(plan_reconciliation(&tracker, &s1, &tc1, &s1, &tc1, &script).is_none());
    }

    #[test]
    fn global_offset_reconciles_snapped_only_preserves_audio_and_raw_lines() {
        let s1 = cfr_map(240, FRAME_23976_NS, 0, 24);
        let s2 = cfr_map(240, FRAME_23976_NS, 83_416_666, 24); // +2 frames global offset
        let tc1 = vfr_from_map(&s1);
        let tc2 = vfr_from_map(&s2);

        let l0_s = AssTime::from_cs(tc1.frame_to_time_cs(24, TimeType::Start));
        let l0_e = AssTime::from_cs(tc1.frame_to_time_cs(48, TimeType::End));
        let l1_s = AssTime::from_cs(tc1.frame_to_time_cs(72, TimeType::Start));
        let l1_e = AssTime::from_cs(tc1.frame_to_time_cs(96, TimeType::End));
        let script = parsed_script_with_lines(&[
            (l0_s.as_cs(), l0_e.as_cs()),
            (l1_s.as_cs(), l1_e.as_cs()),
            (500, 600), // untouched line
        ]);
        let ids: Vec<u64> = script.events().map(AssEvent::stable_id).collect();
        let mut doc = DocumentController::new(script);

        let mut tracker = Stage1TimingTracker::new();
        tracker.begin_stage1();
        // Line 0: Start & End snapped to keyframes.
        tracker.record(
            ids[0],
            BoundaryKind::Start,
            TimingProvenance::KeyframeSnapped { frame: 24 },
            l0_s,
        );
        tracker.record(
            ids[0],
            BoundaryKind::End,
            TimingProvenance::KeyframeSnapped { frame: 48 },
            l0_e,
        );
        // Line 1: Snapped first, then overwritten by audio timing -> must NEVER be touched.
        tracker.record(
            ids[1],
            BoundaryKind::Start,
            TimingProvenance::KeyframeSnapped { frame: 72 },
            l1_s,
        );
        tracker.record(
            ids[1],
            BoundaryKind::Start,
            TimingProvenance::AudioOrTyped,
            l1_s,
        );

        let proposal =
            plan_reconciliation(&tracker, &s1, &tc1, &s2, &tc2, doc.script()).expect("proposal");
        assert!(matches!(
            proposal.diff.kind,
            TimelineDiffKind::GlobalOffset { .. }
        ));
        assert_eq!(proposal.updates.len(), 1);
        assert_eq!(proposal.updates[0].stable_id, ids[0]);

        let res = apply_reconciliation(&mut doc, &proposal).expect("apply");
        assert_eq!(res.applied, 1);
        assert_eq!(res.skipped_stale, 0);
        assert_eq!(res.affected_rows, vec![0]);

        // Only touched line 0 had raw_line invalidated; lines 1 & 2 remain lossless.
        let sec = doc.script().events_section().expect("events");
        assert!(!sec.get_event(0).expect("e0").has_cached_raw_line());
        assert!(sec.get_event(1).expect("e1").has_cached_raw_line());
        assert!(sec.get_event(2).expect("e2").has_cached_raw_line());
        assert_eq!(
            sec.get_event(0).expect("e0").start(),
            AssTime::from_cs(tc2.frame_to_time_cs(24, TimeType::Start))
        );
        assert_eq!(
            sec.get_event(0).expect("e0").end(),
            AssTime::from_cs(tc2.frame_to_time_cs(48, TimeType::End))
        );
        assert_eq!(sec.get_event(1).expect("e1").start(), l1_s);
    }

    #[test]
    fn local_vfr_drift_and_rff_expansion_reconcile_correctly() {
        // Local VFR drift in second half.
        let s1 = cfr_map(200, FRAME_23976_NS, 0, 24);
        let mut s2 = s1.clone();
        for (i, p) in s2.pts_ns.iter_mut().enumerate().skip(100) {
            *p += i64::try_from(i - 100).expect("delta") * 3_000_000;
        }
        let tc1 = vfr_from_map(&s1);
        let tc2 = vfr_from_map(&s2);
        let l0_s = AssTime::from_cs(tc1.frame_to_time_cs(144, TimeType::Start));
        let l0_e = AssTime::from_cs(tc1.frame_to_time_cs(168, TimeType::End));
        let script = parsed_script_with_lines(&[(l0_s.as_cs(), l0_e.as_cs())]);
        let id0 = script.events().next().expect("ev").stable_id();
        let mut tracker = Stage1TimingTracker::new();
        tracker.begin_stage1();
        tracker.record(
            id0,
            BoundaryKind::Start,
            TimingProvenance::FrameLocked { frame: 144 },
            l0_s,
        );
        let prop = plan_reconciliation(&tracker, &s1, &tc1, &s2, &tc2, &script).expect("vfr prop");
        assert!(matches!(
            prop.diff.kind,
            TimelineDiffKind::LocalVfrDrift { .. }
        ));
        assert_eq!(
            prop.updates[0].new_start,
            Some(AssTime::from_cs(tc2.frame_to_time_cs(144, TimeType::Start)))
        );

        // RFF expansion: 240 frames @23.976 -> 300 frames @29.97, keyframe #2 moves from 48 to 61 (+33 ms).
        let r1 = cfr_map(240, FRAME_23976_NS, 0, 24);
        let mut r2 = cfr_map(300, FRAME_2997_NS, 0, 30);
        r2.keyframes[2] = 61; // shifted by 1 frame (33 ms)
        let rtc1 = vfr_from_map(&r1);
        let rtc2 = vfr_from_map(&r2);
        let rs = AssTime::from_cs(rtc1.frame_to_time_cs(48, TimeType::Start));
        let re = AssTime::from_cs(rtc1.frame_to_time_cs(72, TimeType::End));
        let rscript = parsed_script_with_lines(&[(rs.as_cs(), re.as_cs())]);
        let rid = rscript.events().next().expect("ev").stable_id();
        let mut rtracker = Stage1TimingTracker::new();
        rtracker.begin_stage1();
        rtracker.record(
            rid,
            BoundaryKind::Start,
            TimingProvenance::KeyframeSnapped { frame: 48 },
            rs,
        );
        let rprop =
            plan_reconciliation(&rtracker, &r1, &rtc1, &r2, &rtc2, &rscript).expect("rff prop");
        assert!(matches!(
            rprop.diff.kind,
            TimelineDiffKind::RffExpansion { .. }
        ));
        assert_eq!(
            rprop.updates[0].new_start,
            Some(AssTime::from_cs(rtc2.frame_to_time_cs(61, TimeType::Start)))
        );
    }

    #[test]
    fn staleness_guard_reordering_end_ge_start_and_undo_redo_stack() {
        let s1 = cfr_map(200, FRAME_23976_NS, 0, 24);
        let s2 = cfr_map(200, FRAME_23976_NS, 125_125_000, 24); // +3 frames (+125 ms)
        let tc1 = vfr_from_map(&s1);
        let tc2 = vfr_from_map(&s2);

        let l0_s = AssTime::from_cs(tc1.frame_to_time_cs(24, TimeType::Start));
        let l0_e = AssTime::from_cs(tc1.frame_to_time_cs(25, TimeType::End)); // very short line
        let l1_s = AssTime::from_cs(tc1.frame_to_time_cs(48, TimeType::Start));
        let l1_e = AssTime::from_cs(tc1.frame_to_time_cs(72, TimeType::End));
        let script =
            parsed_script_with_lines(&[(l0_s.as_cs(), l0_e.as_cs()), (l1_s.as_cs(), l1_e.as_cs())]);
        let ids: Vec<u64> = script.events().map(AssEvent::stable_id).collect();
        let mut doc = DocumentController::new(script);

        let mut tracker = Stage1TimingTracker::new();
        tracker.begin_stage1();
        // Line 0: only Start is tracked; moving Start +125 ms passes End -> must clamp End >= Start.
        tracker.record(
            ids[0],
            BoundaryKind::Start,
            TimingProvenance::KeyframeSnapped { frame: 24 },
            l0_s,
        );
        // Line 1: Start tracked, but user will edit Line 1 before clicking Update -> must be skipped.
        tracker.record(
            ids[1],
            BoundaryKind::Start,
            TimingProvenance::KeyframeSnapped { frame: 48 },
            l1_s,
        );

        let proposal =
            plan_reconciliation(&tracker, &s1, &tc1, &s2, &tc2, doc.script()).expect("proposal");
        assert_eq!(proposal.updates.len(), 2);

        // User reorders lines (0 <-> 1) and edits Line 1's start before clicking Update.
        doc.commit(
            "reorder",
            EditCommand::PermuteEvents(vec![1, 0]),
            CommitType::ORDER,
        )
        .expect("reorder");
        let user_edit_time = AssTime::from_cs(l1_s.as_cs() + 50);
        doc.commit(
            "user edit line 1",
            EditCommand::ModifyEventTimes(vec![EventTimeChange {
                index: 0, // Line 1 is now at index 0!
                before_start: l1_s,
                before_end: l1_e,
                after_start: user_edit_time,
                after_end: l1_e,
            }]),
            CommitType::TIMES,
        )
        .expect("user edit");

        // Apply reconciliation: Line 1 is skipped (stale), Line 0 (now at index 1!) is updated.
        let res = apply_reconciliation(&mut doc, &proposal).expect("apply");
        assert_eq!(res.applied, 1);
        assert_eq!(res.skipped_stale, 1);
        assert_eq!(res.affected_rows, vec![1]);

        let sec = doc.script().events_section().expect("sec");
        assert_eq!(sec.get_event(0).expect("e0").start(), user_edit_time);
        let e1 = sec.get_event(1).expect("e1");
        assert!(e1.end() >= e1.start());
        assert_eq!(
            e1.start(),
            AssTime::from_cs(tc2.frame_to_time_cs(24, TimeType::Start))
        );

        // Undo reconciliation, then undo user edit, then redo once (Ctrl+Y):
        // the reconciliation step must STILL be on the redo stack!
        assert!(doc.undo().expect("undo 1").is_some());
        assert!(doc.undo().expect("undo 2").is_some());
        assert!(doc.redo().expect("redo 1").is_some());
        assert!(
            doc.can_redo(),
            "remaining redo step must be preserved after Ctrl+Y"
        );
        assert!(doc.redo().expect("redo 2").is_some());
        assert_eq!(
            doc.script()
                .events_section()
                .expect("sec")
                .get_event(1)
                .expect("e1")
                .start(),
            AssTime::from_cs(tc2.frame_to_time_cs(24, TimeType::Start))
        );
    }

    #[test]
    fn global_offset_reports_true_frame_delta_and_rff_picks_nearest_frame() {
        // +3 frame global offset must report 3 frames, not 1.
        let s1 = cfr_map(200, FRAME_23976_NS, 0, 24);
        let s2 = cfr_map(200, FRAME_23976_NS, 3 * FRAME_23976_NS, 24);
        let tc1 = vfr_from_map(&s1);
        let tc2 = vfr_from_map(&s2);
        let s_t = AssTime::from_cs(tc1.frame_to_time_cs(24, TimeType::Start));
        let e_t = AssTime::from_cs(tc1.frame_to_time_cs(48, TimeType::End));
        let script = parsed_script_with_lines(&[(s_t.as_cs(), e_t.as_cs())]);
        let id0 = script.events().next().expect("ev").stable_id();
        let mut tracker = Stage1TimingTracker::new();
        tracker.begin_stage1();
        tracker.record(
            id0,
            BoundaryKind::Start,
            TimingProvenance::KeyframeSnapped { frame: 24 },
            s_t,
        );
        let prop = plan_reconciliation(&tracker, &s1, &tc1, &s2, &tc2, &script).expect("prop");
        assert_eq!(prop.min_frame_delta, 3);
        assert_eq!(prop.max_frame_delta, 3);
        assert_eq!(prop.frame_range_label(), "3");

        // RFF expansion: stage1 frame 10 is at 417.083 ms; verified frame 12 is at 400.4 ms
        // (16.7 ms earlier) while frame 13 is at 433.767 ms (16.7 ms later). Shift verified
        // by -10 ms so frame 13 is 6.7 ms away and frame 12 is 26.7 ms away -> wait:
        // shift verified by +15 ms so frame 12 is at 415.4 ms (1.7 ms away) and frame 13 is
        // at 448.8 ms (31.7 ms away). Ceiling would pick 13, nearest must pick 12!
        let r1 = cfr_map(240, FRAME_23976_NS, 0, 24);
        let r2 = cfr_map(300, FRAME_2997_NS, 15_000_000, 30);
        let diff = classify_timeline_diff(&r1, &r2);
        assert!(matches!(diff.kind, TimelineDiffKind::RffExpansion { .. }));
        let resolved = resolve_verified_frame(10, &r1, &r2, &diff);
        assert_eq!(resolved, 12);
    }

    #[test]
    fn plan_and_apply_on_200k_script_with_few_tracked_lines() {
        let mut script = ScriptFile::new_default();
        {
            let sec = script.ensure_events_section_mut();
            for i in 0..200_000u32 {
                let s = i.saturating_mul(10);
                sec.push_event(ass_core::AssEvent::dialogue(
                    AssTime::from_cs(s),
                    AssTime::from_cs(s + 50),
                    "Line",
                ));
            }
        }
        let s1 = cfr_map(500, FRAME_23976_NS, 0, 24);
        let s2_exact = s1.clone();
        let s2_shift = cfr_map(500, FRAME_23976_NS, FRAME_23976_NS, 24);
        let tc1 = vfr_from_map(&s1);
        let tc2_shift = vfr_from_map(&s2_shift);

        let tracked_rows = [5usize, 100, 250];
        let mut tracker = Stage1TimingTracker::new();
        tracker.begin_stage1();
        // Set exact stage-1 snapped times on the 3 tracked rows.
        let mut tracked_ids = Vec::new();
        for &row in &tracked_rows {
            let f = u32::try_from(row).expect("f");
            let old_s = AssTime::from_cs(tc1.frame_to_time_cs(f, TimeType::Start));
            let old_e = AssTime::from_cs(tc1.frame_to_time_cs(f + 12, TimeType::End));
            let ev = script
                .events_section_mut()
                .expect("sec")
                .get_event_mut(row)
                .expect("ev");
            ev.set_start(old_s);
            ev.set_end(old_e);
            let id = ev.stable_id();
            tracked_ids.push(id);
            tracker.record(
                id,
                BoundaryKind::Start,
                TimingProvenance::FrameLocked { frame: f },
                old_s,
            );
        }

        // AudioOrTyped-only tracker must exit early with None even on shifted timelines.
        let mut audio_only = Stage1TimingTracker::new();
        audio_only.begin_stage1();
        audio_only.record(
            tracked_ids[0],
            BoundaryKind::Start,
            TimingProvenance::AudioOrTyped,
            AssTime::ZERO,
        );
        assert!(
            plan_reconciliation(&audio_only, &s1, &tc1, &s2_shift, &tc2_shift, &script).is_none()
        );

        // ExactMatch must return None without scanning/building the 200k map.
        let t0 = std::time::Instant::now();
        assert!(plan_reconciliation(&tracker, &s1, &tc1, &s2_exact, &tc1, &script).is_none());
        let exact_us = t0.elapsed().as_micros();

        // Shifted timeline: plan + apply for 3 tracked lines on 200k-line script.
        let t1 = std::time::Instant::now();
        let proposal =
            plan_reconciliation(&tracker, &s1, &tc1, &s2_shift, &tc2_shift, &script).expect("prop");
        let plan_us = t1.elapsed().as_micros();
        assert_eq!(proposal.line_count(), 3);

        let mut doc = DocumentController::new(script);
        let t2 = std::time::Instant::now();
        let applied = apply_reconciliation(&mut doc, &proposal).expect("apply");
        let apply_us = t2.elapsed().as_micros();
        assert_eq!(applied.applied, 3);
        eprintln!("200k_reconcile: exact={exact_us}us plan={plan_us}us apply={apply_us}us");
    }
}
