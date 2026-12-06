//! W5 cross-review regression tests for `ass-core`.

use ass_core::line_class_meta::{
    StyleClassOverride, read_style_class_overrides, write_style_class_overrides,
};
use ass_core::tags::{OverrideItem, TagArgs, TextBlock, parse_text_blocks, scan_override_block};
use ass_core::{
    AssEvent, AssStyle, AssTime, EditCommand, EventEntry, EventsSection, KeyValueEntry, ScriptFile,
    decode_bytes_cow, parse_ass, parse_ass_bytes, parse_srt, serialize_ass,
};
use std::borrow::Cow;
use std::collections::BTreeMap;

#[test]
fn transform_with_comma_in_font_name_does_not_drop_fn_tag() {
    let blocks = parse_text_blocks(r"{\t(0,500,\fnArial, Bold\fs40)}Hi");
    let TextBlock::Override { items, .. } = &blocks[0] else {
        panic!("expected override block");
    };
    let OverrideItem::Tag(t) = &items[0] else {
        panic!("expected \\t tag");
    };
    let TagArgs::Transform {
        t1,
        t2,
        accel,
        items: inner,
    } = &t.args
    else {
        panic!("expected Transform args, got {:?}", t.args);
    };
    assert_eq!(*t1, Some(0));
    assert_eq!(*t2, Some(500));
    assert_eq!(*accel, None);
    assert!(
        inner.iter().any(|it| matches!(it, OverrideItem::Tag(tg) if tg.name == "fn" && tg.raw_args == "Arial, Bold")),
        "expected \\fnArial, Bold inside \\t, got {inner:?}"
    );
}

#[test]
fn vsfiltermod_rndx_rndy_rndz_tags_match_longest_prefix() {
    let blocks = parse_text_blocks(r"{\rndx5\rndy6\rndz7\rnd8\rDefault}Hi");
    let TextBlock::Override { items, .. } = &blocks[0] else {
        panic!("expected override block");
    };
    let names: Vec<&str> = items
        .iter()
        .filter_map(|it| match it {
            OverrideItem::Tag(t) => Some(t.name.as_str()),
            OverrideItem::Comment(_) => None,
        })
        .collect();
    assert_eq!(names, vec!["rndx", "rndy", "rndz", "rnd", "r"]);
}

#[test]
fn scan_override_block_handles_out_of_range_and_mid_utf8_start_without_panic() {
    let text = "Tiếng Việt}";
    // Out of range
    let (end, closed) = scan_override_block(text, 999, |_| {});
    assert_eq!(end, text.len());
    assert!(!closed);
    // Mid-UTF-8 byte (inside 'ế')
    let (end2, closed2) = scan_override_block(text, 3, |_| {});
    assert_eq!(end2, 3);
    assert!(!closed2);
}

#[test]
fn lone_cr_in_event_text_is_sanitized_on_serialize() {
    let input = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Hello\rWorld\n";
    let script = parse_ass(input).value;
    let out = serialize_ass(&script);
    assert!(
        !out.contains("Hello\rWorld"),
        "raw lone CR must be sanitized on serialization: {out:?}"
    );
}

#[test]
fn duplicate_line_class_header_entries_are_deduplicated_on_write() {
    let mut script = ScriptFile::new_default();
    let info = script.ensure_script_info_mut();
    info.entries.push(KeyValueEntry::KeyValue {
        key: "HLouis Line Class".to_owned(),
        separator: ": ".to_owned(),
        value: "OP=karaoke".to_owned(),
    });
    info.entries.push(KeyValueEntry::KeyValue {
        key: "HLouis Line Class".to_owned(),
        separator: ": ".to_owned(),
        value: "OP=dialogue".to_owned(),
    });
    let mut overrides = BTreeMap::new();
    overrides.insert("OP".to_owned(), StyleClassOverride::Karaoke);
    write_style_class_overrides(&mut script, &overrides);
    let read_back = read_style_class_overrides(&script);
    assert_eq!(read_back.get("OP"), Some(&StyleClassOverride::Karaoke));
}

#[test]
fn srt_font_tag_rejects_malformed_size_and_sanitizes_face() {
    let srt = "1\n00:00:01,000 --> 00:00:02,000\n<font face=\"Arial{\\b1}\" size=\"1.2.3\">Hello</font>\n";
    let script = parse_srt(srt).value;
    let ev = script.events().next().expect("event");
    assert!(
        !ev.text().contains(r"\fs1.2.3"),
        "invalid size must be ignored: {}",
        ev.text()
    );
    assert!(
        !ev.text().contains(r"\b1"),
        "injected brace/backslash must be stripped: {}",
        ev.text()
    );
}

#[test]
fn insert_event_and_style_out_of_range_do_not_create_empty_sections() {
    let mut script = ScriptFile {
        sections: Vec::new(),
        ..ScriptFile::default()
    };
    let ev_cmd = EditCommand::InsertEvent {
        index: 5,
        event: AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(100), "x"),
    };
    assert!(ev_cmd.apply(&mut script).is_err());
    assert!(script.events_section().is_none());

    let st_cmd = EditCommand::InsertStyle {
        index: 5,
        style: Box::new(AssStyle::default()),
    };
    assert!(st_cmd.apply(&mut script).is_err());
    assert!(script.styles_section().is_none());
}

#[test]
fn decode_bytes_cow_borrows_utf8_zero_copy() {
    let raw = b"[Script Info]\nScriptType: v4.00+\n";
    let (cow, enc) = decode_bytes_cow(raw);
    assert!(matches!(cow, Cow::Borrowed(_)));
    assert_eq!(enc.name, "UTF-8");
    let (parsed, _) = parse_ass_bytes(raw);
    assert!(parsed.value.script_info().is_some());
}

#[test]
fn lazy_event_positions_transitions_cleanly_on_non_event_entry() {
    let mut sec = EventsSection::new("[Events]");
    for i in 0..10u32 {
        sec.push_event(AssEvent::dialogue(
            AssTime::from_cs(i * 10),
            AssTime::from_cs(i * 10 + 5),
            format!("L{i}"),
        ));
    }
    assert_eq!(sec.event_count(), 10);
    assert_eq!(sec.get_event(7).expect("e7").text(), "L7");
    sec.push_entry(EventEntry::Comment("; divider".to_owned()));
    sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(100),
        AssTime::from_cs(110),
        "L10",
    ));
    assert_eq!(sec.event_count(), 11);
    assert_eq!(sec.entry_index_of_event(10), Some(11));
    assert_eq!(sec.get_event(10).expect("e10").text(), "L10");
}

#[test]
fn d05_repeated_events_headers_do_not_trigger_quadratic_reserve() {
    let mut raw = String::from("[Script Info]\nScriptType: v4.00+\n\n");
    for _ in 0..20_000 {
        raw.push_str("[Events]\n");
    }
    raw.push_str(
        "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
    );
    raw.push_str("Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Ok\n");

    let parsed = parse_ass(&raw);
    assert_eq!(parsed.value.events().count(), 1);
    assert_eq!(parsed.value.events().next().expect("ev").text(), "Ok");
}

#[test]
fn g13_duplicate_sections_target_last_and_pre_format_events_preserve_position() {
    let dup = "[Script Info]\nTitle: First\n\n\
               [Script Info]\nTitle: Second\n\n\
               [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
               Style: FirstStyle,Arial,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
               [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
               Style: SecondStyle,Arial,22,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
               [Aegisub Project Garbage]\nActive Line: 1\n\n\
               [Aegisub Project Garbage]\nActive Line: 9\n";
    let mut script = parse_ass(dup).value;
    assert_eq!(
        script.script_info().and_then(|s| s.get("Title")),
        Some("Second")
    );
    script.ensure_script_info_mut().set("Title", "Edited");
    assert_eq!(
        script.script_info().and_then(|s| s.get("Title")),
        Some("Edited")
    );
    assert_eq!(
        script.aegisub_garbage().and_then(|s| s.get("Active Line")),
        Some("9")
    );
    let style_names: Vec<&str> = script.styles().map(AssStyle::name).collect();
    assert_eq!(style_names, vec!["SecondStyle"]);
    assert_eq!(
        script.styles_section_mut().expect("styles").style_count(),
        1
    );

    let pre_fmt = "[Script Info]\nScriptType: v4.00+\n\n\
                   [V4+ Styles]\n; before style fmt\n\
                   Style: Pre,Arial,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\
                   Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
                   Style: Post,Arial,22,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
                   [Events]\n; before event fmt\n\
                   Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Pre\n\
                   Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
                   Dialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,Post\n";
    let pre_parsed = parse_ass(pre_fmt).value;
    let out = serialize_ass(&pre_parsed);
    assert_eq!(out, pre_fmt);
}

#[test]
fn g05_srt_bare_cr_does_not_bypass_sanitization_and_supports_mac_cr() {
    let outcome = parse_srt("1\n00:00:01,000 --> 00:00:02,000\nA\rB\n");
    let ass = serialize_ass(&outcome.value);
    assert!(
        !ass.contains("A\rB"),
        "raw bare CR leaked into ASS: {ass:?}"
    );
    assert!(ass.contains(r"A\NB"), "expected A\\NB in ASS: {ass}");

    let mac_cr = "1\r00:00:03,000 --> 00:00:04,500\rHello\rWorld\r";
    let mac_parsed = parse_srt(mac_cr);
    assert!(mac_parsed.warnings.is_empty(), "{:?}", mac_parsed.warnings);
    assert_eq!(
        mac_parsed.value.events().next().expect("ev").text(),
        r"Hello\NWorld"
    );
}

#[test]
fn g17_bomless_utf16_cjk_heavy_and_odd_trailing_byte() {
    let mut text = String::from("; ");
    for _ in 0..300 {
        text.push('日');
    }
    text.push_str("\n[Script Info]\nTitle: Test\n");
    let mut le: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let (little_decoded, little_charset) = decode_bytes_cow(&le);
    assert_eq!(little_charset.name, "UTF-16LE");
    assert_eq!(little_decoded, text);

    let be: Vec<u8> = text.encode_utf16().flat_map(u16::to_be_bytes).collect();
    let (big_decoded, big_charset) = decode_bytes_cow(&be);
    assert_eq!(big_charset.name, "UTF-16BE");
    assert_eq!(big_decoded, text);

    // Odd stray trailing byte still identifies UTF-16LE instead of misdecoding as CP1252.
    le.push(0x20);
    let (_dec_odd, enc_odd) = decode_bytes_cow(&le);
    assert_eq!(enc_odd.name, "UTF-16LE");
    assert!(enc_odd.had_errors);
    let _ = be.len();
}
