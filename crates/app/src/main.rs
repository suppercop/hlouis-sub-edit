#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! `hlouis-sub-edit`: the real subtitle editor. Opens a video and an `.ass` file (menus, drag
//! and drop or `hlouis-sub-edit.exe video.mkv subs.ass`) and edits them with libass-rendered
//! subtitles on the video, audio playback in sync (with pitch-preserving variable speed and
//! 10-band graphic EQ), waveform/spectrum, grid and edit box.

#[cfg(test)]
mod crash_recovery_tests;
mod win32_window;

use app_core::{EditorApp, ui_shell};
use app_native::{InstantClock, NativeAudioControl, native_editor_with_gpu_control_and_error_flag};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing_subscriber::layer::SubscriberExt as _;

const MAIN_WINDOW_LOGO_64_RGBA: &[u8] = include_bytes!("../../../assets/icons/hlouis-logo-64.rgba");

#[cfg(windows)]
const CAPTION_LOGO_32_RGBA: &[u8] = include_bytes!("../../../assets/icons/hlouis-logo-32.rgba");

fn settings_file_path() -> Option<PathBuf> {
    let base = user_dirs::var_dir("APPDATA")
        .or_else(|| user_dirs::var_dir("LOCALAPPDATA"))
        .or_else(|| user_dirs::var_dir("USERPROFILE"))
        .or_else(|| user_dirs::var_dir("HOME"))?;
    Some(base.join("hlouis-sub-edit").join("editor-settings.json"))
}

fn detect_system_is_dark() -> bool {
    !matches!(dark_light::detect(), Ok(dark_light::Mode::Light))
}

struct PreloadedSettings {
    path: PathBuf,
    loaded: Option<settings::AppSettings>,
    first_run: bool,
    error: Option<String>,
}

fn preload_startup_settings(path: PathBuf) -> PreloadedSettings {
    match std::fs::read_to_string(&path) {
        Ok(raw) => match settings::AppSettings::load_json(&raw) {
            Ok(loaded) => PreloadedSettings {
                path,
                loaded: Some(loaded),
                first_run: false,
                error: None,
            },
            Err(e) => PreloadedSettings {
                path,
                loaded: None,
                first_run: false,
                error: Some(e.to_string()),
            },
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => PreloadedSettings {
            path,
            loaded: None,
            first_run: true,
            error: None,
        },
        Err(e) => PreloadedSettings {
            path,
            loaded: None,
            first_run: false,
            error: Some(e.to_string()),
        },
    }
}

fn apply_preloaded_startup_settings(app: &mut EditorApp, pre: PreloadedSettings) -> bool {
    if let Some(loaded) = pre.loaded {
        app.apply_preloaded_settings(&pre.path, loaded);
        false
    } else if pre.first_run {
        app.settings_path = Some(pre.path);
        app.apply_settings_to_shell();
        true
    } else {
        app.apply_settings_to_shell();
        if let Some(err) = pre.error {
            let mut msg = String::new();
            if !app.shell.catalog.format_into(
                "err-startup-settings-load",
                &[("error", err.as_str())],
                &mut msg,
            ) {
                msg = format!("Settings could not be loaded: {err}");
            }
            app.notify_error(msg);
        }
        false
    }
}

struct EditorShellConfig {
    files: Vec<PathBuf>,
    gpu: Option<egui_wgpu::RenderState>,
    gpu_error_flag: Option<Arc<AtomicBool>>,
    os_is_dark: bool,
    preloaded_settings: Option<PreloadedSettings>,
    normal_rect: win32_window::NormalWindowRect,
    initial_maximized: bool,
    ring_log: log_window::RingLogBuffer,
    initial_hwnd: isize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartupPhase {
    Pending,
    FirstFrameRendered,
    RecoveryChecked,
}

static LAST_PANIC_SUMMARY: OnceLock<Mutex<Option<String>>> = OnceLock::new();

fn last_panic_slot() -> &'static Mutex<Option<String>> {
    LAST_PANIC_SUMMARY.get_or_init(|| Mutex::new(None))
}

fn format_panic_payload(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic payload".to_owned()
    }
}

fn install_crash_panic_hook() {
    static HOOK_ONCE: OnceLock<()> = OnceLock::new();
    HOOK_ONCE.get_or_init(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let thread_name = std::thread::current()
                .name()
                .unwrap_or("unnamed")
                .to_owned();
            let loc = info
                .location()
                .map_or_else(|| "unknown location".to_owned(), ToString::to_string);
            let msg = format_panic_payload(info.payload());
            let summary = format!("[{thread_name}] {loc}: {msg}");
            if let Ok(mut guard) = last_panic_slot().try_lock() {
                *guard = Some(summary.clone());
            }
            tracing::error!(target: "panic", "{summary}");
            prev(info);
        }));
    });
}

fn install_tracing_ring_layer(ring_log: &log_window::RingLogBuffer) {
    let subscriber =
        tracing_subscriber::registry().with(log_window::TracingRingLayer::new(ring_log.clone()));
    let _ = tracing::subscriber::set_global_default(subscriber);
}

/// Applied autosave settings `(enabled, interval s, keep, max age days)` the frame loop watches.
fn applied_autosave_key(app: &EditorApp) -> (bool, u64, usize, u32) {
    let auto = &app.shell.applied_settings().autosave;
    (
        auto.enabled,
        auto.interval_seconds,
        auto.keep_count,
        auto.max_age_days,
    )
}

#[derive(Debug)]
struct SnapshotAttemptFailure {
    path: PathBuf,
    source: recovery::RecoveryError,
}

#[derive(Debug)]
struct SnapshotFailure {
    second: bool,
    primary: SnapshotAttemptFailure,
    fallback: SnapshotAttemptFailure,
}

#[derive(Debug)]
enum CrashRecovery {
    NoEdits,
    Saved(Vec<PathBuf>),
    Failed {
        saved: Vec<PathBuf>,
        failures: Vec<SnapshotFailure>,
    },
}

#[cfg(windows)]
mod recovery_ffi {
    use std::io;
    use std::os::windows::ffi::OsStrExt as _;
    use std::path::Path;
    use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW};

    pub(super) fn publish_snapshot(staged: &Path, target: &Path) -> io::Result<()> {
        let parent = target.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let name = target.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        // Canonicalize first to give the Windows API extended-length paths where supported.
        let target = parent.canonicalize()?.join(name);
        let staged = staged.canonicalize()?;
        let from: Vec<u16> = staged.as_os_str().encode_wide().chain([0]).collect();
        let to: Vec<u16> = target.as_os_str().encode_wide().chain([0]).collect();
        if to[..to.len() - 1].contains(&0) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        // SAFETY: both vectors are live, NUL-terminated UTF-16. No replacement or copy
        // flags: publish on the same volume, failing if the destination already exists.
        if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_WRITE_THROUGH) } == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

fn write_recovery_ass_file(path: &Path, content: &[u8]) -> Result<(), recovery::RecoveryError> {
    // The underlying writer replaces its destination. Give it a directory this attempt
    // exclusively created, never a previously saved file. Publish the durable result without
    // replacing the public filename, including if another writer won it while we were staging.
    let staging = path.with_extension("new");
    std::fs::create_dir(&staging)?;
    let staged = staging.join("draft.ass");
    let result = recovery::atomic_save_with_fsync(&staged, content, recovery::FaultMode::None)
        .and_then(|()| {
            #[cfg(windows)]
            let publish = recovery_ffi::publish_snapshot(&staged, path);
            #[cfg(not(windows))]
            let publish = std::fs::hard_link(&staged, path);
            publish.map_err(recovery::RecoveryError::Io)
        });

    // These are only this attempt's private staging paths; never remove the public snapshot.
    for (path, cleanup) in [
        (&staged, std::fs::remove_file(&staged)),
        (&staging, std::fs::remove_dir(&staging)),
    ] {
        if let Err(error) = cleanup
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(target: "panic", "Cannot clean recovery staging path {}: {error}", path.display());
        }
    }
    result
}

#[derive(Clone, Copy)]
struct RecoveryName<'a> {
    document_path: Option<&'a Path>,
    fallback_stem: &'a str,
    second: bool,
    unix_ms: u128,
}

impl RecoveryName<'_> {
    fn path_in(self, dir: &Path) -> PathBuf {
        dir.join(autosave::next_crash_recovery_filename(
            self.document_path,
            self.fallback_stem,
            self.second,
            self.unix_ms,
        ))
    }
}

fn try_write_snapshot(
    dir: &Path,
    name: RecoveryName<'_>,
    bytes: &[u8],
    write: &mut impl FnMut(&Path, &[u8]) -> Result<(), recovery::RecoveryError>,
) -> Result<PathBuf, SnapshotAttemptFailure> {
    let mut path = name.path_in(dir);
    std::fs::create_dir_all(dir).map_err(|error| SnapshotAttemptFailure {
        path: path.clone(),
        source: error.into(),
    })?;
    let mut retries = 7;
    loop {
        match write(&path, bytes) {
            Ok(()) => return Ok(path),
            Err(recovery::RecoveryError::Io(ref error))
                if error.kind() == std::io::ErrorKind::AlreadyExists && retries > 0 =>
            {
                // The reservation/publication rejected this name without touching the old bytes.
                // PID reuse or a clock rollback can collide with a persisted recovery filename.
                retries -= 1;
                path = name.path_in(dir);
            }
            Err(source) => return Err(SnapshotAttemptFailure { path, source }),
        }
    }
}

fn save_crash_recovery_files(app: &EditorApp) -> CrashRecovery {
    save_crash_recovery_files_with(
        app,
        &recovery::fallback_recovery_dir(),
        write_recovery_ass_file,
    )
}

fn save_crash_recovery_files_with(
    app: &EditorApp,
    fallback: &Path,
    mut write: impl FnMut(&Path, &[u8]) -> Result<(), recovery::RecoveryError>,
) -> CrashRecovery {
    let (main_snap, second_snap) = app.crash_recovery_snapshots();
    if main_snap.is_none() && second_snap.is_none() {
        return CrashRecovery::NoEdits;
    }

    let primary = &app.autosave_cfg.autosave_dir;
    let unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());

    let mut saved = Vec::new();
    let mut failures = Vec::new();
    for (second, snapshot) in [(false, main_snap), (true, second_snap)] {
        let Some(snapshot) = snapshot else { continue };
        let (document_path, fallback_stem) = if second {
            (
                app.second_sub.as_ref().and_then(|s| s.path.as_deref()),
                "second_sub",
            )
        } else {
            let stem = Path::new(&app.shell.script_name)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("untitled");
            (app.current_path.as_deref(), stem)
        };
        let name = RecoveryName {
            document_path,
            fallback_stem,
            second,
            unix_ms,
        };
        let serialized = ass_core::serialize_ass(&snapshot);
        let bytes = serialized.as_bytes();
        let primary_failure = match try_write_snapshot(primary, name, bytes, &mut write) {
            Ok(path) => {
                saved.push(path);
                continue;
            }
            Err(failure) => failure,
        };
        let label = if second { "Second" } else { "Main" };
        tracing::warn!(
            target: "panic",
            "Crash recovery primary write failed for {label} at {}: {}; trying {}",
            primary_failure.path.display(),
            primary_failure.source,
            fallback.display()
        );
        match try_write_snapshot(fallback, name, bytes, &mut write) {
            Ok(path) => saved.push(path),
            Err(fallback_failure) => {
                tracing::error!(
                    target: "panic",
                    "Crash recovery fallback write failed for {label} at {}: {}",
                    fallback_failure.path.display(),
                    fallback_failure.source
                );
                failures.push(SnapshotFailure {
                    second,
                    primary: primary_failure,
                    fallback: fallback_failure,
                });
            }
        }
    }
    if failures.is_empty() {
        CrashRecovery::Saved(saved)
    } else {
        CrashRecovery::Failed { saved, failures }
    }
}

fn format_crash_recovery_message(
    panic_summary: &str,
    report: &CrashRecovery,
    app: &EditorApp,
) -> (String, String) {
    let text = |key: &'static str| app.shell.catalog.get(key).unwrap_or(key);
    let title = text("crash-recovery-fatal").to_owned();
    let mut body = String::new();
    let saved = match report {
        CrashRecovery::NoEdits => {
            body.push_str(text("crash-recovery-no-edits"));
            body.push_str("\n\n");
            &[][..]
        }
        CrashRecovery::Saved(paths) => paths.as_slice(),
        CrashRecovery::Failed { saved, failures } => {
            body.push_str(text(if saved.is_empty() {
                "crash-recovery-failed"
            } else {
                "crash-recovery-partial"
            }));
            body.push('\n');
            for failure in failures {
                let label = text(if failure.second {
                    "second-panel-target-second"
                } else {
                    "second-panel-target-main"
                });
                for attempt in [&failure.primary, &failure.fallback] {
                    body.push_str("  ");
                    body.push_str(label);
                    body.push_str(": ");
                    body.push_str(&attempt.path.display().to_string());
                    body.push_str(" (");
                    body.push_str(&attempt.source.to_string());
                    body.push_str(")\n");
                }
            }
            body.push('\n');
            saved.as_slice()
        }
    };
    if !saved.is_empty() {
        body.push_str(text("crash-recovery-saved"));
        body.push('\n');
        for path in saved {
            body.push_str("  ");
            body.push_str(&path.display().to_string());
            body.push('\n');
        }
        body.push('\n');
    }
    if !panic_summary.is_empty() {
        body.push_str(text("crash-recovery-details"));
        body.push(' ');
        body.push_str(panic_summary);
    }
    (title, body)
}

fn hwnd_from_handle(handle: &impl HasWindowHandle) -> isize {
    match handle.window_handle() {
        Ok(wh) => match wh.as_raw() {
            RawWindowHandle::Win32(h) => h.hwnd.get(),
            _ => 0,
        },
        Err(_) => 0,
    }
}

struct AudioSyncCache {
    speed_bits: u64,
    volume_bits: u32,
    eq_enabled: bool,
    eq_bands: [f32; 10],
    spatial_mode: settings::SpatialSoundMode,
}

#[cfg(windows)]
struct CaptionTitleCache {
    text: String,
    fg: egui::Color32,
    accent: egui::Color32,
    font_bits: u32,
    epoch: u64,
    galley: std::sync::Arc<egui::Galley>,
}

fn physical_work_rect(work: win32_window::WorkArea) -> layout::Rect {
    layout::Rect {
        x: work.x,
        y: work.y,
        w: work.width,
        h: work.height,
    }
}

fn initial_viewport_metrics(
    normal: win32_window::NormalWindowRect,
    monitors: &[win32_window::WorkArea],
    primary: win32_window::WorkArea,
) -> (f32, [f32; 2], [f32; 2]) {
    let cx = normal.x + normal.width * 0.5;
    let cy = normal.y + normal.height * 0.5;
    let work = monitors
        .iter()
        .find(|m| cx >= m.x && cx < m.x + m.width && cy >= m.y && cy < m.y + m.height)
        .unwrap_or(&primary);
    let scale = work.scale.max(1.0);
    let min = [
        840.0_f32.min(work.width / scale),
        520.0_f32.min(work.height / scale),
    ];
    (
        scale,
        [
            (normal.width / scale).max(min[0]),
            (normal.height / scale).max(min[1]),
        ],
        min,
    )
}

fn clamp_detached_video_to_monitors(
    app: &mut EditorApp,
    monitors: &[win32_window::WorkArea],
    primary: win32_window::WorkArea,
) -> bool {
    let dv = app.shell.layout_state.detached_video;
    if !dv.detached {
        return false;
    }
    let list = if monitors.is_empty() {
        std::slice::from_ref(&primary)
    } else {
        monitors
    };
    let is_visible_on_any = list.iter().any(|&m| {
        let r = physical_work_rect(m);
        let cx = dv.x + dv.w * 0.5;
        let cy = dv.y + dv.h * 0.5;
        cx >= r.x
            && cx <= r.x + r.w
            && cy >= r.y
            && cy <= r.y + r.h
            && dv.y >= r.y - 12.0
            && dv.y <= r.y + r.h - 24.0
    });
    if is_visible_on_any {
        return false;
    }
    let primary_r = physical_work_rect(primary);
    app.shell.layout_state.clamp_detached_to_monitor(primary_r);
    let clamped = app.shell.layout_state.detached_video;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    {
        app.shell.settings.video.detached_video_x = clamped.x.round() as i32;
        app.shell.settings.video.detached_video_y = clamped.y.round() as i32;
        app.shell.settings.video.detached_video_w = clamped.w.round().max(240.0) as u32;
        app.shell.settings.video.detached_video_h = clamped.h.round().max(180.0) as u32;
    }
    clamped != dv
}

struct EditorShell {
    app: EditorApp,
    audio_ctrl: NativeAudioControl,
    clock: InstantClock,
    startup: Vec<PathBuf>,
    startup_phase: StartupPhase,
    last_titlebar_dark: Option<bool>,
    titlebar_sync_frames: u8,
    last_title: String,
    audio_sync: AudioSyncCache,
    last_autosave_prefs: (bool, u64, usize, u32),
    last_autosave_err: Option<String>,
    win32_hwnd: isize,
    initial_placement_applied: bool,
    crashed: bool,
    normal_rect: win32_window::NormalWindowRect,
    initial_maximized: bool,
    /// Last synced `(modal_open, close_allowed, is_dark)` caption state.
    last_modal_caption_state: Option<(bool, bool, bool)>,
    last_fast_play_control_hwnd: isize,
    last_fast_play_target: Option<win32_window::FastPlayTargetConfig>,
    pending_numpad_chords: Vec<u32>,
    detached_numpad_subclass: win32_window::DetachedNumpadSubclassTracker,
    last_global_hotkeys_enabled: Option<bool>,
    last_native_locale_vi: Option<bool>,
    last_mem_poll_ns: u64,
    title_scratch: String,
    #[cfg(windows)]
    caption_galley_epoch: ui_theme::GalleyEpoch,
    #[cfg(windows)]
    caption_title_cache: Option<CaptionTitleCache>,
    #[cfg(windows)]
    caption_logo_tex: Option<egui::TextureHandle>,
}

impl EditorShell {
    #[allow(clippy::too_many_lines)]
    fn new(cfg: EditorShellConfig) -> Self {
        let gpu_target_format = cfg.gpu.as_ref().map(|rs| rs.target_format);
        let (mut app, audio_ctrl, problems) = native_editor_with_gpu_control_and_error_flag(
            EditorApp::default_untitled_script(),
            cfg.gpu,
            cfg.gpu_error_flag,
        );
        app_native::install_native_file_dialog_hook();
        app.set_clipboard_reader(hlouis_sub_edit::ffi::read_clipboard_text);
        app.set_clipboard_image_writer(hlouis_sub_edit::ffi::write_clipboard_rgba_dib);
        app.set_known_folder_resolver(hlouis_sub_edit::ffi::resolve_known_screenshot_folder);
        app.shell.prefs_dialog.folder_picker_provider = Some(app_native::pick_folder_with_owner);
        app.shell.fonts_check.defer_start_check_to_host = true;
        if !app.shell.ring_log.is_empty() {
            for rec in app
                .shell
                .ring_log
                .snapshot_filtered(log_window::LogLevel::Trace, "", "")
            {
                cfg.ring_log.push(rec);
            }
        }
        app.shell.ring_log = Arc::new(cfg.ring_log);
        app.shell.system_is_dark = cfg.os_is_dark;
        app.shell.audio.use_gpu_spectrum = true;
        app.shell.audio.gpu_target_format = gpu_target_format;
        app.shell.enable_fast_startup_fonts();
        let first_run = if let Some(pre) = cfg.preloaded_settings {
            apply_preloaded_startup_settings(&mut app, pre)
        } else {
            app.apply_settings_to_shell();
            false
        };
        if cfg.files.is_empty() {
            app.new_script();
        }
        if first_run {
            app.check_first_run_aegisub_import(None);
        }
        let monitors = win32_window::all_monitor_work_areas();
        let primary_mon = win32_window::primary_work_area();
        let _ = clamp_detached_video_to_monitors(&mut app, &monitors, primary_mon);
        app.sync_ui_from_doc();
        for p in problems {
            app.notify_error(p);
        }
        let speed = playback::snap_playback_speed(app.shell.settings.playback_speed);
        let volume = app.shell.audio.volume;
        let eq_enabled = app.shell.settings.audio_eq_enabled;
        let eq_bands = app.shell.settings.audio_eq_bands_db;
        let spatial_mode = app.shell.settings.audio.effective_spatial_mode();
        app.shell.settings.audio.set_spatial_mode(spatial_mode);
        let last_autosave_prefs = applied_autosave_key(&app);
        app.shell.sync_autosave_interval_from_settings();
        audio_ctrl.set_playback_speed(speed);
        audio_ctrl.set_volume(volume);
        audio_ctrl.set_eq(eq_enabled, eq_bands);
        audio_ctrl.set_spatial_mode(app_native::spatial_mode_to_audio_out(spatial_mode));
        let mut shell = Self {
            app,
            audio_ctrl,
            clock: InstantClock::default(),
            startup: cfg.files,
            startup_phase: StartupPhase::Pending,
            last_titlebar_dark: None,
            titlebar_sync_frames: 0,
            last_title: String::new(),
            audio_sync: AudioSyncCache {
                speed_bits: speed.to_bits(),
                volume_bits: volume.to_bits(),
                eq_enabled,
                eq_bands,
                spatial_mode,
            },
            last_autosave_prefs,
            last_autosave_err: None,
            win32_hwnd: 0,
            initial_placement_applied: false,
            crashed: false,
            normal_rect: cfg.normal_rect,
            initial_maximized: cfg.initial_maximized,
            last_modal_caption_state: None,
            last_fast_play_control_hwnd: 0,
            last_fast_play_target: None,
            pending_numpad_chords: Vec::new(),
            detached_numpad_subclass: win32_window::DetachedNumpadSubclassTracker::default(),
            last_global_hotkeys_enabled: None,
            last_native_locale_vi: None,
            last_mem_poll_ns: 0,
            title_scratch: String::with_capacity(64),
            #[cfg(windows)]
            caption_galley_epoch: ui_theme::GalleyEpoch::default(),
            #[cfg(windows)]
            caption_title_cache: None,
            #[cfg(windows)]
            caption_logo_tex: None,
        };
        shell.sync_native_file_dialog_locale();
        if cfg.initial_hwnd != 0 {
            shell.attach_win32_hwnd(cfg.initial_hwnd);
        }
        shell
    }

    fn attach_win32_hwnd(&mut self, hwnd: isize) {
        if hwnd == 0 || self.win32_hwnd == hwnd {
            return;
        }
        self.win32_hwnd = hwnd;
        app_native::set_file_dialog_owner_hwnd(hwnd);
        self.app.shell.prefs_dialog.owner_hwnd = hwnd;
        win32_window::install_caption_subclass(hwnd);
        if !self.initial_placement_applied {
            self.initial_placement_applied = true;
            win32_window::apply_initial_window_placement(
                hwnd,
                self.normal_rect,
                self.initial_maximized,
            );
        }
    }

    fn ensure_win32_hwnd(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        if self.win32_hwnd == 0 {
            let hwnd = {
                let direct = hwnd_from_handle(frame);
                if direct != 0 {
                    direct
                } else {
                    win32_window::find_main_hwnd()
                }
            };
            if hwnd != 0 {
                self.attach_win32_hwnd(hwnd);
            } else {
                ctx.request_repaint();
            }
        }
    }

    fn sync_audio_and_playback_speed(&mut self) {
        let speed = playback::snap_playback_speed(self.app.shell.settings.playback_speed);
        let speed_bits = speed.to_bits();
        if speed_bits != self.audio_sync.speed_bits {
            self.audio_sync.speed_bits = speed_bits;
            self.audio_ctrl.set_playback_speed(speed);
        }
        // Always ensure PlaybackController matches the active speed (also covers newly attached
        // videos whose PlaybackController starts at 1.0x).
        if let Some(pb) = self.app.shell.playback.as_mut()
            && pb.speed().to_bits() != speed_bits
        {
            pb.set_speed_at(speed, &self.clock);
        }

        let volume = self.app.shell.audio.volume;
        let volume_bits = volume.to_bits();
        if volume_bits != self.audio_sync.volume_bits {
            self.audio_sync.volume_bits = volume_bits;
            self.audio_ctrl.set_volume(volume);
        }

        let eq_enabled = self.app.shell.settings.audio_eq_enabled;
        let eq_bands = self.app.shell.settings.audio_eq_bands_db;
        // Bitwise compare (like volume above): exact change detection, NaN-safe.
        if eq_enabled != self.audio_sync.eq_enabled
            || eq_bands.map(f32::to_bits) != self.audio_sync.eq_bands.map(f32::to_bits)
        {
            self.audio_sync.eq_enabled = eq_enabled;
            self.audio_sync.eq_bands = eq_bands;
            self.audio_ctrl.set_eq(eq_enabled, eq_bands);
        }

        if let Some(mode) = self.app.take_pending_spatial_mode() {
            self.audio_sync.spatial_mode = mode;
            self.audio_ctrl
                .set_spatial_mode(app_native::spatial_mode_to_audio_out(mode));
        } else {
            let spatial_mode = self.app.shell.settings.audio.effective_spatial_mode();
            if spatial_mode != self.audio_sync.spatial_mode {
                self.audio_sync.spatial_mode = spatial_mode;
                self.audio_ctrl
                    .set_spatial_mode(app_native::spatial_mode_to_audio_out(spatial_mode));
            }
        }
    }

    fn capture_viewport_geometry(&mut self, ctx: &egui::Context) {
        if self.win32_hwnd != 0 {
            if !self.initial_placement_applied {
                return;
            }
            if let Some((x_px, y_px, w_px, h_px, maximized, minimized)) =
                win32_window::capture_window_physical_geometry(self.win32_hwnd)
            {
                if minimized {
                    return;
                }
                if maximized {
                    self.app.shell.settings.ui_state.window_maximized = true;
                    return;
                }
                if w_px.is_finite()
                    && h_px.is_finite()
                    && w_px >= 200.0
                    && h_px >= 150.0
                    && x_px.is_finite()
                    && y_px.is_finite()
                    && x_px > -30_000.0
                    && y_px > -30_000.0
                {
                    self.normal_rect = win32_window::NormalWindowRect {
                        x: x_px,
                        y: y_px,
                        width: w_px,
                        height: h_px,
                    };
                    self.app
                        .capture_window_geometry(w_px, h_px, Some(x_px), Some(y_px), false);
                }
                return;
            }
        }

        let (inner, outer, maximized, minimized, ppp) = ctx.input(|i| {
            let vp = i.viewport();
            (
                vp.inner_rect,
                vp.outer_rect,
                vp.maximized.unwrap_or(false),
                vp.minimized.unwrap_or(false),
                i.pixels_per_point().max(1.0),
            )
        });
        if minimized {
            return;
        }
        if maximized {
            // Preserve the last non-maximized normal window bounds so Restore Down never
            // reverts to maximized dimensions stored mid-session.
            self.app.shell.settings.ui_state.window_maximized = true;
            return;
        }
        if let Some(rect) = inner {
            let w_px = rect.width() * ppp;
            let h_px = rect.height() * ppp;
            if !w_px.is_finite() || !h_px.is_finite() || w_px < 200.0 || h_px < 150.0 {
                return;
            }
            if let Some(r) = outer {
                let x_px = r.min.x * ppp;
                let y_px = r.min.y * ppp;
                if !x_px.is_finite() || !y_px.is_finite() || x_px <= -30_000.0 || y_px <= -30_000.0
                {
                    return;
                }
                self.normal_rect = win32_window::NormalWindowRect {
                    x: x_px,
                    y: y_px,
                    width: w_px,
                    height: h_px,
                };
                self.app
                    .capture_window_geometry(w_px, h_px, Some(x_px), Some(y_px), false);
            } else {
                self.normal_rect.width = w_px;
                self.normal_rect.height = h_px;
                self.app
                    .capture_window_geometry(w_px, h_px, None, None, false);
            }
        }
    }

    #[cfg(windows)]
    fn restore_detached_video(&mut self, hwnd: isize) {
        if hwnd == 0 || !self.app.shell.take_native_detached_placement() {
            return;
        }
        let monitors = win32_window::all_monitor_work_areas();
        let primary = win32_window::primary_work_area();
        let _ = clamp_detached_video_to_monitors(&mut self.app, &monitors, primary);
        let dv = self.app.shell.layout_state.detached_video;
        win32_window::place_detached_video(
            hwnd,
            win32_window::NormalWindowRect {
                x: dv.x,
                y: dv.y,
                width: dv.w,
                height: dv.h,
            },
        );
    }

    fn sync_video_modes_and_hdr(&mut self, ctx: &egui::Context) {
        if win32_window::take_display_changed() {
            self.app.video.notify_display_change();
            let monitors = win32_window::all_monitor_work_areas();
            let primary = win32_window::primary_work_area();
            if clamp_detached_video_to_monitors(&mut self.app, &monitors, primary) {
                self.app.shell.reset_detached_video_position();
            }
        }
        let hdr_mode = self.app.shell.settings.video.hdr_mode;
        let deint_mode = self.app.shell.settings.video.deinterlace_mode;
        self.app.video.set_hdr_display_mode(hdr_mode);
        self.app.video.set_deinterlace_mode(deint_mode);

        let detached = self.app.shell.layout_state.detached_video.detached;
        let main_minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        let (target_hwnd, target_minimized, target_ppp) = if detached {
            if ctx.embed_viewports() {
                (self.win32_hwnd, main_minimized, ctx.pixels_per_point())
            } else {
                let det_title = self
                    .app
                    .shell
                    .catalog
                    .get("video-detached-title")
                    .unwrap_or("Video");
                let det_hwnd =
                    win32_window::find_detached_video_hwnd_with_title(self.win32_hwnd, det_title);
                #[cfg(windows)]
                self.restore_detached_video(det_hwnd);
                let vp_id = egui::ViewportId::from_hash_of("hlouis_detached_video_viewport");
                let (vp_min, vp_ppp) = ctx.input(|i| {
                    let vp = i.raw.viewports.get(&vp_id);
                    (
                        vp.and_then(|v| v.minimized).unwrap_or(false),
                        vp.and_then(|v| v.native_pixels_per_point),
                    )
                });
                let iconic = win32_window::is_window_iconic(det_hwnd);
                let ppp = vp_ppp.unwrap_or_else(|| win32_window::window_dpi_scale(det_hwnd));
                (det_hwnd, vp_min || iconic, ppp)
            }
        } else {
            (self.win32_hwnd, main_minimized, ctx.pixels_per_point())
        };

        let detached_hwnd = if detached && !ctx.embed_viewports() {
            target_hwnd
        } else {
            0
        };
        let (remove_det, install_det) = self
            .detached_numpad_subclass
            .sync(self.win32_hwnd, detached_hwnd);
        if remove_det != 0 {
            win32_window::remove_detached_numpad_subclass(remove_det);
        }
        if install_det != 0 {
            win32_window::install_detached_numpad_subclass(install_det);
        }
        app_native::set_file_dialog_sibling_hwnd(detached_hwnd);
        let popup_open = egui::Popup::is_any_open(ctx);
        let plan = compute_hdr_sync_plan(
            &self.app,
            target_hwnd,
            target_minimized,
            popup_open,
            target_ppp,
        );

        self.app.video.sync_hdr_surface(
            plan.target_hwnd,
            plan.rect_px,
            plan.uv_subrect,
            plan.rotation_flags,
            plan.overlay_blocked,
            hdr_mode,
        );
    }
}

#[derive(Debug, Clone, PartialEq)]
struct HdrSyncPlan {
    target_hwnd: isize,
    rect_px: Option<[i32; 4]>,
    uv_subrect: [f32; 4],
    rotation_flags: u8,
    overlay_blocked: bool,
}

fn compute_hdr_sync_plan(
    app: &EditorApp,
    target_hwnd: isize,
    target_minimized: bool,
    popup_open: bool,
    pixels_per_point: f32,
) -> HdrSyncPlan {
    let vs = &app.shell.video;
    let detached = app.shell.layout_state.detached_video.detached;
    let video_visible =
        app.shell.playback.is_some() && (app.shell.layout_state.mode.shows_video() || detached);
    let visual_overlay_active = !matches!(vs.active_tool, ui_video::ActiveVisualTool::Cross)
        || vs.overlay.is_dragging()
        || vs.overlay.hover_script_pos.is_some()
        || vs.show_visual_help
        || vs.show_overscan
        || vs.guide_mode != ui_video::VideoGuideMode::None
        || vs.tracker_overlay.is_some();
    let overlay_blocked = target_hwnd == 0
        || !video_visible
        || app.has_any_modal_open()
        || popup_open
        || visual_overlay_active
        || target_minimized;

    let video_rect = vs.last_video_rect;
    let visible_rect = video_rect.intersect(vs.last_canvas_rect);
    let (rect_px, uv_subrect) = if !overlay_blocked
        && video_rect.is_positive()
        && visible_rect.is_positive()
        && video_rect.width() > 0.0
        && video_rect.height() > 0.0
    {
        let px = win32_window::physical_rect_from_logical(visible_rect, pixels_per_point);
        let uv = [
            ((visible_rect.min.x - video_rect.min.x) / video_rect.width()).clamp(0.0, 1.0),
            ((visible_rect.min.y - video_rect.min.y) / video_rect.height()).clamp(0.0, 1.0),
            ((visible_rect.max.x - video_rect.min.x) / video_rect.width()).clamp(0.0, 1.0),
            ((visible_rect.max.y - video_rect.min.y) / video_rect.height()).clamp(0.0, 1.0),
        ];
        (px.map(|r| [r.left, r.top, r.right, r.bottom]), uv)
    } else {
        (None, [0.0, 0.0, 1.0, 1.0])
    };

    let rot_bits: u8 = match vs.display.rotation {
        video_geometry::Rotation::Deg0 => 0,
        video_geometry::Rotation::Deg90 => 1,
        video_geometry::Rotation::Deg180 => 2,
        video_geometry::Rotation::Deg270 => 3,
    };
    let rotation_flags =
        rot_bits | (u8::from(vs.display.flip_h) << 2) | (u8::from(vs.display.flip_v) << 3);

    HdrSyncPlan {
        target_hwnd,
        rect_px,
        uv_subrect,
        rotation_flags,
        overlay_blocked,
    }
}

impl EditorShell {
    fn advance_startup_phase(&mut self, ctx: &egui::Context) {
        match self.startup_phase {
            StartupPhase::Pending => {
                for p in std::mem::take(&mut self.startup) {
                    if let Err(e) = self.app.open_any(&p, ctx) {
                        let path_s = p.display().to_string();
                        let err_s = e.to_string();
                        let mut msg = String::new();
                        if !self.app.shell.catalog.format_into(
                            "err-startup-open-file",
                            &[("path", path_s.as_str()), ("error", err_s.as_str())],
                            &mut msg,
                        ) {
                            msg = format!("Cannot open {path_s}: {err_s}");
                        }
                        self.app.notify_error(msg);
                    }
                }
                if self.app.video_path.is_some() {
                    self.app.pending_remembered_video = None;
                }
                self.startup_phase = if self.app.current_path.is_some() {
                    let unclean = self.app.begin_session_sentinel();
                    if unclean {
                        let _ = self.app.check_crash_recovery();
                    }
                    self.app.maybe_start_startup_update_check(ctx);
                    StartupPhase::RecoveryChecked
                } else {
                    StartupPhase::FirstFrameRendered
                };
                ctx.request_repaint();
            }
            StartupPhase::FirstFrameRendered => {
                self.startup_phase = StartupPhase::RecoveryChecked;
                if self.app.begin_session_sentinel() {
                    let _ = self.app.check_crash_recovery();
                }
                self.app.maybe_start_startup_update_check(ctx);
            }
            StartupPhase::RecoveryChecked => {}
        }
    }

    fn fulfill_pending_editbox_clipboard(&mut self, ctx: &egui::Context) {
        let edit_needs = self.app.shell.editbox.needs_host_clipboard;
        let tracker_needs = self.app.shell.dialogs.motion_tracker.needs_host_clipboard;
        if !edit_needs && !tracker_needs {
            return;
        }
        let clip_text = hlouis_sub_edit::ffi::read_clipboard_text()
            .filter(|c| !c.is_empty())
            .or_else(|| (!self.app.clipboard.is_empty()).then(|| self.app.clipboard.clone()));
        if edit_needs {
            self.app.shell.editbox.needs_host_clipboard = false;
            if let Some(ref clip) = clip_text {
                self.app.shell.editbox.pending_paste_text = Some(clip.clone());
                ctx.request_repaint();
            }
        }
        if tracker_needs {
            self.app.shell.dialogs.motion_tracker.needs_host_clipboard = false;
            if let Some(clip) = clip_text {
                self.app.shell.dialogs.motion_tracker.paste_text = clip;
                ctx.request_repaint();
            }
        }
    }

    fn capture_win32_numpad_chords(&mut self) {
        let chords = win32_window::drain_win32_numpad_chords();
        if !chords.is_empty() {
            self.pending_numpad_chords.extend(chords);
        }
    }

    fn sync_native_file_dialog_locale(&mut self) {
        let is_vi = app_core::dialogs_extra_bridge::is_shell_locale_vi(&self.app);
        if self.last_native_locale_vi != Some(is_vi) {
            self.last_native_locale_vi = Some(is_vi);
            app_native::NativeFileDialogs::set_locale_vi(is_vi);
        }
    }

    fn sync_autosave_and_chrome(
        &mut self,
        ctx: &egui::Context,
        frame: &eframe::Frame,
        initial_caption: (bool, bool, bool),
    ) {
        self.sync_native_file_dialog_locale();
        // Track the APPLIED autosave settings only: a Preferences draft must not retime or prune
        // recovery snapshots before Apply (`[UPGRADE]` W20).
        let cur_autosave = applied_autosave_key(&self.app);
        if cur_autosave != self.last_autosave_prefs {
            self.last_autosave_prefs = cur_autosave;
            self.app.shell.sync_autosave_interval_from_settings();
        }
        let now = playback::Clock::now_ns(&self.clock);
        if !self.app.shell.applied_settings().autosave.enabled {
            self.last_autosave_err = None;
        }
        match self.app.poll_autosave(now) {
            Ok(Some(_)) => {
                self.last_autosave_err = None;
            }
            Ok(None) => {}
            Err(e) => {
                let err_s = e.to_string();
                let mut msg = String::new();
                if !self.app.shell.catalog.format_into(
                    "err-autosave-failed",
                    &[("error", err_s.as_str())],
                    &mut msg,
                ) {
                    msg = format!("Autosave failed: {err_s}");
                }
                if self.last_autosave_err.as_deref() == Some(err_s.as_str()) {
                    self.app.notify_log_only(msg);
                } else {
                    self.last_autosave_err = Some(err_s);
                    self.app.notify_error(msg);
                }
            }
        }
        if let Some(delay) = self.app.next_autosave_repaint_delay(now) {
            ctx.request_repaint_after(delay);
        }
        let is_dark = self.app.is_dark_theme();
        if self.last_titlebar_dark != Some(is_dark) || self.titlebar_sync_frames < 2 {
            self.last_titlebar_dark = Some(is_dark);
            self.titlebar_sync_frames = self.titlebar_sync_frames.saturating_add(1);
            ctx.send_viewport_cmd(egui::ViewportCommand::SetTheme(if is_dark {
                egui::SystemTheme::Dark
            } else {
                egui::SystemTheme::Light
            }));
        }
        self.app.shell.window_title_into(&mut self.title_scratch);
        if self.title_scratch != self.last_title {
            self.last_title.clone_from(&self.title_scratch);
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(self.last_title.clone()));
        }
        self.ensure_win32_hwnd(ctx, frame);
        let modal_open = self.app.has_any_modal_open();
        let close_allowed = self.app.close_request_dismisses_modals();
        if self.win32_hwnd != 0
            && self.last_modal_caption_state != Some((modal_open, close_allowed, is_dark))
        {
            self.last_modal_caption_state = Some((modal_open, close_allowed, is_dark));
            win32_window::sync_modal_caption_state(
                self.win32_hwnd,
                modal_open,
                close_allowed,
                is_dark,
            );
            if (modal_open, close_allowed, is_dark) != initial_caption {
                ctx.request_repaint();
            }
        }
        self.sync_fast_play_state(ctx, modal_open);
        self.sync_video_modes_and_hdr(ctx);
    }

    fn handle_ui_panic(
        &mut self,
        ctx: &egui::Context,
        payload: &(dyn std::any::Any + Send),
        show_dialog: bool,
    ) -> Option<CrashRecovery> {
        if self.crashed {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return None;
        }
        self.crashed = true;
        self.app.close_confirmed = true;

        self.last_fast_play_target = None;
        win32_window::sync_fast_play_target(None);
        win32_window::set_fast_play_control(None);
        let prev_det = self.detached_numpad_subclass.take_attached();
        if prev_det != 0 {
            win32_window::remove_detached_numpad_subclass(prev_det);
        }
        if let Some(pb) = self.app.shell.playback.as_mut() {
            pb.pause();
        }
        if let Some(mut audio) = self.app.audio.take() {
            audio.stop();
            drop(audio);
        }
        self.app.video.sync_hdr_surface(
            0,
            None,
            [0.0, 0.0, 1.0, 1.0],
            0,
            true,
            self.app.shell.settings.video.hdr_mode,
        );

        let report = save_crash_recovery_files(&self.app);
        let hook_summary = last_panic_slot()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .unwrap_or_else(|| format_panic_payload(payload));
        let (title, body) = format_crash_recovery_message(&hook_summary, &report, &self.app);
        if show_dialog {
            win32_window::show_crash_recovery_message_box(self.win32_hwnd, &title, &body);
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        Some(report)
    }

    fn ui_inner(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.advance_startup_phase(&ctx);
        if ctx.input(|i| i.viewport().close_requested()) && !self.app.request_close() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        }
        self.ensure_win32_hwnd(&ctx, frame);
        // W20: a close refused because a modal holds user input is never silent (status text is
        // set by `request_close`; this adds the native beep + flash). Also covers `app/exit`.
        if self.app.take_close_blocked_feedback() {
            win32_window::signal_close_blocked(self.win32_hwnd);
        }
        let initial_is_dark = self.app.is_dark_theme();
        let initial_modal_open = self.app.has_any_modal_open();
        let initial_close_allowed = self.app.close_request_dismisses_modals();
        let initial_caption = (initial_modal_open, initial_close_allowed, initial_is_dark);
        if self.win32_hwnd != 0 && self.last_modal_caption_state != Some(initial_caption) {
            self.last_modal_caption_state = Some(initial_caption);
            win32_window::sync_modal_caption_state(
                self.win32_hwnd,
                initial_modal_open,
                initial_close_allowed,
                initial_is_dark,
            );
        }
        #[cfg(windows)]
        {
            self.app.shell.window_title_into(&mut self.title_scratch);
            let caption = render_windows_caption_bar(
                ui,
                &self.app,
                self.title_scratch.as_str(),
                &mut self.caption_galley_epoch,
                &mut self.caption_title_cache,
                &mut self.caption_logo_tex,
                self.win32_hwnd,
                self.normal_rect,
                self.initial_maximized,
                CaptionBlock::from_flags(initial_modal_open, initial_close_allowed),
                initial_is_dark,
            );
            if caption.close_blocked_click {
                // Same path as Alt+F4 / WM_CLOSE: `request_close` refuses with status text and
                // arms the beep + flash, so a refused close is never silent.
                if self.app.request_close() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                if self.app.take_close_blocked_feedback() {
                    win32_window::signal_close_blocked(self.win32_hwnd);
                }
            }
        }
        self.app.shell.audio.play_selection_rect = None;
        self.sync_audio_and_playback_speed();
        self.capture_win32_numpad_chords();
        if !self.pending_numpad_chords.is_empty() {
            self.app
                .push_packed_win32_numpad_chords(&self.pending_numpad_chords);
            self.pending_numpad_chords.clear();
        }
        let gh_enabled = self.app.is_global_hotkeys_enabled();
        if self.win32_hwnd != 0 && self.last_global_hotkeys_enabled != Some(gh_enabled) {
            self.last_global_hotkeys_enabled = Some(gh_enabled);
            if let Err(err) = win32_window::sync_global_hotkeys(self.win32_hwnd, gh_enabled) {
                self.app.notify_error(err);
            }
        }
        for cmd in win32_window::drain_win32_global_hotkey_commands() {
            if gh_enabled
                && !initial_modal_open
                && let Err(err) = self.app.execute_command(cmd)
            {
                self.app.notify_error(err.to_string());
            }
        }
        if self.app.shell.settings.appearance.show_performance_overlay {
            let now_ns = playback::Clock::now_ns(&self.clock);
            if self.app.shell.host_memory_mib.is_none()
                || now_ns.saturating_sub(self.last_mem_poll_ns) >= 500_000_000
            {
                self.last_mem_poll_ns = now_ns;
                self.app.shell.host_memory_mib =
                    hlouis_sub_edit::ffi::process_memory_mib().map(|m| m.working_set_mib);
            }
        } else {
            self.app.shell.host_memory_mib = None;
        }
        self.sync_native_file_dialog_locale();
        self.app.show(ui, &self.clock);
        self.fulfill_pending_editbox_clipboard(&ctx);
        // Re-sync immediately so hotkeys or EQ changes made during `show` apply this frame.
        self.sync_audio_and_playback_speed();
        self.capture_viewport_geometry(&ctx);
        self.sync_autosave_and_chrome(&ctx, frame, initial_caption);
    }

    fn on_exit_inner(&mut self) {
        // Teardown order (#102, H02-03, H14-09):
        // 1. Disarm fast-play, stop audio playback and drop audio handle before video/HWND.
        // 2. Tear down HDR child HWND and drain background native workers before ExitProcess.
        // 3. Flush UI settings & join AutosaveWorker BEFORE removing session sentinel cleanly.
        self.last_fast_play_target = None;
        win32_window::sync_fast_play_target(None);
        win32_window::set_fast_play_control(None);
        if let Some(pb) = self.app.shell.playback.as_mut() {
            pb.pause();
        }
        if let Some(mut audio) = self.app.audio.take() {
            audio.stop();
            drop(audio);
        }
        self.app.video.sync_hdr_surface(
            0,
            None,
            [0.0, 0.0, 1.0, 1.0],
            0,
            true,
            self.app.shell.settings.video.hdr_mode,
        );
        let _ = app_native::shutdown_and_drain(Duration::from_secs(3));
        if !self.crashed {
            self.app.flush_ui_state_save();
            self.app.shutdown_autosave_worker();
            self.app.mark_clean_shutdown();
        }
        self.app.shell.prefs_dialog.owner_hwnd = 0;
        app_native::set_file_dialog_owner_hwnd(0);
        app_native::set_file_dialog_sibling_hwnd(0);
        let prev_det = self.detached_numpad_subclass.take_attached();
        if prev_det != 0 {
            win32_window::remove_detached_numpad_subclass(prev_det);
        }
        if self.win32_hwnd != 0 {
            let _ = win32_window::sync_global_hotkeys(self.win32_hwnd, false);
            win32_window::sync_modal_caption_state(
                self.win32_hwnd,
                false,
                false,
                self.app.is_dark_theme(),
            );
            win32_window::remove_caption_subclass(self.win32_hwnd);
        }
    }
}

impl Drop for EditorShell {
    fn drop(&mut self) {
        let prev_det = self.detached_numpad_subclass.take_attached();
        if prev_det != 0 {
            win32_window::remove_detached_numpad_subclass(prev_det);
        }
        win32_window::sync_fast_play_target(None);
        win32_window::set_fast_play_control(None);
        if let Some(mut audio) = self.app.audio.take() {
            audio.stop();
            drop(audio);
        }
    }
}

impl eframe::App for EditorShell {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if self.crashed {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        if let Err(payload) =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.ui_inner(ui, frame)))
        {
            // The handler logs each failed write and presents the full report before closing.
            let _ = self.handle_ui_panic(&ctx, &*payload, true);
        }
    }

    fn on_exit(&mut self) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.on_exit_inner()));
    }
}

impl EditorShell {
    fn sync_fast_play_state(&mut self, ctx: &egui::Context, modal_open: bool) {
        if self.win32_hwnd != 0 && self.last_fast_play_control_hwnd != self.win32_hwnd {
            self.last_fast_play_control_hwnd = self.win32_hwnd;
            win32_window::set_fast_play_control(Some(self.audio_ctrl.clone()));
        }
        let fast_target =
            compute_fast_play_target_for_ctx(ctx, &self.app, self.win32_hwnd, modal_open);
        if fast_target != self.last_fast_play_target {
            self.last_fast_play_target = fast_target;
            win32_window::sync_fast_play_target(fast_target);
        }
    }
}

fn compute_fast_play_target_for_ctx(
    ctx: &egui::Context,
    app: &EditorApp,
    hwnd: isize,
    modal_open: bool,
) -> Option<win32_window::FastPlayTargetConfig> {
    let minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
    let popup_open = egui::Popup::is_any_open(ctx);
    compute_fast_play_target(
        app,
        hwnd,
        modal_open || popup_open || minimized,
        ctx.pixels_per_point(),
    )
}

fn compute_fast_play_target(
    app: &EditorApp,
    hwnd: isize,
    modal_open: bool,
    pixels_per_point: f32,
) -> Option<win32_window::FastPlayTargetConfig> {
    if hwnd == 0 || modal_open {
        return None;
    }
    let audio = app.audio.as_ref()?;
    if audio.duration_ms() <= 0 {
        return None;
    }
    let speed = playback::snap_playback_speed(app.shell.settings.playback_speed);
    if (speed - playback::DEFAULT_PLAYBACK_SPEED).abs() > f64::EPSILON {
        return None;
    }
    let logical_rect = app.shell.audio.play_selection_rect?;
    let rect_px = win32_window::physical_rect_from_logical(logical_rect, pixels_per_point)?;
    let (start_i64, end_i64) = if app.shell.audio.karaoke_mode
        && let Some(karaoke) = app.shell.karaoke.as_ref()
        && let Some(range) = karaoke.play_syllable_range(karaoke.active_syllable())
    {
        range
    } else {
        app.shell.doc.active_line()?;
        let sel = app.shell.audio.active_selection;
        let start_cs =
            ass_core::AssTime::from_ms_rounded(u64::try_from(sel.start_ms.max(0)).unwrap_or(0))
                .as_cs();
        let end_cs =
            ass_core::AssTime::from_ms_rounded(u64::try_from(sel.end_ms.max(0)).unwrap_or(0))
                .as_cs();
        (i64::from(start_cs) * 10, i64::from(end_cs) * 10)
    };
    let start_ms = u64::try_from(start_i64.max(0)).unwrap_or(0);
    let end_ms = u64::try_from(end_i64.max(0)).unwrap_or(0);
    (start_ms < end_ms).then_some(win32_window::FastPlayTargetConfig {
        rect_px,
        start_ms,
        end_ms,
    })
}

/// Which caption controls an open modal blocks.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptionBlock {
    /// No modal: every caption control is live.
    None,
    /// W20: only modals a close request dismisses itself are open (Preferences draft discarded
    /// like Cancel), so Close stays live; drag stays blocked.
    AllButClose,
    /// A modal holding user input is open: Close and drag are blocked.
    ///
    /// `[UPGRADE]` W22 (owner): with any modal open, Minimize and Maximize / Restore stay live
    /// (the modal stays open and re-centres in the resized client area).
    All,
}

#[cfg(windows)]
impl CaptionBlock {
    const fn from_flags(modal_open: bool, close_allowed: bool) -> Self {
        match (modal_open, close_allowed) {
            (false, _) => Self::None,
            (true, true) => Self::AllButClose,
            (true, false) => Self::All,
        }
    }
}

#[cfg(windows)]
#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
fn render_windows_caption_bar(
    ui: &mut egui::Ui,
    app: &EditorApp,
    title_text: &str,
    caption_galley_epoch: &mut ui_theme::GalleyEpoch,
    caption_title_cache: &mut Option<CaptionTitleCache>,
    caption_logo_tex: &mut Option<egui::TextureHandle>,
    win32_hwnd: isize,
    normal_rect: win32_window::NormalWindowRect,
    initial_maximized: bool,
    block: CaptionBlock,
    is_dark: bool,
) -> CaptionBarOutput {
    let mut close_blocked_click = false;
    let modal_open = block != CaptionBlock::None;
    let close_live = block != CaptionBlock::All;
    let ctx = ui.ctx().clone();
    let pal = app.shell.theme.palette();
    let bg = egui::Color32::from_rgba_unmultiplied(
        pal.elevated_card_bg.r,
        pal.elevated_card_bg.g,
        pal.elevated_card_bg.b,
        pal.elevated_card_bg.a,
    );
    let border_col = egui::Color32::from_rgba_unmultiplied(
        pal.border.r,
        pal.border.g,
        pal.border.b,
        pal.border.a,
    );
    let text_primary = egui::Color32::from_rgba_unmultiplied(
        pal.text_primary.r,
        pal.text_primary.g,
        pal.text_primary.b,
        pal.text_primary.a,
    );
    let text_disabled = egui::Color32::from_rgba_unmultiplied(
        pal.text_disabled.r,
        pal.text_disabled.g,
        pal.text_disabled.b,
        pal.text_disabled.a,
    );
    let accent_raw = egui::Color32::from_rgba_unmultiplied(
        pal.cyber_header_accent.r,
        pal.cyber_header_accent.g,
        pal.cyber_header_accent.b,
        pal.cyber_header_accent.a,
    );
    let is_maximized = if win32_hwnd != 0 {
        win32_window::is_window_maximized(win32_hwnd)
    } else {
        ctx.input(|i| i.viewport().maximized.unwrap_or(initial_maximized))
    };

    let min_label = app
        .shell
        .catalog
        .get("caption-btn-minimize")
        .unwrap_or("Minimize");
    let max_label = if is_maximized {
        app.shell
            .catalog
            .get("caption-btn-restore")
            .unwrap_or("Restore Down")
    } else {
        app.shell
            .catalog
            .get("caption-btn-maximize")
            .unwrap_or("Maximize")
    };
    let close_label = app
        .shell
        .catalog
        .get("caption-btn-close")
        .unwrap_or("Close");

    let caption_h = ui_shell::caption_bar_height(app.shell.grid.row_height);
    #[cfg(windows)]
    if win32_hwnd != 0 {
        win32_window::set_live_caption_height_logical(caption_h);
    }

    egui::Panel::top("hlouis_caption_bar")
        .exact_size(caption_h)
        .show_separator_line(false)
        .frame(egui::Frame::NONE.fill(bg).inner_margin(egui::Margin::ZERO))
        .show(ui, |ui| {
            let bar_rect = ui.max_rect();
            let ppp = ui.ctx().pixels_per_point().clamp(0.5, 16.0);
            let snap = |v: f32| (v * ppp).round() / ppp;
            let snap_half = |v: f32| ((v * ppp).floor() + 0.5) / ppp;
            let btn_w = win32_window::CAPTION_BUTTON_WIDTH_LOGICAL;
            let btn_h = caption_h;
            let buttons_left = (bar_rect.right() - 3.0 * btn_w).max(bar_rect.left());

            // Tier-2 elevated edges + crisp bottom hairline separating Caption Bar from Menu Bar well.
            ui_theme::paint_cyber_elevation_edges(ui.painter(), bar_rect, pal, 2, 0.0);
            let line_y = snap_half(bar_rect.bottom() - 1.0 / ppp);
            ui.painter().line_segment(
                [
                    egui::Pos2::new(bar_rect.left(), line_y),
                    egui::Pos2::new(bar_rect.right(), line_y),
                ],
                egui::Stroke::new(1.0 / ppp, border_col),
            );

            // Left app emblem + prominent high-contrast title flush to left edge (`W18-UI-05`).
            let emblem_size = (caption_h - 6.0).clamp(11.0, 15.0);
            let emblem_rect = egui::Rect::from_center_size(
                egui::Pos2::new(
                    snap(bar_rect.left() + 4.0 + emblem_size * 0.5),
                    snap(bar_rect.center().y),
                ),
                egui::Vec2::splat(emblem_size),
            );
            let tex = caption_logo_tex.get_or_insert_with(|| {
                ctx.load_texture(
                    "hlouis_caption_logo_32",
                    egui::ColorImage::from_rgba_unmultiplied([32, 32], CAPTION_LOGO_32_RGBA),
                    egui::TextureOptions::LINEAR,
                )
            });
            let tint = if modal_open {
                egui::Color32::from_rgba_unmultiplied(255, 255, 255, 110)
            } else {
                egui::Color32::WHITE
            };
            ui.painter().image(
                tex.id(),
                emblem_rect,
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                tint,
            );

            let title_fg = if modal_open {
                text_disabled
            } else {
                text_primary
            };
            let accent_col = if modal_open {
                text_disabled
            } else {
                accent_raw
            };
            let mut title_font = egui::TextStyle::Body.resolve(ui.style());
            title_font.size = (title_font.size + 0.5).min((caption_h - 4.0).max(10.0));
            let title_font_bits = title_font.size.to_bits();
            let epoch = caption_galley_epoch.sync(ui.ctx());
            let title_galley = match caption_title_cache {
                Some(c)
                    if c.text == title_text
                        && c.fg == title_fg
                        && c.accent == accent_col
                        && c.font_bits == title_font_bits
                        && c.epoch == epoch =>
                {
                    std::sync::Arc::clone(&c.galley)
                }
                slot => {
                    let mut job = egui::text::LayoutJob::default();
                    if let Some((doc_part, brand_part)) = title_text.rsplit_once(" - ") {
                        job.append(
                            doc_part,
                            0.0,
                            egui::TextFormat::simple(title_font.clone(), title_fg),
                        );
                        job.append(
                            " - ",
                            0.0,
                            egui::TextFormat::simple(title_font.clone(), accent_col),
                        );
                        job.append(
                            brand_part,
                            0.0,
                            egui::TextFormat::simple(title_font, title_fg),
                        );
                    } else {
                        job.append(
                            title_text,
                            0.0,
                            egui::TextFormat::simple(title_font, title_fg),
                        );
                    }
                    let g = ui.fonts_mut(|f| f.layout_job(job));
                    if let Some(c) = slot {
                        c.text.clear();
                        c.text.push_str(title_text);
                        c.fg = title_fg;
                        c.accent = accent_col;
                        c.font_bits = title_font_bits;
                        c.epoch = epoch;
                        c.galley = std::sync::Arc::clone(&g);
                    } else {
                        *slot = Some(CaptionTitleCache {
                            text: title_text.to_owned(),
                            fg: title_fg,
                            accent: accent_col,
                            font_bits: title_font_bits,
                            epoch,
                            galley: std::sync::Arc::clone(&g),
                        });
                    }
                    g
                }
            };
            let title_left = snap(emblem_rect.right() + 5.0);
            let title_right = (buttons_left - 8.0).max(title_left);
            let title_clip = egui::Rect::from_min_max(
                egui::Pos2::new(title_left, bar_rect.top()),
                egui::Pos2::new(title_right, bar_rect.bottom()),
            );
            let text_y = snap(bar_rect.center().y - title_galley.size().y * 0.5);
            ui.painter().with_clip_rect(title_clip).galley(
                egui::Pos2::new(title_left, text_y),
                title_galley,
                title_fg,
            );

            // Right-aligned 3 caption buttons: Minimize (—), Maximize/Restore (□/❐), Close (✕).
            let buttons = [
                (
                    "hlouis_cap_min",
                    win32_window::CaptionButtonKind::Minimize,
                    min_label,
                    egui::Rect::from_min_size(
                        egui::Pos2::new(buttons_left, bar_rect.top()),
                        egui::Vec2::new(btn_w, btn_h),
                    ),
                ),
                (
                    "hlouis_cap_max",
                    win32_window::CaptionButtonKind::MaximizeRestore,
                    max_label,
                    egui::Rect::from_min_size(
                        egui::Pos2::new(buttons_left + btn_w, bar_rect.top()),
                        egui::Vec2::new(btn_w, btn_h),
                    ),
                ),
                (
                    "hlouis_cap_close",
                    win32_window::CaptionButtonKind::Close,
                    close_label,
                    egui::Rect::from_min_size(
                        egui::Pos2::new(buttons_left + 2.0 * btn_w, bar_rect.top()),
                        egui::Vec2::new(btn_w, btn_h),
                    ),
                ),
            ];

            for (id_tag, kind, label, btn_rect) in buttons {
                let is_close = kind == win32_window::CaptionButtonKind::Close;
                // W22 (owner): only Close can be blocked by a modal; Minimize and
                // Maximize / Restore always work.
                let blocked = is_close && !close_live;
                // W20: while a modal is open, its backdrop / scrim (`Order::Middle` /
                // `Foreground`) and egui's modal layer sit above this panel, so a button in the
                // panel never sees the click. The buttons then live in tiny overlays above them:
                // Close closes when the modals allow it and reports a blocked close otherwise.
                let in_overlay = modal_open;
                let btn_sense = if blocked && !in_overlay {
                    egui::Sense::hover()
                } else {
                    egui::Sense::click()
                };
                let btn_id = ui.make_persistent_id(id_tag);
                let overlay = in_overlay
                    .then(|| caption_close_modal_overlay(&ctx, btn_rect, btn_id, btn_sense));
                let resp = match &overlay {
                    Some((r, _)) => r.clone(),
                    None => ui.interact(btn_rect, btn_id, btn_sense),
                };
                resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, !blocked, label));
                let hovered = !blocked && resp.hovered();
                let pressed = !blocked && resp.is_pointer_button_down_on();
                if resp.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::Default);
                }

                let colors = win32_window::caption_button_colors(
                    kind,
                    is_dark,
                    win32_window::CaptionInteraction::from_flags(blocked, hovered, pressed),
                    text_primary,
                    text_disabled,
                );
                let painter = overlay.as_ref().map_or_else(|| ui.painter(), |(_, p)| p);
                if let Some(fill) = colors.bg {
                    painter.rect_filled(btn_rect, 0.0, fill);
                }

                let cx = snap(btn_rect.center().x);
                let cy = snap(btn_rect.center().y);
                let glyph_stroke = egui::Stroke::new(1.0, colors.fg);

                match kind {
                    win32_window::CaptionButtonKind::Minimize => {
                        let y_line = snap_half(btn_rect.center().y);
                        painter.line_segment(
                            [
                                egui::Pos2::new(cx - 5.0, y_line),
                                egui::Pos2::new(cx + 5.0, y_line),
                            ],
                            glyph_stroke,
                        );
                    }
                    win32_window::CaptionButtonKind::MaximizeRestore => {
                        if is_maximized {
                            // Crisp overlapping back + front 8x8 rects (❐).
                            let front = egui::Rect::from_min_size(
                                egui::Pos2::new(cx - 5.0, cy - 3.0),
                                egui::Vec2::splat(8.0),
                            );
                            painter.rect_stroke(front, 0.0, glyph_stroke, egui::StrokeKind::Inside);
                            let bx0 = snap_half(cx - 2.5);
                            let by0 = snap_half(cy - 4.5);
                            let bx1 = snap_half(cx + 4.5);
                            let by1 = snap_half(cy + 2.5);
                            painter.line_segment(
                                [egui::Pos2::new(bx0, front.top()), egui::Pos2::new(bx0, by0)],
                                glyph_stroke,
                            );
                            painter.line_segment(
                                [egui::Pos2::new(bx0, by0), egui::Pos2::new(bx1, by0)],
                                glyph_stroke,
                            );
                            painter.line_segment(
                                [egui::Pos2::new(bx1, by0), egui::Pos2::new(bx1, by1)],
                                glyph_stroke,
                            );
                            painter.line_segment(
                                [
                                    egui::Pos2::new(bx1, by1),
                                    egui::Pos2::new(front.right(), by1),
                                ],
                                glyph_stroke,
                            );
                        } else {
                            let max_box = egui::Rect::from_center_size(
                                egui::Pos2::new(cx, cy),
                                egui::Vec2::splat(10.0),
                            );
                            painter.rect_stroke(
                                max_box,
                                0.0,
                                glyph_stroke,
                                egui::StrokeKind::Inside,
                            );
                        }
                    }
                    win32_window::CaptionButtonKind::Close => {
                        let x_stroke = egui::Stroke::new(
                            if hovered || pressed { 1.35 } else { 1.15 },
                            colors.fg,
                        );
                        painter.line_segment(
                            [
                                egui::Pos2::new(cx - 5.0, cy - 5.0),
                                egui::Pos2::new(cx + 5.0, cy + 5.0),
                            ],
                            x_stroke,
                        );
                        painter.line_segment(
                            [
                                egui::Pos2::new(cx + 5.0, cy - 5.0),
                                egui::Pos2::new(cx - 5.0, cy + 5.0),
                            ],
                            x_stroke,
                        );
                    }
                }

                if blocked && in_overlay && resp.clicked() {
                    close_blocked_click = true;
                } else if !blocked && resp.clicked() {
                    match kind {
                        win32_window::CaptionButtonKind::Minimize => {
                            if win32_hwnd != 0 {
                                win32_window::minimize_window(win32_hwnd);
                            } else {
                                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                            }
                        }
                        win32_window::CaptionButtonKind::MaximizeRestore => {
                            if win32_hwnd != 0 {
                                win32_window::toggle_maximize_restore(win32_hwnd, normal_rect);
                            } else {
                                ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(
                                    !is_maximized,
                                ));
                            }
                        }
                        win32_window::CaptionButtonKind::Close => {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                    }
                }
            }
        });
    CaptionBarOutput {
        height: caption_h,
        close_blocked_click,
    }
}

/// What [`render_windows_caption_bar`] reports back to the host.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq)]
struct CaptionBarOutput {
    /// Logical height of the caption bar.
    height: f32,
    /// W20: the Close button was clicked while a modal that holds user input blocks closing. The
    /// host reports it (status text + beep + flash) instead of ignoring the click.
    close_blocked_click: bool,
}

/// Interacts with and paints a main caption button in an `Order::Tooltip` overlay so Minimize,
/// Maximize / Restore and Close stay reachable above modal backdrops, scrims and egui's modal
/// layer. Only each 46 x caption-height button rect is covered; everything else under a modal
/// stays blocked.
#[cfg(windows)]
fn caption_close_modal_overlay(
    ctx: &egui::Context,
    rect: egui::Rect,
    id: egui::Id,
    sense: egui::Sense,
) -> (egui::Response, egui::Painter) {
    let shown = egui::Area::new(id.with("modal_close_overlay"))
        .order(egui::Order::Tooltip)
        .fixed_pos(rect.min)
        .default_size(rect.size())
        .constrain(false)
        .fade_in(false)
        .interactable(true)
        .sense(egui::Sense::hover())
        .show(ctx, |ui| {
            ui.set_min_size(rect.size());
            ui.interact(rect, id, sense)
        });
    let painter = ctx
        .layer_painter(shown.response.layer_id)
        .with_clip_rect(rect);
    (shown.inner, painter)
}

const fn requested_max_texture_dimension_2d(adapter_max: u32) -> u32 {
    if adapter_max < 16_384 {
        adapter_max
    } else {
        16_384
    }
}

fn wgpu_options() -> eframe::egui_wgpu::WgpuConfiguration {
    let mut wgpu_options = eframe::egui_wgpu::WgpuConfiguration::default();
    if std::env::var_os("HLOUIS_VSYNC").is_none() {
        wgpu_options.surface.present_mode = wgpu::PresentMode::AutoNoVsync;
    }
    wgpu_options.surface.desired_maximum_frame_latency = Some(1);
    if let eframe::egui_wgpu::WgpuSetup::CreateNew(ref mut setup) = wgpu_options.wgpu_setup {
        if std::env::var_os("WGPU_BACKEND").is_none() {
            setup.instance_descriptor.backends = wgpu::Backends::DX12 | wgpu::Backends::GL;
        }
        if std::env::var_os("WGPU_POWER_PREF").is_none() {
            setup.power_preference = wgpu::PowerPreference::HighPerformance;
        }
        setup.device_descriptor = Arc::new(|adapter| {
            let base_limits = if adapter.get_info().backend == wgpu::Backend::Gl {
                wgpu::Limits::downlevel_webgl2_defaults()
            } else {
                wgpu::Limits::default()
            };
            wgpu::DeviceDescriptor {
                label: Some("hlouis_wgpu_device"),
                required_limits: wgpu::Limits {
                    max_texture_dimension_2d: requested_max_texture_dimension_2d(
                        adapter.limits().max_texture_dimension_2d,
                    ),
                    ..base_limits
                },
                memory_hints: wgpu::MemoryHints::MemoryUsage,
                ..Default::default()
            }
        });
    }
    wgpu_options
}

fn is_media(p: &Path) -> bool {
    app_core::transport::is_video_path(p) || app_core::transport::is_audio_path(p)
}

fn cli_path_sort_rank(p: &Path) -> u8 {
    if is_media(p) {
        0
    } else if app_core::classify_aux_subtitle_path(p).is_some() {
        2
    } else {
        1
    }
}

enum CliAction {
    Run(Vec<PathBuf>),
    ExitOk,
}

fn parse_cli_args() -> anyhow::Result<CliAction> {
    let mut files = Vec::new();
    let mut literal_only = false;
    for raw in std::env::args_os().skip(1) {
        if !literal_only && let Some(s) = raw.to_str() {
            if s == "--" {
                literal_only = true;
                continue;
            }
            if s == "-h" || s == "--help" {
                win32_window::attach_parent_console_if_present();
                println!(
                    "Usage: hlouis-sub-edit [OPTIONS] [FILES...]\n\n\
                     Opens any combination of video, audio, subtitle (.ass/.ssa/.srt), and timing (.keyframes/.timecodes) files.\n\n\
                     Options:\n  \
                       -h, --help     Print this help message\n  \
                       -V, --version  Print version information"
                );
                return Ok(CliAction::ExitOk);
            }
            if s == "-V" || s == "--version" {
                win32_window::attach_parent_console_if_present();
                println!("hlouis-sub-edit {}", ui_shell::AppShell::APP_VERSION_LABEL);
                return Ok(CliAction::ExitOk);
            }
            if s.starts_with('-') && s.len() > 1 {
                win32_window::attach_parent_console_if_present();
                anyhow::bail!("unknown option '{s}' (use --help for usage)");
            }
        }
        files.push(PathBuf::from(raw));
    }
    // Media first, subtitles second, auxiliary keyframes/timecodes last (`Opus #3`).
    files.sort_by_key(|p| cli_path_sort_rank(p));
    Ok(CliAction::Run(files))
}

fn resolve_initial_theme_and_geometry(
    preloaded_settings: Option<&mut PreloadedSettings>,
    monitors: &[win32_window::WorkArea],
    work_area: win32_window::WorkArea,
) -> (bool, bool, win32_window::NormalWindowRect, bool) {
    let (os_is_dark, initial_dark) = match preloaded_settings
        .as_deref()
        .and_then(|pre| pre.loaded.as_ref())
        .map(|s| s.appearance.theme_mode)
    {
        Some(settings::ThemeMode::Dark | settings::ThemeMode::EyeComfortDark) => (true, true),
        Some(
            settings::ThemeMode::Light
            | settings::ThemeMode::EyeComfortLight
            | settings::ThemeMode::AquaSplash
            | settings::ThemeMode::EyeComfortAquaSplash,
        ) => (false, false),
        Some(settings::ThemeMode::System) => {
            let sys_dark = detect_system_is_dark();
            (sys_dark, sys_dark)
        }
        None => (detect_system_is_dark(), false),
    };

    let (normal_rect, initial_maximized) =
        if let Some(s) = preloaded_settings.and_then(|p| p.loaded.as_mut()) {
            let normal = win32_window::sanitize_loaded_geometry_on_monitors(
                &mut s.ui_state,
                monitors,
                work_area,
            );
            (normal, s.ui_state.window_maximized)
        } else {
            (win32_window::centered_normal_rect_physical(work_area), true)
        };
    (os_is_dark, initial_dark, normal_rect, initial_maximized)
}

fn main() -> anyhow::Result<()> {
    let _ = win32_window::harden_dll_search_order();
    if media::dispatch_verify_helper()? {
        return Ok(());
    }
    let files = match parse_cli_args()? {
        CliAction::Run(f) => f,
        CliAction::ExitOk => return Ok(()),
    };
    let ring_log = log_window::RingLogBuffer::new(4096);
    install_tracing_ring_layer(&ring_log);
    install_crash_panic_hook();

    // Treat an unsupported QoS API as a scheduling hint failure. Startup can continue.
    let _ = media::set_current_process_high_qos();
    let _ = media::set_current_thread_eco_qos(false);

    let app_title = EditorApp::app_display_title();
    let mut preloaded_settings = settings_file_path().map(preload_startup_settings);
    let primary = win32_window::primary_work_area();
    let monitors = win32_window::all_monitor_work_areas();
    let (os_is_dark, initial_dark, normal_rect, initial_maximized) =
        resolve_initial_theme_and_geometry(preloaded_settings.as_mut(), &monitors, primary);
    let (init_scale, [logical_w, logical_h], [min_w, min_h]) =
        initial_viewport_metrics(normal_rect, &monitors, primary);
    let viewport = egui::ViewportBuilder::default()
        .with_min_inner_size([min_w, min_h])
        .with_drag_and_drop(true)
        .with_title(app_title.clone())
        .with_icon(Arc::new(egui::IconData {
            rgba: MAIN_WINDOW_LOGO_64_RGBA.to_vec(),
            width: 64,
            height: 64,
        }))
        .with_inner_size([logical_w, logical_h])
        .with_position([normal_rect.x / init_scale, normal_rect.y / init_scale])
        .with_maximized(initial_maximized);

    let native_options = eframe::NativeOptions {
        viewport,
        centered: false,
        renderer: eframe::Renderer::Wgpu,
        wgpu_options: wgpu_options(),
        ..Default::default()
    };
    eframe::run_native(
        &app_title,
        native_options,
        Box::new(move |cc| {
            // Attach non-panicking uncaptured error handler before GPU work starts (#22, H14-07).
            let gpu_error_flag = Arc::new(AtomicBool::new(false));
            if let Some(ref rs) = cc.wgpu_render_state {
                let err_latch = Arc::clone(&gpu_error_flag);
                rs.device.on_uncaptured_error(Arc::new(move |err| {
                    err_latch.store(true, Ordering::Release);
                    tracing::error!(target: "wgpu", "Uncaptured wgpu device error: {err}");
                }));
            }
            // Title bar theme on the very first frame (light theme started with a black title bar).
            cc.egui_ctx
                .send_viewport_cmd(egui::ViewportCommand::SetTheme(if initial_dark {
                    egui::SystemTheme::Dark
                } else {
                    egui::SystemTheme::Light
                }));
            let initial_hwnd = hwnd_from_handle(cc);
            let gpu = if std::env::var_os("HLOUIS_SOFTWARE_VIDEO").is_some() {
                None
            } else {
                cc.wgpu_render_state.clone()
            };
            Ok(Box::new(EditorShell::new(EditorShellConfig {
                files,
                gpu,
                gpu_error_flag: Some(gpu_error_flag),
                os_is_dark,
                preloaded_settings,
                normal_rect,
                initial_maximized,
                ring_log,
                initial_hwnd,
            })))
        }),
    )
    .map_err(|e| anyhow::anyhow!("eframe failed: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ass_core::ScriptFile;

    #[test]
    fn w20_frame_loop_autosave_key_ignores_unapplied_preferences_draft() {
        let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
        app.shell.settings.autosave.enabled = true;
        app.shell.settings.autosave.interval_seconds = 300;
        app.shell.settings.autosave.keep_count = 10;
        app.shell.settings.autosave.max_age_days = 30;
        app.shell.sync_autosave_interval_from_settings();
        let applied = applied_autosave_key(&app);
        app.shell.execute_command("app/options");
        app.shell.settings.autosave.enabled = false;
        app.shell.settings.autosave.interval_seconds = 5;
        app.shell.settings.autosave.keep_count = 1;
        app.shell.settings.autosave.max_age_days = 1;
        assert_eq!(applied_autosave_key(&app), applied);
        app.shell.sync_autosave_interval_from_settings();
        assert_eq!(app.shell.autosave_interval_ns, 300_000_000_000);
        // Cancel (same path as Esc / window X) keeps the applied key.
        assert!(app.shell.discard_unapplied_preferences());
        assert_eq!(applied_autosave_key(&app), applied);
    }

    #[test]
    fn startup_load_failure_leaves_settings_unbound() {
        let dir =
            std::env::temp_dir().join(format!("hlouis-editor-settings-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut app = EditorApp::new(ScriptFile::new_default());
        assert!(!apply_preloaded_startup_settings(
            &mut app,
            preload_startup_settings(dir.clone())
        ));
        assert!(app.settings_path.is_none());
        assert!(app.notice.is_some());
        let absent = dir.join("editor-settings.json");
        assert!(apply_preloaded_startup_settings(
            &mut app,
            preload_startup_settings(absent.clone())
        ));
        assert_eq!(app.settings_path, Some(absent));
        std::fs::remove_dir(dir).unwrap();
    }

    #[cfg(windows)]
    fn shape_has_fill(shape: &egui::epaint::Shape, target: egui::Color32) -> bool {
        match shape {
            egui::epaint::Shape::Rect(r) => r.fill == target,
            egui::epaint::Shape::Vec(v) => v.iter().any(|s| shape_has_fill(s, target)),
            _ => false,
        }
    }

    #[cfg(windows)]
    #[test]
    #[allow(clippy::too_many_lines)]
    fn windows_caption_bar_renders_hover_highlight_and_ignores_clicks_when_modal_open() {
        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        app.shell.settings.appearance.theme_mode = settings::ThemeMode::Light;
        app.apply_settings_to_shell();

        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(1000.0, 400.0));
        let mid_y = ui_shell::caption_bar_height(app.shell.grid.row_height) * 0.5;
        let close_center = egui::Pos2::new(1000.0 - 23.0, mid_y);
        let min_center = egui::Pos2::new(1000.0 - 115.0, mid_y);
        let normal = win32_window::NormalWindowRect {
            x: 100.0,
            y: 100.0,
            width: 1000.0,
            height: 700.0,
        };

        let mut caption_epoch = ui_theme::GalleyEpoch::default();
        let mut caption_cache = None;
        let mut caption_logo = None;
        let close_allowed = std::cell::Cell::new(false);
        let mut run_bar = |events: Vec<egui::Event>, modal_open: bool| -> egui::FullOutput {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| {
                    let _ = render_windows_caption_bar(
                        ui,
                        &app,
                        "hlouis-sub-edit",
                        &mut caption_epoch,
                        &mut caption_cache,
                        &mut caption_logo,
                        0,
                        normal,
                        false,
                        CaptionBlock::from_flags(modal_open, close_allowed.get()),
                        false,
                    );
                },
            );
            out.textures_delta.clear();
            out
        };

        // 1. Warm up layout.
        let _ = run_bar(vec![], false);

        // 2. Hover Minimize button while modal is closed -> crisp Light hover fill (alpha 42) painted.
        let hover_min = run_bar(vec![egui::Event::PointerMoved(min_center)], false);
        let has_light_hover_fill = hover_min.shapes.iter().any(|cs| {
            shape_has_fill(
                &cs.shape,
                egui::Color32::from_rgba_unmultiplied(0, 0, 0, 42),
            )
        });
        assert!(
            has_light_hover_fill,
            "expected visible Light hover highlight on Minimize button"
        );

        // 3. Hover + click Close button while modal is OPEN -> zero red fill and NO ViewportCommand::Close.
        let _ = run_bar(vec![egui::Event::PointerMoved(close_center)], true);
        let modal_press = run_bar(
            vec![
                egui::Event::PointerMoved(close_center),
                egui::Event::PointerButton {
                    pos: close_center,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            true,
        );
        let modal_release = run_bar(
            vec![
                egui::Event::PointerMoved(close_center),
                egui::Event::PointerButton {
                    pos: close_center,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            true,
        );
        let has_red_fill = [&modal_press, &modal_release].iter().any(|out| {
            out.shapes.iter().any(|cs| {
                shape_has_fill(&cs.shape, egui::Color32::from_rgb(196, 43, 28))
                    || shape_has_fill(&cs.shape, egui::Color32::from_rgb(177, 38, 24))
            })
        });
        assert!(
            !has_red_fill,
            "modal open must suppress close hover/press fill"
        );
        let sent_close = [&modal_press, &modal_release].iter().any(|out| {
            out.viewport_output
                .get(&egui::ViewportId::ROOT)
                .is_some_and(|v| v.commands.contains(&egui::ViewportCommand::Close))
        });
        assert!(!sent_close, "modal open must ignore caption Close click");

        // 4. Click Close button when modal is CLOSED -> red hover/press fill + emits ViewportCommand::Close.
        let hover_close = run_bar(vec![egui::Event::PointerMoved(close_center)], false);
        assert!(
            hover_close
                .shapes
                .iter()
                .any(|cs| shape_has_fill(&cs.shape, egui::Color32::from_rgb(196, 43, 28))),
            "expected Close hover red fill (#C42B1C)"
        );
        let _ = run_bar(
            vec![
                egui::Event::PointerMoved(close_center),
                egui::Event::PointerButton {
                    pos: close_center,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            false,
        );
        let normal_release = run_bar(
            vec![
                egui::Event::PointerMoved(close_center),
                egui::Event::PointerButton {
                    pos: close_center,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            false,
        );
        let sent_close_normal = normal_release
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .is_some_and(|v| v.commands.contains(&egui::ViewportCommand::Close));
        assert!(
            sent_close_normal,
            "expected Close command when modal is closed"
        );

        // 5. W20: modal OPEN but close allowed (Preferences draft is dismissed like Cancel) ->
        //    Close still emits ViewportCommand::Close; Minimize stays blocked.
        close_allowed.set(true);
        let click = |pos: egui::Pos2, pressed: bool| {
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };
        let sends_close = |out: &egui::FullOutput| {
            out.viewport_output
                .get(&egui::ViewportId::ROOT)
                .is_some_and(|v| v.commands.contains(&egui::ViewportCommand::Close))
        };
        let sends_minimize = |out: &egui::FullOutput| {
            out.viewport_output
                .get(&egui::ViewportId::ROOT)
                .is_some_and(|v| v.commands.contains(&egui::ViewportCommand::Minimized(true)))
        };
        let _ = run_bar(vec![egui::Event::PointerMoved(close_center)], true);
        let _ = run_bar(click(close_center, true), true);
        let allowed_release = run_bar(click(close_center, false), true);
        assert!(
            sends_close(&allowed_release),
            "close allowed while modal: caption Close must request close"
        );
        let sends_maximize = |out: &egui::FullOutput| {
            out.viewport_output
                .get(&egui::ViewportId::ROOT)
                .is_some_and(|v| v.commands.contains(&egui::ViewportCommand::Maximized(true)))
        };
        let max_center = egui::Pos2::new(min_center.x + 46.0, min_center.y);
        // W22 (owner): Minimize and Maximize work while a modal is open, whether or not the
        // modal lets Close through.
        for allowed in [true, false] {
            close_allowed.set(allowed);
            let _ = run_bar(click(min_center, true), true);
            let min_release = run_bar(click(min_center, false), true);
            assert!(
                sends_minimize(&min_release),
                "close allowed = {allowed}: caption Minimize must work while a modal is open"
            );
            let _ = run_bar(click(max_center, true), true);
            let max_release = run_bar(click(max_center, false), true);
            assert!(
                sends_maximize(&max_release),
                "close allowed = {allowed}: caption Maximize must work while a modal is open"
            );
        }
    }

    /// W20 GUI real-run blocker: with a real modal open (backdrop / scrim + egui modal layer
    /// drawn by `EditorApp::show`), the main caption Close was dead — the backdrop sat above the
    /// caption panel and swallowed the click, so neither Close nor the blocked feedback ran.
    #[cfg(windows)]
    #[test]
    #[allow(clippy::too_many_lines)]
    fn w20_caption_close_works_over_real_modal_backdrop_and_blocked_close_is_reported() {
        use ui_dialogs::{ActiveDialog, HelpTopic};

        struct Run {
            close: bool,
            minimize: bool,
            blocked_click: bool,
        }
        fn drive(app: &mut EditorApp, target: egui::Pos2) -> Run {
            let ctx = egui::Context::default();
            let clock = InstantClock::default();
            let screen =
                egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(1280.0, 800.0));
            let normal = win32_window::NormalWindowRect {
                x: 100.0,
                y: 100.0,
                width: 1280.0,
                height: 800.0,
            };
            let mut epoch = ui_theme::GalleyEpoch::default();
            let mut cache = None;
            let mut logo = None;
            let mut run = Run {
                close: false,
                minimize: false,
                blocked_click: false,
            };
            let frames: [Vec<egui::Event>; 6] = [
                vec![],
                vec![],
                vec![egui::Event::PointerMoved(target)],
                vec![egui::Event::PointerMoved(target)],
                vec![egui::Event::PointerButton {
                    pos: target,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                }],
                vec![egui::Event::PointerButton {
                    pos: target,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
            ];
            for events in frames {
                let mut out = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(screen),
                        events,
                        ..Default::default()
                    },
                    |ui| {
                        // Same order as `EditorShell::ui_inner`: caption bar, then the app (and
                        // its modal dialogs with their backdrops) on top.
                        let block = CaptionBlock::from_flags(
                            app.has_any_modal_open(),
                            app.close_request_dismisses_modals(),
                        );
                        let caption = render_windows_caption_bar(
                            ui, app, "w20", &mut epoch, &mut cache, &mut logo, 0, normal, false,
                            block, false,
                        );
                        run.blocked_click |= caption.close_blocked_click;
                        app.show(ui, &clock);
                    },
                );
                out.textures_delta.clear();
                if let Some(v) = out.viewport_output.get(&egui::ViewportId::ROOT) {
                    run.close |= v.commands.contains(&egui::ViewportCommand::Close);
                    run.minimize |= v.commands.contains(&egui::ViewportCommand::Minimized(true));
                }
            }
            run
        }

        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        let caption_h = ui_shell::caption_bar_height(app.shell.grid.row_height);
        let close_center = egui::Pos2::new(1280.0 - 23.0, caption_h * 0.5);
        let min_center = egui::Pos2::new(1280.0 - 115.0, caption_h * 0.5);

        // Preferences (draft dismissed like Cancel): the caption X must request close.
        app.execute_command("app/options")
            .expect("open Preferences");
        assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::Preferences));
        assert!(app.close_request_dismisses_modals());
        let r = drive(&mut app, close_center);
        assert!(
            r.close,
            "caption X over the Preferences backdrop must request close"
        );
        assert!(!r.blocked_click);

        // Preferences with its stacked Help page (scrim moved to the top of Foreground).
        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        app.execute_command("app/options")
            .expect("open Preferences");
        app.shell.dialogs.open_help = Some(HelpTopic::PrefsGeneral);
        assert!(app.close_request_dismisses_modals());
        let r = drive(&mut app, close_center);
        assert!(r.close, "caption X over a Help page must request close");

        // Command palette.
        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        app.execute_command("app/command_palette")
            .expect("open palette");
        assert!(app.shell.command_palette_open && app.close_request_dismisses_modals());
        let r = drive(&mut app, close_center);
        assert!(
            r.close,
            "caption X over the command palette must request close"
        );

        // W22 (owner): Minimize works over the modal backdrop; the modal stays open.
        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        app.execute_command("app/options")
            .expect("open Preferences");
        let r = drive(&mut app, min_center);
        assert!(
            r.minimize && !r.close,
            "Minimize must work while a modal is open"
        );
        assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::Preferences));
        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        app.shell.execute_command("time/shift");
        let r = drive(&mut app, min_center);
        assert!(
            r.minimize && !r.close && !r.blocked_click,
            "Minimize must work over a modal that blocks Close"
        );
        assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::ShiftTimes));

        // A modal holding user input (Shift Times): no close, but the click is reported.
        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        app.shell.execute_command("time/shift");
        assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::ShiftTimes));
        assert!(!app.close_request_dismisses_modals());
        let r = drive(&mut app, close_center);
        assert!(
            !r.close,
            "a blocking modal must not let the caption X close the app"
        );
        assert!(
            r.blocked_click,
            "a blocked caption X click must be reported, never silent"
        );
        assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::ShiftTimes));
    }

    #[cfg(windows)]
    #[test]
    fn windows_caption_bar_caches_title_galley_across_steady_frames() {
        let app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(1000.0, 400.0));
        let normal = win32_window::NormalWindowRect {
            x: 100.0,
            y: 100.0,
            width: 1000.0,
            height: 700.0,
        };
        let mut caption_epoch = ui_theme::GalleyEpoch::default();
        let mut caption_cache: Option<CaptionTitleCache> = None;
        let mut caption_logo = None;

        for _ in 0..2 {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    let _ = render_windows_caption_bar(
                        ui,
                        &app,
                        "Untitled - hlouis-sub-edit",
                        &mut caption_epoch,
                        &mut caption_cache,
                        &mut caption_logo,
                        0,
                        normal,
                        false,
                        CaptionBlock::None,
                        false,
                    );
                },
            );
            out.textures_delta.clear();
        }
        let g1 = std::sync::Arc::clone(&caption_cache.as_ref().expect("populated cache").galley);
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                let _ = render_windows_caption_bar(
                    ui,
                    &app,
                    "Untitled - hlouis-sub-edit",
                    &mut caption_epoch,
                    &mut caption_cache,
                    &mut caption_logo,
                    0,
                    normal,
                    false,
                    CaptionBlock::None,
                    false,
                );
            },
        );
        out.textures_delta.clear();
        let g2 = &caption_cache.as_ref().expect("populated cache").galley;
        assert!(
            std::sync::Arc::ptr_eq(&g1, g2),
            "steady caption frame must reuse cached title Galley Arc"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_caption_bar_matches_grid_row_height_and_centers_title() {
        fn find_title_center_y(shape: &egui::epaint::Shape, title: &str) -> Option<f32> {
            match shape {
                egui::epaint::Shape::Text(ts) if ts.galley.job.text == title => {
                    Some(ts.pos.y + ts.galley.size().y * 0.5)
                }
                egui::epaint::Shape::Vec(v) => v.iter().find_map(|s| find_title_center_y(s, title)),
                _ => None,
            }
        }

        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        app.shell.grid.row_height = 24.0;

        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(1000.0, 400.0));
        let normal = win32_window::NormalWindowRect {
            x: 100.0,
            y: 100.0,
            width: 1000.0,
            height: 700.0,
        };
        let mut caption_epoch = ui_theme::GalleyEpoch::default();
        let mut caption_cache: Option<CaptionTitleCache> = None;
        let mut caption_logo = None;
        let title = "Untitled.ass - HLouisSub Beta 18";
        let mut rendered_h = 0.0_f32;
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                rendered_h = render_windows_caption_bar(
                    ui,
                    &app,
                    title,
                    &mut caption_epoch,
                    &mut caption_cache,
                    &mut caption_logo,
                    0,
                    normal,
                    false,
                    CaptionBlock::None,
                    false,
                )
                .height;
            },
        );
        out.textures_delta.clear();
        let expected_h = ui_shell::caption_bar_height(24.0);
        assert!(
            (rendered_h - expected_h).abs() < 1e-4,
            "caption bar height {rendered_h} should track W17-17 +5% ({expected_h})"
        );
        let center_y = out
            .shapes
            .iter()
            .find_map(|cs| find_title_center_y(&cs.shape, title))
            .expect("title text rendered in caption bar");
        assert!(
            (center_y - expected_h * 0.5).abs() < 1.5,
            "title vertical center {center_y} should sit at half caption height {}",
            expected_h * 0.5
        );
        assert!(
            caption_logo.is_some(),
            "caption bar must upload cached brand logo texture"
        );
    }

    #[test]
    fn compute_fast_play_target_respects_modal_speed_rect_and_cs_rounding() {
        let mut app = EditorApp::new(EditorApp::default_untitled_script());
        app.shell.audio.play_selection_rect = Some(egui::Rect::from_min_size(
            egui::pos2(100.0, 200.0),
            egui::vec2(19.0, 19.0),
        ));
        app.shell.audio.active_selection.start_ms = 1_234;
        app.shell.audio.active_selection.end_ms = 2_567;
        app.shell.settings.playback_speed = 1.0;

        let target = compute_fast_play_target(&app, 42, false, 1.5)
            .expect("expected valid fast-play target");
        assert_eq!(
            target,
            win32_window::FastPlayTargetConfig {
                rect_px: win32_window::PhysicalRectPx {
                    left: 150,
                    top: 300,
                    right: 179,
                    bottom: 329,
                },
                start_ms: 1_230,
                end_ms: 2_570,
            }
        );

        // Modal open, speed != 1.0, missing rect, zero HWND, empty span, or missing audio -> None.
        assert_eq!(compute_fast_play_target(&app, 42, true, 1.5), None);
        assert_eq!(compute_fast_play_target(&app, 0, false, 1.5), None);

        app.shell.settings.playback_speed = 1.25;
        assert_eq!(compute_fast_play_target(&app, 42, false, 1.5), None);
        app.shell.settings.playback_speed = 1.0;

        app.shell.audio.active_selection.end_ms = 1_230;
        assert_eq!(compute_fast_play_target(&app, 42, false, 1.5), None);
        app.shell.audio.active_selection.end_ms = 2_567;

        app.shell.audio.play_selection_rect = None;
        assert_eq!(compute_fast_play_target(&app, 42, false, 1.5), None);
        app.shell.audio.play_selection_rect = Some(egui::Rect::from_min_size(
            egui::pos2(100.0, 200.0),
            egui::vec2(19.0, 19.0),
        ));

        app.audio = None;
        assert_eq!(compute_fast_play_target(&app, 42, false, 1.5), None);
    }

    #[test]
    fn w14_p1_fast_play_target_for_ctx_blocks_open_popup_and_minimized_viewport() {
        let mut app = EditorApp::new(EditorApp::default_untitled_script());
        app.shell.audio.play_selection_rect = Some(egui::Rect::from_min_size(
            egui::pos2(100.0, 200.0),
            egui::vec2(19.0, 19.0),
        ));
        app.shell.audio.active_selection.start_ms = 100;
        app.shell.audio.active_selection.end_ms = 500;
        app.shell.settings.playback_speed = 1.0;

        let ctx = egui::Context::default();
        let mut target_normal = None;
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            target_normal = compute_fast_play_target_for_ctx(ui.ctx(), &app, 42, false);
        });
        out.textures_delta.clear();
        assert!(target_normal.is_some());

        // An open egui Popup (menu / dropdown / context menu) must block Win32 fast-play.
        let mut target_with_popup = Some(target_normal.expect("normal target"));
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            let popup_id = ui.make_persistent_id("w14_popup_block");
            egui::Popup::open_id(ui.ctx(), popup_id);
            target_with_popup = compute_fast_play_target_for_ctx(ui.ctx(), &app, 42, false);
        });
        out.textures_delta.clear();
        assert_eq!(target_with_popup, None);
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            egui::Popup::close_all(ui.ctx());
        });
        out.textures_delta.clear();

        // A minimized viewport must also block Win32 fast-play.
        let mut raw_min = egui::RawInput::default();
        raw_min
            .viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .minimized = Some(true);
        let mut target_minimized = Some(target_normal.expect("normal target"));
        let mut out = ctx.run_ui(raw_min, |ui| {
            target_minimized = compute_fast_play_target_for_ctx(ui.ctx(), &app, 42, false);
        });
        out.textures_delta.clear();
        assert_eq!(target_minimized, None);
    }

    #[test]
    fn gpu_target_format_and_use_gpu_spectrum_preserved_across_attach_and_detach_audio() {
        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        app.shell.audio.use_gpu_spectrum = true;
        app.shell.audio.gpu_target_format = Some(wgpu::TextureFormat::Bgra8UnormSrgb);

        let dir = std::env::temp_dir().join(format!("hlouis-gpu-fmt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let wav_path = dir.join("tiny.wav");
        // Minimal valid 44-byte header + 8 bytes (4 stereo 16-bit frames) PCM WAV.
        let mut wav = Vec::with_capacity(52);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&44u32.to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&2u16.to_le_bytes()); // channels
        wav.extend_from_slice(&48_000u32.to_le_bytes());
        wav.extend_from_slice(&(48_000u32 * 4).to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&8u32.to_le_bytes());
        wav.extend_from_slice(&[0u8; 8]);
        std::fs::write(&wav_path, &wav).expect("write wav");

        app.open_wav_audio(&wav_path).expect("open wav");
        assert!(app.shell.audio.use_gpu_spectrum);
        assert_eq!(
            app.shell.audio.gpu_target_format,
            Some(wgpu::TextureFormat::Bgra8UnormSrgb)
        );

        app.shell.detach_audio();
        assert!(app.shell.audio.use_gpu_spectrum);
        assert_eq!(
            app.shell.audio.gpu_target_format,
            Some(wgpu::TextureFormat::Bgra8UnormSrgb)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn make_test_shell(files: Vec<PathBuf>) -> (EditorShell, log_window::RingLogBuffer) {
        let ring = log_window::RingLogBuffer::new(128);
        let shell = EditorShell::new(EditorShellConfig {
            files,
            gpu: None,
            gpu_error_flag: None,
            os_is_dark: false,
            preloaded_settings: None,
            normal_rect: win32_window::NormalWindowRect {
                x: 100.0,
                y: 100.0,
                width: 1000.0,
                height: 700.0,
            },
            initial_maximized: false,
            ring_log: ring.clone(),
            initial_hwnd: 0,
        });
        (shell, ring)
    }

    #[test]
    fn w14_panic_recovery_saves_dirty_main_and_second_sub_ass_files() {
        let dir = std::env::temp_dir().join(format!("hlouis-crash-rec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");

        let (mut shell, _) = make_test_shell(Vec::new());
        shell.app.autosave_cfg.autosave_dir = dir.clone();
        shell.app.shell.script_name = "episode_01.ass".to_owned();

        // Make main document dirty via a real EditCommand.
        let before = shell
            .app
            .shell
            .doc
            .script()
            .events()
            .next()
            .expect("default event")
            .text()
            .to_owned();
        shell
            .app
            .shell
            .doc
            .commit(
                "crash test edit",
                ass_core::EditCommand::ModifyEventText {
                    index: 0,
                    before,
                    after: "Main unsaved line".to_owned(),
                },
                document::CommitType::TEXT,
            )
            .expect("commit main");

        // Attach a dirty Editable second_sub as well.
        let mut sec_script = ScriptFile::new_default();
        sec_script
            .ensure_events_section_mut()
            .push_event(ass_core::AssEvent::dialogue(
                ass_core::AssTime::ZERO,
                ass_core::AssTime::from_cs(200),
                "Second unsaved line",
            ));
        shell.app.open_second_subtitle_script(
            sec_script,
            Some(dir.join("notes_vi.ass")),
            second_sub::SecondSubFormat::Ass,
        );
        shell
            .app
            .set_second_subtitle_mode(second_sub::SecondSubMode::Editable);
        if let Some(ref mut sec) = shell.app.second_sub {
            sec.doc
                .commit(
                    "second edit",
                    ass_core::EditCommand::ModifyEventText {
                        index: 0,
                        before: "Second unsaved line".to_owned(),
                        after: "Second recovered line".to_owned(),
                    },
                    document::CommitType::TEXT,
                )
                .expect("commit second");
        }

        // Simulate catching an unwind inside EditorShell::ui.
        let ctx = egui::Context::default();
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> ! {
            panic!("simulated UI panic");
        }));
        let err = caught.expect_err("must unwind");
        let Some(CrashRecovery::Saved(saved)) = shell.handle_ui_panic(&ctx, &*err, false) else {
            panic!("expected both recovery files to be saved");
        };
        assert!(shell.crashed);
        assert_eq!(saved.len(), 2, "must save both dirty main and second_sub");
        for path in &saved {
            let name = path.file_name().and_then(|n| n.to_str()).expect("filename");
            assert!(
                name.ends_with("-CRASH-RECOVERY.ass"),
                "unexpected recovery filename: {name}"
            );
            let raw = std::fs::read_to_string(path).expect("read recovery");
            let parsed = ass_core::parse_ass(&raw).value;
            assert!(parsed.events().count() >= 1);
        }
        let main_raw = std::fs::read_to_string(&saved[0]).expect("read main recovery");
        assert!(main_raw.contains("Main unsaved line"));
        let sec_raw = std::fs::read_to_string(&saved[1]).expect("read second recovery");
        assert!(sec_raw.contains("Second recovered line"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn w14_wgpu_texture_limit_and_tracing_ring_layer() {
        assert_eq!(requested_max_texture_dimension_2d(8_192), 8_192);
        assert_eq!(requested_max_texture_dimension_2d(16_384), 16_384);
        assert_eq!(requested_max_texture_dimension_2d(32_768), 16_384);
        assert!(requested_max_texture_dimension_2d(16_384) >= 8_194);

        let ring = log_window::RingLogBuffer::new(64);
        let sub =
            tracing_subscriber::registry().with(log_window::TracingRingLayer::new(ring.clone()));
        tracing::subscriber::with_default(sub, || {
            tracing::error!(target: "wgpu", "test error event");
            tracing::warn!(target: "media", "test warn event");
        });
        let entries = ring.snapshot_filtered(log_window::LogLevel::Warn, "", "");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].level, log_window::LogLevel::Error);
        assert!(entries[0].message.contains("test error event"));
        assert_eq!(entries[1].level, log_window::LogLevel::Warn);
        assert!(entries[1].message.contains("test warn event"));
    }

    #[test]
    fn w14_hdr_sync_plan_lowers_for_overlays_and_tracks_detached_video_hwnd() {
        let mut app = EditorApp::new(EditorApp::default_untitled_script());
        app.shell.video.last_video_rect =
            egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(640.0, 360.0));
        app.shell.video.last_canvas_rect =
            egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(640.0, 360.0));

        // Normal docked playback: not blocked.
        let p_ok = compute_hdr_sync_plan(&app, 101, false, false, 1.0);
        assert!(!p_ok.overlay_blocked);
        assert_eq!(p_ok.target_hwnd, 101);
        assert!(p_ok.rect_px.is_some());

        // Overscan mask active -> lowers HDR child.
        app.shell.video.show_overscan = true;
        assert!(compute_hdr_sync_plan(&app, 101, false, false, 1.0).overlay_blocked);
        app.shell.video.show_overscan = false;

        // Grid/safe guides active -> lowers HDR child.
        app.shell.video.guide_mode = ui_video::VideoGuideMode::SafeTitle;
        assert!(compute_hdr_sync_plan(&app, 101, false, false, 1.0).overlay_blocked);
        app.shell.video.guide_mode = ui_video::VideoGuideMode::None;

        // Sign tracker quad overlay active -> lowers HDR child.
        app.shell.video.tracker_overlay = Some(ui_video::TrackerQuadOverlay {
            quad: [[0.0, 0.0], [100.0, 0.0], [100.0, 100.0], [0.0, 100.0]],
            confidence_tier: Some(0),
        });
        assert!(compute_hdr_sync_plan(&app, 101, false, false, 1.0).overlay_blocked);
        app.shell.video.tracker_overlay = None;

        // Detached video uses detached HWND cleanly (allowed when non-zero, blocked when zero).
        app.shell.layout_state.detached_video.detached = true;
        let p_det_ok = compute_hdr_sync_plan(&app, 202, false, false, 1.5);
        assert!(!p_det_ok.overlay_blocked);
        assert_eq!(p_det_ok.target_hwnd, 202);
        assert!(compute_hdr_sync_plan(&app, 0, false, false, 1.5).overlay_blocked);
    }

    #[test]
    fn w14_startup_phase_skips_duplicate_recovery_when_cli_opens_subtitle_on_frame_0() {
        let dir = std::env::temp_dir().join(format!("hlouis-startup-phase-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let ass_path = dir.join("cli_sub.ass");
        std::fs::write(
            &ass_path,
            "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,CLI line\n",
        )
        .expect("write ass");

        let ctx = egui::Context::default();
        // With CLI subtitle: Frame 0 jumps directly to RecoveryChecked (no duplicate Frame 1 scan).
        let (mut shell_cli, _) = make_test_shell(vec![ass_path]);
        shell_cli.app.autosave_cfg.autosave_dir = dir.join("autosave");
        assert_eq!(shell_cli.startup_phase, StartupPhase::Pending);
        shell_cli.advance_startup_phase(&ctx);
        assert_eq!(shell_cli.startup_phase, StartupPhase::RecoveryChecked);
        assert!(shell_cli.app.current_path.is_some());

        // Without CLI files: Pending -> FirstFrameRendered -> RecoveryChecked.
        let (mut shell_empty, _) = make_test_shell(Vec::new());
        shell_empty.app.autosave_cfg.autosave_dir = dir.join("autosave2");
        shell_empty.advance_startup_phase(&ctx);
        assert_eq!(shell_empty.startup_phase, StartupPhase::FirstFrameRendered);
        shell_empty.advance_startup_phase(&ctx);
        assert_eq!(shell_empty.startup_phase, StartupPhase::RecoveryChecked);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn w14_on_exit_teardown_stops_and_drops_audio_cleanly() {
        let (mut shell, _) = make_test_shell(Vec::new());
        let dir = std::env::temp_dir().join(format!("hlouis-exit-order-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let wav_path = dir.join("tiny.wav");
        let mut wav = Vec::with_capacity(52);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&44u32.to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&48_000u32.to_le_bytes());
        wav.extend_from_slice(&(48_000u32 * 4).to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&8u32.to_le_bytes());
        wav.extend_from_slice(&[0u8; 8]);
        std::fs::write(&wav_path, &wav).expect("write wav");

        shell.app.open_wav_audio(&wav_path).expect("open wav");
        shell.app.shell.audio.h_zoom = 2.5;
        assert!(shell.app.audio.is_some());

        shell.on_exit_inner();
        assert!(shell.app.audio.is_none());
        assert_eq!(shell.app.shell.audio.h_zoom, 2.5);
        assert!(shell.last_fast_play_target.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn opus07_crash_recovery_preserves_pending_amend_and_namespaces_second_sub() {
        let dir = std::env::temp_dir().join(format!("hlouis-opus07-rec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");

        let (mut shell, _) = make_test_shell(Vec::new());
        shell.app.autosave_cfg.autosave_dir = dir.clone();
        shell.app.shell.script_name = "ep01_vi.ass".to_owned();
        shell
            .app
            .shell
            .doc
            .amend_text(0, "typing", "Unflushed panic line")
            .expect("amend");

        let mut sec_script = ScriptFile::new_default();
        sec_script
            .ensure_events_section_mut()
            .push_event(ass_core::AssEvent::dialogue(
                ass_core::AssTime::ZERO,
                ass_core::AssTime::from_cs(200),
                "Second initial",
            ));
        shell.app.open_second_subtitle_script(
            sec_script,
            Some(dir.join("completely_different_name.ass")),
            second_sub::SecondSubFormat::Ass,
        );
        shell
            .app
            .set_second_subtitle_mode(second_sub::SecondSubMode::Editable);
        if let Some(ref mut sec) = shell.app.second_sub {
            sec.doc
                .amend_text(0, "typing", "Unflushed second line")
                .expect("amend second");
        }

        let ctx = egui::Context::default();
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> ! {
            panic!("boom");
        }));
        let err = caught.expect_err("must unwind");
        let Some(CrashRecovery::Saved(saved)) = shell.handle_ui_panic(&ctx, &*err, false) else {
            panic!("expected both recovery files to be saved");
        };
        assert_eq!(saved.len(), 2);

        let main_name = saved[0].file_name().unwrap().to_str().unwrap();
        let sec_name = saved[1].file_name().unwrap().to_str().unwrap();
        assert!(!autosave::is_second_sub_autosave_filename(main_name));
        assert!(autosave::is_second_sub_autosave_filename(sec_name));

        let main_raw = std::fs::read_to_string(&saved[0]).expect("read main");
        let sec_raw = std::fs::read_to_string(&saved[1]).expect("read second");
        assert!(main_raw.contains("Unflushed panic line"));
        assert!(sec_raw.contains("Unflushed second line"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn opus03_cli_path_sort_rank_places_media_first_subs_second_and_aux_last() {
        let dir = std::env::temp_dir().join(format!("hlouis-opus03-cli-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let kf = dir.join("ep01_kf.txt");
        let tc = dir.join("ep01_tc.txt");
        let sub_txt = dir.join("transcript.txt");
        std::fs::write(&kf, "# keyframe format v1\nfps 23.976\n0\n").unwrap();
        std::fs::write(&tc, "# timestamp format v2\n0\n42\n").unwrap();
        std::fs::write(&sub_txt, "Actor: Hello\n").unwrap();

        let mkv = dir.join("ep01.mkv");
        let ass = dir.join("ep01.ass");
        assert_eq!(cli_path_sort_rank(&mkv), 0);
        assert_eq!(cli_path_sort_rank(&ass), 1);
        assert_eq!(cli_path_sort_rank(&sub_txt), 1);
        assert_eq!(cli_path_sort_rank(&kf), 2);
        assert_eq!(cli_path_sort_rank(&tc), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn w19_initial_minimum_uses_destination_work_area_not_saved_width_or_primary_dpi() {
        let primary = win32_window::WorkArea {
            x: 0.0,
            y: 0.0,
            width: 3840.0,
            height: 2080.0,
            scale: 2.0,
        };
        let other = win32_window::WorkArea {
            x: 3840.0,
            ..Default::default()
        };
        let normal = win32_window::NormalWindowRect {
            x: 4000.0,
            y: 150.0,
            width: 1200.0,
            height: 700.0,
        };
        let (scale, size, min) = initial_viewport_metrics(normal, &[primary, other], primary);
        assert!((scale - 1.0).abs() < f32::EPSILON);
        assert_eq!(size, [1200.0, 700.0]);
        assert_eq!(min, [840.0, 520.0]);
        let tiny = win32_window::WorkArea {
            width: 1536.0,
            height: 960.0,
            scale: 2.0,
            ..other
        };
        let (_, size, min) = initial_viewport_metrics(normal, &[primary, tiny], primary);
        assert_eq!(min, [768.0, 480.0]);
        assert_eq!(size, min);
    }

    #[test]
    fn w19_native_detached_rect_stays_on_mixed_dpi_secondary() {
        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        let primary = win32_window::WorkArea::default();
        let secondary = win32_window::WorkArea {
            x: 1920.0,
            y: 0.0,
            width: 3840.0,
            height: 2080.0,
            scale: 2.0,
        };
        for x in [1920.0, -3840.0] {
            let secondary = win32_window::WorkArea { x, ..secondary };
            let saved = layout::DetachedVideoState {
                detached: true,
                x: if x < 0.0 { x + 50.0 } else { x + 2000.0 },
                y: 400.0,
                w: 1280.0,
                h: 720.0,
            };
            app.shell.layout_state.detached_video = saved;
            assert!(!clamp_detached_video_to_monitors(
                &mut app,
                &[primary, secondary],
                primary
            ));
            assert_eq!(app.shell.layout_state.detached_video, saved);
        }
    }

    #[test]
    fn opus36_clamp_detached_video_to_monitors_rescues_offscreen_window() {
        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        app.shell.layout_state.detached_video = layout::DetachedVideoState {
            detached: true,
            x: 5000.0,
            y: 3000.0,
            w: 800.0,
            h: 450.0,
        };
        let mon = win32_window::WorkArea {
            x: 0.0,
            y: 0.0,
            width: 1920.0,
            height: 1040.0,
            scale: 1.0,
        };
        assert!(clamp_detached_video_to_monitors(&mut app, &[mon], mon));
        let dv = app.shell.layout_state.detached_video;
        assert!(dv.x >= 0.0 && dv.x + dv.w <= 1920.0);
        assert!(dv.y >= 0.0 && dv.y + dv.h <= 1040.0);
        assert!(!clamp_detached_video_to_monitors(&mut app, &[mon], mon));
    }

    #[test]
    fn w19_n21_editor_shell_detached_numpad_tracker_cleans_up_on_redock_and_exit() {
        let (mut shell, _) = make_test_shell(Vec::new());
        shell.win32_hwnd = 1001;
        assert_eq!(
            shell.detached_numpad_subclass.sync(shell.win32_hwnd, 2002),
            (0, 2002)
        );
        assert_eq!(shell.detached_numpad_subclass.attached_hwnd(), 2002);
        // Main HWND is never subclassed as detached video.
        assert_eq!(
            shell
                .detached_numpad_subclass
                .sync(shell.win32_hwnd, shell.win32_hwnd),
            (2002, 0)
        );
        assert_eq!(shell.detached_numpad_subclass.attached_hwnd(), 0);
        assert_eq!(
            shell.detached_numpad_subclass.sync(shell.win32_hwnd, 3003),
            (0, 3003)
        );
        assert_eq!(shell.detached_numpad_subclass.take_attached(), 3003);
        assert_eq!(shell.detached_numpad_subclass.attached_hwnd(), 0);
    }

    #[test]
    fn file_new09_editor_shell_syncs_native_file_dialog_locale_at_startup_and_on_change() {
        let prev = app_native::NativeFileDialogs::is_locale_vi();
        let (mut shell, _) = make_test_shell(Vec::new());
        let expected_initial = app_core::dialogs_extra_bridge::is_shell_locale_vi(&shell.app);
        assert_eq!(app_native::NativeFileDialogs::is_locale_vi(), expected_initial);

        shell
            .app
            .execute_command("app/language")
            .expect("toggle app language");
        shell.sync_native_file_dialog_locale();
        assert_eq!(
            app_native::NativeFileDialogs::is_locale_vi(),
            !expected_initial
        );

        shell
            .app
            .execute_command("app/language")
            .expect("toggle app language back");
        shell.sync_native_file_dialog_locale();
        assert_eq!(
            app_native::NativeFileDialogs::is_locale_vi(),
            expected_initial
        );

        app_native::NativeFileDialogs::set_locale_vi(prev);
    }
}
