//! W20 `[UPGRADE]` regression tests for closing the app while Preferences is open and for
//! persisting applied Preferences promptly.
//!
//! Bug 1 (W20 GUI QA A4): `WM_CLOSE` / the main title-bar X were silently ignored while Preferences
//! was open. Closing now treats the open Preferences draft like Cancel and continues the normal
//! close flow (unsaved-changes prompt included); other modal dialogs keep the app open but say so.
//!
//! Bug 2 (W20 GUI QA note 2): the settings JSON was written only after Preferences closed (Apply
//! with the dialog open never wrote it; OK wrote it ~1 s late), so a crash after Apply lost the
//! applied values. Aegisub 3.5.1 flushes its config on Apply/OK. Apply and OK now persist the
//! applied settings at once (atomic background write); a draft is never persisted.
//!
//! Only synthetic files in fresh temp dirs are used.

#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use app_core::EditorApp;
use egui::Vec2;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable as _;
use playback::Clock;
use settings::AppSettings;
use tempfile::TempDir;
use ui_dialogs::ActiveDialog;

const APPLIED_KEEP: usize = 10;
const APPLIED_INTERVAL_S: u64 = 300;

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

struct Fixture {
    _tmp: TempDir,
    settings_path: PathBuf,
    main_path: PathBuf,
    app: Rc<RefCell<EditorApp>>,
}

fn applied_settings(dir: &Path) -> AppSettings {
    let mut s = AppSettings::default();
    s.paths.autosave_dir = dir.join("autosave").to_string_lossy().into_owned();
    s.paths.autobackup_dir = dir.join("bak").to_string_lossy().into_owned();
    s.autosave.enabled = true;
    s.autosave.interval_seconds = APPLIED_INTERVAL_S;
    s.autosave.keep_count = APPLIED_KEEP;
    s.general.save_on_close = false;
    s
}

fn fixture() -> Fixture {
    let tmp = TempDir::new().expect("tempdir");
    let settings_path = tmp.path().join("settings.json");
    fs::write(
        &settings_path,
        applied_settings(tmp.path()).save_json().expect("json"),
    )
    .expect("write settings");
    let main_path = tmp.path().join("main.ass");
    fs::write(&main_path, MAIN_ASS).expect("write main");
    let mut app = EditorApp::new_without_demo_media(ass_core::ScriptFile::new_default());
    app.load_settings(&settings_path).expect("load settings");
    app.open_file(&main_path).expect("open main");
    Fixture {
        _tmp: tmp,
        settings_path,
        main_path,
        app: Rc::new(RefCell::new(app)),
    }
}

impl Fixture {
    fn app(&self) -> std::cell::RefMut<'_, EditorApp> {
        self.app.borrow_mut()
    }

    fn open_prefs(&self) {
        let mut app = self.app();
        app.shell.execute_command("app/options");
        assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::Preferences));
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

    fn saved(&self) -> AppSettings {
        let raw = fs::read_to_string(&self.settings_path).expect("read settings");
        AppSettings::load_json(&raw).expect("parse settings")
    }

    /// Waits (without running any UI frame) until the settings file satisfies `pred`.
    fn wait_saved(&self, pred: impl Fn(&AppSettings) -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if fs::read_to_string(&self.settings_path)
                .ok()
                .and_then(|raw| AppSettings::load_json(&raw).ok())
                .is_some_and(|s| pred(&s))
            {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// Bug 1: a close request with Preferences open is no longer ignored. The draft is discarded like
/// Cancel, the clean document closes, and the persisted file holds the applied values.
#[test]
fn w20_close_with_preferences_open_discards_draft_and_closes() {
    let f = fixture();
    f.open_prefs();
    {
        let mut app = f.app();
        app.shell.settings.autosave.keep_count = 1;
        app.shell.settings.autosave.interval_seconds = 5;
    }
    assert!(
        f.app().request_close(),
        "closing a clean document with Preferences open must close the app"
    );
    {
        let app = f.app();
        assert_eq!(
            app.shell.dialogs.open, None,
            "Preferences closed like Cancel"
        );
        assert_eq!(app.shell.settings.autosave.keep_count, APPLIED_KEEP);
        assert_eq!(
            app.shell.settings.autosave.interval_seconds,
            APPLIED_INTERVAL_S
        );
    }
    let saved = f.saved();
    assert_eq!(saved.autosave.keep_count, APPLIED_KEEP, "draft never saved");
    assert_eq!(saved.autosave.interval_seconds, APPLIED_INTERVAL_S);
    f.app().shutdown_autosave_worker();
}

/// Bug 1 with unsaved edits: the close continues into the normal unsaved-changes prompt, driven
/// by the APPLIED "save on close" (off), not the draft (on): nothing is saved silently and the
/// edit is still in memory.
#[test]
fn w20_close_with_preferences_open_and_unsaved_edits_shows_prompt() {
    let f = fixture();
    let mut h = f.harness();
    f.app()
        .shell
        .doc
        .amend_text(0, "test", "synthetic unsaved edit")
        .expect("amend");
    f.open_prefs();
    h.run_steps(2);
    f.app().shell.settings.general.save_on_close = true;
    f.app().shell.settings.autosave.keep_count = 2;

    assert!(
        !f.app().request_close(),
        "unsaved edits must not close silently"
    );
    {
        let app = f.app();
        assert_eq!(app.shell.dialogs.open, None, "Preferences dismissed");
        assert!(
            app.close_prompt_open,
            "Save / Discard / Cancel prompt shown"
        );
        assert!(!app.shell.settings.general.save_on_close, "applied value");
        assert_eq!(app.shell.settings.autosave.keep_count, APPLIED_KEEP);
        assert!(app.shell.doc.is_dirty(), "edit kept in memory");
    }
    assert_eq!(
        fs::read_to_string(&f.main_path).expect("read main"),
        MAIN_ASS,
        "the draft 'save on close' must not auto-save the subtitle"
    );
    h.run_steps(2);
    assert!(f.app().close_prompt_open, "prompt stays up for an answer");
    f.app().shutdown_autosave_worker();
}

/// Other modal dialogs keep the app open (their input is not discarded) but the request is never
/// silent: the status bar says why.
#[test]
fn w20_close_with_other_modal_open_gives_visible_feedback() {
    let f = fixture();
    let expected = f
        .app()
        .shell
        .catalog
        .get("status-close-blocked-by-dialog")
        .expect("catalog key")
        .to_owned();
    {
        let mut app = f.app();
        app.shell.dialogs.open = Some(ActiveDialog::JumpTo);
        app.shell.status_message.clear();
        assert!(!app.request_close(), "JumpTo stays open");
        assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::JumpTo));
        assert_eq!(app.shell.status_message, expected);
        assert!(
            app.take_close_blocked_feedback(),
            "host gets native feedback"
        );
        assert!(!app.take_close_blocked_feedback(), "one-shot");
        assert!(!app.close_request_dismisses_modals());

        // Unsaved prompts, notices and file-menu modals are never dismissed by a close request.
        app.shell.dialogs.open = Some(ActiveDialog::Preferences);
        assert!(app.close_request_dismisses_modals());
        app.notice = Some("synthetic notice".to_owned());
        assert!(!app.close_request_dismisses_modals());
        assert!(!app.request_close());
        assert_eq!(
            app.shell.dialogs.open,
            Some(ActiveDialog::Preferences),
            "Preferences stays while a notice blocks the close"
        );
        assert!(app.take_close_blocked_feedback());
        app.notice = None;
        app.close_prompt_open = true;
        assert!(!app.close_request_dismisses_modals());
        app.close_prompt_open = false;
        app.shell.dialogs.open = None;
        assert!(!app.close_request_dismisses_modals(), "nothing open");
        assert!(app.request_close(), "no modal: clean document closes");
        assert!(!app.take_close_blocked_feedback());
    }
    f.app().shutdown_autosave_worker();
}

/// A read-only Help page and the command palette hold no user data: a close request dismisses
/// them (together with Preferences when Help was opened from it).
#[test]
fn w20_close_dismisses_help_and_command_palette() {
    let f = fixture();
    f.open_prefs();
    {
        let mut app = f.app();
        app.shell.settings.autosave.keep_count = 2;
        app.shell.dialogs.open_help = Some(ui_dialogs::HelpTopic::PrefsGeneral);
        app.shell.command_palette_open = true;
        assert!(app.close_request_dismisses_modals());
        assert!(app.request_close());
        assert_eq!(app.shell.dialogs.open, None);
        assert_eq!(app.shell.dialogs.open_help, None);
        assert!(!app.shell.command_palette_open);
        assert_eq!(app.shell.settings.autosave.keep_count, APPLIED_KEEP);
    }
    assert_eq!(f.saved().autosave.keep_count, APPLIED_KEEP);
    f.app().shutdown_autosave_worker();
}

/// Bug 2: Apply with the dialog still open writes the applied values at once (no UI frame
/// needed), a later unapplied draft is not written, and Cancel rolls back to the last APPLIED
/// state, matching the file.
#[test]
fn w20_apply_persists_at_once_and_cancel_keeps_applied_state() {
    let f = fixture();
    let mut h = f.harness();
    f.open_prefs();
    h.run_steps(2);
    {
        let mut app = f.app();
        app.shell.settings.autosave.keep_count = 3;
        app.shell.settings.autosave.interval_seconds = 60;
    }
    h.get_by_label("Apply").click();
    h.run_steps(2);
    assert_eq!(
        f.app().shell.dialogs.open,
        Some(ActiveDialog::Preferences),
        "Apply keeps the dialog open"
    );
    assert!(
        f.wait_saved(|s| s.autosave.keep_count == 3 && s.autosave.interval_seconds == 60),
        "Apply must persist the applied values while Preferences is still open"
    );

    // An unapplied draft after Apply is never written, however many frames run.
    {
        let mut app = f.app();
        app.shell.settings.autosave.keep_count = 7;
        app.shell.settings.autosave.interval_seconds = 9;
    }
    for _ in 0..4 {
        h.run_steps(2);
        std::thread::sleep(Duration::from_millis(200));
    }
    let saved = f.saved();
    assert_eq!(saved.autosave.keep_count, 3, "draft keep not written");
    assert_eq!(
        saved.autosave.interval_seconds, 60,
        "draft interval not written"
    );

    h.get_by_label("Cancel").click();
    h.run_steps(2);
    {
        let app = f.app();
        assert_eq!(app.shell.dialogs.open, None);
        assert_eq!(app.shell.settings.autosave.keep_count, 3, "last applied");
        assert_eq!(app.shell.settings.autosave.interval_seconds, 60);
        assert_eq!(app.shell.autosave_interval_ns, 60 * 1_000_000_000);
    }
    for _ in 0..4 {
        h.run_steps(2);
        std::thread::sleep(Duration::from_millis(200));
    }
    let saved = f.saved();
    assert_eq!(saved.autosave.keep_count, 3);
    assert_eq!(saved.autosave.interval_seconds, 60);
    f.app().shutdown_autosave_worker();
}

/// Bug 2: OK persists at once too (it used to wait for a 500 ms debounce plus more frames).
#[test]
fn w20_ok_persists_without_waiting_for_more_frames() {
    let f = fixture();
    let mut h = f.harness();
    f.open_prefs();
    h.run_steps(2);
    f.app().shell.settings.autosave.keep_count = 4;
    h.get_by_label("OK").click();
    h.run_steps(2);
    assert_eq!(f.app().shell.dialogs.open, None);
    assert!(
        f.wait_saved(|s| s.autosave.keep_count == 4),
        "OK must persist the applied values without further UI frames"
    );
    f.app().shutdown_autosave_worker();
}

/// W22 fix1: close-blocked status translates live on EN <-> VI switch, clears automatically once
/// the blocking modal closes (dialog or notice), and never clobbers a newer status message.
#[test]
fn w22_fix1_close_blocked_status_translates_and_clears_when_modal_closes() {
    use i18n_catalog::{Catalog, Locale};

    let en = Catalog::for_locale(Locale::En)
        .get("status-close-blocked-by-dialog")
        .expect("en key")
        .to_owned();
    let vi = Catalog::for_locale(Locale::Vi)
        .get("status-close-blocked-by-dialog")
        .expect("vi key")
        .to_owned();
    assert_ne!(en, vi);

    let f = fixture();
    let mut h = f.harness();
    {
        let mut app = f.app();
        app.shell.set_locale(Locale::En);
        app.shell.dialogs.open = Some(ActiveDialog::JumpTo);
        assert!(!app.request_close());
        assert_eq!(app.shell.status_message, en);
        // Live locale switch translates the active refusal message to Vietnamese and back.
        app.shell.set_locale(Locale::Vi);
        assert_eq!(app.shell.status_message, vi);
        app.shell.set_locale(Locale::En);
        assert_eq!(app.shell.status_message, en);
    }
    // While the modal stays open, the refusal message remains visible.
    h.run_steps(2);
    assert_eq!(f.app().shell.status_message, en);

    // Closing the modal clears the refusal message automatically on the next pass.
    f.app().shell.dialogs.open = None;
    h.run_steps(2);
    assert!(
        f.app().shell.status_message.is_empty(),
        "close-blocked status stayed after dialog closed: {:?}",
        f.app().shell.status_message
    );

    // Same for an app-core notice modal closed via show_modal_prompts, starting in VI.
    {
        let mut app = f.app();
        app.shell.set_locale(Locale::Vi);
        app.notice = Some("Synthetic notice".to_owned());
        assert!(!app.request_close());
        assert_eq!(app.shell.status_message, vi);
    }
    h.run_steps(2);
    assert_eq!(f.app().shell.status_message, vi);
    f.app().notice = None;
    h.run_steps(2);
    assert!(
        f.app().shell.status_message.is_empty(),
        "close-blocked status stayed after notice closed: {:?}",
        f.app().shell.status_message
    );

    // If a newer status replaces it while the modal is open, closing the modal preserves the newer one.
    {
        let mut app = f.app();
        app.shell.set_locale(Locale::En);
        app.shell.dialogs.open = Some(ActiveDialog::JumpTo);
        assert!(!app.request_close());
        assert_eq!(app.shell.status_message, en);
        app.shell
            .set_status_localized("status-layout-reset", &[], "Restored Classic layout.");
    }
    let newer = f.app().shell.status_message.clone();
    f.app().shell.dialogs.open = None;
    h.run_steps(2);
    assert_eq!(
        f.app().shell.status_message,
        newer,
        "clearing close-blocked status must not wipe a newer status message"
    );

    f.app().shutdown_autosave_worker();
}
