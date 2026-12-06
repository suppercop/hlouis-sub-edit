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
