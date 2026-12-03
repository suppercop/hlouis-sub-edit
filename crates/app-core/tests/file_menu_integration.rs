//! Integration tests for append-only `app_core::file_menu` multi-format open/save and extended
//! Script Properties application.

#![forbid(unsafe_code)]

use app_core::EditorApp;
use app_core::file_menu::{
    apply_extended_properties, open_subtitle_any_format, save_subtitle_any_format,
};
use ass_core::{AssEvent, AssTime, ScriptFile};
use tempfile::tempdir;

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
