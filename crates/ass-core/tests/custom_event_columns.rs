//! Opaque event columns must survive the editor's text-only command and the
//! single-event writer used for a pending edit, even with nonfinal text.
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

#[test]
fn nonfinal_text_comma_edits_keep_suffix_style_and_opaque_columns() {
    let raw = "[Script Info]\nScriptType: v4.00+\n\n[Events]\n\
Format: Layer, Start, End, Before, Effect, Text, Style, QAEventMetadata, Empty\n\
Dialogue: 0,0:00:01.00,0:00:02.00,before-A,fx,QA custom, text A,Sign,keep-A,\n\
Comment: 0,0:00:03.00,0:00:04.00,before-B,fx,QA B,Default,keep-B,\n";
    let parsed = parse_ass(raw);
    assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
    let mut script = parsed.value;
    assert_eq!(serialize_ass(&script), raw, "untouched ASS bytes");
    let first = script.events().next().expect("first row");
    assert_eq!(first.text(), "QA custom, text A");
    assert_eq!(first.style(), "Sign");
    assert_eq!(first.start().as_cs(), 100);
    let mut pending = String::new();
    let format = &script.events_section().expect("event section").format;
    write_event_line_into(
        &mut pending,
        first,
        Some("CLOSEOUT F08, WITH COMMA"),
        format,
    );
    assert_eq!(
        pending,
        "Dialogue: 0,0:00:01.00,0:00:02.00,before-A,fx,CLOSEOUT F08, WITH COMMA,Sign,keep-A,"
    );

    let mut undo = UndoHistory::default();
    let edit = EditCommand::ModifyEventText {
        index: 0,
        before: "QA custom, text A".into(),
        after: "CLOSEOUT F08, WITH COMMA".into(),
    };
    undo.execute(&mut script, edit).expect("edit");
    let expected = raw.replace("QA custom, text A", "CLOSEOUT F08, WITH COMMA");
    assert_eq!(serialize_ass_bytes(&script), expected.as_bytes());
    let reopened = parse_ass(&expected);
    assert!(reopened.warnings.is_empty(), "{:?}", reopened.warnings);
    let mut rows = reopened.value.events();
    let edited = rows.next().expect("edited row");
    assert_eq!(edited.text(), "CLOSEOUT F08, WITH COMMA");
    assert_eq!(edited.style(), "Sign");
    assert_eq!(edited.start().as_cs(), 100);
    assert_eq!(edited.end().as_cs(), 200);
    let untouched = rows.next().expect("untouched row");
    assert_eq!(untouched.text(), "QA B");
    assert_eq!(untouched.style(), "Default");
    assert!(undo.undo(&mut script).expect("undo"));
    assert_eq!(serialize_ass(&script), raw);
    assert!(undo.redo(&mut script).expect("redo"));
    assert_eq!(serialize_ass(&script), expected);
}

#[test]
fn malformed_nonfinal_text_row_is_reported_and_preserved_beside_edited_good_row() {
    let raw = "[Events]\nFormat: Layer, Start, End, Text, Style, Opaque\n\
Dialogue: 0,0:00:01.00,0:00:02.00,incomplete,Default\n\
Dialogue: 0,0:00:02.00,0:00:03.00,good, with comma,Sign,keep-B\n";
    let parsed = parse_ass(raw);
    assert!(
        parsed.warnings.iter().any(|warning| warning.line == 3
            && warning.message.contains("fields")
            && warning.message.contains("preserved verbatim")),
        "{:?}",
        parsed.warnings
    );
    let mut script = parsed.value;
    assert_eq!(serialize_ass(&script), raw);
    assert_eq!(
        script.events().count(),
        1,
        "do not expose a guessed malformed event"
    );
    let ev = script
        .ensure_events_section_mut()
        .get_event_mut(0)
        .expect("valid row");
    assert_eq!(ev.text(), "good, with comma");
    assert_eq!(ev.style(), "Sign");
    ev.set_text("edited, with comma");
    assert_eq!(
        serialize_ass(&script),
        raw.replace("good, with comma", "edited, with comma")
    );
}

#[test]
fn event_format_modes_reset_at_section_boundaries() {
    use ass_core::model::Section;

    let raw = concat!(
        "[Script Info]\r\nScriptType: v4.00+\r\n",
        "[Events]\r\nFormat: Text, Style, Private\r\n",
        "Dialogue: opaque, with comma,Sign,keep-A\r\n",
        "[Events]\r\nFormat: Text, tExT, Style\r\n",
        "Dialogue: duplicate, second,Default\r\n",
        "[Events]\r\n",
        "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\r\n",
        "Dialogue: 0,0:00:01.00,0:00:02.00,Default,Speaker,0,0,0,,canonical, with comma\r\n",
        "Format: Text, tExT, Style\r\n",
        "Comment: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,same section\r\n",
        "[Events]\r\nFormat: Text, Style, Private\r\n",
        "Dialogue: malformed,Default\r\n",
    );
    let parsed = parse_ass(raw);
    let by_section: Vec<_> = parsed
        .value
        .sections
        .iter()
        .filter_map(|section| {
            if let Section::Events(events) = section {
                Some(events)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(by_section.len(), 4);
    assert_eq!(by_section[0].event_count(), 1);
    let custom = by_section[0].get_event(0).expect("custom event");
    assert_eq!(custom.text(), "opaque, with comma");
    assert_eq!(custom.style(), "Sign");
    assert_eq!(by_section[1].event_count(), 0);
    assert_eq!(by_section[2].event_count(), 2);
    let canonical = by_section[2].get_event(0).expect("canonical event");
    assert_eq!(canonical.text(), "canonical, with comma");
    assert!(!canonical.has_cached_raw_line());
    assert_eq!(
        by_section[2]
            .get_event(1)
            .expect("second canonical event")
            .text(),
        "same section"
    );
    assert_eq!(by_section[3].event_count(), 0);
    assert_eq!(parsed.warnings.len(), 5, "{:?}", parsed.warnings);
    assert!(parsed.warnings[0].message.contains("Duplicate [Events]"));
    assert_eq!(parsed.warnings[0].line, 6);
    assert!(parsed.warnings[1].message.contains("Multiple Text"));
    assert!(parsed.warnings[2].message.contains("Duplicate [Events]"));
    assert_eq!(parsed.warnings[2].line, 9);
    assert!(parsed.warnings[3].message.contains("Duplicate [Events]"));
    assert_eq!(parsed.warnings[3].line, 14);
    assert!(parsed.warnings[4].message.contains("preserved verbatim"));
    assert_eq!(serialize_ass_bytes(&parsed.value), raw.as_bytes());
}

#[test]
fn canonical_bench_shape_with_bom_and_crlf_round_trips_exactly() {
    let raw = concat!(
        "\u{feff}[Script Info]\r\nTitle: Benchmark-style control\r\n",
        "ScriptType: v4.00+\r\nPlayResX: 1920\r\nPlayResY: 1080\r\n",
        "[Events]\r\n",
        "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\r\n",
        "Dialogue: 0,0:00:01.00,0:00:02.00,Default,Speaker,0,0,0,,Tiếng Việt, nguyên vẹn\r\n",
        "Comment: 1,0:00:02.00,0:00:03.00,Default,,0,0,0,,original, comma\r\n",
    );
    let parsed = parse_ass(raw);
    assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
    assert_eq!(parsed.value.events().count(), 2);
    assert!(parsed.value.events().all(|row| !row.has_cached_raw_line()));
    assert_eq!(serialize_ass_bytes(&parsed.value), raw.as_bytes());
}

#[test]
fn duplicate_text_columns_are_warned_and_left_verbatim_instead_of_guessed() {
    let raw =
        "[Events]\r\nFormat: Text, tExT, Style\r\nDialogue: string, with comma,second,Default\r\n";
    let parsed = parse_ass(raw);
    assert!(
        parsed
            .warnings
            .iter()
            .any(|warning| warning.line == 2 && warning.message.contains("Text")),
        "{:?}",
        parsed.warnings
    );
    assert_eq!(parsed.value.events().count(), 0);
    assert_eq!(serialize_ass(&parsed.value), raw);
}
