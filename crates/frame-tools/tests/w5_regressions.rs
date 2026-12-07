//! Exact-equivalence tests for `frame-tools` fast paths (`make_times_continuous` & `tag_time`).

use ass_core::ScriptFile;
use frame_tools::{
    ContinuousMode, make_times_continuous, recombine_lines, transform_text_time_tags,
};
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

#[test]
fn w14_recombine_lines_overlapping_chains_and_split_merge() {
    let mut raw = String::from(
        "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
    );
    // Overlapping non-matching distractors interleaved with identical-text chains:
    for i in 0..200u32 {
        let s = i * 5;
        let e = s + 200;
        let _ = writeln!(
            raw,
            "Dialogue: 0,0:{:02}:{:02}.{:02},0:{:02}:{:02}.{:02},Default,,0,0,0,,Unique_{i}",
            (s / 6000) % 60,
            (s / 100) % 60,
            s % 100,
            (e / 6000) % 60,
            (e / 100) % 60,
            e % 100
        );
    }
    raw.push_str(
        "Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,ChainText\n\
         Dialogue: 0,0:00:00.50,0:00:02.00,Default,,0,0,0,,ChainText\n\
         Dialogue: 0,0:00:01.80,0:00:03.00,Default,,0,0,0,,ChainText\n\
         Dialogue: 0,0:00:20.00,0:00:21.00,Default,,0,0,0,,SplitA\\NSplitB\n\
         Dialogue: 0,0:00:21.00,0:00:22.00,Default,,0,0,0,,SplitB\\NSplitC\n",
    );
    let mut script = ass_core::parse_ass(&raw).value;
    let total = script.events().count();
    let sel: Vec<usize> = (0..total).collect();
    let cmd = recombine_lines(&script, &sel).expect("recombine");
    cmd.apply(&mut script).expect("apply");
    let chain_evs: Vec<_> = script
        .events()
        .filter(|e| e.text() == "ChainText")
        .collect();
    assert_eq!(chain_evs.len(), 1);
    assert_eq!(chain_evs[0].start().as_cs(), 0);
    assert_eq!(chain_evs[0].end().as_cs(), 300);

    let split_evs: Vec<_> = script
        .events()
        .filter(|e| e.text().starts_with("Split"))
        .collect();
    assert_eq!(split_evs.len(), 3);
    assert_eq!(split_evs[0].text(), "SplitA");
    assert_eq!(split_evs[1].text(), "SplitB");
    assert_eq!(
        (split_evs[1].start().as_cs(), split_evs[1].end().as_cs()),
        (2000, 2200)
    );
    assert_eq!(split_evs[2].text(), "SplitC");
}

#[test]
fn w14_recombine_lines_dense_overlap_2k_triggers_linear_chaining() {
    let mut raw = String::with_capacity(2_000 * 64);
    raw.push_str("[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n");
    // 2,000 events all overlapping 0:00:00.00..0:00:20.00: 1,950 distinct lines plus a 50-line identical chain.
    for i in 0..1_950u32 {
        let _ = writeln!(
            raw,
            "Dialogue: 0,0:00:00.00,0:00:20.00,Default,,0,0,0,,DenseSign_{i}"
        );
    }
    for i in 0..50u32 {
        let s = i * 40;
        let e = s + 60;
        let _ = writeln!(
            raw,
            "Dialogue: 0,0:{:02}:{:02}.{:02},0:{:02}:{:02}.{:02},Default,,0,0,0,,SharedDenseChain",
            (s / 6000) % 60,
            (s / 100) % 60,
            s % 100,
            (e / 6000) % 60,
            (e / 100) % 60,
            e % 100
        );
    }
    let mut script = ass_core::parse_ass(&raw).value;
    let sel: Vec<usize> = (0..script.events().count()).collect();
    let cmd = recombine_lines(&script, &sel).expect("recombine dense");
    cmd.apply(&mut script).expect("apply dense");
    assert_eq!(script.events().count(), 1_951);
    let shared: Vec<_> = script
        .events()
        .filter(|e| e.text() == "SharedDenseChain")
        .collect();
    assert_eq!(shared.len(), 1);
    assert_eq!(shared[0].start().as_cs(), 0);
    assert_eq!(shared[0].end().as_cs(), 2020);
}
