use ass_core::{AssEvent, AssStyle, AssTime, EventKind, LineEnding, ScriptFile};
use subtitle_formats::{
    OpenOptions, SubtitleFormat, SubtitleFormatError, WriteOptions, open_subtitle_bytes,
    open_subtitle_text, ssa, write_subtitle_bytes, write_subtitle_text,
};

fn build_sample_script() -> ScriptFile {
    let mut script = ScriptFile::new_default();
    script.has_bom = false;
    script.line_ending = LineEnding::Lf;
    let sec = script.ensure_events_section_mut();
    sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(100),
        AssTime::from_cs(350),
        "Xin chào thế giới! こんにちは世界！",
    ));
    sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(400),
        AssTime::from_cs(720),
        r"Line one\NLine two",
    ));
    script
}

#[test]
fn extension_and_matroska_detection() {
    assert_eq!(
        SubtitleFormat::from_extension("ass"),
        Some(SubtitleFormat::Ass)
    );
    assert_eq!(
        SubtitleFormat::from_extension(".ASS"),
        Some(SubtitleFormat::Ass)
    );
    assert_eq!(
        SubtitleFormat::from_extension(".ssa"),
        Some(SubtitleFormat::Ssa)
    );
    assert_eq!(
        SubtitleFormat::from_extension("SRT"),
        Some(SubtitleFormat::Srt)
    );
    assert_eq!(
        SubtitleFormat::from_extension(".sub"),
        Some(SubtitleFormat::MicroDvd)
    );
    assert_eq!(
        SubtitleFormat::from_extension("txt"),
        Some(SubtitleFormat::PlainText)
    );
    assert_eq!(
        SubtitleFormat::from_extension(".TTXT"),
        Some(SubtitleFormat::Ttxt)
    );
    assert_eq!(
        SubtitleFormat::from_extension(".vtt"),
        Some(SubtitleFormat::WebVtt)
    );
    assert_eq!(SubtitleFormat::from_extension(".sup"), None);

    for fmt in [
        SubtitleFormat::Ass,
        SubtitleFormat::Ssa,
        SubtitleFormat::Srt,
        SubtitleFormat::MicroDvd,
        SubtitleFormat::PlainText,
        SubtitleFormat::Ttxt,
        SubtitleFormat::WebVtt,
    ] {
        assert_eq!(SubtitleFormat::from_extension(fmt.extension()), Some(fmt));
    }

    assert!(SubtitleFormat::is_matroska_extension(".mkv"));
    assert!(SubtitleFormat::is_matroska_extension("MKS"));
    assert!(SubtitleFormat::is_matroska_extension(".mka"));
    assert!(!SubtitleFormat::is_matroska_extension(".mp4"));
    assert!(!SubtitleFormat::is_matroska_extension(".ass"));
}

#[test]
fn empty_input_and_unsupported_format_errors() {
    let opts = OpenOptions::default();
    assert!(matches!(
        open_subtitle_bytes(b"hello", ".xyz", &opts),
        Err(SubtitleFormatError::UnsupportedFormat(_))
    ));
    for fmt in [
        SubtitleFormat::Ass,
        SubtitleFormat::Ssa,
        SubtitleFormat::Srt,
        SubtitleFormat::MicroDvd,
        SubtitleFormat::PlainText,
        SubtitleFormat::Ttxt,
        SubtitleFormat::WebVtt,
    ] {
        assert!(matches!(
            open_subtitle_text("", fmt, &opts),
            Err(SubtitleFormatError::EmptyInput)
        ));
        assert!(matches!(
            open_subtitle_bytes(b"", fmt.extension(), &opts),
            Err(SubtitleFormatError::EmptyInput)
        ));
    }
    assert!(matches!(
        open_subtitle_bytes(
            b"1\n00:00:01,000 --> 00:00:02,000\nHi\n",
            "srt",
            &OpenOptions {
                encoding: Some("not-a-real-charset".to_owned()),
                ..OpenOptions::default()
            }
        ),
        Err(SubtitleFormatError::InvalidEncoding(_))
    ));
}

#[test]
fn ass_byte_identical_roundtrip_lf_and_crlf_bom() {
    let clean_lf = "[Script Info]\nTitle: Clean LF\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:03.50,Default,,0,0,0,,Xin chào & こんにちは\n";
    let opened = open_subtitle_bytes(clean_lf.as_bytes(), "ass", &OpenOptions::default())
        .expect("open clean LF ASS");
    let written = write_subtitle_bytes(
        &opened.script,
        SubtitleFormat::Ass,
        &WriteOptions::default(),
    )
    .expect("write clean LF ASS");
    assert_eq!(written, clean_lf.as_bytes());

    let mut clean_crlf_bom = vec![0xEF, 0xBB, 0xBF];
    clean_crlf_bom.extend_from_slice(clean_lf.replace('\n', "\r\n").as_bytes());
    let opened_bom = open_subtitle_bytes(&clean_crlf_bom, ".ass", &OpenOptions::default())
        .expect("open CRLF BOM ASS");
    assert!(opened_bom.script.has_bom);
    let written_bom = write_subtitle_bytes(
        &opened_bom.script,
        SubtitleFormat::Ass,
        &WriteOptions::default(),
    )
    .expect("write CRLF BOM ASS");
    assert_eq!(written_bom, clean_crlf_bom);
}

#[test]
fn utf16_and_legacy_encodings_roundtrip() {
    let script = build_sample_script();
    for enc in ["UTF-8", "UTF-16LE", "UTF-16BE"] {
        let write_opts = WriteOptions {
            encoding: enc.to_owned(),
            ..WriteOptions::default()
        };
        let bytes =
            write_subtitle_bytes(&script, SubtitleFormat::Srt, &write_opts).expect("encode SRT");
        if enc == "UTF-16LE" {
            assert_eq!(&bytes[..2], &[0xFF, 0xFE]);
        } else if enc == "UTF-16BE" {
            assert_eq!(&bytes[..2], &[0xFE, 0xFF]);
        }
        let opened = open_subtitle_bytes(&bytes, "srt", &OpenOptions::default())
            .expect("auto-detect decode");
        assert_eq!(opened.detected_encoding, enc);
        let texts: Vec<&str> = opened.script.events().map(AssEvent::text).collect();
        assert_eq!(
            texts,
            vec!["Xin chào thế giới! こんにちは世界！", r"Line one\NLine two"]
        );
    }

    // Shift_JIS (Japanese) explicit round-trip
    let mut jp_script = ScriptFile::new_default();
    jp_script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(300),
            "東京の夜明け",
        ));
    let sjis_bytes = write_subtitle_bytes(
        &jp_script,
        SubtitleFormat::Srt,
        &WriteOptions {
            encoding: "Shift_JIS".to_owned(),
            ..WriteOptions::default()
        },
    )
    .expect("encode Shift_JIS");
    let opened_sjis = open_subtitle_bytes(
        &sjis_bytes,
        "srt",
        &OpenOptions {
            encoding: Some("Shift_JIS".to_owned()),
            ..OpenOptions::default()
        },
    )
    .expect("decode Shift_JIS");
    assert_eq!(
        opened_sjis.script.events().next().expect("ev").text(),
        "東京の夜明け"
    );

    // Windows-1258 (Vietnamese) explicit round-trip
    let mut vi_script = ScriptFile::new_default();
    vi_script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(300),
            "Xin chào Việt Nam",
        ));
    let w1258_bytes = write_subtitle_bytes(
        &vi_script,
        SubtitleFormat::Srt,
        &WriteOptions {
            encoding: "windows-1258".to_owned(),
            ..WriteOptions::default()
        },
    )
    .expect("encode windows-1258");
    let opened_vi = open_subtitle_bytes(
        &w1258_bytes,
        "srt",
        &OpenOptions {
            encoding: Some("windows-1258".to_owned()),
            ..OpenOptions::default()
        },
    )
    .expect("decode windows-1258");
    assert_eq!(
        opened_vi.script.events().next().expect("ev").text(),
        "Xin chào Việt Nam"
    );
}

#[test]
fn srt_tricky_corpus_and_aegisub_bug_fixes() {
    let srt = "\u{feff}99\r\n\
00:00:01,005 --> 00:00:02,004 X1:10 Y1:20\r\n\
{\\an8}<i>Italic</i> &amp; <b>Bold</b><br/><u>Under</u> <s>Strike</s>\r\n\r\n\
00:00:01.500 --> 00:00:03.250\r\n\
<font color=\"#FF8000\" face=\"Arial\" size=\"24\">Overlap</font>\r\n\
BROKEN_IDX\r\n\
00:00:05,000 --> 00:00:04,000\r\n\
Inverted clamped\r\n\r\n\
4\r\n\
00:00:06,000 --> 00:00:07,000\r\n";

    let opened = open_subtitle_text(srt, SubtitleFormat::Srt, &OpenOptions::default())
        .expect("open tricky SRT");
    assert_ne!(opened.warnings.len(), 0);
    let evs: Vec<&AssEvent> = opened.script.events().collect();
    assert_eq!(evs.len(), 4);

    // Fix #1: half-up timing rounding (1005ms -> 101cs, 2004ms -> 200cs)
    assert_eq!(evs[0].start().as_cs(), 101);
    assert_eq!(evs[0].end().as_cs(), 200);
    assert!(evs[0].text().contains(r"{\an8}"));
    assert!(evs[0].text().contains(r"{\i1}Italic{\i0}"));
    assert!(evs[0].text().contains(" & "));
    assert!(evs[0].text().contains(r"\N"));

    // Overlapping cue with dot milliseconds and <font>
    assert_eq!(evs[1].start().as_cs(), 150);
    assert_eq!(evs[1].end().as_cs(), 325);
    assert!(evs[1].text().contains(r"\c&H0080FF&"));
    assert!(evs[1].text().contains(r"\fnArial"));
    assert!(evs[1].text().contains(r"\fs24"));

    // Inverted timestamp clamped
    assert_eq!(evs[2].start().as_cs(), 500);
    assert_eq!(evs[2].end().as_cs(), 500);

    // Empty cue at EOF does not fail (unlike Aegisub's FIRST_LINE_OF_BODY throw)
    assert_eq!(evs[3].text(), "");

    // Write back: verify {\an8} preserved and unclosed tags auto-closed (Aegisub bug #809)
    let mut unclosed_script = ScriptFile::new_default();
    unclosed_script.line_ending = LineEnding::Lf;
    unclosed_script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(300),
            r"{\an8\i1\b1}Top bold italic",
        ));
    let written = write_subtitle_text(
        &unclosed_script,
        SubtitleFormat::Srt,
        &WriteOptions::default(),
    )
    .expect("write SRT");
    assert!(
        written.contains("{\\an8}<i><b>Top bold italic</b></i>")
            || written.contains("{\\an8}<b><i>Top bold italic</i></b>")
            || written.contains("{\\an8}<i><b>Top bold italic</i></b>")
    );
    assert!(written.contains("</b>"));
    assert!(written.contains("</i>"));
}

#[test]
fn ssa_golden_conversion_and_roundtrip() {
    let pairs = [
        (1, 1),
        (2, 2),
        (3, 3),
        (4, 9),
        (5, 10),
        (6, 11),
        (7, 5),
        (8, 6),
        (9, 7),
    ];
    for (ass_a, ssa_a) in pairs {
        assert_eq!(ssa::ass_to_ssa_alignment(ass_a), ssa_a);
        assert_eq!(ssa::ssa_to_ass_alignment(ssa_a), ass_a);
    }

    let mut script = ScriptFile::new_default();
    script.line_ending = LineEnding::Lf;
    let mut style = AssStyle::default();
    style.set_name("TopSign");
    style.set_alignment(8);
    style.set_primary_colour("&H00FFFFFF");
    style.set_bold(-1);
    script.ensure_styles_section_mut().insert_style(1, style);
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(125),
            AssTime::from_cs(450),
            "SSA golden line",
        ));

    let ssa_text = write_subtitle_text(&script, SubtitleFormat::Ssa, &WriteOptions::default())
        .expect("write SSA");
    assert!(ssa_text.contains("ScriptType: v4.00\n"));
    assert!(ssa_text.contains("[V4 Styles]\n"));
    assert!(ssa_text.contains(
        "Format: Marked, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n"
    ));
    assert!(
        ssa_text
            .contains("Dialogue: Marked=0,0:00:01.25,0:00:04.50,Default,,0,0,0,,SSA golden line\n")
    );
    assert!(ssa_text.contains("Style: TopSign,Arial,48,16777215,"));

    let reopened = open_subtitle_text(&ssa_text, SubtitleFormat::Ssa, &OpenOptions::default())
        .expect("reopen SSA");
    assert!(
        reopened.warnings.is_empty(),
        "warnings: {:?}",
        reopened.warnings
    );
    assert_eq!(
        reopened
            .script
            .script_info()
            .expect("info")
            .get("ScriptType"),
        Some("v4.00+")
    );
    let top_style = reopened
        .script
        .styles()
        .find(|s| s.name() == "TopSign")
        .expect("TopSign style");
    assert_eq!(top_style.alignment(), 8);
    assert_eq!(top_style.primary_colour(), "&H00FFFFFF");
    assert_eq!(top_style.bold(), -1);
    assert_eq!(
        reopened.script.events().next().expect("ev").text(),
        "SSA golden line"
    );
}

#[test]
fn microdvd_golden_and_tricky_corpus() {
    let sub = "\u{feff}{1}{1}25.000000\r\n\
{25}{75}{Y:i}Italic whole|Second line\r\n\
[100][150]{y:b}{c:$00FF00}Local green bold|Plain line\r\n\
{200}{180}Inverted frame\r\n";

    let opened = open_subtitle_text(sub, SubtitleFormat::MicroDvd, &OpenOptions::default())
        .expect("open MicroDVD");
    assert_eq!(opened.warnings.len(), 1);
    let evs: Vec<&AssEvent> = opened.script.events().collect();
    assert_eq!(evs.len(), 3);
    assert_eq!(evs[0].start().as_cs(), 100);
    assert_eq!(evs[0].end().as_cs(), 300);
    assert_eq!(evs[0].text(), r"{\i1}Italic whole\NSecond line");
    assert_eq!(
        evs[1].text(),
        r"{\b1}{\c&H00FF00&}Local green bold{\b0\c}\NPlain line"
    );
    assert_eq!(evs[2].start().as_cs(), 800);
    assert_eq!(evs[2].end().as_cs(), 800);

    let written = write_subtitle_text(
        &opened.script,
        SubtitleFormat::MicroDvd,
        &WriteOptions {
            microdvd_fps: 25.0,
            ..WriteOptions::default()
        },
    )
    .expect("write MicroDVD");
    assert!(written.starts_with("{1}{1}25.000000\n"));
    assert!(written.contains("{25}{75}Italic whole|Second line\n"));
}

#[test]
fn plain_text_transcript_golden_and_timecode_rejection() {
    let tc = "# timecode format v2\n0\n41.708\n";
    assert!(matches!(
        open_subtitle_text(tc, SubtitleFormat::PlainText, &OpenOptions::default()),
        Err(SubtitleFormatError::ParseError(_))
    ));

    let txt = "# Scene 1 note\nAlice: Hello there!\nBob: Hi Alice!\n  Continuation for Bob\n";
    let opened = open_subtitle_text(txt, SubtitleFormat::PlainText, &OpenOptions::default())
        .expect("open TXT");
    let evs: Vec<&AssEvent> = opened.script.events().collect();
    assert_eq!(evs.len(), 4);
    assert_eq!(evs[0].kind(), EventKind::Comment);
    assert_eq!(evs[0].text(), "Scene 1 note");
    assert_eq!(evs[1].name(), "Alice");
    assert_eq!(evs[1].text(), "Hello there!");
    assert_eq!(evs[2].name(), "Bob");
    assert_eq!(evs[3].name(), "Bob");
    assert_eq!(evs[3].text(), "Continuation for Bob");

    let written = write_subtitle_text(
        &opened.script,
        SubtitleFormat::PlainText,
        &WriteOptions::default(),
    )
    .expect("write TXT");
    assert!(written.contains("Alice: Hello there!\n"));
    assert!(written.contains("Bob: Hi Alice!\n"));
}

#[test]
fn ttxt_v10_v11_golden_and_roundtrip() {
    let v10 = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<TextStream version=\"1.0\">\n\
  <TextSample sampleTime=\"00:00:01.000\" text=\"'First line''Second line'\"/>\n\
  <TextSample sampleTime=\"00:00:03.500\" text=\"\"/>\n\
</TextStream>\n";
    let opened10 = open_subtitle_text(v10, SubtitleFormat::Ttxt, &OpenOptions::default())
        .expect("open TTXT 1.0");
    let evs10: Vec<&AssEvent> = opened10.script.events().collect();
    assert_eq!(evs10.len(), 1);
    assert_eq!(evs10[0].start().as_cs(), 100);
    assert_eq!(evs10[0].end().as_cs(), 350);
    assert_eq!(evs10[0].text(), r"First line\NSecond line");

    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(250),
            r#"A & B <tag> "quoted" 'single'\N日本語 & Tiếng Việt"#,
        ));
    let xml = write_subtitle_text(&script, SubtitleFormat::Ttxt, &WriteOptions::default())
        .expect("write TTXT 1.1");
    assert!(xml.contains("<TextStream version=\"1.1\">"));
    assert!(xml.contains("<TextStreamHeader width=\"400\" height=\"60\""));
    assert!(xml.contains("&amp;"));
    assert!(xml.contains("&lt;tag&gt;"));

    let reopened = open_subtitle_text(&xml, SubtitleFormat::Ttxt, &OpenOptions::default())
        .expect("reopen TTXT 1.1");
    let ev = reopened.script.events().next().expect("ev");
    assert_eq!(ev.start().as_cs(), 100);
    assert_eq!(ev.end().as_cs(), 250);
    assert_eq!(
        ev.text(),
        r#"A & B <tag> "quoted" 'single'\N日本語 & Tiếng Việt"#
    );

    assert!(matches!(
        open_subtitle_text(
            "<WrongRoot/>",
            SubtitleFormat::Ttxt,
            &OpenOptions::default()
        ),
        Err(SubtitleFormatError::ParseError(_))
    ));
}

#[test]
fn webvtt_roundtrip_and_tricky_corpus() {
    let vtt = "\u{feff}WEBVTT - Test\r\n\r\n\
NOTE comment\r\n\r\n\
STYLE\r\n::cue { color: white; }\r\n\r\n\
REGION\r\nid:r1\r\n\r\n\
NOTE1\r\n00:01.500 --> 00:03.000 align:center\r\nXin chào <i>Việt Nam</i>\r\n\r\n\
00:00:04.000 --> 00:00:06.000\r\n日本語の字幕\r\n";

    let opened =
        open_subtitle_text(vtt, SubtitleFormat::WebVtt, &OpenOptions::default()).expect("open VTT");
    assert!(
        opened.warnings.is_empty(),
        "warnings: {:?}",
        opened.warnings
    );
    let written = write_subtitle_text(
        &opened.script,
        SubtitleFormat::WebVtt,
        &WriteOptions::default(),
    )
    .expect("write VTT");
    let reopened = open_subtitle_text(&written, SubtitleFormat::WebVtt, &OpenOptions::default())
        .expect("reopen VTT");
    assert_eq!(reopened.script.events().count(), 2);
}

#[test]
fn huge_20k_roundtrip_all_formats() {
    let mut script = ScriptFile::new_default();
    script.has_bom = false;
    script.line_ending = LineEnding::Lf;
    let sec = script.ensure_events_section_mut();
    sec.reserve_entries(20_000);
    for i in 0..20_000u32 {
        let s = AssTime::from_cs(i * 100);
        let e = AssTime::from_cs(i * 100 + 80);
        sec.push_event(AssEvent::dialogue(s, e, format!("Subtitle line {i}")));
    }

    let write_opts = WriteOptions::default();
    let open_opts = OpenOptions::default();
    for fmt in [
        SubtitleFormat::Ass,
        SubtitleFormat::Ssa,
        SubtitleFormat::Srt,
        SubtitleFormat::MicroDvd,
        SubtitleFormat::PlainText,
        SubtitleFormat::Ttxt,
        SubtitleFormat::WebVtt,
    ] {
        let text = write_subtitle_text(&script, fmt, &write_opts).expect("write 20k");
        let opened = open_subtitle_text(&text, fmt, &open_opts).expect("open 20k");
        let expected = if fmt == SubtitleFormat::PlainText {
            20_001
        } else {
            20_000
        };
        assert_eq!(
            opened.script.events().count(),
            expected,
            "event count mismatch for {fmt:?}"
        );
    }
}
