//! The user-profile folders (`%APPDATA%`, `%LOCALAPPDATA%`, `%USERPROFILE%`, ...) where the app
//! keeps per-user data: settings, autosave / backup / recovery files, session guards, the styles
//! catalog, automation scripts, and the video / audio / scene index caches.
//!
//! Every crate that stores or reads per-user data resolves those folders through [`var_dir`]
//! instead of `std::env::var_os`, with the same fallback chain as before.
//!
//! **Test isolation.** With the `test-isolation` feature (enabled only from `[dev-dependencies]`,
//! so it is on for `cargo test` / `cargo clippy --all-targets` and off for `cargo build` and the
//! release app), each folder maps to a fresh per-process temp root instead. Tests then never read
//! the owner's real profile (Aegisub config, automation scripts, old autosaves) and never write
//! session guards, autosaves or settings into it.

#![forbid(unsafe_code)]

use std::path::PathBuf;

/// `true` when this build maps the profile folders to a per-process temp root (tests only).
pub const TEST_ISOLATION: bool = cfg!(any(test, feature = "test-isolation"));

/// The folder named by the environment variable `name` (`"APPDATA"`, `"LOCALAPPDATA"`,
/// `"USERPROFILE"`, `"HOME"`, `"XDG_CONFIG_HOME"`), exactly like
/// `std::env::var_os(name).map(PathBuf::from)`.
///
/// In test-isolation builds the real variable is ignored and the result is a sub-folder of the
/// per-process [`test_root`] (`Roaming`, `Local`, `UserProfile`, `Config`); it is not created.
#[must_use]
pub fn var_dir(name: &str) -> Option<PathBuf> {
    if TEST_ISOLATION {
        return Some(test_root().join(isolated_name(name)));
    }
    std::env::var_os(name).map(PathBuf::from)
}

/// Sub-folder of the test root standing in for the profile folder named by `name`.
fn isolated_name(name: &str) -> &str {
    match name {
        "APPDATA" => "Roaming",
        "LOCALAPPDATA" => "Local",
        "USERPROFILE" | "HOME" => "UserProfile",
        "XDG_CONFIG_HOME" => "Config",
        other => other,
    }
}

/// Name of the folder under `%TEMP%` that holds every per-process test root.
pub const TEST_PROFILE_PARENT: &str = "hlouis-sub-edit-test-profile";

/// Test roots last modified longer ago than this belong to no live test process and are pruned
/// when the next test process starts.
pub const STALE_TEST_ROOT_AGE: std::time::Duration = std::time::Duration::from_hours(24);

/// Per-process root of the isolated profile:
/// `%TEMP%\hlouis-sub-edit-test-profile\<pid>-<start nanos>`. Unique per test process (a reused
/// pid gets a new start time), shared by every crate in that process, created lazily by callers.
///
/// In test-isolation builds the first call also prunes stale sibling roots left by earlier test
/// processes (see [`prune_stale_test_roots`]), so they do not pile up in `%TEMP%`.
#[must_use]
pub fn test_root() -> PathBuf {
    static ROOT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    ROOT.get_or_init(|| {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let parent = std::env::temp_dir().join(TEST_PROFILE_PARENT);
        let root = parent.join(format!("{}-{nanos}", std::process::id()));
        #[cfg(any(test, feature = "test-isolation"))]
        prune_stale_test_roots(&parent, &root, STALE_TEST_ROOT_AGE);
        root
    })
    .clone()
}

/// Best-effort removal of the per-process test roots directly inside `parent` that were last
/// modified more than `max_age` ago, so no live test process can still own them.
///
/// Only real directories named like a test root (`<digits>-<digits>`) are removed; `keep` (the
/// current process's root), fresh roots of parallel test processes, other names, plain files and
/// symlinks / junctions are left alone, and nothing outside `parent` is followed or touched
/// (`std::fs::remove_dir_all` does not follow links). Every error is ignored. Compiled only in
/// test-isolation builds, never in the release app.
#[cfg(any(test, feature = "test-isolation"))]
pub fn prune_stale_test_roots(
    parent: &std::path::Path,
    keep: &std::path::Path,
    max_age: std::time::Duration,
) {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        if path == keep || !is_test_root_name(&entry.file_name()) {
            continue;
        }
        // `DirEntry::metadata` does not follow links: a symlink / junction is never a real dir.
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let stale = meta
            .modified()
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .is_some_and(|age| age > max_age);
        if stale {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

/// `true` for `<pid>-<start nanos>` folder names, the only names [`test_root`] creates.
#[cfg(any(test, feature = "test-isolation"))]
fn is_test_root_name(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .and_then(|n| n.split_once('-'))
        .is_some_and(|(pid, nanos)| {
            !pid.is_empty()
                && !nanos.is_empty()
                && pid.bytes().all(|b| b.is_ascii_digit())
                && nanos.bytes().all(|b| b.is_ascii_digit())
        })
}

/// Sets a directory's last-modified time (test helper for the stale-root pruning tests).
#[doc(hidden)]
#[cfg(any(test, feature = "test-isolation"))]
pub fn set_dir_modified(dir: &std::path::Path, time: std::time::SystemTime) -> std::io::Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_WRITE_ATTRIBUTES; FILE_FLAG_BACKUP_SEMANTICS is required to open a directory.
        opts.access_mode(0x100).custom_flags(0x0200_0000);
    }
    #[cfg(not(windows))]
    {
        opts.read(true);
    }
    opts.open(dir)?.set_modified(time)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_builds_map_every_profile_folder_under_one_temp_root() {
        let root = test_root();
        assert!(root.starts_with(std::env::temp_dir()));
        assert_eq!(test_root(), root, "one root per process");
        for (var, sub) in [
            ("APPDATA", "Roaming"),
            ("LOCALAPPDATA", "Local"),
            ("USERPROFILE", "UserProfile"),
            ("HOME", "UserProfile"),
            ("XDG_CONFIG_HOME", "Config"),
        ] {
            assert_eq!(var_dir(var), Some(root.join(sub)), "{var}");
            if let Some(real) = std::env::var_os(var).filter(|v| !v.is_empty()) {
                assert_ne!(
                    var_dir(var),
                    Some(PathBuf::from(real)),
                    "{var} must not leak"
                );
            }
        }
    }

    #[test]
    fn w21_prune_removes_only_stale_test_roots_and_keeps_live_ones() {
        use std::time::{Duration, SystemTime};
        let parent = std::env::temp_dir().join(format!(
            "hlouis-user-dirs-prune-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let old = SystemTime::now() - Duration::from_hours(48);
        let mk = |name: &str, mtime: Option<SystemTime>| {
            let dir = parent.join(name);
            std::fs::create_dir_all(dir.join("Roaming").join("hlouis-sub-edit")).expect("mkdir");
            std::fs::write(
                dir.join("Roaming").join("hlouis-sub-edit").join("a.guard"),
                b"x",
            )
            .expect("write");
            if let Some(t) = mtime {
                set_dir_modified(&dir, t).expect("set mtime");
            }
            dir
        };
        let stale = mk("11-22", Some(old));
        let fresh = mk("33-44", None);
        let current = mk("55-66", Some(old));
        let other_name = mk("keep-me", Some(old));
        let stray_file = parent.join("77-88");
        std::fs::write(&stray_file, b"not a dir").expect("write file");

        prune_stale_test_roots(&parent, &current, STALE_TEST_ROOT_AGE);

        assert!(!stale.exists(), "stale test root must be pruned");
        assert!(
            fresh.exists(),
            "fresh root of a parallel test process must stay"
        );
        assert!(current.exists(), "the current process's root must stay");
        assert!(
            other_name.exists(),
            "folders not named like a test root must stay"
        );
        assert!(stray_file.exists(), "plain files must stay");
        let _ = std::fs::remove_dir_all(&parent);
    }
}
