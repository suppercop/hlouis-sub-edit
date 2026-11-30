use criterion::{Criterion, criterion_group, criterion_main};
use recovery::{
    FaultMode, atomic_save_with_fsync, compute_line_diff, count_diff_lines,
    list_recoverable_scripts,
};
use std::hint::black_box;

fn bench_recovery(c: &mut Criterion) {
    let a = "Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Line A\n".repeat(1_000);
    let mut b = a.clone();
    b.push_str("Dialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,Line B\n");
    c.bench_function("recovery_diff_1000_lines", |bench| {
        bench.iter(|| {
            black_box(count_diff_lines(black_box(&a), black_box(&b)));
        });
    });

    // Additional benchmarks for unbenched hot paths (fresh state, appended after existing bench).
    let a_mid = "Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Line A\n".repeat(1_000);
    let mut b_append = a_mid.clone();
    b_append.push_str("Dialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,Line B\n");
    c.bench_function("compute_line_diff_1000_lines_append", |bench| {
        bench.iter(|| {
            black_box(compute_line_diff(black_box(&a_mid), black_box(&b_append)));
        });
    });

    let b_insert = format!("Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,Inserted\n{a_mid}");
    c.bench_function("compute_line_diff_1000_lines_insert_start", |bench| {
        bench.iter(|| {
            black_box(compute_line_diff(black_box(&a_mid), black_box(&b_insert)));
        });
    });

    let scan_dir = tempfile::tempdir().expect("tempdir for scan bench");
    let script_body = format!(
        "[Script Info]\nTitle: Bench\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n{}",
        "Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Benchmark event line\n".repeat(500)
    );
    for i in 0..10 {
        std::fs::write(
            scan_dir
                .path()
                .join(format!("ep{i:02}.AUTOSAVE.170000000{i}.ass")),
            script_body.as_bytes(),
        )
        .expect("write bench ass");
    }
    c.bench_function("list_recoverable_scripts_10x500_events", |bench| {
        bench.iter(|| {
            black_box(list_recoverable_scripts(black_box(scan_dir.path())).expect("scan"));
        });
    });

    let save_dir = tempfile::tempdir().expect("tempdir for save bench");
    let save_target = save_dir.path().join("bench_target.ass");
    let payload = vec![b'A'; 4096];
    c.bench_function("atomic_save_with_fsync_4kb", |bench| {
        bench.iter(|| {
            atomic_save_with_fsync(
                black_box(&save_target),
                black_box(&payload),
                FaultMode::None,
            )
            .expect("atomic save");
        });
    });
}

criterion_group!(benches, bench_recovery);
criterion_main!(benches);
