//! Device-independent render engine: play-range control, sample-rate conversion, WSOLA
//! pitch-preserving time-stretching, channel mapping, 10-band graphic EQ, volume and the
//! latency-compensated playback clock.
//!
//! The control side ([`Shared`]) is lock-free on the audio thread: the UI thread writes commands
//! into atomics/seqlocks and the audio callback reads them wait-free at the start of its next
//! buffer. The clock is published by the callback through a single-writer seqlock.

use crate::layout::{ChannelLayout, ChannelMixer};
use crate::source::PcmSource;
use audio_eq::{AudioEqProcessor, BAND_COUNT, DEFAULT_MAX_CHANNELS, GraphicEq};
use playback::{
    AudioTimeStretcher, DEFAULT_PLAYBACK_SPEED, WsolaTimeStretcher, snap_playback_speed,
};
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Resampler};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering, fence};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

/// Source frames fed to the resampler per chunk (≈ 21 ms at 48 kHz).
pub(crate) const RESAMPLER_CHUNK: usize = 1024;

/// Short crossfade length (device frames) when leaving WSOLA back to zero-latency `1.0x` bypass.
const CROSSFADE_FRAMES: usize = 128;

/// Maximum inner refill iterations per `produce_stretched` call (prevents unbounded loops on
/// malformed inputs; at `2.0x` and 48 kHz, the first hop needs at most 3 × 1024 chunks).
const MAX_STRETCH_REFILL_ITERS: usize = 8;

/// Wait-free snapshot of EQ parameters sent from the control thread to the audio callback.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct EqParams {
    pub enabled: bool,
    pub auto_headroom: bool,
    pub bands_db: [f32; BAND_COUNT],
}

/// Lock-free state shared between the control thread and the audio callback.
pub(crate) struct Shared {
    base: Instant,
    // Control-side write lock (NEVER locked on the audio callback thread).
    cmd_write_lock: Mutex<()>,
    cmd_version: AtomicU64,
    cmd_seq: AtomicU64,
    cmd_end_seq: AtomicU64,
    cmd_start: AtomicU64,
    cmd_end: AtomicU64,
    cmd_play: AtomicBool,
    offline: AtomicBool,
    live_dev_rate: AtomicU32,
    live_info: Mutex<Option<crate::OutputInfo>>,
    wake_event: Mutex<usize>,
    volume_bits: AtomicU32,
    // Snapped playback speed (`0.5..=2.0`, default `1.0`).
    cmd_speed_bits: AtomicU64,
    // Control-side write lock for EQ parameters (NEVER locked on the audio callback thread).
    eq_write_lock: Mutex<()>,
    eq_version: AtomicU64,
    eq_enabled: AtomicBool,
    eq_auto_headroom: AtomicBool,
    eq_bands_bits: [AtomicU32; BAND_COUNT],
    // Clock seqlock (single writer: the audio callback).
    clk_version: AtomicU64,
    clk_seq: AtomicU64,
    clk_end_seq: AtomicU64,
    clk_start: AtomicU64,
    clk_end: AtomicU64,
    clk_total_frames: AtomicU64,
    clk_emitted: AtomicU64,
    clk_buffer: AtomicU64,
    clk_target: AtomicU64,
    clk_src_pos_bits: AtomicU64,
    clk_buf_src_bits: AtomicU64,
    clk_speed_bits: AtomicU64,
    clk_prev_speed_bits: AtomicU64,
    clk_speed_change_audible_ns: AtomicU64,
    clk_speed_change_src_bits: AtomicU64,
    clk_stretcher_latency: AtomicU64,
    clk_cb_ns: AtomicU64,
    clk_latency_ns: AtomicU64,
    clk_playing: AtomicBool,
    // Callback statistics.
    pub(crate) cb_count: AtomicU64,
    pub(crate) cb_busy_ns: AtomicU64,
    pub(crate) cb_max_ns: AtomicU64,
    pub(crate) cb_frames: AtomicU64,
}

/// Consistent copy of the clock published by the last audio callback.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) struct ClockSnapshot {
    pub seq: u64,
    /// Sequence counter bumped on every `play` or `set_end` range mutation.
    pub end_seq: u64,
    pub start: u64,
    /// End of the active source range in source frames.
    pub end: u64,
    /// Latest known source length observed by the render engine.
    pub total_frames: u64,
    /// Device frames emitted since the range started (incl. trailing silence) before the
    /// latest buffer.
    pub emitted: u64,
    /// Device frames of the range written into the latest buffer.
    pub buffer: u64,
    /// Device frames the whole range produces at the current speed.
    pub target: u64,
    /// Fractional source frame corresponding to frame 0 of the latest callback buffer.
    pub src_pos_at_cb: f64,
    /// Source frames spanned by the audio written into the latest callback buffer.
    pub buffer_src_frames: f64,
    /// Active playback speed during the latest callback (`0.5..=2.0`).
    pub speed: f64,
    /// Playback speed in effect before the most recent live speed change (used while earlier
    /// buffers rendered at the old speed are still draining from the WASAPI device buffer).
    pub prev_speed: f64,
    /// Monotonic time (`ns` since [`Shared::base`]) at which the first frame rendered at `speed`
    /// becomes audible (`0` when no live speed transition is draining).
    pub speed_change_audible_ns: u64,
    /// Fractional source frame at the live speed-change boundary.
    pub speed_change_src_pos: f64,
    /// Algorithmic stretcher latency in device frames (`0` at `1.0x` exact bypass).
    pub stretcher_latency_frames: u64,
    /// Time of the latest callback (ns since [`Shared::base`]).
    pub cb_ns: u64,
    /// Time from that callback until its first frame is audible.
    pub latency_ns: u64,
    pub playing: bool,
}

impl Shared {
    pub(crate) fn new() -> Self {
        Self {
            base: Instant::now(),
            cmd_write_lock: Mutex::new(()),
            cmd_version: AtomicU64::new(0),
            cmd_seq: AtomicU64::new(0),
            cmd_end_seq: AtomicU64::new(0),
            cmd_start: AtomicU64::new(0),
            cmd_end: AtomicU64::new(0),
            cmd_play: AtomicBool::new(false),
            offline: AtomicBool::new(false),
            live_dev_rate: AtomicU32::new(0),
            live_info: Mutex::new(None),
            wake_event: Mutex::new(0),
            volume_bits: AtomicU32::new(1.0f32.to_bits()),
            cmd_speed_bits: AtomicU64::new(DEFAULT_PLAYBACK_SPEED.to_bits()),
            eq_write_lock: Mutex::new(()),
            eq_version: AtomicU64::new(0),
            eq_enabled: AtomicBool::new(false),
            eq_auto_headroom: AtomicBool::new(true),
            eq_bands_bits: std::array::from_fn(|_| AtomicU32::new(0.0f32.to_bits())),
            clk_version: AtomicU64::new(0),
            clk_seq: AtomicU64::new(0),
            clk_end_seq: AtomicU64::new(0),
            clk_start: AtomicU64::new(0),
            clk_end: AtomicU64::new(0),
            clk_total_frames: AtomicU64::new(0),
            clk_emitted: AtomicU64::new(0),
            clk_buffer: AtomicU64::new(0),
            clk_target: AtomicU64::new(0),
            clk_src_pos_bits: AtomicU64::new(0.0f64.to_bits()),
            clk_buf_src_bits: AtomicU64::new(0.0f64.to_bits()),
            clk_speed_bits: AtomicU64::new(DEFAULT_PLAYBACK_SPEED.to_bits()),
            clk_prev_speed_bits: AtomicU64::new(DEFAULT_PLAYBACK_SPEED.to_bits()),
            clk_speed_change_audible_ns: AtomicU64::new(0),
            clk_speed_change_src_bits: AtomicU64::new(0.0f64.to_bits()),
            clk_stretcher_latency: AtomicU64::new(0),
            clk_cb_ns: AtomicU64::new(0),
            clk_latency_ns: AtomicU64::new(0),
            clk_playing: AtomicBool::new(false),
            cb_count: AtomicU64::new(0),
            cb_busy_ns: AtomicU64::new(0),
            cb_max_ns: AtomicU64::new(0),
            cb_frames: AtomicU64::new(0),
        }
    }

    /// Nanoseconds since this state was created (monotonic).
    pub(crate) fn now_ns(&self) -> u64 {
        u64::try_from(self.base.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }

    pub(crate) fn set_wake_event(&self, raw_handle: usize) {
        let mut guard = self
            .wake_event
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *guard = raw_handle;
    }

    pub(crate) fn signal_wake(&self) {
        let guard = self
            .wake_event
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        crate::ffi::signal_event_handle(*guard);
    }

    /// Requests playback of source frames `[start, end)`; returns the command sequence number.
    pub(crate) fn play(&self, start: u64, end: u64) -> u64 {
        let seq = {
            let _guard = self
                .cmd_write_lock
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let v = self.cmd_version.load(Ordering::Relaxed);
            self.cmd_version.store(v.wrapping_add(1), Ordering::Relaxed);
            fence(Ordering::Release);
            self.cmd_start.store(start, Ordering::Relaxed);
            self.cmd_end.store(end.max(start), Ordering::Relaxed);
            self.cmd_play.store(true, Ordering::Relaxed);
            let seq = self.cmd_seq.fetch_add(1, Ordering::Relaxed) + 1;
            let _ = self.cmd_end_seq.fetch_add(1, Ordering::Relaxed);
            self.cmd_version.store(v.wrapping_add(2), Ordering::Release);
            seq
        };
        self.signal_wake();
        seq
    }

    /// Requests a stop; returns the command sequence number.
    pub(crate) fn stop(&self) -> u64 {
        let seq = {
            let _guard = self
                .cmd_write_lock
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let v = self.cmd_version.load(Ordering::Relaxed);
            self.cmd_version.store(v.wrapping_add(1), Ordering::Relaxed);
            fence(Ordering::Release);
            self.cmd_play.store(false, Ordering::Relaxed);
            let seq = self.cmd_seq.fetch_add(1, Ordering::Relaxed) + 1;
            self.cmd_version.store(v.wrapping_add(2), Ordering::Release);
            seq
        };
        self.signal_wake();
        seq
    }

    /// Moves the end of the current range without restarting playback.
    pub(crate) fn set_end(&self, end: u64) {
        {
            let _guard = self
                .cmd_write_lock
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let v = self.cmd_version.load(Ordering::Relaxed);
            self.cmd_version.store(v.wrapping_add(1), Ordering::Relaxed);
            fence(Ordering::Release);
            let start = self.cmd_start.load(Ordering::Relaxed);
            self.cmd_end.store(end.max(start), Ordering::Relaxed);
            let _ = self.cmd_end_seq.fetch_add(1, Ordering::Relaxed);
            self.cmd_version.store(v.wrapping_add(2), Ordering::Release);
        }
        self.signal_wake();
    }

    pub(crate) fn set_offline(&self, offline: bool) {
        self.offline.store(offline, Ordering::Release);
    }

    pub(crate) fn is_offline(&self) -> bool {
        self.offline.load(Ordering::Acquire)
    }

    pub(crate) fn set_live_output_info(&self, info: crate::OutputInfo) {
        self.live_dev_rate
            .store(info.device_rate, Ordering::Release);
        if let Ok(mut guard) = self.live_info.lock() {
            *guard = Some(info);
        }
    }

    pub(crate) fn live_dev_rate(&self, fallback: u32) -> u32 {
        let r = self.live_dev_rate.load(Ordering::Acquire);
        if r > 0 { r } else { fallback }
    }

    pub(crate) fn live_output_info(&self) -> Option<crate::OutputInfo> {
        self.live_info.lock().ok().and_then(|g| g.clone())
    }

    pub(crate) fn set_volume(&self, volume: f32) {
        let v = if volume.is_finite() {
            volume.clamp(0.0, 4.0)
        } else {
            0.0
        };
        self.volume_bits.store(v.to_bits(), Ordering::Relaxed);
    }

    pub(crate) fn volume(&self) -> f32 {
        f32::from_bits(self.volume_bits.load(Ordering::Relaxed))
    }

    pub(crate) fn set_playback_speed(&self, speed: f64) {
        let snapped = snap_playback_speed(speed);
        self.cmd_speed_bits
            .store(snapped.to_bits(), Ordering::Relaxed);
    }

    pub(crate) fn playback_speed(&self) -> f64 {
        f64::from_bits(self.cmd_speed_bits.load(Ordering::Relaxed))
    }

    pub(crate) fn set_eq(&self, enabled: bool, bands_db: [f32; BAND_COUNT]) {
        let _guard = self
            .eq_write_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let v = self.eq_version.load(Ordering::Relaxed);
        self.eq_version.store(v.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);
        self.eq_enabled.store(enabled, Ordering::Relaxed);
        for (dst, &gain) in self.eq_bands_bits.iter().zip(bands_db.iter()) {
            let clean = if gain.is_finite() { gain } else { 0.0 };
            dst.store(clean.to_bits(), Ordering::Relaxed);
        }
        self.eq_version.store(v.wrapping_add(2), Ordering::Release);
    }

    pub(crate) fn set_eq_auto_headroom(&self, enabled: bool) {
        let _guard = self
            .eq_write_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let v = self.eq_version.load(Ordering::Relaxed);
        self.eq_version.store(v.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);
        self.eq_auto_headroom.store(enabled, Ordering::Relaxed);
        self.eq_version.store(v.wrapping_add(2), Ordering::Release);
    }

    /// Wait-free read of the latest EQ parameters on the audio callback thread.
    fn try_read_eq(&self, last_version: u64) -> Option<(u64, EqParams)> {
        let v1 = self.eq_version.load(Ordering::Acquire);
        if v1 == last_version || (v1 & 1) == 1 {
            return None;
        }
        let enabled = self.eq_enabled.load(Ordering::Relaxed);
        let auto_headroom = self.eq_auto_headroom.load(Ordering::Relaxed);
        let mut bands_db = [0.0f32; BAND_COUNT];
        for (dst, src) in bands_db.iter_mut().zip(self.eq_bands_bits.iter()) {
            *dst = f32::from_bits(src.load(Ordering::Relaxed));
        }
        fence(Ordering::Acquire);
        if self.eq_version.load(Ordering::Relaxed) == v1 {
            Some((
                v1,
                EqParams {
                    enabled,
                    auto_headroom,
                    bands_db,
                },
            ))
        } else {
            None
        }
    }

    /// Wait-free read of the latest command on the audio thread. Returns `None` if nothing
    /// changed since `last_version` or a write is currently in progress.
    fn try_read_command(&self, last_version: u64) -> Option<(u64, u64, u64, u64, u64, bool)> {
        let v1 = self.cmd_version.load(Ordering::Acquire);
        if v1 == last_version || (v1 & 1) == 1 {
            return None;
        }
        let seq = self.cmd_seq.load(Ordering::Relaxed);
        let end_seq = self.cmd_end_seq.load(Ordering::Relaxed);
        let start = self.cmd_start.load(Ordering::Relaxed);
        let end = self.cmd_end.load(Ordering::Relaxed);
        let play = self.cmd_play.load(Ordering::Relaxed);
        fence(Ordering::Acquire);
        if self.cmd_version.load(Ordering::Relaxed) == v1 {
            Some((v1, seq, end_seq, start, end, play))
        } else {
            None
        }
    }

    fn read_command_steady(&self) -> (u64, u64, u64, u64, u64, bool) {
        loop {
            let v1 = self.cmd_version.load(Ordering::Acquire);
            if v1 & 1 == 1 {
                std::hint::spin_loop();
                continue;
            }
            let seq = self.cmd_seq.load(Ordering::Relaxed);
            let end_seq = self.cmd_end_seq.load(Ordering::Relaxed);
            let start = self.cmd_start.load(Ordering::Relaxed);
            let end = self.cmd_end.load(Ordering::Relaxed);
            let play = self.cmd_play.load(Ordering::Relaxed);
            fence(Ordering::Acquire);
            if self.cmd_version.load(Ordering::Relaxed) == v1 {
                return (v1, seq, end_seq, start, end, play);
            }
            std::hint::spin_loop();
        }
    }

    /// Reads `(seq, end_seq, start, end, play_requested)` atomically via the `cmd_version` seqlock.
    pub(crate) fn command_state_with_end_seq(&self) -> (u64, u64, u64, u64, bool) {
        let (_, seq, end_seq, start, end, play) = self.read_command_steady();
        (seq, end_seq, start, end, play)
    }

    /// Reads `(seq, start, end, play_requested)` atomically with respect to concurrent
    /// [`Self::play`], [`Self::stop`], and [`Self::set_end`] calls via the `cmd_version` seqlock.
    pub(crate) fn command_state(&self) -> (u64, u64, u64, bool) {
        let (seq, _, start, end, play) = self.command_state_with_end_seq();
        (seq, start, end, play)
    }

    pub(crate) fn command_seq_and_version(&self) -> (u64, u64) {
        let (ver, seq, _, _, _, _) = self.read_command_steady();
        (seq, ver)
    }

    pub(crate) fn play_requested(&self) -> bool {
        self.command_state().3
    }

    pub(crate) fn publish(&self, s: &ClockSnapshot) {
        let v = self.clk_version.load(Ordering::Relaxed);
        self.clk_version.store(v.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);
        self.clk_seq.store(s.seq, Ordering::Relaxed);
        self.clk_end_seq.store(s.end_seq, Ordering::Relaxed);
        self.clk_start.store(s.start, Ordering::Relaxed);
        self.clk_end.store(s.end, Ordering::Relaxed);
        self.clk_total_frames
            .store(s.total_frames, Ordering::Relaxed);
        self.clk_emitted.store(s.emitted, Ordering::Relaxed);
        self.clk_buffer.store(s.buffer, Ordering::Relaxed);
        self.clk_target.store(s.target, Ordering::Relaxed);
        self.clk_src_pos_bits
            .store(s.src_pos_at_cb.to_bits(), Ordering::Relaxed);
        self.clk_buf_src_bits
            .store(s.buffer_src_frames.to_bits(), Ordering::Relaxed);
        self.clk_speed_bits
            .store(s.speed.to_bits(), Ordering::Relaxed);
        self.clk_prev_speed_bits
            .store(s.prev_speed.to_bits(), Ordering::Relaxed);
        self.clk_speed_change_audible_ns
            .store(s.speed_change_audible_ns, Ordering::Relaxed);
        self.clk_speed_change_src_bits
            .store(s.speed_change_src_pos.to_bits(), Ordering::Relaxed);
        self.clk_stretcher_latency
            .store(s.stretcher_latency_frames, Ordering::Relaxed);
        self.clk_cb_ns.store(s.cb_ns, Ordering::Relaxed);
        self.clk_latency_ns.store(s.latency_ns, Ordering::Relaxed);
        self.clk_playing.store(s.playing, Ordering::Relaxed);
        self.clk_version.store(v.wrapping_add(2), Ordering::Release);
    }

    pub(crate) fn snapshot(&self) -> ClockSnapshot {
        loop {
            let v1 = self.clk_version.load(Ordering::Acquire);
            if v1 & 1 == 1 {
                std::hint::spin_loop();
                continue;
            }
            let s = ClockSnapshot {
                seq: self.clk_seq.load(Ordering::Relaxed),
                end_seq: self.clk_end_seq.load(Ordering::Relaxed),
                start: self.clk_start.load(Ordering::Relaxed),
                end: self.clk_end.load(Ordering::Relaxed),
                total_frames: self.clk_total_frames.load(Ordering::Relaxed),
                emitted: self.clk_emitted.load(Ordering::Relaxed),
                buffer: self.clk_buffer.load(Ordering::Relaxed),
                target: self.clk_target.load(Ordering::Relaxed),
                src_pos_at_cb: f64::from_bits(self.clk_src_pos_bits.load(Ordering::Relaxed)),
                buffer_src_frames: f64::from_bits(self.clk_buf_src_bits.load(Ordering::Relaxed)),
                speed: f64::from_bits(self.clk_speed_bits.load(Ordering::Relaxed)),
                prev_speed: f64::from_bits(self.clk_prev_speed_bits.load(Ordering::Relaxed)),
                speed_change_audible_ns: self.clk_speed_change_audible_ns.load(Ordering::Relaxed),
                speed_change_src_pos: f64::from_bits(
                    self.clk_speed_change_src_bits.load(Ordering::Relaxed),
                ),
                stretcher_latency_frames: self.clk_stretcher_latency.load(Ordering::Relaxed),
                cb_ns: self.clk_cb_ns.load(Ordering::Relaxed),
                latency_ns: self.clk_latency_ns.load(Ordering::Relaxed),
                playing: self.clk_playing.load(Ordering::Relaxed),
            };
            fence(Ordering::Acquire);
            if self.clk_version.load(Ordering::Relaxed) == v1 {
                return s;
            }
        }
    }

    pub(crate) fn record_callback(&self, busy_ns: u64, frames: u64) {
        self.cb_count.fetch_add(1, Ordering::Relaxed);
        self.cb_busy_ns.fetch_add(busy_ns, Ordering::Relaxed);
        self.cb_max_ns.fetch_max(busy_ns, Ordering::Relaxed);
        self.cb_frames.fetch_add(frames, Ordering::Relaxed);
    }
}

/// Source position (fractional frames) heard at `now_ns`, from a clock snapshot.
///
/// The first frame of the latest buffer becomes audible at `cb_ns + latency_ns`; frames emitted
/// earlier are still draining from the device buffer until then. Accounts for active playback
/// speed (and in-flight live speed transitions draining through the device latency buffer) so
/// variable-speed playback stays monotonic and locked to the video timeline.
#[must_use]
pub(crate) fn position_at(s: &ClockSnapshot, now_ns: u64, src_rate: u32, _dev_rate: u32) -> f64 {
    let speed = if s.speed.is_finite() && s.speed > 0.0 {
        s.speed
    } else {
        DEFAULT_PLAYBACK_SPEED
    };
    let pos = if s.speed_change_audible_ns > 0 && now_ns < s.speed_change_audible_ns {
        let prev_speed = if s.prev_speed.is_finite() && s.prev_speed > 0.0 {
            s.prev_speed
        } else {
            speed
        };
        let until_change_s = (s.speed_change_audible_ns - now_ns) as f64 * 1e-9;
        s.speed_change_src_pos - until_change_s * f64::from(src_rate) * prev_speed
    } else {
        let elapsed_s = now_ns.saturating_sub(s.cb_ns) as f64 * 1e-9;
        let latency_s = s.latency_ns as f64 * 1e-9;
        s.src_pos_at_cb + (elapsed_s - latency_s) * f64::from(src_rate) * speed
    };
    let upper = (s.src_pos_at_cb + s.buffer_src_frames).min(s.end as f64);
    pos.clamp(s.start as f64, upper.max(s.start as f64))
}

/// Device frames produced by `src_frames` source frames at `speed`.
fn device_frames_for_speed(src_frames: u64, src_rate: u32, dev_rate: u32, speed: f64) -> u64 {
    if src_frames == 0 {
        return 0;
    }
    if speed.to_bits() == DEFAULT_PLAYBACK_SPEED.to_bits() {
        let num = u128::from(src_frames) * u128::from(dev_rate) + u128::from(src_rate) / 2;
        return u64::try_from(num / u128::from(src_rate.max(1))).unwrap_or(u64::MAX);
    }
    let dev_f = (src_frames as f64 * f64::from(dev_rate)) / (f64::from(src_rate.max(1)) * speed);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    {
        dev_f.round().clamp(0.0, u64::MAX as f64) as u64
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TailPadState {
    Clean,
    FlushedEndZeros,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SharedAttachState {
    Unattached,
    Attached,
}

/// Pull-model renderer running on the audio thread. Allocates only in [`Engine::new`].
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct Engine {
    source: Arc<dyn PcmSource>,
    rt_spatial: Option<crate::hlouis_spatial::RtSpatialRenderer>,
    src_ch: usize,
    dev_ch: usize,
    mixer: ChannelMixer,
    src_rate: u32,
    dev_rate: u32,
    src_per_dev: f64,
    total_frames: u64,
    resampler: Option<Fft<f32>>,
    stretcher: WsolaTimeStretcher,
    stretch_refill_iters: usize,
    stretch_active: bool,
    active_speed: f64,
    prev_speed: f64,
    speed_change_audible_ns: u64,
    speed_change_src_pos: f64,
    eq: GraphicEq,
    eq_version: u64,
    eq_pending_disable: bool,
    cmd_version: u64,
    in_buf: Vec<f32>,
    rs_out: Vec<f32>,
    rs_pos: usize,
    rs_len: usize,
    fifo: Vec<f32>,
    fifo_pos: usize,
    fifo_len: usize,
    fifo_src_per_frame: f64,
    crossfade_tail: Vec<f32>,
    crossfade_pos: usize,
    crossfade_len: usize,
    tail_pad: TailPadState,
    cursor: u64,
    start: u64,
    end: u64,
    requested_end: u64,
    target: u64,
    emitted: u64,
    src_emitted: f64,
    skip: usize,
    playing: bool,
    natural_eof: bool,
    applied_seq: u64,
    applied_end_seq: u64,
    attach_state: SharedAttachState,
    gain: f32,
    bed_gain: f32,
    end_fade_frames: usize,
}

impl Engine {
    pub(crate) fn new(
        source: Arc<dyn PcmSource>,
        dev_rate: u32,
        dev_channels: u16,
    ) -> Result<Self, crate::AudioOutError> {
        let src_layout = source.channel_layout();
        let dev_layout = ChannelLayout::from_channel_count(dev_channels.max(1));
        Self::new_with_layouts(source, dev_rate, dev_channels, src_layout, dev_layout)
    }

    fn validate_layouts(
        source: &dyn PcmSource,
        dev_channels: u16,
        src_layout: ChannelLayout,
        dev_layout: ChannelLayout,
    ) -> Result<(usize, usize), crate::AudioOutError> {
        let raw_src_ch = source.channels();
        if raw_src_ch == 0 || dev_channels == 0 {
            return Err(crate::AudioOutError::Config(format!(
                "channel count must be >= 1 (source={raw_src_ch}, device={dev_channels})"
            )));
        }
        if src_layout.channels() != raw_src_ch {
            return Err(crate::AudioOutError::Config(format!(
                "source layout channels ({}) mismatch source channels ({raw_src_ch})",
                src_layout.channels()
            )));
        }
        if dev_layout.channels() != dev_channels {
            return Err(crate::AudioOutError::Config(format!(
                "device layout channels ({}) mismatch device channels ({dev_channels})",
                dev_layout.channels()
            )));
        }
        Ok((usize::from(raw_src_ch), usize::from(dev_channels)))
    }

    pub(crate) fn new_with_layouts(
        source: Arc<dyn PcmSource>,
        dev_rate: u32,
        dev_channels: u16,
        src_layout: ChannelLayout,
        dev_layout: ChannelLayout,
    ) -> Result<Self, crate::AudioOutError> {
        let (src_ch, dev_ch) =
            Self::validate_layouts(source.as_ref(), dev_channels, src_layout, dev_layout)?;
        let src_rate = source.sample_rate().max(1);
        let dev_rate = dev_rate.max(1);
        let mixer = ChannelMixer::new_with_downmix(src_layout, dev_layout, source.downmix_levels());
        let resampler = if src_rate == dev_rate {
            None
        } else {
            Some(
                Fft::<f32>::new(
                    src_rate as usize,
                    dev_rate as usize,
                    RESAMPLER_CHUNK,
                    src_ch,
                    FixedSync::Input,
                )
                .map_err(|e| crate::AudioOutError::Resampler(e.to_string()))?,
            )
        };
        let stretcher = WsolaTimeStretcher::new(dev_rate, src_ch);
        let mut eq = GraphicEq::new(dev_rate, dev_ch.max(DEFAULT_MAX_CHANNELS));
        eq.prepare(dev_rate, dev_ch);

        let out_max = resampler
            .as_ref()
            .map_or(RESAMPLER_CHUNK, Resampler::output_frames_max);
        let in_max = resampler
            .as_ref()
            .map_or(RESAMPLER_CHUNK, Resampler::input_frames_max);
        let fifo_frames = out_max
            .max(RESAMPLER_CHUNK)
            .max(stretcher.max_latency_frames() * 2);
        let est_out_per_chunk = usize::try_from(
            ((RESAMPLER_CHUNK as u64) * u64::from(dev_rate) / u64::from(src_rate)).max(1),
        )
        .unwrap_or(1);
        let skip_chunks = resampler
            .as_ref()
            .map_or(0, |rs| rs.output_delay().div_ceil(est_out_per_chunk));
        let stretch_refill_iters = stretcher
            .max_refill_frames()
            .div_ceil(est_out_per_chunk)
            .saturating_add(skip_chunks)
            .saturating_add(8)
            .max(MAX_STRETCH_REFILL_ITERS);

        let rt_spatial = source
            .rt_spatial_source_config()
            .map(crate::hlouis_spatial::RtSpatialRenderer::from_config);

        Ok(Self {
            total_frames: source.total_frames(),
            source,
            rt_spatial,
            src_ch,
            dev_ch,
            mixer,
            src_rate,
            dev_rate,
            src_per_dev: f64::from(src_rate) / f64::from(dev_rate),
            resampler,
            stretcher,
            stretch_refill_iters,
            stretch_active: false,
            active_speed: DEFAULT_PLAYBACK_SPEED,
            prev_speed: DEFAULT_PLAYBACK_SPEED,
            speed_change_audible_ns: 0,
            speed_change_src_pos: 0.0,
            eq,
            eq_version: 0,
            eq_pending_disable: false,
            cmd_version: 0,
            in_buf: vec![0.0; in_max * src_ch],
            rs_out: vec![0.0; out_max.max(RESAMPLER_CHUNK) * src_ch],
            rs_pos: 0,
            rs_len: 0,
            fifo: vec![0.0; fifo_frames * src_ch],
            fifo_pos: 0,
            fifo_len: 0,
            fifo_src_per_frame: f64::from(src_rate) / f64::from(dev_rate),
            crossfade_tail: vec![0.0; CROSSFADE_FRAMES * src_ch],
            crossfade_pos: 0,
            crossfade_len: 0,
            tail_pad: TailPadState::Clean,
            cursor: 0,
            start: 0,
            end: 0,
            requested_end: 0,
            target: 0,
            emitted: 0,
            src_emitted: 0.0,
            skip: 0,
            playing: false,
            natural_eof: false,
            applied_seq: 0,
            applied_end_seq: 0,
            attach_state: SharedAttachState::Unattached,
            gain: 1.0,
            bed_gain: 1.0,
            end_fade_frames: 0,
        })
    }

    pub(crate) fn set_end_fade_enabled(&mut self, enabled: bool) {
        self.end_fade_frames = if enabled {
            (self.dev_rate as usize / 500).max(1)
        } else {
            0
        };
    }

    pub(crate) fn set_bed_gain(&mut self, gain: f32) {
        self.bed_gain = if gain.is_finite() && gain > 0.0 {
            gain
        } else {
            1.0
        };
    }

    #[inline]
    fn read_source_f32_from(
        rt_spatial: &mut Option<crate::hlouis_spatial::RtSpatialRenderer>,
        source: &dyn PcmSource,
        start_frame: u64,
        out: &mut [f32],
    ) -> usize {
        if let Some(rt) = rt_spatial.as_mut() {
            rt.read_f32(start_frame, out)
        } else {
            source.read_f32(start_frame, out)
        }
    }

    pub(crate) const fn source_rate(&self) -> u32 {
        self.src_rate
    }

    pub(crate) const fn device_rate(&self) -> u32 {
        self.dev_rate
    }

    pub(crate) const fn is_actively_playing(&self) -> bool {
        self.playing && self.emitted < self.target
    }

    fn finish_pending_eq_disable(&mut self) {
        if self.eq_pending_disable {
            self.eq.set_all_gains_db([0.0; BAND_COUNT]);
            self.eq.snap_smoothing();
            self.eq.set_enabled(false);
            self.eq_pending_disable = false;
        }
    }

    fn restart(&mut self, start: u64, end: u64, speed: f64, target_gain: f32) {
        let was_playing = self.is_actively_playing();
        self.requested_end = end;
        self.total_frames = self.total_frames.max(self.source.total_frames());
        let end = end.min(self.total_frames);
        self.start = start.min(end);
        self.end = end;
        self.cursor = self.start;
        self.active_speed = speed;
        self.prev_speed = speed;
        self.speed_change_audible_ns = 0;
        self.speed_change_src_pos = self.start as f64;
        self.stretch_active = speed.to_bits() != DEFAULT_PLAYBACK_SPEED.to_bits();
        self.target =
            device_frames_for_speed(self.end - self.start, self.src_rate, self.dev_rate, speed);
        self.emitted = 0;
        self.src_emitted = self.start as f64;
        self.rs_pos = 0;
        self.rs_len = 0;
        self.fifo_pos = 0;
        self.fifo_len = 0;
        self.fifo_src_per_frame = self.src_per_dev;
        self.crossfade_pos = 0;
        self.crossfade_len = 0;
        self.tail_pad = TailPadState::Clean;
        self.stretcher.reset();
        self.stretcher.set_speed(speed);
        self.finish_pending_eq_disable();
        self.eq.reset_states();
        if let Some(sp) = self.rt_spatial.as_mut() {
            sp.reset();
        }
        if let Some(rs) = self.resampler.as_mut() {
            rs.reset();
            self.skip = rs.output_delay();
        } else {
            self.skip = 0;
        }
        if !was_playing {
            // Snap gain when starting from stopped so the first rendered callback is deterministic
            // regardless of callback buffer size or prior stopped volume changes.
            self.gain = target_gain;
        }
        self.playing = true;
        self.natural_eof = false;
    }

    fn resume_at_position(
        &mut self,
        range_start: u64,
        resume_pos: u64,
        requested_end: u64,
        speed: f64,
        target_gain: f32,
    ) {
        self.restart(range_start, requested_end, speed, target_gain);
        let resume = resume_pos.clamp(self.start, self.end);
        if resume >= self.end {
            self.cursor = self.end;
            self.src_emitted = self.end as f64;
            self.emitted = self.target;
            self.playing = false;
            self.natural_eof = true;
            return;
        }
        self.cursor = resume;
        self.src_emitted = resume as f64;
        self.emitted =
            device_frames_for_speed(resume - self.start, self.src_rate, self.dev_rate, speed)
                .min(self.target);
    }

    fn apply_eq_params(&mut self, shared: &Shared) {
        if let Some((ver, params)) = shared.try_read_eq(self.eq_version) {
            self.eq_version = ver;
            self.eq.set_auto_headroom(params.auto_headroom);
            let live_playing = self.is_actively_playing() && shared.play_requested();
            if params.enabled {
                self.eq_pending_disable = false;
                if !live_playing {
                    // Stopped: snap immediately so the first rendered sample after `play()` uses
                    // the exact EQ settings with no ramp or residual from prior state.
                    self.eq.set_enabled(true);
                    self.eq.set_all_gains_db(params.bands_db);
                    self.eq.snap_smoothing();
                    self.eq.reset_states();
                } else if self.eq.is_enabled() {
                    self.eq.set_all_gains_db(params.bands_db);
                } else {
                    // Click-free live enable: start from flat unity and ramp over SMOOTHING_MS.
                    self.eq.set_all_gains_db([0.0; BAND_COUNT]);
                    self.eq.snap_smoothing();
                    self.eq.reset_states();
                    self.eq.set_enabled(true);
                    self.eq.set_all_gains_db(params.bands_db);
                }
            } else if self.eq.is_enabled() {
                if live_playing {
                    // Click-free live disable: ramp smoothly to flat unity, then bypass once settled.
                    self.eq.set_all_gains_db([0.0; BAND_COUNT]);
                    self.eq_pending_disable = true;
                } else {
                    // Stopped: bypass immediately so the next `play()` starts bit-identical.
                    self.eq.set_all_gains_db([0.0; BAND_COUNT]);
                    self.eq.snap_smoothing();
                    self.eq.reset_states();
                    self.eq.set_enabled(false);
                    self.eq_pending_disable = false;
                }
            }
        }
        if self.eq_pending_disable
            && (!self.is_actively_playing() || self.eq.is_bit_identical_bypass())
        {
            self.finish_pending_eq_disable();
        }
    }

    fn apply_speed_change(&mut self, new_speed: f64, cb_ns: u64, latency_ns: u64) {
        if new_speed.to_bits() == self.active_speed.to_bits() {
            return;
        }
        let old_speed = self.active_speed;
        let was_stretched = self.stretch_active;
        let now_stretched = new_speed.to_bits() != DEFAULT_PLAYBACK_SPEED.to_bits();
        self.active_speed = new_speed;

        if !self.is_actively_playing() {
            self.prev_speed = new_speed;
            self.speed_change_audible_ns = 0;
            self.stretch_active = now_stretched;
            self.stretcher.reset();
            self.stretcher.set_speed(new_speed);
            return;
        }

        if latency_ns > 0 {
            self.prev_speed = old_speed;
            self.speed_change_audible_ns = cb_ns.saturating_add(latency_ns);
            self.speed_change_src_pos = self.src_emitted;
        } else {
            self.prev_speed = new_speed;
            self.speed_change_audible_ns = 0;
            self.speed_change_src_pos = self.src_emitted;
        }

        // Recompute remaining device frames from current source position at the new speed.
        let src_rem = (self.end as f64 - self.src_emitted).max(0.0);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let rem_dev = ((src_rem / self.src_per_dev) / new_speed)
            .round()
            .clamp(0.0, u64::MAX as f64) as u64;
        self.target = self.emitted.saturating_add(rem_dev);

        if !was_stretched && now_stretched {
            // 1.0x -> non-1.0x: WSOLA hop 0 emits verbatim 1.0x frames tagged by `last_src_advanced()`.
            self.stretcher.reset();
            self.stretcher.set_speed(new_speed);
            self.stretch_active = true;
            // Move any buffered 1.0x FIFO frames into rs_out so stretcher consumes them first.
            if self.fifo_len > 0 {
                let ch = self.src_ch;
                let max_rs = self.rs_out.len() / ch;
                let keep = self.fifo_len.min(max_rs);
                self.rs_out[..keep * ch]
                    .copy_from_slice(&self.fifo[self.fifo_pos * ch..(self.fifo_pos + keep) * ch]);
                self.rs_pos = 0;
                self.rs_len = keep;
                self.fifo_pos = 0;
                self.fifo_len = 0;
            }
        } else if was_stretched && !now_stretched {
            self.transition_from_stretch_to_direct();
        } else {
            // non-1.0x -> non-1.0x: capture a short crossfade tail from the old speed buffers
            // before resetting and re-anchoring `cursor = src_emitted.round()`, eliminating
            // multi-millisecond A/V drift from buffered old-speed hops/FIFOs.
            self.transition_between_stretched_speeds(new_speed);
        }
    }

    fn capture_stretch_crossfade_tail(&mut self) -> usize {
        let ch = self.src_ch;
        let mut captured = 0usize;
        if self.fifo_len > 0 {
            let take = self.fifo_len.min(CROSSFADE_FRAMES);
            self.crossfade_tail[..take * ch]
                .copy_from_slice(&self.fifo[self.fifo_pos * ch..(self.fifo_pos + take) * ch]);
            captured = take;
        }
        for _ in 0..self.stretch_refill_iters {
            if captured >= CROSSFADE_FRAMES {
                break;
            }
            if self.rs_len == 0 && !self.produce_unscaled_to_rs_out() {
                break;
            }
            if self.rs_len == 0 {
                continue;
            }
            let input_slice = &self.rs_out[self.rs_pos * ch..(self.rs_pos + self.rs_len) * ch];
            let outcome = self.stretcher.process(
                input_slice,
                &mut self.crossfade_tail[captured * ch..CROSSFADE_FRAMES * ch],
            );
            self.rs_pos += outcome.input_frames_consumed;
            self.rs_len -= outcome.input_frames_consumed;
            if self.rs_len == 0 {
                self.rs_pos = 0;
            }
            captured += outcome.output_frames_written;
            if outcome.output_frames_written == 0 && outcome.input_frames_consumed == 0 {
                break;
            }
        }
        self.crossfade_pos = 0;
        self.crossfade_len = captured;
        captured
    }

    fn transition_between_stretched_speeds(&mut self, new_speed: f64) {
        let _ = self.capture_stretch_crossfade_tail();
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let anchor = self
            .src_emitted
            .round()
            .clamp(self.start as f64, self.end as f64) as u64;
        self.reanchor_buffers(anchor, false);
        self.stretcher.set_speed(new_speed);
        self.stretch_active = true;
    }

    fn transition_from_stretch_to_direct(&mut self) {
        // non-1.0x -> 1.0x: capture a full CROSSFADE_FRAMES tail from the stretcher before
        // resetting so the transition back to zero-latency 1.0x bypass is always click-free
        // (even when `fifo_len == 0` at 48 kHz / 480-frame WASAPI callbacks).
        self.stretcher.set_speed(DEFAULT_PLAYBACK_SPEED);
        let _ = self.capture_stretch_crossfade_tail();

        // Re-anchor direct 1.0x read cursor at the current audible source frame.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let anchor = self
            .src_emitted
            .round()
            .clamp(self.start as f64, self.end as f64) as u64;
        self.reanchor_buffers(anchor, false);
        self.stretch_active = false;
    }

    fn update_playback_end(&mut self, requested_end: u64) {
        if self.natural_eof {
            return;
        }
        self.total_frames = self.total_frames.max(self.source.total_frames());
        let clamped_end = requested_end.min(self.total_frames).max(self.start);
        if clamped_end != self.end {
            let old_end = self.end;
            self.end = clamped_end;
            if self.src_emitted > old_end as f64 && clamped_end > old_end {
                self.src_emitted = old_end as f64;
            }
            let src_rem = (self.end as f64 - self.src_emitted).max(0.0);
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let rem_dev = ((src_rem / self.src_per_dev) / self.active_speed)
                .round()
                .clamp(0.0, u64::MAX as f64) as u64;
            self.target = self.emitted.saturating_add(rem_dev);
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let anchor = self
                .src_emitted
                .round()
                .clamp(self.start as f64, clamped_end as f64) as u64;
            if self.target <= self.emitted {
                self.reanchor_buffers(anchor, true);
            } else if clamped_end > old_end && !self.natural_eof {
                self.playing = true;
                if self.tail_pad == TailPadState::FlushedEndZeros {
                    self.reanchor_buffers(anchor, false);
                } else {
                    self.cursor = self.cursor.max(anchor);
                }
            }
        }
    }

    pub(crate) fn apply_commands(&mut self, shared: &Shared, cb_ns: u64, latency_ns: u64) {
        // Apply EQ changes BEFORE Play/Stop so changes made while stopped snap immediately
        // before `restart()` sets `self.playing = true`.
        self.apply_eq_params(shared);
        let target_speed = shared.playback_speed();
        let target_gain = shared.volume();

        if self.attach_state == SharedAttachState::Unattached {
            self.attach_state = SharedAttachState::Attached;
            let (ver, seq, end_seq, start, end, play) = shared.read_command_steady();
            self.cmd_version = ver;
            self.applied_seq = seq;
            self.applied_end_seq = end_seq;
            self.requested_end = end;
            let snap = shared.snapshot();
            if seq != 0 && snap.seq == seq {
                // Replacement Engine attaching to an already-started Shared stream after device
                // disconnect/reconnect: resume at `snap.src_pos_at_cb` or respect natural EOF.
                if !play || !snap.playing {
                    self.total_frames = self.total_frames.max(self.source.total_frames());
                    self.start = snap.start;
                    self.end = snap.end;
                    self.target = snap.target;
                    self.emitted = snap.emitted.saturating_add(snap.buffer);
                    self.src_emitted =
                        (snap.src_pos_at_cb + snap.buffer_src_frames).min(snap.end as f64);
                    self.active_speed = target_speed;
                    self.prev_speed = target_speed;
                    self.speed_change_audible_ns = 0;
                    self.stretch_active =
                        target_speed.to_bits() != DEFAULT_PLAYBACK_SPEED.to_bits();
                    self.stretcher.set_speed(target_speed);
                    self.playing = false;
                    self.natural_eof = true;
                    if let Some(sp) = self.rt_spatial.as_mut() {
                        sp.reset();
                    }
                } else {
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    let resume_pos = snap.src_pos_at_cb.round().max(0.0) as u64;
                    self.resume_at_position(start, resume_pos, end, target_speed, target_gain);
                }
            } else if seq != 0 && play {
                self.restart(start, end, target_speed, target_gain);
            }
        } else if let Some((ver, seq, end_seq, start, end, play)) =
            shared.try_read_command(self.cmd_version)
        {
            self.cmd_version = ver;
            self.applied_end_seq = end_seq;
            if seq != self.applied_seq {
                self.applied_seq = seq;
                if play {
                    self.restart(start, end, target_speed, target_gain);
                } else {
                    self.playing = false;
                    self.natural_eof = false;
                    self.speed_change_audible_ns = 0;
                    self.stretcher.reset();
                    self.finish_pending_eq_disable();
                    self.eq.reset_states();
                    if let Some(sp) = self.rt_spatial.as_mut() {
                        sp.reset();
                    }
                    self.crossfade_pos = 0;
                    self.crossfade_len = 0;
                }
            } else if self.playing {
                self.requested_end = end;
            }
        }
        if self.playing
            || (!self.natural_eof && shared.play_requested() && self.requested_end > self.end)
        {
            self.update_playback_end(self.requested_end);
        }
        self.apply_speed_change(target_speed, cb_ns, latency_ns);
    }

    pub(crate) fn sync_commands_and_publish(
        &mut self,
        shared: &Shared,
        cb_ns: u64,
        latency_ns: u64,
    ) {
        self.apply_commands(shared, cb_ns, latency_ns);
        let stretcher_latency_frames = if self.stretch_active && self.is_actively_playing() {
            self.stretcher.latency_frames() as u64
        } else {
            0
        };
        shared.publish(&ClockSnapshot {
            seq: self.applied_seq,
            end_seq: self.applied_end_seq,
            start: self.start,
            end: self.end,
            total_frames: self.total_frames,
            emitted: self.emitted,
            buffer: 0,
            target: self.target,
            src_pos_at_cb: self.src_emitted,
            buffer_src_frames: 0.0,
            speed: self.active_speed,
            prev_speed: self.prev_speed,
            speed_change_audible_ns: self.speed_change_audible_ns,
            speed_change_src_pos: self.speed_change_src_pos,
            stretcher_latency_frames,
            cb_ns,
            latency_ns,
            playing: self.playing,
        });
    }

    fn reanchor_buffers(&mut self, anchor: u64, clear_crossfade: bool) {
        self.cursor = anchor;
        self.fifo_pos = 0;
        self.fifo_len = 0;
        self.rs_pos = 0;
        self.rs_len = 0;
        if clear_crossfade {
            self.crossfade_pos = 0;
            self.crossfade_len = 0;
        }
        self.tail_pad = TailPadState::Clean;
        self.stretcher.reset();
        if let Some(rs) = self.resampler.as_mut() {
            rs.reset();
            self.skip = rs.output_delay();
        }
    }

    /// Reads and (if needed) resamples one chunk into `self.rs_out`, updating `rs_pos`/`rs_len`.
    fn produce_unscaled_to_rs_out(&mut self) -> bool {
        let ch = self.src_ch;
        self.rs_pos = 0;
        self.rs_len = 0;
        let Some(rs) = self.resampler.as_mut() else {
            let n = RESAMPLER_CHUNK;
            let dst = &mut self.rs_out[..n * ch];
            let avail = usize::try_from(self.end.saturating_sub(self.cursor))
                .unwrap_or(n)
                .min(n);
            if avail == 0 {
                if self.emitted >= self.target {
                    return false;
                }
                dst.fill(0.0);
                self.tail_pad = TailPadState::FlushedEndZeros;
                self.rs_len = n;
                return true;
            }
            let got = Self::read_source_f32_from(
                &mut self.rt_spatial,
                &*self.source,
                self.cursor,
                &mut dst[..avail * ch],
            )
            .min(avail);
            if got < avail {
                dst[got * ch..avail * ch].fill(0.0);
            }
            self.cursor += avail as u64;
            self.rs_len = avail;
            return true;
        };
        let need = rs.input_frames_next();
        let avail = usize::try_from(self.end.saturating_sub(self.cursor))
            .unwrap_or(need)
            .min(need);
        if avail == 0 && self.emitted >= self.target {
            return false;
        }
        let input = &mut self.in_buf[..need * ch];
        let got = if avail > 0 {
            Self::read_source_f32_from(
                &mut self.rt_spatial,
                &*self.source,
                self.cursor,
                &mut input[..avail * ch],
            )
            .min(avail)
        } else {
            0
        };
        if got < need {
            input[got * ch..].fill(0.0);
        }
        if avail < need {
            self.tail_pad = TailPadState::FlushedEndZeros;
        }
        self.cursor += avail as u64;
        let out_frames = self.rs_out.len() / ch;
        let (Ok(inp), Ok(mut out)) = (
            InterleavedSlice::new(&self.in_buf[..need * ch], ch, need),
            InterleavedSlice::new_mut(&mut self.rs_out[..], ch, out_frames),
        ) else {
            return false;
        };
        let Ok((_, produced)) = rs.process_into_buffer(&inp, &mut out, None) else {
            return false;
        };
        let skip = self.skip.min(produced);
        self.skip -= skip;
        self.rs_pos = skip;
        self.rs_len = produced - skip;
        true
    }

    /// Refills the FIFO with one chunk (direct or time-stretched). Returns `false` if nothing
    /// could be produced.
    fn produce(&mut self) -> bool {
        let ch = self.src_ch;
        self.fifo_pos = 0;
        self.fifo_len = 0;

        if !self.stretch_active {
            if self.resampler.is_none() {
                let n = RESAMPLER_CHUNK;
                let dst = &mut self.fifo[..n * ch];
                let avail = usize::try_from(self.end.saturating_sub(self.cursor))
                    .unwrap_or(n)
                    .min(n);
                if avail == 0 {
                    return false;
                }
                let got = Self::read_source_f32_from(
                    &mut self.rt_spatial,
                    &*self.source,
                    self.cursor,
                    &mut dst[..avail * ch],
                )
                .min(avail);
                if got < avail {
                    dst[got * ch..avail * ch].fill(0.0);
                }
                self.cursor += avail as u64;
                self.fifo_len = avail;
                self.fifo_src_per_frame = self.src_per_dev;
                return true;
            }
            if !self.produce_unscaled_to_rs_out() {
                return false;
            }
            let n = self.rs_len;
            self.fifo[..n * ch]
                .copy_from_slice(&self.rs_out[self.rs_pos * ch..(self.rs_pos + n) * ch]);
            self.rs_pos = 0;
            self.rs_len = 0;
            self.fifo_len = n;
            self.fifo_src_per_frame = self.src_per_dev;
            return true;
        }

        // Stretched path: feed unscaled device-rate chunks into WsolaTimeStretcher until output
        // frames are ready.
        for _ in 0..self.stretch_refill_iters {
            if self.rs_len == 0 && !self.produce_unscaled_to_rs_out() {
                return false;
            }
            if self.rs_len == 0 {
                continue;
            }
            let input_slice = &self.rs_out[self.rs_pos * ch..(self.rs_pos + self.rs_len) * ch];
            let outcome = self.stretcher.process(input_slice, &mut self.fifo[..]);
            self.rs_pos += outcome.input_frames_consumed;
            self.rs_len -= outcome.input_frames_consumed;
            if self.rs_len == 0 {
                self.rs_pos = 0;
            }
            if outcome.output_frames_written > 0 {
                self.fifo_len = outcome.output_frames_written;
                let eff_rate =
                    self.stretcher.last_src_advanced() / (outcome.output_frames_written as f64);
                self.fifo_src_per_frame = eff_rate * self.src_per_dev;
                return true;
            }
            if outcome.input_frames_consumed == 0 {
                break;
            }
        }
        false
    }

    #[inline]
    fn render_passthrough_fast(
        &mut self,
        out: &mut [f32],
        frames: usize,
        step: f32,
        unity_gain: bool,
    ) -> usize {
        let remaining = usize::try_from(self.target - self.emitted).unwrap_or(usize::MAX);
        let n = frames.min(remaining);
        if n == 0 {
            return 0;
        }
        let ch = self.dev_ch;
        let dst = &mut out[..n * ch];
        let avail = usize::try_from(self.end.saturating_sub(self.cursor))
            .unwrap_or(n)
            .min(n);
        let got = if avail > 0 {
            Self::read_source_f32_from(
                &mut self.rt_spatial,
                &*self.source,
                self.cursor,
                &mut dst[..avail * ch],
            )
            .min(avail)
        } else {
            0
        };
        if got < n {
            dst[got * ch..].fill(0.0);
        }
        if !unity_gain {
            apply_gain_in_place(dst, ch, self.gain, step);
        }
        self.cursor += n as u64;
        self.emitted += n as u64;
        self.src_emitted += n as f64 * self.src_per_dev * self.active_speed;
        n
    }

    #[inline]
    fn render_buffered(
        &mut self,
        out: &mut [f32],
        frames: usize,
        step: f32,
        eq_bypassed: bool,
    ) -> usize {
        let mut written = 0usize;
        while written < frames {
            if !self.playing || self.emitted >= self.target {
                break;
            }
            if self.fifo_len == 0 {
                if !self.produce() {
                    break;
                }
                continue;
            }
            let remaining = usize::try_from(self.target - self.emitted).unwrap_or(usize::MAX);
            let n = (frames - written).min(self.fifo_len).min(remaining);
            let fifo_start = self.fifo_pos * self.src_ch;
            let fifo_end = (self.fifo_pos + n) * self.src_ch;
            if self.crossfade_len > 0 {
                blend_crossfade(
                    &self.crossfade_tail,
                    &mut self.crossfade_pos,
                    &mut self.crossfade_len,
                    &mut self.fifo[fifo_start..fifo_end],
                    self.src_ch,
                    n,
                );
            }
            let src = &self.fifo[fifo_start..fifo_end];
            let dst = &mut out[written * self.dev_ch..(written + n) * self.dev_ch];
            if eq_bypassed {
                let mut gain = self.gain + step * written as f32;
                self.mixer.mix_frames(src, dst, &mut gain, step);
            } else {
                // Map channels at unity gain first so EQ runs before user volume scaling.
                let mut unity = 1.0f32;
                self.mixer.mix_frames(src, dst, &mut unity, 0.0);
            }
            written += n;
            self.emitted += n as u64;
            self.src_emitted += (n as f64) * self.fifo_src_per_frame;
            self.fifo_pos += n;
            self.fifo_len -= n;
        }
        written
    }

    #[inline]
    fn post_process_output(
        &mut self,
        out: &mut [f32],
        written: usize,
        step: f32,
        unity_gain: bool,
        eq_bypassed: bool,
        emitted_before: u64,
    ) {
        if written == 0 {
            return;
        }
        let has_bed_gain = (self.bed_gain - 1.0).abs() > 1e-6;
        let active = &mut out[..written * self.dev_ch];

        // Apply spatial bed gain *prior* to GraphicEq's soft-limiter (or via `soft_limit` when EQ
        // is bypassed), then run 10-band EQ and user volume scaling before end-of-range fade.
        if has_bed_gain {
            for s in active.iter_mut() {
                *s *= self.bed_gain;
                if eq_bypassed {
                    *s = crate::layout::soft_limit(*s);
                }
            }
        }

        // Apply 10-band graphic EQ at device rate & channel count, then user volume ramp,
        // and apply the end-of-range fade last so IIR biquad tails taper cleanly to 0.0.
        if !eq_bypassed {
            self.eq.process(active, self.dev_ch, self.dev_rate);
            if !unity_gain {
                apply_gain_in_place(active, self.dev_ch, self.gain, step);
                if has_bed_gain {
                    for s in active.iter_mut() {
                        *s = crate::layout::soft_limit(*s);
                    }
                }
            }
        }

        if self.end_fade_frames > 0 && self.target > 0 {
            let fade_len = (self.end_fade_frames as u64).min(self.target);
            let fade_start = self.target - fade_len;
            let chunk_end = emitted_before + written as u64;
            if chunk_end > fade_start {
                apply_end_fade(active, self.dev_ch, emitted_before, fade_start, fade_len);
            }
        }
    }

    /// Renders one interleaved device buffer and publishes the clock for it.
    pub(crate) fn render(&mut self, shared: &Shared, out: &mut [f32], cb_ns: u64, latency_ns: u64) {
        self.apply_commands(shared, cb_ns, latency_ns);
        let frames = out.len() / self.dev_ch;
        let emitted_before = self.emitted;
        let src_pos_before = self.src_emitted;

        let target_gain = shared.volume();
        let step = if frames > 0 {
            (target_gain - self.gain) / frames as f32
        } else {
            0.0
        };
        let eq_bypassed = self.eq.is_bit_identical_bypass();
        let unity_gain = self.gain.to_bits() == 1.0f32.to_bits() && step == 0.0;

        // Zero-copy fast path for 1.0x same-rate same-channel passthrough with EQ bypassed.
        let written = if self.playing
            && self.emitted < self.target
            && self.resampler.is_none()
            && !self.stretch_active
            && self.crossfade_len == 0
            && self.fifo_len == 0
            && self.mixer.is_identity()
            && eq_bypassed
        {
            self.render_passthrough_fast(out, frames, step, unity_gain)
        } else {
            self.render_buffered(out, frames, step, eq_bypassed)
        };

        if written < frames {
            out[written * self.dev_ch..].fill(0.0);
        }

        self.post_process_output(out, written, step, unity_gain, eq_bypassed, emitted_before);

        let latency_src_frames =
            (latency_ns as f64 * 1e-9) * f64::from(self.src_rate.max(1)) * self.active_speed;
        let draining_done =
            self.emitted >= self.target && src_pos_before >= (self.end as f64) + latency_src_frames;

        if self.playing && !draining_done {
            // Trailing silence still advances the timeline while previously written audio drains
            // through the WASAPI hardware buffer (`latency_ns`).
            let silence = (frames - written) as u64;
            self.emitted += silence;
            self.src_emitted += silence as f64 * self.src_per_dev * self.active_speed;
        }
        let published_buffer = self.emitted - emitted_before;
        let published_buf_src = self.src_emitted - src_pos_before;
        if self.playing && draining_done {
            self.playing = false;
            self.speed_change_audible_ns = 0;
            if let Some(sp) = self.rt_spatial.as_mut() {
                sp.reset();
            }
            if self.end >= self.requested_end {
                self.natural_eof = true;
            }
        }
        self.gain = target_gain;

        let stretcher_latency_frames = if self.stretch_active && self.is_actively_playing() {
            self.stretcher.latency_frames() as u64
        } else {
            0
        };

        shared.publish(&ClockSnapshot {
            seq: self.applied_seq,
            end_seq: self.applied_end_seq,
            start: self.start,
            end: self.end,
            total_frames: self.total_frames,
            emitted: emitted_before,
            buffer: published_buffer,
            target: self.target,
            src_pos_at_cb: src_pos_before,
            buffer_src_frames: published_buf_src,
            speed: self.active_speed,
            prev_speed: self.prev_speed,
            speed_change_audible_ns: self.speed_change_audible_ns,
            speed_change_src_pos: self.speed_change_src_pos,
            stretcher_latency_frames,
            cb_ns,
            latency_ns,
            playing: self.playing,
        });
    }
}

/// Blends `tail` into `dst` (`n` frames of `ch`) for a click-free exit from WSOLA back to `1.0x`.
#[inline]
fn blend_crossfade(
    tail: &[f32],
    pos: &mut usize,
    len: &mut usize,
    dst: &mut [f32],
    ch: usize,
    n: usize,
) {
    let rem = *len - *pos;
    let blend = n.min(rem);
    let denom = (*len + 1) as f32;
    for f in 0..blend {
        let alpha = (*pos + f + 1) as f32 / denom;
        let inv = 1.0 - alpha;
        let tail_off = (*pos + f) * ch;
        let dst_off = f * ch;
        for c in 0..ch {
            dst[dst_off + c] = tail[tail_off + c] * inv + dst[dst_off + c] * alpha;
        }
    }
    *pos += blend;
    if *pos >= *len {
        *pos = 0;
        *len = 0;
    }
}

#[inline]
fn apply_end_fade(buf: &mut [f32], ch: usize, emitted_before: u64, fade_start: u64, fade_len: u64) {
    let start_idx = usize::try_from(fade_start.saturating_sub(emitted_before)).unwrap_or(0);
    let len_f = fade_len.max(1) as f64;
    for (idx, frame) in buf.chunks_exact_mut(ch).enumerate().skip(start_idx) {
        let abs_pos = emitted_before + idx as u64;
        if abs_pos >= fade_start {
            let step = abs_pos - fade_start + 1;
            let t = (step as f64 / len_f).min(1.0);
            #[allow(clippy::cast_possible_truncation)]
            let env = f64::midpoint(1.0, (std::f64::consts::PI * t).cos()) as f32;
            for sample in frame {
                *sample *= env;
            }
        }
    }
}

#[inline]
fn apply_gain_in_place(buf: &mut [f32], ch: usize, start_gain: f32, step: f32) {
    if step == 0.0 {
        for s in buf.iter_mut() {
            *s *= start_gain;
        }
        return;
    }
    let mut g = start_gain;
    for frame in buf.chunks_exact_mut(ch) {
        for s in frame {
            *s *= g;
        }
        g += step;
    }
}

#[cfg(test)]
#[allow(clippy::chunks_exact_to_as_chunks)]
mod tests {
    use super::*;
    use audio_cache::{AudioCache, AudioCacheConfig};

    fn tone_cache(rate: u32, channels: u16, frames: u64, freq: f64) -> Arc<AudioCache<f32>> {
        let cfg = AudioCacheConfig::new(rate, channels, frames, 64 << 20);
        let cache = AudioCache::<f32>::new(cfg).unwrap();
        let ch = usize::from(channels);
        let bf = cache.config().block_frames;
        let blocks = usize::try_from(frames).unwrap().div_ceil(bf);
        for b in 0..blocks {
            let n = bf.min(usize::try_from(frames).unwrap() - b * bf);
            let mut data = vec![0.0f32; n * ch];
            for i in 0..n {
                let t = (b * bf + i) as f64 / f64::from(rate);
                #[allow(clippy::cast_possible_truncation)]
                let v = (0.5 * (2.0 * std::f64::consts::PI * freq * t).sin()) as f32;
                data[i * ch..(i + 1) * ch].fill(v);
            }
            cache.put_block(b, data.into_boxed_slice()).unwrap();
        }
        Arc::new(cache)
    }

    fn render_all(engine: &mut Engine, shared: &Shared, dev_ch: usize, max: usize) -> Vec<f32> {
        let mut all = Vec::new();
        let mut buf = vec![0.0f32; 480 * dev_ch];
        for _ in 0..max {
            engine.render(shared, &mut buf, 0, 0);
            all.extend_from_slice(&buf);
        }
        all
    }

    /// Estimates frequency from zero crossings of channel 0.
    fn zero_cross_freq(samples: &[f32], ch: usize, rate: u32) -> f64 {
        let mono: Vec<f32> = samples.chunks_exact(ch).map(|f| f[0]).collect();
        let first = mono.iter().position(|v| v.abs() > 0.1).unwrap_or(0);
        let last = mono
            .iter()
            .rposition(|v| v.abs() > 0.1)
            .unwrap_or(mono.len());
        let seg = &mono[first..last];
        let crossings = seg.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count();
        crossings as f64 * f64::from(rate) / seg.len() as f64
    }

    #[test]
    fn same_rate_plays_exact_range_then_silence() {
        let src = tone_cache(48_000, 2, 48_000, 440.0);
        let shared = Shared::new();
        let mut eng = Engine::new(src.clone(), 48_000, 2).unwrap();
        shared.play(1_000, 1_000 + 4_800);
        let out = render_all(&mut eng, &shared, 2, 20);
        let nonzero_frames = out
            .chunks_exact(2)
            .rposition(|f| f[0] != 0.0)
            .map_or(0, |p| p + 1);
        assert!(
            nonzero_frames <= 4_800 && nonzero_frames > 4_700,
            "{nonzero_frames}"
        );
        // Exact sample match with the source.
        let mut expect = vec![0.0f32; 4_800 * 2];
        src.read_frames(1_000, &mut expect).unwrap();
        assert_eq!(&out[..4_800 * 2], &expect[..]);
        let snap = shared.snapshot();
        assert_eq!(snap.target, 4_800);
        assert_eq!(snap.stretcher_latency_frames, 0);
        assert!(snap.emitted + snap.buffer >= 4_800);
    }

    #[test]
    fn resamples_44k1_to_48k_keeping_pitch_and_length() {
        let src = tone_cache(44_100, 1, 44_100, 1_000.0);
        let shared = Shared::new();
        let mut eng = Engine::new(src, 48_000, 2).unwrap();
        shared.play(0, 44_100);
        let out = render_all(&mut eng, &shared, 2, 110);
        let snap = shared.snapshot();
        assert_eq!(snap.target, 48_000);
        let f = zero_cross_freq(&out, 2, 48_000);
        assert!((f - 1_000.0).abs() < 5.0, "measured {f} Hz");
        // Mono fans out to both device channels.
        assert!(
            out.chunks_exact(2)
                .all(|fr| (fr[0] - fr[1]).abs() < f32::EPSILON)
        );
        // Output is aligned: tone starts within a few frames of the range start.
        let onset = out
            .chunks_exact(2)
            .position(|fr| fr[0].abs() > 0.05)
            .unwrap();
        assert!(onset < 16, "onset at {onset}");
    }

    #[test]
    fn stop_volume_and_live_end_change() {
        let src = tone_cache(48_000, 2, 96_000, 440.0);
        let shared = Shared::new();
        let mut eng = Engine::new(src, 48_000, 2).unwrap();
        let mut buf = vec![0.0f32; 480 * 2];

        shared.set_volume(0.0);
        shared.play(0, 96_000);
        eng.render(&shared, &mut buf, 0, 0);
        eng.render(&shared, &mut buf, 0, 0);
        assert!(buf.iter().all(|v| *v == 0.0));

        shared.set_volume(1.0);
        shared.set_end(1_920);
        eng.render(&shared, &mut buf, 0, 0);
        assert_eq!(shared.snapshot().target, 1_920);
        eng.render(&shared, &mut buf, 0, 0);
        eng.render(&shared, &mut buf, 0, 0);
        assert!(buf.iter().all(|v| *v == 0.0), "past the new end");

        shared.play(0, 96_000);
        eng.render(&shared, &mut buf, 0, 0);
        assert!(buf.iter().any(|v| *v != 0.0));
        shared.stop();
        eng.render(&shared, &mut buf, 0, 0);
        assert!(buf.iter().all(|v| *v == 0.0));
        assert!(!shared.snapshot().playing);
    }

    #[test]
    fn clock_compensates_latency_and_interpolates() {
        let snap = ClockSnapshot {
            seq: 1,
            end_seq: 1,
            start: 10_000,
            end: 106_000,
            total_frames: 200_000,
            emitted: 48_000,
            buffer: 480,
            target: 96_000,
            src_pos_at_cb: 58_000.0,
            buffer_src_frames: 480.0,
            speed: 1.0,
            prev_speed: 1.0,
            speed_change_audible_ns: 0,
            speed_change_src_pos: 0.0,
            stretcher_latency_frames: 0,
            cb_ns: 1_000_000_000,
            latency_ns: 20_000_000,
            playing: true,
        };
        // At callback time, audible position is 20 ms behind what was emitted.
        let p0 = position_at(&snap, 1_000_000_000, 48_000, 48_000);
        assert!((p0 - (10_000.0 + 48_000.0 - 960.0)).abs() < 1e-6);
        // 5 ms later it has advanced by 240 frames.
        let p1 = position_at(&snap, 1_005_000_000, 48_000, 48_000);
        assert!((p1 - p0 - 240.0).abs() < 1e-6);
        // Never runs ahead of what was written.
        let p2 = position_at(&snap, 2_000_000_000, 48_000, 48_000);
        assert!((p2 - (10_000.0 + 48_480.0)).abs() < 1e-6);
        // Variable speed 2.0x advances twice as fast in source frames.
        let snap2x = ClockSnapshot {
            speed: 2.0,
            buffer_src_frames: 960.0,
            ..snap
        };
        let q0 = position_at(&snap2x, 1_000_000_000, 48_000, 48_000);
        let q1 = position_at(&snap2x, 1_005_000_000, 48_000, 48_000);
        assert!((q1 - q0 - 480.0).abs() < 1e-6);
    }

    #[test]
    fn downmix_and_upmix() {
        let c = std::f32::consts::FRAC_1_SQRT_2;
        let mut g = 1.0;
        let mut out = [0.0f32; 2];
        let quad_to_stereo = ChannelMixer::new(ChannelLayout::Quad, ChannelLayout::Stereo);
        quad_to_stereo.mix_frames(&[0.2, 0.4, 0.6, 0.8], &mut out, &mut g, 0.0);
        let s = crate::layout::stereo_downmix_norm(
            ChannelLayout::Quad,
            crate::layout::DownmixLevels::default(),
        );
        let exp_l = (0.2 + c * 0.6) * s;
        let exp_r = (0.4 + c * 0.8) * s;
        assert!((out[0] - exp_l).abs() < 1e-6 && (out[1] - exp_r).abs() < 1e-6);

        let mut out6 = [9.0f32; 6];
        let stereo_to_51 = ChannelMixer::new(ChannelLayout::Stereo, ChannelLayout::Layout5Point1);
        stereo_to_51.mix_frames(&[0.1, 0.2], &mut out6, &mut g, 0.0);
        assert_eq!(out6, [0.1, 0.2, 0.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn stretcher_preserves_pitch_and_scales_duration() {
        for (speed, blocks) in [(0.5, 205), (0.75, 139), (1.5, 72), (2.0, 55)] {
            let src = tone_cache(48_000, 2, 96_000, 440.0);
            let shared = Shared::new();
            let mut eng = Engine::new(src, 48_000, 2).unwrap();
            shared.set_playback_speed(speed);
            shared.play(0, 48_000);
            let mut out = Vec::new();
            let mut buf = vec![0.0f32; 480 * 2];
            let mut max_stretcher_latency = 0u64;
            for b in 0..blocks {
                eng.render(&shared, &mut buf, 0, 0);
                out.extend_from_slice(&buf);
                if b < blocks / 2 {
                    let mid = shared.snapshot();
                    max_stretcher_latency = max_stretcher_latency.max(mid.stretcher_latency_frames);
                }
            }
            let f = zero_cross_freq(&out, 2, 48_000);
            assert!(
                (f - 440.0).abs() < 15.0,
                "speed {speed}: expected ~440 Hz, got {f} Hz"
            );
            let snap = shared.snapshot();
            assert!(max_stretcher_latency > 0);
            assert_eq!(snap.stretcher_latency_frames, 0);
            assert!((snap.speed - speed).abs() < f64::EPSILON);
        }
    }

    #[test]
    fn eq_bypass_and_click_free_toggle() {
        let src = tone_cache(48_000, 2, 48_000, 1_000.0);
        let shared = Shared::new();
        let mut eng = Engine::new(src.clone(), 48_000, 2).unwrap();
        shared.play(0, 48_000);

        // EQ off: bit-identical bypass.
        let mut buf = vec![0.0f32; 480 * 2];
        eng.render(&shared, &mut buf, 0, 0);
        let mut expect = vec![0.0f32; 480 * 2];
        src.read_frames(0, &mut expect).unwrap();
        assert_eq!(buf, expect);

        // Enable EQ with +6 dB at 1 kHz: must ramp smoothly without step clicks.
        let mut bands = [0.0f32; BAND_COUNT];
        bands[5] = 6.0;
        shared.set_eq(true, bands);
        let mut prev = buf[buf.len() - 2];
        for _ in 0..10 {
            eng.render(&shared, &mut buf, 0, 0);
            for frame in buf.chunks_exact(2) {
                let delta = (frame[0] - prev).abs();
                assert!(delta < 0.25, "click detected on EQ enable: delta={delta}");
                prev = frame[0];
            }
        }

        // Disable EQ: ramps smoothly back to flat, then enters bit-identical bypass.
        shared.set_eq(false, bands);
        for _ in 0..10 {
            eng.render(&shared, &mut buf, 0, 0);
            for frame in buf.chunks_exact(2) {
                let delta = (frame[0] - prev).abs();
                assert!(delta < 0.25, "click detected on EQ disable: delta={delta}");
                prev = frame[0];
            }
        }
        assert!(eng.eq.is_bit_identical_bypass());
    }

    #[test]
    fn eq_disabled_while_stopped_then_play_is_bit_identical() {
        let src = tone_cache(48_000, 2, 96_000, 1_000.0);
        let shared = Shared::new();
        let mut eng = Engine::new(src.clone(), 48_000, 2).unwrap();
        let mut buf = vec![0.0f32; 480 * 2];

        let mut bands = [0.0f32; BAND_COUNT];
        bands[5] = 12.0;
        shared.set_eq(true, bands);
        shared.play(0, 96_000);
        for _ in 0..20 {
            eng.render(&shared, &mut buf, 0, 0);
        }

        shared.stop();
        eng.render(&shared, &mut buf, 0, 0);

        // Disable EQ while stopped, then immediately Play before any stopped callback runs.
        shared.set_eq(false, bands);
        shared.play(0, 96_000);

        let mut rendered = Vec::new();
        for _ in 0..10 {
            eng.render(&shared, &mut buf, 0, 0);
            rendered.extend_from_slice(&buf);
        }
        let mut dry = vec![0.0f32; rendered.len()];
        src.read_frames(0, &mut dry).unwrap();
        assert_eq!(rendered, dry);
        assert!(eng.eq.is_bit_identical_bypass());
    }

    #[test]
    fn play_start_is_bit_exact_deterministic_across_runs() {
        // Same-rate stereo, resampled 44.1->48 kHz, and 5.1(side)->stereo downmix must all render
        // bit-identical samples from the very first callback across repeated Play Selection runs,
        // even when callback buffer sizes differ or volume was changed while stopped.
        for (rate, ch, src_layout) in [
            (48_000u32, 2u16, ChannelLayout::Stereo),
            (44_100u32, 2u16, ChannelLayout::Stereo),
            (48_000u32, 6u16, ChannelLayout::Layout5Point1Side),
        ] {
            let src = tone_cache(rate, ch, u64::from(rate) * 2, 440.0);
            let shared = Shared::new();
            let mut eng =
                Engine::new_with_layouts(src, 48_000, 2, src_layout, ChannelLayout::Stereo)
                    .unwrap();

            shared.set_volume(0.75);
            shared.play(1_234, 1_234 + 9_600);
            let mut run1 = Vec::new();
            let mut b1 = vec![0.0f32; 480 * 2];
            for _ in 0..10 {
                eng.render(&shared, &mut b1, 0, 0);
                run1.extend_from_slice(&b1);
            }

            shared.stop();
            eng.render(&shared, &mut b1, 0, 0);

            // Second run with different callback chunk size (320 frames) must produce identical
            // sample stream from frame 0.
            shared.play(1_234, 1_234 + 9_600);
            let mut run2 = Vec::new();
            let mut b2 = vec![0.0f32; 320 * 2];
            for _ in 0..15 {
                eng.render(&shared, &mut b2, 0, 0);
                run2.extend_from_slice(&b2);
            }

            assert_eq!(run1.len(), run2.len());
            assert_eq!(
                run1, run2,
                "play-start determinism failed for rate={rate}, layout={src_layout:?}"
            );
        }
    }

    #[test]
    fn live_speed_change_returns_to_zero_latency_bypass() {
        let src = tone_cache(48_000, 2, 96_000, 440.0);
        let shared = Shared::new();
        let mut eng = Engine::new(src, 48_000, 2).unwrap();
        let mut buf = vec![0.0f32; 480 * 2];

        shared.play(0, 96_000);
        eng.render(&shared, &mut buf, 0, 0);
        assert_eq!(shared.snapshot().stretcher_latency_frames, 0);

        // 1.0x -> 1.5x
        shared.set_playback_speed(1.5);
        eng.render(&shared, &mut buf, 10_000_000, 0);
        assert!(shared.snapshot().stretcher_latency_frames > 0);
        let pos_mid = shared.snapshot().src_pos_at_cb;

        // 1.5x -> 1.0x: must restore zero-latency bypass without clock jump.
        shared.set_playback_speed(1.0);
        eng.render(&shared, &mut buf, 20_000_000, 0);
        let snap = shared.snapshot();
        assert_eq!(snap.stretcher_latency_frames, 0);
        assert!(snap.src_pos_at_cb >= pos_mid);
    }
    #[test]
    fn play_after_natural_completion_snaps_eq_and_gain_deterministically() {
        let src = tone_cache(48_000, 2, 48_000, 440.0);
        let shared = Shared::new();
        let mut eng = Engine::new(src, 48_000, 2).unwrap();
        let mut buf = vec![0.0f32; 480 * 2];

        // First run with EQ off: let it finish naturally without calling stop().
        shared.play(1_200, 3_600);
        let mut run1 = Vec::new();
        for _ in 0..8 {
            eng.render(&shared, &mut buf, 0, 0);
            run1.extend_from_slice(&buf);
        }

        // Enable EQ, play, let finish, then disable EQ while idle (not stopped explicitly).
        shared.set_eq(true, [6.0; BAND_COUNT]);
        shared.play(1_200, 3_600);
        for _ in 0..8 {
            eng.render(&shared, &mut buf, 0, 0);
        }
        shared.set_eq(false, [0.0; BAND_COUNT]);
        eng.render(&shared, &mut buf, 0, 0);

        // Second run must be bit-identical to run1 from sample 0.
        shared.play(1_200, 3_600);
        let mut run2 = Vec::new();
        for _ in 0..8 {
            eng.render(&shared, &mut buf, 0, 0);
            run2.extend_from_slice(&buf);
        }
        assert_eq!(run1, run2);
    }

    #[test]
    fn live_end_fade_tapers_to_zero_deterministically_across_buffer_sizes() {
        let src = tone_cache(48_000, 2, 48_000, 440.0);
        let shared = Shared::new();
        let mut eng = Engine::new(src, 48_000, 2).unwrap();
        eng.set_end_fade_enabled(true);

        // Render 4_800 frames (100 ms) using 480-frame callbacks, then 320-frame callbacks.
        shared.play(500, 5_300);
        let mut run480 = Vec::new();
        let mut b480 = vec![0.0f32; 480 * 2];
        for _ in 0..10 {
            eng.render(&shared, &mut b480, 0, 0);
            run480.extend_from_slice(&b480);
        }

        shared.stop();
        eng.render(&shared, &mut b480, 0, 0);

        shared.play(500, 5_300);
        let mut run320 = Vec::new();
        let mut b320 = vec![0.0f32; 320 * 2];
        for _ in 0..15 {
            eng.render(&shared, &mut b320, 0, 0);
            run320.extend_from_slice(&b320);
        }

        assert_eq!(run480, run320, "end fade must be buffer-size deterministic");
        // Final sample tapers cleanly to zero without abrupt step discontinuity.
        assert!(run480[run480.len() - 2].abs() < 1e-5);
        assert!(run480[run480.len() - 1].abs() < 1e-5);
    }

    #[test]
    fn engine_renders_all_sample_rates_and_multichannel_configs() {
        // Owner requirement #78: support 22.05k..192k sample rates + multichannel up to 7.1.4
        // without silence, NaN, clipping, or resampling instability.
        for &src_rate in &[22_050u32, 44_100, 48_000, 88_200, 96_000, 192_000] {
            for &src_layout in &[
                ChannelLayout::Mono,
                ChannelLayout::Stereo,
                ChannelLayout::Layout5Point1Side,
                ChannelLayout::Layout6Point1Back,
                ChannelLayout::Layout7Point1,
                ChannelLayout::from_ffmpeg_mask(crate::layout::MASK_7POINT1POINT4, 12),
            ] {
                let src_ch = src_layout.channels();
                let frames = u64::from(src_rate);
                let src = tone_cache(src_rate, src_ch, frames, 440.0);
                let shared = Shared::new();
                let mut eng =
                    Engine::new_with_layouts(src, 48_000, src_ch, src_layout, src_layout).unwrap();
                shared.play(0, frames / 2);
                let mut buf = vec![0.0f32; 480 * usize::from(src_ch)];
                let mut peak = 0.0f32;
                for _ in 0..12 {
                    eng.render(&shared, &mut buf, 0, 0);
                    for &s in &buf {
                        assert!(
                            s.is_finite(),
                            "non-finite sample for {src_rate} {src_layout:?}"
                        );
                        peak = peak.max(s.abs());
                    }
                }
                assert!(
                    peak > 0.05 && peak <= 1.05,
                    "unexpected peak {peak} for {src_rate} {src_layout:?}"
                );
            }
        }

        // Verify 44.1 kHz -> 48 kHz set_eq(false) determinism matches baseline dry bypass.
        let src = tone_cache(44_100, 6, 44_100 * 2, 440.0);
        let shared = Shared::new();
        let mut eng = Engine::new_with_layouts(
            src,
            48_000,
            2,
            ChannelLayout::Layout5Point1Side,
            ChannelLayout::Stereo,
        )
        .unwrap();
        let mut buf = vec![0.0f32; 480 * 2];

        shared.play(0, 44_100);
        let mut dry = Vec::new();
        for _ in 0..10 {
            eng.render(&shared, &mut buf, 0, 0);
            dry.extend_from_slice(&buf);
        }

        shared.set_eq(true, [4.0; BAND_COUNT]);
        shared.play(0, 44_100);
        for _ in 0..5 {
            eng.render(&shared, &mut buf, 0, 0);
        }
        shared.set_eq(false, [0.0; BAND_COUNT]);
        shared.stop();
        eng.render(&shared, &mut buf, 0, 0);

        shared.play(0, 44_100);
        let mut after_disable = Vec::new();
        for _ in 0..10 {
            eng.render(&shared, &mut buf, 0, 0);
            after_disable.extend_from_slice(&buf);
        }
        assert_eq!(dry, after_disable);
    }

    #[test]
    fn engine_is_actively_playing_transitions_cleanly_on_play_and_stop() {
        let src = tone_cache(48_000, 2, 48_000 * 2, 440.0);
        let shared = Shared::new();
        let mut eng =
            Engine::new_with_layouts(src, 48_000, 2, ChannelLayout::Stereo, ChannelLayout::Stereo)
                .unwrap();
        let mut buf = vec![0.0f32; 480 * 2];

        assert!(!eng.is_actively_playing());
        shared.play(0, 2_400);
        eng.render(&shared, &mut buf, 0, 0);
        assert!(eng.is_actively_playing());

        for _ in 0..8 {
            eng.render(&shared, &mut buf, 0, 0);
        }
        assert!(!eng.is_actively_playing());

        shared.play(0, 48_000);
        eng.render(&shared, &mut buf, 0, 0);
        assert!(eng.is_actively_playing());
        shared.stop();
        for _ in 0..6 {
            eng.render(&shared, &mut buf, 0, 0);
        }
        assert!(!eng.is_actively_playing());
    }

    #[test]
    fn offline_renderer_live_set_end_extends_without_silence_gap() {
        let src = tone_cache(48_000, 2, 16_000, 440.0);
        // Enable slight EQ gain so `is_bit_identical_bypass()` is false and `render_buffered`
        // (1024-frame FIFO lookahead) runs at 1.0x.
        let mut r = crate::OfflineRenderer::new(src, 48_000, 2).unwrap();
        r.set_eq(true, [0.5; BAND_COUNT]);
        // Pick an initial end not aligned to RESAMPLER_CHUNK (1024): previously `produce()`
        // zero-padded [1500..2048) and jumped `cursor` to 2048, creating a ~548-frame gap on extend!
        r.play(0, 1_500);
        let mut rendered = Vec::new();
        let mut buf = vec![0.0f32; 480 * 2];
        for _ in 0..3 {
            r.render(&mut buf);
            rendered.extend_from_slice(&buf);
        }
        assert_eq!(rendered.len(), 1_440 * 2);

        // Extend live mid-playback to 4_800 frames; audio must stay continuous through 1_500..4_800.
        r.set_end(4_800);
        for _ in 0..7 {
            r.render(&mut buf);
            rendered.extend_from_slice(&buf);
        }
        assert_eq!(rendered.len(), 4_800 * 2);

        // Verify zero silence dropouts anywhere around old end [1_500..2_048) and continuous tone.
        let near_zero_frames = rendered[1_440 * 2..4_800 * 2]
            .chunks_exact(2)
            .filter(|f| f[0].abs() < 1e-4 && f[1].abs() < 1e-4)
            .count();
        assert!(
            near_zero_frames < 120,
            "extending live end must not insert a zero-padded dropout around old end (near-zero frames={near_zero_frames})"
        );
        // After 4_800 frames, output must fall silent.
        r.render(&mut buf);
        assert!(
            buf.iter().all(|&s| s == 0.0),
            "must silence at extended end"
        );

        // Same live extend under sample-rate conversion (44.1 kHz -> 48 kHz) where flushed zeros
        // can hit the resampler window right before extend.
        let src_441 = tone_cache(44_100, 2, 16_000, 440.0);
        let mut r_rs = crate::OfflineRenderer::new(src_441, 48_000, 2).unwrap();
        r_rs.play(0, 1_500);
        let mut out_rs = Vec::new();
        for _ in 0..2 {
            r_rs.render(&mut buf);
            out_rs.extend_from_slice(&buf);
        }
        r_rs.set_end(4_410);
        for _ in 0..8 {
            r_rs.render(&mut buf);
            out_rs.extend_from_slice(&buf);
        }
        // Check region around transition (~1_400..4_000 device frames) stays energetic.
        let mid_slice = &out_rs[1_400 * 2..4_000 * 2];
        let max_abs = mid_slice
            .iter()
            .copied()
            .fold(0.0f32, |a, b| a.max(b.abs()));
        assert!(
            max_abs > 0.2,
            "resampled live extend dropped out (max_abs={max_abs})"
        );

        // Same live extend under WSOLA time-stretching (1.25x).
        let src_stretch = tone_cache(48_000, 2, 24_000, 440.0);
        let mut r_st = crate::OfflineRenderer::new(src_stretch, 48_000, 2).unwrap();
        r_st.set_playback_speed(1.25);
        r_st.play(0, 2_000);
        let mut out_st = Vec::new();
        for _ in 0..3 {
            r_st.render(&mut buf);
            out_st.extend_from_slice(&buf);
        }
        r_st.set_end(8_000);
        for _ in 0..10 {
            r_st.render(&mut buf);
            out_st.extend_from_slice(&buf);
        }
        let st_mid = &out_st[1_400 * 2..5_600 * 2];
        let st_max = st_mid.iter().copied().fold(0.0f32, |a, b| a.max(b.abs()));
        assert!(
            st_max > 0.2,
            "stretched live extend dropped out (st_max={st_max})"
        );
    }

    #[test]
    fn offline_renderer_live_set_end_shortens_ahead_and_behind_playhead() {
        let src = tone_cache(48_000, 2, 24_000, 440.0);
        // 1) Shorten ahead of current playhead: stops cleanly at new end without overshoot.
        let mut r = crate::OfflineRenderer::new(src.clone(), 48_000, 2).unwrap();
        r.play(0, 12_000);
        let mut buf = vec![0.0f32; 480 * 2];
        for _ in 0..2 {
            r.render(&mut buf);
            assert!(buf.iter().any(|&v| v != 0.0));
        }
        // Currently emitted = 960. Shorten end to 1_920 (ahead of 960).
        r.set_end(1_920);
        for _ in 0..2 {
            r.render(&mut buf);
            assert!(
                buf.iter().any(|&v| v != 0.0),
                "must play up to shortened end"
            );
        }
        r.render(&mut buf);
        assert!(
            buf.iter().all(|&v| v == 0.0),
            "must silence immediately after shortened end 1_920"
        );

        // 2) Shorten behind playhead with buffered FIFO (EQ enabled so FIFO already buffered 2_048):
        // must drop stale buffered FIFO frames immediately and output zero silence.
        let mut r_eq = crate::OfflineRenderer::new(src, 48_000, 2).unwrap();
        r_eq.set_eq(true, [2.0; BAND_COUNT]);
        r_eq.play(0, 12_000);
        for _ in 0..3 {
            r_eq.render(&mut buf);
        }
        // Emitted = 1_440, FIFO already holds frames past 1_440; shorten end behind playhead to 1_200.
        r_eq.set_end(1_200);
        r_eq.render(&mut buf);
        assert!(
            buf.iter().all(|&v| v == 0.0),
            "shortening behind playhead must not drain stale FIFO frames past target"
        );
    }

    #[test]
    fn engine_36ch_custom_layout_plays_at_1x_and_2x() {
        let ch = 36u16;
        let frames = 48_000u64;
        let src = tone_cache(48_000, ch, frames, 440.0);
        let custom = ChannelLayout::Custom(ch);

        // Passthrough 36 -> 36 at 1.0x and 2.0x.
        let shared = Shared::new();
        let mut eng = Engine::new_with_layouts(src.clone(), 48_000, ch, custom, custom).unwrap();
        shared.play(0, frames);
        let mut buf = vec![0.0f32; 480 * usize::from(ch)];
        eng.render(&shared, &mut buf, 0, 0);
        assert!(buf.iter().any(|&v| v.abs() > 0.05));

        shared.set_playback_speed(2.0);
        let mut stretched_peak = 0.0f32;
        for _ in 0..10 {
            eng.render(&shared, &mut buf, 0, 0);
            for &s in &buf {
                assert!(s.is_finite());
                stretched_peak = stretched_peak.max(s.abs());
            }
        }
        assert!(stretched_peak > 0.05);

        // Downmix 36 -> Stereo at 2.0x.
        let mut eng_dm =
            Engine::new_with_layouts(src, 48_000, 2, custom, ChannelLayout::Stereo).unwrap();
        let shared_dm = Shared::new();
        shared_dm.set_playback_speed(2.0);
        shared_dm.play(0, frames);
        let mut out_dm = vec![0.0f32; 480 * 2];
        let mut dm_peak = 0.0f32;
        for _ in 0..10 {
            eng_dm.render(&shared_dm, &mut out_dm, 0, 0);
            for &s in &out_dm {
                assert!(s.is_finite());
                dm_peak = dm_peak.max(s.abs());
            }
        }
        assert!(dm_peak > 0.01);
    }

    #[test]
    fn engine_rejects_zero_or_mismatched_channel_layouts() {
        let src = tone_cache(48_000, 2, 4_096, 440.0);
        assert!(
            Engine::new_with_layouts(
                src.clone(),
                48_000,
                0,
                ChannelLayout::Stereo,
                ChannelLayout::Stereo
            )
            .is_err()
        );
        assert!(
            Engine::new_with_layouts(
                src.clone(),
                48_000,
                2,
                ChannelLayout::Mono,
                ChannelLayout::Stereo
            )
            .is_err()
        );
        assert!(
            Engine::new_with_layouts(src, 48_000, 2, ChannelLayout::Stereo, ChannelLayout::Mono)
                .is_err()
        );
    }

    #[test]
    fn high_sample_rate_4x_stretch_does_not_drop_out_after_first_hop() {
        for (src_rate, dev_rate) in [(192_000u32, 192_000u32), (384_000u32, 192_000u32)] {
            let frames = u64::from(src_rate) * 5;
            let src = tone_cache(src_rate, 2, frames, 440.0);
            let mut r = crate::OfflineRenderer::new(src, dev_rate, 2).unwrap();
            r.set_playback_speed(4.0);
            r.play(0, frames);
            let total_chunks =
                usize::try_from(frames * u64::from(dev_rate) / u64::from(src_rate) / 4 / 480)
                    .unwrap();
            let mut buf = vec![0.0f32; 480 * 2];
            let mut silent_chunks = 0usize;
            let mid = total_chunks / 2;
            for c in 0..total_chunks {
                if c == mid {
                    // Transition 4.0x -> 1.0x mid-stream must capture full crossfade tail cleanly.
                    r.set_playback_speed(1.0);
                }
                r.render(&mut buf);
                let peak = buf.iter().fold(0.0f32, |m, &x| m.max(x.abs()));
                if c == mid {
                    assert!(
                        peak > 0.05,
                        "4.0x->1.0x transition at ({src_rate}->{dev_rate}) dropped out (peak={peak})"
                    );
                }
                if peak < 1e-4 && c > 2 && c + 8 < total_chunks {
                    silent_chunks += 1;
                }
            }
            assert_eq!(
                silent_chunks, 0,
                "4.0x stretch at ({src_rate} -> {dev_rate}) dropped out mid-stream"
            );
        }
    }

    #[test]
    fn eq_and_resampled_paths_advance_past_uncached_cache_hole() {
        let mut cfg = AudioCacheConfig::new(48_000, 2, 16_384, 64 << 20);
        cfg.block_frames = 2_048;
        let cache = Arc::new(AudioCache::<f32>::new(cfg).unwrap());
        for b in 1..8usize {
            let mut data = vec![0.0f32; 2_048 * 2];
            for i in 0..2_048 {
                let t = (b * 2_048 + i) as f64 / 48_000.0;
                #[allow(clippy::cast_possible_truncation)]
                let v = (0.5 * (2.0 * std::f64::consts::PI * 440.0 * t).sin()) as f32;
                data[i * 2] = v;
                data[i * 2 + 1] = v;
            }
            cache.put_block(b, data.into_boxed_slice()).unwrap();
        }

        // Same-rate with EQ active: block 0 is uncached -> silence, then blocks 1.. must play.
        let mut r_eq = crate::OfflineRenderer::new(cache.clone(), 48_000, 2).unwrap();
        r_eq.set_eq(true, [0.0; BAND_COUNT]);
        r_eq.play(0, 16_384);
        let mut buf = vec![0.0f32; 512 * 2];
        for _ in 0..4 {
            r_eq.render(&mut buf);
        }
        let mut peak_after_hole = 0.0f32;
        for _ in 0..8 {
            r_eq.render(&mut buf);
            peak_after_hole = buf.iter().fold(peak_after_hole, |m, &x| m.max(x.abs()));
        }
        assert!(
            peak_after_hole > 0.1,
            "EQ path stalled on initial uncached block (peak={peak_after_hole})"
        );

        // Resampled path (48k -> 44.1k): block 0 uncached, blocks 1.. must play cleanly.
        let mut r_rs = crate::OfflineRenderer::new(cache, 44_100, 2).unwrap();
        r_rs.play(0, 16_384);
        for _ in 0..4 {
            r_rs.render(&mut buf);
        }
        let mut rs_peak_after = 0.0f32;
        for _ in 0..8 {
            r_rs.render(&mut buf);
            rs_peak_after = buf.iter().fold(rs_peak_after, |m, &x| m.max(x.abs()));
        }
        assert!(
            rs_peak_after > 0.1,
            "resampled path stalled on initial uncached block (peak={rs_peak_after})"
        );
    }

    #[test]
    fn shared_command_state_seqlock_never_observes_torn_play_range() {
        let shared = Arc::new(Shared::new());
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let writer_shared = Arc::clone(&shared);
        let writer_done = Arc::clone(&done);
        let writer = std::thread::spawn(move || {
            for i in 1u64..10_000 {
                let start = i * 100;
                writer_shared.play(start, start + 1_000);
                if i % 7 == 0 {
                    writer_shared.set_end(start + 2_000);
                }
            }
            writer_done.store(true, std::sync::atomic::Ordering::Release);
        });

        let mut prev_seq = 0u64;
        while !done.load(std::sync::atomic::Ordering::Acquire) {
            let (seq, start, end, play) = shared.command_state();
            assert!(seq >= prev_seq);
            prev_seq = seq;
            if play && start > 0 {
                let span = end.saturating_sub(start);
                assert!(
                    span == 1_000 || span == 2_000,
                    "torn command range observed: seq={seq} start={start} end={end}"
                );
            }
        }
        writer.join().unwrap();
    }

    #[test]
    fn engine_picks_up_dynamic_cache_growth_during_active_playback() {
        use audio_cache::{AudioCache, AudioCacheConfig};

        let mut cfg = AudioCacheConfig::new(48_000, 2, 0, 1 << 20);
        cfg.block_frames = 256;
        let cache = Arc::new(AudioCache::<i16>::new(cfg).expect("cache"));
        let source: Arc<dyn PcmSource> = Arc::new(crate::LayoutPcmSource::new(
            Arc::clone(&cache),
            ChannelLayout::Stereo,
        ));

        let mut engine = Engine::new(Arc::clone(&source), 48_000, 2).expect("engine");
        let shared = Arc::new(Shared::new());
        // Play requested up to frame 512 before block 0 is even cached.
        shared.play(0, 512);

        let mut buf = vec![0.0f32; 128 * 2];
        engine.render(&shared, &mut buf, 1_000_000, 0);
        assert!(buf.iter().all(|&s| s == 0.0));

        // Block 0 arrives after playback started.
        cache
            .put_block(0, vec![8_192i16; 256 * 2].into_boxed_slice())
            .expect("put b0");
        engine.render(&shared, &mut buf, 4_000_000, 0);
        let b0_peak = buf.iter().fold(0.0f32, |m, &s| m.max(s.abs()));
        assert!(
            b0_peak > 0.2,
            "expected engine to play dynamically decoded block 0 (peak={b0_peak})"
        );

        // Block 1 arrives mid-play; engine extends `end` to 512 without calling `set_end`.
        cache
            .put_block(1, vec![16_384i16; 256 * 2].into_boxed_slice())
            .expect("put b1");
        let mut b1_peak = 0.0f32;
        for cb in 0..4u64 {
            engine.render(&shared, &mut buf, 8_000_000 + cb * 3_000_000, 0);
            b1_peak = buf.iter().fold(b1_peak, |m, &s| m.max(s.abs()));
        }
        assert!(
            b1_peak > 0.4,
            "expected engine to continue into newly decoded block 1 (peak={b1_peak})"
        );
    }

    #[test]
    fn w14_p1_end_fade_runs_after_active_eq_so_iir_tail_fades_to_zero() {
        use audio_cache::{AudioCache, AudioCacheConfig};

        let sr = 48_000u32;
        let ch = 2u16;
        let frames = 4_800u64;
        let frame_count = usize::try_from(frames).unwrap();
        let mut cfg = AudioCacheConfig::new(sr, ch, frames, 1 << 20);
        cfg.block_frames = 4_800;
        let cache = Arc::new(AudioCache::<i16>::new(cfg).expect("cache"));
        let mut pcm = Vec::with_capacity(frame_count * 2);
        #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
        for f in 0..frame_count {
            let v = ((2.0 * std::f32::consts::PI * 100.0 * (f as f32) / (sr as f32)).sin()
                * 16_384.0) as i16;
            pcm.push(v);
            pcm.push(v);
        }
        cache.put_block(0, pcm.into_boxed_slice()).expect("put");
        let src: Arc<dyn PcmSource> =
            Arc::new(crate::LayoutPcmSource::new(cache, ChannelLayout::Stereo));

        let mut engine = Engine::new(src, sr, ch).expect("engine");
        engine.set_end_fade_enabled(true);
        let shared = Arc::new(Shared::new());
        // Strong +12 dB sub/low boost creates heavy IIR ring-out if faded before EQ.
        let mut bands = [0.0f32; crate::EQ_BAND_COUNT];
        bands[0] = 12.0;
        bands[1] = 12.0;
        bands[2] = 12.0;
        shared.set_eq(true, bands);
        shared.set_eq_auto_headroom(false);
        shared.play(0, 480);

        let mut out = vec![0.0f32; 480 * 2];
        engine.render(&shared, &mut out, 0, 0);

        // Last sample MUST be 0.0 (post-EQ end fade ends on 0.0, not non-zero biquad ring-out).
        let last_l = out[out.len() - 2];
        let last_r = out[out.len() - 1];
        assert_eq!(
            last_l, 0.0,
            "post-EQ last left sample must fade cleanly to 0.0"
        );
        assert_eq!(
            last_r, 0.0,
            "post-EQ last right sample must fade cleanly to 0.0"
        );
    }

    #[test]
    fn engine_natural_eof_clears_playing_stops_idle_drift_and_guards_speed_change() {
        let sr = 48_000u32;
        let src = tone_cache(sr, 2, 48_000, 440.0);
        let shared = Shared::new();
        let mut eng = Engine::new(src, sr, 2).unwrap();
        let mut buf = vec![0.0f32; 480 * 2];

        shared.set_playback_speed(1.5);
        shared.play(0, 4_800);
        // 4800 / 1.5 = 3200 dev frames (~7 callbacks of 480); run with 10 ms WASAPI latency.
        let latency_ns = 10_000_000u64;
        for cb in 0..8u64 {
            eng.render(&shared, &mut buf, cb * 10_000_000, latency_ns);
        }
        // Still draining 10 ms latency immediately after last active audio callback.
        let draining_snap = shared.snapshot();
        assert!(draining_snap.playing);

        // Drain well past EOF + latency: playing becomes false and idle callbacks freeze clocks.
        for cb in 8..16u64 {
            eng.render(&shared, &mut buf, cb * 10_000_000, latency_ns);
        }
        let eof_snap = shared.snapshot();
        assert!(!eof_snap.playing);
        assert_eq!(eof_snap.stretcher_latency_frames, 0);

        let emitted_after_eof = eof_snap.emitted;
        eng.render(&shared, &mut buf, 200_000_000, latency_ns);
        let idle_snap = shared.snapshot();
        assert_eq!(idle_snap.emitted, emitted_after_eof);
        assert_eq!(idle_snap.buffer, 0);

        // Speed change after natural EOF must not create a spurious live transition or advance src_pos.
        shared.set_playback_speed(0.5);
        eng.render(&shared, &mut buf, 210_000_000, latency_ns);
        let after_speed = shared.snapshot();
        assert!(!after_speed.playing);
        assert_eq!(after_speed.speed_change_audible_ns, 0);
        assert_eq!(after_speed.stretcher_latency_frames, 0);
        assert_eq!(after_speed.emitted, emitted_after_eof);
    }

    struct ChirpSource {
        rate: u32,
        frames: u64,
        f0: f64,
        slope: f64,
    }

    impl PcmSource for ChirpSource {
        fn sample_rate(&self) -> u32 {
            self.rate
        }
        fn channels(&self) -> u16 {
            2
        }
        fn total_frames(&self) -> u64 {
            self.frames
        }
        fn read_f32(&self, start_frame: u64, out: &mut [f32]) -> usize {
            let n = (out.len() / 2)
                .min(usize::try_from(self.frames.saturating_sub(start_frame)).unwrap_or(0));
            let tau = 2.0 * std::f64::consts::PI;
            for i in 0..n {
                let t = (start_frame + i as u64) as f64 / f64::from(self.rate);
                let phase = tau * (self.f0 * t + 0.5 * self.slope * t * t);
                #[allow(clippy::cast_possible_truncation)]
                let s = (0.5 * phase.sin()) as f32;
                out[i * 2] = s;
                out[i * 2 + 1] = s;
            }
            n
        }
    }

    #[test]
    fn mid_stream_speed_transitions_stay_within_2ms_av_clock_error() {
        let measure_chirp_ms = |buf: &[f32], sr: u32, f0: f64, slope: f64| -> f64 {
            // Measure frequency on tail half of buffer (past any 128-frame switch crossfade).
            let mut crossings = Vec::new();
            let start_f = 160usize;
            let end_f = buf.len() / 2;
            for f in start_f..(end_f - 1) {
                let a = buf[f * 2];
                let b = buf[(f + 1) * 2];
                if a <= 0.0 && b > 0.0 {
                    let frac = f64::from(-a) / f64::from(b - a);
                    crossings.push(f as f64 + frac);
                }
            }
            let first = *crossings.first().expect("first rising crossing");
            let last = *crossings.last().expect("last rising crossing");
            let cycles = (crossings.len() - 1) as f64;
            let freq = cycles * f64::from(sr) / (last - first);
            // Midpoint of measured window in source time.
            let t_sec = (freq - f0) / slope;
            t_sec * 1_000.0
        };

        let sr = 48_000u32;
        let f0 = 400.0_f64;
        let slope = 1_000.0_f64;
        let src: Arc<dyn PcmSource> = Arc::new(ChirpSource {
            rate: sr,
            frames: u64::from(sr) * 10,
            f0,
            slope,
        });
        let shared = Shared::new();
        let mut eng = Engine::new(src, sr, 2).unwrap();
        let mut buf = vec![0.0f32; 480 * 2];

        shared.set_playback_speed(4.0);
        shared.play(0, 480_000);
        let mut t_ns = 0u64;

        // First callback (hop 0 = 1.0x) + several 4.0x callbacks.
        eng.render(&shared, &mut buf, t_ns, 0);
        let hop0 = shared.snapshot();
        assert!(
            (hop0.buffer_src_frames - 480.0).abs() <= 2.0,
            "hop 0 must advance 1.0x source frames (~480), got {}",
            hop0.buffer_src_frames
        );
        for _ in 0..8 {
            t_ns += 10_000_000;
            eng.render(&shared, &mut buf, t_ns, 0);
        }

        // Transition 4.0x -> 0.25x mid-stream, verifying zero clock jump & matching audio phase.
        let before_switch = shared.snapshot();
        let pos_before_ms = (before_switch.src_pos_at_cb + before_switch.buffer_src_frames)
            * 1_000.0
            / f64::from(sr);
        shared.set_playback_speed(0.25);
        t_ns += 10_000_000;
        eng.render(&shared, &mut buf, t_ns, 0);
        let at_switch = shared.snapshot();
        let start_after_ms = at_switch.src_pos_at_cb * 1_000.0 / f64::from(sr);
        let jump_ms = (start_after_ms - pos_before_ms).abs();
        assert!(
            jump_ms < 2.0,
            "A/V clock jump across 4.0x -> 0.25x = {jump_ms:.3} ms (must be < 2 ms)"
        );
        // Compare actual synthesized audio time (center of tail [160..480) = frame 320) vs clock!
        let audio_t_ms = measure_chirp_ms(&buf, sr, f0, slope);
        let expected_mid_ms = start_after_ms
            + (320.0 / 480.0) * (at_switch.buffer_src_frames * 1_000.0 / f64::from(sr));
        let av_err_ms = (audio_t_ms - expected_mid_ms).abs();
        assert!(
            av_err_ms < 2.0,
            "A/V drift right after 4.0x -> 0.25x: audio={audio_t_ms:.2} ms, clock={expected_mid_ms:.2} ms (err={av_err_ms:.2} ms)"
        );

        // Continue 0.25x callbacks, then switch 0.25x -> 1.5x and re-verify A/V sync < 2 ms!
        for _ in 0..5 {
            t_ns += 10_000_000;
            eng.render(&shared, &mut buf, t_ns, 0);
        }
        let before_15 = shared.snapshot();
        let end_025_ms =
            (before_15.src_pos_at_cb + before_15.buffer_src_frames) * 1_000.0 / f64::from(sr);
        shared.set_playback_speed(1.5);
        t_ns += 10_000_000;
        eng.render(&shared, &mut buf, t_ns, 0);
        let at_15 = shared.snapshot();
        let start_15_ms = at_15.src_pos_at_cb * 1_000.0 / f64::from(sr);
        assert!(
            (start_15_ms - end_025_ms).abs() < 2.0,
            "A/V clock jump across 0.25x -> 1.5x = {:.3} ms",
            (start_15_ms - end_025_ms).abs()
        );
        let audio_15_ms = measure_chirp_ms(&buf, sr, f0, slope);
        let expected_15_mid_ms =
            start_15_ms + (320.0 / 480.0) * (at_15.buffer_src_frames * 1_000.0 / f64::from(sr));
        let av_15_err_ms = (audio_15_ms - expected_15_mid_ms).abs();
        assert!(
            av_15_err_ms < 2.0,
            "A/V drift right after 0.25x -> 1.5x: audio={audio_15_ms:.2} ms, clock={expected_15_mid_ms:.2} ms (err={av_15_err_ms:.2} ms)"
        );
    }

    #[test]
    fn engine_swap_on_shared_resumes_mid_play_and_respects_post_eof() {
        let sr = 48_000u32;
        let src = tone_cache(sr, 2, 96_000, 440.0);
        let shared = Shared::new();
        let mut eng1 = Engine::new(src.clone(), sr, 2).unwrap();
        let mut buf = vec![0.0f32; 480 * 2];

        // 1) Engine 1 plays partway into [1_000..50_000), then disconnects and swaps to Engine 2.
        shared.play(1_000, 50_000);
        for cb in 0..10u64 {
            eng1.render(&shared, &mut buf, cb * 10_000_000, 0);
        }
        let mid_snap = shared.snapshot();
        assert!(mid_snap.playing);
        assert!(mid_snap.src_pos_at_cb >= 5_000.0);

        let mut eng2 = Engine::new(src.clone(), sr, 2).unwrap();
        eng2.render(&shared, &mut buf, 110_000_000, 0);
        let resumed_snap = shared.snapshot();
        assert!(resumed_snap.playing);
        assert!(
            (resumed_snap.src_pos_at_cb - mid_snap.src_pos_at_cb).abs() <= 2.0,
            "replacement Engine must resume at snap.src_pos_at_cb ({}), got {}",
            mid_snap.src_pos_at_cb,
            resumed_snap.src_pos_at_cb
        );

        // 2) Engine 2 plays all the way to natural EOF; Engine 3 swapping afterwards must NOT restart.
        for cb in 12..130u64 {
            eng2.render(&shared, &mut buf, cb * 10_000_000, 0);
        }
        assert!(!shared.snapshot().playing);

        let mut eng3 = Engine::new(src, sr, 2).unwrap();
        eng3.render(&shared, &mut buf, 2_000_000_000, 0);
        assert!(buf.iter().all(|&s| s == 0.0));
        assert!(!shared.snapshot().playing);
    }

    #[test]
    fn engine_set_end_after_natural_eof_stays_stopped() {
        let sr = 48_000u32;
        let src = tone_cache(sr, 2, 48_000, 440.0);
        let shared = Shared::new();
        let mut eng = Engine::new(src, sr, 2).unwrap();
        let mut buf = vec![0.0f32; 480 * 2];

        // Play `[0, 960)` cleanly to natural EOF (`self.playing == false` while `applied_seq == cmd_seq`).
        shared.play(0, 960);
        for cb in 0..8u64 {
            eng.render(&shared, &mut buf, cb * 10_000_000, 0);
        }
        assert!(!shared.snapshot().playing);
        assert!(!eng.is_actively_playing());

        // Extending `end` after natural EOF without calling `play()` MUST keep engine stopped.
        shared.set_end(24_000);
        for cb in 8..16u64 {
            eng.render(&shared, &mut buf, cb * 10_000_000, 0);
            assert!(
                buf.iter().all(|&s| s == 0.0),
                "set_end after natural EOF must output silence, not restart"
            );
            assert!(!shared.snapshot().playing);
            assert!(!eng.is_actively_playing());
        }

        // Calling `play()` explicitly resumes cleanly as expected.
        shared.play(0, 2_400);
        eng.render(&shared, &mut buf, 200_000_000, 0);
        assert!(shared.snapshot().playing);
        assert!(buf.iter().any(|&s| s.abs() > 0.01));
    }

    #[test]
    fn h15_02_and_h15_04_bed_gain_limits_before_output_and_rt_spatial_ignores_source_mutex() {
        let sr = 48_000u32;
        // Full-scale square wave stereo source wrapped in HLouisSpatialSource.
        let mut cfg = audio_cache::AudioCacheConfig::new(sr, 2, 4_800, 1 << 20);
        cfg.block_frames = 4_800;
        let cache = Arc::new(audio_cache::AudioCache::<i16>::new(cfg).expect("cache"));
        cache
            .put_block(0, vec![i16::MAX; 4_800 * 2].into_boxed_slice())
            .expect("put full-scale");
        let raw: Arc<dyn PcmSource> =
            Arc::new(crate::LayoutPcmSource::new(cache, ChannelLayout::Stereo));
        let hlouis = crate::hlouis_spatial::HLouisSpatialSource::wrap(raw);

        let shared = Shared::new();
        let mut eng = Engine::new(hlouis, sr, 2).expect("engine");
        eng.set_bed_gain(crate::SURROUND_SPATIAL_BED_GAIN); // 1.245 (> 1.0)

        let mut buf = vec![0.0f32; 480 * 2];
        shared.play(0, 4_800);
        for cb in 0..4u64 {
            eng.render(&shared, &mut buf, cb * 10_000_000, 0);
            assert!(
                buf.iter()
                    .all(|&s| s.is_finite() && (-1.0..=1.0).contains(&s)),
                "spatial bed gain must limit peaks cleanly within [-1.0, 1.0], got out-of-range sample"
            );
        }
        assert!(
            buf.iter().any(|&s| s.abs() > 0.1),
            "Engine single-owner RT spatial path must render non-zero audio"
        );
    }

    #[test]
    fn opus52_rt_spatial_reset_on_eof_and_stop_prevents_reverb_tail_leak() {
        let sr = 48_000u32;
        let total = 48_000usize;
        let mut cfg = audio_cache::AudioCacheConfig::new(sr, 2, total as u64, 1 << 20);
        cfg.block_frames = total;
        let cache = Arc::new(audio_cache::AudioCache::<i16>::new(cfg).expect("cache"));
        let mut samples = vec![0i16; total * 2];
        // Loud stereo burst only on frames [0..480]; everything after frame 480 is exact zero.
        for f in 0..480usize {
            let s = if f % 2 == 0 { 24_000 } else { -24_000 };
            samples[f * 2] = s;
            samples[f * 2 + 1] = -s;
        }
        cache
            .put_block(0, samples.into_boxed_slice())
            .expect("put impulse+silence");
        let raw: Arc<dyn PcmSource> =
            Arc::new(crate::LayoutPcmSource::new(cache, ChannelLayout::Stereo));
        let hlouis = crate::hlouis_spatial::HLouisSpatialSource::wrap(raw);

        let shared = Shared::new();
        let mut eng = Engine::new(hlouis, sr, 2).expect("engine");
        let mut buf = vec![0.0f32; 480 * 2];

        // 1) Play across the burst [0, 960) into natural EOF so RT spatial ER/reverb lines charge up.
        shared.play(0, 960);
        for cb in 0..8u64 {
            eng.render(&shared, &mut buf, cb * 10_000_000, 0);
        }
        assert!(!eng.is_actively_playing());

        // Start playback on CONTIGUOUS pure silence [960, 1_920): previously `start_frame ==
        // expected_next_frame` skipped reset and bled Hadamard FDN reverb tail into line 2!
        shared.play(960, 1_920);
        eng.render(&shared, &mut buf, 100_000_000, 0);
        assert!(
            buf.iter().all(|&s| s == 0.0),
            "reverb tail leaked across natural EOF into contiguous playback start: max={}",
            buf.iter().copied().fold(0.0f32, |m, x| m.max(x.abs()))
        );

        // 2) Play burst and manually stop mid-stream, then play contiguous silence: must also emit exact zeros.
        shared.play(0, 20_000);
        eng.render(&shared, &mut buf, 200_000_000, 0);
        assert!(buf.iter().any(|&s| s.abs() > 0.05));
        shared.stop();
        eng.render(&shared, &mut buf, 210_000_000, 0);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let stopped_at = shared.snapshot().src_pos_at_cb.max(0.0) as u64;
        shared.play(stopped_at, stopped_at + 1_000);
        eng.render(&shared, &mut buf, 220_000_000, 0);
        assert!(
            buf.iter().all(|&s| s == 0.0),
            "reverb tail leaked across manual stop() into next playback start: max={}",
            buf.iter().copied().fold(0.0f32, |m, x| m.max(x.abs()))
        );
    }
}
