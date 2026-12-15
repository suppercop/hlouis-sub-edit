//! Opaque event columns must survive the editor's text-only command and the
//! single-event writer used for a pending edit. Text is the final CSV field.
use ass_core::serializer::write_event_line_into;
use ass_core::{EditCommand, UndoHistory, parse_ass, serialize_ass, serialize_ass_bytes};

const CUSTOM: &str = include_str!("fixtures/custom-columns.ass");

#[test]
fn editing_one_dialogue_keeps_its_opaque_column_through_save_undo_redo() {
    let parsed = parse_ass(CUSTOM);
    assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
    let mut script = parsed.value;
    assert_eq!(serialize_ass(&script), CUSTOM);
    let mut undo = UndoHistory::default();
    let before = "QA custom event A";
    let after = "QA custom event A edited";
    undo.execute(
        &mut script,
        EditCommand::ModifyEventText {
            index: 0,
            before: before.into(),
            after: after.into(),
        },
    )
    .expect("text edit");

    let expected = CUSTOM.replace(before, after);
    assert_eq!(serialize_ass(&script), expected);
    assert!(!script.events().next().unwrap().has_cached_raw_line());
    assert!(script.events().nth(1).unwrap().has_cached_raw_line());
    assert!(undo.undo(&mut script).unwrap());
    assert_eq!(serialize_ass(&script), CUSTOM);
    assert!(undo.redo(&mut script).unwrap());
    assert_eq!(serialize_ass_bytes(&script), expected.as_bytes());
    let sections: Vec<_> = script.sections.iter().collect();
    assert_eq!(
        ass_core::serialize_ass_with_sections_bytes(&script, &sections, true),
        expected.as_bytes()
    );
    let mut reopened = parse_ass(&expected).value;
    reopened
        .ensure_events_section_mut()
        .get_event_mut(0)
        .unwrap()
        .set_text("next, text, with commas");
    assert_eq!(
        serialize_ass(&reopened),
        CUSTOM.replace(before, "next, text, with commas")
    );
}

#[test]
fn override_and_cloned_edits_preserve_duplicate_columns_blanks_and_actor_alias() {
    let raw = "[Script Info]\r\nScriptType: v4.00+\r\n[Events]\r\nFormat: Key, Actor, Key, Blank, Opaque, Effect, Text\nComment:  a ,Bob,second-key,, tést ,fx,original, text\r\n; untouched\ndIaLoGuE:q,A,k,,,fx,second";
    let parsed = parse_ass(raw);
    assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
    let mut script = parsed.value;
    let sec = script.events_section().unwrap();
    let ev = sec.get_event(0).unwrap();
    let mut line = String::new();
    write_event_line_into(&mut line, ev, Some("new,\r\ntext"), &sec.format);
    assert_eq!(line, r"Comment:  a ,Bob,second-key,, tést ,fx,new,\Ntext");
    assert_eq!(serialize_ass(&script), raw);
    let mut cloned = ev.clone_with_edits(None, Some("new, text".into()));
    cloned.set_name("Alice");
    *script.ensure_events_section_mut().get_event_mut(0).unwrap() = cloned;
    let expected = raw
        .replace("Bob", "Alice")
        .replace("original, text", "new, text");
    assert_eq!(serialize_ass(&script), expected);
    let permute = EditCommand::PermuteEvents(vec![1, 0]);
    permute.apply(&mut script).unwrap();
    let moved = serialize_ass(&script);
    assert!(moved.contains("dIaLoGuE:q,A,k,,,fx,second"));
    assert!(moved.ends_with("Comment:  a ,Alice,second-key,, tést ,fx,new, text"));
    permute.revert(&mut script).unwrap();
    // Structural commands discard per-line endings; compare logical rows here.
    assert!(serialize_ass(&script).lines().eq(expected.lines()));
}

#[test]
fn different_custom_schemas_do_not_relabel_fields_by_position() {
    let script = parse_ass("[Events]\nFormat: Private, Text\nDialogue: value,original\n").value;
    let ev = script
        .events()
        .next()
        .unwrap()
        .clone_with_edits(None, Some("new".into()));
    let mut line = String::new();
    write_event_line_into(&mut line, &ev, None, &["Other".into(), "Text".into()]);
    assert_eq!(line, "Dialogue: ,new");
}

#[test]
fn editing_effect_does_not_discard_shared_extras_or_mutate_the_original() {
    let raw = "[Events]\nFormat: Effect, Private, Text\nDialogue: initial,opaque,original\n";
    let original = parse_ass(raw).value;
    let mut edited = original.clone();
    let ev = edited.ensure_events_section_mut().get_event_mut(0).unwrap();
    ev.set_effect_str("via str");
    assert_eq!(ev.effect_bytes(), b"via str");
    assert!(ev.effect_eq_ignore_ascii_case("VIA STR"));
    ev.set_effect("via string");
    assert_eq!(serialize_ass(&edited), raw.replace("initial", "via string"));
    assert_eq!(serialize_ass(&original), raw);
}

#[cfg(target_pointer_width = "64")]
#[test]
fn custom_fields_do_not_increase_the_size_of_ordinary_events() {
    assert_eq!(std::mem::size_of::<ass_core::AssEvent>(), 152);
}
