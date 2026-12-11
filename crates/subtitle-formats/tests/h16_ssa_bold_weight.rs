use ass_core::{AssEvent, AssStyle, AssTime, ScriptFile};
use subtitle_formats::ssa::{open_ssa, write_ssa};

#[test]
fn h16_ssa_export_uses_opentype_bold_threshold() {
    let mut script = ScriptFile::new_default();
    let weights = [
        ("W0", 0),
        ("W300", 300),
        ("W699", 699),
        ("W700", 700),
        ("W1", 1),
        ("WM1", -1),
    ];
    for (name, w) in weights {
        let mut st = AssStyle::default();
        st.set_name(name);
        st.set_bold(w);
        let sec = script.ensure_styles_section_mut();
        let idx = sec.style_count();
        sec.insert_style(idx, st);
    }
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            "Hello",
        ));

    let ssa = write_ssa(&script);
    let (reparsed, _) = open_ssa(&ssa).expect("parse exported ssa");
    let find_bold = |name: &str| -> i32 {
        reparsed
            .styles()
            .find(|s| s.name() == name)
            .expect("style exists")
            .bold()
    };
    assert_eq!(find_bold("W0"), 0);
    assert_eq!(find_bold("W300"), 0, "weight 300 must not be bold in SSA");
    assert_eq!(find_bold("W699"), 0, "weight 699 must not be bold in SSA");
    assert_eq!(find_bold("W700"), -1);
    assert_eq!(find_bold("W1"), -1);
    assert_eq!(find_bold("WM1"), -1);
}
