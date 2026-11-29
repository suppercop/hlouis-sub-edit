//! Tests for multi-select propagation (Ctrl+click, Shift+click, Ctrl+A) across all line commands
//! and the Aegisub-ordered grid right-click menu.

#![forbid(unsafe_code)]

use app_core::EditorApp;
use ass_core::{AssEvent, AssTime, EventKind, ScriptFile};
use egui::{Event, Modifiers, PointerButton, Pos2, RawInput, Rect, Vec2};
use playback::Clock;

struct ZeroClock;
impl Clock for ZeroClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

fn app_with_lines(lines: &[&str]) -> EditorApp {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    for (i, text) in lines.iter().enumerate() {
        #[allow(clippy::cast_possible_truncation)]
        let s = (i as u32) * 100;
        sec.insert_event(
            i,
            AssEvent::dialogue(AssTime::from_cs(s), AssTime::from_cs(s + 80), *text),
        );
    }
    let mut app = EditorApp::new(script);
    app.sync_ui_from_doc();
    app
}

fn line_texts(app: &EditorApp) -> Vec<String> {
    app.shell
        .doc
        .script()
        .events()
        .map(|ev| ev.text().to_owned())
        .collect()
}

fn sync_grid_selection_to_doc(app: &mut EditorApp) {
    let sel = app.shell.grid.model.selected_indices();
    let act = app
        .shell
        .grid
        .model
        .active_row()
        .or_else(|| sel.first().copied());
    app.shell.doc.set_selection(act, &sel);
}

#[test]
fn ctrl_select_three_non_adjacent_lines_delete_and_single_undo() {
    let mut app = app_with_lines(&["L0", "L1", "L2", "L3", "L4", "L5"]);
    app.shell.grid.model.click(0);
    app.shell.grid.model.ctrl_click(2);
    app.shell.grid.model.ctrl_click(4);
    sync_grid_selection_to_doc(&mut app);

    assert_eq!(app.shell.doc.selection(), &[0, 2, 4]);
    app.execute_command("edit/line/delete")
        .expect("delete 3 lines");
    assert_eq!(line_texts(&app), vec!["L1", "L3", "L5"]);

    // Single undo step restores all 3 deleted lines.
    app.execute_command("edit/undo").expect("undo");
    assert_eq!(line_texts(&app), vec!["L0", "L1", "L2", "L3", "L4", "L5"]);
}

#[test]
fn shift_range_and_ctrl_a_apply_commands_to_full_selection() {
    let mut app = app_with_lines(&["A", "B", "C", "D", "E"]);
    app.shell.grid.model.click(1);
    app.shell.grid.model.shift_click(3);
    sync_grid_selection_to_doc(&mut app);
    assert_eq!(app.shell.doc.selection(), &[1, 2, 3]);

    // Toggle comment over Shift-selected range.
    app.execute_command("edit/line/comment/toggle")
        .expect("comment range");
    let kinds: Vec<EventKind> = app
        .shell
        .doc
        .script()
        .events()
        .map(AssEvent::kind)
        .collect();
    assert_eq!(
        kinds,
        vec![
            EventKind::Dialogue,
            EventKind::Comment,
            EventKind::Comment,
            EventKind::Comment,
            EventKind::Dialogue,
        ]
    );

    // Ctrl+A selects all 5 lines in both grid model and doc.
    app.execute_command("subtitle/select/all")
        .expect("select all");
    assert_eq!(app.shell.doc.selection(), &[0, 1, 2, 3, 4]);
    assert_eq!(app.shell.grid.model.selected_indices(), vec![0, 1, 2, 3, 4]);

    // Shift times applies to all selected lines.
    app.apply_shift_times(100, true, false)
        .expect("shift selected");
    for (i, ev) in app.shell.doc.script().events().enumerate() {
        #[allow(clippy::cast_possible_truncation)]
        let expected_start = (i as u32) * 100 + 100;
        assert_eq!(ev.start().as_cs(), expected_start);
    }
}

#[test]
fn copy_on_out_of_order_ctrl_selection_keeps_grid_order() {
    let mut app = app_with_lines(&["Zero", "One", "Two", "Three", "Four"]);
    // Click out of order: 4, then Ctrl+click 1, then Ctrl+click 2.
    app.shell.grid.model.click(4);
    app.shell.grid.model.ctrl_click(1);
    app.shell.grid.model.ctrl_click(2);
    sync_grid_selection_to_doc(&mut app);

    assert_eq!(app.shell.doc.selection(), &[1, 2, 4]);
    app.execute_command("edit/line/copy").expect("copy");
    let copied: Vec<&str> = app.clipboard.lines().collect();
    assert_eq!(copied.len(), 3);
    assert!(copied[0].ends_with(",One"), "row 0: {}", copied[0]);
    assert!(copied[1].ends_with(",Two"), "row 1: {}", copied[1]);
    assert!(copied[2].ends_with(",Four"), "row 2: {}", copied[2]);
}

#[test]
fn swap_and_join_commands_work_on_multi_selection() {
    // Swap 2 selected lines.
    let mut app = app_with_lines(&["First", "Second", "Third"]);
    app.shell.grid.model.click(0);
    app.shell.grid.model.ctrl_click(2);
    sync_grid_selection_to_doc(&mut app);
    app.execute_command("grid/swap").expect("swap");
    assert_eq!(line_texts(&app), vec!["Third", "Second", "First"]);

    // Join (concatenate).
    let mut app = app_with_lines(&["Hello", "World", "Tail"]);
    app.shell.grid.model.click(0);
    app.shell.grid.model.shift_click(1);
    sync_grid_selection_to_doc(&mut app);
    app.execute_command("edit/line/join/concatenate")
        .expect("join concat");
    assert_eq!(line_texts(&app), vec![r"Hello\NWorld", "Tail"]);

    // Join (keep first).
    let mut app = app_with_lines(&["KeepMe", "DropMe", "Tail"]);
    app.shell.grid.model.click(0);
    app.shell.grid.model.shift_click(1);
    sync_grid_selection_to_doc(&mut app);
    app.execute_command("edit/line/join/keep_first")
        .expect("join keep first");
    assert_eq!(line_texts(&app), vec!["KeepMe", "Tail"]);

    // Join (as Karaoke).
    let mut app = app_with_lines(&["Ni", "ge", "Tail"]);
    app.shell.grid.model.click(0);
    app.shell.grid.model.shift_click(1);
    sync_grid_selection_to_doc(&mut app);
    app.execute_command("edit/line/join/as_karaoke")
        .expect("join karaoke");
    let texts = line_texts(&app);
    assert_eq!(texts.len(), 2);
    assert!(
        texts[0].contains(r"\k"),
        "expected \\k tags in {}",
        texts[0]
    );
}

#[test]
fn grid_ctrl_click_ui_interaction_syncs_full_selection_to_doc() {
    let mut app = app_with_lines(&["R0", "R1", "R2", "R3", "R4"]);
    let ctx = egui::Context::default();
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0));
    let base = || RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };

    let run = |ctx: &egui::Context, input: RawInput, app: &mut EditorApp| {
        let mut out = ctx.run_ui(input, |ui| app.show(ui, &ZeroClock));
        out.textures_delta.clear();
    };

    run(&ctx, base(), &mut app);
    let grid_rect = app.shell.last_pane_rects.grid.expect("grid rect");
    let row_h = app.shell.grid.row_height;
    let header_h = row_h + 4.0;
    let click_row = |ctx: &egui::Context, app: &mut EditorApp, row: usize, ctrl: bool| {
        #[allow(clippy::cast_precision_loss)]
        let pos = Pos2::new(
            grid_rect.left() + 80.0,
            grid_rect.top() + header_h + (row as f32 + 0.5) * row_h,
        );
        let mods = if ctrl {
            Modifiers::CTRL
        } else {
            Modifiers::NONE
        };
        let mut p = base();
        p.events.push(Event::ModifiersChanged(mods));
        p.events.push(Event::PointerMoved(pos));
        p.events.push(Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed: true,
            modifiers: mods,
        });
        run(ctx, p, app);
        let mut r = base();
        r.events.push(Event::ModifiersChanged(mods));
        r.events.push(Event::PointerMoved(pos));
        r.events.push(Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: mods,
        });
        run(ctx, r, app);
    };

    click_row(&ctx, &mut app, 0, false);
    click_row(&ctx, &mut app, 2, true);
    click_row(&ctx, &mut app, 4, true);

    assert_eq!(app.shell.grid.model.selected_indices(), vec![0, 2, 4]);
    assert_eq!(app.shell.doc.selection(), &[0, 2, 4]);
    app.execute_command("edit/line/delete")
        .expect("delete 3 ctrl-clicked rows");
    assert_eq!(line_texts(&app), vec!["R1", "R3"]);
}
