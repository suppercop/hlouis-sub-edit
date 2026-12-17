//! Ported end-to-end UI-to-EditorApp tests from `N_dialog_dispatch_e2e.rs` verifying that EVERY
//! dialog action reaches `app-core/dialogs_exec`, mutates document / selection / playback state,
//! commits undoable commands, syncs the grid, and surfaces errors (never silent).

use app_core::EditorApp;
use ass_core::{AssEvent, AssTime, ScriptFile};
use dialogs_model::{
    JumpToMode, SelectActionKind, SelectMatchKind, ShiftAffectKind, ShiftDirectionKind,
    ShiftModeKind, ShiftTargetKind,
};
use egui::Vec2;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use keyframes::Timecodes;
use playback::Clock;
use std::cell::RefCell;
use std::rc::Rc;
use ui_dialogs::ActiveDialog;

struct ZeroClock;
impl Clock for ZeroClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

fn event_text(app: &EditorApp, idx: usize) -> &str {
    app.shell
        .doc
        .script()
        .events_section()
        .expect("events")
        .get_event(idx)
        .expect("event")
        .text()
}

fn make_dialogue_script() -> ScriptFile {
    ass_core::parse_ass(
        "[Script Info]\nTitle: Original Title\nScriptType: v4.00+\nPlayResX: 1280\nPlayResY: 720\nWrapStyle: 0\nScaledBorderAndShadow: yes\nYCbCr Matrix: TV.709\n\n\
         [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\
         Style: Sign,Arial,36,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,8,10,10,10,1\n\n\
         [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
         Dialogue: 0,0:00:01.00,0:00:03.00,Default,Alice,0,0,0,,{\\b1}Hello{\\b0} world Tiếng Việt\n\
         Dialogue: 0,0:00:03.20,0:00:05.00,Sign,Bob,0,0,0,,Hello sign\n\
         Dialogue: 0,0:00:06.00,0:00:08.00,Default,Alice,0,0,0,,Goodbye world\n",
    )
    .value
}

fn make_karaoke_script() -> ScriptFile {
    ass_core::parse_ass(
        "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n\
         [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
         [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,{\\pos($center,$middle)}\n\
         Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,karaoke,{\\k50}La {\\k50}la {\\k50}la\n\
         Dialogue: 0,0:00:04.00,0:00:06.00,Default,,0,0,0,karaoke,{\\k40}Tiếng {\\k60}Việt\n",
    )
    .value
}

fn click_dialog_button(app: &Rc<RefCell<EditorApp>>, button_label: &str) {
    click_dialog_controls(app, &[(egui::accesskit::Role::Button, button_label)]);
}

fn confirm_resample_using_playres(app: &Rc<RefCell<EditorApp>>) {
    click_dialog_controls(
        app,
        &[
            (
                egui::accesskit::Role::RadioButton,
                "Use PlayRes as original size",
            ),
            (egui::accesskit::Role::Button, "OK"),
        ],
    );
}

fn click_dialog_controls(app: &Rc<RefCell<EditorApp>>, controls: &[(egui::accesskit::Role, &str)]) {
    let app_ui = Rc::clone(app);
    let mut ctx_fonts_installed = false;
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut a = app_ui.borrow_mut();
            if !ctx_fonts_installed {
                a.shell.theme.install_fonts(ui.ctx());
                ctx_fonts_installed = true;
            }
            a.show(ui, &ZeroClock);
        });
    harness.step();
    harness.step();
    for &(role, label) in controls {
        harness
            .get_all_by_role_and_label(role, label)
            .last()
            .expect("dialog control")
            .click();
        harness.step();
        harness.step();
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while app.borrow().is_kara_templater_running() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(5));
        harness.step();
    }
}

#[test]
fn shift_times_dialog_mutates_document_syncs_grid_and_is_undoable() {
    let app = Rc::new(RefCell::new(EditorApp::new_without_demo_media(
        make_dialogue_script(),
    )));
    {
        let mut a = app.borrow_mut();
        a.shell.execute_command("time/shift");
        assert_eq!(a.shell.dialogs.open, Some(ActiveDialog::ShiftTimes));
        a.shell.dialogs.models.shift_times.mode = ShiftModeKind::Time;
        a.shell.dialogs.models.shift_times.time_cs = 250;
        a.shell.dialogs.models.shift_times.direction = ShiftDirectionKind::Forward;
        a.shell.dialogs.models.shift_times.affect = ShiftAffectKind::All;
        a.shell.dialogs.models.shift_times.target = ShiftTargetKind::Both;
    }

    click_dialog_button(&app, "OK");

    let mut a = app.borrow_mut();
    assert_eq!(
        a.shell.dialogs.open, None,
        "Shift Times dialog should close on OK"
    );
    assert!(a.shell.pending_error.is_none());
    let ev0 = a
        .shell
        .doc
        .script()
        .events_section()
        .and_then(|sec| sec.get_event(0))
        .expect("ev0");
    assert_eq!(ev0.start(), AssTime::from_cs(350));
    assert_eq!(ev0.end(), AssTime::from_cs(550));
    assert_eq!(a.shell.dialogs.models.shift_times.history.len(), 1);
    assert!(
        a.shell.status_message.contains("Shifted 3"),
        "expected 'Shifted 3', got: {}",
        a.shell.status_message
    );

    // Undo must restore original timestamps.
    a.execute_command("edit/undo").expect("undo");
    let ev0_after_undo = a
        .shell
        .doc
        .script()
        .events_section()
        .and_then(|sec| sec.get_event(0))
        .expect("ev0");
    assert_eq!(ev0_after_undo.start(), AssTime::from_cs(100));
    assert_eq!(ev0_after_undo.end(), AssTime::from_cs(300));
}

#[test]
fn shift_times_frames_without_video_surfaces_error_and_stays_open() {
    let app = Rc::new(RefCell::new(EditorApp::new_without_demo_media(
        make_dialogue_script(),
    )));
    {
        let mut a = app.borrow_mut();
        a.shell.execute_command("time/shift");
        a.shell.dialogs.models.shift_times.mode = ShiftModeKind::Frames;
        a.shell.dialogs.models.shift_times.frames = 10;
    }

    // H10A-06: rendering ShiftTimes without video safely coerces disabled Frames radio to Time.
    click_dialog_button(&app, "Cancel");
    {
        let a = app.borrow();
        assert_eq!(
            a.shell.dialogs.models.shift_times.mode,
            ShiftModeKind::Time,
            "H10A-06: ShiftTimes UI must fall back from disabled Frames mode to Time without video"
        );
    }

    // Programmatic/command dispatch in Frames mode without video still rejects, keeps dialog open,
    // and surfaces an inline error (never silent).
    {
        let mut a = app.borrow_mut();
        a.shell.dialogs.models.shift_times.mode = ShiftModeKind::Frames;
        a.shell.dialogs.models.shift_times.frames = 10;
        a.shell
            .pending_commands
            .push("dialog/shift_times/apply".to_owned());
    }
    let ctx = egui::Context::default();
    let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
        app.borrow_mut().show(ui, &ZeroClock);
    });
    out.textures_delta.clear();

    let a = app.borrow();
    assert_eq!(
        a.shell.dialogs.open,
        Some(ActiveDialog::ShiftTimes),
        "dialog must stay open on validation error"
    );
    assert!(
        a.shell.pending_error.is_some(),
        "missing video frames error must never be silent"
    );
}

#[test]
fn find_next_replace_one_and_replace_all_work_through_ui_and_undo() {
    let app = Rc::new(RefCell::new(EditorApp::new_without_demo_media(
        make_dialogue_script(),
    )));
    {
        let mut a = app.borrow_mut();
        a.shell.doc.set_selection(Some(0), &[0]);
        a.shell.grid.model.set_selection(Some(0), &[0]);
        a.shell.execute_command("edit/find_replace");
        assert_eq!(a.shell.dialogs.open, Some(ActiveDialog::FindReplace));
        a.shell.dialogs.models.find_replace.query = "Hello".to_owned();
        a.shell.dialogs.models.find_replace.replacement = "Chào".to_owned();
        a.shell.dialogs.models.find_replace.skip_tags = true;
    }

    // 1. Find Next from row 0 should jump to row 1 and keep dialog open.
    click_dialog_button(&app, "Find Next");
    {
        let a = app.borrow();
        assert_eq!(a.shell.dialogs.open, Some(ActiveDialog::FindReplace));
        assert_eq!(a.shell.doc.active_line(), Some(1));
        assert_eq!(a.shell.grid.model.active_row(), Some(1));
    }

    // 2. Replace on row 1 should mutate only row 1.
    click_dialog_button(&app, "Replace Next");
    {
        let a = app.borrow();
        assert!(
            event_text(&a, 0).contains("Hello"),
            "row 0 should still be untouched"
        );
        assert_eq!(event_text(&a, 1), "Chào sign");
    }

    // 3. Replace All should replace remaining matches (row 0 & row 2, respecting override tags).
    {
        let mut a = app.borrow_mut();
        a.shell.dialogs.models.find_replace.query = "world".to_owned();
        a.shell.dialogs.models.find_replace.replacement = "thế giới".to_owned();
    }
    click_dialog_button(&app, "Replace All");
    {
        let mut a = app.borrow_mut();
        assert_eq!(event_text(&a, 0), r"{\b1}Hello{\b0} thế giới Tiếng Việt");
        assert_eq!(event_text(&a, 2), "Goodbye thế giới");
        assert!(
            a.shell.status_message.contains("Replaced 2"),
            "expected 'Replaced 2', got: {}",
            a.shell.status_message
        );

        // Undo Replace All restores both lines in one atomic step.
        a.execute_command("edit/undo").expect("undo");
        assert!(event_text(&a, 0).contains("world"));
        assert_eq!(event_text(&a, 2), "Goodbye world");
    }

    // 4. Invalid regex must surface error inline (H10A-08) and via command dispatch (never silent).
    {
        let mut a = app.borrow_mut();
        a.shell.dialogs.models.find_replace.query = "[unclosed".to_owned();
        a.shell.dialogs.models.find_replace.use_regex = true;
    }
    {
        let app_ui = Rc::clone(&app);
        let mut ctx_fonts_installed = false;
        let mut harness = Harness::builder()
            .with_size(Vec2::new(1280.0, 800.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut a = app_ui.borrow_mut();
                if !ctx_fonts_installed {
                    a.shell.theme.install_fonts(ui.ctx());
                    ctx_fonts_installed = true;
                }
                a.show(ui, &ZeroClock);
            });
        harness.step();
        harness.step();
        assert!(
            harness
                .query_by_label("Invalid regular expression.")
                .is_some(),
            "H10A-08: invalid regex must display inline error inside FindReplace dialog"
        );
    }
    {
        let mut a = app.borrow_mut();
        a.shell
            .pending_commands
            .push("dialog/find/replace_all".to_owned());
    }
    let ctx = egui::Context::default();
    let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
        app.borrow_mut().show(ui, &ZeroClock);
    });
    out.textures_delta.clear();
    assert!(
        app.borrow().shell.pending_error.is_some(),
        "invalid regex command dispatch must set pending_error"
    );
}

#[test]
fn apply_karaoke_template_generates_fx_lines_commits_undoably_and_reports_counts() {
    let app = Rc::new(RefCell::new(EditorApp::new_without_demo_media(
        make_karaoke_script(),
    )));
    let initial_count = app.borrow().shell.doc.script().events().count();
    assert_eq!(initial_count, 3);

    {
        let mut a = app.borrow_mut();
        a.shell.execute_command("automation/kara_templater");
        assert_eq!(a.shell.dialogs.open, Some(ActiveDialog::KaraokeTemplater));
    }

    click_dialog_button(&app, "Apply Karaoke Template");

    let mut a = app.borrow_mut();
    assert!(
        a.shell.pending_error.is_none(),
        "unexpected error: {:?}",
        a.shell.pending_error
    );
    let after_count = a.shell.doc.script().events().count();
    assert!(
        after_count > initial_count,
        "Karaoke Templater must generate fx rows (before={initial_count}, after={after_count})"
    );
    let fx_count = a
        .shell
        .doc
        .script()
        .events()
        .filter(|e| e.effect() == "fx")
        .count();
    // Aegisub 3.5.1 also runs `template syl` on syl[0] (the empty pre-`\k` syllable): 2 lines -> 2 + 5.
    assert_eq!(fx_count, 7, "expected 7 generated syllable fx lines");
    assert!(
        a.shell
            .dialogs
            .kara_last_log
            .contains("generated 7 fx line(s)"),
        "kara_last_log={}",
        a.shell.dialogs.kara_last_log
    );
    assert!(
        a.shell.status_message.contains("generated 7 fx line(s)"),
        "status_message={}",
        a.shell.status_message
    );
    assert_eq!(a.shell.grid.model.row_count(), after_count);

    // Undo restores exact original event count.
    a.execute_command("edit/undo").expect("undo");
    assert_eq!(a.shell.doc.script().events().count(), initial_count);
    assert_eq!(a.shell.grid.model.row_count(), initial_count);
}

#[test]
fn select_lines_tpp_resample_properties_jump_to_and_hlouis_select_all_work() {
    // 1. Select Lines
    let app = Rc::new(RefCell::new(EditorApp::new_without_demo_media(
        make_dialogue_script(),
    )));
    {
        let mut a = app.borrow_mut();
        a.shell.execute_command("tool/line/select");
        a.shell.dialogs.models.select_lines.pattern = "world".to_owned();
        a.shell.dialogs.models.select_lines.mode = SelectMatchKind::Contains;
        a.shell.dialogs.models.select_lines.action = SelectActionKind::Set;
    }
    click_dialog_button(&app, "OK");
    {
        let a = app.borrow();
        assert_eq!(a.shell.doc.selection(), &[0, 2]);
        assert_eq!(a.shell.grid.model.selected_indices(), vec![0, 2]);
        assert_eq!(a.shell.dialogs.open, None);
    }

    // 2. Timing Post-Processor (lead-in 80ms = 8cs on line 0: 100 -> 92)
    {
        let mut a = app.borrow_mut();
        a.shell.execute_command("tool/timing_processor");
        a.shell.dialogs.models.tpp.enable_lead_in = true;
        a.shell.dialogs.models.tpp.lead_in_ms = 80;
        a.shell.dialogs.models.tpp.enable_lead_out = false;
        a.shell.dialogs.models.tpp.enable_adjacent = false;
        a.shell.dialogs.models.tpp.enable_keyframes = false;
    }
    click_dialog_button(&app, "OK");
    {
        let a = app.borrow();
        let ev0 = a
            .shell
            .doc
            .script()
            .events_section()
            .expect("events")
            .get_event(0)
            .expect("ev0");
        assert_eq!(ev0.start(), AssTime::from_cs(92));
        assert_eq!(a.shell.dialogs.open, None);
    }

    // 3. Resample Resolution (1280x720 -> 1920x1080)
    {
        let mut a = app.borrow_mut();
        a.shell.execute_command("tool/resample");
        a.shell.dialogs.models.resample.dest_x = 1920;
        a.shell.dialogs.models.resample.dest_y = 1080;
    }
    confirm_resample_using_playres(&app);
    {
        let a = app.borrow();
        let info = a.shell.doc.script().script_info().expect("info");
        assert_eq!(info.get("PlayResX"), Some("1920"));
        assert_eq!(info.get("PlayResY"), Some("1080"));
    }

    // 4. Script Properties
    {
        let mut a = app.borrow_mut();
        a.shell.execute_command("subtitle/properties");
        a.shell.dialogs.models.properties.title = "Updated Title".to_owned();
    }
    click_dialog_button(&app, "OK");
    {
        let a = app.borrow();
        assert_eq!(
            a.shell
                .doc
                .script()
                .script_info()
                .expect("info")
                .get("Title"),
            Some("Updated Title")
        );
    }

    // 5. Jump To (Time mode -> 6500 ms selects line 2 [600..800 cs])
    {
        let mut a = app.borrow_mut();
        if let Ok(tc) = Timecodes::from_cfr(24_000, 1_001) {
            a.shell.attach_video(tc, 1000, vec![0], 1920, 1080);
        }
        a.shell.execute_command("video/jump");
        a.shell.dialogs.models.jump_to.mode = JumpToMode::Time;
        a.shell.dialogs.models.jump_to.time_ms = 6500;
    }
    click_dialog_button(&app, "OK");
    {
        let a = app.borrow();
        assert_eq!(a.shell.audio.video_marker_ms, Some(6500));
        assert_eq!(a.shell.doc.active_line(), Some(2));
    }

    // 6. HLouis Select by Style dialog
    {
        let mut a = app.borrow_mut();
        a.shell.execute_command("hlouis/select_by_style_dialog");
        a.shell.dialogs.hlouis_selected_styles = vec!["Sign".to_owned()];
    }
    click_dialog_button(&app, "OK");
    {
        let a = app.borrow();
        assert_eq!(a.shell.doc.selection(), &[1]);
        assert_eq!(a.shell.grid.model.selected_indices(), vec![1]);
    }
}

#[test]
fn template_doctor_fix_one_applies_fix_and_updates_diagnostics() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    let mut bad_tpl = AssEvent::dialogue(AssTime::ZERO, AssTime::ZERO, r"{\pos($center,$middle)");
    bad_tpl.set_kind(ass_core::EventKind::Comment);
    bad_tpl.set_effect("template syl");
    sec.push_event(bad_tpl);

    let app = Rc::new(RefCell::new(EditorApp::new_without_demo_media(script)));
    {
        let mut a = app.borrow_mut();
        a.shell.execute_command("automation/template_doctor");
        assert_eq!(a.shell.dialogs.open, Some(ActiveDialog::TemplateDoctor));
    }
    let has_fix = app
        .borrow()
        .shell
        .dialogs
        .template_diags
        .iter()
        .any(|d| d.fix.is_some());
    assert!(has_fix, "expected at least one auto-fixable diagnostic");
    click_dialog_button(&app, "Fix");
    let a = app.borrow();
    assert!(a.shell.pending_error.is_none());
    let fixed_text = event_text(&a, 0);
    assert!(
        fixed_text.ends_with('}'),
        "Template Doctor Fix One should close the unclosed brace, got: {fixed_text}"
    );
}
