use criterion::{Criterion, criterion_group, criterion_main};
use perf_report::{BenchmarkRow, parse_bench_ui_output, render_markdown_report};
use std::hint::black_box;

fn bench_perf_report(c: &mut Criterion) {
    let rows: Vec<BenchmarkRow> = (0..50)
        .map(|i| BenchmarkRow {
            name: format!("bench_{i}"),
            measured_us: 123.4,
            ceiling_us: Some(500.0),
            aegisub_us: Some(2_000.0),
        })
        .collect();
    c.bench_function("perf_report_render_50_rows", |b| {
        b.iter(|| black_box(render_markdown_report(black_box(&rows), None)));
    });

    // Added benchmark (fresh state, after existing bench).
    let ui_sample = "Metric Count p50 p95 p99 Worst\n\
                     frame_time 460 1824 2496 2624 3900\n\
                     keystroke_to_present 220 1824 1888 1888 3000\n\
                     seek_latency 120 1312 2496 2496 3796\n";
    c.bench_function("perf_report_parse_bench_ui", |b| {
        b.iter(|| black_box(parse_bench_ui_output(black_box(ui_sample))));
    });
}

criterion_group!(benches, bench_perf_report);
criterion_main!(benches);
