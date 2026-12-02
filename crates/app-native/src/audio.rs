//! [`NativeAudio`]: background `BestSource` audio decode into an [`AudioCache`], waveform peaks
//! ([`WaveformPyramid`]), on-demand STFT spectrum, and WASAPI playback through [`AudioOutput`].

use crate::audio_control::NativeAudioControl;
use crate::video::{AudioGate, GateState};
use app_core::media::{AudioProvider, MediaEvent};
use audio_cache::{
    AudioCache, AudioCacheConfig, BlockState, PlayStartDecision, PlayStartWaitPolicy,
    PriorityCoalescer, PriorityRequest,
};
use audio_out::{AudioOutput, ChannelLayout, LayoutPcmSource, OutputOptions, PcmSource};
use audio_peaks::{PeakBucket, WaveformPyramid};
use media::StreamingAudio;
use media::{
    AudioProvider as _, BestSourceAudio, BestSourceOptions, IndexStore, MediaError, track_types,
};
use playback::DEFAULT_PLAYBACK_SPEED;
use spectrum::{ColorLut, SpectrumCache, SpectrumColorScheme, SpectrumQuality};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const BLOCK_FRAMES: usize = 65_536;
/// RAM budget of the decoded PCM cache; older blocks spill to a temp file beyond it.
const CACHE_RAM_BYTES: usize = 160 * 1024 * 1024;

type Pyramid = Arc<Mutex<WaveformPyramid>>;

enum Msg {
    Loaded {
        cache: Arc<AudioCache<i16>>,
        pyramid: Pyramid,
        sample_rate: u32,
        channels: u16,
        total_frames: u64,
        priority: Option<Arc<PriorityDecode>>,
    },
    OutputReady(Box<Result<AudioOutput, String>>),
    Progress(String),
    DataChanged(std::ops::Range<u64>),
    Done(u64),
    NoAudio,
    Error(String),
}

struct Loaded {
    cache: Arc<AudioCache<i16>>,
    spectrum_pcm: spectrum::TilePcmReader,
    pyramid: Pyramid,
    sample_rate: u32,
    total_frames: u64,
    priority: Option<Arc<PriorityDecode>>,
}

struct SpectrumChunk {
    start_frame: u64,
    end_frame: u64,
    revision: u64,
    cache: SpectrumCache,
}

struct Scratch {
    chunk: Option<SpectrumChunk>,
    rgba: Vec<u8>,
    mono: Vec<f32>,
    pcm: Vec<i16>,
    peaks: Vec<PeakBucket>,
}

/// Decoded audio with waveform, spectrum and speaker output.
pub struct NativeAudio {
    rx: Receiver<Msg>,
    cancel: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    loaded: Option<Loaded>,
    out: Option<AudioOutput>,
    channels: u16,
    scratch: RefCell<Scratch>,
    volume: f32,
    control: NativeAudioControl,
    applied_speed_bits: u64,
    applied_volume_bits: u32,
    applied_eq_version: u64,
    ctx: egui::Context,
    pending_play: Option<PendingPlay>,
}

struct PendingPlay {
    start: u64,
    end: u64,
    deadline: Instant,
}

#[derive(Default)]
struct PriorityState {
    requests: PriorityCoalescer,
    last: Option<PriorityRequest>,
    finished: bool,
}

#[derive(Default)]
struct PriorityDecode {
    state: Mutex<PriorityState>,
    wake: Condvar,
}

impl PriorityDecode {
    fn submit(&self, request: PriorityRequest) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !state.finished && state.last != Some(request) {
            state.last = Some(request);
            state.requests.submit(request);
            self.wake.notify_one();
        }
    }

    fn failed(&self, generation: u64) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !state.requests.is_stale(generation) {
            state.last = None;
        }
    }

    fn finish(&self) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .finished = true;
        self.wake.notify_one();
    }
}

/// Serializes cache and peak writes from the two decoders so waveform data follows PCM quality.
struct AudioBlocks {
    cache: Arc<AudioCache<i16>>,
    pyramid: Pyramid,
    write_lock: Mutex<()>,
}

impl AudioBlocks {
    fn write(&self, block: usize, pcm: &[i16], state: BlockState) -> Result<bool, String> {
        let _trace = perf_metrics::frame_trace::span("worker.audio_cache_write");
        let samples = pcm.into();
        let _writer = self
            .write_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !self
            .cache
            .put_block_with_state(block, samples, state)
            .map_err(|e| format!("audio cache: {e}"))?
        {
            return Ok(false);
        }
        self.pyramid
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .write_block_i16(block, pcm);
        Ok(true)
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
                    #[allow(clippy::cast_possible_truncation)]
                    {
                        (f.clamp(-1.0, 1.0) * 32_767.0) as i16
                    }
                }));
            }
            8 => {
                out.extend(bytes.as_chunks::<8>().0.iter().map(|&c| {
                    let f = f64::from_le_bytes(c);
                    #[allow(clippy::cast_possible_truncation)]
                    {
                        (f.clamp(-1.0, 1.0) * 32_767.0) as i16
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
            _ => out.resize(count, 0),
        }
    }
}

fn decode_thread(
    path: &Path,
    gate: Option<&AudioGate>,
    stream: bool,
    cancel: &AtomicBool,
    tx: &Sender<Msg>,
    ctx: &egui::Context,
    spatial_audio: bool,
) -> Result<(), String> {
    if stream {
        match StreamingAudio::open(path) {
            Ok(audio) => {
                return decode_stream(
                    path,
                    audio,
                    &DecodeProgress {
                        cancel,
                        tx,
                        ctx,
                        spatial_audio,
                    },
                );
            }
            Err(error) => match track_types(path) {
                Ok(types) if !types.contains(&bestsource_audio_type()) => {
                    let _ = tx.send(Msg::NoAudio);
                    ctx.request_repaint();
                    return Ok(());
                }
                Ok(_) => {
                    let _ = tx.send(Msg::Progress(format!(
                        "Streaming audio unavailable ({error}); indexing audio"
                    )));
                    ctx.request_repaint();
                }
                Err(e) => return Err(format!("cannot inspect streams: {e}; {error}")),
            },
        }
    }

    let store = IndexStore::default_location();
    let mut opts = BestSourceOptions::default();
    if let Some(store) = &store {
        opts.cache = store
            .cache_for(path)
            .map_err(|e| format!("index cache: {e}"))?;
    }
    opts.threads = 2;

    match track_types(path) {
        Ok(types) if !types.contains(&bestsource_audio_type()) => {
            let _ = tx.send(Msg::NoAudio);
            return Ok(());
        }
        Ok(_) => {}
        Err(e) => return Err(format!("cannot inspect streams: {e}")),
    }

    let mut audio = if let Some(gate) = gate {
        // Wait for the exact audio index shared with the video worker.
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Ok(());
            }
            match gate.state() {
                GateState::Pending => {
                    let _ = tx.send(Msg::Progress("Waiting for the audio index ...".to_owned()));
                    std::thread::sleep(Duration::from_millis(150));
                }
                GateState::Failed(m) => return Err(format!("audio index unavailable: {m}")),
                GateState::Ready => break,
            }
        }
        BestSourceAudio::open_cached_only(path, &opts).map_err(|e| e.to_string())?
    } else {
        let mut last = -10i64;
        let txp = tx.clone();
        let c2 = ctx.clone();
        BestSourceAudio::open_with_progress(path, &opts, cancel, move |cur, tot| {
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

    let info = audio.audio_info().clone();
    let blocks = prepare_cache(&info)?;
    fill(
        &info,
        &blocks,
        None,
        &DecodeProgress {
            cancel,
            tx,
            ctx,
            spatial_audio,
        },
        |frame, count, bytes| {
            audio
                .samples_into(frame, count, bytes)
                .map_err(|e| format!("audio decode at {frame}: {e}"))?;
            Ok(count)
        },
    )
}

fn decode_stream(
    path: &Path,
    mut audio: StreamingAudio,
    decode: &DecodeProgress<'_>,
) -> Result<(), String> {
    let info = audio.info().clone();
    let blocks = prepare_cache(&info)?;
    let priority = Arc::new(PriorityDecode::default());
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("hlouis-audio-scrub".into())
            .spawn_scoped(scope, || fill_priority(path, &blocks, &priority, decode))
            .map_err(|e| format!("cannot start the audio seek worker: {e}"))?;
        let result = fill(
            &info,
            &blocks,
            Some(&priority),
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

fn prepare_cache(info: &media::AudioInfo) -> Result<AudioBlocks, String> {
    let channels = u16::try_from(info.channels).map_err(|_| "too many audio channels")?;
    let total = info.num_samples;
    let mut pyr =
        WaveformPyramid::new(info.sample_rate, channels).map_err(|e| format!("waveform: {e}"))?;
    pyr.reserve_frames(total);
    let pyramid: Pyramid = Arc::new(Mutex::new(pyr));
    let mut cfg = AudioCacheConfig::new(info.sample_rate, channels, total, CACHE_RAM_BYTES);
    cfg.spill_dir = Some(std::env::temp_dir().join("hlouis-sub-edit-audio"));
    if let Some(d) = &cfg.spill_dir {
        std::fs::create_dir_all(d).map_err(|e| format!("audio cache directory: {e}"))?;
    }
    let cache = Arc::new(AudioCache::<i16>::new(cfg).map_err(|e| format!("audio cache: {e}"))?);
    Ok(AudioBlocks {
        cache,
        pyramid,
        write_lock: Mutex::new(()),
    })
}

struct DecodeProgress<'a> {
    cancel: &'a AtomicBool,
    tx: &'a Sender<Msg>,
    ctx: &'a egui::Context,
    spatial_audio: bool,
}

impl DecodeProgress<'_> {
    fn send(&self, msg: Msg) {
        let _ = self.tx.send(msg);
        self.ctx.request_repaint();
    }
}

fn fill_priority(
    path: &Path,
    blocks: &AudioBlocks,
    priority: &PriorityDecode,
    decode: &DecodeProgress<'_>,
) {
    // Open alongside sequential decoding so the first scrub only has to seek and decode.
    // This speculative open may fail transiently. Retry on demand and report that failure.
    let mut audio = StreamingAudio::open(path).ok();
    let mut bytes = Vec::new();
    let mut pcm = Vec::new();
    loop {
        let window = {
            let mut state = priority
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            while !state.finished && !state.requests.has_pending() {
                state = priority
                    .wake
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            if state.finished {
                return;
            }
            let total = usize::try_from(blocks.cache.total_frames().div_ceil(BLOCK_FRAMES as u64))
                .unwrap_or(usize::MAX);
            let center = state.last.map_or(0, |request| request.center_block);
            state
                .requests
                .take_window(total, |_| false)
                .map(|(generation, window)| (generation, window, center))
        };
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
                || state.requests.is_stale(generation)
                || decode.cancel.load(Ordering::Relaxed)
            {
                break;
            }
            drop(state);
            let result = (|| {
                if blocks.cache.has_block(block).map_err(|e| e.to_string())? {
                    return Ok(false);
                }
                if audio.is_none() {
                    audio = Some(StreamingAudio::open(path).map_err(|e| e.to_string())?);
                }
                let stream = audio.as_mut().ok_or("audio seek decoder unavailable")?;
                if next != Some(block) {
                    stream
                        .seek(block as u64 * BLOCK_FRAMES as u64)
                        .map_err(|e| e.to_string())?;
                }
                let got = stream
                    .read(BLOCK_FRAMES, &mut bytes)
                    .map_err(|e| e.to_string())?;
                next = Some(block + 1);
                if got == 0 {
                    return Ok(false);
                }
                convert_to_i16(&bytes, stream.info(), &mut pcm);
                blocks.write(block, &pcm, BlockState::Provisional)
            })();
            match result {
                Ok(true) => decode.send(Msg::DataChanged(
                    block as u64 * BLOCK_FRAMES as u64..(block as u64 + 1) * BLOCK_FRAMES as u64,
                )),
                Ok(false) => {
                    // The sequential decoder may have just landed the requested block between
                    // periodic DataChanged batches; wake the UI so `pending_play` starts now.
                    if block == center {
                        decode.ctx.request_repaint();
                    }
                }
                Err(e) => {
                    audio = None;
                    priority.failed(generation);
                    decode.send(Msg::Error(format!(
                        "cannot decode audio at block {block}: {e}"
                    )));
                    break;
                }
            }
        }
    }
}

/// Decodes the whole track block by block into the PCM cache and the waveform pyramid.
fn fill(
    info: &media::AudioInfo,
    blocks: &AudioBlocks,
    priority: Option<&Arc<PriorityDecode>>,
    decode: &DecodeProgress<'_>,
    mut read: impl FnMut(u64, usize, &mut Vec<u8>) -> Result<usize, String>,
) -> Result<(), String> {
    let total = info.num_samples;
    let mut bytes = Vec::new();
    let mut pcm = Vec::new();
    let mut frame = 0u64;
    let mut ready = false;
    let mut block = 0usize;
    let mut changed_from = 0;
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
        convert_to_i16(&bytes, info, &mut pcm);
        blocks.write(block, &pcm, BlockState::Exact)?;
        frame += got as u64;
        block += 1;

        if !ready {
            let channels = u16::try_from(info.channels).map_err(|_| "too many audio channels")?;
            if decode
                .tx
                .send(Msg::Loaded {
                    cache: Arc::clone(&blocks.cache),
                    pyramid: Arc::clone(&blocks.pyramid),
                    sample_rate: info.sample_rate,
                    channels,
                    total_frames: blocks.cache.total_frames(),
                    priority: priority.cloned(),
                })
                .is_err()
            {
                return Ok(());
            }
            decode.ctx.request_repaint();
            // Open WASAPI output asynchronously so the first waveform paints immediately and
            // sequential PCM decoding continues without stalling on device initialization.
            let src_layout = ChannelLayout::from_ffmpeg_mask(info.channel_layout, channels);
            let out_source: Arc<dyn PcmSource> =
                Arc::new(LayoutPcmSource::new(Arc::clone(&blocks.cache), src_layout));
            let out_opts = OutputOptions {
                spatial_audio: decode.spatial_audio,
            };
            let out_tx = decode.tx.clone();
            let out_ctx = decode.ctx.clone();
            if let Err(err) = std::thread::Builder::new()
                .name("hlouis-audio-out-init".into())
                .spawn(move || {
                    let output = AudioOutput::open_default_with_options(out_source, out_opts)
                        .map_err(|e| e.to_string());
                    let _ = out_tx.send(Msg::OutputReady(Box::new(output)));
                    out_ctx.request_repaint();
                })
            {
                let fallback_source: Arc<dyn PcmSource> =
                    Arc::new(LayoutPcmSource::new(Arc::clone(&blocks.cache), src_layout));
                let output = AudioOutput::open_default_with_options(fallback_source, out_opts)
                    .map_err(|e| format!("{e} (async init unavailable: {err})"));
                let _ = decode.tx.send(Msg::OutputReady(Box::new(output)));
                decode.ctx.request_repaint();
            }
            ready = true;
        }
        if block == 1 || block.is_multiple_of(8) {
            decode.send(Msg::DataChanged(changed_from..frame));
            changed_from = frame;
        }
        if got < count {
            break;
        }
    }
    if !ready {
        return Err("audio decoder returned no PCM samples".to_owned());
    }
    if changed_from < frame {
        decode.send(Msg::DataChanged(changed_from..frame));
    }
    decode.send(Msg::Done(frame));
    Ok(())
}

/// `AVMEDIA_TYPE_AUDIO`.
const fn bestsource_audio_type() -> i32 {
    1
}

impl NativeAudio {
    /// Starts decoding `path` in the background. With a `gate`, waits for the video worker's
    /// shared exact index instead of indexing the file a second time.
    pub fn open(
        path: &Path,
        ctx: &egui::Context,
        gate: Option<Arc<AudioGate>>,
    ) -> Result<Self, String> {
        Self::spawn(path, ctx, gate, false, NativeAudioControl::new())
    }

    pub(crate) fn stream_with_control(
        path: &Path,
        ctx: &egui::Context,
        control: NativeAudioControl,
    ) -> Result<Self, String> {
        Self::spawn(path, ctx, None, true, control)
    }

    fn spawn(
        path: &Path,
        ctx: &egui::Context,
        gate: Option<Arc<AudioGate>>,
        stream: bool,
        control: NativeAudioControl,
    ) -> Result<Self, String> {
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let p: PathBuf = path.to_path_buf();
        let c = Arc::clone(&cancel);
        let ctx2 = ctx.clone();
        let spatial_audio = control.spatial_audio();
        let thread = std::thread::Builder::new()
            .name("hlouis-audio-decode".to_owned())
            .spawn(move || {
                if let Err(e) =
                    decode_thread(&p, gate.as_deref(), stream, &c, &tx, &ctx2, spatial_audio)
                {
                    let _ = tx.send(Msg::Error(e));
                    ctx2.request_repaint();
                }
            })
            .map_err(|e| format!("cannot start the audio decoder: {e}"))?;
        let volume = control.volume();
        Ok(Self {
            rx,
            cancel,
            thread: if stream { None } else { Some(thread) },
            loaded: None,
            out: None,
            channels: 2,
            scratch: RefCell::new(Scratch {
                chunk: None,
                rgba: Vec::new(),
                mono: Vec::new(),
                pcm: Vec::new(),
                peaks: Vec::new(),
            }),
            volume,
            control,
            applied_speed_bits: DEFAULT_PLAYBACK_SPEED.to_bits(),
            applied_volume_bits: volume.to_bits(),
            applied_eq_version: u64::MAX,
            ctx: ctx.clone(),
            pending_play: None,
        })
    }

    fn sync_control_to_output(&mut self, force: bool) {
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
        if self.pending_play.is_none() && self.out.as_ref().is_none_or(|out| !out.is_playing()) {
            self.request_audio(frame);
        }
    }

    fn request_audio(&self, frame: u64) {
        let Some(loaded) = &self.loaded else { return };
        if frame < loaded.total_frames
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

    fn poll_pending_play(&mut self) {
        let (Some(pending), Some(loaded), Some(output)) =
            (&self.pending_play, &self.loaded, &self.out)
        else {
            return;
        };
        let _trace = perf_metrics::frame_trace::span("ui.audio_pending");
        if loaded.cache.try_has_range(pending.start, 1) || Instant::now() >= pending.deadline {
            output.play(pending.start, pending.end);
            self.pending_play = None;
        } else {
            self.ctx
                .request_repaint_after(pending.deadline.saturating_duration_since(Instant::now()));
        }
    }

    fn frames_for_ms(&self, ms: i64) -> u64 {
        let Some(l) = &self.loaded else { return 0 };
        u64::try_from(ms.max(0)).unwrap_or(0) * u64::from(l.sample_rate) / 1_000
    }
}

impl Drop for NativeAudio {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn read_mono_samples(
    cache: &AudioCache<i16>,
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
    for f in scratch.chunks_exact(channels).take(n) {
        let sum: i32 = f.iter().map(|&s| i32::from(s)).sum();
        #[allow(clippy::cast_possible_truncation)]
        out.push((sum / i32::try_from(channels).unwrap_or(1)) as i16);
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
        read_mono_samples(
            &l.cache,
            usize::from(self.channels.max(1)),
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
        if pad == 0 {
            l.pyramid
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .query_columns(s, e, rest, out);
        } else {
            out.resize(pad, PeakBucket::default());
            let mut sc = self.scratch.borrow_mut();
            l.pyramid
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .query_columns(s, e, rest, &mut sc.peaks);
            out.extend_from_slice(&sc.peaks);
        }
    }
    fn poll(&mut self, out: &mut Vec<MediaEvent>) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Loaded {
                    cache,
                    pyramid,
                    sample_rate,
                    channels,
                    total_frames,
                    priority,
                } => {
                    self.channels = channels;
                    let spectrum_pcm = {
                        let cache = Arc::clone(&cache);
                        let scratch = Mutex::new(Vec::new());
                        Arc::new(move |start, count, out: &mut Vec<i16>| {
                            let _trace =
                                perf_metrics::frame_trace::span("worker.spectrum_pcm_read");
                            let mut pcm = scratch.lock().unwrap_or_else(PoisonError::into_inner);
                            read_mono_samples(
                                &cache,
                                usize::from(channels),
                                start,
                                count,
                                &mut pcm,
                                out,
                            );
                        })
                    };
                    self.loaded = Some(Loaded {
                        cache,
                        spectrum_pcm,
                        pyramid,
                        sample_rate,
                        total_frames,
                        priority,
                    });
                    out.push(MediaEvent::AudioReady {
                        duration_ms: self.duration_ms(),
                    });
                }
                Msg::OutputReady(output) => match *output {
                    Ok(o) => {
                        self.out = Some(o);
                        self.sync_control_to_output(true);
                    }
                    Err(e) => {
                        self.pending_play = None;
                        out.push(MediaEvent::Error(format!(
                            "Audio output unavailable ({e}); waveform works but nothing will play"
                        )));
                    }
                },
                Msg::Progress(s) => out.push(MediaEvent::Status(s)),
                Msg::DataChanged(frames) => {
                    if let Some(loaded) = &mut self.loaded {
                        if loaded.priority.is_some() {
                            loaded.total_frames = loaded.cache.total_frames();
                        }
                        let sr = u64::from(loaded.sample_rate.max(1));
                        // Include PCM around each column's center used by the viewport's FFT.
                        let start = frames.start.saturating_sub(512) * 1_000 / sr;
                        let end = (frames.end.saturating_add(512) * 1_000).div_ceil(sr);
                        out.push(MediaEvent::AudioDataChanged {
                            start_ms: i64::try_from(start).unwrap_or(i64::MAX),
                            end_ms: i64::try_from(end).unwrap_or(i64::MAX),
                        });
                    }
                }
                Msg::Done(frames) => {
                    if let Some(loaded) = &mut self.loaded {
                        loaded.total_frames = frames;
                        loaded.priority = None;
                    }
                    out.push(MediaEvent::Status("Audio decoded".to_owned()));
                }
                Msg::NoAudio => out.push(MediaEvent::Status(
                    "This file has no audio track".to_owned(),
                )),
                Msg::Error(e) => out.push(MediaEvent::Error(format!("Audio: {e}"))),
            }
        }
        self.sync_control_to_output(false);
        self.poll_pending_play();
    }
    fn play(&mut self, start_ms: i64, end_ms: i64) {
        let _trace = perf_metrics::frame_trace::span("ui.audio_play");
        self.sync_control_to_output(false);
        let s = self.frames_for_ms(start_ms);
        let Some(loaded) = &self.loaded else {
            return;
        };
        let e = self
            .frames_for_ms(end_ms)
            .max(s + 1)
            .min(loaded.total_frames);
        self.pending_play = None;
        let Some(output) = &self.out else {
            // Audio output stream is still opening asynchronously; start as soon as it arrives.
            self.request_audio(s);
            self.pending_play = Some(PendingPlay {
                start: s,
                end: e,
                deadline: Instant::now() + Duration::from_millis(250),
            });
            return;
        };
        let decision =
            PlayStartWaitPolicy::default().decide(s, loaded.total_frames, BLOCK_FRAMES, |_| {
                loaded.priority.is_none()
                    || s < loaded.cache.sequential_frontier()
                    || loaded.cache.try_has_range(s, 1)
            });
        match decision {
            PlayStartDecision::PlayNow => {
                self.request_audio(s);
                output.play(s, e);
            }
            PlayStartDecision::WaitForBlock {
                request, max_wait, ..
            } => {
                output.stop();
                if let Some(priority) = &loaded.priority {
                    priority.submit(request);
                }
                self.pending_play = Some(PendingPlay {
                    start: s,
                    end: e,
                    deadline: Instant::now() + max_wait,
                });
                self.ctx.request_repaint_after(max_wait);
            }
            PlayStartDecision::OutOfRange => output.stop(),
        }
    }
    fn stop(&mut self) {
        self.pending_play = None;
        if let Some(o) = &self.out {
            o.stop();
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
        let quality = SpectrumQuality::Better;
        let hop = quality.base_hop() as u64;
        let sr = u64::from(l.sample_rate);
        let ch = usize::from(self.channels.max(1));
        let want_s = self.frames_for_ms(start_ms.max(0)).min(l.total_frames);
        if want_s >= l.total_frames {
            return false;
        }
        let want_e = self
            .frames_for_ms(end_ms)
            .min(l.total_frames)
            .max(want_s + 1);
        let span = want_e - want_s;
        let mut sc = self.scratch.borrow_mut();
        self.request_preview(want_s + span / 2);
        let covered = sc.chunk.as_ref().is_some_and(|c| {
            c.start_frame <= want_s
                && c.end_frame >= want_e
                && l.cache
                    .range_revision(c.start_frame, c.end_frame)
                    .is_ok_and(|rev| rev == c.revision)
        });
        if !covered {
            let c_s = want_s.saturating_sub(span);
            let c_e = (want_e + span).min(l.total_frames);
            let n = usize::try_from(c_e - c_s).unwrap_or(0);
            let Scratch { mono, pcm, .. } = &mut *sc;
            pcm.clear();
            pcm.resize(n * ch, 0);
            let revision = l.cache.range_revision(c_s, c_e).unwrap_or(0);
            let got = l.cache.read_frames(c_s, pcm).unwrap_or(0);
            mono.clear();
            mono.extend(pcm.chunks_exact(ch).take(got).map(|f| {
                let sum: f32 = f.iter().map(|&s| f32::from(s)).sum();
                sum / (32_768.0 * ch as f32)
            }));
            let cache = SpectrumCache::build_from_mono(
                mono,
                l.sample_rate,
                quality,
                spectrum::DEFAULT_DERIVATION_SCALE,
            );
            sc.chunk = Some(SpectrumChunk {
                start_frame: c_s,
                end_frame: c_e,
                revision,
                cache,
            });
        }
        let Scratch {
            chunk,
            rgba: rgba_buf,
            ..
        } = &mut *sc;
        let Some(chunk) = chunk.as_ref() else {
            return false;
        };
        let cols_total = chunk.cache.total_columns();
        if cols_total == 0 {
            return false;
        }
        let first_col = usize::try_from((want_s - chunk.start_frame) / hop).unwrap_or(0);
        let ncols = usize::try_from(span / hop + 2).unwrap_or(2);
        let ncols = ncols.min(cols_total.saturating_sub(first_col)).max(1);
        let lut = ColorLut::build(SpectrumColorScheme::ThemePalette, palette);
        let mut rgba = std::mem::take(rgba_buf);
        rgba.clear();
        rgba.resize(ncols * height_px * 4, 0);
        chunk
            .cache
            .render_viewport_into(0, first_col, ncols, height_px, None, &lut, &mut rgba);
        out.clear();
        out.reserve(width_px * height_px);
        let _ = sr;
        for y in 0..height_px {
            for x in 0..width_px {
                let col = (x * ncols / width_px).min(ncols - 1);
                let i = (y * ncols + col) * 4;
                out.push(egui::Color32::from_rgb(rgba[i], rgba[i + 1], rgba[i + 2]));
            }
        }
        *rgba_buf = rgba;
        true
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
        let (_tx, rx) = mpsc::channel();
        let pyramid: Pyramid = Arc::new(Mutex::new(WaveformPyramid::new(48_000, 1).expect("pyr")));
        let audio = NativeAudio {
            rx,
            cancel: Arc::new(AtomicBool::new(false)),
            thread: None,
            loaded: Some(Loaded {
                cache: Arc::clone(&cache),
                spectrum_pcm: Arc::new(|_, _, out| out.clear()),
                pyramid,
                sample_rate: 48_000,
                total_frames: TOTAL as u64,
                priority: None,
            }),
            out: None,
            channels: 1,
            scratch: RefCell::new(Scratch {
                chunk: None,
                rgba: Vec::new(),
                mono: Vec::new(),
                pcm: Vec::new(),
                peaks: Vec::new(),
            }),
            volume: 1.0,
            control: NativeAudioControl::new(),
            applied_speed_bits: DEFAULT_PLAYBACK_SPEED.to_bits(),
            applied_volume_bits: 1.0f32.to_bits(),
            applied_eq_version: 0,
            ctx: egui::Context::default(),
            pending_play: None,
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
        assert!(audio.render_spectrum_into(4_000, 5_000, 200, 100, &pal, &mut px));
        assert!(
            lit(&px) > 200 * 100 / 50,
            "decoded tone must be visible, lit pixels: {}",
            lit(&px)
        );
    }
}
