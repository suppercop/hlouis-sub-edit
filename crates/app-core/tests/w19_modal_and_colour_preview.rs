//! W19 P0 regression tests for N1 (`Select Color` live preview discard) and N2 (Automation
//! progress & Lua dialog modality + cancel/replace deadlock guard).

#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::fs;
use std::rc::Rc;

use app_core::EditorApp;
use app_core::automation_bridge::{ensure_loaded, on_automation_menu_open};
use ass_core::{AssEvent, AssTime, ScriptFile};
use egui::{Pos2, Rect, Vec2};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable as _;
use playback::Clock;
use settings::AppSettings;
use tempfile::TempDir;
use ui_dialogs::ActiveDialog;

struct ZeroClock;
impl Clock for ZeroClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

fn sample_script() -> ScriptFile {
    let mut s = ScriptFile::new_default();
    let evs = s.ensure_events_section_mut();
    evs.push_event(AssEvent::dialogue(
        AssTime::from_cs(100),
        AssTime::from_cs(300),
        "Line 0".to_owned(),
    ));
    evs.push_event(AssEvent::dialogue(
        AssTime::from_cs(400),
        AssTime::from_cs(700),
        "Line 1".to_owned(),
    ));
    s
}

fn render_frame(app: &mut EditorApp, ctx: &egui::Context) {
    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            ..Default::default()
        },
        |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                app.show(ui, &ZeroClock);
            });
        },
    );
    out.textures_delta.clear();
}

#[test]
fn n1_colour_preview_discarded_on_line_switch_redo_delete_without_polluting_undo_or_grid() {
    let mut app = EditorApp::new_without_demo_media(sample_script());
    app.sync_ui_from_doc();
    app.shell.doc.set_selection(Some(0), &[0]);

    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    render_frame(&mut app, &ctx);
    assert!(!app.shell.doc.is_dirty());
    assert_eq!(app.shell.doc.undo_len(), 0);

    // 1. Open Select Color on clean file, trigger live preview, then switch to line 1.
    app.execute_command("edit/color/primary")
        .expect("open color");
    render_frame(&mut app, &ctx);
    assert!(app.shell.editbox.has_open_helper_dialog());

    let _ = app
        .shell
        .doc
        .amend_text(0, "colour_pick", r"{\c&H112233&}Line 0");
    render_frame(&mut app, &ctx);
    assert_eq!(
        app.shell.doc.effective_event_text(0),
        Some(r"{\c&H112233&}Line 0")
    );

    // Switch to line 1 while Select Color is live-previewing.
    app.shell.doc.set_selection(Some(1), &[1]);
    render_frame(&mut app, &ctx);
    render_frame(&mut app, &ctx);

    assert!(
        !app.shell.doc.is_dirty(),
        "switching lines during colour preview on a clean file must not mark doc dirty"
    );
    assert_eq!(
        app.shell.doc.undo_len(),
        0,
        "switching lines during colour preview must not push an undo step"
    );
    assert_eq!(
        app.shell.doc.effective_event_text(0),
        Some("Line 0"),
        "line 0 must revert to original text when switching away during preview"
    );
    assert_eq!(
        app.shell.grid.row_display_text(0),
        Some("Line 0"),
        "grid row 0 must be refreshed without stale preview text"
    );

    // 2. Real typing committed before dialog + Redo preservation when previewing.
    app.shell.doc.set_selection(Some(0), &[0]);
    render_frame(&mut app, &ctx);
    let _ = app.shell.doc.amend_text(0, "typing", "Real edit");
    app.shell.doc.flush_amend().expect("flush typing");
    assert_eq!(app.shell.doc.undo_len(), 1);
    app.execute_command("edit/undo").expect("undo real edit");
    assert_eq!(app.shell.doc.undo_len(), 0);
    assert!(app.shell.doc.can_redo());
    assert!(!app.shell.doc.is_dirty());

    app.execute_command("edit/color/primary")
        .expect("open color");
    render_frame(&mut app, &ctx);
    let _ = app
        .shell
        .doc
        .amend_text(0, "colour_pick", r"{\c&H445566&}Line 0");
    render_frame(&mut app, &ctx);

    // Redo while live-previewing must discard preview and preserve + apply Redo!
    app.execute_command("edit/redo").expect("redo");
    render_frame(&mut app, &ctx);
    assert_eq!(
        app.shell.doc.effective_event_text(0),
        Some("Real edit"),
        "redo during colour preview must discard preview and redo the prior edit"
    );
    assert_eq!(app.shell.doc.undo_len(), 1);

    // 3. Delete line while live-previewing must not leave preview in undo history.
    app.execute_command("edit/color/primary")
        .expect("open color");
    render_frame(&mut app, &ctx);
    let _ = app
        .shell
        .doc
        .amend_text(0, "colour_pick", r"{\c&H778899&}Real edit");
    render_frame(&mut app, &ctx);
    app.execute_command("edit/line/delete")
        .expect("delete line");
    render_frame(&mut app, &ctx);
    assert_eq!(app.shell.doc.undo_len(), 2);
    app.execute_command("edit/undo").expect("undo delete");
    assert_eq!(
        app.shell.doc.effective_event_text(0),
        Some("Real edit"),
        "undoing delete must restore pre-preview text, not colour preview"
    );
}

fn wait_until(h: &mut Harness<'_>, mut pred: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        h.run_steps(1);
        if pred() {
            h.run_steps(2);
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn n2_lua_dialog_blocks_preferences_cancels_cleanly_and_allows_second_macro() {
    let tmp = TempDir::new().expect("tempdir");
    let autoload = tmp.path().join("autoload");
    fs::create_dir_all(&autoload).expect("mkdir autoload");

    let macro_lua = r#"
script_name = "W19 N2 Test Macro"
script_description = "Tests Lua dialog blocking and cancel"
script_author = "HLouis"
script_version = "1.0"

local function dialog_macro(subs, sel, act)
    local btn, _ = aegisub.dialog.display({
        { class = "label", x = 0, y = 0, width = 2, label = "W19 Dialog Prompt" },
    })
    if not btn then return end
    local l = subs[sel[1]]
    l.text = "Committed By Macro"
    subs[sel[1]] = l
end

local function second_macro(subs, sel, act)
    local l = subs[sel[1]]
    l.text = "Second Macro Done"
    subs[sel[1]] = l
end

aegisub.register_macro("W19/Dialog", "Dialog macro", dialog_macro)
aegisub.register_macro("W19/Second", "Second macro", second_macro)
"#;
    fs::write(autoload.join("w19_n2.lua"), macro_lua).expect("write lua");

    let mut settings = AppSettings::default();
    settings.automation.autoload_dirs = vec![autoload.to_string_lossy().into_owned()];
    settings.automation.extra_scripts.clear();

    let mut app = EditorApp::new_without_demo_media(sample_script());
    app.shell.settings = settings;
    app.sync_ui_from_doc();
    app.shell.doc.set_selection(Some(0), &[0]);
    ensure_loaded(&mut app);
    on_automation_menu_open(&mut app);

    let dialog_id = app
        .shell
        .automation_macros
        .iter()
        .find(|m| m.menu_path == "W19/Dialog")
        .expect("dialog macro")
        .macro_id
        .clone();
    let second_id = app
        .shell
        .automation_macros
        .iter()
        .find(|m| m.menu_path == "W19/Second")
        .expect("second macro")
        .macro_id
        .clone();

    let shared = Rc::new(RefCell::new(app));
    let shared_ui = Rc::clone(&shared);
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            shared_ui.borrow_mut().show(ui, &ZeroClock);
        });
    h.run_steps(2);

    // 1. Start first macro that opens aegisub.dialog.display.
    {
        let mut s = shared.borrow_mut();
        s.shell.pending_automation_macro_id = Some(dialog_id);
        s.execute_command("automation/run_macro").expect("run 1");
    }
    wait_until(&mut h, || {
        shared.borrow().shell.dialogs.open == Some(ActiveDialog::AutomationLuaDialog)
    });
    assert_eq!(
        shared.borrow().shell.dialogs.open,
        Some(ActiveDialog::AutomationLuaDialog)
    );
    assert!(h.query_by_label("W19 Dialog Prompt").is_some());

    // 2. Try to open Preferences while AutomationLuaDialog is open -> must be blocked!
    {
        shared.borrow_mut().shell.execute_command("app/options");
    }
    h.run_steps(2);
    assert_eq!(
        shared.borrow().shell.dialogs.open,
        Some(ActiveDialog::AutomationLuaDialog),
        "Preferences must not replace AutomationLuaDialog"
    );

    // 3. Cancel AutomationLuaDialog -> worker exits cleanly.
    h.key_press(egui::Key::Escape);
    wait_until(&mut h, || {
        let s = shared.borrow();
        s.shell.dialogs.open.is_none() && s.automation.active_runner.is_none()
    });
    {
        let s = shared.borrow();
        assert_eq!(s.shell.dialogs.open, None);
        assert!(s.automation.active_runner.is_none());
        assert_eq!(s.shell.doc.effective_event_text(0), Some("Line 0"));
    }

    // 4. Run a second macro -> must succeed without deadlocking.
    {
        let mut s = shared.borrow_mut();
        s.shell.pending_automation_macro_id = Some(second_id);
        s.execute_command("automation/run_macro").expect("run 2");
    }
    wait_until(&mut h, || {
        let s = shared.borrow();
        s.automation.active_runner.is_none()
            && s.shell.doc.effective_event_text(0) == Some("Second Macro Done")
    });
    assert_eq!(
        shared.borrow().shell.doc.effective_event_text(0),
        Some("Second Macro Done")
    );
}
