//! Timeline difference classification and PTS-preserving playhead remapping between
//! Stage 1 (packet-derived) and Stage 2 (verified `BestSource`) presentation maps.
//!
//! All arithmetic uses integer nanoseconds on the audio-origin time base.

use crate::frame_time_map::FrameTimeMap;
use crate::timecodes::{TimeType, Timecodes};

/// Maximum number of evenly-spaced anchor samples evaluated by [`classify_timeline_diff`].
const MAX_ANCHOR_SAMPLES: usize = 256;
/// MAD ceiling (2 ms) for classifying a shift as a uniform [`TimelineDiffKind::GlobalOffset`].
const GLOBAL_OFFSET_MAD_NS: i64 = 2_000_000;
/// 90th-percentile deviation ceiling (5 ms) to distinguish global offset from local VFR drift.
const GLOBAL_OFFSET_P90_NS: i64 = 5_000_000;
/// Minimum frame-count expansion percentage (5%) for [`TimelineDiffKind::RffExpansion`].
const RFF_MIN_EXPANSION_NUM: usize = 5;
const RFF_MIN_EXPANSION_DEN: usize = 100;

/// Coarse classification of how Stage 2 (`verified`) differs from Stage 1 (`packet`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimelineDiffKind {
    /// Identical frame count, presentation timestamps, keyframes, and duration.
    ExactMatch,
    /// Uniform shift across the timeline (e.g., edit list, `.ts` start PTS, open-GOP offset).
    GlobalOffset { offset_ns: i64, mad_ns: i64 },
    /// Non-uniform timestamp drift across sections of the stream (VFR / B-frame reorder fixes).
    LocalVfrDrift {
        median_ns: i64,
        mad_ns: i64,
        max_abs_delta_ns: i64,
    },
    /// Verified stream expanded frame count significantly (e.g., soft-telecine RFF 23.976→29.97).
    RffExpansion {
        /// Expansion ratio in permille (`1250` = 1.25× frame count).
        ratio_milli: u32,
        extra_frames: usize,
    },
}

/// Summary report returned by [`classify_timeline_diff`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimelineDiffReport {
    pub kind: TimelineDiffKind,
    pub sampled_anchors: usize,
    pub median_delta_ns: i64,
    pub mad_ns: i64,
    pub max_abs_delta_ns: i64,
    pub stage1_frames: usize,
    pub verified_frames: usize,
}

impl FrameTimeMap {
    /// Builds an integer-nanosecond [`FrameTimeMap`] from a [`Timecodes`] table, frame count,
    /// and keyframe list (used when a provider does not expose raw nanosecond PTS directly).
    #[must_use]
    pub fn from_timecodes(tc: &Timecodes, frame_count: u32, keyframes: &[u32]) -> Self {
        let count = frame_count as usize;
        let mut pts_ns = Vec::with_capacity(count);
        for f in 0..frame_count {
            let ms = tc.frame_to_time_ms(f, TimeType::Exact);
            pts_ns.push(ms.saturating_mul(1_000_000));
        }
        let duration_ns = if frame_count == 0 {
            0
        } else {
            tc.frame_to_time_ms(frame_count, TimeType::Exact)
                .saturating_mul(1_000_000)
        };
        let kf = keyframes.iter().map(|&k| k as usize).collect();
        Self {
            pts_ns,
            keyframes: kf,
            duration_ns,
        }
    }
}

/// Classifies the difference between `stage1` (packet map) and `verified` (`BestSource` map)
/// using up to 256 evenly-spaced sampled anchors with integer median + MAD on the stack (zero
/// heap allocations).
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn classify_timeline_diff(
    stage1: &FrameTimeMap,
    verified: &FrameTimeMap,
) -> TimelineDiffReport {
    let s1_len = stage1.pts_ns.len();
    let v_len = verified.pts_ns.len();
    let min_len = s1_len.min(v_len);

    if stage1.agrees_with(verified) {
        return TimelineDiffReport {
            kind: TimelineDiffKind::ExactMatch,
            sampled_anchors: min_len.min(MAX_ANCHOR_SAMPLES),
            median_delta_ns: 0,
            mad_ns: 0,
            max_abs_delta_ns: 0,
            stage1_frames: s1_len,
            verified_frames: v_len,
        };
    }

    if min_len == 0 || (s1_len == v_len && stage1.pts_ns == verified.pts_ns) {
        return TimelineDiffReport {
            kind: TimelineDiffKind::LocalVfrDrift {
                median_ns: 0,
                mad_ns: 0,
                max_abs_delta_ns: 0,
            },
            sampled_anchors: min_len.min(MAX_ANCHOR_SAMPLES),
            median_delta_ns: 0,
            mad_ns: 0,
            max_abs_delta_ns: 0,
            stage1_frames: s1_len,
            verified_frames: v_len,
        };
    }

    let mut deltas_buf = [0i64; MAX_ANCHOR_SAMPLES];
    let (n_deltas, all_equal, max_abs_delta_ns) =
        sample_anchor_deltas(stage1, verified, min_len, &mut deltas_buf);
    if n_deltas == 0 {
        return TimelineDiffReport {
            kind: TimelineDiffKind::LocalVfrDrift {
                median_ns: 0,
                mad_ns: 0,
                max_abs_delta_ns: 0,
            },
            sampled_anchors: 0,
            median_delta_ns: 0,
            mad_ns: 0,
            max_abs_delta_ns: 0,
            stage1_frames: s1_len,
            verified_frames: v_len,
        };
    }

    let (median_delta_ns, mad_ns, p90_dev_ns) = if all_equal {
        (deltas_buf[0], 0, 0)
    } else {
        let deltas = &mut deltas_buf[..n_deltas];
        let median_delta_ns = median_i64(deltas);

        let mut abs_devs_buf = [0i64; MAX_ANCHOR_SAMPLES];
        let mut max_abs_dev = 0i64;
        for (dst, &d) in abs_devs_buf[..n_deltas].iter_mut().zip(deltas.iter()) {
            let dev = d.saturating_sub(median_delta_ns).saturating_abs();
            *dst = dev;
            if dev > max_abs_dev {
                max_abs_dev = dev;
            }
        }
        if max_abs_dev == 0 {
            (median_delta_ns, 0, 0)
        } else {
            let abs_devs = &mut abs_devs_buf[..n_deltas];
            let mad_ns = median_i64(abs_devs);
            let p90_dev_ns = if max_abs_dev <= GLOBAL_OFFSET_P90_NS {
                max_abs_dev
            } else {
                let p90_idx = (n_deltas.saturating_sub(1) * 9) / 10;
                let mid = n_deltas / 2;
                if p90_idx > mid {
                    abs_devs[mid..].select_nth_unstable(p90_idx - mid);
                }
                abs_devs[p90_idx]
            };
            (median_delta_ns, mad_ns, p90_dev_ns)
        }
    };

    let kind = if let Some(rff) = detect_rff_expansion(stage1, verified) {
        rff
    } else if mad_ns <= GLOBAL_OFFSET_MAD_NS
        && p90_dev_ns <= GLOBAL_OFFSET_P90_NS
        && median_delta_ns != 0
    {
        TimelineDiffKind::GlobalOffset {
            offset_ns: median_delta_ns,
            mad_ns,
        }
    } else {
        TimelineDiffKind::LocalVfrDrift {
            median_ns: median_delta_ns,
            mad_ns,
            max_abs_delta_ns,
        }
    };

    TimelineDiffReport {
        kind,
        sampled_anchors: n_deltas,
        median_delta_ns,
        mad_ns,
        max_abs_delta_ns,
        stage1_frames: s1_len,
        verified_frames: v_len,
    }
}

#[inline]
const fn ns_to_rounded_ms(ns: i64) -> i64 {
    if ns >= 0 {
        ns.saturating_add(500_000) / 1_000_000
    } else {
        ns.saturating_sub(500_000) / 1_000_000
    }
}

/// Finds the nearest valid (`!= i64::MIN`) indices `(best_le, best_gt)` bracketing `target_ns` in
/// a non-decreasing PTS timeline that may contain interspersed `i64::MIN` (`NOPTS`) entries.
#[must_use]
fn find_nearest_valid_pts_bracket(pts: &[i64], target_ns: i64) -> (Option<usize>, Option<usize>) {
    let mut lo = 0usize;
    let mut hi = pts.len();
    let mut best_le: Option<usize> = None;
    let mut best_gt: Option<usize> = None;

    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if pts[mid] != i64::MIN {
            if pts[mid] <= target_ns {
                best_le = Some(mid);
                lo = mid + 1;
            } else {
                best_gt = Some(mid);
                hi = mid;
            }
            continue;
        }
        // Probe left inside `[lo..mid]` for the nearest valid PTS.
        let mut l = mid;
        while l > lo && pts[l] == i64::MIN {
            l -= 1;
        }
        if pts[l] != i64::MIN {
            if pts[l] <= target_ns {
                best_le = Some(l);
                lo = mid + 1;
            } else {
                best_gt = Some(l);
                hi = l;
            }
            continue;
        }
        // Entire `[lo..=mid]` was `i64::MIN`; scan right inside `mid + 1..hi`.
        let mut r = mid + 1;
        while r < hi && pts[r] == i64::MIN {
            r += 1;
        }
        if r >= hi {
            break;
        }
        if pts[r] <= target_ns {
            best_le = Some(r);
            lo = r + 1;
        } else {
            best_gt = Some(r);
            break;
        }
    }

    (best_le, best_gt)
}

/// Maps a playhead position to the verified timeline by presentation timestamp (`pts_ns`),
/// rather than blindly keeping the stale Stage-1 frame number.
#[must_use]
pub fn remap_playhead_by_pts(
    current_pts_ns: i64,
    verified: &FrameTimeMap,
    verified_tc: &Timecodes,
) -> u32 {
    if verified.pts_ns.is_empty() {
        return 0;
    }
    let last = verified.pts_ns.len() - 1;
    let (best_le, best_gt) = find_nearest_valid_pts_bracket(&verified.pts_ns, current_pts_ns);
    let idx = match (best_le, best_gt) {
        (Some(le), Some(gt)) => {
            if current_pts_ns.saturating_sub(verified.pts_ns[le])
                <= verified.pts_ns[gt].saturating_sub(current_pts_ns)
            {
                le
            } else {
                gt
            }
        }
        (Some(le), None) => {
            if le < last && current_pts_ns > verified.pts_ns[le] {
                let ms = ns_to_rounded_ms(current_pts_ns);
                let fallback = verified_tc.time_ms_to_frame(ms, TimeType::Exact) as usize;
                fallback.clamp(le, last)
            } else {
                le
            }
        }
        (None, Some(gt)) => {
            if gt > 0 && current_pts_ns < verified.pts_ns[gt] {
                let ms = ns_to_rounded_ms(current_pts_ns);
                let fallback = verified_tc.time_ms_to_frame(ms, TimeType::Exact) as usize;
                fallback.min(gt)
            } else {
                gt
            }
        }
        (None, None) => {
            let ms = ns_to_rounded_ms(current_pts_ns);
            let fallback = verified_tc.time_ms_to_frame(ms, TimeType::Exact) as usize;
            fallback.min(last)
        }
    };
    u32::try_from(idx).unwrap_or(u32::MAX)
}

fn sample_anchor_deltas(
    stage1: &FrameTimeMap,
    verified: &FrameTimeMap,
    min_len: usize,
    out: &mut [i64; MAX_ANCHOR_SAMPLES],
) -> (usize, bool, i64) {
    let s1 = &stage1.pts_ns[..min_len];
    let s2 = &verified.pts_ns[..min_len];
    let mut written = 0usize;
    let mut all_equal = true;
    let mut first_delta = 0i64;
    let mut max_abs = 0i64;

    if min_len >= MAX_ANCHOR_SAMPLES {
        let last = min_len - 1;
        for s in 0..MAX_ANCHOR_SAMPLES {
            // Compile-time constant divisor (255) compiles to multiply-shift instead of `div`.
            let idx = (s * last) / (MAX_ANCHOR_SAMPLES - 1);
            let p1 = s1[idx];
            let p2 = s2[idx];
            if p1 != i64::MIN && p2 != i64::MIN {
                let d = p2.saturating_sub(p1);
                if written == 0 {
                    first_delta = d;
                } else if d != first_delta {
                    all_equal = false;
                }
                let ad = d.saturating_abs();
                if ad > max_abs {
                    max_abs = ad;
                }
                out[written] = d;
                written += 1;
            }
        }
    } else {
        for idx in 0..min_len {
            let p1 = s1[idx];
            let p2 = s2[idx];
            if p1 != i64::MIN && p2 != i64::MIN {
                let d = p2.saturating_sub(p1);
                if written == 0 {
                    first_delta = d;
                } else if d != first_delta {
                    all_equal = false;
                }
                let ad = d.saturating_abs();
                if ad > max_abs {
                    max_abs = ad;
                }
                out[written] = d;
                written += 1;
            }
        }
    }
    (written, all_equal, max_abs)
}

fn detect_rff_expansion(
    stage1: &FrameTimeMap,
    verified: &FrameTimeMap,
) -> Option<TimelineDiffKind> {
    let s1_len = stage1.pts_ns.len();
    let v_len = verified.pts_ns.len();
    if v_len <= s1_len {
        return None;
    }
    let extra = v_len - s1_len;
    let meets_ratio = extra >= 2
        && extra.saturating_mul(RFF_MIN_EXPANSION_DEN)
            >= s1_len.saturating_mul(RFF_MIN_EXPANSION_NUM);
    if !meets_ratio || !durations_comparable(stage1, verified) {
        return None;
    }
    let ratio_milli = u32::try_from(
        (v_len as u128)
            .saturating_mul(1_000)
            .checked_div(s1_len as u128)
            .unwrap_or(1_000),
    )
    .unwrap_or(u32::MAX);
    Some(TimelineDiffKind::RffExpansion {
        ratio_milli,
        extra_frames: extra,
    })
}

fn durations_comparable(stage1: &FrameTimeMap, verified: &FrameTimeMap) -> bool {
    let span1 = map_span_ns(stage1);
    let span2 = map_span_ns(verified);
    if span1 <= 0 || span2 <= 0 {
        return true;
    }
    let diff = span1.saturating_sub(span2).saturating_abs();
    let tol = (span1 / 20).max(250_000_000);
    diff <= tol
}

fn map_span_ns(map: &FrameTimeMap) -> i64 {
    if map.duration_ns > 0 {
        return map.duration_ns;
    }
    match (map.pts_ns.first(), map.pts_ns.last()) {
        (Some(&first), Some(&last)) if first != i64::MIN && last != i64::MIN => {
            last.saturating_sub(first)
        }
        _ => 0,
    }
}

fn median_i64(values: &mut [i64]) -> i64 {
    let len = values.len();
    let mid = len / 2;
    let (lower, &mut hi, _) = values.select_nth_unstable(mid);
    if len % 2 == 1 {
        hi
    } else {
        let lo = lower.iter().copied().max().unwrap_or(hi);
        i64::midpoint(lo, hi)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME_23976_NS: i64 = 41_708_333;
    const FRAME_2997_NS: i64 = 33_366_667;

    fn make_cfr_map(
        frames: usize,
        step_ns: i64,
        start_ns: i64,
        key_interval: usize,
    ) -> FrameTimeMap {
        let pts_ns: Vec<i64> = (0..frames)
            .map(|i| start_ns + i64::try_from(i).expect("i") * step_ns)
            .collect();
        let keyframes: Vec<usize> = (0..frames).step_by(key_interval.max(1)).collect();
        let duration_ns = i64::try_from(frames).expect("frames") * step_ns;
        FrameTimeMap {
            pts_ns,
            keyframes,
            duration_ns,
        }
    }

    #[test]
    fn classifies_exact_match() {
        let s1 = make_cfr_map(1_000, FRAME_23976_NS, 0, 24);
        let s2 = s1.clone();
        let rep = classify_timeline_diff(&s1, &s2);
        assert_eq!(rep.kind, TimelineDiffKind::ExactMatch);
        assert_eq!(rep.median_delta_ns, 0);
        assert_eq!(rep.mad_ns, 0);
    }

    #[test]
    fn classifies_keyframe_or_duration_diff_as_non_exact() {
        let s1 = make_cfr_map(100, FRAME_23976_NS, 0, 24);
        let mut s2_kf = s1.clone();
        s2_kf.keyframes.push(13);
        s2_kf.keyframes.sort_unstable();
        let rep_kf = classify_timeline_diff(&s1, &s2_kf);
        assert!(matches!(
            rep_kf.kind,
            TimelineDiffKind::LocalVfrDrift { .. }
        ));

        let mut s2_dur = s1.clone();
        s2_dur.duration_ns += 50_000_000;
        let rep_dur = classify_timeline_diff(&s1, &s2_dur);
        assert!(matches!(
            rep_dur.kind,
            TimelineDiffKind::LocalVfrDrift { .. }
        ));
    }

    #[test]
    fn classifies_global_offset_edit_list_or_open_gop() {
        let s1 = make_cfr_map(1_000, FRAME_23976_NS, 0, 24);
        let mut s2 = make_cfr_map(1_000, FRAME_23976_NS, 83_416_666, 24);
        for (i, p) in s2.pts_ns.iter_mut().enumerate() {
            if i % 7 == 0 {
                *p += 500_000;
            }
        }
        let rep = classify_timeline_diff(&s1, &s2);
        assert!(matches!(
            rep.kind,
            TimelineDiffKind::GlobalOffset { offset_ns, mad_ns }
                if (offset_ns - 83_416_666).abs() <= 1_000_000 && mad_ns <= 1_000_000
        ));
    }

    #[test]
    fn classifies_p90_outlier_drift_as_local_vfr_drift() {
        // 80% of frames shifted by uniform +50 ms (MAD == 0), but last 20% shifted by +70 ms
        // (p90 deviation = 20 ms > 5 ms ceiling) -> must be LocalVfrDrift, not GlobalOffset.
        let s1 = make_cfr_map(256, FRAME_23976_NS, 0, 24);
        let mut s2 = make_cfr_map(256, FRAME_23976_NS, 50_000_000, 24);
        for p in s2.pts_ns.iter_mut().skip(205) {
            *p += 20_000_000;
        }
        let rep = classify_timeline_diff(&s1, &s2);
        assert!(
            matches!(rep.kind, TimelineDiffKind::LocalVfrDrift { .. }),
            "expected LocalVfrDrift, got {:?}",
            rep.kind
        );
    }

    #[test]
    fn classifies_local_vfr_drift() {
        let s1 = make_cfr_map(1_000, FRAME_23976_NS, 0, 24);
        let mut s2 = s1.clone();
        for (i, p) in s2.pts_ns.iter_mut().enumerate().skip(500) {
            *p += i64::try_from(i - 500).expect("delta") * 2_000_000;
        }
        let rep = classify_timeline_diff(&s1, &s2);
        assert!(matches!(rep.kind, TimelineDiffKind::LocalVfrDrift { .. }));
        assert!(rep.max_abs_delta_ns > 500_000_000);
    }

    #[test]
    fn classifies_rff_expansion() {
        let s1 = make_cfr_map(1_000, FRAME_23976_NS, 0, 24);
        let s2 = make_cfr_map(1_250, FRAME_2997_NS, 0, 30);
        let rep = classify_timeline_diff(&s1, &s2);
        assert_eq!(
            rep.kind,
            TimelineDiffKind::RffExpansion {
                ratio_milli: 1_250,
                extra_frames: 250,
            }
        );
    }

    #[test]
    fn remaps_playhead_by_pts_not_frame_number() {
        let s2 = make_cfr_map(1_250, FRAME_2997_NS, 0, 30);
        let tc = Timecodes::from_cfr(30_000, 1_001).expect("cfr");
        let frame = remap_playhead_by_pts(1_001_000_000, &s2, &tc);
        assert_eq!(frame, 30);
    }

    fn median_i64_sort_reference(values: &mut [i64]) -> i64 {
        values.sort_unstable();
        let mid = values.len() / 2;
        if values.len() % 2 == 1 {
            values[mid]
        } else {
            i64::midpoint(values[mid - 1], values[mid])
        }
    }

    #[test]
    fn median_i64_matches_sort_reference_across_sizes_edges_and_permutations() {
        let edge_cases: &[&[i64]] = &[
            &[0],
            &[i64::MIN],
            &[i64::MAX],
            &[i64::MIN, i64::MAX],
            &[i64::MAX, i64::MIN],
            &[i64::MIN, i64::MIN],
            &[i64::MAX, i64::MAX],
            &[-1, 0],
            &[1, -2],
            &[5, 5, 5, 5],
            &[10, -10, 10, -10, 0],
        ];
        for &case in edge_cases {
            let mut a = case.to_vec();
            let mut b = case.to_vec();
            assert_eq!(median_i64(&mut a), median_i64_sort_reference(&mut b));
        }

        // Deterministic splitmix64 property sweep over lengths 1..=64 (odd + even, duplicates + wide range).
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut next_i64 = || -> i64 {
            state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            (z ^ (z >> 31)).cast_signed()
        };
        for len in 1..=64usize {
            for trial in 0..16usize {
                let mut a: Vec<i64> = (0..len)
                    .map(|_| {
                        if trial % 4 == 0 {
                            next_i64() % 7
                        } else {
                            next_i64()
                        }
                    })
                    .collect();
                let mut b = a.clone();
                assert_eq!(median_i64(&mut a), median_i64_sort_reference(&mut b));
            }
        }
    }

    #[test]
    fn remap_playhead_by_pts_handles_interspersed_nopts_entries() {
        let tc = Timecodes::from_cfr(24, 1).expect("cfr");
        let vfr = FrameTimeMap {
            pts_ns: vec![
                100_000_000,
                200_000_000,
                i64::MIN,
                300_000_000,
                i64::MIN,
                400_000_000,
            ],
            keyframes: vec![0],
            duration_ns: 500_000_000,
        };
        // Previously `partition_point` checked `pts_ns[3]` / `pts_ns[2] == i64::MIN <= 150ms` and jumped right!
        assert_eq!(remap_playhead_by_pts(150_000_000, &vfr, &tc), 0);
        assert_eq!(remap_playhead_by_pts(160_000_000, &vfr, &tc), 1);
        assert_eq!(remap_playhead_by_pts(290_000_000, &vfr, &tc), 3);
        assert_eq!(remap_playhead_by_pts(380_000_000, &vfr, &tc), 5);
    }

    #[test]
    fn remap_playhead_by_pts_handles_multi_leading_and_trailing_nopts() {
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let leading = FrameTimeMap {
            pts_ns: vec![i64::MIN, i64::MIN, 83_416_666],
            keyframes: vec![0],
            duration_ns: 125_125_000,
        };
        assert_eq!(remap_playhead_by_pts(0, &leading, &tc), 0);
        assert_eq!(remap_playhead_by_pts(41_708_333, &leading, &tc), 1);
        assert_eq!(remap_playhead_by_pts(83_416_666, &leading, &tc), 2);

        let trailing = FrameTimeMap {
            pts_ns: vec![0, 41_708_333, i64::MIN],
            keyframes: vec![0],
            duration_ns: 125_125_000,
        };
        assert_eq!(remap_playhead_by_pts(41_708_333, &trailing, &tc), 1);
        assert_eq!(remap_playhead_by_pts(83_416_666, &trailing, &tc), 2);
    }
}
