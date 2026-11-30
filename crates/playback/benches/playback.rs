use criterion::{Criterion, criterion_group, criterion_main};
use keyframes::Timecodes;
use playback::{AudioTimeStretcher, Clock, PlaybackConfig, PlaybackController, WsolaTimeStretcher};
use std::cell::Cell;
use std::hint::black_box;

struct BenchClock(Cell<u64>);
impl Clock for BenchClock {
    fn now_ns(&self) -> u64 {
        self.0.get()
    }
}

fn bench_playback(c: &mut Criterion) {
    let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
    let kfs: Vec<u32> = (0..1_000).map(|i| i * 24).collect();

    c.bench_function("playback_tick_scheduling_decision", |b| {
        let mut pb =
            PlaybackController::new(tc.clone(), 36_000, kfs.clone(), PlaybackConfig::default());
        let clk = BenchClock(Cell::new(0));
        pb.set_looping(true);
        pb.play(&clk);
        let mut queue = [0u32; 4];
        let mut t = 0u64;
        b.iter(|| {
            t = t.wrapping_add(16_666_666);
            clk.0.set(t);
            let d = pb.tick(&clk, &mut queue);
            black_box(d);
        });
    });

    c.bench_function("playback_scrub_coalescing_1000_events", |b| {
        let mut pb =
            PlaybackController::new(tc.clone(), 36_000, kfs.clone(), PlaybackConfig::default());
        let clk = BenchClock(Cell::new(0));
        let mut queue = [0u32; 4];
        b.iter(|| {
            for i in 0..1_000u32 {
                pb.scrub_to_frame(black_box(i * 30));
            }
            let d = pb.tick(&clk, &mut queue);
            black_box(d);
        });
    });

    // VFR tick bench (36,000 frames alternating ~33ms / ~42ms).
    let mut vfr_timestamps = Vec::with_capacity(36_000);
    let mut acc = 0i64;
    for i in 0..36_000u32 {
        vfr_timestamps.push(acc);
        acc += if i % 3 == 0 { 33 } else { 42 };
    }
    let vfr_tc = Timecodes::from_vfr_ms(vfr_timestamps).expect("vfr");
    c.bench_function("playback_vfr_tick_scheduling_decision", |b| {
        let mut pb = PlaybackController::new(
            vfr_tc.clone(),
            36_000,
            kfs.clone(),
            PlaybackConfig::default(),
        );
        let clk = BenchClock(Cell::new(0));
        pb.set_looping(true);
        pb.play(&clk);
        let mut queue = [0u32; 4];
        let mut t = 0u64;
        b.iter(|| {
            t = t.wrapping_add(16_666_666);
            clk.0.set(t);
            let d = pb.tick(&clk, &mut queue);
            black_box(d);
        });
    });

    c.bench_function("playback_audio_drift_tick", |b| {
        let mut pb =
            PlaybackController::new(tc.clone(), 36_000, kfs.clone(), PlaybackConfig::default());
        let clk = BenchClock(Cell::new(0));
        pb.set_looping(true);
        pb.play(&clk);
        let mut queue = [0u32; 4];
        let mut t = 0u64;
        b.iter(|| {
            t = t.wrapping_add(16_666_666);
            clk.0.set(t);
            let audio_ms = pb.current_time_ms() + 12;
            pb.update_audio_clock(black_box(audio_ms), t);
            let d = pb.tick(&clk, &mut queue);
            black_box(d);
        });
    });

    c.bench_function("playback_seek_keyframe", |b| {
        let mut pb =
            PlaybackController::new(tc.clone(), 36_000, kfs.clone(), PlaybackConfig::default());
        let mut forward = true;
        b.iter(|| {
            let f = pb.seek_keyframe(black_box(forward));
            forward = !forward;
            black_box(f);
        });
    });

    c.bench_function("playback_scrub_to_time_ms_1000_events", |b| {
        let mut pb =
            PlaybackController::new(tc.clone(), 36_000, kfs.clone(), PlaybackConfig::default());
        let clk = BenchClock(Cell::new(0));
        let mut queue = [0u32; 4];
        b.iter(|| {
            for i in 0..1_000i64 {
                pb.scrub_to_time_ms(black_box(i * 45));
            }
            let d = pb.tick(&clk, &mut queue);
            black_box(d);
        });
    });
}

fn bench_variable_speed_and_stretcher(c: &mut Criterion) {
    let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
    let kfs: Vec<u32> = (0..1_000).map(|i| i * 24).collect();

    c.bench_function("playback_variable_speed_tick_1_5x", |b| {
        let mut pb =
            PlaybackController::new(tc.clone(), 36_000, kfs.clone(), PlaybackConfig::default());
        let clk = BenchClock(Cell::new(0));
        pb.set_looping(true);
        pb.set_speed(1.5);
        pb.play(&clk);
        let mut queue = [0u32; 4];
        let mut t = 0u64;
        b.iter(|| {
            t = t.wrapping_add(16_666_666);
            clk.0.set(t);
            let d = pb.tick(&clk, &mut queue);
            black_box(d);
        });
    });

    c.bench_function("playback_wsola_stretcher_10ms_stereo_1_5x", |b| {
        let mut stretcher = WsolaTimeStretcher::new(48_000, 2);
        stretcher.set_speed(1.5);
        // 15 ms input (720 stereo frames) -> 10 ms output (480 stereo frames) at 1.5x.
        let input: Vec<f32> = (0..720 * 2)
            .map(|i| ((i as f32) * 0.057_595_865).sin() * 0.5)
            .collect();
        let mut output = vec![0.0f32; 480 * 2];
        for _ in 0..4 {
            let _ = stretcher.process(&input, &mut output);
        }
        b.iter(|| {
            let res = stretcher.process(black_box(&input), &mut output);
            black_box((res, output[0]));
        });
    });

    c.bench_function("playback_wsola_stretcher_10ms_stereo_1_0x_bypass", |b| {
        let mut stretcher = WsolaTimeStretcher::new(48_000, 2);
        let input: Vec<f32> = (0..480 * 2)
            .map(|i| ((i as f32) * 0.057_595_865).sin() * 0.5)
            .collect();
        let mut output = vec![0.0f32; 480 * 2];
        b.iter(|| {
            let res = stretcher.process(black_box(&input), &mut output);
            black_box((res, output[0]));
        });
    });
}

criterion_group!(benches, bench_playback, bench_variable_speed_and_stretcher);
criterion_main!(benches);
