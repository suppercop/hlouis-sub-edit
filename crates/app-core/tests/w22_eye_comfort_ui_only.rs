//! W22: Eye Comfort (and every theme) tints only the editor UI. The composited video snapshot,
//! the raw video frame and the saved subtitle file (including every `\c` / `\3c` colour tag and
//! style colour) must be byte-identical whatever theme or Eye Comfort strength is active.

#![forbid(unsafe_code)]

use app_core::EditorApp;
use app_core::media::{ConfiguredDummyVideoProvider, FileDialogs, PickKind, VideoProvider};
use ass_core::{AssEvent, AssTime, ScriptFile};
use std::path::{Path, PathBuf};
use tempfile::TempDir;
use theme::{BaseTheme, ThemeSpec};
use ui_dialogs_extra::DummyVideoConfig;

struct MockSaveFileDialogs {
    next_save: Option<PathBuf>,
}

impl FileDialogs for MockSaveFileDialogs {
    fn pick_file(&mut self, _kind: PickKind) -> Option<PathBuf> {
        None
    }
    fn pick_save(&mut self, _suggested_name: &str) -> Option<PathBuf> {
        self.next_save.take()
    }
}

fn coloured_script() -> ScriptFile {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    sec.push_event(AssEvent::dialogue(
        AssTime::ZERO,
        AssTime::from_cs(500),
        r"{\c&H3C14DC&\3c&HFF9900&\4c&H00FF00&\bord4\shad3}True colours {\1c&HF0F0F0&}stay"
            .to_owned(),
    ));
    sec.push_event(AssEvent::dialogue(
        AssTime::ZERO,
        AssTime::from_cs(500),
        r"{\an8\c&H0000FF&\alpha&H40&}Blue must not be warmed".to_owned(),
    ));
    script
}

fn new_app() -> EditorApp {
    let mut app = EditorApp::new_without_demo_media(coloured_script());
    let prov = ConfiguredDummyVideoProvider::new(DummyVideoConfig {
        width: 160,
        height: 90,
        frame_count: 48,
        fps: 24_000.0 / 1_001.0,
        color_rgb: [40, 90, 200],
        checkerboard: true,
    });
    app.shell.attach_video(
        prov.timecodes().clone(),
        prov.frame_count(),
        prov.keyframes().to_vec(),
        prov.width(),
        prov.height(),
    );
    app.video = Box::new(prov);
    app
}

fn save_via_dialog(app: &mut EditorApp, cmd: &str, dest: &Path) -> Vec<u8> {
    app.file_dialogs = Some(Box::new(MockSaveFileDialogs {
        next_save: Some(dest.to_path_buf()),
    }));
    app.execute_command(cmd).expect(cmd);
    std::fs::read(dest).expect("read saved file")
}

/// `(snapshot png, raw frame png, saved .ass)` under `spec`.
fn outputs(dir: &Path, tag: &str, spec: ThemeSpec) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let mut app = new_app();
    app.shell.set_theme(spec);
    assert_eq!(app.shell.theme.spec(), spec, "{tag}: theme not applied");
    let snap = save_via_dialog(
        &mut app,
        "video/frame/save",
        &dir.join(format!("{tag}_snap.png")),
    );
    let raw = save_via_dialog(
        &mut app,
        "video/frame/save/raw",
        &dir.join(format!("{tag}_raw.png")),
    );
    let ass_path = dir.join(format!("{tag}.ass"));
    app.save_as(&ass_path).expect("save as");
    let ass = std::fs::read(&ass_path).expect("read ass");
    (snap, raw, ass)
}

#[test]
fn w22_eye_comfort_and_themes_never_change_video_frames_or_saved_subtitle_colours() {
    let dir = TempDir::new().expect("tempdir");
    let (ref_snap, ref_raw, ref_ass) = outputs(dir.path(), "light", ThemeSpec::Light);
    assert!(ref_snap.starts_with(&[0x89, b'P', b'N', b'G']));
    assert_ne!(
        ref_snap, ref_raw,
        "the snapshot must contain the rendered subtitles, or the comparison proves nothing"
    );
    let ass_text = String::from_utf8_lossy(&ref_ass);
    assert!(ass_text.contains(r"\c&H3C14DC&\3c&HFF9900&\4c&H00FF00&"));
    assert!(ass_text.contains(r"\c&H0000FF&"));

    let mut specs = vec![ThemeSpec::Dark, ThemeSpec::AquaSplash];
    for base in [BaseTheme::Light, BaseTheme::Dark, BaseTheme::AquaSplash] {
        for strength in [0u8, 60, 100] {
            specs.push(ThemeSpec::EyeComfort { base, strength });
        }
    }
    for (i, spec) in specs.into_iter().enumerate() {
        let (snap, raw, ass) = outputs(dir.path(), &format!("t{i}"), spec);
        assert!(
            snap == ref_snap,
            "{spec:?}: composited video snapshot differs from Light (UI tint leaked into video)"
        );
        assert!(
            raw == ref_raw,
            "{spec:?}: raw video frame differs from Light"
        );
        assert!(
            ass == ref_ass,
            "{spec:?}: saved subtitle bytes differ from Light (tint leaked into colours)"
        );
    }
}

/// Preferences Apply / Cancel / restart (headless, the exact `ui-shell` handler sequence):
/// Apply keeps the Eye Comfort choice, a live-previewed edit is reverted by Cancel on every
/// theme, and a save + restart (`load_json` into a fresh app) restores the same UI theme.
#[test]
fn w22_eye_comfort_apply_cancel_and_restart_restore_the_ui_theme() {
    use settings::{AppSettings, ThemeMode};
    let mut app = new_app();
    app.shell.system_is_dark = false;
    app.shell.settings.appearance.eye_comfort_schedule_enabled = false;
    for (mode, base) in [
        (ThemeMode::EyeComfortLight, BaseTheme::Light),
        (ThemeMode::EyeComfortDark, BaseTheme::Dark),
        (ThemeMode::EyeComfortAquaSplash, BaseTheme::AquaSplash),
    ] {
        for strength in [0u8, 60, 100] {
            // Open Preferences, pick Eye Comfort + strength, press Apply.
            app.shell
                .prefs_dialog
                .begin_session(&app.shell.settings, &app.shell.commands);
            app.shell.settings.appearance.theme_mode = mode;
            app.shell.settings.appearance.eye_comfort_strength = strength;
            app.shell.sync_runtime_from_prefs();
            app.shell
                .prefs_dialog
                .apply_session(&app.shell.settings, &app.shell.commands);
            let applied = ThemeSpec::EyeComfort { base, strength };
            assert_eq!(app.shell.theme.spec(), applied, "Apply {mode:?} {strength}");

            // Live-preview a different theme and strength, then Cancel.
            app.shell.settings.appearance.theme_mode = ThemeMode::Dark;
            app.shell.settings.appearance.eye_comfort_strength = 7;
            app.shell.sync_runtime_from_prefs();
            assert_eq!(app.shell.theme.spec(), ThemeSpec::Dark, "preview");
            assert!(
                app.shell
                    .prefs_dialog
                    .cancel_session(&mut app.shell.settings, &mut app.shell.commands)
            );
            app.shell.sync_runtime_from_prefs();
            assert_eq!(
                app.shell.theme.spec(),
                applied,
                "Cancel {mode:?} {strength}"
            );
            assert_eq!(app.shell.settings.appearance.eye_comfort_strength, strength);

            // Restart: persist and reload into a fresh app.
            let json = app.shell.settings.save_json().expect("save");
            let mut restarted = new_app();
            restarted.shell.system_is_dark = false;
            restarted.shell.settings = AppSettings::load_json(&json).expect("load");
            restarted.shell.sync_runtime_from_prefs();
            assert_eq!(
                restarted.shell.theme.spec(),
                applied,
                "restart {mode:?} {strength}"
            );
        }
    }
    // Turning Eye Comfort off (plain theme) after Apply drops the tint entirely.
    app.shell.settings.appearance.theme_mode = ThemeMode::AquaSplash;
    app.shell.sync_runtime_from_prefs();
    assert_eq!(app.shell.theme.spec(), ThemeSpec::AquaSplash);
}
