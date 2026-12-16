use ass_core::{AssEvent, AssStyle, AssTime, EventKind, LineEnding, ScriptFile};
use subtitle_formats::{
    OpenOptions, SubtitleFormat, SubtitleFormatError, WriteOptions, ebu_stl, encore, microdvd,
    open_subtitle_bytes, open_subtitle_text, ssa, transtation, txt, write_subtitle_bytes,
    write_subtitle_bytes_lossy, write_subtitle_text,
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
    assert_eq!(
        SubtitleFormat::from_extension(".stl"),
        Some(SubtitleFormat::EbuStl)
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
        SubtitleFormat::EbuStl,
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
fn r10_numeric_braces_in_standalone_srt_and_webvtt() {
    let srt = "1\n00:00:01,000 --> 00:00:02,000\n";
    let vtt = "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\n";
    for (format, header) in [(SubtitleFormat::Srt, srt), (SubtitleFormat::WebVtt, vtt)] {
        for (cue, expected) in [
            ("&#123;Xin <i>chào</i>", r"｛Xin {\i1}chào{\i0}"),
            ("&#x7B;Xin <i>chào</i>", r"｛Xin {\i1}chào{\i0}"),
            ("{Xin <i>chào</i>", r"｛Xin {\i1}chào{\i0}"),
            ("Xin <i>chào</i>", r"Xin {\i1}chào{\i0}"),
            ("Đơn giản", "Đơn giản"),
            ("&#123;x&#125; &#X7b;y", "｛x} {y"),
            (
                "Đầu &#123;A &#x7b;B <i>C</i> &#123;D",
                r"Đầu ｛A ｛B {\i1}C{\i0} {D",
            ),
        ] {
            let source = format!("{header}{cue}\n");
            let opened =
                open_subtitle_text(&source, format, &OpenOptions::default()).expect("open");
            assert!(opened.warnings.is_empty(), "{:?}", opened.warnings);
            let texts: Vec<_> = opened.script.events().map(AssEvent::text).collect();
            assert_eq!(texts, [expected], "{format:?}: {cue}");
        }
    }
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

    // Item 4e: trim trailing space/tab even with double-CR (`\r\r\n`) on SRT import
    let space_srt = "1\r\r\n00:03:59,700 --> 00:04:02,470\r\r\nnhưng xem ra hắn còn   \r\r\nquái vật hơn tôi tưởng đấy.\t \r\r\n";
    let opened_sp = open_subtitle_text(space_srt, SubtitleFormat::Srt, &OpenOptions::default())
        .expect("open trailing-space SRT");
    assert_eq!(
        opened_sp.script.events().next().expect("ev").text(),
        r"nhưng xem ra hắn còn\Nquái vật hơn tôi tưởng đấy."
    );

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
    assert!(written.contains("{\\an8}<i><b>Top bold italic</b></i>"));

    // Item 4e: properly nested HTML tags on SRT export (no `<b><i>Hello </b>world</i>`)
    let mut nested_script = ScriptFile::new_default();
    nested_script.line_ending = LineEnding::Lf;
    nested_script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(300),
            r"{\b1\i1}Hello {\b0}world",
        ));
    let nested_srt = write_subtitle_text(
        &nested_script,
        SubtitleFormat::Srt,
        &WriteOptions::default(),
    )
    .expect("write nested SRT");
    assert!(nested_srt.contains("<b><i>Hello </i></b><i>world</i>"));
    assert!(!nested_srt.contains("<b><i>Hello </b>world</i>"));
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
    assert!(ssa_text.contains("Style: TopSign,Arial,68,16777215,"));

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

    // Item 4a: SSA BackColour=2013265920 (0x78000000) with AlphaLevel=0 -> &H78000000 for OutlineColour & BackColour
    let ssa_alpha = "[Script Info]\nScriptType: v4.00\n\n[V4 Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, TertiaryColour, BackColour, Bold, Italic, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, AlphaLevel, Encoding\nStyle: Default,Netflix Sans Med,78,16777215,255,0,2013265920,0,0,1,3.5,1.5,2,96,96,55,0,1\n\n[Events]\nFormat: Marked, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: Marked=0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Test\n";
    let opened_alpha = open_subtitle_text(ssa_alpha, SubtitleFormat::Ssa, &OpenOptions::default())
        .expect("open SSA with BackColour alpha");
    let def_style = opened_alpha
        .script
        .styles()
        .find(|s| s.name() == "Default")
        .expect("Default style");
    assert_eq!(def_style.outline_colour(), "&H78000000");
    assert_eq!(def_style.back_colour(), "&H78000000");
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
    // Mid-frame rule: (25 - 0.5)/25*1000 = 980ms (98cs), (75 + 0.5)/25*1000 = 3020ms (302cs)
    assert_eq!(evs[0].start().as_cs(), 98);
    assert_eq!(evs[0].end().as_cs(), 302);
    assert_eq!(evs[0].text(), r"{\i1}Italic whole\NSecond line");
    assert_eq!(
        evs[1].text(),
        r"{\b1}{\c&H00FF00&}Local green bold{\b0\c}\NPlain line"
    );
    assert_eq!(evs[2].start().as_cs(), 798);
    assert_eq!(evs[2].end().as_cs(), 798);

    // Item 4b: 15fps {449}{475} -> 0:00:29.90 .. 0:00:31.70 (matching S-d4-aegimp-sub.ass)
    let sub15 = "{1}{1}15.000000\n{449}{475}CÔNG VIÊN GIẢI TRÍ VUI VẺ\n";
    let opened15 = open_subtitle_text(sub15, SubtitleFormat::MicroDvd, &OpenOptions::default())
        .expect("open 15fps sub");
    let ev15 = opened15.script.events().next().expect("ev15");
    assert_eq!(ev15.start().as_cs(), 2990);
    assert_eq!(ev15.end().as_cs(), 3170);

    // Item 4b: missing FPS header returns MicroDvdFpsRequired + 12-entry AEGISUB_FPS_CHOICES
    let nofps = "{240}{480}First line|second\n{720}{1200}Third\n";
    assert!(!microdvd::has_fps_header(nofps));
    assert!(matches!(
        open_subtitle_text(nofps, SubtitleFormat::MicroDvd, &OpenOptions::default()),
        Err(SubtitleFormatError::MicroDvdFpsRequired)
    ));
    assert_eq!(microdvd::AEGISUB_FPS_CHOICES.len(), 12);
    let with_override = open_subtitle_text(
        nofps,
        SubtitleFormat::MicroDvd,
        &OpenOptions {
            microdvd_fps: Some(24.0),
            ..OpenOptions::default()
        },
    )
    .expect("open with override fps");
    assert_eq!(with_override.script.events().count(), 2);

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

    // Item 4c: TxtImportOptions with custom separator, comment starter, and include_blank_lines
    let txt_opts_input = "; note\nAlice -> Hi\n\nBob -> Yo\n";
    let opts = txt::TxtImportOptions {
        actor_separator: "->".to_owned(),
        comment_starter: ";".to_owned(),
        include_blank_lines: true,
    };
    let (script_opts, _) =
        txt::open_txt_with_options(txt_opts_input, &opts).expect("open_txt_with_options");
    let evs_opts: Vec<&AssEvent> = script_opts.events().collect();
    assert_eq!(evs_opts.len(), 4);
    assert_eq!(evs_opts[0].kind(), EventKind::Comment);
    assert_eq!(evs_opts[1].name(), "Alice");
    assert_eq!(evs_opts[1].text(), "Hi");
    assert_eq!(evs_opts[2].kind(), EventKind::Dialogue);
    assert_eq!(evs_opts[2].text(), "");
    assert_eq!(evs_opts[3].name(), "Bob");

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

    // Item 4d: empty clearing sample ends previous event (0:00:31.70 not 0:00:34.76),
    // including v1.1 self-closing `<TextSample sampleTime="..." text="..."/>`.
    let v11_clearing = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<TextStream version=\"1.1\">\n\
  <TextSample sampleTime=\"00:00:29.880\" xml:space=\"preserve\">Row 1</TextSample>\n\
  <TextSample sampleTime=\"00:00:31.700\" xml:space=\"preserve\"></TextSample>\n\
  <TextSample sampleTime=\"00:00:34.760\" xml:space=\"preserve\">Row 2</TextSample>\n\
  <TextSample sampleTime=\"00:00:37.560\" xml:space=\"preserve\"></TextSample>\n\
</TextStream>\n";
    let opened_cl = open_subtitle_text(v11_clearing, SubtitleFormat::Ttxt, &OpenOptions::default())
        .expect("open TTXT clearing");
    let evs_cl: Vec<&AssEvent> = opened_cl.script.events().collect();
    assert_eq!(evs_cl.len(), 2);
    assert_eq!(evs_cl[0].start().as_cs(), 2988);
    assert_eq!(evs_cl[0].end().as_cs(), 3170);
    assert_eq!(evs_cl[1].start().as_cs(), 3476);
    assert_eq!(evs_cl[1].end().as_cs(), 3756);

    let v11_self_closing = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<TextStream version=\"1.1\">\n\
<TextStreamHeader width=\"400\" height=\"60\" layer=\"0\" translation_x=\"0\" translation_y=\"0\"/>\n\
<TextSample sampleTime=\"00:00:01.000\" text=\"First line\"/>\n\
<TextSample sampleTime=\"00:00:03.500\" text=\"\"/>\n\
<TextSample sampleTime=\"00:00:05.000\" text=\"Second line\"/>\n\
<TextSample sampleTime=\"00:00:07.500\" text=\"\"/>\n\
</TextStream>\n";
    let opened_sc = open_subtitle_text(
        v11_self_closing,
        SubtitleFormat::Ttxt,
        &OpenOptions::default(),
    )
    .expect("open TTXT 1.1 self-closing");
    let evs_sc: Vec<&AssEvent> = opened_sc.script.events().collect();
    assert_eq!(evs_sc.len(), 2);
    assert_eq!(
        (
            evs_sc[0].start().as_cs(),
            evs_sc[0].end().as_cs(),
            evs_sc[0].text()
        ),
        (100, 350, "First line")
    );
    assert_eq!(
        (
            evs_sc[1].start().as_cs(),
            evs_sc[1].end().as_cs(),
            evs_sc[1].text()
        ),
        (500, 750, "Second line")
    );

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
fn ebu_stl_encore_and_transtation_writers() {
    let mut script = ScriptFile::new_default();
    script.line_ending = LineEnding::Lf;
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(340),
            r"{\i1}Hello{\i0}\NWorld",
        ));

    let stl_bytes =
        ebu_stl::write_ebu_stl(&script, &ebu_stl::EbuStlOptions::default()).expect("write EBU STL");
    assert_eq!(stl_bytes.len(), 1024 + 128);
    assert_eq!(&stl_bytes[0..3], b"850");
    assert_eq!(&stl_bytes[3..11], b"STL25.01");
    assert_eq!(&stl_bytes[238..243], b"00001");
    assert_eq!(&stl_bytes[243..248], b"00001");
    // TCI for 1.00s @ 25fps = [0, 0, 1, 0], TCO for 3.40s @ 25fps = [0, 0, 3, 10]
    assert_eq!(&stl_bytes[1024 + 5..1024 + 9], &[0, 0, 1, 0]);
    assert_eq!(&stl_bytes[1024 + 9..1024 + 13], &[0, 0, 3, 10]);
    assert_eq!(&stl_bytes[1024 + 16..1024 + 27], b"Hello\x8aWorld");

    let encore_txt = encore::write_encore(&script);
    assert_eq!(
        encore_txt,
        "\u{FEFF}1 00:00:01:00 00:00:03:10 Hello\r\nWorld\r\n"
    );

    let transtation_txt = transtation::write_transtation(&script);
    assert_eq!(
        transtation_txt,
        "\u{FEFF}SUB[0 I 00:00:01:00>00:00:03:10]\r\nHello\r\nWorld\r\nSUB[\r\n"
    );

    let fmt_src = ass_core::parse_ass(
        "[Script Info]\nScriptType: v4.00+\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\nStyle: Alt,Arial,40,&H0000FFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,8,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,{\\b1\\i1}Hello {\\b0}world{\\i0}\nDialogue: 0,0:00:04.00,0:00:06.00,default,,0,0,0,,Lowercase style line\nDialogue: 0,0:00:07.00,0:00:09.00,Missing,,0,0,0,,Missing style line\nDialogue: 0,0:00:10.00,0:00:12.00,Alt,,0,0,0,,{\\an8\\pos(100,100)}Tagged {\\fs60}big{\\fs40} text\nDialogue: 0,0:01:00.00,0:01:05.50,Default,,0,0,0,,Tiếng Việt 字幕 test\\Nsecond line\n",
    )
    .value;
    let encore_fmt = encore::write_encore(&fmt_src);
    assert_eq!(encore_fmt.len(), 246);
    assert!(encore_fmt.starts_with("\u{FEFF}1 00:00:01:00 00:00:03:00 Hello world\r\n"));
    let ts_fmt = transtation::write_transtation(&fmt_src);
    assert_eq!(ts_fmt.len(), 300);
    assert!(ts_fmt.contains("SUB[9 N 00:00:10:00>00:00:12:00]\r\nTagged big text\r\n"));
    assert!(ts_fmt.ends_with("second line\r\nSUB[\r\n"));

    assert_eq!(
        SubtitleFormat::from_path(std::path::Path::new("out.encore.txt")),
        Some(SubtitleFormat::Encore)
    );
    assert_eq!(
        SubtitleFormat::from_path(std::path::Path::new("OUT.TRANSTATION.TXT")),
        Some(SubtitleFormat::TranStation)
    );
    assert_eq!(
        SubtitleFormat::from_path(std::path::Path::new("plain.txt")),
        Some(SubtitleFormat::PlainText)
    );
    assert_eq!(
        SubtitleFormat::from_path(std::path::Path::new("movie.stl")),
        Some(SubtitleFormat::EbuStl)
    );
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

#[test]
fn local_encoding_opens_utf8_bom_utf16_and_legacy_ansi_srt_without_error() {
    let local_opts = OpenOptions {
        encoding: Some("Local".to_owned()),
        ..OpenOptions::default()
    };

    // 1. UTF-8 with BOM + Vietnamese diacritics
    let mut utf8_bom = vec![0xEF, 0xBB, 0xBF];
    utf8_bom.extend_from_slice(
        "1\r\n00:00:01,000 --> 00:00:03,000\r\nXin chào thế giới\r\n".as_bytes(),
    );
    let res_bom = open_subtitle_bytes(&utf8_bom, "srt", &local_opts).expect("Local + UTF-8 BOM");
    assert_eq!(
        res_bom.script.events().next().expect("ev").text(),
        "Xin chào thế giới"
    );
    assert!(res_bom.script.has_bom);

    // 2. UTF-16LE with BOM
    let srt_src = "1\r\n00:00:01,000 --> 00:00:03,000\r\nTiếng Việt 日本語\r\n";
    let mut utf16 = vec![0xFF, 0xFE];
    for u in srt_src.encode_utf16() {
        utf16.extend_from_slice(&u.to_le_bytes());
    }
    let res_u16 = open_subtitle_bytes(&utf16, "srt", &local_opts).expect("Local + UTF-16LE BOM");
    assert_eq!(
        res_u16.script.events().next().expect("ev").text(),
        "Tiếng Việt 日本語"
    );

    // 3. BOM-less UTF-8
    let res_u8 =
        open_subtitle_bytes(srt_src.as_bytes(), "srt", &local_opts).expect("Local + UTF-8");
    assert_eq!(
        res_u8.script.events().next().expect("ev").text(),
        "Tiếng Việt 日本語"
    );

    // 4. Raw Windows-1258 single-byte SRT must NEVER reject "Local" as unsupported encoding.
    let (cp1258, _, _) = encoding_rs::WINDOWS_1258
        .encode("1\n00:00:01,000 --> 00:00:03,000\nTi\u{00EA}\u{0301}ng Vi\u{00EA}\u{0323}t\n");
    let res_ansi = open_subtitle_bytes(
        &cp1258,
        "srt",
        &OpenOptions {
            encoding: Some("local".to_owned()),
            ..OpenOptions::default()
        },
    )
    .expect("Local case-insensitive + legacy windows-1258 bytes must open cleanly");
    assert_eq!(res_ansi.script.events().count(), 1);
}

#[test]
fn g03_write_subtitle_bytes_rejects_unmappable_and_supports_utf32_viscii_roundtrip() {
    let mut vi_script = ScriptFile::new_default();
    vi_script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(200),
            "Tiếng Việt 日本語",
        ));

    let err = write_subtitle_bytes(
        &vi_script,
        SubtitleFormat::Srt,
        &WriteOptions {
            encoding: "windows-1252".to_owned(),
            ..WriteOptions::default()
        },
    )
    .expect_err("unmappable characters must not silently become HTML entities");
    assert!(matches!(
        err,
        SubtitleFormatError::UnmappableCharacters { .. }
    ));

    // UTF-32LE and UTF-32BE roundtrip symmetrically with detected_encoding label.
    for enc_label in ["UTF-32LE", "UTF-32BE", "UTF-32"] {
        let bytes = write_subtitle_bytes(
            &vi_script,
            SubtitleFormat::Srt,
            &WriteOptions {
                encoding: enc_label.to_owned(),
                ..WriteOptions::default()
            },
        )
        .expect("write UTF-32");
        let opened = open_subtitle_bytes(
            &bytes,
            "srt",
            &OpenOptions {
                encoding: Some(enc_label.to_owned()),
                ..OpenOptions::default()
            },
        )
        .expect("open UTF-32");
        assert_eq!(
            opened.script.events().next().expect("ev").text(),
            "Tiếng Việt 日本語"
        );
    }

    // VISCII roundtrip with Vietnamese characters (no Japanese).
    let mut viscii_script = ScriptFile::new_default();
    viscii_script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(200),
            "Tiếng Việt",
        ));
    let viscii_bytes = write_subtitle_bytes(
        &viscii_script,
        SubtitleFormat::Srt,
        &WriteOptions {
            encoding: "VISCII".to_owned(),
            ..WriteOptions::default()
        },
    )
    .expect("write VISCII");
    let opened_viscii = open_subtitle_bytes(
        &viscii_bytes,
        "srt",
        &OpenOptions {
            encoding: Some("VISCII".to_owned()),
            ..OpenOptions::default()
        },
    )
    .expect("open VISCII");
    assert_eq!(
        opened_viscii.script.events().next().expect("ev").text(),
        "Tiếng Việt"
    );
}

#[test]
fn g03_windows1258_ass_vietnamese_roundtrip_and_unmappable_error() {
    let mut mixed_script = ScriptFile::new_default();
    mixed_script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(200),
            "Tiếng Việt 日本語",
        ));

    let mut win1258_script = ScriptFile::new_default();
    win1258_script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(200),
            "Tiếng Việt ệ ồ ừ ã ì ỹ",
        ));
    let w1258_ass = write_subtitle_bytes(
        &win1258_script,
        SubtitleFormat::Ass,
        &WriteOptions {
            encoding: "windows-1258".to_owned(),
            ..WriteOptions::default()
        },
    )
    .expect("write ASS windows-1258");
    let opened_w1258 = open_subtitle_bytes(
        &w1258_ass,
        "ass",
        &OpenOptions {
            encoding: Some("windows-1258".to_owned()),
            ..OpenOptions::default()
        },
    )
    .expect("open ASS windows-1258");
    assert_eq!(
        opened_w1258.script.events().next().expect("ev").text(),
        "Tiếng Việt ệ ồ ừ ã ì ỹ"
    );
    let err_w1258 = write_subtitle_bytes(
        &mixed_script,
        SubtitleFormat::Ass,
        &WriteOptions {
            encoding: "windows-1258".to_owned(),
            ..WriteOptions::default()
        },
    );
    assert!(matches!(
        err_w1258,
        Err(SubtitleFormatError::UnmappableCharacters { .. })
    ));
}

#[test]
fn g04_ssa_uuencoded_brackets_and_outline_vs_tertiary_color() {
    let raw = "[Script Info]\nScriptType: v4.00\n\n\
               [V4 Styles]\n\
               Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, TertiaryColour, BackColour\n\
               Style: Both,Arial,20,16777215,255,65280,16711680,0\n\n\
               [V4 Styles]\n\
               Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, TertiaryColour\n\
               Style: OnlyTert,Arial,20,16777215,255,65280\n\n\
               [Fonts]\n\
               fontname: test.ttf\n\
               [ABC]\n\
               MDEyMw==\n\n\
               [Events]\n\
               Format: Marked, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
               Dialogue: Marked=0,0:00:01.00,0:00:02.00,Both,,0,0,0,,Hi\n";
    let opened =
        open_subtitle_text(raw, SubtitleFormat::Ssa, &OpenOptions::default()).expect("ssa");
    let styles: Vec<_> = opened.script.styles().collect();
    assert_eq!(styles[0].name(), "Both");
    assert_eq!(styles[0].outline_colour(), "&H0000FF00");
    assert_eq!(styles[1].name(), "OnlyTert");
    assert_eq!(styles[1].outline_colour(), "&H0000FF00");
    let fonts_sec = opened
        .script
        .sections
        .iter()
        .find_map(|s| match s {
            ass_core::Section::Fonts(r) => Some(r),
            _ => None,
        })
        .expect("fonts");
    assert!(fonts_sec.lines.iter().any(|l| l == "[ABC]"));
    assert!(fonts_sec.lines.iter().any(|l| l == "MDEyMw=="));
}

#[test]
fn g15_microdvd_numeric_first_cue_is_not_swallowed_as_fps_header() {
    let sub = "{100}{200}2001\n{250}{350}Next\n";
    assert!(!microdvd::has_fps_header(sub));
    assert!(matches!(
        open_subtitle_text(sub, SubtitleFormat::MicroDvd, &OpenOptions::default()),
        Err(SubtitleFormatError::MicroDvdFpsRequired)
    ));
    let opened = open_subtitle_text(
        sub,
        SubtitleFormat::MicroDvd,
        &OpenOptions {
            microdvd_fps: Some(25.0),
            ..OpenOptions::default()
        },
    )
    .expect("open with fps override");
    let texts: Vec<&str> = opened.script.events().map(AssEvent::text).collect();
    assert_eq!(texts, vec!["2001", "Next"]);
}

#[test]
fn g16_srt_merges_font_attrs_and_respects_b400_weight() {
    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(200),
            r"{\fnArial\c&H0000FF&\fs24}Red {\b400}Normal {\b700}Bold",
        ));
    let srt = write_subtitle_text(&script, SubtitleFormat::Srt, &WriteOptions::default())
        .expect("write srt");
    assert!(
        srt.contains("<font color=\"#FF0000\" face=\"Arial\" size=\"24\">Red "),
        "merged <font> attrs missing: {srt}"
    );
    assert!(
        !srt.contains("<b>Normal"),
        "\\b400 must not emit <b>: {srt}"
    );
    assert!(srt.contains("<b>Bold</b>"), "\\b700 must emit <b>: {srt}");

    let srt_vtt_literal =
        "1\n00:00:01,000 --> 00:00:02,000\n<c>tag</c> <v Name>hi</v> <ruby>A<rt>b</rt></ruby>\n";
    let opened_srt = open_subtitle_text(
        srt_vtt_literal,
        SubtitleFormat::Srt,
        &OpenOptions::default(),
    )
    .expect("open srt");
    assert_eq!(
        opened_srt.script.events().next().expect("ev").text(),
        "<c>tag</c> <v Name>hi</v> <ruby>A<rt>b</rt></ruby>"
    );
}

#[test]
fn ebu_stl_accented_text_never_emits_control_codes() {
    let mut script = ScriptFile::new_default();
    let sample = "Café crème Ñandú\\N¡Hola! £10 $20 ¤30 — ©";
    let ev_sec = script.ensure_events_section_mut();
    ev_sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(100),
        AssTime::from_cs(340),
        sample,
    ));
    // Also test NFD decomposed accents and >112 byte chunk splitting with diacritic near boundary
    let nfd_prefix = "e".repeat(111);
    let nfd_line = format!("{nfd_prefix}Cafe\u{0301} cre\u{0300}me N\u{0303}andu\u{0301}");
    ev_sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(400),
        AssTime::from_cs(600),
        &nfd_line,
    ));

    let stl = ebu_stl::write_ebu_stl(&script, &ebu_stl::EbuStlOptions::default())
        .expect("ISO-6937 write");
    assert_eq!(&stl[0..3], b"850");
    assert_eq!(&stl[3..11], b"STL25.01");
    assert_eq!(&stl[12..14], b"00");

    // First TTI block must contain zero 0x80..=0x9F control bytes before padding, except 0x8A (\N).
    let tti0 = &stl[1024 + 16..1024 + 128];
    let used0 = tti0.iter().position(|&b| b == 0x8F).unwrap_or(tti0.len());
    let payload0 = &tti0[..used0];
    assert_eq!(
        payload0.split(|&b| b == 0x8A).count() - 1,
        1,
        "expected single 0x8A newline"
    );
    assert!(
        !payload0
            .iter()
            .any(|&b| (0x80..=0x9F).contains(&b) && b != 0x8A),
        "unexpected C1 control byte in ISO-6937 payload: {payload0:02X?}"
    );
    assert!(payload0.contains(&b'$'), "expected '$' = 0x24");
    assert!(payload0.contains(&0xA4), "expected '¤' = 0xA4");

    // Round-trip decode via both `open_ebu_stl` and `open_subtitle_bytes`
    let (decoded_script, _) = ebu_stl::open_ebu_stl(&stl).expect("open_ebu_stl");
    let decoded_evs: Vec<_> = decoded_script.events().collect();
    assert_eq!(decoded_evs.len(), 2);
    assert_eq!(decoded_evs[0].start(), AssTime::from_cs(100));
    assert_eq!(decoded_evs[0].end(), AssTime::from_cs(340));
    // Writer maps '—' (U+2014) to ISO-6937 horizontal bar '―' (0xD0)
    assert_eq!(
        decoded_evs[0].text(),
        "Café crème Ñandú\\N¡Hola! £10 $20 ¤30 ― ©"
    );
    assert_eq!(
        decoded_evs[1].text(),
        format!("{nfd_prefix}Café crème Ñandú"),
        "NFD input and 112-byte chunk split must round-trip cleanly"
    );

    let via_bytes =
        open_subtitle_bytes(&stl, "stl", &OpenOptions::default()).expect("open_subtitle_bytes");
    assert_eq!(via_bytes.detected_encoding, "ISO-6937");
    assert_eq!(
        via_bytes.script.events().next().expect("ev0").text(),
        "Café crème Ñandú\\N¡Hola! £10 $20 ¤30 ― ©"
    );
}

#[test]
fn ebu_stl_unmappable_returns_error_unless_lossy() {
    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(200),
            "Tiếng Việt 日本語",
        ));

    let err = ebu_stl::write_ebu_stl(&script, &ebu_stl::EbuStlOptions::default())
        .expect_err("strict STL export must reject unmappable chars");
    assert!(
        matches!(
            err,
            SubtitleFormatError::UnmappableCharacters { ref encoding } if encoding == "ISO-6937"
        ),
        "unexpected error: {err:?}"
    );

    let err2 = write_subtitle_bytes(&script, SubtitleFormat::EbuStl, &WriteOptions::default())
        .expect_err("write_subtitle_bytes must propagate UnmappableCharacters");
    assert!(matches!(
        err2,
        SubtitleFormatError::UnmappableCharacters { .. }
    ));

    let lossy =
        write_subtitle_bytes_lossy(&script, SubtitleFormat::EbuStl, &WriteOptions::default())
            .expect("lossy STL write succeeds");
    let (opened, _) = ebu_stl::open_ebu_stl(&lossy).expect("decode lossy STL");
    assert_eq!(opened.events().next().expect("ev").text(), "Ti?ng Vi?t ???");
}

#[test]
fn ebu_stl_export_respects_30fps() {
    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(150),
            AssTime::from_cs(350),
            "30fps line",
        ));

    let opts_30 = WriteOptions {
        microdvd_fps: 29.97,
        ..WriteOptions::default()
    };
    let stl_30 = write_subtitle_bytes(&script, SubtitleFormat::EbuStl, &opts_30)
        .expect("write 30fps EBU STL");
    assert_eq!(&stl_30[3..11], b"STL30.01");
    // 1.50s @ 30fps = [0, 0, 1, 15], 3.50s @ 30fps = [0, 0, 3, 15]
    assert_eq!(&stl_30[1024 + 5..1024 + 9], &[0, 0, 1, 15]);
    assert_eq!(&stl_30[1024 + 9..1024 + 13], &[0, 0, 3, 15]);

    let opts_24 = WriteOptions {
        microdvd_fps: 24.0,
        ..WriteOptions::default()
    };
    let stl_25 = write_subtitle_bytes(&script, SubtitleFormat::EbuStl, &opts_24)
        .expect("write 24->25fps EBU STL");
    assert_eq!(&stl_25[3..11], b"STL25.01");
}

#[test]
fn non_ass_writers_sort_by_start() {
    let mut script = ScriptFile::new_default();
    script.line_ending = LineEnding::Lf;
    let sec = script.ensure_events_section_mut();
    sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(300),
        AssTime::from_cs(500),
        "Third",
    ));
    let mut cmt = AssEvent::dialogue(
        AssTime::from_cs(50),
        AssTime::from_cs(90),
        "Ignored comment",
    );
    cmt.set_kind(ass_core::EventKind::Comment);
    sec.push_event(cmt);
    sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(100),
        AssTime::from_cs(250),
        "First",
    ));
    sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(200),
        AssTime::from_cs(350),
        "Second",
    ));

    // SRT & VTT & MicroDVD sort stably by start and keep overlaps
    let srt = write_subtitle_text(&script, SubtitleFormat::Srt, &WriteOptions::default())
        .expect("write srt");
    let srt_pos1 = srt.find("First").expect("srt First");
    let srt_pos2 = srt.find("Second").expect("srt Second");
    let srt_pos3 = srt.find("Third").expect("srt Third");
    assert!(srt_pos1 < srt_pos2 && srt_pos2 < srt_pos3);
    assert!(!srt.contains("Ignored comment"));

    let vtt = write_subtitle_text(&script, SubtitleFormat::WebVtt, &WriteOptions::default())
        .expect("write vtt");
    let vtt_pos1 = vtt.find("First").expect("vtt First");
    let vtt_pos2 = vtt.find("Second").expect("vtt Second");
    let vtt_pos3 = vtt.find("Third").expect("vtt Third");
    assert!(vtt_pos1 < vtt_pos2 && vtt_pos2 < vtt_pos3);
    assert!(!vtt.contains("Ignored comment"));

    let sub_opts = WriteOptions {
        microdvd_fps: 25.0,
        ..WriteOptions::default()
    };
    let sub = write_subtitle_text(&script, SubtitleFormat::MicroDvd, &sub_opts).expect("write sub");
    let sub_pos1 = sub.find("First").expect("sub First");
    let sub_pos2 = sub.find("Second").expect("sub Second");
    let sub_pos3 = sub.find("Third").expect("sub Third");
    assert!(sub_pos1 < sub_pos2 && sub_pos2 < sub_pos3);
    assert!(!sub.contains("Ignored comment"));

    // EBU STL sorts and splits overlaps without jumping backwards in TCI.
    let stl =
        ebu_stl::write_ebu_stl(&script, &ebu_stl::EbuStlOptions::default()).expect("write ebu stl");
    let block_count = (stl.len() - 1024) / 128;
    assert!(block_count >= 3);
    let mut prev_tci = [0u8; 4];
    for b in 0..block_count {
        let tci = &stl[1024 + b * 128 + 5..1024 + b * 128 + 9];
        assert!(
            tci >= prev_tci.as_slice(),
            "EBU STL TCI jumped backwards at block {b}: {tci:?} < {prev_tci:?}"
        );
        prev_tci.copy_from_slice(tci);
    }
}

#[test]
fn ttxt_overlapping_lines_produce_monotonic_sample_times() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    // Deliberately push late line before early overlapping line + comment.
    sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(200),
        AssTime::from_cs(400),
        "Line B",
    ));
    let mut cmt = AssEvent::dialogue(AssTime::from_cs(50), AssTime::from_cs(150), "Comment");
    cmt.set_kind(ass_core::EventKind::Comment);
    sec.push_event(cmt);
    sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(100),
        AssTime::from_cs(300),
        "Line A",
    ));

    let xml = write_subtitle_text(&script, SubtitleFormat::Ttxt, &WriteOptions::default())
        .expect("write ttxt");
    assert!(!xml.contains("Comment"));

    let times: Vec<&str> = xml
        .lines()
        .filter_map(|line| {
            let start = line.find("sampleTime=\"")? + "sampleTime=\"".len();
            let rest = &line[start..];
            let end = rest.find('"')?;
            Some(&rest[..end])
        })
        .collect();
    assert_eq!(
        times,
        vec![
            "00:00:01.000",
            "00:00:02.000",
            "00:00:03.000",
            "00:00:04.000",
        ]
    );
    assert!(xml.contains(">Line A</TextSample>"));
    assert!(xml.contains(">Line A\nLine B</TextSample>"));
    assert!(xml.contains(">Line B</TextSample>"));
}

#[test]
fn encore_export_uses_requested_fps_and_drop_frame() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(150),
        AssTime::from_cs(200),
        "Half second",
    ));
    // 60.10s crosses the 1-minute SMPTE drop boundary (frames 00, 01 dropped at 00;01;00;xx).
    sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(6010),
        AssTime::from_cs(6050),
        "Minute mark",
    ));

    let opts_2997 = WriteOptions {
        microdvd_fps: 29.97,
        ..WriteOptions::default()
    };
    let encore_df = write_subtitle_text(&script, SubtitleFormat::Encore, &opts_2997)
        .expect("write encore 29.97");
    // 1.50s @ 30000/1001 = 45 frames -> 00;00;01;15, 2.00s = 60 frames -> 00;00;02;00.
    assert!(
        encore_df.contains("1 00;00;01;15 00;00;02;00 Half second\r\n"),
        "expected 29.97 drop-frame ';' separator & 30 nominal frames: {encore_df}"
    );
    // Verify dropped frames 00/01 skipped after minute 1: 60.10s * 30000/1001 = 1801 real frames -> +2 dropped = 00;01;00;03.
    assert!(
        encore_df.contains("00;01;00;03"),
        "expected drop-frame skip past 1:00 mark: {encore_df}"
    );

    let opts_23976 = WriteOptions {
        microdvd_fps: 23.976,
        ..WriteOptions::default()
    };
    let encore_23976 = write_subtitle_text(&script, SubtitleFormat::Encore, &opts_23976)
        .expect("write encore 23.976");
    // 1.50s @ 24000/1001 = 36 frames -> 00:00:01:12 (non-drop ':').
    assert!(
        encore_23976.contains("1 00:00:01:12 00:00:02:00 Half second\r\n"),
        "expected 23.976 -> 24 non-drop ':': {encore_23976}"
    );
}

#[test]
fn transtation_export_halign_italic_and_gap_frame() {
    let mut script = ass_core::parse_ass(
        "[Script Info]\nScriptType: v4.00+\n\n[V4+ Styles]\n\
         Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\
         Style: ItStyle,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,-1,0,0,100,100,0,0,1,2,2,6,10,10,10,1\n\n\
         [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{\\an1}Left bottom\n\
         Dialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,{\\an5}Middle center\n\
         Dialogue: 0,0:00:03.00,0:00:04.00,ItStyle,,0,0,0,,Style italic right middle\n\
         Dialogue: 0,0:00:05.00,0:00:06.00,Default,,0,0,0,,{\\i1\\an9}Top right italic\n",
    )
    .value;
    script.line_ending = LineEnding::CrLf;

    let opts = WriteOptions {
        microdvd_fps: 29.97,
        ..WriteOptions::default()
    };
    let ts = write_subtitle_text(&script, SubtitleFormat::TranStation, &opts)
        .expect("write transtation");

    // 1. \an1 -> 0LN, and End == next.Start subtracts 1 frame -> 00:00:01:29 instead of 00:00:02:00!
    assert!(
        ts.contains("SUB[0LN 00:00:01:00>00:00:01:29]\r\nLeft bottom\r\n"),
        "expected 0LN + 1-frame gap subtraction at 30fps: {ts}"
    );
    // 2. \an5 -> 4 N (valign 4, center ' '), and End == next.Start -> 00:00:02:29!
    assert!(
        ts.contains("SUB[4 N 00:00:02:00>00:00:02:29]\r\nMiddle center\r\n"),
        "expected 4 N + gap subtraction: {ts}"
    );
    // 3. ItStyle (align 6, italic -1) -> 4RI, next starts at 05:00 so no subtraction -> 00:00:04:00.
    assert!(
        ts.contains("SUB[4RI 00:00:03:00>00:00:04:00]\r\nStyle italic right middle\r\n"),
        "expected 4RI from style align 6 + italic: {ts}"
    );
    // 4. \i1\an9 -> 9RI
    assert!(
        ts.contains("SUB[9RI 00:00:05:00>00:00:06:00]\r\nTop right italic\r\n"),
        "expected 9RI from inline tags: {ts}"
    );
}

#[test]
fn encore_transtation_recombine_overlaps() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(200),
        AssTime::from_cs(400),
        "Line B",
    ));
    let mut cmt = AssEvent::dialogue(AssTime::from_cs(50), AssTime::from_cs(150), "Comment");
    cmt.set_kind(ass_core::EventKind::Comment);
    sec.push_event(cmt);
    sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(100),
        AssTime::from_cs(300),
        "Line A",
    ));

    let enc = encore::write_encore(&script);
    assert!(!enc.contains("Comment"));
    assert_eq!(
        enc,
        "\u{FEFF}1 00:00:01:00 00:00:02:00 Line A\r\n\
         2 00:00:02:00 00:00:03:00 Line A\r\nLine B\r\n\
         3 00:00:03:00 00:00:04:00 Line B\r\n"
    );

    let ts = transtation::write_transtation(&script);
    assert!(!ts.contains("Comment"));
    assert_eq!(
        ts,
        "\u{FEFF}SUB[0 N 00:00:01:00>00:00:01:24]\r\nLine A\r\n\r\n\
         SUB[0 N 00:00:02:00>00:00:02:24]\r\nLine A\r\nLine B\r\n\r\n\
         SUB[0 N 00:00:03:00>00:00:04:00]\r\nLine B\r\nSUB[\r\n"
    );
}

#[test]
fn all_six_stripped_formats_handle_drawings_unclosed_braces_and_ass_escapes() {
    let mut script = ScriptFile::new_default();
    script.line_ending = LineEnding::Lf;
    script.ensure_events_section_mut().set_entries(vec![
        ass_core::EventEntry::Event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(200),
            r"{=1}{\p1}m 0 0 l 50 50{\p0}Alpha\hBeta\NGamma",
        )),
        ass_core::EventEntry::Event(AssEvent::dialogue(
            AssTime::from_cs(300),
            AssTime::from_cs(400),
            "Keep {unclosed text",
        )),
    ]);

    let txt_out = txt::write_txt(&script);
    assert!(!txt_out.contains("m 0 0"), "txt leaked drawing: {txt_out}");
    assert!(txt_out.contains("Alpha Beta\nGamma"), "{txt_out}");
    assert!(txt_out.contains("Keep {unclosed text"), "{txt_out}");

    let enc_out = encore::write_encore(&script);
    assert!(
        !enc_out.contains("m 0 0"),
        "encore leaked drawing: {enc_out}"
    );
    assert!(enc_out.contains("Alpha Beta\r\nGamma"), "{enc_out}");
    assert!(enc_out.contains("Keep {unclosed text"), "{enc_out}");

    let ts_out = transtation::write_transtation(&script);
    assert!(
        !ts_out.contains("m 0 0"),
        "transtation leaked drawing: {ts_out}"
    );
    assert!(ts_out.contains("Alpha Beta\r\nGamma"), "{ts_out}");
    assert!(ts_out.contains("Keep {unclosed text"), "{ts_out}");

    let sub_out = microdvd::write_microdvd(&script, 25.0).expect("write microdvd");
    assert!(
        !sub_out.contains("m 0 0"),
        "microdvd leaked drawing: {sub_out}"
    );
    assert!(sub_out.contains("Alpha Beta|Gamma"), "{sub_out}");
    assert!(sub_out.contains("Keep {unclosed text"), "{sub_out}");

    let gpac_out = subtitle_formats::ttxt::write_ttxt(&script);
    assert!(
        !gpac_out.contains("m 0 0"),
        "ttxt leaked drawing: {gpac_out}"
    );
    assert!(gpac_out.contains("Alpha Beta\nGamma"), "{gpac_out}");
    assert!(gpac_out.contains("Keep {unclosed text"), "{gpac_out}");

    let stl_bytes =
        ebu_stl::write_ebu_stl(&script, &ebu_stl::EbuStlOptions::default()).expect("write stl");
    let (stl_rt, _) = ebu_stl::open_ebu_stl(&stl_bytes).expect("open stl");
    let stl_texts: Vec<_> = stl_rt.events().map(AssEvent::text).collect();
    assert_eq!(stl_texts, vec![r"Alpha Beta\NGamma", "Keep {unclosed text"]);
}

#[test]
fn ebu_stl_diacritic_newline_clamp_zero_warning_and_block_limit_guard() {
    // 1. decode_iso6937 handles EBU_NEWLINE (0x8A) right after an ISO-6937 diacritic prefix (0xC2).
    assert_eq!(ebu_stl::decode_iso6937(b"A\xC2\x8AB"), r"A\NB");

    // 2. Inverted TCO < TCI clamps end >= start with warning, and 0 events emits warning.
    let mut empty_stl = vec![b' '; 1024];
    empty_stl[3..11].copy_from_slice(b"STL25.01");
    let (empty_s, empty_w) = ebu_stl::open_ebu_stl(&empty_stl).expect("empty stl");
    assert_eq!(empty_s.events().count(), 0);
    assert!(
        empty_w.iter().any(|w| w.contains("0 subtitle")),
        "{empty_w:?}"
    );

    let mut inv_stl = empty_stl.clone();
    let mut tti = [0u8; 128];
    tti[16..].fill(0x8F);
    tti[1..=2].copy_from_slice(&1u16.to_le_bytes());
    tti[3] = 0xFF;
    tti[5..9].copy_from_slice(&[0, 0, 10, 0]);
    tti[9..13].copy_from_slice(&[0, 0, 5, 0]);
    tti[16..18].copy_from_slice(b"Hi");
    inv_stl.extend_from_slice(&tti);
    let (inv_s, inv_w) = ebu_stl::open_ebu_stl(&inv_stl).expect("inverted tti");
    let ev = inv_s.events().next().expect("ev");
    assert_eq!(ev.start(), AssTime::from_cs(1000));
    assert_eq!(ev.end(), AssTime::from_cs(1000));
    assert_ne!(inv_w.len(), 0);

    // 3. A single cue exceeding 254 continuation blocks (> 255 * 112 = 28560 bytes) returns a clean error instead of 0xFE EBN.
    let mut huge = ScriptFile::new_default();
    huge.ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(500),
            "A".repeat(29_000),
        ));
    let err = ebu_stl::write_ebu_stl(&huge, &ebu_stl::EbuStlOptions::default()).unwrap_err();
    assert!(matches!(err, SubtitleFormatError::ParseError(_)), "{err:?}");
}

#[test]
fn ass_12_ebu_stl_returns_error_instead_of_saturating_counters() {
    // 1. > 65_535 cues exceeds 16-bit EBU STL TTI SN (and must error instead of clamping SN to u16::MAX).
    let mut many_subs = ScriptFile::new_default();
    let sec_subs = many_subs.ensure_events_section_mut();
    sec_subs.reserve_entries(65_536);
    for i in 0..65_536u32 {
        sec_subs.push_event(AssEvent::dialogue(
            AssTime::from_cs(i * 10),
            AssTime::from_cs(i * 10 + 5),
            "A",
        ));
    }
    let Err(err_subs) = ebu_stl::write_ebu_stl(&many_subs, &ebu_stl::EbuStlOptions::default())
    else {
        panic!("EBU STL must reject > 65535 cues instead of saturating SN");
    };
    assert!(
        !err_subs.to_string().is_empty(),
        "expected descriptive error for > 65535 cues: {err_subs:?}"
    );

    // 2. <= 65_535 cues whose total TTI block count exceeds 5-digit GSI TNB (99_999) must error
    //    instead of clamping TNB to "99999".
    let mut many_blocks = ScriptFile::new_default();
    let sec_blocks = many_blocks.ensure_events_section_mut();
    let payload_251_blocks = "A".repeat(28_100);
    sec_blocks.reserve_entries(400);
    for i in 0..400u32 {
        sec_blocks.push_event(AssEvent::dialogue(
            AssTime::from_cs(i * 100),
            AssTime::from_cs(i * 100 + 50),
            payload_251_blocks.clone(),
        ));
    }
    let Err(err_tti) = ebu_stl::write_ebu_stl(&many_blocks, &ebu_stl::EbuStlOptions::default())
    else {
        panic!("EBU STL must reject > 99999 TTI blocks instead of clamping GSI TNB");
    };
    assert!(
        !err_tti.to_string().is_empty(),
        "expected descriptive error for > 99999 TTI blocks: {err_tti:?}"
    );
}
