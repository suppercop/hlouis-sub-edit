//! Ordinary autosave should protect the same pending edits as crash recovery.
#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use app_core::EditorApp;
use ass_core::{AssEvent, AssTime, ScriptFile, parse_ass_bytes, serialize_ass_bytes};
use egui_kittest::{Harness, kittest::Queryable as _};
use second_sub::{EditTarget, SecondSubFormat, SecondSubMode};

const INTERVAL_NS: u64 = 5_000_000_000;

fn script(lines: usize) -> ScriptFile {
    let mut script = ScriptFile::new_default();
    for _ in 0..lines {
        script
            .ensure_events_section_mut()
            .push_event(AssEvent::dialogue(
                AssTime::ZERO,
                AssTime::from_cs(900),
                "Hello world",
            ));
    }
    script
}

fn configure(app: &mut EditorApp, dir: &tempfile::TempDir) {
    app.autosave_cfg = autosave::AutosaveConfig::from_base_dir(dir.path());
    app.shell.settings.autosave.enabled = true;
    app.shell.settings.autosave.on_every_change = false;
    app.shell.settings.autosave.interval_seconds = 5;
    app.shell.sync_autosave_interval_from_settings();
}

fn wait_saved(app: &mut EditorApp, now: u64) -> (std::path::PathBuf, ScriptFile) {
    assert!(
        app.next_autosave_repaint_delay(now).is_some(),
        "draft must arm ordinary autosave while idle"
    );
    let until = Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(path) = app.poll_autosave(now).expect("ordinary autosave") {
            let bytes = std::fs::read(&path).expect("read test snapshot");
            let (report, _) = parse_ass_bytes(&bytes);
            return (path, report.value);
        }
        assert!(Instant::now() < until, "expected a written autosave");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn setup_timing(app: &mut EditorApp, second: bool, selection: &[usize]) {
    let doc = if second {
        &mut app.second_sub.as_mut().unwrap().doc
    } else {
        &mut app.shell.doc
    };
    doc.set_selection(Some(0), selection);
    app.shell.editbox.frame_mode = true;
    app.shell.editbox.sync_active_line(doc, None);
}

fn harness(app: &Rc<RefCell<EditorApp>>, second: bool) -> Harness<'static, ()> {
    let parent = Rc::clone(app);
    Harness::builder()
        .with_size(egui::vec2(1200.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut a = parent.borrow_mut();
            let a = &mut *a;
            let palette = a.shell.theme.palette().clone();
            let catalog = a.shell.catalog.clone();
            let doc = if second {
                &mut a.second_sub.as_mut().unwrap().doc
            } else {
                &mut a.shell.doc
            };
            let _ =
                ui_editbox::show_edit_box(ui, doc, &mut a.shell.editbox, None, &palette, &catalog);
        })
}

fn type_start(h: &mut Harness<'static, ()>, text: &str) {
    h.run();
    h.get_by_label("Start").click();
    h.run();
    h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    h.run();
    h.get_by_label("Start").type_text(text);
    h.run();
}

#[test]
fn w23_time_draft_autosaves_repeatedly_without_a_document_commit() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = EditorApp::new_without_demo_media(script(3));
    configure(&mut app, &dir);
    setup_timing(&mut app, false, &[0, 1]);
    let clean_commit = app.shell.doc.commit_id();
    assert!(app.next_autosave_repaint_delay(INTERVAL_NS).is_none());
    let app = Rc::new(RefCell::new(app));
    let mut h = harness(&app, false);

    for (cycle, frame, min, max) in [(1, "48", 195, 205), (2, "96", 395, 405)] {
        type_start(&mut h, frame);
        let mut a = app.borrow_mut();
        assert!(a.shell.editbox.has_pending_time_edit());
        let expected = a
            .crash_recovery_snapshots()
            .0
            .expect("draft can be captured");
        let (_, saved) = wait_saved(&mut a, INTERVAL_NS * cycle);
        let times: Vec<_> = saved.events().map(|ev| ev.start().as_cs()).collect();
        assert!((min..=max).contains(&times[0]) && (min..=max).contains(&times[1]));
        assert_eq!(times[2], 0);
        assert_eq!(serialize_ass_bytes(&saved), serialize_ass_bytes(&expected));
        assert_eq!(a.shell.doc.commit_id(), clean_commit);
        assert!(
            a.shell
                .doc
                .script()
                .events()
                .all(|ev| ev.start() == AssTime::ZERO)
        );
        assert!(a.shell.editbox.has_pending_time_edit());
        assert!(
            a.next_autosave_repaint_delay(INTERVAL_NS * cycle).is_none(),
            "an unchanged protected draft must not keep waking"
        );
    }
}

#[test]
fn w23_karaoke_only_draft_autosaves_without_mutating_syllables() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = EditorApp::new_without_demo_media(script(1));
    configure(&mut app, &dir);
    app.shell.doc.set_selection(Some(0), &[0]);
    app.execute_command("audio/karaoke/toggle").unwrap();
    app.shell.audio.auto_commit = false;
    let clean_commit = app.shell.doc.commit_id();
    let kara = app.shell.karaoke.as_mut().unwrap();
    kara.split_at(0, 5).unwrap();
    let expected = app.crash_recovery_snapshots().0.unwrap();
    let (_, saved) = wait_saved(&mut app, INTERVAL_NS);
    assert_eq!(serialize_ass_bytes(&saved), serialize_ass_bytes(&expected));
    assert!(saved.events().next().unwrap().text().contains(r"{\k"));
    assert!(app.shell.karaoke.as_ref().unwrap().is_dirty());
    assert_eq!(app.shell.doc.commit_id(), clean_commit);
    assert_eq!(
        app.shell.doc.script().events().next().unwrap().text(),
        "Hello world"
    );
}

#[test]
fn w23_second_sub_time_draft_does_not_write_main_or_change_live_docs() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = EditorApp::new_without_demo_media(script(1));
    configure(&mut app, &dir);
    app.open_second_subtitle_script(script(2), None, SecondSubFormat::Ass);
    app.set_second_subtitle_mode(SecondSubMode::Editable);
    app.set_second_subtitle_edit_target(EditTarget::Second);
    setup_timing(&mut app, true, &[0, 1]);
    let clean_commit = app.second_sub.as_ref().unwrap().doc.commit_id();
    let app = Rc::new(RefCell::new(app));
    let mut h = harness(&app, true);
    type_start(&mut h, "48");
    let mut a = app.borrow_mut();
    let (main, expected) = a.crash_recovery_snapshots();
    assert!(main.is_none());
    let (path, saved) = wait_saved(&mut a, INTERVAL_NS);
    assert!(autosave::is_second_sub_autosave_filename(
        path.file_name().unwrap().to_str().unwrap()
    ));
    assert_eq!(
        serialize_ass_bytes(&saved),
        serialize_ass_bytes(&expected.unwrap())
    );
    assert!(
        std::fs::read_dir(a.autosave_cfg.autosave_dir.as_path())
            .unwrap()
            .all(|e| {
                let e = e.unwrap();
                let n = e.file_name();
                !autosave::is_autosave_filename(n.to_str().unwrap())
                    || autosave::is_second_sub_autosave_filename(n.to_str().unwrap())
            })
    );
    assert!(
        a.shell
            .doc
            .script()
            .events()
            .all(|ev| ev.start() == AssTime::ZERO)
    );
    let second = &a.second_sub.as_ref().unwrap().doc;
    assert_eq!(second.commit_id(), clean_commit);
    assert!(
        second
            .script()
            .events()
            .all(|ev| ev.start() == AssTime::ZERO)
    );
}

#[test]
fn w23_sliced_autosave_preserves_combined_drafts_and_untouched_tail() {
    let dir = tempfile::tempdir().unwrap();
    let mut input = script(4_005);
    input
        .sections
        .push(ass_core::Section::Unknown(ass_core::RawSection {
            header: "[Private Notes]".to_owned(),
            lines: vec![
                "; keep this after the events  ".to_owned(),
                "tag=keep".to_owned(),
            ],
        }));
    let original = serialize_ass_bytes(&input);
    // One intentionally different line ending plus an unknown trailing section check that
    // the large-script worker overlay preserves untouched container structure.
    let i = original.iter().position(|&b| b == b'\r').unwrap();
    let mut mixed = original;
    mixed.remove(i);
    let (parsed, _) = parse_ass_bytes(&mixed);
    assert!(parsed.value.line_endings.is_some());
    let mut app = EditorApp::new_without_demo_media(parsed.value);
    configure(&mut app, &dir);
    setup_timing(&mut app, false, &[0, 4_002]);
    app.execute_command("audio/karaoke/toggle").unwrap();
    app.shell.audio.auto_commit = false;
    app.shell.karaoke.as_mut().unwrap().split_at(0, 5).unwrap();
    let app = Rc::new(RefCell::new(app));
    let mut h = harness(&app, false);
    type_start(&mut h, "48");
    let mut a = app.borrow_mut();
    // A visible preview must not bypass either pending-draft overlay on the sliced path.
    a.shell
        .doc
        .amend_text(4_004, "colour_pick", r"{\c&H456789&}Hello world")
        .unwrap();
    let expected = a.crash_recovery_snapshots().0.unwrap();
    let (path, saved) = wait_saved(&mut a, INTERVAL_NS);
    let events: Vec<_> = saved.events().collect();
    assert_eq!(events.len(), 4_005);
    assert!(events[0].text().contains(r"{\k"));
    assert_eq!(events[0].start(), events[4_002].start());
    assert_ne!(events[4_002].start(), AssTime::ZERO);
    assert_eq!(events[4_004].start(), AssTime::ZERO);
    assert_eq!(events[4_004].text(), "Hello world");
    assert_eq!(std::fs::read(path).unwrap(), serialize_ass_bytes(&expected));
}

#[test]
fn w23_newer_draft_is_not_acknowledged_by_older_in_flight_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = EditorApp::new_without_demo_media(script(3));
    configure(&mut app, &dir);
    setup_timing(&mut app, false, &[0, 1]);
    let live_commit = app.shell.doc.commit_id();
    let app = Rc::new(RefCell::new(app));
    let mut h = harness(&app, false);
    type_start(&mut h, "48");
    {
        let mut a = app.borrow_mut();
        assert!(
            a.poll_autosave(INTERVAL_NS).unwrap().is_none(),
            "enqueue only"
        );
    }
    type_start(&mut h, "96");
    let mut a = app.borrow_mut();
    let (_, older) = wait_saved(&mut a, INTERVAL_NS);
    assert!((195..=205).contains(&older.events().next().unwrap().start().as_cs()));
    assert!(
        a.next_autosave_repaint_delay(INTERVAL_NS).is_some(),
        "the newer field still needs protection"
    );
    let (_, newer) = wait_saved(&mut a, 2 * INTERVAL_NS);
    assert!((395..=405).contains(&newer.events().next().unwrap().start().as_cs()));
    assert_eq!(a.shell.doc.commit_id(), live_commit);
}

#[test]
fn w23_disabled_autosave_never_writes_and_discarded_draft_gets_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = EditorApp::new_without_demo_media(script(1));
    configure(&mut app, &dir);
    app.shell.doc.set_selection(Some(0), &[0]);
    app.execute_command("audio/karaoke/toggle").unwrap();
    app.shell.audio.auto_commit = false;
    app.shell.karaoke.as_mut().unwrap().split_at(0, 5).unwrap();

    app.shell.settings.autosave.enabled = false;
    assert!(app.next_autosave_repaint_delay(INTERVAL_NS).is_none());
    assert!(app.poll_autosave(INTERVAL_NS).unwrap().is_none());
    assert!(!app.autosave_cfg.autosave_dir.exists());
    app.shell.settings.autosave.enabled = true;
    let (_, first) = wait_saved(&mut app, INTERVAL_NS);
    assert_ne!(first.events().next().unwrap().text(), "Hello world");

    // Simulate an explicit teardown of the pending karaoke controller without committing it.
    app.shell.karaoke = None;
    let (_, discarded) = wait_saved(&mut app, 2 * INTERVAL_NS);
    assert_eq!(discarded.events().next().unwrap().text(), "Hello world");
    assert!(!app.shell.doc.is_dirty());
    assert!(app.next_autosave_repaint_delay(2 * INTERVAL_NS).is_none());
}

const BEFORE_PREVIEW: &str = r"{\c&H102030&}Real edit";
const PREVIEW_TEXT: &str = r"{\c&H456789&}Real edit";

fn preview_document(app: &mut EditorApp, second: bool) -> &mut document::DocumentController {
    if second {
        &mut app.second_sub.as_mut().expect("editable Second").doc
    } else {
        &mut app.shell.doc
    }
}

fn setup_preview_app(dir: &tempfile::TempDir, lines: usize, second: bool) -> EditorApp {
    let mut app = EditorApp::new_without_demo_media(script(lines));
    configure(&mut app, dir);
    if second {
        app.open_second_subtitle_script(script(lines), None, SecondSubFormat::Ass);
        app.set_second_subtitle_mode(SecondSubMode::Editable);
        app.set_second_subtitle_edit_target(EditTarget::Second);
    }
    app
}

#[test]
fn w23_colour_preview_cancel_never_reappears_from_main_autosave_or_recovery() {
    for lines in [1, 4_005] {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("scratch-source.ass");
        let original = serialize_ass_bytes(&script(lines));
        std::fs::write(&source, &original).expect("write scratch source");
        let mut app = setup_preview_app(&dir, lines, false);
        app.open_file(&source).expect("open scratch source");
        app.flush_pending_post_open();
        let line = lines - 1; // In the second slice of a large document.
        app.shell.doc.set_selection(Some(line), &[line]);
        app.shell
            .doc
            .amend_text(line, "typing", BEFORE_PREVIEW)
            .unwrap();
        app.shell
            .doc
            .amend_text(line, "colour_pick", PREVIEW_TEXT)
            .unwrap();
        let undo_len = app.shell.doc.undo_len();

        let (path, saved) = wait_saved(&mut app, INTERVAL_NS);
        assert_eq!(saved.events().nth(line).unwrap().text(), BEFORE_PREVIEW);
        let panic_copy = app
            .crash_recovery_snapshots()
            .0
            .expect("real edit needs recovery");
        assert_eq!(
            panic_copy.events().nth(line).unwrap().text(),
            BEFORE_PREVIEW
        );
        assert_eq!(app.shell.doc.effective_event_text(line), Some(PREVIEW_TEXT));
        assert_eq!(app.shell.doc.undo_len(), undo_len);

        assert_eq!(app.shell.doc.discard_amend(), Some(line));
        assert!(app.next_autosave_repaint_delay(2 * INTERVAL_NS).is_none());
        assert_eq!(
            app.shell.doc.effective_event_text(line),
            Some(BEFORE_PREVIEW)
        );
        let (reopened, _) = parse_ass_bytes(&std::fs::read(path).unwrap());
        assert_eq!(
            reopened.value.events().nth(line).unwrap().text(),
            BEFORE_PREVIEW
        );
        assert_eq!(std::fs::read(source).unwrap(), original);
    }
}

#[test]
fn w23_colour_preview_accepted_with_old_autosave_in_flight_keeps_needing_save() {
    for second in [false, true] {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut app = setup_preview_app(&dir, 1, second);
        let edit = preview_document(&mut app, second);
        edit.amend_text(0, "typing", BEFORE_PREVIEW).unwrap();
        edit.amend_text(0, "colour_pick", PREVIEW_TEXT).unwrap();

        // Enqueue the preview-era snapshot, but deliberately do not drain its ACK until after OK.
        assert!(app.poll_autosave(INTERVAL_NS).unwrap().is_none());
        preview_document(&mut app, second)
            .commit_colour_preview()
            .expect("accept visible color");
        let (before_path, before_ok) = wait_saved(&mut app, INTERVAL_NS);
        assert_eq!(before_ok.events().next().unwrap().text(), BEFORE_PREVIEW);
        assert_eq!(
            autosave::is_second_sub_autosave_filename(
                before_path.file_name().unwrap().to_str().unwrap()
            ),
            second,
        );

        let (_, after_ok) = wait_saved(&mut app, 2 * INTERVAL_NS);
        assert_eq!(after_ok.events().next().unwrap().text(), PREVIEW_TEXT);
        let (main, sec) = app.crash_recovery_snapshots();
        let recovery = if second { sec } else { main }.expect("accepted color is recoverable");
        assert_eq!(recovery.events().next().unwrap().text(), PREVIEW_TEXT);
    }
}

#[test]
fn w23_colour_preview_only_in_main_or_second_does_not_create_a_recovery_snapshot() {
    for second in [false, true] {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut app = setup_preview_app(&dir, 1, second);
        preview_document(&mut app, second)
            .amend_text(0, "colour_pick", r"{\c&H456789&}Hello world")
            .unwrap();
        assert!(app.next_autosave_repaint_delay(INTERVAL_NS).is_none());
        assert!(app.poll_autosave(INTERVAL_NS).unwrap().is_none());
        let (main, sec) = app.crash_recovery_snapshots();
        assert!(main.is_none() && sec.is_none());
        assert_eq!(preview_document(&mut app, second).discard_amend(), Some(0));
        assert_eq!(
            preview_document(&mut app, second).effective_event_text(0),
            Some("Hello world"),
        );
    }
}
