//! Wave 24 `W24-HOST` integration regression tests for `app-core`.

use app_core::{
    AppError, EditorApp,
    dialogs_extra_bridge::apply_paste_over,
    media::{AudioProvider, MediaEvent, VideoMeta},
};
use ass_core::{AssEvent, AssStyle, AssTime, ScriptFile, serialize_ass};
use audio_peaks::PeakBucket;
use dialogs_model::JumpToMode;
use edit_ops::PasteOverMask;
use egui_kittest::{Harness, kittest::Queryable};
use i18n_catalog::Locale;
use keyframes::Timecodes;
use log_window::LogLevel;
use playback::Clock;
use second_sub::{EditTarget, SecondSubFormat, SecondSubMode};
use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use ui_dialogs::ActiveDialog;
use ui_shell::file_menu_state::UnsavedPendingAction;

struct FixedClock(u64);
impl Clock for FixedClock {
    fn now_ns(&self) -> u64 {
        self.0
    }
}

fn script_with_styles_and_rows(styles: &[&str], rows: &[(u32, u32, &str, &str)]) -> ScriptFile {
    let mut script = ScriptFile::new_default();
    {
        let ss = script.ensure_styles_section_mut();
        for name in styles {
            if !ss.styles().any(|s| s.name() == *name) {
                let mut st = AssStyle::default();
                st.set_name(*name);
                let idx = ss.style_count();
                ss.insert_style(idx, st);
            }
        }
    }
    let es = script.ensure_events_section_mut();
    for &(s, e, style, text) in rows {
        let mut ev = AssEvent::dialogue(AssTime::from_cs(s), AssTime::from_cs(e), text);
        ev.set_style_str(style);
        es.push_event(ev);
    }
    script
}

fn apply_quick_filter(app: &mut EditorApp, query: &str) {
    app.shell.grid.filter.open = true;
    query.clone_into(&mut app.shell.grid.filter.text);
    app.shell.grid.apply_quick_filter(app.shell.doc.script());
    app.shell.prune_and_sync_selection_to_visible();
}

fn select_focused_text_range(ctx: &egui::Context, len: usize) {
    let Some(id) = ctx.memory(egui::Memory::focused) else {
        return;
    };
    if let Some(mut state) = egui::TextEdit::load_state(ctx, id) {
        state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::two(
                egui::text::CCursor::new(0),
                egui::text::CCursor::new(len),
            )));
        state.store(ctx, id);
    }
}

fn stage_dirty_start_frame_edit(
    app: &Rc<RefCell<EditorApp>>,
    target_second: bool,
    frame_text: &str,
) {
    {
        let mut a = app.borrow_mut();
        if a.shell.playback.is_none() {
            let tc = Timecodes::from_cfr(25, 1).expect("25fps");
            a.shell.attach_video(tc, 1000, vec![0], 1280, 720);
        }
        a.shell.editbox.frame_mode = true;
    }
    let app_ui = Rc::clone(app);
    let mut harness = Harness::builder()
        .with_size(egui::vec2(1200.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut a = app_ui.borrow_mut();
            let tc_opt = a.shell.playback.as_ref().map(|pb| pb.timecodes().clone());
            let pal = a.shell.theme.palette().clone();
            let cat = a.shell.catalog.clone();
            if target_second {
                let app_ref = &mut *a;
                let Some(ref mut sec) = app_ref.second_sub else {
                    return;
                };
                let _ = ui_editbox::show_edit_box(
                    ui,
                    &mut sec.doc,
                    &mut app_ref.shell.editbox,
                    tc_opt.as_ref(),
                    &pal,
                    &cat,
                );
            } else {
                let shell = &mut a.shell;
                let _ = ui_editbox::show_edit_box(
                    ui,
                    &mut shell.doc,
                    &mut shell.editbox,
                    tc_opt.as_ref(),
                    &pal,
                    &cat,
                );
            }
        });
    harness.run();
    harness.get_by_label("Start").click();
    harness.run();
    select_focused_text_range(&harness.ctx, 16);
    harness.get_by_label("Start").type_text(frame_text);
    harness.run();
}

fn run_one_app_frame(app: &Rc<RefCell<EditorApp>>) {
    let app_ui = Rc::clone(app);
    let mut harness = Harness::builder()
        .with_size(egui::vec2(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let clock = FixedClock(2_000_000_000);
            app_ui.borrow_mut().show(ui, &clock);
        });
    harness.run();
}

#[test]
fn w24_1_quick_filter_zero_visible_rows_guards_all_row_commands() {
    let script = script_with_styles_and_rows(
        &["Default", "Sign"],
        &[
            (100, 300, "Default", "Alpha line"),
            (400, 600, "Sign", "Beta line"),
        ],
    );
    let mut app = EditorApp::new_without_demo_media(script);
    app.select_line(0);
    app.clipboard = "Dialogue: 0,0:00:08.00,0:00:09.00,Default,,0,0,0,,Clipped\n".to_owned();
    apply_quick_filter(&mut app, "NO_MATCH_AT_ALL");
    assert_eq!(app.shell.grid.model.visible_row_count(), 0);

    let before_snapshot = serialize_ass(app.shell.doc.script());
    for cmd in [
        "subtitle/insert/before",
        "subtitle/insert/after",
        "subtitle/insert/after/smart",
        "edit/line/duplicate",
        "edit/line/paste",
        "edit/line/paste/over",
        "edit/line/split/estimate",
        "edit/line/split/preserve",
        "edit/line/split/by_newline",
        "edit/line/split/by_karaoke",
        "edit/line/join/concatenate",
        "edit/line/recombine",
        "edit/line/comment/toggle",
        "hlouis/select_by_style",
        "time/continuous/start",
    ] {
        app.shell.status_message.clear();
        app.execute_command(cmd)
            .unwrap_or_else(|e| panic!("command {cmd} errored: {e}"));
        assert_eq!(
            serialize_ass(app.shell.doc.script()),
            before_snapshot,
            "command {cmd} must not mutate hidden rows when Quick Filter has 0 visible rows"
        );
        assert!(
            app.shell.status_message.contains("Quick Filter")
                || app.shell.status_message.contains("visible"),
            "command {cmd} must emit localized filter-empty status, got: {:?}",
            app.shell.status_message
        );
    }
    assert!(
        app.shell.dialogs.open.is_none(),
        "edit/line/paste/over must not open PasteOver when 0 rows are visible"
    );

    // Direct apply_paste_over must also refuse cleanly on 0 visible rows.
    app.shell.status_message.clear();
    apply_paste_over(
        &mut app,
        PasteOverMask {
            text: true,
            ..Default::default()
        },
    )
    .expect("apply_paste_over guard");
    assert_eq!(serialize_ass(app.shell.doc.script()), before_snapshot);
    assert_ne!(app.shell.status_message, "");
}

#[test]
fn w24_2_paste_over_filtered_skips_hidden_rows_and_flushes_editbox() {
    let script = script_with_styles_and_rows(
        &["Default"],
        &[
            (100, 200, "Default", "KEEP one"),
            (200, 300, "Default", "HIDDEN middle"),
            (300, 400, "Default", "KEEP two"),
        ],
    );
    let app = Rc::new(RefCell::new(EditorApp::new_without_demo_media(script)));
    {
        let mut a = app.borrow_mut();
        apply_quick_filter(&mut a, "KEEP");
        assert_eq!(a.shell.grid.model.visible_slice(), Some(&[0usize, 2][..]));
        a.select_line(0);
    }

    // Put a dirty EditBox frame-mode time edit on row 0 first (W24 #7): apply_paste_over must flush it.
    // At 25fps, Start frame 38 => 150cs (1.50s, Start midpoint between frame 37=1480ms and 38=1520ms).
    stage_dirty_start_frame_edit(&app, false, "38");
    {
        let mut a = app.borrow_mut();
        assert!(a.shell.editbox.has_pending_time_edit());
        let expected_start_cs = a
            .shell
            .playback
            .as_ref()
            .unwrap()
            .timecodes()
            .frame_to_time_cs(38, keyframes::TimeType::Start);
        // Clipboard has 2 lines; with single-row selection on row 0, broadcast must hit visible rows
        // [0, 2] and leave hidden row 1 untouched!
        a.clipboard = concat!(
            "Dialogue: 0,0:00:05.00,0:00:06.00,Default,,0,0,0,,Pasted A\n",
            "Dialogue: 0,0:00:07.00,0:00:08.00,Default,,0,0,0,,Pasted B\n"
        )
        .to_owned();
        apply_paste_over(
            &mut a,
            PasteOverMask {
                text: true,
                ..Default::default()
            },
        )
        .expect("filtered paste over");

        let evs: Vec<_> = a.shell.doc.script().events().collect();
        assert_eq!(
            evs[0].start(),
            AssTime::from_cs(expected_start_cs),
            "dirty time edit flushed"
        );
        assert_eq!(evs[0].text(), "Pasted A");
        assert_eq!(
            evs[1].text(),
            "HIDDEN middle",
            "hidden filtered-out row 1 must NOT be overwritten by Paste Over"
        );
        assert_eq!(evs[2].text(), "Pasted B");
    }
}

#[test]
fn w24_h3_filter_scoped_assistants_select_by_style_and_clean_whitespace() {
    let script = script_with_styles_and_rows(
        &["Default", "Sign"],
        &[
            (100, 200, "Default", "  KEEP   one  "),
            (200, 300, "Default", "  HIDDEN   two  "),
            (300, 400, "Default", "  KEEP   three  "),
        ],
    );
    let mut app = EditorApp::new_without_demo_media(script);
    apply_quick_filter(&mut app, "KEEP");
    assert_eq!(app.shell.grid.model.visible_slice(), Some(&[0usize, 2][..]));

    // 1. hlouis/select_by_style must only select visible rows and report visible count (2, not 3).
    app.select_line(0);
    app.execute_command("hlouis/select_by_style")
        .expect("select by style");
    assert_eq!(app.shell.doc.selection(), &[0, 2]);
    assert!(
        app.shell.status_message.contains('2') && !app.shell.status_message.contains('3'),
        "filtered select_by_style status must reflect visible count (2), got: {:?}",
        app.shell.status_message
    );

    // 2. dialog/hlouis_clean/apply must only clean visible rows (hidden row 1 keeps spaces).
    app.shell.doc.set_selection(None, &[]);
    app.shell.dialogs.hlouis_clean_opts.selected_only = false;
    app.shell.dialogs.hlouis_clean_opts.collapse_internal_spaces = true;
    app.execute_command("dialog/hlouis_clean/apply")
        .expect("clean whitespace apply");
    let evs: Vec<_> = app.shell.doc.script().events().collect();
    assert_eq!(evs[0].text(), "KEEP one");
    assert_eq!(
        evs[1].text(),
        "  HIDDEN   two  ",
        "hidden row 1 must not be modified by Clean Text & Punctuation"
    );
    assert_eq!(evs[2].text(), "KEEP three");

    // 3. Translation Assistant Ctrl+Del on visible row 0 must land on next visible row (2 -> now 1),
    // never on hidden row (1 -> now 0)!
    app.select_line(0);
    app.shell.dialogs.open = Some(ActiveDialog::TranslationAssistant);
    app.shell.sync_translation_assistant_from_doc(true);
    app.execute_command("dialog/translation/delete")
        .expect("translation delete");
    assert_eq!(
        app.shell.doc.active_line(),
        Some(1),
        "after deleting visible row 0, active row must be remaining visible KEEP row (index 1), not hidden row 0"
    );
    let remaining_active = app
        .shell
        .doc
        .script()
        .events_section()
        .and_then(|s| s.get_event(1))
        .expect("remaining KEEP row");
    assert_eq!(remaining_active.text(), "KEEP three");
}

#[test]
fn w24_h4_hlouis_clean_whitespace_opens_dialog_without_mutating() {
    let script =
        script_with_styles_and_rows(&["Default"], &[(100, 200, "Default", "  Hi   all  ")]);
    let mut app = EditorApp::new_without_demo_media(script);
    app.shell.dialogs.hlouis_clean_opts.collapse_internal_spaces = true;
    app.execute_command("hlouis/clean_whitespace")
        .expect("hlouis/clean_whitespace");
    assert_eq!(
        app.shell.dialogs.open,
        Some(ActiveDialog::HlouisCleanWhitespace),
        "hlouis/clean_whitespace must open ActiveDialog::HlouisCleanWhitespace"
    );
    assert_eq!(
        app.shell.doc.script().events().next().expect("ev").text(),
        "  Hi   all  ",
        "opening dialog must not mutate script until Apply"
    );
}

#[test]
fn w24_s5_styling_assistant_rejects_unknown_style() {
    let script = script_with_styles_and_rows(
        &["Default", "Sign"],
        &[
            (100, 200, "Default", "Row 0"),
            (200, 300, "Default", "Row 1"),
        ],
    );
    let mut app = EditorApp::new_without_demo_media(script);
    app.select_line(0);
    app.shell.dialogs.open = Some(ActiveDialog::StylingAssistant);
    app.shell.sync_styling_assistant_from_doc(true);
    app.shell.dialogs.styling_assistant.set_style_buf = "NoSuchStyle".to_owned();

    app.execute_command("dialog/styling/apply")
        .expect("styling apply returns Ok with inline error");

    assert_eq!(
        app.shell.doc.script().events().next().expect("ev0").style(),
        "Default",
        "unknown style must not be applied"
    );
    assert_eq!(
        app.shell.doc.active_line(),
        Some(0),
        "must not advance to next row when style is invalid"
    );
    assert!(
        app.shell
            .dialogs
            .styling_assistant
            .error_message
            .as_deref()
            .is_some_and(|m| m.contains("NoSuchStyle")),
        "inline error message must identify unknown style, got: {:?}",
        app.shell.dialogs.styling_assistant.error_message
    );

    // Valid style succeeds and clears error_message.
    app.shell.dialogs.styling_assistant.set_style_buf = "Sign".to_owned();
    app.execute_command("dialog/styling/apply")
        .expect("valid style apply");
    assert_eq!(
        app.shell.doc.script().events().next().expect("ev0").style(),
        "Sign"
    );
    assert!(app.shell.dialogs.styling_assistant.error_message.is_none());
    assert_eq!(app.shell.doc.active_line(), Some(1));
}

#[test]
fn w24_c3_e1_mode_b_select_line_syncs_and_marks_unmapped() {
    let main = script_with_styles_and_rows(
        &["Default"],
        &[
            (100, 200, "Default", "Main 0"),
            (500, 600, "Default", "Main 1"),
            (9000, 9100, "Default", "Main unmapped far away"),
        ],
    );
    let sec = script_with_styles_and_rows(
        &["Default"],
        &[
            (100, 200, "Default", "Sec 0"),
            (500, 600, "Default", "Sec 1"),
        ],
    );
    let mut app = EditorApp::new_without_demo_media(main);
    app.set_second_subtitle_mode(SecondSubMode::Editable);
    app.open_second_subtitle_script(sec, None, SecondSubFormat::Ass);
    app.select_line(0);
    app.set_second_subtitle_edit_target(EditTarget::Second);
    assert!(!app.shell.editbox.target_row_unmapped);
    assert_eq!(app.second_sub.as_ref().unwrap().doc.active_line(), Some(0));

    // Selecting main row 1 syncs sec.doc active line to 1.
    app.select_line(1);
    assert!(!app.shell.editbox.target_row_unmapped);
    assert_eq!(app.second_sub.as_ref().unwrap().doc.active_line(), Some(1));

    // Selecting unmapped main row 2 must mark EditBox unmapped (disabled/cleared).
    app.select_line(2);
    assert!(
        app.shell.editbox.target_row_unmapped,
        "Mode B on unmapped Main row must set editbox.target_row_unmapped = true"
    );

    // Switching back to Main clears target_row_unmapped.
    app.set_second_subtitle_edit_target(EditTarget::Main);
    assert!(!app.shell.editbox.target_row_unmapped);
}

fn make_second_sub_pair_app() -> EditorApp {
    let main = script_with_styles_and_rows(
        &["Default"],
        &[
            (100, 200, "Default", "Main zero words"),
            (400, 500, "Default", "Main one words"),
        ],
    );
    let sec = script_with_styles_and_rows(
        &["Default"],
        &[
            (110, 220, "Default", "Sec zero text"),
            (410, 520, "Default", "Sec one text"),
        ],
    );
    let mut app = EditorApp::new_without_demo_media(main);
    app.set_second_subtitle_mode(SecondSubMode::Editable);
    app.open_second_subtitle_script(sec, None, SecondSubFormat::Ass);
    app.shell.doc.set_selection(Some(0), &[0, 1]);
    app.shell.grid.model.set_selection(Some(0), &[0, 1]);
    app
}

#[test]
fn w24_h6_second_sub_multi_row_alt_shift_1_and_2() {
    let mut app = make_second_sub_pair_app();

    // 1. Multi-row Alt+Shift+1 (Copy Text from Second Subtitles).
    app.execute_command("subtitle/second/copy_text")
        .expect("copy_text multi");
    let main_texts: Vec<_> = app
        .shell
        .doc
        .script()
        .events()
        .map(|e| e.text().to_owned())
        .collect();
    assert_eq!(main_texts, vec!["Sec zero text", "Sec one text"]);
    app.execute_command("edit/undo").expect("undo copy_text");
    assert_eq!(
        app.shell.doc.script().events().nth(1).unwrap().text(),
        "Main one words"
    );

    // 2. Multi-row Alt+Shift+2 (Use Second Timing on Main).
    app.shell.doc.set_selection(Some(0), &[0, 1]);
    app.execute_command("subtitle/second/use_second_timing")
        .expect("use_second_timing multi");
    let main_starts: Vec<_> = app
        .shell
        .doc
        .script()
        .events()
        .map(|e| e.start().as_cs())
        .collect();
    assert_eq!(main_starts, vec![110, 410]);
    app.execute_command("edit/undo")
        .expect("undo use_second_timing");
    let undone_starts: Vec<_> = app
        .shell
        .doc
        .script()
        .events()
        .map(|e| e.start().as_cs())
        .collect();
    assert_eq!(undone_starts, vec![100, 400]);
}

#[test]
fn w24_s4_second_sub_multi_row_alt_shift_3_reversible_undo() {
    let mut app = make_second_sub_pair_app();
    let sec_starts = |a: &EditorApp| -> Vec<u32> {
        a.second_sub
            .as_ref()
            .unwrap()
            .doc
            .script()
            .events()
            .map(|e| e.start().as_cs())
            .collect()
    };

    // Multi-row Alt+Shift+3 (Apply Main Timing to Second) while EditTarget::Main,
    // followed by reversible Ctrl+Z / Ctrl+Y!
    app.execute_command("subtitle/second/use_main_timing")
        .expect("use_main_timing multi");
    assert_eq!(sec_starts(&app), vec![100, 400]);
    assert!(app.shell.file_menu.second_sub_dirty);
    assert!(app.shell.cross_doc_undo_desc.is_some());

    // Ctrl+Z from Main target must undo the Alt+Shift+3 commit on sec.doc!
    app.execute_command("edit/undo")
        .expect("cross-doc undo Alt+Shift+3");
    assert_eq!(sec_starts(&app), vec![110, 410]);
    assert!(app.shell.cross_doc_redo_desc.is_some());

    // Ctrl+Y redoes it cleanly.
    app.execute_command("edit/redo")
        .expect("cross-doc redo Alt+Shift+3");
    assert_eq!(sec_starts(&app), vec![100, 400]);
}

#[test]
fn w24_h6_split_estimate_ignores_second_sub_editbox_cursor() {
    let main =
        script_with_styles_and_rows(&["Default"], &[(100, 200, "Default", "Main zero words")]);
    let sec = script_with_styles_and_rows(&["Default"], &[(100, 200, "Default", "Sec zero text")]);
    let mut app = EditorApp::new_without_demo_media(main);
    app.set_second_subtitle_mode(SecondSubMode::Editable);
    app.open_second_subtitle_script(sec, None, SecondSubFormat::Ass);
    app.select_line(0);
    app.set_second_subtitle_edit_target(EditTarget::Second);
    app.shell.editbox.set_cursor_char_index(Some(1));
    app.execute_command("edit/line/split/estimate")
        .expect("split estimate");
    let ev0_text = app.shell.doc.script().events().next().unwrap().text();
    assert_ne!(
        ev0_text, "M",
        "split/estimate must ignore SecondSub caret (index 1) and split Main line at midpoint, got: {ev0_text:?}"
    );
}

#[test]
fn w24_c4_h2_7_16_flush_before_undo_redo_dialogs_second_sort_and_clear_pending_flags() {
    let script =
        script_with_styles_and_rows(&["Default"], &[(100, 300, "Default", "Original line")]);
    let app = Rc::new(RefCell::new(EditorApp::new_without_demo_media(script)));
    {
        let mut a = app.borrow_mut();
        a.select_line(0);
        a.shell.editbox.refresh_original_snapshot("Original line");
    }

    // Simulate uncommitted EditBox start time edit, then Ctrl+Z:
    // must flush first, undo back to 100cs, clear dirty_time_field, and NOT re-commit!
    stage_dirty_start_frame_edit(&app, false, "125");
    {
        let mut a = app.borrow_mut();
        assert!(a.shell.editbox.has_pending_time_edit());
        a.execute_command("edit/undo").expect("undo dirty time");
        assert_eq!(
            a.shell.doc.script().events().next().unwrap().start(),
            AssTime::from_cs(100),
            "Ctrl+Z with dirty time field must revert back to original 100cs"
        );
        assert!(
            !a.shell.editbox.has_pending_time_edit(),
            "Undo must clear pending dirty_time_field so stale timestamp cannot re-commit"
        );
        // Next command must NOT re-commit 500cs!
        a.execute_command("edit/line/comment/toggle")
            .expect("next command");
        assert_eq!(
            a.shell.doc.script().events().next().unwrap().start(),
            AssTime::from_cs(100)
        );
        a.execute_command("edit/undo").expect("undo comment");

        // #E3: Show Original snapshot must refresh on Undo!
        a.shell.editbox.show_original = true;
        a.shell
            .doc
            .amend_text(0, "typing", "Edited text")
            .expect("amend");
        a.shell.doc.flush_amend().expect("flush");
        a.shell.editbox.refresh_original_snapshot("Edited text");
        a.execute_command("edit/undo").expect("undo text");
        assert_eq!(
            a.shell.editbox.original_snapshot, "Original line",
            "Show Original snapshot must refresh to reverted line text on Undo"
        );
    }

    // [H2] Dirty time edit must flush before dialog command execution (`dialog/shift_times/apply`).
    stage_dirty_start_frame_edit(&app, false, "50");
    {
        let mut a = app.borrow_mut();
        assert!(a.shell.editbox.has_pending_time_edit());
        let expected_before_shift = a
            .shell
            .playback
            .as_ref()
            .unwrap()
            .timecodes()
            .frame_to_time_cs(50, keyframes::TimeType::Start);
        a.shell.dialogs.models.shift_times.time_cs = 100;
        a.shell.dialogs.models.shift_times.direction = dialogs_model::ShiftDirectionKind::Forward;
        a.execute_command("dialog/shift_times/apply")
            .expect("shift times");
        assert_eq!(
            a.shell.doc.script().events().next().unwrap().start(),
            AssTime::from_cs(expected_before_shift + 100),
            "dirty time must flush before Shift Times (+100cs)"
        );

        // [H2] Dirty SecondSub EditBox time edit must flush before SecondSub sort!
        let sec = script_with_styles_and_rows(
            &["Default"],
            &[
                (100, 200, "Default", "Sec A"),
                (300, 400, "Default", "Sec B"),
            ],
        );
        a.set_second_subtitle_mode(SecondSubMode::Editable);
        a.open_second_subtitle_script(sec, None, SecondSubFormat::Ass);
        a.set_second_subtitle_edit_target(EditTarget::Second);
        if let Some(ref mut s) = a.second_sub {
            s.doc.set_selection(Some(0), &[0]);
        }
    }
    stage_dirty_start_frame_edit(&app, true, "225");
    {
        let mut a = app.borrow_mut();
        assert!(a.shell.editbox.has_pending_time_edit());
        a.shell.second_sub_ui.pending_second_sort = Some((edit_ops::SortKey::Start, false, false));
    }
    run_one_app_frame(&app);
    {
        let a = app.borrow();
        let sec_texts: Vec<_> = a
            .second_sub
            .as_ref()
            .unwrap()
            .doc
            .script()
            .events()
            .map(|e| e.text().to_owned())
            .collect();
        assert_eq!(
            sec_texts,
            vec!["Sec B", "Sec A"],
            "dirty SecondSub start time (900cs) must flush before sorting so Sec A moves after Sec B"
        );
    }
}

#[test]
fn w24_8_refresh_clipboard_accepts_empty_and_whitespace_from_os() {
    let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
    app.clipboard = "Dialogue: 0,0:00:05.00,0:00:06.00,Default,,0,0,0,,Stale Internal".to_owned();
    app.set_clipboard_reader(|| Some(String::new()));
    app.select_line(0);
    app.execute_command("edit/line/paste")
        .expect("paste with empty OS clipboard");
    assert_eq!(
        app.shell.doc.script().events().count(),
        1,
        "empty OS clipboard Some(\"\") must overwrite stale internal clipboard, not paste stale text"
    );
    assert_eq!(app.shell.clipboard_preview_lines, 0);

    // Whitespace-only OS clipboard must also clear stale internal clipboard.
    app.clipboard = "Dialogue: 0,0:00:05.00,0:00:06.00,Default,,0,0,0,,Stale Internal 2".to_owned();
    app.set_clipboard_reader(|| Some("   \t\n ".to_owned()));
    app.execute_command("edit/line/paste")
        .expect("paste with whitespace OS clipboard");
    assert_eq!(app.shell.doc.script().events().count(), 1);
    assert_eq!(app.shell.clipboard_preview_lines, 0);
}

#[test]
fn w24_10_edit_revert_dirty_prompts_and_preserves_second_sub() {
    let dir = tempfile::tempdir().expect("tempdir");
    let main_path = dir.path().join("revert_main.ass");
    let main_script =
        script_with_styles_and_rows(&["Default"], &[(100, 200, "Default", "Disk original")]);
    std::fs::write(&main_path, serialize_ass(&main_script)).expect("write main");

    let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
    app.autosave_cfg.autosave_dir = dir.path().join("autosave");
    app.open_file(&main_path).expect("open");
    app.shell
        .doc
        .amend_text(0, "typing", "Dirty edited text")
        .expect("amend");
    app.shell.doc.flush_amend().expect("flush");
    assert!(app.shell.doc.is_dirty());

    // Invoking edit/revert through UI shell when dirty must open UnsavedChangesPrompt!
    app.shell.execute_command("edit/revert");
    assert_eq!(
        app.shell.dialogs.open,
        Some(ActiveDialog::UnsavedChangesPrompt),
        "dirty edit/revert must prompt for unsaved changes"
    );
    assert_eq!(
        app.shell.file_menu.pending_unsaved_action,
        Some(UnsavedPendingAction::Revert)
    );
    assert_eq!(
        app.shell.doc.script().events().next().unwrap().text(),
        "Dirty edited text",
        "must not reload before confirmation"
    );

    // Confirming reload via edit/revert_confirmed reloads disk content & refreshes original snapshot.
    app.shell.editbox.show_original = true;
    app.shell
        .editbox
        .refresh_original_snapshot("Dirty edited text");
    app.execute_command("edit/revert_confirmed")
        .expect("confirmed revert");
    assert!(!app.shell.doc.is_dirty());
    assert_eq!(
        app.shell.doc.script().events().next().unwrap().text(),
        "Disk original"
    );
    assert_eq!(app.shell.editbox.original_snapshot, "Disk original");
}

#[test]
fn w24_m3_apply_select_lines_invalidates_editbox_and_syncs_audio() {
    let script = script_with_styles_and_rows(
        &["Default"],
        &[
            (100, 200, "Default", "First line"),
            (500, 800, "Default", "Target match"),
        ],
    );
    let mut app = EditorApp::new_without_demo_media(script);
    app.select_line(0);
    app.shell.editbox.sync_active_line(&app.shell.doc, None);
    assert_eq!(app.shell.editbox.active_line, Some(0));

    let opts = ass_tools::SelectLinesOptions {
        pattern: "Target",
        mode: ass_tools::MatchMode::Contains,
        case_sensitive: false,
        field: ass_tools::SelectField::Text,
        action: ass_tools::SelectionAction::Set,
        match_dialogue: true,
        match_comments: true,
        invert: false,
    };
    let n = app.apply_select_lines(opts).expect("select lines");
    assert_eq!(n, 1);
    assert_eq!(app.shell.doc.active_line(), Some(1));
    assert_eq!(
        app.shell.audio.active_selection.start_ms, 5000,
        "apply_select_lines must sync audio selection to newly active row 1"
    );
    assert_eq!(app.shell.audio.active_selection.end_ms, 8000);
    app.shell.editbox.sync_active_line(&app.shell.doc, None);
    assert_eq!(app.shell.editbox.active_line, Some(1));
    assert_eq!(app.shell.editbox.text_buf, "Target match");
}

#[test]
fn w24_n6_n7_properties_collisions_and_jump_to_respects_autoscroll_off() {
    let script = script_with_styles_and_rows(
        &["Default"],
        &[
            (0, 100, "Default", "Line 0"),
            (200, 400, "Default", "Line 1"),
        ],
    );
    let mut app = EditorApp::new_without_demo_media(script);

    // #N6: Script Properties Collisions round-trip.
    app.shell.dialogs.properties_extra.collisions = Some(script_props::Collisions::Reverse);
    app.execute_command("dialog/properties/apply")
        .expect("apply properties");
    let props = script_props::ScriptProperties::from_script(app.shell.doc.script());
    assert_eq!(props.collisions, Some(script_props::Collisions::Reverse));

    // #N7: Jump To respects auto_scroll_video == false.
    let tc = Timecodes::from_cfr(25, 1).expect("25fps");
    app.shell.attach_video(tc, 250, vec![0], 1280, 720);
    app.select_line(0);
    app.shell.video.auto_scroll_video = false;
    app.shell.dialogs.models.jump_to.mode = JumpToMode::Time;
    app.shell.dialogs.models.jump_to.time_ms = 2500;
    app.execute_command("dialog/jump_to/apply")
        .expect("jump to with autoscroll off");
    assert_eq!(
        app.shell.doc.active_line(),
        Some(0),
        "Jump To must NOT change Grid selection when auto_scroll_video is OFF"
    );
    assert_eq!(app.shell.audio.video_marker_ms, Some(2500));

    // Turning auto_scroll_video back ON selects matching row 1.
    app.shell.video.auto_scroll_video = true;
    app.execute_command("dialog/jump_to/apply")
        .expect("jump to with autoscroll on");
    assert_eq!(app.shell.doc.active_line(), Some(1));
}

#[test]
fn w24_l1_l7_s6_n8_vi_undo_status_dummy_video_and_singular_replace() {
    let script = script_with_styles_and_rows(
        &["Default"],
        &[
            (100, 200, "Default", "foo bar"),
            (200, 300, "Default", "baz qux"),
        ],
    );
    let mut app = EditorApp::new_without_demo_media(script);

    // #L7: Singular "Replaced 1 occurrence." vs plural "Replaced 2 occurrences.".
    app.shell.dialogs.models.find_replace.query = "foo".to_owned();
    app.shell.dialogs.models.find_replace.replacement = "baz".to_owned();
    app.execute_command("dialog/find/replace_all")
        .expect("replace 1");
    assert_eq!(
        app.shell.status_message, "Replaced 1 occurrence.",
        "single replacement must use singular grammar"
    );
    app.shell.dialogs.models.find_replace.query = "baz".to_owned();
    app.shell.dialogs.models.find_replace.replacement = "quux".to_owned();
    app.execute_command("dialog/find/replace_all")
        .expect("replace 2");
    assert_eq!(app.shell.status_message, "Replaced 2 occurrences.");

    // Switch to Vietnamese (vi_VN) for #L1 / #S6 / #N8.
    app.shell.set_locale(Locale::Vi);
    app.execute_command("edit/undo").expect("undo vi");
    assert!(
        !app.shell.status_message.contains("find and replace"),
        "VI undo status must localize description, got: {:?}",
        app.shell.status_message
    );
    assert!(
        app.shell.status_message.contains("tìm và thay thế"),
        "VI undo status must contain localized description, got: {:?}",
        app.shell.status_message
    );

    // #N8: Dummy video status in vi_VN must be localized (no raw "Dummy video:").
    app.open_dummy_video(ui_dialogs_extra::DummyVideoConfig::default());
    assert!(
        !app.shell.status_message.starts_with("Dummy video:"),
        "VI Dummy video status must be localized, got: {:?}",
        app.shell.status_message
    );
    assert!(
        app.shell.status_message.contains("Video giả"),
        "VI Dummy video status expected 'Video giả', got: {:?}",
        app.shell.status_message
    );
}

struct FailingAudioProvider {
    emitted: bool,
}
impl AudioProvider for FailingAudioProvider {
    fn duration_ms(&self) -> i64 {
        0
    }
    fn sample_rate(&self) -> u32 {
        48_000
    }
    fn channels(&self) -> u16 {
        2
    }
    fn read_mono_i16(&self, _start_sample: usize, _count: usize, _out: &mut Vec<i16>) {}
    fn query_peaks_into(
        &self,
        _start_ms: i64,
        _end_ms: i64,
        _width_px: usize,
        _out: &mut Vec<PeakBucket>,
    ) {
    }
    fn poll(&mut self, out: &mut Vec<MediaEvent>) {
        if !self.emitted {
            self.emitted = true;
            out.push(MediaEvent::Error("BestSource audio open failed".to_owned()));
            out.push(MediaEvent::Error("BestSource audio open failed".to_owned()));
        }
    }
}

#[test]
fn w24_live_13_14_15_17_19_20_host_backlog() {
    let dir = tempfile::tempdir().expect("tempdir");

    // LIVE-QA #15: Split Lines (by karaoke) updates status bar.
    let kara_script =
        script_with_styles_and_rows(&["Default"], &[(100, 300, "Default", r"{\k50}Hel{\k50}lo")]);
    let app = Rc::new(RefCell::new(EditorApp::new_without_demo_media(kara_script)));
    {
        let mut a = app.borrow_mut();
        a.select_line(0);
        a.shell.status_message.clear();
        a.execute_command("edit/line/split/by_karaoke")
            .expect("split by karaoke");
        assert!(
            !a.shell.status_message.is_empty(),
            "edit/line/split/by_karaoke must update status bar"
        );

        // LIVE-QA #13: Template Doctor Fix all safe updates status bar.
        a.shell.status_message.clear();
        a.execute_command("dialog/template_doctor/fix_all_safe")
            .expect("template doctor fix all safe");
        assert!(
            a.shell.status_message.contains("Template Doctor"),
            "Template Doctor Fix all safe must update status bar, got: {:?}",
            a.shell.status_message
        );

        // LIVE-QA #14: Automation Manager reload reports I/O error instead of fake "Reloaded N script(s)".
        let bad_file = dir.path().join("not_a_dir.txt");
        std::fs::write(&bad_file, "x").expect("write file");
        a.shell.settings.automation.autoload_dirs = vec![bad_file.to_string_lossy().into_owned()];
        let reload_res = a.execute_command("automation/reload");
        let status_or_err = match &reload_res {
            Ok(()) => a.shell.status_message.clone(),
            Err(AppError::Edit(m)) => m.clone(),
            Err(other) => other.to_string(),
        };
        assert!(
            reload_res.is_err()
                || !a
                    .shell
                    .dialogs
                    .automation_mgr
                    .status_msg
                    .as_deref()
                    .unwrap_or("")
                    .starts_with("Reloaded "),
            "automation/reload on unreadable autoload dir must report error instead of false Reloaded, got res={reload_res:?}, status={status_or_err:?}, dlg={:?}",
            a.shell.dialogs.automation_mgr.status_msg
        );

        // LIVE-QA #17: Failed audio provider detaches phantom audio canvas and deduplicates error.
        a.audio = Some(Box::new(FailingAudioProvider { emitted: false }));
        a.audio_path = Some(dir.path().join("corrupt.wav"));
        a.notice = None;
        let log_before = a
            .shell
            .ring_log
            .snapshot_filtered(LogLevel::Error, "", "BestSource audio open failed")
            .len();
        a.media_pre_show(&FixedClock(1_000_000));
        assert!(
            a.audio.is_none(),
            "audio MediaEvent::Error before audio loads must detach phantom audio provider"
        );
        assert!(a.audio_path.is_none());
        assert!(!a.shell.has_loaded_audio());
        assert_eq!(a.notice.as_deref(), Some("BestSource audio open failed"));
        let log_after = a
            .shell
            .ring_log
            .snapshot_filtered(LogLevel::Error, "", "BestSource audio open failed")
            .len();
        assert_eq!(
            log_after - log_before,
            1,
            "duplicate audio MediaEvent::Error in same poll batch must be deduplicated"
        );
    }
}

#[test]
fn w24_live_19_20_transform_fps_vfr_without_video_and_video_status_updates() {
    let script = script_with_styles_and_rows(&["Default"], &[(100, 300, "Default", "Line 0")]);
    let app = Rc::new(RefCell::new(EditorApp::new_without_demo_media(script)));
    {
        let mut a = app.borrow_mut();
        // LIVE-QA #19: Transform Framerate shows VFR options when VFR timecodes are loaded without video.
        let vfr = Timecodes::from_vfr_ms(vec![0, 33, 83, 125]).expect("vfr timecodes");
        assert!(vfr.cfr_rational().is_none());
        a.shell.playback = None;
        a.shell.loaded_timecodes = Some(vfr);
        a.shell.dialogs.open = Some(ActiveDialog::TransformFramerate);
    }
    run_one_app_frame(&app);
    {
        let mut a = app.borrow_mut();
        assert!(
            a.shell.dialogs.transform_fps.has_video_vfr,
            "Transform Framerate must enable VFR options when VFR timecodes are loaded without video"
        );

        // LIVE-QA #20: Video open / close updates status bar cleanly (no stale error).
        a.shell.status_message = "stale previous error".to_owned();
        a.video_path = Some(Path::new("clip_test.mkv").to_path_buf());
        let tc = Timecodes::from_cfr(25, 1).expect("25fps");
        a.handle_media_event(MediaEvent::VideoReady(VideoMeta {
            width: 1280,
            height: 720,
            frame_count: 100,
            timecodes: tc,
            keyframes: vec![0],
            sar: (1, 1),
        }));
        assert!(
            a.shell.status_message.contains("clip_test.mkv"),
            "VideoReady must update status bar with opened video name, got: {:?}",
            a.shell.status_message
        );
        a.close_video();
        assert!(
            !a.shell.status_message.contains("clip_test.mkv")
                && a.shell
                    .status_message
                    .to_ascii_lowercase()
                    .contains("closed video"),
            "close_video must update status bar cleanly, got: {:?}",
            a.shell.status_message
        );
    }
}

#[test]
fn w24_closeout_host_auto01_and_zero_filter_open_tpp_and_tone_marks() {
    // 1. BUG 2 (AUTO-01): Every Automation rewrite/apply command must refuse while a manual
    //    Karaoke Timing syllable split draft is dirty (`auto_commit = false`).
    {
        let script = script_with_styles_and_rows(
            &["Default"],
            &[(100, 400, "Default", r"{\b1}Xin chao the gioi")],
        );
        let mut app = EditorApp::new_without_demo_media(script);
        app.select_line(0);
        app.shell.audio.karaoke_mode = true;
        app.shell.audio.auto_commit = false;
        let ev = app.shell.doc.script().events().next().expect("ev").clone();
        let mut kara = ui_audio::KaraokeTimingController::from_event_with_text(0, &ev, ev.text());
        kara.split_at(0, 3).expect("split_at");
        assert!(kara.is_dirty());
        app.shell.karaoke = Some(kara);

        for cmd in [
            "automation/strip_tags",
            "automation/clean_tags",
            "automation/auto_leadin",
            "automation/select_overlaps",
            "automation/template_doctor/fix_all",
            "dialog/template_doctor/fix_all_safe",
            "dialog/automation/fadeworks",
            "dialog/automation/blur_glow",
            "dialog/automation/clip_shape",
            "dialog/kanji_timer/apply",
        ] {
            let err = app
                .execute_command(cmd)
                .expect_err("dirty karaoke draft must block Automation command");
            assert!(
                err.to_string()
                    .contains("Commit or discard the pending karaoke timing"),
                "unexpected error for {cmd}: {err}"
            );
        }
        assert_eq!(
            app.shell.doc.script().events().next().unwrap().text(),
            r"{\b1}Xin chao the gioi"
        );
        let k = app.shell.karaoke.as_ref().expect("karaoke still intact");
        assert!(k.is_dirty() && k.syllable_count() == 2);
    }

    // 2. BUG 4A: Already-open Timing Post-Processor (`dialog/tpp/apply`) and `edit/normalize_tone_marks`
    //    must NOT mutate hidden rows when Quick Filter subsequently narrows to 0 visible rows.
    {
        let script = script_with_styles_and_rows(
            &["Default"],
            &[
                (100, 200, "Default", "hoà bình thuỷ sản"),
                (250, 400, "Default", r"{\b1}BoldHiddenTag"),
            ],
        );
        let mut app = EditorApp::new_without_demo_media(script);
        app.select_line(0);
        app.execute_command("time/postprocess")
            .expect("open TPP before filtering");
        assert_eq!(
            app.shell.dialogs.open,
            Some(ActiveDialog::TimingPostProcessor)
        );
        app.shell.dialogs.tpp_selected_only = false;
        app.shell.dialogs.models.tpp.enable_lead_in = true;
        app.shell.dialogs.models.tpp.lead_in_ms = 100;

        apply_quick_filter(&mut app, "ZZZ_ZERO_VISIBLE");
        assert!(app.shell.is_filtered_empty());

        let before = serialize_ass(app.shell.doc.script());
        app.execute_command("dialog/tpp/apply")
            .expect("tpp apply guarded on 0-row filter");
        app.execute_command("edit/normalize_tone_marks")
            .expect("normalize_tone_marks guarded on 0-row filter");
        assert_eq!(
            serialize_ass(app.shell.doc.script()),
            before,
            "BUG 4A: hidden rows must remain 100% untouched on 0-row Quick Filter"
        );
    }
}
