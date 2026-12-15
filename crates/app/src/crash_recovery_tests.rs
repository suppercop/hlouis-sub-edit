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
    assert_eq!(message.matches("REL-01 test disk full").count(), 2);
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
    drop(app);
    fs::remove_dir_all(dir).unwrap();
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
            .contains(&failures[0].path.display().to_string())
    );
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
