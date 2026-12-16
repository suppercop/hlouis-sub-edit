//! [UPGRADE] An authored `PlayRes` does not prove the original display geometry.
#![forbid(unsafe_code)]

use app_core::{EditorApp, media::DummyVideoProvider};
use ass_core::{parse_ass, serialize_ass};
use ass_tools::{AspectRatioMode, ResampleOptions, resample_resolution_for_video};
use egui_kittest::{
    Harness,
    kittest::{NodeT as _, Queryable as _},
};
use playback::Clock;
use ui_dialogs::{ActiveDialog, OriginalDisplaySource};

const NO_LAYOUT: &str = include_str!("fixtures/w23-resample-no-layout.ass");
const KNOWN_LAYOUT: &str = include_str!("fixtures/w23-resample-known-layout.ass");

struct Paused;
impl Clock for Paused {
    fn now_ns(&self) -> u64 {
        0
    }
}

fn app(source: &str) -> EditorApp {
    EditorApp::new_without_demo_media(parse_ass(source).value)
}

fn attach_destination(app: &mut EditorApp, width: u32, height: u32) {
    app.shell.settings.video.check_script_res = 1;
    app.attach_video_provider(
        Box::new(DummyVideoProvider::new(width, height, 2, 1)),
        Some("synthetic-portrait-destination.mkv".into()),
    );
    assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::MismatchPrompt));
}

fn harness(app: EditorApp) -> Harness<'static, EditorApp> {
    let mut harness = Harness::builder()
        .with_size(egui::vec2(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui_state(|ui, app: &mut EditorApp| app.show(ui, &Paused), app);
    harness.run_steps(4);
    harness
}

fn click(harness: &mut Harness<'_, EditorApp>, label: &str) {
    harness.get_by_label(label).click();
    harness.run_steps(4);
}

fn bytes(app: &EditorApp) -> String {
    serialize_ass(app.shell.doc.script())
}

#[test]
fn missing_layout_manual_crop_cannot_apply_implicit_playres() {
    let mut app = app(NO_LAYOUT);
    assert!(app.shell.playback.is_none());
    app.execute_command("tool/resample")
        .expect("open manual resample");
    let before = bytes(&app);
    let dialog = &mut app.shell.dialogs.models.resample;
    dialog.dest_x = 480;
    dialog.dest_y = 854;
    dialog.ar_mode = dialogs_model::ArModeKind::RemoveBorders;

    // The guard must work for command dispatch too, not just a disabled mouse button.
    app.execute_command("dialog/resample/apply")
        .expect("unresolved geometry is handled without applying");
    assert_eq!(
        bytes(&app),
        before,
        "no inferred display layout may reach Apply"
    );
    assert_eq!(app.shell.doc.undo_len(), 0);
    assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::Resample));
    let mut h = harness(app);
    let warning = h
        .state()
        .shell
        .catalog
        .get("dlg-resample-unknown-source-geometry")
        .expect("English warning");
    assert!(h.query_all_by_label(warning).next().is_some());
    assert!(h.get_by_label("OK").accesskit_node().is_disabled());
    h.key_press(egui::Key::Enter);
    h.run_steps(3);
    assert_eq!(bytes(h.state()), before);
    assert_eq!(h.state().shell.dialogs.open, Some(ActiveDialog::Resample));
    click(&mut h, "Cancel");
    assert_eq!(bytes(h.state()), before);
    assert_eq!(h.state().shell.doc.undo_len(), 0);
}

#[test]
fn missing_layout_mismatch_unknown_portrait_does_not_accept_after_crop_alone() {
    let mut app = app(NO_LAYOUT);
    attach_destination(&mut app, 480, 854);
    app.shell.set_locale(i18n_catalog::Locale::Vi);
    let before = bytes(&app);
    let mut h = harness(app);
    h.query_all_by_label("Đổi độ phân giải")
        .last()
        .expect("mismatch action")
        .click();
    h.run_steps(4);
    assert_eq!(h.state().shell.dialogs.open, Some(ActiveDialog::Resample));
    click(&mut h, "Cắt khung (bỏ viền)");
    let warning = h
        .state()
        .shell
        .catalog
        .get("dlg-resample-unknown-source-geometry")
        .expect("Vietnamese warning");
    assert!(warning.contains("giả định"));
    assert!(h.query_all_by_label(warning).next().is_some());
    assert!(h.get_by_label("Đồng ý").accesskit_node().is_disabled());
    assert_eq!(bytes(h.state()), before);
    assert_eq!(h.state().shell.doc.undo_len(), 0);
}

#[test]
fn missing_layout_mismatch_same_playres_aspect_still_requires_explicit_source() {
    let mut app = app(NO_LAYOUT);
    attach_destination(&mut app, 1280, 720);
    let before = bytes(&app);
    app.execute_command("dialog/mismatch/resample")
        .expect("mismatch opt-in");
    assert_eq!(
        bytes(&app),
        before,
        "same PlayRes aspect is not evidence of original layout"
    );
    assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::Resample));
    assert_eq!(app.shell.doc.undo_len(), 0);
}

#[test]
fn known_layout_manual_crop_matches_the_legacy_mapping_byte_for_byte() {
    let mut app = app(KNOWN_LAYOUT);
    let opts = ResampleOptions {
        dest_x: 480,
        dest_y: 854,
        ar_mode: AspectRatioMode::RemoveBorders,
        ..ResampleOptions::new(480, 854)
    };
    let mut expected = app.shell.doc.script().clone();
    let oracle =
        resample_resolution_for_video(&expected, &opts, None).expect("legacy known-source mapping");
    oracle.command.apply(&mut expected).expect("apply oracle");
    app.execute_command("tool/resample").expect("open manual");
    let dialog = &mut app.shell.dialogs.models.resample;
    dialog.dest_x = opts.dest_x;
    dialog.dest_y = opts.dest_y;
    dialog.ar_mode = dialogs_model::ArModeKind::RemoveBorders;
    app.execute_command("dialog/resample/apply")
        .expect("known source applies");
    let actual = bytes(&app);
    assert_eq!(actual.as_bytes(), serialize_ass(&expected).as_bytes());
    assert_eq!(app.shell.doc.undo_len(), 1);
    // Capture exact baseline bytes in the red/green logs; the verifier compares this same hex.
    println!("KNOWN_LAYOUT_CONTROL_BYTES={:?}", actual.as_bytes());
}

fn expected_with_layout(script: &str, source_layout: (u32, u32), opts: &ResampleOptions) -> String {
    let mut script = parse_ass(script).value;
    let info = script.ensure_script_info_mut();
    info.set("LayoutResX", source_layout.0.to_string());
    info.set("LayoutResY", source_layout.1.to_string());
    let plan = resample_resolution_for_video(&script, opts, None).expect("known layout reference");
    plan.command.apply(&mut script).expect("apply reference");
    serialize_ass(&script)
}

#[test]
fn explicit_playres_unblocks_mismatch_and_preserves_one_undo() {
    let source = NO_LAYOUT.replace(r"pos(1920,1080)", r"pos(180,240)");
    let mut app = app(&source);
    attach_destination(&mut app, 480, 854);
    let before = bytes(&app);
    let mut h = harness(app);
    click(&mut h, "Resample Script");
    click(&mut h, "Fit (add borders)");
    assert!(h.get_by_label("OK").accesskit_node().is_disabled());
    click(&mut h, "Use PlayRes as original size");
    assert!(!h.get_by_label("OK").accesskit_node().is_disabled());
    assert_eq!(bytes(h.state()), before);
    click(&mut h, "OK");
    let mut opts = ResampleOptions::new(480, 854);
    opts.ycbcr_matrix = Some("TV.709".to_owned());
    assert_eq!(
        bytes(h.state()),
        expected_with_layout(&source, (3840, 2160), &opts)
    );
    assert_eq!(h.state().shell.doc.undo_len(), 1);
    h.state_mut()
        .execute_command("edit/undo")
        .expect("undo confirmed resample");
    assert_eq!(bytes(h.state()), before);
}

#[test]
fn explicit_original_display_size_keeps_authored_coordinate_grid() {
    let source = NO_LAYOUT.replace(r"pos(1920,1080)", r"pos(180,240)");
    let mut app = app(&source);
    app.execute_command("tool/resample").expect("open resample");
    let dest = &mut app.shell.dialogs.models.resample;
    dest.dest_x = 480;
    dest.dest_y = 854;

    let mut h = harness(app);
    click(&mut h, "Fit (add borders)");
    click(&mut h, "Enter original size");
    for label in ["Original display width", "Original display height"] {
        assert!(h.query_by_label(label).is_some(), "{label}");
    }
    assert!(h.get_by_label("OK").accesskit_node().is_disabled());
    h.get_by_label("Original display width")
        .set_value_accesskit(1440.0);
    h.run_steps(3);
    assert_eq!(
        h.state()
            .shell
            .dialogs
            .resample_extra
            .original_display_source,
        OriginalDisplaySource::Entered(1440, 0),
    );
    assert!(h.get_by_label("OK").accesskit_node().is_disabled());
    h.get_by_label("Original display height")
        .set_value_accesskit(1080.0);
    h.run_steps(3);
    assert_eq!(
        h.state()
            .shell
            .dialogs
            .resample_extra
            .original_display_source,
        OriginalDisplaySource::Entered(1440, 1080),
    );
    assert!(!h.get_by_label("OK").accesskit_node().is_disabled());
    click(&mut h, "OK");

    let opts = ResampleOptions::new(480, 854);
    let actual = bytes(h.state());
    assert_eq!(actual, expected_with_layout(&source, (1440, 1080), &opts));
    assert_ne!(actual, expected_with_layout(&source, (3840, 2160), &opts));
    assert_eq!(h.state().shell.doc.undo_len(), 1);

    h.state_mut()
        .shell
        .install_doc(document::DocumentController::new(
            parse_ass(NO_LAYOUT).value,
        ));
    h.state_mut()
        .execute_command("tool/resample")
        .expect("open other document");
    h.run_steps(3);
    assert!(h.get_by_label("OK").accesskit_node().is_disabled());
}

#[test]
fn automatic_policy_never_guesses_playres_for_an_unknown_source() {
    let mut app = app(NO_LAYOUT);
    let before = bytes(&app);
    app.shell.settings.video.check_script_res = 3;
    app.attach_video_provider(
        Box::new(DummyVideoProvider::new(1280, 720, 2, 1)),
        Some("synthetic-destination.mkv".into()),
    );
    assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::Resample));
    assert_eq!(bytes(&app), before);
    assert_eq!(app.shell.doc.undo_len(), 0);
    let h = harness(app);
    assert!(h.get_by_label("OK").accesskit_node().is_disabled());
}

#[test]
fn confirmed_linked_original_video_needs_no_playres_assumption() {
    let source =
        format!("{NO_LAYOUT}\n[Aegisub Project Garbage]\nVideo File: linked-original.mkv\n");
    let mut app = app(&source);
    let tmp = tempfile::tempdir().expect("isolated source geometry fixture");
    app.current_path = Some(tmp.path().join("qa.ass"));
    app.shell.settings.video.check_script_res = 0;
    app.attach_video_provider(
        Box::new(DummyVideoProvider::new(1440, 1080, 2, 1)),
        Some(tmp.path().join("linked-original.mkv")),
    );
    // The existing media-attach path may set the YCbCr matrix before Resample.
    // The geometry oracle starts with that exact document, not the raw input file.
    let before = bytes(&app);
    app.execute_command("tool/resample")
        .expect("open linked source");
    let opts = ResampleOptions::new(480, 854);
    let d = &mut app.shell.dialogs.models.resample;
    d.dest_x = opts.dest_x;
    d.dest_y = opts.dest_y;
    let mut h = harness(app);
    click(&mut h, "Fit (add borders)");
    assert!(h.query_by_label("Use PlayRes as original size").is_none());
    assert!(!h.get_by_label("OK").accesskit_node().is_disabled());
    click(&mut h, "OK");
    assert_eq!(
        bytes(h.state()),
        expected_with_layout(&before, (1440, 1080), &opts)
    );
}
