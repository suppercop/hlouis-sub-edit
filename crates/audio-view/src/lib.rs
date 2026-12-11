//! Pure geometry, hit-testing, and per-frame layout builder for the Aegisub 3.5.1 audio display
//! (`src/audio_display.cpp` and `src/audio_box.cpp`).
//!
//! Produces flat, caller-reusable buffers of marker X coordinates, highlight rectangles, karaoke
//! syllable label boxes, colour roles, and waveform peak columns (via [`audio_peaks::WaveformPyramid`])
//! with zero per-frame heap allocations once warmed up.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use audio_peaks::{PeakBucket, WaveformPyramid};
use std::sync::atomic::{AtomicU64, Ordering};
use timing_controller::{TimeRangeMs, VideoPositionMarker};

/// Semantic colour roles for the audio display renderer (data only; themed by the UI).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ColorRole {
    SelectionFill,
    SelectionStartMarker,
    SelectionEndMarker,
    InactiveFill,
    InactiveBoundary,
    KeyframeLine,
    LineBoundary,
    PlayCursor,
    VideoCursor,
    VideoFrameArea,
    KaraokeBoundary,
    KaraokeLabelBg,
    KaraokeLabelActiveBg,
    WaveformPeak,
    WaveformRms,
    SecondSubMarker,
    SecondSubHandle,
}

/// Axis-aligned floating-point rectangle in audio-widget local pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RectF {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

impl RectF {
    /// Returns `true` if `(x, y)` lies inside `[x0, x1] × [y0, y1]`.
    #[inline]
    #[must_use]
    pub fn contains(self, x: f32, y: f32) -> bool {
        x >= self.x0 && x <= self.x1 && y >= self.y0 && y <= self.y1
    }
}

/// Vertical marker line to draw at `x` with a semantic [`ColorRole`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MarkerLine {
    pub x: f32,
    pub time_ms: i64,
    pub role: ColorRole,
}

/// Shaded time-span rectangle (selection, inactive line, or video frame-duration area).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpanRect {
    pub rect: RectF,
    pub role: ColorRole,
}

/// Layout rectangle for one karaoke syllable label box along the top/bottom karaoke strip.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SyllableLabelRect {
    pub index: usize,
    pub rect: RectF,
    pub role: ColorRole,
    pub visible: bool,
}

/// Hit-test outcome for pointer coordinates `(x, y)` inside the audio display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitTarget {
    StartMarker,
    EndMarker,
    SyllableBoundary(usize),
    SyllableLabel(usize),
    SelectionBody,
    Timeline,
    SecondSubStartHandle,
    SecondSubEndHandle,
}

/// Width in logical pixels of each Second Subtitle top-strip grab handle.
pub const SECOND_SUB_HANDLE_WIDTH_PX: f32 = 12.0;
/// Height in logical pixels of each Second Subtitle top-strip grab handle (`y0 = 0.0..12.0`).
pub const SECOND_SUB_HANDLE_HEIGHT_PX: f32 = 12.0;

/// Geometry for the optional Second Subtitle overlay (vertical marker X coordinates and top-strip
/// grab handle rectangles) in audio-widget local pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SecondSubOverlay {
    pub start_x: f32,
    pub end_x: f32,
    pub start_handle: RectF,
    pub end_handle: RectF,
}

/// Builds the Second Subtitle marker X coordinates and top-strip grab handle rectangles for the
/// current viewport.
///
/// Returns `None` when `karaoke_mode` is `true` or `range_ms` is `None`.
#[must_use]
pub fn build_second_sub_overlay(
    viewport: &AudioViewport,
    range_ms: Option<TimeRangeMs>,
    karaoke_mode: bool,
) -> Option<SecondSubOverlay> {
    if karaoke_mode {
        return None;
    }
    let r = range_ms?;
    let start_x = viewport.ms_to_x(r.start_ms);
    let end_x = viewport.ms_to_x(r.end_ms);
    let half_w = SECOND_SUB_HANDLE_WIDTH_PX * 0.5;
    Some(SecondSubOverlay {
        start_x,
        end_x,
        start_handle: RectF {
            x0: start_x - half_w,
            y0: 0.0,
            x1: start_x + half_w,
            y1: SECOND_SUB_HANDLE_HEIGHT_PX,
        },
        end_handle: RectF {
            x0: end_x - half_w,
            y0: 0.0,
            x1: end_x + half_w,
            y1: SECOND_SUB_HANDLE_HEIGHT_PX,
        },
    })
}

/// Hit-tests pointer coordinates `(x, y)` against the Second Subtitle top-strip grab handles.
///
/// When both handles overlap, the closest handle center wins (with `SecondSubStartHandle` winning
/// exact ties, matching [`AudioFrameLayout::hit_test`]).
/// Returns `None` when `karaoke_mode` is `true`, `overlay` is `None`, or `(x, y)` lies outside
/// both top-strip handle rectangles (preserving main timing clicks everywhere else).
#[must_use]
pub fn hit_test_second_sub_handles(
    x: f32,
    y: f32,
    overlay: Option<&SecondSubOverlay>,
    karaoke_mode: bool,
) -> Option<HitTarget> {
    if karaoke_mode || !x.is_finite() || !y.is_finite() {
        return None;
    }
    let ov = overlay?;
    let hit_start = ov.start_handle.contains(x, y);
    let hit_end = ov.end_handle.contains(x, y);
    match (hit_start, hit_end) {
        (true, true) => {
            if (x - ov.start_x).abs() <= (x - ov.end_x).abs() {
                Some(HitTarget::SecondSubStartHandle)
            } else {
                Some(HitTarget::SecondSubEndHandle)
            }
        }
        (true, false) => Some(HitTarget::SecondSubStartHandle),
        (false, true) => Some(HitTarget::SecondSubEndHandle),
        (false, false) => None,
    }
}

/// Minimum (`0.5 ms/px`) and maximum (`120.0 ms/px`) Aegisub horizontal zoom bounds.
pub const AEGISUB_MIN_MS_PER_PX: f64 = 0.5;
/// Maximum Aegisub horizontal zoom level (`120.0 ms/px`, widest timeline span).
pub const AEGISUB_MAX_MS_PER_PX: f64 = 120.0;

/// Converts `ms_per_px` (`0.5..=120.0`) to UI horizontal zoom (`24.0..=0.1`, default `10.0 -> 1.2`).
#[inline]
#[must_use]
#[allow(clippy::cast_possible_truncation)]
pub fn ms_per_px_to_h_zoom(ms_per_px: f64) -> f32 {
    if !ms_per_px.is_finite() || ms_per_px <= 0.0 {
        return 1.2;
    }
    (12.0 / ms_per_px.clamp(AEGISUB_MIN_MS_PER_PX, AEGISUB_MAX_MS_PER_PX)) as f32
}

/// Converts UI horizontal zoom (`0.1..=24.0`) back to `ms_per_px` (`120.0..=0.5`).
#[inline]
#[must_use]
pub fn h_zoom_to_ms_per_px(h_zoom: f32) -> f64 {
    if !h_zoom.is_finite() || h_zoom <= 0.0 {
        return 10.0;
    }
    if h_zoom <= 0.1 {
        return AEGISUB_MAX_MS_PER_PX;
    }
    if h_zoom >= 24.0 {
        return AEGISUB_MIN_MS_PER_PX;
    }
    (12.0 / f64::from(h_zoom)).clamp(AEGISUB_MIN_MS_PER_PX, AEGISUB_MAX_MS_PER_PX)
}

/// Aegisub-like horizontal zoom levels (`ms_per_pixel`, from zoomed-in to zoomed-out).
pub const AEGISUB_ZOOM_LEVELS_MS_PER_PX: &[f64] = &[
    0.5, 1.0, 2.0, 3.0, 5.0, 8.0, 10.0, 15.0, 20.0, 30.0, 50.0, 80.0, 120.0,
];

/// Viewport state for the audio timeline (mirrors `AudioDisplay` scroll/zoom state).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioViewport {
    /// Widget width in logical pixels.
    pub width_px: f32,
    /// Widget height in logical pixels.
    pub height_px: f32,
    /// Height reserved at the top for karaoke syllable labels (0 when not in karaoke mode).
    pub karaoke_strip_height_px: f32,
    /// Left edge timestamp in milliseconds (floating-point for smooth scrolling).
    pub scroll_ms: f64,
    /// Target left edge timestamp for smooth scrolling.
    pub target_scroll_ms: f64,
    /// Horizontal scale: milliseconds per logical pixel (`> 0.0`).
    pub ms_per_px: f64,
    /// Vertical waveform amplitude multiplier (`> 0.0`, default `1.0`).
    pub vertical_zoom: f32,
    /// Total audio duration in milliseconds.
    pub total_duration_ms: i64,
}

impl AudioViewport {
    /// Creates a default viewport (`10.0 ms/px`, `1.0x` vertical zoom).
    #[must_use]
    pub const fn new(width_px: f32, height_px: f32, total_duration_ms: i64) -> Self {
        Self {
            width_px,
            height_px,
            karaoke_strip_height_px: 0.0,
            scroll_ms: 0.0,
            target_scroll_ms: 0.0,
            ms_per_px: 10.0,
            vertical_zoom: 1.0,
            total_duration_ms,
        }
    }

    #[inline]
    fn safe_width_px(&self) -> f64 {
        if self.width_px.is_finite() {
            f64::from(self.width_px.max(0.0))
        } else {
            0.0
        }
    }

    #[inline]
    fn safe_ms_per_px(&self) -> f64 {
        if self.ms_per_px.is_finite() && self.ms_per_px > 0.0 {
            self.ms_per_px.max(1e-6)
        } else {
            10.0
        }
    }

    #[inline]
    #[must_use]
    pub fn safe_scroll_ms(&self) -> f64 {
        if self.scroll_ms.is_finite() {
            self.scroll_ms
        } else {
            0.0
        }
    }

    /// Sub-millisecond fractional offset of `scroll_ms` in `[0.0, 1.0)` milliseconds.
    #[inline]
    #[must_use]
    pub fn sub_ms_scroll_offset_ms(&self) -> f64 {
        let s = self.safe_scroll_ms();
        s - s.floor()
    }

    /// Sub-millisecond horizontal shift in CSS pixels (`(scroll_ms - floor(scroll_ms)) / ms_per_px`),
    /// preserving sub-millisecond alignment between spectrum textures and markers when zoomed in.
    #[inline]
    #[must_use]
    #[allow(clippy::cast_possible_truncation)]
    pub fn sub_ms_scroll_offset_px(&self) -> f32 {
        (self.sub_ms_scroll_offset_ms() / self.safe_ms_per_px()) as f32
    }

    /// Exact fractional right edge of the visible viewport in milliseconds (`f64`).
    #[inline]
    #[must_use]
    pub fn visible_end_ms_f64(&self) -> f64 {
        self.safe_scroll_ms() + self.safe_width_px() * self.safe_ms_per_px()
    }

    #[inline]
    #[allow(clippy::cast_precision_loss)]
    fn max_scroll_ms(&self) -> f64 {
        let total = (self.total_duration_ms.max(0)) as f64;
        (total - self.safe_width_px() * self.safe_ms_per_px()).max(0.0)
    }

    /// Visible time range `[start_ms, end_ms]` in milliseconds.
    #[inline]
    #[must_use]
    #[allow(clippy::cast_possible_truncation)]
    pub fn visible_range_ms(&self) -> TimeRangeMs {
        let start = self.safe_scroll_ms().floor() as i64;
        let span = (self.safe_width_px() * self.safe_ms_per_px()).ceil() as i64;
        TimeRangeMs {
            start_ms: start,
            end_ms: start.saturating_add(span.max(0)),
        }
    }

    /// Converts a timestamp in milliseconds to widget-local X pixel coordinate.
    #[inline]
    #[must_use]
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
    pub fn ms_to_x(&self, time_ms: i64) -> f32 {
        (((time_ms as f64) - self.safe_scroll_ms()) / self.safe_ms_per_px()) as f32
    }

    /// Converts a widget-local X pixel coordinate to milliseconds.
    #[inline]
    #[must_use]
    #[allow(clippy::cast_possible_truncation)]
    pub fn x_to_ms(&self, x: f32) -> i64 {
        let xf = if x.is_finite() { f64::from(x) } else { 0.0 };
        (self.safe_scroll_ms() + xf * self.safe_ms_per_px()).round() as i64
    }

    /// Updates `ms_per_px` within Aegisub's `0.5..=120.0 ms/px` range while keeping the
    /// timestamp under pixel offset `anchor_x` fixed.
    pub fn set_ms_per_px_anchored(&mut self, next_ms_per_px: f64, anchor_x: f32) {
        if !next_ms_per_px.is_finite() {
            return;
        }
        let ax = if anchor_x.is_finite() {
            f64::from(anchor_x)
        } else {
            0.0
        };
        let anchor_ms = self.safe_scroll_ms() + ax * self.safe_ms_per_px();
        self.ms_per_px = next_ms_per_px.clamp(AEGISUB_MIN_MS_PER_PX, AEGISUB_MAX_MS_PER_PX);
        let max_scroll = self.max_scroll_ms();
        self.scroll_ms = (anchor_ms - ax * self.ms_per_px).clamp(0.0, max_scroll);
        self.target_scroll_ms = self.scroll_ms;
    }

    /// Sets horizontal zoom by index into [`AEGISUB_ZOOM_LEVELS_MS_PER_PX`], keeping `anchor_x`
    /// anchored to the same timestamp.
    pub fn set_zoom_level(&mut self, level_idx: usize, anchor_x: f32) {
        let idx = level_idx.min(AEGISUB_ZOOM_LEVELS_MS_PER_PX.len() - 1);
        self.set_ms_per_px_anchored(AEGISUB_ZOOM_LEVELS_MS_PER_PX[idx], anchor_x);
    }

    /// Multiplies `ms_per_px` by `factor` (e.g. `0.8` to zoom in, `1.25` to zoom out) within
    /// `0.5..=120.0 ms/px`, keeping `anchor_x` anchored to the same timestamp.
    pub fn zoom_anchored_by_factor(&mut self, factor: f64, anchor_x: f32) {
        if !factor.is_finite() || factor <= 0.0 {
            return;
        }
        let next = self.safe_ms_per_px() * factor;
        self.set_ms_per_px_anchored(next, anchor_x);
    }

    /// Sets `ms_per_px` from a UI horizontal zoom slider value (`0.1..=24.0`), keeping `anchor_x`
    /// fixed and enforcing `0.5..=120.0 ms/px`.
    pub fn set_h_zoom_anchored(&mut self, h_zoom: f32, anchor_x: f32) {
        self.set_ms_per_px_anchored(h_zoom_to_ms_per_px(h_zoom), anchor_x);
    }

    /// Clamps `ms_per_px` and scroll offsets into valid `0.5..=120.0 ms/px` timeline bounds.
    pub fn clamp_zoom(&mut self) {
        self.ms_per_px = self
            .safe_ms_per_px()
            .clamp(AEGISUB_MIN_MS_PER_PX, AEGISUB_MAX_MS_PER_PX);
        let max_scroll = self.max_scroll_ms();
        self.scroll_ms = self.safe_scroll_ms().clamp(0.0, max_scroll);
        self.target_scroll_ms = if self.target_scroll_ms.is_finite() {
            self.target_scroll_ms.clamp(0.0, max_scroll)
        } else {
            self.scroll_ms
        };
    }

    /// Sets smooth scroll target (clamped to valid audio range).
    pub fn scroll_to_ms(&mut self, target_ms: f64, immediate: bool) {
        if !target_ms.is_finite() {
            return;
        }
        let max_scroll = self.max_scroll_ms();
        let clamped = target_ms.clamp(0.0, max_scroll);
        self.target_scroll_ms = clamped;
        if immediate {
            self.scroll_ms = clamped;
        }
    }

    /// Advances smooth scroll interpolation by `dt_sec`. Returns `true` if still animating.
    pub fn step_smooth_scroll(&mut self, dt_sec: f64) -> bool {
        if !self.target_scroll_ms.is_finite() {
            self.target_scroll_ms = 0.0;
        }
        if !self.scroll_ms.is_finite() {
            self.scroll_ms = self.target_scroll_ms;
            return false;
        }
        if !dt_sec.is_finite() {
            return false;
        }
        let diff = self.target_scroll_ms - self.scroll_ms;
        if diff.abs() < 0.25 {
            self.scroll_ms = self.target_scroll_ms;
            return false;
        }
        let alpha = 1.0 - (-18.0 * dt_sec.clamp(0.0, 0.1)).exp();
        self.scroll_ms += diff * alpha;
        true
    }

    /// Auto-scroll rule for playback cursor: pages forward when playhead crosses the right 85%
    /// margin (matching Aegisub `AudioDisplay::UpdatePosition`).
    #[allow(clippy::cast_precision_loss)]
    pub fn auto_scroll_for_play_cursor(&mut self, play_ms: i64) {
        let vis_span = self.safe_width_px() * self.safe_ms_per_px();
        let scroll = self.safe_scroll_ms();
        let play_f = play_ms as f64;
        if play_f < scroll || play_f > scroll + vis_span * 0.85 {
            self.scroll_to_ms(play_f - vis_span * 0.15, false);
        }
    }

    /// Auto-scroll rule when selecting a line: centers or aligns selection start with 15% left
    /// margin if it falls outside the visible viewport.
    #[allow(clippy::cast_precision_loss)]
    pub fn auto_scroll_for_selection(&mut self, sel: TimeRangeMs) {
        let vis_span = self.safe_width_px() * self.safe_ms_per_px();
        let scroll = self.safe_scroll_ms();
        let (s, e) = if sel.start_ms <= sel.end_ms {
            (sel.start_ms as f64, sel.end_ms as f64)
        } else {
            (sel.end_ms as f64, sel.start_ms as f64)
        };
        let fits_or_start_vis = if e - s > vis_span {
            s >= scroll && s <= scroll + vis_span * 0.85
        } else {
            s >= scroll && e <= scroll + vis_span
        };
        if !fits_or_start_vis {
            self.scroll_to_ms(s - vis_span * 0.15, false);
        }
    }
}

static NEXT_MARKER_GENERATION: AtomicU64 = AtomicU64::new(1);

#[inline]
fn alloc_marker_generation() -> u64 {
    NEXT_MARKER_GENERATION.fetch_add(1, Ordering::Relaxed)
}

/// Pre-indexed sorted timeline markers (rebuilt only when script/keyframes change).
#[derive(Debug, Clone)]
pub struct TimelineMarkerIndex {
    /// Sorted keyframe timestamps in ms.
    pub keyframes_ms: Vec<i64>,
    /// Sorted unique line-boundary timestamps in ms (start & end of all lines).
    pub line_boundaries_ms: Vec<i64>,
    generation: u64,
}

impl Default for TimelineMarkerIndex {
    fn default() -> Self {
        Self {
            keyframes_ms: Vec::new(),
            line_boundaries_ms: Vec::new(),
            generation: alloc_marker_generation(),
        }
    }
}

/// Returns `true` if `slice` is already strictly ascending (`slice[i] < slice[i + 1]`).
///
/// Uses fixed 8-element chunks without inner early exits so LLVM auto-vectorizes the scan
/// (`pcmpgtq` on x86-64-v2 / unrolled branchless compares on baseline SSE2).
#[inline]
fn is_strictly_ascending_i64(slice: &[i64]) -> bool {
    if slice.len() <= 1 {
        return true;
    }
    let (a_chunks, a_rem) = slice[..slice.len() - 1].as_chunks::<8>();
    let (b_chunks, b_rem) = slice[1..].as_chunks::<8>();
    for (a, b) in a_chunks.iter().zip(b_chunks.iter()) {
        let mut ok = true;
        for i in 0..8 {
            ok &= a[i] < b[i];
        }
        if !ok {
            return false;
        }
    }
    for (&a, &b) in a_rem.iter().zip(b_rem.iter()) {
        if a >= b {
            return false;
        }
    }
    true
}

#[cold]
fn sort_and_dedup_i64_slow(v: &mut Vec<i64>) {
    if !v.is_sorted() {
        v.sort_unstable();
    }
    v.dedup();
}

/// Sorts and deduplicates `v` in place, using a single read-only vectorized pass when `v` is
/// already strictly ascending (the common case for subtitle timelines and keyframe lists).
#[inline]
fn sort_and_dedup_i64(v: &mut Vec<i64>) {
    if is_strictly_ascending_i64(v) {
        return;
    }
    sort_and_dedup_i64_slow(v);
}

impl TimelineMarkerIndex {
    /// Builds a sorted index from raw keyframe and line-boundary millisecond arrays.
    #[must_use]
    pub fn new(mut keyframes_ms: Vec<i64>, mut line_boundaries_ms: Vec<i64>) -> Self {
        sort_and_dedup_i64(&mut keyframes_ms);
        sort_and_dedup_i64(&mut line_boundaries_ms);
        Self {
            keyframes_ms,
            line_boundaries_ms,
            generation: alloc_marker_generation(),
        }
    }

    /// Monotonic generation assigned at construction so layout/UI caches never suffer Vec-pointer ABA.
    #[inline]
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Finds the nearest snap target in `keyframes_ms` and/or `line_boundaries_ms` within
    /// `threshold_ms`, returning `Some((snapped_ms, is_keyframe))` in O(log N) with zero allocs.
    /// Keyframes win ties over line boundaries.
    #[inline]
    #[must_use]
    pub fn snap_target(
        &self,
        target_ms: i64,
        threshold_ms: i64,
        snap_keyframes: bool,
        snap_lines: bool,
    ) -> Option<(i64, bool)> {
        let Ok(thresh) = u64::try_from(threshold_ms) else {
            return None;
        };
        if thresh == 0 {
            return None;
        }
        let mut best: Option<(u64, i64, bool)> = None;
        if snap_keyframes
            && let Some((dist, val)) = nearest_sorted_ms(&self.keyframes_ms, target_ms, thresh)
        {
            best = Some((dist, val, true));
        }
        if snap_lines
            && let Some((dist, val)) =
                nearest_sorted_ms(&self.line_boundaries_ms, target_ms, thresh)
            && best.is_none_or(|(bd, _, _)| dist < bd)
        {
            best = Some((dist, val, false));
        }
        best.map(|(_, val, is_kf)| (val, is_kf))
    }

    /// Returns the sorted keyframe ordinal index closest to `time_ms` in O(log N) with zero
    /// allocations, or `None` when `keyframes_ms` is empty.
    #[inline]
    #[must_use]
    pub fn keyframe_index_for_ms(&self, time_ms: i64) -> Option<usize> {
        let len = self.keyframes_ms.len();
        if len == 0 {
            return None;
        }
        let pos = self.keyframes_ms.partition_point(|&t| t < time_ms);
        if pos == 0 {
            Some(0)
        } else if pos >= len {
            Some(len - 1)
        } else if self.keyframes_ms[pos].abs_diff(time_ms)
            <= self.keyframes_ms[pos - 1].abs_diff(time_ms)
        {
            Some(pos)
        } else {
            Some(pos - 1)
        }
    }
}

#[inline]
fn nearest_sorted_ms(sorted: &[i64], target_ms: i64, threshold: u64) -> Option<(u64, i64)> {
    if sorted.is_empty() {
        return None;
    }
    let pos = sorted.partition_point(|&t| t < target_ms);
    let mut best: Option<(u64, i64)> = None;
    if let Some(&right) = sorted.get(pos) {
        let d = right.abs_diff(target_ms);
        if d <= threshold {
            best = Some((d, right));
        }
    }
    if pos > 0 {
        let left = sorted[pos - 1];
        let d = target_ms.abs_diff(left);
        if d <= threshold && best.is_none_or(|(bd, _)| d < bd) {
            best = Some((d, left));
        }
    }
    best
}

/// Adaptive tick intervals (in milliseconds) for the audio time ruler so minor ticks are never
/// denser than ~6 px and labels never overlap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RulerTickSpec {
    pub minor_ms: i64,
    pub medium_ms: i64,
    pub major_ms: i64,
}

/// Computes adaptive minor / medium / major ruler tick intervals for `ms_per_px`.
///
/// At typical timing zoom (`<= 16.67 ms/px`, e.g. 10 s across 800..2000 px), this yields
/// 0.10 s minor ticks, 0.50 s medium ticks, and 1.00 s major labeled ticks; at extreme zoom-in
/// (`<= 1.67 ms/px`) it refines down to 10 ms / 50 ms / 100 ms, and scales up cleanly at
/// multi-minute zoom-out.
#[must_use]
pub fn compute_ruler_ticks(ms_per_px: f64) -> RulerTickSpec {
    const LADDER: &[(i64, i64, i64)] = &[
        (100, 500, 1_000),
        (500, 1_000, 5_000),
        (1_000, 5_000, 10_000),
        (5_000, 10_000, 30_000),
        (10_000, 30_000, 60_000),
        (30_000, 60_000, 300_000),
        (60_000, 300_000, 600_000),
        (300_000, 600_000, 1_800_000),
    ];
    let scale = if ms_per_px.is_finite() && ms_per_px > 0.0 {
        ms_per_px.max(0.05)
    } else {
        10.0
    };
    if scale <= 1.5 {
        return RulerTickSpec {
            minor_ms: 10,
            medium_ms: 50,
            major_ms: 100,
        };
    }
    if scale <= 3.0 {
        return RulerTickSpec {
            minor_ms: 50,
            medium_ms: 100,
            major_ms: 500,
        };
    }
    for &(minor_ms, medium_ms, major_ms) in LADDER {
        #[allow(clippy::cast_precision_loss)]
        if (minor_ms as f64) / scale >= 6.0 && (major_ms as f64) / scale >= 44.0 {
            return RulerTickSpec {
                minor_ms,
                medium_ms,
                major_ms,
            };
        }
    }
    RulerTickSpec {
        minor_ms: 600_000,
        medium_ms: 1_800_000,
        major_ms: 3_600_000,
    }
}

/// Inputs for a single frame of the audio display.
#[derive(Debug, Clone, Copy)]
pub struct AudioFrameInput<'a> {
    pub viewport: AudioViewport,
    pub selection: TimeRangeMs,
    pub play_cursor_ms: Option<i64>,
    pub video_marker: Option<VideoPositionMarker>,
    pub inactive_spans: &'a [TimeRangeMs],
    /// Optional karaoke syllable boundary timestamps (`len == syllable_count + 1`).
    pub karaoke_boundaries_ms: &'a [i64],
    pub active_karaoke_syllable: Option<usize>,
    pub markers: &'a TimelineMarkerIndex,
}

/// Caller-reusable output buffer populated by [`build_frame_layout`] with zero per-frame heap
/// allocations once capacities stabilize.
#[derive(Debug, Clone)]
pub struct AudioFrameLayout {
    pub visible_range: TimeRangeMs,
    pub selection_rect: RectF,
    pub spans: Vec<SpanRect>,
    pub markers: Vec<MarkerLine>,
    pub karaoke_labels: Vec<SyllableLabelRect>,
    /// Karaoke editing, as opposed to displaying passive syllable guides.
    pub karaoke_active: bool,
    pub waveform_columns: Vec<PeakBucket>,
}

impl Default for AudioFrameLayout {
    fn default() -> Self {
        Self::with_capacity(0)
    }
}

impl AudioFrameLayout {
    /// Creates a layout buffer with pre-reserved capacities suitable for a 2,000-px audio display.
    #[must_use]
    pub fn with_capacity(width_px: usize) -> Self {
        Self {
            visible_range: TimeRangeMs {
                start_ms: 0,
                end_ms: 0,
            },
            selection_rect: RectF {
                x0: 0.0,
                y0: 0.0,
                x1: 0.0,
                y1: 0.0,
            },
            spans: Vec::with_capacity(32),
            markers: Vec::with_capacity(512),
            karaoke_labels: Vec::with_capacity(64),
            karaoke_active: false,
            waveform_columns: Vec::with_capacity(width_px),
        }
    }

    /// Hit-tests pointer coordinates `(x, y)` against this frame's computed geometry.
    #[must_use]
    pub fn hit_test(
        &self,
        x: f32,
        y: f32,
        hit_radius_px: f32,
        viewport: &AudioViewport,
        selection: TimeRangeMs,
        karaoke_boundaries_ms: &[i64],
    ) -> HitTarget {
        let width_px = if viewport.width_px.is_finite() {
            viewport.width_px.max(0.0)
        } else {
            0.0
        };
        let height_px = if viewport.height_px.is_finite() {
            viewport.height_px.max(0.0)
        } else {
            0.0
        };
        if !x.is_finite() || !y.is_finite() || x < 0.0 || x > width_px || y < 0.0 || y > height_px {
            return HitTarget::Timeline;
        }
        let radius = if hit_radius_px.is_finite() {
            hit_radius_px.max(0.0)
        } else {
            0.0
        };

        // 1. Karaoke syllable labels (only when karaoke strip is non-empty)
        if viewport.karaoke_strip_height_px.is_finite()
            && viewport.karaoke_strip_height_px > 0.0
            && y <= viewport.karaoke_strip_height_px
        {
            for lbl in &self.karaoke_labels {
                if lbl.visible && lbl.rect.contains(x, y) {
                    return HitTarget::SyllableLabel(lbl.index);
                }
            }
        }

        // In karaoke mode the dashed syllable boundaries are painted over the
        // full-line markers. A passive guide must not steal a dialogue drag.
        let scroll = viewport.safe_scroll_ms();
        let inv = 1.0 / viewport.safe_ms_per_px();
        let ds = (x - ms_to_x_fast(selection.start_ms, scroll, inv)).abs();
        let de = (x - ms_to_x_fast(selection.end_ms, scroll, inv)).abs();
        let line_marker = if ds <= radius && ds <= de {
            Some(HitTarget::StartMarker)
        } else if de <= radius {
            Some(HitTarget::EndMarker)
        } else {
            None
        };
        if !self.karaoke_active
            && let Some(hit) = line_marker
        {
            return hit;
        }

        // Boundary zero is the line start. At a pile of zero-duration
        // syllables, grab the leftmost from the left, rightmost from the right.
        let mut best_d = radius;
        let mut best_idx = None;
        for (idx, &ms) in karaoke_boundaries_ms.iter().enumerate().skip(1) {
            let bx = ms_to_x_fast(ms, scroll, inv);
            let d = (x - bx).abs();
            if d <= best_d && (best_idx.is_none() || d < best_d || x >= bx) {
                best_d = d;
                best_idx = Some(idx);
            }
        }
        if let Some(idx) = best_idx {
            return HitTarget::SyllableBoundary(idx);
        }
        if let Some(hit) = line_marker {
            return hit;
        }

        // 4. Selection body vs timeline background
        if self.selection_rect.contains(x, y) {
            HitTarget::SelectionBody
        } else {
            HitTarget::Timeline
        }
    }
}

#[inline]
#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
fn ms_to_x_fast(time_ms: i64, scroll_ms: f64, inv_ms_per_px: f64) -> f32 {
    (((time_ms as f64) - scroll_ms) * inv_ms_per_px) as f32
}

#[inline]
fn normalized_clamped_span(x0: f32, x1: f32, max_w: f32) -> (f32, f32) {
    let a = x0.clamp(0.0, max_w);
    let b = x1.clamp(0.0, max_w);
    if a <= b { (a, b) } else { (b, a) }
}

/// Computes all visible markers, highlight spans, video frame-duration area, and karaoke syllable
/// label rectangles for one audio-display frame into `out` (zero heap allocations on reuse).
///
/// Uses O(log N) binary search over `input.markers` so 20,000 lines and 3,000 keyframes take only
/// a few microseconds per frame.
#[allow(clippy::too_many_lines)]
pub fn build_frame_layout(
    input: &AudioFrameInput<'_>,
    pyramid: Option<&WaveformPyramid>,
    out: &mut AudioFrameLayout,
) {
    let vp = input.viewport;
    out.karaoke_active = input.active_karaoke_syllable.is_some();
    let max_w = if vp.width_px.is_finite() {
        vp.width_px.max(0.0)
    } else {
        0.0
    };
    let max_h = if vp.height_px.is_finite() {
        vp.height_px.max(0.0)
    } else {
        0.0
    };
    let kara_h = if vp.karaoke_strip_height_px.is_finite() {
        vp.karaoke_strip_height_px.clamp(0.0, max_h)
    } else {
        0.0
    };
    let scroll_ms = vp.safe_scroll_ms();
    let ms_per_px = vp.safe_ms_per_px();
    let inv_ms_per_px = 1.0 / ms_per_px;
    #[allow(clippy::cast_possible_truncation)]
    let vis_start = scroll_ms.floor() as i64;
    #[allow(clippy::cast_possible_truncation)]
    let vis_span = (f64::from(max_w) * ms_per_px).ceil() as i64;
    let vis = TimeRangeMs {
        start_ms: vis_start,
        end_ms: vis_start.saturating_add(vis_span.max(0)),
    };
    out.visible_range = vis;
    out.spans.clear();
    out.markers.clear();
    out.karaoke_labels.clear();

    let body_y0 = kara_h;
    let body_y1 = max_h;

    // 1. Inactive line highlight spans (clamped to visible range)
    for &sp in input.inactive_spans {
        let (s_ms, e_ms) = if sp.start_ms <= sp.end_ms {
            (sp.start_ms, sp.end_ms)
        } else {
            (sp.end_ms, sp.start_ms)
        };
        if e_ms >= vis.start_ms && s_ms <= vis.end_ms {
            let (x0, x1) = normalized_clamped_span(
                ms_to_x_fast(s_ms, scroll_ms, inv_ms_per_px),
                ms_to_x_fast(e_ms, scroll_ms, inv_ms_per_px),
                max_w,
            );
            out.spans.push(SpanRect {
                rect: RectF {
                    x0,
                    y0: body_y0,
                    x1,
                    y1: body_y1,
                },
                role: ColorRole::InactiveFill,
            });
        }
    }

    // 2. Active selection span + start/end markers
    let sel_x0 = ms_to_x_fast(input.selection.start_ms, scroll_ms, inv_ms_per_px);
    let sel_x1 = ms_to_x_fast(input.selection.end_ms, scroll_ms, inv_ms_per_px);
    let (norm_x0, norm_x1) = normalized_clamped_span(sel_x0, sel_x1, max_w);
    out.selection_rect = RectF {
        x0: norm_x0,
        y0: body_y0,
        x1: norm_x1,
        y1: body_y1,
    };
    let (sel_lo, sel_hi) = if input.selection.start_ms <= input.selection.end_ms {
        (input.selection.start_ms, input.selection.end_ms)
    } else {
        (input.selection.end_ms, input.selection.start_ms)
    };
    if sel_hi >= vis.start_ms && sel_lo <= vis.end_ms {
        out.spans.push(SpanRect {
            rect: out.selection_rect,
            role: ColorRole::SelectionFill,
        });
    }
    if input.selection.start_ms >= vis.start_ms && input.selection.start_ms <= vis.end_ms {
        out.markers.push(MarkerLine {
            x: sel_x0,
            time_ms: input.selection.start_ms,
            role: ColorRole::SelectionStartMarker,
        });
    }
    if input.selection.end_ms >= vis.start_ms && input.selection.end_ms <= vis.end_ms {
        out.markers.push(MarkerLine {
            x: sel_x1,
            time_ms: input.selection.end_ms,
            role: ColorRole::SelectionEndMarker,
        });
    }

    if let Some(vm) = input.video_marker {
        push_video_marker(
            vm,
            vis,
            scroll_ms,
            inv_ms_per_px,
            max_w,
            body_y0,
            body_y1,
            out,
        );
    }

    push_visible_markers(
        &input.markers.keyframes_ms,
        vis,
        scroll_ms,
        inv_ms_per_px,
        ColorRole::KeyframeLine,
        &mut out.markers,
    );
    push_visible_markers(
        &input.markers.line_boundaries_ms,
        vis,
        scroll_ms,
        inv_ms_per_px,
        ColorRole::LineBoundary,
        &mut out.markers,
    );
    push_karaoke_layout(input, vis, scroll_ms, inv_ms_per_px, max_w, kara_h, out);

    // 7. Play cursor
    if let Some(play_ms) = input
        .play_cursor_ms
        .filter(|&ms| ms >= vis.start_ms && ms <= vis.end_ms)
    {
        out.markers.push(MarkerLine {
            x: ms_to_x_fast(play_ms, scroll_ms, inv_ms_per_px),
            time_ms: play_ms,
            role: ColorRole::PlayCursor,
        });
    }

    // 8. Optional waveform peak query via `audio-peaks`
    if let Some(pyr) = pyramid {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let num_cols = max_w.min(65_536.0).round() as usize;
        let sr = u128::from(pyr.sample_rate());
        let ms_to_frame = |ms: i64| -> u64 {
            let f = u128::from(u64::try_from(ms.max(0)).unwrap_or(0)) * sr / 1000;
            u64::try_from(f).unwrap_or(u64::MAX)
        };
        let f0 = ms_to_frame(vis.start_ms);
        let f1 = ms_to_frame(vis.end_ms);
        pyr.query_columns(f0, f1, num_cols, &mut out.waveform_columns);
    } else {
        out.waveform_columns.clear();
    }
}

#[allow(clippy::too_many_arguments)]
fn push_video_marker(
    vm: VideoPositionMarker,
    vis: TimeRangeMs,
    scroll_ms: f64,
    inv_ms_per_px: f64,
    max_w: f32,
    body_y0: f32,
    body_y1: f32,
    out: &mut AudioFrameLayout,
) {
    if vm.frame_end_ms >= vis.start_ms && vm.frame_start_ms <= vis.end_ms {
        let (fx0, fx1) = normalized_clamped_span(
            ms_to_x_fast(vm.frame_start_ms, scroll_ms, inv_ms_per_px),
            ms_to_x_fast(vm.frame_end_ms, scroll_ms, inv_ms_per_px),
            max_w,
        );
        out.spans.push(SpanRect {
            rect: RectF {
                x0: fx0,
                y0: body_y0,
                x1: fx1,
                y1: body_y1,
            },
            role: ColorRole::VideoFrameArea,
        });
    }
    if vm.position_ms >= vis.start_ms && vm.position_ms <= vis.end_ms {
        out.markers.push(MarkerLine {
            x: ms_to_x_fast(vm.position_ms, scroll_ms, inv_ms_per_px),
            time_ms: vm.position_ms,
            role: ColorRole::VideoCursor,
        });
    }
}

#[inline]
fn push_visible_markers(
    sorted_ms: &[i64],
    vis: TimeRangeMs,
    scroll_ms: f64,
    inv_ms_per_px: f64,
    role: ColorRole,
    out: &mut Vec<MarkerLine>,
) {
    let lo = sorted_ms.partition_point(|&t| t < vis.start_ms);
    let hi = lo + sorted_ms[lo..].partition_point(|&t| t <= vis.end_ms);
    out.extend(sorted_ms[lo..hi].iter().map(|&t| MarkerLine {
        x: ms_to_x_fast(t, scroll_ms, inv_ms_per_px),
        time_ms: t,
        role,
    }));
}

fn push_karaoke_layout(
    input: &AudioFrameInput<'_>,
    vis: TimeRangeMs,
    scroll_ms: f64,
    inv_ms_per_px: f64,
    max_w: f32,
    kara_h: f32,
    out: &mut AudioFrameLayout,
) {
    if input.karaoke_boundaries_ms.len() < 2 {
        return;
    }
    let syl_count = input.karaoke_boundaries_ms.len() - 1;
    let strip_visible = kara_h > 0.0;
    for i in 0..syl_count {
        let s_ms = input.karaoke_boundaries_ms[i];
        let e_ms = input.karaoke_boundaries_ms[i + 1];
        if i > 0 && s_ms >= vis.start_ms && s_ms <= vis.end_ms {
            out.markers.push(MarkerLine {
                x: ms_to_x_fast(s_ms, scroll_ms, inv_ms_per_px),
                time_ms: s_ms,
                role: ColorRole::KaraokeBoundary,
            });
        }
        if i + 1 == syl_count && e_ms >= vis.start_ms && e_ms <= vis.end_ms {
            out.markers.push(MarkerLine {
                x: ms_to_x_fast(e_ms, scroll_ms, inv_ms_per_px),
                time_ms: e_ms,
                role: ColorRole::KaraokeBoundary,
            });
        }
        if strip_visible && e_ms >= vis.start_ms && s_ms <= vis.end_ms {
            let (x0, x1) = normalized_clamped_span(
                ms_to_x_fast(s_ms, scroll_ms, inv_ms_per_px),
                ms_to_x_fast(e_ms, scroll_ms, inv_ms_per_px),
                max_w,
            );
            let role = if input.active_karaoke_syllable == Some(i) {
                ColorRole::KaraokeLabelActiveBg
            } else {
                ColorRole::KaraokeLabelBg
            };
            out.karaoke_labels.push(SyllableLabelRect {
                index: i,
                rect: RectF {
                    x0,
                    y0: 0.0,
                    x1,
                    y1: kara_h,
                },
                role,
                visible: true,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn w19_g4_t02_karaoke_handles_win_marker_ties_and_separate_collapsed_syllables() {
        let vp = AudioViewport::new(1000.0, 100.0, 10_000);
        let sel = TimeRangeMs {
            start_ms: 1000,
            end_ms: 3000,
        };
        let bounds = [1000, 1000, 2000, 2000, 3000];
        let input = AudioFrameInput {
            viewport: vp,
            selection: sel,
            play_cursor_ms: None,
            video_marker: None,
            inactive_spans: &[],
            karaoke_boundaries_ms: &bounds,
            active_karaoke_syllable: Some(0),
            markers: &TimelineMarkerIndex::default(),
        };
        let mut layout = AudioFrameLayout::default();
        build_frame_layout(&input, None, &mut layout);
        for (x, index) in [(100.0, 1), (199.0, 2), (201.0, 3), (300.0, 4)] {
            assert_eq!(
                layout.hit_test(x, 50.0, 6.0, &vp, sel, &bounds),
                HitTarget::SyllableBoundary(index)
            );
        }
        assert_eq!(
            layout.hit_test(300.0, 50.0, 6.0, &vp, sel, &[]),
            HitTarget::EndMarker
        );
    }

    #[test]
    fn viewport_conversions_zoom_scroll_and_hit_test() {
        let mut vp = AudioViewport::new(1000.0, 200.0, 60_000);
        vp.karaoke_strip_height_px = 24.0;
        assert_eq!(vp.ms_to_x(2500), 250.0);
        assert_eq!(vp.x_to_ms(250.0), 2500);

        vp.set_zoom_level(2, 250.0); // 2.0 ms/px anchored at 2500 ms
        assert!((vp.ms_to_x(2500) - 250.0).abs() < 0.01);

        let markers = TimelineMarkerIndex::new(vec![2200, 2800], vec![2000, 3000]);
        let sel = TimeRangeMs {
            start_ms: 2200,
            end_ms: 2800,
        };
        let kara = [2200, 2500, 2800];
        let input = AudioFrameInput {
            viewport: vp,
            selection: sel,
            play_cursor_ms: Some(2500),
            video_marker: Some(VideoPositionMarker {
                position_ms: 2400,
                frame_start_ms: 2380,
                frame_end_ms: 2422,
            }),
            inactive_spans: &[],
            karaoke_boundaries_ms: &kara,
            active_karaoke_syllable: Some(0),
            markers: &markers,
        };

        let mut layout = AudioFrameLayout::with_capacity(1000);
        build_frame_layout(&input, None, &mut layout);
        assert_eq!(layout.karaoke_labels.len(), 2);
        assert!(
            layout
                .markers
                .iter()
                .any(|m| m.role == ColorRole::KeyframeLine)
        );
        assert!(
            layout
                .spans
                .iter()
                .any(|s| s.role == ColorRole::VideoFrameArea)
        );

        let sx = vp.ms_to_x(2200);
        assert_eq!(
            layout.hit_test(sx + 1.0, 100.0, 4.0, &vp, sel, &kara),
            HitTarget::StartMarker
        );
        let kx = vp.ms_to_x(2500);
        assert_eq!(
            layout.hit_test(kx, 100.0, 4.0, &vp, sel, &kara),
            HitTarget::SyllableBoundary(1)
        );
        assert_eq!(
            layout.hit_test(vp.ms_to_x(2300), 10.0, 4.0, &vp, sel, &kara),
            HitTarget::SyllableLabel(0)
        );
    }

    #[test]
    #[allow(clippy::cast_precision_loss)]
    fn ruler_ticks_adapt_to_zoom_and_never_exceed_density() {
        let ultra_fine = compute_ruler_ticks(0.5);
        assert_eq!(ultra_fine.minor_ms, 10);
        assert!(ultra_fine.minor_ms as f64 / 0.5 >= 6.0);

        let fine = compute_ruler_ticks(5.0);
        assert_eq!(fine.minor_ms, 100);
        assert_eq!(fine.medium_ms, 500);
        assert_eq!(fine.major_ms, 1_000);
        assert!(fine.minor_ms as f64 / 5.0 >= 6.0);

        let mid = compute_ruler_ticks(20.0);
        assert_ne!(mid.medium_ms, mid.major_ms);
        assert!(mid.minor_ms as f64 / 20.0 >= 6.0);

        let mid2 = compute_ruler_ticks(25.0);
        assert_eq!(mid2.minor_ms, 500);
        assert!(mid2.minor_ms as f64 / 25.0 >= 6.0);

        let coarse = compute_ruler_ticks(120.0);
        assert!(coarse.minor_ms as f64 / 120.0 >= 6.0);

        let extreme = compute_ruler_ticks(2_000.0);
        assert!(extreme.minor_ms as f64 / 2_000.0 >= 6.0);

        let idx = TimelineMarkerIndex::new(vec![1_000, 3_000], vec![1_010, 2_500]);
        assert_eq!(idx.snap_target(1_005, 20, true, true), Some((1_000, true)));
        assert_eq!(idx.snap_target(2_515, 20, true, true), Some((2_500, false)));
        assert_eq!(idx.snap_target(2_515, 20, true, false), None);

        // Verify unsorted and duplicate inputs still sort & deduplicate identically.
        let dup_idx =
            TimelineMarkerIndex::new(vec![3_000, 1_000, 1_000], vec![2_500, 2_500, 1_010]);
        assert_eq!(dup_idx.keyframes_ms, vec![1_000, 3_000]);
        assert_eq!(dup_idx.line_boundaries_ms, vec![1_010, 2_500]);
    }

    #[test]
    fn marker_index_sort_and_dedup_chunk_boundaries() {
        for n in [0usize, 1, 2, 7, 8, 9, 15, 16, 17, 33] {
            let asc: Vec<i64> = (0..n)
                .map(|i| i64::try_from(i).expect("small index") * 10)
                .collect();
            let idx = TimelineMarkerIndex::new(asc.clone(), asc.clone());
            assert_eq!(idx.keyframes_ms, asc);
            assert_eq!(idx.line_boundaries_ms, asc);

            if n >= 2 {
                // Duplicate at the last element (tests remainder path).
                let mut dup_end = asc.clone();
                dup_end[n - 1] = dup_end[n - 2];
                let idx_dup = TimelineMarkerIndex::new(dup_end, vec![]);
                assert_eq!(idx_dup.keyframes_ms, asc[..n - 1]);

                // Inversion at the last element.
                let mut inv = asc.clone();
                inv.swap(n - 2, n - 1);
                let idx_inv = TimelineMarkerIndex::new(vec![], inv);
                assert_eq!(idx_inv.line_boundaries_ms, asc);
            }
        }
    }

    #[test]
    fn edge_cases_negative_nan_overflow_and_closest_hit_test() {
        let mut vp = AudioViewport::new(-10.0, f32::NAN, 10_000);
        vp.ms_per_px = 0.0;
        vp.scroll_to_ms(f64::NAN, false);
        assert!(!vp.step_smooth_scroll(f64::NAN));
        let mut layout = AudioFrameLayout::with_capacity(10);
        layout.waveform_columns.push(PeakBucket::default());
        let markers = TimelineMarkerIndex::default();
        let input = AudioFrameInput {
            viewport: vp,
            selection: TimeRangeMs {
                start_ms: 500,
                end_ms: 520,
            },
            play_cursor_ms: None,
            video_marker: None,
            inactive_spans: &[],
            karaoke_boundaries_ms: &[500, 520],
            active_karaoke_syllable: None,
            markers: &markers,
        };
        build_frame_layout(&input, None, &mut layout);
        assert_eq!(layout.waveform_columns.len(), 0);

        // Closest-distance tie-breaking between StartMarker and EndMarker.
        let vp2 = AudioViewport::new(1000.0, 100.0, 10_000);
        let sel2 = TimeRangeMs {
            start_ms: 1000,
            end_ms: 1050, // x=100 and x=105 at 10ms/px
        };
        let input2 = AudioFrameInput {
            viewport: vp2,
            selection: sel2,
            play_cursor_ms: None,
            video_marker: None,
            inactive_spans: &[],
            karaoke_boundaries_ms: &[1000, 1050],
            active_karaoke_syllable: None,
            markers: &markers,
        };
        build_frame_layout(&input2, None, &mut layout);
        assert_eq!(layout.karaoke_labels.len(), 0);
        assert_eq!(
            layout.hit_test(104.0, 50.0, 6.0, &vp2, sel2, &[1000, 1050]),
            HitTarget::EndMarker
        );
        // Outside viewport returns Timeline.
        assert_eq!(
            layout.hit_test(100.0, -5.0, 6.0, &vp2, sel2, &[1000, 1050]),
            HitTarget::Timeline
        );

        // Extreme negative target_ms must not overflow in nearest_sorted_ms.
        let idx = TimelineMarkerIndex::new(vec![i64::MAX], vec![]);
        assert_eq!(idx.snap_target(i64::MIN, 10, true, false), None);

        // Inverted selection with lower end off-screen to the left must trigger auto-scroll.
        let mut vp3 = AudioViewport::new(1000.0, 100.0, 60_000); // visible 10_000 ms
        vp3.scroll_to_ms(20_000.0, true);
        vp3.auto_scroll_for_selection(TimeRangeMs {
            start_ms: 25_000,
            end_ms: 5_000,
        });
        assert!(
            vp3.target_scroll_ms < 5_000.0,
            "inverted selection off-screen left must scroll into view, got {}",
            vp3.target_scroll_ms
        );

        // Huge finite viewport width must clamp column count and not OOM-panic.
        let pyr = WaveformPyramid::new(48_000, 1).expect("pyr");
        let huge_vp = AudioViewport::new(f32::MAX, 100.0, 10_000);
        let huge_input = AudioFrameInput {
            viewport: huge_vp,
            ..input2
        };
        build_frame_layout(&huge_input, Some(&pyr), &mut layout);
        assert!(layout.waveform_columns.len() <= 65_536);
    }

    #[test]
    fn second_sub_overlay_and_handle_hit_test() {
        let vp = AudioViewport::new(1000.0, 200.0, 60_000); // 10 ms/px, scroll 0
        let range = TimeRangeMs {
            start_ms: 1_500, // x = 150.0
            end_ms: 3_500,   // x = 350.0
        };

        // None range returns None overlay.
        assert_eq!(build_second_sub_overlay(&vp, None, false), None);

        let ov = build_second_sub_overlay(&vp, Some(range), false)
            .expect("overlay should be built when not in karaoke mode");
        assert!((ov.start_x - 150.0).abs() < 1e-4);
        assert!((ov.end_x - 350.0).abs() < 1e-4);
        assert_eq!(ov.start_handle.y0, 0.0);
        assert_eq!(ov.start_handle.y1, SECOND_SUB_HANDLE_HEIGHT_PX);

        // (a) Handles hit inside top strip.
        assert_eq!(
            hit_test_second_sub_handles(150.0, 6.0, Some(&ov), false),
            Some(HitTarget::SecondSubStartHandle)
        );
        assert_eq!(
            hit_test_second_sub_handles(350.0, 6.0, Some(&ov), false),
            Some(HitTarget::SecondSubEndHandle)
        );

        // (b) Clicks outside top strip or away from handles return None.
        assert_eq!(
            hit_test_second_sub_handles(150.0, 20.0, Some(&ov), false),
            None
        );
        assert_eq!(
            hit_test_second_sub_handles(350.0, 100.0, Some(&ov), false),
            None
        );
        assert_eq!(
            hit_test_second_sub_handles(250.0, 6.0, Some(&ov), false),
            None
        );
        assert_eq!(hit_test_second_sub_handles(150.0, 6.0, None, false), None);
        assert_eq!(
            hit_test_second_sub_handles(f32::NAN, 6.0, Some(&ov), false),
            None
        );

        // (c) karaoke_mode = true hides overlay and disables handle hits.
        assert_eq!(build_second_sub_overlay(&vp, Some(range), true), None);
        assert_eq!(
            hit_test_second_sub_handles(150.0, 6.0, Some(&ov), true),
            None
        );
        assert_eq!(
            hit_test_second_sub_handles(350.0, 6.0, Some(&ov), true),
            None
        );

        // (d) Overlapping handles on short second-sub lines pick the closest handle center.
        let short_range = TimeRangeMs {
            start_ms: 1_000, // x = 100.0
            end_ms: 1_050,   // x = 105.0 (handles overlap on [99.0, 106.0])
        };
        let short_ov = build_second_sub_overlay(&vp, Some(short_range), false).expect("short");
        assert_eq!(
            hit_test_second_sub_handles(104.5, 6.0, Some(&short_ov), false),
            Some(HitTarget::SecondSubEndHandle)
        );
        assert_eq!(
            hit_test_second_sub_handles(100.5, 6.0, Some(&short_ov), false),
            Some(HitTarget::SecondSubStartHandle)
        );
        assert_eq!(
            hit_test_second_sub_handles(102.5, 6.0, Some(&short_ov), false),
            Some(HitTarget::SecondSubStartHandle)
        );
    }
    #[test]
    fn end_marker_hit_test_within_8px_does_not_fall_through_to_timeline() {
        let mut vp = AudioViewport::new(1450.0, 10.0, 120_000);
        vp.scroll_ms = 80_000.0;
        vp.height_px = 120.0;
        let sel = TimeRangeMs {
            start_ms: 84_500,
            end_ms: 86_000,
        };
        let markers = TimelineMarkerIndex::default();
        let mut layout = AudioFrameLayout::default();
        build_frame_layout(
            &AudioFrameInput {
                viewport: vp,
                selection: sel,
                inactive_spans: &[],
                karaoke_boundaries_ms: &[],
                active_karaoke_syllable: None,
                video_marker: None,
                play_cursor_ms: None,
                markers: &markers,
            },
            None,
            &mut layout,
        );
        let ex = vp.ms_to_x(86_000);
        assert_eq!(
            layout.hit_test(ex + 7.0, 50.0, 8.0, &vp, sel, &[]),
            HitTarget::EndMarker
        );
        assert_eq!(
            layout.hit_test(ex + 7.0, 50.0, 6.0, &vp, sel, &[]),
            HitTarget::Timeline
        );
    }

    #[test]
    fn keyframe_index_for_ms_finds_exact_and_nearest_sorted_index() {
        let idx = TimelineMarkerIndex::new(vec![0, 500, 1250, 3000], vec![]);
        assert_eq!(idx.keyframe_index_for_ms(0), Some(0));
        assert_eq!(idx.keyframe_index_for_ms(1250), Some(2));
        assert_eq!(idx.keyframe_index_for_ms(1260), Some(2));
        assert_eq!(idx.keyframe_index_for_ms(2990), Some(3));
        assert_eq!(
            TimelineMarkerIndex::default().keyframe_index_for_ms(0),
            None
        );
    }

    #[test]
    fn marker_index_generation_avoids_vec_pointer_aba() {
        // Two rebuilt indices with identical length, first/last elements, and potentially reused
        // Vec heap addresses (dropped `a` before allocating `b`) must have distinct generations.
        let idx_a = TimelineMarkerIndex::new(vec![0, 5_000], vec![100, 1_000, 9_000]);
        let gen_a = idx_a.generation();
        assert!(gen_a > 0);
        drop(idx_a);

        let idx_b = TimelineMarkerIndex::new(vec![0, 5_000], vec![100, 2_500, 9_000]);
        assert_ne!(idx_b.generation(), gen_a);
        assert!(idx_b.generation() > gen_a);
        assert_eq!(idx_b.clone().generation(), idx_b.generation());
    }

    #[test]
    fn sub_ms_scroll_helpers_preserve_fractional_offset_at_high_zoom() {
        let mut vp = AudioViewport::new(800.0, 200.0, 10_000);
        vp.ms_per_px = 0.5;
        vp.scroll_ms = 100.9;
        assert!((vp.safe_scroll_ms() - 100.9).abs() < 1e-12);
        assert!((vp.sub_ms_scroll_offset_ms() - 0.9).abs() < 1e-12);
        assert!((vp.sub_ms_scroll_offset_px() - 1.8).abs() < 1e-5);
        assert!((vp.visible_end_ms_f64() - 500.9).abs() < 1e-9);
    }

    #[test]
    fn h09_05_set_ms_per_px_anchored_clamps_range_and_preserves_anchor_timestamp() {
        let mut vp = AudioViewport::new(800.0, 200.0, 120_000);
        vp.scroll_ms = 20_000.0;
        vp.ms_per_px = 10.0;
        let anchor_x = 300.0_f32;
        let anchor_before = vp.scroll_ms + f64::from(anchor_x) * vp.ms_per_px;

        vp.set_ms_per_px_anchored(2.5, anchor_x);
        let anchor_after = vp.scroll_ms + f64::from(anchor_x) * vp.ms_per_px;
        assert!((anchor_after - anchor_before).abs() < 1e-6);

        vp.set_ms_per_px_anchored(0.01, anchor_x);
        assert!((vp.ms_per_px - AEGISUB_MIN_MS_PER_PX).abs() < 1e-9);
        vp.set_ms_per_px_anchored(500.0, anchor_x);
        assert!((vp.ms_per_px - AEGISUB_MAX_MS_PER_PX).abs() < 1e-9);
    }

    #[test]
    fn opus51_all_zoom_methods_enforce_aegisub_bounds_and_h_zoom_sync() {
        let mut vp = AudioViewport::new(1000.0, 200.0, 60_000);
        for _ in 0..32 {
            vp.zoom_anchored_by_factor(0.8, 500.0);
        }
        assert!((vp.ms_per_px - AEGISUB_MIN_MS_PER_PX).abs() < 1e-9);
        assert!((ms_per_px_to_h_zoom(vp.ms_per_px) - 24.0).abs() < 1e-5);

        for _ in 0..48 {
            vp.zoom_anchored_by_factor(1.25, 500.0);
        }
        assert!((vp.ms_per_px - AEGISUB_MAX_MS_PER_PX).abs() < 1e-9);
        assert!((ms_per_px_to_h_zoom(vp.ms_per_px) - 0.1).abs() < 1e-5);

        vp.set_h_zoom_anchored(100.0, 250.0);
        assert!((vp.ms_per_px - AEGISUB_MIN_MS_PER_PX).abs() < 1e-9);
        vp.set_h_zoom_anchored(0.01, 250.0);
        assert!((vp.ms_per_px - AEGISUB_MAX_MS_PER_PX).abs() < 1e-9);

        vp.ms_per_px = 0.05;
        vp.clamp_zoom();
        assert!((vp.ms_per_px - AEGISUB_MIN_MS_PER_PX).abs() < 1e-9);
    }

    #[test]
    fn w18_karaoke_layout_emits_trailing_syllable_boundary_at_last_end() {
        let vp = AudioViewport::new(1000.0, 200.0, 60_000);
        let markers = TimelineMarkerIndex::default();
        let kara = [1000, 1800, 2600, 3400];
        let input = AudioFrameInput {
            viewport: vp,
            selection: TimeRangeMs {
                start_ms: 1000,
                end_ms: 4000,
            },
            play_cursor_ms: None,
            video_marker: None,
            inactive_spans: &[],
            karaoke_boundaries_ms: &kara,
            active_karaoke_syllable: Some(0),
            markers: &markers,
        };
        let mut layout = AudioFrameLayout::with_capacity(64);
        build_frame_layout(&input, None, &mut layout);
        let boundary_times: Vec<i64> = layout
            .markers
            .iter()
            .filter(|m| m.role == ColorRole::KaraokeBoundary)
            .map(|m| m.time_ms)
            .collect();
        assert_eq!(boundary_times, vec![1800, 2600, 3400]);
    }
}
