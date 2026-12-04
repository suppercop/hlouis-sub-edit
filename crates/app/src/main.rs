//! `hlouis-sub-edit`: the real subtitle editor. Opens a video and an `.ass` file (menus, drag
//! and drop or `hlouis-sub-edit.exe video.mkv subs.ass`) and edits them with libass-rendered
//! subtitles on the video, audio playback in sync (with pitch-preserving variable speed and
//! 10-band graphic EQ), waveform/spectrum, grid and edit box.

use app_core::EditorApp;
use app_native::{InstantClock, NativeAudioControl, native_editor_with_gpu_and_control};
use ass_core::ScriptFile;
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn settings_file_path() -> Option<PathBuf> {
    let base = std::env::var_os("APPDATA")
        .or_else(|| std::env::var_os("LOCALAPPDATA"))
        .or_else(|| std::env::var_os("USERPROFILE"))
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)?;
    Some(base.join("hlouis-sub-edit").join("editor-settings.json"))
}

fn detect_system_is_dark() -> bool {
    !matches!(dark_light::detect(), Ok(dark_light::Mode::Light))
}

fn load_startup_settings(app: &mut EditorApp, path: PathBuf) -> bool {
    match app.load_settings(&path) {
        Ok(()) => false,
        Err(app_core::AppError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            app.settings_path = Some(path);
            true
        }
        Err(e) => {
            app.notify_error(format!("Settings could not be loaded: {e}"));
            false
        }
    }
}

struct EditorShell {
    app: EditorApp,
    audio_ctrl: NativeAudioControl,
    clock: InstantClock,
    startup: Vec<PathBuf>,
    startup_done: bool,
    last_titlebar_dark: Option<bool>,
    titlebar_sync_frames: u8,
    last_title: String,
    last_synced_speed_bits: u64,
    last_synced_volume_bits: u32,
    last_synced_eq_enabled: bool,
    last_synced_eq_bands: [f32; 10],
    last_autosave_prefs: (bool, u64, usize, u32),
}

impl EditorShell {
    fn new(files: Vec<PathBuf>, gpu: Option<egui_wgpu::RenderState>) -> Self {
        let (mut app, audio_ctrl, problems) =
            native_editor_with_gpu_and_control(ScriptFile::new_default(), gpu);
        app.shell.system_is_dark = detect_system_is_dark();
        app.shell.audio.use_gpu_spectrum = true;
        let first_run =
            settings_file_path().is_some_and(|path| load_startup_settings(&mut app, path));
        if first_run {
            app.check_first_run_aegisub_import(None);
        }
        for p in problems {
            app.notify_error(p);
        }
        let speed = playback::snap_playback_speed(app.shell.settings.playback_speed);
        let volume = app.shell.audio.volume;
        let eq_enabled = app.shell.settings.audio_eq_enabled;
        let eq_bands = app.shell.settings.audio_eq_bands_db;
        let last_autosave_prefs = (
            app.shell.settings.autosave.enabled,
            app.shell.settings.autosave.interval_seconds,
            app.shell.settings.autosave.keep_count,
            app.shell.settings.autosave.max_age_days,
        );
        app.shell.sync_autosave_interval_from_settings();
        audio_ctrl.set_playback_speed(speed);
        audio_ctrl.set_volume(volume);
        audio_ctrl.set_eq(eq_enabled, eq_bands);
        Self {
            app,
            audio_ctrl,
            clock: InstantClock::default(),
            startup: files,
            startup_done: false,
            last_titlebar_dark: None,
            titlebar_sync_frames: 0,
            last_title: String::new(),
            last_synced_speed_bits: speed.to_bits(),
            last_synced_volume_bits: volume.to_bits(),
            last_synced_eq_enabled: eq_enabled,
            last_synced_eq_bands: eq_bands,
            last_autosave_prefs,
        }
    }

    fn sync_audio_and_playback_speed(&mut self) {
        let speed = playback::snap_playback_speed(self.app.shell.settings.playback_speed);
        let speed_bits = speed.to_bits();
        if speed_bits != self.last_synced_speed_bits {
            self.last_synced_speed_bits = speed_bits;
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
        if volume_bits != self.last_synced_volume_bits {
            self.last_synced_volume_bits = volume_bits;
            self.audio_ctrl.set_volume(volume);
        }

        let eq_enabled = self.app.shell.settings.audio_eq_enabled;
        let eq_bands = self.app.shell.settings.audio_eq_bands_db;
        // Bitwise compare (like volume above): exact change detection, NaN-safe.
        if eq_enabled != self.last_synced_eq_enabled
            || eq_bands.map(f32::to_bits) != self.last_synced_eq_bands.map(f32::to_bits)
        {
            self.last_synced_eq_enabled = eq_enabled;
            self.last_synced_eq_bands = eq_bands;
            self.audio_ctrl.set_eq(eq_enabled, eq_bands);
        }
    }

    fn capture_viewport_geometry(&mut self, ctx: &egui::Context) {
        let (inner, outer, maximized) = ctx.input(|i| {
            let vp = i.viewport();
            (vp.inner_rect, vp.outer_rect, vp.maximized.unwrap_or(false))
        });
        if let Some(rect) = inner {
            let pos = outer.map(|r| (r.min.x, r.min.y));
            self.app.capture_window_geometry(
                rect.width(),
                rect.height(),
                pos.map(|(x, _)| x),
                pos.map(|(_, y)| y),
                maximized,
            );
        }
    }
}

impl eframe::App for EditorShell {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if !self.startup_done {
            self.startup_done = true;
            for p in std::mem::take(&mut self.startup) {
                if let Err(e) = self.app.open_any(&p, &ctx) {
                    self.app
                        .notify_error(format!("Cannot open {}: {e}", p.display()));
                }
            }
            let _ = self.app.check_crash_recovery();
        }
        if ctx.input(|i| i.viewport().close_requested()) && !self.app.request_close() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        }
        self.sync_audio_and_playback_speed();
        self.app.show(ui, &self.clock);
        // Re-sync immediately so hotkeys or EQ changes made during `show` apply this frame.
        self.sync_audio_and_playback_speed();
        self.capture_viewport_geometry(&ctx);

        let cur_autosave = (
            self.app.shell.settings.autosave.enabled,
            self.app.shell.settings.autosave.interval_seconds,
            self.app.shell.settings.autosave.keep_count,
            self.app.shell.settings.autosave.max_age_days,
        );
        if cur_autosave != self.last_autosave_prefs {
            self.last_autosave_prefs = cur_autosave;
            self.app.shell.sync_autosave_interval_from_settings();
        }
        let now = playback::Clock::now_ns(&self.clock);
        if let Err(e) = self.app.poll_autosave(now) {
            self.app.notify_error(format!("Autosave failed: {e}"));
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
        let title = self.app.shell.window_title();
        if title != self.last_title {
            self.last_title.clone_from(&title);
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));
        }
    }

    fn on_exit(&mut self) {
        self.app.flush_ui_state_save();
    }
}

fn wgpu_options() -> eframe::egui_wgpu::WgpuConfiguration {
    let mut wgpu_options = eframe::egui_wgpu::WgpuConfiguration::default();
    if let eframe::egui_wgpu::WgpuSetup::CreateNew(ref mut setup) = wgpu_options.wgpu_setup {
        if std::env::var_os("WGPU_BACKEND").is_none() {
            setup.instance_descriptor.backends = wgpu::Backends::DX12 | wgpu::Backends::GL;
        }
        if std::env::var_os("WGPU_POWER_PREF").is_none() {
            setup.power_preference = wgpu::PowerPreference::LowPower;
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
                    max_texture_dimension_2d: 8192,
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
                println!(
                    "Usage: hlouis-sub-edit [OPTIONS] [FILES...]\n\n\
                     Opens any combination of video, audio, and subtitle (.ass/.ssa/.srt) files.\n\n\
                     Options:\n  \
                       -h, --help     Print this help message\n  \
                       -V, --version  Print version information"
                );
                return Ok(CliAction::ExitOk);
            }
            if s == "-V" || s == "--version" {
                println!("hlouis-sub-edit {}", env!("CARGO_PKG_VERSION"));
                return Ok(CliAction::ExitOk);
            }
            if s.starts_with('-') && s.len() > 1 {
                anyhow::bail!("unknown option '{s}' (use --help for usage)");
            }
        }
        files.push(PathBuf::from(raw));
    }
    // Media first, subtitles last so the video is already opening when the script loads.
    files.sort_by_key(|p| u8::from(!is_media(p)));
    Ok(CliAction::Run(files))
}

fn main() -> anyhow::Result<()> {
    if media::dispatch_verify_helper()? {
        return Ok(());
    }
    let files = match parse_cli_args()? {
        CliAction::Run(f) => f,
        CliAction::ExitOk => return Ok(()),
    };
    // Treat an unsupported QoS API as a scheduling hint failure. Startup can continue.
    let _ = media::set_current_process_high_qos();
    let _ = media::set_current_thread_eco_qos(false);

    let app_title = EditorApp::app_display_title();
    let os_is_dark = detect_system_is_dark();
    let loaded_settings = settings_file_path()
        .filter(|p| p.is_file())
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| settings::AppSettings::load_json_with_report(&s).ok())
        .map(|(s, _)| s);
    let initial_dark =
        loaded_settings
            .as_ref()
            .map_or(os_is_dark, |s| match s.appearance.theme_mode {
                settings::ThemeMode::Dark | settings::ThemeMode::EyeComfortDark => true,
                settings::ThemeMode::Light | settings::ThemeMode::EyeComfortLight => false,
                settings::ThemeMode::System => os_is_dark,
            });

    let mut viewport = egui::ViewportBuilder::default()
        .with_min_inner_size([840.0, 520.0])
        .with_drag_and_drop(true)
        .with_title(app_title.clone());
    let mut centered = true;
    if let Some(s) = &loaded_settings {
        let u = &s.ui_state;
        let w = u.window_width.unwrap_or(1400.0).max(840.0);
        let h = u.window_height.unwrap_or(860.0).max(520.0);
        viewport = viewport.with_inner_size([w, h]);
        if let (Some(x), Some(y)) = (u.window_x, u.window_y) {
            viewport = viewport.with_position([x, y]);
            centered = false;
        }
        viewport = viewport.with_maximized(u.window_maximized);
    } else {
        viewport = viewport
            .with_inner_size([1400.0, 860.0])
            .with_maximized(true);
    }

    let native_options = eframe::NativeOptions {
        viewport,
        centered,
        renderer: eframe::Renderer::Wgpu,
        wgpu_options: wgpu_options(),
        ..Default::default()
    };
    eframe::run_native(
        &app_title,
        native_options,
        Box::new(move |cc| {
            // Title bar theme on the very first frame (light theme started with a black title bar).
            cc.egui_ctx
                .send_viewport_cmd(egui::ViewportCommand::SetTheme(if initial_dark {
                    egui::SystemTheme::Dark
                } else {
                    egui::SystemTheme::Light
                }));
            let gpu = if std::env::var_os("HLOUIS_SOFTWARE_VIDEO").is_some() {
                None
            } else {
                cc.wgpu_render_state.clone()
            };
            Ok(Box::new(EditorShell::new(files, gpu)))
        }),
    )
    .map_err(|e| anyhow::anyhow!("eframe failed: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_load_failure_leaves_settings_unbound() {
        let dir =
            std::env::temp_dir().join(format!("hlouis-editor-settings-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut app = EditorApp::new(ScriptFile::new_default());
        assert!(!load_startup_settings(&mut app, dir.clone()));
        assert!(app.settings_path.is_none());
        assert!(app.notice.is_some());
        let absent = dir.join("editor-settings.json");
        assert!(load_startup_settings(&mut app, absent.clone()));
        assert_eq!(app.settings_path, Some(absent));
        std::fs::remove_dir(dir).unwrap();
    }
}
