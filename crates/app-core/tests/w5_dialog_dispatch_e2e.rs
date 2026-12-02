//! End-to-end tests driving `ui-dialogs` -> `ui-shell/dialogs_dispatch` -> `app-core/dialogs_exec`
//! like a real desktop user clicking dialog buttons, verifying document mutations, undo/redo,
//! and `CommitType`.

use app_core::{EditorApp, parse_srt_to_script};
use ass_core::{AssEvent, AssTime, EventKind, ScriptFile};
use dialogs_model::{JumpToMode, ShiftAffectKind, ShiftDirectionKind, ShiftModeKind};
use document::{ChangeNotification, CommitType, DocumentListener};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use playback::Clock;
use std::sync::{Arc, Mutex};
use ui_dialogs::ActiveDialog;

struct ZeroClock;
impl Clock for ZeroClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

struct CommitRecorder(Arc<Mutex<Vec<CommitType>>>);
impl DocumentListener for CommitRecorder {
    fn on_document_changed(&mut self, event: ChangeNotification) {
        if let Ok(mut guard) = self.0.lock() {
            guard.push(event.commit_type);
        }
    }
}

fn make_dialogue(start_cs: u32, end_cs: u32, style: &str, text: &str) -> AssEvent {
    let mut ev = AssEvent::dialogue(
        AssTime::from_cs(start_cs),
        AssTime::from_cs(end_cs),
        text.to_owned(),
    );
    ev.set_kind(EventKind::Dialogue);
    ev.set_style(style.to_owned());
    ev
}

fn make_comment(effect: &str, style: &str, text: &str) -> AssEvent {
    let mut ev = AssEvent::dialogue(AssTime::from_cs(0), AssTime::from_cs(500), text.to_owned());
    ev.set_kind(EventKind::Comment);
    ev.set_style(style.to_owned());
    ev.set_effect(effect.to_owned());
    ev
}

fn attach_commit_recorder(app: &mut EditorApp) -> Arc<Mutex<Vec<CommitType>>> {
    let log = Arc::new(Mutex::new(Vec::new()));
    app.shell
        .doc
        .add_listener(Box::new(CommitRecorder(Arc::clone(&log))));
    log
}

fn click_button_and_pump(app: EditorApp, button_label: &str) -> EditorApp {
    let mut harness = Harness::builder()
        .with_size(egui::vec2(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui_state(
            |ui, state: &mut EditorApp| {
                state.show(ui, &ZeroClock);
            },
            app,
        );
    harness.step();
    harness
        .get_by_role_and_label(egui::accesskit::Role::Button, button_label)
        .click();
    // Frame 1: egui registers button click -> ui-shell queues pending_commands -> app-core executes.
    harness.step();
    // Frame 2: settle UI state.
    harness.step();
    harness.into_state()
}

#[test]
fn e2e_shift_times_dialog_ok_shifts_and_is_undoable() {
    let mut script = ScriptFile::new_default();
    {
        let sec = script.ensure_events_section_mut();
        sec.push_event(make_dialogue(100, 300, "Default", "Line 1"));
        sec.push_event(make_dialogue(400, 600, "Default", "Line 2"));
    }
    let mut app = EditorApp::new_without_demo_media(script);
    let commits = attach_commit_recorder(&mut app);
    app.shell.dialogs.models.shift_times.mode = ShiftModeKind::Time;
    app.shell.dialogs.models.shift_times.time_cs = 250;
    app.shell.dialogs.models.shift_times.direction = ShiftDirectionKind::Forward;
    app.shell.dialogs.models.shift_times.affect = ShiftAffectKind::All;
    app.shell.dialogs.open = Some(ActiveDialog::ShiftTimes);

    let mut app = click_button_and_pump(app, "OK");

    assert!(app.shell.dialogs.open.is_none());
    let sec = app.shell.doc.script().events_section().expect("events");
    assert_eq!(
        sec.get_event(0).expect("row 0").start(),
        AssTime::from_cs(350)
    );
    assert_eq!(
        sec.get_event(0).expect("row 0").end(),
        AssTime::from_cs(550)
    );
    assert_eq!(
        sec.get_event(1).expect("row 1").start(),
        AssTime::from_cs(650)
    );
    assert_eq!(
        sec.get_event(1).expect("row 1").end(),
        AssTime::from_cs(850)
    );
    assert_eq!(
        commits.lock().expect("lock").last().copied(),
        Some(CommitType::TIMES)
    );
    assert_eq!(app.shell.dialogs.models.shift_times.history.len(), 1);

    // Undo must restore original times cleanly.
    app.execute_command("edit/undo").expect("undo");
    let sec = app.shell.doc.script().events_section().expect("events");
    assert_eq!(
        sec.get_event(0).expect("row 0").start(),
        AssTime::from_cs(100)
    );
    assert_eq!(
        sec.get_event(1).expect("row 1").end(),
        AssTime::from_cs(600)
    );
}

#[test]
fn e2e_find_replace_all_find_next_and_replace_one() {
    let mut script = ScriptFile::new_default();
    {
        let sec = script.ensure_events_section_mut();
        sec.push_event(make_dialogue(100, 200, "Default", "hello world"));
        sec.push_event(make_dialogue(200, 300, "Default", "nothing here"));
        sec.push_event(make_dialogue(300, 400, "Default", "hello again"));
    }
    let mut app = EditorApp::new_without_demo_media(script);
    let commits = attach_commit_recorder(&mut app);
    app.select_line(0);
    app.shell.dialogs.models.find_replace.query = "hello".to_owned();
    app.shell.dialogs.models.find_replace.replacement = "hi".to_owned();
    app.shell.dialogs.open = Some(ActiveDialog::FindReplace);

    // 1. Find Next from row 0 should jump to row 2 and keep Find & Replace open.
    let app = click_button_and_pump(app, "Find Next");
    assert_eq!(app.shell.doc.active_line(), Some(2));
    assert_eq!(app.shell.dialogs.open, Some(ActiveDialog::FindReplace));

    // 2. Replace (one) should replace only row 2.
    commits.lock().expect("lock").clear();
    let app = click_button_and_pump(app, "Replace");
    assert_eq!(
        app.shell
            .doc
            .script()
            .events_section()
            .expect("events")
            .get_event(0)
            .expect("r0")
            .text(),
        "hello world"
    );
    assert_eq!(
        app.shell
            .doc
            .script()
            .events_section()
            .expect("events")
            .get_event(2)
            .expect("r2")
            .text(),
        "hi again"
    );
    assert!(
        commits.lock().expect("lock").contains(&CommitType::TEXT),
        "Replace must emit CommitType::TEXT"
    );

    // 3. Replace All should replace the remaining match on row 0 and be undoable.
    let mut app = click_button_and_pump(app, "Replace All");
    assert_eq!(
        app.shell
            .doc
            .script()
            .events_section()
            .expect("events")
            .get_event(0)
            .expect("r0")
            .text(),
        "hi world"
    );
    assert_eq!(
        commits.lock().expect("lock").last().copied(),
        Some(CommitType::TEXT)
    );
    app.execute_command("edit/undo").expect("undo replace all");
    assert_eq!(
        app.shell
            .doc
            .script()
            .events_section()
            .expect("events")
            .get_event(0)
            .expect("r0")
            .text(),
        "hello world"
    );
}

#[test]
fn e2e_karaoke_templater_dialog_generates_fx_and_is_undoable() {
    let mut script = ScriptFile::new_default();
    {
        let sec = script.ensure_events_section_mut();
        sec.push_event(make_comment("template syl", "Default", r"{\an5}!syl.text!"));
        let mut kara = make_dialogue(100, 300, "Default", r"{\k50}A{\k50}B{\k50}C");
        kara.set_effect("karaoke".to_owned());
        sec.push_event(kara);
    }
    let mut app = EditorApp::new_without_demo_media(script);
    let commits = attach_commit_recorder(&mut app);
    app.shell.dialogs.open = Some(ActiveDialog::KaraokeTemplater);

    let mut app = click_button_and_pump(app, "Apply Karaoke Template");

    // Counts were synced on open, and 3 fx lines were generated (one per syllable).
    assert_eq!(app.shell.dialogs.kara_template_count, 1);
    let fx_count = app
        .shell
        .doc
        .script()
        .events()
        .filter(|e| e.kind() == EventKind::Dialogue && e.effect() == "fx")
        .count();
    assert_eq!(
        fx_count, 3,
        "expected 3 generated fx lines, log: {}",
        app.shell.dialogs.kara_last_log
    );
    assert_eq!(
        commits.lock().expect("lock").last().copied(),
        Some(CommitType::ORDER)
    );

    // Undo must remove generated fx lines and restore the karaoke source line.
    app.execute_command("edit/undo").expect("undo templater");
    let fx_after_undo = app
        .shell
        .doc
        .script()
        .events()
        .filter(|e| e.kind() == EventKind::Dialogue && e.effect() == "fx")
        .count();
    assert_eq!(fx_after_undo, 0);
}

#[test]
fn e2e_tpp_select_resample_properties_jumpto_and_hlouis_select() {
    let mut script = ScriptFile::new_default();
    {
        let sec = script.ensure_events_section_mut();
        sec.push_event(make_dialogue(100, 300, "Default", "Alpha"));
        sec.push_event(make_dialogue(310, 500, "Sign", "Beta"));
    }
    let mut app = EditorApp::new(script);
    let commits = attach_commit_recorder(&mut app);

    // TPP dialog (lead-in)
    app.shell.dialogs.models.tpp.enable_lead_in = true;
    app.shell.dialogs.models.tpp.lead_in_ms = 100;
    app.shell.dialogs.models.tpp.enable_lead_out = false;
    app.shell.dialogs.models.tpp.enable_adjacent = false;
    app.shell.dialogs.models.tpp.enable_keyframes = false;
    app.shell.dialogs.open = Some(ActiveDialog::TimingPostProcessor);
    let mut app = click_button_and_pump(app, "OK");
    assert_eq!(
        app.shell
            .doc
            .script()
            .events_section()
            .expect("e")
            .get_event(0)
            .expect("r0")
            .start(),
        AssTime::from_cs(90)
    );
    assert_eq!(
        commits.lock().expect("lock").last().copied(),
        Some(CommitType::TIMES)
    );

    // Select Lines dialog
    app.shell.dialogs.models.select_lines.pattern = "Beta".to_owned();
    app.shell.dialogs.open = Some(ActiveDialog::SelectLines);
    let mut app = click_button_and_pump(app, "OK");
    assert_eq!(app.shell.doc.selection(), &[1]);

    // Resample dialog
    app.shell.dialogs.models.resample.dest_x = 1280;
    app.shell.dialogs.models.resample.dest_y = 720;
    app.shell.dialogs.open = Some(ActiveDialog::Resample);
    let mut app = click_button_and_pump(app, "OK");
    let info = app.shell.doc.script().script_info().expect("info");
    assert_eq!(info.get("PlayResX"), Some("1280"));
    assert_eq!(info.get("PlayResY"), Some("720"));
    assert_eq!(
        commits.lock().expect("lock").last().copied(),
        Some(CommitType::EVERYTHING)
    );

    // Script Properties dialog
    app.shell.dialogs.open = Some(ActiveDialog::Properties);
    let mut harness = Harness::builder()
        .with_size(egui::vec2(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui_state(|ui, s: &mut EditorApp| s.show(ui, &ZeroClock), app);
    harness.step();
    harness.state_mut().shell.dialogs.models.properties.title = "Episode 01".to_owned();
    harness.step();
    harness.get_by_label("OK").click();
    harness.step();
    harness.step();
    let mut app = harness.into_state();
    assert_eq!(
        app.shell
            .doc
            .script()
            .script_info()
            .expect("info")
            .get("Title"),
        Some("Episode 01")
    );
    assert_eq!(
        commits.lock().expect("lock").last().copied(),
        Some(CommitType::SCRIPT_INFO)
    );

    // Jump To dialog
    app.shell.dialogs.models.jump_to.mode = JumpToMode::Frame;
    app.shell.dialogs.models.jump_to.frame = 42;
    app.shell.dialogs.open = Some(ActiveDialog::JumpTo);
    let mut app = click_button_and_pump(app, "OK");
    assert_eq!(
        app.shell
            .playback
            .as_ref()
            .map(playback::PlaybackController::current_frame),
        Some(42)
    );

    // HLouis Select by Style dialog
    app.shell.dialogs.hlouis_selected_styles = vec!["Default".to_owned()];
    app.shell.dialogs.hlouis_include_comments = false;
    app.shell.dialogs.open = Some(ActiveDialog::HlouisSelectByStyle);
    let app = click_button_and_pump(app, "OK");
    assert_eq!(app.shell.doc.selection(), &[0]);
}

#[test]
fn malformed_srt_timing_line_with_extra_arrow_returns_error() {
    let raw = "1\n00:00:01,000 --> 00:00:02,000 --> 00:00:03,000\nHello\n";
    let err = parse_srt_to_script(raw).expect_err("malformed SRT timing line must fail");
    assert!(err.to_string().contains("malformed SRT timing line"));
}
