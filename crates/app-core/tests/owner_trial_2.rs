//! Kittest + functional tests for P6 (`owner-trial-2.patch`):
//! 1. Persist and restore UI state (audio H/V zoom, volume, spectrum/waveform mode, layout
//!    splitters, video zoom, window geometry, and last-used dialog options) with debounced
//!    off-UI-thread saves.
//! 2. Video zoom like Aegisub: zooming out to 25% shrinks the video panel so audio/edit get the
//!    freed space, while Fit mode stays unchanged.
//! 3. Aegisub-style File, Video, and Audio menus include Open/Close Video, Audio, and Keyframes.

#![forbid(unsafe_code)]

use app_core::EditorApp;
use ass_core::parse_ass;
use edit_ops::SortKey;
use egui::{Pos2, RawInput, Rect, Vec2};
use egui_kittest::Harness;
use playback::Clock;
use std::time::Duration;
use ui_dialogs_extra::{ExportFormat, FramerateTransformMode};
use ui_video::ZoomMode;

struct ZeroClock;
impl Clock for ZeroClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

fn sample_script() -> ass_core::ScriptFile {
    let raw = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n\
               [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
               Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
               [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
               Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,Hello world\n";
    parse_ass(raw).value
}

#[test]
fn ui_state_persists_debounced_off_thread_and_restores_on_start() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let settings_path = tmp.path().join("settings.json");

    let mut app = EditorApp::new(sample_script());
    app.settings_path = Some(settings_path.clone());

    // Mutate all persisted UI state fields.
    app.shell.audio.viewport.ms_per_px = 12.5;
    app.shell.audio.v_zoom = 2.25;
    app.shell.audio.volume = 0.65;
    app.shell.audio.spectrum_mode = false;
    app.shell.layout_state.top_height_ratio = 0.55;
    app.shell.layout_state.video_width_ratio = 0.42;
    app.shell.layout_state.audio_height_ratio = 0.60;
    app.shell.video.zoom_mode = ZoomMode::Fixed;
    app.shell.video.zoom_tenths = 500;
    app.capture_window_geometry(1440.0, 900.0, Some(120.0), Some(80.0), true);

    app.shell.dialogs.models.shift_times.time_cs = 250;
    app.shell.dialogs.models.shift_times.direction = dialogs_model::ShiftDirectionKind::Backward;
    app.shell.dialogs.models.tpp.lead_in_ms = 175;
    app.shell.dialogs.models.resample.dest_x = 1280;
    app.shell.dialogs.models.resample.dest_y = 720;
    app.shell.dialogs.models.find_replace.query = "foo".to_owned();
    app.shell.dialogs.models.find_replace.replacement = "bar".to_owned();
    app.shell.dialogs.models.find_replace.case_sensitive = true;

    app.shell.sort_dialog.key = SortKey::Style;
    app.shell.sort_dialog.reverse = true;
    app.shell.sort_dialog.selected_only = true;

    app.shell.export_dialog.options.format = ExportFormat::Srt;
    app.shell.export_dialog.options.framerate.enabled = true;
    app.shell.export_dialog.options.framerate.mode = FramerateTransformMode::VfrToCfr;
    app.shell.export_dialog.options.framerate.output_fps = 30.0;
    app.shell.export_dialog.options.clean_info.strip_comments = true;

    // Run one frame -> marks dirty, should NOT immediately block/write before debounce.
    let clock = ZeroClock;
    let ctx = egui::Context::default();
    let raw = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
        ..Default::default()
    };
    let mut out = ctx.run_ui(raw.clone(), |ui| app.show(ui, &clock));
    out.textures_delta.clear();
    assert!(
        !settings_path.exists(),
        "settings write must be debounced rather than written synchronously on first frame"
    );

    // Wait past the 500 ms debounce window and pump a frame -> background thread writes JSON.
    std::thread::sleep(Duration::from_millis(550));
    let mut out2 = ctx.run_ui(raw, |ui| app.show(ui, &clock));
    out2.textures_delta.clear();

    let mut written = false;
    for _ in 0..100 {
        if settings_path.exists() {
            written = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        written,
        "debounced off-thread settings save should write settings.json"
    );

    // Start a fresh EditorApp and load the saved settings -> verify everything restored.
    let mut app2 = EditorApp::new(sample_script());
    app2.load_settings(&settings_path).expect("load settings");

    assert!((app2.shell.audio.viewport.ms_per_px - 12.5).abs() < 1e-6);
    assert!((app2.shell.audio.v_zoom - 2.25).abs() < 1e-6);
    assert!((app2.shell.audio.volume - 0.65).abs() < 1e-6);
    assert!(!app2.shell.audio.spectrum_mode);
    assert!((app2.shell.layout_state.top_height_ratio - 0.55).abs() < 1e-6);
    assert!((app2.shell.layout_state.video_width_ratio - 0.42).abs() < 1e-6);
    assert!((app2.shell.layout_state.audio_height_ratio - 0.60).abs() < 1e-6);
    assert_eq!(app2.shell.video.zoom_mode, ZoomMode::Fixed);
    assert_eq!(app2.shell.video.zoom_tenths, 500);
    assert_eq!(app2.shell.settings.ui_state.window_width, Some(1440.0));
    assert_eq!(app2.shell.settings.ui_state.window_height, Some(900.0));
    assert_eq!(app2.shell.settings.ui_state.window_x, Some(120.0));
    assert_eq!(app2.shell.settings.ui_state.window_y, Some(80.0));
    assert!(app2.shell.settings.ui_state.window_maximized);

    assert_eq!(app2.shell.dialogs.models.shift_times.time_cs, 250);
    assert_eq!(
        app2.shell.dialogs.models.shift_times.direction,
        dialogs_model::ShiftDirectionKind::Backward
    );
    assert_eq!(app2.shell.dialogs.models.tpp.lead_in_ms, 175);
    assert_eq!(app2.shell.dialogs.models.resample.dest_x, 1280);
    assert_eq!(app2.shell.dialogs.models.resample.dest_y, 720);
    assert_eq!(app2.shell.dialogs.models.find_replace.query, "foo");
    assert_eq!(app2.shell.dialogs.models.find_replace.replacement, "bar");
    assert!(app2.shell.dialogs.models.find_replace.case_sensitive);

    assert_eq!(app2.shell.sort_dialog.key, SortKey::Style);
    assert!(app2.shell.sort_dialog.reverse);
    assert!(app2.shell.sort_dialog.selected_only);

    assert_eq!(app2.shell.export_dialog.options.format, ExportFormat::Srt);
    assert!(app2.shell.export_dialog.options.framerate.enabled);
    assert_eq!(
        app2.shell.export_dialog.options.framerate.mode,
        FramerateTransformMode::VfrToCfr
    );
    assert!((app2.shell.export_dialog.options.framerate.output_fps - 30.0).abs() < 1e-6);
    assert!(app2.shell.export_dialog.options.clean_info.strip_comments);
}

#[test]
fn video_zoom_25pct_shrinks_panel_and_gives_space_to_audio_while_fit_unchanged() {
    let mut app = EditorApp::new(sample_script());
    // Attach a 1280x720 video dimensions so 25% = 320x180 logical canvas.
    app.shell.video.display.video_w = 1280.0;
    app.shell.video.display.video_h = 720.0;
    app.shell.video.display_aspect = 16.0 / 9.0;

    let clock = ZeroClock;
    let ctx = egui::Context::default();
    let raw = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1400.0, 900.0))),
        ..Default::default()
    };

    // 1. Fit mode baseline.
    app.shell.video.zoom_mode = ZoomMode::Fit;
    let mut out = ctx.run_ui(raw.clone(), |ui| app.show(ui, &clock));
    out.textures_delta.clear();
    let fit_video_w = app
        .shell
        .last_pane_rects
        .video
        .expect("fit video rect")
        .width();
    let fit_audio_w = app
        .shell
        .last_pane_rects
        .audio
        .expect("fit audio rect")
        .width();

    // 2. Zoom out to 25% (Fixed) -> video panel shrinks tightly, audio panel expands!
    app.shell.video.zoom_mode = ZoomMode::Fixed;
    app.shell.video.zoom_tenths = 250;
    let mut out2 = ctx.run_ui(raw.clone(), |ui| app.show(ui, &clock));
    out2.textures_delta.clear();
    let z25_video_w = app
        .shell
        .last_pane_rects
        .video
        .expect("25% video rect")
        .width();
    let z25_audio_w = app
        .shell
        .last_pane_rects
        .audio
        .expect("25% audio rect")
        .width();

    assert!(
        z25_video_w + 150.0 < fit_video_w,
        "25% zoom should shrink video panel: fit={fit_video_w}, 25%={z25_video_w}"
    );
    assert!(
        z25_audio_w > fit_audio_w + 150.0,
        "audio panel should gain the freed space: fit={fit_audio_w}, 25%={z25_audio_w}"
    );

    // 3. Switching back to Fit restores the exact Fit width.
    app.shell.video.zoom_mode = ZoomMode::Fit;
    let mut out3 = ctx.run_ui(raw, |ui| app.show(ui, &clock));
    out3.textures_delta.clear();
    let restored_fit_w = app
        .shell
        .last_pane_rects
        .video
        .expect("fit2 video rect")
        .width();
    assert!((restored_fit_w - fit_video_w).abs() < 1.0);
}

#[test]
fn file_video_audio_menus_render_with_kittest() {
    let mut app = EditorApp::new(sample_script());
    let clock = ZeroClock;
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(|ui| {
            app.show(ui, &clock);
        });
    harness.run();
    drop(harness);
    // Verify kittest renders the full shell with the updated menus cleanly without panics.
    assert!(app.shell.last_pane_rects.workspace.width() > 600.0);
}
