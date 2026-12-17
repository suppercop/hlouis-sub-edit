use ass_core::AssTime;
use flate2::Compression;
use flate2::write::ZlibEncoder;
use mkv_subs::ebml::{id as ebml_id, is_segment_top_level_id};
use mkv_subs::{MkvError, SubtitleCodec, extract_tracks, list_tracks, preview_track};
use std::io::{Cursor, Seek, SeekFrom, Write};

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
    } else if val < 0x001F_FFFF {
        let v = u32::try_from(val).expect("< 0x1F_FFFF") | 0x0020_0000;
        out.extend_from_slice(&v.to_be_bytes()[1..]);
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

fn elem_unknown(element_id: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    encode_id(element_id, &mut out);
    out.push(0xFF);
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

fn block_payload(track_num: u64, rel_ts: i16, flags: u8, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + data.len());
    encode_vint(track_num, &mut out);
    out.extend_from_slice(&rel_ts.to_be_bytes());
    out.push(flags);
    out.extend_from_slice(data);
    out
}

fn wrap_mkv(seg_body: &[u8]) -> Vec<u8> {
    let mut file = elem(ebml_id::EBML, &elem_str(0x4282, "matroska"));
    file.extend(elem(ebml_id::SEGMENT, seg_body));
    file
}

#[test]
fn legacy_codecs_and_chained_segment_boundaries_are_recognized() {
    assert_eq!(SubtitleCodec::from_codec_id("S_ASS"), SubtitleCodec::Ass);
    assert_eq!(SubtitleCodec::from_codec_id("S_SSA"), SubtitleCodec::Ssa);
    assert_eq!(
        SubtitleCodec::from_codec_id("S_TEXT/ASCII"),
        SubtitleCodec::Srt
    );
    assert_eq!(
        SubtitleCodec::from_codec_id("D_WEBVTT/SUBTITLES"),
        SubtitleCodec::WebVtt
    );
    assert_eq!(
        SubtitleCodec::from_codec_id("D_WEBVTT/DESCRIPTIONS"),
        SubtitleCodec::WebVtt
    );
    assert_eq!(
        SubtitleCodec::from_codec_id("D_WEBVTT/METADATA"),
        SubtitleCodec::WebVtt
    );
    assert!(is_segment_top_level_id(ebml_id::EBML));
    assert!(is_segment_top_level_id(ebml_id::SEGMENT));
}

#[test]
fn rejects_rfc8794_reserved_ids_and_invalid_utf8_strings_and_zero_timescale() {
    // 1. RFC 8794 all-zero VINT_DATA (0x80) and all-one VINT_DATA (0xFF)
    for bad_id in [0x80u8, 0xFFu8] {
        let mut data = elem(ebml_id::EBML, &elem_str(0x4282, "matroska"));
        data.push(bad_id);
        data.push(0x80);
        let err = list_tracks(Cursor::new(data)).unwrap_err();
        assert!(matches!(err, MkvError::MalformedEbml(_)), "{err:?}");
    }

    // 2. Invalid UTF-8 in Track Name
    let mut te = elem_uint(ebml_id::TRACK_NUMBER, 1);
    te.extend(elem_uint(ebml_id::TRACK_TYPE, 17));
    te.extend(elem_str(ebml_id::CODEC_ID, "S_TEXT/UTF8"));
    te.extend(elem(ebml_id::NAME, b"\xFF\xFE"));
    let mkv_bad_utf8 = wrap_mkv(&elem(ebml_id::TRACKS, &elem(ebml_id::TRACK_ENTRY, &te)));
    let err = list_tracks(Cursor::new(mkv_bad_utf8)).unwrap_err();
    assert!(matches!(err, MkvError::MalformedEbml(_)), "{err:?}");

    // 3. TimestampScale == 0
    let mkv_zero_scale = wrap_mkv(&elem(
        ebml_id::INFO,
        &elem_uint(ebml_id::TIMESTAMP_SCALE, 0),
    ));
    let err = list_tracks(Cursor::new(mkv_zero_scale)).unwrap_err();
    assert!(matches!(err, MkvError::InvalidFormat(_)), "{err:?}");
}

#[test]
fn preserves_nonzero_stream_start_offset() {
    let mut te = elem_uint(ebml_id::TRACK_NUMBER, 1);
    te.extend(elem_uint(ebml_id::TRACK_TYPE, 17));
    te.extend(elem_str(ebml_id::CODEC_ID, "S_TEXT/UTF8"));
    let mkv = wrap_mkv(&elem(ebml_id::TRACKS, &elem(ebml_id::TRACK_ENTRY, &te)));

    let mut padded = vec![0xAAu8; 32];
    padded.extend_from_slice(&mkv);
    let mut cursor = Cursor::new(padded);
    cursor.seek(SeekFrom::Start(32)).expect("seek");
    let tracks = list_tracks(cursor).expect("list tracks from offset 32");
    assert_eq!(tracks.len(), 1);
    assert_eq!(tracks[0].number, 1);
}

#[test]
fn encrypted_video_track_does_not_fail_subtitle_extraction() {
    let mut tracks_body = Vec::new();
    // Track 1: Encrypted Video
    let mut v_te = elem_uint(ebml_id::TRACK_NUMBER, 1);
    v_te.extend(elem_uint(ebml_id::TRACK_TYPE, 1));
    v_te.extend(elem_str(ebml_id::CODEC_ID, "V_MPEG4/ISO/AVC"));
    let enc = elem(
        ebml_id::CONTENT_ENCODING,
        &elem_uint(ebml_id::CONTENT_ENCODING_TYPE, 1),
    );
    v_te.extend(elem(ebml_id::CONTENT_ENCODINGS, &enc));
    tracks_body.extend(elem(ebml_id::TRACK_ENTRY, &v_te));

    // Track 2: Plain SRT
    let mut s_te = elem_uint(ebml_id::TRACK_NUMBER, 2);
    s_te.extend(elem_uint(ebml_id::TRACK_TYPE, 17));
    s_te.extend(elem_str(ebml_id::CODEC_ID, "S_TEXT/UTF8"));
    tracks_body.extend(elem(ebml_id::TRACK_ENTRY, &s_te));

    let mut seg = elem(ebml_id::TRACKS, &tracks_body);
    let mut cl = elem_uint(ebml_id::CLUSTER_TIMESTAMP, 0);
    cl.extend(elem(
        ebml_id::SIMPLE_BLOCK,
        &block_payload(2, 0, 0, b"Hello"),
    ));
    seg.extend(elem(ebml_id::CLUSTER, &cl));

    let mkv = wrap_mkv(&seg);
    let tracks = list_tracks(Cursor::new(&mkv)).expect("list_tracks");
    assert_eq!(tracks.len(), 2);

    let extracted = extract_tracks(Cursor::new(&mkv), &[2], None, |_, _| {}).expect("extract sub");
    assert_eq!(extracted[&2].event_count, 1);

    let err = extract_tracks(Cursor::new(&mkv), &[1], None, |_, _| {}).unwrap_err();
    assert!(matches!(err, MkvError::InvalidFormat(_)));
}

#[test]
fn chained_seek_head_and_unknown_size_element_and_cues_fallback() {
    let mut te = elem_uint(ebml_id::TRACK_NUMBER, 1);
    te.extend(elem_uint(ebml_id::TRACK_TYPE, 17));
    te.extend(elem_str(ebml_id::CODEC_ID, "S_TEXT/UTF8"));
    let tracks_el = elem(ebml_id::TRACKS, &elem(ebml_id::TRACK_ENTRY, &te));

    let mut cl1_body = elem_uint(ebml_id::CLUSTER_TIMESTAMP, 0);
    cl1_body.extend(elem(
        ebml_id::SIMPLE_BLOCK,
        &block_payload(1, 0, 0, b"Line 1"),
    ));
    let cl1 = elem(ebml_id::CLUSTER, &cl1_body);

    let mut cl2_body = elem_uint(ebml_id::CLUSTER_TIMESTAMP, 2000);
    cl2_body.extend(elem(
        ebml_id::SIMPLE_BLOCK,
        &block_payload(1, 0, 0, b"Line 2"),
    ));
    let cl2 = elem(ebml_id::CLUSTER, &cl2_body);

    // Unknown-size Attachments before Tracks
    let unknown_att = elem_unknown(ebml_id::ATTACHMENTS, &elem_str(0x466E, "dummy"));

    // Build SeekHead1 -> SeekHead2 -> Tracks (placed after clusters!)
    let mut sh2_entry = elem_uint(ebml_id::SEEK_ID, u64::from(ebml_id::TRACKS));
    let mut sh2_pos = Vec::new();
    encode_id(ebml_id::SEEK_POSITION, &mut sh2_pos);
    encode_vint(4, &mut sh2_pos);
    let mut sh1_entry = elem_uint(ebml_id::SEEK_ID, u64::from(ebml_id::SEEK_HEAD));
    let mut sh1_pos = Vec::new();
    encode_id(ebml_id::SEEK_POSITION, &mut sh1_pos);
    encode_vint(4, &mut sh1_pos);

    // Pre-calculate sizes: sh1 (4-byte pos), unknown_att, cl1, cl2, cues (pointing only to cl1), tracks_el, sh2
    let sh1_len = {
        let mut e = sh1_entry.clone();
        e.extend(&sh1_pos);
        e.extend_from_slice(&0u32.to_be_bytes());
        elem(ebml_id::SEEK_HEAD, &elem(ebml_id::SEEK, &e)).len() as u64
    };
    let cl1_rel = sh1_len + unknown_att.len() as u64;
    let cl2_rel = cl1_rel + cl1.len() as u64;

    // Cues only indexes cl1 twice (non-adjacent duplicate test + fallback to cl2 for max_events=2)
    let mut cues_body = Vec::new();
    for pos in [cl1_rel, cl1_rel] {
        let mut ctp = elem_uint(ebml_id::CUE_TRACK, 1);
        ctp.extend(elem_uint(ebml_id::CUE_CLUSTER_POSITION, pos));
        cues_body.extend(elem(
            ebml_id::CUE_POINT,
            &elem(ebml_id::CUE_TRACK_POSITIONS, &ctp),
        ));
    }
    let cues_el = elem(ebml_id::CUES, &cues_body);
    let trk_offset = cl2_rel + cl2.len() as u64 + cues_el.len() as u64;
    let sh2_rel = trk_offset + tracks_el.len() as u64;

    sh1_entry.extend(&sh1_pos);
    sh1_entry.extend_from_slice(&u32::try_from(sh2_rel).expect("u32").to_be_bytes());
    let sh1 = elem(ebml_id::SEEK_HEAD, &elem(ebml_id::SEEK, &sh1_entry));

    sh2_entry.extend(&sh2_pos);
    sh2_entry.extend_from_slice(&u32::try_from(trk_offset).expect("u32").to_be_bytes());
    let sh2 = elem(ebml_id::SEEK_HEAD, &elem(ebml_id::SEEK, &sh2_entry));

    let mut seg = Vec::new();
    seg.extend(&sh1);
    seg.extend(&unknown_att);
    seg.extend(&cl1);
    seg.extend(&cl2);
    seg.extend(&cues_el);
    seg.extend(&tracks_el);
    seg.extend(&sh2);

    let mkv = wrap_mkv(&seg);
    let tracks = list_tracks(Cursor::new(&mkv)).expect("list_tracks via chained SeekHead");
    assert_eq!(tracks.len(), 1);

    // preview_track(max_events=2) gets Line 1 from Cues and falls back to sequential scan for Line 2!
    let preview = preview_track(Cursor::new(&mkv), 1, 2, None).expect("preview");
    let texts: Vec<_> = preview
        .script
        .events()
        .map(ass_core::AssEvent::text)
        .collect();
    assert_eq!(texts, vec!["Line 1", "Line 2"]);
}

#[test]
fn ssa_marked_field_preserves_events_and_codec_private_zlib_error_warns() {
    // 1. S_TEXT/SSA with Marked=0 and pre-existing [Events] in CodecPrivate
    let ssa_priv = b"[Script Info]\nScriptType: v4.00\n\n[Events]\nFormat: Marked, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: Marked=0,0:00:00.00,0:00:01.00,Default,,0,0,0,,PreExisting\n";
    let mut te1 = elem_uint(ebml_id::TRACK_NUMBER, 1);
    te1.extend(elem_uint(ebml_id::TRACK_TYPE, 17));
    te1.extend(elem_str(ebml_id::CODEC_ID, "S_TEXT/SSA"));
    te1.extend(elem(ebml_id::CODEC_PRIVATE, ssa_priv));

    // 2. ASS with zlib-encoded CodecPrivate that has corrupt zlib bytes
    let mut te2 = elem_uint(ebml_id::TRACK_NUMBER, 2);
    te2.extend(elem_uint(ebml_id::TRACK_TYPE, 17));
    te2.extend(elem_str(ebml_id::CODEC_ID, "S_TEXT/ASS"));
    te2.extend(elem(ebml_id::CODEC_PRIVATE, b"not_valid_zlib_data"));
    let mut ce_body = elem_uint(ebml_id::CONTENT_ENCODING_SCOPE, 2);
    ce_body.extend(elem(
        ebml_id::CONTENT_COMPRESSION,
        &elem_uint(ebml_id::CONTENT_COMP_ALGO, 0),
    ));
    te2.extend(elem(
        ebml_id::CONTENT_ENCODINGS,
        &elem(ebml_id::CONTENT_ENCODING, &ce_body),
    ));

    let mut tracks_body = elem(ebml_id::TRACK_ENTRY, &te1);
    tracks_body.extend(elem(ebml_id::TRACK_ENTRY, &te2));

    let mut cl = elem_uint(ebml_id::CLUSTER_TIMESTAMP, 1000);
    cl.extend(elem(
        ebml_id::SIMPLE_BLOCK,
        &block_payload(1, 0, 0, b"1,Marked=0,Default,,0,0,0,,SSA Line"),
    ));
    cl.extend(elem(
        ebml_id::SIMPLE_BLOCK,
        &block_payload(2, 0, 0, b"1,0,Default,,0,0,0,,ASS Line"),
    ));

    let mut seg = elem(ebml_id::TRACKS, &tracks_body);
    seg.extend(elem(ebml_id::CLUSTER, &cl));
    let mkv = wrap_mkv(&seg);

    let extracted = extract_tracks(Cursor::new(&mkv), &[1, 2], None, |_, _| {}).expect("extract");
    assert!(
        extracted[&1].warnings.is_empty(),
        "SSA Marked=0 should not warn: {:?}",
        extracted[&1].warnings
    );
    let t1_texts: Vec<_> = extracted[&1]
        .script
        .events()
        .map(ass_core::AssEvent::text)
        .collect();
    assert_eq!(t1_texts, vec!["PreExisting", "SSA Line"]);

    assert!(
        extracted[&2]
            .warnings
            .iter()
            .any(|w| w.contains("could not decode track CodecPrivate")),
        "{:?}",
        extracted[&2].warnings
    );
    assert_eq!(extracted[&2].event_count, 1);
}

#[test]
fn default_duration_lacing_negative_ts_and_single_rounding() {
    // TimestampScale = 1_500_000 ns (1.5 ms per tick), DefaultDuration = 1_000_000_000 ns (1 s)
    let mut te = elem_uint(ebml_id::TRACK_NUMBER, 1);
    te.extend(elem_uint(ebml_id::TRACK_TYPE, 17));
    te.extend(elem_str(ebml_id::CODEC_ID, "S_TEXT/UTF8"));
    te.extend(elem_uint(ebml_id::DEFAULT_DURATION, 1_000_000_000));

    // Xiph-laced 2 frames at cluster_ts=5 (7.5 ms -> rounds half-up once to 1 cs = 10ms)
    // Frame 0: 1 cs .. 101 cs, Frame 1: 101 cs .. 201 cs
    let mut laced = vec![1u8, 1];
    laced.extend_from_slice(b"AB");

    let mut cl = elem_uint(ebml_id::CLUSTER_TIMESTAMP, 5);
    // Negative effective timestamp block (rel_ts = -100 < -5) -> clamped + warning
    cl.extend(elem(
        ebml_id::SIMPLE_BLOCK,
        &block_payload(1, -100, 0, b"Neg"),
    ));
    cl.extend(elem(
        ebml_id::SIMPLE_BLOCK,
        &block_payload(1, 0, 0x02, &laced),
    ));

    let mut seg = elem(
        ebml_id::INFO,
        &elem_uint(ebml_id::TIMESTAMP_SCALE, 1_500_000),
    );
    seg.extend(elem(ebml_id::TRACKS, &elem(ebml_id::TRACK_ENTRY, &te)));
    seg.extend(elem(ebml_id::CLUSTER, &cl));

    // Also test chained Segment!
    let mut cl2 = elem_uint(ebml_id::CLUSTER_TIMESTAMP, 4000);
    cl2.extend(elem(
        ebml_id::SIMPLE_BLOCK,
        &block_payload(1, 0, 0, b"Seg2"),
    ));
    let mut seg2 = elem(
        ebml_id::INFO,
        &elem_uint(ebml_id::TIMESTAMP_SCALE, 1_000_000),
    );
    seg2.extend(elem(ebml_id::CLUSTER, &cl2));

    let mut mkv = wrap_mkv(&seg);
    mkv.extend(elem(ebml_id::SEGMENT, &seg2));

    let extracted = extract_tracks(Cursor::new(&mkv), &[1], None, |_, _| {}).expect("extract");
    let t = &extracted[&1];
    assert!(
        t.warnings.iter().any(|w| w.contains("negative effective")),
        "{:?}",
        t.warnings
    );
    let evs: Vec<_> = t.script.events().collect();
    assert_eq!(evs.len(), 4);
    assert_eq!(evs[0].text(), "Neg");
    assert_eq!(evs[0].start(), AssTime::ZERO);
    assert_eq!(evs[1].text(), "A");
    assert_eq!(evs[1].start(), AssTime::from_cs(1)); // 7.5ms -> 1cs
    assert_eq!(evs[1].end(), AssTime::from_cs(101));
    assert_eq!(evs[2].text(), "B");
    assert_eq!(evs[2].start(), AssTime::from_cs(101));
    assert_eq!(evs[2].end(), AssTime::from_cs(201));
    assert_eq!(evs[3].text(), "Seg2");
    assert_eq!(evs[3].start(), AssTime::from_cs(400));

    // Ensure zlib helper is used cleanly
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
    enc.write_all(b"test").expect("write");
    assert_ne!(enc.finish().expect("finish"), [] as [u8; 0]);
}

#[test]
fn rejects_child_elements_exceeding_parent_bounds() {
    // 1. TrackEntry child declaring size larger than TrackEntry end
    let mut bad_te_payload = Vec::new();
    encode_id(ebml_id::NAME, &mut bad_te_payload);
    encode_vint(100, &mut bad_te_payload); // claims 100 bytes
    bad_te_payload.extend_from_slice(b"short");
    let mut seg = elem(
        ebml_id::TRACKS,
        &elem(ebml_id::TRACK_ENTRY, &bad_te_payload),
    );
    seg.extend(vec![0u8; 128]); // trailing bytes so EOF is not hit first
    let mkv = wrap_mkv(&seg);
    let err = list_tracks(Cursor::new(&mkv)).unwrap_err();
    assert!(matches!(err, MkvError::MalformedEbml(_)), "{err:?}");

    // 2. SimpleBlock declaring size larger than Cluster end
    let mut te = elem_uint(ebml_id::TRACK_NUMBER, 1);
    te.extend(elem_uint(ebml_id::TRACK_TYPE, 17));
    te.extend(elem_str(ebml_id::CODEC_ID, "S_TEXT/UTF8"));
    let mut cl_body = elem_uint(ebml_id::CLUSTER_TIMESTAMP, 0);
    encode_id(ebml_id::SIMPLE_BLOCK, &mut cl_body);
    encode_vint(80, &mut cl_body); // claims 80 bytes
    cl_body.extend_from_slice(&block_payload(1, 0, 0, b"hi"));
    let mut seg2 = elem(ebml_id::TRACKS, &elem(ebml_id::TRACK_ENTRY, &te));
    seg2.extend(elem(ebml_id::CLUSTER, &cl_body));
    seg2.extend(vec![0u8; 128]);
    let mkv2 = wrap_mkv(&seg2);
    let err2 = extract_tracks(Cursor::new(&mkv2), &[1], None, |_, _| {}).unwrap_err();
    assert!(matches!(err2, MkvError::MalformedEbml(_)), "{err2:?}");

    // 3. Block inside BlockGroup declaring size larger than BlockGroup end
    let mut bg_body = Vec::new();
    encode_id(ebml_id::BLOCK, &mut bg_body);
    encode_vint(80, &mut bg_body);
    bg_body.extend_from_slice(&block_payload(1, 0, 0, b"hi"));
    let mut cl_body3 = elem_uint(ebml_id::CLUSTER_TIMESTAMP, 0);
    cl_body3.extend(elem(ebml_id::BLOCK_GROUP, &bg_body));
    let mut seg3 = elem(ebml_id::TRACKS, &elem(ebml_id::TRACK_ENTRY, &te));
    seg3.extend(elem(ebml_id::CLUSTER, &cl_body3));
    seg3.extend(vec![0u8; 128]);
    let mkv3 = wrap_mkv(&seg3);
    let err3 = extract_tracks(Cursor::new(&mkv3), &[1], None, |_, _| {}).unwrap_err();
    assert!(matches!(err3, MkvError::MalformedEbml(_)), "{err3:?}");
}

#[test]
fn unknown_content_encoding_type_is_never_silently_dropped() {
    let mut te = elem_uint(ebml_id::TRACK_NUMBER, 1);
    te.extend(elem_uint(ebml_id::TRACK_TYPE, 17));
    te.extend(elem_str(ebml_id::CODEC_ID, "S_TEXT/UTF8"));
    let ce = elem(
        ebml_id::CONTENT_ENCODING,
        &elem_uint(ebml_id::CONTENT_ENCODING_TYPE, 2),
    );
    te.extend(elem(ebml_id::CONTENT_ENCODINGS, &ce));

    let mut cl = elem_uint(ebml_id::CLUSTER_TIMESTAMP, 0);
    cl.extend(elem(
        ebml_id::SIMPLE_BLOCK,
        &block_payload(1, 0, 0, b"Hello"),
    ));
    let mut seg = elem(ebml_id::TRACKS, &elem(ebml_id::TRACK_ENTRY, &te));
    seg.extend(elem(ebml_id::CLUSTER, &cl));
    let mkv = wrap_mkv(&seg);

    let err = extract_tracks(Cursor::new(&mkv), &[1], None, |_, _| {}).unwrap_err();
    assert!(matches!(err, MkvError::InvalidFormat(_)), "{err:?}");
}

#[test]
fn laced_block_duration_takes_precedence_over_default_duration() {
    let mut te = elem_uint(ebml_id::TRACK_NUMBER, 1);
    te.extend(elem_uint(ebml_id::TRACK_TYPE, 17));
    te.extend(elem_str(ebml_id::CODEC_ID, "S_TEXT/UTF8"));
    // DefaultDuration = 5s, but BlockGroup specifies BlockDuration = 2s for 2 laced frames (1s each).
    te.extend(elem_uint(ebml_id::DEFAULT_DURATION, 5_000_000_000));

    let mut laced = vec![1u8, 1];
    laced.extend_from_slice(b"AB");
    let mut bg = elem(ebml_id::BLOCK, &block_payload(1, 0, 0x02, &laced));
    bg.extend(elem_uint(ebml_id::BLOCK_DURATION, 2000));

    let mut cl = elem_uint(ebml_id::CLUSTER_TIMESTAMP, 0);
    cl.extend(elem(ebml_id::BLOCK_GROUP, &bg));

    let mut seg = elem(
        ebml_id::INFO,
        &elem_uint(ebml_id::TIMESTAMP_SCALE, 1_000_000),
    );
    seg.extend(elem(ebml_id::TRACKS, &elem(ebml_id::TRACK_ENTRY, &te)));
    seg.extend(elem(ebml_id::CLUSTER, &cl));
    let mkv = wrap_mkv(&seg);

    let extracted = extract_tracks(Cursor::new(&mkv), &[1], None, |_, _| {}).expect("extract");
    let evs: Vec<_> = extracted[&1].script.events().collect();
    assert_eq!(evs.len(), 2);
    assert_eq!(evs[0].start(), AssTime::from_cs(0));
    assert_eq!(evs[0].end(), AssTime::from_cs(100));
    assert_eq!(evs[1].start(), AssTime::from_cs(100));
    assert_eq!(evs[1].end(), AssTime::from_cs(200));
}

#[test]
fn overflowing_timestamp_warns_and_empty_selection_returns_empty_map() {
    let mut te = elem_uint(ebml_id::TRACK_NUMBER, 1);
    te.extend(elem_uint(ebml_id::TRACK_TYPE, 17));
    te.extend(elem_str(ebml_id::CODEC_ID, "S_TEXT/UTF8"));

    let mut cl = elem_uint(ebml_id::CLUSTER_TIMESTAMP, u64::MAX - 5);
    cl.extend(elem(
        ebml_id::SIMPLE_BLOCK,
        &block_payload(1, 100, 0, b"Overflow"),
    ));

    let mut seg = elem(
        ebml_id::INFO,
        &elem_uint(ebml_id::TIMESTAMP_SCALE, 1_000_000),
    );
    seg.extend(elem(ebml_id::TRACKS, &elem(ebml_id::TRACK_ENTRY, &te)));
    seg.extend(elem(ebml_id::CLUSTER, &cl));
    let mkv = wrap_mkv(&seg);

    let empty = extract_tracks(Cursor::new(&mkv), &[], None, |_, _| {}).expect("empty selection");
    assert!(empty.is_empty());

    let extracted = extract_tracks(Cursor::new(&mkv), &[1], None, |_, _| {}).expect("extract");
    assert!(
        extracted[&1]
            .warnings
            .iter()
            .any(|w| w.contains("overflowing timestamps")),
        "{:?}",
        extracted[&1].warnings
    );
}

#[test]
fn preview_fallback_after_late_cues_preserves_chronological_order() {
    let mut te = elem_uint(ebml_id::TRACK_NUMBER, 1);
    te.extend(elem_uint(ebml_id::TRACK_TYPE, 17));
    te.extend(elem_str(ebml_id::CODEC_ID, "S_TEXT/UTF8"));
    let tracks_el = elem(ebml_id::TRACKS, &elem(ebml_id::TRACK_ENTRY, &te));

    let mut cl1_body = elem_uint(ebml_id::CLUSTER_TIMESTAMP, 0);
    cl1_body.extend(elem(
        ebml_id::SIMPLE_BLOCK,
        &block_payload(1, 0, 0, b"Earlier uncued"),
    ));
    let cl1 = elem(ebml_id::CLUSTER, &cl1_body);

    let mut cl2_body = elem_uint(ebml_id::CLUSTER_TIMESTAMP, 5000);
    cl2_body.extend(elem(
        ebml_id::SIMPLE_BLOCK,
        &block_payload(1, 0, 0, b"Later cued"),
    ));
    let cl2 = elem(ebml_id::CLUSTER, &cl2_body);

    // Put Cues BEFORE Cluster 1 pointing ONLY to Cluster 2, so preview visits Cluster 2 first and
    // falls back to sequential scan for Cluster 1.
    let cl2_rel_without_cues = tracks_el.len() as u64 + cl1.len() as u64;
    let mut dummy_ctp = elem_uint(ebml_id::CUE_TRACK, 1);
    encode_id(ebml_id::CUE_CLUSTER_POSITION, &mut dummy_ctp);
    encode_vint(4, &mut dummy_ctp);
    dummy_ctp.extend_from_slice(&0u32.to_be_bytes());
    let cues_len = elem(
        ebml_id::CUES,
        &elem(
            ebml_id::CUE_POINT,
            &elem(ebml_id::CUE_TRACK_POSITIONS, &dummy_ctp),
        ),
    )
    .len() as u64;

    let mut real_ctp = elem_uint(ebml_id::CUE_TRACK, 1);
    encode_id(ebml_id::CUE_CLUSTER_POSITION, &mut real_ctp);
    encode_vint(4, &mut real_ctp);
    real_ctp.extend_from_slice(
        &u32::try_from(cl2_rel_without_cues + cues_len)
            .expect("u32")
            .to_be_bytes(),
    );
    let cues_el = elem(
        ebml_id::CUES,
        &elem(
            ebml_id::CUE_POINT,
            &elem(ebml_id::CUE_TRACK_POSITIONS, &real_ctp),
        ),
    );

    let mut seg = Vec::new();
    seg.extend(&cues_el);
    seg.extend(&tracks_el);
    seg.extend(&cl1);
    seg.extend(&cl2);
    let mkv = wrap_mkv(&seg);

    let preview = preview_track(Cursor::new(&mkv), 1, 2, None).expect("preview");
    let texts: Vec<_> = preview
        .script
        .events()
        .map(ass_core::AssEvent::text)
        .collect();
    assert_eq!(texts, vec!["Earlier uncued", "Later cued"]);
}

#[test]
fn rejects_laced_zlib_amplification_beyond_block_limit() {
    let mut comp = elem_uint(ebml_id::CONTENT_COMP_ALGO, 0);
    let mut enc = elem_uint(ebml_id::CONTENT_ENCODING_ORDER, 0);
    enc.extend(elem_uint(ebml_id::CONTENT_ENCODING_SCOPE, 1));
    enc.extend(elem_uint(ebml_id::CONTENT_ENCODING_TYPE, 0));
    enc.extend(elem(ebml_id::CONTENT_COMPRESSION, &comp));
    comp.clear();

    let mut te = elem_uint(ebml_id::TRACK_NUMBER, 1);
    te.extend(elem_uint(ebml_id::TRACK_TYPE, 17));
    te.extend(elem_str(ebml_id::CODEC_ID, "S_TEXT/UTF8"));
    te.extend(elem(
        ebml_id::CONTENT_ENCODINGS,
        &elem(ebml_id::CONTENT_ENCODING, &enc),
    ));
    let tracks_el = elem(ebml_id::TRACKS, &elem(ebml_id::TRACK_ENTRY, &te));

    // Compress 8 MiB of zeros per laced frame; 9 frames x 8 MiB = 72 MiB > 64 MiB per-block cap.
    let zeros = vec![b'A'; 8 * 1024 * 1024];
    let mut z = ZlibEncoder::new(Vec::new(), Compression::fast());
    z.write_all(&zeros).expect("write zlib bomb frame");
    let compressed = z.finish().expect("finish zlib bomb frame");

    let frame_count = 9u8;
    let mut block_data = Vec::with_capacity(1 + compressed.len() * usize::from(frame_count));
    block_data.push(frame_count - 1);
    for _ in 0..frame_count {
        block_data.extend_from_slice(&compressed);
    }
    // Fixed-size lacing: flags bit 1..=2 = 2 -> (2 << 1) = 0x04.
    let mut cl_body = elem_uint(ebml_id::CLUSTER_TIMESTAMP, 0);
    cl_body.extend(elem(
        ebml_id::SIMPLE_BLOCK,
        &block_payload(1, 0, 0x04, &block_data),
    ));
    let mut seg = Vec::new();
    seg.extend(&tracks_el);
    seg.extend(elem(ebml_id::CLUSTER, &cl_body));
    let mkv = wrap_mkv(&seg);

    let err = extract_tracks(Cursor::new(&mkv), &[1], None, |_, _| {})
        .expect_err("laced zlib amplification bomb must be rejected");
    assert!(matches!(err, MkvError::InvalidFormat(_)), "got {err:?}");
}

#[test]
fn rejects_chained_header_stripping_amplification() {
    // 10 chained HeaderStripping entries of 600 KiB each with zlib frame -> > 64 MiB total, OR > 1 MiB prefix.
    let prefix = vec![b'X'; 600 * 1024];
    let mut encodings_body = Vec::new();
    for order in 0..11u64 {
        let mut comp = elem_uint(ebml_id::CONTENT_COMP_ALGO, 3);
        comp.extend(elem(ebml_id::CONTENT_COMP_SETTINGS, &prefix));
        let mut enc = elem_uint(ebml_id::CONTENT_ENCODING_ORDER, order);
        enc.extend(elem_uint(ebml_id::CONTENT_ENCODING_SCOPE, 1));
        enc.extend(elem_uint(ebml_id::CONTENT_ENCODING_TYPE, 0));
        enc.extend(elem(ebml_id::CONTENT_COMPRESSION, &comp));
        encodings_body.extend(elem(ebml_id::CONTENT_ENCODING, &enc));
    }

    // Wait: 11 * 600 KiB = 6.6 MiB < 64 MiB! Lace 11 frames in one block -> 11 * 6.6 MiB > 64 MiB,
    // AND let's test an oversized ContentCompSettings > 1 MiB as well!
    let mut te = elem_uint(ebml_id::TRACK_NUMBER, 1);
    te.extend(elem_uint(ebml_id::TRACK_TYPE, 17));
    te.extend(elem_str(ebml_id::CODEC_ID, "S_TEXT/UTF8"));
    te.extend(elem(ebml_id::CONTENT_ENCODINGS, &encodings_body));
    let tracks_el = elem(ebml_id::TRACKS, &elem(ebml_id::TRACK_ENTRY, &te));

    // Fixed-size lace of 11 x 1-byte frames: 11 * ~6.6 MiB = ~72.6 MiB > 64 MiB block limit.
    let mut laced = vec![10u8];
    laced.extend_from_slice(&[b'!'; 11]);
    let mut cl_body = elem_uint(ebml_id::CLUSTER_TIMESTAMP, 0);
    cl_body.extend(elem(
        ebml_id::SIMPLE_BLOCK,
        &block_payload(1, 0, 0x04, &laced),
    ));
    let mut seg = Vec::new();
    seg.extend(&tracks_el);
    seg.extend(elem(ebml_id::CLUSTER, &cl_body));
    let mkv = wrap_mkv(&seg);

    let err = extract_tracks(Cursor::new(&mkv), &[1], None, |_, _| {})
        .expect_err("chained HeaderStripping amplification in laced block must be rejected");
    assert!(matches!(err, MkvError::InvalidFormat(_)), "got {err:?}");

    // Also test oversized > 1 MiB ContentCompSettings in track metadata.
    let huge_prefix = vec![0u8; 1024 * 1024 + 64];
    let mut comp2 = elem_uint(ebml_id::CONTENT_COMP_ALGO, 3);
    comp2.extend(elem(ebml_id::CONTENT_COMP_SETTINGS, &huge_prefix));
    let mut enc2 = elem_uint(ebml_id::CONTENT_ENCODING_ORDER, 0);
    enc2.extend(elem_uint(ebml_id::CONTENT_ENCODING_SCOPE, 1));
    enc2.extend(elem_uint(ebml_id::CONTENT_ENCODING_TYPE, 0));
    enc2.extend(elem(ebml_id::CONTENT_COMPRESSION, &comp2));
    let mut te2 = elem_uint(ebml_id::TRACK_NUMBER, 1);
    te2.extend(elem_uint(ebml_id::TRACK_TYPE, 17));
    te2.extend(elem_str(ebml_id::CODEC_ID, "S_TEXT/UTF8"));
    te2.extend(elem(
        ebml_id::CONTENT_ENCODINGS,
        &elem(ebml_id::CONTENT_ENCODING, &enc2),
    ));
    let mkv2 = wrap_mkv(&elem(ebml_id::TRACKS, &elem(ebml_id::TRACK_ENTRY, &te2)));
    let err2 = list_tracks(Cursor::new(&mkv2))
        .expect_err("oversized HeaderStripping ContentCompSettings must be rejected");
    assert!(matches!(err2, MkvError::InvalidFormat(_)), "got {err2:?}");
}

#[test]
fn media_15_encrypted_default_track_records_encoding_and_rejects_extraction() {
    let mut enc = elem_uint(ebml_id::CONTENT_ENCODING_ORDER, 0);
    enc.extend(elem_uint(ebml_id::CONTENT_ENCODING_SCOPE, 1));
    enc.extend(elem_uint(ebml_id::CONTENT_ENCODING_TYPE, 1));
    let mut te1 = elem_uint(ebml_id::TRACK_NUMBER, 1);
    te1.extend(elem_uint(ebml_id::TRACK_TYPE, 17));
    te1.extend(elem_uint(ebml_id::FLAG_DEFAULT, 1));
    te1.extend(elem_str(ebml_id::CODEC_ID, "S_TEXT/ASS"));
    te1.extend(elem(
        ebml_id::CONTENT_ENCODINGS,
        &elem(ebml_id::CONTENT_ENCODING, &enc),
    ));

    let mut te2 = elem_uint(ebml_id::TRACK_NUMBER, 2);
    te2.extend(elem_uint(ebml_id::TRACK_TYPE, 17));
    te2.extend(elem_uint(ebml_id::FLAG_DEFAULT, 0));
    te2.extend(elem_str(ebml_id::CODEC_ID, "S_TEXT/UTF8"));

    let mut tracks_body = elem(ebml_id::TRACK_ENTRY, &te1);
    tracks_body.extend(elem(ebml_id::TRACK_ENTRY, &te2));
    let mkv = wrap_mkv(&elem(ebml_id::TRACKS, &tracks_body));

    let tracks = list_tracks(Cursor::new(&mkv)).expect("list tracks");
    assert_eq!(tracks.len(), 2);
    assert!(tracks[0].is_default);
    assert!(
        !tracks[0].encodings.is_empty(),
        "encrypted track must preserve an encoding entry in TrackInfo::encodings"
    );
    assert_eq!(
        tracks[1].encodings,
        [] as [mkv_subs::ContentEncodingInfo; 0]
    );

    let err = extract_tracks(Cursor::new(&mkv), &[1], None, |_, _| {})
        .expect_err("encrypted track extraction must be rejected");
    assert!(matches!(err, MkvError::InvalidFormat(_)), "got {err:?}");
}
