//! End-to-end tests for Automation 4 external `.lua` macros inside [`app_core::EditorApp`].

#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;

use app_core::EditorApp;
use app_core::automation_bridge::{ensure_loaded, on_automation_menu_open};
use app_core::media::{FileDialogs, PickKind};
use ass_core::{AssEvent, AssTime, ScriptFile};
use automation4::LuaDialogValue;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable as _;
use log_window::LogLevel;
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

struct MockLuaPicker {
    next_pick: Option<PathBuf>,
}

impl FileDialogs for MockLuaPicker {
    fn pick_file(&mut self, _kind: PickKind) -> Option<PathBuf> {
        self.next_pick.take()
    }
    fn pick_file_with_filters(
        &mut self,
        _kind: PickKind,
        _title: &str,
        _filters: &[(&str, &[&str])],
    ) -> Option<PathBuf> {
        self.next_pick.take()
    }
    fn pick_save(&mut self, _suggested_name: &str) -> Option<PathBuf> {
        None
    }
}

fn sample_script() -> ScriptFile {
    let mut s = ScriptFile::new_default();
    let evs = s.ensure_events_section_mut();
    evs.push_event(AssEvent::dialogue(
        AssTime::from_cs(100),
        AssTime::from_cs(300),
        "hello world".to_owned(),
    ));
    evs.push_event(AssEvent::dialogue(
        AssTime::from_cs(400),
        AssTime::from_cs(700),
        "second line".to_owned(),
    ));
    s
}

fn drive_app_frame(app: &mut EditorApp, ctx: &egui::Context) {
    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::Vec2::new(1280.0, 760.0),
            )),
            ..Default::default()
        },
        |ui| app.show(ui, &ZeroClock),
    );
    out.textures_delta.clear();
}

fn write_e2e_lua_fixtures(autoload: &std::path::Path) {
    let macro_lua = r#"
script_name = "E2E Sequential Helper"
script_description = "Tests multi-dialog, undo, log, and selection"
script_author = "HLouis"
script_version = "1.0"

local function seq_run(subs, sel, act)
    local btn1, res1 = aegisub.dialog.display({
        { class = "label", x = 0, y = 0, width = 1, label = "Suffix:" },
        { class = "edit", name = "suffix", x = 1, y = 0, width = 2, value = "!" },
        { class = "checkbox", name = "upper", x = 0, y = 1, width = 2, label = "Uppercase", value = true },
    })
    if not btn1 then return end

    local btn2, _ = aegisub.dialog.display({
        { class = "label", x = 0, y = 0, width = 2, label = "Confirm applying edits?" },
    }, { "&Commit", "&Abort" }, { ok = "&Commit", cancel = "&Abort" })
    if not btn2 then return end

    aegisub.log(3, "e2e lua macro ran cleanly")
    for i = 1, #subs do
        local row = subs[i]
        if row.class == "info" and row.key == "Title" then
            row.value = "Updated Title"
            subs[i] = row
        elseif row.class == "style" and row.name == "Default" then
            row.fontsize = 54
            subs[i] = row
        end
    end
    local idx = sel[1]
    local line = subs[idx]
    local txt = line.text .. (res1.suffix or "")
    if res1.upper then txt = string.upper(txt) end
    line.text = txt
    subs[idx] = line

    local extra = subs[idx]
    extra.text = "Inserted Footer"
    subs.append(extra)
    return { idx }, idx
end

aegisub.register_macro("Tools/E2E/Seq Edit", "Sequential edit macro", seq_run, function(subs, sel) return #sel >= 1 end)
aegisub.register_macro("Tools/E2E/Requires Two", "Needs 2+ selected", seq_run, function(subs, sel) return #sel >= 2 end)
"#;
    fs::write(autoload.join("01_e2e.lua"), macro_lua).expect("write good lua");
    fs::write(autoload.join("02_broken.lua"), "function broken(").expect("write broken lua");
}

fn verify_committed_edits_and_undo_redo(s: &mut EditorApp) {
    assert_eq!(s.shell.dialogs.open, None);
    assert_eq!(
        s.shell.doc.undo_len(),
        1,
        "entire macro edit is 1 single Undo step"
    );
    assert_eq!(
        s.shell.doc.undo_description(),
        Some("Automation: Tools/E2E/Seq Edit")
    );
    assert_eq!(s.shell.doc.script().events().count(), 3);
    let events: Vec<_> = s.shell.doc.script().events().collect();
    assert_eq!(events[0].text(), "HELLO WORLD!!");
    assert_eq!(events[2].text(), "Inserted Footer");
    assert_eq!(
        s.shell
            .doc
            .script()
            .script_info()
            .and_then(|kv| kv.get("Title")),
        Some("Updated Title")
    );
    assert!(
        (s.shell
            .doc
            .script()
            .styles()
            .find(|st| st.name() == "Default")
            .expect("Default style")
            .fontsize()
            - 54.0)
            .abs()
            < 1e-6
    );
    let logs = s.shell.ring_log.format_text(LogLevel::Info, "", "e2e lua");
    assert!(
        logs.contains("e2e lua macro ran cleanly"),
        "logs missing: {logs}"
    );

    // Single Undo reverses everything cleanly!
    s.execute_command("edit/undo").expect("undo");
    assert_eq!(s.shell.doc.script().events().count(), 2);
    assert_eq!(
        s.shell.doc.script().events().next().expect("line 0").text(),
        "hello world"
    );

    // Single Redo restores everything cleanly!
    s.execute_command("edit/redo").expect("redo");
    assert_eq!(s.shell.doc.script().events().count(), 3);
    assert_eq!(
        s.shell.doc.script().events().next().expect("line 0").text(),
        "HELLO WORLD!!"
    );
}

fn verify_validation_and_error_log(s: &mut EditorApp) {
    on_automation_menu_open(s);
    let req2 = s
        .shell
        .automation_macros
        .iter()
        .find(|m| m.menu_path.ends_with("Requires Two"))
        .expect("Requires Two registered");
    assert!(
        !req2.enabled,
        "validation_fn must disable macro for single selection"
    );
    let seq = s
        .shell
        .automation_macros
        .iter()
        .find(|m| m.menu_path.ends_with("Seq Edit"))
        .expect("Seq Edit registered");
    assert!(seq.enabled);

    let log_dump = s.shell.ring_log.format_text(LogLevel::Error, "", "");
    assert!(
        log_dump.contains("02_broken.lua"),
        "expected broken script error in ring_log: {log_dump}"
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

fn verify_seq_edit_cancel_and_commit(h: &mut Harness<'_>, shared: &Rc<RefCell<EditorApp>>) {
    // Run Seq Edit -> submit Dialog 1 -> press Escape on Dialog 2 -> 0 changes!
    h.get_by_label("Seq Edit").click();
    wait_until(h, || {
        shared.borrow().shell.dialogs.open == Some(ActiveDialog::AutomationLuaDialog)
    });
    assert_eq!(
        shared.borrow().shell.dialogs.open,
        Some(ActiveDialog::AutomationLuaDialog)
    );

    h.get_by_label("OK").click();
    wait_until(h, || {
        shared
            .borrow()
            .shell
            .dialogs
            .lua_dialog
            .spec
            .buttons
            .iter()
            .any(|b| b.display_label.contains("Commit"))
    });
    assert_eq!(
        shared.borrow().shell.dialogs.open,
        Some(ActiveDialog::AutomationLuaDialog)
    );
    assert!(h.query_by_label("Confirm applying edits?").is_some());

    h.key_press(egui::Key::Escape);
    wait_until(h, || {
        let s = shared.borrow();
        s.shell.dialogs.open.is_none() && s.automation.active_runner.is_none()
    });
    {
        let s = shared.borrow();
        assert_eq!(s.shell.dialogs.open, None);
        assert_eq!(
            s.shell.doc.undo_len(),
            0,
            "cancelling 2nd dialog must not mutate document"
        );
        assert_eq!(s.shell.doc.script().events().count(), 2);
        assert_eq!(
            s.shell.doc.script().events().next().expect("line 0").text(),
            "hello world"
        );
    }

    // Run Seq Edit again and commit both dialogs -> verify atomic undo & redo + logs.
    h.get_by_label("Automation").click();
    h.run();
    h.get_by_label("Tools").hover();
    h.run();
    h.get_by_label("E2E").hover();
    h.run();
    h.get_by_label("Seq Edit").click();
    wait_until(h, || {
        shared.borrow().shell.dialogs.open == Some(ActiveDialog::AutomationLuaDialog)
    });
    {
        let mut s = shared.borrow_mut();
        s.shell
            .dialogs
            .lua_dialog
            .inputs
            .values
            .insert("suffix".to_owned(), LuaDialogValue::Text("!!".to_owned()));
    }
    h.run();
    h.get_by_label("OK").click();
    wait_until(h, || {
        shared
            .borrow()
            .shell
            .dialogs
            .lua_dialog
            .spec
            .buttons
            .iter()
            .any(|b| b.display_label.contains("Commit"))
    });
    h.get_by_label("Commit").click();
    wait_until(h, || {
        let s = shared.borrow();
        s.shell.dialogs.open.is_none() && s.automation.active_runner.is_none()
    });
}

#[test]
fn autoload_nested_menus_validation_multi_dialog_atomic_undo_and_logs() {
    let tmp = TempDir::new().expect("tempdir");
    let autoload = tmp.path().join("autoload");
    fs::create_dir_all(&autoload).expect("mkdir autoload");
    write_e2e_lua_fixtures(&autoload);

    let mut app = EditorApp::new_without_demo_media(sample_script());
    assert!(!app.automation.initialized, "Lua VM must stay lazy at boot");

    app.shell.settings.automation.autoload_dirs = vec![autoload.to_string_lossy().into_owned()];
    app.shell.settings.paths.autosave_dir =
        tmp.path().join("autosave").to_string_lossy().into_owned();
    app.shell.settings.paths.autobackup_dir =
        tmp.path().join("autoback").to_string_lossy().into_owned();
    app.apply_settings_to_shell();
    app.shell.doc.set_selection(Some(0), &[0]);
    app.shell.grid.model.set_selection(Some(0), &[0]);

    let shared = Rc::new(RefCell::new(app));
    let ui_app = Rc::clone(&shared);
    let mut h = Harness::builder()
        .with_size(egui::Vec2::new(1280.0, 760.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            ui_app.borrow_mut().show(ui, &ZeroClock);
        });
    h.run();
    assert!(
        !shared.borrow().automation.initialized,
        "opening idle frame must not eagerly run Lua"
    );

    h.get_by_label("Automation").click();
    h.run();
    assert!(
        shared.borrow().automation.initialized,
        "opening Automation menu lazily loads scripts"
    );

    // Verify nested menu and validation gating.
    h.get_by_label("Tools").hover();
    h.run();
    h.get_by_label("E2E").hover();
    h.run();
    assert!(h.query_by_label("Seq Edit").is_some());
    assert!(h.query_by_label("Requires Two").is_some());
    verify_validation_and_error_log(&mut shared.borrow_mut());
    verify_seq_edit_cancel_and_commit(&mut h, &shared);
    verify_committed_edits_and_undo_redo(&mut shared.borrow_mut());
}

#[test]
fn manager_add_remove_persists_to_settings_and_localizes_in_vietnamese() {
    let tmp = TempDir::new().expect("tempdir");
    let settings_path = tmp.path().join("settings.json");
    let empty_autoload = tmp.path().join("autoload");
    fs::create_dir_all(&empty_autoload).expect("mkdir autoload");
    let manual_lua = tmp.path().join("custom_user_macro.lua");
    fs::write(
        &manual_lua,
        r#"
script_name = "Custom Persisted Macro"
aegisub.register_macro("Custom Persisted Action", "Added manually", function(subs) end)
"#,
    )
    .expect("write manual lua");

    let mut initial_settings = AppSettings::default();
    initial_settings.general.language = "vi_VN".to_owned();
    initial_settings.automation.autoload_dirs = vec![empty_autoload.to_string_lossy().into_owned()];
    initial_settings.paths.autosave_dir =
        tmp.path().join("autosave").to_string_lossy().into_owned();
    initial_settings.paths.autobackup_dir =
        tmp.path().join("autoback").to_string_lossy().into_owned();

    let mut app = EditorApp::new_without_demo_media(sample_script());
    app.apply_preloaded_settings(&settings_path, initial_settings);
    app.file_dialogs = Some(Box::new(MockLuaPicker {
        next_pick: Some(manual_lua),
    }));

    // Open Automation Manager via command, check Vietnamese localization, Add, then verify restart.
    app.execute_command("automation/manager")
        .expect("open manager");
    assert_eq!(
        app.shell.dialogs.open,
        Some(ActiveDialog::AutomationManager)
    );
    assert_eq!(
        app.shell.catalog.get("dlg-auto-mgr-title"),
        Some("Quản lý Tự động hóa")
    );

    app.execute_command("dialog/automation/add")
        .expect("add script via picker");
    assert_eq!(app.shell.settings.automation.extra_scripts.len(), 1);

    let ctx = egui::Context::default();
    drive_app_frame(&mut app, &ctx);

    let persisted_raw = fs::read_to_string(&settings_path).expect("settings.json saved");
    let reloaded_settings = AppSettings::load_json(&persisted_raw).expect("parse settings");
    assert_eq!(reloaded_settings.automation.extra_scripts.len(), 1);

    // Fresh EditorApp restart loads the persisted manual script!
    let mut app2 = EditorApp::new_without_demo_media(sample_script());
    app2.apply_preloaded_settings(&settings_path, reloaded_settings);
    ensure_loaded(&mut app2);
    let custom_script_id = app2
        .automation
        .host
        .scripts()
        .iter()
        .find(|s| s.name == "Custom Persisted Macro")
        .expect("persisted manual script reloaded")
        .script_id
        .clone();
    assert!(
        app2.shell
            .automation_macros
            .iter()
            .any(|m| m.menu_path == "Custom Persisted Action")
    );

    // Remove removes from host AND settings.json.
    app2.shell.automation_script_action_id = Some(custom_script_id);
    app2.execute_command("dialog/automation/remove")
        .expect("remove manual script");
    assert_eq!(
        app2.shell.settings.automation.extra_scripts,
        Vec::<String>::new()
    );
    let after_raw = fs::read_to_string(&settings_path).expect("settings updated");
    let after_settings = AppSettings::load_json(&after_raw).expect("parse updated settings");
    assert_eq!(
        after_settings.automation.extra_scripts,
        Vec::<String>::new()
    );
}
