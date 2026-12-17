use ass_core::{AssEvent, AssTime, ScriptFile};
use hlouis_tools::{
    CleanOptions, clean_whitespace, clean_whitespace_in_scope, preview_clean_in_scope,
};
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

#[test]
fn w24_h3_clean_whitespace_in_scope_respects_visible_rows() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    for text in ["  Row0  ", "  Hidden1  ", "  Row2  "] {
        sec.push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            text,
        ));
    }
    let visible = [0usize, 2];
    let opts = CleanOptions {
        collapse_internal_spaces: true,
        ..CleanOptions::default()
    };

    let preview = preview_clean_in_scope(&script, &BTreeSet::new(), opts, Some(&visible));
    assert_eq!(preview.changed_count, 2);
    assert_eq!(preview.diffs.len(), 2);
    assert!(preview.diffs.iter().all(|s| s.line_index != 1));

    let mut filtered_script = script.clone();
    let report =
        clean_whitespace_in_scope(&filtered_script, &BTreeSet::new(), opts, Some(&visible));
    assert_eq!(report.changed_count, 2);
    report.command.apply(&mut filtered_script).expect("apply");
    let texts: Vec<&str> = filtered_script.events().map(AssEvent::text).collect();
    assert_eq!(texts, ["Row0", "  Hidden1  ", "Row2"]);

    // With selected_only=true, hidden selected row 1 must still stay untouched under active filter.
    let mut sel_only_script = script.clone();
    let sel_opts = CleanOptions {
        selected_only: true,
        collapse_internal_spaces: true,
        ..CleanOptions::default()
    };
    let selected: BTreeSet<usize> = [0, 1].into_iter().collect();
    let rep_sel = clean_whitespace_in_scope(&sel_only_script, &selected, sel_opts, Some(&visible));
    assert_eq!(rep_sel.changed_count, 1);
    rep_sel
        .command
        .apply(&mut sel_only_script)
        .expect("apply sel");
    let sel_texts: Vec<&str> = sel_only_script.events().map(AssEvent::text).collect();
    assert_eq!(sel_texts, ["Row0", "  Hidden1  ", "  Row2  "]);
}
