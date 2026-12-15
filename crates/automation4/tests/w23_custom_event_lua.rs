//! Regression for custom ASS event cells surviving Automation "subs[i] = line" round-trips.

use ass_core::{parse_ass, serialize_ass};
use automation4::{AutomationHost, AutomationSandboxPolicy, MacroRunContext, MacroStep};

const SOURCE: &str = "[Script Info]\nScriptType: v4.00+\n\n[Events]\n\
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, QAEventMetadata, Text\n\
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,old-fx,keep-this-event-A,Line A\n\
Dialogue: 0,0:00:03.00,0:00:04.00,Sign,,0,0,0,old-B,keep-this-event-B,Line B\n";

#[test]
fn lua_replacement_keeps_only_the_existing_target_rows_opaque_cells() {
    let temp = tempfile::tempdir().expect("isolated Lua fixture");
    let path = temp.path().join("event-columns.lua");
    std::fs::write(
        &path,
        r#"
aegisub.register_macro("Custom format fidelity", "", function(subs, sel)
    local i = sel[1]
    local original = subs[i]
    -- Shifting the row must not choose a different baseline row's metadata.
    subs[-i] = {class = "dialogue", start_time = 0, end_time = 500, text = "Fresh line"}
    i = i + 1
    original.text = "Line A, first edit"
    original.effect = "first-fx"
    subs[i] = original
    -- A fresh Lua table used as a replacement of the same row keeps its opaque cells.
    subs[i] = {class = "dialogue", start_time = 1000, end_time = 2000,
               text = "Line A, final edit", effect = "final-fx"}
    return {i}, i
end)
"#,
    )
    .expect("write fixture");

    let parsed = parse_ass(SOURCE);
    assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
    let script = parsed.value;
    let mut host = AutomationHost::new(AutomationSandboxPolicy::default(), false);
    host.set_isolated_dirs(Vec::new(), Vec::new(), vec![path]);
    host.reload_all().expect("load fixture macro");
    let macro_id = host.macros()[0].macro_id.clone();
    let session = host
        .start_macro(
            &macro_id,
            &script,
            &[0],
            Some(0),
            MacroRunContext::default(),
        )
        .expect("start macro");
    let (next, step) = session.step_initial().expect("execute macro");
    assert!(next.is_none());
    let MacroStep::Finished(output) = step else {
        panic!("expected completed fixture macro, got {step:?}");
    };

    let saved = serialize_ass(&output.script);
    let original_row_b = SOURCE.lines().last().expect("original B row");
    assert!(saved.lines().any(|line| line == original_row_b), "{saved}");
    assert_eq!(saved.matches("keep-this-event-A").count(), 1, "{saved}");
    assert_eq!(saved.matches("keep-this-event-B").count(), 1, "{saved}");
    assert!(saved.contains(",,Fresh line"), "{saved}");
    assert!(
        saved.contains(",final-fx,keep-this-event-A,Line A, final edit"),
        "{saved}"
    );
    let reopened = parse_ass(&saved);
    assert!(reopened.warnings.is_empty(), "{:?}", reopened.warnings);
    let events: Vec<_> = reopened.value.events().collect();
    assert_eq!(events.len(), 3);
    assert_eq!(events[0].text(), "Fresh line");
    assert_eq!(events[1].text(), "Line A, final edit");
    assert_eq!(events[1].effect(), "final-fx");
    assert_eq!(events[2].text(), "Line B");
    assert_eq!(output.selected_events, Some(vec![1]));
    assert_eq!(output.active_event, Some(1));
    assert_eq!(serialize_ass(&script), SOURCE, "source is unchanged");
}
