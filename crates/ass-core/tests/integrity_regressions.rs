use ass_core::extradata::{decode_inline_string, encode_inline_string};
use ass_core::{
    AssEvent, AssTime, EditCommand, EventTimeChange, ScriptFile, Section, UndoHistory,
    decode_bytes, parse_ass, parse_ass_bytes, parse_srt, parse_text_blocks, serialize_ass,
    serialize_ass_bytes,
};

#[test]
fn extradata_inline_string_preserves_utf8_roundtrip() {
    for sample in ["Tiếng Việt", "日本語テスト", "a#b,c:d\ne", "plain"] {
        let encoded = encode_inline_string(sample);
        assert_eq!(decode_inline_string(&encoded), sample);
    }
}

#[test]
fn fonts_uuencoded_bracket_line_does_not_split_section() {
    let raw = "[Script Info]\nScriptType: v4.00+\n\n[Fonts]\nfontname: test.ttf\n[!!!!]\nABCD\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Hi\n";
    let script = parse_ass(raw).value;
    assert!(
        !script
            .sections
            .iter()
            .any(|s| matches!(s, Section::Unknown(_)))
    );
    assert_eq!(serialize_ass(&script), raw);
}

#[test]
fn decode_bytes_handles_bomless_utf16_utf32le_and_double_utf8_bom() {
    let utf16_no_bom: Vec<u8> = "[Script Info]\r\nScriptType: v4.00+\r\n"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    let (decoded, enc) = decode_bytes(&utf16_no_bom);
    assert_eq!(enc.name, "UTF-16LE");
    assert!(decoded.starts_with("[Script Info]"));

    let mut utf32le = vec![0xFF, 0xFE, 0x00, 0x00];
    for ch in "[Script Info]\n".chars() {
        utf32le.extend_from_slice(&(ch as u32).to_le_bytes());
    }
    let (decoded32, enc32) = decode_bytes(&utf32le);
    assert_eq!(enc32.name, "UTF-32LE");
    assert_eq!(decoded32, "[Script Info]\n");

    let double_bom = b"\xEF\xBB\xBF\xEF\xBB\xBF[Script Info]\n";
    let (parsed, _) = parse_ass_bytes(double_bom);
    assert_eq!(serialize_ass_bytes(&parsed.value), double_bom);
}

#[test]
fn uppercase_format_and_extra_style_commas_and_overflow_time_roundtrip() {
    let raw =
        "[Events]\nFormat: LAYER, START, END, TEXT\nDialogue: 1,0:00:01.00,0:00:02.00,Hello\n";
    let s = parse_ass(raw).value;
    let ev = s.events().next().expect("event");
    assert_eq!(ev.layer(), 1);
    assert_eq!(ev.start(), AssTime::from_cs(100));
    assert_eq!(ev.text(), "Hello");

    let overflow_raw = "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,12000:00:00.00,12000:00:01.00,Default,,0,0,0,,Hi\n";
    assert_eq!(serialize_ass(&parse_ass(overflow_raw).value), overflow_raw);

    let style_raw = "[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,128,extra\n";
    let parsed_style = parse_ass(style_raw).value;
    assert_eq!(parsed_style.styles().next().expect("style").encoding(), 128);
}

#[test]
fn custom_format_trailing_csv_field_is_sanitized_after_edit() {
    // Non-Text fields do not own CSV separators. Supply an invalid Style through the
    // model to test serializer sanitization, independently from where the parser puts commas.
    let raw = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Text, Style\nDialogue: 0,0:00:01.00,0:00:02.00,Hello,A,B\n";
    let mut script = parse_ass(raw).value;
    assert_eq!(
        serialize_ass(&script),
        raw,
        "original custom row stays byte-identical"
    );
    {
        let ev = script
            .events_section_mut()
            .expect("events")
            .get_event_mut(0)
            .expect("ev");
        assert_eq!(ev.text(), "Hello,A");
        assert_eq!(ev.style(), "B");
        ev.set_style("A,B");
        assert_eq!(ev.style(), "A,B");
        ev.set_text_str("World");
    }
    let out = serialize_ass(&script);
    assert!(
        out.contains("Dialogue: 0,0:00:01.00,0:00:02.00,World,AB"),
        "expected sanitized style without comma, got:\n{out}"
    );
}

#[test]
fn serializer_sanitizes_newlines_commas_and_non_finite_style_floats() {
    let mut script = ScriptFile::new_default();
    let mut ev = AssEvent::dialogue(
        AssTime::ZERO,
        AssTime::from_cs(100),
        "Line1\r\nLine2\nLine3",
    );
    ev.set_name("Alice, Bob");
    script.ensure_events_section_mut().push_event(ev);
    script
        .styles_section_mut()
        .expect("styles")
        .get_style_mut(0)
        .expect("default")
        .set_fontsize(f64::NAN);

    let serialized = serialize_ass(&script);
    assert!(!serialized.contains("NaN"));
    let reparsed = parse_ass(&serialized).value;
    let rev = reparsed.events().next().expect("event");
    assert_eq!(rev.text(), "Line1\\NLine2\\NLine3");
    assert_eq!(rev.name(), "Alice Bob");
}

#[test]
fn batch_and_modify_event_times_and_insert_are_atomic_and_keep_undo_consistent() {
    let mut s = ScriptFile::new_default();
    s.ensure_events_section_mut().push_event(AssEvent::dialogue(
        AssTime::ZERO,
        AssTime::from_cs(100),
        "A",
    ));
    let mut h = UndoHistory::default();

    // Out-of-range InsertEvent must fail cleanly rather than clamping and breaking undo.
    assert!(
        h.execute(
            &mut s,
            EditCommand::InsertEvent {
                index: 99,
                event: AssEvent::default(),
            }
        )
        .is_err()
    );
    assert_eq!(s.events().count(), 1);

    // Mid-batch failure must roll back earlier mutations.
    assert!(
        h.execute(
            &mut s,
            EditCommand::Batch(vec![
                EditCommand::ModifyEventText {
                    index: 0,
                    before: "A".to_owned(),
                    after: "B".to_owned(),
                },
                EditCommand::DeleteEvent {
                    index: 99,
                    event: AssEvent::default(),
                },
            ])
        )
        .is_err()
    );
    assert_eq!(s.events().next().expect("ev").text(), "A");
    assert_eq!(h.undo_len(), 0);

    // ModifyEventTimes must pre-validate all indices before mutating any event.
    assert!(
        h.execute(
            &mut s,
            EditCommand::ModifyEventTimes(vec![
                EventTimeChange {
                    index: 0,
                    before_start: AssTime::ZERO,
                    before_end: AssTime::from_cs(100),
                    after_start: AssTime::from_cs(50),
                    after_end: AssTime::from_cs(150),
                },
                EventTimeChange {
                    index: 99,
                    before_start: AssTime::ZERO,
                    before_end: AssTime::ZERO,
                    after_start: AssTime::ZERO,
                    after_end: AssTime::ZERO,
                },
            ])
        )
        .is_err()
    );
    assert_eq!(s.events().next().expect("ev").start(), AssTime::ZERO);
}

#[test]
fn srt_font_color_ignores_color_inside_face_and_deep_transform_does_not_overflow_stack() {
    let srt =
        "1\n00:00:01,000 --> 00:00:02,000\n<font face=\"Watercolor\" color=\"#FF0000\">Hi</font>\n";
    let parsed = parse_srt(srt).value;
    assert!(
        parsed
            .events()
            .next()
            .expect("ev")
            .text()
            .contains("\\c&H0000FF&")
    );

    let deep = format!("{{{}}}", "\\t(".repeat(2_000) + &")".repeat(2_000));
    let blocks = parse_text_blocks(&deep);
    assert_eq!(blocks.len(), 1);
}
