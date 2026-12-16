//! Background video decoding (instant index-free open with progressive exact seeking,
//! audio-first then video `BestSource` indexing, fallback with visible notices, and optional
//! idle-time sibling pre-indexing) + libass rendering worker.

use media::{
    AudioUpgradeStatus, HybridOptions, HybridVideo, IndexPhase, IndexStore, MediaError,
    PreindexHandle, PreindexProgress, UpgradeStatus, VideoInfo, VideoProvider,
};
use render::{AssSubRenderer, DeinterlaceField, HdrOutputMode};
use std::collections::VecDeque;
use std::collections::hash_map::DefaultHasher;
use std::fmt::Write as _;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlaybackDrive {
    Worker,
    Transport,
}

/// Resolves the effective deinterlace field order from user settings and decoded frame flags.
#[must_use]
pub const fn resolve_deinterlace_field(
    mode: settings::DeinterlaceMode,
    props: &media::VideoFrameProps,
) -> DeinterlaceField {
    match mode {
        settings::DeinterlaceMode::Off => DeinterlaceField::Off,
        settings::DeinterlaceMode::TopFieldFirst => DeinterlaceField::TopFieldFirst,
        settings::DeinterlaceMode::BottomFieldFirst => DeinterlaceField::BottomFieldFirst,
        settings::DeinterlaceMode::Auto => {
            if props.interlaced_frame {
                if props.top_field_first {
                    DeinterlaceField::TopFieldFirst
                } else {
                    DeinterlaceField::BottomFieldFirst
                }
            } else {
                DeinterlaceField::Off
            }
        }
    }
}

/// Commands sent from the UI thread to the background media/render worker.
pub enum PlayerCmd {
    OpenVideo {
        path: PathBuf,
        open_id: u64,
        cancel: Arc<AtomicBool>,
    },
    OpenVideoTrack {
        path: PathBuf,
        track: i32,
        open_id: u64,
        cancel: Arc<AtomicBool>,
    },
    LoadAssMemory(String),
    ReplaceEventsRaw(String),
    LoadAssScript(Arc<ass_core::ScriptFile>, Option<(usize, String)>),
    EditAssText(Option<(usize, String)>),
    AssSlotUpdated,
    LoadAssFile(PathBuf),
    SeekFrame(usize),
    PlaybackFrame(usize),
    RequestFrame {
        target: usize,
        playback: bool,
        request: u64,
    },
    StepFrame(isize),
    NextKeyframe,
    PrevKeyframe,
    SetPlaying(bool),
    SetLoop(bool),
    SetHdrMode(settings::HdrDisplayMode),
    SetDeinterlaceMode(settings::DeinterlaceMode),
    SetDisplayRotationOverride(Option<i32>),
    SnapshotCleanSwRgba {
        frame: usize,
        reply: mpsc::SyncSender<Option<(u32, u32, Vec<u8>)>>,
    },
    DisableHardware,
    SetFrameCacheBudgetMb(u64),
    PrefetchFrame(usize),
    UpdateIndexSettings {
        idle_preindex_siblings: bool,
        index_cache_max_mb: u64,
    },
    FrameSlotAvailable,
    Shutdown,
}

/// Decoded and subtitle-blended RGBA frame ready for `wgpu` texture upload.
pub struct ReadyFrame {
    pub generation: u64,
    pub request: u64,
    pub frame_index: usize,
    pub pts_ms: i64,
    pub source_pts: Option<i64>,
    pub exact: bool,
    pub width: u32,
    pub height: u32,
    /// RGBA8 for software frames, or packed Y and UV for hardware frames.
    pub rgba: Vec<u8>,
    pub preview_image: Option<Arc<egui::ColorImage>>,
    pub yuv: Option<ReadyYuv>,
    pub decode_ms: f32,
    pub render_ms: f32,
}

impl ReadyFrame {
    /// Returns the flat packed Y+UV slice if backed by `curr_planes` or `rgba` (empty for
    /// split zero-copy `hw_frame`; prefer [`Self::yuv_plane_slices`]).
    pub(crate) fn hw_plane_bytes(&self) -> &[u8] {
        if let Some(curr) = self.yuv.as_ref().and_then(|y| y.curr_planes.as_deref()) {
            curr.as_slice()
        } else {
            &self.rgba
        }
    }

    /// Borrows `(Y, UV)` plane slices without copying row padding (`raw_slice()` + `stride()`).
    pub(crate) fn yuv_plane_slices(&self) -> Option<[&[u8]; 2]> {
        let yuv = self.yuv.as_ref()?;
        let len_y = (yuv.strides[0] as usize).checked_mul(self.height as usize)?;
        resolve_hw_plane_slices(yuv.hw_frame.as_deref(), Some(self.hw_plane_bytes()), len_y)
    }

    pub(crate) fn software_rgba(&self) -> &[u8] {
        if self.rgba.is_empty()
            && let Some(image) = &self.preview_image
        {
            return bytemuck::cast_slice(image.pixels());
        }
        &self.rgba
    }

    pub(crate) fn into_buffer(mut self) -> Option<Vec<u8>> {
        if !self.rgba.is_empty() {
            return Some(self.rgba);
        }
        if let Some(yuv) = self.yuv.take()
            && let Some(curr) = yuv.curr_planes
            && let Ok(vec) = Arc::try_unwrap(curr)
        {
            return Some(vec);
        }
        // `egui 0.38` encapsulates `ColorImage::pixels` without `into_pixels`, so
        // preview-image-only frames cannot unwrap their backing `Vec<u8>`.
        let _ = self.preview_image;
        None
    }
}

pub(crate) fn resolve_hw_plane_slices<'a>(
    hw: Option<&'a media::OwnedDisplayFrame>,
    flat: Option<&'a [u8]>,
    len_y: usize,
) -> Option<[&'a [u8]; 2]> {
    if let Some(owned) = hw {
        return Some([owned.planes[0].raw_slice(), owned.planes[1].raw_slice()]);
    }
    let (y, uv) = flat?.split_at_checked(len_y)?;
    Some([y, uv])
}

pub(crate) fn prepare_preview_image(
    rgba: &mut Vec<u8>,
    width: u32,
    height: u32,
) -> Option<Arc<egui::ColorImage>> {
    let expected = media::checked_rgba_frame_bytes(width, height).ok()?;
    if rgba.len() != expected {
        return None;
    }
    let size = [width as usize, height as usize];
    if rgba.as_chunks::<4>().0.iter().all(|p| p[3] == u8::MAX) {
        match bytemuck::allocation::try_cast_vec(std::mem::take(rgba)) {
            Ok(pixels) => return Some(Arc::new(egui::ColorImage::new(size, pixels))),
            Err((_, buffer)) => *rgba = buffer,
        }
    }
    Some(Arc::new(egui::ColorImage::from_rgba_unmultiplied(
        size, rgba,
    )))
}

/// Layout of the packed Y and UV planes, HDR/deinterlace metadata, and the subtitle overlay.
#[derive(Clone)]
pub struct ReadyYuv {
    pub depth: u32,
    pub strides: [u32; 2],
    pub color: render::yuv::Color,
    pub props: media::VideoFrameProps,
    pub hdr_output: HdrOutputMode,
    pub deinterlace: DeinterlaceField,
    pub hw_frame: Option<Arc<media::OwnedDisplayFrame>>,
    pub hw_prev: Option<Arc<media::OwnedDisplayFrame>>,
    pub hw_next: Option<Arc<media::OwnedDisplayFrame>>,
    pub curr_planes: Option<Arc<Vec<u8>>>,
    pub prev_planes: Option<Arc<Vec<u8>>>,
    pub next_planes: Option<Arc<Vec<u8>>>,
    pub overlay: Option<Arc<render::SubtitleOverlay>>,
}

impl ReadyYuv {
    pub(crate) fn prev_plane_slices(&self, height: u32) -> Option<[&[u8]; 2]> {
        let len_y = (self.strides[0] as usize).checked_mul(height as usize)?;
        resolve_hw_plane_slices(
            self.hw_prev.as_deref(),
            self.prev_planes.as_deref().map(Vec::as_slice),
            len_y,
        )
    }

    pub(crate) fn next_plane_slices(&self, height: u32) -> Option<[&[u8]; 2]> {
        let len_y = (self.strides[0] as usize).checked_mul(height as usize)?;
        resolve_hw_plane_slices(
            self.hw_next.as_deref(),
            self.next_planes.as_deref().map(Vec::as_slice),
            len_y,
        )
    }
}

/// Events emitted by the background worker to the UI thread.
pub enum PlayerEvent {
    IndexingProgress {
        current: i64,
        total: i64,
    },
    IndexingCancelled,
    VideoReady {
        info: VideoInfo,
        file_name: String,
    },
    VideoTracks {
        entries: Vec<app_core::media::VideoTrackInfo>,
        active_stream_index: Option<i32>,
    },
    VideoDisplayRotation(i32),
    /// Background frame-exact index progress (`phase`, `eta_secs` once estimable).
    ExactIndexing {
        phase: IndexPhase,
        fraction: f32,
        eta_secs: Option<u64>,
    },
    /// The frame-exact video provider took over; frame count/timestamps/keyframes may be refined.
    PacketReady {
        info: VideoInfo,
        position: (i64, u32),
    },
    VerifiedFrameNumbersChanged,
    ExactReady {
        info: VideoInfo,
        timeline_unchanged: bool,
        position: Option<(i64, u32)>,
    },
    /// Background audio index finished (or no audio track exists).
    ExactAudioReady,
    /// Background audio indexing failed; surfaced visibly to the user.
    ExactAudioFailed(String),
    /// The frame-exact video index could not be built; seeking stays on fallback.
    ExactIndexFailed(String),
    /// Visible notice whenever a provider falls back (Quick -> FFMS2 or `BestSource` -> fallback).
    ProviderNotice(String),
    HardwareFallback(String),
    /// Idle-time sibling pre-indexing status (`None` when cleared/inactive).
    PreindexStatus(Option<PreindexProgress>),
    Frame(ReadyFrame),
    PlaybackEnded,
    AssError(String),
    Error(String),
}

#[derive(Default)]
enum PendingAssEdit {
    #[default]
    None,
    Edit(Option<(usize, String)>),
}

enum PendingAssSnapshot {
    Memory(String),
    Script(Arc<ass_core::ScriptFile>, Option<(usize, String)>),
}

#[derive(Default)]
struct PendingAssState {
    snapshot: Option<PendingAssSnapshot>,
    events_raw: Option<String>,
    last_events_epoch: Option<u64>,
    trailing_edit: PendingAssEdit,
    notified: bool,
    min_snapshot_generation: u64,
    snapshot_failed: bool,
}

impl PendingAssState {
    fn accepts_overlay(&self, generation: u64) -> bool {
        !self.notified && !self.snapshot_failed && generation >= self.min_snapshot_generation
    }
}

type PendingAssSlot = Arc<Mutex<PendingAssState>>;

type FrameArrivalSlot = Arc<(Mutex<(Option<usize>, u64)>, Condvar)>;

/// Handle to the background video + subtitle worker thread.
pub struct VideoPlayerHandle {
    cmd_tx: mpsc::Sender<PlayerCmd>,
    evt_rx: mpsc::Receiver<PlayerEvent>,
    recycle_tx: mpsc::Sender<Vec<u8>>,
    latest_open_id: Arc<AtomicU64>,
    active_cancel: Mutex<Option<Arc<AtomicBool>>>,
    activity: Arc<media::verify_scheduler::VerifyActivity>,
    queued_frames: Arc<AtomicUsize>,
    frame_arrival: FrameArrivalSlot,
    pending_ass: PendingAssSlot,
    worker_dead_reported: AtomicBool,
    join_handle: Option<JoinHandle<()>>,
}

/// Maps configured `settings.video.provider` preference to [`HybridVideo`]'s fast-open backend.
#[must_use]
pub(crate) const fn fast_open_for_video_provider(
    provider: crate::ProviderPreference,
) -> media::FastOpen {
    match provider {
        crate::ProviderPreference::BestSource => media::FastOpen::Quick,
        crate::ProviderPreference::FfmpegSource => media::FastOpen::Ffms2,
    }
}

impl VideoPlayerHandle {
    /// Spawns the worker thread with an initial ASS script, index preferences, and repaint callback.
    pub fn spawn(
        initial_ass: String,
        idle_preindex_siblings: bool,
        index_cache_max_mb: u64,
        ctx: egui::Context,
    ) -> anyhow::Result<Self> {
        Self::spawn_with_prefs(
            initial_ass,
            idle_preindex_siblings,
            index_cache_max_mb,
            ctx,
            false,
            false,
            PlaybackDrive::Worker,
            0,
            true,
        )
    }

    #[allow(dead_code)]
    pub(crate) fn spawn_inner(
        initial_ass: String,
        idle_preindex_siblings: bool,
        index_cache_max_mb: u64,
        ctx: egui::Context,
        hardware: bool,
        instant_open: bool,
        playback_drive: PlaybackDrive,
    ) -> anyhow::Result<Self> {
        Self::spawn_with_prefs(
            initial_ass,
            idle_preindex_siblings,
            index_cache_max_mb,
            ctx,
            hardware,
            instant_open,
            playback_drive,
            0,
            hardware,
        )
    }

    #[allow(clippy::too_many_arguments, clippy::fn_params_excessive_bools)]
    pub(crate) fn spawn_with_prefs(
        initial_ass: String,
        idle_preindex_siblings: bool,
        index_cache_max_mb: u64,
        ctx: egui::Context,
        hardware: bool,
        instant_open: bool,
        playback_drive: PlaybackDrive,
        worker_threads: u32,
        hw_accel_d3d11va: bool,
    ) -> anyhow::Result<Self> {
        Self::spawn_with_prefs_and_provider(
            initial_ass,
            idle_preindex_siblings,
            index_cache_max_mb,
            ctx,
            hardware,
            instant_open,
            playback_drive,
            worker_threads,
            hw_accel_d3d11va,
            crate::ProviderPreference::BestSource,
        )
    }

    #[allow(clippy::too_many_arguments, clippy::fn_params_excessive_bools)]
    pub(crate) fn spawn_with_prefs_and_provider(
        initial_ass: String,
        idle_preindex_siblings: bool,
        index_cache_max_mb: u64,
        ctx: egui::Context,
        hardware: bool,
        instant_open: bool,
        playback_drive: PlaybackDrive,
        worker_threads: u32,
        hw_accel_d3d11va: bool,
        video_provider: crate::ProviderPreference,
    ) -> anyhow::Result<Self> {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (evt_tx, evt_rx) = mpsc::channel();
        let (recycle_tx, recycle_rx) = mpsc::channel();
        let latest_open_id = Arc::new(AtomicU64::new(0));
        let activity = Arc::new(media::verify_scheduler::VerifyActivity::default());
        let worker_activity = Arc::clone(&activity);
        let queued_frames = Arc::new(AtomicUsize::new(0));
        let frame_arrival: FrameArrivalSlot = Arc::new((Mutex::new((None, 0)), Condvar::new()));
        let pending_ass = Arc::new(Mutex::new(PendingAssState::default()));

        let open_id_clone = Arc::clone(&latest_open_id);
        let queued_clone = Arc::clone(&queued_frames);
        let arrival_clone = Arc::clone(&frame_arrival);
        let pending_ass_clone = Arc::clone(&pending_ass);

        let join_handle = thread::Builder::new()
            .name("hlouis-video-worker".to_owned())
            .spawn(move || {
                worker_loop(
                    &cmd_rx,
                    &evt_tx,
                    &recycle_rx,
                    &open_id_clone,
                    &queued_clone,
                    &arrival_clone,
                    &pending_ass_clone,
                    &initial_ass,
                    idle_preindex_siblings,
                    index_cache_max_mb,
                    &ctx,
                    hardware && hw_accel_d3d11va,
                    instant_open,
                    playback_drive,
                    worker_activity,
                    worker_threads,
                    hw_accel_d3d11va,
                    video_provider,
                );
            })
            .map_err(|err| anyhow::anyhow!("failed to spawn video worker thread: {err}"))?;

        Ok(Self {
            cmd_tx,
            evt_rx,
            recycle_tx,
            latest_open_id,
            active_cancel: Mutex::new(None),
            queued_frames,
            frame_arrival,
            activity,
            pending_ass,
            worker_dead_reported: AtomicBool::new(false),
            join_handle: Some(join_handle),
        })
    }

    /// Opens a new video with its own cancellation token and monotonic open ID,
    /// cancelling any in-flight indexing from an earlier open request.
    pub fn open_video(&self, path: PathBuf) -> Result<(), String> {
        self.open_video_track(path, -1)
    }

    /// Opens a specific video stream (`track >= 0`, or `-1` for default) and cancels prior opens.
    pub fn open_video_track(&self, path: PathBuf, track: i32) -> Result<(), String> {
        let open_id = self.latest_open_id.fetch_add(1, Ordering::AcqRel) + 1;
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let mut guard = self
                .active_cancel
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(prev) = guard.replace(Arc::clone(&cancel)) {
                prev.store(true, Ordering::Release);
            }
        }
        if track < 0 {
            self.send(PlayerCmd::OpenVideo {
                path,
                open_id,
                cancel,
            })
        } else {
            self.send(PlayerCmd::OpenVideoTrack {
                path,
                track,
                open_id,
                cancel,
            })
        }
    }

    pub(crate) fn snapshot_overlay_current(&self, generation: u64) -> bool {
        self.pending_ass
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .accepts_overlay(generation)
    }

    /// Queues an ASS text snapshot into the bounded latest-overwrite slot.
    pub fn queue_ass_memory(&self, text: String) -> Result<(), String> {
        let (should_notify, displaced) = {
            let mut guard = self
                .pending_ass
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let old_snap = guard.snapshot.replace(PendingAssSnapshot::Memory(text));
            let old_events = guard.events_raw.take();
            let old_edit = std::mem::take(&mut guard.trailing_edit);
            let notify = !guard.notified;
            guard.notified = true;
            (notify, (old_snap, old_events, old_edit))
        };
        drop(displaced);
        if should_notify {
            self.send(PlayerCmd::AssSlotUpdated)?;
        }
        Ok(())
    }

    /// Queues an `[Events]`-only raw ASS payload into the bounded latest-overwrite slot so the
    /// worker can update events via `AssSubRenderer::replace_events_raw` without re-copying
    /// `[Fonts]`/`[Graphics]` or destroying the loaded `ASS_Track`.
    ///
    /// Preserves any unconsumed full snapshot already waiting in the slot so header/style/font
    /// changes are applied first, followed by this events payload.
    pub fn queue_ass_events_raw(&self, events_text: String) -> Result<(), String> {
        self.queue_ass_events_raw_inner(events_text, None)
    }

    /// Epoch-guarded events-only ASS update (`replace_events_raw`), preserving
    /// `renderer_track_matches_script_header` and avoiding `[Fonts]` re-serialization.
    pub fn queue_ass_events_raw_with_epoch(
        &self,
        events_raw: String,
        epoch: u64,
    ) -> Result<(), String> {
        self.queue_ass_events_raw_inner(events_raw, Some(epoch))
    }

    fn queue_ass_events_raw_inner(
        &self,
        events_text: String,
        epoch: Option<u64>,
    ) -> Result<(), String> {
        let (should_notify, displaced) = {
            let mut guard = self
                .pending_ass
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(ep) = epoch {
                if guard.last_events_epoch.is_some_and(|last| ep <= last) {
                    return Ok(());
                }
                guard.last_events_epoch = Some(ep);
            }
            let old_events = guard.events_raw.replace(events_text);
            let old_edit = std::mem::take(&mut guard.trailing_edit);
            let notify = !guard.notified;
            guard.notified = true;
            (notify, (old_events, old_edit))
        };
        drop(displaced);
        if should_notify {
            self.send(PlayerCmd::AssSlotUpdated)?;
        }
        Ok(())
    }

    /// Queues an ASS script snapshot into the bounded latest-overwrite slot without deep-cloning
    /// the script when callers already hold an [`Arc<ass_core::ScriptFile>`].
    pub fn queue_ass_script_arc(
        &self,
        script: Arc<ass_core::ScriptFile>,
        edit: Option<(usize, String)>,
    ) -> Result<(), String> {
        let (should_notify, displaced) = {
            let mut guard = self
                .pending_ass
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let old_snap = guard
                .snapshot
                .replace(PendingAssSnapshot::Script(script, edit));
            let old_events = guard.events_raw.take();
            let old_edit = std::mem::take(&mut guard.trailing_edit);
            let notify = !guard.notified;
            guard.notified = true;
            (notify, (old_snap, old_events, old_edit))
        };
        drop(displaced);
        if should_notify {
            self.send(PlayerCmd::AssSlotUpdated)?;
        }
        Ok(())
    }

    /// Queues an ASS script snapshot into the bounded latest-overwrite slot, cloning the script
    /// outside the slot mutex so the lock is held only for an O(1) pointer swap.
    pub fn queue_ass_script(
        &self,
        script: &ass_core::ScriptFile,
        edit: Option<(usize, String)>,
    ) -> Result<(), String> {
        self.queue_ass_script_arc(Arc::new(script.clone()), edit)
    }

    /// Queues a lightweight single-line ASS edit into the bounded latest-overwrite slot.
    pub fn queue_ass_edit(&self, edit: Option<(usize, String)>) -> Result<(), String> {
        let (should_notify, displaced) = {
            let mut guard = self
                .pending_ass
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let old_edit = if guard.events_raw.is_none()
                && let Some(PendingAssSnapshot::Script(_, prev_edit)) = &mut guard.snapshot
            {
                PendingAssEdit::Edit(std::mem::replace(prev_edit, edit))
            } else {
                std::mem::replace(&mut guard.trailing_edit, PendingAssEdit::Edit(edit))
            };
            let notify = !guard.notified;
            guard.notified = true;
            (notify, old_edit)
        };
        drop(displaced);
        if should_notify {
            self.send(PlayerCmd::AssSlotUpdated)?;
        }
        Ok(())
    }

    /// Sends a command to the worker thread, returning an error if the worker has exited.
    pub fn send(&self, cmd: PlayerCmd) -> Result<(), String> {
        self.cmd_tx
            .send(cmd)
            .map_err(|_| "video worker thread is no longer running".to_owned())
    }

    /// Non-blocking receive of pending worker events, surfacing unexpected worker exit once.
    pub fn drain_events(&self) -> Vec<PlayerEvent> {
        let mut out = Vec::new();
        loop {
            match self.evt_rx.try_recv() {
                Ok(evt) => out.push(evt),
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    if !self.worker_dead_reported.swap(true, Ordering::AcqRel) {
                        out.push(PlayerEvent::Error(
                            "video worker thread terminated unexpectedly".to_owned(),
                        ));
                    }
                    break;
                }
            }
        }
        out
    }

    /// Releases `count` buffered frame slots back to the worker lookahead budget.
    pub fn release_frame_slots(&self, count: usize) {
        if count == 0 {
            return;
        }
        let released_full_queue = self
            .queued_frames
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                Some(v.saturating_sub(count))
            })
            .is_ok_and(|old| {
                old >= MAX_QUEUED_FRAMES && old.saturating_sub(count) < MAX_QUEUED_FRAMES
            });
        if released_full_queue {
            // Wake a paused transport whose latest request was deferred.
            let _ = self.cmd_tx.send(PlayerCmd::FrameSlotAvailable);
        }
    }

    /// Returns a consumed RGBA frame buffer to the worker pool to avoid OS page-fault reallocations.
    pub fn recycle_buffer(&self, buf: Vec<u8>) {
        let _ = self.recycle_tx.send(buf);
    }

    pub(crate) fn note_activity(&self) {
        self.activity.note();
    }

    /// Updates the paused frame & `BestSource` decode cache budget in megabytes (`#91`).
    pub fn set_frame_cache_max_mb(&self, max_mb: u64) -> Result<(), String> {
        self.send(PlayerCmd::SetFrameCacheBudgetMb(max_mb))
    }

    /// Disables D3D11VA hardware output on the worker after GPU preview fallback (`H14-07`/`H13-10`).
    pub fn disable_hardware(&self) -> Result<(), String> {
        self.send(PlayerCmd::DisableHardware)
    }

    /// Applies or clears a manual clockwise display rotation override (`0/90/180/270` degrees).
    pub fn set_display_rotation_override(&self, rotation_deg: Option<i32>) -> Result<(), String> {
        self.send(PlayerCmd::SetDisplayRotationOverride(rotation_deg))
    }

    /// Returns an un-subtitled, tone-mapped, and software-deinterlaced RGBA8 frame from the
    /// worker's clean paused cache or an off-UI-thread software decode (`Opus #49`).
    #[must_use]
    pub fn snapshot_clean_sw_rgba(&self, frame: usize) -> Option<(u32, u32, Vec<u8>)> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send(PlayerCmd::SnapshotCleanSwRgba { frame, reply: tx })
            .ok()?;
        rx.recv_timeout(Duration::from_secs(5)).ok().flatten()
    }

    /// Hints the worker to lazily warm `target` into `clean_paused_cache` while idle (`#174`).
    pub fn prefetch_frame(&self, target: usize) -> Result<(), String> {
        self.send(PlayerCmd::PrefetchFrame(target))
    }

    /// Waits up to `timeout` on the frame-arrival condvar for `(target, request >= min_request)`
    /// so `seek_and_present_frame` avoids flashing a stale frame before audio starts (`#174`).
    #[must_use]
    pub fn wait_frame_arrival(&self, target: usize, min_request: u64, timeout: Duration) -> bool {
        let (lock, cvar) = &*self.frame_arrival;
        let guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
        let (guard, _) = cvar
            .wait_timeout_while(guard, timeout, |&mut (idx, req)| {
                !(idx == Some(target) && req >= min_request)
            })
            .unwrap_or_else(PoisonError::into_inner);
        guard.0 == Some(target) && guard.1 >= min_request
    }

    /// Signals cancellation for the currently active indexing operation (if any).
    pub fn cancel_indexing(&self) {
        let guard = self
            .active_cancel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cancel) = guard.as_ref() {
            cancel.store(true, Ordering::Release);
        }
    }
}

impl Drop for VideoPlayerHandle {
    fn drop(&mut self) {
        self.cancel_indexing();
        let _ = self.cmd_tx.send(PlayerCmd::Shutdown);
        if let Some(handle) = self.join_handle.take() {
            crate::reaper::retire_join(handle);
        }
    }
}

const MAX_QUEUED_FRAMES: usize = 3;
const EXACT_POLL_INTERVAL: Duration = Duration::from_millis(250);
const PREINDEX_IDLE_COOLDOWN: Duration = Duration::from_millis(500);
const MAX_POOLED_BUFFERS_PLAYING: usize = 4;
const MAX_POOLED_BUFFERS_PAUSED: usize = 1;
const DEFAULT_CLEAN_PAUSED_BYTES: usize = 64 * 1024 * 1024;
const MIN_CLEAN_PAUSED_BYTES: usize = 32 * 1024 * 1024;
const MAX_CLEAN_PAUSED_BYTES_LIMIT: usize = 4096 * 1024 * 1024;
const MAX_HARDWARE_LOOKAHEAD: usize = 4;
// BestSource keeps 100 MiB of decoded frames by default. With room for the
// displayed frame too, pausing after prefetch can reuse its readback.
const HARDWARE_READBACK_WINDOW_BYTES: u64 = 100 * 1024 * 1024;
// Bound software BWDIF planar history strictly within <= 18 MiB (3x 1080p RGB8 = 18,662,400 B).
const SW_TEMPORAL_RING_MAX_BYTES: usize = 18 * 1024 * 1024;

fn clamp_frame_cache_bytes(max_mb: u64) -> usize {
    let mb = max_mb.clamp(32, 4096);
    usize::try_from(mb)
        .unwrap_or(256)
        .saturating_mul(1024 * 1024)
        .clamp(MIN_CLEAN_PAUSED_BYTES, MAX_CLEAN_PAUSED_BYTES_LIMIT)
}

fn hardware_lookahead_limit(budget: u64, frame_bytes: usize) -> usize {
    let frame_bytes = frame_bytes.max(1) as u64;
    let host_limit = (HARDWARE_READBACK_WINDOW_BYTES / frame_bytes).saturating_sub(1);
    let adapter_limit = budget / frame_bytes;
    usize::try_from(host_limit.min(adapter_limit.max(1)))
        .unwrap_or(usize::MAX)
        .min(MAX_HARDWARE_LOOKAHEAD)
}

struct CleanPausedFrame {
    frame_index: usize,
    source_pts: Option<i64>,
    pts_ms: i64,
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    yuv: Option<ReadyYuv>,
}

impl CleanPausedFrame {
    fn byte_len(&self) -> usize {
        let main = if let Some(yuv) = self.yuv.as_ref() {
            if let Some(hw) = yuv.hw_frame.as_ref() {
                hw.byte_len()
            } else {
                yuv.curr_planes
                    .as_ref()
                    .map_or(self.rgba.len(), |a| a.len())
            }
        } else {
            self.rgba.len()
        };
        let prev = self.yuv.as_ref().map_or(0, |y| {
            y.hw_prev.as_deref().map_or_else(
                || y.prev_planes.as_ref().map_or(0, |a| a.len()),
                media::OwnedDisplayFrame::byte_len,
            )
        });
        let next = self.yuv.as_ref().map_or(0, |y| {
            y.hw_next.as_deref().map_or_else(
                || y.next_planes.as_ref().map_or(0, |a| a.len()),
                media::OwnedDisplayFrame::byte_len,
            )
        });
        main.saturating_add(prev).saturating_add(next)
    }
}

#[derive(Clone)]
struct CachedHwPlanes {
    frame_index: usize,
    width: u32,
    height: u32,
    depth: u32,
    strides: [u32; 2],
    hw: Option<Arc<media::OwnedDisplayFrame>>,
    data: Arc<Vec<u8>>,
}

impl CachedHwPlanes {
    fn from_ready(frame: &ReadyFrame, yuv: &ReadyYuv) -> Self {
        let data = yuv
            .curr_planes
            .as_ref()
            .map_or_else(|| Arc::new(frame.rgba.clone()), Arc::clone);
        Self {
            frame_index: frame.frame_index,
            width: frame.width,
            height: frame.height,
            depth: yuv.depth,
            strides: yuv.strides,
            hw: yuv.hw_frame.as_ref().map(Arc::clone),
            data,
        }
    }
}

struct SwRgbFrame {
    frame_index: usize,
    width: u32,
    height: u32,
    channels: [Vec<u8>; 3],
}

impl SwRgbFrame {
    fn byte_len(&self) -> usize {
        self.channels.iter().map(Vec::len).sum()
    }
}

struct DecodedSwMeta {
    pts_ms: i64,
    source_pts: Option<i64>,
    width: u32,
    height: u32,
    exact: bool,
    decode_ms: f32,
}

#[allow(clippy::struct_excessive_bools)]
struct WorkerState {
    video: Option<HybridVideo>,
    current_video_path: Option<PathBuf>,
    last_exact_report: Instant,
    /// The audio index outcome (ready / no audio / failed) was already sent to the UI.
    audio_reported: bool,
    renderer: Option<AssSubRenderer>,
    renderer_track_matches_script_header: bool,
    loaded_script_header_hash: Option<u64>,
    pending_renderer_rx: Option<mpsc::Receiver<Result<AssSubRenderer, String>>>,
    ass_script: AssContent,
    pending_ass: PendingAssSlot,
    subtitle_redraw_pending: bool,
    instant_open: bool,
    playback_drive: PlaybackDrive,
    activity: Arc<media::verify_scheduler::VerifyActivity>,
    displayed_pts: Option<i64>,
    displayed_pts_ns: Option<i64>,
    displayed_exact: bool,
    current_frame: usize,
    playing: bool,
    loop_playback: bool,
    generation: u64,
    frame_request: u64,
    deferred_frame: Option<(usize, bool)>,
    buffer_pool: Vec<Vec<u8>>,
    hardware: bool,
    hardware_failed: bool,
    worker_threads: u32,
    hw_accel_d3d11va: bool,
    video_provider: crate::ProviderPreference,
    hdr_mode: settings::HdrDisplayMode,
    deinterlace_mode: settings::DeinterlaceMode,
    display_rotation_deg: i32,
    manual_rotation_override: Option<i32>,
    sar: (u32, u32),
    hw_prior_plane: Option<CachedHwPlanes>,
    hw_prev_plane: Option<CachedHwPlanes>,
    sw_temporal_ring: VecDeque<SwRgbFrame>,
    // Output plane, spatial input plane, and one reusable packed next frame.
    sw_deint_scratch: [Vec<u8>; 3],
    sw_next: Option<(usize, i64, media::VideoFrameProps)>,
    lookahead: VecDeque<ReadyFrame>,
    lookahead_limit: usize,
    clean_paused_cache: VecDeque<CleanPausedFrame>,
    frame_cache_max_bytes: usize,
    pending_prefetch: Option<usize>,
    frame_arrival: Option<FrameArrivalSlot>,
    idle_preindex_siblings: bool,
    index_cache_max_mb: u64,
    preindex: Option<PreindexHandle>,
    preindex_attempted: bool,
    last_preindex_report: Instant,
    last_decode_at: Option<Instant>,
}

enum AssContent {
    Script(Arc<ass_core::ScriptFile>, Option<(usize, String)>),
    Memory(String),
    File(PathBuf),
    WithEventsOverride {
        base: Box<AssContent>,
        events_raw: String,
    },
}

impl AssContent {
    fn has_events_in(&self, check: RawWindowCheck) -> bool {
        match self {
            Self::Script(script, _) => script.events().any(|ev| {
                ev.kind() == ass_core::EventKind::Dialogue
                    && check.matches(ev.start().as_ms(), ev.end().as_ms())
            }),
            Self::Memory(text) => raw_ass_lines_have_events(text.lines(), check, false),
            Self::WithEventsOverride { events_raw, .. } => {
                raw_ass_lines_have_events(events_raw.lines(), check, true)
            }
            Self::File(path) => {
                const MAX_SCAN_BYTES: u64 = 4 * 1024 * 1024;
                let Ok(meta) = std::fs::metadata(path) else {
                    return true;
                };
                if meta.len() > MAX_SCAN_BYTES {
                    return true;
                }
                let Ok(text) = std::fs::read_to_string(path) else {
                    return true;
                };
                raw_ass_lines_have_events(text.lines(), check, false)
            }
        }
    }

    fn has_events_within(&self, window_ms: u64) -> bool {
        self.has_events_in(RawWindowCheck::Within(window_ms))
    }

    fn has_events_at(&self, pts_ms: i64) -> bool {
        let target_ms = u64::try_from(pts_ms.max(0)).unwrap_or(0);
        self.has_events_in(RawWindowCheck::At(target_ms))
    }

    fn parse_into_script(&self) -> Result<ass_core::ScriptFile, String> {
        match self {
            Self::Script(script, cur_edit) => {
                let mut cloned = (**script).clone();
                if let Some((idx, txt)) = cur_edit
                    && let Some(ev) = cloned
                        .events_section_mut()
                        .and_then(|sec| sec.get_event_mut(*idx))
                {
                    ev.set_text(txt);
                }
                Ok(cloned)
            }
            Self::Memory(text) => {
                let parsed = ass_core::parse_ass(text);
                if let Some(warning) = parsed.warnings.first() {
                    return Err(format!("line {}: {}", warning.line, warning.message));
                }
                Ok(parsed.value)
            }
            Self::File(path) => {
                let bytes =
                    std::fs::read(path).map_err(|err| format!("{}: {err}", path.display()))?;
                let parsed = ass_core::parse_ass_bytes(&bytes).0;
                if let Some(warning) = parsed.warnings.first() {
                    return Err(format!("line {}: {}", warning.line, warning.message));
                }
                Ok(parsed.value)
            }
            Self::WithEventsOverride { base, events_raw } => {
                let mut script = base.parse_into_script()?;
                let wrapped = if events_raw.lines().any(|l| {
                    l.trim()
                        .trim_start_matches('\u{feff}')
                        .eq_ignore_ascii_case("[Events]")
                }) {
                    std::borrow::Cow::Borrowed(events_raw.as_str())
                } else {
                    let mut s = String::with_capacity(events_raw.len() + 100);
                    s.push_str("[Events]\n");
                    if !events_raw.lines().any(|l| {
                        strip_prefix_ascii_ci(l.trim().trim_start_matches('\u{feff}'), "Format:")
                            .is_some()
                    }) {
                        s.push_str(
                            "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
                        );
                    }
                    s.push_str(events_raw);
                    std::borrow::Cow::Owned(s)
                };
                let ev_parsed = ass_core::parse_ass(&wrapped);
                if let Some(warning) = ev_parsed.warnings.first() {
                    return Err(format!("line {}: {}", warning.line, warning.message));
                }
                if let Some(new_sec) = ev_parsed.value.events_section() {
                    *script.ensure_events_section_mut() = new_sec.clone();
                } else {
                    script.ensure_events_section_mut().set_entries(Vec::new());
                }
                Ok(script)
            }
        }
    }

    fn amend(&mut self, edit: Option<(usize, String)>) -> Result<(), String> {
        if let Self::Script(_, current) = self {
            *current = edit;
            return Ok(());
        }
        if edit.is_none() {
            return Ok(());
        }
        let script = self.parse_into_script()?;
        *self = Self::Script(Arc::new(script), edit);
        Ok(())
    }
}

/// Computes the `libass` pixel aspect ratio (`ass_set_pixel_aspect`) for rendering into coded
/// (un-stretched) video frame dimensions `(disp_w, disp_h)` that the presenter stretches by the
/// stream's sample aspect ratio `sar = (num, den)`.
///
/// For `0°`/`180°`, horizontal pixels stretch by `num / den` on display, so `libass` pre-compresses
/// horizontal glyph and drawing scale by `den / num` (`3/4` for `1440x1080` `SAR 4:3` -> `75x100`
/// coded -> `100x100` display square). For `90°`/`270°`, coded axes swap so the upright canvas
/// needs `num / den`.
#[must_use]
pub(crate) fn effective_libass_par(sar: (u32, u32), rotation_deg: i32) -> f64 {
    let (num, den) = sar;
    if num == 0 || den == 0 || num == den {
        return 1.0;
    }
    let norm = rotation_deg.rem_euclid(360);
    if norm == 90 || norm == 270 {
        f64::from(num) / f64::from(den)
    } else {
        f64::from(den) / f64::from(num)
    }
}

pub(crate) fn configure_renderer_geometry(
    renderer: &mut AssSubRenderer,
    disp_w: u32,
    disp_h: u32,
    sar: (u32, u32),
    rotation_deg: i32,
) {
    let par = effective_libass_par(sar, rotation_deg);
    renderer.resize(disp_w, disp_h);
    renderer.set_storage_size(disp_w, disp_h);
    renderer.set_pixel_aspect(par);
}

fn configured_store(max_mb: u64) -> Option<IndexStore> {
    IndexStore::default_location().map(|mut s| {
        s.set_max_bytes(max_mb.saturating_mul(1024 * 1024));
        s
    })
}

impl WorkerState {
    fn new(
        initial_ass: String,
        idle_preindex_siblings: bool,
        index_cache_max_mb: u64,
        hardware: bool,
        instant_open: bool,
        playback_drive: PlaybackDrive,
        activity: Arc<media::verify_scheduler::VerifyActivity>,
    ) -> Self {
        Self {
            video: None,
            current_video_path: None,
            last_exact_report: Instant::now(),
            audio_reported: false,
            renderer: None,
            renderer_track_matches_script_header: false,
            loaded_script_header_hash: None,
            pending_renderer_rx: None,
            ass_script: AssContent::Memory(initial_ass),
            pending_ass: Arc::new(Mutex::new(PendingAssState::default())),
            subtitle_redraw_pending: false,
            instant_open,
            playback_drive,
            activity,
            displayed_pts: None,
            displayed_pts_ns: None,
            displayed_exact: false,
            current_frame: 0,
            playing: false,
            loop_playback: false,
            generation: 1,
            frame_request: 0,
            deferred_frame: None,
            buffer_pool: Vec::new(),
            hardware,
            hardware_failed: false,
            worker_threads: 0,
            hw_accel_d3d11va: true,
            video_provider: crate::ProviderPreference::BestSource,
            hdr_mode: settings::HdrDisplayMode::Auto,
            deinterlace_mode: settings::DeinterlaceMode::Auto,
            display_rotation_deg: 0,
            manual_rotation_override: None,
            sar: (1, 1),
            hw_prior_plane: None,
            hw_prev_plane: None,
            sw_temporal_ring: VecDeque::with_capacity(3),
            sw_deint_scratch: [Vec::new(), Vec::new(), Vec::new()],
            sw_next: None,
            lookahead: VecDeque::with_capacity(MAX_HARDWARE_LOOKAHEAD),
            lookahead_limit: 0,
            clean_paused_cache: VecDeque::new(),
            frame_cache_max_bytes: DEFAULT_CLEAN_PAUSED_BYTES,
            pending_prefetch: None,
            frame_arrival: None,
            idle_preindex_siblings,
            index_cache_max_mb,
            preindex: None,
            preindex_attempted: false,
            last_preindex_report: Instant::now(),
            last_decode_at: None,
        }
    }

    fn evict_clean_paused_to_fit(&mut self, incoming_bytes: usize) -> Option<Vec<u8>> {
        let budget = self.frame_cache_max_bytes;
        let mut cached_bytes: usize = self
            .clean_paused_cache
            .iter()
            .map(CleanPausedFrame::byte_len)
            .sum();
        let mut recycled: Option<Vec<u8>> = None;
        while cached_bytes.saturating_add(incoming_bytes) > budget {
            let Some(evicted) = self.clean_paused_cache.pop_front() else {
                break;
            };
            cached_bytes = cached_bytes.saturating_sub(evicted.byte_len());
            if !evicted.rgba.is_empty() {
                recycled = Some(evicted.rgba);
            } else if let Some(curr) = evicted.yuv.and_then(|y| y.curr_planes)
                && let Ok(vec) = Arc::try_unwrap(curr)
            {
                recycled = Some(vec);
            }
        }
        recycled
    }

    /// Evicts the oldest clean paused frames until `rgba` fits the byte budget, reusing the
    /// last evicted buffer for the copy when there is one.
    fn clean_paused_buffer(&mut self, rgba: &[u8]) -> Option<Vec<u8>> {
        if rgba.len() > self.frame_cache_max_bytes {
            return None;
        }
        let recycled = self.evict_clean_paused_to_fit(rgba.len());
        if let Some(mut old_buf) = recycled {
            old_buf.clear();
            old_buf.extend_from_slice(rgba);
            Some(old_buf)
        } else {
            Some(rgba.to_vec())
        }
    }

    fn cache_clean_hw_frame(&mut self, frame: &ReadyFrame) {
        let Some(yuv) = frame.yuv.as_ref() else {
            return;
        };
        self.clean_paused_cache
            .retain(|c| c.frame_index != frame.frame_index);
        let hw_bytes = yuv.hw_frame.as_deref().map_or_else(
            || frame.hw_plane_bytes().len(),
            media::OwnedDisplayFrame::byte_len,
        );
        let prev_bytes = yuv.hw_prev.as_deref().map_or_else(
            || yuv.prev_planes.as_ref().map_or(0, |a| a.len()),
            media::OwnedDisplayFrame::byte_len,
        );
        let next_bytes = yuv.hw_next.as_deref().map_or_else(
            || yuv.next_planes.as_ref().map_or(0, |a| a.len()),
            media::OwnedDisplayFrame::byte_len,
        );
        let total_bytes = hw_bytes
            .saturating_add(prev_bytes)
            .saturating_add(next_bytes);
        if total_bytes > self.frame_cache_max_bytes {
            return;
        }
        if yuv.hw_frame.is_some() || yuv.curr_planes.is_some() {
            if let Some(buf) = self.evict_clean_paused_to_fit(total_bytes)
                && self.buffer_pool.len() < self.pool_cap()
            {
                self.buffer_pool.push(buf);
            }
            self.clean_paused_cache.push_back(CleanPausedFrame {
                frame_index: frame.frame_index,
                source_pts: frame.source_pts,
                pts_ms: frame.pts_ms,
                width: frame.width,
                height: frame.height,
                rgba: Vec::new(),
                yuv: frame.yuv.clone(),
            });
        } else if let Some(rgba) = self.clean_paused_buffer(frame.hw_plane_bytes()) {
            self.clean_paused_cache.push_back(CleanPausedFrame {
                frame_index: frame.frame_index,
                source_pts: frame.source_pts,
                pts_ms: frame.pts_ms,
                width: frame.width,
                height: frame.height,
                rgba,
                yuv: frame.yuv.clone(),
            });
        }
    }

    fn pool_cap(&self) -> usize {
        if self.playing {
            MAX_POOLED_BUFFERS_PLAYING
        } else {
            MAX_POOLED_BUFFERS_PAUSED
        }
    }

    fn trim_pool(&mut self) {
        let cap = self.pool_cap();
        if self.buffer_pool.len() > cap {
            self.buffer_pool.truncate(cap);
            self.buffer_pool.shrink_to_fit();
        }
    }

    fn clear_clean_paused(&mut self) {
        self.clean_paused_cache.clear();
    }

    fn recycle_ready_frame(&mut self, frame: ReadyFrame) {
        if let Some(buf) = frame.into_buffer() {
            self.buffer_pool.push(buf);
        }
    }

    fn discard_lookahead(&mut self) {
        while let Some(frame) = self.lookahead.pop_front() {
            self.recycle_ready_frame(frame);
        }
    }

    fn recycle_clean_paused_frame(&mut self, mut clean: CleanPausedFrame) {
        if !clean.rgba.is_empty() {
            self.buffer_pool.push(clean.rgba);
        } else if let Some(yuv) = clean.yuv.take()
            && let Some(curr) = yuv.curr_planes
            && let Ok(vec) = Arc::try_unwrap(curr)
        {
            self.buffer_pool.push(vec);
        }
    }

    fn park_lookahead(&mut self) {
        let mut bytes: usize = self
            .clean_paused_cache
            .iter()
            .map(CleanPausedFrame::byte_len)
            .sum();
        // Keep the nearest future frames when the paused cache cannot hold the whole queue,
        // accounting for full `CleanPausedFrame::byte_len()` and deduplicating `frame_index`.
        while let Some(frame) = self.lookahead.pop_front() {
            let candidate = CleanPausedFrame {
                frame_index: frame.frame_index,
                source_pts: frame.source_pts,
                pts_ms: frame.pts_ms,
                width: frame.width,
                height: frame.height,
                rgba: frame.rgba,
                yuv: frame.yuv,
            };
            let cand_bytes = candidate.byte_len();
            let dup_bytes: usize = self
                .clean_paused_cache
                .iter()
                .filter(|c| c.frame_index == candidate.frame_index)
                .map(CleanPausedFrame::byte_len)
                .sum();
            let projected = bytes.saturating_sub(dup_bytes).saturating_add(cand_bytes);
            if projected > self.frame_cache_max_bytes {
                self.recycle_clean_paused_frame(candidate);
                break;
            }
            if dup_bytes > 0 {
                self.clean_paused_cache
                    .retain(|c| c.frame_index != candidate.frame_index);
            }
            bytes = projected;
            self.clean_paused_cache.push_back(candidate);
        }
        self.discard_lookahead();
    }

    fn set_frame_cache_budget_mb(&mut self, max_mb: u64) {
        self.frame_cache_max_bytes = clamp_frame_cache_bytes(max_mb);
        if let Some(buf) = self.evict_clean_paused_to_fit(0)
            && self.buffer_pool.len() < self.pool_cap()
        {
            self.buffer_pool.push(buf);
        }
        if let Some(video) = self.video.as_mut() {
            video.set_limits(self.frame_cache_max_bytes, 0);
        }
    }

    fn pause_preindex_for_activity(&mut self) {
        self.last_decode_at = Some(Instant::now());
        if let Some(pre) = &self.preindex {
            pre.set_paused(true);
        }
    }

    fn update_index_settings(
        &mut self,
        idle_preindex_siblings: bool,
        index_cache_max_mb: u64,
        evt_tx: &mpsc::Sender<PlayerEvent>,
        ctx: &egui::Context,
    ) {
        let cap_changed = self.index_cache_max_mb != index_cache_max_mb;
        self.idle_preindex_siblings = idle_preindex_siblings;
        self.index_cache_max_mb = index_cache_max_mb;
        if !idle_preindex_siblings {
            self.stop_preindex(evt_tx);
            ctx.request_repaint();
        } else if cap_changed {
            self.preindex_attempted = false;
        }
        if cap_changed && let Some(store) = configured_store(index_cache_max_mb) {
            let _ = store.enforce_limit_preserving(self.current_video_path.as_deref());
        }
    }

    fn set_playing(&mut self, playing: bool) {
        self.playing = playing && self.video.is_some();
        self.activity.set_playing(self.playing);
        if self.playing {
            self.clear_clean_paused();
            self.pause_preindex_for_activity();
        } else {
            self.park_lookahead();
            self.trim_pool();
        }
    }

    fn stop_preindex(&mut self, evt_tx: &mpsc::Sender<PlayerEvent>) {
        if self.preindex.take().is_some() {
            let _ = evt_tx.send(PlayerEvent::PreindexStatus(None));
        }
        self.preindex_attempted = false;
    }

    fn poll_pending_renderer(&mut self) -> Result<bool, String> {
        let Some(rx) = &self.pending_renderer_rx else {
            return Ok(false);
        };
        match rx.try_recv() {
            Ok(res) => {
                self.pending_renderer_rx = None;
                let mut renderer = res?;
                apply_ass_content(&mut renderer, &mut self.ass_script)?;
                self.renderer_track_matches_script_header = true;
                self.sync_loaded_header_hash();
                self.renderer = Some(renderer);
                Ok(true)
            }
            Err(mpsc::TryRecvError::Empty) => Ok(false),
            Err(mpsc::TryRecvError::Disconnected) => {
                self.pending_renderer_rx = None;
                Ok(false)
            }
        }
    }

    fn should_render_subtitles(&mut self, pts_ms: i64) -> Result<bool, String> {
        if self.renderer.is_some() {
            return Ok(true);
        }
        if self.poll_pending_renderer()? {
            return Ok(true);
        }
        Ok(self.ass_script.has_events_at(pts_ms))
    }

    const fn effective_rotation_deg(&self) -> i32 {
        match self.manual_rotation_override {
            Some(deg) => deg.rem_euclid(360),
            None => self.display_rotation_deg.rem_euclid(360),
        }
    }

    fn ensure_renderer(&mut self, width: u32, height: u32) -> Result<&mut AssSubRenderer, String> {
        let sar = self.sar;
        let rot_deg = self.effective_rotation_deg();
        if self.renderer.is_none() {
            let mut r = if let Some(rx) = self.pending_renderer_rx.take()
                && let Ok(res) = rx.recv()
            {
                res?
            } else {
                AssSubRenderer::new(width, height).map_err(|e| e.to_string())?
            };
            apply_ass_content(&mut r, &mut self.ass_script)?;
            configure_renderer_geometry(&mut r, width, height, sar, rot_deg);
            self.renderer_track_matches_script_header = true;
            self.sync_loaded_header_hash();
            self.renderer = Some(r);
        } else if let Some(r) = self.renderer.as_mut() {
            configure_renderer_geometry(r, width, height, sar, rot_deg);
        }
        self.renderer
            .as_mut()
            .ok_or_else(|| "renderer unavailable".to_owned())
    }

    fn sync_loaded_header_hash(&mut self) {
        self.loaded_script_header_hash = match &self.ass_script {
            AssContent::Script(script, _) => Some(script_static_header_hash(script)),
            AssContent::WithEventsOverride { base, .. } => match &**base {
                AssContent::Script(script, _) => Some(script_static_header_hash(script)),
                _ => None,
            },
            AssContent::Memory(_) | AssContent::File(_) => None,
        };
    }

    fn report_ass_error(&self, evt_tx: &mpsc::Sender<PlayerEvent>, err: String) {
        // Retrying a seek may reuse the old track if loading its replacement failed.
        self.pending_ass
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .snapshot_failed = true;
        let _ = evt_tx.send(PlayerEvent::AssError(err));
    }

    fn reload_ass(&mut self) -> Result<(), String> {
        if let Some(r) = self.renderer.as_mut() {
            apply_ass_content(r, &mut self.ass_script)?;
            self.renderer_track_matches_script_header = true;
            self.sync_loaded_header_hash();
        } else {
            self.renderer_track_matches_script_header = false;
            self.loaded_script_header_hash = None;
        }
        Ok(())
    }

    fn replace_events_raw(&mut self, events: String) -> Result<(), String> {
        match &mut self.ass_script {
            AssContent::WithEventsOverride { events_raw, .. } => {
                *events_raw = events;
            }
            other => {
                let prev = std::mem::replace(other, AssContent::Memory(String::new()));
                *other = AssContent::WithEventsOverride {
                    base: Box::new(prev),
                    events_raw: events,
                };
            }
        }
        if let Some(r) = self.renderer.as_mut() {
            if r.has_loaded_track() && self.renderer_track_matches_script_header {
                if let AssContent::WithEventsOverride { events_raw, .. } = &self.ass_script {
                    r.replace_events_raw(events_raw)
                        .map_err(|e| e.to_string())?;
                }
            } else {
                apply_ass_content(r, &mut self.ass_script)?;
                self.renderer_track_matches_script_header = true;
            }
        }
        Ok(())
    }

    fn decode_hardware(
        &mut self,
        frame_index: usize,
        playback: bool,
        evt_tx: Option<&mpsc::Sender<PlayerEvent>>,
    ) -> Result<Option<ReadyFrame>, String> {
        let mut video = self.video.take();
        let res = self.decode_hardware_from(video.as_mut(), frame_index, playback, evt_tx);
        self.video = video;
        res
    }

    fn handle_hardware_decode_err(
        &mut self,
        err: &media::MediaError,
        evt_tx: Option<&mpsc::Sender<PlayerEvent>>,
    ) -> Result<Option<ReadyFrame>, String> {
        if matches!(err, media::MediaError::Cancelled) {
            return Err(media::MediaError::Cancelled.to_string());
        }
        if err.is_permanent_hardware_error() {
            self.hardware_failed = true;
        }
        self.discard_lookahead();
        if let Some(evt_tx) = evt_tx
            && !err.is_unsupported_hardware_codec()
        {
            let _ = evt_tx.send(PlayerEvent::HardwareFallback(err.to_string()));
        }
        Ok(None)
    }

    #[allow(clippy::too_many_arguments)]
    fn build_hardware_ready_frame(
        &mut self,
        frame_index: usize,
        source_pts: Option<i64>,
        width: u32,
        height: u32,
        pts_ms: i64,
        depth: u32,
        color: render::yuv::Color,
        props: media::VideoFrameProps,
        lookahead_budget: u64,
        hw_frame: Option<Arc<media::OwnedDisplayFrame>>,
        curr_planes: Option<Arc<Vec<u8>>>,
        decode_ms: f32,
    ) -> ReadyFrame {
        let sample_bytes = if depth == 10 { 2 } else { 1 };
        let packed_strides = [width * sample_bytes, width.div_ceil(2) * 2 * sample_bytes];
        let strides = hw_frame.as_deref().map_or(packed_strides, |owned| {
            let s0 = u32::try_from(owned.planes[0].stride()).unwrap_or(packed_strides[0]);
            let s1 = u32::try_from(owned.planes[1].stride()).unwrap_or(packed_strides[1]);
            [s0.max(packed_strides[0]), s1.max(packed_strides[1])]
        });
        self.display_rotation_deg = props.rotation_deg;
        let hdr_output =
            crate::monitor_hdr::resolve_egui_canvas_hdr_mode(self.hdr_mode, props.is_hdr());
        let deinterlace = resolve_deinterlace_field(self.deinterlace_mode, &props);
        let frame_bytes = hw_frame
            .as_deref()
            .map(media::OwnedDisplayFrame::byte_len)
            .or_else(|| curr_planes.as_ref().map(|p| p.len()))
            .unwrap_or(0);
        self.lookahead_limit = hardware_lookahead_limit(lookahead_budget, frame_bytes);
        let yuv = ReadyYuv {
            depth,
            strides,
            color,
            props,
            hdr_output,
            deinterlace,
            hw_frame,
            hw_prev: None,
            hw_next: None,
            curr_planes,
            prev_planes: None,
            next_planes: None,
            overlay: None,
        };
        ReadyFrame {
            generation: self.generation,
            request: self.frame_request,
            frame_index,
            pts_ms,
            source_pts,
            exact: true,
            width,
            height,
            rgba: Vec::new(),
            preview_image: None,
            yuv: Some(yuv),
            decode_ms,
            render_ms: 0.0,
        }
    }

    fn decode_hardware_from<V: media::VideoProvider>(
        &mut self,
        video: Option<&mut V>,
        frame_index: usize,
        playback: bool,
        evt_tx: Option<&mpsc::Sender<PlayerEvent>>,
    ) -> Result<Option<ReadyFrame>, String> {
        if !self.hardware || self.hardware_failed {
            return Ok(None);
        }
        let Some(video) = video else {
            return Ok(None);
        };
        let _trace = perf_metrics::frame_trace::span("worker.yuv_decode");
        let t_decode = Instant::now();
        let source_pts = video
            .time_map()
            .and_then(|map| map.pts_ns.get(frame_index).copied());

        // Prefer `#175` zero-copy pooled `OwnedDisplayFrame` readback first.
        let owned_res = if playback {
            video.decode_d3d11_playback_owned(frame_index)
        } else {
            video.decode_d3d11_owned(frame_index)
        };
        match owned_res {
            Ok(Some(owned)) => {
                if media::checked_rgba_frame_bytes(owned.width, owned.height).is_err() {
                    return Err("decoded hardware frame exceeds safety byte limit".to_owned());
                }
                let (width, height, pts_ms) = (owned.width, owned.height, owned.pts_ms);
                let props = owned.frame_props();
                let color = render::yuv::Color {
                    coefficients: owned.coefficients,
                    full_range: owned.full_range,
                    primaries: owned.primaries,
                    transfer: owned.transfer,
                };
                let depth = owned.depth;
                let lookahead_budget = owned.lookahead_budget;
                let decode_ms = t_decode.elapsed().as_secs_f32() * 1000.0;
                return Ok(Some(self.build_hardware_ready_frame(
                    frame_index,
                    source_pts,
                    width,
                    height,
                    pts_ms,
                    depth,
                    color,
                    props,
                    lookahead_budget,
                    Some(Arc::new(owned)),
                    None,
                    decode_ms,
                )));
            }
            Ok(None) => {}
            Err(err) => return self.handle_hardware_decode_err(&err, evt_tx),
        }

        let decoded = if playback {
            video.decode_d3d11_playback(frame_index)
        } else {
            video.decode_d3d11(frame_index)
        };
        let display = match decoded {
            Ok(Some(frame)) => frame,
            Ok(None) => return Ok(None),
            Err(err) => return self.handle_hardware_decode_err(&err, evt_tx),
        };

        let mut rgba = self.buffer_pool.pop().unwrap_or_default();
        rgba.clear();
        let sample_bytes = if display.depth == 10 { 2 } else { 1 };
        let y_stride = display.width * sample_bytes;
        let uv_stride = display.width.div_ceil(2) * 2 * sample_bytes;
        let (width, height, pts_ms) = (display.width, display.height, display.pts_ms);
        let props = display.frame_props();
        let color = render::yuv::Color {
            coefficients: display.coefficients,
            full_range: display.full_range,
            primaries: display.primaries,
            transfer: display.transfer,
        };
        rgba.reserve(
            y_stride as usize * height as usize + uv_stride as usize * height.div_ceil(2) as usize,
        );
        for plane in &display.planes {
            plane.copy_packed_to(&mut rgba);
        }
        let decode_ms = t_decode.elapsed().as_secs_f32() * 1000.0;
        Ok(Some(self.build_hardware_ready_frame(
            frame_index,
            source_pts,
            width,
            height,
            pts_ms,
            display.depth,
            color,
            props,
            display.lookahead_budget,
            None,
            Some(Arc::new(rgba)),
            decode_ms,
        )))
    }

    fn attach_temporal_hw_planes(&mut self, frame: &mut ReadyFrame) {
        let Some(yuv) = &mut frame.yuv else {
            return;
        };
        yuv.hdr_output =
            crate::monitor_hdr::resolve_egui_canvas_hdr_mode(self.hdr_mode, yuv.props.is_hdr());
        yuv.deinterlace = resolve_deinterlace_field(self.deinterlace_mode, &yuv.props);
        if yuv.deinterlace == DeinterlaceField::Off {
            yuv.prev_planes = None;
            yuv.next_planes = None;
            yuv.hw_prev = None;
            yuv.hw_next = None;
            self.hw_prior_plane = None;
            if let Some(old) = self.hw_prev_plane.take()
                && let Ok(vec) = Arc::try_unwrap(old.data)
            {
                self.buffer_pool.push(vec);
            }
            return;
        }
        let (fw, fh, yd, ys) = (frame.width, frame.height, yuv.depth, yuv.strides);
        let matches_dims =
            |w: u32, h: u32, d: u32, s: [u32; 2]| w == fw && h == fh && d == yd && s == ys;
        let same_frame = self.hw_prev_plane.as_ref().is_some_and(|cur| {
            cur.frame_index == frame.frame_index
                && matches_dims(cur.width, cur.height, cur.depth, cur.strides)
        });
        let assign_prev = |cand: &CachedHwPlanes, yuv: &mut ReadyYuv| {
            if let Some(hw) = &cand.hw {
                yuv.hw_prev = Some(Arc::clone(hw));
                yuv.prev_planes = None;
            } else {
                yuv.hw_prev = None;
                yuv.prev_planes = Some(Arc::clone(&cand.data));
            }
        };
        let prev_candidate = if same_frame {
            self.hw_prior_plane.as_ref()
        } else {
            self.hw_prev_plane.as_ref().or(self.hw_prior_plane.as_ref())
        };
        if let Some(prev) = prev_candidate.filter(|prev| {
            prev.frame_index.checked_add(1) == Some(frame.frame_index)
                && matches_dims(prev.width, prev.height, prev.depth, prev.strides)
        }) {
            assign_prev(prev, yuv);
        } else {
            yuv.hw_prev = None;
            yuv.prev_planes = None;
        }

        if let Some(next) = self
            .lookahead
            .front()
            .filter(|next| next.frame_index == frame.frame_index + 1)
            .and_then(|next| {
                let ny = next.yuv.as_ref()?;
                matches_dims(next.width, next.height, ny.depth, ny.strides).then_some(ny)
            })
        {
            if let Some(hw) = &next.hw_frame {
                yuv.hw_next = Some(Arc::clone(hw));
                yuv.next_planes = None;
            } else if let Some(curr) = &next.curr_planes {
                yuv.hw_next = None;
                yuv.next_planes = Some(Arc::clone(curr));
            }
        } else if let Some(next_front) = self
            .lookahead
            .front()
            .filter(|next| next.frame_index == frame.frame_index + 1)
            && let Some(ny) = next_front.yuv.as_ref()
            && matches_dims(next_front.width, next_front.height, ny.depth, ny.strides)
        {
            yuv.hw_next = None;
            yuv.next_planes = Some(Arc::new(next_front.rgba.clone()));
        } else {
            yuv.hw_next = None;
            yuv.next_planes = None;
        }
        let has_prev = yuv.hw_prev.is_some() || yuv.prev_planes.is_some();
        let has_next = yuv.hw_next.is_some() || yuv.next_planes.is_some();
        if !(has_prev && has_next) {
            // BWDIF temporal filtering requires BOTH distinct `prev` AND `next` neighbors;
            // clear half-missing neighbor links cleanly so spatial ESTDIF runs instead.
            yuv.hw_prev = None;
            yuv.prev_planes = None;
            yuv.hw_next = None;
            yuv.next_planes = None;
        }

        let _ = yuv;
        if !same_frame && let Some(yuv_ref) = frame.yuv.as_ref() {
            let current_cached = CachedHwPlanes::from_ready(frame, yuv_ref);
            let shifted = self.hw_prev_plane.replace(current_cached);
            let old_prior = std::mem::replace(&mut self.hw_prior_plane, shifted);
            if let Some(old) = old_prior
                && let Ok(vec) = Arc::try_unwrap(old.data)
            {
                self.buffer_pool.push(vec);
            }
        }
    }

    fn render_hardware(&mut self, mut frame: ReadyFrame) -> Result<ReadyFrame, String> {
        let start = Instant::now();
        let _trace = perf_metrics::frame_trace::span("worker.yuv_overlay");
        self.attach_temporal_hw_planes(&mut frame);
        let rot_deg = self.effective_rotation_deg();
        if let Some(yuv) = &mut frame.yuv {
            let (disp_w, disp_h) =
                render::display_dimensions_for_rotation(frame.width, frame.height, rot_deg);
            yuv.overlay = if self.should_render_subtitles(frame.pts_ms)? {
                self.ensure_renderer(disp_w, disp_h)?
                    .subtitle_overlay_for_rotation(frame.pts_ms, frame.width, frame.height, rot_deg)
            } else {
                None
            };
        }
        frame.generation = self.generation;
        frame.request = self.frame_request;
        frame.render_ms = start.elapsed().as_secs_f32() * 1000.0;
        Ok(frame)
    }

    fn lookahead_target(&self) -> Option<usize> {
        if !self.playing
            || self.playback_drive != PlaybackDrive::Transport
            || self.hardware_failed
            || self.lookahead.len() >= self.lookahead_limit
        {
            return None;
        }
        let target = self
            .lookahead
            .back()
            .map_or(self.current_frame, |f| f.frame_index)
            + 1;
        (target < self.video.as_ref()?.info().num_frames).then_some(target)
    }

    fn take_lookahead(&mut self, target: usize) -> Option<ReadyFrame> {
        while self
            .lookahead
            .front()
            .is_some_and(|f| f.frame_index < target)
        {
            if let Some(frame) = self.lookahead.pop_front() {
                self.recycle_ready_frame(frame);
            }
        }
        if self
            .lookahead
            .front()
            .is_some_and(|f| f.frame_index == target)
        {
            return self.lookahead.pop_front();
        }
        self.discard_lookahead();
        None
    }

    fn decode_hardware_for_render(
        &mut self,
        frame_index: usize,
        cache_clean: bool,
        playback: bool,
        evt_tx: &mpsc::Sender<PlayerEvent>,
    ) -> Result<Option<ReadyFrame>, String> {
        let mut pre_overlay = None;
        let mut pre_overlay_meta: Option<(u32, u32, i64)> = None;
        let rot_deg = self.effective_rotation_deg();
        let sar = self.sar;
        let decoded = if !playback
            && self.hardware
            && !self.hardware_failed
            && self.renderer.is_some()
            && let Some(video) = self.video.as_ref()
            && let Some(&pts_ms) = video.info().frame_pts_ms.get(frame_index)
        {
            let (w, h) = (video.info().width, video.info().height);
            let (disp_w, disp_h) = render::display_dimensions_for_rotation(w, h, rot_deg);
            pre_overlay_meta = Some((w, h, pts_ms));
            let mut renderer = self.renderer.take();
            if let Some(r) = renderer.as_mut() {
                configure_renderer_geometry(r, disp_w, disp_h, sar, rot_deg);
            }
            let (decode_res, overlay_res) = std::thread::scope(|scope| {
                let sub_job = scope.spawn(|| {
                    let t = Instant::now();
                    let overlay = renderer
                        .as_mut()
                        .and_then(|r| r.subtitle_overlay_for_rotation(pts_ms, w, h, rot_deg));
                    (overlay, t.elapsed().as_secs_f32() * 1000.0)
                });
                let decode_res = self.decode_hardware(frame_index, playback, Some(evt_tx));
                let overlay_res = sub_job.join().ok();
                (decode_res, overlay_res)
            });
            self.renderer = renderer;
            pre_overlay = overlay_res;
            decode_res?
        } else {
            self.decode_hardware(frame_index, playback, Some(evt_tx))?
        };
        let Some(mut frame) = decoded else {
            return Ok(None);
        };
        if let Some((overlay, render_ms)) = pre_overlay
            && pre_overlay_matches(&frame, pre_overlay_meta)
        {
            self.attach_temporal_hw_planes(&mut frame);
            if cache_clean {
                self.cache_clean_hw_frame(&frame);
            }
            if let Some(yuv) = &mut frame.yuv {
                yuv.overlay = overlay;
            }
            frame.generation = self.generation;
            frame.request = self.frame_request;
            frame.render_ms = render_ms;
            return Ok(Some(frame));
        }
        let mut rendered = self.render_hardware(frame)?;
        if cache_clean {
            self.cache_clean_hw_frame(&rendered);
        }
        if let Some(yuv) = &mut rendered.yuv {
            let _ = yuv.hw_frame.as_ref();
        }
        Ok(Some(rendered))
    }

    fn render_frame(
        &mut self,
        frame_index: usize,
        cache_clean: bool,
        playback: bool,
        evt_tx: &mpsc::Sender<PlayerEvent>,
    ) -> Result<ReadyFrame, String> {
        self.pause_preindex_for_activity();
        if let Some(video) = &self.video {
            video.note_activity();
        }
        if playback && let Some(frame) = self.take_lookahead(frame_index) {
            return self.render_hardware(frame);
        }
        let cached = if cache_clean {
            self.clean_paused_cache
                .iter()
                .position(|c| c.frame_index == frame_index)
                .and_then(|pos| self.clean_paused_cache.remove(pos))
        } else {
            None
        };
        if let Some(clean) = cached.as_ref().filter(|f| f.yuv.is_some()) {
            let (rgba, yuv) = if clean
                .yuv
                .as_ref()
                .is_some_and(|y| y.hw_frame.is_some() || y.curr_planes.is_some())
            {
                (Vec::new(), clean.yuv.clone())
            } else {
                let mut buf = self.buffer_pool.pop().unwrap_or_default();
                buf.clear();
                buf.extend_from_slice(&clean.rgba);
                (buf, clean.yuv.clone())
            };
            let frame = ReadyFrame {
                generation: self.generation,
                request: self.frame_request,
                frame_index,
                pts_ms: clean.pts_ms,
                source_pts: clean.source_pts,
                exact: true,
                width: clean.width,
                height: clean.height,
                rgba,
                preview_image: None,
                yuv,
                decode_ms: 0.0,
                render_ms: 0.0,
            };
            self.clean_paused_cache.extend(cached);
            return self.render_hardware(frame);
        }
        if let Some(frame) =
            self.decode_hardware_for_render(frame_index, cache_clean, playback, evt_tx)?
        {
            return Ok(frame);
        }
        self.render_software(frame_index, cache_clean, cached, evt_tx)
    }

    fn decode_software_uncached(
        &mut self,
        frame_index: usize,
        cache_clean: bool,
        rgba: &mut Vec<u8>,
        evt_tx: Option<&mpsc::Sender<PlayerEvent>>,
    ) -> Result<DecodedSwMeta, String> {
        let video = self
            .video
            .as_mut()
            .ok_or_else(|| "no video loaded".to_owned())?;
        let prev_dims = (video.info().width, video.info().height);
        let prev_kind = video.kind();
        if frame_index >= video.info().num_frames {
            return Err("frame out of range".to_owned());
        }

        let t_decode = Instant::now();
        let prefetched = self
            .sw_next
            .take()
            .filter(|(idx, _, _)| *idx == frame_index);
        let decode_res = if let Some((_, pts, _)) = prefetched {
            std::mem::swap(rgba, &mut self.sw_deint_scratch[2]);
            Ok(pts)
        } else {
            // The software canvas is SDR RGBA8; HDR passthrough uses a separate scRGB surface.
            video.decode_frame_with_options_into(frame_index, rgba, true)
        };
        if let Some(tx) = evt_tx
            && let Some(notice) = video.take_fallback_notice()
        {
            let _ = tx.send(PlayerEvent::ProviderNotice(notice));
        }
        let pts_ms = decode_res.map_err(|err| err.to_string())?;
        let (width, height, sar, backend_changed, dims_changed) = {
            let info = video.info();
            let (w, h) = (info.width, info.height);
            (
                w,
                h,
                info.sar(),
                video.kind() != prev_kind,
                (w, h) != prev_dims,
            )
        };
        let expected_len =
            media::checked_rgba_frame_bytes(width, height).map_err(|e| e.to_string())?;
        if rgba.len() != expected_len {
            return Err(format!(
                "decoded RGBA buffer mismatch: got {}, expected {expected_len}",
                rgba.len()
            ));
        }
        let props = prefetched.map_or_else(|| video.last_frame_props(), |(_, _, props)| props);
        let deint_field = resolve_deinterlace_field(self.deinterlace_mode, &props);
        let source_pts = video.presentation_ns(frame_index);
        let exact = prefetched.is_some() || video.decoded_frame_exact(frame_index);
        if backend_changed || dims_changed {
            self.handle_software_backend_transition(
                frame_index,
                pts_ms,
                backend_changed,
                dims_changed,
                evt_tx,
            );
        } else {
            let stream_rotation_deg = video.stream_metadata().rotation_deg;
            if stream_rotation_deg != self.display_rotation_deg {
                self.display_rotation_deg = stream_rotation_deg;
                if let Some(tx) = evt_tx {
                    let _ = tx.send(PlayerEvent::VideoDisplayRotation(stream_rotation_deg));
                }
            }
        }
        self.sar = sar;
        if !exact || backend_changed || deint_field == DeinterlaceField::Off {
            self.sw_temporal_ring.clear();
        }
        if deint_field != DeinterlaceField::Off {
            self.apply_software_deinterlace(frame_index, width, height, exact, deint_field, rgba)?;
        }
        let decode_ms = t_decode.elapsed().as_secs_f32() * 1000.0;
        let meta = DecodedSwMeta {
            pts_ms,
            source_pts,
            width,
            height,
            exact,
            decode_ms,
        };
        if cache_clean && exact {
            self.cache_clean_software(frame_index, &meta, rgba);
        }
        Ok(meta)
    }

    fn cache_clean_software(&mut self, frame_index: usize, meta: &DecodedSwMeta, rgba: &[u8]) {
        if let Some(buf) = self.clean_paused_buffer(rgba) {
            self.clean_paused_cache
                .retain(|c| c.frame_index != frame_index);
            self.clean_paused_cache.push_back(CleanPausedFrame {
                frame_index,
                source_pts: meta.source_pts,
                pts_ms: meta.pts_ms,
                width: meta.width,
                height: meta.height,
                rgba: buf,
                yuv: None,
            });
        }
    }

    fn render_software(
        &mut self,
        frame_index: usize,
        cache_clean: bool,
        cached: Option<CleanPausedFrame>,
        evt_tx: &mpsc::Sender<PlayerEvent>,
    ) -> Result<ReadyFrame, String> {
        let mut rgba = self.buffer_pool.pop().unwrap_or_default();
        let meta = if let Some(clean) = cached {
            rgba.clear();
            rgba.extend_from_slice(&clean.rgba);
            let out = DecodedSwMeta {
                pts_ms: clean.pts_ms,
                source_pts: clean.source_pts,
                width: clean.width,
                height: clean.height,
                exact: true,
                decode_ms: 0.0,
            };
            self.clean_paused_cache.push_back(clean);
            out
        } else {
            match self.decode_software_uncached(frame_index, cache_clean, &mut rgba, Some(evt_tx)) {
                Ok(decoded) => decoded,
                Err(err) => {
                    self.buffer_pool.push(rgba);
                    return Err(err);
                }
            }
        };
        let (pts_ms, source_pts, width, height, exact, decode_ms) = (
            meta.pts_ms,
            meta.source_pts,
            meta.width,
            meta.height,
            meta.exact,
            meta.decode_ms,
        );

        let t_render = Instant::now();
        let rot_deg = self.effective_rotation_deg();
        let (disp_w, disp_h) = render::display_dimensions_for_rotation(width, height, rot_deg);
        let render_res = match self.should_render_subtitles(pts_ms) {
            Ok(true) => match self.ensure_renderer(disp_w, disp_h) {
                Ok(renderer) => {
                    let _trace = perf_metrics::frame_trace::span("worker.rgba_overlay");
                    renderer
                        .render_and_blend_rotated_rgba(pts_ms, &mut rgba, width, height, rot_deg)
                        .map(|_| ())
                        .map_err(|e| e.to_string())
                }
                Err(err) => Err(err),
            },
            Ok(false) => Ok(()),
            Err(err) => Err(err),
        };
        let render_ms = t_render.elapsed().as_secs_f32() * 1000.0;

        if let Err(err) = render_res {
            self.buffer_pool.push(rgba);
            return Err(err);
        }

        let preview_image = (self.playback_drive == PlaybackDrive::Transport)
            .then(|| prepare_preview_image(&mut rgba, width, height))
            .flatten();
        Ok(ReadyFrame {
            generation: self.generation,
            request: self.frame_request,
            frame_index,
            pts_ms,
            source_pts,
            exact,
            width,
            height,
            rgba,
            preview_image,
            yuv: None,
            decode_ms,
            render_ms,
        })
    }
}

#[derive(Clone, Copy)]
enum RawWindowCheck {
    Within(u64),
    At(u64),
}

impl RawWindowCheck {
    fn matches(self, start_ms: u64, end_ms: u64) -> bool {
        match self {
            Self::Within(window_ms) => start_ms <= window_ms,
            Self::At(target_ms) => {
                start_ms <= target_ms.saturating_add(40) && target_ms < end_ms.saturating_add(40)
            }
        }
    }
}

fn strip_prefix_ascii_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let tail = s.get(..prefix.len())?;
    tail.eq_ignore_ascii_case(prefix)
        .then(|| &s[prefix.len()..])
}

fn parse_events_format_cols(rest: &str) -> (usize, usize) {
    let mut start_col = None;
    let mut end_col = None;
    for (idx, field) in rest.split(',').enumerate() {
        if field.trim().eq_ignore_ascii_case("Start") {
            start_col = Some(idx);
        } else if field.trim().eq_ignore_ascii_case("End") {
            end_col = Some(idx);
        }
    }
    (start_col.unwrap_or(1), end_col.unwrap_or(2))
}

fn parse_dialogue_ms_range(rest: &str, start_col: usize, end_col: usize) -> Option<(u64, u64)> {
    let need = start_col.max(end_col);
    let mut start_str = None;
    let mut end_str = None;
    for (idx, part) in rest.splitn(need + 2, ',').enumerate() {
        if idx == start_col {
            start_str = Some(part);
        }
        if idx == end_col {
            end_str = Some(part);
        }
        if idx >= need {
            break;
        }
    }
    let start = ass_core::AssTime::parse_ass(start_str?)?;
    let end = ass_core::AssTime::parse_ass(end_str?)?;
    Some((start.as_ms(), end.as_ms()))
}

fn raw_ass_lines_have_events<'a>(
    lines: impl Iterator<Item = &'a str>,
    check: RawWindowCheck,
    starts_in_events: bool,
) -> bool {
    let mut in_events = starts_in_events;
    let mut start_col = 1usize;
    let mut end_col = 2usize;
    for raw in lines {
        let line = raw.trim().trim_start_matches('\u{feff}');
        if line.is_empty() || line.starts_with(';') || line.starts_with("!:") {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_events = line.eq_ignore_ascii_case("[Events]");
            continue;
        }
        if !in_events {
            continue;
        }
        if let Some(rest) = strip_prefix_ascii_ci(line, "Format:") {
            (start_col, end_col) = parse_events_format_cols(rest);
        } else if let Some(rest) = strip_prefix_ascii_ci(line, "Dialogue:") {
            let Some((start_ms, end_ms)) = parse_dialogue_ms_range(rest, start_col, end_col) else {
                // Malformed line: load libass synchronously rather than miss an active event.
                return true;
            };
            if check.matches(start_ms, end_ms) {
                return true;
            }
        }
    }
    false
}

struct HasherFmt<'a>(&'a mut DefaultHasher);

impl std::fmt::Write for HasherFmt<'_> {
    #[inline]
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        s.hash(self.0);
        Ok(())
    }
}

/// Computes a fast fingerprint of all non-`[Events]` sections of `script` (`[Script Info]`,
/// `[V4+ Styles]`, `[Fonts]`, `[Graphics]`, preamble, unknown sections) so script reloads
/// whose static header matches can update `[Events]` in place without re-serializing `[Fonts]`.
fn script_static_header_hash(script: &ass_core::ScriptFile) -> u64 {
    use ass_core::{KeyValueEntry, Section, StyleEntry};

    let mut hasher = DefaultHasher::new();
    script.has_bom.hash(&mut hasher);
    for section in &script.sections {
        match section {
            Section::Preamble(lines) => {
                0u8.hash(&mut hasher);
                lines.len().hash(&mut hasher);
                for line in lines {
                    line.hash(&mut hasher);
                }
            }
            Section::ScriptInfo(kv) | Section::AegisubGarbage(kv) => {
                let tag: u8 = if matches!(section, Section::ScriptInfo(_)) {
                    1
                } else {
                    2
                };
                tag.hash(&mut hasher);
                kv.header.hash(&mut hasher);
                kv.entries.len().hash(&mut hasher);
                for entry in &kv.entries {
                    match entry {
                        KeyValueEntry::KeyValue {
                            key,
                            separator,
                            value,
                        } => {
                            0u8.hash(&mut hasher);
                            key.hash(&mut hasher);
                            separator.hash(&mut hasher);
                            value.hash(&mut hasher);
                        }
                        KeyValueEntry::Comment(c) => {
                            1u8.hash(&mut hasher);
                            c.hash(&mut hasher);
                        }
                        KeyValueEntry::Blank => 2u8.hash(&mut hasher),
                        KeyValueEntry::Raw(r) => {
                            3u8.hash(&mut hasher);
                            r.hash(&mut hasher);
                        }
                    }
                }
            }
            Section::Styles(sec) => {
                3u8.hash(&mut hasher);
                sec.header.hash(&mut hasher);
                sec.format.hash(&mut hasher);
                sec.raw_format_line.hash(&mut hasher);
                for entry in sec.pre_format_entries.iter().chain(sec.entries.iter()) {
                    match entry {
                        StyleEntry::Style(st) => {
                            0u8.hash(&mut hasher);
                            let _ = write!(HasherFmt(&mut hasher), "{st:?}");
                        }
                        StyleEntry::Comment(c) => {
                            1u8.hash(&mut hasher);
                            c.hash(&mut hasher);
                        }
                        StyleEntry::Blank => 2u8.hash(&mut hasher),
                        StyleEntry::Raw(r) => {
                            3u8.hash(&mut hasher);
                            r.hash(&mut hasher);
                        }
                    }
                }
            }
            Section::Events(_) => {}
            Section::Fonts(raw) => {
                4u8.hash(&mut hasher);
                raw.header.hash(&mut hasher);
                raw.lines.len().hash(&mut hasher);
                for line in &raw.lines {
                    line.hash(&mut hasher);
                }
            }
            Section::Graphics(raw) => {
                5u8.hash(&mut hasher);
                raw.header.hash(&mut hasher);
                raw.lines.len().hash(&mut hasher);
                for line in &raw.lines {
                    line.hash(&mut hasher);
                }
            }
            Section::Unknown(raw) => {
                6u8.hash(&mut hasher);
                raw.header.hash(&mut hasher);
                raw.lines.len().hash(&mut hasher);
                for line in &raw.lines {
                    line.hash(&mut hasher);
                }
            }
        }
    }
    hasher.finish()
}

fn apply_ass_content(
    renderer: &mut AssSubRenderer,
    content: &mut AssContent,
) -> Result<(), String> {
    let _trace = perf_metrics::frame_trace::span("worker.subtitle_load");
    match content {
        AssContent::Script(script, edit) => {
            if let Some(mut_script) = Arc::get_mut(script) {
                let text = serialize_preview_script(
                    mut_script,
                    edit.as_ref().map(|(i, text)| (*i, text.as_str())),
                );
                renderer.load_ass_memory(&text).map_err(|e| e.to_string())
            } else {
                let base_text = ass_core::serialize_ass(script);
                renderer
                    .load_ass_memory(&base_text)
                    .map_err(|e| e.to_string())?;
                if let Some((idx, txt)) = edit.as_ref() {
                    let ev_only = serialize_preview_events_only(script, Some((*idx, txt.as_str())));
                    renderer
                        .replace_events_raw(&ev_only)
                        .map_err(|e| e.to_string())?;
                }
                Ok(())
            }
        }
        AssContent::Memory(text) => {
            let source = if text.trim().is_empty() {
                "[Script Info]\nScriptType: v4.00+\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n"
            } else {
                text.as_str()
            };
            renderer.load_ass_memory(source).map_err(|e| e.to_string())
        }
        AssContent::File(path) => renderer.load_ass_file(path).map_err(|e| e.to_string()),
        AssContent::WithEventsOverride { base, events_raw } => {
            apply_ass_content(renderer, base)?;
            renderer
                .replace_events_raw(events_raw)
                .map_err(|e| e.to_string())
        }
    }
}

/// Serializes only the `[Events]` section (with `Format:` and an optional single-line text
/// override) for fast `AssSubRenderer::replace_events_raw`, skipping `[Script Info]`,
/// `[V4+ Styles]`, `[Fonts]`, and `[Graphics]`.
fn serialize_preview_events_only(
    script: &ass_core::ScriptFile,
    edit: Option<(usize, &str)>,
) -> String {
    let Some(events_sec) = script.events_section() else {
        return String::from(
            "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
        );
    };
    let format = &events_sec.format;
    let mut out = String::with_capacity(
        events_sec
            .event_count()
            .saturating_mul(96)
            .saturating_add(128),
    );
    out.push_str("[Events]\nFormat: ");
    if format.is_empty() {
        out.push_str("Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text");
    } else {
        for (i, col) in format.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            out.push_str(col);
        }
    }
    out.push('\n');
    for (idx, ev) in events_sec.events().enumerate() {
        let text_override = edit.and_then(|(ei, txt)| (ei == idx).then_some(txt));
        ass_core::serializer::write_event_line_into(&mut out, ev, text_override, format);
        out.push('\n');
    }
    out
}

/// Keeps the document snapshot, including the original raw event line, reusable between amends.
fn serialize_preview_script(
    script: &mut ass_core::ScriptFile,
    edit: Option<(usize, &str)>,
) -> String {
    let original = edit.and_then(|(index, text)| {
        let event = script.events_section_mut()?.get_event_mut(index)?;
        if event.text() == text {
            return None;
        }
        let original = event.clone();
        event.set_text(text);
        Some((index, original))
    });
    let text = ass_core::serialize_ass(script);
    if let Some((index, event)) = original
        && let Some(target) = script
            .events_section_mut()
            .and_then(|events| events.get_event_mut(index))
    {
        *target = event;
    }
    text
}

fn snapshot_clean_sw_rgba_from_state(
    state: &mut WorkerState,
    frame_index: usize,
) -> Option<(u32, u32, Vec<u8>)> {
    if let Some(clean) = state
        .clean_paused_cache
        .iter()
        .find(|c| c.frame_index == frame_index && c.yuv.is_none() && !c.rgba.is_empty())
    {
        return Some((clean.width, clean.height, clean.rgba.clone()));
    }
    state.video.as_ref()?;
    let mut rgba = state.buffer_pool.pop().unwrap_or_default();
    rgba.clear();
    if let Ok(meta) = state.decode_software_uncached(frame_index, !state.playing, &mut rgba, None)
        && meta.exact
    {
        Some((meta.width, meta.height, rgba))
    } else {
        state.buffer_pool.push(rgba);
        None
    }
}

fn sw_ring_total_bytes(ring: &VecDeque<SwRgbFrame>) -> usize {
    ring.iter().map(SwRgbFrame::byte_len).sum()
}

fn take_recyclable_sw_frame(
    ring: &mut VecDeque<SwRgbFrame>,
    frame_index: usize,
    width: u32,
    height: u32,
    plane_len: usize,
    protected_center: usize,
) -> SwRgbFrame {
    let frame_bytes = plane_len.saturating_mul(3);
    let dup_pos = ring.iter().position(|f| f.frame_index == frame_index);
    let victim_pos = dup_pos.or_else(|| {
        let need_evict = ring.len() >= 3
            || sw_ring_total_bytes(ring).saturating_add(frame_bytes) > SW_TEMPORAL_RING_MAX_BYTES;
        if !need_evict {
            return None;
        }
        ring.iter()
            .position(|f| f.frame_index.abs_diff(protected_center) > 1)
    });
    if let Some(mut recycled) = victim_pos.and_then(|pos| ring.remove(pos)) {
        recycled.frame_index = frame_index;
        recycled.width = width;
        recycled.height = height;
        for ch in &mut recycled.channels {
            ch.resize(plane_len, 0);
        }
        recycled
    } else {
        SwRgbFrame {
            frame_index,
            width,
            height,
            channels: [
                vec![0u8; plane_len],
                vec![0u8; plane_len],
                vec![0u8; plane_len],
            ],
        }
    }
}

fn fill_sw_planes(frame: &mut SwRgbFrame, rgba: &[u8]) {
    let [r, g, b] = &mut frame.channels;
    for (((r, g), b), px) in r.iter_mut().zip(g).zip(b).zip(rgba.as_chunks::<4>().0) {
        *r = px[0];
        *g = px[1];
        *b = px[2];
    }
}

// The source field is already in the packed buffer, including its alpha;
// write back only the rows that were interpolated by the plane filter.
fn write_sw_interpolated_rows(
    rgba: &mut [u8],
    plane: &[u8],
    w: usize,
    c: usize,
    field: DeinterlaceField,
) {
    let start = match field {
        DeinterlaceField::Off => return,
        DeinterlaceField::TopFieldFirst => 1,
        DeinterlaceField::BottomFieldFirst => 0,
    };
    for (dst, src) in rgba
        .chunks_exact_mut(w * 4)
        .zip(plane.chunks_exact(w))
        .skip(start)
        .step_by(2)
    {
        for (px, &sample) in dst.as_chunks_mut::<4>().0.iter_mut().zip(src) {
            px[c] = sample;
        }
    }
}

// Prime only forward, exact, interlaced sequences with a previous neighbour. The packed
// buffer (including alpha) becomes the next foreground input, not a second decode.
fn prefetch_sw_neighbor(
    video: &mut HybridVideo,
    ring: &mut VecDeque<SwRgbFrame>,
    rgba: &mut Vec<u8>,
    index: usize,
    width: u32,
    height: u32,
) -> Option<(usize, i64, media::VideoFrameProps)> {
    let len = (width as usize).checked_mul(height as usize)?;
    let next = index.checked_add(1)?;
    if len.saturating_mul(9) > SW_TEMPORAL_RING_MAX_BYTES
        || !ring.iter().any(|f| {
            f.frame_index.checked_add(1) == Some(index) && (f.width, f.height) == (width, height)
        })
        || ring.iter().any(|f| f.frame_index == next)
    {
        return None;
    }
    let pts = video.try_decode_sdr_lookahead(next, rgba)?;
    if rgba.len() != len * 4 || (video.info().width, video.info().height) != (width, height) {
        return None;
    }
    let mut future = take_recyclable_sw_frame(ring, next, width, height, len, index);
    fill_sw_planes(&mut future, rgba);
    ring.push_back(future);
    Some((next, pts, video.last_frame_props()))
}

fn deinterlace_sw_spatial_in_place(
    scratch: &mut [Vec<u8>; 3],
    w: usize,
    h: usize,
    plane_len: usize,
    rgba_len: usize,
    rgba: &mut [u8],
    field: DeinterlaceField,
) {
    let [scratch, ch_in, _] = scratch;
    ch_in.resize(plane_len, 0);
    scratch.resize(plane_len, 0);
    for c in 0..3 {
        for (sample, px) in ch_in.iter_mut().zip(rgba[..rgba_len].as_chunks::<4>().0) {
            *sample = px[c];
        }
        render::deinterlace::deinterlace_plane_u8_into(
            ch_in, ch_in, ch_in, w, h, w, field, scratch,
        );
        write_sw_interpolated_rows(rgba, scratch, w, c, field);
    }
}

fn deinterlace_software_rgba(
    ring: &mut VecDeque<SwRgbFrame>,
    scratch: &mut [Vec<u8>; 3],
    frame_index: usize,
    width: u32,
    height: u32,
    rgba: &mut [u8],
    field: DeinterlaceField,
) {
    let w = width as usize;
    let h = height as usize;
    let Some(plane_len) = w.checked_mul(h) else {
        return;
    };
    let Some(rgba_len) = plane_len.checked_mul(4) else {
        return;
    };
    let Some(frame_bytes) = plane_len.checked_mul(3) else {
        return;
    };
    if w == 0 || h == 0 || rgba.len() < rgba_len {
        return;
    }

    if ring
        .back()
        .is_some_and(|back| back.width != width || back.height != height)
    {
        ring.clear();
    }

    // Temporal BWDIF needs all three frames. If they do not fit, use spatial ESTDIF
    // and keep `ring` at zero retained bytes so 4K/8K software frames stay strictly <= 18 MiB.
    if frame_bytes.saturating_mul(3) > SW_TEMPORAL_RING_MAX_BYTES {
        ring.clear();
        deinterlace_sw_spatial_in_place(scratch, w, h, plane_len, rgba_len, rgba, field);
        return;
    }

    let curr_frame = if let Some(pos) = ring.iter().position(|f| f.frame_index == frame_index)
        && let Some(cached) = ring.remove(pos)
    {
        cached
    } else {
        let mut current =
            take_recyclable_sw_frame(ring, frame_index, width, height, plane_len, frame_index);
        fill_sw_planes(&mut current, &rgba[..rgba_len]);
        current
    };

    // Require BOTH distinct `(frame_index - 1)` AND `(frame_index + 1)` neighbors in `ring` for
    // temporal BWDIF; pass `(curr, curr, curr)` when either neighbor is absent (spatial ESTDIF).
    let prev_pos = frame_index
        .checked_sub(1)
        .and_then(|p| ring.iter().position(|f| f.frame_index == p));
    let next_pos = frame_index
        .checked_add(1)
        .and_then(|n| ring.iter().position(|f| f.frame_index == n));
    let temporal_pair = prev_pos.zip(next_pos).filter(|(p, n)| p != n);

    let out = &mut scratch[0];
    out.resize(plane_len, 0);
    for c in 0..3 {
        let curr_plane = curr_frame.channels[c].as_slice();
        let (prev_plane, next_plane) = match temporal_pair {
            Some((pi, ni)) => (
                ring[pi].channels[c].as_slice(),
                ring[ni].channels[c].as_slice(),
            ),
            None => (curr_plane, curr_plane),
        };
        render::deinterlace::deinterlace_plane_u8_into(
            prev_plane, curr_plane, next_plane, w, h, w, field, out,
        );
        write_sw_interpolated_rows(rgba, out, w, c, field);
    }

    while ring.len() >= 3
        || sw_ring_total_bytes(ring).saturating_add(frame_bytes) > SW_TEMPORAL_RING_MAX_BYTES
    {
        if ring.pop_front().is_none() {
            break;
        }
    }
    ring.push_back(curr_frame);
}

#[inline]
const fn pre_overlay_matches(frame: &ReadyFrame, meta: Option<(u32, u32, i64)>) -> bool {
    let Some((w, h, pts_ms)) = meta else {
        return false;
    };
    frame.width == w && frame.height == h && frame.pts_ms == pts_ms
}

#[derive(Default)]
struct CoalesceSegment {
    ass_snapshot: Option<PlayerCmd>,
    ass_events_raw: Option<String>,
    ass_edit: PendingAssEdit,
    request_frame: Option<(usize, bool, u64)>,
    prefetch_frame: Option<usize>,
}

impl CoalesceSegment {
    fn flush(&mut self, out: &mut Vec<PlayerCmd>) {
        if let Some(mut snap) = self.ass_snapshot.take() {
            if let Some(events) = self.ass_events_raw.take() {
                out.push(snap);
                out.push(PlayerCmd::ReplaceEventsRaw(events));
                if let PendingAssEdit::Edit(edit) = std::mem::take(&mut self.ass_edit) {
                    out.push(PlayerCmd::EditAssText(edit));
                }
            } else if let PendingAssEdit::Edit(edit) = std::mem::take(&mut self.ass_edit) {
                if let PlayerCmd::LoadAssScript(_, prev_edit) = &mut snap {
                    *prev_edit = edit;
                    out.push(snap);
                } else {
                    out.push(snap);
                    out.push(PlayerCmd::EditAssText(edit));
                }
            } else {
                out.push(snap);
            }
        } else {
            if let Some(events) = self.ass_events_raw.take() {
                out.push(PlayerCmd::ReplaceEventsRaw(events));
            }
            if let PendingAssEdit::Edit(edit) = std::mem::take(&mut self.ass_edit) {
                out.push(PlayerCmd::EditAssText(edit));
            }
        }

        if let Some((target, playback, request)) = self.request_frame.take() {
            self.prefetch_frame = None;
            out.push(PlayerCmd::RequestFrame {
                target,
                playback,
                request,
            });
        } else if let Some(target) = self.prefetch_frame.take() {
            out.push(PlayerCmd::PrefetchFrame(target));
        }
    }
}

fn push_barrier_coalescing_motion(out: &mut Vec<PlayerCmd>, cmd: PlayerCmd) {
    match cmd {
        PlayerCmd::SeekFrame(target) | PlayerCmd::PlaybackFrame(target) => {
            let mut seek = matches!(cmd, PlayerCmd::SeekFrame(_));
            while matches!(
                out.last(),
                Some(
                    PlayerCmd::SeekFrame(_) | PlayerCmd::PlaybackFrame(_) | PlayerCmd::StepFrame(_)
                )
            ) {
                seek |= matches!(
                    out.pop(),
                    Some(PlayerCmd::SeekFrame(_) | PlayerCmd::StepFrame(_))
                );
            }
            out.push(if seek {
                PlayerCmd::SeekFrame(target)
            } else {
                PlayerCmd::PlaybackFrame(target)
            });
        }
        PlayerCmd::StepFrame(delta) => match out.last_mut() {
            Some(PlayerCmd::StepFrame(prev)) => {
                *prev = prev.saturating_add(delta);
            }
            Some(PlayerCmd::SeekFrame(prev_target)) => {
                *prev_target = prev_target.saturating_add_signed(delta);
            }
            _ => out.push(PlayerCmd::StepFrame(delta)),
        },
        other => out.push(other),
    }
}

fn coalesce_commands(cmds: Vec<PlayerCmd>) -> Vec<PlayerCmd> {
    let mut out: Vec<PlayerCmd> = Vec::with_capacity(cmds.len());
    let mut seg = CoalesceSegment::default();
    for cmd in cmds {
        match cmd {
            PlayerCmd::FrameSlotAvailable => {}
            PlayerCmd::RequestFrame {
                target,
                playback,
                request,
            } => {
                let combined_playback = seg
                    .request_frame
                    .map_or(playback, |(_, prev_pb, _)| prev_pb && playback);
                seg.request_frame = Some((target, combined_playback, request));
            }
            PlayerCmd::LoadAssMemory(text) => {
                seg.ass_snapshot = Some(PlayerCmd::LoadAssMemory(text));
                seg.ass_events_raw = None;
                seg.ass_edit = PendingAssEdit::None;
            }
            PlayerCmd::ReplaceEventsRaw(events) => {
                seg.ass_events_raw = Some(events);
                seg.ass_edit = PendingAssEdit::None;
            }
            PlayerCmd::LoadAssScript(script, edit) => {
                seg.ass_snapshot = Some(PlayerCmd::LoadAssScript(script, edit));
                seg.ass_events_raw = None;
                seg.ass_edit = PendingAssEdit::None;
            }
            PlayerCmd::AssSlotUpdated => {
                seg.ass_snapshot = Some(PlayerCmd::AssSlotUpdated);
                seg.ass_events_raw = None;
                seg.ass_edit = PendingAssEdit::None;
            }
            PlayerCmd::EditAssText(edit) => {
                if seg.ass_events_raw.is_none()
                    && let Some(PlayerCmd::LoadAssScript(_, previous)) = &mut seg.ass_snapshot
                {
                    *previous = edit;
                } else {
                    seg.ass_edit = PendingAssEdit::Edit(edit);
                }
            }
            PlayerCmd::PrefetchFrame(target) => {
                seg.prefetch_frame = Some(target);
            }
            barrier => {
                seg.flush(&mut out);
                push_barrier_coalescing_motion(&mut out, barrier);
            }
        }
    }
    seg.flush(&mut out);
    out
}

#[allow(clippy::too_many_arguments, clippy::fn_params_excessive_bools)]
fn worker_loop(
    cmd_rx: &mpsc::Receiver<PlayerCmd>,
    evt_tx: &mpsc::Sender<PlayerEvent>,
    recycle_rx: &mpsc::Receiver<Vec<u8>>,
    latest_open_id: &AtomicU64,
    queued_frames: &AtomicUsize,
    frame_arrival: &FrameArrivalSlot,
    pending_ass: &PendingAssSlot,
    initial_ass: &str,
    idle_preindex_siblings: bool,
    index_cache_max_mb: u64,
    ctx: &egui::Context,
    hardware: bool,
    instant_open: bool,
    playback_drive: PlaybackDrive,
    activity: Arc<media::verify_scheduler::VerifyActivity>,
    worker_threads: u32,
    hw_accel_d3d11va: bool,
    video_provider: crate::ProviderPreference,
) {
    let mut state = WorkerState::new(
        initial_ass.to_owned(),
        idle_preindex_siblings,
        index_cache_max_mb,
        hardware,
        instant_open,
        playback_drive,
        activity,
    );
    state.worker_threads = worker_threads;
    state.hw_accel_d3d11va = hw_accel_d3d11va;
    state.video_provider = video_provider;
    state.pending_ass = Arc::clone(pending_ass);
    state.frame_arrival = Some(Arc::clone(frame_arrival));

    loop {
        drain_recycled_buffers(&mut state, recycle_rx);
        let cmd = match recv_next_cmd(cmd_rx, &state, queued_frames) {
            NextCmd::Command(c) => Some(c),
            NextCmd::IdleTick => None,
            NextCmd::ContinueWait => continue,
            NextCmd::Disconnected => break,
        };

        if let Some(first) = cmd {
            let mut batch = vec![first];
            while let Ok(next_c) = cmd_rx.try_recv() {
                batch.push(next_c);
            }
            let mut coalesced = coalesce_commands(batch).into_iter().peekable();
            while let Some(next_c) = coalesced.next() {
                let defer_ass_redraw = matches!(
                    coalesced.peek(),
                    Some(
                        PlayerCmd::RequestFrame { .. }
                            | PlayerCmd::LoadAssMemory(_)
                            | PlayerCmd::ReplaceEventsRaw(_)
                            | PlayerCmd::LoadAssScript(..)
                            | PlayerCmd::EditAssText(_)
                            | PlayerCmd::AssSlotUpdated
                    )
                );
                if !handle_command_inner(
                    next_c,
                    &mut state,
                    evt_tx,
                    latest_open_id,
                    queued_frames,
                    ctx,
                    defer_ass_redraw,
                ) {
                    return;
                }
            }
        }

        match state.poll_pending_renderer() {
            Ok(true) => {
                if state.subtitle_redraw_pending
                    || (state.video.is_some()
                        && !state.playing
                        && state
                            .displayed_pts
                            .is_some_and(|pts| state.ass_script.has_events_at(pts)))
                {
                    state.subtitle_redraw_pending = true;
                    redraw_pending_subtitles(&mut state, evt_tx, queued_frames, ctx);
                }
            }
            Ok(false) => {}
            Err(err) => {
                state.report_ass_error(evt_tx, err);
                ctx.request_repaint();
            }
        }
        poll_exact_index(&mut state, evt_tx, queued_frames, ctx);
        manage_preindexer(&mut state, evt_tx, ctx);
        if queued_frames.load(Ordering::Relaxed) < MAX_QUEUED_FRAMES
            && let Some((target, playback)) = state.deferred_frame.take()
        {
            emit_frame(&mut state, target, playback, evt_tx, queued_frames, ctx);
        }

        if state.playing && state.playback_drive == PlaybackDrive::Worker {
            step_playback(&mut state, evt_tx, queued_frames, ctx);
        } else if let Some(target) = state.lookahead_target() {
            prefetch_hardware(&mut state, target);
        } else if !state.playing
            && let Some(target) = state.pending_prefetch.take()
        {
            prefetch_paused_frame(&mut state, target, Some(evt_tx));
        }
    }
}

fn prefetch_paused_frame(
    state: &mut WorkerState,
    target: usize,
    evt_tx: Option<&mpsc::Sender<PlayerEvent>>,
) {
    if state.video.is_none()
        || state
            .clean_paused_cache
            .iter()
            .any(|c| c.frame_index == target)
    {
        return;
    }
    if let Some(v) = state.video.as_ref()
        && target >= v.info().num_frames
    {
        return;
    }
    if let Ok(Some(frame)) = state.decode_hardware(target, false, evt_tx) {
        state.cache_clean_hw_frame(&frame);
        return;
    }
    let mut rgba = state.buffer_pool.pop().unwrap_or_default();
    if state
        .decode_software_uncached(target, true, &mut rgba, evt_tx)
        .is_err()
        || !rgba.is_empty()
    {
        state.buffer_pool.push(rgba);
    }
}

fn prefetch_hardware(state: &mut WorkerState, target: usize) {
    // Lookahead is optional. The foreground request owns errors and can retry the frame.
    match state.decode_hardware(target, true, None) {
        Ok(Some(frame)) => state.lookahead.push_back(frame),
        Ok(None) | Err(_) => state.lookahead_limit = 0,
    }
}

enum NextCmd {
    Command(PlayerCmd),
    IdleTick,
    ContinueWait,
    Disconnected,
}

fn drain_recycled_buffers(state: &mut WorkerState, recycle_rx: &mpsc::Receiver<Vec<u8>>) {
    let cap = state.pool_cap();
    while let Ok(buf) = recycle_rx.try_recv() {
        if state.buffer_pool.len() < cap {
            state.buffer_pool.push(buf);
        }
    }
    state.trim_pool();
}

fn recv_next_cmd(
    cmd_rx: &mpsc::Receiver<PlayerCmd>,
    state: &WorkerState,
    queued_frames: &AtomicUsize,
) -> NextCmd {
    let needs_poll = state
        .video
        .as_ref()
        .is_some_and(|v| v.is_indexing() || v.has_pending_audio())
        || state.preindex.is_some()
        || (state.idle_preindex_siblings && !state.preindex_attempted && state.video.is_some());
    if state.playing && state.playback_drive == PlaybackDrive::Worker && state.video.is_some() {
        if queued_frames.load(Ordering::Relaxed) < MAX_QUEUED_FRAMES {
            match cmd_rx.try_recv() {
                Ok(c) => NextCmd::Command(c),
                Err(mpsc::TryRecvError::Empty) => NextCmd::IdleTick,
                Err(mpsc::TryRecvError::Disconnected) => NextCmd::Disconnected,
            }
        } else {
            match cmd_rx.recv_timeout(Duration::from_millis(4)) {
                Ok(c) => NextCmd::Command(c),
                Err(mpsc::RecvTimeoutError::Timeout) => NextCmd::ContinueWait,
                Err(mpsc::RecvTimeoutError::Disconnected) => NextCmd::Disconnected,
            }
        }
    } else if state.lookahead_target().is_some()
        || (!state.playing && state.pending_prefetch.is_some())
    {
        match cmd_rx.try_recv() {
            Ok(c) => NextCmd::Command(c),
            Err(mpsc::TryRecvError::Empty) => NextCmd::IdleTick,
            Err(mpsc::TryRecvError::Disconnected) => NextCmd::Disconnected,
        }
    } else if state.pending_renderer_rx.is_some() {
        match cmd_rx.recv_timeout(Duration::from_millis(40)) {
            Ok(c) => NextCmd::Command(c),
            Err(mpsc::RecvTimeoutError::Timeout) => NextCmd::IdleTick,
            Err(mpsc::RecvTimeoutError::Disconnected) => NextCmd::Disconnected,
        }
    } else if needs_poll {
        match cmd_rx.recv_timeout(EXACT_POLL_INTERVAL) {
            Ok(c) => NextCmd::Command(c),
            Err(mpsc::RecvTimeoutError::Timeout) => NextCmd::IdleTick,
            Err(mpsc::RecvTimeoutError::Disconnected) => NextCmd::Disconnected,
        }
    } else {
        match cmd_rx.recv() {
            Ok(c) => NextCmd::Command(c),
            Err(_) => NextCmd::Disconnected,
        }
    }
}

fn notify_frame_arrival(slot: Option<&FrameArrivalSlot>, frame_index: usize, request: u64) {
    if let Some(shared) = slot {
        let (lock, cvar) = &**shared;
        *lock.lock().unwrap_or_else(PoisonError::into_inner) = (Some(frame_index), request);
        cvar.notify_all();
    }
}

fn step_playback(
    state: &mut WorkerState,
    evt_tx: &mpsc::Sender<PlayerEvent>,
    queued_frames: &AtomicUsize,
    ctx: &egui::Context,
) {
    let num_frames = state.video.as_ref().map_or(0, |v| v.info().num_frames);
    if num_frames == 0 {
        state.set_playing(false);
        return;
    }
    let target = state.current_frame + 1;
    let next_frame = if target < num_frames {
        target
    } else if state.loop_playback {
        0
    } else {
        state.set_playing(false);
        redraw_pending_subtitles(state, evt_tx, queued_frames, ctx);
        let _ = evt_tx.send(PlayerEvent::PlaybackEnded);
        ctx.request_repaint();
        return;
    };

    match state.render_frame(next_frame, false, true, evt_tx) {
        Ok(frame) => {
            let arrival = (frame.frame_index, frame.request);
            state.subtitle_redraw_pending = false;
            state.current_frame = next_frame;
            state.displayed_pts = Some(frame.pts_ms);
            state.displayed_pts_ns = frame.source_pts;
            state.displayed_exact = frame.exact;
            queued_frames.fetch_add(1, Ordering::Relaxed);
            let _ = evt_tx.send(PlayerEvent::Frame(frame));
            notify_frame_arrival(state.frame_arrival.as_ref(), arrival.0, arrival.1);
            ctx.request_repaint();
        }
        Err(err) => {
            state.set_playing(false);
            let _ = evt_tx.send(PlayerEvent::Error(err));
            ctx.request_repaint();
        }
    }
}

enum PredecodedFirstFrame {
    Deferred,
    Hardware(ReadyFrame),
    Software {
        rgba: Vec<u8>,
        pts_ms: i64,
        source_pts: Option<i64>,
        width: u32,
        height: u32,
        exact: bool,
        decode_ms: f32,
    },
    Error(String),
}

fn predecode_first_frame(
    state: &mut WorkerState,
    evt_tx: &mpsc::Sender<PlayerEvent>,
    queued_frames: &AtomicUsize,
) -> PredecodedFirstFrame {
    if state.playback_drive == PlaybackDrive::Transport
        && queued_frames.load(Ordering::Relaxed) >= MAX_QUEUED_FRAMES
    {
        state.deferred_frame = Some((0, false));
        return PredecodedFirstFrame::Deferred;
    }
    state.deferred_frame = None;
    state.pause_preindex_for_activity();
    if let Some(video) = &state.video {
        video.note_activity();
    }
    let cache_clean = !state.playing;
    match state.decode_hardware(0, false, Some(evt_tx)) {
        Ok(Some(frame)) => {
            if cache_clean {
                state.cache_clean_hw_frame(&frame);
            }
            return PredecodedFirstFrame::Hardware(frame);
        }
        Ok(None) => {}
        Err(err) => return PredecodedFirstFrame::Error(err),
    }

    let mut rgba = state.buffer_pool.pop().unwrap_or_default();
    match state.decode_software_uncached(0, cache_clean, &mut rgba, Some(evt_tx)) {
        Ok(meta) => PredecodedFirstFrame::Software {
            rgba,
            pts_ms: meta.pts_ms,
            source_pts: meta.source_pts,
            width: meta.width,
            height: meta.height,
            exact: meta.exact,
            decode_ms: meta.decode_ms,
        },
        Err(err) => {
            state.buffer_pool.push(rgba);
            PredecodedFirstFrame::Error(err)
        }
    }
}

fn finish_first_frame(
    state: &mut WorkerState,
    predecoded: PredecodedFirstFrame,
    evt_tx: &mpsc::Sender<PlayerEvent>,
    queued_frames: &AtomicUsize,
    ctx: &egui::Context,
) {
    let ready = match predecoded {
        PredecodedFirstFrame::Deferred => return,
        PredecodedFirstFrame::Error(err) => Err(err),
        PredecodedFirstFrame::Hardware(frame) => state.render_hardware(frame),
        PredecodedFirstFrame::Software {
            mut rgba,
            pts_ms,
            source_pts,
            width,
            height,
            exact,
            decode_ms,
        } => {
            let t_render = Instant::now();
            let rot_deg = state.effective_rotation_deg();
            let (disp_w, disp_h) = render::display_dimensions_for_rotation(width, height, rot_deg);
            let render_res = match state.should_render_subtitles(pts_ms) {
                Ok(true) => match state.ensure_renderer(disp_w, disp_h) {
                    Ok(renderer) => {
                        let _trace = perf_metrics::frame_trace::span("worker.rgba_overlay");
                        renderer
                            .render_and_blend_rotated_rgba(
                                pts_ms, &mut rgba, width, height, rot_deg,
                            )
                            .map(|_| ())
                            .map_err(|e| e.to_string())
                    }
                    Err(err) => Err(err),
                },
                Ok(false) => Ok(()),
                Err(err) => Err(err),
            };
            let render_ms = t_render.elapsed().as_secs_f32() * 1000.0;
            match render_res {
                Ok(()) => {
                    let preview_image = (state.playback_drive == PlaybackDrive::Transport)
                        .then(|| prepare_preview_image(&mut rgba, width, height))
                        .flatten();
                    Ok(ReadyFrame {
                        generation: state.generation,
                        request: state.frame_request,
                        frame_index: 0,
                        pts_ms,
                        source_pts,
                        exact,
                        width,
                        height,
                        rgba,
                        preview_image,
                        yuv: None,
                        decode_ms,
                        render_ms,
                    })
                }
                Err(err) => {
                    state.buffer_pool.push(rgba);
                    Err(err)
                }
            }
        }
    };
    match ready {
        Ok(frame) => {
            let arrival = (frame.frame_index, frame.request);
            state.subtitle_redraw_pending = false;
            state.current_frame = 0;
            state.displayed_pts = Some(frame.pts_ms);
            state.displayed_pts_ns = frame.source_pts;
            state.displayed_exact = frame.exact;
            queued_frames.fetch_add(1, Ordering::Relaxed);
            let _ = evt_tx.send(PlayerEvent::Frame(frame));
            notify_frame_arrival(state.frame_arrival.as_ref(), arrival.0, arrival.1);
        }
        Err(err) => {
            let _ = evt_tx.send(PlayerEvent::Error(err));
        }
    }
    state.trim_pool();
    ctx.request_repaint();
}

// Reason: orchestrates sequential open, cancel, probe, fallback, and preindex transitions.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn handle_open_video(
    path: &Path,
    track: i32,
    open_id: u64,
    cancel: &Arc<AtomicBool>,
    state: &mut WorkerState,
    evt_tx: &mpsc::Sender<PlayerEvent>,
    latest_open_id: &AtomicU64,
    queued_frames: &AtomicUsize,
    ctx: &egui::Context,
) {
    state.deferred_frame = None;
    state.set_playing(false);
    state.clear_clean_paused();
    state.pending_prefetch = None;
    state.display_rotation_deg = 0;
    state.manual_rotation_override = None;
    state.sar = (1, 1);
    state.hw_prior_plane = None;
    state.hw_prev_plane = None;
    state.sw_temporal_ring.clear();
    state.sw_next = None;
    state.stop_preindex(evt_tx);
    state.current_video_path = None;
    // Closing the previous file retires heavy BestSource/FFmpeg teardown onto the reaper.
    if let Some(prev_video) = state.video.take() {
        crate::reaper::retire(prev_video);
    }
    state.hardware_failed = false;
    state.audio_reported = false;
    state.buffer_pool.clear();
    state.buffer_pool.shrink_to_fit();
    state.generation = state.generation.wrapping_add(1);
    if cancel.load(Ordering::Acquire) || open_id != latest_open_id.load(Ordering::Acquire) {
        if open_id == latest_open_id.load(Ordering::Acquire) {
            let _ = evt_tx.send(PlayerEvent::IndexingCancelled);
            ctx.request_repaint();
        }
        return;
    }
    let bestsource = media::BestSourceOptions {
        track,
        threads: i32::try_from(state.worker_threads).unwrap_or(i32::MAX),
        ..Default::default()
    };
    let opts = HybridOptions {
        fast: fast_open_for_video_provider(state.video_provider),
        bestsource,
        activity: state.instant_open.then(|| Arc::clone(&state.activity)),
        cancel: Some(Arc::clone(cancel)),
        instant_open: state.instant_open,
        index_audio: !state.instant_open,
        store: configured_store(state.index_cache_max_mb),
        hw_accel_d3d11va: state.hw_accel_d3d11va,
        ..HybridOptions::default()
    };
    let mut last_report = Instant::now();
    let subtitles_needed_now =
        state.renderer.is_none() && state.ass_script.has_events_within(2_000);
    if state.renderer.is_none() && !subtitles_needed_now && state.pending_renderer_rx.is_none() {
        let (tx, rx) = mpsc::sync_channel(1);
        if thread::Builder::new()
            .name("hlouis-sub-renderer".to_owned())
            .spawn(move || {
                let _ = tx.send(AssSubRenderer::new(1920, 1080).map_err(|e| e.to_string()));
            })
            .is_ok()
        {
            state.pending_renderer_rx = Some(rx);
        }
    }
    let mut prebuilt_renderer = None;
    let predecoded_first = std::thread::scope(|scope| {
        // Prewarm the shared D3D11VA device on a detached thread so software fallback or cold
        // QuickVideo opens never stall waiting at scope exit if D3D11 init runs longer than frame 0.
        if state.hardware && !state.hardware_failed {
            let _ = std::thread::Builder::new()
                .name("hlouis-d3d11-prewarm".into())
                .spawn(media::BestSourceProvider::prewarm_d3d11);
        }
        let renderer_job =
            (subtitles_needed_now && state.pending_renderer_rx.is_none()).then(|| {
                let mut ass_script =
                    std::mem::replace(&mut state.ass_script, AssContent::Memory(String::new()));
                scope.spawn(move || {
                    let res = AssSubRenderer::new(1920, 1080)
                        .map_err(|e| e.to_string())
                        .and_then(|mut r| {
                            apply_ass_content(&mut r, &mut ass_script)?;
                            Ok(r)
                        });
                    (ass_script, res)
                })
            });
        let res = HybridVideo::open(path, &opts, cancel, |current, total| {
            if open_id == latest_open_id.load(Ordering::Acquire)
                && (last_report.elapsed() >= Duration::from_millis(50) || current == total)
            {
                last_report = Instant::now();
                let _ = evt_tx.send(PlayerEvent::IndexingProgress { current, total });
                ctx.request_repaint();
            }
        });
        let predecoded = match res {
            Ok(mut video) => {
                if open_id == latest_open_id.load(Ordering::Acquire) {
                    video.set_limits(state.frame_cache_max_bytes, 0);
                    let notice = video.take_fallback_notice();
                    let initial_progress = video.index_progress();
                    let info = video.info().clone();
                    let rotation_deg = video.stream_metadata().rotation_deg;
                    let file_name = path.file_name().map_or_else(
                        || path.display().to_string(),
                        |n| n.to_string_lossy().into_owned(),
                    );
                    let selected_track = video.selected_track();
                    state.display_rotation_deg = rotation_deg;
                    state.sar = info.sar();
                    state.video = Some(video);
                    state.hardware_failed = false;
                    state.lookahead_limit = 0;
                    state.audio_reported = false;
                    state.current_video_path = Some(path.to_path_buf());
                    state.displayed_pts = None;
                    state.displayed_pts_ns = None;
                    state.displayed_exact = false;
                    state.current_frame = 0;
                    state.preindex_attempted = false;
                    let _ = evt_tx.send(PlayerEvent::VideoReady { info, file_name });
                    let _ = evt_tx.send(PlayerEvent::VideoDisplayRotation(rotation_deg));
                    if let Ok(tracks) = media::list_video_tracks(path) {
                        let entries = crate::factory::to_video_track_entries(tracks);
                        let active_stream_index =
                            resolve_active_video_track_index(track, selected_track, &entries);
                        let _ = evt_tx.send(PlayerEvent::VideoTracks {
                            entries,
                            active_stream_index,
                        });
                    }
                    ctx.request_repaint();
                    if let Some(msg) = notice {
                        let _ = evt_tx.send(PlayerEvent::ProviderNotice(msg));
                    }
                    // Cached / no-audio / index_audio=false files already know their audio outcome.
                    report_audio_outcome(state, evt_tx, ctx);
                    if let Some(p) = initial_progress {
                        state.last_exact_report = Instant::now();
                        let _ = evt_tx.send(PlayerEvent::ExactIndexing {
                            phase: p.phase,
                            fraction: p.fraction,
                            eta_secs: p.eta.map(|d| d.as_secs()),
                        });
                    }
                    Some(predecode_first_frame(state, evt_tx, queued_frames))
                } else {
                    None
                }
            }
            Err(MediaError::Cancelled) => {
                if open_id == latest_open_id.load(Ordering::Acquire) {
                    let _ = evt_tx.send(PlayerEvent::IndexingCancelled);
                    ctx.request_repaint();
                }
                None
            }
            Err(err) => {
                if open_id == latest_open_id.load(Ordering::Acquire) {
                    let _ = evt_tx.send(PlayerEvent::Error(err.to_string()));
                    ctx.request_repaint();
                }
                None
            }
        };
        if let Some(job) = renderer_job
            && let Ok((ass_script, renderer_res)) = job.join()
        {
            state.ass_script = ass_script;
            match renderer_res {
                Ok(renderer) => prebuilt_renderer = Some(renderer),
                Err(err) => {
                    if open_id == latest_open_id.load(Ordering::Acquire) {
                        state.report_ass_error(evt_tx, err);
                        ctx.request_repaint();
                    }
                }
            }
        }
        predecoded
    });
    if let Some(renderer) = prebuilt_renderer {
        state.renderer = Some(renderer);
        state.renderer_track_matches_script_header = true;
        state.sync_loaded_header_hash();
    }
    if let Some(predecoded) = predecoded_first {
        finish_first_frame(state, predecoded, evt_tx, queued_frames, ctx);
    }
}

/// Sends `ExactAudioReady` / `ExactAudioFailed` exactly once per opened file (the audio gate of
/// the decoder opens on it), whatever order audio and video indexing finished in.
fn report_audio_outcome(
    state: &mut WorkerState,
    evt_tx: &mpsc::Sender<PlayerEvent>,
    ctx: &egui::Context,
) {
    if state.audio_reported {
        return;
    }
    let Some(video) = state.video.as_mut() else {
        return;
    };
    let evt = match video.poll_audio() {
        AudioUpgradeStatus::Ready | AudioUpgradeStatus::NoAudio => PlayerEvent::ExactAudioReady,
        AudioUpgradeStatus::Failed(err) => PlayerEvent::ExactAudioFailed(err.to_string()),
        AudioUpgradeStatus::Pending => return,
    };
    state.audio_reported = true;
    let _ = evt_tx.send(evt);
    ctx.request_repaint();
}

fn handle_exact_upgrade_switched(
    state: &mut WorkerState,
    had_packets: bool,
    evt_tx: &mpsc::Sender<PlayerEvent>,
    queued_frames: &AtomicUsize,
    ctx: &egui::Context,
) {
    let Some(video) = state.video.as_ref() else {
        return;
    };
    state.hardware_failed = false;
    let info = video.info().clone();
    let frame_numbers_changed = had_packets && !video.verified_frame_numbers_match();
    let timeline_unchanged = state.displayed_exact && video.verified_timeline_matches();
    let preserve_cached_frames = video.verified_timeline_matches() && !frame_numbers_changed;
    let still_indexing = video.is_indexing();
    let exact_rotation = video.stream_metadata().rotation_deg;
    state.display_rotation_deg = exact_rotation;
    state.sar = info.sar();
    let pts_ms = state.displayed_pts.unwrap_or(0);
    let mapped = remap_position(
        video,
        &info,
        state.current_frame,
        pts_ms,
        state.displayed_pts_ns,
    );
    reconcile_caches_after_upgrade(state, preserve_cached_frames);
    if state.instant_open && frame_numbers_changed {
        let _ = evt_tx.send(PlayerEvent::VerifiedFrameNumbersChanged);
    }
    state.current_frame = mapped as usize;
    let position = state.instant_open.then_some((pts_ms, mapped));
    let _ = evt_tx.send(PlayerEvent::VideoDisplayRotation(exact_rotation));
    let _ = evt_tx.send(PlayerEvent::ExactReady {
        info,
        position,
        timeline_unchanged,
    });
    if !state.playing && !state.instant_open {
        state.generation = state.generation.wrapping_add(1);
        emit_seek_frame(state, state.current_frame, evt_tx, queued_frames, ctx);
    }
    if still_indexing && let Some(p) = state.video.as_ref().and_then(HybridVideo::index_progress) {
        let _ = evt_tx.send(PlayerEvent::ExactIndexing {
            phase: p.phase,
            fraction: p.fraction,
            eta_secs: p.eta.map(|d| d.as_secs()),
        });
    }
    ctx.request_repaint();
}

/// Reports background video/audio index progress and switches to the exact provider when ready.
fn poll_exact_index(
    state: &mut WorkerState,
    evt_tx: &mpsc::Sender<PlayerEvent>,
    queued_frames: &AtomicUsize,
    ctx: &egui::Context,
) {
    report_audio_outcome(state, evt_tx, ctx);
    let Some(video) = state.video.as_mut() else {
        return;
    };
    if !video.is_indexing() {
        return;
    }

    let target_before_packet = video.info().frame_pts_ms.get(state.current_frame).copied();
    match video.poll_packet_map() {
        Ok(true) => {
            let info = video.info().clone();
            let pts_ms = if state.displayed_exact {
                state.displayed_pts
            } else {
                target_before_packet
            }
            .unwrap_or(0);
            let ns = state.displayed_pts_ns.filter(|_| state.displayed_exact);
            let position = (
                pts_ms,
                remap_position(video, &info, state.current_frame, pts_ms, ns),
            );
            publish_packet_ready(state, info, position, evt_tx, queued_frames, ctx);
            return;
        }
        Ok(false) => {}
        Err(e) => {
            let _ = evt_tx.send(PlayerEvent::ProviderNotice(e.to_string()));
            ctx.request_repaint();
        }
    }
    let had_packets = video.kind() == media::ProviderKind::Quick && video.time_map().is_some();
    match video.poll_upgrade() {
        UpgradeStatus::Switched => {
            handle_exact_upgrade_switched(state, had_packets, evt_tx, queued_frames, ctx);
            return;
        }
        UpgradeStatus::Failed(err) => {
            let _ = evt_tx.send(PlayerEvent::ExactIndexFailed(err.to_string()));
            ctx.request_repaint();
            return;
        }
        UpgradeStatus::Pending | UpgradeStatus::Done => {}
    }

    if let Some(video) = state.video.as_mut()
        && state.last_exact_report.elapsed() >= EXACT_POLL_INTERVAL
    {
        state.last_exact_report = Instant::now();
        if let Some(p) = video
            .index_progress()
            .filter(|p| !(state.audio_reported && p.phase == IndexPhase::Audio))
        {
            let _ = evt_tx.send(PlayerEvent::ExactIndexing {
                phase: p.phase,
                fraction: p.fraction,
                eta_secs: p.eta.map(|d| d.as_secs()),
            });
            ctx.request_repaint();
        }
    }
}

fn publish_packet_ready(
    state: &mut WorkerState,
    info: VideoInfo,
    position: (i64, u32),
    evt_tx: &mpsc::Sender<PlayerEvent>,
    queued_frames: &AtomicUsize,
    ctx: &egui::Context,
) {
    state.clear_clean_paused();
    state.discard_lookahead();
    state.hw_prior_plane = None;
    state.hw_prev_plane = None;
    state.sw_temporal_ring.clear();
    state.sw_next = None;
    state.current_frame = position.1 as usize;
    state.sar = info.sar();
    if state.hardware && !state.playing {
        // Present the first hardware frame before the transport can start its clock.
        state.generation = state.generation.wrapping_add(1);
        emit_seek_frame(state, state.current_frame, evt_tx, queued_frames, ctx);
    }
    let _ = evt_tx.send(PlayerEvent::PacketReady { info, position });
    ctx.request_repaint();
}

fn remap_position(
    video: &HybridVideo,
    info: &VideoInfo,
    old: usize,
    ms: i64,
    ns: Option<i64>,
) -> u32 {
    let fallback = app_core::transport::timecodes_for(
        &info.frame_pts_ms,
        u64::try_from(info.fps_num).unwrap_or(24_000),
        u64::try_from(info.fps_den).unwrap_or(1_001),
    )
    .map_or(0, |tc| {
        tc.time_ms_to_frame(ms, keyframes::TimeType::Exact) as usize
    })
    .min(info.num_frames.saturating_sub(1));
    let frame = if let (Some(ns), Some(map)) = (ns, video.time_map()) {
        map.remap(old, ns, fallback)
    } else {
        fallback
    };
    u32::try_from(frame).unwrap_or(u32::MAX)
}

#[must_use]
fn resolve_active_video_track_index(
    requested_track: i32,
    selected_track: Option<i32>,
    entries: &[app_core::media::VideoTrackInfo],
) -> Option<i32> {
    selected_track
        .or_else(|| (requested_track >= 0).then_some(requested_track))
        .or_else(|| {
            entries
                .iter()
                .find(|e| e.is_default)
                .or_else(|| entries.first())
                .map(|e| e.stream_index)
        })
}

impl WorkerState {
    fn apply_software_deinterlace(
        &mut self,
        frame_index: usize,
        width: u32,
        height: u32,
        exact: bool,
        deint_field: DeinterlaceField,
        rgba: &mut [u8],
    ) -> Result<(), String> {
        let video = self
            .video
            .as_mut()
            .ok_or_else(|| "no video loaded".to_owned())?;
        if exact {
            self.sw_next = prefetch_sw_neighbor(
                video,
                &mut self.sw_temporal_ring,
                &mut self.sw_deint_scratch[2],
                frame_index,
                width,
                height,
            );
        }
        deinterlace_software_rgba(
            &mut self.sw_temporal_ring,
            &mut self.sw_deint_scratch,
            frame_index,
            width,
            height,
            rgba,
            deint_field,
        );
        if !exact {
            self.sw_temporal_ring.clear();
        }
        Ok(())
    }

    #[cold]
    fn handle_software_backend_transition(
        &mut self,
        frame_index: usize,
        pts_ms: i64,
        backend_changed: bool,
        dims_changed: bool,
        evt_tx: Option<&mpsc::Sender<PlayerEvent>>,
    ) {
        let Some(video) = self.video.as_ref() else {
            return;
        };
        let stream_rotation_deg = video.stream_metadata().rotation_deg;
        let timeline_preserved = !dims_changed
            && !backend_changed
            && video.verified_timeline_matches()
            && video.verified_frame_numbers_match();
        let selected_track = video.selected_track();
        if let Some(tx) = evt_tx {
            let pos_frame = u32::try_from(frame_index).unwrap_or(0);
            let _ = tx.send(PlayerEvent::PacketReady {
                info: video.info().clone(),
                position: (pts_ms, pos_frame),
            });
            if backend_changed
                && let Some(path) = self.current_video_path.as_deref()
                && let Ok(tracks) = media::list_video_tracks(path)
            {
                let entries = crate::factory::to_video_track_entries(tracks);
                let active_stream_index =
                    resolve_active_video_track_index(-1, selected_track, &entries);
                let _ = tx.send(PlayerEvent::VideoTracks {
                    entries,
                    active_stream_index,
                });
            }
        }
        reconcile_caches_on_backend_change(self, timeline_preserved, stream_rotation_deg, evt_tx);
    }
}

fn reconcile_caches_on_backend_change(
    state: &mut WorkerState,
    preserve_cached_frames: bool,
    rotation_deg: i32,
    evt_tx: Option<&mpsc::Sender<PlayerEvent>>,
) {
    reconcile_caches_after_upgrade(state, preserve_cached_frames);
    if !preserve_cached_frames {
        state.displayed_pts = None;
        state.displayed_pts_ns = None;
        state.displayed_exact = false;
    }
    if rotation_deg != state.display_rotation_deg {
        state.display_rotation_deg = rotation_deg;
        if let Some(tx) = evt_tx {
            let _ = tx.send(PlayerEvent::VideoDisplayRotation(rotation_deg));
        }
    }
}

fn reconcile_caches_after_upgrade(state: &mut WorkerState, preserve_cached_frames: bool) {
    if !preserve_cached_frames {
        state.clear_clean_paused();
        state.discard_lookahead();
        state.hw_prior_plane = None;
        state.hw_prev_plane = None;
        state.sw_temporal_ring.clear();
        state.sw_next = None;
    }
}

fn manage_preindexer(
    state: &mut WorkerState,
    evt_tx: &mpsc::Sender<PlayerEvent>,
    ctx: &egui::Context,
) {
    if !state.idle_preindex_siblings {
        return;
    }
    let active_indexing = state
        .video
        .as_ref()
        .is_some_and(|v| v.is_indexing() || v.has_pending_audio());
    if active_indexing {
        return;
    }
    let is_idle = !state.playing
        && state
            .last_decode_at
            .is_none_or(|t| t.elapsed() >= PREINDEX_IDLE_COOLDOWN);

    if state.preindex.is_none() && !state.preindex_attempted && is_idle {
        state.preindex_attempted = true;
        if let (Some(path), Some(store)) = (
            state.current_video_path.as_ref(),
            configured_store(state.index_cache_max_mb),
        ) {
            state.preindex = PreindexHandle::start_with_activity(
                path,
                store,
                0,
                false,
                Arc::clone(&state.activity),
            );
            state.last_preindex_report = Instant::now();
            if let Some(pre) = &state.preindex {
                let _ = evt_tx.send(PlayerEvent::PreindexStatus(Some(pre.snapshot())));
                ctx.request_repaint();
            }
        }
    }

    if let Some(pre) = &state.preindex {
        pre.set_paused(!is_idle);
        let finished = pre.is_finished();
        if finished || state.last_preindex_report.elapsed() >= EXACT_POLL_INTERVAL {
            state.last_preindex_report = Instant::now();
            let snap = pre.snapshot();
            if finished {
                if snap.last_error.is_some() {
                    let _ = evt_tx.send(PlayerEvent::PreindexStatus(Some(snap)));
                } else {
                    let _ = evt_tx.send(PlayerEvent::PreindexStatus(None));
                }
                state.preindex = None;
            } else {
                let _ = evt_tx.send(PlayerEvent::PreindexStatus(Some(snap)));
            }
            ctx.request_repaint();
        }
    }
}

#[cfg(test)]
fn handle_command(
    cmd: PlayerCmd,
    state: &mut WorkerState,
    evt_tx: &mpsc::Sender<PlayerEvent>,
    latest_open_id: &AtomicU64,
    queued_frames: &AtomicUsize,
    ctx: &egui::Context,
) -> bool {
    handle_command_inner(
        cmd,
        state,
        evt_tx,
        latest_open_id,
        queued_frames,
        ctx,
        false,
    )
}

#[allow(clippy::too_many_lines)]
fn handle_command_inner(
    cmd: PlayerCmd,
    state: &mut WorkerState,
    evt_tx: &mpsc::Sender<PlayerEvent>,
    latest_open_id: &AtomicU64,
    queued_frames: &AtomicUsize,
    ctx: &egui::Context,
    defer_ass_redraw: bool,
) -> bool {
    // Mirror the UI presentation barrier exactly once, before any redraw. These
    // commands flush RequestFrame coalescing and are never collapsed or reordered.
    if matches!(
        &cmd,
        PlayerCmd::SetHdrMode(_)
            | PlayerCmd::SetDeinterlaceMode(_)
            | PlayerCmd::SetDisplayRotationOverride(_)
    ) {
        state.frame_request = state.frame_request.wrapping_add(1);
    }
    if matches!(
        &cmd,
        PlayerCmd::OpenVideo { .. }
            | PlayerCmd::OpenVideoTrack { .. }
            | PlayerCmd::StepFrame(_)
            | PlayerCmd::NextKeyframe
            | PlayerCmd::PrevKeyframe
            | PlayerCmd::SetHdrMode(_)
            | PlayerCmd::SetDeinterlaceMode(_)
            | PlayerCmd::SetDisplayRotationOverride(_)
    ) {
        state.discard_lookahead();
        state.pending_prefetch = None;
    }
    match cmd {
        PlayerCmd::FrameSlotAvailable => {}
        PlayerCmd::Shutdown => return false,
        PlayerCmd::SetLoop(enabled) => {
            state.loop_playback = enabled;
        }
        PlayerCmd::SetPlaying(play) => {
            state.set_playing(play);
            redraw_pending_subtitles(state, evt_tx, queued_frames, ctx);
        }
        PlayerCmd::SetHdrMode(mode) => {
            if state.hdr_mode != mode {
                state.hdr_mode = mode;
                state.clear_clean_paused();
                state.sw_temporal_ring.clear();
                state.sw_next = None;
                if state.video.is_some() && !state.playing {
                    state.generation = state.generation.wrapping_add(1);
                    emit_seek_frame(state, state.current_frame, evt_tx, queued_frames, ctx);
                }
            }
        }
        PlayerCmd::SetDeinterlaceMode(mode) => {
            if state.deinterlace_mode != mode {
                state.deinterlace_mode = mode;
                state.clear_clean_paused();
                state.sw_next = None;
                state.sw_temporal_ring.clear();
                if matches!(mode, settings::DeinterlaceMode::Off) {
                    state.hw_prior_plane = None;
                    state.hw_prev_plane = None;
                }
                if state.video.is_some() && !state.playing {
                    state.generation = state.generation.wrapping_add(1);
                    emit_seek_frame(state, state.current_frame, evt_tx, queued_frames, ctx);
                }
            }
        }
        PlayerCmd::SetDisplayRotationOverride(rot_deg) => {
            let normalized = rot_deg.map(|d| d.rem_euclid(360));
            if state.manual_rotation_override != normalized {
                state.manual_rotation_override = normalized;
                state.subtitle_redraw_pending = true;
                if state.video.is_some() && !state.playing {
                    state.generation = state.generation.wrapping_add(1);
                    emit_seek_frame(state, state.current_frame, evt_tx, queued_frames, ctx);
                }
            }
        }
        PlayerCmd::SnapshotCleanSwRgba { frame, reply } => {
            let _ = reply.send(snapshot_clean_sw_rgba_from_state(state, frame));
        }
        PlayerCmd::DisableHardware => {
            state.hardware = false;
            state.hardware_failed = true;
            state.hw_prior_plane = None;
            state.hw_prev_plane = None;
            state.clean_paused_cache.retain(|c| c.yuv.is_none());
            state.discard_lookahead();
        }
        PlayerCmd::SetFrameCacheBudgetMb(max_mb) => state.set_frame_cache_budget_mb(max_mb),
        PlayerCmd::PrefetchFrame(target) => {
            if !state.playing {
                state.pending_prefetch = Some(target);
            }
        }
        PlayerCmd::UpdateIndexSettings {
            idle_preindex_siblings,
            index_cache_max_mb,
        } => state.update_index_settings(idle_preindex_siblings, index_cache_max_mb, evt_tx, ctx),
        PlayerCmd::OpenVideo {
            path,
            open_id,
            cancel,
        } => {
            handle_open_video(
                &path,
                -1,
                open_id,
                &cancel,
                state,
                evt_tx,
                latest_open_id,
                queued_frames,
                ctx,
            );
        }
        PlayerCmd::OpenVideoTrack {
            path,
            track,
            open_id,
            cancel,
        } => {
            handle_open_video(
                &path,
                track,
                open_id,
                &cancel,
                state,
                evt_tx,
                latest_open_id,
                queued_frames,
                ctx,
            );
        }
        PlayerCmd::LoadAssMemory(text) => {
            reload_ass_content(
                state,
                AssContent::Memory(text),
                !defer_ass_redraw,
                evt_tx,
                queued_frames,
                ctx,
            );
        }
        PlayerCmd::ReplaceEventsRaw(events) => {
            replace_ass_events_raw(state, events, !defer_ass_redraw, evt_tx, queued_frames, ctx);
        }
        PlayerCmd::LoadAssScript(script, edit) => {
            reload_ass_content(
                state,
                AssContent::Script(script, edit),
                !defer_ass_redraw,
                evt_tx,
                queued_frames,
                ctx,
            );
        }
        PlayerCmd::EditAssText(edit) => {
            amend_ass_content(state, edit, !defer_ass_redraw, evt_tx, queued_frames, ctx);
        }
        PlayerCmd::AssSlotUpdated => {
            apply_pending_ass_slot(state, !defer_ass_redraw, evt_tx, queued_frames, ctx);
        }
        PlayerCmd::LoadAssFile(path) => {
            reload_ass_content(
                state,
                AssContent::File(path),
                !defer_ass_redraw,
                evt_tx,
                queued_frames,
                ctx,
            );
        }
        PlayerCmd::RequestFrame {
            target,
            playback,
            request,
        } => {
            state.pending_prefetch = None;
            state.frame_request = request;
            emit_requested_frame(state, target, playback, evt_tx, queued_frames, ctx);
        }
        PlayerCmd::SeekFrame(target) | PlayerCmd::PlaybackFrame(target) => emit_requested_frame(
            state,
            target,
            matches!(cmd, PlayerCmd::PlaybackFrame(_)),
            evt_tx,
            queued_frames,
            ctx,
        ),
        PlayerCmd::StepFrame(delta) => {
            if let Some(video) = state.video.as_ref() {
                let max_idx = video.info().num_frames.saturating_sub(1);
                state.set_playing(false);
                let target = state
                    .current_frame
                    .saturating_add_signed(delta)
                    .min(max_idx);
                state.generation = state.generation.wrapping_add(1);
                emit_seek_frame(state, target, evt_tx, queued_frames, ctx);
            }
        }
        PlayerCmd::NextKeyframe | PlayerCmd::PrevKeyframe => {
            let keyframe = state.video.as_ref().and_then(|video| match cmd {
                PlayerCmd::NextKeyframe => video.next_keyframe(state.current_frame),
                _ => video.prev_keyframe(state.current_frame),
            });
            if let Some(target) = keyframe {
                state.set_playing(false);
                state.generation = state.generation.wrapping_add(1);
                emit_seek_frame(state, target, evt_tx, queued_frames, ctx);
            }
        }
    }
    true
}

#[cfg(test)]
fn reload_ass_and_emit(
    state: &mut WorkerState,
    content: AssContent,
    evt_tx: &mpsc::Sender<PlayerEvent>,
    queued_frames: &AtomicUsize,
    ctx: &egui::Context,
) {
    reload_ass_content(state, content, true, evt_tx, queued_frames, ctx);
}

fn reload_ass_content(
    state: &mut WorkerState,
    content: AssContent,
    redraw_now: bool,
    evt_tx: &mpsc::Sender<PlayerEvent>,
    queued_frames: &AtomicUsize,
    ctx: &egui::Context,
) {
    if let AssContent::Script(ref script, ref edit) = content {
        let header_hash = script_static_header_hash(script);
        if state.renderer_track_matches_script_header
            && state.loaded_script_header_hash == Some(header_hash)
            && let Some(renderer) = state.renderer.as_mut()
            && renderer.has_loaded_track()
        {
            let events_only =
                serialize_preview_events_only(script, edit.as_ref().map(|(i, t)| (*i, t.as_str())));
            state.ass_script = content;
            if let Err(err) = renderer
                .replace_events_raw(&events_only)
                .map_err(|e| e.to_string())
            {
                state.report_ass_error(evt_tx, err);
            } else {
                state.subtitle_redraw_pending = true;
                if redraw_now {
                    redraw_pending_subtitles(state, evt_tx, queued_frames, ctx);
                }
            }
            ctx.request_repaint();
            return;
        }
        state.loaded_script_header_hash = Some(header_hash);
    } else {
        state.loaded_script_header_hash = None;
    }
    state.ass_script = content;
    state.renderer_track_matches_script_header = false;
    render_updated_subtitles(state, redraw_now, evt_tx, queued_frames, ctx);
}

fn replace_ass_events_raw(
    state: &mut WorkerState,
    events: String,
    redraw_now: bool,
    evt_tx: &mpsc::Sender<PlayerEvent>,
    queued_frames: &AtomicUsize,
    ctx: &egui::Context,
) {
    if let Err(err) = state.replace_events_raw(events) {
        state.report_ass_error(evt_tx, err);
    } else {
        state.subtitle_redraw_pending = true;
        if redraw_now {
            redraw_pending_subtitles(state, evt_tx, queued_frames, ctx);
        }
    }
    ctx.request_repaint();
}

fn amend_ass_content(
    state: &mut WorkerState,
    edit: Option<(usize, String)>,
    redraw_now: bool,
    evt_tx: &mpsc::Sender<PlayerEvent>,
    queued_frames: &AtomicUsize,
    ctx: &egui::Context,
) {
    match state.ass_script.amend(edit) {
        Ok(()) => {
            // Fast path: when `renderer` already holds the loaded track with identical headers,
            // styles, and `[Fonts]`/`[Graphics]`, serialize ONLY `[Events]` and call
            // `replace_events_raw` instead of serializing `[Fonts]` + `ass_read_memory`.
            if state.renderer_track_matches_script_header
                && let Some(renderer) = state.renderer.as_mut()
                && renderer.has_loaded_track()
                && let AssContent::Script(script, cur_edit) = &state.ass_script
            {
                let events_only = serialize_preview_events_only(
                    script,
                    cur_edit.as_ref().map(|(i, t)| (*i, t.as_str())),
                );
                if let Err(err) = renderer
                    .replace_events_raw(&events_only)
                    .map_err(|e| e.to_string())
                {
                    state.report_ass_error(evt_tx, err);
                } else {
                    state.subtitle_redraw_pending = true;
                    if redraw_now {
                        redraw_pending_subtitles(state, evt_tx, queued_frames, ctx);
                    }
                }
                ctx.request_repaint();
                return;
            }
            render_updated_subtitles(state, redraw_now, evt_tx, queued_frames, ctx);
        }
        Err(err) => {
            state.report_ass_error(evt_tx, err);
            ctx.request_repaint();
        }
    }
}

fn apply_pending_ass_slot(
    state: &mut WorkerState,
    redraw_now: bool,
    evt_tx: &mpsc::Sender<PlayerEvent>,
    queued_frames: &AtomicUsize,
    ctx: &egui::Context,
) {
    let (snapshot, events_raw, trailing_edit) = {
        let mut guard = state
            .pending_ass
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // Before consumption, notified blocks export. After consumption even an
        // in-flight frame at the same timestamp must predate this generation.
        state.generation = state.generation.wrapping_add(1);
        guard.min_snapshot_generation = state.generation;
        guard.snapshot_failed = false;
        guard.notified = false;
        (
            guard.snapshot.take(),
            guard.events_raw.take(),
            std::mem::take(&mut guard.trailing_edit),
        )
    };
    let has_events = events_raw.is_some();
    let has_edit = matches!(trailing_edit, PendingAssEdit::Edit(_));

    match snapshot {
        Some(PendingAssSnapshot::Script(script, edit)) => {
            let (final_edit, apply_trailing) = if has_events {
                (edit, trailing_edit)
            } else {
                match trailing_edit {
                    PendingAssEdit::Edit(e) => (e, PendingAssEdit::None),
                    PendingAssEdit::None => (edit, PendingAssEdit::None),
                }
            };
            reload_ass_content(
                state,
                AssContent::Script(script, final_edit),
                redraw_now && !has_events,
                evt_tx,
                queued_frames,
                ctx,
            );
            if let Some(ev) = events_raw {
                replace_ass_events_raw(
                    state,
                    ev,
                    redraw_now && !matches!(apply_trailing, PendingAssEdit::Edit(_)),
                    evt_tx,
                    queued_frames,
                    ctx,
                );
            }
            if let PendingAssEdit::Edit(e) = apply_trailing {
                amend_ass_content(state, e, redraw_now, evt_tx, queued_frames, ctx);
            }
        }
        Some(PendingAssSnapshot::Memory(text)) => {
            if !has_events && has_edit {
                state.ass_script = AssContent::Memory(text);
                state.renderer_track_matches_script_header = false;
                if let PendingAssEdit::Edit(edit) = trailing_edit {
                    amend_ass_content(state, edit, redraw_now, evt_tx, queued_frames, ctx);
                }
            } else {
                reload_ass_content(
                    state,
                    AssContent::Memory(text),
                    redraw_now && !has_events && !has_edit,
                    evt_tx,
                    queued_frames,
                    ctx,
                );
                if let Some(ev) = events_raw {
                    replace_ass_events_raw(
                        state,
                        ev,
                        redraw_now && !has_edit,
                        evt_tx,
                        queued_frames,
                        ctx,
                    );
                }
                if let PendingAssEdit::Edit(edit) = trailing_edit {
                    amend_ass_content(state, edit, redraw_now, evt_tx, queued_frames, ctx);
                }
            }
        }
        None => {
            if let Some(ev) = events_raw {
                replace_ass_events_raw(
                    state,
                    ev,
                    redraw_now && !has_edit,
                    evt_tx,
                    queued_frames,
                    ctx,
                );
            }
            if let PendingAssEdit::Edit(edit) = trailing_edit {
                amend_ass_content(state, edit, redraw_now, evt_tx, queued_frames, ctx);
            }
        }
    }
}

fn render_updated_subtitles(
    state: &mut WorkerState,
    redraw_now: bool,
    evt_tx: &mpsc::Sender<PlayerEvent>,
    queued_frames: &AtomicUsize,
    ctx: &egui::Context,
) {
    if let Err(err) = state.reload_ass() {
        state.report_ass_error(evt_tx, err);
    } else {
        state.subtitle_redraw_pending = true;
        if redraw_now {
            redraw_pending_subtitles(state, evt_tx, queued_frames, ctx);
        }
    }
    ctx.request_repaint();
}

fn redraw_pending_subtitles(
    state: &mut WorkerState,
    evt_tx: &mpsc::Sender<PlayerEvent>,
    queued_frames: &AtomicUsize,
    ctx: &egui::Context,
) {
    if state.subtitle_redraw_pending && state.video.is_some() && !state.playing {
        state.generation = state.generation.wrapping_add(1);
        emit_seek_frame(state, state.current_frame, evt_tx, queued_frames, ctx);
    }
}

fn emit_seek_frame(
    state: &mut WorkerState,
    target: usize,
    evt_tx: &mpsc::Sender<PlayerEvent>,
    queued_frames: &AtomicUsize,
    ctx: &egui::Context,
) {
    emit_frame(state, target, false, evt_tx, queued_frames, ctx);
}

fn emit_frame(
    state: &mut WorkerState,
    target: usize,
    playback: bool,
    evt_tx: &mpsc::Sender<PlayerEvent>,
    queued_frames: &AtomicUsize,
    ctx: &egui::Context,
) {
    if state.playback_drive == PlaybackDrive::Transport
        && queued_frames.load(Ordering::Relaxed) >= MAX_QUEUED_FRAMES
    {
        state.deferred_frame = Some((target, playback));
        return;
    }
    state.deferred_frame = None;
    let ready = state.render_frame(target, !playback && !state.playing, playback, evt_tx);
    match ready {
        Ok(frame) => {
            let arrival = (frame.frame_index, frame.request);
            state.subtitle_redraw_pending = false;
            state.current_frame = target;
            state.displayed_pts = Some(frame.pts_ms);
            state.displayed_pts_ns = frame.source_pts;
            state.displayed_exact = frame.exact;
            queued_frames.fetch_add(1, Ordering::Relaxed);
            let _ = evt_tx.send(PlayerEvent::Frame(frame));
            notify_frame_arrival(state.frame_arrival.as_ref(), arrival.0, arrival.1);
        }
        Err(err) => {
            let _ = evt_tx.send(PlayerEvent::Error(err));
        }
    }
    state.trim_pool();
    ctx.request_repaint();
}

fn emit_requested_frame(
    state: &mut WorkerState,
    frame: usize,
    playback: bool,
    evt_tx: &mpsc::Sender<PlayerEvent>,
    queued_frames: &AtomicUsize,
    ctx: &egui::Context,
) {
    if !playback {
        state.discard_lookahead();
    }
    let Some(video) = state.video.as_ref() else {
        return;
    };
    let max_idx = video.info().num_frames.saturating_sub(1);
    let target = frame.min(max_idx);
    state.generation = state.generation.wrapping_add(1);
    emit_frame(state, target, playback, evt_tx, queued_frames, ctx);
}

impl VideoPlayerHandle {
    pub(crate) fn attach_scene_consumer(
        &self,
        consumer: Box<dyn media::SceneFrameConsumer>,
    ) -> bool {
        self.activity.scene_tap().attach(consumer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playback_text_amend_keeps_the_original_snapshot_and_event_order() {
        let source = "[Script Info]\r\nScriptType: v4.00+\r\n\r\n[Events]\r\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\r\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0000,0000,0000,,First\r\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0000,0000,0000,,Second\r\n";
        let parsed = ass_core::parse_ass(source);
        assert_eq!(parsed.warnings, []);
        let mut script = parsed.value;
        let unedited = ass_core::serialize_ass(&script);
        let mut edited = script.clone();
        edited
            .events_section_mut()
            .unwrap()
            .get_event_mut(0)
            .unwrap()
            .set_text("Renamed, with comma");
        assert_eq!(
            serialize_preview_script(&mut script, Some((0, "Renamed, with comma"))),
            ass_core::serialize_ass(&edited)
        );
        assert_eq!(
            serialize_preview_script(&mut script, Some((0, "First"))),
            unedited
        );
    }

    fn fixture_state() -> Option<(tempfile::TempDir, WorkerState)> {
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
            assert!(
                std::env::var_os("CI").is_none(),
                "missing ffmpeg fixture tool"
            );
            return None;
        }
        let dir = tempfile::tempdir().expect("fixture directory");
        let path = dir.path().join("worker.mkv");
        assert!(
            std::process::Command::new(exe)
                .args([
                    "-loglevel",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=size=64x64:rate=25:duration=1",
                    "-c:v",
                    "mpeg2video",
                    "-threads",
                    "1"
                ])
                .arg(&path)
                .status()
                .expect("generate video fixture")
                .success()
        );
        let mut state = test_state();
        let options = HybridOptions {
            bestsource: media::BestSourceOptions {
                cache: media::IndexCache::Disabled,
                ..Default::default()
            },
            index_audio: false,
            store: None,
            ..HybridOptions::default()
        };
        let mut video = HybridVideo::open(&path, &options, &AtomicBool::new(false), |_, _| {})
            .expect("open worker fixture");
        assert!(matches!(video.wait_upgrade(), UpgradeStatus::Switched));
        state.video = Some(video);
        state.current_video_path = Some(path);
        Some((dir, state))
    }

    fn test_state() -> WorkerState {
        WorkerState::new(
            new_test_ass(),
            false,
            2_048,
            false,
            false,
            PlaybackDrive::Transport,
            Arc::default(),
        )
    }

    #[test]
    fn packet_remap_is_used_by_next_subtitle_reload() {
        let Some((_dir, mut state)) = fixture_state() else {
            return;
        };
        let (tx, rx) = mpsc::channel();
        let ctx = egui::Context::default();
        state.current_frame = 3;
        let info = state.video.as_ref().expect("video").info().clone();
        publish_packet_ready(&mut state, info, (280, 7), &tx, &AtomicUsize::new(0), &ctx);
        assert!(matches!(
            rx.recv().expect("packet event"),
            PlayerEvent::PacketReady {
                position: (280, 7),
                ..
            }
        ));
        reload_ass_and_emit(
            &mut state,
            AssContent::Memory(new_test_ass()),
            &tx,
            &AtomicUsize::new(0),
            &ctx,
        );
        assert!(
            matches!(rx.recv().expect("updated frame"), PlayerEvent::Frame(frame) if frame.frame_index == 7)
        );
    }

    #[test]
    fn clocked_playback_defers_subtitle_redecode_and_keeps_paused_cache_empty() {
        let Some((_dir, mut state)) = fixture_state() else {
            return;
        };
        let (tx, rx) = mpsc::channel();
        let ctx = egui::Context::default();
        let id = AtomicU64::new(0);
        let queued = AtomicUsize::new(0);
        emit_requested_frame(&mut state, 4, true, &tx, &queued, &ctx);
        assert!(
            matches!(rx.try_recv().expect("preview frame"), PlayerEvent::Frame(frame) if frame.frame_index == 4)
        );
        assert!(state.clean_paused_cache.is_empty());
        handle_command(
            PlayerCmd::SetPlaying(true),
            &mut state,
            &tx,
            &id,
            &queued,
            &ctx,
        );
        reload_ass_and_emit(
            &mut state,
            AssContent::Memory(new_test_ass()),
            &tx,
            &queued,
            &ctx,
        );
        assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
        emit_requested_frame(&mut state, 5, true, &tx, &queued, &ctx);
        assert!(
            matches!(rx.try_recv().expect("playback frame"), PlayerEvent::Frame(frame) if frame.frame_index == 5)
        );
        assert!(state.clean_paused_cache.is_empty());
        handle_command(
            PlayerCmd::SetPlaying(false),
            &mut state,
            &tx,
            &id,
            &queued,
            &ctx,
        );
        reload_ass_and_emit(
            &mut state,
            AssContent::Memory(new_test_ass()),
            &tx,
            &queued,
            &ctx,
        );
        assert!(
            matches!(rx.try_recv().expect("paused redraw"), PlayerEvent::Frame(frame) if frame.frame_index == 5)
        );
        assert_eq!(state.clean_paused_cache.len(), 1);
    }

    #[test]
    fn subtitle_edit_on_last_frame_is_painted_at_playback_end_or_pause() {
        let Some((_dir, mut state)) = fixture_state() else {
            return;
        };
        let (tx, rx) = mpsc::channel();
        let ctx = egui::Context::default();
        let id = AtomicU64::new(0);
        let queued = AtomicUsize::new(0);
        let last = state.video.as_ref().unwrap().info().num_frames - 1;
        emit_seek_frame(&mut state, last, &tx, &queued, &ctx);
        assert!(matches!(rx.try_recv(), Ok(PlayerEvent::Frame(_))));
        for worker_ends in [false, true] {
            state.set_playing(true);
            reload_ass_and_emit(
                &mut state,
                AssContent::Memory(new_test_ass()),
                &tx,
                &queued,
                &ctx,
            );
            assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
            if worker_ends {
                step_playback(&mut state, &tx, &queued, &ctx);
            } else {
                handle_command(
                    PlayerCmd::SetPlaying(false),
                    &mut state,
                    &tx,
                    &id,
                    &queued,
                    &ctx,
                );
            }
            assert!(matches!(
                rx.try_recv(),
                Ok(PlayerEvent::Frame(frame)) if frame.frame_index == last
            ));
            if worker_ends {
                assert!(matches!(rx.try_recv(), Ok(PlayerEvent::PlaybackEnded)));
            }
        }
    }

    #[test]
    fn edit_command_amends_memory_and_file_subtitles() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("subtitles.ass");
        let source = format!(
            "{}\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,Original\n",
            new_test_ass()
        );
        std::fs::write(&path, &source).unwrap();
        for content in [AssContent::Memory(source), AssContent::File(path)] {
            let mut state = test_state();
            state.ass_script = content;
            let (tx, rx) = mpsc::channel();
            handle_command(
                PlayerCmd::EditAssText(Some((0, "Changed".to_owned()))),
                &mut state,
                &tx,
                &AtomicU64::new(0),
                &AtomicUsize::new(0),
                &egui::Context::default(),
            );
            let AssContent::Script(script, Some((0, text))) = &mut state.ass_script else {
                panic!("expected an editable snapshot: {:?}", rx.try_recv().err());
            };
            let script_mut = Arc::get_mut(script).expect("unique test script");
            assert!(serialize_preview_script(script_mut, Some((0, text))).contains(",,Changed"));
            assert!(ass_core::serialize_ass(script).contains(",,Original"));
        }
    }

    #[test]
    fn edit_command_reports_missing_subtitle_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = test_state();
        state.ass_script = AssContent::File(dir.path().join("missing.ass"));
        let (tx, rx) = mpsc::channel();
        handle_command(
            PlayerCmd::EditAssText(Some((0, "Changed".to_owned()))),
            &mut state,
            &tx,
            &AtomicU64::new(0),
            &AtomicUsize::new(0),
            &egui::Context::default(),
        );
        assert!(matches!(
            rx.try_recv(),
            Ok(PlayerEvent::AssError(reason)) if reason.contains("missing.ass")
        ));
    }

    #[test]
    fn subtitle_coalescing_keeps_the_latest_snapshot_and_respects_seek_boundaries() {
        let script = || Arc::new(ass_core::parse_ass(&new_test_ass()).value);
        let result = coalesce_commands(vec![
            PlayerCmd::LoadAssScript(script(), None),
            PlayerCmd::LoadAssScript(script(), Some((0, "second".into()))),
            PlayerCmd::SeekFrame(4),
            PlayerCmd::LoadAssScript(script(), None),
            PlayerCmd::EditAssText(Some((0, "superseded".into()))),
            PlayerCmd::LoadAssMemory("current".into()),
        ]);
        assert!(matches!(
            result.as_slice(),
            [
                PlayerCmd::LoadAssScript(_, Some((0, edit))),
                PlayerCmd::SeekFrame(4),
                PlayerCmd::LoadAssMemory(text)
            ] if edit == "second" && text == "current"
        ));
    }

    #[test]
    fn failed_hardware_lookahead_does_not_disable_hardware_or_report_error() {
        let Some((_dir, mut state)) = fixture_state() else {
            return;
        };
        state.hardware = true;
        state.lookahead_limit = 1;
        prefetch_hardware(&mut state, usize::MAX);
        assert!(!state.hardware_failed);
        assert_eq!(state.lookahead_limit, 0);
        let (tx, rx) = mpsc::channel();
        assert!(
            state
                .decode_hardware(usize::MAX, true, Some(&tx))
                .unwrap()
                .is_none()
        );
        assert!(!state.hardware_failed);
        assert!(matches!(
            rx.try_recv(),
            Ok(PlayerEvent::HardwareFallback(_))
        ));
    }

    #[test]
    fn hardware_queue_accounts_for_the_displayed_frame_and_small_adapters() {
        let frame_4k = 3_840 * 2_160 * 3;
        let frame_1080p = 1_920 * 1_080 * 3;
        assert_eq!(hardware_lookahead_limit(u64::MAX, frame_4k), 3);
        assert_eq!(hardware_lookahead_limit(u64::MAX, frame_1080p), 4);
        assert_eq!(hardware_lookahead_limit(0, frame_4k), 1);
        assert_eq!(hardware_lookahead_limit(u64::MAX, 7_680 * 4_320 * 3), 0);
    }

    #[test]
    fn paused_steps_reuse_clean_hardware_frames_and_seeks_drop_prefetch() {
        let mut state = test_state();
        let (tx, _rx) = mpsc::channel();
        let ctx = egui::Context::default();
        let frame = ReadyFrame {
            generation: state.generation,
            request: state.frame_request,
            frame_index: 1,
            pts_ms: 40,
            source_pts: Some(40_000_000),
            exact: true,
            width: 64,
            height: 64,
            rgba: vec![128; 64 * 64 * 3 / 2],
            preview_image: None,
            yuv: Some(ReadyYuv {
                depth: 8,
                strides: [64; 2],
                color: render::yuv::Color {
                    coefficients: [104_597, 132_201, 25_675, 53_279],
                    full_range: false,
                    primaries: 1,
                    transfer: 1,
                },
                props: media::VideoFrameProps::default(),
                hdr_output: HdrOutputMode::EncodedPassthrough,
                deinterlace: DeinterlaceField::Off,
                hw_frame: None,
                hw_prev: None,
                hw_next: None,
                curr_planes: None,
                prev_planes: None,
                next_planes: None,
                overlay: None,
            }),
            decode_ms: 1.0,
            render_ms: 0.0,
        };
        state.lookahead.push_back(frame);
        state.set_playing(false);
        assert!(state.lookahead.is_empty());
        // There is no decoder in the fixture. Both the step and subtitle redraw
        // must come from the parked YUV frame.
        for _ in 0..2 {
            let frame = state
                .render_frame(1, true, false, &tx)
                .expect("cached frame");
            assert_eq!(frame.decode_ms.to_bits(), 0.0_f32.to_bits());
            assert_eq!(frame.source_pts, Some(40_000_000));
            assert!(frame.yuv.is_some());
        }
        let mut frame = state
            .render_frame(1, true, false, &tx)
            .expect("cached frame");
        frame.frame_index = 2;
        state.lookahead.push_back(frame);
        handle_command(
            PlayerCmd::SeekFrame(0),
            &mut state,
            &tx,
            &AtomicU64::new(0),
            &AtomicUsize::new(0),
            &ctx,
        );
        assert!(state.lookahead.is_empty());
        assert_eq!(state.clean_paused_cache.len(), 1);
    }

    #[test]
    fn oversized_clean_paused_frame_does_not_evict_cached_frames() {
        let mut state = test_state();
        state.clean_paused_cache.push_back(CleanPausedFrame {
            frame_index: 0,
            source_pts: None,
            pts_ms: 0,
            width: 1,
            height: 1,
            rgba: vec![0; 4],
            yuv: None,
        });
        let rgba = vec![0; 7_680 * 4_320 * 4];
        assert!(state.clean_paused_buffer(&rgba).is_none());
        assert_eq!(state.clean_paused_cache.len(), 1);
    }

    fn new_test_ass() -> String {
        String::from("[Script Info]\nScriptType: v4.00+\nPlayResX: 64\nPlayResY: 64\n")
    }

    #[test]
    fn transport_defers_decode_while_the_upload_has_reserved_frame_slots() {
        let mut state = WorkerState::new(
            String::new(),
            false,
            2048,
            true,
            true,
            PlaybackDrive::Transport,
            Arc::default(),
        );
        let (tx, rx) = mpsc::channel();
        let queued = AtomicUsize::new(MAX_QUEUED_FRAMES);
        let ctx = egui::Context::default();
        emit_frame(&mut state, 4, false, &tx, &queued, &ctx);
        emit_frame(&mut state, 7, true, &tx, &queued, &ctx);
        assert_eq!(state.deferred_frame, Some((7, true)));
        assert_eq!(queued.load(Ordering::Relaxed), MAX_QUEUED_FRAMES);
        assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
    }

    #[test]
    fn coalesces_consecutive_seeks_and_steps() {
        let cmds = vec![
            PlayerCmd::StepFrame(1),
            PlayerCmd::StepFrame(1),
            PlayerCmd::StepFrame(1),
            PlayerCmd::SeekFrame(100),
            PlayerCmd::StepFrame(2),
            PlayerCmd::StepFrame(-1),
            PlayerCmd::SetLoop(true),
            PlayerCmd::StepFrame(1),
            PlayerCmd::StepFrame(1),
        ];
        let coalesced = coalesce_commands(cmds);
        assert_eq!(coalesced.len(), 3);
        assert!(matches!(coalesced[0], PlayerCmd::SeekFrame(101)));
        assert!(matches!(coalesced[1], PlayerCmd::SetLoop(true)));
        assert!(matches!(coalesced[2], PlayerCmd::StepFrame(2)));
    }

    #[test]
    fn coalesces_playback_and_seeks_without_crossing_subtitle_updates() {
        let coalesced = coalesce_commands(vec![
            PlayerCmd::PlaybackFrame(10),
            PlayerCmd::PlaybackFrame(11),
            PlayerCmd::SeekFrame(90),
            PlayerCmd::LoadAssMemory(String::new()),
            PlayerCmd::SeekFrame(12),
            PlayerCmd::PlaybackFrame(13),
        ]);
        assert!(matches!(
            coalesced.as_slice(),
            [
                PlayerCmd::SeekFrame(90),
                PlayerCmd::LoadAssMemory(_),
                PlayerCmd::SeekFrame(13)
            ]
        ));
    }

    #[test]
    fn ass_visibility_prescreen_distinguishes_empty_delayed_and_open_time_events() {
        let header = "[Script Info]\nScriptType: v4.00+\n\n[Events]\n\
            Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n";

        let blank = AssContent::Memory(header.to_owned());
        assert!(!blank.has_events_within(2_000));
        assert!(!blank.has_events_at(0));

        let commented_only = AssContent::Memory(format!(
            "{header}Comment: 0,0:00:00.00,0:00:05.00,Default,,0000,0000,0000,,Ignored\n"
        ));
        assert!(!commented_only.has_events_within(2_000));
        assert!(!commented_only.has_events_at(500));

        let delayed = AssContent::Memory(format!(
            "{header}Dialogue: 0,0:00:05.00,0:00:08.00,Default,,0000,0000,0000,,Later\n"
        ));
        assert!(!delayed.has_events_within(2_000));
        assert!(!delayed.has_events_at(0));
        assert!(delayed.has_events_at(5_500));

        let immediate = AssContent::Memory(format!(
            "{header}Dialogue: 0,0:00:00.50,0:00:03.00,Default,,0000,0000,0000,,Immediate\n"
        ));
        assert!(immediate.has_events_within(2_000));
        assert!(!immediate.has_events_at(0));
        assert!(immediate.has_events_at(1_000));

        let custom_format = AssContent::Memory(
            "[Events]\nFormat: Text, Start, End\nDialogue: Hi,0:00:01.00,0:00:02.00\n".to_owned(),
        );
        assert!(custom_format.has_events_within(2_000));
        assert!(custom_format.has_events_at(1_500));
        assert!(!custom_format.has_events_at(4_000));

        let parsed = ass_core::parse_ass(&format!(
            "{header}Dialogue: 0,0:00:04.00,0:00:06.00,Default,,0000,0000,0000,,ScriptLine\n"
        ));
        let script = AssContent::Script(Arc::new(parsed.value), None);
        assert!(!script.has_events_within(2_000));
        assert!(!script.has_events_at(0));
        assert!(script.has_events_at(4_500));

        let temp_path =
            std::env::temp_dir().join(format!("hlouis-ass-prescreen-{}.ass", std::process::id()));
        std::fs::write(
            &temp_path,
            format!(
                "{header}Dialogue: 0,0:00:10.00,0:00:12.00,Default,,0000,0000,0000,,FileLine\n"
            ),
        )
        .expect("write temp ass");
        let file_content = AssContent::File(temp_path.clone());
        assert!(!file_content.has_events_within(2_000));
        assert!(!file_content.has_events_at(0));
        assert!(file_content.has_events_at(10_500));
        let _ = std::fs::remove_file(&temp_path);
    }

    #[test]
    fn upgrade_switch_preserves_lookahead_and_clean_cache_only_when_timeline_matches() {
        let mut state = test_state();
        let mk_ready = |frame_index: usize| ReadyFrame {
            generation: state.generation,
            request: state.frame_request,
            frame_index,
            pts_ms: i64::try_from(frame_index * 40).unwrap_or(0),
            source_pts: Some(i64::try_from(frame_index * 40_000_000).unwrap_or(0)),
            exact: true,
            width: 32,
            height: 32,
            rgba: vec![0x5A; 32 * 32 * 4],
            preview_image: None,
            yuv: None,
            decode_ms: 0.5,
            render_ms: 0.0,
        };
        state.lookahead.push_back(mk_ready(5));
        state.clean_paused_cache.push_back(CleanPausedFrame {
            frame_index: 4,
            source_pts: Some(160_000_000),
            pts_ms: 160,
            width: 32,
            height: 32,
            rgba: vec![0x3C; 32 * 32 * 4],
            yuv: None,
        });

        // Matching timeline preserves active playback lookahead & paused cache (zero stall/drop).
        reconcile_caches_after_upgrade(&mut state, true);
        assert_eq!(state.lookahead.len(), 1);
        assert_eq!(state.clean_paused_cache.len(), 1);
        assert_eq!(state.buffer_pool.len(), 0);

        // Mismatched timeline invalidates caches and recycles lookahead buffers into the pool.
        reconcile_caches_after_upgrade(&mut state, false);
        assert!(state.lookahead.is_empty());
        assert!(state.clean_paused_cache.is_empty());
        assert_eq!(state.buffer_pool.len(), 1);
    }

    fn make_ffv1_test_avi() -> Option<(tempfile::TempDir, PathBuf)> {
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
        let path = dir.path().join("sw_only_ffv1.avi");
        assert!(
            std::process::Command::new(exe)
                .args([
                    "-loglevel",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=size=64x64:rate=25:duration=0.4",
                    "-c:v",
                    "ffv1",
                ])
                .arg(&path)
                .status()
                .expect("generate ffv1 fixture")
                .success()
        );
        Some((dir, path))
    }

    fn assert_mock_hardware_codec_behavior(
        state: &mut WorkerState,
        tx: &mpsc::Sender<PlayerEvent>,
        rx: &mpsc::Receiver<PlayerEvent>,
    ) {
        struct MockHwSource {
            info: media::VideoInfo,
            err_msg: &'static str,
        }

        impl media::VideoProvider for MockHwSource {
            fn kind(&self) -> media::ProviderKind {
                media::ProviderKind::BestSource
            }

            fn info(&self) -> &media::VideoInfo {
                &self.info
            }

            fn decode_frame_into(
                &mut self,
                _frame_index: usize,
                _out_rgba: &mut Vec<u8>,
            ) -> Result<i64, media::MediaError> {
                Ok(0)
            }

            fn decode_d3d11(
                &mut self,
                _frame_index: usize,
            ) -> Result<Option<media::DisplayFrame<'_>>, media::MediaError> {
                Err(media::MediaError::BestSource(self.err_msg.to_owned()))
            }
        }

        let dummy_info = media::VideoInfo {
            width: 64,
            height: 64,
            num_frames: 10,
            fps_num: 25,
            fps_den: 1,
            fps: 25.0,
            duration_ms: 400.0,
            keyframes: vec![0],
            frame_pts_ms: vec![0; 10],
            sar_num: 1,
            sar_den: 1,
            source: media::SourceVideoMetadata::default(),
        };

        // Unsupported SW-only codecs disable HW quietly without banner.
        state.hardware = true;
        state.hardware_failed = false;
        let mut unsupported_mock = MockHwSource {
            info: dummy_info.clone(),
            err_msg: "Decoder msmpeg4v3 does not support device type d3d11va",
        };
        assert!(
            state
                .decode_hardware_from(Some(&mut unsupported_mock), 0, false, Some(tx))
                .expect("unsupported codec falls back cleanly")
                .is_none()
        );
        assert!(state.hardware_failed);
        assert!(
            rx.try_recv().is_err(),
            "unsupported hardware codec must not emit PlayerEvent::HardwareFallback"
        );

        // Genuine hardware device creation failure disables HW AND notifies HardwareFallback.
        state.hardware_failed = false;
        let mut device_fail_mock = MockHwSource {
            info: dummy_info,
            err_msg: "Failed to create a D3D11VA device",
        };
        assert!(
            state
                .decode_hardware_from(Some(&mut device_fail_mock), 0, false, Some(tx))
                .expect("device failure falls back cleanly")
                .is_none()
        );
        assert!(state.hardware_failed);
        assert!(matches!(
            rx.try_recv(),
            Ok(PlayerEvent::HardwareFallback(_))
        ));
    }

    #[test]
    fn unsupported_hardware_codec_disables_hardware_quietly_without_fallback_notice() {
        let mut state = test_state();
        let (tx, rx) = mpsc::channel();
        assert_mock_hardware_codec_behavior(&mut state, &tx, &rx);

        // Live FFV1 integration check (skips cleanly on GPU-less runners where D3D11 device init fails).
        let Some((_dir, path)) = make_ffv1_test_avi() else {
            return;
        };
        let options = HybridOptions {
            bestsource: media::BestSourceOptions {
                cache: media::IndexCache::Disabled,
                ..Default::default()
            },
            index_audio: false,
            store: None,
            ..HybridOptions::default()
        };
        let mut video = HybridVideo::open(&path, &options, &AtomicBool::new(false), |_, _| {})
            .expect("open ffv1");
        assert!(matches!(video.wait_upgrade(), UpgradeStatus::Switched));

        // Probe whether host actually has a D3D11VA adapter before running live codec fallback check.
        let has_d3d11_device = !matches!(
            video.decode_d3d11(0),
            Err(e) if !e.is_unsupported_hardware_codec() && e.is_permanent_hardware_error()
        );

        state.video = Some(video);
        state.hardware = true;
        state.hardware_failed = false;
        while rx.try_recv().is_ok() {}
        if has_d3d11_device {
            let res = state.decode_hardware(0, false, Some(&tx));
            assert!(
                res.expect("decode_hardware should fall back cleanly")
                    .is_none()
            );
            assert!(state.hardware_failed);
            assert!(
                !matches!(rx.try_recv(), Ok(PlayerEvent::HardwareFallback(_))),
                "unsupported hardware codec must stay silently on software without HardwareFallback event"
            );
        }

        // Opening a new video resets `hardware_failed` before D3D11 prewarm.
        state.hardware_failed = true;
        let latest = AtomicU64::new(2);
        let queued = AtomicUsize::new(0);
        let cancel = Arc::new(AtomicBool::new(true));
        handle_open_video(
            &path,
            -1,
            1,
            &cancel,
            &mut state,
            &tx,
            &latest,
            &queued,
            &egui::Context::default(),
        );
        assert!(!state.hardware_failed);
    }

    #[test]
    fn interleaved_playback_timing_edits_coalesce_across_frame_requests() {
        let script = || Arc::new(ass_core::parse_ass(&new_test_ass()).value);
        // Segment with interleaved playback RequestFrame + ASS snapshot/edits + RequestFrame
        // collapses to 1 ASS update (latest snapshot + latest edit) followed by 1 RequestFrame.
        let coalesced = coalesce_commands(vec![
            PlayerCmd::LoadAssScript(script(), None),
            PlayerCmd::RequestFrame {
                target: 10,
                playback: true,
                request: 1,
            },
            PlayerCmd::EditAssText(Some((0, "drag1".into()))),
            PlayerCmd::RequestFrame {
                target: 11,
                playback: true,
                request: 2,
            },
            PlayerCmd::EditAssText(Some((0, "drag2".into()))),
            PlayerCmd::RequestFrame {
                target: 12,
                playback: true,
                request: 3,
            },
        ]);
        assert_eq!(coalesced.len(), 2);
        assert!(matches!(
            coalesced.as_slice(),
            [
                PlayerCmd::LoadAssScript(_, Some((0, edit))),
                PlayerCmd::RequestFrame {
                    target: 12,
                    playback: true,
                    request: 3,
                }
            ] if edit == "drag2"
        ));

        // Mixed explicit seek (`playback: false`) + subsequent playback (`playback: true`) in one
        // segment preserves `playback: false` while coalescing interleaved `EditAssText`.
        let mixed = coalesce_commands(vec![
            PlayerCmd::EditAssText(Some((0, "e1".into()))),
            PlayerCmd::RequestFrame {
                target: 50,
                playback: false,
                request: 10,
            },
            PlayerCmd::EditAssText(Some((0, "e2".into()))),
            PlayerCmd::RequestFrame {
                target: 51,
                playback: true,
                request: 11,
            },
        ]);
        assert!(matches!(
            mixed.as_slice(),
            [
                PlayerCmd::EditAssText(Some((0, edit))),
                PlayerCmd::RequestFrame {
                    target: 51,
                    playback: false,
                    request: 11,
                }
            ] if edit == "e2"
        ));
    }

    #[test]
    fn pending_ass_slot_bounds_clones_and_preserves_latest_edit() {
        let mut state = test_state();
        let (tx, _rx) = mpsc::channel();
        let ctx = egui::Context::default();
        let queued = AtomicUsize::new(0);
        let script = ass_core::parse_ass(&new_test_ass()).value;

        let handle_slot = Arc::clone(&state.pending_ass);
        {
            let mut guard = handle_slot.lock().unwrap();
            guard.snapshot = Some(PendingAssSnapshot::Script(Arc::new(script.clone()), None));
            guard.trailing_edit = PendingAssEdit::Edit(Some((0, "latest_line".to_owned())));
            guard.notified = true;
            assert!(!guard.accepts_overlay(state.generation));
        }
        let old = state.generation;
        apply_pending_ass_slot(&mut state, false, &tx, &queued, &ctx);
        assert!(!handle_slot.lock().unwrap().accepts_overlay(old));
        assert!(
            handle_slot
                .lock()
                .unwrap()
                .accepts_overlay(state.generation)
        );
        state.report_ass_error(&tx, "track failed".to_owned());
        assert!(
            !handle_slot
                .lock()
                .unwrap()
                .accepts_overlay(state.generation + 1)
        );
        assert!(state.pending_ass.lock().unwrap().snapshot.is_none());
        assert!(!state.pending_ass.lock().unwrap().notified);
        assert!(matches!(
            &state.ass_script,
            AssContent::Script(_, Some((0, txt))) if txt == "latest_line"
        ));
    }

    #[test]
    fn resolve_deinterlace_field_and_sw_deinterlace_cover_all_modes() {
        let prog = media::VideoFrameProps::default();
        let tff = media::VideoFrameProps {
            interlaced_frame: true,
            top_field_first: true,
            ..Default::default()
        };
        let bff = media::VideoFrameProps {
            interlaced_frame: true,
            top_field_first: false,
            ..Default::default()
        };

        assert_eq!(
            resolve_deinterlace_field(settings::DeinterlaceMode::Auto, &prog),
            DeinterlaceField::Off
        );
        assert_eq!(
            resolve_deinterlace_field(settings::DeinterlaceMode::Auto, &tff),
            DeinterlaceField::TopFieldFirst
        );
        assert_eq!(
            resolve_deinterlace_field(settings::DeinterlaceMode::Auto, &bff),
            DeinterlaceField::BottomFieldFirst
        );
        assert_eq!(
            resolve_deinterlace_field(settings::DeinterlaceMode::TopFieldFirst, &prog),
            DeinterlaceField::TopFieldFirst
        );
        assert_eq!(
            resolve_deinterlace_field(settings::DeinterlaceMode::BottomFieldFirst, &tff),
            DeinterlaceField::BottomFieldFirst
        );
        assert_eq!(
            resolve_deinterlace_field(settings::DeinterlaceMode::Off, &tff),
            DeinterlaceField::Off
        );

        // Software RGBA BWDIF+ESTDIF reconstructs combed odd rows in TFF without touching even rows.
        let w = 8u32;
        let h = 6u32;
        let mut ring = VecDeque::new();
        let mut scratch = [Vec::new(), Vec::new(), Vec::new()];
        let mut rgba = vec![0u8; (w as usize) * (h as usize) * 4];
        for y in 0..h as usize {
            for x in 0..w as usize {
                let off = (y * w as usize + x) * 4;
                let v = if y % 2 == 0 { 200u8 } else { 0u8 };
                rgba[off] = v;
                rgba[off + 1] = v;
                rgba[off + 2] = v;
                rgba[off + 3] = 255;
            }
        }
        deinterlace_software_rgba(
            &mut ring,
            &mut scratch,
            0,
            w,
            h,
            &mut rgba,
            DeinterlaceField::TopFieldFirst,
        );
        // Kept even field rows remain untouched (200), reconstructed odd field row interpolates toward 200.
        assert_eq!(rgba[0], 200);
        assert!(rgba[(w as usize * 4) + 2 * 4] > 100);
    }

    #[test]
    fn i01_b08_b12_worker_handle_joins_reconcile_clears_temporal_and_hw_planes_share_arc() {
        // I-01: instant_open handle must keep Some(join_handle) so Drop joins instead of detaching.
        let ctx = egui::Context::default();
        let h = VideoPlayerHandle::spawn_inner(
            String::new(),
            false,
            0,
            ctx,
            false,
            true,
            PlaybackDrive::Transport,
        )
        .expect("spawn instant_open worker");
        assert!(
            h.join_handle.is_some(),
            "I-01: instant_open worker must not detach join_handle"
        );
        drop(h);

        // B-12 + B-08: attach_temporal_hw_planes reuses Arc<Vec<u8>> zero-copy and upgrade clears rings.
        let mut state = test_state();
        state.deinterlace_mode = settings::DeinterlaceMode::TopFieldFirst;
        let mk_hw_frame = |idx: usize, byte: u8| {
            let shared = Arc::new(vec![byte; 64 * 64 * 3 / 2]);
            ReadyFrame {
                generation: 1,
                request: 1,
                frame_index: idx,
                pts_ms: i64::try_from(idx).unwrap_or(0) * 40,
                source_pts: None,
                exact: true,
                width: 64,
                height: 64,
                rgba: Vec::new(),
                preview_image: None,
                yuv: Some(ReadyYuv {
                    depth: 8,
                    strides: [64; 2],
                    color: render::yuv::Color {
                        coefficients: [104_597, 132_201, 25_675, 53_279],
                        full_range: false,
                        primaries: 1,
                        transfer: 1,
                    },
                    props: media::VideoFrameProps::default(),
                    hdr_output: HdrOutputMode::EncodedPassthrough,
                    deinterlace: DeinterlaceField::TopFieldFirst,
                    hw_frame: None,
                    hw_prev: None,
                    hw_next: None,
                    curr_planes: Some(Arc::clone(&shared)),
                    prev_planes: None,
                    next_planes: None,
                    overlay: None,
                }),
                decode_ms: 0.0,
                render_ms: 0.0,
            }
        };
        let mut f0 = mk_hw_frame(0, 10);
        let f0_arc = Arc::clone(f0.yuv.as_ref().unwrap().curr_planes.as_ref().unwrap());
        state.attach_temporal_hw_planes(&mut f0);
        assert!(Arc::ptr_eq(
            &f0_arc,
            &state.hw_prev_plane.as_ref().unwrap().data
        ));

        let mut f1 = mk_hw_frame(1, 20);
        let f2 = mk_hw_frame(2, 30);
        let f2_arc = Arc::clone(f2.yuv.as_ref().unwrap().curr_planes.as_ref().unwrap());
        state.lookahead.push_back(f2);
        state.attach_temporal_hw_planes(&mut f1);
        let y1 = f1.yuv.as_ref().unwrap();
        assert!(Arc::ptr_eq(y1.prev_planes.as_ref().unwrap(), &f0_arc));
        assert!(Arc::ptr_eq(y1.next_planes.as_ref().unwrap(), &f2_arc));

        state.sw_temporal_ring.push_back(SwRgbFrame {
            frame_index: 1,
            width: 8,
            height: 8,
            channels: [Vec::new(), Vec::new(), Vec::new()],
        });
        reconcile_caches_after_upgrade(&mut state, false);
        assert!(state.hw_prev_plane.is_none());
        assert!(state.sw_temporal_ring.is_empty());
    }

    #[test]
    fn w14_p1_frame_cache_budget_8k_active_frame_and_temporal_accounting() {
        let mut state = test_state();
        let bytes_8k_rgba = 7_680 * 4_320 * 4;
        // At base 64 MiB default, 8K RGBA (126.6 MiB) does not fit; once dynamic budget is raised
        // to settings default 256 MiB via `set_frame_cache_budget_mb(256)`, 8K fits cleanly.
        assert_eq!(state.frame_cache_max_bytes, 64 * 1024 * 1024);
        state.set_frame_cache_budget_mb(256);
        assert_eq!(state.frame_cache_max_bytes, 256 * 1024 * 1024);
        assert!(bytes_8k_rgba <= state.frame_cache_max_bytes);
        let retained_ok = state.evict_clean_paused_to_fit(bytes_8k_rgba);
        let _ = retained_ok;
        // Verify active paused frame with temporal prev+next accounts for all planes cleanly.
        let entry_with_temporal = CleanPausedFrame {
            frame_index: 10,
            source_pts: None,
            pts_ms: 400,
            width: 64,
            height: 64,
            rgba: Vec::new(),
            yuv: Some(ReadyYuv {
                depth: 8,
                strides: [64; 2],
                color: render::yuv::Color {
                    coefficients: [104_597, 132_201, 25_675, 53_279],
                    full_range: false,
                    primaries: 1,
                    transfer: 1,
                },
                props: media::VideoFrameProps::default(),
                hdr_output: HdrOutputMode::EncodedPassthrough,
                deinterlace: DeinterlaceField::TopFieldFirst,
                hw_frame: None,
                hw_prev: None,
                hw_next: None,
                curr_planes: Some(Arc::new(vec![1; 1024])),
                prev_planes: Some(Arc::new(vec![2; 1024])),
                next_planes: Some(Arc::new(vec![3; 1024])),
                overlay: None,
            }),
        };
        assert_eq!(entry_with_temporal.byte_len(), 3072);

        state.set_frame_cache_budget_mb(32);
        assert_eq!(state.frame_cache_max_bytes, 32 * 1024 * 1024);
        assert!(bytes_8k_rgba > state.frame_cache_max_bytes);
        state.set_frame_cache_budget_mb(512);
        assert_eq!(state.frame_cache_max_bytes, 512 * 1024 * 1024);
    }

    #[test]
    fn w14_p1_paused_redraw_keeps_temporal_prev_plane_without_shifting() {
        let mut state = test_state();
        state.deinterlace_mode = settings::DeinterlaceMode::TopFieldFirst;
        let mk_hw = |idx: usize, byte: u8| ReadyFrame {
            generation: 1,
            request: 1,
            frame_index: idx,
            pts_ms: i64::try_from(idx).unwrap_or(0) * 40,
            source_pts: None,
            exact: true,
            width: 64,
            height: 64,
            rgba: Vec::new(),
            preview_image: None,
            yuv: Some(ReadyYuv {
                depth: 8,
                strides: [64; 2],
                color: render::yuv::Color {
                    coefficients: [104_597, 132_201, 25_675, 53_279],
                    full_range: false,
                    primaries: 1,
                    transfer: 1,
                },
                props: media::VideoFrameProps::default(),
                hdr_output: HdrOutputMode::EncodedPassthrough,
                deinterlace: DeinterlaceField::TopFieldFirst,
                hw_frame: None,
                hw_prev: None,
                hw_next: None,
                curr_planes: Some(Arc::new(vec![byte; 64 * 64 * 3 / 2])),
                prev_planes: None,
                next_planes: None,
                overlay: None,
            }),
            decode_ms: 0.0,
            render_ms: 0.0,
        };
        let mut f0 = mk_hw(0, 10);
        let f0_arc = Arc::clone(f0.yuv.as_ref().unwrap().curr_planes.as_ref().unwrap());
        state.attach_temporal_hw_planes(&mut f0);

        let f2 = mk_hw(2, 30);
        let f2_arc = Arc::clone(f2.yuv.as_ref().unwrap().curr_planes.as_ref().unwrap());
        state.lookahead.push_back(f2);

        // First render of frame 1 picks up frame 0 as `prev_planes` and frame 2 as `next_planes`.
        let mut f1_first = mk_hw(1, 20);
        state.attach_temporal_hw_planes(&mut f1_first);
        assert!(Arc::ptr_eq(
            f1_first.yuv.as_ref().unwrap().prev_planes.as_ref().unwrap(),
            &f0_arc
        ));
        assert!(Arc::ptr_eq(
            f1_first.yuv.as_ref().unwrap().next_planes.as_ref().unwrap(),
            &f2_arc
        ));

        // Second render of frame 1 (paused subtitle redraw while typing) must STILL retain
        // frame 0 in `prev_planes` (and frame 2 in `next_planes`) without shifting references.
        let mut f1_redraw = mk_hw(1, 20);
        state.attach_temporal_hw_planes(&mut f1_redraw);
        assert!(
            Arc::ptr_eq(
                f1_redraw
                    .yuv
                    .as_ref()
                    .unwrap()
                    .prev_planes
                    .as_ref()
                    .unwrap(),
                &f0_arc
            ),
            "paused redraw on frame 1 must preserve frame 0 prev_planes"
        );
        assert!(
            Arc::ptr_eq(
                f1_redraw
                    .yuv
                    .as_ref()
                    .unwrap()
                    .next_planes
                    .as_ref()
                    .unwrap(),
                &f2_arc
            ),
            "paused redraw on frame 1 must preserve frame 2 next_planes"
        );
    }

    #[test]
    fn w14_p1_pre_overlay_mismatch_and_w14_p0_prepare_preview_image_guard() {
        let f = ReadyFrame {
            generation: 1,
            request: 1,
            frame_index: 5,
            pts_ms: 200,
            source_pts: None,
            exact: true,
            width: 1280,
            height: 720,
            rgba: Vec::new(),
            preview_image: None,
            yuv: None,
            decode_ms: 0.0,
            render_ms: 0.0,
        };
        assert!(pre_overlay_matches(&f, Some((1280, 720, 200))));
        assert!(!pre_overlay_matches(&f, Some((1920, 1080, 200))));
        assert!(!pre_overlay_matches(&f, Some((1280, 720, 240))));

        // Mismatched RGBA slice length must return None cleanly instead of panicking inside ColorImage.
        let mut bad_rgba = vec![255u8; 64 * 64 * 4];
        assert!(prepare_preview_image(&mut bad_rgba, 128, 64).is_none());
        let mut ok_rgba = vec![255u8; 4 * 4 * 4];
        assert!(prepare_preview_image(&mut ok_rgba, 4, 4).is_some());
    }

    #[test]
    fn w14_p2_prefetch_coalescing_and_frame_arrival_condvar_wake() {
        let batched = coalesce_commands(vec![
            PlayerCmd::PrefetchFrame(10),
            PlayerCmd::PrefetchFrame(12),
        ]);
        assert!(matches!(batched.as_slice(), [PlayerCmd::PrefetchFrame(12)]));

        let superseded = coalesce_commands(vec![
            PlayerCmd::PrefetchFrame(10),
            PlayerCmd::RequestFrame {
                target: 5,
                playback: false,
                request: 9,
            },
        ]);
        assert!(matches!(
            superseded.as_slice(),
            [PlayerCmd::RequestFrame {
                target: 5,
                request: 9,
                ..
            }]
        ));

        let ctx = egui::Context::default();
        let h = VideoPlayerHandle::spawn_inner(
            String::new(),
            false,
            256,
            ctx,
            false,
            false,
            PlaybackDrive::Transport,
        )
        .expect("spawn");
        let slot = Arc::clone(&h.frame_arrival);
        let t = thread::spawn(move || {
            thread::sleep(Duration::from_millis(5));
            notify_frame_arrival(Some(&slot), 42, 7);
        });
        assert!(h.wait_frame_arrival(42, 7, Duration::from_millis(500)));
        t.join().unwrap();
    }

    #[test]
    fn w14_p2_rotated_90deg_hardware_render_composites_subtitles_for_upright_display() {
        let mut state = test_state();
        state.display_rotation_deg = 90;
        let ass = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1080\nPlayResY: 1920\n\
                   [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
                   Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,0,0,5,0,0,0,1\n\
                   [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
                   Dialogue: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,,{\\an5\\pos(540,1800)\\bord0\\shad0\\p1}m 0 0 l 60 0 60 30 0 30{\\p0}\n";
        state.ass_script = AssContent::Memory(ass.to_owned());
        let frame = ReadyFrame {
            generation: 1,
            request: 1,
            frame_index: 0,
            pts_ms: 1000,
            source_pts: None,
            exact: true,
            width: 1920,
            height: 1080,
            rgba: Vec::new(),
            preview_image: None,
            yuv: Some(ReadyYuv {
                depth: 8,
                strides: [1920, 1920],
                color: render::yuv::Color {
                    coefficients: [104_597, 132_201, 25_675, 53_279],
                    full_range: false,
                    primaries: 1,
                    transfer: 1,
                },
                props: media::VideoFrameProps {
                    rotation_deg: 90,
                    ..media::VideoFrameProps::default()
                },
                hdr_output: HdrOutputMode::EncodedPassthrough,
                deinterlace: DeinterlaceField::Off,
                hw_frame: None,
                hw_prev: None,
                hw_next: None,
                curr_planes: Some(Arc::new(vec![16; 1920 * 1080 * 3 / 2])),
                prev_planes: None,
                next_planes: None,
                overlay: None,
            }),
            decode_ms: 0.0,
            render_ms: 0.0,
        };
        let rendered = state.render_hardware(frame).expect("render_hardware");
        let ov = rendered
            .yuv
            .as_ref()
            .and_then(|y| y.overlay.as_ref())
            .expect("90-deg overlay must render");
        let rect = ov.rect();
        assert!(
            ov.sample_at(1800, 539).is_some_and(|p| p[3] > 200),
            "expected upright rotated overlay near (1800, 539), rect={rect:?}"
        );
    }

    #[test]
    fn b06_anamorphic_1440x1080_sar_4_3_playres_1920x1080_square_drawing_and_rotation() {
        assert!((effective_libass_par((4, 3), 0) - 0.75).abs() < 1e-9);
        assert!((effective_libass_par((4, 3), 180) - 0.75).abs() < 1e-9);
        assert!((effective_libass_par((4, 3), 90) - (4.0 / 3.0)).abs() < 1e-9);
        assert!((effective_libass_par((4, 3), 270) - (4.0 / 3.0)).abs() < 1e-9);
        assert!((effective_libass_par((1, 1), 0) - 1.0).abs() < 1e-9);
        assert!((effective_libass_par((0, 0), 90) - 1.0).abs() < 1e-9);

        let ass = concat!(
            "[Script Info]\n",
            "ScriptType: v4.00+\n",
            "PlayResX: 1920\n",
            "PlayResY: 1080\n",
            "WrapStyle: 0\n\n",
            "[V4+ Styles]\n",
            "Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n",
            "Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,0,0,7,0,0,0,1\n\n",
            "[Events]\n",
            "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
            "Dialogue: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,,{\\an7\\pos(100,100)\\bord0\\shad0\\p1}m 0 0 l 100 0 100 100 0 100\n",
        );

        let mut state = test_state();
        state.sar = (4, 3);
        state.display_rotation_deg = 0;
        state.ass_script = AssContent::Memory(ass.to_owned());

        let mk_frame = |rot_deg: i32| ReadyFrame {
            generation: 1,
            request: 1,
            frame_index: 0,
            pts_ms: 1_000,
            source_pts: None,
            exact: true,
            width: 1440,
            height: 1080,
            rgba: Vec::new(),
            preview_image: None,
            yuv: Some(ReadyYuv {
                depth: 8,
                strides: [1440, 1440],
                color: render::yuv::Color {
                    coefficients: [104_597, 132_201, 25_675, 53_279],
                    full_range: false,
                    primaries: 1,
                    transfer: 1,
                },
                props: media::VideoFrameProps {
                    rotation_deg: rot_deg,
                    ..media::VideoFrameProps::default()
                },
                hdr_output: HdrOutputMode::EncodedPassthrough,
                deinterlace: DeinterlaceField::Off,
                hw_frame: None,
                hw_prev: None,
                hw_next: None,
                curr_planes: Some(Arc::new(vec![16; 1440 * 1080 * 3 / 2])),
                prev_planes: None,
                next_planes: None,
                overlay: None,
            }),
            decode_ms: 0.0,
            render_ms: 0.0,
        };

        let rendered = state
            .render_hardware(mk_frame(0))
            .expect("render anamorphic");
        let sub_ren = state.renderer.as_ref().expect("renderer initialized");
        assert_eq!(sub_ren.storage_size(), (1440, 1080));
        assert!((sub_ren.pixel_aspect() - 0.75).abs() < 1e-6);

        let ov = rendered
            .yuv
            .as_ref()
            .and_then(|y| y.overlay.as_ref())
            .expect("anamorphic overlay");
        let rect = ov.rect();
        let w = rect.width();
        let h = rect.height();
        let rgba = ov.rgba();
        let (mut min_x, mut max_x, mut min_y, mut max_y) = (u32::MAX, 0u32, u32::MAX, 0u32);
        for py in 0..h {
            for px in 0..w {
                if rgba[((py * w + px) * 4 + 3) as usize] > 0 {
                    min_x = min_x.min(px);
                    max_x = max_x.max(px);
                    min_y = min_y.min(py);
                    max_y = max_y.max(py);
                }
            }
        }
        let dw = max_x - min_x + 1;
        let dh = max_y - min_y + 1;
        assert!(
            (75..=78).contains(&dw) && (99..=103).contains(&dh),
            "1440x1080 SAR 4:3 PlayRes 1920x1080 square drawing should render ~75x100 coded (100x100 on 4:3 display), got {dw}x{dh}"
        );

        // Rotating 90 deg swaps storage dimensions and inverts PAR to 4/3.
        state.display_rotation_deg = 90;
        let _ = state.render_hardware(mk_frame(90)).expect("render rotated");
        let rot_ren = state.renderer.as_ref().expect("renderer");
        assert_eq!(rot_ren.storage_size(), (1080, 1440));
        assert!((rot_ren.pixel_aspect() - (4.0 / 3.0)).abs() < 1e-6);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn b07_b26_replace_events_raw_queue_coalescing_and_playback_amend_skip_fonts() {
        let mut full_with_fonts = String::from(
            "[Script Info]\nScriptType: v4.00+\nPlayResX: 320\nPlayResY: 180\n\n\
             [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
             Style: Default,Arial,36,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,0,0,7,0,0,0,1\n\n\
             [Fonts]\nfontname: dummy_embedded.ttf\n",
        );
        for _ in 0..512 {
            full_with_fonts.push_str(
                "MDEyMzQ1Njc4OWFiY2RlZmdoaWprbG1ub3BxcnN0dXZ3eHl6MDEyMzQ1Njc4OWFiY2RlZmdoaWprbA==\n",
            );
        }
        full_with_fonts.push_str(
            "\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
             Dialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,{\\an7\\pos(10,10)\\p1}m 0 0 l 40 0 40 40 0 40\n",
        );

        let parsed = ass_core::parse_ass(&full_with_fonts);
        let script = parsed.value;

        // 1. `serialize_preview_events_only` omits `[Fonts]`/`[Script Info]` and applies single-line override.
        let ev_only = serialize_preview_events_only(
            &script,
            Some((0, r"{\an7\pos(10,10)\p1}m 0 0 l 80 0 80 40 0 40")),
        );
        assert!(ev_only.starts_with("[Events]\nFormat:"));
        assert!(!ev_only.contains("[Fonts]"));
        assert!(!ev_only.contains("dummy_embedded.ttf"));
        assert!(ev_only.contains("l 80 0 80 40 0 40"));
        assert!(
            script
                .events()
                .next()
                .expect("ev0")
                .text()
                .contains("l 40 0 40 40 0 40"),
            "events-only preview serialization must not mutate the cached ScriptFile"
        );

        // 2. WorkerState loads full track once, then handles `ReplaceEventsRaw` and `EditAssText`
        //    via `replace_events_raw` without rebuilding `[Fonts]` or destroying `ASS_Track`.
        let mut state = test_state();
        state.ass_script = AssContent::Script(Arc::new(script.clone()), None);
        {
            let r = state.ensure_renderer(320, 180).expect("init renderer");
            assert!(r.has_loaded_track());
            assert!(r.has_bitmaps_at(1_000));
            assert!(!r.has_bitmaps_at(3_000));
        }
        assert!(state.renderer_track_matches_script_header);

        let (tx, rx) = mpsc::channel();
        let ctx = egui::Context::default();
        let id = AtomicU64::new(0);
        let queued = AtomicUsize::new(0);

        // Playback `EditAssText` uses the `[Events]`-only fast path (`replace_events_raw`).
        handle_command(
            PlayerCmd::EditAssText(Some((0, String::new()))),
            &mut state,
            &tx,
            &id,
            &queued,
            &ctx,
        );
        assert!(rx.try_recv().is_err(), "EditAssText must not emit AssError");
        assert!(
            !state
                .renderer
                .as_mut()
                .expect("renderer")
                .has_bitmaps_at(1_000),
            "clearing text via fast events-only amend must clear bitmaps"
        );

        // Explicit `PlayerCmd::ReplaceEventsRaw` replaces events on loaded track directly.
        let shifted_events = "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
            Dialogue: 0,0:00:02.50,0:00:04.00,Default,,0,0,0,,{\\an7\\pos(10,10)\\p1}m 0 0 l 40 0 40 40 0 40\n"
            .to_owned();
        handle_command(
            PlayerCmd::ReplaceEventsRaw(shifted_events),
            &mut state,
            &tx,
            &id,
            &queued,
            &ctx,
        );
        assert!(rx.try_recv().is_err());
        let r = state.renderer.as_mut().expect("renderer");
        assert!(!r.has_bitmaps_at(1_000));
        assert!(r.has_bitmaps_at(3_000));

        // 3. `CoalesceSegment` keeps latest `ReplaceEventsRaw` after a preceding full snapshot,
        //    and clears stale `ReplaceEventsRaw` when a newer full snapshot arrives.
        let coalesced = coalesce_commands(vec![
            PlayerCmd::LoadAssMemory("full1".into()),
            PlayerCmd::ReplaceEventsRaw("ev1".into()),
            PlayerCmd::ReplaceEventsRaw("ev2".into()),
            PlayerCmd::SeekFrame(10),
            PlayerCmd::ReplaceEventsRaw("ev_old".into()),
            PlayerCmd::LoadAssMemory("full2".into()),
        ]);
        assert!(matches!(
            coalesced.as_slice(),
            [
                PlayerCmd::LoadAssMemory(f1),
                PlayerCmd::ReplaceEventsRaw(ev2),
                PlayerCmd::SeekFrame(10),
                PlayerCmd::LoadAssMemory(f2),
            ] if f1 == "full1" && ev2 == "ev2" && f2 == "full2"
        ));

        // 4. `PendingAssState` / `VideoPlayerHandle::queue_ass_events_raw` & `queue_ass_script`:
        //    queuing a full snapshot followed by `events_raw` applies both in order cleanly.
        let mut slot_state = test_state();
        {
            let mut g = slot_state.pending_ass.lock().unwrap();
            g.snapshot = Some(PendingAssSnapshot::Memory(full_with_fonts.clone()));
            g.events_raw = Some(
                "Dialogue: 0,0:00:05.00,0:00:06.00,Default,,0,0,0,,{\\an7\\pos(10,10)\\p1}m 0 0 l 40 0 40 40 0 40\n"
                    .to_owned(),
            );
            g.notified = true;
        }
        apply_pending_ass_slot(&mut slot_state, false, &tx, &queued, &ctx);
        assert!(slot_state.ass_script.has_events_at(5_500));
        assert!(!slot_state.ass_script.has_events_at(1_000));
        let r2 = slot_state.ensure_renderer(320, 180).expect("lazy init");
        assert!(!r2.has_bitmaps_at(1_000));
        assert!(r2.has_bitmaps_at(5_500));

        // Exercise live `VideoPlayerHandle::queue_ass_script` + `queue_ass_events_raw`.
        let handle = VideoPlayerHandle::spawn_inner(
            full_with_fonts,
            false,
            256,
            egui::Context::default(),
            false,
            false,
            PlaybackDrive::Transport,
        )
        .expect("spawn handle");
        handle
            .queue_ass_script(&script, Some((0, "edited".to_owned())))
            .expect("queue_ass_script");
        handle
            .queue_ass_events_raw(
                "Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Live\n".to_owned(),
            )
            .expect("queue_ass_events_raw");
        drop(handle);
    }

    #[test]
    fn opus4_events_only_playback_push_and_header_match_preserve_renderer_track() {
        let script = Arc::new(ass_core::parse_ass(&format!(
            "{}\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,LineA\n",
            new_test_ass()
        )).value);
        let mut state = test_state();
        state.ass_script = AssContent::Script(Arc::clone(&script), None);
        {
            let r = state.ensure_renderer(320, 180).expect("init renderer");
            assert!(r.has_loaded_track());
        }
        let initial_hash = state
            .loaded_script_header_hash
            .expect("loaded_script_header_hash");
        assert!(state.renderer_track_matches_script_header);

        let (tx, rx) = mpsc::channel();
        let ctx = egui::Context::default();
        let queued = AtomicUsize::new(0);

        // Simulated Play after paused edit: reloading an Arc<ScriptFile> with identical static
        // header updates `[Events]` via `replace_events_raw` WITHOUT clearing header match!
        let mut edited_script = (*script).clone();
        edited_script
            .events_section_mut()
            .expect("events")
            .get_event_mut(0)
            .expect("ev0")
            .set_text("LineB");
        reload_ass_content(
            &mut state,
            AssContent::Script(Arc::new(edited_script), None),
            false,
            &tx,
            &queued,
            &ctx,
        );
        assert!(rx.try_recv().is_err());
        assert!(state.renderer_track_matches_script_header);
        assert_eq!(state.loaded_script_header_hash, Some(initial_hash));

        // Events-only playback slot push puts payload in `events_raw` (leaving `snapshot` `None`)
        // and preserves `renderer_track_matches_script_header`.
        let slot_handle =
            VideoPlayerHandle::spawn(String::new(), false, 256, egui::Context::default())
                .expect("spawn handle");
        slot_handle
            .queue_ass_events_raw_with_epoch(
                "Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,LineC\n".to_owned(),
                10,
            )
            .expect("queue events epoch 10");
        {
            let guard = slot_handle.pending_ass.lock().unwrap();
            assert!(guard.snapshot.is_none());
            assert!(
                guard
                    .events_raw
                    .as_deref()
                    .is_some_and(|s| s.contains("LineC"))
            );
            assert_eq!(guard.last_events_epoch, Some(10));
        }
        // Dropping VideoPlayerHandle retires join_handle cleanly without blocking UI thread.
        let drop_t0 = Instant::now();
        drop(slot_handle);
        assert!(drop_t0.elapsed() < Duration::from_millis(200));
    }

    #[test]
    fn h13_11_park_lookahead_deduplicates_frames_and_enforces_full_byte_budget() {
        let mut state = test_state();
        state.frame_cache_max_bytes = 2_000;

        let mk_sw = |idx: usize, bytes: usize| ReadyFrame {
            generation: 1,
            request: 1,
            frame_index: idx,
            pts_ms: 0,
            source_pts: None,
            exact: true,
            width: 10,
            height: 10,
            #[allow(clippy::cast_possible_truncation)]
            rgba: vec![idx as u8; bytes],
            preview_image: None,
            yuv: None,
            decode_ms: 0.0,
            render_ms: 0.0,
        };
        // Pre-seed frame 5 (900 B) and lookahead [frame 5 (900 B), frame 6 (900 B), frame 7 (900 B)].
        state.clean_paused_cache.push_back(CleanPausedFrame {
            frame_index: 5,
            source_pts: None,
            pts_ms: 0,
            width: 10,
            height: 10,
            rgba: vec![5u8; 900],
            yuv: None,
        });
        state.lookahead.push_back(mk_sw(5, 900));
        state.lookahead.push_back(mk_sw(6, 900));
        state.lookahead.push_back(mk_sw(7, 900));
        state.park_lookahead();

        let total: usize = state
            .clean_paused_cache
            .iter()
            .map(CleanPausedFrame::byte_len)
            .sum();
        assert!(
            total <= state.frame_cache_max_bytes,
            "exceeded budget: {total}"
        );
        let indices: Vec<usize> = state
            .clean_paused_cache
            .iter()
            .map(|c| c.frame_index)
            .collect();
        assert_eq!(
            indices,
            vec![5, 6],
            "duplicate frame 5 must deduplicate cleanly"
        );
    }

    #[test]
    fn h14_03_attach_temporal_hw_planes_clears_half_missing_neighbors_and_h14_11_strided_zero_copy()
    {
        // H14-03: Only `prev` available (`next` empty) must NOT leave half-temporal planes attached.
        let mut state = test_state();
        state.deinterlace_mode = settings::DeinterlaceMode::TopFieldFirst;
        let mk_hw = |idx: usize| ReadyFrame {
            generation: 1,
            request: 1,
            frame_index: idx,
            pts_ms: 0,
            source_pts: None,
            exact: true,
            width: 64,
            height: 64,
            rgba: Vec::new(),
            preview_image: None,
            yuv: Some(ReadyYuv {
                depth: 8,
                strides: [64; 2],
                color: render::yuv::Color {
                    coefficients: [104_597, 132_201, 25_675, 53_279],
                    full_range: false,
                    primaries: 1,
                    transfer: 1,
                },
                props: media::VideoFrameProps::default(),
                hdr_output: HdrOutputMode::EncodedPassthrough,
                deinterlace: DeinterlaceField::TopFieldFirst,
                hw_frame: None,
                hw_prev: None,
                hw_next: None,
                curr_planes: Some(Arc::new(vec![16u8; 64 * 64 * 3 / 2])),
                prev_planes: None,
                next_planes: None,
                overlay: None,
            }),
            decode_ms: 0.0,
            render_ms: 0.0,
        };
        let mut f0 = mk_hw(0);
        state.attach_temporal_hw_planes(&mut f0);
        let mut f1 = mk_hw(1);
        state.attach_temporal_hw_planes(&mut f1);
        let y1 = f1.yuv.as_ref().unwrap();
        assert!(y1.prev_planes.is_none() && y1.next_planes.is_none());

        // H14-11: resolve_hw_plane_slices preserves direct flat/strided borrowing without copying.
        let strided = vec![42u8; 256 * 4];
        let [y, uv] = resolve_hw_plane_slices(None, Some(&strided), 256 * 2).unwrap();
        assert!(std::ptr::eq(y.as_ptr(), strided.as_ptr()));
        assert_eq!(y.len(), 256 * 2);
        assert_eq!(uv.len(), 256 * 2);
    }

    #[test]
    fn w19_writeback_keeps_alpha_and_the_source_field_on_odd_sized_frames() {
        let (w, h) = (9usize, 7usize);
        let mut scratch = [Vec::new(), Vec::new(), Vec::new()];
        for (field, parity) in [
            (DeinterlaceField::TopFieldFirst, 0),
            (DeinterlaceField::BottomFieldFirst, 1),
        ] {
            let input: Vec<_> = (0..w * h)
                .flat_map(|idx| {
                    let p = if (idx / w) % 2 == parity { 200 } else { 0 };
                    [p, p / 2, p / 4, u8::try_from(idx).unwrap()]
                })
                .collect();
            for spatial in [true, false] {
                let mut rgba = input.clone();
                if spatial {
                    deinterlace_sw_spatial_in_place(
                        &mut scratch,
                        w,
                        h,
                        w * h,
                        rgba.len(),
                        &mut rgba,
                        field,
                    );
                } else {
                    deinterlace_software_rgba(
                        &mut VecDeque::new(),
                        &mut scratch,
                        0,
                        9,
                        7,
                        &mut rgba,
                        field,
                    );
                }
                for (idx, (src, dst)) in input
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(rgba.as_chunks::<4>().0)
                    .enumerate()
                {
                    assert_eq!(src[3], dst[3]);
                    if (idx / w) % 2 == parity {
                        assert_eq!(src, dst);
                    }
                }
                assert!(rgba != input);
            }
        }
    }

    #[test]
    fn w19_large_sw_frames_reuse_both_spatial_planes_without_a_partial_ring() {
        let mut ring = VecDeque::with_capacity(3);
        let mut scratch = [Vec::new(), Vec::new(), Vec::new()];
        // Just beyond the three-frame budget, but still below the old single-frame test.
        let (w, h) = (2560u32, 1440u32);
        let len = (w * h) as usize;
        let mut rgba = vec![119u8; 4 * len];
        let mut addresses = [std::ptr::null(); 2];
        for idx in 0..2 {
            deinterlace_software_rgba(
                &mut ring,
                &mut scratch,
                idx,
                w,
                h,
                &mut rgba,
                DeinterlaceField::TopFieldFirst,
            );
            assert!(ring.is_empty());
            assert_eq!(scratch[0].len(), len);
            assert_eq!(scratch[1].len(), len);
            let used = [scratch[0].as_ptr(), scratch[1].as_ptr()];
            if idx != 0 {
                assert_eq!(addresses, used);
            }
            addresses = used;
            assert!(rgba.iter().all(|&v| v == 119));
        }
    }

    #[test]
    fn w19_forward_sw_steps_match_temporal_reference_and_preserve_the_next_frame() {
        let Some((_dir, mut state)) = fixture_state() else {
            return;
        };
        state.deinterlace_mode = settings::DeinterlaceMode::TopFieldFirst;
        let mut expected_ring = VecDeque::with_capacity(3);
        let mut planes = [Vec::new(), Vec::new(), Vec::new()];
        let mut expected = Vec::new();
        for idx in [0, 2, 1] {
            state
                .video
                .as_mut()
                .unwrap()
                .decode_frame_with_options_into(idx, &mut expected, true)
                .unwrap();
            deinterlace_software_rgba(
                &mut expected_ring,
                &mut planes,
                idx,
                64,
                64,
                &mut expected,
                DeinterlaceField::TopFieldFirst,
            );
        }
        let mut rgba = Vec::new();
        for idx in 0..=1 {
            let frame = state
                .decode_software_uncached(idx, false, &mut rgba, None)
                .unwrap();
            assert_eq!(frame.pts_ms, i64::try_from(idx).unwrap() * 40);
            assert!(frame.exact);
        }
        assert!(state.sw_temporal_ring.iter().any(|f| f.frame_index == 2));
        assert!(rgba == expected);
        let frame = state
            .decode_software_uncached(2, false, &mut rgba, None)
            .unwrap();
        assert_eq!(frame.pts_ms, 80);
        assert!(state.sw_temporal_ring.iter().any(|f| f.frame_index == 3));
        assert!(sw_ring_total_bytes(&state.sw_temporal_ring) <= SW_TEMPORAL_RING_MAX_BYTES);
    }

    #[test]
    fn opus49_deinterlace_software_rgba_uses_temporal_neighbors_and_bounds_ring_memory() {
        let mut ring = VecDeque::new();
        let mut scratch = [Vec::new(), Vec::new(), Vec::new()];
        let (w, h) = (16u32, 8u32);
        let rgba_len = (w as usize) * (h as usize) * 4;
        let mk_combed = |field_even: u8, field_odd: u8| -> Vec<u8> {
            let mut buf = vec![255u8; rgba_len];
            for y in 0..h as usize {
                let v = if y % 2 == 0 { field_even } else { field_odd };
                for x in 0..w as usize {
                    let off = (y * w as usize + x) * 4;
                    buf[off] = v;
                    buf[off + 1] = v;
                    buf[off + 2] = v;
                }
            }
            buf
        };

        // Prime ring with neighbors (prev = 9, next = 11) where field 1 carries motion delta +10
        // and temporal sample 220; frame 10 has flat even/odd=20 so spatial ESTDIF alone keeps 20,
        // while temporal BWDIF reading `ring` pulls upward from `prev`/`next` (`> 20`).
        let mut f9 = mk_combed(20, 220);
        deinterlace_software_rgba(
            &mut ring,
            &mut scratch,
            9,
            w,
            h,
            &mut f9,
            DeinterlaceField::TopFieldFirst,
        );
        let mut f11 = mk_combed(30, 220);
        deinterlace_software_rgba(
            &mut ring,
            &mut scratch,
            11,
            w,
            h,
            &mut f11,
            DeinterlaceField::TopFieldFirst,
        );

        let mut f10_temporal = mk_combed(20, 20);
        deinterlace_software_rgba(
            &mut ring,
            &mut scratch,
            10,
            w,
            h,
            &mut f10_temporal,
            DeinterlaceField::TopFieldFirst,
        );

        // Compare against isolated spatial-only frame 10 (no neighbors).
        let mut spatial_ring = VecDeque::new();
        let mut f10_spatial = mk_combed(20, 20);
        deinterlace_software_rgba(
            &mut spatial_ring,
            &mut scratch,
            10,
            w,
            h,
            &mut f10_spatial,
            DeinterlaceField::TopFieldFirst,
        );

        let odd_sample_temporal = f10_temporal[(3 * w as usize + 8) * 4];
        let odd_sample_spatial = f10_spatial[(3 * w as usize + 8) * 4];
        assert!(
            odd_sample_temporal > odd_sample_spatial + 3,
            "temporal BWDIF must read neighbors from sw_temporal_ring (temporal={odd_sample_temporal}, spatial={odd_sample_spatial})"
        );
        assert!(
            sw_ring_total_bytes(&ring) <= SW_TEMPORAL_RING_MAX_BYTES,
            "ring memory must remain within bound"
        );

        // Verify 1080p stays strictly <= 18 MiB across repeated frames.
        let (w1080, h1080) = (1920u32, 1080u32);
        let mut ring_1080 = VecDeque::new();
        let mut rgba_1080 = vec![128u8; (w1080 as usize) * (h1080 as usize) * 4];
        for idx in 0..5 {
            deinterlace_software_rgba(
                &mut ring_1080,
                &mut scratch,
                idx,
                w1080,
                h1080,
                &mut rgba_1080,
                DeinterlaceField::TopFieldFirst,
            );
            assert!(sw_ring_total_bytes(&ring_1080) <= SW_TEMPORAL_RING_MAX_BYTES);
            assert!(ring_1080.len() <= 3);
        }

        // Verify 4K (1 frame = 23.7 MiB > 18 MiB) leaves zero frames retained in ring.
        let (w4k, h4k) = (3840u32, 2160u32);
        let mut rgba_4k = vec![128u8; (w4k as usize) * (h4k as usize) * 4];
        deinterlace_software_rgba(
            &mut ring_1080,
            &mut scratch,
            0,
            w4k,
            h4k,
            &mut rgba_4k,
            DeinterlaceField::TopFieldFirst,
        );
        assert_eq!(ring_1080.len(), 0);
        assert_eq!(sw_ring_total_bytes(&ring_1080), 0);
    }

    #[test]
    fn opus27_manual_rotation_override_overrides_stream_matrix_and_renders_upright() {
        let mut state = test_state();
        state.ass_script = AssContent::Memory(
            "[Script Info]\nScriptType: v4.00+\nPlayResX: 32\nPlayResY: 64\n\
             [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
             Dialogue: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,,Line\n"
                .to_owned(),
        );
        state.display_rotation_deg = 180;
        assert_eq!(state.effective_rotation_deg(), 180);

        let (tx, _rx) = mpsc::channel();
        let id = AtomicU64::new(0);
        let queued = AtomicUsize::new(0);
        let ctx = egui::Context::default();
        handle_command(
            PlayerCmd::SetDisplayRotationOverride(Some(90)),
            &mut state,
            &tx,
            &id,
            &queued,
            &ctx,
        );
        assert_eq!(state.effective_rotation_deg(), 90);

        // Decoding a frame whose VideoFrameProps carries stream matrix 180 must NOT clobber
        // `manual_rotation_override` (effective rotation remains 90).
        let frame = state.build_hardware_ready_frame(
            0,
            None,
            64,
            32,
            1_000,
            8,
            render::yuv::Color {
                coefficients: [104_597, 132_201, 25_675, 53_279],
                full_range: false,
                primaries: 1,
                transfer: 1,
            },
            media::VideoFrameProps {
                rotation_deg: 180,
                ..media::VideoFrameProps::default()
            },
            16 * 1024 * 1024,
            None,
            Some(Arc::new(vec![16; 64 * 32 * 3 / 2])),
            0.0,
        );
        assert_eq!(state.display_rotation_deg, 180);
        assert_eq!(state.effective_rotation_deg(), 90);
        let _ = state.render_hardware(frame).expect("render with override");
        let ren = state.renderer.as_ref().expect("renderer configured");
        assert_eq!(ren.storage_size(), (32, 64));

        handle_command(
            PlayerCmd::SetDisplayRotationOverride(None),
            &mut state,
            &tx,
            &id,
            &queued,
            &ctx,
        );
        assert_eq!(state.effective_rotation_deg(), 180);
    }

    #[test]
    fn opus49_snapshot_clean_sw_rgba_from_state_uses_clean_cache_before_decode() {
        let mut state = test_state();
        state.clean_paused_cache.push_back(CleanPausedFrame {
            frame_index: 7,
            source_pts: None,
            pts_ms: 280,
            width: 2,
            height: 2,
            rgba: vec![9, 8, 7, 255, 1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255],
            yuv: None,
        });
        let snap = snapshot_clean_sw_rgba_from_state(&mut state, 7).expect("cached SW snapshot");
        assert_eq!(snap.0, 2);
        assert_eq!(snap.1, 2);
        assert_eq!(&snap.2[..4], &[9, 8, 7, 255]);
    }

    #[test]
    fn media_05_ffms2_default_open_publishes_actual_decoded_track_index() {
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
            return;
        }

        let dir = tempfile::tempdir().expect("fixture dir");
        let clip = dir.path().join("two_tracks_default_second.mkv");
        let ok = std::process::Command::new(&exe)
            .args([
                "-y",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=red:s=64x48:r=24:d=0.2",
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:s=80x60:r=24:d=0.2",
                "-map",
                "0:v",
                "-map",
                "1:v",
                "-c:v",
                "ffv1",
                "-disposition:v:0",
                "-default",
                "-disposition:v:1",
                "default",
            ])
            .arg(&clip)
            .status()
            .expect("generate two-track mkv")
            .success();
        assert!(ok, "ffmpeg failed creating two-track mkv");

        let mut state = test_state();
        state.video_provider = crate::ProviderPreference::FfmpegSource;
        state.instant_open = true;
        let (tx, rx) = mpsc::channel();
        let latest = AtomicU64::new(1);
        let queued = AtomicUsize::new(0);
        let cancel = Arc::new(AtomicBool::new(false));
        let ctx = egui::Context::default();

        handle_open_video(
            &clip, -1, 1, &cancel, &mut state, &tx, &latest, &queued, &ctx,
        );

        let mut ready_info = None;
        let mut published_tracks = None;
        while let Ok(evt) = rx.try_recv() {
            match evt {
                PlayerEvent::VideoReady { info, .. } => ready_info = Some(info),
                PlayerEvent::VideoTracks {
                    entries,
                    active_stream_index,
                } => published_tracks = Some((entries, active_stream_index)),
                _ => {}
            }
        }

        let ready_info = ready_info.expect("VideoReady emitted");
        let (entries, active_stream_index) = published_tracks.expect("VideoTracks emitted");
        let selected = state.video.as_ref().expect("video opened").selected_track();
        assert_eq!(
            selected, active_stream_index,
            "VideoTracks active_stream_index must equal the actual FFMS2 selected_track"
        );
        let active_entry = entries
            .iter()
            .find(|e| Some(e.stream_index) == active_stream_index)
            .expect("active VideoTracks entry present");
        assert_eq!(
            (active_entry.width, active_entry.height),
            (ready_info.width, ready_info.height),
            "published VideoTracks entry dimensions must match VideoReady"
        );
    }

    #[test]
    fn media_05_12_and_16_track_resolution_and_backend_fallback_cache_reconciliation() {
        let entries = vec![
            app_core::media::VideoTrackInfo {
                stream_index: 0,
                label: "Track 0".to_owned(),
                codec: "h264".to_owned(),
                width: 640,
                height: 360,
                is_default: false,
            },
            app_core::media::VideoTrackInfo {
                stream_index: 2,
                label: "Track 2".to_owned(),
                codec: "hevc".to_owned(),
                width: 1920,
                height: 1080,
                is_default: true,
            },
        ];
        assert_eq!(
            resolve_active_video_track_index(-1, Some(0), &entries),
            Some(0),
            "authoritative decoder selected_track must override is_default fallback"
        );
        assert_eq!(
            resolve_active_video_track_index(-1, None, &entries),
            Some(2)
        );
        assert_eq!(
            resolve_active_video_track_index(2, Some(2), &entries),
            Some(2)
        );

        let mut state = test_state();
        state.display_rotation_deg = 0;
        state.displayed_pts = Some(400);
        state.displayed_pts_ns = Some(400_000_000);
        state.displayed_exact = true;
        state.clean_paused_cache.push_back(CleanPausedFrame {
            frame_index: 5,
            source_pts: Some(200_000_000),
            pts_ms: 200,
            width: 2,
            height: 2,
            rgba: vec![255; 16],
            yuv: None,
        });
        state.sw_temporal_ring.push_back(SwRgbFrame {
            frame_index: 5,
            width: 2,
            height: 2,
            channels: [vec![1; 4], vec![2; 4], vec![3; 4]],
        });
        state.sw_next = Some((6, 240, media::VideoFrameProps::default()));

        let (tx, rx) = mpsc::channel();
        reconcile_caches_on_backend_change(&mut state, false, 90, Some(&tx));
        assert!(state.clean_paused_cache.is_empty());
        assert!(state.sw_temporal_ring.is_empty());
        assert!(state.sw_next.is_none());
        assert_eq!(state.displayed_pts, None);
        assert_eq!(state.displayed_pts_ns, None);
        assert!(!state.displayed_exact);
        assert_eq!(state.display_rotation_deg, 90);
        assert!(matches!(
            rx.try_recv(),
            Ok(PlayerEvent::VideoDisplayRotation(90))
        ));
    }
}
