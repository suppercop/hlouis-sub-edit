//! `hlouis-sub-edit`: the real subtitle editor. Opens a video and an `.ass` file (menus, drag
//! and drop or `hlouis-sub-edit.exe video.mkv subs.ass`) and edits them with libass-rendered
//! subtitles on the video, audio playback in sync, waveform/spectrum, grid and edit box.

use app_core::EditorApp;
use app_native::{InstantClock, native_editor_with_gpu};
use ass_core::ScriptFile;
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn settings_file_path() -> Option<PathBuf> {
    let base = std::env::var_os("APPDATA")
        .or_else(|| std::env::var_os("LOCALAPPDATA"))
        .map(PathBuf::from)?;
    Some(base.join("hlouis-sub-edit").join("editor-settings.json"))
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
    clock: InstantClock,
    startup: Vec<PathBuf>,
    startup_done: bool,
    last_titlebar_dark: Option<bool>,
    titlebar_sync_frames: u8,
    last_title: String,
}

impl EditorShell {
    fn new(files: Vec<PathBuf>, gpu: Option<egui_wgpu::RenderState>) -> Self {
        let (mut app, problems) = native_editor_with_gpu(ScriptFile::new_default(), gpu);
        app.new_script();
        app.shell.audio.use_gpu_spectrum = true;
        let first_run =
            settings_file_path().is_none_or(|path| load_startup_settings(&mut app, path));
        if first_run {
            app.check_first_run_aegisub_import(None);
        }
        for p in problems {
            app.notify_error(p);
        }
        let _ = app.check_crash_recovery();
        Self {
            app,
            clock: InstantClock::default(),
            startup: files,
            startup_done: false,
            last_titlebar_dark: None,
            titlebar_sync_frames: 0,
            last_title: String::new(),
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
        }
        if ctx.input(|i| i.viewport().close_requested()) && !self.app.request_close() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        }
        self.app.show(ui, &self.clock);
        let now = playback::Clock::now_ns(&self.clock);
        if let Err(e) = self.app.poll_autosave(now) {
            self.app.notify_error(format!("Autosave failed: {e}"));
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
            setup.instance_descriptor.backends = wgpu::Backends::DX12;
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

fn main() -> anyhow::Result<()> {
    if media::dispatch_verify_helper()? {
        return Ok(());
    }
    // Treat an unsupported QoS API as a scheduling hint failure. Startup can continue.
    let _ = media::set_current_process_high_qos();
    let _ = media::set_current_thread_eco_qos(false);
    // Command line: any mix of video / audio / subtitle paths; media first, subtitles last so the
    // video is already opening when the script loads.
    let mut files: Vec<PathBuf> = std::env::args_os()
        .skip(1)
        .map(PathBuf::from)
        .filter(|p| !p.to_string_lossy().starts_with("--"))
        .collect();
    files.sort_by_key(|p| u8::from(!is_media(p)));
    let app_title = EditorApp::app_display_title();
    let initial_dark = settings_file_path()
        .filter(|p| p.is_file())
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| settings::AppSettings::load_json_with_report(&s).ok())
        .is_some_and(|(s, _)| matches!(s.appearance.theme_mode, settings::ThemeMode::Dark));
    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1400.0, 860.0])
            .with_min_inner_size([840.0, 520.0])
            .with_drag_and_drop(true)
            .with_maximized(true)
            .with_title(app_title.clone()),
        centered: true,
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
