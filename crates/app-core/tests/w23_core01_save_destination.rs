//! CORE-01: manual save/export use one canonical destination lock regardless of autosave settings.
#![forbid(unsafe_code)]

use app_core::{AppError, EditorApp, file_menu::save_subtitle_any_format};
use ass_core::{AssEvent, AssTime, ScriptFile};
use autosave::SaveLockGuard;
use i18n_catalog::{Catalog, Locale};
use std::{fs, path::Path};
use ui_dialogs_extra::{ExportAutomationFilterEntry, ExportDialogState, ExportFilterRunners};

fn script() -> ScriptFile {
    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            "CORE-01 fixture",
        ));
    script
}

fn editor(autosave_dir: &Path) -> EditorApp {
    let mut app = EditorApp::new_without_demo_media(script());
    app.shell.settings.paths.autosave_dir = autosave_dir.to_string_lossy().into_owned();
    app.apply_settings_to_shell();
    app
}

#[test]
fn w23_core01_manual_save_independent_of_unusable_autosave_directory() {
    let temp = tempfile::tempdir().expect("CORE-01 fixture");
    let dir = temp.path();
    let output = dir.join("manual.ass");
    let broken = dir.join("autosave-is-not-a-directory");
    fs::write(&broken, b"do not change").expect("block autosave directory");
    let mut app = editor(&broken);

    app.save_as(&output)
        .expect("Save As must succeed independent of autosave");
    app.shell
        .doc
        .amend_text(0, "test edit", "saved manually")
        .expect("edit named document");
    app.save().expect("named manual Save must still work");

    assert!(
        fs::read_to_string(output)
            .expect("saved script")
            .contains("saved manually")
    );
    assert_eq!(
        fs::read(broken).expect("blocked autosave path unchanged"),
        b"do not change"
    );
}

#[test]
fn w23_core01_successful_save_distinguishes_recovery_warning_in_both_locales() {
    for (locale, lead) in [
        (
            Locale::En,
            "File saved. Couldn't update autosave recovery information:",
        ),
        (
            Locale::Vi,
            "Đã lưu tệp. Không cập nhật được thông tin lưu tự động để khôi phục:",
        ),
    ] {
        let temp = tempfile::tempdir().expect("CORE-01 fixture");
        let broken = temp.path().join("autosave-as-ordinary-file");
        fs::write(&broken, b"preserve decoy").expect("fake bad autosave directory");
        let mut app = editor(&broken);
        app.shell.set_locale(locale);

        let dest = temp.path().join("main.ass");
        let warning = |app: &EditorApp| {
            let notice = app.notice.as_deref().expect("separate recovery warning");
            assert!(notice.starts_with(lead), "{notice}");
            assert!(notice.contains("autosave-as-ordinary-file"), "{notice}");
        };
        app.save_as(&dest).expect("Save As succeeds");
        warning(&app);
        assert!(!app.shell.doc.is_dirty());
        app.notice = None;
        app.shell
            .doc
            .amend_text(0, "edit", "saved main text")
            .expect("edit");
        app.save().expect("named Save succeeds");
        warning(&app);
        assert!(!app.shell.doc.is_dirty());
        assert!(
            fs::read_to_string(&dest)
                .expect("saved bytes")
                .contains("saved main text")
        );

        app.notice = None;
        let routed = temp.path().join("main-menu.ass");
        save_subtitle_any_format(&mut app, &routed, "UTF-8").expect("generic ASS save succeeds");
        warning(&app);
        assert!(!app.shell.doc.is_dirty());
        assert!(
            fs::read_to_string(&routed)
                .expect("generic file")
                .contains("saved main text")
        );

        app.open_second_subtitle(&routed).expect("open Second");
        app.set_second_subtitle_mode(second_sub::SecondSubMode::Editable);
        app.notice = None;
        let second = temp.path().join("second.ass");
        app.save_second_subtitle_as(&second)
            .expect("Second Save As succeeds");
        warning(&app);
        assert!(
            !app.second_sub
                .as_ref()
                .expect("Second stays open")
                .doc
                .is_dirty()
        );
        assert!(
            fs::read_to_string(&second)
                .expect("Second bytes")
                .contains("saved main text")
        );

        assert_eq!(
            fs::read(&broken).expect("decoy unchanged"),
            b"preserve decoy"
        );
    }
}

#[test]
fn w23_core01_recovery_notice_never_claims_an_unsuccessful_save() {
    for (locale, saved) in [(Locale::En, "File saved."), (Locale::Vi, "Đã lưu tệp.")] {
        let temp = tempfile::tempdir().expect("CORE-01 fixture");
        let dir = temp.path();
        let bad = dir.join("autosave-ordinary-file");
        fs::write(&bad, b"not a folder").expect("fake autosave failure");
        let mut app = editor(&bad);
        app.shell.set_locale(locale);

        app.begin_session_sentinel();
        assert!(app.notice.as_deref().is_some_and(|s| !s.contains(saved)));
        app.notice = None;
        app.shell
            .doc
            .amend_text(0, "edit", "must stay dirty")
            .expect("edit");
        let blocked = dir.join("blocked.ass");
        fs::create_dir(&blocked).expect("unwritable destination fixture");
        let err = app.save_as(&blocked).expect_err("real write failure");
        assert!(!err.to_string().contains(saved), "{err}");
        assert!(!app.notice.as_deref().is_some_and(|s| s.contains(saved)));
        assert!(app.shell.doc.is_dirty());

        let mut healthy = editor(&dir.join("working-autosave"));
        healthy.shell.set_locale(locale);
        healthy.notice = None;
        healthy
            .save_as(&dir.join("working.ass"))
            .expect("good Save As");
        assert!(!healthy.notice.as_deref().is_some_and(|s| s.contains(saved)));
    }
}

#[test]
fn w23_core01_manual_save_as_and_export_contend_on_canonical_destination() {
    let temp = tempfile::tempdir().expect("CORE-01 fixture");
    let dir = temp.path();
    let dest = dir.join("Episode.ass");
    fs::write(&dest, b"previous bytes").expect("destination");
    #[cfg(windows)]
    let alias = dir.join(".").join("EPISODE.ASS");
    #[cfg(not(windows))]
    let alias = dir.join(".").join("Episode.ass");
    let guard = SaveLockGuard::try_acquire(dir, &dest)
        .expect("destination lock must open")
        .expect("first saver owns the destination lock through publication");

    let mut other = editor(&dir.join("other-profile").join("autosave"));
    let save = other.save_as(&alias);
    let catalog = Catalog::for_locale(Locale::En);
    let export = ExportDialogState::default().execute_export(&script(), &alias, None, &catalog);
    let bytes = fs::read(&dest).expect("original");
    let busy = catalog.get("save-document-busy").expect("busy localized");
    let save_err =
        save.expect_err("Save As in another profile must not write while destination lock is held");
    let export_err =
        export.expect_err("Export must share the same lock, rather than writing around Save As");
    assert!(save_err.to_string().contains(busy), "{save_err}");
    let export_busy = catalog
        .get("export-destination-busy")
        .expect("Export busy localized");
    assert!(export_err.contains(export_busy), "{export_err}");
    assert_eq!(bytes, b"previous bytes");

    drop(guard);
    other.save_as(&alias).expect("lock is reusable");
    assert!(
        fs::read_to_string(dest)
            .expect("saved bytes")
            .contains("CORE-01 fixture")
    );
}

#[test]
fn w23_core01_non_ass_write_error_is_localized_as_manual_save() {
    let temp = tempfile::tempdir().expect("CORE-01 fixture");
    let dir = temp.path();
    let dest = dir.join("blocked.srt");
    fs::create_dir(&dest).expect("directory cannot be overwritten by a subtitle");
    for (locale, wording) in [
        (Locale::En, "failed to write"),
        (Locale::Vi, "không thể ghi tệp"),
    ] {
        let mut app = editor(&dir.join("autosave"));
        app.shell.set_locale(locale);
        let err = save_subtitle_any_format(&mut app, &dest, "UTF-8")
            .expect_err("manual Save As cannot write a directory");
        assert!(matches!(&err, AppError::Document(_)), "{err}");
        let reason = err.to_string();
        assert!(
            reason.contains(wording) && reason.contains("blocked.srt"),
            "{reason}"
        );
        assert!(!reason.contains("autosave error"), "{reason}");
    }
    assert!(dest.is_dir());
}

#[cfg(not(windows))]
#[test]
fn w23_core01_export_rechecks_target_after_filters_even_if_size_and_mtime_are_unchanged() {
    let temp = tempfile::tempdir().expect("CORE-01 fixture");
    let dest = temp.path().join("episode.ass");
    fs::write(&dest, b"version A").expect("initial destination");
    let modified = fs::metadata(&dest)
        .expect("initial metadata")
        .modified()
        .expect("mtime");
    let mut performed = false;
    let mut replace = |id: &str, _script: &mut ScriptFile| -> Result<(), String> {
        assert_eq!(id, "core01-ordinary-filter");
        fs::write(&dest, b"version B").expect("second writer while export is preparing");
        let handle = fs::OpenOptions::new()
            .write(true)
            .open(&dest)
            .expect("open target");
        handle.set_modified(modified).expect("set original mtime");
        performed = true;
        Ok(())
    };
    let mut state = ExportDialogState::default();
    state.automation_filters.push(ExportAutomationFilterEntry {
        id: "core01-ordinary-filter".to_owned(),
        name: "ordinary filter".to_owned(),
        description: String::new(),
        priority: 1,
        enabled: true,
    });
    let catalog = Catalog::for_locale(Locale::En);
    let result = state.execute_export_with_runners(
        &script(),
        &dest,
        None,
        &catalog,
        ExportFilterRunners {
            run_automation_filter: Some(&mut replace),
            ..Default::default()
        },
    );
    assert!(performed, "the ordinary editing callback ran");
    let err =
        result.expect_err("Export must not write over bytes changed while filters were running");
    let changed = catalog
        .get("export-destination-changed")
        .expect("changed localized");
    assert!(err.contains(changed), "{err}");
    assert_eq!(
        fs::read(dest).expect("concurrent edit preserved"),
        b"version B"
    );
}

#[test]
fn w23_core01_second_save_as_and_direct_export_share_the_destination_guard() {
    let temp = tempfile::tempdir().expect("CORE-01 fixture");
    let dir = temp.path();
    let source = dir.join("second-source.ass");
    let dest = dir.join("out.ass");
    fs::write(&source, ass_core::serialize_ass_bytes(&script())).expect("second source");
    fs::write(&dest, b"previous version").expect("destination");
    let mut app = editor(&dir.join("independent-profile").join("autosave"));
    app.open_second_subtitle(&source).expect("open Second");
    app.set_second_subtitle_mode(second_sub::SecondSubMode::Editable);

    let guard = SaveLockGuard::try_acquire(dir, &dest)
        .expect("first lock open")
        .expect("held");
    let second = app.save_second_subtitle_as(&dest);
    let export = ui_dialogs_extra::export_script_to_path(
        &script(),
        &ui_dialogs_extra::ExportOptions::default(),
        &dest,
    );
    assert!(
        second.is_err() && export.is_err(),
        "Second Save As={second:?}, Export={export:?}"
    );
    assert_eq!(
        fs::read(&dest).expect("previous version untouched"),
        b"previous version"
    );
    drop(guard);

    app.save_second_subtitle_as(&dest)
        .expect("Second can intentionally overwrite after release");
    assert!(
        fs::read_to_string(dest)
            .expect("saved Second")
            .contains("CORE-01 fixture")
    );
}

#[test]
fn w23_core01_window_process_with_separate_profile_cannot_bypass_the_guard() {
    let temp = tempfile::tempdir().expect("CORE-01 fixture");
    let dir = temp.path();
    let dest = dir.join("Episode.ass");
    fs::write(&dest, ass_core::serialize_ass_bytes(&script())).expect("original document");
    let original = fs::read(&dest).expect("original bytes");
    let first = SaveLockGuard::try_acquire(dir, &dest)
        .expect("first test window locks destination")
        .expect("lock is uncontested");

    let test_binary = std::env::current_exe().expect("this test executable");
    let child = std::process::Command::new(test_binary)
        .arg("--exact")
        .arg("w23_core01_guarded_process_child_fixture")
        .arg("--nocapture")
        .env("HLOUIS_CORE01_CHILD_FIXTURE", dir)
        .env("APPDATA", dir.join("child-profile").join("roaming"))
        .env("LOCALAPPDATA", dir.join("child-profile").join("local"))
        .env("TEMP", dir)
        .env("TMP", dir)
        .output()
        .expect("run another process while the first guard is held");
    assert!(
        child.status.success(),
        "child could not establish contention: stdout={}\nstderr={}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
    assert_eq!(fs::read(&dest).expect("first version untouched"), original);
    drop(first);

    let mut winner = editor(&dir.join("winner-profile"));
    let mut stale = editor(&dir.join("stale-profile"));
    for app in [&mut winner, &mut stale] {
        app.open_file(&dest).expect("load the same initial bytes");
        app.flush_pending_post_open();
    }
    winner
        .shell
        .doc
        .amend_text(0, "winner", "first editor's bytes")
        .expect("edit");
    stale
        .shell
        .doc
        .amend_text(0, "stale", "second editor's draft")
        .expect("edit");
    winner
        .save()
        .expect("first editor writes after lock releases");
    let published = fs::read(&dest).expect("published bytes");
    let failure = stale
        .save()
        .expect_err("stale loaded document must not overwrite");
    let changed = stale
        .shell
        .catalog
        .get("save-document-changed")
        .expect("localized stale message");
    assert!(failure.to_string().contains(changed), "{failure}");
    assert_eq!(fs::read(&dest).expect("first write survives"), published);
    assert!(stale.shell.doc.is_dirty());
}

#[test]
fn w23_core01_guarded_process_child_fixture() {
    let Some(root) = std::env::var_os("HLOUIS_CORE01_CHILD_FIXTURE") else {
        // Parent test starts this fixture in a second OS process.
        return;
    };
    let root = std::path::PathBuf::from(root);
    let source = root.join("Episode.ass");
    let alias = root.join(".").join(if cfg!(windows) {
        "EPISODE.ASS"
    } else {
        "Episode.ass"
    });
    let mut app = editor(&root.join("child-profile").join("autosave"));
    app.open_file(&source)
        .expect("child opens the original while write is reserved");
    app.flush_pending_post_open();
    app.shell
        .doc
        .amend_text(0, "child draft", "must survive contention")
        .expect("edit");
    let failure = app
        .save_as(&alias)
        .expect_err("live first writer must block this second process");
    let busy = app
        .shell
        .catalog
        .get("save-document-busy")
        .expect("busy localized");
    assert!(failure.to_string().contains(busy), "{failure}");
    assert!(app.shell.doc.is_dirty());
}

#[test]
fn w23_core01_ordinary_preexisting_lock_slot_is_not_deleted_or_bypassed() {
    let fixture = tempfile::tempdir().expect("isolated fixture");
    let root = fixture.path();
    let dest = root.join("subtitle.ass");
    fs::write(&dest, b"destination bytes").expect("original");
    let probe = SaveLockGuard::try_acquire(root, &dest)
        .expect("find the reserved slot under a fake directory")
        .expect("uncontested probe");
    let marker = fs::read_dir(root)
        .expect("probe directory")
        .map(|entry| entry.expect("path").path())
        .find(|path| {
            path.file_name()
                .is_some_and(|n| n.to_string_lossy().ends_with(".save.lock"))
        })
        .expect("the existing lock uses a hashed slot");
    drop(probe);
    fs::write(&marker, b"ordinary file that must survive").expect("decoy in the slot");

    let mut app = editor(&root.join("independent-profile").join("autosave"));
    app.shell
        .doc
        .amend_text(0, "dirty", "must not claim an occupied slot")
        .expect("edit");
    let result = app.save_as(&dest);
    let existing = fs::read(&marker).expect("the ordinary file still exists");
    assert_eq!(existing, b"ordinary file that must survive");
    assert!(
        result.is_err(),
        "cannot publish without owning the destination lock"
    );
    assert_eq!(
        fs::read(&dest).expect("protected destination"),
        b"destination bytes"
    );
    assert!(app.shell.doc.is_dirty());
}

#[test]
fn w23_core01_new_and_named_save_do_not_depend_on_a_non_directory_ancestor() {
    let fixture = tempfile::tempdir().expect("isolated fixture");
    let root = fixture.path();
    let obstacle = root.join("ordinary");
    fs::write(&obstacle, b"leave this file intact").expect("unusable ancestor");
    let dest = root.join("out").join("new.ass");
    let mut app = editor(&obstacle.join("nonexistent").join("autosaves"));
    app.shell
        .doc
        .amend_text(0, "dirty", "manual Save As succeeds")
        .expect("edit");
    app.save_as(&dest)
        .expect("outputs are independent of autosave path creation");
    app.shell
        .doc
        .amend_text(0, "dirty", "named Save succeeds")
        .expect("edit");
    app.save().expect("named Save is independent of autosave");
    assert!(
        fs::read_to_string(&dest)
            .expect("saved cue")
            .contains("named Save succeeds")
    );
    assert_eq!(
        fs::read(&obstacle).expect("obstacle original"),
        b"leave this file intact"
    );
}

#[cfg(windows)]
#[test]
fn w23_core01_export_rejects_later_publication_from_another_profile() {
    temp_race(false);
    temp_race(true);
}

#[cfg(windows)]
fn temp_race(existing: bool) {
    let fixture = tempfile::tempdir().expect("CORE-01 cross-process Export fixture");
    let root = fixture.path();
    let dest = root.join("episode.ass");
    let reference = root.join("winner.ass");
    ui_dialogs_extra::export_script_to_path(
        &script(),
        &ui_dialogs_extra::ExportOptions::default(),
        &reference,
    )
    .expect("serialize expected winner");
    let winner = fs::read(reference).expect("expected winner bytes");
    let original_modified = if existing {
        let mut original = winner.clone();
        let last = original.last_mut().expect("nonempty fixture");
        *last ^= 1;
        fs::write(&dest, original).expect("same-size original");
        Some(
            fs::metadata(&dest)
                .expect("stat original")
                .modified()
                .expect("mtime"),
        )
    } else {
        None
    };

    let mut state = ExportDialogState::default();
    state.automation_filters.push(ExportAutomationFilterEntry {
        id: "winner".to_owned(),
        name: "Independent publication".to_owned(),
        description: String::new(),
        priority: 1,
        enabled: true,
    });
    let catalog = Catalog::for_locale(Locale::En);
    let mut losing = script();
    losing
        .events_section_mut()
        .expect("fixture events")
        .events_mut()
        .next()
        .expect("one losing line")
        .set_text("Do not overwrite the winner");
    let mut publish = |id: &str, _: &mut ScriptFile| -> Result<(), String> {
        assert_eq!(id, "winner");
        let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args(["--exact", "w23_core01_export_winner_child", "--nocapture"])
            .env("HLOUIS_CORE01_EXPORT_WINNER_PATH", &dest)
            .env("APPDATA", root.join("winner-profile").join("roaming"))
            .env("LOCALAPPDATA", root.join("winner-profile").join("local"))
            .env("TEMP", root)
            .env("TMP", root)
            .output()
            .expect("independent process publishes while A is filtering");
        assert!(
            output.status.success(),
            "winner must publish before A attempts its late lock: {} / {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        if let Some(time) = original_modified {
            fs::OpenOptions::new()
                .write(true)
                .open(&dest)
                .expect("winner exists")
                .set_modified(time)
                .expect("restore mtime without changing winner identity");
            let meta = fs::metadata(&dest).expect("stat winner");
            assert_eq!(meta.len(), winner.len() as u64);
            assert_eq!(meta.modified().expect("winner mtime"), time);
        }
        Ok(())
    };
    let err = state
        .execute_export_with_runners(
            &losing,
            &dest,
            None,
            &catalog,
            ExportFilterRunners {
                run_automation_filter: Some(&mut publish),
                ..Default::default()
            },
        )
        .expect_err("A must not silently replace B");
    assert!(
        err.contains(
            catalog
                .get("export-destination-changed")
                .expect("localized conflict")
        ),
        "{err}"
    );
    assert_eq!(fs::read(&dest).expect("winner survives"), winner);
}

#[cfg(windows)]
#[test]
fn w23_core01_export_winner_child() {
    let Some(path) = std::env::var_os("HLOUIS_CORE01_EXPORT_WINNER_PATH") else {
        return;
    };
    ui_dialogs_extra::export_script_to_path(
        &script(),
        &ui_dialogs_extra::ExportOptions::default(),
        Path::new(&path),
    )
    .expect("winner Export first");
}

#[test]
fn w23_core01_manual_save_still_checks_bytes_at_equal_size_and_mtime() {
    let fixture = tempfile::tempdir().expect("CORE-01 independent Save fixture");
    let root = fixture.path();
    let path = root.join("script.ass");
    let bytes = ass_core::serialize_ass_bytes(&script());
    fs::write(&path, &bytes).expect("create named source");
    let modified = fs::metadata(&path)
        .expect("stat source")
        .modified()
        .expect("mtime");
    let mut app = editor(&root.join("autosave"));
    app.open_file(&path).expect("capture loaded Save version");
    app.flush_pending_post_open();
    app.shell
        .doc
        .amend_text(0, "edit", "retained Save draft")
        .expect("dirty doc");

    let mut external = bytes;
    let text = b"CORE-01 fixture";
    let start = external
        .windows(text.len())
        .position(|part| part == text)
        .expect("fixture text");
    external[start] = b'S';
    fs::write(&path, &external).expect("in-place outside write");
    fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .expect("external version")
        .set_modified(modified)
        .expect("unchanged mtime");

    let err = app.save().expect_err("manual Save keeps its byte witness");
    let changed = app
        .shell
        .catalog
        .get("save-document-changed")
        .expect("localized conflict");
    assert!(err.to_string().contains(changed), "{err}");
    assert!(app.shell.doc.is_dirty());
    assert_eq!(fs::read(path).expect("external version survives"), external);
}

#[cfg(windows)]
#[test]
fn w23_core01_export_new_child_contender() {
    let Some(root) = std::env::var_os("HLOUIS_CORE01_EXPORT_RACE_ROOT") else {
        return;
    };
    let root = std::path::PathBuf::from(root);
    let side = std::env::var("HLOUIS_CORE01_EXPORT_RACE_SIDE").expect("fixture contender");
    assert!(matches!(side.as_str(), "A" | "B"));
    let dest = root.join("contended-new.ass");
    let mut script = script();
    script
        .ensure_events_section_mut()
        .get_event_mut(0)
        .expect("synthetic cue")
        .set_text(format!("New Export winner {side}"));
    let catalog = Catalog::for_locale(Locale::En);
    let mut state = ExportDialogState::default();
    state.automation_filters.push(ExportAutomationFilterEntry {
        id: "wait-for-both-observations".into(),
        name: "Synthetic test barrier".into(),
        description: String::new(),
        priority: 1,
        enabled: true,
    });
    let mut barrier = |_: &str, _: &mut ScriptFile| {
        // Export has already observed the destination before it starts any filter.
        assert!(!dest.exists(), "parent has not released either contender");
        fs::write(root.join(format!("ready-{side}")), []).expect("ready signal");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !root.join("publish-now").exists() {
            assert!(std::time::Instant::now() < deadline, "barrier timed out");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        Ok(())
    };
    let result = state.execute_export_with_runners(
        &script,
        &dest,
        None,
        &catalog,
        ExportFilterRunners {
            run_automation_filter: Some(&mut barrier),
            ..Default::default()
        },
    );
    match result {
        Ok(_) => println!("CORE01_NEW_EXPORT_WIN_{side}"),
        Err(err) => {
            assert_eq!(
                Some(err.as_str()),
                catalog.get("export-destination-changed"),
                "a losing creation must be an Export conflict, not a lock error"
            );
            println!("CORE01_NEW_EXPORT_CONFLICT_{side}");
        }
    }
}

#[cfg(windows)]
fn spawn_export_new_contender(root: &Path, side: &str) -> std::process::Child {
    let profile = root.join(format!("profile-{side}"));
    fs::create_dir(&profile).expect("independent fake profile");
    std::process::Command::new(std::env::current_exe().expect("this exact test executable"))
        .args([
            "--exact",
            "w23_core01_export_new_child_contender",
            "--nocapture",
        ])
        .env("HLOUIS_CORE01_EXPORT_RACE_ROOT", root)
        .env("HLOUIS_CORE01_EXPORT_RACE_SIDE", side)
        .env("APPDATA", &profile)
        .env("LOCALAPPDATA", &profile)
        .env("TMP", &profile)
        .env("TEMP", &profile)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn independent Export process")
}

#[cfg(windows)]
#[test]
fn w23_core01_new_export_two_processes_choose_one_winner_without_save_lock() {
    let fixture = tempfile::tempdir().expect("synthetic Export race");
    let root = fixture.path();
    let dest = root.join("contended-new.ass");
    // Keep a genuine Manual Save reservation live while both observed-new Export requests publish.
    // This is safe only if every proven-absent Manual Save also publishes without replacing.
    let save_reservation = SaveLockGuard::try_acquire_destination(&dest)
        .expect("reserve synthetic Save As destination")
        .expect("first reservation");
    let a = spawn_export_new_contender(root, "A");
    let b = spawn_export_new_contender(root, "B");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !root.join("ready-A").exists() || !root.join("ready-B").exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "contenders never both observed absence"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    fs::write(root.join("publish-now"), []).expect("release both contenders");

    let mut winner = None;
    let mut lost = 0;
    for (side, child) in [("A", a), ("B", b)] {
        let output = child.wait_with_output().expect("Export child output");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        if stdout.contains(&format!("CORE01_NEW_EXPORT_WIN_{side}")) {
            assert!(
                winner.replace(side).is_none(),
                "both processes reported winning"
            );
        } else {
            assert!(
                stdout.contains(&format!("CORE01_NEW_EXPORT_CONFLICT_{side}")),
                "{stdout}"
            );
            lost += 1;
        }
    }
    let winning_text = format!("New Export winner {}", winner.expect("exactly one winner"));
    assert_eq!(lost, 1);
    assert!(
        fs::read_to_string(&dest)
            .expect("published bytes")
            .contains(&winning_text)
    );
    drop(save_reservation);
    for entry in fs::read_dir(root).expect("fixture output directory") {
        let name = entry.expect("fixture entry").file_name();
        let name = name.to_string_lossy();
        assert!(
            !name.contains(".tmp-") && !name.ends_with(".save.lock"),
            "{name}"
        );
    }
}
