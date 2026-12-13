//! W20 `[UPGRADE]` regression tests: recovery snapshots obey the APPLIED autosave settings while
//! Preferences holds an unapplied draft.
//!
//! Bug (W19 Preferences QA item 1): with config 300 s / keep 10 and old snapshots on disk, typing
//! keep = 1 and interval = 5 s in Preferences (without Apply) and waiting 6 s wrote a new snapshot
//! and pruned every old one. Cancel restored 300/10 but the files were gone. "Autosave on every
//! edit" also took effect from the draft. Only fresh temp dirs are used here.

#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use app_core::EditorApp;
use egui::Vec2;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable as _;
use playback::Clock;
use second_sub::SecondSubMode;
use settings::AppSettings;
use tempfile::TempDir;
use ui_dialogs::ActiveDialog;

const SEC: u64 = 1_000_000_000;
const APPLIED_INTERVAL_S: u64 = 300;
const APPLIED_KEEP: usize = 10;
const APPLIED_MAX_AGE: u32 = 30;
const OLD_SNAPSHOTS: usize = 5;

struct ZeroClock;
impl Clock for ZeroClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

const MAIN_ASS: &str = "[Script Info]\nScriptType: v4.00+\nPlayResX: 640\nPlayResY: 360\n\n\
[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,synthetic main\n";

const SECOND_ASS: &str = "[Script Info]\nScriptType: v4.00+\nPlayResX: 640\nPlayResY: 360\n\n\
[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
Style: Default,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,8,10,10,10,1\n\n\
[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,synthetic second\n";

struct Fixture {
    _tmp: TempDir,
    autosave_dir: PathBuf,
    draft_autosave_dir: PathBuf,
    settings_path: PathBuf,
    app: Rc<RefCell<EditorApp>>,
    /// Simulated monotonic clock (ns) handed to `poll_autosave`.
    now: u64,
    edit_seq: u32,
}

fn applied_settings(autosave_dir: &Path) -> AppSettings {
    let mut s = AppSettings::default();
    s.paths.autosave_dir = autosave_dir.to_string_lossy().into_owned();
    s.paths.autobackup_dir = autosave_dir.join("bak").to_string_lossy().into_owned();
    s.autosave.enabled = true;
    s.autosave.on_every_change = false;
    s.autosave.interval_seconds = APPLIED_INTERVAL_S;
    s.autosave.keep_count = APPLIED_KEEP;
    s.autosave.max_age_days = APPLIED_MAX_AGE;
    s
}

fn fixture(with_second: bool) -> Fixture {
    let tmp = TempDir::new().expect("tempdir");
    let autosave_dir = tmp.path().join("autosave");
    let draft_autosave_dir = tmp.path().join("draft-autosave");
    fs::create_dir_all(&autosave_dir).expect("mkdir autosave");
    let settings_path = tmp.path().join("settings.json");
    fs::write(
        &settings_path,
        applied_settings(&autosave_dir).save_json().expect("json"),
    )
    .expect("write settings");
    let main_path = tmp.path().join("main.ass");
    fs::write(&main_path, MAIN_ASS).expect("write main");

    let mut app = EditorApp::new_without_demo_media(ass_core::ScriptFile::new_default());
    app.load_settings(&settings_path).expect("load settings");
    assert_eq!(app.autosave_cfg.autosave_dir, autosave_dir);
    app.open_file(&main_path).expect("open main");
    if with_second {
        let sec_path = tmp.path().join("second.ass");
        fs::write(&sec_path, SECOND_ASS).expect("write second");
        app.open_second_subtitle(&sec_path).expect("open second");
        app.set_second_subtitle_mode(SecondSubMode::Editable);
    }
    Fixture {
        _tmp: tmp,
        autosave_dir,
        draft_autosave_dir,
        settings_path,
        app: Rc::new(RefCell::new(app)),
        now: 0,
        edit_seq: 0,
    }
}

fn snapshot_names(dir: &Path) -> Vec<String> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut v: Vec<String> = rd
        .map(|e| {
            e.expect("dir entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .filter(|n| n.contains(".AUTOSAVE."))
        .collect();
    v.sort();
    v
}

fn counts(dir: &Path) -> (usize, usize) {
    let names = snapshot_names(dir);
    let second = names
        .iter()
        .filter(|n| autosave::is_second_sub_autosave_filename(n))
        .count();
    (names.len() - second, second)
}

impl Fixture {
    fn app(&self) -> std::cell::RefMut<'_, EditorApp> {
        self.app.borrow_mut()
    }

    fn edit(&mut self) {
        self.edit_seq += 1;
        let text = format!("synthetic edit {}", self.edit_seq);
        let mut app = self.app();
        app.shell
            .doc
            .amend_text(0, "test", &text)
            .expect("amend main");
        if let Some(sec) = app.second_sub.as_mut() {
            sec.doc
                .amend_text(0, "test", &format!("second {text}"))
                .expect("amend second");
        }
    }

    /// One host frame of the autosave loop: `crates/app/src/main.rs` re-syncs the timer from the
    /// settings every frame, then polls. Waits for the worker so pruning has happened.
    fn tick(&mut self, advance_s: u64) {
        self.now += advance_s * SEC;
        let now = self.now;
        let mut app = self.app();
        app.shell.sync_autosave_interval_from_settings();
        app.poll_autosave(now).expect("poll autosave");
        app.flush_autosave().expect("flush autosave");
        drop(app);
        // Distinct wall-clock millisecond stamps in snapshot names.
        std::thread::sleep(std::time::Duration::from_millis(25));
    }

    fn seed_old_snapshots(&mut self) {
        for _ in 0..OLD_SNAPSHOTS {
            self.edit();
            self.tick(APPLIED_INTERVAL_S + 1);
        }
        let expect_second = usize::from(self.app().second_sub.is_some()) * OLD_SNAPSHOTS;
        assert_eq!(counts(&self.autosave_dir), (OLD_SNAPSHOTS, expect_second));
    }

    fn open_prefs(&self) {
        let mut app = self.app();
        app.shell.execute_command("app/options");
        assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::Preferences));
    }

    /// Types the W19 QA draft into Preferences (same fields the widgets write), without Apply.
    fn type_draft(&self) {
        let dir = self.draft_autosave_dir.to_string_lossy().into_owned();
        let mut app = self.app();
        let s = &mut app.shell.settings;
        s.autosave.keep_count = 1;
        s.autosave.interval_seconds = 5;
        s.autosave.max_age_days = 1;
        s.paths.autosave_dir = dir;
    }

    fn assert_applied_settings_restored(&self) {
        let app = self.app();
        let a = &app.shell.settings.autosave;
        assert_eq!(a.interval_seconds, APPLIED_INTERVAL_S);
        assert_eq!(a.keep_count, APPLIED_KEEP);
        assert_eq!(a.max_age_days, APPLIED_MAX_AGE);
        assert!(!a.on_every_change);
        assert_eq!(app.shell.autosave_interval_ns, APPLIED_INTERVAL_S * SEC);
    }

    fn harness(&self) -> Harness<'static> {
        let ui_app = Rc::clone(&self.app);
        let mut h = Harness::builder()
            .with_size(Vec2::new(1450.0, 970.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                ui_app.borrow_mut().show(ui, &ZeroClock);
            });
        h.run_steps(2);
        h
    }
}

/// Core W19 repro on both subtitles: an unapplied keep/interval/max-age/path draft never writes or
/// prunes; the applied 300 s interval still autosaves (protection stays on) with keep 10.
#[test]
fn w20_unapplied_prefs_draft_never_prunes_or_writes_recovery_snapshots() {
    let mut f = fixture(true);
    f.seed_old_snapshots();
    let before = snapshot_names(&f.autosave_dir);

    f.open_prefs();
    f.edit();
    f.type_draft();
    f.tick(6);
    assert_eq!(
        snapshot_names(&f.autosave_dir),
        before,
        "6 s after an unapplied 5 s / keep 1 draft, recovery files must be untouched"
    );
    assert_eq!(snapshot_names(&f.draft_autosave_dir), Vec::<String>::new());
    assert_eq!(f.app().shell.autosave_interval_ns, APPLIED_INTERVAL_S * SEC);

    // Draft "autosave on every edit" must not take effect early either.
    f.app().shell.settings.autosave.on_every_change = true;
    f.edit();
    f.tick(1);
    assert_eq!(snapshot_names(&f.autosave_dir), before);
    let now = f.now;
    assert_eq!(
        f.app()
            .next_autosave_repaint_delay(now)
            .map(|d| d.as_secs()),
        Some(APPLIED_INTERVAL_S - 7),
        "idle wake-up follows the applied interval, not the draft"
    );

    // Autosave keeps protecting the user with the APPLIED settings while Preferences is open.
    f.tick(APPLIED_INTERVAL_S);
    assert_eq!(
        counts(&f.autosave_dir),
        (OLD_SNAPSHOTS + 1, OLD_SNAPSHOTS + 1)
    );
    assert_eq!(snapshot_names(&f.draft_autosave_dir), Vec::<String>::new());
    {
        let app = f.app();
        assert_eq!(app.autosave_cfg.max_keep, APPLIED_KEEP);
        assert_eq!(app.autosave_cfg.max_age_days, APPLIED_MAX_AGE);
        assert_eq!(app.autosave_cfg.autosave_dir, f.autosave_dir);
    }
    f.app().shutdown_autosave_worker();
}

/// Cancel, Esc and the window X all discard the draft; nothing was lost and the applied timing
/// stays in force afterwards.
#[test]
fn w20_cancel_esc_and_x_discard_draft_without_losing_snapshots() {
    let mut f = fixture(true);
    f.seed_old_snapshots();
    let before = snapshot_names(&f.autosave_dir);
    let mut h = f.harness();

    for close in ["Cancel", "Escape", "Close window"] {
        f.open_prefs();
        h.run_steps(2);
        f.edit();
        f.type_draft();
        f.app().shell.settings.autosave.on_every_change = true;
        f.tick(6);
        assert_eq!(
            snapshot_names(&f.autosave_dir),
            before,
            "{close}: draft wrote"
        );
        if close == "Escape" {
            h.key_press(egui::Key::Escape);
        } else {
            h.get_by_label(close).click();
        }
        h.run_steps(2);
        assert_eq!(
            f.app().shell.dialogs.open,
            None,
            "{close} closes Preferences"
        );
        f.assert_applied_settings_restored();
        f.tick(6);
        assert_eq!(
            snapshot_names(&f.autosave_dir),
            before,
            "{close}: lost files"
        );
    }
    f.app().shutdown_autosave_worker();
}

/// After Apply the new keep / interval take effect for the next snapshot (both subtitles).
#[test]
fn w20_apply_then_edit_uses_new_autosave_settings() {
    let mut f = fixture(true);
    f.seed_old_snapshots();
    let mut h = f.harness();
    f.open_prefs();
    h.run_steps(2);
    {
        let mut app = f.app();
        app.shell.settings.autosave.keep_count = 1;
        app.shell.settings.autosave.interval_seconds = 5;
    }
    h.get_by_label("Apply").click();
    h.run_steps(3);
    {
        let app = f.app();
        assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::Preferences));
        assert_eq!(app.shell.autosave_interval_ns, 5 * SEC);
    }
    f.edit();
    f.tick(6);
    assert_eq!(f.app().autosave_cfg.max_keep, 1);
    assert_eq!(counts(&f.autosave_dir), (1, 1), "applied keep 1 prunes");
    f.app().shutdown_autosave_worker();
}

/// Closing the app with an unapplied draft never persists it: on restart the applied
/// 300 s / keep 10 config is loaded and all snapshots are still there.
#[test]
fn w20_restart_after_unapplied_draft_keeps_applied_config_and_files() {
    let mut f = fixture(false);
    f.seed_old_snapshots();
    let before = snapshot_names(&f.autosave_dir);
    f.open_prefs();
    f.type_draft();
    f.app().shell.settings.autosave.on_every_change = true;
    f.app().flush_ui_state_save();
    f.app().shutdown_autosave_worker();

    let raw = fs::read_to_string(&f.settings_path).expect("read settings");
    let saved = AppSettings::load_json(&raw).expect("parse settings");
    assert_eq!(saved.autosave.keep_count, APPLIED_KEEP);
    assert_eq!(saved.autosave.interval_seconds, APPLIED_INTERVAL_S);
    assert_eq!(saved.autosave.max_age_days, APPLIED_MAX_AGE);
    assert!(!saved.autosave.on_every_change);
    assert_eq!(
        Path::new(&saved.paths.autosave_dir),
        f.autosave_dir.as_path()
    );

    let mut restarted = EditorApp::new_without_demo_media(ass_core::ScriptFile::new_default());
    restarted.load_settings(&f.settings_path).expect("reload");
    assert_eq!(restarted.autosave_cfg.max_keep, APPLIED_KEEP);
    assert_eq!(snapshot_names(&f.autosave_dir), before);
}
