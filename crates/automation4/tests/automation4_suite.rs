use std::collections::HashMap;
use std::fs;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use ass_core::{AssEvent, AssTime, EventKind, ScriptFile};
use automation4::{
    AutomationError, AutomationHost, AutomationPathContext, AutomationSandboxPolicy,
    AutomationVideoContext, LuaControlClass, LuaDialogResult, LuaDialogValue, MacroLogLevel,
    MacroRunContext, MacroStep,
};
use tempfile::TempDir;

fn sample_script() -> ScriptFile {
    let mut script = ScriptFile::new_default();
    let ev = script.ensure_events_section_mut();
    ev.push_event(AssEvent::dialogue(
        AssTime::from_ms_rounded(1000),
        AssTime::from_ms_rounded(3000),
        r"{\pos(100,200)}Hello world",
    ));
    ev.push_event(AssEvent::dialogue(
        AssTime::from_ms_rounded(4000),
        AssTime::from_ms_rounded(6000),
        "Second line",
    ));
    let mut comment = AssEvent::dialogue(
        AssTime::from_ms_rounded(7000),
        AssTime::from_ms_rounded(8000),
        "Comment line",
    );
    comment.set_kind(EventKind::Comment);
    ev.push_event(comment);
    script
}

fn isolated_host(dirs: &[&std::path::Path], policy: AutomationSandboxPolicy) -> AutomationHost {
    let mut host = AutomationHost::new(policy, false);
    host.set_isolated_dirs(
        dirs.iter().map(|d| d.to_path_buf()).collect(),
        dirs.iter().map(|d| d.to_path_buf()).collect(),
        Vec::new(),
    );
    host.reload_all().expect("reload");
    host
}

#[test]
fn discovery_globals_submenus_reload_and_remove() {
    let tmp = TempDir::new().expect("tempdir");
    let autoload = tmp.path().join("autoload");
    fs::create_dir_all(&autoload).expect("mkdir");
    let script_path = autoload.join("sample_macro.lua");
    fs::write(
        &script_path,
        r#"
script_name = "My Sample Script"
script_description = "Does cool things"
script_author = "Tester"
script_version = "2.1"
script_namespace = "sample.ns"

aegisub.register_macro("Tools/Sub/Do Thing", "Action desc", function(subs, sel) end)
aegisub.register_filter("Clean Export", "Filter desc", 50, function(subs, cfg) end)
"#,
    )
    .expect("write lua");

    let mut host = isolated_host(&[&autoload], AutomationSandboxPolicy::default());
    assert_eq!(host.scripts().len(), 1);
    let info = host.scripts()[0];
    let script_id = info.script_id.clone();
    assert_eq!(info.name, "My Sample Script");
    assert_eq!(info.description, "Does cool things");
    assert_eq!(info.author, "Tester");
    assert_eq!(info.version, "2.1");
    assert_eq!(info.namespace, "sample.ns");
    assert!(info.load_error.is_none());

    assert_eq!(host.macros().len(), 1);
    assert_eq!(host.macros()[0].name, "Tools/Sub/Do Thing");
    assert_eq!(host.filters().len(), 1);
    assert_eq!(host.filters()[0].name, "Clean Export");

    assert!(host.remove_script(&script_id));
    assert_eq!(host.macros(), []);

    host.load_script(&script_path).expect("reload explicit");
    assert_eq!(host.macros().len(), 1);

    let filter_id = host.filters()[0].filter_id.clone();
    let res = host
        .run_filter(&filter_id, &sample_script(), None)
        .expect("run filter");
    assert_eq!(res.filter_name, "Clean Export");
}

#[test]
fn subs_userdata_1_indexed_all_operations_and_selection_roundtrip() {
    let tmp = TempDir::new().expect("tempdir");
    let p = tmp.path().join("subs_ops.lua");
    fs::write(
        &p,
        r#"
script_name = "Subs Ops"
local function run(subs, sel, act)
    local initial_len = #subs
    assert(subs.n == initial_len, "subs.n must match #subs")
    local first_diag = subs[sel[1]]
    assert(first_diag.class == "dialogue")
    assert(first_diag.start_time == 1000)
    assert(first_diag.end_time == 3000)

    -- Replace active line
    first_diag.text = "Edited first"
    subs[sel[1]] = first_diag

    -- Append via subs[0] = line
    local appended = table.copy(first_diag)
    appended.text = "ViaZero"
    subs[0] = appended

    -- Insert via subs[-sel[1]] = line (insert before first dialogue)
    local before_first = table.copy(first_diag)
    before_first.text = "InsertedBefore"
    subs[-sel[1]] = before_first

    -- Append via subs.append AND subs:append
    local tail1 = table.copy(first_diag); tail1.text = "TailDot"
    local tail2 = table.copy(first_diag); tail2.text = "TailColon"
    subs.append(tail1)
    subs:append(tail2)

    -- Delete the old comment line (original 3rd dialogue moved by 1 insert -> sel[1]+3)
    subs.delete({sel[1] + 3})
    -- Delete last appended line via subs[#subs] = nil
    subs[#subs] = nil

    -- Update selection to point to new lines
    return { sel[1], sel[1] + 1 }, sel[1] + 1
end
aegisub.register_macro("Subs/Ops", "Test subs", run)
"#,
    )
    .expect("write");

    let mut host = AutomationHost::new(AutomationSandboxPolicy::default(), false);
    host.set_isolated_dirs(Vec::new(), Vec::new(), vec![p]);
    host.reload_all().expect("reload");

    let script = sample_script();
    let macro_id = host.macros()[0].macro_id.clone();
    let session = host
        .start_macro(
            &macro_id,
            &script,
            &[0],
            Some(0),
            MacroRunContext::default(),
        )
        .expect("start");
    let (next, step) = session.step_initial().expect("run");
    assert!(next.is_none());
    let MacroStep::Finished(out) = step else {
        panic!("expected finished, got {step:?}");
    };
    let texts: Vec<&str> = out.script.events().map(ass_core::AssEvent::text).collect();
    assert_eq!(
        texts,
        vec![
            "InsertedBefore",
            "Edited first",
            "Second line",
            "ViaZero",
            "TailDot"
        ]
    );
    assert_eq!(out.selected_events, Some(vec![0, 1]));
    assert_eq!(out.active_event, Some(1));
}

#[test]
#[allow(clippy::too_many_lines)]
fn dialog_display_all_classes_sequential_and_cancel() {
    let tmp = TempDir::new().expect("tempdir");
    let p = tmp.path().join("dialogs.lua");
    fs::write(
        &p,
        r##"
script_name = "Dialog Multi"
local function run(subs, sel)
    local cfg1 = {
        { class = "label", x = 0, y = 0, width = 2, height = 1, label = "Header" },
        { class = "edit", name = "e", x = 0, y = 1, text = "abc" },
        { class = "intedit", name = "i", x = 1, y = 1, value = 10, min = 0, max = 100 },
        { class = "floatedit", name = "f", x = 0, y = 2, value = 1.5 },
        { class = "textbox", name = "t", x = 0, y = 3, width = 2, height = 2, text = "multi" },
        { class = "dropdown", name = "d", x = 0, y = 5, items = {"A", "B"}, value = "A" },
        { class = "checkbox", name = "cb", x = 1, y = 5, label = "Enable", value = false },
        { class = "color", name = "col", x = 0, y = 6, value = "#112233" },
        { class = "coloralpha", name = "cola", x = 1, y = 6, value = "#11223344" },
        { class = "alpha", name = "alp", x = 0, y = 7, value = "#80" },
    }
    local btn1, res1 = aegisub.dialog.display(cfg1, {"&Next", "&Abort"}, { ok = "&Next", cancel = "&Abort" })
    assert(btn1 == "&Next")
    assert(res1.e == "updated" and res1.i == 42 and res1.cb == true and res1.d == "B")

    local cfg2 = {
        { class = "edit", name = "confirm", x = 0, y = 0, text = "ok" },
    }
    local btn2, res2 = aegisub.dialog.display(cfg2)
    if not btn2 then
        aegisub.cancel()
        return
    end
    local l = subs[sel[1]]
    l.text = res1.e .. ":" .. res2.confirm .. ":" .. res1.col .. ":" .. res1.alp
    subs[sel[1]] = l
    aegisub.log("Applied %s", l.text)
end
aegisub.register_macro("Dialog/All", "Test all", run)
"##,
    )
    .expect("write");

    let mut host = AutomationHost::new(AutomationSandboxPolicy::default(), false);
    host.set_isolated_dirs(Vec::new(), Vec::new(), vec![p]);
    host.reload_all().expect("reload");

    let script = sample_script();
    let macro_id = host.macros()[0].macro_id.clone();

    // Run 1: complete both dialogs
    let s0 = host
        .start_macro(
            &macro_id,
            &script,
            &[0],
            Some(0),
            MacroRunContext::default(),
        )
        .expect("start");
    let (s1, step1) = s0.step_initial().expect("step1");
    let MacroStep::ShowDialog(spec1) = step1 else {
        panic!("expected ShowDialog 1");
    };
    assert_eq!(spec1.controls.len(), 10);
    assert_eq!(spec1.controls[9].class, LuaControlClass::Alpha);

    let mut vals1 = HashMap::new();
    vals1.insert("e".to_owned(), LuaDialogValue::Text("updated".to_owned()));
    vals1.insert("i".to_owned(), LuaDialogValue::Int(42));
    vals1.insert("cb".to_owned(), LuaDialogValue::Bool(true));
    vals1.insert("d".to_owned(), LuaDialogValue::Text("B".to_owned()));
    let (s2, step2) = s1
        .expect("session1")
        .resume_dialog(Some(&LuaDialogResult {
            pressed_button: Some("&Next".to_owned()),
            values: vals1.clone(),
        }))
        .expect("resume1");
    let MacroStep::ShowDialog(spec2) = step2 else {
        panic!("expected ShowDialog 2");
    };
    assert!(!spec2.custom_buttons_provided);

    let mut vals2 = HashMap::new();
    vals2.insert("confirm".to_owned(), LuaDialogValue::Text("yes".to_owned()));
    let (done, step3) = s2
        .expect("session2")
        .resume_dialog(Some(&LuaDialogResult {
            pressed_button: Some("OK".to_owned()),
            values: vals2,
        }))
        .expect("resume2");
    assert!(done.is_none());
    let MacroStep::Finished(out) = step3 else {
        panic!("expected finished");
    };
    assert_eq!(
        out.script.events().next().expect("ev0").text(),
        "updated:yes:#112233:#80"
    );
    assert_eq!(out.logs[0].level, MacroLogLevel::Info);
    assert!(out.logs[0].message.contains("updated:yes"));

    // Run 2: cancel second dialog via None ([X]/Esc) -> Cancelled with zero edits
    let c0 = host
        .start_macro(
            &macro_id,
            &script,
            &[0],
            Some(0),
            MacroRunContext::default(),
        )
        .expect("start");
    let (c1, _) = c0.step_initial().expect("s1");
    let (c2, _) = c1
        .expect("s1")
        .resume_dialog(Some(&LuaDialogResult {
            pressed_button: Some("&Next".to_owned()),
            values: vals1,
        }))
        .expect("r1");
    let (c_end, cancel_step) = c2.expect("s2").resume_dialog(None).expect("cancel r2");
    assert!(c_end.is_none());
    assert!(matches!(cancel_step, MacroStep::Cancelled { .. }));
}

#[test]
#[allow(clippy::too_many_lines)]
fn sandbox_blocks_dangerous_apis_traversal_infinite_loops_memory_and_cancel() {
    let tmp = TempDir::new().expect("tempdir");
    let autoload = tmp.path().join("autoload");
    let include = tmp.path().join("include");
    fs::create_dir_all(&autoload).expect("mkdir autoload");
    fs::create_dir_all(&include).expect("mkdir include");
    fs::write(tmp.path().join("secret.lua"), "SECRET = 99").expect("secret");
    fs::write(include.join("helper.lua"), "HELPER_VAL = 123").expect("helper");

    let script_path = autoload.join("security.lua");
    fs::write(
        &script_path,
        r#"
script_name = "Security"
include("helper.lua")

local function test_sandbox(subs, sel)
    assert(os.execute == nil, "os.execute must be nil")
    assert(io == nil, "io must be nil")
    assert(dofile == nil, "dofile must be nil")
    assert(loadfile == nil, "loadfile must be nil")
    assert(package.loadlib == nil, "package.loadlib must be nil")
    assert(HELPER_VAL == 123, "safe include failed")
    local l = subs[sel[1]]
    l.text = "safe"
    subs[sel[1]] = l
end

local function test_traversal(subs, sel)
    include("../secret.lua")
end

local function test_inf_loop(subs, sel)
    while true do end
end

local function test_mem_bomb(subs, sel)
    local t = {}
    local s = string.rep("x", 1024 * 1024)
    for i = 1, 256 do
        t[i] = s .. tostring(i)
    end
end

local function test_cancel_flag(subs, sel)
    for i = 1, 10000000 do
        if aegisub.progress.is_cancelled() then
            aegisub.cancel()
        end
    end
end

aegisub.register_macro("Sec/Safe", "", test_sandbox)
aegisub.register_macro("Sec/Traversal", "", test_traversal)
aegisub.register_macro("Sec/Loop", "", test_inf_loop)
aegisub.register_macro("Sec/Mem", "", test_mem_bomb)
aegisub.register_macro("Sec/Cancel", "", test_cancel_flag)
"#,
    )
    .expect("write");

    let mut host = AutomationHost::new(
        AutomationSandboxPolicy {
            memory_limit_bytes: 16 * 1024 * 1024,
            max_instructions: 200_000,
            max_wall_time: Duration::from_secs(2),
            safe_sandbox: true,
            trace_level: 3,
        },
        false,
    );
    host.set_isolated_dirs(vec![autoload], vec![include], Vec::new());
    host.reload_all().expect("reload");

    let script = sample_script();
    let find_id = |name: &str| -> String {
        host.macros()
            .iter()
            .find(|m| m.name == name)
            .expect("macro")
            .macro_id
            .clone()
    };

    // Safe include + stripped unsafe APIs succeed
    let (_, step_safe) = host
        .start_macro(
            &find_id("Sec/Safe"),
            &script,
            &[0],
            Some(0),
            MacroRunContext::default(),
        )
        .expect("start safe")
        .step_initial()
        .expect("run safe");
    assert!(matches!(step_safe, MacroStep::Finished(_)));

    // Traversal blocked
    let err_trav = host
        .start_macro(
            &find_id("Sec/Traversal"),
            &script,
            &[0],
            Some(0),
            MacroRunContext::default(),
        )
        .expect("start trav")
        .step_initial()
        .expect_err("traversal must fail");
    assert!(
        matches!(err_trav, AutomationError::SandboxViolation(_)),
        "expected SandboxViolation, got {err_trav:?}"
    );

    // Infinite loop inside coroutine triggers ResourceLimit
    let err_loop = host
        .start_macro(
            &find_id("Sec/Loop"),
            &script,
            &[0],
            Some(0),
            MacroRunContext::default(),
        )
        .expect("start loop")
        .step_initial()
        .expect_err("loop must fail");
    assert!(
        matches!(err_loop, AutomationError::ResourceLimit(_)),
        "expected ResourceLimit, got {err_loop:?}"
    );

    // Memory bomb triggers ResourceLimit
    let err_mem = host
        .start_macro(
            &find_id("Sec/Mem"),
            &script,
            &[0],
            Some(0),
            MacroRunContext::default(),
        )
        .expect("start mem")
        .step_initial()
        .expect_err("mem bomb must fail");
    assert!(
        matches!(err_mem, AutomationError::ResourceLimit(_)),
        "expected ResourceLimit, got {err_mem:?}"
    );

    // Cancel flag cancels cleanly
    let cancel = Arc::new(AtomicBool::new(true));
    let (_, step_cancel) = host
        .start_macro(
            &find_id("Sec/Cancel"),
            &script,
            &[0],
            Some(0),
            MacroRunContext {
                cancel_flag: Some(cancel),
                ..MacroRunContext::default()
            },
        )
        .expect("start cancel")
        .step_initial()
        .expect("cancel step");
    assert!(matches!(step_cancel, MacroStep::Cancelled { .. }));
}

#[test]
#[allow(clippy::too_many_lines)]
fn stdlib_karaskel_re_unicode_cleantags_video_clipboard_decode_path_and_validation() {
    let tmp = TempDir::new().expect("tempdir");
    let p = tmp.path().join("full_api.lua");
    fs::write(
        &p,
        r#"
include("karaskel.lua")
include("utils.lua")
include("unicode.lua")
include("cleantags.lua")
local re = require("aegisub.re")
local clip = require("aegisub.clipboard")

script_name = "Full API"

local function run(subs, sel)
    local meta, styles = karaskel.collect_head(subs)
    local l = subs[sel[1]]
    karaskel.preproc_line(subs, meta, styles, l)
    assert(meta.res_x == 1920 and meta.res_y == 1080)
    assert(l.text_stripped == "Hello world")

    -- aegisub.re
    local m = re.match("Tiếng Việt 2026", "([a-zA-Z]+)\\s+(\\d+)")
    assert(m ~= nil and m[3].str == "2026")
    local replaced = re.sub("foo 123 bar", "(\\d+)", "[\\1]")
    assert(replaced == "foo [123] bar")

    -- unicode
    assert(unicode.len("Ánh sáng") == 8)
    assert(unicode.to_upper_case("việt") == "VIỆT")

    -- cleantags
    assert(cleantags("{}{\\pos(1,2)}{\\bord3}Hi") == "{\\pos(1,2)\\bord3}Hi")

    -- bit
    assert(bit.band(0xF0, 0x3C) == 0x30)

    -- video & paths
    local vw, vh = aegisub.video_size()
    assert(vw == 1920 and vh == 1080)
    assert(aegisub.frame_from_ms(1000) == 24)
    assert(#aegisub.keyframes() == 2)
    local dp = aegisub.decode_path("?script/out.txt")
    assert(dp:find("sub.ass") == nil and dp:find("out.txt") ~= nil)

    -- text_extents
    local st = styles["Default"]
    local w, h = aegisub.text_extents(st, "Hello")
    assert(w >= 0 and h >= 0)

    -- clipboard
    assert(clip.get() == "init_clip")
    clip.set("from_lua")

    aegisub.debug.out("debug line %d", 7)
    l.text = replaced
    subs[sel[1]] = l
end

local function validate(subs, sel)
    return #sel > 0
end

aegisub.register_macro("API/Test", "Test all APIs", run, validate)
"#,
    )
    .expect("write");

    let mut host = AutomationHost::new(AutomationSandboxPolicy::default(), true);
    host.set_isolated_dirs(Vec::new(), Vec::new(), vec![p]);
    host.reload_all().expect("reload");
    host.set_clipboard_text("init_clip");

    let script = sample_script();
    let api_id = host
        .macros()
        .iter()
        .find(|m| m.name == "API/Test")
        .expect("api macro")
        .macro_id
        .clone();

    let val_empty = host.validate_all_macros(&script, &[], None);
    assert_eq!(val_empty.get(&api_id), Some(&false));
    let val_one = host.validate_all_macros(&script, &[0], Some(0));
    assert_eq!(val_one.get(&api_id), Some(&true));

    let video = AutomationVideoContext {
        width: 1920,
        height: 1080,
        aspect_ratio: 16.0 / 9.0,
        aspect_ratio_type: 0,
        fps_num: 24_000,
        fps_den: 1_000,
        frame_times_ms: Vec::new(),
        keyframes: vec![0, 50],
    };
    let paths = AutomationPathContext {
        script_path: Some(tmp.path().join("sub.ass")),
        ..AutomationPathContext::default()
    };

    let (_, step) = host
        .start_macro(
            &api_id,
            &script,
            &[0],
            Some(0),
            MacroRunContext {
                video: Some(&video),
                paths: Some(paths),
                ..MacroRunContext::default()
            },
        )
        .expect("start api")
        .step_initial()
        .expect("run api");
    let MacroStep::Finished(out) = step else {
        panic!("expected finished, got {step:?}");
    };
    assert_eq!(
        out.script.events().next().expect("ev0").text(),
        "foo [123] bar"
    );
    assert_eq!(host.clipboard_text(), "from_lua");
    assert!(
        out.logs
            .iter()
            .any(|l| l.level == MacroLogLevel::Debug && l.message == "debug line 7")
    );
}

#[test]
fn bundled_scripts_use_hlouissub_author_and_default_autoload_excludes_appdata_user_dir() {
    let mut host = AutomationHost::new(AutomationSandboxPolicy::default(), true);
    if let Some(user_auto) = automation4::default_user_automation_dir() {
        let user_autoload = user_auto.join("autoload");
        assert!(
            !host.autoload_dirs().contains(&user_autoload),
            "default autoload dirs must not include AppData user directory: {:?}",
            host.autoload_dirs()
        );
    }
    if let Some(exe_auto) = automation4::default_exe_automation_dir() {
        assert_eq!(host.autoload_dirs(), &[exe_auto.join("autoload")]);
    }

    host.set_isolated_dirs(Vec::new(), Vec::new(), Vec::new());
    host.reload_all().expect("reload bundled");
    assert_eq!(host.scripts().len(), 11);
    assert_eq!(host.macros().len(), 11);
    for info in host.scripts() {
        assert!(info.is_bundled);
        assert_eq!(info.author, "HLouisSub");
        assert_eq!(info.version, "1.0.0");
        assert!(info.load_error.is_none());
    }

    // External Lua script with interactive dialog + validation function still works end-to-end.
    let tmp = TempDir::new().expect("tempdir");
    let fade_lua = tmp.path().join("ext_fade.lua");
    fs::write(
        &fade_lua,
        r#"
script_name = "External Fade"
script_author = "Tester"
local function run_add_fade(subs, sel)
    local cfg = {
        { class = "intedit", name = "fade_in", x = 0, y = 0, width = 1, height = 1, value = 300 },
        { class = "intedit", name = "fade_out", x = 1, y = 0, width = 1, height = 1, value = 300 },
    }
    local btn, res = aegisub.dialog.display(cfg, {"&Apply", "&Cancel"}, { ok = "&Apply", cancel = "&Cancel" })
    if not btn then return end
    local tag = string.format("{\\fad(%d,%d)}", res.fade_in or 0, res.fade_out or 0)
    for _, idx in ipairs(sel) do
        local line = subs[idx]
        line.text = tag .. line.text
        subs[idx] = line
    end
end
aegisub.register_macro("Ext/Fade", "desc", run_add_fade, function(_, sel) return #sel > 0 end)
"#,
    )
    .expect("write lua");

    let mut ext_host = AutomationHost::new(AutomationSandboxPolicy::default(), false);
    ext_host.set_isolated_dirs(Vec::new(), Vec::new(), vec![fade_lua]);
    ext_host.reload_all().expect("reload ext");
    let fade_id = ext_host.macros()[0].macro_id.clone();
    let script = sample_script();
    assert_eq!(
        ext_host
            .validate_all_macros(&script, &[], None)
            .get(&fade_id),
        Some(&false)
    );

    let s0 = ext_host
        .start_macro(&fade_id, &script, &[1], Some(1), MacroRunContext::default())
        .expect("start fade");
    let (s1, step1) = s0.step_initial().expect("dialog");
    let MacroStep::ShowDialog(spec) = step1 else {
        panic!("expected fade dialog");
    };
    assert_eq!(spec.buttons.len(), 2);

    let mut vals = HashMap::new();
    vals.insert("fade_in".to_owned(), LuaDialogValue::Int(250));
    vals.insert("fade_out".to_owned(), LuaDialogValue::Int(500));

    let (_, done) = s1
        .expect("session")
        .resume_dialog(Some(&LuaDialogResult {
            pressed_button: Some("&Apply".to_owned()),
            values: vals,
        }))
        .expect("apply fade");
    let MacroStep::Finished(out) = done else {
        panic!("expected finished");
    };
    let ev1 = out.script.events().nth(1).expect("ev1");
    assert!(ev1.text().starts_with(r"{\fad(250,500)}Second line"));
}

#[test]
fn w14_sandbox_blocks_require_loaders_os_bytecode_and_absolute_include() {
    let tmp = TempDir::new().expect("tempdir");
    let autoload = tmp.path().join("autoload");
    let include = tmp.path().join("include");
    fs::create_dir_all(&autoload).expect("mkdir autoload");
    fs::create_dir_all(&include).expect("mkdir include");
    fs::write(tmp.path().join("escaped.lua"), "ESCAPED = true").expect("write escaped");
    fs::write(include.join("helper.lua"), "H = 1").expect("write helper");

    let escape_pattern = format!(
        "{}{}?.lua",
        tmp.path().to_string_lossy().replace('\\', "/"),
        "/"
    );
    let script_path = autoload.join("escape_checks.lua");
    fs::write(
        &script_path,
        format!(
            r#"
script_name = "Escape Checks"
local function run(subs, sel)
    assert(package.path == "", "package.path must be empty")
    assert(#package.loaders == 2, "package.loaders must only have preload + custom")
    assert(os.getenv == nil, "os.getenv must be nil")
    assert(os.date == nil, "os.date must be nil")
    assert(type(os.clock()) == "number")
    assert(type(os.time()) == "number")
    assert(type(os.difftime(10, 4)) == "number")

    -- Even if script mutates package.path, loader_Lua was removed so outside files cannot be required.
    package.path = {escape_pattern:?}
    local ok_req = pcall(require, "escaped")
    assert(not ok_req, "arbitrary external file must not be require-able via package.path")

    local f_ls, err_ls = loadstring("\27Lua\81\0")
    assert(f_ls == nil and err_ls ~= nil, "loadstring must reject Lua bytecode")
    local f_ld, err_ld = load(function() return "\27Lua" end)
    assert(f_ld == nil and err_ld ~= nil, "load must reject Lua bytecode reader chunks")
end

local function abs_slash(subs, sel) include("/helper.lua") end
local function abs_bslash(subs, sel) include("\\helper.lua") end
local function drive_rel(subs, sel) include("C:helper.lua") end
local function unc_inc(subs, sel) include("\\\\server\\share\\helper.lua") end

aegisub.register_macro("Sec/Inspect", "", run)
aegisub.register_macro("Sec/AbsSlash", "", abs_slash)
aegisub.register_macro("Sec/AbsBSlash", "", abs_bslash)
aegisub.register_macro("Sec/DriveRel", "", drive_rel)
aegisub.register_macro("Sec/Unc", "", unc_inc)
"#
        ),
    )
    .expect("write");

    let mut host = AutomationHost::new(AutomationSandboxPolicy::default(), false);
    host.set_isolated_dirs(vec![autoload], vec![include], Vec::new());
    host.reload_all().expect("reload");
    let script = sample_script();
    let find_id = |name: &str| -> String {
        host.macros()
            .iter()
            .find(|m| m.name == name)
            .expect("macro")
            .macro_id
            .clone()
    };

    let (_, step) = host
        .start_macro(
            &find_id("Sec/Inspect"),
            &script,
            &[0],
            Some(0),
            MacroRunContext::default(),
        )
        .expect("start")
        .step_initial()
        .expect("run");
    assert!(matches!(step, MacroStep::Finished(_)));

    for name in ["Sec/AbsSlash", "Sec/AbsBSlash", "Sec/DriveRel", "Sec/Unc"] {
        let err = host
            .start_macro(
                &find_id(name),
                &script,
                &[0],
                Some(0),
                MacroRunContext::default(),
            )
            .expect("start")
            .step_initial()
            .expect_err("must reject unsafe include path");
        assert!(
            matches!(err, AutomationError::SandboxViolation(_)),
            "{name} -> {err:?}"
        );
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn w14_sparse_tables_utf8_colors_reentrancy_and_isize_min() {
    let tmp = TempDir::new().expect("tempdir");
    let p = tmp.path().join("bounds_and_safety.lua");
    fs::write(
        &p,
        r##"
script_name = "Bounds"
local function make_sparse(val)
    local t = {}
    -- Pre-allocate 64 hash nodes with sizearray == 0 so setting 2^0..2^21 fits
    -- without rehashing and forces Lua's #t / raw_len() binary search to 2^21.
    for k = 1, 64 do
        t["k" .. k] = 1
    end
    for k = 1, 64 do
        t["k" .. k] = nil
    end
    local p = 1
    for _ = 1, 22 do
        t[p] = val
        p = p * 2
    end
    assert(#t >= 2000000, "expected huge sparse raw_len, got " .. tostring(#t))
    return t
end
local function sparse_dialog(subs, sel)
    aegisub.dialog.display(make_sparse({ class = "label", label = "x" }))
end
local function sparse_items(subs, sel)
    aegisub.dialog.display({{ class = "dropdown", name = "d", items = make_sparse("x") }})
end
local function sparse_buttons(subs, sel)
    aegisub.dialog.display({}, make_sparse("OK"))
end
local function sparse_append(subs, sel)
    subs.append(make_sparse(subs[sel[1]]))
end
local function sparse_delete(subs, sel)
    subs.delete(make_sparse(sel[1]))
end
local function sparse_ret_sel(subs, sel)
    return make_sparse(sel[1])
end
local function utf8_colors(subs, sel)
    local btn, res = aegisub.dialog.display({
        { class = "color", name = "c", value = "ábcd#1" },
        { class = "coloralpha", name = "ca", value = "#ábcd12" },
        { class = "alpha", name = "a", value = "á" },
    })
    local idx = sel[1]
    local l = subs[idx]
    l.text = tostring(res.c) .. "|" .. tostring(res.a)
    subs[idx] = l
end
local function reentrant_subs(subs, sel)
    local idx = sel[1]
    local old_len = #subs
    local line = subs[idx]
    local proxy = setmetatable({}, {
        __index = function(_, k)
            if k == "text" then
                subs:append(line)
                return "nested"
            end
            return line[k]
        end
    })
    subs[idx] = proxy
    assert(#subs == old_len + 1, "reentrant append during line read must succeed without panic")
    assert(subs[idx].text == "nested")
    local ok_min = pcall(function() subs[math.ldexp(-1, 63)] = line end)
    assert(not ok_min, "isize::MIN insert index must error cleanly without panic")
end

aegisub.register_macro("B/Dialog", "", sparse_dialog)
aegisub.register_macro("B/Items", "", sparse_items)
aegisub.register_macro("B/Buttons", "", sparse_buttons)
aegisub.register_macro("B/Append", "", sparse_append)
aegisub.register_macro("B/Delete", "", sparse_delete)
aegisub.register_macro("B/RetSel", "", sparse_ret_sel)
aegisub.register_macro("B/Utf8Colors", "", utf8_colors)
aegisub.register_macro("B/ReentrantAndMin", "", reentrant_subs)
"##,
    )
    .expect("write");

    let mut host = AutomationHost::new(AutomationSandboxPolicy::default(), false);
    host.set_isolated_dirs(Vec::new(), Vec::new(), vec![p]);
    host.reload_all().expect("reload");
    let script = sample_script();
    let find_id = |name: &str| -> String {
        host.macros()
            .iter()
            .find(|m| m.name == name)
            .expect("macro")
            .macro_id
            .clone()
    };

    for name in [
        "B/Dialog",
        "B/Items",
        "B/Buttons",
        "B/Append",
        "B/Delete",
        "B/RetSel",
    ] {
        let err = host
            .start_macro(
                &find_id(name),
                &script,
                &[0],
                Some(0),
                MacroRunContext::default(),
            )
            .expect("start")
            .step_initial()
            .expect_err("sparse table must fail safely");
        assert!(!format!("{err}").is_empty(), "{name}");
    }

    let (s1, step1) = host
        .start_macro(
            &find_id("B/Utf8Colors"),
            &script,
            &[0],
            Some(0),
            MacroRunContext::default(),
        )
        .expect("start utf8")
        .step_initial()
        .expect("dialog utf8");
    assert!(matches!(step1, MacroStep::ShowDialog(_)));
    let (_, done) = s1
        .expect("s1")
        .resume_dialog(Some(&LuaDialogResult {
            pressed_button: Some("OK".to_owned()),
            values: HashMap::new(),
        }))
        .expect("resume utf8");
    assert!(matches!(done, MacroStep::Finished(_)));

    let (_, done_re) = host
        .start_macro(
            &find_id("B/ReentrantAndMin"),
            &script,
            &[0],
            Some(0),
            MacroRunContext::default(),
        )
        .expect("start reentrant")
        .step_initial()
        .expect("run reentrant");
    assert!(matches!(done_re, MacroStep::Finished(_)));
}

#[test]
#[allow(clippy::too_many_lines)]
fn w14_margin_t_roundtrip_filter_lifecycle_reload_and_stdlib_fixes() {
    let tmp = TempDir::new().expect("tempdir");
    let p = tmp.path().join("p1_p2.lua");
    fs::write(
        &p,
        r#"
include("karaskel.lua")
include("utils.lua")
include("cleantags.lua")
local re = require("aegisub.re")
script_name = "W14 P1P2"

local function run_margin_and_stdlib(subs, sel)
    local meta, styles = karaskel.collect_head(subs)
    assert(meta.res_x == 1920 and styles["Default"] ~= nil)

    local idx = sel[1]
    local l = subs[idx]
    l.margin_t = 33
    subs[idx] = l
    local l2 = subs[idx]
    assert(l2.margin_t == 33, "margin_t edit must survive subs roundtrip")

    l2.margin_v = 44
    subs.append(l2)
    assert(subs[#subs].margin_v == 44)

    -- numeric max_count in re.sub must NOT collide with re.ICASE
    assert(re.sub("A a A a", "a", "x", 2) == "A x A x")
    assert(re.sub("A a A a", "a", "x", re.ICASE) == "x x x x")

    -- aegisub.log numeric level_hint
    aegisub.log(0.0, "lvl0 %d", 5)

    -- utils.frames(NaN) must terminate immediately without hanging
    local fn = 0/0
    local cnt = 0
    for _ in utils.frames(fn, 10, 1) do
        cnt = cnt + 1
    end
    assert(cnt == 0)

    -- clean_ass_tags must not merge {comment} onto unparenthesized tags like \fnArial
    local c = cleantags("{\\fnArial}{comment}Hi")
    assert(c == "{\\fnArial}{comment}Hi", "got: " .. c)
end

-- validation arg `false` (non-function) must not break eval_script_validations
aegisub.register_macro("W14/DisabledVal", "", function() end, false)
aegisub.register_macro("W14/Run", "", run_margin_and_stdlib, function(_, sel) return #sel > 0 end)
aegisub.register_filter("W14/InfFilter", "", 0, function(subs, cfg)
    while true do end
end)
aegisub.register_filter("W14/CancelFilter", "", 0, function(subs, cfg)
    aegisub.cancel()
end)
aegisub.register_filter("W14/TravFilter", "", 0, function(subs, cfg)
    include("../outside.lua")
end)
"#,
    )
    .expect("write");

    let mut host = AutomationHost::new(
        AutomationSandboxPolicy {
            max_instructions: 100_000,
            max_wall_time: Duration::from_secs(2),
            ..AutomationSandboxPolicy::default()
        },
        false,
    );
    host.set_isolated_dirs(Vec::new(), Vec::new(), vec![p.clone()]);
    host.reload_all().expect("reload");

    let script = sample_script();
    let val_map = host.validate_all_macros(&script, &[0], Some(0));
    let disabled_id = host
        .macros()
        .iter()
        .find(|m| m.name == "W14/DisabledVal")
        .expect("m1")
        .macro_id
        .clone();
    let run_id = host
        .macros()
        .iter()
        .find(|m| m.name == "W14/Run")
        .expect("m2")
        .macro_id
        .clone();
    assert_eq!(val_map.get(&disabled_id), Some(&true));
    assert_eq!(val_map.get(&run_id), Some(&true));

    let (_, step) = host
        .start_macro(&run_id, &script, &[0], Some(0), MacroRunContext::default())
        .expect("start")
        .step_initial()
        .expect("run");
    let MacroStep::Finished(out) = step else {
        panic!("expected finished");
    };
    assert_eq!(out.script.events().next().expect("e0").margin_v(), 33);
    assert_eq!(out.script.events().last().expect("last").margin_v(), 44);
    assert!(out.logs.iter().any(|l| l.message == "lvl0 5"));

    let find_filter = |name: &str| -> String {
        host.filters()
            .iter()
            .find(|f| f.name == name)
            .expect("filter")
            .filter_id
            .clone()
    };
    let err_filter = host
        .run_filter(&find_filter("W14/InfFilter"), &script, None)
        .expect_err("infinite filter must hit ResourceLimit");
    assert!(matches!(err_filter, AutomationError::ResourceLimit(_)));
    let err_cancel = host
        .run_filter(&find_filter("W14/CancelFilter"), &script, None)
        .expect_err("cancelled filter must map Cancelled");
    assert!(matches!(err_cancel, AutomationError::Cancelled));
    let err_trav = host
        .run_filter(&find_filter("W14/TravFilter"), &script, None)
        .expect_err("sandbox traversal in filter must map SandboxViolation");
    assert!(matches!(err_trav, AutomationError::SandboxViolation(_)));

    // reload_script with broken file registers broken script record and strips stale macros/filters.
    let sid = host.scripts()[0].script_id.clone();
    fs::remove_file(&p).expect("remove");
    assert!(host.reload_script(&sid).is_err());
    assert_eq!(host.macros(), []);
    assert_eq!(host.filters(), []);
    assert!(host.scripts().iter().any(|s| s.load_error.is_some()));
}
