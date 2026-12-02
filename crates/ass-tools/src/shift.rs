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

/// Configuration for [`shift_times`].
#[derive(Debug, Clone, Copy)]
pub struct ShiftOptions<'a> {
    pub amount: ShiftAmount<'a>,
    pub direction: ShiftDirection,
    pub target: ShiftTarget,
    pub affect: ShiftAffect<'a>,
}

/// Builds an atomic [`EditCommand::ModifyEventTimes`] shifting timestamps according to `opts`.
///
/// # Errors
/// Returns [`ToolsError`] if shifting by frame fails without valid timecodes.
#[allow(clippy::too_many_lines)]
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
        ShiftAmount::Frames { frame_times_cs, .. } => {
            if frame_times_cs.windows(2).all(|w| w[0] <= w[1]) {
                Some(Cow::Borrowed(frame_times_cs))
            } else {
                let mut v = frame_times_cs.to_vec();
                v.sort_unstable();
                Some(Cow::Owned(v))
            }
        }
        ShiftAmount::TimeCs(_) => None,
    };

    let Some(events_sec) = script.events_section() else {
        return Ok(EditCommand::ModifyEventTimes(Vec::new()));
    };

    let event_count = events_sec.event_count();
    let mut changes = Vec::with_capacity(match opts.affect {
        ShiftAffect::All => event_count,
        ShiftAffect::Selected(sel) => sel.len(),
        ShiftAffect::SelectionOnward(first) => event_count.saturating_sub(first),
    });

    // Hot path: uniform TimeCs shift on Both endpoints across All events (hoists all option
    // branches out of the per-event loop).
    if let (ShiftAmount::TimeCs(cs), ShiftTarget::Both, ShiftAffect::All) =
        (opts.amount, opts.target, opts.affect)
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
        return Ok(EditCommand::ModifyEventTimes(changes));
    }

    let amount = match (opts.amount, sorted_frames.as_deref()) {
        (ShiftAmount::Frames { frames, .. }, Some(table)) => ShiftAmount::Frames {
            frames,
            frame_times_cs: table,
        },
        (other, _) => other,
    };

    match opts.affect {
        ShiftAffect::Selected(sel) => {
            for &idx in sel {
                let Some(ev) = events_sec.get_event(idx) else {
                    continue;
                };
                push_shifted_event(idx, ev, amount, opts.direction, opts.target, &mut changes);
            }
        }
        ShiftAffect::All => {
            for (idx, ev) in events_sec.events().enumerate() {
                push_shifted_event(idx, ev, amount, opts.direction, opts.target, &mut changes);
            }
        }
        ShiftAffect::SelectionOnward(first) => {
            for (idx, ev) in events_sec.events().enumerate().skip(first) {
                push_shifted_event(idx, ev, amount, opts.direction, opts.target, &mut changes);
            }
        }
    }

    Ok(EditCommand::ModifyEventTimes(changes))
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
fn push_shifted_event(
    idx: usize,
    ev: &AssEvent,
    amount: ShiftAmount<'_>,
    direction: ShiftDirection,
    target: ShiftTarget,
    changes: &mut Vec<EventTimeChange>,
) {
    let start = ev.start();
    let end = ev.end();
    let new_start = match target {
        ShiftTarget::Start | ShiftTarget::Both => {
            shift_single_time(start, amount, direction, false)
        }
        ShiftTarget::End => start,
    };
    let new_end = match target {
        ShiftTarget::End | ShiftTarget::Both => shift_single_time(end, amount, direction, true),
        ShiftTarget::Start => end,
    };

    // Ensure end never precedes start when shifting one endpoint or when frame-midpoint
    // rounding on Both endpoints would invert a non-inverted (e.g. 0-duration) line.
    let (final_start, final_end) = match target {
        ShiftTarget::Start => (new_start, new_end.max(new_start)),
        ShiftTarget::End => (new_start.min(new_end), new_end),
        ShiftTarget::Both => {
            if start <= end && new_end < new_start {
                (new_start, new_start)
            } else {
                (new_start, new_end)
            }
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

#[inline]
fn shift_single_time(
    time: AssTime,
    amount: ShiftAmount<'_>,
    dir: ShiftDirection,
    is_end: bool,
) -> AssTime {
    match amount {
        ShiftAmount::TimeCs(cs) => match dir {
            ShiftDirection::Forward => time.saturating_add_cs(cs),
            ShiftDirection::Backward => time.saturating_sub_cs(cs),
        },
        ShiftAmount::Frames {
            frames,
            frame_times_cs,
        } => {
            let cur_frame = nearest_frame_index(frame_times_cs, time.as_cs(), is_end);
            let delta = frames as usize;
            let last_idx = frame_times_cs.len() - 1;
            let new_frame = match dir {
                ShiftDirection::Forward => cur_frame.saturating_add(delta).min(last_idx),
                ShiftDirection::Backward => cur_frame.saturating_sub(delta),
            };
            AssTime::from_cs(frame_times_cs[new_frame])
        }
    }
}

/// Finds the frame index whose start time is closest to `time_cs`.
/// For `START` (`is_end == false`), midpoint ties prefer the later frame (`pos`);
/// for `END` (`is_end == true`), midpoint ties prefer the earlier frame (`pos - 1`),
/// matching Aegisub's `FrameAtTime(..., START/END)` midpoint boundary behaviour.
fn nearest_frame_index(frame_times_cs: &[u32], time_cs: u32, is_end: bool) -> usize {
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
}
