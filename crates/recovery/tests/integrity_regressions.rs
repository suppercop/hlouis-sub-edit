use recovery::{
    DiffLine, FALLBACK_RECOVERY_DIR_NAME, FaultMode, RecoveryDialogState, SessionSentinel,
    atomic_save_with_fsync, cleanup_stale_temp_files, cleanup_stale_temp_files_in_dirs,
    compute_line_diff, count_diff_lines, discard_all_entries, discard_all_entries_in_allowed_dirs,
    discard_entry_in_allowed_dirs, fallback_recovery_dir, format_unix_timestamp,
    list_recoverable_scripts, list_recoverable_scripts_in_dirs, scan_recoverable_scripts,
    scan_recoverable_scripts_in_dirs, scan_recovery_dirs_single_pass,
    show_recovery_dialog_with_warnings, write_recovery_with_fallback,
    write_recovery_with_fallback_report,
};
use std::io::ErrorKind;
use tempfile::tempdir;

#[test]
fn list_recoverable_skips_dirs_empty_and_corrupt_and_accepts_uppercase_ass() {
    let dir = tempdir().expect("tmp");
    std::fs::create_dir(dir.path().join("subdir.AUTOSAVE.1700000000000-0001.ass")).expect("subdir");
    std::fs::write(
        dir.path().join("empty.AUTOSAVE.1700000000000-0001.ass"),
        b"",
    )
    .expect("empty");
    std::fs::write(
        dir.path().join("corrupt.AUTOSAVE.1700000000000-0001.ass"),
        [0xEF, 0xBB, 0xBF, 0xFF, 0xFE],
    )
    .expect("corrupt");
    std::fs::write(
        dir.path().join("UPPER.AUTOSAVE.1700000000000-0001.ASS"),
        b"[Script Info]\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Hi\n",
    )
    .expect("upper");

    let list = list_recoverable_scripts(dir.path()).expect("list");
    assert_eq!(list.len(), 1);
    assert_eq!(
        list[0].display_name,
        "UPPER.AUTOSAVE.1700000000000-0001.ASS"
    );
    assert_eq!(list[0].event_line_count, 1);

    // atomic_save_with_fsync uses unique temp files and cleans up on real errors.
    let target = dir.path().join("out.ass");
    atomic_save_with_fsync(&target, b"hello", FaultMode::None).expect("save");
    assert_eq!(std::fs::read(&target).expect("read"), b"hello");
}

#[test]
fn scan_recoverable_reports_warnings_and_filters_hidden_and_tmp_files() {
    let dir = tempdir().expect("tmp");
    let valid_ass = b"[Events]\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Ok\n";
    std::fs::write(
        dir.path().join("good.AUTOSAVE.1700000000000-0001.ass"),
        valid_ass,
    )
    .expect("good");
    std::fs::write(
        dir.path().join("empty.AUTOSAVE.1700000000000-0001.ass"),
        b"",
    )
    .expect("empty");
    std::fs::write(
        dir.path().join("corrupt.AUTOSAVE.1700000000000-0001.ass"),
        [0xEF, 0xBB, 0xBF, 0xFF, 0xFE],
    )
    .expect("corrupt");
    // Hidden and temporary crash remnants must be ignored without warnings.
    std::fs::write(dir.path().join(".hidden.ass"), valid_ass).expect("hidden");
    std::fs::write(dir.path().join("remnant.tmp.ass"), valid_ass).expect("tmp.ass");
    std::fs::write(dir.path().join(".good.ass.tmp-123-0"), valid_ass).expect("dot tmp");

    let report = scan_recoverable_scripts(dir.path()).expect("scan");
    assert_eq!(report.entries.len(), 1);
    assert_eq!(
        report.entries[0].display_name,
        "good.AUTOSAVE.1700000000000-0001.ass"
    );
    assert_eq!(report.entries[0].event_line_count, 1);
    assert_eq!(report.warnings.len(), 2);
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("empty") && w.contains("empty.AUTOSAVE.1700000000000-0001.ass"))
    );
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("corrupt") && w.contains("corrupt.AUTOSAVE.1700000000000-0001.ass"))
    );
}

#[test]
fn fast_event_count_matches_ass_core_across_sections_and_utf16() {
    let dir = tempdir().expect("tmp");
    let complex_ass = "\u{FEFF}[Script Info]\nTitle: Test\nDialogue: not-an-event\n\n\
        [Fonts]\nfontname: test.ttf\n[ENCODED_LINE]\n\n\
        [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
        Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,One\r\n\
        Comment: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,Two\n\
        dialogue: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,Three\n\
        comment: 0,0:00:04.00,0:00:05.00,Default,,0,0,0,,Four\n\
        ; pure semicolon comment\n\
        [Aegisub Extradata]\nDialogue: ignored-outside-events\n";

    let utf8_path = dir
        .path()
        .join("complex_utf8.AUTOSAVE.1700000000000-0001.ass");
    std::fs::write(&utf8_path, complex_ass.as_bytes()).expect("write utf8");

    // Also test UTF-16LE with BOM
    let mut utf16le = vec![0xFFu8, 0xFEu8];
    for unit in complex_ass.encode_utf16() {
        utf16le.extend_from_slice(&unit.to_le_bytes());
    }
    let utf16_path = dir
        .path()
        .join("complex_utf16.AUTOSAVE.1700000000000-0001.ass");
    std::fs::write(&utf16_path, &utf16le).expect("write utf16");

    let expected_utf8 = ass_core::parse_ass_bytes(complex_ass.as_bytes())
        .0
        .value
        .events()
        .count();
    let expected_utf16 = ass_core::parse_ass_bytes(&utf16le).0.value.events().count();
    assert_eq!(expected_utf8, 4);
    assert_eq!(expected_utf16, 4);

    let list = list_recoverable_scripts(dir.path()).expect("list");
    assert_eq!(list.len(), 2);
    for entry in &list {
        assert_eq!(entry.event_line_count, 4);
    }
}

#[test]
fn atomic_save_handles_long_filenames_and_rejects_readonly_dir_and_empty() {
    let dir = tempdir().expect("tmp");

    // Long filename near 255-byte POSIX limit (220 ASCII chars + ".ass" = 224 bytes)
    let long_name = format!("{}.ass", "a".repeat(220));
    let long_target = dir.path().join(long_name);
    atomic_save_with_fsync(&long_target, b"long-ok", FaultMode::None).expect("long filename save");
    assert_eq!(std::fs::read(&long_target).expect("read long"), b"long-ok");

    // Multibyte UTF-8 long filename (>160 bytes) tests char-boundary truncation
    let utf8_long = format!("{}.ass", "字".repeat(65)); // 195 + 4 = 199 bytes
    let utf8_target = dir.path().join(utf8_long);
    atomic_save_with_fsync(&utf8_target, b"utf8-ok", FaultMode::None).expect("utf8 long save");
    assert_eq!(std::fs::read(&utf8_target).expect("read utf8"), b"utf8-ok");

    // Empty path rejected
    let empty_err = atomic_save_with_fsync(std::path::Path::new(""), b"x", FaultMode::None)
        .expect_err("empty target must fail");
    assert!(matches!(
        empty_err,
        recovery::RecoveryError::Io(ref e) if e.kind() == ErrorKind::InvalidInput
    ));

    // Existing directory rejected without writing temp file
    let sub = dir.path().join("existing_dir");
    std::fs::create_dir(&sub).expect("mkdir");
    let dir_err = atomic_save_with_fsync(&sub, b"x", FaultMode::None)
        .expect_err("directory target must fail");
    assert!(matches!(
        dir_err,
        recovery::RecoveryError::Io(ref e) if e.kind() == ErrorKind::IsADirectory
    ));

    // Read-only target rejected
    let ro = dir.path().join("readonly.ass");
    std::fs::write(&ro, b"original").expect("write ro");
    let mut perms = std::fs::metadata(&ro).expect("meta").permissions();
    perms.set_readonly(true);
    std::fs::set_permissions(&ro, perms).expect("set ro");

    let ro_err = atomic_save_with_fsync(&ro, b"overwrite", FaultMode::None)
        .expect_err("read-only target must fail");
    assert!(matches!(
        ro_err,
        recovery::RecoveryError::Io(ref e) if e.kind() == ErrorKind::PermissionDenied
    ));
    assert_eq!(std::fs::read(&ro).expect("still original"), b"original");

    // Restore writable permission so tempdir cleans up cleanly on all platforms.
    #[allow(clippy::permissions_set_readonly_false)]
    {
        let mut perms = std::fs::metadata(&ro).expect("meta").permissions();
        perms.set_readonly(false);
        std::fs::set_permissions(&ro, perms).expect("unset ro");
    }
}

#[test]
fn compute_line_diff_resynchronizes_on_insertions_and_deletions() {
    let disk = "line1\nline2\nline3\nline4\nline5\n";
    let inserted = "line0\nline1\nline2\nline3\nline4\nline5\n";
    let diff = compute_line_diff(disk, inserted);
    assert_eq!(
        diff,
        vec![
            DiffLine::Added("line0".to_owned()),
            DiffLine::Same("line1".to_owned()),
            DiffLine::Same("line2".to_owned()),
            DiffLine::Same("line3".to_owned()),
            DiffLine::Same("line4".to_owned()),
            DiffLine::Same("line5".to_owned()),
        ]
    );

    let deleted = "line1\nline2\nline4\nline5\n";
    let diff_del = compute_line_diff(disk, deleted);
    assert_eq!(
        diff_del,
        vec![
            DiffLine::Same("line1".to_owned()),
            DiffLine::Same("line2".to_owned()),
            DiffLine::Removed("line3".to_owned()),
            DiffLine::Same("line4".to_owned()),
            DiffLine::Same("line5".to_owned()),
        ]
    );
}

#[test]
fn count_diff_lines_handles_crlf_prefixes_and_edge_cases() {
    assert_eq!(count_diff_lines("", ""), 0);
    assert_eq!(count_diff_lines("a\nb\n", "a\r\nb\r\n"), 0);
    assert_eq!(count_diff_lines("a\nb", "a\nb\nc"), 1);
    assert_eq!(count_diff_lines("a\nb\nc", "a\nb"), 1);
    assert_eq!(count_diff_lines("a\nb\nc\n", "a\nX\nc\n"), 1);
    assert_eq!(count_diff_lines("a\rb", "a\r\nb"), 2);
}

#[test]
fn sentinel_concurrent_claim_cleanup_discard_all_and_timestamp_formatting() {
    let dir = tempdir().expect("tmp");
    let sentinel = SessionSentinel::new(dir.path());
    sentinel.mark_session_started().expect("claim absent");
    assert!(sentinel.is_owned_by_current_process());
    assert!(!sentinel.was_unclean_shutdown());
    sentinel.mark_clean_shutdown().expect("clean");

    // Stale temp file cleanup
    let valid_ass = b"[Events]\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Keep\n";
    std::fs::write(dir.path().join("keep.ass"), valid_ass).expect("keep");
    std::fs::write(dir.path().join(".keep.ass.tmp-42-0"), b"partial").expect("tmp1");
    std::fs::write(dir.path().join(".other.ass.tmp-99-1"), b"partial").expect("tmp2");
    let cleaned = cleanup_stale_temp_files(dir.path()).expect("cleanup");
    assert_eq!(cleaned, 2);
    assert!(dir.path().join("keep.ass").exists());

    // Discard all genuine snapshots, but never the ordinary ASS beside them.
    let snapshot = dir.path().join("discard.AUTOSAVE.1700000000000-0001.ass");
    std::fs::write(&snapshot, valid_ass).expect("genuine snapshot");
    let entries = list_recoverable_scripts(dir.path()).expect("list");
    assert_eq!(entries.len(), 1);
    let errs = discard_all_entries(&entries);
    assert!(errs.is_empty());
    assert!(!snapshot.exists());
    assert_eq!(
        std::fs::read(dir.path().join("keep.ass")).expect("ordinary ASS kept"),
        valid_ass,
    );
    assert!(
        list_recoverable_scripts(dir.path())
            .expect("list2")
            .is_empty()
    );

    // Timestamp formatting
    assert_eq!(format_unix_timestamp(0), "unknown time");
    assert_eq!(
        format_unix_timestamp(1_700_000_000),
        "2023-11-14 22:13:20 UTC"
    );
    assert_eq!(
        format_unix_timestamp(1_709_164_800),
        "2024-02-29 00:00:00 UTC"
    );

    // Dialog empty state & warnings rendering
    let mut state = RecoveryDialogState::default();
    let warnings = vec!["skipped empty autosave empty.ass".to_owned()];
    let cat = i18n_catalog::Catalog::for_locale(i18n_catalog::Locale::En);
    let mut harness = egui_kittest::Harness::builder()
        .with_accessibility_check(false)
        .build_ui(|ui| {
            let _ = show_recovery_dialog_with_warnings(ui, &mut state, &warnings, &cat);
        });
    harness.run();
}

#[test]
fn w23_core12_one_pass_listing_keeps_live_hidden_and_unknown_recover_only() {
    let dir = tempdir().expect("isolated recovery fixture");
    let (live, _) = autosave::SessionLock::acquire(dir.path(), "live").expect("active session");
    let valid = b"[Events]\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Ok\n";
    for name in [
        "live.AUTOSAVE.1700000000123.ass",
        "unknown.AUTOSAVE.1700000000123.ass",
        "plain.AUTOSAVE.1700000000123.ass",
    ] {
        std::fs::write(dir.path().join(name), valid).expect("snapshot fixture");
    }
    std::fs::write(dir.path().join("unknown.session.lock"), b"").expect("malformed marker");
    std::fs::write(dir.path().join("unrelated.session.lock"), b"").expect("unrelated marker");

    let (mut index, scripts) =
        autosave::RecoveryLockIndex::scan_with_script_entries(dir.path()).expect("shared listing");
    assert_eq!(scripts.len(), 3);
    assert!(!index.may_offer_name("live.AUTOSAVE.1700000000123.ass", None));
    assert!(index.may_offer_name("live.AUTOSAVE.1700000000123.ass", Some(&live)));
    assert!(index.may_offer_name("unknown.AUTOSAVE.1700000000123.ass", None));

    let report = scan_recoverable_scripts(dir.path()).expect("scan");
    assert_eq!(report.entries.len(), 2);
    assert_eq!(report.warnings.len(), 1);
    assert!(report.warnings[0].contains("unknown.session.lock"));
    let protected = report
        .entries
        .iter()
        .find(|entry| entry.display_name.starts_with("unknown."))
        .expect("malformed owner snapshot stays visible");
    let candidate = autosave::RecoveryCandidate {
        path: protected.autosave_path.clone(),
        modified: protected.modified,
    };
    assert_eq!(
        autosave::discard_snapshot(&candidate, None).expect("protect uncertain owner"),
        autosave::DiscardOutcome::Protected
    );
    assert!(candidate.path.is_file());
}

#[test]
fn w23_core12_no_marker_fast_path_still_checks_snapshot_pid() {
    let dir = tempdir().expect("isolated recovery fixture");
    let valid = b"[Events]\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Ok\n";
    let pid = std::process::id();
    for seq in 1..=3 {
        let name = format!("live.p{pid}-{seq}.AUTOSAVE.1700000000123.ass");
        std::fs::write(dir.path().join(name), valid).expect("snapshot fixture");
    }
    std::fs::write(dir.path().join("plain.AUTOSAVE.1700000000123.ass"), valid)
        .expect("plain fixture");
    let list = list_recoverable_scripts(dir.path()).expect("list");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].display_name, "plain.AUTOSAVE.1700000000123.ass");
}

#[test]
fn core13_standalone_recovery_scan_and_filter_reject_ordinary_aliases() {
    let dir = tempdir().expect("isolated fixture");
    let valid = b"[Events]\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Keep\n";
    let snapshot = dir.path().join("owner.AUTOSAVE.1700000000100-0001.ass");
    std::fs::write(&snapshot, valid).expect("write real snapshot");
    for name in [
        "owner.AUTOSAVE.notes.ass",
        "mixed.aUtOsAvE.notes.ASS",
        "dead-label-CRASH-RECOVERY.ass",
        "regular.ass",
    ] {
        std::fs::write(dir.path().join(name), valid).expect("write decoy");
    }

    for entries in [
        list_recoverable_scripts(dir.path()).expect("default recovery scan"),
        recovery::scan_recoverable_scripts_filtered(dir.path(), |_| true)
            .expect("permissive caller cannot weaken identity check")
            .entries,
    ] {
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(entries[0].autosave_path, snapshot);
    }

    let entries = list_recoverable_scripts(dir.path()).expect("list for discard");
    assert!(discard_all_entries(&entries).is_empty());
    assert!(!snapshot.exists());
    assert_eq!(
        std::fs::read(dir.path().join("owner.AUTOSAVE.notes.ass")).expect("decoy survives"),
        valid,
    );
}

struct ChildGuard(Option<std::process::Child>);

impl ChildGuard {
    fn kill_and_wait(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill_and_wait();
    }
}

#[test]
fn w23_item_d_live_child_helper() {
    let Some(ready_path) = std::env::var_os("HLOUIS_RECOVERY_LIVE_CHILD_READY") else {
        return;
    };
    std::fs::write(&ready_path, std::process::id().to_string()).expect("signal ready");
    std::thread::sleep(std::time::Duration::from_secs(30));
}

fn assert_temp_presence(dir: &std::path::Path, names: &[String], expected: bool, reason: &str) {
    for name in names {
        assert_eq!(dir.join(name).exists(), expected, "{reason}: {name}");
    }
}

#[test]
fn w23_item_d_cleanup_stale_temp_files_verifies_dead_pid_and_strict_patterns() {
    let dir = tempdir().expect("isolated temp cleanup dir");
    let ready_file = dir.path().join("child_ready.txt");
    let exe = std::env::current_exe().expect("current test executable");
    let child = std::process::Command::new(exe)
        .args(["--exact", "w23_item_d_live_child_helper", "--nocapture"])
        .env("HLOUIS_RECOVERY_LIVE_CHILD_READY", &ready_file)
        .spawn()
        .expect("spawn live child helper");
    let mut guard = ChildGuard(Some(child));

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !ready_file.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "live child helper did not start in time"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let child_pid: u32 = std::fs::read_to_string(&ready_file)
        .expect("read child pid")
        .trim()
        .parse()
        .expect("parse child pid");

    let self_pid = std::process::id();
    let dead_pid = 999_999_999u32;

    let dead_temps = [
        format!(".sub.ass.tmp-{dead_pid}-0"),
        format!(".my.tmp-file.ass.tmp-{dead_pid}-1"),
        format!(".fonts_zip.{dead_pid}.0.tmp"),
        format!(".font_copy.{dead_pid}.1.tmp"),
        format!(".font_sym.{dead_pid}.2.tmp"),
    ];
    let live_self_temps = [
        format!(".live_self.ass.tmp-{self_pid}-0"),
        format!(".fonts_zip.{self_pid}.0.tmp"),
    ];
    let live_child_temps = [
        format!(".live_child.ass.tmp-{child_pid}-0"),
        format!(".fonts_zip.{child_pid}.1.tmp"),
    ];
    let unrelated = [
        "keep.ass",
        ".hidden.ass",
        ".my.tmp-notes.txt",
        ".sub.ass.tmp-999999999-0.bak",
        ".sub.ass.tmp-0-0",
        ".fonts_zip.randomid.tmp",
        ".unrelated.999999999.0.tmp",
        "ep01.AUTOSAVE.1700000000000-00000001.ass",
    ];

    for name in dead_temps
        .iter()
        .chain(live_self_temps.iter())
        .chain(live_child_temps.iter())
        .map(String::as_str)
        .chain(unrelated)
    {
        std::fs::write(dir.path().join(name), b"synthetic").expect("seed fixture");
    }
    #[cfg(windows)]
    let system_pid_temp = dir.path().join(".system.ass.tmp-4-0");
    #[cfg(windows)]
    std::fs::write(&system_pid_temp, b"synthetic").expect("seed system pid temp");

    let cleaned = cleanup_stale_temp_files(dir.path()).expect("cleanup while child alive");
    assert_eq!(
        cleaned,
        dead_temps.len(),
        "only confirmed-dead temp files matching known patterns must be removed"
    );
    assert_temp_presence(dir.path(), &dead_temps, false, "dead temp kept");
    assert_temp_presence(dir.path(), &live_self_temps, true, "live temp deleted");
    assert_temp_presence(dir.path(), &live_child_temps, true, "live child deleted");
    for name in unrelated {
        assert!(
            dir.path().join(name).exists(),
            "unrelated file deleted: {name}"
        );
    }
    #[cfg(windows)]
    assert!(
        system_pid_temp.exists(),
        "ERROR_ACCESS_DENIED system PID 4 temp must be treated as alive"
    );

    guard.kill_and_wait();
    let cleaned_after_exit =
        cleanup_stale_temp_files(dir.path()).expect("cleanup after child terminated");
    assert_eq!(cleaned_after_exit, live_child_temps.len());
    assert_temp_presence(
        dir.path(),
        &live_child_temps,
        false,
        "terminated child temp not cleaned",
    );
    assert_temp_presence(dir.path(), &live_self_temps, true, "own live temp deleted");
    #[cfg(windows)]
    assert!(system_pid_temp.exists());
}

#[test]
fn w23_item_i_fallback_recovery_dir_write_scan_and_allowed_discard() {
    let fb_default = fallback_recovery_dir();
    assert_eq!(
        fb_default.file_name().and_then(|n| n.to_str()),
        Some(FALLBACK_RECOVERY_DIR_NAME)
    );
    assert_eq!(fb_default.parent(), Some(std::env::temp_dir().as_path()));

    let root = tempdir().expect("tmp root");
    let primary_ok = root.path().join("primary_ok");
    let primary_blocked = root.path().join("primary_blocked_file");
    let fallback_dir = root.path().join("fallback_isolated");
    let outside_dir = root.path().join("outside_temp");
    std::fs::create_dir_all(&primary_ok).expect("mkdir primary_ok");
    std::fs::write(&primary_blocked, b"blocking file").expect("write blocking file");
    std::fs::create_dir_all(&fallback_dir).expect("mkdir fallback_dir");
    std::fs::create_dir_all(&outside_dir).expect("mkdir outside_dir");

    let valid_ass =
        b"[Script Info]\nTitle: Synthetic\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Line1\n";

    // Primary write succeeds without hitting fallback.
    let ok_target = primary_ok.join("ok.AUTOSAVE.1700000000000-0001.ass");
    let ok_outcome = write_recovery_with_fallback_report(&ok_target, &fallback_dir, valid_ass)
        .expect("primary write succeeds");
    assert!(!ok_outcome.used_fallback);
    assert!(ok_outcome.primary_error.is_none());
    assert_eq!(ok_outcome.path, ok_target);

    // Blocked primary falls back atomically to fallback_dir.
    let blocked_name = "crashed.p999999999-1-1700000000000-CRASH-RECOVERY.ass";
    let blocked_target = primary_blocked.join(blocked_name);
    let fb_path = write_recovery_with_fallback(&blocked_target, &fallback_dir, valid_ass)
        .expect("fallback write succeeds");
    assert_eq!(fb_path.parent(), Some(fallback_dir.as_path()));
    assert_eq!(std::fs::read(&fb_path).expect("read fallback"), valid_ass);

    // Blocked primary + blocked fallback must return explicit Err (never silent).
    let blocked_fb = root.path().join("blocked_fb_file");
    std::fs::write(&blocked_fb, b"block fb").expect("block fb");
    assert!(write_recovery_with_fallback_report(&blocked_target, &blocked_fb, valid_ass).is_err());

    // Add stale session sentinel to primary_ok and a valid snapshot to fallback_dir; scan across
    // primary_blocked (broken) + primary_ok (with duplicate) + fallback_dir + non_existent.
    std::fs::write(
        primary_ok.join(".hlouis_session.p999999999.lock"),
        b"pid=999999999\nstart_time=1\nts=1\n",
    )
    .expect("stale sentinel");
    // Ordinary non-snapshot `.ass` and dotfiles must be pre-filtered (zero warnings, not offered).
    std::fs::write(primary_ok.join("ordinary_notes.ass"), b"not a snapshot").expect("notes");
    std::fs::write(fallback_dir.join(".hidden_tmp.ass"), b"dotfile").expect("dotfile");
    let missing_dir = root.path().join("not_created_yet");

    let scan = scan_recovery_dirs_single_pass([
        primary_blocked.as_path(),
        primary_ok.as_path(),
        primary_ok.as_path(),
        fallback_dir.as_path(),
        missing_dir.as_path(),
    ])
    .expect("single-pass multi-dir scan survives broken primary");
    assert!(scan.unclean_session_detected);
    assert_eq!(scan.entries.len(), 2);
    assert_eq!(scan.warnings.len(), 1);

    let listed = list_recoverable_scripts_in_dirs([&primary_ok, &fallback_dir]).expect("list");
    assert_eq!(listed.len(), 2);
    let report =
        scan_recoverable_scripts_in_dirs([&primary_blocked, &fallback_dir]).expect("scan report");
    assert_eq!(report.entries.len(), 1);
    assert_eq!(report.warnings.len(), 1);
    assert!(scan_recovery_dirs_single_pass([&primary_blocked, &missing_dir]).is_err());

    // Multi-dir temp cleanup cleans dead temp files in both primary_ok and fallback_dir.
    std::fs::write(primary_ok.join(".p.ass.tmp-999999999-0"), b"dead").expect("p tmp");
    std::fs::write(fallback_dir.join(".f.ass.tmp-999999999-1"), b"dead").expect("f tmp");
    assert_eq!(
        cleanup_stale_temp_files_in_dirs([&primary_ok, &fallback_dir, &primary_ok])
            .expect("multi temp clean"),
        2
    );

    // Safe discard: refuse deleting snapshots outside allowed_dirs (e.g., bare %TEMP%).
    let outside_snap = outside_dir.join("outside.AUTOSAVE.1700000000000-0001.ass");
    std::fs::write(&outside_snap, valid_ass).expect("outside snap");
    let outside_entries = list_recoverable_scripts(&outside_dir).expect("outside list");
    assert_eq!(outside_entries.len(), 1);

    let allowed = [primary_ok.as_path(), fallback_dir.as_path()];
    let denied = discard_entry_in_allowed_dirs(&outside_entries[0], &allowed)
        .expect_err("must reject unowned dir outside allowed_dirs");
    let recovery::RecoveryError::Io(err) = denied else {
        panic!("expected PermissionDenied, got {denied:?}");
    };
    assert_eq!(err.kind(), ErrorKind::PermissionDenied);
    assert!(
        outside_snap.exists(),
        "outside snapshot must remain untouched"
    );

    let errs = discard_all_entries_in_allowed_dirs(&listed, &allowed);
    assert!(
        errs.is_empty(),
        "expected allowed discards to succeed: {errs:?}"
    );
    assert!(!ok_target.exists());
    assert!(!fb_path.exists());
}
