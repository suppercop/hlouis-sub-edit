//! Pure video/audio playback state machine (no OS devices, trait-based monotonic clock).
//!
//! Mirrors Aegisub 3.5.1:
//! - `src/video_controller.cpp` (`VideoController::Play`, `PlayLine`, `JumpToFrame`, `JumpToTime`,
//!   `NextFrame`, `PrevFrame`, keyframe navigation, position broadcasts to audio view)
//! - `src/audio_controller.cpp` (audio master clock synchronization, range playback & variable
//!   playback speed)
//!
//! Performance:
//! - Per-tick scheduling decision: `< 200 ns`, **0 heap allocations**
//! - Seek coalescing of 1,000 scrub events: `< 50 µs`, **0 heap allocations**

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod stretcher;

pub use stretcher::{AudioTimeStretcher, StretchOutcome, WsolaTimeStretcher};

use keyframes::{TimeType, Timecodes};

/// Supported discrete playback speed multipliers (`0.25x` .. `4.0x`).
pub const ALLOWED_PLAYBACK_SPEEDS: [f64; 9] = [0.25, 0.5, 0.75, 1.0, 1.25, 1.5, 2.0, 3.0, 4.0];

/// Default normal-rate playback speed multiplier (`1.0x`).
pub const DEFAULT_PLAYBACK_SPEED: f64 = 1.0;

/// Snaps `speed` to the nearest entry in [`ALLOWED_PLAYBACK_SPEEDS`], returning
/// [`DEFAULT_PLAYBACK_SPEED`] (`1.0`) for non-finite or non-positive inputs.
#[must_use]
pub fn snap_playback_speed(speed: f64) -> f64 {
    if !speed.is_finite() || speed <= 0.0 {
        return DEFAULT_PLAYBACK_SPEED;
    }
    let mut best = DEFAULT_PLAYBACK_SPEED;
    let mut best_dist = f64::INFINITY;
    for candidate in ALLOWED_PLAYBACK_SPEEDS {
        let dist = (speed - candidate).abs();
        if dist < best_dist {
            best_dist = dist;
            best = candidate;
        }
    }
    best
}

/// Maps exact quarter-speed multipliers (`0.25`, `0.5`, `0.75`, `1.0`, `1.25`, `1.5`, `2.0`,
/// `3.0`, `4.0`) to an exact integer numerator over 4 for drift-free integer
/// nanosecond-to-millisecond conversion.
#[inline(always)]
#[allow(clippy::inline_always)]
const fn exact_speed_quarters(speed: f64) -> u32 {
    let bits = speed.to_bits();
    if bits == 1.0f64.to_bits() {
        4
    } else if bits == 0.25f64.to_bits() {
        1
    } else if bits == 0.5f64.to_bits() {
        2
    } else if bits == 0.75f64.to_bits() {
        3
    } else if bits == 1.25f64.to_bits() {
        5
    } else if bits == 1.5f64.to_bits() {
        6
    } else if bits == 2.0f64.to_bits() {
        8
    } else if bits == 3.0f64.to_bits() {
        12
    } else if bits == 4.0f64.to_bits() {
        16
    } else {
        0
    }
}

/// Monotonic nanosecond clock source (implemented by `Instant` in app, mocked in tests).
pub trait Clock {
    /// Returns monotonic elapsed nanoseconds from an arbitrary fixed epoch.
    fn now_ns(&self) -> u64;
}

/// Playback transport state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayState {
    Paused,
    Playing,
    PlayingLine,
    PlayingRange,
}

/// Configuration for A/V sync, frame dropping, and ahead-of-time decode scheduling.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlaybackConfig {
    /// Number of future frames to schedule for ahead-of-time decoding.
    pub prefetch_depth: usize,
    /// Video lag threshold (ms) above which intermediate frames are dropped to catch up.
    pub drop_threshold_ms: i64,
    /// Maximum drift correction (ms) applied per tick toward the audio master clock.
    pub max_drift_step_ms: i64,
    /// Drift deadband (ms) inside which no correction is applied to avoid jitter.
    pub drift_deadband_ms: i64,
    /// Playback speed multiplier (1.0 = normal speed).
    pub speed: f64,
}

impl Default for PlaybackConfig {
    fn default() -> Self {
        Self {
            prefetch_depth: 4,
            drop_threshold_ms: 45,
            max_drift_step_ms: 8,
            drift_deadband_ms: 4,
            speed: DEFAULT_PLAYBACK_SPEED,
        }
    }
}

/// Video-position update broadcast to the audio display (`VideoController::AnnounceTime`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioViewPosition {
    pub frame: u32,
    pub time_ms: i64,
    pub is_playing: bool,
}

/// Output of one zero-allocation [`PlaybackController::tick`] scheduling decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TickDecision {
    pub current_frame: u32,
    pub current_time_ms: i64,
    /// `true` when the displayed frame changed and should be presented.
    pub present_frame: bool,
    /// Number of intermediate frames skipped/dropped during this tick to stay in A/V sync.
    pub dropped_in_tick: u32,
    /// Number of ahead-of-time frame numbers written into the caller's `decode_queue_out` slice.
    pub decode_request_count: usize,
    /// Position update for the audio view whenever the frame/time or play state changed.
    pub audio_position: Option<AudioViewPosition>,
    /// `true` if a non-looping playback range reached its end and paused on this tick.
    pub reached_end: bool,
}

/// Pending scrub target kind stored without branch-heavy `Option` tags.
const SCRUB_NONE: u8 = 0;
const SCRUB_FRAME: u8 = 1;
const SCRUB_TIME_MS: u8 = 2;

/// Rare per-tick slow-path flags (all zero during steady-state playback ticks).
const TICK_FLAG_PENDING_SCRUB: u8 = 1 << 0;
const TICK_FLAG_UNANCHORED: u8 = 1 << 1;
const TICK_FLAG_CACHE_STALE: u8 = 1 << 2;

/// Coalesced scrub state kept cache-line aligned for rapid slider drags.
///
/// Time-based scrubs (`scrub_to_time_ms`) defer `Timecodes::time_ms_to_frame` until the scrub is
/// actually applied in `tick()` or `commit_scrub()`, avoiding 999 redundant conversions per 1,000
/// coalesced slider events.
#[derive(Debug, Clone, Copy)]
#[repr(C, align(64))]
struct ScrubState {
    coalesced: u64,
    pending_time_ms: i64,
    pending_frame: u32,
    max_frame: u32,
    pending_kind: u8,
}

impl ScrubState {
    #[inline(always)]
    #[allow(clippy::inline_always)]
    const fn new(max_frame: u32) -> Self {
        Self {
            coalesced: 0,
            pending_time_ms: 0,
            pending_frame: 0,
            max_frame,
            pending_kind: SCRUB_NONE,
        }
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn clear(&mut self) {
        if self.pending_kind != SCRUB_NONE {
            self.pending_kind = SCRUB_NONE;
        }
    }
}

/// Sentinel `anchor_wall_ns` value indicating the next `tick()` must reanchor to `now_ns`.
const UNANCHORED_WALL_NS: u64 = u64::MAX;

/// Pure, device-free video/audio playback state machine with VFR [`Timecodes`], keyframe seeks,
/// scrub coalescing, A/V master-clock drift correction, variable playback speed, and ahead-of-time
/// decode scheduling.
#[derive(Debug, Clone)]
pub struct PlaybackController {
    // Hot tick() fields grouped together for L1 cache locality.
    state: PlayState,
    looping: bool,
    audio_master_active: bool,
    last_notified_playing: bool,
    tick_flags: u8,
    current_frame: u32,
    last_notified_frame: u32,
    total_frames: u32,
    loop_start_frame: u32,
    loop_end_frame: u32,
    speed_quarters: u32,
    prefetch_depth: usize,
    last_kf_idx: usize,

    current_time_ms: i64,
    next_frame_start_ms: i64,
    after_next_frame_start_ms: i64,
    range_start_ms: i64,
    range_end_ms: i64,

    // Clock anchors
    anchor_wall_ns: u64,
    anchor_media_ms: i64,

    // Audio master clock state
    audio_clock_ms: i64,
    audio_clock_wall_ns: u64,

    // Coalesced scrubbing state
    scrub: ScrubState,

    // Config & stats
    config: PlaybackConfig,
    total_dropped_frames: u64,

    // Cold/large timeline storage
    timecodes: Timecodes,
    keyframes: Vec<u32>,
}

impl PlaybackController {
    /// Creates a new playback controller over `timecodes`, `total_frames`, and sorted `keyframes`.
    #[must_use]
    pub fn new(
        timecodes: Timecodes,
        total_frames: u32,
        mut keyframes: Vec<u32>,
        config: PlaybackConfig,
    ) -> Self {
        keyframes.sort_unstable();
        keyframes.dedup();
        let total = total_frames.max(1);
        let init_ms = timecodes.frame_to_time_ms(0, TimeType::Exact).max(0);
        let max_ms = timecodes
            .frame_to_time_ms(total.saturating_sub(1), TimeType::End)
            .max(0);
        let speed_quarters = exact_speed_quarters(config.speed);
        let prefetch_depth = config.prefetch_depth;
        let mut ctrl = Self {
            state: PlayState::Paused,
            looping: false,
            audio_master_active: false,
            last_notified_playing: false,
            tick_flags: TICK_FLAG_CACHE_STALE,
            current_frame: 0,
            last_notified_frame: u32::MAX,
            total_frames: total,
            loop_start_frame: 0,
            loop_end_frame: total - 1,
            speed_quarters,
            prefetch_depth,
            current_time_ms: init_ms,
            next_frame_start_ms: i64::MAX,
            after_next_frame_start_ms: i64::MAX,
            range_start_ms: 0,
            range_end_ms: max_ms,
            anchor_wall_ns: 0,
            anchor_media_ms: init_ms,
            audio_clock_ms: 0,
            audio_clock_wall_ns: 0,
            scrub: ScrubState::new(total - 1),
            config,
            total_dropped_frames: 0,
            last_kf_idx: 0,
            timecodes,
            keyframes,
        };
        ctrl.update_frame_cache(0);
        ctrl
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn clear_scrub(&mut self) {
        self.scrub.clear();
        self.tick_flags &= !TICK_FLAG_PENDING_SCRUB;
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn exact_frame_ms(&self, frame: u32) -> i64 {
        if let Timecodes::Vfr { timestamps_ms, .. } = &self.timecodes
            && let Some(&ms) = timestamps_ms.get(frame as usize)
        {
            return ms;
        }
        self.timecodes.frame_to_time_ms(frame, TimeType::Exact)
    }

    #[inline]
    #[must_use]
    pub const fn state(&self) -> PlayState {
        self.state
    }

    #[inline]
    #[must_use]
    pub const fn is_playing(&self) -> bool {
        !matches!(self.state, PlayState::Paused)
    }

    /// Returns the video timecode table used for frame/time conversion.
    #[inline]
    #[must_use]
    pub const fn timecodes(&self) -> &Timecodes {
        &self.timecodes
    }

    /// Returns the sorted, deduplicated 0-based keyframe indices.
    #[must_use]
    pub fn keyframes(&self) -> &[u32] {
        &self.keyframes
    }

    /// Replaces the active keyframe list (sorted and deduplicated).
    pub fn set_keyframes(&mut self, mut keyframes: Vec<u32>) {
        keyframes.sort_unstable();
        keyframes.dedup();
        self.keyframes = keyframes;
        self.last_kf_idx = 0;
    }

    /// Replaces provisional timing while keeping the playback state, master
    /// clock and user-selected range attached to the same media times.
    pub fn replace_timeline(
        &mut self,
        timecodes: Timecodes,
        total_frames: u32,
        keyframes: Vec<u32>,
        pts_ms: i64,
        frame: u32,
    ) {
        let old_end = self
            .timecodes
            .frame_to_time_ms(self.total_frames.saturating_sub(1), TimeType::End)
            .max(0);
        let old_time_ms = self.current_time_ms;
        let old_frame = self.current_frame;
        self.timecodes = timecodes;
        self.total_frames = total_frames.max(1);
        self.set_keyframes(keyframes);
        self.current_frame = frame.min(self.total_frames.saturating_sub(1));
        let pts = pts_ms.max(0);
        self.current_time_ms = pts;
        self.anchor_media_ms = pts;
        if self.is_playing() {
            self.anchor_wall_ns = UNANCHORED_WALL_NS;
            self.tick_flags |= TICK_FLAG_UNANCHORED;
        }
        if pts != old_time_ms || self.current_frame != old_frame {
            self.last_notified_frame = u32::MAX;
        }
        self.clear_scrub();
        self.scrub.max_frame = self.total_frames - 1;
        self.update_frame_cache(self.current_frame);
        if self.range_end_ms == old_end {
            self.range_end_ms = self
                .timecodes
                .frame_to_time_ms(self.total_frames - 1, TimeType::End)
                .max(0);
        }
        self.update_loop_bounds();
    }

    /// Converts a timestamp in milliseconds to the exact 0-based frame index.
    #[must_use]
    pub fn frame_for_time_ms(&self, ms: i64) -> u32 {
        self.timecodes
            .time_ms_to_frame(ms.max(0), TimeType::Exact)
            .min(self.total_frames.saturating_sub(1))
    }

    #[inline]
    #[must_use]
    pub const fn current_frame(&self) -> u32 {
        self.current_frame
    }

    #[inline]
    #[must_use]
    pub const fn current_time_ms(&self) -> i64 {
        self.current_time_ms
    }

    #[inline]
    #[must_use]
    pub const fn range_end_ms(&self) -> i64 {
        self.range_end_ms
    }

    #[inline]
    #[must_use]
    pub const fn total_dropped_frames(&self) -> u64 {
        self.total_dropped_frames
    }

    #[inline]
    #[must_use]
    pub const fn scrub_events_coalesced(&self) -> u64 {
        self.scrub.coalesced
    }

    #[inline]
    pub fn set_looping(&mut self, looping: bool) {
        self.looping = looping;
    }

    /// Returns the active playback speed multiplier (`1.0` = normal speed).
    #[inline]
    #[must_use]
    pub const fn speed(&self) -> f64 {
        self.config.speed
    }

    /// Sets the playback speed multiplier, snapping to the nearest value in
    /// [`ALLOWED_PLAYBACK_SPEEDS`] (`0.25`, `0.5`, `0.75`, `1.0`, `1.25`, `1.5`, `2.0`, `3.0`,
    /// `4.0`).
    ///
    /// If called mid-playback, reanchors the media clock at [`Self::current_time_ms`] so the
    /// next [`Self::tick`] resumes smoothly at the new rate with zero discontinuity.
    /// Returns the applied speed multiplier.
    pub fn set_speed(&mut self, speed: f64) -> f64 {
        let snapped = snap_playback_speed(speed);
        if snapped.to_bits() == self.config.speed.to_bits() {
            return snapped;
        }
        self.config.speed = snapped;
        self.speed_quarters = exact_speed_quarters(snapped);
        if self.is_playing() {
            self.anchor_media_ms = self.current_time_ms;
            self.anchor_wall_ns = UNANCHORED_WALL_NS;
            self.tick_flags |= TICK_FLAG_UNANCHORED;
            self.audio_master_active = false;
        }
        snapped
    }

    /// Sets the playback speed multiplier at `clock.now_ns()`, advancing the clock anchor up to
    /// `now_ns` at the previous speed before switching so mid-tick speed changes have zero jump
    /// and zero stall. Returns the applied speed multiplier.
    pub fn set_speed_at(&mut self, speed: f64, clock: &dyn Clock) -> f64 {
        let snapped = snap_playback_speed(speed);
        if snapped.to_bits() == self.config.speed.to_bits() {
            return snapped;
        }
        if self.is_playing() {
            let now_ns = clock.now_ns();
            if (self.tick_flags & TICK_FLAG_UNANCHORED) != 0 {
                self.reanchor(now_ns, self.current_time_ms);
            } else {
                let wall_delta_ns = now_ns.saturating_sub(self.anchor_wall_ns);
                let elapsed_ms =
                    Self::elapsed_ms_from_ns(wall_delta_ns, self.config.speed, self.speed_quarters);
                let media_ms = self
                    .anchor_media_ms
                    .saturating_add(elapsed_ms)
                    .min(self.range_end_ms);
                self.current_time_ms = media_ms.max(self.current_time_ms);
                self.reanchor(now_ns, self.current_time_ms);
            }
            self.audio_master_active = false;
        }
        self.config.speed = snapped;
        self.speed_quarters = exact_speed_quarters(snapped);
        snapped
    }

    /// Steps playback speed up to the next entry in [`ALLOWED_PLAYBACK_SPEEDS`] (max `4.0`).
    pub fn speed_up(&mut self) -> f64 {
        let next = next_speed_step(self.config.speed, true);
        self.set_speed(next)
    }

    /// Steps playback speed down to the previous entry in [`ALLOWED_PLAYBACK_SPEEDS`] (min `0.25`).
    pub fn speed_down(&mut self) -> f64 {
        let next = next_speed_step(self.config.speed, false);
        self.set_speed(next)
    }

    /// Resets playback speed to [`DEFAULT_PLAYBACK_SPEED`] (`1.0`).
    pub fn reset_speed(&mut self) -> f64 {
        self.set_speed(DEFAULT_PLAYBACK_SPEED)
    }

    /// Steps playback speed up at `clock.now_ns()` without discontinuity.
    pub fn speed_up_at(&mut self, clock: &dyn Clock) -> f64 {
        let next = next_speed_step(self.config.speed, true);
        self.set_speed_at(next, clock)
    }

    /// Steps playback speed down at `clock.now_ns()` without discontinuity.
    pub fn speed_down_at(&mut self, clock: &dyn Clock) -> f64 {
        let next = next_speed_step(self.config.speed, false);
        self.set_speed_at(next, clock)
    }

    /// Resets playback speed to `1.0` at `clock.now_ns()` without discontinuity.
    pub fn reset_speed_at(&mut self, clock: &dyn Clock) -> f64 {
        self.set_speed_at(DEFAULT_PLAYBACK_SPEED, clock)
    }

    /// Starts full-video playback from the current position (or restarts from frame 0 if at EOF).
    pub fn play(&mut self, clock: &dyn Clock) {
        let end_ms = self
            .timecodes
            .frame_to_time_ms(self.total_frames.saturating_sub(1), TimeType::End)
            .max(0);
        self.range_start_ms = 0;
        self.range_end_ms = end_ms;
        self.loop_start_frame = 0;
        self.loop_end_frame = self.total_frames.saturating_sub(1);
        if self.current_time_ms >= end_ms {
            self.current_frame = 0;
            self.current_time_ms = self.timecodes.frame_to_time_ms(0, TimeType::Exact).max(0);
            self.clear_scrub();
            self.update_frame_cache(0);
        } else {
            self.update_frame_cache(self.current_frame);
        }
        self.state = PlayState::Playing;
        self.reanchor(clock.now_ns(), self.current_time_ms);
    }

    /// Pauses playback at the current frame.
    pub fn pause(&mut self) {
        self.state = PlayState::Paused;
        self.audio_master_active = false;
    }

    /// Toggles between playing and paused.
    pub fn toggle_play(&mut self, clock: &dyn Clock) {
        if self.is_playing() {
            self.pause();
        } else {
            self.play(clock);
        }
    }

    /// Plays a single subtitle line `[start_ms, end_ms]` (optionally looping).
    pub fn play_line(&mut self, start_ms: i64, end_ms: i64, looping: bool, clock: &dyn Clock) {
        self.start_range(PlayState::PlayingLine, start_ms, end_ms, looping, clock);
    }

    /// Plays an arbitrary `[start_ms, end_ms]` range (optionally looping).
    pub fn play_range(&mut self, start_ms: i64, end_ms: i64, looping: bool, clock: &dyn Clock) {
        self.start_range(PlayState::PlayingRange, start_ms, end_ms, looping, clock);
    }

    fn start_range(
        &mut self,
        mode: PlayState,
        start_ms: i64,
        end_ms: i64,
        looping: bool,
        clock: &dyn Clock,
    ) {
        let s = start_ms.max(0);
        let e = end_ms.max(s);
        self.range_start_ms = s;
        self.range_end_ms = e;
        self.looping = looping;
        self.state = mode;
        let frame = self.clamp_frame(self.timecodes.time_ms_to_frame(s, TimeType::Start));
        self.current_frame = frame;
        self.current_time_ms = s;
        self.clear_scrub();
        self.audio_master_active = false;
        self.update_frame_cache(frame);
        self.update_loop_bounds();
        self.reanchor(clock.now_ns(), s);
    }

    /// Updates the active playback range end timestamp (`end_ms`) without restarting playback.
    ///
    /// When non-looping playback has already reached or passed the updated end (or `end_ms` is at
    /// or before the range start), playback pauses immediately.
    pub fn set_range_end_ms(&mut self, end_ms: i64, clock: &dyn Clock) {
        let clamped = end_ms.max(self.range_start_ms);
        self.range_end_ms = clamped;
        self.update_loop_bounds();
        if self.is_playing() && !self.looping {
            let elapsed_ms = if self.anchor_wall_ns == UNANCHORED_WALL_NS {
                0
            } else {
                let wall_delta = clock.now_ns().saturating_sub(self.anchor_wall_ns);
                Self::elapsed_ms_from_ns(wall_delta, self.config.speed, self.speed_quarters)
            };
            let cur_ms = self
                .current_time_ms
                .max(self.anchor_media_ms.saturating_add(elapsed_ms));
            if clamped <= self.range_start_ms || cur_ms >= clamped {
                self.state = PlayState::Paused;
                self.audio_master_active = false;
            }
        }
    }

    /// Steps forward or backward by `delta` frames (typically `+1` or `-1`) and pauses so the
    /// video clock stays synchronized with stopped audio.
    pub fn step_frame(&mut self, delta: i32) {
        self.pause();
        let next = i64::from(self.current_frame) + i64::from(delta);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let clamped = next.clamp(0, i64::from(self.total_frames.saturating_sub(1))) as u32;
        self.seek_frame(clamped);
    }

    /// Steps by `delta` frames while guaranteeing playback is paused, returning the resulting frame.
    pub fn step_frame_paused(&mut self, delta: i32) -> u32 {
        self.step_frame(delta);
        self.current_frame
    }

    #[cold]
    #[inline(never)]
    fn seek_frame_slow(&mut self) {
        if (self.tick_flags & TICK_FLAG_PENDING_SCRUB) != 0 {
            self.scrub.pending_kind = SCRUB_NONE;
        }
        if self.is_playing() {
            self.anchor_wall_ns = UNANCHORED_WALL_NS;
            self.tick_flags = TICK_FLAG_CACHE_STALE | TICK_FLAG_UNANCHORED;
        } else {
            self.tick_flags = TICK_FLAG_CACHE_STALE;
        }
    }

    #[cold]
    #[inline(never)]
    fn scrub_transition_cold(&mut self, new_kind: u8) {
        self.scrub.coalesced += u64::from(self.scrub.pending_kind != SCRUB_NONE);
        self.scrub.pending_kind = new_kind;
        self.tick_flags |= TICK_FLAG_PENDING_SCRUB;
    }

    /// Seeks immediately to `frame`.
    #[inline]
    pub fn seek_frame(&mut self, frame: u32) {
        let f = frame.min(self.total_frames - 1);
        let pts_ms = self.timecodes.frame_to_time_ms(f, TimeType::Exact).max(0);
        self.current_frame = f;
        self.current_time_ms = pts_ms;
        self.anchor_media_ms = pts_ms;
        self.audio_master_active = false;
        if self.is_playing() || self.tick_flags != TICK_FLAG_CACHE_STALE {
            self.seek_frame_slow();
        }
    }

    /// Seeks immediately to `time_ms` using VFR [`Timecodes`].
    #[inline]
    pub fn seek_time_ms(&mut self, time_ms: i64) {
        let f = self.clamp_frame(
            self.timecodes
                .time_ms_to_frame(time_ms.max(0), TimeType::Exact),
        );
        self.seek_frame(f);
    }

    #[cold]
    #[inline(never)]
    fn seek_keyframe_search_cold(&mut self, forward: bool, cur: u32) -> u32 {
        let len = self.keyframes.len();
        if forward {
            let pos = self.keyframes.partition_point(|&kf| kf <= cur);
            if pos < len {
                self.last_kf_idx = pos;
                self.keyframes[pos]
            } else {
                self.last_kf_idx = len - 1;
                self.total_frames.saturating_sub(1)
            }
        } else {
            let pos = self.keyframes.partition_point(|&kf| kf < cur);
            if pos > 0 {
                self.last_kf_idx = pos - 1;
                self.keyframes[pos - 1]
            } else {
                self.last_kf_idx = 0;
                0
            }
        }
    }

    /// Seeks to the next or previous video keyframe relative to [`Self::current_frame`].
    #[inline]
    pub fn seek_keyframe(&mut self, forward: bool) -> u32 {
        let kfs = self.keyframes.as_slice();
        if kfs.is_empty() {
            return self.current_frame;
        }
        let cur = self.current_frame;
        let idx = self.last_kf_idx;
        let target = if kfs.get(idx) == Some(&cur) {
            if forward {
                let next = idx + 1;
                if let Some(&kf) = kfs.get(next) {
                    self.last_kf_idx = next;
                    kf
                } else {
                    self.total_frames.saturating_sub(1)
                }
            } else if idx > 0 {
                let prev = idx - 1;
                if let Some(&kf) = kfs.get(prev) {
                    self.last_kf_idx = prev;
                    kf
                } else {
                    0
                }
            } else {
                0
            }
        } else {
            self.seek_keyframe_search_cold(forward, cur)
        };
        self.seek_frame(target);
        self.current_frame
    }

    /// Seeks to the start frame of a subtitle line at `start_ms`.
    #[inline]
    pub fn seek_line_start(&mut self, start_ms: i64) {
        let f = self.clamp_frame(
            self.timecodes
                .time_ms_to_frame(start_ms.max(0), TimeType::Start),
        );
        self.seek_frame(f);
    }

    /// Seeks to the last visible frame of a subtitle line ending at `end_ms`
    /// (Aegisub `video/jump/end`).
    #[inline]
    pub fn seek_line_end(&mut self, end_ms: i64) {
        let f = self.clamp_frame(
            self.timecodes
                .time_ms_to_frame(end_ms.max(0), TimeType::End),
        );
        self.seek_frame(f);
    }

    /// Queues a scrub-bar seek to `frame`, coalescing multiple rapid scrub events into the latest
    /// target with **0 heap allocations** (applied on the next [`Self::tick`] or
    /// [`Self::commit_scrub`]).
    #[inline(always)]
    #[allow(clippy::inline_always)]
    pub fn scrub_to_frame(&mut self, frame: u32) {
        self.scrub.pending_frame = frame;
        if self.scrub.pending_kind == SCRUB_FRAME {
            self.scrub.coalesced = self.scrub.coalesced.wrapping_add(1);
        } else {
            self.scrub_transition_cold(SCRUB_FRAME);
        }
    }

    /// Pauses active playback and queues a zero-allocation seekbar scrub to `frame`.
    ///
    /// Prevents audio restarts during interactive seekbar drags until playback is explicitly
    /// resumed on drag end.
    #[inline]
    pub fn scrub_to_frame_paused(&mut self, frame: u32) {
        self.pause();
        self.scrub_to_frame(frame);
    }

    /// Pauses active playback and queues a coalesced scrub target by timestamp `time_ms`.
    #[inline]
    pub fn scrub_to_time_ms_paused(&mut self, time_ms: i64) {
        self.pause();
        self.scrub_to_time_ms(time_ms);
    }

    /// Queues a scrub-bar seek by timestamp `time_ms`, coalescing rapid events.
    ///
    /// Timecode resolution is deferred until the scrub is applied in [`Self::tick`] or
    /// [`Self::commit_scrub`].
    #[inline(always)]
    #[allow(clippy::inline_always)]
    pub fn scrub_to_time_ms(&mut self, time_ms: i64) {
        self.scrub.pending_time_ms = time_ms;
        if self.scrub.pending_kind == SCRUB_TIME_MS {
            self.scrub.coalesced = self.scrub.coalesced.wrapping_add(1);
        } else {
            self.scrub_transition_cold(SCRUB_TIME_MS);
        }
    }

    /// Resolves and clears any pending scrub target into a clamped frame index.
    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn take_pending_scrub(&mut self) -> Option<u32> {
        match self.scrub.pending_kind {
            SCRUB_NONE => None,
            SCRUB_FRAME => {
                self.scrub.pending_kind = SCRUB_NONE;
                self.tick_flags &= !TICK_FLAG_PENDING_SCRUB;
                Some(self.clamp_frame(self.scrub.pending_frame))
            }
            _ => {
                self.scrub.pending_kind = SCRUB_NONE;
                self.tick_flags &= !TICK_FLAG_PENDING_SCRUB;
                let ms = self.scrub.pending_time_ms.max(0);
                Some(self.clamp_frame(self.timecodes.time_ms_to_frame(ms, TimeType::Exact)))
            }
        }
    }

    /// Applies any pending coalesced scrub target immediately, returning `Some(frame)` if a scrub
    /// was pending.
    #[inline]
    pub fn commit_scrub(&mut self, clock: &dyn Clock) -> Option<u32> {
        let target = self.take_pending_scrub()?;
        let pts_ms = self
            .timecodes
            .frame_to_time_ms(target, TimeType::Exact)
            .max(0);
        self.current_frame = target;
        self.current_time_ms = pts_ms;
        self.anchor_media_ms = pts_ms;
        self.audio_master_active = false;
        self.tick_flags |= TICK_FLAG_CACHE_STALE;
        if self.is_playing() {
            self.update_frame_cache_with_start(target, pts_ms);
            self.reanchor(clock.now_ns(), pts_ms);
        }
        Some(target)
    }

    /// Reports the latest audio master clock position `(audio_ms, now_ns)` for A/V sync.
    #[inline]
    pub fn update_audio_clock(&mut self, audio_ms: i64, now_ns: u64) {
        self.audio_master_active = true;
        self.audio_clock_ms = audio_ms;
        self.audio_clock_wall_ns = now_ns;
    }

    #[cold]
    #[inline(never)]
    #[allow(clippy::cast_possible_truncation)]
    fn elapsed_ms_from_ns_cold(delta_ns: u64, speed: f64, speed_quarters: u32) -> i64 {
        if speed_quarters != 0 {
            let scaled = (u128::from(delta_ns) * u128::from(speed_quarters)) / 4_000_000;
            return i64::try_from(scaled).unwrap_or(i64::MAX);
        }
        if !speed.is_finite() || speed <= 0.0 {
            return 0;
        }
        let raw = (delta_ns as f64) * 1e-6 * speed;
        if !raw.is_finite() || raw >= 9_223_372_036_854_775_808.0 {
            i64::MAX
        } else if raw <= 0.0 {
            0
        } else {
            raw as i64
        }
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn elapsed_ms_from_ns(delta_ns: u64, speed: f64, speed_quarters: u32) -> i64 {
        if speed_quarters == 4 {
            return (delta_ns / 1_000_000).cast_signed();
        }
        if speed_quarters != 0 && delta_ns <= u64::MAX / 16 {
            return ((delta_ns * u64::from(speed_quarters)) / 4_000_000).cast_signed();
        }
        Self::elapsed_ms_from_ns_cold(delta_ns, speed, speed_quarters)
    }

    #[inline]
    fn apply_pending_scrub(&mut self, playing: bool, now_ns: u64) -> bool {
        let Some(target) = self.take_pending_scrub() else {
            return false;
        };
        let mut present = false;
        if target != self.current_frame {
            let pts_ms = self
                .timecodes
                .frame_to_time_ms(target, TimeType::Exact)
                .max(0);
            self.current_frame = target;
            self.current_time_ms = pts_ms;
            if playing {
                self.update_frame_cache_with_start(target, pts_ms);
            } else {
                self.tick_flags |= TICK_FLAG_CACHE_STALE;
            }
            present = true;
        }
        if playing {
            self.audio_master_active = false;
            self.reanchor(now_ns, self.current_time_ms);
        }
        present
    }

    #[cold]
    #[inline(never)]
    fn prepare_tick_slow(&mut self, playing: bool, now_ns: u64) -> bool {
        let mut present = false;
        if (self.tick_flags & TICK_FLAG_PENDING_SCRUB) != 0 {
            present = self.apply_pending_scrub(playing, now_ns);
        }
        if playing {
            if (self.tick_flags & TICK_FLAG_UNANCHORED) != 0 {
                self.reanchor(now_ns, self.anchor_media_ms);
            }
            if (self.tick_flags & TICK_FLAG_CACHE_STALE) != 0 {
                self.update_frame_cache(self.current_frame);
            }
        }
        present
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn apply_audio_drift(&mut self, now_ns: u64, mut target_ms: i64) -> i64 {
        let audio_wall_delta = now_ns.saturating_sub(self.audio_clock_wall_ns);
        let audio_age_ms = if audio_wall_delta == 0 {
            0
        } else {
            Self::elapsed_ms_from_ns(audio_wall_delta, self.config.speed, self.speed_quarters)
        };
        let expected_audio_ms = self.audio_clock_ms.saturating_add(audio_age_ms);
        let drift = expected_audio_ms.saturating_sub(target_ms);
        let max_step = self.config.max_drift_step_ms;
        let deadband = self.config.drift_deadband_ms.max(0);
        if max_step > 0 && drift.saturating_abs() > deadband {
            let step = drift.clamp(-max_step, max_step);
            let adjusted = target_ms.saturating_add(step).max(self.current_time_ms);
            let applied = adjusted.saturating_sub(target_ms);
            target_ms = adjusted;
            self.anchor_media_ms = self.anchor_media_ms.saturating_add(applied);
        }
        target_ms
    }

    #[cold]
    #[inline(never)]
    fn handle_range_end_cold(&mut self, now_ns: u64, target_ms: i64) -> (i64, bool, bool) {
        if self.looping && self.range_end_ms > self.range_start_ms {
            let span = self.range_end_ms - self.range_start_ms;
            let wrapped = self.range_start_ms + ((target_ms - self.range_start_ms) % span);
            self.audio_master_active = false;
            self.reanchor(now_ns, wrapped);
            (wrapped, true, false)
        } else {
            self.state = PlayState::Paused;
            self.audio_master_active = false;
            (self.range_end_ms, false, true)
        }
    }

    #[cold]
    #[inline(never)]
    fn finish_range_stop_cold(&mut self, new_ms: i64, reached_end: bool) -> (bool, u32, bool) {
        let stop_frame = if self.range_end_ms > self.range_start_ms {
            self.clamp_frame(
                self.timecodes
                    .time_ms_to_frame(self.range_end_ms, TimeType::End),
            )
            .max(self.loop_start_frame)
        } else {
            self.current_frame
        };
        self.current_time_ms = new_ms;
        if stop_frame <= self.current_frame {
            return (false, 0, reached_end);
        }
        let delta = stop_frame - self.current_frame;
        let dropped_in_tick = if delta > 1
            && new_ms.saturating_sub(self.exact_frame_ms(self.current_frame))
                >= self.config.drop_threshold_ms
        {
            let d = delta - 1;
            self.total_dropped_frames += u64::from(d);
            d
        } else {
            0
        };
        self.current_frame = stop_frame;
        self.update_frame_cache(stop_frame);
        (true, dropped_in_tick, reached_end)
    }

    #[cold]
    #[inline(never)]
    fn finish_range_end_cold(&mut self, now_ns: u64, target_ms: i64) -> (bool, u32, bool) {
        let (new_ms, did_wrap, reached_end) = self.handle_range_end_cold(now_ns, target_ms);
        if !did_wrap {
            return self.finish_range_stop_cold(new_ms, reached_end);
        }
        if new_ms < self.next_frame_start_ms {
            self.current_time_ms = new_ms;
            (false, 0, reached_end)
        } else if new_ms < self.after_next_frame_start_ms
            && self.current_frame + 1 < self.total_frames
        {
            let next_f = self.current_frame + 1;
            self.current_frame = next_f;
            self.current_time_ms = new_ms;
            self.next_frame_start_ms = self.after_next_frame_start_ms;
            self.after_next_frame_start_ms = if next_f + 2 < self.total_frames {
                self.exact_frame_ms(next_f + 2)
            } else {
                i64::MAX
            };
            (true, 0, reached_end)
        } else {
            let (adv_present, adv_dropped) = self.advance_general_cold(new_ms, did_wrap);
            (adv_present, adv_dropped, reached_end)
        }
    }

    #[cold]
    #[inline(never)]
    fn advance_general_cold(&mut self, target_ms: i64, did_wrap: bool) -> (bool, u32) {
        let mut target_frame = self.clamp_frame(
            self.timecodes
                .time_ms_to_frame(target_ms.max(0), TimeType::Exact),
        );
        if did_wrap {
            target_frame = target_frame.max(self.loop_start_frame);
        } else {
            target_frame = target_frame.max(self.current_frame);
        }

        if target_frame == self.current_frame {
            self.current_time_ms = target_ms;
            return (false, 0);
        }
        let mut dropped_in_tick = 0u32;
        let delta = target_frame.saturating_sub(self.current_frame);
        if delta > 1
            && target_ms.saturating_sub(self.exact_frame_ms(self.current_frame))
                >= self.config.drop_threshold_ms
        {
            dropped_in_tick = delta - 1;
            self.total_dropped_frames += u64::from(dropped_in_tick);
        }
        self.current_frame = target_frame;
        self.current_time_ms = target_ms;
        self.update_frame_cache(target_frame);
        (true, dropped_in_tick)
    }

    #[cold]
    #[inline(never)]
    fn fill_decode_queue_wrap_cold(
        start_f: u32,
        loop_start: u32,
        loop_end: u32,
        out: &mut [u32],
    ) -> usize {
        let mut f = if start_f < loop_start || start_f > loop_end {
            loop_start
        } else {
            start_f
        };
        for slot in out.iter_mut() {
            *slot = f;
            f = if f >= loop_end { loop_start } else { f + 1 };
        }
        out.len()
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn fill_decode_queue(&self, playing: bool, decode_queue_out: &mut [u32]) -> usize {
        let depth = self.prefetch_depth.min(decode_queue_out.len());
        if depth == 0 {
            return 0;
        }
        let start_f = self.current_frame;
        if self.looping && playing {
            let loop_start = self.loop_start_frame;
            let loop_end = self.loop_end_frame;
            if start_f >= loop_start
                && u64::from(start_f) + (depth as u64) - 1 <= u64::from(loop_end)
            {
                let out = &mut decode_queue_out[..depth];
                if depth == 4 {
                    out[0] = start_f;
                    out[1] = start_f + 1;
                    out[2] = start_f + 2;
                    out[3] = start_f + 3;
                    return 4;
                }
                for (offset, slot) in out.iter_mut().enumerate() {
                    #[allow(clippy::cast_possible_truncation)]
                    {
                        *slot = start_f + offset as u32;
                    }
                }
                depth
            } else {
                Self::fill_decode_queue_wrap_cold(
                    start_f,
                    loop_start,
                    loop_end,
                    &mut decode_queue_out[..depth],
                )
            }
        } else {
            let max_frame = self.total_frames - 1;
            let avail = ((max_frame - start_f) as usize + 1).min(depth);
            for (offset, slot) in decode_queue_out[..avail].iter_mut().enumerate() {
                #[allow(clippy::cast_possible_truncation)]
                {
                    *slot = start_f + offset as u32;
                }
            }
            avail
        }
    }

    /// Advances playback by one UI/render tick, returning the frame to present, drop count,
    /// ahead-of-time decode requests (written into `decode_queue_out`), and audio-view position
    /// notification. **Zero heap allocations**, `< 200 ns`.
    #[inline]
    pub fn tick(&mut self, clock: &dyn Clock, decode_queue_out: &mut [u32]) -> TickDecision {
        let mut present_frame = false;
        let mut dropped_in_tick = 0u32;
        let mut reached_end = false;
        let playing = self.is_playing();
        let now_ns = if playing { clock.now_ns() } else { 0 };

        // 1. Handle rare pending scrub, unanchored clock, or stale frame cache in one check.
        if self.tick_flags != 0 {
            present_frame = self.prepare_tick_slow(playing, now_ns);
        }

        // 2. Advance media clock if playing.
        if playing {
            let wall_delta_ns = now_ns.saturating_sub(self.anchor_wall_ns);
            let elapsed_ms = if self.speed_quarters == 4 {
                (wall_delta_ns / 1_000_000).cast_signed()
            } else {
                Self::elapsed_ms_from_ns(wall_delta_ns, self.config.speed, self.speed_quarters)
            };
            let mut target_ms = self.anchor_media_ms.saturating_add(elapsed_ms);

            // A/V sync drift correction against audio master clock when active.
            if self.audio_master_active {
                target_ms = self.apply_audio_drift(now_ns, target_ms);
            }

            // Handle range end / looping (re-anchoring wall clock cleanly on wrap).
            if target_ms < self.next_frame_start_ms.min(self.range_end_ms) {
                // Fast path 1: still on the same frame and strictly before range end.
                self.current_time_ms = target_ms;
            } else if target_ms >= self.range_end_ms {
                let (adv_present, adv_dropped, ended) =
                    self.finish_range_end_cold(now_ns, target_ms);
                present_frame |= adv_present;
                dropped_in_tick = adv_dropped;
                reached_end = ended;
            } else if target_ms < self.after_next_frame_start_ms
                && self.current_frame + 1 < self.total_frames
            {
                // Fast path 2: advanced by exactly +1 frame — O(1) shift of 3-point cache.
                let next_f = self.current_frame + 1;
                self.current_frame = next_f;
                self.current_time_ms = target_ms;
                self.next_frame_start_ms = self.after_next_frame_start_ms;
                self.after_next_frame_start_ms = if next_f + 2 < self.total_frames {
                    self.exact_frame_ms(next_f + 2)
                } else {
                    i64::MAX
                };
                present_frame = true;
            } else {
                let (adv_present, adv_dropped) = self.advance_general_cold(target_ms, false);
                present_frame |= adv_present;
                dropped_in_tick = adv_dropped;
            }
        }

        // 3. Schedule ahead-of-time decode requests into caller's slice (0 allocations, 0 divs).
        let playing_now = playing && !reached_end;
        let req_count = self.fill_decode_queue(playing_now, decode_queue_out);

        // 4. Emit audio-view position update when frame or play state changed.
        let audio_position = if self.current_frame != self.last_notified_frame
            || playing_now != self.last_notified_playing
        {
            self.last_notified_frame = self.current_frame;
            self.last_notified_playing = playing_now;
            Some(AudioViewPosition {
                frame: self.current_frame,
                time_ms: self.current_time_ms,
                is_playing: playing_now,
            })
        } else {
            None
        };

        TickDecision {
            current_frame: self.current_frame,
            current_time_ms: self.current_time_ms,
            present_frame,
            dropped_in_tick,
            decode_request_count: req_count,
            audio_position,
            reached_end,
        }
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn reanchor(&mut self, wall_ns: u64, media_ms: i64) {
        self.anchor_wall_ns = wall_ns;
        self.anchor_media_ms = media_ms;
        self.tick_flags &= !TICK_FLAG_UNANCHORED;
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn update_frame_cache(&mut self, frame: u32) {
        let cur_ms = self.exact_frame_ms(frame);
        self.update_frame_cache_with_start(frame, cur_ms);
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn update_frame_cache_with_start(&mut self, frame: u32, cur_ms: i64) {
        let _ = cur_ms;
        self.tick_flags &= !TICK_FLAG_CACHE_STALE;
        self.next_frame_start_ms = if frame + 1 < self.total_frames {
            self.exact_frame_ms(frame + 1)
        } else {
            i64::MAX
        };
        self.after_next_frame_start_ms = if frame + 2 < self.total_frames {
            self.exact_frame_ms(frame + 2)
        } else {
            i64::MAX
        };
    }

    #[inline]
    fn update_loop_bounds(&mut self) {
        let loop_start = self.clamp_frame(
            self.timecodes
                .time_ms_to_frame(self.range_start_ms, TimeType::Start),
        );
        let loop_end = self
            .clamp_frame(self.timecodes.time_ms_to_frame(
                self.range_end_ms.saturating_sub(1).max(self.range_start_ms),
                TimeType::Exact,
            ))
            .max(loop_start);
        self.loop_start_frame = loop_start;
        self.loop_end_frame = loop_end;
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    const fn clamp_frame(&self, frame: u32) -> u32 {
        if frame < self.scrub.max_frame {
            frame
        } else {
            self.scrub.max_frame
        }
    }
}

fn next_speed_step(current: f64, up: bool) -> f64 {
    let snapped = snap_playback_speed(current);
    let idx = ALLOWED_PLAYBACK_SPEEDS
        .iter()
        .position(|&s| s.to_bits() == snapped.to_bits())
        .unwrap_or(3);
    let target_idx = if up {
        (idx + 1).min(ALLOWED_PLAYBACK_SPEEDS.len() - 1)
    } else {
        idx.saturating_sub(1)
    };
    ALLOWED_PLAYBACK_SPEEDS[target_idx]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    struct FakeClock(Cell<u64>);
    impl FakeClock {
        fn new(ns: u64) -> Self {
            Self(Cell::new(ns))
        }
        fn advance_ms(&self, ms: u64) {
            self.0.set(self.0.get() + ms * 1_000_000);
        }
        fn advance_ns(&self, ns: u64) {
            self.0.set(self.0.get() + ns);
        }
    }
    impl Clock for FakeClock {
        fn now_ns(&self) -> u64 {
            self.0.get()
        }
    }

    #[test]
    fn elapsed_ms_u64_fast_path_matches_u128_reference() {
        let deltas = [
            0u64,
            1,
            999_999,
            1_000_000,
            16_666_666,
            1_000_000_000,
            u64::MAX / 8 - 1,
            u64::MAX / 8,
            u64::MAX / 8 + 1,
            u64::MAX,
        ];
        for &speed in &ALLOWED_PLAYBACK_SPEEDS {
            let sq = exact_speed_quarters(speed);
            for &delta_ns in &deltas {
                let got = PlaybackController::elapsed_ms_from_ns(delta_ns, speed, sq);
                let ref_scaled = (u128::from(delta_ns) * u128::from(sq)) / 4_000_000;
                let want = i64::try_from(ref_scaled).unwrap_or(i64::MAX);
                assert_eq!(got, want, "mismatch at speed={speed} delta_ns={delta_ns}");
            }
        }
    }

    #[test]
    fn play_loop_step_keyframes_scrub_coalescing_and_av_sync() {
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let kfs = vec![0, 24, 48, 96, 144];
        let mut pb = PlaybackController::new(tc, 240, kfs, PlaybackConfig::default());
        let clk = FakeClock::new(0);
        let mut queue = [0u32; 4];

        // Play line with loop
        pb.play_line(1_000, 1_500, true, &clk);
        let d0 = pb.tick(&clk, &mut queue);
        assert_eq!(d0.decode_request_count, 4);
        assert!(d0.audio_position.is_some());

        // Advance 43 ms -> forward progress from frame 24 to 25, no drops
        clk.advance_ms(43);
        let d1 = pb.tick(&clk, &mut queue);
        assert!(d1.present_frame);
        assert_eq!(d1.dropped_in_tick, 0);

        // Large stall -> frame drop kicks in
        clk.advance_ms(200);
        let d2 = pb.tick(&clk, &mut queue);
        assert!(d2.dropped_in_tick > 0);
        assert!(pb.total_dropped_frames() > 0);

        // Audio master clock drift pull
        pb.update_audio_clock(pb.current_time_ms() + 30, clk.now_ns());
        clk.advance_ms(16);
        let _ = pb.tick(&clk, &mut queue);

        // Loop wrap-around
        clk.advance_ms(400);
        let d3 = pb.tick(&clk, &mut queue);
        assert!(!d3.reached_end);
        assert!(pb.is_playing());
        assert!(pb.current_time_ms() >= 1_000 && pb.current_time_ms() < 1_500);

        // Keyframe navigation & step
        pb.pause();
        pb.seek_frame(30);
        assert_eq!(pb.seek_keyframe(true), 48);
        assert_eq!(pb.seek_keyframe(false), 24);
        pb.step_frame(1);
        assert_eq!(pb.current_frame(), 25);
        pb.step_frame(-1);
        assert_eq!(pb.current_frame(), 24);

        // Scrub coalescing
        for f in 10..110u32 {
            pb.scrub_to_frame(f);
        }
        assert_eq!(pb.scrub_events_coalesced(), 99);
        let d_scrub = pb.tick(&clk, &mut queue);
        assert_eq!(d_scrub.current_frame, 109);
        assert!(d_scrub.present_frame);
    }

    #[test]
    fn seek_line_start_and_end_land_on_correct_frames_23_976() {
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let mut pb = PlaybackController::new(tc.clone(), 5_000, vec![0], PlaybackConfig::default());
        // 57.90 s is inside frame 1388 (57.891 s); the line first shows on frame 1389.
        pb.seek_line_start(57_900);
        assert_eq!(pb.current_frame(), 1_389);
        assert!(pb.current_time_ms() >= 57_900);
        // The old behaviour (exact frame containing the time) is one frame early.
        pb.seek_time_ms(57_900);
        assert_eq!(pb.current_frame(), 1_388);
        // A start exactly on a frame boundary keeps that frame; line start 0 is frame 0.
        let boundary = tc.frame_to_time_ms(1_389, TimeType::Exact);
        pb.seek_line_start(boundary);
        assert_eq!(pb.current_frame(), 1_389);
        pb.seek_line_start(0);
        assert_eq!(pb.current_frame(), 0);

        // seek_line_end lands on last frame strictly before end_ms.
        pb.seek_line_end(boundary);
        assert_eq!(pb.current_frame(), 1_388);
    }

    #[test]
    fn seek_frame_and_replace_timeline_while_playing_reanchor_clock() {
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let mut pb = PlaybackController::new(tc, 240, vec![0, 50, 300], PlaybackConfig::default());
        let clk = FakeClock::new(0);
        let mut queue = [0u32; 4];

        pb.play(&clk);
        clk.advance_ms(5_000);
        pb.seek_frame(0);
        let d1 = pb.tick(&clk, &mut queue);
        assert_eq!(d1.current_time_ms, 0);
        clk.advance_ms(16);
        let d2 = pb.tick(&clk, &mut queue);
        assert_eq!(d2.current_time_ms, 16);

        // replace_timeline while playing reanchors to new pts_ms and notifies audio position.
        let tc2 = Timecodes::from_cfr(30_000, 1_001).expect("cfr30");
        let cur = pb.current_frame();
        pb.replace_timeline(tc2, 240, vec![0], 500, cur);
        let d3 = pb.tick(&clk, &mut queue);
        assert_eq!(d3.current_time_ms, 500);
        assert!(d3.audio_position.is_some());
        clk.advance_ms(16);
        let d4 = pb.tick(&clk, &mut queue);
        assert_eq!(d4.current_time_ms, 516);
    }

    #[test]
    fn seek_keyframe_clamps_and_frame_for_time_ms_saturates() {
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let mut pb = PlaybackController::new(tc, 100, vec![0, 50, 150], PlaybackConfig::default());
        pb.seek_frame(50);
        assert_eq!(pb.seek_keyframe(true), pb.current_frame());
        assert_eq!(pb.current_frame(), 99);
        assert_eq!(pb.frame_for_time_ms(i64::MAX), 99);
        assert_eq!(pb.frame_for_time_ms(i64::from(u32::MAX) * 10 + 100), 99);
    }

    #[test]
    fn loop_wrap_clears_stale_audio_master_clock() {
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let mut pb = PlaybackController::new(tc, 240, vec![0], PlaybackConfig::default());
        let clk = FakeClock::new(0);
        let mut queue = [0u32; 4];

        pb.play_line(1_000, 1_500, true, &clk);
        clk.advance_ms(490);
        pb.update_audio_clock(1_490, clk.now_ns());
        let _ = pb.tick(&clk, &mut queue);
        // Advance 20 ms -> wraps from 1510 to 1010 and clears stale audio master clock.
        clk.advance_ms(20);
        let d_wrap = pb.tick(&clk, &mut queue);
        assert_eq!(d_wrap.current_time_ms, 1_010);
        // Next tick must advance cleanly by 16 ms without being pulled toward 1526 ms.
        clk.advance_ms(16);
        let d_next = pb.tick(&clk, &mut queue);
        assert_eq!(d_next.current_time_ms, 1_026);
    }

    #[test]
    fn play_range_on_keyframe_does_not_jump_backwards_on_tick1() {
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let kf_ms = tc.frame_to_time_ms(24, TimeType::Start);
        let mut pb = PlaybackController::new(tc, 240, vec![0, 24], PlaybackConfig::default());
        let clk = FakeClock::new(0);
        let mut queue = [0u32; 4];

        pb.play_range(kf_ms, kf_ms + 2_000, false, &clk);
        assert_eq!(pb.current_frame(), 24);
        let d0 = pb.tick(&clk, &mut queue);
        assert_eq!(d0.current_frame, 24);
        clk.advance_ms(16);
        let d1 = pb.tick(&clk, &mut queue);
        assert_eq!(d1.current_frame, 24);
    }

    #[test]
    fn negative_drift_invalid_speed_and_eof_play_are_safe() {
        let vfr = Timecodes::from_vfr_ms(vec![100, 142, 183, 225]).expect("vfr");
        let mut pb = PlaybackController::new(
            vfr,
            4,
            vec![0],
            PlaybackConfig {
                max_drift_step_ms: -5,
                speed: f64::NAN,
                ..PlaybackConfig::default()
            },
        );
        // Initialized from frame 0 PTS.
        assert_eq!(pb.current_time_ms(), 100);

        let clk = FakeClock::new(0);
        let mut queue = [0u32; 4];
        pb.play(&clk);
        // Negative drift does not panic or pull video backwards.
        pb.update_audio_clock(50, clk.now_ns());
        clk.advance_ms(16);
        let d = pb.tick(&clk, &mut queue);
        assert!(d.current_time_ms >= 100);

        // Play to EOF with valid speed, then calling play() restarts from frame 0.
        let tc_ok = Timecodes::from_vfr_ms(vec![100, 142, 183, 225]).expect("vfr");
        let mut pb2 = PlaybackController::new(tc_ok, 4, vec![0], PlaybackConfig::default());
        pb2.play(&clk);
        clk.advance_ms(500);
        let d_eof = pb2.tick(&clk, &mut queue);
        assert!(d_eof.reached_end);
        assert!(!pb2.is_playing());
        pb2.play(&clk);
        assert_eq!(pb2.current_frame(), 0);
        assert!(pb2.is_playing());
    }

    #[test]
    fn loop_wrap_prefetch_wraps_around_and_frame_for_time_ms_is_exact() {
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let mut pb = PlaybackController::new(tc.clone(), 240, vec![0], PlaybackConfig::default());
        // 41 ms is inside frame 0 (frame 1 starts at 42 ms); centisecond rounding would give 40 ms.
        assert_eq!(pb.frame_for_time_ms(41), 0);
        let f1_ms = tc.frame_to_time_ms(1, TimeType::Exact);
        assert_eq!(pb.frame_for_time_ms(f1_ms), 1);

        let clk = FakeClock::new(0);
        let mut queue = [0u32; 4];
        // Loop over frames 0..=2 (~0..125 ms)
        pb.play_range(0, 125, true, &clk);
        clk.advance_ms(90); // frame 2
        let d = pb.tick(&clk, &mut queue);
        assert_eq!(d.current_frame, 2);
        assert_eq!(d.decode_request_count, 4);
        assert_eq!(queue, [2, 0, 1, 2]);
    }

    #[test]
    fn aegisub_351_playback_frame_and_range_end_table() {
        // Table of (num, den, total_frames, probe_ms, expected_exact_frame, expected_end_ms)
        // matching Aegisub 3.5.1 libaegisub/vfr.cpp.
        let cfr_cases: &[(u64, u64, u32, i64, u32, i64)] = &[
            // 23.976 fps: frame 0=0ms, frame 1=42ms, frame 2=83ms, frame 99=4129ms, frame 100=4171ms -> End(99)=4150ms
            (24_000, 1_001, 100, 41, 0, 4_150),
            (24_000, 1_001, 100, 42, 1, 4_150),
            (24_000, 1_001, 100, 83, 2, 4_150),
            // 24 fps: frame 1=42ms, frame 2=83ms, frame 99=4125ms, frame 100=4167ms -> End(99)=4146ms
            (24, 1, 100, 41, 0, 4_146),
            (24, 1, 100, 42, 1, 4_146),
            // 25 fps: frame 1=40ms, frame 2=80ms, frame 99=3960ms, frame 100=4000ms -> End(99)=3980ms
            (25, 1, 100, 39, 0, 3_980),
            (25, 1, 100, 40, 1, 3_980),
            // 29.97 fps: frame 1=33ms, frame 2=67ms, frame 99=3303ms, frame 100=3337ms -> End(99)=3320ms
            (30_000, 1_001, 100, 32, 0, 3_320),
            (30_000, 1_001, 100, 33, 1, 3_320),
            (30_000, 1_001, 100, 67, 2, 3_320),
        ];
        for &(num, den, total, probe_ms, exp_frame, exp_end_ms) in cfr_cases {
            let tc = Timecodes::from_cfr(num, den).expect("cfr");
            let mut pb = PlaybackController::new(tc, total, vec![0], PlaybackConfig::default());
            assert_eq!(
                pb.frame_for_time_ms(probe_ms),
                exp_frame,
                "{num}/{den} @{probe_ms}ms"
            );
            let clk = FakeClock::new(0);
            let mut q = [0u32; 2];
            pb.play(&clk);
            // Advancing to exp_end_ms - 1 stays playing on the last frame; exp_end_ms hits EOF.
            clk.advance_ms(u64::try_from(exp_end_ms - 1).expect("pos"));
            let d_before = pb.tick(&clk, &mut q);
            assert!(!d_before.reached_end, "{num}/{den} before end");
            assert_eq!(d_before.current_frame, total - 1);
            clk.advance_ms(1);
            let d_end = pb.tick(&clk, &mut q);
            assert!(d_end.reached_end, "{num}/{den} at end");
        }

        // VFR v2 table: mixed 23.976 -> 29.97 segment.
        let vfr = Timecodes::from_vfr_ms(vec![0, 42, 83, 125, 158, 192, 225]).expect("vfr");
        let mut pb = PlaybackController::new(vfr, 7, vec![0, 3], PlaybackConfig::default());
        assert_eq!(pb.frame_for_time_ms(0), 0);
        assert_eq!(pb.frame_for_time_ms(41), 0);
        assert_eq!(pb.frame_for_time_ms(42), 1);
        assert_eq!(pb.frame_for_time_ms(157), 3);
        assert_eq!(pb.frame_for_time_ms(158), 4);
        pb.seek_line_start(158);
        assert_eq!(pb.current_frame(), 4);
        pb.seek_line_end(158);
        assert_eq!(pb.current_frame(), 3);
    }

    #[test]
    fn commit_scrub_deferred_time_ms_updates_state_and_anchor() {
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let mut pb = PlaybackController::new(tc.clone(), 240, vec![0], PlaybackConfig::default());
        let clk = FakeClock::new(0);
        pb.scrub_to_time_ms(100);
        pb.scrub_to_time_ms(500);
        pb.scrub_to_time_ms(1_000);
        assert_eq!(pb.scrub_events_coalesced(), 2);
        let committed = pb.commit_scrub(&clk);
        let expected_frame = tc.time_ms_to_frame(1_000, TimeType::Exact);
        assert_eq!(committed, Some(expected_frame));
        assert_eq!(pb.current_frame(), expected_frame);
        assert_eq!(
            pb.current_time_ms(),
            tc.frame_to_time_ms(expected_frame, TimeType::Exact)
        );
    }

    #[test]
    fn variable_speed_tick_sync_and_frame_exactness_all_allowed_speeds() {
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let clk = FakeClock::new(0);
        let mut queue = [0u32; 4];

        for &speed in &ALLOWED_PLAYBACK_SPEEDS {
            let mut pb =
                PlaybackController::new(tc.clone(), 2_400, vec![0], PlaybackConfig::default());
            assert_eq!(pb.set_speed(speed).to_bits(), speed.to_bits());
            assert_eq!(pb.speed().to_bits(), speed.to_bits());
            pb.play(&clk);

            // Simulate 4 seconds of wall time in 16 ms UI ticks (250 ticks).
            let start_wall = clk.now_ns();
            for _ in 0..250 {
                clk.advance_ms(16);
                let d = pb.tick(&clk, &mut queue);
                let wall_ms = (clk.now_ns() - start_wall) / 1_000_000;
                #[allow(clippy::cast_possible_truncation)]
                let expected_media_ms = ((wall_ms as f64) * speed).floor() as i64;
                assert_eq!(
                    d.current_time_ms, expected_media_ms,
                    "media time mismatch at speed {speed}x"
                );
                let expected_frame = tc.time_ms_to_frame(expected_media_ms, TimeType::Exact);
                assert_eq!(
                    d.current_frame, expected_frame,
                    "frame mismatch at speed {speed}x"
                );
            }
        }
    }

    #[test]
    fn variable_speed_av_drift_bounded_for_every_speed() {
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let mut queue = [0u32; 4];

        for &speed in &ALLOWED_PLAYBACK_SPEEDS {
            let mut pb =
                PlaybackController::new(tc.clone(), 10_000, vec![0], PlaybackConfig::default());
            let clk = FakeClock::new(0);
            pb.set_speed(speed);
            pb.play(&clk);

            // Audio clock leads video by 20 ms at t=0, then advances at exact `speed`.
            let mut audio_ms = 20i64;
            for _ in 0..60 {
                clk.advance_ms(16);
                #[allow(clippy::cast_possible_truncation)]
                let step_ms = (16.0 * speed).round() as i64;
                audio_ms += step_ms;
                pb.update_audio_clock(audio_ms, clk.now_ns());
                let _ = pb.tick(&clk, &mut queue);
            }
            let residual_drift = (audio_ms - pb.current_time_ms()).abs();
            assert!(
                residual_drift <= pb.config.drift_deadband_ms + 2,
                "drift {residual_drift} ms exceeded deadband at speed {speed}x"
            );
        }
    }

    #[test]
    fn speed_change_mid_playback_has_zero_discontinuity() {
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let mut pb = PlaybackController::new(tc, 10_000, vec![0], PlaybackConfig::default());
        let clk = FakeClock::new(0);
        let mut queue = [0u32; 4];

        pb.play(&clk);
        // Play 2000 ms at 1.0x
        for _ in 0..125 {
            clk.advance_ms(16);
            let _ = pb.tick(&clk, &mut queue);
        }
        assert_eq!(pb.current_time_ms(), 2_000);

        // Switch to 2.0x mid-playback using set_speed (without clock) — next tick must not jump.
        assert_eq!(pb.set_speed(2.0).to_bits(), 2.0f64.to_bits());
        clk.advance_ms(16);
        let d_reanchor = pb.tick(&clk, &mut queue);
        assert_eq!(d_reanchor.current_time_ms, 2_000);
        clk.advance_ms(100);
        let d_after = pb.tick(&clk, &mut queue);
        assert_eq!(d_after.current_time_ms, 2_200);

        // Switch mid-tick using set_speed_at(&clk) — zero jump and zero stall!
        clk.advance_ms(50); // +100 ms at 2.0x -> 2300 ms
        assert_eq!(pb.set_speed_at(0.5, &clk).to_bits(), 0.5f64.to_bits());
        assert_eq!(pb.current_time_ms(), 2_300);
        clk.advance_ms(200); // +100 ms at 0.5x -> 2400 ms
        let d_slow = pb.tick(&clk, &mut queue);
        assert_eq!(d_slow.current_time_ms, 2_400);

        // Helper stepping & reset
        pb.reset_speed();
        assert_eq!(pb.speed().to_bits(), 1.0f64.to_bits());
        assert_eq!(pb.speed_up().to_bits(), 1.25f64.to_bits());
        assert_eq!(pb.speed_up().to_bits(), 1.5f64.to_bits());
        assert_eq!(pb.speed_up().to_bits(), 2.0f64.to_bits());
        assert_eq!(pb.speed_up().to_bits(), 3.0f64.to_bits());
        assert_eq!(pb.speed_up().to_bits(), 4.0f64.to_bits());
        assert_eq!(pb.speed_up().to_bits(), 4.0f64.to_bits()); // clamped
        assert_eq!(pb.speed_down().to_bits(), 3.0f64.to_bits());
        assert_eq!(pb.speed_down().to_bits(), 2.0f64.to_bits());
        assert_eq!(pb.speed_down().to_bits(), 1.5f64.to_bits());
        assert_eq!(pb.reset_speed_at(&clk).to_bits(), 1.0f64.to_bits());
        assert_eq!(pb.speed_down_at(&clk).to_bits(), 0.75f64.to_bits());
        assert_eq!(pb.speed_down_at(&clk).to_bits(), 0.5f64.to_bits());
        assert_eq!(pb.speed_down_at(&clk).to_bits(), 0.25f64.to_bits());
        assert_eq!(pb.speed_down_at(&clk).to_bits(), 0.25f64.to_bits()); // clamped
        assert_eq!(pb.speed_up_at(&clk).to_bits(), 0.5f64.to_bits());

        // Invalid speeds snap safely into [0.25 .. 4.0]
        assert_eq!(snap_playback_speed(f64::NAN).to_bits(), 1.0f64.to_bits());
        assert_eq!(snap_playback_speed(-1.0).to_bits(), 1.0f64.to_bits());
        assert_eq!(snap_playback_speed(0.0).to_bits(), 1.0f64.to_bits());
        assert_eq!(snap_playback_speed(0.1).to_bits(), 0.25f64.to_bits());
        assert_eq!(snap_playback_speed(1.3).to_bits(), 1.25f64.to_bits());
        assert_eq!(snap_playback_speed(2.8).to_bits(), 3.0f64.to_bits());
        assert_eq!(snap_playback_speed(5.0).to_bits(), 4.0f64.to_bits());

        // Sub-ms advance check
        clk.advance_ns(500_000);
        let _ = pb.tick(&clk, &mut queue);
    }

    #[test]
    fn vfr_tick_fast_path_matches_reference_across_seeks_scrubs_wraps_and_eof() {
        // VFR timeline with alternating 33/42 ms intervals plus extrapolated tail beyond listed timestamps.
        let mut ts = Vec::with_capacity(60);
        let mut acc = 0i64;
        for i in 0..60u32 {
            ts.push(acc);
            acc += if i % 3 == 0 { 33 } else { 42 };
        }
        let vfr = Timecodes::from_vfr_ms(ts).expect("vfr");
        // total_frames > timestamps_ms.len() exercises extrapolated VFR tail too.
        let total_frames = 64u32;
        let mut pb = PlaybackController::new(
            vfr.clone(),
            total_frames,
            vec![0, 20, 40],
            PlaybackConfig::default(),
        );
        let clk = FakeClock::new(0);
        let mut queue = [0u32; 4];

        pb.set_looping(true);
        pb.play(&clk);

        // Steady-state ticks spanning 2 full loops (including wrap-around and extrapolated tail).
        let end_ms = vfr.frame_to_time_ms(total_frames - 1, TimeType::End).max(0);
        let mut ref_wall_ns = 0u64;
        let mut ref_media_ms = 0i64;
        for step in 0..350u64 {
            clk.advance_ns(16_666_666);
            let now = clk.now_ns();
            let d = pb.tick(&clk, &mut queue);
            assert_eq!(
                pb.tick_flags, 0,
                "tick_flags should be clear after steady tick {step}"
            );
            let mut target_ms = ref_media_ms + ((now - ref_wall_ns) / 1_000_000).cast_signed();
            if target_ms >= end_ms {
                target_ms %= end_ms;
                ref_wall_ns = now;
                ref_media_ms = target_ms;
            }
            let expected_frame = vfr
                .time_ms_to_frame(target_ms, TimeType::Exact)
                .min(total_frames - 1);
            assert_eq!(d.current_time_ms, target_ms, "time mismatch at step {step}");
            assert_eq!(
                d.current_frame, expected_frame,
                "frame mismatch at step {step}"
            );
            assert_eq!(d.decode_request_count, 4);
            for (i, &q) in queue.iter().enumerate() {
                assert_eq!(
                    q,
                    (expected_frame + u32::try_from(i).expect("idx")) % total_frames
                );
            }
        }

        // Edge case: seek while playing sets UNANCHORED + CACHE_STALE, then next tick clears both.
        pb.seek_frame(15);
        assert_ne!(pb.tick_flags, 0);
        clk.advance_ms(100);
        let d_seek = pb.tick(&clk, &mut queue);
        assert_eq!(d_seek.current_frame, 15);
        assert_eq!(pb.tick_flags, 0);

        // Edge case: scrub to same frame while playing still reanchors and clears PENDING_SCRUB.
        pb.scrub_to_frame(15);
        assert_ne!(pb.tick_flags & TICK_FLAG_PENDING_SCRUB, 0);
        clk.advance_ms(50);
        let d_same = pb.tick(&clk, &mut queue);
        assert_eq!(d_same.current_frame, 15);
        assert_eq!(pb.tick_flags, 0);

        // Edge case: scrub while paused sets CACHE_STALE; subsequent play + tick resolves cleanly.
        pb.pause();
        pb.scrub_to_time_ms(500);
        let d_paused = pb.tick(&clk, &mut queue);
        assert_eq!(
            d_paused.current_frame,
            vfr.time_ms_to_frame(500, TimeType::Exact)
        );
        assert!(d_paused.present_frame);
        pb.play(&clk);
        assert_eq!(pb.tick_flags, 0);
    }

    #[test]
    fn wsola_stretcher_bit_identical_unity_and_pitch_preserved_all_speeds() {
        let sr = 48_000u32;
        let ch = 2usize;

        // 1. Exact bit-identical pass-through at 1.0x.
        let mut s = WsolaTimeStretcher::new(sr, ch);
        assert_eq!(s.sample_rate(), sr);
        assert_eq!(s.channels(), ch);
        assert_eq!(s.latency_frames(), 0);
        let input: Vec<f32> = (0..960)
            .map(|i| ((i as f32) * 0.031_25).sin() * 0.8)
            .collect();
        let mut output = vec![0.0f32; 960];
        let out = s.process(&input, &mut output);
        assert_eq!(out.input_frames_consumed, 480);
        assert_eq!(out.output_frames_written, 480);
        for (a, b) in input.iter().zip(output.iter()) {
            assert_eq!(a.to_bits(), b.to_bits(), "1.0x must be bit-identical");
        }

        // 2. Pitch preservation & duration scaling across all 9 speeds on a 440 Hz sine wave.
        let freq = 440.0f64;
        let total_in_frames = 48_000usize; // 1.0 s
        let mut sine = Vec::with_capacity(total_in_frames * ch);
        for n in 0..total_in_frames {
            #[allow(clippy::cast_possible_truncation)]
            let v =
                (2.0 * std::f64::consts::PI * freq * (n as f64) / f64::from(sr)).sin() as f32 * 0.5;
            sine.push(v);
            sine.push(v);
        }

        for &speed in &ALLOWED_PLAYBACK_SPEEDS {
            s.reset();
            s.set_speed(speed);
            assert_eq!(s.speed().to_bits(), speed.to_bits());

            let mut in_pos = 0usize;
            let mut rendered = Vec::new();
            let mut chunk_out = vec![0.0f32; 480 * ch];
            while in_pos < total_in_frames {
                let end = (in_pos + 480).min(total_in_frames);
                let res = s.process(&sine[in_pos * ch..end * ch], &mut chunk_out);
                in_pos += res.input_frames_consumed;
                rendered.extend_from_slice(&chunk_out[..res.output_frames_written * ch]);
                if res.input_frames_consumed == 0 && res.output_frames_written == 0 {
                    break;
                }
            }
            // Drain any remaining buffered output frames after all input is fed.
            loop {
                let res = s.process(&[], &mut chunk_out);
                rendered.extend_from_slice(&chunk_out[..res.output_frames_written * ch]);
                if res.output_frames_written == 0 {
                    break;
                }
            }

            let out_frames = rendered.len() / ch;
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let expected_frames = (total_in_frames as f64 / speed) as usize;
            let len_err =
                (out_frames as f64 - expected_frames as f64).abs() / (expected_frames as f64);
            assert!(
                len_err < 0.05,
                "output length error {len_err:.3} too large at {speed}x (got {out_frames}, expected ~{expected_frames})"
            );

            // Estimate fundamental frequency from positive-going zero crossings in the middle 50%.
            let start = out_frames / 4;
            let end = (out_frames * 3) / 4;
            let mut crossings = 0usize;
            for i in (start + 1)..end {
                let prev = rendered[(i - 1) * ch];
                let curr = rendered[i * ch];
                if prev <= 0.0 && curr > 0.0 {
                    crossings += 1;
                }
            }
            let est_freq = (crossings as f64) * f64::from(sr) / ((end - start) as f64);
            assert!(
                (est_freq - freq).abs() < 12.0,
                "pitch shifted at {speed}x: estimated {est_freq:.1} Hz vs {freq} Hz"
            );
        }
    }

    #[test]
    fn seek_frame_and_keyframe_preserve_scrub_and_tick_flags() {
        let tc = Timecodes::from_cfr(25, 1).unwrap();
        let clock = FakeClock::new(1_000_000);
        let mut pb = PlaybackController::new(
            tc,
            250,
            vec![0, 50, 100, 150, 200],
            PlaybackConfig::default(),
        );

        // Paused seek with a pending scrub must clear pending scrub and keep TICK_FLAG_CACHE_STALE.
        pb.scrub_to_frame(75);
        assert_ne!(pb.tick_flags & TICK_FLAG_PENDING_SCRUB, 0);
        pb.seek_frame(100);
        assert_eq!(pb.current_frame(), 100);
        assert_eq!(pb.tick_flags, TICK_FLAG_CACHE_STALE);
        assert_eq!(pb.commit_scrub(&clock), None);

        // Keyframe navigation forward/backward including boundary clamping.
        assert_eq!(pb.seek_keyframe(true), 150);
        assert_eq!(pb.seek_keyframe(true), 200);
        assert_eq!(pb.seek_keyframe(true), 249);
        assert_eq!(pb.seek_keyframe(false), 200);
        assert_eq!(pb.seek_keyframe(false), 150);

        // Playing seek with a pending time-ms scrub must clear scrub and set UNANCHORED + CACHE_STALE.
        pb.play(&clock);
        pb.scrub_to_time_ms(1_200);
        assert_ne!(pb.tick_flags & TICK_FLAG_PENDING_SCRUB, 0);
        pb.seek_frame(50);
        assert_eq!(pb.current_frame(), 50);
        assert_eq!(pb.tick_flags, TICK_FLAG_CACHE_STALE | TICK_FLAG_UNANCHORED);
        assert_eq!(pb.commit_scrub(&clock), None);
        let mut q = [0u32; 4];
        clock.advance_ms(40);
        let dec = pb.tick(&clock, &mut q);
        assert_eq!(dec.current_frame, 50);
        assert_eq!(pb.tick_flags, 0);
    }

    #[test]
    fn set_range_end_ms_extends_active_line_playback_past_original_end() {
        let tc = Timecodes::from_cfr(25, 1).unwrap();
        let clock = FakeClock::new(10_000_000);
        let mut pb = PlaybackController::new(tc, 250, vec![0], PlaybackConfig::default());
        let mut q = [0u32; 4];

        pb.play_line(1_000, 2_000, false, &clock);
        assert!(pb.is_playing());
        assert_eq!(pb.range_end_ms(), 2_000);

        clock.advance_ms(800);
        let dec = pb.tick(&clock, &mut q);
        assert!(!dec.reached_end);
        assert!(pb.is_playing());
        assert_eq!(pb.current_time_ms(), 1_800);

        // Extend range end mid-playback to 3_000 ms without restarting from 1_000 ms.
        pb.set_range_end_ms(3_000, &clock);
        assert!(pb.is_playing());
        assert_eq!(pb.range_end_ms(), 3_000);
        assert_eq!(pb.current_time_ms(), 1_800);

        // Advance past original 2_000 ms end -> keeps playing seamlessly.
        clock.advance_ms(600);
        let dec2 = pb.tick(&clock, &mut q);
        assert!(!dec2.reached_end);
        assert!(pb.is_playing());
        assert_eq!(pb.current_time_ms(), 2_400);

        // Advance to extended 3_000 ms end -> stops cleanly.
        clock.advance_ms(650);
        let dec3 = pb.tick(&clock, &mut q);
        assert!(dec3.reached_end);
        assert!(!pb.is_playing());
        assert_eq!(pb.current_time_ms(), 3_000);
    }

    #[test]
    fn set_range_end_ms_shortens_ahead_and_behind_playhead() {
        let tc = Timecodes::from_cfr(25, 1).unwrap();
        let clock = FakeClock::new(10_000_000);
        let mut pb = PlaybackController::new(tc, 250, vec![0], PlaybackConfig::default());
        let mut q = [0u32; 4];

        // 1) Shorten ahead of current playhead: stays playing until new end, stops there.
        pb.play_line(1_000, 4_000, false, &clock);
        clock.advance_ms(500);
        let _ = pb.tick(&clock, &mut q);
        assert_eq!(pb.current_time_ms(), 1_500);

        pb.set_range_end_ms(2_200, &clock);
        assert!(pb.is_playing());
        assert_eq!(pb.range_end_ms(), 2_200);

        clock.advance_ms(400);
        let dec1 = pb.tick(&clock, &mut q);
        assert!(!dec1.reached_end);
        assert!(pb.is_playing());
        assert_eq!(pb.current_time_ms(), 1_900);

        clock.advance_ms(400);
        let dec2 = pb.tick(&clock, &mut q);
        assert!(dec2.reached_end);
        assert!(!pb.is_playing());
        assert_eq!(pb.current_time_ms(), 2_200);

        // 2) Shorten behind current playhead: pauses immediately.
        pb.play_line(1_000, 4_000, false, &clock);
        clock.advance_ms(1_500);
        let _ = pb.tick(&clock, &mut q);
        assert_eq!(pb.current_time_ms(), 2_500);
        assert!(pb.is_playing());

        pb.set_range_end_ms(2_000, &clock);
        assert!(!pb.is_playing());
        assert_eq!(pb.range_end_ms(), 2_000);

        // 3) Shorten to/before range start: pauses immediately even on clock advance without tick.
        pb.play_line(1_000, 4_000, false, &clock);
        pb.set_range_end_ms(900, &clock);
        assert!(!pb.is_playing());
        assert_eq!(pb.range_end_ms(), 1_000);
    }

    #[test]
    fn wheel_step_and_paused_seekbar_scrub_keep_video_paused_and_clocks_in_sync() {
        let tc = Timecodes::from_cfr(25, 1).unwrap();
        let clock = FakeClock::new(1_000_000);
        let mut pb = PlaybackController::new(tc, 250, vec![0], PlaybackConfig::default());
        let mut q = [0u32; 4];

        // Playing at frame 10 -> wheel step pauses video so it does not keep advancing silently.
        pb.play(&clock);
        clock.advance_ms(400);
        let _ = pb.tick(&clock, &mut q);
        assert!(pb.is_playing());
        assert_eq!(pb.current_frame(), 10);

        let stepped = pb.step_frame_paused(1);
        assert_eq!(stepped, 11);
        assert!(!pb.is_playing());
        assert_eq!(pb.current_frame(), 11);
        clock.advance_ms(2_000);
        let idle_dec = pb.tick(&clock, &mut q);
        assert_eq!(idle_dec.current_frame, 11);
        assert!(!pb.is_playing());

        // Resume playing, then drag seekbar across multiple ticks -> stays paused mid-drag,
        // and resumes cleanly on drag end from the target frame without clock jump.
        pb.play(&clock);
        assert!(pb.is_playing());
        for target in [40u32, 85, 120] {
            pb.scrub_to_frame_paused(target);
            assert!(!pb.is_playing());
            clock.advance_ms(16);
            let drag_dec = pb.tick(&clock, &mut q);
            assert!(!pb.is_playing());
            assert_eq!(drag_dec.current_frame, target);
        }
        pb.play(&clock);
        assert!(pb.is_playing());
        clock.advance_ms(80);
        let resume_dec = pb.tick(&clock, &mut q);
        assert_eq!(resume_dec.current_frame, 122);
    }

    #[test]
    fn h04_06_non_looping_play_line_stops_on_inclusive_last_frame_49_at_25fps() {
        let tc = Timecodes::from_cfr(25, 1).unwrap();
        let clock = FakeClock::new(0);
        let mut pb = PlaybackController::new(tc, 250, vec![0], PlaybackConfig::default());
        let mut q = [0u32; 4];

        pb.play_line(1_000, 2_000, false, &clock);
        assert_eq!(pb.current_frame(), 25);

        // Step across 40 ms increments up to 960 ms (frame 49 starts at 1960 ms), then past 2000 ms.
        for _ in 0..24 {
            clock.advance_ms(40);
            let dec = pb.tick(&clock, &mut q);
            assert!(pb.is_playing());
            assert!(!dec.reached_end);
        }
        assert_eq!(pb.current_frame(), 49);

        clock.advance_ms(50);
        let end_dec = pb.tick(&clock, &mut q);
        assert!(end_dec.reached_end);
        assert!(!pb.is_playing());
        assert_eq!(pb.current_frame(), 49);

        // Even jumping straight from frame 25 past 2000 ms in one coarse tick stops at frame 49.
        let mut pb_coarse = PlaybackController::new(
            Timecodes::from_cfr(25, 1).unwrap(),
            250,
            vec![0],
            PlaybackConfig::default(),
        );
        let clock2 = FakeClock::new(0);
        pb_coarse.play_line(1_000, 2_000, false, &clock2);
        clock2.advance_ms(1_050);
        let coarse_dec = pb_coarse.tick(&clock2, &mut q);
        assert!(coarse_dec.reached_end);
        assert!(!pb_coarse.is_playing());
        assert_eq!(pb_coarse.current_frame(), 49);
    }
}
