//! W19 P1 S2 R-08: a frame number typed in the edit box is converted with the loaded external
//! timecodes, not the 23.976 fallback. Invented data.

#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::rc::Rc;

use app_core::EditorApp;
use ass_core::{AssEvent, AssTime, ScriptFile};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable as _;

#[test]
fn r08_pending_frame_edit_uses_loaded_timecodes_when_saving() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(900),
            "one".to_owned(),
        ));
    let mut app = EditorApp::new_without_demo_media(script);
    app.autosave_cfg = autosave::AutosaveConfig::from_base_dir(dir.path());
    // 10 fps variable-rate table: frame 48 is at about 4.8 s (the 23.976 fallback would give 2.0 s).
    let stamps: Vec<i64> = (0..200).map(|i| i * 100).collect();
    app.shell.loaded_timecodes = Some(keyframes::Timecodes::from_vfr_ms(stamps).expect("vfr"));
    app.shell.doc.set_selection(Some(0), &[0]);
    app.shell.editbox.frame_mode = true;
    app.shell.editbox.sync_active_line(&app.shell.doc, None);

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
    assert!(app.borrow().shell.editbox.has_pending_time_edit());

    let dest = dir.path().join("out.ass");
    app.borrow_mut().save_as(&dest).expect("save");
    let saved = std::fs::read_to_string(&dest).expect("read");
    let line = saved
        .lines()
        .find(|l| l.starts_with("Dialogue:"))
        .expect("dialogue");
    assert!(
        line.starts_with("Dialogue: 0,0:00:04."),
        "frame 48 must map through the loaded timecodes: {line}"
    );
}
