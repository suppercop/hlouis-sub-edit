//! The first `test_root()` call of a test process prunes stale per-process test roots left in
//! `%TEMP%\hlouis-sub-edit-test-profile` by earlier test processes, so they do not pile up.
//! One test per binary: it must run before anything else initialises the per-process root.

use std::time::{Duration, SystemTime};

#[test]
fn w21_first_test_root_init_prunes_stale_sibling_roots() {
    let parent = std::env::temp_dir().join(user_dirs::TEST_PROFILE_PARENT);
    // `0-<pid>` is a valid test-root name no real process uses (pid 0 never runs tests).
    let stale = parent.join(format!("0-{}", std::process::id()));
    std::fs::create_dir_all(stale.join("Roaming")).expect("mkdir stale");
    std::fs::write(stale.join("Roaming").join("x.session.guard"), b"x").expect("write");
    user_dirs::set_dir_modified(&stale, SystemTime::now() - Duration::from_hours(48))
        .expect("set mtime");

    let root = user_dirs::test_root();

    assert!(root.starts_with(&parent));
    assert!(
        !stale.exists(),
        "a stale sibling test root must be pruned on first init"
    );
}
