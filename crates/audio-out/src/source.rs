//! PCM sources the output engine pulls from.

use crate::layout::{ChannelLayout, DownmixLevels};
use audio_cache::AudioCache;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering, fence};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle, Thread};
use std::time::{Duration, Instant};

/// Interleaved PCM the audio callback pulls from.
///
/// Implementations are called on the real-time audio thread: `read_f32` must not block for long
/// or allocate.
pub trait PcmSource: Send + Sync + 'static {
    /// Source sample rate in Hz.
    fn sample_rate(&self) -> u32;
    /// Number of interleaved channels.
    fn channels(&self) -> u16;
    /// Total length in frames.
    fn total_frames(&self) -> u64;
    /// Reads interleaved frames starting at `start_frame` into `out` as `f32` in `[-1, 1]`.
    ///
    /// `out.len()` is a multiple of [`PcmSource::channels`]. Returns the number of frames
    /// written; frames past the end (or not available) are left to the caller to zero.
    fn read_f32(&self, start_frame: u64, out: &mut [f32]) -> usize;

    /// Source channel layout (defaults to inferring a standard layout from [`Self::channels`]).
    fn channel_layout(&self) -> ChannelLayout {
        ChannelLayout::from_channel_count(self.channels())
    }

    /// Stream downmix levels (`AV_FRAME_DATA_DOWNMIX_INFO` or ITU `-3 dB` defaults).
    fn downmix_levels(&self) -> DownmixLevels {
        DownmixLevels::default()
    }

    /// Optional non-blocking prefetch hint called from control/UI threads before playback jumps
    /// to `start_frame` so lock-free SPSC prefetchers can warm `start_frame` off the RT thread.
    fn prefetch_hint(&self, _start_frame: u64) {}

    /// Optional bounded control-thread prime called right before starting playback at
    /// `start_frame`.
    ///
    /// Lock-free prefetchers (such as [`PrefetchingPcmSource`]) can wait briefly (up to
    /// `max_wait`) when `start_frame` misses the current ring bounds so the very first real-time
    /// callback reads primed audio instead of dropping 10–20 ms of onset silence.
    fn prime_for_play(&self, start_frame: u64, _max_wait: Duration) -> bool {
        self.prefetch_hint(start_frame);
        true
    }

    /// Internal hook letting [`crate::Engine`] own lock-free single-writer spatial DSP state on
    /// real-time audio threads without blocking on the source's mutex.
    #[doc(hidden)]
    fn rt_spatial_source_config(&self) -> Option<RtSpatialSourceConfig> {
        None
    }
}

/// Configuration enabling single-owner lock-free real-time `HLouisSpatialSource` DSP in [`crate::Engine`].
#[doc(hidden)]
pub struct RtSpatialSourceConfig {
    pub(crate) inner: Arc<dyn PcmSource>,
    pub(crate) extra_trim: f32,
    pub(crate) reset_gen: Arc<AtomicU64>,
}

/// Wraps any [`PcmSource`] (or `Arc<S>`) with an explicit [`ChannelLayout`] and optional
/// [`DownmixLevels`] such as those reported by `BestSource` / `StreamingAudio`.
pub struct LayoutPcmSource<S> {
    inner: S,
    layout: ChannelLayout,
    downmix: DownmixLevels,
}

impl<S> LayoutPcmSource<S> {
    /// Attaches `layout` (with default `-3 dB` mix levels) to `inner` without copying PCM data.
    #[must_use]
    pub fn new(inner: S, layout: ChannelLayout) -> Self {
        Self::with_downmix(inner, layout, DownmixLevels::default())
    }

    /// Attaches `layout` and stream-supplied `downmix` coefficients to `inner`.
    #[must_use]
    pub const fn with_downmix(inner: S, layout: ChannelLayout, downmix: DownmixLevels) -> Self {
        Self {
            inner,
            layout,
            downmix,
        }
    }
}

impl<S: PcmSource> PcmSource for LayoutPcmSource<S> {
    fn sample_rate(&self) -> u32 {
        self.inner.sample_rate()
    }

    fn channels(&self) -> u16 {
        self.inner.channels()
    }

    fn total_frames(&self) -> u64 {
        self.inner.total_frames()
    }

    fn read_f32(&self, start_frame: u64, out: &mut [f32]) -> usize {
        self.inner.read_f32(start_frame, out)
    }

    fn channel_layout(&self) -> ChannelLayout {
        self.layout
    }

    fn downmix_levels(&self) -> DownmixLevels {
        self.downmix
    }

    fn prefetch_hint(&self, start_frame: u64) {
        self.inner.prefetch_hint(start_frame);
    }

    fn prime_for_play(&self, start_frame: u64, max_wait: Duration) -> bool {
        self.inner.prime_for_play(start_frame, max_wait)
    }

    fn rt_spatial_source_config(&self) -> Option<RtSpatialSourceConfig> {
        self.inner.rt_spatial_source_config()
    }
}

impl<S: PcmSource> PcmSource for std::sync::Arc<S> {
    fn sample_rate(&self) -> u32 {
        (**self).sample_rate()
    }

    fn channels(&self) -> u16 {
        (**self).channels()
    }

    fn total_frames(&self) -> u64 {
        (**self).total_frames()
    }

    fn read_f32(&self, start_frame: u64, out: &mut [f32]) -> usize {
        (**self).read_f32(start_frame, out)
    }

    fn channel_layout(&self) -> ChannelLayout {
        (**self).channel_layout()
    }

    fn downmix_levels(&self) -> DownmixLevels {
        (**self).downmix_levels()
    }

    fn prefetch_hint(&self, start_frame: u64) {
        (**self).prefetch_hint(start_frame);
    }

    fn prime_for_play(&self, start_frame: u64, max_wait: Duration) -> bool {
        (**self).prime_for_play(start_frame, max_wait)
    }

    fn rt_spatial_source_config(&self) -> Option<RtSpatialSourceConfig> {
        (**self).rt_spatial_source_config()
    }
}

impl PcmSource for AudioCache<f32> {
    fn sample_rate(&self) -> u32 {
        self.config().sample_rate
    }

    fn channels(&self) -> u16 {
        self.config().channels
    }

    fn total_frames(&self) -> u64 {
        self.total_frames()
    }

    fn read_f32(&self, start_frame: u64, out: &mut [f32]) -> usize {
        self.read_cached_frames(start_frame, out).unwrap_or(0)
    }
}

/// Stack scratch size (samples) used to convert `i16` blocks without heap allocation.
/// Sized to `RESAMPLER_CHUNK * 2` (1024 stereo frames = 4 KiB) to stay L1-friendly and halve
/// per-call stack zeroing.
const I16_SCRATCH: usize = 2048;

/// Reciprocal of `32768.0` for `i16 -> f32` conversion.
const INV_I16_SCALE: f32 = 1.0 / 32_768.0;

#[inline]
fn convert_i16_to_f32(src: &[i16], dst: &mut [f32]) {
    let (s_chunks, s_rem) = src.as_chunks::<8>();
    let (d_chunks, d_rem) = dst.as_chunks_mut::<8>();
    for (sc, dc) in s_chunks.iter().zip(d_chunks.iter_mut()) {
        dc[0] = f32::from(sc[0]) * INV_I16_SCALE;
        dc[1] = f32::from(sc[1]) * INV_I16_SCALE;
        dc[2] = f32::from(sc[2]) * INV_I16_SCALE;
        dc[3] = f32::from(sc[3]) * INV_I16_SCALE;
        dc[4] = f32::from(sc[4]) * INV_I16_SCALE;
        dc[5] = f32::from(sc[5]) * INV_I16_SCALE;
        dc[6] = f32::from(sc[6]) * INV_I16_SCALE;
        dc[7] = f32::from(sc[7]) * INV_I16_SCALE;
    }
    for (d, &s) in d_rem.iter_mut().zip(s_rem) {
        *d = f32::from(s) * INV_I16_SCALE;
    }
}

#[cold]
fn read_f32_large_channels(
    cache: &AudioCache<i16>,
    start_frame: u64,
    ch: usize,
    total: usize,
    out: &mut [f32],
) -> usize {
    let step_frames = (16_384 / ch).max(1);
    let mut scratch = vec![0i16; step_frames * ch];
    let mut done = 0usize;
    while done < total {
        let want = step_frames.min(total - done);
        let n = cache
            .read_cached_frames(start_frame + done as u64, &mut scratch[..want * ch])
            .unwrap_or(0);
        if n == 0 {
            break;
        }
        convert_i16_to_f32(&scratch[..n * ch], &mut out[done * ch..(done + n) * ch]);
        done += n;
        if n < want {
            break;
        }
    }
    done
}

impl PcmSource for AudioCache<i16> {
    fn sample_rate(&self) -> u32 {
        self.config().sample_rate
    }

    fn channels(&self) -> u16 {
        self.config().channels
    }

    fn total_frames(&self) -> u64 {
        self.total_frames()
    }

    fn read_f32(&self, start_frame: u64, out: &mut [f32]) -> usize {
        let ch = usize::from(self.config().channels.max(1));
        let total = out.len() / ch;
        if total == 0 {
            return 0;
        }
        let step_frames = I16_SCRATCH / ch;
        if step_frames == 0 {
            return read_f32_large_channels(self, start_frame, ch, total, out);
        }
        let mut scratch = [0i16; I16_SCRATCH];
        let mut done = 0usize;
        while done < total {
            let want = step_frames.min(total - done);
            let n = self
                .read_cached_frames(start_frame + done as u64, &mut scratch[..want * ch])
                .unwrap_or(0);
            if n == 0 {
                break;
            }
            convert_i16_to_f32(&scratch[..n * ch], &mut out[done * ch..(done + n) * ch]);
            done += n;
            if n < want {
                break;
            }
        }
        done
    }
}

#[derive(Default)]
struct HintState {
    frame: Option<u64>,
    seq: u64,
    done_seq: u64,
}

const PREFETCH_CHUNK_FRAMES: usize = 2048;

struct PrimingGuard<'a>(&'a AtomicBool);

impl Drop for PrimingGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

struct PrefetchState {
    inner: Arc<dyn PcmSource>,
    ch: usize,
    cap_frames: usize,
    ring: Box<[AtomicU32]>,
    // Odd while worker is resetting/seeking ring bounds; even when consumer reads are permitted.
    active_gen: AtomicU64,
    in_read: AtomicBool,
    priming: AtomicBool,
    // Oldest still-readable frame, not the last read end. Only this floor releases slots.
    ring_floor: AtomicU64,
    // Hold the new onset through the stop -> prime -> play gap (u64::MAX = unpinned).
    primed_start: AtomicU64,
    stream_write_pos: AtomicU64,
    rt_seek_frame: AtomicU64,
    rt_seek_gen: AtomicU64,
    rt_ack_gen: AtomicU64,
    hint_state: Mutex<HintState>,
    hint_cv: Condvar,
    writer_lock: Mutex<()>,
    stop: AtomicBool,
    worker_thread: Mutex<Option<Thread>>,
    #[cfg(test)]
    unpark_count: std::sync::atomic::AtomicUsize,
}

impl PrefetchState {
    fn unpark_worker(&self) {
        #[cfg(test)]
        self.unpark_count.fetch_add(1, Ordering::Relaxed);
        if let Ok(guard) = self.worker_thread.try_lock()
            && let Some(ref t) = *guard
        {
            t.unpark();
        }
    }

    fn unpark_worker_blocking(&self) {
        if let Ok(guard) = self.worker_thread.lock()
            && let Some(ref t) = *guard
        {
            t.unpark();
        }
    }

    fn min_ready_frames(&self, start_frame: u64, total: u64) -> u64 {
        let rem = total.saturating_sub(start_frame);
        if rem == 0 {
            return 0;
        }
        let target = PREFETCH_CHUNK_FRAMES.saturating_mul(2).min(self.cap_frames);
        rem.min(target as u64).max(1)
    }

    fn advance_floor_to(&self, target_frame: u64) {
        let cur = self.active_gen.load(Ordering::Relaxed);
        let odd = (cur + 1) | 1;
        self.active_gen.store(odd, Ordering::Release);
        fence(Ordering::SeqCst);
        while self.in_read.load(Ordering::Acquire) {
            std::hint::spin_loop();
        }
        self.ring_floor.store(target_frame, Ordering::Release);
        self.active_gen.store(odd + 1, Ordering::Release);
    }

    fn clear_stale_hint(&self) {
        if let Ok(mut h) = self.hint_state.lock()
            && h.frame.is_some()
        {
            h.frame = None;
            h.done_seq = h.done_seq.max(h.seq);
            self.hint_cv.notify_all();
        }
    }

    /// Drops an unserved hint when priming gives up but `start_frame` already lies inside the ring.
    ///
    /// Playback can then start from the buffered frames and the worker keeps extending them, so a
    /// leftover hint would later rewind the ring behind the playback position. A hint outside the
    /// ring is kept: the worker still has to seek there. Call only while `priming` blocks RT reads.
    fn drop_hint_inside_window(&self, start_frame: u64) {
        let r = self.ring_floor.load(Ordering::Acquire);
        let w = self.stream_write_pos.load(Ordering::Acquire);
        if start_frame >= r && start_frame < w {
            self.clear_stale_hint();
        }
    }

    fn reset_ring_to(&self, target_frame: u64) {
        let cur = self.active_gen.load(Ordering::Relaxed);
        let odd = (cur + 1) | 1;
        self.active_gen.store(odd, Ordering::Release);
        fence(Ordering::SeqCst);
        while self.in_read.load(Ordering::Acquire) {
            std::hint::spin_loop();
        }
        self.ring_floor.store(target_frame, Ordering::Release);
        self.stream_write_pos.store(target_frame, Ordering::Release);
        self.active_gen.store(odd + 1, Ordering::Release);
    }

    fn try_prime_chunk_sync(&self, start_frame: u64) -> bool {
        let Ok(_wguard) = self.writer_lock.try_lock() else {
            return false;
        };
        let rt_gen = self.rt_seek_gen.load(Ordering::Acquire);
        if rt_gen != self.rt_ack_gen.load(Ordering::Relaxed) {
            self.rt_ack_gen.store(rt_gen, Ordering::Release);
        }
        self.clear_stale_hint();
        let total = self.inner.total_frames();
        let min_ready = self.min_ready_frames(start_frame, total);
        let r = self.ring_floor.load(Ordering::Acquire);
        let w = self.stream_write_pos.load(Ordering::Acquire);
        if start_frame < r || start_frame >= w {
            self.reset_ring_to(start_frame);
        } else if start_frame > r {
            self.advance_floor_to(start_frame);
        }
        let target_w = start_frame.saturating_add(min_ready);
        let chunk_frames = PREFETCH_CHUNK_FRAMES.min(self.cap_frames);
        let mut scratch = vec![0.0f32; chunk_frames * self.ch];
        while self.stream_write_pos.load(Ordering::Acquire) < target_w {
            if !self.fill_ahead(&mut scratch) {
                break;
            }
        }
        true
    }

    fn fill_ahead(&self, scratch: &mut [f32]) -> bool {
        let read_pos = self.ring_floor.load(Ordering::Acquire);
        let write_pos = self.stream_write_pos.load(Ordering::Acquire);
        let used = usize::try_from(write_pos.saturating_sub(read_pos)).unwrap_or(self.cap_frames);
        let free = self.cap_frames.saturating_sub(used);
        if free == 0 {
            return false;
        }
        let total = self.inner.total_frames();
        if write_pos >= total {
            return false;
        }
        let max_chunk = (scratch.len() / self.ch).max(1);
        let want = free
            .min(max_chunk)
            .min(usize::try_from(total - write_pos).unwrap_or(free));
        if want == 0 {
            return false;
        }
        let got = self
            .inner
            .read_f32(write_pos, &mut scratch[..want * self.ch])
            .min(want);
        if got == 0 {
            return false;
        }
        let ch = self.ch;
        let cap = self.cap_frames;
        let mut frame_off = 0usize;
        while frame_off < got {
            let slot_frame =
                usize::try_from((write_pos + frame_off as u64) % (cap as u64)).unwrap_or(0);
            let span = (got - frame_off).min(cap - slot_frame);
            let src = &scratch[frame_off * ch..(frame_off + span) * ch];
            let dst = &self.ring[slot_frame * ch..(slot_frame + span) * ch];
            for (atom, &val) in dst.iter().zip(src.iter()) {
                atom.store(val.to_bits(), Ordering::Relaxed);
            }
            frame_off += span;
        }
        self.stream_write_pos
            .store(write_pos + got as u64, Ordering::Release);
        true
    }
}

/// Lock-free single-producer single-consumer (SPSC) ring prefetcher decoupling real-time audio
/// callbacks from `AudioCache` locks and `%TEMP%` disk spill I/O.
///
/// A non-RT worker thread (`hlouis-audio-prefetch`) populates the pre-allocated atomic ring
/// buffer from the wrapped [`PcmSource`]. Inside [`PcmSource::read_f32`], the RT audio thread
/// performs zero heap allocations, zero locks, and zero disk/cache I/O.
pub struct PrefetchingPcmSource {
    state: Arc<PrefetchState>,
    worker: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for PrefetchingPcmSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PrefetchingPcmSource")
            .field("channels", &self.state.ch)
            .field("cap_frames", &self.state.cap_frames)
            .finish_non_exhaustive()
    }
}

impl PrefetchingPcmSource {
    /// Wraps `inner` with an SPSC lock-free ring buffer populated by a non-RT worker thread.
    #[allow(clippy::too_many_lines)]
    #[must_use]
    pub fn new(inner: Arc<dyn PcmSource>) -> Self {
        let ch = usize::from(inner.channels().max(1));
        let sr = inner.sample_rate().max(8_000) as usize;
        // ~0.75 s prefetch horizon, capped at ~2 MiB sample storage and at least 4096 frames.
        let target_frames = (sr * 3 / 4).max(4096);
        let max_frames_for_mem = (524_288 / ch).max(4096);
        let cap_frames = target_frames.min(max_frames_for_mem);
        let total_slots = cap_frames * ch;
        let mut ring = Vec::with_capacity(total_slots);
        ring.resize_with(total_slots, || AtomicU32::new(0));

        let state = Arc::new(PrefetchState {
            inner,
            ch,
            cap_frames,
            ring: ring.into_boxed_slice(),
            active_gen: AtomicU64::new(0),
            in_read: AtomicBool::new(false),
            priming: AtomicBool::new(false),
            ring_floor: AtomicU64::new(0),
            primed_start: AtomicU64::new(u64::MAX),
            stream_write_pos: AtomicU64::new(0),
            rt_seek_frame: AtomicU64::new(0),
            rt_seek_gen: AtomicU64::new(0),
            rt_ack_gen: AtomicU64::new(0),
            hint_state: Mutex::new(HintState::default()),
            hint_cv: Condvar::new(),
            writer_lock: Mutex::new(()),
            stop: AtomicBool::new(false),
            worker_thread: Mutex::new(None),
            #[cfg(test)]
            unpark_count: std::sync::atomic::AtomicUsize::new(0),
        });

        let chunk_frames = 4096.min(cap_frames);
        let mut scratch = vec![0.0f32; chunk_frames * ch];
        // Prefill initial frames synchronously on construction so frame-0 playback starts with 0
        // latency even before the background thread runs its first pass.
        let _ = state.fill_ahead(&mut scratch);

        let st = Arc::clone(&state);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<()>(0);
        let worker = thread::Builder::new()
            .name("hlouis-audio-prefetch".to_owned())
            .spawn(move || {
                if let Ok(mut guard) = st.worker_thread.lock() {
                    *guard = Some(thread::current());
                }
                let _ = ready_tx.send(());
                let mut active_hint: Option<(u64, u64)> = None;
                while !st.stop.load(Ordering::Acquire) {
                    let filled = {
                        let Ok(_wguard) = st.writer_lock.lock() else {
                            break;
                        };
                        let rt_gen = st.rt_seek_gen.load(Ordering::Acquire);
                        let hint = st.hint_state.lock().ok().and_then(|mut g| {
                            let target = g.frame.take()?;
                            let seq = g.seq;
                            if let Some((_, prev_seq)) = active_hint.take() {
                                g.done_seq = g.done_seq.max(prev_seq);
                                st.hint_cv.notify_all();
                            }
                            Some((target, seq))
                        });
                        if let Some((target, seq)) = hint {
                            if rt_gen != st.rt_ack_gen.load(Ordering::Relaxed) {
                                st.rt_ack_gen.store(rt_gen, Ordering::Release);
                            }
                            let r = st.ring_floor.load(Ordering::Acquire);
                            let w = st.stream_write_pos.load(Ordering::Acquire);
                            if target < r || target >= w {
                                st.reset_ring_to(target);
                            } else if target > r {
                                st.advance_floor_to(target);
                            }
                            active_hint = Some((target, seq));
                        } else if rt_gen != st.rt_ack_gen.load(Ordering::Relaxed) {
                            if let Some((_, prev_seq)) = active_hint.take()
                                && let Ok(mut guard) = st.hint_state.lock()
                            {
                                guard.done_seq = guard.done_seq.max(prev_seq);
                                st.hint_cv.notify_all();
                            }
                            let target = st.rt_seek_frame.load(Ordering::Acquire);
                            st.reset_ring_to(target);
                            st.rt_ack_gen.store(rt_gen, Ordering::Release);
                        }

                        let filled = st.fill_ahead(&mut scratch);
                        if let Some((target, seq)) = active_hint {
                            let total = st.inner.total_frames();
                            let min_ready = st.min_ready_frames(target, total);
                            let r = st.ring_floor.load(Ordering::Acquire);
                            let w = st.stream_write_pos.load(Ordering::Acquire);
                            let target_met = target >= total
                                || r > target
                                || w >= target.saturating_add(min_ready);
                            if target_met || !filled || st.stop.load(Ordering::Acquire) {
                                if let Ok(mut guard) = st.hint_state.lock() {
                                    guard.done_seq = guard.done_seq.max(seq);
                                    st.hint_cv.notify_all();
                                }
                                active_hint = None;
                            }
                        }
                        filled
                    };
                    if filled {
                        continue;
                    }

                    // Re-check seek signals before parking to avoid lost wakeups.
                    let has_seek = st.rt_seek_gen.load(Ordering::Acquire)
                        != st.rt_ack_gen.load(Ordering::Relaxed)
                        || st.hint_state.lock().is_ok_and(|g| g.frame.is_some());
                    if has_seek || st.stop.load(Ordering::Acquire) {
                        continue;
                    }
                    let read_pos = st.ring_floor.load(Ordering::Acquire);
                    let write_pos = st.stream_write_pos.load(Ordering::Acquire);
                    let used = usize::try_from(write_pos.saturating_sub(read_pos))
                        .unwrap_or(st.cap_frames);
                    let free = st.cap_frames.saturating_sub(used);
                    let total = st.inner.total_frames();
                    if free > 0 && write_pos < total {
                        // Cache decoding may still be arriving at `write_pos`: wake briefly.
                        thread::park_timeout(Duration::from_millis(5));
                    } else {
                        thread::park();
                    }
                }
                if let Some((_, seq)) = active_hint
                    && let Ok(mut guard) = st.hint_state.lock()
                {
                    guard.done_seq = guard.done_seq.max(seq);
                    st.hint_cv.notify_all();
                }
            })
            .ok();

        if worker.is_some() {
            let _ = ready_rx.recv_timeout(Duration::from_millis(250));
        }

        Self { state, worker }
    }

    fn has_buffered_frame(&self, start_frame: u64) -> bool {
        let total = self.state.inner.total_frames();
        if start_frame >= total {
            return false;
        }
        if (self.state.active_gen.load(Ordering::Acquire) & 1) != 0 {
            return false;
        }
        if self.state.rt_seek_gen.load(Ordering::Acquire)
            != self.state.rt_ack_gen.load(Ordering::Acquire)
        {
            return false;
        }
        let r = self.state.ring_floor.load(Ordering::Acquire);
        let w = self.state.stream_write_pos.load(Ordering::Acquire);
        let min_ready = self.state.min_ready_frames(start_frame, total);
        start_frame >= r && w >= start_frame.saturating_add(min_ready)
    }

    /// Waits up to `timeout` (non-RT helper for startup/tests) until at least `min_frames`
    /// starting at `start_frame` are ready in the SPSC ring.
    #[must_use]
    pub fn prime_and_wait(&self, start_frame: u64, min_frames: usize, timeout: Duration) -> bool {
        self.prefetch_hint(start_frame);
        let deadline = Instant::now() + timeout;
        let need = min_frames.max(1) as u64;
        while Instant::now() < deadline {
            if (self.state.active_gen.load(Ordering::Acquire) & 1) == 0 {
                let r = self.state.ring_floor.load(Ordering::Acquire);
                let w = self.state.stream_write_pos.load(Ordering::Acquire);
                if start_frame >= r && w >= start_frame.saturating_add(need) {
                    return true;
                }
            }
            thread::sleep(Duration::from_millis(1));
        }
        false
    }
}

impl Drop for PrefetchingPcmSource {
    fn drop(&mut self) {
        self.state.stop.store(true, Ordering::Release);
        if let Ok(_guard) = self.state.hint_state.lock() {
            self.state.hint_cv.notify_all();
        }
        self.state.unpark_worker_blocking();
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

impl PcmSource for PrefetchingPcmSource {
    fn sample_rate(&self) -> u32 {
        self.state.inner.sample_rate()
    }

    fn channels(&self) -> u16 {
        self.state.inner.channels()
    }

    fn total_frames(&self) -> u64 {
        self.state.inner.total_frames()
    }

    fn read_f32(&self, start_frame: u64, out: &mut [f32]) -> usize {
        let ch = self.state.ch;
        let req_frames = out.len() / ch;
        if req_frames == 0 {
            return 0;
        }
        let total = self.state.inner.total_frames();
        if start_frame >= total {
            return 0;
        }

        // Wait-free RT entry guard: worker spins briefly before resetting ring if `in_read` is set.
        // Full SeqCst fence ensures Dekker mutual exclusion against worker `active_gen`/`priming`
        // stores even on weakly-ordered architectures (ARM64).
        self.state.in_read.store(true, Ordering::Release);
        fence(Ordering::SeqCst);
        let g1 = self.state.active_gen.load(Ordering::Acquire);
        if self.state.priming.load(Ordering::Acquire) {
            self.state.in_read.store(false, Ordering::Release);
            return 0;
        }
        // stop() cannot synchronously retire a callback already rendering multiple chunks.
        // Until the newly requested first frame arrives, that callback may neither consume
        // the new onset nor post a seek to the old cursor. Unpin even on an underrun.
        let pinned = self.state.primed_start.load(Ordering::Relaxed);
        if pinned == start_frame {
            self.state.primed_start.store(u64::MAX, Ordering::Relaxed);
        }
        let stale = pinned != u64::MAX && pinned != start_frame;
        if (g1 & 1) != 0
            || self.state.rt_seek_gen.load(Ordering::Acquire)
                != self.state.rt_ack_gen.load(Ordering::Acquire)
        {
            self.state.in_read.store(false, Ordering::Release);
            return 0;
        }

        let read_pos = self.state.ring_floor.load(Ordering::Acquire);
        let write_pos = self.state.stream_write_pos.load(Ordering::Acquire);
        if start_frame >= read_pos && start_frame < write_pos {
            let avail = usize::try_from(write_pos - start_frame)
                .unwrap_or(req_frames)
                .min(req_frames);
            let cap = self.state.cap_frames;
            let mut copied = 0usize;
            while copied < avail {
                let slot_frame =
                    usize::try_from((start_frame + copied as u64) % (cap as u64)).unwrap_or(0);
                let span = (avail - copied).min(cap - slot_frame);
                let src = &self.state.ring[slot_frame * ch..(slot_frame + span) * ch];
                let dst = &mut out[copied * ch..(copied + span) * ch];
                for (dst_s, atom) in dst.iter_mut().zip(src.iter()) {
                    *dst_s = f32::from_bits(atom.load(Ordering::Relaxed));
                }
                copied += span;
            }
            if stale {
                // Buffered data may still be returned to a previous callback, but
                // that callback must not release space past the pinned onset.
                self.state.in_read.store(false, Ordering::Release);
                return avail;
            }
            let new_read_pos = start_frame + avail as u64;
            // A replacement renderer or speed transition may resume a little behind the
            // pre-read FIFO. Retain that PCM, never walking the floor backwards on replay.
            // The SPSC reader is the sole writer here: reset/prime wait for in_read.
            let history = (cap / 4).min(4096) as u64;
            let floor = read_pos.max(new_read_pos.saturating_sub(history));
            self.state.ring_floor.store(floor, Ordering::Release);
            self.state.in_read.store(false, Ordering::Release);
            if write_pos < total && write_pos.saturating_sub(new_read_pos) <= (cap as u64 / 2) {
                self.state.unpark_worker();
            }
            return avail;
        }

        // Publish the entire miss inside the guard: a new prime must acknowledge it
        // before resetting the ring, never receive an old seek after resetting.
        if stale {
            self.state.in_read.store(false, Ordering::Release);
            return 0;
        }
        self.state
            .rt_seek_frame
            .store(start_frame, Ordering::Release);
        self.state.rt_seek_gen.fetch_add(1, Ordering::Release);
        self.state.in_read.store(false, Ordering::Release);
        self.state.unpark_worker();
        0
    }

    fn channel_layout(&self) -> ChannelLayout {
        self.state.inner.channel_layout()
    }

    fn downmix_levels(&self) -> DownmixLevels {
        self.state.inner.downmix_levels()
    }

    fn prefetch_hint(&self, start_frame: u64) {
        if let Ok(mut guard) = self.state.hint_state.try_lock() {
            // An explicit new prefetch supersedes any unconsumed play request.
            self.state.primed_start.store(u64::MAX, Ordering::Release);
            let prev_seq = guard.seq;
            guard.frame = Some(start_frame);
            guard.seq = prev_seq.wrapping_add(1);
            guard.done_seq = guard.done_seq.max(prev_seq);
            self.state.hint_cv.notify_all();
        }
        self.state.unpark_worker();
    }

    fn prime_for_play(&self, start_frame: u64, max_wait: Duration) -> bool {
        self.state.priming.store(true, Ordering::Release);
        fence(Ordering::SeqCst);
        let _priming_guard = PrimingGuard(&self.state.priming);
        while self.state.in_read.load(Ordering::Acquire) {
            std::hint::spin_loop();
        }
        self.state.clear_stale_hint();
        let total = self.state.inner.total_frames();
        let pin = if start_frame < total {
            start_frame
        } else {
            u64::MAX
        };
        self.state.primed_start.store(pin, Ordering::Relaxed);
        if start_frame >= total || self.has_buffered_frame(start_frame) {
            return true;
        }
        if self.state.try_prime_chunk_sync(start_frame) {
            self.state.unpark_worker_blocking();
            if self.has_buffered_frame(start_frame) {
                return true;
            }
        }
        let target_seq = {
            let Ok(mut guard) = self.state.hint_state.lock() else {
                self.state.unpark_worker_blocking();
                return false;
            };
            let prev_seq = guard.seq;
            guard.frame = Some(start_frame);
            guard.seq = prev_seq.wrapping_add(1);
            guard.done_seq = guard.done_seq.max(prev_seq);
            self.state.hint_cv.notify_all();
            guard.seq
        };
        self.state.unpark_worker_blocking();
        if max_wait.is_zero() {
            self.state.drop_hint_inside_window(start_frame);
            return self.has_buffered_frame(start_frame);
        }
        let deadline = Instant::now() + max_wait;
        let Ok(mut guard) = self.state.hint_state.lock() else {
            return self.has_buffered_frame(start_frame);
        };
        while guard.done_seq < target_seq && !self.state.stop.load(Ordering::Acquire) {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let wait_res = self.state.hint_cv.wait_timeout(guard, deadline - now);
            match wait_res {
                Ok((next_guard, _)) => guard = next_guard,
                Err(poisoned) => guard = poisoned.into_inner().0,
            }
        }
        drop(guard);
        self.state.drop_hint_inside_window(start_frame);
        if !self.has_buffered_frame(start_frame) && self.state.try_prime_chunk_sync(start_frame) {
            self.state.unpark_worker_blocking();
        }
        self.has_buffered_frame(start_frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use audio_cache::AudioCacheConfig;
    use std::sync::Arc;

    #[test]
    fn audio_cache_i16_read_f32_handles_more_than_2048_channels() {
        let ch = 2049u16;
        let frames = 3u64;
        let mut cfg = AudioCacheConfig::new(48_000, ch, frames, 1 << 20);
        cfg.block_frames = 4;
        let cache = AudioCache::<i16>::new(cfg).expect("cache");
        let ch_usize = usize::from(ch);
        let mut block = vec![0i16; 3 * ch_usize];
        block[0] = 16_384;
        block[ch_usize - 1] = -16_384;
        block[2 * ch_usize + 1024] = 8_192;
        cache.put_block(0, block.into_boxed_slice()).expect("put");

        let mut out = vec![0.0f32; 3 * ch_usize];
        let read = cache.read_f32(0, &mut out);
        assert_eq!(read, 3);
        assert!((out[0] - 0.5).abs() < 1e-6);
        assert!((out[ch_usize - 1] + 0.5).abs() < 1e-6);
        assert!((out[2 * ch_usize + 1024] - 0.25).abs() < 1e-6);
    }

    #[test]
    fn pcm_source_total_frames_reflects_dynamic_cache_growth() {
        let mut int_cfg = AudioCacheConfig::new(48_000, 2, 0, 1 << 20);
        int_cfg.block_frames = 8;
        let int_cache = Arc::new(AudioCache::<i16>::new(int_cfg).expect("i16 cache"));
        assert_eq!(PcmSource::total_frames(int_cache.as_ref()), 0);
        int_cache
            .put_block(0, vec![100i16; 8 * 2].into_boxed_slice())
            .expect("put i16 b0");
        assert_eq!(PcmSource::total_frames(int_cache.as_ref()), 8);
        int_cache
            .put_block(1, vec![200i16; 5 * 2].into_boxed_slice())
            .expect("put i16 b1");
        assert_eq!(PcmSource::total_frames(int_cache.as_ref()), 13);

        let mut float_cfg = AudioCacheConfig::new(48_000, 2, 0, 1 << 20);
        float_cfg.block_frames = 8;
        let float_cache = Arc::new(AudioCache::<f32>::new(float_cfg).expect("f32 cache"));
        assert_eq!(PcmSource::total_frames(float_cache.as_ref()), 0);
        float_cache
            .put_block(0, vec![0.25f32; 8 * 2].into_boxed_slice())
            .expect("put f32 b0");
        assert_eq!(PcmSource::total_frames(float_cache.as_ref()), 8);
    }

    #[test]
    fn prefetcher_serves_spilled_cache_with_zero_rt_thread_io() {
        use audio_cache::AudioCacheConfig;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = std::env::temp_dir().join(format!(
            "hlouis-audio-prefetch-io-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");

        let bf = 256usize;
        let ch = 2u16;
        let mut cfg = AudioCacheConfig::new(48_000, ch, (bf * 4) as u64, bf * 2 * 2);
        cfg.block_frames = bf;
        cfg.spill_dir = Some(dir.clone());
        let cache = Arc::new(AudioCache::<i16>::new(cfg).expect("cache"));

        // Seed 3 blocks: block 0 spills out to %TEMP% disk when block 2 arrives.
        cache
            .put_block(0, vec![8_192i16; bf * 2].into_boxed_slice())
            .expect("b0");
        cache
            .put_block(1, vec![16_384i16; bf * 2].into_boxed_slice())
            .expect("b1");
        cache
            .put_block(2, vec![4_096i16; bf * 2].into_boxed_slice())
            .expect("b2");

        let rt_tid_slot = Arc::new(Mutex::new(None::<std::thread::ThreadId>));
        let rt_io_calls = Arc::new(AtomicUsize::new(0));
        let non_rt_io_calls = Arc::new(AtomicUsize::new(0));
        {
            let rt_tid_hook = Arc::clone(&rt_tid_slot);
            let rt_io_hook = Arc::clone(&rt_io_calls);
            let non_rt_hook = Arc::clone(&non_rt_io_calls);
            cache.set_spill_io_hook(Some(Arc::new(move || {
                let is_rt = rt_tid_hook
                    .lock()
                    .ok()
                    .and_then(|g| *g)
                    .is_some_and(|tid| tid == std::thread::current().id());
                if is_rt {
                    rt_io_hook.fetch_add(1, Ordering::AcqRel);
                } else {
                    non_rt_hook.fetch_add(1, Ordering::AcqRel);
                }
            })));
        }

        let prefetcher = Arc::new(PrefetchingPcmSource::new(
            Arc::clone(&cache) as Arc<dyn PcmSource>
        ));
        assert!(
            prefetcher.prime_and_wait(0, bf, Duration::from_secs(2)),
            "prefetcher must buffer spilled block 0 off-RT"
        );

        let rt_io_check = Arc::clone(&rt_io_calls);
        let pf_rt = Arc::clone(&prefetcher);
        let rt_handle = std::thread::Builder::new()
            .name("rt-audio-render-test".to_owned())
            .spawn(move || {
                *rt_tid_slot.lock().expect("tid lock") = Some(std::thread::current().id());
                let mut buf = vec![0.0f32; 128 * 2];
                let got0 = pf_rt.read_f32(0, &mut buf);
                assert_eq!(got0, 128);
                assert!((buf[0] - 0.25).abs() < 1e-4);
                let got1 = pf_rt.read_f32(128, &mut buf);
                assert_eq!(got1, 128);
                assert!((buf[0] - 0.25).abs() < 1e-4);
                assert_eq!(
                    rt_io_check.load(Ordering::Acquire),
                    0,
                    "RT thread must perform 0 disk spill I/O"
                );
            })
            .expect("spawn rt test");
        rt_handle.join().expect("rt join");
        assert_eq!(rt_io_calls.load(Ordering::Acquire), 0);
        assert!(
            non_rt_io_calls.load(Ordering::Acquire) >= 1,
            "non-RT prefetcher thread must have performed the spill reload"
        );
        drop(prefetcher);
        drop(cache);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn b29_read_f32_unparks_only_below_half_watermark_and_prime_for_play_avoids_onset_silence() {
        struct RampSource {
            total: u64,
        }
        impl PcmSource for RampSource {
            fn sample_rate(&self) -> u32 {
                48_000
            }
            fn channels(&self) -> u16 {
                2
            }
            fn total_frames(&self) -> u64 {
                self.total
            }
            fn read_f32(&self, start_frame: u64, out: &mut [f32]) -> usize {
                let req = out.len() / 2;
                let avail = usize::try_from(self.total.saturating_sub(start_frame))
                    .unwrap_or(req)
                    .min(req);
                for i in 0..avail {
                    let v = 0.5_f32 + ((start_frame + i as u64) % 100) as f32 * 0.001;
                    out[i * 2] = v;
                    out[i * 2 + 1] = -v;
                }
                avail
            }
        }

        // 1. Long source (> cap_frames = 36_000 at 48 kHz): wait until ring is fully filled.
        let long_src: Arc<dyn PcmSource> = Arc::new(RampSource { total: 200_000 });
        let pf = PrefetchingPcmSource::new(long_src);
        let cap = pf.state.cap_frames;
        assert!(
            pf.prime_and_wait(0, cap, Duration::from_secs(2)),
            "ring must fill to cap_frames={cap}"
        );
        // Reset counter after full fill.
        pf.state.unpark_count.store(0, Ordering::Relaxed);

        // Reading a small chunk well above the 50% watermark (`cap / 2`) must NOT unpark worker.
        let mut buf = vec![0.0_f32; 256 * 2];
        let got0 = pf.read_f32(0, &mut buf);
        assert_eq!(got0, 256);
        assert!(buf[0] >= 0.5);
        assert_eq!(
            pf.state.unpark_count.load(Ordering::Relaxed),
            0,
            "reading above 50% ring watermark must not wake prefetch worker"
        );

        // Consuming past the 50% low-water mark (`buffered <= cap / 2`) must unpark worker.
        let cross_pos = (cap / 2) as u64;
        let got_mid = pf.read_f32(cross_pos, &mut buf);
        assert_eq!(got_mid, 256);
        assert_eq!(
            pf.state.unpark_count.load(Ordering::Relaxed),
            1,
            "crossing <= cap_frames/2 watermark must wake prefetch worker"
        );

        // 2. Seeking far past current ring bounds + `prime_for_play(target, 3ms)` primes the
        //    ring before playback starts so the very first RT `read_f32` returns non-zero audio
        //    (preventing 10-20 ms onset silence drop on seek).
        let seek_target = 150_000u64;
        assert!(
            pf.prime_for_play(seek_target, Duration::from_millis(50)),
            "cached target must prime immediately"
        );
        buf.fill(0.0);
        let got_seek = pf.read_f32(seek_target, &mut buf);
        assert_eq!(
            got_seek, 256,
            "first RT read after prime_for_play must not miss"
        );
        assert!(
            (buf[0] - 0.5).abs() < 1e-4,
            "first RT sample at seek target must be live PCM, not silence: {}",
            buf[0]
        );

        // 3. Near EOF (`write_pos == total`): reading below half watermark must NOT unpark worker.
        let short_src: Arc<dyn PcmSource> = Arc::new(RampSource { total: 2_048 });
        let pf_short = PrefetchingPcmSource::new(short_src);
        assert!(pf_short.prime_and_wait(0, 2_048, Duration::from_secs(2)));
        pf_short.state.unpark_count.store(0, Ordering::Relaxed);
        let got_eof = pf_short.read_f32(0, &mut buf);
        assert_eq!(got_eof, 256);
        assert_eq!(
            pf_short.state.unpark_count.load(Ordering::Relaxed),
            0,
            "when write_pos >= total (EOF), read_f32 must not unpark worker"
        );
    }

    #[test]
    fn opus5_near_tail_prime_for_play_buffers_full_callback_and_clears_stale_hint() {
        struct RampSource {
            total: u64,
        }
        impl PcmSource for RampSource {
            fn sample_rate(&self) -> u32 {
                48_000
            }
            fn channels(&self) -> u16 {
                2
            }
            fn total_frames(&self) -> u64 {
                self.total
            }
            fn read_f32(&self, start_frame: u64, out: &mut [f32]) -> usize {
                let req = out.len() / 2;
                let avail = usize::try_from(self.total.saturating_sub(start_frame))
                    .unwrap_or(req)
                    .min(req);
                for i in 0..avail {
                    let v = 0.25_f32 + ((start_frame + i as u64) % 100) as f32 * 0.002;
                    out[i * 2] = v;
                    out[i * 2 + 1] = -v;
                }
                avail
            }
        }

        let src: Arc<dyn PcmSource> = Arc::new(RampSource { total: 400_000 });
        let pf = PrefetchingPcmSource::new(src);

        // Put ring at [200_000 .. 200_000 + 48): previously `has_buffered_frame(200_000)` returned
        // `true` with only 48 frames buffered, starving the first 480-1024 frame audio callback!
        let seek_target_usize = 200_000usize;
        let seek_target = seek_target_usize as u64;
        {
            let _ring_guard = pf.state.writer_lock.lock().expect("writer lock");
            pf.state.reset_ring_to(seek_target);
            let mut partial = [0.0f32; 48 * 2];
            let got = pf.state.inner.read_f32(seek_target, &mut partial);
            assert_eq!(got, 48);
            let cap_f = pf.state.cap_frames;
            for f in 0..48usize {
                let idx = ((seek_target_usize + f) % cap_f) * 2;
                pf.state.ring[idx].store(partial[f * 2].to_bits(), Ordering::Relaxed);
                pf.state.ring[idx + 1].store(partial[f * 2 + 1].to_bits(), Ordering::Relaxed);
            }
            pf.state
                .stream_write_pos
                .store(seek_target + 48, Ordering::Release);
            pf.state.advance_floor_to(seek_target);
            // Plant a stale async hint for a completely different offset to prove `prime_for_play`
            // discards stale hints before and after priming.
            if let Ok(mut guard) = pf.state.hint_state.lock() {
                guard.frame = Some(10_000);
                guard.seq = guard.seq.wrapping_add(1);
            }
        }

        assert!(pf.prime_for_play(seek_target, Duration::from_millis(200)));
        {
            let guard = pf.state.hint_state.lock().expect("hint lock");
            assert!(
                guard.frame != Some(10_000),
                "stale hint frame must not linger after prime_for_play"
            );
        }

        let mut buf = vec![0.0f32; 1024 * 2];
        let got = pf.read_f32(seek_target, &mut buf);
        assert_eq!(
            got, 1024,
            "prime_for_play near ring tail must supply full 1024-frame callback without starvation"
        );
        assert!((buf[0] - 0.25).abs() < 1e-5);
        assert!((buf[1023 * 2] - (0.25 + (1023 % 100) as f32 * 0.002)).abs() < 1e-5);
    }

    struct FrameRamp;
    impl PcmSource for FrameRamp {
        fn sample_rate(&self) -> u32 {
            48_000
        }
        fn channels(&self) -> u16 {
            1
        }
        fn total_frames(&self) -> u64 {
            500_000
        }
        fn read_f32(&self, start: u64, out: &mut [f32]) -> usize {
            for (i, slot) in out.iter_mut().enumerate() {
                *slot = (start + i as u64) as f32;
            }
            out.len()
        }
    }

    #[test]
    fn w19_t08_replays_recent_frames_across_wrap_without_reseeking() {
        let pf = PrefetchingPcmSource::new(Arc::new(FrameRamp));
        let cap = pf.state.cap_frames;
        let mut out = [0.0; 1024];
        let end = cap as u64;
        let deadline = Instant::now() + Duration::from_secs(2);
        while pf.state.stream_write_pos.load(Ordering::Acquire) < end {
            assert!(Instant::now() < deadline, "worker failed to fill the ring");
            std::thread::yield_now();
        }
        assert_eq!(pf.read_f32(end - 1024, &mut out), 1024);
        let deadline = Instant::now() + Duration::from_secs(2);
        while pf.state.stream_write_pos.load(Ordering::Acquire) < end + 4096 {
            assert!(Instant::now() < deadline, "worker failed to wrap the ring");
            std::thread::yield_now();
        }
        for start in [end - 480, end - 2_048, end] {
            assert_eq!(pf.read_f32(start, &mut out), 1024);
            for (i, sample) in out.iter().enumerate() {
                assert_eq!(*sample, (start + i as u64) as f32);
            }
        }
        assert_eq!(pf.state.rt_seek_gen.load(Ordering::Acquire), 0);
        // The history is bounded: an actual jump must still ask the worker to rebase.
        assert_eq!(pf.read_f32(0, &mut out), 0);
        assert_eq!(pf.state.rt_seek_gen.load(Ordering::Acquire), 1);
    }

    #[test]
    fn w19_t08_replacement_engine_replays_the_audible_position_without_silence() {
        use crate::engine::{Engine, Shared};
        let source: Arc<dyn PcmSource> = Arc::new(PrefetchingPcmSource::new(Arc::new(FrameRamp)));
        let shared = Shared::new();
        let mut first = Engine::new(Arc::clone(&source), 48_000, 1).expect("first renderer");
        shared.play(512, 40_000);
        let mut out = [0.0; 480];
        first.render(&shared, &mut out, 0, 0);
        assert!(out.iter().all(|sample| *sample > 0.0));
        let mut replacement = Engine::new(source, 48_000, 1).expect("new renderer");
        out.fill(0.0);
        replacement.render(&shared, &mut out, 10_000_000, 0);
        assert!(out.iter().all(|sample| *sample > 0.0));
    }

    #[test]
    fn w19_t08_exit_from_double_speed_keeps_audio_after_the_crossfade() {
        use crate::engine::{Engine, Shared};
        let pf = Arc::new(PrefetchingPcmSource::new(Arc::new(FrameRamp)));
        let shared = Shared::new();
        let mut engine = Engine::new(pf.clone(), 48_000, 1).expect("renderer");
        let deadline = Instant::now() + Duration::from_secs(2);
        while pf.state.stream_write_pos.load(Ordering::Acquire) < 16_384 {
            assert!(Instant::now() < deadline, "worker stalled");
            std::thread::yield_now();
        }
        shared.set_playback_speed(2.0);
        shared.play(512, 40_000);
        let mut out = [0.0; 480];
        for tick in 0..5 {
            engine.render(&shared, &mut out, tick * 10_000_000, 0);
        }
        shared.set_playback_speed(1.0);
        engine.render(&shared, &mut out, 50_000_000, 0);
        assert!(out[240..].iter().all(|sample| *sample > 0.0));
        assert_eq!(pf.state.rt_seek_gen.load(Ordering::Acquire), 0);
    }

    #[test]
    fn w19_t08_old_callback_cannot_rebase_a_primed_ring() {
        let pf = PrefetchingPcmSource::new(Arc::new(FrameRamp));
        let mut out = [0.0; 480];
        for start in [150_000, 8_000] {
            assert!(pf.prime_for_play(start, Duration::from_secs(2)));
            // The previous engine is still finishing a multi-chunk callback after stop().
            assert_eq!(pf.read_f32(start + 1024, &mut out), 480);
            assert_eq!(out[0], (start + 1024) as f32);
            for old in [512, 240_000] {
                assert_eq!(pf.read_f32(old, &mut out), 0);
                assert_eq!(pf.state.rt_seek_gen.load(Ordering::Acquire), 0);
            }
            assert_eq!(pf.read_f32(start, &mut out), 480);
            assert_eq!(out[0], start as f32);
        }
        assert_eq!(pf.read_f32(350_000, &mut out), 0);
        assert_eq!(pf.state.rt_seek_gen.load(Ordering::Acquire), 1);
    }

    #[test]
    fn opus5_concurrent_read_f32_and_prime_for_play_never_tears_frames() {
        struct FrameIdSource;
        impl PcmSource for FrameIdSource {
            fn sample_rate(&self) -> u32 {
                48_000
            }
            fn channels(&self) -> u16 {
                1
            }
            fn total_frames(&self) -> u64 {
                500_000
            }
            fn read_f32(&self, start_frame: u64, out: &mut [f32]) -> usize {
                for (i, slot) in out.iter_mut().enumerate() {
                    *slot = (start_frame + i as u64) as f32;
                }
                out.len()
            }
        }

        let pf = Arc::new(PrefetchingPcmSource::new(Arc::new(FrameIdSource)));
        assert!(pf.prime_and_wait(0, 4_096, Duration::from_secs(2)));
        let done = Arc::new(AtomicBool::new(false));
        let pf_reader = Arc::clone(&pf);
        let done_reader = Arc::clone(&done);

        let reader = std::thread::spawn(move || {
            let mut buf = vec![0.0f32; 480];
            let mut pos = 0u64;
            while !done_reader.load(Ordering::Acquire) {
                let got = pf_reader.read_f32(pos, &mut buf);
                for (i, &v) in buf[..got].iter().enumerate() {
                    assert_eq!(
                        v,
                        (pos + i as u64) as f32,
                        "concurrent prime_for_play tore read_f32 sample at {}",
                        pos + i as u64
                    );
                }
                pos = (pos + 480) % 200_000;
            }
        });

        for iter in 0..80u64 {
            let target = ((iter * 41_111) % 300_000) + 50_000;
            let _ = pf.prime_for_play(target, Duration::from_millis(5));
        }
        done.store(true, Ordering::Release);
        reader.join().expect("reader join");
    }

    #[test]
    fn t4_prime_for_play_zero_wait_does_not_drop_seek_while_worker_busy() {
        use std::sync::atomic::AtomicUsize;

        struct GatedSource {
            gate_hit: Mutex<bool>,
            gate_open: Mutex<bool>,
            gate_cv: Condvar,
            saw_target: Mutex<bool>,
            saw_target_cv: Condvar,
            calls_after_release: AtomicUsize,
        }
        impl PcmSource for GatedSource {
            fn sample_rate(&self) -> u32 {
                48_000
            }
            fn channels(&self) -> u16 {
                2
            }
            fn total_frames(&self) -> u64 {
                200_000
            }
            fn read_f32(&self, start_frame: u64, out: &mut [f32]) -> usize {
                if start_frame == 4096 {
                    {
                        let mut hit = self.gate_hit.lock().expect("gate_hit");
                        *hit = true;
                        self.gate_cv.notify_all();
                    }
                    let mut open = self.gate_open.lock().expect("gate_open");
                    while !*open {
                        open = self.gate_cv.wait(open).expect("gate_wait");
                    }
                }
                if start_frame == 100_000 {
                    let mut saw = self.saw_target.lock().expect("saw_target");
                    *saw = true;
                    self.saw_target_cv.notify_all();
                } else if start_frame > 4096 && *self.gate_open.lock().expect("gate_open2") {
                    self.calls_after_release.fetch_add(1, Ordering::Relaxed);
                }
                let req = out.len() / 2;
                out[..req * 2].fill(0.25);
                req
            }
        }

        let src = Arc::new(GatedSource {
            gate_hit: Mutex::new(false),
            gate_open: Mutex::new(false),
            gate_cv: Condvar::new(),
            saw_target: Mutex::new(false),
            saw_target_cv: Condvar::new(),
            calls_after_release: AtomicUsize::new(0),
        });
        let pf = PrefetchingPcmSource::new(Arc::clone(&src) as Arc<dyn PcmSource>);

        // Wait deterministically until worker is inside read_f32(4096, ...) holding writer_lock.
        {
            let mut hit = src.gate_hit.lock().expect("gate_hit");
            while !*hit {
                hit = src.gate_cv.wait(hit).expect("wait hit");
            }
        }

        // Issue prime_for_play with max_wait = 0 while worker is busy.
        let primed = pf.prime_for_play(100_000, Duration::ZERO);
        assert!(!primed, "cannot be primed while worker holds writer_lock");

        // Release the worker; it must pick up the pending 100_000 seek instead of dropping it.
        {
            let mut open = src.gate_open.lock().expect("gate_open");
            *open = true;
            src.gate_cv.notify_all();
        }

        let mut saw = src.saw_target.lock().expect("saw_target");
        let res = src
            .saw_target_cv
            .wait_timeout_while(saw, Duration::from_secs(2), |s| !*s)
            .expect("wait target");
        saw = res.0;
        assert!(
            *saw,
            "worker must process pending seek to 100_000 (calls_after_release={})",
            src.calls_after_release.load(Ordering::Relaxed)
        );
    }

    #[test]
    fn t4_worker_waits_until_min_ready_frames_buffered_before_waking_prime_for_play() {
        struct SmallChunkGatedSource {
            hit: Mutex<bool>,
            open_flag: Mutex<bool>,
            cv: Condvar,
        }
        impl PcmSource for SmallChunkGatedSource {
            fn sample_rate(&self) -> u32 {
                48_000
            }
            fn channels(&self) -> u16 {
                2
            }
            fn total_frames(&self) -> u64 {
                200_000
            }
            fn read_f32(&self, start_frame: u64, out: &mut [f32]) -> usize {
                if start_frame == 4096 {
                    {
                        let mut hit = self.hit.lock().expect("hit");
                        *hit = true;
                        self.cv.notify_all();
                    }
                    let mut open = self.open_flag.lock().expect("open_flag");
                    while !*open {
                        open = self.cv.wait(open).expect("gate_wait");
                    }
                }
                // Return only 512 frames per call (< min_ready_frames = 4096).
                let req = (out.len() / 2).min(512);
                out[..req * 2].fill(0.5);
                req
            }
        }

        let src = Arc::new(SmallChunkGatedSource {
            hit: Mutex::new(false),
            open_flag: Mutex::new(false),
            cv: Condvar::new(),
        });
        let pf = Arc::new(PrefetchingPcmSource::new(
            Arc::clone(&src) as Arc<dyn PcmSource>
        ));

        {
            let mut hit = src.hit.lock().expect("hit");
            while !*hit {
                hit = src.cv.wait(hit).expect("wait hit");
            }
        }

        let pf_waiter = Arc::clone(&pf);
        let waiter =
            std::thread::spawn(move || pf_waiter.prime_for_play(100_000, Duration::from_secs(2)));

        // Wait until prime_for_play has posted its hint before opening the gate.
        loop {
            let g = pf.state.hint_state.lock().expect("hint");
            if g.frame == Some(100_000) {
                break;
            }
            drop(g);
            std::thread::yield_now();
        }
        {
            let mut open = src.open_flag.lock().expect("open_flag");
            *open = true;
            src.cv.notify_all();
        }

        assert!(
            waiter.join().expect("waiter join"),
            "prime_for_play must not wake before min_ready_frames (4096) are buffered"
        );
    }

    #[test]
    fn t4_timed_out_hint_inside_buffered_window_never_rewinds_playback() {
        struct Gated {
            hit: Mutex<bool>,
            open: Mutex<bool>,
            cv: Condvar,
            rereads: std::sync::atomic::AtomicUsize,
        }
        impl PcmSource for Gated {
            fn sample_rate(&self) -> u32 {
                48_000
            }
            fn channels(&self) -> u16 {
                2
            }
            fn total_frames(&self) -> u64 {
                200_000
            }
            fn read_f32(&self, start_frame: u64, out: &mut [f32]) -> usize {
                if start_frame == 4096 {
                    *self.hit.lock().expect("hit") = true;
                    self.cv.notify_all();
                    let mut open = self.open.lock().expect("open");
                    while !*open {
                        open = self.cv.wait(open).expect("wait open");
                    }
                }
                if start_frame == 2048 {
                    self.rereads.fetch_add(1, Ordering::Relaxed);
                }
                out.fill(0.25);
                out.len() / 2
            }
        }
        let src = Arc::new(Gated {
            hit: Mutex::new(false),
            open: Mutex::new(false),
            cv: Condvar::new(),
            rereads: std::sync::atomic::AtomicUsize::new(0),
        });
        let pf = PrefetchingPcmSource::new(Arc::clone(&src) as Arc<dyn PcmSource>);
        {
            let mut hit = src.hit.lock().expect("hit");
            while !*hit {
                hit = src.cv.wait(hit).expect("wait hit");
            }
        }
        // Frames 0..4096 are buffered and the worker is decoding 4096.. : frame 2048 is playable now
        // although fewer than `min_ready_frames` are buffered, so priming times out.
        assert!(!pf.prime_for_play(2048, Duration::ZERO));
        let mut out = [0.0f32; 960];
        assert_eq!(pf.read_f32(2048, &mut out), 480);
        *src.open.lock().expect("open") = true;
        src.cv.notify_all();
        let deadline = Instant::now() + Duration::from_secs(5);
        while pf.state.stream_write_pos.load(Ordering::Acquire) < 30_000 {
            assert!(Instant::now() < deadline, "worker stalled");
            std::thread::yield_now();
        }
        assert_eq!(
            src.rereads.load(Ordering::Relaxed),
            0,
            "leftover hint rewound the ring behind the playback position"
        );
        assert_eq!(pf.read_f32(2528, &mut out), 480);
    }

    #[test]
    fn media_08_cold_seek_ring_never_buffers_uncached_zeros_and_keeps_genuine_silence() {
        let bf = 4_096usize;
        let ch = 2u16;
        let mut cfg = AudioCacheConfig::new(48_000, ch, (bf * 4) as u64, 4 << 20);
        cfg.block_frames = bf;
        let cache = Arc::new(AudioCache::<i16>::new(cfg).expect("cache"));
        cache
            .put_block(0, vec![1_000i16; bf * 2].into_boxed_slice())
            .expect("put b0");

        let seek_target = (bf * 2) as u64;
        let pf = PrefetchingPcmSource::new(Arc::clone(&cache) as Arc<dyn PcmSource>);

        // Before block 2 is decoded, ring must NOT buffer fake zero placeholders.
        assert!(
            !pf.prime_for_play(seek_target, Duration::from_millis(30)),
            "uncached cold seek block must not prime as ready with zero placeholders"
        );
        assert!(
            !pf.has_buffered_frame(seek_target),
            "ring must not mark uncached cold seek frame buffered"
        );

        // Once block 2 arrives in cache, prime_for_play and read_f32 must deliver real PCM.
        cache
            .put_block(2, vec![16_384i16; bf * 2].into_boxed_slice())
            .expect("put b2 real pcm");
        assert!(
            pf.prime_for_play(seek_target, Duration::from_millis(200)),
            "cached cold seek block must prime once decoded"
        );
        let mut out = vec![0.0f32; 256 * 2];
        let got = pf.read_f32(seek_target, &mut out);
        assert_eq!(got, 256);
        assert!(
            (out[0] - 0.5).abs() < 1e-4,
            "cold seek ring retained stale zeros instead of real PCM: {}",
            out[0]
        );

        // Control: genuine decoded silence (BlockState::Exact) MUST remain valid.
        let mut sil_cfg = AudioCacheConfig::new(48_000, ch, (bf * 4) as u64, 4 << 20);
        sil_cfg.block_frames = bf;
        let sil_cache = Arc::new(AudioCache::<i16>::new(sil_cfg).expect("silence cache"));
        sil_cache
            .put_block(2, vec![0i16; bf * 2].into_boxed_slice())
            .expect("put b2 genuine silence");
        let sil_pf = PrefetchingPcmSource::new(sil_cache as Arc<dyn PcmSource>);
        assert!(
            sil_pf.prime_for_play(seek_target, Duration::from_millis(200)),
            "genuine decoded silence block must be treated as valid playable audio"
        );
        out.fill(1.0);
        let got_sil = sil_pf.read_f32(seek_target, &mut out);
        assert_eq!(got_sil, 256);
        assert!(out.iter().all(|&s| s == 0.0));
    }
}
