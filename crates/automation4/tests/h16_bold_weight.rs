use ass_core::{AssEvent, AssStyle, AssTime, ScriptFile};
use automation4::{AutomationHost, AutomationSandboxPolicy, MacroRunContext};
use karaskel::{TextExtents, TextMetric};
use std::cell::RefCell;
use std::rc::Rc;

struct RecordingExtents {
    seen_bold: Rc<RefCell<Vec<i32>>>,
}

impl TextExtents for RecordingExtents {
    fn extents(&self, style: &AssStyle, text: &str) -> TextMetric {
        self.seen_bold.borrow_mut().push(style.bold());
        #[allow(clippy::cast_precision_loss)]
        let w = (text.chars().count() as f64) * 10.0;
        TextMetric {
            width: w,
            height: 20.0,
            descent: 4.0,
            ext_lead: 0.0,
        }
    }
}

#[test]
fn h16_automation4_bold_weight_roundtrip_copy_and_text_extents() {
    let mut script = ScriptFile::new_default();
    let mut st300 = AssStyle::default();
    st300.set_name("Light300");
    st300.set_bold(300);
    st300.set_italic(1);
    st300.set_underline(1);
    st300.set_strike_out(1);
    let mut st700 = AssStyle::default();
    st700.set_name("Bold700");
    st700.set_bold(700);
    {
        let sec = script.ensure_styles_section_mut();
        let idx = sec.style_count();
        sec.insert_style(idx, st300);
        let idx2 = sec.style_count();
        sec.insert_style(idx2, st700);
    }
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            "Test",
        ));

    let seen_bold = Rc::new(RefCell::new(Vec::new()));
    let provider: Rc<dyn TextExtents> = Rc::new(RecordingExtents {
        seen_bold: Rc::clone(&seen_bold),
    });

    let lua_src = r#"
script_name = "H16"
local function run(subs, _config)
    local idx300, idx700
    for i = 1, #subs do
        local l = subs[i]
        if l.class == "style" and l.name == "Light300" then idx300 = i end
        if l.class == "style" and l.name == "Bold700" then idx700 = i end
    end
    local s300 = subs[idx300]
    assert(type(s300.bold) == "boolean", "s300.bold must be boolean")
    assert(s300.bold == false, "300 must be false in Lua")
    assert(s300.italic == true and s300.underline == true and s300.strikeout == true)
    -- Unchanged round trip keeps 300:
    subs[idx300] = s300

    local s700 = subs[idx700]
    assert(type(s700.bold) == "boolean" and s700.bold == true, "700 must be true in Lua")
    subs[idx700] = s700

    -- table.copy preserves 300:
    local copy300 = table.copy(s300)
    copy300.name = "Copy300"
    subs.append(copy300)

    -- Script changing bold to true wins (-1):
    local flipped = table.copy(s300)
    flipped.name = "FlippedTrue"
    flipped.bold = true
    subs.append(flipped)

    -- Script assigning numeric weight wins:
    local num600 = table.copy(s300)
    num600.name = "Num600"
    num600.bold = 600
    subs.append(num600)

    -- text_extents measures with real weight 300:
    aegisub.text_extents(s300, "Hi")
end
aegisub.register_macro("H16", "", function(subs, sel) run(subs, nil) end)
aegisub.register_filter("H16Filter", "", 0, run)
"#;

    let mut host = AutomationHost::new(AutomationSandboxPolicy::default(), false);
    host.load_script_source("h16.lua", lua_src)
        .expect("load lua");
    let filter_id = host.filters()[0].filter_id.clone();
    let outcome = host
        .run_filter_with_context(
            &filter_id,
            &script,
            None,
            MacroRunContext {
                text_extents: Some(provider),
                ..MacroRunContext::default()
            },
        )
        .expect("run filter");
    let out = outcome.script;

    let find_bold = |name: &str| -> i32 {
        out.styles()
            .find(|s| s.name() == name)
            .expect("style exists")
            .bold()
    };
    assert_eq!(find_bold("Light300"), 300);
    assert_eq!(find_bold("Bold700"), 700);
    assert_eq!(find_bold("Copy300"), 300);
    assert_eq!(find_bold("FlippedTrue"), -1);
    assert_eq!(find_bold("Num600"), 600);
    assert_eq!(seen_bold.borrow().as_slice(), &[300]);
}
