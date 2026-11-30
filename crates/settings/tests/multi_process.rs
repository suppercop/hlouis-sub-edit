use settings::{AppSettings, ThemeMode, merge_settings_file};
use std::fs;
use std::io::Read as _;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

#[test]
fn settings_writer_process() {
    let Some(root) = std::env::var_os("HLOUIS_SETTINGS_TEST") else {
        return;
    };
    let root = PathBuf::from(root);
    let role = std::env::var("HLOUIS_SETTINGS_ROLE").unwrap();
    let path = root.join("settings.json");
    let mut baseline = AppSettings::load_json(&fs::read_to_string(&path).unwrap()).unwrap();
    let mut next = baseline.clone();
    fs::write(root.join(&role), b"ready").unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !root.join("go").exists() {
        assert!(Instant::now() < deadline, "writers did not start");
        std::thread::sleep(Duration::from_millis(5));
    }
    for value in 100..120 {
        if role == "appearance" {
            next.appearance.theme_mode = ThemeMode::Dark;
        } else {
            next.general.undo_levels = value;
        }
        merge_settings_file(&path, &baseline, &next).unwrap();
        baseline.clone_from(&next);
    }
}

#[test]
fn simultaneous_saves_merge_and_readers_see_complete_json() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("settings.json");
    let initial = AppSettings::load_json(r#"{"future":{"retain":true}}"#).unwrap();
    merge_settings_file(&path, &initial, &initial).unwrap();
    // Keep the old file open across both atomic replacements. A Windows reader
    // can finish reading that file while new opens resolve to the new version.
    let mut old_file = fs::File::open(&path).unwrap();
    let mut children = ["appearance", "undo"].map(|role| {
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "settings_writer_process"])
            .env("HLOUIS_SETTINGS_TEST", root.path())
            .env("HLOUIS_SETTINGS_ROLE", role)
            .spawn()
            .unwrap()
    });
    let deadline = Instant::now() + Duration::from_secs(15);
    while !root.path().join("appearance").exists() || !root.path().join("undo").exists() {
        assert!(
            Instant::now() < deadline,
            "writers failed to load the baseline"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    fs::write(root.path().join("go"), b"start").unwrap();
    loop {
        let observed = AppSettings::load_json(&fs::read_to_string(&path).unwrap()).unwrap();
        assert!(observed.save_json().unwrap().contains("\"retain\": true"));
        let statuses = children.each_mut().map(|child| child.try_wait().unwrap());
        if let [Some(left), Some(right)] = statuses {
            assert!(left.success() && right.success(), "{statuses:?}");
            break;
        }
        assert!(Instant::now() < deadline, "writers failed to finish");
    }
    let merged = AppSettings::load_json(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(merged.appearance.theme_mode, ThemeMode::Dark);
    assert_eq!(merged.general.undo_levels, 119);
    let mut old = String::new();
    old_file.read_to_string(&mut old).unwrap();
    assert_eq!(AppSettings::load_json(&old).unwrap(), initial);
}

#[test]
fn malformed_settings_report_error_without_overwriting_the_file() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("settings.json");
    fs::write(&path, b"{").unwrap();
    let settings = AppSettings::default();
    assert!(matches!(
        merge_settings_file(&path, &settings, &settings),
        Err(settings::SettingsError::Json(_))
    ));
    assert_eq!(fs::read(&path).unwrap(), b"{");
}
