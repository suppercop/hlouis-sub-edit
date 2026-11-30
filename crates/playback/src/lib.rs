//! Pure video/audio playback state machine (no OS devices, trait-based monotonic clock).
//!
//! Mirrors Aegisub 3.5.1:
//! - `src/video_controller.cpp` (`VideoController::Play`, `PlayLine`, `JumpToFrame`, `JumpToTime`,
//!   `NextFrame`, `PrevFrame`, keyframe navigation, position broadcasts to audio view)
//! - `src/audio_controller.cpp` (audio master clock synchronization & range playback)
//!
//! Performance:
//! - Per-tick scheduling decision: `< 200 ns`, **0 heap allocations**
//! - Seek coalescing of 1,000 scrub events: `< 50 µs`, **0 heap allocations**

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use keyframes::{TimeType, Timecodes};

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
            speed: 1.0,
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

/// Coalesced scrub state kept cache-line aligned for rapid slider drags.
#[derive(Debug, Clone, Copy)]
#[repr(C, align(32))]
struct ScrubState {
    pending_frame: Option<u32>,
    coalesced: u64,
    max_frame: u32,
}

/// Sentinel `anchor_wall_ns` value indicating the next `tick()` must reanchor to `now_ns`.
const UNANCHORED_WALL_NS: u64 = u64::MAX;

/// Pure, device-free video/audio playback state machine with VFR [`Timecodes`], keyframe seeks,
/// scrub coalescing, A/V master-clock drift correction, and ahead-of-time decode scheduling.
#[derive(Debug, Clone)]
pub struct PlaybackController {
    timecodes: Timecodes,
    keyframes: Vec<u32>,
    total_frames: u32,
    config: PlaybackConfig,

    state: PlayState,
    looping: bool,
    current_frame: u32,
    current_time_ms: i64,

    // Cached [cur_frame_start_ms, next_frame_start_ms) window for O(1) same-frame tick fast path.
    cached_frame: u32,
    cur_frame_start_ms: i64,
    next_frame_start_ms: i64,

    range_start_ms: i64,
    range_end_ms: i64,
    loop_start_frame: u32,
    loop_end_frame: u32,

    // Clock anchors
    anchor_wall_ns: u64,
    anchor_media_ms: i64,

    // Audio master clock state
    audio_master_active: bool,
    audio_clock_ms: i64,
    audio_clock_wall_ns: u64,

    // Coalesced scrubbing state
    scrub: ScrubState,

    // Stats & change detection
    total_dropped_frames: u64,
    last_notified_frame: u32,
    last_notified_playing: bool,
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
        let mut ctrl = Self {
            timecodes,
            keyframes,
            total_frames: total,
            config,
            state: PlayState::Paused,
            looping: false,
            current_frame: 0,
            current_time_ms: init_ms,
            cached_frame: u32::MAX,
            cur_frame_start_ms: init_ms,
            next_frame_start_ms: i64::MAX,
            range_start_ms: 0,
            range_end_ms: max_ms,
            loop_start_frame: 0,
            loop_end_frame: total - 1,
            anchor_wall_ns: 0,
            anchor_media_ms: init_ms,
            audio_master_active: false,
            audio_clock_ms: 0,
            audio_clock_wall_ns: 0,
            scrub: ScrubState {
                pending_frame: None,
                coalesced: 0,
                max_frame: total - 1,
            },
            total_dropped_frames: 0,
            last_notified_frame: u32::MAX,
            last_notified_playing: false,
        };
        ctrl.update_frame_cache(0);
        ctrl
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
        }
        if pts != old_time_ms || self.current_frame != old_frame {
            self.last_notified_frame = u32::MAX;
        }
        self.scrub.pending_frame = None;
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
            self.scrub.pending_frame = None;
            self.update_frame_cache(0);
        } else if self.cached_frame != self.current_frame {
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
        self.scrub.pending_frame = None;
        self.audio_master_active = false;
        self.update_frame_cache(frame);
        self.update_loop_bounds();
        self.reanchor(clock.now_ns(), s);
    }

    /// Steps forward or backward by `delta` frames (typically `+1` or `-1`) and pauses.
    pub fn step_frame(&mut self, delta: i32) {
        self.pause();
        let next = i64::from(self.current_frame) + i64::from(delta);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let clamped = next.clamp(0, i64::from(self.total_frames.saturating_sub(1))) as u32;
        self.seek_frame(clamped);
    }

    /// Seeks immediately to `frame`.
    #[inline]
    pub fn seek_frame(&mut self, frame: u32) {
        let f = self.clamp_frame(frame);
        self.current_frame = f;
        self.current_time_ms = self.timecodes.frame_to_time_ms(f, TimeType::Exact).max(0);
        self.scrub.pending_frame = None;
        self.anchor_media_ms = self.current_time_ms;
        self.audio_master_active = false;
        self.update_frame_cache(f);
        if self.is_playing() {
            self.anchor_wall_ns = UNANCHORED_WALL_NS;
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

    /// Seeks to the next or previous video keyframe relative to [`Self::current_frame`].
    pub fn seek_keyframe(&mut self, forward: bool) -> u32 {
        if self.keyframes.is_empty() {
            return self.current_frame;
        }
        let target = if forward {
            let pos = self
                .keyframes
                .partition_point(|&kf| kf <= self.current_frame);
            self.keyframes
                .get(pos)
                .copied()
                .unwrap_or(self.total_frames.saturating_sub(1))
        } else {
            let pos = self
                .keyframes
                .partition_point(|&kf| kf < self.current_frame);
            if pos > 0 { self.keyframes[pos - 1] } else { 0 }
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
        let f = self.clamp_frame(frame);
        if let Some(slot) = &mut self.scrub.pending_frame {
            *slot = f;
            self.scrub.coalesced += 1;
        } else {
            self.scrub.pending_frame = Some(f);
        }
    }

    /// Queues a scrub-bar seek by timestamp `time_ms`, coalescing rapid events.
    #[inline]
    pub fn scrub_to_time_ms(&mut self, time_ms: i64) {
        let f = self.clamp_frame(
            self.timecodes
                .time_ms_to_frame(time_ms.max(0), TimeType::Exact),
        );
        self.scrub_to_frame(f);
    }

    /// Applies any pending coalesced scrub target immediately, returning `Some(frame)` if a scrub
    /// was pending.
    #[inline]
    pub fn commit_scrub(&mut self, clock: &dyn Clock) -> Option<u32> {
        let target = self.scrub.pending_frame.take()?;
        self.current_frame = target;
        self.current_time_ms = self
            .timecodes
            .frame_to_time_ms(target, TimeType::Exact)
            .max(0);
        self.audio_master_active = false;
        self.update_frame_cache(target);
        if self.is_playing() {
            self.reanchor(clock.now_ns(), self.current_time_ms);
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

    #[inline(always)]
    #[allow(clippy::inline_always)]
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
    fn elapsed_ms_from_ns(delta_ns: u64, speed: f64) -> i64 {
        if speed.to_bits() == 1.0f64.to_bits() {
            return i64::try_from(delta_ns / 1_000_000).unwrap_or(i64::MAX);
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

    /// Advances playback by one UI/render tick, returning the frame to present, drop count,
    /// ahead-of-time decode requests (written into `decode_queue_out`), and audio-view position
    /// notification. **Zero heap allocations**, `< 200 ns`.
    #[allow(clippy::too_many_lines)]
    pub fn tick(&mut self, clock: &dyn Clock, decode_queue_out: &mut [u32]) -> TickDecision {
        let mut present_frame = false;
        let mut dropped_in_tick = 0u32;
        let mut reached_end = false;
        let playing = self.is_playing();
        let now_ns = if playing { clock.now_ns() } else { 0 };

        // 1. Apply any coalesced scrub target first.
        if let Some(target) = self.scrub.pending_frame.take() {
            if target != self.current_frame {
                self.current_frame = target;
                self.current_time_ms = self
                    .timecodes
                    .frame_to_time_ms(target, TimeType::Exact)
                    .max(0);
                self.update_frame_cache(target);
                present_frame = true;
            }
            if playing {
                self.audio_master_active = false;
                self.reanchor(now_ns, self.current_time_ms);
            }
        }

        // 2. Advance media clock if playing.
        if playing {
            if self.anchor_wall_ns == UNANCHORED_WALL_NS {
                self.reanchor(now_ns, self.anchor_media_ms);
            }
            let speed = self.config.speed;
            let wall_delta_ns = now_ns.saturating_sub(self.anchor_wall_ns);
            let elapsed_ms = Self::elapsed_ms_from_ns(wall_delta_ns, speed);
            let mut target_ms = self.anchor_media_ms.saturating_add(elapsed_ms);

            // A/V sync drift correction against audio master clock when active.
            // Negative drift slows/holds video rather than pulling it backwards.
            if self.audio_master_active {
                let audio_wall_delta = now_ns.saturating_sub(self.audio_clock_wall_ns);
                let audio_age_ms = Self::elapsed_ms_from_ns(audio_wall_delta, speed);
                let expected_audio_ms = self.audio_clock_ms.saturating_add(audio_age_ms);
                let drift = expected_audio_ms.saturating_sub(target_ms);
                let max_step = self.config.max_drift_step_ms.max(0);
                let deadband = self.config.drift_deadband_ms.max(0);
                if max_step > 0 && drift.saturating_abs() > deadband {
                    let step = drift.clamp(-max_step, max_step);
                    let adjusted = target_ms.saturating_add(step).max(self.current_time_ms);
                    let applied = adjusted.saturating_sub(target_ms);
                    target_ms = adjusted;
                    self.anchor_media_ms = self.anchor_media_ms.saturating_add(applied);
                }
            }

            // Handle range end / looping (re-anchoring wall clock cleanly on wrap).
            let mut did_wrap = false;
            if target_ms >= self.range_end_ms {
                if self.looping && self.range_end_ms > self.range_start_ms {
                    let span = self.range_end_ms - self.range_start_ms;
                    let wrapped = self.range_start_ms + ((target_ms - self.range_start_ms) % span);
                    target_ms = wrapped;
                    self.audio_master_active = false;
                    self.reanchor(now_ns, wrapped);
                    did_wrap = true;
                } else {
                    target_ms = self.range_end_ms;
                    self.state = PlayState::Paused;
                    self.audio_master_active = false;
                    reached_end = true;
                }
            }

            let mut target_frame = if !did_wrap
                && self.cached_frame == self.current_frame
                && target_ms >= self.cur_frame_start_ms
                && target_ms < self.next_frame_start_ms
            {
                self.current_frame
            } else {
                self.clamp_frame(
                    self.timecodes
                        .time_ms_to_frame(target_ms.max(0), TimeType::Exact),
                )
            };

            if did_wrap {
                target_frame = target_frame.max(self.loop_start_frame);
            } else {
                // Prevent tick-1 backwards jump when start_range aligned current_frame with
                // TimeType::Start while anchor_media_ms started slightly before exact frame PTS.
                target_frame = target_frame.max(self.current_frame);
            }

            if target_frame == self.current_frame {
                self.current_time_ms = target_ms;
            } else {
                let delta = target_frame.saturating_sub(self.current_frame);
                if delta > 1 {
                    let cur_frame_ms = if self.cached_frame == self.current_frame {
                        self.cur_frame_start_ms
                    } else {
                        self.timecodes
                            .frame_to_time_ms(self.current_frame, TimeType::Exact)
                    };
                    if target_ms.saturating_sub(cur_frame_ms) >= self.config.drop_threshold_ms {
                        dropped_in_tick = delta - 1;
                        self.total_dropped_frames += u64::from(dropped_in_tick);
                    }
                }
                self.current_frame = target_frame;
                self.current_time_ms = target_ms;
                self.update_frame_cache(target_frame);
                present_frame = true;
            }
        }

        // 3. Schedule ahead-of-time decode requests into caller's slice (0 allocations).
        let depth = self.config.prefetch_depth.min(decode_queue_out.len());
        let req_count = if depth > 0 {
            let max_frame = self.total_frames.saturating_sub(1);
            let start_f = self.current_frame;
            if self.looping && self.is_playing() {
                let loop_start = self.loop_start_frame;
                let loop_end = self.loop_end_frame;
                let span = loop_end - loop_start + 1;
                let base = start_f.saturating_sub(loop_start);
                for (offset, slot) in decode_queue_out[..depth].iter_mut().enumerate() {
                    #[allow(clippy::cast_possible_truncation)]
                    let idx = (base + offset as u32) % span;
                    *slot = loop_start + idx;
                }
                depth
            } else {
                let avail = ((max_frame - start_f) as usize + 1).min(depth);
                for (offset, slot) in decode_queue_out[..avail].iter_mut().enumerate() {
                    #[allow(clippy::cast_possible_truncation)]
                    {
                        *slot = start_f + offset as u32;
                    }
                }
                avail
            }
        } else {
            0
        };

        // 4. Emit audio-view position update when frame or play state changed.
        let playing_now = self.is_playing();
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
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn update_frame_cache(&mut self, frame: u32) {
        self.cached_frame = frame;
        self.cur_frame_start_ms = self.timecodes.frame_to_time_ms(frame, TimeType::Exact);
        self.next_frame_start_ms = if frame + 1 < self.total_frames {
            self.timecodes.frame_to_time_ms(frame + 1, TimeType::Exact)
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
    }
    impl Clock for FakeClock {
        fn now_ns(&self) -> u64 {
            self.0.get()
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
}
