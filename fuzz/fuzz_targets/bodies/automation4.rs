use std::time::Duration;

use ass_core::ScriptFile;
use automation4::{
    AutomationHost, AutomationPathContext, AutomationSandboxPolicy, LuaControlClass,
    MacroRunContext, MacroStep, clean_ass_tags, format_lua_color, parse_lua_alpha,
    parse_lua_color_rgba, strip_mnemonic_ampersand,
};

pub fn run(data: &[u8]) {
    let text = String::from_utf8_lossy(data);
    let _ = strip_mnemonic_ampersand(&text);
    let rgba = parse_lua_color_rgba(&text);
    let _ = parse_lua_alpha(&text);
    let _ = clean_ass_tags(&text);
    let _ = LuaControlClass::parse(&text);
    let _ = format_lua_color(rgba, LuaControlClass::Color);
    let _ = format_lua_color(rgba, LuaControlClass::ColorAlpha);
    let _ = format_lua_color(rgba, LuaControlClass::Alpha);
    let paths = AutomationPathContext::default();
    let _ = paths.decode_path(&text);

    // Keep fuzz iterations fast and bounded while exercising full Lua sandbox + regex + dialogs.
    let policy = AutomationSandboxPolicy {
        memory_limit_bytes: 2 * 1024 * 1024,
        max_instructions: 10_000,
        max_wall_time: Duration::from_millis(10),
        safe_sandbox: true,
        trace_level: 0,
    };

    let mut host = AutomationHost::new(policy.clone(), false);
    let _ = host.load_script_source("fuzz_raw.lua", &text);
    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(ass_core::AssEvent::dialogue(
            ass_core::AssTime::from_cs(0),
            ass_core::AssTime::from_cs(100),
            text.as_ref(),
        ));
    if let Some(m) = host.macros().first() {
        let id = m.macro_id.clone();
        if let Ok(sess) = host.start_macro(&id, &script, &[0], Some(0), MacroRunContext::default())
            && let Ok((Some(next), MacroStep::ShowDialog(_))) = sess.step_initial()
        {
            let _ = next.resume_dialog(None);
        }
    }
    if let Some(f) = host.filters().first() {
        let id = f.filter_id.clone();
        let _ = host.run_filter(&id, &script, None);
    }

    // Exercise Lua re + dialog config parsing with fuzzed strings quoted safely as Lua literals.
    let quoted = lua_quote_bytes(
        text.as_bytes()
            .get(..text.len().min(512))
            .unwrap_or(text.as_bytes()),
    );
    let harness = format!(
        r#"
script_name = "fuzz_harness"
local re = require("aegisub.re")
local function run_fuzz(subs, sel)
    local s = {quoted}
    local ok, rx = pcall(re.compile, s)
    if ok and rx then
        pcall(function() return rx:find(s) end)
        pcall(function() return rx:match(s) end)
        pcall(function() return rx:sub(s, "") end)
    end
    pcall(re.find, s, s)
    pcall(aegisub.parse_karaoke_data, subs[#subs])
    local btn, res = aegisub.dialog.display({{
        {{class="label", label=s, x=0, y=0}},
        {{class="edit", name="ed", value=s, x=0, y=1}},
        {{class="dropdown", name="dd", items={{s, "b"}}, value=s, x=0, y=2}},
    }}, {{s, "&Cancel"}})
end
aegisub.register_macro("Fuzz/Harness", "", run_fuzz)
"#
    );
    let mut h2 = AutomationHost::new(policy, false);
    if h2.load_script_source("harness.lua", &harness).is_ok()
        && let Some(m) = h2.macros().first()
    {
        let id = m.macro_id.clone();
        if let Ok(sess) = h2.start_macro(&id, &script, &[0], Some(0), MacroRunContext::default())
            && let Ok((Some(next), MacroStep::ShowDialog(_))) = sess.step_initial()
        {
            let _ = next.resume_dialog(None);
        }
    }
}

fn lua_quote_bytes(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 4 + 2);
    out.push('"');
    for &b in bytes {
        match b {
            b'\\' => out.push_str("\\\\"),
            b'"' => out.push_str("\\\""),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\0' => out.push_str("\\0"),
            0x20..=0x7e => out.push(b as char),
            _ => {
                let _ = write!(out, "\\{:03}", b);
            }
        }
    }
    out.push('"');
    out
}
