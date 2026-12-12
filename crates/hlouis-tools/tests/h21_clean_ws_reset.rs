use ass_core::{AssEvent, AssTime, ScriptFile};
use hlouis_tools::{CleanOptions, clean_whitespace};
use std::collections::BTreeSet;

#[test]
fn h21_clean_whitespace_exits_drawing_on_reset_r_but_not_rnd() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    sec.push_event(AssEvent::dialogue(
        AssTime::ZERO,
        AssTime::from_cs(100),
        r"{\p1}m  0  0{\r}  Hello   world  ",
    ));
    sec.push_event(AssEvent::dialogue(
        AssTime::ZERO,
        AssTime::from_cs(100),
        r"{\p1}m  0  0{\rnd10}l  10  10{\p0}  End  ",
    ));

    let opts = CleanOptions {
        collapse_internal_spaces: true,
        ..CleanOptions::default()
    };
    let report = clean_whitespace(&script, &BTreeSet::new(), opts);
    report.command.apply(&mut script).expect("apply");

    let ev0 = script.events().next().expect("row 0").text().to_owned();
    let ev1 = script.events().nth(1).expect("row 1").text().to_owned();
    assert_eq!(
        ev0, r"{\p1}m  0  0{\r}Hello world",
        "text after {{\\r}} must leave drawing mode and be cleaned"
    );
    assert_eq!(
        ev1, r"{\p1}m  0  0{\rnd10}l  10  10{\p0}End",
        "drawing after {{\\rnd10}} must stay untouched while text after {{\\p0}} is cleaned"
    );
}
