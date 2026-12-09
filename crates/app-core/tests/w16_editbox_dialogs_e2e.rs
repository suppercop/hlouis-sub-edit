//! End-to-end integration tests for Wave 2C-Part2B:
//! - `"edit/font"` & `"edit/color/*"` dispatch opening non-overlapping floating dialogs
//! - Eyedropper video sampling feeding live color preview without colliding with visual overlay
//! - Help button opening Help overlay without Escape dismissing Select Color underneath
//! - Green checkmark `[✓]` commit & advance (incl. last-line `grid/line/next/create` + focus)

use app_core::EditorApp;
use ass_core::{AssEvent, AssTime, ScriptFile};
use egui::{Pos2, Rect, Vec2};
use ui_video::{EyedropperPick, EyedropperTarget};

struct FixedClock;

impl playback::Clock for FixedClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

fn render_app_frame(app: &mut EditorApp, ctx: &egui::Context) {
    let clock = FixedClock;
    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            ..Default::default()
        },
        |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                app.show(ui, &clock);
            });
        },
    );
    out.textures_delta.clear();
}

#[test]
fn w16_2b_app_core_command_dispatch_eyedropper_and_help_flow() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(100),
        AssTime::from_cs(300),
        "Sign test",
    ));
    let mut app = EditorApp::new_without_demo_media(script);
    app.sync_ui_from_doc();
    app.select_line(0);

    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    render_app_frame(&mut app, &ctx);

    // 1) `"edit/font"` opens non-overlapping floating Font dialog (not blind Arial insertion).
    app.execute_command("edit/font").expect("edit/font");
    render_app_frame(&mut app, &ctx);
    assert!(app.shell.editbox.has_open_helper_dialog());
    assert!(
        !app.has_open_modal_dialog(),
        "Font dialog must be non-modal"
    );
    let font_r = app.shell.editbox.font_dialog_rect().expect("font rect");
    let text_r = app.shell.editbox.last_text_edit_rect.expect("text rect");
    assert!(!font_r.intersects(text_r));
    assert_eq!(app.shell.doc.effective_event_text(0), Some("Sign test"));

    // 2) `"edit/color/outline"` switches cleanly to Select Color `\3c`.
    app.execute_command("edit/color/outline")
        .expect("edit/color/outline");
    render_app_frame(&mut app, &ctx);
    let col_r = app.shell.editbox.color_dialog_rect().expect("color rect");
    let text_r = app.shell.editbox.last_text_edit_rect.expect("text rect");
    assert!(!col_r.intersects(text_r));

    // Arm Select Color eyedropper -> video.eyedropper_active syncs -> video pick updates preview live.
    app.shell.editbox.set_color_dialog_eyedropper_active(true);
    render_app_frame(&mut app, &ctx);
    assert!(
        app.shell.video.eyedropper_active,
        "Select Color eyedropper must arm video.eyedropper_active"
    );

    app.shell.video.last_eyedropper_pick = Some(EyedropperPick {
        target: EyedropperTarget::Primary,
        script_x: 100,
        script_y: 100,
        rgba: [0x11, 0x44, 0xCC, 0xFF],
        hex_rgb: "#1144CC".to_owned(),
        ass_bgr: "&HCC4411&".to_owned(),
        ass_tag: r"\c&HCC4411&".to_owned(),
    });
    render_app_frame(&mut app, &ctx);
    assert!(
        !app.shell.video.eyedropper_active,
        "completing eyedropper sample must disarm video.eyedropper_active"
    );
    let live_eff = app.shell.doc.effective_event_text(0).expect("eff");
    assert!(
        live_eff.contains(r"\3c&HCC4411&"),
        "Select Color eyedropper for outline slot must preview \\3c&HCC4411&: {live_eff}"
    );

    // Trigger Help inside Select Color -> external_help_open prevents Escape from closing Select Color.
    app.shell.editbox.open_help_requested = true;
    render_app_frame(&mut app, &ctx);
    assert!(app.shell.dialogs.open_help.is_some());
    assert!(app.shell.editbox.has_open_helper_dialog());
    render_app_frame(&mut app, &ctx);
    assert!(app.shell.editbox.external_help_open);

    // Close Help, then Cancel Select Color -> rolls back \3c completely cleanly.
    app.shell.dialogs.open_help = None;
    render_app_frame(&mut app, &ctx);
    app.shell.editbox.rollback_color_dialog(&mut app.shell.doc);
    assert_eq!(app.shell.doc.effective_event_text(0), Some("Sign test"));
    assert!(!app.shell.doc.can_undo());
}

#[test]
fn w16_2b_app_core_checkmark_last_line_creates_next_line_and_keeps_focus() {
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(300),
            "First and last",
        ));
    let mut app = EditorApp::new_without_demo_media(script);
    app.sync_ui_from_doc();
    app.select_line(0);

    let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
    let shared = Rc::new(RefCell::new(app));
    let shared_ui = Rc::clone(&shared);
    let mut inited = false;
    let mut h = egui_kittest::Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            if !inited {
                ui.ctx().set_fonts(fonts.clone());
                inited = true;
            }
            let clock = FixedClock;
            shared_ui.borrow_mut().show(ui, &clock);
        });
    h.run();

    h.get_by_label("Commit changes").click();
    h.run();

    let app = shared.borrow();
    let count = app
        .shell
        .doc
        .script()
        .events_section()
        .map_or(0, ass_core::EventsSection::event_count);
    assert_eq!(
        count, 2,
        "[✓] on the last line must execute grid/line/next/create inside app-core"
    );
    assert_eq!(app.shell.doc.active_line(), Some(1));
    assert!(
        app.shell.editbox.text_has_focus,
        "after [✓] creates & selects new line, EditBox text input must keep focus"
    );
}
