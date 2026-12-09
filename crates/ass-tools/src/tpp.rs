//! Timing Post-Processor (TPP) matching Aegisub 3.5.1 `Timing -> Timing Post-Processor` dialog.
//!
//! Reference behaviour (Aegisub 3.5.1 manual — Timing Post-Processor):
//! Pipeline runs in three ordered passes over eligible lines (sorted by start time for adjacency):
//! 1. **Add Lead-in / Lead-out**: subtracts `lead_in_ms` from `start` (clamped at 0) and adds
//!    `lead_out_ms` to `end`.
//! 2. **Make adjacent subtitles continuous**: for consecutive lines whose gap `next.start - prev.end`
//!    is within `0 < gap <= threshold_ms`, closes the gap at `prev.end + gap * (1.0 - bias)`
//!    (bias `0.0` = extend first line end to second start; bias `1.0` = pull second start back
//!    to first end; bias `0.5` = meet at midpoint). Optionally also resolves small overlaps
//!    when `prevent_overlap` is enabled.
//! 3. **Keyframe snapping**: snaps `start` to the nearest keyframe within `[kf - start_before_ms,
//!    kf + start_after_ms]` and `end` within `[kf - end_before_ms, kf + end_after_ms]` using
//!    Aegisub's four independent thresholds.

use ass_core::{AssTime, EditCommand, EventKind, EventTimeChange, ScriptFile};
use std::borrow::Cow;

/// Configuration for adjacent-line linking.
#[derive(Debug, Clone, Copy)]
pub struct AdjacentLinkConfig {
    /// Maximum gap (in milliseconds) between adjacent lines to close.
    pub threshold_ms: u32,
    /// Bias in `0.0..=1.0`: `0.0` extends previous end, `1.0` pulls next start back, `0.5` splits evenly.
    pub bias: f64,
    /// When `true`, also resolves overlaps up to `threshold_ms` by meeting at the biased split point.
    pub prevent_overlap: bool,
}

/// Configuration for keyframe snapping using Aegisub's four independent thresholds.
#[derive(Debug, Clone, Copy)]
pub struct KeyframeSnapConfig<'a> {
    /// Sorted list of keyframe timestamps in centiseconds.
    pub keyframes_cs: &'a [u32],
    /// Maximum ms *before* a keyframe that a line's start time may snap forward to the keyframe.
    pub start_before_ms: u32,
    /// Maximum ms *after* a keyframe that a line's start time may snap backward to the keyframe.
    pub start_after_ms: u32,
    /// Maximum ms *before* a keyframe that a line's end time may snap forward to the keyframe.
    pub end_before_ms: u32,
    /// Maximum ms *after* a keyframe that a line's end time may snap backward to the keyframe.
    pub end_after_ms: u32,
}

/// Full Timing Post-Processor options matching Aegisub's dialog.
#[derive(Debug, Clone, Copy, Default)]
pub struct TppOptions<'a> {
    pub lead_in_ms: Option<u32>,
    pub lead_out_ms: Option<u32>,
    pub adjacent: Option<AdjacentLinkConfig>,
    pub keyframes: Option<KeyframeSnapConfig<'a>>,
    pub skip_comments: bool,
    pub styles_filter: Option<&'a [String]>,
}

#[derive(Debug, Clone, Copy)]
struct TppItem {
    index_and_sel: u32,
    start_cs: u32,
    end_cs: u32,
}

const _: () = assert!(std::mem::size_of::<TppItem>() == 12);

impl TppItem {
    const SELECTED_BIT: u32 = 1 << 31;
    const INDEX_MASK: u32 = !Self::SELECTED_BIT;

    #[inline]
    const fn new_for<const ALL_SELECTED: bool>(
        index: u32,
        start_cs: u32,
        end_cs: u32,
        selected: bool,
    ) -> Self {
        if ALL_SELECTED {
            Self {
                index_and_sel: index,
                start_cs,
                end_cs,
            }
        } else {
            Self {
                index_and_sel: (index & Self::INDEX_MASK)
                    | if selected { Self::SELECTED_BIT } else { 0 },
                start_cs,
                end_cs,
            }
        }
    }

    #[inline]
    const fn index_for<const ALL_SELECTED: bool>(self) -> u32 {
        if ALL_SELECTED {
            self.index_and_sel
        } else {
            self.index_and_sel & Self::INDEX_MASK
        }
    }

    #[inline]
    const fn is_selected(self) -> bool {
        (self.index_and_sel & Self::SELECTED_BIT) != 0
    }
}

#[inline]
fn link_pair<const ALL_SELECTED: bool>(
    items: &mut [TppItem],
    prev: usize,
    curr: usize,
    thresh_cs: u32,
    bias_mode: BiasMode,
    prevent_overlap: bool,
) {
    let prev_sel = ALL_SELECTED || items[prev].is_selected();
    let curr_sel = ALL_SELECTED || items[curr].is_selected();
    if !ALL_SELECTED && !prev_sel && !curr_sel {
        return;
    }
    let prev_end = items[prev].end_cs;
    let next_start = items[curr].start_cs;

    if next_start > prev_end {
        let gap = next_start - prev_end;
        if gap <= thresh_cs {
            let shift = compute_biased_shift(gap, bias_mode);
            let meet = prev_end.saturating_add(shift).min(next_start);
            if prev_sel {
                items[prev].end_cs = meet;
            }
            if curr_sel {
                items[curr].start_cs = meet;
            }
        }
    } else if prevent_overlap && prev_end > next_start {
        let overlap = prev_end - next_start;
        if overlap <= thresh_cs {
            match (prev_sel, curr_sel) {
                (true, true) => {
                    let shift = compute_biased_shift(overlap, bias_mode);
                    let meet = next_start.saturating_add(shift).min(prev_end);
                    // Never invert a line (keep end >= start).
                    if meet >= items[prev].start_cs && meet <= items[curr].end_cs {
                        items[prev].end_cs = meet;
                        items[curr].start_cs = meet;
                    }
                }
                (true, false) => {
                    if next_start >= items[prev].start_cs {
                        items[prev].end_cs = next_start;
                    }
                }
                (false, true) => {
                    if prev_end <= items[curr].end_cs {
                        items[curr].start_cs = prev_end;
                    }
                }
                (false, false) => {}
            }
        }
    }
}

/// Advances `pos` in sorted `kfs` to the first index with `kfs[idx] >= target` in O(1) for
/// nearby targets and O(log K) for distant jumps.
#[inline]
fn advance_kf_pos(kfs: &[u32], mut pos: usize, target: u32) -> usize {
    if pos < kfs.len() && kfs[pos] < target {
        if pos + 4 < kfs.len() && kfs[pos + 4] < target {
            pos += kfs[pos..].partition_point(|&t| t < target);
        } else {
            while pos < kfs.len() && kfs[pos] < target {
                pos += 1;
            }
        }
    }
    pos
}

/// Runs the Timing Post-Processor over `script` and returns one atomic [`EditCommand::ModifyEventTimes`].
#[must_use]
pub fn timing_post_process(script: &ScriptFile, opts: TppOptions<'_>) -> EditCommand {
    timing_post_process_impl::<true>(script, opts, None)
}

/// Runs the Timing Post-Processor, optionally restricting modified rows to `selected` logical
/// event indices while preserving neighbor overlap and continuity checks against unselected lines.
#[must_use]
pub fn timing_post_process_selected(
    script: &ScriptFile,
    opts: TppOptions<'_>,
    selected: Option<&std::collections::BTreeSet<usize>>,
) -> EditCommand {
    if let Some(sel) = selected {
        timing_post_process_impl::<false>(script, opts, Some(sel))
    } else {
        timing_post_process_impl::<true>(script, opts, None)
    }
}

#[allow(clippy::too_many_lines)]
fn timing_post_process_impl<const ALL_SELECTED: bool>(
    script: &ScriptFile,
    opts: TppOptions<'_>,
    selected: Option<&std::collections::BTreeSet<usize>>,
) -> EditCommand {
    let Some(events_sec) = script.events_section() else {
        return EditCommand::ModifyEventTimes(Vec::new());
    };

    let event_count = events_sec.event_count();
    if event_count == 0 {
        return EditCommand::ModifyEventTimes(Vec::new());
    }

    let mut items: Vec<TppItem> = Vec::with_capacity(event_count);
    for (idx, ev) in events_sec.events().enumerate() {
        if opts.skip_comments && ev.kind() == EventKind::Comment {
            continue;
        }
        if let Some(styles) = opts.styles_filter
            && !styles.iter().any(|s| s == ev.style())
        {
            continue;
        }
        let Ok(index) = u32::try_from(idx) else {
            continue;
        };
        if !ALL_SELECTED && (index & TppItem::SELECTED_BIT) != 0 {
            continue;
        }
        let sel = ALL_SELECTED || selected.is_none_or(|s| s.contains(&idx));
        items.push(TppItem::new_for::<ALL_SELECTED>(
            index,
            ev.start().as_cs(),
            ev.end().as_cs(),
            sel,
        ));
    }

    if items.is_empty() || (!ALL_SELECTED && !items.iter().any(|it| it.is_selected())) {
        return EditCommand::ModifyEventTimes(Vec::new());
    }

    // Pass 1: Lead-in / Lead-out.
    let lead_in_cs = opts.lead_in_ms.map_or(0, ms_to_cs);
    let lead_out_cs = opts.lead_out_ms.map_or(0, ms_to_cs);
    if lead_in_cs > 0 || lead_out_cs > 0 {
        for item in &mut items {
            if !ALL_SELECTED && !item.is_selected() {
                continue;
            }
            item.start_cs = item.start_cs.saturating_sub(lead_in_cs);
            item.end_cs = item.end_cs.saturating_add(lead_out_cs);
        }
    }

    // Pass 2: Adjacent-line linking (sorted by start time, preserving original index order on ties).
    if let Some(adj) = opts.adjacent
        && items.len() >= 2
    {
        let thresh_cs = ms_to_cs(adj.threshold_ms);
        let bias = if adj.bias.is_finite() {
            adj.bias.clamp(0.0, 1.0)
        } else {
            0.5
        };
        let bias_mode = if bias == 0.0 {
            BiasMode::ExtendPrev
        } else if (bias - 1.0).abs() <= f64::EPSILON {
            BiasMode::PullNext
        } else if (bias - 0.5).abs() <= f64::EPSILON {
            BiasMode::Midpoint
        } else {
            BiasMode::General(1.0 - bias)
        };

        let mut order: Vec<usize> = (0..items.len()).collect();
        order.sort_by_key(|&i| {
            (
                items[i].start_cs,
                items[i].end_cs,
                items[i].index_for::<ALL_SELECTED>(),
            )
        });

        let mut prev = order[0];
        let mut inner_prev: Option<usize> = None;
        for &curr in &order[1..] {
            // If `prev` completely spans `curr` (e.g. a long background/sign/logo line over
            // dialogue), keep `prev` intact so it still links with the next outer line, while
            // still linking enclosed dialogue lines with each other via `inner_prev`.
            if items[curr].end_cs <= items[prev].end_cs {
                if let Some(ip) = inner_prev {
                    if items[curr].end_cs > items[ip].end_cs {
                        link_pair::<ALL_SELECTED>(
                            &mut items,
                            ip,
                            curr,
                            thresh_cs,
                            bias_mode,
                            adj.prevent_overlap,
                        );
                        inner_prev = Some(curr);
                    }
                } else {
                    inner_prev = Some(curr);
                }
                continue;
            }

            link_pair::<ALL_SELECTED>(
                &mut items,
                prev,
                curr,
                thresh_cs,
                bias_mode,
                adj.prevent_overlap,
            );
            if let Some(ip) = inner_prev
                && items[prev].end_cs != items[curr].start_cs
                && items[curr].end_cs > items[ip].end_cs
            {
                link_pair::<ALL_SELECTED>(
                    &mut items,
                    ip,
                    curr,
                    thresh_cs,
                    bias_mode,
                    adj.prevent_overlap,
                );
            }
            prev = curr;
            inner_prev = None;
        }
    }

    // Pass 3: Keyframe snapping with Aegisub's 4 independent thresholds.
    if let Some(kf) = opts.keyframes
        && !kf.keyframes_cs.is_empty()
    {
        let kfs: Cow<'_, [u32]> = if kf.keyframes_cs.windows(2).all(|w| w[0] <= w[1]) {
            Cow::Borrowed(kf.keyframes_cs)
        } else {
            let mut v = kf.keyframes_cs.to_vec();
            v.sort_unstable();
            Cow::Owned(v)
        };
        let kfs = kfs.as_ref();

        let start_before = ms_to_cs(kf.start_before_ms);
        let start_after = ms_to_cs(kf.start_after_ms);
        let end_before = ms_to_cs(kf.end_before_ms);
        let end_after = ms_to_cs(kf.end_after_ms);

        // O(N + K) two-pointer scan when items are in non-decreasing start order, with
        // O(log K) galloping/binary-search fallback on jumps or dense keyframes.
        let mut kf_pos = 0usize;
        let mut prev_start = 0u32;
        for item in &mut items {
            if !ALL_SELECTED && !item.is_selected() {
                continue;
            }
            if item.start_cs < prev_start {
                kf_pos = kfs.partition_point(|&t| t < item.start_cs);
            } else {
                kf_pos = advance_kf_pos(kfs, kf_pos, item.start_cs);
            }
            prev_start = item.start_cs;

            let snapped_start = snap_at_pos(item.start_cs, kfs, kf_pos, start_before, start_after);

            let end_pos = if item.end_cs >= item.start_cs {
                advance_kf_pos(kfs, kf_pos, item.end_cs)
            } else {
                kfs.partition_point(|&t| t < item.end_cs)
            };
            let snapped_end = snap_at_pos(item.end_cs, kfs, end_pos, end_before, end_after);

            if snapped_start < snapped_end {
                item.start_cs = snapped_start;
                item.end_cs = snapped_end;
            } else if snapped_start == snapped_end {
                if item.start_cs == item.end_cs {
                    item.start_cs = snapped_start;
                    item.end_cs = snapped_end;
                } else if snapped_start < item.end_cs && snapped_end <= item.start_cs {
                    // Both endpoints snapped to a keyframe at/before start (e.g. a 1-frame sign
                    // starting at a cut): snap start cleanly without collapsing end onto start.
                    item.start_cs = snapped_start;
                } else if snapped_end > item.start_cs && snapped_start >= item.end_cs {
                    // Both endpoints snapped to a keyframe at/after end: snap end without collapsing.
                    item.end_cs = snapped_end;
                } else if snapped_start.abs_diff(item.start_cs) <= snapped_end.abs_diff(item.end_cs)
                {
                    item.start_cs = snapped_start;
                } else {
                    item.end_cs = snapped_end;
                }
            } else if snapped_start <= item.end_cs {
                item.start_cs = snapped_start;
            } else if snapped_end >= item.start_cs {
                item.end_cs = snapped_end;
            } else if snapped_start.abs_diff(item.start_cs) <= snapped_end.abs_diff(item.end_cs) {
                item.start_cs = snapped_start;
                item.end_cs = snapped_start;
            } else {
                item.start_cs = snapped_end;
                item.end_cs = snapped_end;
            }
        }
    }

    // Emit compact timestamp changes only for lines whose timestamps actually changed.
    let mut changes = Vec::with_capacity(items.len());
    for item in items {
        if !ALL_SELECTED && !item.is_selected() {
            continue;
        }
        let row_idx = item.index_for::<ALL_SELECTED>() as usize;
        if let Some(ev) = events_sec.get_event(row_idx) {
            let new_start = AssTime::from_cs(item.start_cs);
            let new_end = AssTime::from_cs(item.end_cs);
            if new_start != ev.start() || new_end != ev.end() {
                changes.push(EventTimeChange {
                    index: row_idx,
                    before_start: ev.start(),
                    before_end: ev.end(),
                    after_start: new_start,
                    after_end: new_end,
                });
            }
        }
    }

    EditCommand::ModifyEventTimes(changes)
}

#[derive(Clone, Copy)]
enum BiasMode {
    ExtendPrev,
    PullNext,
    Midpoint,
    General(f64),
}

#[inline]
fn compute_biased_shift(span: u32, mode: BiasMode) -> u32 {
    match mode {
        BiasMode::ExtendPrev => span,
        BiasMode::PullNext => 0,
        BiasMode::Midpoint => span.saturating_add(1) / 2,
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        BiasMode::General(inv_bias) => (f64::from(span) * inv_bias).round() as u32,
    }
}

#[inline]
const fn ms_to_cs(ms: u32) -> u32 {
    ms.saturating_add(5) / 10
}

/// Snaps `time_cs` to the closest eligible keyframe around `pos` (first index where `kfs[pos] >= time_cs`).
#[inline]
fn snap_at_pos(time_cs: u32, kfs: &[u32], pos: usize, before_cs: u32, after_cs: u32) -> u32 {
    let mut best: Option<(u32, u32)> = None; // (distance, kf_cs)

    if pos < kfs.len() {
        let kf = kfs[pos];
        let dist = kf.abs_diff(time_cs);
        if dist <= before_cs {
            best = Some((dist, kf));
        }
    }
    if pos > 0 {
        let kf = kfs[pos - 1];
        let dist = time_cs.abs_diff(kf);
        if dist <= after_cs && best.is_none_or(|(best_d, _)| dist < best_d) {
            best = Some((dist, kf));
        }
    }

    best.map_or(time_cs, |(_, kf)| kf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ass_core::{AssEvent, EventEntry};

    #[test]
    fn lead_in_out_adjacent_linking_and_keyframe_snapping_handle_edge_cases() {
        let mut script = ScriptFile::new_default();
        let mut comment = AssEvent::dialogue(AssTime::from_cs(100), AssTime::from_cs(200), "Cmt");
        comment.set_kind(EventKind::Comment);
        script.ensure_events_section_mut().set_entries(vec![
            EventEntry::Event(comment),
            // Line 1: 100..280 cs; Line 2: 300..490 cs (20 cs = 200 ms gap).
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(100),
                AssTime::from_cs(280),
                "First",
            )),
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(300),
                AssTime::from_cs(490),
                "Second",
            )),
        ]);

        // Keyframes at 95 cs and 500 cs.
        let kfs = [95u32, 500u32];
        let cmd = timing_post_process(
            &script,
            TppOptions {
                lead_in_ms: Some(0),
                lead_out_ms: Some(0),
                adjacent: Some(AdjacentLinkConfig {
                    threshold_ms: 250,
                    bias: 0.5,
                    prevent_overlap: false,
                }),
                keyframes: Some(KeyframeSnapConfig {
                    keyframes_cs: &kfs,
                    start_before_ms: 100,
                    start_after_ms: 100,
                    end_before_ms: 150,
                    end_after_ms: 100,
                }),
                skip_comments: true,
                styles_filter: None,
            },
        );
        cmd.apply(&mut script).expect("apply tpp");

        let evs: Vec<&AssEvent> = script.events().collect();
        // Comment untouched.
        assert_eq!(evs[0].start(), AssTime::from_cs(100));
        // Line 1 start snapped back 5 cs to keyframe 95; end met Line 2 at midpoint 290.
        assert_eq!(evs[1].start(), AssTime::from_cs(95));
        assert_eq!(evs[1].end(), AssTime::from_cs(290));
        // Line 2 start met at 290; end snapped forward 10 cs to keyframe 500.
        assert_eq!(evs[2].start(), AssTime::from_cs(290));
        assert_eq!(evs[2].end(), AssTime::from_cs(500));
    }

    #[test]
    fn adjacent_overlap_resolution_and_line_crossing_keyframe() {
        let mut script = ScriptFile::new_default();
        script.ensure_events_section_mut().set_entries(vec![
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(100),
                AssTime::from_cs(220),
                "A",
            )),
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(200),
                AssTime::from_cs(350),
                "B",
            )),
        ]);

        // Keyframe at 250 cs is inside Line B (200..350), far from both endpoints -> no snap.
        let kfs = [250u32];
        let cmd = timing_post_process(
            &script,
            TppOptions {
                lead_in_ms: None,
                lead_out_ms: None,
                adjacent: Some(AdjacentLinkConfig {
                    threshold_ms: 300,
                    bias: 0.5,
                    prevent_overlap: true,
                }),
                keyframes: Some(KeyframeSnapConfig {
                    keyframes_cs: &kfs,
                    start_before_ms: 100,
                    start_after_ms: 100,
                    end_before_ms: 100,
                    end_after_ms: 100,
                }),
                skip_comments: true,
                styles_filter: None,
            },
        );
        cmd.apply(&mut script).expect("apply");
        let evs: Vec<&AssEvent> = script.events().collect();
        assert_eq!(evs[0].end(), AssTime::from_cs(210));
        assert_eq!(evs[1].start(), AssTime::from_cs(210));
        assert_eq!(evs[1].end(), AssTime::from_cs(350));
    }

    #[test]
    fn spanning_background_line_does_not_skip_outer_link_or_collapse_inner() {
        let mut script = ScriptFile::new_default();
        script.ensure_events_section_mut().set_entries(vec![
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(0),
                AssTime::from_cs(250),
                "A-bg",
            )),
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(100),
                AssTime::from_cs(150),
                "B-inner",
            )),
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(270),
                AssTime::from_cs(350),
                "C-next",
            )),
        ]);

        let cmd = timing_post_process(
            &script,
            TppOptions {
                adjacent: Some(AdjacentLinkConfig {
                    threshold_ms: 300,
                    bias: 0.5,
                    prevent_overlap: true,
                }),
                ..TppOptions::default()
            },
        );
        cmd.apply(&mut script).expect("apply");
        let evs: Vec<&AssEvent> = script.events().collect();
        // B-inner must not be collapsed; A-bg and C-next must link at midpoint 260.
        assert_eq!(evs[1].start(), AssTime::from_cs(100));
        assert_eq!(evs[1].end(), AssTime::from_cs(150));
        assert_eq!(evs[0].end(), AssTime::from_cs(260));
        assert_eq!(evs[2].start(), AssTime::from_cs(260));
    }

    #[test]
    fn enclosed_dialogue_lines_still_link_under_spanning_logo_and_nan_bias_defaults_to_midpoint() {
        let mut script = ScriptFile::new_default();
        script.ensure_events_section_mut().set_entries(vec![
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(0),
                AssTime::from_cs(1000),
                "Logo",
            )),
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(100),
                AssTime::from_cs(200),
                "D1",
            )),
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(220),
                AssTime::from_cs(300),
                "D2",
            )),
        ]);

        let cmd = timing_post_process(
            &script,
            TppOptions {
                adjacent: Some(AdjacentLinkConfig {
                    threshold_ms: 300,
                    bias: f64::NAN,
                    prevent_overlap: false,
                }),
                ..TppOptions::default()
            },
        );
        cmd.apply(&mut script).expect("apply");
        let evs: Vec<&AssEvent> = script.events().collect();
        assert_eq!(evs[0].start(), AssTime::from_cs(0));
        assert_eq!(evs[0].end(), AssTime::from_cs(1000));
        assert_eq!(evs[1].end(), AssTime::from_cs(210));
        assert_eq!(evs[2].start(), AssTime::from_cs(210));
    }

    #[test]
    fn keyframe_snap_inversion_unsorted_kfs_and_empty_noop() {
        let empty = ScriptFile::new_default();
        assert_eq!(
            timing_post_process(&empty, TppOptions::default()),
            EditCommand::ModifyEventTimes(Vec::new())
        );

        let mut script = ScriptFile::new_default();
        script
            .ensure_events_section_mut()
            .set_entries(vec![EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(100),
                AssTime::from_cs(108),
                "Short",
            ))]);
        let kfs = [110u32, 95u32]; // unsorted
        let cmd = timing_post_process(
            &script,
            TppOptions {
                keyframes: Some(KeyframeSnapConfig {
                    keyframes_cs: &kfs,
                    start_before_ms: 200,
                    start_after_ms: 0,
                    end_before_ms: 0,
                    end_after_ms: 200,
                }),
                ..TppOptions::default()
            },
        );
        cmd.apply(&mut script).expect("apply");
        let ev = script.events().next().unwrap();
        assert!(ev.start() <= ev.end());
        assert_eq!(ev.start(), AssTime::from_cs(110));
    }

    #[test]
    fn w14_6b_ui_69_selected_only_preserves_unselected_neighbor_overlap_checks() {
        use std::collections::BTreeSet;

        let mut script = ScriptFile::new_default();
        script.ensure_events_section_mut().set_entries(vec![
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(0),
                AssTime::from_cs(100),
                "Selected 0",
            )),
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(110),
                AssTime::from_cs(200),
                "Unselected neighbor 1",
            )),
        ]);
        let selected: BTreeSet<usize> = [0].into_iter().collect();
        let cmd = timing_post_process_selected(
            &script,
            TppOptions {
                lead_in_ms: None,
                lead_out_ms: Some(300),
                adjacent: Some(AdjacentLinkConfig {
                    threshold_ms: 500,
                    bias: 0.5,
                    prevent_overlap: true,
                }),
                keyframes: None,
                skip_comments: true,
                styles_filter: None,
            },
            Some(&selected),
        );
        cmd.apply(&mut script).expect("apply");
        let times: Vec<(u32, u32)> = script
            .events()
            .map(|e| (e.start().as_cs(), e.end().as_cs()))
            .collect();
        assert_eq!(times, vec![(0, 110), (110, 200)]);
    }

    #[test]
    fn tpp_item_stays_12_bytes_and_all_selected_matches_full_set() {
        use std::collections::BTreeSet;

        assert_eq!(std::mem::size_of::<TppItem>(), 12);
        let item_all = TppItem::new_for::<true>(42, 10, 20, true);
        assert_eq!(item_all.index_for::<true>(), 42);
        let item_sel = TppItem::new_for::<false>(42, 10, 20, true);
        let item_unsel = TppItem::new_for::<false>(42, 10, 20, false);
        assert_eq!(item_sel.index_for::<false>(), 42);
        assert!(item_sel.is_selected());
        assert_eq!(item_unsel.index_for::<false>(), 42);
        assert!(!item_unsel.is_selected());

        let mut script = ScriptFile::new_default();
        script.ensure_events_section_mut().set_entries(vec![
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(100),
                AssTime::from_cs(200),
                "A",
            )),
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(230),
                AssTime::from_cs(300),
                "B",
            )),
        ]);
        let opts = TppOptions {
            lead_in_ms: Some(100),
            lead_out_ms: Some(100),
            adjacent: Some(AdjacentLinkConfig {
                threshold_ms: 500,
                bias: 0.5,
                prevent_overlap: true,
            }),
            keyframes: Some(KeyframeSnapConfig {
                keyframes_cs: &[90, 310],
                start_before_ms: 150,
                start_after_ms: 150,
                end_before_ms: 150,
                end_after_ms: 150,
            }),
            skip_comments: true,
            styles_filter: None,
        };
        let all: BTreeSet<usize> = [0, 1].into_iter().collect();
        let cmd_none = timing_post_process(&script, opts);
        let cmd_sel_all = timing_post_process_selected(&script, opts, Some(&all));
        let mut s1 = script.clone();
        let mut s2 = script;
        cmd_none.apply(&mut s1).expect("apply all");
        cmd_sel_all.apply(&mut s2).expect("apply sel all");
        let t1: Vec<_> = s1.events().map(|e| (e.start(), e.end())).collect();
        let t2: Vec<_> = s2.events().map(|e| (e.start(), e.end())).collect();
        assert_eq!(t1, t2);
    }

    #[test]
    fn keyframe_snap_at_23976fps_boundary_preserves_one_frame_sign_and_fixes_bleed() {
        // 23.976 fps frame 27 cut: TimeType::Start(27) = End(26) = 111 cs, End(27) = 115 cs.
        let kfs = [111u32];
        let mut script = ScriptFile::new_default();
        script.ensure_events_section_mut().set_entries(vec![
            // 1-frame post-cut sign at frame 27 (must NOT collapse to 111..111 when end_after=80ms).
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(111),
                AssTime::from_cs(115),
                "Sign-27",
            )),
            // Late-starting 1-frame sign inside frame 27 (snaps start back to 111, keeps end 115).
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(113),
                AssTime::from_cs(115),
                "Late-27",
            )),
            // Pre-cut line bleeding 3 cs past the keyframe into frame 27 -> end pulls back to 111.
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(50),
                AssTime::from_cs(114),
                "Pre-bleed",
            )),
            // Post-cut line starting 3 cs late (114 cs) -> start pulls back to keyframe 111.
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(114),
                AssTime::from_cs(250),
                "Post-late",
            )),
        ]);

        let cmd = timing_post_process(
            &script,
            TppOptions {
                keyframes: Some(KeyframeSnapConfig {
                    keyframes_cs: &kfs,
                    start_before_ms: 80,
                    start_after_ms: 80,
                    end_before_ms: 80,
                    end_after_ms: 80,
                }),
                ..TppOptions::default()
            },
        );
        cmd.apply(&mut script).expect("apply");

        let times: Vec<(u32, u32)> = script
            .events()
            .map(|e| (e.start().as_cs(), e.end().as_cs()))
            .collect();
        assert_eq!(times[0], (111, 115));
        assert_eq!(times[1], (111, 115));
        assert_eq!(times[2], (50, 111));
        assert_eq!(times[3], (111, 250));
    }

    #[test]
    fn exiting_spanning_outer_line_also_links_inner_line_with_next() {
        // A-outer (0..250), B-inner (100..235), C-next (260..400) with threshold = 100 ms (10 cs).
        // C-next is within 10 cs of A-outer (250..260), so A links to C (midpoint 255).
        // Wait: what if threshold is 300 ms (30 cs), and A-outer ends at 200 while B-inner ends at 250?
        // Actually test exact H11B-09 scenario: A-outer (0..200), B-inner (100..240), wait - B starts inside A
        // (start 100 < 200) and ends at 195 while A ends at 180? No, if B ends <= A.end (inner),
        // e.g. A-outer (0..250), B-inner (100..245), C-next (265..400), thresh = 150ms (15 cs):
        // A (250) and C (265): gap = 15 cs <= 15 cs? Wait: make A-outer end at 240 and B-inner end at 235
        // would still link A->C at 252. Better: A-outer (0..230), B-inner (100..228), C-next (242..400) with
        // threshold = 150 ms (15 cs), OR A (0..200), B (100..250)? Wait: B (100..248) is NOT inner if > A.end!
        // With bias = 0.0 (C pulls to A, A unchanged): A (0..240), B (100..238), C (260..400), thresh = 250 ms:
        // Wait: with prev=A, A (240) and C (260) link first, moving A.end from 240 to 250 and C.start from 260 to 250
        // (or bias = 0.0 keeps A.end = 240, C.start = 240 -> items[prev].end == items[curr].start == 240).
        // When does items[prev].end != items[curr].start? When gap > threshold between A and C (e.g. A=0..220, C=260..400, gap=40>30),
        // while B=100..235 (wait: that means B.end > A.end so B wasn't inner, EXCEPT wait: in Pass 2 look at line 306:
        // B.end <= prev.end (A=0..240, B=100..235)! Here A is 0..240, B is 100..235, C is 265..400, threshold = 300ms (30cs):
        // Wait: gap(A, C) = 265 - 240 = 25 <= 30, so A and C DO link. What if gap(A, C) > thresh? Then gap(B, C) is even larger!
        // When does A link fail or succeed leaving gap? ONLY if prev != curr didn't link OR when B ends AFTER A? Wait:
        // `items[curr].end_cs <= items[prev].end_cs` ONLY enters `inner_prev = Some(curr)` when B.end <= A.end.
        // Wait: if `prevent_overlap = true` and C.start < A.end? No, A=0..300, B=100..250, C=270..400!
        // LOOK! A = 0..300, B = 100..250, C = 270..400 with bias=0.5, prevent_overlap=true, thresh=500ms:
        // Step 1: prev=A (0..300), curr=B (100..250): B is inside A (250 <= 300) -> inner_prev = Some(B).
        // Step 2: prev=A (0..300), curr=C (270..400): overlap 30 cs <= thresh 50 cs!
        //   link_pair(A, C) sets A.end = 285, C.start = 285? Wait: overlap midpoint = 285, so items[prev].end == items[curr].start!
        // When are items[prev].end != items[curr].start?
        // When A=0..300, B=100..250, C=240..400? No, midpoint=270, A.end=270=C.start.
        // When bias makes it unlinked: gap > thresh! E.g. A=0..1000 (spanning line!), B=100..250, C=270..400 with thresh=300ms (30 cs):
        // overlap(A, C) = 1000 - 270 = 730 cs > 30 cs! So link_pair(A, C) does NOTHING because dist 730 > 30!
        // Thus A.end (1000) != C.start (270), AND C.end (400) > B.end (250), AND gap(B, C) = 270 - 250 = 20 cs <= 30 cs!
        // Before fix, B and C were NEVER linked!
        let mut script = ScriptFile::new_default();
        script.ensure_events_section_mut().set_entries(vec![
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(0),
                AssTime::from_cs(1000),
                "A-sign",
            )),
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(100),
                AssTime::from_cs(250),
                "B-inner",
            )),
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(270),
                AssTime::from_cs(400),
                "C-next",
            )),
        ]);

        let cmd = timing_post_process(
            &script,
            TppOptions {
                adjacent: Some(AdjacentLinkConfig {
                    threshold_ms: 300,
                    bias: 0.5,
                    prevent_overlap: true,
                }),
                ..TppOptions::default()
            },
        );
        cmd.apply(&mut script).expect("apply");
        let evs: Vec<&AssEvent> = script.events().collect();
        // A-sign is far too long to link with C-next, so B-inner (end 250) and C-next (start 270) link at 260!
        assert_eq!(evs[0].end(), AssTime::from_cs(1000));
        assert_eq!(evs[1].end(), AssTime::from_cs(260));
        assert_eq!(evs[2].start(), AssTime::from_cs(260));
    }
}
