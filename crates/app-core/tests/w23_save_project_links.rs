//! W23 CORE-04: a successful Save As must keep the four project sidecar references valid
//! on later saves. Only synthetic files under a temporary directory are opened or written.

use app_core::{AppError, EditorApp};
use ass_core::ScriptFile;
use std::fs;
use std::path::{Path, PathBuf};

const ASS: &str = "[Script Info]\nScriptType: v4.00+\n\n\
[Aegisub Project Garbage]\nVideo File: links/video.mkv\nAudio File: links/audio.wav\n\
Timecodes File: links/timecodes.txt\nKeyframes File: links/keyframes.txt\n\
Unrecognized Project Field: keep:  this\n\n\
[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,First\n\
Dialogue: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,Second\n";

const SIDECARS: [&str; 4] = ["video.mkv", "audio.wav", "timecodes.txt", "keyframes.txt"];

fn setup(root: &Path) -> (EditorApp, PathBuf, PathBuf) {
    let a = root.join("A");
    let dest_dir = root.join("B").join("nested");
    fs::create_dir_all(a.join("links")).expect("source links directory");
    fs::create_dir_all(&dest_dir).expect("nested destination");
    for name in SIDECARS {
        fs::write(a.join("links").join(name), b"synthetic").expect("sidecar");
    }
    let original = a.join("original.ass");
    fs::write(&original, ASS).expect("source");
    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    app.autosave_cfg = autosave::AutosaveConfig::from_base_dir(root);
    app.shell.settings.general.save_ui_state_in_script = true;
    app.shell.settings.general.autoload_linked_files = settings::LinkedFilesMode::Never;
    app.open_file(&original).expect("open fresh fixture");
    assert!(app.video_path.is_none());
    assert!(app.audio_path.is_none());
    (app, original, dest_dir)
}

fn assert_targets(script: &ScriptFile, saved_at: &Path, original: &Path) {
    let links = project::read_project_links(script);
    let parent = saved_at.parent().expect("script parent");
    let original_links = original.parent().expect("original parent").join("links");
    for (name, stored) in SIDECARS.into_iter().zip([
        links.video_file,
        links.audio_file,
        links.timecodes_file,
        links.keyframes_file,
    ]) {
        let stored = stored.expect("saved sidecar reference");
        let resolved =
            project::resolve_project_path(parent.to_str().expect("fixture path"), &stored);
        assert_eq!(
            fs::canonicalize(&resolved).unwrap_or_else(|err| panic!(
                "{name} saved in {} as {stored:?}: {err}",
                saved_at.display()
            )),
            fs::canonicalize(original_links.join(name)).expect("real sidecar"),
        );
    }
    assert_eq!(
        script
            .aegisub_garbage()
            .and_then(|g| g.get("Unrecognized Project Field")),
        Some("keep:  this")
    );
}

fn assert_saved(path: &Path, original: &Path) {
    let text = fs::read_to_string(path).expect("saved ASS");
    assert_targets(&ass_core::parse_ass(&text).value, path, original);
}

#[test]
fn w23_save_as_keeps_all_links_on_save_undo_redo_and_reopen() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (mut app, original, dest_dir) = setup(dir.path());

    // Control: same-directory Save As needs no rebase.
    let beside = original.with_file_name("beside.ass");
    app.save_as(&beside).expect("save beside original");
    assert_saved(&beside, &original);

    let moved = dest_dir.join("moved.ass");
    app.shell.doc.set_selection(Some(1), &[0, 1]);
    app.shell
        .doc
        .amend_text(1, "edit before Save As", "Before")
        .expect("edit");
    app.shell.doc.flush_amend().expect("commit text");
    let history_len = app.shell.doc.undo_len();
    let commit_id = app.shell.doc.commit_id();
    app.save_as(&moved).expect("first rebase");
    assert_saved(&moved, &original);
    assert_eq!(app.shell.doc.undo_len(), history_len);
    assert_eq!(app.shell.doc.commit_id(), commit_id);
    assert_eq!(app.shell.doc.active_line(), Some(1));
    assert_eq!(app.shell.doc.selection(), &[0, 1]);

    app.shell
        .doc
        .amend_text(1, "edit after Save As", "After")
        .expect("edit");
    assert_eq!(app.save().expect("Ctrl+S"), moved);
    assert_saved(&moved, &original);
    {
        let mut rows = app.shell.doc.script().events();
        let first = rows.next().expect("first dialogue");
        let second = rows.next().expect("second dialogue");
        assert_eq!(first.text(), "First");
        assert_eq!(second.text(), "After");
        assert_eq!(second.start().as_cs(), 300);
        assert_eq!(second.end().as_cs(), 400);
    }

    assert!(app.shell.doc.undo().expect("undo").is_some());
    assert_targets(app.shell.doc.script(), &moved, &original);
    assert!(app.shell.doc.redo().expect("redo").is_some());
    assert_targets(app.shell.doc.script(), &moved, &original);
    app.save().expect("second Ctrl+S");
    assert_saved(&moved, &original);

    let third_dir = dir.path().join("C");
    fs::create_dir(&third_dir).expect("third directory");
    let third = third_dir.join("third.ass");
    app.save_as(&third).expect("second rebase");
    assert_saved(&third, &original);
    app.open_file(&third).expect("reopen");
    app.save().expect("save reopened");
    assert_saved(&third, &original);
    assert_eq!(fs::read(&original).expect("original bytes"), ASS.as_bytes());
}

#[test]
fn w23_save_as_failure_and_lossy_cancel_do_not_advance_link_base() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (mut app, original, dest_dir) = setup(dir.path());

    // Rename cannot replace an existing directory, even if the save lock is acquired.
    let failed = dest_dir.join("directory.ass");
    fs::create_dir(&failed).expect("directory target");
    assert!(app.save_as(&failed).is_err());
    assert!(failed.is_dir());
    assert_eq!(app.current_path.as_deref(), Some(original.as_path()));
    assert_targets(app.shell.doc.script(), &original, &original);

    app.shell.doc.set_encoding_metadata("Windows-1252", false);
    app.shell
        .doc
        .amend_text(0, "unmappable", "Emoji \u{1f642}")
        .expect("edit");
    let dest = dest_dir.join("confirmed.ass");
    assert!(matches!(
        app.save_as(&dest),
        Err(AppError::UnmappableEncoding { .. })
    ));
    app.execute_command("dialog/lossy_encoding/cancel")
        .expect("cancel");
    assert_eq!(app.current_path.as_deref(), Some(original.as_path()));
    assert_targets(app.shell.doc.script(), &original, &original);
    assert!(app.shell.doc.is_dirty());
    assert!(!dest.exists());

    assert!(matches!(
        app.save_as(&dest),
        Err(AppError::UnmappableEncoding { .. })
    ));
    app.execute_command("dialog/lossy_encoding/save_utf8")
        .expect("confirm UTF-8");
    assert_saved(&dest, &original);
    app.shell
        .doc
        .amend_text(0, "after UTF-8 confirmation", "Saved again")
        .expect("edit");
    app.save().expect("Ctrl+S after confirmed encoding change");
    assert_saved(&dest, &original);
}

#[test]
fn w23_save_as_without_ui_state_keeps_existing_serialization_policy() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (mut app, original, dest_dir) = setup(dir.path());
    app.shell.settings.general.save_ui_state_in_script = false;
    app.shell.doc.set_selection(Some(1), &[1]);
    let beside = original.with_file_name("no-ui-state-beside.ass");
    app.save_as(&beside).expect("save beside original");
    assert_eq!(
        fs::read(&beside).expect("beside"),
        fs::read(&original).expect("source")
    );

    let dest = dest_dir.join("no-ui-state.ass");
    app.save_as(&dest).expect("save without updating UI state");
    assert_saved(&dest, &original);
    let saved = fs::read_to_string(&dest).expect("dest text");
    assert!(
        !saved.contains("Active Line:") && !saved.contains("Scroll Position:"),
        "UI state must not be injected when !save_ui_state_in_script:\n{saved}"
    );
}
