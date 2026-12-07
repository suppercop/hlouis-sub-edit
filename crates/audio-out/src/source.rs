//! PCM sources the output engine pulls from.

use crate::layout::{ChannelLayout, DownmixLevels};
use audio_cache::AudioCache;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering, fence};
use std::sync::{Arc, Mutex};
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
        self.read_frames(start_frame, out).unwrap_or(0)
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
            .read_frames(start_frame + done as u64, &mut scratch[..want * ch])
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
                .read_frames(start_frame + done as u64, &mut scratch[..want * ch])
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

struct PrefetchState {
    inner: Arc<dyn PcmSource>,
    ch: usize,
    cap_frames: usize,
    ring: Box<[AtomicU32]>,
    // Odd while worker is resetting/seeking ring bounds; even when consumer reads are permitted.
    active_gen: AtomicU64,
    in_read: AtomicBool,
    stream_read_pos: AtomicU64,
    stream_write_pos: AtomicU64,
    rt_seek_frame: AtomicU64,
    rt_seek_gen: AtomicU64,
    rt_ack_gen: AtomicU64,
    hint_frame: Mutex<Option<u64>>,
    stop: AtomicBool,
    worker_thread: Mutex<Option<Thread>>,
}

impl PrefetchState {
    fn unpark_worker(&self) {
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

    fn reset_ring_to(&self, target_frame: u64) {
        let cur = self.active_gen.load(Ordering::Relaxed);
        let odd = (cur + 1) | 1;
        self.active_gen.store(odd, Ordering::Release);
        fence(Ordering::SeqCst);
        while self.in_read.load(Ordering::Acquire) {
            std::hint::spin_loop();
        }
        self.stream_read_pos.store(target_frame, Ordering::Release);
        self.stream_write_pos.store(target_frame, Ordering::Release);
        self.active_gen.store(odd + 1, Ordering::Release);
    }

    fn fill_ahead(&self, scratch: &mut [f32]) -> bool {
        let read_pos = self.stream_read_pos.load(Ordering::Acquire);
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
            stream_read_pos: AtomicU64::new(0),
            stream_write_pos: AtomicU64::new(0),
            rt_seek_frame: AtomicU64::new(0),
            rt_seek_gen: AtomicU64::new(0),
            rt_ack_gen: AtomicU64::new(0),
            hint_frame: Mutex::new(None),
            stop: AtomicBool::new(false),
            worker_thread: Mutex::new(None),
        });

        let chunk_frames = 4096.min(cap_frames);
        let mut scratch = vec![0.0f32; chunk_frames * ch];
        // Prefill initial frames synchronously on construction so frame-0 playback starts with 0
        // latency even before the background thread runs its first pass.
        let _ = state.fill_ahead(&mut scratch);

        let st = Arc::clone(&state);
        let worker = thread::Builder::new()
            .name("hlouis-audio-prefetch".to_owned())
            .spawn(move || {
                if let Ok(mut guard) = st.worker_thread.lock() {
                    *guard = Some(thread::current());
                }
                while !st.stop.load(Ordering::Acquire) {
                    let rt_gen = st.rt_seek_gen.load(Ordering::Acquire);
                    if rt_gen != st.rt_ack_gen.load(Ordering::Relaxed) {
                        let target = st.rt_seek_frame.load(Ordering::Acquire);
                        st.reset_ring_to(target);
                        st.rt_ack_gen.store(rt_gen, Ordering::Release);
                    } else if let Ok(mut hint_guard) = st.hint_frame.lock()
                        && let Some(target) = hint_guard.take()
                    {
                        let r = st.stream_read_pos.load(Ordering::Acquire);
                        let w = st.stream_write_pos.load(Ordering::Acquire);
                        if target < r || target >= w {
                            st.reset_ring_to(target);
                        }
                    }

                    if st.fill_ahead(&mut scratch) {
                        continue;
                    }

                    // Re-check seek signals before parking to avoid lost wakeups.
                    let has_seek = st.rt_seek_gen.load(Ordering::Acquire)
                        != st.rt_ack_gen.load(Ordering::Relaxed)
                        || st.hint_frame.lock().is_ok_and(|g| g.is_some());
                    if has_seek || st.stop.load(Ordering::Acquire) {
                        continue;
                    }
                    let write_pos = st.stream_write_pos.load(Ordering::Acquire);
                    let total = st.inner.total_frames();
                    if write_pos < total {
                        // Cache decoding may still be arriving at `write_pos`: wake briefly.
                        thread::park_timeout(Duration::from_millis(5));
                    } else {
                        thread::park();
                    }
                }
            })
            .ok();

        Self { state, worker }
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
                let r = self.state.stream_read_pos.load(Ordering::Acquire);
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
        if start_frame >= self.state.inner.total_frames() {
            return 0;
        }

        // Wait-free RT entry guard: worker spins briefly before resetting ring if `in_read` is set.
        self.state.in_read.store(true, Ordering::SeqCst);
        let g1 = self.state.active_gen.load(Ordering::Acquire);
        if (g1 & 1) != 0
            || self.state.rt_seek_gen.load(Ordering::Acquire)
                != self.state.rt_ack_gen.load(Ordering::Acquire)
        {
            self.state.in_read.store(false, Ordering::Release);
            return 0;
        }

        let read_pos = self.state.stream_read_pos.load(Ordering::Acquire);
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
            self.state
                .stream_read_pos
                .store(start_frame + avail as u64, Ordering::Release);
            self.state.in_read.store(false, Ordering::Release);
            self.state.unpark_worker();
            return avail;
        }

        // Ring miss / un-primed seek: request worker reset off-RT without locking or I/O.
        self.state.in_read.store(false, Ordering::Release);
        self.state
            .rt_seek_frame
            .store(start_frame, Ordering::Release);
        self.state.rt_seek_gen.fetch_add(1, Ordering::Release);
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
        if let Ok(mut guard) = self.state.hint_frame.try_lock() {
            *guard = Some(start_frame);
        }
        self.state.unpark_worker();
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
}
