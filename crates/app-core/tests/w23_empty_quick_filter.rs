//! Quick Filter must not leave invisible main rows selected for row commands.
#![forbid(unsafe_code)]

use app_core::EditorApp;
use ass_core::{AssEvent, AssTime, ScriptFile};
use egui::accesskit::Role;
use egui_kittest::{Harness, kittest::Queryable as _};
use playback::Clock;
use second_sub::{EditTarget, SecondSubFormat, SecondSubMode};

struct Paused;
impl Clock for Paused {
    fn now_ns(&self) -> u64 {
        0
    }
}

fn script(first: &str, second: &str) -> ScriptFile {
    let mut script = ScriptFile::new_default();
    let events = script.ensure_events_section_mut();
    events.insert_event(
        0,
        AssEvent::dialogue(AssTime::from_cs(100), AssTime::from_cs(240), first),
    );
    events.insert_event(
        1,
        AssEvent::dialogue(AssTime::from_cs(300), AssTime::from_cs(420), second),
    );
    script
}

fn app() -> EditorApp {
    EditorApp::new_without_demo_media(script("Main one", "Main two"))
}

fn harness(app: EditorApp) -> Harness<'static, EditorApp> {
    let mut h = Harness::builder()
        .with_size(egui::vec2(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui_state(|ui, app: &mut EditorApp| app.show(ui, &Paused), app);
    h.run_steps(3);
    h.state_mut()
        .execute_command("grid/filter/toggle")
        .expect("open Quick Filter");
    h.run_steps(3);
    h
}

fn filter_out_all(h: &mut Harness<'_, EditorApp>) {
    h.get_by_role_and_label(Role::TextInput, "Filter:").click();
    h.run_steps(2);
    h.get_by_role_and_label(Role::TextInput, "Filter:")
        .type_text("DifferentStyle");
    h.run_steps(3);
    assert_eq!(h.state().shell.grid.model.visible_row_count(), 0);
    assert_eq!(h.state().shell.grid.model.active_row(), None);
}

fn clear_filter(h: &mut Harness<'_, EditorApp>) {
    h.get_by_role_and_label(Role::Button, "Clear").click();
    h.run_steps(3);
    assert_eq!(h.state().shell.grid.model.visible_row_count(), 2);
}

fn main_text(app: &EditorApp) -> Vec<&str> {
    app.shell
        .doc
        .script()
        .events()
        .map(AssEvent::text)
        .collect()
}

#[test]
fn zero_matches_clear_main_selection_and_clearing_restores_a_usable_grid() {
    let mut h = harness(app());
    assert_eq!(h.state().shell.doc.active_line(), Some(0));
    filter_out_all(&mut h);
    let shell = &h.state().shell;
    assert_eq!(shell.doc.active_line(), None);
    assert_eq!(shell.doc.selection(), [] as [usize; 0]);
    assert_eq!(shell.editbox.text_buf, "");
    assert!(!shell.doc.is_dirty());

    clear_filter(&mut h);
    let shell = &h.state().shell;
    let active = shell.grid.model.active_row().expect("visible row selected");
    assert_eq!(shell.doc.active_line(), Some(active));
    assert_eq!(shell.doc.selection(), &[active]);
    assert_ne!(shell.editbox.text_buf, "");

    h.state_mut()
        .execute_command("edit/line/delete")
        .expect("delete the visible selected row");
    assert_eq!(main_text(h.state()), ["Main two"]);
    h.state_mut().execute_command("edit/undo").expect("undo");
    assert_eq!(main_text(h.state()), ["Main one", "Main two"]);
}

#[test]
fn empty_filter_delete_preserves_rows_and_undo_history() {
    let mut h = harness(app());
    filter_out_all(&mut h);
    h.state_mut()
        .execute_command("edit/line/delete")
        .expect("no-op on empty filter results");
    assert_eq!(main_text(h.state()), ["Main one", "Main two"]);
    assert_eq!(h.state().shell.doc.undo_len(), 0);
    assert!(!h.state().shell.doc.is_dirty());
}

#[test]
fn empty_filter_cut_neither_removes_rows_nor_queues_a_clipboard_write() {
    let mut h = harness(app());
    filter_out_all(&mut h);
    assert!(h.state().shell.pending_copy_text.is_none());
    h.state_mut()
        .execute_command("edit/line/cut")
        .expect("no-op on empty filter results");
    // Inspect the internal handoff without delivering it to any host clipboard.
    assert!(h.state().shell.pending_copy_text.is_none());
    assert_eq!(main_text(h.state()), ["Main one", "Main two"]);
    assert_eq!(h.state().shell.doc.undo_len(), 0);
}

#[test]
fn main_filter_does_not_clear_an_editable_second_target() {
    let mut app = app();
    app.open_second_subtitle_script(
        script("Second one", "Second two"),
        None,
        SecondSubFormat::Ass,
    );
    app.set_second_subtitle_mode(SecondSubMode::Editable);
    app.set_second_subtitle_edit_target(EditTarget::Second);
    let mut h = harness(app);
    assert_eq!(h.state().shell.editbox.text_buf, "Second one");
    filter_out_all(&mut h);
    h.state_mut()
        .execute_command("edit/line/delete")
        .expect("no hidden main rows to delete");
    assert_eq!(main_text(h.state()), ["Main one", "Main two"]);
    clear_filter(&mut h);

    let sec = h.state().second_sub.as_ref().expect("Second remains open");
    assert_eq!(sec.edit_target, EditTarget::Second);
    assert_eq!(sec.doc.active_line(), Some(0));
    assert_eq!(sec.doc.selection(), &[0]);
    assert_eq!(h.state().shell.editbox.text_buf, "Second one");
    assert_eq!(sec.doc.script().events().count(), 2);
    assert!(!sec.doc.is_dirty());
}
