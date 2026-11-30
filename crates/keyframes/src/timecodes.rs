//! mkvmerge timecodes v1/v2 reader/writer and CFR/VFR frame↔time conversion matching
//! Aegisub 3.5.1's `libaegisub/vfr.cpp` rounding and Start/End midpoint semantics.

use crate::KeyframeError;
use std::fmt::Write as _;

/// Safety upper bound on dense v1 timecode expansion (~115 hours at 24 fps).
const MAX_V1_FRAMES: usize = 10_000_000;

/// Safe finite range for v2 millisecond timestamps before rounding to `i64`.
const MAX_V2_MS: f64 = 4_503_599_627_370_496.0; // 2^52

/// Number of coarse L1-resident buckets for VFR binary search acceleration.
const VFR_BUCKETS: usize = 2048;

/// Minimum VFR frame count before building the coarse bucket table.
const VFR_BUCKET_THRESHOLD: usize = 64;

#[doc(hidden)]
#[derive(Debug, Clone)]
pub struct VfrBuckets {
    offsets: Box<[u32]>,
    inv_span: f64,
}

/// Standard NTSC rational framerates recognized for snapping.
const NTSC_RATES: [(u64, u64); 4] = [
    (24_000, 1_001),
    (30_000, 1_001),
    (60_000, 1_001),
    (120_000, 1_001),
];

/// Frame↔time boundary semantics matching Aegisub's `agi::vfr::Time`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeType {
    /// Exact presentation timestamp of frame `n`.
    Exact,
    /// Subtitle Start boundary: midpoint between frame `n - 1` and frame `n` (`0` for frame `0`),
    /// ensuring centisecond rounding displays on frame `n` and not `n - 1`.
    Start,
    /// Subtitle End boundary (inclusive of frame `n`): midpoint between frame `n` and frame `n + 1`.
    End,
}

/// Precomputed 64-bit `mulhi + shr` unsigned divisor (`((n as u128 * mul as u128) >> 64) as u64 >> post_shift`).
/// Exact for all `n <= 2^63` and `d >= 2`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FastDiv {
    mul: u64,
    post_shift: u32,
}

impl FastDiv {
    #[inline]
    const fn new(d: u64) -> Option<Self> {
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
            let m = (1u128 << shift).div_ceil(d as u128);
            #[allow(clippy::cast_possible_truncation)]
            Some(Self {
                mul: m as u64,
                post_shift: k - 1,
            })
        }
    }

    #[inline]
    #[allow(clippy::cast_possible_truncation)]
    const fn div(self, n: u64) -> u64 {
        let hi = ((n as u128 * self.mul as u128) >> 64) as u64;
        hi >> self.post_shift
    }
}

/// Precomputed fast-path CFR reciprocal-multiply state (avoids 64-bit hardware `div` in hot loops).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[doc(hidden)]
pub struct CfrFast {
    num: u64,
    den_1000: u64,
    half_num: u64,
    num_div: Option<FastDiv>,
    den1000_div: FastDiv,
}

impl CfrFast {
    const MAX_NUM: u64 = 10_000_000;
    const MAX_DEN: u64 = 1_000_000;
    const MAX_FRAME: u64 = 10_000_000;
    const MAX_MS: u64 = 10_000_000_000;

    #[inline]
    const fn try_new(num: u64, den: u64) -> Option<Self> {
        if num == 0 || den == 0 || num > Self::MAX_NUM || den > Self::MAX_DEN {
            return None;
        }
        let den_1000 = den * 1_000;
        let Some(den1000_div) = FastDiv::new(den_1000) else {
            return None;
        };
        let num_div = FastDiv::new(num);
        Some(Self {
            num,
            den_1000,
            half_num: num / 2,
            num_div,
            den1000_div,
        })
    }

    #[inline]
    const fn exact_ms(self, frame: u64) -> i64 {
        let numerator = frame * self.den_1000 + self.half_num;
        match self.num_div {
            Some(d) => d.div(numerator).cast_signed(),
            None => numerator.cast_signed(),
        }
    }

    #[inline]
    fn time_ms_to_frame(self, ms: u64, kind: TimeType) -> u32 {
        let q = match kind {
            TimeType::Exact => {
                let expr = (ms + 1) * self.num - 1 - self.half_num;
                self.den1000_div.div(expr)
            }
            TimeType::Start => {
                if ms == 0 {
                    return 0;
                }
                let expr = ms * self.num - self.half_num + self.den_1000 - 1;
                self.den1000_div.div(expr)
            }
            TimeType::End => {
                if ms == 0 {
                    return 0;
                }
                let expr = ms * self.num - 1 - self.half_num;
                self.den1000_div.div(expr)
            }
        };
        u32::try_from(q).unwrap_or(u32::MAX)
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    #[must_use]
    pub fn snap_start_cs(self, time_cs: u32) -> u32 {
        let millis = u64::from(time_cs) * 10;
        if millis == 0 {
            return 0;
        }
        let frame = self
            .den1000_div
            .div(millis * self.num - self.half_num + self.den_1000 - 1);
        if frame == 0 {
            return 0;
        }
        let prev_num = (frame - 1) * self.den_1000 + self.half_num;
        let cur_num = prev_num + self.den_1000;
        let (prev, cur) = match self.num_div {
            Some(d) => (d.div(prev_num), d.div(cur_num)),
            None => (prev_num, cur_num),
        };
        let ms = u64::midpoint(prev, cur);
        u32::try_from((ms + 5) / 10).unwrap_or(u32::MAX)
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    #[must_use]
    pub fn snap_end_cs(self, time_cs: u32) -> u32 {
        let millis = u64::from(time_cs) * 10;
        let frame = if millis == 0 {
            0
        } else {
            self.den1000_div.div(millis * self.num - 1 - self.half_num)
        };
        let cur_num = frame * self.den_1000 + self.half_num;
        let next_num = cur_num + self.den_1000;
        let (cur, next) = match self.num_div {
            Some(d) => (d.div(cur_num), d.div(next_num)),
            None => (cur_num, next_num),
        };
        let ms = u64::midpoint(cur, next);
        u32::try_from((ms + 5) / 10).unwrap_or(u32::MAX)
    }
}

/// Constant- or variable-framerate timecode table.
#[derive(Debug, Clone)]
pub enum Timecodes {
    /// Constant framerate (`num / den`, e.g. `24000 / 1001`).
    Cfr {
        num: u64,
        den: u64,
        #[doc(hidden)]
        fast: Option<CfrFast>,
    },
    /// Variable framerate: monotonically non-decreasing frame start timestamps in milliseconds,
    /// plus a fallback CFR (`default_num / default_den`) beyond the last listed frame.
    Vfr {
        timestamps_ms: Vec<i64>,
        default_num: u64,
        default_den: u64,
        #[doc(hidden)]
        buckets: Option<VfrBuckets>,
    },
}

impl PartialEq for Timecodes {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Cfr {
                    num: n1, den: d1, ..
                },
                Self::Cfr {
                    num: n2, den: d2, ..
                },
            ) => n1 == n2 && d1 == d2,
            (
                Self::Vfr {
                    timestamps_ms: t1,
                    default_num: n1,
                    default_den: d1,
                    ..
                },
                Self::Vfr {
                    timestamps_ms: t2,
                    default_num: n2,
                    default_den: d2,
                    ..
                },
            ) => t1 == t2 && n1 == n2 && d1 == d2,
            _ => false,
        }
    }
}

impl Eq for Timecodes {}

impl Timecodes {
    /// Creates a CFR timecode table (`num / den`, e.g. `24000, 1001`).
    ///
    /// # Errors
    /// Returns [`KeyframeError`] if `num` or `den` is zero.
    pub fn from_cfr(num: u64, den: u64) -> Result<Self, KeyframeError> {
        if num == 0 || den == 0 {
            return Err(KeyframeError::InvalidFramerate(num, den));
        }
        Ok(Self::Cfr {
            num,
            den,
            fast: CfrFast::try_new(num, den),
        })
    }

    /// Creates a VFR timecode table from sorted frame timestamps in milliseconds.
    ///
    /// # Errors
    /// Returns [`KeyframeError`] if `timestamps_ms` is empty, not monotonically non-decreasing,
    /// or its timestamp span overflows `i64`.
    pub fn from_vfr_ms(timestamps_ms: Vec<i64>) -> Result<Self, KeyframeError> {
        validate_vfr_timestamps(&timestamps_ms)?;
        // Aegisub 3.5.1 (libaegisub/vfr.cpp): frames past the last listed timestamp are
        // extrapolated with the average frame duration of the listed frames, i.e.
        // fps = (n - 1) * 1000 / (last - first). Fall back to 24000/1001 when that is undefined
        // (a single frame, or all timestamps equal).
        let n = timestamps_ms.len();
        let span = timestamps_ms[n - 1]
            .checked_sub(timestamps_ms[0])
            .ok_or_else(|| {
                KeyframeError::InvalidTimecodes("VFR timecode span overflows i64".to_owned())
            })?;
        let (default_num, default_den) = match (u64::try_from(n - 1), u64::try_from(span)) {
            (Ok(intervals), Ok(span)) if intervals > 0 && span > 0 => {
                if let Some(num) = intervals.checked_mul(1_000) {
                    (num, span)
                } else {
                    (24_000, 1_001)
                }
            }
            _ => (24_000, 1_001),
        };
        let buckets = build_vfr_buckets(&timestamps_ms);
        Ok(Self::Vfr {
            timestamps_ms,
            default_num,
            default_den,
            buckets,
        })
    }

    fn from_vfr_with_default(
        timestamps_ms: Vec<i64>,
        default_num: u64,
        default_den: u64,
    ) -> Result<Self, KeyframeError> {
        if default_num == 0 || default_den == 0 {
            return Err(KeyframeError::InvalidFramerate(default_num, default_den));
        }
        validate_vfr_timestamps(&timestamps_ms)?;
        let buckets = build_vfr_buckets(&timestamps_ms);
        Ok(Self::Vfr {
            timestamps_ms,
            default_num,
            default_den,
            buckets,
        })
    }

    /// Converts 0-based `frame` to milliseconds using Aegisub's `Exact`, `Start`, or `End` semantics.
    #[inline]
    #[must_use]
    pub fn frame_to_time_ms(&self, frame: u32, kind: TimeType) -> i64 {
        match kind {
            TimeType::Exact => self.exact_ms_u64(u64::from(frame)),
            TimeType::Start => {
                if frame == 0 {
                    0
                } else {
                    let prev = self.exact_ms_u64(u64::from(frame - 1));
                    let cur = self.exact_ms_u64(u64::from(frame));
                    i64::midpoint(prev, cur)
                }
            }
            TimeType::End => {
                let cur = self.exact_ms_u64(u64::from(frame));
                let next = self.exact_ms_u64(u64::from(frame) + 1);
                i64::midpoint(cur, next)
            }
        }
    }

    /// Converts 0-based `frame` to ASS centiseconds (rounded half-up from ms, matching Aegisub).
    #[inline]
    #[must_use]
    pub fn frame_to_time_cs(&self, frame: u32, kind: TimeType) -> u32 {
        let ms = self.frame_to_time_ms(frame, kind).max(0);
        let cs = ms.saturating_add(5) / 10;
        u32::try_from(cs).unwrap_or(u32::MAX)
    }

    /// Converts a timestamp in milliseconds to a 0-based frame index using Aegisub's semantics:
    /// - `Exact`: frame displayed at `time_ms` (largest `f` with `exact_ms(f) <= time_ms`).
    /// - `Start`: first frame at or after `time_ms` (smallest `f` with `exact_ms(f) >= time_ms`).
    /// - `End`: last frame strictly before `time_ms` (matching Aegisub's exclusive-end subtitle model).
    #[inline]
    #[must_use]
    pub fn time_ms_to_frame(&self, time_ms: i64, kind: TimeType) -> u32 {
        match self {
            Self::Cfr { num, den, fast } => {
                cfr_time_ms_to_frame(time_ms.max(0), *num, *den, *fast, kind)
            }
            Self::Vfr {
                timestamps_ms,
                default_num,
                default_den,
                buckets,
            } => vfr_time_ms_to_frame(
                time_ms,
                timestamps_ms,
                *default_num,
                *default_den,
                buckets.as_ref(),
                kind,
            ),
        }
    }

    /// Converts ASS centiseconds (`cs * 10` ms) to a 0-based frame index.
    #[inline]
    #[must_use]
    pub fn time_cs_to_frame(&self, time_cs: u32, kind: TimeType) -> u32 {
        self.time_ms_to_frame(i64::from(time_cs) * 10, kind)
    }

    /// Snaps a subtitle start timestamp directly in ASS centiseconds using `TimeType::Start`.
    #[inline(always)]
    #[allow(clippy::inline_always)]
    #[must_use]
    pub fn snap_start_cs(&self, time_cs: u32) -> u32 {
        if let Self::Cfr { fast: Some(fc), .. } = *self
            && time_cs <= 100_000_000
        {
            return fc.snap_start_cs(time_cs);
        }
        let f = self.time_cs_to_frame(time_cs, TimeType::Start);
        self.frame_to_time_cs(f, TimeType::Start)
    }

    /// Snaps a subtitle end timestamp directly in ASS centiseconds using `TimeType::End`.
    #[inline(always)]
    #[allow(clippy::inline_always)]
    #[must_use]
    pub fn snap_end_cs(&self, time_cs: u32) -> u32 {
        if let Self::Cfr { fast: Some(fc), .. } = *self
            && time_cs <= 100_000_000
        {
            return fc.snap_end_cs(time_cs);
        }
        let f = self.time_cs_to_frame(time_cs, TimeType::End);
        self.frame_to_time_cs(f, TimeType::End)
    }

    /// Returns the fast CFR helper when available (for hoisting out of hot loops).
    #[doc(hidden)]
    #[inline(always)]
    #[allow(clippy::inline_always)]
    #[must_use]
    pub const fn fast_cfr(&self) -> Option<CfrFast> {
        match *self {
            Self::Cfr { fast, .. } => fast,
            Self::Vfr { .. } => None,
        }
    }

    /// Serializes as mkvmerge timecode v2 (`# timecode format v2`, one ms value per frame).
    #[must_use]
    pub fn write_v2(&self, frame_count: usize) -> String {
        let count = match self {
            Self::Cfr { .. } => frame_count,
            Self::Vfr { timestamps_ms, .. } => {
                if frame_count == 0 {
                    timestamps_ms.len()
                } else {
                    frame_count
                }
            }
        };
        let mut out = String::with_capacity(24 + count * 12);
        out.push_str("# timecode format v2\n");
        match self {
            Self::Cfr { num, den, .. } => {
                for i in 0..count {
                    let f = u64::try_from(i).unwrap_or(u64::MAX);
                    let total_ns = u128::from(f)
                        .saturating_mul(u128::from(*den))
                        .saturating_mul(1_000_000_000)
                        .saturating_add(u128::from(*num) / 2)
                        / u128::from(*num);
                    let whole_ms = total_ns / 1_000_000;
                    let frac_ns = total_ns % 1_000_000;
                    let _ = writeln!(out, "{whole_ms}.{frac_ns:06}");
                }
            }
            Self::Vfr {
                timestamps_ms,
                default_num,
                default_den,
                ..
            } => {
                let last_idx = timestamps_ms.len() - 1;
                let base_ms = timestamps_ms[last_idx];
                for i in 0..count {
                    if let Some(&t) = timestamps_ms.get(i) {
                        let _ = writeln!(out, "{t}.000000");
                    } else {
                        let extra = u64::try_from(i - last_idx).unwrap_or(u64::MAX);
                        let extra_ns = u128::from(extra)
                            .saturating_mul(u128::from(*default_den))
                            .saturating_mul(1_000_000_000)
                            .saturating_add(u128::from(*default_num) / 2)
                            / u128::from(*default_num);
                        let whole_ms = i128::from(base_ms).saturating_add(
                            i128::try_from(extra_ns / 1_000_000).unwrap_or(i128::MAX),
                        );
                        let frac_ns = extra_ns % 1_000_000;
                        let _ = writeln!(out, "{whole_ms}.{frac_ns:06}");
                    }
                }
            }
        }
        out
    }

    /// Serializes as mkvmerge timecode v1 (`# timecode format v1` with `Assume <fps>`).
    #[must_use]
    pub fn write_v1(&self) -> String {
        let mut out = String::from("# timecode format v1\n");
        match self {
            Self::Cfr { num, den, .. } => {
                let fps = snap_ntsc_fps((*num as f64) / (*den as f64));
                let _ = writeln!(out, "Assume {fps:.6}");
            }
            Self::Vfr {
                timestamps_ms,
                default_num,
                default_den,
                ..
            } => {
                let default_fps = snap_ntsc_fps((*default_num as f64) / (*default_den as f64));
                let _ = writeln!(out, "Assume {default_fps:.6}");
                if timestamps_ms.len() >= 2 {
                    let last_interval_frame = timestamps_ms.len() - 2;
                    let mut range_start = 0usize;
                    let mut prev_dur = timestamps_ms[1].saturating_sub(timestamps_ms[0]).max(1);
                    for i in 1..=last_interval_frame {
                        let dur = timestamps_ms[i + 1].saturating_sub(timestamps_ms[i]).max(1);
                        let span_so_far = timestamps_ms[i]
                            .saturating_sub(timestamps_ms[range_start])
                            .max(1);
                        let count_so_far = (i - range_start) as f64;
                        let avg_drift = ((dur as f64) * count_so_far - (span_so_far as f64)).abs()
                            > 1.5 * count_so_far;
                        if dur.abs_diff(prev_dur) > 1 || avg_drift {
                            let end = i - 1;
                            let span = timestamps_ms[end + 1]
                                .saturating_sub(timestamps_ms[range_start])
                                .max(1);
                            let count = (end - range_start + 1) as f64;
                            let fps = snap_ntsc_fps(count * 1000.0 / (span as f64));
                            let _ = writeln!(out, "{range_start},{end},{fps:.6}");
                            range_start = i;
                            prev_dur = dur;
                        }
                    }
                    let span = timestamps_ms[last_interval_frame + 1]
                        .saturating_sub(timestamps_ms[range_start])
                        .max(1);
                    let count = (last_interval_frame - range_start + 1) as f64;
                    let fps = snap_ntsc_fps(count * 1000.0 / (span as f64));
                    let _ = writeln!(out, "{range_start},{last_interval_frame},{fps:.6}");
                }
            }
        }
        out
    }

    #[inline]
    fn exact_ms_u64(&self, frame: u64) -> i64 {
        match self {
            Self::Cfr { num, den, fast } => cfr_frame_to_ms_u64(frame, *num, *den, *fast),
            Self::Vfr {
                timestamps_ms,
                default_num,
                default_den,
                ..
            } => {
                if let Ok(idx) = usize::try_from(frame)
                    && let Some(&t) = timestamps_ms.get(idx)
                {
                    t
                } else {
                    let last_idx = timestamps_ms.len() - 1;
                    let base_ms = timestamps_ms[last_idx];
                    let extra_frames = frame.saturating_sub(last_idx as u64);
                    base_ms.saturating_add(cfr_frame_to_ms_u64(
                        extra_frames,
                        *default_num,
                        *default_den,
                        None,
                    ))
                }
            }
        }
    }
}

fn validate_vfr_timestamps(timestamps_ms: &[i64]) -> Result<(), KeyframeError> {
    if timestamps_ms.is_empty() {
        return Err(KeyframeError::InvalidTimecodes(
            "VFR timecode table cannot be empty".to_owned(),
        ));
    }
    if !timestamps_ms.windows(2).all(|w| w[0] <= w[1]) {
        return Err(KeyframeError::InvalidTimecodes(
            "VFR timecodes must be monotonically non-decreasing".to_owned(),
        ));
    }
    let _ = timestamps_ms[timestamps_ms.len() - 1]
        .checked_sub(timestamps_ms[0])
        .ok_or_else(|| {
            KeyframeError::InvalidTimecodes("VFR timecode span overflows i64".to_owned())
        })?;
    Ok(())
}

fn build_vfr_buckets(timestamps_ms: &[i64]) -> Option<VfrBuckets> {
    let n = timestamps_ms.len();
    if n <= VFR_BUCKET_THRESHOLD {
        return None;
    }
    let t_min = timestamps_ms[0];
    let t_max = timestamps_ms[n - 1];
    let span = i128::from(t_max) - i128::from(t_min);
    if span <= 0 {
        return None;
    }
    let mut offsets = Vec::with_capacity(VFR_BUCKETS + 1);
    for b in 0..VFR_BUCKETS {
        let target =
            i64::try_from(i128::from(t_min) + (span * (b as i128)) / (VFR_BUCKETS as i128))
                .unwrap_or(t_max);
        let idx = timestamps_ms.partition_point(|&t| t < target);
        offsets.push(u32::try_from(idx).unwrap_or(u32::MAX));
    }
    offsets.push(u32::try_from(n).unwrap_or(u32::MAX));
    #[allow(clippy::cast_precision_loss)]
    let inv_span = (VFR_BUCKETS as f64) / (span as f64);
    Some(VfrBuckets {
        offsets: offsets.into_boxed_slice(),
        inv_span,
    })
}

/// Parses an mkvmerge timecode v1 or v2 file (auto-detected from header).
///
/// # Errors
/// Returns [`KeyframeError`] if the timecodes file header or entries are malformed.
pub fn parse_timecodes(input: &str) -> Result<Timecodes, KeyframeError> {
    let body = input.strip_prefix('\u{FEFF}').unwrap_or(input);
    let mut lines = body.lines().map(str::trim).filter(|l| !l.is_empty());
    let header = lines
        .next()
        .ok_or_else(|| KeyframeError::InvalidTimecodes("empty timecode file".to_owned()))?;
    let lower = header.to_ascii_lowercase();

    if lower.starts_with("# timecode format v1") || lower.starts_with("# timestamp format v1") {
        parse_v1(lines)
    } else if lower.starts_with("# timecode format v2")
        || lower.starts_with("# timestamp format v2")
    {
        parse_v2(lines)
    } else {
        Err(KeyframeError::InvalidTimecodes(format!(
            "unrecognized timecode header `{header}`"
        )))
    }
}

#[inline]
fn is_valid_fps(fps: f64) -> bool {
    fps.is_normal() && fps > 0.0 && (1_000.0 / fps).is_finite() && (fps * 1_000.0).is_finite()
}

#[allow(clippy::too_many_lines)]
fn parse_v1<'a>(lines: impl Iterator<Item = &'a str>) -> Result<Timecodes, KeyframeError> {
    let mut assume_fps: Option<f64> = None;
    let mut ranges: Vec<(usize, usize, f64)> = Vec::new();

    for line in lines {
        if line.starts_with('#') {
            continue;
        }
        if line.len() >= 6
            && line[..6].eq_ignore_ascii_case("assume")
            && (line.len() == 6 || line.as_bytes()[6].is_ascii_whitespace())
        {
            let rest = line[6..].trim();
            let fps = rest
                .parse::<f64>()
                .map_err(|_| KeyframeError::InvalidTimecodes(format!("invalid Assume `{rest}`")))?;
            if !is_valid_fps(fps) {
                return Err(KeyframeError::InvalidTimecodes(format!(
                    "invalid Assume fps `{fps}`"
                )));
            }
            assume_fps = Some(fps);
        } else {
            let mut parts = line.split(',');
            let start = parts
                .next()
                .and_then(|s| s.trim().parse::<usize>().ok())
                .ok_or_else(|| {
                    KeyframeError::InvalidTimecodes(format!("invalid v1 range `{line}`"))
                })?;
            let end = parts
                .next()
                .and_then(|s| s.trim().parse::<usize>().ok())
                .ok_or_else(|| {
                    KeyframeError::InvalidTimecodes(format!("invalid v1 range `{line}`"))
                })?;
            let fps = parts
                .next()
                .and_then(|s| s.trim().parse::<f64>().ok())
                .filter(|&f| is_valid_fps(f))
                .ok_or_else(|| {
                    KeyframeError::InvalidTimecodes(format!("invalid v1 fps in `{line}`"))
                })?;
            if end < start {
                return Err(KeyframeError::InvalidTimecodes(format!(
                    "v1 range end {end} < start {start}"
                )));
            }
            ranges.push((start, end, fps));
        }
    }

    let base_fps = assume_fps.ok_or_else(|| {
        KeyframeError::InvalidTimecodes("missing `Assume <fps>` in timecode v1".to_owned())
    })?;
    let (def_num, def_den) = fps_to_rational(base_fps);

    if ranges.is_empty() {
        return Timecodes::from_cfr(def_num, def_den);
    }

    ranges.sort_by_key(|&(s, e, _)| (s, e));
    for w in ranges.windows(2) {
        if w[1].0 <= w[0].1 {
            return Err(KeyframeError::InvalidTimecodes(format!(
                "overlapping v1 ranges ({}, {}) and ({}, {})",
                w[0].0, w[0].1, w[1].0, w[1].1
            )));
        }
    }

    let max_frame = ranges.iter().map(|&(_, e, _)| e).max().unwrap_or(0);
    if max_frame >= MAX_V1_FRAMES {
        return Err(KeyframeError::InvalidTimecodes(format!(
            "v1 range max frame {max_frame} exceeds limit {MAX_V1_FRAMES}"
        )));
    }
    let cap = max_frame
        .checked_add(2)
        .ok_or_else(|| KeyframeError::InvalidTimecodes("v1 frame count overflow".to_owned()))?;
    let mut timestamps_ms = Vec::with_capacity(cap);
    let mut cur_ms = 0.0f64;
    let mut range_idx = 0usize;

    for frame in 0..=max_frame {
        #[allow(clippy::cast_possible_truncation)]
        timestamps_ms.push(cur_ms.round() as i64);
        while range_idx < ranges.len() && ranges[range_idx].1 < frame {
            range_idx += 1;
        }
        let fps = if range_idx < ranges.len()
            && frame >= ranges[range_idx].0
            && frame <= ranges[range_idx].1
        {
            ranges[range_idx].2
        } else {
            base_fps
        };
        cur_ms += 1000.0 / fps;
    }
    #[allow(clippy::cast_possible_truncation)]
    timestamps_ms.push(cur_ms.round() as i64);

    Timecodes::from_vfr_with_default(timestamps_ms, def_num, def_den)
}

fn parse_v2<'a>(lines: impl Iterator<Item = &'a str>) -> Result<Timecodes, KeyframeError> {
    let mut timestamps_ms = Vec::new();
    for line in lines {
        if line.starts_with('#') {
            continue;
        }
        let v = line.parse::<f64>().map_err(|_| {
            KeyframeError::InvalidTimecodes(format!("invalid v2 timestamp `{line}`"))
        })?;
        if !v.is_finite() || v.abs() > MAX_V2_MS {
            return Err(KeyframeError::InvalidTimecodes(format!(
                "out-of-range v2 timestamp `{line}`"
            )));
        }
        #[allow(clippy::cast_possible_truncation)]
        timestamps_ms.push(v.round() as i64);
    }
    Timecodes::from_vfr_ms(timestamps_ms)
}

#[cold]
#[inline(never)]
fn cfr_frame_to_ms_u128(frame: u64, num: u64, den: u64) -> i64 {
    let numerator = u128::from(frame)
        .saturating_mul(u128::from(den))
        .saturating_mul(1_000)
        .saturating_add(u128::from(num) / 2);
    let ms = numerator / u128::from(num);
    i64::try_from(ms).unwrap_or(i64::MAX)
}

#[cold]
#[inline(never)]
fn cfr_time_ms_to_frame_u128(ms_u64: u64, num: u64, den: u64, kind: TimeType) -> u32 {
    let ms128 = u128::from(ms_u64);
    let num128 = u128::from(num);
    let den128 = u128::from(den) * 1_000;
    let half_num = num128 / 2;
    let frame = match kind {
        TimeType::Exact => ((ms128 + 1) * num128 - 1 - half_num) / den128,
        TimeType::Start => {
            if ms128 == 0 {
                return 0;
            }
            (ms128 * num128 - half_num).div_ceil(den128)
        }
        TimeType::End => {
            if ms128 == 0 {
                return 0;
            }
            (ms128 * num128 - 1 - half_num) / den128
        }
    };
    u32::try_from(frame).unwrap_or(u32::MAX)
}

#[inline]
fn cfr_frame_to_ms_u64(frame: u64, num: u64, den: u64, fast: Option<CfrFast>) -> i64 {
    if let Some(f) = fast
        && frame <= CfrFast::MAX_FRAME
    {
        return f.exact_ms(frame);
    }
    cfr_frame_to_ms_u128(frame, num, den)
}

#[inline]
fn cfr_time_ms_to_frame(
    time_ms: i64,
    num: u64,
    den: u64,
    fast: Option<CfrFast>,
    kind: TimeType,
) -> u32 {
    let ms_u64 = time_ms.cast_unsigned();
    if let Some(f) = fast
        && ms_u64 <= CfrFast::MAX_MS
    {
        return f.time_ms_to_frame(ms_u64, kind);
    }
    cfr_time_ms_to_frame_u128(ms_u64, num, den, kind)
}

#[inline]
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
fn vfr_time_ms_to_frame(
    time_ms: i64,
    timestamps_ms: &[i64],
    default_num: u64,
    default_den: u64,
    buckets: Option<&VfrBuckets>,
    kind: TimeType,
) -> u32 {
    let last_idx = timestamps_ms.len() - 1;
    let last_ms = timestamps_ms[last_idx];
    if time_ms > last_ms {
        let extra = cfr_time_ms_to_frame(
            time_ms.saturating_sub(last_ms),
            default_num,
            default_den,
            None,
            kind,
        );
        return u32::try_from(last_idx)
            .unwrap_or(u32::MAX)
            .saturating_add(extra);
    }

    let first_ms = timestamps_ms[0];
    if time_ms < first_ms {
        return 0;
    }

    let (lo, hi) = if let Some(b_tbl) = buckets {
        let b = (((time_ms as f64 - first_ms as f64) * b_tbl.inv_span).max(0.0) as usize)
            .min(VFR_BUCKETS - 1);
        let mut lo = b_tbl.offsets[b] as usize;
        let mut hi = (b_tbl.offsets[b + 1] as usize).min(timestamps_ms.len());
        if lo > 0 && time_ms < timestamps_ms[lo] {
            lo = 0;
        }
        if hi < timestamps_ms.len() && time_ms >= timestamps_ms[hi] {
            hi = timestamps_ms.len();
        }
        (lo, hi)
    } else {
        (0, timestamps_ms.len())
    };

    let slice = &timestamps_ms[lo..hi];
    let idx = match kind {
        TimeType::Exact => (lo + slice.partition_point(|&t| t <= time_ms)).saturating_sub(1),
        TimeType::Start => (lo + slice.partition_point(|&t| t < time_ms)).min(last_idx),
        TimeType::End => (lo + slice.partition_point(|&t| t < time_ms)).saturating_sub(1),
    };
    u32::try_from(idx).unwrap_or(u32::MAX)
}

fn snap_ntsc_fps(fps: f64) -> f64 {
    for (num, den) in NTSC_RATES {
        let target = (num as f64) / (den as f64);
        if (fps - target).abs() < 0.002 {
            return target;
        }
    }
    fps
}

fn fps_to_rational(fps: f64) -> (u64, u64) {
    for (num, den) in NTSC_RATES {
        let target = (num as f64) / (den as f64);
        if (fps - target).abs() < 0.002 {
            return (num, den);
        }
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let scaled = (fps * 1_000.0).round().max(1.0) as u64;
    (scaled, 1_000)
}
