//! Quick timing: "Jump to next speech" algorithm for fast subtitle timing.
//!
//! Finds the next VAD speech span after the previous dialogue line's end time and computes
//! snapped `(start_ms, end_ms)` boundaries according to the owner's rules:
//! 1. A keyframe near the speech start or end wins and snaps exactly to that keyframe.
//! 2. Otherwise `start` is the nearest 100 ms ruler tick (`x.x0 s`) strictly before the speech
//!    onset with a gap `< 0.20 s` (`< 200 ms`).
//! 3. For `end`: if the next timed line or next speech span follows closely (gap from this speech
//!    end to the next line's computed start `<= 0.40 s`), `end` snaps continuously to that next
//!    start; otherwise `end` is a 100 ms ruler tick after the speech end, up to `0.40 s` after it.
//! 4. Any boundary not snapped to a keyframe is always on a 100 ms ruler tick (unless clamping
//!    against an existing non-tick neighbour leaves no room).
//! 5. Never overlap the previous or next line.

use crate::{SnapIndex, SpeechSegment, TimeRangeMs};

/// Configuration for [`compute_quick_timing_next_speech`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuickTimingConfig {
    /// Maximum distance (ms) from speech onset to snap `start` to a keyframe (default `200`).
    pub keyframe_snap_start_ms: i64,
    /// Maximum distance (ms) from speech end to snap `end` to a keyframe (default `200`).
    pub keyframe_snap_end_ms: i64,
    /// Maximum gap (ms) before speech onset for the 100 ms start ruler tick (default `200`, strict `<`).
    pub start_max_gap_ms: i64,
    /// Maximum gap (ms) from speech end to next line/speech start for continuous end, and maximum
    /// lead-out after speech end (default `400`, inclusive `<=`).
    pub end_max_gap_ms: i64,
    /// Preferred reading-time lead-out (ms) after speech end when not continuous (default `300`).
    pub end_preferred_lead_out_ms: i64,
    /// Audio ruler tick interval in milliseconds (default `100` ms = `0.10 s`).
    pub tick_ms: i64,
}

impl Default for QuickTimingConfig {
    fn default() -> Self {
        Self {
            keyframe_snap_start_ms: 200,
            keyframe_snap_end_ms: 200,
            start_max_gap_ms: 200,
            end_max_gap_ms: 400,
            end_preferred_lead_out_ms: 300,
            tick_ms: 100,
        }
    }
}

/// Output of [`compute_quick_timing_next_speech`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuickTimingResult {
    /// Computed `(start_ms, end_ms)` range for the subtitle line.
    pub range: TimeRangeMs,
    /// Underlying VAD speech segment that was selected.
    pub speech: SpeechSegment,
    /// Whether `range.start_ms` snapped to a keyframe.
    pub start_snapped_to_keyframe: bool,
    /// Whether `range.end_ms` snapped to a keyframe.
    pub end_snapped_to_keyframe: bool,
    /// Whether `range.end_ms` was made continuous with the next line or next speech span.
    pub end_continuous: bool,
}

#[inline]
const fn floor_tick(ms: i64, tick_ms: i64) -> i64 {
    if ms >= 0 {
        if tick_ms == 100 {
            ms - (ms % 100)
        } else {
            ms - (ms % tick_ms)
        }
    } else {
        ms.div_euclid(tick_ms) * tick_ms
    }
}

#[inline]
const fn ceil_tick(ms: i64, tick_ms: i64) -> i64 {
    floor_tick(ms.saturating_add(tick_ms - 1), tick_ms)
}

#[inline]
fn compute_start_boundary_tick(onset: i64, cfg: &QuickTimingConfig, tick_ms: i64) -> (i64, bool) {
    if onset == 0 {
        return (0, false);
    }
    // Nearest 100 ms tick strictly before onset: gap is in 1..=tick_ms (always < 200 ms for 100 ms tick).
    let mut tick = floor_tick(onset - 1, tick_ms).max(0);
    let max_gap = cfg.start_max_gap_ms.max(1);
    while onset - tick >= max_gap && tick + tick_ms <= onset {
        tick += tick_ms;
    }
    (tick, false)
}

#[inline]
fn compute_start_boundary_init(
    speech_start_ms: i64,
    snap_index: &SnapIndex,
    cfg: &QuickTimingConfig,
    tick_ms: i64,
    kf_hint: &mut usize,
) -> (i64, bool) {
    let onset = speech_start_ms.max(0);
    if cfg.keyframe_snap_start_ms > 0
        && let Some(kf_ms) =
            snap_index.nearest_keyframe_start_init_hint(onset, cfg.keyframe_snap_start_ms, kf_hint)
        && kf_ms >= 0
    {
        return (kf_ms, true);
    }
    compute_start_boundary_tick(onset, cfg, tick_ms)
}

#[inline]
fn compute_start_boundary_hinted(
    speech_start_ms: i64,
    snap_index: &SnapIndex,
    cfg: &QuickTimingConfig,
    tick_ms: i64,
    kf_hint: &mut usize,
) -> (i64, bool) {
    let onset = speech_start_ms.max(0);
    if cfg.keyframe_snap_start_ms > 0
        && let Some(kf_ms) =
            snap_index.nearest_keyframe_start_hinted(onset, cfg.keyframe_snap_start_ms, kf_hint)
        && kf_ms >= 0
    {
        return (kf_ms, true);
    }
    compute_start_boundary_tick(onset, cfg, tick_ms)
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn compute_end_boundary(
    seg: SpeechSegment,
    next_seg: Option<SpeechSegment>,
    start_ms: i64,
    next_bound: Option<i64>,
    snap_index: &SnapIndex,
    audio_duration_ms: i64,
    cfg: &QuickTimingConfig,
    tick_ms: i64,
    kf_hint: &mut usize,
) -> (i64, bool, bool) {
    // Rule (1): Keyframe near speech end wins (provided it does not violate overlap or duration bounds).
    if cfg.keyframe_snap_end_ms > 0
        && let Some(kf_ms) = snap_index
            .nearest_keyframe_end_hinted(seg.end_ms, cfg.keyframe_snap_end_ms, kf_hint)
            .filter(|&kf| {
                kf >= start_ms
                    && next_bound.is_none_or(|nb| kf <= nb)
                    && (audio_duration_ms <= 0 || kf <= audio_duration_ms)
            })
    {
        return (kf_ms, true, false);
    }

    let max_gap = cfg.end_max_gap_ms.max(0);
    // Rule (3a): Continuous with existing next timed line if gap <= 0.40 s.
    let cont_next_line = next_bound.filter(|&nb| nb >= seg.end_ms && nb - seg.end_ms <= max_gap);
    // Rule (3b): Continuous with next speech segment's computed start if gap <= 0.40 s.
    let max_start_shift = cfg.keyframe_snap_start_ms.max(0).max(tick_ms);
    let cont_next_speech = next_seg.and_then(|ns_seg| {
        let ns_onset = ns_seg.start_ms.max(0);
        if ns_onset.saturating_sub(seg.end_ms) > max_gap.saturating_add(max_start_shift) {
            return None;
        }
        let (ns, ns_kf) =
            compute_start_boundary_hinted(ns_seg.start_ms, snap_index, cfg, tick_ms, kf_hint);
        let within_next_line = next_bound.is_none_or(|nb| ns <= nb);
        if within_next_line && ns >= seg.end_ms && ns - seg.end_ms <= max_gap {
            Some((ns, ns_kf))
        } else {
            None
        }
    });

    match (cont_next_line, cont_next_speech) {
        (Some(nl), Some((ns, ns_kf))) => {
            if nl <= ns {
                (nl, false, true)
            } else {
                (ns, ns_kf, true)
            }
        }
        (Some(nl), None) => (nl, false, true),
        (None, Some((ns, ns_kf))) => (ns, ns_kf, true),
        (None, None) => {
            // Rule (3c): 100 ms tick AFTER speech end, up to end_max_gap_ms (0.40 s) after it.
            let lead_out = cfg
                .end_preferred_lead_out_ms
                .clamp(tick_ms, max_gap.max(tick_ms));
            let target = seg.end_ms.saturating_add(lead_out);
            let mut tick = floor_tick(target, tick_ms);
            if tick <= seg.end_ms {
                tick = floor_tick(seg.end_ms, tick_ms).saturating_add(tick_ms);
            }
            let max_tick = floor_tick(seg.end_ms.saturating_add(max_gap), tick_ms);
            if tick > max_tick && max_tick > seg.end_ms {
                tick = max_tick;
            }
            (tick, false, false)
        }
    }
}

/// Computes the next speech span's snapped `[start_ms, end_ms]` range after `prev_end_ms`.
///
/// Returns `None` when no VAD speech segment extends meaningfully past `prev_end_ms` (or no
/// non-overlapping interval fits before `next_line_start_ms`).
#[must_use]
pub fn compute_quick_timing_next_speech(
    mut segments: &[SpeechSegment],
    prev_end_ms: i64,
    next_line_start_ms: Option<i64>,
    snap_index: &SnapIndex,
    audio_duration_ms: i64,
    cfg: QuickTimingConfig,
) -> Option<QuickTimingResult> {
    take_next_speech(
        &mut segments,
        prev_end_ms,
        next_line_start_ms,
        snap_index,
        audio_duration_ms,
        cfg,
    )
}

// Consume the selected source island independently of its snapped subtitle end.
fn take_next_speech(
    segments: &mut &[SpeechSegment],
    prev_end_ms: i64,
    next_line_start_ms: Option<i64>,
    snap_index: &SnapIndex,
    audio_duration_ms: i64,
    cfg: QuickTimingConfig,
) -> Option<QuickTimingResult> {
    let tick_ms = cfg.tick_ms.max(1);
    let prev = prev_end_ms.max(0);
    let next_bound = next_line_start_ms.map(|t| t.max(0));

    if audio_duration_ms > 0 && prev >= audio_duration_ms {
        return None;
    }
    if let Some(nb) = next_bound
        && nb <= prev
    {
        return None;
    }

    // Find the first speech segment whose end extends meaningfully past `prev` (> prev + 50 ms).
    let threshold = prev.saturating_add(50);
    let idx = segments.partition_point(|s| s.end_ms <= threshold);
    let (&seg, rest) = segments[idx..].split_first()?;
    *segments = rest;

    if audio_duration_ms > 0 && seg.start_ms >= audio_duration_ms {
        return None;
    }
    if let Some(nb) = next_bound
        && seg.start_ms >= nb
    {
        return None;
    }

    // Share one locality hint across start / end / next-segment keyframe lookups.
    let mut kf_hint = 0usize;

    // Rules (1) & (2): Compute START, then guard against overlapping previous/next lines.
    let (mut start_ms, mut start_kf) =
        compute_start_boundary_init(seg.start_ms, snap_index, &cfg, tick_ms, &mut kf_hint);
    if start_ms < prev {
        start_kf = false;
        let aligned = ceil_tick(prev, tick_ms);
        let upper_ok = next_bound.is_none_or(|nb| aligned <= nb);
        start_ms = if aligned <= seg.end_ms && upper_ok {
            aligned
        } else {
            prev
        };
    }
    if let Some(nb) = next_bound
        && start_ms > nb
    {
        start_ms = nb;
        start_kf = false;
    }

    // Rules (1) & (3): Compute END.
    let (mut end_ms, mut end_kf, mut end_continuous) = compute_end_boundary(
        seg,
        rest.first().copied(),
        start_ms,
        next_bound,
        snap_index,
        audio_duration_ms,
        &cfg,
        tick_ms,
        &mut kf_hint,
    );

    // Clamp to audio duration (preserving 100 ms tick if not keyframe-snapped).
    if audio_duration_ms > 0 && end_ms > audio_duration_ms {
        end_kf = false;
        end_continuous = false;
        let floored = floor_tick(audio_duration_ms, tick_ms);
        end_ms = if floored >= start_ms {
            floored
        } else {
            audio_duration_ms.max(start_ms)
        };
    }

    // Final overlap guard with next line (Rule 5).
    if let Some(nb) = next_bound
        && end_ms > nb
    {
        end_kf = false;
        let floored = floor_tick(nb, tick_ms);
        end_ms = if floored >= start_ms && !end_continuous {
            floored
        } else {
            nb.max(start_ms)
        };
    }

    end_ms = end_ms.max(start_ms);

    Some(QuickTimingResult {
        range: TimeRangeMs { start_ms, end_ms },
        speech: seg,
        start_snapped_to_keyframe: start_kf,
        end_snapped_to_keyframe: end_kf,
        end_continuous,
    })
}

/// Computes fallback `(start_ms, end_ms)` timings for `remaining` lines when VAD speech segments
/// are exhausted. When no room remains, use a zero-width sentinel at the hard limit.
fn append_fallback_alignments(
    out: &mut Vec<(i64, i64)>,
    remaining: usize,
    mut cursor_ms: i64,
    next_bound_ms: Option<i64>,
    default_duration_ms: i64,
    audio_duration_ms: i64,
) {
    if remaining == 0 {
        return;
    }
    let desired_dur = default_duration_ms.max(10);
    let upper_cap = match (next_bound_ms.filter(|&b| b >= 0), audio_duration_ms) {
        (Some(nb), dur) if dur > 0 => Some(nb.min(dur)),
        (Some(nb), _) => Some(nb),
        (None, dur) if dur > 0 => Some(dur),
        (None, _) => None,
    };

    for idx in 0..remaining {
        let start_ms = match upper_cap {
            Some(cap) => cursor_ms.max(0).min(cap),
            None => cursor_ms.max(0),
        };
        let lines_left = i64::try_from(remaining - idx).unwrap_or(i64::MAX);
        let end_ms = match upper_cap {
            Some(cap) if start_ms >= cap => cap,
            Some(cap) => {
                let headroom = cap - start_ms;
                let max_needed = desired_dur.saturating_mul(lines_left);
                let dur = if headroom >= max_needed {
                    desired_dur
                } else if headroom >= lines_left {
                    headroom / lines_left
                } else {
                    // Allocate 1 ms per line up to the hard ceiling `cap`, never overshooting it.
                    1
                };
                start_ms.saturating_add(dur).min(cap)
            }
            None => start_ms.saturating_add(desired_dur),
        };
        out.push((start_ms, end_ms));
        cursor_ms = end_ms;
    }
}

/// Aligns `count` selected lines sequentially to consecutive non-overlapping VAD speech segments
/// starting at or after `initial_prev_end_ms`, applying [`compute_quick_timing_next_speech`]'s
/// 5-rule timing and keyframe/ruler snapping.
///
/// Each source island is used at most once, even when its end snaps backward. Skip collapsed
/// candidates and use `default_duration_ms` only when no usable islands remain. A hard limit
/// can leave zero-width fallback rows; callers must validate durations at commit precision.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn align_lines_to_consecutive_speech(
    mut segments: &[SpeechSegment],
    count: usize,
    initial_prev_end_ms: i64,
    next_bound_ms: Option<i64>,
    default_duration_ms: i64,
    snap_index: &SnapIndex,
    audio_duration_ms: i64,
    cfg: QuickTimingConfig,
) -> Vec<(i64, i64)> {
    let mut out = Vec::with_capacity(count);
    let mut prev_end_ms = initial_prev_end_ms.max(0);
    while out.len() < count {
        let Some(res) = take_next_speech(
            &mut segments,
            prev_end_ms,
            next_bound_ms,
            snap_index,
            audio_duration_ms,
            cfg,
        ) else {
            break;
        };
        let TimeRangeMs { start_ms, end_ms } = res.range;
        if end_ms > start_ms {
            out.push((start_ms, end_ms));
            prev_end_ms = end_ms;
        }
    }
    let remaining = count - out.len();
    append_fallback_alignments(
        &mut out,
        remaining,
        prev_end_ms,
        next_bound_ms,
        default_duration_ms,
        audio_duration_ms,
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Case {
        name: &'static str,
        segments: &'static [(i64, i64)],
        prev_end: i64,
        next_line_start: Option<i64>,
        keyframes: &'static [i64],
        duration: i64,
        exp_start: i64,
        exp_end: i64,
        exp_start_kf: bool,
        exp_end_kf: bool,
        exp_cont: bool,
    }

    fn run_cases(cases: &[Case]) {
        for c in cases {
            let segs: Vec<SpeechSegment> = c
                .segments
                .iter()
                .map(|&(start_ms, end_ms)| SpeechSegment { start_ms, end_ms })
                .collect();
            let snap_idx = SnapIndex::from_raw(c.keyframes.to_vec(), Vec::new());
            let res = compute_quick_timing_next_speech(
                &segs,
                c.prev_end,
                c.next_line_start,
                &snap_idx,
                c.duration,
                QuickTimingConfig::default(),
            )
            .unwrap_or_else(|| panic!("case '{}' returned None", c.name));

            assert_eq!(res.range.start_ms, c.exp_start, "case '{}' start", c.name);
            assert_eq!(res.range.end_ms, c.exp_end, "case '{}' end", c.name);
            assert_eq!(
                res.start_snapped_to_keyframe, c.exp_start_kf,
                "case '{}' start_kf",
                c.name
            );
            assert_eq!(
                res.end_snapped_to_keyframe, c.exp_end_kf,
                "case '{}' end_kf",
                c.name
            );
            assert_eq!(res.end_continuous, c.exp_cont, "case '{}' cont", c.name);
            assert!(
                res.range.start_ms >= c.prev_end,
                "case '{}' prev overlap",
                c.name
            );
            if let Some(nl) = c.next_line_start {
                assert!(res.range.end_ms <= nl, "case '{}' next overlap", c.name);
            }
            assert!(
                res.range.end_ms >= res.range.start_ms,
                "case '{}' non-inverted",
                c.name
            );
            if !res.start_snapped_to_keyframe {
                assert_eq!(
                    res.range.start_ms % 100,
                    0,
                    "case '{}' start on 100ms tick",
                    c.name
                );
            }
            if !res.end_snapped_to_keyframe && !res.end_continuous {
                assert_eq!(
                    res.range.end_ms % 100,
                    0,
                    "case '{}' end on 100ms tick",
                    c.name
                );
            }
        }
    }

    #[test]
    fn quick_timing_table_ticks_and_keyframes() {
        run_cases(&[
            Case {
                name: "isolated_speech_tick_rounding",
                segments: &[(1_230, 2_430)],
                prev_end: 0,
                next_line_start: None,
                keyframes: &[],
                duration: 10_000,
                exp_start: 1_200,
                exp_end: 2_700,
                exp_start_kf: false,
                exp_end_kf: false,
                exp_cont: false,
            },
            Case {
                name: "exact_tick_onset_takes_previous_tick",
                segments: &[(1_200, 2_400)],
                prev_end: 0,
                next_line_start: None,
                keyframes: &[],
                duration: 10_000,
                exp_start: 1_100,
                exp_end: 2_700,
                exp_start_kf: false,
                exp_end_kf: false,
                exp_cont: false,
            },
            Case {
                name: "keyframe_near_start_and_end_wins",
                segments: &[(1_230, 2_430)],
                prev_end: 0,
                next_line_start: None,
                keyframes: &[1_126, 2_544],
                duration: 10_000,
                exp_start: 1_126,
                exp_end: 2_544,
                exp_start_kf: true,
                exp_end_kf: true,
                exp_cont: false,
            },
            Case {
                name: "keyframe_far_ignored_uses_ticks",
                segments: &[(1_230, 2_430)],
                prev_end: 0,
                next_line_start: None,
                keyframes: &[800, 3_100],
                duration: 10_000,
                exp_start: 1_200,
                exp_end: 2_700,
                exp_start_kf: false,
                exp_end_kf: false,
                exp_cont: false,
            },
        ]);
    }

    #[test]
    fn quick_timing_table_continuous_vs_gap() {
        run_cases(&[
            Case {
                name: "continuous_with_close_next_speech",
                segments: &[(1_230, 2_430), (2_740, 3_500)],
                prev_end: 0,
                next_line_start: None,
                keyframes: &[],
                duration: 10_000,
                exp_start: 1_200,
                exp_end: 2_700,
                exp_start_kf: false,
                exp_end_kf: false,
                exp_cont: true,
            },
            Case {
                name: "continuous_with_next_speech_keyframe",
                segments: &[(1_230, 2_430), (2_820, 3_500)],
                prev_end: 0,
                next_line_start: None,
                keyframes: &[2_785],
                duration: 10_000,
                exp_start: 1_200,
                exp_end: 2_785,
                exp_start_kf: false,
                exp_end_kf: true,
                exp_cont: true,
            },
            Case {
                name: "continuous_with_existing_next_line",
                segments: &[(1_230, 2_430)],
                prev_end: 0,
                next_line_start: Some(2_650),
                keyframes: &[],
                duration: 10_000,
                exp_start: 1_200,
                exp_end: 2_650,
                exp_start_kf: false,
                exp_end_kf: false,
                exp_cont: true,
            },
            Case {
                name: "next_speech_far_not_continuous",
                segments: &[(1_230, 2_430), (3_350, 4_100)],
                prev_end: 0,
                next_line_start: None,
                keyframes: &[],
                duration: 10_000,
                exp_start: 1_200,
                exp_end: 2_700,
                exp_start_kf: false,
                exp_end_kf: false,
                exp_cont: false,
            },
        ]);
    }

    #[test]
    fn quick_timing_table_overlap_guards() {
        run_cases(&[
            Case {
                name: "overlap_guard_previous_line_exact_tick",
                segments: &[(1_200, 2_430)],
                prev_end: 1_200,
                next_line_start: None,
                keyframes: &[],
                duration: 10_000,
                exp_start: 1_200,
                exp_end: 2_700,
                exp_start_kf: false,
                exp_end_kf: false,
                exp_cont: false,
            },
            Case {
                name: "overlap_guard_previous_line_non_tick_rounds_up_to_tick",
                segments: &[(1_250, 2_430)],
                prev_end: 1_235,
                next_line_start: None,
                keyframes: &[],
                duration: 10_000,
                exp_start: 1_300,
                exp_end: 2_700,
                exp_start_kf: false,
                exp_end_kf: false,
                exp_cont: false,
            },
            Case {
                name: "overlap_guard_rejects_keyframe_before_prev_end",
                segments: &[(1_230, 2_430)],
                prev_end: 1_200,
                next_line_start: None,
                keyframes: &[1_150],
                duration: 10_000,
                exp_start: 1_200,
                exp_end: 2_700,
                exp_start_kf: false,
                exp_end_kf: false,
                exp_cont: false,
            },
            Case {
                name: "overlap_guard_next_line_rejects_past_keyframe",
                segments: &[(1_230, 2_430)],
                prev_end: 0,
                next_line_start: Some(2_500),
                keyframes: &[2_600],
                duration: 10_000,
                exp_start: 1_200,
                exp_end: 2_500,
                exp_start_kf: false,
                exp_end_kf: false,
                exp_cont: true,
            },
        ]);
    }

    #[test]
    fn quick_timing_returns_none_when_no_speech_after_prev_or_no_room() {
        let segs = [SpeechSegment {
            start_ms: 500,
            end_ms: 1_200,
        }];
        let snap = SnapIndex::default();
        assert!(
            compute_quick_timing_next_speech(
                &segs,
                1_500,
                None,
                &snap,
                5_000,
                QuickTimingConfig::default()
            )
            .is_none()
        );
        assert!(
            compute_quick_timing_next_speech(
                &segs,
                400,
                Some(400),
                &snap,
                5_000,
                QuickTimingConfig::default()
            )
            .is_none()
        );
    }

    #[test]
    fn quick_timing_clamping_to_duration_clears_continuous_and_rejects_past_eof() {
        let segs = [
            SpeechSegment {
                start_ms: 1_230,
                end_ms: 2_430,
            },
            SpeechSegment {
                start_ms: 2_740,
                end_ms: 3_500,
            },
        ];
        let snap = SnapIndex::default();
        // Duration ends at 2_600 ms (< next speech start 2_700 ms): end is clamped, not continuous.
        let res = compute_quick_timing_next_speech(
            &segs,
            0,
            None,
            &snap,
            2_600,
            QuickTimingConfig::default(),
        )
        .expect("result");
        assert_eq!(res.range.end_ms, 2_600);
        assert!(!res.end_continuous);

        // prev_end >= audio_duration_ms returns None.
        assert!(
            compute_quick_timing_next_speech(
                &segs,
                2_600,
                None,
                &snap,
                2_600,
                QuickTimingConfig::default()
            )
            .is_none()
        );
    }

    #[test]
    fn consecutive_speech_consumes_an_island_even_if_its_end_snaps_back() {
        let segments = [(110, 622), (1_170, 2_802), (3_180, 3_652)]
            .map(|(start_ms, end_ms)| SpeechSegment { start_ms, end_ms });
        let tc = keyframes::Timecodes::from_cfr(25, 1).expect("25 fps");
        let align = |frames: &[u32]| {
            let index =
                SnapIndex::build_with_timecodes(&ass_core::ScriptFile::default(), frames, &tc);
            align_lines_to_consecutive_speech(
                &segments,
                3,
                0,
                None,
                1_245,
                &index,
                12_000,
                QuickTimingConfig::default(),
            )
        };
        // At f68 the second end snaps to 2700, leaving 102 ms of already used speech.
        assert_eq!(
            align(&[0, 30, 68, 120, 154, 188, 241, 290]),
            [(0, 900), (1_180, 2_700), (3_100, 3_900)]
        );
        // An off-tick snap used to reuse the same island with nonzero width instead.
        assert_eq!(align(&[0, 30, 67])[2], (3_100, 3_900));
        assert_eq!(align(&[0, 290]), [(0, 900), (1_100, 3_100), (3_100, 3_900)]);
    }

    #[test]
    fn consecutive_speech_skips_collapsed_candidates_before_fallback() {
        let segments = [(910, 1_090), (1_910, 2_090), (3_180, 3_652)]
            .map(|(start_ms, end_ms)| SpeechSegment { start_ms, end_ms });
        let snap = SnapIndex::from_raw(vec![1_000, 2_000], vec![]);
        let align = |bound| {
            align_lines_to_consecutive_speech(
                &segments,
                2,
                0,
                bound,
                1_245,
                &snap,
                12_000,
                QuickTimingConfig::default(),
            )
        };
        // The first two islands snap both edges to the same keyframe.
        assert_eq!(align(None), [(3_100, 3_900), (3_900, 5_145)]);
        assert_eq!(align(Some(3_000)), [(0, 1_245), (1_245, 2_490)]);
    }

    #[test]
    fn align_lines_to_consecutive_speech_single_multi_keyframes_and_fallback() {
        let cfg = QuickTimingConfig::default();

        // 1. Single line snaps start + end to nearest speech segment.
        let one_seg = [SpeechSegment {
            start_ms: 1_120,
            end_ms: 2_310,
        }];
        let single = align_lines_to_consecutive_speech(
            &one_seg,
            1,
            0,
            None,
            2_000,
            &SnapIndex::default(),
            10_000,
            cfg,
        );
        assert_eq!(single, vec![(1_100, 2_600)]);

        // 2. Three consecutive lines snap cleanly without overlapping and join tight spans.
        let three_segs = [
            SpeechSegment {
                start_ms: 1_050,
                end_ms: 1_550,
            },
            SpeechSegment {
                start_ms: 1_780,
                end_ms: 2_420,
            },
            SpeechSegment {
                start_ms: 5_140,
                end_ms: 6_050,
            },
        ];
        let aligned = align_lines_to_consecutive_speech(
            &three_segs,
            3,
            0,
            None,
            1_500,
            &SnapIndex::default(),
            10_000,
            cfg,
        );
        assert_eq!(aligned.len(), 3);
        assert_eq!(aligned[0], (1_000, 1_700));
        assert_eq!(aligned[1], (1_700, 2_700));
        assert_eq!(aligned[2], (5_100, 6_300));
        for w in aligned.windows(2) {
            assert!(w[0].1 > w[0].0 && w[1].1 > w[1].0);
            assert!(w[1].0 >= w[0].1, "must not overlap: {aligned:?}");
        }

        // 3. Keyframe snapping wins near speech boundaries.
        let kf_snap = SnapIndex::from_raw(vec![1_012, 2_488], Vec::new());
        let kf_segs = [
            SpeechSegment {
                start_ms: 1_120,
                end_ms: 2_420,
            },
            SpeechSegment {
                start_ms: 4_050,
                end_ms: 4_820,
            },
        ];
        let kf_aligned =
            align_lines_to_consecutive_speech(&kf_segs, 2, 0, None, 1_500, &kf_snap, 10_000, cfg);
        assert_eq!(kf_aligned, vec![(1_012, 2_488), (4_000, 5_100)]);

        // 4. Fallback when fewer speech segments exist than selected lines (never inverted/overlapping).
        let fb = align_lines_to_consecutive_speech(
            &one_seg,
            4,
            0,
            None,
            1_500,
            &SnapIndex::default(),
            10_000,
            cfg,
        );
        assert_eq!(
            fb,
            vec![
                (1_100, 2_600),
                (2_600, 4_100),
                (4_100, 5_600),
                (5_600, 7_100)
            ]
        );
        for pair in &fb {
            assert!(pair.1 > pair.0);
        }

        // 5. Fallback bounded cleanly against next_bound_ms without overlap or zero-duration lines.
        let bounded = align_lines_to_consecutive_speech(
            &one_seg,
            3,
            0,
            Some(3_600),
            1_500,
            &SnapIndex::default(),
            10_000,
            cfg,
        );
        assert_eq!(bounded.len(), 3);
        assert_eq!(bounded[0], (1_100, 2_600));
        assert_eq!(bounded[1], (2_600, 3_100));
        assert_eq!(bounded[2], (3_100, 3_600));
    }

    #[test]
    fn h09_09_fallback_respects_hard_limit_with_5_lines_in_tight_15ms_and_sub_5ms_headroom() {
        // 5 lines in 15 ms headroom bounded by `min(next_bound_ms, audio_duration_ms)`.
        let aligned_15 = align_lines_to_consecutive_speech(
            &[],
            5,
            1_000,
            Some(1_015),
            1_500,
            &SnapIndex::default(),
            5_000,
            QuickTimingConfig::default(),
        );
        assert_eq!(aligned_15.len(), 5);
        assert_eq!(
            aligned_15,
            vec![
                (1_000, 1_003),
                (1_003, 1_006),
                (1_006, 1_009),
                (1_009, 1_012),
                (1_012, 1_015),
            ]
        );
        for &(s, e) in &aligned_15 {
            assert!(s >= 1_000 && e <= 1_015 && e > s);
        }

        // `audio_duration_ms < next_bound_ms` with headroom = 15 ms -> capped at `audio_duration_ms`.
        let mut out_dur_cap = Vec::new();
        append_fallback_alignments(&mut out_dur_cap, 5, 100, Some(500), 1_500, 115);
        assert_eq!(out_dur_cap.last().copied(), Some((112, 115)));

        // Tighter than 1 ms/line (`headroom = 3 ms < 5 lines`): NEVER overshoots `limit_ms`.
        let mut out_tiny = Vec::new();
        append_fallback_alignments(&mut out_tiny, 5, 100, Some(103), 1_500, 500);
        assert_eq!(out_tiny.len(), 5);
        for (idx, &(s, e)) in out_tiny.iter().enumerate() {
            assert!(
                s <= e && e <= 103,
                "line {idx} ({s}, {e}) exceeded hard ceiling 103"
            );
            if idx > 0 {
                assert!(s >= out_tiny[idx - 1].1);
            }
        }
        assert_eq!(out_tiny.last().copied(), Some((103, 103)));
    }
}
