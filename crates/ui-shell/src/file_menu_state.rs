//! File menu state: 10-entry MRU Recent list, lazy modern icon atlas cache, video-subtitle
//! availability flag, Open Autosaved Subtitles dialog state, Unsaved-Changes prompt routing,
//! and File modal dialogs (Error loading file, `MicroDVD` FPS, Text Import Options, non-ASS Save As notice).

use crate::AppShell;
use egui::{Rect, TextureHandle, TextureId, TextureOptions, Ui, Vec2};
use recovery::{OpenAutosaveAction, OpenAutosaveDialogState, show_open_autosave_dialog};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, PoisonError, mpsc};
const AEGISUB_FPS_CHOICES: [(&str, Option<f64>); 12] = [
    ("From video (CFR)", None),
    ("15", Some(15.0)),
    ("23.976", Some(24_000.0 / 1_001.0)),
    ("24", Some(24.0)),
    ("25", Some(25.0)),
    ("29.97", Some(30_000.0 / 1_001.0)),
    ("30", Some(30.0)),
    ("50", Some(50.0)),
    ("59.94", Some(60_000.0 / 1_001.0)),
    ("60", Some(60.0)),
    ("119.88", Some(120_000.0 / 1_001.0)),
    ("120", Some(120.0)),
];
use theme::Palette;
use ui_dialogs::{ActiveDialog, DialogAction, HelpTopic};
use ui_dialogs_extra::ExportDialogAction;
use ui_theme::{MenuIcon, build_menu_icon_atlas_padded};

/// Transparent border padding (`>= 2 px`) around every icon cell in `hlouis_menu_icons`.
pub(crate) const MENU_ICON_PAD_PX: usize = 2;

/// Inner artwork resolution (`px`) + `2 * MENU_ICON_PAD_PX` cell size for menu icons at `ppp`.
#[inline]
#[must_use]
pub(crate) fn menu_icon_dims_for_ppp(ppp: f32) -> (usize, usize) {
    let safe_ppp = if ppp.is_finite() {
        ppp.clamp(0.5, 8.0)
    } else {
        1.0
    };
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let inner_px = ((18.0 * safe_ppp).round() as usize).clamp(18, 56);
    (inner_px, inner_px + MENU_ICON_PAD_PX * 2)
}

/// Owner-decided Recent menu cap (10 most recently opened subtitle files, newest first).
pub const MAX_RECENT_FILES: usize = 10;

/// Deferred File menu action waiting for the user's Save / Don't save / Cancel choice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnsavedPendingAction {
    NewSubtitles,
    OpenSubtitles,
    OpenCharset,
    OpenAutosaved,
    ApplyMkvReplacement { main: bool, second: bool },
    OpenRecent(PathBuf),
    Revert,
    Exit,
}

/// File-menu-specific modal dialogs rendered by `ui-shell`.
#[derive(Debug, Clone, PartialEq)]
pub enum FileModal {
    ErrorLoading {
        title: String,
        message: String,
    },
    MicroDvdFps {
        path: PathBuf,
        encoding: Option<String>,
        is_save: bool,
        is_second: bool,
    },
    TxtImportOptions {
        path: PathBuf,
        encoding: Option<String>,
    },
    SecondVttSave {
        dest: PathBuf,
        doc_id: u64,
    },
    NonAssSaveNotice(NonAssSaveRequest),
}

/// A non-ASS save and the notice preference chosen for this attempt only.
#[derive(Debug, Clone, PartialEq)]
pub struct NonAssSaveRequest {
    pub dest: PathBuf,
    pub encoding: String,
    pub is_second: bool,
    pub microdvd_fps: Option<f64>,
    pub dont_show_again: bool,
}

impl NonAssSaveRequest {
    /// Each new notice starts with an unchecked opt-out.
    #[must_use]
    pub const fn new(
        dest: PathBuf,
        encoding: String,
        is_second: bool,
        microdvd_fps: Option<f64>,
    ) -> Self {
        Self {
            dest,
            encoding,
            is_second,
            microdvd_fps,
            dont_show_again: false,
        }
    }
}

/// A deliberate choice for one secondary `WebVTT` destination and document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecondVttChoice {
    SaveAsAss,
    WriteVtt,
}

/// One pre-formatted row for the `File -> Recent >` submenu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentMenuEntry {
    pub label: String,
    pub path: PathBuf,
    pub exists: bool,
}

#[derive(Default)]
struct MenuIconAtlasCache {
    key: Option<(u64, usize)>,
    texture: Option<TextureHandle>,
}

impl MenuIconAtlasCache {
    fn ensure(&mut self, ui: &Ui, theme_rev: u64, pal: &Palette) -> TextureId {
        let (inner_px, cell_px) = menu_icon_dims_for_ppp(ui.ctx().pixels_per_point());
        let key = (theme_rev, cell_px);
        if self.key != Some(key) || self.texture.is_none() {
            let img = build_menu_icon_atlas_padded(inner_px, MENU_ICON_PAD_PX, pal);
            let tex = ui
                .ctx()
                .load_texture("hlouis_menu_icons", img, TextureOptions::LINEAR);
            self.texture = Some(tex);
            self.key = Some(key);
        }
        self.texture
            .as_ref()
            .map_or(TextureId::default(), TextureHandle::id)
    }
}

type CachedRecentList = Option<(u64, Vec<RecentMenuEntry>)>;
#[cfg(test)]
type TestProbeHook = Arc<dyn Fn(u64) + Send + Sync>;

#[inline]
fn is_recent_regular_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file())
}

struct ProbeBatch {
    gen_id: u64,
    paths: Vec<(PathBuf, Option<bool>)>,
    ctx: Option<egui::Context>,
}

struct ProbeResultBatch {
    gen_id: u64,
    entries: Vec<(PathBuf, bool)>,
}

#[derive(Default)]
struct ProbeInbox {
    pending: Option<ProbeBatch>,
    latest_gen: u64,
    shutdown: bool,
}

struct RecentProbeState {
    inbox: Arc<(Mutex<ProbeInbox>, Condvar)>,
    done: Arc<(Mutex<u64>, Condvar)>,
    tx: mpsc::Sender<ProbeResultBatch>,
    rx: mpsc::Receiver<ProbeResultBatch>,
    worker: Option<std::thread::JoinHandle<()>>,
    next_gen: u64,
    applied_gen: u64,
    prefetch_sig: Option<u64>,
    session_active: bool,
    session_sig: Option<u64>,
    #[cfg(test)]
    test_hook: Option<TestProbeHook>,
}

impl RecentProbeState {
    fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            inbox: Arc::new((Mutex::new(ProbeInbox::default()), Condvar::new())),
            done: Arc::new((Mutex::new(0), Condvar::new())),
            tx,
            rx,
            worker: None,
            next_gen: 0,
            applied_gen: 0,
            prefetch_sig: None,
            session_active: false,
            session_sig: None,
            #[cfg(test)]
            test_hook: None,
        }
    }

    fn ensure_worker_started(&mut self) -> bool {
        if self.worker.is_some() {
            return true;
        }
        let inbox = Arc::clone(&self.inbox);
        let done = Arc::clone(&self.done);
        let tx = self.tx.clone();
        #[cfg(test)]
        let test_hook = self.test_hook.clone();
        match std::thread::Builder::new()
            .name("hlouis-recent-probe".to_owned())
            .spawn(move || {
                run_recent_probe_worker(
                    &inbox,
                    &done,
                    &tx,
                    #[cfg(test)]
                    test_hook.as_ref(),
                );
            }) {
            Ok(handle) => {
                self.worker = Some(handle);
                true
            }
            Err(_) => false,
        }
    }

    fn enqueue(
        &mut self,
        paths: Vec<(PathBuf, Option<bool>)>,
        ctx: Option<egui::Context>,
    ) -> Option<u64> {
        if !self.ensure_worker_started() {
            return None;
        }
        self.next_gen = self.next_gen.wrapping_add(1).max(1);
        let gen_id = self.next_gen;
        let mut guard = self.inbox.0.lock().unwrap_or_else(PoisonError::into_inner);
        guard.latest_gen = gen_id;
        guard.pending = Some(ProbeBatch { gen_id, paths, ctx });
        drop(guard);
        self.inbox.1.notify_one();
        Some(gen_id)
    }
}

impl Drop for RecentProbeState {
    fn drop(&mut self) {
        if let Some(handle) = self.worker.take() {
            {
                let mut guard = self.inbox.0.lock().unwrap_or_else(PoisonError::into_inner);
                guard.shutdown = true;
                guard.pending = None;
            }
            self.inbox.1.notify_all();
            let _ = handle.join();
        }
    }
}

fn run_recent_probe_worker(
    inbox: &(Mutex<ProbeInbox>, Condvar),
    done: &(Mutex<u64>, Condvar),
    tx: &mpsc::Sender<ProbeResultBatch>,
    #[cfg(test)] test_hook: Option<&TestProbeHook>,
) {
    loop {
        let batch = {
            let mut guard = inbox.0.lock().unwrap_or_else(PoisonError::into_inner);
            loop {
                if guard.shutdown {
                    return;
                }
                if let Some(b) = guard.pending.take() {
                    break b;
                }
                guard = inbox.1.wait(guard).unwrap_or_else(PoisonError::into_inner);
            }
        };
        #[cfg(test)]
        if let Some(hook) = test_hook {
            hook(batch.gen_id);
        }
        let superseded = {
            let guard = inbox.0.lock().unwrap_or_else(PoisonError::into_inner);
            guard.shutdown || guard.latest_gen > batch.gen_id
        };
        if !superseded {
            let mut changed = false;
            let mut entries = Vec::with_capacity(batch.paths.len());
            for (p, prev) in batch.paths {
                let ok = is_recent_regular_file(&p);
                if prev.map_or(!ok, |was| was != ok) {
                    changed = true;
                }
                entries.push((p, ok));
            }
            if tx
                .send(ProbeResultBatch {
                    gen_id: batch.gen_id,
                    entries,
                })
                .is_ok()
                && changed
                && let Some(ref ctx) = batch.ctx
            {
                ctx.request_repaint();
            }
        }
        let mut done_gen = done.0.lock().unwrap_or_else(PoisonError::into_inner);
        if batch.gen_id > *done_gen {
            *done_gen = batch.gen_id;
        }
        done.1.notify_all();
    }
}

fn wait_for_probe_gen(done: &(Mutex<u64>, Condvar), target_gen: u64) {
    let mut done_gen = done.0.lock().unwrap_or_else(PoisonError::into_inner);
    while *done_gen < target_gen {
        done_gen = done
            .1
            .wait(done_gen)
            .unwrap_or_else(PoisonError::into_inner);
    }
}

/// Shell-side state for the Aegisub 3.5.1 + owner File & Video menu reworks.
#[allow(clippy::struct_excessive_bools)]
pub struct FileMenuState {
    /// Most recently opened subtitle files, newest first, capped at [`MAX_RECENT_FILES`] (10).
    pub recent_files: Vec<PathBuf>,
    /// Most recently opened real video files (never `?dummy:`), newest first, capped at 10.
    pub recent_videos: Vec<PathBuf>,
    /// Most recently opened timecode files, newest first, capped at 10.
    pub recent_timecodes: Vec<PathBuf>,
    /// Most recently opened keyframe files, newest first, capped at 10.
    pub recent_keyframes: Vec<PathBuf>,
    /// Most recently opened real audio files (never procedural blank/noise), newest first, capped at 10.
    pub recent_audios: Vec<PathBuf>,
    /// Recent video path chosen from `Video -> Recent >`, drained by `app-core`.
    pub pending_recent_video_open: Option<PathBuf>,
    /// Recent audio path chosen from `Audio -> Recent >`, drained by `app-core`.
    pub pending_recent_audio_open: Option<PathBuf>,
    /// Recent timecodes path chosen from `Video -> Timecodes -> Recent >`, drained/handled.
    pub pending_recent_timecodes_open: Option<PathBuf>,
    /// Recent keyframes path chosen from `Video -> Keyframes -> Recent >`, drained/handled.
    pub pending_recent_keyframes_open: Option<PathBuf>,
    /// Whether the currently loaded video container exposes at least one subtitle stream.
    pub video_has_subtitles: bool,
    /// Whether a real video file path is currently open (enables `Audio -> Open Audio from Video`).
    pub video_path_loaded: bool,
    /// Whether the editable second subtitle has unsaved changes (synced by `app-core`).
    pub second_sub_dirty: bool,
    /// Whether the second subtitle is backed by a file path on disk (`Opus #54`).
    pub second_sub_has_path: bool,
    /// Optional filename/label of the dirty second subtitle shown in Unsaved Changes prompts (`#123-ui`).
    pub second_sub_dirty_label: Option<String>,
    /// Maximum Recent items retained per MRU list (synced from `settings.general.max_recent_files`, default 10, max 64).
    pub max_recent_files: usize,
    /// Whether the non-ASS Save As loss notice is suppressed ("Do not show again").
    pub suppress_non_ass_save_notice: bool,
    /// Configured autosave directory for lazy `Open Autosaved Subtitles...` listing.
    pub autosave_dir: Option<PathBuf>,
    /// State for the Aegisub-style `Open autosave file` dialog.
    pub open_autosave: OpenAutosaveDialogState,
    /// Action awaiting the `Save / Don't save / Cancel` unsaved-changes prompt.
    pub pending_unsaved_action: Option<UnsavedPendingAction>,
    /// Recent file chosen from `File -> Recent >`, drained by the host (`app-core`).
    pub pending_recent_open: Option<PathBuf>,
    /// Autosave snapshot chosen from `Open Autosaved Subtitles...`, drained by the host.
    pub pending_autosave_open: Option<PathBuf>,
    /// Active file modal dialog (Error loading file, `MicroDVD` FPS, Text Import Options, non-ASS Save notice).
    pub modal: Option<FileModal>,
    /// Selected index into [`AEGISUB_FPS_CHOICES`] for the `MicroDVD` FPS prompt (defaults to `23.976`).
    pub microdvd_fps_index: usize,
    /// Exact video rate offered when the prompt opened, rechecked by the host before use.
    pub microdvd_video_rate: Option<(u64, u64)>,
    /// Confirmed `MicroDVD` open/save parameters drained by `app-core`.
    #[allow(clippy::type_complexity)]
    pub confirmed_microdvd: Option<(PathBuf, Option<String>, Option<f64>, bool, bool)>,
    /// Text import options state (`Actor separator`, `Comment starter`, `Include blank lines`).
    pub txt_actor_separator: String,
    pub txt_comment_starter: String,
    pub txt_include_blank_lines: bool,
    /// Confirmed Text import open parameters drained by `app-core`.
    pub confirmed_txt_import: Option<(PathBuf, Option<String>, String, String, bool)>,
    /// Confirmed non-ASS Save As parameters drained by `app-core`.
    pub confirmed_non_ass_save: Option<NonAssSaveRequest>,
    pub confirmed_second_vtt: Option<(u64, PathBuf, SecondVttChoice)>,
    /// Lazily built Cyber-HUD icon atlas covering File, Edit, and Subtitle menus.
    menu_icon_atlas: MenuIconAtlasCache,
    /// Per-menu-session cache of regular-file probe results (`metadata(p).is_file()`) so open
    /// Recent submenus never hit disk synchronously on the UI thread.
    recent_exists_cache: RefCell<HashMap<PathBuf, bool>>,
    /// Per-menu-session cache of formatted Recent entry vectors keyed by `(kind, list_len, limit)`
    /// so steady open-menu frames allocate zero bytes (`#185`).
    recent_entries_cache: RefCell<[CachedRecentList; 5]>,
    /// Lazy background worker & coalesced generation state for off-thread Recent probing.
    recent_probe: RefCell<RecentProbeState>,
}

impl Default for FileMenuState {
    fn default() -> Self {
        Self {
            recent_files: Vec::new(),
            recent_videos: Vec::new(),
            recent_timecodes: Vec::new(),
            recent_keyframes: Vec::new(),
            recent_audios: Vec::new(),
            pending_recent_video_open: None,
            pending_recent_audio_open: None,
            pending_recent_timecodes_open: None,
            pending_recent_keyframes_open: None,
            video_has_subtitles: false,
            video_path_loaded: false,
            second_sub_dirty: false,
            second_sub_has_path: false,
            second_sub_dirty_label: None,
            max_recent_files: MAX_RECENT_FILES,
            suppress_non_ass_save_notice: false,
            autosave_dir: None,
            open_autosave: OpenAutosaveDialogState::default(),
            pending_unsaved_action: None,
            pending_recent_open: None,
            pending_autosave_open: None,
            modal: None,
            microdvd_fps_index: 2, // 23.976
            confirmed_microdvd: None,
            microdvd_video_rate: None,
            txt_actor_separator: ":".to_owned(),
            txt_comment_starter: "#".to_owned(),
            txt_include_blank_lines: false,
            confirmed_txt_import: None,
            confirmed_non_ass_save: None,
            confirmed_second_vtt: None,
            menu_icon_atlas: MenuIconAtlasCache::default(),
            recent_exists_cache: RefCell::new(HashMap::new()),
            recent_entries_cache: RefCell::new([None, None, None, None, None]),
            recent_probe: RefCell::new(RecentProbeState::new()),
        }
    }
}

fn mru_list_sig(list: &[PathBuf], limit: usize) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ (limit as u64);
    for p in list.iter().take(limit) {
        for &b in p.as_os_str().as_encoded_bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        h ^= 0xFF;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn mru_path_fallback_key(path: &Path) -> PathBuf {
    let normalized: PathBuf = std::path::absolute(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .components()
        .collect();
    #[cfg(windows)]
    {
        let mut s = normalized.to_string_lossy().into_owned();
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            s = format!(r"\\{rest}");
        } else if let Some(rest) = s.strip_prefix(r"\\?\") {
            s = rest.to_owned();
        }
        PathBuf::from(s.replace('/', r"\").to_lowercase())
    }
    #[cfg(not(windows))]
    {
        normalized
    }
}

fn mru_path_dedup_key(path: &Path) -> PathBuf {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| {
        std::path::absolute(path)
            .unwrap_or_else(|_| path.to_path_buf())
            .components()
            .collect()
    });
    #[cfg(windows)]
    {
        let mut s = resolved.to_string_lossy().into_owned();
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            s = format!(r"\\{rest}");
        } else if let Some(rest) = s.strip_prefix(r"\\?\") {
            s = rest.to_owned();
        }
        PathBuf::from(s.replace('/', r"\").to_lowercase())
    }
    #[cfg(not(windows))]
    {
        resolved
    }
}

fn record_mru_path(list: &mut Vec<PathBuf>, path: PathBuf, limit: usize) {
    let cap = limit.clamp(1, 64);
    let key = mru_path_dedup_key(&path);
    let fallback_key = mru_path_fallback_key(&path);
    list.retain(|p| mru_path_dedup_key(p) != key && mru_path_fallback_key(p) != fallback_key);
    list.insert(0, path);
    list.truncate(cap);
}

fn remove_mru_path(list: &mut Vec<PathBuf>, path: &Path) {
    let key = mru_path_dedup_key(path);
    let fallback_key = mru_path_fallback_key(path);
    list.retain(|p| {
        mru_path_dedup_key(p.as_path()) != key && mru_path_fallback_key(p.as_path()) != fallback_key
    });
}

#[inline]
fn make_recent_entry(idx: usize, path: &Path, exists: bool) -> RecentMenuEntry {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .map_or_else(|| path.to_string_lossy().into_owned(), str::to_owned);
    let num = idx + 1;
    RecentMenuEntry {
        label: format!("{num}. {name}"),
        path: path.to_path_buf(),
        exists,
    }
}

fn build_mru_entries_from_map(
    list: &[PathBuf],
    cache: &HashMap<PathBuf, bool>,
    limit: usize,
    optimistic_pending: bool,
) -> Vec<RecentMenuEntry> {
    let cap = limit.clamp(1, 64);
    let mut out = Vec::with_capacity(list.len().min(cap));
    for (idx, path) in list.iter().take(cap).enumerate() {
        let exists = cache
            .get(path.as_path())
            .copied()
            .unwrap_or(optimistic_pending);
        out.push(make_recent_entry(idx, path, exists));
    }
    out
}

impl FileMenuState {
    #[inline]
    fn effective_limit(&self) -> usize {
        self.max_recent_files.clamp(1, 64)
    }

    fn all_mru_sig(&self) -> u64 {
        let limit = self.effective_limit();
        let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ (limit as u64);
        for list in [
            &self.recent_files,
            &self.recent_videos,
            &self.recent_timecodes,
            &self.recent_keyframes,
            &self.recent_audios,
        ] {
            h ^= mru_list_sig(list, limit);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        h
    }

    fn collect_all_mru_paths_with_known(&self) -> Vec<(PathBuf, Option<bool>)> {
        let cap = self.effective_limit();
        let cache_ref = self.recent_exists_cache.borrow();
        let mut out: Vec<(PathBuf, Option<bool>)> = Vec::new();
        for list in [
            &self.recent_files,
            &self.recent_videos,
            &self.recent_timecodes,
            &self.recent_keyframes,
            &self.recent_audios,
        ] {
            for p in list.iter().take(cap) {
                if !out.iter().any(|(existing, _)| existing == p) {
                    out.push((p.clone(), cache_ref.get(p.as_path()).copied()));
                }
            }
        }
        out
    }

    fn poll_recent_probe_results(&self) -> bool {
        let mut updated = false;
        {
            let mut probe = self.recent_probe.borrow_mut();
            if probe.next_gen == probe.applied_gen {
                return false;
            }
            let mut cache_ref = self.recent_exists_cache.borrow_mut();
            while let Ok(batch) = probe.rx.try_recv() {
                if batch.gen_id < probe.applied_gen {
                    continue;
                }
                probe.applied_gen = batch.gen_id;
                for (path, ok) in batch.entries {
                    let prev = cache_ref.insert(path, ok);
                    if prev != Some(ok) {
                        updated = true;
                    }
                }
            }
        }
        if updated {
            let mut entries = self.recent_entries_cache.borrow_mut();
            for slot in entries.iter_mut() {
                *slot = None;
            }
        }
        updated
    }

    /// Non-blockingly drains completed worker results and starts an off-thread probe across all 5
    /// Recent lists whenever any list changes (0 allocs on steady frames).
    pub(crate) fn poll_and_prefetch_recent_probes(&self, ctx: &egui::Context) {
        self.poll_recent_probe_results();
        let sig = self.all_mru_sig();
        let session_active = {
            let probe = self.recent_probe.borrow();
            if probe.prefetch_sig == Some(sig) {
                return;
            }
            probe.session_active
        };
        self.recent_probe.borrow_mut().prefetch_sig = Some(sig);
        let paths = self.collect_all_mru_paths_with_known();
        if !paths.is_empty() {
            let _ = self
                .recent_probe
                .borrow_mut()
                .enqueue(paths, session_active.then(|| ctx.clone()));
        }
    }

    /// Starts a coalesced off-thread disk probe for all 5 Recent lists when a host menu opens.
    pub(crate) fn ensure_recent_session_probe(&self, ctx: &egui::Context) {
        self.poll_recent_probe_results();
        let sig = self.all_mru_sig();
        let need_probe = {
            let mut probe = self.recent_probe.borrow_mut();
            let first = !probe.session_active || probe.session_sig != Some(sig);
            if first {
                probe.session_active = true;
                probe.session_sig = Some(sig);
            }
            first
        };
        if need_probe {
            let paths = self.collect_all_mru_paths_with_known();
            if !paths.is_empty() {
                let _ = self
                    .recent_probe
                    .borrow_mut()
                    .enqueue(paths, Some(ctx.clone()));
            }
        }
    }

    /// Ends the active Recent menu session when host menus close so the next open refreshes disk
    /// status (O(1) 0-alloc check when already closed).
    pub(crate) fn end_recent_probe_session(&self) {
        if self.recent_probe.borrow().session_active {
            self.invalidate_recent_exists_cache();
        }
    }

    /// Clears cached file-probe results when menus close or recent lists mutate so the next menu
    /// open refreshes disk status off the UI thread.
    pub fn invalidate_recent_exists_cache(&self) {
        let mut c = self.recent_exists_cache.borrow_mut();
        if !c.is_empty() {
            c.clear();
        }
        let mut entries = self.recent_entries_cache.borrow_mut();
        for slot in entries.iter_mut() {
            *slot = None;
        }
        let mut probe = self.recent_probe.borrow_mut();
        probe.session_active = false;
        probe.session_sig = None;
        probe.prefetch_sig = None;
    }

    #[cfg(test)]
    pub(crate) fn wait_for_recent_probe(&self) {
        let (target_gen, done) = {
            let probe = self.recent_probe.borrow();
            (probe.next_gen, Arc::clone(&probe.done))
        };
        if target_gen > 0 {
            wait_for_probe_gen(&done, target_gen);
            self.poll_recent_probe_results();
        }
    }

    #[cfg(test)]
    pub(crate) fn set_recent_probe_hook_for_tests(&self, hook: Option<TestProbeHook>) {
        self.recent_probe.borrow_mut().test_hook = hook;
    }

    #[cfg(test)]
    pub(crate) fn enqueue_recent_probe_for_tests(&self, paths: Vec<PathBuf>) -> Option<u64> {
        let tagged = paths.into_iter().map(|p| (p, None)).collect();
        self.recent_probe.borrow_mut().enqueue(tagged, None)
    }

    #[cfg(test)]
    pub(crate) fn poll_recent_probe_results_for_tests(&self) -> bool {
        self.poll_recent_probe_results()
    }

    fn build_mru_entries_via_worker(&self, list: &[PathBuf]) -> Vec<RecentMenuEntry> {
        let cap = self.effective_limit();
        if list.is_empty() {
            return Vec::new();
        }
        self.poll_recent_probe_results();
        let mut out = Vec::with_capacity(list.len().min(cap));
        let mut missing: Vec<(PathBuf, Option<bool>)> = Vec::new();
        {
            let cache_ref = self.recent_exists_cache.borrow();
            for (idx, path) in list.iter().take(cap).enumerate() {
                if let Some(&exists) = cache_ref.get(path.as_path()) {
                    out.push(make_recent_entry(idx, path, exists));
                } else {
                    missing.push((path.clone(), None));
                }
            }
        }
        if missing.is_empty() {
            return out;
        }
        let done = Arc::clone(&self.recent_probe.borrow().done);
        let queued_gen = self.recent_probe.borrow_mut().enqueue(missing, None);
        if let Some(gen_id) = queued_gen {
            wait_for_probe_gen(&done, gen_id);
            self.poll_recent_probe_results();
        }
        let cache_ref = self.recent_exists_cache.borrow();
        build_mru_entries_from_map(list, &cache_ref, cap, false)
    }

    /// Borrows cached recent entries for slot `slot_idx` (`0..5`) without touching disk or
    /// allocating on steady frames.
    pub(crate) fn with_recent_kind<R>(
        &self,
        slot_idx: usize,
        f: impl FnOnce(&[RecentMenuEntry]) -> R,
    ) -> R {
        self.poll_recent_probe_results();
        let list = match slot_idx {
            0 => &self.recent_files,
            1 => &self.recent_videos,
            2 => &self.recent_timecodes,
            3 => &self.recent_keyframes,
            _ => &self.recent_audios,
        };
        self.with_cached_recent_entries(slot_idx, list, f)
    }

    /// Borrows cached recent entries for slot `slot_idx` (`0..5`) without blocking or hitting disk
    /// on the UI thread, allocating zero bytes on steady frames (`#185`).
    pub(crate) fn with_cached_recent_entries<R>(
        &self,
        slot_idx: usize,
        list: &[PathBuf],
        f: impl FnOnce(&[RecentMenuEntry]) -> R,
    ) -> R {
        let limit = self.effective_limit();
        let sig = mru_list_sig(list, limit);
        let mut slots = self.recent_entries_cache.borrow_mut();
        let slot = &mut slots[slot_idx.min(4)];
        if !matches!(slot, Some((s, _)) if *s == sig) {
            let cache_ref = self.recent_exists_cache.borrow();
            let built = build_mru_entries_from_map(list, &cache_ref, limit, true);
            *slot = Some((sig, built));
        }
        let entries = slot.as_ref().map_or(&[][..], |(_, v)| v.as_slice());
        f(entries)
    }

    /// Records `path` as the most recently opened subtitle file (deduplicated, newest first,
    /// capped at `self.max_recent_files`).
    pub fn record_recent(&mut self, path: PathBuf) {
        self.invalidate_recent_exists_cache();
        let limit = self.effective_limit();
        record_mru_path(&mut self.recent_files, path, limit);
    }

    /// Removes `path` from the subtitle Recent list (e.g. when a missing file is clicked).
    pub fn remove_recent(&mut self, path: &Path) {
        self.invalidate_recent_exists_cache();
        remove_mru_path(&mut self.recent_files, path);
    }

    /// Builds up to `self.max_recent_files` Recent subtitle submenu entries.
    #[must_use]
    pub fn build_recent_entries(&self) -> Vec<RecentMenuEntry> {
        self.build_mru_entries_via_worker(&self.recent_files)
    }

    /// Records `path` in `Video -> Recent >` (ignoring synthetic `?dummy:` URIs).
    pub fn record_recent_video(&mut self, path: PathBuf) {
        if path.to_string_lossy().starts_with("?dummy:") {
            return;
        }
        self.invalidate_recent_exists_cache();
        let limit = self.effective_limit();
        record_mru_path(&mut self.recent_videos, path, limit);
    }

    /// Removes `path` from `Video -> Recent >`.
    pub fn remove_recent_video(&mut self, path: &Path) {
        self.invalidate_recent_exists_cache();
        remove_mru_path(&mut self.recent_videos, path);
    }

    /// Builds up to `self.max_recent_files` Recent video entries.
    #[must_use]
    pub fn build_recent_video_entries(&self) -> Vec<RecentMenuEntry> {
        self.build_mru_entries_via_worker(&self.recent_videos)
    }

    /// Records `path` in `Video -> Timecodes -> Recent >`.
    pub fn record_recent_timecodes(&mut self, path: PathBuf) {
        self.invalidate_recent_exists_cache();
        let limit = self.effective_limit();
        record_mru_path(&mut self.recent_timecodes, path, limit);
    }

    /// Removes `path` from `Video -> Timecodes -> Recent >`.
    pub fn remove_recent_timecodes(&mut self, path: &Path) {
        self.invalidate_recent_exists_cache();
        remove_mru_path(&mut self.recent_timecodes, path);
    }

    /// Builds up to `self.max_recent_files` Recent timecode entries.
    #[must_use]
    pub fn build_recent_timecodes_entries(&self) -> Vec<RecentMenuEntry> {
        self.build_mru_entries_via_worker(&self.recent_timecodes)
    }

    /// Records `path` in `Video -> Keyframes -> Recent >`.
    pub fn record_recent_keyframes(&mut self, path: PathBuf) {
        self.invalidate_recent_exists_cache();
        let limit = self.effective_limit();
        record_mru_path(&mut self.recent_keyframes, path, limit);
    }

    /// Removes `path` from `Video -> Keyframes -> Recent >`.
    pub fn remove_recent_keyframes(&mut self, path: &Path) {
        self.invalidate_recent_exists_cache();
        remove_mru_path(&mut self.recent_keyframes, path);
    }

    /// Builds up to `self.max_recent_files` Recent keyframe entries.
    #[must_use]
    pub fn build_recent_keyframes_entries(&self) -> Vec<RecentMenuEntry> {
        self.build_mru_entries_via_worker(&self.recent_keyframes)
    }

    /// Records `path` in `Audio -> Recent >`.
    pub fn record_recent_audio(&mut self, path: PathBuf) {
        self.invalidate_recent_exists_cache();
        let limit = self.effective_limit();
        record_mru_path(&mut self.recent_audios, path, limit);
    }

    /// Removes `path` from `Audio -> Recent >`.
    pub fn remove_recent_audio(&mut self, path: &Path) {
        self.invalidate_recent_exists_cache();
        remove_mru_path(&mut self.recent_audios, path);
    }

    /// Builds up to `self.max_recent_files` Recent audio entries.
    #[must_use]
    pub fn build_recent_audio_entries(&self) -> Vec<RecentMenuEntry> {
        self.build_mru_entries_via_worker(&self.recent_audios)
    }

    /// Lazily ensures the unified File/Edit/Subtitle Cyber-HUD icon atlas is uploaded for the
    /// active theme & DPI (`0` allocations when all menus are closed).
    pub(crate) fn ensure_menu_icon_atlas(
        &mut self,
        ui: &Ui,
        theme_rev: u64,
        pal: &Palette,
    ) -> TextureId {
        self.menu_icon_atlas.ensure(ui, theme_rev, pal)
    }

    /// Returns the `LINEAR`-safe half-texel-inset unified menu atlas UV rect for `icon`.
    #[inline]
    #[must_use]
    pub(crate) fn menu_icon_uv(icon: MenuIcon, ppp: f32) -> Rect {
        let (_inner_px, cell_px) = menu_icon_dims_for_ppp(ppp);
        icon.uv_inset(cell_px)
    }
}

impl AppShell {
    /// Returns `true` when a video is currently attached to the shell.
    #[must_use]
    pub const fn has_loaded_video(&self) -> bool {
        self.loaded_video_frames > 0
    }

    /// Returns `true` when audio is currently attached to the shell.
    #[must_use]
    pub const fn has_loaded_audio(&self) -> bool {
        self.loaded_audio_duration_ms > 0
    }

    /// Returns `true` when `File -> Save Subtitles` should be enabled.
    ///
    /// Greyed out for an Untitled document with no edits and for a saved document with no changes;
    /// enabled as soon as either the main document or the editable second subtitle has changes.
    #[must_use]
    pub fn can_save_subtitles(&self) -> bool {
        self.doc.is_dirty() || self.file_menu.second_sub_dirty || self.has_unsaved_draft()
    }

    /// Returns `true` when `File -> Open Subtitles from Video` should be enabled.
    ///
    /// Enabled ONLY when a video is loaded AND it contains at least one subtitle stream.
    #[must_use]
    pub const fn can_open_subtitles_from_video(&self) -> bool {
        self.loaded_video_frames > 0 && self.file_menu.video_has_subtitles
    }

    /// Records `path` into the 10-entry MRU Recent subtitle menu (newest first).
    pub fn record_recent_file(&mut self, path: PathBuf) {
        self.file_menu.record_recent(path);
    }

    /// Records `path` into `Video -> Recent >` (ignoring synthetic `?dummy:` URIs).
    pub fn record_recent_video(&mut self, path: PathBuf) {
        self.file_menu.record_recent_video(path);
    }

    /// Records `path` into `Video -> Timecodes -> Recent >`.
    pub fn record_recent_timecodes(&mut self, path: PathBuf) {
        self.file_menu.record_recent_timecodes(path);
    }

    /// Records `path` into `Video -> Keyframes -> Recent >`.
    pub fn record_recent_keyframes(&mut self, path: PathBuf) {
        self.file_menu.record_recent_keyframes(path);
    }

    /// Records `path` into `Audio -> Recent >`.
    pub fn record_recent_audio(&mut self, path: PathBuf) {
        self.file_menu.record_recent_audio(path);
    }

    /// Loads all Aegisub 3.5.1 Script Properties fields (all 8 Script metadata fields, `PlayRes`,
    /// `LayoutRes`, YCbCr Matrix, Wrap Style, `ScaledBorderAndShadow`, and loaded video info) and
    /// opens the Properties dialog.
    pub(crate) fn open_properties_dialog(&mut self) {
        self.dialogs
            .properties_extra
            .load_from_script(&mut self.dialogs.models.properties, self.doc.script());
        let video_loaded = self.has_loaded_video();
        self.dialogs.properties_extra.video_loaded = video_loaded;
        if video_loaded {
            let (vw, vh) = self.upright_video_details_dimensions();
            self.dialogs.properties_extra.video_width = vw;
            self.dialogs.properties_extra.video_height = vh;
            self.video_details
                .ass_matrix_target()
                .clone_into(&mut self.dialogs.properties_extra.video_ycbcr_matrix);
            // Keep allocation reuse across dialog opens.
        } else {
            self.dialogs.properties_extra.video_width = 0;
            self.dialogs.properties_extra.video_height = 0;
            self.dialogs.properties_extra.video_ycbcr_matrix.clear();
        }
        self.dialogs.open = Some(ActiveDialog::Properties);
    }

    /// Synchronizes Untitled / script-folder state and opens the Fonts Collector dialog.
    pub(crate) fn open_fonts_collector_dialog(&mut self) {
        self.fonts_check.prepare_new_run();
        let is_untitled = self.doc.path().is_none();
        self.fonts_check.is_untitled = is_untitled;
        self.fonts_check.script_folder = self
            .doc
            .path()
            .and_then(|p| p.parent())
            .map(|d| d.to_string_lossy().into_owned());
        self.dialogs.open = Some(ActiveDialog::FontsCheck);
    }

    fn queue_or_prompt_unsaved(
        &mut self,
        any_dirty: bool,
        action: UnsavedPendingAction,
        clean_cmd: &str,
        dedup: bool,
    ) {
        if any_dirty {
            self.file_menu.pending_unsaved_action = Some(action);
            self.dialogs.open = Some(ActiveDialog::UnsavedChangesPrompt);
        } else if dedup {
            self.push_pending_command_dedup(clean_cmd);
        } else {
            self.pending_commands.push(clean_cmd.to_owned());
        }
    }

    /// Handles File menu commands that manage shell-side prompts or dialogs, returning `true` if
    /// handled.
    pub(crate) fn try_handle_file_menu_command(&mut self, cmd_id: &str) -> bool {
        let any_dirty =
            self.doc.is_dirty() || self.file_menu.second_sub_dirty || self.has_unsaved_draft();
        match cmd_id {
            "subtitle/new" | "file/new" => {
                self.queue_or_prompt_unsaved(
                    any_dirty,
                    UnsavedPendingAction::NewSubtitles,
                    "subtitle/new",
                    false,
                );
                true
            }
            "subtitle/open" | "file/open" => {
                self.queue_or_prompt_unsaved(
                    any_dirty,
                    UnsavedPendingAction::OpenSubtitles,
                    "subtitle/open",
                    true,
                );
                true
            }
            "subtitle/open/charset" => {
                self.queue_or_prompt_unsaved(
                    any_dirty,
                    UnsavedPendingAction::OpenCharset,
                    "subtitle/open/charset",
                    true,
                );
                true
            }
            "subtitle/open/autosave" => {
                if any_dirty {
                    self.file_menu.pending_unsaved_action =
                        Some(UnsavedPendingAction::OpenAutosaved);
                    self.dialogs.open = Some(ActiveDialog::UnsavedChangesPrompt);
                } else {
                    if let Some(dir) = self.file_menu.autosave_dir.clone() {
                        self.file_menu
                            .open_autosave
                            .open_for_dirs(dir, Some(recovery::fallback_recovery_dir()));
                    }
                    self.dialogs.open = Some(ActiveDialog::OpenAutosave);
                }
                true
            }
            "subtitle/open/video" => {
                // The host scans first; the actual import result determines what it replaces.
                self.push_pending_command_dedup("subtitle/open/video");
                true
            }
            "subtitle/open/recent" => {
                let path = if any_dirty {
                    self.file_menu
                        .pending_recent_open
                        .take()
                        .unwrap_or_default()
                } else {
                    PathBuf::new()
                };
                self.queue_or_prompt_unsaved(
                    any_dirty,
                    UnsavedPendingAction::OpenRecent(path),
                    "subtitle/open/recent",
                    false,
                );
                true
            }
            "app/exit" => {
                let main_dirty = self.doc.is_dirty() || self.has_unsaved_draft();
                let sec_dirty = self.file_menu.second_sub_dirty;
                let auto_saved_main =
                    self.settings.general.save_on_close && self.doc.path().is_some();
                let auto_saved_second =
                    self.settings.general.save_on_close && self.file_menu.second_sub_has_path;
                let must_prompt =
                    (main_dirty && !auto_saved_main) || (sec_dirty && !auto_saved_second);
                self.queue_or_prompt_unsaved(
                    must_prompt,
                    UnsavedPendingAction::Exit,
                    "app/exit",
                    false,
                );
                true
            }
            "edit/revert" => {
                let main_dirty =
                    (self.doc.is_dirty() || self.has_unsaved_draft()) && self.doc.path().is_some();
                self.queue_or_prompt_unsaved(
                    main_dirty,
                    UnsavedPendingAction::Revert,
                    "edit/revert_confirmed",
                    false,
                );
                true
            }
            "app/new_window" => {
                self.pending_commands.push(cmd_id.to_owned());
                true
            }
            _ => false,
        }
    }

    /// Renders `ActiveDialog::UnsavedChangesPrompt` with the dirty main and/or second subtitle name.
    pub(crate) fn show_unsaved_prompt_in_shell(&mut self, ui: &mut Ui) -> Option<DialogAction> {
        let (main_dirty, sec_dirty) = match self.file_menu.pending_unsaved_action.as_ref() {
            Some(UnsavedPendingAction::ApplyMkvReplacement { main, second }) => (*main, *second),
            Some(UnsavedPendingAction::Revert) => {
                (self.doc.is_dirty() || self.has_unsaved_draft(), false)
            }
            _ => (
                self.doc.is_dirty() || self.has_unsaved_draft(),
                self.file_menu.second_sub_dirty,
            ),
        };
        let main_label = self
            .doc
            .path()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or(&self.script_name);
        let sec_fallback = self
            .catalog
            .get("second-sub-untitled")
            .unwrap_or("Second Subtitles");
        let sec_label = self
            .file_menu
            .second_sub_dirty_label
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(sec_fallback);
        let mut combined = String::new();
        let file_label = if !main_dirty && sec_dirty {
            sec_label
        } else if main_dirty && sec_dirty {
            if !self.catalog.format_into(
                "dlg-unsaved-both-names",
                &[("main", main_label), ("second", sec_label)],
                &mut combined,
            ) {
                combined = format!("{main_label} & {sec_label}");
            }
            &combined
        } else {
            main_label
        };
        let msg = self
            .catalog
            .get("dlg-unsaved-body")
            .unwrap_or("Do you want to save changes to \"{ $file }\" before continuing?")
            .replace("{ $file }", file_label);
        ui.label(msg);
        ui.add_space(8.0);
        let save_lbl = self.catalog.get("btn-save").unwrap_or("Save");
        let dont_save_lbl = self.catalog.get("btn-dont-save").unwrap_or("Don't Save");
        let cancel_lbl = self.catalog.get("btn-cancel").unwrap_or("Cancel");
        let [save_c, dont_save_c, cancel_c] = ui_theme::dialog_footer_buttons(
            ui,
            [
                (save_lbl, true, true),
                (dont_save_lbl, true, false),
                (cancel_lbl, true, false),
            ],
        );
        if save_c {
            Some(DialogAction::UnsavedSave)
        } else if dont_save_c {
            Some(DialogAction::UnsavedDontSave)
        } else if cancel_c {
            Some(DialogAction::UnsavedCancel)
        } else if ui.is_enabled() {
            let allow_enter =
                ui.ctx().memory(|m| m.focused().is_none()) || ui.ctx().egui_wants_keyboard_input();
            if allow_enter
                && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter))
            {
                Some(DialogAction::UnsavedSave)
            } else if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
                Some(DialogAction::UnsavedCancel)
            } else {
                None
            }
        } else {
            None
        }
    }

    /// Renders `ActiveDialog::OpenAutosave` and processes its action.
    pub(crate) fn show_open_autosave_in_shell(&mut self, ui: &mut Ui) -> OpenAutosaveAction {
        show_open_autosave_dialog(ui, &mut self.file_menu.open_autosave, &self.catalog)
    }

    /// Handles the outcome of `ActiveDialog::OpenAutosave`.
    pub(crate) fn handle_open_autosave_action(&mut self, act: OpenAutosaveAction) {
        match act {
            OpenAutosaveAction::None => {}
            OpenAutosaveAction::Open(path) => {
                self.file_menu.pending_autosave_open = Some(path);
                self.pending_commands
                    .push("file/open_autosave_selected".to_owned());
                self.dialogs.open = None;
            }
            OpenAutosaveAction::Cancel => {
                self.dialogs.open = None;
            }
        }
    }

    /// Handles the outcome of `ActiveDialog::Export`.
    pub(crate) fn handle_export_dialog_action(&mut self, act: ExportDialogAction) {
        match act {
            ExportDialogAction::None => {}
            ExportDialogAction::Exported {
                path_display,
                lines,
            } => {
                let lines_str = lines.to_string();
                let fallback = format!("Exported {lines} line(s) to {path_display}");
                self.set_status_localized(
                    "status-exported-lines",
                    &[("lines", &lines_str), ("path", &path_display)],
                    &fallback,
                );
                self.dialogs.open = None;
            }
            ExportDialogAction::RequestSavePath => {
                self.flush_editbox_before_dialog();
                if !self.commit_dirty_karaoke_before_dialog() {
                    self.dialogs.open = None;
                    return;
                }
                if !self.export_dialog.headless_no_rfd
                    && let Some(hook) = ui_dialogs_extra::native_file_dialog_hook()
                {
                    let filters = ui_dialogs_extra::localized_export_file_filters(&self.catalog);
                    let tc = self.loaded_timecodes.as_ref().or_else(|| {
                        self.playback
                            .as_ref()
                            .map(playback::PlaybackController::timecodes)
                    });
                    let mut runners = ui_dialogs_extra::ExportFilterRunners::default();
                    let next_act = ui_dialogs_extra::pick_export_path(
                        hook.as_ref(),
                        &mut self.export_dialog,
                        self.doc.script(),
                        tc,
                        &self.catalog,
                        &mut runners,
                        &filters,
                    );
                    self.handle_export_dialog_action(next_act);
                }
            }
            ExportDialogAction::Help => {
                self.dialogs.open_help = Some(HelpTopic::Export);
            }
            ExportDialogAction::Close => self.dialogs.open = None,
        }
    }

    /// Renders any active [`FileModal`] (Error loading file, `MicroDVD` FPS, Text Import Options,
    /// or non-ASS Save As notice) as a centered modal window.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn show_file_modal_in_shell(&mut self, ui: &mut Ui, pal: &Palette) {
        let Some(modal) = self.file_menu.modal.clone() else {
            return;
        };
        let title = match &modal {
            FileModal::ErrorLoading { title, .. } => title.clone(),
            FileModal::MicroDvdFps { .. } => self
                .catalog
                .get("dlg-microdvd-fps-title")
                .unwrap_or("Choose MicroDVD Framerate")
                .to_owned(),
            FileModal::TxtImportOptions { .. } => self
                .catalog
                .get("dlg-txt-import-title")
                .unwrap_or("Text Import Options")
                .to_owned(),
            FileModal::SecondVttSave { .. } => self
                .catalog
                .get("dlg-second-vtt-title")
                .unwrap_or("Save second subtitle as WebVTT?")
                .to_owned(),
            FileModal::NonAssSaveNotice(_) => self
                .catalog
                .get("dlg-non-ass-save-title")
                .unwrap_or("Save as non-ASS format")
                .to_owned(),
        };
        let close_label = self
            .catalog
            .get("dlg-close-window")
            .unwrap_or("Close window")
            .to_owned();
        let ok_lbl = self.catalog.get("btn-ok").unwrap_or("OK").to_owned();
        let cancel_lbl = self
            .catalog
            .get("btn-cancel")
            .unwrap_or("Cancel")
            .to_owned();
        let save_lbl = self.catalog.get("btn-save").unwrap_or("Save").to_owned();
        let fps_prompt = self
            .catalog
            .get("dlg-microdvd-fps-prompt")
            .unwrap_or("Please choose the appropriate FPS for the subtitles:")
            .to_owned();
        let fps_from_video = if let Some((num, den)) = self.file_menu.microdvd_video_rate {
            let label = self
                .catalog
                .get("dlg-microdvd-fps-from-cfr")
                .unwrap_or("From video (CFR)");
            format!("{label} {num}/{den}")
        } else {
            self.catalog
                .get("dlg-microdvd-fps-no-cfr")
                .unwrap_or("From video (CFR unavailable)")
                .to_owned()
        };
        let txt_actor_lbl = self
            .catalog
            .get("dlg-txt-import-actor-sep")
            .unwrap_or("Actor separator:")
            .to_owned();
        let txt_comment_lbl = self
            .catalog
            .get("dlg-txt-import-comment-starter")
            .unwrap_or("Comment starter:")
            .to_owned();
        let txt_blank_lbl = self
            .catalog
            .get("dlg-txt-import-include-blank")
            .unwrap_or("Include blank lines")
            .to_owned();
        let non_ass_msg = self
            .catalog
            .get("dlg-non-ass-save-message")
            .unwrap_or("Saving to this format may lose ASS styling, formatting, and script metadata. Your active document will stay as ASS in memory.")
            .to_owned();
        let non_ass_dont_show = self
            .catalog
            .get("dlg-non-ass-save-dont-show")
            .unwrap_or("Do not show this notice again")
            .to_owned();

        let def_size = match &modal {
            FileModal::ErrorLoading { .. } => Vec2::new(420.0, 155.0),
            FileModal::MicroDvdFps { .. } => Vec2::new(340.0, 320.0),
            FileModal::TxtImportOptions { .. } => Vec2::new(370.0, 210.0),
            FileModal::SecondVttSave { .. } => Vec2::new(520.0, 245.0),
            FileModal::NonAssSaveNotice(_) => Vec2::new(450.0, 195.0),
        };
        let mut close_modal = false;
        let cur_pass = ui.ctx().cumulative_pass_nr();
        let focus_id = ui.make_persistent_id("hlouis_file_modal_last_pass");
        let prev_pass = ui.ctx().data(|d| d.get_temp::<u64>(focus_id)).unwrap_or(0);
        let just_opened = cur_pass.saturating_sub(prev_pass) > 1;
        ui.ctx().data_mut(|d| d.insert_temp(focus_id, cur_pass));

        let (_, closed_x) = ui_theme::show_modal_dialog_window(
            ui.ctx(),
            ui.make_persistent_id("hlouis_file_modal_win"),
            &title,
            &close_label,
            def_size,
            false,
            pal,
            |ui| match &modal {
                FileModal::ErrorLoading { message, .. } => {
                    ui.label(message);
                    let ok_clicked =
                        ui_theme::dialog_footer_buttons(ui, [(&ok_lbl, true, true)])[0];
                    let key_close = ui.is_enabled() && {
                        let allow_enter = ui.ctx().memory(|m| m.focused().is_none())
                            || ui.ctx().egui_wants_keyboard_input();
                        (allow_enter
                            && ui.input_mut(|i| {
                                i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                            }))
                            || ui.input_mut(|i| {
                                i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)
                            })
                    };
                    if ok_clicked || key_close {
                        close_modal = true;
                    }
                }
                FileModal::MicroDvdFps {
                    path,
                    encoding,
                    is_save,
                    is_second,
                } => {
                    ui.label(&fps_prompt);
                    ui.add_space(4.0);
                    let count = AEGISUB_FPS_CHOICES.len();
                    let min_idx = usize::from(self.file_menu.microdvd_video_rate.is_none());
                    let cur = self
                        .file_menu
                        .microdvd_fps_index
                        .min(count.saturating_sub(1));
                    let mut next = cur;
                    let mut moved_by_key = false;
                    if ui.is_enabled() {
                        if ui.input_mut(|i| {
                            i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown)
                        }) {
                            next = (cur + 1).min(count - 1);
                            moved_by_key = true;
                        } else if ui
                            .input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp))
                        {
                            next = cur.saturating_sub(1).max(min_idx);
                            moved_by_key = true;
                        } else if ui
                            .input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Home))
                        {
                            next = min_idx;
                            moved_by_key = true;
                        } else if ui
                            .input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::End))
                        {
                            next = count - 1;
                            moved_by_key = true;
                        }
                    }
                    self.file_menu.microdvd_fps_index = next;

                    let mut confirm = false;
                    let mut list_row_focused = false;
                    ui_theme::sunken_list_frame(ui).show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt("microdvd_fps_list")
                            .min_scrolled_height(175.0)
                            .max_height(190.0)
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                for (idx, choice) in AEGISUB_FPS_CHOICES.iter().enumerate() {
                                    let lbl = if idx == 0 {
                                        fps_from_video.as_str()
                                    } else {
                                        choice.0
                                    };
                                    let enabled = idx >= min_idx;
                                    let selected =
                                        enabled && self.file_menu.microdvd_fps_index == idx;
                                    let resp = ui
                                        .add_enabled_ui(enabled, |ui| {
                                            ui.selectable_label(selected, lbl)
                                        })
                                        .inner;
                                    if just_opened && selected {
                                        resp.request_focus();
                                    }
                                    if resp.has_focus() {
                                        list_row_focused = true;
                                    }
                                    if moved_by_key && selected {
                                        resp.scroll_to_me(Some(egui::Align::Center));
                                    }
                                    if enabled && resp.clicked() {
                                        self.file_menu.microdvd_fps_index = idx;
                                    }
                                    if enabled && resp.double_clicked() {
                                        self.file_menu.microdvd_fps_index = idx;
                                        confirm = true;
                                    }
                                }
                            });
                    });
                    // Losing the video must not silently select the next preset (15 fps).
                    let can_confirm = self.file_menu.microdvd_fps_index >= min_idx;
                    let [ok_clicked, cancel_clicked] = ui_theme::dialog_footer_buttons(
                        ui,
                        [(&ok_lbl, can_confirm, true), (&cancel_lbl, true, false)],
                    );
                    let mut cancel = false;
                    if !ok_clicked && !cancel_clicked && ui.is_enabled() {
                        let allow_enter = list_row_focused
                            || ui.ctx().memory(|m| m.focused().is_none())
                            || ui.ctx().egui_wants_keyboard_input();
                        if allow_enter
                            && ui.input_mut(|i| {
                                i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                            })
                        {
                            confirm = true;
                        } else if ui
                            .input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
                        {
                            cancel = true;
                        }
                    }
                    if can_confirm && (ok_clicked || confirm) {
                        let fps = AEGISUB_FPS_CHOICES
                            .get(self.file_menu.microdvd_fps_index)
                            .and_then(|c| c.1);
                        self.file_menu.confirmed_microdvd =
                            Some((path.clone(), encoding.clone(), fps, *is_save, *is_second));
                        self.pending_commands
                            .push("file/microdvd_fps_confirmed".to_owned());
                        close_modal = true;
                    } else if cancel_clicked || cancel {
                        close_modal = true;
                    }
                }
                FileModal::TxtImportOptions { path, encoding } => {
                    egui::Grid::new("txt_import_grid")
                        .num_columns(2)
                        .spacing([8.0, 6.0])
                        .show(ui, |ui| {
                            ui.label(&txt_actor_lbl);
                            let r =
                                ui.text_edit_singleline(&mut self.file_menu.txt_actor_separator);
                            if just_opened {
                                r.request_focus();
                            }
                            ui.end_row();
                            ui.label(&txt_comment_lbl);
                            ui.text_edit_singleline(&mut self.file_menu.txt_comment_starter);
                            ui.end_row();
                        });
                    ui.add_space(4.0);
                    ui.checkbox(&mut self.file_menu.txt_include_blank_lines, &txt_blank_lbl);
                    let [ok_clicked, cancel_clicked] = ui_theme::dialog_footer_buttons(
                        ui,
                        [(&ok_lbl, true, true), (&cancel_lbl, true, false)],
                    );
                    let (mut key_confirm, mut key_cancel) = (false, false);
                    if !ok_clicked && !cancel_clicked && ui.is_enabled() {
                        let allow_enter = ui.ctx().memory(|m| m.focused().is_none())
                            || ui.ctx().egui_wants_keyboard_input();
                        if allow_enter
                            && ui.input_mut(|i| {
                                i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                            })
                        {
                            key_confirm = true;
                        } else if ui
                            .input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
                        {
                            key_cancel = true;
                        }
                    }
                    if ok_clicked || key_confirm {
                        self.file_menu.confirmed_txt_import = Some((
                            path.clone(),
                            encoding.clone(),
                            self.file_menu.txt_actor_separator.clone(),
                            self.file_menu.txt_comment_starter.clone(),
                            self.file_menu.txt_include_blank_lines,
                        ));
                        self.pending_commands
                            .push("file/txt_import_confirmed".to_owned());
                        close_modal = true;
                    } else if cancel_clicked || key_cancel {
                        close_modal = true;
                    }
                }
                FileModal::SecondVttSave { dest, doc_id } => {
                    let text = |key| self.catalog.get(key).unwrap_or(key);
                    let name = dest
                        .file_name()
                        .unwrap_or(dest.as_os_str())
                        .to_string_lossy();
                    ui.add(
                        egui::Label::new(egui::RichText::new(name.as_ref()).strong()).truncate(),
                    )
                    .on_hover_text(dest.display().to_string());
                    ui.label(text("dlg-second-vtt-loss"));
                    let cancel_key = ui.is_enabled()
                        && ui
                            .input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
                    let [save_ass, write_vtt, cancel] = ui_theme::dialog_footer_buttons(
                        ui,
                        [
                            (text("dlg-second-vtt-save-ass"), true, true),
                            (text("dlg-second-vtt-write"), true, false),
                            (&cancel_lbl, true, false),
                        ],
                    );
                    if cancel || cancel_key {
                        close_modal = true;
                    } else if save_ass || write_vtt {
                        // No Enter-to-overwrite and no generic "don't ask again" here.
                        let choice = if save_ass {
                            SecondVttChoice::SaveAsAss
                        } else {
                            SecondVttChoice::WriteVtt
                        };
                        self.file_menu.confirmed_second_vtt = Some((*doc_id, dest.clone(), choice));
                        self.pending_commands
                            .push("file/non_ass_save_confirmed".to_owned());
                        close_modal = true;
                    }
                }
                FileModal::NonAssSaveNotice(request) => {
                    ui.label(&non_ass_msg);
                    ui.add_space(6.0);
                    let mut dont_show_again = request.dont_show_again;
                    if ui
                        .checkbox(&mut dont_show_again, &non_ass_dont_show)
                        .changed()
                        && let Some(FileModal::NonAssSaveNotice(active)) = &mut self.file_menu.modal
                    {
                        active.dont_show_again = dont_show_again;
                    }
                    let [save_clicked, cancel_clicked] = ui_theme::dialog_footer_buttons(
                        ui,
                        [(&save_lbl, true, true), (&cancel_lbl, true, false)],
                    );
                    let (mut key_save, mut key_cancel) = (false, false);
                    if !save_clicked && !cancel_clicked && ui.is_enabled() {
                        let allow_enter = ui.ctx().memory(|m| m.focused().is_none())
                            || ui.ctx().egui_wants_keyboard_input();
                        if allow_enter
                            && ui.input_mut(|i| {
                                i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                            })
                        {
                            key_save = true;
                        } else if ui
                            .input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
                        {
                            key_cancel = true;
                        }
                    }
                    if save_clicked || key_save {
                        self.file_menu.confirmed_non_ass_save = Some(NonAssSaveRequest {
                            dont_show_again,
                            ..request.clone()
                        });
                        self.pending_commands
                            .push("file/non_ass_save_confirmed".to_owned());
                        close_modal = true;
                    } else if cancel_clicked || key_cancel {
                        close_modal = true;
                    }
                }
            },
        );

        if (closed_x || close_modal) && !self.external_modal_open {
            self.file_menu.modal = None;
        }
    }
}
