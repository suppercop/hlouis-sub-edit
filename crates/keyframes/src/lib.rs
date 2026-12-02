//! Pure-Rust keyframe file I/O (Aegisub v1, `XviD` pass-1, x264/x265 stats, x264/x265 qpfile,
//! plain Lavf/WWXD lists) and mkvmerge v1/v2 CFR/VFR timecode conversion with Aegisub 3.5.1
//! start/end rounding semantics.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

mod frame_time_map;
pub use frame_time_map::FrameTimeMap;
pub mod reconcile;
pub use reconcile::{
    TimelineDiffKind, TimelineDiffReport, classify_timeline_diff, remap_playhead_by_pts,
};
pub mod keyframe_io;
pub mod timecodes;

use thiserror::Error;

pub use keyframe_io::{
    KeyframeFormat, parse_keyframes, write_aegisub_keyframes, write_plain_keyframes,
};
pub use timecodes::{TimeType, Timecodes, parse_timecodes};

/// Errors returned by `keyframes` parsers and converters.
#[derive(Debug, Error)]
pub enum KeyframeError {
    #[error("unrecognized or empty keyframe file")]
    UnrecognizedFormat,
    #[error("invalid keyframe line {line}: {message}")]
    InvalidKeyframeLine { line: usize, message: String },
    #[error("the keyframe file was recognised as {format} but contains no keyframes")]
    NoKeyframes { format: &'static str },
    #[error("invalid timecode file: {0}")]
    InvalidTimecodes(String),
    #[error("invalid framerate {0}/{1}")]
    InvalidFramerate(u64, u64),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cfr_huge_timestamps_terminate_and_frame_to_time_cs_does_not_overflow() {
        let tc = Timecodes::from_cfr(24, 1).expect("cfr");
        assert_eq!(tc.time_ms_to_frame(i64::MAX, TimeType::Exact), u32::MAX);
        assert_eq!(tc.time_ms_to_frame(i64::MAX, TimeType::Start), u32::MAX);
        assert_eq!(tc.time_ms_to_frame(i64::MAX, TimeType::End), u32::MAX);

        let slow = Timecodes::from_cfr(1, 1_000_000_000).expect("slow");
        let _ = slow.frame_to_time_cs(u32::MAX, TimeType::End);
        let neg_vfr = Timecodes::from_vfr_ms(vec![-100, -50]).expect("vfr");
        let _ = neg_vfr.time_ms_to_frame(i64::MAX, TimeType::Exact);
    }

    #[test]
    fn v1_rejects_huge_and_overlapping_ranges_and_write_v1_roundtrips() {
        assert!(
            parse_timecodes("# timecode format v1\nAssume 23.976\n0,18446744073709551615,24\n")
                .is_err()
        );
        assert!(parse_timecodes("# timecode format v1\nAssume 23.976\n0,1000000000,24\n").is_err());
        assert!(
            parse_timecodes("# timecode format v1\nAssume 23.976\n0,100,29.97\n10,20,23.976\n")
                .is_err()
        );

        let vfr = Timecodes::from_vfr_ms(vec![0, 33, 67, 100, 142, 183]).expect("vfr");
        let v1_text = vfr.write_v1();
        let reparsed = parse_timecodes(&v1_text).expect("reparse");
        assert!((reparsed.frame_to_time_ms(3, TimeType::Exact) - 100).abs() <= 1);
        assert!((reparsed.frame_to_time_ms(4, TimeType::Exact) - 142).abs() <= 1);
        assert!((reparsed.frame_to_time_ms(5, TimeType::Exact) - 183).abs() <= 1);
    }

    #[test]
    fn v2_validates_monotonicity_and_rejects_huge_values() {
        assert!(Timecodes::from_vfr_ms(vec![0, 100, 50]).is_err());
        assert!(parse_timecodes("# timecode format v2\n-1e30\n1e30\n").is_err());
    }

    #[test]
    fn keyframe_io_supports_qpfile_inline_comments_and_xvid_s_frames() {
        let (qp_kfs, qp_fmt) = parse_keyframes("0 I -1\n24 P -1\n48 K\n72 B 20\n").expect("qpfile");
        assert_eq!(qp_fmt, KeyframeFormat::Qpfile);
        assert_eq!(qp_kfs, vec![0, 48]);

        let (plain_kfs, plain_fmt) =
            parse_keyframes("0 # intro\n48 # cut\n").expect("plain inline comment");
        assert_eq!(plain_fmt, KeyframeFormat::PlainFrameList);
        assert_eq!(plain_kfs, vec![0, 48]);

        let (xvid_kfs, xvid_fmt) =
            parse_keyframes("# XviD 2pass stat file\ni 2 0 0\ns 0 0 0\ni 2 0 0\n").expect("xvid");
        assert_eq!(xvid_fmt, KeyframeFormat::XvidPassLog);
        assert_eq!(xvid_kfs, vec![0, 2]);
    }

    #[test]
    fn remap_playhead_by_pts_handles_leading_nopts_sentinel() {
        let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let verified = FrameTimeMap {
            pts_ns: vec![i64::MIN, 41_708_333],
            keyframes: vec![0],
            duration_ns: 83_416_666,
        };
        assert_eq!(remap_playhead_by_pts(0, &verified, &tc), 0);
    }

    #[test]
    fn slow_framerate_huge_timestamp_does_not_hang_and_matches_closed_form() {
        let very_slow = Timecodes::from_cfr(1, 10_000_000_000_000_000).expect("very slow");
        assert_eq!(very_slow.time_ms_to_frame(i64::MAX, TimeType::Exact), 0);
        assert_eq!(very_slow.time_ms_to_frame(i64::MAX, TimeType::Start), 1);
        assert_eq!(very_slow.time_ms_to_frame(i64::MAX, TimeType::End), 0);

        // Sweep CFR closed-form inverse across common & edge rates against exact forward check.
        for (num, den) in [(24_000, 1_001), (25, 1), (30_000, 1_001), (60, 1), (1, 2)] {
            let tc = Timecodes::from_cfr(num, den).expect("cfr");
            for ms in 0..=2_500i64 {
                let frame_exact = tc.time_ms_to_frame(ms, TimeType::Exact);
                assert!(tc.frame_to_time_ms(frame_exact, TimeType::Exact) <= ms);
                assert!(tc.frame_to_time_ms(frame_exact + 1, TimeType::Exact) > ms);

                let frame_start = tc.time_ms_to_frame(ms, TimeType::Start);
                assert!(tc.frame_to_time_ms(frame_start, TimeType::Exact) >= ms);
                if frame_start > 0 {
                    assert!(tc.frame_to_time_ms(frame_start - 1, TimeType::Exact) < ms);
                }

                let frame_end = tc.time_ms_to_frame(ms, TimeType::End);
                if ms == 0 {
                    assert_eq!(frame_end, 0);
                } else {
                    assert!(tc.frame_to_time_ms(frame_end, TimeType::Exact) < ms);
                    assert!(tc.frame_to_time_ms(frame_end + 1, TimeType::Exact) >= ms);
                }
            }
        }
    }

    #[test]
    fn negative_vfr_timestamps_and_bucketed_lookup_match_exact() {
        let vfr_neg = Timecodes::from_vfr_ms(vec![-100, -50, 0, 42]).expect("neg vfr");
        assert_eq!(vfr_neg.time_ms_to_frame(-120, TimeType::Exact), 0);
        assert_eq!(vfr_neg.time_ms_to_frame(-75, TimeType::Exact), 0);
        assert_eq!(vfr_neg.time_ms_to_frame(-50, TimeType::Exact), 1);
        assert_eq!(vfr_neg.time_ms_to_frame(-75, TimeType::Start), 1);
        assert_eq!(vfr_neg.time_ms_to_frame(-50, TimeType::End), 0);

        // Large VFR table (> VFR_BUCKET_THRESHOLD) exercises bucket + interpolation probe.
        let pts: Vec<i64> = (0..2_000i64).map(|i| -500 + i * 42 + (i % 5)).collect();
        let big = Timecodes::from_vfr_ms(pts.clone()).expect("big vfr");
        for &t in &[-600, -500, -450, 0, 10_000, 42_000, 83_500, 90_000] {
            let ex = big.time_ms_to_frame(t, TimeType::Exact);
            let st = big.time_ms_to_frame(t, TimeType::Start);
            let en = big.time_ms_to_frame(t, TimeType::End);
            if t <= pts[1999] {
                let reframe_exact = pts.partition_point(|&p| p <= t).saturating_sub(1);
                let reframe_start = pts.partition_point(|&p| p < t).min(1999);
                let reframe_end = pts.partition_point(|&p| p < t).saturating_sub(1);
                assert_eq!(ex as usize, reframe_exact);
                assert_eq!(st as usize, reframe_start);
                assert_eq!(en as usize, reframe_end);
            }
        }
    }

    #[test]
    fn write_v2_cfr_subms_precision_and_v1_assume_and_fps_validation() {
        let cfr = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
        let v2 = cfr.write_v2(3);
        let lines: Vec<&str> = v2.lines().collect();
        assert_eq!(lines[0], "# timecode format v2");
        assert_eq!(lines[1], "0.000000");
        assert_eq!(lines[2], "41.708333");
        assert_eq!(lines[3], "83.416667");

        // Case-insensitive Assume with tab separator.
        let tc = parse_timecodes("# timecode format v1\nASSUME\t23.976\n").expect("assume tab");
        assert_eq!(tc, cfr);

        // Reject non-finite / subnormal fps in parse_v1 and sanitize in write_aegisub_keyframes.
        assert!(parse_timecodes("# timecode format v1\nAssume NaN\n").is_err());
        assert!(parse_timecodes("# timecode format v1\nAssume inf\n").is_err());
        assert!(parse_timecodes("# timecode format v1\nAssume 1e-320\n").is_err());
        assert!(write_aegisub_keyframes(&[0, 24], Some(f64::NAN)).contains("fps 0\n"));
        assert!(write_aegisub_keyframes(&[0, 24], Some(1e-320)).contains("fps 0\n"));
    }

    #[test]
    fn keyframe_io_never_silently_ignores_malformed_lines_and_handles_unicode() {
        assert!(parse_keyframes("# XviD 2pass stat file\ni 2 0 0\nbadline\n").is_err());
        assert!(parse_keyframes("0 I -1\n24 X -1\n").is_err());
        assert!(parse_keyframes("# keyframe format v1\nfps bad\n0\n").is_err());
        assert!(parse_keyframes("# keyframe format v1\nfps 24\n0 trailing\n").is_err());
        assert!(parse_keyframes("in:0 out:0 type:I\nmalformed line\n").is_err());
        // Regression: multi-byte UTF-8 lines must return Err instead of panicking on byte slice [..3].
        assert!(parse_keyframes("# keyframe format v1\n😀\n0\n").is_err());
        assert!(parse_keyframes("# keyframe format v1\néé\n0\n").is_err());
        // Unsorted + duplicate Aegisub v1 still sorts and deduplicates identically.
        let (kfs, fmt) =
            parse_keyframes("# keyframe format v1\r\nfps 23.976\r\n48\r\n0\r\n48\r\n24\r\n")
                .expect("unsorted crlf");
        assert_eq!(fmt, KeyframeFormat::AegisubV1);
        assert_eq!(kfs, vec![0, 24, 48]);
    }
}
