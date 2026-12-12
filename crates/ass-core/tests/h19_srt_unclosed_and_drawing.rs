use ass_core::{AssEvent, AssTime, LineEnding, ScriptFile, write_srt};

fn srt_cue_body(ass_text: &str) -> String {
    let mut script = ScriptFile::new_default();
    script.line_ending = LineEnding::Lf;
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(200),
            ass_text,
        ));
    let srt = write_srt(&script);
    if srt.trim().is_empty() {
        return String::new();
    }
    let mut lines = srt.lines();
    let _idx = lines.next();
    let _ts = lines.next();
    lines.collect::<Vec<_>>().join("\n").trim_end().to_owned()
}

#[test]
fn h19_ass_to_srt_html_unclosed_brace_and_drawing_cases() {
    let cases: &[(&str, &str)] = &[
        ("Hello {world", "Hello {world"),
        (r"Hi {\i1there", r"Hi {\i1there"),
        (r"Hi {a\Nb", "Hi {a\nb"),
        (r"Hi {a\hb", "Hi {a b"),
        (r"A{\p1}m 0 0 l 10 10{\p0}B", "AB"),
        (r"A{\p+1}m 0 0 l 10 10{\p}B", "AB"),
        (r"A{\p1}m 0 0 l 10 10{\r}B", "AB"),
        (r"A{\p1}m 0 0 l 10 10{\rDefault}B", "AB"),
        (r"A{\p1}m 0 0{\rnd10}l 10 10{\p0}B", "AB"),
        (r"A{\p1}m 0 0{unclosed", "A"),
        (r"{\p2}m 0 0 l 100 100", ""),
        (r"{\p0}Hello", "Hello"),
        (r"{\i1}Hello {world", "<i>Hello {world</i>"),
    ];

    for &(input, expected) in cases {
        assert_eq!(
            srt_cue_body(input),
            expected,
            "write_srt / ass_to_srt_html failed for {input:?}"
        );
    }
}
