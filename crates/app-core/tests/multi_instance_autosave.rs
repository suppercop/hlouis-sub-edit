use app_core::EditorApp;
use ass_core::{AssEvent, AssTime, ScriptFile};
use autosave::{discover_recoveries, namespaced_doc_stem, write_atomic};
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

#[test]
fn helper_hold_doc_lock_for_editor_app() {
    let Ok(autosave_dir) = std::env::var("HLOUIS_APP_LOCK_DIR") else {
        return;
    };
    let doc_path = PathBuf::from(std::env::var("HLOUIS_APP_LOCK_DOC").expect("doc env"));
    let ready_file = PathBuf::from(std::env::var("HLOUIS_APP_LOCK_READY").expect("ready env"));

    let mut app = EditorApp::new(ScriptFile::new_default());
    app.autosave_cfg.autosave_dir = PathBuf::from(autosave_dir);
    app.autosave_cfg.backup_dir = doc_path.with_file_name("autoback");
    app.shell.autosave_interval_ns = 1;
    app.open_file(&doc_path).expect("open in primary editor");
    assert!(app.open_in_other_window_notice.is_none());
    insert_line(&mut app, "Primary Instance");
    app.poll_autosave(100_000_000_000)
        .expect("queue child autosave");
    app.flush_autosave().expect("child autosave").expect("path");

    write_atomic(&ready_file, format!("{}", std::process::id()).as_bytes()).expect("ready");
    let deadline = Instant::now() + Duration::from_secs(12);
    while !ready_file.with_extension("save").exists() {
        assert!(Instant::now() < deadline, "parent never requested save");
        std::thread::sleep(Duration::from_millis(10));
    }
    app.save().expect("primary saves the shared document");
    write_atomic(&ready_file.with_extension("saved"), b"done").expect("save acknowledged");
    std::thread::sleep(Duration::from_secs(30));
}

fn insert_line(app: &mut EditorApp, text: &str) {
    let cmd = ass_core::EditCommand::InsertEvent {
        index: 1,
        event: AssEvent::dialogue(AssTime::from_cs(200), AssTime::from_cs(300), text),
    };
    app.shell
        .doc
        .commit("add line", cmd, document::CommitType::TEXT)
        .expect("commit");
}

#[test]
fn editor_app_exposes_non_blocking_other_window_notice_and_isolates_autosaves() {
    let base =
        std::env::temp_dir().join(format!("hlouis_app_multi_instance_{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let autosave_dir = base.join("autosave");
    let doc_path = base.join("shared.ass");
    let ready_file = base.join("ready.txt");
    write_atomic(
        &doc_path,
        b"[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Initial\n",
    )
    .expect("write doc");
    fs::create_dir(base.join("autoback")).expect("backup directory");
    std::thread::sleep(Duration::from_millis(20));

    let exe = std::env::current_exe().expect("current_exe");
    let mut child = Command::new(&exe)
        .args([
            "--exact",
            "helper_hold_doc_lock_for_editor_app",
            "--nocapture",
        ])
        .env("HLOUIS_APP_LOCK_DIR", &autosave_dir)
        .env("HLOUIS_APP_LOCK_DOC", &doc_path)
        .env("HLOUIS_APP_LOCK_READY", &ready_file)
        .spawn()
        .expect("spawn child");

    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready_file.exists() {
        assert!(Instant::now() < deadline, "child did not signal ready");
        std::thread::sleep(Duration::from_millis(20));
    }
    let child_pid: u32 = fs::read_to_string(&ready_file)
        .expect("read ready")
        .trim()
        .parse()
        .expect("pid");

    let mut app = EditorApp::new(ScriptFile::new_default());
    app.autosave_cfg.autosave_dir.clone_from(&autosave_dir);
    app.autosave_cfg.max_keep = 1;
    app.shell.autosave_interval_ns = 1;

    // Opening the already-open file succeeds without blocking and exposes a non-blocking notice.
    app.open_file(&doc_path).expect("open_file");
    let notice = app
        .open_in_other_window_notice
        .as_deref()
        .expect("expected open_in_other_window_notice");
    assert!(
        notice.contains("another window") && notice.contains(&child_pid.to_string()),
        "unexpected notice: {notice}"
    );
    assert_eq!(app.notice.as_deref(), Some(notice));

    // Edit and trigger autosave in the second instance; must not overwrite/prune child's autosave.
    insert_line(&mut app, "Second window");
    let _ = app.poll_autosave(100_000_000_000).expect("poll autosave");
    let saved_auto = app
        .flush_autosave()
        .expect("flush autosave")
        .expect("autosave path");
    assert!(saved_auto.exists());

    let report = discover_recoveries(&autosave_dir, "shared", Some(&doc_path)).expect("discover");
    assert_eq!(
        report.candidates.len(),
        2,
        "both instances' autosaves must coexist: {:?}",
        report.candidates
    );
    write_atomic(&ready_file.with_extension("save"), b"save").expect("request primary save");
    while !ready_file.with_extension("saved").exists() {
        assert!(Instant::now() < deadline, "primary did not save");
        std::thread::sleep(Duration::from_millis(10));
    }
    let err = app.save().expect_err("stale editor must not overwrite");
    assert!(err.to_string().contains("changed on disk"));
    assert!(app.shell.doc.is_dirty());
    let saved = fs::read_to_string(&doc_path).expect("shared file");
    assert!(saved.contains("Primary Instance"));
    assert!(!saved.contains("Second window"));
    let backup = base.join("autoback").join(format!(
        "{}.ORIGINAL.ass",
        namespaced_doc_stem(Some(&doc_path), "shared")
    ));
    let last_good = fs::read_to_string(backup).expect("last-good copy");
    assert!(last_good.contains("Initial"));
    assert!(!last_good.contains("Primary Instance"));
    let separate = base.join("second.ass");
    app.save_as(&separate).expect("save other edits separately");
    let saved = fs::read_to_string(separate).expect("second file");
    assert!(saved.contains("Second window"));
    assert!(!saved.contains("Primary Instance"));

    child.kill().expect("kill child");
    let _ = child.wait();
    drop(app);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn save_preserves_original_backup_across_repeated_saves_and_export_settings_writes_new_path() {
    let base = std::env::temp_dir().join(format!(
        "hlouis_app_backup_and_settings_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let doc_path = base.join("ep05.ass");
    let backup_dir = base.join("autoback");
    fs::create_dir_all(&backup_dir).expect("mkdir");
    write_atomic(
        &doc_path,
        b"[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,OriginalV0\n",
    )
    .expect("write initial");

    let mut app = EditorApp::new(ScriptFile::new_default());
    app.autosave_cfg.autosave_dir = base.join("autosave");
    app.autosave_cfg.backup_dir = backup_dir.clone();
    app.open_file(&doc_path).expect("open");
    insert_line(&mut app, "EditV1");
    app.save().expect("save 1");
    insert_line(&mut app, "EditV2");
    app.save().expect("save 2");

    let backup = backup_dir.join(format!(
        "{}.ORIGINAL.ass",
        namespaced_doc_stem(Some(&doc_path), "ep05")
    ));
    let orig = fs::read_to_string(&backup).expect("backup exists");
    assert!(orig.contains("OriginalV0"));
    assert!(!orig.contains("EditV1"));

    // Exporting unchanged settings to a different path must write the file even if current == baseline.
    let export_path = base.join("exported-settings.json");
    write_atomic(&export_path, b"{}").expect("seed");
    app.save_settings(&export_path).expect("save_settings");
    let exported = fs::read_to_string(&export_path).expect("read exported");
    assert!(exported.contains("schema_version"));

    drop(app);
    let _ = fs::remove_dir_all(&base);
}

// W21 I08: an external sync tool can replace a file without changing length or mtime.
fn replace_preserving_stamp(path: &std::path::Path, old: &str, new: &str) -> String {
    let stamp = fs::metadata(path).expect("stat").modified().expect("mtime");
    let before = fs::read_to_string(path).expect("read");
    let replacement = before.replace(old, new);
    assert_ne!(replacement, before);
    assert_eq!(replacement.len(), before.len());
    write_atomic(path, replacement.as_bytes()).expect("external replacement");
    fs::File::options()
        .write(true)
        .open(path)
        .expect("open")
        .set_modified(stamp)
        .expect("restore mtime");
    assert_eq!(
        fs::metadata(path).expect("stat").modified().expect("mtime"),
        stamp
    );
    replacement
}

fn exercise_stale_save(second: bool) {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("shared.ass");
    let other = dir.path().join("my-edits.ass");
    // Force the only difference past the first read buffer, preserving a UTF-8 BOM.
    let seed = format!(
        "\u{feff}[Script Info]\nScriptType: v4.00+\n;{}\n\n[Events]\n\
        Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
        Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,LOCAL_00\n",
        "x".repeat(600_000)
    );
    fs::write(&path, seed).expect("seed");
    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    app.autosave_cfg = autosave::AutosaveConfig::from_base_dir(dir.path());
    let doc = if second {
        app.set_second_subtitle_mode(second_sub::SecondSubMode::Editable);
        app.open_second_subtitle(&path).expect("open second");
        app.set_second_subtitle_edit_target(second_sub::EditTarget::Second);
        &mut app.second_sub.as_mut().expect("second").doc
    } else {
        app.open_file(&path).expect("open main");
        &mut app.shell.doc
    };
    assert_eq!(doc.effective_event_text(0), Some("LOCAL_00"));
    let external = replace_preserving_stamp(&path, "LOCAL_00", "OTHER_01");
    doc.amend_text(0, "typing", "LOCAL_02").expect("edit");
    let err = app
        .execute_command("subtitle/save")
        .expect_err("reject stale Ctrl+S");
    assert!(err.to_string().contains("changed on disk"), "{err}");
    assert_eq!(fs::read_to_string(&path).expect("external file"), external);
    let doc = if second {
        &app.second_sub.as_ref().expect("second").doc
    } else {
        &app.shell.doc
    };
    assert!(doc.is_dirty());
    assert_eq!(doc.effective_event_text(0), Some("LOCAL_02"));

    // A different destination is safe. Repeated saves must track the newly published bytes.
    app_core::file_menu::save_subtitle_any_format_for(&mut app, &other, "UTF-8", second, None)
        .expect("Save As");
    app.execute_command("subtitle/save")
        .expect("ordinary repeat save");
    let saved = fs::read_to_string(&other).expect("saved");
    assert!(saved.starts_with('\u{feff}') && saved.contains("LOCAL_02"));
    assert_eq!(
        fs::read_to_string(&path).expect("unmodified external file"),
        external
    );
    let newer = replace_preserving_stamp(&other, "LOCAL_02", "OTHER_03");
    let err = app_core::file_menu::save_subtitle_any_format_for(
        &mut app, &other, "UTF-16LE", second, None,
    )
    .expect_err("format menu must also reject stale files");
    assert!(err.to_string().contains("changed on disk"), "{err}");
    assert_eq!(
        fs::read_to_string(&other).expect("external edit after save"),
        newer
    );
}

#[test]
fn w21_save_guard_rejects_same_size_time_main() {
    exercise_stale_save(false);
}

#[test]
fn w21_save_guard_rejects_same_size_time_second() {
    exercise_stale_save(true);
}

#[test]
fn w21_save_guard_fails_closed_if_the_source_cannot_be_read() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("editing.ass");
    let moved = dir.path().join("moved.ass");
    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            "LOCAL_00",
        ));
    let mut app = EditorApp::new_without_demo_media(script);
    app.autosave_cfg = autosave::AutosaveConfig::from_base_dir(dir.path());
    app.save_as(&path).expect("initial save");
    app.shell
        .doc
        .amend_text(0, "typing", "LOCAL_02")
        .expect("edit");
    fs::rename(&path, &moved).expect("simulate source temporarily unavailable");
    assert!(matches!(app.save(), Err(app_core::AppError::Io(_))));
    assert!(app.shell.doc.is_dirty());
    assert!(!path.exists());
    fs::rename(&moved, &path).expect("restore source");
    app.save()
        .expect("retry after failed read released the lock");
    assert!(!app.shell.doc.is_dirty());
    assert!(
        fs::read_to_string(path)
            .expect("retry output")
            .contains("LOCAL_02")
    );
}

#[test]
fn w21_save_guard_never_overwrites_an_unread_suggested_track_name() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("episode.track2.ass");
    fs::write(&path, b"OTHER_01").expect("existing subtitle");
    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    app.autosave_cfg = autosave::AutosaveConfig::from_base_dir(dir.path());
    app.open_second_subtitle_script(
        ScriptFile::new_default(),
        Some(path.clone()),
        second_sub::SecondSubFormat::Ass,
    );
    app.set_second_subtitle_mode(second_sub::SecondSubMode::Editable);
    let err = app
        .save_second_subtitle()
        .expect_err("unread existing file");
    assert!(err.to_string().contains("changed on disk"), "{err}");
    assert_eq!(fs::read(&path).expect("still on disk"), b"OTHER_01");
    fs::rename(&path, dir.path().join("original.ass")).expect("free the suggested name");
    app.save_second_subtitle().expect("create new file");
    assert!(
        app.second_sub
            .as_ref()
            .expect("second")
            .disk_stamp()
            .is_some()
    );
}
