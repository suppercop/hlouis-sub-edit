//! W19 [UPGRADE]: Jump To must preview the timeline the playhead actually seeks.
//! Synthetic frame timestamps only, including a 24000/1001 stream indexed in ms.

#![forbid(unsafe_code)]

use app_core::EditorApp;
use ass_core::ScriptFile;
use egui::{Key, Modifiers};
use egui_kittest::{Harness, kittest::Queryable as _};
use keyframes::Timecodes;
use playback::Clock;
use ui_dialogs::ActiveDialog;
use ui_dialogs_extra::DummyVideoConfig;

struct Paused;
impl Clock for Paused {
    fn now_ns(&self) -> u64 {
        0
    }
}

fn open_jump(tc: Timecodes, frame_count: u32) -> Harness<'static, EditorApp> {
    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    app.open_dummy_video(DummyVideoConfig {
        width: 64,
        height: 64,
        frame_count,
        ..Default::default()
    });
    app.shell.attach_video(tc, frame_count, vec![0], 64, 64);
    app.shell.execute_command("video/jump");
    let mut h = Harness::builder()
        .with_size(egui::vec2(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui_state(|ui, app: &mut EditorApp| app.show(ui, &Paused), app);
    h.step();
    h.step();
    assert_eq!(h.state().shell.dialogs.open, Some(ActiveDialog::JumpTo));
    h
}

fn edit(h: &mut Harness<'_, EditorApp>, field: &str, value: &str) {
    h.get_by_label(field).click();
    h.step();
    h.key_press_modifiers(Modifiers::COMMAND, Key::A);
    h.step();
    h.get_by_label(field).type_text(value);
    h.step();
    h.step();
}

fn apply(h: &mut Harness<'_, EditorApp>) -> (u32, i64) {
    h.get_by_role_and_label(egui::accesskit::Role::Button, "OK")
        .click();
    h.step();
    h.step();
    assert_eq!(h.state().shell.dialogs.open, None);
    let pb = h.state().shell.playback.as_ref().expect("video");
    (pb.current_frame(), pb.current_time_ms())
}

#[test]
fn jump_frame_preview_and_reopen_agree_on_indexed_ntsc() {
    // First interval is 42 ms, but 4588 * 42 gives 192696 ms, not 191358.
    let pts = (0_i64..5000).map(|i| (i * 1001 + 12) / 24).collect();
    let mut h = open_jump(Timecodes::from_vfr_ms(pts).expect("indexed NTSC"), 5000);
    edit(&mut h, "Frame:", "4588");
    assert_eq!(h.state().shell.dialogs.models.jump_to.time_ms, 191_358);
    assert!(h.query_all_by_value("0:03:11.36").next().is_some());
    assert_eq!(apply(&mut h), (4588, 191_358));
    h.state_mut().shell.execute_command("video/jump");
    h.step();
    h.step();
    assert!(h.query_all_by_value("0:03:11.36").next().is_some());
}

#[test]
fn jump_time_preview_respects_uneven_frame_durations() {
    let tc = Timecodes::from_vfr_ms(vec![0, 42, 133, 178, 211]).expect("irregular PTS");
    let mut h = open_jump(tc, 5);
    edit(&mut h, "Time:", "0:00:00.17");
    assert_eq!(h.state().shell.dialogs.models.jump_to.frame, 2);
    assert_eq!(apply(&mut h), (2, 133));
    assert_eq!(h.state().shell.audio.video_marker_ms, Some(170));
    // Reopening after a Time edit seeds the exact PTS, not the displayed .13.
    // Confirming again must not seek backwards to frame 1 at 130 ms.
    h.state_mut().shell.execute_command("video/jump");
    h.step();
    h.step();
    assert_eq!(apply(&mut h), (2, 133));
}

#[test]
fn jump_time_preview_uses_containing_frame_and_stops_at_video_end() {
    let mut h = open_jump(Timecodes::from_cfr(25, 1).expect("25 fps"), 3);
    // At 30 ms frame 0 is still on screen; rounding to nearest gives frame 1.
    edit(&mut h, "Time:", "0:00:00.03");
    assert_eq!(h.state().shell.dialogs.models.jump_to.frame, 0);
    edit(&mut h, "Time:", "0:00:01.00");
    assert_eq!(h.state().shell.dialogs.models.jump_to.frame, 2);
    assert_eq!(apply(&mut h), (2, 80));
}
