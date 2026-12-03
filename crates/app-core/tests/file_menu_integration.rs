//! Integration tests for `app_core::file_menu` multi-format open/save, `EditorApp::open_file`
//! delegation, non-ASS Save safety, and extended Script Properties dialog apply/cancel.

#![forbid(unsafe_code)]

use app_core::EditorApp;
use app_core::dialogs_extra_bridge::process_pending_extra_actions;
use app_core::file_menu::{
    apply_extended_properties, open_subtitle_any_format, save_subtitle_any_format,
};
use app_core::media::{FileDialogs, PickKind};
use ass_core::{AssEvent, AssTime, ScriptFile};
use std::path::{Path, PathBuf};
use tempfile::tempdir;
use ui_dialogs::ActiveDialog;

struct MockSaveDialog {
    save_dest: PathBuf,
}

impl FileDialogs for MockSaveDialog {
    fn pick_file(&mut self, _kind: PickKind) -> Option<PathBuf> {
        None
    }

    fn pick_save(&mut self, _default_name: &str) -> Option<PathBuf> {
        Some(self.save_dest.clone())
    }
}

#[test]
fn open_and_save_all_seven_subtitle_formats_through_app_core() {
    let dir = tempdir().expect("tempdir");
    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(350),
            "Xin chào thế giới!".to_owned(),
        ));
    let mut app = EditorApp::new_without_demo_media(script);

    for ext in ["ass", "ssa", "srt", "sub", "txt", "ttxt", "vtt"] {
        let path = dir.path().join(format!("sample.{ext}"));
        save_subtitle_any_format(&mut app, &path, "UTF-8").expect("save format");
        assert!(path.exists(), "saved {ext}");

        let mut reader_app = EditorApp::new_without_demo_media(ScriptFile::new_default());
        open_subtitle_any_format(&mut reader_app, &path, None).expect("open format");
        let events: Vec<&str> = reader_app
            .shell
            .doc
            .script()
            .events()
            .filter(|e| e.kind() == ass_core::EventKind::Dialogue)
            .map(AssEvent::text)
            .collect();
        assert!(
            events.iter().any(|t| t.contains("Xin chào thế giới!")),
            "round-trip text preserved for {ext}: {events:?}"
        );
        assert_eq!(reader_app.shell.file_menu.recent_files.first(), Some(&path));
    }

    // Explicit encoding override works on UTF-16LE.
    let v_path = dir.path().join("viet_utf16.srt");
    save_subtitle_any_format(&mut app, &v_path, "UTF-16LE").expect("save utf16le");
    let mut enc_app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    open_subtitle_any_format(&mut enc_app, &v_path, Some("UTF-16LE")).expect("open utf16le");
    let texts: Vec<&str> = enc_app
        .shell
        .doc
        .script()
        .events()
        .map(AssEvent::text)
        .collect();
    assert!(texts.iter().any(|t| t.contains("Xin chào thế giới!")));
}

#[test]
fn editor_app_open_file_delegates_all_subtitle_formats_and_choose_encoding() {
    let dir = tempdir().expect("tempdir");
    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(350),
            "Subtitle format corpus line".to_owned(),
        ));
    let mut writer_app = EditorApp::new_without_demo_media(script);

    for ext in ["ass", "ssa", "srt", "sub", "txt", "ttxt", "vtt"] {
        let path = dir.path().join(format!("open_via_app.{ext}"));
        save_subtitle_any_format(&mut writer_app, &path, "UTF-8").expect("save fixture");

        let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
        app.open_file(&path).expect("EditorApp::open_file");
        let events: Vec<&str> = app
            .shell
            .doc
            .script()
            .events()
            .filter(|e| e.kind() == ass_core::EventKind::Dialogue)
            .map(AssEvent::text)
            .collect();
        assert!(
            events
                .iter()
                .any(|t| t.contains("Subtitle format corpus line")),
            "EditorApp::open_file failed for {ext}: {events:?}"
        );
        if ext == "ass" {
            assert_eq!(app.current_path.as_deref(), Some(path.as_path()));
        } else {
            assert_eq!(app.current_path, None);
            assert_eq!(app.shell.script_name, "open_via_app.ass");
        }
    }

    // ChooseEncoding confirmation on a non-ASS format (.vtt) delegates to open_subtitle_any_format.
    let vtt_path = dir.path().join("charset_test.vtt");
    save_subtitle_any_format(&mut writer_app, &vtt_path, "UTF-8").expect("save vtt");
    let mut enc_app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    "UTF-8".clone_into(&mut enc_app.shell.choose_encoding.selected_encoding);
    enc_app.shell.pending_encoding_open = Some((vtt_path, String::new()));
    process_pending_extra_actions(&mut enc_app);
    assert!(
        enc_app
            .shell
            .doc
            .script()
            .events()
            .any(|e| e.text().contains("Subtitle format corpus line"))
    );
    assert_eq!(enc_app.current_path, None);
    assert_eq!(enc_app.shell.script_name, "charset_test.ass");
}

#[test]
fn ctrl_s_on_opened_srt_does_not_overwrite_original_srt() {
    let dir = tempdir().expect("tempdir");
    let srt_path = dir.path().join("episode01.srt");
    let srt_bytes = b"1\n00:00:01,000 --> 00:00:03,000\nOriginal SRT line\n";
    std::fs::write(&srt_path, srt_bytes).expect("write srt");

    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    app.open_file(&srt_path).expect("open srt");
    assert_eq!(app.current_path, None);
    assert_eq!(app.shell.script_name, "episode01.ass");

    // Ctrl+S without a save dialog must fail instead of overwriting the .srt.
    assert!(app.execute_command("subtitle/save").is_err());
    assert_eq!(std::fs::read(&srt_path).expect("read srt"), srt_bytes);

    // Ctrl+S with Save As dialog writes .ass to the chosen path, leaving .srt untouched.
    let ass_out = dir.path().join("episode01.ass");
    app.file_dialogs = Some(Box::new(MockSaveDialog {
        save_dest: ass_out.clone(),
    }));
    assert!(app.save_or_save_as().expect("save_or_save_as"));
    assert!(ass_out.exists());
    assert_eq!(
        std::fs::read(&srt_path).expect("read srt after save"),
        srt_bytes
    );
    assert_eq!(app.current_path.as_deref(), Some(Path::new(&ass_out)));
}

#[test]
fn apply_extended_properties_writes_all_eight_script_fields_and_layout_res() {
    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    app.shell.execute_command("subtitle/properties");
    app.shell.dialogs.models.properties.title = "Episode 01".to_owned();
    app.shell.dialogs.properties_extra.original_script = "HLouis".to_owned();
    app.shell.dialogs.properties_extra.translation = "Team VI".to_owned();
    app.shell.dialogs.properties_extra.editing = "Editor A".to_owned();
    app.shell.dialogs.properties_extra.timing = "Timer B".to_owned();
    app.shell.dialogs.properties_extra.synch_point = "0:00:00".to_owned();
    app.shell.dialogs.properties_extra.updated_by = "Updater C".to_owned();
    app.shell.dialogs.properties_extra.update_details = "v2".to_owned();
    app.shell.dialogs.properties_extra.layout_res_x = 1920;
    app.shell.dialogs.properties_extra.layout_res_y = 1080;

    apply_extended_properties(&mut app).expect("apply extended props");
    let parsed = script_props::ScriptProperties::from_script(app.shell.doc.script());
    assert_eq!(parsed.title.as_deref(), Some("Episode 01"));
    assert_eq!(parsed.original_script, "HLouis");
    assert_eq!(parsed.original_translation, "Team VI");
    assert_eq!(parsed.original_editing, "Editor A");
    assert_eq!(parsed.original_timing, "Timer B");
    assert_eq!(parsed.synch_point, "0:00:00");
    assert_eq!(parsed.updated_by, "Updater C");
    assert_eq!(parsed.update_details, "v2");
    assert_eq!(parsed.layout_res_x, Some(1920));
    assert_eq!(parsed.layout_res_y, Some(1080));
}

#[test]
fn properties_ok_is_one_undo_step_and_cancel_changes_nothing() {
    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    let initial_props = script_props::ScriptProperties::from_script(app.shell.doc.script());
    let undo_initial = app.shell.doc.undo_len();

    // Open Properties, edit fields, then Cancel (close without apply) -> nothing changes.
    app.shell.execute_command("subtitle/properties");
    assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::Properties));
    app.shell.dialogs.models.properties.title = "Cancelled Title".to_owned();
    app.shell.dialogs.properties_extra.original_script = "Cancelled".to_owned();
    app.shell.dialogs.open = None;
    assert_eq!(app.shell.doc.undo_len(), undo_initial);
    assert_eq!(
        script_props::ScriptProperties::from_script(app.shell.doc.script()),
        initial_props
    );

    // Re-open Properties, edit every field, then OK ("dialog/properties/apply") -> 1 undo step.
    app.shell.execute_command("subtitle/properties");
    app.shell.dialogs.models.properties.title = "Applied Title".to_owned();
    app.shell.dialogs.models.properties.play_res_x = 1920;
    app.shell.dialogs.models.properties.play_res_y = 1080;
    app.shell.dialogs.models.properties.ycbcr_matrix = "TV.709".to_owned();
    app.shell.dialogs.models.properties.wrap_style = 2;
    app.shell.dialogs.models.properties.scaled_border_and_shadow = false;
    app.shell.dialogs.properties_extra.original_script = "HLouis".to_owned();
    app.shell.dialogs.properties_extra.translation = "Team VI".to_owned();
    app.shell.dialogs.properties_extra.editing = "Editor A".to_owned();
    app.shell.dialogs.properties_extra.timing = "Timer B".to_owned();
    app.shell.dialogs.properties_extra.synch_point = "0:00:05".to_owned();
    app.shell.dialogs.properties_extra.updated_by = "Updater C".to_owned();
    app.shell.dialogs.properties_extra.update_details = "v3".to_owned();
    app.shell.dialogs.properties_extra.layout_res_x = 1280;
    app.shell.dialogs.properties_extra.layout_res_y = 720;

    app.execute_command("dialog/properties/apply")
        .expect("apply properties");
    assert_eq!(app.shell.doc.undo_len(), undo_initial + 1);
    let after = script_props::ScriptProperties::from_script(app.shell.doc.script());
    assert_eq!(after.title.as_deref(), Some("Applied Title"));
    assert_eq!(after.play_res_x, 1920);
    assert_eq!(after.play_res_y, 1080);
    assert_eq!(after.layout_res_x, Some(1280));
    assert_eq!(after.layout_res_y, Some(720));
    assert_eq!(after.ycbcr_matrix, Some(script_props::YCbCrMatrix::Tv709));
    assert_eq!(after.wrap_style, Some(script_props::WrapStyle::NoWrap));
    assert_eq!(after.scaled_border_and_shadow, Some(false));
    assert_eq!(after.original_script, "HLouis");
    assert_eq!(after.original_translation, "Team VI");
    assert_eq!(after.original_editing, "Editor A");
    assert_eq!(after.original_timing, "Timer B");
    assert_eq!(after.synch_point, "0:00:05");
    assert_eq!(after.updated_by, "Updater C");
    assert_eq!(after.update_details, "v3");

    // Single undo restores everything.
    app.execute_command("edit/undo").expect("undo properties");
    assert_eq!(
        script_props::ScriptProperties::from_script(app.shell.doc.script()),
        initial_props
    );
}
