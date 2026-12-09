//! Shared non-ASS dialogue preparation (comment skipping, stable start-time sorting, overlap
//! recombination) and rational/SMPTE timecode conversion helpers.

use ass_core::{AssEvent, AssTime, EventKind, ScriptFile};
use std::borrow::Cow;
use std::collections::HashSet;

use crate::SubtitleFormatError;

/// Dialogue events ordered stably by `(start, end, original_index)` with comments skipped.
///
/// When `script` is already monotonically non-decreasing (ignoring comments),
/// [`OrderedDialogues::InScriptOrder`] performs zero heap allocations.
pub(crate) enum OrderedDialogues<'a> {
    InScriptOrder { script: &'a ScriptFile, len: usize },
    Sorted(Vec<&'a AssEvent>),
}

impl<'a> OrderedDialogues<'a> {
    /// Returns the number of dialogue events.
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::InScriptOrder { len, .. } => *len,
            Self::Sorted(v) => v.len(),
        }
    }

    /// Iterates dialogue events in stable `(start, end, original_index)` order.
    pub(crate) fn iter(&self) -> OrderedDialogueIter<'_, 'a> {
        match self {
            Self::InScriptOrder { script, .. } => OrderedDialogueIter::Script(
                script
                    .events_section()
                    .map_or([].iter(), |sec| sec.entries().iter()),
            ),
            Self::Sorted(v) => OrderedDialogueIter::Slice(v.iter()),
        }
    }
}

pub(crate) enum OrderedDialogueIter<'s, 'a> {
    Script(std::slice::Iter<'a, ass_core::EventEntry>),
    Slice(std::slice::Iter<'s, &'a AssEvent>),
}

impl<'a> Iterator for OrderedDialogueIter<'_, 'a> {
    type Item = &'a AssEvent;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Script(iter) => {
                for entry in iter.by_ref() {
                    if let ass_core::EventEntry::Event(ev) = entry
                        && ev.kind() == EventKind::Dialogue
                    {
                        return Some(ev);
                    }
                }
                None
            }
            Self::Slice(iter) => iter.next().copied(),
        }
    }
}

/// Prepares dialogue events for formats that permit overlaps (`SRT`, `WebVTT`, `MicroDVD`).
///
/// Performs an `O(N)` pre-check and avoids allocating or sorting when dialogues are already
/// sorted by `(start, end)`.
pub(crate) fn order_dialogues(script: &ScriptFile) -> OrderedDialogues<'_> {
    let mut prev_key: Option<(u32, u32)> = None;
    let mut len = 0usize;
    let mut sorted = true;

    for ev in script.events() {
        if ev.kind() != EventKind::Dialogue {
            continue;
        }
        len += 1;
        let key = (ev.start().as_cs(), ev.end().as_cs());
        if let Some(prev) = prev_key
            && key < prev
        {
            sorted = false;
            break;
        }
        prev_key = Some(key);
    }

    if sorted {
        return OrderedDialogues::InScriptOrder { script, len };
    }

    let est = script
        .events_section()
        .map_or(0, ass_core::EventsSection::event_count);
    let mut dialogues = Vec::with_capacity(est);
    for ev in script.events() {
        if ev.kind() == EventKind::Dialogue {
            dialogues.push(ev);
        }
    }
    dialogues.sort_by_key(|ev| (ev.start().as_cs(), ev.end().as_cs()));
    OrderedDialogues::Sorted(dialogues)
}

/// Owned slice produced when overlapping or mergeable cues are recombined.
pub(crate) struct OwnedCue<'a> {
    pub(crate) start: AssTime,
    pub(crate) end: AssTime,
    pub(crate) style: &'a str,
    pub(crate) text: Cow<'a, str>,
}

/// Borrowed view over a non-overlapping, monotonically ordered dialogue cue.
#[derive(Clone, Copy)]
pub(crate) struct CueRef<'a> {
    pub(crate) start: AssTime,
    pub(crate) end: AssTime,
    pub(crate) style: &'a str,
    pub(crate) text: &'a str,
}

/// Dialogue cues sorted, stripped of comments, and recombined so intervals never overlap.
///
/// Mirrors Aegisub's `Sort -> StripComments -> RecombineOverlaps -> MergeIdentical` pipeline
/// with an `O(N)` zero-allocation fast path when dialogues are already clean.
pub(crate) enum RecombinedDialogues<'a> {
    InScriptOrder { script: &'a ScriptFile, len: usize },
    Borrowed(Vec<&'a AssEvent>),
    Recombined(Vec<OwnedCue<'a>>),
}

impl<'a> RecombinedDialogues<'a> {
    /// Returns the number of output cues.
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::InScriptOrder { len, .. } => *len,
            Self::Borrowed(v) => v.len(),
            Self::Recombined(v) => v.len(),
        }
    }

    /// Iterates cues in strictly monotonic non-overlapping order.
    pub(crate) fn iter<'s>(&'s self) -> RecombinedIter<'s, 'a> {
        match self {
            Self::InScriptOrder { script, .. } => RecombinedIter::Script {
                sec: script.events_section(),
                idx: 0,
            },
            Self::Borrowed(v) => RecombinedIter::Borrowed(v.iter()),
            Self::Recombined(v) => RecombinedIter::Owned(v.iter()),
        }
    }
}

pub(crate) enum RecombinedIter<'s, 'a> {
    Script {
        sec: Option<&'a ass_core::EventsSection>,
        idx: usize,
    },
    Borrowed(std::slice::Iter<'s, &'a AssEvent>),
    Owned(std::slice::Iter<'s, OwnedCue<'a>>),
}

impl<'s, 'a: 's> Iterator for RecombinedIter<'s, 'a> {
    type Item = CueRef<'s>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Script { sec, idx } => {
                let sec = (*sec)?;
                while let Some(ev) = sec.get_event(*idx) {
                    *idx += 1;
                    if ev.kind() == EventKind::Dialogue {
                        return Some(CueRef {
                            start: ev.start(),
                            end: ev.end(),
                            style: ev.style(),
                            text: ev.text(),
                        });
                    }
                }
                None
            }
            Self::Borrowed(iter) => iter.next().copied().map(|ev| CueRef {
                start: ev.start(),
                end: ev.end(),
                style: ev.style(),
                text: ev.text(),
            }),
            Self::Owned(iter) => iter.next().map(|cue| CueRef {
                start: cue.start,
                end: cue.end,
                style: cue.style,
                text: cue.text.as_ref(),
            }),
        }
    }
}

fn is_clean_non_overlapping(prev: Option<&AssEvent>, cur: &AssEvent) -> bool {
    if cur.end() < cur.start() {
        return false;
    }
    let Some(prev) = prev else {
        return true;
    };
    let prev_key = (prev.start().as_cs(), prev.end().as_cs());
    let cur_key = (cur.start().as_cs(), cur.end().as_cs());
    if cur_key < prev_key {
        return false;
    }
    if prev.end() > cur.start() {
        return false;
    }
    if prev.end() == cur.start() && prev.text() == cur.text() && prev.style() == cur.style() {
        return false;
    }
    true
}

fn push_merged_cue<'a>(out: &mut Vec<OwnedCue<'a>>, cue: OwnedCue<'a>) {
    if let Some(last) = out.last_mut()
        && last.end == cue.start
        && last.style == cue.style
        && last.text == cue.text
    {
        last.end = cue.end;
        return;
    }
    out.push(cue);
}

fn join_unique_active_texts<'a>(active: &[&'a AssEvent]) -> Cow<'a, str> {
    let Some(first) = active.first() else {
        return Cow::Borrowed("");
    };
    if active.len() == 1 {
        return Cow::Borrowed(first.text());
    }
    if active.len() <= 16 {
        let mut unique: Vec<&'a str> = Vec::with_capacity(active.len());
        for ev in active {
            let t = ev.text();
            if !unique.contains(&t) {
                unique.push(t);
            }
        }
        if unique.len() == 1 {
            return Cow::Borrowed(unique[0]);
        }
        return Cow::Owned(unique.join("\\N"));
    }

    let mut seen: HashSet<&'a str> = HashSet::with_capacity(active.len());
    let mut unique: Vec<&'a str> = Vec::with_capacity(active.len());
    for ev in active {
        let t = ev.text();
        if seen.insert(t) {
            unique.push(t);
        }
    }
    if unique.len() == 1 {
        return Cow::Borrowed(unique[0]);
    }
    Cow::Owned(unique.join("\\N"))
}

/// Prepares dialogue events for non-overlapping sequential formats (`TTXT`, `Encore`,
/// `TranStation`, `EBU STL`): skips comments, stably sorts by `(start, end)`, splits overlaps
/// into non-overlapping slices combining concurrent distinct texts with `\N`, and merges identical
/// adjacent slices.
pub(crate) fn recombine_dialogues(script: &ScriptFile) -> RecombinedDialogues<'_> {
    let mut prev: Option<&AssEvent> = None;
    let mut len = 0usize;
    let mut clean = true;

    for ev in script.events() {
        if ev.kind() != EventKind::Dialogue {
            continue;
        }
        len += 1;
        if !is_clean_non_overlapping(prev, ev) {
            clean = false;
            break;
        }
        prev = Some(ev);
    }

    if clean {
        return RecombinedDialogues::InScriptOrder { script, len };
    }

    let est = script
        .events_section()
        .map_or(0, ass_core::EventsSection::event_count);
    let mut sorted = Vec::with_capacity(est);
    for ev in script.events() {
        if ev.kind() == EventKind::Dialogue {
            sorted.push(ev);
        }
    }
    sorted.sort_by_key(|ev| (ev.start().as_cs(), ev.end().as_cs().max(ev.start().as_cs())));

    let mut sorted_clean = true;
    let mut prev_sorted: Option<&AssEvent> = None;
    for &ev in &sorted {
        if !is_clean_non_overlapping(prev_sorted, ev) {
            sorted_clean = false;
            break;
        }
        prev_sorted = Some(ev);
    }
    if sorted_clean {
        return RecombinedDialogues::Borrowed(sorted);
    }

    RecombinedDialogues::Recombined(recombine_sorted(&sorted))
}

fn recombine_sorted<'a>(sorted: &[&'a AssEvent]) -> Vec<OwnedCue<'a>> {
    let mut boundaries: Vec<u32> = Vec::with_capacity(sorted.len() * 2);
    for &ev in sorted {
        let s = ev.start().as_cs();
        let e = ev.end().as_cs().max(s);
        boundaries.push(s);
        boundaries.push(e);
    }
    boundaries.sort_unstable();
    boundaries.dedup();

    let mut out: Vec<OwnedCue<'a>> = Vec::with_capacity(sorted.len());
    let mut active: Vec<&'a AssEvent> = Vec::with_capacity(16);
    let mut cursor = 0usize;

    for win_idx in 0..boundaries.len() {
        let t0 = boundaries[win_idx];
        active.retain(|ev| ev.end().as_cs() > t0);

        let mut zero_events_start = cursor;
        let mut zero_events_end = cursor;
        let mut saw_positive_at_t0 = false;
        while cursor < sorted.len() && sorted[cursor].start().as_cs() == t0 {
            let ev = sorted[cursor];
            let end_cs = ev.end().as_cs().max(t0);
            if end_cs > t0 {
                active.push(ev);
                saw_positive_at_t0 = true;
            } else {
                // Track standalone zero-duration events at t0; handled immediately below.
                zero_events_end = cursor + 1;
            }
            cursor += 1;
        }
        // Only treat zero-duration cues as standalone if we aren't dropping them while active.
        if active.is_empty() && !saw_positive_at_t0 && zero_events_end > zero_events_start {
            while zero_events_start < zero_events_end {
                let ev = sorted[zero_events_start];
                if ev.end().as_cs() <= t0 {
                    push_merged_cue(
                        &mut out,
                        OwnedCue {
                            start: AssTime::from_cs(t0),
                            end: AssTime::from_cs(t0),
                            style: ev.style(),
                            text: Cow::Borrowed(ev.text()),
                        },
                    );
                }
                zero_events_start += 1;
            }
        }

        if let Some(&t1) = boundaries.get(win_idx + 1)
            && !active.is_empty()
            && t1 > t0
        {
            let text = join_unique_active_texts(&active);
            let style = active[0].style();
            push_merged_cue(
                &mut out,
                OwnedCue {
                    start: AssTime::from_cs(t0),
                    end: AssTime::from_cs(t1),
                    style,
                    text,
                },
            );
        }
    }

    out
}

/// Rational SMPTE framerate descriptor supporting integer, NTSC non-drop (`23.976`), and
/// NTSC drop-frame (`29.97`, `59.94`, `119.88`) conversions matching Aegisub's `SmpteFormatter`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SmpteRate {
    num: u64,
    den: u64,
    nominal: u64,
    drop_per_min: u64,
}

impl SmpteRate {
    /// Standard PAL 25 fps non-drop SMPTE rate.
    pub(crate) const PAL_25: Self = Self {
        num: 25_000,
        den: 1000,
        nominal: 25,
        drop_per_min: 0,
    };

    /// Builds a [`SmpteRate`] from `fps`, enabling SMPTE 12M drop-frame counting when
    /// `allow_drop` is true and `fps` matches NTSC drop rates (`29.97`, `59.94`, `119.88`).
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    pub(crate) fn try_from_fps(
        fps: f64,
        allow_drop: bool,
        format_name: &str,
    ) -> Result<Self, SubtitleFormatError> {
        if !fps.is_finite() || fps <= 0.0 {
            return Err(SubtitleFormatError::ParseError(format!(
                "invalid {format_name} framerate: {fps}"
            )));
        }

        if (fps - 24_000.0 / 1001.0).abs() < 0.01 {
            return Ok(Self {
                num: 24_000,
                den: 1001,
                nominal: 24,
                drop_per_min: 0,
            });
        }
        if (fps - 30_000.0 / 1001.0).abs() < 0.01 {
            return Ok(Self {
                num: 30_000,
                den: 1001,
                nominal: 30,
                drop_per_min: if allow_drop { 2 } else { 0 },
            });
        }
        if (fps - 60_000.0 / 1001.0).abs() < 0.01 {
            return Ok(Self {
                num: 60_000,
                den: 1001,
                nominal: 60,
                drop_per_min: if allow_drop { 4 } else { 0 },
            });
        }
        if (fps - 120_000.0 / 1001.0).abs() < 0.02 {
            return Ok(Self {
                num: 120_000,
                den: 1001,
                nominal: 120,
                drop_per_min: if allow_drop { 8 } else { 0 },
            });
        }

        let rounded = fps.round();
        if (fps - rounded).abs() < 1e-4 && (1.0..=1000.0).contains(&rounded) {
            let nominal = rounded as u64;
            return Ok(Self {
                num: nominal * 1000,
                den: 1000,
                nominal,
                drop_per_min: 0,
            });
        }

        let num = (fps * 1000.0).round().clamp(1.0, 1_000_000.0) as u64;
        let nominal = rounded.clamp(1.0, 1000.0) as u64;
        Ok(Self {
            num,
            den: 1000,
            nominal,
            drop_per_min: 0,
        })
    }

    /// Returns the SMPTE timecode separator (`';'` for drop-frame, `':'` for non-drop).
    #[inline]
    pub(crate) const fn separator(self) -> char {
        if self.drop_per_min > 0 { ';' } else { ':' }
    }

    /// Converts [`AssTime`] centiseconds into a 0-based frame index rounded to the nearest frame.
    #[allow(clippy::cast_possible_truncation)]
    #[inline]
    pub(crate) fn time_to_frames(self, time: AssTime) -> u64 {
        let num = u128::from(time.as_cs()) * u128::from(self.num);
        let denom = u128::from(self.den) * 100;
        ((num + denom / 2) / denom) as u64
    }

    /// Formats a 0-based frame index as `[hours, minutes, seconds, frames]`, applying SMPTE
    /// 12M drop-frame label adjustment when drop-frame mode is active.
    #[allow(clippy::cast_possible_truncation)]
    pub(crate) fn frames_to_smpte(self, frame: u64) -> [u8; 4] {
        let tc_frames = if self.drop_per_min > 0 {
            let frames_per_min = self.nominal * 60 - self.drop_per_min;
            let frames_per_10min = self.nominal * 600 - self.drop_per_min * 9;
            let d = frame / frames_per_10min;
            let m = frame % frames_per_10min;
            let adj = if m >= self.drop_per_min {
                self.drop_per_min * 9 * d
                    + self.drop_per_min * ((m - self.drop_per_min) / frames_per_min)
            } else {
                self.drop_per_min * 9 * d
            };
            frame + adj
        } else {
            frame
        };

        let ff = (tc_frames % self.nominal) as u8;
        let total_secs = tc_frames / self.nominal;
        let ss = (total_secs % 60) as u8;
        let total_mins = total_secs / 60;
        let mm = (total_mins % 60) as u8;
        let hh = (total_mins / 60).min(99) as u8;
        [hh, mm, ss, ff]
    }
}
