//! Fixture and unit tests for `crates/keyframes`.

use keyframes::{
    KeyframeFormat, TimeType, Timecodes, parse_keyframes, parse_timecodes, write_aegisub_keyframes,
    write_plain_keyframes,
};
use std::fmt::Write as _;
use std::path::Path;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");

#[test]
fn keyframe_writers_preserve_order_duplicates_and_full_u32_range() {
    let frames = [u32::MAX, 0, 10, 9, 10];
    let rows = "4294967295\n0\n10\n9\n10\n";
    assert_eq!(write_plain_keyframes(&frames), rows);
    assert_eq!(
        write_aegisub_keyframes(&frames, Some(23.976)),
        format!("# keyframe format v1\nfps 23.976\n{rows}")
    );
}

#[test]
fn parses_all_four_keyframe_formats_and_round_trips() {
    let aeg = std::fs::read_to_string(Path::new(FIXTURES).join("aegisub_v1.txt")).expect("aeg");
    let (kfs, fmt) = parse_keyframes(&aeg).expect("parse aeg");
    assert_eq!(fmt, KeyframeFormat::AegisubV1);
    assert_eq!(kfs, vec![0, 48, 120, 240]);

    let rewritten = write_aegisub_keyframes(&kfs, Some(23.976));
    let (kfs_rt, fmt_rt) = parse_keyframes(&rewritten).expect("rt aeg");
    assert_eq!(fmt_rt, KeyframeFormat::AegisubV1);
    assert_eq!(kfs_rt, kfs);

    let xvid = std::fs::read_to_string(Path::new(FIXTURES).join("xvid_pass1.pass")).expect("xvid");
    let (kfs_xvid, fmt_xvid) = parse_keyframes(&xvid).expect("parse xvid");
    assert_eq!(fmt_xvid, KeyframeFormat::XvidPassLog);
    assert_eq!(kfs_xvid, vec![0, 4]);

    let x264 = std::fs::read_to_string(Path::new(FIXTURES).join("x264_stats.log")).expect("x264");
    let (kfs_x264, fmt_x264) = parse_keyframes(&x264).expect("parse x264");
    assert_eq!(fmt_x264, KeyframeFormat::X264Stats);
    assert_eq!(kfs_x264, vec![0, 3, 4]);

    let plain = std::fs::read_to_string(Path::new(FIXTURES).join("plain_wwxd.txt")).expect("plain");
    let (kfs_plain, fmt_plain) = parse_keyframes(&plain).expect("parse plain");
    assert_eq!(fmt_plain, KeyframeFormat::PlainFrameList);
    assert_eq!(kfs_plain, vec![0, 24, 72, 192]);

    let plain_rt = write_plain_keyframes(&kfs_plain);
    let (kfs_plain2, fmt_plain2) = parse_keyframes(&plain_rt).expect("rt plain");
    assert_eq!(fmt_plain2, KeyframeFormat::PlainFrameList);
    assert_eq!(kfs_plain2, kfs_plain);
}

#[test]
fn cfr_24000_1001_aegisub_start_end_semantics_round_trip() {
    let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
    assert_eq!(tc.frame_to_time_ms(0, TimeType::Exact), 0);
    assert_eq!(tc.frame_to_time_ms(1, TimeType::Exact), 42);
    assert_eq!(tc.frame_to_time_ms(24, TimeType::Exact), 1001);

    // Start of frame 10 -> midpoint between frame 9 (375 ms) and frame 10 (417 ms) = 396 ms -> 40 cs.
    let start_cs = tc.frame_to_time_cs(10, TimeType::Start);
    assert_eq!(start_cs, 40);
    assert_eq!(tc.time_cs_to_frame(start_cs, TimeType::Start), 10);

    // End of frame 20 (inclusive) -> midpoint between frame 20 (834 ms) and frame 21 (876 ms) = 855 ms -> 86 cs.
    let end_cs = tc.frame_to_time_cs(20, TimeType::End);
    assert_eq!(end_cs, 86);
    assert_eq!(tc.time_cs_to_frame(end_cs, TimeType::End), 20);
}

#[test]
fn parses_and_writes_mkvmerge_timecodes_v1_and_v2() {
    let v1_raw = std::fs::read_to_string(Path::new(FIXTURES).join("timecodes_v1.txt")).expect("v1");
    let tc_v1 = parse_timecodes(&v1_raw).expect("parse v1");
    // Frame 0..23 at 29.97 fps (~33.367 ms/f) -> frame 24 starts at ~801 ms.
    let f24 = tc_v1.frame_to_time_ms(24, TimeType::Exact);
    assert!((f24 - 801).abs() <= 1, "f24={f24}");
    // Frame 24..47 at 23.976 fps (~41.708 ms/f) -> frame 48 starts at ~1802 ms.
    let f48 = tc_v1.frame_to_time_ms(48, TimeType::Exact);
    assert!((f48 - 1802).abs() <= 2, "f48={f48}");

    let v1_written = tc_v1.write_v1();
    assert!(v1_written.starts_with("# timecode format v1\n"));

    let v2_raw = std::fs::read_to_string(Path::new(FIXTURES).join("timecodes_v2.txt")).expect("v2");
    let tc_v2 = parse_timecodes(&v2_raw).expect("parse v2");
    assert_eq!(tc_v2.frame_to_time_ms(2, TimeType::Exact), 83);
    assert_eq!(tc_v2.time_ms_to_frame(100, TimeType::Start), 3);
    assert_eq!(tc_v2.time_ms_to_frame(100, TimeType::End), 2);

    let v2_written = tc_v2.write_v2(5);
    let tc_v2_rt = parse_timecodes(&v2_written).expect("rt v2");
    assert_eq!(tc_v2_rt, tc_v2);
}

#[test]
fn aegisub_351_write_v1_omits_assume_rate_ranges_and_roundtrips() {
    // 1. CFR emits header + Assume only (0 range lines).
    let cfr = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
    let cfr_v1 = cfr.write_v1();
    assert_eq!(cfr_v1, "# timecode format v1\nAssume 23.976024\n");
    assert_eq!(parse_timecodes(&cfr_v1).expect("reparse cfr"), cfr);

    // 2. VFR table that is actually CFR (all frames at 23.976 fps) also emits 0 range lines.
    let cfr_as_vfr_ts: Vec<i64> = (0..120i64).map(|f| (f * 1_001 + 12) / 24).collect();
    let cfr_as_vfr = Timecodes::from_vfr_ms(cfr_as_vfr_ts).expect("vfr");
    let cfr_as_vfr_v1 = cfr_as_vfr.write_v1();
    assert_eq!(cfr_as_vfr_v1, "# timecode format v1\nAssume 23.976024\n");
    assert_eq!(
        parse_timecodes(&cfr_as_vfr_v1).expect("reparse cfr_as_vfr"),
        cfr
    );

    // 3. Fixture with Assume 23.976024 and two ranges (0..23 @ 29.97, 24..47 @ 23.976)
    //    omits the 24..47 range matching Assume and round-trips identically.
    let v1_raw = std::fs::read_to_string(Path::new(FIXTURES).join("timecodes_v1.txt")).expect("v1");
    let tc_fixture = parse_timecodes(&v1_raw).expect("parse v1");
    let fixture_written = tc_fixture.write_v1();
    let fixture_lines: Vec<&str> = fixture_written.lines().collect();
    assert_eq!(
        fixture_lines.len(),
        3,
        "expected Assume-matching 24..47 range omitted: {fixture_written}"
    );
    assert_eq!(fixture_lines[0], "# timecode format v1");
    assert_eq!(fixture_lines[1], "Assume 23.976024");
    assert!(
        fixture_lines[2].starts_with("0,23,"),
        "unexpected range line: {}",
        fixture_lines[2]
    );
    let fixture_rt = parse_timecodes(&fixture_written).expect("reparse fixture");
    for f in 0..=60u32 {
        let orig = tc_fixture.frame_to_time_ms(f, TimeType::Exact);
        let rt = fixture_rt.frame_to_time_ms(f, TimeType::Exact);
        assert!(
            (orig - rt).abs() <= 1,
            "fixture round-trip mismatch at frame {f}: {orig} vs {rt}"
        );
    }

    // 4. Mixed VFR (200 frames @ 23.976, 60 frames @ 29.97, 200 frames @ 23.976):
    //    Assume = 23.976024 (most common), only the middle 29.97 segment is emitted!
    let mut mixed_ts = Vec::with_capacity(461);
    for f in 0..200i64 {
        mixed_ts.push((f * 1_001 + 12) / 24);
    }
    let t200 = (200 * 1_001 + 12) / 24;
    for f in 0..60i64 {
        mixed_ts.push(t200 + (f * 1_001 + 15) / 30);
    }
    let t260 = t200 + (60 * 1_001 + 15) / 30;
    for f in 0..=200i64 {
        mixed_ts.push(t260 + (f * 1_001 + 12) / 24);
    }
    let mixed = Timecodes::from_vfr_ms(mixed_ts).expect("mixed vfr");
    let mixed_v1 = mixed.write_v1();
    let lines: Vec<&str> = mixed_v1.lines().collect();
    assert_eq!(
        lines.len(),
        3,
        "expected header + Assume + 1 override: {mixed_v1}"
    );
    assert_eq!(lines[0], "# timecode format v1");
    assert_eq!(lines[1], "Assume 23.976024");
    assert_eq!(lines[2], "200,259,29.970030");

    let mixed_rt = parse_timecodes(&mixed_v1).expect("reparse mixed");
    for f in 0..=460u32 {
        let orig = mixed.frame_to_time_ms(f, TimeType::Exact);
        let rt = mixed_rt.frame_to_time_ms(f, TimeType::Exact);
        assert!(
            (orig - rt).abs() <= 1,
            "mixed round-trip mismatch at frame {f}: {orig} vs {rt}"
        );
    }
}

#[test]
fn vfr_v2_extrapolates_past_end_with_average_frame_duration() {
    // 5 listed frames spanning 0..200 ms: average duration 50 ms (20 fps), not 24000/1001.
    let tc = keyframes::parse_timecodes("# timecode format v2\n0\n30\n80\n120\n200\n").expect("v2");
    assert_eq!(tc.frame_to_time_ms(4, TimeType::Exact), 200);
    assert_eq!(tc.frame_to_time_ms(5, TimeType::Exact), 250);
    assert_eq!(tc.frame_to_time_ms(8, TimeType::Exact), 400);
    assert_eq!(tc.time_ms_to_frame(400, TimeType::Exact), 8);
    // A single listed frame has no average: keep the 24000/1001 fallback.
    let one = keyframes::parse_timecodes("# timecode format v2\n0\n").expect("v2");
    assert_eq!(one.frame_to_time_ms(1, TimeType::Exact), 42);
}

/// Reference Aegisub 3.5.1 `libaegisub/vfr.cpp` frame/time parity table across standard CFR rates
/// (23.976, 24, 25, 29.97) and a multi-segment VFR v2 file (exercising the bucketed f64 probe).
#[test]
fn aegisub_351_cfr_and_vfr_v2_parity_table() {
    // (num, den, frame, exact_ms, start_ms, end_ms)
    let cfr_table: &[(u64, u64, u32, i64, i64, i64)] = &[
        // 23.976 fps (24000/1001)
        (24_000, 1_001, 0, 0, 0, 21),
        (24_000, 1_001, 1, 42, 21, 62),
        (24_000, 1_001, 2, 83, 62, 104),
        (24_000, 1_001, 24, 1_001, 980, 1_022),
        (24_000, 1_001, 1_389, 57_933, 57_912, 57_954),
        (24_000, 1_001, 35_608, 1_485_150, 1_485_129, 1_485_171),
        // 24 fps (24/1)
        (24, 1, 0, 0, 0, 21),
        (24, 1, 1, 42, 21, 62),
        (24, 1, 2, 83, 62, 104),
        (24, 1, 24, 1_000, 979, 1_021),
        (24, 1, 23_999, 999_958, 999_937, 999_979),
        // 25 fps (25/1)
        (25, 1, 0, 0, 0, 20),
        (25, 1, 1, 40, 20, 60),
        (25, 1, 2, 80, 60, 100),
        (25, 1, 25, 1_000, 980, 1_020),
        (25, 1, 24_999, 999_960, 999_940, 999_980),
        // 29.97 fps (30000/1001)
        (30_000, 1_001, 0, 0, 0, 16),
        (30_000, 1_001, 1, 33, 16, 50),
        (30_000, 1_001, 2, 67, 50, 83),
        (30_000, 1_001, 30, 1_001, 984, 1_017),
        (30_000, 1_001, 29_999, 1_000_967, 1_000_950, 1_000_983),
    ];

    for &(num, den, f, exact_ms, start_ms, end_ms) in cfr_table {
        let tc = Timecodes::from_cfr(num, den).expect("cfr");
        assert_eq!(
            tc.frame_to_time_ms(f, TimeType::Exact),
            exact_ms,
            "{num}/{den} f={f} Exact"
        );
        assert_eq!(
            tc.frame_to_time_ms(f, TimeType::Start),
            start_ms,
            "{num}/{den} f={f} Start"
        );
        assert_eq!(
            tc.frame_to_time_ms(f, TimeType::End),
            end_ms,
            "{num}/{den} f={f} End"
        );

        // Exact boundary probes: exact_ms -> f, exact_ms - 1 -> f - 1 (for f > 0).
        assert_eq!(tc.time_ms_to_frame(exact_ms, TimeType::Exact), f);
        if f > 0 {
            assert_eq!(tc.time_ms_to_frame(exact_ms - 1, TimeType::Exact), f - 1);
            // Start at exact_ms stays on f; Start at exact_ms + 1 advances to f + 1.
            assert_eq!(tc.time_ms_to_frame(exact_ms, TimeType::Start), f);
            assert_eq!(tc.time_ms_to_frame(exact_ms + 1, TimeType::Start), f + 1);
            // End at exact_ms lands on f - 1 (last frame strictly before exact_ms).
            assert_eq!(tc.time_ms_to_frame(exact_ms, TimeType::End), f - 1);
        }

        // Centisecond Start/End round-trip parity (Aegisub subtitle boundary rule).
        let start_cs = tc.frame_to_time_cs(f, TimeType::Start);
        let end_cs = tc.frame_to_time_cs(f, TimeType::End);
        assert_eq!(tc.time_cs_to_frame(start_cs, TimeType::Start), f);
        assert_eq!(tc.time_cs_to_frame(end_cs, TimeType::End), f);
    }

    // VFR v2 file with 200 frames (> VFR_BUCKET_THRESHOLD=64):
    // frames 0..100 at 24000/1001, frames 100..200 at 30000/1001.
    let mut v2 = String::from("# timecode format v2\n");
    let mut expected_pts = Vec::with_capacity(200);
    for f in 0..100i64 {
        let ms = (f * 1_001 + 12) / 24;
        expected_pts.push(ms);
        let _ = writeln!(v2, "{ms}.000000");
    }
    let base_100 = (100 * 1_001 + 12) / 24; // 4171 ms
    for f in 0..100i64 {
        let ms = base_100 + (f * 1_001 + 15) / 30;
        expected_pts.push(ms);
        let _ = writeln!(v2, "{ms}.000000");
    }
    let vfr = parse_timecodes(&v2).expect("parse vfr v2");

    // Check first frame, segment boundary (99, 100, 101), last frame (199), and ms boundaries.
    for &f in &[0u32, 1, 24, 99, 100, 101, 150, 199] {
        let pts = expected_pts[f as usize];
        assert_eq!(vfr.frame_to_time_ms(f, TimeType::Exact), pts);
        assert_eq!(vfr.time_ms_to_frame(pts, TimeType::Exact), f);
        if f > 0 {
            let prev = expected_pts[f as usize - 1];
            assert_eq!(
                vfr.frame_to_time_ms(f, TimeType::Start),
                i64::midpoint(prev, pts)
            );
            assert_eq!(vfr.time_ms_to_frame(pts - 1, TimeType::Exact), f - 1);
            assert_eq!(vfr.time_ms_to_frame(pts, TimeType::Start), f);
            assert_eq!(vfr.time_ms_to_frame(pts, TimeType::End), f - 1);
        }
        if (f as usize) + 1 < expected_pts.len() {
            let next = expected_pts[f as usize + 1];
            assert_eq!(
                vfr.frame_to_time_ms(f, TimeType::End),
                i64::midpoint(pts, next)
            );
        }
        let s_cs = vfr.frame_to_time_cs(f, TimeType::Start);
        let e_cs = vfr.frame_to_time_cs(f, TimeType::End);
        assert_eq!(vfr.time_cs_to_frame(s_cs, TimeType::Start), f);
        assert_eq!(vfr.time_cs_to_frame(e_cs, TimeType::End), f);
    }
    // Extrapolation past last frame (199): average frame duration over 0..199.
    let last_pts = *expected_pts.last().expect("last");
    assert!(vfr.frame_to_time_ms(200, TimeType::Exact) > last_pts);
    assert_eq!(
        vfr.time_ms_to_frame(vfr.frame_to_time_ms(200, TimeType::Exact), TimeType::Exact),
        200
    );
}
