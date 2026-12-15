//! [UPGRADE] REL-01: exercise the panic path without a native window or a real profile.
use super::*;
use recovery::{FaultMode, RecoveryError, atomic_save_with_fsync};
use std::fs;

fn fixture(name: &str, dirty: bool) -> (EditorApp, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "hlouis-rel01-{name}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&dir).unwrap();
    let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
    app.autosave_cfg.autosave_dir = dir.join("session");
    if dirty {
        app.shell.doc.amend_text(0, "typing", "Main draft").unwrap();
        app.open_second_subtitle_script(
            EditorApp::default_untitled_script(),
            Some(dir.join("secondary.ass")),
            second_sub::SecondSubFormat::Ass,
        );
        app.set_second_subtitle_mode(second_sub::SecondSubMode::Editable);
        app.second_sub
            .as_mut()
            .unwrap()
            .doc
            .amend_text(0, "typing", "Second draft")
            .unwrap();
    }
    // Attaching Second creates a session lock. Keep it out of the snapshot directory under test.
    app.autosave_cfg.autosave_dir = dir.join("primary");
    (app, dir)
}

fn disk_error() -> RecoveryError {
    RecoveryError::Io(std::io::Error::other("REL-01 test disk full"))
}

#[test]
fn rel01_both_writes_failed_are_not_no_edits() {
    let (app, dir) = fixture("failed", true);
    let result =
        save_crash_recovery_files_with(&app, &dir.join("fallback"), |_, _| Err(disk_error()));
    let (_, message) = format_crash_recovery_message("test panic", &result, &app);
    drop(app);
    fs::remove_dir_all(dir).unwrap();
    assert!(
        matches!(result, CrashRecovery::Failed { ref saved, ref failures } if saved.is_empty() && failures.len() == 2)
    );
    assert!(!message.contains("no unsaved"), "{message}");
    assert!(
        message.contains("Main") && message.contains("Second"),
        "{message}"
    );
    assert_eq!(message.matches("REL-01 test disk full").count(), 4);
    assert!(message.contains("test panic"));
}

#[test]
fn rel01_main_saved_second_failed_reports_both() {
    let (app, dir) = fixture("partial", true);
    let mut main = PathBuf::new();
    let result = save_crash_recovery_files_with(&app, &dir.join("fallback"), |path, bytes| {
        if autosave::is_second_sub_autosave_filename(path.file_name().unwrap().to_str().unwrap()) {
            return Err(disk_error());
        }
        main = path.to_owned();
        atomic_save_with_fsync(path, bytes, FaultMode::None)
    });
    let (_, message) = format_crash_recovery_message("test panic", &result, &app);
    assert!(fs::read_to_string(&main).unwrap().contains("Main draft"));
    drop(app);
    fs::remove_dir_all(dir).unwrap();
    assert!(
        matches!(result, CrashRecovery::Failed { ref saved, ref failures } if saved.as_slice() == std::slice::from_ref(&main) && failures.len() == 1 && failures[0].second)
    );
    assert!(message.contains(&main.display().to_string()), "{message}");
    assert!(
        message.contains("Second") && message.contains("REL-01 test disk full"),
        "{message}"
    );
}

#[test]
fn rel01_fallback_mid_write_preserves_previous_snapshot() {
    let (app, dir) = fixture("fallback", true);
    fs::write(&app.autosave_cfg.autosave_dir, b"blocked directory").unwrap();
    let fallback = dir.join("fallback");
    fs::create_dir(&fallback).unwrap();
    let mut attempts = 0;
    let result = save_crash_recovery_files_with(&app, &fallback, |path, bytes| {
        assert_eq!(path.parent(), Some(fallback.as_path()));
        fs::write(path, b"previous good snapshot").unwrap();
        let interrupted = atomic_save_with_fsync(path, bytes, FaultMode::CrashMidWrite);
        assert_eq!(fs::read(path).unwrap(), b"previous good snapshot");
        attempts += 1;
        interrupted
    });
    let (_, message) = format_crash_recovery_message("test panic", &result, &app);
    drop(app);
    fs::remove_dir_all(dir).unwrap();
    assert!(
        matches!(result, CrashRecovery::Failed { ref saved, ref failures } if saved.is_empty() && failures.len() == 2)
    );
    assert_eq!(attempts, 2);
    assert_eq!(message.matches("mid-write").count(), 2, "{message}");
}

#[cfg(windows)]
#[test]
fn rel01_rename_denied_never_truncates_existing_snapshot() {
    use std::os::windows::fs::OpenOptionsExt as _;
    let (app, dir) = fixture("locked", false);
    let path = dir.join("previous.ass");
    fs::write(&path, b"known good").unwrap();
    // FILE_SHARE_READ | FILE_SHARE_WRITE: prevent rename, but a direct overwrite would succeed.
    let lock = fs::OpenOptions::new()
        .read(true)
        .share_mode(3)
        .open(&path)
        .unwrap();
    let result = write_recovery_ass_file(&path, b"new contents");
    drop(lock);
    let actual = fs::read(&path).unwrap();
    drop(app);
    fs::remove_dir_all(dir).unwrap();
    assert_eq!(actual, b"known good");
    assert!(result.is_err());
}

#[test]
fn rel01_no_edits_requires_no_writes() {
    let (app, dir) = fixture("clean", false);
    let result = save_crash_recovery_files_with(&app, &dir.join("fallback"), |_, _| {
        panic!("unexpected write")
    });
    let (_, message) = format_crash_recovery_message("test panic", &result, &app);
    drop(app);
    fs::remove_dir_all(dir).unwrap();
    assert!(matches!(result, CrashRecovery::NoEdits));
    assert!(message.contains("no unsaved subtitle edits"), "{message}");
}

#[test]
fn rel01_success_preserves_ass_bytes_and_lists_both_paths() {
    let (app, dir) = fixture("success", true);
    let (main, second) = app.crash_recovery_snapshots();
    let result = save_crash_recovery_files(&app);
    let (_, message) = format_crash_recovery_message("test panic", &result, &app);
    assert!(matches!(result, CrashRecovery::Saved(ref paths) if paths.len() == 2));
    let mut count = 0;
    for item in fs::read_dir(&app.autosave_cfg.autosave_dir).unwrap() {
        let path = item.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(name.ends_with("-CRASH-RECOVERY.ass"));
        let expected = if autosave::is_second_sub_autosave_filename(name) {
            &second
        } else {
            &main
        };
        assert_eq!(
            fs::read(&path).unwrap(),
            ass_core::serialize_ass(expected.as_ref().unwrap()).as_bytes()
        );
        assert!(message.contains(&path.display().to_string()), "{message}");
        count += 1;
    }
    drop(app);
    fs::remove_dir_all(dir).unwrap();
    assert_eq!(count, 2);
}

#[test]
fn rel01_main_failed_still_attempts_second_and_logs_in_vietnamese_profile() {
    // The real panic logger is process-wide. Exercise the production installation in an
    // isolated test harness, without competing subscribers from parallel shell tests.
    const CHILD: &str = "HLOUIS_REL01_LOG_CHILD";
    const TEST: &str = "crash_recovery_tests::rel01_main_failed_still_attempts_second_and_logs_in_vietnamese_profile";
    if std::env::var_os(CHILD).is_none() {
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            cmd.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        }
        let output = cmd
            .args(["--exact", TEST, "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed; 0 failed;"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let (mut app, dir) = fixture("reverse", true);
    app.shell.settings.general.language = "vi_VN".to_owned();
    app.shell.sync_runtime_from_prefs();
    let log = Arc::clone(&app.shell.ring_log);
    install_tracing_ring_layer(&log);
    let result = save_crash_recovery_files_with(&app, &dir.join("fallback"), |path, bytes| {
        if autosave::is_second_sub_autosave_filename(path.file_name().unwrap().to_str().unwrap()) {
            return write_recovery_ass_file(path, bytes);
        }
        Err(disk_error())
    });
    let (title, message) = format_crash_recovery_message("test panic", &result, &app);
    let CrashRecovery::Failed { saved, failures } = result else {
        panic!("expected partial failure")
    };
    assert_eq!(saved.len(), 1);
    assert_eq!(failures.len(), 1);
    assert!(!failures[0].second);
    assert!(
        fs::read_to_string(&saved[0])
            .unwrap()
            .contains("Second draft")
    );
    assert!(title.contains("nghiêm trọng"), "{title}");
    assert!(
        message.contains("Chỉ ghi được") && message.contains("Chính"),
        "{message}"
    );
    assert!(message.contains(&saved[0].display().to_string()));
    assert!(message.contains("REL-01 test disk full"));
    let entries = log.snapshot_filtered(log_window::LogLevel::Error, "", "REL-01 test disk full");
    assert_eq!(entries.len(), 1);
    assert!(entries[0].message.contains("Main"));
    assert_eq!(entries[0].target, "panic");
    assert!(
        entries[0]
            .message
            .contains(&failures[0].fallback.path.display().to_string())
    );
    let warnings =
        log.snapshot_filtered(log_window::LogLevel::Warn, "panic", "primary write failed");
    assert_eq!(warnings.len(), 1);
    assert!(
        warnings[0]
            .message
            .contains(&failures[0].primary.path.display().to_string())
    );
    assert_fallback_success_logs_primary(&app, &dir, &log);
    drop(app);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn rel01_unavailable_primary_and_fallback_report_both_errors() {
    let (app, dir) = fixture("blocked", true);
    let fallback = dir.join("fallback");
    fs::write(&app.autosave_cfg.autosave_dir, b"not a directory").unwrap();
    fs::write(&fallback, b"keep this").unwrap();
    let result = save_crash_recovery_files_with(&app, &fallback, write_recovery_ass_file);
    let (_, message) = format_crash_recovery_message("", &result, &app);
    let CrashRecovery::Failed { saved, failures } = result else {
        panic!("expected failure")
    };
    assert_eq!(saved, [] as [PathBuf; 0]);
    assert_eq!(failures.len(), 2);
    assert!(message.contains("No recovery copies could be saved"));
    assert_eq!(fs::read(&fallback).unwrap(), b"keep this");
    drop(app);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn rel01_fallback_success_creates_missing_directory() {
    let (app, dir) = fixture("redirected", true);
    let fallback = dir.join("fallback");
    fs::write(&app.autosave_cfg.autosave_dir, b"not a directory").unwrap();
    let report = save_crash_recovery_files_with(&app, &fallback, write_recovery_ass_file);
    let CrashRecovery::Saved(saved) = report else {
        panic!("expected both fallback files")
    };
    assert_eq!(saved.len(), 2);
    for path in saved {
        assert_eq!(path.parent(), Some(fallback.as_path()));
        assert!(fs::read_to_string(path).unwrap().contains("draft"));
    }
    drop(app);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn rel01_review_existing_primary_unwritable_saves_both_to_fallback() {
    let (app, dir) = fixture("retry", true);
    let primary = &app.autosave_cfg.autosave_dir;
    let fallback = dir.join("fallback");
    fs::create_dir(primary).unwrap();
    let result = save_crash_recovery_files_with(&app, &fallback, |path, bytes| {
        if path.parent() == Some(primary.as_path()) {
            return Err(disk_error());
        }
        write_recovery_ass_file(path, bytes)
    });
    let (_, message) = format_crash_recovery_message("", &result, &app);
    let CrashRecovery::Saved(paths) = result else {
        panic!("both documents must retry after primary write failures: {message}");
    };
    assert_eq!(paths.len(), 2);
    for (path, draft) in paths.iter().zip(["Main draft", "Second draft"]) {
        assert_eq!(path.parent(), Some(fallback.as_path()));
        assert!(fs::read_to_string(path).unwrap().contains(draft));
        assert!(message.contains(&path.display().to_string()), "{message}");
    }
    drop(app);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn rel01_review_main_fallback_does_not_redirect_second() {
    let (app, dir) = fixture("retry-mixed", true);
    let primary = &app.autosave_cfg.autosave_dir;
    let fallback = dir.join("fallback");
    fs::create_dir(primary).unwrap();
    let mut tried = Vec::new();
    let result = save_crash_recovery_files_with(&app, &fallback, |path, bytes| {
        let second =
            autosave::is_second_sub_autosave_filename(path.file_name().unwrap().to_str().unwrap());
        tried.push((path.parent().unwrap().to_owned(), second));
        if !second && path.parent() == Some(primary.as_path()) {
            return Err(disk_error());
        }
        write_recovery_ass_file(path, bytes)
    });
    let (_, message) = format_crash_recovery_message("", &result, &app);
    assert_eq!(
        tried,
        [
            (primary.clone(), false),
            (fallback.clone(), false),
            (primary.clone(), true)
        ]
    );
    let CrashRecovery::Saved(paths) = result else {
        panic!("expected complete success: {message}");
    };
    assert_eq!(paths.len(), 2);
    for (path, (folder, draft)) in paths.iter().zip([
        (fallback.as_path(), "Main draft"),
        (primary.as_path(), "Second draft"),
    ]) {
        assert_eq!(path.parent(), Some(folder));
        assert!(fs::read_to_string(path).unwrap().contains(draft));
        assert!(message.contains(&path.display().to_string()), "{message}");
    }
    assert!(!message.contains("Only some"), "{message}");
    drop(app);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn rel01_review_double_failure_reports_both_paths_and_reasons() {
    let (app, dir) = fixture("retry-failed", true);
    let primary = &app.autosave_cfg.autosave_dir;
    let fallback = dir.join("fallback");
    fs::create_dir(primary).unwrap();
    fs::create_dir(&fallback).unwrap();
    let mut attempted = Vec::new();
    let result = save_crash_recovery_files_with(&app, &fallback, |path, _| {
        let reason = if path.parent() == Some(primary.as_path()) {
            "primary I/O denied"
        } else {
            "fallback medium unavailable"
        };
        attempted.push((path.to_owned(), reason));
        Err(RecoveryError::Io(std::io::Error::other(reason)))
    });
    let (_, message) = format_crash_recovery_message("", &result, &app);
    assert!(
        matches!(result, CrashRecovery::Failed { ref saved, ref failures } if saved.is_empty() && failures.len()==2)
    );
    assert_eq!(attempted.len(), 4);
    for (path, reason) in &attempted {
        assert!(message.contains(&path.display().to_string()), "{message}");
        assert!(
            message
                .lines()
                .any(|line| line.contains(&path.display().to_string()) && line.contains(reason)),
            "{message}"
        );
    }
    drop(app);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn rel01_review_writer_never_replaces_an_existing_snapshot() {
    let (app, dir) = fixture("retry-keep-old", false);
    for folder in [&app.autosave_cfg.autosave_dir, &dir.join("fallback")] {
        let old = folder.join("old-CRASH-RECOVERY.ass");
        fs::create_dir(folder).unwrap();
        fs::write(&old, b"old good snapshot").unwrap();
        let result = write_recovery_ass_file(&old, b"new unrelated snapshot");
        assert_eq!(
            fs::read(&old).unwrap(),
            b"old good snapshot",
            "{}",
            old.display()
        );
        assert!(result.is_err());
    }
    drop(app);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn rel01_review_primary_and_fallback_retry_a_name_collision_without_touching_old_bytes() {
    let (app, dir) = fixture("retry-collision", true);
    let primary = &app.autosave_cfg.autosave_dir;
    let fallback = dir.join("fallback");
    let mut old_primary = None;
    let mut old_fallback = None;
    let report = save_crash_recovery_files_with(&app, &fallback, |path, bytes| {
        let second =
            autosave::is_second_sub_autosave_filename(path.file_name().unwrap().to_str().unwrap());
        if path.parent() == Some(primary.as_path()) {
            if second {
                return Err(disk_error());
            }
            if old_primary.is_none() {
                fs::write(path, b"old primary").unwrap();
                old_primary = Some(path.to_owned());
            }
        } else if old_fallback.is_none() {
            fs::write(path, b"old fallback").unwrap();
            old_fallback = Some(path.to_owned());
        }
        write_recovery_ass_file(path, bytes)
    });
    let CrashRecovery::Saved(paths) = report else {
        panic!("collision should retry with a new candidate name: {report:?}");
    };
    assert_eq!(paths.len(), 2);
    let old_primary = old_primary.unwrap();
    let old_fallback = old_fallback.unwrap();
    assert_ne!(paths[0], old_primary);
    assert_ne!(paths[1], old_fallback);
    assert_eq!(paths[0].parent(), Some(primary.as_path()));
    assert_eq!(paths[1].parent(), Some(fallback.as_path()));
    assert!(
        fs::read_to_string(&paths[0])
            .unwrap()
            .contains("Main draft")
    );
    assert!(
        fs::read_to_string(&paths[1])
            .unwrap()
            .contains("Second draft")
    );
    assert_eq!(fs::read(old_primary).unwrap(), b"old primary");
    assert_eq!(fs::read(old_fallback).unwrap(), b"old fallback");
    drop(app);
    fs::remove_dir_all(dir).unwrap();
}

fn assert_fallback_success_logs_primary(
    app: &EditorApp,
    dir: &Path,
    log: &log_window::RingLogBuffer,
) {
    let primary = &app.autosave_cfg.autosave_dir;
    let fallback = dir.join("retry-log");
    let mut attempted_primary = None;
    let report = save_crash_recovery_files_with(app, &fallback, |path, bytes| {
        let second =
            autosave::is_second_sub_autosave_filename(path.file_name().unwrap().to_str().unwrap());
        if !second && path.parent() == Some(primary.as_path()) {
            attempted_primary = Some(path.to_owned());
            return Err(RecoveryError::Io(std::io::Error::other(
                "primary write fault before successful fallback",
            )));
        }
        write_recovery_ass_file(path, bytes)
    });
    let (title, message) = format_crash_recovery_message("", &report, app);
    let CrashRecovery::Saved(paths) = report else {
        panic!("expected complete success: {message}");
    };
    assert_eq!(paths.len(), 2);
    assert_eq!(paths[0].parent(), Some(fallback.as_path()));
    assert!(title.contains("nghiêm trọng"), "{title}");
    assert!(message.contains("Đã lưu bản khôi phục tại:"), "{message}");
    assert!(
        message.contains(&paths[0].display().to_string()),
        "{message}"
    );
    let records = log.snapshot_filtered(
        log_window::LogLevel::Warn,
        "panic",
        "primary write fault before successful fallback",
    );
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].level, log_window::LogLevel::Warn);
    assert!(
        records[0]
            .message
            .contains(&attempted_primary.unwrap().display().to_string())
    );
}
