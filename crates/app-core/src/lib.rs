//! End-to-end application core connecting [`ui_shell::AppShell`] to all logic crates
//! (`document`, `autosave`, `edit-ops`, `ass-tools`, `hlouis-tools`, `template-doctor`,
//! `kara-templater`, `mkv-subs`, `mkv-import`, `settings`, `playback`, `timing-controller`)
//! with media providers behind pure-Rust traits in [`media`].

#![forbid(unsafe_code)]
#![allow(clippy::cast_precision_loss, clippy::missing_errors_doc)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod automation_bridge;
pub mod bench_scenarios;
mod dialogs_exec;
pub mod dialogs_extra_bridge;
pub mod media;
pub mod owner_defaults;
pub mod reconcile;
pub mod scene_detection;
pub mod second_sub_bridge;
mod sign_tracker_host;
mod spell_sync;
mod style_manager_bridge;
mod text_extents;
pub mod tools_host;
pub mod transport;
mod ui_state_sync;
pub mod visual_tools_bridge;

use ass_core::serializer::write_event_line_into;
use ass_core::{
    AssEvent, AssTime, EditCommand, EventEntry, EventKind, KeyValueEntry, KeyValueSection,
    LineEnding, RawSection, ScriptFile, Section, parse_ass, serialize_ass, serialize_ass_into,
};
use ass_tools::{
    FindReplaceOptions, JoinMode, ResampleOptions, SelectLinesOptions, ShiftAffect, ShiftAmount,
    ShiftDirection, ShiftOptions, ShiftTarget, SplitMode, TppOptions, find_and_replace_filtering,
    join_lines, resample_resolution, resample_resolution_with_source_matrix, select_lines,
    shift_times, split_line, split_selected_by_karaoke, timing_post_process,
};
use audio_view::TimelineMarkerIndex;
use autosave::{
    AutosaveConfig, AutosaveWorker, RecoveryCandidate, discover_recoveries, write_atomic,
};
use document::{CommitType, DocumentController};
use edit_ops::{
    SortKey, build_inserted_event, copy_lines, cut_lines, delete_selected, duplicate_selected,
    insert_after, insert_before, move_selection_down, move_selection_up, paste_lines, stable_sort,
    swap_lines, toggle_comment_selected,
};
use egui::{Order, Ui};
use hlouis_tools::{build_style_counts, clean_whitespace, quick_select_by_style};
use kara_templater::{EngineConfig, KaraTemplater, strip_fx_lines};
use media::{
    AudioColumnAdapter, AudioProvider, BasicFontProvider, DummyVideoProvider, FontProvider,
    PlainTextBoxRenderer, SubtitleRenderer, VideoProvider, VideoSupplierAdapter, WavAudioProvider,
};
use mkv_import::{ImportOutput, TrackPickerModel, import_tracks, srt_text_to_ass_into};
use mkv_subs::list_tracks;
use playback::Clock;
use settings::AppSettings;
pub use sign_tracker_host::wait_for_sign_tracker_job;
use std::collections::{BTreeSet, VecDeque};
use std::fs::{self, File};
use std::io::BufReader;
use std::path::{Path, PathBuf};
use template_doctor::{fix_all_safe, lint_script};
pub use text_extents::{AppTextExtents, app_text_extents};
use thiserror::Error;
use ui_dialogs::ActiveDialog;
use ui_mkv_import::MkvImportDialogState;
use ui_shell::AppShell;

const AUTOSAVE_SLICE_ENTRIES: usize = 4_000;

/// Incremental frame-sliced ASS serializer state for zero-jank UI-thread autosaving on huge
/// (`> 4,000`-line) scripts.
#[derive(Default)]
pub(crate) struct AutosaveSliceState {
    active: bool,
    commit_id: u64,
    stem: String,
    started_ns: u64,
    events_sec_idx: usize,
    next_entry_idx: usize,
    line_idx: usize,
    buf: String,
}

impl AutosaveSliceState {
    #[inline]
    pub(crate) fn cancel(&mut self) {
        self.active = false;
        self.next_entry_idx = 0;
        self.line_idx = 0;
        self.buf.clear();
    }
}

/// Post-open work deferred until after the first grid paint on large scripts (`>= 2,000` lines).
#[derive(Debug, Clone)]
pub(crate) struct PendingPostOpen {
    pub(crate) path: PathBuf,
    pub(crate) needs_line_class: bool,
    pub(crate) frame_rendered: bool,
}

/// Errors returned by [`EditorApp`] file, media, and command operations (never silent).
#[derive(Debug, Error)]
pub enum AppError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("document error: {0}")]
    Document(String),
    #[error("autosave error: {0}")]
    Autosave(String),
    #[error("edit error: {0}")]
    Edit(String),
    #[error("MKV error: {0}")]
    Mkv(String),
    #[error("audio error: {0}")]
    Audio(String),
    #[error("media error: {0}")]
    Media(String),
    #[error("settings error: {0}")]
    Settings(String),
}

fn app_user_data_dir() -> Option<PathBuf> {
    std::env::var_os("APPDATA")
        .or_else(|| std::env::var_os("LOCALAPPDATA"))
        .or_else(|| std::env::var_os("XDG_CONFIG_HOME"))
        .or_else(|| std::env::var_os("USERPROFILE"))
        .or_else(|| std::env::var_os("HOME"))
        .map(|base| PathBuf::from(base).join("hlouis-sub-edit"))
}

fn resolve_path_token(raw: &str, user_dir: Option<&Path>, fallback: PathBuf) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return fallback;
    }
    if let Some(rest) = trimmed.strip_prefix("?user") {
        let sub = rest.trim_start_matches(['/', '\\']);
        if let Some(root) = user_dir {
            return if sub.is_empty() {
                root.to_path_buf()
            } else {
                root.join(sub)
            };
        }
        return fallback;
    }
    PathBuf::from(trimmed)
}

fn resolve_autosave_config(settings: &AppSettings) -> AutosaveConfig {
    let user_dir = app_user_data_dir();
    let fallback_base = user_dir
        .clone()
        .unwrap_or_else(|| std::env::temp_dir().join("hlouis-sub-edit"));
    let mut cfg = AutosaveConfig::from_base_dir(&fallback_base);
    cfg.autosave_dir = resolve_path_token(
        &settings.paths.autosave_dir,
        user_dir.as_deref(),
        fallback_base.join("autosave"),
    );
    cfg.backup_dir = resolve_path_token(
        &settings.paths.autobackup_dir,
        user_dir.as_deref(),
        fallback_base.join("autoback"),
    );
    cfg.max_age_days = settings.autosave.max_age_days;
    cfg.max_keep = settings.autosave.keep_count.max(1);
    cfg
}

/// Complete wired desktop editor application controller.
pub struct EditorApp {
    pub shell: AppShell,
    pub current_path: Option<PathBuf>,
    pub mkv_source_path: Option<PathBuf>,
    pub autosave_cfg: AutosaveConfig,
    autosave_worker: Option<AutosaveWorker>,
    autosave_worker_cfg: Option<(PathBuf, usize, u32)>,
    autosave_in_flight: usize,
    autosave_enqueued_commit: Option<u64>,
    pub(crate) autosave_queue: VecDeque<(bool, u64)>,
    pub(crate) autosave_slice: AutosaveSliceState,
    local_now_cache: Option<(u64, u16)>,
    session_lock: Option<autosave::SessionLock>,
    /// Non-blocking notice shown when the currently open file is also open in another window.
    pub open_in_other_window_notice: Option<String>,
    pub settings_path: Option<PathBuf>,
    pending_encoding_stamp: Option<(PathBuf, document::DiskStamp)>,
    pub clipboard: String,
    pub close_prompt_open: bool,
    pub close_confirmed: bool,
    /// Optional remembered/referenced video path awaiting user confirmation in a centred modal.
    pub pending_remembered_video: Option<PathBuf>,
    pub first_run_import: owner_defaults::FirstRunImportState,
    pub recovery_candidates: Vec<RecoveryCandidate>,
    pub video: Box<dyn VideoProvider>,
    pub audio: Option<Box<dyn AudioProvider>>,
    pub renderer: Box<dyn SubtitleRenderer>,
    pub fonts: Box<dyn FontProvider>,
    pub spellcheck: spellcheck::AsyncSpellChecker,
    /// Off-UI-thread voice activity detection cache for smart timing (cached per audio file).
    pub vad_cache: timing_controller::AsyncVadCache,
    last_audio_inactive_line: Option<usize>,
    spell_sync: spell_sync::SpellSync,
    ui_state_persist: ui_state_sync::UiStatePersistence,
    /// Creates native video/audio providers (None = pure-Rust fallbacks only).
    pub factory: Option<Box<dyn media::MediaFactory>>,
    /// Native file dialogs (None = menu open/save commands report that no dialog is available).
    pub file_dialogs: Option<Box<dyn media::FileDialogs>>,
    pub video_path: Option<PathBuf>,
    pub audio_path: Option<PathBuf>,
    /// Pending dismissable error notice (provider failure, open failure, ...).
    pub notice: Option<String>,
    /// Stage-1 timing provenance tracker (cleared once Stage 2 finishes or video closes).
    pub stage1_tracker: reconcile::Stage1TimingTracker,
    /// Snapshot of Stage-1 packet timeline `(FrameTimeMap, Timecodes)` awaiting Stage-2 verification.
    pub(crate) stage1_timeline: Option<(keyframes::FrameTimeMap, keyframes::Timecodes)>,
    /// Pending non-blocking banner proposing reconciliation of Stage-1 keyframe-snapped lines.
    pub pending_reconcile: Option<reconcile::ReconcileProposal>,
    pub transport: transport::TransportState,
    pub(crate) keyframe_ms: Vec<i64>,
    pub visual_drag: visual_tools_bridge::VisualDragSession,
    /// Opt-in background scene-cut detection controller (default off = zero cost).
    pub scene_detect: scene_detection::SceneDetectController,
    /// Shared decoded video frame cache (budget driven by `settings.video.frame_cache_max_mb`).
    pub frame_cache: frame_cache::SharedFrameCache,
    /// Sorted keyframe/line-boundary snap index built with Aegisub Start/End midpoint timecodes.
    pub snap_index: timing_controller::SnapIndex,
    /// Reusable scratch buffer for zero-allocation "Align subtitle to video" flood fills.
    align_scratch: align_to_video::AlignScratch,
    /// Optional second subtitle controller (Mode A Reference only / Mode B Editable).
    pub second_sub: Option<second_sub::SecondSubController>,
    /// Unsaved-changes confirmation prompt for closing the second subtitle.
    pub second_sub_close_prompt_open: bool,
    pub(crate) second_sub_last_autosave_ns: u64,
    pub(crate) second_sub_range_sync_key: Option<(Option<usize>, u64, u64)>,
    pub(crate) last_open_dialog: Option<ActiveDialog>,
    pub(crate) pending_post_open: Option<PendingPostOpen>,
    pub automation: automation_bridge::AutomationState,
    pub(crate) sign_tracker: sign_tracker_host::SignTrackerHostState,
}

impl EditorApp {
    /// Creates a new editor session initialized with `script` and built-in dummy video + synthetic
    /// WAV audio providers.
    #[must_use]
    pub fn new(script: ScriptFile) -> Self {
        let mut shell = AppShell::new(script);
        shell.hosted_by_app_core = true;
        let dummy_video = DummyVideoProvider::new(320, 180, 24_000, 120);
        shell.attach_video(
            dummy_video.timecodes().clone(),
            dummy_video.frame_count(),
            dummy_video.keyframes().to_vec(),
            dummy_video.width(),
            dummy_video.height(),
        );
        let synth_audio = WavAudioProvider::synthetic(30_000, 16_000);
        let markers = TimelineMarkerIndex::new(
            (0..30).map(|i| i * 1_000).collect(),
            (0..60).map(|i| i * 500).collect(),
        );
        shell.attach_audio(synth_audio.duration_ms(), markers);
        let fonts: Box<dyn FontProvider> = Box::new(BasicFontProvider::default());
        shell.available_fonts = fonts.available_fonts();
        let autosave_cfg = resolve_autosave_config(&shell.settings);
        let frame_cache_bytes = usize::try_from(shell.settings.video.frame_cache_max_mb)
            .unwrap_or(256)
            .saturating_mul(1024 * 1024);
        let mut app = Self {
            shell,
            current_path: None,
            mkv_source_path: None,
            autosave_cfg,
            autosave_worker: None,
            autosave_worker_cfg: None,
            autosave_in_flight: 0,
            autosave_enqueued_commit: None,
            autosave_queue: VecDeque::new(),
            autosave_slice: AutosaveSliceState::default(),
            local_now_cache: None,
            session_lock: None,
            open_in_other_window_notice: None,
            settings_path: None,
            pending_encoding_stamp: None,
            clipboard: String::new(),
            close_prompt_open: false,
            close_confirmed: false,
            pending_remembered_video: None,
            first_run_import: owner_defaults::FirstRunImportState::default(),
            recovery_candidates: Vec::new(),
            video: Box::new(dummy_video),
            audio: Some(Box::new(synth_audio)),
            renderer: Box::new(PlainTextBoxRenderer),
            fonts,
            spellcheck: spellcheck::AsyncSpellChecker::with_bundled(),
            vad_cache: timing_controller::AsyncVadCache::new(),
            last_audio_inactive_line: None,
            spell_sync: spell_sync::SpellSync::default(),
            ui_state_persist: ui_state_sync::UiStatePersistence::default(),
            factory: None,
            file_dialogs: None,
            video_path: None,
            audio_path: None,
            notice: None,
            stage1_tracker: reconcile::Stage1TimingTracker::new(),
            stage1_timeline: None,
            pending_reconcile: None,
            transport: transport::TransportState::default(),
            keyframe_ms: Vec::new(),
            visual_drag: visual_tools_bridge::VisualDragSession::default(),
            scene_detect: scene_detection::SceneDetectController::default(),
            frame_cache: frame_cache::SharedFrameCache::new(frame_cache_bytes, 64 * 1024),
            snap_index: timing_controller::SnapIndex::default(),
            align_scratch: align_to_video::AlignScratch::new(),
            second_sub: None,
            second_sub_close_prompt_open: false,
            second_sub_last_autosave_ns: 0,
            second_sub_range_sync_key: None,
            last_open_dialog: None,
            pending_post_open: None,
            automation: automation_bridge::AutomationState::default(),
            sign_tracker: sign_tracker_host::SignTrackerHostState::default(),
        };
        dialogs_extra_bridge::sync_video_details_from_provider(&mut app);
        app.rebuild_markers();
        dialogs_exec::sync_properties_from_script(&mut app);
        app.shell.file_menu.autosave_dir = Some(app.autosave_cfg.autosave_dir.clone());
        app.init_ui_state_fingerprint();
        app
    }

    /// Creates a new editor session initialized with `script` and NO synthetic demo video/audio
    /// providers (used by the native Windows desktop app so startup skips generating 30 s of
    /// synthetic PCM audio that is immediately detached).
    #[must_use]
    pub fn new_without_demo_media(script: ScriptFile) -> Self {
        let mut shell = AppShell::new(script);
        shell.hosted_by_app_core = true;
        let fonts: Box<dyn FontProvider> = Box::new(BasicFontProvider::default());
        shell.available_fonts = fonts.available_fonts();
        let autosave_cfg = resolve_autosave_config(&shell.settings);
        let frame_cache_bytes = usize::try_from(shell.settings.video.frame_cache_max_mb)
            .unwrap_or(256)
            .saturating_mul(1024 * 1024);
        let mut app = Self {
            shell,
            current_path: None,
            mkv_source_path: None,
            autosave_cfg,
            autosave_worker: None,
            autosave_worker_cfg: None,
            autosave_in_flight: 0,
            autosave_enqueued_commit: None,
            autosave_queue: VecDeque::new(),
            autosave_slice: AutosaveSliceState::default(),
            local_now_cache: None,
            session_lock: None,
            open_in_other_window_notice: None,
            settings_path: None,
            pending_encoding_stamp: None,
            clipboard: String::new(),
            close_prompt_open: false,
            close_confirmed: false,
            pending_remembered_video: None,
            first_run_import: owner_defaults::FirstRunImportState::default(),
            recovery_candidates: Vec::new(),
            video: Box::new(DummyVideoProvider::new(2, 2, 1, 1)),
            audio: None,
            renderer: Box::new(PlainTextBoxRenderer),
            fonts,
            spellcheck: spellcheck::AsyncSpellChecker::with_bundled(),
            vad_cache: timing_controller::AsyncVadCache::new(),
            last_audio_inactive_line: None,
            spell_sync: spell_sync::SpellSync::default(),
            ui_state_persist: ui_state_sync::UiStatePersistence::default(),
            factory: None,
            file_dialogs: None,
            video_path: None,
            audio_path: None,
            notice: None,
            stage1_tracker: reconcile::Stage1TimingTracker::new(),
            stage1_timeline: None,
            pending_reconcile: None,
            transport: transport::TransportState::default(),
            keyframe_ms: Vec::new(),
            visual_drag: visual_tools_bridge::VisualDragSession::default(),
            scene_detect: scene_detection::SceneDetectController::default(),
            frame_cache: frame_cache::SharedFrameCache::new(frame_cache_bytes, 64 * 1024),
            snap_index: timing_controller::SnapIndex::default(),
            align_scratch: align_to_video::AlignScratch::new(),
            second_sub: None,
            second_sub_close_prompt_open: false,
            second_sub_last_autosave_ns: 0,
            second_sub_range_sync_key: None,
            last_open_dialog: None,
            pending_post_open: None,
            automation: automation_bridge::AutomationState::default(),
            sign_tracker: sign_tracker_host::SignTrackerHostState::default(),
        };
        dialogs_exec::sync_properties_from_script(&mut app);
        app.shell.file_menu.autosave_dir = Some(app.autosave_cfg.autosave_dir.clone());
        app.init_ui_state_fingerprint();
        app
    }

    /// Returns a fresh untitled ASS script pre-populated with one blank `0:00:00.00 -> 0:00:05.00`
    /// dialogue row (`Default`, `""`) so fresh windows and video-first launches start ready to edit.
    #[must_use]
    pub fn default_untitled_script() -> ScriptFile {
        let mut script = ScriptFile::new_default();
        script.ensure_events_section_mut().insert_event(
            0,
            AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(500), ""),
        );
        script
    }

    /// Inserts the default blank `0:00:00.00 -> 0:00:05.00` dialogue row when the active script
    /// is still an untouched, empty `Untitled` document (`0` events, no path, not dirty, empty undo).
    pub(crate) fn ensure_default_untitled_line(&mut self) {
        if self.current_path.is_none()
            && !self.shell.doc.is_dirty()
            && self.shell.doc.undo_len() == 0
            && self.shell.doc.script().events().count() == 0
        {
            let mut script = self.shell.doc.script().clone();
            script.ensure_events_section_mut().insert_event(
                0,
                AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(500), ""),
            );
            self.shell.doc = DocumentController::new(script);
            if self.shell.script_name.is_empty() {
                "Untitled.ass".clone_into(&mut self.shell.script_name);
            }
            self.sync_ui_from_doc();
        }
    }

    /// Resets the editor to a fresh blank ASS script.
    pub fn new_script(&mut self) {
        let script = Self::default_untitled_script();
        self.shell.doc = DocumentController::new(script);
        self.autosave_slice.cancel();
        self.transport.invalidate();
        self.visual_drag.invalidate();
        self.shell.video.overlay.pending_events.clear();
        self.spell_sync.reset_keys();
        self.autosave_enqueued_commit = None;
        self.stage1_tracker.reset_lines();
        self.pending_reconcile = None;
        self.pending_post_open = None;
        self.release_session_lock();
        self.current_path = None;
        self.close_confirmed = false;
        "Untitled.ass".clone_into(&mut self.shell.script_name);
        self.sync_ui_from_doc();
    }

    /// Runs per-subtitle-file restore hooks once a subtitle file has actually been loaded into
    /// `self.shell.doc` (both immediate opens and deferred Choose Encoding confirmations).
    pub(crate) fn finish_subtitle_open_hooks(&mut self, path: &Path) {
        self.shell.record_recent_file(path.to_path_buf());
        self.shell.file_menu.autosave_dir = Some(self.autosave_cfg.autosave_dir.clone());
        self.check_remembered_video_for_subtitle(path);
        second_sub_bridge::restore_per_file_prefs(self, path);
        self.shell.restore_line_filter_for_path(path);
        if let Some(ref mut sec) = self.second_sub {
            sec.set_active_line_filter(self.shell.grid.model.line_filter());
        }
    }

    /// Completes any post-open indexing / session-lock / hook work that was deferred past the
    /// first frame on a large (`>= 2,000` lines) subtitle open.
    pub fn flush_pending_post_open(&mut self) {
        let Some(pending) = self.pending_post_open.take() else {
            return;
        };
        if pending.needs_line_class {
            self.shell
                .grid
                .finish_deferred_line_class(self.shell.doc.script());
            if let Some(ref mut sec) = self.second_sub {
                sec.sync_main_classes_from(self.shell.grid.model.line_class_index());
            }
        }
        if self.shell.grid.has_any_comment() {
            let folds = ass_core::extract_folds(self.shell.doc.script());
            self.shell.grid.model.set_folds(folds);
        }
        self.acquire_session_lock_for_current_doc();
        self.finish_subtitle_open_hooks(&pending.path);
    }

    /// Opens an `.ass`, `.ssa`, `.srt`, `.sub`, `.txt`, `.ttxt`, `.vtt`, `.wav`, or Matroska
    /// (`.mkv`, `.mks`, `.mka`) file from disk (never silent on errors).
    pub fn open_file(&mut self, path: &Path) -> Result<(), AppError> {
        if let Some(ext) = path.extension().and_then(|e| e.to_str())
            && !ext.eq_ignore_ascii_case("ass")
        {
            if ext.eq_ignore_ascii_case("wav") {
                self.open_wav_audio(path)?;
                return Ok(());
            }
            if ext.eq_ignore_ascii_case("ssa")
                || ext.eq_ignore_ascii_case("srt")
                || ext.eq_ignore_ascii_case("sub")
                || ext.eq_ignore_ascii_case("txt")
                || ext.eq_ignore_ascii_case("ttxt")
                || ext.eq_ignore_ascii_case("vtt")
                || ext.eq_ignore_ascii_case("mkv")
                || ext.eq_ignore_ascii_case("mks")
                || ext.eq_ignore_ascii_case("mka")
            {
                self.close_confirmed = false;
                return file_menu::open_subtitle_any_format(self, path, None);
            }
        }
        self.close_confirmed = false;
        if dialogs_extra_bridge::open_subtitle_with_charset_check(self, path)?
            && self.pending_post_open.is_none()
        {
            self.finish_subtitle_open_hooks(path);
        }
        self.autosave_slice.cancel();
        Ok(())
    }

    /// Checks `[Aegisub Project Garbage] Video File` and `settings.ui_state.recent_video_for_sub`
    /// for a remembered video associated with `sub_path` and queues the centred confirmation prompt
    /// if the video file exists and is not already open.
    pub fn check_remembered_video_for_subtitle(&mut self, sub_path: &Path) {
        let mut candidate: Option<PathBuf> = None;
        let (links, warnings) = project::read_project_links_with_warnings(self.shell.doc.script());
        for w in warnings {
            self.notify_status(format!("Project metadata: {w}"));
        }
        if let Some(ref vf) = links.video_file
            && !vf.is_empty()
            && !project::is_aegisub_marker(vf)
        {
            let script_dir = sub_path
                .parent()
                .map_or_else(String::new, |dir| dir.to_string_lossy().into_owned());
            let resolved = PathBuf::from(project::resolve_project_path(&script_dir, vf));
            let resolved = if resolved.is_absolute() {
                resolved
            } else if let Some(dir) = sub_path.parent() {
                dir.join(resolved)
            } else {
                resolved
            };
            if resolved.exists() {
                candidate = Some(resolved);
            }
        }
        if candidate.is_none() {
            let key = sub_path.to_string_lossy().to_string();
            if let Some(vp) = self.shell.settings.ui_state.recent_video_for_sub.get(&key) {
                let p = PathBuf::from(vp);
                if p.exists() {
                    candidate = Some(p);
                }
            }
        }
        if let Some(cand) = candidate
            && self.video_path.as_ref() != Some(&cand)
        {
            self.pending_remembered_video = Some(cand);
        }
    }

    /// Records `video_path` as the last-used video for the currently open subtitle file.
    pub fn record_video_for_current_subtitle(&mut self, video_path: &Path) {
        let Some(ref sub_path) = self.current_path else {
            return;
        };
        let key = sub_path.to_string_lossy().to_string();
        let val = video_path.to_string_lossy().to_string();
        let map = &mut self.shell.settings.ui_state.recent_video_for_sub;
        if map.len() >= 64
            && !map.contains_key(&key)
            && let Some(first_k) = map.keys().next().cloned()
        {
            map.remove(&first_k);
        }
        map.insert(key, val);
    }

    /// Saves the active script to `current_path` atomically (creating an autobackup if enabled).
    pub fn save(&mut self) -> Result<PathBuf, AppError> {
        let dest = self
            .current_path
            .clone()
            .ok_or_else(|| AppError::Document("no file path set; use Save As".to_owned()))?;
        self.save_as(&dest)?;
        Ok(dest)
    }

    /// Saves the active script to `dest` atomically via `autosave::write_atomic`.
    pub fn save_as(&mut self, dest: &Path) -> Result<(), AppError> {
        self.flush_pending_post_open();
        let dest_key = autosave::canonical_path_hash(dest);
        fs::create_dir_all(&self.autosave_cfg.autosave_dir)?;
        let lock = fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(
                self.autosave_cfg
                    .autosave_dir
                    .join(format!("{dest_key:016x}.save.lock")),
            )?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => {
                let key = "save-document-busy";
                return Err(AppError::Document(
                    self.shell.catalog.get(key).unwrap_or(key).to_owned(),
                ));
            }
            Err(fs::TryLockError::Error(e)) => return Err(e.into()),
        }
        if self
            .current_path
            .as_deref()
            .is_some_and(|path| path == dest || autosave::canonical_path_hash(path) == dest_key)
            && self.shell.doc.needs_reload_from_disk()
        {
            let key = "save-document-changed";
            return Err(AppError::Document(
                self.shell.catalog.get(key).unwrap_or(key).to_owned(),
            ));
        }
        if self.shell.settings.autosave.backup_enabled {
            let _ = fs::create_dir_all(&self.autosave_cfg.backup_dir);
            if self.autosave_cfg.backup_dir.exists() && dest.try_exists()? {
                let stem = autosave::namespaced_doc_stem(Some(dest), "untitled");
                let backup = self
                    .autosave_cfg
                    .backup_dir
                    .join(format!("{stem}.ORIGINAL.ass"));
                if !backup.exists()
                    && let Err(err) = fs::read(dest).map_err(|e| e.to_string()).and_then(|bytes| {
                        autosave::write_atomic_fast(&backup, &bytes).map_err(|e| e.to_string())
                    })
                {
                    self.notify_error(format!("Autobackup failed: {err}"));
                }
            }
        }
        self.shell
            .doc
            .save_as(dest)
            .map_err(|e| AppError::Document(e.to_string()))?;
        let path_changed = self
            .current_path
            .as_deref()
            .is_none_or(|p| autosave::canonical_path_hash(p) != dest_key);
        self.current_path = Some(dest.to_path_buf());
        if let Some(name) = dest.file_name().and_then(|s| s.to_str()) {
            name.clone_into(&mut self.shell.script_name);
        }
        if path_changed || self.session_lock.is_none() {
            self.acquire_session_lock_inner(false);
        }
        Ok(())
    }

    /// Saves to `current_path`, or opens the Save As file dialog for an untitled script.
    ///
    /// Returns `Ok(true)` if the script was saved, `Ok(false)` if the user cancelled Save As,
    /// or `Err` if saving failed (or no file dialog is available for an untitled script).
    pub fn save_or_save_as(&mut self) -> Result<bool, AppError> {
        if self.current_path.is_some() {
            let _ = self.save()?;
            return Ok(true);
        }
        let name = self.shell.script_name.clone();
        let Some(dialogs) = self.file_dialogs.as_mut() else {
            return Err(AppError::Document(
                "no file path set; use Save As".to_owned(),
            ));
        };
        let Some(dest) = dialogs.pick_save(&name) else {
            return Ok(false);
        };
        self.save_as(&dest)?;
        Ok(true)
    }

    /// Returns the delay until the next due autosave snapshot (plus a 5ms timer slack) or worker
    /// poll while idle, or `None` when no autosave work is pending so clean idle sessions emit
    /// zero timer wakeups.
    #[must_use]
    pub fn next_autosave_repaint_delay(&self, now_ns: u64) -> Option<std::time::Duration> {
        if !self.shell.settings.autosave.enabled {
            return None;
        }
        if self.autosave_slice.active {
            return Some(std::time::Duration::from_millis(1));
        }
        if self.shell.autosave_interval_ns == 0 && !self.shell.settings.autosave.on_every_change {
            return None;
        }
        let interval_ns = self.shell.autosave_interval_ns;
        let main_rem = self.shell.doc.is_autosave_dirty().then(|| {
            if self.shell.settings.autosave.on_every_change {
                0
            } else {
                interval_ns.saturating_sub(now_ns.saturating_sub(self.shell.last_autosave_ns))
            }
        });
        let sec_rem = self
            .second_sub
            .as_ref()
            .filter(|s| {
                s.has_unsaved_changes() && s.autosave_enqueued_commit != Some(s.doc.commit_id())
            })
            .map(|_| {
                if self.shell.settings.autosave.on_every_change {
                    0
                } else {
                    interval_ns
                        .saturating_sub(now_ns.saturating_sub(self.second_sub_last_autosave_ns))
                }
            });
        let earliest_rem = match (main_rem, sec_rem) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        if let Some(rem_ns) = earliest_rem {
            Some(
                std::time::Duration::from_nanos(rem_ns)
                    .saturating_add(std::time::Duration::from_millis(5)),
            )
        } else if self.autosave_in_flight > 0 {
            Some(std::time::Duration::from_millis(25))
        } else {
            None
        }
    }

    pub(crate) fn ensure_autosave_worker(&mut self) -> Result<&AutosaveWorker, AppError> {
        self.autosave_cfg.max_age_days = self.shell.settings.autosave.max_age_days;
        self.autosave_cfg.max_keep = self.shell.settings.autosave.keep_count.max(1);
        let desired = (
            self.autosave_cfg.autosave_dir.clone(),
            self.autosave_cfg.max_keep,
            self.autosave_cfg.max_age_days,
        );
        if self.autosave_worker.is_none() || self.autosave_worker_cfg.as_ref() != Some(&desired) {
            if let Some(old_worker) = self.autosave_worker.take() {
                let _ = std::thread::Builder::new()
                    .name("hlouis-autosave-reap".to_owned())
                    .spawn(move || drop(old_worker));
            }
            self.autosave_worker = Some(
                AutosaveWorker::spawn(self.autosave_cfg.clone())
                    .map_err(|e| AppError::Autosave(e.to_string()))?,
            );
            self.autosave_worker_cfg = Some(desired);
            self.autosave_in_flight = 0;
            self.autosave_enqueued_commit = None;
            self.autosave_queue.clear();
            self.autosave_slice.cancel();
        }
        self.autosave_worker
            .as_ref()
            .ok_or_else(|| AppError::Autosave("autosave worker unavailable".to_owned()))
    }

    fn handle_autosave_result(
        &mut self,
        res: Result<PathBuf, autosave::AutosaveError>,
    ) -> Result<PathBuf, AppError> {
        self.autosave_in_flight = self.autosave_in_flight.saturating_sub(1);
        let queued = self.autosave_queue.pop_front();
        match res {
            Ok(path) => {
                let (is_second, enqueued_cid) = match queued {
                    Some((sec, cid)) => (sec, Some(cid)),
                    None => (
                        path.file_name()
                            .and_then(|s| s.to_str())
                            .is_some_and(|n| n.contains(".second.")),
                        None,
                    ),
                };
                if is_second {
                    if let Some(ref mut sec) = self.second_sub
                        && enqueued_cid.or(sec.autosave_enqueued_commit)
                            == Some(sec.doc.commit_id())
                    {
                        sec.doc.mark_autosaved();
                    }
                } else if enqueued_cid.or(self.autosave_enqueued_commit)
                    == Some(self.shell.doc.commit_id())
                {
                    self.shell.doc.mark_autosaved();
                }
                Ok(path)
            }
            Err(e) => Err(AppError::Autosave(e.to_string())),
        }
    }

    pub(crate) fn release_session_lock(&mut self) {
        self.session_lock = None;
        self.open_in_other_window_notice = None;
    }

    pub(crate) fn acquire_session_lock_for_current_doc(&mut self) {
        self.acquire_session_lock_inner(true);
    }

    fn acquire_session_lock_inner(&mut self, check_recovery: bool) {
        self.release_session_lock();
        let Some(ref path) = self.current_path else {
            return;
        };
        let fallback = Path::new(&self.shell.script_name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&self.shell.script_name);
        let (lock, had_stale) = match autosave::SessionLock::acquire_for_path(
            &self.autosave_cfg.autosave_dir,
            Some(path),
            fallback,
        ) {
            Ok(acquired) => acquired,
            Err(err) => {
                self.notify_error(err.to_string());
                return;
            }
        };
        if let Some(other_pid) = lock.other_live_pid() {
            let mut msg = String::new();
            if self.shell.catalog.format_into(
                "document-open-elsewhere",
                &[
                    ("file", &self.shell.script_name),
                    ("pid", &other_pid.to_string()),
                ],
                &mut msg,
            ) {
                self.open_in_other_window_notice = Some(msg.clone());
                self.notice = Some(msg);
            }
        }
        self.session_lock = Some(lock);
        if check_recovery && had_stale {
            self.check_crash_recovery();
        }
    }

    fn current_autosave_stem(&self) -> String {
        if let Some(ref lock) = self.session_lock {
            return lock.autosave_stem().to_owned();
        }
        let fallback = Path::new(&self.shell.script_name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&self.shell.script_name);
        let stem = autosave::namespaced_doc_stem(self.current_path.as_deref(), fallback);
        if self.current_path.is_some() {
            format!("{stem}.p{}-0", std::process::id())
        } else {
            stem
        }
    }

    fn enqueue_autosave_bytes(
        &mut self,
        stem: String,
        bytes: Vec<u8>,
        commit: u64,
        last_autosave_ns: u64,
    ) -> Result<(), AppError> {
        self.ensure_autosave_worker()?
            .enqueue_bytes(stem, bytes)
            .map_err(|e| AppError::Autosave(e.to_string()))?;
        self.autosave_in_flight = self.autosave_in_flight.saturating_add(1);
        self.autosave_enqueued_commit = Some(commit);
        self.autosave_queue.push_back((false, commit));
        self.shell.last_autosave_ns = last_autosave_ns;
        Ok(())
    }

    fn advance_autosave_slice(&mut self, now_ns: u64) -> Result<(), AppError> {
        self.shell
            .doc
            .flush_amend()
            .map_err(|e| AppError::Document(e.to_string()))?;
        let commit = self.shell.doc.commit_id();
        if self.autosave_slice.active && self.autosave_slice.commit_id != commit {
            self.autosave_slice.cancel();
            return Ok(());
        }
        let stem_if_new = (!self.autosave_slice.active).then(|| self.current_autosave_stem());
        let script = self.shell.doc.script();
        let slice = &mut self.autosave_slice;
        let per_line = script.line_endings.as_deref();
        let default_le = script.line_ending;

        if !slice.active {
            let mut events_idx = None;
            let mut events_sec_count = 0usize;
            for (idx, sec) in script.sections.iter().enumerate() {
                if matches!(sec, Section::Events(_)) {
                    events_idx = Some(idx);
                    events_sec_count += 1;
                }
            }
            let Some(ev_sec_idx) = events_idx else {
                let bytes = serialize_ass(script).into_bytes();
                let stem = stem_if_new.unwrap_or_else(|| "untitled".to_owned());
                return self.enqueue_autosave_bytes(stem, bytes, commit, now_ns);
            };
            let Section::Events(ev_sec) = &script.sections[ev_sec_idx] else {
                return Ok(());
            };
            if events_sec_count != 1
                || ev_sec.format.is_empty()
                || ev_sec.entries().len() <= AUTOSAVE_SLICE_ENTRIES
            {
                let bytes = serialize_ass(script).into_bytes();
                let stem = stem_if_new.unwrap_or_else(|| "untitled".to_owned());
                return self.enqueue_autosave_bytes(stem, bytes, commit, now_ns);
            }

            let stem = stem_if_new.unwrap_or_else(|| "untitled".to_owned());
            init_autosave_slice_preamble(slice, script, ev_sec_idx, stem, commit, now_ns);
        }

        let Some(Section::Events(ev_sec)) = script.sections.get(slice.events_sec_idx) else {
            slice.cancel();
            return Ok(());
        };
        let entries = ev_sec.entries();
        let start = slice.next_entry_idx.min(entries.len());
        let end = start
            .saturating_add(AUTOSAVE_SLICE_ENTRIES)
            .min(entries.len());
        for entry in &entries[start..end] {
            slice_start_line(&mut slice.buf, per_line, default_le, &mut slice.line_idx);
            write_event_entry_body(&mut slice.buf, entry, &ev_sec.format);
        }
        slice.next_entry_idx = end;

        if end < entries.len() {
            return Ok(());
        }

        for sec in script.sections.iter().skip(slice.events_sec_idx + 1) {
            write_trailing_section(
                &mut slice.buf,
                sec,
                per_line,
                default_le,
                &mut slice.line_idx,
            );
        }
        if script.trailing_newline && slice.line_idx > 0 {
            let le = per_line
                .and_then(|v| v.get(slice.line_idx - 1).copied())
                .unwrap_or(default_le);
            slice.buf.push_str(le.as_str());
        }

        let bytes = std::mem::take(&mut slice.buf).into_bytes();
        let stem = std::mem::take(&mut slice.stem);
        let started_ns = slice.started_ns;
        slice.active = false;
        slice.next_entry_idx = 0;
        slice.line_idx = 0;
        self.enqueue_autosave_bytes(stem, bytes, commit, now_ns.max(started_ns))
    }

    /// Polls the autosave interval, drains completed off-thread snapshots, and enqueues a new
    /// atomic autosave on [`AutosaveWorker`] when due without blocking the UI thread on disk I/O.
    pub fn poll_autosave(&mut self, now_ns: u64) -> Result<Option<PathBuf>, AppError> {
        if self.shell.doc.is_autosave_dirty() {
            self.flush_pending_post_open();
        }
        let mut completed: Option<PathBuf> = None;
        let mut first_err: Option<AppError> = None;
        if let Some(worker) = self.autosave_worker.as_ref() {
            let results = worker.drain_results();
            for res in results {
                match self.handle_autosave_result(res) {
                    Ok(path) => completed = Some(path),
                    Err(err) => {
                        if first_err.is_none() {
                            first_err = Some(err);
                        }
                    }
                }
            }
        }

        if self.autosave_slice.active
            && let Err(err) = self.advance_autosave_slice(now_ns)
            && first_err.is_none()
        {
            first_err = Some(err);
        }
        if !self.autosave_slice.active
            && self.autosave_in_flight == 0
            && self.shell.should_autosave(now_ns)
        {
            self.shell
                .doc
                .flush_amend()
                .map_err(|e| AppError::Document(e.to_string()))?;
            let commit = self.shell.doc.commit_id();
            if self.autosave_enqueued_commit != Some(commit)
                && let Err(err) = self.advance_autosave_slice(now_ns)
                && first_err.is_none()
            {
                first_err = Some(err);
            }
        }

        if let Err(err) = second_sub_bridge::poll_second_sub_autosave(self, now_ns)
            && first_err.is_none()
        {
            first_err = Some(err);
        }

        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(completed)
    }

    /// Waits for any in-flight background autosave job to finish and returns its written path.
    pub fn flush_autosave(&mut self) -> Result<Option<PathBuf>, AppError> {
        while self.autosave_slice.active {
            let t = self.autosave_slice.started_ns;
            self.advance_autosave_slice(t)?;
        }
        let mut completed = None;
        while self.autosave_in_flight > 0 {
            let Some(worker) = self.autosave_worker.as_ref() else {
                self.autosave_in_flight = 0;
                break;
            };
            let res = worker.recv_result();
            completed = Some(self.handle_autosave_result(res)?);
        }
        Ok(completed)
    }

    /// Scans `autosave_dir` for crash-recovery snapshots and opens the Crash Recovery dialog if
    /// any are found.
    pub fn check_crash_recovery(&mut self) -> usize {
        let stem = Path::new(&self.shell.script_name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&self.shell.script_name);
        let Ok(report) = discover_recoveries(
            &self.autosave_cfg.autosave_dir,
            stem,
            self.current_path.as_deref(),
        ) else {
            return 0;
        };
        self.recovery_candidates = report.candidates;
        self.recovery_candidates
            .extend(second_sub_bridge::discover_second_sub_recoveries(self));
        self.shell.dialogs.recovery_files = self
            .recovery_candidates
            .iter()
            .map(|c| c.path.display().to_string())
            .collect();
        if !self.recovery_candidates.is_empty() {
            self.shell.dialogs.open = Some(ActiveDialog::CrashRecovery);
        }
        self.recovery_candidates.len()
    }

    /// Recovers raw `.ass` bytes into memory as an untitled dirty document (`current_path = None`,
    /// session lock released, and never recorded into `recent_files`).
    pub(crate) fn recover_from_path_bytes(&mut self, path: &Path, bytes: &[u8], is_second: bool) {
        let parsed = ass_core::parse_ass_bytes(bytes).0.value;
        if is_second {
            let was_video_second = second_sub_bridge::video_target_is_second(self);
            let mut ctrl = second_sub::SecondSubController::from_script_classified(
                parsed,
                None,
                second_sub::SecondSubFormat::Ass,
            );
            if self.shell.second_sub_ui.editable {
                ctrl.set_mode(second_sub::SecondSubMode::Editable);
            }
            ctrl.doc.mark_recovered_dirty();
            ctrl.sync_main_classes_from(self.shell.grid.model.line_class_index());
            ctrl.set_active_line_filter(self.shell.grid.model.line_filter());
            self.second_sub = Some(ctrl);
            self.shell.file_menu.second_sub_dirty = true;
            self.second_sub_close_prompt_open = false;
            self.second_sub_range_sync_key = None;
            self.shell.second_sub_ui.panel_state.cache.clear();
            self.shell.second_sub_ui.open = true;
            if was_video_second || second_sub_bridge::video_target_is_second(self) {
                self.transport.invalidate();
            }
        } else {
            let mut doc = DocumentController::new(parsed);
            doc.mark_recovered_dirty();
            self.shell.doc = doc;
            self.current_path = None;
            self.autosave_slice.cancel();
            if self.shell.script_name.is_empty()
                || path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n.contains(".AUTOSAVE."))
            {
                "Recovered.ass".clone_into(&mut self.shell.script_name);
            }
            self.transport.invalidate();
            self.visual_drag.invalidate();
            self.shell.video.overlay.pending_events.clear();
            self.spell_sync.reset_keys();
            self.autosave_enqueued_commit = None;
            self.close_confirmed = false;
            self.stage1_tracker.reset_lines();
            self.pending_reconcile = None;
            self.pending_post_open = None;
            self.release_session_lock();
            self.sync_ui_from_doc();
        }
    }

    /// Opens the crash-recovery candidate at `index` directly into memory (`D-04`) so the
    /// temporary autosave path never replaces the user's real `current_path` and recovery starts
    /// marked dirty for explicit Save / Save As.
    pub fn recover_candidate(&mut self, index: usize) -> Result<(), AppError> {
        let path = self
            .recovery_candidates
            .get(index)
            .map(|c| c.path.clone())
            .ok_or_else(|| AppError::Autosave("invalid recovery candidate index".to_owned()))?;
        let bytes = fs::read(&path)?;
        let is_second = path
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| n.contains(".second."));
        self.recover_from_path_bytes(&path, &bytes, is_second);
        self.shell.dialogs.open = None;
        Ok(())
    }

    /// Returns `true` when any modal prompt or dialog window is currently active.
    #[must_use]
    pub fn has_open_modal_dialog(&self) -> bool {
        self.notice.is_some()
            || self.first_run_import.prompt_open
            || self.pending_remembered_video.is_some()
            || self.second_sub_close_prompt_open
            || self.close_prompt_open
            || self.shell.dialogs.open.is_some()
            || self.shell.file_menu.modal.is_some()
            || self.shell.command_palette_open
    }

    /// Alias of [`Self::has_open_modal_dialog`] exposing unified modal-open state to native
    /// windowing layers (e.g. disabling main caption buttons while an egui modal is active).
    #[inline]
    #[must_use]
    pub fn has_any_modal_open(&self) -> bool {
        self.has_open_modal_dialog()
    }

    /// Handles a window close request:
    /// - With Auto Save on and a file path: saves dirty subtitle(s) directly without asking.
    /// - With Auto Save on and an untitled dirty file: opens Save As (cancel aborts close).
    /// - With Auto Save off: opens the Save / Discard / Cancel prompt covering both main and
    ///   second subtitles so unsaved edits are never silently discarded.
    pub fn request_close(&mut self) -> bool {
        let blocking_modal_open = self.notice.is_some()
            || self.first_run_import.prompt_open
            || self.pending_remembered_video.is_some()
            || self.close_prompt_open
            || self.shell.dialogs.open.is_some()
            || self.shell.file_menu.modal.is_some()
            || self.shell.command_palette_open;
        if !self.close_confirmed && blocking_modal_open {
            return false;
        }
        let main_dirty = self.shell.doc.is_dirty();
        let second_dirty = self
            .second_sub
            .as_ref()
            .is_some_and(second_sub::SecondSubController::has_unsaved_changes);
        if self.close_confirmed || (!main_dirty && !second_dirty) {
            self.second_sub_close_prompt_open = false;
            self.flush_ui_state_save();
            return true;
        }
        if self.shell.settings.general.save_on_close {
            let main_untitled = main_dirty && self.current_path.is_none();
            let second_untitled =
                second_dirty && self.second_sub.as_ref().is_some_and(|s| s.path.is_none());
            if main_untitled || second_untitled {
                self.second_sub_close_prompt_open = false;
                self.close_prompt_open = true;
                return false;
            }
            if main_dirty
                && let Some(path) = self.current_path.clone()
                && let Err(e) = self.save_as(&path)
            {
                self.notify_error(format!("Auto-save on close failed: {e}"));
                return false;
            }
            if second_dirty && let Err(e) = self.save_second_subtitle() {
                self.notify_error(format!("Auto-save second subtitle failed: {e}"));
                return false;
            }
            self.second_sub_close_prompt_open = false;
            self.flush_ui_state_save();
            self.close_confirmed = true;
            return true;
        }
        self.second_sub_close_prompt_open = false;
        self.close_prompt_open = true;
        false
    }

    /// Scans a real `.mkv` file's subtitle tracks (`mkv-subs` + `mkv-import`), populates
    /// `shell.mkv_dialog`, and opens the MKV Import dialog.
    pub fn open_mkv_subtitles(&mut self, mkv_path: &Path) -> Result<usize, AppError> {
        let file = File::open(mkv_path)?;
        let mut reader = BufReader::new(file);
        let tracks = list_tracks(&mut reader).map_err(|e| AppError::Mkv(e.to_string()))?;
        let mut picker = TrackPickerModel::from_tracks(&tracks);
        if let Some(first_num) = picker
            .rows()
            .iter()
            .find(|r| r.selectable)
            .map(|r| r.track_number)
        {
            let file2 = File::open(mkv_path)?;
            let _ = picker.load_preview(BufReader::new(file2), first_num, 5);
        }
        let count = picker.rows().len();
        self.shell.mkv_dialog = MkvImportDialogState::from_picker(picker);
        self.mkv_source_path = Some(mkv_path.to_path_buf());
        self.shell.dialogs.open = Some(ActiveDialog::MkvImport);
        Ok(count)
    }

    /// Imports currently selected tracks from `self.mkv_source_path` into the active script.
    pub fn import_selected_mkv_tracks(&mut self) -> Result<usize, AppError> {
        let mkv_path = self
            .mkv_source_path
            .clone()
            .ok_or_else(|| AppError::Mkv("no MKV source path set".to_owned()))?;
        let (selected, mode) =
            if let Some((pending_sel, pending_mode)) = self.shell.pending_mkv_import.take() {
                (pending_sel, pending_mode)
            } else {
                (
                    self.shell.mkv_dialog.picker.selected_track_numbers(),
                    self.shell.mkv_dialog.multi_mode,
                )
            };
        let file = File::open(&mkv_path)?;
        let out = import_tracks(BufReader::new(file), &selected, mode)
            .map_err(|e| AppError::Mkv(e.to_string()))?;
        let script = match out {
            ImportOutput::Merged(s) => s,
            ImportOutput::Separate(mut list) => list
                .drain(..)
                .next()
                .map(|(_, s)| s)
                .ok_or_else(|| AppError::Mkv("no tracks imported".to_owned()))?,
        };
        let imported_lines = script.events().count();
        self.shell.doc = DocumentController::new(script);
        self.autosave_slice.cancel();
        self.transport.invalidate();
        self.visual_drag.invalidate();
        self.shell.video.overlay.pending_events.clear();
        self.spell_sync.reset_keys();
        self.autosave_enqueued_commit = None;
        self.stage1_tracker.reset_lines();
        self.pending_reconcile = None;
        self.release_session_lock();
        self.current_path = None;
        self.close_confirmed = false;
        let stem = mkv_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("mkv_subtitles");
        self.shell.script_name = format!("{stem}.ass");
        self.shell.dialogs.open = None;
        self.sync_ui_from_doc();
        Ok(imported_lines)
    }

    /// Loads a `.wav` file via `hound` and attaches it to the audio panel.
    pub fn open_wav_audio(&mut self, wav_path: &Path) -> Result<(), AppError> {
        let wav = WavAudioProvider::from_path(wav_path).map_err(AppError::Audio)?;
        let dur = wav.duration_ms();
        let markers = TimelineMarkerIndex::new(Vec::new(), Vec::new());
        self.attach_audio_preserving_view_prefs(dur, markers);
        self.audio = Some(Box::new(wav));
        self.audio_path = Some(wav_path.to_path_buf());
        self.shell.record_recent_audio(wav_path.to_path_buf());
        self.rebuild_markers();
        self.sync_audio_selection_after_attach();
        self.vad_cache.clear();
        self.maybe_kickoff_vad_for_audio();
        Ok(())
    }

    /// Applies already-parsed [`AppSettings`] loaded from `path` (avoids reading JSON twice
    /// during native startup) and syncs theme/language/grid live.
    pub fn apply_preloaded_settings(&mut self, path: &Path, loaded: AppSettings) {
        self.ui_state_persist.reset_baseline(&loaded);
        self.shell.settings = loaded;
        self.settings_path = Some(path.to_path_buf());
        self.apply_settings_to_shell();
    }

    /// Loads persisted [`AppSettings`] from `path` and syncs theme/language live.
    pub fn load_settings(&mut self, path: &Path) -> Result<(), AppError> {
        let raw = fs::read_to_string(path)?;
        let loaded = AppSettings::load_json(&raw).map_err(|e| AppError::Settings(e.to_string()))?;
        self.apply_preloaded_settings(path, loaded);
        Ok(())
    }

    /// Saves [`AppSettings`] to `path` atomically.
    pub fn save_settings(&mut self, path: &Path) -> Result<(), AppError> {
        self.snapshot_ui_state_into_settings();
        self.shell.settings.audio.auto_commit = self.shell.audio.auto_commit;
        if self.settings_path.as_deref() == Some(path) {
            self.ui_state_persist
                .save(path, &self.shell.settings, true)
                .map_err(|e| AppError::Settings(e.to_string()))
        } else {
            let mut sanitized = self.shell.settings.clone();
            sanitized.validate_and_clamp();
            let json = sanitized
                .save_json()
                .map_err(|e| AppError::Settings(e.to_string()))?;
            write_atomic(path, json.as_bytes()).map_err(|e| AppError::Settings(e.to_string()))
        }
    }

    fn resolve_local_now_minutes(&mut self) -> Option<u16> {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs();
        let minute_epoch = secs / 60;
        if let Some((cached_epoch, cached_min)) = self.local_now_cache
            && cached_epoch == minute_epoch
        {
            return Some(cached_min);
        }
        let formatted = autosave::format_autosave_timestamp(secs);
        let bytes = formatted.as_bytes();
        if bytes.len() >= 16 && bytes[13] == b':' {
            let hh = u16::from(bytes[11].wrapping_sub(b'0')) * 10
                + u16::from(bytes[12].wrapping_sub(b'0'));
            let mm = u16::from(bytes[14].wrapping_sub(b'0')) * 10
                + u16::from(bytes[15].wrapping_sub(b'0'));
            if hh < 24 && mm < 60 {
                let total = hh * 60 + mm;
                self.local_now_cache = Some((minute_epoch, total));
                return Some(total);
            }
        }
        let fallback = u16::try_from(minute_epoch % 1440).unwrap_or(0);
        self.local_now_cache = Some((minute_epoch, fallback));
        Some(fallback)
    }

    /// Applies current `shell.settings` to live theme, language, grid, audio, video, and paths.
    pub fn apply_settings_to_shell(&mut self) {
        let now_mins = self.resolve_local_now_minutes();
        self.shell.local_now_minutes = now_mins;
        self.shell.prefs_dialog.now_minutes = now_mins;
        self.shell.sync_runtime_from_prefs();
        self.autosave_cfg = resolve_autosave_config(&self.shell.settings);
        self.shell.file_menu.autosave_dir = Some(self.autosave_cfg.autosave_dir.clone());
        let user_dir = app_user_data_dir();
        let fallback_base = user_dir
            .clone()
            .unwrap_or_else(|| std::env::temp_dir().join("hlouis-sub-edit"));
        let catalog_dir = resolve_path_token(
            &self.shell.settings.paths.styles_catalog_dir,
            user_dir.as_deref(),
            fallback_base.join("catalog"),
        );
        if self.shell.style_manager.storage_dir.as_deref() != Some(catalog_dir.as_path())
            && !self
                .shell
                .settings
                .paths
                .styles_catalog_dir
                .trim()
                .is_empty()
            && self.shell.settings.paths.styles_catalog_dir != "?user/catalog"
        {
            let second_avail = self.shell.style_manager.second_sub_available;
            let target_second = self.shell.style_manager.target_second_sub;
            let mut mgr = ui_style_manager::StyleManagerState::with_storage_dir(catalog_dir);
            mgr.second_sub_available = second_avail;
            mgr.target_second_sub = target_second;
            self.shell.style_manager = mgr;
        }
        let sc = &self.shell.settings.spellcheck;
        self.shell.editbox.spellcheck_enabled = sc.enabled;
        self.shell.grid.spell.enabled = sc.enabled;
        let dict_dir = sc.dict_dir.clone();
        self.spellcheck.set_user_words(&sc.user_dictionary);
        if let Some(dir) = dict_dir {
            let dir_path = Path::new(&dir);
            match fs::read_dir(dir_path) {
                Ok(entries) => {
                    for entry in entries {
                        let Ok(entry) = entry else {
                            continue;
                        };
                        let path = entry.path();
                        if path.extension().and_then(|e| e.to_str()) != Some("dic") {
                            continue;
                        }
                        let aff_path = path.with_extension("aff");
                        if !aff_path.is_file() {
                            self.notify_error(format!(
                                "Spellcheck dictionary '{}' is missing matching .aff file",
                                path.display()
                            ));
                            continue;
                        }
                        if let Err(err) = spellcheck::HunspellDict::from_files(&aff_path, &path) {
                            self.notify_error(format!(
                                "Failed to load spellcheck dictionary '{}': {err}",
                                path.display()
                            ));
                        }
                    }
                    self.spellcheck.load_user_dir(dir_path);
                }
                Err(err) => {
                    self.notify_error(format!(
                        "Failed to read spellcheck dictionary directory '{dir}': {err}"
                    ));
                }
            }
        }
        self.restore_ui_state_from_settings();
        self.sync_frame_cache_budget();
        let preindex = self.shell.settings.video.idle_preindex_siblings;
        let idx_max_mb = self.shell.settings.video.index_cache_max_mb;
        if let Some(factory) = self.factory.as_mut() {
            factory.set_video_index_preferences(preindex, idx_max_mb);
        }
        self.video
            .set_hdr_display_mode(self.shell.settings.video.hdr_mode);
        self.video
            .set_deinterlace_mode(self.shell.settings.video.deinterlace_mode);
        if self.shell.settings.video.scene_detection {
            self.maybe_start_scene_detection();
        } else if self.scene_detect.is_active() {
            self.set_scene_detection_enabled(false);
        }
        self.automation
            .sync_settings(&self.shell.settings.automation);
    }

    /// Re-synchronizes grid, edit box, and style manager lists from `shell.doc`.
    pub fn sync_ui_from_doc(&mut self) {
        self.pending_post_open = None;
        self.last_audio_inactive_line = None;
        self.spell_sync.reset_keys();
        self.shell.grid.sync_from_script(self.shell.doc.script());
        if let Some(ref mut sec) = self.second_sub {
            sec.sync_main_classes_from(self.shell.grid.model.line_class_index());
        }
        if self.shell.grid.has_any_comment() {
            let folds = ass_core::extract_folds(self.shell.doc.script());
            self.shell.grid.model.set_folds(folds);
        } else if !self.shell.grid.model.folds().is_empty() {
            self.shell.grid.model.set_folds(Vec::new());
        }
        if self.shell.grid.filter.is_active() {
            self.shell.grid.apply_quick_filter(self.shell.doc.script());
        }
        self.shell
            .grid
            .model
            .set_selection(self.shell.doc.active_line(), self.shell.doc.selection());
        self.shell.editbox.active_line = None;
        let styles: Vec<String> = self
            .shell
            .doc
            .script()
            .styles()
            .map(|st| st.name().to_owned())
            .collect();
        self.shell.dialogs.script_styles = styles;
        dialogs_exec::sync_properties_from_script(self);
        self.sync_audio_selection_from_active_line();
    }

    /// First-screen UI sync for large opens (`>= 2,000` lines): syncs the first 64 rows and
    /// timings immediately while deferring full `LineClassIndex` and fold extraction until after
    /// the first frame paints. Returns `true` if `LineClassIndex` was deferred.
    pub(crate) fn sync_ui_from_doc_first_screen(&mut self) -> bool {
        self.last_audio_inactive_line = None;
        self.spell_sync.reset_keys();
        let deferred_lc = self
            .shell
            .grid
            .sync_from_script_first_screen(self.shell.doc.script());
        if !deferred_lc {
            if let Some(ref mut sec) = self.second_sub {
                sec.sync_main_classes_from(self.shell.grid.model.line_class_index());
            }
            if self.shell.grid.has_any_comment() {
                let folds = ass_core::extract_folds(self.shell.doc.script());
                self.shell.grid.model.set_folds(folds);
            } else if !self.shell.grid.model.folds().is_empty() {
                self.shell.grid.model.set_folds(Vec::new());
            }
        }
        self.shell
            .grid
            .model
            .set_selection(self.shell.doc.active_line(), self.shell.doc.selection());
        self.shell.editbox.active_line = None;
        let styles: Vec<String> = self
            .shell
            .doc
            .script()
            .styles()
            .map(|st| st.name().to_owned())
            .collect();
        self.shell.dialogs.script_styles = styles;
        dialogs_exec::sync_properties_from_script(self);
        self.sync_audio_selection_from_active_line();
        deferred_lc
    }

    /// Fast UI sync for timing-only commits (`CommitType::TIMES`): updates grid timings/overlaps
    /// and hydrated viewport rows without rebuilding `LineClassIndex`, folds, styles, or spellcheck.
    fn sync_times_only_from_doc(&mut self) {
        self.last_audio_inactive_line = None;
        self.shell
            .grid
            .sync_times_from_script(self.shell.doc.script());
        self.shell.editbox.active_line = None;
        self.sync_audio_selection_from_active_line();
    }

    /// Keeps `shell.audio.active_selection` and `dialogue_timing` aligned with the active
    /// document event after Undo, Redo, Shift Times, or line switches when no drag is active.
    #[inline]
    fn sync_audio_selection_from_active_line(&mut self) {
        if self.shell.audio.dragging.is_some() {
            return;
        }
        if let Some(active) = self.shell.doc.active_line()
            && let Some(ev) = self
                .shell
                .doc
                .script()
                .events_section()
                .and_then(|s| s.get_event(active))
        {
            let s = i64::from(ev.start().as_cs()) * 10;
            let e = (i64::from(ev.end().as_cs()) * 10).max(s);
            let need_sync = self.transport.last_active_line != Some(active) || {
                let cur = self.shell.audio.active_selection;
                let rounded_cur_s = i64::try_from(
                    AssTime::from_ms_rounded(u64::try_from(cur.start_ms.max(0)).unwrap_or(0))
                        .as_ms(),
                )
                .unwrap_or(i64::MAX);
                let rounded_cur_e = i64::try_from(
                    AssTime::from_ms_rounded(u64::try_from(cur.end_ms.max(0)).unwrap_or(0)).as_ms(),
                )
                .unwrap_or(i64::MAX)
                .max(rounded_cur_s);
                rounded_cur_s != s || rounded_cur_e != e
            };
            if need_sync {
                self.shell.audio.active_selection = timing_controller::TimeRangeMs {
                    start_ms: s,
                    end_ms: e,
                };
                self.shell.audio.start_snapped_keyframe_ms = None;
                self.shell.audio.end_snapped_keyframe_ms = None;
                self.shell.dialogue_timing.select_line(active, ev);
                if let Some(audio) = self.audio.as_ref() {
                    audio.request_spectrum_audio(s);
                }
            }
        } else {
            self.shell.audio.active_selection = timing_controller::TimeRangeMs {
                start_ms: 0,
                end_ms: 0,
            };
            self.shell.audio.start_snapped_keyframe_ms = None;
            self.shell.audio.end_snapped_keyframe_ms = None;
            self.shell.editbox.active_line = None;
            self.shell.editbox.text_buf.clear();
            self.shell.editbox.start_buf.clear();
            self.shell.editbox.end_buf.clear();
            self.shell.editbox.dur_buf.clear();
            self.shell.editbox.style_buf.clear();
            self.shell.editbox.actor_buf.clear();
            self.shell.editbox.effect_buf.clear();
        }
    }

    /// Fast UI sync for text-only commits (`CommitType::TEXT`): preserves grid timings/overlaps,
    /// lazily invalidates hydrated text caches, and skips rebuilding styles/properties.
    fn sync_text_only_from_doc(&mut self) {
        self.last_audio_inactive_line = None;
        self.spell_sync.reset_keys();
        self.shell
            .grid
            .sync_text_from_script(self.shell.doc.script());
        if let Some(ref mut sec) = self.second_sub {
            sec.sync_main_classes_from(self.shell.grid.model.line_class_index());
        }
        if !self.shell.grid.model.folds().is_empty() {
            let folds = ass_core::extract_folds(self.shell.doc.script());
            self.shell.grid.model.set_folds(folds);
        }
        self.shell.editbox.active_line = None;
    }

    /// Executes a canonical command ID end-to-end against `document` and logic crates.
    pub fn execute_command(&mut self, cmd_id: &str) -> Result<(), AppError> {
        self.execute_command_with_origin(cmd_id, false)
    }

    #[allow(clippy::too_many_lines)]
    pub(crate) fn execute_command_with_origin(
        &mut self,
        cmd_id: &str,
        from_pending_queue: bool,
    ) -> Result<(), AppError> {
        if self.shell.video.is_approximate()
            && (cmd_id.starts_with("time/snap/")
                || cmd_id.starts_with("video/frame/")
                || cmd_id == "edit/line/split/video")
        {
            self.notify_status(
                self.shell
                    .catalog
                    .get("status-video-approximate")
                    .unwrap_or("status-video-approximate"),
            );
            return Ok(());
        }
        if cmd_id != "edit/undo" && cmd_id != "edit/redo" {
            let _ = self.shell.doc.flush_amend();
            if let Some(ref mut sec) = self.second_sub {
                let _ = sec.doc.flush_amend();
            }
        }
        let sel: Vec<usize> = self.shell.doc.selection().to_vec();
        let active = self.shell.doc.active_line().unwrap_or(0);

        match cmd_id {
            "subtitle/new" => self.new_script(),
            "subtitle/save" => {
                if second_sub_bridge::edit_target_is_second(self) {
                    let _ = self.save_second_subtitle_or_save_as()?;
                } else {
                    let _ = self.save_or_save_as()?;
                }
            }
            "edit/undo" => {
                if second_sub_bridge::edit_target_is_second(self)
                    && let Some(ref mut sec) = self.second_sub
                {
                    if sec.undo().map_err(|e| AppError::Document(e.to_string()))? {
                        if second_sub_bridge::video_target_is_second(self) {
                            self.transport.invalidate();
                        }
                        "Undo (second subtitle)".clone_into(&mut self.shell.status_message);
                    }
                    return Ok(());
                }
                if let Some(desc) = self
                    .shell
                    .doc
                    .undo()
                    .map_err(|e| AppError::Document(e.to_string()))?
                {
                    self.stage1_tracker
                        .on_undo_to_depth(self.shell.doc.undo_len());
                    self.sync_ui_from_doc();
                    self.shell.sync_audio_selection_on_undo_redo();
                    self.shell.status_message = format!("Undo: {desc}");
                }
            }
            "edit/redo" => {
                if second_sub_bridge::edit_target_is_second(self)
                    && let Some(ref mut sec) = self.second_sub
                {
                    if sec.redo().map_err(|e| AppError::Document(e.to_string()))? {
                        if second_sub_bridge::video_target_is_second(self) {
                            self.transport.invalidate();
                        }
                        "Redo (second subtitle)".clone_into(&mut self.shell.status_message);
                    }
                    return Ok(());
                }
                if let Some(desc) = self
                    .shell
                    .doc
                    .redo()
                    .map_err(|e| AppError::Document(e.to_string()))?
                {
                    self.stage1_tracker
                        .on_redo_to_depth(self.shell.doc.undo_len());
                    self.sync_ui_from_doc();
                    self.shell.sync_audio_selection_on_undo_redo();
                    self.shell.status_message = format!("Redo: {desc}");
                }
            }
            "subtitle/insert/before" => {
                let count = self
                    .shell
                    .doc
                    .script()
                    .events_section()
                    .map_or(0, ass_core::EventsSection::event_count);
                let target_idx = if count == 0 { 0 } else { active.min(count - 1) };
                let ev = build_inserted_event(
                    self.shell.doc.script(),
                    target_idx,
                    false,
                    self.shell.settings.timing.default_duration_ms,
                );
                let cmd = insert_before(self.shell.doc.script(), target_idx, ev)
                    .map_err(|e| AppError::Edit(e.to_string()))?;
                self.commit_and_sync("insert before", cmd, CommitType::ORDER)?;
                self.shell
                    .doc
                    .set_selection(Some(target_idx), &[target_idx]);
                self.shell
                    .grid
                    .model
                    .set_selection(Some(target_idx), &[target_idx]);
                self.shell.grid.scroll_to_active();
                self.shell.editbox.request_focus = true;
            }
            "subtitle/insert/after" => {
                let count = self
                    .shell
                    .doc
                    .script()
                    .events_section()
                    .map_or(0, ass_core::EventsSection::event_count);
                let (new_idx, cmd) = if count == 0 {
                    let mut ev = build_inserted_event(
                        self.shell.doc.script(),
                        0,
                        true,
                        self.shell.settings.timing.default_duration_ms,
                    );
                    if let Some(snapped) = self.smart_time_after(0) {
                        ev.set_start(AssTime::from_ms_rounded(
                            snapped.start_ms.max(0).cast_unsigned(),
                        ));
                        ev.set_end(AssTime::from_ms_rounded(
                            snapped.end_ms.max(0).cast_unsigned(),
                        ));
                    }
                    let cmd = insert_before(self.shell.doc.script(), 0, ev)
                        .map_err(|e| AppError::Edit(e.to_string()))?;
                    (0, cmd)
                } else {
                    let target_idx = active.min(count - 1);
                    let prev_end_ms = self
                        .shell
                        .doc
                        .script()
                        .events_section()
                        .and_then(|s| s.get_event(target_idx))
                        .map_or(0, |e| i64::from(e.end().as_cs()) * 10);
                    let mut ev = build_inserted_event(
                        self.shell.doc.script(),
                        target_idx,
                        true,
                        self.shell.settings.timing.default_duration_ms,
                    );
                    if let Some(snapped) = self.smart_time_after(prev_end_ms) {
                        ev.set_start(AssTime::from_ms_rounded(
                            snapped.start_ms.max(0).cast_unsigned(),
                        ));
                        ev.set_end(AssTime::from_ms_rounded(
                            snapped.end_ms.max(0).cast_unsigned(),
                        ));
                    }
                    let cmd = insert_after(self.shell.doc.script(), target_idx, ev)
                        .map_err(|e| AppError::Edit(e.to_string()))?;
                    (target_idx + 1, cmd)
                };
                self.commit_and_sync("insert after", cmd, CommitType::ORDER)?;
                self.shell.doc.set_selection(Some(new_idx), &[new_idx]);
                self.shell
                    .grid
                    .model
                    .set_selection(Some(new_idx), &[new_idx]);
                self.shell.grid.scroll_to_active();
                self.shell.editbox.request_focus = true;
            }
            "edit/line/duplicate" => {
                let count = self
                    .shell
                    .doc
                    .script()
                    .events_section()
                    .map_or(0, ass_core::EventsSection::event_count);
                let mut sorted_sel: Vec<usize> =
                    sel.iter().copied().filter(|&i| i < count).collect();
                sorted_sel.sort_unstable();
                sorted_sel.dedup();
                if !sorted_sel.is_empty() {
                    let cmd = duplicate_selected(self.shell.doc.script(), &sorted_sel)
                        .map_err(|e| AppError::Edit(e.to_string()))?;
                    if !matches!(&cmd, EditCommand::Batch(v) if v.is_empty()) {
                        self.commit_and_sync("duplicate lines", cmd, CommitType::ORDER)?;
                        let new_sel: Vec<usize> = sorted_sel
                            .iter()
                            .enumerate()
                            .map(|(k, &orig)| orig + k + 1)
                            .collect();
                        let new_active = new_sel.first().copied();
                        self.shell.doc.set_selection(new_active, &new_sel);
                        self.shell.grid.model.set_selection(new_active, &new_sel);
                        self.shell.grid.scroll_to_active();
                    }
                }
            }
            "edit/line/delete" => {
                let first_sel = sel.iter().copied().min().unwrap_or(0);
                let cmd = delete_selected(self.shell.doc.script(), &sel)
                    .map_err(|e| AppError::Edit(e.to_string()))?;
                self.commit_and_sync("delete lines", cmd, CommitType::ORDER)?;
                let rem = self
                    .shell
                    .doc
                    .script()
                    .events_section()
                    .map_or(0, ass_core::EventsSection::event_count);
                if rem > 0 {
                    let next = first_sel.min(rem - 1);
                    self.shell.doc.set_selection(Some(next), &[next]);
                    self.shell.grid.model.set_selection(Some(next), &[next]);
                } else {
                    self.shell.doc.set_selection(None, &[]);
                    self.shell.grid.model.set_selection(None, &[]);
                }
                self.sync_audio_selection_from_active_line();
            }
            "edit/line/copy" => {
                self.clipboard = copy_lines(self.shell.doc.script(), &sel)
                    .map_err(|e| AppError::Edit(e.to_string()))?;
                self.shell.clipboard_preview_lines = self.clipboard.lines().count();
                self.shell.pending_copy_text = Some(self.clipboard.clone());
            }
            "edit/line/cut" => {
                let first_sel = sel.iter().copied().min().unwrap_or(0);
                let (clip, cmd) = cut_lines(self.shell.doc.script(), &sel)
                    .map_err(|e| AppError::Edit(e.to_string()))?;
                self.clipboard = clip;
                self.shell.clipboard_preview_lines = self.clipboard.lines().count();
                self.shell.pending_copy_text = Some(self.clipboard.clone());
                self.commit_and_sync("cut lines", cmd, CommitType::ORDER)?;
                let rem = self
                    .shell
                    .doc
                    .script()
                    .events_section()
                    .map_or(0, ass_core::EventsSection::event_count);
                if rem > 0 {
                    let next = first_sel.min(rem - 1);
                    self.shell.doc.set_selection(Some(next), &[next]);
                    self.shell.grid.model.set_selection(Some(next), &[next]);
                } else {
                    self.shell.doc.set_selection(None, &[]);
                    self.shell.grid.model.set_selection(None, &[]);
                }
                self.sync_audio_selection_from_active_line();
            }
            "edit/line/paste" => {
                if let Some(ext) = self.shell.pending_paste_text.take()
                    && !ext.trim().is_empty()
                    && (self.clipboard.is_empty()
                        || ext.contains("Dialogue:")
                        || ext.contains("Comment:"))
                {
                    self.clipboard = ext;
                    self.shell.clipboard_preview_lines = self.clipboard.lines().count();
                }
                if !self.clipboard.is_empty() {
                    let cmd = paste_lines(self.shell.doc.script(), active, &self.clipboard)
                        .map_err(|e| AppError::Edit(e.to_string()))?;
                    self.commit_and_sync("paste lines", cmd, CommitType::ORDER)?;
                }
            }
            "edit/line/paste/over" => {
                self.shell.clipboard_preview_lines = self.clipboard.lines().count();
                self.shell.dialogs.open = Some(ActiveDialog::PasteOver);
            }
            "edit/line/comment/toggle" => {
                let cmd = toggle_comment_selected(self.shell.doc.script(), &sel)
                    .map_err(|e| AppError::Edit(e.to_string()))?;
                self.commit_and_sync("toggle comment", cmd, CommitType::ORDER)?;
            }
            "subtitle/sort/start"
            | "subtitle/sort/end"
            | "subtitle/sort/style"
            | "subtitle/sort/actor"
            | "subtitle/sort/effect"
            | "subtitle/sort/layer" => {
                let key = match cmd_id {
                    "subtitle/sort/end" => SortKey::End,
                    "subtitle/sort/style" => SortKey::Style,
                    "subtitle/sort/actor" => SortKey::Actor,
                    "subtitle/sort/effect" => SortKey::Effect,
                    "subtitle/sort/layer" => SortKey::Layer,
                    _ => SortKey::Start,
                };
                let cmd = stable_sort(self.shell.doc.script(), key, false, None)
                    .map_err(|e| AppError::Edit(e.to_string()))?;
                if !matches!(&cmd, EditCommand::Batch(v) if v.is_empty()) {
                    self.commit_and_sync("sort all lines", cmd, CommitType::ORDER)?;
                }
            }
            "subtitle/sort/selected/start"
            | "subtitle/sort/selected/end"
            | "subtitle/sort/selected/style"
            | "subtitle/sort/selected/actor"
            | "subtitle/sort/selected/effect"
            | "subtitle/sort/selected/layer" => {
                let key = match cmd_id {
                    "subtitle/sort/selected/end" => SortKey::End,
                    "subtitle/sort/selected/style" => SortKey::Style,
                    "subtitle/sort/selected/actor" => SortKey::Actor,
                    "subtitle/sort/selected/effect" => SortKey::Effect,
                    "subtitle/sort/selected/layer" => SortKey::Layer,
                    _ => SortKey::Start,
                };
                let cmd = stable_sort(self.shell.doc.script(), key, false, Some(&sel))
                    .map_err(|e| AppError::Edit(e.to_string()))?;
                if !matches!(&cmd, EditCommand::Batch(v) if v.is_empty()) {
                    self.commit_and_sync("sort selected lines", cmd, CommitType::ORDER)?;
                }
            }
            "subtitle/select/all" => {
                self.shell.grid.model.select_all();
                let all = self.shell.grid.model.selected_indices();
                let act = self
                    .shell
                    .grid
                    .model
                    .active_row()
                    .or_else(|| all.first().copied());
                self.shell.doc.set_selection(act, &all);
            }
            "grid/swap" => {
                let mut sorted: Vec<usize> = sel.clone();
                sorted.sort_unstable();
                sorted.dedup();
                if sorted.len() == 2 {
                    let cmd = swap_lines(self.shell.doc.script(), sorted[0], sorted[1])
                        .map_err(|e| AppError::Edit(e.to_string()))?;
                    self.commit_and_sync("swap lines", cmd, CommitType::ORDER)?;
                }
            }
            "grid/move/up" => {
                let cmd = move_selection_up(self.shell.doc.script(), &sel)
                    .map_err(|e| AppError::Edit(e.to_string()))?;
                if !matches!(&cmd, EditCommand::Batch(v) if v.is_empty()) {
                    self.commit_and_sync("move lines up", cmd, CommitType::ORDER)?;
                    let shifted: Vec<usize> = sel.iter().map(|&i| i.saturating_sub(1)).collect();
                    let act = self.shell.doc.active_line().map(|i| i.saturating_sub(1));
                    self.shell.doc.set_selection(act, &shifted);
                    self.shell.grid.model.set_selection(act, &shifted);
                }
            }
            "grid/move/down" => {
                let count = self
                    .shell
                    .doc
                    .script()
                    .events_section()
                    .map_or(0, ass_core::EventsSection::event_count);
                let cmd = move_selection_down(self.shell.doc.script(), &sel)
                    .map_err(|e| AppError::Edit(e.to_string()))?;
                if !matches!(&cmd, EditCommand::Batch(v) if v.is_empty()) {
                    self.commit_and_sync("move lines down", cmd, CommitType::ORDER)?;
                    let max_idx = count.saturating_sub(1);
                    let shifted: Vec<usize> = sel
                        .iter()
                        .map(|&i| i.saturating_add(1).min(max_idx))
                        .collect();
                    let act = self
                        .shell
                        .doc
                        .active_line()
                        .map(|i| i.saturating_add(1).min(max_idx));
                    self.shell.doc.set_selection(act, &shifted);
                    self.shell.grid.model.set_selection(act, &shifted);
                }
            }
            "edit/line/join/concatenate" => {
                let sel_set: BTreeSet<usize> = sel.iter().copied().collect();
                let first = sel_set.iter().next().copied();
                let cmd = join_lines(
                    self.shell.doc.script(),
                    &sel_set,
                    &JoinMode::Concatenate {
                        separator: r"\N".to_owned(),
                    },
                )
                .map_err(|e| AppError::Edit(e.to_string()))?;
                self.commit_and_sync("join lines", cmd, CommitType::ORDER)?;
                if let Some(f) = first {
                    self.shell.doc.set_selection(Some(f), &[f]);
                    self.shell.grid.model.set_selection(Some(f), &[f]);
                }
                self.sync_audio_selection_from_active_line();
            }
            "edit/line/join/keep_first" => {
                let sel_set: BTreeSet<usize> = sel.iter().copied().collect();
                let first = sel_set.iter().next().copied();
                let cmd = join_lines(self.shell.doc.script(), &sel_set, &JoinMode::KeepFirst)
                    .map_err(|e| AppError::Edit(e.to_string()))?;
                self.commit_and_sync("join lines (keep first)", cmd, CommitType::ORDER)?;
                if let Some(f) = first {
                    self.shell.doc.set_selection(Some(f), &[f]);
                    self.shell.grid.model.set_selection(Some(f), &[f]);
                }
                self.sync_audio_selection_from_active_line();
            }
            "edit/line/join/as_karaoke" => {
                let sel_set: BTreeSet<usize> = sel.iter().copied().collect();
                let first = sel_set.iter().next().copied();
                let cmd = join_lines(self.shell.doc.script(), &sel_set, &JoinMode::AsKaraoke)
                    .map_err(|e| AppError::Edit(e.to_string()))?;
                self.commit_and_sync("join lines (as karaoke)", cmd, CommitType::ORDER)?;
                if let Some(f) = first {
                    self.shell.doc.set_selection(Some(f), &[f]);
                    self.shell.grid.model.set_selection(Some(f), &[f]);
                }
                self.sync_audio_selection_from_active_line();
            }
            "time/snap/start_video" | "time/snap/end_video" => {
                self.snap_selection_to_current_video_frame(
                    &sel,
                    active,
                    cmd_id == "time/snap/start_video",
                )?;
            }
            "time/snap/scene" => {
                self.snap_selection_to_scene(&sel, active)?;
            }
            "time/frame/current" => {
                self.shift_selection_to_current_frame(&sel, active)?;
            }
            "audio/open/blank" => {
                tools_host::open_procedural_audio(self, media::ProceduralAudioKind::Blank);
            }
            "audio/open/noise" => {
                tools_host::open_procedural_audio(self, media::ProceduralAudioKind::Noise);
            }
            "audio/save/clip" => {
                tools_host::save_audio_clip_dialog(self)?;
            }
            "video/frame/save" => {
                tools_host::save_video_frame_dialog(self, false)?;
            }
            "video/frame/save/raw" => {
                tools_host::save_video_frame_dialog(self, true)?;
            }
            "time/continuous/start" | "time/continuous/end" => {
                let mode = if cmd_id == "time/continuous/start" {
                    frame_tools::ContinuousMode::ChangeStart
                } else {
                    frame_tools::ContinuousMode::ChangeEnd
                };
                let cmd = frame_tools::make_times_continuous(self.shell.doc.script(), &sel, mode)
                    .map_err(|e| AppError::Edit(e.to_string()))?;
                if !matches!(&cmd, EditCommand::Batch(v) if v.is_empty()) {
                    let tracked = self.collect_time_edits_for_cmd(&cmd, |_, _, _| {
                        reconcile::TimingProvenance::AudioOrTyped
                    });
                    self.commit_and_sync_tracked(
                        "make times continuous",
                        cmd,
                        CommitType::TIMES,
                        &tracked,
                    )?;
                }
            }
            "edit/line/split/video" => {
                if let Some(frame) = self
                    .shell
                    .playback
                    .as_ref()
                    .map(playback::PlaybackController::current_frame)
                {
                    let tc = self.active_video_timecodes();
                    let split_time =
                        AssTime::from_cs(tc.frame_to_time_cs(frame, keyframes::TimeType::Start));
                    let cmd = split_line(
                        self.shell.doc.script(),
                        active,
                        SplitMode::AtTime(split_time),
                    )
                    .map_err(|e| AppError::Edit(e.to_string()))?;
                    if !matches!(&cmd, EditCommand::Batch(v) if v.is_empty()) {
                        self.commit_and_sync("split line at video", cmd, CommitType::ORDER)?;
                    }
                }
            }
            "edit/line/split/by_newline" => {
                let cmd = split_line(self.shell.doc.script(), active, SplitMode::ByHardNewline)
                    .map_err(|e| AppError::Edit(e.to_string()))?;
                if !matches!(&cmd, EditCommand::Batch(v) if v.is_empty()) {
                    self.commit_and_sync("split line", cmd, CommitType::ORDER)?;
                }
            }
            "edit/line/split/estimate" | "edit/line/split/preserve" => {
                let text = self
                    .shell
                    .doc
                    .script()
                    .events_section()
                    .and_then(|s| s.get_event(active))
                    .map_or("", AssEvent::text);
                let byte_pos = ui_dialogs_extra::resolve_split_byte_offset(
                    text,
                    self.shell.editbox.cursor_char_index(),
                );
                let preserve = cmd_id == "edit/line/split/preserve";
                let mode = if preserve {
                    SplitMode::PreserveTimes(byte_pos)
                } else {
                    SplitMode::AtCursor(byte_pos)
                };
                let desc = if preserve {
                    "split line (preserve times)"
                } else {
                    "split line (estimate times)"
                };
                let cmd = split_line(self.shell.doc.script(), active, mode)
                    .map_err(|e| AppError::Edit(e.to_string()))?;
                if !matches!(&cmd, EditCommand::Batch(v) if v.is_empty()) {
                    self.commit_and_sync(desc, cmd, CommitType::ORDER)?;
                }
            }
            "edit/line/split/by_karaoke" => {
                let mut sel_set: BTreeSet<usize> = sel.iter().copied().collect();
                if sel_set.is_empty() {
                    sel_set.insert(active);
                }
                let cmd = split_selected_by_karaoke(self.shell.doc.script(), &sel_set)
                    .map_err(|e| AppError::Edit(e.to_string()))?;
                if !matches!(&cmd, EditCommand::Batch(v) if v.is_empty()) {
                    self.commit_and_sync("split lines (karaoke)", cmd, CommitType::ORDER)?;
                }
            }
            "edit/find_next" | "subtitle/find/next" => {
                self.shell.dialogs.find_status_msg = None;
                if self.shell.dialogs.models.find_replace.query.is_empty() {
                    self.shell.dialogs.open = Some(ActiveDialog::Find);
                } else {
                    let _ = dialogs_exec::try_run_dialog_command(self, "dialog/find/next")?;
                }
            }
            "hlouis/select_by_style" => {
                let rep = quick_select_by_style(self.shell.doc.script(), active, false);
                if !rep.selection.is_empty() {
                    self.shell
                        .doc
                        .set_selection(rep.active_line, &rep.selection);
                    self.shell
                        .grid
                        .model
                        .set_selection(rep.active_line, &rep.selection);
                }
                self.shell.status_message = rep.message_en;
            }
            "hlouis/clean_whitespace" => {
                let sel_set: BTreeSet<usize> = sel.iter().copied().collect();
                let rep = clean_whitespace(
                    self.shell.doc.script(),
                    &sel_set,
                    self.shell.dialogs.hlouis_clean_opts,
                );
                if rep.changed_count > 0 {
                    self.commit_and_sync("HLouis clean whitespace", rep.command, CommitType::TEXT)?;
                }
                self.shell.status_message = rep.message_en;
            }
            "automation/template_doctor" => {
                self.shell.dialogs.template_diags = lint_script(self.shell.doc.script());
                self.shell.dialogs.open = Some(ActiveDialog::TemplateDoctor);
            }
            "automation/auto_leadin" => {
                dialogs_exec::execute_auto_leadin(self)?;
            }
            "automation/clean_tags" => {
                dialogs_exec::execute_clean_tags(self)?;
            }
            "automation/select_overlaps" => {
                dialogs_exec::execute_select_overlaps(self);
            }
            "automation/strip_tags" => {
                dialogs_exec::execute_strip_tags(self)?;
            }
            "automation/template_doctor/fix_all" => {
                let fixed = fix_all_safe(self.shell.doc.script());
                if fixed.fixed_lines > 0 {
                    self.commit_and_sync(
                        "Template Doctor fix all safe",
                        fixed.command,
                        CommitType::TEXT,
                    )?;
                }
            }
            "automation/kara_templater/apply" => {
                kara_templater::ensure_main_subtitle_target(
                    second_sub_bridge::edit_target_is_second(self),
                )
                .map_err(|e| AppError::Edit(e.to_string()))?;
                let mut clone = self.shell.doc.script().clone();
                let video_ctx = if self.video.width() > 0 && self.video.height() > 0 {
                    let tc = self.active_video_timecodes();
                    let (fps_num, fps_den, frame_times_ms) =
                        if let Some((num, den)) = tc.cfr_rational() {
                            (
                                u32::try_from(num).unwrap_or(24_000),
                                u32::try_from(den).unwrap_or(1_001),
                                Vec::new(),
                            )
                        } else {
                            let frame_count = self.video.frame_count().max(1);
                            let cs = self.cached_video_frame_times_cs(&tc, frame_count);
                            let ms = cs.iter().map(|&c| i64::from(c) * 10).collect();
                            (24_000, 1_001, ms)
                        };
                    Some(kara_templater::VideoContext {
                        width: self.video.width(),
                        height: self.video.height(),
                        aspect_ratio: 0.0,
                        aspect_ratio_type: 0,
                        fps_num,
                        fps_den,
                        frame_times_ms,
                        keyframes: self.active_video_keyframes(),
                    })
                } else {
                    None
                };
                let mut font_bytes = std::collections::HashMap::new();
                for name in fonts::collect_attached_fonts(&clone) {
                    if let Ok(bytes) = ui_dialogs_extra::extract_attachment_bytes(
                        &clone,
                        ui_dialogs_extra::AttachmentKind::Font,
                        &name,
                    ) {
                        let stem = name.rsplit_once('.').map_or(name.as_str(), |(s, _)| s);
                        font_bytes.entry(stem.to_ascii_lowercase()).or_insert(bytes);
                    }
                }
                for st in clone.styles() {
                    let spec = fonts::FontSpec::from_style(st);
                    let key = spec.family.to_ascii_lowercase();
                    if !font_bytes.contains_key(&key)
                        && let Some(path) =
                            self.fonts.font_file(&spec.family, spec.weight, spec.italic)
                        && let Ok(bytes) = fs::read(path)
                    {
                        font_bytes.insert(key, bytes);
                    }
                }
                let cfg = EngineConfig {
                    abort_on_lint_errors: self.shell.dialogs.kara_run_doctor_first,
                    video: video_ctx,
                    font_bytes,
                    ..EngineConfig::default()
                };
                let engine = KaraTemplater::new(cfg);
                let metrics = app_text_extents(self.shell.doc.script());
                let report = engine
                    .apply(&mut clone, &metrics)
                    .map_err(|e| AppError::Edit(e.to_string()))?;
                if !self.shell.dialogs.kara_keep_templates
                    && let Some(sec) = clone.events_section_mut()
                {
                    let mut to_remove: Vec<usize> = sec
                        .events()
                        .enumerate()
                        .filter_map(|(i, ev)| {
                            (ev.kind() == EventKind::Comment
                                && template_doctor::is_template_or_code_line(ev))
                            .then_some(i)
                        })
                        .collect();
                    for idx in to_remove.drain(..).rev() {
                        let _ = sec.remove_event(idx);
                    }
                }
                if let Some(cmd) = diff_events_command(self.shell.doc.script(), &clone) {
                    self.commit_and_sync("Karaoke Templater", cmd, CommitType::ORDER)?;
                }
                let summary = format!(
                    "Karaoke Templater: generated {} fx line(s) ({} karaoke line(s) processed, {} old fx stripped)",
                    report.generated_fx_lines,
                    report.processed_karaoke_lines,
                    report.stripped_fx_lines
                );
                self.shell.dialogs.kara_last_log = summary.clone();
                self.shell.status_message = summary;
            }
            "automation/kara_templater/strip_fx" => {
                let mut clone = self.shell.doc.script().clone();
                let removed = strip_fx_lines(&mut clone);
                if removed > 0
                    && let Some(cmd) = diff_events_command(self.shell.doc.script(), &clone)
                {
                    self.commit_and_sync("strip karaoke fx", cmd, CommitType::ORDER)?;
                }
                self.shell.status_message = format!("Removed {removed} fx line(s)");
            }
            "audio/commit" | "audio/commit/stay" => {
                self.commit_audio_selection(active)?;
            }
            "audio/commit/next" => {
                let prev_end_ms = self.shell.audio.active_selection.end_ms.max(0);
                self.execute_command("audio/commit")?;
                if let Some(next_idx) = self.shell.grid.model.next_visible_row(active) {
                    self.select_line(next_idx);
                    self.apply_smart_timing_to_untimed_line(next_idx, prev_end_ms);
                }
            }
            "audio/commit/prev" => {
                self.execute_command("audio/commit")?;
                if let Some(prev_idx) = self.shell.grid.model.prev_visible_row(active) {
                    self.select_line(prev_idx);
                }
            }
            "grid/line/next" => {
                if let Some(next_idx) = self.shell.grid.model.next_visible_row(active) {
                    self.select_line(next_idx);
                }
            }
            "grid/line/prev" => {
                if let Some(prev_idx) = self.shell.grid.model.prev_visible_row(active) {
                    self.select_line(prev_idx);
                }
            }
            "grid/fold/create" => {
                if self.shell.grid.model.create_fold_from_selection() {
                    self.persist_folds_to_doc();
                }
            }
            "grid/fold/toggle" => {
                if self.shell.grid.model.toggle_fold_at(active) {
                    self.persist_folds_to_doc();
                }
            }
            "grid/fold/remove" => {
                if self.shell.grid.model.remove_fold_at(active) {
                    self.persist_folds_to_doc();
                }
            }
            "grid/fold/expand_all" => {
                if self.shell.grid.model.expand_all_folds() {
                    self.persist_folds_to_doc();
                }
            }
            "grid/fold/collapse_all" => {
                if self.shell.grid.model.collapse_all_folds() {
                    self.persist_folds_to_doc();
                }
            }
            "grid/filter/toggle" => {
                self.shell.grid.filter.open = !self.shell.grid.filter.open;
            }
            "video/jump/start" => {
                if let Some(ev) = self
                    .shell
                    .doc
                    .script()
                    .events_section()
                    .and_then(|s| s.get_event(active))
                {
                    let start_ms = i64::from(ev.start().as_cs()) * 10;
                    if let Some(pb) = self.shell.playback.as_mut() {
                        pb.seek_line_start(start_ms);
                    }
                }
            }
            "video/jump/end" => {
                if let Some(ev) = self
                    .shell
                    .doc
                    .script()
                    .events_section()
                    .and_then(|s| s.get_event(active))
                {
                    let end_ms = i64::from(ev.end().as_cs()) * 10;
                    if let Some(pb) = self.shell.playback.as_mut() {
                        pb.seek_line_end(end_ms);
                    }
                }
            }
            "video/scene_detection/toggle" => {
                let next = !self.shell.settings.video.scene_detection;
                self.set_scene_detection_enabled(next);
            }
            "video/align" => {
                let w = self.video.width() as usize;
                let h = self.video.height() as usize;
                if w > 0 && h > 0 {
                    let opts = self.default_align_options_for_active(active);
                    self.apply_align_to_video(w / 2, h / 2, opts, None)?;
                }
            }
            "video/ycbcr_check" => {
                match dialogs_extra_bridge::check_ycbcr_mismatch_for_current_video(self) {
                    script_props::YCbCrMismatchDecision::NoAction => {
                        "YCbCr Matrix matches video.".clone_into(&mut self.shell.status_message);
                    }
                    script_props::YCbCrMismatchDecision::SetHeader(video_matrix) => {
                        dialogs_extra_bridge::apply_ycbcr_matrix(self, video_matrix)?;
                    }
                    script_props::YCbCrMismatchDecision::PromptUser {
                        script_matrix,
                        video_matrix,
                    } => {
                        let props =
                            script_props::ScriptProperties::from_script(self.shell.doc.script());
                        self.shell.ycbcr_mismatch = ui_dialogs_extra::YCbCrMismatchInfo {
                            script_matrix,
                            video_matrix,
                            script_res: format!("{}x{}", props.play_res_x, props.play_res_y),
                            video_res: format!("{}x{}", self.video.width(), self.video.height()),
                        };
                        self.shell.dialogs.open = Some(ActiveDialog::MismatchPrompt);
                    }
                }
            }
            "audio/timing/revert" => {
                self.revert_audio_timing_drag();
            }
            "video/close" => {
                self.close_video();
            }
            "audio/close" => {
                self.close_audio();
            }
            "video/hdr_mode/auto" => {
                self.shell.settings.video.hdr_mode = settings::HdrDisplayMode::Auto;
                self.video
                    .set_hdr_display_mode(settings::HdrDisplayMode::Auto);
            }
            "video/hdr_mode/passthrough" => {
                self.shell.settings.video.hdr_mode = settings::HdrDisplayMode::HdrPassthrough;
                self.video
                    .set_hdr_display_mode(settings::HdrDisplayMode::HdrPassthrough);
            }
            "video/hdr_mode/tone_map" => {
                self.shell.settings.video.hdr_mode = settings::HdrDisplayMode::ToneMapSdr;
                self.video
                    .set_hdr_display_mode(settings::HdrDisplayMode::ToneMapSdr);
            }
            "video/deinterlace/auto" => {
                self.shell.settings.video.deinterlace_mode = settings::DeinterlaceMode::Auto;
                self.video
                    .set_deinterlace_mode(settings::DeinterlaceMode::Auto);
            }
            "video/deinterlace/tff" => {
                self.shell.settings.video.deinterlace_mode =
                    settings::DeinterlaceMode::TopFieldFirst;
                self.video
                    .set_deinterlace_mode(settings::DeinterlaceMode::TopFieldFirst);
            }
            "video/deinterlace/bff" => {
                self.shell.settings.video.deinterlace_mode =
                    settings::DeinterlaceMode::BottomFieldFirst;
                self.video
                    .set_deinterlace_mode(settings::DeinterlaceMode::BottomFieldFirst);
            }
            "edit/style/bold"
            | "edit/style/italic"
            | "edit/style/underline"
            | "edit/style/strikeout" => {
                let sel_start = self.shell.editbox.last_sel_start_byte;
                let sel_end = self.shell.editbox.last_sel_end_byte;
                if second_sub_bridge::edit_target_is_second(self) {
                    if let Some(ref mut sec) = self.second_sub
                        && let Some(sec_active) = sec.doc.active_line()
                        && let Some((cmd, new_start, new_end, after_char)) =
                            ui_shell::build_inline_style_tag_edit(
                                sec.doc.script(),
                                sec_active,
                                cmd_id,
                                sel_start,
                                sel_end,
                            )
                    {
                        sec.commit_edit(cmd, CommitType::TEXT, "toggle style tag")
                            .map_err(|e| AppError::Edit(e.to_string()))?;
                        self.shell.editbox.last_sel_start_byte = new_start;
                        self.shell.editbox.last_sel_end_byte = new_end;
                        self.shell.editbox.last_cursor_byte = new_end;
                        self.shell.editbox.set_cursor_char_index(Some(after_char));
                        self.shell.editbox.active_line = None;
                        self.spell_sync.reset_keys();
                        if second_sub_bridge::video_target_is_second(self) {
                            self.transport.invalidate();
                        }
                    }
                } else if let Some(act) = self.shell.doc.active_line()
                    && let Some((cmd, new_start, new_end, after_char)) =
                        ui_shell::build_inline_style_tag_edit(
                            self.shell.doc.script(),
                            act,
                            cmd_id,
                            sel_start,
                            sel_end,
                        )
                {
                    self.commit_and_sync("toggle style tag", cmd, CommitType::TEXT)?;
                    self.shell.editbox.last_sel_start_byte = new_start;
                    self.shell.editbox.last_sel_end_byte = new_end;
                    self.shell.editbox.last_cursor_byte = new_end;
                    self.shell.editbox.set_cursor_char_index(Some(after_char));
                }
            }
            "time/length/decrease"
            | "time/length/increase"
            | "time/length/decrease/shift"
            | "time/length/increase/shift" => {
                let delta_cs = match cmd_id {
                    "time/length/decrease" => -10,
                    "time/length/increase" => 10,
                    "time/length/decrease/shift" => -100,
                    _ => 100,
                };
                if second_sub_bridge::edit_target_is_second(self) {
                    if let Some(ref mut sec) = self.second_sub {
                        let sec_sel = sec.doc.selection().to_vec();
                        let sec_active = sec.doc.active_line();
                        let indices: Vec<usize> = if !sec_sel.is_empty() {
                            sec_sel
                        } else if let Some(a) = sec_active {
                            vec![a]
                        } else {
                            Vec::new()
                        };
                        if let Some(cmd) =
                            ui_shell::build_adjust_length_cmd(sec.doc.script(), &indices, delta_cs)
                        {
                            sec.commit_edit(cmd, CommitType::TIMES, "adjust line length")
                                .map_err(|e| AppError::Edit(e.to_string()))?;
                            self.second_sub_range_sync_key = None;
                            if second_sub_bridge::video_target_is_second(self) {
                                self.transport.invalidate();
                            }
                        }
                    }
                } else {
                    let active_fallback = self.shell.doc.active_line();
                    let indices: &[usize] = if !sel.is_empty() {
                        &sel
                    } else if let Some(ref a) = active_fallback {
                        std::slice::from_ref(a)
                    } else {
                        &[]
                    };
                    if let Some(cmd) = ui_shell::build_adjust_length_cmd(
                        self.shell.doc.script(),
                        indices,
                        delta_cs,
                    ) {
                        let tracked = self.collect_time_edits_for_cmd(&cmd, |_, _, _| {
                            reconcile::TimingProvenance::AudioOrTyped
                        });
                        self.commit_and_sync_tracked(
                            "adjust line length",
                            cmd,
                            CommitType::TIMES,
                            &tracked,
                        )?;
                    }
                }
            }
            "tool/style_manager" => {
                self.shell.execute_command("tool/styles_manager");
                dialogs_exec::sync_dialog_on_open(self);
            }
            "video/deinterlace/off" => {
                self.shell.settings.video.deinterlace_mode = settings::DeinterlaceMode::Off;
                self.video
                    .set_deinterlace_mode(settings::DeinterlaceMode::Off);
            }
            _ => {
                if !dialogs_exec::try_run_dialog_command(self, cmd_id)?
                    && !second_sub_bridge::try_run_second_sub_command(self, cmd_id)?
                    && !visual_tools_bridge::try_run_visual_command(self, cmd_id)
                {
                    if from_pending_queue {
                        let mut deferred = std::mem::take(&mut self.shell.pending_commands);
                        self.shell.execute_command(cmd_id);
                        for next in self.shell.pending_commands.drain(..) {
                            if next != cmd_id {
                                deferred.push(next);
                            }
                        }
                        self.shell.pending_commands = deferred;
                    } else {
                        self.shell.execute_command(cmd_id);
                    }
                    if let Some(ref mut sec) = self.second_sub {
                        sec.set_active_line_filter(self.shell.grid.model.line_filter());
                    }
                    dialogs_exec::sync_dialog_on_open(self);
                }
            }
        }
        Ok(())
    }

    /// Persists the grid's current fold list into `[Aegisub Extradata]` (`_aegi_folddata`)
    /// and updates document selection if folding moved the active row.
    pub fn persist_folds_to_doc(&mut self) {
        let _ = self
            .shell
            .doc
            .sync_folds_to_script(self.shell.grid.model.folds());
        if let Some(act) = self.shell.grid.model.active_row() {
            self.shell.doc.set_selection(Some(act), &[act]);
        }
    }

    /// Runs `ass_tools::shift_times` (time-based) through `document` undo/redo.
    pub fn apply_shift_times(
        &mut self,
        amount_cs: u32,
        forward: bool,
        all_rows: bool,
    ) -> Result<(), AppError> {
        let sel_set: BTreeSet<usize> = if all_rows {
            BTreeSet::new()
        } else {
            self.shell.doc.selection().iter().copied().collect()
        };
        let opts = ShiftOptions {
            amount: ShiftAmount::TimeCs(amount_cs),
            direction: if forward {
                ShiftDirection::Forward
            } else {
                ShiftDirection::Backward
            },
            target: ShiftTarget::Both,
            affect: if all_rows {
                ShiftAffect::All
            } else {
                ShiftAffect::Selected(&sel_set)
            },
        };
        let cmd = shift_times(self.shell.doc.script(), opts)
            .map_err(|e| AppError::Edit(e.to_string()))?;
        let tracked = self
            .collect_time_edits_for_cmd(&cmd, |_, _, _| reconcile::TimingProvenance::AudioOrTyped);
        self.commit_and_sync_tracked("shift times", cmd, CommitType::TIMES, &tracked)
    }

    /// Runs `ass_tools::timing_post_process` through `document` undo/redo, recording
    /// `KeyframeSnapped` for boundaries that snapped onto a keyframe during Stage 1.
    pub fn apply_tpp(&mut self, opts: TppOptions<'_>) -> Result<(), AppError> {
        let cmd = timing_post_process(self.shell.doc.script(), opts);
        if matches!(&cmd, EditCommand::Batch(v) if v.is_empty()) {
            return Ok(());
        }
        let kf_cs_list = opts.keyframes.map(|k| k.keyframes_cs);
        let tc = self.active_video_timecodes();
        let kfs = self.active_video_keyframes();
        let tracked = self.collect_time_edits_for_cmd(&cmd, |boundary, new_t, _| {
            if let Some(kf_cs) = kf_cs_list
                && kf_cs.binary_search(&new_t.as_cs()).is_ok()
                && let Some(frame) = resolve_keyframe_for_cs(new_t.as_cs(), boundary, &tc, &kfs)
            {
                return reconcile::TimingProvenance::KeyframeSnapped { frame };
            }
            reconcile::TimingProvenance::AudioOrTyped
        });
        self.commit_and_sync_tracked("timing post-processor", cmd, CommitType::TIMES, &tracked)
    }

    /// Runs `ass_tools::find_and_replace` through `document` undo/redo.
    pub fn apply_find_replace(&mut self, opts: FindReplaceOptions<'_>) -> Result<usize, AppError> {
        let filtered_scope: Option<BTreeSet<usize>> =
            self.shell
                .grid
                .model
                .visible_slice()
                .map(|vis| match opts.scope {
                    ass_tools::SearchScope::All => vis.iter().copied().collect(),
                    ass_tools::SearchScope::Selected(sel) => {
                        vis.iter().copied().filter(|r| sel.contains(r)).collect()
                    }
                });
        let mut effective_opts = opts;
        if let Some(ref set) = filtered_scope {
            effective_opts.scope = ass_tools::SearchScope::Selected(set);
        }
        let (cmd, count) = find_and_replace_filtering(
            self.shell.doc.script(),
            effective_opts,
            self.shell.dialogs.find_skip_comments,
        )
        .map_err(|e| AppError::Edit(e.to_string()))?;
        if count > 0 {
            self.commit_and_sync("find and replace", cmd, CommitType::TEXT)?;
        }
        Ok(count)
    }

    /// Runs `ass_tools::select_lines` and updates active selection.
    pub fn apply_select_lines(&mut self, opts: SelectLinesOptions<'_>) -> Result<usize, AppError> {
        let cur: BTreeSet<usize> = self.shell.doc.selection().iter().copied().collect();
        let matched = select_lines(self.shell.doc.script(), &cur, opts)
            .map_err(|e| AppError::Edit(e.to_string()))?;
        let vec_sel: Vec<usize> = matched.into_iter().collect();
        let active = vec_sel.first().copied();
        self.shell.doc.set_selection(active, &vec_sel);
        self.shell.grid.model.set_selection(active, &vec_sel);
        Ok(vec_sel.len())
    }

    /// Runs `ass_tools::resample_resolution` and updates the document.
    pub fn apply_resample(&mut self, opts: &ResampleOptions) -> Result<(), AppError> {
        let cmd = resample_resolution(self.shell.doc.script(), opts)
            .map_err(|e| AppError::Edit(e.to_string()))?;
        self.commit_and_sync("resample resolution", cmd, CommitType::EVERYTHING)
    }

    /// Runs `ass_tools::resample_resolution_with_source_matrix` honoring `source_ycbcr_matrix`
    /// override and updates the document.
    pub fn apply_resample_with_source_matrix(
        &mut self,
        opts: &ResampleOptions,
        source_ycbcr_matrix: Option<&str>,
    ) -> Result<(), AppError> {
        let cmd = resample_resolution_with_source_matrix(
            self.shell.doc.script(),
            opts,
            source_ycbcr_matrix,
        )
        .map_err(|e| AppError::Edit(e.to_string()))?;
        self.commit_and_sync("resample resolution", cmd, CommitType::EVERYTHING)
    }

    fn commit_and_sync(
        &mut self,
        desc: &str,
        cmd: EditCommand,
        commit_type: CommitType,
    ) -> Result<(), AppError> {
        self.commit_and_sync_tracked(desc, cmd, commit_type, &[])
    }

    fn commit_and_sync_tracked(
        &mut self,
        desc: &str,
        cmd: EditCommand,
        commit_type: CommitType,
        tracked: &[(
            u64,
            reconcile::BoundaryKind,
            reconcile::TimingProvenance,
            AssTime,
        )],
    ) -> Result<(), AppError> {
        self.shell
            .doc
            .commit(desc, cmd, commit_type)
            .map_err(|e| AppError::Document(e.to_string()))?;
        self.stage1_tracker
            .record_commit_at_depth(self.shell.doc.undo_len(), tracked);
        if commit_type == CommitType::TIMES {
            self.sync_times_only_from_doc();
        } else if commit_type == CommitType::TEXT {
            self.sync_text_only_from_doc();
        } else {
            self.sync_ui_from_doc();
        }
        Ok(())
    }

    fn active_video_timecodes(&self) -> keyframes::Timecodes {
        self.shell
            .loaded_timecodes
            .clone()
            .unwrap_or_else(|| self.video.timecodes().clone())
    }

    fn active_video_keyframes(&self) -> Vec<u32> {
        if self.shell.loaded_keyframes.is_empty() {
            self.video.keyframes().to_vec()
        } else {
            self.shell.loaded_keyframes.clone()
        }
    }

    fn snap_selection_to_current_video_frame(
        &mut self,
        sel: &[usize],
        active: usize,
        is_start: bool,
    ) -> Result<(), AppError> {
        let Some(frame) = self
            .shell
            .playback
            .as_ref()
            .map(playback::PlaybackController::current_frame)
        else {
            return Ok(());
        };
        let tc = self.active_video_timecodes();
        let kfs = self.active_video_keyframes();
        let is_kf = kfs.binary_search(&frame).is_ok();
        let tt = if is_start {
            keyframes::TimeType::Start
        } else {
            keyframes::TimeType::End
        };
        let target_time = AssTime::from_cs(tc.frame_to_time_cs(frame, tt));
        let targets: Vec<usize> = if sel.is_empty() {
            vec![active]
        } else {
            sel.to_vec()
        };
        let mut changes = Vec::new();
        let mut tracked = Vec::new();
        if let Some(sec) = self.shell.doc.script().events_section() {
            for idx in targets {
                let Some(ev) = sec.get_event(idx) else {
                    continue;
                };
                let (before_start, before_end) = (ev.start(), ev.end());
                let (after_start, after_end) = if is_start {
                    (target_time, before_end.max(target_time))
                } else {
                    (before_start.min(target_time), target_time)
                };
                if after_start == before_start && after_end == before_end {
                    continue;
                }
                changes.push(ass_core::EventTimeChange {
                    index: idx,
                    before_start,
                    before_end,
                    after_start,
                    after_end,
                });
                let prov = if is_kf {
                    reconcile::TimingProvenance::KeyframeSnapped { frame }
                } else {
                    reconcile::TimingProvenance::FrameLocked { frame }
                };
                let boundary = if is_start {
                    reconcile::BoundaryKind::Start
                } else {
                    reconcile::BoundaryKind::End
                };
                tracked.push((ev.stable_id(), boundary, prov, target_time));
                if is_start && after_end != before_end {
                    tracked.push((
                        ev.stable_id(),
                        reconcile::BoundaryKind::End,
                        prov,
                        after_end,
                    ));
                } else if !is_start && after_start != before_start {
                    tracked.push((
                        ev.stable_id(),
                        reconcile::BoundaryKind::Start,
                        prov,
                        after_start,
                    ));
                }
            }
        }
        if !changes.is_empty() {
            let desc = if is_start {
                "snap start to video frame"
            } else {
                "snap end to video frame"
            };
            self.commit_and_sync_tracked(
                desc,
                EditCommand::ModifyEventTimes(changes),
                CommitType::TIMES,
                &tracked,
            )?;
        }
        Ok(())
    }

    fn shift_selection_to_current_frame(
        &mut self,
        sel: &[usize],
        active: usize,
    ) -> Result<(), AppError> {
        let Some(ev_sec) = self.shell.doc.script().events_section() else {
            return Ok(());
        };
        let count = ev_sec.event_count();
        if count == 0 {
            return Ok(());
        }
        let Some(frame) = self
            .shell
            .playback
            .as_ref()
            .map(playback::PlaybackController::current_frame)
        else {
            return Ok(());
        };
        let tc = self.active_video_timecodes();
        let target_cs = tc.frame_to_time_cs(frame, keyframes::TimeType::Start);
        let Some(active_start_cs) = ev_sec.get_event(active).map(|ev| ev.start().as_cs()) else {
            return Ok(());
        };
        let delta_cs = i64::from(target_cs) - i64::from(active_start_cs);
        let mut sel_set: BTreeSet<usize> = sel.iter().copied().filter(|&i| i < count).collect();
        if sel_set.is_empty() && active < count {
            sel_set.insert(active);
        }
        if sel_set.is_empty() {
            return Ok(());
        }
        let target_time_str = AssTime::from_cs(target_cs).to_ass_string();
        if delta_cs == 0 {
            let count_str = sel_set.len().to_string();
            let mut msg = String::new();
            if !self.shell.catalog.format_into(
                "status-shift-current-frame",
                &[("count", &count_str), ("time", &target_time_str)],
                &mut msg,
            ) {
                msg = format!("Shifted {count_str} line(s) to current frame ({target_time_str})");
            }
            self.shell.status_message = msg;
            return Ok(());
        }
        let mag = u32::try_from(delta_cs.unsigned_abs()).unwrap_or(u32::MAX);
        let opts = ShiftOptions {
            amount: ShiftAmount::TimeCs(mag),
            direction: if delta_cs >= 0 {
                ShiftDirection::Forward
            } else {
                ShiftDirection::Backward
            },
            target: ShiftTarget::Both,
            affect: ShiftAffect::Selected(&sel_set),
        };
        let cmd = shift_times(self.shell.doc.script(), opts)
            .map_err(|e| AppError::Edit(e.to_string()))?;
        if !matches!(&cmd, EditCommand::Batch(v) if v.is_empty()) {
            let tracked = self.collect_time_edits_for_cmd(&cmd, |_, _, _| {
                reconcile::TimingProvenance::FrameLocked { frame }
            });
            self.commit_and_sync_tracked(
                "shift subtitles to current frame",
                cmd,
                CommitType::TIMES,
                &tracked,
            )?;
        }
        let count_str = sel_set.len().to_string();
        let mut msg = String::new();
        if !self.shell.catalog.format_into(
            "status-shift-current-frame",
            &[("count", &count_str), ("time", &target_time_str)],
            &mut msg,
        ) {
            msg = format!("Shifted {count_str} line(s) to current frame ({target_time_str})");
        }
        self.shell.status_message = msg;
        Ok(())
    }

    fn snap_selection_to_video_frames(
        &mut self,
        sel: &[usize],
        active: usize,
    ) -> Result<(), AppError> {
        let tc = self.active_video_timecodes();
        let kfs = self.active_video_keyframes();
        let targets: Vec<usize> = if sel.is_empty() {
            vec![active]
        } else {
            sel.to_vec()
        };
        let cmd = frame_tools::snap_to_video_frames(self.shell.doc.script(), Some(&targets), &tc)
            .map_err(|e| AppError::Edit(e.to_string()))?;
        let tracked = self.collect_time_edits_for_cmd(&cmd, |boundary, new_t, _| {
            let tt = match boundary {
                reconcile::BoundaryKind::Start => keyframes::TimeType::Start,
                reconcile::BoundaryKind::End => keyframes::TimeType::End,
            };
            let frame = tc.time_cs_to_frame(new_t.as_cs(), tt);
            if kfs.binary_search(&frame).is_ok() {
                reconcile::TimingProvenance::KeyframeSnapped { frame }
            } else {
                reconcile::TimingProvenance::FrameLocked { frame }
            }
        });
        if !matches!(&cmd, EditCommand::Batch(v) if v.is_empty()) {
            self.commit_and_sync_tracked("snap to video frames", cmd, CommitType::TIMES, &tracked)?;
        }
        Ok(())
    }

    fn snap_selection_to_scene(&mut self, sel: &[usize], active: usize) -> Result<(), AppError> {
        let kfs = self.active_video_keyframes();
        if kfs.is_empty() {
            return self.snap_selection_to_video_frames(sel, active);
        }
        let tc = self.active_video_timecodes();
        let cur_frame = self
            .shell
            .playback
            .as_ref()
            .map_or(0, playback::PlaybackController::current_frame);
        let next_idx = kfs.partition_point(|&kf| kf <= cur_frame);
        let prev_kf = next_idx.checked_sub(1).map_or(0, |i| kfs[i]);
        let next_kf_end = kfs.get(next_idx).map_or_else(
            || self.video.frame_count().saturating_sub(1).max(prev_kf),
            |&kf| kf.saturating_sub(1).max(prev_kf),
        );
        let start_ms = u64::try_from(
            tc.frame_to_time_ms(prev_kf, keyframes::TimeType::Start)
                .max(0),
        )
        .unwrap_or(0);
        let end_ms = u64::try_from(
            tc.frame_to_time_ms(next_kf_end, keyframes::TimeType::End)
                .max(0),
        )
        .unwrap_or(0);
        let new_start = AssTime::from_ms_rounded(start_ms);
        let new_end = AssTime::from_ms_rounded(end_ms).max(new_start);
        let targets: Vec<usize> = if sel.is_empty() {
            vec![active]
        } else {
            sel.to_vec()
        };
        let Some(sec) = self.shell.doc.script().events_section() else {
            return Ok(());
        };
        let mut changes = Vec::with_capacity(targets.len());
        let mut tracked = Vec::with_capacity(targets.len() * 2);
        for &idx in &targets {
            let Some(ev) = sec.get_event(idx) else {
                continue;
            };
            let s_opt = (ev.start() != new_start).then_some(new_start);
            let e_opt = (ev.end() != new_end).then_some(new_end);
            if s_opt.is_some() || e_opt.is_some() {
                changes.push(ass_core::EventTimeChange {
                    index: idx,
                    before_start: ev.start(),
                    before_end: ev.end(),
                    after_start: new_start,
                    after_end: new_end,
                });
                if s_opt.is_some() {
                    tracked.push((
                        ev.stable_id(),
                        reconcile::BoundaryKind::Start,
                        reconcile::TimingProvenance::KeyframeSnapped { frame: prev_kf },
                        new_start,
                    ));
                }
                if e_opt.is_some() {
                    tracked.push((
                        ev.stable_id(),
                        reconcile::BoundaryKind::End,
                        reconcile::TimingProvenance::KeyframeSnapped { frame: next_kf_end },
                        new_end,
                    ));
                }
            }
        }
        if !changes.is_empty() {
            self.commit_and_sync_tracked(
                "snap to scene",
                EditCommand::ModifyEventTimes(changes),
                CommitType::TIMES,
                &tracked,
            )?;
        }
        Ok(())
    }

    fn commit_audio_selection(&mut self, active: usize) -> Result<(), AppError> {
        let r = self.shell.audio.active_selection;
        let new_start = AssTime::from_ms_rounded(u64::try_from(r.start_ms.max(0)).unwrap_or(0));
        let new_end =
            AssTime::from_ms_rounded(u64::try_from(r.end_ms.max(0)).unwrap_or(0)).max(new_start);
        let Some((stable_id, before_start, before_end)) = self
            .shell
            .doc
            .script()
            .events_section()
            .and_then(|s| s.get_event(active))
            .map(|ev| (ev.stable_id(), ev.start(), ev.end()))
        else {
            return Ok(());
        };
        if before_start == new_start && before_end == new_end {
            return Ok(());
        }
        let tc = self.active_video_timecodes();
        let kfs = self.active_video_keyframes();
        let mut tracked = Vec::new();
        if before_start != new_start {
            let prov = self
                .shell
                .audio
                .start_snapped_keyframe_ms
                .filter(|&ms| (ms - r.start_ms).abs() <= 10)
                .and_then(|ms| {
                    let cs = AssTime::from_ms_rounded(u64::try_from(ms.max(0)).ok()?).as_cs();
                    resolve_keyframe_for_cs(cs, reconcile::BoundaryKind::Start, &tc, &kfs)
                })
                .map_or(reconcile::TimingProvenance::AudioOrTyped, |frame| {
                    reconcile::TimingProvenance::KeyframeSnapped { frame }
                });
            tracked.push((stable_id, reconcile::BoundaryKind::Start, prov, new_start));
        }
        if before_end != new_end {
            let prov = self
                .shell
                .audio
                .end_snapped_keyframe_ms
                .filter(|&ms| (ms - r.end_ms).abs() <= 10)
                .and_then(|ms| {
                    let cs = AssTime::from_ms_rounded(u64::try_from(ms.max(0)).ok()?).as_cs();
                    resolve_keyframe_for_cs(cs, reconcile::BoundaryKind::End, &tc, &kfs)
                })
                .map_or(reconcile::TimingProvenance::AudioOrTyped, |frame| {
                    reconcile::TimingProvenance::KeyframeSnapped { frame }
                });
            tracked.push((stable_id, reconcile::BoundaryKind::End, prov, new_end));
        }
        let cmd = EditCommand::ModifyEventTimes(vec![ass_core::EventTimeChange {
            index: active,
            before_start,
            before_end,
            after_start: new_start,
            after_end: new_end,
        }]);
        self.commit_and_sync_tracked("audio timing", cmd, CommitType::TIMES, &tracked)
    }

    fn collect_time_edits_for_cmd(
        &self,
        cmd: &EditCommand,
        mut classify: impl FnMut(reconcile::BoundaryKind, AssTime, usize) -> reconcile::TimingProvenance,
    ) -> Vec<(
        u64,
        reconcile::BoundaryKind,
        reconcile::TimingProvenance,
        AssTime,
    )> {
        let mut out = Vec::new();
        if !self.stage1_tracker.is_active() {
            return out;
        }
        let Some(sec) = self.shell.doc.script().events_section() else {
            return out;
        };
        collect_cmd_time_edits(sec, cmd, &mut classify, &mut out);
        out
    }

    fn sync_audio_snap_and_spans(&mut self) {
        // Keep audio snap prefs synced cheaply (3 scalar copies) and cache inactive neighbour
        // spans keyed by `active_line` (invalidated by `sync_ui_from_doc`) so text-only edits
        // (`amend_text`) never scan `EventsSection` per frame.
        self.shell.audio.auto_snap_keyframes = self.shell.settings.audio.auto_snap_keyframes;
        self.shell.audio.snap_to_lines = self.shell.settings.audio.snap_to_lines;
        self.shell.audio.snap_distance_px = self.shell.settings.audio.snap_distance_px as f32;
        let active_idx = self.shell.doc.active_line().unwrap_or(0);
        if self.last_audio_inactive_line != Some(active_idx) {
            self.shell.audio.inactive_spans.clear();
            let row_count = self.shell.grid.model.row_count();
            if let Some(prev_i) = active_idx.checked_sub(1)
                && prev_i < row_count
            {
                let rt = self.shell.grid.model.row_timing(prev_i);
                self.shell
                    .audio
                    .inactive_spans
                    .push(timing_controller::TimeRangeMs {
                        start_ms: i64::from(rt.start_cs) * 10,
                        end_ms: i64::from(rt.end_cs) * 10,
                    });
            }
            if active_idx + 1 < row_count {
                let rt = self.shell.grid.model.row_timing(active_idx + 1);
                self.shell
                    .audio
                    .inactive_spans
                    .push(timing_controller::TimeRangeMs {
                        start_ms: i64::from(rt.start_cs) * 10,
                        end_ms: i64::from(rt.end_cs) * 10,
                    });
            }
            self.last_audio_inactive_line = Some(active_idx);
        }
    }

    /// Renders one complete application frame into `ui` and processes drag-and-drop + prompts.
    /// Canonical display title (`"HLouisSub v0"`) derived from the single app name/version constants.
    #[must_use]
    pub fn app_display_title() -> String {
        format!(
            "{} v{}",
            ui_shell::AppShell::APP_NAME,
            ui_shell::AppShell::APP_VERSION
        )
    }

    /// Returns `true` when the active UI theme is dark (for native titlebar dark/light sync).
    #[must_use]
    pub fn is_dark_theme(&self) -> bool {
        self.shell.is_dark_theme()
    }

    pub fn show(&mut self, ui: &mut Ui, clock: &dyn Clock) {
        let frame_now_ns = clock.now_ns();
        if self
            .pending_post_open
            .as_ref()
            .is_some_and(|p| p.frame_rendered)
        {
            self.flush_pending_post_open();
        }
        self.media_pre_show(clock);
        self.sync_audio_snap_and_spans();
        let active_idx = self.shell.doc.active_line().unwrap_or(0);
        self.sync_spellcheck(active_idx, frame_now_ns);
        visual_tools_bridge::sync_video_overlay_from_doc(self);
        second_sub_bridge::sync_pre_show(self);
        sign_tracker_host::poll_sign_tracker_job(self, Some(ui.ctx()));
        dialogs_exec::sync_dialog_on_open(self);
        let now_mins = self.resolve_local_now_minutes();
        self.shell.local_now_minutes = now_mins;
        self.shell.prefs_dialog.now_minutes = now_mins;
        let vid_adapter = VideoSupplierAdapter(self.video.as_ref());
        let aud_adapter = self.audio.as_deref().map(AudioColumnAdapter);
        let aud_ref: Option<&dyn ui_audio::AudioColumnProvider> = aud_adapter
            .as_ref()
            .map(|a| a as &dyn ui_audio::AudioColumnProvider);

        let style_preview = style_manager_bridge::SubtitleRendererPreview(self.renderer.as_ref());
        let font_bridge = dialogs_extra_bridge::FontProviderBridge(self.fonts.as_ref());
        self.shell.external_modal_open = self.notice.is_some()
            || self.first_run_import.prompt_open
            || self.pending_remembered_video.is_some()
            || self.second_sub_close_prompt_open
            || self.close_prompt_open;
        self.shell.show_with_providers_and_second_sub(
            ui,
            Some(&vid_adapter),
            aud_ref,
            Some(&style_preview),
            Some(&font_bridge),
            self.second_sub.as_mut(),
            clock,
        );
        self.shell.external_modal_open = false;
        second_sub_bridge::process_post_show(self);
        visual_tools_bridge::process_pending_visual_events(self);
        dialogs_extra_bridge::process_pending_extra_actions(self);
        if self.shell.automation_menu_opened_this_frame {
            automation_bridge::on_automation_menu_open(self);
        }
        self.shell.settings.general.save_on_close = self.shell.editbox.auto_save;
        if self.shell.dialogs.open != Some(ActiveDialog::Preferences) {
            self.poll_persist_ui_state(frame_now_ns);
        }

        // Process any dropped files from the OS (video / audio / subtitles by extension).
        let dropped = std::mem::take(&mut self.shell.dropped_files);
        let ctx = ui.ctx().clone();
        for p in dropped {
            if let Err(err) = self.open_any(&p, &ctx) {
                self.notify_error(format!("Open failed: {err}"));
            }
        }
        self.media_post_show(&ctx, clock);
        self.show_modal_prompts(&ctx);
        if let Some(ref mut pending) = self.pending_post_open {
            pending.frame_rendered = true;
            ctx.request_repaint();
        }
    }

    /// Drains any pending `Audio -> Spatial Sound` selection from the shell and ensures it is
    /// synchronized with `shell.settings.audio` for the native audio controller.
    #[inline]
    pub fn take_pending_spatial_mode(&mut self) -> Option<settings::SpatialSoundMode> {
        let mode = self.shell.pending_spatial_mode.take()?;
        self.shell.settings.audio.set_spatial_mode(mode);
        Some(mode)
    }

    /// Applies the pending Stage-2 reconciliation proposal as one undo step and updates
    /// affected grid rows incrementally (overlap + CPS).
    pub fn accept_reconciliation(
        &mut self,
    ) -> Result<Option<reconcile::ReconcileApplyResult>, AppError> {
        let Some(proposal) = self.pending_reconcile.take() else {
            return Ok(None);
        };
        let res = reconcile::apply_reconciliation(&mut self.shell.doc, &proposal)
            .map_err(|e| AppError::Document(e.to_string()))?;
        self.sync_times_only_from_doc();
        self.rebuild_markers();
        let applied_s = res.applied.to_string();
        let skipped_s = res.skipped_stale.to_string();
        let mut msg = String::new();
        let key = if res.applied == 0 {
            "reconcile-status-all-skipped"
        } else if res.skipped_stale > 0 {
            "reconcile-status-applied-skipped"
        } else {
            "reconcile-status-applied"
        };
        if self.shell.catalog.format_into(
            key,
            &[("applied", &applied_s), ("skipped", &skipped_s)],
            &mut msg,
        ) {
            self.notify_status(msg);
        }
        Ok(Some(res))
    }

    /// Dismisses the pending Stage-2 reconciliation banner without modifying the script.
    pub fn keep_stage1_timings(&mut self) {
        self.pending_reconcile = None;
    }

    fn show_reconcile_banner(&mut self, ctx: &egui::Context) {
        let Some(proposal) = self.pending_reconcile.as_ref() else {
            return;
        };
        let count_s = proposal.line_count().to_string();
        let frames_s = proposal.frame_range_label();
        let mut msg = String::new();
        if !self.shell.catalog.format_into(
            "reconcile-banner-message",
            &[("count", &count_s), ("frames", &frames_s)],
            &mut msg,
        ) {
            msg = format!("{count_s} timings snapped to keyframes moved {frames_s} frames");
        }
        let update_label = self
            .shell
            .catalog
            .get("reconcile-action-update")
            .unwrap_or("Update")
            .to_owned();
        let keep_label = self
            .shell
            .catalog
            .get("reconcile-action-keep")
            .unwrap_or("Keep")
            .to_owned();

        let mut do_update = false;
        let mut do_keep = false;
        egui::Area::new(egui::Id::unique("hlouis_reconcile_banner"))
            .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 4.0))
            .order(Order::Foreground)
            .interactable(true)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(&msg);
                        if ui.button(&update_label).clicked() {
                            do_update = true;
                        }
                        if ui.button(&keep_label).clicked() {
                            do_keep = true;
                        }
                    });
                });
            });
        if do_update {
            if let Err(err) = self.accept_reconciliation() {
                self.notify_error(format!("Reconcile failed: {err}"));
            }
        } else if do_keep {
            self.keep_stage1_timings();
        }
    }

    fn show_modal_prompts(&mut self, ctx: &egui::Context) {
        self.show_reconcile_banner(ctx);
        let pal = self.shell.theme.palette().clone();
        let close_label = self
            .shell
            .catalog
            .get("dlg-close-window")
            .unwrap_or("Close window")
            .to_owned();

        if let Some(msg) = self.notice.clone() {
            self.show_notice_modal(ctx, &msg, &close_label, &pal);
        }

        if self.first_run_import.prompt_open {
            self.show_first_run_import_modal(ctx, &close_label, &pal);
        }

        if self.pending_remembered_video.is_some() {
            self.show_remembered_video_dialog(ctx);
        }

        if self.second_sub_close_prompt_open {
            self.show_second_sub_close_prompt(ctx);
        }

        if self.close_prompt_open {
            self.show_close_prompt(ctx);
        }
    }

    fn show_notice_modal(
        &mut self,
        ctx: &egui::Context,
        msg: &str,
        close_label: &str,
        pal: &theme::Palette,
    ) {
        let title = self
            .shell
            .catalog
            .get("dlg-notice-title")
            .unwrap_or("Notice")
            .to_owned();
        let ok_lbl = self.shell.catalog.get("btn-ok").unwrap_or("OK").to_owned();
        let mut dismiss = false;
        let (_, closed_x) = ui_theme::show_modal_dialog_window(
            ctx,
            egui::Id::unique("hlouis_notice_modal"),
            &title,
            close_label,
            egui::Vec2::new(416.0, 190.0),
            false,
            pal,
            |ui| {
                ui.label(msg);
                let enter_or_esc = ui.input_mut(|i| {
                    i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                        || i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)
                });
                if ui_theme::dialog_footer_buttons(ui, [(&ok_lbl, true, true)])[0] || enter_or_esc {
                    dismiss = true;
                }
            },
        );
        if dismiss || closed_x {
            self.notice = None;
        }
    }

    fn show_first_run_import_modal(
        &mut self,
        ctx: &egui::Context,
        close_label: &str,
        pal: &theme::Palette,
    ) {
        let dir_disp = self
            .first_run_import
            .detected_dir
            .as_ref()
            .map_or_else(String::new, |d| d.display().to_string());
        let title = self
            .shell
            .catalog
            .get("dlg-aegisub-import-title")
            .unwrap_or("Import Aegisub Settings")
            .to_owned();
        let found_lbl = self
            .shell
            .catalog
            .get("dlg-aegisub-import-found")
            .unwrap_or("Found an existing Aegisub configuration at:")
            .to_owned();
        let ask_lbl = self
            .shell
            .catalog
            .get("dlg-aegisub-import-ask")
            .unwrap_or("Import grid columns, colours, fonts, audio/timing options, and hotkeys?")
            .to_owned();
        let import_lbl = self
            .shell
            .catalog
            .get("btn-import")
            .unwrap_or("Import")
            .to_owned();
        let skip_lbl = self
            .shell
            .catalog
            .get("btn-skip")
            .unwrap_or("Skip")
            .to_owned();
        let mut do_accept = false;
        let mut do_decline = false;
        let (_, closed_x) = ui_theme::show_modal_dialog_window(
            ctx,
            egui::Id::unique("hlouis_aegisub_import_modal"),
            &title,
            close_label,
            egui::Vec2::new(480.0, 235.0),
            false,
            pal,
            |ui| {
                ui.label(&found_lbl);
                ui.monospace(&dir_disp);
                ui.add_space(6.0);
                ui.label(&ask_lbl);
                let esc = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
                let [imp_clicked, skip_clicked] = ui_theme::dialog_footer_buttons(
                    ui,
                    [(&import_lbl, true, true), (&skip_lbl, true, false)],
                );
                if imp_clicked {
                    do_accept = true;
                } else if skip_clicked || esc {
                    do_decline = true;
                }
            },
        );
        if do_accept {
            if let Err(err) = self.accept_aegisub_import() {
                self.first_run_import.prompt_open = false;
                self.notify_error(format!("Aegisub import failed: {err}"));
            }
        } else if do_decline || closed_x {
            self.decline_aegisub_import();
        }
    }

    fn show_unsaved_decision_modal(
        &self,
        ctx: &egui::Context,
        id: egui::Id,
        title: &str,
        msg: &str,
        size: egui::Vec2,
    ) -> UnsavedModalChoice {
        let mut choice = UnsavedModalChoice::None;
        let pal = self.shell.theme.palette();
        let close_label = self
            .shell
            .catalog
            .get("dlg-close-window")
            .unwrap_or("Close window");
        let save_lbl = self.shell.catalog.get("btn-save").unwrap_or("Save");
        let discard_lbl = self.shell.catalog.get("btn-discard").unwrap_or("Discard");
        let cancel_lbl = self.shell.catalog.get("btn-cancel").unwrap_or("Cancel");
        let (_, closed_x) = ui_theme::show_modal_dialog_window(
            ctx,
            id,
            title,
            close_label,
            size,
            false,
            pal,
            |ui| {
                ui.label(msg);
                let esc = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
                let [save_c, disc_c, canc_c] = ui_theme::dialog_footer_buttons(
                    ui,
                    [
                        (save_lbl, true, true),
                        (discard_lbl, true, false),
                        (cancel_lbl, true, false),
                    ],
                );
                if save_c {
                    choice = UnsavedModalChoice::Save;
                } else if disc_c {
                    choice = UnsavedModalChoice::Discard;
                } else if canc_c || esc {
                    choice = UnsavedModalChoice::Cancel;
                }
            },
        );
        if closed_x && choice == UnsavedModalChoice::None {
            return UnsavedModalChoice::Cancel;
        }
        choice
    }

    fn show_second_sub_close_prompt(&mut self, ctx: &egui::Context) {
        let sec_name = self
            .second_sub
            .as_ref()
            .and_then(|s| s.path.as_deref())
            .and_then(Path::file_name)
            .and_then(|n| n.to_str())
            .unwrap_or("second subtitle");
        let title = self
            .shell
            .catalog
            .get("dlg-second-close-title")
            .unwrap_or("Unsaved Second Subtitle Changes");
        let mut msg = String::new();
        if !self
            .shell
            .catalog
            .format_into("dlg-second-close-msg", &[("name", sec_name)], &mut msg)
        {
            msg = format!("Save changes to '{sec_name}' before closing?");
        }
        let choice = self.show_unsaved_decision_modal(
            ctx,
            egui::Id::unique("hlouis_second_sub_close_modal"),
            title,
            &msg,
            egui::Vec2::new(420.0, 170.0),
        );
        match choice {
            UnsavedModalChoice::Save => {
                self.second_sub_close_prompt_open = false;
                match self.save_second_subtitle_or_save_as() {
                    Ok(true) => self.force_close_second_subtitle(),
                    Ok(false) => {}
                    Err(e) => {
                        self.notify_error(format!("Save second subtitle failed: {e}"));
                    }
                }
            }
            UnsavedModalChoice::Discard => {
                self.force_close_second_subtitle();
            }
            UnsavedModalChoice::Cancel => {
                self.second_sub_close_prompt_open = false;
            }
            UnsavedModalChoice::None => {}
        }
    }

    fn show_remembered_video_dialog(&mut self, ctx: &egui::Context) {
        let Some(vid_path) = self.pending_remembered_video.clone() else {
            return;
        };
        let mut open_it = false;
        let mut dismiss = false;
        let vid_name = vid_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("video");
        let pal = self.shell.theme.palette().clone();
        let accent = ui_theme::rgba(pal.focus_ring);
        let close_label = self
            .shell
            .catalog
            .get("dlg-close-window")
            .unwrap_or("Close window")
            .to_owned();
        let title = self
            .shell
            .catalog
            .get("dlg-remembered-video-title")
            .unwrap_or("Open Video?")
            .to_owned();
        let msg = self
            .shell
            .catalog
            .get("dlg-remembered-video-msg")
            .unwrap_or("Open the video associated with this subtitle?")
            .to_owned();
        let yes_lbl = self
            .shell
            .catalog
            .get("btn-yes")
            .unwrap_or("Yes")
            .to_owned();
        let no_lbl = self.shell.catalog.get("btn-no").unwrap_or("No").to_owned();
        let (_, closed_x) = ui_theme::show_modal_dialog_window(
            ctx,
            egui::Id::unique("hlouis_remembered_video_modal"),
            &title,
            &close_label,
            egui::Vec2::new(420.0, 195.0),
            false,
            &pal,
            |ui| {
                ui.add_space(4.0);
                ui.vertical_centered(|ui| {
                    ui.label(egui::RichText::new(msg).size(13.5));
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new(vid_name)
                            .size(14.0)
                            .strong()
                            .color(accent),
                    );
                });
                let esc = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
                let enter =
                    ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
                let [yes_c, no_c] = ui_theme::dialog_footer_buttons(
                    ui,
                    [(&yes_lbl, true, true), (&no_lbl, true, false)],
                );
                if yes_c || enter {
                    open_it = true;
                } else if no_c || esc {
                    dismiss = true;
                }
            },
        );
        if open_it {
            self.pending_remembered_video = None;
            if let Err(err) = self.open_video(&vid_path, ctx) {
                self.notify_error(format!("Open video failed: {err}"));
            }
        } else if dismiss || closed_x {
            self.pending_remembered_video = None;
        }
    }

    fn show_close_prompt(&mut self, ctx: &egui::Context) {
        let main_dirty = self.shell.doc.is_dirty();
        let second_dirty = self
            .second_sub
            .as_ref()
            .is_some_and(second_sub::SecondSubController::has_unsaved_changes);
        let mut prompt_msg = String::new();
        match (main_dirty, second_dirty) {
            (true, true) => {
                if !self.shell.catalog.format_into(
                    "dlg-unsaved-main-second-msg",
                    &[("name", &self.shell.script_name)],
                    &mut prompt_msg,
                ) {
                    prompt_msg = format!(
                        "Save changes to '{}' and the second subtitle before closing?",
                        self.shell.script_name
                    );
                }
            }
            (false, true) => {
                self.shell
                    .catalog
                    .get("dlg-unsaved-second-msg")
                    .unwrap_or("Save changes to the second subtitle before closing?")
                    .clone_into(&mut prompt_msg);
            }
            _ => {
                if !self.shell.catalog.format_into(
                    "dlg-unsaved-main-msg",
                    &[("name", &self.shell.script_name)],
                    &mut prompt_msg,
                ) {
                    prompt_msg = format!(
                        "Save changes to '{}' before closing?",
                        self.shell.script_name
                    );
                }
            }
        }
        let title = self
            .shell
            .catalog
            .get("dlg-unsaved-changes-title")
            .unwrap_or("Unsaved Changes");
        let choice = self.show_unsaved_decision_modal(
            ctx,
            egui::Id::unique("hlouis_unsaved_close_modal"),
            title,
            &prompt_msg,
            egui::Vec2::new(420.0, 175.0),
        );
        match choice {
            UnsavedModalChoice::Save => {
                self.close_prompt_open = false;
                if main_dirty {
                    match self.save_or_save_as() {
                        Ok(true) => {}
                        Ok(false) => return,
                        Err(e) => {
                            self.notify_error(format!("Save failed: {e}"));
                            return;
                        }
                    }
                }
                if second_dirty {
                    match self.save_second_subtitle_or_save_as() {
                        Ok(true) => {}
                        Ok(false) => return,
                        Err(e) => {
                            self.notify_error(format!("Save second subtitle failed: {e}"));
                            return;
                        }
                    }
                }
                self.flush_ui_state_save();
                self.close_confirmed = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            UnsavedModalChoice::Discard => {
                self.close_prompt_open = false;
                self.flush_ui_state_save();
                self.close_confirmed = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            UnsavedModalChoice::Cancel => {
                self.close_prompt_open = false;
            }
            UnsavedModalChoice::None => {}
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UnsavedModalChoice {
    None,
    Save,
    Discard,
    Cancel,
}

/// Parses an `.srt` string into a [`ScriptFile`], converting SRT formatting tags via
/// [`mkv_import::srt_text_to_ass_into`].
pub fn parse_srt_to_script(raw: &str) -> Result<ScriptFile, AppError> {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    let stripped = raw.strip_prefix('\u{FEFF}').unwrap_or(raw);
    let normalized: std::borrow::Cow<'_, str> = if stripped.contains('\r') {
        std::borrow::Cow::Owned(stripped.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        std::borrow::Cow::Borrowed(stripped)
    };
    let mut text_buf = String::with_capacity(128);
    let mut idx = 0usize;
    let mut block_lines: Vec<&str> = Vec::new();

    let mut flush_block = |lines: &mut Vec<&str>| -> Result<(), AppError> {
        if lines.is_empty() {
            return Ok(());
        }
        let time_pos = lines.iter().position(|l| l.contains("-->"));
        if let Some(tp) = time_pos {
            let parts: Vec<&str> = lines[tp].split("-->").collect();
            if parts.len() != 2 {
                return Err(AppError::Document(format!(
                    "malformed SRT timing line: {}",
                    lines[tp]
                )));
            }
            let start = parse_srt_ts(parts[0].trim())
                .ok_or_else(|| AppError::Document(format!("invalid SRT start: {}", parts[0])))?;
            let end = parse_srt_ts(parts[1].trim())
                .ok_or_else(|| AppError::Document(format!("invalid SRT end: {}", parts[1])))?
                .max(start);
            let body = lines[tp + 1..].join("\n");
            text_buf.clear();
            srt_text_to_ass_into(&body, &mut text_buf);
            let mut ev = AssEvent::dialogue(start, end, text_buf.as_str());
            ev.set_kind(EventKind::Dialogue);
            sec.push_event(ev);
            idx += 1;
        }
        lines.clear();
        Ok(())
    };

    for line in normalized.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            flush_block(&mut block_lines)?;
        } else {
            block_lines.push(trimmed);
        }
    }
    flush_block(&mut block_lines)?;

    if idx == 0 {
        return Err(AppError::Document(
            "SRT file contained 0 valid subtitle cues".to_owned(),
        ));
    }
    Ok(script)
}

fn parse_srt_ts(raw: &str) -> Option<AssTime> {
    let clean = raw.split_whitespace().next()?;
    let (hms, ms_part) = clean.split_once(',').or_else(|| clean.split_once('.'))?;
    if ms_part.is_empty() || !ms_part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut it = hms.split(':');
    let h: u64 = it.next()?.parse().ok()?;
    let m: u64 = it.next()?.parse().ok()?;
    let s: u64 = it.next()?.parse().ok()?;
    if it.next().is_some() {
        return None;
    }
    // Normalize fractional seconds to 3-digit milliseconds (e.g. "5" -> 500 ms, "50" -> 500 ms).
    let ms: u64 = match ms_part.len() {
        1 => ms_part.parse::<u64>().ok()?.checked_mul(100)?,
        2 => ms_part.parse::<u64>().ok()?.checked_mul(10)?,
        3 => ms_part.parse::<u64>().ok()?,
        _ => ms_part[..3].parse::<u64>().ok()?,
    };
    let total_secs = h
        .checked_mul(3_600)?
        .checked_add(m.checked_mul(60)?)?
        .checked_add(s)?;
    let total_cs = total_secs
        .checked_mul(100)?
        .checked_add(ms.checked_add(5)? / 10)?;
    u32::try_from(total_cs).ok().map(AssTime::from_cs)
}

/// Helper to build a populated demo script with styles, karaoke, signs, comments, and `\N`.
#[must_use]
pub fn build_demo_script(line_count: usize) -> ScriptFile {
    let header = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\nStyle: Sign,Arial,42,&H00FFE080,&H000000FF,&H00000000,&H00000000,-1,0,0,0,100,100,0,0,1,2,0,8,10,10,10,1\nStyle: Romaji,Arial,44,&H00FFFFFF,&H0000FFFF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,8,10,10,10,1\nStyle: Translation,Arial,44,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n";
    let mut buf = String::with_capacity(header.len() + line_count.saturating_mul(112));
    buf.push_str(header);
    for i in 0..line_count {
        #[allow(clippy::cast_possible_truncation)]
        let s = (i as u32).saturating_mul(5);
        let start = AssTime::from_cs(s);
        let (prefix, dur_cs, style, effect, text) = match i % 20 {
            0 => (
                "Dialogue: 0,",
                180u32,
                "Sign",
                "",
                r"{\an8\pos(960,80)\blur2}Typeset sign / Tiêu đề cảnh",
            ),
            5 => (
                "Dialogue: 0,",
                240u32,
                "Romaji",
                "karaoke",
                r"{\k40}Yu{\k50}me {\k60}no {\k90}tsuzuki",
            ),
            10 => (
                "Comment: 0,",
                100u32,
                "Translation",
                "",
                "QC note: kiểm tra lại tên riêng nhân vật",
            ),
            15 => (
                "Dialogue: 0,",
                120u32,
                "Default",
                "",
                r"{\i1}Italic dialogue line\NPhụ đề tiếng Việt",
            ),
            _ => (
                "Dialogue: 0,",
                120u32,
                if i % 10 == 3 {
                    "Translation"
                } else {
                    "Default"
                },
                "",
                r"Sample subtitle dialogue line\NPhụ đề tiếng Việt (Ầ, ữ, ỗ)",
            ),
        };
        let end = AssTime::from_cs(s.saturating_add(dur_cs));
        buf.push_str(prefix);
        start.write_ass(&mut buf);
        buf.push(',');
        end.write_ass(&mut buf);
        buf.push(',');
        buf.push_str(style);
        buf.push_str(",,0,0,0,");
        buf.push_str(effect);
        buf.push(',');
        buf.push_str(text);
        buf.push('\n');
    }
    parse_ass(&buf).value
}

/// Populates `HLouis` style counts and Template Doctor diagnostics on `app`.
pub fn refresh_demo_diagnostics(app: &mut EditorApp) {
    app.shell.dialogs.hlouis_styles = build_style_counts(app.shell.doc.script());
    app.shell.dialogs.template_diags = lint_script(app.shell.doc.script());
}

fn collect_cmd_time_edits(
    sec: &ass_core::EventsSection,
    cmd: &EditCommand,
    classify: &mut impl FnMut(reconcile::BoundaryKind, AssTime, usize) -> reconcile::TimingProvenance,
    out: &mut Vec<(
        u64,
        reconcile::BoundaryKind,
        reconcile::TimingProvenance,
        AssTime,
    )>,
) {
    match cmd {
        EditCommand::ModifyEventTimes(_) | EditCommand::ModifyEventTime(_) => {
            let changes: &[ass_core::EventTimeChange] = match cmd {
                EditCommand::ModifyEventTimes(changes) => changes,
                EditCommand::ModifyEventTime(change) => std::slice::from_ref(change),
                _ => &[],
            };
            for ch in changes {
                let Some(ev) = sec.get_event(ch.index) else {
                    continue;
                };
                if ch.after_start != ch.before_start {
                    let prov = classify(reconcile::BoundaryKind::Start, ch.after_start, ch.index);
                    out.push((
                        ev.stable_id(),
                        reconcile::BoundaryKind::Start,
                        prov,
                        ch.after_start,
                    ));
                }
                if ch.after_end != ch.before_end {
                    let prov = classify(reconcile::BoundaryKind::End, ch.after_end, ch.index);
                    out.push((
                        ev.stable_id(),
                        reconcile::BoundaryKind::End,
                        prov,
                        ch.after_end,
                    ));
                }
            }
        }
        EditCommand::ModifyEvent {
            index,
            before,
            after,
        } => {
            if let Some(ev) = sec.get_event(*index) {
                if after.start() != before.start() {
                    let prov = classify(reconcile::BoundaryKind::Start, after.start(), *index);
                    out.push((
                        ev.stable_id(),
                        reconcile::BoundaryKind::Start,
                        prov,
                        after.start(),
                    ));
                }
                if after.end() != before.end() {
                    let prov = classify(reconcile::BoundaryKind::End, after.end(), *index);
                    out.push((
                        ev.stable_id(),
                        reconcile::BoundaryKind::End,
                        prov,
                        after.end(),
                    ));
                }
            }
        }
        EditCommand::Batch(cmds) => {
            for sub in cmds {
                collect_cmd_time_edits(sec, sub, classify, out);
            }
        }
        _ => {}
    }
}

pub(crate) fn resolve_keyframe_for_cs(
    cs: u32,
    boundary: reconcile::BoundaryKind,
    tc: &keyframes::Timecodes,
    keyframes: &[u32],
) -> Option<u32> {
    if keyframes.is_empty() {
        return None;
    }
    let tt = match boundary {
        reconcile::BoundaryKind::Start => keyframes::TimeType::Start,
        reconcile::BoundaryKind::End => keyframes::TimeType::End,
    };
    let pos = keyframes.partition_point(|&kf| tc.frame_to_time_cs(kf, tt) < cs);
    let mut best_kf = None;
    let mut best_diff = u32::MAX;
    for idx in [pos.checked_sub(1), Some(pos)].into_iter().flatten() {
        if let Some(&kf) = keyframes.get(idx) {
            let diff = tc.frame_to_time_cs(kf, tt).abs_diff(cs);
            if diff < best_diff {
                best_diff = diff;
                best_kf = Some(kf);
            }
        }
    }
    if best_diff <= 2 { best_kf } else { None }
}

/// Builds a single reversible [`EditCommand::Batch`] transforming `before`'s `[Events]`
/// into `after`'s `[Events]` without wiping the document's undo history.
fn diff_events_command(before: &ScriptFile, after: &ScriptFile) -> Option<EditCommand> {
    let before_evs: Vec<&AssEvent> = before
        .events_section()
        .map_or_else(Vec::new, |s| s.events().collect());
    let after_evs: Vec<&AssEvent> = after
        .events_section()
        .map_or_else(Vec::new, |s| s.events().collect());
    let common = before_evs.len().min(after_evs.len());
    let mut cmds = Vec::new();
    for i in 0..common {
        if before_evs[i] != after_evs[i] {
            cmds.push(EditCommand::ModifyEvent {
                index: i,
                before: Box::new(before_evs[i].clone()),
                after: Box::new(after_evs[i].clone()),
            });
        }
    }
    if before_evs.len() > after_evs.len() {
        let removed: Vec<(usize, AssEvent)> = (common..before_evs.len())
            .map(|i| (i, before_evs[i].clone()))
            .collect();
        cmds.push(EditCommand::DeleteEvents(removed));
    } else if after_evs.len() > before_evs.len() {
        for (i, ev) in after_evs.iter().enumerate().skip(common) {
            cmds.push(EditCommand::InsertEvent {
                index: i,
                event: (*ev).clone(),
            });
        }
    }
    if cmds.is_empty() {
        None
    } else {
        Some(EditCommand::Batch(cmds))
    }
}

impl EditorApp {
    /// Updates [`Self::frame_cache`] byte budget from `settings.video.frame_cache_max_mb`.
    pub fn sync_frame_cache_budget(&mut self) {
        let mb = self.shell.settings.video.frame_cache_max_mb.clamp(32, 4096);
        let bytes = usize::try_from(mb)
            .unwrap_or(256)
            .saturating_mul(1024 * 1024);
        self.frame_cache.set_budget(bytes);
    }

    /// Replaces the active video provider, clearing [`Self::frame_cache`] and resetting/restarting
    /// background scene detection cleanly.
    pub fn attach_video_provider(
        &mut self,
        video: Box<dyn VideoProvider>,
        video_path: Option<PathBuf>,
    ) {
        self.stop_playback();
        self.frame_cache.clear();
        self.scene_detect.cancel();
        sign_tracker_host::reset_for_video_change(self);
        self.video = video;
        self.video_path = video_path;
        let tc = self.video.timecodes().clone();
        let frame_count = self.video.frame_count();
        let kfs = if self.shell.keyframes_path.is_some() {
            self.shell.loaded_keyframes.clone()
        } else {
            self.video.keyframes().to_vec()
        };
        let w = self.video.width();
        let h = self.video.height();
        self.shell
            .attach_video(tc.clone(), frame_count, kfs.clone(), w, h);
        self.transport.invalidate();
        if self.shell.keyframes_path.is_none() {
            self.keyframe_ms = kfs
                .iter()
                .map(|&f| tc.frame_to_time_ms(f, keyframes::TimeType::Start))
                .collect();
        }
        self.rebuild_markers();
        dialogs_extra_bridge::sync_video_details_from_provider(self);
        crate::file_menu::on_video_attached(self);
        if self.shell.settings.video.scene_detection {
            self.maybe_start_scene_detection();
        }
    }

    /// Enables or disables background scene detection. When off, cancels immediately with zero cost.
    pub fn set_scene_detection_enabled(&mut self, enabled: bool) {
        self.shell.settings.video.scene_detection = enabled;
        if enabled {
            self.maybe_start_scene_detection();
        } else {
            self.scene_detect.cancel();
            if self.shell.keyframes_path.is_none() {
                let kfs = self.video.keyframes().to_vec();
                self.apply_detected_keyframes(&kfs);
            }
        }
    }

    /// Starts background scene detection for the active video if `settings.video.scene_detection`
    /// is enabled. Zero-cost no-op when disabled.
    pub fn maybe_start_scene_detection(&mut self) {
        if !self.shell.settings.video.scene_detection {
            return;
        }
        let cache_key = self.video.scene_cache_key().or_else(|| {
            self.video_path.as_deref().and_then(|p| {
                scene_detection::scene_cache_key_for_file_track(p, self.shell.active_video_track)
                    .ok()
            })
        });
        if let Some(ref key) = cache_key
            && self.scene_detect.active_key() == Some(key.as_str())
            && self.scene_detect.is_active()
        {
            return;
        }
        // 1. Check on-disk cache first (instant hit, zero decode).
        if let Some(ref key) = cache_key
            && self.scene_detect.try_load_cache(key)
        {
            let kfs = self.scene_detect.keyframes().to_vec();
            self.apply_detected_keyframes(&kfs);
            return;
        }
        // 2. Preferred source: piggy-back on the provider's index-verifier sequential decode.
        let fps = {
            let tc = self.active_video_timecodes();
            let f0 = tc.frame_to_time_ms(0, keyframes::TimeType::Exact);
            let f1 = tc.frame_to_time_ms(1, keyframes::TimeType::Exact);
            let dt = f1 - f0;
            (dt > 0).then(|| 1_000.0 / (dt as f64))
        };
        let consumer = self
            .scene_detect
            .prepare_verifier_consumer(cache_key.clone(), fps);
        if self.video.attach_scene_consumer(consumer) {
            return;
        }
        // 3. Fallback: low-priority background pass through the scene-detect worker.
        self.scene_detect.cancel();
        if let Some(source) = self.video.scene_detect_source() {
            let hit = self.scene_detect.start_with_source(source, cache_key, fps);
            if hit {
                let kfs = self.scene_detect.keyframes().to_vec();
                self.apply_detected_keyframes(&kfs);
            }
        }
    }

    /// Polls background scene detection for progressive keyframe batches (zero cost when idle).
    pub fn poll_scene_detection(&mut self) {
        if !self.scene_detect.is_running() {
            let (_, err) = self.scene_detect.poll();
            if let Some(msg) = err {
                self.notify_error(format!("Scene detection: {msg}"));
            }
            return;
        }
        let (updated, err) = self.scene_detect.poll();
        if let Some(msg) = err {
            self.notify_error(format!("Scene detection: {msg}"));
        }
        if updated {
            let kfs = self.scene_detect.keyframes().to_vec();
            self.apply_detected_keyframes(&kfs);
        }
    }

    fn apply_detected_keyframes(&mut self, kfs: &[u32]) {
        // External keyframe file loaded by the user ALWAYS wins.
        if self.shell.keyframes_path.is_some() {
            return;
        }
        let tc = self.active_video_timecodes();
        self.shell.loaded_keyframes = kfs.to_vec();
        if let Some(pb) = self.shell.playback.as_mut() {
            pb.set_keyframes(kfs.to_vec());
        }
        self.keyframe_ms = kfs
            .iter()
            .map(|&f| tc.frame_to_time_ms(f, keyframes::TimeType::Start))
            .collect();
        self.shell.video_details.keyframe_count = kfs.len();
        self.rebuild_markers();
    }

    /// Snaps a boundary timestamp using [`Self::snap_index`] (built with `SnapIndex::build_with_timecodes`
    /// for Aegisub Start/End keyframe midpoint semantics).
    #[must_use]
    pub fn snap_boundary_ms(&self, raw_ms: i64, threshold_ms: i64) -> Option<i64> {
        let cfg = timing_controller::TimingControllerConfig {
            snap_to_keyframes: self.shell.settings.audio.auto_snap_keyframes,
            snap_to_lines: self.shell.settings.audio.snap_to_lines,
            ..timing_controller::TimingControllerConfig::default()
        };
        let res = self.snap_index.snap_excluding(
            raw_ms,
            threshold_ms,
            None,
            &cfg,
            false,
            self.shell.doc.active_line(),
        );
        res.source.map(|_| res.snapped_ms)
    }

    /// Begins an audio timing marker drag on `self.shell.dialogue_timing` synced to the active line.
    pub fn begin_audio_timing_drag(&mut self, target: timing_controller::DragTarget) {
        if let Some(idx) = self.shell.doc.active_line()
            && let Some(ev) = self
                .shell
                .doc
                .script()
                .events_section()
                .and_then(|s| s.get_event(idx))
        {
            self.shell.dialogue_timing.select_line(idx, ev);
        }
        self.shell.dialogue_timing.begin_drag(target);
    }

    /// Updates an active audio timing drag using [`Self::snap_index`] and syncs the preview selection.
    pub fn update_audio_timing_drag(
        &mut self,
        pointer_ms: i64,
        snap_threshold_ms: i64,
        disable_snap: bool,
    ) -> timing_controller::SnapResult {
        let res = self.shell.dialogue_timing.update_drag(
            pointer_ms,
            snap_threshold_ms,
            disable_snap,
            &self.snap_index,
        );
        self.shell.audio.active_selection = self.shell.dialogue_timing.selection_ms();
        res
    }

    /// Cancels an in-progress audio timing drag via [`timing_controller::DialogueTimingController::revert`],
    /// restoring the last committed selection boundaries without modifying undo history.
    pub fn revert_audio_timing_drag(&mut self) {
        self.shell.dialogue_timing.revert();
        self.shell.audio.active_selection = self.shell.dialogue_timing.selection_ms();
        self.shell.audio.start_snapped_keyframe_ms = None;
        self.shell.audio.end_snapped_keyframe_ms = None;
    }

    fn default_align_options_for_active(&self, active: usize) -> align_to_video::AlignOptions {
        let script = self.shell.doc.script();
        let props = script_props::ScriptProperties::from_script(script);
        let alignment = script
            .events_section()
            .and_then(|s| s.get_event(active))
            .and_then(|ev| {
                let style_name = ev.style();
                script.styles().find(|st| st.name() == style_name)
            })
            .map_or(5, |st| {
                u8::try_from(st.alignment()).unwrap_or(5).clamp(1, 9)
            });
        align_to_video::AlignOptions {
            alignment,
            play_res_x: f64::from(props.play_res_x.max(1)),
            play_res_y: f64::from(props.play_res_y.max(1)),
            ..align_to_video::AlignOptions::default()
        }
    }

    /// Runs Aegisub "Align subtitle to video" on the active line using the current video frame
    /// and commits `\pos(x,y)` (and optional `\an`) as one undoable step.
    pub fn apply_align_to_video(
        &mut self,
        seed_x: usize,
        seed_y: usize,
        options: align_to_video::AlignOptions,
        set_an_tag: Option<u8>,
    ) -> Result<align_to_video::AlignResult, AppError> {
        let active = self
            .shell
            .doc
            .active_line()
            .ok_or_else(|| AppError::Edit("no active subtitle line".to_owned()))?;
        let frame = self
            .shell
            .playback
            .as_ref()
            .map_or(0, playback::PlaybackController::current_frame);
        let w = self.video.width() as usize;
        let h = self.video.height() as usize;
        let rgba = self
            .video
            .frame_rgba(frame)
            .ok_or_else(|| AppError::Media("current video frame is not available".to_owned()))?;
        let result = align_to_video::align_to_video(
            rgba,
            w,
            h,
            w.saturating_mul(4),
            seed_x,
            seed_y,
            options,
            &mut self.align_scratch,
        )
        .map_err(|e| AppError::Edit(e.to_string()))?;
        let ev = self
            .shell
            .doc
            .script()
            .events_section()
            .and_then(|s| s.get_event(active))
            .cloned()
            .ok_or_else(|| AppError::Edit("active subtitle line out of range".to_owned()))?;
        if let Some(cmd) = align_to_video::build_align_edit_command(active, &ev, result, set_an_tag)
        {
            self.commit_and_sync("align subtitle to video", cmd, CommitType::TEXT)?;
        }
        Ok(result)
    }
}

#[inline]
fn count_section_lines(sec: &Section) -> usize {
    match sec {
        Section::Preamble(lines) => lines.len(),
        Section::ScriptInfo(kv) | Section::AegisubGarbage(kv) => 1 + kv.entries.len(),
        Section::Fonts(r) | Section::Graphics(r) | Section::Unknown(r) => 1 + r.lines.len(),
        Section::Styles(st) => {
            1 + st.pre_format_entries.len()
                + usize::from(
                    st.raw_format_line.is_some()
                        || (st.should_emit_format_if_missing() && !st.format.is_empty()),
                )
                + st.entries.len()
        }
        Section::Events(ev) => {
            1 + ev.pre_format_entries().len()
                + usize::from(
                    ev.raw_format_line.is_some()
                        || (ev.should_emit_format_if_missing() && !ev.format.is_empty()),
                )
                + ev.entries().len()
        }
    }
}

fn init_autosave_slice_preamble(
    slice: &mut AutosaveSliceState,
    script: &ScriptFile,
    ev_sec_idx: usize,
    stem: String,
    commit: u64,
    now_ns: u64,
) {
    let Some(Section::Events(ev_sec)) = script.sections.get(ev_sec_idx) else {
        return;
    };
    let per_line = script.line_endings.as_deref();
    let default_le = script.line_ending;
    slice.active = true;
    slice.commit_id = commit;
    slice.stem = stem;
    slice.started_ns = now_ns;
    slice.events_sec_idx = ev_sec_idx;
    slice.next_entry_idx = 0;
    slice.buf.clear();
    slice.buf.reserve(
        ev_sec
            .entries()
            .len()
            .saturating_mul(152)
            .saturating_add(1024),
    );

    if ev_sec_idx > 0 {
        let prefix_script = ScriptFile {
            has_bom: script.has_bom,
            line_ending: script.line_ending,
            line_endings: script.line_endings.clone(),
            trailing_newline: false,
            sections: script.sections[..ev_sec_idx].to_vec(),
        };
        serialize_ass_into(&prefix_script, &mut slice.buf);
        slice.line_idx = prefix_script.sections.iter().map(count_section_lines).sum();
    } else {
        if script.has_bom {
            slice.buf.push('\u{FEFF}');
        }
        slice.line_idx = 0;
    }

    slice_start_line(&mut slice.buf, per_line, default_le, &mut slice.line_idx);
    slice.buf.push_str(&ev_sec.header);
    for entry in ev_sec.pre_format_entries() {
        slice_start_line(&mut slice.buf, per_line, default_le, &mut slice.line_idx);
        write_event_entry_body(&mut slice.buf, entry, &ev_sec.format);
    }
    if let Some(raw_fmt) = &ev_sec.raw_format_line {
        slice_start_line(&mut slice.buf, per_line, default_le, &mut slice.line_idx);
        slice.buf.push_str(raw_fmt);
    } else if ev_sec.should_emit_format_if_missing() && !ev_sec.format.is_empty() {
        slice_start_line(&mut slice.buf, per_line, default_le, &mut slice.line_idx);
        slice.buf.push_str("Format: ");
        for (i, col) in ev_sec.format.iter().enumerate() {
            if i > 0 {
                slice.buf.push_str(", ");
            }
            slice.buf.push_str(col);
        }
    }
}

#[inline]
fn slice_start_line(
    out: &mut String,
    per_line: Option<&[LineEnding]>,
    default_le: LineEnding,
    line_idx: &mut usize,
) {
    if *line_idx > 0 {
        let le = per_line
            .and_then(|v| v.get(*line_idx - 1).copied())
            .unwrap_or(default_le);
        out.push_str(le.as_str());
    }
    *line_idx += 1;
}

#[inline]
fn write_event_entry_body(out: &mut String, entry: &EventEntry, format: &[String]) {
    match entry {
        EventEntry::Event(ev) => write_event_line_into(out, ev, None, format),
        EventEntry::Comment(line) | EventEntry::Raw(line) => out.push_str(line),
        EventEntry::Blank => {}
    }
}

#[inline]
fn push_sanitized_single_line(out: &mut String, s: &str) {
    if !s.bytes().any(|b| matches!(b, b'\r' | b'\n')) {
        out.push_str(s);
        return;
    }
    for ch in s.chars() {
        if !matches!(ch, '\r' | '\n') {
            out.push(ch);
        }
    }
}

fn write_trailing_kv(
    out: &mut String,
    kv: &KeyValueSection,
    per_line: Option<&[LineEnding]>,
    default_le: LineEnding,
    line_idx: &mut usize,
) {
    slice_start_line(out, per_line, default_le, line_idx);
    out.push_str(&kv.header);
    for entry in &kv.entries {
        slice_start_line(out, per_line, default_le, line_idx);
        match entry {
            KeyValueEntry::KeyValue {
                key,
                separator,
                value,
            } => {
                push_sanitized_single_line(out, key);
                out.push_str(separator);
                push_sanitized_single_line(out, value);
            }
            KeyValueEntry::Comment(line) | KeyValueEntry::Raw(line) => out.push_str(line),
            KeyValueEntry::Blank => {}
        }
    }
}

fn write_trailing_raw(
    out: &mut String,
    raw: &RawSection,
    per_line: Option<&[LineEnding]>,
    default_le: LineEnding,
    line_idx: &mut usize,
) {
    slice_start_line(out, per_line, default_le, line_idx);
    out.push_str(&raw.header);
    for line in &raw.lines {
        slice_start_line(out, per_line, default_le, line_idx);
        out.push_str(line);
    }
}

fn write_trailing_section(
    out: &mut String,
    sec: &Section,
    per_line: Option<&[LineEnding]>,
    default_le: LineEnding,
    line_idx: &mut usize,
) {
    match sec {
        Section::Preamble(lines) => {
            for line in lines {
                slice_start_line(out, per_line, default_le, line_idx);
                out.push_str(line);
            }
        }
        Section::ScriptInfo(kv) | Section::AegisubGarbage(kv) => {
            write_trailing_kv(out, kv, per_line, default_le, line_idx);
        }
        Section::Fonts(raw) | Section::Graphics(raw) | Section::Unknown(raw) => {
            write_trailing_raw(out, raw, per_line, default_le, line_idx);
        }
        Section::Styles(st) => {
            let sub = ScriptFile {
                has_bom: false,
                line_ending: default_le,
                line_endings: None,
                trailing_newline: false,
                sections: vec![Section::Styles(st.clone())],
            };
            let s = serialize_ass(&sub);
            for line in s.split(default_le.as_str()) {
                slice_start_line(out, per_line, default_le, line_idx);
                out.push_str(line);
            }
        }
        Section::Events(_) => {}
    }
}

#[cfg(test)]
mod fidelity_tests {
    use super::*;
    use ass_core::parse_ass;

    #[test]
    fn audio_commit_rounds_ms_to_cs_like_aegisub_and_undoes_in_one_step_with_tracker_sync() {
        let raw = "\
[Script Info]
ScriptType: v4.00+

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,Test line
";
        let mut app = EditorApp::new(parse_ass(raw).value);
        let tc = keyframes::Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        app.shell.attach_video(tc, 240, vec![0, 24, 48], 640, 360);
        app.stage1_tracker.begin_stage1();
        app.select_line(0);

        // 1006 ms -> 101 cs (Aegisub rounds half-up), 2509 ms -> 251 cs (not 100 / 250).
        app.shell.audio.active_selection = timing_controller::TimeRangeMs {
            start_ms: 1006,
            end_ms: 2509,
        };
        app.shell.audio.start_snapped_keyframe_ms = Some(1001);
        app.shell.audio.end_snapped_keyframe_ms = None;

        // Verify range_for(Selection) also rounds instead of truncating.
        let sel_range = app
            .range_for(timing_controller::PlayRangeKind::Selection)
            .expect("selection range");
        assert_eq!(sel_range.start_ms, 1010);
        assert_eq!(sel_range.end_ms, 2510);

        app.execute_command("audio/commit").expect("audio commit");
        let ev = app.shell.doc.script().events().next().expect("ev");
        assert_eq!(ev.start(), AssTime::from_cs(101));
        assert_eq!(ev.end(), AssTime::from_cs(251));
        assert_eq!(app.stage1_tracker.tracked_line_count(), 1);

        // Single Ctrl+Z restores BOTH start and end and reverts BOTH stage1_tracker entries.
        app.execute_command("edit/undo").expect("undo");
        let ev = app.shell.doc.script().events().next().expect("ev");
        assert_eq!(ev.start(), AssTime::from_cs(0));
        assert_eq!(ev.end(), AssTime::from_cs(100));
        assert_eq!(app.stage1_tracker.tracked_line_count(), 0);
    }

    #[test]
    fn karaoke_templater_apply_and_strip_preserve_undo_history_as_single_steps() {
        let raw = "\
[Script Info]
ScriptType: v4.00+

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,{\\pos($center,$middle)}
Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,karaoke,{\\k50}Ka{\\k50}ra
";
        let mut app = EditorApp::new(parse_ass(raw).value);
        // Make a prior edit so we can verify its undo entry survives Karaoke Templater.
        let prior_cmd = EditCommand::ModifyEventText {
            index: 1,
            before: r"{\k50}Ka{\k50}ra".to_owned(),
            after: r"{\k60}Ka{\k40}ra".to_owned(),
        };
        app.commit_and_sync("prior edit", prior_cmd, CommitType::TEXT)
            .expect("prior edit");
        assert_eq!(app.shell.doc.script().events().count(), 2);

        // Apply Karaoke Templater -> generates fx lines without wiping undo history.
        app.execute_command("automation/kara_templater/apply")
            .expect("kara apply");
        assert!(app.shell.doc.script().events().count() > 2);
        assert!(app.shell.doc.can_undo());

        // Strip fx -> also one undoable step.
        app.execute_command("automation/kara_templater/strip_fx")
            .expect("strip fx");
        assert_eq!(app.shell.doc.script().events().count(), 2);

        // Undo strip_fx -> fx lines return.
        app.execute_command("edit/undo").expect("undo strip_fx");
        assert!(app.shell.doc.script().events().count() > 2);

        // Undo kara_templater/apply -> back to 2 lines with prior edit intact.
        app.execute_command("edit/undo").expect("undo apply");
        assert_eq!(app.shell.doc.script().events().count(), 2);
        assert_eq!(
            app.shell.doc.script().events().nth(1).unwrap().text(),
            r"{\k60}Ka{\k40}ra"
        );

        // Undo prior edit -> prior history survived intact!
        app.execute_command("edit/undo").expect("undo prior");
        assert_eq!(
            app.shell.doc.script().events().nth(1).unwrap().text(),
            r"{\k50}Ka{\k50}ra"
        );
    }

    #[test]
    fn srt_timestamp_parsing_handles_short_ms_overflow_and_whitespace_blocks() {
        assert_eq!(parse_srt_ts("00:00:01,5"), Some(AssTime::from_cs(150)));
        assert_eq!(parse_srt_ts("00:00:01,50"), Some(AssTime::from_cs(150)));
        assert_eq!(parse_srt_ts("00:00:01,500"), Some(AssTime::from_cs(150)));
        assert_eq!(parse_srt_ts("00:00:01,5059"), Some(AssTime::from_cs(151)));
        assert_eq!(parse_srt_ts("99999999:00:00,000"), None);
        assert_eq!(parse_srt_ts("00:00:01:02,500"), None);
        assert_eq!(parse_srt_ts("00:00:01,abc"), None);

        let srt = "\u{FEFF}1\r\n00:00:01,5 --> 00:00:02,0\r\nHello\r\n   \r\n2\r\n00:00:03,000 --> 00:00:02,000\r\nWorld\r\n";
        let script = parse_srt_to_script(srt).expect("parse srt");
        let evs: Vec<_> = script.events().collect();
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0].start(), AssTime::from_cs(150));
        assert_eq!(evs[0].end(), AssTime::from_cs(200));
        assert_eq!(evs[1].start(), AssTime::from_cs(300));
        assert_eq!(evs[1].end(), AssTime::from_cs(300));
    }

    #[test]
    fn resolve_keyframe_for_cs_binary_search_matches_linear_scan() {
        let tc = keyframes::Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let kfs: Vec<u32> = (0..2_000).map(|i| i * 24).collect();
        for cs in [0u32, 100, 101, 250, 1_000, 12_345, 99_999] {
            for boundary in [reconcile::BoundaryKind::Start, reconcile::BoundaryKind::End] {
                let tt = match boundary {
                    reconcile::BoundaryKind::Start => keyframes::TimeType::Start,
                    reconcile::BoundaryKind::End => keyframes::TimeType::End,
                };
                let mut best_kf = None;
                let mut best_diff = u32::MAX;
                for &kf in &kfs {
                    let diff = tc.frame_to_time_cs(kf, tt).abs_diff(cs);
                    if diff < best_diff {
                        best_diff = diff;
                        best_kf = Some(kf);
                    }
                }
                let expected = if best_diff <= 2 { best_kf } else { None };
                assert_eq!(resolve_keyframe_for_cs(cs, boundary, &tc, &kfs), expected);
            }
        }
    }

    #[test]
    fn w4_regressions_split_move_cut_and_dirty_second_sub_close() {
        let mut app = EditorApp::new_without_demo_media(build_demo_script(3));
        let tc = keyframes::Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        app.shell.attach_video(tc, 240, vec![0, 24, 48], 640, 360);

        // grid/move/up at first row does not shift selection or dirty undo.
        app.shell.doc.set_selection(Some(0), &[0, 2]);
        app.shell.grid.model.set_selection(Some(0), &[0, 2]);
        let before_undo = app.shell.doc.undo_len();
        app.execute_command("grid/move/up").expect("move up");
        assert_eq!(app.shell.doc.undo_len(), before_undo);
        assert_eq!(app.shell.doc.selection(), &[0, 2]);

        // edit/line/cut collapses selection cleanly like delete.
        app.shell.doc.set_selection(Some(2), &[2]);
        app.shell.grid.model.set_selection(Some(2), &[2]);
        app.execute_command("edit/line/cut").expect("cut last");
        assert_eq!(app.shell.doc.active_line(), Some(1));
        assert_eq!(app.shell.doc.selection(), &[1]);

        // edit/line/split/preserve keeps original start..end on both halves.
        app.select_line(0);
        let orig_ev = app.shell.doc.script().events().next().unwrap().clone();
        app.execute_command("edit/line/split/preserve")
            .expect("split preserve");
        let evs: Vec<_> = app.shell.doc.script().events().collect();
        assert_eq!(evs[0].start(), orig_ev.start());
        assert_eq!(evs[0].end(), orig_ev.end());
        assert_eq!(evs[1].start(), orig_ev.start());
        assert_eq!(evs[1].end(), orig_ev.end());

        // edit/line/split/video splits at current video frame timestamp.
        if let Some(pb) = app.shell.playback.as_mut() {
            pb.seek_frame(24);
        }
        let before_len = app.shell.doc.script().events().count();
        app.select_line(0);
        app.execute_command("edit/line/split/video")
            .expect("split video");
        assert_eq!(app.shell.doc.script().events().count(), before_len + 1);
    }

    #[test]
    fn p0_regressions_delete_cut_join_sync_audio_empty_shift_and_esc_style_editor() {
        struct ZeroClock;
        impl playback::Clock for ZeroClock {
            fn now_ns(&self) -> u64 {
                0
            }
        }

        let mut script = build_demo_script(3);
        {
            let ev_sec = script.ensure_events_section_mut();
            for (idx, (s, e)) in [(100, 200), (300, 450), (500, 700)].into_iter().enumerate() {
                if let Some(ev) = ev_sec.get_event_mut(idx) {
                    ev.set_start(AssTime::from_cs(s));
                    ev.set_end(AssTime::from_cs(e));
                }
            }
        }
        let mut app = EditorApp::new_without_demo_media(script);
        let tc = keyframes::Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        app.shell.attach_video(tc, 240, vec![0, 24, 48], 640, 360);
        app.sync_ui_from_doc();
        app.select_line(0);
        assert_eq!(app.shell.audio.active_selection.start_ms, 1000);
        assert_eq!(app.shell.audio.active_selection.end_ms, 2000);

        // Joining rows 0 & 1 re-syncs active_selection to joined range 1000..4500ms.
        app.shell.doc.set_selection(Some(0), &[0, 1]);
        app.shell.grid.model.set_selection(Some(0), &[0, 1]);
        app.execute_command("edit/line/join/concatenate")
            .expect("join");
        assert_eq!(app.shell.audio.active_selection.start_ms, 1000);
        assert_eq!(app.shell.audio.active_selection.end_ms, 4500);

        // Deleting row 0 re-syncs active_selection to remaining row (formerly row 2 -> 5000..7000ms).
        app.execute_command("edit/line/delete").expect("delete 0");
        assert_eq!(app.shell.audio.active_selection.start_ms, 5000);
        assert_eq!(app.shell.audio.active_selection.end_ms, 7000);

        // Cutting last remaining line clears active_selection to 0..0 & editbox.active_line to None.
        app.execute_command("edit/line/cut").expect("cut last");
        assert_eq!(app.shell.doc.active_line(), None);
        assert_eq!(app.shell.audio.active_selection.start_ms, 0);
        assert_eq!(app.shell.audio.active_selection.end_ms, 0);
        assert_eq!(app.shell.editbox.active_line, None);

        // P0-9: time/frame/current on empty events is a clean no-op (no fake status message).
        app.shell.status_message.clear();
        app.execute_command("time/frame/current")
            .expect("shift empty");
        assert_eq!(app.shell.status_message, "");

        // P0-6: Escape in EditorApp::show returns StyleEditor -> StyleManager when return_to_manager=true.
        app.shell.style_editor.return_to_manager = true;
        app.shell.dialogs.open = Some(ui_dialogs::ActiveDialog::StyleEditor);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let clock = ZeroClock;
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::Vec2::new(1120.0, 640.0),
                )),
                events: vec![egui::Event::Key {
                    key: egui::Key::Escape,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            },
            |ui| app.show(ui, &clock),
        );
        out.textures_delta.clear();
        assert_eq!(
            app.shell.dialogs.open,
            Some(ui_dialogs::ActiveDialog::StyleManager)
        );
    }

    #[test]
    fn w11_recover_candidate_marks_dirty_and_never_points_at_autosave_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let autosave_dir = dir.path().join("autosave");
        fs::create_dir_all(&autosave_dir).expect("mkdir");
        let mut script = ScriptFile::new_default();
        script.ensure_events_section_mut().insert_event(
            0,
            AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(200), "Recovered text"),
        );
        let bytes = serialize_ass(&script).into_bytes();
        let saved = autosave::write_autosave_now(&autosave_dir, "draft", &bytes, 5, None)
            .expect("write autosave");

        let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
        app.autosave_cfg.autosave_dir = autosave_dir.clone();
        "draft".clone_into(&mut app.shell.script_name);
        let found = app.check_crash_recovery();
        assert_eq!(found, 1);
        app.recover_candidate(0).expect("recover");

        assert!(app.shell.doc.is_dirty(), "recovered script must be dirty");
        assert_eq!(
            app.current_path,
            None,
            "current_path must not point at temp autosave path {}",
            saved.display()
        );
        assert_eq!(
            app.shell.doc.script().events().next().expect("ev").text(),
            "Recovered text"
        );
    }

    #[test]
    fn w11_execute_command_flushes_amend_before_duplicate_and_style_length_work() {
        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        app.sync_ui_from_doc();
        app.select_line(0);
        // Queue a pending amend on row 0 without explicit blur.
        app.shell
            .doc
            .amend_text(0, "typing", "Amended words")
            .expect("amend");
        assert!(app.shell.doc.amended_text_line().is_some());

        // D-06: execute_command must flush pending amend before running duplicate.
        app.execute_command("edit/line/duplicate")
            .expect("duplicate");
        assert!(app.shell.doc.amended_text_line().is_none());
        let rows: Vec<&str> = app
            .shell
            .doc
            .script()
            .events()
            .map(AssEvent::text)
            .collect();
        assert_eq!(rows, vec!["Amended words", "Amended words"]);

        // D-13: edit/style/bold & time/length/increase work cleanly via execute_command (Main).
        app.select_line(0);
        app.shell.editbox.last_sel_start_byte = 0;
        app.shell.editbox.last_sel_end_byte = 0;
        app.execute_command("edit/style/bold").expect("bold");
        assert!(
            app.shell
                .doc
                .script()
                .events()
                .next()
                .expect("row 0")
                .text()
                .contains(r"\b1"),
            "bold tag missing"
        );
        app.execute_command("time/length/increase").expect("len+");
        assert_eq!(
            app.shell
                .doc
                .script()
                .events()
                .next()
                .expect("row 0")
                .end()
                .as_cs(),
            510
        );

        // D-13: edit/style/italic & time/length/increase also target Editable Second Sub.
        let mut sec_script = ScriptFile::new_default();
        sec_script.ensure_events_section_mut().insert_event(
            0,
            AssEvent::dialogue(AssTime::from_cs(100), AssTime::from_cs(300), "Second"),
        );
        app.open_second_subtitle_script(sec_script, None, second_sub::SecondSubFormat::Ass);
        app.set_second_subtitle_mode(second_sub::SecondSubMode::Editable);
        app.set_second_subtitle_edit_target(second_sub::EditTarget::Second);
        if let Some(ref mut sec) = app.second_sub {
            sec.doc.set_selection(Some(0), &[0]);
        }
        app.shell.editbox.last_sel_start_byte = 0;
        app.shell.editbox.last_sel_end_byte = 0;
        app.execute_command("edit/style/italic")
            .expect("sec italic");
        app.execute_command("time/length/increase")
            .expect("sec len+");
        let sec_ev = app
            .second_sub
            .as_ref()
            .expect("sec")
            .doc
            .script()
            .events()
            .next()
            .expect("sec ev");
        assert!(sec_ev.text().contains(r"\i1"));
        assert_eq!(sec_ev.end().as_cs(), 310);
    }

    #[test]
    fn w11_settings_paths_and_undo_levels_apply_live_and_save_creates_backup_dir() {
        let dir = tempfile::tempdir().expect("tempdir");
        let custom_auto = dir.path().join("custom_autosave");
        let custom_bak = dir.path().join("custom_autoback");
        let doc_path = dir.path().join("sample.ass");
        fs::write(
            &doc_path,
            b"[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,Orig\n",
        )
        .expect("seed file");

        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        app.shell.settings.paths.autosave_dir = custom_auto.to_string_lossy().into_owned();
        app.shell.settings.paths.autobackup_dir = custom_bak.to_string_lossy().into_owned();
        // D-15: undo_levels sets min_steps floor when memory cap triggers eviction.
        app.shell.settings.general.undo_levels = 3;
        app.shell.settings.general.undo_memory_mb = 0;
        app.apply_settings_to_shell();

        assert_eq!(app.autosave_cfg.autosave_dir, custom_auto);
        assert_eq!(app.autosave_cfg.backup_dir, custom_bak);
        assert!(!custom_bak.exists());

        // D-09/I-07: first save_as automatically creates backup_dir and saves .ORIGINAL.ass.
        app.save_as(&doc_path).expect("save_as");
        assert!(
            custom_bak.exists(),
            "backup_dir should be created on save_as"
        );
        let bak_file = custom_bak.join(format!(
            "{}.ORIGINAL.ass",
            autosave::namespaced_doc_stem(Some(&doc_path), "untitled")
        ));
        assert!(bak_file.exists(), ".ORIGINAL.ass backup must exist");

        // D-15: undo budget respects settings.general.undo_levels (3) once >1 KiB minimum cap fills.
        let pad = "x".repeat(400);
        for i in 0..5 {
            let before = app
                .shell
                .doc
                .script()
                .events()
                .next()
                .expect("ev")
                .text()
                .to_owned();
            app.commit_and_sync(
                &format!("step {i}"),
                EditCommand::ModifyEventText {
                    index: 0,
                    before,
                    after: format!("v{i}_{pad}"),
                },
                CommitType::TEXT,
            )
            .expect("commit");
        }
        assert!(app.shell.doc.undo_len() <= 3);
    }

    #[test]
    fn w11_kara_templater_receives_video_context_from_app() {
        let raw = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1280\nPlayResY: 720\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nComment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,w, h = aegisub.video_size()\nComment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template line,!w!x!h!\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{\\k50}Hi\n";
        let mut app = EditorApp::new_without_demo_media(parse_ass(raw).value);
        let tc = keyframes::Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        app.video = Box::new(DummyVideoProvider::new(1280, 720, 240, 2));
        app.shell.attach_video(tc, 240, vec![0, 24], 1280, 720);
        app.execute_command("automation/kara_templater/apply")
            .expect("apply kara");
        let fx: Vec<&str> = app
            .shell
            .doc
            .script()
            .events()
            .filter(|e| e.effect() == "fx")
            .map(AssEvent::text)
            .collect();
        assert!(
            fx.iter().any(|t| t.contains("1280x720")),
            "expected aegisub.video_size() == 1280x720 in fx: {fx:?}"
        );

        // B-09: scene cache key differs by video track index on same file.
        let f = tempfile::NamedTempFile::new().expect("tmp");
        let k0 = scene_detection::scene_cache_key_for_file_track(f.path(), Some(0)).expect("k0");
        let k1 = scene_detection::scene_cache_key_for_file_track(f.path(), Some(1)).expect("k1");
        assert_ne!(k0, k1);
    }

    struct DummyTestClock(u64);
    impl playback::Clock for DummyTestClock {
        fn now_ns(&self) -> u64 {
            self.0
        }
    }

    #[test]
    fn w14_all_catalog_commands_drain_pending_to_zero_in_one_tick() {
        let raw = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Line 1\nDialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,Line 2\n";
        let mut app = EditorApp::new_without_demo_media(parse_ass(raw).value);
        app.shell.doc.set_selection(Some(0), &[0, 1]);
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));
        let clock = DummyTestClock(1_000_000_000);

        for cmd in commands::COMMANDS {
            if cmd.id == "app/new_window" {
                continue;
            }
            app.shell.dialogs.open = None;
            app.notice = None;
            app.close_prompt_open = false;
            app.second_sub_close_prompt_open = false;
            app.shell.file_menu.modal = None;
            app.shell.command_palette_open = false;

            app.shell.execute_command(cmd.id);
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| app.show(ui, &clock),
            );
            out.textures_delta.clear();
            assert!(
                app.shell.pending_commands.is_empty(),
                "command '{}' must drain pending_commands to 0 in 1 tick, left {:?}",
                cmd.id,
                app.shell.pending_commands
            );
        }
    }

    #[test]
    fn w14_open_autosave_selected_recovers_untitled_dirty_without_recent_pollution() {
        let dir = tempfile::tempdir().expect("tempdir");
        let orig_path = dir.path().join("original.ass");
        let autosave_path = dir.path().join("original.1234.AUTOSAVE.ass");
        let ass_content = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,Recovered line\n";
        fs::write(&orig_path, ass_content).expect("write orig");
        fs::write(&autosave_path, ass_content).expect("write autosave");

        let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
        app.shell.settings.paths.autosave_dir =
            dir.path().join("auto").to_string_lossy().into_owned();
        app.apply_settings_to_shell();
        app.open_file(&orig_path).expect("open orig");
        assert!(app.session_lock.is_some());
        assert_eq!(app.current_path.as_deref(), Some(orig_path.as_path()));
        let recents_before = app.shell.file_menu.recent_files.clone();

        app.shell.file_menu.pending_autosave_open = Some(autosave_path.clone());
        app.shell
            .pending_commands
            .push("file/open_autosave_selected".to_owned());
        let ctx = egui::Context::default();
        let clock = DummyTestClock(2_000_000_000);
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1280.0, 800.0),
                )),
                ..Default::default()
            },
            |ui| app.show(ui, &clock),
        );
        out.textures_delta.clear();

        assert!(
            app.current_path.is_none(),
            "autosave snapshot must open as untitled so Ctrl+S prompts Save As"
        );
        assert!(
            app.shell.doc.is_dirty(),
            "recovered autosave snapshot must be marked dirty"
        );
        assert!(
            app.session_lock.is_none(),
            "previous file session lock must be released"
        );
        assert_eq!(
            app.shell.file_menu.recent_files, recents_before,
            "autosave snapshot must not pollute recent_files"
        );
        assert_eq!(
            app.shell.doc.script().events().next().map(AssEvent::text),
            Some("Recovered line")
        );
    }

    #[test]
    fn w14_opus5_frame_sliced_autosave_5000_lines_and_mid_slice_invalidation() {
        use std::fmt::Write as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let mut raw = String::from(
            "\u{FEFF}[Script Info]\r\nTitle: Sliced 5k\r\nScriptType: v4.00+\r\nPlayResX: 1920\r\nPlayResY: 1080\r\n\r\n\
             [V4+ Styles]\r\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\r\n\
             Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\r\n\r\n\
             [Events]\r\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\r\n",
        );
        for i in 0..5_000 {
            let _ = write!(
                raw,
                "Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Line {i}\r\n"
            );
        }
        raw.push_str("\r\n[Aegisub Project Garbage]\r\nAudio File: dummy.wav\r\n");

        let mut app = EditorApp::new_without_demo_media(parse_ass(&raw).value);
        app.shell.settings.paths.autosave_dir = dir.path().to_string_lossy().into_owned();
        app.shell.settings.autosave.enabled = true;
        app.shell.settings.autosave.interval_seconds = 1;
        app.apply_settings_to_shell();
        app.shell.doc.mark_recovered_dirty();

        // (a) 5,000 events completes across exactly 2 poll_autosave ticks, matching serialize_ass byte-for-byte.
        app.poll_autosave(2_000_000_000).expect("slice 1");
        assert!(
            app.autosave_slice.active,
            "first 4,000-event slice must keep remaining 1,000 events active for next tick"
        );
        assert_eq!(app.autosave_in_flight, 0);
        assert!(app.next_autosave_repaint_delay(2_000_000_000).is_some());

        app.poll_autosave(2_016_000_000).expect("slice 2");
        assert!(
            !app.autosave_slice.active,
            "second tick finishes remaining 1,000 events + trailing sections"
        );
        assert_eq!(app.autosave_in_flight, 1);

        let written_path = app
            .flush_autosave()
            .expect("flush")
            .expect("autosave written path");
        let written_bytes = fs::read(&written_path).expect("read autosave");
        let expected_bytes = serialize_ass(app.shell.doc.script()).into_bytes();
        assert_eq!(written_bytes, expected_bytes);

        // (b) Editing mid-slice invalidates cleanly and restarts without corrupting the snapshot.
        let before0 = app
            .shell
            .doc
            .script()
            .events()
            .next()
            .expect("ev0")
            .text()
            .to_owned();
        app.commit_and_sync(
            "dirty",
            EditCommand::ModifyEventText {
                index: 0,
                before: before0,
                after: "Dirty 0".to_owned(),
            },
            CommitType::TEXT,
        )
        .expect("commit 0");

        app.poll_autosave(10_000_000_000)
            .expect("slice 1 restart test");
        assert!(app.autosave_slice.active);
        let old_slice_commit = app.autosave_slice.commit_id;

        let before1 = app
            .shell
            .doc
            .script()
            .events()
            .nth(1)
            .expect("ev1")
            .text()
            .to_owned();
        app.commit_and_sync(
            "mid-slice edit",
            EditCommand::ModifyEventText {
                index: 1,
                before: before1,
                after: "Edited mid-slice!".to_owned(),
            },
            CommitType::TEXT,
        )
        .expect("commit 1");

        // Next tick detects changed commit_id, cancels stale slice, and starts fresh at slice 0!
        app.poll_autosave(10_016_000_000)
            .expect("restarted slice 1");
        assert!(app.autosave_slice.active);
        assert_ne!(app.autosave_slice.commit_id, old_slice_commit);

        let updated_path = app
            .flush_autosave()
            .expect("flush updated")
            .expect("updated path");
        let updated_bytes = fs::read(&updated_path).expect("read updated");
        let expected_updated = serialize_ass(app.shell.doc.script()).into_bytes();
        assert_eq!(updated_bytes, expected_updated);
    }

    #[test]
    fn w14_audio_commit_prev_reconcile_sync_and_subtitle_save_second_sub() {
        let dir = tempfile::tempdir().expect("tempdir");
        let raw = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,A\nDialogue: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,B\n";
        let mut app = EditorApp::new_without_demo_media(parse_ass(raw).value);
        app.shell.doc.set_selection(Some(1), &[1]);
        app.shell.audio.active_selection = timing_controller::TimeRangeMs {
            start_ms: 3_100,
            end_ms: 4_200,
        };
        app.execute_command("audio/commit/prev")
            .expect("audio commit prev");
        assert_eq!(app.shell.doc.active_line(), Some(0));
        assert_eq!(
            app.shell
                .doc
                .script()
                .events()
                .nth(1)
                .expect("line 1")
                .start()
                .as_cs(),
            310
        );

        // accept_reconciliation updates audio selection & dialogue timing cleanly.
        let sid0 = app
            .shell
            .doc
            .script()
            .events()
            .next()
            .expect("ev0")
            .stable_id();
        app.pending_reconcile = Some(reconcile::ReconcileProposal {
            diff: keyframes::TimelineDiffReport {
                kind: keyframes::TimelineDiffKind::GlobalOffset {
                    offset_ns: 500_000_000,
                    mad_ns: 0,
                },
                sampled_anchors: 1,
                median_delta_ns: 500_000_000,
                mad_ns: 0,
                max_abs_delta_ns: 500_000_000,
                stage1_frames: 100,
                verified_frames: 100,
            },
            updates: vec![reconcile::PendingLineUpdate {
                stable_id: sid0,
                expected_start: Some(AssTime::from_cs(100)),
                expected_end: Some(AssTime::from_cs(200)),
                new_start: Some(AssTime::from_cs(150)),
                new_end: Some(AssTime::from_cs(250)),
                frame_delta: 1,
            }],
            min_frame_delta: 1,
            max_frame_delta: 1,
        });
        app.accept_reconciliation().expect("reconcile");
        assert_eq!(app.shell.audio.active_selection.start_ms, 1_500);
        assert_eq!(app.shell.audio.active_selection.end_ms, 2_500);
        assert_eq!(app.shell.dialogue_timing.selection_ms().start_ms, 1_500);

        // subtitle/save routes to active second subtitle when edit_target is Second.
        let sec_path = dir.path().join("sec.ass");
        fs::write(&sec_path, raw).expect("write sec");
        app.open_second_subtitle(&sec_path).expect("open sec");
        app.shell.second_sub_ui.editable = true;
        if let Some(ref mut sec) = app.second_sub {
            sec.set_mode(second_sub::SecondSubMode::Editable);
            sec.set_edit_target(second_sub::EditTarget::Second);
            let old = sec
                .doc
                .script()
                .events()
                .next()
                .expect("ev")
                .text()
                .to_owned();
            sec.commit_edit(
                EditCommand::ModifyEventText {
                    index: 0,
                    before: old,
                    after: "Sec edited".to_owned(),
                },
                CommitType::TEXT,
                "edit",
            )
            .expect("commit");
            assert!(sec.has_unsaved_changes());
        }
        app.execute_command("subtitle/save")
            .expect("save second sub");
        assert!(!app.second_sub.as_ref().expect("sec").has_unsaved_changes());
    }

    #[test]
    fn w14_backup_enabled_default_zoom_fingerprint_tracker_and_vfr_automation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("backup_check.ass");
        let ass = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Line 1\n";
        fs::write(&dest, ass).expect("seed dest");

        let mut app = EditorApp::new_without_demo_media(parse_ass(ass).value);
        app.shell.settings.paths.autobackup_dir =
            dir.path().join("autoback").to_string_lossy().into_owned();
        app.shell.settings.paths.autosave_dir =
            dir.path().join("autosave").to_string_lossy().into_owned();
        app.shell.settings.autosave.backup_enabled = false;
        app.apply_settings_to_shell();
        app.save_as(&dest).expect("save without backup");
        assert_eq!(
            fs::read_dir(&app.autosave_cfg.backup_dir).map_or(0, std::iter::Iterator::count),
            0,
            "backup_enabled=false must not create .ORIGINAL.ass"
        );

        app.shell.settings.autosave.backup_enabled = true;
        app.apply_settings_to_shell();
        app.save_as(&dest).expect("save with backup");
        assert_eq!(
            fs::read_dir(&app.autosave_cfg.backup_dir)
                .expect("read backup")
                .count(),
            1,
            "backup_enabled=true must create .ORIGINAL.ass"
        );

        // Fingerprint catches spectrum_freq_scale, EQ, Eye Comfort schedule, and layout_presets.
        let fp0 = app.compute_ui_state_fingerprint();
        app.shell.audio.spectrum_freq_scale = ui_audio::SpectrumFreqScale::Mel;
        let fp1 = app.compute_ui_state_fingerprint();
        assert_ne!(fp0, fp1);
        app.shell.settings.audio_eq_bands_db[0] = 6.0;
        let fp2 = app.compute_ui_state_fingerprint();
        assert_ne!(fp1, fp2);
        app.shell.settings.appearance.eye_comfort_schedule_enabled = true;
        let fp3 = app.compute_ui_state_fingerprint();
        assert_ne!(fp2, fp3);

        // Sign tracker preserves custom region_quad across dialog reopen, resets on video change,
        // and ignores cancelled background job results.
        let vtc = keyframes::Timecodes::from_vfr_ms(vec![0, 42, 83, 125]).expect("vfr");
        let vid = DummyVideoProvider::new(640, 360, 4, 2);
        app.video = Box::new(vid);
        app.shell.attach_video(vtc, 4, vec![0, 2], 640, 360);
        let auto_ctx = automation_bridge::build_video_context(&mut app).expect("video ctx");
        assert_eq!(auto_ctx.frame_times_ms.len(), 4);
        assert_eq!(auto_ctx.keyframes, vec![0, 2]);

        let custom_quad = [[10.0, 20.0], [110.0, 20.0], [110.0, 80.0], [10.0, 80.0]];
        app.shell.dialogs.motion_tracker.region_quad = custom_quad;
        sign_tracker_host::sync_motion_tracker_on_open(&mut app);
        assert_eq!(app.shell.dialogs.motion_tracker.region_quad, custom_quad);

        let (tx, rx) = std::sync::mpsc::channel();
        app.sign_tracker.active_job = Some(sign_tracker_host::SignTrackerJob {
            progress_done: std::sync::Arc::new(std::sync::atomic::AtomicU32::new(1)),
            total: 1,
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            rx,
            join_handle: None,
        });
        let _ = tx.send(Err("late result".to_owned()));
        sign_tracker_host::poll_sign_tracker_job(&mut app, None);
        assert_eq!(
            app.shell.dialogs.motion_tracker.status_msg.as_deref(),
            Some("Sign tracker cancelled.")
        );

        app.close_video();
        assert_eq!(app.shell.dialogs.motion_tracker.region_quad, [[0.0; 2]; 4]);

        // VisualOverlayEvent::SetMoveTimes writes \move(x1,y1,x2,y2,t1,t2) atomically.
        app.shell.doc.set_selection(Some(0), &[0]);
        app.shell
            .video
            .overlay
            .pending_events
            .push(ui_video::VisualOverlayEvent::SetMoveTimes {
                t1: Some(120),
                t2: Some(480),
            });
        visual_tools_bridge::process_pending_visual_events(&mut app);
        let txt = app.shell.doc.script().events().next().expect("ev").text();
        assert!(
            txt.contains("\\move(") && txt.contains(",120,480)"),
            "got {txt}"
        );
    }
}

pub mod file_menu;
