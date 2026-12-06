//! Non-blocking scene-detection frame feed for the index verifier and cached-index fallback.
//!
//! - When the background index verifier is about to decode every frame sequentially, [`SceneTap`]
//!   lets the UI attach a [`SceneFrameConsumer`] in O(1) without blocking.
//! - [`NonBlockingSceneQueue`] decouples the verifier's decode thread from consumer processing via a
//!   bounded `sync_channel` and pooled frame buffers (`try_send` never blocks the verifier).
//! - For the isolated out-of-process verifier (`verify.rs`), downscaled frames stream over the
//!   child's `stderr` pipe in a compact binary framing format (`[u32 frame][u32 w][u32 h][bytes]`).
//! - When the index is already cached (verifier not running), [`SceneTap::attach`] returns `false`
//!   so callers fall back to [`CachedLumaSource`], which lazily opens a low-thread `BestSource`
//!   cached reader and extracts the native Y plane via `decode_planar_into` (zero RGB conversion).

#![forbid(unsafe_code)]

use crate::bestsource::{BestSourceOptions, BestSourceProvider, PlanarFrame};
use crate::ffi::win::{ThreadPriority, set_current_thread_eco_qos, set_current_thread_priority};
use crate::index_store::IndexStore;
use crate::provider::VideoProvider as _;
use crate::quick::QuickVideo;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::{self, JoinHandle};

/// Maximum queued downscaled frames (~2 MiB at 480x270) before `try_send` drops instead of
/// blocking the verifier.
const SCENE_QUEUE_CAPACITY: usize = 16;

/// Maximum single downscaled frame payload accepted from the helper pipe (4 MiB safety cap).
const MAX_SCENE_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// Streaming consumer for sequentially decoded luma frames during index verification.
///
/// Mirrors `app_core::scene_detection::SceneFrameConsumer` so `media` stays decoupled from
/// `app-core`. Returning `false` requests cooperative cancellation of the scene tap without
/// aborting index verification.
pub trait SceneFrameConsumer: Send {
    fn on_downscaled_y8(
        &mut self,
        frame_index: u32,
        y_plane: &[u8],
        width: usize,
        height: usize,
        stride: usize,
    ) -> bool;

    fn on_y8(
        &mut self,
        frame_index: u32,
        y_plane: &[u8],
        width: usize,
        height: usize,
        stride: usize,
    ) -> bool;

    fn on_y16(
        &mut self,
        frame_index: u32,
        y_plane: &[u16],
        width: usize,
        height: usize,
        stride: usize,
        bit_depth: u8,
    ) -> bool;

    fn finish(&mut self);
}

/// Fallback sequential luma frame reader when the index verifier is not running (cached index).
pub trait SceneFrameSource: Send {
    fn frame_count(&self) -> u32;
    fn width(&self) -> usize;
    fn height(&self) -> usize;
    fn read_luma_frame(&mut self, frame: u32, out_y8: &mut Vec<u8>) -> bool;
}

#[derive(Default)]
enum TapState {
    /// No verifier is running (e.g. cached index or closed video).
    #[default]
    Unavailable,
    /// Verifier has been scheduled and has not yet started decoding frame 0.
    Pending(Option<Box<dyn SceneFrameConsumer>>),
    /// Verifier has already claimed the tap (or started past frame 0).
    Started,
}

/// Thread-safe handoff slot between the UI / `HybridVideo` and the background index verifier.
#[derive(Default)]
pub struct SceneTap {
    state: Mutex<TapState>,
}

impl SceneTap {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Resets the slot when opening a new video (before deciding cached vs uncached).
    pub fn reset_for_new_video(&self) {
        *self.state.lock().unwrap_or_else(PoisonError::into_inner) = TapState::Unavailable;
    }

    /// Marks that an uncached index verifier is about to run and can accept a scene consumer.
    pub fn mark_verifier_pending(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if matches!(*state, TapState::Unavailable) {
            *state = TapState::Pending(None);
        }
    }

    /// Marks that no verifier will run for the current video (cached index).
    pub fn mark_verifier_unavailable(&self) {
        *self.state.lock().unwrap_or_else(PoisonError::into_inner) = TapState::Unavailable;
    }

    /// Attaches `consumer` to the pending index verifier without blocking.
    ///
    /// Returns `true` if the verifier accepted it, or `false` if no verifier is running (cached
    /// index) or the verifier has already progressed past frame 0.
    pub fn attach(&self, consumer: Box<dyn SceneFrameConsumer>) -> bool {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        match &mut *state {
            TapState::Pending(slot) => {
                *slot = Some(consumer);
                true
            }
            TapState::Unavailable | TapState::Started => false,
        }
    }

    /// Transitions the slot to `Started` and returns any attached consumer for the verifier pass.
    pub fn take_for_verifier(&self) -> Option<Box<dyn SceneFrameConsumer>> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let prev = std::mem::replace(&mut *state, TapState::Started);
        match prev {
            TapState::Pending(consumer) => consumer,
            TapState::Unavailable | TapState::Started => None,
        }
    }
}

struct QueuedFrame {
    frame_index: u32,
    width: usize,
    height: usize,
    y8: Vec<u8>,
}

/// Non-blocking bounded queue feeding a [`SceneFrameConsumer`] on a low-priority worker thread.
///
/// [`Self::push_downscaled_y8`] uses `try_send` and buffer recycling so it never blocks the
/// verifier decode thread and performs zero steady-state heap allocations.
pub struct NonBlockingSceneQueue {
    tx: Option<mpsc::SyncSender<QueuedFrame>>,
    recycle_rx: mpsc::Receiver<Vec<u8>>,
    cancelled: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl NonBlockingSceneQueue {
    /// Spawns a low-priority consumer thread owning `consumer`.
    pub fn spawn(mut consumer: Box<dyn SceneFrameConsumer>) -> io::Result<Self> {
        let (tx, rx) = mpsc::sync_channel::<QueuedFrame>(SCENE_QUEUE_CAPACITY);
        let (recycle_tx, recycle_rx) = mpsc::sync_channel::<Vec<u8>>(SCENE_QUEUE_CAPACITY);
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel_worker = Arc::clone(&cancelled);

        let worker = thread::Builder::new()
            .name("scene-feed-consumer".to_owned())
            .spawn(move || {
                let _ = set_current_thread_priority(ThreadPriority::BelowNormal);
                let _ = set_current_thread_eco_qos(true);
                while let Ok(frame) = rx.recv() {
                    let keep_going = consumer.on_downscaled_y8(
                        frame.frame_index,
                        &frame.y8,
                        frame.width,
                        frame.height,
                        frame.width,
                    );
                    let _ = recycle_tx.try_send(frame.y8);
                    if !keep_going {
                        cancel_worker.store(true, Ordering::Relaxed);
                        return;
                    }
                }
                if !cancel_worker.load(Ordering::Relaxed) {
                    consumer.finish();
                }
            })?;

        Ok(Self {
            tx: Some(tx),
            recycle_rx,
            cancelled,
            worker: Some(worker),
        })
    }

    /// Enqueues a downscaled Y8 frame without blocking. Returns `false` if the consumer cancelled.
    pub fn push_downscaled_y8(
        &mut self,
        frame_index: u32,
        y_plane: &[u8],
        width: usize,
        height: usize,
    ) -> bool {
        if self.cancelled.load(Ordering::Relaxed) {
            return false;
        }
        let Some(tx) = &self.tx else {
            return false;
        };
        let mut buf = self.recycle_rx.try_recv().unwrap_or_default();
        buf.clear();
        buf.extend_from_slice(y_plane);
        match tx.try_send(QueuedFrame {
            frame_index,
            width,
            height,
            y8: buf,
        }) {
            Ok(()) | Err(mpsc::TrySendError::Full(_)) => true,
            Err(mpsc::TrySendError::Disconnected(_)) => {
                self.cancelled.store(true, Ordering::Relaxed);
                false
            }
        }
    }

    /// Signals completion (or cancellation if `aborted` is `true`) and joins the consumer thread.
    pub fn finish(mut self, aborted: bool) {
        if aborted {
            self.cancelled.store(true, Ordering::Relaxed);
        }
        self.tx = None;
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for NonBlockingSceneQueue {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        self.tx = None;
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Writes one binary scene frame (`[u32 frame_idx][u32 width][u32 height][bytes]`) to `writer`.
pub fn write_scene_frame(
    writer: &mut impl Write,
    frame_index: u32,
    width: u32,
    height: u32,
    y_plane: &[u8],
) -> io::Result<()> {
    let mut header = [0u8; 12];
    header[0..4].copy_from_slice(&frame_index.to_le_bytes());
    header[4..8].copy_from_slice(&width.to_le_bytes());
    header[8..12].copy_from_slice(&height.to_le_bytes());
    writer.write_all(&header)?;
    writer.write_all(y_plane)
}

/// Reads one binary scene frame from `reader` into `buf`. Returns `Ok(None)` on clean EOF.
pub fn read_scene_frame(
    reader: &mut impl Read,
    buf: &mut Vec<u8>,
) -> io::Result<Option<(u32, usize, usize)>> {
    let mut header = [0u8; 12];
    let mut read = 0usize;
    while read < header.len() {
        match reader.read(&mut header[read..]) {
            Ok(0) if read == 0 => return Ok(None),
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated scene frame header",
                ));
            }
            Ok(n) => read += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    let frame_index = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
    let width = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
    let height = u32::from_le_bytes([header[8], header[9], header[10], header[11]]) as usize;
    let len = width
        .checked_mul(height)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "scene frame size overflow"))?;
    if len == 0 || len > MAX_SCENE_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid scene frame dimensions",
        ));
    }
    buf.resize(len, 0);
    reader.read_exact(buf)?;
    Ok(Some((frame_index, width, height)))
}

enum LazyReader {
    Unopened,
    BestSource {
        provider: BestSourceProvider,
        planar: PlanarFrame,
        rgba: Vec<u8>,
    },
    Quick {
        provider: QuickVideo,
        rgba: Vec<u8>,
    },
    Failed,
}

impl LazyReader {
    fn ensure_open(&mut self, path: &std::path::Path, store: Option<&IndexStore>, track: i32) {
        if !matches!(self, Self::Unopened) {
            return;
        }
        let mut opts = BestSourceOptions {
            track,
            threads: 2,
            ..BestSourceOptions::default()
        };
        if let Some(store) = store
            && let Ok(cache) = store.cache_for(path)
        {
            opts.cache = cache;
        }
        if let Ok(mut provider) = BestSourceProvider::open_cached_only(path, &opts) {
            provider.set_limits(32 * 1024 * 1024, 1);
            *self = Self::BestSource {
                provider,
                planar: PlanarFrame::default(),
                rgba: Vec::new(),
            };
            return;
        }
        if let Ok(provider) = QuickVideo::open(path, track, 2) {
            *self = Self::Quick {
                provider,
                rgba: Vec::new(),
            };
            return;
        }
        *self = Self::Failed;
    }

    fn decode_rgba_into(&mut self, frame: usize, out_rgba: &mut Vec<u8>) -> bool {
        match self {
            Self::BestSource { provider, .. } => {
                provider.decode_frame_into(frame, out_rgba).is_ok()
            }
            Self::Quick { provider, .. } => provider.decode_frame_into(frame, out_rgba).is_ok(),
            Self::Unopened | Self::Failed => false,
        }
    }
}

/// Fallback [`SceneFrameSource`] for cached-index videos (when no verifier pass is running).
///
/// Constructed cheaply on the UI thread with zero I/O; lazily opens a low-memory cached
/// `BestSource` reader on the background `scene-detect` thread and extracts native Y planes via
/// `decode_planar_into` without RGB conversion.
pub struct CachedLumaSource {
    path: PathBuf,
    store: Option<IndexStore>,
    track: i32,
    width: usize,
    height: usize,
    frame_count: u32,
    reader: LazyReader,
}

impl CachedLumaSource {
    /// Creates a lazy cached-luma source for `path`. Does not touch disk until `read_luma_frame`.
    #[must_use]
    pub fn new(
        path: PathBuf,
        store: Option<IndexStore>,
        track: i32,
        width: u32,
        height: u32,
        frame_count: u32,
    ) -> Self {
        Self {
            path,
            store,
            track,
            width: width as usize,
            height: height as usize,
            frame_count,
            reader: LazyReader::Unopened,
        }
    }

    fn ensure_open(&mut self) {
        self.reader
            .ensure_open(&self.path, self.store.as_ref(), self.track);
    }
}

/// Lazy sequential/seekable raw unsubtitled RGBA8 reader backed by `BestSource` / `QuickVideo`.
pub struct CachedRgbaSource {
    path: PathBuf,
    store: Option<IndexStore>,
    track: i32,
    width: u32,
    height: u32,
    frame_count: u32,
    reader: LazyReader,
}

impl CachedRgbaSource {
    /// Creates a lazy raw RGBA8 reader for `path`. Does not touch disk until `read_rgba_frame`.
    #[must_use]
    pub fn new(
        path: PathBuf,
        store: Option<IndexStore>,
        track: i32,
        width: u32,
        height: u32,
        frame_count: u32,
    ) -> Self {
        Self {
            path,
            store,
            track,
            width,
            height,
            frame_count,
            reader: LazyReader::Unopened,
        }
    }

    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    #[must_use]
    pub const fn frame_count(&self) -> u32 {
        self.frame_count
    }

    /// Decodes raw unsubtitled tightly-packed RGBA8 pixels (`width * height * 4`) into `out_rgba`.
    pub fn read_rgba_frame(&mut self, frame: u32, out_rgba: &mut Vec<u8>) -> bool {
        if frame >= self.frame_count || self.width == 0 || self.height == 0 {
            return false;
        }
        let Some(expected) = (self.width as usize)
            .checked_mul(self.height as usize)
            .and_then(|px| px.checked_mul(4))
        else {
            return false;
        };
        self.reader
            .ensure_open(&self.path, self.store.as_ref(), self.track);
        self.reader.decode_rgba_into(frame as usize, out_rgba) && out_rgba.len() == expected
    }
}

fn extract_luma_from_rgba(rgba: &[u8], out_y8: &mut Vec<u8>) {
    let pixels = rgba.len() / 4;
    out_y8.clear();
    out_y8.reserve(pixels);
    for px in rgba.as_chunks::<4>().0 {
        // Fast integer BT.601 luma approximation: (77*R + 150*G + 29*B + 128) >> 8.
        let y =
            (77u32 * u32::from(px[0]) + 150u32 * u32::from(px[1]) + 29u32 * u32::from(px[2]) + 128)
                >> 8;
        #[allow(clippy::cast_possible_truncation)]
        out_y8.push(y as u8);
    }
}

impl SceneFrameSource for CachedLumaSource {
    fn frame_count(&self) -> u32 {
        self.frame_count
    }

    fn width(&self) -> usize {
        self.width
    }

    fn height(&self) -> usize {
        self.height
    }

    fn read_luma_frame(&mut self, frame: u32, out_y8: &mut Vec<u8>) -> bool {
        if frame >= self.frame_count || self.width == 0 || self.height == 0 {
            return false;
        }
        let Some(expected_px) = self.width.checked_mul(self.height) else {
            return false;
        };
        self.ensure_open();
        let idx = frame as usize;
        match &mut self.reader {
            LazyReader::BestSource {
                provider,
                planar,
                rgba,
            } => {
                let fmt = provider.planar_format();
                // Prefer native planar Y (color_family 1 = Gray, 3 = YUV) to skip RGB conversion.
                let (pw, ph) = fmt.plane_dims[0];
                if (fmt.color_family == 1 || fmt.color_family == 3)
                    && pw as usize == self.width
                    && ph as usize == self.height
                    && provider.decode_planar_into(idx, planar).is_ok()
                {
                    let y_bytes = &planar.planes[0];
                    if fmt.bytes_per_sample == 1 && y_bytes.len() >= expected_px {
                        out_y8.clear();
                        out_y8.extend_from_slice(&y_bytes[..expected_px]);
                        return true;
                    }
                    if fmt.bytes_per_sample == 2
                        && let Some(expected_bytes) = expected_px.checked_mul(2)
                        && y_bytes.len() >= expected_bytes
                    {
                        let shift = u32::try_from((fmt.bits - 8).clamp(0, 8)).unwrap_or(0);
                        out_y8.clear();
                        out_y8.reserve(expected_px);
                        for pair in y_bytes[..expected_bytes].as_chunks::<2>().0 {
                            let sample = u16::from_le_bytes(*pair);
                            #[allow(clippy::cast_possible_truncation)]
                            out_y8.push((u32::from(sample) >> shift).min(255) as u8);
                        }
                        return true;
                    }
                }
                if provider.decode_frame_into(idx, rgba).is_err() {
                    return false;
                }
                extract_luma_from_rgba(rgba, out_y8);
                out_y8.len() == expected_px
            }
            LazyReader::Quick { provider, rgba } => {
                if provider.decode_frame_into(idx, rgba).is_err() {
                    return false;
                }
                extract_luma_from_rgba(rgba, out_y8);
                out_y8.len() == expected_px
            }
            LazyReader::Unopened | LazyReader::Failed => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    type RecordedFrames = Arc<Mutex<Vec<(u32, usize, usize, u8)>>>;

    struct CountingConsumer {
        frames: RecordedFrames,
        finished: Arc<AtomicBool>,
        stop_after: Option<u32>,
    }

    impl SceneFrameConsumer for CountingConsumer {
        fn on_downscaled_y8(
            &mut self,
            frame_index: u32,
            y_plane: &[u8],
            width: usize,
            height: usize,
            _stride: usize,
        ) -> bool {
            self.frames
                .lock()
                .unwrap()
                .push((frame_index, width, height, y_plane[0]));
            self.stop_after.is_none_or(|limit| frame_index < limit)
        }

        fn on_y8(&mut self, _: u32, _: &[u8], _: usize, _: usize, _: usize) -> bool {
            true
        }

        fn on_y16(&mut self, _: u32, _: &[u16], _: usize, _: usize, _: usize, _: u8) -> bool {
            true
        }

        fn finish(&mut self) {
            self.finished.store(true, Ordering::Relaxed);
        }
    }

    #[test]
    fn scene_tap_rejects_when_cached_or_already_started() {
        let tap = SceneTap::new();
        let make = || {
            Box::new(CountingConsumer {
                frames: Arc::default(),
                finished: Arc::default(),
                stop_after: None,
            }) as Box<dyn SceneFrameConsumer>
        };

        // Cached / unavailable -> returns false.
        assert!(!tap.attach(make()));

        // Pending verifier -> accepts consumer.
        tap.mark_verifier_pending();
        assert!(tap.attach(make()));

        // Verifier claims consumer and moves to Started.
        assert!(tap.take_for_verifier().is_some());

        // Late attach after verifier started -> returns false.
        assert!(!tap.attach(make()));
    }

    #[test]
    fn binary_scene_frame_round_trip() {
        let mut wire = Vec::new();
        write_scene_frame(&mut wire, 0, 4, 2, &[10, 20, 30, 40, 50, 60, 70, 80]).unwrap();
        write_scene_frame(&mut wire, 1, 4, 2, &[90; 8]).unwrap();

        let mut cursor = Cursor::new(wire);
        let mut buf = Vec::new();
        assert_eq!(
            read_scene_frame(&mut cursor, &mut buf).unwrap(),
            Some((0, 4, 2))
        );
        assert_eq!(buf, vec![10, 20, 30, 40, 50, 60, 70, 80]);
        assert_eq!(
            read_scene_frame(&mut cursor, &mut buf).unwrap(),
            Some((1, 4, 2))
        );
        assert_eq!(buf, vec![90; 8]);
        assert_eq!(read_scene_frame(&mut cursor, &mut buf).unwrap(), None);
    }

    #[test]
    fn non_blocking_queue_delivers_and_finishes_or_cancels() {
        let frames = Arc::new(Mutex::new(Vec::new()));
        let finished = Arc::new(AtomicBool::new(false));
        let consumer = Box::new(CountingConsumer {
            frames: Arc::clone(&frames),
            finished: Arc::clone(&finished),
            stop_after: None,
        });
        let mut q = NonBlockingSceneQueue::spawn(consumer).unwrap();
        assert!(q.push_downscaled_y8(0, &[42; 16], 4, 4));
        assert!(q.push_downscaled_y8(1, &[99; 16], 4, 4));
        q.finish(false);

        assert!(finished.load(Ordering::Relaxed));
        assert_eq!(*frames.lock().unwrap(), vec![(0, 4, 4, 42), (1, 4, 4, 99)]);
    }
}
