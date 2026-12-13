//! W21: tests must never read or write the owner's real user profile.
//!
//! Before W21 every test that built an `EditorApp` resolved its autosave / backup / session-guard
//! / styles-catalog folders under the real `%APPDATA%\hlouis-sub-edit` (thousands of
//! `*.session.guard` files piled up there), and the index / scene caches, automation folder and
//! Aegisub-config detection read the real `%APPDATA%` / `%LOCALAPPDATA%`. Test builds now map
//! those folders to a per-process temp profile (`user-dirs` `test-isolation`, enabled only from
//! `[dev-dependencies]`); the release app keeps using the real profile.

use std::path::{Path, PathBuf};

use app_core::EditorApp;
use ass_core::ScriptFile;

/// Real profile locations a test must never resolve into.
fn forbidden_roots() -> Vec<PathBuf> {
    let var = |name: &str| {
        std::env::var_os(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let mut roots = Vec::new();
    if let Some(appdata) = var("APPDATA") {
        roots.push(appdata);
    }
    // `%TEMP%` usually lives under `%LOCALAPPDATA%`, so only the app's own folder is forbidden.
    if let Some(local) = var("LOCALAPPDATA") {
        roots.push(local.join("hlouis-sub-edit"));
    }
    if let Some(profile) = var("USERPROFILE") {
        roots.push(profile.join("Desktop"));
        roots.push(profile.join("Pictures"));
    }
    roots
}

fn assert_isolated(what: &str, dir: &Path) {
    assert!(
        dir.starts_with(std::env::temp_dir()),
        "{what} must live in a temp test profile, got {}",
        dir.display()
    );
    for root in forbidden_roots() {
        assert!(
            !dir.starts_with(&root),
            "{what} resolves into the real profile {}: {}",
            root.display(),
            dir.display()
        );
    }
}

#[test]
fn w21_editor_app_and_caches_never_resolve_into_the_real_user_profile() {
    let app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    assert_isolated("autosave dir", &app.autosave_cfg.autosave_dir);
    assert_isolated("backup dir", &app.autosave_cfg.backup_dir);
    if let Some(catalog) = app.shell.style_manager.storage_dir.as_deref() {
        assert_isolated("styles catalog dir", catalog);
    }
    let scene = app_core::scene_detection::default_scene_cache_dir().expect("scene cache dir");
    assert_isolated("scene cache dir", &scene);
    let automation = automation4::default_user_automation_dir().expect("automation dir");
    assert_isolated("user automation dir", &automation);
    // The owner's real Aegisub config must not be picked up by first-run import in tests.
    if let Some(aegisub) = aegisub_config::detect_aegisub_config_dir() {
        assert_isolated("detected Aegisub config dir", &aegisub);
    }
}

#[test]
fn w21_saving_writes_session_guards_only_into_the_temp_profile() {
    let docs = tempfile::tempdir().expect("tempdir");
    let path = docs.path().join("w21_guard.ass");
    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    app.save_as(&path).expect("save_as");
    let autosave_dir = app.autosave_cfg.autosave_dir.clone();
    assert_isolated("autosave dir after save", &autosave_dir);
    let guards: Vec<PathBuf> = std::fs::read_dir(&autosave_dir)
        .expect("autosave dir exists after save")
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.to_string_lossy().ends_with(".session.guard"))
        .collect();
    assert!(
        !guards.is_empty(),
        "saving must write its session guard into {}",
        autosave_dir.display()
    );
}
