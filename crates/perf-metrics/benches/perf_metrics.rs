use criterion::{Criterion, criterion_group, criterion_main};
use perf_metrics::{HdrHistogram, PerfMetrics, RollingWindow};
use std::hint::black_box;

fn bench_perf_metrics(c: &mut Criterion) {
    c.bench_function("perf_metrics_hdr_record", |b| {
        let mut h = HdrHistogram::new();
        let mut v = 100u64;
        b.iter(|| {
            v = v.wrapping_mul(1_664_525).wrapping_add(1_013_904_223) & 0xFFFF;
            h.record(black_box(v));
        });
    });

    c.bench_function("perf_metrics_hdr_percentile_p99", |b| {
        let mut h = HdrHistogram::new();
        for i in 1..=10_000u64 {
            h.record((i * 17) % 33_000);
        }
        b.iter(|| {
            let p50 = h.p50();
            let p95 = h.p95();
            let p99 = h.p99();
            black_box((p50, p95, p99));
        });
    });

    // Added benchmarks (fresh state, after existing benches).
    c.bench_function("perf_metrics_rolling_window_push", |b| {
        let mut w = RollingWindow::<120>::new();
        let mut v = 16_000u64;
        b.iter(|| {
            v = v.wrapping_add(13) & 0x7FFF;
            w.push(black_box(v));
        });
    });

    c.bench_function("perf_metrics_format_json", |b| {
        let mut pm = PerfMetrics::default();
        for i in 1..=1_000u64 {
            pm.record_frame_us((i * 17) % 16_000, i * 16_000_000);
        }
        let mut buf = String::with_capacity(1024);
        b.iter(|| {
            pm.format_json(&mut buf);
            black_box(buf.len());
        });
    });
}

criterion_group!(benches, bench_perf_metrics);
criterion_main!(benches);
