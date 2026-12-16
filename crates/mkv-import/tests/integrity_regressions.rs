use mkv_import::{
    ImportError, ImportOutput, MultiTrackMode, TrackPickerModel, import_tracks_with_warnings,
    srt_text_to_ass_into,
};
use mkv_subs::ebml::id;
use mkv_subs::{SubtitleCodec, TrackInfo, TrackType};
use std::io::Cursor;

fn encode_id(element_id: u32, out: &mut Vec<u8>) {
    if element_id <= 0xFF {
        out.push(u8::try_from(element_id).expect("<= 0xFF"));
    } else if element_id <= 0xFFFF {
        out.extend_from_slice(&u16::try_from(element_id).expect("<= 0xFFFF").to_be_bytes());
    } else if element_id <= 0x00FF_FFFF {
        out.extend_from_slice(&element_id.to_be_bytes()[1..]);
    } else {
        out.extend_from_slice(&element_id.to_be_bytes());
    }
}

fn encode_vint(val: u64, out: &mut Vec<u8>) {
    if val < 0x7F {
        out.push(u8::try_from(val).expect("< 0x7F") | 0x80);
    } else if val < 0x3FFF {
        out.extend_from_slice(&(u16::try_from(val).expect("< 0x3FFF") | 0x4000).to_be_bytes());
    } else {
        let v = u32::try_from(val).expect("fits 4-byte") | 0x1000_0000;
        out.extend_from_slice(&v.to_be_bytes());
    }
}

fn elem(element_id: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    encode_id(element_id, &mut out);
    encode_vint(payload.len() as u64, &mut out);
    out.extend_from_slice(payload);
    out
}

fn elem_uint(element_id: u32, val: u64) -> Vec<u8> {
    let bytes = val.to_be_bytes();
    let first_nz = bytes.iter().position(|&b| b != 0).unwrap_or(7);
    elem(element_id, &bytes[first_nz..])
}

fn elem_str(element_id: u32, s: &str) -> Vec<u8> {
    elem(element_id, s.as_bytes())
}

fn block_payload(track_num: u64, rel_ts: i16, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + data.len());
    encode_vint(track_num, &mut out);
    out.extend_from_slice(&rel_ts.to_be_bytes());
    out.push(0);
    out.extend_from_slice(data);
    out
}

#[test]
fn srt_tag_converter_does_not_panic_on_non_ascii_tags_or_hex_and_preserves_fontana() {
    let mut out = String::new();
    srt_text_to_ass_into("<日本語>", &mut out);
    assert_eq!(out, "<日本語>");

    srt_text_to_ass_into("<font color=\"#日本\">x</font>", &mut out);
    assert_eq!(out, "x");

    srt_text_to_ass_into("<fontana>hello", &mut out);
    assert_eq!(out, "<fontana>hello");
}

#[test]
fn srt_tag_stack_restores_nested_font_and_preserves_outer_styles() {
    let mut out = String::new();
    srt_text_to_ass_into(
        "<i><font color=\"red\">R<font color=\"00FF00\">G</font>R2</font> plain_italic</i>",
        &mut out,
    );
    assert_eq!(
        out,
        r"{\i1}{\c&H0000FF&}R{\c&H00FF00&}G{\c&H0000FF&}R2{\c&} plain_italic{\i0}"
    );
}

#[test]
fn legacy_brace_tags_and_ass_an_tags_and_entities_and_font_attrs() {
    let mut out = String::new();
    srt_text_to_ass_into(
        r"{\an8}{i}Hi{/i} {B}there{/B} {u}u{/u} {s}s{/s} &AMP; &nbsp; &#10;&#0;&#13;!",
        &mut out,
    );
    assert_eq!(
        out,
        r"{\an8}{\i1}Hi{\i0} {\b1}there{\b0} {\u1}u{\u0} {\s1}s{\s0} & \h \N&#0;!"
    );

    // Valueless attribute before color, +N/px size, CSS1 named colors, and face sanitization
    srt_text_to_ass_into(
        "<font bold color=\"teal\" size=\"+2\" face=\"My}Font\\X\">txt</font>",
        &mut out,
    );
    assert_eq!(out, r"{\c&H808000&\fnMyFontX\fs28}txt{\c&\fn\fs}");

    srt_text_to_ass_into("<font size=\"36px\" color=\"navy\">px</font>", &mut out);
    assert_eq!(out, r"{\c&H800000&\fs36}px{\c&\fs}");
}

#[test]
fn picker_defaults_omitted_language_to_eng_and_maps_other_codec_to_unsupported_track() {
    let tracks = vec![
        TrackInfo {
            number: 1,
            track_type: TrackType::Subtitle,
            codec_id: "S_TEXT/UTF8".to_owned(),
            subtitle_codec: SubtitleCodec::Srt,
            language: None,
            language_bcp47: None,
            name: None,
            is_default: true,
            is_forced: false,
            codec_private: None,
            encodings: Vec::new(),
        },
        TrackInfo {
            number: 2,
            track_type: TrackType::Subtitle,
            codec_id: "S_KATE".to_owned(),
            subtitle_codec: SubtitleCodec::Other("S_KATE".to_owned()),
            language: Some("jpn".to_owned()),
            language_bcp47: None,
            name: None,
            is_default: false,
            is_forced: false,
            codec_private: None,
            encodings: Vec::new(),
        },
    ];
    let mut picker = TrackPickerModel::from_tracks_owned(tracks);
    assert_eq!(picker.rows()[0].language, "eng");
    assert!(!picker.rows()[1].selectable);

    let err = picker
        .load_preview(Cursor::new(Vec::<u8>::new()), 2, 5)
        .unwrap_err();
    assert!(matches!(
        err,
        ImportError::UnsupportedTrack { track: 2, .. }
    ));
}

#[test]
fn import_and_preview_surface_warnings_convert_srt_and_merge_all_styles_and_fonts() {
    let ass1 = b"[Script Info]\nScriptType: v4.00+\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Main,Arial,48,&H00FFFFFF,&H0000FFFF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,2,1,2,10,10,20,1\nStyle: Sign,Impact,60,&H00FFFFFF,&H0000FFFF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,2,1,2,10,10,20,1\n\n[Fonts]\nfontname: font1.ttf\n";
    let ass2 = b"[Script Info]\nScriptType: v4.00+\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Alt,Segoe UI,40,&H00FFFFFF,&H0000FFFF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,2,1,2,10,10,20,1\n\n[Fonts]\nfontname: font2.ttf\n";

    let mut tracks_body = Vec::new();
    let mut te1 = elem_uint(id::TRACK_NUMBER, 1);
    te1.extend(elem_uint(id::TRACK_TYPE, 17));
    te1.extend(elem_str(id::CODEC_ID, "S_TEXT/ASS"));
    te1.extend(elem(id::CODEC_PRIVATE, ass1));
    tracks_body.extend(elem(id::TRACK_ENTRY, &te1));

    let mut te2 = elem_uint(id::TRACK_NUMBER, 2);
    te2.extend(elem_uint(id::TRACK_TYPE, 17));
    te2.extend(elem_str(id::CODEC_ID, "S_TEXT/ASS"));
    te2.extend(elem(id::CODEC_PRIVATE, ass2));
    tracks_body.extend(elem(id::TRACK_ENTRY, &te2));

    let mut te3 = elem_uint(id::TRACK_NUMBER, 3);
    te3.extend(elem_uint(id::TRACK_TYPE, 17));
    te3.extend(elem_str(id::CODEC_ID, "S_TEXT/UTF8"));
    tracks_body.extend(elem(id::TRACK_ENTRY, &te3));

    let mut c_body = elem_uint(id::CLUSTER_TIMESTAMP, 0);
    c_body.extend(elem(
        id::SIMPLE_BLOCK,
        &block_payload(1, 0, b"0,0,Sign,,0,0,0,,T1 Sign"),
    ));
    c_body.extend(elem(
        id::SIMPLE_BLOCK,
        &block_payload(2, 0, b"0,0,Alt,,0,0,0,,T2 Alt"),
    ));
    c_body.extend(elem(
        id::SIMPLE_BLOCK,
        &block_payload(3, 0, b"<i>SRT &amp; &nbsp;</i>"),
    ));
    // Empty SRT block to trigger a warning
    c_body.extend(elem(id::SIMPLE_BLOCK, &block_payload(3, 10, b"")));

    let mut seg = elem(id::INFO, &elem_uint(id::TIMESTAMP_SCALE, 1_000_000));
    seg.extend(elem(id::TRACKS, &tracks_body));
    seg.extend(elem(id::CLUSTER, &c_body));
    let mut mkv = elem(id::EBML, &elem_str(0x4282, "matroska"));
    mkv.extend(elem(id::SEGMENT, &seg));

    // Preview on Track 3 converts SRT->ASS and records warning
    let tracks = mkv_subs::list_tracks(Cursor::new(&mkv)).expect("list");
    let mut picker = TrackPickerModel::from_tracks_owned(tracks);
    let preview = picker
        .load_preview(Cursor::new(&mkv), 3, 5)
        .expect("preview");
    assert_eq!(preview, &[r"{\i1}SRT & \h{\i}"]);
    assert_ne!(picker.preview_warnings(3), [] as [String; 0]);

    // Merge Track 1 & Track 2: preserves all styles (Main, Sign, Alt) and both [Fonts] sections
    let (out, warnings) = import_tracks_with_warnings(
        Cursor::new(&mkv),
        &[1, 2, 3],
        MultiTrackMode::MergeSeparateStyles,
    )
    .expect("import");
    assert_ne!(warnings, [] as [String; 0]);
    let ImportOutput::Merged(merged) = out else {
        panic!("expected merged");
    };
    let style_names: Vec<_> = merged.styles().map(ass_core::AssStyle::name).collect();
    assert!(style_names.contains(&"Track1_Main"), "{style_names:?}");
    assert!(style_names.contains(&"Track1_Sign"), "{style_names:?}");
    assert!(style_names.contains(&"Track2_Alt"), "{style_names:?}");
    let ev_styles: Vec<_> = merged.events().map(ass_core::AssEvent::style).collect();
    assert_eq!(ev_styles[0], "Track1_Sign");
    assert_eq!(ev_styles[1], "Track2_Alt");
    let fonts_count = merged
        .sections
        .iter()
        .filter(|s| matches!(s, ass_core::Section::Fonts(_)))
        .count();
    assert_eq!(fonts_count, 2);
}

#[test]
fn r10_numeric_braces_in_mkv_preview_and_import() {
    let cues = [
        "&#123;Xin <i>chào</i>",
        "&#x7B;Xin <i>chào</i>",
        "Xin <i>chào</i>",
        "Đơn giản",
    ];
    let expected = [
        r"｛Xin {\i1}chào{\i}",
        r"｛Xin {\i1}chào{\i}",
        r"Xin {\i1}chào{\i}",
        "Đơn giản",
    ];
    for codec in ["S_TEXT/UTF8", "S_TEXT/WEBVTT"] {
        let mut track = elem_uint(id::TRACK_NUMBER, 1);
        track.extend(elem_uint(id::TRACK_TYPE, 17));
        track.extend(elem_str(id::CODEC_ID, codec));
        let mut cluster = elem_uint(id::CLUSTER_TIMESTAMP, 0);
        for (i, cue) in cues.iter().enumerate() {
            let ts = i16::try_from(i * 100).expect("short fixture");
            let mut group = elem(id::BLOCK, &block_payload(1, ts, cue.as_bytes()));
            group.extend(elem_uint(id::BLOCK_DURATION, 80));
            cluster.extend(elem(id::BLOCK_GROUP, &group));
        }
        let mut segment = elem(id::INFO, &elem_uint(id::TIMESTAMP_SCALE, 1_000_000));
        segment.extend(elem(id::TRACKS, &elem(id::TRACK_ENTRY, &track)));
        segment.extend(elem(id::CLUSTER, &cluster));
        let mut mkv = elem(id::EBML, &elem_str(0x4282, "matroska"));
        mkv.extend(elem(id::SEGMENT, &segment));

        let tracks = mkv_subs::list_tracks(Cursor::new(&mkv)).expect("tracks");
        let mut picker = TrackPickerModel::from_tracks_owned(tracks);
        let preview = picker
            .load_preview(Cursor::new(&mkv), 1, 5)
            .expect("preview");
        assert_eq!(preview, &expected, "{codec} preview");

        let (output, warnings) =
            import_tracks_with_warnings(Cursor::new(&mkv), &[1], MultiTrackMode::SeparateScripts)
                .expect("import");
        assert!(warnings.is_empty(), "{codec}: {warnings:?}");
        let ImportOutput::Separate(imported) = output else {
            panic!("expected separate import");
        };
        let texts: Vec<_> = imported[0]
            .1
            .events()
            .map(ass_core::AssEvent::text)
            .collect();
        assert_eq!(texts, expected, "{codec} import");
    }
}

#[test]
fn fused_import_tracks_matches_plain_extract_plus_srt_converter_equivalence() {
    let mut tracks_body = Vec::new();
    // Track 1: SRT
    let mut te1 = elem_uint(id::TRACK_NUMBER, 1);
    te1.extend(elem_uint(id::TRACK_TYPE, 17));
    te1.extend(elem_str(id::CODEC_ID, "S_TEXT/UTF8"));
    tracks_body.extend(elem(id::TRACK_ENTRY, &te1));

    // Track 2: WebVTT
    let mut te2 = elem_uint(id::TRACK_NUMBER, 2);
    te2.extend(elem_uint(id::TRACK_TYPE, 17));
    te2.extend(elem_str(id::CODEC_ID, "S_TEXT/WEBVTT"));
    tracks_body.extend(elem(id::TRACK_ENTRY, &te2));

    let srt_samples: &[&[u8]] = &[
        b"<i>Hello</i> &amp; <b>world</b>\r\n<font color=\"#FFCC00\">Line 2</font>",
        "\u{FEFF}Tiếng Việt\0có dấu\n{u}underline{/u}".as_bytes(),
        b"plain ascii no tags",
        b"<c.yellow>Keep in SRT</c>",
    ];
    let vtt_samples: &[&[u8]] = &[
        b"<v Alice><c.yellow>Hello</c></v>\r\n<00:01:02.000><i>World</i> &nbsp;!",
        b"<ruby>Kanji<rt>reading</rt></ruby>\0",
    ];

    let mut c_body = elem_uint(id::CLUSTER_TIMESTAMP, 0);
    for (idx, payload) in srt_samples.iter().enumerate() {
        let mut bg = elem(
            id::BLOCK,
            &block_payload(1, i16::try_from(idx * 100).expect("i16"), payload),
        );
        bg.extend(elem_uint(id::BLOCK_DURATION, 80));
        c_body.extend(elem(id::BLOCK_GROUP, &bg));
    }
    for (idx, payload) in vtt_samples.iter().enumerate() {
        let mut bg = elem(
            id::BLOCK,
            &block_payload(2, i16::try_from(idx * 100).expect("i16"), payload),
        );
        bg.extend(elem_uint(id::BLOCK_DURATION, 80));
        c_body.extend(elem(id::BLOCK_GROUP, &bg));
    }

    let mut seg = elem(id::INFO, &elem_uint(id::TIMESTAMP_SCALE, 1_000_000));
    seg.extend(elem(id::TRACKS, &tracks_body));
    seg.extend(elem(id::CLUSTER, &c_body));
    let mut mkv = elem(id::EBML, &elem_str(0x4282, "matroska"));
    mkv.extend(elem(id::SEGMENT, &seg));

    // Fused fast path via `import_tracks_with_warnings`
    let (fused_out, fused_warnings) =
        import_tracks_with_warnings(Cursor::new(&mkv), &[1, 2], MultiTrackMode::SeparateScripts)
            .expect("fused import");
    let ImportOutput::Separate(fused_tracks) = fused_out else {
        panic!("expected Separate");
    };
    assert!(fused_warnings.is_empty(), "{fused_warnings:?}");

    // Plain reference path via `mkv_subs::extract_tracks` + `srt_text_to_ass_into`
    let plain_map =
        mkv_subs::extract_tracks(Cursor::new(&mkv), &[1, 2], None, |_, _| {}).expect("plain");

    // Verify Track 1 (SRT): note WebVTT `<c.yellow>` is NOT stripped on SRT tracks.
    let t1_fused: Vec<_> = fused_tracks[0]
        .1
        .events()
        .map(|e| (e.start(), e.end(), e.text().to_owned()))
        .collect();
    assert_eq!(t1_fused.len(), 4);
    assert_eq!(
        t1_fused[0].2,
        r"{\i1}Hello{\i} & {\b1}world{\b}\N{\c&H00CCFF&}Line 2{\c&}"
    );
    assert_eq!(t1_fused[1].2, r"Tiếng Việtcó dấu\N{\u1}underline{\u}");
    assert_eq!(t1_fused[2].2, "plain ascii no tags");
    assert_eq!(t1_fused[3].2, "<c.yellow>Keep in SRT</c>");

    // Verify Track 2 (WebVTT): matches plain extract + `srt_text_to_ass_into` identically!
    let t2_fused: Vec<_> = fused_tracks[1]
        .1
        .events()
        .map(|e| (e.start(), e.end(), e.text().to_owned()))
        .collect();
    let mut buf = String::new();
    let t2_plain: Vec<_> = plain_map[&2]
        .script
        .events()
        .map(|e| {
            srt_text_to_ass_into(e.text(), &mut buf);
            (e.start(), e.end(), buf.replace(r"{\i0}", r"{\i}"))
        })
        .collect();
    assert_eq!(t2_fused, t2_plain);
    assert_eq!(t2_fused[0].2, r"Hello\N{\i1}World{\i} \h!");
    assert_eq!(t2_fused[1].2, "Kanjireading");
}

fn mkv_with_grids(a: &str, b: &str) -> Vec<u8> {
    let mut tracks = Vec::new();
    let mut cluster = elem_uint(id::CLUSTER_TIMESTAMP, 0);
    for (num, codec, grid, data) in [
        (1, "S_TEXT/ASS", a, "0,0,Default,,0,0,0,,MAIN"),
        (
            2,
            "S_TEXT/ASS",
            b,
            r"0,0,Default,,0,0,0,,{\pos(1440,810)}SIGN",
        ),
        (3, "S_TEXT/UTF8", "", "SRT"),
    ] {
        let mut entry = elem_uint(id::TRACK_NUMBER, num);
        entry.extend(elem_uint(id::TRACK_TYPE, 17));
        entry.extend(elem_str(id::CODEC_ID, codec));
        if codec == "S_TEXT/ASS" {
            let header = format!("[Script Info]\nScriptType: v4.00+\n{grid}\n");
            entry.extend(elem_str(id::CODEC_PRIVATE, &header));
        }
        tracks.extend(elem(id::TRACK_ENTRY, &entry));
        cluster.extend(elem(
            id::SIMPLE_BLOCK,
            &block_payload(num, 0, data.as_bytes()),
        ));
    }
    let mut segment = elem(id::INFO, &elem_uint(id::TIMESTAMP_SCALE, 1_000_000));
    segment.extend(elem(id::TRACKS, &tracks));
    segment.extend(elem(id::CLUSTER, &cluster));
    let mut mkv = elem(id::EBML, &elem_str(0x4282, "matroska"));
    mkv.extend(elem(id::SEGMENT, &segment));
    mkv
}

#[test]
fn incompatible_ass_grids_refuse_merge_but_leave_separate_tracks_intact() {
    let a = "PlayResX: 1280\nPlayResY: 720";
    let b = "PlayResX: 1920\nPlayResY: 1080";
    let mkv = mkv_with_grids(a, b);
    for selected in [&[1, 2][..], &[2, 1], &[3, 1, 2], &[1, 3, 2]] {
        let result = import_tracks_with_warnings(
            Cursor::new(&mkv),
            selected,
            MultiTrackMode::MergeSeparateStyles,
        );
        let expected_tracks = if selected[0] == 2 { (2, 1) } else { (1, 2) };
        assert!(
            matches!(
                result,
                Err(ImportError::IncompatibleAssGrid { first, second, key: "PlayResX" })
                    if (first, second) == expected_tracks
            ),
            "merge should fail: {selected:?}"
        );
    }
    let (out, _) =
        import_tracks_with_warnings(Cursor::new(&mkv), &[1, 2], MultiTrackMode::SeparateScripts)
            .unwrap();
    let ImportOutput::Separate(rows) = out else {
        panic!("expected separate scripts")
    };
    assert_eq!(rows.len(), 2);
    for ((track, script), (number, width, text)) in rows
        .iter()
        .zip([(1, "1280", "MAIN"), (2, "1920", r"{\pos(1440,810)}SIGN")])
    {
        assert_eq!(track.number, number);
        assert_eq!(script.script_info().unwrap().get("PlayResX"), Some(width));
        assert_eq!(script.events().next().unwrap().text(), text);
    }
}

#[test]
fn same_grid_and_srt_first_keep_authored_dimensions_without_changing_event_order() {
    let a = "PlayResX: 1920\nPlayResY: 1080\nLayoutResX: 1280\nLayoutResY: 720";
    let b = "playresx: 01920\nPlayResY: 1080 \nLayoutResX: 1280\nLayoutResY: 00720";
    let mkv = mkv_with_grids(a, b);
    for selected in [&[1, 2][..], &[1, 3, 2], &[3, 1, 2], &[3, 1], &[1]] {
        let (out, _) = import_tracks_with_warnings(
            Cursor::new(&mkv),
            selected,
            MultiTrackMode::MergeSeparateStyles,
        )
        .unwrap();
        let ImportOutput::Merged(script) = out else {
            panic!("expected merge")
        };
        let info = script.script_info().unwrap();
        assert_eq!(info.get("PlayResX"), Some("1920"));
        assert_eq!(info.get("LayoutResY"), Some("720"));
        let texts: Vec<_> = script.events().map(ass_core::AssEvent::text).collect();
        let expected: Vec<_> = selected
            .iter()
            .map(|num| match num {
                1 => "MAIN",
                2 => r"{\pos(1440,810)}SIGN",
                _ => "SRT",
            })
            .collect();
        assert_eq!(texts, expected);
    }
}

#[test]
fn layout_mismatch_is_not_made_safe_by_equal_playres() {
    let a = "PlayResX: 1920\nPlayResY: 1080\nLayoutResX: 1280\nLayoutResY: 720";
    for b in [
        "PlayResX: 1920\nPlayResY: 1080\nLayoutResX: 1280\nLayoutResY: 960",
        "PlayResX: 1920\nPlayResY: 1080",
    ] {
        let mkv = mkv_with_grids(a, b);
        let result = import_tracks_with_warnings(
            Cursor::new(&mkv),
            &[1, 2],
            MultiTrackMode::MergeSeparateStyles,
        );
        assert!(
            matches!(
                result,
                Err(ImportError::IncompatibleAssGrid {
                    first: 1,
                    second: 2,
                    key: "LayoutResX" | "LayoutResY",
                })
            ),
            "incompatible layout: {b}"
        );
    }
}

#[test]
fn media_15_unsupported_or_encrypted_default_track_not_selected_or_selectable() {
    use mkv_subs::{CompressionAlgo, ContentEncodingInfo};

    let tracks = vec![
        TrackInfo {
            number: 1,
            track_type: TrackType::Subtitle,
            codec_id: "S_TEXT/ASS".to_owned(),
            subtitle_codec: SubtitleCodec::Ass,
            language: Some("eng".to_owned()),
            language_bcp47: None,
            name: Some("Encrypted/Unsupported".to_owned()),
            is_default: true,
            is_forced: false,
            codec_private: None,
            encodings: vec![ContentEncodingInfo {
                order: 0,
                scope: 1,
                algo: CompressionAlgo::Unsupported(99),
            }],
        },
        TrackInfo {
            number: 2,
            track_type: TrackType::Subtitle,
            codec_id: "S_TEXT/UTF8".to_owned(),
            subtitle_codec: SubtitleCodec::Srt,
            language: Some("vie".to_owned()),
            language_bcp47: None,
            name: Some("Plain SRT".to_owned()),
            is_default: false,
            is_forced: false,
            codec_private: None,
            encodings: Vec::new(),
        },
    ];

    for mut picker in [
        TrackPickerModel::from_tracks(&tracks),
        TrackPickerModel::from_tracks_owned(tracks.clone()),
    ] {
        assert!(!picker.rows()[0].selectable);
        assert!(picker.rows()[0].unselectable_reason.is_some());
        assert!(!picker.rows()[0].selected);
        assert!(!picker.toggle_select(1));
        assert!(picker.rows()[1].selectable);
        assert!(picker.rows()[1].selected);
    }

    // End-to-end EBML track listing with encrypted default track (ContentEncodingType = 1).
    let mut enc = elem_uint(id::CONTENT_ENCODING_ORDER, 0);
    enc.extend(elem_uint(id::CONTENT_ENCODING_SCOPE, 1));
    enc.extend(elem_uint(id::CONTENT_ENCODING_TYPE, 1));
    let mut te1 = elem_uint(id::TRACK_NUMBER, 1);
    te1.extend(elem_uint(id::TRACK_TYPE, 17));
    te1.extend(elem_uint(id::FLAG_DEFAULT, 1));
    te1.extend(elem_str(id::CODEC_ID, "S_TEXT/ASS"));
    te1.extend(elem(
        id::CONTENT_ENCODINGS,
        &elem(id::CONTENT_ENCODING, &enc),
    ));

    let mut te2 = elem_uint(id::TRACK_NUMBER, 2);
    te2.extend(elem_uint(id::TRACK_TYPE, 17));
    te2.extend(elem_uint(id::FLAG_DEFAULT, 0));
    te2.extend(elem_str(id::CODEC_ID, "S_TEXT/UTF8"));

    let mut tracks_body = elem(id::TRACK_ENTRY, &te1);
    tracks_body.extend(elem(id::TRACK_ENTRY, &te2));
    let mut seg = elem(id::INFO, &elem_uint(id::TIMESTAMP_SCALE, 1_000_000));
    seg.extend(elem(id::TRACKS, &tracks_body));
    let mut mkv = elem(id::EBML, &elem_str(0x4282, "matroska"));
    mkv.extend(elem(id::SEGMENT, &seg));

    let parsed = mkv_subs::list_tracks(Cursor::new(&mkv)).expect("list encrypted mkv");
    for picker in [
        TrackPickerModel::from_tracks(&parsed),
        TrackPickerModel::from_tracks_owned(parsed),
    ] {
        assert!(
            !picker.rows()[0].selectable,
            "encrypted default ASS track must not be selectable"
        );
        assert!(picker.rows()[0].unselectable_reason.is_some());
        assert!(
            !picker.rows()[0].selected,
            "encrypted default ASS track must not be default-selected"
        );
        assert!(picker.rows()[1].selectable);
        assert!(picker.rows()[1].selected);
    }
}
