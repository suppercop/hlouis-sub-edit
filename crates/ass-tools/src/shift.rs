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
enum ResolvedShift<'a> {
    TimeCs(u32),
    Frames {
        frames: u32,
        start_cs: &'a [u32],
        end_cs: &'a [u32],
        preserve_positive_duration: bool,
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
        (ShiftAmount::Frames { frames, .. }, Some(table)) => ResolvedShift::Frames {
            frames,
            start_cs: table,
            end_cs: table,
            preserve_positive_duration: false,
        },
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

    let mode = ResolvedShift::Frames {
        frames,
        start_cs: sorted_start.as_ref(),
        end_cs: sorted_end.as_ref(),
        preserve_positive_duration: true,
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
    time_cs: u32,
    frames: u32,
    dir: ShiftDirection,
    is_end: bool,
) -> (usize, AssTime) {
    let cur_frame = nearest_frame_index(table_cs, time_cs, is_end);
    let delta = frames as usize;
    let last_idx = table_cs.len() - 1;
    let new_frame = match dir {
        ShiftDirection::Forward => cur_frame.saturating_add(delta).min(last_idx),
        ShiftDirection::Backward => cur_frame.saturating_sub(delta),
    };
    (new_frame, AssTime::from_cs(table_cs[new_frame]))
}

#[inline]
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
            end_cs,
            preserve_positive_duration,
        } => {
            let (start_frame, s) = match target {
                ShiftTarget::Start | ShiftTarget::Both => {
                    shifted_frame_time(start_cs, start.as_cs(), frames, direction, false)
                }
                ShiftTarget::End => (0, start),
            };
            let e = match target {
                ShiftTarget::End | ShiftTarget::Both => {
                    shifted_frame_time(end_cs, end.as_cs(), frames, direction, true).1
                }
                ShiftTarget::Start => end,
            };
            // Preserve >0 duration for 1-frame signs when separate start/end bounds are used.
            let e = if preserve_positive_duration
                && target == ShiftTarget::Both
                && start < end
                && e <= s
            {
                let clamped_idx = start_frame.min(end_cs.len() - 1);
                let candidate = AssTime::from_cs(end_cs[clamped_idx]);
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
}
