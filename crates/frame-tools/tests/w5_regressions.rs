//! Exact-equivalence tests for `frame-tools` fast paths (`make_times_continuous` & `tag_time`).

use ass_core::ScriptFile;
use frame_tools::{ContinuousMode, make_times_continuous, transform_text_time_tags};
use keyframes::Timecodes;
use std::fmt::Write as _;

fn build_script(count: u32) -> ScriptFile {
    let mut raw = String::with_capacity(count as usize * 80 + 128);
    raw.push_str("[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n");
    for i in 0..count {
        let s = i * 50;
        let e = s + 40;
        let _ = writeln!(
            raw,
            "Dialogue: 0,0:{:02}:{:02}.{:02},0:{:02}:{:02}.{:02},Default,,0,0,0,,Tiếng Việt 🎵 line {i}",
            (s / 6000) % 60,
            (s / 100) % 60,
            s % 100,
            (e / 6000) % 60,
            (e / 100) % 60,
            e % 100
        );
    }
    ass_core::parse_ass(&raw).value
}

#[test]
fn equivalence_make_times_continuous_all_selected_matches_unsorted_and_edge_cases() {
    // Empty and 1-line scripts.
    let empty = build_script(0);
    let one = build_script(1);
    for mode in [ContinuousMode::ChangeStart, ContinuousMode::ChangeEnd] {
        let r0 = make_times_continuous(&empty, &[], mode).expect("empty");
        let r1 = make_times_continuous(&one, &[0], mode).expect("one");
        assert_eq!(format!("{r0:?}"), "Batch([])");
        assert_eq!(format!("{r1:?}"), "Batch([])");
    }

    // Compare contiguous all-selected (`0..n`) against reversed + duplicate + out-of-bounds selection.
    let script = build_script(200);
    let all: Vec<usize> = (0..200).collect();
    let mut messy: Vec<usize> = (0..200).rev().collect();
    messy.push(0);
    messy.push(199);
    messy.push(999);

    for mode in [ContinuousMode::ChangeStart, ContinuousMode::ChangeEnd] {
        let fast = make_times_continuous(&script, &all, mode).expect("all");
        let slow = make_times_continuous(&script, &messy, mode).expect("messy");
        assert_eq!(fast, slow, "mode={mode:?}");
    }
}

#[test]
fn equivalence_tag_time_edge_cases_unicode_unclosed_and_negative_values() {
    let tc_in = Timecodes::from_cfr(24_000, 1001).expect("in");
    let tc_out = Timecodes::from_cfr(25, 1).expect("out");

    // Empty and plain Unicode without `{` return None (zero alloc).
    assert!(transform_text_time_tags("", 0, 1000, 0, 960, &tc_in, &tc_out).is_none());
    assert!(transform_text_time_tags("Tiếng Việt 🎵", 0, 1000, 0, 960, &tc_in, &tc_out).is_none());

    // Unclosed `{` and stray `}` do not panic.
    let _ = transform_text_time_tags(r"{\fad(100,200)unclosed", 0, 1000, 0, 960, &tc_in, &tc_out);
    let _ = transform_text_time_tags(
        r"stray}text{\t(-50,250,\fs40)}Hi",
        1000,
        2000,
        960,
        1920,
        &tc_in,
        &tc_out,
    );
}
