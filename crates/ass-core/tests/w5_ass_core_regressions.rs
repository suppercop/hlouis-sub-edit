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
