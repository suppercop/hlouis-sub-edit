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
}
