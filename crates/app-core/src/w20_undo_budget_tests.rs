//! W20 [UPGRADE] crate-private regression tests: recovery, the default untitled line and the
//! video-attach script-properties rewrite must all keep the applied Preferences undo budget
//! (see also `tests/w20_undo_budget_paths.rs` for New / Open / MKV / second subtitle).

use super::*;

const MIB: usize = 1024 * 1024;
const RAW: &str = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,Synthetic recovered line\n";

fn app_with_budget(script: ScriptFile) -> EditorApp {
    let mut app = EditorApp::new_without_demo_media(script);
    app.shell.settings.general.undo_memory_mb = 16;
    app.shell.settings.general.undo_levels = 37;
    app.apply_prefs_to_shell();
    app
}

fn assert_budget(doc: &DocumentController, what: &str) {
    assert_eq!(doc.undo_max_bytes(), 16 * MIB, "{what}: memory cap");
    assert_eq!(doc.undo_min_steps(), 37, "{what}: level floor");
}

#[test]
fn w20_recovered_main_document_keeps_applied_undo_budget() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("w20.2026-01-01-00-00-00.AUTOSAVE.ass");
    let mut app = app_with_budget(ScriptFile::new_default());
    app.recover_from_path_bytes(&path, RAW.as_bytes(), false);
    assert!(app.shell.doc.is_dirty(), "recovered doc stays dirty");
    assert_budget(&app.shell.doc, "Recover main");
}

#[test]
fn w20_recovered_second_subtitle_keeps_applied_undo_budget() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir
        .path()
        .join("w20.second.2026-01-01-00-00-00.AUTOSAVE.ass");
    let mut app = app_with_budget(ScriptFile::new_default());
    app.recover_from_path_bytes(&path, RAW.as_bytes(), true);
    let sec = app.second_sub.as_ref().expect("recovered second subtitle");
    assert_budget(&sec.doc, "Recover second");
}

#[test]
fn w20_default_untitled_line_keeps_applied_undo_budget() {
    let mut app = app_with_budget(ScriptFile::new_default());
    assert_eq!(app.shell.doc.script().events().count(), 0);
    app.ensure_default_untitled_line();
    assert_eq!(app.shell.doc.script().events().count(), 1);
    assert_budget(&app.shell.doc, "Default untitled line");
}

#[test]
fn w20_video_attach_script_properties_rewrite_keeps_applied_undo_budget() {
    // An untouched blank untitled script (one empty line, no PlayRes) adopts the video resolution
    // on attach, which rebuilds the document.
    let blank = RAW.replace("Synthetic recovered line", "");
    let mut app = app_with_budget(ass_core::parse_ass(&blank).value);
    app.video = Box::new(DummyVideoProvider::new(1280, 720, 240, 24));
    let tc = keyframes::Timecodes::from_cfr(24_000, 1_001).expect("cfr");
    app.shell.attach_video(tc, 240, vec![0], 1280, 720);
    app.video_path = Some(PathBuf::from("w20_props.mkv"));
    file_menu::on_video_attached(&mut app);
    let props = script_props::ScriptProperties::from_script(app.shell.doc.script());
    assert_eq!((props.play_res_x, props.play_res_y), (1280, 720));
    assert_budget(&app.shell.doc, "Video attach props rewrite");
}
