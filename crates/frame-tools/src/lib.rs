//! Aegisub 3.5.1 frame-based timing tools:
//! - Framerate Transform (`src/export_framerate.cpp` `AssTransformFramerateFilter`), including
//!   CFR<->VFR and rewriting `\t`, `\move`, `\fad`, `\fade`, and karaoke `\k` times inside text.
//! - Snap to video frame (`src/command/time.cpp` `time/snap/scene` & frame-boundary snapping).
//! - Make times continuous (`src/command/time.cpp` `time/continuous/start` & `time/continuous/end`).
//! - Recombine lines (`src/command/edit.cpp` `edit_line_recombine`).

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod tag_time;

use ass_core::{AssEvent, AssTime, EditCommand, ScriptFile};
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

/// Precomputed exact reciprocal-multiply CFR converter (avoids 64-bit hardware `div` per event).
#[derive(Clone, Copy)]
struct FastCfr {
    num: u64,
    den_1000: u64,
    half_num: u64,
    num_recip: u128,
    num_shift: u32,
    den1000_recip: u128,
    den1000_shift: u32,
}

impl FastCfr {
    #[inline]
    fn from_timecodes(tc: &Timecodes) -> Option<Self> {
        let Timecodes::Cfr { num, den } = *tc else {
            return None;
        };
        if num == 0 || den == 0 || num > 1_000_000_000 || den > 1_000_000 {
            return None;
        }
        let den_1000 = den * 1_000;
        let (num_recip, num_shift) = Self::recip(num);
        let (den1000_recip, den1000_shift) = Self::recip(den_1000);
        Some(Self {
            num,
            den_1000,
            half_num: num / 2,
            num_recip,
            num_shift,
            den1000_recip,
            den1000_shift,
        })
    }

    #[inline]
    const fn recip(d: u64) -> (u128, u32) {
        let k = 64 - d.leading_zeros();
        let shift = 63 + k;
        let m = (1u128 << shift).div_ceil(d as u128);
        (m, shift)
    }

    #[inline]
    #[allow(clippy::cast_possible_truncation)]
    fn exact_ms(self, frame: u64) -> i64 {
        let numerator = frame * self.den_1000 + self.half_num;
        ((u128::from(numerator) * self.num_recip) >> self.num_shift) as i64
    }

    #[inline]
    fn frame_to_time_cs(self, frame: u32, kind: TimeType) -> u32 {
        let ms = match kind {
            TimeType::Exact => self.exact_ms(u64::from(frame)),
            TimeType::Start => {
                if frame == 0 {
                    0
                } else {
                    let prev = self.exact_ms(u64::from(frame - 1));
                    let cur = self.exact_ms(u64::from(frame));
                    i64::midpoint(prev, cur)
                }
            }
            TimeType::End => {
                let cur = self.exact_ms(u64::from(frame));
                let next = self.exact_ms(u64::from(frame) + 1);
                i64::midpoint(cur, next)
            }
        };
        let cs = ms.max(0).saturating_add(5) / 10;
        u32::try_from(cs).unwrap_or(u32::MAX)
    }

    #[inline]
    #[allow(clippy::cast_possible_truncation)]
    fn time_cs_to_frame(self, time_cs: u32, kind: TimeType) -> u32 {
        let millis = i64::from(time_cs) * 10;
        let ms_u64 = millis.cast_unsigned();
        let approx =
            ((u128::from(ms_u64 * self.num) * self.den1000_recip) >> self.den1000_shift) as u64;
        let mut frame = u32::try_from(approx).unwrap_or(u32::MAX);
        match kind {
            TimeType::Exact => {
                while frame < u32::MAX && self.exact_ms(u64::from(frame) + 1) <= millis {
                    frame += 1;
                }
                while frame > 0 && self.exact_ms(u64::from(frame)) > millis {
                    frame -= 1;
                }
                frame
            }
            TimeType::Start => {
                while frame < u32::MAX && self.exact_ms(u64::from(frame)) < millis {
                    frame += 1;
                }
                while frame > 0 && self.exact_ms(u64::from(frame - 1)) >= millis {
                    frame -= 1;
                }
                frame
            }
            TimeType::End => {
                if millis <= 0 {
                    return 0;
                }
                while frame < u32::MAX && self.exact_ms(u64::from(frame) + 1) < millis {
                    frame += 1;
                }
                while frame > 0 && self.exact_ms(u64::from(frame)) >= millis {
                    frame -= 1;
                }
                frame
            }
        }
    }
}

#[inline]
fn map_event_times_fast(
    old_start: AssTime,
    old_end: AssTime,
    input: FastCfr,
    output: FastCfr,
) -> (AssTime, AssTime) {
    let f_start = input.time_cs_to_frame(old_start.as_cs(), TimeType::Start);
    let new_start = AssTime::from_cs(output.frame_to_time_cs(f_start, TimeType::Start));
    if old_end <= old_start || old_end.as_cs() == 0 {
        return (new_start, new_start);
    }
    let f_end = input.time_cs_to_frame(old_end.as_cs(), TimeType::End);
    let new_end = AssTime::from_cs(output.frame_to_time_cs(f_end, TimeType::End)).max(new_start);
    (new_start, new_end)
}

#[inline]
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
    let mut changed = 0usize;

    let fast_pair = FastCfr::from_timecodes(input).zip(FastCfr::from_timecodes(output));
    for ev in sec.events_mut() {
        let old_start = ev.start();
        let old_end = ev.end();
        let (new_start, new_end) = if let Some((fi, fo)) = fast_pair
            && old_start.as_cs() <= 1_000_000_000
            && old_end.as_cs() <= 1_000_000_000
        {
            map_event_times_fast(old_start, old_end, fi, fo)
        } else {
            map_event_times(old_start, old_end, input, output)
        };

        let new_text = transform_text_time_tags(
            ev.text(),
            old_start.as_ms().cast_signed(),
            old_end.as_ms().cast_signed(),
            new_start.as_ms().cast_signed(),
            new_end.as_ms().cast_signed(),
            input,
            output,
        );

        if new_start != old_start || new_end != old_end || new_text.is_some() {
            ev.set_start(new_start);
            ev.set_end(new_end);
            if let Some(txt) = new_text {
                ev.set_text(txt);
            }
            changed += 1;
        }
    }

    Ok(changed)
}

/// Atomic undoable version of Framerate Transform returning an [`EditCommand::Batch`].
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
    let mut cmds = Vec::new();

    for (idx, ev) in sec.events().enumerate() {
        let old_start = ev.start();
        let old_end = ev.end();
        let (new_start, new_end) = map_event_times(old_start, old_end, input, output);

        let new_text = transform_text_time_tags(
            ev.text(),
            old_start.as_ms().cast_signed(),
            old_end.as_ms().cast_signed(),
            new_start.as_ms().cast_signed(),
            new_end.as_ms().cast_signed(),
            input,
            output,
        );

        if new_start != old_start || new_end != old_end || new_text.is_some() {
            let before = ev.clone();
            let mut after = before.clone();
            after.set_start(new_start);
            after.set_end(new_end);
            if let Some(txt) = new_text {
                after.set_text(txt);
            }
            cmds.push(EditCommand::ModifyEvent {
                index: idx,
                before: Box::new(before),
                after: Box::new(after),
            });
        }
    }

    Ok(EditCommand::Batch(cmds))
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
    } else if let Some(fc) = FastCfr::from_timecodes(timecodes) {
        for ev in sec.events_mut() {
            let old_s = ev.start();
            let old_e = ev.end();
            let (new_s, new_e) = if old_s.as_cs() <= 1_000_000_000 && old_e.as_cs() <= 1_000_000_000
            {
                map_event_times_fast(old_s, old_e, fc, fc)
            } else {
                map_event_times(old_s, old_e, timecodes, timecodes)
            };
            if new_s != old_s || new_e != old_e {
                ev.set_start(new_s);
                ev.set_end(new_e);
                changed += 1;
            }
        }
    } else {
        for ev in sec.events_mut() {
            if snap_one_event(ev, timecodes) {
                changed += 1;
            }
        }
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
    let evs: Vec<&AssEvent> = sec.events().collect();
    let indices: Vec<usize> = match selection {
        Some(sel) => {
            let mut v: Vec<usize> = sel.iter().copied().filter(|&i| i < evs.len()).collect();
            v.sort_unstable();
            v.dedup();
            v
        }
        None => (0..evs.len()).collect(),
    };

    let mut cmds = Vec::new();
    for idx in indices {
        let ev = evs[idx];
        let mut after = ev.clone();
        if snap_one_event(&mut after, timecodes) {
            cmds.push(EditCommand::ModifyEvent {
                index: idx,
                before: Box::new(ev.clone()),
                after: Box::new(after),
            });
        }
    }
    Ok(EditCommand::Batch(cmds))
}

#[inline]
fn snap_one_event(ev: &mut AssEvent, timecodes: &Timecodes) -> bool {
    let old_s = ev.start();
    let old_e = ev.end();
    let (new_s, new_e) = map_event_times(old_s, old_e, timecodes, timecodes);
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

    let mut cmds = Vec::new();
    match mode {
        ContinuousMode::ChangeStart => {
            let mut prev_end = evs[idxs[0]].end();
            for &idx in &idxs[1..] {
                let cur = evs[idx];
                let new_start = prev_end;
                let new_end = cur.end().max(new_start);
                if cur.start() != new_start || cur.end() != new_end {
                    let before = cur.clone();
                    let mut after = before.clone();
                    after.set_start(new_start);
                    after.set_end(new_end);
                    cmds.push(EditCommand::ModifyEvent {
                        index: idx,
                        before: Box::new(before),
                        after: Box::new(after),
                    });
                }
                prev_end = new_end;
            }
        }
        ContinuousMode::ChangeEnd => {
            let mut next_start = evs[idxs[idxs.len() - 1]].start();
            for &idx in idxs[..idxs.len() - 1].iter().rev() {
                let cur = evs[idx];
                let new_end = next_start;
                let new_start = cur.start().min(new_end);
                if cur.start() != new_start || cur.end() != new_end {
                    let before = cur.clone();
                    let mut after = before.clone();
                    after.set_start(new_start);
                    after.set_end(new_end);
                    cmds.push(EditCommand::ModifyEvent {
                        index: idx,
                        before: Box::new(before),
                        after: Box::new(after),
                    });
                }
                next_start = new_start;
            }
            cmds.reverse();
        }
    }
    Ok(EditCommand::Batch(cmds))
}

/// Recombines split adjacent/overlapping subtitle lines (mirrors Aegisub `src/command/edit.cpp`
/// `edit_line_recombine`, "Recombine Lines"):
/// - Merges consecutive lines with identical text & compatible metadata (`Style`, `Name`, `Effect`,
///   `Layer`, `Kind`) whose times touch or overlap (including chains of 3+ lines).
/// - Deduplicates two-line split overlaps (`A` + `A\NB`, `A\NB` + `B`, `A\NB` + `A`, `A` + `B\NA`,
///   and `A\NB` + `B\NC`) into clean single lines.
///
/// # Errors
/// Returns [`FrameToolsError::MissingEventsSection`] if `[Events]` is absent.
#[allow(clippy::too_many_lines)]
pub fn recombine_lines(
    script: &ScriptFile,
    selected: &[usize],
) -> Result<EditCommand, FrameToolsError> {
    enum Structural {
        Insert(usize, AssEvent),
        Delete(usize, AssEvent),
    }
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

    let mut mods = Vec::new();
    let mut deletes = Vec::new();
    let mut inserts: Vec<(usize, AssEvent)> = Vec::new();

    let mut i = 0usize;
    while i + 1 < idxs.len() {
        let a_idx = idxs[i];
        let a_orig = evs[a_idx];
        let mut a_cur = a_orig.clone();

        // 1. Accumulate any chain of 2+ consecutive identical touching/overlapping lines.
        let mut merged_any = false;
        let mut j = i + 1;
        while j < idxs.len() {
            let b_idx = idxs[j];
            let b = evs[b_idx];
            if same_meta(&a_cur, b)
                && a_cur.text() == b.text()
                && b.start() <= a_cur.end()
                && b.end() >= a_cur.start()
            {
                a_cur.set_start(a_cur.start().min(b.start()));
                a_cur.set_end(a_cur.end().max(b.end()));
                deletes.push((b_idx, b.clone()));
                merged_any = true;
                j += 1;
            } else {
                break;
            }
        }
        if merged_any {
            mods.push(EditCommand::ModifyEvent {
                index: a_idx,
                before: Box::new(a_orig.clone()),
                after: Box::new(a_cur),
            });
            i = j;
            continue;
        }

        // 2. Check two-line split overlaps between `a` and `b`.
        let b_idx = idxs[i + 1];
        let b = evs[b_idx];
        if same_meta(a_orig, b) && b.start() <= a_orig.end() && b.end() >= a_orig.start() {
            // Case 2a: `A` + `A\NB` -> extend `A` to `b.end()`, trim `b` to `B`.
            if let Some(rest) = b.text().strip_prefix(a_orig.text())
                && let Some(b_only) = rest.strip_prefix(r"\N")
            {
                let mut new_a = a_orig.clone();
                new_a.set_end(a_orig.end().max(b.end()));
                let mut new_b = b.clone();
                new_b.set_text(b_only);
                mods.push(EditCommand::ModifyEvent {
                    index: a_idx,
                    before: Box::new(a_orig.clone()),
                    after: Box::new(new_a),
                });
                mods.push(EditCommand::ModifyEvent {
                    index: b_idx,
                    before: Box::new(b.clone()),
                    after: Box::new(new_b),
                });
                i += 2;
                continue;
            }
            // Case 2b: `A` + `B\NA` -> extend `A` to `b.end()`, trim `b` to `B`.
            if let Some(rest) = b.text().strip_suffix(a_orig.text())
                && let Some(b_only) = rest.strip_suffix(r"\N")
            {
                let mut new_a = a_orig.clone();
                new_a.set_end(a_orig.end().max(b.end()));
                let mut new_b = b.clone();
                new_b.set_text(b_only);
                mods.push(EditCommand::ModifyEvent {
                    index: a_idx,
                    before: Box::new(a_orig.clone()),
                    after: Box::new(new_a),
                });
                mods.push(EditCommand::ModifyEvent {
                    index: b_idx,
                    before: Box::new(b.clone()),
                    after: Box::new(new_b),
                });
                i += 2;
                continue;
            }
            // Case 2c: `A\NB` + `B` -> trim `a` to `A`, extend `b.start()` back to `a.start()`.
            if let Some(rest) = a_orig.text().strip_suffix(b.text())
                && let Some(a_only) = rest.strip_suffix(r"\N")
            {
                let mut new_a = a_orig.clone();
                new_a.set_text(a_only);
                let mut new_b = b.clone();
                new_b.set_start(a_orig.start().min(b.start()));
                mods.push(EditCommand::ModifyEvent {
                    index: a_idx,
                    before: Box::new(a_orig.clone()),
                    after: Box::new(new_a),
                });
                mods.push(EditCommand::ModifyEvent {
                    index: b_idx,
                    before: Box::new(b.clone()),
                    after: Box::new(new_b),
                });
                i += 2;
                continue;
            }
            // Case 2d: `A\NB` + `A` -> trim `a` to `B`, extend `b.start()` back to `a.start()`.
            if let Some(rest) = a_orig.text().strip_prefix(b.text())
                && let Some(a_only) = rest.strip_prefix(r"\N")
            {
                let mut new_a = a_orig.clone();
                new_a.set_text(a_only);
                let mut new_b = b.clone();
                new_b.set_start(a_orig.start().min(b.start()));
                mods.push(EditCommand::ModifyEvent {
                    index: a_idx,
                    before: Box::new(a_orig.clone()),
                    after: Box::new(new_a),
                });
                mods.push(EditCommand::ModifyEvent {
                    index: b_idx,
                    before: Box::new(b.clone()),
                    after: Box::new(new_b),
                });
                i += 2;
                continue;
            }
            // Case 2e: `A\NB` + `B\NC` -> `A` (a.start..a.end), `B` (a.start..b.end), `C` (b.start..b.end).
            if let Some((a_first, a_second)) = a_orig.text().split_once(r"\N")
                && let Some((b_first, b_second)) = b.text().split_once(r"\N")
                && a_second == b_first
                && !a_second.is_empty()
            {
                let mut new_a = a_orig.clone();
                new_a.set_text(a_first);
                let mut new_b = b.clone();
                new_b.set_text(b_second);
                let mut mid_ev = a_orig.clone();
                mid_ev.set_start(a_orig.start().min(b.start()));
                mid_ev.set_end(a_orig.end().max(b.end()));
                mid_ev.set_text(a_second);
                mods.push(EditCommand::ModifyEvent {
                    index: a_idx,
                    before: Box::new(a_orig.clone()),
                    after: Box::new(new_a),
                });
                mods.push(EditCommand::ModifyEvent {
                    index: b_idx,
                    before: Box::new(b.clone()),
                    after: Box::new(new_b),
                });
                inserts.push((b_idx, mid_ev));
                i += 2;
                continue;
            }
        }
        i += 1;
    }

    // Apply inserts and deletes in descending index order after modifications so indices remain valid.
    let mut structural: Vec<Structural> = Vec::with_capacity(deletes.len() + inserts.len());
    for (idx, ev) in deletes {
        structural.push(Structural::Delete(idx, ev));
    }
    for (idx, ev) in inserts {
        structural.push(Structural::Insert(idx, ev));
    }
    structural.sort_by_key(|s| {
        let idx = match s {
            Structural::Insert(i, _) | Structural::Delete(i, _) => *i,
        };
        std::cmp::Reverse(idx)
    });
    for op in structural {
        match op {
            Structural::Delete(index, event) => {
                mods.push(EditCommand::DeleteEvent { index, event });
            }
            Structural::Insert(index, event) => {
                mods.push(EditCommand::InsertEvent { index, event });
            }
        }
    }

    Ok(EditCommand::Batch(mods))
}

#[inline]
fn same_meta(a: &AssEvent, b: &AssEvent) -> bool {
    a.kind() == b.kind()
        && a.style() == b.style()
        && a.name() == b.name()
        && a.effect() == b.effect()
        && a.layer() == b.layer()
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
}
