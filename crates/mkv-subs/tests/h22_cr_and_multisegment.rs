use mkv_subs::ebml::id;
use mkv_subs::{extract_tracks, preview_track};
use std::io::Cursor;

const EBML_DOC_TYPE_ID: u32 = 0x4282;
const CUE_TIME_ID: u32 = 0xB3;

fn encode_id(element_id: u32, out: &mut Vec<u8>) {
    if element_id <= 0xFF {
        out.push(u8::try_from(element_id).expect("id <= 0xFF"));
    } else if element_id <= 0xFFFF {
        out.extend_from_slice(
            &u16::try_from(element_id)
                .expect("id <= 0xFFFF")
                .to_be_bytes(),
        );
    } else if element_id <= 0x00FF_FFFF {
        let b = element_id.to_be_bytes();
        out.extend_from_slice(&b[1..]);
    } else {
        out.extend_from_slice(&element_id.to_be_bytes());
    }
}

fn encode_vint(val: u64, out: &mut Vec<u8>) {
    if val < 0x7F {
        out.push(u8::try_from(val).expect("val < 0x7F") | 0x80);
    } else if val < 0x3FFF {
        let v = u16::try_from(val).expect("val < 0x3FFF") | 0x4000;
        out.extend_from_slice(&v.to_be_bytes());
    } else {
        let v = u32::try_from(val).expect("val fits 4-byte vint") | 0x1000_0000;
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

fn ebml_header() -> Vec<u8> {
    let mut hdr = Vec::new();
    hdr.extend_from_slice(&elem_str(EBML_DOC_TYPE_ID, "matroska"));
    elem(id::EBML, &hdr)
}

fn build_block_payload(track_num: u64, rel_ts: i16, flags: u8, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + data.len());
    encode_vint(track_num, &mut out);
    out.extend_from_slice(&rel_ts.to_be_bytes());
    out.push(flags);
    out.extend_from_slice(data);
    out
}

fn build_subtitle_cluster(
    cluster_ts_ms: u64,
    track_num: u64,
    dur_ms: u64,
    payload: &[u8],
) -> Vec<u8> {
    let mut block_group = Vec::new();
    block_group.extend_from_slice(&elem(
        id::BLOCK,
        &build_block_payload(track_num, 0, 0, payload),
    ));
    block_group.extend_from_slice(&elem_uint(id::BLOCK_DURATION, dur_ms));

    let mut cluster_body = Vec::new();
    cluster_body.extend_from_slice(&elem_uint(id::CLUSTER_TIMESTAMP, cluster_ts_ms));
    cluster_body.extend_from_slice(&elem(id::BLOCK_GROUP, &block_group));
    elem(id::CLUSTER, &cluster_body)
}

#[test]
fn h22_2_mkv_parse_ssa_codec_private_handles_cr_only_lines() {
    let cr_only_ssa_priv = "[Script Info]\rTitle: CR Test\rScriptType: v4.00\r\r[V4 Styles]\rFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, TertiaryColour, BackColour, Bold, Italic, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, AlphaLevel, Encoding\rStyle: CustomCR, TestFont, 24, 16777215, 65535, 0, 0, 0, 0, 1, 2, 1, 2, 10, 10, 10, 0, 1\r\r[Events]\rFormat: Marked, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\r";

    let mut info = Vec::new();
    info.extend_from_slice(&elem_uint(id::TIMESTAMP_SCALE, 1_000_000));

    let mut track_entry = Vec::new();
    track_entry.extend_from_slice(&elem_uint(id::TRACK_NUMBER, 1));
    track_entry.extend_from_slice(&elem_uint(id::TRACK_TYPE, 0x11));
    track_entry.extend_from_slice(&elem_str(id::CODEC_ID, "S_TEXT/SSA"));
    track_entry.extend_from_slice(&elem(id::CODEC_PRIVATE, cr_only_ssa_priv.as_bytes()));
    let tracks = elem(id::TRACKS, &elem(id::TRACK_ENTRY, &track_entry));

    let cluster = build_subtitle_cluster(1000, 1, 1500, b"1,0,CustomCR,,0,0,0,,Hello CR");

    let mut seg_body = Vec::new();
    seg_body.extend_from_slice(&elem(id::INFO, &info));
    seg_body.extend_from_slice(&tracks);
    seg_body.extend_from_slice(&cluster);

    let mut mkv = ebml_header();
    mkv.extend_from_slice(&elem(id::SEGMENT, &seg_body));

    let extracted = extract_tracks(Cursor::new(&mkv), &[1], None, |_, _| {}).expect("extract");
    let track = &extracted[&1];
    assert!(
        track.script.styles().any(|s| s.name() == "CustomCR"),
        "CR-only SSA CodecPrivate lost [V4 Styles]: {:?}",
        track
            .script
            .styles()
            .map(ass_core::model::AssStyle::name)
            .collect::<Vec<_>>()
    );
    assert_eq!(
        track.script.script_info().and_then(|s| s.get("Title")),
        Some("CR Test"),
        "CR-only SSA CodecPrivate lost [Script Info]"
    );
}

fn build_segment(
    lines: &[&[u8]],
    start: u64,
    scale: u64,
    indexed: bool,
    video_first: bool,
) -> Vec<u8> {
    let mut body = elem(id::INFO, &elem_uint(id::TIMESTAMP_SCALE, scale));
    let track = |number, kind, codec| {
        let mut entry = elem_uint(id::TRACK_NUMBER, number);
        entry.extend(elem_uint(id::TRACK_TYPE, kind));
        entry.extend(elem_str(id::CODEC_ID, codec));
        elem(id::TRACK_ENTRY, &entry)
    };
    let mut tracks = track(1, 0x11, "S_TEXT/UTF8");
    tracks.extend(track(2, 1, "V_VP9"));
    body.extend(elem(id::TRACKS, &tracks));
    if video_first {
        body.extend(build_subtitle_cluster(0, 2, 40, b"video"));
    }

    let make_clusters = |mut offset: u64| {
        let mut cues = Vec::new();
        let mut clusters = Vec::new();
        let mut timestamp = start;
        for line in lines {
            if indexed {
                let mut pos = elem_uint(id::CUE_TRACK, 1);
                pos.extend(elem_uint(id::CUE_CLUSTER_POSITION, offset));
                let mut point = elem_uint(CUE_TIME_ID, timestamp);
                point.extend(elem(id::CUE_TRACK_POSITIONS, &pos));
                cues.extend(elem(id::CUE_POINT, &point));
            }
            let cluster = build_subtitle_cluster(timestamp, 1, 1000, line);
            offset += cluster.len() as u64;
            clusters.extend(cluster);
            timestamp += 1000;
        }
        (if indexed { elem(id::CUES, &cues) } else { cues }, clusters)
    };
    // Cues precede the clusters; include their own encoded length in the offsets.
    let mut first = body.len() as u64;
    let clusters = loop {
        let (cues, clusters) = make_clusters(first);
        let next = (body.len() + cues.len()) as u64;
        if first == next {
            body.extend(cues);
            break clusters;
        }
        first = next;
    };
    body.extend(clusters);
    elem(id::SEGMENT, &body)
}

#[test]
fn h22_4_mkv_preview_track_multisegment_cues_no_false_error() {
    let mut mkv = ebml_header();
    mkv.extend(build_segment(&[b"Seg1 Line"], 1000, 1_000_000, true, false));
    mkv.extend(build_segment(&[b"Seg2 Line"], 5000, 1_000_000, true, false));

    let preview = preview_track(Cursor::new(&mkv), 1, 5, None).expect("preview multisegment");
    assert!(
        preview.warnings.is_empty(),
        "unexpected Cues warning on valid two-segment MKV: {:?}",
        preview.warnings
    );
    let texts: Vec<_> = preview
        .script
        .events()
        .map(|e| e.text().to_owned())
        .collect();
    assert_eq!(texts, vec!["Seg1 Line".to_owned(), "Seg2 Line".to_owned()]);
}

#[test]
fn w19_preview_does_not_skip_uncued_segment_when_later_cues_fill_limit() {
    for video_first in [false, true] {
        let mut mkv = ebml_header();
        mkv.extend(build_segment(
            &[b"First"],
            1000,
            1_000_000,
            false,
            video_first,
        ));
        mkv.extend(build_segment(
            &[b"A", b"B", b"C", b"D", b"E"],
            2000,
            2_000_000,
            true,
            false,
        ));
        let full = extract_tracks(Cursor::new(&mkv), &[1], None, |_, _| {}).expect("extract");
        let script = &full[&1].script;
        assert_eq!(script.events().count(), 6);
        for limit in [1, 5] {
            let preview = preview_track(Cursor::new(&mkv), 1, limit, None).expect("preview");
            assert!(preview.warnings.is_empty(), "{:?}", preview.warnings);
            assert!(
                preview
                    .script
                    .events()
                    .map(|e| (e.start(), e.text()))
                    .eq(script.events().take(limit).map(|e| (e.start(), e.text()))),
                "video_first={video_first} limit={limit}"
            );
        }
    }
}
