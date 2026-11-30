//! Criterion benchmark suite for `keyframes` hot paths: CFR/VFR conversion,
//! keyframe & timecode parsing/serialization, `FrameTimeMap`, and `classify_timeline_diff`.

use criterion::{Criterion, criterion_group, criterion_main};
use keyframes::{
    FrameTimeMap, TimeType, Timecodes, classify_timeline_diff, parse_keyframes, parse_timecodes,
};
use std::fmt::Write as _;
use std::hint::black_box;

fn bench_keyframes(c: &mut Criterion) {
    let cfr = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
    let vfr_ts: Vec<i64> = (0..200_000i64).map(|f| (f * 1001 + 12) / 24).collect();
    let vfr = Timecodes::from_vfr_ms(vfr_ts).expect("vfr");

    c.bench_function("cfr_convert_200k_frames", |b| {
        b.iter(|| {
            let mut acc = 0u64;
            for f in 0..200_000u32 {
                let cs = cfr.frame_to_time_cs(black_box(f), TimeType::Start);
                acc = acc.wrapping_add(u64::from(cfr.time_cs_to_frame(cs, TimeType::Start)));
            }
            black_box(acc)
        });
    });

    c.bench_function("vfr_convert_200k_frames", |b| {
        b.iter(|| {
            let mut acc = 0u64;
            for f in 0..200_000u32 {
                let cs = vfr.frame_to_time_cs(black_box(f), TimeType::Start);
                acc = acc.wrapping_add(u64::from(vfr.time_cs_to_frame(cs, TimeType::Start)));
            }
            black_box(acc)
        });
    });

    // Parsing & serialization benches
    let mut aeg_kf = String::from("# keyframe format v1\nfps 23.976\n");
    for f in (0..200_000u32).step_by(48) {
        let _ = writeln!(aeg_kf, "{f}");
    }
    c.bench_function("parse_keyframes_aegisub_4k", |b| {
        b.iter(|| black_box(parse_keyframes(black_box(&aeg_kf)).expect("kf")));
    });

    let v2_text = vfr.write_v2(20_000);
    c.bench_function("parse_timecodes_v2_20k", |b| {
        b.iter(|| black_box(parse_timecodes(black_box(&v2_text)).expect("v2")));
    });

    let v1_vfr = Timecodes::from_vfr_ms(
        (0..20_000i64)
            .map(|f| {
                if f < 10_000 {
                    (f * 1001 + 12) / 24
                } else {
                    417_083 + ((f - 10_000) * 1001 + 15) / 30
                }
            })
            .collect(),
    )
    .expect("v1_vfr");
    c.bench_function("write_v1_20k_frames", |b| {
        b.iter(|| black_box(black_box(&v1_vfr).write_v1()));
    });
    c.bench_function("write_v2_20k_frames", |b| {
        b.iter(|| black_box(black_box(&cfr).write_v2(20_000)));
    });

    let kfs_200k: Vec<u32> = (0..200_000u32).step_by(240).collect();
    c.bench_function("frame_time_map_from_timecodes_200k", |b| {
        b.iter(|| {
            black_box(FrameTimeMap::from_timecodes(
                black_box(&cfr),
                200_000,
                black_box(&kfs_200k),
            ))
        });
    });

    let map_s1 = FrameTimeMap {
        pts_ns: (0..200_000i64).map(|f| f * 41_708_333).collect(),
        keyframes: (0..200_000usize).step_by(240).collect(),
        duration_ns: 200_000 * 41_708_333,
    };
    let map_s2_exact = map_s1.clone();
    let map_s2_offset = FrameTimeMap {
        pts_ns: map_s1.pts_ns.iter().map(|&p| p + 83_416_666).collect(),
        keyframes: map_s1.keyframes.clone(),
        duration_ns: map_s1.duration_ns + 83_416_666,
    };
    let mut map_s2_drift = map_s1.clone();
    for (i, p) in map_s2_drift.pts_ns.iter_mut().enumerate().skip(100_000) {
        *p += i64::try_from(i - 100_000).expect("delta") * 2_000_000;
    }

    c.bench_function("classify_timeline_diff_exact_match_200k", |b| {
        b.iter(|| {
            let rep = classify_timeline_diff(black_box(&map_s1), black_box(&map_s2_exact));
            black_box(rep)
        });
    });
    c.bench_function("classify_timeline_diff_200k_frames", |b| {
        b.iter(|| {
            let rep = classify_timeline_diff(black_box(&map_s1), black_box(&map_s2_offset));
            black_box(rep)
        });
    });
    c.bench_function("classify_timeline_diff_local_vfr_drift_200k", |b| {
        b.iter(|| {
            let rep = classify_timeline_diff(black_box(&map_s1), black_box(&map_s2_drift));
            black_box(rep)
        });
    });
}

criterion_group!(benches, bench_keyframes);
criterion_main!(benches);
