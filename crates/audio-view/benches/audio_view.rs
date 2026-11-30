use audio_peaks::WaveformPyramid;
use audio_view::{
    AudioFrameInput, AudioFrameLayout, AudioViewport, TimelineMarkerIndex, build_frame_layout,
    compute_ruler_ticks,
};
use criterion::{Criterion, criterion_group, criterion_main};
use std::hint::black_box;
use timing_controller::{TimeRangeMs, VideoPositionMarker};

fn bench_audio_view(c: &mut Criterion) {
    // 20,000 lines (40,000 boundaries) + 3,000 keyframes over 24 minutes (1,440,000 ms).
    let keyframes: Vec<i64> = (0..3_000).map(|i| i * 480).collect();
    let mut bounds = Vec::with_capacity(40_000);
    for i in 0..20_000i64 {
        bounds.push(i * 72);
        bounds.push(i * 72 + 55);
    }
    let markers = TimelineMarkerIndex::new(keyframes.clone(), bounds.clone());

    let mut vp = AudioViewport::new(2000.0, 220.0, 1_440_000);
    vp.karaoke_strip_height_px = 24.0;
    vp.scroll_to_ms(200_000.0, true); // 200_000..220_000 ms visible (20 seconds at 10 ms/px)

    let inactive = [
        TimeRangeMs {
            start_ms: 201_000,
            end_ms: 203_000,
        },
        TimeRangeMs {
            start_ms: 208_000,
            end_ms: 211_000,
        },
    ];
    let kara: Vec<i64> = (0..=20).map(|i| 203_500 + i * 200).collect();
    let input = AudioFrameInput {
        viewport: vp,
        selection: TimeRangeMs {
            start_ms: 203_500,
            end_ms: 207_500,
        },
        play_cursor_ms: Some(205_120),
        video_marker: Some(VideoPositionMarker {
            position_ms: 205_000,
            frame_start_ms: 204_980,
            frame_end_ms: 205_022,
        }),
        inactive_spans: &inactive,
        karaoke_boundaries_ms: &kara,
        active_karaoke_syllable: Some(4),
        markers: &markers,
    };

    let mut layout = AudioFrameLayout::with_capacity(2000);

    c.bench_function("audio_view_frame_2000px_20k_lines_3k_kf", |b| {
        b.iter(|| {
            build_frame_layout(black_box(&input), None, &mut layout);
            black_box(layout.markers.len() + layout.spans.len() + layout.karaoke_labels.len());
        });
    });

    let mut pyr = WaveformPyramid::new(48_000, 1).expect("pyramid");
    let samples = vec![1024i16; 48_000 * 30];
    pyr.push_interleaved_i16(&samples);
    pyr.finish();
    let mut vp_pyr = vp;
    vp_pyr.scroll_to_ms(0.0, true);
    let input_pyr = AudioFrameInput {
        viewport: vp_pyr,
        ..input
    };
    c.bench_function("audio_view_frame_with_pyramid_2000px", |b| {
        b.iter(|| {
            build_frame_layout(black_box(&input_pyr), Some(&pyr), &mut layout);
            black_box(layout.waveform_columns.len());
        });
    });

    c.bench_function("audio_view_marker_index_new_40k_3k", |b| {
        b.iter(|| {
            let idx =
                TimelineMarkerIndex::new(black_box(keyframes.clone()), black_box(bounds.clone()));
            black_box(idx.keyframes_ms.len());
        });
    });

    c.bench_function("audio_view_snap_target_40k_3k", |b| {
        let mut t = 200_000i64;
        b.iter(|| {
            t = 200_000 + ((t + 17) % 20_000);
            black_box(markers.snap_target(black_box(t), 30, true, true));
        });
    });

    build_frame_layout(&input, None, &mut layout);
    c.bench_function("audio_view_hit_test", |b| {
        b.iter(|| {
            black_box(layout.hit_test(
                black_box(550.0),
                black_box(100.0),
                6.0,
                &input.viewport,
                input.selection,
                input.karaoke_boundaries_ms,
            ));
        });
    });

    c.bench_function("audio_view_compute_ruler_ticks", |b| {
        b.iter(|| black_box(compute_ruler_ticks(black_box(10.0))));
    });
}

criterion_group!(benches, bench_audio_view);
criterion_main!(benches);
