use autosave::{SessionLock, discover_recoveries, write_atomic, write_autosave_now};
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

/// Helper entry point executed in a real child OS process when `HLOUIS_LOCK_HELPER_DIR` is set.
#[test]
fn helper_hold_lock_child_process() {
    let Ok(autosave_dir) = std::env::var("HLOUIS_LOCK_HELPER_DIR") else {
        return;
    };
    let doc_path = PathBuf::from(std::env::var("HLOUIS_LOCK_HELPER_DOC").expect("doc env"));
    let ready_file = PathBuf::from(std::env::var("HLOUIS_LOCK_HELPER_READY").expect("ready env"));

    let (lock, had_stale) = SessionLock::acquire_for_path(
        PathBuf::from(&autosave_dir).as_path(),
        Some(&doc_path),
        "ep01",
    )
    .expect("child acquire");
    assert!(!had_stale);
    assert!(lock.is_primary_owner());

    // Write one autosave as the primary instance.
    let _ = write_autosave_now(
        PathBuf::from(&autosave_dir).as_path(),
        lock.autosave_stem(),
        b"child autosave payload",
        1,
        None,
    )
    .expect("child autosave");

    // Signal parent that lock + autosave are ready.
    write_atomic(&ready_file, format!("{}", std::process::id()).as_bytes()).expect("ready");

    // Stay alive until the parent kills us (simulating a live instance, then a crash).
    std::thread::sleep(Duration::from_secs(30));
    drop(lock);
}

#[test]
fn real_second_process_live_lock_isolation_and_killed_process_stale_takeover() {
    let base =
        std::env::temp_dir().join(format!("hlouis_multiproc_lock_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let autosave_dir = base.join("autosave");
    let doc_path = base.join("ep01.ass");
    let ready_file = base.join("ready.txt");
    write_atomic(&doc_path, b"[Script Info]\nTitle: Shared\n").expect("write doc");
    std::thread::sleep(Duration::from_millis(20));

    let exe = std::env::current_exe().expect("current_exe");
    let mut child = Command::new(&exe)
        .args(["--exact", "helper_hold_lock_child_process", "--nocapture"])
        .env("HLOUIS_LOCK_HELPER_DIR", &autosave_dir)
        .env("HLOUIS_LOCK_HELPER_DOC", &doc_path)
        .env("HLOUIS_LOCK_HELPER_READY", &ready_file)
        .spawn()
        .expect("spawn child test process");

    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready_file.exists() {
        assert!(
            Instant::now() < deadline,
            "child process did not acquire lock in time"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let child_pid: u32 = fs::read_to_string(&ready_file)
        .expect("read ready")
        .trim()
        .parse()
        .expect("child pid");
    assert_eq!(child_pid, child.id());
    #[cfg(windows)]
    {
        let started = autosave::process_start_time(child_pid).expect("Windows creation time");
        assert!(autosave::is_process_alive(child_pid, Some(started)));
        assert!(!autosave::is_process_alive(child_pid, Some(started + 1)));
    }

    // 1. While the child OS process is LIVE, acquiring on the same file must detect the live PID,
    //    NOT treat it as a stale crash lock, and isolate our autosaves so neither overwrites the other.
    let (secondary_lock, had_stale) =
        SessionLock::acquire_for_path(&autosave_dir, Some(&doc_path), "ep01")
            .expect("parent secondary acquire");
    assert!(!had_stale, "live child lock must not be flagged as stale");
    assert!(!secondary_lock.is_primary_owner());
    assert_eq!(secondary_lock.other_live_pid(), Some(child_pid));

    let parent_auto = write_autosave_now(
        &autosave_dir,
        secondary_lock.autosave_stem(),
        b"parent autosave payload",
        1,
        None,
    )
    .expect("parent autosave");
    assert!(parent_auto.exists());

    // Both the child's and parent's autosaves coexist without pruning each other!
    let live_report =
        discover_recoveries(&autosave_dir, "ep01", Some(&doc_path)).expect("discover live");
    assert!(!live_report.unclean_shutdown_detected);
    assert_eq!(live_report.locked_by_live_pid, Some(child_pid));
    assert_eq!(
        live_report.candidates.len(),
        2,
        "both primary and secondary instance autosaves must coexist: {:?}",
        live_report.candidates
    );

    // Dropping the secondary lock must NOT delete the live primary child's lock file.
    let lock_path = secondary_lock.path().to_path_buf();
    drop(secondary_lock);
    assert!(lock_path.exists());
    #[cfg(windows)]
    let still_open = SessionLock::acquire_for_path(&autosave_dir, Some(&doc_path), "ep01")
        .expect("another live editor")
        .0;

    // 2. Kill the child OS process abruptly (no Drop runs, leaving its lock file on disk).
    child.kill().expect("kill child");
    let _ = child.wait().expect("wait child");
    #[cfg(windows)]
    {
        let (third, stale) = SessionLock::acquire_for_path(&autosave_dir, Some(&doc_path), "ep01")
            .expect("open while the original secondary is still live");
        assert!(!stale);
        assert_eq!(third.other_live_pid(), Some(std::process::id()));
        assert_ne!(third.autosave_stem(), still_open.autosave_stem());
        drop(third);
        drop(still_open);
    }

    // 3. Now the leftover lock MUST be detected as stale, and this process takes primary ownership.
    let crashed_report =
        discover_recoveries(&autosave_dir, "ep01", Some(&doc_path)).expect("discover crashed");
    assert!(
        crashed_report.unclean_shutdown_detected,
        "killed child lock must be detected as stale"
    );
    assert_eq!(crashed_report.locked_by_live_pid, None);

    let (primary_lock, had_stale_after_kill) =
        SessionLock::acquire_for_path(&autosave_dir, Some(&doc_path), "ep01")
            .expect("parent takeover");
    assert!(had_stale_after_kill);
    assert!(primary_lock.is_primary_owner());
    assert_eq!(primary_lock.other_live_pid(), None);

    drop(primary_lock);
    assert!(!lock_path.exists());
    let _ = fs::remove_dir_all(&base);
}
