//! Regression for the real Video > Timecodes/Keyframes > Recent menu route.
#![forbid(unsafe_code)]

use app_core::EditorApp;
use ass_core::ScriptFile;
use egui_kittest::{Harness, kittest::Queryable};
use keyframes::TimeType;
use playback::Clock;

struct ZeroClock;
impl Clock for ZeroClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

fn choose_recent(harness: &mut Harness<'_, EditorApp>, submenu: &str, filename: &str) {
    harness.get_by_label("Video").click();
    harness.run();
    harness.get_by_label(submenu).hover();
    harness.run();
    harness
        .query_all_by_label("Recent")
        .nth(1)
        .expect("sidecar Recent submenu")
        .hover();
    harness.run();
    harness.get_by_label_contains(filename).click();
    harness.run();
}

#[test]
fn recent_timing_sidecars_refresh_host_snap_and_audio_markers() {
    let dir = tempfile::tempdir().expect("test sandbox");
    let kf_path = dir.path().join("qa_keyframes.txt");
    let tc_path = dir.path().join("qa_timecodes.txt");
    let other_kf = dir.path().join("other_keyframes.txt");
    let other_tc = dir.path().join("other_timecodes.txt");
    let keyframes = "# keyframe format v1\nfps 25\n4\n";
    let timecodes = "# timecode format v2\n0\n80\n180\n320\n480\n680\n900\n";
    std::fs::write(&kf_path, keyframes).expect("keyframes");
    std::fs::write(&other_kf, keyframes).expect("other keyframes");
    std::fs::write(&tc_path, timecodes).expect("timecodes");
    std::fs::write(&other_tc, timecodes).expect("other timecodes");

    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    app.autosave_cfg = autosave::AutosaveConfig::from_base_dir(dir.path());
    app.shell.settings.autosave.enabled = false;
    app.shell.set_locale(i18n_catalog::Locale::En);
    app.open_dummy_video(ui_dialogs_extra::DummyVideoConfig {
        width: 64,
        height: 64,
        fps: 25.0,
        frame_count: 7,
        ..Default::default()
    });
    let old_ms = app
        .shell
        .loaded_timecodes
        .as_ref()
        .expect("dummy timecodes")
        .frame_to_time_ms(4, TimeType::Start);
    let new_ms = keyframes::parse_timecodes(timecodes)
        .expect("v2")
        .frame_to_time_ms(4, TimeType::Start);
    assert!(new_ms > old_ms + 25);
    assert_eq!(app.snap_index.nearest_keyframe_start(old_ms, 5), None);
    app.shell.record_recent_keyframes(kf_path.clone());
    app.shell.record_recent_keyframes(other_kf.clone());
    app.shell.record_recent_timecodes(tc_path.clone());
    app.shell.record_recent_timecodes(other_tc.clone());

    let mut harness = Harness::builder()
        .with_size(egui::vec2(1920.0, 1080.0))
        .with_accessibility_check(false)
        .build_ui_state(
            |ui, app: &mut EditorApp| {
                app.show(ui, &ZeroClock);
            },
            app,
        );
    harness.run_steps(2);
    choose_recent(&mut harness, "Keyframes", "qa_keyframes");

    let app = harness.state();
    assert_eq!(app.shell.keyframes_path.as_ref(), Some(&kf_path));
    assert_eq!(app.shell.loaded_keyframes, vec![4]);
    assert_eq!(
        app.shell.file_menu.recent_keyframes,
        vec![kf_path, other_kf]
    );
    assert_eq!(app.shell.audio_markers.keyframes_ms, vec![old_ms]);
    let host_snap_after_keyframes = app.snap_index.nearest_keyframe_start(old_ms, 5);

    choose_recent(&mut harness, "Timecodes", "qa_timecodes");

    let app = harness.state();
    assert_eq!(app.shell.timecodes_path.as_ref(), Some(&tc_path));
    assert_eq!(
        app.shell.file_menu.recent_timecodes,
        vec![tc_path, other_tc]
    );
    assert_eq!(
        app.shell
            .playback
            .as_ref()
            .expect("video playback")
            .timecodes()
            .frame_to_time_ms(4, TimeType::Start),
        new_ms,
    );
    assert_eq!(
        (
            host_snap_after_keyframes,
            app.snap_index.nearest_keyframe_start(new_ms, 5),
            app.shell.audio_markers.keyframes_ms.as_slice()
        ),
        (Some(old_ms), Some(new_ms), &[new_ms][..]),
        "Recent sidecars must update the host snap index and remap audio markers",
    );
}
