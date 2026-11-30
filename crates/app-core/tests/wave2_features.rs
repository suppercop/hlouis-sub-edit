//! End-to-end integration tests for Wave 2 features:
//! - Feature A: Playback Speed settings, commands, hotkeys, and shell dispatch
//! - Feature B: Audio Equalizer settings, dialog model, presets, profiles, headroom, and sync
//! - Feature C: English and Vietnamese i18n catalog coverage

#![forbid(unsafe_code)]

use app_core::{EditorApp, build_demo_script};
use commands::{CommandRegistry, HotkeyContext, KeyChord};
use dialogs_model::AudioEqPreset;
use i18n_catalog::{Catalog, Locale};
use settings::AppSettings;

#[test]
fn playback_speed_commands_hotkeys_and_settings_roundtrip() {
    let mut app = EditorApp::new(build_demo_script(4));
    assert!((app.shell.settings.playback_speed - 1.0).abs() < f64::EPSILON);

    let reg = CommandRegistry::new_default();
    let up = KeyChord::from_parts(KeyChord::CTRL, "]").expect("Ctrl+]");
    let down = KeyChord::from_parts(KeyChord::CTRL, "[").expect("Ctrl+[");
    let reset = KeyChord::from_parts(KeyChord::CTRL, "0").expect("Ctrl+0");

    assert_eq!(
        reg.lookup(HotkeyContext::SubtitleGrid, up),
        Some("playback/speed_up")
    );
    assert_eq!(
        reg.lookup(HotkeyContext::SubtitleGrid, down),
        Some("playback/speed_down")
    );
    assert_eq!(
        reg.lookup(HotkeyContext::SubtitleGrid, reset),
        Some("playback/speed_reset")
    );

    // Step up: 1.0 -> 1.25 -> 1.5 -> 2.0 (clamped at 2.0).
    app.shell.execute_command("playback/speed_up");
    assert!((app.shell.settings.playback_speed - 1.25).abs() < f64::EPSILON);
    app.shell.execute_command("playback/speed_up");
    assert!((app.shell.settings.playback_speed - 1.5).abs() < f64::EPSILON);
    app.shell.execute_command("playback/speed_up");
    assert!((app.shell.settings.playback_speed - 2.0).abs() < f64::EPSILON);
    app.shell.execute_command("playback/speed_up");
    assert!((app.shell.settings.playback_speed - 2.0).abs() < f64::EPSILON);

    // Step down: 2.0 -> 1.5 -> 1.25 -> 1.0 -> 0.75 -> 0.5 (clamped at 0.5).
    for expected in [1.5, 1.25, 1.0, 0.75, 0.5, 0.5] {
        app.shell.execute_command("playback/speed_down");
        assert!((app.shell.settings.playback_speed - expected).abs() < f64::EPSILON);
    }

    // Reset back to 1.0.
    app.shell.execute_command("playback/speed_reset");
    assert!((app.shell.settings.playback_speed - 1.0).abs() < f64::EPSILON);

    // Persist and reload.
    app.shell.execute_command("playback/speed_up");
    let json = app.shell.settings.save_json().expect("save settings");
    let reloaded = AppSettings::load_json(&json).expect("reload settings");
    assert!((reloaded.playback_speed - 1.25).abs() < f64::EPSILON);
}

#[test]
fn audio_equalizer_command_presets_profiles_and_i18n() {
    let mut app = EditorApp::new(build_demo_script(4));
    assert!(!app.shell.settings.audio_eq_enabled);
    assert_eq!(app.shell.settings.audio_eq_active_preset, "flat");

    app.shell.execute_command("audio/equalizer");
    assert_eq!(app.shell.status_message, "Audio Equalizer");

    let eq = &mut app.shell.dialogs.models.audio_eq;
    eq.set_enabled(true);
    eq.apply_builtin_preset(AudioEqPreset::DialogueClarity);
    assert!((eq.headroom_db() - (-4.5)).abs() < f32::EPSILON);
    eq.save_profile("Subtitling Voice").expect("save profile");

    app.shell
        .dialogs
        .models
        .sync_to_settings(&mut app.shell.settings);
    let saved = app.shell.settings.save_json().expect("save");
    let reloaded = AppSettings::load_json(&saved).expect("reload");
    assert!(reloaded.audio_eq_enabled);
    assert_eq!(reloaded.audio_eq_active_preset, "Subtitling Voice");
    assert_eq!(reloaded.audio_eq_profiles.len(), 1);

    // Verify EN and VI catalog strings for Wave 2.
    let en = Catalog::for_locale(Locale::En);
    let vi = Catalog::for_locale(Locale::Vi);
    for key in [
        "menu-playback-speed",
        "menu-playback-speed-up",
        "menu-playback-speed-down",
        "menu-playback-speed-reset",
        "menu-audio-equalizer",
        "dlg-eq-title",
        "dlg-eq-preset-flat",
        "dlg-eq-preset-action-dramatic",
        "dlg-eq-preset-drama-romance",
        "dlg-eq-preset-chill-soft",
        "dlg-eq-preset-dialogue-clarity",
    ] {
        assert!(en.get(key).is_some(), "missing EN key {key}");
        assert!(vi.get(key).is_some(), "missing VI key {key}");
    }
}
