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

#[test]
fn w19_h18_crash_snapshot_folds_combined_time_edit_and_karaoke_without_mutation() {
    let mut main_script = ScriptFile::new_default();
    main_script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(900),
            "Hello world".to_owned(),
        ));

    let mut app = EditorApp::new_without_demo_media(main_script);
    app.shell.doc.set_selection(Some(0), &[0]);
    app.shell.editbox.frame_mode = true;
    app.shell.editbox.sync_active_line(&app.shell.doc, None);
    app.execute_command("audio/karaoke/toggle")
        .expect("toggle karaoke");
    app.shell.audio.auto_commit = false;
    app.shell
        .karaoke
        .as_mut()
        .expect("kara")
        .split_at(0, 5)
        .expect("split");

    let app_rc = Rc::new(RefCell::new(app));
    let app_ui = Rc::clone(&app_rc);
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

    let a = app_rc.borrow();
    assert!(a.shell.editbox.has_pending_time_edit());
    assert!(a.shell.karaoke.as_ref().expect("kara").is_dirty());
    let (main_snap, second_snap) = a.crash_recovery_snapshots();
    assert!(second_snap.is_none());
    let snap = main_snap.expect("combined main crash snapshot");
    let ev0 = snap.events().next().expect("ev0");
    assert!(
        (195..=205).contains(&ev0.start().as_cs()),
        "H-18: uncommitted start time edit must appear in combined snapshot, got {}",
        ev0.start().as_cs()
    );
    assert!(
        ev0.text().contains(r"{\k"),
        "H-18: uncommitted karaoke split must appear in combined snapshot, got {}",
        ev0.text()
    );
    assert!(a.shell.editbox.has_pending_time_edit());
    assert!(a.shell.karaoke.as_ref().expect("kara").is_dirty());
    assert_eq!(
        a.shell
            .doc
            .script()
            .events()
            .next()
            .expect("live ev0")
            .start()
            .as_cs(),
        0
    );
}

#[test]
fn w19_h18_crash_snapshot_folds_second_sub_time_edit_without_mutation() {
    let mut sec_script = ScriptFile::new_default();
    sec_script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(900),
            "Second line".to_owned(),
        ));

    let mut app2 = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
    app2.open_second_subtitle_script(sec_script, None, second_sub::SecondSubFormat::Ass);
    app2.set_second_subtitle_mode(second_sub::SecondSubMode::Editable);
    app2.set_second_subtitle_edit_target(second_sub::EditTarget::Second);
    app2.shell.editbox.frame_mode = true;
    {
        let sec_doc = &app2.second_sub.as_ref().expect("sec").doc;
        app2.shell.editbox.sync_active_line(sec_doc, None);
    }

    let app2_rc = Rc::new(RefCell::new(app2));
    let app2_ui = Rc::clone(&app2_rc);
    let mut h2 = Harness::builder()
        .with_size(egui::vec2(1200.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut guard = app2_ui.borrow_mut();
            let a = &mut *guard;
            let pal = a.shell.theme.palette().clone();
            let cat = a.shell.catalog.clone();
            let sec_doc = &mut a.second_sub.as_mut().expect("sec").doc;
            let _ = ui_editbox::show_edit_box(ui, sec_doc, &mut a.shell.editbox, None, &pal, &cat);
        });
    h2.run();
    h2.get_by_label("Start").click();
    h2.run();
    h2.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    h2.run();
    h2.get_by_label("Start").type_text("48");
    h2.run();

    let a2 = app2_rc.borrow();
    assert!(a2.shell.editbox.has_pending_time_edit());
    let (main_snap2, second_snap2) = a2.crash_recovery_snapshots();
    assert!(main_snap2.is_none());
    let sec_snap = second_snap2.expect("second sub crash snapshot");
    let sec_ev0 = sec_snap.events().next().expect("sec ev0");
    assert!(
        (195..=205).contains(&sec_ev0.start().as_cs()),
        "H-18: SecondSub uncommitted start time edit must reach second crash snapshot, got {}",
        sec_ev0.start().as_cs()
    );
    assert!(a2.shell.editbox.has_pending_time_edit());
    assert_eq!(
        a2.second_sub
            .as_ref()
            .expect("sec")
            .doc
            .script()
            .events()
            .next()
            .expect("live sec ev0")
            .start()
            .as_cs(),
        0
    );
}
