//! Workspace hygiene, public-repo safety, i18n parity, and hotkey coverage checks (`I-20`, `D-13`).

use app_core::EditorApp;
use ass_core::ScriptFile;
use i18n_catalog::{Catalog, Locale};
use std::fs;
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf()
}

fn collect_files(dir: &Path, exts: &[&str], out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.file_name().and_then(|s| s.to_str()) == Some("target") {
            continue;
        }
        if p.is_dir() {
            collect_files(&p, exts, out);
        } else if p
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| exts.iter().any(|x| x.eq_ignore_ascii_case(e)))
        {
            out.push(p);
        }
    }
}

#[test]
fn public_repo_contains_no_private_paths_or_stale_luajit_claims_in_ui_locales() {
    let root = repo_root();
    let en = Catalog::for_locale(Locale::En);
    let vi = Catalog::for_locale(Locale::Vi);
    assert_eq!(en.len(), vi.len());

    let kara_en = en.get("dlg-help-kara-overview").expect("en overview");
    let kara_vi = vi.get("dlg-help-kara-overview").expect("vi overview");
    assert!(
        kara_en.contains("Lua 5.1") && !kara_en.contains("LuaJIT"),
        "EN kara overview should say Lua 5.1: {kara_en}"
    );
    assert!(
        kara_vi.contains("Lua 5.1") && !kara_vi.contains("LuaJIT"),
        "VI kara overview should say Lua 5.1: {kara_vi}"
    );

    // Ensure no real local Windows user-profile paths (C:\Users\<actual_user>, etc.) leaked into
    // public source, docs, scripts, fuzz, or locales.
    assert_no_real_user_profile_paths(&root);

    assert!(root.join("fuzz/Cargo.toml").exists());
    assert!(root.join(".github/workflows/fuzz.yml").exists());
    assert!(root.join("docs/PLAN.md").exists());
    assert!(root.join("docs/STATUS.md").exists());
    assert!(root.join("docs/HANDOFF.md").exists());
}

fn is_synthetic_user_segment(segment: &str) -> bool {
    matches!(
        segment.to_ascii_lowercase().as_str(),
        "aegisub"
            | "test"
            | "alice"
            | "bob"
            | "carol"
            | "dave"
            | "eve"
            | "john doe"
            | "secretperson"
            | "<name>"
    )
}

fn extract_users_segment(rest: &str) -> &str {
    let trimmed = rest.trim_start_matches(['\\', '/']);
    let mut end = trimmed.len();
    for (idx, ch) in trimmed.char_indices() {
        if matches!(ch, '\\' | '/' | '"' | '\'' | '`' | '\r' | '\n') {
            end = idx;
            break;
        }
    }
    &trimmed[..end]
}

fn find_unallowed_user_path(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    for pat in [":\\users\\", ":\\\\users\\\\", ":/users/"] {
        let mut start = 0usize;
        while let Some(rel) = lower[start..].find(pat) {
            let abs = start + rel;
            let after = &text[abs + pat.len()..];
            let seg = extract_users_segment(after);
            if !seg.is_empty() && !is_synthetic_user_segment(seg) {
                return Some(seg.to_owned());
            }
            start = abs + pat.len();
        }
    }
    None
}

fn assert_no_real_user_profile_paths(root: &Path) {
    let mut files = Vec::new();
    for dir in ["crates", "docs", "scripts", "fuzz"] {
        collect_files(
            &root.join(dir),
            &["rs", "md", "ftl", "ps1", "toml"],
            &mut files,
        );
    }
    files.push(root.join("README.md"));
    for path in files {
        if path.file_name().and_then(|s| s.to_str()) == Some("repo_hygiene_w11.rs") {
            continue;
        }
        let text = fs::read_to_string(&path).expect("read file");
        if let Some(bad_user) = find_unallowed_user_path(&text) {
            panic!(
                "personal user path segment `{bad_user}` leaked in {}",
                path.display()
            );
        }
    }
}

#[test]
fn all_default_hotkeys_resolve_to_known_commands_and_run_cleanly() {
    let app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    let json = app.shell.commands.export_aegisub_hotkeys_json();
    assert!(
        json.contains("subtitle/save"),
        "expected exported hotkeys JSON to contain subtitle/save"
    );
    let mut fresh_reg = commands::CommandRegistry::new_default();
    let count = fresh_reg
        .replace_from_aegisub_hotkey_json(&json)
        .expect("round-trip exported hotkeys JSON");
    assert!(count >= 40, "expected >=40 default hotkeys, got {count}");

    // Verify all documented/menu command IDs used by W11 run without error or panic on a fresh app.
    let smoke_cmds = [
        "edit/style/bold",
        "edit/style/italic",
        "edit/style/underline",
        "edit/style/strikeout",
        "time/length/decrease",
        "time/length/increase",
        "time/length/decrease/shift",
        "time/length/increase/shift",
        "tool/style_manager",
        "tool/kanji_timer",
        "app/options",
        "app/log",
        "audio/prev",
    ];
    for cmd_id in smoke_cmds {
        let mut fresh = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        fresh.sync_ui_from_doc();
        fresh.select_line(0);
        fresh
            .execute_command(cmd_id)
            .unwrap_or_else(|e| panic!("command `{cmd_id}` failed cleanly: {e}"));
    }
}
