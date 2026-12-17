//! The common media provider traits and runtime provider selection.

use crate::bestsource::{BestSourceAudio, BestSourceOptions, BestSourceProvider, track_types};
use crate::ffi::bestsource::PartialIndex;
use crate::ffi::bestsource::{PacketScan, scan_packets};
use crate::ffi::win::{
    ThreadPriority, has_no_seek_penalty, set_current_thread_eco_qos, set_current_thread_priority,
};
use crate::index_store::IndexStore;
use crate::quick::QuickVideo;
use crate::scene_feed::{NonBlockingSceneQueue, SceneFrameConsumer, SceneTap};
use crate::verify;
use crate::{FfmsVideo, MediaError, VideoInfo};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Which decoding backend serves a track.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ProviderKind {
    /// `BestSource`: frame-accurate, cached index; the default.
    #[default]
    BestSource,
    /// `FFMS2`: fast-open fallback.
    Ffms2,
    /// Index-free libavformat/libavcodec: instant, approximate frame numbers.
    Quick,
}

impl ProviderKind {
    /// Stable name for settings files.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BestSource => "bestsource",
            Self::Ffms2 => "ffms2",
            Self::Quick => "quick",
        }
    }

    /// Parses [`Self::as_str`] (case-insensitive).
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        if s.eq_ignore_ascii_case("bestsource") {
            Some(Self::BestSource)
        } else if s.eq_ignore_ascii_case("ffms2") {
            Some(Self::Ffms2)
        } else if s.eq_ignore_ascii_case("quick") {
            Some(Self::Quick)
        } else {
            None
        }
    }
}

/// A frame-accurate video source producing tightly packed RGBA8 frames.
pub trait VideoProvider: Send {
    /// The backend behind this source.
    fn kind(&self) -> ProviderKind;

    /// Static metadata, timestamps and keyframe indices.
    fn info(&self) -> &VideoInfo;

    /// Stream-level colorimetry, HDR metadata, interlacing, and rotation.
    fn stream_metadata(&self) -> crate::VideoStreamMetadata {
        crate::VideoStreamMetadata::default()
    }

    /// Metadata extracted from the most recently decoded frame (falls back to stream metadata).
    fn last_frame_props(&self) -> crate::VideoFrameProps {
        self.stream_metadata()
    }
    /// PTS of a just-decoded or indexed frame in nanoseconds.
    fn presentation_ns(&self, frame: usize) -> Option<i64> {
        self.time_map()?
            .pts_ns
            .get(frame)
            .copied()
            .filter(|&pts| pts != i64::MIN)
    }
    /// Absolute stream selected by a native decoder.
    fn selected_track(&self) -> Option<i32> {
        None
    }
    /// Presentation timeline when a complete packet or decoded index exists.
    fn time_map(&self) -> Option<&keyframes::FrameTimeMap> {
        None
    }
    /// Enables instant-open keyframe seek previews.
    fn enable_keyframe_preview(&mut self) -> Result<(), MediaError> {
        Ok(())
    }
    /// Installs packet timestamps in the input stream time base.
    fn apply_packet_map(
        &mut self,
        _map: keyframes::FrameTimeMap,
        _pts: &[i64],
        _time_base: (i32, i32),
    ) -> Result<bool, MediaError> {
        Ok(false)
    }

    /// D3D11VA display frames from a verified index or a trusted packet timeline.
    fn decode_d3d11(
        &mut self,
        _frame_index: usize,
    ) -> Result<Option<crate::bestsource::DisplayFrame<'_>>, MediaError> {
        Ok(None)
    }

    /// Clock-driven hardware request. Providers may reuse an already-verified
    /// sequential decoder position.
    fn decode_d3d11_playback(
        &mut self,
        frame_index: usize,
    ) -> Result<Option<crate::bestsource::DisplayFrame<'_>>, MediaError> {
        self.decode_d3d11(frame_index)
    }

    /// D3D11VA display frames returning owned reference-counted planes (`#175`).
    fn decode_d3d11_owned(
        &mut self,
        _frame_index: usize,
    ) -> Result<Option<crate::bestsource::OwnedDisplayFrame>, MediaError> {
        Ok(None)
    }

    /// Clock-driven owned D3D11VA request (`#175`).
    fn decode_d3d11_playback_owned(
        &mut self,
        frame_index: usize,
    ) -> Result<Option<crate::bestsource::OwnedDisplayFrame>, MediaError> {
        self.decode_d3d11_owned(frame_index)
    }

    /// Updates internal decoder cache limits (`max_cache_bytes`, `max_decoders`).
    fn set_limits(&mut self, _max_cache_bytes: usize, _max_decoders: i32) {}

    /// `true` when frame numbers, timestamps and keyframes are exact (indexed). An
    /// approximate source has no keyframe list and estimates frame numbers from time.
    fn is_frame_exact(&self) -> bool {
        true
    }

    /// `true` when `frame_index` can be decoded frame-accurately right now (for progressive
    /// indexing, frames already covered by the partial index return `true`).
    fn is_frame_exact_at(&self, _frame_index: usize) -> bool {
        self.is_frame_exact()
    }

    /// Whether the most recent decode actually reached the exact requested frame.
    fn decoded_frame_exact(&self, frame: usize) -> bool {
        self.is_frame_exact_at(frame)
    }

    /// Decodes frame `frame_index` to RGBA8 (`width * height * 4`) in `out_rgba`, reusing its
    /// allocation. Returns the frame's presentation timestamp in milliseconds.
    fn decode_frame_into(
        &mut self,
        frame_index: usize,
        out_rgba: &mut Vec<u8>,
    ) -> Result<i64, MediaError>;

    /// Decodes frame `frame_index` to RGBA8, optionally applying CPU HDR LUT tone-mapping.
    fn decode_frame_with_options_into(
        &mut self,
        frame_index: usize,
        out_rgba: &mut Vec<u8>,
        _tone_map_hdr: bool,
    ) -> Result<i64, MediaError> {
        self.decode_frame_into(frame_index, out_rgba)
    }

    /// Next keyframe strictly after `current`.
    fn next_keyframe(&self, current: usize) -> Option<usize> {
        self.info().next_keyframe(current)
    }

    /// Previous keyframe strictly before `current`.
    fn prev_keyframe(&self, current: usize) -> Option<usize> {
        self.info().prev_keyframe(current)
    }
}

/// Stream-level downmix coefficients carried by `AV_FRAME_DATA_DOWNMIX_INFO` (e.g. E-AC3/AC3).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioDownmixInfo {
    /// Linear front-center mix level (`c`, e.g. `-4.5 dB` = `0.5946`).
    pub center_mix_level: f32,
    /// Linear surround mix level (`s`, e.g. `-6.0 dB` = `0.5`).
    pub surround_mix_level: f32,
    /// Linear LFE mix level (`0.0` when omitted).
    pub lfe_mix_level: f32,
}

impl AudioDownmixInfo {
    /// Converts raw `FFmpeg` `bs_audio_props` downmix fields into [`AudioDownmixInfo`], returning
    /// `None` when the stream provided no valid metadata.
    #[must_use]
    pub fn from_ffmpeg_props(has: bool, center: f64, surround: f64, lfe: f64) -> Option<Self> {
        if !has
            || !center.is_finite()
            || !surround.is_finite()
            || !lfe.is_finite()
            || !(0.0..=4.0).contains(&center)
            || !(0.0..=4.0).contains(&surround)
            || !(0.0..=4.0).contains(&lfe)
        {
            return None;
        }
        #[allow(clippy::cast_possible_truncation)]
        Some(Self {
            center_mix_level: center as f32,
            surround_mix_level: surround as f32,
            lfe_mix_level: lfe as f32,
        })
    }
}

/// Static audio track description.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioInfo {
    pub track: i32,
    pub sample_rate: u32,
    pub channels: u32,
    pub bits_per_sample: u32,
    pub bytes_per_sample: u32,
    pub is_float: bool,
    pub num_samples: u64,
    pub start_time_s: f64,
    /// `FFmpeg` native channel layout bitmask (`AVChannelLayout.u.mask`), or `0` if unknown.
    pub channel_layout: u64,
    /// Stream downmix metadata (`AV_FRAME_DATA_DOWNMIX_INFO`), when embedded by the codec.
    pub downmix_info: Option<AudioDownmixInfo>,
}

impl AudioInfo {
    /// Bytes of one interleaved sample frame (all channels).
    #[must_use]
    pub fn frame_bytes(&self) -> usize {
        self.channels as usize * self.bytes_per_sample as usize
    }

    /// Track duration in milliseconds.
    #[must_use]
    pub fn duration_ms(&self) -> f64 {
        if self.sample_rate == 0 {
            0.0
        } else {
            self.num_samples as f64 * 1000.0 / f64::from(self.sample_rate)
        }
    }
}

/// A sample-accurate audio source producing interleaved samples in the native format.
pub trait AudioProvider: Send {
    fn kind(&self) -> ProviderKind;
    fn audio_info(&self) -> &AudioInfo;
    /// Interleaved samples `[start, start + count)`; out-of-range parts are silence.
    fn samples_into(
        &mut self,
        start: u64,
        count: usize,
        out: &mut Vec<u8>,
    ) -> Result<(), MediaError>;
}

impl VideoProvider for FfmsVideo {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Ffms2
    }

    fn info(&self) -> &VideoInfo {
        FfmsVideo::info(self)
    }

    fn stream_metadata(&self) -> crate::VideoStreamMetadata {
        FfmsVideo::stream_metadata(self)
    }

    fn last_frame_props(&self) -> crate::VideoFrameProps {
        FfmsVideo::last_frame_props(self)
    }

    fn selected_track(&self) -> Option<i32> {
        FfmsVideo::selected_track(self)
    }

    fn decode_frame_into(
        &mut self,
        frame_index: usize,
        out_rgba: &mut Vec<u8>,
    ) -> Result<i64, MediaError> {
        FfmsVideo::decode_frame_into(self, frame_index, out_rgba)
    }
}

/// Opens `path` with the chosen backend (blocking: indexes unless a cached index exists).
/// [`ProviderKind::Quick`] opens without an index (approximate frame numbers).
pub fn open_video(
    kind: ProviderKind,
    path: &Path,
    opts: &BestSourceOptions,
    cancel: &AtomicBool,
    on_progress: impl FnMut(i64, i64),
) -> Result<Box<dyn VideoProvider>, MediaError> {
    if cancel.load(Ordering::Acquire) {
        return Err(MediaError::Cancelled);
    }
    Ok(match kind {
        ProviderKind::BestSource => Box::new(BestSourceProvider::open_with_progress(
            path,
            opts,
            cancel,
            on_progress,
        )?),
        ProviderKind::Ffms2 => Box::new(FfmsVideo::open_track_with_progress(
            path,
            opts.track,
            cancel,
            on_progress,
        )?),
        ProviderKind::Quick => Box::new(QuickVideo::open(path, opts.track, opts.threads)?),
    })
}

/// Decoder threads for background indexing: all cores but two, so the UI and playback keep
/// running smoothly (frame + slice threads are both bounded by this in `FFmpeg`).
#[must_use]
pub fn background_decode_threads() -> i32 {
    let n = std::thread::available_parallelism().map_or(4, std::num::NonZeroUsize::get);
    i32::try_from(n.saturating_sub(2).max(1)).unwrap_or(1)
}

/// What [`HybridVideo::poll_upgrade`] observed for the video track.
#[derive(Debug)]
pub enum UpgradeStatus {
    /// `BestSource` is still indexing the video track in the background.
    Pending,
    /// Just switched to `BestSource`; callers should re-read [`VideoProvider::info`].
    Switched,
    /// Already on `BestSource` (or never going to switch).
    Done,
    /// Background `BestSource` open or runtime decode failed; staying on the fallback path.
    Failed(MediaError),
}

/// What [`HybridVideo::poll_audio`] observed for the background audio index pass.
#[derive(Debug)]
pub enum AudioUpgradeStatus {
    /// Video or audio background indexing is still in progress.
    Pending,
    /// `BestSourceAudio` is indexed/loaded and available via [`HybridVideo::audio`].
    Ready,
    /// Source file contains no audio track (or audio indexing is disabled).
    NoAudio,
    /// Audio indexing failed (or video failed before audio started).
    Failed(MediaError),
}

/// Which provider serves frames while `BestSource` indexes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FastOpen {
    /// Plain libavformat/libavcodec, no index at all: first frame in ~0.1 s.
    #[default]
    Quick,
    /// `FFMS2` (indexes the container first: ~1 s for a 24-min episode).
    Ffms2,
}

/// Options for [`HybridVideo::open`].
#[derive(Clone)]
pub struct HybridOptions {
    pub fast: FastOpen,
    /// Options of the background `BestSource` video open (`threads` 0 = [`background_decode_threads`]).
    pub bestsource: BestSourceOptions,
    /// Audio stream index (`< 0` = n-th audio track, `-1` = first).
    pub audio_track: i32,
    /// Whether to index the audio track as part of opening the video (`true` by default).
    pub index_audio: bool,
    /// Persistent cache; when it already holds an index the exact path opens directly.
    pub store: Option<IndexStore>,
    /// Use a packet pass and streaming audio in the native editor.
    pub instant_open: bool,
    /// Shared native open cancellation token, including background passes.
    /// Foreground input timestamps shared with an isolated verifier.
    pub activity: Option<Arc<crate::verify_scheduler::VerifyActivity>>,
    pub cancel: Option<Arc<AtomicBool>>,
    /// Priority of the indexing thread.
    pub priority: ThreadPriority,
    /// Optional shared tap slot allowing the UI to attach a [`SceneFrameConsumer`] to the
    /// background verifier pass without blocking.
    pub scene_tap: Option<Arc<SceneTap>>,
    /// Whether D3D11VA hardware-accelerated decoding is enabled (`true` by default).
    pub hw_accel_d3d11va: bool,
}

impl std::fmt::Debug for HybridOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HybridOptions")
            .field("fast", &self.fast)
            .field("bestsource", &self.bestsource)
            .field("audio_track", &self.audio_track)
            .field("index_audio", &self.index_audio)
            .field("store", &self.store)
            .field("instant_open", &self.instant_open)
            .field("activity", &self.activity)
            .field("cancel", &self.cancel)
            .field("priority", &self.priority)
            .field("scene_tap", &self.scene_tap.is_some())
            .field("hw_accel_d3d11va", &self.hw_accel_d3d11va)
            .finish()
    }
}

impl Default for HybridOptions {
    fn default() -> Self {
        Self {
            fast: FastOpen::Quick,
            bestsource: BestSourceOptions::default(),
            audio_track: -1,
            index_audio: true,
            store: IndexStore::default_location(),
            instant_open: false,
            activity: None,
            cancel: None,
            priority: ThreadPriority::BelowNormal,
            scene_tap: None,
            hw_accel_d3d11va: true,
        }
    }
}

/// Which indexing pass is currently running in [`HybridVideo`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexPhase {
    Video,
    Audio,
}

/// Progress of the background exact index.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct IndexProgress {
    pub phase: IndexPhase,
    /// 0.0 ..= 1.0 (bytes demuxed / file size).
    pub fraction: f32,
    pub elapsed: Duration,
    /// Remaining time extrapolated from the rate so far (`None` until 2 % or 1 s in).
    pub eta: Option<Duration>,
}

struct PhaseProgress {
    cur: AtomicI64,
    total: AtomicI64,
    phase_started: Mutex<Instant>,
}

impl PhaseProgress {
    fn new() -> Self {
        Self {
            cur: AtomicI64::new(0),
            total: AtomicI64::new(0),
            phase_started: Mutex::new(Instant::now()),
        }
    }

    fn start(&self) {
        *self
            .phase_started
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Instant::now();
    }

    fn update(&self, cur: i64, total: i64) {
        if cur != i64::MAX {
            self.cur.store(cur, Ordering::Relaxed);
            self.total.store(total, Ordering::Relaxed);
        }
    }
}

struct Shared {
    audio: PhaseProgress,
    video: PhaseProgress,
}

/// Signals background index workers once frame 0 has decoded (or on upgrade wait/drop),
/// avoiding disk/CPU contention during first-frame presentation without stalling tests.
struct FirstFrameGate {
    done: Mutex<bool>,
    cv: Condvar,
}

impl FirstFrameGate {
    fn new() -> Self {
        Self {
            done: Mutex::new(false),
            cv: Condvar::new(),
        }
    }

    fn signal(&self) {
        let mut done = self.done.lock().unwrap_or_else(PoisonError::into_inner);
        if !*done {
            *done = true;
            self.cv.notify_all();
        }
    }

    fn wait_briefly(&self, max_wait: Duration, cancel: &AtomicBool) {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let mut done = self.done.lock().unwrap_or_else(PoisonError::into_inner);
        let deadline = Instant::now() + max_wait;
        while !*done && !cancel.load(Ordering::Relaxed) {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            let (guard, timeout) = self
                .cv
                .wait_timeout(done, rem)
                .unwrap_or_else(PoisonError::into_inner);
            done = guard;
            if timeout.timed_out() {
                break;
            }
        }
    }
}

enum AudioResult {
    Ready(BestSourceAudio),
    NoAudio,
    Failed(MediaError),
}

enum CachedOpen {
    Hit(Box<HybridVideo>),
    Miss(Option<BestSourceAudio>),
}

/// Instant open + progressive exact seeking + frame-exact switch:
///
/// 1. Frames come immediately from [`QuickVideo`] (or `FFMS2`) while `BestSource` indexes on
///    below-normal-priority workers.
/// 2. Frames already covered by the partial index are decoded frame-accurately right away via the
///    shared [`PartialIndex`]; unindexed frames seek approximately.
/// 3. Audio and video can overlap on a fast local volume. On other volumes audio is indexed first.
///    It lands in the persistent [`IndexStore`] and is picked up by [`Self::poll_audio`].
/// 4. Once both passes finish, [`Self::poll_upgrade`] swaps seamlessly to
///    [`BestSourceProvider`].
/// 5. Any `BestSource` / `QuickVideo` error falls back cleanly with a visible message.
pub struct HybridVideo {
    active: Box<dyn VideoProvider>,
    verified_timeline_matches: bool,
    verified_frame_numbers_match: bool,
    packet_pending: Option<Receiver<Result<PacketScan, MediaError>>>,
    activity: Arc<crate::verify_scheduler::VerifyActivity>,
    scene_tap: Arc<SceneTap>,
    video_pending: Option<Receiver<Result<BestSourceProvider, MediaError>>>,
    audio_pending: Option<Receiver<AudioResult>>,
    audio_indexing: Arc<AtomicBool>,
    audio: Option<BestSourceAudio>,
    audio_status: AudioState,
    worker: Option<JoinHandle<()>>,
    cancel: Arc<AtomicBool>,
    progress: Arc<Shared>,
    first_frame_gate: Arc<FirstFrameGate>,
    path: PathBuf,
    video_track: i32,
    partial: Option<PartialIndex>,
    limits: Option<(usize, i32)>,
    fallback_notice: Option<String>,
    runtime_fallback_error: Option<MediaError>,
    hw_accel_d3d11va: bool,
}

/// The scene tap for a new open: the caller's, else the activity's, else a fresh one; reset for
/// the new video.
fn scene_tap_for_open(opts: &HybridOptions) -> Arc<SceneTap> {
    let scene_tap = opts
        .scene_tap
        .clone()
        .or_else(|| opts.activity.as_ref().map(|a| Arc::clone(a.scene_tap())))
        .unwrap_or_else(|| Arc::new(SceneTap::new()));
    scene_tap.reset_for_new_video();
    scene_tap
}

enum AudioState {
    Pending,
    Ready,
    NoAudio,
    Failed(String),
}

const fn initial_audio_phase(
    has_cached_audio: bool,
    index_audio: bool,
) -> (AudioPhaseMode, AudioState) {
    if has_cached_audio {
        (AudioPhaseMode::SkipCached, AudioState::Ready)
    } else if index_audio {
        (AudioPhaseMode::IndexIfPresent, AudioState::Pending)
    } else {
        (AudioPhaseMode::Disabled, AudioState::NoAudio)
    }
}

impl HybridVideo {
    /// Opens `path`. `cancel` aborts the (blocking) fast open; the background index is cancelled
    /// by dropping the returned value. `on_progress` only reports the fast open (FFMS2 indexing).
    pub fn open(
        path: &Path,
        opts: &HybridOptions,
        cancel: &AtomicBool,
        on_progress: impl FnMut(i64, i64),
    ) -> Result<Self, MediaError> {
        if cancel.load(Ordering::Acquire) {
            return Err(MediaError::Cancelled);
        }
        let (bs_opts, audio_opts, existing_entries) = index_options(path, opts)?;
        let progress = Arc::new(Shared {
            audio: PhaseProgress::new(),
            video: PhaseProgress::new(),
        });
        let bg_cancel = opts
            .cancel
            .clone()
            .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        let scene_tap = scene_tap_for_open(opts);

        let cached_audio = match Self::try_open_cached_video(
            path,
            opts,
            &bs_opts,
            &audio_opts,
            &existing_entries,
            &progress,
            &bg_cancel,
            &scene_tap,
        )? {
            CachedOpen::Hit(hybrid) => return Ok(*hybrid),
            CachedOpen::Miss(audio) => audio,
        };

        let first_frame_gate = Arc::new(FirstFrameGate::new());
        let partial = PartialIndex::new()?;
        let quick_threads = bs_opts.threads.min(4);
        let (mut active, fallback_notice) = open_fast_provider(
            path,
            opts.fast,
            bs_opts.track,
            quick_threads,
            &partial,
            cancel,
            on_progress,
        )?;

        if opts.instant_open {
            active.enable_keyframe_preview()?;
        }
        scene_tap.mark_verifier_pending();
        let (packet_tx, packet_rx) = mpsc::channel();
        let track = active.selected_track().unwrap_or(bs_opts.track);
        let activity = opts
            .activity
            .clone()
            .unwrap_or_else(|| Arc::new(crate::verify_scheduler::VerifyActivity::default()));
        let (vtx, vrx) = mpsc::channel();
        let (atx, arx) = mpsc::channel();
        let audio_indexing = Arc::new(AtomicBool::new(cached_audio.is_none() && opts.index_audio));
        let (audio_mode, audio_status) =
            initial_audio_phase(cached_audio.is_some(), opts.index_audio);
        let worker = spawn_index_worker(WorkerArgs {
            path: path.to_path_buf(),
            bs_opts,
            audio_opts,
            audio_mode,
            packet: (opts.instant_open && track >= 0).then_some((track, packet_tx)),
            activity: Arc::clone(&activity),
            scene_tap: Arc::clone(&scene_tap),
            isolate: opts.instant_open && verify::available(),
            priority: opts.priority,
            store: opts.store.clone(),
            partial: Some(partial.clone()),
            bg_cancel: Arc::clone(&bg_cancel),
            progress: Arc::clone(&progress),
            first_frame_gate: Arc::clone(&first_frame_gate),
            audio_indexing: Arc::clone(&audio_indexing),
            vtx: Some(vtx),
            atx,
        })?;

        Ok(Self {
            active,
            verified_frame_numbers_match: true,
            verified_timeline_matches: false,
            packet_pending: opts.instant_open.then_some(packet_rx),
            activity,
            scene_tap,
            video_pending: Some(vrx),
            audio_pending: (cached_audio.is_none() && opts.index_audio).then_some(arx),
            audio_indexing,
            audio_status,
            audio: cached_audio,
            worker: Some(worker),
            cancel: bg_cancel,
            progress,
            first_frame_gate,
            path: path.to_path_buf(),
            video_track: opts.bestsource.track,
            partial: Some(partial),
            limits: None,
            fallback_notice,
            runtime_fallback_error: None,
            hw_accel_d3d11va: opts.hw_accel_d3d11va,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn try_open_cached_video(
        path: &Path,
        opts: &HybridOptions,
        bs_opts: &BestSourceOptions,
        audio_opts: &BestSourceOptions,
        existing_entries: &[PathBuf],
        progress: &Arc<Shared>,
        bg_cancel: &Arc<AtomicBool>,
        scene_tap: &Arc<SceneTap>,
    ) -> Result<CachedOpen, MediaError> {
        if opts.store.is_none() || existing_entries.is_empty() {
            return Ok(CachedOpen::Miss(None));
        }
        // Open only the cached video index on the critical path; audio opens asynchronously
        // via `finish_with_cached_video` so cached audio loading never stalls the first frame.
        if let Ok(mut bs) = BestSourceProvider::open_cached_only(path, bs_opts) {
            bs.share_cancel(Arc::clone(bg_cancel));
            // Audio cache attach runs on the worker thread and calls `store.touch(&args.path)`.
            // Only spawn a lightweight mtime touch when audio indexing is disabled so cached open
            // avoids synchronous disk metadata writes on the critical path.
            if !opts.index_audio {
                let entries = existing_entries.to_vec();
                let _ = std::thread::Builder::new()
                    .name("index-touch".into())
                    .spawn(move || {
                        let _ = IndexStore::touch_paths(&entries);
                    });
            }
            scene_tap.mark_verifier_unavailable();
            let hybrid = Self::finish_with_cached_video(
                path,
                opts,
                bs,
                audio_opts,
                None,
                Arc::clone(progress),
                Arc::clone(bg_cancel),
                Arc::clone(scene_tap),
            )?;
            return Ok(CachedOpen::Hit(Box::new(hybrid)));
        }
        let cached_audio = if !opts.instant_open || opts.index_audio {
            if opts.instant_open && verify::available() {
                // An isolated verifier can replace a bad video index under its writer
                // lock. Deleting the cache here could remove a concurrent publication.
                BestSourceAudio::open_cached_only(path, audio_opts).ok()
            } else {
                salvage_cached_audio(path, opts.index_audio, audio_opts)
            }
        } else {
            None
        };
        Ok(CachedOpen::Miss(cached_audio))
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_with_cached_video(
        path: &Path,
        opts: &HybridOptions,
        bs: BestSourceProvider,
        audio_opts: &BestSourceOptions,
        preopened_audio: Option<BestSourceAudio>,
        progress: Arc<Shared>,
        bg_cancel: Arc<AtomicBool>,
        scene_tap: Arc<SceneTap>,
    ) -> Result<Self, MediaError> {
        let mut audio = None;
        let mut audio_pending = None;
        let mut worker = None;
        let mut audio_status = AudioState::NoAudio;
        let audio_indexing = Arc::new(AtomicBool::new(false));
        let first_frame_gate = Arc::new(FirstFrameGate::new());

        if opts.index_audio {
            if let Some(aud) = preopened_audio {
                audio = Some(aud);
                audio_status = AudioState::Ready;
            } else {
                // Attach cached audio (or fall back to indexing if absent) in the background so
                // opening cached video never blocks the first frame or falsely reports indexing
                // when only cached audio needs attaching.
                let (atx, arx) = mpsc::channel();
                worker = Some(spawn_index_worker(WorkerArgs {
                    path: path.to_path_buf(),
                    bs_opts: opts.bestsource.clone(),
                    audio_opts: audio_opts.clone(),
                    audio_mode: AudioPhaseMode::AttachCachedThenIndex,
                    packet: None,
                    activity: Arc::new(crate::verify_scheduler::VerifyActivity::default()),
                    scene_tap: Arc::clone(&scene_tap),
                    isolate: false,
                    priority: opts.priority,
                    store: opts.store.clone(),
                    partial: None,
                    bg_cancel: Arc::clone(&bg_cancel),
                    progress: Arc::clone(&progress),
                    first_frame_gate: Arc::clone(&first_frame_gate),
                    audio_indexing: Arc::clone(&audio_indexing),
                    vtx: None,
                    atx,
                })?);
                audio_pending = Some(arx);
                audio_status = AudioState::Pending;
            }
        }

        Ok(Self {
            active: Box::new(bs),
            verified_frame_numbers_match: true,
            verified_timeline_matches: false,
            packet_pending: None,
            activity: Arc::new(crate::verify_scheduler::VerifyActivity::default()),
            scene_tap,
            video_pending: None,
            audio_pending,
            audio_indexing,
            audio,
            audio_status,
            worker,
            cancel: bg_cancel,
            progress,
            first_frame_gate,
            path: path.to_path_buf(),
            video_track: opts.bestsource.track,
            partial: None,
            limits: None,
            fallback_notice: None,
            runtime_fallback_error: None,
            hw_accel_d3d11va: opts.hw_accel_d3d11va,
        })
    }

    /// Whether D3D11VA hardware-accelerated decoding is enabled on this provider.
    #[must_use]
    pub const fn hw_accel_d3d11va(&self) -> bool {
        self.hw_accel_d3d11va
    }

    /// Attaches a [`SceneFrameConsumer`] to piggy-back on the background index verifier's
    /// sequential decode pass. Returns `false` when the verifier is not running (cached index)
    /// or has already progressed past frame 0.
    #[must_use]
    pub fn attach_scene_consumer(&self, consumer: Box<dyn SceneFrameConsumer>) -> bool {
        if !self.is_indexing_video() {
            return false;
        }
        self.scene_tap.attach(consumer)
    }

    /// Poll the packet-only pass. Risky streams retain the quick preview until verified.
    pub fn poll_packet_map(&mut self) -> Result<bool, MediaError> {
        let Some(rx) = &self.packet_pending else {
            return Ok(false);
        };
        let scan = match rx.try_recv() {
            Ok(result) => {
                self.packet_pending = None;
                result?
            }
            Err(TryRecvError::Empty) => return Ok(false),
            // No quick video stream was available when the FFMS2 fallback opened.
            Err(TryRecvError::Disconnected) => {
                self.packet_pending = None;
                return Ok(false);
            }
        };
        let mut packets = scan.packets;
        if packets.is_empty() {
            return Err(MediaError::BestSource(
                "packet scan returned no video frames".to_owned(),
            ));
        }
        if !scan.trusted || packets.iter().any(|packet| packet.pts == i64::MIN) {
            return Ok(false);
        }
        packets.sort_unstable_by_key(|p| (p.pts, p.dts, p.position));
        if packets.windows(2).any(|pair| pair[0].pts == pair[1].pts) {
            return Ok(false);
        }
        let pts: Vec<_> = packets.iter().map(|p| p.pts).collect();
        let (num, den) = scan.time_base;
        if num <= 0 || den <= 0 {
            return Err(MediaError::InvalidMetadata);
        }
        let map = keyframes::FrameTimeMap {
            pts_ns: pts
                .iter()
                .map(|&t| crate::timestamp_ns(t, num, den))
                .collect(),
            keyframes: packets
                .iter()
                .enumerate()
                .filter_map(|(i, p)| p.key.then_some(i))
                .collect(),
            duration_ns: scan.duration_ns,
        };
        self.active.apply_packet_map(map, &pts, scan.time_base)
    }

    /// Whether verification kept the packet-derived frame numbers.
    #[must_use]
    pub fn verified_frame_numbers_match(&self) -> bool {
        self.verified_frame_numbers_match
    }

    /// Whether verification left the packet-derived timeline unchanged.
    #[must_use]
    pub fn verified_timeline_matches(&self) -> bool {
        self.verified_timeline_matches
    }

    /// Reports foreground interaction to the verification scheduler.
    pub fn note_activity(&self) {
        self.activity.note();
    }

    /// Whether background indexing (video or uncached audio) is still running.
    ///
    /// Background attachment of an already-cached audio index does not count as indexing.
    #[must_use]
    pub fn is_indexing(&self) -> bool {
        self.video_pending.is_some() || self.audio_indexing.load(Ordering::Acquire)
    }

    /// Whether background audio attachment/indexing is still in flight (including cached audio).
    #[must_use]
    pub fn has_pending_audio(&self) -> bool {
        self.audio_pending.is_some()
    }

    /// Whether the video track specifically is still being indexed.
    #[must_use]
    pub fn is_indexing_video(&self) -> bool {
        self.video_pending.is_some()
    }

    /// Number of video frames indexed so far (full frame count once exact).
    #[must_use]
    pub fn indexed_frames(&self) -> usize {
        if self.active.is_frame_exact() {
            self.active.info().num_frames
        } else {
            self.partial.as_ref().map_or(0, PartialIndex::len)
        }
    }

    /// Speculative RGBA8 decode for a single exact temporal neighbour. Never switch
    /// providers on failure: the foreground request owns retries, errors and fallback.
    pub fn try_decode_sdr_lookahead(&mut self, frame: usize, rgba: &mut Vec<u8>) -> Option<i64> {
        if !self.active.is_frame_exact_at(frame) || frame >= self.active.info().num_frames {
            return None;
        }
        let pts = self
            .active
            .decode_frame_with_options_into(frame, rgba, true)
            .ok()?;
        self.active.decoded_frame_exact(frame).then_some(pts)
    }

    /// Non-empty fallback notice if a fast/runtime provider fell back (consumes once read).
    pub fn take_fallback_notice(&mut self) -> Option<String> {
        self.fallback_notice.take()
    }

    /// Progress + ETA of the current background index pass (`None` when not indexing).
    #[must_use]
    pub fn index_progress(&self) -> Option<IndexProgress> {
        if !self.is_indexing() {
            return None;
        }
        let (phase, progress) = if self.audio_pending.is_some()
            && self.audio_indexing.load(Ordering::Acquire)
            && matches!(self.audio_status, AudioState::Pending)
        {
            (IndexPhase::Audio, &self.progress.audio)
        } else {
            (IndexPhase::Video, &self.progress.video)
        };
        let cur = progress.cur.load(Ordering::Relaxed);
        let tot = progress.total.load(Ordering::Relaxed);
        let fraction = if tot > 0 {
            (cur as f64 / tot as f64).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let elapsed = progress
            .phase_started
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .elapsed();
        let eta = (fraction >= 0.02 && elapsed >= Duration::from_secs(1))
            .then(|| elapsed.mul_f64((1.0 - fraction) / fraction));
        #[allow(clippy::cast_possible_truncation)]
        let fraction = fraction as f32;
        Some(IndexProgress {
            phase,
            fraction,
            elapsed,
            eta,
        })
    }

    /// Non-blocking: switches to `BestSource` when the worker publishes the exact video index.
    pub fn poll_upgrade(&mut self) -> UpgradeStatus {
        if let Some(err) = self.runtime_fallback_error.take() {
            return UpgradeStatus::Failed(err);
        }
        let Some(rx) = &self.video_pending else {
            return UpgradeStatus::Done;
        };
        let status = match rx.try_recv() {
            Err(TryRecvError::Empty) => return UpgradeStatus::Pending,
            Err(TryRecvError::Disconnected) => {
                self.video_pending = None;
                self.join_worker_if_idle();
                return UpgradeStatus::Failed(MediaError::BestSource(
                    "indexing thread died".to_owned(),
                ));
            }
            Ok(Ok(mut bs)) => {
                bs.share_cancel(Arc::clone(&self.cancel));
                if let (Some(packet), Some(verified)) = (self.active.time_map(), bs.time_map()) {
                    self.verified_timeline_matches = packet.agrees_with(verified);
                    self.verified_frame_numbers_match = packet.pts_ns == verified.pts_ns;
                }
                if let Some((max_cache, max_dec)) = self.limits {
                    bs.set_limits(max_cache, max_dec);
                }
                self.active = Box::new(bs);
                self.partial = None;
                UpgradeStatus::Switched
            }
            Ok(Err(e)) => {
                // The audio index is independent and can still be used.
                self.video_pending = None;
                self.join_worker_if_idle();
                return UpgradeStatus::Failed(e);
            }
        };
        self.video_pending = None;
        self.join_worker_if_idle();
        status
    }

    /// Non-blocking: polls the background audio index pass.
    pub fn poll_audio(&mut self) -> AudioUpgradeStatus {
        if let Some(rx) = &self.audio_pending {
            match rx.try_recv() {
                Err(TryRecvError::Empty) => return AudioUpgradeStatus::Pending,
                Err(TryRecvError::Disconnected) => {
                    self.audio_pending = None;
                    self.audio_indexing.store(false, Ordering::Release);
                    self.audio_status = AudioState::Failed("audio indexing thread died".to_owned());
                    self.join_worker_if_idle();
                    return AudioUpgradeStatus::Failed(MediaError::BestSource(
                        "audio indexing thread died".to_owned(),
                    ));
                }
                Ok(AudioResult::Ready(aud)) => {
                    self.audio = Some(aud);
                    self.audio_status = AudioState::Ready;
                    self.audio_pending = None;
                    self.audio_indexing.store(false, Ordering::Release);
                    self.join_worker_if_idle();
                    return AudioUpgradeStatus::Ready;
                }
                Ok(AudioResult::NoAudio) => {
                    self.audio_status = AudioState::NoAudio;
                    self.audio_pending = None;
                    self.audio_indexing.store(false, Ordering::Release);
                    self.join_worker_if_idle();
                    return AudioUpgradeStatus::NoAudio;
                }
                Ok(AudioResult::Failed(e)) => {
                    let msg = e.to_string();
                    self.audio_status = AudioState::Failed(msg);
                    self.audio_pending = None;
                    self.audio_indexing.store(false, Ordering::Release);
                    self.join_worker_if_idle();
                    return AudioUpgradeStatus::Failed(e);
                }
            }
        }
        match &self.audio_status {
            AudioState::Pending => AudioUpgradeStatus::Pending,
            AudioState::Ready => AudioUpgradeStatus::Ready,
            AudioState::NoAudio => AudioUpgradeStatus::NoAudio,
            AudioState::Failed(msg) => {
                AudioUpgradeStatus::Failed(MediaError::BestSource(msg.clone()))
            }
        }
    }

    /// Blocks until the background worker (video + audio) finishes, then updates both states.
    pub fn wait_upgrade(&mut self) -> UpgradeStatus {
        self.first_frame_gate.signal();
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
        let status = self.poll_upgrade();
        let _ = self.poll_audio();
        status
    }

    /// Borrow the exact `BestSourceAudio` provider once audio indexing has completed.
    #[must_use]
    pub fn audio(&self) -> Option<&BestSourceAudio> {
        self.audio.as_ref()
    }

    /// Take ownership of the exact `BestSourceAudio` provider once audio indexing has completed.
    pub fn take_audio(&mut self) -> Option<BestSourceAudio> {
        self.audio.take()
    }

    fn join_worker_if_idle(&mut self) {
        if self.video_pending.is_none()
            && self.audio_pending.is_none()
            && let Some(w) = self.worker.take()
        {
            let _ = w.join();
        }
    }

    fn try_accept_fallback(
        &mut self,
        mut candidate: Box<dyn VideoProvider>,
        msg: String,
        frame_index: usize,
        out_rgba: &mut Vec<u8>,
        tone_map_hdr: bool,
    ) -> Option<i64> {
        let cur = self.active.info();
        let info = candidate.info();
        if (info.width, info.height) != (cur.width, cur.height) {
            return None;
        }
        let pts = candidate
            .decode_frame_with_options_into(frame_index, out_rgba, tone_map_hdr)
            .ok()?;
        if let Some((max_cache, max_dec)) = self.limits {
            candidate.set_limits(max_cache, max_dec);
        }
        let (timeline_matches, frame_numbers_match) = if let (Some(prev_map), Some(next_map)) =
            (self.active.time_map(), candidate.time_map())
        {
            (
                prev_map.agrees_with(next_map),
                prev_map.pts_ns == next_map.pts_ns,
            )
        } else {
            let next_info = candidate.info();
            let exact_same = self.active.is_frame_exact()
                && candidate.is_frame_exact()
                && cur.num_frames == next_info.num_frames
                && cur.frame_pts_ms == next_info.frame_pts_ms;
            (exact_same, exact_same)
        };
        self.verified_timeline_matches = timeline_matches;
        self.verified_frame_numbers_match = frame_numbers_match;
        self.active = candidate;
        self.partial = None;
        self.fallback_notice = Some(msg);
        Some(pts)
    }

    fn fallback_after_decode_error(
        &mut self,
        frame_index: usize,
        out_rgba: &mut Vec<u8>,
        tone_map_hdr: bool,
        err: MediaError,
    ) -> Result<i64, MediaError> {
        if self.cancel.load(Ordering::Acquire) {
            return Err(MediaError::Cancelled);
        }
        let target_track = self.active.selected_track().unwrap_or(self.video_track);

        match self.active.kind() {
            ProviderKind::BestSource => {
                match FfmsVideo::open_track_with_progress(
                    &self.path,
                    target_track,
                    self.cancel.as_ref(),
                    |_, _| {},
                ) {
                    Ok(ff) => {
                        let msg = format!("BestSource decode failed ({err}); fell back to FFMS2.");
                        if let Some(pts) = self.try_accept_fallback(
                            Box::new(ff),
                            msg,
                            frame_index,
                            out_rgba,
                            tone_map_hdr,
                        ) {
                            self.runtime_fallback_error = Some(err);
                            return Ok(pts);
                        }
                        if self.cancel.load(Ordering::Acquire) {
                            return Err(MediaError::Cancelled);
                        }
                    }
                    Err(MediaError::Cancelled) => return Err(MediaError::Cancelled),
                    Err(_) => {}
                }
                if self.cancel.load(Ordering::Acquire) {
                    return Err(MediaError::Cancelled);
                }
                if let Ok(q) = QuickVideo::open(&self.path, target_track, 4) {
                    let msg =
                        format!("BestSource decode failed ({err}); fell back to quick decoder.");
                    if let Some(pts) = self.try_accept_fallback(
                        Box::new(q),
                        msg,
                        frame_index,
                        out_rgba,
                        tone_map_hdr,
                    ) {
                        self.runtime_fallback_error = Some(err);
                        return Ok(pts);
                    }
                    if self.cancel.load(Ordering::Acquire) {
                        return Err(MediaError::Cancelled);
                    }
                }
            }
            ProviderKind::Quick => {
                match FfmsVideo::open_track_with_progress(
                    &self.path,
                    target_track,
                    self.cancel.as_ref(),
                    |_, _| {},
                ) {
                    Ok(ff) => {
                        let msg = format!("Quick decode failed ({err}); fell back to FFMS2.");
                        if let Some(pts) = self.try_accept_fallback(
                            Box::new(ff),
                            msg,
                            frame_index,
                            out_rgba,
                            tone_map_hdr,
                        ) {
                            self.runtime_fallback_error = Some(err);
                            return Ok(pts);
                        }
                        if self.cancel.load(Ordering::Acquire) {
                            return Err(MediaError::Cancelled);
                        }
                    }
                    Err(MediaError::Cancelled) => return Err(MediaError::Cancelled),
                    Err(_) => {}
                }
            }
            ProviderKind::Ffms2 => {}
        }

        if self.cancel.load(Ordering::Acquire) {
            return Err(MediaError::Cancelled);
        }
        Err(err)
    }
}

/// The video index is missing or stale. A finished audio index (audio is indexed first) is kept
/// and reused; do not delete sibling cached `.bsindex` files when video fails to open from cache.
fn salvage_cached_audio(
    path: &Path,
    index_audio: bool,
    audio_opts: &BestSourceOptions,
) -> Option<BestSourceAudio> {
    if index_audio {
        BestSourceAudio::open_cached_only(path, audio_opts).ok()
    } else {
        None
    }
}

fn open_fast_provider(
    path: &Path,
    fast: FastOpen,
    track: i32,
    quick_threads: i32,
    partial: &PartialIndex,
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(i64, i64),
) -> Result<(Box<dyn VideoProvider>, Option<String>), MediaError> {
    if cancel.load(Ordering::Acquire) {
        return Err(MediaError::Cancelled);
    }
    let resolved_ffms_track = if track >= 0 {
        crate::list_video_tracks(path)
            .ok()
            .and_then(|tracks| tracks.into_iter().find(|t| t.stream_index == track))
            .map_or(-1, |t| t.stream_index)
    } else {
        track
    };
    if cancel.load(Ordering::Acquire) {
        return Err(MediaError::Cancelled);
    }
    match fast {
        FastOpen::Quick => {
            match QuickVideo::open_with_partial(path, track, quick_threads, Some(partial.clone())) {
                Ok(q) => Ok((Box::new(q), None)),
                Err(quick_err) => {
                    if cancel.load(Ordering::Acquire) {
                        return Err(MediaError::Cancelled);
                    }
                    let ff = match FfmsVideo::open_track_with_progress(
                        path,
                        resolved_ffms_track,
                        cancel,
                        &mut on_progress,
                    ) {
                        Ok(ff) => ff,
                        Err(MediaError::Cancelled) => return Err(MediaError::Cancelled),
                        Err(ff_err) => {
                            return Err(MediaError::BestSource(format!(
                                "{quick_err}; FFMS2 fallback failed: {ff_err}"
                            )));
                        }
                    };
                    Ok((
                        Box::new(ff),
                        Some(format!(
                            "Quick decoder unavailable ({quick_err}); using FFMS2."
                        )),
                    ))
                }
            }
        }
        FastOpen::Ffms2 => {
            match FfmsVideo::open_track_with_progress(
                path,
                resolved_ffms_track,
                cancel,
                &mut on_progress,
            ) {
                Ok(ff) => Ok((Box::new(ff), None)),
                Err(ff_err) => {
                    if matches!(ff_err, MediaError::Cancelled) || cancel.load(Ordering::Acquire) {
                        return Err(MediaError::Cancelled);
                    }
                    let q = match QuickVideo::open_with_partial(
                        path,
                        track,
                        quick_threads,
                        Some(partial.clone()),
                    ) {
                        Ok(q) => q,
                        Err(quick_err) => {
                            return Err(MediaError::Ffms(format!(
                                "{ff_err}; quick fallback failed: {quick_err}"
                            )));
                        }
                    };
                    Ok((
                        Box::new(q),
                        Some(format!(
                            "FFMS2 unavailable ({ff_err}); using quick decoder."
                        )),
                    ))
                }
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AudioPhaseMode {
    Disabled,
    SkipCached,
    IndexIfPresent,
    AttachCachedThenIndex,
}

struct WorkerArgs {
    path: PathBuf,
    bs_opts: BestSourceOptions,
    audio_opts: BestSourceOptions,
    audio_mode: AudioPhaseMode,
    packet: Option<(i32, mpsc::Sender<Result<PacketScan, MediaError>>)>,
    activity: Arc<crate::verify_scheduler::VerifyActivity>,
    scene_tap: Arc<SceneTap>,
    isolate: bool,
    priority: ThreadPriority,
    store: Option<IndexStore>,
    partial: Option<PartialIndex>,
    bg_cancel: Arc<AtomicBool>,
    progress: Arc<Shared>,
    first_frame_gate: Arc<FirstFrameGate>,
    audio_indexing: Arc<AtomicBool>,
    vtx: Option<mpsc::Sender<Result<BestSourceProvider, MediaError>>>,
    atx: mpsc::Sender<AudioResult>,
}

fn run_audio_phase(args: &WorkerArgs) {
    if args.audio_mode == AudioPhaseMode::SkipCached {
        args.audio_indexing.store(false, Ordering::Release);
        return;
    }
    if args.audio_mode == AudioPhaseMode::Disabled || args.bg_cancel.load(Ordering::Relaxed) {
        args.audio_indexing.store(false, Ordering::Release);
        let _ = args.atx.send(AudioResult::NoAudio);
        return;
    }
    if args.audio_mode == AudioPhaseMode::AttachCachedThenIndex
        && let Ok(aud) = BestSourceAudio::open_cached_only(&args.path, &args.audio_opts)
    {
        if let Some(store) = &args.store {
            let _ = store.touch(&args.path);
        }
        let _ = args.atx.send(AudioResult::Ready(aud));
        return;
    }
    match track_types(&args.path) {
        Ok(types) if !types.contains(&bestsource_sys::AVMEDIA_TYPE_AUDIO) => {
            args.audio_indexing.store(false, Ordering::Release);
            let _ = args.atx.send(AudioResult::NoAudio);
        }
        Ok(_) => {
            args.audio_indexing.store(true, Ordering::Release);
            args.progress.audio.start();
            let audio_res = (|| {
                let _writer = if let crate::IndexCache::File(prefix) = &args.audio_opts.cache {
                    Some(verify::wait_for_cache_writer(
                        prefix,
                        "audio",
                        &args.bg_cancel,
                    )?)
                } else {
                    None
                };
                BestSourceAudio::open_with_progress(
                    &args.path,
                    &args.audio_opts,
                    &args.bg_cancel,
                    |cur, tot| args.progress.audio.update(cur, tot),
                )
            })();
            args.audio_indexing.store(false, Ordering::Release);
            match audio_res {
                Ok(aud) => {
                    if let Some(store) = &args.store {
                        let _ = store.touch(&args.path);
                        let _ = store.enforce_limit_preserving(Some(&args.path));
                    }
                    let _ = args.atx.send(AudioResult::Ready(aud));
                }
                Err(e) => {
                    let _ = args.atx.send(AudioResult::Failed(e));
                }
            }
        }
        Err(e) => {
            args.audio_indexing.store(false, Ordering::Release);
            let _ = args.atx.send(AudioResult::Failed(e));
        }
    }
}

fn run_video_phase(args: &WorkerArgs) -> Option<Result<BestSourceProvider, MediaError>> {
    if args.vtx.is_none() || args.bg_cancel.load(Ordering::Relaxed) {
        return None;
    }
    args.progress.video.start();
    let on_progress = |cur, tot| args.progress.video.update(cur, tot);
    let scene = args.scene_tap.take_for_verifier();
    let res = if args.isolate {
        verify::build(
            &args.path,
            &args.bs_opts,
            args.partial
                .as_ref()
                .map(|partial| (partial, &args.audio_opts)),
            scene,
            &args.bg_cancel,
            &args.activity,
            || false,
            on_progress,
        )
    } else if let Some(consumer) = scene
        && let Ok(mut queue) = NonBlockingSceneQueue::spawn(consumer)
    {
        let out = BestSourceProvider::open_with_partial_progress_and_scene(
            &args.path,
            &args.bs_opts,
            args.partial.as_ref(),
            &args.bg_cancel,
            on_progress,
            |frame_idx, plane, w, h| queue.push_downscaled_y8(frame_idx, plane, w, h),
        );
        queue.finish(out.is_err());
        out
    } else {
        BestSourceProvider::open_with_partial_and_progress(
            &args.path,
            &args.bs_opts,
            args.partial.as_ref(),
            &args.bg_cancel,
            on_progress,
        )
    };
    if res.is_ok()
        && let Some(store) = &args.store
    {
        let _ = store.touch(&args.path);
        let _ = store.enforce_limit_preserving(Some(&args.path));
    }
    Some(res)
}

fn set_index_priority(priority: ThreadPriority) {
    let _ = set_current_thread_priority(priority);
    // Older Windows versions can decline the QoS request. Use normal scheduling with
    // the requested thread priority in that case.
    let _ = set_current_thread_eco_qos(true);
}

fn spawn_index_worker(args: WorkerArgs) -> Result<JoinHandle<()>, MediaError> {
    std::thread::Builder::new()
        .name("bestsource-index".to_owned())
        .spawn(move || {
            set_index_priority(args.priority);
            args.first_frame_gate
                .wait_briefly(Duration::from_millis(40), &args.bg_cancel);
            if args.bg_cancel.load(Ordering::Relaxed) {
                return;
            }
            if let Some(store) = &args.store
                && let Err(e) = store.ensure_dir_and_sweep()
            {
                let msg = format!("index cache: {e}");
                args.audio_indexing.store(false, Ordering::Release);
                let _ = args
                    .atx
                    .send(AudioResult::Failed(MediaError::BestSource(msg.clone())));
                if let Some(tx) = &args.vtx {
                    let _ = tx.send(Err(MediaError::BestSource(msg)));
                }
                return;
            }
            if let Some((track, tx)) = &args.packet {
                let result = scan_packets(&args.path, *track, &args.bg_cancel);
                let _ = tx.send(result);
            }
            let overlap = matches!(
                args.audio_mode,
                AudioPhaseMode::IndexIfPresent | AudioPhaseMode::AttachCachedThenIndex
            ) && args.vtx.is_some()
                && std::thread::available_parallelism().is_ok_and(|n| n.get() >= 8)
                && has_no_seek_penalty(&args.path);
            let video = if overlap {
                std::thread::scope(|scope| {
                    let audio = std::thread::Builder::new()
                        .name("bestsource-audio-index".to_owned())
                        .spawn_scoped(scope, || {
                            set_index_priority(args.priority);
                            run_audio_phase(&args);
                        });
                    // If Windows can't start a second worker, the existing worker does both.
                    if audio.is_err() {
                        run_audio_phase(&args);
                    }
                    run_video_phase(&args)
                })
            } else {
                run_audio_phase(&args);
                run_video_phase(&args)
            };
            if let (Some(tx), Some(result)) = (&args.vtx, video) {
                // Audio readiness reaches playback before the exact-video upgrade on either
                // schedule. Progressive seeks can use the partial video index throughout.
                let _ = tx.send(result);
            }
        })
        .map_err(|e| MediaError::BestSource(e.to_string()))
}

impl Drop for HybridVideo {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.first_frame_gate.signal();
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

impl VideoProvider for HybridVideo {
    fn decoded_frame_exact(&self, frame: usize) -> bool {
        self.active.decoded_frame_exact(frame)
    }
    fn presentation_ns(&self, frame: usize) -> Option<i64> {
        self.active.presentation_ns(frame)
    }
    fn selected_track(&self) -> Option<i32> {
        self.active.selected_track()
    }
    fn time_map(&self) -> Option<&keyframes::FrameTimeMap> {
        self.active.time_map()
    }
    fn decode_d3d11(
        &mut self,
        frame_index: usize,
    ) -> Result<Option<crate::bestsource::DisplayFrame<'_>>, MediaError> {
        if !self.hw_accel_d3d11va {
            return Err(MediaError::BestSource(
                "D3D11VA hardware acceleration is disabled".to_owned(),
            ));
        }
        let res = self.active.decode_d3d11(frame_index);
        if matches!(res, Ok(Some(_))) {
            self.first_frame_gate.signal();
        }
        res
    }

    fn decode_d3d11_playback(
        &mut self,
        frame_index: usize,
    ) -> Result<Option<crate::bestsource::DisplayFrame<'_>>, MediaError> {
        if !self.hw_accel_d3d11va {
            return Err(MediaError::BestSource(
                "D3D11VA hardware acceleration is disabled".to_owned(),
            ));
        }
        let res = self.active.decode_d3d11_playback(frame_index);
        if matches!(res, Ok(Some(_))) {
            self.first_frame_gate.signal();
        }
        res
    }

    fn decode_d3d11_owned(
        &mut self,
        frame_index: usize,
    ) -> Result<Option<crate::bestsource::OwnedDisplayFrame>, MediaError> {
        if !self.hw_accel_d3d11va {
            return Err(MediaError::BestSource(
                "D3D11VA hardware acceleration is disabled".to_owned(),
            ));
        }
        let res = self.active.decode_d3d11_owned(frame_index);
        if matches!(res, Ok(Some(_))) {
            self.first_frame_gate.signal();
        }
        res
    }

    fn decode_d3d11_playback_owned(
        &mut self,
        frame_index: usize,
    ) -> Result<Option<crate::bestsource::OwnedDisplayFrame>, MediaError> {
        if !self.hw_accel_d3d11va {
            return Err(MediaError::BestSource(
                "D3D11VA hardware acceleration is disabled".to_owned(),
            ));
        }
        let res = self.active.decode_d3d11_playback_owned(frame_index);
        if matches!(res, Ok(Some(_))) {
            self.first_frame_gate.signal();
        }
        res
    }

    fn set_limits(&mut self, max_cache_bytes: usize, max_decoders: i32) {
        self.limits = Some((max_cache_bytes, max_decoders));
        self.active.set_limits(max_cache_bytes, max_decoders);
    }

    fn kind(&self) -> ProviderKind {
        self.active.kind()
    }

    fn is_frame_exact(&self) -> bool {
        self.active.is_frame_exact()
    }

    fn is_frame_exact_at(&self, frame_index: usize) -> bool {
        self.active.is_frame_exact_at(frame_index)
    }

    fn info(&self) -> &VideoInfo {
        self.active.info()
    }

    fn stream_metadata(&self) -> crate::VideoStreamMetadata {
        self.active.stream_metadata()
    }

    fn last_frame_props(&self) -> crate::VideoFrameProps {
        self.active.last_frame_props()
    }

    fn decode_frame_with_options_into(
        &mut self,
        frame_index: usize,
        out_rgba: &mut Vec<u8>,
        tone_map_hdr: bool,
    ) -> Result<i64, MediaError> {
        let res =
            match self
                .active
                .decode_frame_with_options_into(frame_index, out_rgba, tone_map_hdr)
            {
                Ok(pts) => Ok(pts),
                Err(err @ (MediaError::Cancelled | MediaError::FrameOutOfRange { .. })) => Err(err),
                Err(err) => {
                    self.fallback_after_decode_error(frame_index, out_rgba, tone_map_hdr, err)
                }
            };
        self.first_frame_gate.signal();
        res
    }

    fn decode_frame_into(
        &mut self,
        frame_index: usize,
        out_rgba: &mut Vec<u8>,
    ) -> Result<i64, MediaError> {
        self.decode_frame_with_options_into(frame_index, out_rgba, false)
    }

    fn next_keyframe(&self, current: usize) -> Option<usize> {
        self.active.next_keyframe(current)
    }

    fn prev_keyframe(&self, current: usize) -> Option<usize> {
        self.active.prev_keyframe(current)
    }
}

fn index_options(
    path: &Path,
    opts: &HybridOptions,
) -> Result<(BestSourceOptions, BestSourceOptions, Vec<PathBuf>), MediaError> {
    let mut bs_opts = opts.bestsource.clone();
    let mut existing_entries = Vec::new();
    if let Some(store) = &opts.store {
        let (cache, entries) = store
            .cache_and_entries_for_open(path)
            .map_err(|e| MediaError::BestSource(format!("index cache: {e}")))?;
        bs_opts.cache = cache;
        existing_entries = entries;
    }
    if bs_opts.threads <= 0 {
        bs_opts.threads = background_decode_threads();
    }
    let audio_opts = BestSourceOptions {
        track: opts.audio_track,
        threads: bs_opts.threads.min(4),
        cache: bs_opts.cache.clone(),
    };

    Ok((bs_opts, audio_opts, existing_entries))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::process::Command;

    struct FailingDecodeProvider {
        kind: ProviderKind,
        info: VideoInfo,
    }

    impl VideoProvider for FailingDecodeProvider {
        fn kind(&self) -> ProviderKind {
            self.kind
        }

        fn info(&self) -> &VideoInfo {
            &self.info
        }

        fn stream_metadata(&self) -> crate::VideoStreamMetadata {
            crate::VideoStreamMetadata::default()
        }

        fn last_frame_props(&self) -> crate::VideoFrameProps {
            crate::VideoFrameProps::default()
        }

        fn decode_frame_into(
            &mut self,
            _frame_index: usize,
            _out_rgba: &mut Vec<u8>,
        ) -> Result<i64, MediaError> {
            Err(MediaError::BestSource(
                "simulated primary decode error".to_owned(),
            ))
        }

        fn decode_frame_with_options_into(
            &mut self,
            _frame_index: usize,
            _out_rgba: &mut Vec<u8>,
            _tone_map_hdr: bool,
        ) -> Result<i64, MediaError> {
            Err(MediaError::BestSource(
                "simulated primary decode error".to_owned(),
            ))
        }
    }

    fn find_test_ffmpeg() -> Option<PathBuf> {
        if let Ok(p) = std::env::var("HLOUIS_FFMPEG") {
            return Some(PathBuf::from(p));
        }
        let native = std::env::var("HLOUIS_NATIVE_DIR").map_or_else(
            |_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.native"),
            PathBuf::from,
        );
        let exe = native.join("tools").join("ffmpeg.exe");
        exe.exists().then_some(exe)
    }

    #[test]
    fn hybrid_decode_with_options_falls_back_and_forwards_tone_map_hdr() {
        let Some(ffmpeg) = find_test_ffmpeg() else {
            return;
        };
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("hlouis-b04-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let clip = dir.join("hdr10_clip.mkv");
        let status = Command::new(&ffmpeg)
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=#C04010:s=64x64:r=24:d=0.25",
                "-vf",
                "format=yuv422p10le",
                "-c:v",
                "ffv1",
                "-color_primaries",
                "bt2020",
                "-color_trc",
                "smpte2084",
                "-colorspace",
                "bt2020nc",
                "-color_range",
                "tv",
            ])
            .arg(&clip)
            .status()
            .expect("run ffmpeg");
        assert!(status.success(), "ffmpeg failed generating HDR test clip");

        let opts = HybridOptions {
            fast: FastOpen::Quick,
            store: None,
            index_audio: false,
            bestsource: BestSourceOptions {
                cache: crate::IndexCache::Disabled,
                ..BestSourceOptions::default()
            },
            ..HybridOptions::default()
        };
        let cancel = AtomicBool::new(false);
        let mut hybrid = HybridVideo::open(&clip, &opts, &cancel, |_, _| {}).expect("open hybrid");
        let _ = hybrid.wait_upgrade();
        let info = hybrid.info().clone();
        assert!(info.num_frames >= 2);
        hybrid.active = Box::new(FailingDecodeProvider {
            kind: ProviderKind::BestSource,
            info,
        });

        let mut tonemapped = Vec::new();
        let pts = hybrid
            .decode_frame_with_options_into(1, &mut tonemapped, true)
            .expect("B-04 fallback must succeed when tone_map_hdr == true");
        assert!(pts >= 0);
        assert!(hybrid.take_fallback_notice().is_some());
        assert_ne!(hybrid.kind(), ProviderKind::BestSource);

        let mut direct_quick = QuickVideo::open(&clip, -1, 1).expect("quick direct");
        let mut quick_tm = Vec::new();
        let mut quick_raw = Vec::new();
        direct_quick
            .decode_frame_with_options_into(1, &mut quick_tm, true)
            .expect("quick tonemapped");
        direct_quick
            .decode_frame_with_options_into(1, &mut quick_raw, false)
            .expect("quick untonemapped");
        if hybrid.kind() == ProviderKind::Quick {
            assert_eq!(tonemapped, quick_tm);
            assert_ne!(tonemapped, quick_raw);
        } else {
            assert_eq!(tonemapped.len(), 64 * 64 * 4);
        }

        drop(hybrid);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn w14_p0_hybrid_multitrack_fallback_uses_selected_track_and_rejects_dimension_mismatch() {
        let Some(ffmpeg) = find_test_ffmpeg() else {
            return;
        };
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir =
            std::env::temp_dir().join(format!("hlouis-w14-p24-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let clip = dir.join("two_video_tracks.mkv");
        let status = Command::new(&ffmpeg)
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=red:s=160x120:r=24:d=0.25",
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:s=64x64:r=24:d=0.25",
                "-map",
                "0:v:0",
                "-map",
                "1:v:0",
                "-c:v",
                "ffv1",
            ])
            .arg(&clip)
            .status()
            .expect("run ffmpeg");
        assert!(status.success(), "ffmpeg failed generating 2-track clip");

        let opts = HybridOptions {
            fast: FastOpen::Quick,
            store: None,
            index_audio: false,
            bestsource: BestSourceOptions {
                track: 1,
                cache: crate::IndexCache::Disabled,
                ..BestSourceOptions::default()
            },
            ..HybridOptions::default()
        };
        let cancel = AtomicBool::new(false);
        let mut hybrid = HybridVideo::open(&clip, &opts, &cancel, |_, _| {}).expect("open hybrid");
        let _ = hybrid.wait_upgrade();
        let mut info = hybrid.info().clone();
        assert_eq!((info.width, info.height), (64, 64));

        // 1) Normal multi-track fallback: track 1 fallback must decode track 1's 64x64 frame,
        // NOT track 0's 160x120 frame.
        hybrid.active = Box::new(FailingDecodeProvider {
            kind: ProviderKind::BestSource,
            info: info.clone(),
        });
        let mut rgba = Vec::new();
        hybrid
            .decode_frame_into(1, &mut rgba)
            .expect("track 1 fallback succeeds");
        assert_eq!((hybrid.info().width, hybrid.info().height), (64, 64));
        assert_eq!(rgba.len(), 64 * 64 * 4);

        // 2) Simulated track/dimension mismatch: if active expected 96x96 while tracks are 160x120
        // and 64x64, fallback must refuse instead of substituting mismatched buffer length.
        info.width = 96;
        info.height = 96;
        hybrid.active = Box::new(FailingDecodeProvider {
            kind: ProviderKind::BestSource,
            info,
        });
        let mut mismatch_buf = Vec::new();
        assert!(hybrid.decode_frame_into(1, &mut mismatch_buf).is_err());

        drop(hybrid);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hybrid_options_hw_accel_d3d11va_false_disables_d3d11_decode_cleanly() {
        let opts = HybridOptions {
            hw_accel_d3d11va: false,
            ..HybridOptions::default()
        };
        assert!(!opts.hw_accel_d3d11va);
        assert!(HybridOptions::default().hw_accel_d3d11va);

        let Some(ffmpeg) = find_test_ffmpeg() else {
            return;
        };
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir =
            std::env::temp_dir().join(format!("hlouis-w16-hw-off-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let clip = dir.join("sw_only.mkv");
        let status = Command::new(&ffmpeg)
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=green:s=64x64:r=24:d=0.2",
                "-c:v",
                "ffv1",
            ])
            .arg(&clip)
            .status()
            .expect("run ffmpeg");
        assert!(status.success(), "ffmpeg failed generating test clip");

        let sw_opts = HybridOptions {
            fast: FastOpen::Quick,
            store: None,
            index_audio: false,
            hw_accel_d3d11va: false,
            bestsource: BestSourceOptions {
                threads: 2,
                cache: crate::IndexCache::Disabled,
                ..BestSourceOptions::default()
            },
            ..HybridOptions::default()
        };
        let cancel = AtomicBool::new(false);
        let mut hybrid =
            HybridVideo::open(&clip, &sw_opts, &cancel, |_, _| {}).expect("open hybrid sw-only");
        assert!(!hybrid.hw_accel_d3d11va());
        assert!(hybrid.decode_d3d11(0).is_err());
        assert!(hybrid.decode_d3d11_owned(0).is_err());
        let mut rgba = Vec::new();
        hybrid
            .decode_frame_into(0, &mut rgba)
            .expect("software decode must succeed when D3D11VA is disabled");
        assert_eq!(rgba.len(), 64 * 64 * 4);
        drop(hybrid);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn h13_05_and_h13_06_salvage_keeps_sibling_indices_and_worker_creates_missing_cache_dir() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root =
            std::env::temp_dir().join(format!("hlouis-w17-prov-{}-{nanos}", std::process::id()));
        let media_dir = root.join("media");
        let cache_dir = root.join("nested").join("cache");
        std::fs::create_dir_all(&media_dir).expect("media dir");
        std::fs::create_dir_all(&cache_dir).expect("cache dir");

        let clip = media_dir.join("clip.mkv");
        std::fs::write(&clip, b"dummy").expect("dummy clip");
        let store = IndexStore::new(cache_dir.clone(), 64 * 1024 * 1024);
        let crate::IndexCache::File(prefix) = store.cache_for(&clip).expect("cache prefix") else {
            panic!("expected file cache prefix");
        };
        let idx0 = PathBuf::from(format!("{}.0.bsindex", prefix.display()));
        let idx2 = PathBuf::from(format!("{}.2.bsindex", prefix.display()));
        std::fs::write(&idx0, b"keep-video-0").expect("write idx0");
        std::fs::write(&idx2, b"keep-audio-2").expect("write idx2");

        let audio_opts = BestSourceOptions {
            track: -1,
            threads: 1,
            cache: crate::IndexCache::File(prefix.clone()),
        };
        assert!(salvage_cached_audio(&clip, true, &audio_opts).is_none());
        assert!(
            idx0.is_file(),
            "salvage_cached_audio must not wipe .0.bsindex"
        );
        assert!(
            idx2.is_file(),
            "salvage_cached_audio must not wipe .2.bsindex"
        );

        // H13-06: spawn_index_worker ensures cache dir even when `vtx` is `None`.
        let missing_dir = root.join("fresh_worker_cache").join("sub");
        assert!(!missing_dir.exists());
        let missing_store = IndexStore::new(missing_dir.clone(), 64 * 1024 * 1024);
        let (atx, _arx) = std::sync::mpsc::channel();
        let worker = spawn_index_worker(WorkerArgs {
            path: clip.clone(),
            bs_opts: BestSourceOptions::default(),
            audio_opts,
            audio_mode: AudioPhaseMode::AttachCachedThenIndex,
            packet: None,
            activity: Arc::new(crate::verify_scheduler::VerifyActivity::default()),
            scene_tap: Arc::new(SceneTap::default()),
            isolate: false,
            priority: ThreadPriority::BelowNormal,
            store: Some(missing_store),
            partial: None,
            bg_cancel: Arc::new(AtomicBool::new(false)),
            progress: Arc::new(Shared {
                audio: PhaseProgress::new(),
                video: PhaseProgress::new(),
            }),
            first_frame_gate: Arc::new(FirstFrameGate::new()),
            audio_indexing: Arc::new(AtomicBool::new(false)),
            vtx: None,
            atx,
        })
        .expect("spawn audio-only index worker");
        worker.join().expect("join worker");
        assert!(
            missing_dir.is_dir(),
            "spawn_index_worker must create cache directory when vtx is None"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    struct FixedColorProvider {
        kind: ProviderKind,
        info: VideoInfo,
    }

    impl VideoProvider for FixedColorProvider {
        fn kind(&self) -> ProviderKind {
            self.kind
        }

        fn info(&self) -> &VideoInfo {
            &self.info
        }

        fn decode_frame_into(
            &mut self,
            frame_index: usize,
            out_rgba: &mut Vec<u8>,
        ) -> Result<i64, MediaError> {
            let bytes = crate::checked_rgba_frame_bytes(self.info.width, self.info.height)?;
            out_rgba.resize(bytes, 255);
            Ok(self
                .info
                .frame_pts_ms
                .get(frame_index)
                .copied()
                .unwrap_or(0))
        }
    }

    fn dummy_test_video_info(width: u32, height: u32, frame_pts_ms: Vec<i64>) -> VideoInfo {
        let num_frames = frame_pts_ms.len();
        VideoInfo {
            width,
            height,
            num_frames,
            fps_num: 24,
            fps_den: 1,
            fps: 24.0,
            duration_ms: f64::from(u32::try_from(num_frames).unwrap_or(1)) * (1000.0 / 24.0),
            keyframes: vec![0],
            frame_pts_ms,
            sar_num: 1,
            sar_den: 1,
            source: crate::SourceVideoMetadata::default(),
        }
    }

    fn dummy_hybrid_video(
        active: Box<dyn VideoProvider>,
        path: PathBuf,
        cancel: Arc<AtomicBool>,
    ) -> HybridVideo {
        HybridVideo {
            active,
            verified_timeline_matches: true,
            verified_frame_numbers_match: true,
            packet_pending: None,
            activity: Arc::new(crate::verify_scheduler::VerifyActivity::default()),
            scene_tap: Arc::new(SceneTap::default()),
            video_pending: None,
            audio_pending: None,
            audio_indexing: Arc::new(AtomicBool::new(false)),
            audio: None,
            audio_status: AudioState::NoAudio,
            worker: None,
            cancel,
            progress: Arc::new(Shared {
                audio: PhaseProgress::new(),
                video: PhaseProgress::new(),
            }),
            first_frame_gate: Arc::new(FirstFrameGate::new()),
            path,
            video_track: -1,
            partial: None,
            limits: None,
            fallback_notice: None,
            runtime_fallback_error: None,
            hw_accel_d3d11va: false,
        }
    }

    #[test]
    fn media_04_mid_decode_and_open_fallback_honor_cancellation() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir =
            std::env::temp_dir().join(format!("hlouis-media04-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let invalid_clip = dir.join("corrupt.mkv");
        std::fs::write(&invalid_clip, b"not-a-valid-video").expect("write dummy clip");

        let partial = PartialIndex::new().expect("partial index");
        let pre_cancelled = AtomicBool::new(true);
        let open_res = open_fast_provider(
            &invalid_clip,
            FastOpen::Quick,
            -1,
            1,
            &partial,
            &pre_cancelled,
            |_, _| {},
        );
        assert!(
            matches!(open_res, Err(MediaError::Cancelled)),
            "open_fast_provider fallback must honor pre-set cancellation flag"
        );

        let primary_info = dummy_test_video_info(64, 48, vec![0, 42, 83, 125]);
        let cancel = Arc::new(AtomicBool::new(true));
        let mut hybrid = dummy_hybrid_video(
            Box::new(FailingDecodeProvider {
                kind: ProviderKind::BestSource,
                info: primary_info,
            }),
            invalid_clip,
            cancel,
        );
        let mut rgba = Vec::new();
        let decode_res = hybrid.decode_frame_with_options_into(0, &mut rgba, false);
        assert!(
            matches!(decode_res, Err(MediaError::Cancelled)),
            "mid-decode fallback must abort with Cancelled (got {decode_res:?})"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn media_16_dimension_matched_fallback_resets_stale_timeline_compatibility_flags() {
        let primary_info = dummy_test_video_info(64, 48, vec![0, 40, 80, 120]);
        let fallback_info = dummy_test_video_info(64, 48, vec![0, 42, 84, 126, 168]);
        let mut hybrid = dummy_hybrid_video(
            Box::new(FailingDecodeProvider {
                kind: ProviderKind::BestSource,
                info: primary_info,
            }),
            PathBuf::from("nonexistent.mkv"),
            Arc::new(AtomicBool::new(false)),
        );
        assert!(hybrid.verified_timeline_matches());
        assert!(hybrid.verified_frame_numbers_match());

        let candidate: Box<dyn VideoProvider> = Box::new(FixedColorProvider {
            kind: ProviderKind::Ffms2,
            info: fallback_info,
        });
        let mut rgba = Vec::new();
        let pts = hybrid.try_accept_fallback(
            candidate,
            "BestSource decode failed; fell back to FFMS2.".to_owned(),
            0,
            &mut rgba,
            false,
        );
        assert_eq!(pts, Some(0));
        assert!(
            !hybrid.verified_timeline_matches(),
            "fallback with changed PTS must invalidate verified_timeline_matches"
        );
        assert!(
            !hybrid.verified_frame_numbers_match(),
            "fallback with changed frame count/PTS must invalidate verified_frame_numbers_match"
        );
    }
}
