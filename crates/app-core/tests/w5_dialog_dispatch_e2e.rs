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
    click_controls_and_pump(app, &[(egui::accesskit::Role::Button, button_label)])
}

fn confirm_resample_using_playres(app: EditorApp) -> EditorApp {
    click_controls_and_pump(
        app,
        &[
            (
                egui::accesskit::Role::RadioButton,
                "Use PlayRes as original size",
            ),
            (egui::accesskit::Role::Button, "OK"),
        ],
    )
}

fn click_controls_and_pump(
    app: EditorApp,
    controls: &[(egui::accesskit::Role, &str)],
) -> EditorApp {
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
    for &(role, label) in controls {
        // The dialog is drawn last; the toolbar may expose the same label.
        harness
            .get_all_by_role_and_label(role, label)
            .last()
            .expect("dialog control")
            .click();
        // Dispatch through the shell and settle UI state.
        harness.step();
        harness.step();
    }
    // If an off-thread job (e.g. Karaoke Templater under CI load) ran past the sync grace window,
    // pump frames until it reports completion so downstream assertions observe deterministic state.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while harness.state().is_kara_templater_running() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(5));
        harness.step();
    }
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
    let app = click_button_and_pump(app, "Replace Next");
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

    // Counts were synced on open, and 4 fx lines were generated (leading syl[0] + 3 syllables, matching Aegisub 3.5.1).
    assert_eq!(app.shell.dialogs.kara_template_count, 1);
    let fx_count = app
        .shell
        .doc
        .script()
        .events()
        .filter(|e| e.kind() == EventKind::Dialogue && e.effect() == "fx")
        .count();
    assert_eq!(
        fx_count, 4,
        "expected 4 generated fx lines (syl[0] + 3 syllables), log: {}",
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
    let mut app = confirm_resample_using_playres(app);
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

#[test]
fn e2e_style_editor_apply_rename_propagation_and_undo() {
    let raw = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n\
[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,{\\rDefault}Hello world\n";
    let mut app = EditorApp::new_without_demo_media(ass_core::parse_ass(raw).value);
    let commits = attach_commit_recorder(&mut app);

    app.shell.style_editor.target = ui_style_manager::StyleEditTarget::Script {
        original_name: "Default".to_owned(),
    };
    app.shell.style_editor.propagate_rename = true;
    app.shell.dialogs.style_editor.name = "MainSub".to_owned();
    app.shell.dialogs.style_editor.font_name = "Noto Sans".to_owned();
    app.shell.dialogs.style_editor.font_size = 56.0;

    app.execute_command("dialog/style_editor/apply")
        .expect("apply style editor");

    let style = app
        .shell
        .doc
        .script()
        .styles()
        .next()
        .expect("style exists");
    assert_eq!(style.name(), "MainSub");
    assert_eq!(style.fontname(), "Noto Sans");
    assert!((style.fontsize() - 56.0).abs() < 1e-6);

    let ev = app
        .shell
        .doc
        .script()
        .events()
        .next()
        .expect("event exists");
    assert_eq!(ev.style(), "MainSub");
    assert_eq!(ev.text(), "{\\rMainSub}Hello world");
    assert_eq!(
        commits.lock().expect("lock").last().copied(),
        Some(CommitType::STYLES.union(CommitType::TEXT))
    );

    app.execute_command("edit/undo").expect("undo");
    let style_after = app
        .shell
        .doc
        .script()
        .styles()
        .next()
        .expect("style exists");
    let ev_after = app
        .shell
        .doc
        .script()
        .events()
        .next()
        .expect("event exists");
    assert_eq!(style_after.name(), "Default");
    assert_eq!(style_after.fontname(), "Arial");
    assert_eq!(ev_after.style(), "Default");
    assert_eq!(ev_after.text(), "{\\rDefault}Hello world");
}

#[test]
fn e2e_touched_dialogs_close_via_x_cancel_and_esc() {
    let dialogs: &[(ActiveDialog, &str)] = &[
        (ActiveDialog::ShiftTimes, "Cancel"),
        (ActiveDialog::TimingPostProcessor, "Cancel"),
        (ActiveDialog::Find, "Cancel"),
        (ActiveDialog::FindReplace, "Cancel"),
        (ActiveDialog::SelectLines, "Cancel"),
        (ActiveDialog::Resample, "Cancel"),
        (ActiveDialog::StylingAssistant, "Cancel"),
        (ActiveDialog::TranslationAssistant, "Cancel"),
        (ActiveDialog::Properties, "Cancel"),
        (ActiveDialog::JumpTo, "Cancel"),
        (ActiveDialog::KaraokeTemplater, "Close"),
        (ActiveDialog::StyleEditor, "Cancel"),
        (ActiveDialog::TemplateDoctor, "Close"),
        (ActiveDialog::HlouisSelectByStyle, "Cancel"),
    ];

    for &(dlg, cancel_label) in dialogs {
        // 1. Close via Cancel / Close button.
        let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
        let rev_before = app.shell.doc.revision();
        app.shell.dialogs.open = Some(dlg);
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1280.0, 800.0))
            .with_accessibility_check(false)
            .build_ui_state(|ui, s: &mut EditorApp| s.show(ui, &ZeroClock), app);
        harness.step();
        harness.get_by_label(cancel_label).click();
        harness.step();
        harness.step();
        let app = harness.into_state();
        assert!(
            app.shell.dialogs.open.is_none(),
            "{dlg:?} failed to close via {cancel_label} button"
        );
        assert_eq!(app.shell.doc.revision(), rev_before);

        // 2. Close via Esc key.
        let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
        app.shell.dialogs.open = Some(dlg);
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1280.0, 800.0))
            .with_accessibility_check(false)
            .build_ui_state(|ui, s: &mut EditorApp| s.show(ui, &ZeroClock), app);
        harness.step();
        harness.key_press(egui::Key::Escape);
        harness.step();
        harness.step();
        let app = harness.into_state();
        assert!(
            app.shell.dialogs.open.is_none(),
            "{dlg:?} failed to close via Esc"
        );
        assert_eq!(app.shell.doc.revision(), rev_before);

        // 3. Close via window X button ("Close window" in egui).
        let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
        app.shell.dialogs.open = Some(dlg);
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1280.0, 800.0))
            .with_accessibility_check(false)
            .build_ui_state(|ui, s: &mut EditorApp| s.show(ui, &ZeroClock), app);
        harness.step();
        harness.step();
        harness.get_by_label("Close window").click();
        harness.step();
        harness.step();
        let app = harness.into_state();
        assert!(
            app.shell.dialogs.open.is_none(),
            "{dlg:?} failed to close via X button"
        );
        assert_eq!(app.shell.doc.revision(), rev_before);
    }
}

#[test]
fn e2e_audio_sliders_and_view_settings_persist_across_restart_and_media_detach() {
    let tmp = std::env::temp_dir().join(format!(
        "hlouis_w5_view_settings_{}.json",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&tmp);

    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    app.settings_path = Some(tmp.clone());

    // Adjust all 3 audio sliders, link toggle, spectrum mode, panel ratios, video zoom,
    // grid column widths, and layout view mode.
    app.shell.audio.h_zoom = 5.5;
    app.shell.audio.viewport.ms_per_px = 12.0 / 5.5;
    app.shell.audio.v_zoom = 2.75;
    app.shell.audio.volume = 0.45;
    app.shell.audio.link_zoom_volume = false;
    app.shell.audio.spectrum_mode = false;
    app.shell.layout_state.top_height_ratio = 0.48;
    app.shell.layout_state.video_width_ratio = 0.41;
    app.shell.layout_state.audio_height_ratio = 0.61;
    app.shell.layout_state.mode = layout::ViewMode::AudioAndSubs;
    app.shell.video.zoom_mode = ui_video::ZoomMode::Fixed;
    app.shell.video.zoom_tenths = 750;
    app.shell.grid.column_widths[0] = 54.0;
    app.shell.grid.column_widths[9] = 144.0;

    // save_settings must snapshot live UI state automatically.
    app.save_settings(&tmp).expect("save_settings");
    let saved_json = std::fs::read_to_string(&tmp).expect("read saved json");
    assert!(
        saved_json.contains("\"audio_link_zoom_volume\": false"),
        "false audio_link_zoom_volume must be persisted in saved JSON"
    );

    // Restart into a brand-new app model and load settings from disk.
    let mut app2 = EditorApp::new_without_demo_media(ScriptFile::new_default());
    app2.load_settings(&tmp).expect("load_settings");

    assert!((app2.shell.audio.h_zoom - 5.5).abs() < 1e-4);
    assert!((app2.shell.audio.viewport.ms_per_px - (12.0 / 5.5)).abs() < 1e-4);
    assert!((app2.shell.audio.v_zoom - 2.75).abs() < 1e-5);
    assert!((app2.shell.audio.volume - 0.45).abs() < 1e-5);
    assert!(!app2.shell.audio.link_zoom_volume);
    assert!(!app2.shell.audio.spectrum_mode);
    assert!((app2.shell.layout_state.top_height_ratio - 0.48).abs() < 1e-5);
    assert!((app2.shell.layout_state.video_width_ratio - 0.41).abs() < 1e-5);
    assert!((app2.shell.layout_state.audio_height_ratio - 0.61).abs() < 1e-5);
    assert_eq!(app2.shell.layout_state.mode, layout::ViewMode::AudioAndSubs);
    assert_eq!(app2.shell.video.zoom_mode, ui_video::ZoomMode::Fixed);
    assert_eq!(app2.shell.video.zoom_tenths, 750);
    assert!((app2.shell.grid.column_widths[0] - 54.0).abs() < 1e-4);
    assert!((app2.shell.grid.column_widths[9] - 144.0).abs() < 1e-4);

    // Detaching audio (e.g. during video/audio open or audio/close) must never reset sliders.
    app2.execute_command("audio/close").expect("audio/close");
    assert!((app2.shell.audio.h_zoom - 5.5).abs() < 1e-4);
    assert!((app2.shell.audio.viewport.ms_per_px - (12.0 / 5.5)).abs() < 1e-4);
    assert!((app2.shell.audio.v_zoom - 2.75).abs() < 1e-5);
    assert!((app2.shell.audio.volume - 0.45).abs() < 1e-5);
    assert!(!app2.shell.audio.link_zoom_volume);
    assert!(!app2.shell.audio.spectrum_mode);

    // Opening a WAV audio file after relaunch must also keep `link_zoom_volume == false`.
    let wav_path =
        std::env::temp_dir().join(format!("hlouis_w6_link_persist_{}.wav", std::process::id()));
    {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 8_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::create(&wav_path, spec).expect("create wav");
        for _ in 0..800 {
            w.write_sample(0i16).expect("write sample");
        }
        w.finalize().expect("finalize wav");
    }
    app2.open_wav_audio(&wav_path).expect("open_wav_audio");
    assert!(
        !app2.shell.audio.link_zoom_volume,
        "opening audio must not reset link_zoom_volume"
    );
    let _ = std::fs::remove_file(&wav_path);

    // Migration of old settings JSON (missing the 4 newly appended UiStatePrefs fields).
    let old_json = r#"{"schema_version":1,"ui_state":{"audio_h_zoom_ms_per_px":4.0,"audio_v_zoom":1.8,"audio_volume":0.8}}"#;
    std::fs::write(&tmp, old_json).expect("write old json");
    let mut app3 = EditorApp::new_without_demo_media(ScriptFile::new_default());
    app3.load_settings(&tmp).expect("load old json");
    assert!((app3.shell.audio.viewport.ms_per_px - 4.0).abs() < 1e-5);
    assert!((app3.shell.audio.h_zoom - 3.0).abs() < 1e-3);
    assert!((app3.shell.audio.v_zoom - 1.8).abs() < 1e-5);
    assert!((app3.shell.audio.volume - 0.8).abs() < 1e-5);
    assert!(app3.shell.audio.link_zoom_volume);
    assert_eq!(app3.shell.layout_state.mode, layout::ViewMode::Full);

    let _ = std::fs::remove_file(&tmp);
    let _ = std::fs::remove_file(tmp.with_extension("json.lock"));
}

#[test]
fn e2e_tpp_none_styles_leaves_all_lines_unchanged() {
    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(make_dialogue(100, 300, "Default", "Alpha"));
    let mut app = EditorApp::new_without_demo_media(script);
    app.shell.dialogs.models.tpp.enable_lead_in = true;
    app.shell.dialogs.models.tpp.lead_in_ms = 100;
    app.shell.dialogs.models.tpp.enable_lead_out = false;
    app.shell.dialogs.models.tpp.enable_adjacent = false;
    app.shell.dialogs.models.tpp.enable_keyframes = false;
    app.shell.dialogs.open = Some(ActiveDialog::TimingPostProcessor);
    let app = click_button_and_pump(app, "None");
    let app = click_button_and_pump(app, "OK");
    assert!(app.shell.dialogs.tpp_styles_none);
    assert_eq!(
        app.shell
            .doc
            .script()
            .events_section()
            .expect("e")
            .get_event(0)
            .expect("r0")
            .start(),
        AssTime::from_cs(100)
    );
}
