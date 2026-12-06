//! Fixed-memory HDR-style latency histograms, rolling windows, counters, optional allocator
//! hook, keystroke-to-present & seek latency trackers, idle detection, and `--bench-ui` / overlay
//! exporters (text table & JSON).
//!
//! Performance:
//! - Histogram `record`: `< 20 ns` (typically ~2 ns), **0 heap allocations**
//! - Percentile query (`p50` / `p95` / `p99` / `worst`): `< 1 µs`, **0 heap allocations**

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod frame_trace;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

const SUB_BUCKET_BITS: u32 = 4; // 16 linear sub-buckets per power-of-2 octave
const SUB_BUCKETS: usize = 1 << SUB_BUCKET_BITS;
const OCTAVES: usize = 32;
const TOTAL_BUCKETS: usize = SUB_BUCKETS * OCTAVES; // 512 buckets = 4 KiB fixed memory

/// Two-digit ASCII decimal lookup table (`"00"`..`"99"`) for zero-UTF8-validation formatting.
const DIGITS_2: &str = concat!(
    "0001020304050607080910111213141516171819",
    "2021222324252627282930313233343536373839",
    "4041424344454647484950515253545556575859",
    "6061626364656667686970717273747576777879",
    "8081828384858687888990919293949596979899",
);

#[inline]
#[allow(clippy::cast_possible_truncation)]
fn push_u64(out: &mut String, mut n: u64) {
    if n < 10 {
        out.push(char::from(b'0' + (n as u8)));
        return;
    }
    if n < 100 {
        let idx = (n as usize) * 2;
        out.push_str(&DIGITS_2[idx..idx + 2]);
        return;
    }
    let mut pairs = [0usize; 10];
    let mut len = 0usize;
    while n >= 100 {
        pairs[len] = ((n % 100) as usize) * 2;
        n /= 100;
        len += 1;
    }
    if n < 10 {
        out.push(char::from(b'0' + (n as u8)));
    } else {
        let idx = (n as usize) * 2;
        out.push_str(&DIGITS_2[idx..idx + 2]);
    }
    while len > 0 {
        len -= 1;
        let idx = pairs[len];
        out.push_str(&DIGITS_2[idx..idx + 2]);
    }
}

#[inline]
fn push_f64_fixed_2(out: &mut String, v: f64) {
    if !v.is_finite() || v < 0.0 || v >= 1e15 {
        let _ = write!(out, "{v:.2}");
        return;
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let scaled = (v * 100.0 + 0.5) as u64;
    push_u64(out, scaled / 100);
    out.push('.');
    #[allow(clippy::cast_possible_truncation)]
    let frac_idx = ((scaled % 100) as usize) * 2;
    out.push_str(&DIGITS_2[frac_idx..frac_idx + 2]);
}

/// Fixed-memory log-linear (HDR-style) latency histogram in microseconds (`0 .. ~3.4e10 µs`).
///
/// Exact `1 µs` resolution for `0..31 µs` and `<= 6.25%` relative bucket width across 32 octaves.
/// Performs **zero heap allocations** for all operations.
#[derive(Debug, Clone)]
pub struct HdrHistogram {
    buckets: [u64; TOTAL_BUCKETS],
    count: u64,
    sum: u128,
    min_val: u64,
    max_val: u64,
}

impl Default for HdrHistogram {
    fn default() -> Self {
        Self::new()
    }
}

impl HdrHistogram {
    /// Creates an empty fixed-memory histogram.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            buckets: [0; TOTAL_BUCKETS],
            count: 0,
            sum: 0,
            min_val: u64::MAX,
            max_val: 0,
        }
    }

    /// Resets all buckets and summary counters to zero.
    pub fn reset(&mut self) {
        self.buckets.fill(0);
        self.count = 0;
        self.sum = 0;
        self.min_val = u64::MAX;
        self.max_val = 0;
    }

    /// Records a latency sample in microseconds in O(1) with **0 heap allocations**.
    #[inline]
    pub fn record(&mut self, value_us: u64) {
        let idx = Self::bucket_index(value_us);
        self.buckets[idx] += 1;
        self.count += 1;
        self.sum += u128::from(value_us);
        if value_us < self.min_val {
            self.min_val = value_us;
        }
        if value_us > self.max_val {
            self.max_val = value_us;
        }
    }

    /// Returns the total number of recorded samples.
    #[inline]
    #[must_use]
    pub const fn count(&self) -> u64 {
        self.count
    }

    /// Returns the minimum recorded sample (`0` if empty).
    #[inline]
    #[must_use]
    pub const fn min(&self) -> u64 {
        if self.count == 0 { 0 } else { self.min_val }
    }

    /// Returns the worst (maximum) recorded sample (`0` if empty).
    #[inline]
    #[must_use]
    pub const fn worst(&self) -> u64 {
        self.max_val
    }

    /// Returns the arithmetic mean in microseconds (`0.0` if empty).
    #[must_use]
    pub fn mean(&self) -> f64 {
        if self.count == 0 {
            return 0.0;
        }
        (self.sum as f64) / (self.count as f64)
    }

    /// Computes percentile `q` in `[0.0, 1.0]` (e.g. `0.50`, `0.95`, `0.99`) in `< 1 µs` with
    /// **0 heap allocations**.
    #[must_use]
    pub fn percentile(&self, q: f64) -> u64 {
        if self.count == 0 {
            return 0;
        }
        if q.is_nan() || q <= 0.0 {
            return self.min_val;
        }
        if q >= 1.0 {
            return self.max_val;
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let target = ((self.count as f64) * q).ceil().max(1.0) as u64;
        if target >= self.count {
            return self.max_val;
        }

        let lo = Self::bucket_index(self.min_val);
        let hi = Self::bucket_index(self.max_val);
        if lo == hi {
            return Self::bucket_value(lo).clamp(self.min_val, self.max_val);
        }

        // Scan from the high end when target is in the upper half (p50, p95, p99),
        // skipping empty buckets outside [lo..=hi].
        if target >= self.count / 2 {
            let rem = self.count - target;
            let mut acc = 0u64;
            let mut i = hi;
            loop {
                acc += self.buckets[i];
                if acc > rem {
                    return Self::bucket_value(i).clamp(self.min_val, self.max_val);
                }
                if i == lo {
                    break;
                }
                i -= 1;
            }
            self.min_val
        } else {
            let mut acc = 0u64;
            for (offset, &c) in self.buckets[lo..=hi].iter().enumerate() {
                acc += c;
                if acc >= target {
                    return Self::bucket_value(lo + offset).clamp(self.min_val, self.max_val);
                }
            }
            self.max_val
        }
    }

    /// Computes `(p50, p95, p99)` in a single backward scan over non-empty bucket bounds.
    #[inline]
    fn percentiles_50_95_99(&self) -> (u64, u64, u64) {
        if self.count == 0 {
            return (0, 0, 0);
        }
        let lo = Self::bucket_index(self.min_val);
        let hi = Self::bucket_index(self.max_val);
        if lo == hi {
            let v = Self::bucket_value(lo).clamp(self.min_val, self.max_val);
            return (v, v, v);
        }
        let cf = self.count as f64;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let t50 = (cf * 0.50).ceil().max(1.0) as u64;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let t95 = (cf * 0.95).ceil().max(1.0) as u64;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let t99 = (cf * 0.99).ceil().max(1.0) as u64;

        let rem50 = self.count.saturating_sub(t50);
        let rem95 = self.count.saturating_sub(t95);
        let rem99 = self.count.saturating_sub(t99);

        let mut p50 = self.min_val;
        let mut p95 = self.max_val;
        let mut p99 = self.max_val;
        let mut got99 = t99 >= self.count;
        let mut got95 = t95 >= self.count;
        let got50 = t50 >= self.count;
        if got50 {
            p50 = self.max_val;
        }
        if got50 && got95 && got99 {
            return (p50, p95, p99);
        }

        let mut acc = 0u64;
        let mut i = hi;
        loop {
            acc += self.buckets[i];
            if !got99 && acc > rem99 {
                p99 = Self::bucket_value(i).clamp(self.min_val, self.max_val);
                got99 = true;
            }
            if !got95 && acc > rem95 {
                p95 = Self::bucket_value(i).clamp(self.min_val, self.max_val);
                got95 = true;
            }
            if !got50 && acc > rem50 {
                p50 = Self::bucket_value(i).clamp(self.min_val, self.max_val);
                break;
            }
            if i == lo {
                break;
            }
            i -= 1;
        }
        (p50, p95, p99)
    }

    #[inline]
    #[must_use]
    pub fn p50(&self) -> u64 {
        self.percentile(0.50)
    }

    #[inline]
    #[must_use]
    pub fn p95(&self) -> u64 {
        self.percentile(0.95)
    }

    #[inline]
    #[must_use]
    pub fn p99(&self) -> u64 {
        self.percentile(0.99)
    }

    /// Branchless log-linear bucket index, clamped to `0..TOTAL_BUCKETS`.
    #[inline]
    const fn bucket_index(val: u64) -> usize {
        // For val < 32, (val | 16).leading_zeros() == 59 => shift == 0 => idx == val.
        // For val >= 32, shift == msb - 4 >= 1, (val >> shift) is in 16..=31 =>
        // idx == (shift + 1) * 16 + sub. Values >= 2^35 clamp cleanly to TOTAL_BUCKETS - 1.
        let shift = 59u32 - (val | (SUB_BUCKETS as u64)).leading_zeros();
        #[allow(clippy::cast_possible_truncation)]
        let idx = ((val >> shift) as usize) + ((shift as usize) << SUB_BUCKET_BITS);
        if idx < TOTAL_BUCKETS {
            idx
        } else {
            TOTAL_BUCKETS - 1
        }
    }

    #[inline]
    const fn bucket_value(idx: usize) -> u64 {
        if idx < SUB_BUCKETS {
            return idx as u64;
        }
        let octave = (idx / SUB_BUCKETS) - 1;
        let sub = (idx % SUB_BUCKETS) as u64;
        let base = ((SUB_BUCKETS as u64) | sub) << octave;
        let step = 1u64 << octave;
        base.saturating_add(step / 2)
    }
}

/// Fixed-capacity rolling window of the most recent `N` samples (microseconds), 0 allocations.
#[derive(Debug, Clone)]
pub struct RollingWindow<const N: usize> {
    samples: [u64; N],
    cursor: usize,
    filled: usize,
    sum: u128,
}

impl<const N: usize> Default for RollingWindow<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> RollingWindow<N> {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            samples: [0; N],
            cursor: 0,
            filled: 0,
            sum: 0,
        }
    }

    /// Pushes a sample into the ring buffer in O(1) with 0 allocations.
    #[inline]
    pub fn push(&mut self, value_us: u64) {
        if N == 0 {
            return;
        }
        if self.filled == N {
            self.sum -= u128::from(self.samples[self.cursor]);
        } else {
            self.filled += 1;
        }
        self.samples[self.cursor] = value_us;
        self.sum += u128::from(value_us);
        self.cursor += 1;
        if self.cursor == N {
            self.cursor = 0;
        }
    }

    #[inline]
    #[must_use]
    pub const fn len(&self) -> usize {
        self.filled
    }

    #[inline]
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.filled == 0
    }

    #[must_use]
    pub fn mean_us(&self) -> f64 {
        if self.filled == 0 {
            return 0.0;
        }
        (self.sum as f64) / (self.filled as f64)
    }

    #[must_use]
    pub fn max_us(&self) -> u64 {
        let mut m = 0u64;
        for &v in &self.samples[..self.filled] {
            if v > m {
                m = v;
            }
        }
        m
    }
}

/// Optional allocation counter hook supplied by the host binary's counting allocator.
pub type AllocStatsHook = fn() -> AllocCounters;

/// Snapshot returned by an optional global allocator hook.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AllocCounters {
    pub total_allocs: u64,
    pub total_bytes: u64,
}

/// Event counters tracked alongside latency histograms.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PerfCounters {
    pub dropped_frames: u64,
    pub repaints: u64,
    pub frames_presented: u64,
    pub seeks_completed: u64,
    pub keystrokes_presented: u64,
}

/// Tracks start-to-present latency (e.g. keystroke→present or seek→present) with 0 allocations.
#[derive(Debug, Clone, Default)]
pub struct LatencyTracker {
    pending_start_ns: Option<u64>,
    pub histogram: HdrHistogram,
}

impl LatencyTracker {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            pending_start_ns: None,
            histogram: HdrHistogram::new(),
        }
    }

    /// Marks the beginning of an input/seek event at `now_ns`.
    #[inline]
    pub fn begin(&mut self, now_ns: u64) {
        if self.pending_start_ns.is_none() {
            self.pending_start_ns = Some(now_ns);
        }
    }

    /// Completes the pending latency measurement at `present_ns` and records elapsed µs.
    #[inline]
    pub fn complete(&mut self, present_ns: u64) -> Option<u64> {
        let start = self.pending_start_ns.take()?;
        let elapsed_us = present_ns.saturating_sub(start) / 1_000;
        self.histogram.record(elapsed_us);
        Some(elapsed_us)
    }
}

/// Idle-state detector for pausing background repaint/telemetry work when the user is inactive.
#[derive(Debug, Clone, Copy)]
pub struct IdleDetector {
    threshold_ns: u64,
    last_activity_ns: u64,
}

impl IdleDetector {
    #[must_use]
    pub const fn new(threshold_ms: u64) -> Self {
        Self {
            threshold_ns: threshold_ms.saturating_mul(1_000_000),
            last_activity_ns: 0,
        }
    }

    #[inline]
    pub fn record_activity(&mut self, now_ns: u64) {
        self.last_activity_ns = now_ns;
    }

    #[inline]
    #[must_use]
    pub const fn is_idle(&self, now_ns: u64) -> bool {
        now_ns.saturating_sub(self.last_activity_ns) >= self.threshold_ns
    }

    #[inline]
    #[must_use]
    pub const fn idle_ms(&self, now_ns: u64) -> u64 {
        now_ns.saturating_sub(self.last_activity_ns) / 1_000_000
    }
}

/// Top-level telemetry hub for `--bench-ui` and the in-app performance overlay.
#[derive(Debug, Clone)]
pub struct PerfMetrics {
    pub frame_time: HdrHistogram,
    pub frame_window: RollingWindow<120>,
    pub keystroke_to_present: LatencyTracker,
    pub seek_latency: LatencyTracker,
    pub counters: PerfCounters,
    pub idle: IdleDetector,
    alloc_hook: Option<AllocStatsHook>,
    baseline_allocs: AllocCounters,
}

impl Default for PerfMetrics {
    fn default() -> Self {
        Self::new(5_000)
    }
}

impl PerfMetrics {
    /// Creates a new metrics hub with `idle_threshold_ms` idle detection threshold.
    #[must_use]
    pub const fn new(idle_threshold_ms: u64) -> Self {
        Self {
            frame_time: HdrHistogram::new(),
            frame_window: RollingWindow::new(),
            keystroke_to_present: LatencyTracker::new(),
            seek_latency: LatencyTracker::new(),
            counters: PerfCounters {
                dropped_frames: 0,
                repaints: 0,
                frames_presented: 0,
                seeks_completed: 0,
                keystrokes_presented: 0,
            },
            idle: IdleDetector::new(idle_threshold_ms),
            alloc_hook: None,
            baseline_allocs: AllocCounters {
                total_allocs: 0,
                total_bytes: 0,
            },
        }
    }

    /// Attaches an optional counting-allocator hook and captures the current baseline.
    pub fn set_alloc_hook(&mut self, hook: AllocStatsHook) {
        self.baseline_allocs = hook();
        self.alloc_hook = Some(hook);
    }

    /// Returns allocation counts since [`Self::set_alloc_hook`] was installed.
    #[must_use]
    pub fn alloc_delta(&self) -> AllocCounters {
        let Some(hook) = self.alloc_hook else {
            return AllocCounters::default();
        };
        let cur = hook();
        AllocCounters {
            total_allocs: cur
                .total_allocs
                .saturating_sub(self.baseline_allocs.total_allocs),
            total_bytes: cur
                .total_bytes
                .saturating_sub(self.baseline_allocs.total_bytes),
        }
    }

    /// Records one completed UI/video frame duration in microseconds (0 allocations).
    #[inline]
    pub fn record_frame_us(&mut self, frame_us: u64, now_ns: u64) {
        self.frame_time.record(frame_us);
        self.frame_window.push(frame_us);
        self.counters.frames_presented += 1;
        if self.keystroke_to_present.complete(now_ns).is_some() {
            self.counters.keystrokes_presented += 1;
        }
        if self.seek_latency.complete(now_ns).is_some() {
            self.counters.seeks_completed += 1;
        }
    }

    /// Formats a human-readable ASCII summary table into `out` (for `--bench-ui` & overlay).
    pub fn format_text_table(&self, out: &mut String) {
        out.clear();
        let allocs = self.alloc_delta();
        let _ = writeln!(
            out,
            "{:<22} {:>8} {:>10} {:>10} {:>10} {:>10}",
            "Metric", "Count", "p50 (us)", "p95 (us)", "p99 (us)", "Worst (us)"
        );
        for (name, h) in [
            ("frame_time", &self.frame_time),
            ("keystroke_to_present", &self.keystroke_to_present.histogram),
            ("seek_latency", &self.seek_latency.histogram),
        ] {
            let (p50, p95, p99) = h.percentiles_50_95_99();
            let _ = writeln!(
                out,
                "{:<22} {:>8} {:>10} {:>10} {:>10} {:>10}",
                name,
                h.count(),
                p50,
                p95,
                p99,
                h.worst()
            );
        }
        let _ = writeln!(
            out,
            "counters: frames={} repaints={} dropped={} allocs={} alloc_bytes={} rolling_avg_us={:.1}",
            self.counters.frames_presented,
            self.counters.repaints,
            self.counters.dropped_frames,
            allocs.total_allocs,
            allocs.total_bytes,
            self.frame_window.mean_us()
        );
    }

    /// Formats a compact JSON report into `out` (zero external serde dependency).
    pub fn format_json(&self, out: &mut String) {
        #[inline]
        fn push_hist(out: &mut String, h: &HdrHistogram) {
            let (p50, p95, p99) = h.percentiles_50_95_99();
            out.push_str("{\"count\":");
            push_u64(out, h.count());
            out.push_str(",\"p50_us\":");
            push_u64(out, p50);
            out.push_str(",\"p95_us\":");
            push_u64(out, p95);
            out.push_str(",\"p99_us\":");
            push_u64(out, p99);
            out.push_str(",\"worst_us\":");
            push_u64(out, h.worst());
            out.push('}');
        }

        out.clear();
        let allocs = self.alloc_delta();
        out.push_str("{\"frame_time\":");
        push_hist(out, &self.frame_time);
        out.push_str(",\"keystroke_to_present\":");
        push_hist(out, &self.keystroke_to_present.histogram);
        out.push_str(",\"seek_latency\":");
        push_hist(out, &self.seek_latency.histogram);
        out.push_str(",\"counters\":{\"frames\":");
        push_u64(out, self.counters.frames_presented);
        out.push_str(",\"repaints\":");
        push_u64(out, self.counters.repaints);
        out.push_str(",\"dropped\":");
        push_u64(out, self.counters.dropped_frames);
        out.push_str(",\"allocs\":");
        push_u64(out, allocs.total_allocs);
        out.push_str(",\"alloc_bytes\":");
        push_u64(out, allocs.total_bytes);
        out.push_str("},\"rolling_window\":{\"len\":");
        push_u64(out, self.frame_window.len() as u64);
        out.push_str(",\"mean_us\":");
        push_f64_fixed_2(out, self.frame_window.mean_us());
        out.push_str(",\"max_us\":");
        push_u64(out, self.frame_window.max_us());
        out.push_str("}}");
    }
}

/// Per-scenario benchmark summary row with optional ceiling gating (`ci/bench-ceilings.json`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScenarioResult {
    pub name: String,
    pub samples: u64,
    pub p50_us: u64,
    pub p95_us: u64,
    pub worst_us: u64,
    pub allocations: u64,
    pub ceiling_p95_us: Option<u64>,
    pub passed: bool,
}

fn skip_ws(b: &[u8], i: &mut usize) {
    while *i < b.len() && b[*i].is_ascii_whitespace() {
        *i += 1;
    }
}

fn parse_hex4(b: &[u8], start: usize) -> Option<u32> {
    let slice = b.get(start..start + 4)?;
    let mut val = 0u32;
    for &byte in slice {
        let digit = match byte {
            b'0'..=b'9' => u32::from(byte - b'0'),
            b'a'..=b'f' => u32::from(byte - b'a' + 10),
            b'A'..=b'F' => u32::from(byte - b'A' + 10),
            _ => return None,
        };
        val = (val << 4) | digit;
    }
    Some(val)
}

fn parse_json_unicode_escape(b: &[u8], i: &mut usize) -> Option<char> {
    // On entry `b[*i] == b'u'`; consume the 4 hex digits and optional low surrogate.
    let u1 = parse_hex4(b, *i + 1)?;
    *i += 4;
    if (0xD800..=0xDBFF).contains(&u1) {
        if b.get(*i + 1..*i + 3) != Some(b"\\u") {
            return None;
        }
        let u2 = parse_hex4(b, *i + 3)?;
        if !(0xDC00..=0xDFFF).contains(&u2) {
            return None;
        }
        *i += 6;
        let cp = 0x10000 + (((u1 - 0xD800) << 10) | (u2 - 0xDC00));
        return char::from_u32(cp);
    }
    if (0xDC00..=0xDFFF).contains(&u1) {
        return None;
    }
    char::from_u32(u1)
}

fn is_valid_json_number(token: &str) -> bool {
    let b = token.as_bytes();
    let mut idx = 0usize;
    if b.get(idx) == Some(&b'-') {
        idx += 1;
    }
    match b.get(idx) {
        Some(b'0') => idx += 1,
        Some(b'1'..=b'9') => {
            idx += 1;
            while matches!(b.get(idx), Some(b'0'..=b'9')) {
                idx += 1;
            }
        }
        _ => return false,
    }
    if b.get(idx) == Some(&b'.') {
        idx += 1;
        if !matches!(b.get(idx), Some(b'0'..=b'9')) {
            return false;
        }
        while matches!(b.get(idx), Some(b'0'..=b'9')) {
            idx += 1;
        }
    }
    if matches!(b.get(idx), Some(b'e' | b'E')) {
        idx += 1;
        if matches!(b.get(idx), Some(b'+' | b'-')) {
            idx += 1;
        }
        if !matches!(b.get(idx), Some(b'0'..=b'9')) {
            return false;
        }
        while matches!(b.get(idx), Some(b'0'..=b'9')) {
            idx += 1;
        }
    }
    idx == b.len()
}

fn parse_json_string(b: &[u8], i: &mut usize) -> Option<String> {
    if *i >= b.len() || b[*i] != b'"' {
        return None;
    }
    *i += 1;
    let mut seg_start = *i;
    let mut out = String::new();
    let mut has_escape = false;
    while *i < b.len() {
        match b[*i] {
            b'"' => {
                let tail = std::str::from_utf8(&b[seg_start..*i]).ok()?;
                let res = if has_escape {
                    out.push_str(tail);
                    out
                } else {
                    tail.to_owned()
                };
                *i += 1;
                return Some(res);
            }
            b'\\' => {
                out.push_str(std::str::from_utf8(&b[seg_start..*i]).ok()?);
                has_escape = true;
                *i += 1;
                if *i >= b.len() {
                    return None;
                }
                match b[*i] {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let ch = parse_json_unicode_escape(b, i)?;
                        out.push(ch);
                        seg_start = *i + 1;
                    }
                    _ => return None,
                }
                *i += 1;
                if *i < b.len() && b[*i - 1] != b'u' {
                    seg_start = *i;
                }
            }
            byte if byte < 0x20 => return None,
            _ => {
                *i += 1;
            }
        }
    }
    None
}

fn skip_nested_json_value(b: &[u8], i: &mut usize) -> Result<(), String> {
    let mut depth = 0usize;
    let mut in_str = false;
    while *i < b.len() {
        let ch = b[*i];
        if in_str {
            if ch == b'\\' {
                if *i + 1 >= b.len() {
                    return Err("unterminated escape in nested JSON string".to_owned());
                }
                *i += 2;
                continue;
            }
            if ch == b'"' {
                in_str = false;
            }
            *i += 1;
            continue;
        }
        match ch {
            b'"' => {
                in_str = true;
                *i += 1;
            }
            b'{' | b'[' => {
                depth += 1;
                *i += 1;
            }
            b'}' | b']' => {
                *i += 1;
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Ok(());
                }
            }
            _ => *i += 1,
        }
    }
    Err("unterminated nested JSON value".to_owned())
}

/// Parses a top-level flat JSON object `{ "scenario": ceiling_us, ... }` without leaking keys
/// from nested objects (such as `_meta` or `benchmarks`), returning a descriptive error on I/O
/// or syntax failure.
///
/// # Errors
/// Returns an error string if the file cannot be read or is not a JSON object.
pub fn try_load_ceilings_json(path: &Path) -> Result<BTreeMap<String, u64>, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("failed to read ceilings file {}: {e}", path.display()))?;
    parse_flat_ceilings_json(&raw)
}

/// Parses a flat JSON object string `{ "scenario": ceiling_us, ... }` while skipping nested objects/arrays.
///
/// # Errors
/// Returns a descriptive error when the input is not a syntactically valid top-level JSON object.
pub fn parse_flat_ceilings_json(raw: &str) -> Result<BTreeMap<String, u64>, String> {
    let clean = raw.strip_prefix('\u{FEFF}').unwrap_or(raw);
    let b = clean.as_bytes();
    let mut i = 0usize;
    skip_ws(b, &mut i);
    if i >= b.len() || b[i] != b'{' {
        return Err("expected top-level JSON object `{...}`".to_owned());
    }
    i += 1;

    let mut map = BTreeMap::new();
    let mut expect_comma = false;
    loop {
        skip_ws(b, &mut i);
        if i >= b.len() {
            return Err("unterminated JSON object".to_owned());
        }
        if b[i] == b'}' {
            i += 1;
            break;
        }
        if expect_comma {
            if b[i] != b',' {
                return Err(format!("expected `,` or `}}` at byte {i}"));
            }
            i += 1;
            skip_ws(b, &mut i);
            if i >= b.len() {
                return Err("unterminated JSON object after `,`".to_owned());
            }
            if b[i] == b'}' {
                return Err(format!("trailing comma in JSON object at byte {i}"));
            }
        } else if b[i] == b',' {
            return Err(format!(
                "unexpected comma before first JSON key at byte {i}"
            ));
        }

        let Some(key) = parse_json_string(b, &mut i) else {
            return Err(format!("expected JSON string key at byte {i}"));
        };
        skip_ws(b, &mut i);
        if i >= b.len() || b[i] != b':' {
            return Err(format!("expected `:` after key `{key}`"));
        }
        i += 1;
        skip_ws(b, &mut i);
        if i >= b.len() {
            return Err(format!("missing value for key `{key}`"));
        }
        match b[i] {
            b'{' | b'[' => {
                // Skip nested objects/arrays cleanly so their inner keys never pollute the map.
                skip_nested_json_value(b, &mut i)?;
            }
            b'"' => {
                let Some(s) = parse_json_string(b, &mut i) else {
                    return Err(format!("unterminated JSON string value for key `{key}`"));
                };
                if !key.is_empty()
                    && let Ok(us) = s.trim().parse::<u64>()
                {
                    map.insert(key, us);
                }
            }
            _ => {
                let start = i;
                while i < b.len() && !matches!(b[i], b',' | b'}' | b' ' | b'\t' | b'\r' | b'\n') {
                    i += 1;
                }
                if start == i {
                    return Err(format!("missing value for key `{key}` at byte {i}"));
                }
                let token = std::str::from_utf8(&b[start..i])
                    .map_err(|_| format!("invalid UTF-8 scalar for key `{key}`"))?;
                if !key.is_empty()
                    && let Ok(us) = token.parse::<u64>()
                {
                    map.insert(key, us);
                } else if !matches!(token, "true" | "false" | "null")
                    && !is_valid_json_number(token)
                {
                    return Err(format!("invalid JSON value `{token}` for key `{key}`"));
                }
            }
        }
        expect_comma = true;
    }
    skip_ws(b, &mut i);
    if i < b.len() {
        return Err(format!("unexpected trailing content at byte {i}"));
    }
    Ok(map)
}

/// Parses a flat JSON object `{ "scenario": ceiling_us, ... }` from `path` if it exists (zero
/// external deps, never panics). Nested objects are skipped without leaking inner keys.
///
/// Prefer [`try_load_ceilings_json`] when callers should report missing/corrupt files.
#[must_use]
pub fn load_ceilings_json(path: &Path) -> BTreeMap<String, u64> {
    try_load_ceilings_json(path).unwrap_or_default()
}

/// Formats benchmark scenario results into an aligned text table for stdout/CI logs.
#[must_use]
pub fn format_scenario_table(results: &[ScenarioResult]) -> String {
    let mut out = String::with_capacity(results.len() * 96 + 128);
    let _ = writeln!(
        out,
        "{:<20} {:>8} {:>10} {:>10} {:>10} {:>8} {:>12} {:>6}",
        "Scenario",
        "Samples",
        "p50 (us)",
        "p95 (us)",
        "Worst (us)",
        "Allocs",
        "Ceiling (us)",
        "Status"
    );
    for r in results {
        let status = if r.passed { "PASS" } else { "FAIL" };
        match r.ceiling_p95_us {
            Some(c) => {
                let _ = writeln!(
                    out,
                    "{:<20} {:>8} {:>10} {:>10} {:>10} {:>8} {:>12} {:>6}",
                    r.name, r.samples, r.p50_us, r.p95_us, r.worst_us, r.allocations, c, status
                );
            }
            None => {
                let _ = writeln!(
                    out,
                    "{:<20} {:>8} {:>10} {:>10} {:>10} {:>8} {:>12} {:>6}",
                    r.name, r.samples, r.p50_us, r.p95_us, r.worst_us, r.allocations, "-", status
                );
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_alloc_hook() -> AllocCounters {
        AllocCounters {
            total_allocs: 42,
            total_bytes: 1024,
        }
    }

    #[test]
    fn histogram_percentiles_trackers_idle_and_exporters() {
        let mut pm = PerfMetrics::new(1_000);
        pm.set_alloc_hook(fake_alloc_hook);

        for i in 1..=1000u64 {
            pm.record_frame_us(i * 10, i * 16_000_000);
        }
        assert_eq!(pm.frame_time.count(), 1000);
        assert_eq!(pm.frame_time.worst(), 10_000);
        let p50 = pm.frame_time.p50();
        let p95 = pm.frame_time.p95();
        let p99 = pm.frame_time.p99();
        assert!((4500..=5500).contains(&p50), "p50={p50}");
        assert!((9000..=10_000).contains(&p95), "p95={p95}");
        assert!((9500..=10_000).contains(&p99), "p99={p99}");
        assert_eq!(pm.frame_time.percentiles_50_95_99(), (p50, p95, p99));

        pm.keystroke_to_present.begin(100_000_000);
        pm.seek_latency.begin(100_000_000);
        pm.record_frame_us(8_000, 104_500_000);
        assert_eq!(pm.counters.keystrokes_presented, 1);
        assert_eq!(pm.counters.seeks_completed, 1);

        pm.idle.record_activity(1_000_000_000);
        assert!(!pm.idle.is_idle(1_500_000_000));
        assert!(pm.idle.is_idle(2_500_000_000));

        let mut table = String::new();
        pm.format_text_table(&mut table);
        assert!(table.contains("frame_time"));
        assert!(table.contains("keystroke_to_present"));

        let mut json = String::new();
        pm.format_json(&mut json);
        let allocs = pm.alloc_delta();
        let expected_json = format!(
            concat!(
                "{{\"frame_time\":{{\"count\":{},\"p50_us\":{},\"p95_us\":{},\"p99_us\":{},\"worst_us\":{}}},",
                "\"keystroke_to_present\":{{\"count\":{},\"p50_us\":{},\"p95_us\":{},\"p99_us\":{},\"worst_us\":{}}},",
                "\"seek_latency\":{{\"count\":{},\"p50_us\":{},\"p95_us\":{},\"p99_us\":{},\"worst_us\":{}}},",
                "\"counters\":{{\"frames\":{},\"repaints\":{},\"dropped\":{},\"allocs\":{},\"alloc_bytes\":{}}},",
                "\"rolling_window\":{{\"len\":{},\"mean_us\":{:.2},\"max_us\":{}}}}}"
            ),
            pm.frame_time.count(),
            pm.frame_time.p50(),
            pm.frame_time.p95(),
            pm.frame_time.p99(),
            pm.frame_time.worst(),
            pm.keystroke_to_present.histogram.count(),
            pm.keystroke_to_present.histogram.p50(),
            pm.keystroke_to_present.histogram.p95(),
            pm.keystroke_to_present.histogram.p99(),
            pm.keystroke_to_present.histogram.worst(),
            pm.seek_latency.histogram.count(),
            pm.seek_latency.histogram.p50(),
            pm.seek_latency.histogram.p95(),
            pm.seek_latency.histogram.p99(),
            pm.seek_latency.histogram.worst(),
            pm.counters.frames_presented,
            pm.counters.repaints,
            pm.counters.dropped_frames,
            allocs.total_allocs,
            allocs.total_bytes,
            pm.frame_window.len(),
            pm.frame_window.mean_us(),
            pm.frame_window.max_us(),
        );
        assert_eq!(json, expected_json);
    }

    #[test]
    fn histogram_huge_value_clamps_to_top_bucket_and_nan_p0_bounds() {
        // Regression: values >= 2^35 must clamp to the highest bucket (TOTAL_BUCKETS - 1),
        // not wrap sub-buckets modulo 16.
        assert_eq!(HdrHistogram::bucket_index(1u64 << 35), TOTAL_BUCKETS - 1);
        assert_eq!(HdrHistogram::bucket_index(u64::MAX), TOTAL_BUCKETS - 1);
        for v in 0..1024u64 {
            let idx = HdrHistogram::bucket_index(v);
            assert!(idx < TOTAL_BUCKETS);
            if v < 32 {
                assert_eq!(idx, usize::try_from(v).expect("v"));
            }
        }

        // Regression: NaN and q=0.0 return min(), and percentiles stay within [min(), worst()].
        let mut h = HdrHistogram::new();
        h.record(1087);
        assert_eq!(h.percentile(f64::NAN), 1087);
        assert_eq!(h.percentile(0.0), 1087);
        assert_eq!(h.p50(), 1087);
        assert_eq!(h.p99(), 1087);
        assert_eq!(h.percentile(1.0), 1087);
        assert_eq!(h.percentiles_50_95_99(), (1087, 1087, 1087));

        // Regression: backward scan matches forward scan across all quantiles.
        let mut h2 = HdrHistogram::new();
        for i in 1..=10_000u64 {
            h2.record((i * 17) % 33_000);
        }
        let mut prev = 0u64;
        for step in 0..=100 {
            let q = f64::from(step) / 100.0;
            let val = h2.percentile(q);
            assert!(val >= prev, "non-monotonic at q={q}: {val} < {prev}");
            assert!(val >= h2.min() && val <= h2.worst());
            prev = val;
        }
        assert_eq!(h2.percentiles_50_95_99(), (h2.p50(), h2.p95(), h2.p99()));
    }

    #[test]
    fn flat_ceilings_json_ignores_nested_objects_and_reports_errors() {
        let json = "\u{FEFF}{\r\n\
            \"_meta\": { \"calibration_runs\": 3, \"note\": \"a, b: {c}\" },\r\n\
            \"find_replace_all\": 500000,\r\n\
            \"benchmarks\": { \"foo\": { \"ci_max_ns\": 999 } },\r\n\
            \"scrub_audio\": 50000,\r\n\
            \"path\\\\Tiếng Việt\": 12345\r\n\
        }";
        let map = parse_flat_ceilings_json(json).expect("parse");
        assert_eq!(map.len(), 3);
        assert_eq!(map.get("find_replace_all"), Some(&500_000));
        assert_eq!(map.get("scrub_audio"), Some(&50_000));
        // Regression: UTF-8 characters following an escape sequence must not be corrupted.
        assert_eq!(map.get("path\\Tiếng Việt"), Some(&12_345));
        assert!(!map.contains_key("calibration_runs"));
        assert!(!map.contains_key("ci_max_ns"));

        assert!(parse_flat_ceilings_json("not json").is_err());
        // Regression: trailing garbage, unterminated nested values, and unterminated strings error.
        assert!(parse_flat_ceilings_json(r#"{"a": 1} trailing"#).is_err());
        assert!(parse_flat_ceilings_json(r#"{"nested": {"a": 1}"#).is_err());
        assert!(parse_flat_ceilings_json(r#"{"a": "unterminated}"#).is_err());

        // Regression (I-18): \uXXXX, surrogate pairs, \b/\f, missing commas, empty/invalid scalars.
        let esc = parse_flat_ceilings_json(
            r#"{"\u0041\b\f": 77, "\uD83D\uDE00": 88, "f": 1.5, "flag": null}"#,
        )
        .expect("unicode escapes and valid scalars");
        assert_eq!(esc.get("A\u{0008}\u{000C}"), Some(&77));
        assert_eq!(esc.get("😀"), Some(&88));
        assert_eq!(esc.len(), 2);

        assert!(parse_flat_ceilings_json(r#"{"a":1 "b":2}"#).is_err());
        assert!(parse_flat_ceilings_json(r#"{"a":,}"#).is_err());
        assert!(parse_flat_ceilings_json(r#"{"a": 1,}"#).is_err());
        assert!(parse_flat_ceilings_json(r#"{"\x41": 1}"#).is_err());
        assert!(parse_flat_ceilings_json(r#"{"\uD800": 1}"#).is_err());
        assert!(parse_flat_ceilings_json("{\"a\n\": 1}").is_err());
    }
}
