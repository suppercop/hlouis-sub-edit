use autosave::{
    DiscardOutcome, RecoveryCandidate, RecoveryLockIndex, SessionLock, SnapshotOwner,
    crash_recovery_filename, discard_snapshot, is_second_sub_autosave_filename,
    list_autosave_groups, parse_crash_recovery_parts, prune_expired_autosaves,
};
use recovery::{list_recoverable_scripts, restore_entry};
use std::fs::{self, File, FileTimes};
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

const ASS: &[u8] =
    b"[Script Info]\n[Events]\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Recovered\n";

fn write_before_clock_correction(path: &Path) {
    fs::write(path, ASS).expect("write synthetic ASS");
    File::options()
        .write(true)
        .open(path)
        .expect("open synthetic ASS")
        .set_times(FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(10)))
        .expect("simulate mtime from the incorrect clock");
}

fn candidate(path: &Path) -> RecoveryCandidate {
    RecoveryCandidate {
        path: path.to_owned(),
        modified: fs::metadata(path)
            .expect("synthetic file metadata")
            .modified()
            .expect("synthetic file mtime"),
    }
}

#[test]
fn core13_short_panic_clocks_offer_copies_but_never_discard_or_prune() {
    let dir = tempfile::tempdir().expect("isolated short panic fixture");
    let pid = 999_999_991;
    let main = crash_recovery_filename(None, "short-main", false, pid, 1, 42);
    let second = crash_recovery_filename(None, "short-second", true, pid, 2, 1_234);
    let legacy = "legacy.second-999999999-CRASH-RECOVERY.ass";
    let regular = "normal-1700000000000-CRASH-RECOVERY.ass";
    let decoys = [
        "legacy.AUTOSAVE.ass",
        "legacy-0042-CRASH-RECOVERY.ass",
        "legacy-42x-CRASH-RECOVERY.ass",
        "legacy-42-CRASH-RECOVERY.ASS.bak",
    ];
    let expected = [main.as_str(), second.as_str(), legacy, regular];
    for name in expected.into_iter().chain(decoys) {
        write_before_clock_correction(&dir.path().join(name));
    }
    // An unreadable identity must not hide a possible snapshot. Exact corrupt
    // markers make the two modern cases independent of process enumeration.
    for raw in [
        format!("short-main.p{pid}-1"),
        format!("short-second.second.p{pid}-2"),
    ] {
        fs::write(dir.path().join(format!("{raw}.session.lock")), b"corrupt")
            .expect("synthetic corrupt marker");
    }

    let entries = list_recoverable_scripts(dir.path()).expect("Crash Recovery listing");
    let groups = list_autosave_groups(dir.path()).expect("Open Autosaved listing");
    assert_eq!(
        entries.len(),
        expected.len(),
        "real short panic rows must be offered"
    );
    assert_eq!(
        groups
            .iter()
            .map(|group| group.versions.len())
            .sum::<usize>(),
        expected.len()
    );
    for name in expected {
        assert!(
            entries.iter().any(|entry| entry.display_name == name),
            "{name}"
        );
        assert!(
            groups
                .iter()
                .flat_map(|group| &group.versions)
                .any(|version| { version.path == dir.path().join(name) }),
            "{name}",
        );
    }
    assert!(!is_second_sub_autosave_filename(&main));
    assert!(is_second_sub_autosave_filename(&second));
    assert!(is_second_sub_autosave_filename(legacy));
    assert_eq!(parse_crash_recovery_parts(&main).expect("42 ms").3, Some(0));
    assert_eq!(
        parse_crash_recovery_parts(&second).expect("1234 ms").3,
        Some(1)
    );

    let mut owners = RecoveryLockIndex::scan(dir.path()).expect("owner index");
    for name in [main.as_str(), second.as_str(), legacy] {
        assert_eq!(owners.snapshot_owner(name, None), SnapshotOwner::Unknown);
        let original = dir.path().join(name);
        assert_eq!(
            discard_snapshot(&candidate(&original), None).expect("short panic discard"),
            DiscardOutcome::Protected
        );
        let entry = entries
            .iter()
            .find(|entry| entry.autosave_path == original)
            .expect("recoverable copy source");
        let copy = dir.path().join(format!("{name}.copy.ass"));
        restore_entry(entry, &copy).expect("restore bytes to independent copy");
        assert_eq!(fs::read(&copy).expect("read recovered copy"), ASS);
    }
    let ordinary = dir.path().join("legacy.AUTOSAVE.ass");
    assert_eq!(
        discard_snapshot(&candidate(&ordinary), None).expect("obsolete Aegisub name discard"),
        DiscardOutcome::Protected
    );
    let corrected_now = UNIX_EPOCH + Duration::from_secs(1_700_259_200);
    assert_eq!(
        prune_expired_autosaves(dir.path(), 1, corrected_now).expect("post-correction age prune"),
        1,
        "only ordinary, valid aged panic snapshot is pruned",
    );
    assert!(!dir.path().join(regular).exists());
    for name in [main.as_str(), second.as_str(), legacy]
        .into_iter()
        .chain(decoys)
    {
        assert_eq!(
            fs::read(dir.path().join(name)).expect("original kept"),
            ASS,
            "{name}"
        );
    }
}

#[test]
fn core13_suspect_clock_panic_uses_live_pid_gate_and_protects_owned_sentinel() {
    let dir = tempfile::tempdir().expect("isolated live panic fixture");
    let pid = std::process::id();
    let live_second = crash_recovery_filename(None, "live-short", true, pid, 8, 42);
    let owned_zero = crash_recovery_filename(None, "owned-zero", false, pid, 7, 0);
    let (marker, _) = SessionLock::acquire(dir.path(), &format!("owned-zero.p{pid}-7"))
        .expect("take exact synthetic panic marker");
    let zero_path = dir.path().join(&owned_zero);
    write_before_clock_correction(&zero_path);
    write_before_clock_correction(&dir.path().join(&live_second));

    let mut owners = RecoveryLockIndex::scan(dir.path()).expect("owner index");
    assert_eq!(
        owners.snapshot_owner(&live_second, None),
        SnapshotOwner::OtherLive
    );
    assert_eq!(
        owners.snapshot_owner(&owned_zero, None),
        SnapshotOwner::OtherLive
    );
    assert_eq!(
        owners.snapshot_owner(&owned_zero, Some(&marker)),
        SnapshotOwner::Unknown
    );
    assert!(owners.may_offer_name(&owned_zero, Some(&marker)));
    assert!(
        list_recoverable_scripts(dir.path())
            .expect("Crash Recovery listing")
            .is_empty()
    );
    assert_eq!(
        list_autosave_groups(dir.path()).expect("Open Autosaved listing"),
        [] as [autosave::AutosaveFileGroup; 0]
    );
    assert_eq!(
        discard_snapshot(&candidate(&zero_path), Some(&marker)).expect("owned sentinel discard"),
        DiscardOutcome::Protected
    );
    let corrected_now = UNIX_EPOCH + Duration::from_secs(1_700_259_200);
    assert_eq!(
        prune_expired_autosaves(dir.path(), 1, corrected_now).expect("post-correction age prune"),
        0
    );
    for name in [live_second, owned_zero] {
        assert_eq!(fs::read(dir.path().join(name)).expect("original kept"), ASS);
    }
}
