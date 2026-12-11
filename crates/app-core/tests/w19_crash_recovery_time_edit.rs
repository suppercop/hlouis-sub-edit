//! W19 H5: a time edit still being typed in the edit box must reach the crash-recovery snapshot.

#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::rc::Rc;

use app_core::EditorApp;
use ass_core::{AssEvent, AssTime, ScriptFile};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable as _;

#[test]
fn w19_h5_crash_snapshot_includes_uncommitted_time_edit_without_mutation() {
    let mut script = ScriptFile::new_default();
    for text in ["one", "two"] {
        script
            .ensure_events_section_mut()
            .push_event(AssEvent::dialogue(
                AssTime::from_cs(0),
                AssTime::from_cs(900),
                text.to_owned(),
            ));
    }
    let mut app = EditorApp::new_without_demo_media(script);
    app.shell.doc.set_selection(Some(0), &[0, 1]);
    app.shell.editbox.frame_mode = true;
    app.shell.editbox.sync_active_line(&app.shell.doc, None);
    assert!(app.crash_recovery_snapshots().0.is_none(), "clean document");

    let app = Rc::new(RefCell::new(app));
    let app_ui = Rc::clone(&app);
    let mut h = Harness::builder()
        .with_size(egui::vec2(1200.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut a = app_ui.borrow_mut();
            let pal = a.shell.theme.palette().clone();
            let cat = a.shell.catalog.clone();
            let shell = &mut a.shell;
            let _ =
                ui_editbox::show_edit_box(ui, &mut shell.doc, &mut shell.editbox, None, &pal, &cat);
        });
    h.run();
    h.get_by_label("Start").click();
    h.run();
    h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    h.run();
    h.get_by_label("Start").type_text("48");
    h.run();

    let a = app.borrow();
    assert!(a.shell.editbox.has_pending_time_edit());
    let snap = a.crash_recovery_snapshots().0.expect("snapshot");
    let starts: Vec<u32> = snap.events().map(|e| e.start().as_cs()).collect();
    assert!(
        starts.iter().all(|&cs| (195..=205).contains(&cs)),
        "frame 48 is about 2.0 s, for every selected line: {starts:?}"
    );
    assert!(a.shell.editbox.has_pending_time_edit(), "still pending");
    assert!(
        a.shell
            .doc
            .script()
            .events()
            .all(|e| e.start().as_cs() == 0),
        "the live document must not change"
    );
}
