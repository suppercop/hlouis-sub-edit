//! Synthetic 64-track MKV tests (ASS, SRT, `WebVTT`, zlib, header stripping, lacing,
//! unknown-size clusters, Void/CRC, Cues preview, cancellation, explicit errors)
//! plus the ignored `HLOUIS_MKV_MULTISUB` real-file integration test.

use ass_core::AssTime;
use flate2::Compression;
use flate2::write::ZlibEncoder;
use mkv_subs::ebml::id;
use mkv_subs::{MkvError, SubtitleCodec, TrackType, extract_tracks, list_tracks, preview_track};
use std::io::{Cursor, Write};
use std::sync::atomic::AtomicBool;

// ---------- Tiny EBML Writer for Test Generation ----------

fn encode_id(element_id: u32, out: &mut Vec<u8>) {
    if element_id <= 0xFF {
        out.push(u8::try_from(element_id).expect("element_id <= 0xFF"));
    } else if element_id <= 0xFFFF {
        out.extend_from_slice(
            &u16::try_from(element_id)
                .expect("element_id <= 0xFFFF")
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
    } else if val < 0x001F_FFFF {
        let v = u32::try_from(val).expect("val < 0x1F_FFFF") | 0x0020_0000;
        let b = v.to_be_bytes();
        out.extend_from_slice(&b[1..]);
    } else {
        let v = u32::try_from(val).expect("val fits 4-byte VINT") | 0x1000_0000;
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

fn elem_unknown_size(element_id: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    encode_id(element_id, &mut out);
    out.push(0xFF); // 1-byte unknown size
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

fn zlib_compress(data: &[u8]) -> Vec<u8> {
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
    enc.write_all(data).expect("zlib write");
    enc.finish().expect("zlib finish")
}

fn build_block_payload(track_num: u64, rel_ts: i16, flags: u8, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + data.len());
    encode_vint(track_num, &mut out);
    out.extend_from_slice(&rel_ts.to_be_bytes());
    out.push(flags);
    out.extend_from_slice(data);
    out
}

fn build_xiph_laced(frames: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    out.push(u8::try_from(frames.len() - 1).expect("frame count - 1 fits u8"));
    for f in &frames[..frames.len() - 1] {
        let mut rem = f.len();
        while rem >= 255 {
            out.push(255);
            rem -= 255;
        }
        out.push(u8::try_from(rem).expect("remainder < 255 fits u8"));
    }
    for f in frames {
        out.extend_from_slice(f);
    }
    out
}

fn build_ebml_laced(frames: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    out.push(u8::try_from(frames.len() - 1).expect("frame count - 1 fits u8"));
    encode_vint(frames[0].len() as u64, &mut out);
    let mut prev = i64::try_from(frames[0].len()).expect("frame length fits i64");
    for f in &frames[1..frames.len() - 1] {
        let cur = i64::try_from(f.len()).expect("frame length fits i64");
        let diff = cur - prev;
        // 2-byte signed VINT (bias = 8191)
        let biased = u16::try_from(diff + 8191).expect("biased diff fits 2-byte signed VINT");
        let v = biased | 0x4000;
        out.extend_from_slice(&v.to_be_bytes());
        prev = cur;
    }
    for f in frames {
        out.extend_from_slice(f);
    }
    out
}

const SAMPLE_ASS_HEADER: &str = "\
[Script Info]
Title: MKV Embedded ASS
ScriptType: v4.00+
PlayResX: 1920
PlayResY: 1080

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Segoe UI,48,&H00FFFFFF,&H0000FFFF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,2,1,2,10,10,20,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
";

fn build_tracks_section(strip_prefix: &[u8]) -> Vec<u8> {
    let mut tracks_body = Vec::new();

    // Video track 1
    {
        let mut te = Vec::new();
        te.extend(elem_uint(id::TRACK_NUMBER, 1));
        te.extend(elem_uint(id::TRACK_TYPE, 1));
        te.extend(elem_str(id::CODEC_ID, "V_MPEG4/ISO/AVC"));
        tracks_body.extend(elem(id::TRACK_ENTRY, &te));
    }

    for idx in 0..64u64 {
        let track_num = idx + 2; // 2..=65
        let mut te = Vec::new();
        te.extend(elem_uint(id::TRACK_NUMBER, track_num));
        te.extend(elem_uint(id::TRACK_TYPE, 17));
        te.extend(elem_uint(id::FLAG_DEFAULT, u64::from(idx == 0)));
        te.extend(elem_uint(id::FLAG_FORCED, u64::from(idx == 1)));
        te.extend(elem_str(id::LANGUAGE, "eng"));
        te.extend(elem_str(
            id::LANGUAGE_BCP47,
            if idx % 2 == 0 { "vi-VN" } else { "en-US" },
        ));
        te.extend(elem_str(id::NAME, &format!("Sub Track #{track_num}")));

        match idx % 4 {
            0 => {
                // Plain ASS with CodecPrivate
                te.extend(elem_str(id::CODEC_ID, "S_TEXT/ASS"));
                te.extend(elem(id::CODEC_PRIVATE, SAMPLE_ASS_HEADER.as_bytes()));
            }
            1 => {
                // Plain SRT
                te.extend(elem_str(id::CODEC_ID, "S_TEXT/UTF8"));
            }
            2 => {
                // Zlib-compressed SRT
                te.extend(elem_str(id::CODEC_ID, "S_TEXT/UTF8"));
                let comp = elem(
                    id::CONTENT_COMPRESSION,
                    &elem_uint(id::CONTENT_COMP_ALGO, 0),
                );
                let ce = elem(id::CONTENT_ENCODING, &comp);
                te.extend(elem(id::CONTENT_ENCODINGS, &ce));
            }
            _ => {
                // Header-stripped ASS (prepend "0,0,Default,,0,0,0,,")
                te.extend(elem_str(id::CODEC_ID, "S_TEXT/ASS"));
                te.extend(elem(id::CODEC_PRIVATE, SAMPLE_ASS_HEADER.as_bytes()));
                let mut comp_body = Vec::new();
                comp_body.extend(elem_uint(id::CONTENT_COMP_ALGO, 3));
                comp_body.extend(elem(id::CONTENT_COMP_SETTINGS, strip_prefix));
                let ce = elem(
                    id::CONTENT_ENCODING,
                    &elem(id::CONTENT_COMPRESSION, &comp_body),
                );
                te.extend(elem(id::CONTENT_ENCODINGS, &ce));
            }
        }
        tracks_body.extend(elem(id::TRACK_ENTRY, &te));
    }

    // Track 66: Unsupported PGS
    {
        let mut te = Vec::new();
        te.extend(elem_uint(id::TRACK_NUMBER, 66));
        te.extend(elem_uint(id::TRACK_TYPE, 17));
        te.extend(elem_str(id::CODEC_ID, "S_HDMV/PGS"));
        tracks_body.extend(elem(id::TRACK_ENTRY, &te));
    }
    // Track 67: Empty SRT track
    {
        let mut te = Vec::new();
        te.extend(elem_uint(id::TRACK_NUMBER, 67));
        te.extend(elem_uint(id::TRACK_TYPE, 17));
        te.extend(elem_str(id::CODEC_ID, "S_TEXT/UTF8"));
        tracks_body.extend(elem(id::TRACK_ENTRY, &te));
    }

    elem(id::TRACKS, &tracks_body)
}

fn build_cluster1_element() -> Vec<u8> {
    // Cluster 1 (known size): Video block + blocks for tracks 2..=65.
    // Includes out-of-order ReadOrder on ASS track 2, Xiph lacing on SRT track 3, EBML lacing on track 7.
    let mut cluster1_body = Vec::new();
    cluster1_body.extend(elem_uint(id::CLUSTER_TIMESTAMP, 1000));
    // Dummy 16 KiB video SimpleBlock (must be skipped without reading payload)
    let dummy_video = vec![0xAAu8; 16 * 1024];
    cluster1_body.extend(elem(
        id::SIMPLE_BLOCK,
        &build_block_payload(1, 0, 0x80, &dummy_video),
    ));

    for idx in 0..64u64 {
        let track_num = idx + 2;
        match idx % 4 {
            0 => {
                // Emit ReadOrder 2 first, then ReadOrder 1 to test ReadOrder sorting!
                let p2 = format!("2,0,Default,,0,0,0,,Second T{track_num}");
                let p1 = format!("1,0,Default,,0,0,0,,First T{track_num}");
                let mut bg2 = elem(
                    id::BLOCK,
                    &build_block_payload(track_num, 500, 0, p2.as_bytes()),
                );
                bg2.extend(elem_uint(id::BLOCK_DURATION, 1500));
                cluster1_body.extend(elem(id::BLOCK_GROUP, &bg2));

                let mut bg1 = elem(
                    id::BLOCK,
                    &build_block_payload(track_num, 0, 0, p1.as_bytes()),
                );
                bg1.extend(elem_uint(id::BLOCK_DURATION, 1000));
                cluster1_body.extend(elem(id::BLOCK_GROUP, &bg1));
            }
            1 => {
                if track_num == 3 {
                    // Xiph-laced 2 SRT frames in one SimpleBlock (missing duration -> filled by next)
                    let f1 = b"<i>Laced Xiph 1</i>";
                    let f2 = b"<b>Laced Xiph 2</b>";
                    let laced = build_xiph_laced(&[f1, f2]);
                    cluster1_body.extend(elem(
                        id::SIMPLE_BLOCK,
                        &build_block_payload(track_num, 0, 0x02, &laced),
                    ));
                } else if track_num == 7 {
                    // EBML-laced 2 SRT frames
                    let f1 = b"EBML Laced A";
                    let f2 = b"EBML Laced B longer";
                    let laced = build_ebml_laced(&[f1, f2]);
                    cluster1_body.extend(elem(
                        id::SIMPLE_BLOCK,
                        &build_block_payload(track_num, 0, 0x06, &laced),
                    ));
                } else {
                    let text = format!("<i>SRT line T{track_num}</i>");
                    let mut bg = elem(
                        id::BLOCK,
                        &build_block_payload(track_num, 0, 0, text.as_bytes()),
                    );
                    bg.extend(elem_uint(id::BLOCK_DURATION, 2000));
                    cluster1_body.extend(elem(id::BLOCK_GROUP, &bg));
                }
            }
            2 => {
                // Zlib-compressed SRT
                let raw = format!("Zlib compressed T{track_num}");
                let compressed = zlib_compress(raw.as_bytes());
                let mut bg = elem(
                    id::BLOCK,
                    &build_block_payload(track_num, 0, 0, &compressed),
                );
                bg.extend(elem_uint(id::BLOCK_DURATION, 1800));
                cluster1_body.extend(elem(id::BLOCK_GROUP, &bg));
            }
            _ => {
                // Header-stripped ASS (stripped "0,0,Default,,0,0,0,,")
                let suffix = format!("Stripped ASS T{track_num}");
                let mut bg = elem(
                    id::BLOCK,
                    &build_block_payload(track_num, 0, 0, suffix.as_bytes()),
                );
                bg.extend(elem_uint(id::BLOCK_DURATION, 2500));
                cluster1_body.extend(elem(id::BLOCK_GROUP, &bg));
            }
        }
    }
    elem(id::CLUSTER, &cluster1_body)
}

fn build_64_track_synthetic_mkv() -> Vec<u8> {
    // Track 1: Video (dummy blocks to skip)
    // Tracks 2..=65: 64 subtitle tracks (ASS, SRT, WebVTT, zlib, header-stripped, laced)
    // Track 66: Unsupported S_HDMV/PGS image subtitle
    // Track 67: Empty SRT subtitle track (0 blocks -> explicit EmptyTrack error)
    let strip_prefix = b"0,0,Default,,0,0,0,,";
    let info_el = elem(id::INFO, &elem_uint(id::TIMESTAMP_SCALE, 1_000_000));
    let tracks_el = build_tracks_section(strip_prefix);
    let void_el = elem(id::VOID, &[0u8; 32]);
    let crc_el = elem(id::CRC32, &[0xDE, 0xAD, 0xBE, 0xEF]);
    let cluster1_el = build_cluster1_element();

    // Cluster 2: UNKNOWN-SIZE cluster with an extra event on Track 2 (at 10,000 ms)
    let mut cluster2_body = Vec::new();
    cluster2_body.extend(elem_uint(id::CLUSTER_TIMESTAMP, 10_000));
    let p3 = b"3,0,Default,,0,0,0,,Unknown-size cluster line";
    let mut bg3 = elem(id::BLOCK, &build_block_payload(2, 0, 0, p3));
    bg3.extend(elem_uint(id::BLOCK_DURATION, 1000));
    cluster2_body.extend(elem(id::BLOCK_GROUP, &bg3));
    let cluster2_el = elem_unknown_size(id::CLUSTER, &cluster2_body);

    // Build Segment body: CRC + Void + Info + Tracks + Cluster1 + Cluster2 + Cues
    let mut seg_body = Vec::new();
    seg_body.extend(&crc_el);
    seg_body.extend(&void_el);
    seg_body.extend(&info_el);
    seg_body.extend(&tracks_el);

    let cluster1_rel_pos = seg_body.len() as u64;
    seg_body.extend(&cluster1_el);
    let cluster2_rel_pos = seg_body.len() as u64;
    seg_body.extend(&cluster2_el);

    // Add Cues pointing directly to Cluster 1 and Cluster 2 for Track 2
    let mut cues_body = Vec::new();
    for pos in [cluster1_rel_pos, cluster2_rel_pos] {
        let mut ctp = elem_uint(id::CUE_TRACK, 2);
        ctp.extend(elem_uint(id::CUE_CLUSTER_POSITION, pos));
        cues_body.extend(elem(id::CUE_POINT, &elem(id::CUE_TRACK_POSITIONS, &ctp)));
    }
    let cues_pos_rel = seg_body.len() as u64;
    seg_body.extend(elem(id::CUES, &cues_body));

    // Build a SeekHead pointing to Cues with exact offset adjustment.
    let mut seek_entry = elem_uint(id::SEEK_ID, u64::from(id::CUES));
    let mut seek_pos_placeholder = Vec::new();
    encode_id(id::SEEK_POSITION, &mut seek_pos_placeholder);
    encode_vint(4, &mut seek_pos_placeholder);
    seek_pos_placeholder.extend_from_slice(&0u32.to_be_bytes());
    seek_entry.extend(&seek_pos_placeholder);
    let seek_head_dummy = elem(id::SEEK_HEAD, &elem(id::SEEK, &seek_entry));
    let sh_len = seek_head_dummy.len() as u64;

    // Rebuild Cues with shifted cluster offsets (+sh_len)
    let mut real_cues_body = Vec::new();
    for pos in [cluster1_rel_pos + sh_len, cluster2_rel_pos + sh_len] {
        let mut ctp = elem_uint(id::CUE_TRACK, 2);
        ctp.extend(elem_uint(id::CUE_CLUSTER_POSITION, pos));
        real_cues_body.extend(elem(id::CUE_POINT, &elem(id::CUE_TRACK_POSITIONS, &ctp)));
    }
    let real_cues_el = elem(id::CUES, &real_cues_body);

    // Rebuild SeekHead with exact Cues offset (cues_pos_rel + sh_len)
    let mut real_seek_entry = elem_uint(id::SEEK_ID, u64::from(id::CUES));
    encode_id(id::SEEK_POSITION, &mut real_seek_entry);
    encode_vint(4, &mut real_seek_entry);
    real_seek_entry.extend_from_slice(
        &u32::try_from(cues_pos_rel + sh_len)
            .expect("cues offset fits u32")
            .to_be_bytes(),
    );
    let real_seek_head = elem(id::SEEK_HEAD, &elem(id::SEEK, &real_seek_entry));
    assert_eq!(real_seek_head.len() as u64, sh_len);

    // Assemble final Segment body
    let mut final_seg = Vec::new();
    final_seg.extend(&real_seek_head);
    final_seg.extend(&crc_el);
    final_seg.extend(&void_el);
    final_seg.extend(&info_el);
    final_seg.extend(&tracks_el);
    final_seg.extend(&cluster1_el);
    final_seg.extend(&cluster2_el);
    final_seg.extend(&real_cues_el);

    let mut file = Vec::new();
    file.extend(elem(id::EBML, &elem_str(0x4282, "matroska")));
    file.extend(elem(id::SEGMENT, &final_seg));
    file
}

#[test]
fn lists_and_extracts_all_64_subtitle_tracks_with_compression_lacing_and_unknown_cluster() {
    let mkv = build_64_track_synthetic_mkv();
    let tracks = list_tracks(Cursor::new(&mkv)).expect("list tracks");
    assert_eq!(tracks.len(), 67, "1 video + 64 subs + 1 PGS + 1 empty SRT");
    assert_eq!(tracks[0].track_type, TrackType::Video);
    assert_eq!(tracks[1].display_language(), Some("vi-VN"));
    assert!(tracks[1].is_default);
    assert!(tracks[2].is_forced);
    assert_eq!(
        tracks[65].subtitle_codec,
        SubtitleCodec::UnsupportedImage("S_HDMV/PGS".to_owned())
    );

    // Extract all 64 populated text subtitle tracks in ONE single pass!
    let target_nums: Vec<u64> = (2..=65).collect();
    let mut progress_calls = 0usize;
    let extracted = extract_tracks(Cursor::new(&mkv), &target_nums, None, |_, _| {
        progress_calls += 1;
    })
    .expect("extract all 64 tracks");
    assert!(progress_calls > 0);
    assert_eq!(extracted.len(), 64);

    // Track 2 (ASS): ReadOrder sorted (1, 2, 3) + unknown-size cluster line included!
    let t2 = &extracted[&2];
    let t2_evs: Vec<_> = t2.script.events().collect();
    assert_eq!(t2_evs.len(), 3);
    assert_eq!(t2_evs[0].text(), "First T2");
    assert_eq!(t2_evs[1].text(), "Second T2");
    assert_eq!(t2_evs[2].text(), "Unknown-size cluster line");
    assert_eq!(t2_evs[2].start(), AssTime::from_cs(1000));

    // Track 3 (Xiph-laced SRT): 2 events (raw SRT cue text; HTML->ASS conversion is in mkv-import)
    let t3_evs: Vec<_> = extracted[&3].script.events().collect();
    assert_eq!(t3_evs.len(), 2);
    assert_eq!(t3_evs[0].text(), "<i>Laced Xiph 1</i>");
    assert_eq!(t3_evs[1].text(), "<b>Laced Xiph 2</b>");

    // Track 7 (EBML-laced SRT): 2 events
    let t7_evs: Vec<_> = extracted[&7].script.events().collect();
    assert_eq!(t7_evs.len(), 2);
    assert_eq!(t7_evs[0].text(), "EBML Laced A");
    assert_eq!(t7_evs[1].text(), "EBML Laced B longer");

    // Track 4 (Zlib-compressed SRT)
    let t4_evs: Vec<_> = extracted[&4].script.events().collect();
    assert_eq!(t4_evs.len(), 1);
    assert_eq!(t4_evs[0].text(), "Zlib compressed T4");

    // Track 5 (Header-stripped ASS)
    let t5_evs: Vec<_> = extracted[&5].script.events().collect();
    assert_eq!(t5_evs.len(), 1);
    assert_eq!(t5_evs[0].text(), "Stripped ASS T5");

    // Track 65 (> 32 track number!)
    let last_evs: Vec<_> = extracted[&65].script.events().collect();
    assert_eq!(last_evs.len(), 1);
    assert_eq!(last_evs[0].text(), "Stripped ASS T65");
}

#[test]
fn preview_cancellation_and_explicit_errors_work() {
    let mkv = build_64_track_synthetic_mkv();

    // Preview first 2 events of Track 2 via Cues without reading Cluster 2.
    let preview = preview_track(Cursor::new(&mkv), 2, 2, None).expect("preview");
    assert_eq!(preview.event_count, 2);

    // Unsupported image subtitle (PGS) returns explicit UnsupportedCodec error.
    let err_pgs = extract_tracks(Cursor::new(&mkv), &[66], None, |_, _| {});
    assert!(matches!(
        err_pgs,
        Err(MkvError::UnsupportedCodec { track: 66, .. })
    ));

    // Empty track returns explicit EmptyTrack error (never silently returns empty script).
    let err_empty = extract_tracks(Cursor::new(&mkv), &[67], None, |_, _| {});
    assert!(matches!(
        err_empty,
        Err(MkvError::EmptyTrack { track: 67, .. })
    ));

    // Cancellation stops immediately.
    let cancel = AtomicBool::new(true);
    let err_cancel = extract_tracks(Cursor::new(&mkv), &[2], Some(&cancel), |_, _| {});
    assert!(matches!(err_cancel, Err(MkvError::Cancelled)));
}

/// Ignored integration test against a real multi-subtitle MKV (`HLOUIS_MKV_MULTISUB`).
/// Run with: `HLOUIS_MKV_MULTISUB=/path/to/episode.mkv cargo test -p mkv-subs -- --ignored`
#[test]
#[ignore = "requires HLOUIS_MKV_MULTISUB pointing to a real multi-subtitle MKV file"]
fn extract_real_multisub_mkv() {
    let path = std::env::var("HLOUIS_MKV_MULTISUB")
        .expect("set HLOUIS_MKV_MULTISUB to a real MKV file path");
    let file = std::fs::File::open(&path).expect("open HLOUIS_MKV_MULTISUB");
    let tracks = list_tracks(file).expect("list tracks");
    assert!(!tracks.is_empty(), "MKV must contain tracks");

    let text_track_nums: Vec<u64> = tracks
        .iter()
        .filter(|t| t.subtitle_codec.is_supported_text())
        .map(|t| t.number)
        .collect();
    assert!(
        !text_track_nums.is_empty(),
        "expected at least one text subtitle track in {path}"
    );

    let file2 = std::fs::File::open(&path).expect("re-open HLOUIS_MKV_MULTISUB");
    let extracted =
        extract_tracks(file2, &text_track_nums, None, |_, _| {}).expect("extract all text tracks");
    assert_eq!(extracted.len(), text_track_nums.len());
    for num in text_track_nums {
        assert!(
            extracted[&num].event_count >= 1,
            "track {num} must have at least 1 event"
        );
    }
}

#[test]
fn g06_chained_unknown_size_segments_and_reused_track_number_header_stripping() {
    // Segment 1 (unknown size): Track 1 ASS with HeaderStripping prefix "0,0,SegOne,,0,0,0,,"
    let mut te1 = elem_uint(id::TRACK_NUMBER, 1);
    te1.extend(elem_uint(id::TRACK_TYPE, 17));
    te1.extend(elem_str(id::CODEC_ID, "S_TEXT/ASS"));
    te1.extend(elem(id::CODEC_PRIVATE, SAMPLE_ASS_HEADER.as_bytes()));
    let mut comp1 = elem_uint(id::CONTENT_COMP_ALGO, 3);
    comp1.extend(elem(id::CONTENT_COMP_SETTINGS, b"0,0,SegOne,,0,0,0,,"));
    te1.extend(elem(
        id::CONTENT_ENCODINGS,
        &elem(id::CONTENT_ENCODING, &elem(id::CONTENT_COMPRESSION, &comp1)),
    ));

    let mut c1_body = elem_uint(id::CLUSTER_TIMESTAMP, 100);
    let mut bg1 = elem(id::BLOCK, &build_block_payload(1, 0, 0, b"FromSeg1"));
    bg1.extend(elem_uint(id::BLOCK_DURATION, 500));
    c1_body.extend(elem(id::BLOCK_GROUP, &bg1));

    let mut seg1_body = elem(id::INFO, &elem_uint(id::TIMESTAMP_SCALE, 1_000_000));
    seg1_body.extend(elem(id::TRACKS, &elem(id::TRACK_ENTRY, &te1)));
    seg1_body.extend(elem_unknown_size(id::CLUSTER, &c1_body));
    let seg1 = elem_unknown_size(id::SEGMENT, &seg1_body);

    // Segment 2 (chained after unknown-size Segment 1): reuses TrackNumber = 1 with DIFFERENT
    // HeaderStripping prefix and a new style SegTwo!
    let s2_header = SAMPLE_ASS_HEADER.replace(
        "Style: Default,",
        "Style: SegTwo,Arial,36,&H00FFFFFF,&H0000FFFF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,2,1,2,10,10,20,1\nStyle: Default,",
    );
    let mut te2 = elem_uint(id::TRACK_NUMBER, 1);
    te2.extend(elem_uint(id::TRACK_TYPE, 17));
    te2.extend(elem_str(id::CODEC_ID, "S_TEXT/ASS"));
    te2.extend(elem(id::CODEC_PRIVATE, s2_header.as_bytes()));
    let mut comp2 = elem_uint(id::CONTENT_COMP_ALGO, 3);
    comp2.extend(elem(id::CONTENT_COMP_SETTINGS, b"0,0,SegTwo,,0,0,0,,"));
    te2.extend(elem(
        id::CONTENT_ENCODINGS,
        &elem(id::CONTENT_ENCODING, &elem(id::CONTENT_COMPRESSION, &comp2)),
    ));

    let mut c2_body = elem_uint(id::CLUSTER_TIMESTAMP, 1000);
    let mut bg2 = elem(id::BLOCK, &build_block_payload(1, 0, 0, b"FromSeg2"));
    bg2.extend(elem_uint(id::BLOCK_DURATION, 500));
    c2_body.extend(elem(id::BLOCK_GROUP, &bg2));

    let mut seg2_body = elem(id::INFO, &elem_uint(id::TIMESTAMP_SCALE, 1_000_000));
    seg2_body.extend(elem(id::TRACKS, &elem(id::TRACK_ENTRY, &te2)));
    seg2_body.extend(elem(id::CLUSTER, &c2_body));
    let seg2 = elem(id::SEGMENT, &seg2_body);

    let mut chained = elem(id::EBML, &elem_str(0x4282, "matroska"));
    chained.extend(&seg1);
    chained.extend(&seg2);

    let extracted = extract_tracks(Cursor::new(&chained), &[1], None, |_, _| {})
        .expect("extract chained unknown-size segments");
    let t1 = &extracted[&1];
    let evs: Vec<_> = t1.script.events().collect();
    assert_eq!(evs.len(), 2);
    assert_eq!(evs[0].style(), "SegOne");
    assert_eq!(evs[0].text(), "FromSeg1");
    assert_eq!(evs[1].style(), "SegTwo");
    assert_eq!(evs[1].text(), "FromSeg2");
    assert!(t1.script.styles().any(|s| s.name() == "SegTwo"));
}

#[test]
fn g07_ssa_codec_private_upgrades_v4_styles_colors_and_alignment() {
    let ssa_priv = "[Script Info]\nScriptType: v4.00\n\n\
        [V4 Styles]\n\
        Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, TertiaryColour, BackColour, Bold, Italic, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, AlphaLevel, Encoding\n\
        Style: Top,Arial,24,16777215,255,65280,0,-1,0,1,2,1,6,10,10,20,0,1\n";

    let mut te = elem_uint(id::TRACK_NUMBER, 1);
    te.extend(elem_uint(id::TRACK_TYPE, 17));
    te.extend(elem_str(id::CODEC_ID, "S_TEXT/SSA"));
    te.extend(elem(id::CODEC_PRIVATE, ssa_priv.as_bytes()));

    let mut c_body = elem_uint(id::CLUSTER_TIMESTAMP, 0);
    let mut bg = elem(
        id::BLOCK,
        &build_block_payload(1, 0, 0, b"1,Marked=0,Top,,0,0,0,,Hello SSA"),
    );
    bg.extend(elem_uint(id::BLOCK_DURATION, 1000));
    c_body.extend(elem(id::BLOCK_GROUP, &bg));

    let mut seg = elem(id::INFO, &elem_uint(id::TIMESTAMP_SCALE, 1_000_000));
    seg.extend(elem(id::TRACKS, &elem(id::TRACK_ENTRY, &te)));
    seg.extend(elem(id::CLUSTER, &c_body));

    let mut mkv = elem(id::EBML, &elem_str(0x4282, "matroska"));
    mkv.extend(elem(id::SEGMENT, &seg));

    let extracted = extract_tracks(Cursor::new(&mkv), &[1], None, |_, _| {}).expect("extract SSA");
    let script = &extracted[&1].script;
    assert_eq!(
        script.script_info().and_then(|s| s.get("ScriptType")),
        Some("v4.00+")
    );
    let top = script.styles().find(|s| s.name() == "Top").expect("Top");
    assert_eq!(top.alignment(), 8, "SSA alignment 6 must map to ASS 8");
    assert_eq!(top.primary_colour(), "&H00FFFFFF");
    assert_eq!(top.outline_colour(), "&H0000FF00");
}

#[test]
fn g14_preview_track_does_not_skip_uncued_cluster_zero() {
    let mut te = elem_uint(id::TRACK_NUMBER, 1);
    te.extend(elem_uint(id::TRACK_TYPE, 17));
    te.extend(elem_str(id::CODEC_ID, "S_TEXT/UTF8"));
    let info_el = elem(id::INFO, &elem_uint(id::TIMESTAMP_SCALE, 1_000_000));
    let tracks_el = elem(id::TRACKS, &elem(id::TRACK_ENTRY, &te));

    // Cluster 0 (t=1s): NOT indexed in Cues!
    let mut c0_body = elem_uint(id::CLUSTER_TIMESTAMP, 1000);
    let mut bg0 = elem(
        id::BLOCK,
        &build_block_payload(1, 0, 0, b"Earliest Cluster 0"),
    );
    bg0.extend(elem_uint(id::BLOCK_DURATION, 500));
    c0_body.extend(elem(id::BLOCK_GROUP, &bg0));
    let cluster0 = elem(id::CLUSTER, &c0_body);

    // Cluster 1 (t=60s): indexed in Cues with 2 lines (>= limit=2)
    let mut c1_body = elem_uint(id::CLUSTER_TIMESTAMP, 60_000);
    for (idx, txt) in [b"Late line 1", b"Late line 2"].iter().enumerate() {
        let mut bg = elem(
            id::BLOCK,
            &build_block_payload(1, i16::try_from(idx * 500).expect("i16"), 0, *txt),
        );
        bg.extend(elem_uint(id::BLOCK_DURATION, 400));
        c1_body.extend(elem(id::BLOCK_GROUP, &bg));
    }
    let cluster1 = elem(id::CLUSTER, &c1_body);

    let c1_rel = (info_el.len() + tracks_el.len() + cluster0.len()) as u64;
    let mut ctp = elem_uint(id::CUE_TRACK, 1);
    ctp.extend(elem_uint(id::CUE_CLUSTER_POSITION, c1_rel));
    let cues_el = elem(
        id::CUES,
        &elem(id::CUE_POINT, &elem(id::CUE_TRACK_POSITIONS, &ctp)),
    );

    let mut seg_body = Vec::new();
    seg_body.extend(&info_el);
    seg_body.extend(&tracks_el);
    seg_body.extend(&cluster0);
    seg_body.extend(&cluster1);
    seg_body.extend(&cues_el);

    let mut mkv = elem(id::EBML, &elem_str(0x4282, "matroska"));
    mkv.extend(elem(id::SEGMENT, &seg_body));

    let preview = preview_track(Cursor::new(&mkv), 1, 2, None).expect("preview");
    let texts: Vec<&str> = preview
        .script
        .events()
        .map(ass_core::AssEvent::text)
        .collect();
    assert_eq!(texts, vec!["Earliest Cluster 0", "Late line 1"]);
}

#[test]
fn preview_track_uses_cues_to_jump_over_uncued_intermediate_clusters() {
    let mut te1 = elem_uint(id::TRACK_NUMBER, 1);
    te1.extend(elem_uint(id::TRACK_TYPE, 17));
    te1.extend(elem_str(id::CODEC_ID, "S_TEXT/UTF8"));
    let mut te2 = elem_uint(id::TRACK_NUMBER, 2);
    te2.extend(elem_uint(id::TRACK_TYPE, 1));
    te2.extend(elem_str(id::CODEC_ID, "V_UNCOMPRESSED"));

    let mut tracks_body = elem(id::TRACK_ENTRY, &te1);
    tracks_body.extend(elem(id::TRACK_ENTRY, &te2));
    let info_el = elem(id::INFO, &elem_uint(id::TIMESTAMP_SCALE, 1_000_000));
    let tracks_el = elem(id::TRACKS, &tracks_body);

    // Cluster 0: only video (track 2) -> 0 lines for track 1.
    let mut c0_body = elem_uint(id::CLUSTER_TIMESTAMP, 0);
    c0_body.extend(elem(
        id::BLOCK_GROUP,
        &elem(id::BLOCK, &build_block_payload(2, 0, 0, b"video")),
    ));
    let cluster0 = elem(id::CLUSTER, &c0_body);

    // Cluster 1 (uncued for track 1): skipped when Cues jump directly to Cluster 2.
    let mut c1_body = elem_uint(id::CLUSTER_TIMESTAMP, 10_000);
    let mut bg1 = elem(
        id::BLOCK,
        &build_block_payload(1, 0, 0, b"Uncued intermediate line"),
    );
    bg1.extend(elem_uint(id::BLOCK_DURATION, 500));
    c1_body.extend(elem(id::BLOCK_GROUP, &bg1));
    let cluster1 = elem(id::CLUSTER, &c1_body);

    // Cluster 2 (cued for track 1): Cues acceleration jumps directly here.
    let mut c2_body = elem_uint(id::CLUSTER_TIMESTAMP, 30_000);
    for (idx, txt) in [b"Cued line 1", b"Cued line 2"].iter().enumerate() {
        let mut bg = elem(
            id::BLOCK,
            &build_block_payload(1, i16::try_from(idx * 500).expect("i16"), 0, *txt),
        );
        bg.extend(elem_uint(id::BLOCK_DURATION, 400));
        c2_body.extend(elem(id::BLOCK_GROUP, &bg));
    }
    let cluster2 = elem(id::CLUSTER, &c2_body);

    let make_seek_head = |cues_rel: u32| {
        let mut entry = elem_uint(id::SEEK_ID, u64::from(id::CUES));
        encode_id(id::SEEK_POSITION, &mut entry);
        encode_vint(4, &mut entry);
        entry.extend_from_slice(&cues_rel.to_be_bytes());
        elem(id::SEEK_HEAD, &elem(id::SEEK, &entry))
    };
    let sh_len = make_seek_head(0).len();

    let c2_rel =
        (sh_len + info_el.len() + tracks_el.len() + cluster0.len() + cluster1.len()) as u64;
    let mut ctp = elem_uint(id::CUE_TRACK, 1);
    ctp.extend(elem_uint(id::CUE_CLUSTER_POSITION, c2_rel));
    let cues_el = elem(
        id::CUES,
        &elem(id::CUE_POINT, &elem(id::CUE_TRACK_POSITIONS, &ctp)),
    );
    let cues_offset_rel = u32::try_from(
        sh_len + info_el.len() + tracks_el.len() + cluster0.len() + cluster1.len() + cluster2.len(),
    )
    .expect("u32");
    let seek_head = make_seek_head(cues_offset_rel);
    assert_eq!(seek_head.len(), sh_len);

    let mut seg_body = Vec::new();
    seg_body.extend(&seek_head);
    seg_body.extend(&info_el);
    seg_body.extend(&tracks_el);
    seg_body.extend(&cluster0);
    seg_body.extend(&cluster1);
    seg_body.extend(&cluster2);
    seg_body.extend(&cues_el);

    let mut mkv = elem(id::EBML, &elem_str(0x4282, "matroska"));
    mkv.extend(elem(id::SEGMENT, &seg_body));

    let preview = preview_track(Cursor::new(&mkv), 1, 2, None).expect("preview");
    let texts: Vec<&str> = preview
        .script
        .events()
        .map(ass_core::AssEvent::text)
        .collect();
    assert_eq!(texts, vec!["Cued line 1", "Cued line 2"]);
}

#[test]
fn preview_track_falls_back_cleanly_on_corrupted_cue_cluster_positions() {
    let mut te = elem_uint(id::TRACK_NUMBER, 1);
    te.extend(elem_uint(id::TRACK_TYPE, 17));
    te.extend(elem_str(id::CODEC_ID, "S_TEXT/UTF8"));
    let info_el = elem(id::INFO, &elem_uint(id::TIMESTAMP_SCALE, 1_000_000));
    let tracks_el = elem(id::TRACKS, &elem(id::TRACK_ENTRY, &te));

    let mut c0_body = elem_uint(id::CLUSTER_TIMESTAMP, 1000);
    let mut bg0 = elem(id::BLOCK, &build_block_payload(1, 0, 0, b"Fallback line 1"));
    bg0.extend(elem_uint(id::BLOCK_DURATION, 500));
    c0_body.extend(elem(id::BLOCK_GROUP, &bg0));
    let mut bg1 = elem(
        id::BLOCK,
        &build_block_payload(1, 500, 0, b"Fallback line 2"),
    );
    bg1.extend(elem_uint(id::BLOCK_DURATION, 500));
    c0_body.extend(elem(id::BLOCK_GROUP, &bg1));
    let cluster0 = elem(id::CLUSTER, &c0_body);

    // Case 1: CueClusterPosition points to non-Cluster element (`Info` at rel offset 0).
    let mut ctp_non_cluster = elem_uint(id::CUE_TRACK, 1);
    ctp_non_cluster.extend(elem_uint(id::CUE_CLUSTER_POSITION, 0));
    let cues_non_cluster = elem(
        id::CUES,
        &elem(
            id::CUE_POINT,
            &elem(id::CUE_TRACK_POSITIONS, &ctp_non_cluster),
        ),
    );
    let mut seg1 = Vec::new();
    seg1.extend(&info_el);
    seg1.extend(&tracks_el);
    seg1.extend(&cues_non_cluster);
    seg1.extend(&cluster0);
    let mut mkv1 = elem(id::EBML, &elem_str(0x4282, "matroska"));
    mkv1.extend(elem(id::SEGMENT, &seg1));

    let prev1 = preview_track(Cursor::new(&mkv1), 1, 2, None).expect("non-cluster cue fallback");
    let texts1: Vec<&str> = prev1
        .script
        .events()
        .map(ass_core::AssEvent::text)
        .collect();
    assert_eq!(texts1, vec!["Fallback line 1", "Fallback line 2"]);
    assert!(
        prev1
            .warnings
            .iter()
            .any(|w| w.contains("falling back to sequential cluster scan")),
        "{:?}",
        prev1.warnings
    );

    // Case 2: CueClusterPosition points into malformed EBML (0x00 invalid VINT byte inside garbage Void).
    let void_garbage = elem(0xEC, &[0x00, 0x00, 0x00, 0x00]);
    // Point right at the 0x00 payload inside `void_garbage` (which is at offset 0 of segment).
    let bad_vint_pos = (void_garbage.len() - 4) as u64;
    let mut ctp_malformed = elem_uint(id::CUE_TRACK, 1);
    ctp_malformed.extend(elem_uint(id::CUE_CLUSTER_POSITION, bad_vint_pos));
    let cues_malformed = elem(
        id::CUES,
        &elem(
            id::CUE_POINT,
            &elem(id::CUE_TRACK_POSITIONS, &ctp_malformed),
        ),
    );
    let mut seg2 = Vec::new();
    seg2.extend(&void_garbage);
    seg2.extend(&info_el);
    seg2.extend(&tracks_el);
    seg2.extend(&cues_malformed);
    seg2.extend(&cluster0);
    let mut mkv2 = elem(id::EBML, &elem_str(0x4282, "matroska"));
    mkv2.extend(elem(id::SEGMENT, &seg2));

    let prev2 = preview_track(Cursor::new(&mkv2), 1, 2, None).expect("malformed cue fallback");
    let texts2: Vec<&str> = prev2
        .script
        .events()
        .map(ass_core::AssEvent::text)
        .collect();
    assert_eq!(texts2, vec!["Fallback line 1", "Fallback line 2"]);
    assert!(
        prev2.warnings.iter().any(|w| w.contains("malformed EBML")),
        "{:?}",
        prev2.warnings
    );
}

#[test]
fn unknown_size_segment_stops_at_first_cluster_and_rejects_unknown_size_metadata_children() {
    // 1. Unknown-size live OBS/FFmpeg-style MKV: list_tracks and preview_track must stop at Cluster 0
    //    without touching garbage/unreadable data inside subsequent Clusters.
    struct GuardReader {
        data: Vec<u8>,
        pos: usize,
        trap_offset: usize,
    }
    impl std::io::Read for GuardReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.pos >= self.trap_offset {
                return Err(std::io::Error::other(
                    "attempted to scan past Cluster 0 in unknown-size Segment",
                ));
            }
            let avail = (self.data.len().min(self.trap_offset)).saturating_sub(self.pos);
            let n = avail.min(buf.len());
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }
    impl std::io::Seek for GuardReader {
        fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
            let new_pos = match pos {
                std::io::SeekFrom::Start(p) => usize::try_from(p).ok(),
                std::io::SeekFrom::End(d) => self
                    .data
                    .len()
                    .checked_add_signed(isize::try_from(d).unwrap_or(isize::MIN)),
                std::io::SeekFrom::Current(d) => self
                    .pos
                    .checked_add_signed(isize::try_from(d).unwrap_or(isize::MIN)),
            };
            let Some(p) = new_pos else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "invalid seek position",
                ));
            };
            self.pos = p;
            Ok(p as u64)
        }
    }

    let mut te = elem_uint(id::TRACK_NUMBER, 1);
    te.extend(elem_uint(id::TRACK_TYPE, 17));
    te.extend(elem_str(id::CODEC_ID, "S_TEXT/UTF8"));
    let info_el = elem(id::INFO, &elem_uint(id::TIMESTAMP_SCALE, 1_000_000));
    let tracks_el = elem(id::TRACKS, &elem(id::TRACK_ENTRY, &te));

    let mut c0_body = elem_uint(id::CLUSTER_TIMESTAMP, 100);
    let mut bg0 = elem(id::BLOCK, &build_block_payload(1, 0, 0, b"Cluster 0 Line"));
    bg0.extend(elem_uint(id::BLOCK_DURATION, 500));
    c0_body.extend(elem(id::BLOCK_GROUP, &bg0));
    let cluster0 = elem(id::CLUSTER, &c0_body);
    let cluster1 = elem(id::CLUSTER, &elem_uint(id::CLUSTER_TIMESTAMP, 2000));

    let mut seg_body = Vec::new();
    seg_body.extend(&info_el);
    seg_body.extend(&tracks_el);
    let cluster0_rel = seg_body.len();
    seg_body.extend(&cluster0);
    let trap_rel = seg_body.len();
    seg_body.extend(&cluster1);

    let mut live_mkv = elem(id::EBML, &elem_str(0x4282, "matroska"));
    live_mkv.extend(&id::SEGMENT.to_be_bytes());
    live_mkv.push(0xFF); // unknown size Segment!
    let header_len = live_mkv.len();
    live_mkv.extend(&seg_body);

    // For list_tracks: must NOT even enter Cluster 0 body (breaks right on Cluster 0 header).
    let tracks = list_tracks(GuardReader {
        data: live_mkv.clone(),
        pos: 0,
        trap_offset: header_len + cluster0_rel + 12,
    })
    .expect("list_tracks stops at Cluster 0");
    assert_eq!(tracks.len(), 1);

    // For preview_track with max_events=1: reads Cluster 0 and stops without touching Cluster 1!
    let prev = preview_track(
        GuardReader {
            data: live_mkv,
            pos: 0,
            trap_offset: header_len + trap_rel + 12,
        },
        1,
        1,
        None,
    )
    .expect("preview_track stops at Cluster 0");
    assert_eq!(prev.script.events().count(), 1);
    assert_eq!(
        prev.script.events().next().unwrap().text(),
        "Cluster 0 Line"
    );

    // 2. Unknown-size child elements in SeekHead / Info / Tracks / Cues must return MalformedEbml.
    let bad_track_entry = elem_unknown_size(id::TRACK_ENTRY, &te);
    let bad_tracks = elem(id::TRACKS, &bad_track_entry);
    let mut bad_seg = info_el;
    bad_seg.extend(&bad_tracks);
    let mut bad_mkv = elem(id::EBML, &elem_str(0x4282, "matroska"));
    bad_mkv.extend(elem(id::SEGMENT, &bad_seg));
    let err = list_tracks(Cursor::new(&bad_mkv)).unwrap_err();
    assert!(
        matches!(err, MkvError::MalformedEbml(_)),
        "expected MalformedEbml, got {err:?}"
    );
}
