//! Integration tests for Patch 68d: Keyframes & Timecodes load/save/close, Context Hotkey
//! Editor in Preferences, Detach Video window, Layout Presets, and 68a/68b snapshot fixes.

use app_core::{EditorApp, build_demo_script};
use commands::{HotkeyContext, KeyChord};
use egui::Vec2;
use egui_kittest::Harness;
use playback::Clock;
use tempfile::tempdir;
use theme::{BaseTheme, ThemeSpec};
use ui_dialogs::ActiveDialog;
use ui_preferences::PrefsPage;

struct ZeroClock;
impl Clock for ZeroClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

#[test]
fn keyframes_and_timecodes_load_save_close_roundtrip() {
    let dir = tempdir().expect("tempdir");
    let kf_path = dir.path().join("scene_kf.txt");
    let tc_path = dir.path().join("vfr_tc.txt");

    let mut app = EditorApp::new(build_demo_script(6));
    app.shell.loaded_keyframes = vec![0, 48, 120, 240];
    let saved_kf = app
        .shell
        .save_keyframes_to_path(&kf_path)
        .expect("save keyframes");
    assert_eq!(saved_kf, 4);

    app.shell.close_keyframes();
    assert_eq!(app.shell.loaded_keyframes.len(), 0);

    let loaded_kf = app
        .shell
        .open_keyframes_from_path(&kf_path)
        .expect("load keyframes");
    assert_eq!(loaded_kf, 4);
    assert_eq!(app.shell.loaded_keyframes, vec![0, 48, 120, 240]);

    // Timecodes save / close / load
    let saved_tc = app
        .shell
        .save_timecodes_to_path(&tc_path)
        .expect("save timecodes");
    assert!(saved_tc > 0);
    app.shell.close_timecodes();
    assert!(app.shell.loaded_timecodes.is_none());
    app.shell
        .open_timecodes_from_path(&tc_path)
        .expect("load timecodes");
    assert!(app.shell.loaded_timecodes.is_some());
}

#[test]
fn context_hotkey_editor_bind_unbind_reset_and_detach_video_and_layout_presets() {
    let mut app = EditorApp::new(build_demo_script(8));

    // 1. Context hotkey editor in Preferences
    app.execute_command("app/hotkeys")
        .expect("open hotkeys in prefs");
    assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::Preferences));
    assert_eq!(app.shell.prefs_dialog.active_page, PrefsPage::Hotkeys);

    app.shell.prefs_dialog.hotkey_editor.context = HotkeyContext::Audio;
    app.shell.prefs_dialog.hotkey_editor.selected_command = Some("audio/commit".to_owned());
    app.shell.prefs_dialog.hotkey_editor.mod_ctrl = true;
    app.shell.prefs_dialog.hotkey_editor.mod_alt = true;
    app.shell.prefs_dialog.hotkey_editor.mod_shift = false;
    "J".clone_into(&mut app.shell.prefs_dialog.hotkey_editor.key_name);
    assert!(
        app.shell
            .prefs_dialog
            .hotkey_editor
            .apply_binding(&mut app.shell.commands)
    );
    let chord = KeyChord::from_parts(KeyChord::CTRL | KeyChord::ALT, "J").expect("chord");
    assert_eq!(
        app.shell.commands.lookup(HotkeyContext::Audio, chord),
        Some("audio/commit")
    );
    app.shell.commands.unbind(HotkeyContext::Audio, chord);
    assert_ne!(
        app.shell.commands.lookup(HotkeyContext::Audio, chord),
        Some("audio/commit")
    );
    app.shell.commands.reset_to_defaults();

    // 2. Detach video into its own window
    assert!(!app.shell.layout_state.detached_video.detached);
    app.execute_command("video/detach").expect("detach video");
    assert!(app.shell.layout_state.detached_video.detached);

    // Render detached video & Preferences Hotkeys at 100% and 200% DPI in all 3 themes
    for &(size, ppp) in &[
        (Vec2::new(1280.0, 800.0), 1.0f32),
        (Vec2::new(1440.0, 900.0), 2.0f32),
    ] {
        for spec in [
            ThemeSpec::Light,
            ThemeSpec::Dark,
            ThemeSpec::EyeComfort {
                base: BaseTheme::Dark,
                strength: 65,
            },
        ] {
            let mut ui_app = EditorApp::new(build_demo_script(6));
            ui_app.shell.set_theme(spec);
            ui_app.execute_command("video/detach").expect("detach");
            ui_app.execute_command("app/hotkeys").expect("hotkeys");
            let mut h = Harness::builder()
                .with_size(size)
                .with_pixels_per_point(ppp)
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    ui_app.show(ui, &ZeroClock);
                });
            h.run();
        }
    }

    // 3. Layout presets: apply built-in, save custom, apply custom, delete custom
    assert!(app.shell.layout_presets.apply_preset(
        "Typesetting Focus (Large Video)",
        &mut app.shell.layout_state
    ));
    assert!((app.shell.layout_state.video_width_ratio - 0.66).abs() < 0.01);
    app.shell.layout_state.video_width_ratio = 0.42;
    assert!(
        app.shell
            .layout_presets
            .save_preset("My Custom", app.shell.layout_state)
    );
    assert!(
        app.shell
            .layout_presets
            .apply_preset("Classic 3.2.2 (Default)", &mut app.shell.layout_state)
    );
    assert!(
        app.shell
            .layout_presets
            .apply_preset("My Custom", &mut app.shell.layout_state)
    );
    assert!((app.shell.layout_state.video_width_ratio - 0.42).abs() < 0.01);
    assert!(app.shell.layout_presets.delete_preset("My Custom"));
}

#[test]
fn plain_text_box_renderer_paints_visible_sample_glyphs_for_style_preview() {
    let app = EditorApp::new(build_demo_script(4));
    let mut frame = vec![40u8; 480 * 92 * 4];
    let before = frame.clone();
    let boxes = app
        .renderer
        .render_over_frame(app.shell.doc.script(), 500, 480, 92, &mut frame);
    assert_ne!(boxes.len(), 0);
    assert_ne!(frame, before);
    // Bright foreground glyph pixels must appear in the rendered preview buffer.
    let bright_pixels = frame
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|px| px[0] > 180 || px[1] > 180 || px[2] > 180)
        .count();
    assert!(
        bright_pixels > 20,
        "expected visible foreground text glyphs in PlainTextBoxRenderer preview, got {bright_pixels}"
    );
}

#[test]
fn hotkey_editor_live_capture_esc_cancel_and_pre_save_conflict_detection() {
    let mut app = EditorApp::new(build_demo_script(4));
    let ed = &mut app.shell.prefs_dialog.hotkey_editor;
    ed.context = HotkeyContext::Default;
    ed.selected_command = Some("subtitle/new".to_owned());

    // 1. Live capture records Ctrl+Shift+K
    ed.capturing = true;
    let mods = egui::Modifiers {
        ctrl: true,
        shift: true,
        ..egui::Modifiers::NONE
    };
    assert!(ed.capture_key_event(egui::Key::K, mods));
    assert!(!ed.capturing);
    assert!(ed.mod_ctrl && ed.mod_shift && !ed.mod_alt);
    assert_eq!(ed.key_name, "K");

    // 2. Escape cancels capture without overwriting previous chord
    ed.capturing = true;
    assert!(ed.capture_key_event(egui::Key::Escape, egui::Modifiers::NONE));
    assert!(!ed.capturing);
    assert_eq!(ed.key_name, "K");

    // 3. Pre-save conflict detection catches Ctrl+S already bound to subtitle/save
    ed.mod_ctrl = true;
    ed.mod_alt = false;
    ed.mod_shift = false;
    "S".clone_into(&mut ed.key_name);
    assert_eq!(
        ed.preview_conflict(&app.shell.commands).as_deref(),
        Some("subtitle/save")
    );
}
