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

const DIGIT_PAIRS: &[u8; 200] = b"\
0001020304050607080910111213141516171819\
2021222324252627282930313233343536373839\
4041424344454647484950515253545556575859\
6061626364656667686970717273747576777879\
8081828384858687888990919293949596979899";

#[doc(hidden)]
#[derive(Debug, Clone)]
pub struct VfrBuckets {
    offsets: Box<[u32]>,
    inv_span: f64,
    inv_ms_per_frame: f64,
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
    max_unclamped_cs: u32,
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
        let limit = ((u32::MAX as u128) * (den_1000 as u128)) / (10 * (num as u128));
        let max_unclamped_cs = if limit >= 100_000_000 {
            100_000_000u32
        } else {
            #[allow(clippy::cast_possible_truncation)]
            {
                limit as u32
            }
        };
        Some(Self {
            num,
            den_1000,
            half_num: num / 2,
            num_div,
            den1000_div,
            max_unclamped_cs,
        })
    }

    /// Largest centisecond timestamp (`<= 100_000_000`) whose snapped frame index fits in `u32`.
    #[inline]
    #[must_use]
    pub const fn max_unclamped_cs(self) -> u32 {
        self.max_unclamped_cs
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
            .div(millis * self.num - self.half_num + self.den_1000 - 1)
            .min(u64::from(u32::MAX));
        if frame == 0 {
            return 0;
        }
        let prev_num = (frame - 1) * self.den_1000 + self.half_num;
        let cur_num = prev_num + self.den_1000;
        let (prev, cur) = match self.num_div {
            Some(d) => (d.div(prev_num), d.div(cur_num)),
            None => (prev_num, cur_num),
        };
        u32::try_from((prev + cur + 10) / 20).unwrap_or(u32::MAX)
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    #[must_use]
    pub fn snap_end_cs(self, time_cs: u32) -> u32 {
        let millis = u64::from(time_cs) * 10;
        let frame = if millis == 0 {
            0
        } else {
            self.den1000_div
                .div(millis * self.num - 1 - self.half_num)
                .min(u64::from(u32::MAX))
        };
        let cur_num = frame * self.den_1000 + self.half_num;
        let next_num = cur_num + self.den_1000;
        let (cur, next) = match self.num_div {
            Some(d) => (d.div(cur_num), d.div(next_num)),
            None => (cur_num, next_num),
        };
        u32::try_from((cur + next + 10) / 20).unwrap_or(u32::MAX)
    }

    /// Snaps a `(start_cs, end_cs)` pair when both are `<= self.max_unclamped_cs()`.
    #[inline(always)]
    #[allow(clippy::inline_always)]
    #[must_use]
    pub fn snap_pair_cs_unclamped(self, start_cs: u32, end_cs: u32) -> (u32, u32) {
        let s_millis = u64::from(start_cs) * 10;
        let f_start = if s_millis == 0 {
            0
        } else {
            self.den1000_div
                .div(s_millis * self.num - self.half_num + self.den_1000 - 1)
        };
        let ns = if f_start == 0 {
            0
        } else {
            let prev_num = (f_start - 1) * self.den_1000 + self.half_num;
            let cur_num = prev_num + self.den_1000;
            let (prev, cur) = match self.num_div {
                Some(d) => (d.div(prev_num), d.div(cur_num)),
                None => (prev_num, cur_num),
            };
            u32::try_from((prev + cur + 10) / 20).unwrap_or(u32::MAX)
        };
        if end_cs <= start_cs {
            return (ns, ns);
        }
        let e_millis = u64::from(end_cs) * 10;
        let f_end = self
            .den1000_div
            .div(e_millis * self.num - 1 - self.half_num);
        let cur_num = f_end * self.den_1000 + self.half_num;
        let next_num = cur_num + self.den_1000;
        let (cur, next) = match self.num_div {
            Some(d) => (d.div(cur_num), d.div(next_num)),
            None => (cur_num, next_num),
        };
        let ne = u32::try_from((cur + next + 10) / 20).unwrap_or(u32::MAX);
        (ns, ne.max(ns))
    }

    /// Maps a `(start_cs, end_cs)` pair from `self` to `dst` without enum dispatch when within
    /// fast-path bounds; returns `None` to fall back to the general `Timecodes` path.
    #[inline(always)]
    #[allow(clippy::inline_always)]
    #[must_use]
    pub fn map_pair_cs_fast(self, dst: Self, start_cs: u32, end_cs: u32) -> Option<(u32, u32)> {
        if start_cs > self.max_unclamped_cs || end_cs > self.max_unclamped_cs {
            return None;
        }
        let s_millis = u64::from(start_cs) * 10;
        let f_start = if s_millis == 0 {
            0
        } else {
            self.den1000_div
                .div(s_millis * self.num - self.half_num + self.den_1000 - 1)
        };
        if f_start > Self::MAX_FRAME {
            return None;
        }
        let ns = if f_start == 0 {
            0
        } else {
            let prev_num = (f_start - 1) * dst.den_1000 + dst.half_num;
            let cur_num = prev_num + dst.den_1000;
            let (prev, cur) = match dst.num_div {
                Some(d) => (d.div(prev_num), d.div(cur_num)),
                None => (prev_num, cur_num),
            };
            u32::try_from((prev + cur + 10) / 20).unwrap_or(u32::MAX)
        };
        if end_cs <= start_cs {
            return Some((ns, ns));
        }
        let e_millis = u64::from(end_cs) * 10;
        let f_end = self
            .den1000_div
            .div(e_millis * self.num - 1 - self.half_num);
        if f_end >= Self::MAX_FRAME {
            return None;
        }
        let cur_num = f_end * dst.den_1000 + dst.half_num;
        let next_num = cur_num + dst.den_1000;
        let (cur, next) = match dst.num_div {
            Some(d) => (d.div(cur_num), d.div(next_num)),
            None => (cur_num, next_num),
        };
        let ne = u32::try_from((cur + next + 10) / 20).unwrap_or(u32::MAX);
        Some((ns, ne.max(ns)))
    }

    /// Fast CFR-to-CFR sub-frame timestamp conversion for `t_ms` in `0..=MAX_MS`.
    #[inline]
    #[allow(clippy::cast_possible_truncation)]
    #[must_use]
    pub fn convert_time_ms_fast(self, dst: Self, t_ms: i64) -> Option<i64> {
        if t_ms < 0 {
            return None;
        }
        let ms = t_ms.cast_unsigned();
        if ms > Self::MAX_MS {
            return None;
        }
        let expr = (ms + 1) * self.num - 1 - self.half_num;
        let f = self.den1000_div.div(expr);
        if f >= Self::MAX_FRAME {
            return None;
        }
        let in_num0 = f * self.den_1000 + self.half_num;
        let in_num1 = in_num0 + self.den_1000;
        let (in_f0, in_f1) = match self.num_div {
            Some(d) => (d.div(in_num0).cast_signed(), d.div(in_num1).cast_signed()),
            None => (in_num0.cast_signed(), in_num1.cast_signed()),
        };
        let out_num0 = f * dst.den_1000 + dst.half_num;
        let out_num1 = out_num0 + dst.den_1000;
        let (out_f0, out_f1) = match dst.num_div {
            Some(d) => (d.div(out_num0).cast_signed(), d.div(out_num1).cast_signed()),
            None => (out_num0.cast_signed(), out_num1.cast_signed()),
        };
        let in_dur = in_f1.saturating_sub(in_f0).max(1);
        let frac = (t_ms.saturating_sub(in_f0) as f64) / (in_dur as f64);
        Some(out_f0.saturating_add((frac * (out_f1.saturating_sub(out_f0) as f64)).round() as i64))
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
    /// Returns the exact `(num, den)` framerate ratio when this timecode table is CFR.
    #[inline]
    #[must_use]
    pub const fn cfr_rational(&self) -> Option<(u64, u64)> {
        match self {
            Self::Cfr { num, den, .. } => Some((*num, *den)),
            Self::Vfr { .. } => None,
        }
    }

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
        if let Self::Vfr { timestamps_ms, .. } = self {
            let idx = frame as usize;
            let len = timestamps_ms.len();
            match kind {
                TimeType::Exact if idx < len => return timestamps_ms[idx],
                TimeType::Start => {
                    if idx == 0 {
                        return timestamps_ms[0].min(0);
                    }
                    if idx < len {
                        return i64::midpoint(timestamps_ms[idx - 1], timestamps_ms[idx]);
                    }
                }
                TimeType::End if idx + 1 < len => {
                    return i64::midpoint(timestamps_ms[idx], timestamps_ms[idx + 1]);
                }
                _ => {}
            }
        }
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

    /// Returns the number of listed frames when this is a VFR timecode table, or `None` for CFR.
    #[inline]
    #[must_use]
    pub fn vfr_len(&self) -> Option<usize> {
        match self {
            Self::Vfr { timestamps_ms, .. } => Some(timestamps_ms.len()),
            Self::Cfr { .. } => None,
        }
    }

    /// Serializes as mkvmerge timecode v2 (`# timecode format v2`, one ms value per frame).
    #[must_use]
    #[allow(clippy::too_many_lines)]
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
        let mut out = String::with_capacity(24 + count * 16);
        out.push_str("# timecode format v2\n");
        let mut buf = [0u8; 4096];
        let mut blen = 0usize;

        match self {
            Self::Cfr { num, den, fast } => {
                let fast_ok = fast.filter(|_| {
                    u64::try_from(count.saturating_sub(1))
                        .ok()
                        .and_then(|max_f| max_f.checked_mul(*den))
                        .and_then(|v| v.checked_mul(1_000_000_000))
                        .and_then(|v| v.checked_add(*num / 2))
                        .is_some_and(|v| v <= (1u64 << 63))
                });
                if let Some(fc) = fast_ok {
                    let step_ns = *den * 1_000_000_000;
                    let mut numer = fc.half_num;
                    for _ in 0..count {
                        if blen > buf.len() - 48 {
                            flush_ascii(&mut out, &buf[..blen]);
                            blen = 0;
                        }
                        let total_ns = match fc.num_div {
                            Some(d) => d.div(numer),
                            None => numer,
                        };
                        let whole_ms = total_ns / 1_000_000;
                        #[allow(clippy::cast_possible_truncation)]
                        let frac_ns = (total_ns % 1_000_000) as u32;
                        blen = push_u64_frac6_ln(&mut buf, blen, whole_ms, frac_ns);
                        numer += step_ns;
                    }
                } else {
                    let den_ns = u128::from(*den).saturating_mul(1_000_000_000);
                    let half_num = u128::from(*num) / 2;
                    let num128 = u128::from(*num);
                    for i in 0..count {
                        if blen > buf.len() - 64 {
                            flush_ascii(&mut out, &buf[..blen]);
                            blen = 0;
                        }
                        let f = u64::try_from(i).unwrap_or(u64::MAX);
                        let total_ns = u128::from(f)
                            .saturating_mul(den_ns)
                            .saturating_add(half_num)
                            / num128;
                        let whole_ms = total_ns / 1_000_000;
                        #[allow(clippy::cast_possible_truncation)]
                        let frac_ns = (total_ns % 1_000_000) as u32;
                        blen = push_u128_frac6_ln(&mut buf, blen, whole_ms, frac_ns);
                    }
                }
            }
            Self::Vfr {
                timestamps_ms,
                default_num,
                default_den,
                ..
            } => {
                let last_idx = timestamps_ms.len() - 1;
                let origin_ns = i128::from(timestamps_ms[last_idx]) * 1_000_000;
                let den_ns = u128::from(*default_den).saturating_mul(1_000_000_000);
                let half_num = u128::from(*default_num) / 2;
                let num128 = u128::from(*default_num);
                for i in 0..count {
                    if blen > buf.len() - 64 {
                        flush_ascii(&mut out, &buf[..blen]);
                        blen = 0;
                    }
                    if let Some(&t) = timestamps_ms.get(i) {
                        if t < 0 {
                            buf[blen] = b'-';
                            blen += 1;
                        }
                        blen = push_u64_buf(&mut buf, blen, t.unsigned_abs());
                        buf[blen..blen + 8].copy_from_slice(b".000000\n");
                        blen += 8;
                    } else {
                        let extra = u64::try_from(i - last_idx).unwrap_or(u64::MAX);
                        let extra_ns = u128::from(extra)
                            .saturating_mul(den_ns)
                            .saturating_add(half_num)
                            / num128;
                        let total_ns =
                            origin_ns.saturating_add(i128::try_from(extra_ns).unwrap_or(i128::MAX));
                        if total_ns < 0 {
                            buf[blen] = b'-';
                            blen += 1;
                        }
                        let abs_ns = total_ns.unsigned_abs();
                        let whole_ms = abs_ns / 1_000_000;
                        #[allow(clippy::cast_possible_truncation)]
                        let frac_ns = (abs_ns % 1_000_000) as u32;
                        blen = push_u128_frac6_ln(&mut buf, blen, whole_ms, frac_ns);
                    }
                }
            }
        }
        if blen > 0 {
            flush_ascii(&mut out, &buf[..blen]);
        }
        out
    }

    /// Serializes as mkvmerge timecode v1 (`# timecode format v1` with `Assume <fps>`),
    /// matching Aegisub 3.5.1's `Timecode::Save` v1 writer by omitting ranges whose framerate
    /// matches the `Assume` rate.
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn write_v1(&self) -> String {
        const FPS_TOLERANCE: f64 = 1e-3;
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
                if timestamps_ms.len() < 2 {
                    let _ = writeln!(out, "Assume {default_fps:.6}");
                    return out;
                }
                let last_interval_frame = timestamps_ms.len() - 2;
                let mut segments: Vec<(usize, usize, f64)> = Vec::new();
                let mut range_start = 0usize;
                let mut range_start_ts = timestamps_ms[0];
                let mut cur_ts = timestamps_ms[1];
                let first_raw = cur_ts.saturating_sub(range_start_ts);
                let mut prev_dur = first_raw.max(1);
                // Fast-path invariant: while every interval in the current segment had positive
                // raw duration in `[min_dur, max_dur]` with `max_dur - min_dur <= 1` and both
                // within `±1` of `prev_dur`, any new interval `raw_dur` in `[min_dur, max_dur]`
                // satisfies `|dur * count - span| <= 1 * count <= 1.5 * count` and cannot split.
                let (mut min_dur, mut max_dur) = if first_raw >= 1 {
                    (first_raw, first_raw)
                } else {
                    (i64::MAX, i64::MIN)
                };
                for (offset, &next_ts) in timestamps_ms[2..].iter().enumerate() {
                    let raw_dur = next_ts.saturating_sub(cur_ts);
                    if raw_dur >= min_dur && raw_dur <= max_dur {
                        cur_ts = next_ts;
                        continue;
                    }
                    let i = offset + 1;
                    let dur = raw_dur.max(1);
                    let mut split = dur.abs_diff(prev_dur) > 1;
                    if !split {
                        let count_so_far = (i - range_start) as u64;
                        let span_so_far = cur_ts.saturating_sub(range_start_ts).max(1);
                        // Exact integer equivalent of `|dur * count - span| > 1.5 * count`:
                        // `2 * |dur * count - span| > 3 * count`.
                        let diff = if dur <= 100_000_000 && count_so_far <= 100_000_000 {
                            (dur * count_so_far.cast_signed()).abs_diff(span_so_far)
                        } else {
                            #[allow(clippy::cast_possible_truncation)]
                            {
                                (i128::from(dur) * i128::from(count_so_far))
                                    .abs_diff(i128::from(span_so_far))
                                    .min(u128::from(u64::MAX))
                                    as u64
                            }
                        };
                        split = diff.saturating_mul(2) > count_so_far.saturating_mul(3);
                    }
                    if split {
                        let end = i - 1;
                        let span = cur_ts.saturating_sub(range_start_ts).max(1);
                        let count = (end - range_start + 1) as f64;
                        let fps = snap_ntsc_fps(count * 1000.0 / (span as f64));
                        segments.push((range_start, end, fps));
                        range_start = i;
                        range_start_ts = cur_ts;
                        prev_dur = dur;
                        if raw_dur >= 1 {
                            min_dur = raw_dur;
                            max_dur = raw_dur;
                        } else {
                            min_dur = i64::MAX;
                            max_dur = i64::MIN;
                        }
                    } else if raw_dur >= 1 && min_dur <= max_dur {
                        let new_min = min_dur.min(raw_dur);
                        let new_max = max_dur.max(raw_dur);
                        if new_max - new_min <= 1 {
                            min_dur = new_min;
                            max_dur = new_max;
                        } else {
                            min_dur = i64::MAX;
                            max_dur = i64::MIN;
                        }
                    } else {
                        min_dur = i64::MAX;
                        max_dur = i64::MIN;
                    }
                    cur_ts = next_ts;
                }
                let span = cur_ts.saturating_sub(range_start_ts).max(1);
                let count = (last_interval_frame - range_start + 1) as f64;
                let fps = snap_ntsc_fps(count * 1000.0 / (span as f64));
                segments.push((range_start, last_interval_frame, fps));

                // Choose `Assume` rate: keep `default_fps` if it matches any segment (e.g., CFR
                // stored as VFR or a v1 file whose `Assume` appears in its ranges) or if there
                // is only a single override segment; otherwise (mixed-rate VFR from v2 where
                // `default_fps` is the synthetic overall average), choose the most common segment
                // framerate by total frame count.
                let default_matches_segment = segments
                    .iter()
                    .any(|&(_, _, seg_fps)| (seg_fps - default_fps).abs() <= FPS_TOLERANCE);
                let assume_fps = if default_matches_segment || segments.len() <= 1 {
                    default_fps
                } else {
                    let mut totals: Vec<(f64, usize)> = Vec::with_capacity(segments.len());
                    for &(s, e, seg_fps) in &segments {
                        let frames = e - s + 1;
                        if let Some(entry) = totals
                            .iter_mut()
                            .find(|(f, _)| (*f - seg_fps).abs() <= FPS_TOLERANCE)
                        {
                            entry.1 += frames;
                        } else {
                            totals.push((seg_fps, frames));
                        }
                    }
                    let mut best_fps = default_fps;
                    let mut best_frames = 0usize;
                    for (f, frames) in totals {
                        if frames > best_frames {
                            best_frames = frames;
                            best_fps = f;
                        }
                    }
                    best_fps
                };

                let _ = writeln!(out, "Assume {assume_fps:.6}");
                for (start, end, seg_fps) in segments {
                    if (seg_fps - assume_fps).abs() > FPS_TOLERANCE {
                        let _ = writeln!(out, "{start},{end},{seg_fps:.6}");
                    }
                }
            }
        }
        out
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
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

#[inline]
fn flush_ascii(out: &mut String, bytes: &[u8]) {
    if let Ok(s) = std::str::from_utf8(bytes) {
        out.push_str(s);
    }
}

#[inline]
#[allow(clippy::cast_possible_truncation)]
fn push_u64_buf(buf: &mut [u8], blen: usize, mut n: u64) -> usize {
    if n < 10 {
        buf[blen] = b'0' + (n as u8);
        return blen + 1;
    }
    let mut tmp = [0u8; 20];
    let mut pos = tmp.len();
    while n >= 100 {
        let idx = ((n % 100) as usize) * 2;
        n /= 100;
        pos -= 2;
        tmp[pos] = DIGIT_PAIRS[idx];
        tmp[pos + 1] = DIGIT_PAIRS[idx + 1];
    }
    if n >= 10 {
        let idx = (n as usize) * 2;
        pos -= 2;
        tmp[pos] = DIGIT_PAIRS[idx];
        tmp[pos + 1] = DIGIT_PAIRS[idx + 1];
    } else {
        pos -= 1;
        tmp[pos] = b'0' + (n as u8);
    }
    let count = tmp.len() - pos;
    buf[blen..blen + count].copy_from_slice(&tmp[pos..]);
    blen + count
}

#[inline]
#[allow(clippy::cast_possible_truncation)]
fn push_u128_buf(buf: &mut [u8], blen: usize, mut n: u128) -> usize {
    if let Ok(small) = u64::try_from(n) {
        return push_u64_buf(buf, blen, small);
    }
    let mut tmp = [0u8; 39];
    let mut pos = tmp.len();
    while n >= 100 {
        let idx = ((n % 100) as usize) * 2;
        n /= 100;
        pos -= 2;
        tmp[pos] = DIGIT_PAIRS[idx];
        tmp[pos + 1] = DIGIT_PAIRS[idx + 1];
    }
    if n >= 10 {
        let idx = (n as usize) * 2;
        pos -= 2;
        tmp[pos] = DIGIT_PAIRS[idx];
        tmp[pos + 1] = DIGIT_PAIRS[idx + 1];
    } else {
        pos -= 1;
        tmp[pos] = b'0' + (n as u8);
    }
    let count = tmp.len() - pos;
    buf[blen..blen + count].copy_from_slice(&tmp[pos..]);
    blen + count
}

#[inline]
fn push_frac6_ln(buf: &mut [u8], blen: usize, frac: u32) -> usize {
    let p0 = ((frac / 10_000) as usize) * 2;
    let rem = frac % 10_000;
    let p1 = ((rem / 100) as usize) * 2;
    let p2 = ((rem % 100) as usize) * 2;
    buf[blen] = b'.';
    buf[blen + 1] = DIGIT_PAIRS[p0];
    buf[blen + 2] = DIGIT_PAIRS[p0 + 1];
    buf[blen + 3] = DIGIT_PAIRS[p1];
    buf[blen + 4] = DIGIT_PAIRS[p1 + 1];
    buf[blen + 5] = DIGIT_PAIRS[p2];
    buf[blen + 6] = DIGIT_PAIRS[p2 + 1];
    buf[blen + 7] = b'\n';
    blen + 8
}

#[inline]
fn push_u64_frac6_ln(buf: &mut [u8], blen: usize, whole: u64, frac: u32) -> usize {
    let blen = push_u64_buf(buf, blen, whole);
    push_frac6_ln(buf, blen, frac)
}

#[inline]
fn push_u128_frac6_ln(buf: &mut [u8], blen: usize, whole: u128, frac: u32) -> usize {
    let blen = push_u128_buf(buf, blen, whole);
    push_frac6_ln(buf, blen, frac)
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
    if timestamps_ms.len() > 1 && timestamps_ms[0] == timestamps_ms[timestamps_ms.len() - 1] {
        return Err(KeyframeError::InvalidTimecodes(
            "VFR timecodes cannot all be equal".to_owned(),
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
    let inv_span = (VFR_BUCKETS as f64) / (span as f64);
    let inv_ms_per_frame = ((n - 1) as f64) / (span as f64);
    Some(VfrBuckets {
        offsets: offsets.into_boxed_slice(),
        inv_span,
        inv_ms_per_frame,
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
        let lb = line.as_bytes();
        if lb
            .get(..6)
            .is_some_and(|p| p.eq_ignore_ascii_case(b"assume"))
            && lb.get(6).is_none_or(u8::is_ascii_whitespace)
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
            if parts.next().is_some() {
                return Err(KeyframeError::InvalidTimecodes(format!(
                    "unexpected trailing fields in v1 range `{line}`"
                )));
            }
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
        if !cur_ms.is_finite() || cur_ms.abs() > MAX_V2_MS {
            return Err(KeyframeError::InvalidTimecodes(
                "v1 expanded timestamp out of range".to_owned(),
            ));
        }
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
    if !cur_ms.is_finite() || cur_ms.abs() > MAX_V2_MS {
        return Err(KeyframeError::InvalidTimecodes(
            "v1 expanded timestamp out of range".to_owned(),
        ));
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
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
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
        // O(1) linear-interpolation probe: hits in 2 comparisons on uniform/near-uniform VFR
        // without touching the 8 KiB bucket table or binary search, while remaining 100% exact
        // even in the presence of duplicate timestamps because strict bracketing (`<` / `>=` or
        // `<=` / `>`) uniquely identifies the exact `partition_point`.
        let rel_ms = (time_ms - first_ms) as f64;
        let est = ((rel_ms * b_tbl.inv_ms_per_frame) as usize).min(last_idx);
        match kind {
            TimeType::Start => {
                if est > 0 && timestamps_ms[est - 1] < time_ms && timestamps_ms[est] >= time_ms {
                    return u32::try_from(est).unwrap_or(u32::MAX);
                }
                if est < last_idx
                    && timestamps_ms[est] < time_ms
                    && timestamps_ms[est + 1] >= time_ms
                {
                    return u32::try_from(est + 1).unwrap_or(u32::MAX);
                }
                if est >= 2 && timestamps_ms[est - 2] < time_ms && timestamps_ms[est - 1] >= time_ms
                {
                    return u32::try_from(est - 1).unwrap_or(u32::MAX);
                }
                if est == 0 && timestamps_ms[0] >= time_ms {
                    return 0;
                }
            }
            TimeType::End => {
                if est > 0 && timestamps_ms[est - 1] < time_ms && timestamps_ms[est] >= time_ms {
                    return u32::try_from(est - 1).unwrap_or(u32::MAX);
                }
                if est < last_idx
                    && timestamps_ms[est] < time_ms
                    && timestamps_ms[est + 1] >= time_ms
                {
                    return u32::try_from(est).unwrap_or(u32::MAX);
                }
                if est >= 2 && timestamps_ms[est - 2] < time_ms && timestamps_ms[est - 1] >= time_ms
                {
                    return u32::try_from(est - 2).unwrap_or(u32::MAX);
                }
                if est == 0 && timestamps_ms[0] >= time_ms {
                    return 0;
                }
            }
            TimeType::Exact => {
                if est < last_idx
                    && timestamps_ms[est] <= time_ms
                    && timestamps_ms[est + 1] > time_ms
                {
                    return u32::try_from(est).unwrap_or(u32::MAX);
                }
                if est > 0 && timestamps_ms[est - 1] <= time_ms && timestamps_ms[est] > time_ms {
                    return u32::try_from(est - 1).unwrap_or(u32::MAX);
                }
                if est + 2 <= last_idx
                    && timestamps_ms[est + 1] <= time_ms
                    && timestamps_ms[est + 2] > time_ms
                {
                    return u32::try_from(est + 1).unwrap_or(u32::MAX);
                }
            }
        }

        let b = ((rel_ms * b_tbl.inv_span) as usize).min(VFR_BUCKETS - 1);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cfr_fast_matches_u128_reference_across_rates_and_extremes() {
        let rates = [
            (1, 1),
            (2, 1),
            (3, 1),
            (24_000, 1_001),
            (25, 1),
            (30_000, 1_001),
            (60, 1),
            (64, 1),
            (CfrFast::MAX_NUM, 1),
            (1, CfrFast::MAX_DEN),
            (CfrFast::MAX_NUM, CfrFast::MAX_DEN),
        ];
        for (num, den) in rates {
            let fast = CfrFast::try_new(num, den).expect("fast");
            for &frame in &[0u64, 1, 2, 24, 1_000, 200_000, CfrFast::MAX_FRAME] {
                assert_eq!(
                    fast.exact_ms(frame),
                    cfr_frame_to_ms_u128(frame, num, den),
                    "exact_ms mismatch for {num}/{den} frame={frame}"
                );
            }
            for &ms in &[0u64, 1, 2, 41, 42, 1_000, 1_001, 500_000, CfrFast::MAX_MS] {
                for kind in [TimeType::Exact, TimeType::Start, TimeType::End] {
                    assert_eq!(
                        fast.time_ms_to_frame(ms, kind),
                        cfr_time_ms_to_frame_u128(ms, num, den, kind),
                        "time_ms_to_frame mismatch for {num}/{den} ms={ms} {kind:?}"
                    );
                }
            }
            // Extreme framerate where frame > u32::MAX must clamp identically to plain path.
            let tc_plain = Timecodes::Cfr {
                num,
                den,
                fast: None,
            };
            let tc_fast = Timecodes::from_cfr(num, den).expect("cfr");
            for &cs in &[0u32, 1, 42, 1_000, 50_000_000, 100_000_000] {
                assert_eq!(
                    tc_fast.snap_start_cs(cs),
                    tc_plain.snap_start_cs(cs),
                    "snap_start_cs mismatch for {num}/{den} cs={cs}"
                );
                assert_eq!(
                    tc_fast.snap_end_cs(cs),
                    tc_plain.snap_end_cs(cs),
                    "snap_end_cs mismatch for {num}/{den} cs={cs}"
                );
            }
            // Equivalence for snap_pair_cs_unclamped.
            let limit = fast.max_unclamped_cs();
            let cs_samples = [0u32, 1, 4, 5, 42, 100, 1_234, limit.min(100_000)];
            for &s in &cs_samples {
                for &e in &cs_samples {
                    if s <= limit && e <= limit {
                        let got = fast.snap_pair_cs_unclamped(s, e);
                        let want_s = tc_plain.snap_start_cs(s);
                        let want_e = if e <= s || e == 0 {
                            want_s
                        } else {
                            tc_plain.snap_end_cs(e).max(want_s)
                        };
                        assert_eq!(
                            got,
                            (want_s, want_e),
                            "snap_pair_cs_unclamped mismatch for {num}/{den} ({s},{e})"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn cfr_fast_pair_map_and_convert_time_ms_match_plain_path() {
        let rate_pairs = [
            ((24_000, 1_001), (25, 1)),
            ((25, 1), (30_000, 1_001)),
            ((60, 1), (24, 1)),
            ((1, 1), (2, 1)),
        ];
        for ((n1, d1), (n2, d2)) in rate_pairs {
            let in_plain = Timecodes::Cfr {
                num: n1,
                den: d1,
                fast: None,
            };
            let out_plain = Timecodes::Cfr {
                num: n2,
                den: d2,
                fast: None,
            };
            let in_fc = CfrFast::try_new(n1, d1).expect("in_fc");
            let out_fc = CfrFast::try_new(n2, d2).expect("out_fc");

            for &s in &[0u32, 1, 42, 100, 10_000, 500_000] {
                for &e in &[0u32, 1, 42, 150, 10_050, 500_500] {
                    if let Some(got) = in_fc.map_pair_cs_fast(out_fc, s, e) {
                        let fs = in_plain.time_cs_to_frame(s, TimeType::Start);
                        let ns = out_plain.frame_to_time_cs(fs, TimeType::Start);
                        let ne = if e <= s || e == 0 {
                            ns
                        } else {
                            let fe = in_plain.time_cs_to_frame(e, TimeType::End);
                            out_plain.frame_to_time_cs(fe, TimeType::End).max(ns)
                        };
                        assert_eq!(got, (ns, ne), "map_pair_cs_fast mismatch ({s},{e})");
                    }
                }
            }

            for &t_ms in &[0i64, 1, 17, 41, 42, 1_000, 57_900, 1_234_567] {
                let got = in_fc
                    .convert_time_ms_fast(out_fc, t_ms)
                    .expect("convert fast");
                let f = in_plain.time_ms_to_frame(t_ms, TimeType::Exact);
                let src_t0 = in_plain.frame_to_time_ms(f, TimeType::Exact);
                let src_t1 = in_plain.frame_to_time_ms(f.saturating_add(1), TimeType::Exact);
                let dst_t0 = out_plain.frame_to_time_ms(f, TimeType::Exact);
                let dst_t1 = out_plain.frame_to_time_ms(f.saturating_add(1), TimeType::Exact);
                let in_dur = src_t1.saturating_sub(src_t0).max(1);
                let frac = (t_ms.saturating_sub(src_t0) as f64) / (in_dur as f64);
                #[allow(clippy::cast_possible_truncation)]
                let want = dst_t0
                    .saturating_add((frac * (dst_t1.saturating_sub(dst_t0) as f64)).round() as i64);
                assert_eq!(got, want, "convert_time_ms_fast mismatch at {t_ms}");
            }
        }
    }

    #[test]
    fn write_v2_matches_reference_and_formats_negative_vfr_extrapolation() {
        // Negative VFR extrapolation: base = -100 ms, default = 24000/1001 (~41.708333 ms/f).
        let neg_vfr = Timecodes::from_vfr_ms(vec![-100]).expect("neg vfr");
        let v2 = neg_vfr.write_v2(4);
        let lines: Vec<&str> = v2.lines().collect();
        assert_eq!(lines[0], "# timecode format v2");
        assert_eq!(lines[1], "-100.000000");
        assert_eq!(lines[2], "-58.291667");
        assert_eq!(lines[3], "-16.583333");
        assert_eq!(lines[4], "25.125000");

        // Byte-for-byte equivalence against u128 + writeln! reference for CFR fast & slow paths.
        for (num, den) in [(24_000, 1_001), (24, 1), (1, 1), (100_000_000, 1)] {
            let tc = Timecodes::from_cfr(num, den).expect("cfr");
            let got = tc.write_v2(128);
            let mut want = String::from("# timecode format v2\n");
            for i in 0..128u64 {
                let total_ns =
                    u128::from(i) * u128::from(den) * 1_000_000_000 + (u128::from(num) / 2);
                let total_ns = total_ns / u128::from(num);
                let _ = writeln!(want, "{}.{:06}", total_ns / 1_000_000, total_ns % 1_000_000);
            }
            assert_eq!(got, want, "write_v2 mismatch for {num}/{den}");
        }
    }

    #[test]
    fn parse_v1_rejects_extra_fields_overflowing_timestamps_and_unicode_lines() {
        assert!(parse_timecodes("# timecode format v1\nAssume 23.976\n0,10,24,extra\n").is_err());
        assert!(parse_timecodes("# timecode format v1\nAssume 1e-18\n0,10,1e-18\n").is_err());
        // Regression: multi-byte UTF-8 lines must return Err instead of panicking on byte slice [..6].
        assert!(parse_timecodes("# timecode format v1\n😀😀\nAssume 24\n").is_err());
        assert!(parse_timecodes("# timecode format v1\nAssume 24\nTiếng Việt\n").is_err());
    }

    #[test]
    fn write_v1_integer_drift_matches_float_reference_and_omits_assume_ranges() {
        let ts: Vec<i64> = (0..500i64)
            .map(|f| {
                if f < 250 {
                    (f * 1001 + 12) / 24
                } else {
                    10_427 + ((f - 250) * 1001 + 15) / 30
                }
            })
            .collect();
        let tc = Timecodes::from_vfr_ms(ts.clone()).expect("vfr");
        let got = tc.write_v1();

        // Float reference implementation (Aegisub 3.5.1: Assume = most common FPS, omit matching ranges).
        let mut ref_segments = Vec::new();
        let last_interval_frame = ts.len() - 2;
        let mut range_start = 0usize;
        let mut prev_dur = ts[1].saturating_sub(ts[0]).max(1);
        for i in 1..=last_interval_frame {
            let dur = ts[i + 1].saturating_sub(ts[i]).max(1);
            let span_so_far = ts[i].saturating_sub(ts[range_start]).max(1);
            let count_so_far = (i - range_start) as f64;
            let avg_drift =
                ((dur as f64) * count_so_far - (span_so_far as f64)).abs() > 1.5 * count_so_far;
            if dur.abs_diff(prev_dur) > 1 || avg_drift {
                let end = i - 1;
                let span = ts[end + 1].saturating_sub(ts[range_start]).max(1);
                let count = (end - range_start + 1) as f64;
                let fps = snap_ntsc_fps(count * 1000.0 / (span as f64));
                ref_segments.push((range_start, end, fps));
                range_start = i;
                prev_dur = dur;
            }
        }
        let span = ts[last_interval_frame + 1]
            .saturating_sub(ts[range_start])
            .max(1);
        let count = (last_interval_frame - range_start + 1) as f64;
        let fps = snap_ntsc_fps(count * 1000.0 / (span as f64));
        ref_segments.push((range_start, last_interval_frame, fps));

        // 250 frames at 23.976024 vs 249 frames at 29.970030 -> Assume 23.976024, emit only 250..=498.
        let assume_fps = 24_000.0 / 1_001.0;
        let mut want = String::from("# timecode format v1\n");
        let _ = writeln!(want, "Assume {assume_fps:.6}");
        for (s, e, seg_fps) in ref_segments {
            if (seg_fps - assume_fps).abs() > 1e-3 {
                let _ = writeln!(want, "{s},{e},{seg_fps:.6}");
            }
        }
        assert_eq!(got, want);
        assert_eq!(got.lines().count(), 3);
    }

    #[test]
    fn bucketed_vfr_lookup_matches_unbucketed_with_duplicates_and_piecewise_rates() {
        let mut dup_pts = Vec::with_capacity(200);
        for i in 0..200i64 {
            // Deliberately create runs of duplicate timestamps across bucket boundaries.
            dup_pts.push(-200 + (i / 4) * 50);
        }
        // Piecewise VFR (23.976 -> 60 fps -> 12 fps) exercises both probe hits and bucket fallbacks.
        let mut piece_pts = Vec::with_capacity(300);
        let mut acc = 0i64;
        for i in 0..300i64 {
            piece_pts.push(acc);
            acc += if i < 100 {
                42
            } else if i < 200 {
                17
            } else {
                83
            };
        }

        for pts in [dup_pts, piece_pts] {
            let tc = Timecodes::from_vfr_ms(pts.clone()).expect("vfr");
            let last_idx = pts.len() - 1;
            let lo_t = pts[0] - 50;
            let hi_t = pts[last_idx];
            for t in (lo_t..=hi_t).step_by(3) {
                let ref_exact = if t < pts[0] {
                    0
                } else {
                    pts.partition_point(|&p| p <= t).saturating_sub(1)
                };
                let ref_start = if t < pts[0] {
                    0
                } else {
                    pts.partition_point(|&p| p < t).min(last_idx)
                };
                let ref_end = if t < pts[0] {
                    0
                } else {
                    pts.partition_point(|&p| p < t).saturating_sub(1)
                };
                assert_eq!(tc.time_ms_to_frame(t, TimeType::Exact) as usize, ref_exact);
                assert_eq!(tc.time_ms_to_frame(t, TimeType::Start) as usize, ref_start);
                assert_eq!(tc.time_ms_to_frame(t, TimeType::End) as usize, ref_end);
            }
        }
    }

    #[test]
    fn vfr_len_reports_table_length_and_write_v2_zero_saves_1000_frames() {
        let cfr = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        assert_eq!(cfr.vfr_len(), None);

        let pts: Vec<i64> = (0..1_000i64).map(|f| (f * 1_001 + 12) / 24).collect();
        let vfr = Timecodes::from_vfr_ms(pts).expect("vfr");
        assert_eq!(vfr.vfr_len(), Some(1_000));

        // Caller with no video (`frame_count == 0`) uses `tc.vfr_len().unwrap_or(1)` (or passes 0)
        // and must preserve all 1,000 VFR entries instead of truncating to 1 line.
        let saved = vfr.write_v2(vfr.vfr_len().unwrap_or(1));
        let data_lines = saved.lines().filter(|l| !l.starts_with('#')).count();
        assert_eq!(data_lines, 1_000);
        assert_eq!(vfr.write_v2(0), saved);
    }

    #[test]
    fn vfr_rejects_constant_arrays_and_handles_negative_frame_zero_pts() {
        assert!(Timecodes::from_vfr_ms(vec![0, 0, 0]).is_err());
        assert!(Timecodes::from_vfr_ms(vec![42, 42]).is_err());
        assert!(parse_timecodes("# timecode format v2\n0\n0\n0\n").is_err());

        let neg_vfr = Timecodes::from_vfr_ms(vec![-100, -50, 0, 42]).expect("neg vfr");
        let start0 = neg_vfr.frame_to_time_ms(0, TimeType::Start);
        let exact0 = neg_vfr.frame_to_time_ms(0, TimeType::Exact);
        let end0 = neg_vfr.frame_to_time_ms(0, TimeType::End);
        assert_eq!(start0, -100);
        assert!(start0 <= exact0 && exact0 <= end0);
    }
}
