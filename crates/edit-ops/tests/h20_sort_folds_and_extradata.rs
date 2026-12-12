use ass_core::extradata::{extract_folds, write_folds};
use ass_core::{AssEvent, AssTime, EditCommand, FoldRange, ScriptFile};
use edit_ops::{SortKey, stable_sort};

#[test]
fn h20_1_sort_by_text_skips_extradata_prefix_and_preserves_folds_with_undo() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(100),
        AssTime::from_cs(200),
        "zebra",
    ));
    sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(200),
        AssTime::from_cs(300),
        "alpha",
    ));
    sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(300),
        AssTime::from_cs(400),
        "beta",
    ));
    sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(400),
        AssTime::from_cs(500),
        "middle",
    ));

    // Attach a fold covering rows 1..=2 ("alpha", "beta").
    write_folds(
        &mut script,
        &[FoldRange {
            id: 1,
            start: 1,
            end: 2,
            collapsed: false,
        }],
    );
    let initial_folds = extract_folds(&script);
    assert_eq!(initial_folds.len(), 1);
    assert_eq!((initial_folds[0].start, initial_folds[0].end), (1, 2));

    let before_texts: Vec<String> = script.events().map(|e| e.text().to_owned()).collect();
    assert!(
        before_texts[1].starts_with("{="),
        "expected extradata prefix on folded row 1, got: {:?}",
        before_texts[1]
    );

    // Sort by Text ascending: "alpha", "beta", "middle", "zebra".
    // Without skipping `{=<id>}`, '{' > 'z' would push "alpha" and "beta" to the end.
    let cmd = stable_sort(&script, SortKey::Text, false, None).expect("stable_sort");
    cmd.apply(&mut script).expect("apply sort");

    let after_bodies: Vec<String> = script
        .events()
        .map(|e| {
            let t = e.text();
            let plen = ass_core::extradata::event_extradata_prefix_len(t);
            t[plen..].to_owned()
        })
        .collect();
    assert_eq!(
        after_bodies,
        vec!["alpha", "beta", "middle", "zebra"],
        "SortKey::Text must ignore {{=<id>}} extradata prefixes"
    );

    // Fold covering ("alpha", "beta") moved from 1..=2 to 0..=1 and must remain synced.
    let after_folds = extract_folds(&script);
    assert_eq!(after_folds.len(), 1);
    assert_eq!(
        (
            after_folds[0].start,
            after_folds[0].end,
            after_folds[0].collapsed
        ),
        (0, 1, false),
        "stable_sort itself must return a fold-preserving command"
    );

    // Undo restores exact original order and original fold range 1..=2.
    cmd.revert(&mut script).expect("undo sort");
    let undone_texts: Vec<String> = script.events().map(|e| e.text().to_owned()).collect();
    assert_eq!(undone_texts, before_texts);
    assert_eq!(extract_folds(&script), initial_folds);
}

#[test]
fn h20_1_sort_selected_by_text_skips_extradata_and_no_extradata_stays_bare_permute() {
    // 1. Selected-only sort with extradata prefix.
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(100),
        AssTime::from_cs(200),
        "keep_first",
    ));
    sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(200),
        AssTime::from_cs(300),
        "delta",
    ));
    sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(300),
        AssTime::from_cs(400),
        "charlie",
    ));
    write_folds(
        &mut script,
        &[FoldRange {
            id: 1,
            start: 1,
            end: 2,
            collapsed: false,
        }],
    );

    let cmd = stable_sort(&script, SortKey::Text, false, Some(&[1, 2])).expect("partial sort");
    cmd.apply(&mut script).expect("apply partial sort");
    let bodies: Vec<String> = script
        .events()
        .map(|e| {
            let t = e.text();
            t[ass_core::extradata::event_extradata_prefix_len(t)..].to_owned()
        })
        .collect();
    assert_eq!(bodies, vec!["keep_first", "charlie", "delta"]);

    // 2. Without extradata, stable_sort returns bare PermuteEvents (O(1) fast path).
    let mut plain = ScriptFile::new_default();
    let psec = plain.ensure_events_section_mut();
    psec.push_event(AssEvent::dialogue(
        AssTime::from_cs(200),
        AssTime::from_cs(300),
        "b",
    ));
    psec.push_event(AssEvent::dialogue(
        AssTime::from_cs(100),
        AssTime::from_cs(200),
        "a",
    ));
    let bare = stable_sort(&plain, SortKey::Text, false, None).expect("bare sort");
    assert!(
        matches!(bare, EditCommand::PermuteEvents(_)),
        "expected bare PermuteEvents when script has no extradata, got: {bare:?}"
    );
}
