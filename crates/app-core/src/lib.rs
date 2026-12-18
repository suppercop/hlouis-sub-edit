//! End-to-end application core connecting [`ui_shell::AppShell`] to all logic crates
//! (`document`, `autosave`, `edit-ops`, `ass-tools`, `hlouis-tools`, `template-doctor`,
//! `kara-templater`, `mkv-subs`, `mkv-import`, `settings`, `playback`, `timing-controller`)
//! with media providers behind pure-Rust traits in [`media`].

#![forbid(unsafe_code)]
#![allow(clippy::cast_precision_loss, clippy::missing_errors_doc)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod automation_bridge;
pub mod bench_scenarios;
#[cfg(all(test, windows))]
mod core01_publication_tests;
mod dialogs_exec;
pub mod dialogs_extra_bridge;
mod linked_inputs;
pub mod media;
pub mod mkv_host;
pub mod owner_defaults;
pub mod reconcile;
mod recovery_draft;
#[cfg(test)]
mod recovery_owner_tests;
mod resample_source;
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
pub use ui_shell;

use ass_core::serializer::write_event_line_into;
use ass_core::{
    AssEvent, AssTime, EditCommand, EventEntry, EventKind, KeyValueEntry, KeyValueSection,
    LineEnding, RawSection, ScriptFile, Section, parse_ass, serialize_ass,
};
use ass_tools::{
    FindReplaceOptions, JoinMode, ResampleOptions, SelectLinesOptions, ShiftAffect, ShiftAmount,
    ShiftDirection, ShiftOptions, ShiftTarget, SplitMode, TppOptions, find_and_replace_filtering,
    join_lines, resample_resolution_for_video, select_lines, shift_times, split_line,
    split_selected_by_karaoke, timing_post_process_selected,
};
use audio_view::TimelineMarkerIndex;
use autosave::{
    AutosaveConfig, AutosaveWorker, RecoveryCandidate, cleanup_untitled_for_editor,
    discover_recoveries, is_autosave_filename, is_second_sub_autosave_filename,
    untitled_instance_stem, write_atomic,
};
use document::{CommitType, DiskStamp, DocumentController};
use edit_ops::{
    SortKey, build_inserted_event, copy_lines, cut_lines, delete_selected,
    duplicate_selected_with_active, insert_after, insert_before, paste_lines_nonempty, stable_sort,
    toggle_comment_selected,
};
use egui::{Order, Ui};
use hlouis_tools::{build_style_counts, quick_select_by_style};
use kara_templater::strip_fx_lines;
use media::{
    AudioColumnAdapter, AudioProvider, BasicFontProvider, DummyVideoProvider, FontProvider,
    PlainTextBoxRenderer, SubtitleRenderer, VideoProvider, VideoSupplierAdapter, WavAudioProvider,
};
use mkv_import::{TrackPickerModel, import_tracks_with_warnings_cancellable, srt_text_to_ass_into};
use mkv_subs::list_tracks_cancellable;
use playback::Clock;
use recovery_draft::{DraftStamp, RecoveryDraft};
use settings::{AppSettings, LinkedFilesMode};
pub use sign_tracker_host::wait_for_sign_tracker_job;
use std::collections::{BTreeSet, HashSet, VecDeque};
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
    doc_instance_id: u64,
    non_text_revision: u64,
    events_entry_len: usize,
    stem: String,
    started_ns: u64,
    events_sec_idx: usize,
    next_entry_idx: usize,
    event_ordinal: usize,
    line_idx: usize,
    buf: String,
    draft: Option<Box<RecoveryDraft>>,
}

impl AutosaveSliceState {
    #[inline]
    pub(crate) fn cancel(&mut self) {
        self.active = false;
        self.next_entry_idx = 0;
        self.event_ordinal = 0;
        self.line_idx = 0;
        self.buf.clear();
        self.draft = None;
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
    #[error("{0}")]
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
    #[error("encoding error ({encoding}): {message}")]
    UnmappableEncoding { encoding: String, message: String },
}

impl AppError {
    /// Returns the user-facing localized message without internal `thiserror` wrapper prefixes.
    #[must_use]
    pub fn user_message(&self) -> String {
        match self {
            Self::Io(err) => err.to_string(),
            Self::Document(msg)
            | Self::Autosave(msg)
            | Self::Edit(msg)
            | Self::Mkv(msg)
            | Self::Audio(msg)
            | Self::Media(msg)
            | Self::Settings(msg)
            | Self::UnmappableEncoding { message: msg, .. } => msg.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LossySaveContinuation {
    PendingUnsavedAction,
    CloseWindow,
    SecondSubAction(second_sub_bridge::PendingSecondSubAction),
}

struct KaraTemplaterJob {
    doc_instance_id: u64,
    start_commit_id: u64,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    done_rx: std::sync::mpsc::Receiver<Result<(ScriptFile, kara_templater::RunReport), String>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for KaraTemplaterJob {
    fn drop(&mut self) {
        self.cancel
            .store(true, std::sync::atomic::Ordering::Release);
        if let Some(handle) = self.handle.take() {
            automation4::reap_join_handle_nonblocking(handle);
        }
    }
}

/// `%APPDATA%\hlouis-sub-edit` (with the same fallbacks as before); a per-process temp folder in
/// test builds (`user_dirs::TEST_ISOLATION`), so tests never touch the owner's real profile.
fn app_user_data_dir() -> Option<PathBuf> {
    user_dirs::var_dir("APPDATA")
        .or_else(|| user_dirs::var_dir("LOCALAPPDATA"))
        .or_else(|| user_dirs::var_dir("XDG_CONFIG_HOME"))
        .or_else(|| user_dirs::var_dir("USERPROFILE"))
        .or_else(|| user_dirs::var_dir("HOME"))
        .map(|base| base.join("hlouis-sub-edit"))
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

type ClipboardImageWriter = fn(u32, u32, &[u8]) -> Result<(), String>;

/// Files dropped together, split by kind (relative order kept within each kind).
#[derive(Debug, Default)]
pub(crate) struct DropBatch {
    pub(crate) media: Vec<PathBuf>,
    pub(crate) subs: Vec<PathBuf>,
    pub(crate) aux: Vec<PathBuf>,
}

impl DropBatch {
    fn from_paths(paths: Vec<PathBuf>) -> Self {
        let mut batch = Self::default();
        for p in paths {
            if transport::is_video_path(&p) || transport::is_audio_path(&p) {
                batch.media.push(p);
            } else if classify_aux_subtitle_path(&p).is_some() {
                batch.aux.push(p);
            } else {
                batch.subs.push(p);
            }
        }
        batch
    }
}

/// In-flight autosave job metadata keyed by [`autosave::AutosaveWorker`] `job_id`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TrackedAutosaveJob {
    pub(crate) is_second: bool,
    pub(crate) commit_id: u64,
    pub(crate) cancelled: bool,
    doc_id: Option<u64>,
    draft: Option<DraftStamp>,
}

/// Catalog key of the status shown when a close request is refused by an open dialog.
const CLOSE_BLOCKED_STATUS_KEY: &str = "status-close-blocked-by-dialog";

/// Complete wired desktop editor application controller.
#[allow(clippy::struct_excessive_bools)]
pub struct EditorApp {
    pub shell: AppShell,
    pub current_path: Option<PathBuf>,
    pub mkv_source_path: Option<PathBuf>,
    // Only pickers from File > Open Subtitles may publish to its Recent list.
    mkv_picker_records_recent: bool,
    pub autosave_cfg: AutosaveConfig,
    applied_autosave_dir_preference: String,
    autosave_worker: Option<AutosaveWorker>,
    autosave_worker_dir: Option<PathBuf>,
    protected_autosave_draft: [Option<DraftStamp>; 2],
    autosave_in_flight: usize,
    autosave_stale_cancellations: usize,
    autosave_enqueued_commit: Option<u64>,
    pub(crate) autosave_queue: VecDeque<(bool, u64)>,
    pub(crate) autosave_jobs: std::collections::HashMap<u64, TrackedAutosaveJob>,
    pub(crate) autosave_slice: AutosaveSliceState,
    local_now_cache: Option<(u64, u16)>,
    session_lock: Option<autosave::SessionLock>,
    /// Non-blocking notice shown when the currently open file is also open in another window.
    pub open_in_other_window_notice: Option<String>,
    pub settings_path: Option<PathBuf>,
    pending_encoding_stamp: Option<(PathBuf, document::DiskStamp)>,
    pub clipboard: String,
    clipboard_reader: Option<fn() -> Option<String>>,
    pub close_prompt_open: bool,
    pub close_confirmed: bool,
    /// Set when a close request was refused because a modal holds user input; the host takes it
    /// to add native feedback (W20: a close request is never silently ignored).
    close_blocked_feedback: bool,
    /// The status bar shows the "close the open dialog first" refusal; it is cleared as soon as
    /// no blocking dialog remains (W22: it used to stay after the dialog closed).
    close_blocked_status: bool,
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
    last_audio_inactive_key: Option<AudioInactiveKey>,
    audio_inactive_index: AudioInactiveSpanIndex,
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
    /// Sorted keyframe/line-boundary snap index built with Aegisub Start/End midpoint timecodes.
    pub snap_index: timing_controller::SnapIndex,
    /// Reusable scratch buffer for zero-allocation "Align subtitle to video" flood fills.
    align_scratch: align_to_video::AlignScratch,
    /// Optional second subtitle controller (Mode A Reference only / Mode B Editable).
    pub second_sub: Option<second_sub::SecondSubController>,
    /// Unsaved-changes prompt before closing, replacing or locking the second subtitle.
    pub second_sub_close_prompt_open: bool,
    pub(crate) pending_second_sub_action: Option<second_sub_bridge::PendingSecondSubAction>,
    pub(crate) second_sub_last_autosave_ns: u64,
    pub(crate) second_sub_range_sync_key: Option<(Option<usize>, u64, u64)>,
    pub(crate) last_open_dialog: Option<ActiveDialog>,
    pub fallback_recovery_dir: Option<PathBuf>,
    pub(crate) recovery_origin_dir: Option<PathBuf>,
    pub(crate) second_sub_recovery_origin_dir: Option<PathBuf>,
    pub(crate) preserving_second_on_revert: bool,
    pub(crate) deferred_revert_preserve_second: bool,
    pub(crate) pending_post_open: Option<PendingPostOpen>,
    pub automation: automation_bridge::AutomationState,
    pub(crate) sign_tracker: sign_tracker_host::SignTrackerHostState,
    pub(crate) wake_ctx: Option<egui::Context>,
    global_hotkeys: GlobalHotkeysState,
    global_hotkeys_hook: Option<fn(bool) -> Result<(), String>>,
    color_eyedropper_owner: ColorEyedropperOwner,
    clipboard_image_writer: Option<ClipboardImageWriter>,
    known_folder_resolver: Option<fn(&str) -> Option<PathBuf>>,
    previous_session_unclean: Option<bool>,
    startup_update_check_started: bool,
    last_iface_panes: Option<(bool, bool)>,
    last_prefs_log_max_entries: Option<usize>,
    pub(crate) second_sub_untitled_seq: u64,
    untitled_seq: u64,
    pub(crate) second_sub_session_lock: Option<autosave::SessionLock>,
    /// `true` when the lock for the open second subtitle replaced a stale lock (a real crash).
    pub(crate) second_sub_lock_had_stale: bool,
    pub(crate) autosave_consecutive_errors: u32,
    pub(crate) autosave_backoff_until_ns: u64,
    last_autosave_error_notice: Option<(u64, String)>,
    pub(crate) pending_lossy_continuation: Option<LossySaveContinuation>,
    pub(crate) pending_lossy_microdvd_fps: Option<f64>,
    /// Commit the opt-out only if this pending UTF-8 retry writes successfully.
    pub(crate) pending_lossy_non_ass_opt_out: bool,
    pub(crate) pending_non_ass_continuation: Option<LossySaveContinuation>,
    pending_save_destination: Option<SaveDestinationObservation>,
    /// Drop waiting for the unsaved-changes prompt (nothing in it has been opened yet).
    pub(crate) pending_drop_batch: Option<DropBatch>,
    /// Mode B was forced by a recovered second subtitle instead of being chosen by the user.
    pub(crate) second_sub_editable_by_recovery: bool,
    kara_templater_job: Option<KaraTemplaterJob>,
    /// Tracks `(main_commit_id, second_commit_id)` right after an `Alt+Shift+3` (`Use main timing`)
    /// commit performed while `EditTarget::Main` is active so `Ctrl+Z`/`Ctrl+Y` reverts/reapplies it.
    pub(crate) cross_doc_undo_pair: Option<(u64, u64)>,
    pub(crate) cross_doc_redo_pair: Option<(u64, u64)>,
}

struct SaveDestinationObservation {
    path: PathBuf,
    second: bool,
    document_id: Option<u64>,
    previous: Option<DiskStamp>,
}

struct LockedSaveDestination {
    _guard: autosave::SaveLockGuard,
    path_changed: bool,
    observation: Option<SaveDestinationObservation>,
    publication: autosave::AtomicPublication,
}

#[derive(Clone, Copy)]
enum RecoveryErrorDisplay {
    Normal,
    AfterManualSave,
    LogOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AudioInactiveKey {
    is_second: bool,
    doc_instance_id: u64,
    non_text_rev: u64,
    active_line: Option<usize>,
    mode: u8,
    inc_comments: bool,
    row_count: usize,
    vis_start_ms: i64,
    vis_end_ms: i64,
}

const AUDIO_SPAN_BLOCK_SIZE: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AudioSpanEntry {
    start_ms: i64,
    end_ms: i64,
    row_idx: usize,
    is_comment: bool,
}

#[derive(Debug, Clone, Copy, Default)]
struct AudioSpanBlockMax {
    max_end_all: i64,
    max_end_dialogue: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AudioSpanIndexKey {
    is_second: bool,
    doc_instance_id: u64,
    non_text_rev: u64,
    row_count: usize,
}

/// Cached `O(log N + K)` interval index for audio `"All"` inactive-line span queries (`H-18`).
///
/// Built lazily only when `inactive_lines_mode == 3` (`All`) is active; steady-state scroll/zoom
/// queries traverse a compact chunked max-end segment tree on a fixed stack buffer with **zero**
/// heap allocations.
#[derive(Debug, Default)]
struct AudioInactiveSpanIndex {
    key: Option<AudioSpanIndexKey>,
    entries: Vec<AudioSpanEntry>,
    leaf_base: usize,
    seg: Vec<AudioSpanBlockMax>,
}

impl AudioInactiveSpanIndex {
    #[inline]
    const fn invalidate(&mut self) {
        self.key = None;
    }

    fn rebuild(&mut self, key: AudioSpanIndexKey, script: &ScriptFile) {
        self.entries.clear();
        if let Some(sec) = script.events_section() {
            let count = sec.event_count();
            self.entries.reserve(count);
            let mut sorted = true;
            let mut prev_start = i64::MIN;
            for (row_idx, ev) in sec.events().enumerate() {
                let start_ms = i64::from(ev.start().as_cs()) * 10;
                let end_ms = i64::from(ev.end().as_cs()) * 10;
                if start_ms < prev_start {
                    sorted = false;
                }
                prev_start = start_ms;
                self.entries.push(AudioSpanEntry {
                    start_ms,
                    end_ms,
                    row_idx,
                    is_comment: ev.kind() == EventKind::Comment,
                });
            }
            if !sorted {
                self.entries
                    .sort_unstable_by_key(|e| (e.start_ms, e.row_idx));
            }
        }
        let n = self.entries.len();
        if n == 0 {
            self.leaf_base = 0;
            self.seg.clear();
            self.key = Some(key);
            return;
        }
        let num_blocks = n.div_ceil(AUDIO_SPAN_BLOCK_SIZE);
        let leaf_base = num_blocks.next_power_of_two();
        self.leaf_base = leaf_base;
        let total_nodes = leaf_base * 2;
        self.seg.clear();
        self.seg.resize(
            total_nodes,
            AudioSpanBlockMax {
                max_end_all: i64::MIN,
                max_end_dialogue: i64::MIN,
            },
        );
        for (block_idx, chunk) in self.entries.chunks(AUDIO_SPAN_BLOCK_SIZE).enumerate() {
            let mut max_all = i64::MIN;
            let mut max_dlg = i64::MIN;
            for e in chunk {
                if e.end_ms > max_all {
                    max_all = e.end_ms;
                }
                if !e.is_comment && e.end_ms > max_dlg {
                    max_dlg = e.end_ms;
                }
            }
            self.seg[leaf_base + block_idx] = AudioSpanBlockMax {
                max_end_all: max_all,
                max_end_dialogue: max_dlg,
            };
        }
        for node in (1..leaf_base).rev() {
            let left = self.seg[node * 2];
            let right = self.seg[node * 2 + 1];
            self.seg[node] = AudioSpanBlockMax {
                max_end_all: left.max_end_all.max(right.max_end_all),
                max_end_dialogue: left.max_end_dialogue.max(right.max_end_dialogue),
            };
        }
        self.key = Some(key);
    }

    /// Appends every non-active span intersecting `[vis_start_ms, vis_end_ms]` into `out` in
    /// `O(log N + K)` with zero heap allocations, returning `(nodes_visited, entries_scanned)`.
    fn query(
        &self,
        vis_start_ms: i64,
        vis_end_ms: i64,
        active_opt: Option<usize>,
        inc_comments: bool,
        out: &mut Vec<timing_controller::TimeRangeMs>,
    ) -> (usize, usize) {
        if self.entries.is_empty() || self.leaf_base == 0 {
            return (0, 0);
        }
        let upper = self.entries.partition_point(|e| e.start_ms <= vis_end_ms);
        if upper == 0 {
            return (0, 0);
        }
        let max_block = (upper - 1) / AUDIO_SPAN_BLOCK_SIZE;
        let leaf_base = self.leaf_base;

        let mut stack = [(0usize, 0usize, 0usize); 64];
        let mut sp = 0usize;
        stack[sp] = (1, 0, leaf_base - 1);
        sp += 1;

        let mut nodes_visited = 0usize;
        let mut entries_scanned = 0usize;

        while sp > 0 {
            sp -= 1;
            let (node, b_lo, b_hi) = stack[sp];
            if b_lo > max_block {
                continue;
            }
            nodes_visited += 1;
            let node_max = if inc_comments {
                self.seg[node].max_end_all
            } else {
                self.seg[node].max_end_dialogue
            };
            if node_max < vis_start_ms {
                continue;
            }
            if node >= leaf_base {
                let start_i = b_lo * AUDIO_SPAN_BLOCK_SIZE;
                let end_i = (start_i + AUDIO_SPAN_BLOCK_SIZE).min(upper);
                let slice = &self.entries[start_i..end_i];
                entries_scanned += slice.len();
                for e in slice {
                    if Some(e.row_idx) != active_opt
                        && (inc_comments || !e.is_comment)
                        && e.end_ms >= vis_start_ms
                    {
                        out.push(timing_controller::TimeRangeMs {
                            start_ms: e.start_ms,
                            end_ms: e.end_ms,
                        });
                    }
                }
            } else {
                let mid = b_lo.midpoint(b_hi);
                if mid < max_block {
                    stack[sp] = (node * 2 + 1, mid + 1, b_hi);
                    sp += 1;
                }
                stack[sp] = (node * 2, b_lo, mid);
                sp += 1;
            }
        }
        (nodes_visited, entries_scanned)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum ColorEyedropperOwner {
    #[default]
    None,
    SelectColorDialog,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum GlobalHotkeysState {
    #[default]
    Disabled,
    Enabled,
}

struct FallbackClock;

impl Clock for FallbackClock {
    fn now_ns(&self) -> u64 {
        static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        let start = START.get_or_init(std::time::Instant::now);
        u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }
}

/// Auxiliary timing files accepted via CLI or drag-and-drop without replacing open scripts (`Opus #3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuxFileKind {
    Keyframes,
    Timecodes,
}

/// Detects whether `path` is a keyframes or timecodes/timestamps file before treating it as
/// plain-text subtitles (`Opus #3`).
#[must_use]
pub fn classify_aux_subtitle_path(path: &Path) -> Option<AuxFileKind> {
    let lower_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .map_or_default(str::to_ascii_lowercase);
    let has_pass_or_stats_ext = path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("pass") || ext.eq_ignore_ascii_case("stats"));
    if lower_name.ends_with(".keyframes.txt")
        || lower_name.ends_with(".keyframe.txt")
        || lower_name.ends_with(".keyframes")
        || has_pass_or_stats_ext
    {
        return Some(AuxFileKind::Keyframes);
    }
    if lower_name.ends_with(".timecodes.txt")
        || lower_name.ends_with(".timestamps.txt")
        || lower_name.ends_with(".timecode.txt")
        || lower_name.ends_with(".timestamp.txt")
    {
        return Some(AuxFileKind::Timecodes);
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map_or_default(str::to_ascii_lowercase);
    if ext != "txt" && ext != "log" {
        return None;
    }
    let mut file = File::open(path).ok()?;
    let mut buf = [0u8; 4096];
    let n = std::io::Read::read(&mut file, &mut buf).ok()?;
    let head = String::from_utf8_lossy(&buf[..n]);
    if !subtitle_formats::txt::is_keyframes_or_timecodes_text(&head) {
        return None;
    }
    let stripped = head.strip_prefix('\u{FEFF}').unwrap_or(&head);
    for line in stripped.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let b = t.as_bytes();
        if (b.len() >= 11 && b[..11].eq_ignore_ascii_case(b"# timestamp"))
            || (b.len() >= 10 && b[..10].eq_ignore_ascii_case(b"# timecode"))
        {
            return Some(AuxFileKind::Timecodes);
        }
        return Some(AuxFileKind::Keyframes);
    }
    None
}

/// Safe rule for a declared video that no longer exists: the opened video counts as that video only if
/// it has the same file name (case-insensitive), i.e. the file was moved to another folder. An existing
/// declared video is only ever matched by its own path.
fn moved_missing_video(declared: &Path, opened: &Path) -> bool {
    !declared.exists()
        && declared
            .file_name()
            .zip(opened.file_name())
            .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
}

/// Returns `true` when `a` and `b` name the same video file (equal paths, or the same file after
/// resolving case, separators and links).
fn same_video_file(a: &Path, b: &Path) -> bool {
    a == b
        || matches!(
            (std::fs::canonicalize(a), std::fs::canonicalize(b)),
            (Ok(x), Ok(y)) if x == y
        )
}

fn sync_folds_to_grid_if_extradata(shell: &mut ui_shell::AppShell) {
    let has_extradata = shell.doc.script().sections.iter().any(|s| {
        matches!(s, Section::Unknown(r) if r.header.trim().eq_ignore_ascii_case(ass_core::EXTRADATA_HEADER))
    });
    if has_extradata {
        let folds = ass_core::extract_folds(shell.doc.script());
        shell.grid.model.set_folds(folds);
    } else if !shell.grid.model.folds().is_empty() {
        shell.grid.model.set_folds(Vec::new());
    }
}

impl EditorApp {
    fn new_hosted_shell(script: ScriptFile) -> AppShell {
        let mut shell = AppShell::new(script);
        shell.hosted_by_app_core = true;
        shell
    }

    /// Creates a new editor session initialized with `script` and built-in dummy video + synthetic
    /// WAV audio providers.
    #[must_use]
    pub fn new(script: ScriptFile) -> Self {
        let mut shell = Self::new_hosted_shell(script);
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
        let mut app =
            Self::new_with_media(shell, Box::new(dummy_video), Some(Box::new(synth_audio)));
        dialogs_extra_bridge::sync_video_details_from_provider(&mut app);
        app.rebuild_markers();
        app
    }

    /// Creates a new editor session initialized with `script` and NO synthetic demo video/audio
    /// providers (used by the native Windows desktop app so startup skips generating 30 s of
    /// synthetic PCM audio that is immediately detached).
    #[must_use]
    pub fn new_without_demo_media(script: ScriptFile) -> Self {
        let shell = Self::new_hosted_shell(script);
        Self::new_with_media(shell, Box::new(DummyVideoProvider::new(2, 2, 1, 1)), None)
    }

    #[allow(clippy::too_many_lines)]
    fn new_with_media(
        mut shell: AppShell,
        video: Box<dyn VideoProvider>,
        audio: Option<Box<dyn AudioProvider>>,
    ) -> Self {
        let fonts: Box<dyn FontProvider> = Box::new(BasicFontProvider::default());
        shell.available_fonts = fonts.available_fonts();
        let autosave_cfg = resolve_autosave_config(&shell.settings);
        let applied_autosave_dir_preference = shell.settings.paths.autosave_dir.clone();
        let iface_panes = (
            shell.settings.interface.show_video,
            shell.settings.interface.show_audio,
        );
        let prefs_log_max = shell.settings.advanced.log_max_entries;
        shell.dialogs.models.sync_from_settings(&shell.settings);
        Self {
            shell,
            current_path: None,
            mkv_source_path: None,
            mkv_picker_records_recent: false,
            autosave_cfg,
            applied_autosave_dir_preference,
            autosave_worker: None,
            autosave_worker_dir: None,
            protected_autosave_draft: [None; 2],
            autosave_in_flight: 0,
            autosave_stale_cancellations: 0,
            autosave_enqueued_commit: None,
            autosave_queue: VecDeque::new(),
            autosave_jobs: std::collections::HashMap::new(),
            autosave_slice: AutosaveSliceState::default(),
            local_now_cache: None,
            session_lock: None,
            open_in_other_window_notice: None,
            settings_path: None,
            pending_encoding_stamp: None,
            clipboard: String::new(),
            clipboard_reader: None,
            close_prompt_open: false,
            close_blocked_feedback: false,
            close_blocked_status: false,
            close_confirmed: false,
            pending_remembered_video: None,
            first_run_import: owner_defaults::FirstRunImportState::default(),
            recovery_candidates: Vec::new(),
            video,
            audio,
            renderer: Box::new(PlainTextBoxRenderer),
            fonts,
            spellcheck: spellcheck::AsyncSpellChecker::with_bundled(),
            vad_cache: timing_controller::AsyncVadCache::new(),
            last_audio_inactive_key: None,
            audio_inactive_index: AudioInactiveSpanIndex::default(),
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
            snap_index: timing_controller::SnapIndex::default(),
            align_scratch: align_to_video::AlignScratch::new(),
            second_sub: None,
            second_sub_close_prompt_open: false,
            pending_second_sub_action: None,
            second_sub_last_autosave_ns: 0,
            second_sub_range_sync_key: None,
            last_open_dialog: None,
            fallback_recovery_dir: Some(recovery::fallback_recovery_dir()),
            recovery_origin_dir: None,
            second_sub_recovery_origin_dir: None,
            preserving_second_on_revert: false,
            deferred_revert_preserve_second: false,
            pending_post_open: None,
            automation: automation_bridge::AutomationState::default(),
            sign_tracker: sign_tracker_host::SignTrackerHostState::default(),
            wake_ctx: None,
            global_hotkeys: GlobalHotkeysState::Disabled,
            global_hotkeys_hook: None,
            color_eyedropper_owner: ColorEyedropperOwner::None,
            clipboard_image_writer: None,
            known_folder_resolver: None,
            previous_session_unclean: None,
            startup_update_check_started: false,
            last_iface_panes: Some(iface_panes),
            last_prefs_log_max_entries: Some(prefs_log_max),
            second_sub_untitled_seq: 0,
            untitled_seq: 0,
            second_sub_session_lock: None,
            second_sub_lock_had_stale: false,
            autosave_consecutive_errors: 0,
            autosave_backoff_until_ns: 0,
            last_autosave_error_notice: None,
            pending_lossy_continuation: None,
            pending_lossy_microdvd_fps: None,
            pending_lossy_non_ass_opt_out: false,
            pending_non_ass_continuation: None,
            pending_save_destination: None,
            pending_drop_batch: None,
            second_sub_editable_by_recovery: false,
            kara_templater_job: None,
            cross_doc_undo_pair: None,
            cross_doc_redo_pair: None,
        }
        .init_headless_shell()
    }

    fn init_headless_shell(mut self) -> Self {
        self.shell
            .ring_log
            .set_capacity(self.shell.settings.advanced.log_max_entries);
        dialogs_exec::sync_properties_from_script(&mut self);
        self.init_document_storage();
        self
    }

    fn init_document_storage(&mut self) {
        self.shell.file_menu.autosave_dir = Some(self.autosave_cfg.autosave_dir.clone());
        self.init_style_catalog_storage_dir();
        self.init_ui_state_fingerprint();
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
            self.shell.install_doc(DocumentController::new(script));
            if self.shell.script_name.is_empty() {
                "Untitled.ass".clone_into(&mut self.shell.script_name);
            }
            self.sync_ui_from_doc();
        }
    }

    /// Registers an optional platform clipboard reader polled before paste commands (`Opus #28`).
    pub fn set_clipboard_reader(&mut self, reader: fn() -> Option<String>) {
        self.clipboard_reader = Some(reader);
    }

    /// Registers an optional platform RGBA clipboard image writer (`H04-01`, Win32 `CF_DIBV5`).
    pub fn set_clipboard_image_writer(
        &mut self,
        writer: fn(u32, u32, &[u8]) -> Result<(), String>,
    ) {
        self.clipboard_image_writer = Some(writer);
    }

    /// Registers an optional platform Known Folder resolver (e.g. `"Desktop"`, `"Pictures"`).
    pub fn set_known_folder_resolver(&mut self, resolver: fn(&str) -> Option<PathBuf>) {
        self.known_folder_resolver = Some(resolver);
    }

    /// Registers a platform hook invoked when `"app/toggle/global_hotkeys"` changes (`H05-09`).
    pub fn set_global_hotkeys_hook(&mut self, hook: fn(bool) -> Result<(), String>) {
        self.global_hotkeys_hook = Some(hook);
    }

    /// Returns whether global hotkeys are currently enabled (`H05-09`).
    #[inline]
    #[must_use]
    pub const fn is_global_hotkeys_enabled(&self) -> bool {
        matches!(self.global_hotkeys, GlobalHotkeysState::Enabled)
    }

    pub(crate) fn fmt_msg(&self, key: &str, args: &[(&str, &str)], fallback: &str) -> String {
        let mut out = String::new();
        if self.shell.catalog.format_into(key, args, &mut out) {
            out
        } else {
            fallback.to_owned()
        }
    }

    fn no_video_error(&self) -> AppError {
        AppError::Media(
            self.shell
                .catalog
                .get("status-no-video-loaded")
                .unwrap_or("No video loaded")
                .to_owned(),
        )
    }

    pub(crate) fn notify_cat(&mut self, key: &str, fallback: &str) {
        let msg = self.shell.catalog.get(key).unwrap_or(fallback).to_owned();
        self.notify_status(msg);
    }

    pub(crate) fn push_log_line(&mut self, line: String) {
        let (level, raw_msg) = if let Some(rest) = line.strip_prefix("ERROR ") {
            (log_window::LogLevel::Error, rest.to_owned())
        } else if let Some(rest) = line
            .strip_prefix("WARN  ")
            .or_else(|| line.strip_prefix("WARN "))
        {
            (log_window::LogLevel::Warn, rest.to_owned())
        } else if let Some(rest) = line
            .strip_prefix("INFO  ")
            .or_else(|| line.strip_prefix("INFO "))
        {
            (log_window::LogLevel::Info, rest.to_owned())
        } else {
            (log_window::LogLevel::Info, line.clone())
        };
        self.push_log_entry_level(level, &raw_msg, line);
    }

    /// Flushes active autosave slicing, drains/joins the background `AutosaveWorker`, and processes
    /// all completion results BEFORE the session sentinel is marked clean on exit (`H02-03`).
    pub fn shutdown_autosave_worker(&mut self) {
        while self.autosave_slice.active {
            let t = self.autosave_slice.started_ns;
            if let Err(err) = self.advance_autosave_slice(t) {
                self.push_log_line(format!("ERROR flush autosave slice on exit: {err}"));
                self.autosave_slice.cancel();
                break;
            }
        }
        if let Some(mut worker) = self.autosave_worker.take() {
            let results = worker.shutdown_and_flush_tracked();
            for jr in results {
                if let Err(err) = self.handle_autosave_job_result(jr) {
                    self.push_log_line(format!("ERROR autosave worker flush on exit: {err}"));
                }
            }
        }
        self.autosave_worker_dir = None;
        self.autosave_in_flight = 0;
        self.autosave_stale_cancellations = 0;
        self.autosave_enqueued_commit = None;
        self.autosave_queue.clear();
        self.autosave_jobs.clear();
        if let Some(ref mut sec) = self.second_sub {
            sec.autosave_enqueued_commit = None;
        }
    }

    /// Triggers an automatic startup update check once when `general.check_for_updates` is enabled (`H01-06`).
    pub fn maybe_start_startup_update_check(&mut self, ctx: &egui::Context) {
        if self.startup_update_check_started {
            return;
        }
        self.startup_update_check_started = true;
        if self.shell.settings.general.check_for_updates && !cfg!(test) {
            self.shell.dialogs.update_checker.dialog.opt_in = true;
            tools_host::start_background_update_check(self, Some(ctx.clone()));
        }
    }

    /// Refreshes `self.clipboard` from `shell.pending_paste_text` or `self.clipboard_reader`.
    /// When the OS clipboard returns `Some(text)` (even empty or whitespace), `self.clipboard`
    /// updates to `text` (`W24 #8`); internal fallback is kept only when `clipboard_reader` is
    /// `None` or returns `None` (`Opus #28`).
    pub(crate) fn refresh_clipboard_from_host(&mut self) {
        if let Some(ext) = self.shell.pending_paste_text.take() {
            self.clipboard = ext;
        } else if let Some(reader) = self.clipboard_reader
            && let Some(os_text) = reader()
        {
            self.clipboard = os_text;
        }
        self.shell.clipboard_preview_lines = self
            .clipboard
            .lines()
            .filter(|l| !l.trim().is_empty())
            .count();
    }

    pub(crate) fn clear_cross_doc_undo_state(&mut self) {
        self.cross_doc_undo_pair = None;
        self.cross_doc_redo_pair = None;
        self.shell.cross_doc_undo_desc = None;
        self.shell.cross_doc_redo_desc = None;
    }

    pub(crate) fn record_cross_doc_undo_pair(&mut self, main_cid: u64, sec_cid: u64) {
        self.cross_doc_undo_pair = Some((main_cid, sec_cid));
        self.cross_doc_redo_pair = None;
        self.sync_cross_doc_undo_menu_labels();
    }

    pub(crate) fn sync_cross_doc_undo_menu_labels(&mut self) {
        if second_sub_bridge::edit_target_is_second(self) {
            self.clear_cross_doc_undo_state();
            return;
        }
        let Some(ref sec) = self.second_sub else {
            self.clear_cross_doc_undo_state();
            return;
        };
        if sec.mode != second_sub::SecondSubMode::Editable {
            self.clear_cross_doc_undo_state();
            return;
        }
        let pair = (self.shell.doc.commit_id(), sec.doc.commit_id());
        if self.cross_doc_undo_pair == Some(pair) && sec.doc.can_undo() {
            self.shell.cross_doc_undo_desc = Some("Use main timing");
        } else {
            self.cross_doc_undo_pair = None;
            self.shell.cross_doc_undo_desc = None;
        }
        if self.cross_doc_redo_pair == Some(pair) && sec.doc.can_redo() {
            self.shell.cross_doc_redo_desc = Some("Use main timing");
        } else {
            self.cross_doc_redo_pair = None;
            self.shell.cross_doc_redo_desc = None;
        }
    }

    fn refresh_editbox_original_snapshot_for_active(&mut self, second_target: bool) {
        let text = if second_target {
            self.second_sub.as_ref().and_then(|sec| {
                let row = sec.doc.active_line()?;
                sec.doc
                    .script()
                    .events_section()?
                    .get_event(row)
                    .map(|ev| ev.text().to_owned())
            })
        } else {
            self.shell.doc.active_line().and_then(|row| {
                self.shell
                    .doc
                    .script()
                    .events_section()?
                    .get_event(row)
                    .map(|ev| ev.text().to_owned())
            })
        };
        if let Some(txt) = text {
            self.shell.editbox.refresh_original_snapshot(&txt);
        }
    }

    /// Resets the editor to a fresh blank ASS script.
    pub fn new_script(&mut self) {
        self.rollback_active_editbox_dialogs();
        let mut script = Self::default_untitled_script();
        let def_w = self.shell.settings.video.default_res_x;
        let def_h = self.shell.settings.video.default_res_y;
        if def_w > 0 && def_h > 0 {
            let mut props = script_props::ScriptProperties::from_script(&script);
            props.play_res_x = def_w;
            props.play_res_y = def_h;
            if let Ok(edit) = props.build_edit(&script) {
                let _ = edit.apply(&mut script);
            }
        }
        self.shell.install_doc(DocumentController::new(script));
        self.clear_second_subtitle_state();
        self.on_new_subtitle_doc_loaded();
        self.transport.invalidate();
        self.visual_drag.invalidate();
        self.shell.video.overlay.pending_events.clear();
        self.spell_sync.reset_keys();
        self.stage1_tracker.reset_lines();
        self.pending_reconcile = None;
        self.pending_post_open = None;
        self.current_path = None;
        self.recovery_origin_dir = None;
        self.deferred_revert_preserve_second = false;
        self.untitled_seq = self.untitled_seq.saturating_add(1);
        self.close_confirmed = false;
        "Untitled.ass".clone_into(&mut self.shell.script_name);
        self.acquire_session_lock_inner(false);
        self.sync_ui_from_doc();
    }

    pub(crate) fn rollback_active_editbox_dialogs(&mut self) {
        if let Some(ref mut sec) = self.second_sub
            && sec.edit_target == second_sub::EditTarget::Second
        {
            let _ = self.shell.editbox.rollback_color_dialog_on(&mut sec.doc);
            let _ = self.shell.editbox.rollback_font_dialog_on(&mut sec.doc);
            let _ = self
                .shell
                .editbox
                .rollback_color_dialog_on(&mut self.shell.doc);
            let _ = self
                .shell
                .editbox
                .rollback_font_dialog_on(&mut self.shell.doc);
        } else {
            let _ = self
                .shell
                .editbox
                .rollback_color_dialog_on(&mut self.shell.doc);
            let _ = self
                .shell
                .editbox
                .rollback_font_dialog_on(&mut self.shell.doc);
            if let Some(ref mut sec) = self.second_sub {
                let _ = self.shell.editbox.rollback_color_dialog_on(&mut sec.doc);
                let _ = self.shell.editbox.rollback_font_dialog_on(&mut sec.doc);
            }
        }
    }

    /// Runs per-subtitle-file restore hooks once a subtitle file has actually been loaded into
    /// `self.shell.doc` (both immediate opens and deferred Choose Encoding confirmations).
    pub(crate) fn finish_subtitle_open_hooks(&mut self, path: &Path) {
        self.recovery_origin_dir = None;
        self.shell.record_recent_file(path.to_path_buf());
        self.shell
            .settings
            .ui_state
            .touch_sub_mru(&path.to_string_lossy());
        self.shell.file_menu.autosave_dir = Some(self.autosave_cfg.autosave_dir.clone());
        self.check_remembered_video_for_subtitle(path);
        if !self.preserving_second_on_revert {
            second_sub_bridge::restore_per_file_prefs(self, path);
            match second_sub_bridge::discover_second_sub_recoveries(self) {
                Ok(sec_cands) => self.append_unique_recovery_candidates(sec_cands),
                Err(err) => {
                    let detail = err.to_string();
                    let msg = self.fmt_msg(
                        "err-second-recovery-scan-failed",
                        &[("error", &detail)],
                        &format!("Second subtitle recovery scan failed: {detail}"),
                    );
                    self.push_log_line(format!("ERROR {msg}"));
                }
            }
        }
        self.shell.restore_line_filter_for_path(path);
        if let Some(ref mut sec) = self.second_sub {
            sec.set_active_line_filter(self.shell.grid.model.line_filter());
        }
        // Last: the saved video view goes to the video linked to this subtitle, which the
        // remembered-video check above has just opened, queued or kept.
        dialogs_extra_bridge::apply_pending_project_video_view(self);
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
        sync_folds_to_grid_if_extradata(&mut self.shell);
        self.acquire_session_lock_for_current_doc();
        let restore_flag = self.preserving_second_on_revert;
        if self.deferred_revert_preserve_second {
            self.preserving_second_on_revert = true;
            self.deferred_revert_preserve_second = false;
        }
        self.finish_subtitle_open_hooks(&pending.path);
        self.preserving_second_on_revert = restore_flag;
    }

    /// Opens an `.ass`, `.ssa`, `.srt`, `.sub`, `.txt`, `.ttxt`, `.vtt`, `.wav`, or Matroska
    /// (`.mkv`, `.mks`, `.mka`) file from disk (never silent on errors).
    pub fn open_file(&mut self, path: &Path) -> Result<(), AppError> {
        file_menu::reject_directory_open(self, path)?;
        if let Some(ext) = path.extension().and_then(|e| e.to_str())
            && !ext.eq_ignore_ascii_case("ass")
        {
            if ext.eq_ignore_ascii_case("wav") {
                if self.factory.is_some() {
                    let ctx = self.wake_ctx.clone().unwrap_or_default();
                    self.open_audio(path, &ctx)?;
                } else {
                    self.open_wav_audio(path)?;
                }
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
        // A failed read or an unconfirmed encoding preview leaves both documents open.
        // Their autosaves are cancelled by the installer, only after a replacement is ready.
        if dialogs_extra_bridge::open_subtitle_with_charset_check(self, path)?
            && self.pending_post_open.is_none()
        {
            self.finish_subtitle_open_hooks(path);
        }
        Ok(())
    }

    /// Resolves the video linked to `sub_path` (`[Aegisub Project Garbage] Video File` first, then
    /// `recent_video_for_sub`), without side effects. Returns `(candidate, skipped_remote)` where
    /// `skipped_remote` is a linked video rejected for being a remote/device path outside the
    /// subtitle's root. The third value is the video the subtitle declares (its `Video File` link, else
    /// the remembered video), even when that file is missing or was skipped.
    fn linked_video_candidate(
        &self,
        sub_path: &Path,
        links: &project::ProjectLinks,
    ) -> (Option<PathBuf>, Option<PathBuf>, Option<PathBuf>) {
        let mut candidate: Option<PathBuf> = None;
        let mut skipped_remote: Option<PathBuf> = None;
        let mut declared: Option<PathBuf> = None;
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
            let allowed_remote = !project::is_remote_or_device_path(&resolved)
                || project::shares_same_unc_root(sub_path, &resolved);
            declared = Some(resolved.clone());
            if allowed_remote && resolved.exists() {
                candidate = Some(resolved);
            } else if !allowed_remote {
                skipped_remote = Some(resolved);
            }
        }
        if candidate.is_none() {
            let key = sub_path.to_string_lossy().to_string();
            if let Some(vp) = self.shell.settings.ui_state.recent_video_for_sub.get(&key) {
                let p = PathBuf::from(vp);
                let allowed_remote = !project::is_remote_or_device_path(&p)
                    || project::shares_same_unc_root(sub_path, &p);
                if declared.is_none() {
                    declared = Some(p.clone());
                }
                if allowed_remote && p.exists() {
                    candidate = Some(p);
                }
            }
        }
        (candidate, skipped_remote, declared)
    }

    /// Returns the video the saved `Video Position` / `Video Zoom Percent` of `sub_path` belong to:
    /// the video the subtitle declares (even if that file is missing), regardless of the Linked Files
    /// mode. `None` when the subtitle names no video at all.
    pub(crate) fn linked_video_for_view_restore(
        &self,
        sub_path: &Path,
        links: &project::ProjectLinks,
    ) -> Option<PathBuf> {
        let (candidate, _, declared) = self.linked_video_candidate(sub_path, links);
        declared.or(candidate)
    }

    /// Takes the saved project video view (`Video Position`, `Video Zoom Percent`) and returns it only
    /// when it was saved for the video that is open now; a view saved for another video is dropped,
    /// never applied.
    pub(crate) fn take_pending_project_video_view(&mut self) -> (Option<u32>, Option<f64>) {
        let pos = self.transport.pending_project_video_pos.take();
        let zoom = self.transport.pending_project_video_zoom.take();
        let target = self.transport.pending_project_video_target.take();
        match (target.as_deref(), self.video_path.as_deref()) {
            // No video is declared (e.g. a file saved by an older build): the first video attached
            // keeps the view, as before.
            (None, Some(_)) => (pos, zoom),
            (Some(t), Some(v)) if same_video_file(t, v) || moved_missing_video(t, v) => (pos, zoom),
            _ => (None, None),
        }
    }

    /// Records `video_path` as the last-used video for the currently open subtitle file (`Opus #18`).
    pub fn record_video_for_current_subtitle(&mut self, video_path: &Path) {
        let Some(ref sub_path) = self.current_path else {
            return;
        };
        self.shell.settings.ui_state.record_video_for_sub(
            sub_path.to_string_lossy().into_owned(),
            video_path.to_string_lossy().into_owned(),
        );
        self.ui_state_persist.mark_dirty_for_persist();
    }

    /// Saves the active script to `current_path` atomically (creating an autobackup if enabled).
    pub fn save(&mut self) -> Result<PathBuf, AppError> {
        let dest = self
            .current_path
            .clone()
            .ok_or_else(|| AppError::Document("no file path set; use Save As".to_owned()))?;
        let fmt = subtitle_formats::SubtitleFormat::from_path(&dest)
            .unwrap_or(subtitle_formats::SubtitleFormat::Ass);
        if fmt != subtitle_formats::SubtitleFormat::Ass {
            let enc = self.shell.doc.encoding().to_owned();
            let fps = if fmt == subtitle_formats::SubtitleFormat::MicroDvd {
                Some(file_menu::microdvd_save_rate(self)?)
            } else {
                None
            };
            file_menu::save_subtitle_any_format_for(self, &dest, &enc, false, fps)?;
            return Ok(dest);
        }
        self.save_as(&dest)?;
        Ok(dest)
    }

    /// Saves the active script to `dest` atomically via `autosave::write_atomic`.
    pub fn save_as(&mut self, dest: &Path) -> Result<(), AppError> {
        let enc = self.shell.doc.encoding().to_owned();
        let has_bom = self.shell.doc.has_bom();
        self.save_as_with_encoding(dest, &enc, has_bom)
    }

    pub(crate) fn manual_save_error(
        &self,
        dest: &Path,
        error: &impl std::fmt::Display,
    ) -> AppError {
        let path = dest.display().to_string();
        let detail = error.to_string();
        AppError::Document(self.fmt_msg(
            "err-write-file",
            &[("path", &path), ("error", &detail)],
            &format!("failed to write {path}: {detail}"),
        ))
    }

    fn fmt_cat(
        catalog: &i18n_catalog::Catalog,
        key: &str,
        args: &[(&str, &str)],
        fallback: &str,
    ) -> String {
        let mut out = String::new();
        if catalog.format_into(key, args, &mut out) {
            out
        } else {
            fallback.to_owned()
        }
    }

    pub(crate) fn localized_io_reason_with_catalog(
        catalog: &i18n_catalog::Catalog,
        err: &std::io::Error,
    ) -> String {
        if autosave::is_sharing_violation_io_error(err) {
            let detail = err.to_string();
            return Self::fmt_cat(
                catalog,
                "err-autosave-reason-in-use",
                &[("error", &detail)],
                &format!("target file is locked or in use by another process ({detail})"),
            );
        }
        match err.kind() {
            std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem => {
                catalog
                    .get("err-autosave-reason-readonly")
                    .unwrap_or("target path is read-only or permission denied")
                    .to_owned()
            }
            std::io::ErrorKind::StorageFull => catalog
                .get("err-autosave-reason-disk-full")
                .unwrap_or("insufficient disk space")
                .to_owned(),
            _ => err.to_string(),
        }
    }

    pub(crate) fn localized_io_reason(&self, err: &std::io::Error) -> String {
        Self::localized_io_reason_with_catalog(&self.shell.catalog, err)
    }

    pub(crate) fn map_manual_io_error(&self, dest: &Path, err: &std::io::Error) -> AppError {
        if autosave::is_sharing_violation_io_error(err) {
            self.sharing_violation_save_error(dest, err)
        } else {
            let reason = self.localized_io_reason(err);
            self.manual_save_error(dest, &reason)
        }
    }

    pub(crate) fn localized_autosave_reason(&self, err: &autosave::AutosaveError) -> String {
        match err {
            autosave::AutosaveError::ReadOnlyTarget { .. } => self
                .shell
                .catalog
                .get("err-autosave-reason-readonly")
                .unwrap_or("target path is read-only or permission denied")
                .to_owned(),
            autosave::AutosaveError::TargetInUse { source, .. } => {
                let detail = source.to_string();
                self.fmt_msg(
                    "err-autosave-reason-in-use",
                    &[("error", &detail)],
                    &format!("target file is locked or in use by another process ({detail})"),
                )
            }
            autosave::AutosaveError::DiskFull { .. } => self
                .shell
                .catalog
                .get("err-autosave-reason-disk-full")
                .unwrap_or("insufficient disk space")
                .to_owned(),
            autosave::AutosaveError::SaveLockBusy { source, .. } => {
                let detail = source.to_string();
                self.fmt_msg(
                    "err-autosave-reason-lock-busy",
                    &[("error", &detail)],
                    &format!("timed out waiting for save lock; try again shortly ({detail})"),
                )
            }
            autosave::AutosaveError::Io { source, .. }
            | autosave::AutosaveError::PruneFailed { source, .. } => source.to_string(),
            autosave::AutosaveError::DestinationAppeared { .. } => self
                .shell
                .catalog
                .get("save-document-changed")
                .unwrap_or("the destination changed on disk")
                .to_owned(),
            other => self.localized_autosave_error(other),
        }
    }

    pub(crate) fn localized_autosave_error_with_catalog(
        catalog: &i18n_catalog::Catalog,
        err: &autosave::AutosaveError,
    ) -> String {
        match err {
            autosave::AutosaveError::ReadOnlyTarget { path, .. } => {
                let p = path.display().to_string();
                Self::fmt_cat(
                    catalog,
                    "err-autosave-target-readonly",
                    &[("path", &p)],
                    &format!("Target path is read-only or permission denied: {p}"),
                )
            }
            autosave::AutosaveError::TargetInUse { path, source } => {
                let p = path.display().to_string();
                let s = source.to_string();
                Self::fmt_cat(
                    catalog,
                    "err-autosave-target-in-use",
                    &[("path", &p), ("error", &s)],
                    &format!("Target file is in use by another process ({p}): {s}"),
                )
            }
            autosave::AutosaveError::DiskFull { path, .. } => {
                let p = path.display().to_string();
                Self::fmt_cat(
                    catalog,
                    "err-autosave-disk-full",
                    &[("path", &p)],
                    &format!("Insufficient disk space writing {p}."),
                )
            }
            autosave::AutosaveError::Io { path, source } => {
                let p = path.display().to_string();
                let s = source.to_string();
                Self::fmt_cat(
                    catalog,
                    "err-autosave-io",
                    &[("path", &p), ("error", &s)],
                    &format!("File I/O error ({p}): {s}"),
                )
            }
            autosave::AutosaveError::DestinationAppeared { .. } => catalog
                .get("save-document-changed")
                .unwrap_or("the destination appeared before publication")
                .to_owned(),
            autosave::AutosaveError::Cancelled => err.to_string(),
            autosave::AutosaveError::WorkerSpawn(source) => {
                let s = source.to_string();
                Self::fmt_cat(
                    catalog,
                    "err-autosave-worker-spawn",
                    &[("error", &s)],
                    &format!("Autosave worker failed to start: {s}"),
                )
            }
            autosave::AutosaveError::WorkerDisconnected => catalog
                .get("err-autosave-worker-disconnected")
                .unwrap_or("Autosave worker stopped unexpectedly.")
                .to_owned(),
            autosave::AutosaveError::PruneFailed { path, source } => {
                let p = path.display().to_string();
                let s = source.to_string();
                Self::fmt_cat(
                    catalog,
                    "err-autosave-prune-failed",
                    &[("path", &p), ("error", &s)],
                    &format!("Autosave saved, but failed to remove old snapshot {p}: {s}"),
                )
            }
            autosave::AutosaveError::ClockBeforeEpoch => catalog
                .get("err-autosave-clock-before-epoch")
                .unwrap_or("System clock is set before 1970-01-01; cannot name autosave file.")
                .to_owned(),
            autosave::AutosaveError::SaveLockBusy { path, .. } => {
                let p = path.display().to_string();
                Self::fmt_cat(
                    catalog,
                    "err-autosave-lock-busy",
                    &[("path", &p)],
                    &format!("Timed out waiting for save lock on {p}; try again shortly."),
                )
            }
        }
    }

    pub(crate) fn localized_autosave_error(&self, err: &autosave::AutosaveError) -> String {
        Self::localized_autosave_error_with_catalog(&self.shell.catalog, err)
    }

    pub(crate) fn wrapped_autosave_failure(&self, err: &autosave::AutosaveError) -> AppError {
        let detail = self.localized_autosave_error(err);
        AppError::Autosave(self.fmt_msg(
            "err-autosave-failed",
            &[("error", &detail)],
            &format!("Autosave failed: {detail}"),
        ))
    }

    pub(crate) fn localized_recovery_error(
        &self,
        dir: &Path,
        err: &recovery::RecoveryError,
    ) -> String {
        match err {
            recovery::RecoveryError::Io(io_err) => {
                let p = dir.display().to_string();
                let s = io_err.to_string();
                self.fmt_msg(
                    "err-recovery-io",
                    &[("path", &p), ("error", &s)],
                    &format!("File I/O error ({p}): {s}"),
                )
            }
            recovery::RecoveryError::InjectedCrash(_) => err.to_string(),
        }
    }

    pub(crate) fn format_document_error_with_catalog(
        catalog: &i18n_catalog::Catalog,
        err: &document::DocumentError,
    ) -> String {
        match err {
            document::DocumentError::NoPath => catalog
                .get("err-second-sub-no-path")
                .unwrap_or("document has no associated file path; use Save As")
                .to_owned(),
            document::DocumentError::InvalidEventIndex(_)
            | document::DocumentError::MissingImportedScriptBacking => err.to_string(),
            document::DocumentError::Ass(ass_err) => ass_err.to_string(),
            document::DocumentError::Autosave(auto_err) => {
                Self::localized_autosave_error_with_catalog(catalog, auto_err)
            }
            document::DocumentError::SubtitleFormat(fmt_err) => fmt_err.localized_message(catalog),
            document::DocumentError::Io(io_err) => {
                Self::localized_io_reason_with_catalog(catalog, io_err)
            }
        }
    }

    pub(crate) fn format_document_error(&self, err: &document::DocumentError) -> String {
        Self::format_document_error_with_catalog(&self.shell.catalog, err)
    }

    pub(crate) fn notify_saved_file_status(&mut self, dest: &Path) {
        let name = dest
            .file_name()
            .and_then(|s| s.to_str())
            .map_or_else(|| dest.display().to_string(), str::to_owned);
        let msg = self.fmt_msg(
            "status-saved-file",
            &[("name", &name)],
            &format!("Saved '{name}'"),
        );
        self.shell.pending_error = None;
        self.notify_status(msg);
    }

    pub(crate) fn sharing_violation_save_error(
        &self,
        dest: &Path,
        error: &impl std::fmt::Display,
    ) -> AppError {
        let path = dest.display().to_string();
        let detail = error.to_string();
        AppError::Document(self.fmt_msg(
            "err-save-file-in-use",
            &[("path", &path), ("error", &detail)],
            &format!(
                "Cannot save {path}: the file is currently in use by another process ({detail})."
            ),
        ))
    }

    pub(crate) fn manual_atomic_save_error(
        &self,
        dest: &Path,
        error: &autosave::AutosaveError,
    ) -> AppError {
        match error {
            autosave::AutosaveError::DestinationAppeared { .. } => self.save_conflict(),
            autosave::AutosaveError::TargetInUse { source, .. } => {
                self.sharing_violation_save_error(dest, source)
            }
            _ => {
                let reason = self.localized_autosave_reason(error);
                self.manual_save_error(dest, &reason)
            }
        }
    }

    fn save_conflict(&self) -> AppError {
        let key = "save-document-changed";
        AppError::Document(self.shell.catalog.get(key).unwrap_or(key).to_owned())
    }

    fn save_source(&self, second: bool) -> (Option<&Path>, Option<&DocumentController>) {
        if second {
            self.second_sub
                .as_ref()
                .map_or((None, None), |s| (s.path.as_deref(), Some(&s.doc)))
        } else {
            (self.current_path.as_deref(), Some(&self.shell.doc))
        }
    }

    fn lock_io_error(&self, dest: &Path, err: std::io::Error) -> AppError {
        if autosave::is_sharing_violation_io_error(&err) {
            self.sharing_violation_save_error(dest, &err)
        } else {
            AppError::Io(err)
        }
    }

    fn observe_save_destination(
        &self,
        dest: &Path,
        second: bool,
        document_id: Option<u64>,
    ) -> Result<SaveDestinationObservation, AppError> {
        let previous = DiskStamp::capture_for_overwrite(dest)
            .map_err(|err| self.map_manual_io_error(dest, &err))?;
        Ok(SaveDestinationObservation {
            path: dest.to_path_buf(),
            second,
            document_id,
            previous,
        })
    }

    /// Record the version accepted at picker return, never after a confirmation delay.
    fn remember_save_destination(&mut self, dest: &Path, second: bool) -> Result<(), AppError> {
        self.pending_save_destination = None;
        let (source, doc) = self.save_source(second);
        if !source.is_some_and(|p| autosave::same_save_destination(p, dest)) {
            self.pending_save_destination = Some(self.observe_save_destination(
                dest,
                second,
                doc.map(DocumentController::instance_id),
            )?);
        }
        Ok(())
    }

    /// Reserve one directory entry across profiles; check the loaded document or selected
    /// destination version with the same lock held until the atomic write publishes it.
    fn lock_save_destination(
        &mut self,
        dest: &Path,
        second: bool,
    ) -> Result<LockedSaveDestination, AppError> {
        let pending = self.pending_save_destination.take();
        let (source, doc) = self.save_source(second);
        let path_changed = !source.is_some_and(|p| autosave::same_save_destination(p, dest));
        let document_id = doc.map(DocumentController::instance_id);
        let observation = match pending {
            Some(previous) if previous.path == dest && previous.second == second => {
                if previous.document_id != document_id {
                    return Err(self.save_conflict());
                }
                Some(previous)
            }
            _ if path_changed => Some(self.observe_save_destination(dest, second, document_id)?),
            _ => None,
        };
        let Some(guard) = autosave::SaveLockGuard::try_acquire_destination(dest)
            .map_err(|err| self.manual_atomic_save_error(dest, &err))?
        else {
            let key = "save-document-busy";
            return Err(AppError::Document(
                self.shell.catalog.get(key).unwrap_or(key).to_owned(),
            ));
        };
        if !path_changed {
            let unchanged = match doc.and_then(DocumentController::disk_stamp) {
                Some(stamp) => stamp
                    .matches_path(dest)
                    .map_err(|err| self.lock_io_error(dest, err))?,
                // An imported track may have a suggested filename but no version on disk.
                None => !dest
                    .try_exists()
                    .map_err(|err| self.lock_io_error(dest, err))?,
            };
            if !unchanged {
                return Err(self.save_conflict());
            }
        }
        if let Some(ref expected) = observation
            && !DiskStamp::matches_overwrite_path(expected.previous.as_ref(), dest)
                .map_err(|err| self.map_manual_io_error(dest, &err))?
        {
            return Err(self.save_conflict());
        }
        // Both conditions refer to a proven absence: an explicit destination observation or
        // the already-checked current path of an imported, unstamped document. Publish without
        // replacing on Windows so lock-free new Export can never be overwritten in this gap.
        let confirmed_absent = observation
            .as_ref()
            .is_some_and(|obs| obs.previous.is_none())
            || (!path_changed && doc.and_then(DocumentController::disk_stamp).is_none());
        let publication = autosave::AtomicPublication::from_checked_absence(confirmed_absent);
        #[cfg(all(test, windows))]
        core01_publication_tests::after_save_reservation(dest);
        Ok(LockedSaveDestination {
            _guard: guard,
            path_changed,
            observation,
            publication,
        })
    }

    pub(crate) fn save_as_with_encoding(
        &mut self,
        dest: &Path,
        enc: &str,
        has_bom: bool,
    ) -> Result<(), AppError> {
        self.flush_pending_post_open();
        file_menu::commit_pending_time_before_save(self, false);
        let _ = self.commit_pending_karaoke_if_dirty()?;
        let mut save_lock = self.lock_save_destination(dest, false)?;
        self.shell
            .doc
            .flush_amend()
            .map_err(|e| AppError::Document(e.to_string()))?;
        let garbage_patch = self.save_garbage_patch_for_dest(Some(dest));
        let old_parent = self
            .current_path
            .as_deref()
            .and_then(Path::parent)
            .or(self.recovery_origin_dir.as_deref());
        // A directory change also changes the base of every stored relative sidecar.
        // Keep only the small metadata patch for publication after the write succeeds;
        // neither the normal Save hot path nor a failed Save As changes live metadata.
        let rebased_garbage = (old_parent != dest.parent()).then(|| garbage_patch.clone());
        let payload = self
            .encode_save_payload(dest, enc, has_bom, garbage_patch)
            .inspect_err(|err| {
                if matches!(err, AppError::UnmappableEncoding { .. }) {
                    self.pending_save_destination = save_lock.observation.take();
                }
            })?;
        let mut autobackup_err: Option<String> = None;
        if self.shell.applied_settings().autosave.backup_enabled
            && std::fs::symlink_metadata(dest).is_ok_and(|m| m.is_file())
            && let Err(err) =
                autosave::create_autobackup_namespaced(dest, &self.autosave_cfg.backup_dir)
        {
            let err_s = err.to_string();
            let msg = self.fmt_msg(
                "err-autobackup-failed",
                &[("error", &err_s)],
                &format!("Autobackup failed: {err_s}"),
            );
            autobackup_err = Some(msg);
        }
        self.cancel_pending_main_autosaves();
        if let Err(e) = self.shell.doc.save_encoded_bytes_with_publication(
            dest,
            payload,
            enc,
            has_bom,
            false,
            save_lock.publication,
        ) {
            if let Some(msg) = autobackup_err {
                self.push_log_line(format!("ERROR {msg}"));
            }
            return Err(match &e {
                document::DocumentError::Autosave(error) => {
                    self.manual_atomic_save_error(dest, error)
                }
                _ => self.manual_save_error(dest, &e),
            });
        }
        if let Some(patch) = rebased_garbage {
            Self::apply_garbage_patch_to_doc(&mut self.shell.doc, patch);
        }
        self.current_path = Some(dest.to_path_buf());
        self.recovery_origin_dir = None;
        self.shell.record_recent_file(dest.to_path_buf());
        if let Some(name) = dest.file_name().and_then(|s| s.to_str()) {
            name.clone_into(&mut self.shell.script_name);
        }
        let path_changed = save_lock.path_changed;
        drop(save_lock);
        if path_changed || self.session_lock.is_none() {
            self.acquire_session_lock_after_manual_save(false);
        }
        if let Some(msg) = autobackup_err {
            self.notify_error(msg);
        } else {
            self.notify_saved_file_status(dest);
        }
        Ok(())
    }

    pub(crate) fn open_lossy_encoding_prompt(
        &mut self,
        target: dialogs_model::LossyEncodingTarget,
        dest: &Path,
        encoding: &str,
        text_utf8: &str,
    ) -> String {
        self.pending_lossy_non_ass_opt_out = false;
        let mut unmappable_count = 0usize;
        let mut unmappable_preview = String::new();
        let mut seen_chars: Vec<(char, bool)> = Vec::new();
        let mut enc_buf = [0u8; 4];
        for ch in text_utf8.chars() {
            if ch.is_ascii() && ch != '\\' && ch != '~' {
                continue;
            }
            let mappable = if let Some(&(_, cached)) = seen_chars.iter().find(|&&(c, _)| c == ch) {
                cached
            } else {
                let slice = ch.encode_utf8(&mut enc_buf);
                let ok = subtitle_formats::check_text_encoding_lossless(slice, encoding).is_ok();
                if seen_chars.len() < 512 {
                    seen_chars.push((ch, ok));
                }
                ok
            };
            if !mappable {
                unmappable_count = unmappable_count.saturating_add(1);
                if unmappable_preview.chars().count() < 6
                    && !unmappable_preview.chars().any(|c| c == ch)
                {
                    unmappable_preview.push(ch);
                }
            }
        }
        let fname = dest
            .file_name()
            .and_then(|s| s.to_str())
            .map_or_else(|| dest.display().to_string(), str::to_owned);
        self.shell.dialogs.lossy_encoding_prompt = dialogs_model::LossyEncodingPromptState {
            target,
            filename: fname,
            encoding: encoding.to_owned(),
            dest_path: Some(dest.to_path_buf()),
            unmappable_count,
            unmappable_preview,
        };
        self.shell.dialogs.open = Some(ActiveDialog::LossyEncodingPrompt);
        let msg = self.fmt_msg(
            "err-subtitle-unmappable-encoding",
            &[("encoding", encoding)],
            &format!(
                "Cannot save in {encoding}: some characters cannot be represented cleanly in this charset. Save as UTF-8 instead."
            ),
        );
        self.shell.status_message.clone_from(&msg);
        msg
    }

    pub(crate) fn commit_pending_karaoke_if_dirty(&mut self) -> Result<bool, AppError> {
        let Some(k) = self.shell.karaoke.as_ref() else {
            return Ok(false);
        };
        if !k.is_dirty() {
            return Ok(false);
        }
        let line_idx = k.line_index();
        let Some(orig_text) = self
            .shell
            .doc
            .effective_event_text(line_idx)
            .map(str::to_owned)
        else {
            return Ok(false);
        };
        let cmd = self
            .shell
            .karaoke
            .as_mut()
            .and_then(|kara| kara.commit(&orig_text));
        let Some(cmd) = cmd else {
            return Ok(false);
        };
        let ct = if matches!(cmd, EditCommand::ModifyEventText { .. }) {
            CommitType::TEXT
        } else {
            CommitType::TEXT.union(CommitType::TIMES)
        };
        self.commit_and_sync("karaoke timing", cmd, ct)?;
        Ok(true)
    }

    pub(crate) fn encode_ass_payload_bytes(
        script: &ScriptFile,
        enc: &str,
        has_bom: bool,
        garbage_patch: project::GarbageSectionPatch,
    ) -> Result<Vec<u8>, AssEncodeError> {
        let script_has_bom = script.has_bom;
        let is_utf8 = enc.is_empty()
            || enc.eq_ignore_ascii_case("UTF-8")
            || enc.eq_ignore_ascii_case("Unicode (UTF-8)");
        if is_utf8 {
            let bytes = Self::with_patched_sections(script, garbage_patch, |secs| match secs {
                Some((slice, line_endings_valid)) => {
                    ass_core::serialize_ass_with_sections_bytes(script, slice, line_endings_valid)
                }
                None => ass_core::serialize_ass_bytes(script),
            });
            if has_bom == script_has_bom {
                return Ok(bytes);
            }
            if has_bom {
                let mut v = Vec::with_capacity(3 + bytes.len());
                v.extend_from_slice(b"\xEF\xBB\xBF");
                v.extend_from_slice(bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes));
                return Ok(v);
            }
            return Ok(bytes
                .strip_prefix(b"\xEF\xBB\xBF")
                .unwrap_or(&bytes)
                .to_vec());
        }
        let text = Self::with_patched_sections(script, garbage_patch, |secs| match secs {
            Some((slice, line_endings_valid)) => {
                ass_core::serialize_ass_with_sections(script, slice, line_endings_valid)
            }
            None => serialize_ass(script),
        });
        let text_no_bom = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
        match subtitle_formats::encode_text_strict(text_no_bom, enc, has_bom) {
            Ok(encoded) => Ok(encoded),
            Err(subtitle_formats::SubtitleFormatError::UnmappableCharacters { encoding }) => {
                Err(AssEncodeError::Unmappable {
                    encoding,
                    snap: text_no_bom.to_owned(),
                })
            }
            Err(err) => Err(AssEncodeError::Format {
                message: err.to_string(),
            }),
        }
    }

    fn encode_save_payload(
        &mut self,
        dest: &Path,
        enc: &str,
        has_bom: bool,
        garbage_patch: project::GarbageSectionPatch,
    ) -> Result<Vec<u8>, AppError> {
        match Self::encode_ass_payload_bytes(self.shell.doc.script(), enc, has_bom, garbage_patch) {
            Ok(bytes) => Ok(bytes),
            Err(AssEncodeError::Unmappable { encoding, snap }) => {
                let message = self.open_lossy_encoding_prompt(
                    dialogs_model::LossyEncodingTarget::Main,
                    dest,
                    &encoding,
                    &snap,
                );
                Err(AppError::UnmappableEncoding { encoding, message })
            }
            Err(AssEncodeError::Format { message }) => {
                let dest_s = dest.display().to_string();
                let msg = self.fmt_msg(
                    "warn-save-unmappable-chars",
                    &[("encoding", enc), ("path", &dest_s)],
                    &format!(
                        "Cannot save cleanly in {enc}: some characters cannot be represented when saving '{dest_s}'."
                    ),
                );
                self.shell.status_message.clone_from(&msg);
                self.notice = Some(msg.clone());
                Err(AppError::Document(format!("{msg}: {message}")))
            }
        }
    }

    fn save_garbage_patch_for_dest(&self, dest: Option<&Path>) -> project::GarbageSectionPatch {
        let old_dir = self
            .current_path
            .as_deref()
            .and_then(Path::parent)
            .and_then(|p| p.to_str());
        let origin_dir = self.recovery_origin_dir.as_deref().and_then(|p| p.to_str());
        if !self.shell.settings.general.save_ui_state_in_script {
            return match dest.and_then(Path::parent).and_then(|p| p.to_str()) {
                Some(new_dir) => project::patch_rebased_project_links_for_save(
                    self.shell.doc.script(),
                    old_dir.or(origin_dir),
                    new_dir,
                ),
                None => project::GarbageSectionPatch::Unchanged,
            };
        }
        let mut links = project::read_project_links(self.shell.doc.script());
        links.active_line = self.shell.doc.active_line();
        links.scroll_position = self.shell.doc.active_line();
        let new_dir = dest.and_then(Path::parent).and_then(|p| p.to_str());
        if let Some(new_dir) = new_dir {
            project::rebase_project_links_with_origin(&mut links, old_dir, origin_dir, new_dir);
        }
        // The view belongs to the video written beside it. Do not let a video carried over from
        // a previous subtitle replace this document's authored video or its saved view.
        if let Some(video) = self.video_path.as_deref()
            && video.is_absolute()
            && let Some(pb) = self.shell.playback.as_ref()
        {
            let script_dir = new_dir.or_else(|| {
                self.current_path
                    .as_deref()
                    .and_then(Path::parent)
                    .or(self.recovery_origin_dir.as_deref())
                    .and_then(|p| p.to_str())
            });
            let keep_existing = match (links.video_file.as_deref(), script_dir) {
                (Some(stored), Some(dir)) => same_video_file(
                    Path::new(&project::resolve_project_path(dir, stored)),
                    video,
                ),
                _ => false,
            };
            let opened_for_this_doc =
                self.transport.video_opened_for_document == Some(self.shell.doc.instance_id());
            let has_authored_link = links
                .video_file
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty());
            if keep_existing || opened_for_this_doc || !has_authored_link {
                links.video_position = Some(pb.current_frame());
                links.video_zoom_percent = (self.shell.video.zoom_mode
                    == ui_video::ZoomMode::Fixed)
                    .then(|| f64::from(self.shell.video.zoom_tenths) / 1000.0);
                if !keep_existing && let Some(vs) = video.to_str() {
                    links.video_file = Some(script_dir.map_or_else(
                        || vs.to_owned(),
                        |dir| project::make_relative_to_script(dir, vs),
                    ));
                }
            }
        }
        project::patch_project_garbage(self.shell.doc.script(), &links)
    }

    pub(crate) fn apply_garbage_patch_to_script(
        script: &mut ScriptFile,
        patch: project::GarbageSectionPatch,
    ) {
        use project::GarbageSectionPatch::{Inserted, Removed, Replaced, Unchanged};
        match patch {
            Unchanged => {}
            Removed(index) => {
                if matches!(script.sections.get(index), Some(Section::AegisubGarbage(_))) {
                    script.sections.remove(index);
                    script.line_endings = None;
                }
            }
            Replaced {
                index,
                section,
                invalidate_line_endings,
            } => {
                if matches!(script.sections.get(index), Some(Section::AegisubGarbage(_))) {
                    script.sections[index] = Section::AegisubGarbage(section);
                    if invalidate_line_endings {
                        script.line_endings = None;
                    }
                }
            }
            Inserted { index, section } => {
                if index <= script.sections.len() {
                    script
                        .sections
                        .insert(index, Section::AegisubGarbage(section));
                    script.line_endings = None;
                }
            }
        }
    }

    pub(crate) fn apply_garbage_patch_to_doc(
        doc: &mut DocumentController,
        patch: project::GarbageSectionPatch,
    ) {
        use project::GarbageSectionPatch::{Inserted, Removed, Replaced, Unchanged};
        match patch {
            Unchanged => {}
            Removed(index) => doc.record_saved_project_garbage(index, None, false),
            Replaced {
                index,
                section,
                invalidate_line_endings,
            } => doc.record_saved_project_garbage(index, Some(section), invalidate_line_endings),
            Inserted { index, section } => {
                doc.record_saved_project_garbage(index, Some(section), true);
            }
        }
    }

    pub(crate) fn with_patched_sections<R>(
        script: &ScriptFile,
        patch: project::GarbageSectionPatch,
        f: impl FnOnce(Option<(&[&Section], bool)>) -> R,
    ) -> R {
        match patch {
            project::GarbageSectionPatch::Unchanged => f(None),
            project::GarbageSectionPatch::Removed(idx) => {
                let secs: Vec<&Section> = script
                    .sections
                    .iter()
                    .enumerate()
                    .filter_map(|(i, s)| (i != idx).then_some(s))
                    .collect();
                f(Some((&secs, false)))
            }
            project::GarbageSectionPatch::Replaced {
                index,
                section,
                invalidate_line_endings,
            } => {
                let wrapped = Section::AegisubGarbage(section);
                let secs: Vec<&Section> = script
                    .sections
                    .iter()
                    .enumerate()
                    .map(|(i, s)| if i == index { &wrapped } else { s })
                    .collect();
                f(Some((&secs, !invalidate_line_endings)))
            }
            project::GarbageSectionPatch::Inserted { index, section } => {
                let wrapped = Section::AegisubGarbage(section);
                let mut secs: Vec<&Section> = Vec::with_capacity(script.sections.len() + 1);
                secs.extend(script.sections[..index].iter());
                secs.push(&wrapped);
                secs.extend(script.sections[index..].iter());
                f(Some((&secs, false)))
            }
        }
    }

    pub(crate) fn save_target_is_second(&self) -> bool {
        let main_dirty = self.shell.doc.is_dirty()
            || (self.shell.editbox.target_doc_slot == 0
                && self.shell.editbox.has_pending_time_edit())
            || self
                .shell
                .karaoke
                .as_ref()
                .is_some_and(ui_audio::KaraokeTimingController::is_dirty);
        let second_dirty = self
            .second_sub
            .as_ref()
            .is_some_and(crate::second_sub_bridge::second_sub_has_unsaved_changes)
            || (crate::second_sub_bridge::edit_target_is_second(self)
                && self.shell.editbox.has_pending_time_edit());
        if crate::second_sub_bridge::edit_target_is_second(self) {
            second_dirty || !main_dirty
        } else {
            !main_dirty && second_dirty
        }
    }

    /// The File menu, toolbar and Save shortcut all dispatch the same operation.
    fn dispatch_save_subtitles(&mut self) -> Result<(), AppError> {
        if self.save_target_is_second() {
            let _ = self.save_second_subtitle_or_save_as()?;
        } else {
            let _ = self.save_or_save_as()?;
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
        if self.file_dialogs.is_none() {
            return Err(AppError::Document(
                "no file path set; use Save As".to_owned(),
            ));
        }
        file_menu::save_as_interactive(self, false)
    }

    /// Returns the delay until the next due autosave snapshot (plus a 5ms timer slack) or worker
    /// poll while idle, or `None` when no autosave work is pending so clean idle sessions emit
    /// zero timer wakeups.
    #[must_use]
    pub fn next_autosave_repaint_delay(&self, now_ns: u64) -> Option<std::time::Duration> {
        let auto = &self.shell.applied_settings().autosave;
        if !auto.enabled {
            return None;
        }
        if self.autosave_slice.active {
            return Some(std::time::Duration::from_millis(1));
        }
        let on_every_change = auto.on_every_change;
        if self.shell.autosave_interval_ns == 0 && !on_every_change {
            return if self.autosave_in_flight > 0 {
                Some(std::time::Duration::from_millis(25))
            } else {
                None
            };
        }
        let interval_ns = self.shell.autosave_interval_ns;
        let backoff_rem = self.autosave_backoff_until_ns.saturating_sub(now_ns);
        let main_rem = (!self.has_active_main_autosave_job()
            && ((self.shell.doc.is_autosave_dirty()
                && self.autosave_enqueued_commit != Some(self.shell.doc.autosave_commit_id()))
                || self.recovery_draft_changed(false)))
        .then(|| {
            let due_rem = if on_every_change {
                if self.shell.last_autosave_ns == 0 {
                    0
                } else {
                    ui_shell::ON_EVERY_CHANGE_MIN_GAP_NS
                        .saturating_sub(now_ns.saturating_sub(self.shell.last_autosave_ns))
                }
            } else {
                interval_ns.saturating_sub(now_ns.saturating_sub(self.shell.last_autosave_ns))
            };
            due_rem.max(backoff_rem)
        });
        let sec_rem = self
            .second_sub
            .as_ref()
            .filter(|s| {
                !self.has_active_second_autosave_job()
                    && ((second_sub_bridge::second_sub_has_recoverable_changes(s)
                        && s.autosave_enqueued_commit != Some(s.doc.autosave_commit_id()))
                        || self.recovery_draft_changed(true))
            })
            .map(|_| {
                let due_rem = if on_every_change {
                    if self.second_sub_last_autosave_ns == 0 {
                        0
                    } else {
                        ui_shell::ON_EVERY_CHANGE_MIN_GAP_NS
                            .saturating_sub(now_ns.saturating_sub(self.second_sub_last_autosave_ns))
                    }
                } else {
                    interval_ns
                        .saturating_sub(now_ns.saturating_sub(self.second_sub_last_autosave_ns))
                };
                due_rem.max(backoff_rem)
            });
        let earliest_rem = match (main_rem, sec_rem) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let mut delay = earliest_rem.map(|rem_ns| {
            std::time::Duration::from_nanos(rem_ns)
                .saturating_add(std::time::Duration::from_millis(5))
        });
        if self.autosave_in_flight > 0 {
            delay = Some(delay.map_or(std::time::Duration::from_millis(25), |d| {
                d.min(std::time::Duration::from_millis(25))
            }));
        }
        delay
    }

    pub(crate) fn ensure_autosave_worker(&mut self) -> Result<&AutosaveWorker, AppError> {
        // Prune with the APPLIED keep count / max age, never an unapplied Preferences draft (W20).
        let auto = &self.shell.applied_settings().autosave;
        self.autosave_cfg.max_age_days = auto.max_age_days;
        self.autosave_cfg.max_keep = auto.keep_count.max(1);
        let desired_dir = self.autosave_cfg.autosave_dir.clone();
        let directory_changed = self.autosave_worker_dir.as_ref() != Some(&desired_dir);
        if directory_changed {
            self.protected_autosave_draft = [None; 2];
        }
        if self.autosave_worker.is_none() || directory_changed {
            if let Some(old_worker) = self.autosave_worker.take() {
                old_worker.cancel();
                let _ = std::thread::Builder::new()
                    .name("hlouis-autosave-reap".to_owned())
                    .spawn(move || drop(old_worker));
            }
            let spawned = AutosaveWorker::spawn(self.autosave_cfg.clone())
                .map_err(|e| self.wrapped_autosave_failure(&e))?;
            self.autosave_worker = Some(spawned);
            self.autosave_worker_dir = Some(desired_dir);
            self.autosave_in_flight = 0;
            self.autosave_stale_cancellations = 0;
            self.autosave_enqueued_commit = None;
            self.autosave_queue.clear();
            self.autosave_jobs.clear();
            self.autosave_slice.cancel();
            self.autosave_consecutive_errors = 0;
            self.autosave_backoff_until_ns = 0;
            self.last_autosave_error_notice = None;
            if let Some(ref mut sec) = self.second_sub {
                sec.autosave_enqueued_commit = None;
            }
        } else if let Some(ref worker) = self.autosave_worker {
            worker.update_config(self.autosave_cfg.clone());
        }
        self.autosave_worker.as_ref().ok_or_else(|| {
            self.wrapped_autosave_failure(&autosave::AutosaveError::WorkerDisconnected)
        })
    }

    pub(crate) fn cancel_pending_autosaves(&mut self) {
        self.protected_autosave_draft = [None; 2];
        self.autosave_slice.cancel();
        self.autosave_stale_cancellations = self
            .autosave_stale_cancellations
            .saturating_add(self.autosave_in_flight);
        if let Some(ref worker) = self.autosave_worker {
            worker.cancel();
        }
        for job in self.autosave_jobs.values_mut() {
            job.cancelled = true;
        }
        self.autosave_in_flight = 0;
        self.autosave_enqueued_commit = None;
        self.autosave_queue.clear();
        if let Some(ref mut sec) = self.second_sub {
            sec.autosave_enqueued_commit = None;
        }
    }

    /// Drops a worker whose thread has died: no result will come for its jobs, and the next due
    /// autosave starts a fresh one.
    fn drop_dead_autosave_worker(&mut self) -> Result<(), AppError> {
        if !self
            .autosave_worker
            .as_ref()
            .is_some_and(AutosaveWorker::is_finished)
        {
            return Ok(());
        }
        self.autosave_worker = None;
        self.reset_autosave_tracking();
        Err(self.wrapped_autosave_failure(&autosave::AutosaveError::WorkerDisconnected))
    }

    fn reset_autosave_tracking(&mut self) {
        self.autosave_jobs.clear();
        self.autosave_queue.clear();
        self.autosave_in_flight = 0;
        self.autosave_stale_cancellations = 0;
        self.autosave_enqueued_commit = None;
        if let Some(ref mut sec) = self.second_sub {
            sec.autosave_enqueued_commit = None;
        }
    }

    pub(crate) fn cancel_pending_main_autosaves(&mut self) {
        self.protected_autosave_draft[0] = None;
        self.autosave_slice.cancel();
        let stem = self.current_autosave_stem();
        if let Some(ref worker) = self.autosave_worker {
            worker.cancel_stem(&stem);
        }
        let mut cancelled_main = 0usize;
        for job in self.autosave_jobs.values_mut() {
            if !job.is_second && !job.cancelled {
                job.cancelled = true;
                cancelled_main = cancelled_main.saturating_add(1);
            }
        }
        self.autosave_stale_cancellations = self
            .autosave_stale_cancellations
            .saturating_add(cancelled_main);
        self.autosave_in_flight = self.autosave_in_flight.saturating_sub(cancelled_main);
        self.autosave_enqueued_commit = None;
        self.autosave_queue.retain(|&(is_sec, _)| is_sec);
    }

    pub(crate) fn cancel_pending_second_autosaves(&mut self) {
        self.protected_autosave_draft[1] = None;
        let stem = self.second_sub_session_lock.as_ref().map_or_else(
            || {
                let sec_path = self.second_sub.as_ref().and_then(|s| s.path.as_deref());
                second_sub_bridge::second_sub_autosave_stem(sec_path, self.second_sub_untitled_seq)
            },
            |l| l.autosave_stem().to_owned(),
        );
        if let Some(ref worker) = self.autosave_worker {
            worker.cancel_stem(&stem);
        }
        let mut cancelled_sec = 0usize;
        for job in self.autosave_jobs.values_mut() {
            if job.is_second && !job.cancelled {
                job.cancelled = true;
                cancelled_sec = cancelled_sec.saturating_add(1);
            }
        }
        self.autosave_stale_cancellations = self
            .autosave_stale_cancellations
            .saturating_add(cancelled_sec);
        self.autosave_in_flight = self.autosave_in_flight.saturating_sub(cancelled_sec);
        if let Some(ref mut sec) = self.second_sub {
            sec.autosave_enqueued_commit = None;
        }
        self.autosave_queue.retain(|&(is_sec, _)| !is_sec);
    }

    // The prompt and view belong to the outgoing main document, not to the video provider.
    // A fresh ASS open stages its own view later, after the document has been installed.
    fn clear_pending_project_video(&mut self) {
        self.transport.clear_startup_project_seek();
        self.pending_remembered_video = None;
        self.transport.pending_sidecars = linked_inputs::Sidecars::default();
        self.transport.pending_project_video_pos = None;
        self.transport.pending_project_video_zoom = None;
        self.transport.pending_project_video_target = None;
    }

    pub(crate) fn on_new_subtitle_doc_loaded(&mut self) {
        self.prepare_main_document_view();
        if self.preserving_second_on_revert {
            self.cancel_pending_main_autosaves();
        } else {
            self.cancel_pending_autosaves();
            self.second_sub_last_autosave_ns = 0;
            self.deferred_revert_preserve_second = false;
        }
        self.shell.last_autosave_ns = 0;
        self.autosave_consecutive_errors = 0;
        self.autosave_backoff_until_ns = 0;
        self.last_autosave_error_notice = None;
        self.reset_main_document_view_jobs();
        // Clear previous document's QuickFilter and LineFilter before any per-path restore hook (B32).
        self.shell.grid.filter.clear();
        self.shell.grid.model.clear_filter();
        self.shell
            .grid
            .model
            .set_line_filter(ui_grid::LineFilter::All);
        if let Some(ref mut sec) = self.second_sub {
            sec.set_active_line_filter(ui_grid::LineFilter::All);
        }
    }

    fn prepare_main_document_view(&mut self) {
        self.mkv_picker_records_recent = false;
        self.clear_pending_project_video();
    }

    /// Rebinds an edit to the new Main script side without cancelling Second's recovery.
    pub(crate) fn on_main_mkv_history_side_changed(&mut self) {
        self.prepare_main_document_view();
        // The outgoing title, path, and session lock are still intact here.
        self.cancel_pending_main_autosaves();
        self.shell.last_autosave_ns = 0;
        self.reset_main_document_view_jobs();
        // Keep the shared line filter and autosave backoff/notice: Second still uses them.
    }

    fn reset_main_document_view_jobs(&mut self) {
        self.pending_lossy_continuation = None;
        self.pending_lossy_microdvd_fps = None;
        self.pending_lossy_non_ass_opt_out = false;
        self.pending_non_ass_continuation = None;
        self.pending_save_destination = None;
        self.shell.dialogs.lossy_encoding_prompt.clear();
        automation_bridge::cancel_running_macro(self);
        self.cancel_kara_templater_job();
        mkv_host::cancel_scan_and_preview_jobs(self);
        if let Some(job) = self.transport.fonts_collect_job.take() {
            job.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        if let Some(mut job) = self.transport.wav_export_job.take() {
            job.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(h) = job.join_handle.take() {
                self.transport
                    .retired_wav_handles
                    .retain(|j| !j.is_finished());
                self.transport.retired_wav_handles.push(h);
            }
        }
        self.transport.frame_check_rx = None;
        self.shell.dialogs.frame_check.checking = false;
        if self.shell.dialogs.open != Some(ActiveDialog::ChooseAudioTrack) {
            self.shell.dialogs.open = None;
        }
    }

    #[cfg(test)]
    fn handle_autosave_result(
        &mut self,
        res: Result<PathBuf, autosave::AutosaveError>,
    ) -> Result<Option<PathBuf>, AppError> {
        if self.autosave_stale_cancellations > 0 {
            self.autosave_stale_cancellations -= 1;
            return match res {
                Ok(_) | Err(autosave::AutosaveError::Cancelled) => Ok(None),
                Err(e) => Err(self.wrapped_autosave_failure(&e)),
            };
        }
        match res {
            Ok(path) => {
                self.autosave_in_flight = self.autosave_in_flight.saturating_sub(1);
                let queued = self.autosave_queue.pop_front();
                let (is_second, enqueued_cid) = match queued {
                    Some((sec, cid)) => (sec, Some(cid)),
                    None => (
                        path.file_name()
                            .and_then(|s| s.to_str())
                            .is_some_and(is_second_sub_autosave_filename),
                        None,
                    ),
                };
                if is_second {
                    if let Some(ref mut sec) = self.second_sub
                        && enqueued_cid.or(sec.autosave_enqueued_commit)
                            == Some(sec.doc.autosave_commit_id())
                    {
                        sec.doc.mark_autosaved();
                    }
                } else if enqueued_cid.or(self.autosave_enqueued_commit)
                    == Some(self.shell.doc.autosave_commit_id())
                {
                    self.shell.doc.mark_autosaved();
                }
                Ok(Some(path))
            }
            Err(autosave::AutosaveError::Cancelled) => {
                self.autosave_in_flight = self.autosave_in_flight.saturating_sub(1);
                if let Some((is_second, cid)) = self.autosave_queue.pop_front() {
                    if is_second {
                        if let Some(ref mut sec) = self.second_sub
                            && sec.autosave_enqueued_commit == Some(cid)
                        {
                            sec.autosave_enqueued_commit = None;
                        }
                    } else if self.autosave_enqueued_commit == Some(cid) {
                        self.autosave_enqueued_commit = None;
                    }
                }
                Ok(None)
            }
            Err(e) => {
                self.autosave_in_flight = self.autosave_in_flight.saturating_sub(1);
                if let Some((is_second, cid)) = self.autosave_queue.pop_front() {
                    if is_second {
                        if let Some(ref mut sec) = self.second_sub
                            && sec.autosave_enqueued_commit == Some(cid)
                        {
                            sec.autosave_enqueued_commit = None;
                        }
                    } else if self.autosave_enqueued_commit == Some(cid) {
                        self.autosave_enqueued_commit = None;
                    }
                }
                Err(self.wrapped_autosave_failure(&e))
            }
        }
    }

    pub(crate) fn has_active_main_autosave_job(&self) -> bool {
        if !self.autosave_jobs.is_empty() {
            return self
                .autosave_jobs
                .values()
                .any(|j| !j.cancelled && !j.is_second);
        }
        self.autosave_in_flight > 0
    }

    pub(crate) fn has_active_second_autosave_job(&self) -> bool {
        if self
            .autosave_jobs
            .values()
            .any(|j| !j.cancelled && j.is_second)
        {
            return true;
        }
        self.autosave_queue.iter().any(|&(is_sec, _)| is_sec)
    }

    pub(crate) fn record_enqueued_autosave_job(
        &mut self,
        enq: autosave::EnqueuedAutosaveJob,
        is_second: bool,
        commit: u64,
        draft: Option<DraftStamp>,
    ) {
        let doc_id = if is_second {
            self.second_sub.as_ref().map(|sec| sec.doc.instance_id())
        } else {
            Some(self.shell.doc.instance_id())
        };
        if let Some(old_id) = enq.superseded_job_id
            && let Some(old_job) = self.autosave_jobs.remove(&old_id)
        {
            if old_job.cancelled {
                self.autosave_stale_cancellations =
                    self.autosave_stale_cancellations.saturating_sub(1);
            } else {
                self.autosave_in_flight = self.autosave_in_flight.saturating_sub(1);
                if let Some(pos) = self
                    .autosave_queue
                    .iter()
                    .position(|&(s, c)| s == old_job.is_second && c == old_job.commit_id)
                {
                    let _ = self.autosave_queue.remove(pos);
                }
            }
        }
        self.autosave_jobs.insert(
            enq.job_id,
            TrackedAutosaveJob {
                is_second,
                commit_id: commit,
                cancelled: false,
                doc_id,
                draft,
            },
        );
        self.autosave_in_flight = self.autosave_in_flight.saturating_add(1);
        self.autosave_queue.push_back((is_second, commit));
    }

    fn clear_enqueued_commit_if_matches(&mut self, is_second: bool, commit_id: u64) {
        if is_second {
            if let Some(ref mut sec) = self.second_sub
                && sec.autosave_enqueued_commit == Some(commit_id)
            {
                sec.autosave_enqueued_commit = None;
            }
        } else if self.autosave_enqueued_commit == Some(commit_id) {
            self.autosave_enqueued_commit = None;
        }
    }

    fn handle_autosave_job_result(
        &mut self,
        jr: autosave::AutosaveJobResult,
    ) -> Result<Option<PathBuf>, AppError> {
        let Some(job) = self.autosave_jobs.remove(&jr.job_id) else {
            // Not tracked here: it must not settle another job's accounting.
            return match jr.result {
                Ok(_) | Err(autosave::AutosaveError::Cancelled) => Ok(None),
                Err(e) => Err(self.wrapped_autosave_failure(&e)),
            };
        };
        if job.cancelled {
            self.autosave_stale_cancellations = self.autosave_stale_cancellations.saturating_sub(1);
            return match jr.result {
                Ok(_) | Err(autosave::AutosaveError::Cancelled) => Ok(None),
                Err(e) => Err(self.wrapped_autosave_failure(&e)),
            };
        }
        self.autosave_in_flight = self.autosave_in_flight.saturating_sub(1);
        if let Some(pos) = self
            .autosave_queue
            .iter()
            .position(|&(s, c)| s == job.is_second && c == job.commit_id)
        {
            let _ = self.autosave_queue.remove(pos);
        }
        match jr.result {
            Ok(path) => {
                if job.is_second {
                    if let Some(ref mut sec) = self.second_sub
                        && Some(sec.doc.instance_id()) == job.doc_id
                    {
                        self.protected_autosave_draft[1] = job.draft;
                        if sec.doc.autosave_commit_id() == job.commit_id {
                            sec.doc.mark_autosaved();
                        }
                    }
                } else if Some(self.shell.doc.instance_id()) == job.doc_id {
                    self.protected_autosave_draft[0] = job.draft;
                    if self.shell.doc.autosave_commit_id() == job.commit_id {
                        self.shell.doc.mark_autosaved();
                    }
                }
                Ok(Some(path))
            }
            Err(autosave::AutosaveError::Cancelled) => {
                self.clear_enqueued_commit_if_matches(job.is_second, job.commit_id);
                Ok(None)
            }
            Err(e) => {
                self.clear_enqueued_commit_if_matches(job.is_second, job.commit_id);
                Err(self.wrapped_autosave_failure(&e))
            }
        }
    }

    pub(crate) fn release_session_lock(&mut self) {
        self.session_lock = None;
        self.open_in_other_window_notice = None;
    }

    pub(crate) fn acquire_session_lock_for_current_doc(&mut self) {
        self.acquire_session_lock_inner(true);
    }

    pub(crate) fn acquire_session_lock_inner(&mut self, check_recovery: bool) {
        self.acquire_session_lock_with_display(check_recovery, RecoveryErrorDisplay::Normal);
    }

    pub(crate) fn acquire_session_lock_after_manual_save(&mut self, check_recovery: bool) {
        self.acquire_session_lock_with_display(
            check_recovery,
            RecoveryErrorDisplay::AfterManualSave,
        );
    }

    pub(crate) fn notify_saved_recovery_warning(&mut self, reason: &str) {
        let message = self.fmt_msg(
            "warn-save-recovery-update-failed",
            &[("reason", reason)],
            &format!("File saved. Couldn't update autosave recovery information: {reason}"),
        );
        self.shell.status_message.clone_from(&message);
        self.push_log_line(format!("WARN {message}"));
        self.notice = Some(message);
    }

    fn report_recovery_failure(&mut self, display: RecoveryErrorDisplay, reason: String) {
        match display {
            RecoveryErrorDisplay::Normal => self.notify_error(reason),
            RecoveryErrorDisplay::AfterManualSave => self.notify_saved_recovery_warning(&reason),
            RecoveryErrorDisplay::LogOnly => self.push_log_line(format!("WARN {reason}")),
        }
    }

    fn acquire_session_lock_with_display(
        &mut self,
        check_recovery: bool,
        display: RecoveryErrorDisplay,
    ) {
        self.release_session_lock();
        let fallback = Path::new(&self.shell.script_name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&self.shell.script_name);
        let (lock, had_stale) = match autosave::SessionLock::acquire_for_path(
            &self.autosave_cfg.autosave_dir,
            self.current_path.as_deref(),
            fallback,
        ) {
            Ok(acquired) => acquired,
            Err(err) => {
                self.report_recovery_failure(display, err.to_string());
                if check_recovery {
                    // Preserve the post-save warning while logging failures from the scan.
                    let scan_display = match display {
                        RecoveryErrorDisplay::AfterManualSave => RecoveryErrorDisplay::LogOnly,
                        other => other,
                    };
                    self.check_crash_recovery_with_display(scan_display);
                }
                return;
            }
        };
        let should_check_recovery = had_stale || !lock.recovery_warnings().is_empty();
        for warning in lock.recovery_warnings() {
            self.push_log_line(format!("WARN {warning}"));
        }
        if self.current_path.is_some()
            && let Some(other_pid) = lock.other_live_pid()
        {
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
        if check_recovery && should_check_recovery {
            self.check_crash_recovery_with_display(display);
        }
    }

    fn current_autosave_stem(&self) -> String {
        if let Some(ref lock) = self.session_lock {
            return lock.autosave_stem().to_owned();
        }
        if self.current_path.is_none() {
            return untitled_instance_stem(false, self.untitled_seq);
        }
        let fallback = Path::new(&self.shell.script_name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&self.shell.script_name);
        let stem = autosave::namespaced_doc_stem(self.current_path.as_deref(), fallback);
        format!("{stem}.p{}-0", std::process::id())
    }

    pub(crate) fn enqueue_autosave_snapshot(
        &mut self,
        stem: String,
        snap: ScriptFile,
        commit: u64,
        last_autosave_ns: u64,
        is_second: bool,
        draft: Option<RecoveryDraft>,
    ) -> Result<(), AppError> {
        let stamp = draft.as_ref().map(|d| d.stamp);
        let enq = self
            .ensure_autosave_worker()?
            .enqueue_snapshot_tracked(stem, move || {
                let snap = if let Some(draft) = draft {
                    draft.apply(snap)
                } else {
                    snap
                };
                ass_core::serialize_ass_bytes(&snap)
            })
            .map_err(|e| self.wrapped_autosave_failure(&e))?;
        self.record_enqueued_autosave_job(enq, is_second, commit, stamp);
        if is_second {
            self.second_sub_last_autosave_ns = last_autosave_ns;
            if let Some(ref mut sec) = self.second_sub {
                sec.autosave_enqueued_commit = Some(commit);
            }
        } else {
            self.shell.last_autosave_ns = last_autosave_ns;
            self.autosave_enqueued_commit = Some(commit);
        }
        Ok(())
    }

    fn enqueue_autosave_bytes(
        &mut self,
        stem: String,
        bytes: Vec<u8>,
        commit: u64,
        last_autosave_ns: u64,
        draft: Option<Box<RecoveryDraft>>,
    ) -> Result<(), AppError> {
        let stamp = draft.as_ref().map(|d| d.stamp);
        let worker = self.ensure_autosave_worker()?;
        let enq = if let Some(draft) = draft {
            // Keep the existing large-script UI slicing. Only the worker decodes our
            // serialized snapshot and layers the copied UI drafts over it when needed.
            worker.enqueue_snapshot_tracked(stem, move || {
                let (parsed, _) = ass_core::parse_ass_bytes(&bytes);
                ass_core::serialize_ass_bytes(&draft.apply(parsed.value))
            })
        } else {
            worker.enqueue_bytes_tracked(stem, bytes)
        }
        .map_err(|e| self.wrapped_autosave_failure(&e))?;
        self.autosave_enqueued_commit = Some(commit);
        self.record_enqueued_autosave_job(enq, false, commit, stamp);
        self.shell.last_autosave_ns = last_autosave_ns;
        Ok(())
    }

    fn start_or_enqueue_small_autosave(
        &mut self,
        commit: u64,
        now_ns: u64,
    ) -> Result<bool, AppError> {
        if self.session_lock.is_none() {
            self.acquire_session_lock_inner(false);
        }
        let draft = self.capture_recovery_draft(false);
        let script = self.shell.doc.script();
        let mut events_idx = None;
        let mut events_sec_count = 0usize;
        for (idx, sec) in script.sections.iter().enumerate() {
            if matches!(sec, Section::Events(_)) {
                events_idx = Some(idx);
                events_sec_count += 1;
            }
        }
        let stem = self.current_autosave_stem();
        if let Some(ev_sec_idx) = events_idx
            && let Section::Events(ev_sec) = &script.sections[ev_sec_idx]
            && events_sec_count == 1
            && !ev_sec.format.is_empty()
            && ev_sec.entries().len() > AUTOSAVE_SLICE_ENTRIES
        {
            init_autosave_slice_preamble(
                &mut self.autosave_slice,
                script,
                AutosaveSliceParams {
                    doc_instance_id: self.shell.doc.instance_id(),
                    non_text_revision: self.shell.doc.non_text_revision(),
                    ev_sec_idx,
                    stem,
                    commit,
                    now_ns,
                },
            );
            self.autosave_slice.draft = draft.map(Box::new);
            return Ok(true);
        }
        let snap = self.shell.doc.snapshot_script_for_recovery();
        self.enqueue_autosave_snapshot(stem, snap, commit, now_ns, false, draft)?;
        Ok(false)
    }

    #[allow(clippy::too_many_lines)]
    fn advance_autosave_slice(&mut self, now_ns: u64) -> Result<(), AppError> {
        let commit = self.shell.doc.autosave_commit_id();
        let doc_inst = self.shell.doc.instance_id();
        let non_text_rev = self.shell.doc.non_text_revision();
        if self.autosave_slice.active {
            let cur_events_len = self
                .shell
                .doc
                .script()
                .sections
                .get(self.autosave_slice.events_sec_idx)
                .and_then(|s| match s {
                    Section::Events(ev) => Some(ev.entries().len()),
                    _ => None,
                })
                .unwrap_or(0);
            if self.autosave_slice.doc_instance_id != doc_inst
                || self.autosave_slice.non_text_revision != non_text_rev
                || self.autosave_slice.events_entry_len != cur_events_len
            {
                self.autosave_slice.cancel();
                return Ok(());
            }
            // Keep slicing during continuous `amend_text` typing (`H02-10`) so >4k-line scripts
            // never starve autosave; only abort if a non-amend commit invalidated prior lines.
            if self.autosave_slice.commit_id != commit {
                if let Some((amend_idx, _)) = self.shell.doc.recovery_amended_text_line() {
                    if amend_idx >= self.autosave_slice.event_ordinal {
                        self.autosave_slice.commit_id = commit;
                    }
                } else {
                    self.autosave_slice.cancel();
                    return Ok(());
                }
            }
        } else if !self.start_or_enqueue_small_autosave(commit, now_ns)? {
            return Ok(());
        }

        let amend_override = self.shell.doc.recovery_amended_text_line();
        let script = self.shell.doc.script();
        let per_line = script.line_endings.as_deref();
        let default_le = script.line_ending;

        let slice = &mut self.autosave_slice;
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
            match entry {
                EventEntry::Event(ev) => {
                    if let Some((amend_idx, amend_text)) = amend_override
                        && slice.event_ordinal == amend_idx
                    {
                        let mut patched = ev.clone();
                        ass_core::history::set_event_text_preserving_extradata(
                            &mut patched,
                            amend_text,
                        );
                        write_event_line_into(&mut slice.buf, &patched, None, &ev_sec.format);
                    } else {
                        write_event_line_into(&mut slice.buf, ev, None, &ev_sec.format);
                    }
                    slice.event_ordinal += 1;
                }
                EventEntry::Comment(line) | EventEntry::Raw(line) => slice.buf.push_str(line),
                EventEntry::Blank => {}
            }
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
        let slice_commit = slice.commit_id;
        let started_ns = slice.started_ns;
        slice.active = false;
        slice.next_entry_idx = 0;
        slice.event_ordinal = 0;
        slice.line_idx = 0;
        let draft = slice.draft.take();
        self.enqueue_autosave_bytes(stem, bytes, slice_commit, now_ns.max(started_ns), draft)
    }

    /// Polls the autosave interval, drains completed off-thread snapshots, and enqueues a new
    /// atomic autosave on [`AutosaveWorker`] when due without blocking the UI thread on disk I/O.
    pub fn poll_autosave(&mut self, now_ns: u64) -> Result<Option<PathBuf>, AppError> {
        const BACKOFF_NS: [u64; 4] = [1_500_000_000, 5_000_000_000, 15_000_000_000, 60_000_000_000];
        if self.shell.doc.is_autosave_dirty() {
            self.flush_pending_post_open();
        }
        let mut completed: Option<PathBuf> = None;
        let mut first_err: Option<AppError> = None;
        if let Some(worker) = self.autosave_worker.as_ref() {
            let results = worker.drain_job_results();
            for jr in results {
                match self.handle_autosave_job_result(jr) {
                    Ok(Some(path)) => completed = Some(path),
                    Ok(None) => {}
                    Err(err) => {
                        if first_err.is_none() {
                            first_err = Some(err);
                        }
                    }
                }
            }
        }
        if first_err.is_none() {
            first_err = self.drop_dead_autosave_worker().err();
        }
        if completed.is_some() && first_err.is_none() {
            self.autosave_consecutive_errors = 0;
            self.autosave_backoff_until_ns = 0;
            self.last_autosave_error_notice = None;
        }

        if first_err.is_none() && now_ns >= self.autosave_backoff_until_ns {
            if self.autosave_slice.active
                && let Err(err) = self.advance_autosave_slice(now_ns)
            {
                first_err = Some(err);
            }
            if first_err.is_none()
                && !self.autosave_slice.active
                && !self.has_active_main_autosave_job()
                && self.shell.autosave_clock_due(now_ns)
                && ((self.shell.doc.is_autosave_dirty()
                    && self.autosave_enqueued_commit != Some(self.shell.doc.autosave_commit_id()))
                    || self.recovery_draft_changed(false))
                && let Err(err) = self.advance_autosave_slice(now_ns)
            {
                first_err = Some(err);
            }
            if first_err.is_none()
                && let Err(err) = second_sub_bridge::poll_second_sub_autosave(self, now_ns)
            {
                first_err = Some(err);
            }
        }

        if let Some(err) = first_err {
            self.autosave_consecutive_errors = self.autosave_consecutive_errors.saturating_add(1);
            let idx = usize::try_from(self.autosave_consecutive_errors.saturating_sub(1))
                .unwrap_or(3)
                .min(3);
            self.autosave_backoff_until_ns = now_ns.saturating_add(BACKOFF_NS[idx]);
            let commit_key = self.shell.doc.commit_id()
                ^ self
                    .second_sub
                    .as_ref()
                    .map_or(0, |s| s.doc.commit_id().rotate_left(17));
            let err_s = err.to_string();
            if self.last_autosave_error_notice.as_ref() == Some(&(commit_key, err_s.clone())) {
                self.notify_log_only(format!("Autosave paused (backoff): {err_s}"));
                return Ok(completed);
            }
            self.last_autosave_error_notice = Some((commit_key, err_s));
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
            match worker.recv_job_result() {
                Ok(jr) => {
                    if let Some(path) = self.handle_autosave_job_result(jr)? {
                        completed = Some(path);
                    }
                }
                Err(_e) => {
                    self.autosave_worker = None;
                    self.reset_autosave_tracking();
                    return Err(
                        self.wrapped_autosave_failure(&autosave::AutosaveError::WorkerDisconnected)
                    );
                }
            }
        }
        Ok(completed)
    }

    /// Cleans up stale dead-PID temporary staging files across `autosave_dir`, `backup_dir`,
    /// fallback recovery directory, and active script/settings directories (`Item D`).
    pub fn cleanup_stale_temp_files_startup(&mut self) -> usize {
        let mut dirs: Vec<PathBuf> = Vec::with_capacity(6);
        dirs.push(self.autosave_cfg.autosave_dir.clone());
        dirs.push(self.autosave_cfg.backup_dir.clone());
        if let Some(fb) = self.fallback_recovery_dir.clone() {
            dirs.push(fb);
        }
        if let Some(parent) = self.current_path.as_deref().and_then(Path::parent) {
            dirs.push(parent.to_path_buf());
        }
        if let Some(parent) = self
            .second_sub
            .as_ref()
            .and_then(|s| s.path.as_deref())
            .and_then(Path::parent)
        {
            dirs.push(parent.to_path_buf());
        }
        if let Some(parent) = self.settings_path.as_deref().and_then(Path::parent) {
            dirs.push(parent.to_path_buf());
        }
        let report = autosave::cleanup_stale_temp_files_in_dirs_report(&dirs);
        for warning in report.warnings {
            self.push_log_line(format!("WARN {warning}"));
        }
        report.removed
    }

    /// Checks whether the previous session left a stale crash sentinel and marks this session live.
    ///
    /// Captures the pre-start unclean flag (`H02-01`) via [`recovery::SessionSentinel::begin_session`]
    /// so `check_crash_recovery` still detects named/crash-dump snapshots after the live sentinel
    /// is written.
    pub fn begin_session_sentinel(&mut self) -> bool {
        let _ = self.cleanup_stale_temp_files_startup();
        let sentinel = recovery::SessionSentinel::new(&self.autosave_cfg.autosave_dir);
        match sentinel.begin_session() {
            Ok(unclean) => {
                self.previous_session_unclean = Some(unclean);
                unclean
            }
            Err(err) => {
                let err_s = self.localized_recovery_error(&self.autosave_cfg.autosave_dir, &err);
                let msg = self.fmt_msg(
                    "err-session-sentinel-startup",
                    &[("error", &err_s)],
                    &format!("Session sentinel startup failed: {err_s}"),
                );
                self.notify_error(msg);
                let unclean = sentinel.was_unclean_shutdown();
                self.previous_session_unclean = Some(unclean);
                unclean
            }
        }
    }

    /// Marks clean shutdown on the session sentinel and removes clean untitled autosave
    /// markers belonging ONLY to this process (`H02-03`) so sibling windows stay protected and
    /// next startup never shows false-positive crash recovery.
    pub fn mark_clean_shutdown(&mut self) {
        if let Err(err) = cleanup_untitled_for_editor(
            &self.autosave_cfg.autosave_dir,
            std::process::id(),
            self.session_lock.as_ref(),
            self.second_sub_session_lock.as_ref(),
        ) {
            self.push_log_line(format!("ERROR untitled marker cleanup: {err}"));
        }
        let sentinel = recovery::SessionSentinel::new(&self.autosave_cfg.autosave_dir);
        if let Err(err) = sentinel.mark_clean_shutdown() {
            self.push_log_line(format!("ERROR session sentinel shutdown: {err}"));
        }
    }

    pub(crate) fn sync_recovery_dialog_list(&mut self) {
        self.shell.dialogs.recovery_files = self
            .recovery_candidates
            .iter()
            .map(|c| c.path.display().to_string())
            .collect();
        self.shell.dialogs.recovery_protected_count = 0;
        if self.recovery_candidates.is_empty() {
            self.shell.dialogs.recovery_selected_idx = 0;
        } else if self.shell.dialogs.recovery_selected_idx >= self.recovery_candidates.len() {
            self.shell.dialogs.recovery_selected_idx = self.recovery_candidates.len() - 1;
        }
        if !self.recovery_candidates.is_empty() {
            let mut primary_locks =
                autosave::RecoveryLockIndex::scan(&self.autosave_cfg.autosave_dir).ok();
            let mut fallback_locks = self
                .fallback_recovery_dir
                .as_deref()
                .filter(|fb| {
                    self.recovery_candidates
                        .iter()
                        .any(|cand| cand.path.parent() == Some(*fb))
                })
                .and_then(|fb| autosave::RecoveryLockIndex::scan(fb).ok());
            let count = self
                .recovery_candidates
                .iter()
                .filter(|cand| {
                    let is_fb = self
                        .fallback_recovery_dir
                        .as_deref()
                        .is_some_and(|fb| cand.path.parent() == Some(fb));
                    let owner = match (primary_locks.as_mut(), is_fb) {
                        (Some(pri), false) => self.recovery_candidate_owner(cand, pri),
                        (Some(pri), true) => {
                            let o = self.recovery_candidate_owner(cand, pri);
                            if o == autosave::SnapshotOwner::Unclaimed
                                && let Some(fb) = fallback_locks.as_mut()
                            {
                                self.recovery_candidate_owner(cand, fb)
                            } else {
                                o
                            }
                        }
                        (None, true) => fallback_locks
                            .as_mut()
                            .map_or(autosave::SnapshotOwner::Unknown, |fb| {
                                self.recovery_candidate_owner(cand, fb)
                            }),
                        (None, false) => autosave::SnapshotOwner::Unknown,
                    };
                    !owner.may_discard()
                })
                .count();
            self.shell.dialogs.recovery_protected_count = count;
        }
    }

    fn recovery_candidate_owner(
        &self,
        cand: &RecoveryCandidate,
        locks: &mut autosave::RecoveryLockIndex,
    ) -> autosave::SnapshotOwner {
        let Some(name) = cand.path.file_name().and_then(|n| n.to_str()) else {
            return autosave::SnapshotOwner::NotSnapshot;
        };
        let own = if autosave::is_second_sub_autosave_filename(name) {
            self.second_sub_session_lock.as_ref()
        } else {
            self.session_lock.as_ref()
        };
        locks.snapshot_owner(name, own)
    }

    pub(crate) fn append_unique_recovery_candidates(&mut self, cands: Vec<RecoveryCandidate>) {
        let mut added = false;
        for cand in cands {
            if !self
                .recovery_candidates
                .iter()
                .any(|existing| existing.path == cand.path)
            {
                self.recovery_candidates.push(cand);
                added = true;
            }
        }
        if added {
            self.sync_recovery_dialog_list();
            if !self.recovery_candidates.is_empty() {
                self.shell.dialogs.open = Some(ActiveDialog::CrashRecovery);
            }
        }
    }

    /// Scans `autosave_dir` for crash-recovery snapshots (both `.AUTOSAVE.` and
    /// `*-CRASH-RECOVERY.ass` panic dumps, `H02-01`) and opens the Crash Recovery dialog if
    /// any are found.
    pub fn check_crash_recovery(&mut self) -> usize {
        self.check_crash_recovery_with_display(RecoveryErrorDisplay::Normal)
    }

    fn recovery_scan_failed_msg(&self, err: &impl std::fmt::Display) -> String {
        let err_s = err.to_string();
        self.fmt_msg(
            "err-recovery-scan-failed",
            &[("error", &err_s)],
            &format!("Crash recovery scan failed: {err_s}"),
        )
    }

    fn collect_own_second_recoveries(
        &mut self,
        locks: &mut autosave::RecoveryLockIndex,
        display: RecoveryErrorDisplay,
        buckets: &mut RecoveryBuckets,
    ) {
        match second_sub_bridge::discover_second_sub_recoveries_with(self, locks) {
            Ok(cands) => {
                for cand in cands {
                    if buckets.seen.insert(cand.path.clone()) {
                        buckets.second.push(cand);
                    }
                }
            }
            Err(err) => {
                let err_s = err.to_string();
                let msg = self.fmt_msg(
                    "err-second-recovery-scan-failed",
                    &[("error", &err_s)],
                    &format!("Second subtitle crash recovery scan failed: {err_s}"),
                );
                self.report_recovery_failure(display, msg);
            }
        }
    }

    fn check_crash_recovery_with_display(&mut self, display: RecoveryErrorDisplay) -> usize {
        let stem = Path::new(&self.shell.script_name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&self.shell.script_name)
            .to_owned();
        self.recovery_candidates.clear();
        let primary = self.autosave_cfg.autosave_dir.clone();
        let fallback = self.fallback_recovery_dir.clone();
        let mut scan_dirs: Vec<&Path> = Vec::with_capacity(2);
        scan_dirs.push(primary.as_path());
        if let Some(ref fb) = fallback {
            scan_dirs.push(fb.as_path());
        }
        let scan = match recovery::scan_recovery_dirs_single_pass_for_sessions(
            scan_dirs,
            self.session_lock.as_ref(),
            self.second_sub_session_lock.as_ref(),
        ) {
            Ok(scan) => scan,
            Err(err) => {
                self.sync_recovery_dialog_list();
                let msg = self.recovery_scan_failed_msg(&err);
                self.report_recovery_failure(display, msg);
                return 0;
            }
        };
        for warning in &scan.warnings {
            self.push_log_line(format!("WARN {warning}"));
        }

        let mut primary_locks = match autosave::RecoveryLockIndex::scan(&primary) {
            Ok(index) => Some(index),
            Err(err) => {
                let msg = self.recovery_scan_failed_msg(&err);
                if scan.entries.is_empty() {
                    self.sync_recovery_dialog_list();
                    self.report_recovery_failure(display, msg);
                    return 0;
                }
                self.push_log_line(format!("WARN {msg}"));
                None
            }
        };
        let mut buckets = RecoveryBuckets::default();
        if let Some(ref mut locks) = primary_locks {
            for warning in locks.warnings() {
                self.push_log_line(format!("WARN {warning}"));
            }
            if self.session_lock.is_some() {
                self.collect_own_main_recoveries(&primary, &stem, locks, display, &mut buckets);
            }
            if self.second_sub_session_lock.is_some() {
                self.collect_own_second_recoveries(locks, display, &mut buckets);
            }
        }

        let sentinel = recovery::SessionSentinel::new(&primary);
        let unclean_session = self
            .previous_session_unclean
            .unwrap_or_else(|| scan.unclean_session_detected || sentinel.was_unclean_shutdown());
        self.classify_single_pass_entries(
            &stem,
            scan.entries,
            unclean_session,
            primary_locks.as_mut(),
            &mut buckets,
        );

        self.recovery_candidates.extend(buckets.main);
        self.recovery_candidates.extend(buckets.second);
        self.recovery_candidates.extend(buckets.orphan);
        self.sync_recovery_dialog_list();
        self.shell.dialogs.recovery_status = None;
        if !self.recovery_candidates.is_empty() {
            self.shell.dialogs.open = Some(ActiveDialog::CrashRecovery);
        }
        self.recovery_candidates.len()
    }

    fn collect_own_main_recoveries(
        &mut self,
        primary: &Path,
        stem: &str,
        locks: &mut autosave::RecoveryLockIndex,
        display: RecoveryErrorDisplay,
        buckets: &mut RecoveryBuckets,
    ) {
        match discover_recoveries(primary, stem, self.current_path.as_deref()) {
            Ok(mut report) => {
                report
                    .candidates
                    .retain(|cand| locks.may_offer(cand, self.session_lock.as_ref()));
                for warning in report.warnings {
                    self.push_log_line(format!("WARN {warning}"));
                }
                for cand in report.candidates {
                    if buckets.seen.insert(cand.path.clone()) {
                        buckets.main.push(cand);
                    }
                }
            }
            Err(err) => {
                let err_s = err.to_string();
                let msg = self.fmt_msg(
                    "err-recovery-scan-failed",
                    &[("error", &err_s)],
                    &format!("Crash recovery scan failed: {err_s}"),
                );
                self.report_recovery_failure(display, msg);
            }
        }
    }

    fn classify_single_pass_entries(
        &self,
        stem: &str,
        entries: Vec<recovery::RecoverableEntry>,
        unclean_session: bool,
        mut primary_locks: Option<&mut autosave::RecoveryLockIndex>,
        buckets: &mut RecoveryBuckets,
    ) {
        let main_legacy_stem = autosave::namespaced_doc_stem(None, stem);
        let main_ns_stem = self
            .current_path
            .as_deref()
            .map(|p| autosave::namespaced_doc_stem(Some(p), stem));
        let main_saved_mtime = self
            .current_path
            .as_deref()
            .and_then(|p| fs::metadata(p).and_then(|m| m.modified()).ok());
        let sec_path = self.second_sub.as_ref().and_then(|s| s.path.as_deref());
        let sec_ns_stem = autosave::namespaced_second_sub_stem(sec_path, "second_sub");
        let sec_legacy_stem = sec_path
            .and_then(|p| p.file_stem())
            .and_then(|s| s.to_str())
            .map(|s| autosave::namespaced_second_sub_stem(None, s));
        let sec_saved_mtime =
            sec_path.and_then(|p| fs::metadata(p).and_then(|m| m.modified()).ok());
        let mut fallback_locks = primary_locks
            .is_none()
            .then(|| {
                self.fallback_recovery_dir
                    .as_deref()
                    .and_then(|fb| autosave::RecoveryLockIndex::scan(fb).ok())
            })
            .flatten();

        for entry in entries {
            let path = entry.autosave_path;
            let modified = entry.modified;
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            let is_sec = is_second_sub_autosave_filename(name);
            let own = if is_sec {
                self.second_sub_session_lock.as_ref()
            } else {
                self.session_lock.as_ref()
            };
            let allowed_by_lock = if let Some(locks) = primary_locks.as_deref_mut() {
                locks.may_offer_name(name, own)
            } else if let Some(fb_locks) = fallback_locks.as_mut() {
                fb_locks.may_offer_name(name, own)
            } else {
                true
            };
            if !allowed_by_lock {
                continue;
            }
            let Some((raw, base, _, _)) = autosave::parse_autosave_or_recovery_parts(name) else {
                continue;
            };
            let matches_main = !is_sec
                && (raw == main_legacy_stem
                    || base == main_legacy_stem
                    || main_ns_stem
                        .as_deref()
                        .is_some_and(|ns| raw == ns || base == ns));
            if matches_main {
                if !buckets.seen.insert(path.clone()) {
                    continue;
                }
                let newer = main_saved_mtime.is_none_or(|sm| modified > sm);
                let owner_uncertain = primary_locks.as_deref_mut().is_some_and(|locks| {
                    matches!(
                        locks.snapshot_owner(name, self.session_lock.as_ref()),
                        autosave::SnapshotOwner::Stale | autosave::SnapshotOwner::Unknown
                    )
                });
                if newer || owner_uncertain {
                    buckets.main.push(RecoveryCandidate { path, modified });
                }
                continue;
            }
            let matches_second = self.second_sub.is_some()
                && is_sec
                && (raw == sec_ns_stem || sec_legacy_stem.as_deref().is_some_and(|ls| raw == ls));
            if matches_second {
                if !buckets.seen.insert(path.clone()) {
                    continue;
                }
                let newer = sec_saved_mtime.is_none_or(|sm| modified > sm);
                if newer {
                    buckets.second.push(RecoveryCandidate { path, modified });
                }
                continue;
            }
            let orphan_ok = if let Some(locks) = primary_locks.as_deref_mut() {
                orphan_recovery_snapshot_is_eligible(name, unclean_session, locks)
            } else if let Some(fb_locks) = fallback_locks.as_mut() {
                orphan_recovery_snapshot_is_eligible(name, unclean_session, fb_locks)
            } else {
                unclean_session || autosave::is_crash_recovery_filename(name)
            };
            if orphan_ok && buckets.seen.insert(path.clone()) {
                buckets.orphan.push(RecoveryCandidate { path, modified });
            }
        }
    }

    fn infer_recovery_origin_dir(&self, snap_path: &Path, is_second: bool) -> Option<PathBuf> {
        let snap_name = snap_path.file_name().and_then(|s| s.to_str())?;
        let (raw, _, _, _) = autosave::parse_autosave_or_recovery_parts(snap_name)?;
        let matches_doc = |doc_path: &Path| -> bool {
            let fallback = doc_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("subtitle");
            let stem = if is_second {
                autosave::namespaced_second_sub_stem(Some(doc_path), fallback)
            } else {
                autosave::namespaced_doc_stem(Some(doc_path), fallback)
            };
            raw == stem
        };
        let active = if is_second {
            self.second_sub.as_ref().and_then(|s| s.path.as_deref())
        } else {
            self.current_path.as_deref()
        };
        if let Some(p) = active
            && matches_doc(p)
            && let Some(parent) = p.parent()
        {
            return Some(parent.to_path_buf());
        }
        for p in &self.shell.file_menu.recent_files {
            if matches_doc(p)
                && let Some(parent) = p.parent()
            {
                return Some(parent.to_path_buf());
            }
        }
        for raw_path in self
            .shell
            .settings
            .ui_state
            .recent_video_for_sub_mru
            .iter()
            .rev()
            .chain(
                self.shell
                    .settings
                    .ui_state
                    .recent_line_filter_for_sub_mru
                    .iter()
                    .rev(),
            )
            .chain(
                self.shell
                    .settings
                    .ui_state
                    .second_sub_per_file_mru
                    .iter()
                    .rev(),
            )
        {
            let p = Path::new(raw_path);
            if matches_doc(p)
                && let Some(parent) = p.parent()
            {
                return Some(parent.to_path_buf());
            }
        }
        None
    }

    /// Recovers raw `.ass` bytes into memory as an untitled dirty document (`current_path = None`,
    /// session lock released, and never recorded into `recent_files`).
    pub(crate) fn recover_from_path_bytes(&mut self, path: &Path, bytes: &[u8], is_second: bool) {
        let origin_dir = self.infer_recovery_origin_dir(path, is_second);
        if is_second {
            self.rollback_active_editbox_dialogs();
        } else {
            self.shell
                .editbox
                .rollback_color_dialog_on(&mut self.shell.doc);
            self.shell
                .editbox
                .rollback_font_dialog_on(&mut self.shell.doc);
        }
        let parsed = ass_core::parse_ass_bytes(bytes).0.value;
        if is_second {
            let was_video_second = second_sub_bridge::video_target_is_second(self);
            self.cancel_pending_second_autosaves();
            self.second_sub_session_lock = None;
            self.second_sub_lock_had_stale = false;
            self.second_sub_recovery_origin_dir = origin_dir;
            let mut ctrl = second_sub::SecondSubController::from_script_classified(
                parsed,
                None,
                second_sub::SecondSubFormat::Ass,
            );
            ctrl.set_mode(second_sub::SecondSubMode::Editable);
            if !self.shell.second_sub_ui.editable {
                self.second_sub_editable_by_recovery = true;
            }
            self.shell.second_sub_ui.editable = true;
            ctrl.doc.mark_recovered_dirty();
            self.shell
                .grid
                .ensure_line_class_fresh(self.shell.doc.script());
            ctrl.sync_main_classes_from(self.shell.grid.model.line_class_index());
            ctrl.set_active_line_filter(self.shell.grid.model.line_filter());
            self.shell.apply_undo_budget_to(&mut ctrl.doc);
            self.second_sub = Some(ctrl);
            self.second_sub_untitled_seq = self.second_sub_untitled_seq.saturating_add(1);
            self.second_sub_last_autosave_ns = 0;
            self.second_sub_close_prompt_open = false;
            self.pending_second_sub_action = None;
            self.second_sub_range_sync_key = None;
            self.invalidate_audio_inactive_cache();
            self.shell.second_sub_ui.panel_state.cache.clear();
            self.shell.second_sub_ui.open = true;
            self.shell.style_manager.target_second_sub = false;
            self.shell.style_manager.second_sub_available = true;
            self.shell.video.second_sub_switch_visible = true;
            self.shell.audio.second_sub_range_ms = None;
            self.shell.editbox.set_target_doc_slot(0);
            self.shell.editbox.invalidate_cache();
            second_sub_bridge::update_second_sub_dirty_menu_flags(self);
            if was_video_second || second_sub_bridge::video_target_is_second(self) {
                self.transport.invalidate();
            }
        } else {
            let mut doc = DocumentController::new(parsed);
            doc.mark_recovered_dirty();
            // A Main recovery does not replace its companion. Cancel the outgoing Main
            // before dropping the path/lock used to identify its pending autosave.
            self.cancel_pending_main_autosaves();
            self.shell.last_autosave_ns = 0;
            self.shell.install_doc(doc);
            self.current_path = None;
            self.recovery_origin_dir = origin_dir;
            self.deferred_revert_preserve_second = false;
            self.untitled_seq = self.untitled_seq.saturating_add(1);
            self.clear_pending_project_video();
            if self.shell.script_name.is_empty()
                || path.file_name().and_then(|s| s.to_str()).is_some_and(|n| {
                    is_autosave_filename(n) || recovery::is_crash_recovery_dump_filename(n)
                })
            {
                let default_name = self
                    .shell
                    .catalog
                    .get("recovery-default-filename")
                    .unwrap_or("Recovered.ass");
                default_name.clone_into(&mut self.shell.script_name);
            }
            self.transport.invalidate();
            self.visual_drag.invalidate();
            self.shell.video.overlay.pending_events.clear();
            self.spell_sync.reset_keys();
            self.close_confirmed = false;
            self.stage1_tracker.reset_lines();
            self.pending_reconcile = None;
            self.pending_post_open = None;
            self.release_session_lock();
            // The focused Second edit box still owns its in-progress fields.
            let refresh_editbox = !second_sub_bridge::edit_target_is_second(self);
            self.sync_ui_from_doc_refreshing_editbox(refresh_editbox);
        }
    }

    /// Validate a queued or manually constructed candidate again at the file-open boundary.
    fn require_recovery_snapshot(&self, path: &Path) -> Result<(), AppError> {
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(autosave::is_autosave_or_crash_recovery_filename)
        {
            return Ok(());
        }
        Err(AppError::Autosave(self.fmt_msg(
            "err-recovery-invalid-snapshot",
            &[],
            "This file is not a recognized autosave or crash-recovery snapshot. Use Open Subtitles to open a regular subtitle file.",
        )))
    }

    /// Opens the crash-recovery candidate at `index` directly into memory (`D-04`) so the
    /// temporary autosave path never replaces the user's real `current_path` and recovery starts
    /// marked dirty for explicit Save / Save As.
    pub fn recover_candidate(&mut self, index: usize) -> Result<(), AppError> {
        let path = self
            .recovery_candidates
            .get(index)
            .map(|c| c.path.clone())
            .ok_or_else(|| {
                AppError::Autosave(
                    self.shell
                        .catalog
                        .get("err-recovery-invalid-index")
                        .unwrap_or("Invalid recovery candidate index.")
                        .to_owned(),
                )
            })?;
        self.require_recovery_snapshot(&path)?;
        let is_second = path
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(is_second_sub_autosave_filename);
        let editing_second = second_sub_bridge::edit_target_is_second(self);
        let pending_time = self.shell.editbox.has_pending_time_edit();
        let would_clobber = if is_second {
            self.second_sub
                .as_ref()
                .is_some_and(second_sub_bridge::second_sub_has_unsaved_changes)
                || (editing_second && pending_time)
        } else {
            self.shell.doc.is_dirty()
                || (!editing_second && pending_time)
                || self
                    .shell
                    .karaoke
                    .as_ref()
                    .is_some_and(ui_audio::KaraokeTimingController::is_dirty)
        };
        if would_clobber {
            let msg = self
                .shell
                .catalog
                .get("err-recover-would-overwrite-dirty")
                .unwrap_or("Please save or discard current unsaved edits before recovering another document; the snapshot remains preserved.")
                .to_owned();
            self.shell.dialogs.recovery_status = Some(msg.clone());
            return Err(AppError::Autosave(msg));
        }
        let lock_dir = path.parent().unwrap_or(&self.autosave_cfg.autosave_dir);
        let mut locks = autosave::RecoveryLockIndex::scan(lock_dir)
            .map_err(|e| self.wrapped_autosave_failure(&e))?;
        if !self
            .recovery_candidate_owner(&self.recovery_candidates[index], &mut locks)
            .may_recover()
        {
            let msg = self.fmt_msg(
                "status-recovery-now-live",
                &[],
                "This snapshot is in use by another window and was kept on disk.",
            );
            self.shell.dialogs.recovery_status = Some(msg.clone());
            return Err(AppError::Autosave(msg));
        }
        let bytes = fs::read(&path)?;
        self.recover_from_path_bytes(&path, &bytes, is_second);
        self.recovery_candidates.remove(index);
        self.sync_recovery_dialog_list();
        self.shell.dialogs.recovery_status = None;
        self.shell.dialogs.open = if self.recovery_candidates.is_empty() {
            None
        } else {
            Some(ActiveDialog::CrashRecovery)
        };
        Ok(())
    }

    /// Returns `true` when any background WAV audio clip export is currently running (`#35`).
    #[must_use]
    pub const fn is_wav_export_in_progress(&self) -> bool {
        self.transport.wav_export_job.is_some()
    }

    /// Returns `true` when any modal prompt or dialog window is currently active.
    #[must_use]
    pub fn has_open_modal_dialog(&self) -> bool {
        self.notice.is_some()
            || self.first_run_import.prompt_open
            || self.has_link_prompt()
            || self.second_sub_close_prompt_open
            || self.close_prompt_open
            || self.shell.dialogs.open.is_some()
            || self.shell.dialogs.open_help.is_some()
            || self.shell.file_menu.modal.is_some()
            || self.shell.command_palette_open
            || self.shell.auto_running_macro.is_some()
    }

    /// Alias of [`Self::has_open_modal_dialog`] exposing unified modal-open state to native
    /// windowing layers (e.g. disabling main caption buttons while an egui modal is active).
    #[inline]
    #[must_use]
    pub fn has_any_modal_open(&self) -> bool {
        self.has_open_modal_dialog()
    }

    /// `true` when at least one modal is open and every open modal is one a close request
    /// dismisses on its own (Preferences, whose draft is discarded like Cancel; a read-only Help
    /// page; the command palette). The host keeps the window close button live in that case.
    #[must_use]
    pub fn close_request_dismisses_modals(&self) -> bool {
        let dialog_ok = matches!(
            self.shell.dialogs.open,
            None | Some(ActiveDialog::Preferences)
        );
        let any_dismissible = self.shell.dialogs.open.is_some()
            || self.shell.dialogs.open_help.is_some()
            || self.shell.command_palette_open;
        dialog_ok
            && any_dismissible
            && self.notice.is_none()
            && !self.first_run_import.prompt_open
            && !self.has_link_prompt()
            && !self.second_sub_close_prompt_open
            && !self.close_prompt_open
            && self.shell.file_menu.modal.is_none()
            && self.shell.auto_running_macro.is_none()
    }

    /// Dismisses the modals [`Self::close_request_dismisses_modals`] allows: the Preferences
    /// draft is discarded exactly like Cancel (applied settings and hotkeys stay in force).
    fn dismiss_modals_for_close(&mut self) {
        self.shell.dialogs.open_help = None;
        self.shell.command_palette_open = false;
        self.shell.discard_unapplied_preferences();
    }

    /// Reports a close request refused because a modal dialog holds user input (status bar + log)
    /// and arms [`Self::take_close_blocked_feedback`] for the host's native feedback.
    /// The status text is localized through the catalog and kept as a template, so a later
    /// EN <-> VI switch translates it, and it is cleared once no modal blocks the close (W22).
    fn signal_close_blocked_by_modal(&mut self) {
        self.close_blocked_feedback = true;
        self.close_blocked_status = true;
        self.shell.set_status_localized(
            CLOSE_BLOCKED_STATUS_KEY,
            &[],
            "Close the open dialog first, then close the app.",
        );
        let msg = self.shell.status_message.clone();
        self.notify_log_only(msg);
    }

    /// Clears the close-refused status once no modal dialog is open any more (one bool test per
    /// frame while nothing was refused). Returns `true` when the status bar was updated.
    #[inline]
    fn clear_close_blocked_status_when_free(&mut self) -> bool {
        if self.close_blocked_status && !self.has_open_modal_dialog() {
            self.close_blocked_status = false;
            return self.shell.clear_status_localized(CLOSE_BLOCKED_STATUS_KEY);
        }
        false
    }

    /// Returns and clears the "close refused by an open modal" flag (one bool swap per frame).
    #[inline]
    pub const fn take_close_blocked_feedback(&mut self) -> bool {
        std::mem::replace(&mut self.close_blocked_feedback, false)
    }

    /// Handles a window close request:
    /// - With Auto Save on and a file path: saves dirty subtitle(s) directly, except that a
    ///   secondary `WebVTT` overwrite always requires explicit confirmation.
    /// - With Auto Save on and an untitled dirty file: opens Save As (cancel aborts close).
    /// - With Auto Save off: opens the Save / Discard / Cancel prompt covering both main and
    ///   second subtitles so unsaved edits are never silently discarded.
    ///
    /// Open modals (`[UPGRADE]` W20; Aegisub 3.5.1 just refuses while its modal Preferences is up):
    /// - Preferences, a Help page and the command palette hold no user data beyond an unapplied
    ///   Preferences draft, so a close request dismisses them (the draft exactly like Cancel, the
    ///   applied settings stay) and the normal flow above continues.
    /// - Any other modal (prompts, notices, editing dialogs, running macro) may hold input or be
    ///   mid-operation: the app stays open and the refusal is reported in the status bar plus
    ///   native feedback, never silently ignored.
    pub fn request_close(&mut self) -> bool {
        if !self.close_confirmed && self.has_open_modal_dialog() {
            if !self.close_request_dismisses_modals() {
                self.signal_close_blocked_by_modal();
                return false;
            }
            self.dismiss_modals_for_close();
        }
        self.commit_pending_editbox_time_if_needed();
        let karaoke_dirty = self
            .shell
            .karaoke
            .as_ref()
            .is_some_and(ui_audio::KaraokeTimingController::is_dirty);
        let main_dirty = self.shell.doc.is_dirty() || karaoke_dirty;
        let second_dirty = self
            .second_sub
            .as_ref()
            .is_some_and(second_sub_bridge::second_sub_has_unsaved_changes);
        second_sub_bridge::update_second_sub_dirty_menu_flags(self);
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
                && self.current_path.is_some()
                && let Err(e) = self.save()
            {
                if matches!(e, AppError::UnmappableEncoding { .. }) {
                    self.pending_lossy_continuation = Some(LossySaveContinuation::CloseWindow);
                } else if self.notice.is_none() {
                    let err_s = e.to_string();
                    let msg = self.fmt_msg(
                        "err-save-autosave-close-failed",
                        &[("error", &err_s)],
                        &format!("Auto-save on close failed: {err_s}"),
                    );
                    self.notify_error(msg);
                }
                return false;
            }
            if second_dirty {
                match self.save_second_subtitle_or_save_as() {
                    Ok(true) => {}
                    Ok(false) => {
                        if self.shell.file_menu.modal.is_some() {
                            self.pending_non_ass_continuation =
                                Some(LossySaveContinuation::CloseWindow);
                        }
                        return false;
                    }
                    Err(e) => {
                        if matches!(e, AppError::UnmappableEncoding { .. }) {
                            self.pending_lossy_continuation =
                                Some(LossySaveContinuation::CloseWindow);
                        } else if self.notice.is_none() {
                            let err_s = e.to_string();
                            let msg = self.fmt_msg(
                                "err-save-second-autosave-close-failed",
                                &[("error", &err_s)],
                                &format!("Auto-save second subtitle failed: {err_s}"),
                            );
                            self.notify_error(msg);
                        }
                        return false;
                    }
                }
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

    /// Returns `true` if either the main script or an editable second subtitle has unsaved changes
    /// (including uncommitted `EditBox` timing edits or `KaraokeTimingController` syllable splits,
    /// B02 + W18-UI-11 / Opus #2).
    #[inline]
    #[must_use]
    pub fn has_unsaved_changes(&self) -> bool {
        self.shell.doc.is_dirty()
            || self.shell.has_unsaved_draft()
            || self
                .second_sub
                .as_ref()
                .is_some_and(second_sub_bridge::second_sub_has_unsaved_changes)
    }

    fn notify_open_failed(&mut self, err: &AppError) {
        let err_s = err.user_message();
        let msg = self.fmt_msg(
            "err-open-failed",
            &[("error", &err_s)],
            &format!("Open failed: {err_s}"),
        );
        self.notify_error(msg);
    }

    /// Opens a dropped batch in the command-line order: media, subtitles, keyframes/timecodes.
    pub(crate) fn open_drop_batch(&mut self, batch: DropBatch, ctx: &egui::Context) {
        for p in batch.media.into_iter().chain(batch.subs).chain(batch.aux) {
            if let Err(err) = self.open_any(&p, ctx) {
                self.notify_open_failed(&err);
            }
        }
    }

    /// Handles files dropped on the window. With unsaved changes and a subtitle in the drop, the
    /// prompt comes first and dropped media and sidecars wait for the answer.
    fn handle_dropped_files(&mut self, dropped: Vec<PathBuf>, ctx: &egui::Context) {
        let mut valid_dropped = Vec::with_capacity(dropped.len());
        for path in dropped {
            if fs::metadata(&path).is_ok_and(|m| m.is_dir()) {
                let msg = self
                    .shell
                    .catalog
                    .get("err-open-directory-as-subtitle")
                    .unwrap_or("Selected path is a folder, not a subtitle file.")
                    .to_owned();
                self.notify_error(msg);
                continue;
            }
            valid_dropped.push(path);
        }
        if valid_dropped.is_empty() {
            return;
        }
        let mut batch = DropBatch::from_paths(valid_dropped);
        self.pending_drop_batch = None;
        if self.has_unsaved_changes() && !batch.subs.is_empty() {
            let mut valid_subs = Vec::with_capacity(batch.subs.len());
            for sub_path in batch.subs.drain(..) {
                match file_menu::validate_dropped_subtitle_candidate(self, &sub_path) {
                    Ok(()) => valid_subs.push(sub_path),
                    Err(err) => self.notify_open_failed(&err),
                }
            }
            batch.subs = valid_subs;
        }
        let Some(first_sub) = batch.subs.first().cloned() else {
            if !batch.media.is_empty() || !batch.aux.is_empty() {
                self.open_drop_batch(batch, ctx);
            }
            return;
        };
        if !self.has_unsaved_changes() {
            self.open_drop_batch(batch, ctx);
            return;
        }
        second_sub_bridge::update_second_sub_dirty_menu_flags(self);
        self.shell.file_menu.pending_unsaved_action = Some(
            ui_shell::file_menu_state::UnsavedPendingAction::OpenRecent(first_sub),
        );
        self.shell.dialogs.open = Some(ActiveDialog::UnsavedChangesPrompt);
        self.pending_drop_batch = Some(batch);
    }

    /// Forgets continuations whose dialog the user cancelled, so a later save or open never
    /// triggers them.
    fn clear_cancelled_continuations(&mut self) {
        let menu = &mut self.shell.file_menu;
        let no_file_confirmation = menu.modal.is_none()
            && menu.confirmed_microdvd.is_none()
            && menu.confirmed_non_ass_save.is_none()
            && menu.confirmed_second_vtt.is_none();
        if no_file_confirmation {
            if self.pending_non_ass_continuation.take().is_some() {
                menu.pending_unsaved_action = None;
            }
            if self.shell.dialogs.open != Some(ActiveDialog::LossyEncodingPrompt) {
                self.pending_save_destination = None;
            }
        }
        if self.pending_drop_batch.is_some()
            && menu.pending_unsaved_action.is_none()
            && menu.pending_recent_open.is_none()
        {
            self.pending_drop_batch = None;
        }
        mkv_host::clear_cancelled_video_replacement(self);
    }

    /// Crash-recovery snapshots `(main, second)` for the panic path. If including unsaved drafts
    /// panics, falls back to the plain document snapshots.
    #[must_use]
    pub fn crash_recovery_snapshots(
        &self,
    ) -> (Option<ass_core::ScriptFile>, Option<ass_core::ScriptFile>) {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.crash_recovery_snapshots_with_drafts()
        }))
        .unwrap_or_else(|_| {
            let doc = &self.shell.doc;
            let main = doc
                .has_recoverable_unsaved_changes()
                .then(|| doc.snapshot_script_for_recovery());
            let second = self
                .second_sub
                .as_ref()
                .filter(|sec| {
                    second_sub_bridge::second_sub_has_recoverable_changes(sec)
                        || sec.doc.recovery_amended_text_line().is_some()
                })
                .map(|sec| sec.doc.snapshot_script_for_recovery());
            (main, second)
        })
    }

    /// Builds crash-recovery snapshots `(main, second)` including any uncommitted `EditBox` text
    /// amend, pending timing field edit, and dirty karaoke syllable edits. This neither mutates
    /// the live editor nor captures temporary color previews.
    fn crash_recovery_snapshots_with_drafts(
        &self,
    ) -> (Option<ass_core::ScriptFile>, Option<ass_core::ScriptFile>) {
        let snapshot = |doc: &DocumentController, draft: Option<RecoveryDraft>| {
            let snap = doc.snapshot_script_for_recovery();
            if let Some(draft) = draft {
                draft.apply(snap)
            } else {
                snap
            }
        };
        let main = &self.shell.doc;
        let main_draft = self.capture_recovery_draft(false);
        let main_snap = (main.has_recoverable_unsaved_changes() || main_draft.is_some())
            .then(|| snapshot(main, main_draft));

        let second_snap = self.second_sub.as_ref().and_then(|sec| {
            let draft = self.capture_recovery_draft(true);
            (second_sub_bridge::second_sub_has_recoverable_changes(sec)
                || sec.doc.recovery_amended_text_line().is_some()
                || draft.is_some())
            .then(|| snapshot(&sec.doc, draft))
        });

        (main_snap, second_snap)
    }

    /// Commits any pending uncommitted `EditBox` timing edit (`Start`/`End`/`Duration`) to the
    /// currently targeted document (Second Sub when Mode B + `EditTarget::Second`, else Main)
    /// and synchronizes Grid, Audio, and Stage-1 provenance (`B02`).
    pub(crate) fn commit_pending_editbox_time_if_needed(&mut self) -> bool {
        if !self.shell.editbox.has_pending_time_edit() {
            return false;
        }
        // Same source as every other frame/time conversion: loaded external timecodes first, then
        // the video's own (field borrows stay disjoint from `editbox` / the documents).
        let tc = self.shell.loaded_timecodes.as_ref().or_else(|| {
            self.shell
                .playback
                .as_ref()
                .map(playback::PlaybackController::timecodes)
        });
        if second_sub_bridge::edit_target_is_second(self)
            && let Some(ref mut sec) = self.second_sub
        {
            let committed = self
                .shell
                .editbox
                .commit_pending_time_field(&mut sec.doc, tc);
            let _ = self.shell.editbox.last_committed_time_edit.take();
            if committed {
                sec.sync_index();
                self.second_sub_range_sync_key = None;
                second_sub_bridge::update_second_sub_dirty_menu_flags(self);
                if second_sub_bridge::video_target_is_second(self) {
                    self.transport.invalidate();
                }
            }
            return committed;
        }
        let committed = self
            .shell
            .editbox
            .commit_pending_time_field(&mut self.shell.doc, tc);
        if committed {
            self.shell.sync_after_editbox_timing_change();
            self.shell
                .grid
                .sync_times_from_script(self.shell.doc.script());
            let _ = self.record_editbox_time_edit();
        }
        committed
    }

    /// Aborts any active video visual-tool / tracker drag session so Undo, Redo, or external
    /// document mutations cannot later commit stale pre-undo baselines on mouse release (`B16`).
    pub(crate) fn cancel_active_visual_drag(&mut self) {
        if self.visual_drag.is_active() || self.shell.video.overlay.is_dragging() {
            self.visual_drag.cancel_active_drag();
            self.shell.video.cancel_active_drag();
        }
    }

    fn complete_pending_second_sub_action(&mut self) {
        self.second_sub_close_prompt_open = false;
        let action = self
            .pending_second_sub_action
            .take()
            .unwrap_or(second_sub_bridge::PendingSecondSubAction::Close);
        match action {
            second_sub_bridge::PendingSecondSubAction::ReferenceOnly => {
                self.set_second_subtitle_mode(second_sub::SecondSubMode::ReferenceOnly);
            }
            second_sub_bridge::PendingSecondSubAction::Close => self.force_close_second_subtitle(),
            second_sub_bridge::PendingSecondSubAction::OpenFile => {
                self.force_close_second_subtitle();
                if let Err(err) = second_sub_bridge::open_second_sub_via_picker(self) {
                    let msg = self.fmt_msg(
                        "err-open-second-sub-failed",
                        &[("error", &err.to_string())],
                        &format!("Open second subtitle failed: {err}"),
                    );
                    self.notify_error(msg);
                }
            }
            second_sub_bridge::PendingSecondSubAction::OpenFromVideo => {
                self.force_close_second_subtitle();
                if let Err(err) = second_sub_bridge::open_second_sub_from_video(self) {
                    let msg = self.fmt_msg(
                        "err-open-second-sub-mkv-failed",
                        &[("error", &err.to_string())],
                        &format!("Open second subtitle from MKV failed: {err}"),
                    );
                    self.notify_error(msg);
                }
            }
        }
    }

    /// Scans a real `.mkv` file's subtitle tracks (`mkv-subs` + `mkv-import`), populates
    /// `shell.mkv_dialog`, and opens the MKV Import dialog.
    pub fn open_mkv_subtitles(&mut self, mkv_path: &Path) -> Result<usize, AppError> {
        file_menu::reject_directory_open(self, mkv_path)?;
        let file = File::open(mkv_path)?;
        let mut reader = BufReader::new(file);
        let tracks = list_tracks_cancellable(&mut reader, None).map_err(|e| {
            let err_s = e.to_string();
            AppError::Mkv(self.fmt_msg(
                "err-mkv-scan-failed",
                &[("error", &err_s)],
                &format!("MKV scan failed: {err_s}"),
            ))
        })?;
        let mut picker = TrackPickerModel::from_tracks(&tracks);
        if let Some(first_num) = picker
            .rows()
            .iter()
            .find(|r| r.selectable)
            .map(|r| r.track_number)
        {
            let file2 = File::open(mkv_path)?;
            let _ = picker.load_preview_cancellable(BufReader::new(file2), first_num, 5, None);
        }
        let count = picker.rows().len();
        // A new picker can replace a previous import even if the document has not changed.
        mkv_host::cancel_mkv_jobs(self);
        self.mkv_picker_records_recent = false;
        self.transport.mkv_picker_from_video = false;
        self.shell.mkv_dialog = MkvImportDialogState::from_picker(picker);
        self.shell.mkv_dialog.set_grids_from_tracks(&tracks);
        self.mkv_source_path = Some(mkv_path.to_path_buf());
        self.shell.dialogs.open = Some(ActiveDialog::MkvImport);
        Ok(count)
    }

    /// Imports currently selected tracks from `self.mkv_source_path` into the active script.
    pub fn import_selected_mkv_tracks(&mut self) -> Result<usize, AppError> {
        let mkv_path = self.mkv_source_path.clone().ok_or_else(|| {
            AppError::Mkv(
                self.shell
                    .catalog
                    .get("err-mkv-no-source")
                    .unwrap_or("No MKV source path set.")
                    .to_owned(),
            )
        })?;
        let (selected, mode) =
            if let Some((pending_sel, pending_mode)) = self.shell.pending_mkv_import.take() {
                (pending_sel, pending_mode)
            } else {
                (
                    self.shell.mkv_dialog.selected_track_numbers(),
                    self.shell.mkv_dialog.multi_mode,
                )
            };
        mkv_host::validate_mkv_separate_selection(self, &selected, mode)?;
        let merge_is_edit = mkv_host::merge_selection_is_edit(&selected, mode);
        let file = File::open(&mkv_path)?;
        let (out, warnings) = match import_tracks_with_warnings_cancellable(
            BufReader::new(file),
            &selected,
            mode,
            None,
            |_, _| {},
        ) {
            Ok(pair) => pair,
            Err(err) => {
                self.shell.mkv_dialog.record_import_result_with_warnings(
                    Err(&err),
                    &[],
                    &self.shell.catalog,
                );
                return Err(AppError::Mkv(ui_mkv_import::import_error_message(
                    &err,
                    &self.shell.catalog,
                )));
            }
        };
        let record_recent = self.mkv_picker_records_recent;
        mkv_host::apply_mkv_selection_output(
            self,
            &mkv_path,
            out,
            &warnings,
            record_recent,
            merge_is_edit,
        )
    }

    /// Loads a `.wav` file via `hound` and attaches it to the audio panel.
    pub fn open_wav_audio(&mut self, wav_path: &Path) -> Result<(), AppError> {
        let mut wav = WavAudioProvider::from_path(wav_path).map_err(AppError::Audio)?;
        wav.set_spectrum_quality(self.shell.settings.audio.spectrum_quality);
        let dur = wav.duration_ms();
        let markers = TimelineMarkerIndex::new(Vec::new(), Vec::new());
        self.attach_audio_preserving_view_prefs(dur, markers);
        self.audio = Some(Box::new(wav));
        self.audio_path = Some(wav_path.to_path_buf());
        self.shell.record_recent_audio(wav_path.to_path_buf());
        self.rebuild_markers();
        self.sync_audio_selection_after_attach();
        self.reset_source_vad();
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

    fn init_style_catalog_storage_dir(&mut self) {
        let user_dir = app_user_data_dir();
        let fallback_base = user_dir
            .clone()
            .unwrap_or_else(|| std::env::temp_dir().join("hlouis-sub-edit"));
        let catalog_dir = resolve_path_token(
            &self.shell.settings.paths.styles_catalog_dir,
            user_dir.as_deref(),
            fallback_base.join("catalog"),
        );
        if self.shell.style_manager.storage_dir.as_deref() != Some(catalog_dir.as_path()) {
            if let Err(err) = fs::create_dir_all(&catalog_dir) {
                let path = catalog_dir.display().to_string();
                self.notify_error(self.fmt_msg(
                    "dlg-styles-status-init-failed",
                    &[("path", &path), ("err", &err.to_string())],
                    &format!("Failed to initialize style catalog directory '{path}': {err}"),
                ));
            }
            let second_avail = self.shell.style_manager.second_sub_available;
            let target_second = self.shell.style_manager.target_second_sub;
            let mut mgr = ui_style_manager::StyleManagerState::new_in_memory();
            mgr.storage_dir = Some(catalog_dir);
            mgr.reload_catalogs_from_disk_localized(&self.shell.catalog);
            mgr.second_sub_available = second_avail;
            mgr.target_second_sub = target_second;
            self.shell.style_manager = mgr;
        }
    }

    /// Forwards Win32 pre-captured numpad chords `(mods << 16) | key_code` (`300..=315`) into
    /// `shell.pending_numpad_chords` so both hotkeys editors and Medusa playback handle them (`#61`).
    pub fn push_packed_win32_numpad_chords(&mut self, packed_chords: &[u32]) {
        for &packed in packed_chords {
            let mods = ((packed >> 16) & 0xFF) as u8;
            let code = (packed & 0xFFFF) as u16;
            let key_name = match code {
                300 => "KP_0",
                301 => "KP_1",
                302 => "KP_2",
                303 => "KP_3",
                304 => "KP_4",
                305 => "KP_5",
                306 => "KP_6",
                307 => "KP_7",
                308 => "KP_8",
                309 => "KP_9",
                310 => "KP_Enter",
                311 => "KP_Add",
                312 => "KP_Subtract",
                313 => "KP_Multiply",
                314 => "KP_Divide",
                315 => "KP_Decimal",
                _ => continue,
            };
            if let Some(chord) = commands::KeyChord::from_parts(mods, key_name) {
                self.shell.pending_numpad_chords.push(chord);
            }
        }
    }

    /// Exports the pending problem report (`LogWindowAction::ExportProblemReport`) via
    /// `self.file_dialogs`, falling back to `self.clipboard` when unavailable or cancelled (`#124`).
    pub(crate) fn export_problem_report(&mut self) -> Result<(), AppError> {
        let Some(report) = self.shell.pending_problem_report_export.take() else {
            return Ok(());
        };
        if let Some(dest) = self
            .file_dialogs
            .as_mut()
            .and_then(|d| d.pick_save("hlouis_problem_report.txt"))
        {
            write_atomic(&dest, report.as_bytes())
                .map_err(|e| self.wrapped_autosave_failure(&e))?;
            let path_display = dest.display().to_string();
            let msg = self.fmt_msg(
                "status-exported-problem-report",
                &[("path", &path_display)],
                &format!("Exported problem report to {path_display}"),
            );
            self.notify_status(msg);
            return Ok(());
        }
        self.clipboard.clone_from(&report);
        self.shell.clipboard_preview_lines = self.clipboard.lines().count();
        self.shell.pending_copy_text = Some(report);
        self.notify_cat(
            "status-copied-problem-report",
            "Copied problem report to clipboard.",
        );
        Ok(())
    }

    fn apply_autosave_preferences(&mut self) {
        let applied = self.shell.applied_settings();
        let requested = applied.paths.autosave_dir.clone();
        let mut cfg = resolve_autosave_config(applied);
        if cfg.autosave_dir != self.autosave_cfg.autosave_dir
            && (self.previous_session_unclean.is_some()
                || self.session_lock.is_some()
                || self.second_sub_session_lock.is_some()
                || self.autosave_worker.is_some())
        {
            let old = &self.autosave_cfg.autosave_dir;
            let same_directory = fs::canonicalize(old)
                .is_ok_and(|a| fs::canonicalize(&cfg.autosave_dir).is_ok_and(|b| a == b));
            if same_directory {
                // Keep the worker and locks under the original spelling.
                cfg.autosave_dir.clone_from(old);
                self.applied_autosave_dir_preference = requested;
            } else if let Err(error) = self.claim_autosave_directory(&cfg.autosave_dir) {
                cfg.autosave_dir.clone_from(&self.autosave_cfg.autosave_dir);
                self.shell
                    .settings
                    .paths
                    .autosave_dir
                    .clone_from(&self.applied_autosave_dir_preference);
                self.shell.rebase_open_preferences_session();
                self.notify_error(self.fmt_msg(
                    "err-autosave-directory-unchanged",
                    &[("error", &error)],
                    &format!("Autosave folder unchanged: {error}"),
                ));
            } else {
                self.applied_autosave_dir_preference = requested;
            }
        } else {
            self.applied_autosave_dir_preference = requested;
        }
        self.autosave_cfg = cfg;
        self.shell.file_menu.autosave_dir = Some(self.autosave_cfg.autosave_dir.clone());
    }

    fn claim_autosave_directory(&mut self, target: &Path) -> Result<(), String> {
        if self.has_unsaved_changes()
            || self.shell.dialogue_timing.is_dirty()
            || self.capture_recovery_draft(false).is_some()
            || self.capture_recovery_draft(true).is_some()
        {
            return Err(self.fmt_msg(
                "err-autosave-directory-unsaved",
                &[],
                "Save the pending subtitle edits before changing the autosave folder.",
            ));
        }

        // This is not startup recovery. Never consume another directory's recovery evidence
        // or let a new worker prune its existing snapshots under a reused document stem.
        let occupied = || {
            self.fmt_msg(
                "err-autosave-directory-occupied",
                &[],
                "Choose another folder. The selected folder already has autosave history or an editor session.",
            )
        };
        fs::create_dir_all(target).map_err(|err| err.to_string())?;
        for entry in fs::read_dir(target).map_err(|err| err.to_string())? {
            let name = entry.map_err(|err| err.to_string())?.file_name();
            let name = name.to_string_lossy();
            let marker = name.to_ascii_lowercase();
            if marker.ends_with(".session.lock")
                || (marker.starts_with(".hlouis_session.")
                    && Path::new(&marker)
                        .extension()
                        .is_some_and(|ext| ext == "lock"))
                || recovery::is_recoverable_autosave_or_crash_filename(&name)
            {
                return Err(occupied());
            }
        }
        let sentinel = recovery::SessionSentinel::new(target);
        if !sentinel
            .try_claim_absent_lock()
            .map_err(|err| err.to_string())?
        {
            return Err(occupied());
        }

        let locks = (|| {
            let fallback = Path::new(&self.shell.script_name)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(&self.shell.script_name);
            let main = autosave::SessionLock::acquire_for_path(
                target,
                self.current_path.as_deref(),
                fallback,
            )
            .map_err(|err| err.to_string())?
            .0;
            let second = self
                .second_sub
                .as_ref()
                .and_then(|sec| sec.path.as_deref())
                .map(|path| {
                    let stem = autosave::namespaced_second_sub_stem(Some(path), "second_sub");
                    autosave::SessionLock::acquire(target, &stem).map(|(lock, _)| lock)
                })
                .transpose()
                .map_err(|err| err.to_string())?;

            // The existing settings writer orders older queued requests before this barrier.
            // Do not retire A or allow another edit to autosave in B until the atomic write
            // has succeeded. Both folders are protected while the writer publishes B.
            if let Some(path) = self.settings_path.as_deref()
                && let Err(err) =
                    self.ui_state_persist
                        .save(path, self.shell.applied_settings(), true)
            {
                let err = err.to_string();
                return Err(self.fmt_msg(
                    "err-autosave-directory-settings-write",
                    &[("error", &err)],
                    &format!("Could not save the new autosave folder in settings: {err}"),
                ));
            }
            Ok::<_, String>((main, second))
        })();
        let (main, second) = match locks {
            Ok(locks) => locks,
            Err(err) => {
                if let Err(cleanup) = sentinel.mark_clean_shutdown() {
                    self.push_log_line(format!("ERROR new autosave sentinel rollback: {cleanup}"));
                }
                return Err(err);
            }
        };

        // Drain A while it still has its own sentinel and locks. Its snapshots are preserved;
        // only markers owned by this process are released after B has claimed ownership.
        self.shutdown_autosave_worker();
        let old_sentinel = recovery::SessionSentinel::new(&self.autosave_cfg.autosave_dir);
        if let Err(err) = old_sentinel.mark_clean_shutdown() {
            self.push_log_line(format!("ERROR previous autosave sentinel cleanup: {err}"));
        }
        self.session_lock = Some(main);
        self.second_sub_session_lock = second;
        self.second_sub_lock_had_stale = false;
        self.open_in_other_window_notice = None;
        self.previous_session_unclean = Some(false);
        self.protected_autosave_draft = [None; 2];
        self.autosave_consecutive_errors = 0;
        self.autosave_backoff_until_ns = 0;
        self.last_autosave_error_notice = None;
        Ok(())
    }

    /// Applies preference settings to live runtime state without overwriting UI session layout or
    /// custom hotkeys (`#60`, called on `"app/prefs/applied"`).
    pub fn apply_prefs_to_shell(&mut self) {
        let now_mins = self.resolve_local_now_minutes();
        self.shell.local_now_minutes = now_mins;
        self.shell.prefs_dialog.now_minutes = now_mins;
        self.shell.sync_runtime_from_prefs();
        if let Some(sec) = self.second_sub.as_mut() {
            self.shell.apply_undo_budget_to(&mut sec.doc);
        }
        self.shell
            .dialogs
            .models
            .sync_from_settings(&self.shell.settings);
        let panes = (
            self.shell.settings.interface.show_video,
            self.shell.settings.interface.show_audio,
        );
        if self.last_iface_panes != Some(panes) {
            self.last_iface_panes = Some(panes);
            self.shell.layout_state.mode = match panes {
                (true, true) => layout::ViewMode::Full,
                (true, false) => layout::ViewMode::VideoAndSubs,
                (false, true) => layout::ViewMode::AudioAndSubs,
                (false, false) => layout::ViewMode::SubsOnly,
            };
        }
        let log_cap = self.shell.settings.advanced.log_max_entries;
        if self.last_prefs_log_max_entries != Some(log_cap) {
            self.last_prefs_log_max_entries = Some(log_cap);
            self.shell.ring_log.set_capacity(log_cap);
            if log_cap > 0 && self.shell.dialogs.log_lines.len() > log_cap {
                let excess = self.shell.dialogs.log_lines.len() - log_cap;
                self.shell.dialogs.log_lines.drain(..excess);
            }
        }
        self.shell.file_menu.max_recent_files =
            self.shell.settings.general.clamped_max_recent_files();
        self.apply_autosave_preferences();
        self.init_style_catalog_storage_dir();
        let sc = &self.shell.settings.spellcheck;
        self.shell.editbox.spellcheck_enabled = sc.enabled;
        self.shell.grid.spell.enabled = sc.enabled;
        let dict_enabled = sc.enabled;
        let dict_dir = sc.dict_dir.clone();
        self.spellcheck.set_user_words(&sc.user_dictionary);
        let dict_path = dict_dir.as_deref().map(Path::new);
        if let Some(dir_path) = dict_path
            && dict_enabled
            && !dir_path.is_dir()
        {
            // Forget even a deleted same-path override, but keep the preference for retry.
            self.spellcheck.sync_user_dir_if_needed(None, dict_enabled);
            let dir_s = dir_path.to_string_lossy().into_owned();
            self.notify_error(self.fmt_msg(
                "err-spellcheck-dict-dir-missing",
                &[("dir", &dir_s)],
                &format!(
                    "Failed to read spellcheck dictionary directory '{dir_s}': directory does not exist"
                ),
            ));
        } else {
            self.spellcheck
                .sync_user_dir_if_needed(dict_path, dict_enabled);
        }
        let spec_q = self.shell.settings.audio.spectrum_quality;
        if let Some(ref mut aud) = self.audio {
            aud.set_spectrum_quality(spec_q);
        }
        self.sync_frame_cache_budget();
        let preindex = self.shell.settings.video.idle_preindex_siblings;
        let idx_max_mb = self.shell.settings.video.index_cache_max_mb;
        let aud_ram_mb = self.shell.settings.audio.cache_ram_mb;
        let threads = u32::from(self.shell.settings.advanced.worker_threads);
        let hw_d3d11va = self.shell.settings.advanced.hardware_decode;
        let video_provider = self.shell.settings.video.provider.as_str();
        let audio_provider = self.shell.settings.audio.provider.as_str();
        if let Some(factory) = self.factory.as_mut() {
            factory.set_video_index_preferences(preindex, idx_max_mb);
            factory.set_audio_cache_ram_mb(aud_ram_mb);
            factory.set_worker_threads(threads);
            factory.set_hw_accel_d3d11va(hw_d3d11va);
            factory.set_spectrum_quality(spec_q);
            factory.set_video_provider(video_provider);
            factory.set_audio_provider(audio_provider);
        }
        self.shell.dialogs.update_checker.dialog.opt_in =
            self.shell.settings.general.check_for_updates;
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

    /// Applies current `shell.settings` to live theme, language, grid, audio, video, paths, and
    /// startup UI session state (for initial startup / full settings reload).
    pub fn apply_settings_to_shell(&mut self) {
        self.apply_prefs_to_shell();
        self.restore_ui_state_from_settings();
    }

    /// Handles `"app/prefs/applied"` / `"app/hotkeys/applied"` consistently across both direct
    /// command execution and host action dispatch (`#60`).
    pub(crate) fn on_prefs_or_hotkeys_applied(&mut self) {
        self.sync_custom_hotkeys_into_settings();
        self.apply_prefs_to_shell();
        self.spell_sync.reset_keys();
        self.persist_applied_settings_now();
    }

    /// Re-synchronizes grid, edit box, and style manager lists from `shell.doc`.
    pub fn sync_ui_from_doc(&mut self) {
        self.sync_ui_from_doc_refreshing_editbox(true);
    }

    fn sync_ui_from_doc_refreshing_editbox(&mut self, refresh_editbox: bool) {
        self.cancel_active_visual_drag();
        self.pending_post_open = None;
        self.invalidate_audio_inactive_cache();
        self.shell.karaoke = None;
        self.spell_sync.reset_keys();
        self.shell.grid.sync_from_script(self.shell.doc.script());
        if self.second_sub.is_some() {
            self.shell
                .grid
                .ensure_line_class_fresh(self.shell.doc.script());
            if let Some(ref mut sec) = self.second_sub {
                sec.sync_main_classes_from(self.shell.grid.model.line_class_index());
            }
        }
        sync_folds_to_grid_if_extradata(&mut self.shell);
        if self.shell.grid.filter.is_active() {
            self.shell.grid.apply_quick_filter_with_text_override(
                self.shell.doc.script(),
                self.shell.doc.amended_text_line(),
            );
        }
        self.shell.prune_and_sync_selection_to_visible();
        if refresh_editbox {
            self.shell.editbox.invalidate_cache();
        }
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
        self.invalidate_audio_inactive_cache();
        self.shell.karaoke = None;
        self.spell_sync.reset_keys();
        let deferred_lc = self
            .shell
            .grid
            .sync_from_script_first_screen(self.shell.doc.script());
        if !deferred_lc {
            if self.second_sub.is_some() {
                self.shell
                    .grid
                    .ensure_line_class_fresh(self.shell.doc.script());
                if let Some(ref mut sec) = self.second_sub {
                    sec.sync_main_classes_from(self.shell.grid.model.line_class_index());
                }
            }
            sync_folds_to_grid_if_extradata(&mut self.shell);
        }
        self.shell
            .grid
            .model
            .set_selection(self.shell.doc.active_line(), self.shell.doc.selection());
        self.shell.editbox.invalidate_cache();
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
        self.invalidate_audio_inactive_cache();
        self.shell
            .grid
            .sync_times_from_script(self.shell.doc.script());
        if self.shell.grid.filter.overlaps_only && self.shell.grid.filter.is_active() {
            self.shell.grid.apply_quick_filter_with_text_override(
                self.shell.doc.script(),
                self.shell.doc.amended_text_line(),
            );
        }
        self.shell.sync_diverged_grid_selection_to_doc();
        self.shell.editbox.invalidate_cache();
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
            let need_sync = self.transport.last_active_line != Some(active)
                || self.transport.last_active_line_id != Some(ev.stable_id())
                || {
                    let cur = self.shell.audio.active_selection;
                    let rounded_cur_s = i64::try_from(
                        AssTime::from_ms_rounded(u64::try_from(cur.start_ms.max(0)).unwrap_or(0))
                            .as_ms(),
                    )
                    .unwrap_or(i64::MAX);
                    let rounded_cur_e = i64::try_from(
                        AssTime::from_ms_rounded(u64::try_from(cur.end_ms.max(0)).unwrap_or(0))
                            .as_ms(),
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
        self.last_audio_inactive_key = None;
        self.spell_sync.reset_keys();
        self.shell
            .grid
            .sync_text_from_script(self.shell.doc.script());
        if self.second_sub.is_some() {
            self.shell
                .grid
                .ensure_line_class_fresh(self.shell.doc.script());
            if let Some(ref mut sec) = self.second_sub {
                sec.sync_main_classes_from(self.shell.grid.model.line_class_index());
            }
        }
        if !self.shell.grid.model.folds().is_empty() {
            let folds = ass_core::extract_folds(self.shell.doc.script());
            self.shell.grid.model.set_folds(folds);
        }
        if self.shell.sync_diverged_grid_selection_to_doc() {
            self.sync_audio_selection_from_active_line();
        }
        self.shell.editbox.invalidate_cache();
    }

    fn sync_times_and_text_from_doc(&mut self) {
        self.invalidate_audio_inactive_cache();
        self.spell_sync.reset_keys();
        self.shell
            .grid
            .sync_times_from_script(self.shell.doc.script());
        self.shell
            .grid
            .sync_text_from_script(self.shell.doc.script());
        if self.second_sub.is_some() {
            self.shell
                .grid
                .ensure_line_class_fresh(self.shell.doc.script());
            if let Some(ref mut sec) = self.second_sub {
                sec.sync_main_classes_from(self.shell.grid.model.line_class_index());
            }
        }
        if !self.shell.grid.model.folds().is_empty() {
            let folds = ass_core::extract_folds(self.shell.doc.script());
            self.shell.grid.model.set_folds(folds);
        }
        self.shell.sync_diverged_grid_selection_to_doc();
        self.shell.editbox.invalidate_cache();
        self.sync_audio_selection_from_active_line();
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
        let tone_targets_second = second_sub_bridge::edit_target_is_second(self)
            && matches!(
                cmd_id,
                "edit/normalize_tone_marks" | "edit/normalize_tone_marks_selection"
            );
        if self.shell.is_filtered_empty()
            && !tone_targets_second
            && ui_shell::AppShell::command_requires_visible_row(cmd_id)
        {
            self.shell.notify_filter_no_visible_rows();
            return Ok(());
        }
        if matches!(cmd_id, "edit/line/delete" | "edit/line/cut")
            && self.shell.doc.selection().is_empty()
        {
            // A row command cannot fall back to an empty selection, or queue an empty Cut.
            return Ok(());
        }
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
        // [UPGRADE] Refuse before flushing a live edit or reading the 2x2 placeholder.
        // External keyframes and timecodes still enable their own timing operations.
        if self.shell.playback.is_none()
            && match cmd_id {
                "video/align"
                | "video/ycbcr_check"
                | "video/jump/start"
                | "video/jump/end"
                | "subtitle/insert/before/videotime"
                | "subtitle/insert/after/videotime" => true,
                "edit/line/duplicate/shift" | "edit/line/duplicate/shift_back" => {
                    self.shell.loaded_timecodes.is_none()
                }
                "time/snap/scene" => self.shell.loaded_keyframes.is_empty(),
                _ => false,
            }
        {
            self.notify_cat("status-no-video-loaded", "No video loaded");
            return Ok(());
        }
        let starting_macro =
            cmd_id == "automation/run_macro" && self.shell.pending_automation_macro_id.is_some();
        if (starting_macro || ui_shell::AppShell::command_requires_clean_karaoke_draft(cmd_id))
            && let Err(err) = self.require_clean_karaoke_draft_for_automation()
        {
            if starting_macro {
                self.shell.pending_automation_macro_id = None;
            }
            return Err(err);
        }
        if !ui_shell::command_keeps_colour_preview(cmd_id) {
            self.shell.rollback_main_colour_preview();
            if let Some(ref mut sec) = self.second_sub
                && self.shell.editbox.rollback_color_dialog_on(&mut sec.doc)
            {
                self.second_sub_range_sync_key = None;
            }
        }
        if matches!(
            cmd_id,
            "tool/style_editor"
                | "edit/normalize_tone_marks"
                | "edit/normalize_tone_marks_selection"
        ) {
            if self.shell.auto_running_macro.is_some()
                || self.shell.dialogs.open == Some(ui_dialogs::ActiveDialog::AutomationLuaDialog)
            {
                return Ok(());
            }
            self.commit_pending_editbox_time_if_needed();
            let targets_second = second_sub_bridge::edit_target_is_second(self);
            let mut second = self.second_sub.as_mut().filter(|_| targets_second);
            if cmd_id == "tool/style_editor" {
                second
                    .as_deref_mut()
                    .map_or(&mut self.shell.doc, |sec| &mut sec.doc)
                    .flush_amend()
                    .map_err(|e| AppError::Document(e.to_string()))?;
                self.shell.open_active_style_editor(second.as_deref());
                resample_source::sync_dialog_on_open(self);
            } else {
                let count = self
                    .shell
                    .normalize_tone_marks_on(
                        cmd_id == "edit/normalize_tone_marks_selection",
                        second,
                    )
                    .map_err(|e| AppError::Document(e.to_string()))?;
                if targets_second && count > 0 {
                    self.second_sub_range_sync_key = None;
                    second_sub_bridge::update_second_sub_dirty_menu_flags(self);
                    if second_sub_bridge::video_target_is_second(self) {
                        self.transport.invalidate();
                    }
                }
            }
            return Ok(());
        }
        self.commit_pending_editbox_time_if_needed();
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
            "subtitle/save" => self.dispatch_save_subtitles()?,
            "edit/undo" => {
                self.cancel_active_visual_drag();
                if second_sub_bridge::edit_target_is_second(self)
                    && let Some(ref mut sec) = self.second_sub
                {
                    let desc = sec.doc.undo_description().map(str::to_owned);
                    if sec.undo().map_err(|e| AppError::Document(e.to_string()))? {
                        self.shell.editbox.clear_pending_input_flags();
                        let _ = self.shell.editbox.invalidate_if_external_commit(&sec.doc);
                        self.shell.editbox.active_line = None;
                        self.shell.editbox.invalidate_cache();
                        let tc = self
                            .shell
                            .playback
                            .as_ref()
                            .map(|pb| pb.timecodes().clone());
                        self.shell.editbox.sync_active_line(&sec.doc, tc.as_ref());
                        self.refresh_editbox_original_snapshot_for_active(true);
                        self.shell.grid.scroll_to_active();
                        self.second_sub_range_sync_key = None;
                        second_sub_bridge::update_second_sub_dirty_menu_flags(self);
                        if second_sub_bridge::video_target_is_second(self) {
                            self.transport.invalidate();
                        }
                        let loc_desc = match desc.as_deref() {
                            Some(d) => ui_shell::localize_undo_description(d, &self.shell.catalog)
                                .into_owned(),
                            None => self
                                .shell
                                .catalog
                                .get("dlg-styles-second-target")
                                .unwrap_or("second subtitle")
                                .to_owned(),
                        };
                        self.shell.status_message = self.fmt_msg(
                            "status-undo",
                            &[("desc", &loc_desc)],
                            &format!("Undo: {loc_desc}"),
                        );
                    }
                    return Ok(());
                }
                let _ = self.shell.doc.flush_amend();
                let main_cid = self.shell.doc.commit_id();
                if let Some((exp_main, exp_sec)) = self.cross_doc_undo_pair
                    && exp_main == main_cid
                    && let Some(ref mut sec) = self.second_sub
                    && sec.mode == second_sub::SecondSubMode::Editable
                    && sec.doc.commit_id() == exp_sec
                    && sec.doc.can_undo()
                {
                    let desc = sec.doc.undo_description().map(str::to_owned);
                    if sec.undo().map_err(|e| AppError::Document(e.to_string()))? {
                        sec.sync_index();
                        let new_sec_cid = sec.doc.commit_id();
                        self.cross_doc_undo_pair = None;
                        self.cross_doc_redo_pair = Some((main_cid, new_sec_cid));
                        self.second_sub_range_sync_key = None;
                        second_sub_bridge::update_second_sub_dirty_menu_flags(self);
                        if second_sub_bridge::video_target_is_second(self) {
                            self.transport.invalidate();
                        }
                        self.sync_cross_doc_undo_menu_labels();
                        let loc_desc = ui_shell::localize_undo_description(
                            desc.as_deref().unwrap_or("Use main timing"),
                            &self.shell.catalog,
                        )
                        .into_owned();
                        self.shell.status_message = self.fmt_msg(
                            "status-undo",
                            &[("desc", &loc_desc)],
                            &format!("Undo: {loc_desc}"),
                        );
                        return Ok(());
                    }
                }
                if let Some((desc, backing_changed)) = self
                    .shell
                    .doc
                    .undo_with_backing_change()
                    .map_err(|e| AppError::Document(e.to_string()))?
                {
                    if backing_changed {
                        mkv_host::activate_mkv_history_side(self);
                    }
                    self.shell.editbox.clear_pending_input_flags();
                    let _ = self
                        .shell
                        .editbox
                        .invalidate_if_external_commit(&self.shell.doc);
                    self.stage1_tracker
                        .on_undo_to_depth(self.shell.doc.undo_len());
                    self.sync_ui_from_doc();
                    self.refresh_editbox_original_snapshot_for_active(false);
                    self.shell.grid.scroll_to_active();
                    self.shell.sync_audio_selection_on_undo_redo();
                    self.sync_cross_doc_undo_menu_labels();
                    let loc_desc = ui_shell::localize_undo_description(&desc, &self.shell.catalog)
                        .into_owned();
                    self.shell.status_message = self.fmt_msg(
                        "status-undo",
                        &[("desc", &loc_desc)],
                        &format!("Undo: {loc_desc}"),
                    );
                }
            }
            "edit/redo" => {
                self.cancel_active_visual_drag();
                if second_sub_bridge::edit_target_is_second(self)
                    && let Some(ref mut sec) = self.second_sub
                {
                    let desc = sec.doc.redo_description().map(str::to_owned);
                    if sec.redo().map_err(|e| AppError::Document(e.to_string()))? {
                        self.shell.editbox.clear_pending_input_flags();
                        let _ = self.shell.editbox.invalidate_if_external_commit(&sec.doc);
                        self.shell.editbox.active_line = None;
                        self.shell.editbox.invalidate_cache();
                        let tc = self
                            .shell
                            .playback
                            .as_ref()
                            .map(|pb| pb.timecodes().clone());
                        self.shell.editbox.sync_active_line(&sec.doc, tc.as_ref());
                        self.refresh_editbox_original_snapshot_for_active(true);
                        self.shell.grid.scroll_to_active();
                        self.second_sub_range_sync_key = None;
                        second_sub_bridge::update_second_sub_dirty_menu_flags(self);
                        if second_sub_bridge::video_target_is_second(self) {
                            self.transport.invalidate();
                        }
                        let loc_desc = match desc.as_deref() {
                            Some(d) => ui_shell::localize_undo_description(d, &self.shell.catalog)
                                .into_owned(),
                            None => self
                                .shell
                                .catalog
                                .get("dlg-styles-second-target")
                                .unwrap_or("second subtitle")
                                .to_owned(),
                        };
                        self.shell.status_message = self.fmt_msg(
                            "status-redo",
                            &[("desc", &loc_desc)],
                            &format!("Redo: {loc_desc}"),
                        );
                    }
                    return Ok(());
                }
                let _ = self.shell.doc.flush_amend();
                let main_cid = self.shell.doc.commit_id();
                if let Some((exp_main, exp_sec)) = self.cross_doc_redo_pair
                    && exp_main == main_cid
                    && let Some(ref mut sec) = self.second_sub
                    && sec.mode == second_sub::SecondSubMode::Editable
                    && sec.doc.commit_id() == exp_sec
                    && sec.doc.can_redo()
                {
                    let desc = sec.doc.redo_description().map(str::to_owned);
                    if sec.redo().map_err(|e| AppError::Document(e.to_string()))? {
                        sec.sync_index();
                        let new_sec_cid = sec.doc.commit_id();
                        self.cross_doc_redo_pair = None;
                        self.cross_doc_undo_pair = Some((main_cid, new_sec_cid));
                        self.second_sub_range_sync_key = None;
                        second_sub_bridge::update_second_sub_dirty_menu_flags(self);
                        if second_sub_bridge::video_target_is_second(self) {
                            self.transport.invalidate();
                        }
                        self.sync_cross_doc_undo_menu_labels();
                        let loc_desc = ui_shell::localize_undo_description(
                            desc.as_deref().unwrap_or("Use main timing"),
                            &self.shell.catalog,
                        )
                        .into_owned();
                        self.shell.status_message = self.fmt_msg(
                            "status-redo",
                            &[("desc", &loc_desc)],
                            &format!("Redo: {loc_desc}"),
                        );
                        return Ok(());
                    }
                }
                if let Some((desc, backing_changed)) = self
                    .shell
                    .doc
                    .redo_with_backing_change()
                    .map_err(|e| AppError::Document(e.to_string()))?
                {
                    if backing_changed {
                        mkv_host::activate_mkv_history_side(self);
                    }
                    self.shell.editbox.clear_pending_input_flags();
                    let _ = self
                        .shell
                        .editbox
                        .invalidate_if_external_commit(&self.shell.doc);
                    self.stage1_tracker
                        .on_redo_to_depth(self.shell.doc.undo_len());
                    self.sync_ui_from_doc();
                    self.refresh_editbox_original_snapshot_for_active(false);
                    self.shell.grid.scroll_to_active();
                    self.shell.sync_audio_selection_on_undo_redo();
                    self.sync_cross_doc_undo_menu_labels();
                    let loc_desc = ui_shell::localize_undo_description(&desc, &self.shell.catalog)
                        .into_owned();
                    self.shell.status_message = self.fmt_msg(
                        "status-redo",
                        &[("desc", &loc_desc)],
                        &format!("Redo: {loc_desc}"),
                    );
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
                self.shell.prune_and_sync_selection_to_visible();
                self.shell.grid.scroll_to_active();
            }
            "subtitle/insert/after" | "subtitle/insert/after/smart" => {
                let use_smart = cmd_id == "subtitle/insert/after/smart";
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
                    if use_smart && let Some(snapped) = self.smart_time_after(0) {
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
                    if use_smart && let Some(snapped) = self.smart_time_after(prev_end_ms) {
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
                self.shell.prune_and_sync_selection_to_visible();
                self.shell.grid.scroll_to_active();
                if use_smart && self.vad_scan_pending() {
                    self.notify_cat(
                        "status-smart-insert-pending",
                        "Detecting speech. Used default timing; undo and retry when ready.",
                    );
                }
            }
            "subtitle/insert/before/videotime" | "subtitle/insert/after/videotime" => {
                let after = cmd_id == "subtitle/insert/after/videotime";
                let count = self
                    .shell
                    .doc
                    .script()
                    .events_section()
                    .map_or(0, ass_core::EventsSection::event_count);
                let target_idx = if count == 0 { 0 } else { active.min(count - 1) };
                let default_ms = self.shell.settings.timing.default_duration_ms;
                let mut ev =
                    build_inserted_event(self.shell.doc.script(), target_idx, after, default_ms);
                if let Some(pb) = self.shell.playback.as_ref() {
                    let tc = self.active_video_timecodes();
                    let s_cs = tc.frame_to_time_cs(pb.current_frame(), keyframes::TimeType::Start);
                    // Use the full rounded duration, not the gap-limited neighbour interval.
                    let dur_cs =
                        AssTime::from_ms_rounded(default_ms.max(0).cast_unsigned()).as_cs();
                    ev.set_start(AssTime::from_cs(s_cs));
                    ev.set_end(AssTime::from_cs(s_cs.saturating_add(dur_cs)));
                }
                let (new_idx, cmd) = if count == 0 || !after {
                    (
                        target_idx,
                        insert_before(self.shell.doc.script(), target_idx, ev)
                            .map_err(|e| AppError::Edit(e.to_string()))?,
                    )
                } else {
                    (
                        target_idx + 1,
                        insert_after(self.shell.doc.script(), target_idx, ev)
                            .map_err(|e| AppError::Edit(e.to_string()))?,
                    )
                };
                self.commit_and_sync("insert line at video time", cmd, CommitType::ORDER)?;
                self.shell.doc.set_selection(Some(new_idx), &[new_idx]);
                self.shell.prune_and_sync_selection_to_visible();
                self.shell.grid.scroll_to_active();
            }
            "edit/line/duplicate" => {
                self.duplicate_selected_with_frame_shift(&sel, 0)?;
            }
            "edit/line/duplicate/shift" => {
                self.duplicate_selected_with_frame_shift(&sel, 1)?;
            }
            "edit/line/duplicate/shift_back" => {
                self.duplicate_selected_with_frame_shift(&sel, -1)?;
            }
            "edit/line/delete" => {
                let first_sel = sel.iter().copied().min().unwrap_or(0);
                let cmd = delete_selected(self.shell.doc.script(), &sel)
                    .map_err(|e| AppError::Edit(e.to_string()))?;
                self.commit_and_sync("delete lines", cmd, CommitType::ORDER)?;
                self.select_nearest_visible_after_removal(first_sel);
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
                self.select_nearest_visible_after_removal(first_sel);
            }
            "edit/line/paste" => {
                self.refresh_clipboard_from_host();
                if let Some(cmd) =
                    paste_lines_nonempty(self.shell.doc.script(), active, &self.clipboard)
                        .map_err(|e| AppError::Edit(e.to_string()))?
                {
                    let inserted = match &cmd {
                        EditCommand::Batch(cmds) => cmds.len(),
                        EditCommand::InsertEvents(items) => items.len(),
                        _ => 1,
                    };
                    self.commit_and_sync("paste lines", cmd, CommitType::ORDER)?;
                    let total = self
                        .shell
                        .doc
                        .script()
                        .events_section()
                        .map_or(0, ass_core::EventsSection::event_count);
                    if total > 0 {
                        let first_new = active.min(total - 1);
                        let end_new = (first_new + inserted).min(total);
                        let new_sel: Vec<usize> = (first_new..end_new).collect();
                        self.shell
                            .doc
                            .set_selection_presorted(Some(first_new), new_sel);
                        self.shell.prune_and_sync_selection_to_visible();
                        self.shell.editbox.invalidate_cache();
                        self.sync_audio_selection_from_active_line();
                    }
                }
            }
            "edit/line/paste/over" => {
                self.refresh_clipboard_from_host();
                self.shell.dialogs.open = Some(ActiveDialog::PasteOver);
            }
            "edit/line/recombine" => {
                let cmd = frame_tools::recombine_lines(self.shell.doc.script(), &sel)
                    .map_err(|e| AppError::Edit(e.to_string()))?;
                if matches!(&cmd, EditCommand::Batch(v) if v.is_empty()) {
                    self.notify_cat(
                        "status-recombine-none",
                        "No overlapping/consecutive lines to recombine",
                    );
                } else {
                    self.commit_and_sync(
                        "recombine lines",
                        cmd,
                        CommitType::ORDER.union(CommitType::TIMES),
                    )?;
                    self.notify_cat("status-recombine-done", "Recombined subtitle lines");
                }
            }
            "edit/revert" | "edit/revert_confirmed" => {
                if let Some(path) = self.current_path.clone() {
                    self.preserving_second_on_revert = true;
                    let res = self.open_file(&path);
                    if self.pending_post_open.is_some() {
                        self.deferred_revert_preserve_second = true;
                    }
                    self.preserving_second_on_revert = false;
                    res?;
                    self.shell.editbox.clear_pending_input_flags();
                    if let Some(ref mut sec) = self.second_sub {
                        sec.sync_main_classes_from(self.shell.grid.model.line_class_index());
                    }
                    let target_sec = second_sub_bridge::edit_target_is_second(self);
                    self.refresh_editbox_original_snapshot_for_active(target_sec);
                    second_sub_bridge::update_second_sub_dirty_menu_flags(self);
                    let name = self.shell.script_name.clone();
                    let msg = self.fmt_msg(
                        "status-reverted-script",
                        &[("name", &name)],
                        &format!("Reverted '{name}'"),
                    );
                    self.notify_status(msg);
                } else {
                    self.notify_cat(
                        "status-no-file-to-revert",
                        "No saved subtitle file to revert to",
                    );
                }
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
            | "subtitle/sort/layer"
            | "grid/sort/start"
            | "grid/sort/end"
            | "grid/sort/style"
            | "grid/sort/actor"
            | "grid/sort/effect"
            | "grid/sort/layer"
            | "grid/sort/text" => {
                let key = match cmd_id {
                    "subtitle/sort/end" | "grid/sort/end" => SortKey::End,
                    "subtitle/sort/style" | "grid/sort/style" => SortKey::Style,
                    "subtitle/sort/actor" | "grid/sort/actor" => SortKey::Actor,
                    "subtitle/sort/effect" | "grid/sort/effect" => SortKey::Effect,
                    "subtitle/sort/layer" | "grid/sort/layer" => SortKey::Layer,
                    "grid/sort/text" => SortKey::Text,
                    _ => SortKey::Start,
                };
                let cmd = stable_sort(self.shell.doc.script(), key, false, None)
                    .map_err(|e| AppError::Edit(e.to_string()))?;
                self.apply_sort_preserving_folds_and_selection("sort all lines", cmd, &sel)?;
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
                self.apply_sort_preserving_folds_and_selection("sort selected lines", cmd, &sel)?;
            }
            "subtitle/select/all" => {
                if let Some(vis) = self.shell.grid.model.visible_slice() {
                    let all = vis.to_vec();
                    let active = self
                        .shell
                        .doc
                        .active_line()
                        .filter(|a| all.binary_search(a).is_ok())
                        .or_else(|| all.first().copied());
                    self.shell.doc.set_selection(active, &all);
                } else {
                    self.shell.doc.select_all_rows();
                }
                self.shell
                    .grid
                    .model
                    .set_selection(self.shell.doc.active_line(), self.shell.doc.selection());
            }
            "subtitle/select/visible" => {
                let cur_cs = self.shell.playback.as_ref().map(|pb| {
                    let tc = self.active_video_timecodes();
                    tc.frame_to_time_cs(pb.current_frame(), keyframes::TimeType::Start)
                });
                let mut vis_hits = Vec::new();
                if let Some(sec) = self.shell.doc.script().events_section() {
                    let vis_slice = self.shell.grid.model.visible_slice();
                    let count = sec.event_count();
                    let check_row = |idx: usize, cur: Option<u32>| -> bool {
                        let Some(ev) = sec.get_event(idx) else {
                            return false;
                        };
                        match cur {
                            Some(t) => ev.start().as_cs() <= t && t < ev.end().as_cs(),
                            None => true,
                        }
                    };
                    if let Some(vis) = vis_slice {
                        for &idx in vis {
                            if check_row(idx, cur_cs) {
                                vis_hits.push(idx);
                            }
                        }
                    } else {
                        for idx in 0..count {
                            if check_row(idx, cur_cs) {
                                vis_hits.push(idx);
                            }
                        }
                    }
                }
                if vis_hits.is_empty() {
                    self.notify_cat(
                        "status-no-visible-lines-at-frame",
                        "No visible lines at current video frame",
                    );
                } else {
                    let first = vis_hits.first().copied();
                    self.shell.doc.set_selection_presorted(first, vis_hits);
                    self.shell.prune_and_sync_selection_to_visible();
                }
            }
            "grid/swap" => {
                let mut sorted: Vec<usize> = sel.clone();
                sorted.sort_unstable();
                sorted.dedup();
                if sorted.len() == 2
                    && let Some(full_order) = self
                        .shell
                        .grid
                        .model
                        .swap_lines_permutation(sorted[0], sorted[1])
                {
                    let wrapped = ass_core::wrap_move_command_preserving_folds(
                        self.shell.doc.script(),
                        EditCommand::PermuteEvents(full_order.clone()),
                    );
                    let old_active = self.shell.doc.active_line();
                    self.commit_and_sync("swap lines", wrapped, CommitType::ORDER)?;
                    let mut new_sel = Vec::with_capacity(2);
                    for (new_raw, &old_raw) in full_order.iter().enumerate() {
                        if old_raw == sorted[0] || old_raw == sorted[1] {
                            new_sel.push(new_raw);
                        }
                    }
                    new_sel.sort_unstable();
                    let new_act = old_active
                        .and_then(|oa| full_order.iter().position(|&src| src == oa))
                        .or_else(|| new_sel.first().copied());
                    self.shell.doc.set_selection(new_act, &new_sel);
                    self.shell.prune_and_sync_selection_to_visible();
                }
            }
            "grid/move/up" | "grid/move/down" => {
                self.move_selected_visible_lines(cmd_id == "grid/move/down")?;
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
                    self.shell.prune_and_sync_selection_to_visible();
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
                    self.shell.prune_and_sync_selection_to_visible();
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
                    self.shell.prune_and_sync_selection_to_visible();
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
                let wake = self.wake_ctx.clone();
                tools_host::save_audio_clip_dialog(self, wake.as_ref())?;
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
            "edit/line/split/before" => {
                self.split_selected_at_video_frame(&sel, active, false)?;
            }
            "edit/line/split/after" => {
                self.split_selected_at_video_frame(&sel, active, true)?;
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
                } else {
                    self.notify_cat("status-no-video-loaded", "No video loaded");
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
                // Guard against misreading the SecondSub EditBox caret when splitting a Main line.
                let cursor_char = if second_sub_bridge::edit_target_is_second(self) {
                    None
                } else {
                    self.shell.editbox.cursor_char_index()
                };
                let byte_pos = ui_dialogs_extra::resolve_split_byte_offset(text, cursor_char);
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
                let before_count = self
                    .shell
                    .doc
                    .script()
                    .events_section()
                    .map_or(0, ass_core::EventsSection::event_count);
                let cmd = split_selected_by_karaoke(self.shell.doc.script(), &sel_set)
                    .map_err(|e| AppError::Edit(e.to_string()))?;
                if matches!(&cmd, EditCommand::Batch(v) if v.is_empty()) {
                    self.notify_cat(
                        "status-split-karaoke-none",
                        "Split by karaoke: no karaoke syllables found in selection.",
                    );
                } else {
                    self.commit_and_sync("split lines (karaoke)", cmd, CommitType::ORDER)?;
                    let after_count = self
                        .shell
                        .doc
                        .script()
                        .events_section()
                        .map_or(0, ass_core::EventsSection::event_count);
                    let created = after_count.saturating_sub(before_count).max(1);
                    let cnt = created.to_string();
                    let msg = self.fmt_msg(
                        "status-split-karaoke-done",
                        &[("count", &cnt)],
                        &format!("Split {created} line(s) by karaoke."),
                    );
                    self.notify_status(msg);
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
                let (has_filter, filtered_sel) =
                    if let Some(vis) = self.shell.grid.model.visible_slice() {
                        (
                            true,
                            rep.selection
                                .iter()
                                .copied()
                                .filter(|r| vis.binary_search(r).is_ok())
                                .collect::<Vec<usize>>(),
                        )
                    } else {
                        (false, rep.selection)
                    };
                if !filtered_sel.is_empty() {
                    let next_active = rep
                        .active_line
                        .filter(|a| filtered_sel.binary_search(a).is_ok())
                        .or_else(|| filtered_sel.first().copied());
                    self.shell.doc.set_selection(next_active, &filtered_sel);
                    self.shell
                        .grid
                        .model
                        .set_selection(next_active, &filtered_sel);
                    self.shell.editbox.invalidate_cache();
                    self.sync_audio_selection_from_active_line();
                }
                self.shell.status_message = if has_filter {
                    if filtered_sel.is_empty() {
                        self.shell
                            .catalog
                            .get("status-style-select-none")
                            .unwrap_or("Select by Style: no matching lines.")
                            .to_owned()
                    } else {
                        let cnt = filtered_sel.len().to_string();
                        self.fmt_msg(
                            "status-style-selected-count",
                            &[("count", &cnt)],
                            &format!("Selected {} line(s) by style", filtered_sel.len()),
                        )
                    }
                } else if self.shell.catalog.locale() == i18n_catalog::Locale::Vi {
                    rep.message_vi
                } else {
                    rep.message_en
                };
            }
            "hlouis/clean_whitespace" => {
                self.shell.execute_command("hlouis/clean_whitespace");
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
                    let cnt = fixed.fixed_lines.to_string();
                    let msg = self.fmt_msg(
                        "status-doctor-fixed-all",
                        &[("count", &cnt)],
                        &format!(
                            "Template Doctor: applied {} safe fix(es).",
                            fixed.fixed_lines
                        ),
                    );
                    self.notify_status(msg);
                } else {
                    self.notify_cat(
                        "status-doctor-fixed-none",
                        "Template Doctor: no safe fixes to apply.",
                    );
                }
            }
            "automation/kara_templater/apply" => {
                kara_templater::ensure_main_subtitle_target(
                    second_sub_bridge::edit_target_is_second(self),
                )
                .map_err(|e| AppError::Edit(e.to_string()))?;
                self.prepare_automation_job()?;
                if from_pending_queue {
                    self.start_kara_templater_background()?;
                } else {
                    self.run_kara_templater_sync()?;
                }
            }
            "dialog/lossy_encoding/save_utf8" | "dialog/lossy_encoding/cancel" => {
                let wake = self.wake_ctx.clone();
                let _ = self.handle_lossy_encoding_command(cmd_id, wake.as_ref())?;
            }
            "automation/kara_templater/strip_fx" => {
                let mut clone = self.shell.doc.script().clone();
                let removed = strip_fx_lines(&mut clone);
                if removed > 0
                    && let Some(cmd) = diff_events_command(self.shell.doc.script(), &clone)
                {
                    self.commit_and_sync("strip karaoke fx", cmd, CommitType::ORDER)?;
                }
                let cnt_s = removed.to_string();
                self.shell.status_message = self.fmt_msg(
                    "status-kara-strip-fx",
                    &[("count", &cnt_s)],
                    &format!("Removed {cnt_s} fx line(s)"),
                );
            }
            "audio/commit" | "audio/commit/default" | "audio/commit/next" => {
                let advance = cmd_id == "audio/commit/next"
                    || (self.shell.audio.auto_next && !self.shell.audio.karaoke_mode);
                let prev_end_ms = self.shell.audio.active_selection.end_ms.max(0);
                self.commit_audio_karaoke_and_selection(active)?;
                if advance && let Some(next_idx) = self.shell.grid.model.next_visible_row(active) {
                    self.select_line(next_idx);
                    self.apply_smart_timing_to_untimed_line(next_idx, prev_end_ms);
                }
            }
            "audio/commit/stay" => self.commit_audio_karaoke_and_selection(active)?,
            "audio/commit/prev" => {
                self.commit_audio_karaoke_and_selection(active)?;
                if let Some(prev_idx) = self.shell.grid.model.prev_visible_row(active) {
                    self.select_line(prev_idx);
                }
            }
            "grid/line/next" => {
                if let Some(next_idx) = self.shell.grid.model.next_visible_row(active) {
                    self.select_line(next_idx);
                }
            }
            "grid/line/next/create" => {
                if let Some(next_idx) = self.shell.grid.model.next_visible_row(active) {
                    self.select_line(next_idx);
                } else {
                    self.execute_command("subtitle/insert/after")?;
                }
            }
            "grid/tag_cycle_hiding" => {
                let next_mode = (self.shell.settings.interface.hide_overrides_mode + 1) % 3;
                self.shell.settings.interface.hide_overrides_mode = next_mode;
                self.shell
                    .grid
                    .apply_interface_prefs(&self.shell.settings.interface, self.shell.doc.script());
                self.ui_state_persist.mark_dirty_for_persist();
                match next_mode {
                    0 => self.notify_cat("status-override-tags-shown", "Override tags: shown"),
                    2 => self.notify_cat("status-override-tags-hidden", "Override tags: hidden"),
                    _ => self.notify_cat(
                        "status-override-tags-simplified",
                        "Override tags: simplified",
                    ),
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
                self.stop_playback();
                if let Some(ev) = self
                    .shell
                    .doc
                    .script()
                    .events_section()
                    .and_then(|s| s.get_event(active))
                {
                    let start_ms = i64::from(ev.start().as_cs()) * 10;
                    if let Some(ms) = self.shell.playback.as_mut().map(|pb| {
                        pb.seek_line_start(start_ms);
                        pb.current_time_ms()
                    }) {
                        self.shell.set_video_marker_for_current_frame(ms);
                    }
                }
            }
            "video/jump/end" => {
                self.stop_playback();
                if let Some(ev) = self
                    .shell
                    .doc
                    .script()
                    .events_section()
                    .and_then(|s| s.get_event(active))
                {
                    let end_ms = i64::from(ev.end().as_cs()) * 10;
                    if let Some(ms) = self.shell.playback.as_mut().map(|pb| {
                        pb.seek_line_end(end_ms);
                        pb.current_time_ms()
                    }) {
                        self.shell.set_video_marker_for_current_frame(ms);
                    }
                }
            }
            "video/scene_detection/toggle" => {
                let next = !self.shell.settings.video.scene_detection;
                self.set_scene_detection_enabled(next);
            }
            "video/align" => {
                let (w, h) = self.upright_video_dimensions();
                if w > 0 && h > 0 {
                    let opts = self.default_align_options_for_active(active);
                    let (seed_x, seed_y) =
                        self.default_align_seed_for_active(active, w as usize, h as usize, &opts);
                    self.apply_align_to_video(seed_x, seed_y, opts, None)?;
                }
            }
            "video/ycbcr_check" if self.shell.video_details.ass_matrix_target().is_empty() => {
                self.notify_cat(
                    "status-video-color-unknown",
                    "Video matrix or range unknown. Script colors unchanged.",
                );
            }
            "video/ycbcr_check" => {
                match dialogs_extra_bridge::check_ycbcr_mismatch_for_current_video(self) {
                    script_props::YCbCrMismatchDecision::NoAction => {
                        self.notify_cat("status-ycbcr-matches", "YCbCr Matrix matches video.");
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
                            video_res: {
                                let (w, h) = self.video_script_dimensions();
                                format!("{w}x{h}")
                            },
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
                        self.shell.editbox.invalidate_cache();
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
            "edit/font" => {
                if second_sub_bridge::edit_target_is_second(self) {
                    if let Some(ref mut sec) = self.second_sub {
                        self.shell.editbox.open_font_dialog_for_doc(&mut sec.doc);
                    }
                } else {
                    self.shell
                        .editbox
                        .open_font_dialog_for_doc(&mut self.shell.doc);
                }
            }
            "edit/color/primary"
            | "edit/color/secondary"
            | "edit/color/outline"
            | "edit/color/shadow" => {
                let channel = match cmd_id {
                    "edit/color/primary" => 1u8,
                    "edit/color/secondary" => 2u8,
                    "edit/color/outline" => 3u8,
                    _ => 4u8,
                };
                if second_sub_bridge::edit_target_is_second(self) {
                    if let Some(ref mut sec) = self.second_sub {
                        self.shell
                            .editbox
                            .open_color_dialog_for_doc(&mut sec.doc, channel);
                    }
                } else {
                    self.shell
                        .editbox
                        .open_color_dialog_for_doc(&mut self.shell.doc, channel);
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
                resample_source::sync_dialog_on_open(self);
            }
            "video/deinterlace/off" => {
                self.shell.settings.video.deinterlace_mode = settings::DeinterlaceMode::Off;
                self.video
                    .set_deinterlace_mode(settings::DeinterlaceMode::Off);
            }
            "app/prefs/applied" | "app/hotkeys/applied" => {
                self.on_prefs_or_hotkeys_applied();
            }
            "app/grid_cols_changed" => {
                self.ui_state_persist.mark_dirty_for_persist();
            }
            "app/language" => {
                let next_lang = if self
                    .shell
                    .settings
                    .general
                    .language
                    .eq_ignore_ascii_case("vi_VN")
                {
                    "en_US"
                } else {
                    "vi_VN"
                };
                next_lang.clone_into(&mut self.shell.settings.general.language);
                self.apply_prefs_to_shell();
                self.ui_state_persist.mark_dirty_for_persist();
                let msg = self.fmt_msg(
                    "status-language-switched",
                    &[("lang", next_lang)],
                    &format!("Language: {next_lang}"),
                );
                self.notify_status(msg);
            }
            "app/toggle/global_hotkeys" => {
                let next_state = match self.global_hotkeys {
                    GlobalHotkeysState::Disabled => GlobalHotkeysState::Enabled,
                    GlobalHotkeysState::Enabled => GlobalHotkeysState::Disabled,
                };
                let enable = next_state == GlobalHotkeysState::Enabled;
                if let Some(hook) = self.global_hotkeys_hook
                    && let Err(err) = hook(enable)
                {
                    self.notify_error(err);
                    return Ok(());
                }
                self.global_hotkeys = next_state;
                if enable {
                    self.notify_cat("status-global-hotkeys-enabled", "Global hotkeys enabled");
                } else {
                    self.notify_cat("status-global-hotkeys-disabled", "Global hotkeys disabled");
                }
            }
            "app/export_problem_report" => {
                self.export_problem_report()?;
            }
            "mkv/import" => {
                crate::mkv_host::run_mkv_import_command(self)?;
            }
            _ => {
                let wake = self.wake_ctx.clone();
                let defer_clock_playback = !from_pending_queue
                    && matches!(
                        cmd_id,
                        "audio/play/selection"
                            | "audio/play/line"
                            | "audio/play/selection/before"
                            | "audio/play/selection/after"
                            | "audio/play/selection/begin"
                            | "audio/play/selection/end"
                            | "audio/play/to_end"
                            | "audio/play/toggle"
                            | "video/play"
                            | "video/play/line"
                            | "dialog/styling/play_video"
                            | "dialog/translation/play_video"
                    );
                if (!defer_clock_playback
                    && self.execute_transport_command(cmd_id, &FallbackClock)?)
                    || resample_source::try_handle_command(self, cmd_id)?
                    || dialogs_exec::try_run_dialog_command_with_ctx(self, cmd_id, wake.as_ref())?
                    || second_sub_bridge::try_run_second_sub_command(self, cmd_id)?
                    || visual_tools_bridge::try_run_visual_command(self, cmd_id)
                {
                    // Handled synchronously above.
                } else if defer_clock_playback {
                    // Defer clock-anchored play starts so `media_post_show` anchors against the frame clock.
                    self.shell.pending_commands.push(cmd_id.to_owned());
                } else {
                    let prev_pending_err = self.shell.pending_error.take();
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
                    if let Some(err) = self.shell.pending_error.take() {
                        return Err(AppError::Edit(err));
                    }
                    self.shell.pending_error = prev_pending_err;
                    if let Some(ref mut sec) = self.second_sub {
                        sec.set_active_line_filter(self.shell.grid.model.line_filter());
                    }
                    resample_source::sync_dialog_on_open(self);
                }
            }
        }
        Ok(())
    }

    fn duplicate_selected_with_frame_shift(
        &mut self,
        sel: &[usize],
        shift_frames: i32,
    ) -> Result<(), AppError> {
        let count = self
            .shell
            .doc
            .script()
            .events_section()
            .map_or(0, ass_core::EventsSection::event_count);
        let mut sorted_sel: Vec<usize> = sel.iter().copied().filter(|&i| i < count).collect();
        sorted_sel.sort_unstable();
        sorted_sel.dedup();
        if sorted_sel.is_empty() {
            return Ok(());
        }
        let (mut cmd, new_sel, new_active) = duplicate_selected_with_active(
            self.shell.doc.script(),
            &sorted_sel,
            self.shell.doc.active_line(),
        )
        .map_err(|e| AppError::Edit(e.to_string()))?;
        if shift_frames != 0 {
            let tc = self.active_video_timecodes();
            let shift_ev = |ev: &mut AssEvent| {
                let sf = tc.time_cs_to_frame(ev.start().as_cs(), keyframes::TimeType::Start);
                let ef = tc.time_cs_to_frame(ev.end().as_cs(), keyframes::TimeType::End);
                let (nsf, nef) = if shift_frames >= 0 {
                    let df = shift_frames.cast_unsigned();
                    (sf.saturating_add(df), ef.saturating_add(df))
                } else {
                    let df = shift_frames.unsigned_abs();
                    (sf.saturating_sub(df), ef.saturating_sub(df))
                };
                let new_start =
                    AssTime::from_cs(tc.frame_to_time_cs(nsf, keyframes::TimeType::Start));
                let new_end = AssTime::from_cs(tc.frame_to_time_cs(nef, keyframes::TimeType::End))
                    .max(new_start);
                ev.set_start(new_start);
                ev.set_end(new_end);
            };
            if let EditCommand::InsertEvents(ref mut items) = cmd {
                for (_, ev) in items.iter_mut() {
                    shift_ev(ev);
                }
            }
        }
        if !matches!(&cmd, EditCommand::Batch(v) if v.is_empty()) {
            let desc = match shift_frames.cmp(&0) {
                std::cmp::Ordering::Greater => "duplicate lines and shift forward",
                std::cmp::Ordering::Less => "duplicate lines and shift backward",
                std::cmp::Ordering::Equal => "duplicate lines",
            };
            let ct = if shift_frames != 0 {
                CommitType::ORDER.union(CommitType::TIMES)
            } else {
                CommitType::ORDER
            };
            self.commit_and_sync(desc, cmd, ct)?;
            self.shell.doc.set_selection_presorted(new_active, new_sel);
            self.shell.prune_and_sync_selection_to_visible();
            self.shell.grid.scroll_to_active();
            self.shell.editbox.invalidate_cache();
            self.sync_audio_selection_from_active_line();
        }
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    fn move_selected_visible_lines(&mut self, move_down: bool) -> Result<(), AppError> {
        let sel = self.shell.doc.selection().to_vec();
        let Some(full_order) = self
            .shell
            .grid
            .model
            .move_selection_permutation(move_down, &sel)
        else {
            return Ok(());
        };
        let wrapped = ass_core::wrap_move_command_preserving_folds(
            self.shell.doc.script(),
            EditCommand::PermuteEvents(full_order.clone()),
        );
        let old_active = self.shell.doc.active_line();
        let desc = if move_down {
            "move lines down"
        } else {
            "move lines up"
        };
        self.commit_and_sync(desc, wrapped, CommitType::ORDER)?;
        let mut new_sel = Vec::with_capacity(sel.len());
        for (new_raw, &old_raw) in full_order.iter().enumerate() {
            if sel.contains(&old_raw) {
                new_sel.push(new_raw);
            }
        }
        new_sel.sort_unstable();
        new_sel.dedup();
        let new_act = old_active
            .and_then(|oa| full_order.iter().position(|&src| src == oa))
            .or_else(|| new_sel.first().copied());
        self.shell.doc.set_selection(new_act, &new_sel);
        self.shell.prune_and_sync_selection_to_visible();
        Ok(())
    }

    fn split_selected_at_video_frame(
        &mut self,
        sel: &[usize],
        active: usize,
        after_frame: bool,
    ) -> Result<(), AppError> {
        let Some(frame) = self
            .shell
            .playback
            .as_ref()
            .map(playback::PlaybackController::current_frame)
        else {
            self.notify_cat("status-no-video-loaded", "No video loaded");
            return Ok(());
        };
        let tc = self.active_video_timecodes();
        let target_frame = if after_frame {
            frame.saturating_add(1)
        } else {
            frame
        };
        let split_time =
            AssTime::from_cs(tc.frame_to_time_cs(target_frame, keyframes::TimeType::Start));
        let Some(sec) = self.shell.doc.script().events_section() else {
            return Ok(());
        };
        let count = sec.event_count();
        let mut targets: Vec<usize> = sel.iter().copied().filter(|&i| i < count).collect();
        if targets.is_empty() && active < count {
            targets.push(active);
        }
        targets.sort_unstable();
        targets.dedup();
        let mut time_changes = Vec::new();
        let mut inserted_items = Vec::new();
        let mut inserted_count = 0usize;
        let mut first_new = None;
        for orig_idx in targets {
            let Some(ev) = sec.get_event(orig_idx) else {
                continue;
            };
            if split_time <= ev.start() || split_time >= ev.end() {
                continue;
            }
            time_changes.push(ass_core::EventTimeChange {
                index: orig_idx,
                before_start: ev.start(),
                before_end: ev.end(),
                after_start: ev.start(),
                after_end: split_time,
            });
            let mut second_half = ev.clone_with_new_id();
            let fold_plen = ass_core::extradata::event_extradata_prefix_len(second_half.text());
            if fold_plen > 0 {
                let body = second_half.text()[fold_plen..].to_owned();
                second_half.set_text(body);
            }
            second_half.set_start(split_time);
            second_half.set_end(ev.end());
            let insert_idx = orig_idx + 1 + inserted_count;
            if first_new.is_none() {
                first_new = Some(insert_idx);
            }
            inserted_items.push((insert_idx, second_half));
            inserted_count += 1;
        }
        if time_changes.is_empty() {
            self.notify_cat(
                "status-split-no-line-at-frame",
                "No selected line contains the current video frame.",
            );
            return Ok(());
        }
        let cmd = EditCommand::Batch(vec![
            EditCommand::ModifyEventTimes(time_changes),
            EditCommand::InsertEvents(inserted_items),
        ]);
        self.commit_and_sync(
            if after_frame {
                "split line after current video frame"
            } else {
                "split line before current video frame"
            },
            cmd,
            CommitType::ORDER.union(CommitType::TIMES),
        )?;
        if let Some(focus_row) = first_new {
            self.select_line(focus_row);
        }
        Ok(())
    }

    /// Persists the grid's current fold list into `[Aegisub Extradata]` (`_aegi_folddata`)
    /// and updates document selection if folding moved the active row.
    pub fn persist_folds_to_doc(&mut self) {
        if let Err(err) = self
            .shell
            .doc
            .sync_folds_to_script(self.shell.grid.model.folds())
        {
            let msg = self.fmt_msg(
                "err-persist-fold-state",
                &[("error", &err.to_string())],
                &format!("Failed to persist fold state: {err}"),
            );
            self.notify_error(msg);
        }
        let sel = self.shell.grid.model.selected_indices();
        let act = self.shell.grid.model.active_row();
        if let Err(err) = self.shell.doc.try_set_selection(act, &sel) {
            let msg = self.fmt_msg(
                "err-update-selection",
                &[("error", &err.to_string())],
                &format!("Failed to update selection: {err}"),
            );
            self.notify_error(msg);
        }
    }

    fn select_nearest_visible_after_removal(&mut self, first_sel: usize) {
        let rem = self
            .shell
            .doc
            .script()
            .events_section()
            .map_or(0, ass_core::EventsSection::event_count);
        if rem > 0 {
            let candidate = first_sel.min(rem - 1);
            let next_opt = if self.shell.grid.model.visible_index_of(candidate).is_some() {
                Some(candidate)
            } else {
                self.shell
                    .grid
                    .model
                    .next_visible_row(candidate)
                    .or_else(|| self.shell.grid.model.prev_visible_row(candidate))
            };
            if let Some(next) = next_opt {
                self.shell.doc.set_selection(Some(next), &[next]);
                self.shell.grid.model.set_selection(Some(next), &[next]);
            } else {
                self.shell.doc.set_selection(None, &[]);
                self.shell.grid.model.set_selection(None, &[]);
            }
        } else {
            self.shell.doc.set_selection(None, &[]);
            self.shell.grid.model.set_selection(None, &[]);
        }
        self.shell.editbox.invalidate_cache();
        self.sync_audio_selection_from_active_line();
    }

    pub(crate) fn apply_sort_preserving_folds_and_selection(
        &mut self,
        desc: &str,
        cmd: EditCommand,
        sel: &[usize],
    ) -> Result<(), AppError> {
        if matches!(&cmd, EditCommand::Batch(v) if v.is_empty()) {
            return Ok(());
        }
        let active_sid = self.shell.doc.active_line().and_then(|idx| {
            self.shell
                .doc
                .script()
                .events_section()?
                .get_event(idx)
                .map(AssEvent::stable_id)
        });
        let mut sel_sids = Vec::with_capacity(sel.len());
        if let Some(sec) = self.shell.doc.script().events_section() {
            for &idx in sel {
                if let Some(ev) = sec.get_event(idx) {
                    sel_sids.push(ev.stable_id());
                }
            }
        }
        let wrapped = ass_core::wrap_permute_command_preserving_folds(self.shell.doc.script(), cmd);
        self.commit_and_sync(desc, wrapped, CommitType::ORDER)?;
        if active_sid.is_none() && sel_sids.is_empty() {
            return Ok(());
        }
        let mut new_active = None;
        let mut new_sel = Vec::with_capacity(sel_sids.len());
        if let Some(sec) = self.shell.doc.script().events_section() {
            if sel_sids.len() <= 8 {
                for (i, ev) in sec.events().enumerate() {
                    let sid = ev.stable_id();
                    if active_sid == Some(sid) {
                        new_active = Some(i);
                    }
                    if sel_sids.contains(&sid) {
                        new_sel.push(i);
                    }
                }
            } else {
                let sid_set: std::collections::HashSet<u64> = sel_sids.into_iter().collect();
                for (i, ev) in sec.events().enumerate() {
                    let sid = ev.stable_id();
                    if active_sid == Some(sid) {
                        new_active = Some(i);
                    }
                    if sid_set.contains(&sid) {
                        new_sel.push(i);
                    }
                }
            }
        }
        if new_active.is_some() || !new_sel.is_empty() {
            self.shell.doc.set_selection_presorted(new_active, new_sel);
            self.shell.prune_and_sync_selection_to_visible();
            self.shell.editbox.invalidate_cache();
            self.sync_audio_selection_from_active_line();
        }
        Ok(())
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
        self.apply_tpp_selected(opts, false)
    }

    /// Runs `ass_tools::timing_post_process_selected` over all rows or selected rows only,
    /// recording `KeyframeSnapped` provenance and skipping empty edits (`#69`).
    pub fn apply_tpp_selected(
        &mut self,
        opts: TppOptions<'_>,
        selected_only: bool,
    ) -> Result<(), AppError> {
        let sel_set: Option<BTreeSet<usize>> = if selected_only {
            let s: BTreeSet<usize> = self.shell.doc.selection().iter().copied().collect();
            if s.is_empty() {
                return Ok(());
            }
            Some(s)
        } else {
            None
        };
        let kf_cs_list = opts.keyframes.map(|k| k.keyframes_cs);
        let cmd = timing_post_process_selected(self.shell.doc.script(), opts, sel_set.as_ref());
        let is_empty = match &cmd {
            EditCommand::Batch(v) => v.is_empty(),
            EditCommand::ModifyEventTimes(v) => v.is_empty(),
            _ => false,
        };
        if is_empty {
            return Ok(());
        }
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
        let commit_type = match effective_opts.field {
            ass_tools::SearchField::Text => CommitType::TEXT,
            ass_tools::SearchField::Style
            | ass_tools::SearchField::Actor
            | ass_tools::SearchField::Effect => CommitType::TEXT.union(CommitType::STYLES),
        };
        let (cmd, count) = find_and_replace_filtering(
            self.shell.doc.script(),
            effective_opts,
            self.shell.dialogs.find_skip_comments,
        )
        .map_err(|e| AppError::Edit(e.to_string()))?;
        if count > 0 {
            self.commit_and_sync("find and replace", cmd, commit_type)?;
        }
        Ok(count)
    }

    /// Runs `ass_tools::select_lines` and updates active selection (respecting active filters/folds, B31).
    pub fn apply_select_lines(&mut self, opts: SelectLinesOptions<'_>) -> Result<usize, AppError> {
        let cur: BTreeSet<usize> = self.shell.doc.selection().iter().copied().collect();
        let matched = select_lines(self.shell.doc.script(), &cur, opts)
            .map_err(|e| AppError::Edit(e.to_string()))?;
        let vec_sel: Vec<usize> = if let Some(vis) = self.shell.grid.model.visible_slice() {
            matched
                .into_iter()
                .filter(|r| vis.binary_search(r).is_ok())
                .collect()
        } else {
            matched.into_iter().collect()
        };
        let active = vec_sel.first().copied();
        self.shell.doc.set_selection(active, &vec_sel);
        self.shell.grid.model.set_selection(active, &vec_sel);
        self.shell.editbox.invalidate_cache();
        self.sync_audio_selection_from_active_line();
        Ok(vec_sel.len())
    }

    /// Resample for the active video layout, including the resolution-mismatch route.
    pub fn apply_resample(&mut self, opts: &ResampleOptions) -> Result<(), AppError> {
        self.apply_resample_with_source_matrix(opts, None)
    }

    /// Same renderer-aware resample with the source matrix from the dialog.
    pub fn apply_resample_with_source_matrix(
        &mut self,
        opts: &ResampleOptions,
        source_ycbcr_matrix: Option<&str>,
    ) -> Result<(), AppError> {
        self.apply_resample_with_display_layout(opts, source_ycbcr_matrix, None)
    }

    fn apply_resample_with_display_layout(
        &mut self,
        opts: &ResampleOptions,
        source_ycbcr_matrix: Option<&str>,
        display_layout: Option<(u32, u32)>,
    ) -> Result<(), AppError> {
        let script = self.shell.doc.script();
        let plan = match display_layout {
            Some(layout) => ass_tools::resample_resolution_for_video_with_display_layout(
                script,
                opts,
                source_ycbcr_matrix,
                layout,
            ),
            None => resample_resolution_for_video(script, opts, source_ycbcr_matrix),
        }
        .map_err(|e| {
            if matches!(e, ass_tools::ToolsError::InvalidManualCanvas)
                && let Some(message) = self.shell.catalog.get("error-resample-manual-canvas")
            {
                return AppError::Edit(message.to_owned());
            }
            AppError::Edit(e.to_string())
        })?;
        self.commit_and_sync("resample resolution", plan.command, CommitType::EVERYTHING)?;
        if plan.unscaled_templates {
            let key = "notice-resample-templates";
            let warning = self.shell.catalog.get(key).unwrap_or(key).to_owned();
            self.push_log_line(format!("WARN  {warning}"));
            if let Some(msg) = self.notice.as_mut() {
                msg.push('\n');
                msg.push_str(&warning);
            } else {
                self.notice = Some(warning);
            }
        }
        Ok(())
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
        } else if commit_type == CommitType::TIMES.union(CommitType::TEXT) {
            self.sync_times_and_text_from_doc();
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
        if !self.shell.loaded_keyframes.is_empty() {
            self.shell.loaded_keyframes.clone()
        } else if self.shell.playback.is_some() {
            self.video.keyframes().to_vec()
        } else {
            Vec::new()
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
            self.notify_cat("status-no-video-loaded", "No video loaded");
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
            self.notify_cat("status-no-video-loaded", "No video loaded");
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

    fn commit_audio_karaoke_and_selection(&mut self, active: usize) -> Result<(), AppError> {
        if self.shell.audio.karaoke_mode {
            let orig_text = self
                .shell
                .doc
                .effective_event_text(active)
                .map(str::to_owned);
            if let Some(orig) = orig_text
                && let Some(ref mut k) = self.shell.karaoke
                && k.is_dirty()
                && let Some(cmd) = k.commit(&orig)
            {
                let ct = if matches!(cmd, EditCommand::ModifyEventText { .. }) {
                    CommitType::TEXT
                } else {
                    CommitType::TEXT.union(CommitType::TIMES)
                };
                self.commit_and_sync("karaoke timing", cmd, ct)?;
            }
        }
        self.commit_audio_selection(active)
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

    /// Invalidates both the cached audio inactive-span query key and the `"All"` mode interval
    /// index so document switches, recoveries, and structural/timing edits never serve stale spans.
    #[inline]
    pub(crate) const fn invalidate_audio_inactive_cache(&mut self) {
        self.last_audio_inactive_key = None;
        self.audio_inactive_index.invalidate();
    }

    #[allow(clippy::too_many_lines)]
    fn sync_audio_snap_and_spans(&mut self) {
        // Keep audio snap prefs synced cheaply and cache inactive spans keyed by
        // `(is_second, doc_instance_id, doc_non_text_rev, active_opt, mode, inc_comments, row_count, vis_start, vis_end)`
        // so idle frames and same-line text amends never scan rows, while Preferences, document
        // switches/recoveries, and direct `Comment` edits take effect immediately (`W18-UI-10`,
        // `Opus #14`, `H-18`).
        self.shell.audio.auto_snap_keyframes = self.shell.settings.audio.auto_snap_keyframes;
        self.shell.audio.snap_to_lines = self.shell.settings.audio.snap_to_lines;
        self.shell.audio.snap_distance_px = self.shell.settings.audio.snap_distance_px as f32;
        let is_second = second_sub_bridge::edit_target_is_second(self);
        let (doc_instance_id, active_opt, doc_non_text_rev, row_count) =
            if is_second && let Some(ref sec) = self.second_sub {
                (
                    sec.doc.instance_id(),
                    sec.doc.active_line(),
                    sec.doc.non_text_revision(),
                    sec.doc
                        .script()
                        .events_section()
                        .map_or(0, ass_core::EventsSection::event_count),
                )
            } else {
                (
                    self.shell.doc.instance_id(),
                    self.shell.doc.active_line(),
                    self.shell.doc.non_text_revision(),
                    self.shell
                        .doc
                        .script()
                        .events_section()
                        .map_or(0, ass_core::EventsSection::event_count),
                )
            };
        let mode = self.shell.audio.inactive_lines_mode.min(3);
        let inc_comments = self.shell.audio.include_commented_inactive;
        let (vis_start_ms, vis_end_ms) = if mode == 3 {
            let r = self.shell.audio.viewport.visible_range_ms();
            (r.start_ms, r.end_ms)
        } else {
            (0, 0)
        };
        let key = AudioInactiveKey {
            is_second,
            doc_instance_id,
            non_text_rev: doc_non_text_rev,
            active_line: active_opt,
            mode,
            inc_comments,
            row_count,
            vis_start_ms,
            vis_end_ms,
        };
        if self.last_audio_inactive_key == Some(key) {
            return;
        }
        self.shell.audio.inactive_spans.clear();
        if mode == 0 || row_count == 0 {
            self.last_audio_inactive_key = Some(key);
            return;
        }
        match mode {
            1 | 2 => {
                let row_meta = |idx: usize| -> Option<(bool, i64, i64)> {
                    if is_second {
                        let ev = self
                            .second_sub
                            .as_ref()?
                            .doc
                            .script()
                            .events_section()?
                            .get_event(idx)?;
                        Some((
                            ev.kind() == EventKind::Comment,
                            i64::from(ev.start().as_cs()) * 10,
                            i64::from(ev.end().as_cs()) * 10,
                        ))
                    } else {
                        let ev = self.shell.doc.script().events_section()?.get_event(idx)?;
                        Some((
                            ev.kind() == EventKind::Comment,
                            i64::from(ev.start().as_cs()) * 10,
                            i64::from(ev.end().as_cs()) * 10,
                        ))
                    }
                };
                if let Some(active_idx) = active_opt.filter(|&i| i < row_count) {
                    for prev_i in (0..active_idx).rev() {
                        if let Some((is_comment, start_ms, end_ms)) = row_meta(prev_i)
                            && (inc_comments || !is_comment)
                        {
                            self.shell
                                .audio
                                .inactive_spans
                                .push(timing_controller::TimeRangeMs { start_ms, end_ms });
                            break;
                        }
                    }
                    if mode == 2 {
                        for next_i in (active_idx + 1)..row_count {
                            if let Some((is_comment, start_ms, end_ms)) = row_meta(next_i)
                                && (inc_comments || !is_comment)
                            {
                                self.shell
                                    .audio
                                    .inactive_spans
                                    .push(timing_controller::TimeRangeMs { start_ms, end_ms });
                                break;
                            }
                        }
                    }
                }
            }
            _ => {
                let idx_key = AudioSpanIndexKey {
                    is_second,
                    doc_instance_id,
                    non_text_rev: doc_non_text_rev,
                    row_count,
                };
                if self.audio_inactive_index.key != Some(idx_key) {
                    let script = if is_second && let Some(ref sec) = self.second_sub {
                        sec.doc.script()
                    } else {
                        self.shell.doc.script()
                    };
                    self.audio_inactive_index.rebuild(idx_key, script);
                }
                let _ = self.audio_inactive_index.query(
                    vis_start_ms,
                    vis_end_ms,
                    active_opt,
                    inc_comments,
                    &mut self.shell.audio.inactive_spans,
                );
            }
        }
        self.last_audio_inactive_key = Some(key);
    }

    /// Renders one complete application frame into `ui` and processes drag-and-drop + prompts.
    /// Canonical display title (`"HLouisSub Beta 18"`) derived from the single app name/version constants.
    #[must_use]
    pub fn app_display_title() -> String {
        format!(
            "{} {}",
            ui_shell::AppShell::APP_NAME,
            ui_shell::AppShell::APP_VERSION_LABEL
        )
    }

    /// Returns `true` when the active UI theme is dark (for native titlebar dark/light sync).
    #[must_use]
    pub fn is_dark_theme(&self) -> bool {
        self.shell.is_dark_theme()
    }

    pub fn show(&mut self, ui: &mut Ui, clock: &dyn Clock) {
        self.wake_ctx = Some(ui.ctx().clone());
        let frame_now_ns = clock.now_ns();
        if self
            .pending_post_open
            .as_ref()
            .is_some_and(|p| p.frame_rendered)
        {
            self.flush_pending_post_open();
        }
        self.media_pre_show(clock);
        self.sync_audio_pre_show();
        self.sync_audio_snap_and_spans();
        let active_idx = self.shell.doc.active_line().unwrap_or(0);
        if !self.spell_sync.wakeup_registered {
            let wake = ui.ctx().clone();
            let findings = self.spellcheck.last_wakeup_had_findings_flag();
            let displayed = std::sync::Arc::clone(&self.spell_sync.any_underlines_displayed);
            self.spellcheck
                .set_on_results_ready(Some(std::sync::Arc::new(move || {
                    if findings.load(std::sync::atomic::Ordering::Acquire)
                        || displayed.load(std::sync::atomic::Ordering::Acquire)
                    {
                        wake.request_repaint();
                    }
                })));
            self.spell_sync.wakeup_registered = true;
        }
        self.sync_spellcheck(active_idx, frame_now_ns);
        if self.spell_sync.needs_immediate_repaint() {
            ui.ctx().request_repaint();
        } else if let Some(wait) = self.spell_sync.next_debounce_wait(frame_now_ns) {
            ui.ctx().request_repaint_after(wait);
        }
        visual_tools_bridge::sync_video_overlay_from_doc(self);
        second_sub_bridge::sync_pre_show(self);
        sign_tracker_host::poll_sign_tracker_job(self, Some(ui.ctx()));
        automation_bridge::ensure_wakeup(self, ui.ctx());
        if let Err(err) = automation_bridge::poll_running_macro(self) {
            self.notify_error(err.to_string());
        }
        resample_source::sync_dialog_on_open(self);
        file_menu::refresh_microdvd_prompt(self);
        let now_mins = self.resolve_local_now_minutes();
        self.shell.local_now_minutes = now_mins;
        self.shell.prefs_dialog.now_minutes = now_mins;
        self.sync_editbox_dialogs_pre_show();
        let _ = self.clear_close_blocked_status_when_free();
        self.show_shell_with_bridges(ui, clock);
        self.shell.external_modal_open = false;
        self.process_editbox_dialogs_post_show(ui.ctx());
        second_sub_bridge::process_post_show(self);
        visual_tools_bridge::process_pending_visual_events(self);
        dialogs_extra_bridge::process_pending_extra_actions(self);
        if self.shell.automation_menu_opened_this_frame {
            automation_bridge::on_automation_menu_open(self);
        }
        if self.shell.dialogs.open != Some(ActiveDialog::Preferences) {
            self.poll_persist_ui_state(frame_now_ns);
        }

        self.clear_cancelled_continuations();
        let dropped = std::mem::take(&mut self.shell.dropped_files);
        let ctx = ui.ctx().clone();
        if !dropped.is_empty() && !self.has_open_modal_dialog() {
            self.handle_dropped_files(dropped, &ctx);
        }
        self.media_post_show(&ctx, clock);
        self.show_modal_prompts(&ctx);
        if self.clear_close_blocked_status_when_free() {
            ctx.request_repaint();
        }
        if let Some(ref mut pending) = self.pending_post_open {
            pending.frame_rendered = true;
            ctx.request_repaint();
        }
    }

    fn sync_editbox_dialogs_pre_show(&mut self) {
        self.shell.editbox.external_help_open = self.shell.dialogs.open_help.is_some();
        if self.shell.editbox.color_dialog_eyedropper_active() {
            self.shell.video.eyedropper_active = true;
            self.color_eyedropper_owner = ColorEyedropperOwner::SelectColorDialog;
        } else if self.color_eyedropper_owner == ColorEyedropperOwner::SelectColorDialog {
            self.shell.video.eyedropper_active = false;
            self.color_eyedropper_owner = ColorEyedropperOwner::None;
        }
    }

    fn process_editbox_dialogs_post_show(&mut self, ctx: &egui::Context) {
        if self.shell.editbox.take_open_help_request() {
            self.shell.dialogs.open_help = Some(ui_dialogs::HelpTopic::Overview);
        }
        let owned = self.color_eyedropper_owner == ColorEyedropperOwner::SelectColorDialog;
        if !self.shell.editbox.color_dialog_eyedropper_active() {
            if owned {
                self.shell.video.eyedropper_active = false;
                self.color_eyedropper_owner = ColorEyedropperOwner::None;
            }
            return;
        }
        let Some(pick) = self.shell.video.last_eyedropper_pick.take() else {
            if owned && !self.shell.video.eyedropper_active {
                self.shell.editbox.set_color_dialog_eyedropper_active(false);
                self.color_eyedropper_owner = ColorEyedropperOwner::None;
            }
            return;
        };
        let rgb = [pick.rgba[0], pick.rgba[1], pick.rgba[2]];
        let edit_sec = second_sub_bridge::edit_target_is_second(self);
        let applied = if edit_sec {
            self.second_sub.as_mut().is_some_and(|sec| {
                self.shell
                    .editbox
                    .apply_color_dialog_eyedropper_rgba(rgb, &mut sec.doc)
            })
        } else {
            self.shell
                .editbox
                .apply_color_dialog_eyedropper_rgba(rgb, &mut self.shell.doc)
        };
        self.shell.video.eyedropper_active = false;
        self.color_eyedropper_owner = ColorEyedropperOwner::None;
        if applied {
            self.shell.editbox.invalidate_cache();
            self.spell_sync.reset_keys();
            if edit_sec {
                if let Some(ref mut sec) = self.second_sub
                    && let Some(row) = sec.doc.active_line()
                {
                    sec.update_second_row(row);
                }
                if second_sub_bridge::video_target_is_second(self) {
                    self.transport.invalidate();
                }
            } else if let Some(act) = self.shell.doc.active_line()
                && let Some(ev) = self
                    .shell
                    .doc
                    .script()
                    .events_section()
                    .and_then(|s| s.get_event(act))
            {
                let txt = self
                    .shell
                    .doc
                    .effective_event_text(act)
                    .unwrap_or_else(|| ev.text());
                self.shell.grid.sync_row_text_only(act, ev, txt);
            }
            ctx.request_repaint();
        }
    }

    fn show_shell_with_bridges(&mut self, ui: &mut Ui, clock: &dyn Clock) {
        if ui.ctx().input(|i| i.pointer.secondary_clicked()) {
            self.refresh_clipboard_from_host();
        }
        let is_export_open = matches!(self.shell.dialogs.open, Some(ActiveDialog::Export));
        if is_export_open {
            automation_bridge::ensure_loaded(self);
            automation_bridge::sync_ui_state(self);
        }
        let kara_run_doctor_first = self.shell.dialogs.kara_run_doctor_first;
        let kara_keep_templates = self.shell.dialogs.kara_keep_templates;
        let kara_video_ctx = if is_export_open {
            dialogs_exec::build_kara_templater_video_ctx(self)
        } else {
            None
        };
        let auto_video_ctx = if is_export_open {
            automation_bridge::build_video_context(self)
        } else {
            None
        };
        let auto_paths = if is_export_open {
            Some(automation_bridge::path_context_for_app(
                self.current_path.as_ref(),
                self.video_path.as_ref(),
                self.audio_path.as_ref(),
            ))
        } else {
            None
        };
        let vid_adapter = VideoSupplierAdapter(self.video.as_ref());
        let aud_adapter = self.audio.as_deref().map(AudioColumnAdapter);
        let aud_ref: Option<&dyn ui_audio::AudioColumnProvider> = aud_adapter
            .as_ref()
            .map(|a| a as &dyn ui_audio::AudioColumnProvider);
        let style_preview = style_manager_bridge::SubtitleRendererPreview(self.renderer.as_ref());
        let font_bridge = dialogs_extra_bridge::FontProviderBridge(self.fonts.as_ref());
        self.shell.external_modal_open = self.notice.is_some()
            || self.first_run_import.prompt_open
            || self.has_link_prompt()
            || self.second_sub_close_prompt_open
            || self.close_prompt_open;
        let fonts_ref = self.fonts.as_ref();
        let auto_host = &self.automation.host;
        let mut run_kt = |target: &mut ScriptFile| -> Result<(), String> {
            dialogs_exec::run_karaoke_templater_on_script(
                target,
                fonts_ref,
                kara_video_ctx.clone(),
                kara_run_doctor_first,
                kara_keep_templates,
            )
            .map(|_| ())
        };
        let mut run_auto_filter =
            |filter_id: &str, target: &mut ScriptFile| -> Result<(), String> {
                let ctx = automation4::MacroRunContext {
                    video: auto_video_ctx.as_ref(),
                    text_extents: Some(std::rc::Rc::new(text_extents::app_text_extents(target))),
                    paths: auto_paths.clone(),
                    cancel_flag: None,
                };
                let outcome = auto_host
                    .run_filter_with_context(filter_id, target, None, ctx)
                    .map_err(|e| e.to_string())?;
                *target = outcome.script;
                Ok(())
            };
        let export_runners = ui_dialogs_extra::ExportFilterRunners {
            run_karaoke_template: Some(&mut run_kt),
            run_automation_filter: Some(&mut run_auto_filter),
        };
        let pre_commit = self.shell.doc.commit_id();
        let pre_has_redo = self.shell.doc.has_redo_entries();
        self.shell.show_with_providers_second_sub_and_export(
            ui,
            Some(&vid_adapter),
            aud_ref,
            Some(&style_preview),
            Some(&font_bridge),
            self.second_sub.as_mut(),
            export_runners,
            clock,
        );
        if self.shell.doc.commit_id() != pre_commit
            && pre_has_redo
            && !self.shell.doc.has_redo_entries()
        {
            self.stage1_tracker.clear_redo();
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
        self.stage1_tracker.clear_redo();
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
        } else if self.close_prompt_open {
            self.show_close_prompt(ctx);
        } else if self.second_sub_close_prompt_open {
            self.show_second_sub_close_prompt(ctx);
        } else if self.first_run_import.prompt_open {
            self.show_first_run_import_modal(ctx, &close_label, &pal);
        } else if self.has_link_prompt() {
            self.show_remembered_video_dialog(ctx);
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
                let ok_clicked = ui_theme::dialog_footer_buttons(ui, [(&ok_lbl, true, true)])[0];
                let no_focus = !ui.ctx().memory(|m| m.focused().is_some());
                let enter_or_esc = if ui.is_enabled() {
                    ui.input_mut(|i| {
                        i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)
                            || (no_focus && i.consume_key(egui::Modifiers::NONE, egui::Key::Enter))
                    })
                } else {
                    false
                };
                if ok_clicked || enter_or_esc {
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
                let [imp_clicked, skip_clicked] = ui_theme::dialog_footer_buttons(
                    ui,
                    [(&import_lbl, true, true), (&skip_lbl, true, false)],
                );
                let esc = ui.is_enabled()
                    && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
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
        allow_discard: bool,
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
                let save = (save_lbl, true, true);
                let cancel = (cancel_lbl, true, false);
                let [save_c, disc_c, canc_c] = if allow_discard {
                    ui_theme::dialog_footer_buttons(ui, [save, (discard_lbl, true, false), cancel])
                } else {
                    let [s, c] = ui_theme::dialog_footer_buttons(ui, [save, cancel]);
                    [s, false, c]
                };
                let esc = ui.is_enabled()
                    && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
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
        let switching = self.pending_second_sub_action
            == Some(second_sub_bridge::PendingSecondSubAction::ReferenceOnly);
        let msg = if switching {
            self.shell
                .format_catalog("dlg-second-reference-msg", &[("name", sec_name)], || {
                    format!("Save changes to '{sec_name}' before switching to reference only?")
                })
        } else {
            self.shell
                .format_catalog("dlg-second-close-msg", &[("name", sec_name)], || {
                    format!("Save changes to '{sec_name}' before closing?")
                })
        };
        let choice = self.show_unsaved_decision_modal(
            ctx,
            egui::Id::unique("hlouis_second_sub_close_modal"),
            title,
            &msg,
            egui::Vec2::new(420.0, 170.0),
            !switching,
        );
        match choice {
            UnsavedModalChoice::Save => {
                self.second_sub_close_prompt_open = false;
                // Keep the action visible while Save As chooses its allowed formats.
                let result = self.save_second_subtitle_or_save_as();
                let act = self
                    .pending_second_sub_action
                    .take()
                    .unwrap_or(second_sub_bridge::PendingSecondSubAction::Close);
                match result {
                    Ok(true) => {
                        self.pending_second_sub_action = Some(act);
                        self.complete_pending_second_sub_action();
                    }
                    Ok(false) => {
                        if self.shell.file_menu.modal.is_some() {
                            self.pending_non_ass_continuation =
                                Some(LossySaveContinuation::SecondSubAction(act));
                        }
                    }
                    Err(AppError::UnmappableEncoding { .. }) => {
                        self.pending_lossy_continuation =
                            Some(LossySaveContinuation::SecondSubAction(act));
                    }
                    Err(AppError::Document(msg)) if switching => self.notify_error(msg),
                    Err(e) => {
                        if self.notice.is_none() {
                            self.notify_error(format!("Save second subtitle failed: {e}"));
                        }
                    }
                }
            }
            UnsavedModalChoice::Discard => {
                self.complete_pending_second_sub_action();
            }
            UnsavedModalChoice::Cancel => {
                self.second_sub_close_prompt_open = false;
                self.pending_second_sub_action = None;
            }
            UnsavedModalChoice::None => {}
        }
    }

    fn show_remembered_video_dialog(&mut self, ctx: &egui::Context) {
        let mut open_it = false;
        let mut dismiss = false;
        let link_display = self.link_prompt_paths();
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
            .unwrap_or("Open linked files?")
            .to_owned();
        let msg = self
            .shell
            .catalog
            .get("dlg-remembered-video-msg")
            .unwrap_or("Open the following files linked to this subtitle?")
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
            egui::Vec2::new(510.0, 270.0),
            false,
            &pal,
            |ui| {
                ui.add_space(4.0);
                ui.vertical_centered(|ui| {
                    ui.label(egui::RichText::new(msg).size(13.5));
                    ui.add_space(4.0);
                    egui::ScrollArea::vertical()
                        .max_height((ui.available_height() - 50.).max(36.))
                        .show(ui, |ui| {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(link_display)
                                        .size(13.)
                                        .strong()
                                        .color(accent),
                                )
                                .wrap(),
                            );
                        });
                });
                let [yes_c, no_c] = ui_theme::dialog_footer_buttons(
                    ui,
                    [(&yes_lbl, true, true), (&no_lbl, true, false)],
                );
                let no_focus = !ui.ctx().memory(|m| m.focused().is_some());
                let (esc, enter) = if ui.is_enabled() {
                    ui.input_mut(|i| {
                        (
                            i.consume_key(egui::Modifiers::NONE, egui::Key::Escape),
                            no_focus && i.consume_key(egui::Modifiers::NONE, egui::Key::Enter),
                        )
                    })
                } else {
                    (false, false)
                };
                if yes_c || enter {
                    open_it = true;
                } else if no_c || esc {
                    dismiss = true;
                }
            },
        );
        if open_it {
            let mut errors = Vec::new();
            self.open_pending_links(ctx, &mut errors);
            self.report_link_errors(&errors);
        } else if dismiss || closed_x {
            self.clear_pending_project_video();
        }
    }

    fn format_unsaved_close_message(&self, main_dirty: bool, second_dirty: bool) -> String {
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
        prompt_msg
    }

    fn show_close_prompt(&mut self, ctx: &egui::Context) {
        let main_dirty = self.shell.doc.is_dirty()
            || self.shell.editbox.has_pending_time_edit()
            || self
                .shell
                .karaoke
                .as_ref()
                .is_some_and(ui_audio::KaraokeTimingController::is_dirty);
        let second_dirty = self
            .second_sub
            .as_ref()
            .is_some_and(second_sub_bridge::second_sub_has_unsaved_changes);
        let prompt_msg = self.format_unsaved_close_message(main_dirty, second_dirty);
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
            true,
        );
        match choice {
            UnsavedModalChoice::Save => {
                self.close_prompt_open = false;
                if main_dirty {
                    if let Err(e) = self.commit_pending_karaoke_if_dirty() {
                        self.notify_error(format!("Save failed: {e}"));
                        return;
                    }
                    match self.save_or_save_as() {
                        Ok(true) => {}
                        Ok(false) => {
                            if self.shell.file_menu.modal.is_some() {
                                self.pending_non_ass_continuation =
                                    Some(LossySaveContinuation::CloseWindow);
                            }
                            return;
                        }
                        Err(AppError::UnmappableEncoding { .. }) => {
                            self.pending_lossy_continuation =
                                Some(LossySaveContinuation::CloseWindow);
                            return;
                        }
                        Err(e) => {
                            if self.notice.is_none() {
                                self.notify_error(format!("Save failed: {e}"));
                            }
                            return;
                        }
                    }
                }
                if second_dirty {
                    match self.save_second_subtitle_or_save_as() {
                        Ok(true) => {}
                        Ok(false) => {
                            if self.shell.file_menu.modal.is_some() {
                                self.pending_non_ass_continuation =
                                    Some(LossySaveContinuation::CloseWindow);
                            }
                            return;
                        }
                        Err(AppError::UnmappableEncoding { .. }) => {
                            self.pending_lossy_continuation =
                                Some(LossySaveContinuation::CloseWindow);
                            return;
                        }
                        Err(e) => {
                            if self.notice.is_none() {
                                self.notify_error(format!("Save second subtitle failed: {e}"));
                            }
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
    let b_len = before_evs.len();
    let a_len = after_evs.len();
    let mut prefix = 0usize;
    while prefix < b_len && prefix < a_len && before_evs[prefix] == after_evs[prefix] {
        prefix += 1;
    }
    let mut b_end = b_len;
    let mut a_end = a_len;
    while b_end > prefix && a_end > prefix && before_evs[b_end - 1] == after_evs[a_end - 1] {
        b_end -= 1;
        a_end -= 1;
    }
    let b_mid = b_end - prefix;
    let a_mid = a_end - prefix;
    let common_mid = b_mid.min(a_mid);
    let mut cmds = Vec::new();
    for offset in 0..common_mid {
        let i = prefix + offset;
        if before_evs[i] != after_evs[i] {
            cmds.push(EditCommand::ModifyEvent {
                index: i,
                before: Box::new(before_evs[i].clone()),
                after: Box::new(after_evs[i].clone()),
            });
        }
    }
    if b_mid > a_mid {
        let removed: Vec<(usize, AssEvent)> = (prefix + common_mid..b_end)
            .map(|i| (i, before_evs[i].clone()))
            .collect();
        cmds.push(EditCommand::DeleteEvents(removed));
    } else if a_mid > b_mid {
        let inserted: Vec<(usize, AssEvent)> = (prefix + common_mid..a_end)
            .map(|i| (i, after_evs[i].clone()))
            .collect();
        cmds.push(EditCommand::InsertEvents(inserted));
    }
    if cmds.is_empty() {
        None
    } else {
        Some(EditCommand::Batch(cmds))
    }
}

impl EditorApp {
    /// Updates the video provider's decoded frame cache RAM budget from `settings.video.frame_cache_max_mb`.
    pub fn sync_frame_cache_budget(&mut self) {
        let mb = self.shell.settings.video.frame_cache_max_mb.clamp(32, 4096);
        self.video.set_frame_cache_max_mb(mb);
    }

    /// Replaces the active video provider, resetting/restarting background scene detection cleanly.
    pub fn attach_video_provider(
        &mut self,
        video: Box<dyn VideoProvider>,
        video_path: Option<PathBuf>,
    ) {
        self.stop_playback();
        self.scene_detect.cancel();
        sign_tracker_host::reset_for_video_change(self);
        self.video = video;
        self.sync_frame_cache_budget();
        self.video_path = video_path;
        self.transport.clear_startup_project_seek();
        self.transport.video_opened_for_document = self
            .video_path
            .as_ref()
            .map(|_| self.shell.doc.instance_id());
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
        self.transport.manual_rotation_override = false;
        self.apply_auto_display_rotation(self.video.display_rotation_deg());
        let (num, den) = self.video.sample_aspect_ratio();
        self.shell.set_video_sar(num, den);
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

    /// Syncs `shell.scene_detect_status` with the active/completed [`SceneDetectController`] state.
    pub fn sync_scene_detect_ui_status(&mut self) {
        if self.scene_detect.is_running() {
            self.shell.scene_detect_status =
                ui_shell::SceneDetectUiStatus::Running(self.scene_detect.progress_pct());
        } else if self.scene_detect.is_completed() {
            self.shell.scene_detect_status = ui_shell::SceneDetectUiStatus::Completed;
        }
    }

    /// Enables or disables background scene detection. When off, cancels immediately with zero cost.
    pub fn set_scene_detection_enabled(&mut self, enabled: bool) {
        self.shell.settings.video.scene_detection = enabled;
        if enabled {
            self.maybe_start_scene_detection();
        } else {
            let was_running = self.scene_detect.is_running();
            let pct = self.scene_detect.progress_pct();
            self.scene_detect.cancel();
            self.shell.scene_detect_status = if was_running {
                ui_shell::SceneDetectUiStatus::Stopped(pct)
            } else {
                ui_shell::SceneDetectUiStatus::Hidden
            };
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
            self.sync_scene_detect_ui_status();
            return;
        }
        // 1. Check on-disk cache first (instant hit, zero decode).
        if let Some(ref key) = cache_key
            && self.scene_detect.try_load_cache(key)
        {
            let kfs = self.scene_detect.keyframes().to_vec();
            self.apply_detected_keyframes(&kfs);
            self.sync_scene_detect_ui_status();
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
        let total_frames = self.video.frame_count();
        let consumer = self.scene_detect.prepare_verifier_consumer_with_total(
            cache_key.clone(),
            fps,
            total_frames,
        );
        if self.video.attach_scene_consumer(consumer) {
            self.sync_scene_detect_ui_status();
            return;
        }
        // 3. Fallback: low-priority background pass through the scene-detect worker.
        if let Some(source) = self.video.scene_detect_source() {
            let hit = self.scene_detect.start_with_source(source, cache_key, fps);
            if hit {
                let kfs = self.scene_detect.keyframes().to_vec();
                self.apply_detected_keyframes(&kfs);
            }
            self.sync_scene_detect_ui_status();
        } else {
            self.poll_scene_detection();
            self.scene_detect.cancel();
            self.shell.scene_detect_status = ui_shell::SceneDetectUiStatus::Hidden;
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
        let prev_pct = self.scene_detect.progress_pct();
        let (updated, err) = self.scene_detect.poll();
        let had_err = err.is_some();
        if let Some(msg) = err {
            self.notify_error(format!("Scene detection: {msg}"));
        }
        if updated {
            let kfs = self.scene_detect.keyframes().to_vec();
            self.apply_detected_keyframes(&kfs);
        }
        if self.scene_detect.is_running() {
            self.shell.scene_detect_status =
                ui_shell::SceneDetectUiStatus::Running(self.scene_detect.progress_pct());
        } else if self.scene_detect.is_completed() {
            self.shell.scene_detect_status = ui_shell::SceneDetectUiStatus::Completed;
        } else if had_err {
            self.shell.scene_detect_status = ui_shell::SceneDetectUiStatus::Stopped(prev_pct);
        } else {
            self.shell.scene_detect_status = ui_shell::SceneDetectUiStatus::Hidden;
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
        self.shell.video_details.keyframe_count = kfs.len();
        self.refresh_markers(kfs, &tc);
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

    #[allow(clippy::too_many_lines)]
    fn default_align_options_for_active(&self, active: usize) -> align_to_video::AlignOptions {
        let script = self.shell.doc.script();
        let props = script_props::ScriptProperties::from_script(script);
        let play_res_x = if props.play_res_x == 0 {
            384
        } else {
            props.play_res_x
        };
        let play_res_y = if props.play_res_y == 0 {
            288
        } else {
            props.play_res_y
        };
        let ev = script.events_section().and_then(|s| s.get_event(active));
        let inline_an = ev.and_then(|e| {
            let text = e.text();
            let bytes = text.as_bytes();
            let mut found = None;
            let mut i = 0usize;
            while i < bytes.len() {
                if bytes[i] == b'{' {
                    let (next, closed) = ass_core::scan_override_block(text, i + 1, |item| {
                        if let ass_core::tags::RawOverrideItem::Tag { name, raw_args } = item
                            && name == "an"
                            && let Ok(n) = raw_args.trim().parse::<u8>()
                            && (1..=9).contains(&n)
                        {
                            found = Some(n);
                        }
                    });
                    if !closed {
                        break;
                    }
                    i = next;
                    continue;
                }
                i += 1;
            }
            found
        });
        let alignment = inline_an.unwrap_or_else(|| {
            ev.and_then(|e| {
                let style_name = e.style().trim_start_matches('*');
                script.styles().find(|st| {
                    st.name()
                        .trim_start_matches('*')
                        .eq_ignore_ascii_case(style_name)
                })
            })
            .map_or(5, |st| {
                u8::try_from(st.alignment()).unwrap_or(5).clamp(1, 9)
            })
        });
        align_to_video::AlignOptions {
            alignment,
            play_res_x: f64::from(play_res_x),
            play_res_y: f64::from(play_res_y),
            ..align_to_video::AlignOptions::default()
        }
    }

    fn default_align_seed_for_active(
        &self,
        active: usize,
        disp_w: usize,
        disp_h: usize,
        opts: &align_to_video::AlignOptions,
    ) -> (usize, usize) {
        let fallback = (disp_w / 2, disp_h / 2);
        let Some(ev) = self
            .shell
            .doc
            .script()
            .events_section()
            .and_then(|s| s.get_event(active))
        else {
            return fallback;
        };
        let parsed = edit_ops::visual::parse_visual_tags(ev.text());
        let Some(pos) = parsed.pos else {
            return fallback;
        };
        if !pos.x.is_finite()
            || !pos.y.is_finite()
            || opts.play_res_x <= 0.0
            || opts.play_res_y <= 0.0
            || disp_w == 0
            || disp_h == 0
        {
            return fallback;
        }
        #[allow(clippy::cast_precision_loss)]
        let col_f = (pos.x / opts.play_res_x * disp_w as f64).round();
        #[allow(clippy::cast_precision_loss)]
        let row_f = (pos.y / opts.play_res_y * disp_h as f64).round();
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss
        )]
        let sx = col_f.clamp(0.0, disp_w.saturating_sub(1) as f64) as usize;
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss
        )]
        let sy = row_f.clamp(0.0, disp_h.saturating_sub(1) as f64) as usize;
        (sx, sy)
    }

    /// Runs Aegisub "Align subtitle to video" on the active line using the current upright
    /// video frame (`H08-01` / `V04-NEW-01`) and commits `\pos(x,y)` (and optional `\an`).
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
            .ok_or_else(|| self.no_video_error())?
            .current_frame();
        let rot_deg = self.effective_display_rotation_deg();
        let mut owned_buf = Vec::new();
        let Some((rgba, w, h)) =
            acquire_upright_video_rgba(self.video.as_mut(), frame, rot_deg, &mut owned_buf)
        else {
            return Err(AppError::Media(
                self.shell
                    .catalog
                    .get("status-video-frame-unavailable")
                    .unwrap_or("current video frame is not available")
                    .to_owned(),
            ));
        };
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

    fn run_kara_templater_sync(&mut self) -> Result<(), AppError> {
        let mut clone = self.shell.doc.script().clone();
        let video_ctx = dialogs_exec::build_kara_templater_video_ctx(self);
        let report = dialogs_exec::run_karaoke_templater_on_script(
            &mut clone,
            self.fonts.as_ref(),
            video_ctx,
            self.shell.dialogs.kara_run_doctor_first,
            self.shell.dialogs.kara_keep_templates,
        )
        .map_err(AppError::Edit)?;
        self.apply_kara_templater_report(&clone, &report)?;
        Ok(())
    }

    fn apply_kara_templater_report(
        &mut self,
        out_script: &ScriptFile,
        report: &kara_templater::RunReport,
    ) -> Result<(), AppError> {
        if let Some(cmd) = diff_events_command(self.shell.doc.script(), out_script) {
            // A manual split can change the controller without changing the document's commit ID.
            self.require_clean_karaoke_draft_for_automation()?;
            self.commit_and_sync("Karaoke Templater", cmd, CommitType::ORDER)?;
        }
        let fx_s = report.generated_fx_lines.to_string();
        let kara_s = report.processed_karaoke_lines.to_string();
        let stripped_s = report.stripped_fx_lines.to_string();
        let summary = self.fmt_msg(
            "status-kara-templater-summary",
            &[
                ("fx", &fx_s),
                ("kara", &kara_s),
                ("stripped", &stripped_s),
            ],
            &format!(
                "Karaoke Templater: generated {fx_s} fx line(s) ({kara_s} karaoke line(s) processed, {stripped_s} old fx stripped)"
            ),
        );
        self.shell.dialogs.kara_last_log = summary.clone();
        self.shell.status_message = summary;
        Ok(())
    }

    fn require_clean_karaoke_draft_for_automation(&self) -> Result<(), AppError> {
        if self
            .shell
            .karaoke
            .as_ref()
            .is_some_and(ui_audio::KaraokeTimingController::is_dirty)
        {
            return Err(AppError::Edit(self.fmt_msg(
                "err-auto-pending-karaoke",
                &[],
                "Commit or discard the pending karaoke timing before running Automation.",
            )));
        }
        Ok(())
    }

    // Macro and Karaoke share one progress overlay and must snapshot the same effective text.
    fn prepare_automation_job(&mut self) -> Result<(), AppError> {
        automation_bridge::poll_running_macro(self)?;
        self.poll_kara_templater_job()?;
        if self.automation.active_runner.is_some() || self.kara_templater_job.is_some() {
            return Err(AppError::Edit(
                self.shell
                    .catalog
                    .get("err-auto-already-running")
                    .unwrap_or("Another Automation macro is already running")
                    .to_owned(),
            ));
        }
        self.require_clean_karaoke_draft_for_automation()?;
        self.commit_pending_editbox_time_if_needed();
        self.shell
            .doc
            .flush_amend()
            .map_err(|e| AppError::Document(e.to_string()))?;
        Ok(())
    }

    fn start_kara_templater_background(&mut self) -> Result<(), AppError> {
        let doc_instance_id = self.shell.doc.instance_id();
        let start_commit_id = self.shell.doc.commit_id();
        let mut target = self.shell.doc.script().clone();
        let video_ctx = dialogs_exec::build_kara_templater_video_ctx(self);
        let font_loader = dialogs_exec::build_kara_font_loader(&target, self.fonts.as_ref());
        let abort_on_lint = self.shell.dialogs.kara_run_doctor_first;
        let keep_templates = self.shell.dialogs.kara_keep_templates;
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_cancel = std::sync::Arc::clone(&cancel);
        let wake = self.wake_ctx.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::Builder::new()
            .name("hlouis-kara-templater".to_owned())
            .spawn(move || {
                let res = dialogs_exec::run_karaoke_templater_prepared(
                    &mut target,
                    font_loader,
                    video_ctx,
                    abort_on_lint,
                    keep_templates,
                    std::time::Duration::from_secs(10),
                    Some(worker_cancel),
                )
                .map(|report| (target, report));
                let _ = tx.send(res);
                if let Some(ctx) = wake {
                    ctx.request_repaint();
                }
            })
            .map_err(|e| AppError::Edit(e.to_string()))?;

        // Poll once after installing the job. The worker wakes the UI; never wait here.
        let title = self
            .shell
            .catalog
            .get("dlg-karaoke-templater-title")
            .unwrap_or("Karaoke Templater")
            .to_owned();
        let task = self
            .shell
            .catalog
            .get("status-kara-templater-running")
            .unwrap_or("Applying karaoke templates...")
            .to_owned();
        self.shell.auto_running_macro = Some(ui_dialogs::AutoMacroProgress {
            title,
            task,
            progress: None,
            cancel_requested: false,
        });
        if self.shell.dialogs.open == Some(ActiveDialog::KaraokeTemplater) {
            self.shell.dialogs.open = None;
            self.last_open_dialog = None;
        }
        self.kara_templater_job = Some(KaraTemplaterJob {
            doc_instance_id,
            start_commit_id,
            cancel,
            done_rx: rx,
            handle: Some(handle),
        });
        self.poll_kara_templater_job()
    }

    /// Returns `true` when an off-thread Karaoke Templater job is currently active (`Opus #47`).
    #[must_use]
    pub const fn is_kara_templater_running(&self) -> bool {
        self.kara_templater_job.is_some()
    }

    pub(crate) fn poll_kara_templater_job(&mut self) -> Result<(), AppError> {
        let Some(ref job) = self.kara_templater_job else {
            return Ok(());
        };
        if job.doc_instance_id != self.shell.doc.instance_id() {
            self.cancel_kara_templater_job();
            self.kara_templater_job = None;
            if self.automation.active_runner.is_none() {
                self.shell.auto_running_macro = None;
            }
            return Ok(());
        }
        let outcome = match job.done_rx.try_recv() {
            Ok(res) => res,
            Err(std::sync::mpsc::TryRecvError::Empty) => return Ok(()),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Err("Karaoke Templater worker disconnected".to_owned())
            }
        };
        let was_cancelled = job.cancel.load(std::sync::atomic::Ordering::Acquire);
        let start_commit_id = job.start_commit_id;
        self.kara_templater_job = None;
        if self.automation.active_runner.is_none() {
            self.shell.auto_running_macro = None;
        }
        if was_cancelled {
            self.notify_cat("status-kara-cancelled", "Karaoke Templater cancelled");
            return Ok(());
        }
        let (out_script, report) = outcome.map_err(AppError::Edit)?;
        if self.shell.doc.commit_id() != start_commit_id
            || self.shell.doc.amended_text_line().is_some()
        {
            self.notify_cat(
                "status-kara-discarded-changed",
                "Karaoke Templater discarded: script changed while running",
            );
            return Ok(());
        }
        self.apply_kara_templater_report(&out_script, &report)
    }

    pub(crate) fn cancel_kara_templater_job(&mut self) {
        if let Some(ref mut job) = self.kara_templater_job {
            job.cancel.store(true, std::sync::atomic::Ordering::Release);
        }
        if self.kara_templater_job.is_some()
            && self.automation.active_runner.is_none()
            && let Some(ref mut prog) = self.shell.auto_running_macro
        {
            prog.cancel_requested = true;
        }
    }

    pub(crate) fn handle_lossy_encoding_command(
        &mut self,
        cmd_id: &str,
        ctx: Option<&egui::Context>,
    ) -> Result<bool, AppError> {
        match cmd_id {
            "dialog/lossy_encoding/cancel" => {
                self.shell.dialogs.lossy_encoding_prompt.clear();
                if self.shell.dialogs.open == Some(ActiveDialog::LossyEncodingPrompt) {
                    self.shell.dialogs.open = None;
                    self.last_open_dialog = None;
                }
                self.pending_lossy_continuation = None;
                self.pending_lossy_microdvd_fps = None;
                self.pending_lossy_non_ass_opt_out = false;
                self.pending_non_ass_continuation = None;
                self.pending_save_destination = None;
                self.shell.file_menu.pending_unsaved_action = None;
                self.pending_second_sub_action = None;
                self.close_prompt_open = false;
                self.second_sub_close_prompt_open = false;
                self.close_confirmed = false;
                Ok(true)
            }
            "dialog/lossy_encoding/save_utf8" => {
                let prompt = self.shell.dialogs.lossy_encoding_prompt.clone();
                let continuation = self.pending_lossy_continuation.take();
                let microdvd_fps = self.pending_lossy_microdvd_fps.take();
                let non_ass_opt_out = std::mem::take(&mut self.pending_lossy_non_ass_opt_out);
                self.shell.dialogs.lossy_encoding_prompt.clear();
                if self.shell.dialogs.open == Some(ActiveDialog::LossyEncodingPrompt) {
                    self.shell.dialogs.open = None;
                    self.last_open_dialog = None;
                }
                let Some(dest) = prompt.dest_path else {
                    self.pending_save_destination = None;
                    self.shell.file_menu.pending_unsaved_action = None;
                    return Ok(true);
                };
                let fmt = subtitle_formats::SubtitleFormat::from_path(&dest)
                    .unwrap_or(subtitle_formats::SubtitleFormat::Ass);
                let save_res = match prompt.target {
                    dialogs_model::LossyEncodingTarget::Main => {
                        let has_bom = self.shell.doc.has_bom();
                        if fmt == subtitle_formats::SubtitleFormat::Ass {
                            self.save_as_with_encoding(&dest, "UTF-8", has_bom)
                        } else {
                            file_menu::save_subtitle_any_format_for(
                                self,
                                &dest,
                                "UTF-8",
                                false,
                                microdvd_fps,
                            )
                        }
                    }
                    dialogs_model::LossyEncodingTarget::Second => {
                        let has_bom = self
                            .second_sub
                            .as_ref()
                            .is_some_and(|sec| sec.doc.has_bom());
                        if fmt == subtitle_formats::SubtitleFormat::Ass {
                            self.save_second_subtitle_as_with_encoding(&dest, "UTF-8", has_bom)
                        } else {
                            file_menu::save_subtitle_any_format_for(
                                self,
                                &dest,
                                "UTF-8",
                                true,
                                microdvd_fps,
                            )
                        }
                    }
                };
                if let Err(e) = save_res {
                    self.shell.file_menu.pending_unsaved_action = None;
                    return Err(e);
                }
                self.shell.file_menu.suppress_non_ass_save_notice |= non_ass_opt_out;
                if let Some(cont) = continuation {
                    let second_saved = prompt.target == dialogs_model::LossyEncodingTarget::Second;
                    self.continue_after_non_ass_save(cont, second_saved, ctx)?;
                }
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Resumes what the user was doing before a save opened a notice or prompt. The main subtitle
    /// is always saved first, so it is done by now; a non-ASS save leaves it dirty and asking
    /// again would loop.
    pub(crate) fn continue_after_non_ass_save(
        &mut self,
        continuation: LossySaveContinuation,
        second_saved: bool,
        ctx: Option<&egui::Context>,
    ) -> Result<(), AppError> {
        match continuation {
            LossySaveContinuation::PendingUnsavedAction => {
                let ctx_val = ctx
                    .cloned()
                    .or_else(|| self.wake_ctx.clone())
                    .unwrap_or_default();
                file_menu::run_unsaved_save_and_continue(self, &ctx_val, true, second_saved)?;
            }
            LossySaveContinuation::CloseWindow => {
                let second_dirty = !second_saved
                    && self
                        .second_sub
                        .as_ref()
                        .is_some_and(second_sub_bridge::second_sub_has_unsaved_changes);
                if second_dirty {
                    match self.save_second_subtitle_or_save_as() {
                        Ok(true) => {}
                        Ok(false) => {
                            if self.shell.file_menu.modal.is_some() {
                                self.pending_non_ass_continuation =
                                    Some(LossySaveContinuation::CloseWindow);
                            }
                            return Ok(());
                        }
                        Err(e @ AppError::UnmappableEncoding { .. }) => {
                            self.pending_lossy_continuation =
                                Some(LossySaveContinuation::CloseWindow);
                            return Err(e);
                        }
                        Err(e) => return Err(e),
                    }
                }
                self.second_sub_close_prompt_open = false;
                self.close_prompt_open = false;
                self.flush_ui_state_save();
                self.close_confirmed = true;
                if let Some(c) = ctx.or(self.wake_ctx.as_ref()) {
                    c.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
            LossySaveContinuation::SecondSubAction(act) => {
                self.pending_second_sub_action = Some(act);
                self.complete_pending_second_sub_action();
            }
        }
        Ok(())
    }
}

fn orphan_recovery_snapshot_is_eligible(
    name: &str,
    unclean_session: bool,
    locks: &mut autosave::RecoveryLockIndex,
) -> bool {
    let Some((_, stem, pid, _)) = autosave::parse_autosave_or_recovery_parts(name) else {
        return false;
    };
    // The direct scans already handled snapshots under our current Main/Second
    // locks. Do not bypass their mtime and clean-session gates on this pass.
    match locks.snapshot_owner(name, None) {
        autosave::SnapshotOwner::Stale | autosave::SnapshotOwner::Unknown => true,
        autosave::SnapshotOwner::Unclaimed => {
            unclean_session
                || autosave::is_crash_recovery_filename(name)
                || (pid.is_some()
                    && (stem.eq_ignore_ascii_case("untitled.second")
                        || stem.eq_ignore_ascii_case("second_sub.second")))
        }
        autosave::SnapshotOwner::Own
        | autosave::SnapshotOwner::OtherLive
        | autosave::SnapshotOwner::NotSnapshot => false,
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

fn acquire_upright_video_rgba<'a>(
    video: &'a mut dyn VideoProvider,
    frame: u32,
    rot_deg: i32,
    owned_buf: &'a mut Vec<u8>,
) -> Option<(&'a [u8], usize, usize)> {
    let coded_w = video.width();
    let coded_h = video.height();
    let applied_rot = video.snapshot_applied_rotation_deg();
    let (rgba, w, h): (&[u8], usize, usize) = if let Some((sw, sh, snap)) =
        video.capture_snapshot_rgba(frame, true)
        && !snap.is_empty()
    {
        let delta = (rot_deg - applied_rot).rem_euclid(360);
        let (rw, rh, rot) = if delta != 0 {
            sign_tracker_host::rotate_rgba_cw_u8(sw, sh, snap, delta)
        } else {
            (sw, sh, snap)
        };
        *owned_buf = rot;
        (owned_buf.as_slice(), rw as usize, rh as usize)
    } else if let Some(raw) = video.raw_frame_rgba(frame) {
        if rot_deg != 0 {
            let (rw, rh, rot) =
                sign_tracker_host::rotate_rgba_cw_u8(coded_w, coded_h, raw.to_vec(), rot_deg);
            *owned_buf = rot;
            (owned_buf.as_slice(), rw as usize, rh as usize)
        } else {
            (raw, coded_w as usize, coded_h as usize)
        }
    } else if let Some(cached) = video.frame_rgba(frame) {
        if rot_deg != 0 {
            let (rw, rh, rot) =
                sign_tracker_host::rotate_rgba_cw_u8(coded_w, coded_h, cached.to_vec(), rot_deg);
            *owned_buf = rot;
            (owned_buf.as_slice(), rw as usize, rh as usize)
        } else {
            (cached, coded_w as usize, coded_h as usize)
        }
    } else if let Some(mut src) = video.raw_frame_source()
        && src.read_raw_rgba_frame(frame, owned_buf)
        && !owned_buf.is_empty()
    {
        let sw = src.width();
        let sh = src.height();
        let (rw, rh, rot) =
            sign_tracker_host::rotate_rgba_cw_u8(sw, sh, std::mem::take(owned_buf), rot_deg);
        *owned_buf = rot;
        (owned_buf.as_slice(), rw as usize, rh as usize)
    } else {
        return None;
    };
    if w == 0 || h == 0 || rgba.len() < w.saturating_mul(h).saturating_mul(4) {
        return None;
    }
    Some((rgba, w, h))
}

struct AutosaveSliceParams {
    doc_instance_id: u64,
    non_text_revision: u64,
    ev_sec_idx: usize,
    stem: String,
    commit: u64,
    now_ns: u64,
}

fn init_autosave_slice_preamble(
    slice: &mut AutosaveSliceState,
    script: &ScriptFile,
    params: AutosaveSliceParams,
) {
    let AutosaveSliceParams {
        doc_instance_id,
        non_text_revision,
        ev_sec_idx,
        stem,
        commit,
        now_ns,
    } = params;
    let Some(Section::Events(ev_sec)) = script.sections.get(ev_sec_idx) else {
        return;
    };
    let per_line = script.line_endings.as_deref();
    let default_le = script.line_ending;
    slice.active = true;
    slice.commit_id = commit;
    slice.doc_instance_id = doc_instance_id;
    slice.non_text_revision = non_text_revision;
    slice.events_entry_len = ev_sec.entries().len();
    slice.stem = stem;
    slice.started_ns = now_ns;
    slice.events_sec_idx = ev_sec_idx;
    slice.next_entry_idx = 0;
    slice.event_ordinal = 0;
    slice.buf.clear();
    slice.buf.reserve(
        ev_sec
            .entries()
            .len()
            .saturating_mul(152)
            .saturating_add(1024),
    );

    if ev_sec_idx > 0 {
        let prefix_refs: Vec<&Section> = script.sections[..ev_sec_idx].iter().collect();
        let line_idx: usize = prefix_refs.iter().copied().map(count_section_lines).sum();
        ass_core::serializer::serialize_ass_with_sections_into(
            script,
            &prefix_refs,
            per_line.is_some(),
            &mut slice.buf,
        );
        if script.trailing_newline && line_idx > 0 {
            let le = per_line
                .and_then(|v| v.get(line_idx - 1).copied())
                .unwrap_or(default_le);
            let trim_len = le.as_str().len();
            if slice.buf.len() >= trim_len {
                slice.buf.truncate(slice.buf.len() - trim_len);
            }
        }
        slice.line_idx = line_idx;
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
mod w20_undo_budget_tests;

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
        app.shell.headless_no_rfd = true;
        // This sweep exercises copy/paste without the desktop host.
        assert!(app.clipboard_reader.is_none() && app.clipboard_image_writer.is_none());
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
            // Let an off-thread Karaoke Templater / Automation macro job finish (normal frame
            // ticks apply its result) before the next command. While its progress overlay is up
            // `UiShell::execute_command` drops every command, so how fast this machine ran the
            // job decided which later commands were silently skipped (PR #155 CI: Strip Tags was
            // dropped on a slow runner and the end state differed).
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while app.kara_templater_job.is_some()
                || app.automation.active_runner.is_some()
                || app.shell.auto_running_macro.is_some()
            {
                assert!(
                    std::time::Instant::now() < deadline,
                    "background job started by '{}' never finished",
                    cmd.id
                );
                std::thread::sleep(std::time::Duration::from_millis(1));
                let mut out = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(screen),
                        ..Default::default()
                    },
                    |ui| app.show(ui, &clock),
                );
                out.textures_delta.clear();
            }
        }

        // The chained sweep is deterministic: the same per-command line / selection trace was
        // recorded locally and on the CI runner. Pin where it ends, so a command that silently
        // changes lines, times or the selection is caught here instead of shifting later steps.
        let events: Vec<String> = app
            .shell
            .doc
            .script()
            .events()
            .map(|e| format!("{}-{} {}", e.start().as_cs(), e.end().as_cs(), e.text()))
            .collect();
        assert_eq!(
            events,
            [
                "153-263  1",
                "153-263 ne",
                "153-453 ",
                "453-563 ",
                "453-563 ",
                "453-563 Li",
            ]
        );
        assert_eq!(
            app.shell
                .doc
                .script()
                .script_info()
                .and_then(|s| s.get("YCbCr Matrix")),
            None,
            "video/ycbcr_check without video must not write placeholder YCbCr Matrix"
        );
        assert_eq!(app.shell.doc.active_line(), Some(0));
        assert_eq!(app.shell.doc.selection(), &[0, 1, 2, 3, 4, 5]);
        assert_pr150_motion_tracker_with_pos_without_video(&mut app, &ctx, screen, &clock);
    }

    /// PR #150 CI panic, pinned instead of left to command order: a `\pos` line active with
    /// no video (2x2 placeholder) while the Motion Tracker opens must not panic in `clamp`.
    fn assert_pr150_motion_tracker_with_pos_without_video(
        app: &mut EditorApp,
        ctx: &egui::Context,
        screen: egui::Rect,
        clock: &DummyTestClock,
    ) {
        let before_text = app
            .shell
            .doc
            .script()
            .events_section()
            .and_then(|s| s.get_event(0))
            .map_or_else(String::new, |e| e.text().to_owned());
        app.shell
            .doc
            .commit(
                "set pos for PR #150 check",
                EditCommand::ModifyEventText {
                    index: 0,
                    before: before_text,
                    after: r"{\pos(1440,1080)} 1".to_owned(),
                },
                CommitType::TEXT,
            )
            .expect("commit pos line");
        app.close_video();
        app.shell.dialogs.open = None;
        app.shell.doc.set_selection(Some(0), &[0]);
        app.shell.execute_command("automation/motion_tracker");
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| app.show(ui, clock),
        );
        out.textures_delta.clear();
        assert_eq!(app.shell.pending_commands, Vec::<String>::new());
        assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::MotionTracker));
        assert_eq!(app.shell.doc.active_line(), Some(0));
    }

    #[test]
    fn w14_open_autosave_selected_recovers_untitled_dirty_without_recent_pollution() {
        let dir = tempfile::tempdir().expect("tempdir");
        let orig_path = dir.path().join("original.ass");
        let autosave_path = dir.path().join("original.AUTOSAVE.1700000000000-0001.ass");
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

    #[test]
    fn w14_autosave_preserves_typing_undo_coalescing_main_and_second_sub() {
        let dir = tempfile::tempdir().expect("tempdir");
        let raw = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Base\n";
        let mut app = EditorApp::new_without_demo_media(parse_ass(raw).value);
        app.shell.settings.paths.autosave_dir = dir.path().to_string_lossy().into_owned();
        app.shell.settings.autosave.enabled = true;
        app.shell.settings.autosave.interval_seconds = 1;
        app.apply_settings_to_shell();

        let undo0 = app.shell.doc.undo_len();
        app.shell
            .doc
            .amend_text(0, "typing", "Hel")
            .expect("amend 1");
        app.shell
            .doc
            .amend_text(0, "typing", "Hello")
            .expect("amend 2");
        assert_eq!(app.shell.doc.undo_len(), undo0);
        assert!(app.shell.doc.amended_text_line().is_some());

        app.poll_autosave(2_000_000_000).expect("autosave tick");
        let written = app
            .flush_autosave()
            .expect("flush")
            .expect("main autosave file");
        let saved_str = fs::read_to_string(&written).expect("read main autosave");
        assert!(saved_str.contains("Hello"), "saved missing amended text");
        assert_eq!(
            app.shell.doc.undo_len(),
            undo0,
            "#5: main autosave must NOT flush pending typing amend onto undo stack"
        );
        assert!(app.shell.doc.amended_text_line().is_some());
        app.shell
            .doc
            .amend_text(0, "typing", "Hello!")
            .expect("amend 3 still coalescing");
        app.shell.doc.flush_amend().expect("flush amend");
        assert_eq!(
            app.shell.doc.undo_len(),
            undo0 + 1,
            "#5: Hel -> Hello -> Hello! must coalesce into one undo entry"
        );
        app.shell.doc.undo().expect("single coalesced undo");
        assert_eq!(
            app.shell.doc.script().events().next().expect("ev").text(),
            "Base"
        );

        // #56: second_sub Mode B autosave also preserves typing undo coalescing & offloads serialization.
        let sec_path = dir.path().join("sec.ass");
        fs::write(&sec_path, raw).expect("write sec");
        app.open_second_subtitle(&sec_path).expect("open sec");
        app.shell.second_sub_ui.editable = true;
        if let Some(ref mut sec) = app.second_sub {
            sec.set_mode(second_sub::SecondSubMode::Editable);
            sec.set_edit_target(second_sub::EditTarget::Second);
            sec.doc
                .amend_text(0, "typing", "Sec A")
                .expect("sec amend 1");
            sec.doc
                .amend_text(0, "typing", "Sec AB")
                .expect("sec amend 2");
            assert_eq!(sec.doc.undo_len(), 0);
            assert!(sec.doc.amended_text_line().is_some());
        }
        assert!(
            second_sub_bridge::poll_second_sub_autosave(&mut app, 2_000_000_000).expect("sec auto")
        );
        let sec_written = app
            .flush_autosave()
            .expect("flush sec")
            .expect("sec autosave file");
        let sec_str = fs::read_to_string(&sec_written).expect("read sec autosave");
        assert!(sec_str.contains("Sec AB"));
        let sec = app.second_sub.as_mut().expect("sec");
        assert_eq!(sec.doc.undo_len(), 0);
        assert!(sec.doc.amended_text_line().is_some());
        sec.doc
            .amend_text(0, "typing", "Sec ABC")
            .expect("sec amend 3");
        sec.doc.flush_amend().expect("flush sec amend");
        assert_eq!(sec.doc.undo_len(), 1);
        sec.doc.undo().expect("single sec undo");
        assert_eq!(sec.doc.script().events().next().expect("ev").text(), "Base");
    }

    #[test]
    fn w14_recovery_selected_idx_orphan_second_sub_and_discard_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cand0_p = dir.path().join("alpha.AUTOSAVE.1700000000100-0001.ass");
        let cand1_p = dir.path().join("beta.AUTOSAVE.1700000000200-0001.ass");
        let sec_orphan = dir
            .path()
            .join("gamma.second.2026-01-01-00-00-01.AUTOSAVE.ass");
        let ass0 = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,CandZero\n";
        let ass1 = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,CandOne\n";
        fs::write(&cand0_p, ass0).expect("write c0");
        fs::write(&cand1_p, ass1).expect("write c1");
        fs::write(&sec_orphan, ass1).expect("write orphan sec");
        fs::write(
            dir.path().join("gamma.second.session.lock"),
            "pid=999999999\nstart_time=1\nts=1\n",
        )
        .expect("write stale sec lock");

        let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
        app.shell.settings.paths.autosave_dir = dir.path().to_string_lossy().into_owned();
        app.apply_settings_to_shell();
        assert!(app.check_crash_recovery() > 0);
        assert!(
            app.recovery_candidates
                .iter()
                .any(|c| c.path.file_name() == sec_orphan.file_name()),
            "#62: check_crash_recovery must discover orphan *.second.*.AUTOSAVE.ass files"
        );

        // #16: recover candidate index `recovery_selected_idx = 1`, keeping dialog open while more remain.
        app.recovery_candidates = vec![
            RecoveryCandidate {
                path: cand0_p,
                modified: std::time::SystemTime::now(),
            },
            RecoveryCandidate {
                path: cand1_p,
                modified: std::time::SystemTime::now(),
            },
        ];
        app.sync_recovery_dialog_list();
        app.shell.dialogs.recovery_selected_idx = 1;
        app.shell.dialogs.open = Some(ActiveDialog::CrashRecovery);
        app.execute_command("dialog/recovery/recover")
            .expect("recover idx 1");
        assert_eq!(
            app.shell.doc.script().events().next().expect("ev").text(),
            "CandOne"
        );
        assert_eq!(app.recovery_candidates.len(), 1);
        assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::CrashRecovery));

        // #16: discard error (directory cannot be removed via fs::remove_file) surfaces in recovery_status.
        let bad_dir = dir.path().join("cannot_remove_as_file");
        fs::create_dir_all(bad_dir.join("child")).expect("mkdir");
        app.recovery_candidates.push(RecoveryCandidate {
            path: bad_dir,
            modified: std::time::SystemTime::now(),
        });
        app.execute_command("dialog/recovery/discard")
            .expect("discard");
        assert_ne!(app.recovery_candidates.len(), 0);
        assert!(app.shell.dialogs.recovery_status.is_some());
        assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::CrashRecovery));
    }

    #[test]
    fn w14_untitled_pid_autosave_session_sentinel_and_cancelled_sync() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        app.shell.settings.paths.autosave_dir = dir.path().to_string_lossy().into_owned();
        app.shell.settings.autosave.enabled = true;
        app.shell.settings.autosave.interval_seconds = 1;
        app.apply_settings_to_shell();

        // #17: SessionSentinel unclean (stale dead PID) -> started (live PID) -> clean.
        assert!(!app.begin_session_sentinel());
        app.mark_clean_shutdown();
        fs::write(
            dir.path().join(".hlouis_session.lock"),
            "pid=99999999\nts=0000000000001\n",
        )
        .expect("write stale sentinel");
        assert!(app.begin_session_sentinel());
        assert!(!recovery::SessionSentinel::new(dir.path()).was_unclean_shutdown());
        app.mark_clean_shutdown();
        assert!(!app.begin_session_sentinel());

        // #17: Untitled document gets SessionLock + primary autosave, and a concurrent untitled
        // window gets a PID-isolated `.p<pid>-<seq>` autosave stem without overwriting primary.
        app.shell.doc.mark_recovered_dirty();
        app.poll_autosave(2_000_000_000).expect("untitled autosave");
        assert!(app.session_lock.is_some());
        let saved = app.flush_autosave().expect("flush").expect("path");
        assert!(saved.exists());

        let mut app2 = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        app2.shell.settings.paths.autosave_dir = dir.path().to_string_lossy().into_owned();
        app2.shell.settings.autosave.enabled = true;
        app2.shell.settings.autosave.interval_seconds = 1;
        app2.apply_settings_to_shell();
        app2.shell.doc.mark_recovered_dirty();
        app2.poll_autosave(2_000_000_000)
            .expect("untitled 2 autosave");
        assert!(app2.session_lock.is_some());
        let saved2 = app2.flush_autosave().expect("flush 2").expect("path 2");
        let fname2 = saved2.file_name().and_then(|s| s.to_str()).expect("name 2");
        assert!(fname2.contains(&format!(".p{}-", std::process::id())));

        // #19: Cancelled autosave decrements in_flight cleanly with zero error, and save_as cancels slice/queue.
        app.autosave_in_flight = 1;
        app.autosave_queue.push_back((false, 999));
        app.notice = None;
        let res = app
            .handle_autosave_result(Err(autosave::AutosaveError::Cancelled))
            .expect("cancelled is Ok(None)");
        assert!(res.is_none());
        assert_eq!(app.autosave_in_flight, 0);
        assert!(app.autosave_queue.is_empty());
        assert!(app.notice.is_none());

        app.autosave_slice.active = true;
        app.autosave_queue.push_back((false, 1));
        app.save_as(&dir.path().join("saved.ass")).expect("save_as");
        assert!(!app.autosave_slice.active);
        assert!(app.autosave_queue.is_empty());
    }

    #[test]
    fn w14_dropped_files_modal_guard_unsaved_prompt_and_modal_keys() {
        let dir = tempfile::tempdir().expect("tempdir");
        let drop_ass = dir.path().join("drop.ass");
        let raw = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,Dropped\n";
        fs::write(&drop_ass, raw).expect("write drop");

        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        let ctx = egui::Context::default();
        let clock = DummyTestClock(1_000_000_000);
        let run_frame = |app: &mut EditorApp| {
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
        };

        // #26-app: dropped_files ignored when a modal dialog is already open.
        app.shell.dialogs.open = Some(ActiveDialog::Preferences);
        app.shell.dropped_files.push(drop_ass.clone());
        run_frame(&mut app);
        assert!(app.current_path.is_none());

        // #26-app: dirty second_sub routes dropped subtitle file through UnsavedChangesPrompt.
        app.shell.dialogs.open = None;
        app.shell.second_sub_ui.editable = true;
        app.open_second_subtitle(&drop_ass).expect("sec");
        if let Some(ref mut sec) = app.second_sub {
            sec.set_mode(second_sub::SecondSubMode::Editable);
            sec.doc.mark_recovered_dirty();
        }
        app.shell.file_menu.second_sub_dirty = true;
        app.shell.dropped_files.push(drop_ass);
        run_frame(&mut app);
        assert_eq!(
            app.shell.dialogs.open,
            Some(ActiveDialog::UnsavedChangesPrompt)
        );

        // #119-app & #120-app: smoke-test modal prompts with focus/Enter/Escape cleanly.
        app.shell.dialogs.open = None;
        app.close_prompt_open = true;
        app.pending_remembered_video = Some(dir.path().join("rem.mkv"));
        run_frame(&mut app);
    }

    struct BogusPathFonts;
    impl media::FontProvider for BogusPathFonts {
        fn has_font(&self, _family: &str) -> bool {
            true
        }
        fn available_fonts(&self) -> Vec<String> {
            vec!["Arial".to_owned()]
        }
        fn font_file(&self, _f: &str, _w: u16, _i: bool) -> Option<PathBuf> {
            Some(PathBuf::from("/nonexistent/never_opened_eagerly.ttf"))
        }
    }

    struct RawOnlyVideo {
        tc: keyframes::Timecodes,
        kf: Vec<u32>,
    }

    struct SolidRawSrc;

    impl media::RawFrameSource for SolidRawSrc {
        fn frame_count(&self) -> u32 {
            10
        }
        fn width(&self) -> u32 {
            32
        }
        fn height(&self) -> u32 {
            32
        }
        fn read_raw_rgba_frame(&mut self, _f: u32, out_rgba: &mut Vec<u8>) -> bool {
            out_rgba.clear();
            out_rgba.resize(32 * 32 * 4, 200);
            true
        }
    }

    impl VideoProvider for RawOnlyVideo {
        fn width(&self) -> u32 {
            32
        }
        fn height(&self) -> u32 {
            32
        }
        fn frame_count(&self) -> u32 {
            10
        }
        fn timecodes(&self) -> &keyframes::Timecodes {
            &self.tc
        }
        fn keyframes(&self) -> &[u32] {
            &self.kf
        }
        fn frame_rgba(&self, _f: u32) -> Option<&[u8]> {
            None
        }
        fn request_frame(&mut self, _f: u32) {}
        fn raw_frame_source(&self) -> Option<Box<dyn media::RawFrameSource>> {
            Some(Box::new(SolidRawSrc))
        }
    }

    struct WavFactorySpy(std::sync::Arc<std::sync::atomic::AtomicBool>);

    impl media::MediaFactory for WavFactorySpy {
        fn open_video(
            &mut self,
            _: &Path,
            _: &egui::Context,
            _: String,
        ) -> Result<Box<dyn VideoProvider>, String> {
            Err("unused".to_owned())
        }
        fn open_audio(
            &mut self,
            _: &Path,
            _: &egui::Context,
        ) -> Result<Box<dyn media::AudioProvider>, String> {
            self.0.store(true, std::sync::atomic::Ordering::Release);
            Ok(Box::new(media::ProceduralAudioProvider::noise_2h30m()))
        }
        fn list_video_tracks(&self, _: &Path) -> Result<Vec<media::VideoTrackInfo>, String> {
            Ok(Vec::new())
        }
        fn list_audio_tracks(&self, _: &Path) -> Result<Vec<media::AudioTrackEntry>, String> {
            Ok(Vec::new())
        }
    }

    #[test]
    fn w14_mode_b_target_switch_karaoke_commit_folds_and_user_catalog() {
        let dir = tempfile::tempdir().expect("tempdir");
        let styles_dir = dir.path().join("custom_catalog");

        let raw = "[Script Info]\nScriptType: v4.00+\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{\\k50}Ka{\\k50}ra\n";
        let mut app = EditorApp::new_without_demo_media(parse_ass(raw).value);
        app.shell.settings.paths.styles_catalog_dir = styles_dir.to_string_lossy().into_owned();
        // #58: styles_catalog_dir is initialized on disk cleanly without excluding ?user/catalog.
        app.apply_settings_to_shell();
        assert_eq!(
            app.shell.style_manager.storage_dir.as_deref(),
            Some(styles_dir.as_path())
        );
        assert!(styles_dir.is_dir());

        // #27-app: Mode B target switch flushes amend & updates editbox.target_doc_slot.
        let sec_path = dir.path().join("sec.ass");
        fs::write(&sec_path, raw).expect("write sec");
        app.open_second_subtitle(&sec_path).expect("open sec");
        app.shell.second_sub_ui.editable = true;
        if let Some(ref mut sec) = app.second_sub {
            sec.set_mode(second_sub::SecondSubMode::Editable);
        }
        app.shell
            .doc
            .amend_text(0, "typing", "Main amended")
            .expect("amend");
        app.execute_command("subtitle/second/toggle_edit_target")
            .expect("toggle target");
        assert!(app.shell.doc.amended_text_line().is_none());
        assert_eq!(app.shell.editbox.target_doc_slot, 1);
        app.execute_command("subtitle/second/toggle_edit_target")
            .expect("toggle back");
        assert_eq!(app.shell.editbox.target_doc_slot, 0);

        // #40: kara_templater uses lazy font_loader without eager fs::read of bogus font path.
        app.fonts = Box::new(BogusPathFonts);
        app.execute_command("automation/kara_templater/apply")
            .expect("lazy kara_templater must succeed");

        // #43: audio/commit commits dirty karaoke syllable edits when karaoke_mode is active.
        app.shell.doc.set_selection(Some(0), &[0]);
        let ev0 = app.shell.doc.script().events().next().expect("ev0").clone();
        let mut kc = ui_audio::KaraokeTimingController::from_event(0, &ev0);
        kc.split_at(0, 1).expect("split syllable");
        app.shell.karaoke = Some(kc);
        app.shell.audio.karaoke_mode = true;
        app.shell.audio.active_selection = timing_controller::TimeRangeMs {
            start_ms: 1_000,
            end_ms: 2_000,
        };
        app.execute_command("audio/commit")
            .expect("karaoke commit via audio/commit");
        assert!(
            app.shell
                .doc
                .script()
                .events()
                .next()
                .expect("ev0")
                .text()
                .contains("{\\k")
        );

        // #55: fold persistence / invalid selection notifies on error rather than ignoring silently.
        app.notice = None;
        app.shell.grid.model.toggle_fold_at(0);
        app.persist_folds_to_doc();
    }

    #[test]
    fn w14_second_sub_dirty_guard_prefs_preserve_layout_and_cap_per_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let raw = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Sec\n";
        let sec_a = dir.path().join("a.ass");
        let sec_b = dir.path().join("b.ass");
        fs::write(&sec_a, raw).expect("write a");
        fs::write(&sec_b, raw).expect("write b");

        let mut app = EditorApp::new_without_demo_media(parse_ass(raw).value);
        app.open_second_subtitle(&sec_a).expect("open a");
        app.shell.second_sub_ui.editable = true;
        if let Some(ref mut sec) = app.second_sub {
            sec.set_mode(second_sub::SecondSubMode::Editable);
            sec.doc.mark_recovered_dirty();
        }
        // #59: restore_per_file_prefs skips replacing dirty second_sub, and subtitle/second/open prompts.
        second_sub_bridge::save_per_file_prefs(&mut app);
        let main_p = dir.path().join("main.ass");
        app.current_path = Some(main_p.clone());
        second_sub_bridge::restore_per_file_prefs(&mut app, &main_p);
        assert!(app.second_sub.as_ref().expect("sec").has_unsaved_changes());
        app.execute_command("subtitle/second/open")
            .expect("open cmd");
        assert!(app.second_sub_close_prompt_open);
        assert_eq!(
            app.pending_second_sub_action,
            Some(second_sub_bridge::PendingSecondSubAction::OpenFile)
        );

        // #60: app/prefs/applied preserves layout & recent UI state without wiping, while flushing hotkeys.
        app.shell.dialogs.open = None;
        app.shell.layout_state.video_width_ratio = 0.61;
        let chord = commands::KeyChord::from_parts(
            commands::KeyChord::CTRL | commands::KeyChord::SHIFT,
            "F9",
        )
        .expect("chord");
        app.shell
            .commands
            .bind(commands::HotkeyContext::Always, chord, "audio/commit");
        app.shell.settings.ui_state.video_width_ratio = 0.35;
        app.execute_command("app/prefs/applied")
            .expect("prefs applied");
        assert!((app.shell.layout_state.video_width_ratio - 0.61).abs() < 1e-4);
        assert!(
            app.shell
                .settings
                .unknown
                .contains_key("custom_hotkeys_json")
        );
    }

    fn w23_autosave_directory_test_app(root: &Path) -> EditorApp {
        let a = root.join("A");
        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        app.shell.settings.paths.autosave_dir = a.to_string_lossy().into_owned();
        app.shell.settings.paths.autobackup_dir =
            root.join("backup").to_string_lossy().into_owned();
        app.shell.settings.paths.styles_catalog_dir =
            root.join("catalog").to_string_lossy().into_owned();
        app.shell.settings.general.language = "en_US".to_owned();
        app.apply_settings_to_shell();
        app.settings_path = Some(root.join("prefs.json"));
        assert!(!app.begin_session_sentinel());
        app
    }

    fn w23_click_autosave_directory_apply(app: &mut EditorApp, path: &Path) {
        // The Preferences Apply button rebases its session before sending this command.
        app.shell.dialogs.open = Some(ActiveDialog::Preferences);
        app.shell.settings.paths.autosave_dir = path.to_string_lossy().into_owned();
        app.shell
            .prefs_dialog
            .apply_session(&app.shell.settings, &app.shell.commands);
        app.execute_command("app/prefs/applied")
            .expect("apply preferences");
    }

    fn w23_apply_autosave_directory(app: &mut EditorApp, path: &Path) {
        w23_click_autosave_directory_apply(app, path);
        app.flush_ui_state_save();
    }

    fn w23_read_autosave_directory_preference(root: &Path) -> String {
        let raw = fs::read_to_string(root.join("prefs.json")).expect("prefs saved");
        AppSettings::load_json(&raw)
            .expect("settings")
            .paths
            .autosave_dir
    }

    #[test]
    fn w23_autosave_directory_transfers_both_locks_and_sentinel_on_preferences_apply() {
        let root = tempfile::tempdir().expect("sandbox");
        let a = root.path().join("A");
        let b = root.path().join("B");
        let mut app = w23_autosave_directory_test_app(root.path());
        let main = root.path().join("main.ass");
        let second = root.path().join("second.ass");
        let sample = ass_core::serialize_ass_bytes(&EditorApp::default_untitled_script());
        fs::write(&main, &sample).unwrap();
        fs::write(&second, &sample).unwrap();
        app.open_file(&main).unwrap();
        app.open_second_subtitle(&second).unwrap();
        app.ensure_autosave_worker().unwrap();
        let snapshot = a.join("old.2026-12-15-11-00-00.AUTOSAVE.ass");
        fs::write(&snapshot, &sample).unwrap();
        let main_marker = format!(
            "{}.session.lock",
            app.session_lock.as_ref().unwrap().autosave_stem()
        );
        let second_marker = format!(
            "{}.session.lock",
            app.second_sub_session_lock
                .as_ref()
                .unwrap()
                .autosave_stem()
        );
        let sentinel = ".hlouis_session.lock";

        // A different spelling of A must not release and recreate its ownership markers.
        let alias_parent = root.path().join("path-segment");
        fs::create_dir(&alias_parent).unwrap();
        w23_apply_autosave_directory(&mut app, &alias_parent.join("..").join("A"));
        assert_eq!(app.autosave_cfg.autosave_dir, a);
        assert_eq!(app.autosave_worker_dir.as_deref(), Some(a.as_path()));
        for marker in [main_marker.as_str(), second_marker.as_str(), sentinel] {
            assert!(a.join(marker).is_file(), "{marker}");
        }

        app.ui_state_persist
            .save(
                app.settings_path.as_deref().unwrap(),
                &app.shell.settings,
                false,
            )
            .expect("enqueue older A preferences");
        w23_click_autosave_directory_apply(&mut app, &b);
        assert!(app.notice.is_none(), "{:?}", app.notice);
        assert_eq!(app.autosave_cfg.autosave_dir, b);
        assert_eq!(
            app.shell.file_menu.autosave_dir.as_deref(),
            Some(b.as_path())
        );
        assert_eq!(
            w23_read_autosave_directory_preference(root.path()),
            b.to_string_lossy()
        );
        assert!(app.autosave_worker_dir.is_none());
        for marker in [main_marker.as_str(), second_marker.as_str(), sentinel] {
            assert!(!a.join(marker).exists(), "old marker {marker}");
            assert!(b.join(marker).is_file(), "new marker {marker}");
        }
        assert_eq!(fs::read(&snapshot).unwrap(), sample);

        app.ensure_autosave_worker().unwrap();
        assert_eq!(app.autosave_worker_dir.as_deref(), Some(b.as_path()));
        app.shutdown_autosave_worker();
        app.mark_clean_shutdown();
        drop(app);

        let mut restarted = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        restarted
            .load_settings(&root.path().join("prefs.json"))
            .unwrap();
        assert_eq!(restarted.autosave_cfg.autosave_dir, b);
        assert!(!restarted.begin_session_sentinel(), "clean shutdown in B");
        assert!(b.join(sentinel).is_file());
        restarted.mark_clean_shutdown();
        assert_eq!(fs::read(&snapshot).unwrap(), sample);
    }

    #[test]
    fn w23_autosave_directory_rejects_dirty_changes_without_persisting_target() {
        let root = tempfile::tempdir().expect("sandbox");
        let a = root.path().join("A");
        let b = root.path().join("B");
        let mut app = w23_autosave_directory_test_app(root.path());
        app.acquire_session_lock_for_current_doc();
        app.ensure_autosave_worker().unwrap();
        app.shell.doc.mark_recovered_dirty();

        w23_apply_autosave_directory(&mut app, &b);
        assert!(app.notice.as_deref().unwrap().contains("Save the pending"));
        assert_eq!(app.autosave_cfg.autosave_dir, a);
        assert_eq!(app.autosave_worker_dir.as_deref(), Some(a.as_path()));
        assert_eq!(
            app.shell.file_menu.autosave_dir.as_deref(),
            Some(a.as_path())
        );
        assert_eq!(
            w23_read_autosave_directory_preference(root.path()),
            a.to_string_lossy()
        );
        assert!(a.join(".hlouis_session.lock").is_file());
        assert!(!b.exists());
        assert!(app.shell.doc.is_dirty());
    }

    #[test]
    fn w23_autosave_directory_keeps_a_when_settings_publish_fails() {
        let root = tempfile::tempdir().expect("sandbox");
        let a = root.path().join("A");
        let b = root.path().join("B");
        let mut app = w23_autosave_directory_test_app(root.path());
        app.acquire_session_lock_for_current_doc();
        app.ensure_autosave_worker().unwrap();
        app.flush_ui_state_save();
        let settings_path = root.path().join("prefs.json");
        let previous_settings = fs::read(&settings_path).unwrap();
        // Force the normal settings writer to fail without races or changes to filesystem ACLs.
        let blocker = root.path().join("prefs.json.lock");
        fs::remove_file(&blocker).unwrap();
        fs::create_dir(&blocker).unwrap();
        let before_recent = app.shell.settings.general.clamped_max_recent_files();
        app.shell.settings.general.max_recent_files += 1;

        w23_click_autosave_directory_apply(&mut app, &b);
        assert!(
            app.notice
                .as_deref()
                .unwrap()
                .contains("Could not save the new autosave folder")
        );
        assert_eq!(app.autosave_cfg.autosave_dir, a);
        assert_eq!(app.autosave_worker_dir.as_deref(), Some(a.as_path()));
        assert!(a.join(".hlouis_session.lock").is_file());
        assert!(!b.join(".hlouis_session.lock").exists());
        assert_eq!(fs::read(settings_path).unwrap(), previous_settings);
        assert_eq!(app.shell.settings.paths.autosave_dir, a.to_string_lossy());
        assert_eq!(
            app.shell
                .applied_settings()
                .general
                .clamped_max_recent_files(),
            before_recent + 1
        );
    }

    #[test]
    fn w23_autosave_directory_rejects_stale_markers_and_clean_history_unchanged() {
        let root = tempfile::tempdir().expect("sandbox");
        let a = root.path().join("A");
        let b = root.path().join("B used before");
        let mut app = w23_autosave_directory_test_app(root.path());
        let stale = b.join(".hlouis_session.lock");
        let snap = b.join("previous.2026-12-15-11-00-00.AUTOSAVE.ass");
        fs::create_dir(&b).unwrap();
        fs::write(&stale, "previous session marker").unwrap();
        fs::write(&snap, b"snapshot sentinel bytes").unwrap();

        w23_apply_autosave_directory(&mut app, &b);
        assert!(app.notice.as_deref().unwrap().contains("autosave history"));
        assert_eq!(
            fs::read_to_string(&stale).unwrap(),
            "previous session marker"
        );
        assert_eq!(fs::read(&snap).unwrap(), b"snapshot sentinel bytes");
        assert_eq!(fs::read_dir(&b).unwrap().count(), 2);
        assert_eq!(app.autosave_cfg.autosave_dir, a);
        assert_eq!(
            w23_read_autosave_directory_preference(root.path()),
            a.to_string_lossy()
        );

        // Even if the old session was clean, applying a new worker must not prune its history.
        fs::remove_file(stale).unwrap();
        w23_apply_autosave_directory(&mut app, &b);
        assert!(app.notice.as_deref().unwrap().contains("autosave history"));
        assert_eq!(app.autosave_cfg.autosave_dir, a);
        assert_eq!(fs::read(&snap).unwrap(), b"snapshot sentinel bytes");
        assert_eq!(fs::read_dir(&b).unwrap().count(), 1);
    }

    #[test]
    fn w14_max_recent_files_detached_video_and_per_file_cap() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());

        // #136-app & #157-app: max_recent_files cap, detached_video round-trip, line filter fingerprint, per-file cap.
        app.shell.settings.general.max_recent_files = 3;
        app.shell.file_menu.recent_files = (0..8)
            .map(|i| dir.path().join(format!("r{i}.ass")))
            .collect();
        app.shell.layout_state.detached_video.detached = true;
        app.shell.layout_state.detached_video.x = 111.0;
        app.shell.layout_state.detached_video.y = 222.0;
        app.shell.layout_state.detached_video.w = 640.0;
        app.shell.layout_state.detached_video.h = 480.0;
        app.snapshot_ui_state_into_settings();
        assert_eq!(
            app.shell
                .settings
                .unknown
                .get("file_menu_recent_files")
                .and_then(|v| v.as_array())
                .map_or(0, Vec::len),
            3
        );
        app.shell.layout_state.detached_video.detached = false;
        app.shell.layout_state.detached_video.x = 0.0;
        app.restore_ui_state_from_settings();
        assert!(app.shell.layout_state.detached_video.detached);
        assert!((app.shell.layout_state.detached_video.x - 111.0).abs() < 1e-4);
        assert_eq!(app.shell.file_menu.recent_files.len(), 3);

        let fp0 = app.compute_ui_state_fingerprint();
        app.shell
            .settings
            .ui_state
            .recent_line_filter_for_sub
            .insert("main.ass".to_owned(), "Dialog".to_owned());
        assert_ne!(fp0, app.compute_ui_state_fingerprint());

        // #157-app: cap typed second_sub_per_file map <= 64 entries.
        app.shell.settings.ui_state.second_sub_per_file.clear();
        for i in 0..80 {
            app.shell.settings.ui_state.second_sub_per_file.insert(
                format!("file_{i}.ass"),
                settings::SecondSubFilePrefs {
                    path: Some("x.ass".to_owned()),
                    ..settings::SecondSubFilePrefs::default()
                },
            );
        }
        app.current_path = Some(dir.path().join("latest.ass"));
        app.open_second_subtitle_script(
            ScriptFile::new_default(),
            Some(dir.path().join("sec.ass")),
            second_sub::SecondSubFormat::Ass,
        );
        second_sub_bridge::save_per_file_prefs(&mut app);
        let len_after = app.shell.settings.ui_state.second_sub_per_file.len();
        assert!(
            len_after <= 64,
            "per-file map must stay capped at <=64, got {len_after}"
        );
    }

    #[test]
    fn w14_transform_framerate_editbox_cache_class_fresh_and_find_next() {
        let raw = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{\\move(0,0,100,100,0,1000)}Alpha\nDialogue: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,Beta\n";
        let mut app = EditorApp::new_without_demo_media(parse_ass(raw).value);
        app.shell.doc.set_selection(Some(0), &[0]);
        app.sync_ui_from_doc();
        app.shell.editbox.active_line = Some(0);

        // #68 & #72-app: Transform Framerate commits TIMES | TEXT and invalidates editbox without clearing active_line.
        app.shell.dialogs.transform_fps.input_fps = 24.0;
        app.shell.dialogs.transform_fps.output_fps = 48.0;
        app.execute_command("dialog/transform_framerate/apply")
            .expect("transform framerate");
        assert!(
            app.shell
                .doc
                .script()
                .events()
                .next()
                .expect("ev0")
                .start()
                .as_cs()
                != 100
        );
        assert_eq!(app.shell.editbox.active_line, Some(0));

        // #70-app: ensure_line_class_fresh keeps line_class_index synced with latest edits.
        app.shell
            .grid
            .ensure_line_class_fresh(app.shell.doc.script());
        assert_eq!(
            app.shell.grid.model.line_class_index().classes().len(),
            app.shell.doc.script().events().count()
        );

        // #159: find_next skips filtered-out lines using visible_slice directly.
        app.shell.dialogs.models.find_replace.query = "Beta".to_owned();
        app.execute_command("dialog/find/next").expect("find next");
        assert_eq!(app.shell.doc.active_line(), Some(1));
    }

    #[test]
    fn w14_align_defaults_and_raw_frame_fallback() {
        let raw = "[Script Info]\nScriptType: v4.00+\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: StarStyle,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:02.00,*StarStyle,,0,0,0,,{\\an7}Line\nDialogue: 0,0:00:02.00,0:00:04.00,*StarStyle,,0,0,0,,Styled only\n";
        let mut app = EditorApp::new_without_demo_media(parse_ass(raw).value);
        app.shell.doc.set_selection(Some(0), &[0]);
        let opts0 = app.default_align_options_for_active(0);
        assert!((opts0.play_res_x - 384.0).abs() < 1e-6);
        assert!((opts0.play_res_y - 288.0).abs() < 1e-6);
        assert_eq!(
            opts0.alignment, 7,
            "inline \\an7 must override style alignment"
        );
        app.shell.doc.set_selection(Some(1), &[1]);
        let opts1 = app.default_align_options_for_active(1);
        assert_eq!(
            opts1.alignment, 2,
            "leading '*' on *StarStyle must strip cleanly"
        );

        // #78: apply_align_to_video falls back to raw_frame_source() when frame_rgba returns None.
        app.attach_video_provider(
            Box::new(RawOnlyVideo {
                tc: keyframes::Timecodes::from_cfr(24, 1).expect("cfr"),
                kf: vec![0],
            }),
            None,
        );
        app.apply_align_to_video(16, 16, opts1, None)
            .expect("align via raw_frame_source fallback");
    }

    #[test]
    fn w14_vfr_wav_factory_errors_and_fonts_collector_guard() {
        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());

        // #90: constant PTS fallback + zero fps normalization in apply_meta.
        let tc0 = keyframes::Timecodes::from_cfr(24, 1).expect("cfr");
        app.handle_media_event(media::MediaEvent::VideoReady(media::VideoMeta {
            width: 320,
            height: 240,
            sar: (1, 1),
            frame_count: 10,
            timecodes: tc0,
            keyframes: vec![0],
        }));
        assert_ne!(app.shell.video_details.fps_label, "");

        // #114: open_file routes .wav through factory.open_audio when factory.is_some().
        let wav_calls = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        app.factory = Some(Box::new(WavFactorySpy(std::sync::Arc::clone(&wav_calls))));
        app.open_file(Path::new("test_sample.wav"))
            .expect("wav via factory");
        assert!(wav_calls.load(std::sync::atomic::Ordering::Acquire));

        // #110: ProceduralAudioProvider / WavAudioProvider background_spectrum decoupled from playback.
        assert!(
            app.audio
                .as_ref()
                .and_then(|a| a.background_spectrum())
                .is_some()
        );

        // #116-app & #123-app: MediaEvent::Error clears indexing progress and notifies user.
        app.shell.video_indexing_progress = Some("50%".to_owned());
        app.shell.audio_indexing_progress = Some("25%".to_owned());
        app.shell.video_indexing_ratio = Some(0.5);
        app.shell.audio_indexing_ratio = Some(0.25);
        app.handle_media_event(media::MediaEvent::Error("decode failure".to_owned()));
        assert!(app.shell.video_indexing_progress.is_none());
        assert!(app.shell.audio_indexing_progress.is_none());
        assert!(app.shell.video_indexing_ratio.is_none());
        assert!(app.shell.audio_indexing_ratio.is_none());
        assert!(app.notice.is_some());

        // #121: poll_fonts_collector ignores results from stale doc_instance_id.
        let (ptx, prx) = std::sync::mpsc::channel();
        let (dtx, drx) = std::sync::mpsc::channel();
        drop(ptx);
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        app.shell.fonts_check.running = true;
        app.transport.fonts_collect_job = Some(file_menu::FontsCollectJob {
            doc_instance_id: app.shell.doc.instance_id().wrapping_add(1),
            cancel: std::sync::Arc::clone(&cancel),
            progress_rx: prx,
            done_rx: drx,
        });
        let _ = dtx.send(Ok(file_menu::FontsCollectOutcome {
            report: fonts::FontCheckReport {
                used_fonts: Vec::new(),
                missing_fonts: Vec::new(),
                missing_glyphs: Vec::new(),
                warnings: Vec::new(),
            },
            log_lines: Vec::new(),
            attached_fonts: Vec::new(),
            output_dir: None,
            cancelled: false,
        }));
        file_menu::poll_fonts_collector(&mut app);
        assert!(cancel.load(std::sync::atomic::Ordering::Acquire));
        assert!(!app.shell.fonts_check.running);
        assert!(app.shell.fonts_check.report.is_none());
    }

    #[test]
    fn w14_multi_audio_zero_clock_harness_settles_within_budget() {
        struct ZeroClock;
        impl playback::Clock for ZeroClock {
            fn now_ns(&self) -> u64 {
                0
            }
        }
        struct MultiAudioMock;
        impl media::MediaFactory for MultiAudioMock {
            fn open_video(
                &mut self,
                _path: &Path,
                _ctx: &egui::Context,
                _ass_text: String,
            ) -> Result<Box<dyn media::VideoProvider>, String> {
                Ok(Box::new(DummyVideoProvider::new(1920, 1080, 24_000, 240)))
            }
            fn open_audio(
                &mut self,
                path: &Path,
                ctx: &egui::Context,
            ) -> Result<Box<dyn media::AudioProvider>, String> {
                self.open_audio_track(path, -1, ctx)
            }
            fn list_audio_tracks(
                &self,
                _path: &Path,
            ) -> Result<Vec<media::AudioTrackEntry>, String> {
                Ok(vec![
                    media::AudioTrackEntry {
                        stream_index: 1,
                        label: "#1: eac3 [jpn]".to_owned(),
                        channels: 2,
                        sample_rate: 48_000,
                        codec: "eac3".to_owned(),
                        language: "jpn".to_owned(),
                        title: String::new(),
                        is_default: true,
                    },
                    media::AudioTrackEntry {
                        stream_index: 2,
                        label: "#2: eac3 [eng]".to_owned(),
                        channels: 2,
                        sample_rate: 48_000,
                        codec: "eac3".to_owned(),
                        language: "eng".to_owned(),
                        title: "Commentary".to_owned(),
                        is_default: false,
                    },
                ])
            }
            fn open_audio_track(
                &mut self,
                _path: &Path,
                _track: i32,
                _ctx: &egui::Context,
            ) -> Result<Box<dyn media::AudioProvider>, String> {
                Ok(Box::new(media::WavAudioProvider::synthetic(12_000, 48_000)))
            }
        }

        let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
        app.factory = Some(Box::new(MultiAudioMock));
        let shared = std::rc::Rc::new(std::cell::RefCell::new(app));
        let ui_app = std::rc::Rc::clone(&shared);
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::Vec2::new(1280.0, 800.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                ui_app.borrow_mut().show(ui, &ZeroClock);
            });
        let init_steps = harness.try_run().expect("initial frame settles");
        shared
            .borrow_mut()
            .open_video(Path::new("multi_audio_settle.mkv"), &harness.ctx)
            .expect("open video");
        let open_steps = harness
            .try_run()
            .expect("ChooseAudioTrack modal settles <= 4 steps");
        assert!(init_steps <= 4, "init_steps={init_steps}");
        assert!(open_steps <= 4, "open_steps={open_steps}");
    }

    #[test]
    fn w16_17_clean_session_sentinel_does_not_trigger_crash_recovery_and_purges_untitled_markers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        app.autosave_cfg.autosave_dir = dir.path().to_path_buf();

        // First clean launch on an empty dir: no unclean previous session.
        assert!(!app.begin_session_sentinel());
        assert_eq!(app.check_crash_recovery(), 0);

        // Write an untitled autosave snapshot and cleanly shut down -> markers purged.
        app.shell
            .doc
            .amend_text(0, "edit", "Temp text")
            .expect("amend");
        let untitled_marker = dir.path().join("Untitled.AUTOSAVE.20261209010101.ass");
        std::fs::write(&untitled_marker, "[Script Info]\n").expect("write marker");
        app.mark_clean_shutdown();
        assert!(
            !untitled_marker.exists(),
            "clean exit must purge untitled autosave markers"
        );

        // Next session starts cleanly with 0 crash recoveries.
        let mut app2 = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        app2.autosave_cfg.autosave_dir = dir.path().to_path_buf();
        assert!(!app2.begin_session_sentinel());
        assert_eq!(app2.check_crash_recovery(), 0);

        // Simulate stale sentinel from crashed dead process -> next session detects unclean crash.
        std::fs::write(
            dir.path().join(".hlouis_session.lock"),
            "pid=999999999\nstart_time=1\nts=1\n",
        )
        .expect("write stale lock");
        let mut app3 = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        app3.autosave_cfg.autosave_dir = dir.path().to_path_buf();
        assert!(app3.begin_session_sentinel());
    }

    #[test]
    fn w16_schema_v4_settings_apply_to_shell_and_media_factory() {
        use std::sync::{Arc, Mutex};
        #[derive(Default)]
        struct SpyFactory {
            calls: Arc<Mutex<(Vec<u32>, Vec<bool>)>>,
        }
        impl media::MediaFactory for SpyFactory {
            fn open_video(
                &mut self,
                _path: &Path,
                _ctx: &egui::Context,
                _ass_text: String,
            ) -> Result<Box<dyn media::VideoProvider>, String> {
                Ok(Box::new(DummyVideoProvider::new(1920, 1080, 240, 2)))
            }
            fn open_audio(
                &mut self,
                _path: &Path,
                _ctx: &egui::Context,
            ) -> Result<Box<dyn media::AudioProvider>, String> {
                Err("no audio".to_owned())
            }
            fn set_worker_threads(&mut self, threads: u32) {
                self.calls.lock().expect("lock").0.push(threads);
            }
            fn set_hw_accel_d3d11va(&mut self, enabled: bool) {
                self.calls.lock().expect("lock").1.push(enabled);
            }
        }

        let calls = Arc::new(Mutex::new((Vec::new(), Vec::new())));
        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        app.factory = Some(Box::new(SpyFactory {
            calls: Arc::clone(&calls),
        }));
        app.shell.settings.advanced.worker_threads = 6;
        app.shell.settings.advanced.hardware_decode = true;
        app.shell.settings.video.default_res_x = 1280;
        app.shell.settings.video.default_res_y = 720;
        app.shell.settings.video.fast_jump_step = 12;
        app.shell.settings.general.save_ui_state_in_script = false;
        app.apply_prefs_to_shell();
        {
            let guard = calls.lock().expect("lock");
            assert_eq!(guard.0.last().copied(), Some(6));
            assert_eq!(guard.1.last().copied(), Some(true));
        }

        app.new_script();
        let props = script_props::ScriptProperties::from_script(app.shell.doc.script());
        assert_eq!((props.play_res_x, props.play_res_y), (1280, 720));

        // Fast jump honors fast_jump_step = 12.
        app.attach_video_provider(Box::new(DummyVideoProvider::new(640, 360, 120, 2)), None);
        let f0 = app.shell.playback.as_ref().expect("pb").current_frame();
        app.execute_command("video/frame/next/large")
            .expect("fast forward");
        let f1 = app.shell.playback.as_ref().expect("pb").current_frame();
        assert_eq!(f1, f0 + 12);
    }

    #[test]
    fn opus16_remembered_video_skips_remote_unc_and_webdav_unless_same_root() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sub_path = dir.path().join("ep01.ass");
        let local_vid = dir.path().join("ep01.mkv");
        std::fs::write(&local_vid, b"dummy").expect("write vid");

        // Case 1: remote UNC path with local subtitle -> skipped cleanly.
        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        app.shell.settings.ui_state.record_video_for_sub(
            sub_path.to_string_lossy().into_owned(),
            r"\\remote-nas\share\ep01.mkv".to_owned(),
        );
        app.check_remembered_video_for_subtitle(&sub_path);
        assert!(app.pending_remembered_video.is_none());

        // Case 2: local sibling video exists -> remembered video prompts cleanly.
        app.shell.settings.ui_state.record_video_for_sub(
            sub_path.to_string_lossy().into_owned(),
            local_vid.to_string_lossy().into_owned(),
        );
        app.check_remembered_video_for_subtitle(&sub_path);
        assert_eq!(
            app.pending_remembered_video.as_deref(),
            Some(local_vid.as_path())
        );

        // Case 3: same UNC root check in project helper.
        assert!(project::shares_same_unc_root(
            Path::new(r"\\nas\anime\subs\ep01.ass"),
            Path::new(r"\\NAS\anime\raws\ep01.mkv"),
        ));
        assert!(!project::shares_same_unc_root(
            Path::new(r"\\nas\anime\ep01.ass"),
            Path::new(r"\\other\anime\ep01.mkv"),
        ));
    }

    #[test]
    fn opus18_per_file_maps_evict_lru_across_recent_video_filter_and_second_sub() {
        let mut ui = settings::UiStatePrefs::default();
        ui.record_video_for_sub("z_first.ass".to_owned(), "v0.mkv".to_owned());
        ui.record_video_for_sub("a_second.ass".to_owned(), "v1.mkv".to_owned());
        ui.record_line_filter_for_sub("z_first.ass".to_owned(), "Dialogue".to_owned());
        ui.record_line_filter_for_sub("a_second.ass".to_owned(), "Comments".to_owned());
        ui.record_second_sub_for_sub(
            "z_first.ass".to_owned(),
            settings::SecondSubFilePrefs::default(),
        );
        ui.record_second_sub_for_sub(
            "a_second.ass".to_owned(),
            settings::SecondSubFilePrefs::default(),
        );
        for i in 2..64 {
            let k = format!("m_{i:02}.ass");
            ui.record_video_for_sub(k.clone(), format!("v_{i}.mkv"));
            ui.record_line_filter_for_sub(k.clone(), "All".to_owned());
            ui.record_second_sub_for_sub(k, settings::SecondSubFilePrefs::default());
        }
        // Touch z_first.ass so a_second.ass is least-recently-used across all 3 maps!
        ui.touch_sub_mru("z_first.ass");
        ui.record_video_for_sub("n_overflow.ass".to_owned(), "vn.mkv".to_owned());
        ui.record_line_filter_for_sub("n_overflow.ass".to_owned(), "All".to_owned());
        ui.record_second_sub_for_sub(
            "n_overflow.ass".to_owned(),
            settings::SecondSubFilePrefs::default(),
        );

        assert!(ui.recent_video_for_sub.contains_key("z_first.ass"));
        assert!(!ui.recent_video_for_sub.contains_key("a_second.ass"));
        assert!(ui.recent_line_filter_for_sub.contains_key("z_first.ass"));
        assert!(!ui.recent_line_filter_for_sub.contains_key("a_second.ass"));
        assert!(ui.second_sub_per_file.contains_key("z_first.ass"));
        assert!(!ui.second_sub_per_file.contains_key("a_second.ass"));
    }

    #[test]
    fn opus20_split_after_uses_next_frame_and_split_before_splits_all_selected() {
        let mut script = ScriptFile::new_default();
        let sec = script.ensure_events_section_mut();
        sec.insert_event(
            0,
            AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(400), "One"),
        );
        sec.insert_event(
            1,
            AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(400), "Two"),
        );
        let mut app = EditorApp::new_without_demo_media(script);
        let tc = keyframes::Timecodes::from_cfr(25, 1).expect("25fps");
        let split_before_cs = tc.frame_to_time_cs(50, keyframes::TimeType::Start);
        let split_after_cs = tc.frame_to_time_cs(51, keyframes::TimeType::Start);
        assert!(split_after_cs > split_before_cs);
        app.shell.attach_video(tc, 250, vec![0], 640, 360);
        if let Some(ref mut pb) = app.shell.playback {
            pb.seek_frame(50);
        }

        // Split before across multi-selection [0, 1] splits BOTH lines at frame 50 start (198cs).
        app.shell.doc.set_selection(Some(0), &[0, 1]);
        app.execute_command("edit/line/split/before")
            .expect("split before multi");
        let evs: Vec<_> = app.shell.doc.script().events().collect();
        assert_eq!(evs.len(), 4);
        assert_eq!(evs[0].end().as_cs(), split_before_cs);
        assert_eq!(evs[1].start().as_cs(), split_before_cs);
        assert_eq!(evs[2].end().as_cs(), split_before_cs);
        assert_eq!(evs[3].start().as_cs(), split_before_cs);

        // Undo and verify split_after splits at next frame 51 start (202cs).
        app.execute_command("edit/undo").expect("undo");
        app.shell.doc.set_selection(Some(0), &[0]);
        app.execute_command("edit/line/split/after")
            .expect("split after");
        let evs_after: Vec<_> = app.shell.doc.script().events().collect();
        assert_eq!(evs_after[0].end().as_cs(), split_after_cs);
        assert_eq!(evs_after[1].start().as_cs(), split_after_cs);
    }

    #[test]
    fn opus21_translation_assistant_preserves_midline_overrides_and_comments() {
        let mut st = ui_dialogs::TranslationAssistantState::default();
        let line = r"{\an8}Hello{\i1} world{\i0}";
        st.load_line_text(0, 2, line);
        assert_eq!(st.block_index, 0);
        let first = st.apply_segment_translation(line, "Xin chao");
        assert_eq!(first, r"{\an8}Xin chao{\i1} world{\i0}");
        assert!(st.step_segment(true));
        let second = st.apply_segment_translation(&first, " the gioi");
        assert_eq!(second, r"{\an8}Xin chao{\i1} the gioi{\i0}");
        // Trailing empty {\i0} block is skipped when skip_whitespace is enabled.
        assert!(!st.step_segment(true));

        // Brace comments ({note}) are preserved verbatim while visible text translates cleanly.
        let mut st2 = ui_dialogs::TranslationAssistantState::default();
        st2.load_line_text(0, 1, "{note}Visible{tail}");
        let replaced = st2.apply_segment_translation("{note}Visible{tail}", "Da dich");
        assert_eq!(replaced, "{note}Da dich{tail}");
        assert!(!st2.should_skip_line("{note}Visible"));
        assert!(st2.should_skip_line(r"{\an8}   "));
    }

    #[test]
    fn opus22_every_catalog_command_has_handler_and_duplicate_shift() {
        struct LocalZeroClock;
        impl Clock for LocalZeroClock {
            fn now_ns(&self) -> u64 {
                0
            }
        }
        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        app.shell.headless_no_rfd = true;
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(1280.0, 800.0));
        let clock = LocalZeroClock;
        for cmd in commands::COMMANDS {
            if cmd.id == "app/new_window" {
                continue;
            }
            app.shell.dialogs.open = None;
            app.shell.status_message.clear();
            let _ = app.execute_command(cmd.id);
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| app.show(ui, &clock),
            );
            out.textures_delta.clear();
            assert!(
                !app.shell.status_message.starts_with("Command: "),
                "catalog command '{}' fell through to generic fallback: {:?}",
                cmd.id,
                app.shell.status_message
            );
        }

        // Duplicate and shift by 1 frame.
        let mut app2 = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        let tc = keyframes::Timecodes::from_cfr(25, 1).expect("25fps");
        app2.shell.attach_video(tc, 250, vec![0], 640, 360);
        app2.shell.doc.set_selection(Some(0), &[0]);
        app2.execute_command("edit/line/duplicate/shift")
            .expect("dup shift");
        let evs: Vec<_> = app2.shell.doc.script().events().collect();
        assert_eq!(evs.len(), 2);
        assert!(evs[1].start().as_cs() > evs[0].start().as_cs());
    }

    #[test]
    fn opus28_paste_and_paste_over_read_os_clipboard_on_demand_with_fallback() {
        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        app.set_clipboard_reader(|| {
            Some("Dialogue: 0,0:00:05.00,0:00:07.00,Default,,0,0,0,,From OS Clipboard".to_owned())
        });
        app.shell.doc.set_selection(Some(0), &[0]);
        app.execute_command("edit/line/paste")
            .expect("paste from OS");
        let pasted: Vec<_> = app.shell.doc.script().events().collect();
        assert!(
            pasted.iter().any(|e| e.text() == "From OS Clipboard"),
            "edit/line/paste must read live OS clipboard on demand"
        );

        // Fallback to internal clipboard when OS clipboard returns None.
        app.clipboard =
            "Dialogue: 0,0:00:08.00,0:00:09.00,Default,,0,0,0,,Internal Fallback".to_owned();
        app.set_clipboard_reader(|| None);
        let mask = edit_ops::PasteOverMask {
            text: true,
            ..Default::default()
        };
        dialogs_extra_bridge::apply_paste_over(&mut app, mask).expect("paste over fallback");
        let ev0 = app.shell.doc.script().events().next().expect("ev0");
        assert_eq!(ev0.text(), "Internal Fallback");
    }

    #[test]
    fn opus33_grid_line_next_create_on_last_line_inserts_new_line() {
        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        assert_eq!(app.shell.doc.script().events().count(), 1);
        app.shell.doc.set_selection(Some(0), &[0]);
        app.execute_command("grid/line/next/create")
            .expect("grid/line/next/create");
        assert_eq!(app.shell.doc.script().events().count(), 2);
        assert_eq!(app.shell.doc.active_line(), Some(1));
        assert!(!app.shell.editbox.request_focus);
    }

    #[test]
    fn w17_p0_h02_01_02_03_recovery_lossy_save_guard_and_pid_clean_shutdown() {
        let dir = tempfile::tempdir().expect("tempdir");

        // H02-01: pre-start unclean sentinel state is preserved across `begin_session_sentinel()`
        // and both named `.AUTOSAVE.` and `*-CRASH-RECOVERY.ass` dumps are discovered.
        let stale_lock = dir.path().join(".hlouis_session.lock");
        std::fs::write(&stale_lock, "pid=999999999\nstart_time=1\nts=1\n").expect("stale");
        let named_auto = dir
            .path()
            .join("ep01.0123456789abcdef.AUTOSAVE.1700000001000-0001.ass");
        let crash_dump = dir.path().join("ep02-1700000000000-CRASH-RECOVERY.ass");
        let sample_ass = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,Recovered!\n";
        std::fs::write(&named_auto, sample_ass).expect("write named autosave");
        std::fs::write(&crash_dump, sample_ass).expect("write crash dump");

        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        app.autosave_cfg.autosave_dir = dir.path().to_path_buf();
        assert!(app.begin_session_sentinel());
        let found = app.check_crash_recovery();
        assert!(
            found >= 2,
            "H02-01: expected both named autosave & crash recovery dump, got {found}"
        );
        assert!(
            app.recovery_candidates.iter().any(|c| c.path == named_auto)
                && app.recovery_candidates.iter().any(|c| c.path == crash_dump),
            "both named autosave and *-CRASH-RECOVERY.ass must be listed"
        );

        // H02-03: clean shutdown removes only current PID's untitled snapshots, preserving sibling PID.
        let other_pid_auto = dir
            .path()
            .join("untitled.p999999-0.AUTOSAVE.1700000002000-0001.ass");
        let own_pid_auto = dir.path().join(format!(
            "untitled.p{}-0.AUTOSAVE.1700000003000-0001.ass",
            std::process::id()
        ));
        std::fs::write(&other_pid_auto, sample_ass).expect("write sibling");
        std::fs::write(&own_pid_auto, sample_ass).expect("write own");
        app.mark_clean_shutdown();
        assert!(
            other_pid_auto.exists(),
            "H02-03: sibling PID untitled autosave must never be deleted"
        );
        assert!(
            !own_pid_auto.exists(),
            "H02-03: current PID untitled autosave must be purged on clean shutdown"
        );

        // H02-02 / Opus-#3: strict non-UTF-8 encoding rejects unmappable text BEFORE touching disk,
        // keeps `dirty == true`, surfaces warning notice, and aborts `request_close()`.
        app.shell.dialogs.open = None;
        assert!(!app.has_open_modal_dialog());
        let sjis_path = dir.path().join("legacy_sjis.ass");
        let sjis_bytes = b"[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,Hello\n";
        std::fs::write(&sjis_path, sjis_bytes).expect("write sjis");
        app.open_file(&sjis_path).expect("open sjis");
        app.shell.doc.set_encoding_metadata("Shift-JIS", false);
        app.shell
            .doc
            .amend_text(0, "emoji", "Cannot encode 🔥 emoji")
            .expect("amend emoji");
        let before_disk = std::fs::read(&sjis_path).expect("read before");
        app.shell.settings.general.save_on_close = true;
        let err = app
            .save_as(&sjis_path)
            .expect_err("lossy Shift-JIS save must fail");
        assert_ne!(err.to_string(), "");
        assert_eq!(
            std::fs::read(&sjis_path).expect("read after"),
            before_disk,
            "H02-02: disk file must stay untouched on unmappable save error"
        );
        assert!(app.shell.doc.is_dirty());
        assert_eq!(
            app.shell.dialogs.open,
            Some(ActiveDialog::LossyEncodingPrompt),
            "Opus #1: lossy save must open LossyEncodingPrompt modal instead of OK-only notice"
        );
        assert!(app.notice.is_none());
        app.execute_command("dialog/lossy_encoding/cancel")
            .expect("cancel lossy");
        assert!(app.shell.dialogs.open.is_none());
        assert!(
            !app.request_close(),
            "H02-02: request_close must abort when Auto-Save on Close hits unmappable chars"
        );
        assert!(app.shell.doc.is_dirty());
        assert_eq!(
            app.shell.dialogs.open,
            Some(ActiveDialog::LossyEncodingPrompt)
        );
        assert!(app.notice.is_none());
        app.execute_command("dialog/lossy_encoding/save_utf8")
            .expect("save as utf8");
        assert_eq!(app.shell.doc.encoding(), "UTF-8");
        assert!(!app.shell.doc.is_dirty());
        assert!(app.close_confirmed);
    }

    #[test]
    fn w17_opus4_h00_07_h02_10_h02_11_autosave_queue_slice_and_link_rebase() {
        let dir = tempfile::tempdir().expect("tempdir");

        // Opus-#4 & H00-07: autosave error clears `autosave_enqueued_commit` for retry, and
        // stale cancelled `Ok` completes without popping newer queue slots or resetting counter.
        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        app.autosave_cfg.autosave_dir = dir.path().to_path_buf();
        let cid = app.shell.doc.commit_id();
        app.shell.doc.mark_recovered_dirty();
        app.autosave_in_flight = 1;
        app.autosave_enqueued_commit = Some(cid);
        app.autosave_queue.push_back((false, cid));
        let io_err = autosave::AutosaveError::Io {
            path: dir.path().join("x.ass"),
            source: std::io::Error::other("disk error"),
        };
        assert!(app.handle_autosave_result(Err(io_err)).is_err());
        assert!(
            app.autosave_enqueued_commit.is_none(),
            "Opus-#4: failed autosave must clear autosave_enqueued_commit to permit retry"
        );

        app.autosave_in_flight = 1;
        app.cancel_pending_autosaves(); // stale = 1, in_flight = 0, queue = empty
        app.autosave_in_flight = 1;
        let cid2 = cid.wrapping_add(5);
        app.autosave_enqueued_commit = Some(cid2);
        app.autosave_queue.push_back((false, cid2));
        let stale_res = app
            .handle_autosave_result(Ok(dir.path().join("stale.ass")))
            .expect("stale Ok absorbed cleanly");
        assert!(stale_res.is_none());
        assert_eq!(app.autosave_stale_cancellations, 0);
        assert_eq!(app.autosave_in_flight, 1);
        assert_eq!(app.autosave_queue.len(), 1);
        assert!(app.shell.doc.is_autosave_dirty());

        // H02-10: >4,050-line script sliced autosave continues advancing across continuous `amend_text`
        // typing instead of starving back to offset 0.
        let mut big = ScriptFile::new_default();
        {
            let evs = big.ensure_events_section_mut();
            for i in 0..4_100usize {
                evs.insert_event(
                    i,
                    AssEvent::dialogue(
                        AssTime::from_cs(u32::try_from(i).expect("idx") * 10),
                        AssTime::from_cs(u32::try_from(i).expect("idx") * 10 + 50),
                        "Line",
                    ),
                );
            }
        }
        let mut big_app = EditorApp::new_without_demo_media(big);
        big_app.autosave_cfg.autosave_dir = dir.path().to_path_buf();
        big_app
            .shell
            .doc
            .amend_text(4_050, "typing", "Edit 1")
            .expect("amend 1");
        big_app
            .advance_autosave_slice(1_000_000_000)
            .expect("slice 1");
        assert!(big_app.autosave_slice.active);
        let progress1 = big_app.autosave_slice.next_entry_idx;
        assert!(progress1 > 0);
        big_app
            .shell
            .doc
            .amend_text(4_050, "typing", "Edit 2")
            .expect("amend 2");
        big_app
            .advance_autosave_slice(1_100_000_000)
            .expect("slice 2");
        let saved = big_app
            .flush_autosave()
            .expect("flush big")
            .expect("path big");
        assert!(saved.exists());
        let saved_str = std::fs::read_to_string(&saved).expect("read big autosave");
        assert!(saved_str.contains("Edit 2"));

        // H02-11: `save_garbage_patch_for_dest` rebases relative links when Save As moves folders.
        let sub_dir1 = dir.path().join("sub1");
        let sub_dir2 = dir.path().join("sub2");
        std::fs::create_dir_all(&sub_dir1).expect("mk1");
        std::fs::create_dir_all(&sub_dir2).expect("mk2");
        let media_file = dir.path().join("shared.mkv");
        std::fs::write(&media_file, b"m").expect("write media");
        let script_path1 = sub_dir1.join("ep.ass");
        let script_path2 = sub_dir2.join("moved.ass");
        let ass_rel = "[Script Info]\nScriptType: v4.00+\n\n[Aegisub Project Garbage]\nVideo File: ..\\shared.mkv\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,Hi\n";
        std::fs::write(&script_path1, ass_rel).expect("write rel");
        let mut move_app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        move_app.autosave_cfg.autosave_dir = dir.path().to_path_buf();
        move_app.open_file(&script_path1).expect("open rel");
        move_app.save_as(&script_path2).expect("save moved");
        let moved_txt = std::fs::read_to_string(&script_path2).expect("read moved");
        assert!(
            moved_txt.contains("shared.mkv"),
            "H02-11: rebased link should remain valid after Save As: {moved_txt}"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines, clippy::items_after_statements)]
    fn w17_12_15_prefs_second_sub_folds_find_hotkeys_and_gpu_align() {
        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());

        // Opus-#10, H01-06, H01-12: prefs wiring for max_recent_files (64), check_for_updates
        // bidirectional opt_in, TimingPrefs, ViewMode from show_video/show_audio, log_max_entries.
        app.shell.settings.general.max_recent_files = 64;
        app.shell.settings.general.check_for_updates = false;
        app.apply_prefs_to_shell();
        assert_eq!(app.shell.file_menu.max_recent_files, 64);
        assert!(!app.shell.dialogs.update_checker.dialog.opt_in);
        app.shell.settings.general.check_for_updates = true;
        app.shell.settings.timing.adjacent_threshold_ms = 420;
        app.shell.settings.interface.show_video = false;
        app.shell.settings.interface.show_audio = true;
        app.shell.settings.advanced.log_max_entries = 2;
        app.apply_prefs_to_shell();
        assert!(app.shell.dialogs.update_checker.dialog.opt_in);
        assert_eq!(app.shell.dialogs.models.tpp.adjacent_threshold_ms, 420);
        assert_eq!(app.shell.layout_state.mode, layout::ViewMode::AudioAndSubs);
        app.push_log_line("a".to_owned());
        app.push_log_line("b".to_owned());
        app.push_log_line("c".to_owned());
        assert_eq!(app.shell.dialogs.log_lines.len(), 2);

        // H05-09 & H05-12: global hotkeys hook executes + rolls back on error; unknown cmds fail.
        static HOOK_ERR: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        fn test_hk_hook(enable: bool) -> Result<(), String> {
            if enable && HOOK_ERR.load(std::sync::atomic::Ordering::Acquire) {
                return Err("RegisterHotKey denied".to_owned());
            }
            Ok(())
        }
        app.set_global_hotkeys_hook(test_hk_hook);
        HOOK_ERR.store(true, std::sync::atomic::Ordering::Release);
        app.execute_command("app/toggle/global_hotkeys")
            .expect("toggle error handled");
        assert!(!app.is_global_hotkeys_enabled());
        assert!(app.notice.is_some());
        app.notice = None;
        HOOK_ERR.store(false, std::sync::atomic::Ordering::Release);
        app.execute_command("app/toggle/global_hotkeys")
            .expect("toggle enable");
        assert!(app.is_global_hotkeys_enabled());
        assert!(
            app.execute_command("bogus/w17_unknown_command_id").is_err(),
            "H05-12: unknown command must return Err instead of swallowing silently"
        );

        // W17-12: none of the line-insert commands steal keyboard focus to EditBox.
        for cmd in [
            "subtitle/insert/before",
            "subtitle/insert/after",
            "subtitle/insert/after/smart",
            "subtitle/insert/after/videotime",
        ] {
            app.shell.editbox.request_focus = false;
            app.execute_command(cmd).expect("insert cmd");
            assert!(
                !app.shell.editbox.request_focus,
                "W17-12: `{cmd}` must keep focus off EditBox"
            );
        }

        // W17-15: sync_audio_snap_and_spans honors modes 0..=3 & include_commented_inactive.
        let span_script = parse_ass(
            "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
             Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Prev0\n\
             Comment: 0,0:00:02.50,0:00:03.50,Default,,0,0,0,,PrevComment\n\
             Dialogue: 0,0:00:04.00,0:00:05.00,Default,,0,0,0,,Active2\n\
             Dialogue: 0,0:00:06.00,0:00:07.00,Default,,0,0,0,,Next3\n\
             Dialogue: 0,0:00:25.00,0:00:26.00,Default,,0,0,0,,Far4\n",
        )
        .value;
        let mut audio_app = EditorApp::new_without_demo_media(span_script);
        audio_app.shell.audio.viewport.width_px = 1000.0;
        audio_app.shell.audio.viewport.ms_per_px = 10.0; // [0..10_000] ms
        audio_app.shell.audio.viewport.scroll_to_ms(0.0, true);
        audio_app.shell.doc.set_selection(Some(2), &[2]);

        audio_app.shell.audio.inactive_lines_mode = 0;
        audio_app.sync_audio_snap_and_spans();
        assert_eq!(audio_app.shell.audio.inactive_spans.len(), 0);

        audio_app.shell.audio.inactive_lines_mode = 1;
        audio_app.shell.audio.include_commented_inactive = false;
        audio_app.sync_audio_snap_and_spans();
        assert_eq!(
            audio_app.shell.audio.inactive_spans.len(),
            1,
            "W18-UI-10: Previous line only must skip Comment row 1 and return Dialogue row 0"
        );
        assert_eq!(audio_app.shell.audio.inactive_spans[0].start_ms, 1_000);
        audio_app.shell.audio.include_commented_inactive = true;
        audio_app.sync_audio_snap_and_spans();
        assert_eq!(audio_app.shell.audio.inactive_spans.len(), 1);
        assert_eq!(audio_app.shell.audio.inactive_spans[0].start_ms, 2_500);

        // Opus #14: toggling row 0 to Comment directly on shell.doc bumps non_text_revision and clears span.
        audio_app.shell.audio.include_commented_inactive = false;
        audio_app.sync_audio_snap_and_spans();
        assert_eq!(audio_app.shell.audio.inactive_spans.len(), 1);
        let ev0_before = audio_app
            .shell
            .doc
            .script()
            .events()
            .next()
            .expect("ev0")
            .clone();
        let mut ev0_after = ev0_before.clone();
        ev0_after.set_kind(EventKind::Comment);
        audio_app
            .shell
            .doc
            .commit(
                "comment row 0",
                EditCommand::ModifyEvent {
                    index: 0,
                    before: Box::new(ev0_before),
                    after: Box::new(ev0_after),
                },
                CommitType::ORDER,
            )
            .expect("comment row 0");
        audio_app.sync_audio_snap_and_spans();
        assert_eq!(audio_app.shell.audio.inactive_spans.len(), 0);
        audio_app
            .execute_command("edit/undo")
            .expect("undo comment row 0");
        audio_app.shell.audio.include_commented_inactive = true;

        audio_app.shell.audio.inactive_lines_mode = 2;
        audio_app.sync_audio_snap_and_spans();
        assert_eq!(audio_app.shell.audio.inactive_spans.len(), 2);

        audio_app.shell.audio.inactive_lines_mode = 3;
        audio_app.shell.audio.include_commented_inactive = false;
        audio_app.sync_audio_snap_and_spans();
        assert_eq!(
            audio_app.shell.audio.inactive_spans.len(),
            2,
            "Mode 3 visible [0..10_000] excluding comment should include rows 0 and 3 (not 1 or 4)"
        );

        // H03-05, H03-06, H03-07, H03-08: split strips fold marker; move honors visible_slice();
        // find_replace Style uses STYLES commit; Stage1 clear_redo fires when non-tracked commit drops redo.
        let mut fold_script = parse_ass(
            "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
             Dialogue: 0,0:00:00.00,0:00:05.00,Keep,,0,0,0,,{=1}Alpha\n\
             Dialogue: 0,0:00:05.00,0:00:07.00,Hide,,0,0,0,,Hidden\n\
             Dialogue: 0,0:00:07.00,0:00:09.00,Keep,,0,0,0,,Beta\n",
        )
        .value;
        ass_core::write_folds(
            &mut fold_script,
            &[ass_core::FoldRange {
                start: 0,
                end: 2,
                collapsed: false,
                id: 1,
            }],
        );
        let mut grid_app = EditorApp::new_without_demo_media(fold_script);
        grid_app.shell.grid.filter.open = true;
        grid_app.shell.grid.filter.text = "Alpha".to_owned();
        grid_app.shell.grid.filter.text = String::new();
        grid_app.shell.grid.filter.actor.clear();
        grid_app.shell.grid.filter.style = "Keep".to_owned();
        grid_app.sync_ui_from_doc();
        assert_eq!(grid_app.shell.grid.model.visible_slice(), Some(&[0, 2][..]));
        grid_app.shell.doc.set_selection(Some(2), &[2]);
        grid_app
            .execute_command("grid/move/up")
            .expect("filtered move up");
        assert_eq!(
            grid_app
                .shell
                .doc
                .script()
                .events()
                .nth(1)
                .expect("hidden row 1")
                .text(),
            "Hidden",
            "H03-06: filtered hidden row 1 must stay untouched at index 1"
        );
        assert!(
            grid_app
                .shell
                .doc
                .script()
                .events()
                .next()
                .expect("row 0")
                .text()
                .contains("Beta")
        );

        let rev_before = grid_app.shell.doc.non_text_revision();
        let replaced = grid_app
            .apply_find_replace(FindReplaceOptions {
                query: "Keep",
                replacement: "Renamed",
                field: ass_tools::SearchField::Style,
                case_sensitive: false,
                use_regex: false,
                skip_tags: false,
                scope: ass_tools::SearchScope::All,
            })
            .expect("find replace style");
        assert_eq!(replaced, 2);
        assert!(
            grid_app.shell.doc.non_text_revision() > rev_before,
            "H03-07: Style replacement must bump non_text_revision"
        );

        // H08-01 + V04-NEW-01 + H04-12: rotated GPU snapshot-only VideoProvider with \pos seed.
        struct RotatedGpuVideo(keyframes::Timecodes, Vec<u32>);
        impl VideoProvider for RotatedGpuVideo {
            fn width(&self) -> u32 {
                64
            }
            fn height(&self) -> u32 {
                32
            }
            fn frame_count(&self) -> u32 {
                10
            }
            fn timecodes(&self) -> &keyframes::Timecodes {
                &self.0
            }
            fn keyframes(&self) -> &[u32] {
                &self.1
            }
            fn frame_rgba(&self, _f: u32) -> Option<&[u8]> {
                None
            }
            fn display_rotation_deg(&self) -> i32 {
                90
            }
            fn capture_snapshot_rgba(&mut self, _f: u32, raw: bool) -> Option<(u32, u32, Vec<u8>)> {
                if !raw {
                    return None;
                }
                Some((64, 32, vec![180; 64 * 32 * 4]))
            }
        }
        let align_script = parse_ass(
            "[Script Info]\nScriptType: v4.00+\nPlayResX: 32\nPlayResY: 64\n\n\
             [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
             Dialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,{\\pos(10,12)}Sign\n",
        )
        .value;
        let mut align_app = EditorApp::new_without_demo_media(align_script);
        let tc = keyframes::Timecodes::from_cfr(24, 1).expect("24fps");
        align_app.attach_video_provider(Box::new(RotatedGpuVideo(tc, vec![0])), None);
        assert_eq!(align_app.upright_video_dimensions(), (32, 64));
        align_app.shell.doc.set_selection(Some(0), &[0]);
        let opts = align_app.default_align_options_for_active(0);
        assert_eq!(
            align_app.default_align_seed_for_active(0, 32, 64, &opts),
            (10, 12)
        );
        align_app
            .execute_command("video/align")
            .expect("H08-01 + V04-NEW-01: GPU rotated video/align must succeed");

        // H03-01: SecondSub Undo/Redo syncs EditBox cache, text_buf, and dirty flags immediately.
        let sec_dir = tempfile::tempdir().expect("sec tempdir");
        let sec_p = sec_dir.path().join("sec.ass");
        std::fs::write(
            &sec_p,
            "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,InitialSec\n",
        )
        .expect("write sec");
        align_app.open_second_subtitle(&sec_p).expect("open sec");
        align_app.shell.second_sub_ui.editable = true;
        if let Some(ref mut sec) = align_app.second_sub {
            sec.set_mode(second_sub::SecondSubMode::Editable);
            let before_ev = sec.doc.script().events().next().expect("ev0").clone();
            let mut after_ev = before_ev.clone();
            after_ev.set_text("EditedSec");
            let cmd = EditCommand::ModifyEvent {
                index: 0,
                before: Box::new(before_ev),
                after: Box::new(after_ev),
            };
            sec.commit_edit(cmd, CommitType::TEXT, "edit sec")
                .expect("commit sec");
        }
        align_app.set_second_subtitle_edit_target(second_sub::EditTarget::Second);
        align_app.execute_command("edit/undo").expect("undo sec");
        assert_eq!(align_app.shell.editbox.text_buf, "InitialSec");
        assert!(!align_app.shell.file_menu.second_sub_dirty);
        assert!(!second_sub_bridge::second_sub_has_unsaved_changes(
            align_app.second_sub.as_ref().expect("sec")
        ));
        align_app.execute_command("edit/redo").expect("redo sec");
        assert_eq!(align_app.shell.editbox.text_buf, "EditedSec");
        assert!(align_app.shell.file_menu.second_sub_dirty);
        assert!(second_sub_bridge::second_sub_has_unsaved_changes(
            align_app.second_sub.as_ref().expect("sec")
        ));

        // H03-05: split_selected_at_video_frame strips `{=<fold_id>}` from the second half.
        let mut split_s = parse_ass(
            "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
             Dialogue: 0,0:00:00.00,0:00:04.00,Default,,0,0,0,,{=1}SplitMe\n",
        )
        .value;
        ass_core::write_folds(
            &mut split_s,
            &[ass_core::FoldRange {
                start: 0,
                end: 0,
                collapsed: false,
                id: 1,
            }],
        );
        let mut split_app = EditorApp::new_without_demo_media(split_s);
        split_app.attach_video_provider(
            Box::new(DummyVideoProvider::new(320, 180, 24_000, 120)),
            None,
        );
        if let Some(ref mut pb) = split_app.shell.playback {
            pb.seek_line_start(2_000);
        }
        split_app.shell.doc.set_selection(Some(0), &[0]);
        split_app
            .execute_command("edit/line/split/before")
            .expect("split before frame");
        let second_ev = split_app
            .shell
            .doc
            .script()
            .events()
            .nth(1)
            .expect("second half");
        assert!(
            !second_ev.text().starts_with("{=1}"),
            "H03-05: split second half must strip {{=1}} fold prefix, got {:?}",
            second_ev.text()
        );

        // H03-08 & V02-NEW-03: Stage1 redo cleared on non-tracked commit + localized clean_whitespace.
        split_app.stage1_tracker.begin_stage1();
        split_app
            .shell
            .doc
            .amend_text(0, "typing", "Double  spaces")
            .expect("amend");
        split_app.shell.doc.flush_amend().expect("flush");
        split_app.stage1_tracker.record_commit_at_depth(
            split_app.shell.doc.undo_len(),
            &[(
                split_app
                    .shell
                    .doc
                    .script()
                    .events()
                    .next()
                    .expect("ev")
                    .stable_id(),
                reconcile::BoundaryKind::Start,
                reconcile::TimingProvenance::KeyframeSnapped { frame: 1 },
                AssTime::from_cs(100),
            )],
        );
        split_app
            .execute_command("edit/undo")
            .expect("undo tracked");
        assert_eq!(split_app.stage1_tracker.tracked_line_count(), 0);
        split_app.stage1_tracker.clear_redo();
        split_app
            .stage1_tracker
            .on_redo_to_depth(split_app.shell.doc.undo_len().saturating_add(1));
        assert_eq!(
            split_app.stage1_tracker.tracked_line_count(),
            0,
            "V02-NEW-03: clear_redo must prevent stale provenance replay"
        );
        split_app.shell.settings.general.language = "vi_VN".to_owned();
        split_app.apply_prefs_to_shell();
        split_app
            .shell
            .dialogs
            .hlouis_clean_opts
            .collapse_internal_spaces = true;
        split_app
            .execute_command("hlouis/clean_whitespace")
            .expect("open clean whitespace vi");
        assert_eq!(
            split_app.shell.dialogs.open,
            Some(ActiveDialog::HlouisCleanWhitespace)
        );
        split_app
            .execute_command("dialog/hlouis_clean/apply")
            .expect("clean whitespace vi");
        assert!(
            !split_app.shell.status_message.is_empty(),
            "hlouis/clean_whitespace must emit status message"
        );

        // H15-08: open_wav_audio clears stale vad_scan_rx & vad_scan_pending_key.
        let wav_p = sec_dir.path().join("tone.wav");
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 16_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        {
            let mut w = hound::WavWriter::create(&wav_p, spec).expect("create wav");
            for _ in 0..8_000 {
                w.write_sample(0i16).expect("sample");
            }
            w.finalize().expect("finalize");
        }
        let (_tx, rx) = std::sync::mpsc::channel();
        split_app.transport.vad_scan_rx = Some(rx);
        split_app.transport.vad_scan_pending_key = Some("stale".to_owned());
        split_app.open_wav_audio(&wav_p).expect("open wav");
        assert_ne!(
            split_app.transport.vad_scan_pending_key.as_deref(),
            Some("stale"),
            "H15-08: open_wav_audio must replace stale pending VAD key when smart_timing starts a new scan"
        );
        let (_tx2, rx2) = std::sync::mpsc::channel();
        split_app.shell.settings.audio.smart_timing = false;
        split_app.transport.vad_scan_rx = Some(rx2);
        split_app.transport.vad_scan_pending_key = Some("stale-off".to_owned());
        split_app
            .open_wav_audio(&wav_p)
            .expect("open wav smart off");
        assert!(split_app.transport.vad_scan_rx.is_none());
        assert!(split_app.transport.vad_scan_pending_key.is_none());

        // BUG-S6-1: on_every_change wakeup honors 1.5s cooldown after first autosave.
        split_app.shell.settings.autosave.enabled = true;
        split_app.shell.settings.autosave.on_every_change = true;
        let _ = split_app.shell.doc.amend_text(0, "typing", "burst");
        split_app.shell.last_autosave_ns = 0;
        let d0 = split_app
            .next_autosave_repaint_delay(1_000_000_000)
            .expect("immediate first wakeup");
        assert!(d0 <= std::time::Duration::from_millis(10));
        split_app.shell.last_autosave_ns = 1_000_000_000;
        let d1 = split_app
            .next_autosave_repaint_delay(1_020_000_000)
            .expect("debounced cooldown wakeup");
        assert!(
            d1 >= std::time::Duration::from_millis(1_400),
            "expected >=1.4s cooldown wakeup, got {d1:?}"
        );
    }

    #[test]
    fn w18_opus01_lossy_encoding_prompt_second_sub_and_unsaved_continuation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let main_path = dir.path().join("main.ass");
        let sec_path = dir.path().join("sec_sjis.ass");
        let ass_base = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,Hello\n";
        fs::write(&main_path, ass_base).expect("write main");
        fs::write(&sec_path, ass_base).expect("write sec");

        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        app.autosave_cfg.autosave_dir = dir.path().join("autosave");
        app.open_file(&main_path).expect("open main");
        app.open_second_subtitle(&sec_path).expect("open sec");
        app.set_second_subtitle_mode(second_sub::SecondSubMode::Editable);
        let sec = app.second_sub.as_mut().expect("sec");
        sec.doc.set_encoding_metadata("Shift-JIS", false);
        sec.doc
            .amend_text(0, "typing", "Second 🔥 unmappable")
            .expect("amend sec");
        sec.doc.flush_amend().expect("flush sec");

        let before_disk = fs::read(&sec_path).expect("read sec before");
        app.shell.file_menu.pending_unsaved_action =
            Some(ui_shell::file_menu_state::UnsavedPendingAction::NewSubtitles);
        let err = file_menu::run_file_menu_host_command(
            &mut app,
            "file/unsaved/save_and_continue",
            &egui::Context::default(),
        )
        .expect_err("second lossy save opens prompt");
        assert!(matches!(err, AppError::UnmappableEncoding { .. }));
        assert_eq!(
            app.shell.dialogs.open,
            Some(ActiveDialog::LossyEncodingPrompt)
        );
        assert_eq!(
            app.shell.dialogs.lossy_encoding_prompt.target,
            dialogs_model::LossyEncodingTarget::Second
        );
        assert!(app.shell.dialogs.lossy_encoding_prompt.unmappable_count >= 1);
        assert_eq!(fs::read(&sec_path).expect("read sec after"), before_disk);

        // Save as UTF-8 executes the queued NewSubtitles continuation cleanly!
        app.execute_command("dialog/lossy_encoding/save_utf8")
            .expect("save utf8 + continue");
        let saved = fs::read_to_string(&sec_path).expect("read utf8 sec");
        assert!(saved.contains("Second 🔥 unmappable"));
        assert!(
            app.current_path.is_none(),
            "NewSubtitles continuation must run"
        );
        assert!(app.shell.file_menu.pending_unsaved_action.is_none());
    }

    #[test]
    fn w18_opus02_ui11_karaoke_amend_text_and_dirty_draft_guard() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("kara_draft.ass");
        let raw = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,Hello\n";
        fs::write(&path, raw).expect("write");

        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        app.autosave_cfg.autosave_dir = dir.path().join("autosave");
        app.open_file(&path).expect("open");
        app.shell.doc.set_selection(Some(0), &[0]);
        app.shell
            .doc
            .amend_text(0, "typing", "Hello world")
            .expect("amend world");

        // Toggling Karaoke Mode while amend_text is uncommitted must read "Hello world", NOT "Hello"!
        app.execute_command("audio/karaoke/toggle")
            .expect("toggle karaoke");
        let rebuilt = app.shell.karaoke.as_ref().expect("karaoke").rebuild_text();
        assert!(
            rebuilt.contains("world"),
            "W18-UI-11: karaoke controller must include uncommitted EditBox text, got {rebuilt:?}"
        );

        // Split syllable with auto_commit = false -> dirty draft survives Actor edit and guards close/save.
        app.shell.audio.auto_commit = false;
        app.shell
            .karaoke
            .as_mut()
            .expect("kara")
            .split_at(0, 5)
            .expect("split syllable");
        assert!(app.shell.karaoke.as_ref().expect("kara").is_dirty());
        assert!(app.has_unsaved_changes());

        // Flush amend and commit actor change on same line without wiping dirty split.
        app.shell.doc.flush_amend().expect("flush amend");
        let ev0 = app.shell.doc.script().events().next().expect("ev0").clone();
        let mut ev0_actor = ev0.clone();
        ev0_actor.set_name("Lead");
        app.commit_and_sync(
            "set actor",
            EditCommand::ModifyEvent {
                index: 0,
                before: Box::new(ev0),
                after: Box::new(ev0_actor),
            },
            CommitType::TEXT,
        )
        .expect("actor edit");
        assert!(
            app.shell.karaoke.as_ref().expect("kara").is_dirty(),
            "Opus #2: auto_commit=false split draft must survive metadata edit"
        );

        // Save commits the dirty karaoke split into disk file cleanly.
        app.save_as(&path).expect("save flushes karaoke");
        let on_disk = fs::read_to_string(&path).expect("read saved");
        assert!(on_disk.contains(r"{\k") && on_disk.contains("world"));
    }

    #[test]
    fn w18_opus03_aux_keyframes_and_timecodes_preserve_scripts_and_multidrop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sub_path = dir.path().join("ep01.ass");
        let sec_path = dir.path().join("ep01_sec.ass");
        let kf_path = dir.path().join("ep01.keyframes.txt");
        let tc_path = dir.path().join("notes.txt");
        let drop_ass = dir.path().join("next_ep.ass");
        let ass_src = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,KeepMe\n";
        fs::write(&sub_path, ass_src).expect("write sub");
        fs::write(&sec_path, ass_src).expect("write sec");
        fs::write(&drop_ass, ass_src).expect("write next");
        fs::write(&kf_path, "# keyframe format v1\nfps 23.976\n0\n48\n96\n").expect("write kf");
        fs::write(&tc_path, "# timestamp format v2\n0\n42\n83\n125\n").expect("write tc");

        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        app.autosave_cfg.autosave_dir = dir.path().join("autosave");
        app.open_file(&sub_path).expect("open sub");
        app.open_second_subtitle(&sec_path).expect("open sec");
        app.shell
            .doc
            .amend_text(0, "edit", "KeepDirtyLine")
            .expect("dirty main");
        app.shell.doc.flush_amend().expect("flush dirty");

        // Drop keyframes + timestamp-v2 .txt + another .ass together!
        app.shell.dropped_files = vec![drop_ass.clone(), kf_path.clone(), tc_path.clone()];
        let ctx = egui::Context::default();
        ctx.run_ui(egui::RawInput::default(), |ui| {
            app.show(ui, &FallbackClock);
        })
        .textures_delta
        .clear();
        assert_eq!(app.current_path.as_ref(), Some(&sub_path));
        assert!(app.second_sub.is_some());
        // FILE-NEW-04: dropped sidecars must wait for UnsavedChangesPrompt confirmation
        // instead of mutating the dirty document's active session.
        assert_eq!(app.shell.loaded_keyframes, [] as [u32; 0]);
        assert!(app.shell.loaded_timecodes.is_none());
        assert!(app.shell.keyframes_path.is_none());
        assert!(app.shell.timecodes_path.is_none());
        assert_eq!(
            app.shell.file_menu.pending_unsaved_action,
            Some(ui_shell::file_menu_state::UnsavedPendingAction::OpenRecent(
                drop_ass.clone()
            ))
        );

        app.shell.dialogs.open = None;
        app.shell.file_menu.pending_unsaved_action = None;
        app.shell.file_menu.pending_recent_open = Some(drop_ass.clone());
        app.shell
            .pending_commands
            .push("subtitle/open/recent".to_owned());
        let ctx2 = egui::Context::default();
        ctx2.run_ui(egui::RawInput::default(), |ui| {
            app.show(ui, &FallbackClock);
        })
        .textures_delta
        .clear();
        assert_eq!(app.current_path.as_ref(), Some(&drop_ass));
        assert_eq!(app.shell.loaded_keyframes, vec![0, 48, 96]);
        assert!(app.shell.loaded_timecodes.is_some());
        assert_eq!(app.shell.keyframes_path.as_ref(), Some(&kf_path));
        assert_eq!(app.shell.timecodes_path.as_ref(), Some(&tc_path));
    }

    const W19_ASS: &str = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,Line\n";

    fn w19_app(dir: &Path) -> EditorApp {
        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        app.autosave_cfg.autosave_dir = dir.join("autosave");
        app
    }

    fn w19_make_dirty(app: &mut EditorApp, text: &str) {
        app.shell.doc.amend_text(0, "edit", text).expect("amend");
        app.shell.doc.flush_amend().expect("flush");
    }

    fn w19_frame(app: &mut EditorApp) {
        let ctx = egui::Context::default();
        ctx.run_ui(egui::RawInput::default(), |ui| {
            app.show(ui, &FallbackClock);
        })
        .textures_delta
        .clear();
    }

    #[test]
    fn w23_show_original_refreshes_after_file_open_reuses_document_slot() {
        struct OpenPath(Option<PathBuf>);
        impl media::FileDialogs for OpenPath {
            fn pick_file(&mut self, kind: media::PickKind) -> Option<PathBuf> {
                assert_eq!(kind, media::PickKind::Subtitles);
                self.0.take()
            }
            fn pick_save(&mut self, _suggested: &str) -> Option<PathBuf> {
                None
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let first = dir.path().join("first.ass");
        let second = dir.path().join("second.ass");
        let second_source = "Dialogue: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,B second\n";
        let a = W19_ASS.replace(",,Line\n", ",,A original\n");
        let b = W19_ASS.replace(",,Line\n", ",,B original\n") + second_source;
        fs::write(&first, a).expect("write first ASS");
        fs::write(&second, &b).expect("write second ASS");
        let mut app = w19_app(dir.path());
        // Start with A before the first paint, as when launching with an ASS file.
        // This captures a real A snapshot without depending on Untitled's blank row.
        app.open_file(&first).expect("open first ASS on startup");
        assert_eq!(app.current_path.as_ref(), Some(&first));
        app.shell.editbox.show_original = true;
        w19_frame(&mut app);
        assert_eq!(app.shell.editbox.original_snapshot, "A original");
        let doc_id = app.shell.doc.instance_id();
        let revision = app.shell.doc.revision();
        let non_text_revision = app.shell.doc.non_text_revision();
        let script_slot = std::ptr::from_ref(app.shell.doc.script()).addr();
        assert_eq!(app.shell.doc.active_line(), Some(0));

        app.file_dialogs = Some(Box::new(OpenPath(Some(second.clone()))));
        app.execute_command("subtitle/open").expect("File Open");
        // Drain the native-picker command, then paint the newly installed document.
        w19_frame(&mut app);
        w19_frame(&mut app);
        assert_eq!(app.current_path.as_ref(), Some(&second));
        assert_eq!(app.shell.doc.active_line(), Some(0));
        assert_eq!(app.shell.doc.revision(), revision);
        assert_eq!(app.shell.doc.non_text_revision(), non_text_revision);
        assert_ne!(app.shell.doc.instance_id(), doc_id);
        assert_eq!(
            std::ptr::from_ref(app.shell.doc.script()).addr(),
            script_slot
        );
        assert!(app.shell.editbox.show_original);
        assert_eq!(app.shell.editbox.text_buf, "B original");
        assert_eq!(app.shell.editbox.original_snapshot, "B original");

        w19_make_dirty(&mut app, "B edited");
        w19_frame(&mut app);
        assert_eq!(app.shell.editbox.text_buf, "B edited");
        assert_eq!(app.shell.editbox.original_snapshot, "B original");
        app.shell.doc.set_selection(Some(1), &[1]);
        w19_frame(&mut app);
        assert_eq!(app.shell.editbox.original_snapshot, "B second");
        assert_eq!(fs::read_to_string(second).expect("read second ASS"), b);
    }

    #[test]
    fn w19_video_offsets_follow_replaced_document_at_same_row_and_revision() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("old.ass");
        let old = W19_ASS.replace("0:00:01.00,0:00:03.00", "0:00:08.70,0:00:09.70");
        std::fs::write(&path, old).expect("write ASS");
        let mut app = w19_app(dir.path());
        app.open_file(&path).expect("open ASS");
        app.attach_video_provider(Box::new(DummyVideoProvider::new(320, 180, 300, 2)), None);
        let ctx = egui::Context::default();
        let paint = |app: &mut EditorApp| {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1280.0, 800.0),
                )),
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| app.show(ui, &FallbackClock));
            out.textures_delta.clear();
            out.shapes
        };
        let readout = |app: &mut EditorApp| {
            app.shell.playback.as_mut().expect("video").seek_frame(53);
            let frame = paint(app);
            assert_eq!(
                app.shell
                    .playback
                    .as_ref()
                    .expect("video")
                    .current_time_ms(),
                2_211
            );
            frame
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Text(t) if t.galley.text().contains("ms; ") => {
                        Some(t.galley.text().to_owned())
                    }
                    _ => None,
                })
                .expect("rendered video offset")
        };
        paint(&mut app);
        assert_eq!(readout(&mut app), "-6489ms; -7489ms");
        let revision = app.shell.doc.non_text_revision();
        app.execute_command("subtitle/new").expect("Ctrl+N");
        paint(&mut app);
        assert_eq!(app.shell.doc.active_line(), Some(0));
        assert_eq!(app.shell.doc.non_text_revision(), revision);
        assert_eq!(readout(&mut app), "+2211ms; -2789ms");
        assert_eq!(
            app.shell.audio.active_selection,
            timing_controller::TimeRangeMs {
                start_ms: 0,
                end_ms: 5_000
            }
        );
        let lookups = app.shell.active_timing_lookups();
        app.shell.playback.as_mut().expect("video").seek_frame(80);
        paint(&mut app);
        assert_eq!(app.shell.active_timing_lookups(), lookups);
        app.open_file(&path).expect("reopen ASS");
        paint(&mut app);
        assert_eq!(readout(&mut app), "-6489ms; -7489ms");

        // The cache also runs while the video pane is closed.
        app.close_video();
        app.execute_command("subtitle/new")
            .expect("Ctrl+N without video");
        paint(&mut app);
        app.attach_video_provider(Box::new(DummyVideoProvider::new(320, 180, 300, 2)), None);
        paint(&mut app);
        assert_eq!(readout(&mut app), "+2211ms; -2789ms");
    }

    /// Returns the queued paths in order; an exhausted list means the user cancelled.
    struct W19SaveDialogs(VecDeque<PathBuf>);
    impl media::FileDialogs for W19SaveDialogs {
        fn pick_file(&mut self, _kind: media::PickKind) -> Option<PathBuf> {
            None
        }
        fn pick_save(&mut self, _suggested_name: &str) -> Option<PathBuf> {
            self.0.pop_front()
        }
    }

    #[test]
    fn w19_h1_replaced_stale_autosave_job_never_blocks_later_autosaves() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempfile::tempdir().expect("tempdir");
        let mut app = w19_app(dir.path());
        let gate = Arc::new(AtomicBool::new(false));
        let worker_gate = Arc::clone(&gate);
        let started = Arc::new(AtomicBool::new(false));
        let worker_started = Arc::clone(&started);
        app.ensure_autosave_worker()
            .expect("worker")
            .enqueue_snapshot("blocker", move || {
                worker_started.store(true, Ordering::Release);
                let t0 = std::time::Instant::now();
                while !worker_gate.load(Ordering::Acquire) && t0.elapsed().as_secs() < 20 {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                Vec::new()
            })
            .expect("blocker");
        let t0 = std::time::Instant::now();
        while !started.load(Ordering::Acquire) {
            assert!(t0.elapsed().as_secs() < 10, "worker must start");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        app.enqueue_autosave_bytes("doc".to_owned(), b"v1".to_vec(), 1, 0, None)
            .expect("v1");
        app.cancel_pending_autosaves();
        app.enqueue_autosave_bytes("doc".to_owned(), b"v2".to_vec(), 2, 0, None)
            .expect("v2");
        assert_eq!(app.autosave_in_flight, 1);
        gate.store(true, Ordering::Release);
        // Take the blocker's own result, so v2 is the only result left for the app.
        let _ = app.autosave_worker.as_ref().expect("worker").recv_result();
        let t0 = std::time::Instant::now();
        while app.autosave_in_flight > 0 && t0.elapsed().as_secs() < 5 {
            let _ = app.poll_autosave(0).expect("poll");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(app.autosave_in_flight, 0, "v2 must be accounted for");
        assert_eq!(app.autosave_stale_cancellations, 0);
        assert!(app.autosave_queue.is_empty());
    }

    #[test]
    fn w19_h1_dead_worker_is_replaced_and_saving_main_keeps_second_autosave() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut app = w19_app(dir.path());
        let enq = app
            .ensure_autosave_worker()
            .expect("worker")
            .enqueue_snapshot_tracked("doc", || panic!("test: snapshot panics"))
            .expect("enqueue");
        app.record_enqueued_autosave_job(enq, false, 1, None);
        let t0 = std::time::Instant::now();
        let mut reported = false;
        while !reported && t0.elapsed().as_secs() < 5 {
            reported = app.poll_autosave(0).is_err();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(reported, "a dead worker must be reported");
        assert_eq!(app.autosave_in_flight, 0);
        assert!(app.autosave_worker.is_none());
        app.enqueue_autosave_bytes("doc".to_owned(), b"after".to_vec(), 3, 0, None)
            .expect("fresh worker");
        assert!(app.flush_autosave().expect("flush").is_some());

        let enq = app
            .ensure_autosave_worker()
            .expect("worker")
            .enqueue_bytes_tracked("second", b"sec".to_vec())
            .expect("second");
        app.record_enqueued_autosave_job(enq, true, 9, None);
        app.save_as(&dir.path().join("main.ass"))
            .expect("save main");
        assert!(
            app.has_active_second_autosave_job(),
            "saving the main subtitle must not cancel the second subtitle's autosave"
        );
    }

    #[test]
    fn w19_h2_recovered_second_subtitle_stays_dirty_and_next_open_is_reference_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sec_path = dir.path().join("sec.ass");
        fs::write(&sec_path, W19_ASS).expect("write");
        let mut app = w19_app(dir.path());
        app.open_second_subtitle(&sec_path).expect("open second");
        app.recover_from_path_bytes(&sec_path, W19_ASS.as_bytes(), true);
        w19_frame(&mut app);
        let sec = app.second_sub.as_ref().expect("second");
        assert_eq!(sec.mode, second_sub::SecondSubMode::Editable);
        assert!(
            sec.has_unsaved_changes(),
            "recovered text must stay unsaved"
        );
        assert!(app.has_unsaved_changes(), "closing must prompt");
        assert!(
            app.second_sub_session_lock.is_none(),
            "must not autosave under the old file's name"
        );
        app.open_second_subtitle(&sec_path).expect("open normally");
        assert_eq!(
            app.second_sub.as_ref().expect("second").mode,
            second_sub::SecondSubMode::ReferenceOnly
        );
    }

    fn w19_answer_second_prompt(app: &mut EditorApp, label: &str) {
        use egui_kittest::kittest::Queryable as _;
        assert!(app.second_sub_close_prompt_open);
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(800.0, 600.0))
            .with_accessibility_check(false)
            .build_ui(|ui| {
                if app.second_sub_close_prompt_open {
                    app.show_second_sub_close_prompt(ui.ctx());
                }
            });
        harness.run();
        harness.get_by_label(label).click();
        harness.run_steps(3);
        drop(harness);
        assert!(!app.second_sub_close_prompt_open);
        assert!(app.pending_second_sub_action.is_none());
    }

    const W23_VTT: &str = "WEBVTT\n\nsign-A\n00:00:01.000 --> 00:00:02.500 line:20% position:72% size:25% align:start\nBefore\n\nsign-B\n00:00:03.000 --> 00:00:04.500 align:end\nUntouched\n\n";

    fn dirty_second_vtt(dir: &Path) -> (EditorApp, PathBuf) {
        let path = dir.join("secondary.VTT");
        fs::write(&path, W23_VTT).unwrap();
        let mut app = w19_app(dir);
        app.autosave_cfg.backup_dir = dir.join("backup");
        app.open_second_subtitle(&path).unwrap();
        app.set_second_subtitle_mode(second_sub::SecondSubMode::Editable);
        app.set_second_subtitle_edit_target(second_sub::EditTarget::Second);
        let sec = app.second_sub.as_mut().unwrap();
        sec.doc.amend_text(0, "typing", "After").unwrap();
        sec.autosave_enqueued_commit = Some(sec.doc.commit_id());
        app.shell.file_menu.suppress_non_ass_save_notice = true;
        (app, path)
    }

    fn assert_unsaved_vtt(app: &EditorApp, path: &Path) {
        assert_eq!(fs::read_to_string(path).unwrap(), W23_VTT);
        assert!(!app.close_confirmed);
        let sec = app.second_sub.as_ref().unwrap();
        assert_eq!(sec.path.as_deref(), Some(path));
        assert!(sec.doc.is_dirty());
        assert_eq!(sec.doc.effective_event_text(0), Some("After"));
        assert_eq!(sec.autosave_enqueued_commit, Some(sec.doc.commit_id()));
        let snapshot = app.crash_recovery_snapshots().1.unwrap();
        assert_eq!(snapshot.events().next().unwrap().text(), "After");
    }

    #[test]
    fn second_vtt_direct_save_never_skips_confirmation() {
        for command in ["subtitle/second/save", "subtitle/save"] {
            let dir = tempfile::tempdir().unwrap();
            let (mut app, path) = dirty_second_vtt(dir.path());
            app.execute_command(command).unwrap();
            assert_unsaved_vtt(&app, &path);
            assert!(app.shell.file_menu.modal.is_some());
        }
    }

    #[test]
    fn second_vtt_save_on_close_must_defer_writing_and_closing() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, path) = dirty_second_vtt(dir.path());
        app.shell.settings.general.save_on_close = true;
        assert!(
            !app.request_close(),
            "close was accepted before explicit confirmation"
        );
        assert_unsaved_vtt(&app, &path);
        assert!(app.shell.file_menu.modal.is_some());
    }

    #[test]
    fn second_vtt_explicit_save_as_still_warns_when_generic_notice_is_suppressed() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, path) = dirty_second_vtt(dir.path());
        let out = dir.path().join("chosen.vtt");
        app.file_dialogs = Some(Box::new(W19SaveDialogs(VecDeque::from([out.clone()]))));
        assert!(!file_menu::save_as_interactive(&mut app, true).unwrap());
        assert!(!out.exists());
        assert_unsaved_vtt(&app, &path);
        assert!(app.shell.file_menu.modal.is_some());
        second_vtt_click(&mut app, "Save VTT anyway");
        assert_eq!(fs::read_to_string(&path).unwrap(), W23_VTT);
        let saved = fs::read_to_string(&out).unwrap();
        assert!(saved.contains("After") && saved.contains("Untouched"));
        let sec = app.second_sub.as_ref().unwrap();
        assert_eq!(sec.path.as_deref(), Some(out.as_path()));
        assert!(!sec.doc.is_dirty());
    }

    #[test]
    fn w23_core01_second_vtt_confirmation_preserves_a_newer_destination() {
        use ui_shell::file_menu_state::{FileModal, SecondVttChoice};

        let fixture = tempfile::tempdir().expect("isolated fixture");
        let (mut app, source) = dirty_second_vtt(fixture.path());
        let dest = fixture.path().join("existing.vtt");
        fs::write(&dest, b"prior destination").expect("old bytes");
        app.file_dialogs = Some(Box::new(W19SaveDialogs(VecDeque::from([dest.clone()]))));
        assert!(!file_menu::save_as_interactive(&mut app, true).expect("review VTT first"));
        let Some(FileModal::SecondVttSave {
            doc_id,
            dest: chosen,
        }) = app.shell.file_menu.modal.take()
        else {
            panic!("expected the VTT review dialog");
        };
        assert_eq!(chosen, dest);
        fs::write(&dest, b"newer destination").expect("another writer finishes during review");
        app.shell.file_menu.confirmed_second_vtt =
            Some((doc_id, chosen, SecondVttChoice::WriteVtt));
        let err = file_menu::run_file_menu_host_command(
            &mut app,
            "file/non_ass_save_confirmed",
            &egui::Context::default(),
        )
        .expect_err("old confirmation cannot overwrite the newer destination");
        let label = app
            .shell
            .catalog
            .get("save-document-changed")
            .expect("localized message");
        assert!(err.to_string().contains(label), "{err}");
        assert_eq!(fs::read(&dest).expect("destination"), b"newer destination");
        assert_unsaved_vtt(&app, &source);
    }

    #[test]
    fn second_vtt_close_second_then_save_must_not_discard_the_source() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, path) = dirty_second_vtt(dir.path());
        assert!(!app.request_close_second_subtitle());
        w19_answer_second_prompt(&mut app, "Save");
        assert_unsaved_vtt(&app, &path);
        assert!(app.shell.file_menu.modal.is_some());
        second_vtt_click(&mut app, "Cancel");
        assert_unsaved_vtt(&app, &path);
        assert!(!app.request_close_second_subtitle());
        w19_answer_second_prompt(&mut app, "Save");
        second_vtt_click(&mut app, "Save VTT anyway");
        assert!(app.second_sub.is_none());
        assert!(!app.close_confirmed);
        assert!(fs::read_to_string(&path).unwrap().contains("After"));
    }

    #[test]
    fn second_vtt_replaced_document_cannot_consume_stale_confirmation() {
        use ui_shell::file_menu_state::{FileModal, SecondVttChoice};
        let dir = tempfile::tempdir().unwrap();
        let (mut app, path) = dirty_second_vtt(dir.path());
        app.shell.settings.general.save_on_close = true;
        assert!(!app.request_close());
        let Some(FileModal::SecondVttSave { doc_id, dest }) = app.shell.file_menu.modal.take()
        else {
            panic!("expected a WebVTT review");
        };
        app.shell.file_menu.confirmed_second_vtt = Some((doc_id, dest, SecondVttChoice::WriteVtt));
        let other = dir.path().join("replacement.ass");
        fs::write(&other, W19_ASS).unwrap();
        app.open_second_subtitle(&other).unwrap();
        app.set_second_subtitle_mode(second_sub::SecondSubMode::Editable);
        file_menu::run_file_menu_host_command(
            &mut app,
            "file/non_ass_save_confirmed",
            &egui::Context::default(),
        )
        .unwrap();
        assert!(!app.close_confirmed);
        assert!(app.pending_non_ass_continuation.is_none());
        assert_eq!(
            app.second_sub.as_ref().unwrap().path.as_deref(),
            Some(other.as_path())
        );
        assert_eq!(fs::read_to_string(path).unwrap(), W23_VTT);
        assert_eq!(fs::read_to_string(other).unwrap(), W19_ASS);
    }

    fn second_vtt_click(app: &mut EditorApp, label: &str) {
        use egui_kittest::kittest::Queryable as _;
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1120.0, 760.0))
            .with_accessibility_check(false)
            .build_ui(|ui| app.show(ui, &FallbackClock));
        harness.run();
        harness.get_by_label(label).click();
        harness.run_steps(3);
    }

    #[test]
    fn second_vtt_escape_cancels_window_close_and_later_confirmation_does_not_exit() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, path) = dirty_second_vtt(dir.path());
        app.shell.settings.general.save_on_close = true;
        assert!(!app.request_close());
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1120.0, 760.0))
            .with_accessibility_check(false)
            .build_ui(|ui| app.show(ui, &FallbackClock));
        harness.run();
        harness.key_press(egui::Key::Enter);
        harness.run_steps(2);
        harness.key_press(egui::Key::Escape);
        harness.run_steps(3);
        drop(harness);
        assert!(app.shell.file_menu.modal.is_none());
        assert!(app.pending_non_ass_continuation.is_none());
        assert_unsaved_vtt(&app, &path);
        app.execute_command("subtitle/second/save").unwrap();
        second_vtt_click(&mut app, "Save VTT anyway");
        assert!(!app.close_confirmed);
        let saved = fs::read_to_string(path).unwrap();
        assert!(saved.contains("After") && saved.contains("Untouched"));
        assert!(saved.contains("sign-A") && saved.contains("position:72%"));
        let sec = app.second_sub.as_ref().unwrap();
        assert!(!sec.doc.is_dirty());
        assert!(sec.autosave_enqueued_commit.is_none());
    }

    #[test]
    fn second_vtt_save_ass_picker_cancellation_or_non_ass_extension_aborts_exit() {
        for bad_extension in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (mut app, path) = dirty_second_vtt(dir.path());
            let files = if bad_extension {
                VecDeque::from([path.clone()])
            } else {
                VecDeque::new()
            };
            app.file_dialogs = Some(Box::new(W19SaveDialogs(files)));
            app.shell.settings.general.save_on_close = true;
            assert!(!app.request_close());
            second_vtt_click(&mut app, "Save As ASS…");
            assert_unsaved_vtt(&app, &path);
            assert!(app.pending_non_ass_continuation.is_none());
        }
    }

    #[test]
    fn second_vtt_save_ass_keeps_source_and_resumes_window_close() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, path) = dirty_second_vtt(dir.path());
        let other = dir.path().join("edited.ass");
        app.file_dialogs = Some(Box::new(W19SaveDialogs(VecDeque::from([other.clone()]))));
        app.shell.settings.general.save_on_close = true;
        app.shell.set_locale(i18n_catalog::Locale::Vi);
        assert!(!app.request_close());
        second_vtt_click(&mut app, "Lưu thành ASS…");
        assert_eq!(fs::read_to_string(&path).unwrap(), W23_VTT);
        let ass = fs::read_to_string(&other).unwrap();
        assert!(ass.contains("[Events]") && ass.contains("After"));
        let sec = app.second_sub.as_ref().unwrap();
        assert_eq!(sec.path.as_deref(), Some(other.as_path()));
        assert!(!sec.doc.is_dirty());
        assert!(app.second_sub_session_lock.is_some());
        assert!(app.close_confirmed);
    }

    #[test]
    fn second_vtt_close_prompt_save_respects_cancel_without_autosave_on_close() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, path) = dirty_second_vtt(dir.path());
        app.shell.settings.general.save_on_close = false;
        assert!(!app.request_close());
        assert!(app.close_prompt_open);
        second_vtt_click(&mut app, "Save");
        assert_unsaved_vtt(&app, &path);
        second_vtt_click(&mut app, "Cancel");
        assert_unsaved_vtt(&app, &path);
        assert!(app.pending_non_ass_continuation.is_none());
    }

    #[test]
    fn w19_reference_only_protects_unsaved_second_until_save_and_keeps_it_open() {
        use second_sub::{EditTarget, SecondSubMode, VideoSubTarget};
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("second.ass");
        fs::write(&path, W19_ASS).expect("write");
        let mut app = w19_app(dir.path());
        app.open_second_subtitle(&path).expect("open");
        app.set_second_subtitle_mode(SecondSubMode::Editable);
        app.set_second_subtitle_edit_target(EditTarget::Second);
        app.set_second_subtitle_video_target(VideoSubTarget::Second);
        app.second_sub
            .as_mut()
            .expect("second")
            .doc
            .amend_text(0, "edit", "keep this edit")
            .expect("amend");

        app.shell.execute_command("subtitle/second/mode_reference");
        w19_frame(&mut app);
        assert!(app.shell.second_sub_ui.editable);
        assert!(app.shell.file_menu.second_sub_dirty);
        assert!(!app.request_close());
        w19_answer_second_prompt(&mut app, "Cancel");
        let sec = app.second_sub.as_ref().expect("still open");
        assert_eq!(sec.edit_target, EditTarget::Second);
        assert_eq!(sec.video_target, VideoSubTarget::Second);
        assert_eq!(sec.doc.effective_event_text(0), Some("keep this edit"));
        assert_eq!(fs::read_to_string(&path).expect("untouched"), W19_ASS);
        assert!(!app.request_close_second_subtitle());
        w19_answer_second_prompt(&mut app, "Cancel");
        app.execute_command("subtitle/second/open")
            .expect("replace");
        w19_answer_second_prompt(&mut app, "Cancel");

        app.execute_command("subtitle/second/mode_reference")
            .expect("switch");
        w19_answer_second_prompt(&mut app, "Save");
        let sec = app.second_sub.as_ref().expect("reference stays open");
        assert_eq!(sec.mode, SecondSubMode::ReferenceOnly);
        assert_eq!(sec.edit_target, EditTarget::Main);
        assert_eq!(sec.video_target, VideoSubTarget::Main);
        assert!(!app.has_unsaved_changes());
        assert!(!app.shell.second_sub_ui.editable);
        assert!(
            fs::read_to_string(&path)
                .expect("saved")
                .contains("keep this edit")
        );
        assert!(app.request_close_second_subtitle());
    }

    #[test]
    fn w19_reference_only_cancelled_save_as_preserves_recovered_second() {
        use second_sub::SecondSubMode;
        let dir = tempfile::tempdir().expect("tempdir");
        let mut app = w19_app(dir.path());
        let dest = dir.path().join("recovered.ass");
        app.recover_from_path_bytes(&dest, W19_ASS.as_bytes(), true);
        app.file_dialogs = Some(Box::new(W19SaveDialogs(VecDeque::new())));
        app.set_second_subtitle_mode(SecondSubMode::ReferenceOnly);
        w19_answer_second_prompt(&mut app, "Save");
        assert!(app.second_sub_editable_by_recovery);
        assert!(app.has_unsaved_changes());
        assert!(app.shell.second_sub_ui.editable);
        assert!(!dest.exists());
        app.file_dialogs = Some(Box::new(W19SaveDialogs(VecDeque::from([dest.clone()]))));
        app.set_second_subtitle_mode(SecondSubMode::ReferenceOnly);
        w19_answer_second_prompt(&mut app, "Save");
        let sec = app.second_sub.as_ref().expect("still open");
        assert_eq!(sec.mode, SecondSubMode::ReferenceOnly);
        assert_eq!(sec.path.as_deref(), Some(dest.as_path()));
        assert!(fs::read_to_string(&dest).expect("saved").contains("Line"));
        assert!(!app.has_unsaved_changes());
    }

    #[test]
    fn w19_reference_only_rejects_export_before_notice_or_fps_and_keeps_edits() {
        use second_sub::{EditTarget, SecondSubMode, VideoSubTarget};
        let dir = tempfile::tempdir().expect("tempdir");
        for suppress in [false, true] {
            for name in ["copy.txt", "copy.sub"] {
                let mut app = w19_app(dir.path());
                let dest = dir.path().join(name);
                app.recover_from_path_bytes(&dest, W19_ASS.as_bytes(), true);
                app.set_second_subtitle_edit_target(EditTarget::Second);
                app.set_second_subtitle_video_target(VideoSubTarget::Second);
                app.second_sub
                    .as_mut()
                    .expect("second")
                    .doc
                    .amend_text(0, "edit", "Keep me")
                    .expect("edit");
                app.shell.file_menu.suppress_non_ass_save_notice = suppress;
                app.file_dialogs = Some(Box::new(W19SaveDialogs(VecDeque::from([dest.clone()]))));
                app.set_second_subtitle_mode(SecondSubMode::ReferenceOnly);
                w19_answer_second_prompt(&mut app, "Save");

                assert_eq!(
                    app.notice.as_deref(),
                    Some(
                        app.shell
                            .catalog
                            .get("err-second-reference-save-format")
                            .expect("localized")
                    )
                );
                assert!(!dest.exists());
                assert!(app.shell.file_menu.modal.is_none());
                assert!(app.pending_non_ass_continuation.is_none());
                assert!(app.pending_lossy_continuation.is_none());
                assert!(app.second_sub_session_lock.is_none());
                assert!(app.second_sub_editable_by_recovery);
                let sec = app.second_sub.as_ref().expect("second");
                assert!(sec.path.is_none() && sec.has_unsaved_changes());
                assert_eq!(sec.mode, SecondSubMode::Editable);
                assert_eq!(sec.edit_target, EditTarget::Second);
                assert_eq!(sec.video_target, VideoSubTarget::Second);
                assert_eq!(sec.doc.effective_event_text(0), Some("Keep me"));
            }
        }
    }

    #[test]
    fn w19_reference_only_recovers_to_srt_after_notice_and_switches_once() {
        use second_sub::SecondSubMode;
        let dir = tempfile::tempdir().expect("tempdir");
        let mut app = w19_app(dir.path());
        let dest = dir.path().join("recovered.SRT");
        app.recover_from_path_bytes(&dest, W19_ASS.as_bytes(), true);
        app.file_dialogs = Some(Box::new(W19SaveDialogs(VecDeque::from([dest.clone()]))));
        app.set_second_subtitle_mode(SecondSubMode::ReferenceOnly);
        w19_answer_second_prompt(&mut app, "Save");
        assert!(!dest.exists());
        assert!(app.has_unsaved_changes());
        let Some(ui_shell::file_menu_state::FileModal::NonAssSaveNotice(request)) =
            app.shell.file_menu.modal.take()
        else {
            panic!("expected the non-ASS notice before saving");
        };
        app.shell.file_menu.confirmed_non_ass_save = Some(request);
        file_menu::run_file_menu_host_command(
            &mut app,
            "file/non_ass_save_confirmed",
            &egui::Context::default(),
        )
        .expect("save SRT");

        let sec = app.second_sub.as_ref().expect("second");
        assert_eq!(sec.mode, SecondSubMode::ReferenceOnly);
        assert_eq!(sec.path.as_deref(), Some(dest.as_path()));
        assert!(fs::read_to_string(&dest).expect("SRT").contains("-->"));
        assert!(app.second_sub_session_lock.is_some());
        assert!(!app.has_unsaved_changes());
        assert!(!app.second_sub_close_prompt_open);
        assert!(app.pending_second_sub_action.is_none());
        assert!(app.pending_non_ass_continuation.is_none());
    }

    #[test]
    fn w19_h3_untitled_save_as_srt_writes_srt_and_cancel_drops_the_continuation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let srt = dir.path().join("a.srt");
        let mut app = w19_app(dir.path());
        w19_make_dirty(&mut app, "Hello");
        app.file_dialogs = Some(Box::new(W19SaveDialogs(VecDeque::from([
            srt.clone(),
            srt.clone(),
        ]))));
        app.shell.file_menu.pending_unsaved_action =
            Some(ui_shell::file_menu_state::UnsavedPendingAction::Exit);
        let ctx = egui::Context::default();
        file_menu::run_file_menu_host_command(&mut app, "file/unsaved/save_and_continue", &ctx)
            .expect("notice");
        assert!(!srt.exists(), "the notice must come before writing");
        assert!(!app.close_confirmed, "nothing is saved yet");

        // Cancel the notice, then save normally: the app must not exit.
        app.shell.file_menu.modal = None;
        w19_frame(&mut app);
        assert!(app.shell.file_menu.pending_unsaved_action.is_none());
        assert!(!app.save_or_save_as().expect("notice again"));
        app.shell.file_menu.modal = None;
        app.shell.file_menu.confirmed_non_ass_save =
            Some(ui_shell::file_menu_state::NonAssSaveRequest::new(
                srt.clone(),
                "UTF-8".to_owned(),
                false,
                None,
            ));
        file_menu::run_file_menu_host_command(&mut app, "file/non_ass_save_confirmed", &ctx)
            .expect("save srt");
        let text = fs::read_to_string(&srt).expect("srt");
        assert!(
            text.contains("-->") && !text.contains("[Script Info]"),
            "{text}"
        );
        assert!(!app.close_confirmed, "a cancelled exit must stay cancelled");
    }

    fn w23_confirm_non_ass_warning(
        app: &mut EditorApp,
        dest: &Path,
        encoding: &str,
        dont_show_again: bool,
    ) -> Result<(), AppError> {
        use ui_shell::file_menu_state::NonAssSaveRequest;
        app.shell.file_menu.confirmed_non_ass_save = Some(NonAssSaveRequest {
            dont_show_again,
            ..NonAssSaveRequest::new(dest.to_path_buf(), encoding.to_owned(), false, None)
        });
        file_menu::run_file_menu_host_command(
            app,
            "file/non_ass_save_confirmed",
            &egui::Context::default(),
        )
    }

    fn w23_assert_non_ass_warning_preference(app: &mut EditorApp, suppressed: bool) {
        assert_eq!(app.shell.file_menu.suppress_non_ass_save_notice, suppressed);
        app.snapshot_ui_state_into_settings();
        assert_eq!(
            app.shell
                .settings
                .unknown_bool("suppress_non_ass_save_notice"),
            suppressed.then_some(true),
        );
    }

    #[test]
    fn w23_non_ass_warning_write_failure_does_not_apply_opt_out() {
        let dir = tempfile::tempdir().expect("tempdir");
        let broken = dir.path().join("blocked.srt");
        fs::create_dir(&broken).unwrap();
        let sentinel = broken.join("untouched.txt");
        fs::write(&sentinel, "keep").unwrap();
        let mut app = w19_app(dir.path());
        w19_make_dirty(&mut app, "QA ordinary failure");

        assert!(w23_confirm_non_ass_warning(&mut app, &broken, "UTF-8", true).is_err());
        w23_assert_non_ass_warning_preference(&mut app, false);
        assert_eq!(fs::read_to_string(sentinel).unwrap(), "keep");
        assert!(app.shell.doc.is_dirty());

        let next = dir.path().join("next.srt");
        app.file_dialogs = Some(Box::new(W19SaveDialogs(VecDeque::from([next.clone()]))));
        assert!(!app.save_or_save_as().unwrap());
        assert!(matches!(
            app.shell.file_menu.modal,
            Some(ui_shell::file_menu_state::FileModal::NonAssSaveNotice(_))
        ));
        assert!(!next.exists());
    }

    #[test]
    fn w23_non_ass_warning_applies_only_the_choice_of_a_successful_save() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut app = w19_app(dir.path());
        w19_make_dirty(&mut app, "QA successful save");
        for checked in [false, true] {
            let dest = dir.path().join(format!("choice-{checked}.srt"));
            w23_confirm_non_ass_warning(&mut app, &dest, "UTF-8", checked).unwrap();
            assert!(
                fs::read_to_string(dest)
                    .unwrap()
                    .contains("QA successful save")
            );
            w23_assert_non_ass_warning_preference(&mut app, checked);
        }
    }

    #[test]
    fn w23_non_ass_warning_utf8_retry_respects_success_failure_and_cancel() {
        let dir = tempfile::tempdir().expect("tempdir");
        for (retry, block_retry) in [(false, false), (true, true), (true, false)] {
            let dest = dir
                .path()
                .join(format!("encoding-{retry}-{block_retry}.srt"));
            let mut app = w19_app(dir.path());
            let text = "QA Unicode \u{1ec7}";
            w19_make_dirty(&mut app, text);
            assert!(matches!(
                w23_confirm_non_ass_warning(&mut app, &dest, "Windows-1252", true),
                Err(AppError::UnmappableEncoding { .. })
            ));
            assert!(!dest.exists());
            w23_assert_non_ass_warning_preference(&mut app, false);

            if block_retry {
                fs::create_dir(&dest).unwrap();
            }
            let command = if retry {
                "dialog/lossy_encoding/save_utf8"
            } else {
                "dialog/lossy_encoding/cancel"
            };
            assert_eq!(
                app.handle_lossy_encoding_command(command, None).is_err(),
                block_retry
            );
            let saved = retry && !block_retry;
            w23_assert_non_ass_warning_preference(&mut app, saved);
            if saved {
                assert!(fs::read_to_string(dest).unwrap().contains(text));
            } else {
                assert!(!dest.is_file());
                assert!(app.shell.doc.is_dirty());
            }
            assert!(!app.pending_lossy_non_ass_opt_out);
            assert_eq!(
                app.shell.dialogs.lossy_encoding_prompt,
                dialogs_model::LossyEncodingPromptState::default()
            );
        }
    }

    #[test]
    fn w19_h3_main_and_second_non_ass_saves_finish_without_asking_twice() {
        let dir = tempfile::tempdir().expect("tempdir");
        let main_srt = dir.path().join("main.srt");
        let sec_sub = dir.path().join("sec.sub");
        let mut app = w19_app(dir.path());
        w19_make_dirty(&mut app, "Hello");
        app.recover_from_path_bytes(&main_srt, W19_ASS.as_bytes(), true);
        app.file_dialogs = Some(Box::new(W19SaveDialogs(VecDeque::from([
            main_srt.clone(),
            sec_sub.clone(),
        ]))));
        app.shell.file_menu.suppress_non_ass_save_notice = true;
        app.shell.file_menu.pending_unsaved_action =
            Some(ui_shell::file_menu_state::UnsavedPendingAction::Exit);
        let ctx = egui::Context::default();
        file_menu::run_file_menu_host_command(&mut app, "file/unsaved/save_and_continue", &ctx)
            .expect("main saved, second asks for FPS");
        assert!(main_srt.exists() && !app.close_confirmed);
        app.shell.file_menu.modal = None;
        app.shell.file_menu.confirmed_microdvd = Some((
            sec_sub.clone(),
            Some("UTF-8".to_owned()),
            Some(25.0),
            true,
            true,
        ));
        file_menu::run_file_menu_host_command(&mut app, "file/microdvd_fps_confirmed", &ctx)
            .expect("second saved");
        assert!(sec_sub.exists());
        assert!(
            app.close_confirmed,
            "both files are saved, so the exit must go on without another Save As"
        );
    }

    #[test]
    fn w23_core01_utf8_retry_does_not_replace_a_new_destination_created_while_waiting() {
        let fixture = tempfile::tempdir().expect("isolated fixture");
        let mut app = w19_app(fixture.path());
        w19_make_dirty(&mut app, "Keep this \u{1f642} draft");
        app.shell.doc.set_encoding_metadata("Shift-JIS", false);
        let dest = fixture.path().join("selected.ass");
        assert!(matches!(
            app.save_as(&dest),
            Err(AppError::UnmappableEncoding { .. })
        ));
        assert!(!dest.exists());
        fs::write(&dest, b"new destination from another window").expect("publish other version");
        let err = app
            .execute_command("dialog/lossy_encoding/save_utf8")
            .expect_err("a UTF-8 retry must keep the original destination observation");
        let label = app
            .shell
            .catalog
            .get("save-document-changed")
            .expect("localized message");
        assert!(err.to_string().contains(label), "{err}");
        assert_eq!(
            fs::read(&dest).expect("destination"),
            b"new destination from another window"
        );
        assert!(app.shell.doc.is_dirty());
    }

    #[test]
    fn w19_h3_failed_utf8_save_keeps_the_original_encoding() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut app = w19_app(dir.path());
        w19_make_dirty(&mut app, "Hello");
        app.shell.doc.set_encoding_metadata("Shift-JIS", false);
        app.shell.dialogs.lossy_encoding_prompt.target = dialogs_model::LossyEncodingTarget::Main;
        // The destination is a folder, so the write fails.
        let dest = dir.path().join("a.ass");
        fs::create_dir(&dest).expect("mkdir");
        app.shell.dialogs.lossy_encoding_prompt.dest_path = Some(dest);
        app.shell.file_menu.pending_unsaved_action =
            Some(ui_shell::file_menu_state::UnsavedPendingAction::NewSubtitles);
        assert!(
            app.execute_command("dialog/lossy_encoding/save_utf8")
                .is_err()
        );
        assert_eq!(app.shell.doc.encoding(), "Shift-JIS");
        assert!(app.shell.file_menu.pending_unsaved_action.is_none());
    }

    #[test]
    fn w19_h4_dropped_video_and_subtitle_wait_for_the_unsaved_prompt() {
        let dir = tempfile::tempdir().expect("tempdir");
        let next = dir.path().join("next.ass");
        let video = dir.path().join("next.mkv");
        let kf = dir.path().join("next.keyframes.txt");
        fs::write(&next, W19_ASS).expect("write sub");
        fs::write(&video, b"not a video").expect("write mkv");
        fs::write(&kf, "# keyframe format v1\nfps 23.976\n0\n24\n").expect("write kf");
        let ctx = egui::Context::default();
        let mut app = w19_app(dir.path());
        w19_make_dirty(&mut app, "Unsaved");
        app.shell.dropped_files = vec![kf.clone(), next.clone(), video.clone()];
        w19_frame(&mut app);
        assert_eq!(
            app.shell.dialogs.open,
            Some(ActiveDialog::UnsavedChangesPrompt)
        );
        assert!(
            app.notice.is_none(),
            "the video must not be opened before the answer"
        );
        assert_eq!(app.shell.loaded_keyframes, Vec::<u32>::new());
        assert_eq!(app.shell.doc.effective_event_text(0), Some("Unsaved"));

        // Cancel: nothing from the drop is ever opened, even if the same file is opened later.
        app.shell.file_menu.pending_unsaved_action = None;
        app.shell.dialogs.open = None;
        w19_frame(&mut app);
        assert!(app.pending_drop_batch.is_none());

        // Drop again and discard: the whole batch opens.
        app.shell.dropped_files = vec![kf.clone(), next.clone(), video];
        w19_frame(&mut app);
        app.shell.dialogs.open = None;
        app.shell.file_menu.pending_unsaved_action = None;
        app.shell.file_menu.pending_recent_open = Some(next.clone());
        file_menu::run_file_menu_host_command(&mut app, "subtitle/open/recent", &ctx)
            .expect("open batch");
        assert_eq!(app.current_path.as_ref(), Some(&next));
        assert_eq!(app.shell.loaded_keyframes, vec![0, 24]);
        assert!(app.notice.is_some(), "the video was tried as well");
    }

    #[test]
    fn w19_h4_loading_a_subtitle_keeps_the_audio_track_choice_open() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sub = dir.path().join("ep01.ass");
        fs::write(&sub, W19_ASS).expect("write");
        let mut app = w19_app(dir.path());
        app.shell.dialogs.open = Some(ActiveDialog::ChooseAudioTrack);
        app.open_file(&sub).expect("open sub");
        assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::ChooseAudioTrack));
    }

    #[test]
    fn w19_h5_save_on_close_keeps_karaoke_edits() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("kara.ass");
        fs::write(&path, W19_ASS).expect("write");
        let mut app = w19_app(dir.path());
        app.open_file(&path).expect("open");
        app.execute_command("audio/karaoke/toggle")
            .expect("karaoke");
        app.shell.audio.auto_commit = false;
        app.shell
            .karaoke
            .as_mut()
            .expect("kara")
            .split_at(0, 2)
            .expect("split");
        app.shell.settings.general.save_on_close = true;
        assert!(app.request_close());
        assert!(fs::read_to_string(&path).expect("read").contains("{\\k"));
    }

    #[test]
    fn w19_h5_crash_snapshot_includes_dirty_karaoke_without_mutation() {
        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        app.shell
            .doc
            .amend_text(0, "typing", "Hello world")
            .expect("amend");
        app.execute_command("audio/karaoke/toggle")
            .expect("toggle karaoke");
        app.shell.audio.auto_commit = false;
        app.shell
            .karaoke
            .as_mut()
            .expect("kara")
            .split_at(0, 5)
            .expect("split");
        app.shell.doc.flush_amend().expect("flush");

        let (main_snap, second_snap) = app.crash_recovery_snapshots();
        assert!(second_snap.is_none());
        let snap = main_snap.expect("main snapshot must be produced");
        let ev = snap
            .events_section()
            .and_then(|s| s.get_event(0))
            .expect("ev0");
        assert!(
            ev.text().contains(r"{\k"),
            "karaoke split must be in snapshot: {}",
            ev.text()
        );
        assert!(
            app.shell.karaoke.as_ref().expect("kara").is_dirty(),
            "live karaoke must stay dirty"
        );
    }

    fn w23_core02_assert_direct_warning(app: &mut EditorApp, folder: &Path, stem: &str) {
        let name = format!("{stem}.AUTOSAVE.1700000080000-00000002.ass");
        let path = folder.join(&name);
        // An incomplete UTF-16 code unit pair, as in a truncated snapshot.
        let truncated = [0xff, 0xfe, 0x00, 0xd8];
        fs::write(&path, truncated).expect("write truncated snapshot fixture");
        app.check_crash_recovery();
        assert!(
            app.shell
                .ring_log
                .snapshot_filtered(log_window::LogLevel::Warn, "", "")
                .iter()
                .any(|record| record.message.contains("skipped corrupt autosave")
                    && record.message.contains(&name))
        );
        assert_eq!(
            fs::read(path).expect("truncated fixture retained"),
            truncated
        );
    }

    #[test]
    fn w23_core02_preserves_direct_orphan_owner_gates_and_recovery_order() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut app = w19_app(temp.path());
        let autosaves = app.autosave_cfg.autosave_dir.clone();
        fs::create_dir_all(&autosaves).expect("create isolated autosave dir");
        let source = temp.path().join("current.ass");
        let time = |s| std::time::UNIX_EPOCH + std::time::Duration::from_secs(s);
        let write = |path: &Path, text: &str, seconds| {
            fs::write(path, text).expect("write fixture");
            fs::OpenOptions::new()
                .write(true)
                .open(path)
                .expect("open fixture for mtime")
                .set_modified(time(seconds))
                .expect("set distinct modification time");
        };
        write(&source, W19_ASS, 1_700_000_000);
        app.open_file(&source).expect("open source document");

        let main_stem = autosave::namespaced_doc_stem(Some(&source), "current");
        let current = format!("{main_stem}.AUTOSAVE.1700000010000-00000001.ass");
        let legacy = "legacy.2023-11-14-22-13-40.AUTOSAVE.ass";
        let panic = "panic-1700000030000-CRASH-RECOVERY.ass";
        let stale = "second.0011223344556677.second.2023-11-14-22-14-00.AUTOSAVE.ass";
        let untitled = "untitled.second.p999999999-1.AUTOSAVE.1700000050000-00000001.ass";
        let live = "live.AUTOSAVE.1700000060000-00000001.ass";
        let own = format!(
            "own.p{}-1.AUTOSAVE.1700000070000-00000001.ass",
            std::process::id()
        );
        let fixtures = [
            current.as_str(),
            legacy,
            panic,
            stale,
            untitled,
            live,
            own.as_str(),
            "ordinary.ass",
        ];
        for (i, name) in fixtures.iter().enumerate() {
            write(
                &autosaves.join(name),
                W19_ASS,
                1_700_000_010 + i as u64 * 10,
            );
        }
        autosave::write_lock_file(
            &autosaves.join(format!("live.p{}-1.session.lock", std::process::id())),
        )
        .expect("active secondary-session marker");
        fs::write(
            autosaves.join("second.0011223344556677.second.session.lock"),
            "pid=999999999\nstart_time=1\nts=1\n",
        )
        .expect("dead-session marker");

        let listed = |app: &EditorApp| {
            app.recovery_candidates
                .iter()
                .map(|entry| {
                    entry
                        .path
                        .file_name()
                        .expect("name")
                        .to_string_lossy()
                        .into_owned()
                })
                .collect::<Vec<_>>()
        };
        app.previous_session_unclean = Some(false);
        assert_eq!(app.check_crash_recovery(), 4);
        assert_eq!(
            listed(&app),
            [current.as_str(), untitled, stale, panic].map(str::to_owned)
        );
        app.previous_session_unclean = Some(true);
        assert_eq!(app.check_crash_recovery(), 5);
        assert_eq!(
            listed(&app),
            [current.as_str(), untitled, stale, panic, legacy].map(str::to_owned)
        );
        w23_core02_assert_direct_warning(&mut app, &autosaves, &main_stem);
        assert_eq!(app.current_path.as_ref(), Some(&source));
        assert_eq!(
            fs::read_to_string(source).expect("source retained"),
            W19_ASS
        );
        for name in fixtures {
            assert_eq!(
                fs::read_to_string(autosaves.join(name)).expect("fixture retained"),
                W19_ASS
            );
        }
    }

    #[test]
    fn w18_opus07_08_autosave_error_backoff_repaint_clamp_clean_second_sub_and_clobber_guard() {
        let dir = tempfile::tempdir().expect("tempdir");
        let autosave_dir = dir.path().join("autosave");
        fs::create_dir_all(&autosave_dir).expect("mkdir");

        // 1. Clean shutdown + historical named .second.AUTOSAVE.ass with NO stale lock -> 0 recoveries!
        let mut clean_app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        clean_app.autosave_cfg.autosave_dir = autosave_dir.clone();
        assert!(!clean_app.begin_session_sentinel());
        let hist_second =
            autosave_dir.join("ep01.0123456789abcdef.second.2026-01-01-00-00-01.AUTOSAVE.ass");
        let ass_sample = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,Second\n";
        fs::write(&hist_second, ass_sample).expect("write hist");
        assert_eq!(
            clean_app.check_crash_recovery(),
            0,
            "Opus #8: historical named .second autosave without stale lock must not trigger recovery"
        );

        // 2. Active crash lock OR dirty doc clobber guard preserves existing recovery candidates.
        fs::write(
            autosave_dir.join("ep01.0123456789abcdef.second.session.lock"),
            "pid=999999999\nstart_time=1\nts=1\n",
        )
        .expect("stale lock");
        let main_dump = autosave_dir.join("other-1700000000000-CRASH-RECOVERY.ass");
        fs::write(&main_dump, ass_sample).expect("write main dump");
        assert!(clean_app.check_crash_recovery() >= 1);
        clean_app.shell.doc.mark_recovered_dirty();
        let cand_before = clean_app.recovery_candidates.len();
        assert!(clean_app.recover_candidate(0).is_err());
        assert_eq!(clean_app.recovery_candidates.len(), cand_before);

        // 3. `next_autosave_repaint_delay` clamps <= 25ms when worker in-flight even with 300s interval.
        clean_app.shell.settings.autosave.enabled = true;
        clean_app.shell.autosave_interval_ns = 300_000_000_000;
        clean_app.shell.last_autosave_ns = 1_000_000_000;
        clean_app.autosave_in_flight = 1;
        let d = clean_app
            .next_autosave_repaint_delay(1_100_000_000)
            .expect("worker poll wakeup");
        assert!(d <= std::time::Duration::from_millis(25));

        // 4. Error backoff stops immediate re-enqueue and suppresses duplicate error dialog spam.
        clean_app.autosave_in_flight = 0;
        clean_app.shell.settings.autosave.on_every_change = true;
        let bad_dir = dir.path().join("blocked_as_file");
        fs::write(&bad_dir, b"not a directory").expect("write file blocker");
        clean_app.autosave_cfg.autosave_dir = bad_dir;
        clean_app.autosave_worker = None;
        clean_app.autosave_worker_dir = None;
        let _ = clean_app.poll_autosave(5_000_000_000);
        let mut first_err = None;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while first_err.is_none() && std::time::Instant::now() < deadline {
            match clean_app.poll_autosave(5_050_000_000) {
                Err(e) => {
                    first_err = Some(e);
                    break;
                }
                Ok(_) => std::thread::sleep(std::time::Duration::from_millis(5)),
            }
        }
        assert!(
            first_err.is_some(),
            "background autosave worker failure must surface as Err on poll_autosave"
        );
        assert!(clean_app.autosave_backoff_until_ns > 5_000_000_000);
        // Right at 1.6s later -> backed off (Ok without spawning redundant error dialog).
        let second = clean_app.poll_autosave(6_600_000_000);
        assert!(second.is_ok());
    }

    #[test]
    fn w18_opus15_16_36_ring_log_capacity_save_on_close_and_macro_modal_lock() {
        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        app.shell.settings.advanced.log_max_entries = 128;
        app.apply_prefs_to_shell();
        assert_eq!(app.shell.ring_log.capacity(), 128);
        for i in 0..200 {
            app.notify_status(format!("Line {i}"));
        }
        assert_eq!(app.shell.ring_log.len(), 128);
        app.notify_error("boom_err");
        assert!(
            app.shell
                .ring_log
                .snapshot_filtered(log_window::LogLevel::Info, "", "")
                .iter()
                .any(|r| r.message.contains("boom_err"))
        );

        // Opus #15: settings.general.save_on_close = false is preserved across frames!
        app.shell.settings.general.save_on_close = false;
        let ctx = egui::Context::default();
        ctx.run_ui(egui::RawInput::default(), |ui| {
            app.show(ui, &FallbackClock);
        })
        .textures_delta
        .clear();
        assert!(!app.shell.settings.general.save_on_close);

        // Opus #36: active auto_running_macro counts as modal and blocks request_close().
        app.shell.auto_running_macro = Some(ui_dialogs::AutoMacroProgress {
            title: "Test".to_owned(),
            task: "Working".to_owned(),
            progress: None,
            cancel_requested: false,
        });
        assert!(app.has_open_modal_dialog());
        assert!(!app.request_close());
    }

    #[test]
    fn w18_opus27_rotation_180_and_square_90_no_double_rotate() {
        struct PreRotatedProvider {
            w: u32,
            h: u32,
            rot: i32,
            tc: keyframes::Timecodes,
        }
        impl VideoProvider for PreRotatedProvider {
            fn width(&self) -> u32 {
                self.w
            }
            fn height(&self) -> u32 {
                self.h
            }
            fn frame_count(&self) -> u32 {
                10
            }
            fn timecodes(&self) -> &keyframes::Timecodes {
                &self.tc
            }
            fn keyframes(&self) -> &[u32] {
                &[]
            }
            fn frame_rgba(&self, _f: u32) -> Option<&[u8]> {
                None
            }
            fn display_rotation_deg(&self) -> i32 {
                self.rot
            }
            fn snapshot_applied_rotation_deg(&self) -> i32 {
                self.rot
            }
            fn capture_snapshot_rgba(&mut self, _f: u32, raw: bool) -> Option<(u32, u32, Vec<u8>)> {
                if !raw {
                    return None;
                }
                let mut px = vec![0u8; (self.w * self.h * 4) as usize];
                // Distinct top-left marker pixel (255, 0, 0, 255).
                px[0] = 255;
                px[3] = 255;
                Some((self.w, self.h, px))
            }
        }
        let tc = keyframes::Timecodes::from_cfr(24, 1).expect("24");
        let mut p180 = PreRotatedProvider {
            w: 4,
            h: 2,
            rot: 180,
            tc: tc.clone(),
        };
        let mut buf1 = Vec::new();
        let (out1, w1, h1) = acquire_upright_video_rgba(&mut p180, 0, 180, &mut buf1).expect("180");
        assert_eq!((w1, h1), (4, 2));
        assert_eq!(
            out1[0], 255,
            "Deg180 pre-rotated snapshot must not rotate twice"
        );

        let mut p90_sq = PreRotatedProvider {
            w: 4,
            h: 4,
            rot: 90,
            tc,
        };
        let mut buf2 = Vec::new();
        let (out2, w2, h2) =
            acquire_upright_video_rgba(&mut p90_sq, 0, 90, &mut buf2).expect("sq90");
        assert_eq!((w2, h2), (4, 4));
        assert_eq!(
            out2[0], 255,
            "Square Deg90 pre-rotated snapshot must not rotate twice"
        );
    }

    #[test]
    fn w18_opus33_collapsed_and_open_fold_move_and_swap() {
        let mut script = parse_ass(
            "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
             Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,Row0\n\
             Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{=1}Header\n\
             Dialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,Body1\n\
             Dialogue: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,Body2\n\
             Dialogue: 0,0:00:04.00,0:00:05.00,Default,,0,0,0,,Row4\n",
        )
        .value;
        ass_core::write_folds(
            &mut script,
            &[ass_core::FoldRange {
                start: 1,
                end: 3,
                collapsed: true,
                id: 1,
            }],
        );
        let mut app = EditorApp::new_without_demo_media(script);
        app.shell.doc.set_selection(Some(1), &[1]);
        app.execute_command("grid/move/down")
            .expect("move collapsed fold down");
        let texts: Vec<&str> = app
            .shell
            .doc
            .script()
            .events()
            .map(AssEvent::text)
            .collect();
        assert_eq!(
            texts,
            vec!["Row0", "Row4", "{=1}Header", "Body1", "{=2}Body2"],
            "Opus #33: collapsed fold must move atomically preserving Header at start and End at end"
        );
        let folds = app.shell.grid.model.folds();
        assert_eq!(folds.len(), 1);
        assert_eq!(
            (folds[0].start, folds[0].end, folds[0].collapsed),
            (2, 4, true)
        );

        // Swap collapsed fold at index 2 with Row0 at index 0.
        app.shell.doc.set_selection(Some(2), &[0, 2]);
        app.execute_command("grid/swap")
            .expect("swap collapsed fold");
        let swapped: Vec<&str> = app
            .shell
            .doc
            .script()
            .events()
            .map(AssEvent::text)
            .collect();
        assert_eq!(
            swapped,
            vec!["{=1}Header", "Body1", "{=2}Body2", "Row4", "Row0"]
        );
    }

    #[test]
    fn w18_opus47_background_kara_templater_cancel_and_vfr() {
        let mut script = parse_ass(
            "[Script Info]\nScriptType: v4.00+\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nComment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,{\\pos($center,$middle)}\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{\\k50}A{\\k50}B\n",
        )
        .value;
        let mut app = EditorApp::new_without_demo_media(script.clone());
        let ms: Vec<i64> = (0..120).map(|i| (i * 1001 + 30) / 60).collect();
        let tc = keyframes::Timecodes::from_vfr_ms(ms).expect("vfr 59.94");
        app.attach_video_provider(
            Box::new(DummyVideoProvider::with_timecodes(1280, 720, tc, vec![0])),
            None,
        );
        let vctx = dialogs_exec::build_kara_templater_video_ctx(&mut app).expect("vctx");
        let (fps_num, fps_den) = vctx.effective_fps().expect("effective fps");
        let eff = f64::from(fps_num) / f64::from(fps_den.max(1));
        assert!(
            eff > 59.0 && eff < 60.5,
            "Opus #47: VFR 59.94 fps expected, got {eff}"
        );

        app.execute_command_with_origin("automation/kara_templater/apply", true)
            .expect("start bg kara");
        // Either finished rapidly or running with auto_running_macro overlay; wait/cancel cleanly.
        automation_bridge::request_cancel_running_macro(&mut app);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while app.kara_templater_job.is_some() && std::time::Instant::now() < deadline {
            app.poll_kara_templater_job().expect("poll bg kara");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(app.kara_templater_job.is_none());
        assert!(app.shell.auto_running_macro.is_none());
        let _ = &mut script;
    }

    fn w23_karaoke_automation_fixture() -> EditorApp {
        let mut script = ScriptFile::new_default();
        let sec = script.ensure_events_section_mut();
        let mut line = AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(100), r"{\k100}AB");
        line.set_effect("karaoke");
        sec.push_event(line);
        let mut template = AssEvent::dialogue(AssTime::ZERO, AssTime::ZERO, r"{\an5}");
        template.set_kind(ass_core::EventKind::Comment);
        template.set_effect("template syl noblank");
        sec.push_event(template);
        let mut fx = AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(100), "existing fx");
        fx.set_effect("fx");
        sec.push_event(fx);
        let mut app = EditorApp::new_without_demo_media(script);
        app.shell.doc.set_selection(Some(0), &[0]);
        app.shell.audio.karaoke_mode = true;
        app.shell.audio.auto_commit = false;
        app.shell.audio.active_selection.start_ms = 0;
        app.shell.audio.active_selection.end_ms = 1_000;
        app
    }

    fn w23_split_manual_karaoke(app: &mut EditorApp) -> (u64, u64) {
        let event = app
            .shell
            .doc
            .script()
            .events()
            .next()
            .expect("karaoke line");
        let mut controller = ui_audio::KaraokeTimingController::from_event(0, event);
        controller.split_at(0, 1).expect("manual split");
        let revision = controller.draft_revision().expect("dirty split");
        app.shell.karaoke = Some(controller);
        revision
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn w23_karaoke_automation_commands_protect_draft_until_manual_commit() {
        let mut app = w23_karaoke_automation_fixture();
        let original = app.shell.doc.script().clone();
        let revision = w23_split_manual_karaoke(&mut app);
        for cmd in [
            "automation/kara_templater/apply",
            "automation/kara_templater/strip_fx",
        ] {
            let err = app
                .execute_command(cmd)
                .expect_err("manual karaoke draft blocks Automation");
            assert!(
                err.to_string()
                    .contains("Commit or discard the pending karaoke timing"),
                "{err}"
            );
            assert_eq!(app.shell.doc.script(), &original);
            assert!(!app.shell.doc.can_undo());
            assert_eq!(
                app.shell
                    .karaoke
                    .as_ref()
                    .and_then(ui_audio::KaraokeTimingController::draft_revision),
                Some(revision)
            );
        }

        // Exercise the same queue the Apply button uses; no worker or progress UI may start.
        app.shell.execute_command("automation/kara_templater/apply");
        app.media_post_show(&egui::Context::default(), &DummyTestClock(0));
        assert!(
            app.notice
                .as_deref()
                .expect("visible warning")
                .contains("Commit or discard")
        );
        assert!(!app.is_kara_templater_running());
        assert!(app.shell.auto_running_macro.is_none());
        assert!(
            app.prepare_automation_job().is_err(),
            "macro preparation shares the guard"
        );
        app.shell.pending_automation_macro_id = Some("synthetic-unreachable".to_owned());
        let err = app
            .execute_command("automation/run_macro")
            .expect_err("abort before loading");
        assert!(err.to_string().contains("Commit or discard"));
        assert!(
            app.shell.pending_automation_macro_id.is_none(),
            "no refused macro queued for later"
        );
        assert_eq!(app.shell.doc.script(), &original);
        assert_eq!(
            app.shell
                .karaoke
                .as_ref()
                .and_then(ui_audio::KaraokeTimingController::draft_revision),
            Some(revision)
        );

        app.execute_command("audio/commit/stay")
            .expect("commit the split explicitly");
        let split = app
            .shell
            .doc
            .script()
            .events()
            .next()
            .unwrap()
            .text()
            .to_owned();
        assert_eq!(split.matches(r"\k").count(), 2, "{split}");
        app.execute_command("automation/kara_templater/apply")
            .expect("apply after the commit");
        let fx = {
            app.shell
                .doc
                .script()
                .events()
                .filter(|e| e.effect() == "fx")
                .count()
        };
        assert_eq!(
            fx, 2,
            "generate from the two committed syllables, not the old one"
        );
        app.execute_command("automation/kara_templater/strip_fx")
            .expect("strip after the commit");
        assert_eq!(
            app.shell
                .doc
                .script()
                .events()
                .filter(|e| e.effect() == "fx")
                .count(),
            0
        );
        assert_eq!(
            app.shell.doc.script().events().next().unwrap().text(),
            split
        );
        app.execute_command("edit/undo").expect("undo Strip FX");
        assert_eq!(
            app.shell
                .doc
                .script()
                .events()
                .filter(|e| e.effect() == "fx")
                .count(),
            2
        );
        assert_eq!(
            app.shell.doc.script().events().next().unwrap().text(),
            split
        );
    }

    #[test]
    fn w23_karaoke_automation_late_draft_survives_worker_result_cancel_and_error() {
        for case in ["late draft", "cancel", "error", "clean"] {
            let mut app = w23_karaoke_automation_fixture();
            let original = app.shell.doc.script().clone();
            let (tx, rx) = std::sync::mpsc::channel();
            app.kara_templater_job = Some(KaraTemplaterJob {
                doc_instance_id: app.shell.doc.instance_id(),
                start_commit_id: app.shell.doc.commit_id(),
                cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                done_rx: rx,
                handle: None,
            });
            app.shell.auto_running_macro = Some(ui_dialogs::AutoMacroProgress {
                title: "Karaoke".to_owned(),
                task: String::new(),
                progress: None,
                cancel_requested: false,
            });
            app.poll_kara_templater_job().expect("still pending");
            let revision = (case != "clean").then(|| w23_split_manual_karaoke(&mut app));
            let mut output = original.clone();
            output
                .ensure_events_section_mut()
                .get_event_mut(2)
                .unwrap()
                .set_text("new fx");
            if case == "cancel" {
                automation_bridge::request_cancel_running_macro(&mut app);
            }
            tx.send(if case == "error" {
                Err("synthetic worker failure".to_owned())
            } else {
                Ok((
                    output.clone(),
                    kara_templater::RunReport {
                        lint_diagnostics: vec![],
                        stripped_fx_lines: 1,
                        generated_fx_lines: 1,
                        processed_karaoke_lines: 1,
                        logs: vec![],
                    },
                ))
            })
            .unwrap();

            let result = app.poll_kara_templater_job();
            assert!(!app.is_kara_templater_running(), "{case}");
            assert!(app.shell.auto_running_macro.is_none(), "{case}");
            match case {
                "late draft" => assert!(
                    result
                        .expect_err("reject stale result")
                        .to_string()
                        .contains("Commit or discard")
                ),
                "error" => assert!(
                    result
                        .expect_err("report worker failure")
                        .to_string()
                        .contains("synthetic worker failure")
                ),
                _ => result.expect("cancelled or applied cleanly"),
            }
            assert_eq!(
                app.shell.doc.script(),
                if case == "clean" { &output } else { &original },
                "{case}"
            );
            assert_eq!(
                app.shell
                    .karaoke
                    .as_ref()
                    .and_then(ui_audio::KaraokeTimingController::draft_revision),
                revision,
                "{case}"
            );
            assert_eq!(app.shell.doc.can_undo(), case == "clean");
        }
    }

    #[test]
    fn w19_kara_templater_pending_cancel_stale_and_error_never_commit() {
        for case in ["cancel", "stale", "error"] {
            let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
            let original = app.shell.doc.script().clone();
            let (tx, rx) = std::sync::mpsc::channel();
            app.kara_templater_job = Some(KaraTemplaterJob {
                doc_instance_id: app.shell.doc.instance_id(),
                start_commit_id: app.shell.doc.commit_id(),
                cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                done_rx: rx,
                handle: None,
            });
            app.shell.auto_running_macro = Some(ui_dialogs::AutoMacroProgress {
                title: "Karaoke".to_owned(),
                task: String::new(),
                progress: None,
                cancel_requested: false,
            });
            // Keep sender open but do not release the result until the UI has polled.
            app.poll_kara_templater_job().expect("pending");
            assert!(app.is_kara_templater_running());
            assert!(app.prepare_automation_job().is_err());
            let mut output = original.clone();
            output
                .ensure_events_section_mut()
                .get_event_mut(0)
                .expect("line")
                .set_text("Replacement");
            let result = if case == "error" {
                Err("worker error".to_owned())
            } else {
                Ok((
                    output,
                    kara_templater::RunReport {
                        lint_diagnostics: vec![],
                        stripped_fx_lines: 0,
                        generated_fx_lines: 1,
                        processed_karaoke_lines: 1,
                        logs: vec![],
                    },
                ))
            };
            tx.send(result).expect("worker result");
            if case == "cancel" {
                automation_bridge::request_cancel_running_macro(&mut app);
            } else if case == "stale" {
                app.shell
                    .doc
                    .amend_text(0, "typing", "Keep me")
                    .expect("edit");
            }
            let result = app.poll_kara_templater_job();
            assert_eq!(result.is_err(), case == "error");
            assert!(!app.is_kara_templater_running());
            assert!(app.shell.auto_running_macro.is_none());
            assert_eq!(app.shell.doc.script(), &original);
            if case == "stale" {
                assert_eq!(app.shell.doc.amended_text_line(), Some((0, "Keep me")));
            } else {
                assert!(!app.shell.doc.can_undo());
            }
        }
    }

    #[test]
    fn w19_kara_templater_apply_bottom_template_background_repeat_and_undo() {
        let mut script = ScriptFile::new_default();
        let sec = script.ensure_events_section_mut();
        let mut row = AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(100), r"{\k50}A{\k50}B");
        row.set_effect("karaoke");
        sec.push_event(row);
        let mut template = AssEvent::dialogue(AssTime::ZERO, AssTime::ZERO, r"{\an5}");
        template.set_kind(ass_core::EventKind::Comment);
        template.set_effect("template line");
        sec.push_event(template);
        let mut app = EditorApp::new_without_demo_media(script);
        for _ in 0..2 {
            app.execute_command_with_origin("automation/kara_templater/apply", true)
                .expect("start");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while app.is_kara_templater_running() {
                assert!(std::time::Instant::now() < deadline, "worker timed out");
                app.poll_kara_templater_job().expect("apply");
                std::thread::yield_now();
            }
            assert!(app.shell.auto_running_macro.is_none());
            assert_eq!(
                app.shell
                    .doc
                    .script()
                    .events()
                    .filter(|e| e.effect() == "fx")
                    .count(),
                1
            );
        }
        app.execute_command("edit/undo").expect("undo");
        assert_eq!(app.shell.doc.script().events().count(), 2);
        assert!(!app.shell.doc.can_undo());
    }

    #[test]
    fn w19_h17_kara_templater_job_drop_returns_without_spinning_and_worker_exits() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        // 1. Busy worker: Drop must signal cancel (Release) and return in < 8 ms without spinning.
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (done_signal_tx, done_signal_rx) = mpsc::channel();
        let (_tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = started_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_millis(200));
            let saw_cancel = worker_cancel.load(Ordering::Acquire);
            let _ = done_signal_tx.send(saw_cancel);
        });
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("worker started");

        let job = KaraTemplaterJob {
            doc_instance_id: 1,
            start_commit_id: 1,
            cancel: Arc::clone(&cancel),
            done_rx: rx,
            handle: Some(handle),
        };
        let t0 = Instant::now();
        drop(job);
        let drop_elapsed = t0.elapsed();
        assert!(
            drop_elapsed < Duration::from_millis(8),
            "H-17: KaraTemplaterJob::drop must return in < 8 ms without spinning, took {drop_elapsed:?}"
        );
        assert!(
            cancel.load(Ordering::Acquire),
            "H-17: Drop must set cancel flag with Release ordering"
        );
        let _ = release_tx.send(());
        let saw_cancel = done_signal_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("detached worker must finish cleanly once released");
        assert!(saw_cancel, "worker must observe cancel == true");

        // 2. Already-finished worker joins cleanly in O(1).
        let cancel2 = Arc::new(AtomicBool::new(false));
        let (_tx2, rx2) = mpsc::channel();
        let (fin_tx, fin_rx) = mpsc::channel();
        let h2 = std::thread::spawn(move || {
            let _ = fin_tx.send(());
        });
        fin_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("finished worker");
        let wait_dl = Instant::now() + Duration::from_secs(1);
        while !h2.is_finished() && Instant::now() < wait_dl {
            std::thread::sleep(Duration::from_millis(1));
        }
        let job2 = KaraTemplaterJob {
            doc_instance_id: 2,
            start_commit_id: 1,
            cancel: cancel2,
            done_rx: rx2,
            handle: Some(h2),
        };
        let t1 = Instant::now();
        drop(job2);
        assert!(t1.elapsed() < Duration::from_millis(8));
    }

    #[test]
    fn w19_h18_second_sub_replacement_and_close_invalidate_audio_inactive_spans() {
        let main_raw = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,Main0\nDialogue: 0,0:00:08.00,0:00:09.00,Default,,0,0,0,,Main1\n";
        let first_sec_raw = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,SecA0\nDialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,SecA1\n";
        let other_sec_raw = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,SecB0\nDialogue: 0,0:00:05.00,0:00:06.00,Default,,0,0,0,,SecB1\n";

        let mut app = EditorApp::new_without_demo_media(parse_ass(main_raw).value);
        app.shell.audio.inactive_lines_mode = 3;
        app.shell.audio.viewport.scroll_ms = 0.0;
        app.shell.audio.viewport.width_px = 1000.0;
        app.shell.audio.viewport.ms_per_px = 10.0; // visible [0..10_000]

        app.open_second_subtitle_script(
            parse_ass(first_sec_raw).value,
            None,
            second_sub::SecondSubFormat::Ass,
        );
        app.set_second_subtitle_mode(second_sub::SecondSubMode::Editable);
        app.set_second_subtitle_edit_target(second_sub::EditTarget::Second);
        app.sync_audio_snap_and_spans();
        assert_eq!(
            app.shell.audio.inactive_spans,
            vec![timing_controller::TimeRangeMs {
                start_ms: 2_000,
                end_ms: 3_000,
            }],
            "SecondSub A row 1 must be shown"
        );

        // Replace with SecondSub B having identical row_count == 2, non_text_rev == 0, active_line == Some(0).
        app.open_second_subtitle_script(
            parse_ass(other_sec_raw).value,
            None,
            second_sub::SecondSubFormat::Ass,
        );
        assert!(
            app.last_audio_inactive_key.is_none(),
            "H-18: attach_second_sub_ctrl must clear last_audio_inactive_key"
        );
        app.set_second_subtitle_edit_target(second_sub::EditTarget::Second);
        app.sync_audio_snap_and_spans();
        assert_eq!(
            app.shell.audio.inactive_spans,
            vec![timing_controller::TimeRangeMs {
                start_ms: 5_000,
                end_ms: 6_000,
            }],
            "H-18: SecondSub B must not show stale inactive spans from SecondSub A"
        );

        // Even if SecondSub is swapped directly without clearing last_audio_inactive_key,
        // AudioInactiveKey::doc_instance_id must catch the new DocumentController instance.
        let mut ctrl_c = second_sub::SecondSubController::from_script_classified(
            parse_ass(
                "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,SecC0\nDialogue: 0,0:00:06.50,0:00:07.50,Default,,0,0,0,,SecC1\n",
            )
            .value,
            None,
            second_sub::SecondSubFormat::Ass,
        );
        ctrl_c.set_mode(second_sub::SecondSubMode::Editable);
        ctrl_c.set_edit_target(second_sub::EditTarget::Second);
        ctrl_c.doc.set_selection(Some(0), &[0]);
        app.second_sub = Some(ctrl_c);
        app.sync_audio_snap_and_spans();
        assert_eq!(
            app.shell.audio.inactive_spans,
            vec![timing_controller::TimeRangeMs {
                start_ms: 6_500,
                end_ms: 7_500,
            }],
            "H-18: doc_instance_id in AudioInactiveKey must prevent stale spans across controllers"
        );

        // Closing SecondSub clears last_audio_inactive_key and restores Main spans cleanly.
        app.force_close_second_subtitle();
        assert!(
            app.last_audio_inactive_key.is_none(),
            "H-18: close second sub must clear last_audio_inactive_key"
        );
        app.sync_audio_snap_and_spans();
        assert_eq!(
            app.shell.audio.inactive_spans,
            vec![timing_controller::TimeRangeMs {
                start_ms: 8_000,
                end_ms: 9_000,
            }]
        );
    }

    #[test]
    fn w19_h18_audio_inactive_index_matches_bruteforce_and_scales_sublinearly() {
        // 1. Exact equivalence vs brute-force on unsorted, overlapping, spanning, duplicate,
        //    degenerate (start > end), and Comment lines.
        let mut script = ScriptFile::new_default();
        let sec = script.ensure_events_section_mut();
        let raw_rows: &[(bool, u32, u32)] = &[
            (false, 0, 144_000),   // 24-min full spanning watermark
            (true, 0, 144_000),    // 24-min spanning comment
            (false, 5_000, 6_000), // unsorted
            (false, 1_000, 2_500),
            (false, 1_000, 2_500), // exact duplicate timing
            (true, 1_500, 3_500),  // overlapping comment
            (false, 3_000, 1_200), // degenerate start > end
            (false, 2_400, 4_000),
            (false, 9_500, 10_500),
            (true, 4_000, 9_000),
            (false, 20_000, 21_000),
            (false, 0, 500),
        ];
        for (i, &(is_comment, s_cs, e_cs)) in raw_rows.iter().enumerate() {
            let mut ev = AssEvent::dialogue(
                AssTime::from_cs(s_cs),
                AssTime::from_cs(e_cs),
                format!("Row {i}"),
            );
            if is_comment {
                ev.set_kind(EventKind::Comment);
            }
            sec.push_event(ev);
        }

        let mut index = AudioInactiveSpanIndex::default();
        index.rebuild(
            AudioSpanIndexKey {
                is_second: false,
                doc_instance_id: 1,
                non_text_rev: 0,
                row_count: raw_rows.len(),
            },
            &script,
        );

        let windows: &[(i64, i64)] = &[
            (-5_000, -1),
            (0, 0),
            (0, 15_000),
            (10_000, 25_000),
            (25_000, 40_000),
            (50_000, 60_000),
            (95_000, 110_000),
            (190_000, 220_000),
            (500_000, 600_000),
            (2_000_000, 3_000_000),
        ];
        let mut indexed_out = Vec::with_capacity(32);
        let mut brute_out = Vec::with_capacity(32);
        for &(vs, ve) in windows {
            for inc_comments in [false, true] {
                for active in [None, Some(0), Some(3), Some(5)] {
                    indexed_out.clear();
                    brute_out.clear();
                    let _ = index.query(vs, ve, active, inc_comments, &mut indexed_out);
                    for (idx, &(is_comment, s_cs, e_cs)) in raw_rows.iter().enumerate() {
                        if Some(idx) == active || (!inc_comments && is_comment) {
                            continue;
                        }
                        let start_ms = i64::from(s_cs) * 10;
                        let end_ms = i64::from(e_cs) * 10;
                        if end_ms >= vs && start_ms <= ve {
                            brute_out.push(timing_controller::TimeRangeMs { start_ms, end_ms });
                        }
                    }
                    indexed_out.sort_unstable_by_key(|r| (r.start_ms, r.end_ms));
                    brute_out.sort_unstable_by_key(|r| (r.start_ms, r.end_ms));
                    assert_eq!(
                        indexed_out, brute_out,
                        "H-18: indexed spans mismatch brute-force for win=({vs},{ve}), inc={inc_comments}, active={active:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn w19_h18_audio_inactive_index_scales_sublinearly_with_zero_scroll_reallocs() {
        // Sub-linear O(log N + K) scaling + zero extra allocations on 64k lines (even with
        // a full-episode spanning line and 16k long comment lines!).
        let mut big = ScriptFile::new_default();
        let big_sec = big.ensure_events_section_mut();
        // Full-episode dialogue line at index 0 (tests worst-case against naive prefix-max scan).
        big_sec.push_event(AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(10_000_000),
            "Watermark".to_owned(),
        ));
        for i in 1..64_000u32 {
            let mut ev = AssEvent::dialogue(
                AssTime::from_cs(i * 100),
                AssTime::from_cs(i * 100 + 80),
                "L".to_owned(),
            );
            if i % 4 == 0 {
                // Long comment line spanning to end of file (pruned when inc_comments == false).
                ev.set_kind(EventKind::Comment);
                ev.set_end(AssTime::from_cs(10_000_000));
            }
            big_sec.push_event(ev);
        }

        let mut big_idx = AudioInactiveSpanIndex::default();
        big_idx.rebuild(
            AudioSpanIndexKey {
                is_second: false,
                doc_instance_id: 2,
                non_text_rev: 0,
                row_count: 64_000,
            },
            &big,
        );

        let mut out = Vec::with_capacity(64);
        let cap_before = out.capacity();
        for step in 0..20i64 {
            out.clear();
            let vs = 50_000_000 + step * 5_000;
            let ve = vs + 4_000;
            let (nodes, scanned) = big_idx.query(vs, ve, Some(10), false, &mut out);
            assert!(
                !out.is_empty() && out.len() <= 8,
                "expected watermark + ~4 visible lines, got {}",
                out.len()
            );
            assert!(
                scanned <= 256,
                "H-18: O(log N + K) query must scan <= 256 entries out of 64k, scanned {scanned}"
            );
            assert!(
                nodes <= 64,
                "H-18: O(log N + K) query must visit <= 64 tree nodes out of 64k, visited {nodes}"
            );
        }
        assert_eq!(
            out.capacity(),
            cap_before,
            "H-18: steady-state audio scroll queries must perform 0 reallocations on inactive_spans"
        );
    }

    #[test]
    fn w23_f5_item_i_fallback_recovery_dir_discovered_and_recovered() {
        let root = tempfile::tempdir().expect("tempdir");
        let blocked_primary = root.path().join("blocked_primary");
        fs::write(&blocked_primary, b"blocker").expect("write blocker");
        let fallback_dir = root.path().join("isolated_fallback");
        fs::create_dir_all(&fallback_dir).expect("mkdir fallback");

        let ass_sample = concat!(
            "[Script Info]\nScriptType: v4.00+\n\n[Events]\n",
            "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
            "Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,FallbackLine\n",
        );
        let dump_path = fallback_dir.join("crashed-1700000000000-CRASH-RECOVERY.ass");
        fs::write(&dump_path, ass_sample).expect("write fallback snapshot");

        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        app.autosave_cfg.autosave_dir = blocked_primary;
        app.fallback_recovery_dir = Some(fallback_dir);

        assert_eq!(app.check_crash_recovery(), 1);
        assert_eq!(app.recovery_candidates[0].path, dump_path);
        app.recover_candidate(0).expect("recover from fallback");
        assert_eq!(
            app.shell
                .doc
                .script()
                .events()
                .next()
                .expect("event")
                .text(),
            "FallbackLine"
        );
        assert_eq!(
            app.recovery_candidates,
            [] as [autosave::RecoveryCandidate; 0]
        );
    }

    #[test]
    fn d05_autosave_error_variants_localize_cleanly_in_vi() {
        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        app.shell.set_locale(i18n_catalog::Locale::Vi);
        let p = PathBuf::from("demo.ass");
        let ro = autosave::AutosaveError::ReadOnlyTarget {
            path: p.clone(),
            source: std::io::Error::from(std::io::ErrorKind::PermissionDenied),
        };
        let in_use = autosave::AutosaveError::TargetInUse {
            path: p.clone(),
            source: std::io::Error::from_raw_os_error(32),
        };
        let disk_full = autosave::AutosaveError::DiskFull {
            path: p.clone(),
            source: std::io::Error::from(std::io::ErrorKind::StorageFull),
        };
        let lock_busy = autosave::AutosaveError::SaveLockBusy {
            path: p,
            source: std::io::Error::from(std::io::ErrorKind::WouldBlock),
        };

        let ro_msg = app.localized_autosave_error(&ro);
        assert!(
            ro_msg.contains("chỉ đọc") && !ro_msg.contains("target path is read-only"),
            "{ro_msg}"
        );
        let in_use_msg = app.localized_autosave_error(&in_use);
        assert!(in_use_msg.contains("tiến trình khác"), "{in_use_msg}");
        let full_msg = app.localized_autosave_error(&disk_full);
        assert!(full_msg.contains("dung lượng"), "{full_msg}");
        let busy_msg = app.localized_autosave_error(&lock_busy);
        assert!(busy_msg.contains("khóa lưu"), "{busy_msg}");

        let reason = app.localized_autosave_reason(&ro);
        let manual = app
            .manual_save_error(Path::new("C:\\tmp\\sub.ass"), &reason)
            .user_message();
        assert_eq!(manual.matches("C:\\tmp\\sub.ass").count(), 1, "{manual}");
    }
}

#[derive(Default)]
struct RecoveryBuckets {
    main: Vec<RecoveryCandidate>,
    second: Vec<RecoveryCandidate>,
    orphan: Vec<RecoveryCandidate>,
    seen: HashSet<PathBuf>,
}

#[derive(Debug)]
pub(crate) enum AssEncodeError {
    Unmappable { encoding: String, snap: String },
    Format { message: String },
}

pub mod file_menu;
