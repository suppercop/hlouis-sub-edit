//! W23 F1 regression suite covering binary rejection (`FILE-NEW-02` / `ASS-10`),
//! UTF-8 `bom_override = Some(false)` & TTXT/VTT BOM handling (`ASS-03`),
//! and `WebVTT` cue ID / setting / `NOTE` / `STYLE` / `REGION` round-trips (`CORE-16`).

use ass_core::{AssEvent, AssTime, ScriptFile};
use subtitle_formats::txt::{self, TxtImportOptions};
use subtitle_formats::vtt;
use subtitle_formats::{
    OpenOptions, SubtitleFormat, WriteOptions, open_subtitle_bytes, write_subtitle_bytes,
    write_subtitle_bytes_with_bom,
};

fn encode_utf16(text: &str, le: bool, with_bom: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() * 2 + 2);
    if with_bom {
        out.extend_from_slice(if le { &[0xFF, 0xFE] } else { &[0xFE, 0xFF] });
    }
    for unit in text.encode_utf16() {
        let bytes = if le {
            unit.to_le_bytes()
        } else {
            unit.to_be_bytes()
        };
        out.extend_from_slice(&bytes);
    }
    out
}

fn encode_utf32(text: &str, le: bool, with_bom: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() * 4 + 4);
    if with_bom {
        out.extend_from_slice(if le {
            &[0xFF, 0xFE, 0x00, 0x00]
        } else {
            &[0x00, 0x00, 0xFE, 0xFF]
        });
    }
    for ch in text.chars() {
        let code = u32::from(ch);
        let bytes = if le {
            code.to_le_bytes()
        } else {
            code.to_be_bytes()
        };
        out.extend_from_slice(&bytes);
    }
    out
}

fn binary_pe_header() -> Vec<u8> {
    let mut pe = vec![0u8; 80];
    pe[0] = b'M';
    pe[1] = b'Z';
    pe[2] = 0x90;
    pe[60..64].copy_from_slice(&64u32.to_le_bytes());
    pe[64..68].copy_from_slice(b"PE\x00\x00");
    pe[68] = 0x64;
    pe[69] = 0x86;
    pe
}

fn make_bom_flagged_script() -> ScriptFile {
    let mut script = ScriptFile::new_default();
    script.has_bom = true;
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(250),
            "BOM override check",
        ));
    script
}

#[test]
fn file_new_02_rejects_binary_payloads_disguised_as_text_formats() {
    let pe = binary_pe_header();
    let random_nul: Vec<u8> = [
        0x83, 0x00, 0x12, 0x99, 0x07, 0xFF, 0x41, 0x00, 0x7F, 0x81, 0x1B, 0xFE, 0x02, 0xAA, 0x55,
        0x00, 0x9D, 0x14, 0xC3, 0x8E, 0x01, 0xBB, 0x00, 0xDD,
    ]
    .repeat(3);
    let fake_utf16_bom = [0xFF, 0xFE, 0x01, 0x00, 0x02, 0x00, 0x7F, 0x00, 0x00, 0xD8];
    let binary_vtt = b"WEBVTT\n\n00:01.000 --> 00:02.000\n\x00\x01\x02\x89PNG\r\n\x1A\n";
    let pdf_bin = b"%PDF-1.7\n%\xE2\xE3\xCF\xD3\n1 0 obj\n<< /Length 4 >>\nstream\n\x00\x01\x02\x03\nendstream\n";

    let payloads: &[(&str, &[u8])] = &[
        (
            "png",
            b"\x89PNG\r\n\x1A\n\x00\x00\x00\rIHDR\x00\x00\x00\x10\x00\x00\x00\x10\x08\x02\x00\x00\x00",
        ),
        ("pe_mz", &pe),
        (
            "elf",
            b"\x7FELF\x02\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x02\x00\x3E\x00",
        ),
        (
            "zip",
            b"PK\x03\x04\x14\x00\x00\x00\x08\x00\x00\x00\x21\x00\xAB\xCD\xEF\x12",
        ),
        (
            "mkv",
            b"\x1A\x45\xDF\xA3\x9F\x42\x86\x81\x01\x42\xF7\x81\x01\x42\xF2\x81\x04",
        ),
        ("mp4", b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom"),
        (
            "jpeg",
            b"\xFF\xD8\xFF\xE0\x00\x10JFIF\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00\xFF\xD9",
        ),
        ("pdf", pdf_bin),
        ("random_nul", &random_nul),
        ("fake_utf16_bom", &fake_utf16_bom),
    ];

    let opts = OpenOptions::default();
    for (name, bytes) in payloads {
        for ext in ["txt", "ass", "ttxt"] {
            let res = open_subtitle_bytes(bytes, ext, &opts);
            assert!(
                res.is_err(),
                "{name} disguised as .{ext} must be rejected instead of loading binary as dialogue"
            );
        }
    }

    assert!(
        open_subtitle_bytes(binary_vtt, "vtt", &opts).is_err(),
        "VTT wrapper containing NUL/control binary payload must be rejected"
    );
    assert!(
        txt::open_txt_with_options(
            "Line 1\n\0\x01\x02binary payload",
            &TxtImportOptions::default(),
        )
        .is_err(),
        "direct txt::open_txt_with_options must reject NUL/control characters"
    );
}

#[test]
fn ass_10_valid_bomful_and_bomless_utf16_utf32_and_legacy_encodings_open_cleanly() {
    let vtt_src = "WEBVTT\n\n00:00:01.000 --> 00:00:02.500\nHello Unicode \u{4E16}\u{754C}\n\n00:00:03.000 --> 00:00:04.500\nSecond cue line\n\n";
    let plain_src = "First subtitle dialogue line\nSecond subtitle dialogue line\n";
    let ass_src = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Valid ASS line\n";
    let ttxt_src = "<?xml version=\"1.0\" encoding=\"UTF-8\" ?>\n<TextStream version=\"1.1\">\n<TextSample sampleTime=\"00:00:01.000\">Valid TTXT line</TextSample>\n</TextStream>\n";

    let opts = OpenOptions::default();
    let wide_variants = [
        ("utf16le_bom", true, false, true),
        ("utf16be_bom", false, false, true),
        ("utf16le_bomless", true, false, false),
        ("utf16be_bomless", false, false, false),
        ("utf32le_bom", true, true, true),
        ("utf32be_bom", false, true, true),
        ("utf32le_bomless", true, true, false),
        ("utf32be_bomless", false, true, false),
    ];

    for (label, le, is_utf32, with_bom) in wide_variants {
        let vtt_bytes = if is_utf32 {
            encode_utf32(vtt_src, le, with_bom)
        } else {
            encode_utf16(vtt_src, le, with_bom)
        };
        let opened_vtt = open_subtitle_bytes(&vtt_bytes, "vtt", &opts)
            .unwrap_or_else(|e| panic!("{label} VTT failed: {e}"));
        let events: Vec<&AssEvent> = opened_vtt.script.events().collect();
        assert_eq!(events.len(), 2, "{label} VTT cue count");
        assert_eq!(events[0].text(), "Hello Unicode \u{4E16}\u{754C}");
        assert_eq!(events[1].text(), "Second cue line");
        assert_eq!(opened_vtt.script.has_bom, with_bom, "{label} VTT has_bom");

        let (direct_vtt, direct_warns) = vtt::parse_vtt_bytes(&vtt_bytes);
        assert!(
            direct_warns.is_empty(),
            "{label} parse_vtt_bytes warnings: {direct_warns:?}"
        );
        assert_eq!(direct_vtt.events().count(), 2, "{label} direct VTT count");

        let plain_bytes = if is_utf32 {
            encode_utf32(plain_src, le, with_bom)
        } else {
            encode_utf16(plain_src, le, with_bom)
        };
        let opened_plain = open_subtitle_bytes(&plain_bytes, "txt", &opts)
            .unwrap_or_else(|e| panic!("{label} TXT failed: {e}"));
        assert_eq!(opened_plain.script.events().count(), 2, "{label} TXT count");

        let ass_bytes = if is_utf32 {
            encode_utf32(ass_src, le, with_bom)
        } else {
            encode_utf16(ass_src, le, with_bom)
        };
        let opened_ass = open_subtitle_bytes(&ass_bytes, "ass", &opts)
            .unwrap_or_else(|e| panic!("{label} ASS failed: {e}"));
        assert_eq!(opened_ass.script.events().count(), 1, "{label} ASS count");

        let ttxt_bytes = if is_utf32 {
            encode_utf32(ttxt_src, le, with_bom)
        } else {
            encode_utf16(ttxt_src, le, with_bom)
        };
        let opened_ttxt = open_subtitle_bytes(&ttxt_bytes, "ttxt", &opts)
            .unwrap_or_else(|e| panic!("{label} TTXT failed: {e}"));
        assert_eq!(opened_ttxt.script.events().count(), 1, "{label} TTXT count");
    }

    // Legacy VISCII (uses raw C0 bytes 0x02/0x05/0x06/0x14/0x19/0x1E) and ISO-2022-JP (0x1B)
    // must continue decoding cleanly after binary validation is enabled.
    let viscii_bytes = [b'H', 0x1E, b' ', b'V', b'i', 0xEC, b't', b'\n'];
    let viscii_opts = OpenOptions {
        encoding: Some("VISCII".to_owned()),
        ..OpenOptions::default()
    };
    let viscii_res =
        open_subtitle_bytes(&viscii_bytes, "txt", &viscii_opts).expect("VISCII txt must open");
    assert_eq!(viscii_res.script.events().count(), 1);

    let iso2022_bytes = b"\x1B$B$3$s$K$A$O\x1B(B\n";
    let iso_opts = OpenOptions {
        encoding: Some("ISO-2022-JP".to_owned()),
        ..OpenOptions::default()
    };
    let iso_res =
        open_subtitle_bytes(iso2022_bytes, "txt", &iso_opts).expect("ISO-2022-JP txt must open");
    assert_eq!(iso_res.script.events().count(), 1);
}

#[test]
fn ass_03_bom_override_false_strips_leading_bom_for_utf8_and_ttxt_vtt_bom() {
    let script = make_bom_flagged_script();
    let utf8_opts = WriteOptions {
        encoding: "UTF-8".to_owned(),
        ..WriteOptions::default()
    };

    for format in [
        SubtitleFormat::Ass,
        SubtitleFormat::Encore,
        SubtitleFormat::TranStation,
        SubtitleFormat::Srt,
        SubtitleFormat::WebVtt,
        SubtitleFormat::Ttxt,
        SubtitleFormat::PlainText,
    ] {
        let bytes = write_subtitle_bytes_with_bom(&script, format, &utf8_opts, false)
            .unwrap_or_else(|e| panic!("write {format:?} failed: {e}"));
        assert!(
            !bytes.starts_with(&[0xEF, 0xBB, 0xBF]),
            "{format:?} with bom_override = Some(false) must not emit UTF-8 BOM"
        );
    }

    // Without explicit override (`bom_override = None`), native script.has_bom on ASS is preserved.
    let ass_default = write_subtitle_bytes(&script, SubtitleFormat::Ass, &utf8_opts)
        .expect("ASS default BOM preservation");
    assert!(ass_default.starts_with(&[0xEF, 0xBB, 0xBF]));

    // TTXT BOM vs non-BOM round-trip.
    let ttxt_with_bom =
        write_subtitle_bytes_with_bom(&script, SubtitleFormat::Ttxt, &utf8_opts, true)
            .expect("TTXT with BOM");
    assert!(ttxt_with_bom.starts_with(b"\xEF\xBB\xBF<?xml"));
    let reopened_bom = open_subtitle_bytes(&ttxt_with_bom, "ttxt", &OpenOptions::default())
        .expect("reopen TTXT with BOM");
    assert!(reopened_bom.script.has_bom);
    assert_eq!(reopened_bom.script.events().count(), 1);

    let ttxt_without_bom =
        write_subtitle_bytes_with_bom(&script, SubtitleFormat::Ttxt, &utf8_opts, false)
            .expect("TTXT without BOM");
    assert!(ttxt_without_bom.starts_with(b"<?xml"));
    let reopened_no_bom = open_subtitle_bytes(&ttxt_without_bom, "ttxt", &OpenOptions::default())
        .expect("reopen TTXT without BOM");
    assert!(!reopened_no_bom.script.has_bom);
}

#[test]
fn core_16_vtt_preserves_header_note_style_region_cue_ids_and_settings_on_roundtrip() {
    let source = concat!(
        "WEBVTT - Chapter One\n",
        "Kind: captions\n",
        "Language: en\n",
        "\n",
        "REGION\n",
        "id:top width:50% lines:2 regionanchor:50%,0% viewportanchor:50%,10%\n",
        "\n",
        "STYLE\n",
        "::cue { color: yellow; }\n",
        "::cue(.loud) { font-weight: bold; }\n",
        "\n",
        "NOTE Header note explaining cues\n",
        "and mentioning 00:01.000 --> 00:02.000 inline.\n",
        "\n",
        "NOTE1\n",
        "00:00:01.000 --> 00:00:02.500 align:start position:10% line:85% size:50% region:top\n",
        "First cue line 1\n",
        "First cue line 2\n",
        "\n",
        "NOTE Mid-file comment block\n",
        "\n",
        "STYLE_OP\n",
        "00:00:03.000 --> 00:00:05.000 align:end position:90%\n",
        "<b>Styled</b> cue &amp; arrow --&gt; test\n",
        "\n",
        "NOTE Trailing comment\n",
    );

    let mut opened = open_subtitle_bytes(source.as_bytes(), "vtt", &OpenOptions::default())
        .expect("open tricky WebVTT");
    assert!(opened.warnings.is_empty(), "{:?}", opened.warnings);
    let evs: Vec<&AssEvent> = opened.script.events().collect();
    assert_eq!(evs.len(), 2);
    assert_eq!(evs[0].text(), r"First cue line 1\NFirst cue line 2");
    assert_eq!(evs[1].text(), r"{\b1}Styled{\b0} cue & arrow --> test");

    // Editing dialogue text keeps cue ID and settings attached to that cue via stable_id.
    if let Some(ev0) = opened
        .script
        .events_section_mut()
        .and_then(|s| s.get_event_mut(0))
    {
        ev0.set_text(r"Edited line 1\NEdited line 2");
    }

    let roundtrip = vtt::write_vtt(&opened.script);
    for expected in [
        "WEBVTT - Chapter One",
        "Kind: captions",
        "Language: en",
        "REGION\nid:top width:50% lines:2 regionanchor:50%,0% viewportanchor:50%,10%",
        "STYLE\n::cue { color: yellow; }\n::cue(.loud) { font-weight: bold; }",
        "NOTE Header note explaining cues\nand mentioning 00:01.000 --> 00:02.000 inline.",
        "NOTE1\n00:00:01.000 --> 00:00:02.500 align:start position:10% line:85% size:50% region:top\nEdited line 1\nEdited line 2",
        "NOTE Mid-file comment block",
        "STYLE_OP\n00:00:03.000 --> 00:00:05.000 align:end position:90%\n<b>Styled</b> cue &amp; arrow --&gt; test",
        "NOTE Trailing comment",
    ] {
        assert!(
            roundtrip.contains(expected),
            "roundtrip VTT missing expected segment:\n--- expected ---\n{expected}\n--- actual ---\n{roundtrip}"
        );
    }

    let (reparsed, warnings) = vtt::parse_vtt(&roundtrip);
    assert!(warnings.is_empty(), "{warnings:?}");
    let reparsed_evs: Vec<&AssEvent> = reparsed.events().collect();
    assert_eq!(reparsed_evs.len(), 2);
    assert_eq!(reparsed_evs[0].text(), r"Edited line 1\NEdited line 2");
    assert_eq!(
        reparsed_evs[1].text(),
        r"{\b1}Styled{\b0} cue & arrow --> test"
    );
}

#[test]
fn core_16_vtt_header_token_and_missing_blank_line_recovery() {
    let (_bad_hdr_script, bad_hdr_warnings) =
        vtt::parse_vtt("WEBVTTFOO\n\n00:01.000 --> 00:02.000\nHi\n");
    assert!(
        !bad_hdr_warnings.is_empty(),
        "WEBVTTFOO must not pass as a valid WEBVTT signature"
    );

    let (recovered_script, _) = vtt::parse_vtt("WEBVTT\n00:01.000 --> 00:02.000\nRecovered cue\n");
    let recovered: Vec<&AssEvent> = recovered_script.events().collect();
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].text(), "Recovered cue");
}

#[test]
fn file_new_02_rejects_sparse_stray_nul_mixed_ascii_without_bogus_utf16_decode() {
    let opts = OpenOptions::default();

    // 82-byte ASCII WebVTT + 1 odd-offset stray NUL + non-UTF-8 tail (`fake-vtt-mixed.vtt`).
    let mut fake_vtt_odd = Vec::from(&b"WEBVTT\n\n00:00:01.000 --> 00:00:02.000\n"[..]);
    fake_vtt_odd
        .extend_from_slice(b"Hello\x00world\n\nTrailing mixed text \x80\x81\x82\x83 tail!\n");
    assert_eq!(fake_vtt_odd.len(), 82);

    // 82-byte ASCII WebVTT + 1 even-offset stray NUL + non-UTF-8 tail.
    let mut fake_vtt_even = Vec::from(&b"WEBVTT\n\n00:00:01.000 --> 00:00:02.000\n"[..]);
    fake_vtt_even
        .extend_from_slice(b"Hell\x00oworld\n\nTrailing mixed text \x80\x81\x82\x83 tail!\n");
    assert_eq!(fake_vtt_even.len(), 82);

    let fake_ass = b"[Script Info]\nTitle: Bad\x00\x80\x81\n[Events]\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Hi\n";
    let fake_srt = b"1\n00:00:01,000 --> 00:00:02,000\nMixed \x00binary \x80\x81text\n";
    let fake_txt = b"Normal line 1\nLine with stray\x00 NUL and \x80\x81tail\n";

    for (label, ext, payload) in [
        ("fake-vtt-mixed-odd", "vtt", &fake_vtt_odd[..]),
        ("fake-vtt-mixed-even", "vtt", &fake_vtt_even[..]),
        ("fake-ass-mixed", "ass", &fake_ass[..]),
        ("fake-srt-mixed", "srt", &fake_srt[..]),
        ("fake-txt-mixed", "txt", &fake_txt[..]),
    ] {
        let res = open_subtitle_bytes(payload, ext, &opts);
        assert!(
            res.is_err(),
            "{label} (.{ext}) must be rejected instead of opening bogus UTF-16: {res:?}"
        );
    }

    // Real BOM-less UTF-16LE/BE CJK/Japanese/emoji subtitle files (including > 4096 bytes) must still open cleanly.
    let mut cjk_vtt =
        String::from("WEBVTT\n\n00:00:01.000 --> 00:00:02.500\n\u{3000}\u{4E00}日本語テスト ");
    cjk_vtt.push_str(&"A".repeat(2020));
    cjk_vtt.push_str("\u{1F642}\n\n");
    for le in [true, false] {
        let wide = encode_utf16(&cjk_vtt, le, false);
        let opened = open_subtitle_bytes(&wide, "vtt", &opts)
            .unwrap_or_else(|e| panic!("BOM-less UTF-16 (le={le}) VTT failed: {e}"));
        assert_eq!(
            opened.detected_encoding,
            if le { "UTF-16LE" } else { "UTF-16BE" }
        );
        assert!(!opened.script.has_bom);
        assert_eq!(opened.script.events().count(), 1);
    }
}
