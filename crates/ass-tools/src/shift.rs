//! Shift Times tool matching Aegisub 3.5.1 `Timing -> Shift Times` semantics.
//!
//! Reference behaviour (Aegisub 3.5.1 manual — Shift Times):
//! - Shifts by centisecond time delta or by video frame count using a sorted frame-time table.
//! - Direction: Forward (`+`) or Backward (`-`), saturating at `0:00:00.00` (never negative).
//! - Affects: All rows, Selected rows, or Selection onward (from the smallest selected index).
//! - Times: Start only, End only, or Both Start and End.

use crate::ToolsError;
use ass_core::{AssEvent, AssTime, EditCommand, EventEntry, EventTimeChange, ScriptFile};
use std::borrow::Cow;
use std::collections::BTreeSet;

/// Amount to shift timestamps by.
#[derive(Debug, Clone, Copy)]
pub enum ShiftAmount<'a> {
    /// Shift by an exact centisecond duration.
    TimeCs(u32),
    /// Shift by `frames` video frames using a sorted slice of frame start times (in centiseconds).
    Frames {
        frames: u32,
        frame_times_cs: &'a [u32],
    },
}

/// Shift direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShiftDirection {
    Forward,
    Backward,
}

/// Which timestamp fields of each affected event to shift.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShiftTarget {
    Start,
    End,
    Both,
}

/// Which lines in the script to shift.
#[derive(Debug, Clone, Copy)]
pub enum ShiftAffect<'a> {
    All,
    Selected(&'a BTreeSet<usize>),
    SelectionOnward(usize),
}

/// Separate sorted centisecond frame-boundary tables for event start and end endpoints.
///
/// Matches Aegisub `TimeType::Start` (frame start midpoints) for `start_cs` and
/// `TimeType::End` (frame end midpoints) for `end_cs`, so 1-frame signs preserve positive
/// duration across frame snaps and shifts.
#[derive(Debug, Clone, Copy)]
pub struct FrameTimeBounds<'a> {
    /// Sorted frame start times in centiseconds (e.g. `TimeType::Start`).
    pub start_cs: &'a [u32],
    /// Sorted frame end times in centiseconds (e.g. `TimeType::End`).
    pub end_cs: &'a [u32],
}

/// Configuration for [`shift_times`].
#[derive(Debug, Clone, Copy)]
pub struct ShiftOptions<'a> {
    pub amount: ShiftAmount<'a>,
    pub direction: ShiftDirection,
    pub target: ShiftTarget,
    pub affect: ShiftAffect<'a>,
}

#[derive(Debug, Clone, Copy)]
struct ExtrapolationRate {
    last_idx: usize,
    last_cs: u32,
    span_cs: u64,
    intervals: u64,
}

impl ExtrapolationRate {
    #[inline]
    fn from_table(table_cs: &[u32]) -> Self {
        let last_idx = table_cs.len() - 1;
        let first_cs = table_cs[0];
        let last_cs = table_cs[last_idx];
        let (span_cs, intervals) = if last_idx > 0 && last_cs > first_cs {
            (u64::from(last_cs - first_cs), last_idx as u64)
        } else {
            // Undefined average frame duration (single entry or all equal): 24000/1001 fps fallback.
            (1_001, 240)
        };
        Self {
            last_idx,
            last_cs,
            span_cs,
            intervals,
        }
    }

    #[inline]
    fn nearest_extra_frame(&self, time_cs: u32, is_end: bool) -> usize {
        let extra_cs = u64::from(time_cs - self.last_cs);
        let k = if extra_cs <= 100_000_000
            && self.intervals <= 10_000_000
            && self.span_cs <= 100_000_000
        {
            let num = 2 * extra_cs * self.intervals + self.span_cs - u64::from(is_end);
            let den = 2 * self.span_cs;
            num / den
        } else {
            let span = u128::from(self.span_cs);
            let num =
                2 * u128::from(extra_cs) * u128::from(self.intervals) + span - u128::from(is_end);
            let den = 2 * span;
            u64::try_from(num / den).unwrap_or(u64::MAX)
        };
        self.last_idx
            .saturating_add(usize::try_from(k).unwrap_or(usize::MAX))
    }

    #[inline]
    fn frame_to_cs(&self, table_cs: &[u32], frame_idx: usize) -> u32 {
        if let Some(&cs) = table_cs.get(frame_idx) {
            return cs;
        }
        let extra_frames = (frame_idx - self.last_idx) as u64;
        let extra_cs = if extra_frames <= 100_000_000
            && self.span_cs <= 100_000_000
            && self.intervals <= 10_000_000
        {
            (extra_frames * self.span_cs + self.intervals / 2) / self.intervals
        } else {
            let iv = u128::from(self.intervals);
            let v = (u128::from(extra_frames) * u128::from(self.span_cs) + iv / 2) / iv;
            u64::try_from(v).unwrap_or(u64::MAX)
        };
        self.last_cs
            .saturating_add(u32::try_from(extra_cs).unwrap_or(u32::MAX))
    }
}

#[derive(Debug, Clone, Copy)]
enum ResolvedShift<'a> {
    TimeCs(u32),
    Frames {
        frames: u32,
        start_cs: &'a [u32],
        start_rate: ExtrapolationRate,
        end_cs: &'a [u32],
        end_rate: ExtrapolationRate,
        preserve_positive_duration: bool,
    },
    Timecodes {
        frames: u32,
        timecodes: &'a keyframes::Timecodes,
        bounds_cache: Option<FrameTimeBounds<'a>>,
    },
}

fn ensure_sorted_cs(slice: &[u32]) -> Cow<'_, [u32]> {
    if slice.windows(2).all(|w| w[0] <= w[1]) {
        Cow::Borrowed(slice)
    } else {
        let mut v = slice.to_vec();
        v.sort_unstable();
        Cow::Owned(v)
    }
}

/// Builds an atomic [`EditCommand::ModifyEventTimes`] shifting timestamps according to `opts`.
///
/// # Errors
/// Returns [`ToolsError`] if shifting by frame fails without valid timecodes.
pub fn shift_times(script: &ScriptFile, opts: ShiftOptions<'_>) -> Result<EditCommand, ToolsError> {
    let sorted_frames: Option<Cow<'_, [u32]>> = match opts.amount {
        ShiftAmount::Frames {
            frame_times_cs: [], ..
        } => {
            return Err(ToolsError::EmptyFrameTable);
        }
        ShiftAmount::Frames { frames: 0, .. } | ShiftAmount::TimeCs(0) => {
            return Ok(EditCommand::ModifyEventTimes(Vec::new()));
        }
        ShiftAmount::Frames { frame_times_cs, .. } => Some(ensure_sorted_cs(frame_times_cs)),
        ShiftAmount::TimeCs(_) => None,
    };

    let mode = match (opts.amount, sorted_frames.as_deref()) {
        (ShiftAmount::Frames { frames, .. }, Some(table)) => {
            let rate = ExtrapolationRate::from_table(table);
            ResolvedShift::Frames {
                frames,
                start_cs: table,
                start_rate: rate,
                end_cs: table,
                end_rate: rate,
                preserve_positive_duration: false,
            }
        }
        (ShiftAmount::TimeCs(cs), _) => ResolvedShift::TimeCs(cs),
        (ShiftAmount::Frames { .. }, None) => unreachable!("frame table always present"),
    };

    Ok(run_shift(script, opts, mode))
}

/// Builds an atomic [`EditCommand::ModifyEventTimes`] snapping and shifting `Start` against
/// `bounds.start_cs` and `End` against `bounds.end_cs`.
///
/// Unlike single-table [`shift_times`], frame shifts of `0` frames snap endpoints to the nearest
/// `start_cs`/`end_cs` boundaries instead of returning early, and 1-frame positive-duration events
/// keep non-zero duration across `0`-frame snaps and frame shifts. When `opts.amount` is
/// [`ShiftAmount::TimeCs`], this behaves identically to [`shift_times`].
///
/// # Errors
/// Returns [`ToolsError::EmptyFrameTable`] if shifting by frames and either slice in `bounds` is
/// empty.
pub fn shift_times_with_frame_bounds(
    script: &ScriptFile,
    opts: ShiftOptions<'_>,
    bounds: FrameTimeBounds<'_>,
) -> Result<EditCommand, ToolsError> {
    let frames = match opts.amount {
        ShiftAmount::TimeCs(_) => return shift_times(script, opts),
        ShiftAmount::Frames { frames, .. } => frames,
    };

    if bounds.start_cs.is_empty() || bounds.end_cs.is_empty() {
        return Err(ToolsError::EmptyFrameTable);
    }

    let sorted_start = ensure_sorted_cs(bounds.start_cs);
    let sorted_end = ensure_sorted_cs(bounds.end_cs);
    let start_slice = sorted_start.as_ref();
    let end_slice = sorted_end.as_ref();

    let mode = ResolvedShift::Frames {
        frames,
        start_cs: start_slice,
        start_rate: ExtrapolationRate::from_table(start_slice),
        end_cs: end_slice,
        end_rate: ExtrapolationRate::from_table(end_slice),
        preserve_positive_duration: true,
    };

    Ok(run_shift(script, opts, mode))
}

/// Builds an atomic [`EditCommand::ModifyEventTimes`] shifting by frames against `timecodes`,
/// using `bounds_cache` for `O(1)` in-bounds centisecond lookups and falling back to
/// `timecodes` extrapolation without clamping when lines start, end, or shift past the cached
/// frame range.
///
/// Preserves Aegisub `TimeType::Start` / `TimeType::End` midpoint semantics so 1-frame signs at
/// 23.976 fps keep positive duration (`end >= start`). When `opts.amount` is [`ShiftAmount::TimeCs`],
/// behaves identically to [`shift_times`].
///
/// # Errors
/// Returns [`ToolsError`] if time-based shifting fails.
pub fn shift_times_with_timecodes(
    script: &ScriptFile,
    opts: ShiftOptions<'_>,
    timecodes: &keyframes::Timecodes,
    bounds_cache: Option<FrameTimeBounds<'_>>,
) -> Result<EditCommand, ToolsError> {
    let frames = match opts.amount {
        ShiftAmount::TimeCs(_) => return shift_times(script, opts),
        ShiftAmount::Frames { frames, .. } => frames,
    };

    let mode = ResolvedShift::Timecodes {
        frames,
        timecodes,
        bounds_cache,
    };

    Ok(run_shift(script, opts, mode))
}

#[allow(clippy::too_many_lines)]
fn run_shift(script: &ScriptFile, opts: ShiftOptions<'_>, mode: ResolvedShift<'_>) -> EditCommand {
    let Some(events_sec) = script.events_section() else {
        return EditCommand::ModifyEventTimes(Vec::new());
    };

    let event_count = events_sec.event_count();
    let mut changes = Vec::with_capacity(match opts.affect {
        ShiftAffect::All => event_count,
        ShiftAffect::Selected(sel) => sel.len(),
        ShiftAffect::SelectionOnward(first) => event_count.saturating_sub(first),
    });

    // Hot path: uniform TimeCs shift on Both endpoints across All events (hoists all option
    // branches out of the per-event loop).
    if let (ResolvedShift::TimeCs(cs), ShiftTarget::Both, ShiftAffect::All) =
        (mode, opts.target, opts.affect)
    {
        let entries = events_sec.entries();
        let all_events_only = entries.len() == event_count;
        match opts.direction {
            ShiftDirection::Forward => {
                if all_events_only {
                    for (idx, entry) in entries.iter().enumerate() {
                        if let EventEntry::Event(ev) = entry {
                            push_uniform_forward(idx, ev, cs, &mut changes);
                        }
                    }
                } else {
                    for (idx, ev) in events_sec.events().enumerate() {
                        push_uniform_forward(idx, ev, cs, &mut changes);
                    }
                }
            }
            ShiftDirection::Backward => {
                if all_events_only {
                    for (idx, entry) in entries.iter().enumerate() {
                        if let EventEntry::Event(ev) = entry {
                            push_uniform_backward(idx, ev, cs, &mut changes);
                        }
                    }
                } else {
                    for (idx, ev) in events_sec.events().enumerate() {
                        push_uniform_backward(idx, ev, cs, &mut changes);
                    }
                }
            }
        }
        return EditCommand::ModifyEventTimes(changes);
    }

    match opts.affect {
        ShiftAffect::Selected(sel) => {
            for &idx in sel {
                let Some(ev) = events_sec.get_event(idx) else {
                    continue;
                };
                push_shifted_event(idx, ev, mode, opts.direction, opts.target, &mut changes);
            }
        }
        ShiftAffect::All => {
            for (idx, ev) in events_sec.events().enumerate() {
                push_shifted_event(idx, ev, mode, opts.direction, opts.target, &mut changes);
            }
        }
        ShiftAffect::SelectionOnward(first) => {
            for (idx, ev) in events_sec.events().enumerate().skip(first) {
                push_shifted_event(idx, ev, mode, opts.direction, opts.target, &mut changes);
            }
        }
    }

    EditCommand::ModifyEventTimes(changes)
}

#[inline]
fn push_uniform_forward(idx: usize, ev: &AssEvent, cs: u32, changes: &mut Vec<EventTimeChange>) {
    let start = ev.start();
    let end = ev.end();
    let new_start = start.saturating_add_cs(cs);
    let new_end = end.saturating_add_cs(cs);
    if new_start != start || new_end != end {
        changes.push(EventTimeChange {
            index: idx,
            before_start: start,
            before_end: end,
            after_start: new_start,
            after_end: new_end,
        });
    }
}

#[inline]
fn push_uniform_backward(idx: usize, ev: &AssEvent, cs: u32, changes: &mut Vec<EventTimeChange>) {
    let start = ev.start();
    let end = ev.end();
    let new_start = start.saturating_sub_cs(cs);
    let new_end = end.saturating_sub_cs(cs);
    if new_start != start || new_end != end {
        changes.push(EventTimeChange {
            index: idx,
            before_start: start,
            before_end: end,
            after_start: new_start,
            after_end: new_end,
        });
    }
}

#[inline]
fn shifted_frame_time(
    table_cs: &[u32],
    rate: ExtrapolationRate,
    time_cs: u32,
    frames: u32,
    dir: ShiftDirection,
    is_end: bool,
) -> (usize, AssTime) {
    let cur_frame = nearest_frame_index(table_cs, rate, time_cs, is_end);
    let delta = frames as usize;
    let new_frame = match dir {
        ShiftDirection::Forward => cur_frame.saturating_add(delta),
        ShiftDirection::Backward => cur_frame.saturating_sub(delta),
    };
    (
        new_frame,
        AssTime::from_cs(rate.frame_to_cs(table_cs, new_frame)),
    )
}

#[inline]
fn shifted_timecodes_frame_time(
    timecodes: &keyframes::Timecodes,
    cache: Option<&[u32]>,
    time_cs: u32,
    frames: u32,
    dir: ShiftDirection,
    kind: keyframes::TimeType,
) -> (u32, AssTime) {
    let cur_frame = timecodes.time_cs_to_frame(time_cs, kind);
    let new_frame = match dir {
        ShiftDirection::Forward => cur_frame.saturating_add(frames),
        ShiftDirection::Backward => cur_frame.saturating_sub(frames),
    };
    let new_cs = if let Some(slice) = cache
        && (cur_frame as usize) < slice.len()
        && let Some(&cached) = slice.get(new_frame as usize)
    {
        cached
    } else {
        timecodes.frame_to_time_cs(new_frame, kind)
    };
    (new_frame, AssTime::from_cs(new_cs))
}

#[inline]
#[allow(clippy::too_many_lines)]
fn push_shifted_event(
    idx: usize,
    ev: &AssEvent,
    mode: ResolvedShift<'_>,
    direction: ShiftDirection,
    target: ShiftTarget,
    changes: &mut Vec<EventTimeChange>,
) {
    let start = ev.start();
    let end = ev.end();
    let (new_start, mut new_end) = match mode {
        ResolvedShift::TimeCs(cs) => {
            let s = match target {
                ShiftTarget::Start | ShiftTarget::Both => match direction {
                    ShiftDirection::Forward => start.saturating_add_cs(cs),
                    ShiftDirection::Backward => start.saturating_sub_cs(cs),
                },
                ShiftTarget::End => start,
            };
            let e = match target {
                ShiftTarget::End | ShiftTarget::Both => match direction {
                    ShiftDirection::Forward => end.saturating_add_cs(cs),
                    ShiftDirection::Backward => end.saturating_sub_cs(cs),
                },
                ShiftTarget::Start => end,
            };
            (s, e)
        }
        ResolvedShift::Frames {
            frames,
            start_cs,
            start_rate,
            end_cs,
            end_rate,
            preserve_positive_duration,
        } => {
            let (start_frame, s) = match target {
                ShiftTarget::Start | ShiftTarget::Both => shifted_frame_time(
                    start_cs,
                    start_rate,
                    start.as_cs(),
                    frames,
                    direction,
                    false,
                ),
                ShiftTarget::End => (0, start),
            };
            let e = match target {
                ShiftTarget::End | ShiftTarget::Both => {
                    shifted_frame_time(end_cs, end_rate, end.as_cs(), frames, direction, true).1
                }
                ShiftTarget::Start => end,
            };
            // Preserve >0 duration for 1-frame signs when separate start/end bounds are used.
            let e = if preserve_positive_duration
                && target == ShiftTarget::Both
                && start < end
                && e <= s
            {
                let candidate = AssTime::from_cs(end_rate.frame_to_cs(end_cs, start_frame));
                if candidate > s { candidate } else { e }
            } else {
                e
            };
            (s, e)
        }
        ResolvedShift::Timecodes {
            frames,
            timecodes,
            bounds_cache,
        } => {
            let start_cache = bounds_cache.map(|b| b.start_cs);
            let end_cache = bounds_cache.map(|b| b.end_cs);
            let (start_frame, s) = match target {
                ShiftTarget::Start | ShiftTarget::Both => shifted_timecodes_frame_time(
                    timecodes,
                    start_cache,
                    start.as_cs(),
                    frames,
                    direction,
                    keyframes::TimeType::Start,
                ),
                ShiftTarget::End => (0, start),
            };
            let e = match target {
                ShiftTarget::End | ShiftTarget::Both => {
                    shifted_timecodes_frame_time(
                        timecodes,
                        end_cache,
                        end.as_cs(),
                        frames,
                        direction,
                        keyframes::TimeType::End,
                    )
                    .1
                }
                ShiftTarget::Start => end,
            };
            let e = if target == ShiftTarget::Both && start < end && e <= s {
                let cand_cs = if let Some(ec) = end_cache
                    && let Some(&cached) = ec.get(start_frame as usize)
                {
                    cached
                } else {
                    timecodes.frame_to_time_cs(start_frame, keyframes::TimeType::End)
                };
                let candidate = AssTime::from_cs(cand_cs);
                if candidate > s { candidate } else { e }
            } else {
                e
            };
            (s, e)
        }
    };

    // Ensure end never precedes start when shifting one endpoint or when frame-midpoint
    // rounding on Both endpoints would invert a non-inverted (e.g. 0-duration) line.
    let (final_start, final_end) = match target {
        ShiftTarget::Start => (new_start, new_end.max(new_start)),
        ShiftTarget::End => (new_start.min(new_end), new_end),
        ShiftTarget::Both => {
            if start <= end && new_end < new_start {
                new_end = new_start;
            }
            (new_start, new_end)
        }
    };

    if final_start != start || final_end != end {
        changes.push(EventTimeChange {
            index: idx,
            before_start: start,
            before_end: end,
            after_start: final_start,
            after_end: final_end,
        });
    }
}

/// Finds the frame index whose start time is closest to `time_cs`, extrapolating past
/// `frame_times_cs[last]` using the table's average frame duration `(last - first) / (len - 1)`.
/// For `START` (`is_end == false`), midpoint ties prefer the later frame (`pos`);
/// for `END` (`is_end == true`), midpoint ties prefer the earlier frame (`pos - 1`),
/// matching Aegisub's `FrameAtTime(..., START/END)` midpoint boundary behaviour.
fn nearest_frame_index(
    frame_times_cs: &[u32],
    rate: ExtrapolationRate,
    time_cs: u32,
    is_end: bool,
) -> usize {
    if time_cs > rate.last_cs {
        return rate.nearest_extra_frame(time_cs, is_end);
    }
    let pos = frame_times_cs.partition_point(|&t| t < time_cs);
    if pos == 0 {
        return 0;
    }
    if pos >= frame_times_cs.len() {
        return frame_times_cs.len() - 1;
    }
    let prev = frame_times_cs[pos - 1];
    let next = frame_times_cs[pos];
    let d_prev = time_cs.abs_diff(prev);
    let d_next = next.abs_diff(time_cs);
    if is_end {
        if d_prev <= d_next { pos - 1 } else { pos }
    } else if d_prev < d_next {
        pos - 1
    } else {
        pos
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ass_core::{AssEvent, EventEntry, UndoHistory};

    fn make_script(ranges: &[(u32, u32)]) -> ScriptFile {
        let mut script = ScriptFile::new_default();
        script.ensure_events_section_mut().set_entries(
            ranges
                .iter()
                .enumerate()
                .map(|(i, &(s, e))| {
                    EventEntry::Event(AssEvent::dialogue(
                        AssTime::from_cs(s),
                        AssTime::from_cs(e),
                        format!("Line {i}"),
                    ))
                })
                .collect(),
        );
        script
    }

    #[test]
    fn shifts_backward_without_negative_times_and_supports_undo() {
        let mut script = make_script(&[(50, 150), (200, 400)]);
        let mut history = UndoHistory::default();
        let cmd = shift_times(
            &script,
            ShiftOptions {
                amount: ShiftAmount::TimeCs(100),
                direction: ShiftDirection::Backward,
                target: ShiftTarget::Both,
                affect: ShiftAffect::All,
            },
        )
        .expect("shift");
        history.execute(&mut script, cmd).expect("exec");

        let evs: Vec<&AssEvent> = script.events().collect();
        assert_eq!(evs[0].start(), AssTime::ZERO);
        assert_eq!(evs[0].end(), AssTime::from_cs(50));
        assert_eq!(evs[1].start(), AssTime::from_cs(100));
        assert_eq!(evs[1].end(), AssTime::from_cs(300));

        history.undo(&mut script).expect("undo");
        assert_eq!(
            script.events().next().unwrap().start(),
            AssTime::from_cs(50)
        );
    }

    #[test]
    fn shifts_by_frames_and_selection_onward() {
        // 25 fps -> 4 cs per frame.
        let frames: Vec<u32> = (0..100).map(|f| f * 4).collect();
        let mut script = make_script(&[(0, 40), (40, 80), (80, 120)]);
        let cmd = shift_times(
            &script,
            ShiftOptions {
                amount: ShiftAmount::Frames {
                    frames: 5,
                    frame_times_cs: &frames,
                },
                direction: ShiftDirection::Forward,
                target: ShiftTarget::Both,
                affect: ShiftAffect::SelectionOnward(1),
            },
        )
        .expect("shift");
        cmd.apply(&mut script).expect("apply");

        let evs: Vec<&AssEvent> = script.events().collect();
        assert_eq!(evs[0].start(), AssTime::from_cs(0));
        assert_eq!(evs[1].start(), AssTime::from_cs(60));
        assert_eq!(evs[1].end(), AssTime::from_cs(100));
        assert_eq!(evs[2].start(), AssTime::from_cs(100));
        assert_eq!(evs[2].end(), AssTime::from_cs(140));
    }

    #[test]
    fn zero_frame_shift_is_noop_and_unsorted_frames_do_not_underflow() {
        let frames = [80u32, 40, 0, 120, 160];
        let script = make_script(&[(42, 82)]);

        let noop = shift_times(
            &script,
            ShiftOptions {
                amount: ShiftAmount::Frames {
                    frames: 0,
                    frame_times_cs: &frames,
                },
                direction: ShiftDirection::Forward,
                target: ShiftTarget::Both,
                affect: ShiftAffect::All,
            },
        )
        .expect("zero frames");
        assert_eq!(noop, EditCommand::ModifyEventTimes(Vec::new()));

        let empty_script = ScriptFile::new_default();
        let empty_cmd = shift_times(
            &empty_script,
            ShiftOptions {
                amount: ShiftAmount::TimeCs(10),
                direction: ShiftDirection::Forward,
                target: ShiftTarget::Both,
                affect: ShiftAffect::All,
            },
        )
        .expect("empty script");
        assert_eq!(empty_cmd, EditCommand::ModifyEventTimes(Vec::new()));

        // Exact midpoint of [0, 40, 80]: 20 & 60.
        let sorted_frames = [0u32, 40, 80, 120, 160];
        let mut mid_script = make_script(&[(20, 60)]);
        let cmd = shift_times(
            &mid_script,
            ShiftOptions {
                amount: ShiftAmount::Frames {
                    frames: 1,
                    frame_times_cs: &sorted_frames,
                },
                direction: ShiftDirection::Forward,
                target: ShiftTarget::Both,
                affect: ShiftAffect::All,
            },
        )
        .expect("midpoint");
        cmd.apply(&mut mid_script).expect("apply");
        let ev = mid_script.events().next().unwrap();
        // Start 20 is midpoint of 0..40 -> START picks frame 1 (40) -> +1 = frame 2 (80).
        // End 60 is midpoint of 40..80 -> END picks frame 1 (40) -> +1 = frame 2 (80).
        assert_eq!(ev.start(), AssTime::from_cs(80));
        assert_eq!(ev.end(), AssTime::from_cs(80));

        // 0-duration event at frame midpoint (20, 20) must NOT invert when shifted by frames.
        let mut zero_dur = make_script(&[(20, 20)]);
        let cmd_zero = shift_times(
            &zero_dur,
            ShiftOptions {
                amount: ShiftAmount::Frames {
                    frames: 1,
                    frame_times_cs: &sorted_frames,
                },
                direction: ShiftDirection::Forward,
                target: ShiftTarget::Both,
                affect: ShiftAffect::All,
            },
        )
        .expect("zero dur midpoint");
        cmd_zero.apply(&mut zero_dur).expect("apply zero dur");
        let zev = zero_dur.events().next().unwrap();
        assert!(
            zev.start() <= zev.end(),
            "inverted: {:?}..{:?}",
            zev.start(),
            zev.end()
        );
        assert_eq!(zev.start(), AssTime::from_cs(80));
        assert_eq!(zev.end(), AssTime::from_cs(80));

        // Unsorted table does not panic or underflow.
        let cmd_unsorted = shift_times(
            &script,
            ShiftOptions {
                amount: ShiftAmount::Frames {
                    frames: 1,
                    frame_times_cs: &frames,
                },
                direction: ShiftDirection::Backward,
                target: ShiftTarget::Both,
                affect: ShiftAffect::All,
            },
        )
        .expect("unsorted");
        assert!(matches!(cmd_unsorted, EditCommand::ModifyEventTimes(_)));
    }

    #[test]
    fn frame_bounds_preserve_one_frame_sign_at_23976fps() {
        // 23.976 fps (24000 / 1001) exact TimeType::Start / TimeType::End tables in centiseconds.
        let fps = 24_000.0 / 1_001.0;
        let pts_ms = |f: usize| (f as f64) * 1000.0 / fps;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let to_cs = |ms: f64| (ms / 10.0).round().max(0.0) as u32;
        let start_cs: Vec<u32> = (0..64)
            .map(|f| {
                if f == 0 {
                    0
                } else {
                    to_cs(f64::midpoint(pts_ms(f - 1), pts_ms(f)))
                }
            })
            .collect();
        let end_cs: Vec<u32> = (0..64)
            .map(|f| to_cs(f64::midpoint(pts_ms(f), pts_ms(f + 1))))
            .collect();
        assert_eq!(start_cs[27], 111);
        assert_eq!(end_cs[27], 115);

        let bounds = FrameTimeBounds {
            start_cs: &start_cs,
            end_cs: &end_cs,
        };
        let run = |pairs: &[(u32, u32)], frames: u32, dir: ShiftDirection, target: ShiftTarget| {
            let mut s = make_script(pairs);
            let cmd = shift_times_with_frame_bounds(
                &s,
                ShiftOptions {
                    amount: ShiftAmount::Frames {
                        frames,
                        frame_times_cs: &[],
                    },
                    direction: dir,
                    target,
                    affect: ShiftAffect::All,
                },
                bounds,
            )
            .expect("shift with bounds");
            cmd.apply(&mut s).expect("apply");
            s.events()
                .map(|ev| (ev.start().as_cs(), ev.end().as_cs()))
                .collect::<Vec<_>>()
        };

        // Frame 27 1-frame sign (111..115 cs): shifting by 0 frames keeps 111..115.
        let zero = run(
            &[(111, 115), (112, 114), (112, 113)],
            0,
            ShiftDirection::Forward,
            ShiftTarget::Both,
        );
        for (st, en) in zero {
            assert_eq!((st, en), (start_cs[27], end_cs[27]));
            assert!(en > st);
        }

        // +1 frame from frame 27 -> frame 28 (Start(28)..End(28)).
        assert_eq!(
            run(&[(111, 115)], 1, ShiftDirection::Forward, ShiftTarget::Both),
            vec![(start_cs[28], end_cs[28])]
        );

        // -1 frame from frame 27 -> frame 26 (Start(26)..End(26)).
        assert_eq!(
            run(
                &[(111, 115)],
                1,
                ShiftDirection::Backward,
                ShiftTarget::Both
            ),
            vec![(start_cs[26], end_cs[26])]
        );

        // Single-endpoint shifts keep start <= end.
        assert_eq!(
            run(
                &[(111, 115)],
                2,
                ShiftDirection::Forward,
                ShiftTarget::Start
            ),
            vec![(start_cs[29], start_cs[29])]
        );
    }

    fn build_23976_bounds(frame_count: usize) -> (Vec<u32>, Vec<u32>) {
        let fps = 24_000.0 / 1_001.0;
        let pts_ms = |f: usize| (f as f64) * 1000.0 / fps;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let to_cs = |ms: f64| (ms / 10.0).round().max(0.0) as u32;
        let start_cs: Vec<u32> = (0..frame_count)
            .map(|f| {
                if f == 0 {
                    0
                } else {
                    to_cs(f64::midpoint(pts_ms(f - 1), pts_ms(f)))
                }
            })
            .collect();
        let end_cs: Vec<u32> = (0..frame_count)
            .map(|f| to_cs(f64::midpoint(pts_ms(f), pts_ms(f + 1))))
            .collect();
        (start_cs, end_cs)
    }

    #[test]
    fn frame_shift_beyond_last_frame_extrapolates() {
        // Case 1: CFR 24000/1001 with a 64-frame bounds cache, lines inside and well past last frame.
        let cfr = keyframes::Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let (start_cs, end_cs) = build_23976_bounds(64);
        let bounds = FrameTimeBounds {
            start_cs: &start_cs,
            end_cs: &end_cs,
        };

        // Line 0 starts near end of cache (frame 60 -> +10 frames => 70, past cache len 64).
        // Line 1 already starts and ends beyond the 64-frame video table (frame 100 -> 110).
        let f60_s = cfr.frame_to_time_cs(60, keyframes::TimeType::Start);
        let f60_e = cfr.frame_to_time_cs(62, keyframes::TimeType::End);
        let f100_s = cfr.frame_to_time_cs(100, keyframes::TimeType::Start);
        let f102_e = cfr.frame_to_time_cs(102, keyframes::TimeType::End);
        let mut cfr_script = make_script(&[(f60_s, f60_e), (f100_s, f102_e)]);
        let cmd = shift_times_with_timecodes(
            &cfr_script,
            ShiftOptions {
                amount: ShiftAmount::Frames {
                    frames: 10,
                    frame_times_cs: &[],
                },
                direction: ShiftDirection::Forward,
                target: ShiftTarget::Both,
                affect: ShiftAffect::All,
            },
            &cfr,
            Some(bounds),
        )
        .expect("shift cfr past cache");
        cmd.apply(&mut cfr_script).expect("apply cfr");
        let cfr_times: Vec<(u32, u32)> = cfr_script
            .events()
            .map(|ev| (ev.start().as_cs(), ev.end().as_cs()))
            .collect();
        assert_eq!(
            cfr_times,
            vec![
                (
                    cfr.frame_to_time_cs(70, keyframes::TimeType::Start),
                    cfr.frame_to_time_cs(72, keyframes::TimeType::End),
                ),
                (
                    cfr.frame_to_time_cs(110, keyframes::TimeType::Start),
                    cfr.frame_to_time_cs(112, keyframes::TimeType::End),
                ),
            ]
        );
        assert!(cfr_times[1].0 > cfr_times[0].1);

        // Case 2: VFR v2 timecodes past last cached sample extrapolate smoothly without collapsing.
        // 6 frames at 0, 33, 67, 100, 150, 200 ms -> avg fps = 5 * 1000 / 200 = 25 fps (40 ms/frame).
        let vfr = keyframes::Timecodes::from_vfr_ms(vec![0, 33, 67, 100, 150, 200]).expect("vfr");
        let vfr_s: Vec<u32> = (0..6)
            .map(|f| vfr.frame_to_time_cs(f, keyframes::TimeType::Start))
            .collect();
        let vfr_e: Vec<u32> = (0..6)
            .map(|f| vfr.frame_to_time_cs(f, keyframes::TimeType::End))
            .collect();
        let vfr_bounds = FrameTimeBounds {
            start_cs: &vfr_s,
            end_cs: &vfr_e,
        };
        let p4_s = vfr.frame_to_time_cs(4, keyframes::TimeType::Start);
        let p5_e = vfr.frame_to_time_cs(5, keyframes::TimeType::End);
        let p10_s = vfr.frame_to_time_cs(10, keyframes::TimeType::Start);
        let p12_e = vfr.frame_to_time_cs(12, keyframes::TimeType::End);
        let mut vfr_script = make_script(&[(p4_s, p5_e), (p10_s, p12_e)]);
        let cmd_vfr = shift_times_with_timecodes(
            &vfr_script,
            ShiftOptions {
                amount: ShiftAmount::Frames {
                    frames: 5,
                    frame_times_cs: &[],
                },
                direction: ShiftDirection::Forward,
                target: ShiftTarget::Both,
                affect: ShiftAffect::All,
            },
            &vfr,
            Some(vfr_bounds),
        )
        .expect("shift vfr past cache");
        cmd_vfr.apply(&mut vfr_script).expect("apply vfr");
        let vfr_times: Vec<(u32, u32)> = vfr_script
            .events()
            .map(|ev| (ev.start().as_cs(), ev.end().as_cs()))
            .collect();
        assert_eq!(
            vfr_times,
            vec![
                (
                    vfr.frame_to_time_cs(9, keyframes::TimeType::Start),
                    vfr.frame_to_time_cs(10, keyframes::TimeType::End),
                ),
                (
                    vfr.frame_to_time_cs(15, keyframes::TimeType::Start),
                    vfr.frame_to_time_cs(17, keyframes::TimeType::End),
                ),
            ]
        );
        assert!(vfr_times[1].0 > vfr_times[0].1);
    }

    #[test]
    fn frame_shift_does_not_collapse_lines_after_video_end() {
        // Without a Timecodes object, shift_times and shift_times_with_frame_bounds must extrapolate
        // using the table's average frame rate instead of clamping to last_idx.
        let ft_25fps: Vec<u32> = (0..100).map(|f| f * 4).collect();
        // Lines placed well past the 100-frame (396 cs) table:
        // frame 150..160 (600..640 cs) and frame 200..220 (800..880 cs).
        let mut s_raw = make_script(&[(600, 640), (800, 880)]);
        let cmd_raw = shift_times(
            &s_raw,
            ShiftOptions {
                amount: ShiftAmount::Frames {
                    frames: 10,
                    frame_times_cs: &ft_25fps,
                },
                direction: ShiftDirection::Forward,
                target: ShiftTarget::Both,
                affect: ShiftAffect::All,
            },
        )
        .expect("shift raw past video end");
        cmd_raw.apply(&mut s_raw).expect("apply raw");
        let got_raw: Vec<(u32, u32)> = s_raw
            .events()
            .map(|ev| (ev.start().as_cs(), ev.end().as_cs()))
            .collect();
        assert_eq!(got_raw, vec![(640, 680), (840, 920)]);

        // Also test backward shift from beyond video end.
        let cmd_back = shift_times(
            &s_raw,
            ShiftOptions {
                amount: ShiftAmount::Frames {
                    frames: 10,
                    frame_times_cs: &ft_25fps,
                },
                direction: ShiftDirection::Backward,
                target: ShiftTarget::Both,
                affect: ShiftAffect::All,
            },
        )
        .expect("shift raw back");
        cmd_back.apply(&mut s_raw).expect("apply raw back");
        let got_back: Vec<(u32, u32)> = s_raw
            .events()
            .map(|ev| (ev.start().as_cs(), ev.end().as_cs()))
            .collect();
        assert_eq!(got_back, vec![(600, 640), (800, 880)]);

        // Same check for shift_times_with_frame_bounds past cached bounds at 23.976 fps.
        let (start_cs, end_cs) = build_23976_bounds(64);
        let bounds = FrameTimeBounds {
            start_cs: &start_cs,
            end_cs: &end_cs,
        };
        let mut s_bounds = make_script(&[(400, 420), (600, 640)]);
        let cmd_bounds = shift_times_with_frame_bounds(
            &s_bounds,
            ShiftOptions {
                amount: ShiftAmount::Frames {
                    frames: 12,
                    frame_times_cs: &[],
                },
                direction: ShiftDirection::Forward,
                target: ShiftTarget::Both,
                affect: ShiftAffect::All,
            },
            bounds,
        )
        .expect("shift bounds past video end");
        cmd_bounds.apply(&mut s_bounds).expect("apply bounds");
        let got_bounds: Vec<(u32, u32)> = s_bounds
            .events()
            .map(|ev| (ev.start().as_cs(), ev.end().as_cs()))
            .collect();
        // Neither line collapsed onto end_cs[63]; both moved smoothly forward with distinct times.
        assert!(got_bounds[0].0 > 400 && got_bounds[0].1 > got_bounds[0].0);
        assert!(got_bounds[1].0 > 600 && got_bounds[1].1 > got_bounds[1].0);
        assert!(got_bounds[1].0 > got_bounds[0].1);
    }

    #[test]
    fn frame_shift_near_end_is_not_clamped() {
        // One-frame signs near the end of cached bounds (frame 61, 62, 63 of 64) shifted forward
        // must remain strictly separated and keep positive duration (end > start) past index 63.
        let (start_cs, end_cs) = build_23976_bounds(64);
        let bounds = FrameTimeBounds {
            start_cs: &start_cs,
            end_cs: &end_cs,
        };
        let mut s = make_script(&[
            (start_cs[61], end_cs[61]),
            (start_cs[62], end_cs[62]),
            (start_cs[63], end_cs[63]),
        ]);
        let cmd = shift_times_with_frame_bounds(
            &s,
            ShiftOptions {
                amount: ShiftAmount::Frames {
                    frames: 5,
                    frame_times_cs: &[],
                },
                direction: ShiftDirection::Forward,
                target: ShiftTarget::Both,
                affect: ShiftAffect::All,
            },
            bounds,
        )
        .expect("shift near end");
        cmd.apply(&mut s).expect("apply near end");
        let got: Vec<(u32, u32)> = s
            .events()
            .map(|ev| (ev.start().as_cs(), ev.end().as_cs()))
            .collect();
        for (st, en) in &got {
            assert!(*en > *st, "1-frame sign must keep positive duration");
            assert!(*st > end_cs[63], "shifted start must advance past frame 63");
        }
        assert!(got[0].0 < got[1].0 && got[1].0 < got[2].0);
        assert!(got[0].1 < got[1].1 && got[1].1 < got[2].1);

        // Same invariant with shift_times_with_timecodes when bounds_cache stops at frame 63.
        let cfr = keyframes::Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let mut s_tc = make_script(&[
            (start_cs[61], end_cs[61]),
            (start_cs[62], end_cs[62]),
            (start_cs[63], end_cs[63]),
        ]);
        let cmd_tc = shift_times_with_timecodes(
            &s_tc,
            ShiftOptions {
                amount: ShiftAmount::Frames {
                    frames: 5,
                    frame_times_cs: &[],
                },
                direction: ShiftDirection::Forward,
                target: ShiftTarget::Both,
                affect: ShiftAffect::All,
            },
            &cfr,
            Some(bounds),
        )
        .expect("shift tc near end");
        cmd_tc.apply(&mut s_tc).expect("apply tc near end");
        let got_tc: Vec<(u32, u32)> = s_tc
            .events()
            .map(|ev| (ev.start().as_cs(), ev.end().as_cs()))
            .collect();
        assert_eq!(
            got_tc,
            vec![
                (
                    cfr.frame_to_time_cs(66, keyframes::TimeType::Start),
                    cfr.frame_to_time_cs(66, keyframes::TimeType::End),
                ),
                (
                    cfr.frame_to_time_cs(67, keyframes::TimeType::Start),
                    cfr.frame_to_time_cs(67, keyframes::TimeType::End),
                ),
                (
                    cfr.frame_to_time_cs(68, keyframes::TimeType::Start),
                    cfr.frame_to_time_cs(68, keyframes::TimeType::End),
                ),
            ]
        );
    }
}
