//! W23 ASS-10/F09-01/ASS-03: generated input only, including byte-level checks.
use ass_core::{AssEvent, AssTime, ScriptFile};
use subtitle_formats::{
    OpenOptions, SubtitleFormat, WriteOptions, decode_subtitle_with_label, open_subtitle_bytes,
    write_subtitle_bytes, write_subtitle_bytes_with_bom,
};

fn fixture(text: &str) -> ScriptFile {
    let mut script = ScriptFile::new_default();
    script.has_bom = false;
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(300),
            text,
        ));
    script
}

#[test]
fn w23_encoding_bomless_wide_subtitles_reopen_with_auto_local_and_explicit_label() {
    let cue = "Vi\u{1ec7}t \u{65e5}\u{672c} \u{1f642}";
    let script = fixture(cue);
    for format in [
        SubtitleFormat::Ass,
        SubtitleFormat::Ssa,
        SubtitleFormat::Srt,
        SubtitleFormat::Ttxt,
    ] {
        for label in ["UTF-32LE", "UTF-32BE", "UTF-16LE", "UTF-16BE"] {
            let opts = WriteOptions {
                encoding: label.into(),
                ..WriteOptions::default()
            };
            let bytes = write_subtitle_bytes_with_bom(&script, format, &opts, false)
                .expect("explicit no-BOM Save");
            for encoding in [None, Some("Local".to_owned()), Some(label.to_owned())] {
                let options = OpenOptions {
                    encoding,
                    ..OpenOptions::default()
                };
                let result = open_subtitle_bytes(&bytes, format.extension(), &options)
                    .unwrap_or_else(|e| panic!("{format:?}/{label}/{options:?}: {e}"));
                assert!(!result.script.has_bom);
                assert_eq!(result.detected_encoding, label);
                let ev = result
                    .script
                    .events()
                    .find(|ev| ev.text() == cue)
                    .expect("intact cue");
                assert_eq!(
                    (ev.start(), ev.end()),
                    (AssTime::from_cs(100), AssTime::from_cs(300))
                );
            }
        }
    }
}

#[test]
fn w23_encoding_utf32_srt_without_bom_from_older_export_still_opens() {
    let source = "1\r\n00:00:01,000 --> 00:00:03,000\r\nA\u{1f642}B\r\n";
    for be in [false, true] {
        let bytes: Vec<_> = source
            .chars()
            .flat_map(|c| {
                if be {
                    u32::from(c).to_be_bytes()
                } else {
                    u32::from(c).to_le_bytes()
                }
            })
            .collect();
        let result = open_subtitle_bytes(&bytes, "srt", &OpenOptions::default())
            .expect("reopen an older SRT without an encoding override");
        let ev = result.script.events().next().expect("timestamped cue");
        assert_eq!(ev.text(), "A\u{1f642}B");
        assert_eq!(ev.start(), AssTime::from_cs(100));
    }
}

#[test]
fn w23_encoding_utf32_heuristic_does_not_capture_binary_or_other_text() {
    for bytes in [
        &b"\0\0\0\0\0\0\0\0"[..],
        b"A\0\0\0\0\xD8\0\0",
        b"ABCD\0\0\0\0",
        b"A\0B\0C\0D\0",
        b"\0A\0B\0C\0D",
        b"Vi\xEA\xF2t",
    ] {
        let (_, detected) = ass_core::charset::decode_bytes_cow(bytes);
        assert!(
            !detected.name.starts_with("UTF-32"),
            "{bytes:?}: {detected:?}"
        );
    }
}

#[test]
fn w23_encoding_ttxt_declaration_equals_the_actual_byte_encoding() {
    // Windows-1252 C3 A9 is also valid UTF-8. The XML declaration must win over guessing.
    let script = fixture("A\u{c3}\u{a9}B");
    for label in [
        "windows-1252",
        "UTF-8",
        "UTF-16LE",
        "UTF-16BE",
        "UTF-32LE",
        "UTF-32BE",
    ] {
        let opts = WriteOptions {
            encoding: label.into(),
            ..WriteOptions::default()
        };
        let bytes = write_subtitle_bytes(&script, SubtitleFormat::Ttxt, &opts).expect("TTXT");
        let (text, _, _, warning) = decode_subtitle_with_label(&bytes, label).expect("decode");
        assert!(warning.is_none());
        assert!(
            text.starts_with(&format!("<?xml version=\"1.0\" encoding=\"{label}\"?>")),
            "{label}: {:?}",
            text.lines().next()
        );
        let result = open_subtitle_bytes(&bytes, "ttxt", &OpenOptions::default()).expect("open");
        assert!(
            result
                .script
                .events()
                .any(|ev| ev.text() == "A\u{c3}\u{a9}B")
        );
    }
}

#[test]
fn w23_encoding_vtt_byte_writers_must_not_emit_invalid_encodings() {
    let script = fixture("Caf\u{e9} \u{1f642}");
    for label in [
        "windows-1252",
        "UTF-16LE",
        "UTF-16BE",
        "UTF-32LE",
        "UTF-32BE",
    ] {
        let opts = WriteOptions {
            encoding: label.into(),
            ..WriteOptions::default()
        };
        for source_bom in [false, true] {
            let bytes =
                write_subtitle_bytes_with_bom(&script, SubtitleFormat::WebVtt, &opts, source_bom)
                    .expect("WebVTT is always UTF-8");
            assert_eq!(bytes.starts_with(b"\xEF\xBB\xBF"), source_bom);
            let text = std::str::from_utf8(&bytes).expect("UTF-8");
            assert!(text.trim_start_matches('\u{feff}').starts_with("WEBVTT"));
            assert!(text.contains("Caf\u{e9} \u{1f642}"));
        }
    }
}
