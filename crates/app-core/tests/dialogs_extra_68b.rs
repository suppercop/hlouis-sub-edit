//! Integration tests for Patch 68b: Attachments Manager (undoable via `EditCommand`), Missing Fonts
//! Check (`FontProvider`), Charset Detection + Choose Encoding dialog, Paste-Over, and Sort Lines.

use app_core::dialogs_extra_bridge::{apply_paste_over, process_pending_extra_actions};
use app_core::{EditorApp, build_demo_script};
use ass_core::parse_ass;
use edit_ops::{PasteOverMask, SortKey, stable_sort};
use egui::Vec2;
use egui_kittest::Harness;
use playback::Clock;
use tempfile::tempdir;
use ui_dialogs::ActiveDialog;
use ui_dialogs_extra::{
    AttachmentKind, ChooseEncodingAction, build_attach_command, build_delete_attachment_command,
    extract_attachment_bytes, list_attachments,
};

struct ZeroClock;
impl Clock for ZeroClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

#[test]
fn fonts_check_uses_editor_app_font_provider() {
    let script = parse_ass(
        "[Script Info]\nScriptType: v4.00+\n\n\
         [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\
         Style: Missing,UninstalledSuperFont,44,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,8,10,10,10,1\n\n\
         [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
         Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,Installed font\n\
         Dialogue: 0,0:00:04.00,0:00:06.00,Missing,,0,0,0,,Missing font line\n",
    )
    .value;
    let mut app = EditorApp::new(script);
    app.execute_command("tool/fonts_collector")
        .expect("open fonts check");
    assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::FontsCheck));

    let mut harness = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            app.show(ui, &ZeroClock);
            let rep = app.shell.fonts_check.report.as_ref().expect("font report");
            assert_eq!(rep.missing_fonts.len(), 1);
            assert_eq!(rep.missing_fonts[0].spec.family, "UninstalledSuperFont");
        });
    harness.run();
}

#[test]
fn charset_detection_auto_opens_confident_sjis_and_prompts_when_unsure() {
    let dir = tempdir().expect("tempdir");

    // 1. Confident Shift-JIS opens directly without prompting and reports encoding in status bar
    let sjis_path = dir.path().join("confident_sjis.ass");
    let mut sjis_bytes = b"[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,".to_vec();
    sjis_bytes.extend_from_slice(&[
        0x82, 0xB1, 0x82, 0xF1, 0x82, 0xC9, 0x82, 0xBF, 0x82, 0xCD, b'\n',
    ]);
    std::fs::write(&sjis_path, &sjis_bytes).expect("write sjis ass");

    let mut app = EditorApp::new(build_demo_script(4));
    app.open_file(&sjis_path).expect("auto-open sjis");
    assert_eq!(app.shell.dialogs.open, None);
    assert!(app.shell.status_message.contains("Shift_JIS"));
    assert_eq!(
        app.shell.doc.script().events().next().expect("ev0").text(),
        "こんにちは"
    );

    // 2. Ambiguous single-byte Latin/VISCII without BOM triggers Choose Encoding dialog
    let ambig_path = dir.path().join("ambiguous_latin.ass");
    let mut ambig_bytes = b"[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,Caf".to_vec();
    ambig_bytes.extend_from_slice(&[0xE9, b'\n']);
    std::fs::write(&ambig_path, &ambig_bytes).expect("write ambiguous ass");

    app.open_file(&ambig_path).expect("open triggers prompt");
    assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::ChooseEncoding));

    "windows-1252".clone_into(&mut app.shell.choose_encoding.selected_encoding);
    if let ChooseEncodingAction::Confirm {
        path, decoded_text, ..
    } = app.shell.choose_encoding.confirm()
    {
        app.shell.pending_encoding_open = Some((path, decoded_text));
        app.shell.dialogs.open = None;
    } else {
        panic!("expected Confirm");
    }
    process_pending_extra_actions(&mut app);
    assert_eq!(
        app.shell.doc.script().events().next().expect("ev0").text(),
        "Café"
    );
}

#[test]
fn attachments_undoable_plus_paste_over_and_sort_end_to_end() {
    let mut app = EditorApp::new(build_demo_script(6));

    // 1. Attachments attach / extract / delete via doc.commit (undoable without wiping history!)
    app.execute_command("subtitle/attachment")
        .expect("open attachments");
    assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::Attachments));
    let attach_cmd = build_attach_command(
        app.shell.doc.script(),
        AttachmentKind::Font,
        "Test.ttf",
        b"TTFDATA",
    );
    app.shell
        .doc
        .commit(
            "attach Test.ttf",
            attach_cmd,
            document::CommitType::EVERYTHING,
        )
        .expect("commit attach");
    assert_eq!(list_attachments(app.shell.doc.script()).len(), 1);
    assert_eq!(
        extract_attachment_bytes(app.shell.doc.script(), AttachmentKind::Font, "Test.ttf")
            .expect("extract"),
        b"TTFDATA"
    );

    // Undo removes attachment cleanly
    app.execute_command("edit/undo").expect("undo attach");
    assert_eq!(list_attachments(app.shell.doc.script()).len(), 0);
    // Redo restores attachment cleanly
    app.execute_command("edit/redo").expect("redo attach");
    assert_eq!(list_attachments(app.shell.doc.script()).len(), 1);

    // Delete is also undoable
    let del_cmd =
        build_delete_attachment_command(app.shell.doc.script(), AttachmentKind::Font, "Test.ttf")
            .expect("del cmd");
    app.shell
        .doc
        .commit("delete Test.ttf", del_cmd, document::CommitType::EVERYTHING)
        .expect("commit delete");
    assert_eq!(list_attachments(app.shell.doc.script()).len(), 0);
    app.execute_command("edit/undo").expect("undo delete");
    assert_eq!(list_attachments(app.shell.doc.script()).len(), 1);

    // 2. Paste-Over dialog command + masked apply
    app.shell.doc.set_selection(Some(0), &[0]);
    app.execute_command("edit/line/copy").expect("copy line 0");
    app.shell.doc.set_selection(Some(1), &[1]);
    app.execute_command("edit/line/paste/over")
        .expect("open paste over dialog");
    assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::PasteOver));
    let orig_text_1 = app
        .shell
        .doc
        .script()
        .events()
        .nth(1)
        .expect("ev1")
        .text()
        .to_owned();
    apply_paste_over(&mut app, PasteOverMask::times_only()).expect("paste over times");
    let ev0 = app.shell.doc.script().events().next().expect("ev0");
    let ev1 = app.shell.doc.script().events().nth(1).expect("ev1");
    assert_eq!(ev1.start(), ev0.start());
    assert_eq!(ev1.text(), orig_text_1);

    // 3. Sort dialog command + reverse sort
    app.execute_command("subtitle/sort/dialog")
        .expect("open sort dialog");
    assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::SortLines));
    let cmd = stable_sort(app.shell.doc.script(), SortKey::Start, true, None).expect("sort");
    app.shell
        .doc
        .commit("sort reverse", cmd, document::CommitType::ORDER)
        .expect("commit sort");
    app.sync_ui_from_doc();
    let starts: Vec<u32> = app
        .shell
        .doc
        .script()
        .events()
        .map(|e| e.start().as_cs())
        .collect();
    assert!(starts.windows(2).all(|w| w[0] >= w[1]));
}
