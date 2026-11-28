//! Integration tests for Patch 68c: Join (concatenate / keep first / as karaoke), Split
//! (at cursor / by `\N` / estimate times), Video Details dialog, YCbCr Matrix mismatch prompt,
//! and Export dialog (framerate transform + Clean Script Info filter).

use app_core::{EditorApp, build_demo_script};
use ass_core::parse_ass;
use script_props::YCbCrMatrix;
use tempfile::tempdir;
use ui_dialogs::ActiveDialog;
use ui_dialogs_extra::{
    CleanScriptInfoConfig, ExportFormat, ExportOptions, FramerateTransformConfig,
    FramerateTransformMode, build_set_ycbcr_command, detect_ycbcr_mismatch, export_script_to_path,
};

#[test]
fn join_all_modes_and_split_modes_work_with_undo() {
    let script = parse_ass(
        "[Script Info]\nScriptType: v4.00+\n\n\
         [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Alpha\n\
         Dialogue: 0,0:00:02.50,0:00:04.00,Default,,0,0,0,,Beta\n\
         Dialogue: 0,0:00:05.00,0:00:09.00,Default,,0,0,0,,Line one\\NLine two\n",
    )
    .value;
    let mut app = EditorApp::new(script);

    // 1. Join: Keep First
    app.shell.doc.set_selection(Some(0), &[0, 1]);
    app.execute_command("edit/line/join/keep_first")
        .expect("join keep first");
    assert_eq!(app.shell.doc.script().events().count(), 2);
    assert_eq!(
        app.shell.doc.script().events().next().expect("ev0").text(),
        "Alpha"
    );
    app.execute_command("edit/undo").expect("undo keep first");
    assert_eq!(app.shell.doc.script().events().count(), 3);

    // 2. Join: As Karaoke
    app.shell.doc.set_selection(Some(0), &[0, 1]);
    app.execute_command("edit/line/join/as_karaoke")
        .expect("join as karaoke");
    assert_eq!(app.shell.doc.script().events().count(), 2);
    assert!(
        app.shell
            .doc
            .script()
            .events()
            .next()
            .expect("ev0")
            .text()
            .contains(r"{\k100}Alpha")
    );
    app.execute_command("edit/undo").expect("undo karaoke");

    // 3. Split by \N
    app.shell.doc.set_selection(Some(2), &[2]);
    app.execute_command("edit/line/split/by_newline")
        .expect("split by newline");
    assert_eq!(app.shell.doc.script().events().count(), 4);
    assert_eq!(
        app.shell.doc.script().events().nth(2).expect("ev2").text(),
        "Line one"
    );
    assert_eq!(
        app.shell.doc.script().events().nth(3).expect("ev3").text(),
        "Line two"
    );
    app.execute_command("edit/undo").expect("undo split");

    // 4. Split at cursor (real edit-box cursor in Vietnamese text with diacritics)
    let vi_script = parse_ass(
        "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:05.00,Default,,0,0,0,,Tiếng Việt đẹp\nDialogue: 0,0:00:06.00,0:00:10.00,Default,,0,0,0,,{\\b1}Xin chào bạn\n",
    )
    .value;
    let mut vi_app = EditorApp::new(vi_script);
    vi_app.shell.doc.set_selection(Some(0), &[0]);
    vi_app.shell.editbox.set_cursor_char_index(Some(3));
    vi_app
        .execute_command("edit/line/split/estimate")
        .expect("split at Vietnamese cursor");
    assert_eq!(vi_app.shell.doc.script().events().count(), 3);
    assert_eq!(
        vi_app
            .shell
            .doc
            .script()
            .events()
            .next()
            .expect("ev0")
            .text(),
        "Tiế"
    );
    assert_eq!(
        vi_app
            .shell
            .doc
            .script()
            .events()
            .nth(1)
            .expect("ev1")
            .text(),
        "ng Việt đẹp"
    );

    // 5. Split with no cursor (grid focus): nearest word boundary, never inside `{...}`
    vi_app.shell.doc.set_selection(Some(2), &[2]);
    vi_app.shell.editbox.set_cursor_char_index(None);
    vi_app
        .execute_command("edit/line/split/estimate")
        .expect("split no cursor");
    assert_eq!(vi_app.shell.doc.script().events().count(), 4);
    assert!(
        vi_app
            .shell
            .doc
            .script()
            .events()
            .nth(2)
            .expect("ev2")
            .text()
            .starts_with(r"{\b1}")
    );
}

#[test]
fn video_details_ycbcr_mismatch_and_export_end_to_end() {
    let mut app = EditorApp::new(build_demo_script(6));

    // 1. Video Details dialog
    app.execute_command("video/details")
        .expect("open video details");
    assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::VideoDetails));
    assert_eq!(app.shell.video_details.width, 320);
    assert_eq!(app.shell.video_details.height, 180);

    // 2. YCbCr Matrix mismatch prompt + undoable update
    let mismatch = detect_ycbcr_mismatch(app.shell.doc.script(), YCbCrMatrix::Tv709, 1920, 1080)
        .expect("mismatch detected");
    assert_eq!(mismatch.video_matrix, YCbCrMatrix::Tv709);
    let cmd = build_set_ycbcr_command(app.shell.doc.script(), YCbCrMatrix::Tv709);
    app.shell
        .doc
        .commit("set YCbCr Matrix", cmd, document::CommitType::SCRIPT_INFO)
        .expect("commit ycbcr");
    assert_eq!(
        app.shell
            .doc
            .script()
            .script_info()
            .expect("info")
            .get("YCbCr Matrix"),
        Some("TV.709")
    );
    app.execute_command("edit/undo").expect("undo ycbcr");
    assert_eq!(
        app.shell
            .doc
            .script()
            .script_info()
            .expect("info")
            .get("YCbCr Matrix"),
        None
    );

    // 3. Export dialog command + disk export with framerate transform & Clean Script Info
    app.execute_command("subtitle/export")
        .expect("open export dialog");
    assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::Export));

    let dir = tempdir().expect("tempdir");
    let out_ass = dir.path().join("exported.ass");
    let opts = ExportOptions {
        format: ExportFormat::Ass,
        framerate: FramerateTransformConfig {
            enabled: true,
            mode: FramerateTransformMode::CfrToCfr,
            input_fps: 24.0,
            output_fps: 25.0,
            reverse: false,
        },
        clean_info: CleanScriptInfoConfig::default(),
    };
    let summary = export_script_to_path(app.shell.doc.script(), &opts, &out_ass).expect("export");
    assert_eq!(summary.output_events, 6);
    assert!(out_ass.exists());
}
