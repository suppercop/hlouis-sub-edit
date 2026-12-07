//! `hlouis-sub-edit`: the real subtitle editor. Opens a video and an `.ass` file (menus, drag
//! and drop or `hlouis-sub-edit.exe video.mkv subs.ass`) and edits them with libass-rendered
//! subtitles on the video, audio playback in sync (with pitch-preserving variable speed and
//! 10-band graphic EQ), waveform/spectrum, grid and edit box.

mod win32_window;

use app_core::EditorApp;
use app_native::{InstantClock, NativeAudioControl, native_editor_with_gpu_and_control};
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
                error: Some(format!("Settings could not be loaded: {e}")),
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
            error: Some(format!("Settings could not be loaded: {e}")),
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
            app.notify_error(err);
        }
        false
    }
}

struct EditorShellConfig {
    files: Vec<PathBuf>,
    gpu: Option<egui_wgpu::RenderState>,
    os_is_dark: bool,
    preloaded_settings: Option<PreloadedSettings>,
    normal_rect: win32_window::NormalWindowRect,
    initial_maximized: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartupPhase {
    Pending,
    FirstFrameRendered,
    RecoveryChecked,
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
    last_synced_speed_bits: u64,
    last_synced_volume_bits: u32,
    last_synced_eq_enabled: bool,
    last_synced_eq_bands: [f32; 10],
    last_synced_spatial_mode: settings::SpatialSoundMode,
    last_autosave_prefs: (bool, u64, usize, u32),
    win32_hwnd: isize,
    caption_attach_attempts: u8,
    normal_rect: win32_window::NormalWindowRect,
    initial_maximized: bool,
    last_modal_caption_state: Option<(bool, bool)>,
    last_fast_play_control_hwnd: isize,
    last_fast_play_target: Option<win32_window::FastPlayTargetConfig>,
    title_scratch: String,
    #[cfg(windows)]
    caption_galley_epoch: ui_theme::GalleyEpoch,
    #[cfg(windows)]
    caption_title_cache: Option<(
        String,
        egui::Color32,
        u32,
        u64,
        std::sync::Arc<egui::Galley>,
    )>,
}

impl EditorShell {
    fn new(cfg: EditorShellConfig) -> Self {
        let gpu_target_format = cfg.gpu.as_ref().map(|rs| rs.target_format);
        let (mut app, audio_ctrl, problems) =
            native_editor_with_gpu_and_control(EditorApp::default_untitled_script(), cfg.gpu);
        app.shell.system_is_dark = cfg.os_is_dark;
        app.shell.audio.use_gpu_spectrum = true;
        app.shell.audio.gpu_target_format = gpu_target_format;
        app.shell.enable_fast_startup_fonts();
        let first_run = cfg
            .preloaded_settings
            .is_some_and(|pre| apply_preloaded_startup_settings(&mut app, pre));
        if first_run {
            app.check_first_run_aegisub_import(None);
        }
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
        audio_ctrl.set_spatial_mode(app_native::spatial_mode_to_audio_out(spatial_mode));
        Self {
            app,
            audio_ctrl,
            clock: InstantClock::default(),
            startup: cfg.files,
            startup_phase: StartupPhase::Pending,
            last_titlebar_dark: None,
            titlebar_sync_frames: 0,
            last_title: String::new(),
            last_synced_speed_bits: speed.to_bits(),
            last_synced_volume_bits: volume.to_bits(),
            last_synced_eq_enabled: eq_enabled,
            last_synced_eq_bands: eq_bands,
            last_synced_spatial_mode: spatial_mode,
            last_autosave_prefs,
            win32_hwnd: 0,
            caption_attach_attempts: 0,
            normal_rect: cfg.normal_rect,
            initial_maximized: cfg.initial_maximized,
            last_modal_caption_state: None,
            last_fast_play_control_hwnd: 0,
            last_fast_play_target: None,
            title_scratch: String::with_capacity(64),
            #[cfg(windows)]
            caption_galley_epoch: ui_theme::GalleyEpoch::default(),
            #[cfg(windows)]
            caption_title_cache: None,
        }
    }

    fn ensure_win32_hwnd(&mut self, ctx: &egui::Context) {
        if self.win32_hwnd == 0 {
            let hwnd = win32_window::find_main_hwnd();
            if hwnd != 0 {
                self.win32_hwnd = hwnd;
                app_native::set_file_dialog_owner_hwnd(hwnd);
                win32_window::install_caption_subclass(hwnd);
                if self.initial_maximized {
                    win32_window::sanitize_maximized_normal_placement(hwnd, self.normal_rect);
                }
            } else if self.caption_attach_attempts < 5 {
                self.caption_attach_attempts = self.caption_attach_attempts.saturating_add(1);
                ctx.request_repaint();
            }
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

        if let Some(mode) = self.app.take_pending_spatial_mode() {
            self.last_synced_spatial_mode = mode;
            self.audio_ctrl
                .set_spatial_mode(app_native::spatial_mode_to_audio_out(mode));
        } else {
            let spatial_mode = self.app.shell.settings.audio.effective_spatial_mode();
            if spatial_mode != self.last_synced_spatial_mode {
                self.last_synced_spatial_mode = spatial_mode;
                self.audio_ctrl
                    .set_spatial_mode(app_native::spatial_mode_to_audio_out(spatial_mode));
            }
        }
    }

    fn capture_viewport_geometry(&mut self, ctx: &egui::Context) {
        let (inner, outer, maximized, minimized) = ctx.input(|i| {
            let vp = i.viewport();
            (
                vp.inner_rect,
                vp.outer_rect,
                vp.maximized.unwrap_or(false),
                vp.minimized.unwrap_or(false),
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
            if !rect.width().is_finite()
                || !rect.height().is_finite()
                || rect.width() < 200.0
                || rect.height() < 150.0
            {
                return;
            }
            if let Some(r) = outer
                && (!r.min.x.is_finite()
                    || !r.min.y.is_finite()
                    || r.min.x <= -30_000.0
                    || r.min.y <= -30_000.0)
            {
                return;
            }
            let pos = outer.map(|r| (r.min.x, r.min.y));
            self.app.capture_window_geometry(
                rect.width(),
                rect.height(),
                pos.map(|(x, _)| x),
                pos.map(|(_, y)| y),
                false,
            );
        }
    }

    fn sync_video_modes_and_hdr(&mut self, ctx: &egui::Context) {
        let hdr_mode = self.app.shell.settings.video.hdr_mode;
        let deint_mode = self.app.shell.settings.video.deinterlace_mode;
        self.app.video.set_hdr_display_mode(hdr_mode);
        self.app.video.set_deinterlace_mode(deint_mode);

        let minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        let popup_open = egui::Popup::is_any_open(ctx);
        let vs = &self.app.shell.video;
        let video_visible = self.app.shell.playback.is_some()
            && self.app.shell.layout_state.mode.shows_video()
            && !self.app.shell.layout_state.detached_video.detached;
        let visual_overlay_active = !matches!(vs.active_tool, ui_video::ActiveVisualTool::Cross)
            || vs.overlay.is_dragging()
            || vs.overlay.hover_script_pos.is_some()
            || vs.show_visual_help;
        let overlay_blocked = !video_visible
            || self.app.has_any_modal_open()
            || popup_open
            || visual_overlay_active
            || minimized;

        let video_rect = vs.last_video_rect;
        let visible_rect = video_rect.intersect(vs.last_canvas_rect);
        let (rect_px, uv_subrect) = if !overlay_blocked
            && video_rect.is_positive()
            && visible_rect.is_positive()
            && video_rect.width() > 0.0
            && video_rect.height() > 0.0
        {
            let px = win32_window::physical_rect_from_logical(visible_rect, ctx.pixels_per_point());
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

        self.app.video.sync_hdr_surface(
            self.win32_hwnd,
            rect_px,
            uv_subrect,
            rotation_flags,
            overlay_blocked,
            hdr_mode,
        );
    }
}

impl EditorShell {
    fn advance_startup_phase(&mut self, ctx: &egui::Context) {
        match self.startup_phase {
            StartupPhase::Pending => {
                self.startup_phase = StartupPhase::FirstFrameRendered;
                for p in std::mem::take(&mut self.startup) {
                    if let Err(e) = self.app.open_any(&p, ctx) {
                        self.app
                            .notify_error(format!("Cannot open {}: {e}", p.display()));
                    }
                }
                ctx.request_repaint();
            }
            StartupPhase::FirstFrameRendered => {
                self.startup_phase = StartupPhase::RecoveryChecked;
                let _ = self.app.check_crash_recovery();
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

    fn sync_autosave_and_chrome(
        &mut self,
        ctx: &egui::Context,
        initial_modal_open: bool,
        initial_is_dark: bool,
    ) {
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
        self.app.shell.window_title_into(&mut self.title_scratch);
        if self.title_scratch != self.last_title {
            self.last_title.clone_from(&self.title_scratch);
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(self.last_title.clone()));
        }
        self.ensure_win32_hwnd(ctx);
        let modal_open = self.app.has_any_modal_open();
        if self.win32_hwnd != 0 && self.last_modal_caption_state != Some((modal_open, is_dark)) {
            self.last_modal_caption_state = Some((modal_open, is_dark));
            win32_window::sync_modal_caption_state(self.win32_hwnd, modal_open, is_dark);
            if modal_open != initial_modal_open || is_dark != initial_is_dark {
                ctx.request_repaint();
            }
        }
        self.sync_fast_play_state(ctx, modal_open);
        self.sync_video_modes_and_hdr(ctx);
    }
}

impl eframe::App for EditorShell {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.advance_startup_phase(&ctx);
        if ctx.input(|i| i.viewport().close_requested()) && !self.app.request_close() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        }
        self.ensure_win32_hwnd(&ctx);
        let initial_is_dark = self.app.is_dark_theme();
        let initial_modal_open = self.app.has_any_modal_open();
        if self.win32_hwnd != 0
            && self.last_modal_caption_state != Some((initial_modal_open, initial_is_dark))
        {
            self.last_modal_caption_state = Some((initial_modal_open, initial_is_dark));
            win32_window::sync_modal_caption_state(
                self.win32_hwnd,
                initial_modal_open,
                initial_is_dark,
            );
        }
        #[cfg(windows)]
        {
            self.app.shell.window_title_into(&mut self.title_scratch);
            render_windows_caption_bar(
                ui,
                &self.app,
                self.title_scratch.as_str(),
                &mut self.caption_galley_epoch,
                &mut self.caption_title_cache,
                self.win32_hwnd,
                self.normal_rect,
                self.initial_maximized,
                initial_modal_open,
                initial_is_dark,
            );
        }
        self.app.shell.audio.play_selection_rect = None;
        self.sync_audio_and_playback_speed();
        self.app.show(ui, &self.clock);
        self.fulfill_pending_editbox_clipboard(&ctx);
        // Re-sync immediately so hotkeys or EQ changes made during `show` apply this frame.
        self.sync_audio_and_playback_speed();
        self.capture_viewport_geometry(&ctx);
        self.sync_autosave_and_chrome(&ctx, initial_modal_open, initial_is_dark);
    }

    fn on_exit(&mut self) {
        self.app.video.sync_hdr_surface(
            0,
            None,
            [0.0, 0.0, 1.0, 1.0],
            0,
            true,
            self.app.shell.settings.video.hdr_mode,
        );
        self.last_fast_play_target = None;
        win32_window::sync_fast_play_target(None);
        win32_window::set_fast_play_control(None);
        app_native::set_file_dialog_owner_hwnd(0);
        if self.win32_hwnd != 0 {
            win32_window::sync_modal_caption_state(
                self.win32_hwnd,
                false,
                self.app.is_dark_theme(),
            );
        }
        self.app.flush_ui_state_save();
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

#[cfg(windows)]
#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
fn render_windows_caption_bar(
    ui: &mut egui::Ui,
    app: &EditorApp,
    title_text: &str,
    caption_galley_epoch: &mut ui_theme::GalleyEpoch,
    caption_title_cache: &mut Option<(
        String,
        egui::Color32,
        u32,
        u64,
        std::sync::Arc<egui::Galley>,
    )>,
    win32_hwnd: isize,
    normal_rect: win32_window::NormalWindowRect,
    initial_maximized: bool,
    modal_open: bool,
    is_dark: bool,
) {
    let ctx = ui.ctx().clone();
    let pal = app.shell.theme.palette();
    let bg = egui::Color32::from_rgba_unmultiplied(
        pal.menu_bg.r,
        pal.menu_bg.g,
        pal.menu_bg.b,
        pal.menu_bg.a,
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
    let accent = egui::Color32::from_rgba_unmultiplied(
        pal.focus_ring.r,
        pal.focus_ring.g,
        pal.focus_ring.b,
        pal.focus_ring.a,
    );
    let is_maximized = if win32_hwnd != 0 {
        win32_window::is_window_maximized(win32_hwnd)
    } else {
        ctx.input(|i| i.viewport().maximized.unwrap_or(initial_maximized))
    };

    let is_vi = app
        .shell
        .settings
        .general
        .language
        .to_ascii_lowercase()
        .starts_with("vi");
    let min_label = if is_vi { "Thu nhỏ" } else { "Minimize" };
    let max_label = if is_maximized {
        if is_vi {
            "Khôi phục"
        } else {
            "Restore Down"
        }
    } else if is_vi {
        "Phóng to"
    } else {
        "Maximize"
    };
    let close_label = if is_vi { "Đóng cửa sổ" } else { "Close" };

    egui::Panel::top("hlouis_caption_bar")
        .exact_size(win32_window::CAPTION_HEIGHT_LOGICAL)
        .show_separator_line(false)
        .frame(egui::Frame::NONE.fill(bg).inner_margin(egui::Margin::ZERO))
        .show(ui, |ui| {
            let bar_rect = ui.max_rect();
            let ppp = ui.ctx().pixels_per_point().clamp(0.5, 16.0);
            let snap = |v: f32| (v * ppp).round() / ppp;
            let snap_half = |v: f32| ((v * ppp).floor() + 0.5) / ppp;
            let btn_w = win32_window::CAPTION_BUTTON_WIDTH_LOGICAL;
            let btn_h = win32_window::CAPTION_HEIGHT_LOGICAL;
            let buttons_left = (bar_rect.right() - 3.0 * btn_w).max(bar_rect.left());

            // Paint a crisp 1-physical-pixel bottom hairline separating caption from menu bar.
            let line_y = snap_half(bar_rect.bottom() - 1.0 / ppp);
            ui.painter().line_segment(
                [
                    egui::Pos2::new(bar_rect.left(), line_y),
                    egui::Pos2::new(bar_rect.right(), line_y),
                ],
                egui::Stroke::new(1.0 / ppp, border_col),
            );

            // Left app emblem + window title (dimmed when modal is open).
            let emblem_size = 14.0_f32;
            let emblem_rect = egui::Rect::from_center_size(
                egui::Pos2::new(
                    snap(bar_rect.left() + 10.0 + emblem_size * 0.5),
                    snap(bar_rect.center().y),
                ),
                egui::Vec2::splat(emblem_size),
            );
            let emblem_fill = if modal_open { text_disabled } else { accent };
            ui.painter()
                .rect_filled(emblem_rect, egui::CornerRadius::same(3), emblem_fill);
            let emblem_left = emblem_rect.left() + 3.0;
            let emblem_right = emblem_rect.right() - 3.0;
            let top_line_y = snap_half(emblem_rect.center().y - 1.5);
            let bot_line_y = snap_half(emblem_rect.center().y + 2.0);
            ui.painter().line_segment(
                [
                    egui::Pos2::new(emblem_left, top_line_y),
                    egui::Pos2::new(emblem_right, top_line_y),
                ],
                egui::Stroke::new(1.5, bg),
            );
            ui.painter().line_segment(
                [
                    egui::Pos2::new(emblem_left, bot_line_y),
                    egui::Pos2::new(emblem_right - 2.0, bot_line_y),
                ],
                egui::Stroke::new(1.5, bg),
            );

            let title_fg = if modal_open {
                text_disabled
            } else {
                text_primary
            };
            let title_font = egui::TextStyle::Body.resolve(ui.style());
            let title_font_bits = title_font.size.to_bits();
            let epoch = caption_galley_epoch.sync(ui.ctx());
            let title_galley = match caption_title_cache {
                Some((cached_text, cached_fg, cached_fsize, cached_epoch, cached_galley))
                    if cached_text == title_text
                        && *cached_fg == title_fg
                        && *cached_fsize == title_font_bits
                        && *cached_epoch == epoch =>
                {
                    std::sync::Arc::clone(cached_galley)
                }
                slot => {
                    let g = ui.fonts_mut(|f| {
                        f.layout_no_wrap(title_text.to_owned(), title_font, title_fg)
                    });
                    if let Some((
                        cached_text,
                        cached_fg,
                        cached_fsize,
                        cached_epoch,
                        cached_galley,
                    )) = slot
                    {
                        cached_text.clear();
                        cached_text.push_str(title_text);
                        *cached_fg = title_fg;
                        *cached_fsize = title_font_bits;
                        *cached_epoch = epoch;
                        *cached_galley = std::sync::Arc::clone(&g);
                    } else {
                        *slot = Some((
                            title_text.to_owned(),
                            title_fg,
                            title_font_bits,
                            epoch,
                            std::sync::Arc::clone(&g),
                        ));
                    }
                    g
                }
            };
            let title_left = emblem_rect.right() + 8.0;
            let title_right = (buttons_left - 8.0).max(title_left);
            let title_clip = egui::Rect::from_min_max(
                egui::Pos2::new(title_left, bar_rect.top()),
                egui::Pos2::new(title_right, bar_rect.bottom()),
            );
            let text_y = bar_rect.center().y - title_galley.size().y * 0.5;
            ui.painter().with_clip_rect(title_clip).galley(
                egui::Pos2::new(title_left, text_y),
                title_galley,
                title_fg,
            );

            // Right-aligned 3 caption buttons: Minimize (—), Maximize/Restore (□/❐), Close (✕).
            let sense = if modal_open {
                egui::Sense::hover()
            } else {
                egui::Sense::click()
            };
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
                let resp = ui.interact(btn_rect, ui.make_persistent_id(id_tag), sense);
                resp.widget_info(|| {
                    egui::WidgetInfo::labeled(egui::Role::Button, !modal_open, label)
                });
                let hovered = !modal_open && resp.hovered();
                let pressed = !modal_open && resp.is_pointer_button_down_on();
                if resp.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::Default);
                }

                let colors = win32_window::caption_button_colors(
                    kind,
                    is_dark,
                    win32_window::CaptionInteraction::from_flags(modal_open, hovered, pressed),
                    text_primary,
                    text_disabled,
                );
                let painter = ui.painter();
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

                if !modal_open && resp.clicked() {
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
    let mut preloaded_settings = settings_file_path().map(preload_startup_settings);
    let (os_is_dark, initial_dark) = match preloaded_settings
        .as_ref()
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

    let work_area = win32_window::primary_work_area();
    let monitors = win32_window::all_monitor_work_areas();
    let (normal_rect, initial_maximized) =
        if let Some(s) = preloaded_settings.as_mut().and_then(|p| p.loaded.as_mut()) {
            let normal = win32_window::sanitize_loaded_geometry_on_monitors(
                &mut s.ui_state,
                &monitors,
                work_area,
            );
            (normal, s.ui_state.window_maximized)
        } else {
            (win32_window::centered_normal_rect(work_area), true)
        };

    let min_w = 840.0_f32.min(normal_rect.width);
    let min_h = 520.0_f32.min(normal_rect.height);
    let viewport = egui::ViewportBuilder::default()
        .with_min_inner_size([min_w, min_h])
        .with_drag_and_drop(true)
        .with_title(app_title.clone())
        .with_inner_size([normal_rect.width, normal_rect.height])
        .with_position([normal_rect.x, normal_rect.y])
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
            Ok(Box::new(EditorShell::new(EditorShellConfig {
                files,
                gpu,
                os_is_dark,
                preloaded_settings,
                normal_rect,
                initial_maximized,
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
        let close_center = egui::Pos2::new(1000.0 - 23.0, 15.0);
        let min_center = egui::Pos2::new(1000.0 - 115.0, 15.0);
        let normal = win32_window::NormalWindowRect {
            x: 100.0,
            y: 100.0,
            width: 1000.0,
            height: 700.0,
        };

        let mut caption_epoch = ui_theme::GalleyEpoch::default();
        let mut caption_cache = None;
        let mut run_bar = |events: Vec<egui::Event>, modal_open: bool| -> egui::FullOutput {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| {
                    render_windows_caption_bar(
                        ui,
                        &app,
                        "hlouis-sub-edit",
                        &mut caption_epoch,
                        &mut caption_cache,
                        0,
                        normal,
                        false,
                        modal_open,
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
        let mut caption_cache: Option<(
            String,
            egui::Color32,
            u32,
            u64,
            std::sync::Arc<egui::Galley>,
        )> = None;

        for _ in 0..2 {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    render_windows_caption_bar(
                        ui,
                        &app,
                        "Untitled - hlouis-sub-edit",
                        &mut caption_epoch,
                        &mut caption_cache,
                        0,
                        normal,
                        false,
                        false,
                        false,
                    );
                },
            );
            out.textures_delta.clear();
        }
        let g1 = std::sync::Arc::clone(&caption_cache.as_ref().expect("populated cache").4);
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                render_windows_caption_bar(
                    ui,
                    &app,
                    "Untitled - hlouis-sub-edit",
                    &mut caption_epoch,
                    &mut caption_cache,
                    0,
                    normal,
                    false,
                    false,
                    false,
                );
            },
        );
        out.textures_delta.clear();
        let g2 = &caption_cache.as_ref().expect("populated cache").4;
        assert!(
            std::sync::Arc::ptr_eq(&g1, g2),
            "steady caption frame must reuse cached title Galley Arc"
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
}
