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

#[test]
#[allow(clippy::too_many_lines)]
fn w14_p0_8_to_13_sandbox_escapes_pcall_dos_oom_and_refcell() {
    let tmp = TempDir::new().expect("tempdir");
    let lua_path = tmp.path().join("p0_security.lua");
    fs::write(
        &lua_path,
        r#"
script_name = "P0 Security"

local function test_require_os_io_and_newproxy(subs, sel)
    assert(newproxy == nil, "newproxy must be nil in sandbox")
    assert(debug == nil, "debug must be nil in sandbox")
    assert(package.searchpath == nil, "package.searchpath must be nil")
    assert(package.loaded.io == nil, "package.loaded.io must be nil")
    assert(package.loaded.jit == nil, "package.loaded.jit must be nil")
    assert(package.loaded.debug == nil, "package.loaded.debug must be nil")
    local os_req = require("os")
    assert(os_req.execute == nil, "require('os').execute must be nil")
    assert(os_req.remove == nil, "require('os').remove must be nil")
    assert(type(os_req.clock()) == "number")
    assert(not pcall(require, "io"), "require('io') must fail")
end

local function test_pcall_inf(subs, sel)
    while true do
        pcall(function() while true do end end)
    end
end

local function test_xpcall_inf(subs, sel)
    while true do
        xpcall(function() while true do end end, function() end)
    end
end

local function test_co_resume_inf(subs, sel)
    while true do
        local co = coroutine.create(function() while true do end end)
        coroutine.resume(co)
    end
end

local function test_pcall_cancel(subs, sel)
    pcall(function() aegisub.cancel() end)
    error("should not reach after cancel")
end

local function test_string_rep_empty_and_caps(subs, sel)
    assert(string.rep("", 2^31 - 1) == "", "empty rep must return immediately")
    assert(string.rep("ab", 0) == "")
    assert(string.rep("ab", 3) == "ababab")
    local ok_cnt = pcall(function() return string.rep("a", 2000000) end)
    assert(not ok_cnt, "string.rep > 1M count must error")
    local ok_bytes = pcall(function() return string.rep(string.rep("x", 1024), 40000) end)
    assert(not ok_bytes, "string.rep > 32 MiB must error")
end

local function test_table_insert_guards(subs, sel)
    local ok_neg = pcall(function() table.insert({}, -2^31 + 1, 1) end)
    assert(not ok_neg, "negative table.insert pos must error")
    local ok_oob = pcall(function() table.insert({1, 2}, 4, 9) end)
    assert(not ok_oob, "out-of-range table.insert pos must error")
    local t = {1, 3}
    table.insert(t, 2, 2)
    assert(t[1] == 1 and t[2] == 2 and t[3] == 3)
    local sp = {}
    for k = 1, 64 do sp["k" .. k] = 1 end
    for k = 1, 64 do sp["k" .. k] = nil end
    local p = 1
    for _ = 1, 21 do sp[p] = 1; p = p * 2 end
    local ok_sp = pcall(function() table.insert(sp, 1) end)
    assert(not ok_sp, "sparse table.insert must error")
end

local function test_table_sort_and_foreachi_guards(subs, sel)
    local sp = {}
    for k = 1, 64 do sp["k" .. k] = 1 end
    for k = 1, 64 do sp["k" .. k] = nil end
    local p = 1
    for _ = 1, 21 do sp[p] = 1; p = p * 2 end
    assert(not pcall(function() table.sort(sp) end), "sparse table.sort must error")
    assert(not pcall(function() table.foreachi(sp, tostring) end), "sparse table.foreachi must error")
    table.sort({1, 2, 3, 4}, function() while true do end end)
end

local function test_valid_patterns_still_work(subs, sel)
    assert(string.trim("  hello world \t ") == "hello world")
    local h, t = string.headtail("alpha beta gamma")
    assert(h == "alpha" and t == "beta gamma")
    local s, e, cap = string.find("pre {tag1} post", "(%b{})")
    assert(s == 5 and e == 10 and cap == "{tag1}")
    local f_m = string.match("foo bar", "%f[%a]bar")
    assert(f_m == "bar")
    local g_s, g_n = string.gsub("a1 b2", "(%a)(%d)", "%2:%1")
    assert(g_s == "1:a 2:b" and g_n == 2)
    local g_whole = string.gsub("abc", "abc", "[%1]")
    assert(g_whole == "[abc]")
    local collected = {}
    for w in string.gmatch("one two three", "%a+") do
        collected[#collected + 1] = w
    end
    assert(#collected == 3 and collected[2] == "two")
end

local function test_backtracking_find(subs, sel)
    string.find(string.rep("a", 30), "a*a*a*a*a*a*b")
end

local function test_backtracking_match(subs, sel)
    string.match(string.rep("a", 100000), "a*b")
end

local function test_backtracking_gsub(subs, sel)
    string.gsub(string.rep("a", 100000), "a*a*b", "")
end

local function test_backtracking_gmatch(subs, sel)
    for _ in string.gmatch(string.rep("a", 100000), "a*a*b") do end
end

local function test_re_caps(subs, sel)
    local re = require("aegisub.re")
    local big_120k = string.rep("a", 120000)
    assert(not pcall(re.gfind, big_120k, "a"), "re.gfind > 100k must fail")
    assert(not pcall(re.gmatch, big_120k, "(a)"), "re.gmatch > 100k must fail")
    local big_tpl = string.rep("X", 2048)
    assert(not pcall(re.sub, string.rep("a", 20000), "a", big_tpl), "re.sub > 32 MiB must fail")
end

local function test_dialog_total_items_cap(subs, sel)
    local cfg = {}
    local shared_items = {}
    for i = 1, 16000 do shared_items[i] = "i" end
    for c = 1, 5 do
        cfg[c] = { class = "dropdown", name = "d" .. c, items = shared_items }
    end
    aegisub.dialog.display(cfg)
end

local function test_subs_append_cap(subs, sel)
    local batch = {}
    local base = subs[1]
    for i = 1, 10000 do batch[i] = base end
    local args = {}
    for j = 1, 51 do args[j] = batch end
    subs.append(unpack(args))
end

local function test_logs_cap(subs, sel)
    local chunk = string.rep("L", 512 * 1024)
    for _ = 1, 9 do
        aegisub.log("%s", chunk)
    end
end

aegisub.register_macro("P0/RequireAndProxy", "", test_require_os_io_and_newproxy)
aegisub.register_macro("P0/PcallInf", "", test_pcall_inf)
aegisub.register_macro("P0/XpcallInf", "", test_xpcall_inf)
aegisub.register_macro("P0/CoResumeInf", "", test_co_resume_inf)
aegisub.register_macro("P0/PcallCancel", "", test_pcall_cancel)
aegisub.register_macro("P0/StringRep", "", test_string_rep_empty_and_caps)
aegisub.register_macro("P0/TableInsert", "", test_table_insert_guards)
aegisub.register_macro("P0/TableSortForeachi", "", test_table_sort_and_foreachi_guards)
aegisub.register_macro("P0/ValidPatterns", "", test_valid_patterns_still_work)
aegisub.register_macro("P0/BacktrackFind", "", test_backtracking_find)
aegisub.register_macro("P0/BacktrackMatch", "", test_backtracking_match)
aegisub.register_macro("P0/BacktrackGsub", "", test_backtracking_gsub)
aegisub.register_macro("P0/BacktrackGmatch", "", test_backtracking_gmatch)
aegisub.register_macro("P0/ReCaps", "", test_re_caps)
aegisub.register_macro("P0/DialogItemsCap", "", test_dialog_total_items_cap)
aegisub.register_macro("P0/SubsAppendCap", "", test_subs_append_cap)
aegisub.register_macro("P0/LogsCap", "", test_logs_cap)
"#,
    )
    .expect("write p0 lua");

    let mut host = AutomationHost::new(
        AutomationSandboxPolicy {
            memory_limit_bytes: 64 * 1024 * 1024,
            max_instructions: 150_000,
            max_wall_time: Duration::from_secs(2),
            safe_sandbox: true,
            trace_level: 3,
        },
        false,
    );
    host.set_isolated_dirs(Vec::new(), Vec::new(), vec![lua_path]);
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

    for ok_name in [
        "P0/RequireAndProxy",
        "P0/StringRep",
        "P0/TableInsert",
        "P0/ValidPatterns",
        "P0/ReCaps",
    ] {
        let (_, step) = host
            .start_macro(
                &find_id(ok_name),
                &script,
                &[0],
                Some(0),
                MacroRunContext::default(),
            )
            .expect("start")
            .step_initial()
            .expect("run");
        assert!(
            matches!(step, MacroStep::Finished(_)),
            "{ok_name}: {step:?}"
        );
    }

    for abort_name in [
        "P0/PcallInf",
        "P0/XpcallInf",
        "P0/CoResumeInf",
        "P0/TableSortForeachi",
        "P0/BacktrackFind",
        "P0/BacktrackMatch",
        "P0/BacktrackGsub",
        "P0/BacktrackGmatch",
        "P0/LogsCap",
    ] {
        let err = host
            .start_macro(
                &find_id(abort_name),
                &script,
                &[0],
                Some(0),
                MacroRunContext::default(),
            )
            .expect("start")
            .step_initial()
            .expect_err("must terminate with error");
        assert!(
            matches!(err, AutomationError::ResourceLimit(_)),
            "{abort_name}: expected ResourceLimit, got {err:?}"
        );
    }

    let (_, step_cancel) = host
        .start_macro(
            &find_id("P0/PcallCancel"),
            &script,
            &[0],
            Some(0),
            MacroRunContext::default(),
        )
        .expect("start cancel")
        .step_initial()
        .expect("cancel must unwind cleanly");
    assert!(matches!(step_cancel, MacroStep::Cancelled { .. }));

    let err_dlg = host
        .start_macro(
            &find_id("P0/DialogItemsCap"),
            &script,
            &[0],
            Some(0),
            MacroRunContext::default(),
        )
        .expect("start dlg")
        .step_initial()
        .expect_err("oversized total dialog items must fail");
    assert!(
        matches!(err_dlg, AutomationError::InvalidDialogSpec(_)),
        "{err_dlg:?}"
    );

    let err_subs = host
        .start_macro(
            &find_id("P0/SubsAppendCap"),
            &script,
            &[0],
            Some(0),
            MacroRunContext::default(),
        )
        .expect("start subs")
        .step_initial()
        .expect_err("oversized subs.append must fail");
    assert!(
        matches!(err_subs, AutomationError::SubsError(_)),
        "{err_subs:?}"
    );

    // P0 #12: validation function calling aegisub.register_macro must not RefCell-panic.
    let val_reg_path = tmp.path().join("val_reentrant.lua");
    fs::write(
        &val_reg_path,
        r#"
script_name = "Val Reentrant"
aegisub.register_macro(
    "Val/SelfReg",
    "",
    function() end,
    function()
        aegisub.register_macro("Val/Dynamic", "", function() end)
        return true
    end
)
"#,
    )
    .expect("write val reentrant");
    let mut val_host = AutomationHost::new(AutomationSandboxPolicy::default(), false);
    val_host.set_isolated_dirs(Vec::new(), Vec::new(), vec![val_reg_path]);
    val_host.reload_all().expect("reload");
    let vmap = val_host.validate_all_macros(&script, &[0], Some(0));
    assert_eq!(vmap.get(&val_host.macros()[0].macro_id), Some(&true));
}

#[test]
#[allow(clippy::too_many_lines)]
fn w14_p2_145_and_p1_34_chunk_mode_style_nan_callbacks_validation_margin_b_and_saturating_sub() {
    let tmp = TempDir::new().expect("tempdir");
    let cond_path = tmp.path().join("cond_and_style.lua");
    fs::write(
        &cond_path,
        r#"
include("karaskel.lua")
script_name = "Conditional & Fixes"

if aegisub.video_size() then
    aegisub.register_macro("Cond/VideoOnly", "", function(subs, sel)
        local l = subs[sel[1]]
        l.text = "WRONG_VIDEO"
        subs[sel[1]] = l
    end, function() return false end)
end

aegisub.register_macro("Cond/Always", "", function(subs, sel)
    local l = subs[sel[1]]
    l.text = "RIGHT_ALWAYS"
    subs[sel[1]] = l

    -- #34: margin_b-only edit preserved on replace AND append
    local mb_line = subs[sel[1]]
    mb_line.margin_b = 55
    subs[sel[1]] = mb_line
    assert(subs[sel[1]].margin_v == 55, "margin_b edit lost on replace")

    local app_line = subs[sel[1]]
    app_line.margin_b = 66
    subs.append(app_line)
    assert(subs[#subs].margin_v == 66, "margin_b edit lost on append")

    -- #34: preproc_line_text saturating_sub with huge negative start_time
    local dummy = { text = "{\\k10}a", start_time = -9223372036854775000, end_time = 100 }
    karaskel.preproc_line_text(dummy)
    assert(dummy.duration > 0)

    -- #145: non-finite style floats rejected cleanly
    local st_idx
    for i = 1, #subs do
        if subs[i].class == "style" then st_idx = i; break end
    end
    local st = subs[st_idx]
    st.fontsize = 0/0
    local ok_style = pcall(function() subs[st_idx] = st end)
    assert(not ok_style, "NaN fontsize in style must be rejected")
    local ok_ext = pcall(function() aegisub.text_extents({ fontsize = 1/0 }, "hi") end)
    assert(not ok_ext, "Inf fontsize in text_extents must be rejected")
end, function() return true end)
"#,
    )
    .expect("write cond lua");

    let mut host = AutomationHost::new(AutomationSandboxPolicy::default(), false);
    host.set_isolated_dirs(Vec::new(), Vec::new(), vec![cond_path]);
    host.reload_all().expect("reload");

    let script = sample_script();
    let always_id = host
        .macros()
        .iter()
        .find(|m| m.name == "Cond/Always")
        .expect("always macro")
        .macro_id
        .clone();
    let video = AutomationVideoContext {
        width: 1920,
        height: 1080,
        aspect_ratio: 16.0 / 9.0,
        aspect_ratio_type: 0,
        fps_num: 24_000,
        fps_den: 1_000,
        frame_times_ms: Vec::new(),
        keyframes: Vec::new(),
    };
    let (_, step) = host
        .start_macro(
            &always_id,
            &script,
            &[0],
            Some(0),
            MacroRunContext {
                video: Some(&video),
                ..MacroRunContext::default()
            },
        )
        .expect("start always")
        .step_initial()
        .expect("run always");
    let MacroStep::Finished(out) = step else {
        panic!("expected finished, got {step:?}");
    };
    assert_eq!(
        out.script.events().next().expect("ev0").text(),
        "RIGHT_ALWAYS"
    );
    assert_eq!(out.script.events().next().expect("ev0").margin_v(), 55);
    assert_eq!(out.script.events().last().expect("ev_last").margin_v(), 66);

    // #34: failed validation load/exec defaults to false (disabled), not true.
    let val_fail_path = tmp.path().join("val_fail.lua");
    fs::write(
        &val_fail_path,
        r#"
script_name = "Val Fail"
aegisub.register_macro("Val/FailOnLoadBudget", "", function() end, function() return true end)
"#,
    )
    .expect("write val fail");
    let mut val_fail_host = AutomationHost::new(AutomationSandboxPolicy::default(), false);
    val_fail_host.set_isolated_dirs(Vec::new(), Vec::new(), vec![val_fail_path]);
    val_fail_host.reload_all().expect("reload val fail");
    val_fail_host.set_policy(AutomationSandboxPolicy {
        max_instructions: 1,
        ..AutomationSandboxPolicy::default()
    });
    let fail_id = val_fail_host.macros()[0].macro_id.clone();
    let fail_map = val_fail_host.validate_all_macros(&script, &[0], Some(0));
    assert_eq!(fail_map.get(&fail_id), Some(&false));

    // #145: ChunkMode::Text rejects binary bytecode even with safe_sandbox = false.
    let bytecode_path = tmp.path().join("bytecode.lua");
    fs::write(&bytecode_path, b"\x1bLuaQ\x00\x01\x04\x04\x04\x08\x00").expect("write bc");
    let mut unsafe_host = AutomationHost::new(
        AutomationSandboxPolicy {
            safe_sandbox: false,
            ..AutomationSandboxPolicy::default()
        },
        false,
    );
    unsafe_host.set_isolated_dirs(Vec::new(), Vec::new(), vec![bytecode_path]);
    unsafe_host.reload_all().expect("reload bc");
    assert!(
        unsafe_host.scripts()[0].load_error.is_some(),
        "ChunkMode::Text must reject Lua bytecode chunks"
    );
}

#[test]
fn w14_p1_32_33_subs_cow_fast_delete_method_cache_and_validation_vm_cache() {
    use ass_core::AssTime;
    use std::sync::Arc;
    use std::time::Instant;

    let tmp = TempDir::new().expect("tempdir");

    // #33a: O(N) delete_range and delete_indices on 200k events.
    let mut big = ScriptFile::new_default();
    {
        let ev_sec = big.ensure_events_section_mut();
        for i in 0..200_000u32 {
            ev_sec.push_event(ass_core::AssEvent::dialogue(
                AssTime::from_cs(i * 10),
                AssTime::from_cs(i * 10 + 9),
                "line",
            ));
        }
    }
    let big_arc = Arc::new(big);
    let del_path = tmp.path().join("fast_del.lua");
    fs::write(
        &del_path,
        r#"
script_name = "Fast Delete & Cache"
local function run(subs, sel)
    assert(rawequal(subs.append, subs.append), "subs.append closure should be cached")
    assert(rawequal(subs.delete, subs.delete), "subs.delete closure should be cached")
    assert(rawequal(subs.deleterange, subs.deleterange), "subs.deleterange closure should be cached")
    assert(rawequal(subs.insert, subs.insert), "subs.insert closure should be cached")
    local first_ev = nil
    for i = 1, #subs do
        if subs[i].class == "dialogue" then
            first_ev = i
            assert(type(subs[i].extra) == "table", "lazy .extra still resolves to empty table")
            break
        end
    end
    subs.deleterange(first_ev, first_ev + 99999)
    subs.delete(first_ev, first_ev + 2)
end
aegisub.register_macro("Test/FastDel", "", run)
"#,
    )
    .expect("write fast_del");

    let mut del_host = AutomationHost::new(
        AutomationSandboxPolicy {
            max_wall_time: std::time::Duration::from_secs(10),
            ..AutomationSandboxPolicy::default()
        },
        false,
    );
    del_host.set_isolated_dirs(Vec::new(), Vec::new(), vec![del_path]);
    del_host.reload_all().expect("reload fast_del");
    let macro_id = del_host.macros()[0].macro_id.clone();

    let session = del_host
        .start_macro(&macro_id, &big_arc, &[], None, MacroRunContext::default())
        .expect("start fast_del");
    let run_t0 = Instant::now();
    let (_, step) = session.step_initial().expect("run fast_del");
    let elapsed = run_t0.elapsed();
    let MacroStep::Finished(out) = step else {
        panic!("expected Finished, got {step:?}");
    };
    let remaining_ev = out
        .script
        .events_section()
        .map_or(0, ass_core::model::EventsSection::event_count);
    assert_eq!(remaining_ev, 99_998);
    assert!(
        elapsed.as_millis() < 2000,
        "100k delete + into_script took too long: {elapsed:?}"
    );
}

#[test]
fn w14_p1_32_validation_vm_cache_reuses_vm_across_selection_changes() {
    use ass_core::AssTime;
    use std::sync::Arc;

    let tmp = TempDir::new().expect("tempdir");
    // #32: validate_all_macros_shared caches validation VMs & reflects changing active line cleanly.
    let val_path = tmp.path().join("cached_val.lua");
    fs::write(
        &val_path,
        r#"
script_name = "Cached Val"
load_count = (load_count or 0) + 1
local function proc(subs, sel) end
local function val(subs, sel, act)
    return act ~= nil and subs[act] ~= nil and subs[act].text == "enable" and load_count == 1
end
aegisub.register_macro("Val/Cached", "", proc, val)
"#,
    )
    .expect("write cached_val");
    let mut val_host = AutomationHost::new(AutomationSandboxPolicy::default(), false);
    val_host.set_isolated_dirs(Vec::new(), Vec::new(), vec![val_path]);
    val_host.reload_all().expect("reload val");
    let mut s = ScriptFile::new_default();
    s.ensure_events_section_mut()
        .push_event(ass_core::AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(100),
            "enable",
        ));
    s.ensure_events_section_mut()
        .push_event(ass_core::AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(200),
            "disable",
        ));
    let s_arc = Arc::new(s);
    let vid = val_host.macros()[0].macro_id.clone();
    let m1 = val_host.validate_all_macros_shared(Arc::clone(&s_arc), &[0], Some(0));
    assert_eq!(m1.get(&vid), Some(&true));
    let m2 = val_host.validate_all_macros_shared(Arc::clone(&s_arc), &[1], Some(1));
    assert_eq!(m2.get(&vid), Some(&false));
}

fn bg_test_host_and_script() -> (AutomationHost, ScriptFile) {
    let mut host = AutomationHost::new(AutomationSandboxPolicy::default(), false);
    host.load_script_source(
        "bg_test.lua",
        r#"
script_name = "BG Test"
local function run_dialog(subs, sel)
    aegisub.progress.title("BG Work")
    aegisub.progress.task("Step 1")
    aegisub.progress.set(50)
    local btn, res = aegisub.dialog.display({{class="edit", name="msg", value="hello"}})
    if btn then
        local idx = sel[1]
        local line = subs[idx]
        line.text = res.msg .. ":" .. tostring(aegisub.text_extents ~= nil)
        subs[idx] = line
    end
end
local function spin_loop(subs, sel)
    aegisub.progress.title("Spin")
    while not aegisub.progress.is_cancelled() do
        aegisub.progress.set(25)
    end
    aegisub.cancel()
end
aegisub.register_macro("BG/Dialog", "", run_dialog)
aegisub.register_macro("BG/Spin", "", spin_loop)
"#,
    )
    .expect("load_script_source");

    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(ass_core::AssEvent::dialogue(
            ass_core::AssTime::from_cs(0),
            ass_core::AssTime::from_cs(100),
            "orig",
        ));
    (host, script)
}

#[test]
fn w14_6b_ui_31_background_macro_runner_dialogs_and_progress() {
    use automation4::{BackgroundMacroEvent, LuaDialogResult, LuaDialogValue};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, mpsc::TryRecvError};
    use std::time::{Duration, Instant};

    fn assert_send<T: Send>() {}
    assert_send::<automation4::BackgroundMacroRunner>();

    let (host, script) = bg_test_host_and_script();
    let dialog_id = host.macros()[0].macro_id.clone();
    let wakeups = Arc::new(AtomicUsize::new(0));
    let wake_c = Arc::clone(&wakeups);
    let factory_thread_ok = Arc::new(AtomicBool::new(false));
    let ft_c = Arc::clone(&factory_thread_ok);
    let main_tid = std::thread::current().id();

    let runner = host
        .start_macro_background(
            &dialog_id,
            &script,
            &[0],
            Some(0),
            None,
            None,
            None,
            Some(Arc::new(move || {
                wake_c.fetch_add(1, Ordering::Relaxed);
            })),
            Some(Box::new(move || {
                ft_c.store(std::thread::current().id() != main_tid, Ordering::Relaxed);
                None
            })),
        )
        .expect("start_macro_background dialog");

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut got_dialog = None;
    while Instant::now() < deadline {
        match runner.try_recv() {
            Ok(BackgroundMacroEvent::ShowDialog(spec)) => {
                got_dialog = Some(spec);
                break;
            }
            Ok(other) => panic!("unexpected event before dialog: {other:?}"),
            Err(TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(5)),
            Err(TryRecvError::Disconnected) => panic!("worker disconnected prematurely"),
        }
    }
    assert!(got_dialog.is_some(), "expected ShowDialog");
    assert!(factory_thread_ok.load(Ordering::Relaxed));
    let snap = runner.progress_snapshot();
    assert_eq!(snap.title.as_deref(), Some("BG Work"));
    assert_eq!(snap.task.as_deref(), Some("Step 1"));
    assert_eq!(snap.progress, Some(0.5));
    assert!(wakeups.load(Ordering::Relaxed) >= 1);

    let mut values = HashMap::new();
    values.insert("msg".to_owned(), LuaDialogValue::Text("updated".to_owned()));
    runner
        .send_dialog_result(Some(LuaDialogResult {
            pressed_button: Some("OK".to_owned()),
            values,
        }))
        .expect("send_dialog_result");

    let mut finished = None;
    let deadline2 = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline2 {
        match runner.try_recv() {
            Ok(BackgroundMacroEvent::Finished(out)) => {
                finished = Some(out);
                break;
            }
            Ok(other) => panic!("unexpected event after resume: {other:?}"),
            Err(TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(5)),
            Err(TryRecvError::Disconnected) => panic!("worker disconnected prematurely"),
        }
    }
    runner.join();
    let out = finished.expect("Finished outcome");
    assert_eq!(
        out.script
            .events_section()
            .and_then(|s| s.events().next())
            .map(ass_core::AssEvent::text),
        Some("updated:true")
    );
}

#[test]
fn w14_6b_ui_31_background_macro_runner_cancel() {
    use automation4::BackgroundMacroEvent;
    use std::sync::mpsc::TryRecvError;
    use std::time::{Duration, Instant};

    let (host, script) = bg_test_host_and_script();
    let spin_id = host.macros()[1].macro_id.clone();
    let spin_runner = host
        .start_macro_background(&spin_id, &script, &[], None, None, None, None, None, None)
        .expect("start_macro_background spin");
    std::thread::sleep(Duration::from_millis(20));
    spin_runner.request_cancel();
    let cancel_deadline = Instant::now() + Duration::from_secs(5);
    let mut cancelled = false;
    while Instant::now() < cancel_deadline {
        match spin_runner.try_recv() {
            Ok(BackgroundMacroEvent::Cancelled { .. }) => {
                cancelled = true;
                break;
            }
            Ok(other) => panic!("unexpected event on cancel: {other:?}"),
            Err(TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(5)),
            Err(TryRecvError::Disconnected) => break,
        }
    }
    spin_runner.join();
    assert!(cancelled, "expected BackgroundMacroEvent::Cancelled");
}

fn build_karaskel_parity_lua(expected: &karaskel::KaraskelOutput) -> String {
    let line0 = &expected.lines[0];
    let syls0 = expected.line_syllables(line0);
    assert_eq!(syls0.len(), 3);
    let line1 = &expected.lines[1];

    format!(
        r#"
script_name = "Karaskel Parity"
local function approx(a, b, msg)
    assert(math.abs(a - b) < 1e-4, string.format("%s: got %.6f expected %.6f", msg, a, b))
end
local function run(subs, sel)
    local meta, styles = karaskel.collect_head(subs, false)
    approx(meta.res_x, {res_x:.6}, "meta.res_x")
    approx(meta.res_y, {res_y:.6}, "meta.res_y")

    local l0 = subs[sel[1]]
    karaskel.preproc_line(subs, meta, styles, l0)
    assert(l0.text_stripped == {line0_ts:?}, "line0 text_stripped: " .. tostring(l0.text_stripped))
    assert(l0.text_spacestripped == {line0_tss:?}, "line0 text_spacestripped")
    assert(l0.kara ~= nil, "kara missing")
    assert(l0.kara.n == 2, "kara.n: " .. tostring(l0.kara.n))
    assert(l0.kara[0] ~= nil and l0.kara[0].i == 0, "kara[0].i")
    assert(l0.kara[0].duration == 0 and l0.kara[0].text == "", "kara[0] empty pre")
    assert(l0.kara[1].i == 1, "kara[1].i")
    assert(l0.kara[1].duration == 100 and l0.kara[1].kdur == 10, "kara[1] dur")
    assert(l0.kara[1].text_stripped == {s1_ts:?}, "kara[1].text_stripped: " .. tostring(l0.kara[1].text_stripped))
    assert(l0.kara[1].text_spacestripped == {s1_tss:?}, "kara[1].text_spacestripped")
    assert(l0.kara[1].postspace == {s1_post:?}, "kara[1].postspace: " .. tostring(l0.kara[1].postspace))
    assert(l0.kara[2].prespace == {s2_pre:?}, "kara[2].prespace: " .. tostring(l0.kara[2].prespace))
    assert(l0.kara[2].text_stripped == {s2_ts:?}, "kara[2].text_stripped")
    assert(l0.kara[1].width > 0 and l0.kara[2].width > 0, "syl.width > 0")
    approx(l0.kara[1].width, {s1_w:.6}, "s1.width")
    approx(l0.kara[1].left, {s1_l:.6}, "s1.left")
    approx(l0.kara[1].center, {s1_c:.6}, "s1.center")
    approx(l0.kara[1].right, {s1_r:.6}, "s1.right")
    approx(l0.kara[2].width, {s2_w:.6}, "s2.width")
    approx(l0.kara[2].left, {s2_l:.6}, "s2.left")
    approx(l0.kara[2].center, {s2_c:.6}, "s2.center")
    approx(l0.kara[2].right, {s2_r:.6}, "s2.right")
    approx(l0.left, {l0_l:.6}, "l0.left")
    approx(l0.middle, {l0_m:.6}, "l0.middle")
    approx(l0.x, {l0_x:.6}, "l0.x")
    approx(l0.y, {l0_y:.6}, "l0.y")

    local l1 = subs[sel[2]]
    karaskel.preproc_line(subs, meta, styles, l1)
    assert(l1.text_stripped == {line1_ts:?}, "line1 un-trimmed text_stripped")
    assert(l1.text_spacestripped == {line1_tss:?}, "line1 text_spacestripped")

    l0.text = "PARITY_OK"
    subs[sel[1]] = l0
end
aegisub.register_macro("Karaskel/Parity", "", run)
"#,
        res_x = expected.meta.res_x,
        res_y = expected.meta.res_y,
        line0_ts = expected.line_text(line0),
        line0_tss = expected.line_text(line0).trim(),
        s1_ts = expected.syllable_text(&syls0[1]),
        s1_tss = expected.syllable_text_spacestripped(&syls0[1]),
        s1_post = expected.syllable_postspace(&syls0[1]),
        s2_pre = expected.syllable_prespace(&syls0[2]),
        s2_ts = expected.syllable_text(&syls0[2]),
        s1_w = syls0[1].width,
        s1_l = syls0[1].left,
        s1_c = syls0[1].center,
        s1_r = syls0[1].right,
        s2_w = syls0[2].width,
        s2_l = syls0[2].left,
        s2_c = syls0[2].center,
        s2_r = syls0[2].right,
        l0_l = line0.left,
        l0_m = line0.middle,
        l0_x = line0.x,
        l0_y = line0.y,
        line1_ts = expected.line_text(line1),
        line1_tss = expected.line_text(line1).trim(),
    )
}

#[test]
fn automation4_karaskel_matches_templater_model() {
    let raw = "\
[Script Info]
ScriptType: v4.00+
PlayResX: 1280
PlayResY: 720

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,20,30,40,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:02.50,Default,,0,0,0,,{\\k10}a {\\k20}b
Dialogue: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,{\\k10} a {\\k20}b 
";
    let script = ass_core::parse_ass(raw).value;
    let extents = karaskel::FontTextExtents::new();
    let expected = karaskel::preprocess_script(&script, &extents, false);
    assert_eq!(expected.lines.len(), 2);
    let lua_src = build_karaskel_parity_lua(&expected);

    let mut host = AutomationHost::new(AutomationSandboxPolicy::default(), false);
    host.load_script_source("karaskel_parity.lua", &lua_src)
        .expect("load parity script");
    let macro_id = host.macros()[0].macro_id.clone();
    let (_, step) = host
        .start_macro(
            &macro_id,
            &script,
            &[0, 1],
            Some(0),
            MacroRunContext::default(),
        )
        .expect("start parity")
        .step_initial()
        .expect("run parity");
    let MacroStep::Finished(out) = step else {
        panic!("expected Finished, got {step:?}");
    };
    assert_eq!(out.script.events().next().expect("ev0").text(), "PARITY_OK");
}

#[test]
fn automation4_karaskel_default_playres_384x288() {
    let mut host = AutomationHost::new(AutomationSandboxPolicy::default(), false);
    host.load_script_source(
        "playres_check.lua",
        r#"
script_name = "PlayRes Check"
local function run(subs, sel)
    local meta, _ = karaskel.collect_head(subs, false)
    local l = subs[sel[1]]
    l.text = tostring(math.floor(meta.res_x)) .. "x" .. tostring(math.floor(meta.res_y))
    subs[sel[1]] = l
end
aegisub.register_macro("PlayRes/Check", "", run)
"#,
    )
    .expect("load playres script");
    let macro_id = host.macros()[0].macro_id.clone();

    let cases = [
        (
            "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,test\n",
            "384x288",
        ),
        (
            "[Script Info]\nScriptType: v4.00+\nPlayResX: 1280\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,test\n",
            "1280x1024",
        ),
        (
            "[Script Info]\nScriptType: v4.00+\nPlayResY: 1024\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,test\n",
            "1280x1024",
        ),
    ];

    for (raw, expected) in cases {
        let script = ass_core::parse_ass(raw).value;
        let (_, step) = host
            .start_macro(
                &macro_id,
                &script,
                &[0],
                Some(0),
                MacroRunContext::default(),
            )
            .expect("start playres")
            .step_initial()
            .expect("run playres");
        let MacroStep::Finished(out) = step else {
            panic!("expected Finished, got {step:?}");
        };
        assert_eq!(out.script.events().next().expect("ev0").text(), expected);
    }
}

#[test]
fn re_lookbehind_and_backref_match_like_aegisub() {
    let mut script = sample_script();
    let mut host = AutomationHost::new(AutomationSandboxPolicy::default(), false);
    host.load_script_source(
        "re_fancy.lua",
        r#"
script_name = "RE Fancy"
local function run(subs, sel)
    local re = require("aegisub.re")

    -- Lookbehind after \N
    local sub1, n1 = re.sub("a\\N   b\\N\t c", "(?<=\\\\N)\\s+", "")
    assert(sub1 == "a\\Nb\\Nc" and n1 == 2, "lookbehind \\N sub failed: " .. tostring(sub1))

    -- Simple lookbehind
    local lb = re.find("xxab yy", "(?<=a)b")
    assert(lb and #lb == 1 and lb[1].str == "b" and lb[1].first == 4 and lb[1].last == 4)

    -- Backreference
    local br = re.match("hello bookkeeper", "(\\w)\\1")
    assert(br and br[1].str == "ll" and br[2].str == "l")

    -- Negative lookahead + compiled methods (gfind, gmatch, split)
    local compiled = re.compile("(?![x]).")
    local neg = compiled:match("xa")
    assert(neg and neg[1].str == "a" and neg[1].first == 2)

    local gf = {}
    for s, a, b in re.gfind("a1 b2 c3", "(?<=\\w)\\d") do
        gf[#gf + 1] = s .. ":" .. a .. "-" .. b
    end
    assert(table.concat(gf, ",") == "1:2-2,2:5-5,3:8-8")

    local gm = {}
    for w in re.gmatch("foo bbar", "(\\w)\\1") do
        gm[#gm + 1] = w
    end
    assert(table.concat(gm, ",") == "o,b")

    local sp = re.split("one,two,,three", "(?<=,)")
    assert(#sp == 4 and sp[1] == "one," and sp[2] == "two," and sp[3] == "," and sp[4] == "three")

    local l = subs[sel[1]]
    l.text = "FANCY_RE_OK"
    subs[sel[1]] = l
end
aegisub.register_macro("Test/FancyRE", "", run)
"#,
    )
    .expect("load fancy re script");
    let macro_id = host.macros()[0].macro_id.clone();
    let (_, step) = host
        .start_macro(
            &macro_id,
            &script,
            &[0],
            Some(0),
            MacroRunContext::default(),
        )
        .expect("start fancy re")
        .step_initial()
        .expect("run fancy re");
    let MacroStep::Finished(out) = step else {
        panic!("expected Finished, got {step:?}");
    };
    script = out.script;
    assert_eq!(script.events().next().expect("ev0").text(), "FANCY_RE_OK");
}

#[test]
fn re_fancy_fallback_backtrack_limit_errors_not_hangs() {
    let script = sample_script();
    let mut host = AutomationHost::new(AutomationSandboxPolicy::default(), false);
    host.load_script_source(
        "re_backtrack.lua",
        r#"
script_name = "RE Backtrack"
local function run(subs, sel)
    local re = require("aegisub.re")
    local evil = string.rep("a", 40) .. "b"

    -- Standard linear pattern still stays fast on regex crate
    local lin = re.find(evil, "(a+)+$")
    assert(lin == nil)

    -- Force fancy-regex VM backtracking via alternation + backreference + anchor; must fail via backtrack_limit cleanly
    local ok, err = pcall(re.find, evil, "^(a|aa)+([a])\\2c$")
    assert(not ok, "backtrack_limit must raise runtime error")
    assert(tostring(err):lower():find("backtrack"), "unexpected err: " .. tostring(err))

    local l = subs[sel[1]]
    l.text = "BOUNDED_OK"
    subs[sel[1]] = l
end
aegisub.register_macro("Test/REBacktrack", "", run)
"#,
    )
    .expect("load backtrack script");
    let macro_id = host.macros()[0].macro_id.clone();
    let started = std::time::Instant::now();
    let (_, step) = host
        .start_macro(
            &macro_id,
            &script,
            &[0],
            Some(0),
            MacroRunContext::default(),
        )
        .expect("start backtrack")
        .step_initial()
        .expect("run backtrack");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "backtrack limit check took {:?}",
        started.elapsed()
    );
    let MacroStep::Finished(out) = step else {
        panic!("expected Finished, got {step:?}");
    };
    assert_eq!(
        out.script.events().next().expect("ev0").text(),
        "BOUNDED_OK"
    );
}

#[test]
fn auto4_interpolate_clamps_pct() {
    let script = sample_script();
    let mut host = AutomationHost::new(AutomationSandboxPolicy::default(), false);
    host.load_script_source(
        "interp_clamp.lua",
        r#"
script_name = "Interp Clamp"
include("utils.lua")
local function run(subs, sel)
    assert(utils.interpolate(-0.5, 10, 20) == 10)
    assert(utils.interpolate(1.5, 10, 20) == 20)
    assert(utils.interpolate(0.5, 10, 20) == 15)
    assert(utils.interpolate_color(-1, "&H102030&", "&H405060&") == "&H102030&")
    assert(utils.interpolate_color(2, "&H102030&", "&H405060&") == "&H405060&")
    assert(utils.interpolate_alpha(-1, "&H20&", "&H80&") == "&H20&")
    assert(utils.interpolate_alpha(2, "&H20&", "&H80&") == "&H80&")
    local l = subs[sel[1]]
    l.text = "CLAMP_OK"
    subs[sel[1]] = l
end
aegisub.register_macro("Test/InterpClamp", "", run)
"#,
    )
    .expect("load clamp script");
    let macro_id = host.macros()[0].macro_id.clone();
    let (_, step) = host
        .start_macro(
            &macro_id,
            &script,
            &[0],
            Some(0),
            MacroRunContext::default(),
        )
        .expect("start clamp")
        .step_initial()
        .expect("run clamp");
    let MacroStep::Finished(out) = step else {
        panic!("expected Finished, got {step:?}");
    };
    assert_eq!(out.script.events().next().expect("ev0").text(), "CLAMP_OK");
}

#[test]
fn extract_color_alpha_override_returns_zero_rgb() {
    let script = sample_script();
    let mut host = AutomationHost::new(AutomationSandboxPolicy::default(), false);
    host.load_script_source(
        "extract_alpha.lua",
        r#"
script_name = "Extract Alpha"
include("utils.lua")
local function run(subs, sel)
    local r, g, b, a = utils.extract_color("&H80&")
    assert(r == 0 and g == 0 and b == 0 and a == 128)
    assert(utils.ass_color(r, g, b) == "&H000000&")
    local l = subs[sel[1]]
    l.text = "ALPHA_ZERO_RGB_OK"
    subs[sel[1]] = l
end
aegisub.register_macro("Test/ExtractAlpha", "", run)
"#,
    )
    .expect("load extract alpha");
    let macro_id = host.macros()[0].macro_id.clone();
    let (_, step) = host
        .start_macro(
            &macro_id,
            &script,
            &[0],
            Some(0),
            MacroRunContext::default(),
        )
        .expect("start extract alpha")
        .step_initial()
        .expect("run extract alpha");
    let MacroStep::Finished(out) = step else {
        panic!("expected Finished, got {step:?}");
    };
    assert_eq!(
        out.script.events().next().expect("ev0").text(),
        "ALPHA_ZERO_RGB_OK"
    );
}

#[test]
fn utils_lua_parity_auto4_vs_templater() {
    let script = sample_script();
    let mut host = AutomationHost::new(AutomationSandboxPolicy::default(), false);
    host.load_script_source(
        "utils_parity.lua",
        r#"
script_name = "Utils Parity"
include("utils.lua")
local function run(subs, sel)
    assert(utils.ass_style_color(255, 16, 32, 128) == "&H802010FF&")
    assert(utils.ass_style_color(255, 16, 32) == "&H002010FF&")
    local r, g, b, a = utils.extract_color("&H802010FF&")
    assert(r == 255 and g == 16 and b == 32 and a == 128)
    assert(utils.color_from_style("&H802010FF&") == "&H2010FF&")
    assert(utils.alpha_from_style("&H802010FF&") == "&H80&")
    assert(math.trim(15, 0, 10) == 10)
    local h, t = string.headtail("  one   two three")
    assert(h == "one" and t == "two three")
    local h2, t2 = string.headtail("   ")
    assert(h2 == "" and t2 == "")
    local l = subs[sel[1]]
    l.text = "UTILS_PARITY_OK"
    subs[sel[1]] = l
end
aegisub.register_macro("Test/UtilsParity", "", run)
"#,
    )
    .expect("load parity");
    let macro_id = host.macros()[0].macro_id.clone();
    let (_, step) = host
        .start_macro(
            &macro_id,
            &script,
            &[0],
            Some(0),
            MacroRunContext::default(),
        )
        .expect("start parity")
        .step_initial()
        .expect("run parity");
    let MacroStep::Finished(out) = step else {
        panic!("expected Finished, got {step:?}");
    };
    assert_eq!(
        out.script.events().next().expect("ev0").text(),
        "UTILS_PARITY_OK"
    );
}

struct MockExtents;

impl karaskel::TextExtents for MockExtents {
    fn extents(&self, _style: &ass_core::AssStyle, text: &str) -> karaskel::TextMetric {
        karaskel::TextMetric {
            width: 42.5 * (text.chars().count() as f64),
            height: 36.0,
            descent: 8.0,
            ext_lead: 2.0,
        }
    }
}

#[test]
fn filter_with_context_uses_real_video_and_text_extents() {
    let script = sample_script();
    let mut host = AutomationHost::new(AutomationSandboxPolicy::default(), false);
    host.load_script_source(
        "filter_ctx.lua",
        r#"
script_name = "Context Filter"
local function process(subs, config)
    local w, h, ar, art = aegisub.video_size()
    assert(w == 1920 and h == 1080)
    local ms = aegisub.ms_from_frame(24)
    local style, dlg_idx
    for i = 1, #subs do
        if subs[i].class == "style" and not style then
            style = subs[i]
        elseif subs[i].class == "dialogue" and not dlg_idx then
            dlg_idx = i
        end
    end
    local tw, th, td, te = aegisub.text_extents(style, "AB")
    local l = subs[dlg_idx]
    l.text = string.format("%dx%d|ms=%d|w=%.1f|tag=%s", w, h, ms, tw, tostring(config.tag))
    subs[dlg_idx] = l
end
aegisub.register_filter("Ctx Filter", "Uses real context", 0, process)
"#,
    )
    .expect("load context filter");
    let filter_id = host.filters()[0].filter_id.clone();
    let video = AutomationVideoContext {
        width: 1920,
        height: 1080,
        aspect_ratio: 16.0 / 9.0,
        aspect_ratio_type: 0,
        fps_num: 24,
        fps_den: 1,
        frame_times_ms: (0..=48).map(|f| f * 1000 / 24).collect(),
        keyframes: vec![0, 24],
    };
    let mut settings = HashMap::new();
    settings.insert(
        "tag".to_owned(),
        LuaDialogValue::Text("real_ctx".to_owned()),
    );
    let outcome = host
        .run_filter_with_context(
            &filter_id,
            &script,
            Some(&settings),
            MacroRunContext {
                video: Some(&video),
                text_extents: Some(std::rc::Rc::new(MockExtents)),
                ..MacroRunContext::default()
            },
        )
        .expect("run filter with context");
    assert_eq!(
        outcome.script.events().next().expect("ev0").text(),
        "1920x1080|ms=1000|w=85.0|tag=real_ctx"
    );
}

#[test]
fn dropdown_without_value_returns_empty_string() {
    let script = sample_script();
    let mut host = AutomationHost::new(AutomationSandboxPolicy::default(), false);
    host.load_script_source(
        "dropdown_default.lua",
        r#"
script_name = "Dropdown Default"
local function run(subs, sel)
    local btn, res = aegisub.dialog.display({
        { class = "dropdown", name = "no_val", items = {"Alpha", "Beta"} },
        { class = "dropdown", name = "with_val", items = {"Alpha", "Beta"}, value = "Beta" },
    })
    assert(btn == true)
    assert(res.no_val == "", "expected empty string for dropdown without value, got: " .. tostring(res.no_val))
    assert(res.with_val == "Beta")
    local l = subs[sel[1]]
    l.text = "DROPDOWN_EMPTY_OK"
    subs[sel[1]] = l
end
aegisub.register_macro("Test/DropdownDefault", "", run)
"#,
    )
    .expect("load dropdown script");
    let macro_id = host.macros()[0].macro_id.clone();
    let (session, step) = host
        .start_macro(
            &macro_id,
            &script,
            &[0],
            Some(0),
            MacroRunContext::default(),
        )
        .expect("start dropdown")
        .step_initial()
        .expect("yield dropdown");
    let MacroStep::ShowDialog(spec) = step else {
        panic!("expected ShowDialog, got {step:?}");
    };
    assert_eq!(spec.controls[0].class, LuaControlClass::Dropdown);
    assert_eq!(spec.controls[0].value, LuaDialogValue::Text(String::new()));
    assert_eq!(
        spec.controls[1].value,
        LuaDialogValue::Text("Beta".to_owned())
    );
    let dialog_res = LuaDialogResult {
        pressed_button: Some("OK".to_owned()),
        values: HashMap::new(),
    };
    let (_, step2) = session
        .expect("dialog session")
        .resume_dialog(Some(&dialog_res))
        .expect("resume dropdown");
    let MacroStep::Finished(out) = step2 else {
        panic!("expected Finished, got {step2:?}");
    };
    assert_eq!(
        out.script.events().next().expect("ev0").text(),
        "DROPDOWN_EMPTY_OK"
    );
}

#[test]
fn sandbox_blocks_string_dump_locks_string_metatable_and_guards_all_table_dos() {
    let script = sample_script();
    let mut host = AutomationHost::new(AutomationSandboxPolicy::default(), false);
    host.load_script_source(
        "sec_sandbox.lua",
        r#"
script_name = "Sec Sandbox"
local function run(subs, sel)
    assert(string.dump == nil, "string.dump must be nil")
    assert(("").dump == nil, "('').dump must be nil")
    assert(getmetatable("") == false, "getmetatable('') must be locked (false)")
    assert(not pcall(function() getmetatable("").__index = {} end), "string mt mutation must fail")

    -- string.rep empty fast-return and >1M count rejection
    assert(string.rep("", 2000000000) == "")
    assert(not pcall(function() return string.rep("x", 2000000) end))

    -- table.concat oversized range / output cap
    local big = {}
    for i = 1, 2049 do big[i] = string.rep("A", 16384) end
    assert(not pcall(function() return table.concat(big) end), "table.concat >32MiB must error")
    assert(not pcall(function() return table.concat({"a"}, ",", 1, 2000000000) end), "table.concat huge j must error")
    assert(table.concat({"x", "y"}, "-") == "x-y")

    -- table.remove / table.foreach / table.maxn valid & bounded
    local arr = {10, 20, 30}
    assert(table.remove(arr, 2) == 20 and #arr == 2)
    assert(not pcall(function() table.remove(arr, 0/0) end))
    local sum = 0
    table.foreach({a = 2, b = 3}, function(_, v) sum = sum + v end)
    assert(sum == 5)
    assert(table.maxn({[5] = "ok"}) == 5)

    local l = subs[sel[1]]
    l.text = "SEC_SANDBOX_OK"
    subs[sel[1]] = l
end
aegisub.register_macro("Test/SecSandbox", "", run)
"#,
    )
    .expect("load sec sandbox");
    let macro_id = host.macros()[0].macro_id.clone();
    let (_, step) = host
        .start_macro(
            &macro_id,
            &script,
            &[0],
            Some(0),
            MacroRunContext::default(),
        )
        .expect("start sec")
        .step_initial()
        .expect("run sec");
    let MacroStep::Finished(out) = step else {
        panic!("expected Finished, got {step:?}");
    };
    assert_eq!(out.script.events().next().unwrap().text(), "SEC_SANDBOX_OK");
}

#[test]
fn subs_append_empty_table_noop_selection_clear_vs_nil_and_button_ids_cap() {
    let script = sample_script();
    let initial_count = script.events().count();
    let mut host = AutomationHost::new(AutomationSandboxPolicy::default(), false);
    host.load_script_source(
        "subs_sel_dialog.lua",
        r#"
script_name = "Subs & Sel & Dialog"
aegisub.register_macro("Test/EmptyAppendClearSel", "", function(subs, sel)
    subs.append({})
    return {}
end)
aegisub.register_macro("Test/NilSel", "", function(subs, sel)
    return nil
end)
aegisub.register_macro("Test/HugeButtonIds", "", function(subs, sel)
    local ids = {}
    for i = 1, 100000 do
        ids["role_" .. i] = "btn_" .. i
    end
    aegisub.dialog.display({{ class = "label", label = "hi" }}, {"OK"}, ids)
end)
"#,
    )
    .expect("load script");

    let clear_id = host.macros()[0].macro_id.clone();
    let (_, step_clear) = host
        .start_macro(
            &clear_id,
            &script,
            &[0],
            Some(0),
            MacroRunContext::default(),
        )
        .expect("start clear")
        .step_initial()
        .expect("run clear");
    let MacroStep::Finished(out_clear) = step_clear else {
        panic!("expected Finished");
    };
    assert_eq!(out_clear.script.events().count(), initial_count);
    assert_eq!(out_clear.selected_events, Some(vec![]));

    let nil_id = host.macros()[1].macro_id.clone();
    let (_, step_nil) = host
        .start_macro(&nil_id, &script, &[0], Some(0), MacroRunContext::default())
        .expect("start nil")
        .step_initial()
        .expect("run nil");
    let MacroStep::Finished(out_nil) = step_nil else {
        panic!("expected Finished");
    };
    assert_eq!(out_nil.selected_events, None);

    let big_ids_id = host.macros()[2].macro_id.clone();
    let t0 = std::time::Instant::now();
    let err = host
        .start_macro(
            &big_ids_id,
            &script,
            &[0],
            Some(0),
            MacroRunContext::default(),
        )
        .expect("start huge ids")
        .step_initial()
        .unwrap_err();
    assert!(
        matches!(err, AutomationError::InvalidDialogSpec(_)),
        "{err:?}"
    );
    assert!(t0.elapsed() < std::time::Duration::from_secs(2));
}

#[test]
fn re_not_bol_eol_nosub_gmatch_escaped_amp_and_coroutine_include_recovery() {
    let dir = tempfile::tempdir().expect("tempdir");
    let inc_path = dir.path().join("inc_mod.lua");
    std::fs::write(&inc_path, "this is invalid lua syntax !!!").expect("write broken inc");

    let script = sample_script();
    let policy = AutomationSandboxPolicy::default();
    let mut host = AutomationHost::new(policy, false);
    host.configure_paths(Vec::new(), vec![dir.path().to_path_buf()], Vec::new());
    host.load_script_source(
        "re_inc_yield.lua",
        r#"
script_name = "RE & Include & Yield"
aegisub.register_macro("Test/ReFlags", "", function(subs, sel)
    local re = require("aegisub.re")
    assert(re.find("abc", "^abc", re.NOT_BOL) == nil, "NOT_BOL must block start-of-string ^")
    assert(re.find("abc def", "^abc|def", re.NOT_BOL)[1].str == "def")
    local ml_bol = re.find("abc\ndef", "^def", re.NEWLINE_ALT, re.NOT_BOL)
    assert(ml_bol and ml_bol[1].str == "def" and ml_bol[1].first == 5)

    assert(re.find("abc", "abc$", re.NOT_EOL) == nil, "NOT_EOL must block end-of-string $")
    local ml_eol = re.find("abc\ndef", "abc$", re.NEWLINE_ALT, re.NOT_EOL)
    assert(ml_eol and ml_eol[1].str == "abc" and ml_eol[1].first == 1)

    -- NOSUB in gmatch yields whole match rather than capture group
    local gm = {}
    for w in re.gmatch("a1 b2", "([a-z])(\\d)", re.NOSUB) do
        gm[#gm + 1] = w
    end
    assert(table.concat(gm, ",") == "a1,b2", "NOSUB gmatch got: " .. table.concat(gm, ","))

    -- \& expands to literal &
    local out, cnt = re.sub("hi", "hi", "\\&\\1&")
    assert(out == "&hi" and cnt == 1, "expected &hi, got: " .. tostring(out))
end)
aegisub.register_macro("Test/BadYield", "", function()
    coroutine.yield("unexpected")
end)
aegisub.register_macro("Test/IncRecover", "", function(_, sel)
    local ok = pcall(include, "inc_mod.lua")
    if ok then return {sel[1]} end
    return nil
end)
"#,
    )
    .expect("load script");

    let re_id = host.macros()[0].macro_id.clone();
    let (_, re_step) = host
        .start_macro(&re_id, &script, &[0], Some(0), MacroRunContext::default())
        .expect("start re")
        .step_initial()
        .expect("run re");
    assert!(matches!(re_step, MacroStep::Finished(_)));

    let yield_id = host.macros()[1].macro_id.clone();
    let yield_err = host
        .start_macro(
            &yield_id,
            &script,
            &[0],
            Some(0),
            MacroRunContext::default(),
        )
        .expect("start yield")
        .step_initial()
        .unwrap_err();
    assert!(
        matches!(yield_err, AutomationError::InvalidScript(_)),
        "{yield_err:?}"
    );

    // First include fails syntax; must NOT stay cached as loaded=true.
    let inc_id = host.macros()[2].macro_id.clone();
    let (_, inc1) = host
        .start_macro(&inc_id, &script, &[0], Some(0), MacroRunContext::default())
        .expect("start inc1")
        .step_initial()
        .expect("run inc1");
    let MacroStep::Finished(out1) = inc1 else {
        panic!("expected Finished");
    };
    assert_eq!(out1.selected_events, None);

    // Fix include file on disk -> second run in same VM succeeds!
    std::fs::write(&inc_path, "return true").expect("write valid inc");
    let (_, inc2) = host
        .start_macro(&inc_id, &script, &[0], Some(0), MacroRunContext::default())
        .expect("start inc2")
        .step_initial()
        .expect("run inc2");
    let MacroStep::Finished(out2) = inc2 else {
        panic!("expected Finished");
    };
    assert_eq!(out2.selected_events, Some(vec![0]));
}

fn setup_opus_26_and_41_host() -> (TempDir, AutomationHost) {
    let tmp = TempDir::new().expect("tempdir");
    let lua_path = tmp.path().join("w18_auto4.lua");
    fs::write(
        &lua_path,
        r#"
script_name = "W18 Regression"
aegisub.register_macro("Test/InsertBeforeOffset", "", function(subs)
    local base = {
        class = "dialogue",
        comment = false,
        layer = 0,
        start_time = 0,
        end_time = 1000,
        style = "Default",
        actor = "",
        margin_l = 0,
        margin_r = 0,
        margin_t = 0,
        margin_b = 0,
        effect = "",
        text = "A",
    }
    local b = table.copy(base); b.text = "B"
    local c = table.copy(base); c.text = "C"
    subs.insert(1, base, b, c)
end)
aegisub.register_macro("Test/BusyWait", "", function()
    local s = 0
    for i = 1, 100000000 do
        s = s + i
    end
end)
"#,
    )
    .expect("write lua");

    let mut host = AutomationHost::new(AutomationSandboxPolicy::default(), false);
    host.set_isolated_dirs(Vec::new(), Vec::new(), vec![lua_path]);
    host.reload_all().expect("reload");
    (tmp, host)
}

#[test]
fn opus_41_subs_insert_preserves_order_even_below_event_offset() {
    let (_tmp, host) = setup_opus_26_and_41_host();
    let insert_id = host.macros()[0].macro_id.clone();
    let script = sample_script();
    let (_, step) = host
        .start_macro(
            &insert_id,
            &script,
            &[0],
            Some(0),
            MacroRunContext::default(),
        )
        .expect("start insert")
        .step_initial()
        .expect("run insert");
    let automation4::MacroStep::Finished(out) = step else {
        panic!("expected Finished, got {step:?}");
    };
    let texts: Vec<&str> = out.script.events().map(AssEvent::text).collect();
    assert_eq!(
        texts,
        vec![
            "A",
            "B",
            "C",
            r"{\pos(100,200)}Hello world",
            "Second line",
            "Comment line"
        ]
    );
}

#[test]
fn opus_26_bg_runner_reaps_worker_handle_and_drops_cleanly() {
    let (_tmp, host) = setup_opus_26_and_41_host();
    let insert_id = host.macros()[0].macro_id.clone();
    let busy_id = host.macros()[1].macro_id.clone();
    let script = sample_script();
    let insert_runner = host
        .start_macro_background(
            &insert_id,
            &script,
            &[0],
            Some(0),
            None,
            None,
            None,
            None,
            None,
        )
        .expect("bg insert");
    for _ in 0..200 {
        match insert_runner.try_recv() {
            Ok(automation4::BackgroundMacroEvent::Finished(_))
            | Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
            Ok(_) => {}
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
    for _ in 0..50 {
        if insert_runner.is_worker_finished() {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(insert_runner.is_worker_finished());

    let cancel_flag = Arc::new(AtomicBool::new(false));
    let busy_runner = host
        .start_macro_background(
            &busy_id,
            &script,
            &[0],
            Some(0),
            None,
            None,
            Some(Arc::clone(&cancel_flag)),
            None,
            None,
        )
        .expect("bg busy");
    drop(busy_runner);
    assert!(cancel_flag.load(std::sync::atomic::Ordering::Relaxed));
}

#[test]
fn auto09_reload_script_invalidates_validation_vm_cache_for_include_helpers() {
    let tmp = TempDir::new().expect("tempdir");
    let autoload = tmp.path().join("autoload");
    let include = tmp.path().join("include");
    fs::create_dir_all(&autoload).expect("mkdir autoload");
    fs::create_dir_all(&include).expect("mkdir include");

    let helper_path = include.join("helper.lua");
    fs::write(&helper_path, "ALLOW_MACRO = false\n").expect("write helper false");

    let script_path = autoload.join("inc_val.lua");
    fs::write(
        &script_path,
        r#"
script_name = "IncludeValidation"
include("helper.lua")
local function run_it(subs, sel) end
local function can_run(subs, sel) return ALLOW_MACRO end
aegisub.register_macro("IncVal/Run", "desc", run_it, can_run)
"#,
    )
    .expect("write main script");

    let mut host = isolated_host(&[&autoload], AutomationSandboxPolicy::default());
    let sid = host.scripts()[0].script_id.clone();
    let mid = host.macros()[0].macro_id.clone();
    let script = sample_script();

    let vals1 = host.validate_all_macros(&script, &[0], Some(0));
    assert_eq!(vals1.get(&mid).copied(), Some(false));

    // Modify only the included helper while main script source hash/length remains identical.
    fs::write(&helper_path, "ALLOW_MACRO = true\n").expect("write helper true");
    host.reload_script(&sid).expect("reload_script");
    let mid2 = host.macros()[0].macro_id.clone();
    let vals2 = host.validate_all_macros(&script, &[0], Some(0));
    assert_eq!(
        vals2.get(&mid2).copied(),
        Some(true),
        "reload_script must evict stale validation VM cache when included helper changes"
    );

    // remove_script + load_script must likewise not reuse stale cached validation VM.
    fs::write(&helper_path, "ALLOW_MACRO = false\n").expect("write helper false again");
    assert!(host.remove_script(&sid));
    host.load_script(&script_path)
        .expect("reload via load_script");
    let mid3 = host.macros()[0].macro_id.clone();
    let vals3 = host.validate_all_macros(&script, &[0], Some(0));
    assert_eq!(vals3.get(&mid3).copied(), Some(false));
}

#[test]
fn auto09_reload_all_surfaces_read_dir_error_and_preserves_prior_registry() {
    let tmp = TempDir::new().expect("tempdir");
    let autoload_good = tmp.path().join("autoload_good");
    fs::create_dir_all(&autoload_good).expect("mkdir good");
    fs::write(
        autoload_good.join("good.lua"),
        r#"
script_name = "Good"
aegisub.register_macro("Good/Macro", "desc", function(subs, sel) end)
"#,
    )
    .expect("write good");

    let missing_dir = tmp.path().join("missing_autoload");
    let bad_file = tmp.path().join("not_a_directory.txt");
    fs::write(&bad_file, "not a dir").expect("write bad file");

    // Nonexistent autoload directory is cleanly ignored alongside valid directories.
    let mut host = isolated_host(
        &[&autoload_good, &missing_dir],
        AutomationSandboxPolicy::default(),
    );
    assert_eq!(host.scripts().len(), 1);
    assert_eq!(host.macros().len(), 1);
    assert_eq!(host.macros()[0].name, "Good/Macro");

    // A regular file (true non-NotFound directory enumeration error) must return Err
    // and keep previously loaded valid scripts/macros intact.
    host.set_isolated_dirs(
        vec![autoload_good.clone(), bad_file],
        vec![autoload_good],
        Vec::new(),
    );
    let err = host
        .reload_all()
        .expect_err("non-directory autoload path must surface Io error");
    assert!(
        matches!(err, AutomationError::Io { .. }),
        "expected AutomationError::Io, got {err:?}"
    );
    assert_eq!(host.scripts().len(), 1);
    assert_eq!(host.macros().len(), 1);
    assert_eq!(host.macros()[0].name, "Good/Macro");
}
