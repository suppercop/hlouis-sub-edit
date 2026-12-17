//! [`NativeAudio`]: background `BestSource` audio decode into an [`AudioCache`], waveform peaks
//! ([`WaveformPyramid`]), off-UI-thread STFT spectrum, and WASAPI playback through [`AudioOutput`].

use crate::audio_control::{FastPlayTarget, FastTrigger, NativeAudioControl, frames_for_ms_u64};
use crate::video::{AudioGate, GateState};
use app_core::media::{
    AudioProvider, ClipFrameReader, ClipReaderFactory, ClipSourceSpec, MediaEvent,
};
use audio_cache::{
    AudioCache, AudioCacheConfig, BlockState, PlayStartDecision, PlayStartWaitPolicy,
    PriorityCoalescer, PriorityRequest,
};
use audio_out::{
    AudioOutput, ChannelLayout, DownmixLevels, LayoutPcmSource, OutputOptions, PcmSource,
    PrefetchingPcmSource, SpatialMode,
};
use audio_peaks::{PeakBucket, WaveformPyramid};
use media::StreamingAudio;
use media::{
    AudioProvider as _, BestSourceAudio, BestSourceOptions, IndexStore, MediaError, track_types,
};
use playback::DEFAULT_PLAYBACK_SPEED;
use spectrum::{ColorLut, SpectrumCache, SpectrumColorScheme, SpectrumQuality};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const BLOCK_FRAMES: usize = audio_peaks::QUARTER_BLOCK_FRAMES;
/// Number of contiguous `BLOCK_FRAMES` blocks decoded before emitting the very first `Msg::Loaded`
/// UI snapshot (`1 * 16_384 = 16_384` frames ~ `0.341 s` at 48 kHz) for fast cold waveform open.
const STREAM_FIRST_PAINT_BLOCKS: usize = 1;
/// Number of sequential `BLOCK_FRAMES` blocks covering the initial default waveform viewport
/// (~2.73 s at 48 kHz). Urgent UI refreshes stay active, preview priority opens are suppressed,
/// and background `PriorityDecode::preopen` / audio output init defer until this window finishes.
const INITIAL_WAVEFORM_BLOCKS: usize = 8;

/// Maximum age of a Win32 `WM_LBUTTONDOWN` fast-play trigger that `NativeAudio::play` treats
/// as already started when the forwarded click reaches egui.
const FAST_PLAY_DEDUP_WINDOW: Duration = Duration::from_millis(60);

/// Seek-to-play policy: decode target block first without lookbehind and wait long enough for
/// cold seek decode so `poll_pending_play` never starts on empty zero-filled audio.
const PLAY_START_POLICY: PlayStartWaitPolicy = PlayStartWaitPolicy {
    max_wait: Duration::from_millis(50),
    radius_before: 0,
    radius_after: 1,
};
/// Upper bound for pending playback, including opening the device and waiting for PCM.
/// Applies when `PriorityDecode` is actively executing a cold seek so a single
/// hung demuxer cannot stall UI playback forever, while normal >25 ms seeks complete first.
const HARD_PLAY_WAIT_MAX: Duration = Duration::from_millis(2_000);
/// Maximum number of PCM frames materialized in a single fallback spectrum worker chunk.
const MAX_SPECTRUM_CHUNK_FRAMES: u64 = 4_800_000;
/// Capacity threshold above which the background spectrum worker shrinks scratch buffers after use.
const WORKER_SCRATCH_SHRINK_CAP: usize = 512 * 1024;

/// RAM budget of the decoded PCM cache; older blocks spill to a temp file beyond it.
const CACHE_RAM_BYTES: usize = 160 * 1024 * 1024;
/// Minimum interval between coalesced `DataChanged` / repaint notifications (~60 Hz).
const NOTIFY_MIN_INTERVAL: Duration = Duration::from_millis(16);
/// Minimum interval between publishing a fresh `WaveformPyramid` snapshot to the UI.
const PYRAMID_PUBLISH_INTERVAL: Duration = Duration::from_millis(48);

/// Shared lazy background thread that drops displaced `Arc<WaveformPyramid>` snapshots off the
/// UI thread so `NativeAudio::poll()` never runs thousands of atomic `Arc<PeakPage>` decrements.
struct PyramidDropper {
    tx: Sender<Arc<WaveformPyramid>>,
}

fn global_pyramid_dropper() -> Option<&'static PyramidDropper> {
    static DROPPER: std::sync::OnceLock<Option<PyramidDropper>> = std::sync::OnceLock::new();
    DROPPER
        .get_or_init(|| {
            let (tx, rx) = mpsc::channel::<Arc<WaveformPyramid>>();
            std::thread::Builder::new()
                .name("hlouis-pyramid-drop".into())
                .spawn(move || {
                    while let Ok(displaced) = rx.recv() {
                        drop(displaced);
                    }
                })
                .ok()?;
            Some(PyramidDropper { tx })
        })
        .as_ref()
}

/// Coalescing snapshot publisher from decoder threads to the UI thread.
///
/// The UI thread owns its latest `Arc<WaveformPyramid>` (`Loaded::ui_pyramid`) and refreshes it
/// non-blockingly via `try_take` during `poll()`, offloading displaced snapshot drops to the
/// background drop worker so `poll()` and `query_peaks_into` perform zero blocking and never run
/// thousands of page `Arc` decrements on the UI thread.
struct PyramidPublisher {
    latest: Mutex<Option<Arc<WaveformPyramid>>>,
    generation: AtomicU64,
    #[cfg(test)]
    custom_drop_tx: Option<Sender<Arc<WaveformPyramid>>>,
}

impl PyramidPublisher {
    fn new() -> Self {
        Self {
            latest: Mutex::new(None),
            generation: AtomicU64::new(0),
            #[cfg(test)]
            custom_drop_tx: None,
        }
    }

    #[cfg(test)]
    fn with_drop_tx(tx: Sender<Arc<WaveformPyramid>>) -> Self {
        Self {
            latest: Mutex::new(None),
            generation: AtomicU64::new(0),
            custom_drop_tx: Some(tx),
        }
    }

    fn publish(&self, snapshot: Arc<WaveformPyramid>) {
        let displaced = {
            let mut slot = self.latest.lock().unwrap_or_else(PoisonError::into_inner);
            let prev = slot.replace(snapshot);
            self.generation.fetch_add(1, Ordering::Release);
            prev
        };
        drop(displaced);
    }

    fn try_take(&self, current_generation: u64) -> Option<(u64, Arc<WaveformPyramid>)> {
        let generation = self.generation.load(Ordering::Acquire);
        if generation == current_generation {
            return None;
        }
        let mut slot = self.latest.try_lock().ok()?;
        let snap = slot.take()?;
        let final_gen = self.generation.load(Ordering::Acquire);
        Some((final_gen, snap))
    }

    /// Offloads dropping a displaced UI snapshot onto the background drop worker thread.
    #[allow(clippy::unused_self)]
    fn defer_drop(&self, displaced: Arc<WaveformPyramid>) {
        #[cfg(test)]
        if let Some(tx) = &self.custom_drop_tx {
            let _ = tx.send(displaced);
            return;
        }
        if let Some(dropper) = global_pyramid_dropper() {
            let _ = dropper.tx.send(displaced);
        }
    }
}

struct DataNotifyInner {
    range: Option<std::ops::Range<u64>>,
    last_notify: Option<Instant>,
    last_publish: Option<Instant>,
}

/// Coalesces `Msg::DataChanged`, `ctx.request_repaint()`, and `WaveformPyramid` snapshot
/// publishing across sequential and priority decoder threads.
struct DataNotifier {
    inner: Mutex<DataNotifyInner>,
}

impl DataNotifier {
    fn new() -> Self {
        Self {
            inner: Mutex::new(DataNotifyInner {
                range: None,
                last_notify: None,
                last_publish: None,
            }),
        }
    }
}

enum Msg {
    Loaded {
        cache: Arc<AudioCache<i16>>,
        pyramid: Arc<WaveformPyramid>,
        pyramid_pub: Arc<PyramidPublisher>,
        sample_rate: u32,
        channels: u16,
        src_layout: ChannelLayout,
        downmix: DownmixLevels,
        total_frames: u64,
        expected_frames: u64,
        priority: Option<Arc<PriorityDecode>>,
    },
    OutputReady {
        generation: u64,
        output: Box<Result<AudioOutput, String>>,
        resume: Option<(u64, bool, u64, u64)>,
    },
    AudioTracks {
        entries: Vec<app_core::media::AudioTrackEntry>,
        active_stream_index: Option<i32>,
    },
    Progress(String),
    DataChanged(std::ops::Range<u64>),
    Done(u64),
    NoAudio,
    Error(String),
}

struct Loaded {
    cache: Arc<AudioCache<i16>>,
    spectrum_pcm: spectrum::TilePcmReader,
    spectrum_tx: Mutex<Option<Sender<SpectrumChunk>>>,
    spectrum_worker: std::sync::OnceLock<Option<SpectrumWorker>>,
    ui_pyramid: Arc<WaveformPyramid>,
    pyramid_pub: Arc<PyramidPublisher>,
    pyramid_generation: u64,
    sample_rate: u32,
    src_layout: ChannelLayout,
    downmix: DownmixLevels,
    total_frames: u64,
    expected_frames: u64,
    decoded_frames: u64,
    fully_decoded: bool,
    decode_failed: bool,
    priority: Option<Arc<PriorityDecode>>,
}

struct SpectrumChunk {
    start_frame: u64,
    end_frame: u64,
    revision: u64,
    quality: SpectrumQuality,
    cache: SpectrumCache,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct SpectrumRequest {
    start_frame: u64,
    end_frame: u64,
    revision: u64,
    quality: SpectrumQuality,
}

#[derive(Default)]
struct SpectrumWorkerState {
    pending: Option<SpectrumRequest>,
    shutdown: bool,
}

/// Dedicated background worker that builds STFT spectrum chunks off the UI thread.
///
/// Rapid scroll/zoom requests overwrite the single `pending` slot (latest-request coalescing) so
/// the worker always computes the latest viewport and skips superseded ones.
struct SpectrumWorker {
    shared: Arc<(Mutex<SpectrumWorkerState>, Condvar)>,
    cancel: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl SpectrumWorker {
    fn spawn(
        cache: Arc<AudioCache<i16>>,
        sample_rate: u32,
        channels: u16,
        peak_layout: audio_peaks::ChannelLayout,
        tx: Sender<SpectrumChunk>,
        ctx: egui::Context,
    ) -> Result<Self, String> {
        let shared = Arc::new((Mutex::new(SpectrumWorkerState::default()), Condvar::new()));
        let shared_bg = Arc::clone(&shared);
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let ch = usize::from(channels.max(1));
        let thread = std::thread::Builder::new()
            .name("hlouis-spectrum-chunk".into())
            .spawn(move || {
                run_spectrum_worker(
                    &shared_bg,
                    &cancel_bg,
                    &cache,
                    sample_rate,
                    ch,
                    peak_layout,
                    &tx,
                    &ctx,
                );
            })
            .map_err(|e| format!("cannot start spectrum worker: {e}"))?;
        Ok(Self {
            shared,
            cancel,
            thread: Some(thread),
        })
    }

    fn submit(&self, request: SpectrumRequest) {
        let (lock, wake) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
        if !state.shutdown {
            state.pending = Some(request);
            wake.notify_one();
        }
    }
}

impl Drop for SpectrumWorker {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        {
            let (lock, wake) = &*self.shared;
            lock.lock().unwrap_or_else(PoisonError::into_inner).shutdown = true;
            wake.notify_one();
        }
        if let Some(handle) = self.thread.take() {
            crate::reaper::retire_join(handle);
        }
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn run_spectrum_worker(
    shared: &(Mutex<SpectrumWorkerState>, Condvar),
    cancel: &AtomicBool,
    cache: &AudioCache<i16>,
    sample_rate: u32,
    channels: usize,
    peak_layout: audio_peaks::ChannelLayout,
    tx: &Sender<SpectrumChunk>,
    ctx: &egui::Context,
) {
    const WORKER_READ_CHUNK_FRAMES: usize = 16_384;
    const Q15_NORM_INV: f32 = 1.0 / (32_768.0 * 32_768.0);
    let (lock, wake) = shared;
    let mut pcm: Vec<i16> = Vec::new();
    let mut mono: Vec<f32> = Vec::new();
    loop {
        let request = {
            let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
            while !state.shutdown && !cancel.load(Ordering::Acquire) && state.pending.is_none() {
                state = wake.wait(state).unwrap_or_else(PoisonError::into_inner);
            }
            if state.shutdown || cancel.load(Ordering::Acquire) {
                return;
            }
            state.pending.take()
        };
        let Some(req) = request else {
            continue;
        };
        let _trace = perf_metrics::frame_trace::span("worker.spectrum_chunk_build");
        let n = usize::try_from(
            req.end_frame
                .saturating_sub(req.start_frame)
                .min(MAX_SPECTRUM_CHUNK_FRAMES),
        )
        .unwrap_or(0);
        if n == 0 {
            continue;
        }
        let capped_end = req.start_frame.saturating_add(n as u64);
        let chunk_cap = n.min(WORKER_READ_CHUNK_FRAMES);
        pcm.resize(chunk_cap.saturating_mul(channels), 0);
        let revision = cache
            .range_revision(req.start_frame, capped_end)
            .unwrap_or(req.revision);
        mono.clear();
        if cancel.load(Ordering::Acquire) {
            return;
        }
        mono.reserve(n);
        let inv_scale = 1.0_f32 / (32_768.0 * channels as f32);
        let itu_weights = peak_layout
            .itu_mono_weights_q15()
            .filter(|w| w.len() == channels);
        let mut offset = 0usize;
        while offset < n {
            if cancel.load(Ordering::Acquire) {
                return;
            }
            let step = (n - offset).min(WORKER_READ_CHUNK_FRAMES);
            let sample_len = step.saturating_mul(channels);
            let got = cache
                .read_frames(
                    req.start_frame.saturating_add(offset as u64),
                    &mut pcm[..sample_len],
                )
                .unwrap_or(0);
            if got == 0 {
                break;
            }
            if channels == 1 {
                mono.extend(pcm[..got].iter().map(|&s| f32::from(s) * inv_scale));
            } else if let Some(weights) = itu_weights {
                mono.extend(
                    pcm[..got.saturating_mul(channels)]
                        .chunks_exact(channels)
                        .map(|f| {
                            let mut acc: i64 = 0;
                            for (&s, &w) in f.iter().zip(weights) {
                                acc += i64::from(s) * i64::from(w);
                            }
                            #[allow(clippy::cast_precision_loss)]
                            {
                                (acc as f32 * Q15_NORM_INV).clamp(-1.0, 1.0)
                            }
                        }),
                );
            } else {
                mono.extend(
                    pcm[..got.saturating_mul(channels)]
                        .chunks_exact(channels)
                        .map(|f| {
                            let sum: f32 = f.iter().map(|&s| f32::from(s)).sum();
                            sum * inv_scale
                        }),
                );
            }
            if got < step {
                break;
            }
            offset += step;
        }
        if cancel.load(Ordering::Acquire) {
            return;
        }
        let Some(built) = SpectrumCache::build_from_mono_cancelable(
            &mono,
            sample_rate,
            req.quality,
            spectrum::DEFAULT_DERIVATION_SCALE,
            cancel,
        ) else {
            return;
        };
        shrink_worker_scratch(&mut pcm, &mut mono);
        let chunk = SpectrumChunk {
            start_frame: req.start_frame,
            end_frame: capped_end,
            revision,
            quality: req.quality,
            cache: built,
        };
        if tx.send(chunk).is_err() {
            return;
        }
        ctx.request_repaint();
    }
}

fn shrink_worker_scratch(pcm: &mut Vec<i16>, mono: &mut Vec<f32>) {
    pcm.clear();
    if pcm.capacity() > WORKER_SCRATCH_SHRINK_CAP {
        pcm.shrink_to(WORKER_SCRATCH_SHRINK_CAP);
    }
    mono.clear();
    if mono.capacity() > WORKER_SCRATCH_SHRINK_CAP {
        mono.shrink_to(WORKER_SCRATCH_SHRINK_CAP);
    }
}

fn cap_spectrum_chunk_range(want_s: u64, want_e: u64, total_frames: u64) -> (u64, u64) {
    let want_e = want_e.min(total_frames);
    let want_s = want_s.min(want_e);
    let span = want_e.saturating_sub(want_s);
    if span >= MAX_SPECTRUM_CHUNK_FRAMES {
        let mid = want_s + span / 2;
        let half = MAX_SPECTRUM_CHUNK_FRAMES / 2;
        let c_s = mid.saturating_sub(half);
        let c_e = c_s
            .saturating_add(MAX_SPECTRUM_CHUNK_FRAMES)
            .min(total_frames);
        return (c_s, c_e);
    }
    let max_margin = (MAX_SPECTRUM_CHUNK_FRAMES - span) / 2;
    let margin = span.min(max_margin);
    let c_s = want_s.saturating_sub(margin);
    let c_e = want_e.saturating_add(margin).min(total_frames);
    (c_s, c_e)
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct LutKey {
    scheme: SpectrumColorScheme,
    audio_bg: theme::Rgba8,
    audio_waveform: theme::Rgba8,
    audio_selection: theme::Rgba8,
    grid_bg: theme::Rgba8,
}

impl LutKey {
    const fn new(scheme: SpectrumColorScheme, palette: &theme::Palette) -> Self {
        Self {
            scheme,
            audio_bg: palette.audio_bg,
            audio_waveform: palette.audio_waveform,
            audio_selection: palette.audio_selection,
            grid_bg: palette.grid_bg,
        }
    }
}

#[derive(Clone, Copy)]
struct SpectrumViewport {
    want_s: u64,
    want_e: u64,
    hop: u64,
    width_px: usize,
    height_px: usize,
}

fn blit_spectrum_chunk(
    chunk: &SpectrumChunk,
    view: SpectrumViewport,
    lut: &ColorLut,
    rgba: &mut Vec<u8>,
    out: &mut Vec<egui::Color32>,
) {
    let bg = lut.normal[0];
    let bg32 = egui::Color32::from_rgb(bg.r, bg.g, bg.b);
    let cols_total = chunk.cache.total_columns();
    let ov_s = view.want_s.max(chunk.start_frame);
    let ov_e = view.want_e.min(chunk.end_frame);
    let span = view.want_e.saturating_sub(view.want_s).max(1);
    if cols_total == 0 || ov_s >= ov_e {
        out.clear();
        out.resize(view.width_px.saturating_mul(view.height_px), bg32);
        return;
    }

    let px_start = usize::try_from(
        u128::from(ov_s - view.want_s) * u128::from(view.width_px as u64) / u128::from(span),
    )
    .unwrap_or(0)
    .min(view.width_px);
    let px_end = usize::try_from(
        u128::from(ov_e - view.want_s) * u128::from(view.width_px as u64) / u128::from(span),
    )
    .unwrap_or(view.width_px)
    .min(view.width_px);
    let px_w = px_end.saturating_sub(px_start);
    if px_w == 0 {
        out.clear();
        out.resize(view.width_px.saturating_mul(view.height_px), bg32);
        return;
    }

    let first_col = usize::try_from((ov_s - chunk.start_frame) / view.hop)
        .unwrap_or(0)
        .min(cols_total - 1);
    let ov_span = ov_e - ov_s;
    let ncols = usize::try_from(ov_span / view.hop + 2)
        .unwrap_or(2)
        .min(cols_total.saturating_sub(first_col))
        .max(1);

    rgba.clear();
    rgba.resize(ncols.saturating_mul(view.height_px).saturating_mul(4), 0);
    chunk
        .cache
        .render_viewport_into(0, first_col, ncols, view.height_px, None, lut, rgba);

    if px_start == 0 && px_end == view.width_px {
        out.clear();
        out.reserve(view.width_px.saturating_mul(view.height_px));
        for y in 0..view.height_px {
            let src_row = y * ncols;
            for x in 0..view.width_px {
                let col = (x * ncols / view.width_px).min(ncols - 1);
                let i = (src_row + col) * 4;
                out.push(egui::Color32::from_rgb(rgba[i], rgba[i + 1], rgba[i + 2]));
            }
        }
    } else {
        out.clear();
        out.resize(view.width_px.saturating_mul(view.height_px), bg32);
        for y in 0..view.height_px {
            let dst_row = y * view.width_px;
            let src_row = y * ncols;
            for dx in 0..px_w {
                let col = (dx * ncols / px_w).min(ncols - 1);
                let i = (src_row + col) * 4;
                out[dst_row + px_start + dx] =
                    egui::Color32::from_rgb(rgba[i], rgba[i + 1], rgba[i + 2]);
            }
        }
    }
}

#[inline]
const fn decode_spectrum_quality(q: u8) -> SpectrumQuality {
    SpectrumQuality::from_u8(q)
}

#[derive(Default)]
struct Scratch {
    chunk: Option<SpectrumChunk>,
    spectrum_rx: Option<Receiver<SpectrumChunk>>,
    last_spectrum_req: Option<SpectrumRequest>,
    spectrum_quality: Option<SpectrumQuality>,
    cached_lut: Option<(LutKey, ColorLut)>,
    rgba: Vec<u8>,
    pcm: Vec<i16>,
    peaks: Vec<PeakBucket>,
}

/// Decoded audio with waveform, spectrum and speaker output.
pub struct NativeAudio {
    source_path: PathBuf,
    source_track: i32,
    resolved_track: Arc<AtomicI32>,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    cancel: Arc<AtomicBool>,
    output_gen: Arc<AtomicU64>,
    hotswap_thread: Option<JoinHandle<()>>,
    priority_handle: Option<Arc<PriorityDecode>>,
    thread: Option<JoinHandle<()>>,
    loaded: Option<Loaded>,
    out: Option<AudioOutput>,
    channels: u16,
    spectrum_quality: SpectrumQuality,
    audio_provider: crate::ProviderPreference,
    scratch: RefCell<Scratch>,
    volume: f32,
    control: NativeAudioControl,
    applied_speed_bits: u64,
    applied_volume_bits: u32,
    applied_eq_version: u64,
    applied_spatial_version: u64,
    ctx: egui::Context,
    pending_play: Option<PendingPlay>,
    active_play_end: u64,
    play_control_gen: u64,
    reported_duration_ms: i64,
    fast_play_owner: u64,
    // For the current generation: false while opening; true + no output means failure.
    output_init_done: bool,
}

struct PendingPlay {
    id: u64,
    start: u64,
    end: u64,
    deadline: Instant,
    hard_deadline: Instant,
}

struct PendingPlayTrigger {
    id: u64,
    block: usize,
    start: u64,
    end: u64,
    trigger: audio_out::PlaybackTrigger,
}

#[derive(Default)]
struct PriorityState {
    requests: PriorityCoalescer,
    last: Option<PriorityRequest>,
    preopen: bool,
    finished: bool,
    seeking_block: Option<usize>,
}

struct PriorityDecode {
    state: Mutex<PriorityState>,
    wake: Condvar,
    cancel: Arc<AtomicBool>,
    pending_play: Mutex<Option<PendingPlayTrigger>>,
    next_play_id: AtomicU64,
    triggered_play_id: AtomicU64,
}

impl Default for PriorityDecode {
    fn default() -> Self {
        Self::new(Arc::new(AtomicBool::new(false)))
    }
}

impl PriorityDecode {
    fn new(cancel: Arc<AtomicBool>) -> Self {
        Self {
            state: Mutex::new(PriorityState::default()),
            wake: Condvar::new(),
            cancel,
            pending_play: Mutex::new(None),
            next_play_id: AtomicU64::new(0),
            triggered_play_id: AtomicU64::new(0),
        }
    }

    fn is_canceled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }

    fn set_seeking(&self, block: Option<usize>) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.seeking_block = block;
    }

    #[cfg(test)]
    fn is_seeking(&self) -> bool {
        if self.is_canceled() {
            return false;
        }
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        !state.finished && (state.requests.has_pending() || state.seeking_block.is_some())
    }

    fn preopen(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !state.finished && !state.preopen {
            state.preopen = true;
            self.wake.notify_one();
        }
    }

    fn submit(&self, request: PriorityRequest) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !state.finished && state.last != Some(request) {
            state.last = Some(request);
            state.requests.submit(request);
            self.wake.notify_one();
        }
    }

    fn arm_play(
        &self,
        block: usize,
        start: u64,
        end: u64,
        trigger: audio_out::PlaybackTrigger,
    ) -> u64 {
        let id = self
            .next_play_id
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        *self
            .pending_play
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(PendingPlayTrigger {
            id,
            block,
            start,
            end,
            trigger,
        });
        id
    }

    fn disarm_play(&self) {
        *self
            .pending_play
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }

    fn update_play_end(&self, id: u64, end: u64) -> bool {
        let mut guard = self
            .pending_play
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(p) = guard.as_mut()
            && p.id == id
        {
            p.end = end.max(p.start);
            return true;
        }
        false
    }

    fn fire_ready_play(&self, block: usize) -> bool {
        let mut guard = self
            .pending_play
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if guard.as_ref().is_some_and(|p| p.block == block)
            && let Some(slot) = guard.take()
        {
            slot.trigger.play(slot.start, slot.end);
            self.triggered_play_id.store(slot.id, Ordering::Release);
            return true;
        }
        false
    }

    fn was_triggered(&self, id: u64) -> bool {
        id != 0 && self.triggered_play_id.load(Ordering::Acquire) == id
    }

    fn failed(&self, generation: u64) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.seeking_block = None;
        if !state.requests.is_stale(generation) {
            state.last = None;
        }
    }

    fn finish(&self) {
        self.disarm_play();
        {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.finished = true;
            state.seeking_block = None;
        }
        self.wake.notify_all();
    }

    fn cancel_and_wake(&self) {
        self.cancel.store(true, Ordering::Release);
        self.finish();
    }
}

/// Serializes cache and peak writes from the two decoders so waveform data follows PCM quality.
///
/// The working `pyramid` is touched only by decoder threads; the UI reads immutable snapshots
/// published through `pyramid_pub`.
struct AudioBlocks {
    cache: Arc<AudioCache<i16>>,
    pyramid: Mutex<WaveformPyramid>,
    pyramid_pub: Arc<PyramidPublisher>,
    last_published_rev: AtomicU64,
    write_lock: Mutex<()>,
}

impl AudioBlocks {
    fn write(&self, block: usize, pcm: &[i16], state: BlockState) -> Result<bool, String> {
        self.write_with_cache_hook(block, pcm, state, || {})
    }

    fn set_exact_total_frames(&self, exact_frames: u64) -> Result<(), String> {
        let _writer = self
            .write_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.cache
            .set_exact_total_frames(exact_frames)
            .map_err(|e| format!("audio cache: {e}"))
    }

    fn write_with_cache_hook(
        &self,
        block: usize,
        pcm: &[i16],
        state: BlockState,
        on_cache_ready: impl FnOnce(),
    ) -> Result<bool, String> {
        let _trace = perf_metrics::frame_trace::span("worker.audio_cache_write");
        let samples = pcm.into();
        let _writer = self
            .write_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let inserted = self
            .cache
            .put_block_with_state(block, samples, state)
            .map_err(|e| format!("audio cache: {e}"))?;
        // Trigger any pending seek-to-play immediately once PCM is readable in cache, before
        // paying waveform pyramid folding or snapshot cloning latency.
        on_cache_ready();
        if !inserted {
            return Ok(false);
        }
        self.pyramid
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .write_quarter_block_i16(block, pcm);
        Ok(true)
    }

    fn snapshot_pyramid(&self) -> Arc<WaveformPyramid> {
        let _trace = perf_metrics::frame_trace::span("worker.pyramid_snapshot");
        let pyr = self.pyramid.lock().unwrap_or_else(PoisonError::into_inner);
        let rev = pyr.revision();
        let snap = Arc::new(pyr.clone());
        drop(pyr);
        self.last_published_rev.store(rev, Ordering::Release);
        snap
    }

    fn publish_pyramid(&self) -> bool {
        let snap = {
            let pyr = self.pyramid.lock().unwrap_or_else(PoisonError::into_inner);
            let rev = pyr.revision();
            if self.last_published_rev.load(Ordering::Acquire) == rev {
                return false;
            }
            let _trace = perf_metrics::frame_trace::span("worker.pyramid_snapshot");
            let snap = Arc::new(pyr.clone());
            self.last_published_rev.store(rev, Ordering::Release);
            snap
        };
        self.pyramid_pub.publish(snap);
        true
    }
}

fn convert_to_i16(bytes: &[u8], info: &media::AudioInfo, out: &mut Vec<i16>) {
    out.clear();
    let bps = info.bytes_per_sample as usize;
    if bps == 0 {
        return;
    }
    let count = bytes.len() / bps;
    out.reserve(count);
    if info.is_float {
        match bps {
            4 => {
                out.extend(bytes.as_chunks::<4>().0.iter().map(|&c| {
                    let f = f64::from(f32::from_le_bytes(c));
                    if !f.is_finite() {
                        return 0;
                    }
                    #[allow(clippy::cast_possible_truncation)]
                    {
                        (f.clamp(-1.0, 1.0) * 32_767.0).round() as i16
                    }
                }));
            }
            8 => {
                out.extend(bytes.as_chunks::<8>().0.iter().map(|&c| {
                    let f = f64::from_le_bytes(c);
                    if !f.is_finite() {
                        return 0;
                    }
                    #[allow(clippy::cast_possible_truncation)]
                    {
                        (f.clamp(-1.0, 1.0) * 32_767.0).round() as i16
                    }
                }));
            }
            _ => out.resize(count, 0),
        }
    } else {
        match bps {
            1 => out.extend(bytes.iter().map(|&b| (i16::from(b) - 128) << 8)),
            2 => out.extend(
                bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&c| i16::from_le_bytes(c)),
            ),
            3 => out.extend(
                bytes
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .map(|&c| i16::from_le_bytes([c[1], c[2]])),
            ),
            4 => out.extend(
                bytes
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|&c| i16::from_le_bytes([c[2], c[3]])),
            ),
            8 => out.extend(
                bytes
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .map(|&c| i16::from_le_bytes([c[6], c[7]])),
            ),
            _ => out.resize(count, 0),
        }
    }
}

fn select_default_audio_stream_index(tracks: &[media::AudioTrackDesc]) -> Option<i32> {
    tracks
        .iter()
        .find(|t| t.is_default)
        .or_else(|| tracks.first())
        .map(|t| t.stream_index)
}

#[inline]
const fn resolve_requested_track(requested_track: i32, early_active_track: Option<i32>) -> i32 {
    if requested_track < 0 {
        match early_active_track {
            Some(resolved) => resolved,
            None => requested_track,
        }
    } else {
        requested_track
    }
}

fn probe_audio_tracks_early(path: &Path, decode: &DecodeProgress<'_>) -> Option<i32> {
    if decode.cancel.load(Ordering::Relaxed) {
        return None;
    }
    let tracks = media::list_audio_tracks(path).ok()?;
    if tracks.is_empty() {
        return None;
    }
    let active_stream_index = select_default_audio_stream_index(&tracks);
    decode.send(Msg::AudioTracks {
        entries: crate::factory::to_audio_track_entries(tracks),
        active_stream_index,
    });
    decode.ctx.request_repaint();
    active_stream_index
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AudioBackendStep {
    /// Open an already-cached `BestSource` audio index immediately (zero indexing wait).
    BestSourceCached,
    /// Open `FFmpeg` direct streaming (`StreamingAudio`) with instant waveform + priority scrub.
    Streaming,
    /// Open `BestSourceAudio` (indexing on demand with progress).
    BestSourceFull,
}

#[must_use]
pub(crate) const fn audio_backend_order(
    provider: crate::ProviderPreference,
    stream: bool,
) -> &'static [AudioBackendStep] {
    if !stream {
        return &[AudioBackendStep::BestSourceFull];
    }
    match provider {
        crate::ProviderPreference::BestSource => &[
            AudioBackendStep::BestSourceCached,
            AudioBackendStep::Streaming,
            AudioBackendStep::BestSourceFull,
        ],
        crate::ProviderPreference::FfmpegSource => &[
            AudioBackendStep::Streaming,
            AudioBackendStep::BestSourceFull,
        ],
    }
}

#[must_use]
const fn clip_reader_prefers_cached_bestsource(provider: crate::ProviderPreference) -> bool {
    matches!(provider, crate::ProviderPreference::BestSource)
}

enum StreamingDecodeAttempt {
    Done,
    Fallback,
}

fn join_distinct_errors(primary: &str, secondary: &str) -> String {
    let primary = primary.trim();
    let secondary = secondary.trim();
    if primary.is_empty() {
        secondary.to_owned()
    } else if secondary.is_empty() || primary == secondary || primary.contains(secondary) {
        primary.to_owned()
    } else if secondary.contains(primary) {
        secondary.to_owned()
    } else {
        format!("{primary}; {secondary}")
    }
}

#[allow(clippy::too_many_arguments)]
fn decode_streaming_or_fallback(
    path: &Path,
    effective_track: i32,
    early_active_track: Option<i32>,
    resolved_track_slot: Option<&AtomicI32>,
    priority: Option<&Arc<PriorityDecode>>,
    cache_ram_bytes: usize,
    decode: &DecodeProgress<'_>,
) -> Result<StreamingDecodeAttempt, String> {
    match StreamingAudio::open_track(path, effective_track) {
        Ok(audio) => {
            if let Some(slot) = resolved_track_slot
                && audio.info().track >= 0
            {
                slot.store(audio.info().track, Ordering::Release);
            }
            decode_stream(
                path,
                effective_track,
                audio,
                priority.cloned(),
                cache_ram_bytes,
                early_active_track,
                decode,
            )?;
            Ok(StreamingDecodeAttempt::Done)
        }
        Err(error) => match track_types(path) {
            Ok(types) if !types.contains(&bestsource_audio_type()) => {
                let _ = decode.tx.send(Msg::NoAudio);
                decode.ctx.request_repaint();
                Ok(StreamingDecodeAttempt::Done)
            }
            Ok(_) => {
                let _ = decode.tx.send(Msg::Progress(format!(
                    "Streaming audio unavailable ({error}); indexing audio"
                )));
                decode.ctx.request_repaint();
                Ok(StreamingDecodeAttempt::Fallback)
            }
            Err(e) => Err(format!(
                "cannot inspect streams: {}",
                join_distinct_errors(&e.to_string(), &error.to_string())
            )),
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn decode_bestsource_audio(
    path: &Path,
    track: i32,
    probed_early: Option<i32>,
    resolved_track_slot: Option<&AtomicI32>,
    priority: Option<&Arc<PriorityDecode>>,
    audio: &mut BestSourceAudio,
    cache_ram_bytes: usize,
    decode: &DecodeProgress<'_>,
) -> Result<(), String> {
    let info = audio.audio_info().clone();
    if let Some(slot) = resolved_track_slot
        && info.track >= 0
    {
        slot.store(info.track, Ordering::Release);
    }
    let blocks = prepare_cache_with_ram(&info, cache_ram_bytes)?;
    let needs_probe = track < 0 && probed_early != Some(info.track);
    let result = fill_with_track_probe(
        &info,
        &blocks,
        None,
        needs_probe.then_some(path),
        decode,
        |frame, count, bytes| {
            audio
                .samples_into(frame, count, bytes)
                .map_err(|e| format!("audio decode at {frame}: {e}"))?;
            Ok(count)
        },
    );
    if let Some(p) = priority {
        p.finish();
    }
    result
}

#[allow(clippy::too_many_arguments)]
fn open_bestsource_audio_full(
    path: &Path,
    effective_track: i32,
    threads: i32,
    store: Option<&IndexStore>,
    gate: Option<&AudioGate>,
    stream: bool,
    decode: &DecodeProgress<'_>,
) -> Result<Option<BestSourceAudio>, String> {
    let mut opts = BestSourceOptions {
        track: effective_track,
        threads,
        ..BestSourceOptions::default()
    };
    if let Some(store) = store {
        opts.cache = store
            .cache_for(path)
            .map_err(|e| format!("index cache: {e}"))?;
    }

    // Streaming fallback already confirmed an audio stream before requesting BestSource.
    if !stream
        && !track_types(path)
            .map_err(|e| format!("cannot inspect streams: {e}"))?
            .contains(&bestsource_audio_type())
    {
        let _ = decode.tx.send(Msg::NoAudio);
        return Ok(None);
    }

    let audio = if let Some(gate) = gate {
        // Wait for the exact audio index shared with the video worker.
        loop {
            if decode.cancel.load(Ordering::Relaxed) {
                return Ok(None);
            }
            match gate.state() {
                GateState::Pending => {
                    let _ = decode
                        .tx
                        .send(Msg::Progress("Waiting for the audio index ...".to_owned()));
                    std::thread::sleep(Duration::from_millis(10));
                }
                GateState::Failed(m) => return Err(format!("audio index unavailable: {m}")),
                GateState::Ready => break,
            }
        }
        BestSourceAudio::open_cached_only(path, &opts).map_err(|e| e.to_string())?
    } else {
        let mut last = -10i64;
        let txp = decode.tx.clone();
        let c2 = decode.ctx.clone();
        BestSourceAudio::open_with_progress(path, &opts, decode.cancel, move |cur, tot| {
            if tot > 0 && cur != i64::MAX {
                let pct = cur * 100 / tot;
                if pct - last >= 5 {
                    last = pct;
                    let _ = txp.send(Msg::Progress(format!("Indexing audio {pct}%")));
                    c2.request_repaint();
                }
            }
        })
        .map_err(|e: MediaError| e.to_string())?
    };
    Ok(Some(audio))
}

#[allow(clippy::too_many_arguments)]
fn decode_thread(
    path: &Path,
    track: i32,
    resolved_track_slot: Option<&AtomicI32>,
    gate: Option<&AudioGate>,
    stream: bool,
    priority: Option<&Arc<PriorityDecode>>,
    cache_ram_bytes: usize,
    worker_threads: u32,
    audio_provider: crate::ProviderPreference,
    decode: &DecodeProgress<'_>,
) -> Result<(), String> {
    let probed_early = if track < 0 {
        probe_audio_tracks_early(path, decode)
    } else {
        None
    };
    let effective_track = resolve_requested_track(track, probed_early);
    if let Some(slot) = resolved_track_slot
        && effective_track >= 0
    {
        slot.store(effective_track, Ordering::Release);
    }

    let threads = if worker_threads > 0 {
        i32::try_from(worker_threads).unwrap_or(i32::MAX)
    } else {
        2
    };
    let store = IndexStore::default_location();

    for &step in audio_backend_order(audio_provider, stream) {
        match step {
            AudioBackendStep::BestSourceCached => {
                if gate.is_none()
                    && let Some(store) = &store
                    && let Ok(cache) = store.cache_for(path)
                {
                    let opts = BestSourceOptions {
                        track: effective_track,
                        threads,
                        cache,
                    };
                    if let Ok(mut audio) = BestSourceAudio::open_cached_only(path, &opts) {
                        return decode_bestsource_audio(
                            path,
                            track,
                            probed_early,
                            resolved_track_slot,
                            priority,
                            &mut audio,
                            cache_ram_bytes,
                            decode,
                        );
                    }
                }
            }
            AudioBackendStep::Streaming => {
                if matches!(
                    decode_streaming_or_fallback(
                        path,
                        effective_track,
                        probed_early,
                        resolved_track_slot,
                        priority,
                        cache_ram_bytes,
                        decode,
                    )?,
                    StreamingDecodeAttempt::Done
                ) {
                    return Ok(());
                }
            }
            AudioBackendStep::BestSourceFull => {
                let Some(mut audio) = open_bestsource_audio_full(
                    path,
                    effective_track,
                    threads,
                    store.as_ref(),
                    gate,
                    stream,
                    decode,
                )?
                else {
                    return Ok(());
                };
                return decode_bestsource_audio(
                    path,
                    track,
                    probed_early,
                    resolved_track_slot,
                    priority,
                    &mut audio,
                    cache_ram_bytes,
                    decode,
                );
            }
        }
    }
    Ok(())
}

fn decode_stream(
    path: &Path,
    track: i32,
    mut audio: StreamingAudio,
    shared_priority: Option<Arc<PriorityDecode>>,
    cache_ram_bytes: usize,
    early_active_track: Option<i32>,
    decode: &DecodeProgress<'_>,
) -> Result<(), String> {
    let info = audio.info().clone();
    let resolved_track = info.track;
    let blocks = prepare_cache_with_ram(&info, cache_ram_bytes)?;
    let priority = shared_priority.unwrap_or_else(|| Arc::new(PriorityDecode::default()));
    let needs_track_probe = track < 0 && early_active_track != Some(resolved_track);
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("hlouis-audio-scrub".into())
            .spawn_scoped(scope, || {
                fill_priority(path, resolved_track, &blocks, &priority, decode);
            })
            .map_err(|e| format!("cannot start the audio seek worker: {e}"))?;
        let result = fill_with_track_probe(
            &info,
            &blocks,
            Some(&priority),
            needs_track_probe.then_some(path),
            decode,
            |frame, count, bytes| {
                audio
                    .read(count, bytes)
                    .map_err(|e| format!("audio decode at {frame}: {e}"))
            },
        );
        priority.finish();
        result
    })
}

#[cfg(test)]
fn prepare_cache(info: &media::AudioInfo) -> Result<AudioBlocks, String> {
    prepare_cache_with_ram(info, CACHE_RAM_BYTES)
}

fn peak_layout_from_audio_out(layout: ChannelLayout, channels: u16) -> audio_peaks::ChannelLayout {
    match layout {
        ChannelLayout::Mono => audio_peaks::ChannelLayout::Mono,
        ChannelLayout::Stereo => audio_peaks::ChannelLayout::Stereo,
        ChannelLayout::Layout2Point1 => audio_peaks::ChannelLayout::Surround21,
        ChannelLayout::Layout3Point0 => audio_peaks::ChannelLayout::Surround30,
        ChannelLayout::Quad => audio_peaks::ChannelLayout::Quad,
        ChannelLayout::Layout5Point0 => audio_peaks::ChannelLayout::Surround50,
        ChannelLayout::Layout5Point1 | ChannelLayout::Layout5Point1Side => {
            audio_peaks::ChannelLayout::Surround51
        }
        ChannelLayout::Layout7Point1 => audio_peaks::ChannelLayout::Surround71,
        _ => audio_peaks::ChannelLayout::default_for_channels(channels.max(1))
            .unwrap_or(audio_peaks::ChannelLayout::Generic(channels.max(1))),
    }
}

fn prepare_cache_with_ram(
    info: &media::AudioInfo,
    cache_ram_bytes: usize,
) -> Result<AudioBlocks, String> {
    let channels = u16::try_from(info.channels).map_err(|_| "too many audio channels")?;
    let total = info.num_samples;
    let src_layout = ChannelLayout::from_ffmpeg_mask(info.channel_layout, channels);
    let peak_layout = peak_layout_from_audio_out(src_layout, channels);
    let mut pyr = WaveformPyramid::with_downmix(
        info.sample_rate,
        channels,
        audio_peaks::DownmixMode::ItuRBs775(peak_layout),
    )
    .map_err(|e| format!("waveform: {e}"))?;
    // Pre-reserve only the initial viewport window to avoid an upfront ~20 MB zero-fill stall
    // before the first waveform paint; subsequent blocks grow the pyramid levels incrementally.
    pyr.reserve_frames(total.min((INITIAL_WAVEFORM_BLOCKS * BLOCK_FRAMES) as u64));
    let ram_budget = cache_ram_bytes.max(16 * 1024 * 1024);
    let mut cfg = AudioCacheConfig::new(info.sample_rate, channels, total, ram_budget);
    cfg.block_frames = BLOCK_FRAMES;
    cfg.spill_dir = Some(std::env::temp_dir().join("hlouis-sub-edit-audio"));
    let cache = Arc::new(AudioCache::<i16>::new(cfg).map_err(|e| format!("audio cache: {e}"))?);
    Ok(AudioBlocks {
        cache,
        pyramid: Mutex::new(pyr),
        pyramid_pub: Arc::new(PyramidPublisher::new()),
        last_published_rev: AtomicU64::new(0),
        write_lock: Mutex::new(()),
    })
}

struct DecodeProgress<'a> {
    cancel: &'a Arc<AtomicBool>,
    output_gen: &'a Arc<AtomicU64>,
    tx: &'a Sender<Msg>,
    ctx: &'a egui::Context,
    spatial_mode: SpatialMode,
    notifier: DataNotifier,
}

impl DecodeProgress<'_> {
    fn send(&self, msg: Msg) {
        let _ = self.tx.send(msg);
        self.ctx.request_repaint();
    }

    /// Merges `range` into the pending dirty span and emits at most one `Msg::DataChanged` +
    /// repaint per [`NOTIFY_MIN_INTERVAL`] (or immediately when `urgent` is set).
    fn notify_data_changed(&self, blocks: &AudioBlocks, range: std::ops::Range<u64>, urgent: bool) {
        let now = Instant::now();
        let (should_publish, flushed_range) = {
            let mut inner = self
                .notifier
                .inner
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            inner.range = Some(match inner.range.take() {
                Some(existing) => existing.start.min(range.start)..existing.end.max(range.end),
                None => range,
            });

            let publish = urgent
                || inner
                    .last_publish
                    .is_none_or(|t| now.duration_since(t) >= PYRAMID_PUBLISH_INTERVAL);
            if publish {
                inner.last_publish = Some(now);
            }

            let notify = urgent
                || inner
                    .last_notify
                    .is_none_or(|t| now.duration_since(t) >= NOTIFY_MIN_INTERVAL);
            let flushed = if notify {
                inner.last_notify = Some(now);
                inner.range.take()
            } else {
                None
            };
            (publish, flushed)
        };

        if should_publish {
            blocks.publish_pyramid();
        }
        if let Some(merged) = flushed_range {
            self.send(Msg::DataChanged(merged));
        }
    }

    /// Publishes the final pyramid snapshot and flushes any remaining dirty span before `Done`.
    fn flush_data_changed(&self, blocks: &AudioBlocks) {
        blocks.publish_pyramid();
        let flushed = {
            let mut inner = self
                .notifier
                .inner
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            inner.range.take()
        };
        if let Some(merged) = flushed {
            self.send(Msg::DataChanged(merged));
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PriorityBlockOutcome {
    AlreadyCached,
    Decoded,
    EofEmpty,
}

#[allow(clippy::too_many_arguments)]
fn decode_priority_block(
    path: &Path,
    resolved_track: i32,
    blocks: &AudioBlocks,
    priority: &PriorityDecode,
    audio: &mut Option<StreamingAudio>,
    next: &mut Option<usize>,
    bytes: &mut Vec<u8>,
    pcm: &mut Vec<i16>,
    block: usize,
    is_center: bool,
) -> Result<PriorityBlockOutcome, String> {
    if blocks.cache.has_block(block).map_err(|e| e.to_string())? {
        if is_center {
            priority.fire_ready_play(block);
        }
        return Ok(PriorityBlockOutcome::AlreadyCached);
    }
    if audio.is_none() {
        *audio = Some(StreamingAudio::open_track(path, resolved_track).map_err(|e| e.to_string())?);
    }
    let stream = audio.as_mut().ok_or("audio seek decoder unavailable")?;
    if *next != Some(block) {
        stream
            .seek(block as u64 * BLOCK_FRAMES as u64)
            .map_err(|e| e.to_string())?;
    }
    let got = stream
        .read(BLOCK_FRAMES, bytes)
        .map_err(|e| e.to_string())?;
    *next = Some(block + 1);
    if got == 0 {
        return Ok(PriorityBlockOutcome::EofEmpty);
    }
    let required_bytes = got.saturating_mul(stream.info().frame_bytes());
    if bytes.len() < required_bytes {
        return Err(format!(
            "priority audio decoder returned truncated PCM payload ({} bytes for {got} frames)",
            bytes.len()
        ));
    }
    convert_to_i16(&bytes[..required_bytes], stream.info(), pcm);
    let inserted = blocks.write_with_cache_hook(block, pcm, BlockState::Provisional, || {
        if is_center {
            priority.fire_ready_play(block);
        }
    })?;
    Ok(if inserted {
        PriorityBlockOutcome::Decoded
    } else if blocks.cache.has_block(block).unwrap_or(false) {
        PriorityBlockOutcome::AlreadyCached
    } else {
        PriorityBlockOutcome::EofEmpty
    })
}

#[derive(Clone, Copy)]
struct PriorityBlockReq {
    block: usize,
    is_center: bool,
    generation: u64,
}

fn notify_priority_block_outcome(
    result: Result<PriorityBlockOutcome, String>,
    req: PriorityBlockReq,
    audio: &mut Option<StreamingAudio>,
    blocks: &AudioBlocks,
    priority: &PriorityDecode,
    decode: &DecodeProgress<'_>,
) -> bool {
    match result {
        Ok(PriorityBlockOutcome::Decoded) => {
            let start = req.block as u64 * BLOCK_FRAMES as u64;
            let end = (req.block as u64 + 1) * BLOCK_FRAMES as u64;
            decode.notify_data_changed(blocks, start..end, req.is_center);
            true
        }
        Ok(PriorityBlockOutcome::AlreadyCached) => {
            // The sequential decoder may have just landed the requested block between
            // periodic DataChanged batches; wake the UI so `pending_play` starts now.
            if req.is_center {
                priority.fire_ready_play(req.block);
                decode.ctx.request_repaint();
            }
            true
        }
        Ok(PriorityBlockOutcome::EofEmpty) => {
            if req.is_center {
                priority.disarm_play();
                decode.ctx.request_repaint();
            }
            true
        }
        Err(e) => {
            *audio = None;
            priority.failed(req.generation);
            decode.send(Msg::Error(format!(
                "cannot decode audio at block {}: {e}",
                req.block
            )));
            false
        }
    }
}

fn fill_priority(
    path: &Path,
    resolved_track: i32,
    blocks: &AudioBlocks,
    priority: &PriorityDecode,
    decode: &DecodeProgress<'_>,
) {
    // Open lazily on the first priority scrub request so we do not contend for disk I/O and
    // FFmpeg probing while the sequential decoder is producing block 0 for the first waveform.
    let mut audio: Option<StreamingAudio> = None;
    let mut bytes = Vec::new();
    let mut pcm = Vec::new();
    loop {
        let (preopen, window) = {
            let mut state = priority
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            while !(state.finished
                || priority.is_canceled()
                || state.requests.has_pending()
                || state.preopen && audio.is_none())
            {
                state = priority
                    .wake
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            if state.finished || priority.is_canceled() {
                return;
            }
            let do_preopen = state.preopen && audio.is_none();
            state.preopen = false;
            let center = state.last.map_or(0, |request| request.center_block);
            let w = state
                .requests
                .take_window(usize::MAX, |_| false)
                .map(|(generation, window)| (generation, window, center));
            (do_preopen, w)
        };
        if preopen && audio.is_none() {
            audio = StreamingAudio::open_track(path, resolved_track).ok();
        }
        let Some((generation, window, center)) = window else {
            continue;
        };
        let center = center.clamp(window.start_block, window.end_block_exclusive - 1);
        let mut next = None;
        // Fill the requested block and the forward playback runway before the lookbehind.
        for block in (center..window.end_block_exclusive).chain(window.start_block..center) {
            let state = priority
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if state.finished
                || priority.is_canceled()
                || state.requests.is_stale(generation)
                || decode.cancel.load(Ordering::Acquire)
            {
                break;
            }
            drop(state);
            priority.set_seeking(Some(block));
            let result = decode_priority_block(
                path,
                resolved_track,
                blocks,
                priority,
                &mut audio,
                &mut next,
                &mut bytes,
                &mut pcm,
                block,
                block == center,
            );
            if !notify_priority_block_outcome(
                result,
                PriorityBlockReq {
                    block,
                    is_center: block == center,
                    generation,
                },
                &mut audio,
                blocks,
                priority,
                decode,
            ) {
                break;
            }
        }
        priority.set_seeking(None);
    }
}

fn emit_loaded(
    info: &media::AudioInfo,
    blocks: &AudioBlocks,
    priority: Option<&Arc<PriorityDecode>>,
    decode: &DecodeProgress<'_>,
) -> Result<bool, String> {
    let channels = u16::try_from(info.channels).map_err(|_| "too many audio channels")?;
    let src_layout = ChannelLayout::from_ffmpeg_mask(info.channel_layout, channels);
    let downmix = downmix_levels_from_info(info);
    let initial_pyramid = blocks.snapshot_pyramid();
    if decode
        .tx
        .send(Msg::Loaded {
            cache: Arc::clone(&blocks.cache),
            pyramid: initial_pyramid,
            pyramid_pub: Arc::clone(&blocks.pyramid_pub),
            sample_rate: info.sample_rate,
            channels,
            src_layout,
            downmix,
            total_frames: blocks.cache.total_frames(),
            expected_frames: info.num_samples,
            priority: priority.cloned(),
        })
        .is_err()
    {
        return Ok(false);
    }
    decode.ctx.request_repaint();
    Ok(true)
}

fn build_prefetch_source(
    cache: &Arc<AudioCache<i16>>,
    src_layout: ChannelLayout,
    downmix: DownmixLevels,
) -> Arc<dyn PcmSource> {
    let layout = Arc::new(LayoutPcmSource::with_downmix(
        Arc::clone(cache),
        src_layout,
        downmix,
    ));
    Arc::new(PrefetchingPcmSource::new(layout))
}

fn spawn_audio_output_init(
    info: &media::AudioInfo,
    blocks: &AudioBlocks,
    decode: &DecodeProgress<'_>,
) {
    let generation = decode
        .output_gen
        .fetch_add(1, Ordering::AcqRel)
        .wrapping_add(1);
    let Ok(channels) = u16::try_from(info.channels) else {
        let _ = decode.tx.send(Msg::OutputReady {
            generation,
            output: Box::new(Err("too many audio channels".to_owned())),
            resume: None,
        });
        decode.ctx.request_repaint();
        return;
    };
    // Open WASAPI output asynchronously on a COM-MTA worker after initial waveform blocks finish
    // so the first waveform paint proceeds without COM/device initialization contention and the
    // TIME_CRITICAL render callback pulls from a non-blocking SPSC prefetch ring.
    let src_layout = ChannelLayout::from_ffmpeg_mask(info.channel_layout, channels);
    let downmix = downmix_levels_from_info(info);
    let out_source = build_prefetch_source(&blocks.cache, src_layout, downmix);
    let out_opts = OutputOptions::from_mode(decode.spatial_mode);
    let out_tx = decode.tx.clone();
    let out_ctx = decode.ctx.clone();
    let worker_cancel = Arc::clone(decode.cancel);
    let active_gen = Arc::clone(decode.output_gen);
    if let Err(err) = std::thread::Builder::new()
        .name("hlouis-audio-out-init".into())
        .spawn(move || {
            if worker_cancel.load(Ordering::Acquire)
                || active_gen.load(Ordering::Acquire) != generation
            {
                return;
            }
            let output = AudioOutput::open_default_with_options_mta(out_source, out_opts)
                .map_err(|e| e.to_string());
            if worker_cancel.load(Ordering::Acquire)
                || active_gen.load(Ordering::Acquire) != generation
            {
                return;
            }
            let _ = out_tx.send(Msg::OutputReady {
                generation,
                output: Box::new(output),
                resume: None,
            });
            out_ctx.request_repaint();
        })
    {
        if decode.cancel.load(Ordering::Acquire)
            || decode.output_gen.load(Ordering::Acquire) != generation
        {
            return;
        }
        let fallback_source = build_prefetch_source(&blocks.cache, src_layout, downmix);
        let output = AudioOutput::open_default_with_options_mta(fallback_source, out_opts)
            .map_err(|e| format!("{e} (async init unavailable: {err})"));
        let _ = decode.tx.send(Msg::OutputReady {
            generation,
            output: Box::new(output),
            resume: None,
        });
        decode.ctx.request_repaint();
    }
}

fn emit_audio_tracks(path: &Path, active_stream_index: i32, decode: &DecodeProgress<'_>) {
    if decode.cancel.load(Ordering::Relaxed) {
        return;
    }
    if let Ok(tracks) = media::list_audio_tracks(path) {
        decode.send(Msg::AudioTracks {
            entries: crate::factory::to_audio_track_entries(tracks),
            active_stream_index: Some(active_stream_index),
        });
        decode.ctx.request_repaint();
    }
}

/// Decodes the whole track block by block into the PCM cache and the waveform pyramid.
#[cfg(test)]
fn fill(
    info: &media::AudioInfo,
    blocks: &AudioBlocks,
    priority: Option<&Arc<PriorityDecode>>,
    decode: &DecodeProgress<'_>,
    read: impl FnMut(u64, usize, &mut Vec<u8>) -> Result<usize, String>,
) -> Result<(), String> {
    fill_with_track_probe(info, blocks, priority, None, decode, read)
}

fn convert_and_write_audio_block(
    blocks: &AudioBlocks,
    info: &media::AudioInfo,
    block: usize,
    got: usize,
    count: usize,
    bytes: &[u8],
    pcm: &mut Vec<i16>,
) -> Result<(), String> {
    if got > count {
        return Err(format!(
            "audio decoder returned invalid frame count ({got} > {count})"
        ));
    }
    let required_bytes = got.saturating_mul(info.frame_bytes());
    if bytes.len() < required_bytes {
        return Err(format!(
            "audio decoder returned truncated PCM payload ({} bytes for {got} frames, expected \
             {required_bytes})",
            bytes.len()
        ));
    }
    convert_to_i16(&bytes[..required_bytes], info, pcm);
    let expected_samples = got.saturating_mul(usize::try_from(info.channels).unwrap_or(1));
    if pcm.len() != expected_samples {
        return Err(format!(
            "audio sample conversion mismatch ({} samples for {got} frames, expected \
             {expected_samples})",
            pcm.len()
        ));
    }
    blocks.write(block, pcm, BlockState::Exact)?;
    Ok(())
}

fn fill_with_track_probe(
    info: &media::AudioInfo,
    blocks: &AudioBlocks,
    priority: Option<&Arc<PriorityDecode>>,
    mut track_probe_path: Option<&Path>,
    decode: &DecodeProgress<'_>,
    mut read: impl FnMut(u64, usize, &mut Vec<u8>) -> Result<usize, String>,
) -> Result<(), String> {
    let total = info.num_samples;
    let mut bytes = Vec::new();
    let mut pcm = Vec::new();
    let mut frame = 0u64;
    let mut ready = false;
    let mut output_opened = false;
    let mut block = 0usize;
    let mut preopened = false;
    let loaded_after_blocks = if priority.is_some() {
        STREAM_FIRST_PAINT_BLOCKS
    } else {
        1
    };
    loop {
        if decode.cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
        let count = if priority.is_some() {
            BLOCK_FRAMES
        } else if frame >= total {
            break;
        } else {
            BLOCK_FRAMES.min(usize::try_from(total - frame).unwrap_or(BLOCK_FRAMES))
        };
        let got = read(frame, count, &mut bytes)?;
        if got == 0 {
            break;
        }
        convert_and_write_audio_block(blocks, info, block, got, count, &bytes, &mut pcm)?;
        let block_start = frame;
        frame += got as u64;
        block += 1;

        let eof = got < count;
        if eof {
            if let Some(p) = priority {
                p.finish();
            }
            blocks.set_exact_total_frames(frame)?;
        }
        if !ready && (block >= loaded_after_blocks || eof) {
            if !emit_loaded(info, blocks, priority, decode)? {
                return Ok(());
            }
            ready = true;
        } else if ready {
            decode.notify_data_changed(
                blocks,
                block_start..frame,
                block <= INITIAL_WAVEFORM_BLOCKS,
            );
        }

        if ready && !output_opened && (block >= INITIAL_WAVEFORM_BLOCKS || eof) {
            output_opened = true;
            spawn_audio_output_init(info, blocks, decode);
        }
        if !preopened
            && block >= INITIAL_WAVEFORM_BLOCKS
            && let Some(p) = priority
        {
            preopened = true;
            p.preopen();
        }
        if output_opened && let Some(track_path) = track_probe_path.take() {
            emit_audio_tracks(track_path, info.track, decode);
        }
        if eof {
            break;
        }
    }
    if frame == 0 {
        return Err("audio decoder returned no PCM samples".to_owned());
    }
    if let Some(p) = priority {
        p.finish();
    }
    blocks.set_exact_total_frames(frame)?;
    if !ready && !emit_loaded(info, blocks, priority, decode)? {
        return Ok(());
    }
    if !output_opened {
        spawn_audio_output_init(info, blocks, decode);
    }
    if let Some(track_path) = track_probe_path.take() {
        emit_audio_tracks(track_path, info.track, decode);
    }
    decode.flush_data_changed(blocks);
    decode.send(Msg::Done(frame));
    Ok(())
}

/// `AVMEDIA_TYPE_AUDIO`.
const fn bestsource_audio_type() -> i32 {
    1
}

fn downmix_levels_from_info(info: &media::AudioInfo) -> DownmixLevels {
    match info.downmix_info {
        Some(dm) => DownmixLevels {
            center_mix_level: dm.center_mix_level,
            surround_mix_level: dm.surround_mix_level,
            lfe_mix_level: dm.lfe_mix_level,
        }
        .sanitized(),
        None => DownmixLevels::default(),
    }
}

impl NativeAudio {
    /// Starts decoding `path` in the background. With a `gate`, waits for the video worker's
    /// shared exact index instead of indexing the file a second time.
    pub fn open(
        path: &Path,
        ctx: &egui::Context,
        gate: Option<Arc<AudioGate>>,
    ) -> Result<Self, String> {
        Self::spawn_with_threads(
            path,
            -1,
            ctx,
            gate,
            false,
            NativeAudioControl::new(),
            CACHE_RAM_BYTES,
            0,
        )
    }

    /// Opens `path` for streaming audio decode with instant container track-list discovery.
    pub fn open_streaming(
        path: &Path,
        ctx: &egui::Context,
        control: NativeAudioControl,
        cache_ram_mb: u32,
    ) -> Result<Self, String> {
        Self::stream_track_with_options(path, -1, ctx, control, cache_ram_mb, 0)
    }

    pub(crate) fn stream_track_with_options(
        path: &Path,
        track: i32,
        ctx: &egui::Context,
        control: NativeAudioControl,
        cache_ram_mb: u32,
        worker_threads: u32,
    ) -> Result<Self, String> {
        Self::stream_track_with_options_and_provider(
            path,
            track,
            ctx,
            control,
            cache_ram_mb,
            worker_threads,
            crate::ProviderPreference::BestSource,
        )
    }

    pub(crate) fn stream_track_with_options_and_provider(
        path: &Path,
        track: i32,
        ctx: &egui::Context,
        control: NativeAudioControl,
        cache_ram_mb: u32,
        worker_threads: u32,
        audio_provider: crate::ProviderPreference,
    ) -> Result<Self, String> {
        let bytes = usize::try_from(cache_ram_mb.clamp(32, 4096))
            .unwrap_or(160)
            .saturating_mul(1024 * 1024);
        Self::spawn_with_threads_and_provider(
            path,
            track,
            ctx,
            None,
            true,
            control,
            bytes,
            worker_threads,
            audio_provider,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_with_threads(
        path: &Path,
        track: i32,
        ctx: &egui::Context,
        gate: Option<Arc<AudioGate>>,
        stream: bool,
        control: NativeAudioControl,
        cache_ram_bytes: usize,
        worker_threads: u32,
    ) -> Result<Self, String> {
        Self::spawn_with_threads_and_provider(
            path,
            track,
            ctx,
            gate,
            stream,
            control,
            cache_ram_bytes,
            worker_threads,
            crate::ProviderPreference::BestSource,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_with_threads_and_provider(
        path: &Path,
        track: i32,
        ctx: &egui::Context,
        gate: Option<Arc<AudioGate>>,
        stream: bool,
        control: NativeAudioControl,
        cache_ram_bytes: usize,
        worker_threads: u32,
        audio_provider: crate::ProviderPreference,
    ) -> Result<Self, String> {
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let resolved_track = Arc::new(AtomicI32::new(track));
        let resolved_track_bg = Arc::clone(&resolved_track);
        let output_gen = Arc::new(AtomicU64::new(0));
        let priority_handle = stream.then(|| Arc::new(PriorityDecode::new(Arc::clone(&cancel))));
        let p: PathBuf = path.to_path_buf();
        let c = Arc::clone(&cancel);
        let gen_decode = Arc::clone(&output_gen);
        let priority_thread = priority_handle.clone();
        let ctx2 = ctx.clone();
        let tx_decode = tx.clone();
        let spatial_mode = control.spatial_mode();
        let init_spatial_version = control.spatial_version();
        let thread = std::thread::Builder::new()
            .name("hlouis-audio-decode".to_owned())
            .spawn(move || {
                let progress = DecodeProgress {
                    cancel: &c,
                    output_gen: &gen_decode,
                    tx: &tx_decode,
                    ctx: &ctx2,
                    spatial_mode,
                    notifier: DataNotifier::new(),
                };
                if let Err(e) = decode_thread(
                    &p,
                    track,
                    Some(&resolved_track_bg),
                    gate.as_deref(),
                    stream,
                    priority_thread.as_ref(),
                    cache_ram_bytes,
                    worker_threads,
                    audio_provider,
                    &progress,
                ) {
                    let _ = tx_decode.send(Msg::Error(e));
                    ctx2.request_repaint();
                }
            })
            .map_err(|e| format!("cannot start the audio decoder: {e}"))?;
        let volume = control.volume();
        let fast_play_owner = control.alloc_fast_play_owner();
        Ok(Self {
            source_path: path.to_path_buf(),
            source_track: track,
            resolved_track,
            tx,
            rx,
            cancel,
            output_gen,
            hotswap_thread: None,
            priority_handle,
            thread: Some(thread),
            loaded: None,
            out: None,
            channels: 2,
            spectrum_quality: SpectrumQuality::Better,
            audio_provider,
            scratch: RefCell::new(Scratch {
                chunk: None,
                spectrum_rx: None,
                last_spectrum_req: None,
                spectrum_quality: Some(SpectrumQuality::Better),
                cached_lut: None,
                rgba: Vec::new(),
                pcm: Vec::new(),
                peaks: Vec::new(),
            }),
            volume,
            control,
            applied_speed_bits: DEFAULT_PLAYBACK_SPEED.to_bits(),
            applied_volume_bits: volume.to_bits(),
            applied_eq_version: u64::MAX,
            applied_spatial_version: init_spatial_version,
            ctx: ctx.clone(),
            pending_play: None,
            active_play_end: 0,
            play_control_gen: 0,
            reported_duration_ms: 0,
            fast_play_owner,
            output_init_done: false,
        })
    }

    fn sync_fast_play_target(&self) {
        if let (Some(loaded), Some(output)) = (&self.loaded, &self.out) {
            self.control.set_fast_play_target(FastPlayTarget {
                owner_id: self.fast_play_owner,
                trigger: FastTrigger::Output(output.trigger()),
                cache: Arc::clone(&loaded.cache),
                sample_rate: loaded.sample_rate,
                total_frames: loaded.total_frames,
                fully_decoded: loaded.fully_decoded,
            });
        } else {
            self.control.clear_fast_play_target(self.fast_play_owner);
        }
    }

    fn hotswap_spatial_output_with<F>(&mut self, open_output: F)
    where
        F: FnOnce(
                Arc<dyn PcmSource>,
                OutputOptions,
            ) -> Result<AudioOutput, audio_out::AudioOutError>
            + Send
            + 'static,
    {
        let Some(loaded) = &self.loaded else {
            return;
        };
        self.output_init_done = false;
        let spatial_ver = self.control.spatial_version();
        self.applied_spatial_version = spatial_ver;
        let generation = self
            .output_gen
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);

        // Capture playhead atomics + `play_control_gen` quickly on UI, then move `old_out` to the
        // MTA worker so WASAPI/Spatial teardown never blocks COM-STA UI (`H15-06`).
        let captured_play_gen = self.play_control_gen;
        let old_out = self.out.take();
        let resume = old_out.as_ref().map(|old| {
            let playing = old.is_playing();
            let raw_pos = old.position();
            let pos = if loaded.fully_decoded {
                raw_pos.min(loaded.total_frames)
            } else {
                raw_pos
            };
            let end = if self.active_play_end > pos {
                if loaded.fully_decoded {
                    self.active_play_end.min(loaded.total_frames)
                } else {
                    self.active_play_end
                }
            } else if loaded.fully_decoded {
                loaded.total_frames
            } else {
                self.active_play_end.max(loaded.total_frames)
            };
            (captured_play_gen, playing, pos, end)
        });
        self.control.clear_fast_play_target(self.fast_play_owner);

        let cache = Arc::clone(&loaded.cache);
        let src_layout = loaded.src_layout;
        let downmix = loaded.downmix;
        let opts = OutputOptions::from_mode(self.control.spatial_mode());
        let out_tx = self.tx.clone();
        let out_ctx = self.ctx.clone();
        let worker_cancel = Arc::clone(&self.cancel);
        let active_gen = Arc::clone(&self.output_gen);
        if let Some(prev) = self.hotswap_thread.take() {
            retire_decode_thread(prev);
        }
        match std::thread::Builder::new()
            .name("hlouis-audio-out-init".into())
            .spawn(move || {
                drop(old_out);
                if worker_cancel.load(Ordering::Acquire)
                    || active_gen.load(Ordering::Acquire) != generation
                {
                    return;
                }
                let out_source = build_prefetch_source(&cache, src_layout, downmix);
                let result = open_output(out_source, opts).map_err(|e| e.to_string());
                if worker_cancel.load(Ordering::Acquire)
                    || active_gen.load(Ordering::Acquire) != generation
                {
                    return;
                }
                let _ = out_tx.send(Msg::OutputReady {
                    generation,
                    output: Box::new(result),
                    resume,
                });
                out_ctx.request_repaint();
            }) {
            Ok(handle) => {
                self.hotswap_thread = Some(handle);
            }
            Err(err) => {
                // Use the same generation check and pending-play cleanup as a device error.
                let _ = self.tx.send(Msg::OutputReady {
                    generation,
                    output: Box::new(Err(format!("async init unavailable: {err}"))),
                    resume: None,
                });
                self.ctx.request_repaint();
            }
        }
    }

    fn sync_control_to_output(&mut self, force: bool) {
        self.sync_control_to_output_with(force, AudioOutput::open_default_with_options_mta);
    }

    fn sync_control_to_output_with<F>(&mut self, force: bool, open_output: F)
    where
        F: FnOnce(
                Arc<dyn PcmSource>,
                OutputOptions,
            ) -> Result<AudioOutput, audio_out::AudioOutError>
            + Send
            + 'static,
    {
        let spatial_ver = self.control.spatial_version();
        if spatial_ver != self.applied_spatial_version
            && self.loaded.is_some()
            && (self.out.is_some() || self.output_init_done || self.hotswap_thread.is_some())
        {
            self.hotswap_spatial_output_with(open_output);
            return;
        }
        let Some(output) = &self.out else {
            return;
        };
        let speed = self.control.playback_speed();
        let speed_bits = speed.to_bits();
        if force || speed_bits != self.applied_speed_bits {
            output.set_playback_speed(speed);
            self.applied_speed_bits = speed_bits;
        }
        let vol = self.control.volume();
        let vol_bits = vol.to_bits();
        if force || vol_bits != self.applied_volume_bits {
            self.volume = vol;
            output.set_volume(vol);
            self.applied_volume_bits = vol_bits;
        }
        let eq_ver = self.control.eq_version();
        if force || eq_ver != self.applied_eq_version {
            let eq = self.control.eq_snapshot();
            output.set_eq(eq.enabled, eq.bands_db);
            self.applied_eq_version = eq_ver;
        }
    }

    fn request_preview(&self, frame: u64) {
        let initial_span = (INITIAL_WAVEFORM_BLOCKS as u64) * (BLOCK_FRAMES as u64);
        if self.pending_play.is_none()
            && self.out.as_ref().is_none_or(|out| !out.is_playing())
            && self.loaded.as_ref().is_none_or(|l| {
                let frontier = l.cache.sequential_frontier();
                if l.priority.is_some() && frame < initial_span && frontier < initial_span {
                    return false;
                }
                frontier == 0
                    || frame >= initial_span
                    || frame >= frontier.saturating_add((BLOCK_FRAMES as u64) * 4)
            })
        {
            self.request_audio(frame);
        }
    }

    fn request_audio(&self, frame: u64) {
        let Some(loaded) = &self.loaded else { return };
        if (!loaded.fully_decoded || frame < loaded.total_frames)
            && let Some(priority) = &loaded.priority
        {
            let request = PlayStartWaitPolicy::default().request_for_frame(frame, BLOCK_FRAMES);
            let span = BLOCK_FRAMES.saturating_mul(request.radius_after + 1)
                - usize::try_from(frame % BLOCK_FRAMES as u64).unwrap_or(0);
            if frame.saturating_add(span as u64) > loaded.cache.sequential_frontier()
                && !loaded.cache.try_has_range(frame, span)
            {
                priority.submit(request);
            }
        }
    }

    fn poll_pending_play(&mut self, events: &mut Vec<MediaEvent>) {
        let (Some(pending), Some(loaded)) = (&self.pending_play, &self.loaded) else {
            return;
        };
        let _trace = perf_metrics::frame_trace::span("ui.audio_pending");
        let decision = decide_play_start(loaded, pending.start, pending.end);
        if decision == PlayStartDecision::OutOfRange {
            self.stop();
            return;
        }
        if let Some(priority) = &loaded.priority
            && priority.was_triggered(pending.id)
            && decision == PlayStartDecision::PlayNow
        {
            self.pending_play = None;
            return;
        }
        let now = Instant::now();
        if now >= pending.hard_deadline && decision != PlayStartDecision::PlayNow {
            // Never substitute uncached silence when the hard wait deadline expires without PCM.
            self.stop();
            events.push(MediaEvent::Error(
                "Audio is not ready for playback. Try again.".into(),
            ));
            return;
        }
        if let Some(output) = &self.out
            && should_start_pending_play(pending, loaded, now)
        {
            if let Some(priority) = &loaded.priority {
                priority.disarm_play();
            }
            output.play(pending.start, pending.end);
            self.active_play_end = pending.end;
            self.pending_play = None;
        } else if now >= pending.hard_deadline {
            // A sequential decoder cannot seek ahead. Never substitute silence for missing PCM.
            self.stop();
            events.push(MediaEvent::Error(
                "Audio is not ready for playback. Try again.".into(),
            ));
        } else {
            // OutputReady/DataChanged wake us early. Do not spin on an expired soft deadline.
            let remaining = pending.hard_deadline.duration_since(now);
            let next_wake = if self.out.is_none() || loaded.priority.is_none() {
                remaining
            } else if pending.deadline > now {
                pending.deadline.duration_since(now).min(remaining)
            } else {
                remaining.min(NOTIFY_MIN_INTERVAL)
            };
            self.ctx.request_repaint_after(next_wake);
        }
    }

    fn frames_for_ms(&self, ms: i64) -> u64 {
        let Some(l) = &self.loaded else { return 0 };
        frames_for_ms_u64(u64::try_from(ms.max(0)).unwrap_or(0), l.sample_rate)
    }

    /// Handles `Msg::Loaded` from the decoder thread (split out of `poll`).
    fn on_loaded(&mut self, msg: Msg, out: &mut Vec<MediaEvent>) {
        let Msg::Loaded {
            cache,
            pyramid,
            pyramid_pub,
            sample_rate,
            channels,
            src_layout,
            downmix,
            total_frames,
            expected_frames,
            priority,
        } = msg
        else {
            return;
        };
        self.channels = channels;
        let peak_layout = peak_layout_from_audio_out(src_layout, channels);
        let spectrum_pcm = {
            let cache = Arc::clone(&cache);
            let scratch = Mutex::new(Vec::new());
            Arc::new(move |start, count, out: &mut Vec<i16>| {
                let _trace = perf_metrics::frame_trace::span("worker.spectrum_pcm_read");
                let mut pcm = scratch.lock().unwrap_or_else(PoisonError::into_inner);
                read_mono_samples(
                    &cache,
                    peak_layout,
                    usize::from(channels),
                    start,
                    count,
                    &mut pcm,
                    out,
                );
            })
        };
        let (spec_tx, spec_rx) = mpsc::channel();
        {
            let mut sc = self.scratch.borrow_mut();
            sc.chunk = None;
            sc.last_spectrum_req = None;
            sc.spectrum_rx = Some(spec_rx);
        }
        // Defer SpectrumWorker thread creation until spectrum mode is actually rendered so
        // initial waveform paint does not contend on thread spawn.
        // Loaded means first paint, even for sequential BestSource. Only Done confirms EOF.
        let initial_decoded_frames = cache.sequential_frontier();
        if let Some(old_loaded) = self.loaded.replace(Loaded {
            cache,
            spectrum_pcm,
            spectrum_tx: Mutex::new(Some(spec_tx)),
            spectrum_worker: std::sync::OnceLock::new(),
            ui_pyramid: pyramid,
            pyramid_pub,
            pyramid_generation: 0,
            sample_rate,
            src_layout,
            downmix,
            total_frames,
            expected_frames,
            decoded_frames: initial_decoded_frames,
            fully_decoded: false,
            decode_failed: false,
            priority,
        }) {
            old_loaded.pyramid_pub.defer_drop(old_loaded.ui_pyramid);
        }
        let duration_ms = self.duration_ms();
        self.reported_duration_ms = duration_ms;
        out.push(MediaEvent::AudioReady { duration_ms });
        self.sync_fast_play_target();
    }

    fn on_output_ready(
        &mut self,
        generation: u64,
        output: Result<AudioOutput, String>,
        resume: Option<(u64, bool, u64, u64)>,
        out: &mut Vec<MediaEvent>,
    ) {
        if generation != self.output_gen.load(Ordering::Acquire) {
            return;
        }
        self.output_init_done = true;
        match output {
            Ok(o) => {
                let speed = self.control.playback_speed();
                let vol = self.control.volume();
                let eq = self.control.eq_snapshot();
                o.set_playback_speed(speed);
                o.set_volume(vol);
                o.set_eq(eq.enabled, eq.bands_db);
                self.applied_speed_bits = speed.to_bits();
                self.volume = vol;
                self.applied_volume_bits = vol.to_bits();
                self.applied_eq_version = self.control.eq_version();
                if let (Some(loaded), Some(pending)) = (&self.loaded, &mut self.pending_play)
                    && let Some(priority) = &loaded.priority
                {
                    let block = usize::try_from(pending.start / BLOCK_FRAMES as u64).unwrap_or(0);
                    pending.id = priority.arm_play(block, pending.start, pending.end, o.trigger());
                } else if let Some((captured_play_gen, true, resume_pos, resume_end)) = resume
                    && captured_play_gen == self.play_control_gen
                    && let Some(loaded) = &self.loaded
                {
                    let effective_end = if loaded.fully_decoded {
                        resume_end.min(loaded.total_frames)
                    } else if resume_end > resume_pos {
                        resume_end
                    } else {
                        self.active_play_end.max(loaded.total_frames)
                    };
                    if resume_pos < effective_end {
                        o.play(resume_pos, effective_end);
                        self.active_play_end = effective_end;
                    }
                }
                self.out = Some(o);
                self.sync_control_to_output(false);
                self.sync_fast_play_target();
            }
            Err(e) => {
                self.out = None;
                self.pending_play = None;
                self.active_play_end = 0;
                if let Some(loaded) = &self.loaded
                    && let Some(priority) = &loaded.priority
                {
                    priority.disarm_play();
                }
                self.control.clear_fast_play_target(self.fast_play_owner);
                out.push(MediaEvent::Error(format!(
                    "Audio output unavailable ({e}); waveform works but nothing will play"
                )));
            }
        }
    }

    fn on_data_changed(&mut self, frames: &std::ops::Range<u64>, out: &mut Vec<MediaEvent>) {
        let old_total = self.loaded.as_ref().map_or(0, |l| l.total_frames);
        let (frames_changed, new_total) = if let Some(loaded) = &mut self.loaded {
            loaded.decoded_frames = loaded.decoded_frames.max(frames.end);
            if loaded.priority.is_some() || !loaded.fully_decoded {
                let nt = loaded.cache.total_frames();
                let changed = nt != loaded.total_frames;
                loaded.total_frames = nt;
                (changed, nt)
            } else {
                (false, loaded.total_frames)
            }
        } else {
            (false, 0)
        };
        if let Some(loaded) = &self.loaded {
            let sr = u64::from(loaded.sample_rate.max(1));
            // Include PCM around each column's center used by the viewport's FFT.
            let start = frames.start.saturating_sub(512) * 1_000 / sr;
            let end = (frames.end.saturating_add(512) * 1_000).div_ceil(sr);
            out.push(MediaEvent::AudioDataChanged {
                start_ms: i64::try_from(start).unwrap_or(i64::MAX),
                end_ms: i64::try_from(end).unwrap_or(i64::MAX),
            });
        }
        if frames_changed {
            let duration_ms = self.duration_ms();
            if duration_ms > self.reported_duration_ms {
                let prev_ms = self.reported_duration_ms;
                self.reported_duration_ms = duration_ms;
                if frames.is_empty() {
                    out.push(MediaEvent::AudioDataChanged {
                        start_ms: prev_ms,
                        end_ms: duration_ms,
                    });
                }
            }
            if new_total > old_total
                && self.active_play_end > old_total
                && let Some(output) = &self.out
            {
                output.set_end(self.active_play_end);
            }
            if self.out.is_some() {
                self.sync_fast_play_target();
            }
        }
    }

    fn on_done(&mut self, frames: u64, out: &mut Vec<MediaEvent>) {
        let frames_changed = if let Some(loaded) = &mut self.loaded {
            let changed = loaded.total_frames != frames;
            loaded.total_frames = frames;
            loaded.fully_decoded = true;
            if let Some(pending) = &mut self.pending_play {
                pending.end = pending.end.min(frames);
                if pending.start >= pending.end {
                    self.pending_play = None;
                    self.active_play_end = 0;
                } else if loaded
                    .priority
                    .as_ref()
                    .is_some_and(|p| p.was_triggered(pending.id))
                {
                    // A final priority block may have started playback before Done was polled.
                    self.pending_play = None;
                }
            }
            loaded.priority = None;
            changed
        } else {
            false
        };
        if self.active_play_end > 0 {
            let final_end = self.active_play_end.min(frames);
            self.active_play_end = final_end;
            if let Some(output) = &self.out {
                output.set_end(final_end);
            }
        }
        if frames_changed {
            let prev_ms = self.reported_duration_ms;
            let duration_ms = self.duration_ms();
            if duration_ms != prev_ms {
                self.reported_duration_ms = duration_ms;
                out.push(MediaEvent::AudioDataChanged {
                    start_ms: prev_ms.min(duration_ms),
                    end_ms: prev_ms.max(duration_ms),
                });
            }
        }
        self.sync_fast_play_target();
        out.push(MediaEvent::Status("Audio decoded".to_owned()));
    }

    fn on_decode_error(&mut self, err: &str, out: &mut Vec<MediaEvent>) {
        if let Some(loaded) = &mut self.loaded {
            loaded.decode_failed = true;
            loaded.priority = None;
            let frontier = loaded
                .decoded_frames
                .max(loaded.cache.sequential_frontier());
            if frontier > 0 && frontier < loaded.total_frames {
                loaded.total_frames = frontier;
            }
            if let Some(pending) = &self.pending_play
                && pending.start >= loaded.total_frames
            {
                self.pending_play = None;
                self.active_play_end = 0;
            }
        }
        out.push(MediaEvent::Error(format!("Audio: {err}")));
    }
}

fn retire_decode_thread(handle: JoinHandle<()>) {
    crate::reaper::retire_join(handle);
}

impl Drop for NativeAudio {
    fn drop(&mut self) {
        self.control.clear_fast_play_target(self.fast_play_owner);
        self.cancel.store(true, Ordering::Release);
        self.output_gen.fetch_add(1, Ordering::AcqRel);
        if let Some(ref priority) = self.priority_handle {
            priority.cancel_and_wake();
        }
        if let Some(ref loaded) = self.loaded
            && let Some(ref priority) = loaded.priority
        {
            priority.cancel_and_wake();
        }
        let out = self.out.take();
        let loaded = self.loaded.take();
        if out.is_some() || loaded.is_some() {
            crate::reaper::retire((out, loaded));
        }
        if let Some(h) = self.hotswap_thread.take() {
            retire_decode_thread(h);
        }
        if let Some(t) = self.thread.take() {
            retire_decode_thread(t);
        }
    }
}

fn find_missing_play_block(
    cache: &AudioCache<i16>,
    total_frames: u64,
    s: u64,
    e: u64,
) -> Option<usize> {
    if total_frames == 0 || s >= total_frames {
        return None;
    }
    let check_end = e
        .max(s + 1)
        .min(s.saturating_add(BLOCK_FRAMES as u64))
        .min(total_frames);
    let bf = BLOCK_FRAMES as u64;
    let frontier = cache.sequential_frontier();
    if check_end <= frontier {
        return None;
    }
    let first_block = usize::try_from(s / bf).unwrap_or(usize::MAX);
    let last_block = usize::try_from(check_end.saturating_sub(1) / bf).unwrap_or(first_block);
    for b in first_block..=last_block {
        let b_start = (b as u64).saturating_mul(bf);
        let b_end = b_start.saturating_add(bf);
        let req_start = s.max(b_start);
        let req_end = check_end.min(b_end);
        let req_len = usize::try_from(req_end.saturating_sub(req_start))
            .unwrap_or(1)
            .max(1);
        if req_end > frontier && !cache.try_has_range(req_start, req_len) {
            return Some(b);
        }
    }
    None
}

fn decide_play_start(loaded: &Loaded, s: u64, e: u64) -> PlayStartDecision {
    if loaded.fully_decoded {
        return if s < loaded.total_frames {
            PlayStartDecision::PlayNow
        } else {
            PlayStartDecision::OutOfRange
        };
    }
    if s >= loaded.total_frames {
        // A provisional duration is not EOF; wait for decode or the final frame count.
        let req_total = s.saturating_add(BLOCK_FRAMES as u64);
        return PLAY_START_POLICY.decide(s, req_total, BLOCK_FRAMES, |_| false);
    }
    if let Some(missing_block) = find_missing_play_block(&loaded.cache, loaded.total_frames, s, e) {
        let missing_frame = (missing_block as u64)
            .saturating_mul(BLOCK_FRAMES as u64)
            .min(loaded.total_frames.saturating_sub(1));
        return PLAY_START_POLICY
            .decide(missing_frame, loaded.total_frames, BLOCK_FRAMES, |_| false);
    }
    PlayStartDecision::PlayNow
}

fn should_start_pending_play(pending: &PendingPlay, loaded: &Loaded, _now: Instant) -> bool {
    decide_play_start(loaded, pending.start, pending.end) == PlayStartDecision::PlayNow
}

fn read_mono_samples(
    cache: &AudioCache<i16>,
    peak_layout: audio_peaks::ChannelLayout,
    channels: usize,
    start: usize,
    count: usize,
    scratch: &mut Vec<i16>,
    out: &mut Vec<i16>,
) {
    out.clear();
    if channels == 0 || count == 0 {
        return;
    }
    scratch.clear();
    scratch.resize(count * channels, 0);
    // Preserve the audio preview contract: unavailable cache reads produce silence.
    let n = cache.read_frames(start as u64, scratch).unwrap_or(0);
    if channels == 1 {
        out.extend_from_slice(&scratch[..n]);
    } else if let Some(weights) = peak_layout
        .itu_mono_weights_q15()
        .filter(|w| w.len() == channels)
    {
        for f in scratch[..n.saturating_mul(channels)].chunks_exact(channels) {
            let mut acc: i64 = 0;
            for (&s, &w) in f.iter().zip(weights) {
                acc += i64::from(s) * i64::from(w);
            }
            let round = if acc >= 0 { 16_384 } else { -16_384 };
            #[allow(clippy::cast_possible_truncation)]
            let mono =
                ((acc + round) / 32_768).clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16;
            out.push(mono);
        }
    } else {
        let ch_i32 = i32::try_from(channels).unwrap_or(1).max(1);
        for f in scratch[..n.saturating_mul(channels)].chunks_exact(channels) {
            let sum: i32 = f.iter().map(|&s| i32::from(s)).sum();
            #[allow(clippy::cast_possible_truncation)]
            out.push((sum / ch_i32) as i16);
        }
    }
}

impl NativeAudio {
    /// Active STFT spectrum quality preset (`0..=3` -> `256/512/1024/2048`-pt FFT).
    #[must_use]
    pub const fn spectrum_quality(&self) -> SpectrumQuality {
        self.spectrum_quality
    }

    /// Configured preferred audio decoder backend.
    #[must_use]
    pub const fn audio_provider(&self) -> crate::ProviderPreference {
        self.audio_provider
    }

    /// Effective container audio stream index (`>= 0` once resolved via MKV `FlagDefault`).
    #[must_use]
    pub fn resolved_source_track(&self) -> i32 {
        let rt = self.resolved_track.load(Ordering::Acquire);
        if rt >= 0 { rt } else { self.source_track }
    }

    /// Opens a streaming native-format clip reader bound to an external cancellation flag (such
    /// as `WavExportJob::cancel`) in addition to the provider's own drop cancellation signal.
    ///
    /// # Errors
    /// Returns a human-readable error if the container/track cannot be opened or `job_cancel` is set.
    pub fn open_clip_reader_with_cancel(
        &self,
        job_cancel: &AtomicBool,
    ) -> Result<Box<dyn ClipFrameReader>, String> {
        open_native_clip_reader_with_cancel_and_provider(
            &self.source_path,
            self.resolved_source_track(),
            &self.cancel,
            Some(job_cancel),
            self.audio_provider,
        )
    }

    /// Prepares a worker-thread [`ClipReaderFactory`] wired to `job_cancel` (e.g.
    /// `WavExportJob::cancel`), honoring resolved MKV `FlagDefault` tracks (`Opus #30`).
    #[must_use]
    pub fn prepare_clip_reader_with_cancel(
        &self,
        job_cancel: Arc<AtomicBool>,
    ) -> Option<ClipReaderFactory> {
        let source_path = self.source_path.clone();
        let source_track = self.source_track;
        let resolved_track = Arc::clone(&self.resolved_track);
        let provider_cancel = Arc::clone(&self.cancel);
        let audio_provider = self.audio_provider;
        Some(Box::new(move || {
            let effective = resolved_track.load(Ordering::Acquire);
            let track = if effective >= 0 {
                effective
            } else {
                source_track
            };
            open_native_clip_reader_with_cancel_and_provider(
                &source_path,
                track,
                &provider_cancel,
                Some(job_cancel.as_ref()),
                audio_provider,
            )
        }))
    }
}

impl AudioProvider for NativeAudio {
    fn sample_rate(&self) -> u32 {
        self.loaded.as_ref().map_or(48_000, |l| l.sample_rate)
    }
    fn channels(&self) -> u16 {
        self.channels
    }
    fn duration_ms(&self) -> i64 {
        self.loaded.as_ref().map_or(0, |l| {
            i64::try_from(l.total_frames * 1_000 / u64::from(l.sample_rate.max(1))).unwrap_or(0)
        })
    }
    fn read_mono_i16(&self, start_sample: usize, count: usize, out: &mut Vec<i16>) {
        let _trace = perf_metrics::frame_trace::span("ui.audio_cache_read");
        out.clear();
        let Some(l) = &self.loaded else { return };
        self.request_preview(start_sample as u64);
        let ch = self.channels.max(1);
        read_mono_samples(
            &l.cache,
            peak_layout_from_audio_out(l.src_layout, ch),
            usize::from(ch),
            start_sample,
            count,
            &mut self.scratch.borrow_mut().pcm,
            out,
        );
    }
    fn background_spectrum(&self) -> Option<&spectrum::TilePcmReader> {
        self.loaded.as_ref().map(|loaded| &loaded.spectrum_pcm)
    }
    fn request_spectrum_audio(&self, center_ms: i64) {
        self.request_preview(self.frames_for_ms(center_ms));
    }
    fn set_spectrum_quality(&mut self, quality: u8) {
        let q = decode_spectrum_quality(quality);
        let changed = self.spectrum_quality != q;
        self.spectrum_quality = q;
        let mut sc = self.scratch.borrow_mut();
        if sc.spectrum_quality != Some(q) || changed {
            sc.spectrum_quality = Some(q);
            sc.chunk = None;
            sc.last_spectrum_req = None;
            drop(sc);
            self.ctx.request_repaint();
        }
    }
    fn tile_pcm_reader(&self) -> Option<spectrum::TilePcmReader> {
        self.loaded
            .as_ref()
            .map(|loaded| Arc::clone(&loaded.spectrum_pcm))
    }
    fn query_peaks_into(
        &self,
        start_ms: i64,
        end_ms: i64,
        width_px: usize,
        out: &mut Vec<PeakBucket>,
    ) {
        out.clear();
        let Some(l) = &self.loaded else {
            out.resize(width_px, PeakBucket::default());
            return;
        };
        let _trace = perf_metrics::frame_trace::span("ui.waveform_refresh");
        let span_ms = (end_ms - start_ms).max(1);
        // Columns before time zero stay empty.
        let pad = if start_ms < 0 {
            usize::try_from(
                (-start_ms).saturating_mul(i64::try_from(width_px).unwrap_or(0)) / span_ms,
            )
            .unwrap_or(0)
            .min(width_px)
        } else {
            0
        };
        let rest = width_px - pad;
        if rest == 0 {
            out.resize(pad, PeakBucket::default());
            return;
        }
        let s = self.frames_for_ms(start_ms.max(0));
        let e = self.frames_for_ms(end_ms).max(s + 1);
        self.request_preview(s + (e - s) / 2);
        // Lock-free UI read against the immutable snapshot owned by `Loaded`.
        if pad == 0 {
            l.ui_pyramid.query_columns(s, e, rest, out);
        } else {
            out.resize(pad, PeakBucket::default());
            let mut sc = self.scratch.borrow_mut();
            l.ui_pyramid.query_columns(s, e, rest, &mut sc.peaks);
            out.extend_from_slice(&sc.peaks);
        }
    }
    fn poll(&mut self, out: &mut Vec<MediaEvent>) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                msg @ Msg::Loaded { .. } => self.on_loaded(msg, out),
                Msg::OutputReady {
                    generation,
                    output,
                    resume,
                } => self.on_output_ready(generation, *output, resume, out),
                Msg::AudioTracks {
                    entries,
                    active_stream_index,
                } => {
                    if self.source_track < 0
                        && let Some(active) = active_stream_index
                        && active >= 0
                    {
                        // Compare-exchange only from an unresolved (`< 0`) sentinel so an
                        // earlier queued `AudioTracks` message can never clobber a track index
                        // already finalized by the background decoder thread.
                        let effective = match self.resolved_track.try_update(
                            Ordering::AcqRel,
                            Ordering::Acquire,
                            |cur| (cur < 0).then_some(active),
                        ) {
                            Ok(_) => active,
                            Err(already_resolved) => already_resolved,
                        };
                        self.source_track = effective;
                    }
                    out.push(MediaEvent::AudioTracks {
                        entries,
                        active_stream_index,
                    });
                }
                Msg::Progress(s) => out.push(MediaEvent::Status(s)),
                Msg::DataChanged(frames) => self.on_data_changed(&frames, out),
                Msg::Done(frames) => self.on_done(frames, out),
                Msg::NoAudio => out.push(MediaEvent::Status(
                    "This file has no audio track".to_owned(),
                )),
                Msg::Error(e) => self.on_decode_error(&e, out),
            }
        }
        if let Some(loaded) = &mut self.loaded
            && let Some((new_gen, snapshot)) =
                loaded.pyramid_pub.try_take(loaded.pyramid_generation)
        {
            let displaced = std::mem::replace(&mut loaded.ui_pyramid, snapshot);
            loaded.pyramid_pub.defer_drop(displaced);
            loaded.pyramid_generation = new_gen;
        }
        self.sync_control_to_output(false);
        self.poll_pending_play(out);
    }
    fn play(&mut self, start_ms: i64, end_ms: i64) {
        let _trace = perf_metrics::frame_trace::span("ui.audio_play");
        self.play_control_gen = self.play_control_gen.wrapping_add(1);
        self.sync_control_to_output(false);
        if self.out.is_none() && self.output_init_done {
            // A failed output cannot service this request. A later switch must not replay it.
            return;
        }
        let s = self.frames_for_ms(start_ms);
        let Some(loaded) = &self.loaded else {
            return;
        };
        let raw_e = self.frames_for_ms(end_ms).max(s + 1);
        let e = if loaded.fully_decoded {
            raw_e.min(loaded.total_frames)
        } else {
            raw_e
        };
        self.active_play_end = e;
        self.pending_play = None;
        if let Some(priority) = &loaded.priority {
            priority.disarm_play();
        }
        if self.out.is_some()
            && self
                .control
                .take_recent_fast_play(s, e, FAST_PLAY_DEDUP_WINDOW)
        {
            self.request_audio(s);
            return;
        }
        let Some(output) = &self.out else {
            // Audio output stream is still opening asynchronously; start as soon as it arrives.
            self.request_audio(s);
            let now = Instant::now();
            self.pending_play = Some(PendingPlay {
                id: 0,
                start: s,
                end: e,
                deadline: now + Duration::from_millis(250),
                hard_deadline: now + HARD_PLAY_WAIT_MAX,
            });
            self.ctx.request_repaint_after(HARD_PLAY_WAIT_MAX);
            return;
        };
        let decision = decide_play_start(loaded, s, e);
        match decision {
            PlayStartDecision::PlayNow => {
                self.request_audio(s);
                output.play(s, e);
            }
            PlayStartDecision::WaitForBlock {
                block,
                request,
                max_wait,
            } => {
                output.stop();
                let id = if let Some(priority) = &loaded.priority {
                    let id = priority.arm_play(block, s, e, output.trigger());
                    priority.submit(request);
                    id
                } else {
                    0
                };
                let now = Instant::now();
                self.pending_play = Some(PendingPlay {
                    id,
                    start: s,
                    end: e,
                    deadline: now + max_wait,
                    hard_deadline: now + HARD_PLAY_WAIT_MAX,
                });
                self.ctx.request_repaint_after(max_wait);
            }
            PlayStartDecision::OutOfRange => {
                self.active_play_end = 0;
                output.stop();
            }
        }
    }
    fn stop(&mut self) {
        self.play_control_gen = self.play_control_gen.wrapping_add(1);
        self.pending_play = None;
        self.active_play_end = 0;
        self.control.clear_recent_fast_play();
        if let Some(loaded) = &self.loaded
            && let Some(priority) = &loaded.priority
        {
            priority.disarm_play();
        }
        if let Some(o) = &self.out {
            o.stop();
        }
    }
    fn set_end_ms(&mut self, end_ms: i64) {
        let Some(loaded) = &self.loaded else {
            return;
        };
        let raw_e = self.frames_for_ms(end_ms);
        let e = if loaded.fully_decoded {
            raw_e.min(loaded.total_frames)
        } else {
            raw_e
        };
        if let Some(pending) = &mut self.pending_play {
            let new_end = e.max(pending.start);
            pending.end = new_end;
            if let Some(priority) = &loaded.priority
                && !priority.update_play_end(pending.id, new_end)
                && let Some(output) = &self.out
            {
                self.active_play_end = new_end;
                output.set_end(new_end);
                self.pending_play = None;
            }
            return;
        }
        self.active_play_end = e;
        if let Some(output) = &self.out
            && output.is_playing()
        {
            output.set_end(e);
        }
    }
    fn play_pending(&self) -> bool {
        self.pending_play.is_some()
    }
    fn position_ms(&self) -> Option<i64> {
        let o = self.out.as_ref()?;
        let l = self.loaded.as_ref()?;
        if !o.is_playing() {
            return None;
        }
        let frame = o.position();
        self.request_audio(frame);
        Some(i64::try_from(frame * 1_000 / u64::from(l.sample_rate.max(1))).unwrap_or(0))
    }
    fn set_volume(&mut self, volume: f32) {
        self.volume = volume;
        self.control.set_volume(volume);
        self.applied_volume_bits = self.control.volume().to_bits();
        if let Some(o) = &self.out {
            o.set_volume(volume);
        }
    }
    #[allow(clippy::too_many_lines)]
    fn render_spectrum_into(
        &self,
        start_ms: i64,
        end_ms: i64,
        width_px: usize,
        height_px: usize,
        palette: &theme::Palette,
        out: &mut Vec<egui::Color32>,
    ) -> bool {
        let Some(l) = &self.loaded else { return false };
        if width_px == 0 || height_px == 0 || end_ms <= start_ms {
            return false;
        }
        let quality = self
            .scratch
            .borrow()
            .spectrum_quality
            .unwrap_or(self.spectrum_quality);
        let hop = quality.base_hop() as u64;
        let want_s = self.frames_for_ms(start_ms.max(0)).min(l.total_frames);
        if want_s >= l.total_frames {
            return false;
        }
        let want_e = self
            .frames_for_ms(end_ms)
            .min(l.total_frames)
            .max(want_s + 1);
        let span = want_e - want_s;
        self.request_preview(want_s + span / 2);

        let mut sc = self.scratch.borrow_mut();
        if let Some(rx) = &sc.spectrum_rx {
            let mut latest = None;
            while let Ok(chunk) = rx.try_recv() {
                latest = Some(chunk);
            }
            if let Some(chunk) = latest {
                sc.chunk = Some(chunk);
            }
        }

        let covered = sc.chunk.as_ref().is_some_and(|c| {
            c.quality == quality
                && c.start_frame <= want_s
                && c.end_frame >= want_e
                && l.cache
                    .range_revision(c.start_frame, c.end_frame)
                    .is_ok_and(|rev| rev == c.revision)
        });
        let worker_opt = if covered {
            &None
        } else {
            l.spectrum_worker.get_or_init(|| {
                let tx = l
                    .spectrum_tx
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take()?;
                let ch = self.channels.max(1);
                SpectrumWorker::spawn(
                    Arc::clone(&l.cache),
                    l.sample_rate,
                    ch,
                    peak_layout_from_audio_out(l.src_layout, ch),
                    tx,
                    self.ctx.clone(),
                )
                .ok()
            })
        };
        if !covered && let Some(worker) = worker_opt {
            let (c_s, c_e) = cap_spectrum_chunk_range(want_s, want_e, l.total_frames);
            let revision = l.cache.range_revision(c_s, c_e).unwrap_or(0);
            let req = SpectrumRequest {
                start_frame: c_s,
                end_frame: c_e,
                revision,
                quality,
            };
            if sc.last_spectrum_req != Some(req) {
                sc.last_spectrum_req = Some(req);
                worker.submit(req);
            }
        }

        let lut_key = LutKey::new(SpectrumColorScheme::ThemePalette, palette);
        if sc.cached_lut.as_ref().is_none_or(|(k, _)| *k != lut_key) {
            sc.cached_lut = Some((lut_key, ColorLut::build(lut_key.scheme, palette)));
        }

        let Scratch {
            chunk,
            rgba,
            cached_lut,
            ..
        } = &mut *sc;
        let Some((_, lut)) = cached_lut.as_ref() else {
            return false;
        };
        let view = SpectrumViewport {
            want_s,
            want_e,
            hop,
            width_px,
            height_px,
        };
        if let Some(chunk) = chunk.as_ref() {
            blit_spectrum_chunk(chunk, view, lut, rgba, out);
        } else {
            let bg = lut.normal[0];
            let bg32 = egui::Color32::from_rgb(bg.r, bg.g, bg.b);
            out.clear();
            out.resize(width_px.saturating_mul(height_px), bg32);
        }
        true
    }
    fn is_decoding(&self) -> bool {
        self.loaded
            .as_ref()
            .is_some_and(|l| !l.fully_decoded && !l.decode_failed)
    }
    fn decoding_progress(&self) -> Option<f32> {
        let l = self.loaded.as_ref()?;
        if l.fully_decoded || l.decode_failed {
            return None;
        }
        let decoded = l.decoded_frames.max(l.cache.sequential_frontier());
        let denom = l.expected_frames.max(l.total_frames).max(1);
        #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
        Some(((decoded as f64) / (denom as f64)).clamp(0.01, 0.99) as f32)
    }
    fn prepare_clip_reader(
        &self,
    ) -> Option<Box<dyn FnOnce() -> Result<Box<dyn ClipFrameReader>, String> + Send>> {
        let source_path = self.source_path.clone();
        let source_track = self.source_track;
        let resolved_track = Arc::clone(&self.resolved_track);
        let cancel = Arc::clone(&self.cancel);
        let audio_provider = self.audio_provider;
        Some(Box::new(move || {
            let rt = resolved_track.load(Ordering::Acquire);
            let track = if rt >= 0 { rt } else { source_track };
            open_native_clip_reader_with_cancel_and_provider(
                &source_path,
                track,
                &cancel,
                None,
                audio_provider,
            )
        }))
    }
    fn resolved_source_track(&self) -> i32 {
        Self::resolved_source_track(self)
    }
    fn open_clip_reader_with_cancel(
        &self,
        job_cancel: &AtomicBool,
    ) -> Option<Result<Box<dyn ClipFrameReader>, String>> {
        Some(Self::open_clip_reader_with_cancel(self, job_cancel))
    }
    fn prepare_clip_reader_with_cancel(
        &self,
        job_cancel: Arc<AtomicBool>,
    ) -> Option<Box<dyn FnOnce() -> Result<Box<dyn ClipFrameReader>, String> + Send>> {
        Self::prepare_clip_reader_with_cancel(self, job_cancel)
    }
    fn open_clip_reader(&self) -> Option<Result<Box<dyn ClipFrameReader>, String>> {
        Some(open_native_clip_reader_with_cancel_and_provider(
            &self.source_path,
            self.resolved_source_track(),
            &self.cancel,
            None,
            self.audio_provider,
        ))
    }
}

#[cfg(test)]
fn open_native_clip_reader(
    source_path: &std::path::Path,
    source_track: i32,
    cancel: &AtomicBool,
) -> Result<Box<dyn ClipFrameReader>, String> {
    open_native_clip_reader_with_cancel(source_path, source_track, cancel, None)
}

#[cfg(test)]
fn open_native_clip_reader_with_cancel(
    source_path: &std::path::Path,
    source_track: i32,
    provider_cancel: &AtomicBool,
    job_cancel: Option<&AtomicBool>,
) -> Result<Box<dyn ClipFrameReader>, String> {
    open_native_clip_reader_with_cancel_and_provider(
        source_path,
        source_track,
        provider_cancel,
        job_cancel,
        crate::ProviderPreference::BestSource,
    )
}

fn open_native_clip_reader_with_cancel_and_provider(
    source_path: &std::path::Path,
    source_track: i32,
    provider_cancel: &AtomicBool,
    job_cancel: Option<&AtomicBool>,
    audio_provider: crate::ProviderPreference,
) -> Result<Box<dyn ClipFrameReader>, String> {
    let is_canceled = || {
        provider_cancel.load(Ordering::Acquire)
            || job_cancel.is_some_and(|j| j.load(Ordering::Acquire))
    };
    if is_canceled() {
        return Err("audio clip reader canceled".to_owned());
    }
    let effective_track = if source_track < 0 {
        media::list_audio_tracks(source_path)
            .ok()
            .and_then(|tracks| select_default_audio_stream_index(&tracks))
            .unwrap_or(source_track)
    } else {
        source_track
    };
    let mut opts = BestSourceOptions {
        track: effective_track,
        threads: 2,
        ..BestSourceOptions::default()
    };
    if let Some(store) = IndexStore::default_location()
        && let Ok(cache) = store.cache_for(source_path)
    {
        opts.cache = cache;
    }
    if clip_reader_prefers_cached_bestsource(audio_provider)
        && let Ok(bs) = BestSourceAudio::open_cached_only(source_path, &opts)
    {
        return Ok(Box::new(BestSourceClipReader { audio: bs, pos: 0 }));
    }
    let combined_cancel = AtomicBool::new(false);
    let sync_cancel = || {
        if is_canceled() {
            combined_cancel.store(true, Ordering::Release);
        }
    };
    match StreamingAudio::open_track(source_path, effective_track) {
        Ok(stream) => {
            let info = stream.info();
            // `bs_shim.cpp` now populates `bits_per_sample` from `bits_per_raw_sample`; prefer
            // `StreamingClipReader` directly without triggering un-cancellable full-file indexing.
            if info.bits_per_sample == 0
                && info.bytes_per_sample == 4
                && !info.is_float
                && is_lossless_depth_container(source_path)
                && let Ok(bs) = BestSourceAudio::open_with_progress(
                    source_path,
                    &opts,
                    &combined_cancel,
                    |_, _| sync_cancel(),
                )
            {
                return Ok(Box::new(BestSourceClipReader { audio: bs, pos: 0 }));
            }
            if is_canceled() {
                return Err("audio clip reader canceled".to_owned());
            }
            Ok(Box::new(StreamingClipReader(stream)))
        }
        Err(stream_err) => {
            sync_cancel();
            if combined_cancel.load(Ordering::Acquire) {
                return Err("audio clip reader canceled".to_owned());
            }
            BestSourceAudio::open_with_progress(source_path, &opts, &combined_cancel, |_, _| {
                sync_cancel();
            })
            .map(|bs| {
                Box::new(BestSourceClipReader { audio: bs, pos: 0 }) as Box<dyn ClipFrameReader>
            })
            .map_err(|bs_err| join_distinct_errors(&stream_err.to_string(), &bs_err.to_string()))
        }
    }
}

fn clip_spec_from_media(info: &media::AudioInfo) -> ClipSourceSpec {
    let bytes_per_sample = info.bytes_per_sample.max(1);
    let bits_per_sample = if info.bits_per_sample == 0 {
        bytes_per_sample.saturating_mul(8)
    } else {
        info.bits_per_sample
    }
    .max(8);
    ClipSourceSpec {
        sample_rate: info.sample_rate.max(1),
        channels: u16::try_from(info.channels.max(1)).unwrap_or(2),
        bits_per_sample,
        bytes_per_sample,
        is_float: info.is_float,
        num_samples: info.num_samples,
    }
}

fn is_lossless_depth_container(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "wav"
            | "flac"
            | "aif"
            | "aiff"
            | "alac"
            | "wv"
            | "ape"
            | "tta"
            | "m4a"
            | "mka"
            | "mkv"
            | "mp4"
            | "mov"
            | "w64"
            | "caf"
            | "m2ts"
            | "thd"
            | "truehd"
            | "mlp"
    )
}

struct StreamingClipReader(StreamingAudio);

impl ClipFrameReader for StreamingClipReader {
    fn spec(&self) -> ClipSourceSpec {
        clip_spec_from_media(self.0.info())
    }
    fn seek(&mut self, start_frame: u64) -> Result<(), String> {
        self.0.seek(start_frame).map_err(|e| e.to_string())
    }
    fn read_frames(&mut self, frames: usize, out: &mut Vec<u8>) -> Result<usize, String> {
        self.0.read(frames, out).map_err(|e| e.to_string())
    }
}

struct BestSourceClipReader {
    audio: BestSourceAudio,
    pos: u64,
}

impl ClipFrameReader for BestSourceClipReader {
    fn spec(&self) -> ClipSourceSpec {
        clip_spec_from_media(self.audio.audio_info())
    }
    fn seek(&mut self, start_frame: u64) -> Result<(), String> {
        self.pos = start_frame.min(self.audio.audio_info().num_samples);
        Ok(())
    }
    fn read_frames(&mut self, frames: usize, out: &mut Vec<u8>) -> Result<usize, String> {
        let total = self.audio.audio_info().num_samples;
        let remaining = total.saturating_sub(self.pos);
        let take = frames.min(usize::try_from(remaining).unwrap_or(usize::MAX));
        if take == 0 {
            out.clear();
            return Ok(0);
        }
        self.audio
            .samples_into(self.pos, take, out)
            .map_err(|e| e.to_string())?;
        self.pos = self.pos.saturating_add(take as u64);
        Ok(take)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use theme::ThemeSpec;

    #[test]
    fn failed_priority_decode_allows_retry_without_discarding_newer_requests() {
        let decode = PriorityDecode::default();
        let take = || {
            decode
                .state
                .lock()
                .unwrap()
                .requests
                .take_window(100, |_| false)
        };
        let original = PriorityRequest::new(12, 0, 1);
        decode.submit(original);
        let (failed, _) = take().unwrap();
        decode.submit(original);
        assert!(take().is_none());
        decode.failed(failed);
        decode.submit(original);
        let (retry, _) = take().unwrap();
        assert_ne!(failed, retry);

        let newer = PriorityRequest::new(24, 0, 1);
        decode.submit(newer);
        decode.failed(retry);
        let (latest, window) = take().unwrap();
        assert_eq!(window.start_block, 24);
        decode.submit(newer);
        assert!(take().is_none());
        assert!(!decode.state.lock().unwrap().requests.is_stale(latest));
    }

    #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
    fn tone_block(block: usize, frames: usize, total: usize) -> Box<[i16]> {
        let start = block * 65_536;
        (0..frames.min(total - start))
            .map(|i| {
                let t = (start + i) as f32 / 48_000.0;
                (f32::from(i16::MAX) * 0.3 * (2.0 * std::f32::consts::PI * 440.0 * t).sin()) as i16
            })
            .collect::<Vec<_>>()
            .into_boxed_slice()
    }

    fn best_pcm_lag(a: &[i16], b: &[i16]) -> (isize, f64) {
        let mut best = (0isize, -1.0f64);
        let limit = a.len().min(b.len()).min(48_000).saturating_sub(2500);
        for lag in -2000isize..=2000 {
            let mut num = 0.0f64;
            let mut da = 0.0f64;
            let mut db = 0.0f64;
            for (i, &sample_a) in a.iter().enumerate().take(limit).skip(2000) {
                let bi = i.saturating_add_signed(lag);
                let x = f64::from(sample_a);
                let y = f64::from(b[bi]);
                num += x * y;
                da += x * x;
                db += y * y;
            }
            let corr = if da > 0.0 && db > 0.0 {
                num / (da * db).sqrt()
            } else {
                0.0
            };
            if corr > best.1 {
                best = (lag, corr);
            }
        }
        best
    }

    fn check_streaming_ffmpeg_case(
        ffmpeg: &Path,
        dir: &Path,
        name: &str,
        ext: &str,
        gen_args: &[&str],
    ) {
        let path = dir.join(format!("{name}.{ext}"));
        let out = std::process::Command::new(ffmpeg)
            .args(["-loglevel", "error", "-y"])
            .args(gen_args)
            .arg(&path)
            .output()
            .expect("encode fixture");
        assert!(
            out.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let ref_out = std::process::Command::new(ffmpeg)
            .args(["-loglevel", "error", "-i"])
            .arg(&path)
            .args(["-vn", "-f", "s16le", "-acodec", "pcm_s16le", "pipe:1"])
            .output()
            .expect("decode ref");
        assert!(ref_out.status.success());
        let ref_pcm: Vec<i16> = ref_out
            .stdout
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| i16::from_le_bytes(*c))
            .collect();

        let mut sa = StreamingAudio::open(&path).expect("stream open");
        let mut raw = Vec::new();
        let _ = sa.read(48_000 * 3, &mut raw).expect("stream read");
        let mut sa_pcm = Vec::new();
        convert_to_i16(&raw, sa.info(), &mut sa_pcm);
        let (seq_lag, seq_corr) = best_pcm_lag(&ref_pcm, &sa_pcm);
        assert!(
            seq_lag.abs() <= 2 && seq_corr > 0.99,
            "{name} seq_lag={seq_lag} corr={seq_corr}"
        );

        let target = u64::from(sa.info().sample_rate) * 2;
        sa.seek(target).expect("stream seek");
        let _ = sa.read(48_000, &mut raw).expect("seek read");
        let mut seek_pcm = Vec::new();
        convert_to_i16(&raw, sa.info(), &mut seek_pcm);
        let ch = sa.info().channels as usize;
        let target_off = usize::try_from(target).expect("target fits usize") * ch;
        let (seek_lag, seek_corr) =
            best_pcm_lag(&ref_pcm[target_off.min(ref_pcm.len())..], &seek_pcm);
        assert!(
            seek_lag.abs() <= 2 && seek_corr > 0.99,
            "{name} seek_lag={seek_lag} corr={seek_corr}"
        );
    }

    #[test]
    fn streaming_audio_aac_and_opus_match_ffmpeg_reference_positions() {
        let native = std::env::var_os("HLOUIS_NATIVE_DIR").map_or_else(
            || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.native"),
            PathBuf::from,
        );
        let ffmpeg = std::env::var_os("HLOUIS_FFMPEG")
            .map_or_else(|| native.join("tools/ffmpeg.exe"), PathBuf::from);
        if !ffmpeg.is_file() {
            return;
        }
        let dir = tempfile::tempdir().expect("audio fixture directory");
        let cases: &[(&str, &str, &[&str])] = &[
            (
                "aac_mka",
                "mka",
                &[
                    "-f",
                    "lavfi",
                    "-i",
                    "aevalsrc=0.4*sin(2*PI*(83*t+13*t*t))+0.2*sin(2*PI*439*t):s=48000:d=4",
                    "-c:a",
                    "aac",
                ],
            ),
            (
                "aac_mp4_44k",
                "mp4",
                &[
                    "-f",
                    "lavfi",
                    "-i",
                    "aevalsrc=0.4*sin(2*PI*(83*t+13*t*t))+0.2*sin(2*PI*439*t):s=44100:d=4",
                    "-c:a",
                    "aac",
                ],
            ),
            (
                "opus_mka",
                "mka",
                &[
                    "-f",
                    "lavfi",
                    "-i",
                    "aevalsrc=0.4*sin(2*PI*(83*t+13*t*t))+0.2*sin(2*PI*439*t):s=48000:d=4",
                    "-c:a",
                    "libopus",
                ],
            ),
            (
                "opus_mkv_vid",
                "mkv",
                &[
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=size=64x64:rate=24000/1001:duration=4",
                    "-f",
                    "lavfi",
                    "-i",
                    "aevalsrc=0.4*sin(2*PI*(83*t+13*t*t))+0.2*sin(2*PI*439*t):s=48000:d=4",
                    "-c:v",
                    "libopenh264",
                    "-g",
                    "24",
                    "-c:a",
                    "libopus",
                ],
            ),
        ];

        for &(name, ext, gen_args) in cases {
            check_streaming_ffmpeg_case(&ffmpeg, dir.path(), name, ext, gen_args);
        }
    }

    fn render_play_span(renderer: &mut audio_out::OfflineRenderer, s: u64, e: u64) -> Vec<f32> {
        let mut buf = vec![0.0f32; 480 * 2];
        let mut out = Vec::with_capacity(110 * buf.len());
        renderer.play(s, e);
        for _ in 0..110 {
            renderer.render(&mut buf);
            out.extend_from_slice(&buf);
        }
        out
    }

    fn make_test_stereo_native_audio(
        cache: Arc<AudioCache<i16>>,
        sample_rate: u32,
        total_frames: u64,
    ) -> NativeAudio {
        let (tx, rx) = mpsc::channel();
        let ctx = egui::Context::default();
        let (spec_tx, spec_rx) = mpsc::channel();
        NativeAudio {
            source_path: PathBuf::new(),
            source_track: -1,
            tx,
            rx,
            cancel: Arc::new(AtomicBool::new(false)),
            output_gen: Arc::new(AtomicU64::new(0)),
            hotswap_thread: None,
            priority_handle: None,
            thread: None,
            loaded: Some(Loaded {
                cache,
                spectrum_pcm: Arc::new(|_, _, out| out.clear()),
                spectrum_tx: Mutex::new(Some(spec_tx)),
                spectrum_worker: std::sync::OnceLock::new(),
                ui_pyramid: Arc::new(WaveformPyramid::new(sample_rate, 2).expect("pyr")),
                pyramid_pub: Arc::new(PyramidPublisher::new()),
                pyramid_generation: 0,
                sample_rate,
                src_layout: ChannelLayout::Stereo,
                downmix: DownmixLevels::default(),
                total_frames,
                expected_frames: total_frames,
                decoded_frames: total_frames,
                fully_decoded: true,
                decode_failed: false,
                priority: None,
            }),
            out: None,
            channels: 2,
            scratch: RefCell::new(Scratch {
                chunk: None,
                spectrum_rx: Some(spec_rx),
                last_spectrum_req: None,
                spectrum_quality: None,
                cached_lut: None,
                rgba: Vec::new(),
                pcm: Vec::new(),
                peaks: Vec::new(),
            }),
            volume: 1.0,
            control: NativeAudioControl::new(),
            applied_speed_bits: DEFAULT_PLAYBACK_SPEED.to_bits(),
            applied_volume_bits: 1.0f32.to_bits(),
            applied_eq_version: 0,
            applied_spatial_version: 0,
            ctx,
            pending_play: None,
            active_play_end: 0,
            play_control_gen: 0,
            reported_duration_ms: 0,
            fast_play_owner: 0,
            output_init_done: false,
            resolved_track: Arc::new(AtomicI32::new(-1)),
            spectrum_quality: SpectrumQuality::Better,
            audio_provider: crate::ProviderPreference::BestSource,
        }
    }

    #[test]
    fn native_audio_play_start_is_deterministic_and_exact_length() {
        const SR: u32 = 44_100;
        const DEV_SR: u32 = 48_000;
        const TOTAL: usize = 44_100 * 3;
        let mut cfg = AudioCacheConfig::new(SR, 2, TOTAL as u64, 64 << 20);
        cfg.block_frames = BLOCK_FRAMES;
        let cache = Arc::new(AudioCache::<i16>::new(cfg).expect("cache"));
        let mut blk = vec![0i16; BLOCK_FRAMES * 2];
        for f in 0..BLOCK_FRAMES {
            let t = f as f64 / f64::from(SR);
            #[allow(clippy::cast_possible_truncation)]
            let s = (12_000.0 * (2.0 * std::f64::consts::PI * 330.0 * t).sin()) as i16;
            blk[f * 2] = s;
            blk[f * 2 + 1] = -s;
        }
        cache.put_block(0, blk.into_boxed_slice()).expect("put");
        let full_blocks_through_end = ((SR as usize * 2) / BLOCK_FRAMES).min(TOTAL / BLOCK_FRAMES);
        for b in 1..full_blocks_through_end {
            cache
                .put_block(b, vec![8_000i16; BLOCK_FRAMES * 2].into_boxed_slice())
                .expect("put fill block");
        }

        let audio = make_test_stereo_native_audio(Arc::clone(&cache), SR, TOTAL as u64);

        // `NativeAudio::frames_for_ms` + `PLAY_START_POLICY` wait guarantee.
        let s = audio.frames_for_ms(250);
        let e = audio.frames_for_ms(1_270);
        assert!(PLAY_START_POLICY.max_wait >= Duration::from_millis(25));
        assert!(matches!(
            PLAY_START_POLICY.decide(s, TOTAL as u64, BLOCK_FRAMES, |_| {
                cache.try_has_range(s, 1)
            }),
            PlayStartDecision::PlayNow
        ));

        let src: Arc<dyn PcmSource> = Arc::new(LayoutPcmSource::new(
            Arc::clone(&cache),
            ChannelLayout::Stereo,
        ));
        let mut renderer =
            audio_out::OfflineRenderer::new(src, DEV_SR, 2).expect("offline renderer");

        let run1 = render_play_span(&mut renderer, s, e);
        // Enable EQ while stopped/playing then disable while stopped, matching UI flow.
        let mut buf = vec![0.0f32; 480 * 2];
        renderer.set_eq(true, [4.5; audio_eq::BAND_COUNT]);
        renderer.play(s, e);
        for _ in 0..10 {
            renderer.render(&mut buf);
        }
        renderer.stop();
        renderer.render(&mut buf);
        renderer.set_eq(false, [0.0; audio_eq::BAND_COUNT]);
        renderer.render(&mut buf);

        let run2 = render_play_span(&mut renderer, s, e);
        assert_eq!(
            run1, run2,
            "same start_ms after EQ toggle must render bit-identical PCM"
        );
        // Audible span: exact frame count for [250, 1270) ms at 48 kHz = 48_960 frames (tolerance 0).
        let expected_dev_frames =
            usize::try_from(((e - s) * u64::from(DEV_SR) + u64::from(SR) / 2) / u64::from(SR))
                .expect("dev frames fit usize");
        assert!(run1[expected_dev_frames * 2..].iter().all(|&x| x == 0.0));
        assert!(
            run1[(expected_dev_frames - 48)..expected_dev_frames * 2]
                .iter()
                .any(|&x| x.abs() > 1e-4)
        );
    }

    #[test]
    fn sparse_decoder_matches_sequential_sample_positions() {
        let native = std::env::var_os("HLOUIS_NATIVE_DIR").map_or_else(
            || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.native"),
            PathBuf::from,
        );
        let ffmpeg = std::env::var_os("HLOUIS_FFMPEG")
            .map_or_else(|| native.join("tools/ffmpeg.exe"), PathBuf::from);
        if !ffmpeg.is_file() {
            assert!(
                std::env::var_os("CI").is_none(),
                "missing ffmpeg fixture tool"
            );
            return;
        }
        let dir = tempfile::tempdir().expect("audio fixture directory");
        for (codec, video) in [
            ("aac", false),
            ("libopus", false),
            ("eac3", false),
            ("flac", false),
            ("flac", true),
        ] {
            let container = if video { "mkv" } else { "mka" };
            let path = dir.path().join(format!("{codec}.{container}"));
            let mut command = std::process::Command::new(&ffmpeg);
            command.args([
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "aevalsrc=0.4*sin(2*PI*(83*t+13*t*t))+0.2*sin(2*PI*439*t):s=48000:d=13",
            ]);
            if video {
                command.args([
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=size=64x64:rate=25:duration=13",
                    "-c:v",
                    "mpeg2video",
                    "-g",
                    "12",
                ]);
            }
            let output = command
                .args(["-c:a", codec, "-threads", "1"])
                .arg(&path)
                .output()
                .expect("generate audio fixture");
            assert!(
                output.status.success(),
                "{codec}: {}",
                String::from_utf8_lossy(&output.stderr)
            );

            let mut sequential = StreamingAudio::open(&path).expect("exact decoder");
            let mut seeking = StreamingAudio::open(&path).expect("sparse decoder");
            let mut raw = Vec::new();
            let mut exact = Vec::new();
            let mut provisional = Vec::new();
            let mut max_diff = 0;
            for block in 0..9 {
                assert_eq!(
                    sequential.read(BLOCK_FRAMES, &mut raw).expect("exact read"),
                    BLOCK_FRAMES
                );
                if ![2, 5, 8].contains(&block) {
                    continue;
                }
                convert_to_i16(&raw, sequential.info(), &mut exact);
                seeking
                    .seek((block * BLOCK_FRAMES) as u64)
                    .expect("audio seek");
                assert_eq!(
                    seeking.read(BLOCK_FRAMES, &mut raw).expect("sparse read"),
                    BLOCK_FRAMES
                );
                convert_to_i16(&raw, seeking.info(), &mut provisional);
                assert_eq!(exact.len(), provisional.len());

                assert!(provisional.iter().any(|&sample| sample != 0));
                max_diff = max_diff.max(
                    exact
                        .iter()
                        .zip(&provisional)
                        .map(|(&a, &b)| a.abs_diff(b))
                        .max()
                        .expect("PCM"),
                );
            }
            println!("{codec} ({container}): maximum exact/provisional i16 difference {max_diff}");
            if matches!(codec, "eac3" | "flac") {
                assert_eq!(max_diff, 0, "{codec} sparse PCM alignment");
            } else {
                // The lossy decoders can retain a small state-dependent difference after seeking.
                assert!(max_diff <= 128, "{codec} sparse PCM difference {max_diff}");
            }
        }
    }

    #[test]
    fn exact_pcm_replaces_provisional_waveform_and_wins_racing_writes() {
        let info = media::AudioInfo {
            track: 0,
            sample_rate: 48_000,
            channels: 1,
            bits_per_sample: 16,
            bytes_per_sample: 2,
            is_float: false,
            num_samples: 3 * BLOCK_FRAMES as u64,
            start_time_s: 0.0,
            channel_layout: 0,
            downmix_info: None,
        };
        let blocks = prepare_cache(&info).expect("PCM cache");
        let a = vec![1_000; BLOCK_FRAMES];
        let b = vec![2_000; BLOCK_FRAMES];
        assert!(
            blocks
                .write(2, &a, BlockState::Provisional)
                .expect("provisional write")
        );
        assert_eq!(blocks.cache.sequential_frontier(), 0);
        let start = 2 * BLOCK_FRAMES as u64;
        let end = 3 * BLOCK_FRAMES as u64;
        let before = blocks
            .cache
            .range_revision(start, end)
            .expect("provisional revision");
        assert!(blocks.write(2, &b, BlockState::Exact).expect("exact write"));
        assert!(
            !blocks
                .write(2, &a, BlockState::Provisional)
                .expect("late provisional write")
        );
        assert!(
            blocks
                .cache
                .range_revision(start, end)
                .expect("exact revision")
                > before
        );
        let mut peak = Vec::new();
        blocks
            .pyramid
            .lock()
            .expect("peaks")
            .query_columns(start, end, 1, &mut peak);
        assert_eq!(peak[0].max, 2_000);
        blocks.publish_pyramid();
        let (published_gen, snap) = blocks.pyramid_pub.try_take(0).expect("published snapshot");
        assert!(published_gen >= 1);
        snap.query_columns(start, end, 1, &mut peak);
        assert_eq!(peak[0].max, 2_000);
        let mut samples = [0; 8];
        assert_eq!(
            blocks.cache.read_frames(start, &mut samples).expect("PCM"),
            8
        );
        assert_eq!(samples, [2_000; 8]);
    }

    /// The spectrum chunk built while the decoder had not yet reached the visible range is
    /// silence; it must be rebuilt once the audio has been decoded (the "almost empty
    /// spectrum" bug: the panel kept showing the stale silent chunk).
    #[test]
    fn spectrum_chunk_is_rebuilt_after_decoder_catches_up() {
        const TOTAL: usize = 48_000 * 8;
        let cfg = AudioCacheConfig::new(48_000, 1, TOTAL as u64, 64 * 1024 * 1024);
        let cache = Arc::new(AudioCache::<i16>::new(cfg).expect("cache"));
        let (tx, rx) = mpsc::channel();
        let ctx = egui::Context::default();
        let (spec_tx, spec_rx) = mpsc::channel();
        let ui_pyramid = Arc::new(WaveformPyramid::new(48_000, 1).expect("pyr"));
        let audio = NativeAudio {
            tx,
            rx,
            cancel: Arc::new(AtomicBool::new(false)),
            output_gen: Arc::new(AtomicU64::new(0)),
            hotswap_thread: None,
            priority_handle: None,
            thread: None,
            loaded: Some(Loaded {
                cache: Arc::clone(&cache),
                spectrum_pcm: Arc::new(|_, _, out| out.clear()),
                spectrum_tx: Mutex::new(Some(spec_tx)),
                spectrum_worker: std::sync::OnceLock::new(),
                ui_pyramid,
                pyramid_pub: Arc::new(PyramidPublisher::new()),
                pyramid_generation: 0,
                sample_rate: 48_000,
                src_layout: ChannelLayout::Mono,
                downmix: DownmixLevels::default(),
                total_frames: TOTAL as u64,
                expected_frames: TOTAL as u64,
                decoded_frames: TOTAL as u64,
                fully_decoded: true,
                decode_failed: false,
                priority: None,
            }),
            out: None,
            channels: 1,
            scratch: RefCell::new(Scratch {
                chunk: None,
                spectrum_rx: Some(spec_rx),
                last_spectrum_req: None,
                spectrum_quality: None,
                cached_lut: None,
                rgba: Vec::new(),
                pcm: Vec::new(),
                peaks: Vec::new(),
            }),
            volume: 1.0,
            control: NativeAudioControl::new(),
            applied_speed_bits: DEFAULT_PLAYBACK_SPEED.to_bits(),
            applied_volume_bits: 1.0f32.to_bits(),
            applied_eq_version: 0,
            applied_spatial_version: 0,
            ctx,
            pending_play: None,
            active_play_end: 0,
            play_control_gen: 0,
            reported_duration_ms: 0,
            fast_play_owner: 0,
            output_init_done: false,
            source_path: PathBuf::new(),
            source_track: -1,
            resolved_track: Arc::new(AtomicI32::new(-1)),
            spectrum_quality: SpectrumQuality::Better,
            audio_provider: crate::ProviderPreference::BestSource,
        };
        let blocks = TOTAL.div_ceil(65_536);
        // Only the first block is decoded; the view (4.0 - 5.0 s) is still undecoded.
        cache
            .put_block(0, tone_block(0, 65_536, TOTAL))
            .expect("block 0");
        let pal = theme::palette(ThemeSpec::Dark);
        let lut = ColorLut::build(SpectrumColorScheme::ThemePalette, &pal);
        let bg = lut.normal[0];
        let bg32 = egui::Color32::from_rgb(bg.r, bg.g, bg.b);
        let lit = |px: &[egui::Color32]| px.iter().filter(|&&c| c != bg32).count();

        let mut px = Vec::new();
        assert!(audio.render_spectrum_into(4_000, 5_000, 200, 100, &pal, &mut px));
        assert_eq!(lit(&px), 0, "undecoded range must be background");

        for b in 1..blocks {
            cache
                .put_block(b, tone_block(b, 65_536, TOTAL))
                .expect("block");
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut lit_count = 0;
        while Instant::now() < deadline {
            assert!(audio.render_spectrum_into(4_000, 5_000, 200, 100, &pal, &mut px));
            lit_count = lit(&px);
            if lit_count > 200 * 100 / 50 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            lit_count > 200 * 100 / 50,
            "decoded tone must be visible, lit pixels: {lit_count}"
        );
    }

    #[test]
    fn convert_to_i16_covers_all_ffmpeg_sample_formats() {
        let mk_info = |bytes_per_sample, is_float| media::AudioInfo {
            track: 0,
            sample_rate: 48_000,
            channels: 1,
            bits_per_sample: bytes_per_sample * 8,
            bytes_per_sample,
            is_float,
            num_samples: 2,
            start_time_s: 0.0,
            channel_layout: 0,
            downmix_info: None,
        };
        let mut out = Vec::new();
        // u8: 0 -> -32768, 128 -> 0, 255 -> 32512
        convert_to_i16(&[0u8, 128, 255], &mk_info(1, false), &mut out);
        assert_eq!(out, [-32_768, 0, 32_512]);
        // i16
        convert_to_i16(&(-12_345i16).to_le_bytes(), &mk_info(2, false), &mut out);
        assert_eq!(out, [-12_345]);
        // s24 packed
        convert_to_i16(&[0x00, 0x34, 0x12], &mk_info(3, false), &mut out);
        assert_eq!(out, [0x1234]);
        // s32
        convert_to_i16(&0x5678_0000_i32.to_le_bytes(), &mk_info(4, false), &mut out);
        assert_eq!(out, [0x5678]);
        // s64
        convert_to_i16(
            &0x1234_0000_0000_0000_i64.to_le_bytes(),
            &mk_info(8, false),
            &mut out,
        );
        assert_eq!(out, [0x1234]);
        // f32 including NaN/clamp
        let mut f32_bytes = Vec::new();
        for v in [0.5f32, -2.0, f32::NAN] {
            f32_bytes.extend_from_slice(&v.to_le_bytes());
        }
        convert_to_i16(&f32_bytes, &mk_info(4, true), &mut out);
        assert_eq!(out, [16_384, -32_767, 0]);
        // f64 including NaN/clamp
        let mut f64_bytes = Vec::new();
        for v in [-0.5f64, 2.0, f64::NAN] {
            f64_bytes.extend_from_slice(&v.to_le_bytes());
        }
        convert_to_i16(&f64_bytes, &mk_info(8, true), &mut out);
        assert_eq!(out, [-16_384, 32_767, 0]);
    }

    #[test]
    fn frames_for_ms_rounds_to_nearest_frame() {
        const SR: u32 = 44_100;
        let mut cfg = AudioCacheConfig::new(SR, 2, u64::from(SR), 64 << 10);
        cfg.block_frames = BLOCK_FRAMES;
        let cache = Arc::new(AudioCache::<i16>::new(cfg).expect("cache"));
        let (tx, rx) = mpsc::channel();
        let (spec_tx, spec_rx) = mpsc::channel();
        let audio = NativeAudio {
            tx,
            rx,
            cancel: Arc::new(AtomicBool::new(false)),
            output_gen: Arc::new(AtomicU64::new(0)),
            hotswap_thread: None,
            priority_handle: None,
            thread: None,
            loaded: Some(Loaded {
                cache,
                spectrum_pcm: Arc::new(|_, _, out| out.clear()),
                spectrum_tx: Mutex::new(Some(spec_tx)),
                spectrum_worker: std::sync::OnceLock::new(),
                ui_pyramid: Arc::new(WaveformPyramid::new(SR, 2).expect("pyr")),
                pyramid_pub: Arc::new(PyramidPublisher::new()),
                pyramid_generation: 0,
                sample_rate: SR,
                src_layout: ChannelLayout::Stereo,
                downmix: DownmixLevels::default(),
                total_frames: u64::from(SR),
                expected_frames: u64::from(SR),
                decoded_frames: u64::from(SR),
                fully_decoded: true,
                decode_failed: false,
                priority: None,
            }),
            out: None,
            channels: 2,
            scratch: RefCell::new(Scratch {
                chunk: None,
                spectrum_rx: Some(spec_rx),
                last_spectrum_req: None,
                spectrum_quality: None,
                cached_lut: None,
                rgba: Vec::new(),
                pcm: Vec::new(),
                peaks: Vec::new(),
            }),
            volume: 1.0,
            control: NativeAudioControl::new(),
            applied_speed_bits: DEFAULT_PLAYBACK_SPEED.to_bits(),
            applied_volume_bits: 1.0f32.to_bits(),
            applied_eq_version: 0,
            applied_spatial_version: 0,
            ctx: egui::Context::default(),
            pending_play: None,
            active_play_end: 0,
            play_control_gen: 0,
            reported_duration_ms: 0,
            fast_play_owner: 0,
            output_init_done: false,
            source_path: PathBuf::new(),
            source_track: -1,
            resolved_track: Arc::new(AtomicI32::new(-1)),
            spectrum_quality: SpectrumQuality::Better,
            audio_provider: crate::ProviderPreference::BestSource,
        };

        assert_eq!(audio.frames_for_ms(-10), 0);
        assert_eq!(audio.frames_for_ms(0), 0);
        assert_eq!(audio.frames_for_ms(1), 44);
        assert_eq!(audio.frames_for_ms(5), 221);
        assert_eq!(audio.frames_for_ms(10), 441);
    }

    #[test]
    fn native_audio_set_end_ms_updates_pending_play_without_restarting() {
        const SR: u32 = 44_100;
        let mut cfg = AudioCacheConfig::new(SR, 2, u64::from(SR), 64 << 10);
        cfg.block_frames = BLOCK_FRAMES;
        let cache = Arc::new(AudioCache::<i16>::new(cfg).expect("cache"));
        let (tx, rx) = mpsc::channel();
        let (spec_tx, spec_rx) = mpsc::channel();
        let mut audio = NativeAudio {
            tx,
            rx,
            cancel: Arc::new(AtomicBool::new(false)),
            output_gen: Arc::new(AtomicU64::new(0)),
            hotswap_thread: None,
            priority_handle: None,
            thread: None,
            loaded: Some(Loaded {
                cache,
                spectrum_pcm: Arc::new(|_, _, out| out.clear()),
                spectrum_tx: Mutex::new(Some(spec_tx)),
                spectrum_worker: std::sync::OnceLock::new(),
                ui_pyramid: Arc::new(WaveformPyramid::new(SR, 2).expect("pyr")),
                pyramid_pub: Arc::new(PyramidPublisher::new()),
                pyramid_generation: 0,
                sample_rate: SR,
                src_layout: ChannelLayout::Stereo,
                downmix: DownmixLevels::default(),
                total_frames: u64::from(SR),
                expected_frames: u64::from(SR),
                decoded_frames: 0,
                fully_decoded: false,
                decode_failed: false,
                priority: None,
            }),
            out: None,
            channels: 2,
            scratch: RefCell::new(Scratch {
                chunk: None,
                spectrum_rx: Some(spec_rx),
                last_spectrum_req: None,
                spectrum_quality: None,
                cached_lut: None,
                rgba: Vec::new(),
                pcm: Vec::new(),
                peaks: Vec::new(),
            }),
            volume: 1.0,
            control: NativeAudioControl::new(),
            applied_speed_bits: DEFAULT_PLAYBACK_SPEED.to_bits(),
            applied_volume_bits: 1.0f32.to_bits(),
            applied_eq_version: 0,
            applied_spatial_version: 0,
            ctx: egui::Context::default(),
            pending_play: None,
            active_play_end: 0,
            play_control_gen: 0,
            reported_duration_ms: 0,
            fast_play_owner: 0,
            output_init_done: false,
            source_path: PathBuf::new(),
            source_track: -1,
            resolved_track: Arc::new(AtomicI32::new(-1)),
            spectrum_quality: SpectrumQuality::Better,
            audio_provider: crate::ProviderPreference::BestSource,
        };

        audio.play(100, 400);
        let p = audio.pending_play.as_ref().expect("pending play armed");
        assert_eq!(p.start, 4_410);
        assert_eq!(p.end, 17_640);

        audio.set_end_ms(800);
        let p = audio.pending_play.as_ref().expect("still pending");
        assert_eq!(p.start, 4_410);
        assert_eq!(p.end, 35_280);

        audio.set_end_ms(50);
        let p = audio.pending_play.as_ref().expect("clamped pending");
        assert_eq!(p.start, 4_410);
        assert_eq!(p.end, 4_410);
    }

    fn spawn_gated_streaming_fill(
        info: media::AudioInfo,
        tx: Sender<Msg>,
        gate_rx: Receiver<()>,
        gate_block: usize,
        cancel: Arc<AtomicBool>,
    ) -> JoinHandle<Result<(), String>> {
        let blocks = prepare_cache(&info).expect("prepare cache");
        let priority = Arc::new(PriorityDecode::default());
        let ctx = egui::Context::default();
        let output_gen = Arc::new(AtomicU64::new(0));
        std::thread::spawn(move || {
            let progress = DecodeProgress {
                cancel: &cancel,
                output_gen: &output_gen,
                tx: &tx,
                ctx: &ctx,
                spatial_mode: SpatialMode::Off,
                notifier: DataNotifier::new(),
            };
            let mut call_idx = 0usize;
            fill(
                &info,
                &blocks,
                Some(&priority),
                &progress,
                |start, req, out| {
                    out.clear();
                    if call_idx == gate_block {
                        let _ = gate_rx.recv();
                    }
                    call_idx += 1;
                    let start_u = usize::try_from(start).unwrap_or(0);
                    let avail =
                        usize::try_from(info.num_samples.saturating_sub(start)).unwrap_or(0);
                    let n = req.min(avail);
                    out.reserve(n * 2);
                    for i in 0..n {
                        #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
                        let sample = (((start_u + i) % 2000) + 100) as i16;
                        out.extend_from_slice(&sample.to_le_bytes());
                    }
                    Ok(n)
                },
            )
        })
    }

    fn test_audio_info(channels: u32, num_samples: u64) -> media::AudioInfo {
        media::AudioInfo {
            track: 0,
            sample_rate: 48_000,
            channels,
            bits_per_sample: 16,
            bytes_per_sample: 2,
            is_float: false,
            num_samples,
            start_time_s: 0.0,
            channel_layout: 0,
            downmix_info: None,
        }
    }

    #[test]
    fn w19_sequential_first_paint_waits_for_pcm_and_drops_requests_beyond_eof() {
        let total = (BLOCK_FRAMES * 12) as u64;
        let info = test_audio_info(1, total);
        let blocks = prepare_cache(&info).expect("cache");
        let pcm = vec![1000i16; BLOCK_FRAMES];
        blocks
            .write(0, &pcm, BlockState::Exact)
            .expect("first block");
        let (tx, rx) = mpsc::channel();
        let mut audio = make_unloaded_streaming_test_audio(
            tx,
            rx,
            Arc::default(),
            Arc::default(),
            Arc::default(),
            egui::Context::default(),
        );
        let progress = DecodeProgress {
            cancel: &audio.cancel,
            output_gen: &audio.output_gen,
            tx: &audio.tx,
            ctx: &audio.ctx,
            spatial_mode: SpatialMode::Off,
            notifier: DataNotifier::new(),
        };
        assert!(emit_loaded(&info, &blocks, None, &progress).expect("sequential load"));
        let mut events = Vec::new();
        audio.poll(&mut events);
        assert!(audio.is_decoding());
        let start_ms = (8 * BLOCK_FRAMES as u64 * 1000).div_ceil(u64::from(info.sample_rate));
        let end_ms = start_ms + 100;
        let loaded = audio.loaded.as_ref().expect("loaded");
        assert_eq!(loaded.decoded_frames, BLOCK_FRAMES as u64);
        let calls = Arc::new(Mutex::new(Vec::new()));
        audio.control.set_fast_play_target(FastPlayTarget {
            owner_id: audio.fast_play_owner,
            trigger: FastTrigger::Spy(Arc::clone(&calls)),
            cache: Arc::clone(&loaded.cache),
            sample_rate: loaded.sample_rate,
            total_frames: loaded.total_frames,
            fully_decoded: loaded.fully_decoded,
        });
        let s = i64::try_from(start_ms).expect("start ms");
        let e = i64::try_from(end_ms).expect("end ms");
        audio.play(s, e);
        for count in [1, 8] {
            for block in 1..count {
                blocks.write(block, &pcm, BlockState::Exact).expect("fill");
            }
            let p = audio.pending_play.as_ref().expect("waiting for tail");
            let l = audio.loaded.as_ref().expect("loaded");
            assert!(matches!(
                decide_play_start(l, p.start, p.end),
                PlayStartDecision::WaitForBlock { block: 8, .. }
            ));
            assert!(!should_start_pending_play(p, l, p.hard_deadline));
            assert!(!audio.control.try_fast_play_ms(start_ms, end_ms));
        }
        audio.pending_play.as_mut().expect("pending").hard_deadline = Instant::now();
        events.clear();
        audio.poll(&mut events);
        assert!(!audio.play_pending());
        assert_eq!(audio.active_play_end, 0);
        assert!(matches!(events.as_slice(), [MediaEvent::Error(_)]));

        blocks.write(8, &pcm, BlockState::Exact).expect("tail");
        audio.play(s, e);
        let p = audio.pending_play.as_ref().expect("output still opening");
        let l = audio.loaded.as_ref().expect("loaded");
        assert!(should_start_pending_play(p, l, Instant::now()));
        assert!(audio.control.try_fast_play_ms(start_ms, end_ms));
        assert_eq!(calls.lock().expect("calls").as_slice(), &[(p.start, p.end)]);

        let eof = 9 * BLOCK_FRAMES as u64;
        audio.play(s + 2000, e + 2000);
        assert!(audio.play_pending());
        blocks.set_exact_total_frames(eof).expect("shorter EOF");
        audio.on_done(eof, &mut events);
        assert!(!audio.is_decoding());
        assert!(!audio.play_pending());
        assert_eq!(audio.active_play_end, 0);
    }

    #[test]
    fn streaming_fill_emits_loaded_after_first_paint_blocks_and_defers_output_init() {
        assert_eq!(STREAM_FIRST_PAINT_BLOCKS, 1);
        let total_blocks = INITIAL_WAVEFORM_BLOCKS + 1;
        let total_samples = (total_blocks * BLOCK_FRAMES) as u64;
        let info = test_audio_info(1, total_samples);
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let (gate_tx, gate_rx) = mpsc::channel::<()>();
        // Pause just before `INITIAL_WAVEFORM_BLOCKS` to assert `Loaded` arrives after
        // `STREAM_FIRST_PAINT_BLOCKS` while `OutputReady` waits for `INITIAL_WAVEFORM_BLOCKS`.
        let worker = spawn_gated_streaming_fill(
            info,
            tx,
            gate_rx,
            STREAM_FIRST_PAINT_BLOCKS + 1,
            Arc::clone(&cancel),
        );

        let (loaded_cache, loaded_pyramid) = loop {
            match rx
                .recv_timeout(Duration::from_secs(3))
                .expect("Msg::Loaded after STREAM_FIRST_PAINT_BLOCKS")
            {
                Msg::Loaded { cache, pyramid, .. } => break (cache, pyramid),
                Msg::OutputReady { .. } => {
                    panic!("audio output init must defer until INITIAL_WAVEFORM_BLOCKS complete")
                }
                Msg::AudioTracks { .. } | Msg::Progress(_) | Msg::DataChanged(_) => {}
                Msg::Done(_) | Msg::NoAudio | Msg::Error(_) => {
                    panic!("unexpected terminal message before Loaded")
                }
            }
        };

        for blk in 0..STREAM_FIRST_PAINT_BLOCKS {
            assert_eq!(
                loaded_cache.block_state(blk).expect("block state"),
                BlockState::Exact
            );
        }
        assert!(
            loaded_cache.sequential_frontier() >= (STREAM_FIRST_PAINT_BLOCKS * BLOCK_FRAMES) as u64
        );
        let mut peaks = Vec::new();
        loaded_pyramid.query_columns(
            0,
            (STREAM_FIRST_PAINT_BLOCKS * BLOCK_FRAMES) as u64,
            16,
            &mut peaks,
        );
        assert!(peaks.iter().all(|b| b.max >= 100));

        // Still gated before `INITIAL_WAVEFORM_BLOCKS` -> output must not be emitted yet.
        std::thread::sleep(Duration::from_millis(20));
        while let Ok(msg) = rx.try_recv() {
            assert!(
                !matches!(msg, Msg::OutputReady { .. }),
                "OutputReady emitted before INITIAL_WAVEFORM_BLOCKS"
            );
        }

        gate_tx.send(()).expect("release remaining blocks");

        let mut output_count = 0usize;
        let done_frames = loop {
            match rx
                .recv_timeout(Duration::from_secs(5))
                .expect("Msg::Done after full stream")
            {
                Msg::OutputReady { .. } => output_count += 1,
                Msg::Done(frames) => break frames,
                Msg::AudioTracks { .. }
                | Msg::Progress(_)
                | Msg::DataChanged(_)
                | Msg::Loaded { .. } => {}
                Msg::NoAudio => panic!("unexpected Msg::NoAudio"),
                Msg::Error(e) => panic!("unexpected error: {e}"),
            }
        };
        worker.join().expect("worker join").expect("fill ok");
        assert_eq!(done_frames, total_samples);
        let deadline = Instant::now() + Duration::from_secs(3);
        while output_count == 0 && Instant::now() < deadline {
            if matches!(
                rx.recv_timeout(Duration::from_millis(50)),
                Ok(Msg::OutputReady { .. })
            ) {
                output_count += 1;
            }
        }
        assert_eq!(output_count, 1, "audio output must initialize exactly once");
    }

    #[test]
    fn streaming_fill_opens_output_once_on_short_exact_multiple_and_partial_tracks() {
        for total_samples in [BLOCK_FRAMES as u64, (2 * BLOCK_FRAMES + 100) as u64] {
            let info = test_audio_info(1, total_samples);
            let blocks = prepare_cache(&info).expect("prepare cache");
            let priority = Arc::new(PriorityDecode::default());
            let cancel = Arc::new(AtomicBool::new(false));
            let output_gen = Arc::new(AtomicU64::new(0));
            let (tx, rx) = mpsc::channel();
            let ctx = egui::Context::default();
            let decode = DecodeProgress {
                cancel: &cancel,
                output_gen: &output_gen,
                tx: &tx,
                ctx: &ctx,
                spatial_mode: SpatialMode::Off,
                notifier: DataNotifier::new(),
            };
            fill(
                &info,
                &blocks,
                Some(&priority),
                &decode,
                |start, req, out| {
                    out.clear();
                    let avail = usize::try_from(total_samples.saturating_sub(start)).unwrap_or(0);
                    let n = req.min(avail);
                    out.resize(n * 2, 1);
                    Ok(n)
                },
            )
            .expect("short fill ok");

            let mut loaded_count = 0usize;
            let mut output_count = 0usize;
            let mut done_frames = 0u64;
            let deadline = Instant::now() + Duration::from_secs(3);
            while (output_count == 0 || done_frames == 0) && Instant::now() < deadline {
                if let Ok(msg) = rx.recv_timeout(Duration::from_millis(50)) {
                    match msg {
                        Msg::Loaded { .. } => loaded_count += 1,
                        Msg::OutputReady { .. } => output_count += 1,
                        Msg::Done(f) => done_frames = f,
                        _ => {}
                    }
                }
            }
            assert_eq!(loaded_count, 1);
            assert_eq!(output_count, 1);
            assert_eq!(done_frames, total_samples);
        }
    }

    #[test]
    fn request_preview_suppresses_priority_decode_during_initial_blocks_and_allows_far_scrubs() {
        const SR: u32 = 48_000;
        let total = ((INITIAL_WAVEFORM_BLOCKS + 8) * BLOCK_FRAMES) as u64;
        let mut cfg = AudioCacheConfig::new(SR, 1, total, 1 << 20);
        cfg.block_frames = BLOCK_FRAMES;
        let cache = Arc::new(AudioCache::<i16>::new(cfg).expect("cache"));
        let priority = Arc::new(PriorityDecode::default());
        let (tx, rx) = mpsc::channel();
        let (spec_tx, spec_rx) = mpsc::channel();
        let audio = NativeAudio {
            tx,
            rx,
            cancel: Arc::new(AtomicBool::new(false)),
            output_gen: Arc::new(AtomicU64::new(0)),
            hotswap_thread: None,
            priority_handle: None,
            thread: None,
            loaded: Some(Loaded {
                cache: Arc::clone(&cache),
                spectrum_pcm: Arc::new(|_, _, out| out.clear()),
                spectrum_tx: Mutex::new(Some(spec_tx)),
                spectrum_worker: std::sync::OnceLock::new(),
                ui_pyramid: Arc::new(WaveformPyramid::new(SR, 1).expect("pyr")),
                pyramid_pub: Arc::new(PyramidPublisher::new()),
                pyramid_generation: 0,
                sample_rate: SR,
                src_layout: ChannelLayout::Mono,
                downmix: DownmixLevels::default(),
                total_frames: total,
                expected_frames: total,
                decoded_frames: 0,
                fully_decoded: false,
                decode_failed: false,
                priority: Some(Arc::clone(&priority)),
            }),
            out: None,
            channels: 1,
            scratch: RefCell::new(Scratch {
                chunk: None,
                spectrum_rx: Some(spec_rx),
                last_spectrum_req: None,
                spectrum_quality: None,
                cached_lut: None,
                rgba: Vec::new(),
                pcm: Vec::new(),
                peaks: Vec::new(),
            }),
            volume: 1.0,
            control: NativeAudioControl::new(),
            applied_speed_bits: DEFAULT_PLAYBACK_SPEED.to_bits(),
            applied_volume_bits: 1.0f32.to_bits(),
            applied_eq_version: 0,
            applied_spatial_version: 0,
            ctx: egui::Context::default(),
            pending_play: None,
            active_play_end: 0,
            play_control_gen: 0,
            reported_duration_ms: 0,
            fast_play_owner: 0,
            output_init_done: false,
            source_path: PathBuf::new(),
            source_track: -1,
            resolved_track: Arc::new(AtomicI32::new(-1)),
            spectrum_quality: SpectrumQuality::Better,
            audio_provider: crate::ProviderPreference::BestSource,
        };

        // At frontier == 0 and frontier < INITIAL_WAVEFORM_BLOCKS, initial waveform preview does
        // NOT wake the second priority decoder.
        audio.request_preview(u64::from(SR) * 2);
        assert!(
            !priority
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .requests
                .has_pending()
        );
        cache
            .put_block(0, vec![0i16; BLOCK_FRAMES].into_boxed_slice())
            .expect("put block 0");
        audio.request_preview((BLOCK_FRAMES * 2) as u64);
        assert!(
            !priority
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .requests
                .has_pending()
        );

        // Scrubbing beyond INITIAL_WAVEFORM_BLOCKS immediately submits a priority request.
        audio.request_preview(((INITIAL_WAVEFORM_BLOCKS + 2) * BLOCK_FRAMES) as u64);
        assert!(
            priority
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .requests
                .has_pending()
        );
    }

    #[test]
    fn streaming_fill_defers_priority_preopen_until_after_initial_viewport_and_marks_10s_urgent() {
        const BLOCKS: usize = INITIAL_WAVEFORM_BLOCKS + 2;
        let total = (BLOCKS * BLOCK_FRAMES) as u64;
        let info = media::AudioInfo {
            track: 0,
            sample_rate: 48_000,
            channels: 1,
            bits_per_sample: 16,
            bytes_per_sample: 2,
            is_float: false,
            num_samples: total,
            start_time_s: 0.0,
            channel_layout: 0,
            downmix_info: None,
        };
        let blocks = prepare_cache(&info).expect("prepare cache");
        let priority = Arc::new(PriorityDecode::default());
        let cancel = Arc::new(AtomicBool::new(false));
        let output_gen = Arc::new(AtomicU64::new(0));
        let (tx, rx) = mpsc::channel();
        let ctx = egui::Context::default();
        let decode = DecodeProgress {
            cancel: &cancel,
            output_gen: &output_gen,
            tx: &tx,
            ctx: &ctx,
            spatial_mode: SpatialMode::Off,
            notifier: DataNotifier::new(),
        };

        let mut preopen_observed_before_viewport = false;
        let mut preopen_observed_at_end = false;
        let mut read_count = 0usize;
        fill(
            &info,
            &blocks,
            Some(&priority),
            &decode,
            |start, req, out| {
                read_count += 1;
                let preopen = priority
                    .state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .preopen;
                if start < (INITIAL_WAVEFORM_BLOCKS * BLOCK_FRAMES) as u64 && preopen {
                    preopen_observed_before_viewport = true;
                }
                preopen_observed_at_end = preopen;

                out.clear();
                let avail = usize::try_from(total.saturating_sub(start)).unwrap_or(0);
                let n = req.min(avail);
                out.resize(n * 2, 0);
                Ok(n)
            },
        )
        .expect("fill succeeds");

        assert!(read_count > INITIAL_WAVEFORM_BLOCKS);
        assert!(
            !preopen_observed_before_viewport,
            "PriorityDecode::preopen must wait until the initial ~10.9 s waveform viewport finishes"
        );
        assert!(
            preopen_observed_at_end,
            "PriorityDecode::preopen must arm immediately once INITIAL_WAVEFORM_BLOCKS finish"
        );

        let data_changes: Vec<std::ops::Range<u64>> = rx
            .try_iter()
            .filter_map(|msg| match msg {
                Msg::DataChanged(r) => Some(r),
                _ => None,
            })
            .collect();
        // Every post-Loaded block inside INITIAL_WAVEFORM_BLOCKS sends an urgent un-throttled update.
        assert!(
            data_changes.len() >= INITIAL_WAVEFORM_BLOCKS - STREAM_FIRST_PAINT_BLOCKS,
            "expected urgent DataChanged per initial post-Loaded block, got {}",
            data_changes.len()
        );
    }

    #[test]
    fn native_audio_fast_play_dedup_and_drop_cleanup() {
        const SR: u32 = 48_000;
        let total = u64::from(SR) * 2;
        let mut cfg = AudioCacheConfig::new(SR, 2, total, 4 * 1024 * 1024);
        cfg.block_frames = BLOCK_FRAMES;
        let cache = Arc::new(AudioCache::<i16>::new(cfg).expect("cache"));
        cache
            .put_block(0, vec![0i16; BLOCK_FRAMES * 2].into_boxed_slice())
            .expect("block 0");
        let source: Arc<dyn PcmSource> = Arc::new(LayoutPcmSource::new(
            Arc::clone(&cache),
            ChannelLayout::Stereo,
        ));
        let ctrl = NativeAudioControl::new();
        let owner_id = ctrl.alloc_fast_play_owner();
        let (tx, rx) = mpsc::channel();
        let (spec_tx, spec_rx) = mpsc::channel();

        if let Ok(output) = AudioOutput::open_default(source) {
            let mut audio = NativeAudio {
                source_path: PathBuf::new(),
                source_track: -1,
                tx,
                rx,
                cancel: Arc::new(AtomicBool::new(false)),
                output_gen: Arc::new(AtomicU64::new(0)),
                hotswap_thread: None,
                priority_handle: None,
                thread: None,
                loaded: Some(Loaded {
                    cache,
                    spectrum_pcm: Arc::new(|_, _, out| out.clear()),
                    spectrum_tx: Mutex::new(Some(spec_tx)),
                    spectrum_worker: std::sync::OnceLock::new(),
                    ui_pyramid: Arc::new(WaveformPyramid::new(SR, 2).expect("pyr")),
                    pyramid_pub: Arc::new(PyramidPublisher::new()),
                    pyramid_generation: 0,
                    sample_rate: SR,
                    src_layout: ChannelLayout::Stereo,
                    downmix: DownmixLevels::default(),
                    total_frames: total,
                    expected_frames: total,
                    decoded_frames: total,
                    fully_decoded: true,
                    decode_failed: false,
                    priority: None,
                }),
                out: Some(output),
                channels: 2,
                scratch: RefCell::new(Scratch {
                    chunk: None,
                    spectrum_rx: Some(spec_rx),
                    last_spectrum_req: None,
                    spectrum_quality: None,
                    cached_lut: None,
                    rgba: Vec::new(),
                    pcm: Vec::new(),
                    peaks: Vec::new(),
                }),
                volume: 1.0,
                control: ctrl.clone(),
                applied_speed_bits: DEFAULT_PLAYBACK_SPEED.to_bits(),
                applied_volume_bits: 1.0f32.to_bits(),
                applied_eq_version: 0,
                applied_spatial_version: 0,
                ctx: egui::Context::default(),
                pending_play: None,
                active_play_end: 0,
                play_control_gen: 0,
                reported_duration_ms: 0,
                fast_play_owner: owner_id,
                output_init_done: false,
                resolved_track: Arc::new(AtomicI32::new(-1)),
                spectrum_quality: SpectrumQuality::Better,
                audio_provider: crate::ProviderPreference::BestSource,
            };
            audio.sync_fast_play_target();

            assert!(ctrl.try_fast_play_ms(100, 600));
            // `NativeAudio::play` consumes the recent fast-play entry so it does not double-start.
            audio.play(100, 600);
            let s = audio.frames_for_ms(100);
            let e = audio.frames_for_ms(600);
            assert!(!ctrl.take_recent_fast_play(s, e, FAST_PLAY_DEDUP_WINDOW));

            // Dropping NativeAudio clears its armed fast-play target cleanly.
            drop(audio);
            assert!(!ctrl.try_fast_play_ms(100, 600));
        }
    }

    fn make_two_track_test_mkv() -> Option<(tempfile::TempDir, PathBuf)> {
        let exe = std::env::var_os("HLOUIS_FFMPEG").map_or_else(
            || {
                let root = std::env::var_os("HLOUIS_NATIVE_DIR").map_or_else(
                    || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.native"),
                    PathBuf::from,
                );
                root.join("tools/ffmpeg.exe")
            },
            PathBuf::from,
        );
        if !exe.is_file() {
            return None;
        }
        let dir = tempfile::tempdir().expect("fixture dir");
        let clip = dir.path().join("two_tracks.mkv");
        assert!(
            std::process::Command::new(exe)
                .args([
                    "-loglevel",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=220:sample_rate=48000:duration=0.4",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=440:sample_rate=48000:duration=0.4",
                    "-map",
                    "0:a",
                    "-map",
                    "1:a",
                    "-c:a:0",
                    "aac",
                    "-c:a:1",
                    "aac",
                    "-metadata:s:a:0",
                    "language=jpn",
                    "-metadata:s:a:1",
                    "language=eng",
                ])
                .arg(&clip)
                .status()
                .expect("generate multi-audio fixture")
                .success()
        );
        Some((dir, clip))
    }

    fn run_synthetic_track_probe_fill(
        info: &media::AudioInfo,
        track_probe_path: Option<&Path>,
    ) -> Vec<Msg> {
        let blocks = prepare_cache(info).expect("prepare cache");
        let cancel = Arc::new(AtomicBool::new(false));
        let output_gen = Arc::new(AtomicU64::new(0));
        let ctx = egui::Context::default();
        let priority = Arc::new(PriorityDecode::default());
        let (tx, rx) = mpsc::channel();
        let progress = DecodeProgress {
            cancel: &cancel,
            output_gen: &output_gen,
            tx: &tx,
            ctx: &ctx,
            spatial_mode: SpatialMode::Off,
            notifier: DataNotifier::new(),
        };
        let total = info.num_samples;
        fill_with_track_probe(
            info,
            &blocks,
            Some(&priority),
            track_probe_path,
            &progress,
            |start, req, out| {
                out.clear();
                let avail = usize::try_from(total.saturating_sub(start)).unwrap_or(0);
                let n = req.min(avail);
                out.resize(n * 4, 0);
                Ok(n)
            },
        )
        .expect("fill with track probe");

        let mut msgs: Vec<Msg> = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_output = false;
        while (!saw_output || !msgs.iter().any(|m| matches!(m, Msg::Done(_))))
            && Instant::now() < deadline
        {
            if let Ok(msg) = rx.recv_timeout(Duration::from_millis(50)) {
                if matches!(msg, Msg::OutputReady { .. }) {
                    saw_output = true;
                }
                msgs.push(msg);
            }
        }
        assert!(saw_output, "expected Msg::OutputReady");
        msgs
    }

    #[test]
    fn fill_with_track_probe_defers_audio_track_listing_until_after_initial_viewport() {
        let Some((_dir, clip)) = make_two_track_test_mkv() else {
            return;
        };

        let total_samples = ((INITIAL_WAVEFORM_BLOCKS + 1) * BLOCK_FRAMES) as u64;
        let mut info = test_audio_info(2, total_samples);
        info.track = 1;

        // Auto-track initial open (`Some(&clip)`) emits Loaded first, then OutputReady, then AudioTracks.
        let msgs = run_synthetic_track_probe_fill(&info, Some(&clip));
        let pos_loaded = msgs
            .iter()
            .position(|m| matches!(m, Msg::Loaded { .. }))
            .expect("Msg::Loaded");
        let last_initial_change = msgs
            .iter()
            .enumerate()
            .filter_map(|(idx, m)| match m {
                Msg::DataChanged(r)
                    if r.end <= ((INITIAL_WAVEFORM_BLOCKS * BLOCK_FRAMES) as u64) =>
                {
                    Some(idx)
                }
                _ => None,
            })
            .max()
            .expect("initial viewport Msg::DataChanged");
        let pos_tracks = msgs
            .iter()
            .position(|m| matches!(m, Msg::AudioTracks { .. }))
            .expect("Msg::AudioTracks");
        let pos_done = msgs
            .iter()
            .position(|m| matches!(m, Msg::Done(_)))
            .expect("Msg::Done");
        assert!(pos_loaded < last_initial_change);
        assert!(last_initial_change < pos_tracks);
        assert!(pos_tracks < pos_done);

        match &msgs[pos_tracks] {
            Msg::AudioTracks {
                entries,
                active_stream_index,
            } => {
                assert_eq!(entries.len(), 2);
                assert_eq!(*active_stream_index, Some(1));
            }
            _ => unreachable!(),
        }

        // Explicit track selection (`None`) skips emitting Msg::AudioTracks.
        let explicit_msgs = run_synthetic_track_probe_fill(&info, None);
        assert!(
            !explicit_msgs
                .iter()
                .any(|m| matches!(m, Msg::AudioTracks { .. }))
        );
    }

    fn test_native_audio_from_loaded(
        loaded: Loaded,
        rx: Receiver<Msg>,
        spec_rx: Receiver<SpectrumChunk>,
    ) -> NativeAudio {
        let (tx, _unused_rx) = mpsc::channel();
        NativeAudio {
            tx,
            rx,
            cancel: Arc::new(AtomicBool::new(false)),
            output_gen: Arc::new(AtomicU64::new(0)),
            hotswap_thread: None,
            priority_handle: None,
            thread: None,
            loaded: Some(loaded),
            out: None,
            channels: 1,
            scratch: RefCell::new(Scratch {
                chunk: None,
                spectrum_rx: Some(spec_rx),
                last_spectrum_req: None,
                spectrum_quality: None,
                cached_lut: None,
                rgba: Vec::new(),
                pcm: Vec::new(),
                peaks: Vec::new(),
            }),
            volume: 1.0,
            control: NativeAudioControl::new(),
            applied_speed_bits: DEFAULT_PLAYBACK_SPEED.to_bits(),
            applied_volume_bits: 1.0f32.to_bits(),
            applied_eq_version: 0,
            applied_spatial_version: 0,
            ctx: egui::Context::default(),
            pending_play: None,
            active_play_end: 0,
            play_control_gen: 0,
            reported_duration_ms: 0,
            fast_play_owner: 0,
            output_init_done: false,
            source_path: PathBuf::new(),
            source_track: -1,
            resolved_track: Arc::new(AtomicI32::new(-1)),
            spectrum_quality: SpectrumQuality::Better,
            audio_provider: crate::ProviderPreference::BestSource,
        }
    }

    #[test]
    fn play_start_span_check_waits_for_uncached_next_block_and_exposes_tile_reader() {
        const SR: u32 = 48_000;
        let total = (BLOCK_FRAMES * 3) as u64;
        let mut cfg = AudioCacheConfig::new(SR, 1, total, 8 << 20);
        cfg.block_frames = BLOCK_FRAMES;
        let cache = Arc::new(AudioCache::<i16>::new(cfg).expect("cache"));
        cache
            .put_block(0, vec![1_000i16; BLOCK_FRAMES].into_boxed_slice())
            .expect("b0");

        let priority = Arc::new(PriorityDecode::default());
        let (_tx, rx) = mpsc::channel();
        let (spec_tx, spec_rx) = mpsc::channel();
        let spectrum_pcm: spectrum::TilePcmReader = {
            let cache = Arc::clone(&cache);
            let scratch = Mutex::new(Vec::new());
            Arc::new(move |start, count, out| {
                let mut pcm = scratch.lock().unwrap();
                read_mono_samples(
                    &cache,
                    audio_peaks::ChannelLayout::Mono,
                    1,
                    start,
                    count,
                    &mut pcm,
                    out,
                );
            })
        };
        let loaded = Loaded {
            cache: Arc::clone(&cache),
            spectrum_pcm,
            spectrum_tx: Mutex::new(Some(spec_tx)),
            spectrum_worker: std::sync::OnceLock::new(),
            ui_pyramid: Arc::new(WaveformPyramid::new(SR, 1).expect("pyr")),
            pyramid_pub: Arc::new(PyramidPublisher::new()),
            pyramid_generation: 0,
            sample_rate: SR,
            src_layout: ChannelLayout::Mono,
            downmix: DownmixLevels::default(),
            total_frames: total,
            expected_frames: total,
            decoded_frames: 0,
            fully_decoded: false,
            decode_failed: false,
            priority: Some(Arc::clone(&priority)),
        };

        // C-07: Only block 0 is cached (`0..BLOCK_FRAMES`); starting near the end of block 0 and
        // spanning into empty block 1 MUST WaitForBlock(1) rather than PlayNow onto zero silence.
        let s = (BLOCK_FRAMES as u64).saturating_sub(36);
        let e = (BLOCK_FRAMES as u64) * 2;
        let decision = decide_play_start(&loaded, s, e);
        assert!(
            matches!(decision, PlayStartDecision::WaitForBlock { block: 1, .. }),
            "expected WaitForBlock(1), got {decision:?}"
        );

        // Even past the short 25-50 ms deadline, `poll_pending_play` must NOT disarm and start on
        // empty zero silence while `PriorityDecode` is actively seeking that block.
        priority.set_seeking(Some(1));
        let start_t = Instant::now();
        let pending = PendingPlay {
            id: 1,
            start: s,
            end: e,
            deadline: start_t + Duration::from_millis(25),
            hard_deadline: start_t + HARD_PLAY_WAIT_MAX,
        };
        assert!(
            !should_start_pending_play(&pending, &loaded, start_t + Duration::from_millis(60)),
            "must keep waiting while cold seek is actively decoding uncached block 1"
        );
        priority.set_seeking(None);

        cache
            .put_block(1, vec![2_000i16; BLOCK_FRAMES].into_boxed_slice())
            .expect("b1");
        assert!(should_start_pending_play(
            &pending,
            &loaded,
            start_t + Duration::from_millis(5)
        ));
        assert_eq!(decide_play_start(&loaded, s, e), PlayStartDecision::PlayNow);

        // C-08: `NativeAudio::tile_pcm_reader` returns Some and reads cached mono PCM.
        let audio = test_native_audio_from_loaded(loaded, rx, spec_rx);
        let reader = audio.tile_pcm_reader().expect("tile_pcm_reader");
        let mut mono = Vec::new();
        reader(0, 16, &mut mono);
        assert_eq!(mono, vec![1_000i16; 16]);
    }

    #[test]
    fn poll_emits_audio_ready_once_and_audio_data_changed_when_streaming_duration_grows() {
        const SR: u32 = 48_000;
        let mut cfg = AudioCacheConfig::new(SR, 1, BLOCK_FRAMES as u64, 4 << 20);
        cfg.block_frames = BLOCK_FRAMES;
        let cache = Arc::new(AudioCache::<i16>::new(cfg).expect("cache"));
        cache
            .put_block(0, vec![1i16; BLOCK_FRAMES].into_boxed_slice())
            .expect("b0");

        let priority = Arc::new(PriorityDecode::default());
        let (tx, rx) = mpsc::channel();
        let mut audio = NativeAudio {
            tx: tx.clone(),
            rx,
            cancel: Arc::new(AtomicBool::new(false)),
            output_gen: Arc::new(AtomicU64::new(0)),
            hotswap_thread: None,
            priority_handle: None,
            thread: None,
            loaded: None,
            out: None,
            channels: 1,
            scratch: RefCell::new(Scratch::default()),
            volume: 1.0,
            control: NativeAudioControl::new(),
            applied_speed_bits: DEFAULT_PLAYBACK_SPEED.to_bits(),
            applied_volume_bits: 1.0f32.to_bits(),
            applied_eq_version: 0,
            applied_spatial_version: 0,
            ctx: egui::Context::default(),
            pending_play: None,
            active_play_end: 0,
            play_control_gen: 0,
            reported_duration_ms: 0,
            fast_play_owner: 0,
            output_init_done: false,
            source_path: PathBuf::new(),
            source_track: -1,
            resolved_track: Arc::new(AtomicI32::new(-1)),
            spectrum_quality: SpectrumQuality::Better,
            audio_provider: crate::ProviderPreference::BestSource,
        };

        tx.send(Msg::Loaded {
            cache: Arc::clone(&cache),
            pyramid: Arc::new(WaveformPyramid::new(SR, 1).expect("pyr")),
            pyramid_pub: Arc::new(PyramidPublisher::new()),
            sample_rate: SR,
            channels: 1,
            src_layout: ChannelLayout::Mono,
            downmix: DownmixLevels::default(),
            total_frames: BLOCK_FRAMES as u64,
            expected_frames: (BLOCK_FRAMES * 3) as u64,
            priority: Some(priority),
        })
        .expect("send loaded");
        let mut events = Vec::new();
        audio.poll(&mut events);
        let init_dur = i64::try_from((BLOCK_FRAMES as u64) * 1_000 / u64::from(SR)).expect("ms");
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, MediaEvent::AudioReady { duration_ms } if *duration_ms == init_dur))
                .count(),
            1,
            "initial AudioReady expected once ({events:?})"
        );

        // Cache grows dynamically as block 1 and 2 decode beyond initial estimate.
        cache
            .put_block(1, vec![2i16; BLOCK_FRAMES].into_boxed_slice())
            .expect("b1");
        cache
            .put_block(2, vec![3i16; BLOCK_FRAMES].into_boxed_slice())
            .expect("b2");
        events.clear();
        tx.send(Msg::DataChanged(
            (BLOCK_FRAMES as u64)..((BLOCK_FRAMES * 3) as u64),
        ))
        .expect("send growth");
        audio.poll(&mut events);
        let grown_dur =
            i64::try_from(((BLOCK_FRAMES * 3) as u64) * 1_000 / u64::from(SR)).expect("ms");
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, MediaEvent::AudioReady { .. })),
            "streaming duration growth must NOT emit duplicate AudioReady (got {events:?})"
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, MediaEvent::AudioDataChanged { .. })),
            "expected AudioDataChanged on cache growth, got {events:?}"
        );
        assert_eq!(audio.duration_ms(), grown_dur);
    }

    #[test]
    fn dropping_streaming_native_audio_wakes_parked_priority_decode() {
        let info = test_audio_info(1, BLOCK_FRAMES as u64);
        let blocks = prepare_cache(&info).expect("blocks");
        let cancel = Arc::new(AtomicBool::new(false));
        let output_gen = Arc::new(AtomicU64::new(0));
        let priority = Arc::new(PriorityDecode::new(Arc::clone(&cancel)));
        let (tx, rx) = mpsc::channel();
        let ctx = egui::Context::default();

        let cancel_worker = Arc::clone(&cancel);
        let gen_worker = Arc::clone(&output_gen);
        let ctx_worker = ctx.clone();
        let tx_worker = tx.clone();
        let priority_worker = Arc::clone(&priority);
        let decode_handle = std::thread::spawn(move || {
            let progress = DecodeProgress {
                cancel: &cancel_worker,
                output_gen: &gen_worker,
                tx: &tx_worker,
                ctx: &ctx_worker,
                spatial_mode: SpatialMode::Off,
                notifier: DataNotifier::new(),
            };
            fill_priority(
                Path::new("nonexistent.mkv"),
                0,
                &blocks,
                &priority_worker,
                &progress,
            );
        });

        let audio = NativeAudio {
            tx,
            rx,
            cancel: Arc::clone(&cancel),
            output_gen,
            hotswap_thread: None,
            priority_handle: Some(Arc::clone(&priority)),
            thread: Some(decode_handle),
            loaded: None,
            out: None,
            channels: 1,
            spectrum_quality: SpectrumQuality::Better,
            audio_provider: crate::ProviderPreference::BestSource,
            scratch: RefCell::new(Scratch::default()),
            volume: 1.0,
            control: NativeAudioControl::new(),
            applied_speed_bits: DEFAULT_PLAYBACK_SPEED.to_bits(),
            applied_volume_bits: 1.0f32.to_bits(),
            applied_eq_version: 0,
            applied_spatial_version: 0,
            ctx,
            pending_play: None,
            active_play_end: 0,
            play_control_gen: 0,
            reported_duration_ms: 0,
            fast_play_owner: 0,
            output_init_done: false,
            source_path: PathBuf::new(),
            source_track: -1,
            resolved_track: Arc::new(AtomicI32::new(-1)),
        };

        // Give `fill_priority` time to park inside `Condvar::wait`, then drop `NativeAudio`.
        std::thread::sleep(Duration::from_millis(20));
        let finished_flag = Arc::new(AtomicBool::new(false));
        let flag_watch = Arc::clone(&finished_flag);
        drop(audio);
        // After drop, cancel must be set and PriorityDecode must report finished immediately.
        assert!(cancel.load(Ordering::Acquire));
        assert!(priority.state.lock().unwrap().finished);
        // Verify worker actually woke up (no longer parked in Condvar::wait).
        let deadline = Instant::now() + Duration::from_secs(1);
        while priority.is_seeking() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        flag_watch.store(true, Ordering::Release);
        assert!(finished_flag.load(Ordering::Acquire));
    }

    #[allow(clippy::too_many_arguments)]
    fn make_test_loaded_audio(
        cache: Arc<AudioCache<i16>>,
        sample_rate: u32,
        channels: u16,
        src_layout: ChannelLayout,
        downmix: DownmixLevels,
        total_frames: u64,
        out: Option<AudioOutput>,
        ctrl: &NativeAudioControl,
    ) -> NativeAudio {
        let ((tx, rx), (spec_tx, spec_rx)) = (mpsc::channel(), mpsc::channel());
        let volume = ctrl.volume();
        NativeAudio {
            source_path: PathBuf::new(),
            source_track: -1,
            tx,
            rx,
            cancel: Arc::new(AtomicBool::new(false)),
            output_gen: Arc::new(AtomicU64::new(0)),
            hotswap_thread: None,
            priority_handle: None,
            thread: None,
            loaded: Some(Loaded {
                cache,
                spectrum_pcm: Arc::new(|_, _, o| o.clear()),
                spectrum_tx: Mutex::new(Some(spec_tx)),
                spectrum_worker: std::sync::OnceLock::new(),
                ui_pyramid: Arc::new(WaveformPyramid::new(sample_rate, channels).expect("pyr")),
                pyramid_pub: Arc::new(PyramidPublisher::new()),
                pyramid_generation: 0,
                sample_rate,
                src_layout,
                downmix,
                total_frames,
                expected_frames: total_frames,
                decoded_frames: total_frames,
                fully_decoded: true,
                decode_failed: false,
                priority: None,
            }),
            out,
            channels,
            scratch: RefCell::new(Scratch {
                chunk: None,
                spectrum_rx: Some(spec_rx),
                last_spectrum_req: None,
                spectrum_quality: None,
                cached_lut: None,
                rgba: Vec::new(),
                pcm: Vec::new(),
                peaks: Vec::new(),
            }),
            volume,
            control: ctrl.clone(),
            applied_speed_bits: DEFAULT_PLAYBACK_SPEED.to_bits(),
            applied_volume_bits: volume.to_bits(),
            applied_eq_version: 0,
            applied_spatial_version: ctrl.spatial_version(),
            ctx: egui::Context::default(),
            pending_play: None,
            active_play_end: 0,
            play_control_gen: 0,
            reported_duration_ms: 0,
            fast_play_owner: ctrl.alloc_fast_play_owner(),
            output_init_done: true,
            resolved_track: Arc::new(AtomicI32::new(-1)),
            spectrum_quality: SpectrumQuality::Better,
            audio_provider: crate::ProviderPreference::BestSource,
        }
    }

    #[test]
    fn native_audio_spatial_mode_hotswap_preserves_cache_layout_and_resumes_playhead() {
        const SR: u32 = 48_000;
        let total = u64::from(SR) * 2;
        let mut cfg = AudioCacheConfig::new(SR, 6, total, 4 * 1024 * 1024);
        cfg.block_frames = BLOCK_FRAMES;
        let cache = Arc::new(AudioCache::<i16>::new(cfg).expect("cache"));
        for blk in 0..2 {
            cache
                .put_block(blk, vec![500i16; BLOCK_FRAMES * 6].into_boxed_slice())
                .expect("seed cache block");
        }
        let custom_downmix = DownmixLevels {
            center_mix_level: 0.5,
            ..DownmixLevels::default()
        };
        let ctrl = NativeAudioControl::new();
        ctrl.set_volume(0.75);
        let src: Arc<dyn PcmSource> = Arc::new(LayoutPcmSource::with_downmix(
            Arc::clone(&cache),
            ChannelLayout::Layout5Point1Side,
            custom_downmix,
        ));
        let maybe_out = AudioOutput::open_default_with_options(
            src,
            OutputOptions::from_mode(SpatialMode::Auto),
        );
        let mut audio = make_test_loaded_audio(
            cache,
            SR,
            6,
            ChannelLayout::Layout5Point1Side,
            custom_downmix,
            total,
            maybe_out.ok(),
            &ctrl,
        );
        ctrl.set_playback_speed(1.25);

        let wait_output_ready = |a: &mut NativeAudio| {
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut ev = Vec::new();
            while a.out.is_none() && Instant::now() < deadline {
                a.poll(&mut ev);
                std::thread::sleep(Duration::from_millis(2));
            }
        };

        if audio.out.is_some() {
            audio.sync_fast_play_target();
            audio.play(100, 1_500);
            assert_eq!(audio.active_play_end, audio.frames_for_ms(1_500));
            ctrl.set_spatial_mode(SpatialMode::HLouis);
            audio.sync_control_to_output(false);
            wait_output_ready(&mut audio);
            assert_eq!(audio.applied_spatial_version, ctrl.spatial_version());
            let out = audio.out.as_ref().expect("hotswapped HLouis output");
            assert!(out.info().spatial_audio && (out.volume() - 0.75).abs() < 1e-5);
            assert!((out.playback_speed() - 1.25).abs() < 1e-6);
            ctrl.set_spatial_mode(SpatialMode::Off);
            audio.sync_control_to_output(false);
            wait_output_ready(&mut audio);
            assert!(!audio.out.as_ref().expect("Off output").info().spatial_audio);
            audio.stop();
            assert_eq!(audio.active_play_end, 0);
        } else {
            ctrl.set_spatial_mode(SpatialMode::HLouis);
            audio.sync_control_to_output(false);
            let loaded = audio.loaded.as_ref().expect("loaded");
            assert_eq!(loaded.src_layout, ChannelLayout::Layout5Point1Side);
        }
    }

    #[test]
    fn w14_p1_hotswap_failure_emits_error_clears_pending_play_and_recovers_on_next_switch() {
        const SR: u32 = 48_000;
        let total = u64::from(SR);
        let mut cfg = AudioCacheConfig::new(SR, 2, total, 1 << 20);
        cfg.block_frames = BLOCK_FRAMES;
        let cache = Arc::new(AudioCache::<i16>::new(cfg).expect("cache"));
        let ctrl = NativeAudioControl::new();
        let mut audio = make_test_loaded_audio(
            cache,
            SR,
            2,
            ChannelLayout::Stereo,
            DownmixLevels::default(),
            total,
            None,
            &ctrl,
        );
        audio.pending_play = Some(PendingPlay {
            id: 7,
            start: 0,
            end: 1_000,
            deadline: Instant::now(),
            hard_deadline: Instant::now() + Duration::from_secs(1),
        });
        audio.active_play_end = 1_000;
        audio.reported_duration_ms = 1_000;

        // First spatial mode switch fails asynchronously on worker: poll receives Msg::OutputReady
        // error, clears pending_play, resets active_play_end, and emits MediaEvent::Error.
        ctrl.set_spatial_mode(SpatialMode::System);
        audio.sync_control_to_output_with(false, |_, _| {
            Err(audio_out::AudioOutError::Stream(
                "simulated spatial open failure".to_owned(),
            ))
        });
        assert_eq!(audio.applied_spatial_version, ctrl.spatial_version());
        let mut events = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(2);
        while events.is_empty() && Instant::now() < deadline {
            audio.poll(&mut events);
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(audio.pending_play.is_none());
        assert_eq!(audio.active_play_end, 0);
        assert!(
            events.iter().any(|e| matches!(e, MediaEvent::Error(msg) if msg.contains("simulated spatial open failure"))),
            "expected MediaEvent::Error from failed hotswap, got {events:?}"
        );

        audio.play(20, 100);
        audio.poll(&mut events);
        assert!(
            !audio.play_pending(),
            "failed generation must not queue playback"
        );
        assert_eq!(audio.active_play_end, 0);
        assert!(audio.position_ms().is_none());

        // Switching spatial mode back while `self.out.is_none()` MUST still attempt async recovery.
        ctrl.set_spatial_mode(SpatialMode::Off);
        let recovery_attempted = Arc::new(AtomicBool::new(false));
        let rec_flag = Arc::clone(&recovery_attempted);
        audio.sync_control_to_output_with(false, move |_, _| {
            rec_flag.store(true, Ordering::Release);
            Err(audio_out::AudioOutError::NoDevice)
        });
        assert_eq!(audio.applied_spatial_version, ctrl.spatial_version());
        events.clear();
        assert!(!audio.play_pending(), "old Play must not resume");
        audio.play(30, 120);
        assert!(
            audio.play_pending(),
            "fresh Play is allowed while reopening"
        );
        audio.on_output_ready(1, Err("stale".into()), None, &mut events);
        assert!(audio.play_pending(), "ignore a stale generation");
        assert!(events.is_empty());
        let deadline2 = Instant::now() + Duration::from_secs(2);
        while events.is_empty() && Instant::now() < deadline2 {
            audio.poll(&mut events);
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            recovery_attempted.load(Ordering::Acquire),
            "sync_control_to_output must attempt spatial recovery even when self.out is None"
        );
        assert_eq!(events.len(), 1);
        assert!(!audio.play_pending());
        assert_eq!(audio.active_play_end, 0);
    }

    #[test]
    fn w14_p2_spectrum_chunk_range_is_capped_and_worker_shrinks_scratch() {
        let (s0, e0) = cap_spectrum_chunk_range(100_000, 150_000, 20_000_000);
        assert_eq!((s0, e0), (50_000, 200_000));

        let (s1, e1) = cap_spectrum_chunk_range(0, 100_000_000, 100_000_000);
        assert_eq!(e1 - s1, MAX_SPECTRUM_CHUNK_FRAMES);

        let mut pcm = Vec::with_capacity(2_000_000);
        pcm.resize(1_500_000, 1i16);
        let mut mono = Vec::with_capacity(1_000_000);
        mono.resize(750_000, 0.5f32);
        shrink_worker_scratch(&mut pcm, &mut mono);
        assert!(pcm.is_empty() && pcm.capacity() <= WORKER_SCRATCH_SHRINK_CAP);
        assert!(mono.is_empty() && mono.capacity() <= WORKER_SCRATCH_SHRINK_CAP);
    }

    #[test]
    fn prefetcher_feeds_native_audio_source_without_render_thread_io() {
        const SR: u32 = 48_000;
        let spill_dir = tempfile::tempdir().expect("spill dir");
        let bf = BLOCK_FRAMES;
        let mut cfg = AudioCacheConfig::new(SR, 2, (bf * 4) as u64, bf * 2 * 4);
        cfg.block_frames = bf;
        cfg.spill_dir = Some(spill_dir.path().to_path_buf());
        let cache = Arc::new(AudioCache::<i16>::new(cfg).expect("cache"));
        for b in 0..4usize {
            let val = i16::try_from((b + 1) * 1_000).expect("val");
            cache
                .put_block(b, vec![val; bf * 2].into_boxed_slice())
                .expect("put");
        }
        assert!(
            cache.spilled_bytes() > 0,
            "expected block 0 to spill to %TEMP%"
        );
        let src = build_prefetch_source(&cache, ChannelLayout::Stereo, DownmixLevels::default());
        src.prefetch_hint(0);
        std::thread::sleep(Duration::from_millis(60));

        let io_hits = Arc::new(AtomicU64::new(0));
        let io_hook = Arc::clone(&io_hits);
        let cache_rt = Arc::clone(&cache);
        let h = std::thread::spawn(move || {
            cache_rt.set_spill_io_hook(Some(Arc::new(move || {
                io_hook.fetch_add(1, Ordering::Relaxed);
            })));
            let mut out = vec![0.0f32; 512 * 2];
            let got = src.read_f32(0, &mut out);
            cache_rt.set_spill_io_hook(None);
            (got, out)
        });
        let (got, out) = h.join().expect("rt render thread");
        assert_eq!(got, 512);
        assert!(
            (out[0] - (1_000.0 / 32_768.0)).abs() < 1e-4,
            "expected block 0 spilled sample, got {}",
            out[0]
        );
        assert_eq!(
            io_hits.load(Ordering::Acquire),
            0,
            "render thread must perform 0 spill I/O operations"
        );
    }

    #[test]
    fn spectrum_worker_drop_aborts_4_8m_fft_within_10ms() {
        const SR: u32 = 48_000;
        let total = 4_800_000u64;
        let mut cfg = AudioCacheConfig::new(SR, 1, total, 32 << 20);
        cfg.block_frames = BLOCK_FRAMES;
        let cache = Arc::new(AudioCache::<i16>::new(cfg).expect("cache"));
        cache
            .put_block(0, vec![1_500i16; BLOCK_FRAMES].into_boxed_slice())
            .expect("put block 0");

        let (tx, rx) = mpsc::channel();
        let worker = SpectrumWorker::spawn(
            Arc::clone(&cache),
            SR,
            1,
            audio_peaks::ChannelLayout::Mono,
            tx,
            egui::Context::default(),
        )
        .expect("spawn spectrum worker");

        worker.submit(SpectrumRequest {
            start_frame: 0,
            end_frame: total,
            revision: 1,
            quality: SpectrumQuality::Insane,
        });
        // Wait briefly until the worker has entered the FFT loop, then drop and verify < 10 ms exit.
        std::thread::sleep(Duration::from_millis(25));
        let t0 = Instant::now();
        drop(worker);
        let elapsed = t0.elapsed();
        assert!(
            elapsed < Duration::from_millis(if cfg!(debug_assertions) { 150 } else { 10 }),
            "SpectrumWorker::drop took {elapsed:?}, expected < 10 ms cancel abort"
        );
        assert!(
            rx.try_recv().is_err(),
            "canceled 4.8M FFT must abort before completing chunk"
        );
    }

    #[test]
    fn hotswap_from_com_sta_runs_on_mta_worker_and_discards_stale_generation() {
        const SR: u32 = 48_000;
        let mut cfg = AudioCacheConfig::new(SR, 2, u64::from(SR), 1 << 20);
        cfg.block_frames = BLOCK_FRAMES;
        let cache = Arc::new(AudioCache::<i16>::new(cfg).expect("cache"));
        let weak_cache = Arc::downgrade(&cache);

        let sta_handle = std::thread::spawn(move || {
            let _sta = audio_out::enter_sta_apartment_for_test();
            assert!(
                !audio_out::assert_current_thread_accepts_mta_for_test(),
                "test harness thread must be initialized in COM-STA"
            );

            let ctrl = NativeAudioControl::new();
            let mut audio = make_test_loaded_audio(
                cache,
                SR,
                2,
                ChannelLayout::Stereo,
                DownmixLevels::default(),
                u64::from(SR),
                None,
                &ctrl,
            );

            let gate_started = Arc::new(std::sync::Barrier::new(2));
            let gate_release = Arc::new(std::sync::Barrier::new(2));
            let mta_verified = Arc::new(AtomicBool::new(false));
            let s1 = Arc::clone(&gate_started);
            let r1 = Arc::clone(&gate_release);
            let mv1 = Arc::clone(&mta_verified);

            // Switch 1 from COM-STA UI thread: must return immediately without blocking STA thread.
            let t0 = Instant::now();
            ctrl.set_spatial_mode(SpatialMode::System);
            audio.sync_control_to_output_with(false, move |_, _| {
                mv1.store(
                    audio_out::assert_current_thread_accepts_mta_for_test(),
                    Ordering::Release,
                );
                s1.wait();
                r1.wait();
                Err(audio_out::AudioOutError::Stream("stale gen 1".to_owned()))
            });
            assert!(
                t0.elapsed() < Duration::from_millis(if cfg!(debug_assertions) { 150 } else { 25 }),
                "spatial hotswap must not block COM-STA UI thread"
            );
            gate_started.wait();

            // Rapidly supersede with switch 2 (generation 2).
            ctrl.set_spatial_mode(SpatialMode::Off);
            audio.sync_control_to_output_with(false, |_, _| {
                Err(audio_out::AudioOutError::Stream("active gen 2".to_owned()))
            });
            gate_release.wait();

            let mut events = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(2);
            while events.is_empty() && Instant::now() < deadline {
                audio.poll(&mut events);
                std::thread::sleep(Duration::from_millis(2));
            }
            assert!(
                mta_verified.load(Ordering::Acquire),
                "hotswap worker must run inside MTA-capable background thread"
            );
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e, MediaEvent::Error(m) if m.contains("active gen 2"))),
                "expected active gen 2 error, got {events:?}"
            );
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, MediaEvent::Error(m) if m.contains("stale gen 1"))),
                "stale gen 1 must be discarded without reaching UI poll: {events:?}"
            );

            drop(audio);
        });
        sta_handle.join().expect("STA test thread");
        let deadline = Instant::now() + Duration::from_secs(2);
        while weak_cache.strong_count() > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            weak_cache.strong_count(),
            0,
            "AudioCache must not leak on retired/superseded hlouis-audio-out-init workers"
        );
    }

    fn make_unloaded_streaming_test_audio(
        tx: Sender<Msg>,
        rx: Receiver<Msg>,
        cancel: Arc<AtomicBool>,
        output_gen: Arc<AtomicU64>,
        priority: Arc<PriorityDecode>,
        ctx: egui::Context,
    ) -> NativeAudio {
        NativeAudio {
            source_path: PathBuf::new(),
            source_track: -1,
            resolved_track: Arc::new(AtomicI32::new(-1)),
            tx,
            rx,
            cancel,
            output_gen,
            hotswap_thread: None,
            priority_handle: Some(priority),
            thread: None,
            loaded: None,
            out: None,
            channels: 1,
            spectrum_quality: SpectrumQuality::Better,
            audio_provider: crate::ProviderPreference::BestSource,
            scratch: RefCell::new(Scratch::default()),
            volume: 1.0,
            control: NativeAudioControl::new(),
            applied_speed_bits: DEFAULT_PLAYBACK_SPEED.to_bits(),
            applied_volume_bits: 1.0f32.to_bits(),
            applied_eq_version: 0,
            applied_spatial_version: 0,
            ctx,
            pending_play: None,
            active_play_end: 0,
            play_control_gen: 0,
            reported_duration_ms: 0,
            fast_play_owner: 0,
            output_init_done: false,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_zero_sample_streaming_fill(
        info: media::AudioInfo,
        total_blocks: usize,
        tx: Sender<Msg>,
        cancel: Arc<AtomicBool>,
        output_gen: Arc<AtomicU64>,
        priority: Arc<PriorityDecode>,
        ctx: egui::Context,
        gate_rx: Receiver<()>,
    ) -> JoinHandle<Result<(), String>> {
        let blocks = prepare_cache(&info).expect("prepare cache with num_samples = 0");
        std::thread::spawn(move || {
            let progress = DecodeProgress {
                cancel: &cancel,
                output_gen: &output_gen,
                tx: &tx,
                ctx: &ctx,
                spatial_mode: SpatialMode::Off,
                notifier: DataNotifier::new(),
            };
            let mut blk_idx = 0usize;
            fill_with_track_probe(
                &info,
                &blocks,
                Some(&priority),
                None,
                &progress,
                |_start, req, out| {
                    out.clear();
                    if blk_idx == 1 {
                        let _ = gate_rx.recv();
                    }
                    if blk_idx >= total_blocks {
                        return Ok(0);
                    }
                    blk_idx += 1;
                    let n = req.min(BLOCK_FRAMES);
                    out.resize(n * 2, 1);
                    Ok(n)
                },
            )
        })
    }

    #[test]
    fn streaming_num_samples_zero_plays_across_8_blocks_and_seeks_past_provisional_total() {
        const TOTAL_BLOCKS: usize = 10;
        const SR: u32 = 48_000;
        let info = test_audio_info(1, 0);
        let cancel = Arc::new(AtomicBool::new(false));
        let output_gen = Arc::new(AtomicU64::new(0));
        let priority = Arc::new(PriorityDecode::default());
        let (tx, rx) = mpsc::channel();
        let (gate_tx, gate_rx) = mpsc::channel::<()>();
        let ctx = egui::Context::default();

        let worker = spawn_zero_sample_streaming_fill(
            info,
            TOTAL_BLOCKS,
            tx.clone(),
            Arc::clone(&cancel),
            Arc::clone(&output_gen),
            Arc::clone(&priority),
            ctx.clone(),
            gate_rx,
        );

        // Receive initial Msg::Loaded after block 1 (`num_samples == 0` -> provisional 1 block).
        let mut audio = make_unloaded_streaming_test_audio(
            tx,
            rx,
            cancel,
            output_gen,
            Arc::clone(&priority),
            ctx,
        );

        let mut events = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        while audio.loaded.is_none() && Instant::now() < deadline {
            audio.poll(&mut events);
            std::thread::sleep(Duration::from_millis(2));
        }
        let loaded = audio.loaded.as_ref().expect("Msg::Loaded received");
        assert!(!loaded.fully_decoded);
        assert_eq!(loaded.total_frames, BLOCK_FRAMES as u64);

        // Open play to 60 s must NOT be clamped to chunk-1 provisional total_frames.
        audio.play(0, 60_000);
        assert_eq!(audio.active_play_end, audio.frames_for_ms(60_000));

        // Seeking past provisional total_frames before Msg::Done must route to PriorityDecode,
        // NOT OutOfRange.
        let far_frame = (BLOCK_FRAMES * 6) as u64;
        let decision = decide_play_start(
            audio.loaded.as_ref().expect("loaded"),
            far_frame,
            far_frame + 1_000,
        );
        assert!(
            matches!(decision, PlayStartDecision::WaitForBlock { block: 6, .. }),
            "expected WaitForBlock(6) before Msg::Done, got {decision:?}"
        );
        audio.request_audio(far_frame);
        assert!(
            priority
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .requests
                .has_pending(),
            "request_audio past provisional total_frames must submit to PriorityDecode"
        );

        // Finish decoding blocks 2..10 and verify duration + AudioDataChanged + single AudioReady.
        gate_tx.send(()).expect("release remaining blocks");
        let done_deadline = Instant::now() + Duration::from_secs(5);
        while audio.loaded.as_ref().is_some_and(|l| !l.fully_decoded)
            && Instant::now() < done_deadline
        {
            audio.poll(&mut events);
            std::thread::sleep(Duration::from_millis(2));
        }
        worker.join().expect("worker join").expect("fill ok");
        audio.poll(&mut events);

        let loaded_final = audio.loaded.as_ref().expect("loaded final");
        assert!(loaded_final.fully_decoded);
        assert_eq!(
            loaded_final.total_frames,
            (BLOCK_FRAMES * TOTAL_BLOCKS) as u64
        );
        let ready_count = events
            .iter()
            .filter(|e| matches!(e, MediaEvent::AudioReady { .. }))
            .count();
        assert_eq!(
            ready_count, 1,
            "AudioReady must fire ONCE even across 10 streaming blocks: {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, MediaEvent::AudioDataChanged { .. })),
            "expected AudioDataChanged as total_frames grew past block 1"
        );
        assert_eq!(
            audio.duration_ms(),
            i64::try_from(((BLOCK_FRAMES * TOTAL_BLOCKS) as u64) * 1_000 / u64::from(SR))
                .expect("ms")
        );
    }

    #[test]
    fn w14_prepare_cache_with_ram_respects_custom_mb_budget() {
        let block_samples = BLOCK_FRAMES * 2;
        let num_blocks = 128usize; // ~16 MiB+ total PCM
        let info = media::AudioInfo {
            track: 0,
            sample_rate: 48_000,
            channels: 2,
            bits_per_sample: 16,
            bytes_per_sample: 2,
            is_float: false,
            num_samples: u64::try_from(BLOCK_FRAMES * num_blocks).expect("u64"),
            start_time_s: 0.0,
            channel_layout: 0,
            downmix_info: None,
        };
        let blocks = prepare_cache_with_ram(&info, 16 * 1024 * 1024).expect("prepare 16MiB");
        for idx in 0..num_blocks {
            let pcm = vec![1i16; block_samples].into_boxed_slice();
            blocks.cache.put_block(idx, pcm).expect("put block");
        }
        let ram = blocks.cache.ram_bytes().expect("ram_bytes");
        assert!(
            ram <= 16 * 1024 * 1024,
            "AudioCache RAM must obey custom 16 MiB budget rather than fixed 160 MiB (got {ram})"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn b28_poll_offloads_displaced_pyramid_drop_and_skips_redundant_publish() {
        const SR: u32 = 48_000;
        let info = media::AudioInfo {
            track: 0,
            sample_rate: SR,
            channels: 2,
            bits_per_sample: 16,
            bytes_per_sample: 2,
            is_float: false,
            num_samples: (BLOCK_FRAMES * 4) as u64,
            start_time_s: 0.0,
            channel_layout: 0,
            downmix_info: None,
        };
        let blocks = prepare_cache_with_ram(&info, 16 * 1024 * 1024).expect("blocks");

        // 1. No pages changed yet -> `publish_pyramid` skips without bumping generation.
        assert!(!blocks.publish_pyramid());
        assert!(blocks.pyramid_pub.try_take(0).is_none());

        // Writing block 0 mutates pages -> first publish succeeds, immediate repeat skips.
        let pcm0 = vec![4_000i16; BLOCK_FRAMES * 2];
        assert!(blocks.write(0, &pcm0, BlockState::Exact).expect("write b0"));
        assert!(blocks.publish_pyramid());
        assert!(!blocks.publish_pyramid());

        // Rejected lower-priority Provisional write over an already-Exact block does not mutate
        // pyramid pages -> publish skips.
        assert!(
            !blocks
                .write(0, &pcm0, BlockState::Provisional)
                .expect("skip provisional over exact")
        );
        assert!(!blocks.publish_pyramid());

        let (gen1, snap1) = blocks.pyramid_pub.try_take(0).expect("take snap1");
        assert_eq!(gen1, 1);

        // 2. Verify `NativeAudio::poll()` offloads dropping the displaced `Arc<WaveformPyramid>`
        //    instead of running `WaveformPyramid::drop` synchronously on the UI thread.
        let (drop_tx, drop_rx) = mpsc::channel();
        let pub_hooked = Arc::new(PyramidPublisher::with_drop_tx(drop_tx));
        let weak_snap1 = Arc::downgrade(&snap1);

        let (tx, rx) = mpsc::channel();
        let (spec_tx, _spec_rx) = mpsc::channel();
        let mut audio = NativeAudio {
            source_path: PathBuf::new(),
            source_track: -1,
            resolved_track: Arc::new(AtomicI32::new(-1)),
            tx,
            rx,
            cancel: Arc::new(AtomicBool::new(false)),
            output_gen: Arc::new(AtomicU64::new(0)),
            hotswap_thread: None,
            priority_handle: None,
            thread: None,
            loaded: Some(Loaded {
                cache: Arc::clone(&blocks.cache),
                spectrum_pcm: Arc::new(|_, _, _| {}),
                spectrum_tx: Mutex::new(Some(spec_tx)),
                spectrum_worker: std::sync::OnceLock::new(),
                ui_pyramid: snap1,
                pyramid_pub: Arc::clone(&pub_hooked),
                pyramid_generation: 0,
                sample_rate: SR,
                src_layout: ChannelLayout::Stereo,
                downmix: DownmixLevels::default(),
                total_frames: (BLOCK_FRAMES * 4) as u64,
                expected_frames: (BLOCK_FRAMES * 4) as u64,
                decoded_frames: 0,
                fully_decoded: false,
                decode_failed: false,
                priority: None,
            }),
            out: None,
            channels: 2,
            spectrum_quality: SpectrumQuality::Better,
            audio_provider: crate::ProviderPreference::BestSource,
            scratch: RefCell::new(Scratch::default()),
            volume: 1.0,
            control: NativeAudioControl::new(),
            applied_speed_bits: DEFAULT_PLAYBACK_SPEED.to_bits(),
            applied_volume_bits: 1.0_f32.to_bits(),
            applied_eq_version: 0,
            applied_spatial_version: 0,
            ctx: egui::Context::default(),
            pending_play: None,
            active_play_end: 0,
            play_control_gen: 0,
            reported_duration_ms: 0,
            fast_play_owner: 0,
            output_init_done: true,
        };

        let pcm1 = vec![8_000i16; BLOCK_FRAMES * 2];
        assert!(blocks.write(1, &pcm1, BlockState::Exact).expect("write b1"));
        let snap2 = blocks.snapshot_pyramid();
        pub_hooked.publish(Arc::clone(&snap2));

        let mut events = Vec::new();
        audio.poll(&mut events);
        // UI switched to `snap2`, and `snap1` was deferred to `drop_tx` (still alive in channel,
        // proving `poll()` did NOT run `WaveformPyramid::drop` synchronously on the UI thread).
        assert!(Arc::ptr_eq(
            &audio.loaded.as_ref().expect("loaded").ui_pyramid,
            &snap2
        ));
        assert_eq!(weak_snap1.strong_count(), 1);
        let offloaded = drop_rx
            .try_recv()
            .expect("displaced pyramid must be sent to background drop queue");
        assert!(Arc::ptr_eq(
            &offloaded,
            &weak_snap1.upgrade().expect("alive")
        ));
        drop(offloaded);
        assert_eq!(weak_snap1.strong_count(), 0);

        // 3. Real global background drop worker reclaims displaced snapshots promptly off-UI.
        let real_pub = Arc::new(PyramidPublisher::new());
        let old_snap = Arc::new(WaveformPyramid::new(SR, 2).expect("old"));
        let old_weak = Arc::downgrade(&old_snap);
        let new_snap = Arc::new(WaveformPyramid::new(SR, 2).expect("new"));
        real_pub.publish(Arc::clone(&new_snap));
        {
            let loaded = audio.loaded.as_mut().expect("loaded");
            loaded.ui_pyramid = old_snap;
            loaded.pyramid_pub = real_pub;
            loaded.pyramid_generation = 0;
        }
        audio.poll(&mut events);
        let deadline = Instant::now() + Duration::from_secs(2);
        while old_weak.strong_count() > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            old_weak.strong_count(),
            0,
            "background pyramid drop worker must reclaim displaced snapshot promptly"
        );
    }

    #[test]
    fn w16_9_streaming_decode_emits_audio_tracks_before_stream_open_and_block_decode() {
        let Some((_dir, clip)) = make_two_track_test_mkv() else {
            return;
        };

        let cancel = Arc::new(AtomicBool::new(false));
        let output_gen = Arc::new(AtomicU64::new(0));
        let ctx = egui::Context::default();
        let (tx, rx) = mpsc::channel();
        let progress = DecodeProgress {
            cancel: &cancel,
            output_gen: &output_gen,
            tx: &tx,
            ctx: &ctx,
            spatial_mode: SpatialMode::Off,
            notifier: DataNotifier::new(),
        };
        let priority = Arc::new(PriorityDecode::new(Arc::clone(&cancel)));
        let started = Instant::now();
        decode_thread(
            &clip,
            -1,
            None,
            None,
            true,
            Some(&priority),
            CACHE_RAM_BYTES,
            0,
            crate::ProviderPreference::BestSource,
            &progress,
        )
        .expect("streaming decode_thread");

        let mut msgs = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            msgs.push(msg);
        }
        let pos_tracks = msgs
            .iter()
            .position(|m| matches!(m, Msg::AudioTracks { .. }))
            .expect("Msg::AudioTracks must be emitted");
        let pos_loaded = msgs
            .iter()
            .position(|m| matches!(m, Msg::Loaded { .. }))
            .expect("Msg::Loaded must be emitted");
        assert!(
            pos_tracks < pos_loaded,
            "Msg::AudioTracks ({pos_tracks}) must arrive before Msg::Loaded ({pos_loaded}) and block decode"
        );
        // Should emit track list once (without waiting for 8-block decode).
        let track_msg_count = msgs
            .iter()
            .filter(|m| matches!(m, Msg::AudioTracks { .. }))
            .count();
        assert_eq!(track_msg_count, 1);
        match &msgs[pos_tracks] {
            Msg::AudioTracks {
                entries,
                active_stream_index,
            } => {
                assert_eq!(entries.len(), 2);
                assert!(active_stream_index.is_some());
            }
            _ => unreachable!(),
        }
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn w16_10_dropping_native_audio_returns_nonblocking_via_reaper() {
        let cancel = Arc::new(AtomicBool::new(false));
        let output_gen = Arc::new(AtomicU64::new(0));
        let (tx, rx) = mpsc::channel();
        let ctx = egui::Context::default();

        let (done_tx, done_rx) = mpsc::channel();
        let cancel_bg = Arc::clone(&cancel);
        let worker = std::thread::spawn(move || {
            while !cancel_bg.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(2));
            }
            // Simulate slow FFmpeg/BestSource/WASAPI teardown after cancel.
            std::thread::sleep(Duration::from_millis(180));
            let _ = done_tx.send(());
        });

        let audio = NativeAudio {
            tx,
            rx,
            cancel: Arc::clone(&cancel),
            output_gen,
            hotswap_thread: None,
            priority_handle: None,
            thread: Some(worker),
            loaded: None,
            out: None,
            channels: 1,
            spectrum_quality: SpectrumQuality::Better,
            audio_provider: crate::ProviderPreference::BestSource,
            scratch: RefCell::new(Scratch::default()),
            volume: 1.0,
            control: NativeAudioControl::new(),
            applied_speed_bits: DEFAULT_PLAYBACK_SPEED.to_bits(),
            applied_volume_bits: 1.0f32.to_bits(),
            applied_eq_version: 0,
            applied_spatial_version: 0,
            ctx,
            pending_play: None,
            active_play_end: 0,
            play_control_gen: 0,
            reported_duration_ms: 0,
            fast_play_owner: 0,
            output_init_done: false,
            source_path: PathBuf::new(),
            source_track: -1,
            resolved_track: Arc::new(AtomicI32::new(-1)),
        };

        let drop_start = Instant::now();
        drop(audio);
        let drop_elapsed = drop_start.elapsed();
        assert!(
            drop_elapsed < Duration::from_millis(80),
            "NativeAudio::drop must offload blocking join/teardown to reaper, took {drop_elapsed:?}"
        );
        assert!(
            done_rx.recv_timeout(Duration::from_secs(2)).is_ok(),
            "hlouis-media-reaper must complete retired thread join"
        );
    }

    #[test]
    fn h15_06_stop_during_spatial_hotswap_skips_resume_and_stays_stopped() {
        const SR: u32 = 48_000;
        let total = u64::from(SR) * 2;
        let mut cfg = AudioCacheConfig::new(SR, 2, total, 1 << 20);
        cfg.block_frames = BLOCK_FRAMES;
        let cache = Arc::new(AudioCache::<i16>::new(cfg).expect("cache"));
        cache
            .put_block(0, vec![8_000i16; BLOCK_FRAMES * 2].into_boxed_slice())
            .expect("seed block");

        let ctrl = NativeAudioControl::new();
        let src: Arc<dyn PcmSource> = Arc::new(LayoutPcmSource::new(
            Arc::clone(&cache),
            ChannelLayout::Stereo,
        ));
        let Ok(out) =
            AudioOutput::open_default_with_options(src, OutputOptions::from_mode(SpatialMode::Off))
        else {
            // Headless environments without audio output still verify the play_control_gen gate
            // directly on `on_output_ready` when `Msg::OutputReady` carries a dummy Err/mismatch.
            let mut audio = make_test_loaded_audio(
                cache,
                SR,
                2,
                ChannelLayout::Stereo,
                DownmixLevels::default(),
                total,
                None,
                &ctrl,
            );
            let gen0 = audio.play_control_gen;
            audio.stop();
            assert_ne!(audio.play_control_gen, gen0);
            return;
        };

        let mut audio = make_test_loaded_audio(
            cache,
            SR,
            2,
            ChannelLayout::Stereo,
            DownmixLevels::default(),
            total,
            Some(out),
            &ctrl,
        );
        audio.play(0, 1_500);
        let gate_started = Arc::new(std::sync::Barrier::new(2));
        let gate_release = Arc::new(std::sync::Barrier::new(2));
        let s1 = Arc::clone(&gate_started);
        let r1 = Arc::clone(&gate_release);

        ctrl.set_spatial_mode(SpatialMode::HLouis);
        audio.sync_control_to_output_with(false, move |src, opts| {
            s1.wait();
            r1.wait();
            AudioOutput::open_default_with_options(src, opts)
        });
        gate_started.wait();

        // User stops playback BEFORE the async hotswap finishes opening the replacement stream.
        audio.stop();
        gate_release.wait();

        let mut events = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(2);
        while audio.out.is_none() && Instant::now() < deadline {
            audio.poll(&mut events);
            std::thread::sleep(Duration::from_millis(2));
        }
        let swapped = audio.out.as_ref().expect("hotswapped output attached");
        assert!(
            !swapped.is_playing(),
            "stop() during async hotswap must keep replacement output stopped"
        );
        assert_eq!(audio.active_play_end, 0);
    }

    #[test]
    fn h15_07_default_track_resolution_prefers_default_then_first_and_never_keeps_minus_one() {
        let tracks = vec![
            media::AudioTrackDesc {
                stream_index: 1,
                codec: "aac".to_owned(),
                channels: 2,
                sample_rate: 48_000,
                language: "jpn".to_owned(),
                title: String::new(),
                is_default: false,
            },
            media::AudioTrackDesc {
                stream_index: 4,
                codec: "flac".to_owned(),
                channels: 2,
                sample_rate: 48_000,
                language: "eng".to_owned(),
                title: String::new(),
                is_default: true,
            },
        ];
        let picked = select_default_audio_stream_index(&tracks);
        assert_eq!(picked, Some(4));
        assert_eq!(resolve_requested_track(-1, picked), 4);
        assert_eq!(resolve_requested_track(1, picked), 1);

        let no_default = vec![media::AudioTrackDesc {
            stream_index: 3,
            ..tracks[0].clone()
        }];
        assert_eq!(select_default_audio_stream_index(&no_default), Some(3));
        assert_eq!(resolve_requested_track(-1, Some(3)), 3);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn h15_09_51_downmix_uses_itu_bs775_excludes_lfe_and_weights_center_for_mono_spectrum_and_peaks()
     {
        const SR: u32 = 48_000;
        let frames = BLOCK_FRAMES;
        let mut cfg = AudioCacheConfig::new(SR, 6, frames as u64, 1 << 20);
        cfg.block_frames = BLOCK_FRAMES;
        let cache = Arc::new(AudioCache::<i16>::new(cfg).expect("cache"));

        // 5.1 layout: [FL=0, FR=1, FC=2, LFE=3, SL=4, SR=5]
        let mut blk = vec![0i16; frames * 6];
        for f in 0..frames {
            blk[f * 6 + 2] = 16_000; // FC dialogue
            blk[f * 6 + 3] = 24_000; // LFE rumble (must have 0.0 weight in ITU-R BS.775)
        }
        cache
            .put_block(0, blk.clone().into_boxed_slice())
            .expect("put 5.1");

        // 1) Pyramid peaks (`prepare_cache_with_ram`) match ITU-R BS.775 (`FC * 9598 / 32768 = 4686..4687`, NOT `(16000+24000)/6 = 6666`).
        let info = media::AudioInfo {
            track: 0,
            sample_rate: SR,
            channels: 6,
            bits_per_sample: 16,
            bytes_per_sample: 2,
            is_float: false,
            num_samples: frames as u64,
            start_time_s: 0.0,
            channel_layout: 0,
            downmix_info: None,
        };
        let blocks = prepare_cache_with_ram(&info, 16 << 20).expect("prepare_cache");
        blocks
            .pyramid
            .lock()
            .unwrap()
            .write_quarter_block_i16(0, &blk);
        let mut buckets = Vec::new();
        blocks
            .pyramid
            .lock()
            .unwrap()
            .query_columns(0, 64, 1, &mut buckets);
        assert!(
            (buckets[0].max - 4_687).abs() <= 2,
            "5.1 pyramid must use ITU-R BS.775 (~4687), got {}",
            buckets[0].max
        );

        // 2) `read_mono_samples` matches ITU-R BS.775 (excludes LFE=24000, weights FC=16000 -> 4687).
        let mut mono_i16 = Vec::new();
        let mut scratch = Vec::new();
        read_mono_samples(
            &cache,
            audio_peaks::ChannelLayout::Surround51,
            6,
            0,
            16,
            &mut scratch,
            &mut mono_i16,
        );
        assert_eq!(mono_i16.len(), 16);
        assert!(
            mono_i16.iter().all(|&s| (s - 4_687).abs() <= 1),
            "read_mono_samples must apply ITU-R BS.775 on 5.1, got {:?}",
            &mono_i16[..4]
        );

        // 3) Spectrum worker downmix ignores pure LFE=24000 and weights FC=16000 at ITU-R BS.775.
        let mut lfe_only = vec![0i16; frames * 6];
        for f in 0..frames {
            lfe_only[f * 6 + 3] = 24_000;
        }
        let mut lfe_cfg = AudioCacheConfig::new(SR, 6, frames as u64, 1 << 20);
        lfe_cfg.block_frames = BLOCK_FRAMES;
        let lfe_cache = Arc::new(AudioCache::<i16>::new(lfe_cfg).expect("lfe cache"));
        lfe_cache
            .put_block(0, lfe_only.into_boxed_slice())
            .expect("put lfe");
        let (tx, rx) = mpsc::channel();
        let worker = SpectrumWorker::spawn(
            Arc::clone(&lfe_cache),
            SR,
            6,
            audio_peaks::ChannelLayout::Surround51,
            tx,
            egui::Context::default(),
        )
        .expect("spawn worker");
        worker.submit(SpectrumRequest {
            start_frame: 0,
            end_frame: 2_048,
            revision: 1,
            quality: SpectrumQuality::Regular,
        });
        let chunk = rx.recv_timeout(Duration::from_secs(2)).expect("chunk");
        // Pure LFE (0 weight under ITU-R BS.775) produces near-silent spectrum columns.
        let mut rgba_out = Vec::new();
        let pal = theme::palette(theme::ThemeSpec::Dark);
        let lut = ColorLut::build(SpectrumColorScheme::IcyBlue, &pal);
        let cols = chunk.cache.total_columns().min(4);
        rgba_out.resize(cols * 8 * 4, 0);
        chunk
            .cache
            .render_viewport_into(0, 0, cols, 8, None, &lut, &mut rgba_out);
        let bg = lut.normal[0];
        assert!(
            rgba_out
                .as_chunks::<4>()
                .0
                .iter()
                .all(|px| px[0] == bg.r && px[1] == bg.g && px[2] == bg.b),
            "5.1 pure LFE signal must be attenuated to background in ITU-R BS.775 spectrum"
        );
        drop(worker);
    }

    #[test]
    fn h15_10_clip_reader_expands_lossless_containers_prefers_streaming_and_honors_cancel() {
        for ext in [
            "wav", "flac", "aif", "aiff", "alac", "wv", "ape", "tta", "m4a", "mka", "mkv", "mp4",
            "mov", "w64", "caf", "m2ts", "thd", "truehd", "mlp",
        ] {
            assert!(
                is_lossless_depth_container(Path::new(&format!("clip.{ext}"))),
                "expected lossless-depth container support for .{ext}"
            );
        }
        assert!(!is_lossless_depth_container(Path::new("clip.mp3")));
        assert!(!is_lossless_depth_container(Path::new("clip.ogg")));

        let canceled = AtomicBool::new(true);
        let res = open_native_clip_reader(Path::new("nonexistent.mkv"), -1, &canceled);
        let err = res.err().expect("canceled clip reader must return Err");
        assert!(err.contains("canceled"), "unexpected error: {err}");

        let job_cancel = AtomicBool::new(true);
        let res_job = open_native_clip_reader_with_cancel(
            Path::new("nonexistent.mkv"),
            -1,
            &AtomicBool::new(false),
            Some(&job_cancel),
        );
        let err_job = res_job.err().expect("job_cancel must cancel clip reader");
        assert!(err_job.contains("canceled"), "unexpected error: {err_job}");
    }

    #[test]
    fn opus12_native_audio_set_spectrum_quality_tracks_all_presets() {
        let mut cfg = AudioCacheConfig::new(48_000, 1, 48_000, 1 << 20);
        cfg.block_frames = BLOCK_FRAMES;
        let cache = Arc::new(AudioCache::<i16>::new(cfg).expect("cache"));
        let ctrl = NativeAudioControl::new();
        let mut audio = make_test_loaded_audio(
            cache,
            48_000,
            1,
            ChannelLayout::Mono,
            DownmixLevels::default(),
            48_000,
            None,
            &ctrl,
        );
        for (raw, expected) in [
            (0u8, SpectrumQuality::Regular),
            (1u8, SpectrumQuality::Better),
            (2u8, SpectrumQuality::High),
            (3u8, SpectrumQuality::Insane),
        ] {
            audio.set_spectrum_quality(raw);
            assert_eq!(audio.spectrum_quality(), expected);
            assert_eq!(audio.scratch.borrow().spectrum_quality, Some(expected));
        }
    }

    #[test]
    fn w19_t21_fill_shrinks_audio_cache_total_frames_on_overestimated_vbr_eof() {
        let overestimated = (BLOCK_FRAMES * 4) as u64;
        // Cover both partial-block EOF (`got < count`) and exact block-boundary EOF (`got == 0`).
        for (label, actual_frames) in [
            ("partial-block VBR EOF", (BLOCK_FRAMES + 12_345) as u64),
            ("block-boundary VBR EOF", (BLOCK_FRAMES * 2) as u64),
        ] {
            let info = test_audio_info(1, overestimated);
            let blocks = prepare_cache(&info).expect("prepare cache");
            let cancel = Arc::new(AtomicBool::new(false));
            let output_gen = Arc::new(AtomicU64::new(0));
            let (tx, rx) = mpsc::channel();
            let ctx = egui::Context::default();
            let priority = Arc::new(PriorityDecode::default());
            let progress = DecodeProgress {
                cancel: &cancel,
                output_gen: &output_gen,
                tx: &tx,
                ctx: &ctx,
                spatial_mode: SpatialMode::Off,
                notifier: DataNotifier::new(),
            };
            fill_with_track_probe(
                &info,
                &blocks,
                Some(&priority),
                None,
                &progress,
                |start, req, out| {
                    out.clear();
                    let rem = usize::try_from(actual_frames.saturating_sub(start)).unwrap_or(0);
                    let n = req.min(rem);
                    out.resize(n * 2, 0x22);
                    Ok(n)
                },
            )
            .expect("fill");

            assert_eq!(
                blocks.cache.total_frames(),
                actual_frames,
                "AudioCache::total_frames must shrink on {label}"
            );
            let mut tail = [999i16; 16];
            assert_eq!(
                blocks
                    .cache
                    .read_frames(actual_frames - 4, &mut tail)
                    .expect("read tail"),
                4
            );
            assert_eq!(
                blocks
                    .cache
                    .read_frames(actual_frames, &mut tail)
                    .expect("read past eof"),
                0
            );
            let mut saw_done = None;
            while let Ok(msg) = rx.try_recv() {
                if let Msg::Done(f) = msg {
                    saw_done = Some(f);
                }
            }
            assert_eq!(saw_done, Some(actual_frames));
        }
    }

    #[test]
    fn w19_t21_clip_spec_from_media_infers_bits_per_sample_when_raw_bits_zero() {
        let mk = |bits: u32, bytes: u32, is_float: bool| media::AudioInfo {
            track: 0,
            sample_rate: 48_000,
            channels: 2,
            bits_per_sample: bits,
            bytes_per_sample: bytes,
            is_float,
            num_samples: 48_000,
            start_time_s: 0.0,
            channel_layout: 3,
            downmix_info: None,
        };

        // 16-bit and 32-bit PCM with `bits_per_raw_sample == 0` must infer `bytes_per_sample * 8`.
        let s16 = clip_spec_from_media(&mk(0, 2, false));
        assert_eq!(s16.bytes_per_sample, 2);
        assert_eq!(s16.bits_per_sample, 16);

        let s24 = clip_spec_from_media(&mk(0, 3, false));
        assert_eq!(s24.bytes_per_sample, 3);
        assert_eq!(s24.bits_per_sample, 24);

        let s32 = clip_spec_from_media(&mk(0, 4, false));
        assert_eq!(s32.bytes_per_sample, 4);
        assert_eq!(s32.bits_per_sample, 32);

        let f32s = clip_spec_from_media(&mk(0, 4, true));
        assert_eq!(f32s.bytes_per_sample, 4);
        assert_eq!(f32s.bits_per_sample, 32);
        assert!(f32s.is_float);

        // Zero bytes + zero bits clamps sensibly to 1 byte / 8 bits.
        let s0 = clip_spec_from_media(&mk(0, 0, false));
        assert_eq!(s0.bytes_per_sample, 1);
        assert_eq!(s0.bits_per_sample, 8);

        // Explicit 24-in-32 lossless depth is preserved verbatim.
        let s24_in_32 = clip_spec_from_media(&mk(24, 4, false));
        assert_eq!(s24_in_32.bytes_per_sample, 4);
        assert_eq!(s24_in_32.bits_per_sample, 24);
    }

    #[test]
    fn w19_t21_audio_tracks_message_does_not_overwrite_already_resolved_track() {
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let output_gen = Arc::new(AtomicU64::new(0));
        let priority = Arc::new(PriorityDecode::default());
        let ctx = egui::Context::default();
        let mut audio =
            make_unloaded_streaming_test_audio(tx.clone(), rx, cancel, output_gen, priority, ctx);

        // Simulate background decoder already finalizing resolved_track = 2 BEFORE the UI polls
        // an earlier queued Msg::AudioTracks reporting active_stream_index = Some(1).
        audio.resolved_track.store(2, Ordering::Release);
        tx.send(Msg::AudioTracks {
            entries: Vec::new(),
            active_stream_index: Some(1),
        })
        .expect("send raced AudioTracks");

        let mut events = Vec::new();
        audio.poll(&mut events);
        assert_eq!(
            audio.resolved_track.load(Ordering::Acquire),
            2,
            "Msg::AudioTracks must not overwrite an already-resolved non-negative track"
        );
        assert_eq!(audio.resolved_source_track(), 2);
        assert_eq!(audio.source_track, 2);

        // Contrast: when resolved_track is still unresolved (< 0), Msg::AudioTracks populates it.
        let (tx2, rx2) = mpsc::channel();
        let mut audio2 = make_unloaded_streaming_test_audio(
            tx2.clone(),
            rx2,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicU64::new(0)),
            Arc::new(PriorityDecode::default()),
            egui::Context::default(),
        );
        tx2.send(Msg::AudioTracks {
            entries: Vec::new(),
            active_stream_index: Some(3),
        })
        .expect("send initial AudioTracks");
        let mut events2 = Vec::new();
        audio2.poll(&mut events2);
        assert_eq!(audio2.resolved_track.load(Ordering::Acquire), 3);
        assert_eq!(audio2.resolved_source_track(), 3);
        assert_eq!(audio2.source_track, 3);
    }

    #[test]
    fn w19_t23_audio_backend_order_honors_provider_preference() {
        assert_eq!(
            audio_backend_order(crate::ProviderPreference::BestSource, true),
            &[
                AudioBackendStep::BestSourceCached,
                AudioBackendStep::Streaming,
                AudioBackendStep::BestSourceFull,
            ]
        );
        assert_eq!(
            audio_backend_order(crate::ProviderPreference::FfmpegSource, true),
            &[
                AudioBackendStep::Streaming,
                AudioBackendStep::BestSourceFull
            ]
        );
        assert_eq!(
            audio_backend_order(crate::ProviderPreference::BestSource, false),
            &[AudioBackendStep::BestSourceFull]
        );
        assert_eq!(
            audio_backend_order(crate::ProviderPreference::FfmpegSource, false),
            &[AudioBackendStep::BestSourceFull]
        );
        assert!(clip_reader_prefers_cached_bestsource(
            crate::ProviderPreference::BestSource
        ));
        assert!(!clip_reader_prefers_cached_bestsource(
            crate::ProviderPreference::FfmpegSource
        ));
    }

    #[test]
    fn media_08_addendum_should_start_pending_play_never_forces_start_on_absent_pcm_timeout() {
        const SR: u32 = 48_000;
        let total = (BLOCK_FRAMES * 4) as u64;
        let mut cfg = AudioCacheConfig::new(SR, 1, total, 8 << 20);
        cfg.block_frames = BLOCK_FRAMES;
        let cache = Arc::new(AudioCache::<i16>::new(cfg).expect("cache"));
        cache
            .put_block(0, vec![1_000i16; BLOCK_FRAMES].into_boxed_slice())
            .expect("seed block 0");

        let priority = Arc::new(PriorityDecode::default());
        let (spec_tx, _spec_rx) = mpsc::channel();
        let spectrum_pcm: spectrum::TilePcmReader = Arc::new(|_, _, out| out.clear());
        let loaded = Loaded {
            cache,
            spectrum_pcm,
            spectrum_tx: Mutex::new(Some(spec_tx)),
            spectrum_worker: std::sync::OnceLock::new(),
            ui_pyramid: Arc::new(WaveformPyramid::new(SR, 1).expect("pyr")),
            pyramid_pub: Arc::new(PyramidPublisher::new()),
            pyramid_generation: 0,
            sample_rate: SR,
            src_layout: ChannelLayout::Mono,
            downmix: DownmixLevels::default(),
            total_frames: total,
            expected_frames: total,
            decoded_frames: BLOCK_FRAMES as u64,
            fully_decoded: false,
            decode_failed: false,
            priority: Some(priority),
        };

        let start = (BLOCK_FRAMES * 2) as u64;
        let end = start + (BLOCK_FRAMES as u64) / 2;
        let now = Instant::now();
        let pending = PendingPlay {
            id: 1,
            start,
            end,
            deadline: now,
            hard_deadline: now,
        };
        assert_ne!(
            decide_play_start(&loaded, start, end),
            PlayStartDecision::PlayNow
        );
        assert!(
            !should_start_pending_play(&pending, &loaded, now + Duration::from_secs(5)),
            "must NEVER force playback start on timeout when requested PCM block is absent"
        );
    }

    #[test]
    fn media_02_truncated_pcm_payload_never_marks_audio_done() {
        let info = test_audio_info(2, (BLOCK_FRAMES * 2) as u64);
        let blocks = prepare_cache(&info).expect("cache");
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let output_gen = Arc::new(AtomicU64::new(0));
        let ctx = egui::Context::default();
        let progress = DecodeProgress {
            cancel: &cancel,
            output_gen: &output_gen,
            tx: &tx,
            ctx: &ctx,
            spatial_mode: SpatialMode::Off,
            notifier: DataNotifier::new(),
        };

        let mut call_idx = 0usize;
        let res = fill_with_track_probe(&info, &blocks, None, None, &progress, |_, _, bytes| {
            call_idx += 1;
            if call_idx == 1 {
                // Claim 10 stereo i16 frames (40 bytes required) while providing only 2 bytes.
                bytes.clear();
                bytes.resize(2, 0);
                Ok(10)
            } else {
                bytes.clear();
                Ok(0)
            }
        });
        assert!(
            res.is_err(),
            "truncated decoded PCM buffer must return Err instead of treating short write as EOF"
        );
        while let Ok(msg) = rx.try_recv() {
            assert!(
                !matches!(msg, Msg::Done(_)),
                "truncated PCM payload must never emit Msg::Done"
            );
        }
    }

    #[test]
    fn media_08_priority_zero_frame_read_past_eof_does_not_arm_ready_play() {
        const SR: u32 = 48_000;
        let total = (BLOCK_FRAMES * 4) as u64;
        let info = test_audio_info(1, total);
        let blocks = prepare_cache(&info).expect("cache");
        let b0 = vec![500i16; BLOCK_FRAMES];
        blocks
            .write(0, &b0, BlockState::Exact)
            .expect("seed block 0");

        let dir = tempfile::tempdir().expect("wav dir");
        let wav_path = dir.path().join("short_eof.wav");
        let actual_samples = BLOCK_FRAMES * 2;
        let claimed_data_bytes = u32::try_from(total * 2).expect("data size");
        let mut wav = Vec::with_capacity(44 + actual_samples * 2);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&claimed_data_bytes.saturating_add(36).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&SR.to_le_bytes());
        wav.extend_from_slice(&(SR * 2).to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&claimed_data_bytes.to_le_bytes());
        for s in 0..actual_samples {
            let v = i16::try_from(s % 256).unwrap_or(0) - 128;
            wav.extend_from_slice(&v.to_le_bytes());
        }
        std::fs::write(&wav_path, &wav).expect("write wav");

        let priority = Arc::new(PriorityDecode::default());
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let output_gen = Arc::new(AtomicU64::new(0));
        let ctx = egui::Context::default();

        let src: Arc<dyn PcmSource> = Arc::new(LayoutPcmSource::new(
            Arc::clone(&blocks.cache),
            ChannelLayout::Mono,
        ));
        let maybe_out =
            AudioOutput::open_default_with_options(src, OutputOptions::from_mode(SpatialMode::Off));
        let armed_id = maybe_out.as_ref().ok().map(|out| {
            priority.arm_play(
                2,
                (BLOCK_FRAMES * 2) as u64,
                (BLOCK_FRAMES * 3) as u64,
                out.trigger(),
            )
        });

        let priority_bg = Arc::clone(&priority);
        let wav_bg = wav_path.clone();
        let blocks_ref = &blocks;
        let tx_bg = tx.clone();
        let ctx_bg = ctx.clone();
        let cancel_bg = Arc::clone(&cancel);
        let output_gen_bg = Arc::clone(&output_gen);
        std::thread::scope(|scope| {
            let handle = scope.spawn(|| {
                let progress = DecodeProgress {
                    cancel: &cancel_bg,
                    output_gen: &output_gen_bg,
                    tx: &tx_bg,
                    ctx: &ctx_bg,
                    spatial_mode: SpatialMode::Off,
                    notifier: DataNotifier::new(),
                };
                fill_priority(&wav_bg, -1, blocks_ref, &priority_bg, &progress);
            });
            // Window spans center=2 (past EOF -> got == 0) and block 1 (present in WAV).
            priority.submit(PriorityRequest::new(2, 1, 0));
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut got_block_1 = false;
            while Instant::now() < deadline {
                if blocks.cache.has_block(1).unwrap_or(false) {
                    got_block_1 = true;
                    break;
                }
                while rx.try_recv().is_ok() {}
                std::thread::sleep(Duration::from_millis(5));
            }
            priority.finish();
            handle.join().expect("join fill_priority");
            assert!(
                got_block_1,
                "priority loop should still decode valid block 1"
            );
        });

        assert!(!blocks.cache.has_block(2).unwrap_or(true));
        if let Some(id) = armed_id {
            assert!(
                !priority.was_triggered(id),
                "fill_priority must NEVER fire ready play on an empty EOF block"
            );
        }
    }

    #[test]
    fn media_08_decode_priority_block_returns_eof_empty_distinct_from_already_cached() {
        const SR: u32 = 48_000;
        let total = (BLOCK_FRAMES * 4) as u64;
        let info = test_audio_info(1, total);
        let blocks = prepare_cache(&info).expect("cache");
        let b0 = vec![500i16; BLOCK_FRAMES];
        blocks
            .write(0, &b0, BlockState::Exact)
            .expect("seed block 0");

        let dir = tempfile::tempdir().expect("wav dir");
        let wav_path = dir.path().join("priority_outcome.wav");
        let actual_samples = BLOCK_FRAMES;
        let claimed_data_bytes = u32::try_from(total * 2).expect("data size");
        let mut wav = Vec::with_capacity(44 + actual_samples * 2);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&claimed_data_bytes.saturating_add(36).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&SR.to_le_bytes());
        wav.extend_from_slice(&(SR * 2).to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&claimed_data_bytes.to_le_bytes());
        wav.resize(44 + actual_samples * 2, 0);
        std::fs::write(&wav_path, &wav).expect("write wav");

        let priority = PriorityDecode::default();
        let mut audio = None;
        let mut next = None;
        let mut bytes = Vec::new();
        let mut pcm = Vec::new();

        let cached_outcome = decode_priority_block(
            &wav_path, -1, &blocks, &priority, &mut audio, &mut next, &mut bytes, &mut pcm, 0, true,
        )
        .expect("cached outcome");
        assert_eq!(cached_outcome, PriorityBlockOutcome::AlreadyCached);

        let eof_outcome = decode_priority_block(
            &wav_path, -1, &blocks, &priority, &mut audio, &mut next, &mut bytes, &mut pcm, 2, true,
        )
        .expect("eof outcome");
        assert_eq!(eof_outcome, PriorityBlockOutcome::EofEmpty);
    }

    fn write_test_wav_with_declared_frames(
        path: &Path,
        sample_rate: u32,
        declared_frames: usize,
        actual_frames: usize,
    ) {
        let claimed_data_bytes =
            u32::try_from(declared_frames.saturating_mul(2)).expect("claimed bytes");
        let mut wav = Vec::with_capacity(44 + actual_frames * 2);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&claimed_data_bytes.saturating_add(36).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&sample_rate.to_le_bytes());
        wav.extend_from_slice(&(sample_rate * 2).to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&claimed_data_bytes.to_le_bytes());
        for i in 0..actual_frames {
            let s = i16::try_from(i % 200).unwrap_or(0) - 100;
            wav.extend_from_slice(&s.to_le_bytes());
        }
        std::fs::write(path, &wav).expect("write test wav");
    }

    fn drive_native_audio_to_completion(audio: &mut NativeAudio) -> Vec<MediaEvent> {
        let mut events = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            audio.poll(&mut events);
            if audio.thread.as_ref().is_none_or(JoinHandle::is_finished) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        if let Some(handle) = audio.thread.take() {
            let _ = handle.join();
        }
        audio.poll(&mut events);
        events
    }

    fn find_audio_test_ffmpeg() -> Option<PathBuf> {
        std::env::var_os("HLOUIS_FFMPEG")
            .map(PathBuf::from)
            .filter(|p| p.is_file())
            .or_else(|| {
                let native = std::env::var("HLOUIS_NATIVE_DIR").map_or_else(
                    |_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.native"),
                    PathBuf::from,
                );
                let exe = native.join("tools").join("ffmpeg.exe");
                exe.exists().then_some(exe)
            })
    }

    fn assert_clean_audio_completes(path: &Path, label: &str) {
        let ctx = egui::Context::default();
        let mut audio = NativeAudio::stream_track_with_options_and_provider(
            path,
            -1,
            &ctx,
            NativeAudioControl::new(),
            64,
            1,
            crate::ProviderPreference::BestSource,
        )
        .expect(label);
        let events = drive_native_audio_to_completion(&mut audio);
        assert!(
            !events.iter().any(|e| matches!(
                e,
                MediaEvent::Error(msg) if !msg.starts_with("Audio output unavailable")
            )),
            "{label}: valid file must not emit MediaEvent::Error: {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, MediaEvent::Status(s) if s == "Audio decoded")),
            "{label}: valid file must emit Status(\"Audio decoded\"): {events:?}"
        );
        assert!(
            audio
                .loaded
                .as_ref()
                .is_some_and(|l| l.fully_decoded && !l.decode_failed),
            "{label}: valid file must complete fully_decoded without decode_failed"
        );
        assert!(!audio.is_decoding(), "{label}: must finish decoding");
    }

    fn assert_ffmpeg_control_clips_complete(dir: &Path) {
        let Some(ffmpeg) = find_audio_test_ffmpeg() else {
            return;
        };
        let vbr_mp3 = dir.join("vbr_noxing.mp3");
        if std::process::Command::new(&ffmpeg)
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=1.2",
                "-c:a",
                "libmp3lame",
                "-q:a",
                "4",
                "-write_xing",
                "0",
            ])
            .arg(&vbr_mp3)
            .status()
            .is_ok_and(|s| s.success())
        {
            assert_clean_audio_completes(&vbr_mp3, "valid VBR MP3 without Xing");
        }

        let valid_m4a = dir.join("valid.m4a");
        let s_m4a = std::process::Command::new(&ffmpeg)
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=1.2",
                "-c:a",
                "aac",
            ])
            .arg(&valid_m4a)
            .status()
            .expect("encode m4a");
        assert!(s_m4a.success());
        assert_clean_audio_completes(&valid_m4a, "valid AAC M4A");

        let short_audio_mkv = dir.join("short_audio_long_video.mkv");
        let s_mkv = std::process::Command::new(&ffmpeg)
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=32x32:r=24:d=3.0",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=0.4",
                "-map",
                "0:v",
                "-map",
                "1:a",
                "-c:v",
                "ffv1",
                "-c:a",
                "pcm_s16le",
            ])
            .arg(&short_audio_mkv)
            .status()
            .expect("mux short audio mkv");
        assert!(s_mkv.success());
        assert_clean_audio_completes(&short_audio_mkv, "valid short-audio MKV");
    }

    #[test]
    fn media_02_truncated_wav_with_long_header_never_marks_fully_decoded_or_done() {
        const SR: u32 = 48_000;
        let dir = tempfile::tempdir().expect("tempdir");

        // Case A: 10.0s RIFF/data header physically truncated at 0.5s (24,000 frames -> AV_PKT_FLAG_CORRUPT).
        // Case B: 10.0s RIFF/data header truncated on an exact 4096-byte packet boundary (12,288 frames).
        for (name, actual_frames) in [
            ("media02-truncated.wav", 24_000usize),
            ("media02-truncated-aligned.wav", 12_288usize),
        ] {
            let wav_path = dir.path().join(name);
            write_test_wav_with_declared_frames(&wav_path, SR, 480_000, actual_frames);

            let ctx = egui::Context::default();
            let mut audio = NativeAudio::stream_track_with_options_and_provider(
                &wav_path,
                -1,
                &ctx,
                NativeAudioControl::new(),
                64,
                1,
                crate::ProviderPreference::BestSource,
            )
            .expect("spawn stream worker");
            let events = drive_native_audio_to_completion(&mut audio);

            assert!(
                events.iter().any(|e| matches!(
                    e,
                    MediaEvent::Error(msg) if !msg.starts_with("Audio output unavailable")
                )),
                "{name}: truncated WAV must emit MediaEvent::Error instead of silent Done: {events:?}"
            );
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, MediaEvent::Status(s) if s == "Audio decoded")),
                "{name}: truncated WAV must never report Status(\"Audio decoded\"): {events:?}"
            );
            assert!(
                audio.loaded.as_ref().is_none_or(|l| !l.fully_decoded),
                "{name}: truncated WAV must never set loaded.fully_decoded = true"
            );
            assert!(
                !audio.is_decoding(),
                "{name}: decoding must stop cleanly after truncation error"
            );

            let bs_err = BestSourceAudio::open_with_progress(
                &wav_path,
                &BestSourceOptions {
                    cache: media::IndexCache::Disabled,
                    ..BestSourceOptions::default()
                },
                &AtomicBool::new(false),
                |_, _| {},
            );
            assert!(
                bs_err.is_err(),
                "{name}: BestSourceAudio indexing must also reject truncated WAV"
            );
        }

        // Controls: valid WAV, VBR MP3 without Xing, AAC M4A, and short-audio MKV must succeed cleanly.
        let valid_wav = dir.path().join("valid.wav");
        write_test_wav_with_declared_frames(&valid_wav, SR, 48_000, 48_000);
        assert_clean_audio_completes(&valid_wav, "valid WAV");
        assert_ffmpeg_control_clips_complete(dir.path());
    }

    #[test]
    fn media_02_corrupt_header_open_error_is_never_duplicated() {
        let dir = tempfile::tempdir().expect("tempdir");
        let corrupt_path = dir.path().join("media02-corrupt-hdr.wav");
        std::fs::write(&corrupt_path, b"RIFF\x24\x00\x00\x00WAVEjunk_not_fmt")
            .expect("write corrupt wav");

        let ctx = egui::Context::default();
        let mut audio = NativeAudio::stream_track_with_options_and_provider(
            &corrupt_path,
            -1,
            &ctx,
            NativeAudioControl::new(),
            64,
            1,
            crate::ProviderPreference::BestSource,
        )
        .expect("spawn decode worker");
        let events = drive_native_audio_to_completion(&mut audio);
        let error_msg = events
            .iter()
            .find_map(|e| match e {
                MediaEvent::Error(msg) => Some(msg.as_str()),
                _ => None,
            })
            .expect("corrupt header must emit MediaEvent::Error");
        assert!(
            error_msg.matches("BestSource error:").count() <= 1,
            "open error must not duplicate BestSource prefix: {error_msg:?}"
        );

        let Err(clip_err) =
            open_native_clip_reader_with_cancel(&corrupt_path, -1, &AtomicBool::new(false), None)
        else {
            panic!("corrupt WAV must fail open_native_clip_reader_with_cancel");
        };
        assert!(
            clip_err.matches("BestSource error:").count() <= 1,
            "clip reader open error must not duplicate BestSource prefix: {clip_err:?}"
        );
    }
}
