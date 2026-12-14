//! Background scene-cut detection controller, cache, and media-verifier tap traits.
//!
//! - Default OFF (`VideoPrefs::scene_detection == false`): zero threads, zero allocations, zero I/O.
//! - Preferred source: piggy-back on the native index verifier's sequential decode via
//!   [`SceneFrameConsumer`] / [`crate::media::VideoProvider::attach_scene_consumer`].
//! - Fallback: low-priority background pass via [`SceneFrameSource`] that yields during user
//!   activity and coordinates a single boosted worker across app instances using `autosave`'s
//!   PID + start-time lock scheme.
//! - Results are cached per video using the same directory and 5×64 KiB content-hash scheme as
//!   `media::IndexStore`, and an external keyframe file loaded by the user always takes precedence.

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use scene_detect::{SceneDetectConfig, SceneDetector};

const SAMPLE_BYTES: u64 = 64 * 1024;
// sd1 held WWXD-only decisions. Never reuse them as hybrid results.
const CACHE_SCHEMA: &str = "sd2";
const CACHE_EXT: &str = "scenekf";
const PROGRESSIVE_BATCH_FRAMES: u32 = 32;
const ACTIVITY_YIELD_WINDOW_NS: u64 = 200_000_000;

/// Consumer interface fed sequentially by the native index verifier's decode pass (next wave on
/// Windows `media`/`app-native`) or by the fallback low-priority pass.
///
/// Returning `false` from any `on_*` method requests cooperative cancellation.
pub trait SceneFrameConsumer: Send {
    /// Feeds a pre-downscaled Y8 luma plane (e.g. quarter-resolution from the verifier).
    fn on_downscaled_y8(
        &mut self,
        frame_index: u32,
        y_plane: &[u8],
        width: usize,
        height: usize,
        stride: usize,
    ) -> bool;

    /// Feeds a full-resolution 8-bit luma plane.
    fn on_y8(
        &mut self,
        frame_index: u32,
        y_plane: &[u8],
        width: usize,
        height: usize,
        stride: usize,
    ) -> bool;

    /// Feeds a full-resolution 10-bit or 12-bit (`u16`) luma plane.
    fn on_y16(
        &mut self,
        frame_index: u32,
        y_plane: &[u16],
        width: usize,
        height: usize,
        stride: usize,
        bit_depth: u8,
    ) -> bool;

    /// Finalizes the stream, flushing any pending candidate and persisting the cache.
    fn finish(&mut self);
}

/// Fallback frame source for low-priority background scene detection when the video provider does
/// not piggy-back on an index verifier decode pass.
pub trait SceneFrameSource: Send {
    fn frame_count(&self) -> u32;
    fn width(&self) -> usize;
    fn height(&self) -> usize;
    /// Writes a tightly packed Y8 luma plane (`width * height` bytes) for `frame` into `out_y8`.
    /// Returns `false` if `frame` cannot be read.
    fn read_luma_frame(&mut self, frame: u32, out_y8: &mut Vec<u8>) -> bool;
    /// Optional cancellation flag checked by the underlying decoder so `cancel()` aborts
    /// blocking frame decodes immediately (`#89`).
    fn cancel_flag(&self) -> Option<Arc<AtomicBool>> {
        None
    }
}

/// Incremental events emitted from background scene detection to the UI thread.
#[derive(Debug, Clone)]
pub enum SceneDetectEvent {
    /// Newly confirmed keyframes (sorted, strictly increasing).
    Batch(Vec<u32>),
    /// Detection completed (or hit the on-disk cache).
    Finished {
        keyframes: Vec<u32>,
        from_cache: bool,
    },
    /// Non-fatal error surfaced to the user (never silent).
    Error(String),
}

/// Returns the default scene-detection cache directory (`%LOCALAPPDATA%\hlouis-sub-edit\bsindex`,
/// matching `media::IndexStore::default_location`).
#[must_use]
pub fn default_scene_cache_dir() -> Option<PathBuf> {
    let base = user_dirs::var_dir("LOCALAPPDATA")
        .or_else(|| user_dirs::var_dir("USERPROFILE").map(|p| p.join("AppData").join("Local")))?;
    Some(base.join("hlouis-sub-edit").join("bsindex"))
}

/// Computes a track-scoped cache key (`B-09`) so multi-video-track containers never collide on
/// cached keyframes across video streams.
pub fn scene_cache_key_for_file_track(
    video_path: &Path,
    stream_index: Option<i32>,
) -> io::Result<String> {
    let mut f = File::open(video_path)?;
    let size = f.metadata()?.len();
    let mut hasher = SipHash24::new(0, 0);
    hasher.write(CACHE_SCHEMA.as_bytes());
    if let Some(track) = stream_index
        && track > 0
    {
        hasher.write(b"track:");
        hasher.write(&track.to_le_bytes());
    }
    hasher.write(&size.to_le_bytes());

    let mut buf = vec![0u8; usize::try_from(SAMPLE_BYTES).unwrap_or(65_536)];
    let offsets = [
        0,
        size / 4,
        size / 2,
        (size / 4).saturating_mul(3),
        size.saturating_sub(SAMPLE_BYTES),
    ];
    for off in offsets {
        f.seek(SeekFrom::Start(off))?;
        let n = read_up_to(&mut f, &mut buf)?;
        hasher.write(&off.to_le_bytes());
        hasher.write(&(n as u64).to_le_bytes());
        hasher.write(&buf[..n]);
    }
    if let Some(track) = stream_index
        && track > 0
    {
        return Ok(format!(
            "{CACHE_SCHEMA}-t{track}-{:016x}-{size:x}",
            hasher.finish()
        ));
    }
    Ok(format!("{CACHE_SCHEMA}-{:016x}-{size:x}", hasher.finish()))
}

fn read_up_to(f: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        match f.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}

fn cache_file_path(cache_dir: &Path, cache_key: &str) -> PathBuf {
    cache_dir.join(format!("{cache_key}.{CACHE_EXT}"))
}

/// Attempts to load cached scene-detected keyframes from `<cache_dir>/<cache_key>.scenekf`,
/// distinguishing a missing cache file (`Ok(None)`) from read/parse failures (`Err(reason)`).
pub fn try_load_cached_keyframes(
    cache_dir: &Path,
    cache_key: &str,
) -> Result<Option<Vec<u32>>, String> {
    let path = cache_file_path(cache_dir, cache_key);
    let text = match fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(format!(
                "failed to read scene cache '{}': {e}",
                path.display()
            ));
        }
    };
    let (kfs, _) = keyframes::parse_keyframes(&text)
        .map_err(|e| format!("failed to parse scene cache '{}': {e}", path.display()))?;
    if kfs.is_empty() {
        Ok(None)
    } else {
        Ok(Some(kfs))
    }
}

/// Attempts to load cached scene-detected keyframes from `<cache_dir>/<cache_key>.scenekf`.
#[must_use]
pub fn load_cached_keyframes(cache_dir: &Path, cache_key: &str) -> Option<Vec<u32>> {
    try_load_cached_keyframes(cache_dir, cache_key)
        .ok()
        .flatten()
}

/// Atomically saves detected keyframes to `<cache_dir>/<cache_key>.scenekf`.
pub fn save_cached_keyframes(
    cache_dir: &Path,
    cache_key: &str,
    kfs: &[u32],
    fps: Option<f64>,
) -> Result<(), String> {
    fs::create_dir_all(cache_dir).map_err(|e| format!("failed to create scene cache dir: {e}"))?;
    let path = cache_file_path(cache_dir, cache_key);
    let text = keyframes::write_aegisub_keyframes(kfs, fps);
    autosave::write_atomic(&path, text.as_bytes())
        .map_err(|e| format!("failed to write scene cache: {e}"))
}

/// Streaming [`SceneFrameConsumer`] backed by [`SceneDetector`].
pub struct DetectorConsumer {
    detector: SceneDetector,
    tx: mpsc::Sender<SceneDetectEvent>,
    cancel: Arc<AtomicBool>,
    processed_frames: Arc<AtomicU32>,
    pending_batch: Vec<u32>,
    frames_since_flush: u32,
    cache_dir: Option<PathBuf>,
    cache_key: Option<String>,
    fps: Option<f64>,
    finished: bool,
}

impl DetectorConsumer {
    fn new(
        tx: mpsc::Sender<SceneDetectEvent>,
        cancel: Arc<AtomicBool>,
        processed_frames: Arc<AtomicU32>,
        cache_dir: Option<PathBuf>,
        cache_key: Option<String>,
        fps: Option<f64>,
    ) -> Self {
        Self {
            detector: SceneDetector::new(SceneDetectConfig::hybrid()),
            tx,
            cancel,
            processed_frames,
            pending_batch: Vec::new(),
            frames_since_flush: 0,
            cache_dir,
            cache_key,
            fps,
            finished: false,
        }
    }

    fn handle_confirmed(&mut self, frame_index: u32, confirmed: Option<u32>) -> bool {
        self.processed_frames
            .store(frame_index.saturating_add(1), Ordering::Relaxed);
        if let Some(kf) = confirmed {
            self.pending_batch.push(kf);
        }
        self.frames_since_flush = self.frames_since_flush.saturating_add(1);
        if self.pending_batch.len() >= 4
            || (self.frames_since_flush >= PROGRESSIVE_BATCH_FRAMES
                && !self.pending_batch.is_empty())
        {
            let batch = std::mem::take(&mut self.pending_batch);
            self.frames_since_flush = 0;
            if self.tx.send(SceneDetectEvent::Batch(batch)).is_err() {
                return false;
            }
        }
        !self.cancel.load(Ordering::Relaxed)
    }
}

impl SceneFrameConsumer for DetectorConsumer {
    fn on_downscaled_y8(
        &mut self,
        frame_index: u32,
        y_plane: &[u8],
        width: usize,
        height: usize,
        stride: usize,
    ) -> bool {
        if self.cancel.load(Ordering::Relaxed) {
            return false;
        }
        match self
            .detector
            .push_downscaled_frame_at(frame_index, y_plane, width, height, stride)
        {
            Ok(m) => self.handle_confirmed(frame_index, m.confirmed_keyframe),
            Err(e) => {
                let _ = self.tx.send(SceneDetectEvent::Error(e.to_string()));
                false
            }
        }
    }

    fn on_y8(
        &mut self,
        frame_index: u32,
        y_plane: &[u8],
        width: usize,
        height: usize,
        stride: usize,
    ) -> bool {
        if self.cancel.load(Ordering::Relaxed) {
            return false;
        }
        match self
            .detector
            .push_frame_at(frame_index, y_plane, width, height, stride)
        {
            Ok(m) => self.handle_confirmed(frame_index, m.confirmed_keyframe),
            Err(e) => {
                let _ = self.tx.send(SceneDetectEvent::Error(e.to_string()));
                false
            }
        }
    }

    fn on_y16(
        &mut self,
        frame_index: u32,
        y_plane: &[u16],
        width: usize,
        height: usize,
        stride: usize,
        bit_depth: u8,
    ) -> bool {
        if self.cancel.load(Ordering::Relaxed) {
            return false;
        }
        match self.detector.push_frame_u16_at(
            frame_index,
            y_plane,
            width,
            height,
            stride,
            bit_depth,
        ) {
            Ok(m) => self.handle_confirmed(frame_index, m.confirmed_keyframe),
            Err(e) => {
                let _ = self.tx.send(SceneDetectEvent::Error(e.to_string()));
                false
            }
        }
    }

    fn finish(&mut self) {
        if self.finished || self.cancel.load(Ordering::Relaxed) {
            return;
        }
        self.finished = true;
        if !self.pending_batch.is_empty() {
            let batch = std::mem::take(&mut self.pending_batch);
            let _ = self.tx.send(SceneDetectEvent::Batch(batch));
        }
        let had_gap = self.detector.gap_seen();
        let kfs = self.detector.finish().to_vec();
        if !had_gap
            && let (Some(dir), Some(key)) = (self.cache_dir.as_deref(), self.cache_key.as_deref())
            && !kfs.is_empty()
            && let Err(e) = save_cached_keyframes(dir, key, &kfs, self.fps)
        {
            let _ = self.tx.send(SceneDetectEvent::Error(e));
        }
        let _ = self.tx.send(SceneDetectEvent::Finished {
            keyframes: kfs,
            from_cache: false,
        });
    }
}

struct ActiveJob {
    cancel: Arc<AtomicBool>,
    source_cancel: Option<Arc<AtomicBool>>,
    processed_frames: Arc<AtomicU32>,
    total_frames: u32,
    rx: mpsc::Receiver<SceneDetectEvent>,
    worker: Option<JoinHandle<()>>,
}

/// Manages optional background scene detection for the currently open video.
pub struct SceneDetectController {
    cache_dir: Option<PathBuf>,
    activity_ns: Arc<AtomicU64>,
    active: Option<ActiveJob>,
    retired_workers: Vec<JoinHandle<()>>,
    keyframes: Vec<u32>,
    completed: bool,
    from_cache: bool,
    active_key: Option<String>,
    pending_error: Option<String>,
}

impl Default for SceneDetectController {
    fn default() -> Self {
        Self::new(default_scene_cache_dir())
    }
}

impl SceneDetectController {
    /// Creates a new idle controller (zero cost until started).
    #[must_use]
    pub fn new(cache_dir: Option<PathBuf>) -> Self {
        Self {
            cache_dir,
            activity_ns: Arc::new(AtomicU64::new(0)),
            active: None,
            retired_workers: Vec::new(),
            keyframes: Vec::new(),
            completed: false,
            from_cache: false,
            active_key: None,
            pending_error: None,
        }
    }

    /// Overrides the on-disk cache directory (primarily for tests).
    pub fn set_cache_dir(&mut self, dir: Option<PathBuf>) {
        self.cache_dir = dir;
    }

    /// Returns the configured cache directory, if any.
    #[must_use]
    pub fn cache_dir(&self) -> Option<&Path> {
        self.cache_dir.as_deref()
    }

    /// Records foreground user activity so low-priority background workers yield politely.
    pub fn note_activity(&self) {
        self.activity_ns.store(monotonic_ns(), Ordering::Relaxed);
    }

    /// Whether a background detection job is currently active or has results.
    #[must_use]
    pub const fn is_active(&self) -> bool {
        self.active.is_some() || self.completed
    }

    /// Whether a background worker or verifier tap is currently running.
    #[must_use]
    pub const fn is_running(&self) -> bool {
        self.active.is_some()
    }

    /// Whether detection has finished for the current video.
    #[must_use]
    pub const fn is_completed(&self) -> bool {
        self.completed
    }

    /// Whether the current results were loaded directly from the on-disk cache.
    #[must_use]
    pub const fn from_cache(&self) -> bool {
        self.from_cache
    }

    /// Keyframes discovered so far (grows progressively as batches arrive).
    #[must_use]
    pub fn keyframes(&self) -> &[u32] {
        &self.keyframes
    }

    /// Active cache key, if any.
    #[must_use]
    pub fn active_key(&self) -> Option<&str> {
        self.active_key.as_deref()
    }

    /// Percentage progress (`0..=100`) of the active or completed scene detection job.
    #[must_use]
    #[allow(clippy::cast_possible_truncation)]
    pub fn progress_pct(&self) -> u8 {
        if self.completed {
            return 100;
        }
        let Some(ref job) = self.active else {
            return 0;
        };
        if job.total_frames == 0 {
            return 0;
        }
        let done = u64::from(
            job.processed_frames
                .load(Ordering::Relaxed)
                .min(job.total_frames),
        );
        let pct = (done * 100) / u64::from(job.total_frames);
        pct.min(99) as u8
    }

    /// Cancels any in-flight detection job and clears state (zero cost when disabled).
    pub fn cancel(&mut self) {
        if let Some(mut job) = self.active.take() {
            job.cancel.store(true, Ordering::Relaxed);
            if let Some(src_c) = job.source_cancel.take() {
                src_c.store(true, Ordering::Relaxed);
            }
            drop(job.rx);
            self.retired_workers.retain(|h| !h.is_finished());
            if let Some(handle) = job.worker.take() {
                if handle.is_finished() {
                    let _ = handle.join();
                } else {
                    self.retired_workers.push(handle);
                }
            }
        }
        self.keyframes.clear();
        self.completed = false;
        self.from_cache = false;
        self.active_key = None;
        self.pending_error = None;
    }

    /// Checks the on-disk cache for `cache_key`. If present, immediately populates `keyframes`
    /// with `from_cache = true` and returns `true`. Any cache read/parse error is recorded and
    /// surfaced on the next [`Self::poll`].
    pub fn try_load_cache(&mut self, cache_key: &str) -> bool {
        if let Some(dir) = self.cache_dir.as_deref() {
            match try_load_cached_keyframes(dir, cache_key) {
                Ok(Some(kfs)) => {
                    self.cancel();
                    self.keyframes = kfs;
                    self.completed = true;
                    self.from_cache = true;
                    self.active_key = Some(cache_key.to_owned());
                    return true;
                }
                Ok(None) => {}
                Err(err) => {
                    self.pending_error = Some(err);
                }
            }
        }
        false
    }

    /// Creates a [`SceneFrameConsumer`] to attach to a video provider's index-verifier decode pass.
    pub fn prepare_verifier_consumer(
        &mut self,
        cache_key: Option<String>,
        fps: Option<f64>,
    ) -> Box<dyn SceneFrameConsumer> {
        self.prepare_verifier_consumer_with_total(cache_key, fps, 0)
    }

    /// Creates a [`SceneFrameConsumer`] with known total video `total_frames` for progress readout.
    pub fn prepare_verifier_consumer_with_total(
        &mut self,
        cache_key: Option<String>,
        fps: Option<f64>,
        total_frames: u32,
    ) -> Box<dyn SceneFrameConsumer> {
        let preserved_err = self.pending_error.take();
        self.cancel();
        self.pending_error = preserved_err;
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let processed_frames = Arc::new(AtomicU32::new(0));
        let consumer = DetectorConsumer::new(
            tx,
            Arc::clone(&cancel),
            Arc::clone(&processed_frames),
            self.cache_dir.clone(),
            cache_key.clone(),
            fps,
        );
        self.active = Some(ActiveJob {
            cancel,
            source_cancel: None,
            processed_frames,
            total_frames,
            rx,
            worker: None,
        });
        self.active_key = cache_key;
        Box::new(consumer)
    }

    /// Starts a low-priority background pass over `source` (after checking the on-disk cache).
    /// Returns `true` if results were loaded immediately from cache.
    pub fn start_with_source(
        &mut self,
        mut source: Box<dyn SceneFrameSource>,
        cache_key: Option<String>,
        fps: Option<f64>,
    ) -> bool {
        if let Some(ref key) = cache_key
            && self.try_load_cache(key)
        {
            return true;
        }
        let cache_err = self.pending_error.take();
        self.cancel();
        self.pending_error = cache_err;
        let source_cancel = source.cancel_flag();
        let (tx, rx) = mpsc::channel();
        let err_tx = tx.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_worker = Arc::clone(&cancel);
        let processed_frames = Arc::new(AtomicU32::new(0));
        let processed_worker = Arc::clone(&processed_frames);
        let activity = Arc::clone(&self.activity_ns);
        let cache_dir = self.cache_dir.clone();
        let key_worker = cache_key.clone();
        let total = source.frame_count();

        let builder = thread::Builder::new().name("scene-detect".to_owned());
        let worker = match builder.spawn(move || {
            // Coordinate across app instances: at most one boosted helper runs unthrottled;
            // secondary instances yield politely between frames.
            let boost_lock = cache_dir
                .as_deref()
                .and_then(|dir| autosave::SessionLock::acquire(dir, "scene_detect_boost").ok())
                .map(|(lock, _)| lock);
            let is_secondary = boost_lock
                .as_ref()
                .is_some_and(|lock| lock.other_live_pid().is_some());

            let tx_err = tx.clone();
            let mut consumer = DetectorConsumer::new(
                tx,
                Arc::clone(&cancel_worker),
                processed_worker,
                cache_dir,
                key_worker,
                fps,
            );
            let w = source.width();
            let h = source.height();
            let mut luma = Vec::with_capacity(w.saturating_mul(h));
            let mut decoded_ok = 0u32;

            for f in 0..total {
                if cancel_worker.load(Ordering::Relaxed) {
                    return;
                }
                // Yield politely while the user is actively interacting or when another app
                // instance already holds the boosted scene-detect slot.
                let last_act = activity.load(Ordering::Relaxed);
                let now = monotonic_ns();
                if is_secondary {
                    thread::sleep(Duration::from_millis(2));
                } else if last_act > 0 && now.saturating_sub(last_act) < ACTIVITY_YIELD_WINDOW_NS {
                    thread::yield_now();
                }
                if !source.read_luma_frame(f, &mut luma) {
                    if !cancel_worker.load(Ordering::Relaxed) {
                        let _ = tx_err.send(SceneDetectEvent::Error(format!(
                            "Scene detection stopped at frame {f} of {total}"
                        )));
                    }
                    break;
                }
                if !consumer.on_y8(f, &luma, w, h, w) {
                    return;
                }
                decoded_ok += 1;
            }
            // Release lock before emitting Finished so poll() does not race with lock cleanup.
            drop(boost_lock);
            if !cancel_worker.load(Ordering::Relaxed) && decoded_ok == total {
                consumer.finish();
            }
        }) {
            Ok(handle) => Some(handle),
            Err(err) => {
                let _ = err_tx.send(SceneDetectEvent::Error(format!(
                    "failed to start scene-detect worker: {err}"
                )));
                None
            }
        };

        self.active = Some(ActiveJob {
            cancel,
            source_cancel,
            processed_frames,
            total_frames: total,
            rx,
            worker,
        });
        self.active_key = cache_key;
        false
    }

    /// Polls for incremental batches or completion without blocking the UI thread.
    /// Returns `(keyframes_updated, optional_error)`.
    pub fn poll(&mut self) -> (bool, Option<String>) {
        let mut error = self.pending_error.take();
        let Some(job) = self.active.as_ref() else {
            return (false, error);
        };
        let mut updated = false;
        let mut done = false;

        loop {
            match job.rx.try_recv() {
                Ok(SceneDetectEvent::Batch(batch)) => {
                    for kf in batch {
                        if self.keyframes.last().copied() != Some(kf) {
                            self.keyframes.push(kf);
                            updated = true;
                        }
                    }
                }
                Ok(SceneDetectEvent::Finished {
                    keyframes,
                    from_cache,
                }) => {
                    self.keyframes = keyframes;
                    self.completed = true;
                    self.from_cache = from_cache;
                    updated = true;
                    done = true;
                    break;
                }
                Ok(SceneDetectEvent::Error(msg)) => {
                    // Keep draining so a non-fatal error (such as cache-write failure) does not
                    // drop a subsequent `Finished` event; fatal worker errors close the channel
                    // and terminate via `Disconnected`.
                    error = Some(msg);
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    done = true;
                    break;
                }
            }
        }

        if done
            && let Some(mut finished_job) = self.active.take()
            && let Some(handle) = finished_job.worker.take()
        {
            if handle.is_finished() {
                let _ = handle.join();
            } else {
                self.retired_workers.retain(|h| !h.is_finished());
                self.retired_workers.push(handle);
            }
        }
        (updated, error)
    }
}

impl Drop for SceneDetectController {
    fn drop(&mut self) {
        self.cancel();
        for h in self.retired_workers.drain(..) {
            let _ = h.join();
        }
    }
}

static MONOTONIC_ORIGIN: OnceLock<Instant> = OnceLock::new();

fn monotonic_ns() -> u64 {
    let origin = MONOTONIC_ORIGIN.get_or_init(Instant::now);
    u64::try_from(origin.elapsed().as_nanos())
        .unwrap_or(u64::MAX)
        .saturating_add(1)
}

/// Minimal pure-Rust SipHash-2-4 matching `siphasher::sip::SipHasher24` with zero extra deps.
struct SipHash24 {
    v0: u64,
    v1: u64,
    v2: u64,
    v3: u64,
    buf: u64,
    buf_len: usize,
    total_len: usize,
}

impl SipHash24 {
    const fn new(k0: u64, k1: u64) -> Self {
        Self {
            v0: k0 ^ 0x736f_6d65_7073_6575,
            v1: k1 ^ 0x646f_7261_6e64_6f6d,
            v2: k0 ^ 0x6c79_6765_6e65_7261,
            v3: k1 ^ 0x7465_6462_7974_6573,
            buf: 0,
            buf_len: 0,
            total_len: 0,
        }
    }

    #[inline]
    fn sip_round(&mut self) {
        self.v0 = self.v0.wrapping_add(self.v1);
        self.v1 = self.v1.rotate_left(13);
        self.v1 ^= self.v0;
        self.v0 = self.v0.rotate_left(32);
        self.v2 = self.v2.wrapping_add(self.v3);
        self.v3 = self.v3.rotate_left(16);
        self.v3 ^= self.v2;
        self.v0 = self.v0.wrapping_add(self.v3);
        self.v3 = self.v3.rotate_left(21);
        self.v3 ^= self.v0;
        self.v2 = self.v2.wrapping_add(self.v1);
        self.v1 = self.v1.rotate_left(17);
        self.v1 ^= self.v2;
        self.v2 = self.v2.rotate_left(32);
    }

    #[inline]
    fn compress(&mut self, m: u64) {
        self.v3 ^= m;
        self.sip_round();
        self.sip_round();
        self.v0 ^= m;
    }

    fn write(&mut self, bytes: &[u8]) {
        self.total_len = self.total_len.wrapping_add(bytes.len());
        for &b in bytes {
            self.buf |= u64::from(b) << (self.buf_len * 8);
            self.buf_len += 1;
            if self.buf_len == 8 {
                let m = self.buf;
                self.buf = 0;
                self.buf_len = 0;
                self.compress(m);
            }
        }
    }

    fn finish(mut self) -> u64 {
        let b = (u64::try_from(self.total_len & 0xff).unwrap_or(0) << 56) | self.buf;
        self.compress(b);
        self.v2 ^= 0xff;
        self.sip_round();
        self.sip_round();
        self.sip_round();
        self.sip_round();
        self.v0 ^ self.v1 ^ self.v2 ^ self.v3
    }
}

#[cfg(test)]
mod w14_6b_unit_tests {
    use super::*;

    struct MockCancelableSource {
        frames: u32,
        fail_at: u32,
        cancel: Arc<AtomicBool>,
    }

    impl SceneFrameSource for MockCancelableSource {
        fn frame_count(&self) -> u32 {
            self.frames
        }
        fn width(&self) -> usize {
            16
        }
        fn height(&self) -> usize {
            16
        }
        fn read_luma_frame(&mut self, frame: u32, out_y8: &mut Vec<u8>) -> bool {
            if frame >= self.fail_at {
                return false;
            }
            out_y8.clear();
            out_y8.resize(16 * 16, if frame.is_multiple_of(2) { 16 } else { 235 });
            true
        }
        fn cancel_flag(&self) -> Option<Arc<AtomicBool>> {
            Some(Arc::clone(&self.cancel))
        }
    }

    #[test]
    fn hybrid_consumer_caches_the_first_frame_of_a_dim_cut() {
        let dir = tempfile::tempdir().expect("tempdir");
        let video = dir.path().join("source");
        fs::write(&video, b"video identity").unwrap();
        let key = scene_cache_key_for_file_track(&video, None).unwrap();
        assert!(key.starts_with("sd2-"));
        let (tx, rx) = mpsc::channel();
        let mut consumer = DetectorConsumer::new(
            tx,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicU32::new(0)),
            Some(dir.path().to_owned()),
            Some(key.clone()),
            Some(24.0),
        );
        // 22/255 is too small for the former WWXD threshold of 0.14.
        for f in 0..12 {
            let y = if f < 8 { 26 } else { 48 };
            assert!(consumer.on_downscaled_y8(f, &[y; 16 * 16], 16, 16, 16));
        }
        consumer.finish();
        let got = load_cached_keyframes(dir.path(), &key).unwrap();
        assert_eq!(got, [0, 8]);
        assert!(rx.try_iter().any(|e| matches!(e,
            SceneDetectEvent::Finished { keyframes, from_cache: false } if keyframes == got
        )));
    }

    #[test]
    fn w14_detector_consumer_gap_seen_refuses_scenekf_cache_write() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (tx, _rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let key = "gap_refuse_key".to_owned();
        let mut consumer = DetectorConsumer::new(
            tx,
            cancel,
            Arc::new(AtomicU32::new(0)),
            Some(dir.path().to_path_buf()),
            Some(key.clone()),
            Some(24.0),
        );
        let black = vec![16u8; 32 * 32];
        let white = vec![235u8; 32 * 32];
        assert!(consumer.on_y8(0, &black, 32, 32, 32));
        // Skip frame 1 so detector records gap_seen() == true.
        assert!(consumer.on_y8(2, &white, 32, 32, 32));
        assert!(consumer.on_y8(3, &black, 32, 32, 32));
        assert!(consumer.detector.gap_seen());
        consumer.finish();
        assert!(
            !cache_file_path(dir.path(), &key).exists(),
            ".scenekf must NOT be written when frames were dropped/skipped"
        );
    }

    #[test]
    fn w14_scene_detect_cancel_triggers_source_cancel_and_eof_skips_finish() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let mut ctrl = SceneDetectController::new(Some(dir.path().to_path_buf()));
        ctrl.pending_error = Some("prior error".to_owned());
        let _verifier = ctrl.prepare_verifier_consumer(Some("verif_key".to_owned()), Some(24.0));
        assert_eq!(
            ctrl.pending_error.as_deref(),
            Some("prior error"),
            "prepare_verifier_consumer must preserve pending_error across cancel"
        );

        let src = Box::new(MockCancelableSource {
            frames: 10,
            fail_at: 3,
            cancel: Arc::clone(&cancel_flag),
        });
        assert!(!ctrl.start_with_source(src, Some("eof_key".to_owned()), Some(24.0)));
        assert_eq!(ctrl.pending_error.as_deref(), Some("prior error"));

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut seen_eof_err = None;
        while std::time::Instant::now() < deadline {
            let (done, err) = ctrl.poll();
            if let Some(e) = err
                && e.contains("stopped at frame 3 of 10")
            {
                seen_eof_err = Some(e);
            }
            if done {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(seen_eof_err.is_some(), "premature EOF must emit error");
        assert!(
            !cache_file_path(dir.path(), "eof_key").exists(),
            "incomplete decode must never finish/write .scenekf"
        );

        let flag2 = Arc::new(AtomicBool::new(false));
        let slow_src = Box::new(MockCancelableSource {
            frames: 100_000,
            fail_at: 100_000,
            cancel: Arc::clone(&flag2),
        });
        ctrl.start_with_source(slow_src, None, Some(24.0));
        ctrl.cancel();
        assert!(
            flag2.load(Ordering::Acquire),
            "SceneDetectController::cancel must trigger source.cancel_flag()"
        );
    }

    #[test]
    fn w15_scene_detect_progress_pct_tracks_frames_and_finishes_at_100() {
        let mut ctrl = SceneDetectController::new(None);
        assert_eq!(ctrl.progress_pct(), 0);

        let mut verifier = ctrl.prepare_verifier_consumer_with_total(None, Some(24.0), 10);
        assert_eq!(ctrl.progress_pct(), 0);

        let frame = vec![16u8; 16 * 16];
        for i in 0..5 {
            assert!(verifier.on_y8(i, &frame, 16, 16, 16));
        }
        assert_eq!(ctrl.progress_pct(), 50);

        for i in 5..10 {
            assert!(verifier.on_y8(i, &frame, 16, 16, 16));
        }
        assert_eq!(ctrl.progress_pct(), 99);

        verifier.finish();
        let _ = ctrl.poll();
        assert!(ctrl.is_completed());
        assert_eq!(ctrl.progress_pct(), 100);
    }

    #[test]
    fn h04_09_poll_retires_unfinished_worker_handle_on_disconnect() {
        let mut ctrl = SceneDetectController::new(None);
        let gate = Arc::new(AtomicBool::new(false));
        let gate_worker = Arc::clone(&gate);
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(SceneDetectEvent::Finished {
                keyframes: vec![0, 42],
                from_cache: false,
            });
            drop(tx);
            while !gate_worker.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        while !ctrl.is_completed() {
            if ctrl.active.is_none() {
                ctrl.active = Some(ActiveJob {
                    cancel: Arc::new(AtomicBool::new(false)),
                    source_cancel: None,
                    processed_frames: Arc::new(AtomicU32::new(0)),
                    total_frames: 100,
                    rx,
                    worker: Some(handle),
                });
                break;
            }
        }
        // Wait until Finished event has been queued, while worker thread is still alive.
        std::thread::sleep(Duration::from_millis(25));
        let (updated, _) = ctrl.poll();
        assert!(updated);
        assert!(ctrl.is_completed());
        assert_eq!(
            ctrl.retired_workers.len(),
            1,
            "unfinished worker handle must be pushed to retired_workers instead of leaked"
        );
        gate.store(true, Ordering::Release);
    }
}
