use autosave::{
    DiscardOutcome, RecoveryCandidate, cleanup_untitled_autosaves, discard_snapshot,
    discover_recoveries, is_autosave_or_crash_recovery_filename, list_autosave_groups,
    prune_expired_autosaves, write_autosave_now,
};
use std::fs::{self, File, FileTimes};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const PAYLOAD: &[u8] = b"[Script Info]\nTitle: CORE-13 synthetic fixture\n[Events]\n";
const DECOYS: &[&str] = &[
    "owner.AUTOSAVE.notes.ass",
    "x.AUTOSAVE.ass.bak",
    "AUTOSAVE.ass",
    "owner.AUTOSAVE.ass", // Aegisub 3.0 bare spelling is unsafe to assume.
    "mixed.aUtOsAvE.notes.ASS",
    "owner.AUTOSAVE.-0001.ass",
    "owner.AUTOSAVE.1700000000000-12x4.ass",
    "owner.AUTOSAVE.1700000000000-0001.ass.notes.ass",
    "owner.AUTOSAVE.1700000000000-no-sequence.ass",
    "owner.AUTOSAVE.1700000000000-1.ass",
    "owner.AUTOSAVE.1000-0001.ass",
    "owner.AUTOSAVE.1700000000000-00001.ass",
    "owner.AUTOSAVE.01700000000000-0001.ass",
    "owner.20260101-010101.AUTOSAVE.ass",
    "owner.AUTOSAVE.1700000000000-1-2.ass",
    "owner.AUTOSAVE.18446744073709551616-1.ass",
    "owner.AUTOSAVE.+1700000000000-1.ass",
    "owner.2026-02-29-12-00-00.AUTOSAVE.ass",
    "owner.2026-01-01-24-00-00.AUTOSAVE.ass",
    "owner.123-4.AUTOSAVE.ass",
    "owner.p0-1.AUTOSAVE.1700000000000-00000001.ass",
    "owner.p4294967296-1.AUTOSAVE.1700000000000-00000001.ass",
    "owner.p7--1.AUTOSAVE.1700000000000-00000001.ass",
    "owner-undated-CRASH-RECOVERY.ass",
    "owner-00-CRASH-RECOVERY.ass",
    "owner-O-CRASH-RECOVERY.ass",
    "owner-18446744073709551616-CRASH-RECOVERY.ass",
    "owner-notes.ass",
];
const REAL: &[&str] = &[
    "owner.AUTOSAVE.1700000000000-00000001.ass",
    "episode.0123456789abcdef.second.AUTOSAVE.1700000003000-00000001.ass",
    "owner.ass.2024-02-29-12-00-00.AUTOSAVE.ass",
    "historic.AUTOSAVE.1700000000123-0001.ass",
    "historic.AUTOSAVE.1700000000124-10000.ass",
    "historic.AUTOSAVE.1700000000123.ass",
    "panic-1700000000000-CRASH-RECOVERY.ass",
    "legacy-panic-0-CRASH-RECOVERY.ass",
];

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let token = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "hlouis-core13-regression-{}-{token}-{seq}",
            std::process::id(),
        ));
        fs::create_dir(&path).expect("fresh synthetic directory");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn add(&self, name: &str) -> PathBuf {
        let path = self.path().join(name);
        let mut file = File::create_new(&path).expect("new synthetic file");
        file.write_all(PAYLOAD).expect("write synthetic ASS");
        file.set_times(
            FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
        )
        .expect("mark synthetic file as old");
        path
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // This fixture creates only direct children; do not recurse or follow paths.
        if let Ok(entries) = fs::read_dir(self.path()) {
            for entry in entries.flatten() {
                let _ = fs::remove_file(entry.path());
            }
        }
        let _ = fs::remove_dir(self.path());
    }
}

#[test]
fn core13_snapshot_names_require_the_complete_identity() {
    let wrongly_recognized: Vec<_> = DECOYS
        .iter()
        .copied()
        .filter(|name| is_autosave_or_crash_recovery_filename(name))
        .collect();
    assert!(wrongly_recognized.is_empty(), "{wrongly_recognized:?}");
    for name in REAL {
        assert!(is_autosave_or_crash_recovery_filename(name), "{name}");
    }
}

#[test]
fn core13_age_prune_preserves_user_filenames_and_removes_real_old_snapshots() {
    let dir = Fixture::new();
    let decoys: Vec<_> = DECOYS.iter().map(|name| dir.add(name)).collect();
    let real: Vec<_> = REAL.iter().map(|name| dir.add(name)).collect();
    let now = UNIX_EPOCH + Duration::from_secs(1_700_259_200);
    let fresh = dir.add("recent.AUTOSAVE.1700259200000-10000.ass");
    File::options()
        .write(true)
        .open(&fresh)
        .expect("open recent fixture")
        .set_times(FileTimes::new().set_modified(now - Duration::from_secs(60)))
        .expect("mark five-digit fixture as current");
    let before = list_autosave_groups(dir.path()).expect("list before prune");
    assert!(
        before
            .iter()
            .flat_map(|group| &group.versions)
            .any(|version| version.path == fresh),
        "five-digit sequence must be offered before pruning",
    );
    let removed = prune_expired_autosaves(dir.path(), 1, now).expect("age-based retention");
    assert_eq!(
        fs::read(&fresh).expect("recent five-digit snapshot kept"),
        PAYLOAD
    );
    let lost: Vec<_> = decoys.iter().filter(|path| !path.exists()).collect();
    assert!(lost.is_empty(), "retention deleted ordinary ASS: {lost:?}");
    assert_eq!(removed, real.len(), "expired genuine snapshots still prune");
    for path in real {
        assert!(!path.exists(), "not pruned: {}", path.display());
    }
    for path in decoys {
        assert_eq!(fs::read(path).expect("kept bytes"), PAYLOAD);
    }
}

#[test]
fn core13_open_autosaved_list_never_offers_decoy_names() {
    let dir = Fixture::new();
    for &name in DECOYS.iter().chain(REAL) {
        dir.add(name);
    }
    let mut listed: Vec<_> = list_autosave_groups(dir.path())
        .expect("list Open Autosaved")
        .into_iter()
        .flat_map(|group| group.versions)
        .map(|version| {
            version
                .path
                .file_name()
                .expect("filename")
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    listed.sort_unstable();
    let mut expected = REAL.to_vec();
    expected.sort_unstable();
    assert_eq!(listed, expected);
}

#[test]
fn core13_per_document_recovery_ignores_a_matching_stem_with_invalid_timestamp() {
    let dir = Fixture::new();
    let decoy = dir.add("owner.AUTOSAVE.notes.ass");
    let genuine = dir.add("owner.AUTOSAVE.1700000000000-00000001.ass");
    let report = discover_recoveries(dir.path(), "owner", None).expect("document crash recovery");
    let offered: Vec<_> = report.candidates.into_iter().map(|r| r.path).collect();
    assert!(
        !offered.contains(&decoy),
        "offered as recovery: {offered:?}"
    );
    assert_eq!(offered, vec![genuine]);
}

#[test]
fn core13_count_prune_ignores_non_snapshot_names_for_the_same_raw_stem() {
    let dir = Fixture::new();
    let decoy = dir.add("owner.AUTOSAVE.notes.ass");
    let previous = dir.add("owner.AUTOSAVE.1700000000000-00000001.ass");
    let new =
        write_autosave_now(dir.path(), "owner", PAYLOAD, 1, None).expect("count-based retention");
    assert_eq!(fs::read(decoy).expect("keep ordinary ASS"), PAYLOAD);
    assert!(
        !previous.exists(),
        "previous genuine autosave must be pruned"
    );
    assert!(new.exists(), "must preserve just-published snapshot");
}

#[test]
fn core13_clean_exit_retains_ordinary_untitled_and_second_subtitle_names() {
    let dir = Fixture::new();
    let main_decoy = dir.add("untitled.AUTOSAVE.notes.ass");
    let second_decoy = dir.add("untitled.second.AUTOSAVE.notes.ass");
    let main = dir.add("untitled.AUTOSAVE.1700000000000-00000001.ass");
    let second = dir.add("untitled.second.AUTOSAVE.1700000000000-00000001.ass");
    let removed = cleanup_untitled_autosaves(dir.path()).expect("clean exit");
    assert_eq!(fs::read(main_decoy).expect("ordinary Main exists"), PAYLOAD);
    assert_eq!(
        fs::read(second_decoy).expect("ordinary Second exists"),
        PAYLOAD,
    );
    assert_eq!(removed, 2);
    assert!(!main.exists() && !second.exists());
}

#[test]
fn core13_explicit_discard_revalidates_identity_and_preserves_decoys() {
    let dir = Fixture::new();
    for name in [
        "owner.AUTOSAVE.notes.ass",
        "owner.AUTOSAVE.ass",
        "owner-notes.ass",
    ] {
        let path = dir.add(name);
        let candidate = RecoveryCandidate {
            modified: fs::metadata(&path)
                .expect("metadata")
                .modified()
                .expect("mtime"),
            path,
        };
        assert_eq!(
            discard_snapshot(&candidate, None).expect("protect decoy"),
            DiscardOutcome::Protected,
            "{name}",
        );
        assert_eq!(
            fs::read(candidate.path).expect("ordinary ASS exists"),
            PAYLOAD
        );
    }
    let path = dir.add("owner.AUTOSAVE.1700000000000-00000001.ass");
    let candidate = RecoveryCandidate {
        modified: fs::metadata(&path)
            .expect("metadata")
            .modified()
            .expect("mtime"),
        path,
    };
    assert_eq!(
        discard_snapshot(&candidate, None).expect("discard orphan snapshot"),
        DiscardOutcome::Removed,
    );
    assert!(!candidate.path.exists());
}

#[test]
fn core13_keeps_real_second_pid_and_legacy_control_names() {
    let current = autosave::crash_recovery_filename(
        None,
        "sample book.episode",
        true,
        345_678,
        21,
        1_700_000_013_000,
    );
    assert!(is_autosave_or_crash_recovery_filename(&current));
    assert!(autosave::is_second_sub_autosave_filename(&current));
    let (_, base, pid, ts) = autosave::parse_crash_recovery_parts(&current).expect("real emitter");
    assert_eq!(base, "sample book.episode.second");
    assert_eq!(pid, Some(345_678));
    assert_eq!(ts, Some(1_700_000_013));
    let zero_clock =
        autosave::crash_recovery_filename(None, "sample book.episode", true, 345_678, 21, 0);
    assert!(is_autosave_or_crash_recovery_filename(&zero_clock));
    assert!(autosave::is_second_sub_autosave_filename(&zero_clock));
    let (_, base, pid, ts) =
        autosave::parse_crash_recovery_parts(&zero_clock).expect("real panic clock fallback");
    assert_eq!(base, "sample book.episode.second");
    assert_eq!(pid, Some(345_678));
    assert_eq!(ts, None, "prefer file mtime for the unknown clock sentinel");
    let (_, legacy_base, legacy_pid, legacy_ts) =
        autosave::parse_crash_recovery_parts("legacy-panic-0-CRASH-RECOVERY.ass")
            .expect("older panic clock fallback");
    assert_eq!(
        (legacy_base, legacy_pid, legacy_ts),
        ("legacy-panic", None, None)
    );
    let windows_case = current.replace(".p345678-", ".P345678-");
    assert_eq!(
        autosave::parse_crash_recovery_parts(&windows_case).and_then(|parts| parts.2),
        Some(345_678),
        "case-only rename preserves the PID guard",
    );
    assert!(is_autosave_or_crash_recovery_filename(
        "normal.p.AUTOSAVE.1700000000000-00000001.ass",
    ));
    assert!(is_autosave_or_crash_recovery_filename(
        "source.2026-01-01-01-02-03.AUTOSAVE.ASS",
    ));
    let (_, _, _, old_clock) =
        autosave::parse_autosave_or_recovery_parts("source.1969-12-31-23-59-59.AUTOSAVE.ass")
            .expect("valid legacy date remains recoverable");
    assert_eq!(old_clock, None);
    assert!(!autosave::is_second_sub_autosave_filename(
        "source.second.notes.AUTOSAVE.1700000000000-00000001.ass",
    ));
}
