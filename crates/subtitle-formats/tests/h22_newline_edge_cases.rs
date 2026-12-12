use ass_core::{AssEvent, AssStyle, AssTime, EventKind, ScriptFile, StyleEntry};
use subtitle_formats::{microdvd, ssa, transtation, txt};

#[test]
fn h22_1_ssa_lone_cr_and_newlines_in_fields_roundtrip() {
    let mut script = ScriptFile::new_default();
    {
        let styles = script.ensure_styles_section_mut();
        let mut st = AssStyle::default();
        st.set_name("Main\r\nStyle");
        st.set_fontname("Test\rFont\nSans");
        styles.entries.push(StyleEntry::Style(Box::new(st)));
    }
    {
        let mut ev = AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(300),
            "First\rSecond\r\nThird\nFourth",
        );
        ev.set_style("Main\r\nStyle");
        ev.set_name("Hero\r\nOne");
        ev.set_effect("Fx\rTag\nVal");
        script.ensure_events_section_mut().push_event(ev);
    }

    let written = ssa::write_ssa(&script);
    let (parsed, warnings) = ssa::open_ssa(&written).expect("parse written SSA");
    assert!(warnings.is_empty(), "unexpected SSA warnings: {warnings:?}");

    let events: Vec<_> = parsed.events().collect();
    assert_eq!(events.len(), 1, "newlines in fields broke SSA CSV row");
    assert_eq!(events[0].text(), r"First\NSecond\NThird\NFourth");
    assert_eq!(events[0].style(), "MainStyle");
    assert_eq!(events[0].name(), "HeroOne");
    assert_eq!(events[0].effect(), "FxTagVal");

    let parsed_style = parsed
        .styles()
        .find(|s| s.name() == "MainStyle")
        .expect("MainStyle should round-trip");
    assert_eq!(parsed_style.fontname(), "TestFontSans");
}

#[test]
fn h22_2_microdvd_has_fps_header_with_cr_only_line_endings() {
    let cr_only = "{1}{1}25.000\r{25}{50}Hello\r{60}{90}World\r";
    assert!(
        microdvd::has_fps_header(cr_only),
        "CR-only MicroDVD file must detect FPS header"
    );
    let (script, warnings) = microdvd::open_microdvd(cr_only, None).expect("open cr-only sub");
    assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
    let events: Vec<_> = script.events().collect();
    assert_eq!(events.len(), 2);
    // At 25.000 fps: start (25 - 0.5)/25 = 0.98 s (98 cs), inclusive end (50 + 0.5)/25 = 2.02 s (202 cs).
    assert_eq!(events[0].start(), AssTime::from_cs(98));
    assert_eq!(events[0].end(), AssTime::from_cs(202));
}

#[test]
fn h22_3_txt_multiline_comment_roundtrips_all_lines_as_comments() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    let mut c = AssEvent::dialogue(AssTime::ZERO, AssTime::ZERO, r"Note line 1\NNote line 2");
    c.set_kind(EventKind::Comment);
    sec.push_event(c);
    sec.push_event(AssEvent::dialogue(
        AssTime::ZERO,
        AssTime::ZERO,
        "Spoken line",
    ));

    let written = txt::write_txt(&script);
    let (reopened, warnings) = txt::open_txt(&written, ':', '#').expect("reopen txt");
    assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");

    let events: Vec<_> = reopened.events().collect();
    let non_header: Vec<_> = events
        .into_iter()
        .filter(|e| !e.text().contains("Exported by"))
        .collect();
    assert_eq!(non_header.len(), 3);
    assert_eq!(non_header[0].kind(), EventKind::Comment);
    assert_eq!(non_header[0].text(), "Note line 1");
    assert_eq!(
        non_header[1].kind(),
        EventKind::Comment,
        "line 2 of multi-line comment must reopen as Comment, not Dialogue"
    );
    assert_eq!(non_header[1].text(), "Note line 2");
    assert_eq!(non_header[2].kind(), EventKind::Dialogue);
    assert_eq!(non_header[2].text(), "Spoken line");
}

#[test]
fn h19_transtation_unclosed_brace_does_not_enable_italic() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(100),
        AssTime::from_cs(200),
        r"Hello {\i1\an8",
    ));
    sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(300),
        AssTime::from_cs(400),
        r"{\i1}Real italic",
    ));

    let out = transtation::write_transtation_with_fps(&script, 25.0).expect("transtation");
    let body = out.strip_prefix('\u{FEFF}').unwrap_or(&out);
    let headers: Vec<&str> = body
        .lines()
        .filter(|l| l.starts_with("SUB[") && l.len() > 5)
        .collect();
    assert_eq!(headers.len(), 2, "expected 2 cue headers, got: {headers:?}");
    assert!(
        headers[0].starts_with("SUB[0 N "),
        "unclosed {{\\i1 must not set italic flag: {}",
        headers[0]
    );
    assert!(
        headers[1].starts_with("SUB[0 I "),
        "closed {{\\i1}} must set italic flag: {}",
        headers[1]
    );
}
