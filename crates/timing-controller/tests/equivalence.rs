//! Equivalence tests for `timing-controller` fast paths:
//! 1. `SnapIndex::build` sorted-script fast path vs unsorted-script fallback.
//! 2. Hinted sequential drag snapping (`partition_point_hinted`) vs fresh unhinted snapping.
//! 3. `detect_speech_segments` (`f32`) vs `detect_speech_segments_i16` (`i16`) parity.

#![forbid(unsafe_code)]

use ass_core::parse_ass;
use std::f32::consts::PI;
use std::fmt::Write as _;
use timing_controller::{
    DialogueTimingController, DragTarget, SnapIndex, TimingControllerConfig, VadConfig,
    detect_speech_segments, detect_speech_segments_i16,
};

#[test]
fn snap_index_sorted_fast_path_matches_unsorted_fallback_and_hinted_drag_matches_unhinted() {
    let mut sorted_ass = String::from(
        "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
    );
    let mut unsorted_ass = sorted_ass.clone();

    // 40 dialogue lines including shared boundaries (line i end == line i+1 start).
    let mut lines: Vec<(u32, u32, usize)> = Vec::new();
    for i in 0..40u32 {
        let s_cs = i * 50;
        let e_cs = if i % 3 == 0 { s_cs + 50 } else { s_cs + 35 };
        lines.push((s_cs, e_cs, i as usize));
    }
    for &(s, e, idx) in &lines {
        let _ = writeln!(
            sorted_ass,
            "Dialogue: 0,0:{:02}:{:02}.{:02},0:{:02}:{:02}.{:02},Default,,0,0,0,,Line {idx}",
            (s / 6000) % 60,
            (s / 100) % 60,
            s % 100,
            (e / 6000) % 60,
            (e / 100) % 60,
            e % 100,
        );
    }
    // Same lines in reversed order so `build_line_boundaries` takes the unsorted fallback.
    for &(s, e, idx) in lines.iter().rev() {
        let _ = writeln!(
            unsorted_ass,
            "Dialogue: 0,0:{:02}:{:02}.{:02},0:{:02}:{:02}.{:02},Default,,0,0,0,,Line {idx}",
            (s / 6000) % 60,
            (s / 100) % 60,
            s % 100,
            (e / 6000) % 60,
            (e / 100) % 60,
            e % 100,
        );
    }

    let script_sorted = parse_ass(&sorted_ass).value;
    let script_unsorted = parse_ass(&unsorted_ass).value;
    let keyframes: Vec<i64> = (0..60).map(|i| i * 333).collect();
    let idx_fast = SnapIndex::build(&script_sorted, &keyframes);
    let idx_fallback = SnapIndex::build(&script_unsorted, &keyframes);
    let cfg = TimingControllerConfig::default();

    // Verify snap() matches identically across dense probes (including shared and sole boundaries).
    for probe_ms in (0..22_000i64).step_by(17) {
        let a = idx_fast.snap(probe_ms, 40, None, &cfg, false);
        let b = idx_fallback.snap(probe_ms, 40, None, &cfg, false);
        assert_eq!(
            a, b,
            "sorted fast path vs unsorted fallback diverged at {probe_ms} ms"
        );
    }

    // Verify hinted sequential + oscillating drags match fresh unhinted drags identically.
    let mut hinted = DialogueTimingController::new(cfg, 60_000);
    let ev = script_sorted.events().nth(10).expect("line 10").clone();
    hinted.select_line(10, &ev);
    hinted.begin_drag(DragTarget::Start);

    // Move forward, backward, jump far, jump back to exercise every branch of partition_point_hinted.
    let targets = [
        4_500i64, 4_520, 4_540, 4_560, 4_580, 4_530, 4_490, 4_450, 1_000, 1_020, 980, 5_000, 4_995,
        0, 5_100, 4_900, 3_333, 3_330, 3_335,
    ];
    for &t in &targets {
        let got = hinted.update_drag(t, 40, false, &idx_fast);
        let mut fresh = DialogueTimingController::new(cfg, 60_000);
        fresh.select_line(10, &ev);
        fresh.begin_drag(DragTarget::Start);
        let expected = fresh.update_drag(t, 40, false, &idx_fast);
        assert_eq!(
            got, expected,
            "hinted drag diverged from unhinted at {t} ms"
        );
    }
}

#[test]
fn vad_i16_streaming_matches_f32_path() {
    let sr = 16_000u32;
    let total_samples = 3 * sr as usize;
    let mut f32_pcm = vec![0.0f32; total_samples];
    let mut seed = 0x9E37_79B9u32;
    for (i, slot) in f32_pcm.iter_mut().enumerate() {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let white = ((seed >> 8) as f32 / 8_388_608.0) - 1.0;
        let ms = (i * 1000) / sr as usize;
        let mut v = white * 0.004;
        if (400..1_100).contains(&ms) || (1_800..2_500).contains(&ms) {
            let t = i as f32 / sr as f32;
            v += 0.25 * (2.0 * PI * 180.0 * t).sin() + 0.12 * (2.0 * PI * 540.0 * t).sin();
        }
        *slot = v.clamp(-1.0, 1.0);
    }
    #[allow(clippy::cast_possible_truncation)]
    let i16_pcm: Vec<i16> = f32_pcm.iter().map(|&s| (s * 32_767.0) as i16).collect();

    let float_segs = detect_speech_segments(&f32_pcm, sr, VadConfig::default());
    let int16_segs = detect_speech_segments_i16(&i16_pcm, sr, VadConfig::default());
    assert_eq!(float_segs, int16_segs);
}
