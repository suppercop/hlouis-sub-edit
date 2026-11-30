use criterion::{Criterion, criterion_group, criterion_main};
use std::fmt::Write as _;
use std::hint::black_box;
use timing_controller::{
    DialogueTimingController, DragTarget, QuickTimingConfig, SnapIndex, SpeechSegment,
    TimingControllerConfig, VadConfig, compute_quick_timing_next_speech,
    detect_speech_segments_i16,
};

fn bench_timing_controller(c: &mut Criterion) {
    // 20,000 lines (40,000 boundaries) + 3,000 keyframes over 24 minutes (1,440,000 ms).
    let keyframes: Vec<i64> = (0..3_000).map(|i| i * 480).collect();
    let mut bounds = Vec::with_capacity(40_000);
    for i in 0..20_000i64 {
        bounds.push(i * 72);
        bounds.push(i * 72 + 55);
    }
    let snap_index = SnapIndex::from_raw(keyframes.clone(), bounds);

    let mut ctrl = DialogueTimingController::new(TimingControllerConfig::default(), 1_440_000);
    ctrl.begin_drag(DragTarget::Start);

    let mut cursor = 100_000i64;
    c.bench_function("timing_controller_drag_snap_20k_lines_3k_kf", |b| {
        b.iter(|| {
            cursor = (cursor + 37) % 1_400_000;
            let res = ctrl.update_drag(black_box(cursor), 40, false, black_box(&snap_index));
            black_box(res);
        });
    });

    ctrl.begin_drag(DragTarget::End);
    let mut cursor_end = 200_000i64;
    c.bench_function("timing_controller_drag_end_20k_lines_3k_kf", |b| {
        b.iter(|| {
            cursor_end = (cursor_end + 37) % 1_400_000;
            let res = ctrl.update_drag(black_box(cursor_end), 40, false, black_box(&snap_index));
            black_box(res);
        });
    });

    ctrl.begin_drag(DragTarget::Both {
        anchor_offset_ms: 25,
    });
    let mut cursor_both = 300_000i64;
    c.bench_function("timing_controller_drag_both_20k_lines_3k_kf", |b| {
        b.iter(|| {
            cursor_both = (cursor_both + 37) % 1_400_000;
            let res = ctrl.update_drag(black_box(cursor_both), 40, false, black_box(&snap_index));
            black_box(res);
        });
    });

    let mut ass_buf = String::with_capacity(1_200_000);
    ass_buf.push_str(
        "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
    );
    for i in 0..20_000u32 {
        let s_cs = i * 7;
        let e_cs = s_cs + 5;
        let _ = writeln!(
            ass_buf,
            "Dialogue: 0,0:{:02}:{:02}.{:02},0:{:02}:{:02}.{:02},Default,,0,0,0,,Line {i}",
            (s_cs / 6000) % 60,
            (s_cs / 100) % 60,
            s_cs % 100,
            (e_cs / 6000) % 60,
            (e_cs / 100) % 60,
            e_cs % 100,
        );
    }
    let script = ass_core::parse_ass(&ass_buf).value;
    c.bench_function("timing_controller_snap_index_build_20k_lines", |b| {
        b.iter(|| {
            let idx = SnapIndex::build(black_box(&script), black_box(&keyframes));
            black_box(idx);
        });
    });

    // 10 seconds of 16 kHz mono i16 PCM for VAD bench.
    let sr = 16_000u32;
    let pcm_i16: Vec<i16> = (0..160_000usize)
        .map(|i| {
            let t = i as f32 / sr as f32;
            let sig = (2.0 * std::f32::consts::PI * 180.0 * t).sin() * 8_000.0;
            #[allow(clippy::cast_possible_truncation)]
            {
                sig as i16
            }
        })
        .collect();
    c.bench_function("timing_controller_vad_detect_10s_16khz_i16", |b| {
        b.iter(|| {
            let segs = detect_speech_segments_i16(
                black_box(&pcm_i16),
                sr,
                black_box(VadConfig::default()),
            );
            black_box(segs);
        });
    });
}

fn bench_quick_timing(c: &mut Criterion) {
    let qt_segments: Vec<SpeechSegment> = (0..1_200i64)
        .map(|i| SpeechSegment {
            start_ms: i * 1_150 + 230,
            end_ms: i * 1_150 + 930,
        })
        .collect();
    let qt_snap = SnapIndex::from_raw((0..3_000).map(|i| i * 480).collect(), Vec::new());
    let mut qt_prev = 0i64;
    c.bench_function(
        "timing_controller_quick_timing_next_speech_1200_segs",
        |b| {
            b.iter(|| {
                qt_prev = (qt_prev + 1_150) % 1_300_000;
                let res = compute_quick_timing_next_speech(
                    black_box(&qt_segments),
                    black_box(qt_prev),
                    None,
                    black_box(&qt_snap),
                    1_440_000,
                    QuickTimingConfig::default(),
                );
                black_box(res);
            });
        },
    );
}

criterion_group!(benches, bench_timing_controller, bench_quick_timing);
criterion_main!(benches);
