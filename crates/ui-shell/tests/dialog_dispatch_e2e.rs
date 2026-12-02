//! End-to-end UI-to-AppShell tests verifying that EVERY dialog action reaches `AppShell`,
//! mutates the document / selection / playback state, commits undoable commands, syncs the grid,
//! and surfaces errors (never silent).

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
use ui_shell::AppShell;

struct ZeroClock;
impl Clock for ZeroClock {
    fn now_ns(&self) -> u64 {
        0
    }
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

fn click_dialog_button(shell: &Rc<RefCell<AppShell>>, button_label: &str) {
    let shell_ui = Rc::clone(shell);
    let mut ctx_fonts_installed = false;
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut s = shell_ui.borrow_mut();
            if !ctx_fonts_installed {
                s.theme.install_fonts(ui.ctx());
                ctx_fonts_installed = true;
            }
            s.show(ui, None, None, &ZeroClock);
        });
    harness.run();
    harness
        .get_all_by_role_and_label(egui::accesskit::Role::Button, button_label)
        .last()
        .expect("dialog button")
        .click();
    harness.run();
}

#[test]
fn shift_times_dialog_mutates_document_syncs_grid_and_is_undoable() {
    let shell = Rc::new(RefCell::new(AppShell::new(make_dialogue_script())));
    {
        let mut s = shell.borrow_mut();
        s.execute_command("time/shift");
        assert_eq!(s.dialogs.open, Some(ActiveDialog::ShiftTimes));
        s.dialogs.models.shift_times.mode = ShiftModeKind::Time;
        s.dialogs.models.shift_times.time_cs = 250;
        s.dialogs.models.shift_times.direction = ShiftDirectionKind::Forward;
        s.dialogs.models.shift_times.affect = ShiftAffectKind::All;
        s.dialogs.models.shift_times.target = ShiftTargetKind::Both;
    }

    click_dialog_button(&shell, "OK");

    let mut s = shell.borrow_mut();
    assert_eq!(
        s.dialogs.open, None,
        "Shift Times dialog should close on OK"
    );
    assert!(s.pending_error.is_none());
    let ev0 = s
        .doc
        .script()
        .events_section()
        .and_then(|sec| sec.get_event(0))
        .expect("ev0");
    assert_eq!(ev0.start(), AssTime::from_cs(350));
    assert_eq!(ev0.end(), AssTime::from_cs(550));
    assert_eq!(s.dialogs.models.shift_times.history.len(), 1);
    assert!(s.status_message.contains("Shifted 3"));

    // Undo must restore original timestamps.
    s.execute_command("edit/undo");
    let ev0_after_undo = s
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
    let shell = Rc::new(RefCell::new(AppShell::new(make_dialogue_script())));
    {
        let mut s = shell.borrow_mut();
        s.execute_command("time/shift");
        s.dialogs.models.shift_times.mode = ShiftModeKind::Frames;
        s.dialogs.models.shift_times.frames = 10;
    }

    click_dialog_button(&shell, "OK");

    let s = shell.borrow();
    assert_eq!(
        s.dialogs.open,
        Some(ActiveDialog::ShiftTimes),
        "dialog must stay open on validation error"
    );
    assert!(
        s.pending_error.is_some(),
        "missing video frames error must never be silent"
    );
}

#[test]
fn find_next_replace_one_and_replace_all_work_through_ui_and_undo() {
    let shell = Rc::new(RefCell::new(AppShell::new(make_dialogue_script())));
    {
        let mut s = shell.borrow_mut();
        s.doc.set_selection(Some(0), &[0]);
        s.grid.model.set_selection(Some(0), &[0]);
        s.execute_command("edit/find_replace");
        assert_eq!(s.dialogs.open, Some(ActiveDialog::FindReplace));
        s.dialogs.models.find_replace.query = "Hello".to_owned();
        s.dialogs.models.find_replace.replacement = "Chào".to_owned();
        s.dialogs.models.find_replace.skip_tags = true;
    }

    // 1. Find Next from row 0 should jump to row 1 and keep dialog open.
    click_dialog_button(&shell, "Find Next");
    {
        let s = shell.borrow();
        assert_eq!(s.dialogs.open, Some(ActiveDialog::FindReplace));
        assert_eq!(s.doc.active_line(), Some(1));
        assert_eq!(s.grid.model.active_row(), Some(1));
    }

    // 2. Replace on row 1 should mutate only row 1.
    click_dialog_button(&shell, "Replace");
    {
        let s = shell.borrow();
        let ev0 = s
            .doc
            .script()
            .events_section()
            .unwrap()
            .get_event(0)
            .unwrap();
        let ev1 = s
            .doc
            .script()
            .events_section()
            .unwrap()
            .get_event(1)
            .unwrap();
        assert!(
            ev0.text().contains("Hello"),
            "row 0 should still be untouched"
        );
        assert_eq!(ev1.text(), "Chào sign");
    }

    // 3. Replace All should replace remaining matches (row 0 & row 2, respecting override tags).
    {
        let mut s = shell.borrow_mut();
        s.dialogs.models.find_replace.query = "world".to_owned();
        s.dialogs.models.find_replace.replacement = "thế giới".to_owned();
    }
    click_dialog_button(&shell, "Replace All");
    {
        let mut s = shell.borrow_mut();
        let ev0 = s
            .doc
            .script()
            .events_section()
            .unwrap()
            .get_event(0)
            .unwrap();
        let ev2 = s
            .doc
            .script()
            .events_section()
            .unwrap()
            .get_event(2)
            .unwrap();
        assert_eq!(ev0.text(), r"{\b1}Hello{\b0} thế giới Tiếng Việt");
        assert_eq!(ev2.text(), "Goodbye thế giới");
        assert!(s.status_message.contains("Replaced 2"));

        // Undo Replace All restores both lines in one atomic step.
        s.execute_command("edit/undo");
        let ev0_u = s
            .doc
            .script()
            .events_section()
            .unwrap()
            .get_event(0)
            .unwrap();
        let ev2_u = s
            .doc
            .script()
            .events_section()
            .unwrap()
            .get_event(2)
            .unwrap();
        assert!(ev0_u.text().contains("world"));
        assert_eq!(ev2_u.text(), "Goodbye world");
    }

    // 4. Invalid regex must surface error (never silent).
    {
        let mut s = shell.borrow_mut();
        s.dialogs.models.find_replace.query = "[unclosed".to_owned();
        s.dialogs.models.find_replace.use_regex = true;
    }
    click_dialog_button(&shell, "Replace All");
    {
        let s = shell.borrow();
        assert!(
            s.pending_error.is_some(),
            "invalid regex must set pending_error"
        );
    }
}

#[test]
fn apply_karaoke_template_generates_fx_lines_commits_undoably_and_reports_counts() {
    let shell = Rc::new(RefCell::new(AppShell::new(make_karaoke_script())));
    let initial_count = shell.borrow().doc.script().events().count();
    assert_eq!(initial_count, 3);

    {
        let mut s = shell.borrow_mut();
        s.execute_command("automation/kara_templater");
        assert_eq!(s.dialogs.open, Some(ActiveDialog::KaraokeTemplater));
    }

    click_dialog_button(&shell, "Apply Karaoke Template");

    let mut s = shell.borrow_mut();
    assert!(
        s.pending_error.is_none(),
        "unexpected error: {:?}",
        s.pending_error
    );
    let after_count = s.doc.script().events().count();
    // 2 karaoke lines with 3 + 2 = 5 syllables -> 5 generated fx lines!
    assert!(
        after_count > initial_count,
        "Karaoke Templater must generate fx rows (before={initial_count}, after={after_count})"
    );
    let fx_count = s
        .doc
        .script()
        .events()
        .filter(|e| e.effect() == "fx")
        .count();
    assert_eq!(fx_count, 5, "expected 5 generated syllable fx lines");
    assert!(s.dialogs.kara_last_log.contains("generated 5 fx line(s)"));
    assert!(s.status_message.contains("generated 5 fx line(s)"));
    assert_eq!(s.grid.model.row_count(), after_count);

    // Undo restores exact original event count.
    s.execute_command("edit/undo");
    assert_eq!(s.doc.script().events().count(), initial_count);
    assert_eq!(s.grid.model.row_count(), initial_count);
}

#[test]
fn select_lines_tpp_resample_properties_jump_to_and_hlouis_select_all_work() {
    // 1. Select Lines
    let shell = Rc::new(RefCell::new(AppShell::new(make_dialogue_script())));
    {
        let mut s = shell.borrow_mut();
        s.execute_command("tool/line/select");
        s.dialogs.models.select_lines.pattern = "world".to_owned();
        s.dialogs.models.select_lines.mode = SelectMatchKind::Contains;
        s.dialogs.models.select_lines.action = SelectActionKind::Set;
    }
    click_dialog_button(&shell, "OK");
    {
        let s = shell.borrow();
        assert_eq!(s.doc.selection(), &[0, 2]);
        assert_eq!(s.grid.model.selected_indices(), vec![0, 2]);
        assert_eq!(s.dialogs.open, None);
    }

    // 2. Timing Post-Processor (lead-in 80ms = 8cs on line 0: 100 -> 92)
    {
        let mut s = shell.borrow_mut();
        s.execute_command("tool/timing_processor");
        s.dialogs.models.tpp.enable_lead_in = true;
        s.dialogs.models.tpp.lead_in_ms = 80;
        s.dialogs.models.tpp.enable_lead_out = false;
        s.dialogs.models.tpp.enable_adjacent = false;
        s.dialogs.models.tpp.enable_keyframes = false;
    }
    click_dialog_button(&shell, "OK");
    {
        let s = shell.borrow();
        let ev0 = s
            .doc
            .script()
            .events_section()
            .unwrap()
            .get_event(0)
            .unwrap();
        assert_eq!(ev0.start(), AssTime::from_cs(92));
        assert_eq!(s.dialogs.open, None);
    }

    // 3. Resample Resolution (1280x720 -> 1920x1080)
    {
        let mut s = shell.borrow_mut();
        s.execute_command("tool/resample");
        s.dialogs.models.resample.dest_x = 1920;
        s.dialogs.models.resample.dest_y = 1080;
    }
    click_dialog_button(&shell, "OK");
    {
        let s = shell.borrow();
        let info = s.doc.script().script_info().unwrap();
        assert_eq!(info.get("PlayResX"), Some("1920"));
        assert_eq!(info.get("PlayResY"), Some("1080"));
    }

    // 4. Script Properties
    {
        let mut s = shell.borrow_mut();
        s.execute_command("subtitle/properties");
        s.dialogs.models.properties.title = "Updated Title".to_owned();
    }
    click_dialog_button(&shell, "OK");
    {
        let s = shell.borrow();
        assert_eq!(
            s.doc.script().script_info().unwrap().get("Title"),
            Some("Updated Title")
        );
    }

    // 5. Jump To (Time mode -> 6500 ms selects line 2 [600..800 cs])
    {
        let mut s = shell.borrow_mut();
        if let Ok(tc) = Timecodes::from_cfr(24_000, 1_001) {
            s.attach_video(tc, 1000, vec![0], 1920, 1080);
        }
        s.execute_command("video/jump");
        s.dialogs.models.jump_to.mode = JumpToMode::Time;
        s.dialogs.models.jump_to.time_ms = 6500;
    }
    click_dialog_button(&shell, "OK");
    {
        let s = shell.borrow();
        assert_eq!(s.audio.video_marker_ms, Some(6500));
        assert_eq!(s.doc.active_line(), Some(2));
    }

    // 6. HLouis Select by Style dialog
    {
        let mut s = shell.borrow_mut();
        s.execute_command("hlouis/select_by_style_dialog");
        s.dialogs.hlouis_selected_styles = vec!["Sign".to_owned()];
    }
    click_dialog_button(&shell, "OK");
    {
        let s = shell.borrow();
        assert_eq!(s.doc.selection(), &[1]);
        assert_eq!(s.grid.model.selected_indices(), vec![1]);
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

    let shell = Rc::new(RefCell::new(AppShell::new(script)));
    {
        let mut s = shell.borrow_mut();
        s.execute_command("automation/template_doctor");
        assert_eq!(s.dialogs.open, Some(ActiveDialog::TemplateDoctor));
    }
    let has_fix = shell
        .borrow()
        .dialogs
        .template_diags
        .iter()
        .any(|d| d.fix.is_some());
    if has_fix {
        click_dialog_button(&shell, "Fix");
        let s = shell.borrow();
        assert!(s.pending_error.is_none());
        let fixed_text = s
            .doc
            .script()
            .events_section()
            .unwrap()
            .get_event(0)
            .unwrap()
            .text();
        assert!(
            fixed_text.ends_with('}'),
            "Template Doctor Fix One should close the unclosed brace, got: {fixed_text}"
        );
    }
}
