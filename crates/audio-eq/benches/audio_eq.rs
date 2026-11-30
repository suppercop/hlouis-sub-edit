use audio_eq::{AudioEqProcessor, EqPreset, GraphicEq};
use criterion::{Criterion, criterion_group, criterion_main};
use std::hint::black_box;

fn bench_audio_eq(c: &mut Criterion) {
    // 48 kHz stereo 10 ms block = 480 frames = 960 f32 samples.
    let template: Vec<f32> = (0..480 * 2)
        .map(|i| {
            let t = (i / 2) as f32 / 48_000.0;
            ((2.0 * std::f32::consts::PI * 440.0 * t).sin()
                + 0.4 * (2.0 * std::f32::consts::PI * 2_000.0 * t).sin())
                * 0.4
        })
        .collect();

    c.bench_function("audio_eq_10ms_stereo_48khz_dialogue_clarity", |b| {
        let mut eq = GraphicEq::new(48_000, 2);
        eq.set_enabled(true);
        eq.apply_preset(EqPreset::DialogueClarity);
        eq.snap_smoothing();
        let mut buf = template.clone();
        b.iter(|| {
            buf.copy_from_slice(&template);
            eq.process(black_box(&mut buf), 2, 48_000);
            black_box(buf[0]);
        });
    });

    c.bench_function("audio_eq_10ms_stereo_48khz_all_10_bands_active", |b| {
        let mut eq = GraphicEq::new(48_000, 2);
        eq.set_enabled(true);
        eq.set_all_gains_db([3.0, 2.0, -1.5, -2.0, 1.0, 2.5, 4.0, 3.0, -1.0, -2.5]);
        eq.snap_smoothing();
        let mut buf = template.clone();
        b.iter(|| {
            buf.copy_from_slice(&template);
            eq.process(black_box(&mut buf), 2, 48_000);
            black_box(buf[0]);
        });
    });

    c.bench_function("audio_eq_10ms_stereo_48khz_flat_bypass", |b| {
        let mut eq = GraphicEq::new(48_000, 2);
        eq.set_enabled(true);
        let mut buf = template.clone();
        b.iter(|| {
            eq.process(black_box(&mut buf), 2, 48_000);
            black_box(buf[0]);
        });
    });
}

criterion_group!(benches, bench_audio_eq);
criterion_main!(benches);
