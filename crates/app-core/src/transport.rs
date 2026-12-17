//! Media transport glue: connects [`EditorApp`] to asynchronous video/audio providers
//! (open from menus, drag and drop and the command line; play/step/seek; subtitle re-render after
//! every edit; audio-master A/V sync; audio timing commit).
//!
//! Everything here is provider-agnostic: it only talks to the [`VideoProvider`],
//! [`AudioProvider`], [`MediaFactory`] and [`FileDialogs`] traits, so the pure-Rust fallbacks and the
//! native Windows providers behave identically.

use crate::media::{
    ConfiguredDummyVideoProvider, MediaEvent, PickKind, VideoMeta, VideoProvider as _,
};
use crate::{AppError, EditorApp};
use ass_core::{AssTime, serialize_ass};
use audio_view::TimelineMarkerIndex;
use keyframes::{TimeType, Timecodes};
use playback::Clock;
use std::path::Path;
use timing_controller::{
    DialogueTimingController, PlayRangeKind, TimeRangeMs, TimingControllerConfig,
};
use ui_audio::AudioPanelAction;
use ui_video::{VideoPanelAction, ZoomMode};
use video_geometry::{AspectRatioMode, Rotation};

/// File extensions opened as video.
pub const VIDEO_EXTENSIONS: &[&str] = &[
    "mkv", "mp4", "m4v", "avi", "mov", "webm", "ts", "m2ts", "mts", "m2t", "wmv", "flv", "ogv",
    "mpg", "mpeg", "vob", "rmvb", "rm", "mxf", "3gp", "3g2", "f4v", "asf", "divx", "ivf", "y4m",
    "nut", "dv",
];
/// File extensions opened as audio-only sources.
pub const AUDIO_EXTENSIONS: &[&str] = &[
    "wav", "flac", "mp3", "aac", "m4a", "ogg", "opus", "wma", "mka", "ac3", "dts", "eac3", "aif",
    "aiff", "ape", "wv", "tta", "amr", "caf", "mp2", "mpa", "thd", "truehd", "mlp", "dtshd", "oga",
    "w64",
];

/// Minimum interval between foreground-activity notifications to the background verifier (100 ms).
const ACTIVITY_DEBOUNCE_NS: u64 = 100_000_000;

/// `(doc_instance_id, doc_revision, video_gen, receiver)` for async frame-check results (`#122`).
pub(crate) type FrameCheckReceiver = (
    u64,
    u64,
    u64,
    std::sync::mpsc::Receiver<Result<frame_check::FrameCheckReport, String>>,
);

/// Maximum number of earlier non-active overlapping lines pulled in for ASS transitive collisions.
const MAX_TRANSITIVE_COLLISION_EXTRA: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ActiveLinePlayback {
    line_index: usize,
    stable_id: u64,
    start_ms: i64,
    end_ms: i64,
}

/// The authored seek may still be in transit when the backend refines a provisional timeline.
#[derive(Clone, Copy)]
struct StartupProjectSeek {
    authored_frame: u32,
    applied_position: (i64, u32),
}

/// Per-session transport bookkeeping (what was last pushed to the providers).
#[allow(clippy::struct_excessive_bools)]
pub struct TransportState {
    pub(crate) last_commit: Option<u64>,
    last_marker_rev: Option<u64>,
    subtitle_epoch: u64,
    last_snippet_frame_cs: Option<u32>,
    /// Whether the renderer currently holds the complete script (rather than a per-frame snippet).
    renderer_has_full_script: bool,
    playback_script_revision: Option<u64>,
    /// Cached `(start_cs, end_cs, event_idx)` sorted by `start_cs`, plus binary max-end
    /// segment tree for O(k log N) lookup of overlapping events (`#113`).
    snippet_time_index: Vec<(u32, u32, usize)>,
    snippet_seg_tree: Vec<u32>,
    snippet_seg_cap: usize,
    snippet_tree_stack: Vec<(usize, usize, usize)>,
    /// Cached non-event sections (`[Script Info]`, `[V4+ Styles]`, `[Fonts]`, `[Graphics]`,
    /// plus `[Events]` header & `Format:` line) rebuilt only when static script parts change.
    snippet_header_prefix: String,
    /// Cached `[Events]\nFormat: ...` header prefix for zero-copy events-only updates (B07/B26).
    snippet_events_header: String,
    /// Static header `(hash, fonts_rev, using_second)` currently loaded into the video renderer's track.
    renderer_static_rev: Option<(u64, u64, bool)>,
    /// O(1) cache `(non_text_rev, fonts_rev, using_second, static_hash)` so keystrokes skip hashing.
    cached_static_hash: Option<(u64, u64, bool, u64)>,
    snippet_static_rev: Option<(u64, u64, bool)>,
    snippet_cache_rev: Option<(u64, bool)>,
    /// Last seen [`VisualDragSession::multi_preview_rev`] pushed to the video renderer (`H04-04`).
    last_visual_preview_rev: u64,
    /// Reusable per-frame event hit buffer (`D-27`, zero allocations on idle/playback scrub).
    snippet_hits_scratch: Vec<usize>,
    pub(crate) requested_frame: Option<u32>,
    pub(crate) last_active_line: Option<usize>,
    pub(crate) last_active_line_id: Option<u64>,
    was_playing: bool,
    audio_running: bool,
    last_activity_ns: Option<u64>,
    /// Wall-clock playback started by an audio-only action (no video attached).
    pending_audio: Option<TimeRangeMs>,
    pub audio_only_end_ms: Option<i64>,
    active_line_play: Option<ActiveLinePlayback>,
    /// End timestamp of an active bounded playback range (used to preserve Play Line/Range across seeks, `H04-05`).
    play_range_end_ms: Option<i64>,
    /// Saved `active_line_play` during a video seekbar drag (`H04-05`).
    seek_drag_line_play: Option<ActiveLinePlayback>,
    /// Saved range end during a video seekbar drag (`H04-05`).
    seek_drag_range_end_ms: Option<i64>,
    /// True once the user manually chooses display rotation for the active video.
    pub(crate) manual_rotation_override: bool,
    /// Last `(frame, subtitle_epoch, using_second, multi_preview_rev)` composited onto a host-composited provider.
    pub(crate) last_composited_key: Option<(u32, u64, bool, u64)>,
    /// Display prefs & frame index to restore once a switched video track emits `VideoReady`.
    pub(crate) pending_track_restore: Option<PendingVideoTrackRestore>,
    /// True once `open_video` begins loading audio from the same video container so discovering
    /// 2+ audio tracks triggers the Aegisub-style "Choose audio track" modal once.
    pub(crate) pending_video_audio_track_prompt: bool,
    /// An explicit File/Recent/drop selection is committed only after the track chooser confirms it.
    pending_audio_source: Option<std::path::PathBuf>,
    /// Monotonic generation bumped on every video / timecode swap so stale frame-check workers
    /// never overwrite results (`#122`).
    pub(crate) video_gen: u64,
    /// Background `frame-check` report receiver keyed by `(doc_instance_id, doc_rev, video_gen)`.
    pub(crate) frame_check_rx: Option<FrameCheckReceiver>,
    /// Per-instance background MKV subtitle stream probe receiver (`#103`).
    pub(crate) video_sub_probe_rx: Option<(std::path::PathBuf, std::sync::mpsc::Receiver<bool>)>,
    /// Opt-in background `version-check` release status receiver.
    pub(crate) update_check_rx:
        Option<std::sync::mpsc::Receiver<Result<version_check::UpdateStatus, String>>>,
    /// Active off-thread Fonts Collector job handle (`Part A #4`).
    pub(crate) fonts_collect_job: Option<crate::file_menu::FontsCollectJob>,
    /// Active off-thread WAV clip export handle (`#35`).
    pub(crate) wav_export_job: Option<crate::tools_host::WavExportJob>,
    pub(crate) retired_wav_handles: Vec<std::thread::JoinHandle<()>>,
    /// Non-blocking cancellable MKV scan, preview, and import workers (`#50` & `#53`).
    pub(crate) mkv_scan_job: Option<crate::mkv_host::MkvScanJob>,
    pub(crate) mkv_preview_job: Option<crate::mkv_host::MkvPreviewJob>,
    pub(crate) mkv_import_job: Option<crate::mkv_host::MkvImportJob>,
    pub(crate) mkv_picker_from_video: bool,
    pub(crate) mkv_picker_for_second_sub: Option<std::path::PathBuf>,
    pub(crate) pending_mkv_replacement: Option<Box<crate::mkv_host::PendingVideoReplacement>>,
    pub(crate) retired_mkv_handles: Vec<std::thread::JoinHandle<()>>,
    /// Off-thread windowed VAD segment scan receiver (`#109`).
    pub(crate) vad_scan_rx:
        Option<std::sync::mpsc::Receiver<(String, Vec<timing_controller::SpeechSegment>)>>,
    pub(crate) vad_scan_pending_key: Option<String>,
    /// Cached `(frame_count, cfr_or_hash, start_cs, end_cs)` frame-boundary tables (`TimeType::Start` / `TimeType::End`) for Shift Times (`B04`).
    pub(crate) cached_frame_bounds: Option<CachedFrameBounds>,
    /// Tracks whether playback/audio was active before a video seekbar drag started (`#94`).
    pub(crate) seek_drag_resume: bool,
    /// Subtitle document active when the current file-backed video was opened. An inherited
    /// video can remain visible without taking ownership of the next document's authored link.
    pub(crate) video_opened_for_document: Option<u64>,
    /// Extra links awaiting the same decision as the project video.
    pub(crate) pending_sidecars: crate::linked_inputs::Sidecars,
    /// Pending `[Aegisub Project Garbage]` `Video Position` frame restored when `save_ui_state_in_script` is enabled.
    pub(crate) pending_project_video_pos: Option<u32>,
    /// Pending `[Aegisub Project Garbage]` `Video Zoom Percent` scale restored when `save_ui_state_in_script` is enabled.
    pub(crate) pending_project_video_zoom: Option<f64>,
    /// Video the pending `Video Position` / `Video Zoom Percent` were saved for (the video linked
    /// to the subtitle they came from); the view is applied only to that video.
    pub(crate) pending_project_video_target: Option<std::path::PathBuf>,
    /// Set when a saved video position was just applied while the active line is still unsynced:
    /// the next active-line sync must not seek the video back to that line.
    pub(crate) keep_restored_video_pos: bool,
    startup_project_seek: Option<StartupProjectSeek>,
    /// Tracked launcher threads for `File -> New Window` (`I-11`).
    pub(crate) new_window_launchers: Vec<WindowLauncherHandle>,
}

pub(crate) type FrameBoundsPair = (std::sync::Arc<Vec<u32>>, std::sync::Arc<Vec<u32>>);
pub(crate) type CachedFrameBounds = (u32, u64, std::sync::Arc<Vec<u32>>, std::sync::Arc<Vec<u32>>);

pub(crate) struct NewWindowLaunchOutcome {
    pub(crate) saved_settings: Option<(std::path::PathBuf, settings::AppSettings)>,
    pub(crate) error: Option<String>,
}

pub(crate) type WindowLauncherHandle = (
    std::sync::mpsc::Receiver<NewWindowLaunchOutcome>,
    std::thread::JoinHandle<()>,
);

impl Default for TransportState {
    fn default() -> Self {
        Self {
            last_commit: None,
            last_marker_rev: None,
            subtitle_epoch: 0,
            last_snippet_frame_cs: None,
            renderer_has_full_script: false,
            playback_script_revision: None,
            snippet_time_index: Vec::new(),
            snippet_seg_tree: Vec::new(),
            snippet_seg_cap: 0,
            snippet_tree_stack: Vec::with_capacity(64),
            snippet_header_prefix: String::new(),
            snippet_events_header: String::new(),
            renderer_static_rev: None,
            cached_static_hash: None,
            snippet_static_rev: None,
            snippet_cache_rev: None,
            last_visual_preview_rev: 0,
            snippet_hits_scratch: Vec::with_capacity(16),
            requested_frame: None,
            last_active_line: None,
            last_active_line_id: None,
            was_playing: false,
            audio_running: false,
            last_activity_ns: None,
            pending_audio: None,
            audio_only_end_ms: None,
            active_line_play: None,
            play_range_end_ms: None,
            seek_drag_line_play: None,
            seek_drag_range_end_ms: None,
            manual_rotation_override: false,
            last_composited_key: None,
            pending_track_restore: None,
            pending_video_audio_track_prompt: false,
            pending_audio_source: None,
            video_gen: 0,
            frame_check_rx: None,
            video_sub_probe_rx: None,
            update_check_rx: None,
            fonts_collect_job: None,
            wav_export_job: None,
            retired_wav_handles: Vec::new(),
            mkv_scan_job: None,
            mkv_preview_job: None,
            mkv_import_job: None,
            mkv_picker_from_video: false,
            mkv_picker_for_second_sub: None,
            pending_mkv_replacement: None,
            retired_mkv_handles: Vec::new(),
            vad_scan_rx: None,
            vad_scan_pending_key: None,
            cached_frame_bounds: None,
            seek_drag_resume: false,
            video_opened_for_document: None,
            pending_sidecars: crate::linked_inputs::Sidecars::default(),
            pending_project_video_pos: None,
            pending_project_video_zoom: None,
            pending_project_video_target: None,
            keep_restored_video_pos: false,
            startup_project_seek: None,
            new_window_launchers: Vec::new(),
        }
    }
}

impl std::fmt::Debug for TransportState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransportState")
            .field("last_commit", &self.last_commit)
            .field("subtitle_epoch", &self.subtitle_epoch)
            .field("requested_frame", &self.requested_frame)
            .field("audio_running", &self.audio_running)
            .finish_non_exhaustive()
    }
}

impl Drop for TransportState {
    fn drop(&mut self) {
        if let Some(mut job) = self.wav_export_job.take() {
            job.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(h) = job.join_handle.take() {
                let _ = h.join();
            }
        }
        for h in self.retired_wav_handles.drain(..) {
            let _ = h.join();
        }
        if let Some(mut job) = self.mkv_scan_job.take() {
            job.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(h) = job.handle.take() {
                let _ = h.join();
            }
        }
        if let Some(mut job) = self.mkv_preview_job.take() {
            job.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(h) = job.handle.take() {
                let _ = h.join();
            }
        }
        if let Some(mut job) = self.mkv_import_job.take() {
            job.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(h) = job.handle.take() {
                let _ = h.join();
            }
        }
        for h in self.retired_mkv_handles.drain(..) {
            let _ = h.join();
        }
        for (_, handle) in self.new_window_launchers.drain(..) {
            let _ = handle.join();
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct PendingVideoTrackRestore {
    zoom_mode: ZoomMode,
    zoom_tenths: u16,
    aspect_mode: AspectRatioMode,
    flip_h: bool,
    flip_v: bool,
    pan_x: f64,
    pan_y: f64,
    frame: u32,
}

impl TransportState {
    pub(crate) fn clear_startup_project_seek(&mut self) {
        self.startup_project_seek = None;
    }

    /// Forces the next frame to re-push the script and re-request the displayed frame.
    pub fn invalidate(&mut self) {
        self.video_gen = self.video_gen.wrapping_add(1);
        self.last_commit = None;
        self.last_marker_rev = None;
        self.last_snippet_frame_cs = None;
        self.renderer_has_full_script = false;
        self.renderer_static_rev = None;
        self.cached_static_hash = None;
        self.playback_script_revision = None;
        self.snippet_static_rev = None;
        self.snippet_cache_rev = None;
        self.requested_frame = None;
        self.active_line_play = None;
        self.play_range_end_ms = None;
        self.seek_drag_line_play = None;
        self.seek_drag_range_end_ms = None;
        self.last_composited_key = None;
        self.seek_drag_resume = false;
    }
}

#[must_use]
const fn deg_to_rotation(deg: i32) -> Rotation {
    match deg.rem_euclid(360) {
        45..=134 => Rotation::Deg90,
        135..=224 => Rotation::Deg180,
        225..=314 => Rotation::Deg270,
        _ => Rotation::Deg0,
    }
}

fn ext_of(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// `true` when `path` has a known video container extension.
#[must_use]
pub fn is_video_path(path: &Path) -> bool {
    VIDEO_EXTENSIONS.contains(&ext_of(path).as_str())
}

/// `true` when `path` has a known audio-only extension.
#[must_use]
pub fn is_audio_path(path: &Path) -> bool {
    AUDIO_EXTENSIONS.contains(&ext_of(path).as_str())
}

fn timecodes_from(meta_pts: &[i64], fps_num: u64, fps_den: u64) -> Option<Timecodes> {
    if meta_pts.len() > 1
        && meta_pts.first() != meta_pts.last()
        && let Ok(tc) = Timecodes::from_vfr_ms(meta_pts.to_vec())
    {
        return Some(tc);
    }
    let (num, den) = if fps_num == 0 || fps_den == 0 {
        (24_000, 1_001)
    } else {
        (fps_num, fps_den)
    };
    Timecodes::from_cfr(num, den).ok()
}

/// Builds [`Timecodes`] from per-frame presentation timestamps, falling back to CFR.
#[must_use]
pub fn timecodes_for(frame_pts_ms: &[i64], fps_num: u64, fps_den: u64) -> Option<Timecodes> {
    timecodes_from(frame_pts_ms, fps_num, fps_den)
}

impl EditorApp {
    pub(crate) fn push_log_entry_level(
        &mut self,
        level: log_window::LogLevel,
        raw_msg: &str,
        prefixed: String,
    ) {
        self.shell.dialogs.log_lines.push(prefixed);
        let cap = self.shell.settings.advanced.log_max_entries.min(500_000);
        if cap > 0 && self.shell.dialogs.log_lines.len() > cap {
            let excess = self.shell.dialogs.log_lines.len() - cap;
            self.shell.dialogs.log_lines.drain(..excess);
        }
        let timestamp_ms = u64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis()),
        )
        .unwrap_or(u64::MAX);
        self.shell.ring_log.push(log_window::LogRecord {
            timestamp_ms,
            level,
            target: "app".to_owned(),
            message: raw_msg.to_owned(),
        });
    }

    /// Records a visible, user-facing notice (status bar, event log and a dismissable dialog).
    pub fn notify_error(&mut self, msg: impl Into<String>) {
        let msg = msg.into();
        self.shell.status_message.clone_from(&msg);
        self.shell.pending_error = Some(msg.clone());
        self.push_log_entry_level(log_window::LogLevel::Error, &msg, format!("ERROR {msg}"));
        self.notice = Some(msg);
    }

    /// Records an inline dialog validation/apply error (`#184`) without hiding the active dialog
    /// behind an external notice modal.
    pub fn notify_dialog_inline_error(&mut self, msg: impl Into<String>) {
        let msg = msg.into();
        self.shell.status_message.clone_from(&msg);
        self.shell.pending_error = Some(msg.clone());
        self.push_log_entry_level(log_window::LogLevel::Error, &msg, format!("ERROR {msg}"));
    }

    /// Records an informational status line (status bar + event log).
    pub fn notify_status(&mut self, msg: impl Into<String>) {
        let msg = msg.into();
        self.shell.status_message.clone_from(&msg);
        self.notify_log_only(msg);
    }

    /// Records an informational log line to the event log without overwriting the status bar.
    pub fn notify_log_only(&mut self, msg: impl Into<String>) {
        let msg = msg.into();
        self.push_log_entry_level(log_window::LogLevel::Info, &msg, format!("INFO  {msg}"));
    }

    /// Opens `path` as a video through the native media factory (asynchronous; the first frame
    /// appears as soon as the provider reports it). Also starts decoding its audio track.
    pub fn open_video(&mut self, path: &Path, ctx: &egui::Context) -> Result<(), AppError> {
        self.open_video_with_audio(path, ctx, true)
    }

    pub(super) fn open_video_with_audio(
        &mut self,
        path: &Path,
        ctx: &egui::Context,
        use_embedded: bool,
    ) -> Result<(), AppError> {
        let ass_text = self.render_ass_text();
        let Some(factory) = self.factory.as_mut() else {
            return Err(AppError::Media(
                "no native video backend is available in this build".to_owned(),
            ));
        };
        factory.set_video_provider(&self.shell.settings.video.provider);
        factory.set_video_index_preferences(
            self.shell.settings.video.idle_preindex_siblings,
            self.shell.settings.video.index_cache_max_mb,
        );
        let video = factory
            .open_video(path, ctx, ass_text)
            .map_err(AppError::Media)?;
        // Drop the previous source first (cancels its background indexing).
        self.stop_playback();
        self.scene_detect.cancel();
        self.shell.scene_detect_status = ui_shell::SceneDetectUiStatus::Hidden;
        crate::sign_tracker_host::reset_for_video_change(self);
        self.video = video;
        self.sync_frame_cache_budget();
        self.video
            .set_hdr_display_mode(self.shell.settings.video.hdr_mode);
        self.video
            .set_deinterlace_mode(self.shell.settings.video.deinterlace_mode);
        self.video_path = Some(path.to_path_buf());
        self.transport.clear_startup_project_seek();
        self.transport.video_opened_for_document = Some(self.shell.doc.instance_id());
        self.pending_remembered_video = None;
        self.transport.pending_sidecars = crate::linked_inputs::Sidecars::default();
        self.shell.file_menu.video_path_loaded = true;
        self.shell.record_recent_video(path.to_path_buf());
        self.record_video_for_current_subtitle(path);
        self.shell.video_indexing_progress = None;
        self.shell.video_indexing_ratio = None;
        self.stage1_tracker.clear();
        self.stage1_timeline = None;
        self.pending_reconcile = None;
        self.transport.manual_rotation_override = false;
        self.transport.pending_track_restore = None;
        self.dismiss_audio_choice();
        self.shell.active_video_track = None;
        self.commit_pending_editbox_time_if_needed();
        self.shell.detach_video();
        self.shell.editbox.invalidate_cache();
        self.transport.invalidate();
        self.ensure_default_untitled_line();
        self.sync_or_defer_video_tracks(path);
        if self.shell.settings.video.scene_detection {
            self.maybe_start_scene_detection();
        }
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            self.notify_log_only(format!("Opening video {name} ..."));
        }
        if use_embedded {
            self.attach_video_audio_tracks(path, ctx);
        }
        Ok(())
    }

    fn attach_video_audio_tracks(&mut self, path: &Path, ctx: &egui::Context) {
        // Audio of the same container: probe tracks synchronously via header-only probe (< 2 ms).
        // When 2+ audio tracks exist, open `ChooseAudioTrack` immediately WITHOUT spawning
        // heavy audio decode/indexing/WASAPI until the user confirms (`W18-UI-03`).
        if !self.shell.settings.video.auto_open_audio || self.audio_path.as_deref() == Some(path) {
            return;
        }
        self.close_audio();
        if let Err(err) = self.start_audio_source(path, ctx, false) {
            self.notify_error(format!("Audio: {err}"));
        }
    }

    fn dismiss_audio_choice(&mut self) {
        self.transport.pending_video_audio_track_prompt = false;
        self.transport.pending_audio_source = None;
        if self.shell.dialogs.open == Some(ui_dialogs::ActiveDialog::ChooseAudioTrack) {
            self.shell.dialogs.open = None;
            self.shell.pending_audio_track_select = None;
            if self.audio.is_none() {
                self.shell.active_audio_track = None;
                self.shell.audio_tracks.clear();
            }
        }
    }

    fn start_audio_source(
        &mut self,
        path: &Path,
        ctx: &egui::Context,
        explicit: bool,
    ) -> Result<(), AppError> {
        self.dismiss_audio_choice();
        if let Some(factory) = self.factory.as_mut() {
            factory.set_audio_provider(&self.shell.settings.audio.provider);
        }
        let fast_probe = self
            .factory
            .as_ref()
            .is_some_and(|f| f.supports_fast_header_audio_probe());
        let header_tracks = self
            .factory
            .as_ref()
            .filter(|f| fast_probe || (!explicit && !f.populates_audio_tracks_async()))
            .map(|f| f.list_audio_tracks(path))
            .transpose();
        let track = match header_tracks {
            Ok(Some(entries)) if entries.len() >= 2 => {
                let default_idx = entries
                    .iter()
                    .find(|entry| entry.is_default)
                    .or_else(|| entries.first())
                    .map(|entry| entry.stream_index);
                self.open_choose_audio_track_modal(&entries, default_idx);
                if explicit {
                    self.transport.pending_audio_source = Some(path.to_path_buf());
                } else {
                    self.shell.audio_tracks = entries
                        .into_iter()
                        .map(|e| (e.stream_index, e.label))
                        .collect();
                    self.shell.active_audio_track = default_idx;
                }
                return Ok(());
            }
            Ok(Some(entries)) if fast_probe && entries.is_empty() => {
                // An empty list from the default trait implementation is not authoritative.
                return if explicit {
                    Err(AppError::Media(
                        self.shell
                            .catalog
                            .get("audio-no-audio")
                            .unwrap_or("No audio loaded")
                            .to_owned(),
                    ))
                } else {
                    Ok(())
                };
            }
            Ok(Some(mut entries)) => entries.pop(),
            // A failed header probe is not a failed decode. The full provider can still
            // discover tracks (or report its own error) through the normal worker path.
            Ok(None) | Err(_) => None,
        };
        let factory = self.factory.as_mut().ok_or_else(|| {
            AppError::Media("no native audio backend is available in this build".to_owned())
        })?;
        factory.set_audio_cache_ram_mb(self.shell.settings.audio.cache_ram_mb);
        let audio = if let Some(entry) = &track {
            factory.open_audio_track(path, entry.stream_index, ctx)
        } else {
            factory.open_audio(path, ctx)
        }
        .map_err(AppError::Media)?;
        self.stop_audio_only();
        self.audio = Some(audio);
        self.audio_path = Some(path.to_path_buf());
        self.reset_source_vad();
        self.detach_audio_preserving_view_prefs();
        if let Some(entry) = track {
            let resolved = self
                .audio
                .as_deref()
                .map_or(-1, crate::media::AudioProvider::resolved_source_track);
            let idx = if resolved >= 0 {
                resolved
            } else {
                entry.stream_index
            };
            self.shell.audio_tracks = vec![(idx, entry.label)];
            self.shell.active_audio_track = Some(idx);
        } else {
            self.transport.pending_video_audio_track_prompt = !explicit || fast_probe;
            self.sync_or_defer_audio_tracks(path);
        }
        if explicit {
            self.shell.record_recent_audio(path.to_path_buf());
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                self.notify_log_only(format!("Decoding audio {name} ..."));
            }
        }
        Ok(())
    }

    /// Opens `path` as an audio-only source (waveform, spectrum and playback).
    pub fn open_audio(&mut self, path: &Path, ctx: &egui::Context) -> Result<(), AppError> {
        if self.factory.is_some() {
            self.start_audio_source(path, ctx, true)
        } else if ext_of(path) == "wav" {
            self.open_wav_audio(path)
        } else {
            Err(AppError::Media(
                "no native audio backend is available in this build".to_owned(),
            ))
        }
    }

    fn sync_or_defer_video_tracks(&mut self, path: &Path) {
        if self
            .factory
            .as_ref()
            .is_some_and(|f| f.populates_video_tracks_async())
        {
            return;
        }
        self.populate_video_tracks(path);
    }

    fn populate_video_tracks(&mut self, path: &Path) {
        let Ok(tracks) = self
            .factory
            .as_ref()
            .map(|f| f.list_video_tracks(path))
            .transpose()
        else {
            return;
        };
        if let Some(entries) = tracks {
            self.shell.active_video_track = entries
                .iter()
                .find(|entry| entry.is_default)
                .or_else(|| entries.first())
                .map(|entry| entry.stream_index);
            self.shell.video_tracks = entries
                .into_iter()
                .map(|entry| (entry.stream_index, entry.label))
                .collect();
        }
    }

    /// Switches the active container video track to `stream_index`, preserving video zoom,
    /// aspect ratio override, flip, pan, and current frame index.
    ///
    /// # Errors
    /// Returns [`AppError::Media`] if no video source is open or no backend factory is attached.
    pub fn select_video_track(
        &mut self,
        stream_index: i32,
        ctx: &egui::Context,
    ) -> Result<(), AppError> {
        let path = self
            .video_path
            .clone()
            .ok_or_else(|| AppError::Media("no video source is open".to_owned()))?;
        let ass_text = self.render_ass_text();
        let Some(factory) = self.factory.as_mut() else {
            return Err(AppError::Media(
                "no native video backend is available in this build".to_owned(),
            ));
        };
        factory.set_video_provider(&self.shell.settings.video.provider);
        let video = factory
            .open_video_track(&path, stream_index, ctx, ass_text)
            .map_err(AppError::Media)?;
        let restore = PendingVideoTrackRestore {
            zoom_mode: self.shell.video.zoom_mode,
            zoom_tenths: self.shell.video.zoom_tenths,
            aspect_mode: self.shell.video.display.aspect_mode,
            flip_h: self.shell.video.display.flip_h,
            flip_v: self.shell.video.display.flip_v,
            pan_x: self.shell.video.display.pan.x,
            pan_y: self.shell.video.display.pan.y,
            frame: self
                .shell
                .playback
                .as_ref()
                .map_or(0, playback::PlaybackController::current_frame),
        };
        let tracks = std::mem::take(&mut self.shell.video_tracks);
        self.stop_playback();
        self.scene_detect.cancel();
        self.shell.scene_detect_status = ui_shell::SceneDetectUiStatus::Hidden;
        crate::sign_tracker_host::reset_for_video_change(self);
        self.video = video;
        self.sync_frame_cache_budget();
        self.shell.video_indexing_progress = None;
        self.shell.video_indexing_ratio = None;
        self.stage1_tracker.clear();
        self.stage1_timeline = None;
        self.pending_reconcile = None;
        self.transport.manual_rotation_override = false;
        self.dismiss_audio_choice();
        self.shell.detach_video();
        self.shell.video_tracks = tracks;
        self.shell.active_video_track = Some(stream_index);
        self.transport.pending_track_restore = Some(restore);
        self.transport.clear_startup_project_seek();
        self.transport.invalidate();
        let label = self
            .shell
            .video_tracks
            .iter()
            .find(|(idx, _)| *idx == stream_index)
            .map_or_else(|| format!("#{stream_index}"), |(_, l)| l.clone());
        self.notify_status(format!("Switched video track to {label}"));
        Ok(())
    }

    /// Opens an editable Dummy Video canvas matching Aegisub's solid/checkerboard configuration
    /// and immediately composites any active subtitles over frame `0`.
    pub fn open_dummy_video(&mut self, config: ui_dialogs_extra::DummyVideoConfig) {
        let cfg = config.clamped();
        let provider = ConfiguredDummyVideoProvider::new(cfg);
        let tc = provider.timecodes().clone();
        let frame_count = provider.frame_count();
        let kf = provider.keyframes().to_vec();
        let w = provider.width();
        let h = provider.height();

        self.stop_playback();
        self.scene_detect.cancel();
        self.shell.scene_detect_status = ui_shell::SceneDetectUiStatus::Hidden;
        crate::sign_tracker_host::reset_for_video_change(self);
        self.video = Box::new(provider);
        self.video_path = None;
        self.transport.clear_startup_project_seek();
        self.transport.video_opened_for_document = None;
        self.shell.file_menu.video_path_loaded = false;
        self.shell.file_menu.video_has_subtitles = false;
        self.transport.video_sub_probe_rx = None;
        self.shell.video_indexing_progress = None;
        self.shell.video_indexing_ratio = None;
        self.stage1_tracker.clear();
        self.stage1_timeline = None;
        self.pending_reconcile = None;
        self.transport.manual_rotation_override = false;
        self.transport.pending_track_restore = None;
        self.dismiss_audio_choice();
        self.shell.detach_video();
        self.shell
            .attach_video(tc.clone(), frame_count, kf.clone(), w, h);
        self.shell.set_video_sar(1, 1);
        self.transport.invalidate();
        self.ensure_default_untitled_line();
        self.refresh_markers(&kf, &tc);
        crate::dialogs_extra_bridge::sync_video_details_from_provider(self);
        crate::file_menu::on_video_attached(self);

        let epoch = self.transport.subtitle_epoch.wrapping_add(1).max(1);
        self.transport.subtitle_epoch = epoch;
        let ass_text = self.render_ass_text();
        self.video.set_subtitles_with_epoch(ass_text, epoch);
        let _ = self.composite_dummy_video_if_needed();
        let pattern_key = if cfg.checkerboard {
            "dummy-pattern-checkerboard"
        } else {
            "dummy-pattern-solid"
        };
        let pattern_fallback = if cfg.checkerboard {
            "checkerboard"
        } else {
            "solid"
        };
        let pattern = self
            .shell
            .catalog
            .get(pattern_key)
            .unwrap_or(pattern_fallback)
            .to_owned();
        let w_s = w.to_string();
        let h_s = h.to_string();
        let fps_s = format!("{:.3}", cfg.fps);
        let frames_s = frame_count.to_string();
        let msg = self.fmt_msg(
            "status-dummy-video-loaded",
            &[
                ("w", &w_s),
                ("h", &h_s),
                ("fps", &fps_s),
                ("frames", &frames_s),
                ("pattern", &pattern),
            ],
            &format!("Dummy video: {w}x{h} @ {fps_s} fps ({frame_count} frames, {pattern})"),
        );
        self.notify_status(msg);
    }

    /// Applies stream Display Matrix rotation (`0`/`90`/`180`/`270` degrees clockwise) unless
    /// the user has manually overridden rotation for the active video.
    pub fn apply_auto_display_rotation(&mut self, deg: i32) {
        if !self.transport.manual_rotation_override {
            self.shell.video.display.rotation = deg_to_rotation(deg);
        }
        self.refresh_video_script_target();
    }

    /// Sets manual display rotation and blocks automatic Display Matrix updates until the next
    /// video open/close.
    pub fn set_manual_video_rotation(&mut self, rotation: Rotation) {
        self.transport.manual_rotation_override = true;
        self.shell.video.display.rotation = rotation;
        self.refresh_video_script_target();
        let deg = self.effective_display_rotation_deg();
        self.video.set_manual_rotation_override(Some(deg));
        self.transport.invalidate();
    }

    // Exact-index metadata can arrive while a prompt is visible. Keep the
    // read-only target in sync without touching any user-entered draft.
    fn refresh_video_script_target(&mut self) {
        use ui_dialogs::ActiveDialog;
        let (w, h) = self.video_script_dimensions();
        self.shell.video_details.display_size = Some((w, h));
        let matrix = self.shell.video_details.ycbcr_matrix;
        let target = self.shell.video_details.ass_matrix_target();
        match self.shell.dialogs.open {
            Some(ActiveDialog::MismatchPrompt) => {
                self.shell.ycbcr_mismatch.video_res = format!("{w}x{h}");
                self.shell.ycbcr_mismatch.video_matrix = matrix;
            }
            Some(ActiveDialog::Properties) => {
                let props = &mut self.shell.dialogs.properties_extra;
                props.video_width = w;
                props.video_height = h;
                target.clone_into(&mut props.video_ycbcr_matrix);
            }
            Some(ActiveDialog::Resample) => {
                let re = &mut self.shell.dialogs.resample_extra;
                re.video_width = w;
                re.video_height = h;
                target.clone_into(&mut re.video_ycbcr_matrix);
            }
            _ => {}
        }
    }

    /// Returns the effective display rotation angle in clockwise degrees (`0`, `90`, `180`, `270`).
    #[must_use]
    pub(crate) const fn effective_display_rotation_deg(&self) -> i32 {
        match self.shell.video.display.rotation {
            Rotation::Deg0 => 0,
            Rotation::Deg90 => 90,
            Rotation::Deg180 => 180,
            Rotation::Deg270 => 270,
        }
    }

    /// Square-pixel destination for ASS. Keep coded dimensions for raster and tracker tools.
    #[must_use]
    pub(crate) fn video_script_dimensions(&self) -> (u32, u32) {
        self.shell
            .video
            .display
            .script_dimensions(self.video.width(), self.video.height())
    }

    /// Returns the upright post-rotation video dimensions `(width, height)` in pixels (`H08-01`).
    #[must_use]
    pub(crate) fn upright_video_dimensions(&self) -> (u32, u32) {
        let (w, h) = (self.video.width(), self.video.height());
        if matches!(
            self.shell.video.display.rotation,
            Rotation::Deg90 | Rotation::Deg270
        ) {
            (h, w)
        } else {
            (w, h)
        }
    }

    /// Whether the uncommitted multi-line visual-drag preview belongs to the document the video shows:
    /// always for the main document, and for the second subtitle only while the drag targets it.
    #[inline]
    fn visual_preview_allowed(&self, using_second: bool) -> bool {
        !using_second || self.visual_drag.is_dragging_second()
    }

    /// Revision of the drag preview the renderer must reflect (`0` when it belongs to the other document).
    #[inline]
    fn visual_preview_rev_for_video(&self, using_second: bool) -> u64 {
        if self.visual_preview_allowed(using_second) {
            self.visual_drag.multi_preview_rev()
        } else {
            0
        }
    }

    pub(crate) fn composite_dummy_video_if_needed(&mut self) -> bool {
        if !self.video.needs_host_subtitle_compositing() {
            return false;
        }
        let frame = self
            .shell
            .playback
            .as_ref()
            .map_or(0, playback::PlaybackController::current_frame);
        let epoch = self.video.last_subtitle_epoch();
        let using_second = crate::second_sub_bridge::video_target_is_second(self);
        let allow_preview = self.visual_preview_allowed(using_second);
        let preview_rev = self.visual_preview_rev_for_video(using_second);
        let key = (frame, epoch, using_second, preview_rev);
        if self.transport.last_composited_key == Some(key) {
            return false;
        }
        let doc = if using_second && let Some(sec) = self.second_sub.as_ref() {
            &sec.doc
        } else {
            &self.shell.doc
        };
        let has_preview = allow_preview && self.visual_drag.is_active() && preview_rev > 0;
        let has_amend = doc.amended_text_line().is_some_and(|(idx, effective)| {
            doc.script()
                .events_section()
                .and_then(|s| s.get_event(idx))
                .is_some_and(|ev| ev.text() != effective)
        });
        if has_amend || has_preview {
            let frame_ms = self
                .video
                .timecodes()
                .frame_to_time_ms(frame, keyframes::TimeType::Exact);
            let cur_cs = frame_time_ms_to_floor_cs(frame_ms);
            let patched = build_composite_patch_script_with(doc.script(), cur_cs, |idx, base| {
                event_text_override(doc, &self.visual_drag, using_second, idx, base)
            });
            self.video
                .composite_subtitles_with(frame, &patched, &*self.renderer);
        } else {
            self.video
                .composite_subtitles_with(frame, doc.script(), &*self.renderer);
        }
        self.transport.last_composited_key = Some(key);
        true
    }

    fn open_choose_audio_track_modal(
        &mut self,
        entries: &[crate::media::AudioTrackEntry],
        active_stream_index: Option<i32>,
    ) {
        if entries.len() < 2 {
            return;
        }
        let selected_idx = entries
            .iter()
            .position(|e| Some(e.stream_index) == active_stream_index)
            .or_else(|| entries.iter().position(|e| e.is_default))
            .unwrap_or(0);
        let tracks = entries
            .iter()
            .map(|e| ui_dialogs::ChooseAudioTrackItem {
                stream_index: e.stream_index,
                codec: e.codec.clone(),
                language: e.language.clone(),
                title: e.title.clone(),
                fallback_label: e.label.clone(),
            })
            .collect();
        self.shell.dialogs.choose_audio_track = ui_dialogs::ChooseAudioTrackState {
            tracks,
            selected_idx,
        };
        self.shell.dialogs.choose_audio_track_meta = entries
            .iter()
            .map(|e| ui_dialogs::ChooseAudioTrackMeta {
                channels: e.channels,
                sample_rate: e.sample_rate,
                is_default: e.is_default,
            })
            .collect();
        self.shell.dialogs.open = Some(ui_dialogs::ActiveDialog::ChooseAudioTrack);
    }

    fn sync_or_defer_audio_tracks(&mut self, path: &Path) {
        if self
            .factory
            .as_ref()
            .is_some_and(|f| f.populates_audio_tracks_async())
        {
            self.shell.audio_tracks.clear();
            self.shell.active_audio_track = None;
        } else {
            self.populate_audio_tracks(path);
        }
    }

    fn populate_audio_tracks(&mut self, path: &Path) {
        let Ok(tracks) = self
            .factory
            .as_ref()
            .map(|f| f.list_audio_tracks(path))
            .transpose()
        else {
            self.transport.pending_video_audio_track_prompt = false;
            return;
        };
        if let Some(entries) = tracks {
            let prompt = self.transport.pending_video_audio_track_prompt;
            self.transport.pending_video_audio_track_prompt = false;
            let default_idx = entries
                .iter()
                .find(|entry| entry.is_default)
                .or_else(|| entries.first())
                .map(|entry| entry.stream_index);
            self.shell.audio_tracks = entries
                .iter()
                .map(|entry| (entry.stream_index, entry.label.clone()))
                .collect();
            self.shell.active_audio_track = default_idx;
            if prompt && entries.len() >= 2 {
                self.open_choose_audio_track_modal(&entries, default_idx);
            }
        } else {
            self.transport.pending_video_audio_track_prompt = false;
        }
    }

    /// Switches the active container audio track to `stream_index`, preserving UI view prefs.
    pub fn select_audio_track(
        &mut self,
        stream_index: i32,
        ctx: &egui::Context,
    ) -> Result<(), AppError> {
        let pending = self.transport.pending_audio_source.take();
        let explicit = pending.is_some();
        let path = pending
            .or_else(|| self.audio_path.clone())
            .or_else(|| self.video_path.clone())
            .ok_or_else(|| AppError::Media("no audio or video source is open".to_owned()))?;
        let Some(factory) = self.factory.as_mut() else {
            return Err(AppError::Media(
                "no native audio backend is available in this build".to_owned(),
            ));
        };
        factory.set_audio_provider(&self.shell.settings.audio.provider);
        factory.set_audio_cache_ram_mb(self.shell.settings.audio.cache_ram_mb);
        let audio = factory
            .open_audio_track(&path, stream_index, ctx)
            .map_err(AppError::Media)?;
        self.stop_audio_only();
        self.audio = Some(audio);
        if explicit {
            self.shell.record_recent_audio(path.clone());
            self.shell.audio_tracks = self
                .shell
                .dialogs
                .choose_audio_track
                .tracks
                .iter()
                .map(|item| (item.stream_index, item.fallback_label.clone()))
                .collect();
        }
        self.audio_path = Some(path);
        self.reset_source_vad();
        let tracks = std::mem::take(&mut self.shell.audio_tracks);
        self.detach_audio_preserving_view_prefs();
        self.shell.audio_tracks = tracks;
        let resolved = self
            .audio
            .as_deref()
            .map_or(-1, crate::media::AudioProvider::resolved_source_track);
        let effective_idx = if resolved >= 0 {
            resolved
        } else {
            stream_index
        };
        self.shell.active_audio_track = Some(effective_idx);
        let label = self
            .shell
            .audio_tracks
            .iter()
            .find(|(idx, _)| *idx == effective_idx)
            .map_or_else(|| format!("#{effective_idx}"), |(_, lbl)| lbl.clone());
        let mut msg = String::new();
        if !self.shell.catalog.format_into(
            "status-audio-track-switched",
            &[("track", label.as_str())],
            &mut msg,
        ) {
            msg = format!("Audio track: {label}");
        }
        self.notify_status(msg);
        Ok(())
    }

    pub(crate) fn load_aux_keyframes_file(&mut self, path: &Path) -> Result<(), AppError> {
        let n = self
            .shell
            .open_keyframes_from_path(path)
            .map_err(AppError::Media)?;
        let tc = self.active_video_timecodes();
        let kfs = self.active_video_keyframes();
        self.refresh_markers(&kfs, &tc);
        let n_s = n.to_string();
        let path_s = path.display().to_string();
        let msg = self.fmt_msg(
            "status-keyframes-loaded",
            &[("count", &n_s), ("path", &path_s)],
            &format!("Loaded {n_s} keyframe(s) from {path_s}"),
        );
        self.notify_status(msg);
        Ok(())
    }

    pub(crate) fn load_aux_timecodes_file(&mut self, path: &Path) -> Result<(), AppError> {
        self.commit_pending_editbox_time_if_needed();
        self.shell
            .open_timecodes_from_path(path)
            .map_err(AppError::Media)?;
        self.shell.editbox.invalidate_cache();
        let tc = self.active_video_timecodes();
        let kfs = self.active_video_keyframes();
        self.refresh_markers(&kfs, &tc);
        let path_s = path.display().to_string();
        let msg = self.fmt_msg(
            "status-timecodes-loaded",
            &[("path", &path_s)],
            &format!("Loaded timecodes from {path_s}"),
        );
        self.notify_status(msg);
        Ok(())
    }

    /// Opens any supported media, auxiliary timing (`.keyframes.txt` / timecodes), or subtitle
    /// file by extension/header (drag and drop / command line).
    pub fn open_any(&mut self, path: &Path, ctx: &egui::Context) -> Result<(), AppError> {
        if is_video_path(path) {
            self.open_video(path, ctx)
        } else if is_audio_path(path) {
            self.open_audio(path, ctx)
        } else {
            match crate::classify_aux_subtitle_path(path) {
                Some(crate::AuxFileKind::Keyframes) => self.load_aux_keyframes_file(path),
                Some(crate::AuxFileKind::Timecodes) => self.load_aux_timecodes_file(path),
                None => {
                    self.open_file(path)?;
                    self.transport.invalidate();
                    Ok(())
                }
            }
        }
    }

    fn active_video_doc(&self) -> &document::DocumentController {
        if crate::second_sub_bridge::video_target_is_second(self)
            && let Some(ref sec) = self.second_sub
        {
            &sec.doc
        } else {
            &self.shell.doc
        }
    }

    /// Serialises the current script (including an un-flushed edit-box amend) for the renderer
    /// without deep-cloning `[Events]` (`D-20`).
    #[must_use]
    pub fn render_ass_text(&self) -> String {
        let using_second = crate::second_sub_bridge::video_target_is_second(self);
        let doc = self.active_video_doc();
        let script = doc.script();
        let allow_preview = self.visual_preview_allowed(using_second);
        if allow_preview && self.visual_drag.is_active() && self.visual_drag.multi_preview_rev() > 0
        {
            return serialize_ass_with_override(script, |idx, base| {
                event_text_override(doc, &self.visual_drag, using_second, idx, base)
            });
        }
        if let Some((amended_idx, effective)) = doc.amended_text_line()
            && script
                .events_section()
                .and_then(|s| s.get_event(amended_idx))
                .is_some_and(|ev| ev.text() != effective)
        {
            return serialize_ass_with_override(script, |idx, _| {
                (idx == amended_idx).then_some(effective)
            });
        }
        serialize_ass(script)
    }

    /// Serialises a minimal per-frame `.ass` snippet for `frame_cs` that preserves EVERYTHING
    /// affecting rendering — the full `[Script Info]` (`PlayResX/Y`, `LayoutResX/Y`, `WrapStyle`,
    /// `ScaledBorderAndShadow`, `YCbCr Matrix`), ALL `[V4+ Styles]`, and ALL `[Fonts]` /
    /// `[Graphics]` sections — while filtering `[Events]` to only non-comment events overlapping
    /// `frame_cs` (including any un-flushed edit-box text on the active line).
    #[must_use]
    pub fn render_ass_snippet_for_time_cs(&self, frame_cs: u32) -> String {
        let doc = self.active_video_doc();
        let script = doc.script();
        let total_events = script
            .events_section()
            .map_or(0, ass_core::EventsSection::event_count);
        if total_events <= 64 {
            return self.render_ass_text();
        }
        let mut sections = Vec::with_capacity(script.sections.len());
        for sec in &script.sections {
            match sec {
                ass_core::Section::Events(ev_sec) => {
                    let mut filtered = ass_core::EventsSection::new(ev_sec.header.clone());
                    filtered.format.clone_from(&ev_sec.format);
                    let mut indexed: Vec<(u32, u32, usize)> =
                        Vec::with_capacity(ev_sec.event_count());
                    for (idx, ev) in ev_sec.events().enumerate() {
                        if ev.kind() != ass_core::EventKind::Comment {
                            indexed.push((ev.start().as_cs(), ev.end().as_cs(), idx));
                        }
                    }
                    indexed.sort_unstable_by_key(|&(s, _, idx)| (s, idx));
                    let hi = indexed.partition_point(|&(s, _, _)| s <= frame_cs);
                    let mut hits: Vec<usize> = Vec::new();
                    let mut min_start: Option<u32> = None;
                    let mut transitive_extra = 0usize;
                    for &(s, e, ev_idx) in indexed[..hi].iter().rev() {
                        if let Some(ms) = min_start {
                            let direct = frame_cs < e;
                            if direct {
                                hits.push(ev_idx);
                                if s < ms {
                                    min_start = Some(s);
                                }
                            } else if e > ms && transitive_extra < MAX_TRANSITIVE_COLLISION_EXTRA {
                                hits.push(ev_idx);
                                transitive_extra += 1;
                                if s < ms {
                                    min_start = Some(s);
                                }
                            }
                        } else if frame_cs < e {
                            hits.push(ev_idx);
                            min_start = Some(s);
                        }
                    }
                    hits.sort_unstable();
                    for &ev_idx in &hits {
                        if let Some(ev) = ev_sec.get_event(ev_idx) {
                            if let Some(eff) = doc.effective_event_text(ev_idx)
                                && ev.text() != eff
                            {
                                let mut patched = ev.clone();
                                patched.set_text(eff.to_owned());
                                filtered.push_event(patched);
                            } else {
                                filtered.push_event(ev.clone());
                            }
                        }
                    }
                    sections.push(ass_core::Section::Events(filtered));
                }
                other => sections.push(other.clone()),
            }
        }
        let snippet = ass_core::ScriptFile {
            line_ending: script.line_ending,
            line_endings: None,
            has_bom: script.has_bom,
            trailing_newline: script.trailing_newline,
            sections,
        };
        serialize_ass(&snippet)
    }

    /// Prefetches video frames and GPU spectrum tiles for the lines adjacent to `active_idx`.
    fn prefetch_neighbors(&mut self, active_idx: usize) {
        let mut neighbor_starts_ms: [Option<(i64, i64)>; 3] = [None; 3];
        let mut n_count = 0usize;
        if let Some(ev_sec) = self.shell.doc.script().events_section() {
            let total = ev_sec.event_count();
            for cand in [
                active_idx.checked_sub(1),
                active_idx.checked_add(1),
                active_idx.checked_add(2),
            ]
            .into_iter()
            .flatten()
            {
                if cand < total
                    && let Some(ev) = ev_sec.get_event(cand)
                    && n_count < neighbor_starts_ms.len()
                {
                    neighbor_starts_ms[n_count] = Some((
                        i64::from(ev.start().as_cs()) * 10,
                        i64::from(ev.end().as_cs()) * 10,
                    ));
                    n_count += 1;
                }
            }
        }
        // Video: prefetch neighboring lines' start frames into the provider cache.
        if let Some(pb) = self.shell.playback.as_ref() {
            let tc = pb.timecodes();
            let max_f = self.video.frame_count().saturating_sub(1);
            for (s_ms, _) in neighbor_starts_ms.into_iter().flatten() {
                let f = tc.time_ms_to_frame(s_ms.max(0), TimeType::Start).min(max_f);
                self.video.prefetch_frame(f);
            }
        }
        // Audio: kick off whole-file background precompute + high-priority neighbor tile prefetch
        // when GPU tiled spectrum is active.
        if self.shell.audio.use_gpu_spectrum
            && self.shell.audio.spectrum_mode
            && let Some(audio) = self.audio.as_ref()
            && let Some(reader) = audio.tile_pcm_reader()
        {
            let sr = audio.sample_rate();
            let dur = audio.duration_ms();
            self.shell
                .audio
                .ensure_background_tile_precompute(dur, sr, &reader);
            for (s_ms, e_ms) in neighbor_starts_ms.into_iter().flatten() {
                self.shell.audio.prefetch_tiles_for_range(
                    s_ms.saturating_sub(500),
                    e_ms + 500,
                    sr,
                    &reader,
                );
            }
        }
    }

    fn apply_meta(&mut self, meta: &VideoMeta, position: Option<(i64, u32)>, refined: bool) {
        self.commit_pending_editbox_time_if_needed();
        if refined && self.shell.playback.is_some() {
            self.apply_refined_meta(meta, position);
            self.apply_auto_display_rotation(self.video.display_rotation_deg());
        } else {
            self.apply_initial_meta(meta, refined);
        }
    }

    // A cache hit can precede VideoReady, and further index refinements can arrive
    // after detection. Neither should displace a manual file or current scene cuts.
    fn timeline_keyframes(&self, provider: &[u32]) -> Vec<u32> {
        if self.shell.keyframes_path.is_some() {
            return self.shell.loaded_keyframes.clone();
        }
        let cuts = self.scene_detect.keyframes();
        if self.shell.settings.video.scene_detection
            && self.scene_detect.is_active()
            && !cuts.is_empty()
        {
            cuts.to_vec()
        } else {
            provider.to_vec()
        }
    }

    fn apply_refined_meta(&mut self, meta: &VideoMeta, position: Option<(i64, u32)>) {
        self.drop_superseded_startup_project_seek();
        let kfs = self.timeline_keyframes(&meta.keyframes);
        let Some(pb) = self.shell.playback.as_mut() else {
            return;
        };
        let effective_tc = if self.shell.timecodes_path.is_some() {
            self.shell
                .loaded_timecodes
                .clone()
                .unwrap_or_else(|| meta.timecodes.clone())
        } else {
            self.shell.loaded_timecodes = Some(meta.timecodes.clone());
            meta.timecodes.clone()
        };
        let restored = self.transport.startup_project_seek.map(|seek| {
            let frame = seek.authored_frame.min(meta.frame_count.saturating_sub(1));
            (effective_tc.frame_to_time_ms(frame, TimeType::Exact), frame)
        });
        let (pts_ms, frame) = restored
            .or(position)
            .unwrap_or_else(|| (pb.current_time_ms(), pb.current_frame()));
        self.shell.loaded_keyframes.clone_from(&kfs);
        pb.replace_timeline(effective_tc, meta.frame_count, kfs.clone(), pts_ms, frame);
        self.shell.editbox.invalidate_cache();
        let cur_frame = pb.current_frame();
        let cur_ms = pb.current_time_ms();
        self.shell.set_video_sar(meta.sar.0, meta.sar.1);
        self.shell.set_video_marker_for_current_frame(cur_ms);
        let tc = self.active_video_timecodes();
        self.refresh_markers(&kfs, &tc);
        crate::dialogs_extra_bridge::sync_video_details_from_provider(self);
        if let Some(ref mut seek) = self.transport.startup_project_seek {
            seek.applied_position = (cur_ms, cur_frame);
            // A request against the provisional timeline may have been clamped or remapped.
            self.transport.requested_frame = None;
        } else if !self.video.presented_frame_exact(cur_frame) {
            self.transport.requested_frame = None;
        }
        self.transport.last_snippet_frame_cs = None;
        self.transport.renderer_has_full_script = false;
    }

    fn apply_initial_meta(&mut self, meta: &VideoMeta, refined: bool) {
        let effective_tc = if self.shell.timecodes_path.is_some() {
            self.shell
                .loaded_timecodes
                .clone()
                .unwrap_or_else(|| meta.timecodes.clone())
        } else {
            meta.timecodes.clone()
        };
        let effective_kf = self.timeline_keyframes(&meta.keyframes);
        self.shell.attach_video(
            effective_tc.clone(),
            meta.frame_count,
            effective_kf.clone(),
            meta.width,
            meta.height,
        );
        self.shell.editbox.invalidate_cache();
        self.apply_auto_display_rotation(self.video.display_rotation_deg());
        self.transport.invalidate();
        self.shell.set_video_sar(meta.sar.0, meta.sar.1);
        let restored_track = self.transport.pending_track_restore.take();
        if let Some(restore) = restored_track {
            self.shell.video.zoom_mode = restore.zoom_mode;
            self.shell.video.zoom_tenths = restore.zoom_tenths;
            self.shell.video.display.aspect_mode = restore.aspect_mode;
            self.shell.video.display.flip_h = restore.flip_h;
            self.shell.video.display.flip_v = restore.flip_v;
            self.shell.video.display.pan.x = restore.pan_x;
            self.shell.video.display.pan.y = restore.pan_y;
            if restore.frame > 0
                && let Some(pb) = self.shell.playback.as_mut()
            {
                pb.seek_frame(restore.frame.min(meta.frame_count.saturating_sub(1)));
                let ms = pb.current_time_ms();
                self.shell.set_video_marker_for_current_frame(ms);
            }
        }
        self.refresh_markers(&effective_kf, &effective_tc);
        crate::dialogs_extra_bridge::sync_video_details_from_provider(self);
        if !refined && restored_track.is_none() {
            crate::file_menu::on_video_attached(self);
            if self.shell.settings.general.save_ui_state_in_script {
                let (pos, zoom) = self.take_pending_project_video_view();
                crate::dialogs_extra_bridge::apply_project_video_view(
                    self,
                    pos,
                    zoom,
                    meta.frame_count,
                );
            }
        }
        if self.shell.settings.video.scene_detection {
            self.maybe_start_scene_detection();
        }
    }

    pub(super) fn refresh_markers(&mut self, keyframes: &[u32], tc: &Timecodes) {
        self.shell.invalidate_timing_cache();
        let kf_ms: Vec<i64> = keyframes
            .iter()
            .map(|&f| tc.frame_to_time_ms(f, TimeType::Start))
            .collect();
        // External frame numbers survive a timecode change; their audio offsets do not.
        if self.shell.keyframes_path.is_some() {
            self.shell.audio_markers.keyframes_ms = kf_ms;
        } else {
            self.keyframe_ms = kf_ms;
        }
        self.rebuild_markers();
    }

    /// Rebuilds keyframe + line-boundary markers for the audio view.
    pub fn rebuild_markers(&mut self) {
        // External keyframes loaded via Video > Open Keyframes take precedence over video-derived
        // keyframes so `rebuild_markers` never overwrites them.
        let kf_ms = if self.shell.keyframes_path.is_some() {
            self.shell.audio_markers.keyframes_ms.clone()
        } else {
            self.keyframe_ms.clone()
        };
        let ev_count = self
            .shell
            .doc
            .script()
            .events_section()
            .map_or(0, ass_core::EventsSection::event_count);
        let mut bounds = Vec::with_capacity(ev_count.saturating_mul(2));
        for ev in self.shell.doc.script().events() {
            bounds.push(i64::from(ev.start().as_cs()) * 10);
            bounds.push(i64::from(ev.end().as_cs()) * 10);
        }
        self.shell.audio_markers = TimelineMarkerIndex::new(kf_ms, bounds);
        let tc = self.active_video_timecodes();
        let active_kfs = self.active_video_keyframes();
        self.snap_index = timing_controller::SnapIndex::build_with_timecodes(
            self.shell.doc.script(),
            &active_kfs,
            &tc,
        );
    }

    /// Scrolls the audio viewport to center `[s, e]` (or align its start with a small
    /// margin when wider than the view), preserving the current horizontal zoom level.
    pub(crate) fn center_audio_viewport_on_range(&mut self, s: i64, e: i64) {
        let vp = &mut self.shell.audio.viewport;
        let width_ms = f64::from(vp.width_px) * vp.ms_per_px;
        let line_ms = (e - s).max(0) as f64;
        let target_scroll = if line_ms <= width_ms {
            let centre = (s + e) as f64 / 2.0;
            (centre - width_ms / 2.0).max(0.0)
        } else {
            let margin_ms = (width_ms * 0.05).min(500.0);
            (s as f64 - margin_ms).max(0.0)
        };
        vp.scroll_ms = target_scroll;
        vp.target_scroll_ms = target_scroll;
    }

    /// Re-syncs audio selection, pre-warm decode request, and viewport scroll to the active
    /// subtitle line after attaching audio.
    pub(crate) fn sync_audio_selection_after_attach(&mut self) {
        self.transport.last_active_line = None;
        self.transport.last_active_line_id = None;
        self.sync_audio_selection_from_active_line();
        if self.shell.audio.auto_scroll {
            let sel = self.shell.audio.active_selection;
            self.center_audio_viewport_on_range(sel.start_ms, sel.end_ms);
        }
    }

    fn handle_audio_ready(&mut self, duration_ms: i64) {
        if self
            .audio
            .as_deref()
            .is_some_and(crate::media::AudioProvider::is_decoding)
        {
            if let Some(ratio) = self
                .audio
                .as_deref()
                .and_then(crate::media::AudioProvider::decoding_progress)
            {
                self.shell.audio_indexing_ratio = Some(ratio);
                self.shell.audio_indexing_progress =
                    Some(format!("Decoding audio {:.0}%", ratio * 100.0));
            } else {
                let cur = self.shell.audio_indexing_ratio.unwrap_or(0.01);
                self.shell.audio_indexing_ratio = Some(cur);
                if self.shell.audio_indexing_progress.is_none() {
                    self.shell.audio_indexing_progress =
                        Some(format!("Decoding audio {:.0}%", cur * 100.0));
                }
            }
        } else {
            self.shell.audio_indexing_progress = None;
            self.shell.audio_indexing_ratio = None;
        }
        let markers = std::mem::take(&mut self.shell.audio_markers);
        self.attach_audio_preserving_view_prefs(duration_ms, markers);
        self.rebuild_markers();
        if self.transport.pending_audio.is_none() {
            self.sync_audio_selection_after_attach();
        }
        if let Some(range) = self.transport.pending_audio.take() {
            let start = self
                .shell
                .playback
                .as_ref()
                .filter(|pb| pb.is_playing())
                .map_or(
                    range.start_ms,
                    playback::PlaybackController::current_time_ms,
                );
            let end = if range.end_ms <= range.start_ms {
                duration_ms
            } else {
                range.end_ms
            };
            if start < end {
                self.start_audio(start, end);
            }
        }
        self.notify_log_only(format!("Audio ready ({} s)", duration_ms / 1_000));
    }

    fn handle_video_refined(
        &mut self,
        meta: &VideoMeta,
        position: Option<(i64, u32)>,
        verified: bool,
    ) {
        let current_map = self.video.time_map().cloned().unwrap_or_else(|| {
            keyframes::FrameTimeMap::from_timecodes(
                &meta.timecodes,
                meta.frame_count,
                &meta.keyframes,
            )
        });
        let resolved_pos = if verified {
            self.shell.video_indexing_progress = None;
            self.shell.video_indexing_ratio = None;
            let mapped_pos = position.or_else(|| {
                self.shell.playback.as_ref().map(|pb| {
                    let current_ms = pb.current_time_ms();
                    let playhead_ns = current_ms.saturating_mul(1_000_000);
                    let frame = keyframes::remap_playhead_by_pts(
                        playhead_ns,
                        &current_map,
                        &meta.timecodes,
                    );
                    let new_ms = if pb.is_playing() {
                        current_ms
                    } else {
                        meta.timecodes.frame_to_time_ms(frame, TimeType::Exact)
                    };
                    (new_ms, frame)
                })
            });
            if let Some((stage1_map, stage1_tc)) = self.stage1_timeline.take()
                && let Some(proposal) = crate::reconcile::plan_reconciliation(
                    &self.stage1_tracker,
                    &stage1_map,
                    &stage1_tc,
                    &current_map,
                    &meta.timecodes,
                    self.shell.doc.script(),
                )
            {
                self.pending_reconcile = Some(proposal);
            }
            self.stage1_tracker.clear();
            mapped_pos
        } else {
            self.stage1_timeline = Some((current_map, meta.timecodes.clone()));
            self.stage1_tracker.begin_stage1();
            position
        };
        self.apply_meta(meta, resolved_pos, true);
    }

    fn handle_video_ready_event(&mut self, meta: &VideoMeta) {
        // Keep video_indexing_progress if exact background indexing is still in progress;
        // only clear if no percentage was reported yet.
        self.shell.video_indexing_progress = None;
        self.shell.video_indexing_ratio = None;
        let was_track_switch = self.transport.pending_track_restore.is_some();
        self.apply_meta(meta, None, false);
        if was_track_switch
            && let Some(active_idx) = self.shell.active_video_track
            && let Some((_, label)) = self
                .shell
                .video_tracks
                .iter()
                .find(|(idx, _)| *idx == active_idx)
        {
            self.notify_status(format!(
                "Switched video track to {label} ({}x{}, {} frames)",
                meta.width, meta.height, meta.frame_count
            ));
        } else {
            self.notify_log_only(format!(
                "Video ready: {}x{}, {} frames",
                meta.width, meta.height, meta.frame_count
            ));
            if let Some(name) = self
                .video_path
                .as_deref()
                .and_then(Path::file_name)
                .and_then(std::ffi::OsStr::to_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
            {
                let msg = self.fmt_msg(
                    "status-video-opened",
                    &[("name", &name)],
                    &format!("Opened video: {name}"),
                );
                self.shell.status_message = msg;
            }
        }
    }

    fn parse_indexing_ratio(s: &str) -> Option<f32> {
        let pct_idx = s.find('%')?;
        let prefix = s.get(..pct_idx)?;
        let bytes = prefix.as_bytes();
        let mut start = bytes.len();
        let mut seen_dot = false;
        while start > 0 {
            let b = bytes[start - 1];
            if b.is_ascii_digit() {
                start -= 1;
            } else if b == b'.' && !seen_dot {
                seen_dot = true;
                start -= 1;
            } else {
                break;
            }
        }
        let num_str = prefix.get(start..)?;
        let pct = num_str.parse::<f32>().ok()?;
        pct.is_finite().then_some((pct / 100.0).clamp(0.0, 1.0))
    }

    fn handle_media_status_message(&mut self, s: String) {
        let lower = s.to_ascii_lowercase();
        let is_progress = lower.contains('%')
            || lower.contains("indexing")
            || lower.contains("pre-indexing")
            || lower.contains("decoding");
        let is_media_chatter = is_progress
            || lower.contains("audio")
            || lower.contains("video")
            || lower.contains("opened")
            || lower.contains("ready")
            || lower.contains("cancelled");
        if is_progress {
            let ratio = Self::parse_indexing_ratio(&s);
            if lower.contains("audio") || lower.contains("decod") {
                self.shell.audio_indexing_progress = Some(s.clone());
                self.shell.audio_indexing_ratio =
                    ratio.or(self.shell.audio_indexing_ratio).or(Some(0.0));
            } else {
                self.shell.video_indexing_progress = Some(s.clone());
                self.shell.video_indexing_ratio =
                    ratio.or(self.shell.video_indexing_ratio).or(Some(0.0));
            }
        } else if lower.contains("audio") {
            let still_decoding = self
                .audio
                .as_deref()
                .is_some_and(crate::media::AudioProvider::is_decoding);
            if !still_decoding || lower.contains("decoded") || lower.contains("no audio") {
                self.shell.audio_indexing_progress = None;
                self.shell.audio_indexing_ratio = None;
            }
            self.sync_live_audio_duration();
        } else if lower.contains("video")
            || lower.contains("opened")
            || lower.contains("ready")
            || lower.contains("cancelled")
        {
            self.shell.video_indexing_progress = None;
            self.shell.video_indexing_ratio = None;
        }
        if is_media_chatter {
            self.notify_log_only(s);
        } else {
            self.notify_status(s);
        }
    }

    fn clear_video_indexing(&mut self) {
        self.shell.video_indexing_progress = None;
        self.shell.video_indexing_ratio = None;
    }

    fn handle_audio_tracks_event(
        &mut self,
        entries: &[crate::media::AudioTrackEntry],
        active_stream_index: Option<i32>,
    ) {
        let prompt = self.transport.pending_video_audio_track_prompt;
        self.transport.pending_video_audio_track_prompt = false;
        let resolved_active = active_stream_index.or_else(|| {
            entries
                .iter()
                .find(|e| e.is_default)
                .or_else(|| entries.first())
                .map(|e| e.stream_index)
        });
        self.shell.audio_tracks = entries
            .iter()
            .map(|entry| (entry.stream_index, entry.label.clone()))
            .collect();
        self.shell.active_audio_track = resolved_active;
        if prompt && entries.len() >= 2 {
            self.open_choose_audio_track_modal(entries, resolved_active);
        }
    }

    /// Processes a media event delivered by a background video/audio provider.
    pub fn handle_media_event(&mut self, ev: MediaEvent) {
        let inferred_audio_err = matches!(ev, MediaEvent::Error(_))
            && self.audio.is_some()
            && !self.shell.has_loaded_audio()
            && self.audio.as_deref().is_some_and(|a| a.duration_ms() == 0)
            && self.shell.video_indexing_progress.is_none();
        self.handle_media_event_from(ev, inferred_audio_err);
    }

    fn handle_media_event_from(&mut self, ev: MediaEvent, from_audio: bool) {
        match ev {
            MediaEvent::VideoReady(meta) => self.handle_video_ready_event(&meta),

            MediaEvent::VideoRefined {
                meta,
                position,
                verified,
            } => self.handle_video_refined(&meta, position, verified),
            MediaEvent::VideoVerified => {
                self.clear_video_indexing();
                self.stage1_timeline = None;
                self.stage1_tracker.clear();
            }
            MediaEvent::VideoVerificationFailed(reason) => {
                self.clear_video_indexing();
                let mut message = String::new();
                if self.shell.catalog.format_into(
                    "status-video-verification-failed",
                    &[("reason", &reason)],
                    &mut message,
                ) {
                    self.notify_error(message);
                } else {
                    self.notify_error(reason);
                }
            }
            MediaEvent::VideoFrameNumbersChanged => {
                self.notify_status(
                    self.shell
                        .catalog
                        .get("status-video-frame-numbers-changed")
                        .unwrap_or("status-video-frame-numbers-changed"),
                );
            }
            MediaEvent::VideoTracks {
                entries,
                active_stream_index,
            } => {
                let default_idx = entries
                    .iter()
                    .find(|entry| entry.is_default)
                    .or_else(|| entries.first())
                    .map(|entry| entry.stream_index);
                self.shell.video_tracks = entries
                    .into_iter()
                    .map(|entry| (entry.stream_index, entry.label))
                    .collect();
                self.shell.active_video_track = active_stream_index.or(default_idx);
            }
            MediaEvent::VideoDisplayRotation(deg) => {
                self.apply_auto_display_rotation(deg);
            }
            MediaEvent::AudioReady { duration_ms } => self.handle_audio_ready(duration_ms),
            MediaEvent::AudioTracks {
                entries,
                active_stream_index,
            } => self.handle_audio_tracks_event(&entries, active_stream_index),
            MediaEvent::AudioDataChanged { start_ms, end_ms } => {
                self.handle_audio_data_changed_event(start_ms, end_ms);
            }
            MediaEvent::HardwareFallback(reason) => {
                let mut message = String::new();
                if self.shell.catalog.format_into(
                    "status-video-hardware-fallback",
                    &[("reason", &reason)],
                    &mut message,
                ) {
                    self.notify_status(message);
                } else {
                    self.notify_status(reason);
                }
            }
            MediaEvent::Status(s) => self.handle_media_status_message(s),
            MediaEvent::Error(e) => {
                self.clear_video_indexing();
                self.shell.audio_indexing_progress = None;
                self.shell.audio_indexing_ratio = None;
                self.shell.indexing_progress = None;
                if from_audio
                    && (!self.shell.has_loaded_audio()
                        || self.audio.as_deref().is_some_and(|a| a.duration_ms() == 0))
                {
                    self.close_audio();
                }
                if self.notice.as_deref() != Some(e.as_str()) {
                    self.notify_error(e);
                }
            }
        }
    }

    fn handle_audio_data_changed_event(&mut self, start_ms: i64, end_ms: i64) {
        let _trace = perf_metrics::frame_trace::span("ui.audio_invalidate");
        self.shell.audio.invalidate_decoded_range(start_ms, end_ms);
        self.sync_live_audio_duration();
        if self
            .audio
            .as_deref()
            .is_some_and(crate::media::AudioProvider::is_decoding)
        {
            let ratio = self
                .audio
                .as_deref()
                .and_then(crate::media::AudioProvider::decoding_progress)
                .unwrap_or_else(|| {
                    let dur = self
                        .audio
                        .as_deref()
                        .map_or(0, crate::media::AudioProvider::duration_ms)
                        .max(end_ms)
                        .max(1);
                    #[allow(clippy::cast_precision_loss)]
                    ((end_ms.max(0) as f32) / (dur as f32)).clamp(0.01, 0.99)
                });
            self.shell.audio_indexing_ratio = Some(ratio);
            self.shell.audio_indexing_progress =
                Some(format!("Decoding audio {:.0}%", ratio * 100.0));
        }
    }

    /// Per-frame work before the UI is laid out: drain provider events and feed the audio master
    /// clock into the playback controller.
    pub fn media_pre_show(&mut self, clock: &dyn Clock) {
        self.drop_superseded_startup_project_seek();
        // Only retire against a frame presented before this batch. Packet/ExactReady can be
        // in the same poll as a Frame event and describe an older worker position.
        if self.transport.startup_project_seek.is_some_and(|seek| {
            let frame = seek.authored_frame;
            seek.applied_position.1 == frame
                && self.transport.requested_frame == Some(frame)
                && self.video.presented_frame() == Some(frame)
                && self.video.presented_frame_exact(frame)
        }) {
            self.transport.clear_startup_project_seek();
        }
        let mut events = Vec::new();
        self.video.poll(&mut events);
        let audio_start = events.len();
        if let Some(a) = self.audio.as_mut() {
            a.poll(&mut events);
        }
        let mut last_err: Option<String> = None;
        for (idx, ev) in events.into_iter().enumerate() {
            let from_audio = idx >= audio_start;
            if let MediaEvent::Error(ref msg) = ev {
                if last_err.as_deref() == Some(msg.as_str()) {
                    continue;
                }
                last_err = Some(msg.clone());
            }
            self.handle_media_event_from(ev, from_audio);
        }

        self.poll_scene_detection();
        crate::tools_host::poll_background_frame_check(self);
        crate::tools_host::poll_background_update_check(self);
        crate::tools_host::poll_wav_export(self);
        crate::file_menu::poll_fonts_collector(self);
        crate::mkv_host::poll_mkv_jobs(self);
        if let Err(err) = crate::automation_bridge::poll_running_macro(self) {
            self.notify_error(err.to_string());
        }
        if let Err(err) = self.poll_kara_templater_job() {
            self.notify_error(err.to_string());
        }
        self.poll_new_window_launchers();
        self.poll_vad_scan_rx();
        self.shell.file_menu.video_path_loaded = self.video_path.is_some();
        self.shell.video.frame_accuracy = if self
            .shell
            .playback
            .as_ref()
            .is_some_and(|pb| !self.video.presented_frame_exact(pb.current_frame()))
        {
            ui_video::FrameAccuracy::Approximate
        } else {
            ui_video::FrameAccuracy::Exact
        };
        self.vad_cache.poll();
        if self.audio_path.is_some()
            && self.shell.settings.audio.smart_timing
            && self.vad_cache.active_key().is_none()
        {
            self.maybe_kickoff_vad_for_audio();
        }
        self.sync_active_line_play_end(clock);
        if self.transport.audio_running
            && let Some(pos) = self.audio.as_ref().and_then(|a| a.position_ms())
            && let Some(pb) = self.shell.playback.as_mut()
            && pb.is_playing()
        {
            pb.update_audio_clock(pos, clock.now_ns());
        }
        let _ = self.composite_dummy_video_if_needed();
    }

    fn arm_active_line_play(
        &mut self,
        line_index: usize,
        stable_id: u64,
        start_ms: i64,
        end_ms: i64,
    ) {
        self.transport.active_line_play = Some(ActiveLinePlayback {
            line_index,
            stable_id,
            start_ms: start_ms.max(0),
            end_ms: end_ms.max(0),
        });
    }

    /// Synchronizes an active `Play current line` range end with the tracked subtitle line's
    /// latest timing (extending seamlessly or stopping cleanly if shortened behind the playhead).
    pub fn sync_active_line_play_end(&mut self, clock: &dyn Clock) {
        let Some(active) = self.transport.active_line_play else {
            return;
        };
        let pb_playing = self
            .shell
            .playback
            .as_ref()
            .is_some_and(playback::PlaybackController::is_playing);
        let audio_live = self
            .audio
            .as_ref()
            .is_some_and(|a| a.position_ms().is_some() || a.play_pending());
        let audio_active =
            self.transport.audio_running && (audio_live || self.transport.pending_audio.is_some());
        if !pb_playing && !audio_active && self.transport.pending_audio.is_none() {
            self.transport.active_line_play = None;
            return;
        }
        let Some((cur_idx, cur_sid, new_start_ms, new_end_ms)) = self.active_event_times() else {
            self.transport.active_line_play = None;
            return;
        };
        if cur_idx != active.line_index || cur_sid != active.stable_id {
            self.transport.active_line_play = None;
            return;
        }
        if new_end_ms == active.end_ms && new_start_ms == active.start_ms {
            return;
        }
        if new_end_ms <= new_start_ms {
            self.stop_playback();
            return;
        }
        let cur_ms = self
            .audio
            .as_ref()
            .and_then(|a| a.position_ms())
            .or_else(|| {
                self.shell
                    .playback
                    .as_ref()
                    .filter(|pb| pb.is_playing())
                    .map(playback::PlaybackController::current_time_ms)
            });
        if let Some(pos_ms) = cur_ms
            && pos_ms >= new_end_ms
        {
            self.stop_playback();
            return;
        }
        if let Some(ref mut lp) = self.transport.active_line_play {
            lp.start_ms = new_start_ms;
            lp.end_ms = new_end_ms;
        }
        if let Some(pb) = self.shell.playback.as_mut()
            && pb.is_playing()
        {
            pb.set_range_end_ms(new_end_ms, clock);
            if !pb.is_playing() {
                self.stop_playback();
                return;
            }
        }
        if self.transport.audio_running
            && audio_live
            && let Some(a) = self.audio.as_mut()
        {
            a.set_end_ms(new_end_ms);
        }
        if let Some(ref mut pending) = self.transport.pending_audio {
            pending.end_ms = new_end_ms;
        }
        if self.transport.audio_running && audio_live {
            self.transport.audio_only_end_ms = Some(new_end_ms);
        }
        if self.transport.play_range_end_ms.is_some() {
            self.transport.play_range_end_ms = Some(new_end_ms);
        }
    }

    fn active_event_times(&self) -> Option<(usize, u64, i64, i64)> {
        let idx = self.shell.doc.active_line()?;
        let ev = self.shell.doc.script().events_section()?.get_event(idx)?;
        Some((
            idx,
            ev.stable_id(),
            i64::from(ev.start().as_cs()) * 10,
            i64::from(ev.end().as_cs()) * 10,
        ))
    }

    pub(crate) fn range_for(&self, kind: PlayRangeKind) -> Option<TimeRangeMs> {
        if kind == PlayRangeKind::Selection
            && self.shell.audio.karaoke_mode
            && let Some(ref k) = self.shell.karaoke
            && let Some((s, e)) = k.play_syllable_range(k.active_syllable())
        {
            return Some(TimeRangeMs {
                start_ms: s,
                end_ms: e,
            });
        }
        let idx = self.shell.doc.active_line()?;
        let ev = self.shell.doc.script().events_section()?.get_event(idx)?;
        let sel = self.shell.audio.active_selection;
        let audio_dur = self.audio.as_ref().map_or(0, |a| {
            if a.is_decoding() {
                i64::MAX / 4
            } else {
                a.duration_ms()
            }
        });
        let mut ctl = DialogueTimingController::new(TimingControllerConfig::default(), audio_dur);
        let mut shown = ev.clone();
        shown.set_start(AssTime::from_ms_rounded(
            u64::try_from(sel.start_ms.max(0)).unwrap_or(0),
        ));
        shown.set_end(AssTime::from_ms_rounded(
            u64::try_from(sel.end_ms.max(0)).unwrap_or(0),
        ));
        ctl.select_line(idx, &shown);
        let mut r = ctl.play_range(kind);
        if kind == PlayRangeKind::CurrentLine {
            r = TimeRangeMs {
                start_ms: i64::from(ev.start().as_cs()) * 10,
                end_ms: i64::from(ev.end().as_cs()) * 10,
            };
        }
        Some(r)
    }

    /// Starts audible playback of `[start_ms, end_ms]` and (when a video is attached) moves the
    /// playback controller to the same range so picture and sound run together.
    pub fn play_range(&mut self, start_ms: i64, end_ms: i64, clock: &dyn Clock) {
        self.transport.active_line_play = None;
        self.shell.audio.user_scrolled_during_playback = false;
        let start_ms = start_ms.max(0);
        let end_ms = end_ms.max(start_ms.saturating_add(1));
        if let Some(pb) = self.shell.playback.as_mut() {
            pb.play_range(start_ms, end_ms, false, clock);
        }
        self.transport.play_range_end_ms = Some(end_ms);
        // Push the full script BEFORE seeking/presenting `start_frame` so the renderer never
        // paints the first playback frame with an outdated paused snippet.
        self.push_playback_subtitles_if_needed();
        // Aegisub 3.5.1 (Item 12): seek and present the exact start frame BEFORE starting
        // audio/video playback so lines starting on a keyframe/scene-change never flash the old scene.
        if let Some(pb) = self.shell.playback.as_ref() {
            let start_frame = pb
                .current_frame()
                .min(self.video.frame_count().saturating_sub(1));
            self.video.seek_and_present_frame(start_frame);
            self.transport.requested_frame = Some(start_frame);
        }
        self.start_audio(start_ms, end_ms);
    }

    fn start_audio(&mut self, start_ms: i64, end_ms: i64) {
        if let Some(a) = self.audio.as_mut() {
            if a.duration_ms() == 0 {
                self.transport.pending_audio = Some(TimeRangeMs { start_ms, end_ms });
                return;
            }
            a.play(start_ms, end_ms);
            self.transport.audio_running = true;
            self.transport.audio_only_end_ms = Some(end_ms);
        } else {
            let msg = self
                .shell
                .catalog
                .get("status-no-audio-video-only")
                .unwrap_or("No audio is loaded; playing video only")
                .to_owned();
            self.notify_status(msg);
        }
    }

    /// Stops audio and video playback.
    pub fn stop_playback(&mut self) {
        if let Some(a) = self.audio.as_mut() {
            a.stop();
        }
        self.transport.audio_running = false;
        self.transport.pending_audio = None;
        self.transport.audio_only_end_ms = None;
        self.transport.active_line_play = None;
        self.transport.play_range_end_ms = None;
        self.transport.seek_drag_line_play = None;
        self.transport.seek_drag_range_end_ms = None;
        self.transport.seek_drag_resume = false;
        if let Some(pb) = self.shell.playback.as_mut() {
            pb.pause();
        }
        self.shell.audio.play_cursor_ms = None;
    }

    fn handle_seek_drag_action(&mut self, act: VideoPanelAction, clock: &dyn Clock) {
        match act {
            VideoPanelAction::SeekDragStart => {
                let pb_playing = self
                    .shell
                    .playback
                    .as_ref()
                    .is_some_and(playback::PlaybackController::is_playing);
                self.transport.seek_drag_resume =
                    self.transport.was_playing || self.transport.audio_running || pb_playing;
                self.transport.seek_drag_line_play = self.transport.active_line_play;
                self.transport.seek_drag_range_end_ms = self.transport.play_range_end_ms;
                if let Some(pb) = self.shell.playback.as_mut() {
                    pb.pause();
                }
                self.stop_audio_only();
            }
            VideoPanelAction::SeekDrag(target_frame) => {
                if let Some(pb) = self.shell.playback.as_mut() {
                    pb.pause();
                }
                self.stop_audio_only();
                if let Ok(f) = u32::try_from(target_frame)
                    && let Some(pb) = self.shell.playback.as_mut()
                {
                    pb.scrub_to_frame_paused(f);
                    let _ = pb.commit_scrub(clock);
                }
            }
            VideoPanelAction::SeekDragEnd(target_frame) => {
                let resume = std::mem::take(&mut self.transport.seek_drag_resume);
                let saved_line_play = self.transport.seek_drag_line_play.take();
                let saved_range_end = self.transport.seek_drag_range_end_ms.take();
                let target_f = u32::try_from(target_frame.max(0)).unwrap_or(0);
                if let Some(pb) = self.shell.playback.as_mut() {
                    pb.scrub_to_frame(target_f);
                    let _ = pb.commit_scrub(clock);
                }
                if resume {
                    let t = self
                        .shell
                        .playback
                        .as_ref()
                        .map_or(0, playback::PlaybackController::current_time_ms);
                    if let Some(range_end) = saved_range_end.filter(|&e| t < e) {
                        if let Some(pb) = self.shell.playback.as_mut() {
                            pb.play_range(t, range_end, false, clock);
                        }
                        self.transport.play_range_end_ms = Some(range_end);
                        self.transport.active_line_play =
                            saved_line_play.filter(|lp| t < lp.end_ms);
                        self.push_playback_subtitles_if_needed();
                        self.start_audio(t, range_end);
                    } else {
                        let end = self.audio.as_ref().map_or(i64::MAX / 4, |a| {
                            if a.is_decoding() {
                                i64::MAX / 4
                            } else {
                                a.duration_ms()
                            }
                        });
                        if let Some(pb) = self.shell.playback.as_mut() {
                            pb.play(clock);
                        }
                        self.transport.play_range_end_ms = None;
                        self.transport.active_line_play = None;
                        self.start_audio(t, end);
                    }
                } else {
                    self.transport.play_range_end_ms = None;
                    self.stop_audio_only();
                }
            }
            _ => {}
        }
    }

    #[allow(clippy::too_many_lines)]
    fn handle_video_action(&mut self, act: VideoPanelAction, clock: &dyn Clock) {
        match act {
            VideoPanelAction::PlayToggle => {
                let playing = self
                    .shell
                    .playback
                    .as_ref()
                    .is_some_and(playback::PlaybackController::is_playing);
                if playing {
                    let t = self
                        .shell
                        .playback
                        .as_ref()
                        .map_or(0, playback::PlaybackController::current_time_ms);
                    let end = self.audio.as_ref().map_or(i64::MAX / 4, |a| {
                        if a.is_decoding() {
                            i64::MAX / 4
                        } else {
                            a.duration_ms()
                        }
                    });
                    self.transport.active_line_play = None;
                    self.transport.play_range_end_ms = None;
                    self.start_audio(t, end);
                } else {
                    self.transport.play_range_end_ms = None;
                    self.stop_audio_only();
                }
            }
            VideoPanelAction::PlayLine => {
                if let Some((idx, sid, s, e)) = self.active_event_times() {
                    self.play_range(s, e, clock);
                    self.arm_active_line_play(idx, sid, s, e);
                }
            }
            VideoPanelAction::Stop => {
                self.transport.seek_drag_resume = false;
                self.transport.play_range_end_ms = None;
                self.transport.seek_drag_line_play = None;
                self.transport.seek_drag_range_end_ms = None;
                self.stop_audio_only();
            }
            VideoPanelAction::StepFrame(_) => {
                self.transport.seek_drag_resume = false;
                self.transport.play_range_end_ms = None;
                self.transport.seek_drag_line_play = None;
                self.transport.seek_drag_range_end_ms = None;
                let stepped = self
                    .shell
                    .playback
                    .as_ref()
                    .map(|pb| (pb.current_frame(), pb.current_time_ms()));
                self.handle_audio_after_video_step(stepped);
            }
            VideoPanelAction::WheelStep(_) => {
                self.transport.seek_drag_resume = false;
                self.transport.play_range_end_ms = None;
                self.transport.seek_drag_line_play = None;
                self.transport.seek_drag_range_end_ms = None;
                let stepped = self.shell.playback.as_mut().map(|pb| {
                    pb.pause();
                    (pb.current_frame(), pb.current_time_ms())
                });
                self.handle_audio_after_video_step(stepped);
            }
            VideoPanelAction::SeekDragStart
            | VideoPanelAction::SeekDrag(_)
            | VideoPanelAction::SeekDragEnd(_) => self.handle_seek_drag_action(act, clock),
            VideoPanelAction::SeekFrame(_) | VideoPanelAction::SeekKeyframe(_) => {
                let playing = self
                    .shell
                    .playback
                    .as_ref()
                    .is_some_and(playback::PlaybackController::is_playing);
                if playing {
                    let t = self
                        .shell
                        .playback
                        .as_ref()
                        .map_or(0, playback::PlaybackController::current_time_ms);
                    if let Some(range_end) = self.transport.play_range_end_ms.filter(|&e| t < e) {
                        if let Some(pb) = self.shell.playback.as_mut() {
                            pb.play_range(t, range_end, false, clock);
                        }
                        self.transport.active_line_play =
                            self.transport.active_line_play.filter(|lp| t < lp.end_ms);
                        self.push_playback_subtitles_if_needed();
                        self.start_audio(t, range_end);
                    } else {
                        let end = self.audio.as_ref().map_or(i64::MAX / 4, |a| {
                            if a.is_decoding() {
                                i64::MAX / 4
                            } else {
                                a.duration_ms()
                            }
                        });
                        self.transport.play_range_end_ms = None;
                        self.transport.active_line_play = None;
                        self.start_audio(t, end);
                    }
                }
            }
            VideoPanelAction::SetPlaybackSpeed(speed) => {
                let snapped = settings::snap_playback_speed(speed);
                self.shell.settings.playback_speed = snapped;
                self.shell.video.playback_speed = snapped;
                if let Some(pb) = self.shell.playback.as_mut() {
                    pb.set_speed_at(snapped, clock);
                }
                let speed_str = format!("{snapped:.2}");
                let trimmed = speed_str.trim_end_matches('0').trim_end_matches('.');
                let mut msg = String::new();
                if !self.shell.catalog.format_into(
                    "status-playback-speed",
                    &[("speed", trimmed)],
                    &mut msg,
                ) {
                    msg = format!("Playback speed: {trimmed}x");
                }
                self.shell.status_message = msg;
            }
            VideoPanelAction::VisualOverlayEdited
            | VideoPanelAction::ShowVisualHelp
            | VideoPanelAction::SetSecondSubVideo(_)
            | VideoPanelAction::SignTrackerQuadEdited => {}
        }
    }

    pub(crate) fn stop_audio_only(&mut self) {
        self.transport.pending_audio = None;
        self.transport.audio_only_end_ms = None;
        self.transport.active_line_play = None;
        if let Some(a) = self.audio.as_mut() {
            a.stop();
        }
        self.transport.audio_running = false;
        self.shell.audio.play_cursor_ms = None;
    }

    /// Selects row `idx` (ignored when out of range) in both the document and the grid model.
    pub fn select_line(&mut self, idx: usize) {
        let count = self.shell.grid.model.row_count();
        if idx < count {
            self.shell.doc.set_selection(Some(idx), &[idx]);
            self.shell.grid.model.set_selection(Some(idx), &[idx]);
            self.shell.grid.scroll_to_active();
            if let Some(ref mut sec) = self.second_sub {
                self.shell.sync_second_sub_edit_target_for_main(sec);
            }
        }
    }

    /// Called right after a saved project video position was applied: when the active line has not
    /// been synced to the transport yet, the next sync must not seek the video away from that position.
    pub(crate) fn arm_keep_restored_video_pos(&mut self, authored_frame: u32) {
        self.transport.startup_project_seek = self
            .shell
            .playback
            .as_ref()
            .filter(|pb| !pb.is_playing())
            .map(|pb| StartupProjectSeek {
                authored_frame,
                applied_position: (pb.current_time_ms(), pb.current_frame()),
            });
        let active_idx = self.shell.doc.active_line();
        let active_sid = active_idx.and_then(|idx| {
            self.shell
                .doc
                .script()
                .events_section()
                .and_then(|s| s.get_event(idx))
                .map(ass_core::AssEvent::stable_id)
        });
        self.transport.keep_restored_video_pos = active_idx != self.transport.last_active_line
            || active_sid != self.transport.last_active_line_id;
    }

    fn drop_superseded_startup_project_seek(&mut self) {
        if self.transport.startup_project_seek.is_some_and(|seek| {
            !self.shell.playback.as_ref().is_some_and(|pb| {
                !pb.is_playing()
                    && (pb.current_time_ms(), pb.current_frame()) == seek.applied_position
            })
        }) {
            self.transport.clear_startup_project_seek();
        }
    }

    /// Synchronizes both `transport.last_active_line` and `transport.last_active_line_id` so
    /// programmatic selection updates (`JumpTo`, `QuickTiming`) don't trigger a redundant auto-seek.
    pub(crate) fn sync_transport_active_line_marker(&mut self, row: Option<usize>) {
        self.transport.last_active_line = row;
        self.transport.last_active_line_id = row.and_then(|idx| {
            self.shell
                .doc
                .script()
                .events_section()
                .and_then(|s| s.get_event(idx))
                .map(ass_core::AssEvent::stable_id)
        });
    }

    fn apply_audio_lead(&mut self, action: AudioPanelAction) -> Result<(), AppError> {
        if self.shell.apply_audio_lead(action) && self.shell.audio.auto_commit {
            self.execute_command("audio/commit/stay")?;
        }
        Ok(())
    }

    // One dispatch match over every audio-panel action; splitting it would scatter the routing.
    #[allow(clippy::too_many_lines)]
    fn handle_audio_action(&mut self, act: AudioPanelAction, clock: &dyn Clock) {
        match act {
            AudioPanelAction::Play(kind) => {
                if let Some(r) = self.range_for(kind) {
                    self.play_range(r.start_ms, r.end_ms, clock);
                    if kind == PlayRangeKind::CurrentLine
                        && let Some((idx, sid, s, e)) = self.active_event_times()
                    {
                        self.arm_active_line_play(idx, sid, s, e);
                    }
                }
            }
            AudioPanelAction::PlayToEnd => {
                if let Some(r) = self.range_for(PlayRangeKind::ToEnd) {
                    self.play_range(r.start_ms, r.end_ms, clock);
                    self.transport.play_range_end_ms = None;
                }
            }
            AudioPanelAction::Stop => self.stop_playback(),
            AudioPanelAction::Commit => {
                if let Err(e) = self.execute_command("audio/commit/stay") {
                    self.notify_error(format!("Commit failed: {e}"));
                } else {
                    self.sync_active_line_play_end(clock);
                }
            }
            AudioPanelAction::CommitAndNext => {
                if let Err(e) = self.execute_command("audio/commit/next") {
                    self.notify_error(format!("Commit failed: {e}"));
                }
            }
            AudioPanelAction::PrevLine => {
                let cur = self.shell.doc.active_line().unwrap_or(0);
                if let Some(prev_idx) = self.shell.grid.model.prev_visible_row(cur) {
                    self.select_line(prev_idx);
                }
            }
            AudioPanelAction::NextLine => {
                let cur = self.shell.doc.active_line().unwrap_or(0);
                if let Some(next_idx) = self.shell.grid.model.next_visible_row(cur) {
                    self.select_line(next_idx);
                }
            }
            AudioPanelAction::TransportCommand(cmd) => {
                if let Err(e) = self.execute_transport_command(cmd, clock) {
                    self.notify_error(format!("Audio command failed: {e}"));
                }
            }
            AudioPanelAction::AddLeadIn | AudioPanelAction::AddLeadOut => {
                if let Err(e) = self.apply_audio_lead(act) {
                    self.notify_error(format!("Audio lead failed: {e}"));
                }
            }
            AudioPanelAction::OpenTimingOptions => {
                self.shell.prefs_dialog.active_page = ui_preferences::PrefsPage::Audio;
                self.shell.dialogs.open = Some(ui_dialogs::ActiveDialog::Preferences);
            }
            AudioPanelAction::GoToSelection => {
                if let Err(e) = self.execute_command("audio/go_to") {
                    self.notify_error(format!("Go to selection failed: {e}"));
                }
            }
            AudioPanelAction::OpenEqualizer => {
                if let Err(e) = self.execute_command("audio/equalizer") {
                    self.notify_error(format!("Audio equalizer failed: {e}"));
                }
            }
            AudioPanelAction::SelectionChanged(_) => {
                if self.shell.audio.auto_commit
                    && self.shell.audio.dragging.is_none()
                    && let Err(e) = self.execute_command("audio/commit/stay")
                {
                    self.notify_error(format!("Commit failed: {e}"));
                }
            }
            AudioPanelAction::PlayRange(r) => {
                self.play_range(r.start_ms, r.end_ms, clock);
            }
            AudioPanelAction::KaraokeCancel => {
                if let Some(idx) = self.shell.doc.active_line()
                    && let Some(ev) = self
                        .shell
                        .doc
                        .script()
                        .events_section()
                        .and_then(|s| s.get_event(idx))
                {
                    let eff_txt = self
                        .shell
                        .doc
                        .effective_event_text(idx)
                        .unwrap_or_else(|| ev.text());
                    self.shell.karaoke = Some(
                        ui_audio::KaraokeTimingController::from_event_with_text(idx, ev, eff_txt),
                    );
                }
            }
            AudioPanelAction::KaraokeCommit => {
                if let Some(active) = self.shell.doc.active_line()
                    && let Some(orig_text) = self
                        .shell
                        .doc
                        .effective_event_text(active)
                        .map(str::to_owned)
                    && let Some(ref mut k) = self.shell.karaoke
                    && let Some(cmd) = k.commit(&orig_text)
                {
                    let ct = if matches!(cmd, ass_core::EditCommand::ModifyEventText { .. }) {
                        document::CommitType::TEXT
                    } else {
                        document::CommitType::TEXT.union(document::CommitType::TIMES)
                    };
                    if let Err(e) = self.commit_and_sync("karaoke timing", cmd, ct) {
                        self.notify_error(format!("Karaoke commit failed: {e}"));
                    }
                }
            }
            AudioPanelAction::Revert => {
                self.shell.audio.active_selection = self.shell.dialogue_timing.selection_ms();
                self.shell.audio.start_snapped_keyframe_ms = None;
                self.shell.audio.end_snapped_keyframe_ms = None;
            }
            AudioPanelAction::SecondSubTiming { .. } => {}
        }
    }

    fn command_uses_modal_picker(&self, cmd_id: &str) -> bool {
        let cmd_id = commands::canonicalize_command_id(cmd_id);
        match cmd_id {
            "subtitle/open"
            | "file/open"
            | "subtitle/open/charset"
            | "subtitle/open/video"
            | "subtitle/save/as"
            | "subtitle/second/open"
            | "subtitle/second/open_video" => true,
            "subtitle/save" | "file/save" => {
                if self.save_target_is_second() {
                    self.second_sub.as_ref().is_some_and(|s| s.path.is_none())
                } else {
                    self.current_path.is_none()
                }
            }
            "subtitle/second/save" => self.second_sub.as_ref().is_some_and(|s| s.path.is_none()),
            _ => false,
        }
    }

    /// Handles command IDs the shell forwards (open/save/audio...). Failures are always shown.
    fn handle_pending_commands(&mut self, ctx: &egui::Context, clock: &dyn Clock) {
        let cmds = std::mem::take(&mut self.shell.pending_commands);
        let ran = !cmds.is_empty();
        let mut picker_opened_this_drain = false;
        for cmd in cmds {
            if self.command_uses_modal_picker(&cmd) {
                if picker_opened_this_drain || self.shell.any_modal_open() {
                    continue;
                }
                picker_opened_this_drain = true;
            }
            let res = self.run_host_command(&cmd, ctx, clock);
            if let Err(e) = res {
                if matches!(e, AppError::UnmappableEncoding { .. }) {
                    // `LossyEncodingPrompt` is already active; never cover it with `self.notice`.
                } else if matches!(
                    cmd.as_str(),
                    "subtitle/open"
                        | "subtitle/open/charset"
                        | "subtitle/open/recent"
                        | "file/open_autosave_selected"
                        | "subtitle/open/video"
                        | "file/microdvd_fps_confirmed"
                        | "file/txt_import_confirmed"
                ) {
                    crate::file_menu::show_error_loading_modal(self, &e.user_message());
                } else if cmd.starts_with("dialog/") && self.shell.dialogs.open.is_some() {
                    self.notify_dialog_inline_error(e.user_message());
                } else {
                    self.notify_error(e.user_message());
                }
            }
        }
        if ran {
            ctx.request_repaint();
        }
    }

    /// Detaches any loaded video/dummy provider and resets display rotation/tracking state.
    pub fn close_video(&mut self) {
        let had_video = self.shell.has_loaded_video() || self.video_path.is_some();
        self.commit_pending_editbox_time_if_needed();
        self.stop_playback();
        self.scene_detect.cancel();
        self.shell.scene_detect_status = ui_shell::SceneDetectUiStatus::Hidden;
        self.video = Box::new(crate::DummyVideoProvider::new(2, 2, 1, 1));
        crate::sign_tracker_host::reset_for_video_change(self);
        self.shell.detach_video();
        self.shell.editbox.invalidate_cache();
        self.shell.video_details = ui_dialogs_extra::VideoDetailsInfo::default();
        self.shell.video_indexing_progress = None;
        self.shell.video_indexing_ratio = None;
        self.stage1_tracker.clear();
        self.stage1_timeline = None;
        self.pending_reconcile = None;
        self.video_path = None;
        self.transport.clear_startup_project_seek();
        self.transport.video_opened_for_document = None;
        self.shell.file_menu.video_path_loaded = false;
        self.shell.file_menu.video_has_subtitles = false;
        self.transport.video_sub_probe_rx = None;
        self.keyframe_ms.clear();
        self.transport.manual_rotation_override = false;
        self.transport.pending_track_restore = None;
        self.dismiss_audio_choice();
        self.transport.invalidate();
        self.rebuild_markers();
        if had_video {
            let msg = self
                .shell
                .catalog
                .get("status-video-closed")
                .unwrap_or("Closed video.")
                .to_owned();
            self.notify_status(msg);
        }
    }

    /// View-only reattaches preserve speech overlays. A new source or track must not.
    pub(crate) fn reset_source_vad(&mut self) {
        self.transport.vad_scan_rx = None;
        self.transport.vad_scan_pending_key = None;
        self.vad_cache.clear();
        self.shell.audio.vad_segments.clear();
    }

    /// Detaches any loaded audio provider and track state while preserving open video playback.
    pub fn close_audio(&mut self) {
        self.dismiss_audio_choice();
        self.stop_audio_only();
        self.audio = None;
        self.audio_path = None;
        self.shell.audio_indexing_progress = None;
        self.shell.audio_indexing_ratio = None;
        self.reset_source_vad();
        self.detach_audio_preserving_view_prefs();
    }

    #[allow(clippy::too_many_lines)]
    fn run_host_command(
        &mut self,
        cmd: &str,
        ctx: &egui::Context,
        clock: &dyn Clock,
    ) -> Result<(), AppError> {
        match cmd {
            "subtitle/open" => {
                if let Some(p) = crate::file_menu::pick_file_localized_filtered(
                    self,
                    PickKind::Subtitles,
                    "dlg-pick-open-subtitles",
                    "Open subtitles",
                ) {
                    if p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("ass"))
                    {
                        self.open_file(&p)?;
                    } else {
                        crate::file_menu::open_subtitle_interactive(self, &p, None)?;
                    }
                    self.transport.invalidate();
                }
            }
            "subtitle/save" if !self.shell.can_save_subtitles() => {}
            "subtitle/save" => self.dispatch_save_subtitles()?,
            "subtitle/save/as" => {
                let is_second = crate::second_sub_bridge::edit_target_is_second(self);
                let _ = crate::file_menu::save_as_interactive(self, is_second)?;
            }
            "subtitle/open/video" => {
                let src =
                    if let Some(p) = self.video_path.clone().filter(|p| {
                        subtitle_formats::SubtitleFormat::is_matroska_extension(&ext_of(p))
                    }) {
                        Some(p)
                    } else {
                        crate::file_menu::pick_file_localized_filtered(
                            self,
                            PickKind::Mkv,
                            "dlg-pick-open-mkv",
                            "Open subtitles from video",
                        )
                    };
                if let Some(p) = src {
                    crate::mkv_host::start_mkv_scan_job(self, &p);
                }
            }
            "video/open" => {
                if let Some(p) = crate::file_menu::pick_file_localized_filtered(
                    self,
                    PickKind::Video,
                    "dlg-pick-open-video",
                    "Open video",
                ) {
                    self.open_video(&p, ctx)?;
                }
            }
            "video/open/recent" => {
                if let Some(p) = self.shell.file_menu.pending_recent_video_open.take() {
                    self.open_video(&p, ctx)?;
                }
            }
            "dialog/choose_audio/confirm" => {
                self.transport.pending_video_audio_track_prompt = false;
                if let Some(track_idx) = self.shell.pending_audio_track_select.take()
                    && (self.transport.pending_audio_source.is_some()
                        || self.audio.is_none()
                        || Some(track_idx) != self.shell.active_audio_track)
                {
                    self.select_audio_track(track_idx, ctx)?;
                }
            }
            "dialog/choose_audio/cancel" => {
                if self.transport.pending_audio_source.is_some() {
                    self.dismiss_audio_choice();
                } else {
                    self.close_audio();
                }
            }
            "audio/open" => {
                if let Some(p) = crate::file_menu::pick_file_localized_filtered(
                    self,
                    PickKind::Audio,
                    "dlg-pick-open-audio",
                    "Open audio",
                ) {
                    self.open_audio(&p, ctx)?;
                }
            }
            "audio/open/recent" => {
                if let Some(p) = self.shell.file_menu.pending_recent_audio_open.take() {
                    self.open_audio(&p, ctx)?;
                }
            }
            "audio/open/video" => {
                if let Some(p) = self.video_path.clone() {
                    self.open_audio(&p, ctx)?;
                }
            }
            "mkv/import" => {
                crate::mkv_host::run_mkv_import_command(self)?;
            }
            "mkv/replace_confirmed" => {
                crate::mkv_host::confirm_video_replacement_without_save(self)?;
            }
            "mkv/request_preview" => {
                if let Some(track_num) = self.shell.pending_mkv_preview_track.take() {
                    crate::mkv_host::start_mkv_preview_job(self, track_num);
                }
            }
            "mkv/cancel_reading" => {
                crate::mkv_host::cancel_mkv_jobs(self);
                self.transport.mkv_picker_for_second_sub = None;
            }
            "video/close" => {
                self.close_video();
            }
            "audio/close" => {
                self.close_audio();
            }
            "app/exit" => {
                if self.request_close() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
            "timing/jump_to_next_speech" => {
                self.poll_vad_scan_rx();
                if let Some(segs) = self.vad_cache.segments()
                    && self.shell.audio.vad_segments != segs
                {
                    self.shell.audio.vad_segments = segs.to_vec();
                }
                self.stop_playback();
                if self.shell.doc.selection().len() >= 2
                    && !self.shell.audio.vad_segments.is_empty()
                {
                    // With speech now available the shell aligns the batch without requeueing.
                    self.shell.execute_command(cmd);
                } else if self.shell.audio.vad_segments.is_empty() && self.vad_scan_pending() {
                    self.notify_cat(
                        "status-jump-speech-pending",
                        "Detecting speech. Try again when ready.",
                    );
                } else if self.shell.quick_timing_jump_to_next_speech() {
                    let active = self.shell.doc.active_line();
                    self.sync_transport_active_line_marker(active);
                    let msg = self
                        .shell
                        .catalog
                        .get("status-jump-next-speech")
                        .unwrap_or("Jumped to next speech")
                        .to_owned();
                    self.notify_status(msg);
                } else {
                    let msg = self
                        .shell
                        .catalog
                        .get("status-jump-no-next-speech")
                        .unwrap_or("No speech segment found after previous line")
                        .to_owned();
                    self.notify_status(msg);
                }
            }
            "subtitle/open/charset"
            | "subtitle/open/recent"
            | "file/open_autosave_selected"
            | "app/new_window"
            | "app/exit/force"
            | "file/fonts_collector/start"
            | "file/fonts_collector/cancel"
            | "file/fonts_collector/open_dest"
            | "file/fonts_collector/browse"
            | "file/unsaved/save_and_continue"
            | "file/microdvd_fps_confirmed"
            | "file/txt_import_confirmed"
            | "file/non_ass_save_confirmed" => {
                crate::file_menu::run_file_menu_host_command(self, cmd, ctx)?;
            }
            "app/prefs/applied" | "app/hotkeys/applied" => {
                self.on_prefs_or_hotkeys_applied();
            }
            "internal/editbox_paste" => {
                if self.shell.editbox.pending_paste_text.is_none() {
                    if !self.clipboard.is_empty() {
                        self.shell.editbox.pending_paste_text = Some(self.clipboard.clone());
                    }
                    // Always let the native desktop host override with fresh OS clipboard text
                    // (`CF_UNICODETEXT`) if non-empty, while headless tests fall back cleanly.
                    self.shell.editbox.needs_host_clipboard = true;
                    ctx.request_repaint();
                }
            }
            "playback/speed_sync" => {
                let speed = self.shell.settings.playback_speed;
                if let Some(pb) = self.shell.playback.as_mut() {
                    pb.set_speed_at(speed, clock);
                }
            }
            "dialog/audio_eq/changed" => {
                self.ui_state_persist.mark_dirty_for_persist();
            }
            "app/export_problem_report" => {
                self.export_problem_report()?;
            }
            other => {
                if !self.execute_transport_command(other, clock)? {
                    // Remaining IDs are handled by the editing command layer.
                    self.execute_command_with_origin(other, true)?;
                }
            }
        }
        Ok(())
    }

    fn handle_audio_after_video_step(&mut self, stepped: Option<(u32, i64)>) {
        if let Some((frame, ms)) = stepped
            && self.shell.settings.audio.play_on_video_step
            && self.audio.is_some()
        {
            let tc = self.active_video_timecodes();
            let next_ms = tc
                .frame_to_time_ms(frame.saturating_add(1), TimeType::Start)
                .max(ms + 40);
            self.start_audio(ms, next_ms);
        } else {
            self.stop_audio_only();
        }
    }

    /// Executes audio/video/timecode transport commands shared between UI dispatch and direct
    /// [`EditorApp::execute_command`] callers (`Opus #22`).
    #[allow(clippy::too_many_lines)]
    pub(crate) fn execute_transport_command(
        &mut self,
        cmd: &str,
        clock: &dyn Clock,
    ) -> Result<bool, AppError> {
        match cmd {
            "audio/play/selection" => {
                self.handle_audio_action(AudioPanelAction::Play(PlayRangeKind::Selection), clock);
            }
            "audio/play/line" => {
                self.handle_audio_action(AudioPanelAction::Play(PlayRangeKind::CurrentLine), clock);
            }
            "audio/play/selection/before" => {
                self.handle_audio_action(
                    AudioPanelAction::Play(PlayRangeKind::BeforeStart500ms),
                    clock,
                );
            }
            "audio/play/selection/after" => {
                self.handle_audio_action(
                    AudioPanelAction::Play(PlayRangeKind::AfterEnd500ms),
                    clock,
                );
            }
            "audio/play/selection/begin" => {
                self.handle_audio_action(AudioPanelAction::Play(PlayRangeKind::First500ms), clock);
            }
            "audio/play/selection/end" => {
                self.handle_audio_action(AudioPanelAction::Play(PlayRangeKind::Last500ms), clock);
            }
            "audio/play/to_end" => {
                self.handle_audio_action(AudioPanelAction::PlayToEnd, clock);
            }
            "audio/play/toggle" => {
                let playing = self.transport.audio_running
                    || self
                        .shell
                        .playback
                        .as_ref()
                        .is_some_and(playback::PlaybackController::is_playing);
                if playing {
                    self.stop_playback();
                    let msg = self
                        .shell
                        .catalog
                        .get("status-audio-stopped")
                        .unwrap_or("Audio stopped")
                        .to_owned();
                    self.notify_status(msg);
                } else {
                    self.handle_audio_action(
                        AudioPanelAction::Play(PlayRangeKind::Selection),
                        clock,
                    );
                }
            }
            "audio/stop" => {
                self.handle_audio_action(AudioPanelAction::Stop, clock);
            }
            "audio/lead_in/add" | "time/add/lead_in" => {
                self.apply_audio_lead(AudioPanelAction::AddLeadIn)?;
                self.notify_cat("status-audio-lead-in-added", "Added audio lead-in");
            }
            "audio/lead_out/add" | "time/add/lead_out" => {
                self.apply_audio_lead(AudioPanelAction::AddLeadOut)?;
                self.notify_cat("status-audio-lead-out-added", "Added audio lead-out");
            }
            "audio/go_to" => {
                let sel = self.shell.audio.active_selection;
                let vp = &mut self.shell.audio.viewport;
                let width_ms = f64::from(vp.width_px) * vp.ms_per_px;
                let centre = (sel.start_ms + sel.end_ms) as f64 / 2.0;
                vp.scroll_ms = (centre - width_ms / 2.0).max(0.0);
                vp.target_scroll_ms = vp.scroll_ms;
                self.notify_cat(
                    "status-audio-view-centered",
                    "Centered audio view on selection",
                );
            }
            "audio/scroll/left" | "audio/scroll/right" => {
                let dir = if cmd == "audio/scroll/left" {
                    -1.0
                } else {
                    1.0
                };
                let vp = &mut self.shell.audio.viewport;
                let width_ms = (f64::from(vp.width_px.max(200.0)) * vp.ms_per_px).max(100.0);
                vp.scroll_ms = (vp.scroll_ms + dir * width_ms * 0.5).max(0.0);
                vp.target_scroll_ms = vp.scroll_ms;
                if dir < 0.0 {
                    self.notify_cat("status-audio-scroll-left", "Scrolled audio view left");
                } else {
                    self.notify_cat("status-audio-scroll-right", "Scrolled audio view right");
                }
            }
            "audio/view/zoom/in" | "audio/view/zoom/out" => {
                let zoom_in = cmd == "audio/view/zoom/in";
                let vp = &mut self.shell.audio.viewport;
                vp.clamp_zoom();
                let anchor_x = (vp.width_px * 0.5).max(0.0);
                let factor = if zoom_in { 0.8 } else { 1.0 / 0.8 };
                vp.zoom_anchored_by_factor(factor, anchor_x);
                vp.clamp_zoom();
                self.shell.audio.h_zoom = ui_audio::ms_per_px_to_h_zoom(vp.ms_per_px);
                self.ui_state_persist.mark_dirty_for_persist();
                if zoom_in {
                    self.notify_cat("status-audio-zoom-in", "Zoomed audio view in");
                } else {
                    self.notify_cat("status-audio-zoom-out", "Zoomed audio view out");
                }
            }
            "audio/karaoke/toggle" => {
                if !self.shell.toggle_karaoke_mode() {
                    self.notify_cat(
                        "status-audio-karaoke-dirty",
                        "Accept or discard karaoke changes before leaving karaoke mode.",
                    );
                    return Ok(true);
                }
                self.ui_state_persist.mark_dirty_for_persist();
                if self.shell.audio.karaoke_mode {
                    self.notify_cat("status-audio-karaoke-enabled", "Karaoke mode enabled");
                } else {
                    self.notify_cat("status-audio-karaoke-disabled", "Karaoke mode disabled");
                }
            }
            "audio/opt/auto_commit" => {
                self.shell.audio.auto_commit = !self.shell.audio.auto_commit;
                self.shell.settings.audio.auto_commit = self.shell.audio.auto_commit;
                self.ui_state_persist.mark_dirty_for_persist();
                if self.shell.audio.auto_commit {
                    self.notify_cat(
                        "status-audio-autocommit-enabled",
                        "Audio auto-commit enabled",
                    );
                } else {
                    self.notify_cat(
                        "status-audio-autocommit-disabled",
                        "Audio auto-commit disabled",
                    );
                }
            }
            "audio/opt/auto_focus" | "audio/opt/auto_goto" => {
                self.shell.audio.auto_scroll = !self.shell.audio.auto_scroll;
                self.shell.settings.audio.auto_focus = self.shell.audio.auto_scroll;
                self.ui_state_persist.mark_dirty_for_persist();
                if self.shell.audio.auto_scroll {
                    self.notify_cat("status-audio-autofocus-enabled", "Audio auto-focus enabled");
                } else {
                    self.notify_cat(
                        "status-audio-autofocus-disabled",
                        "Audio auto-focus disabled",
                    );
                }
            }
            "audio/opt/next_line_commit" => {
                self.shell.execute_command("audio/opt/next_line_commit");
                self.ui_state_persist.mark_dirty_for_persist();
            }
            "audio/opt/spectrum" => {
                self.shell.audio.spectrum_mode = !self.shell.audio.spectrum_mode;
                self.shell.settings.audio.spectrum = self.shell.audio.spectrum_mode;
                self.shell.settings.ui_state.audio_spectrum_mode = self.shell.audio.spectrum_mode;
                self.ui_state_persist.mark_dirty_for_persist();
                if self.shell.audio.spectrum_mode {
                    self.notify_cat("status-audio-spectrum-mode", "Audio spectrum mode");
                } else {
                    self.notify_cat("status-audio-waveform-mode", "Audio waveform mode");
                }
            }
            "audio/opt/vertical_link" => {
                self.shell.audio.link_zoom_volume = !self.shell.audio.link_zoom_volume;
                self.shell.settings.ui_state.audio_link_zoom_volume =
                    self.shell.audio.link_zoom_volume;
                self.ui_state_persist.mark_dirty_for_persist();
                if self.shell.audio.link_zoom_volume {
                    self.notify_cat(
                        "status-audio-link-enabled",
                        "Linked audio vertical zoom and volume",
                    );
                } else {
                    self.notify_cat(
                        "status-audio-link-disabled",
                        "Unlinked audio vertical zoom and volume",
                    );
                }
            }
            "time/prev" | "audio/prev" => {
                self.handle_audio_action(AudioPanelAction::PrevLine, clock);
            }
            "time/next" => {
                self.handle_audio_action(AudioPanelAction::NextLine, clock);
            }
            "video/play" => {
                if let Some(pb) = self.shell.playback.as_mut() {
                    if pb.is_playing() {
                        pb.pause();
                    } else {
                        pb.play(clock);
                    }
                }
                self.handle_video_action(VideoPanelAction::PlayToggle, clock);
            }
            "video/play/line" | "dialog/styling/play_video" | "dialog/translation/play_video" => {
                if let Some((idx, sid, s, e)) = self.active_event_times() {
                    self.play_range(s, e, clock);
                    self.arm_active_line_play(idx, sid, s, e);
                } else {
                    let msg = self
                        .shell
                        .catalog
                        .get("status-no-active-line-to-play")
                        .unwrap_or("No active line to play")
                        .to_owned();
                    self.notify_status(msg);
                }
            }
            "dialog/styling/play_audio" | "dialog/translation/play_audio" => {
                if let Some((_, _, s, e)) = self.active_event_times() {
                    self.start_audio(s, e);
                }
            }
            "video/frame/next"
            | "video/frame/prev"
            | "video/frame/next/large"
            | "video/frame/prev/large"
            | "video/frame/next/keyframe"
            | "video/frame/prev/keyframe"
            | "video/frame/next/boundary"
            | "video/frame/prev/boundary"
                if self.shell.playback.is_none() =>
            {
                self.notify_cat("status-no-video-loaded", "No video loaded");
            }
            "video/frame/next" => {
                let stepped = self.shell.playback.as_mut().map(|pb| {
                    pb.step_frame(1);
                    (pb.current_frame(), pb.current_time_ms())
                });
                if let Some((_, ms)) = stepped {
                    self.shell.set_video_marker_for_current_frame(ms);
                }
                self.handle_audio_after_video_step(stepped);
            }
            "video/frame/prev" => {
                let stepped = self.shell.playback.as_mut().map(|pb| {
                    pb.step_frame(-1);
                    (pb.current_frame(), pb.current_time_ms())
                });
                if let Some((_, ms)) = stepped {
                    self.shell.set_video_marker_for_current_frame(ms);
                }
                self.handle_audio_after_video_step(stepped);
            }
            "video/frame/next/large" | "video/frame/prev/large" => {
                let step = i32::try_from(self.shell.settings.video.fast_jump_step.clamp(1, 10_000))
                    .unwrap_or(6);
                let delta = if cmd == "video/frame/next/large" {
                    step
                } else {
                    -step
                };
                let stepped = self.shell.playback.as_mut().map(|pb| {
                    pb.step_frame(delta);
                    (pb.current_frame(), pb.current_time_ms())
                });
                if let Some((_, ms)) = stepped {
                    self.shell.set_video_marker_for_current_frame(ms);
                }
                self.handle_audio_after_video_step(stepped);
                self.notify_status(if delta > 0 {
                    "Stepped forward fast jump"
                } else {
                    "Stepped backward fast jump"
                });
            }
            "video/frame/next/keyframe" | "video/frame/prev/keyframe" => {
                let forward = cmd == "video/frame/next/keyframe";
                let stepped = self.shell.playback.as_mut().map(|pb| {
                    let _ = pb.seek_keyframe(forward);
                    (pb.current_frame(), pb.current_time_ms())
                });
                if let Some((_, ms)) = stepped {
                    self.shell.set_video_marker_for_current_frame(ms);
                }
                self.handle_audio_after_video_step(stepped);
            }
            "video/frame/next/boundary" | "video/frame/prev/boundary" => {
                let forward = cmd == "video/frame/next/boundary";
                let cur_frame = self
                    .shell
                    .playback
                    .as_ref()
                    .map(playback::PlaybackController::current_frame);
                let mut stepped = None;
                if let Some(cur) = cur_frame {
                    let tc = self.active_video_timecodes();
                    let mut target: Option<u32> = None;
                    for ev in self.shell.doc.script().events() {
                        let sf = tc.time_cs_to_frame(ev.start().as_cs(), TimeType::Start);
                        let ef = tc.time_cs_to_frame(ev.end().as_cs(), TimeType::End);
                        for f in [sf, ef] {
                            if forward {
                                if f > cur && target.is_none_or(|best| f < best) {
                                    target = Some(f);
                                }
                            } else if f < cur && target.is_none_or(|best| f > best) {
                                target = Some(f);
                            }
                        }
                    }
                    if let Some(tf) = target
                        && let Some(pb) = self.shell.playback.as_mut()
                    {
                        pb.seek_frame(tf);
                        let ms = pb.current_time_ms();
                        stepped = Some((pb.current_frame(), ms));
                        self.shell.set_video_marker_for_current_frame(ms);
                    }
                }
                self.handle_audio_after_video_step(stepped);
                if forward {
                    self.notify_cat(
                        "status-jump-next-sub-boundary",
                        "Jumped to next subtitle boundary",
                    );
                } else {
                    self.notify_cat(
                        "status-jump-prev-sub-boundary",
                        "Jumped to previous subtitle boundary",
                    );
                }
            }
            "video/frame/copy" | "video/frame/copy/raw" => {
                let raw = cmd == "video/frame/copy/raw";
                if self.shell.playback.is_none() {
                    self.notify_cat("status-no-video-loaded", "No video loaded");
                } else {
                    match crate::tools_host::capture_video_frame_rgba(self, raw) {
                        Ok((w, h, rgba)) => {
                            let frame = self
                                .shell
                                .playback
                                .as_ref()
                                .map_or(0, playback::PlaybackController::current_frame);
                            if let Some(writer) = self.clipboard_image_writer {
                                match writer(w, h, &rgba) {
                                    Ok(()) => {
                                        let f_s = frame.to_string();
                                        let w_s = w.to_string();
                                        let h_s = h.to_string();
                                        let msg = self.fmt_msg(
                                            "status-video-frame-copied",
                                            &[("frame", &f_s), ("width", &w_s), ("height", &h_s)],
                                            &format!("Copied frame #{frame} ({w}x{h})"),
                                        );
                                        self.notify_status(msg);
                                    }
                                    Err(err) => {
                                        let err_s = err.clone();
                                        let msg = self.fmt_msg(
                                            "err-copy-frame-failed",
                                            &[("error", &err_s)],
                                            &format!("Copy frame failed: {err_s}"),
                                        );
                                        self.notify_error(msg);
                                    }
                                }
                            } else {
                                self.notify_error(
                                    self.shell
                                        .catalog
                                        .get("err-clipboard-image-unavailable")
                                        .unwrap_or("Clipboard image writer unavailable")
                                        .to_owned(),
                                );
                            }
                        }
                        Err(err) => {
                            let unavail = self
                                .shell
                                .catalog
                                .get("status-video-frame-unavailable")
                                .unwrap_or("Current video frame unavailable")
                                .to_owned();
                            self.notify_error(format!("{unavail}: {err}"));
                        }
                    }
                }
            }
            "timecode/open" | "video/timecodes/open" => {
                let title = self
                    .shell
                    .catalog
                    .get("dlg-pick-open-timecodes")
                    .unwrap_or("Open Timecodes")
                    .to_owned();
                let tc_filter = self
                    .shell
                    .catalog
                    .get("dlg-filter-timecodes")
                    .unwrap_or("Timecodes")
                    .to_owned();
                if let Some(p) = self.file_dialogs.as_mut().and_then(|d| {
                    d.pick_file_with_filters(PickKind::Subtitles, &title, &[(&tc_filter, &["txt"])])
                }) {
                    if let Err(err) = self.load_aux_timecodes_file(&p) {
                        self.notify_error(err.to_string());
                    }
                } else {
                    self.notify_cat(
                        "status-timecodes-open-cancelled",
                        "Open Timecodes cancelled or unavailable",
                    );
                }
            }
            "video/timecodes/open/recent" => {
                if let Some(path) = self.shell.file_menu.pending_recent_timecodes_open.take()
                    && let Err(err) = self.load_aux_timecodes_file(&path)
                {
                    self.notify_error(err.to_string());
                }
            }
            "timecode/save" | "video/timecodes/save" => {
                let title = self
                    .shell
                    .catalog
                    .get("dlg-pick-save-timecodes")
                    .unwrap_or("Save Timecodes")
                    .to_owned();
                let tc2_filter = self
                    .shell
                    .catalog
                    .get("dlg-filter-timecodes-v2")
                    .unwrap_or("Timecodes v2")
                    .to_owned();
                if let Some(p) = self.file_dialogs.as_mut().and_then(|d| {
                    d.pick_save_filtered(&title, "timecodes.txt", &[(&tc2_filter, &["txt"])])
                }) {
                    match self.shell.save_timecodes_to_path(&p) {
                        Ok(n) => {
                            let n_s = n.to_string();
                            let msg = self.fmt_msg(
                                "status-saved-timecodes",
                                &[("count", &n_s)],
                                &format!("Saved {n_s} frame timecodes."),
                            );
                            self.notify_status(msg);
                        }
                        Err(err) => self.notify_error(err),
                    }
                } else {
                    self.notify_cat(
                        "status-timecodes-save-cancelled",
                        "Save Timecodes cancelled or unavailable",
                    );
                }
            }
            "timecode/close" | "video/timecodes/close" => {
                self.commit_pending_editbox_time_if_needed();
                self.shell.close_timecodes();
                if self.shell.playback.is_some() {
                    let fallback_tc = self.video.timecodes().clone();
                    self.shell.loaded_timecodes = Some(fallback_tc.clone());
                    let kfs = self.active_video_keyframes();
                    let frames = self.video.frame_count().max(1);
                    if let Some(pb) = self.shell.playback.as_mut() {
                        let pts = pb.current_time_ms();
                        let f = fallback_tc.time_ms_to_frame(pts, TimeType::Exact);
                        pb.replace_timeline(fallback_tc, frames, kfs, pts, f);
                    }
                }
                self.shell.editbox.invalidate_cache();
                let tc = self.active_video_timecodes();
                let kfs = self.active_video_keyframes();
                self.refresh_markers(&kfs, &tc);
                self.notify_cat("status-timecodes-closed", "Closed timecodes.");
            }
            "keyframe/open" | "video/keyframes/open" => {
                let title = self
                    .shell
                    .catalog
                    .get("dlg-pick-open-keyframes")
                    .unwrap_or("Open Keyframes")
                    .to_owned();
                let kf_filter = self
                    .shell
                    .catalog
                    .get("dlg-filter-keyframes")
                    .unwrap_or("Keyframes")
                    .to_owned();
                if let Some(p) = self.file_dialogs.as_mut().and_then(|d| {
                    d.pick_file_with_filters(
                        PickKind::Subtitles,
                        &title,
                        &[(&kf_filter, &["txt", "log", "stats"])],
                    )
                }) {
                    if let Err(err) = self.load_aux_keyframes_file(&p) {
                        self.notify_error(err.to_string());
                    }
                } else {
                    self.notify_cat(
                        "status-keyframes-open-cancelled",
                        "Open Keyframes cancelled or unavailable",
                    );
                }
            }
            "video/keyframes/open/recent" => {
                if let Some(path) = self.shell.file_menu.pending_recent_keyframes_open.take()
                    && let Err(err) = self.load_aux_keyframes_file(&path)
                {
                    self.notify_error(err.to_string());
                }
            }
            "keyframe/save" | "video/keyframes/save" => {
                let title = self
                    .shell
                    .catalog
                    .get("dlg-pick-save-keyframes")
                    .unwrap_or("Save Keyframes")
                    .to_owned();
                let kf_filter = self
                    .shell
                    .catalog
                    .get("dlg-filter-aegisub-keyframes")
                    .unwrap_or("Aegisub Keyframes")
                    .to_owned();
                if let Some(p) = self.file_dialogs.as_mut().and_then(|d| {
                    d.pick_save_filtered(&title, "keyframes.txt", &[(&kf_filter, &["txt"])])
                }) {
                    match self.shell.save_keyframes_to_path(&p) {
                        Ok(n) => {
                            let n_s = n.to_string();
                            let msg = self.fmt_msg(
                                "status-saved-keyframes",
                                &[("count", &n_s)],
                                &format!("Saved {n_s} keyframe(s)."),
                            );
                            self.notify_status(msg);
                        }
                        Err(err) => self.notify_error(err),
                    }
                } else {
                    self.notify_cat(
                        "status-keyframes-save-cancelled",
                        "Save Keyframes cancelled or unavailable",
                    );
                }
            }
            "keyframe/close" | "video/keyframes/close" => {
                if self.shell.keyframes_path.is_some() && self.shell.playback.is_some() {
                    self.shell.keyframes_path = None;
                    let kfs = self.timeline_keyframes(self.video.keyframes());
                    self.apply_detected_keyframes(&kfs);
                } else {
                    self.shell.close_keyframes();
                    let tc = self.active_video_timecodes();
                    let kfs = self.active_video_keyframes();
                    self.refresh_markers(&kfs, &tc);
                }
                self.notify_cat("status-keyframes-closed", "Closed keyframes.");
            }
            "video/focus_seek" => {
                self.shell.video.request_seek_focus = true;
                self.shell.focused_pane = commands::HotkeyContext::Video;
                self.notify_cat("status-video-seek-focused", "Video seek focused");
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    pub(crate) fn record_editbox_time_edit(&mut self) -> Option<(usize, bool, bool)> {
        let edit = self.shell.editbox.last_committed_time_edit.take();
        if let Some((line_idx, changed_start, changed_end)) = edit
            && let Some(ev) = self
                .shell
                .doc
                .script()
                .events_section()
                .and_then(|s| s.get_event(line_idx))
        {
            let mut edits = Vec::new();
            if changed_start {
                edits.push((
                    ev.stable_id(),
                    crate::reconcile::BoundaryKind::Start,
                    crate::reconcile::TimingProvenance::AudioOrTyped,
                    ev.start(),
                ));
            }
            if changed_end {
                edits.push((
                    ev.stable_id(),
                    crate::reconcile::BoundaryKind::End,
                    crate::reconcile::TimingProvenance::AudioOrTyped,
                    ev.end(),
                ));
            }
            self.stage1_tracker
                .record_commit_at_depth(self.shell.doc.undo_len(), &edits);
        }
        edit
    }

    /// Per-frame work after the UI was laid out: handle forwarded commands and panel actions,
    /// keep audio cursor / selection / video frame / subtitle script in sync.
    fn maybe_note_activity(&mut self, now_ns: u64) {
        let should_send = self
            .transport
            .last_activity_ns
            .is_none_or(|prev| now_ns.saturating_sub(prev) >= ACTIVITY_DEBOUNCE_NS);
        if should_send {
            self.transport.last_activity_ns = Some(now_ns);
            self.video.note_activity();
            self.scene_detect.note_activity();
        }
    }

    /// Tells the background verifier the user is active (input, actions or playback).
    fn note_verify_activity(&mut self, ctx: &egui::Context, clock: &dyn Clock) {
        let is_playing = self
            .shell
            .playback
            .as_ref()
            .is_some_and(playback::PlaybackController::is_playing)
            || self.transport.audio_running;
        let has_ui_input = is_playing
            || self.shell.last_video_action.is_some()
            || self.shell.last_audio_action.is_some()
            || ctx.input(|i| {
                i.events.iter().any(|e| {
                    matches!(
                        e,
                        egui::Event::PointerMoved(_)
                            | egui::Event::PointerButton { .. }
                            | egui::Event::Key { .. }
                            | egui::Event::Text(_)
                            | egui::Event::Ime(_)
                            | egui::Event::MouseWheel { .. }
                            | egui::Event::Touch { .. }
                    )
                })
            });
        if has_ui_input {
            self.maybe_note_activity(clock.now_ns());
        }
    }

    fn dispatch_shell_pending_actions(&mut self, ctx: &egui::Context, clock: &dyn Clock) {
        self.handle_pending_commands(ctx, clock);
        if let Some(track_idx) = self.shell.pending_audio_track_select.take()
            && let Err(e) = self.select_audio_track(track_idx, ctx)
        {
            self.notify_error(format!("Audio track: {e}"));
        }
        if let Some(dummy_cfg) = self.shell.pending_dummy_video.take() {
            self.open_dummy_video(dummy_cfg);
            ctx.request_repaint();
        }
        if let Some(track_idx) = self.shell.pending_video_track_select.take()
            && let Err(e) = self.select_video_track(track_idx, ctx)
        {
            self.notify_error(format!("Video track: {e}"));
        }
        if let Some(act) = self.shell.last_video_action.take() {
            self.handle_video_action(act, clock);
        }
        if let Some(act) = self.shell.last_audio_action.take() {
            // Legacy hosts can still forward a pre-applied lead; current toolbar
            // commands use TransportCommand, which always applies exactly one delta.
            let already_applied = matches!(
                act,
                AudioPanelAction::AddLeadIn | AudioPanelAction::AddLeadOut
            ) && self.shell.dialogue_timing.selection_ms()
                == self.shell.audio.active_selection;
            if !already_applied {
                self.handle_audio_action(act, clock);
            }
        }
    }

    fn sync_audio_on_active_or_editbox_change(
        &mut self,
        active_idx: Option<usize>,
        active_sid: Option<u64>,
        editbox_time_edited: Option<(usize, bool, bool)>,
        playing: bool,
    ) -> Option<u32> {
        let mut pending_seek_present: Option<u32> = None;
        if active_idx != self.transport.last_active_line
            || active_sid != self.transport.last_active_line_id
        {
            self.transport.last_active_line = active_idx;
            self.transport.last_active_line_id = active_sid;
            // A just-restored project video position wins over this one auto-seek.
            let keep_restored_pos = std::mem::take(&mut self.transport.keep_restored_video_pos);
            if let Some(idx) = active_idx
                && let Some(ev) = self
                    .shell
                    .doc
                    .script()
                    .events_section()
                    .and_then(|s| s.get_event(idx))
            {
                self.shell.dialogue_timing.select_line(idx, ev);
            }
            if let Some((_, _, s, e)) = self.active_event_times() {
                self.shell.audio.start_snapped_keyframe_ms = None;
                self.shell.audio.end_snapped_keyframe_ms = None;
                self.shell.audio.active_selection = TimeRangeMs {
                    start_ms: s,
                    end_ms: e,
                };
                self.center_audio_viewport_on_range(s, e);
                if let Some(audio) = self.audio.as_ref() {
                    audio.request_spectrum_audio(s);
                }
                if self.shell.video.auto_scroll_video
                    && !playing
                    && !keep_restored_pos
                    && let Some((frame, ms)) = self.shell.playback.as_mut().map(|pb| {
                        pb.seek_line_start(s);
                        (pb.current_frame(), pb.current_time_ms())
                    })
                {
                    self.shell.set_video_marker_for_current_frame(ms);
                    pending_seek_present = Some(frame);
                }
                if let Some(idx) = active_idx {
                    self.prefetch_neighbors(idx);
                }
            }
        } else if let Some((edited_idx, changed_start, changed_end)) = editbox_time_edited
            && Some(edited_idx) == active_idx
            && let Some((_, _, s, e)) = self.active_event_times()
        {
            self.shell.audio.start_snapped_keyframe_ms = None;
            self.shell.audio.end_snapped_keyframe_ms = None;
            self.shell.audio.active_selection = TimeRangeMs {
                start_ms: s,
                end_ms: e,
            };
            self.shell
                .scroll_audio_viewport_to_fit_ms(s, e, !changed_start && changed_end);
            if let Some(audio) = self.audio.as_ref() {
                audio.request_spectrum_audio(s);
            }
            if changed_start
                && self.shell.video.auto_scroll_video
                && !playing
                && let Some((frame, ms)) = self.shell.playback.as_mut().map(|pb| {
                    pb.seek_line_start(s);
                    (pb.current_frame(), pb.current_time_ms())
                })
            {
                self.shell.set_video_marker_for_current_frame(ms);
                pending_seek_present = Some(frame);
            }
        }
        pending_seek_present
    }

    /// Synchronizes `audio.active_selection` and viewport scroll BEFORE `shell.show(...)` whenever
    /// the active line changed externally/programmatically since the previous frame (once the
    /// audio pane width has been laid out), preventing a 1-frame stale audio render and wasted
    /// background spectrum job (`B40`).
    pub(crate) fn sync_audio_pre_show(&mut self) {
        if self.shell.last_pane_rects.audio.is_none() {
            return;
        }
        let playing = self
            .shell
            .playback
            .as_ref()
            .is_some_and(playback::PlaybackController::is_playing);
        let active_idx = self.shell.doc.active_line();
        let active_sid = active_idx.and_then(|idx| {
            self.shell
                .doc
                .script()
                .events_section()
                .and_then(|s| s.get_event(idx))
                .map(ass_core::AssEvent::stable_id)
        });
        if (active_idx != self.transport.last_active_line
            || active_sid != self.transport.last_active_line_id)
            && let Some(f) =
                self.sync_audio_on_active_or_editbox_change(active_idx, active_sid, None, playing)
        {
            if !playing
                && self.video.last_subtitle_epoch() > 0
                && !self.transport.renderer_has_full_script
            {
                let frame_cs = self
                    .shell
                    .playback
                    .as_ref()
                    .map_or(0, |pb| frame_time_ms_to_floor_cs(pb.current_time_ms()));
                if self.transport.last_snippet_frame_cs != Some(frame_cs) {
                    self.transport.last_snippet_frame_cs = Some(frame_cs);
                    self.transport.subtitle_epoch = self.transport.subtitle_epoch.wrapping_add(1);
                    let epoch = self.transport.subtitle_epoch;
                    self.push_paused_subtitles_for_frame(frame_cs, epoch);
                }
            }
            self.video.seek_and_present_frame(f);
            self.transport.requested_frame = Some(f);
            let _ = self.shell.sync_video_marker_if_frame_changed();
            if self.video.last_subtitle_epoch() > 0 {
                let _ = self.composite_dummy_video_if_needed();
            }
        }
    }

    pub fn media_post_show(&mut self, ctx: &egui::Context, clock: &dyn Clock) {
        self.note_verify_activity(ctx, clock);
        let editbox_time_edited = self.record_editbox_time_edit();
        if !self.shell.doc.has_redo_entries() {
            self.stage1_tracker.clear_redo();
        }
        self.dispatch_shell_pending_actions(ctx, clock);

        // Playback ended (range finished or user paused): silence the audio.
        let playing = self
            .shell
            .playback
            .as_ref()
            .is_some_and(playback::PlaybackController::is_playing);
        if self.transport.was_playing
            && !playing
            && (self.transport.audio_running || self.transport.pending_audio.is_some())
        {
            self.stop_audio_only();
        }
        // Audio-only playback ended by itself.
        if self.transport.audio_running {
            let still = self.audio.as_ref().and_then(|a| a.position_ms());
            if let Some(pos) = still {
                self.shell.audio.play_cursor_ms = Some(pos);
                // Aegisub 3.5.1: never jump or page-scroll the audio view during playback.
                ctx.request_repaint();
            } else if !self.audio.as_ref().is_some_and(|a| a.play_pending()) {
                self.transport.audio_running = false;
                self.shell.audio.play_cursor_ms = None;
                self.shell.audio.user_scrolled_during_playback = false;
            }
        }

        // Active line or EditBox timing changed: mirror it into audio selection and video position.
        let active_idx = self.shell.doc.active_line();
        let active_sid = active_idx.and_then(|idx| {
            self.shell
                .doc
                .script()
                .events_section()
                .and_then(|s| s.get_event(idx))
                .map(ass_core::AssEvent::stable_id)
        });
        let prev_audio_sel = self.shell.audio.active_selection;
        let prev_audio_scroll_bits = self.shell.audio.viewport.scroll_ms.to_bits();
        let pending_seek_present = self.sync_audio_on_active_or_editbox_change(
            active_idx,
            active_sid,
            editbox_time_edited,
            playing,
        );
        if self.shell.audio.active_selection != prev_audio_sel
            || self.shell.audio.viewport.scroll_ms.to_bits() != prev_audio_scroll_bits
        {
            ctx.request_repaint();
        }

        // Push subtitle updates BEFORE `set_playing`, `seek_and_present_frame`, or frame requests
        // so the renderer always composites the latest script onto the requested frame.
        self.sync_script_outputs(ctx, clock);

        self.video.set_playing(playing);
        self.transport.was_playing = playing;
        if let Some(f) = pending_seek_present {
            self.video.seek_and_present_frame(f);
            self.transport.requested_frame = Some(f);
        }

        // Displayed frame changed: ask the provider for it.
        if let Some((f, playing)) = self
            .shell
            .playback
            .as_ref()
            .map(|pb| (pb.current_frame(), pb.is_playing()))
            && self.transport.requested_frame != Some(f)
        {
            self.transport.requested_frame = Some(f);
            if playing {
                self.video.request_playback_frame(f);
            } else {
                self.video.request_frame(f);
            }
        }
        // Keep Audio's cyan `video_marker_ms` aligned with playback whenever the paused frame changes (B14).
        if self.shell.sync_video_marker_if_frame_changed() {
            ctx.request_repaint();
        }
        if self.composite_dummy_video_if_needed() {
            ctx.request_repaint();
        }
        if let Some(pb) = self.shell.playback.as_mut()
            && (pb.speed() - self.shell.settings.playback_speed).abs() > 1e-6
        {
            pb.set_speed_at(self.shell.settings.playback_speed, clock);
        }
    }

    fn current_renderer_static_rev(&mut self) -> (u64, u64, bool) {
        let using_second = crate::second_sub_bridge::video_target_is_second(self);
        let (non_text_rev, fonts_rev) = {
            let doc = self.active_video_doc();
            (doc.non_text_revision(), doc.fonts_revision())
        };
        if let Some((c_nt, c_f, c_sec, hash)) = self.transport.cached_static_hash
            && c_nt == non_text_rev
            && c_f == fonts_rev
            && c_sec == using_second
        {
            return (hash, fonts_rev, using_second);
        }
        let hash = hash_snippet_static_parts(self.active_video_doc().script());
        self.transport.cached_static_hash = Some((non_text_rev, fonts_rev, using_second, hash));
        (hash, fonts_rev, using_second)
    }

    fn ensure_snippet_cache(&mut self) {
        let using_second = crate::second_sub_bridge::video_target_is_second(self);
        let (static_hash, fonts_rev, _) = self.current_renderer_static_rev();
        let (rev, static_rev) = {
            let doc = self.active_video_doc();
            let non_text = doc.non_text_revision();
            let static_key = (fonts_rev, static_hash, using_second);
            ((non_text, using_second), static_key)
        };
        if self.transport.snippet_cache_rev == Some(rev) {
            return;
        }
        self.transport.snippet_cache_rev = Some(rev);

        let rebuild_header = self.transport.snippet_static_rev != Some(static_rev);
        if rebuild_header {
            self.transport.snippet_static_rev = Some(static_rev);
            let script = self.active_video_doc().script();
            let mut sections = Vec::with_capacity(script.sections.len());
            let mut events_header: Option<(String, Option<String>, Vec<String>, bool)> = None;
            for sec in &script.sections {
                match sec {
                    ass_core::Section::Events(ev_sec) => {
                        events_header = Some((
                            ev_sec.header.clone(),
                            ev_sec.raw_format_line.clone(),
                            ev_sec.format.clone(),
                            ev_sec.should_emit_format_if_missing(),
                        ));
                    }
                    other => sections.push(other.clone()),
                }
            }
            let hdr_script = ass_core::ScriptFile {
                line_ending: script.line_ending,
                line_endings: None,
                has_bom: script.has_bom,
                trailing_newline: false,
                sections,
            };
            let mut prefix = serialize_ass(&hdr_script);
            let nl = script.line_ending.as_str();
            let mut ev_hdr = String::new();
            if let Some((header, raw_fmt, format, emit_fmt)) = events_header {
                ev_hdr.push_str(&header);
                if let Some(raw_f) = raw_fmt {
                    ev_hdr.push_str(nl);
                    ev_hdr.push_str(&raw_f);
                } else if emit_fmt && !format.is_empty() {
                    ev_hdr.push_str(nl);
                    ev_hdr.push_str("Format: ");
                    for (i, col) in format.iter().enumerate() {
                        if i > 0 {
                            ev_hdr.push_str(", ");
                        }
                        ev_hdr.push_str(col);
                    }
                }
                if !prefix.is_empty() && (!script.has_bom || prefix != "\u{FEFF}") {
                    prefix.push_str(nl);
                }
                prefix.push_str(&ev_hdr);
            }
            self.transport.snippet_events_header = ev_hdr;
            self.transport.snippet_header_prefix = prefix;
        }

        let mut time_index = std::mem::take(&mut self.transport.snippet_time_index);
        time_index.clear();
        if let Some(ev_sec) = self.active_video_doc().script().events_section() {
            time_index.reserve(ev_sec.event_count());
            for (idx, ev) in ev_sec.events().enumerate() {
                if ev.kind() != ass_core::EventKind::Comment {
                    time_index.push((ev.start().as_cs(), ev.end().as_cs(), idx));
                }
            }
        }
        time_index.sort_unstable_by_key(|&(s, _, idx)| (s, idx));
        let n = time_index.len();
        self.transport.snippet_time_index = time_index;

        let tree = &mut self.transport.snippet_seg_tree;
        tree.clear();
        if n == 0 {
            self.transport.snippet_seg_cap = 0;
        } else {
            let cap = n.next_power_of_two();
            self.transport.snippet_seg_cap = cap;
            tree.resize(cap.saturating_mul(2), 0);
            for (i, &(_, e, _)) in self.transport.snippet_time_index.iter().enumerate() {
                tree[cap + i] = e;
            }
            for node in (1..cap).rev() {
                tree[node] = tree[node * 2].max(tree[node * 2 + 1]);
            }
        }
    }

    /// O(k log N) per-frame snippet builder using the cached static header, sorted time index,
    /// max-end binary segment tree, and direct single-event serialization (`#113`).
    /// Returns `(ass_text, is_full_script)`.
    pub(crate) fn build_fast_snippet_for_time_cs(&mut self, frame_cs: u32) -> (String, bool) {
        let total_events = self
            .active_video_doc()
            .script()
            .events_section()
            .map_or(0, ass_core::EventsSection::event_count);
        if total_events <= 64 {
            return (self.render_ass_text(), true);
        }
        self.ensure_snippet_cache();

        let idx_slice = &self.transport.snippet_time_index;
        let tree = &self.transport.snippet_seg_tree;
        let cap = self.transport.snippet_seg_cap;
        let mut hits = std::mem::take(&mut self.transport.snippet_hits_scratch);
        hits.clear();
        let mut stack = std::mem::take(&mut self.transport.snippet_tree_stack);
        collect_snippet_hits_for_cs(idx_slice, tree, cap, frame_cs, &mut stack, &mut hits);
        self.transport.snippet_tree_stack = stack;

        let using_second = crate::second_sub_bridge::video_target_is_second(self);
        let doc = self.active_video_doc();
        let script = doc.script();
        let nl = script.line_ending.as_str();
        let mut out = String::with_capacity(
            self.transport.snippet_header_prefix.len() + hits.len().saturating_mul(128) + 2,
        );
        out.push_str(&self.transport.snippet_header_prefix);
        if let Some(ev_sec) = script.events_section() {
            for &ev_idx in &hits {
                if let Some(ev) = ev_sec.get_event(ev_idx) {
                    out.push_str(nl);
                    let text_override = event_text_override(
                        doc,
                        &self.visual_drag,
                        using_second,
                        ev_idx,
                        ev.text(),
                    );
                    ass_core::serializer::write_event_line_into(
                        &mut out,
                        ev,
                        text_override,
                        &ev_sec.format,
                    );
                }
            }
        }
        if script.trailing_newline && !out.is_empty() {
            out.push_str(nl);
        }
        self.transport.snippet_hits_scratch = hits;
        (out, false)
    }

    /// Builds ONLY the `[Events]\nFormat: ...\nDialogue: ...` payload for `frame_cs` (zero copy of
    /// `[Script Info]`, `[V4+ Styles]`, `[Fonts]`, `[Graphics]`) when static headers are already
    /// loaded in the renderer's `ASS_Track` (B07/B26). Returns `(events_only, is_full_script)`.
    fn build_events_only_for_time_cs(&mut self, frame_cs: u32) -> (String, bool) {
        let total_events = self
            .active_video_doc()
            .script()
            .events_section()
            .map_or(0, ass_core::EventsSection::event_count);
        if total_events <= 64 {
            let using_second = crate::second_sub_bridge::video_target_is_second(self);
            let doc = self.active_video_doc();
            let script = doc.script();
            let nl = script.line_ending.as_str();
            let Some(ev_sec) = script.events_section() else {
                return (String::new(), true);
            };
            let mut out = String::with_capacity(ev_sec.event_count().saturating_mul(128) + 128);
            write_events_section_header_into(&mut out, ev_sec, nl);
            for (ev_idx, ev) in ev_sec.events().enumerate() {
                if ev.kind() == ass_core::EventKind::Comment {
                    continue;
                }
                out.push_str(nl);
                let text_override =
                    event_text_override(doc, &self.visual_drag, using_second, ev_idx, ev.text());
                ass_core::serializer::write_event_line_into(
                    &mut out,
                    ev,
                    text_override,
                    &ev_sec.format,
                );
            }
            if script.trailing_newline && !out.is_empty() {
                out.push_str(nl);
            }
            return (out, true);
        }

        self.ensure_snippet_cache();
        let idx_slice = &self.transport.snippet_time_index;
        let tree = &self.transport.snippet_seg_tree;
        let cap = self.transport.snippet_seg_cap;
        let mut hits = std::mem::take(&mut self.transport.snippet_hits_scratch);
        hits.clear();
        let mut stack = std::mem::take(&mut self.transport.snippet_tree_stack);
        collect_snippet_hits_for_cs(idx_slice, tree, cap, frame_cs, &mut stack, &mut hits);
        self.transport.snippet_tree_stack = stack;

        let using_second = crate::second_sub_bridge::video_target_is_second(self);
        let doc = self.active_video_doc();
        let script = doc.script();
        let nl = script.line_ending.as_str();
        let mut out = String::with_capacity(
            self.transport.snippet_events_header.len() + hits.len().saturating_mul(128) + 2,
        );
        out.push_str(&self.transport.snippet_events_header);
        if let Some(ev_sec) = script.events_section() {
            for &ev_idx in &hits {
                if let Some(ev) = ev_sec.get_event(ev_idx) {
                    out.push_str(nl);
                    let text_override = event_text_override(
                        doc,
                        &self.visual_drag,
                        using_second,
                        ev_idx,
                        ev.text(),
                    );
                    ass_core::serializer::write_event_line_into(
                        &mut out,
                        ev,
                        text_override,
                        &ev_sec.format,
                    );
                }
            }
        }
        if script.trailing_newline && !out.is_empty() {
            out.push_str(nl);
        }
        self.transport.snippet_hits_scratch = hits;
        (out, false)
    }

    fn build_full_events_section_raw(&self) -> String {
        let using_second = crate::second_sub_bridge::video_target_is_second(self);
        let doc = self.active_video_doc();
        let script = doc.script();
        let nl = script.line_ending.as_str();
        let Some(ev_sec) = script.events_section() else {
            return String::new();
        };
        let mut out = String::with_capacity(ev_sec.event_count().saturating_mul(128) + 128);
        write_events_section_header_into(&mut out, ev_sec, nl);
        for (ev_idx, ev) in ev_sec.events().enumerate() {
            if ev.kind() == ass_core::EventKind::Comment {
                continue;
            }
            out.push_str(nl);
            let text_override =
                event_text_override(doc, &self.visual_drag, using_second, ev_idx, ev.text());
            ass_core::serializer::write_event_line_into(
                &mut out,
                ev,
                text_override,
                &ev_sec.format,
            );
        }
        if script.trailing_newline && !out.is_empty() {
            out.push_str(nl);
        }
        out
    }

    fn push_paused_subtitles_for_frame(&mut self, frame_cs: u32, epoch: u64) {
        let cur_static_rev = self.current_renderer_static_rev();
        if self.transport.renderer_static_rev == Some(cur_static_rev) {
            let (events_only, is_full) = self.build_events_only_for_time_cs(frame_cs);
            if self
                .video
                .set_subtitles_events_raw_with_epoch(events_only, epoch)
            {
                self.transport.renderer_has_full_script = is_full;
                return;
            }
        } else {
            self.video.invalidate_static_subtitle_header();
        }
        let (snippet, is_full) = self.build_fast_snippet_for_time_cs(frame_cs);
        self.video.set_subtitles_with_epoch(snippet, epoch);
        self.transport.renderer_has_full_script = is_full;
        self.transport.renderer_static_rev = Some(cur_static_rev);
    }

    fn push_playback_subtitles_if_needed(&mut self) {
        let video_doc = self.active_video_doc();
        let marker_rev = video_doc.non_text_revision();
        let commit = video_doc.commit_id();
        let using_second = crate::second_sub_bridge::video_target_is_second(self);
        let allow_preview = self.visual_preview_allowed(using_second);
        let preview_rev = self.visual_preview_rev_for_video(using_second);
        let frame_cs = self
            .shell
            .playback
            .as_ref()
            .map_or(0, |pb| frame_time_ms_to_floor_cs(pb.current_time_ms()));
        let commit_changed = self.transport.last_commit != Some(commit)
            || self.transport.last_visual_preview_rev != preview_rev;
        let has_video = self.shell.playback.is_some() || self.video_path.is_some();
        if commit_changed || !self.transport.renderer_has_full_script {
            self.transport.last_commit = Some(commit);
            self.transport.last_visual_preview_rev = preview_rev;
            self.transport.last_snippet_frame_cs = Some(frame_cs);
            if has_video {
                let cur_static_rev = self.current_renderer_static_rev();
                self.transport.subtitle_epoch = self.transport.subtitle_epoch.wrapping_add(1);
                let epoch = self.transport.subtitle_epoch;
                let has_multi_preview =
                    allow_preview && self.visual_drag.is_active() && preview_rev > 0;
                let mut pushed = false;
                if !using_second && self.transport.renderer_static_rev == Some(cur_static_rev) {
                    let events_raw = self.build_full_events_section_raw();
                    if self
                        .video
                        .set_playback_events_raw_with_epoch(events_raw, epoch)
                    {
                        pushed = true;
                        self.transport.playback_script_revision = Some(marker_rev);
                    }
                }
                if !pushed {
                    if self.transport.renderer_static_rev != Some(cur_static_rev) {
                        self.video.invalidate_static_subtitle_header();
                    }
                    let reuse = !using_second
                        && !has_multi_preview
                        && self.transport.playback_script_revision == Some(marker_rev);
                    let snapshot_pushed = if using_second || has_multi_preview {
                        false
                    } else {
                        let doc = &self.shell.doc;
                        let edit = doc.amended_text_line().or_else(|| {
                            doc.active_line().and_then(|index| {
                                doc.effective_event_text(index).map(|text| (index, text))
                            })
                        });
                        self.video.set_playback_subtitles_with_epoch(
                            doc.script(),
                            edit,
                            reuse,
                            epoch,
                        )
                    };
                    if snapshot_pushed {
                        self.transport.playback_script_revision = Some(marker_rev);
                    } else {
                        self.transport.playback_script_revision = None;
                        let full = self.render_ass_text();
                        self.video.set_subtitles_with_epoch(full, epoch);
                    }
                }
                self.transport.renderer_has_full_script = true;
                self.transport.renderer_static_rev = Some(cur_static_rev);
            }
        }
    }

    /// Pushes script changes to the audio markers and the video renderer.
    fn sync_script_outputs(&mut self, ctx: &egui::Context, clock: &dyn Clock) {
        let _trace = perf_metrics::frame_trace::span("ui.subtitle_push");
        // Line-boundary markers only depend on timings/structure: text-only typing (which bumps
        // `commit_id` every keystroke) must not rescan every event.
        let marker_rev = self.shell.doc.non_text_revision();
        let structure_changed = self.transport.last_marker_rev != Some(marker_rev);
        if structure_changed && self.shell.audio.dragging.is_none() {
            self.transport.last_marker_rev = Some(marker_rev);
            if self.audio.is_some() {
                self.rebuild_markers();
            }
        }

        let _ = (ctx, clock);
        self.sync_video_subtitles();
    }

    pub(crate) fn sync_video_subtitles(&mut self) {
        // Push subtitles to the renderer only when needed:
        // - On playback start (or doc edit during playback): push the full script once, never on
        //   every frame while playing.
        // - On initial sync: push the full script once so paused line/frame jumps need zero pushes.
        // - On paused document edits: push events-only via `set_subtitles_events_raw_with_epoch`
        //   when static headers are unchanged (falling back to full snippet only if unsupported).
        // - On paused frame change after a snippet push: refresh the snippet for the new frame.
        let commit = self.active_video_doc().commit_id();
        let preview_rev = self
            .visual_preview_rev_for_video(crate::second_sub_bridge::video_target_is_second(self));
        let playing = self
            .shell
            .playback
            .as_ref()
            .is_some_and(playback::PlaybackController::is_playing);
        let frame_cs = self
            .shell
            .playback
            .as_ref()
            .map_or(0, |pb| frame_time_ms_to_floor_cs(pb.current_time_ms()));
        let initial_push = self.transport.last_commit.is_none();
        let commit_changed = self.transport.last_commit != Some(commit)
            || self.transport.last_visual_preview_rev != preview_rev;
        let frame_changed = self.transport.last_snippet_frame_cs != Some(frame_cs);
        let has_video = self.shell.playback.is_some() || self.video_path.is_some();

        if !playing {
            self.transport.playback_script_revision = None;
        }
        if playing {
            self.push_playback_subtitles_if_needed();
        } else if initial_push {
            self.transport.last_commit = Some(commit);
            self.transport.last_visual_preview_rev = preview_rev;
            self.transport.last_snippet_frame_cs = Some(frame_cs);
            if has_video {
                let cur_static_rev = self.current_renderer_static_rev();
                self.transport.subtitle_epoch = self.transport.subtitle_epoch.wrapping_add(1);
                let epoch = self.transport.subtitle_epoch;
                let full = self.render_ass_text();
                self.video.set_subtitles_with_epoch(full, epoch);
                self.transport.renderer_has_full_script = true;
                self.transport.renderer_static_rev = Some(cur_static_rev);
            }
        } else if commit_changed {
            self.transport.last_commit = Some(commit);
            self.transport.last_visual_preview_rev = preview_rev;
            self.transport.last_snippet_frame_cs = Some(frame_cs);
            if has_video {
                self.transport.subtitle_epoch = self.transport.subtitle_epoch.wrapping_add(1);
                let epoch = self.transport.subtitle_epoch;
                self.push_paused_subtitles_for_frame(frame_cs, epoch);
            }
        } else if frame_changed {
            self.transport.last_snippet_frame_cs = Some(frame_cs);
            if !self.transport.renderer_has_full_script && has_video {
                self.transport.subtitle_epoch = self.transport.subtitle_epoch.wrapping_add(1);
                let epoch = self.transport.subtitle_epoch;
                self.push_paused_subtitles_for_frame(frame_cs, epoch);
            }
        }
    }

    fn sync_live_audio_duration(&mut self) {
        if let Some(ref audio) = self.audio {
            let live_ms = audio.duration_ms().max(0);
            if live_ms > 0 && live_ms != self.shell.audio.viewport.total_duration_ms {
                self.shell.audio.viewport.total_duration_ms = live_ms;
                self.shell.dialogue_timing.set_audio_duration_ms(live_ms);
            }
        }
    }

    fn apply_new_window_outcome(
        &mut self,
        outcome: crate::transport::NewWindowLaunchOutcome,
        errs: &mut Vec<String>,
    ) {
        if let Some((saved_path, saved_live)) = outcome.saved_settings
            && self.settings_path.as_deref() == Some(saved_path.as_path())
        {
            // Only advance persisted baseline once `merge_settings_file` succeeded on disk.
            self.ui_state_persist.record_external_save(&saved_live);
        }
        if let Some(err) = outcome.error {
            errs.push(err);
        }
    }

    fn poll_new_window_launchers(&mut self) {
        let mut errs = Vec::new();
        let mut idx = 0;
        while idx < self.transport.new_window_launchers.len() {
            match self.transport.new_window_launchers[idx].0.try_recv() {
                Ok(outcome) => {
                    let (_, handle) = self.transport.new_window_launchers.swap_remove(idx);
                    let _ = handle.join();
                    self.apply_new_window_outcome(outcome, &mut errs);
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    let (_, handle) = self.transport.new_window_launchers.swap_remove(idx);
                    let _ = handle.join();
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    idx += 1;
                }
            }
        }
        for err in errs {
            self.notify_error(err);
        }
    }

    pub(crate) fn drain_new_window_launchers_on_close(&mut self) {
        let mut errs = Vec::new();
        let pending = std::mem::take(&mut self.transport.new_window_launchers);
        for (rx, handle) in pending {
            let _ = handle.join();
            if let Ok(outcome) = rx.try_recv() {
                self.apply_new_window_outcome(outcome, &mut errs);
            }
        }
        for err in errs {
            self.notify_error(err);
        }
    }

    /// Starts background voice-activity detection for the currently loaded audio provider if
    /// decoding has finished and results are not yet cached. Never blocks the UI thread (`C-02`, `D-21`).
    fn vad_cache_key(&self, path: &Path) -> String {
        let track_key = self.shell.active_audio_track.unwrap_or(-1);
        format!("{}#track={track_key}", path.display())
    }

    /// Kicks off non-blocking background VAD computation for the currently loaded audio file
    /// when `audio.smart_timing` is enabled and no cached result exists yet.
    pub fn maybe_kickoff_vad_for_audio(&mut self) {
        let Some(path) = self.audio_path.as_ref() else {
            return;
        };
        let key = self.vad_cache_key(path);
        self.kickoff_vad_for_current_audio(key);
    }

    pub(super) fn vad_scan_pending(&self) -> bool {
        self.shell.settings.audio.smart_timing
            && self.transport.vad_scan_rx.is_some()
            && self.vad_cache.segments().is_none()
    }

    fn poll_vad_scan_rx(&mut self) {
        if let Some(rx) = self.transport.vad_scan_rx.take() {
            match rx.try_recv() {
                Ok((key, segs)) => {
                    let pending_key = self.transport.vad_scan_pending_key.take();
                    let matches_current = self.audio.is_some()
                        && self.audio_path.as_ref().is_some_and(|p| {
                            self.vad_cache_key(p) == key
                                || (pending_key.as_deref() == Some(key.as_str())
                                    && !key.contains("#track=")
                                    && p.to_string_lossy() == key)
                        });
                    if matches_current {
                        self.vad_cache.set_ready(key, segs);
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    self.transport.vad_scan_rx = Some(rx);
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.transport.vad_scan_pending_key = None;
                }
            }
        }
    }

    /// Starts background VAD for the currently attached [`AudioProvider`] under `key`.
    pub fn kickoff_vad_for_current_audio(&mut self, key: String) {
        if !self.shell.settings.audio.smart_timing {
            return;
        }
        if self.vad_cache.active_key() == Some(key.as_str())
            || self.transport.vad_scan_pending_key.as_deref() == Some(key.as_str())
        {
            return;
        }
        if self.shell.audio_indexing_progress.is_some() {
            return;
        }
        let Some(audio) = self.audio.as_ref() else {
            return;
        };
        if audio.is_decoding() {
            return;
        }
        let sr = audio.sample_rate();
        let dur_ms = audio.duration_ms();
        if sr == 0 || dur_ms <= 0 {
            return;
        }
        if let Some(reader) = audio.tile_pcm_reader() {
            let (tx, rx) = std::sync::mpsc::channel();
            self.transport.vad_scan_pending_key = Some(key.clone());
            self.transport.vad_scan_rx = Some(rx);
            let _ = std::thread::Builder::new()
                .name("hlouis-vad-scan".to_owned())
                .spawn(move || {
                    if let Some(segs) = scan_vad_segments_chunked(
                        dur_ms,
                        sr,
                        timing_controller::VadConfig::default(),
                        |off, take, buf| reader(off, take, buf),
                    ) {
                        let _ = tx.send((key, segs));
                    }
                });
            return;
        }
        // Fallback for synchronous test/procedural providers without a tile reader:
        if let Some(segs) = scan_vad_segments_chunked(
            dur_ms,
            sr,
            timing_controller::VadConfig::default(),
            |off, take, buf| audio.read_mono_i16(off, take, buf),
        ) {
            self.vad_cache.set_ready(key, segs);
        }
    }

    /// Computes a smart-timed range after `prev_end_ms` using cached VAD speech segments and
    /// Preferences > Audio lead-in/lead-out padding. Returns `None` if smart timing is disabled,
    /// VAD is not yet ready, or no speech segment follows `prev_end_ms`.
    pub fn smart_time_after(&mut self, prev_end_ms: i64) -> Option<TimeRangeMs> {
        if !self.shell.settings.audio.smart_timing {
            return None;
        }
        self.poll_vad_scan_rx();
        self.vad_cache.poll();
        let segs = self.vad_cache.segments()?;
        let dur_ms = self.audio.as_ref().map_or(0, |a| a.duration_ms());
        timing_controller::snap_next_speech_segment(
            segs,
            prev_end_ms,
            self.shell.settings.audio.lead_in_ms,
            self.shell.settings.audio.lead_out_ms,
            dur_ms,
        )
    }

    /// If `line_idx` exists and is currently untimed (`start == 0 && end == 0`), snaps it to the
    /// next speech segment after `prev_end_ms` when smart timing is enabled.
    pub(crate) fn apply_smart_timing_to_untimed_line(&mut self, line_idx: usize, prev_end_ms: i64) {
        let is_untimed = self
            .shell
            .doc
            .script()
            .events_section()
            .and_then(|s| s.get_event(line_idx))
            .is_some_and(|ev| ev.start().as_cs() == 0 && ev.end().as_cs() == 0);
        if !is_untimed {
            return;
        }
        let Some(snapped) = self.smart_time_after(prev_end_ms) else {
            return;
        };
        let new_start = ass_core::AssTime::from_ms_rounded(snapped.start_ms.max(0).cast_unsigned());
        let new_end = ass_core::AssTime::from_ms_rounded(snapped.end_ms.max(0).cast_unsigned());
        let _ = self
            .shell
            .doc
            .amend_time(line_idx, false, "smart timing start", new_start);
        let _ = self
            .shell
            .doc
            .amend_time(line_idx, true, "smart timing end", new_end);
        let _ = self.shell.doc.flush_amend();
        self.sync_times_only_from_doc();
        self.shell.audio.active_selection = timing_controller::TimeRangeMs {
            start_ms: i64::from(new_start.as_cs()) * 10,
            end_ms: i64::from(new_end.as_cs()) * 10,
        };
    }

    /// Cached `(TimeType::Start, TimeType::End)` centisecond frame-boundary tables for
    /// Aegisub-exact Shift Times (Frames) & 0-frame snapping (`B04`).
    pub(crate) fn cached_video_frame_bounds_cs(
        &mut self,
        tc: &Timecodes,
        frame_count: u32,
    ) -> (std::sync::Arc<Vec<u32>>, std::sync::Arc<Vec<u32>>) {
        let count = frame_count.max(1);
        let h = hash_timecodes_for_cache(tc, count);
        if let Some((c_cnt, c_hash, ref start_arc, ref end_arc)) =
            self.transport.cached_frame_bounds
            && c_cnt == count
            && c_hash == h
        {
            return (
                std::sync::Arc::clone(start_arc),
                std::sync::Arc::clone(end_arc),
            );
        }
        let start_vec: Vec<u32> = (0..count)
            .map(|f| tc.frame_to_time_cs(f, TimeType::Start))
            .collect();
        let end_vec: Vec<u32> = (0..count)
            .map(|f| tc.frame_to_time_cs(f, TimeType::End))
            .collect();
        let start_arc = std::sync::Arc::new(start_vec);
        let end_arc = std::sync::Arc::new(end_vec);
        self.transport.cached_frame_bounds = Some((
            count,
            h,
            std::sync::Arc::clone(&start_arc),
            std::sync::Arc::clone(&end_arc),
        ));
        (start_arc, end_arc)
    }
}

fn hash_timecodes_for_cache(tc: &Timecodes, count: u32) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mix = |acc: u64, val: u64| (acc ^ val).wrapping_mul(0x0100_0000_01b3);
    h = mix(h, u64::from(count));
    if let Some((num, den)) = tc.cfr_rational() {
        h = mix(h, 1);
        h = mix(h, num);
        h = mix(h, den);
    } else {
        h = mix(h, 2);
        for f in 0..count {
            h = mix(h, u64::from(tc.frame_to_time_cs(f, TimeType::Exact)));
        }
    }
    h
}

fn write_events_section_header_into(out: &mut String, ev_sec: &ass_core::EventsSection, nl: &str) {
    out.push_str(&ev_sec.header);
    if let Some(ref raw_f) = ev_sec.raw_format_line {
        out.push_str(nl);
        out.push_str(raw_f);
    } else if ev_sec.should_emit_format_if_missing() && !ev_sec.format.is_empty() {
        out.push_str(nl);
        out.push_str("Format: ");
        for (i, col) in ev_sec.format.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            out.push_str(col);
        }
    }
}

fn collect_snippet_hits_for_cs(
    idx_slice: &[(u32, u32, usize)],
    tree: &[u32],
    cap: usize,
    frame_cs: u32,
    stack: &mut Vec<(usize, usize, usize)>,
    hits: &mut Vec<usize>,
) {
    let hi = idx_slice.partition_point(|&(s, _, _)| s <= frame_cs);
    if hi == 0 || cap == 0 || tree.get(1).copied().unwrap_or(0) <= frame_cs {
        return;
    }

    let mut min_start: Option<u32> = None;
    let mut transitive_extra = 0usize;
    stack.clear();
    stack.push((1, 0, cap));
    // Visit `idx_slice[..hi]` in strict descending `(s, ev_idx)` order (right child before left)
    // so `min_start` mirrors `render_ass_snippet_for_time_cs` identically in O((k + extra) log N).
    while let Some((node, l, r)) = stack.pop() {
        let threshold = if transitive_extra < MAX_TRANSITIVE_COLLISION_EXTRA {
            min_start.unwrap_or(frame_cs)
        } else {
            frame_cs
        };
        if l >= hi || tree[node] <= threshold {
            continue;
        }
        if node >= cap {
            let i = node - cap;
            let (s, e, ev_idx) = idx_slice[i];
            if e > frame_cs {
                hits.push(ev_idx);
                min_start = Some(min_start.map_or(s, |ms| ms.min(s)));
            } else if let Some(ms) = min_start
                && e > ms
                && transitive_extra < MAX_TRANSITIVE_COLLISION_EXTRA
            {
                hits.push(ev_idx);
                transitive_extra += 1;
                if s < ms {
                    min_start = Some(s);
                }
            }
        } else {
            let mid = l + (r - l) / 2;
            let left = node * 2;
            // Push `left` without pre-pruning against current `threshold`, because visiting `right`
            // first can lower `min_start` before `left` is popped; `left` is still checked on pop.
            if tree[left] > 0 {
                stack.push((left, l, mid));
            }
            let right = node * 2 + 1;
            if mid < hi && tree[right] > threshold {
                stack.push((right, mid, r));
            }
        }
    }
    hits.sort_unstable();
}

fn hash_kv_section<H: std::hash::Hasher>(kv: &ass_core::KeyValueSection, h: &mut H) {
    use std::hash::Hash;
    kv.header.hash(h);
    kv.entries.len().hash(h);
    for entry in &kv.entries {
        match entry {
            ass_core::KeyValueEntry::KeyValue {
                key,
                separator,
                value,
            } => {
                1u8.hash(h);
                key.hash(h);
                separator.hash(h);
                value.hash(h);
            }
            ass_core::KeyValueEntry::Comment(c) => {
                2u8.hash(h);
                c.hash(h);
            }
            ass_core::KeyValueEntry::Blank => 3u8.hash(h),
            ass_core::KeyValueEntry::Raw(r) => {
                4u8.hash(h);
                r.hash(h);
            }
        }
    }
}

fn hash_snippet_static_parts(script: &ass_core::ScriptFile) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    script.has_bom.hash(&mut h);
    (script.line_ending as u8).hash(&mut h);
    script.sections.len().hash(&mut h);
    for sec in &script.sections {
        match sec {
            ass_core::Section::Preamble(lines) => {
                0u8.hash(&mut h);
                lines.hash(&mut h);
            }
            ass_core::Section::ScriptInfo(info) => {
                1u8.hash(&mut h);
                hash_kv_section(info, &mut h);
            }
            ass_core::Section::AegisubGarbage(kv) => {
                7u8.hash(&mut h);
                hash_kv_section(kv, &mut h);
            }
            ass_core::Section::Styles(styles) => {
                2u8.hash(&mut h);
                styles.header.hash(&mut h);
                styles.raw_format_line.hash(&mut h);
                styles.format.hash(&mut h);
                styles.styles().count().hash(&mut h);
                for st in styles.styles() {
                    st.name().hash(&mut h);
                    st.fontname().hash(&mut h);
                    st.fontsize().to_bits().hash(&mut h);
                    st.primary_colour().hash(&mut h);
                    st.secondary_colour().hash(&mut h);
                    st.outline_colour().hash(&mut h);
                    st.back_colour().hash(&mut h);
                    st.bold().hash(&mut h);
                    st.italic().hash(&mut h);
                    st.underline().hash(&mut h);
                    st.strike_out().hash(&mut h);
                    st.scale_x().to_bits().hash(&mut h);
                    st.scale_y().to_bits().hash(&mut h);
                    st.spacing().to_bits().hash(&mut h);
                    st.angle().to_bits().hash(&mut h);
                    st.border_style().hash(&mut h);
                    st.outline().to_bits().hash(&mut h);
                    st.shadow().to_bits().hash(&mut h);
                    st.alignment().hash(&mut h);
                    st.margin_l().hash(&mut h);
                    st.margin_r().hash(&mut h);
                    st.margin_v().hash(&mut h);
                    st.encoding().hash(&mut h);
                }
            }
            ass_core::Section::Events(ev_sec) => {
                3u8.hash(&mut h);
                ev_sec.header.hash(&mut h);
                ev_sec.raw_format_line.hash(&mut h);
                ev_sec.format.hash(&mut h);
                (ev_sec.raw_format_line.is_none() && ev_sec.should_emit_format_if_missing())
                    .hash(&mut h);
            }
            ass_core::Section::Fonts(raw) => {
                4u8.hash(&mut h);
                raw.header.hash(&mut h);
                raw.lines.hash(&mut h);
            }
            ass_core::Section::Graphics(raw) => {
                5u8.hash(&mut h);
                raw.header.hash(&mut h);
                raw.lines.hash(&mut h);
            }
            ass_core::Section::Unknown(raw) => {
                6u8.hash(&mut h);
                raw.header.hash(&mut h);
                raw.lines.hash(&mut h);
            }
        }
    }
    h.finish()
}

#[inline]
#[must_use]
fn frame_time_ms_to_floor_cs(ms: i64) -> u32 {
    u32::try_from(ms.max(0) / 10).unwrap_or(u32::MAX)
}

#[inline]
fn event_text_override<'a>(
    doc: &'a document::DocumentController,
    visual_drag: &'a crate::visual_tools_bridge::VisualDragSession,
    using_second: bool,
    ev_idx: usize,
    base_text: &'a str,
) -> Option<&'a str> {
    if (!using_second || visual_drag.is_dragging_second())
        && let Some(preview) = visual_drag.preview_text_for(ev_idx)
        && preview != base_text
    {
        return Some(preview);
    }
    doc.effective_event_text(ev_idx)
        .filter(|&eff| eff != base_text)
}

fn build_composite_patch_script_with<'a>(
    script: &'a ass_core::ScriptFile,
    frame_cs: u32,
    mut override_for: impl FnMut(usize, &'a str) -> Option<&'a str>,
) -> ass_core::ScriptFile {
    let mut sections = Vec::with_capacity(script.sections.len());
    for sec in &script.sections {
        match sec {
            ass_core::Section::ScriptInfo(_) | ass_core::Section::Styles(_) => {
                sections.push(sec.clone());
            }
            ass_core::Section::Events(ev_sec) => {
                let mut filtered = ass_core::EventsSection::new(ev_sec.header.clone());
                filtered.format.clone_from(&ev_sec.format);
                filtered.raw_format_line.clone_from(&ev_sec.raw_format_line);
                for (idx, ev) in ev_sec.events().enumerate() {
                    if ev.kind() == ass_core::EventKind::Comment {
                        continue;
                    }
                    let s = ev.start().as_cs();
                    let e = ev.end().as_cs();
                    if s <= frame_cs && frame_cs < e {
                        let mut cloned = ev.clone();
                        if let Some(ov) = override_for(idx, ev.text()) {
                            cloned.set_text(ov.to_owned());
                        }
                        filtered.push_event(cloned);
                    }
                }
                sections.push(ass_core::Section::Events(filtered));
            }
            ass_core::Section::Preamble(_)
            | ass_core::Section::AegisubGarbage(_)
            | ass_core::Section::Fonts(_)
            | ass_core::Section::Graphics(_)
            | ass_core::Section::Unknown(_) => {}
        }
    }
    ass_core::ScriptFile {
        line_ending: script.line_ending,
        line_endings: None,
        has_bom: script.has_bom,
        trailing_newline: false,
        sections,
    }
}

fn scan_vad_segments_chunked(
    dur_ms: i64,
    sr: u32,
    cfg: timing_controller::VadConfig,
    mut read_fn: impl FnMut(usize, usize, &mut Vec<i16>),
) -> Option<Vec<timing_controller::SpeechSegment>> {
    if sr == 0 || dur_ms <= 0 {
        return None;
    }
    let mut probe = Vec::with_capacity(16);
    read_fn(0, 16, &mut probe);
    if probe.is_empty() {
        return None;
    }
    let cfg = cfg.sanitized();
    let stride = (sr / 16_000).max(1) as usize;
    let eff_sr = (sr / u32::try_from(stride).unwrap_or(1)).max(1);
    let win_ms_len = 60_000i64;
    let overlap_ms = (cfg.min_speech_ms + cfg.merge_gap_ms + 1_000).clamp(2_000, 10_000);
    let step_ms = win_ms_len - overlap_ms;
    let max_win_mono = usize::try_from(win_ms_len)
        .unwrap_or(60_000)
        .saturating_mul(usize::try_from(eff_sr).unwrap_or(16_000))
        / 1000
        + 16;
    let mut win_mono = Vec::with_capacity(max_win_mono);
    let mut chunk = Vec::with_capacity(65_536);
    let mut merged: Vec<timing_controller::SpeechSegment> = Vec::new();
    let mut win_start_ms = 0i64;

    while win_start_ms < dur_ms {
        let win_end_ms = (win_start_ms + win_ms_len).min(dur_ms);
        let win_dur_ms = win_end_ms - win_start_ms;
        let sample_start = usize::try_from(
            u64::try_from(win_start_ms)
                .unwrap_or(0)
                .saturating_mul(u64::from(sr))
                / 1000,
        )
        .unwrap_or(usize::MAX);
        let win_samples = usize::try_from(
            u64::try_from(win_dur_ms)
                .unwrap_or(0)
                .saturating_mul(u64::from(sr))
                / 1000,
        )
        .unwrap_or(0);
        win_mono.clear();
        let mut offset = 0usize;
        let mut phase = 0usize;
        while offset < win_samples {
            let take = (win_samples - offset).min(65_536);
            chunk.clear();
            read_fn(sample_start.saturating_add(offset), take, &mut chunk);
            if chunk.is_empty() {
                break;
            }
            if stride == 1 {
                win_mono.extend_from_slice(&chunk);
            } else if phase < chunk.len() {
                win_mono.extend(chunk[phase..].iter().copied().step_by(stride));
                let rem = (chunk.len() - phase) % stride;
                phase = if rem == 0 { 0 } else { stride - rem };
            } else {
                phase -= chunk.len();
            }
            offset += chunk.len();
        }
        if !win_mono.is_empty() {
            let local_segs = timing_controller::detect_speech_segments_i16(&win_mono, eff_sr, cfg);
            for seg in local_segs {
                let start_ms = seg.start_ms.saturating_add(win_start_ms).clamp(0, dur_ms);
                let end_ms = seg
                    .end_ms
                    .saturating_add(win_start_ms)
                    .clamp(start_ms, dur_ms);
                if end_ms <= start_ms {
                    continue;
                }
                if let Some(last) = merged.last_mut()
                    && start_ms <= last.end_ms.saturating_add(cfg.merge_gap_ms)
                {
                    if end_ms > last.end_ms {
                        last.end_ms = end_ms;
                    }
                    continue;
                }
                merged.push(timing_controller::SpeechSegment { start_ms, end_ms });
            }
        }
        if win_end_ms >= dur_ms {
            break;
        }
        win_start_ms = win_start_ms.saturating_add(step_ms);
    }
    Some(merged)
}

fn serialize_ass_with_override<'a>(
    script: &'a ass_core::ScriptFile,
    mut override_for: impl FnMut(usize, &'a str) -> Option<&'a str>,
) -> String {
    let ev_cap = script
        .events_section()
        .map_or(0, ass_core::EventsSection::event_count)
        .saturating_mul(148);
    let mut out = String::with_capacity(ev_cap + 1024);
    if script.has_bom {
        out.push('\u{FEFF}');
    }
    let nl = script.line_ending.as_str();
    let mut started = false;
    let mut push_nl = |buf: &mut String| {
        if started {
            buf.push_str(nl);
        }
        started = true;
    };

    for sec in &script.sections {
        match sec {
            ass_core::Section::Events(ev_sec) => {
                push_nl(&mut out);
                out.push_str(&ev_sec.header);
                for entry in ev_sec.pre_format_entries() {
                    push_nl(&mut out);
                    match entry {
                        ass_core::EventEntry::Event(ev) => {
                            ass_core::serializer::write_event_line_into(
                                &mut out,
                                ev,
                                None,
                                &ev_sec.format,
                            );
                        }
                        ass_core::EventEntry::Comment(raw) | ass_core::EventEntry::Raw(raw) => {
                            out.push_str(raw);
                        }
                        ass_core::EventEntry::Blank => {}
                    }
                }
                if let Some(ref raw_fmt) = ev_sec.raw_format_line {
                    push_nl(&mut out);
                    out.push_str(raw_fmt);
                } else if ev_sec.should_emit_format_if_missing() && !ev_sec.format.is_empty() {
                    push_nl(&mut out);
                    out.push_str("Format: ");
                    for (i, col) in ev_sec.format.iter().enumerate() {
                        if i > 0 {
                            out.push_str(", ");
                        }
                        out.push_str(col);
                    }
                }
                let mut logical = 0usize;
                for entry in ev_sec.entries() {
                    push_nl(&mut out);
                    match entry {
                        ass_core::EventEntry::Event(ev) => {
                            let ov = override_for(logical, ev.text());
                            ass_core::serializer::write_event_line_into(
                                &mut out,
                                ev,
                                ov,
                                &ev_sec.format,
                            );
                            logical += 1;
                        }
                        ass_core::EventEntry::Comment(raw) | ass_core::EventEntry::Raw(raw) => {
                            out.push_str(raw);
                        }
                        ass_core::EventEntry::Blank => {}
                    }
                }
            }
            other => {
                let single = ass_core::ScriptFile {
                    line_ending: script.line_ending,
                    line_endings: None,
                    has_bom: false,
                    trailing_newline: false,
                    sections: vec![other.clone()],
                };
                let sec_str = serialize_ass(&single);
                if !sec_str.is_empty() {
                    push_nl(&mut out);
                    out.push_str(&sec_str);
                }
            }
        }
    }
    if script.trailing_newline && started {
        out.push_str(nl);
    }
    out
}

#[cfg(test)]
mod debounce_tests {
    use super::*;
    use crate::build_demo_script;
    use crate::media::{DummyVideoProvider, VideoProvider};
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    };

    struct ManualClock(AtomicU64);
    impl Clock for ManualClock {
        fn now_ns(&self) -> u64 {
            self.0.load(Ordering::Relaxed)
        }
    }

    struct DelayedAudio {
        duration_ms: Arc<AtomicU64>,
        played: Arc<Mutex<Vec<TimeRangeMs>>>,
    }

    impl crate::media::AudioProvider for DelayedAudio {
        fn sample_rate(&self) -> u32 {
            48_000
        }
        fn channels(&self) -> u16 {
            1
        }
        fn duration_ms(&self) -> i64 {
            i64::try_from(self.duration_ms.load(Ordering::Relaxed)).expect("test duration")
        }
        fn read_mono_i16(&self, _: usize, _: usize, _: &mut Vec<i16>) {}
        fn query_peaks_into(&self, _: i64, _: i64, _: usize, _: &mut Vec<audio_peaks::PeakBucket>) {
        }
        fn play(&mut self, start_ms: i64, end_ms: i64) {
            self.played
                .lock()
                .expect("play calls")
                .push(TimeRangeMs { start_ms, end_ms });
        }
    }

    #[test]
    fn early_audio_play_waits_for_pcm_and_stop_cancels_it() {
        let mut app = EditorApp::new_without_demo_media(build_demo_script(1));
        let clock = ManualClock(AtomicU64::new(0));
        let played = Arc::new(Mutex::new(Vec::new()));
        let duration_ms = Arc::new(AtomicU64::new(0));
        app.audio = Some(Box::new(DelayedAudio {
            duration_ms: Arc::clone(&duration_ms),
            played: Arc::clone(&played),
        }));
        app.play_range(25, 1000, &clock);
        assert!(played.lock().expect("play calls").is_empty());
        app.stop_playback();
        duration_ms.store(2_000, Ordering::Relaxed);
        app.handle_media_event(MediaEvent::AudioReady { duration_ms: 2_000 });
        assert!(played.lock().expect("play calls").is_empty());

        duration_ms.store(0, Ordering::Relaxed);
        app.play_range(250, 1_000, &clock);
        duration_ms.store(2_000, Ordering::Relaxed);
        app.handle_media_event(MediaEvent::AudioReady { duration_ms: 2_000 });
        assert_eq!(
            *played.lock().expect("play calls"),
            [TimeRangeMs {
                start_ms: 250,
                end_ms: 1_000
            }]
        );
    }

    struct PrewarmSpyAudio {
        duration_ms: i64,
        prewarm_requests: Arc<Mutex<Vec<i64>>>,
    }

    impl crate::media::AudioProvider for PrewarmSpyAudio {
        fn sample_rate(&self) -> u32 {
            48_000
        }
        fn channels(&self) -> u16 {
            2
        }
        fn duration_ms(&self) -> i64 {
            self.duration_ms
        }
        fn read_mono_i16(&self, _: usize, _: usize, _: &mut Vec<i16>) {}
        fn query_peaks_into(&self, _: i64, _: i64, _: usize, _: &mut Vec<audio_peaks::PeakBucket>) {
        }
        fn play(&mut self, _: i64, _: i64) {}
        fn request_spectrum_audio(&self, center_ms: i64) {
            self.prewarm_requests
                .lock()
                .expect("prewarm lock")
                .push(center_ms);
        }
    }

    #[test]
    fn audio_ready_syncs_row1_selection_scroll_and_prewarms_decode() {
        let raw = "[Script Info]\nScriptType: v4.00+\n\n[Events]\n\
                   Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
                   Dialogue: 0,0:00:58.52,0:00:58.87,Default,,0,0,0,,Line one\n\
                   Dialogue: 0,0:01:05.00,0:01:07.00,Default,,0,0,0,,Line two\n";
        let mut app = EditorApp::new_without_demo_media(ass_core::parse_ass(raw).value);
        let prewarm_requests = Arc::new(Mutex::new(Vec::new()));
        app.audio = Some(Box::new(PrewarmSpyAudio {
            duration_ms: 120_000,
            prewarm_requests: Arc::clone(&prewarm_requests),
        }));
        // Simulate a prior frame having synced Row 1 before Audio -> Open Audio finished.
        app.transport.last_active_line = Some(0);
        prewarm_requests.lock().expect("prewarm lock").clear();

        app.handle_media_event(MediaEvent::AudioReady {
            duration_ms: 120_000,
        });

        assert_eq!(
            app.shell.audio.active_selection,
            TimeRangeMs {
                start_ms: 58_520,
                end_ms: 58_870,
            },
            "AudioReady must re-sync active_selection to Row 1 instead of staying at 0..2000"
        );
        let vis = app.shell.audio.viewport.visible_range_ms();
        assert!(
            vis.start_ms <= 58_520 && vis.end_ms >= 58_870,
            "AudioReady with auto_scroll must scroll Row 1 into view: {vis:?}"
        );
        assert_eq!(
            *prewarm_requests.lock().expect("prewarm lock"),
            vec![58_520],
            "AudioReady must immediately pre-warm PriorityDecode at Row 1 start"
        );

        // Stepping to Row 2 via grid/frame tick also pre-warms Row 2 start.
        app.select_line(1);
        let ctx = egui::Context::default();
        let clock = ManualClock(AtomicU64::new(0));
        app.media_post_show(&ctx, &clock);
        assert_eq!(
            app.shell.audio.active_selection,
            TimeRangeMs {
                start_ms: 65_000,
                end_ms: 67_000,
            }
        );
        assert_eq!(
            prewarm_requests
                .lock()
                .expect("prewarm lock")
                .last()
                .copied(),
            Some(65_000)
        );
    }

    struct ActivitySpyVideo {
        inner: DummyVideoProvider,
        calls: Arc<AtomicU64>,
    }

    impl crate::media::VideoProvider for ActivitySpyVideo {
        fn width(&self) -> u32 {
            self.inner.width()
        }
        fn height(&self) -> u32 {
            self.inner.height()
        }
        fn frame_count(&self) -> u32 {
            self.inner.frame_count()
        }
        fn keyframes(&self) -> &[u32] {
            self.inner.keyframes()
        }
        fn timecodes(&self) -> &Timecodes {
            self.inner.timecodes()
        }
        fn request_frame(&mut self, frame: u32) {
            self.inner.request_frame(frame);
        }
        fn frame_rgba(&self, frame: u32) -> Option<&[u8]> {
            self.inner.frame_rgba(frame)
        }
        fn note_activity(&mut self) {
            self.calls.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn activity_notifications_cover_typing_pointer_and_playback_with_100ms_debounce() {
        let mut app = EditorApp::new_without_demo_media(build_demo_script(1));
        let calls = Arc::new(AtomicU64::new(0));
        app.video = Box::new(ActivitySpyVideo {
            inner: DummyVideoProvider::new(16, 16, 100, 10),
            calls: Arc::clone(&calls),
        });
        app.shell.video_indexing_progress = Some("50%".to_owned());
        let clock = ManualClock(AtomicU64::new(1_000_000_000));
        let ctx = egui::Context::default();

        // Typing event fires immediately.
        let mut raw = egui::RawInput::default();
        raw.events.push(egui::Event::Text("a".to_owned()));
        ctx.run_ui(raw, |_| {}).textures_delta.clear();
        app.media_post_show(&ctx, &clock);
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        // Pointer move 50 ms later is debounced.
        clock.0.store(1_050_000_000, Ordering::Relaxed);
        let mut raw = egui::RawInput::default();
        raw.events
            .push(egui::Event::PointerMoved(egui::Pos2::new(10.0, 20.0)));
        ctx.run_ui(raw, |_| {}).textures_delta.clear();
        app.media_post_show(&ctx, &clock);
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        // Pointer move 100 ms after first notification fires again.
        clock.0.store(1_100_000_000, Ordering::Relaxed);
        let mut raw = egui::RawInput::default();
        raw.events
            .push(egui::Event::PointerMoved(egui::Pos2::new(12.0, 20.0)));
        ctx.run_ui(raw, |_| {}).textures_delta.clear();
        app.media_post_show(&ctx, &clock);
        assert_eq!(calls.load(Ordering::Relaxed), 2);

        // Quiet frame with no input and not playing does not fire.
        clock.0.store(1_300_000_000, Ordering::Relaxed);
        ctx.run_ui(egui::RawInput::default(), |_| {})
            .textures_delta
            .clear();
        app.media_post_show(&ctx, &clock);
        assert_eq!(calls.load(Ordering::Relaxed), 2);

        // Audio playback keeps activity alive every 100 ms even without UI events.
        app.transport.audio_running = true;
        clock.0.store(1_400_000_000, Ordering::Relaxed);
        ctx.run_ui(egui::RawInput::default(), |_| {})
            .textures_delta
            .clear();
        app.media_post_show(&ctx, &clock);
        assert_eq!(calls.load(Ordering::Relaxed), 3);
    }

    struct SpyVideo {
        inner: DummyVideoProvider,
        pushed: Arc<Mutex<Vec<String>>>,
    }
    impl VideoProvider for SpyVideo {
        fn width(&self) -> u32 {
            self.inner.width()
        }
        fn height(&self) -> u32 {
            self.inner.height()
        }
        fn frame_count(&self) -> u32 {
            self.inner.frame_count()
        }
        fn timecodes(&self) -> &Timecodes {
            self.inner.timecodes()
        }
        fn keyframes(&self) -> &[u32] {
            self.inner.keyframes()
        }
        fn request_frame(&mut self, frame: u32) {
            self.inner.request_frame(frame);
        }
        fn set_subtitles(&mut self, ass_text: String) {
            if let Ok(mut g) = self.pushed.lock() {
                g.push(ass_text);
            }
        }
        fn poll(&mut self, out: &mut Vec<MediaEvent>) {
            self.inner.poll(out);
        }
        fn frame_rgba(&self, frame: u32) -> Option<&[u8]> {
            self.inner.frame_rgba(frame)
        }
    }

    #[test]
    fn debounced_typing_updates_video_preview_within_100ms() {
        let mut app = EditorApp::new(build_demo_script(300));
        let pushed = Arc::new(Mutex::new(Vec::new()));
        app.video = Box::new(SpyVideo {
            inner: DummyVideoProvider::new(320, 180, 24_000, 120),
            pushed: Arc::clone(&pushed),
        });
        let clock = ManualClock(AtomicU64::new(0));
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::Vec2::new(1280.0, 800.0),
            )),
            ..Default::default()
        };

        // Initial frame pushes the initial script immediately.
        ctx.run_ui(raw.clone(), |ui| app.show(ui, &clock))
            .textures_delta
            .clear();
        let initial_pushes = pushed.lock().map_or(0, |g| g.len());
        assert_eq!(initial_pushes, 1);

        // Keystroke at t = 10 ms on a 300-line script pushes immediately via current-frame snippet.
        clock.0.store(10_000_000, Ordering::Relaxed);
        let _ = app.shell.doc.amend_text(0, "typing", "Preview check 100ms");
        ctx.run_ui(raw, |ui| app.show(ui, &clock))
            .textures_delta
            .clear();
        let guard = pushed.lock().expect("lock");
        assert_eq!(guard.len(), 2);
        assert!(
            guard[1].contains("Preview check 100ms"),
            "video subtitle preview did not receive typed text immediately"
        );
    }

    #[derive(Debug, PartialEq, Eq)]
    enum VideoCall {
        SeekAndPresent(u32),
        SetPlaying(bool),
        SetPlaybackSubtitles {
            reuse: bool,
            edit: Option<(usize, String)>,
        },
        SetSubtitlesWithEpoch(u64),
    }

    struct OrderedSpyVideo {
        inner: DummyVideoProvider,
        calls: Arc<Mutex<Vec<VideoCall>>>,
        playback_responses: Arc<Mutex<std::collections::VecDeque<bool>>>,
    }

    impl VideoProvider for OrderedSpyVideo {
        fn width(&self) -> u32 {
            self.inner.width()
        }
        fn height(&self) -> u32 {
            self.inner.height()
        }
        fn frame_count(&self) -> u32 {
            self.inner.frame_count()
        }
        fn timecodes(&self) -> &keyframes::Timecodes {
            self.inner.timecodes()
        }
        fn keyframes(&self) -> &[u32] {
            self.inner.keyframes()
        }
        fn is_keyframe(&self, frame: u32) -> bool {
            self.inner.is_keyframe(frame)
        }
        fn revision(&self, frame: u32) -> u64 {
            self.inner.revision(frame)
        }
        fn frame_rgba(&self, frame: u32) -> Option<&[u8]> {
            self.inner.frame_rgba(frame)
        }
        fn seek_and_present_frame(&mut self, frame: u32) {
            self.calls
                .lock()
                .expect("lock")
                .push(VideoCall::SeekAndPresent(frame));
            self.inner.seek_and_present_frame(frame);
        }
        fn set_playing(&mut self, playing: bool) {
            self.calls
                .lock()
                .expect("lock")
                .push(VideoCall::SetPlaying(playing));
            self.inner.set_playing(playing);
        }
        fn set_playback_subtitles(
            &mut self,
            _script: &ass_core::ScriptFile,
            edit: Option<(usize, &str)>,
            reuse: bool,
        ) -> bool {
            self.calls
                .lock()
                .expect("lock")
                .push(VideoCall::SetPlaybackSubtitles {
                    reuse,
                    edit: edit.map(|(i, s)| (i, s.to_owned())),
                });
            self.playback_responses
                .lock()
                .expect("lock")
                .pop_front()
                .unwrap_or(false)
        }
        fn set_subtitles_with_epoch(&mut self, ass_text: String, epoch: u64) {
            self.calls
                .lock()
                .expect("lock")
                .push(VideoCall::SetSubtitlesWithEpoch(epoch));
            self.inner.set_subtitles_with_epoch(ass_text, epoch);
        }
    }

    #[test]
    fn playback_start_pushes_subtitles_before_seek_and_new_script_invalidates_transport() {
        let mut app = EditorApp::new(build_demo_script(100));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let playback_responses = Arc::new(Mutex::new(std::collections::VecDeque::from([
            true, false, true,
        ])));
        app.video = Box::new(OrderedSpyVideo {
            inner: DummyVideoProvider::new(320, 180, 24_000, 120),
            calls: Arc::clone(&calls),
            playback_responses: Arc::clone(&playback_responses),
        });
        let clock = ManualClock(AtomicU64::new(0));
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::Vec2::new(1280.0, 800.0),
            )),
            ..Default::default()
        };

        // Initial paused frame pushes full script.
        ctx.run_ui(raw.clone(), |ui| app.show(ui, &clock))
            .textures_delta
            .clear();
        // Edit while paused (>64 lines -> pushes snippet, renderer_has_full_script = false).
        let _ = app.shell.doc.amend_text(0, "typing", "edited");
        ctx.run_ui(raw.clone(), |ui| app.show(ui, &clock))
            .textures_delta
            .clear();
        calls.lock().expect("lock").clear();

        // Start playback: full subtitles must be pushed BEFORE SeekAndPresent and SetPlaying(true).
        app.play_range(0, 1_000, &clock);
        ctx.run_ui(raw.clone(), |ui| app.show(ui, &clock))
            .textures_delta
            .clear();
        {
            let guard = calls.lock().expect("lock");
            let pos_sub = guard
                .iter()
                .position(|c| matches!(c, VideoCall::SetPlaybackSubtitles { .. }))
                .expect("SetPlaybackSubtitles called");
            let pos_seek = guard
                .iter()
                .position(|c| matches!(c, VideoCall::SeekAndPresent(_)))
                .expect("SeekAndPresent called");
            let pos_play = guard
                .iter()
                .position(|c| matches!(c, VideoCall::SetPlaying(true)))
                .expect("SetPlaying(true) called");
            assert!(pos_sub < pos_seek && pos_sub < pos_play);
        }

        // Next edit falls back to set_subtitles_with_epoch (returns false), clearing reuse.
        let _ = app.shell.doc.amend_text(0, "typing", "edited2");
        ctx.run_ui(raw.clone(), |ui| app.show(ui, &clock))
            .textures_delta
            .clear();
        // Subsequent edit returns true again and must pass reuse == false.
        let _ = app.shell.doc.amend_text(0, "typing", "edited3");
        ctx.run_ui(raw.clone(), |ui| app.show(ui, &clock))
            .textures_delta
            .clear();
        {
            let guard = calls.lock().expect("lock");
            let last_pb = guard
                .iter()
                .rev()
                .find_map(|c| match c {
                    VideoCall::SetPlaybackSubtitles { reuse, .. } => Some(*reuse),
                    _ => None,
                })
                .expect("last playback sub call");
            assert!(
                !last_pb,
                "reuse must be false after fallback to set_subtitles_with_epoch"
            );
        }

        // Un-flushed amend on non-active line is included in render_ass_text.
        let _ = app.shell.doc.amend_text(1, "typing", "non_active_edit");
        assert!(app.render_ass_text().contains("non_active_edit"));

        // Replacing script via new_script() invalidates transport so the new script is pushed.
        calls.lock().expect("lock").clear();
        app.new_script();
        ctx.run_ui(raw, |ui| app.show(ui, &clock))
            .textures_delta
            .clear();
        assert!(
            calls.lock().expect("lock").iter().any(|c| matches!(
                c,
                VideoCall::SetPlaybackSubtitles { reuse: false, .. }
                    | VideoCall::SetSubtitlesWithEpoch(_)
            )),
            "new_script() did not push fresh subtitles to video provider"
        );
    }

    #[test]
    fn fast_snippet_matches_plain_snippet_and_respects_half_open_end() {
        let mut app = EditorApp::new_without_demo_media(build_demo_script(200));
        let _ = app.shell.doc.amend_text(1, "typing", "Amended line one");
        for t_cs in [0u32, 5, 100, 180, 500, 999] {
            let plain = app.render_ass_snippet_for_time_cs(t_cs);
            let (fast, is_full) = app.build_fast_snippet_for_time_cs(t_cs);
            assert!(!is_full);
            assert_eq!(
                fast, plain,
                "fast snippet differed from plain snippet at {t_cs} cs"
            );
        }
    }

    #[test]
    fn dummy_video_provider_rejects_duplicate_subtitle_epoch() {
        let mut vp = DummyVideoProvider::new(64, 64, 24_000, 24);
        vp.set_subtitles("fresh".to_owned());
        assert_eq!(vp.last_subtitle_epoch(), 1);
        vp.set_subtitles_with_epoch("stale".to_owned(), 1);
        assert_eq!(vp.last_subtitles(), "fresh");
    }

    type OpenedAudio = (std::path::PathBuf, i32, u32);
    #[derive(Default)]
    struct FastAudioProbe {
        opened: Arc<Mutex<Vec<OpenedAudio>>>,
        budget: u32,
    }

    impl crate::media::MediaFactory for FastAudioProbe {
        fn open_video(
            &mut self,
            _: &Path,
            _: &egui::Context,
            _: String,
        ) -> Result<Box<dyn VideoProvider>, String> {
            Ok(Box::new(DummyVideoProvider::new(64, 64, 25, 20)))
        }
        fn open_audio(
            &mut self,
            path: &Path,
            ctx: &egui::Context,
        ) -> Result<Box<dyn crate::media::AudioProvider>, String> {
            self.open_audio_track(path, -1, ctx)
        }
        fn supports_fast_header_audio_probe(&self) -> bool {
            true
        }
        fn populates_audio_tracks_async(&self) -> bool {
            true
        }
        fn set_audio_cache_ram_mb(&mut self, mb: u32) {
            self.budget = mb;
        }
        fn list_audio_tracks(
            &self,
            path: &Path,
        ) -> Result<Vec<crate::media::AudioTrackEntry>, String> {
            let count = match path.to_str() {
                Some("silent.mkv") => 0,
                Some("mono.wav") => 1,
                _ => 2,
            };
            Ok((0..count)
                .map(|i| crate::media::AudioTrackEntry {
                    stream_index: i + 3,
                    label: format!("Track {i}"),
                    channels: 2,
                    sample_rate: 48_000,
                    codec: "aac".into(),
                    language: "jpn".into(),
                    title: String::new(),
                    is_default: i == 1,
                })
                .collect())
        }
        fn open_audio_track(
            &mut self,
            path: &Path,
            track: i32,
            _: &egui::Context,
        ) -> Result<Box<dyn crate::media::AudioProvider>, String> {
            self.opened
                .lock()
                .unwrap()
                .push((path.to_owned(), track, self.budget));
            Ok(Box::new(crate::media::WavAudioProvider::synthetic(
                250, 48_000,
            )))
        }
    }

    fn jump_to_speech(app: &mut EditorApp) {
        app.shell.execute_command("timing/jump_to_next_speech");
        app.handle_pending_commands(&egui::Context::default(), &ManualClock(AtomicU64::new(0)));
        assert_eq!(app.shell.pending_commands, Vec::<String>::new());
    }

    #[test]
    fn w21_vad_pending_feedback_distinguishes_silence_and_never_retimes_an_insert() {
        let mut app = EditorApp::new_without_demo_media(build_demo_script(1));
        app.shell.settings.audio.smart_timing = true;
        app.shell.set_locale(i18n_catalog::Locale::Vi);
        app.audio_path = Some("waiting.wav".into());
        app.audio = Some(Box::new(crate::media::WavAudioProvider::synthetic(
            10_000, 48_000,
        )));
        let key = app.vad_cache_key(app.audio_path.as_ref().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        app.transport.vad_scan_rx = Some(rx);
        app.transport.vad_scan_pending_key = Some(key.clone());
        jump_to_speech(&mut app);
        assert!(
            app.shell.status_message.contains("Đang dò"),
            "{}",
            app.shell.status_message
        );
        assert_eq!(app.shell.doc.undo_len(), 0);

        let insert = "subtitle/insert/after/smart";
        for (enabled, command) in [
            (false, insert),
            (true, "subtitle/insert/after"),
            (true, insert),
        ] {
            app.shell.status_message.clear();
            app.shell.settings.audio.smart_timing = enabled;
            app.execute_command(command).unwrap();
            assert_eq!(
                app.shell.status_message.contains("Đang dò"),
                enabled && command == insert
            );
        }
        let before = serialize_ass(app.shell.doc.script());
        let edits = app.shell.doc.undo_len();
        tx.send((key, vec![])).unwrap();
        jump_to_speech(&mut app);
        assert!(app.shell.status_message.contains("Không tìm thấy"));
        assert_eq!(serialize_ass(app.shell.doc.script()), before);
        assert_eq!(app.shell.doc.undo_len(), edits);
        app.execute_command(insert).unwrap();
        assert!(!app.shell.status_message.contains("Đang dò"));
    }

    #[test]
    fn w21_vad_first_multiselect_aligns_both_rows_in_one_undo() {
        let mut app = EditorApp::new_without_demo_media(build_demo_script(2));
        app.shell
            .attach_audio(6_000, TimelineMarkerIndex::new(vec![], vec![]));
        app.shell.doc.set_selection(Some(0), &[0, 1]);
        let before = serialize_ass(app.shell.doc.script());
        app.vad_cache.set_ready(
            "speech".into(),
            vec![
                timing_controller::SpeechSegment {
                    start_ms: 1230,
                    end_ms: 2100,
                },
                timing_controller::SpeechSegment {
                    start_ms: 3650,
                    end_ms: 4500,
                },
            ],
        );
        jump_to_speech(&mut app);
        assert_eq!(app.shell.doc.undo_len(), 1);
        assert_eq!(app.shell.grid.model.row_timing(0).start_cs, 120);
        assert_eq!(app.shell.grid.model.row_timing(1).start_cs, 360);
        app.shell.doc.undo().unwrap();
        assert_eq!(serialize_ass(app.shell.doc.script()), before);
    }

    #[test]
    fn w21_vad_source_switch_never_reuses_old_speech_for_alignment() {
        let ctx = egui::Context::default();
        let mut app = EditorApp::new_without_demo_media(build_demo_script(2));
        app.factory = Some(Box::new(FastAudioProbe::default()));
        app.open_audio(Path::new("multi.mkv"), &ctx).unwrap();
        app.select_audio_track(4, &ctx).unwrap();
        for change in ["track", "file", "close"] {
            app.handle_audio_ready(250);
            app.shell.doc.set_selection(Some(0), &[0]);
            app.vad_cache.set_ready(
                app.vad_cache_key(app.audio_path.as_ref().unwrap()),
                vec![timing_controller::SpeechSegment {
                    start_ms: 120,
                    end_ms: 190,
                }],
            );
            jump_to_speech(&mut app);
            assert_eq!(app.shell.audio.vad_segments.len(), 1);
            match change {
                "track" => app.select_audio_track(3, &ctx).unwrap(),
                "file" => app.open_audio(Path::new("mono.wav"), &ctx).unwrap(),
                _ => app.close_audio(),
            }
            if app.audio.is_some() {
                app.handle_audio_ready(250);
            }
            app.shell.doc.set_selection(Some(0), &[0, 1]);
            jump_to_speech(&mut app);
            assert_eq!(
                app.shell.doc.undo_len(),
                0,
                "{change}: stale timing committed"
            );
            assert!(app.shell.audio.vad_segments.is_empty(), "{change}");
        }
    }

    #[test]
    fn w19_explicit_audio_choose_before_decoding_preserves_old_source_until_confirm() {
        let mut app = EditorApp::new_without_demo_media(build_demo_script(2));
        let f = FastAudioProbe::default();
        let opened = Arc::clone(&f.opened);
        app.factory = Some(Box::new(f));
        let ctx = egui::Context::default();
        let clk = ManualClock(AtomicU64::new(0));
        app.open_audio(Path::new("mono.wav"), &ctx).unwrap();
        app.open_any(Path::new("secondary.mka"), &ctx).unwrap();
        assert_eq!(opened.lock().unwrap().len(), 1);
        assert_eq!(
            app.shell.dialogs.open,
            Some(ui_dialogs::ActiveDialog::ChooseAudioTrack)
        );
        assert_eq!(app.shell.dialogs.choose_audio_track.selected_idx, 1);
        app.run_host_command("dialog/choose_audio/cancel", &ctx, &clk)
            .unwrap();
        assert_eq!(app.audio_path.as_deref(), Some(Path::new("mono.wav")));
        app.open_audio(Path::new("secondary.mka"), &ctx).unwrap();
        app.shell.settings.audio.cache_ram_mb = 217;
        app.shell.pending_audio_track_select = Some(3);
        app.run_host_command("dialog/choose_audio/confirm", &ctx, &clk)
            .unwrap();
        assert_eq!(opened.lock().unwrap()[1], ("secondary.mka".into(), 3, 217));
        assert_eq!(app.shell.audio_tracks.len(), 2);
        assert_eq!(app.audio_path.as_deref(), Some(Path::new("secondary.mka")));
    }

    #[test]
    fn w23_core01_host_save_on_clean_untitled_does_not_open_save_as() {
        struct FixturePicker(std::path::PathBuf);
        impl crate::media::FileDialogs for FixturePicker {
            fn pick_file(&mut self, _kind: crate::media::PickKind) -> Option<std::path::PathBuf> {
                None
            }
            fn pick_save(&mut self, _name: &str) -> Option<std::path::PathBuf> {
                Some(self.0.clone())
            }
        }
        let dir = tempfile::tempdir().expect("QA fixture");
        let target = dir.path().join("must-not-save.ass");
        let mut app = EditorApp::new_without_demo_media(build_demo_script(1));
        app.file_dialogs = Some(Box::new(FixturePicker(target.clone())));
        assert!(!app.shell.can_save_subtitles());
        app.run_host_command(
            "subtitle/save",
            &egui::Context::default(),
            &ManualClock(AtomicU64::new(0)),
        )
        .expect("clean command is a no-op");
        assert!(!target.exists(), "clean Untitled must not ask to Save As");
        assert!(app.current_path.is_none());
    }

    #[test]
    fn w23_core01_host_save_on_clean_named_does_not_change_bytes_or_mtime() {
        let dir = tempfile::tempdir().expect("QA fixture");
        let target = dir.path().join("named.ass");
        let mut app = EditorApp::new_without_demo_media(build_demo_script(1));
        app.shell.settings.paths.autosave_dir =
            dir.path().join("autosaves").to_string_lossy().into_owned();
        app.apply_settings_to_shell();
        app.save_as(&target)
            .expect("write only the original fixture");
        let original = std::fs::read(&target).expect("read fixture");
        std::fs::OpenOptions::new()
            .write(true)
            .open(&target)
            .expect("open fixture")
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_hours(472_225))
            .expect("control mtime");
        app.open_file(&target)
            .expect("reload with controlled disk version");
        app.flush_pending_post_open();
        let stamp = std::fs::metadata(&target)
            .expect("named fixture")
            .modified()
            .expect("mtime");
        assert!(!app.shell.can_save_subtitles());
        app.run_host_command(
            "subtitle/save",
            &egui::Context::default(),
            &ManualClock(AtomicU64::new(0)),
        )
        .expect("clean command is a no-op");
        assert_eq!(std::fs::read(&target).expect("read unchanged"), original);
        assert_eq!(
            std::fs::metadata(target)
                .expect("named fixture")
                .modified()
                .expect("mtime"),
            stamp
        );
    }

    #[test]
    fn w19_silent_video_and_closing_pending_choosers_never_spawn_a_decoder() {
        let mut app = EditorApp::new_without_demo_media(build_demo_script(2));
        app.shell.settings.video.auto_open_audio = true;
        let f = FastAudioProbe::default();
        let opened = Arc::clone(&f.opened);
        app.factory = Some(Box::new(f));
        let ctx = egui::Context::default();
        app.open_video(Path::new("silent.mkv"), &ctx).unwrap();
        assert!(opened.lock().unwrap().is_empty());
        for close in [EditorApp::close_audio, EditorApp::close_video] {
            app.open_video(Path::new("multi.mkv"), &ctx).unwrap();
            assert_eq!(
                app.shell.dialogs.open,
                Some(ui_dialogs::ActiveDialog::ChooseAudioTrack)
            );
            close(&mut app);
            assert!(app.shell.dialogs.open.is_none());
            assert_eq!(app.shell.audio_tracks.len(), 0);
            assert!(opened.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn w19_video_track_confirmation_and_switch_use_current_audio_budget() {
        let mut app = EditorApp::new_without_demo_media(build_demo_script(2));
        app.shell.settings.video.auto_open_audio = true;
        let f = FastAudioProbe::default();
        let opened = Arc::clone(&f.opened);
        app.factory = Some(Box::new(f));
        let ctx = egui::Context::default();
        app.open_video(Path::new("multi.mkv"), &ctx).unwrap();
        app.shell.settings.audio.cache_ram_mb = 211;
        app.shell.pending_audio_track_select = Some(4);
        app.run_host_command(
            "dialog/choose_audio/confirm",
            &ctx,
            &ManualClock(AtomicU64::new(0)),
        )
        .unwrap();
        app.shell.settings.audio.cache_ram_mb = 427;
        app.select_audio_track(3, &ctx).unwrap();
        assert_eq!(
            opened.lock().unwrap().as_slice(),
            &[("multi.mkv".into(), 4, 211), ("multi.mkv".into(), 3, 427)]
        );
    }

    #[test]
    fn select_audio_track_reopens_requested_track_preserving_tracks_and_view_prefs() {
        use crate::media::{AudioProvider, WavAudioProvider};

        struct TrackSwitchFactory {
            opened_tracks: Arc<Mutex<Vec<i32>>>,
            tracks: Vec<crate::media::AudioTrackEntry>,
        }

        impl crate::media::MediaFactory for TrackSwitchFactory {
            fn open_video(
                &mut self,
                _path: &Path,
                _ctx: &egui::Context,
                _ass_text: String,
            ) -> Result<Box<dyn VideoProvider>, String> {
                Ok(Box::new(DummyVideoProvider::new(64, 64, 24_000, 24)))
            }

            fn open_audio(
                &mut self,
                path: &Path,
                ctx: &egui::Context,
            ) -> Result<Box<dyn AudioProvider>, String> {
                self.open_audio_track(path, -1, ctx)
            }

            fn list_audio_tracks(
                &self,
                _path: &Path,
            ) -> Result<Vec<crate::media::AudioTrackEntry>, String> {
                Ok(self.tracks.clone())
            }

            fn open_audio_track(
                &mut self,
                _path: &Path,
                track: i32,
                _ctx: &egui::Context,
            ) -> Result<Box<dyn AudioProvider>, String> {
                self.opened_tracks.lock().expect("lock").push(track);
                Ok(Box::new(WavAudioProvider::synthetic(10_000, 48_000)))
            }
        }

        let opened = Arc::new(Mutex::new(Vec::new()));
        let tracks = vec![
            crate::media::AudioTrackEntry {
                stream_index: 1,
                label: "#1: Stereo [jpn] (aac, 2ch, 48 kHz)".to_owned(),
                channels: 2,
                sample_rate: 48_000,
                codec: "aac".to_owned(),
                language: "jpn".to_owned(),
                title: "Stereo".to_owned(),
                is_default: true,
            },
            crate::media::AudioTrackEntry {
                stream_index: 2,
                label: "#2: Commentary [eng] (opus, 2ch, 48 kHz)".to_owned(),
                channels: 2,
                sample_rate: 48_000,
                codec: "opus".to_owned(),
                language: "eng".to_owned(),
                title: "Commentary".to_owned(),
                is_default: false,
            },
        ];

        let mut app = EditorApp::new_without_demo_media(build_demo_script(3));
        app.factory = Some(Box::new(TrackSwitchFactory {
            opened_tracks: Arc::clone(&opened),
            tracks,
        }));
        let ctx = egui::Context::default();
        app.open_audio(Path::new("multi-audio.mkv"), &ctx)
            .expect("open audio");
        assert_eq!(app.shell.active_audio_track, Some(1));
        assert_eq!(app.shell.audio_tracks.len(), 2);

        app.shell.audio.spectrum_mode = false;
        app.shell.audio.h_zoom = 5.5;
        app.shell.audio.viewport.ms_per_px = ui_audio::h_zoom_to_ms_per_px(5.5);
        app.shell.pending_audio_track_select = Some(2);
        let clock = ManualClock(AtomicU64::new(0));
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            ..Default::default()
        };
        ctx.run_ui(raw, |ui| app.show(ui, &clock))
            .textures_delta
            .clear();

        assert_eq!(*opened.lock().expect("lock"), vec![-1, 2]);
        assert_eq!(app.shell.active_audio_track, Some(2));
        assert_eq!(app.shell.audio_tracks.len(), 2);
        assert!(!app.shell.audio.spectrum_mode);
        assert!((app.shell.audio.h_zoom - 5.5).abs() < 1e-6);
        assert!(app.shell.status_message.contains("Commentary"));

        app.shell.pending_commands.push("audio/close".to_owned());
        app.media_post_show(&ctx, &clock);
        assert_eq!(app.shell.audio_tracks, Vec::new());
        assert_eq!(app.shell.active_audio_track, None);
    }

    #[test]
    fn async_audio_track_population_skips_sync_listing_on_open_and_updates_on_event() {
        use crate::media::{AudioProvider, WavAudioProvider};

        struct AsyncTrackFactory {
            sync_listed: Arc<Mutex<usize>>,
        }

        impl crate::media::MediaFactory for AsyncTrackFactory {
            fn open_video(
                &mut self,
                _path: &Path,
                _ctx: &egui::Context,
                _ass_text: String,
            ) -> Result<Box<dyn VideoProvider>, String> {
                Ok(Box::new(DummyVideoProvider::new(64, 64, 24_000, 24)))
            }

            fn open_audio(
                &mut self,
                _path: &Path,
                _ctx: &egui::Context,
            ) -> Result<Box<dyn AudioProvider>, String> {
                Ok(Box::new(WavAudioProvider::synthetic(10_000, 48_000)))
            }

            fn list_audio_tracks(
                &self,
                _path: &Path,
            ) -> Result<Vec<crate::media::AudioTrackEntry>, String> {
                *self.sync_listed.lock().expect("lock") += 1;
                Ok(Vec::new())
            }

            fn populates_audio_tracks_async(&self) -> bool {
                true
            }
        }

        let sync_listed = Arc::new(Mutex::new(0usize));
        let mut app = EditorApp::new_without_demo_media(build_demo_script(2));
        app.factory = Some(Box::new(AsyncTrackFactory {
            sync_listed: Arc::clone(&sync_listed),
        }));
        let ctx = egui::Context::default();

        // Both open_video (auto audio) and open_audio defer track enumeration when async.
        app.open_video(Path::new("async-tracks.mkv"), &ctx)
            .expect("open video");
        assert_eq!(*sync_listed.lock().expect("lock"), 0);
        assert_eq!(app.shell.audio_tracks, Vec::new());
        assert_eq!(app.shell.active_audio_track, None);

        app.open_audio(Path::new("async-tracks-only.mka"), &ctx)
            .expect("open audio");
        assert_eq!(*sync_listed.lock().expect("lock"), 0);
        assert_eq!(app.shell.audio_tracks, Vec::new());
        assert_eq!(app.shell.active_audio_track, None);

        // Background event populates submenu tracks and active stream index on arrival.
        app.handle_media_event(MediaEvent::AudioTracks {
            entries: vec![
                crate::media::AudioTrackEntry {
                    stream_index: 1,
                    label: "#1: Main [jpn] (aac, 2ch, 48 kHz)".to_owned(),
                    channels: 2,
                    sample_rate: 48_000,
                    codec: "aac".to_owned(),
                    language: "jpn".to_owned(),
                    title: "Main".to_owned(),
                    is_default: true,
                },
                crate::media::AudioTrackEntry {
                    stream_index: 3,
                    label: "#2: Alt [eng] (opus, 2ch, 48 kHz)".to_owned(),
                    channels: 2,
                    sample_rate: 48_000,
                    codec: "opus".to_owned(),
                    language: "eng".to_owned(),
                    title: "Alt".to_owned(),
                    is_default: false,
                },
            ],
            active_stream_index: Some(3),
        });
        assert_eq!(app.shell.audio_tracks.len(), 2);
        assert_eq!(app.shell.audio_tracks[0].0, 1);
        assert_eq!(app.shell.audio_tracks[1].0, 3);
        assert_eq!(app.shell.active_audio_track, Some(3));
    }

    #[test]
    fn dummy_video_open_and_live_subtitle_compositing() {
        let mut app = EditorApp::new_without_demo_media(build_demo_script(2));
        app.shell.doc.set_selection(Some(0), &[0]);
        let ctx = egui::Context::default();
        let clock = ManualClock(AtomicU64::new(1_000_000));

        let cfg = ui_dialogs_extra::DummyVideoConfig {
            width: 320,
            height: 180,
            fps: 24.0,
            frame_count: 100,
            color_rgb: [20, 40, 80],
            checkerboard: true,
        };
        app.shell.pending_dummy_video = Some(cfg);
        app.media_post_show(&ctx, &clock);

        assert_eq!(app.video.width(), 320);
        assert_eq!(app.video.height(), 180);
        assert!(app.video.needs_host_subtitle_compositing());
        assert_eq!(app.shell.video_details.source_name, "Dummy (320x180)");

        let rgba0 = app
            .video
            .frame_rgba(0)
            .expect("dummy frame 0 RGBA")
            .to_vec();
        // Top-left checkerboard corner uses base color `[20, 40, 80, 255]`.
        assert_eq!(&rgba0[0..4], &[20, 40, 80, 255]);
        // Adjacent 8x8 tile at x=8 has a shifted checkerboard color (not identical to base).
        assert_ne!(&rgba0[8 * 4..8 * 4 + 4], &[20, 40, 80, 255]);

        // PlainTextBoxRenderer renders an opaque/translucent bar on bottom rows for active line 0.
        let mut has_subtitle_bar = false;
        for y in 150..180 {
            let off = (y * 320 + 160) * 4;
            if rgba0[off..off + 3] != [20, 40, 80] {
                has_subtitle_bar = true;
                break;
            }
        }
        assert!(
            has_subtitle_bar,
            "dummy video frame 0 must composite active subtitle pixels"
        );

        // Switching subtitle line visibility (frame beyond line 0 end) updates revision and pixels.
        let rev_before = app.video.revision(0);
        app.execute_command("edit/line/comment/toggle")
            .expect("comment toggle");
        app.media_post_show(&ctx, &clock);
        assert_ne!(
            app.video.revision(0),
            rev_before,
            "commenting active subtitle must invalidate dummy video frame revision"
        );
    }

    struct MultiVideoTrackFactory {
        opened_tracks: Arc<Mutex<Vec<i32>>>,
    }
    impl crate::media::MediaFactory for MultiVideoTrackFactory {
        fn open_video(
            &mut self,
            path: &Path,
            ctx: &egui::Context,
            ass_text: String,
        ) -> Result<Box<dyn VideoProvider>, String> {
            self.open_video_track(path, 0, ctx, ass_text)
        }
        fn open_audio(
            &mut self,
            _path: &Path,
            _ctx: &egui::Context,
        ) -> Result<Box<dyn crate::media::AudioProvider>, String> {
            Ok(Box::new(crate::media::WavAudioProvider::synthetic(
                4_000, 48_000,
            )))
        }
        fn list_video_tracks(
            &self,
            _path: &Path,
        ) -> Result<Vec<crate::media::VideoTrackInfo>, String> {
            Ok(vec![
                crate::media::VideoTrackInfo {
                    stream_index: 0,
                    label: "#0: Main 1080p (hevc)".to_owned(),
                    codec: "hevc".to_owned(),
                    width: 1920,
                    height: 1080,
                    is_default: true,
                },
                crate::media::VideoTrackInfo {
                    stream_index: 2,
                    label: "#1: Angle 2 720p (h264)".to_owned(),
                    codec: "h264".to_owned(),
                    width: 1280,
                    height: 720,
                    is_default: false,
                },
            ])
        }
        fn open_video_track(
            &mut self,
            _path: &Path,
            track: i32,
            _ctx: &egui::Context,
            _ass_text: String,
        ) -> Result<Box<dyn VideoProvider>, String> {
            self.opened_tracks.lock().expect("lock").push(track);
            let (w, h) = if track == 2 {
                (1280, 720)
            } else {
                (1920, 1080)
            };
            Ok(Box::new(DummyVideoProvider::new(w, h, 24_000, 1)))
        }
    }

    #[test]
    fn video_track_switch_preserves_zoom_and_updates_status() {
        let opened = Arc::new(Mutex::new(Vec::new()));
        let mut app = EditorApp::new_without_demo_media(build_demo_script(2));
        app.factory = Some(Box::new(MultiVideoTrackFactory {
            opened_tracks: Arc::clone(&opened),
        }));
        let ctx = egui::Context::default();
        app.open_video(Path::new("dual_angle.mkv"), &ctx)
            .expect("open video");
        app.handle_media_event(MediaEvent::VideoReady(VideoMeta {
            width: 1920,
            height: 1080,
            frame_count: 120,
            timecodes: Timecodes::from_cfr(24_000, 1_001).expect("cfr"),
            keyframes: vec![0, 24],
            sar: (1, 1),
        }));

        app.shell.video.zoom_mode = ZoomMode::Fixed;
        app.shell.video.zoom_tenths = 750;
        app.shell.video.display.flip_h = true;
        if let Some(pb) = app.shell.playback.as_mut() {
            pb.seek_frame(15);
        }

        app.shell.pending_video_track_select = Some(2);
        app.media_post_show(&ctx, &ManualClock(AtomicU64::new(0)));
        app.handle_media_event(MediaEvent::VideoReady(VideoMeta {
            width: 1280,
            height: 720,
            frame_count: 120,
            timecodes: Timecodes::from_cfr(24_000, 1_001).expect("cfr"),
            keyframes: vec![0, 24],
            sar: (1, 1),
        }));

        assert_eq!(*opened.lock().expect("lock"), vec![0, 2]);
        assert_eq!(app.shell.active_video_track, Some(2));
        assert_eq!(app.shell.video.zoom_mode, ZoomMode::Fixed);
        assert_eq!(app.shell.video.zoom_tenths, 750);
        assert!(app.shell.video.display.flip_h);
        assert_eq!(
            app.shell
                .playback
                .as_ref()
                .map(playback::PlaybackController::current_frame),
            Some(15)
        );
        assert!(app.shell.status_message.contains("Angle 2 720p"));
    }

    #[test]
    fn w23_sar_late_rotation_refreshes_prompt_preserving_manual_override() {
        let mut app = EditorApp::new_without_demo_media(build_demo_script(2));
        app.attach_video_provider(
            Box::new(crate::media::DummyVideoProvider::new(720, 576, 24, 1)),
            None,
        );
        app.shell.set_video_sar(64, 45);
        app.shell.dialogs.open = Some(ui_dialogs::ActiveDialog::MismatchPrompt);
        app.handle_media_event(MediaEvent::VideoDisplayRotation(90));
        assert_eq!(app.shell.ycbcr_mismatch.video_res, "576x1024");
        app.set_manual_video_rotation(Rotation::Deg180);
        app.handle_media_event(MediaEvent::VideoDisplayRotation(270));
        assert_eq!(app.shell.ycbcr_mismatch.video_res, "1024x576");
        app.shell.dialogs.open = Some(ui_dialogs::ActiveDialog::Resample);
        app.shell.dialogs.resample_extra.source_x = 314;
        app.set_manual_video_rotation(Rotation::Deg90);
        let re = &app.shell.dialogs.resample_extra;
        assert_eq!(
            (re.video_width, re.video_height, re.source_x),
            (576, 1024, 314)
        );
    }

    #[test]
    fn auto_display_matrix_rotation_respects_manual_override() {
        let mut app = EditorApp::new_without_demo_media(build_demo_script(2));
        assert_eq!(app.shell.video.display.rotation, Rotation::Deg0);

        app.handle_media_event(MediaEvent::VideoDisplayRotation(90));
        assert_eq!(app.shell.video.display.rotation, Rotation::Deg90);

        // Manual override blocks automatic Display Matrix changes until video close.
        app.set_manual_video_rotation(Rotation::Deg180);
        app.handle_media_event(MediaEvent::VideoDisplayRotation(270));
        assert_eq!(app.shell.video.display.rotation, Rotation::Deg180);

        app.execute_command("video/close").expect("close video");
        assert_eq!(app.shell.video.display.rotation, Rotation::Deg0);
        app.handle_media_event(MediaEvent::VideoDisplayRotation(270));
        assert_eq!(app.shell.video.display.rotation, Rotation::Deg270);
    }

    #[test]
    fn new_window_snapshot_persists_live_theme_lang_and_layout() {
        let dir = tempfile::tempdir().expect("tempdir");
        let settings_path = dir.path().join("settings.json");

        let mut app = EditorApp::new_without_demo_media(build_demo_script(2));
        app.apply_preloaded_settings(&settings_path, settings::AppSettings::default());
        app.shell.set_theme(theme::ThemeSpec::EyeComfort {
            base: theme::BaseTheme::Dark,
            strength: 65,
        });
        app.shell.set_locale(i18n_catalog::Locale::Vi);
        app.shell.layout_state.top_height_ratio = 0.42;
        app.shell.layout_state.video_width_ratio = 0.37;
        app.shell.grid.column_widths[0] = 44.0;
        app.execute_command("video/hdr_mode/tone_map")
            .expect("hdr mode");
        app.execute_command("video/deinterlace/tff")
            .expect("deinterlace mode");

        let (path_opt, base, live) = app.prepare_new_window_settings_snapshot();
        let saved_path = path_opt.expect("bound settings path");
        settings::merge_settings_file(&saved_path, &base, &live).expect("merge live snapshot");

        let raw = std::fs::read_to_string(&saved_path).expect("read persisted settings");
        let reloaded = settings::AppSettings::load_json(&raw).expect("parse persisted settings");
        let mut child = EditorApp::new_without_demo_media(build_demo_script(1));
        child.apply_preloaded_settings(&saved_path, reloaded);

        assert_eq!(
            child.shell.settings.appearance.theme_mode,
            settings::ThemeMode::EyeComfortDark
        );
        assert_eq!(child.shell.settings.appearance.eye_comfort_strength, 65);
        assert_eq!(child.shell.catalog.locale(), i18n_catalog::Locale::Vi);
        assert!((child.shell.layout_state.top_height_ratio - 0.42).abs() < 1e-4);
        assert!((child.shell.layout_state.video_width_ratio - 0.37).abs() < 1e-4);
        assert!((child.shell.grid.column_widths[0] - 44.0).abs() < 1e-4);
        assert_eq!(
            child.shell.settings.video.hdr_mode,
            settings::HdrDisplayMode::ToneMapSdr
        );
        assert_eq!(
            child.shell.settings.video.deinterlace_mode,
            settings::DeinterlaceMode::TopFieldFirst
        );
    }

    #[test]
    fn second_subtitle_mode_switch_persists_before_and_after_open() {
        let mut app = EditorApp::new_without_demo_media(build_demo_script(2));
        app.execute_command("subtitle/second/mode_editable")
            .expect("switch mode before open");
        assert!(app.shell.second_sub_ui.editable);
        assert_eq!(app.shell.pending_commands, Vec::<String>::new());

        app.open_second_subtitle_script(
            build_demo_script(2),
            None,
            second_sub::SecondSubFormat::Ass,
        );
        assert_eq!(
            app.second_sub.as_ref().map(|s| s.mode),
            Some(second_sub::SecondSubMode::Editable)
        );
        assert!(app.shell.second_sub_ui.editable);

        app.execute_command("subtitle/second/mode_reference")
            .expect("switch back to reference");
        assert_eq!(
            app.second_sub.as_ref().map(|s| s.mode),
            Some(second_sub::SecondSubMode::ReferenceOnly)
        );
        assert!(!app.shell.second_sub_ui.editable);
    }

    #[test]
    fn expanded_media_extensions_recognized() {
        for ext in [
            "mkv", "mp4", "m2t", "rmvb", "rm", "mxf", "3gp", "3g2", "f4v", "asf", "divx", "ivf",
            "y4m", "nut", "dv",
        ] {
            assert!(
                is_video_path(Path::new(&format!("sample.{ext}"))),
                "expected {ext} to be recognized as video"
            );
        }
        for ext in [
            "wav", "flac", "aif", "aiff", "ape", "wv", "tta", "amr", "caf",
        ] {
            assert!(
                is_audio_path(Path::new(&format!("track.{ext}"))),
                "expected {ext} to be recognized as audio"
            );
        }
        assert!(!is_video_path(Path::new("subs.ass")));
        assert!(!is_audio_path(Path::new("frame.png")));
    }

    fn indexed_video(dir: &Path) -> EditorApp {
        let path = dir.join("video.mkv");
        std::fs::write(&path, b"scene cache fixture").unwrap();
        let key = crate::scene_detection::scene_cache_key_for_file_track(&path, None).unwrap();
        crate::scene_detection::save_cached_keyframes(dir, &key, &[0, 25, 75], Some(25.0)).unwrap();
        let mut app = EditorApp::new_without_demo_media(build_demo_script(2));
        app.scene_detect.set_cache_dir(Some(dir.to_owned()));
        let provider = DummyVideoProvider::with_timecodes(
            64,
            64,
            Timecodes::from_cfr(25, 1).unwrap(),
            vec![0, 20, 70],
        );
        app.attach_video_provider(Box::new(provider), Some(path));
        app
    }

    fn indexed_meta(fps: u64, keyframes: Vec<u32>) -> VideoMeta {
        VideoMeta {
            width: 64,
            height: 64,
            sar: (1, 1),
            frame_count: 120,
            keyframes,
            timecodes: Timecodes::from_cfr(fps, 1).unwrap(),
        }
    }

    fn manual_keyframes(app: &mut EditorApp, dir: &Path) {
        let path = dir.join("manual.txt");
        std::fs::write(&path, "# keyframe format v1\nfps 0\n0\n15\n45\n").unwrap();
        app.load_aux_keyframes_file(&path).unwrap();
    }

    fn assert_timing_source(app: &mut EditorApp, frames: &[u32], boundary: i64) {
        assert_eq!(app.shell.loaded_keyframes, frames, "export source");
        assert_eq!(app.shell.playback.as_ref().unwrap().keyframes(), frames);
        assert_eq!(app.shell.audio_markers.keyframes_ms[1], boundary);
        app.shell.ensure_snap_index();
        for (name, index) in [("core", &app.snap_index), ("shell", &app.shell.snap_index)] {
            assert_eq!(
                index.nearest_keyframe_start(boundary + 2, 4),
                Some(boundary),
                "{name} snap index"
            );
            assert_eq!(index.nearest_keyframe_end(boundary - 2, 4), Some(boundary));
        }
    }

    #[test]
    fn w21_kf_cached_scene_toggle_refreshes_equal_length_audio_snap() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = indexed_video(tmp.path());
        assert_timing_source(&mut app, &[0, 20, 70], 780);
        app.set_scene_detection_enabled(true);
        assert!(app.scene_detect.from_cache());
        assert_timing_source(&mut app, &[0, 25, 75], 980);
        app.set_scene_detection_enabled(false);
        assert_timing_source(&mut app, &[0, 20, 70], 780);
    }

    #[test]
    fn w21_kf_refinement_retimes_audio_snap_without_changing_frame_indices() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = indexed_video(tmp.path());
        assert_timing_source(&mut app, &[0, 20, 70], 780);
        let meta = indexed_meta(50, vec![0, 20, 70]);
        app.apply_meta(&meta, None, true);
        assert_timing_source(&mut app, &[0, 20, 70], 390);
    }

    #[test]
    fn w21_kf_scene_cache_arriving_before_video_ready_survives_attach() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = indexed_video(tmp.path());
        // Opening a video starts scene detection before VideoReady attaches playback.
        app.shell.detach_video();
        app.set_scene_detection_enabled(true);
        assert!(app.scene_detect.from_cache());
        app.handle_media_event(MediaEvent::VideoReady(indexed_meta(25, vec![0, 20, 70])));
        assert_timing_source(&mut app, &[0, 25, 75], 980);
    }

    #[test]
    fn w21_kf_refinement_keeps_completed_scene_cuts_and_manual_override() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = indexed_video(tmp.path());
        app.set_scene_detection_enabled(true);
        assert!(app.scene_detect.is_completed());
        let meta = indexed_meta(25, vec![0, 10]);
        app.apply_meta(&meta, None, true);
        assert_timing_source(&mut app, &[0, 25, 75], 980);
        manual_keyframes(&mut app, tmp.path());
        app.apply_meta(&meta, None, true);
        assert_timing_source(&mut app, &[0, 15, 45], 580);
    }

    #[test]
    fn w21_kf_menu_close_manual_returns_to_completed_detector() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = indexed_video(tmp.path());
        manual_keyframes(&mut app, tmp.path());
        app.set_scene_detection_enabled(true);
        assert_timing_source(&mut app, &[0, 15, 45], 580);
        app.shell.execute_command("video/keyframes/close");
        app.handle_pending_commands(&egui::Context::default(), &crate::FallbackClock);
        assert!(app.shell.keyframes_path.is_none());
        assert_timing_source(&mut app, &[0, 25, 75], 980);
        app.shell.playback.as_mut().unwrap().seek_frame(10);
        app.execute_command("video/frame/next/keyframe").unwrap();
        assert_eq!(app.shell.playback.as_ref().unwrap().current_frame(), 25);
        let saved = tmp.path().join("saved.txt");
        app.shell.save_keyframes_to_path(&saved).unwrap();
        let text = std::fs::read_to_string(saved).unwrap();
        assert_eq!(keyframes::parse_keyframes(&text).unwrap().0, [0, 25, 75]);
    }

    #[test]
    fn w21_kf_direct_close_manual_returns_to_provider_when_detection_disabled() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = indexed_video(tmp.path());
        app.set_scene_detection_enabled(true);
        manual_keyframes(&mut app, tmp.path());
        app.set_scene_detection_enabled(false);
        assert_timing_source(&mut app, &[0, 15, 45], 580);
        app.execute_command("keyframe/close").unwrap();
        assert!(app.shell.keyframes_path.is_none());
        assert_timing_source(&mut app, &[0, 20, 70], 780);
    }

    #[test]
    fn w21_kf_menu_close_timecodes_restores_provider_timing_for_manual_frames() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = indexed_video(tmp.path());
        manual_keyframes(&mut app, tmp.path());
        let tc = tmp.path().join("times.txt");
        let stamps: Vec<_> = (0..120)
            .map(|i| i * 20 + if i > 12 { 6 } else { 0 })
            .collect();
        let vfr = Timecodes::from_vfr_ms(stamps).unwrap();
        std::fs::write(&tc, vfr.write_v2(120)).unwrap();
        app.load_aux_timecodes_file(&tc).unwrap();
        assert_timing_source(&mut app, &[0, 15, 45], 296);
        app.shell.execute_command("video/timecodes/close");
        app.handle_pending_commands(&egui::Context::default(), &crate::FallbackClock);
        assert_timing_source(&mut app, &[0, 15, 45], 580);
    }

    #[test]
    fn p0_10_refined_meta_refreshes_markers_and_video_details() {
        let mut app = EditorApp::new_without_demo_media(build_demo_script(2));
        let tc1 = keyframes::Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let meta1 = crate::media::VideoMeta {
            width: 1280,
            height: 720,
            sar: (1, 1),
            frame_count: 100,
            timecodes: tc1,
            keyframes: vec![0],
        };
        app.apply_meta(&meta1, Some((0, 0)), false);
        assert_eq!(app.shell.audio_markers.keyframes_ms.len(), 1);

        let tc2 = keyframes::Timecodes::from_cfr(25, 1).expect("cfr25");
        let meta2 = crate::media::VideoMeta {
            width: 640,
            height: 360,
            sar: (1, 1),
            frame_count: 250,
            timecodes: tc2,
            keyframes: vec![0, 25, 50],
        };
        app.video = Box::new(DummyVideoProvider::new(640, 360, 250, 1));
        app.apply_meta(&meta2, Some((1000, 25)), true);
        assert_eq!(app.shell.loaded_keyframes, vec![0, 25, 50]);
        assert_eq!(app.shell.audio_markers.keyframes_ms, vec![0, 980, 1980]);
        assert_eq!(app.shell.video_details.width, 640);
        assert_eq!(app.shell.video_details.height, 360);
        assert_eq!(app.shell.video_details.frame_count, 250);
    }

    #[test]
    fn p0_11_smart_timing_updates_grid_times_and_cs_rounded_selection() {
        let mut script = build_demo_script(1);
        script
            .ensure_events_section_mut()
            .push_event(ass_core::AssEvent::dialogue(
                ass_core::AssTime::from_cs(0),
                ass_core::AssTime::from_cs(0),
                "Untimed line".to_owned(),
            ));
        let mut app = EditorApp::new(script);
        app.shell.settings.audio.smart_timing = true;
        app.shell.settings.audio.lead_in_ms = 0;
        app.shell.settings.audio.lead_out_ms = 0;
        app.vad_cache.set_ready(
            "test-smart-timing".to_owned(),
            vec![timing_controller::SpeechSegment {
                start_ms: 123,
                end_ms: 2457,
            }],
        );
        app.apply_smart_timing_to_untimed_line(1, 0);
        let ev = app
            .shell
            .doc
            .script()
            .events_section()
            .and_then(|s| s.get_event(1))
            .expect("line 1");
        assert!(ev.end().as_cs() > ev.start().as_cs());
        let expected_s = i64::from(ev.start().as_cs()) * 10;
        let expected_e = i64::from(ev.end().as_cs()) * 10;
        assert_eq!(expected_s, 120);
        assert_eq!(expected_e, 2460);
        assert_eq!(app.shell.audio.active_selection.start_ms, expected_s);
        assert_eq!(app.shell.audio.active_selection.end_ms, expected_e);
        let rt = app.shell.grid.model.row_timing(1);
        assert_eq!(rt.start_cs, ev.start().as_cs());
        assert_eq!(rt.end_cs, ev.end().as_cs());
    }
}

#[cfg(test)]
mod w14_6b_transport_tests {
    use super::*;
    use crate::{DummyVideoProvider, EditCommand, VideoProvider, build_demo_script};
    use document::CommitType;
    use std::fmt::Write as _;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    struct ManualClock(AtomicU64);
    impl Clock for ManualClock {
        fn now_ns(&self) -> u64 {
            self.0.load(Ordering::Relaxed)
        }
    }

    struct DecodingAudioMock {
        played: Arc<Mutex<Vec<(i64, i64)>>>,
        decoding: bool,
        dur_ms: i64,
        reader_calls: Arc<AtomicUsize>,
    }

    impl crate::media::AudioProvider for DecodingAudioMock {
        fn sample_rate(&self) -> u32 {
            16_000
        }
        fn channels(&self) -> u16 {
            1
        }
        fn duration_ms(&self) -> i64 {
            self.dur_ms
        }
        fn is_decoding(&self) -> bool {
            self.decoding
        }
        fn play(&mut self, start_ms: i64, end_ms: i64) {
            self.played.lock().expect("lock").push((start_ms, end_ms));
        }
        fn stop(&mut self) {}
        fn position_ms(&self) -> Option<i64> {
            None
        }
        fn read_mono_i16(&self, _start_sample: usize, _count: usize, out: &mut Vec<i16>) {
            out.clear();
        }
        fn query_peaks_into(
            &self,
            _start_ms: i64,
            _end_ms: i64,
            _width_px: usize,
            out: &mut Vec<audio_peaks::PeakBucket>,
        ) {
            out.clear();
        }
        fn tile_pcm_reader(&self) -> Option<ui_audio::TilePcmReader> {
            let calls = Arc::clone(&self.reader_calls);
            Some(Arc::new(move |_off, _take, out| {
                calls.fetch_add(1, Ordering::Relaxed);
                out.clear();
            }))
        }
    }

    struct DummyClock(u64);
    impl playback::Clock for DummyClock {
        fn now_ns(&self) -> u64 {
            self.0
        }
    }

    #[test]
    fn w14_play_toggle_passes_unbounded_end_while_audio_decoding() {
        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        let played = Arc::new(Mutex::new(Vec::new()));
        app.audio = Some(Box::new(DecodingAudioMock {
            played: Arc::clone(&played),
            decoding: true,
            dur_ms: 500,
            reader_calls: Arc::new(AtomicUsize::new(0)),
        }));
        app.shell.playback = Some(playback::PlaybackController::new(
            keyframes::Timecodes::from_cfr(24, 1).expect("cfr"),
            2400,
            vec![0],
            playback::PlaybackConfig::default(),
        ));
        let clk = DummyClock(1_000);
        if let Some(pb) = app.shell.playback.as_mut() {
            pb.play(&clk);
        }
        app.handle_video_action(VideoPanelAction::PlayToggle, &clk);
        let calls = played.lock().expect("lock");
        assert_eq!(
            calls.last().copied(),
            Some((0, i64::MAX / 4)),
            "while progressive audio is decoding, PlayToggle must pass i64::MAX/4 rather than provisional duration_ms"
        );
    }

    #[test]
    fn w14_vad_chunked_scans_over_45min_and_skips_ui_thread_probe() {
        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        let calls = Arc::new(AtomicUsize::new(0));
        app.audio = Some(Box::new(DecodingAudioMock {
            played: Arc::new(Mutex::new(Vec::new())),
            decoding: false,
            dur_ms: 60_000,
            reader_calls: Arc::clone(&calls),
        }));
        app.shell.settings.audio.smart_timing = true;
        app.kickoff_vad_for_current_audio("mock-key".to_owned());
        assert_eq!(
            calls.load(Ordering::Relaxed),
            0,
            "UI thread kickoff_vad_for_current_audio must NEVER invoke tile_pcm_reader synchronously"
        );

        // Now verify scan_vad_segments_chunked detects speech at minute 50 (past old 45-min cap).
        let dur_ms = 52 * 60 * 1000i64;
        let sr = 16_000u32;
        let speech_start_s = 50 * 60 * 16_000usize;
        let speech_end_s = speech_start_s + 16_000; // 1.0 s voiced speech at t = 50 min
        let segs = scan_vad_segments_chunked(
            dur_ms,
            sr,
            timing_controller::VadConfig::default(),
            |off, take, out| {
                out.clear();
                let mut seed = 0x1234_5678u32.wrapping_add(u32::try_from(off).unwrap_or(0));
                for i in off..off + take {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    let white = ((seed >> 8) as f32 / 8_388_608.0) - 1.0;
                    let mut v = white * 0.005;
                    if i >= speech_start_s && i < speech_end_s {
                        let t = i as f32 / 16_000.0;
                        let mut voice = 0.0f32;
                        for k in 1..=8 {
                            voice += (2.0 * std::f32::consts::PI * 160.0 * (k as f32) * t).sin()
                                / (k as f32);
                        }
                        v += voice * 0.25;
                    }
                    #[allow(clippy::cast_possible_truncation)]
                    out.push((v.clamp(-1.0, 1.0) * 32_767.0) as i16);
                }
            },
        )
        .expect("segs");
        assert!(
            segs.iter().any(|s| s.start_ms >= 49 * 60 * 1000),
            "expected speech segment past 45-min mark, got {segs:?}"
        );
    }

    #[test]
    fn w14_snippet_cache_reuses_static_prefix_and_handles_long_line0() {
        let mut raw = String::from(
            "[Script Info]\nScriptType: v4.00+\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n[Fonts]\nfontname: test_0.ttf\nAAAA\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
        );
        // Line 0 spans 0:00:00.00 -> 1:00:00.00 (adversarial full-movie line).
        raw.push_str("Dialogue: 0,0:00:00.00,1:00:00.00,Default,,0,0,0,,FullSpan\n");
        for i in 1..200u32 {
            let s_cs = i * 100;
            let e_cs = s_cs + 50;
            let _ = writeln!(
                raw,
                "Dialogue: 0,{},{},Default,,0,0,0,,Line {i}",
                AssTime::from_cs(s_cs),
                AssTime::from_cs(e_cs),
            );
        }
        let mut app = EditorApp::new_without_demo_media(ass_core::parse_ass(&raw).value);
        let (snip1, full1) = app.build_fast_snippet_for_time_cs(15_020);
        assert!(!full1);
        assert!(
            snip1.contains("FullSpan")
                && snip1.contains("Line 150")
                && !snip1.contains("Line 10\n")
        );
        let static_rev1 = app.transport.snippet_static_rev;
        let hdr_ptr1 = app.transport.snippet_header_prefix.as_ptr();

        // Commit TIMES edit: static header prefix must NOT be reconstructed or cloned.
        app.commit_and_sync(
            "retime",
            EditCommand::ModifyEventTime(ass_core::EventTimeChange {
                index: 150,
                before_start: AssTime::from_cs(15_000),
                before_end: AssTime::from_cs(15_050),
                after_start: AssTime::from_cs(15_010),
                after_end: AssTime::from_cs(15_060),
            }),
            CommitType::TIMES,
        )
        .expect("times");
        let (snip2, _) = app.build_fast_snippet_for_time_cs(15_020);
        assert!(snip2.contains("Line 150"));
        assert_eq!(app.transport.snippet_static_rev, static_rev1);
        assert_eq!(app.transport.snippet_header_prefix.as_ptr(), hdr_ptr1);
    }

    #[test]
    fn w14_active_line_play_invalidates_when_stable_id_changes_at_same_index() {
        let raw = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:05.00,Default,,0,0,0,,Line A\nDialogue: 0,0:00:01.00,0:00:05.00,Default,,0,0,0,,Line B\n";
        let mut app = EditorApp::new_without_demo_media(ass_core::parse_ass(raw).value);
        app.shell.doc.set_selection(Some(0), &[0]);
        app.shell.playback = Some(playback::PlaybackController::new(
            keyframes::Timecodes::from_cfr(24, 1).expect("cfr"),
            500,
            vec![0],
            playback::PlaybackConfig::default(),
        ));
        let clk = DummyClock(1_000);
        let (idx, sid, s, e) = app.active_event_times().expect("active");
        app.play_range(s, e, &clk);
        app.arm_active_line_play(idx, sid, s, e);
        assert!(app.transport.active_line_play.is_some());

        // Delete line 0: line B shifts into index 0 with the exact same start/end times,
        // but a DIFFERENT stable_id!
        let ev0 = app.shell.doc.script().events().next().expect("ev0").clone();
        app.commit_and_sync(
            "delete line 0",
            EditCommand::DeleteEvents(vec![(0, ev0)]),
            CommitType::ORDER,
        )
        .expect("delete");
        app.shell.doc.set_selection(Some(0), &[0]);
        app.sync_active_line_play_end(&clk);
        assert!(
            app.transport.active_line_play.is_none(),
            "active_line_play must cancel when stable_id at the same row index changes"
        );
    }

    #[test]
    fn w14_build_composite_patch_script_skips_inactive_lines_and_fonts() {
        let raw = "[Script Info]\nScriptType: v4.00+\n\n[Fonts]\nfontname: big.ttf\nAAAA\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Active\nDialogue: 0,0:00:10.00,0:00:12.00,Default,,0,0,0,,Inactive\n";
        let script = ass_core::parse_ass(raw).value;
        let patched = build_composite_patch_script_with(&script, 150, |idx, _| {
            (idx == 0).then_some("Live Edit")
        });
        assert!(
            patched
                .sections
                .iter()
                .all(|s| !matches!(s, ass_core::Section::Fonts(_)))
        );
        let evs: Vec<_> = patched.events().map(ass_core::AssEvent::text).collect();
        assert_eq!(evs, vec!["Live Edit"]);
    }

    struct NoAudioVideoFactory;
    impl crate::media::MediaFactory for NoAudioVideoFactory {
        fn open_video(
            &mut self,
            _path: &Path,
            _ctx: &egui::Context,
            _ass_text: String,
        ) -> Result<Box<dyn VideoProvider>, String> {
            Ok(Box::new(DummyVideoProvider::new(64, 64, 10, 1)))
        }
        fn open_audio(
            &mut self,
            _path: &Path,
            _ctx: &egui::Context,
        ) -> Result<Box<dyn crate::media::AudioProvider>, String> {
            Err("container has no audio".to_owned())
        }
        fn list_video_tracks(
            &self,
            _path: &Path,
        ) -> Result<Vec<crate::media::VideoTrackInfo>, String> {
            Ok(Vec::new())
        }
        fn list_audio_tracks(
            &self,
            _path: &Path,
        ) -> Result<Vec<crate::media::AudioTrackEntry>, String> {
            Ok(Vec::new())
        }
    }

    #[test]
    fn w14_jump_start_end_stops_playback_and_open_video_closes_stale_audio() {
        let mut app = EditorApp::new(EditorApp::default_untitled_script());
        let clk = DummyClock(1_000);
        if let Some(pb) = app.shell.playback.as_mut() {
            pb.play(&clk);
            assert!(pb.is_playing());
        }
        app.execute_command("video/jump/start").expect("jump start");
        assert!(
            !app.shell
                .playback
                .as_ref()
                .is_some_and(playback::PlaybackController::is_playing),
            "video/jump/start must stop active playback"
        );

        // open_video with failing container audio must close previously attached audio rather than keeping stale audio.
        app.audio_path = Some(PathBuf::from("video_a.mkv"));
        app.factory = Some(Box::new(NoAudioVideoFactory));
        let ctx = egui::Context::default();
        app.open_video(Path::new("video_b_silent.mkv"), &ctx)
            .expect("open video b");
        assert!(
            app.audio.is_none() && app.audio_path.is_none(),
            "stale audio from previous video must be closed even when new container has no audio"
        );

        // #90: constant PTS rejects VFR and normalizes zero FPS to 24000/1001.
        let tc = timecodes_from(&[1000, 1000, 1000], 0, 0).expect("fallback tc");
        assert_eq!(tc.cfr_rational(), Some((24_000, 1_001)));
    }

    #[test]
    fn w14_vad_scan_skips_phantom_repaint_and_smart_time_polls_rx() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        let ctx = egui::Context::default();
        let repaints = Arc::new(AtomicUsize::new(0));
        let repaints_cb = Arc::clone(&repaints);
        ctx.set_request_repaint_callback(move |_info| {
            repaints_cb.fetch_add(1, Ordering::Relaxed);
        });
        app.wake_ctx = Some(ctx);
        let path = PathBuf::from("synth_vad.wav");
        app.audio_path = Some(path.clone());
        app.audio = Some(Box::new(crate::media::WavAudioProvider::synthetic(
            3_000, 48_000,
        )));
        app.shell.settings.audio.smart_timing = true;
        app.kickoff_vad_for_current_audio(path.to_string_lossy().into_owned());

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut snapped = None;
        while std::time::Instant::now() < deadline {
            if let Some(range) = app.smart_time_after(0) {
                snapped = Some(range);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            snapped.is_some(),
            "smart_time_after must drain vad_scan_rx on demand"
        );
        assert_eq!(
            repaints.load(Ordering::Relaxed),
            0,
            "background VAD cache readiness must not force a phantom UI repaint"
        );
    }

    #[test]
    fn w16_audio_ready_while_decoding_keeps_progress_until_done_and_logs_only() {
        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        app.shell.status_message = "Ready".to_owned();
        app.audio = Some(Box::new(DecodingAudioMock {
            played: Arc::new(Mutex::new(Vec::new())),
            decoding: true,
            dur_ms: 10_000,
            reader_calls: Arc::new(AtomicUsize::new(0)),
        }));
        app.handle_media_event(MediaEvent::AudioReady { duration_ms: 500 });
        assert!(
            app.shell.audio_indexing_progress.is_some() && app.shell.audio_indexing_ratio.is_some(),
            "streaming AudioReady must keep audio indexing progress alive until Msg::Done"
        );
        assert_eq!(app.shell.status_message, "Ready");

        app.handle_media_event(MediaEvent::AudioDataChanged {
            start_ms: 0,
            end_ms: 5_000,
        });
        let ratio = app.shell.audio_indexing_ratio.expect("updated ratio");
        assert!((ratio - 0.5).abs() < 0.05, "got ratio {ratio}");

        app.handle_media_event(MediaEvent::Status("Audio decoded".to_owned()));
        assert!(app.shell.audio_indexing_progress.is_none());
        assert!(app.shell.audio_indexing_ratio.is_none());
        assert_eq!(app.shell.status_message, "Ready");
        assert!(
            app.shell
                .dialogs
                .log_lines
                .iter()
                .any(|l| l.contains("Audio decoded")),
            "noisy media status must be recorded in dialogs.log_lines"
        );
    }

    #[derive(Default)]
    struct PlaybackSpy {
        full_pushes: usize,
        events_raw_pushes: Vec<(u64, String)>,
        snapshot_pushes: usize,
        invalidations: usize,
    }
    struct SpyVideo {
        inner: DummyVideoProvider,
        spy: Arc<Mutex<PlaybackSpy>>,
    }
    impl VideoProvider for SpyVideo {
        fn width(&self) -> u32 {
            self.inner.width()
        }
        fn height(&self) -> u32 {
            self.inner.height()
        }
        fn frame_count(&self) -> u32 {
            self.inner.frame_count()
        }
        fn timecodes(&self) -> &keyframes::Timecodes {
            self.inner.timecodes()
        }
        fn keyframes(&self) -> &[u32] {
            self.inner.keyframes()
        }
        fn frame_rgba(&self, frame: u32) -> Option<&[u8]> {
            self.inner.frame_rgba(frame)
        }
        fn request_frame(&mut self, frame: u32) {
            self.inner.request_frame(frame);
        }
        fn set_subtitles(&mut self, ass_text: String) {
            self.spy.lock().expect("spy").full_pushes += 1;
            self.inner.set_subtitles(ass_text);
        }
        fn set_subtitles_with_epoch(&mut self, ass_text: String, epoch: u64) {
            self.spy.lock().expect("spy").full_pushes += 1;
            self.inner.set_subtitles_with_epoch(ass_text, epoch);
        }
        fn set_playback_subtitles(
            &mut self,
            _script: &ass_core::ScriptFile,
            _edit: Option<(usize, &str)>,
            _reuse: bool,
        ) -> bool {
            self.spy.lock().expect("spy").snapshot_pushes += 1;
            true
        }
        fn invalidate_static_subtitle_header(&mut self) {
            self.spy.lock().expect("spy").invalidations += 1;
        }
        fn set_playback_events_raw_with_epoch(&mut self, events_raw: String, epoch: u64) -> bool {
            self.spy
                .lock()
                .expect("spy")
                .events_raw_pushes
                .push((epoch, events_raw));
            true
        }
    }

    #[test]
    fn opus4_playback_timing_edit_pushes_events_only_and_header_change_invalidates() {
        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        app.shell.settings.video.scene_detection = false;
        let spy = Arc::new(Mutex::new(PlaybackSpy::default()));
        app.attach_video_provider(
            Box::new(SpyVideo {
                inner: DummyVideoProvider::new(64, 64, 240, 2),
                spy: Arc::clone(&spy),
            }),
            None,
        );
        let clk = DummyClock(1_000);
        let ctx = egui::Context::default();
        app.media_post_show(&ctx, &clk);
        {
            let guard = spy.lock().expect("spy");
            assert_eq!(guard.full_pushes, 1, "initial frame uploads full header");
        }

        // Start playback and edit timing only -> static header unchanged -> events-only push!
        if let Some(pb) = app.shell.playback.as_mut() {
            pb.play(&clk);
        }
        let cmd = EditCommand::ModifyEventTimes(vec![ass_core::EventTimeChange {
            index: 0,
            before_start: AssTime::ZERO,
            before_end: AssTime::from_cs(500),
            after_start: AssTime::from_cs(50),
            after_end: AssTime::from_cs(600),
        }]);
        app.shell
            .doc
            .commit("drag timing", cmd, CommitType::TIMES)
            .expect("commit time");
        app.media_post_show(&ctx, &clk);
        {
            let guard = spy.lock().expect("spy");
            assert_eq!(
                guard.events_raw_pushes.len(),
                1,
                "timing edit during playback must push events-only"
            );
            assert!(
                guard.events_raw_pushes[0].1.contains("0:00:00.50"),
                "events-only payload must contain updated timestamp"
            );
            assert_eq!(
                guard.snapshot_pushes, 0,
                "must not clone/reload full script"
            );
            assert_eq!(guard.full_pushes, 1, "no redundant full script push");
            assert_eq!(guard.invalidations, 0);
        }

        // Now modify script info header during playback -> must invalidate static header & reload full!
        let info_cmd = EditCommand::SetScriptInfo {
            key: "PlayResX".to_owned(),
            before: Some("1920".to_owned()),
            after: Some("1280".to_owned()),
        };
        app.shell
            .doc
            .commit("res change", info_cmd, CommitType::SCRIPT_INFO)
            .expect("commit info");
        app.media_post_show(&ctx, &clk);
        {
            let guard = spy.lock().expect("spy");
            assert_eq!(
                guard.invalidations, 1,
                "header edit must invalidate static header"
            );
            assert_eq!(guard.snapshot_pushes, 1, "header edit triggers full reload");
        }
    }

    #[test]
    #[allow(
        clippy::too_many_lines,
        clippy::items_after_statements,
        clippy::unnecessary_wraps
    )]
    fn h04_01_02_05_11_v04_02_v05_01_h15_08_transport_regressions() {
        use std::sync::atomic::{AtomicBool, Ordering};

        // 1. H04-02: frame_time_ms_to_floor_cs never rounds half-up past boundary.
        assert_eq!(frame_time_ms_to_floor_cs(999), 99);
        assert_eq!(frame_time_ms_to_floor_cs(1000), 100);
        assert_eq!(frame_time_ms_to_floor_cs(-5), 0);

        // 2. H04-01: video/frame/copy writes RGBA DIB via clipboard_image_writer and surfaces errors.
        static COPIED: AtomicBool = AtomicBool::new(false);
        fn mock_clip_ok(w: u32, h: u32, rgba: &[u8]) -> Result<(), String> {
            assert_eq!((w, h), (64, 32));
            assert_eq!(rgba.len(), 64 * 32 * 4);
            COPIED.store(true, Ordering::SeqCst);
            Ok(())
        }
        fn mock_clip_err(_w: u32, _h: u32, _rgba: &[u8]) -> Result<(), String> {
            Err("clipboard locked".to_owned())
        }
        let mut app = EditorApp::new_without_demo_media(build_demo_script(2));
        app.attach_video_provider(Box::new(DummyVideoProvider::new(64, 32, 24, 1)), None);
        app.set_clipboard_image_writer(mock_clip_err);
        app.execute_command("video/frame/copy")
            .expect("dispatch ok");
        assert!(app.shell.pending_error.take().is_some());
        app.set_clipboard_image_writer(mock_clip_ok);
        app.execute_command("video/frame/copy")
            .expect("dispatch ok");
        assert!(COPIED.load(Ordering::SeqCst));
        assert!(app.shell.status_message.contains("64x32"));

        // 3. H05-08 & H01-11: video/focus_seek focuses seek bar & OpenTimingOptions opens Audio page.
        app.execute_command("video/focus_seek").expect("focus seek");
        assert!(app.shell.video.request_seek_focus);
        assert_eq!(app.shell.focused_pane, commands::HotkeyContext::Video);
        let clk = ManualClock(AtomicU64::new(0));
        app.handle_audio_action(AudioPanelAction::OpenTimingOptions, &clk);
        assert_eq!(
            app.shell.prefs_dialog.active_page,
            ui_preferences::PrefsPage::Audio
        );

        // 4. V04-NEW-02: Fonts/Graphics line payload mutation changes static header hash.
        let mut s_fonts_a = build_demo_script(1);
        s_fonts_a
            .sections
            .push(ass_core::Section::Fonts(ass_core::RawSection {
                header: "[Fonts]".to_owned(),
                lines: vec!["fontname: test.ttf".to_owned(), "ABCD".to_owned()],
            }));
        let mut s_fonts_b = build_demo_script(1);
        s_fonts_b
            .sections
            .push(ass_core::Section::Fonts(ass_core::RawSection {
                header: "[Fonts]".to_owned(),
                lines: vec!["fontname: test.ttf".to_owned(), "WXYZ".to_owned()],
            }));
        assert_ne!(
            hash_snippet_static_parts(&s_fonts_a),
            hash_snippet_static_parts(&s_fonts_b)
        );

        // 5. H04-11: VFR hash differs on middle frame timestamp change.
        let vfr1 = Timecodes::from_vfr_ms(vec![0, 40, 80, 120]).expect("vfr1");
        let vfr2 = Timecodes::from_vfr_ms(vec![0, 50, 80, 120]).expect("vfr2");
        assert_ne!(
            hash_timecodes_for_cache(&vfr1, 4),
            hash_timecodes_for_cache(&vfr2, 4)
        );

        // 6. H15-08: vad_cache_key incorporates active audio track index.
        app.audio_path = Some(std::path::PathBuf::from("movie.mkv"));
        app.shell.active_audio_track = Some(0);
        let k0 = app.vad_cache_key(Path::new("movie.mkv"));
        app.shell.active_audio_track = Some(1);
        let k1 = app.vad_cache_key(Path::new("movie.mkv"));
        assert_ne!(k0, k1);

        // 7. V05-NEW-01: sync_active_line_play_end must not call set_end_ms after audio EOF.
        struct EofSpyAudio {
            set_end_called: Arc<AtomicBool>,
        }
        impl crate::media::AudioProvider for EofSpyAudio {
            fn sample_rate(&self) -> u32 {
                48_000
            }
            fn channels(&self) -> u16 {
                2
            }
            fn duration_ms(&self) -> i64 {
                5_000
            }
            fn read_mono_i16(&self, _: usize, _: usize, _: &mut Vec<i16>) {}
            fn query_peaks_into(
                &self,
                _: i64,
                _: i64,
                _: usize,
                _: &mut Vec<audio_peaks::PeakBucket>,
            ) {
            }
            fn set_end_ms(&mut self, _: i64) {
                self.set_end_called.store(true, Ordering::SeqCst);
            }
            fn position_ms(&self) -> Option<i64> {
                None
            }
        }
        let end_spy = Arc::new(AtomicBool::new(false));
        app.audio = Some(Box::new(EofSpyAudio {
            set_end_called: Arc::clone(&end_spy),
        }));
        app.shell.doc.set_selection(Some(0), &[0]);
        let ev0_sid = app
            .shell
            .doc
            .script()
            .events()
            .next()
            .expect("ev0")
            .stable_id();
        app.arm_active_line_play(0, ev0_sid, 0, 100);
        app.transport.audio_running = true;
        if let Some(pb) = app.shell.playback.as_mut() {
            pb.play(&clk);
        }
        app.sync_active_line_play_end(&clk);
        assert!(!end_spy.load(Ordering::SeqCst));
    }

    #[test]
    fn w19_g4_t03_lead_commands_use_one_delta_and_honor_auto_commit() {
        for (auto_commit, toolbar) in [(false, false), (false, true), (true, false), (true, true)] {
            let mut app = EditorApp::new_without_demo_media(build_demo_script(6));
            app.select_line(5);
            app.media_post_show(&egui::Context::default(), &DummyClock(0));
            app.shell.audio.auto_commit = auto_commit;
            app.shell.dialogue_timing.set_audio_duration_ms(30_000);
            app.shell.settings.audio.lead_in_ms = 100;
            app.shell.settings.audio.lead_out_ms = 300;
            let initial = app.shell.audio.active_selection;
            if toolbar {
                for cmd in ["audio/lead_in/add", "audio/lead_out/add"] {
                    app.shell.last_audio_action = Some(AudioPanelAction::TransportCommand(cmd));
                    app.media_post_show(&egui::Context::default(), &DummyClock(0));
                }
            } else {
                app.execute_command("audio/lead_in/add").expect("lead in");
                app.execute_command("time/add/lead_out").expect("lead out");
            }
            let selected = app.shell.audio.active_selection;
            assert_eq!(selected.start_ms, initial.start_ms - 100);
            assert_eq!(selected.end_ms, initial.end_ms + 300);
            let (_, _, start, end) = app.active_event_times().expect("active line");
            let expected = if auto_commit { selected } else { initial };
            assert_eq!((start, end), (expected.start_ms, expected.end_ms));
        }
    }

    #[test]
    fn w19_g4_t03_toggle_keeps_manual_karaoke_draft_until_resolved() {
        let mut app = EditorApp::new_without_demo_media(build_demo_script(6));
        app.select_line(5);
        app.shell.audio.auto_commit = false;
        app.execute_command("audio/karaoke/toggle").expect("enable");
        app.shell
            .karaoke
            .as_mut()
            .expect("controller")
            .split_at(0, 1)
            .expect("split");
        app.execute_command("audio/karaoke/toggle").expect("guard");
        assert!(app.shell.audio.karaoke_mode);
        assert!(
            app.shell
                .karaoke
                .as_ref()
                .is_some_and(ui_audio::KaraokeTimingController::is_dirty)
        );
        assert_eq!(
            app.shell.settings.unknown_bool("audio_karaoke_mode"),
            Some(true)
        );
        app.handle_audio_action(AudioPanelAction::KaraokeCancel, &DummyClock(0));
        app.execute_command("audio/karaoke/toggle")
            .expect("disable");
        assert!(!app.shell.audio.karaoke_mode);
        assert_eq!(
            app.shell.settings.unknown_bool("audio_karaoke_mode"),
            Some(false)
        );
        app.shell.audio.karaoke_mode = true;
        app.restore_ui_state_from_settings();
        assert!(!app.shell.audio.karaoke_mode);
    }

    #[test]
    fn opus9_opus22_opus51_zoom_bounds_auto_next_and_pending_amend_redo() {
        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        assert!(!app.shell.audio.auto_next);
        let initial_smart = app.shell.settings.audio.smart_timing;
        app.execute_command("audio/opt/next_line_commit")
            .expect("toggle next_line_commit");
        assert!(app.shell.audio.auto_next);
        assert_eq!(
            app.shell.settings.audio.smart_timing, initial_smart,
            "Opus #22: audio/opt/next_line_commit must not touch smart_timing"
        );
        assert_eq!(
            app.shell.settings.unknown_bool("audio_auto_next"),
            Some(true)
        );
        app.shell.settings.audio.smart_timing = false;
        app.execute_command("audio/opt/next_line_commit")
            .expect("toggle off next_line_commit");
        assert!(!app.shell.audio.auto_next);
        assert!(!app.shell.settings.audio.smart_timing);
        assert_eq!(
            app.shell.settings.unknown_bool("audio_auto_next"),
            Some(false)
        );

        for _ in 0..25 {
            app.execute_command("audio/view/zoom/in").expect("zoom in");
        }
        assert!(
            (app.shell.audio.viewport.ms_per_px - ui_audio::AEGISUB_MIN_MS_PER_PX).abs() < 1e-6,
            "Opus #51: ms_per_px must clamp to AEGISUB_MIN_MS_PER_PX (0.5)"
        );
        assert!(
            (app.shell.audio.h_zoom
                - ui_audio::ms_per_px_to_h_zoom(ui_audio::AEGISUB_MIN_MS_PER_PX))
            .abs()
                < 1e-5
        );

        let dir = tempfile::tempdir().expect("tempdir");
        let tc_path = dir.path().join("vfr.txt");
        std::fs::write(&tc_path, "# timestamp format v2\n0\n50\n100\n").expect("write tc");
        app.load_aux_timecodes_file(&tc_path).expect("load vfr");
        assert!(app.shell.loaded_timecodes.is_some());
        assert!(app.shell.timecodes_path.is_some());
        let refined_meta = VideoMeta {
            width: 320,
            height: 180,
            frame_count: 3,
            timecodes: Timecodes::from_cfr(24_000, 1_001).expect("cfr"),
            keyframes: vec![0],
            sar: (1, 1),
        };
        app.apply_meta(&refined_meta, None, true);
        assert_eq!(
            app.shell
                .loaded_timecodes
                .as_ref()
                .expect("tc kept")
                .frame_to_time_ms(1, TimeType::Exact),
            50,
            "Opus #35: VideoRefined must preserve loaded external timecodes"
        );
    }

    #[derive(Default)]
    struct ProviderSpyState {
        events: Vec<String>,
        video_provider: String,
        audio_provider: String,
    }

    struct ProviderSpyFactory {
        state: Arc<Mutex<ProviderSpyState>>,
    }

    impl crate::media::MediaFactory for ProviderSpyFactory {
        fn set_video_provider(&mut self, provider: &str) {
            let mut st = self.state.lock().expect("lock");
            provider.clone_into(&mut st.video_provider);
            st.events.push(format!("set_video:{provider}"));
        }

        fn set_audio_provider(&mut self, provider: &str) {
            let mut st = self.state.lock().expect("lock");
            provider.clone_into(&mut st.audio_provider);
            st.events.push(format!("set_audio:{provider}"));
        }

        fn open_video(
            &mut self,
            _path: &Path,
            _ctx: &egui::Context,
            _ass_text: String,
        ) -> Result<Box<dyn VideoProvider>, String> {
            let mut st = self.state.lock().expect("lock");
            let prov = st.video_provider.clone();
            st.events.push(format!("open_video:{prov}"));
            Ok(Box::new(DummyVideoProvider::new(64, 64, 24_000, 24)))
        }

        fn open_video_track(
            &mut self,
            _path: &Path,
            track: i32,
            _ctx: &egui::Context,
            _ass_text: String,
        ) -> Result<Box<dyn VideoProvider>, String> {
            let mut st = self.state.lock().expect("lock");
            let prov = st.video_provider.clone();
            st.events.push(format!("open_video_track:{track}:{prov}"));
            Ok(Box::new(DummyVideoProvider::new(64, 64, 24_000, 24)))
        }

        fn open_audio(
            &mut self,
            _path: &Path,
            _ctx: &egui::Context,
        ) -> Result<Box<dyn crate::media::AudioProvider>, String> {
            let mut st = self.state.lock().expect("lock");
            let prov = st.audio_provider.clone();
            st.events.push(format!("open_audio:{prov}"));
            Ok(Box::new(crate::media::WavAudioProvider::synthetic(
                10_000, 48_000,
            )))
        }

        fn open_audio_track(
            &mut self,
            _path: &Path,
            track: i32,
            _ctx: &egui::Context,
        ) -> Result<Box<dyn crate::media::AudioProvider>, String> {
            let mut st = self.state.lock().expect("lock");
            let prov = st.audio_provider.clone();
            st.events.push(format!("open_audio_track:{track}:{prov}"));
            Ok(Box::new(crate::media::WavAudioProvider::synthetic(
                10_000, 48_000,
            )))
        }
    }

    #[test]
    fn w19_t23_media_factory_receives_video_and_audio_provider_prefs() {
        let state = Arc::new(Mutex::new(ProviderSpyState::default()));
        let mut app = EditorApp::new_without_demo_media(build_demo_script(2));
        app.shell.settings.video.auto_open_audio = false;
        app.factory = Some(Box::new(ProviderSpyFactory {
            state: Arc::clone(&state),
        }));
        let ctx = egui::Context::default();

        app.shell.settings.video.provider = "FFMS2".to_owned();
        app.shell.settings.audio.provider = "FFmpeg".to_owned();
        app.apply_prefs_to_shell();

        app.shell.settings.video.provider = "FFmpeg".to_owned();
        app.open_video(Path::new("clip.mkv"), &ctx)
            .expect("open video");

        app.shell.settings.audio.provider = "FFMS2".to_owned();
        app.open_audio(Path::new("clip.wav"), &ctx)
            .expect("open audio");

        app.shell.settings.video.provider = "Dummy".to_owned();
        app.select_video_track(1, &ctx).expect("select video track");

        app.shell.settings.audio.provider = "PortAudio".to_owned();
        app.select_audio_track(2, &ctx).expect("select audio track");

        app.shell.settings.video.auto_open_audio = true;
        app.shell.settings.video.provider = "FFMS2".to_owned();
        app.shell.settings.audio.provider = "FFmpeg".to_owned();
        app.open_video(Path::new("clip2.mkv"), &ctx)
            .expect("open video with auto audio");

        assert_eq!(
            state.lock().expect("lock").events,
            vec![
                "set_video:FFMS2",
                "set_audio:FFmpeg",
                "set_video:FFmpeg",
                "open_video:FFmpeg",
                "set_audio:FFMS2",
                "open_audio:FFMS2",
                "set_video:Dummy",
                "open_video_track:1:Dummy",
                "set_audio:PortAudio",
                "open_audio_track:2:PortAudio",
                "set_video:FFMS2",
                "open_video:FFMS2",
                "set_audio:FFmpeg",
                "open_audio:FFmpeg",
            ]
        );
    }
}

#[cfg(test)]
#[path = "s2_regressions.rs"]
mod s2_regressions;
