//! Resolution mismatch must not guess whether video content was fitted or cropped.
#![forbid(unsafe_code)]

use app_core::{EditorApp, media::DummyVideoProvider};
use ass_core::{parse_ass, serialize_ass};
use egui::Key;
use egui_kittest::{
    Harness,
    kittest::{NodeT as _, Queryable as _},
};
use playback::Clock;
use ui_dialogs::ActiveDialog;

struct Paused;
impl Clock for Paused {
    fn now_ns(&self) -> u64 {
        0
    }
}

fn sign_script() -> ass_core::ScriptFile {
    parse_ass(
        r"[Script Info]
ScriptType: v4.00+
PlayResX: 960
PlayResY: 720
LayoutResX: 960
LayoutResY: 720
YCbCr Matrix: TV.601

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,{\pos(200,180)}Sign
",
    )
    .value
}

fn attach(app: &mut EditorApp, width: u32, height: u32, policy: u8) {
    app.shell.settings.video.check_script_res = policy;
    app.attach_video_provider(
        Box::new(DummyVideoProvider::new(width, height, 2, 1)),
        Some("synthetic.mp4".into()),
    );
}

fn mismatch(width: u32, height: u32) -> Harness<'static, EditorApp> {
    let mut app = EditorApp::new_without_demo_media(sign_script());
    attach(&mut app, width, height, 1);
    assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::MismatchPrompt));
    let mut h = Harness::builder()
        .with_size(egui::vec2(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui_state(|ui, app: &mut EditorApp| app.show(ui, &Paused), app);
    h.run_steps(4);
    h
}

fn click(h: &mut Harness<'_, EditorApp>, label: &str) {
    h.get_by_label(label).click();
    h.run_steps(4);
}

fn script(app: &EditorApp) -> String {
    serialize_ass(app.shell.doc.script())
}

#[test]
fn aspect_change_waits_for_explicit_choice_and_cancel_restores_draft() {
    for escape in [false, true] {
        let mut h = mismatch(480, 854);
        let before = script(h.state());
        let dialogs = &mut h.state_mut().shell.dialogs;
        dialogs.models.resample.dest_x = 1234;
        dialogs.models.resample.margin_left = 35;
        dialogs.models.resample.source_override = Some((1000, 720));
        dialogs.resample_extra.source_override_active = true;
        dialogs.resample_extra.source_x = 1000;
        dialogs.resample_extra.manual_ar = true;
        click(&mut h, "Resample Script");
        let dialogs = &h.state().shell.dialogs;
        assert_eq!(dialogs.open, Some(ActiveDialog::Resample));
        let d = &dialogs.models.resample;
        assert_eq!((d.dest_x, d.dest_y), (480, 854));
        assert_eq!(d.source_override, None);
        assert_eq!(d.margin_left, 0);
        assert_eq!(dialogs.resample_extra.source_x, 960);
        assert!(!dialogs.resample_extra.manual_ar);
        assert!(h.get_by_label("OK").accesskit_node().is_disabled());
        h.key_press(Key::Enter);
        h.run_steps(3);
        assert_eq!(h.state().shell.dialogs.open, Some(ActiveDialog::Resample));
        assert_eq!(script(h.state()), before);
        h.state_mut()
            .execute_command("dialog/resample/apply")
            .expect("blocked direct apply");
        assert_eq!(script(h.state()), before);
        click(&mut h, "Stretch");
        if escape {
            h.key_press(Key::Escape);
            h.run_steps(3);
        } else {
            click(&mut h, "Cancel");
        }
        assert_eq!(h.state().shell.dialogs.open, None);
        assert_eq!(script(h.state()), before);
        assert_eq!(h.state().shell.doc.undo_len(), 0);
        assert_eq!(h.state().shell.dialogs.models.resample.dest_x, 1234);
        assert_eq!(h.state().shell.dialogs.resample_extra.source_x, 1000);
    }
}

#[test]
fn portrait_fit_crop_stretch_manual_are_distinct_and_undoable() {
    for (mode, expected) in [
        ("Fit (add borders)", r"\pos(100,337)"),
        ("Crop (remove borders)", r"\pos(-92.11,213.5)"),
        ("Stretch", r"\pos(100,213.5)"),
        ("Manual", r"\pos(120,213.5)"),
    ] {
        let mut h = mismatch(480, 854);
        let before = script(h.state());
        click(&mut h, "Resample Script");
        assert_eq!(h.state().shell.dialogs.open, Some(ActiveDialog::Resample));
        click(&mut h, mode);
        if mode == "Manual" {
            let d = &mut h.state_mut().shell.dialogs.models.resample;
            d.margin_left = 40;
            d.margin_right = -40;
        }
        assert!(!h.get_by_label("OK").accesskit_node().is_disabled());
        assert_eq!(script(h.state()), before);
        click(&mut h, "OK");
        assert_eq!(h.state().shell.dialogs.open, None);
        let after = script(h.state());
        assert!(after.contains(expected), "{mode}: {after}");
        assert!(after.contains("PlayResX: 480"));
        assert!(after.contains("PlayResY: 854"));
        assert_eq!(h.state().shell.doc.undo_len(), 1);
        h.state_mut().execute_command("edit/undo").expect("undo");
        assert_eq!(script(h.state()), before);
        h.state_mut().execute_command("edit/redo").expect("redo");
        assert_eq!(script(h.state()), after);
    }
}

#[test]
fn keep_header_and_uniform_resize_retain_their_shortcuts() {
    for (label, width, height, expected) in [
        ("Keep As Is", 480, 854, r"\pos(200,180)"),
        ("Update Header Only", 480, 854, r"\pos(200,180)"),
        ("Resample Script", 480, 360, r"\pos(100,90)"),
    ] {
        let mut h = mismatch(width, height);
        let before = script(h.state());
        click(&mut h, label);
        assert_eq!(h.state().shell.dialogs.open, None);
        let after = script(h.state());
        assert!(after.contains(expected), "{label}: {after}");
        if label == "Keep As Is" {
            assert_eq!(after, before);
            assert_eq!(h.state().shell.doc.undo_len(), 0);
        } else {
            assert!(after.contains("PlayResX: 480"));
            assert!(after.contains(&format!("PlayResY: {height}")));
            h.state_mut().execute_command("edit/undo").expect("undo");
            assert_eq!(script(h.state()), before);
        }
    }
}

#[test]
fn automatic_policy_checks_the_authored_layout_not_just_playres() {
    let mut source = sign_script();
    source.ensure_script_info_mut().set("LayoutResX", "1920");
    source.ensure_script_info_mut().set("LayoutResY", "1080");
    let mut app = EditorApp::new_without_demo_media(source.clone());
    let before = script(&app);
    attach(&mut app, 480, 360, 3);
    assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::Resample));
    assert_eq!(script(&app), before);
    assert_eq!(app.shell.doc.undo_len(), 0);
    let mut uniform = EditorApp::new_without_demo_media(source);
    attach(&mut uniform, 480, 270, 3);
    assert_eq!(uniform.shell.dialogs.open, None);
    assert!(script(&uniform).contains("PlayResY: 270"));
}

#[test]
fn explicit_source_anchor_never_crosses_documents() {
    let mut app = EditorApp::new_without_demo_media(sign_script());
    app.execute_command("tool/resample").expect("open");
    let host = &mut app.shell.dialogs;
    host.resample_extra.source_x = 1000;
    host.resample_extra.source_override_active = true;
    host.models.resample.source_override = Some((1000, 720));
    host.models.resample.dest_x = 480;
    host.models.resample.dest_y = 854;
    app.execute_command("dialog/resample/apply").expect("apply");
    let mut next = sign_script();
    next.ensure_script_info_mut().set("PlayResX", "1920");
    next.ensure_script_info_mut().set("PlayResY", "1080");
    app.shell
        .install_doc(document::DocumentController::new(next));
    app.execute_command("tool/resample").expect("new source");
    let host = &app.shell.dialogs;
    let re = &host.resample_extra;
    assert_eq!((re.source_x, re.source_y), (1920, 1080));
    assert!(!re.source_override_active);
    assert_eq!(host.models.resample.source_override, None);
}

#[test]
fn landscape_crop_in_vietnamese_matches_the_selected_mode() {
    let mut h = mismatch(1280, 720);
    h.state_mut().shell.set_locale(i18n_catalog::Locale::Vi);
    h.run_steps(4);
    // The toolbar shares this translation with the modal action.
    h.query_all_by_label("Đổi độ phân giải")
        .last()
        .expect("mismatch action")
        .click();
    h.run_steps(4);
    assert_eq!(h.state().shell.dialogs.open, Some(ActiveDialog::Resample));
    assert!(h.get_by_label("Đồng ý").accesskit_node().is_disabled());
    assert!(h.query_by_label("Vừa khung (thêm viền)").is_some());
    assert!(h.query_by_label("Thủ công").is_some());
    assert!(h.query_by_label("Kéo giãn").is_some());
    click(&mut h, "Cắt khung (bỏ viền)");
    click(&mut h, "Đồng ý");
    let after = script(h.state());
    assert!(after.contains(r"\pos(266.67,120)"), "{after}");
}
