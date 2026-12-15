//! [UPGRADE] CORE-12: exercise the real recovery commands, using private fixtures only.
use super::{EditorApp, ScriptFile, second_sub_bridge};
use autosave::SessionLock;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

const ASS: &str = "[Script Info]\nScriptType: v4.00+\n[Events]\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,Lab\n";

fn app_in(dir: &Path) -> EditorApp {
    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    app.autosave_cfg.autosave_dir = dir.to_path_buf();
    "lab.ass".clone_into(&mut app.shell.script_name);
    app.previous_session_unclean = Some(true);
    app
}

fn write_at(path: &Path, seconds: u64) {
    fs::write(path, ASS).expect("write synthetic file");
    fs::File::options()
        .write(true)
        .open(path)
        .expect("open generated file")
        .set_modified(UNIX_EPOCH + Duration::from_secs(seconds))
        .expect("fix mtime");
}

fn snapshot(dir: &Path, stem: &str) -> PathBuf {
    let path = dir.join(format!("{stem}.AUTOSAVE.1700000001000-1.ass"));
    write_at(&path, 1_700_000_001);
    path
}

#[test]
fn w23_core12_live_main_and_newer_sibling_are_not_discardable() {
    let temp = tempfile::tempdir().expect("lab");
    let dir = temp.path();
    let mut app = app_in(dir);
    let (foreign, _) = SessionLock::acquire(dir, "lab").expect("sibling");
    let live = snapshot(dir, foreign.autosave_stem());
    app.acquire_session_lock_inner(false);
    let mine = snapshot(dir, &app.current_autosave_stem());
    assert_ne!(live, mine);
    assert_eq!(app.check_crash_recovery(), 1);
    assert_eq!(app.recovery_candidates[0].path, mine);
    app.execute_command("dialog/recovery/discard")
        .expect("discard");
    assert!(!mine.exists());
    assert_eq!(fs::read_to_string(live).expect("foreign survives"), ASS);
}

#[test]
fn w23_core12_second_never_seeds_another_instance() {
    let temp = tempfile::tempdir().expect("lab");
    let dir = temp.path();
    let mut app = app_in(dir);
    let source = dir.join("second.ass");
    write_at(&source, 1_700_000_000);
    let stem = autosave::namespaced_second_sub_stem(Some(&source), "second_sub");
    let (other, _) = SessionLock::acquire(dir, &stem).expect("sibling");
    let live = snapshot(dir, other.autosave_stem());
    app.open_second_subtitle(&source).expect("open second");
    assert_eq!(
        second_sub_bridge::discover_second_sub_recoveries(&app).expect("direct scan"),
        [] as [autosave::RecoveryCandidate; 0]
    );
    assert_eq!(app.check_crash_recovery(), 0);
    assert_eq!(app.shell.dialogs.recovery_files, [] as [String; 0]);
    assert_eq!(fs::read_to_string(live).expect("foreign survives"), ASS);
}

#[test]
fn w23_core12_unknown_owner_is_neither_seeded_nor_reintroduced_as_orphan() {
    let temp = tempfile::tempdir().expect("lab");
    let dir = temp.path();
    let mut app = app_in(dir);
    for stem in ["lab", "other.second"] {
        fs::write(dir.join(format!("{stem}.session.lock")), b"pid=unfinished")
            .expect("unclear marker");
        snapshot(dir, stem);
    }
    assert_eq!(app.check_crash_recovery(), 0);
    assert_eq!(app.shell.dialogs.recovery_files, [] as [String; 0]);
}

#[test]
fn w23_core12_lock_takeover_between_seed_and_discard_preserves_foreign_only() {
    let temp = tempfile::tempdir().expect("lab");
    let dir = temp.path();
    let mut app = app_in(dir);
    let live = snapshot(dir, "lab");
    let orphan = snapshot(dir, "elsewhere.second");
    assert_eq!(app.check_crash_recovery(), 2);
    let (_other, _) = SessionLock::acquire(dir, "lab").expect("take over");
    app.execute_command("dialog/recovery/discard")
        .expect("discard");
    assert_eq!(fs::read_to_string(live).expect("foreign survives"), ASS);
    assert!(!orphan.exists());
    assert_eq!(app.shell.dialogs.recovery_files, [] as [String; 0]);
    assert!(app.shell.dialogs.recovery_status.is_some());
}

#[test]
fn w23_core12_replaced_path_is_not_the_snapshot_the_user_saw() {
    let temp = tempfile::tempdir().expect("lab");
    let dir = temp.path();
    let mut app = app_in(dir);
    let path = snapshot(dir, "lab");
    assert_eq!(app.check_crash_recovery(), 1);
    write_at(&path, 1_700_000_002);
    app.execute_command("dialog/recovery/discard")
        .expect("discard");
    assert!(path.exists());
    assert!(app.shell.dialogs.recovery_status.is_some());
}

#[test]
fn w23_core12_changed_generation_survives_discard_and_old_handle_drop() {
    let temp = tempfile::tempdir().expect("lab");
    let dir = temp.path();
    let mut app = app_in(dir);
    let path = snapshot(dir, "lab");
    app.acquire_session_lock_inner(false);
    assert_eq!(app.check_crash_recovery(), 1);
    let marker = dir.join("lab.session.lock");
    let original = fs::read_to_string(&marker).expect("read own marker");
    let (identity, _) = original.split_once("ts=").expect("timestamp");
    let new_owner = format!("{identity}ts=1\n");
    fs::write(&marker, &new_owner).expect("replace marker");
    app.execute_command("dialog/recovery/discard")
        .expect("discard");
    app.release_session_lock();
    assert_eq!(fs::read_to_string(marker).expect("other marker"), new_owner);
    assert!(path.exists());
    assert_eq!(app.shell.dialogs.recovery_files, [] as [String; 0]);
}

#[test]
fn w23_core12_standalone_discard_rechecks_second_and_reports_uncertain_owner() {
    let temp = tempfile::tempdir().expect("lab");
    let dir = temp.path();
    let path = snapshot(dir, "lab.second");
    let entries = recovery::list_recoverable_scripts(dir).expect("scan");
    assert_eq!(entries.len(), 1);
    fs::write(dir.join("lab.second.session.lock"), b"pid=unknown").expect("broken marker");
    let report = recovery::scan_recoverable_scripts(dir).expect("rescan");
    assert!(report.entries.is_empty());
    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.contains("lab.second.session.lock"))
    );
    assert_eq!(recovery::discard_all_entries(&entries).len(), 1);
    assert!(path.exists());
    assert!(SessionLock::acquire(dir, "lab.second").is_err());
}

#[test]
fn w23_core12_clean_exit_preserves_same_pid_sibling() {
    let temp = tempfile::tempdir().expect("lab");
    let dir = temp.path();
    let mut app = app_in(dir);
    "untitled.ass".clone_into(&mut app.shell.script_name);
    app.acquire_session_lock_inner(false);
    let own = snapshot(dir, &app.current_autosave_stem());
    let (sibling, _) = SessionLock::acquire(dir, "untitled").expect("sibling");
    let live = snapshot(dir, sibling.autosave_stem());
    app.mark_clean_shutdown();
    assert!(!own.exists());
    assert!(live.exists());
}

#[test]
fn w23_core12_own_reclaimed_snapshot_can_still_be_discarded() {
    let temp = tempfile::tempdir().expect("lab");
    let dir = temp.path();
    let mut app = app_in(dir);
    let path = snapshot(dir, "lab");
    fs::write(
        dir.join("lab.session.lock"),
        b"pid=999999999\nstart_time=1\nts=1\n",
    )
    .expect("dead owner");
    app.acquire_session_lock_inner(true);
    assert_eq!(app.recovery_candidates.len(), 1);
    app.execute_command("dialog/recovery/discard")
        .expect("discard");
    assert!(!path.exists());
    assert!(app.shell.dialogs.recovery_status.is_none());
}
