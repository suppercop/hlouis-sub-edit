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

/// Per-process root of the isolated profile:
/// `%TEMP%\hlouis-sub-edit-test-profile\<pid>-<start nanos>`. Unique per test process (a reused
/// pid gets a new start time), shared by every crate in that process, created lazily by callers.
#[must_use]
pub fn test_root() -> PathBuf {
    static ROOT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    ROOT.get_or_init(|| {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        std::env::temp_dir()
            .join("hlouis-sub-edit-test-profile")
            .join(format!("{}-{nanos}", std::process::id()))
    })
    .clone()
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
}
