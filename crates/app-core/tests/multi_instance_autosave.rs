use app_core::EditorApp;
use ass_core::{AssEvent, AssTime, ScriptFile};
use autosave::{SessionLock, discover_recoveries, write_atomic, write_autosave_now};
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

    let (lock, had_stale) = SessionLock::acquire_for_path(
        PathBuf::from(&autosave_dir).as_path(),
        Some(&doc_path),
        "shared",
    )
    .expect("child lock");
    assert!(!had_stale);
    assert!(lock.is_primary_owner());

    let _ = write_autosave_now(
        PathBuf::from(&autosave_dir).as_path(),
        lock.autosave_stem(),
        b"[Script Info]\nTitle: Primary Instance\n",
        1,
        None,
    )
    .expect("child autosave");

    write_atomic(&ready_file, format!("{}", std::process::id()).as_bytes()).expect("ready");
    std::thread::sleep(Duration::from_secs(30));
    drop(lock);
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
    let cmd = ass_core::EditCommand::InsertEvent {
        index: 1,
        event: AssEvent::dialogue(
            AssTime::from_cs(200),
            AssTime::from_cs(300),
            "Second window",
        ),
    };
    app.shell
        .doc
        .commit("add line", cmd, document::CommitType::TEXT)
        .expect("commit");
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

    child.kill().expect("kill child");
    let _ = child.wait();
    drop(app);
    let _ = fs::remove_dir_all(&base);
}
