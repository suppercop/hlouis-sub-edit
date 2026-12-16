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

fn snapshot_path(dir: &Path, stem: &str) -> PathBuf {
    dir.join(format!("{stem}.AUTOSAVE.1700000001000-0001.ass"))
}

fn snapshot(dir: &Path, stem: &str) -> PathBuf {
    let path = snapshot_path(dir, stem);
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
fn w23_core12_unknown_owner_is_offered_for_recovery_but_not_discard() {
    let temp = tempfile::tempdir().expect("lab");
    let dir = temp.path();
    let mut app = app_in(dir);
    for stem in ["lab", "other.second"] {
        fs::write(dir.join(format!("{stem}.session.lock")), b"pid=unfinished")
            .expect("unclear marker");
        snapshot(dir, stem);
    }
    assert_eq!(app.check_crash_recovery(), 2);
    assert_eq!(app.shell.dialogs.recovery_files.len(), 2);
    app.execute_command("dialog/recovery/discard")
        .expect("discard attempt");
    assert!(snapshot_path(dir, "lab").exists());
    assert!(snapshot_path(dir, "other.second").exists());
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
    assert_eq!(report.entries.len(), 1);
    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.contains("lab.second.session.lock"))
    );
    assert_eq!(recovery::discard_all_entries(&entries).len(), 1);
    assert!(path.exists());
    let (_lock, stale) =
        SessionLock::acquire(dir, "lab.second").expect("acquire after a malformed marker");
    assert!(stale);
    assert_eq!(recovery::discard_all_entries(&entries).len(), 1);
    assert!(path.exists());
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
fn w23_core12_malformed_markers_open_main_and_second_and_offer_unsaved_copy() {
    for (is_second, broken) in [
        (false, &b""[..]),
        (false, &b"not a marker"[..]),
        (true, &b"pid=123\nstart_time="[..]),
    ] {
        let temp = tempfile::tempdir().expect("lab");
        let dir = temp.path();
        let mut app = app_in(dir);
        app.previous_session_unclean = Some(false);
        let source = dir.join("lab.ass");
        write_at(&source, 1_700_000_000);
        let stem = if is_second {
            autosave::namespaced_second_sub_stem(Some(&source), "second_sub")
        } else {
            autosave::namespaced_doc_stem(Some(&source), "lab")
        };
        let marker = dir.join(format!("{stem}.session.lock"));
        fs::write(&marker, broken).expect("create malformed lock");
        let path = snapshot(dir, &stem);
        if is_second {
            write_at(&path, 1_699_999_999); // An uncertain snapshot is still recoverable when older.
        }
        if is_second {
            app.open_second_subtitle(&source).expect("open second");
        } else {
            app.open_file(&source).expect("open main");
            app.flush_pending_post_open();
        }
        assert_eq!(app.recovery_candidates.len(), 1);
        assert_eq!(app.recovery_candidates[0].path, path);
        let evidence = fs::read_dir(dir)
            .expect("evidence directory")
            .filter_map(|entry| {
                let p = entry.expect("entry").path();
                p.file_name()?
                    .to_str()?
                    .contains(".session.lock.corrupt-")
                    .then_some(p)
            })
            .collect::<Vec<_>>();
        assert_eq!(evidence.len(), 1);
        assert_eq!(
            fs::read(&evidence[0]).expect("quarantined evidence"),
            broken
        );
        app.execute_command("dialog/recovery/discard")
            .expect("discard attempt");
        assert_eq!(fs::read_to_string(&path).expect("protected"), ASS);
        assert_eq!(app.recovery_candidates.len(), 1);
        app.recover_candidate(0).expect("recover unsaved copy");
        if is_second {
            let ctrl = app.second_sub.as_ref().expect("recovered second");
            assert!(ctrl.path.is_none());
            assert!(second_sub_bridge::second_sub_has_unsaved_changes(ctrl));
        } else {
            assert!(app.current_path.is_none());
            assert!(app.has_unsaved_changes());
        }
        assert_eq!(fs::read_to_string(&path).expect("preserved"), ASS);
    }
}

#[cfg(windows)]
#[test]
fn w23_core12_unreadable_marker_is_never_quarantined_and_document_still_opens() {
    use std::os::windows::fs::OpenOptionsExt as _;

    let temp = tempfile::tempdir().expect("lab");
    let dir = temp.path();
    let source = dir.join("lab.ass");
    write_at(&source, 1_700_000_000);
    let stem = autosave::namespaced_doc_stem(Some(&source), "lab");
    let marker = dir.join(format!("{stem}.session.lock"));
    let live = autosave::write_lock_file(&marker).expect("readable marker before sharing");
    let path = snapshot(dir, &stem);
    let blocker = fs::File::options()
        .read(true)
        .share_mode(0)
        .open(&marker)
        .expect("deny sharing until after open");
    let mut app = app_in(dir);
    app.previous_session_unclean = Some(false);
    app.open_file(&source)
        .expect("document opens despite inaccessible marker");
    app.flush_pending_post_open();
    assert_eq!(app.current_path.as_deref(), Some(source.as_path()));
    assert_eq!(app.recovery_candidates.len(), 1);
    let lock = app.session_lock.as_ref().expect("isolated writer lock");
    assert!(!lock.is_primary_owner());
    assert!(!lock.had_stale_lock());
    app.execute_command("dialog/recovery/discard")
        .expect("discard attempt");
    assert_eq!(fs::read_to_string(&path).expect("protected"), ASS);
    drop(blocker);
    assert_eq!(
        autosave::inspect_lock_file(&marker),
        autosave::LockStatus::Live {
            pid: live.pid,
            start_time: live.start_time,
        }
    );
    assert!(fs::read_dir(dir).expect("scan").all(|entry| {
        !entry
            .expect("entry")
            .file_name()
            .to_string_lossy()
            .contains(".corrupt-")
    }));
    assert_eq!(
        app.check_crash_recovery(),
        0,
        "known foreign owner hides the old snapshot"
    );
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

#[test]
fn w23_core13_crash_recovery_only_lists_real_snapshots_with_an_unclean_session() {
    let temp = tempfile::tempdir().expect("isolated fixture");
    let dir = temp.path();
    let mut app = app_in(dir);
    let main_decoy = dir.join("lab.AUTOSAVE.notes.ass");
    let orphan_decoy = dir.join("orphan.second.AUTOSAVE.notes.ass");
    let ordinary = dir.join("ordinary.ass");
    for path in [&main_decoy, &orphan_decoy, &ordinary] {
        write_at(path, 1_700_000_000);
    }
    let genuine = snapshot(dir, "lab");
    assert_eq!(
        app.check_crash_recovery(),
        1,
        "{:?}",
        app.recovery_candidates
    );
    assert_eq!(app.recovery_candidates[0].path, genuine);
    app.execute_command("dialog/recovery/discard")
        .expect("discard genuine");
    assert!(!genuine.exists());
    for path in [&main_decoy, &orphan_decoy, &ordinary] {
        assert_eq!(
            fs::read_to_string(path).expect("ordinary ASS survives"),
            ASS
        );
    }
}

#[test]
fn w23_core13_open_autosaved_selection_revalidates_identity_before_opening() {
    let temp = tempfile::tempdir().expect("isolated fixture");
    let dir = temp.path();
    let mut app = app_in(dir);
    let before = ass_core::serialize_ass(app.shell.doc.script());
    let ordinary = dir.join("lab.AUTOSAVE.notes.ass");
    write_at(&ordinary, 1_700_000_000);
    app.shell.file_menu.pending_autosave_open = Some(ordinary.clone());
    let ctx = egui::Context::default();
    let result =
        super::file_menu::run_file_menu_host_command(&mut app, "file/open_autosave_selected", &ctx);
    assert!(result.is_err(), "ordinary file accepted as snapshot");
    assert_eq!(ass_core::serialize_ass(app.shell.doc.script()), before);
    assert_eq!(
        fs::read_to_string(ordinary).expect("ordinary ASS survives"),
        ASS
    );

    let genuine = snapshot(dir, "lab");
    app.shell.file_menu.pending_autosave_open = Some(genuine);
    super::file_menu::run_file_menu_host_command(&mut app, "file/open_autosave_selected", &ctx)
        .expect("open genuine as an unsaved copy");
    assert!(app.shell.doc.is_dirty());
}
