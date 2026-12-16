//! Aegisub 3.5.1 frame-based timing tools:
//! - Framerate Transform (`src/export_framerate.cpp` `AssTransformFramerateFilter`), including
//!   CFR<->VFR and rewriting `\t`, `\move`, `\fad`, `\fade`, and karaoke `\k` times inside text.
//! - Snap to video frame (`src/command/time.cpp` `time/snap/scene` & frame-boundary snapping).
//! - Make times continuous (`src/command/time.cpp` `time/continuous/start` & `time/continuous/end`).
//! - Recombine lines (`src/command/edit.cpp` `edit_line_recombine`).

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod tag_time;

use ass_core::{AssEvent, AssTime, EditCommand, EventTimeChange, ScriptFile};
use keyframes::{TimeType, Timecodes};
pub use tag_time::{convert_time_ms, transform_text_time_tags};
use thiserror::Error;

/// Errors returned by `frame-tools`.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum FrameToolsError {
    /// Script has no `[Events]` section.
    #[error("script has no [Events] section")]
    MissingEventsSection,
}

/// Direction for [`make_times_continuous`] (mirrors Aegisub `time/continuous/start` & `end`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContinuousMode {
    /// Adjust each subsequent line's `Start` to match the previous line's `End`.
    ChangeStart,
    /// Adjust each preceding line's `End` to match the next line's `Start`.
    ChangeEnd,
}

#[inline]
fn snap_event_times(old_start: AssTime, old_end: AssTime, tc: &Timecodes) -> (AssTime, AssTime) {
    let new_start = AssTime::from_cs(tc.snap_start_cs(old_start.as_cs()));
    if old_end <= old_start || old_end.as_cs() == 0 {
        return (new_start, new_start);
    }
    let new_end = AssTime::from_cs(tc.snap_end_cs(old_end.as_cs())).max(new_start);
    (new_start, new_end)
}

/// Maps a `[start, end]` centisecond pair across `input -> output` timecodes using standard
/// frame-boundary snapping (used by `Snap to Timecodes` and as the VFR fallback).
#[inline]
#[must_use]
fn map_event_times(
    old_start: AssTime,
    old_end: AssTime,
    input: &Timecodes,
    output: &Timecodes,
) -> (AssTime, AssTime) {
    let f_start = input.time_cs_to_frame(old_start.as_cs(), TimeType::Start);
    let new_start = AssTime::from_cs(output.frame_to_time_cs(f_start, TimeType::Start));
    // Preserve zero-duration lines at 0:00:00.00 -> 0:00:00.00 without stretching to frame 0 end.
    if old_end <= old_start || old_end.as_cs() == 0 {
        return (new_start, new_start);
    }
    let f_end = input.time_cs_to_frame(old_end.as_cs(), TimeType::End);
    let new_end = AssTime::from_cs(output.frame_to_time_cs(f_end, TimeType::End)).max(new_start);
    (new_start, new_end)
}

#[inline]
const fn gcd_u128(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FastDivU64 {
    mul: u64,
    post_shift: u32,
}

impl FastDivU64 {
    #[inline]
    fn new(d: u64) -> Option<Self> {
        if d < 2 {
            return None;
        }
        if d.is_power_of_two() {
            Some(Self {
                mul: 1u64 << 63,
                post_shift: d.trailing_zeros() - 1,
            })
        } else {
            let k = 64 - d.leading_zeros();
            let shift = 63 + k;
            let m = (1u128 << shift).div_ceil(u128::from(d));
            #[allow(clippy::cast_possible_truncation)]
            Some(Self {
                mul: m as u64,
                post_shift: k - 1,
            })
        }
    }

    #[inline]
    #[allow(clippy::cast_possible_truncation)]
    fn div(self, n: u64) -> u64 {
        let hi = ((u128::from(n) * u128::from(self.mul)) >> 64) as u64;
        hi >> self.post_shift
    }
}

/// Precomputed reciprocal-multiply CFR framerate scaler matching [`map_event_times_transform`]
/// bit-for-bit without per-event 128-bit divisions.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FastCfrScale {
    mul: u64,
    div_minus_one: u64,
    fast_div: Option<FastDivU64>,
}

impl FastCfrScale {
    /// Attempts to precompute a division-free CFR scaler for `input -> output`.
    #[must_use]
    pub fn try_new(input: &Timecodes, output: &Timecodes) -> Option<Self> {
        let (in_num, in_den) = input.cfr_rational()?;
        let (out_num, out_den) = output.cfr_rational()?;
        let mul = u128::from(in_num).checked_mul(u128::from(out_den))?;
        let div = u128::from(in_den).checked_mul(u128::from(out_num))?;
        if mul == 0 || div == 0 {
            return None;
        }
        let g = gcd_u128(mul, div);
        let mul_r = mul / g;
        let div_r = div / g;
        let max_cs = u128::from(AssTime::MAX.as_cs());
        let max_num = mul_r.checked_mul(max_cs)?.checked_add(div_r - 1)?;
        if max_num > (1u128 << 63) || div_r > u128::from(u64::MAX) || mul_r > u128::from(u64::MAX) {
            return None;
        }
        #[allow(clippy::cast_possible_truncation)]
        let mul_u64 = mul_r as u64;
        #[allow(clippy::cast_possible_truncation)]
        let div_u64 = div_r as u64;
        Some(Self {
            mul: mul_u64,
            div_minus_one: div_u64 - 1,
            fast_div: FastDivU64::new(div_u64),
        })
    }

    #[inline]
    #[must_use]
    pub fn map_pair(self, old_start: AssTime, old_end: AssTime) -> Option<(AssTime, AssTime)> {
        let max_cs = AssTime::MAX.as_cs();
        let s_raw = old_start.as_cs();
        let e_raw = old_end.as_cs();
        if s_raw.max(e_raw) > max_cs {
            return None;
        }
        let max_cs_u64 = u64::from(max_cs);
        let s_num = u64::from(s_raw) * self.mul;
        let start_cs = match self.fast_div {
            Some(fd) => fd.div(s_num),
            None => s_num,
        }
        .min(max_cs_u64);
        #[allow(clippy::cast_possible_truncation)]
        let new_start = AssTime::from_cs(start_cs as u32);
        if old_end <= old_start || e_raw == 0 {
            return Some((new_start, new_start));
        }
        let e_num = u64::from(e_raw) * self.mul + self.div_minus_one;
        let end_cs = match self.fast_div {
            Some(fd) => fd.div(e_num),
            None => e_num,
        }
        .max(start_cs)
        .min(max_cs_u64);
        #[allow(clippy::cast_possible_truncation)]
        let new_end = AssTime::from_cs(end_cs as u32);
        Some((new_start, new_end))
    }

    #[inline]
    fn map_pair_div(
        self,
        fd: FastDivU64,
        old_start: AssTime,
        old_end: AssTime,
    ) -> Option<(AssTime, AssTime)> {
        let max_cs = AssTime::MAX.as_cs();
        let s_raw = old_start.as_cs();
        let e_raw = old_end.as_cs();
        if s_raw.max(e_raw) > max_cs {
            return None;
        }
        let max_cs_u64 = u64::from(max_cs);
        let start_cs = fd.div(u64::from(s_raw) * self.mul).min(max_cs_u64);
        #[allow(clippy::cast_possible_truncation)]
        let new_start = AssTime::from_cs(start_cs as u32);
        if old_end <= old_start || e_raw == 0 {
            return Some((new_start, new_start));
        }
        let end_cs = fd
            .div(u64::from(e_raw) * self.mul + self.div_minus_one)
            .max(start_cs)
            .min(max_cs_u64);
        #[allow(clippy::cast_possible_truncation)]
        let new_end = AssTime::from_cs(end_cs as u32);
        Some((new_start, new_end))
    }
}

#[inline]
fn is_identity_vfr(input: &Timecodes, output: &Timecodes) -> bool {
    (input.cfr_rational().is_none() || output.cfr_rational().is_none())
        && (std::ptr::eq(input, output) || input == output)
}

#[inline]
#[must_use]
/// Maps a `[start, end]` centisecond pair across `input -> output` timecodes using Aegisub
/// `Export -> Transform Framerate` semantics (`floor` for `Start`, `ceil` for `End` on CFR->CFR
/// rational scaling; VFR uses frame-boundary mapping).
pub fn map_event_times_transform(
    old_start: AssTime,
    old_end: AssTime,
    input: &Timecodes,
    output: &Timecodes,
) -> (AssTime, AssTime) {
    if let (Some((in_num, in_den)), Some((out_num, out_den))) =
        (input.cfr_rational(), output.cfr_rational())
    {
        let mul = u128::from(in_num).saturating_mul(u128::from(out_den));
        let div = u128::from(in_den).saturating_mul(u128::from(out_num));
        if let Some(raw_start) = u128::from(old_start.as_cs())
            .saturating_mul(mul)
            .checked_div(div)
        {
            let max_cs = u128::from(AssTime::MAX.as_cs());
            let start_cs = raw_start.min(max_cs);
            #[allow(clippy::cast_possible_truncation)]
            let new_start = AssTime::from_cs(start_cs as u32);
            if old_end <= old_start || old_end.as_cs() == 0 {
                return (new_start, new_start);
            }
            let end_cs = (u128::from(old_end.as_cs()).saturating_mul(mul))
                .div_ceil(div)
                .max(start_cs)
                .min(max_cs);
            #[allow(clippy::cast_possible_truncation)]
            let new_end = AssTime::from_cs(end_cs as u32);
            return (new_start, new_end);
        }
    }
    if std::ptr::eq(input, output) || input == output {
        return (old_start, old_end);
    }
    map_event_times(old_start, old_end, input, output)
}

#[inline]
fn apply_transform_in_place<F>(
    sec: &mut ass_core::EventsSection,
    input: &Timecodes,
    output: &Timecodes,
    mut map_times: F,
) -> usize
where
    F: FnMut(AssTime, AssTime) -> (AssTime, AssTime),
{
    let mut changed = 0usize;
    sec.events_mut().for_each(|ev| {
        let old_start = ev.start();
        let old_end = ev.end();
        let (new_start, new_end) = map_times(old_start, old_end);

        let text = ev.text();
        let new_text = if text.as_bytes().contains(&b'{') {
            transform_text_time_tags(
                text,
                old_start.as_ms().cast_signed(),
                old_end.as_ms().cast_signed(),
                new_start.as_ms().cast_signed(),
                new_end.as_ms().cast_signed(),
                input,
                output,
            )
        } else {
            None
        };

        if new_start != old_start || new_end != old_end || new_text.is_some() {
            ev.set_start(new_start);
            ev.set_end(new_end);
            if let Some(txt) = new_text {
                ev.set_text(txt);
            }
            changed += 1;
        }
    });
    changed
}

/// Transforms all events in `script` from `input` timecodes to `output` timecodes (CFR<->VFR),
/// keeping timing locked to video frames and rewriting `\t`/`\move`/`\fad`/`\fade`/`\k` tag times
/// inside `Text`, mutating `script` in place with zero unnecessary event clones.
///
/// Returns the number of events modified.
///
/// # Errors
/// Returns [`FrameToolsError::MissingEventsSection`] if `[Events]` is absent.
pub fn transform_framerate_in_place(
    script: &mut ScriptFile,
    input: &Timecodes,
    output: &Timecodes,
) -> Result<usize, FrameToolsError> {
    let sec = script
        .events_section_mut()
        .ok_or(FrameToolsError::MissingEventsSection)?;
    if is_identity_vfr(input, output) {
        return Ok(0);
    }
    let changed = match FastCfrScale::try_new(input, output) {
        Some(fs) => {
            if let Some(fd) = fs.fast_div {
                apply_transform_in_place(sec, input, output, |s, e| {
                    fs.map_pair_div(fd, s, e)
                        .unwrap_or_else(|| map_event_times_transform(s, e, input, output))
                })
            } else {
                apply_transform_in_place(sec, input, output, |s, e| {
                    fs.map_pair(s, e)
                        .unwrap_or_else(|| map_event_times_transform(s, e, input, output))
                })
            }
        }
        None => apply_transform_in_place(sec, input, output, |s, e| {
            map_event_times_transform(s, e, input, output)
        }),
    };

    Ok(changed)
}

#[inline]
fn build_transform_commands<F>(
    sec: &ass_core::EventsSection,
    input: &Timecodes,
    output: &Timecodes,
    mut map_times: F,
) -> EditCommand
where
    F: FnMut(AssTime, AssTime) -> (AssTime, AssTime),
{
    let mut time_changes = Vec::with_capacity(sec.event_count());
    let mut text_cmds = Vec::new();
    sec.events().enumerate().for_each(|(idx, ev)| {
        let old_start = ev.start();
        let old_end = ev.end();
        let (new_start, new_end) = map_times(old_start, old_end);

        let text = ev.text();
        let new_text = if text.as_bytes().contains(&b'{') {
            transform_text_time_tags(
                text,
                old_start.as_ms().cast_signed(),
                old_end.as_ms().cast_signed(),
                new_start.as_ms().cast_signed(),
                new_end.as_ms().cast_signed(),
                input,
                output,
            )
        } else {
            None
        };

        if new_start != old_start || new_end != old_end {
            time_changes.push(EventTimeChange {
                index: idx,
                before_start: old_start,
                before_end: old_end,
                after_start: new_start,
                after_end: new_end,
            });
        }
        if let Some(txt) = new_text {
            text_cmds.push(EditCommand::ModifyEventText {
                index: idx,
                before: text.to_owned(),
                after: txt,
            });
        }
    });

    if time_changes.is_empty() && text_cmds.is_empty() {
        EditCommand::Batch(Vec::new())
    } else if text_cmds.is_empty() {
        EditCommand::ModifyEventTimes(time_changes)
    } else if time_changes.is_empty() {
        EditCommand::Batch(text_cmds)
    } else {
        let mut cmds = Vec::with_capacity(1 + text_cmds.len());
        cmds.push(EditCommand::ModifyEventTimes(time_changes));
        cmds.extend(text_cmds);
        EditCommand::Batch(cmds)
    }
}

/// Atomic undoable version of Framerate Transform returning an [`EditCommand`].
///
/// # Errors
/// Returns [`FrameToolsError::MissingEventsSection`] if `[Events]` is absent.
pub fn transform_framerate(
    script: &ScriptFile,
    input: &Timecodes,
    output: &Timecodes,
) -> Result<EditCommand, FrameToolsError> {
    let sec = script
        .events_section()
        .ok_or(FrameToolsError::MissingEventsSection)?;
    if is_identity_vfr(input, output) {
        return Ok(EditCommand::Batch(Vec::new()));
    }
    let cmd = match FastCfrScale::try_new(input, output) {
        Some(fs) => {
            if let Some(fd) = fs.fast_div {
                build_transform_commands(sec, input, output, |s, e| {
                    fs.map_pair_div(fd, s, e)
                        .unwrap_or_else(|| map_event_times_transform(s, e, input, output))
                })
            } else {
                build_transform_commands(sec, input, output, |s, e| {
                    fs.map_pair(s, e)
                        .unwrap_or_else(|| map_event_times_transform(s, e, input, output))
                })
            }
        }
        None => build_transform_commands(sec, input, output, |s, e| {
            map_event_times_transform(s, e, input, output)
        }),
    };

    Ok(cmd)
}

/// Snaps selected events (or all events when `selection` is `None`) to exact video frame
/// boundaries in-place using Aegisub's `TimeType::Start` / `TimeType::End` semantics.
///
/// Returns the number of events modified.
///
/// # Errors
/// Returns [`FrameToolsError::MissingEventsSection`] if `[Events]` is absent.
pub fn snap_to_video_frames_in_place(
    script: &mut ScriptFile,
    selection: Option<&[usize]>,
    timecodes: &Timecodes,
) -> Result<usize, FrameToolsError> {
    let sec = script
        .events_section_mut()
        .ok_or(FrameToolsError::MissingEventsSection)?;
    let mut changed = 0usize;

    if let Some(sel) = selection {
        let mut sorted: Vec<usize> = sel.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        let mut sel_cursor = 0usize;
        for (logical_idx, ev) in sec.events_mut().enumerate() {
            if sel_cursor < sorted.len() && sorted[sel_cursor] == logical_idx {
                if snap_one_event(ev, timecodes) {
                    changed += 1;
                }
                sel_cursor += 1;
            }
        }
    } else if let Some(fc) = timecodes.fast_cfr() {
        let limit = fc.max_unclamped_cs();
        sec.events_mut().for_each(|ev| {
            let old_s = ev.start();
            let old_e = ev.end();
            let s_cs = old_s.as_cs();
            let e_cs = old_e.as_cs();
            let (new_s, new_e) = if s_cs <= limit && e_cs <= limit {
                let (ns, ne) = fc.snap_pair_cs_unclamped(s_cs, e_cs);
                (AssTime::from_cs(ns), AssTime::from_cs(ne))
            } else {
                snap_event_times(old_s, old_e, timecodes)
            };
            if new_s != old_s || new_e != old_e {
                ev.set_start(new_s);
                ev.set_end(new_e);
                changed += 1;
            }
        });
    } else {
        sec.events_mut().for_each(|ev| {
            if snap_one_event(ev, timecodes) {
                changed += 1;
            }
        });
    }

    Ok(changed)
}

/// Atomic undoable version of Snap to Video Frame returning an [`EditCommand::Batch`].
///
/// # Errors
/// Returns [`FrameToolsError::MissingEventsSection`] if `[Events]` is absent.
pub fn snap_to_video_frames(
    script: &ScriptFile,
    selection: Option<&[usize]>,
    timecodes: &Timecodes,
) -> Result<EditCommand, FrameToolsError> {
    let sec = script
        .events_section()
        .ok_or(FrameToolsError::MissingEventsSection)?;
    let fast_cfr = timecodes.fast_cfr();
    let push_if_changed = |changes: &mut Vec<EventTimeChange>, idx: usize, ev: &AssEvent| {
        let old_s = ev.start();
        let old_e = ev.end();
        let (new_s, new_e) = if let Some(fc) = fast_cfr {
            let limit = fc.max_unclamped_cs();
            let s_cs = old_s.as_cs();
            let e_cs = old_e.as_cs();
            if s_cs <= limit && e_cs <= limit {
                let (ns, ne) = fc.snap_pair_cs_unclamped(s_cs, e_cs);
                (AssTime::from_cs(ns), AssTime::from_cs(ne))
            } else {
                snap_event_times(old_s, old_e, timecodes)
            }
        } else {
            snap_event_times(old_s, old_e, timecodes)
        };
        if new_s != old_s || new_e != old_e {
            changes.push(EventTimeChange {
                index: idx,
                before_start: old_s,
                before_end: old_e,
                after_start: new_s,
                after_end: new_e,
            });
        }
    };

    let mut changes;
    if let Some(sel) = selection {
        let mut sorted: Vec<usize> = sel.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        changes = Vec::with_capacity(sorted.len());
        let mut sel_cursor = 0usize;
        sec.events().enumerate().for_each(|(idx, ev)| {
            if sel_cursor < sorted.len() && sorted[sel_cursor] == idx {
                push_if_changed(&mut changes, idx, ev);
                sel_cursor += 1;
            }
        });
    } else {
        changes = Vec::with_capacity(sec.event_count());
        sec.events().enumerate().for_each(|(idx, ev)| {
            push_if_changed(&mut changes, idx, ev);
        });
    }
    if changes.is_empty() {
        Ok(EditCommand::Batch(Vec::new()))
    } else {
        Ok(EditCommand::ModifyEventTimes(changes))
    }
}

#[inline]
fn snap_one_event(ev: &mut AssEvent, timecodes: &Timecodes) -> bool {
    let old_s = ev.start();
    let old_e = ev.end();
    let (new_s, new_e) = snap_event_times(old_s, old_e, timecodes);
    if new_s != old_s || new_e != old_e {
        ev.set_start(new_s);
        ev.set_end(new_e);
        true
    } else {
        false
    }
}

/// Makes consecutive selected lines continuous (mirrors Aegisub `src/command/time.cpp`
/// `time/continuous/start` and `time/continuous/end`).
///
/// # Errors
/// Returns [`FrameToolsError::MissingEventsSection`] if `[Events]` is absent.
pub fn make_times_continuous(
    script: &ScriptFile,
    selected: &[usize],
    mode: ContinuousMode,
) -> Result<EditCommand, FrameToolsError> {
    let sec = script
        .events_section()
        .ok_or(FrameToolsError::MissingEventsSection)?;
    let total = sec.event_count();
    if selected.is_empty() || total < 2 {
        return Ok(EditCommand::Batch(Vec::new()));
    }
    let mut strictly_increasing_in_bounds = selected[0] < total;
    if strictly_increasing_in_bounds {
        for w in selected.windows(2) {
            if w[0] >= w[1] || w[1] >= total {
                strictly_increasing_in_bounds = false;
                break;
            }
        }
    }
    let owned_idxs;
    let idxs: &[usize] = if strictly_increasing_in_bounds {
        selected
    } else {
        let mut v: Vec<usize> = selected.iter().copied().filter(|&i| i < total).collect();
        v.sort_unstable();
        v.dedup();
        owned_idxs = v;
        &owned_idxs
    };
    if idxs.is_empty() {
        return Ok(EditCommand::Batch(Vec::new()));
    }

    if idxs.len() == 1 {
        return Ok(make_continuous_single(sec, idxs[0], total, mode));
    }

    Ok(make_continuous_multi(sec, idxs, total, mode))
}

fn make_continuous_single(
    sec: &ass_core::EventsSection,
    idx: usize,
    total: usize,
    mode: ContinuousMode,
) -> EditCommand {
    let mut changes = Vec::new();
    match mode {
        ContinuousMode::ChangeStart => {
            if idx > 0
                && let (Some(prev_ev), Some(cur)) = (sec.get_event(idx - 1), sec.get_event(idx))
            {
                let _ = push_change_start(&mut changes, idx, cur, prev_ev.end());
            }
        }
        ContinuousMode::ChangeEnd => {
            if idx + 1 < total
                && let (Some(cur), Some(next_ev)) = (sec.get_event(idx), sec.get_event(idx + 1))
            {
                push_change_end(&mut changes, idx, cur, next_ev);
            }
        }
    }
    if changes.is_empty() {
        EditCommand::Batch(Vec::new())
    } else {
        EditCommand::ModifyEventTimes(changes)
    }
}

fn make_continuous_multi(
    sec: &ass_core::EventsSection,
    idxs: &[usize],
    total: usize,
    mode: ContinuousMode,
) -> EditCommand {
    let mut changes = Vec::with_capacity(idxs.len() - 1);
    let all_selected = idxs.len() == total;
    match mode {
        ContinuousMode::ChangeStart => {
            if all_selected {
                let mut prev_end: Option<AssTime> = None;
                for (idx, cur) in sec.events().enumerate() {
                    let next_end = if let Some(pe) = prev_end {
                        push_change_start(&mut changes, idx, cur, pe)
                    } else {
                        cur.end()
                    };
                    prev_end = Some(next_end);
                }
            } else {
                // Only adjoin grid-adjacent pairs (i - 1, i) where both rows are selected.
                let mut prev: Option<(usize, AssTime)> = None;
                for &idx in idxs {
                    let Some(cur) = sec.get_event(idx) else {
                        continue;
                    };
                    let next_end = if let Some((prev_idx, prev_end)) = prev
                        && idx == prev_idx + 1
                    {
                        push_change_start(&mut changes, idx, cur, prev_end)
                    } else {
                        cur.end()
                    };
                    prev = Some((idx, next_end));
                }
            }
        }
        ContinuousMode::ChangeEnd => {
            let mut prev: Option<(usize, &AssEvent)> = None;
            if all_selected {
                for (idx, cur) in sec.events().enumerate() {
                    if let Some((prev_idx, prev_ev)) = prev {
                        push_change_end(&mut changes, prev_idx, prev_ev, cur);
                    }
                    prev = Some((idx, cur));
                }
            } else {
                for &idx in idxs {
                    let Some(cur) = sec.get_event(idx) else {
                        continue;
                    };
                    if let Some((prev_idx, prev_ev)) = prev
                        && idx == prev_idx + 1
                    {
                        push_change_end(&mut changes, prev_idx, prev_ev, cur);
                    }
                    prev = Some((idx, cur));
                }
            }
        }
    }
    if changes.is_empty() {
        EditCommand::Batch(Vec::new())
    } else {
        EditCommand::ModifyEventTimes(changes)
    }
}

#[inline]
fn push_change_start(
    changes: &mut Vec<EventTimeChange>,
    idx: usize,
    cur: &AssEvent,
    new_start: AssTime,
) -> AssTime {
    let new_end = cur.end().max(new_start);
    if cur.start() != new_start || cur.end() != new_end {
        changes.push(EventTimeChange {
            index: idx,
            before_start: cur.start(),
            before_end: cur.end(),
            after_start: new_start,
            after_end: new_end,
        });
    }
    new_end
}

#[inline]
fn push_change_end(
    changes: &mut Vec<EventTimeChange>,
    prev_idx: usize,
    prev_ev: &AssEvent,
    cur: &AssEvent,
) {
    let new_start = prev_ev.start();
    let new_end = cur.start().max(new_start);
    if prev_ev.end() != new_end {
        changes.push(EventTimeChange {
            index: prev_idx,
            before_start: prev_ev.start(),
            before_end: prev_ev.end(),
            after_start: new_start,
            after_end: new_end,
        });
    }
}

/// Recombines split adjacent/overlapping subtitle lines (mirrors Aegisub `src/command/edit.cpp`
/// `edit_line_recombine`, "Recombine Lines"):
/// - Sorts selected lines by `(start, end, index)` matching Aegisub.
/// - Merges consecutive lines with identical text & compatible metadata (`Style`, `Name`, `Effect`,
///   `Layer`, `Kind`, `MarginL`, `MarginR`, `MarginV`) whose times touch or overlap (including
///   multi-pass chains of 3+ lines).
/// - Deduplicates two-line split overlaps (`A` + `A\NB`, `A\NB` + `B`, `A\NB` + `A`, `A` + `B\NA`,
///   and `A\NB` + `B\NC`) into clean single lines.
///
/// # Errors
/// Returns [`FrameToolsError::MissingEventsSection`] if `[Events]` is absent.
/// Adaptive-hybrid multi-pass line recombination:
/// - Fast zero-hash inline pass for normal sparse scripts (breaks immediately at `cand.start > cur.end`).
/// - Automatically switches to `O(N)` indexed `(meta, text)` chaining (`IdentityU64Hasher`) if
///   `overlap_probes > 8` indicates dense overlapping lines.
#[allow(clippy::too_many_lines)]
pub fn recombine_lines(
    script: &ScriptFile,
    selected: &[usize],
) -> Result<EditCommand, FrameToolsError> {
    const DENSE_OVERLAP_THRESHOLD: usize = 8;

    let sec = script
        .events_section()
        .ok_or(FrameToolsError::MissingEventsSection)?;
    let evs: Vec<&AssEvent> = sec.events().collect();
    let mut idxs: Vec<usize> = selected
        .iter()
        .copied()
        .filter(|&i| i < evs.len())
        .collect();
    idxs.sort_unstable();
    idxs.dedup();
    if idxs.len() < 2 {
        return Ok(EditCommand::Batch(Vec::new()));
    }

    // Sort by start time (then end time, then original index) to match Aegisub's sort order.
    idxs.sort_by_key(|&i| (evs[i].start(), evs[i].end(), i));

    let mut work: Vec<Option<RecombineWorkItem>> = idxs
        .iter()
        .map(|&i| {
            Some(RecombineWorkItem {
                origin: RecombineOrigin::Existing(i),
                ev: evs[i].clone(),
            })
        })
        .collect();
    let mut next_work: Vec<Option<RecombineWorkItem>> = Vec::with_capacity(work.len());
    let mut dense_items: Vec<RecombineWorkItem> = Vec::new();
    let mut coalesced: Vec<RecombineWorkItem> = Vec::new();
    let mut split_mids: Vec<RecombineWorkItem> = Vec::new();
    let mut buckets: RecombineBuckets = RecombineBuckets::default();
    let mut chain_nodes: Vec<(usize, usize)> = Vec::new();
    let mut split_buckets: RecombineBuckets = RecombineBuckets::default();
    let mut split_nodes: Vec<(usize, usize)> = Vec::new();
    let mut deleted: Vec<(usize, AssEvent)> = Vec::new();
    let mut dense_mode = false;

    let max_passes = work.len();
    let mut work_needs_sort = false;
    for _pass in 0..max_passes {
        let mut changed = false;
        next_work.clear();
        let mut next_needs_sort = false;
        let mut prev_pushed_key: Option<(AssTime, AssTime)> = None;
        let mut push_next = |item: Option<RecombineWorkItem>| {
            if let Some(ref w) = item {
                let k = (w.ev.start(), w.ev.end());
                if let Some(pk) = prev_pushed_key
                    && pk > k
                {
                    next_needs_sort = true;
                }
                prev_pushed_key = Some(k);
            }
            next_work.push(item);
        };

        if !dense_mode {
            if work_needs_sort && work.len() > 1 {
                work.sort_by_key(|it| it.as_ref().map(|w| (w.ev.start(), w.ev.end())));
            }
            let len = work.len();
            let mut i = 0usize;
            while i < len {
                let Some(mut cur) = work[i].take() else {
                    i += 1;
                    continue;
                };

                let mut j = i + 1;
                let mut next_live: Option<usize> = None;
                let mut overlap_probes = 0usize;
                let mut switch_dense = false;
                while j < len {
                    let Some(ref cand) = work[j] else {
                        j += 1;
                        continue;
                    };
                    if cand.ev.start() > cur.ev.end() {
                        if next_live.is_none() {
                            next_live = Some(j);
                        }
                        break;
                    }
                    let can_merge = same_meta(&cur.ev, &cand.ev)
                        && cur.ev.text() == cand.ev.text()
                        && cand.ev.end() >= cur.ev.start();
                    if can_merge {
                        if let Some(removed) = work[j].take() {
                            let a_start = cur.ev.start().min(removed.ev.start());
                            let a_end = cur.ev.end().max(removed.ev.end());
                            cur.ev.set_start(a_start);
                            cur.ev.set_end(a_end);
                            if let RecombineOrigin::Existing(orig_idx) = removed.origin {
                                deleted.push((orig_idx, evs[orig_idx].clone()));
                            }
                            changed = true;
                        }
                    } else {
                        if next_live.is_none() {
                            next_live = Some(j);
                        }
                        if cand.ev.end() >= cur.ev.start() {
                            overlap_probes += 1;
                            if overlap_probes > DENSE_OVERLAP_THRESHOLD {
                                switch_dense = true;
                                break;
                            }
                        }
                    }
                    j += 1;
                }

                if switch_dense {
                    work[i] = Some(cur);
                    dense_mode = true;
                    break;
                }

                let mut s_idx = next_live.unwrap_or_else(|| {
                    let mut scan = j;
                    while scan < len {
                        if work[scan].is_some() {
                            return scan;
                        }
                        scan += 1;
                    }
                    len
                });
                let mut cur_opt = Some(cur);
                let mut did_split = false;
                let mut split_probes = 0usize;
                while s_idx < len {
                    let Some(nxt) = work[s_idx].as_mut() else {
                        s_idx += 1;
                        continue;
                    };
                    let Some(ref mut cur_ref) = cur_opt else {
                        break;
                    };
                    if nxt.ev.start() > cur_ref.ev.end() {
                        break;
                    }
                    split_probes += 1;
                    if split_probes > DENSE_OVERLAP_THRESHOLD + 1 {
                        work[i] = cur_opt.take();
                        dense_mode = true;
                        switch_dense = true;
                        break;
                    }
                    let mut mid_item = None;
                    if try_split_overlap_pair(cur_ref, nxt, &mut mid_item) {
                        push_next(cur_opt.take());
                        if let Some(mid) = mid_item {
                            push_next(Some(mid));
                        }
                        changed = true;
                        did_split = true;
                        break;
                    }
                    s_idx += 1;
                }
                if switch_dense {
                    break;
                }

                if !did_split && let Some(cur_leftover) = cur_opt.take() {
                    push_next(Some(cur_leftover));
                }
                i += 1;
            }
        }

        if dense_mode {
            // O(N log N) sorted-interval merge per `(meta, text)` (updating active interval head
            // in-place when disjoint) + O(N) hash-indexed overlap splitting across intervening lines.
            dense_items.clear();
            dense_items.extend(next_work.drain(..).flatten());
            dense_items.extend(work.drain(..).flatten());
            dense_items.sort_by_key(|it| (it.ev.start(), it.ev.end()));

            coalesced.clear();
            buckets.clear();
            chain_nodes.clear();
            if coalesced.capacity() < dense_items.len() {
                coalesced.reserve(dense_items.len() - coalesced.capacity());
                chain_nodes.reserve(dense_items.len() - chain_nodes.capacity());
                buckets.reserve(dense_items.len());
            }

            for item in dense_items.drain(..) {
                let h = hash_event_merge_key(&item.ev);
                let mut found_node = None;
                let mut node_cursor = buckets.get(&h).copied();
                while let Some(node_idx) = node_cursor {
                    let (c_idx, next_node) = chain_nodes[node_idx];
                    let target = &coalesced[c_idx];
                    if same_meta(&target.ev, &item.ev) && target.ev.text() == item.ev.text() {
                        found_node = Some((node_idx, c_idx));
                        break;
                    }
                    node_cursor = (next_node != usize::MAX).then_some(next_node);
                }
                if let Some((node_idx, c_idx)) = found_node {
                    if item.ev.start() <= coalesced[c_idx].ev.end() {
                        let a_end = coalesced[c_idx].ev.end().max(item.ev.end());
                        coalesced[c_idx].ev.set_end(a_end);
                        if let RecombineOrigin::Existing(orig_idx) = item.origin {
                            deleted.push((orig_idx, evs[orig_idx].clone()));
                        }
                        changed = true;
                    } else {
                        // All later items have start >= item.start > old_end, so replace active head.
                        let new_idx = coalesced.len();
                        coalesced.push(item);
                        chain_nodes[node_idx].0 = new_idx;
                    }
                } else {
                    let new_idx = coalesced.len();
                    coalesced.push(item);
                    let prev = buckets.insert(h, chain_nodes.len()).unwrap_or(usize::MAX);
                    chain_nodes.push((new_idx, prev));
                }
            }

            // Re-sort coalesced intervals before splitting overlapping pairs.
            coalesced.sort_by_key(|it| (it.ev.start(), it.ev.end()));

            split_mids.clear();
            split_buckets.clear();
            split_nodes.clear();
            if split_nodes.capacity() < coalesced.len() {
                split_nodes.reserve(coalesced.len() - split_nodes.capacity());
                split_buckets.reserve(coalesced.len());
            }

            let c_len = coalesced.len();
            for j in 0..c_len {
                let cur_start = coalesced[j].ev.start();
                let split_candidate_idx = find_dense_split_candidate(
                    &coalesced,
                    j,
                    cur_start,
                    &split_buckets,
                    &split_nodes,
                );
                let mut did_split_with_i = None;
                if let Some(i) = split_candidate_idx {
                    let (left, right) = coalesced.split_at_mut(j);
                    let mut mid_item = None;
                    if try_split_overlap_pair(&mut left[i], &mut right[0], &mut mid_item) {
                        if let Some(mid) = mid_item {
                            split_mids.push(mid);
                        }
                        changed = true;
                        did_split_with_i = Some(i);
                    }
                }
                if let Some(i) = did_split_with_i {
                    index_split_item(
                        &coalesced,
                        i,
                        cur_start,
                        &mut split_buckets,
                        &mut split_nodes,
                    );
                }
                index_split_item(
                    &coalesced,
                    j,
                    cur_start,
                    &mut split_buckets,
                    &mut split_nodes,
                );
            }

            next_needs_sort = !split_mids.is_empty();
            next_work.clear();
            next_work.extend(coalesced.drain(..).map(Some));
            next_work.extend(split_mids.drain(..).map(Some));
        }

        work_needs_sort = next_needs_sort;
        std::mem::swap(&mut work, &mut next_work);
        if !changed {
            break;
        }
    }

    let mut mods = Vec::new();
    let mut inserts: Vec<(usize, AssEvent)> = Vec::new();

    for item in work.into_iter().flatten() {
        match item.origin {
            RecombineOrigin::Existing(idx) => {
                if item.ev != *evs[idx] {
                    mods.push(EditCommand::ModifyEvent {
                        index: idx,
                        before: Box::new(evs[idx].clone()),
                        after: Box::new(item.ev),
                    });
                }
            }
            RecombineOrigin::Inserted(anchor_idx) => {
                inserts.push((anchor_idx, item.ev));
            }
        }
    }

    if !deleted.is_empty() {
        deleted.sort_by_key(|(idx, _)| *idx);
        deleted.dedup_by_key(|(idx, _)| *idx);
        let deleted_idxs: Vec<usize> = deleted.iter().map(|(idx, _)| *idx).collect();
        mods.push(EditCommand::DeleteEvents(deleted));
        for (anchor_idx, _) in &mut inserts {
            *anchor_idx -= deleted_idxs.partition_point(|&d| d < *anchor_idx);
        }
    }

    if !inserts.is_empty() {
        // Sort ascending by anchor index and offset each by how many earlier inserts precede
        // it so `InsertEvents` receives strictly ascending final event indices in O(K log K).
        inserts.sort_by_key(|(idx, _)| *idx);
        for (offset, (idx, _)) in inserts.iter_mut().enumerate() {
            *idx += offset;
        }
        mods.push(EditCommand::InsertEvents(inserts));
    }

    Ok(EditCommand::Batch(mods))
}

#[inline]
fn hash_meta_plus_tag_frag(ev: &AssEvent, kind: u8, frag: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325_u64;
    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        h ^= 0xff;
        h = h.wrapping_mul(0x0100_0000_01b3);
    };
    let kind_b = match ev.kind() {
        ass_core::EventKind::Dialogue => 0u8,
        ass_core::EventKind::Comment => 1u8,
    };
    feed(&[kind_b, kind]);
    feed(&ev.layer().to_le_bytes());
    feed(&ev.margin_l().to_le_bytes());
    feed(&ev.margin_r().to_le_bytes());
    feed(&ev.margin_v().to_le_bytes());
    feed(ev.style().as_bytes());
    feed(ev.name().as_bytes());
    feed(ev.effect().as_bytes());
    feed(frag);
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h
}

fn find_in_split_bucket(
    coalesced: &[RecombineWorkItem],
    cur: &RecombineWorkItem,
    hash: u64,
    split_buckets: &RecombineBuckets,
    split_nodes: &[(usize, usize)],
    pred: impl Fn(&RecombineWorkItem) -> bool,
) -> Option<usize> {
    let mut node_cursor = split_buckets.get(&hash).copied();
    while let Some(node_idx) = node_cursor {
        let (cand_idx, next_node) = split_nodes[node_idx];
        let cand = &coalesced[cand_idx];
        if cand.ev.end() >= cur.ev.start() && same_meta(&cand.ev, &cur.ev) && pred(cand) {
            return Some(cand_idx);
        }
        node_cursor = (next_node != usize::MAX).then_some(next_node);
    }
    None
}

#[inline]
fn event_body_parts(text: &str) -> (&str, &str) {
    let plen = ass_core::extradata::event_extradata_prefix_len(text);
    text.split_at(plen)
}

#[inline]
fn set_text_with_prefix(ev: &mut AssEvent, prefix: &str, body: &str) {
    if prefix.is_empty() {
        ev.set_text(body);
    } else {
        let mut out = String::with_capacity(prefix.len() + body.len());
        out.push_str(prefix);
        out.push_str(body);
        ev.set_text(out);
    }
}

fn find_dense_split_candidate(
    coalesced: &[RecombineWorkItem],
    j: usize,
    _cur_start: ass_core::AssTime,
    split_buckets: &RecombineBuckets,
    split_nodes: &[(usize, usize)],
) -> Option<usize> {
    let cur = &coalesced[j];
    let (_, text) = event_body_parts(cur.ev.text());
    if text.is_empty() {
        return None;
    }

    // 1) Earlier item has `A\N...` or `...\NA` matching current whole `text` (`Case 2c` / `2d`).
    let hash_prefix = hash_meta_plus_tag_frag(&cur.ev, 1, text.as_bytes());
    if let Some(hit) = find_in_split_bucket(
        coalesced,
        cur,
        hash_prefix,
        split_buckets,
        split_nodes,
        |c| {
            let (_, cb) = event_body_parts(c.ev.text());
            cb.strip_prefix(text)
                .is_some_and(|rest| rest.strip_prefix(r"\N").is_some_and(|s| !s.is_empty()))
        },
    ) {
        return Some(hit);
    }
    let hash_suffix = hash_meta_plus_tag_frag(&cur.ev, 2, text.as_bytes());
    if let Some(hit) = find_in_split_bucket(
        coalesced,
        cur,
        hash_suffix,
        split_buckets,
        split_nodes,
        |c| {
            let (_, cb) = event_body_parts(c.ev.text());
            cb.strip_suffix(text)
                .is_some_and(|rest| rest.strip_suffix(r"\N").is_some_and(|s| !s.is_empty()))
        },
    ) {
        return Some(hit);
    }

    // 2) Current item has `\N`: match earlier whole `A` (`Case 2a` / `2b`) or `P\NA` (`Case 2e`).
    if let Some((first, second)) = text.split_once(r"\N")
        && !first.is_empty()
        && !second.is_empty()
    {
        let h_whole_first = hash_meta_plus_tag_frag(&cur.ev, 0, first.as_bytes());
        if let Some(hit) = find_in_split_bucket(
            coalesced,
            cur,
            h_whole_first,
            split_buckets,
            split_nodes,
            |c| event_body_parts(c.ev.text()).1 == first,
        ) {
            return Some(hit);
        }
        let h_second = hash_meta_plus_tag_frag(&cur.ev, 3, first.as_bytes());
        if let Some(hit) =
            find_in_split_bucket(coalesced, cur, h_second, split_buckets, split_nodes, |c| {
                event_body_parts(c.ev.text())
                    .1
                    .split_once(r"\N")
                    .is_some_and(|(cf, cs)| !cf.is_empty() && cs == first)
            })
        {
            return Some(hit);
        }
    }
    if let Some((before_last, last)) = text.rsplit_once(r"\N")
        && !before_last.is_empty()
        && !last.is_empty()
    {
        let h_whole_last = hash_meta_plus_tag_frag(&cur.ev, 0, last.as_bytes());
        if let Some(hit) = find_in_split_bucket(
            coalesced,
            cur,
            h_whole_last,
            split_buckets,
            split_nodes,
            |c| event_body_parts(c.ev.text()).1 == last,
        ) {
            return Some(hit);
        }
    }

    None
}

fn insert_split_key(
    coalesced: &[RecombineWorkItem],
    idx: usize,
    cur_start: ass_core::AssTime,
    hash: u64,
    split_buckets: &mut RecombineBuckets,
    split_nodes: &mut Vec<(usize, usize)>,
) {
    let mut cursor = split_buckets.get(&hash).copied();
    while let Some(node_idx) = cursor {
        let (cand_idx, next_node) = split_nodes[node_idx];
        if cand_idx == idx || coalesced[cand_idx].ev.end() < cur_start {
            split_nodes[node_idx].0 = idx;
            return;
        }
        cursor = (next_node != usize::MAX).then_some(next_node);
    }
    let prev = split_buckets
        .insert(hash, split_nodes.len())
        .unwrap_or(usize::MAX);
    split_nodes.push((idx, prev));
}

fn index_split_item(
    coalesced: &[RecombineWorkItem],
    idx: usize,
    cur_start: ass_core::AssTime,
    split_buckets: &mut RecombineBuckets,
    split_nodes: &mut Vec<(usize, usize)>,
) {
    let item = &coalesced[idx];
    let (_, text) = event_body_parts(item.ev.text());
    if text.is_empty() {
        return;
    }
    let h_whole = hash_meta_plus_tag_frag(&item.ev, 0, text.as_bytes());
    insert_split_key(
        coalesced,
        idx,
        cur_start,
        h_whole,
        split_buckets,
        split_nodes,
    );
    if let Some((first, second)) = text.split_once(r"\N")
        && !first.is_empty()
        && !second.is_empty()
    {
        let h_pfx = hash_meta_plus_tag_frag(&item.ev, 1, first.as_bytes());
        insert_split_key(coalesced, idx, cur_start, h_pfx, split_buckets, split_nodes);
        let h_sec = hash_meta_plus_tag_frag(&item.ev, 3, second.as_bytes());
        insert_split_key(coalesced, idx, cur_start, h_sec, split_buckets, split_nodes);
    }
    if let Some((before_last, last)) = text.rsplit_once(r"\N")
        && !before_last.is_empty()
        && !last.is_empty()
    {
        let h_sfx = hash_meta_plus_tag_frag(&item.ev, 2, last.as_bytes());
        insert_split_key(coalesced, idx, cur_start, h_sfx, split_buckets, split_nodes);
    }
}

#[derive(Default)]
struct IdentityU64Hasher(u64);

impl std::hash::Hasher for IdentityU64Hasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3) ^ u64::from(b);
        }
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = i;
    }
}

type RecombineBuckets =
    std::collections::HashMap<u64, usize, std::hash::BuildHasherDefault<IdentityU64Hasher>>;

enum RecombineOrigin {
    Existing(usize),
    Inserted(usize),
}

struct RecombineWorkItem {
    origin: RecombineOrigin,
    ev: AssEvent,
}

#[inline]
fn try_split_prefix_or_suffix_overlap(
    cur: &mut RecombineWorkItem,
    nxt: &mut RecombineWorkItem,
    a_prefix: &str,
    b_prefix: &str,
    comb_start: AssTime,
    comb_end: AssTime,
) -> bool {
    let (_, a_str) = event_body_parts(cur.ev.text());
    let (_, b_str) = event_body_parts(nxt.ev.text());

    // Case 2a: `A` + `A\NB` -> extend `A` to `comb_start..comb_end`, trim `b` to `B`.
    if let Some(rest) = b_str.strip_prefix(a_str)
        && let Some(b_only) = rest.strip_prefix(r"\N")
        && !b_only.is_empty()
    {
        let b_owned = b_only.to_owned();
        cur.ev.set_start(comb_start);
        cur.ev.set_end(comb_end);
        set_text_with_prefix(&mut nxt.ev, b_prefix, &b_owned);
        return true;
    }
    // Case 2b: `A` + `B\NA` -> extend `A` to `comb_start..comb_end`, trim `b` to `B`.
    if let Some(rest) = b_str.strip_suffix(a_str)
        && let Some(b_only) = rest.strip_suffix(r"\N")
        && !b_only.is_empty()
    {
        let b_owned = b_only.to_owned();
        cur.ev.set_start(comb_start);
        cur.ev.set_end(comb_end);
        set_text_with_prefix(&mut nxt.ev, b_prefix, &b_owned);
        return true;
    }
    // Case 2c: `A\NB` + `B` -> trim `a` to `A`, extend `b` to `comb_start..comb_end`.
    if let Some(rest) = a_str.strip_suffix(b_str)
        && let Some(a_only) = rest.strip_suffix(r"\N")
        && !a_only.is_empty()
    {
        let a_owned = a_only.to_owned();
        set_text_with_prefix(&mut cur.ev, a_prefix, &a_owned);
        nxt.ev.set_start(comb_start);
        nxt.ev.set_end(comb_end);
        return true;
    }
    // Case 2d: `A\NB` + `A` -> trim `a` to `B`, extend `b` to `comb_start..comb_end`.
    if let Some(rest) = a_str.strip_prefix(b_str)
        && let Some(a_only) = rest.strip_prefix(r"\N")
        && !a_only.is_empty()
    {
        let a_owned = a_only.to_owned();
        set_text_with_prefix(&mut cur.ev, a_prefix, &a_owned);
        nxt.ev.set_start(comb_start);
        nxt.ev.set_end(comb_end);
        return true;
    }
    false
}

#[inline]
fn try_split_overlap_pair(
    cur: &mut RecombineWorkItem,
    nxt: &mut RecombineWorkItem,
    mid_out: &mut Option<RecombineWorkItem>,
) -> bool {
    let (a_prefix, a_str) = event_body_parts(cur.ev.text());
    let (b_prefix, b_str) = event_body_parts(nxt.ev.text());
    let overlaps = !a_str.is_empty()
        && !b_str.is_empty()
        && same_meta(&cur.ev, &nxt.ev)
        && nxt.ev.start() <= cur.ev.end()
        && nxt.ev.end() >= cur.ev.start();
    if !overlaps || !(a_str.contains(r"\N") || b_str.contains(r"\N")) {
        return false;
    }
    let a_prefix_owned = (!a_prefix.is_empty()).then(|| a_prefix.to_owned());
    let b_prefix_owned = (!b_prefix.is_empty()).then(|| b_prefix.to_owned());
    let comb_start = cur.ev.start().min(nxt.ev.start());
    let comb_end = cur.ev.end().max(nxt.ev.end());

    if try_split_prefix_or_suffix_overlap(
        cur,
        nxt,
        a_prefix_owned.as_deref().unwrap_or(""),
        b_prefix_owned.as_deref().unwrap_or(""),
        comb_start,
        comb_end,
    ) {
        return true;
    }

    let (_, a_str) = event_body_parts(cur.ev.text());
    let (_, b_str) = event_body_parts(nxt.ev.text());
    // Case 2e: `A\NB` + `B\NC` -> `A` (a.start..a.end), `B` (comb_start..comb_end), `C` (b.start..b.end).
    if let Some((a_first, a_second)) = a_str.split_once(r"\N")
        && let Some((b_first, b_second)) = b_str.split_once(r"\N")
        && a_second == b_first
        && !a_first.is_empty()
        && !a_second.is_empty()
        && !b_second.is_empty()
    {
        let a_first_owned = a_first.to_owned();
        let a_second_owned = a_second.to_owned();
        let b_second_owned = b_second.to_owned();
        let mut mid_ev = cur.ev.clone_with_new_id();
        mid_ev.set_start(comb_start);
        mid_ev.set_end(comb_end);
        mid_ev.set_text(a_second_owned);
        set_text_with_prefix(
            &mut cur.ev,
            a_prefix_owned.as_deref().unwrap_or(""),
            &a_first_owned,
        );
        set_text_with_prefix(
            &mut nxt.ev,
            b_prefix_owned.as_deref().unwrap_or(""),
            &b_second_owned,
        );
        let insert_anchor = match nxt.origin {
            RecombineOrigin::Existing(idx) | RecombineOrigin::Inserted(idx) => idx,
        };
        *mid_out = Some(RecombineWorkItem {
            origin: RecombineOrigin::Inserted(insert_anchor),
            ev: mid_ev,
        });
        return true;
    }
    false
}

#[inline]
fn hash_event_merge_key(ev: &AssEvent) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325_u64;
    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        h ^= 0xff;
        h = h.wrapping_mul(0x0100_0000_01b3);
    };
    let kind_b = match ev.kind() {
        ass_core::EventKind::Dialogue => 0u8,
        ass_core::EventKind::Comment => 1u8,
    };
    feed(&[kind_b]);
    feed(&ev.layer().to_le_bytes());
    feed(&ev.margin_l().to_le_bytes());
    feed(&ev.margin_r().to_le_bytes());
    feed(&ev.margin_v().to_le_bytes());
    feed(ev.style().as_bytes());
    feed(ev.name().as_bytes());
    feed(ev.effect().as_bytes());
    feed(ev.text().as_bytes());
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h
}

#[inline]
fn same_meta(a: &AssEvent, b: &AssEvent) -> bool {
    a.kind() == b.kind()
        && a.style() == b.style()
        && a.name() == b.name()
        && a.effect() == b.effect()
        && a.layer() == b.layer()
        && a.margin_l() == b.margin_l()
        && a.margin_r() == b.margin_r()
        && a.margin_v() == b.margin_v()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn framerate_transform_rewrites_event_and_tag_times() {
        let mut script = ass_core::parse_ass(
            "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{\\fad(200,300)\\t(0,500,\\fs60)\\k50}Hi{\\k50}ya\n",
        )
        .value;

        let in_tc = Timecodes::from_cfr(24, 1).expect("24");
        let out_tc = Timecodes::from_cfr(48, 1).expect("48"); // 2x speed -> half timestamps

        let cmd = transform_framerate(&script, &in_tc, &out_tc).expect("tf");
        cmd.apply(&mut script).expect("apply");

        let ev = script.events().next().expect("ev");
        // 1.00 s at 24fps = frame 24 -> 0.50 s at 48fps
        assert!((i64::from(ev.start().as_cs()) - 50).abs() <= 2);
        assert!((i64::from(ev.end().as_cs()) - 100).abs() <= 2);
        assert!(ev.text().contains(r"\fad(100,150)"));
        assert!(ev.text().contains(r"\t(0,250,\fs60)"));
        assert!(ev.text().contains(r"\k25"));
    }

    #[test]
    fn transform_framerate_undo_redo_roundtrip_plain_and_tagged() {
        let orig = ass_core::parse_ass(
            "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
             Dialogue: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,,Origin untouched\n\
             Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Plain line\n\
             Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{\\fad(200,300)\\k50}Tagged\n",
        )
        .value;
        let in_tc = Timecodes::from_cfr(24, 1).expect("24");
        let out_tc = Timecodes::from_cfr(48, 1).expect("48");

        let mut expected = orig.clone();
        transform_framerate_in_place(&mut expected, &in_tc, &out_tc).expect("in_place");

        let mut script = orig.clone();
        let cmd = transform_framerate(&script, &in_tc, &out_tc).expect("tf");
        cmd.apply(&mut script).expect("apply");
        assert_eq!(script, expected);

        cmd.revert(&mut script).expect("revert");
        assert_eq!(script, orig);

        cmd.apply(&mut script).expect("redo");
        assert_eq!(script, expected);

        // Plain-only script returns single ModifyEventTimes; no-op returns empty Batch.
        let plain_only = ass_core::parse_ass(
            "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
             Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Plain line\n",
        )
        .value;
        let plain_cmd = transform_framerate(&plain_only, &in_tc, &out_tc).expect("plain tf");
        assert!(matches!(plain_cmd, EditCommand::ModifyEventTimes(_)));
        let noop_cmd = transform_framerate(&plain_only, &in_tc, &in_tc).expect("noop tf");
        assert!(matches!(noop_cmd, EditCommand::Batch(ref v) if v.is_empty()));
    }

    #[test]
    fn tag_time_handles_comments_floats_unmatched_parens_negative_ms_and_no_false_dirty() {
        let tc24 = Timecodes::from_cfr(24, 1).expect("24");
        let tc48 = Timecodes::from_cfr(48, 1).expect("48");

        // Identity transform must return None (no false dirtying).
        assert_eq!(
            transform_text_time_tags(
                r"{\fad(100,200)\t(0,500,\fs60)\k50}Hi",
                1000,
                2000,
                1000,
                2000,
                &tc24,
                &tc24,
            ),
            None
        );

        // Long (> 160-byte) unchanged \fade and \move must also return None (no false dirtying).
        let long_num = "0".repeat(80);
        let long_fade = format!("{{\\fade({long_num},{long_num},{long_num},100,200,300,400)}}Hi");
        assert_eq!(
            transform_text_time_tags(&long_fade, 1000, 2000, 1000, 2000, &tc24, &tc24),
            None
        );
        let long_move =
            format!("{{\\move({long_num},{long_num},{long_num},{long_num},100,200)}}Hi");
        assert_eq!(
            transform_text_time_tags(&long_move, 1000, 2000, 1000, 2000, &tc24, &tc24),
            None
        );

        // Trailing comment, float timestamps, and unmatched `(` before valid tag.
        let rewritten = transform_text_time_tags(
            r"{bad(\fad(100.0,200.0) comment\k50}Hi",
            1000,
            2000,
            500,
            1000,
            &tc24,
            &tc48,
        )
        .expect("rewritten");
        assert_eq!(rewritten, r"{bad(\fad(51,100) comment\k25}Hi");

        // Negative t_ms scales linearly without clamping to 0.
        assert_eq!(convert_time_ms(-42, &tc24, &tc48), -21);
    }

    #[test]
    fn snap_continuous_and_recombine_work() {
        let mut script = ass_core::parse_ass(
            "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.01,0:00:02.02,Default,,0,0,0,,Same\nDialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,Same\nDialogue: 0,0:00:03.50,0:00:04.50,Default,,0,0,0,,Next\n",
        )
        .value;

        let tc = Timecodes::from_cfr(24_000, 1_001).expect("ntsc");
        snap_to_video_frames_in_place(&mut script, None, &tc).expect("snap");

        let cont =
            make_times_continuous(&script, &[0, 1, 2], ContinuousMode::ChangeStart).expect("cont");
        cont.apply(&mut script).expect("apply cont");

        let rec = recombine_lines(&script, &[0, 1, 2]).expect("rec");
        rec.apply(&mut script).expect("apply rec");
        assert_eq!(script.events().count(), 2);
        assert_eq!(script.events().next().expect("e0").text(), "Same");
    }

    #[test]
    fn zero_duration_at_origin_stays_zero_and_spaced_tags_rewrite_safely() {
        let mut script = ass_core::parse_ass(
            "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,,Note\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{\\fad(200,300) \\t(0,500,\\fs60) }Hi\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{\\t(9223372036854775807,0,\\fs10)\\k9223372036854775807}Big\n",
        )
        .value;
        let tc24 = Timecodes::from_cfr(24, 1).expect("24");
        let tc48 = Timecodes::from_cfr(48, 1).expect("48");

        snap_to_video_frames_in_place(&mut script, Some(&[0]), &tc24).expect("snap");
        let ev0 = script.events().next().expect("ev0");
        assert_eq!(ev0.start().as_cs(), 0);
        assert_eq!(ev0.end().as_cs(), 0);

        transform_framerate_in_place(&mut script, &tc24, &tc48).expect("tf");
        let evs: Vec<&AssEvent> = script.events().collect();
        assert_eq!(evs[0].start().as_cs(), 0);
        assert_eq!(evs[0].end().as_cs(), 0);
        assert!(evs[1].text().contains(r"\fad(100,150) "));
        assert!(evs[1].text().contains(r"\t(0,250,\fs60) "));
    }

    #[test]
    fn recombine_handles_3_chain_out_of_order_and_ab_bc_split() {
        // 3-line identical chain + disjoint out-of-order pair (must NOT delete) + A\NB + B\NC.
        let mut script = ass_core::parse_ass(
            "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Chain\nDialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,Chain\nDialogue: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,Chain\nDialogue: 0,0:00:10.00,0:00:12.00,Default,,0,0,0,,Disjoint\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Disjoint\nDialogue: 0,0:00:20.00,0:00:22.00,Default,,0,0,0,,A\\NB\nDialogue: 0,0:00:22.00,0:00:24.00,Default,,0,0,0,,B\\NC\n",
        )
        .value;
        let cmd = recombine_lines(&script, &[0, 1, 2, 3, 4, 5, 6]).expect("recombine");
        cmd.apply(&mut script).expect("apply");
        let texts: Vec<&str> = script.events().map(AssEvent::text).collect();
        assert_eq!(texts, vec!["Chain", "Disjoint", "Disjoint", "A", "B", "C"]);
        let evs: Vec<&AssEvent> = script.events().collect();
        assert_eq!((evs[0].start().as_cs(), evs[0].end().as_cs()), (100, 400));
        assert_eq!((evs[4].start().as_cs(), evs[4].end().as_cs()), (2000, 2400));
    }

    #[test]
    fn recombine_same_index_insert_and_delete_preserves_inserted_and_undoes_cleanly() {
        // Pass 1 splits A\NB (idx 1, 0..2s) + B\NB (idx 0, 2..4s) -> [Existing(1): A,
        // Inserted(0): B (0..4s), Existing(0): B (2..4s)].
        // Pass 2 merges Existing(0): B into Inserted(0): B -> emits BOTH Delete(0) and Insert(0).
        // Delete(0) must run before Insert(0) so B is preserved and revert restores the original.
        let mut script = ass_core::parse_ass(
            "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:02.00,0:00:04.00,Default,,0,0,0,,B\\NB\nDialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,A\\NB\n",
        )
        .value;
        let orig_texts: Vec<String> = script.events().map(|e| e.text().to_owned()).collect();
        let cmd = recombine_lines(&script, &[0, 1]).expect("recombine");
        cmd.apply(&mut script).expect("apply");
        let after_texts: Vec<&str> = script.events().map(AssEvent::text).collect();
        assert_eq!(after_texts, vec!["B", "A"]);

        // Undo must restore the exact original script.
        cmd.revert(&mut script).expect("revert");
        let reverted_texts: Vec<String> = script.events().map(|e| e.text().to_owned()).collect();
        assert_eq!(reverted_texts, orig_texts);
    }

    #[test]
    fn recombine_respects_margins_multipass_and_2c_bounds() {
        // Different margins must not merge; A + A\NB + B must recombine in 2 passes; empty text ignored.
        let mut script = ass_core::parse_ass(
            "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,A\nDialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,A\\NB\nDialogue: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,B\nDialogue: 0,0:00:05.00,0:00:06.00,Default,,10,0,0,,DiffMargin\nDialogue: 0,0:00:06.00,0:00:07.00,Default,,20,0,0,,DiffMargin\n",
        )
        .value;
        recombine_lines(&script, &[0, 1, 2, 3, 4])
            .expect("rec")
            .apply(&mut script)
            .expect("apply");
        let evs: Vec<&AssEvent> = script.events().collect();
        assert_eq!(evs.len(), 4);
        assert_eq!(evs[0].text(), "A");
        assert_eq!((evs[0].start().as_cs(), evs[0].end().as_cs()), (100, 300));
        assert_eq!(evs[1].text(), "B");
        assert_eq!((evs[1].start().as_cs(), evs[1].end().as_cs()), (200, 400));
    }

    #[test]
    fn make_times_continuous_never_creates_inverted_start_end() {
        let mut script = ass_core::parse_ass(
            "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:05.00,Default,,0,0,0,,L0\nDialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,L1\nDialogue: 0,0:00:04.00,0:00:06.00,Default,,0,0,0,,L2\n",
        )
        .value;
        let mut s_start = script.clone();
        make_times_continuous(&s_start, &[0, 1, 2], ContinuousMode::ChangeStart)
            .expect("cs")
            .apply(&mut s_start)
            .expect("apply");
        for ev in s_start.events() {
            assert!(ev.start() <= ev.end());
        }

        make_times_continuous(&script, &[0, 1, 2], ContinuousMode::ChangeEnd)
            .expect("ce")
            .apply(&mut script)
            .expect("apply");
        for ev in script.events() {
            assert!(ev.start() <= ev.end());
        }
    }

    #[test]
    fn snap_cs_matches_timecodes_across_common_and_pow2_rates() {
        for (num, den) in [(24_000, 1_001), (25, 1), (30_000, 1_001), (60, 1), (64, 1)] {
            let tc = Timecodes::from_cfr(num, den).expect("cfr");
            for cs in (0..2_000u32).step_by(7) {
                let s = AssTime::from_cs(cs);
                let e = AssTime::from_cs(cs + 45);
                assert_eq!(snap_event_times(s, e, &tc), map_event_times(s, e, &tc, &tc));
            }
        }
    }

    #[test]
    fn snap_in_place_matches_undoable_across_cfr_vfr_and_selections() {
        let base = ass_core::parse_ass(
            "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,,Zero\nDialogue: 0,0:00:01.01,0:00:02.02,Default,,0,0,0,,One\nDialogue: 0,0:00:03.33,0:00:04.44,Default,,0,0,0,,Two\n",
        )
        .value;
        let cfr = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let vfr = Timecodes::from_vfr_ms((0..200i64).map(|i| i * 41).collect()).expect("vfr");
        for tc in [&cfr, &vfr] {
            for sel in [None, Some(&[2usize, 0, 2, 99][..])] {
                let mut a = base.clone();
                let mut b = base.clone();
                snap_to_video_frames_in_place(&mut a, sel, tc).expect("in_place");
                snap_to_video_frames(&b, sel, tc)
                    .expect("undoable")
                    .apply(&mut b)
                    .expect("apply");
                let times_a: Vec<(AssTime, AssTime)> =
                    a.events().map(|e| (e.start(), e.end())).collect();
                let times_b: Vec<(AssTime, AssTime)> =
                    b.events().map(|e| (e.start(), e.end())).collect();
                assert_eq!(times_a, times_b);
            }
        }
    }

    #[test]
    fn fast_cfr_scale_matches_map_event_times_transform_bit_for_bit() {
        let rates = [
            (24_000, 1_001),
            (25, 1),
            (30_000, 1_001),
            (50, 1),
            (60, 1),
            (64, 1),
            (24, 1),
        ];
        for &(in_num, in_den) in &rates {
            let tc_in = Timecodes::from_cfr(in_num, in_den).expect("tc_in");
            for &(out_num, out_den) in &rates {
                let tc_out = Timecodes::from_cfr(out_num, out_den).expect("tc_out");
                let scale = FastCfrScale::try_new(&tc_in, &tc_out).expect("fast scale");
                for &s_cs in &[0u32, 1, 7, 100, 4_200, 123_456, 3_599_900, 3_599_999] {
                    for &e_cs in &[
                        0u32,
                        s_cs,
                        s_cs.saturating_add(1),
                        s_cs.saturating_add(375),
                        3_599_999,
                    ] {
                        let s = AssTime::from_cs(s_cs);
                        let e = AssTime::from_cs(e_cs);
                        let fast = scale.map_pair(s, e).expect("in range");
                        let exact = map_event_times_transform(s, e, &tc_in, &tc_out);
                        assert_eq!(
                            fast, exact,
                            "mismatch {in_num}/{in_den} -> {out_num}/{out_den} at ({s_cs},{e_cs})"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn w14_6b_ui_65_recombine_many_inserts_emits_single_insert_events_command() {
        use ass_core::EventEntry;

        let mut script = ScriptFile::new_default();
        let mut initial = Vec::new();
        let pair_count = 500u32;
        for p in 0..pair_count {
            let base_cs = p * 200;
            initial.push(EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(base_cs),
                AssTime::from_cs(base_cs + 100),
                "Left\\NMid",
            )));
            initial.push(EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(base_cs + 50),
                AssTime::from_cs(base_cs + 150),
                "Mid\\NRight",
            )));
        }
        script.ensure_events_section_mut().set_entries(initial);
        let selected: Vec<usize> = (0..(pair_count as usize * 2)).collect();
        let cmd = recombine_lines(&script, &selected).expect("recombine_lines");
        let EditCommand::Batch(ref steps) = cmd else {
            panic!("expected Batch command");
        };
        let insert_events_cmds = steps
            .iter()
            .filter(|c| matches!(c, EditCommand::InsertEvents(_)))
            .count();
        let single_insert_cmds = steps
            .iter()
            .filter(|c| matches!(c, EditCommand::InsertEvent { .. }))
            .count();
        assert_eq!(
            insert_events_cmds, 1,
            "must coalesce inserts into 1 InsertEvents"
        );
        assert_eq!(single_insert_cmds, 0, "must not emit per-item InsertEvent");

        let mut copy = script.clone();
        cmd.apply(&mut copy).expect("apply batch");
        assert_eq!(copy.events().count(), (pair_count as usize) * 3);
        let texts: Vec<&str> = copy.events().take(3).map(AssEvent::text).collect();
        assert_eq!(texts, vec!["Left", "Mid", "Right"]);
        cmd.revert(&mut copy).expect("revert batch");
        assert_eq!(copy.events().count(), (pair_count as usize) * 2);
    }

    #[test]
    fn continuous_start_single_row_uses_previous_row_end() {
        let mut script = ass_core::parse_ass(
            "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.50,Default,,0,0,0,,L0\nDialogue: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,L1\nDialogue: 0,0:00:05.00,0:00:06.00,Default,,0,0,0,,L2\n",
        )
        .value;

        // Selecting row 0 alone has no previous row -> no-op.
        let noop = make_times_continuous(&script, &[0], ContinuousMode::ChangeStart).expect("row0");
        assert!(matches!(noop, EditCommand::Batch(v) if v.is_empty()));

        // Selecting row 1 alone sets row 1 start to row 0's end (2.50), keeping row 2 untouched.
        make_times_continuous(&script, &[1], ContinuousMode::ChangeStart)
            .expect("row1")
            .apply(&mut script)
            .expect("apply");
        let times: Vec<(u32, u32)> = script
            .events()
            .map(|e| (e.start().as_cs(), e.end().as_cs()))
            .collect();
        assert_eq!(times, vec![(100, 250), (250, 400), (500, 600)]);

        // When previous row's end exceeds selected row's end, end is clamped to new_start.
        let mut clamped = ass_core::parse_ass(
            "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:05.00,Default,,0,0,0,,L0\nDialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,L1\n",
        )
        .value;
        make_times_continuous(&clamped, &[1], ContinuousMode::ChangeStart)
            .expect("clamp")
            .apply(&mut clamped)
            .expect("apply clamp");
        let ev1 = clamped.events().nth(1).expect("ev1");
        assert_eq!((ev1.start().as_cs(), ev1.end().as_cs()), (500, 500));
    }

    #[test]
    fn continuous_end_single_row_uses_next_row_start() {
        let mut script = ass_core::parse_ass(
            "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,L0\nDialogue: 0,0:00:03.00,0:00:03.50,Default,,0,0,0,,L1\nDialogue: 0,0:00:05.00,0:00:06.00,Default,,0,0,0,,L2\n",
        )
        .value;

        // Selecting last row alone has no next row -> no-op.
        let noop = make_times_continuous(&script, &[2], ContinuousMode::ChangeEnd).expect("last");
        assert!(matches!(noop, EditCommand::Batch(v) if v.is_empty()));

        // Selecting row 1 alone sets row 1 end to row 2's start (5.00).
        make_times_continuous(&script, &[1], ContinuousMode::ChangeEnd)
            .expect("row1")
            .apply(&mut script)
            .expect("apply");
        let times: Vec<(u32, u32)> = script
            .events()
            .map(|e| (e.start().as_cs(), e.end().as_cs()))
            .collect();
        assert_eq!(times, vec![(100, 200), (300, 500), (500, 600)]);

        // When next row starts before selected row's start, end clamps to row.start (non-inverted).
        let mut clamped = ass_core::parse_ass(
            "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:04.00,0:00:06.00,Default,,0,0,0,,L0\nDialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,L1\n",
        )
        .value;
        make_times_continuous(&clamped, &[0], ContinuousMode::ChangeEnd)
            .expect("clamp")
            .apply(&mut clamped)
            .expect("apply clamp");
        let ev0 = clamped.events().next().expect("ev0");
        assert_eq!((ev0.start().as_cs(), ev0.end().as_cs()), (400, 400));
    }

    #[test]
    fn continuous_noncontiguous_selection_does_not_bridge_gaps() {
        let base = ass_core::parse_ass(
            "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.50,0:00:01.00,Default,,0,0,0,,L0\nDialogue: 0,0:00:01.50,0:00:02.00,Default,,0,0,0,,L1\nDialogue: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,L2\nDialogue: 0,0:00:05.00,0:00:06.00,Default,,0,0,0,,L3\nDialogue: 0,0:00:07.00,0:00:08.00,Default,,0,0,0,,L4\n",
        )
        .value;

        // Selecting rows 1 and 3 only (skipping row 2) must leave everything unchanged in both modes.
        let gap_start =
            make_times_continuous(&base, &[1, 3], ContinuousMode::ChangeStart).expect("cs gap");
        assert!(matches!(gap_start, EditCommand::Batch(v) if v.is_empty()));
        let gap_end =
            make_times_continuous(&base, &[1, 3], ContinuousMode::ChangeEnd).expect("ce gap");
        assert!(matches!(gap_end, EditCommand::Batch(v) if v.is_empty()));

        // Selecting [0, 1, 3, 4] adjoins (0, 1) and (3, 4) independently without bridging (1, 3).
        let mut s_start = base.clone();
        make_times_continuous(&s_start, &[3, 0, 4, 1], ContinuousMode::ChangeStart)
            .expect("cs runs")
            .apply(&mut s_start)
            .expect("apply cs runs");
        let start_times: Vec<(u32, u32)> = s_start
            .events()
            .map(|e| (e.start().as_cs(), e.end().as_cs()))
            .collect();
        assert_eq!(
            start_times,
            vec![(50, 100), (100, 200), (300, 400), (500, 600), (600, 800)]
        );

        let mut s_end = base;
        make_times_continuous(&s_end, &[0, 1, 3, 4], ContinuousMode::ChangeEnd)
            .expect("ce runs")
            .apply(&mut s_end)
            .expect("apply ce runs");
        let end_times: Vec<(u32, u32)> = s_end
            .events()
            .map(|e| (e.start().as_cs(), e.end().as_cs()))
            .collect();
        assert_eq!(
            end_times,
            vec![(50, 150), (150, 200), (300, 400), (500, 700), (700, 800)]
        );
    }

    #[test]
    fn recombine_double_does_not_duplicate_extradata_prefix_onto_new_split_event() {
        let mut script = ScriptFile::new_default();
        script.ensure_events_section_mut().set_entries(vec![
            ass_core::EventEntry::Event(AssEvent::dialogue(
                ass_core::AssTime::from_cs(0),
                ass_core::AssTime::from_cs(200),
                r"{=5}First\NMiddle",
            )),
            ass_core::EventEntry::Event(AssEvent::dialogue(
                ass_core::AssTime::from_cs(100),
                ass_core::AssTime::from_cs(300),
                r"Middle\NLast",
            )),
        ]);

        let cmd = recombine_lines(&script, &[0, 1]).expect("recombine");
        cmd.apply(&mut script).expect("apply recombine");
        let texts: Vec<_> = script.events().map(AssEvent::text).collect();
        assert_eq!(texts, vec!["{=5}First", "Middle", "Last"]);
    }

    #[test]
    fn media_13_identity_vfr_preserves_event_boundaries_and_tags() {
        let vfr = Timecodes::from_vfr_ms(vec![0, 100, 200, 300, 400]).expect("vfr");
        let vfr_clone = vfr.clone();
        let s = AssTime::from_cs(2); // 20 ms (between frame 0=0ms and frame 1=100ms)
        let e = AssTime::from_cs(18); // 180 ms (between frame 1=100ms and frame 2=200ms)
        let raw_text = r"{\k05\fad(10.0,20.0)\t(010,080,\alpha&H00&)}Identity VFR";

        assert_eq!(map_event_times_transform(s, e, &vfr, &vfr), (s, e));
        assert_eq!(map_event_times_transform(s, e, &vfr, &vfr_clone), (s, e));
        assert_eq!(convert_time_ms(20, &vfr, &vfr_clone), 20);
        assert_eq!(
            transform_text_time_tags(raw_text, 20, 180, 20, 180, &vfr, &vfr_clone),
            None
        );

        let mut script = ScriptFile::new_default();
        script
            .ensure_events_section_mut()
            .set_entries(vec![ass_core::EventEntry::Event(AssEvent::dialogue(
                s, e, raw_text,
            ))]);

        let cmd = transform_framerate(&script, &vfr, &vfr_clone).expect("transform");
        assert!(
            matches!(cmd, EditCommand::Batch(ref v) if v.is_empty()),
            "identity VFR must produce empty EditCommand, got {cmd:?}"
        );
        let changed =
            transform_framerate_in_place(&mut script, &vfr, &vfr_clone).expect("in_place");
        assert_eq!(changed, 0);
        let ev = script.events().next().expect("event");
        assert_eq!(ev.start(), s);
        assert_eq!(ev.end(), e);
        assert_eq!(ev.text(), raw_text);

        // Control: non-identity VFR transform still rescales timestamps cleanly.
        let vfr_2x = Timecodes::from_vfr_ms(vec![0, 200, 400, 600, 800]).expect("vfr_2x");
        assert_ne!(map_event_times_transform(s, e, &vfr, &vfr_2x), (s, e));
        assert_eq!(convert_time_ms(100, &vfr, &vfr_2x), 200);
    }
}
