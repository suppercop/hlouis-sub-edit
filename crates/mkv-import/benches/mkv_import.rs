use ass_core::AssTime;
use criterion::{Criterion, criterion_group, criterion_main};
use mkv_import::{
    MultiTrackMode, TrackPickerModel, convert_srt_events_to_ass, import_tracks,
    srt_text_to_ass_into,
};
use mkv_subs::ebml::id;
use mkv_subs::{SubtitleCodec, TrackInfo, TrackType};
use std::hint::black_box;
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

fn build_synthetic_srt_mkv() -> Vec<u8> {
    let mut te = elem_uint(id::TRACK_NUMBER, 1);
    te.extend(elem_uint(id::TRACK_TYPE, 17));
    te.extend(elem_str(id::CODEC_ID, "S_TEXT/UTF8"));
    let tracks_el = elem(id::TRACKS, &elem(id::TRACK_ENTRY, &te));

    let line = b"<i>Hello</i> &amp; <b>world</b>\r\n<font color=\"#FFCC00\">Sample SRT line</font>";
    let mut c_body = elem_uint(id::CLUSTER_TIMESTAMP, 0);
    for i in 0..500i16 {
        let mut payload = Vec::with_capacity(8 + line.len());
        encode_vint(1, &mut payload);
        payload.extend_from_slice(&(i * 10).to_be_bytes());
        payload.push(0);
        payload.extend_from_slice(line);
        let mut bg = elem(id::BLOCK, &payload);
        bg.extend(elem_uint(id::BLOCK_DURATION, 500));
        c_body.extend(elem(id::BLOCK_GROUP, &bg));
    }

    let mut seg = elem(id::INFO, &elem_uint(id::TIMESTAMP_SCALE, 1_000_000));
    seg.extend(tracks_el);
    seg.extend(elem(id::CLUSTER, &c_body));

    let mut mkv = elem(id::EBML, &elem_str(0x4282, "matroska"));
    mkv.extend(elem(id::SEGMENT, &seg));
    mkv
}

fn bench_mkv_import(c: &mut Criterion) {
    let tracks: Vec<TrackInfo> = (0..64u64)
        .map(|i| TrackInfo {
            number: i + 1,
            track_type: TrackType::Subtitle,
            codec_id: if i == 0 {
                "S_HDMV/PGS".to_owned()
            } else {
                "S_TEXT/UTF8".to_owned()
            },
            subtitle_codec: if i == 0 {
                SubtitleCodec::UnsupportedImage("S_HDMV/PGS".to_owned())
            } else {
                SubtitleCodec::Srt
            },
            language: Some("vie".to_owned()),
            language_bcp47: None,
            name: Some(format!("Subtitle Track {i}")),
            is_default: i == 1,
            is_forced: false,
            codec_private: None,
            encodings: Vec::new(),
        })
        .collect();

    c.bench_function("mkv_import_build_picker_64_tracks", |b| {
        b.iter(|| {
            let model = TrackPickerModel::from_tracks(black_box(&tracks));
            black_box(model);
        });
    });

    let sample =
        "<i>Hello</i> &amp; <b>world</b>\r\n<font color=\"#FFCC00\">Sample SRT line</font>";
    let mut scratch = String::with_capacity(256);
    c.bench_function("mkv_import_srt_text_to_ass_into", |b| {
        b.iter(|| {
            srt_text_to_ass_into(black_box(sample), &mut scratch);
            black_box(scratch.len());
        });
    });

    let srt_events: Vec<(AssTime, AssTime, &str)> = (0..2_000u32)
        .map(|i| {
            let s = i * 100;
            (AssTime::from_cs(s), AssTime::from_cs(s + 90), sample)
        })
        .collect();

    c.bench_function("mkv_import_convert_2000_srt_to_ass", |b| {
        b.iter(|| {
            let script = convert_srt_events_to_ass(black_box(&srt_events), "Default");
            black_box(script);
        });
    });

    let mkv = build_synthetic_srt_mkv();
    c.bench_function("mkv_import_500_srt_blocks_from_mkv", |b| {
        b.iter(|| {
            let res = import_tracks(
                Cursor::new(black_box(mkv.as_slice())),
                &[1],
                MultiTrackMode::SeparateScripts,
            );
            black_box(res).expect("import_tracks")
        });
    });
}

criterion_group!(benches, bench_mkv_import);
criterion_main!(benches);
