use criterion::{Criterion, criterion_group, criterion_main};
use log_window::{LogLevel, LogRecord, RingLogBuffer};
use std::hint::black_box;

fn bench_log_window(c: &mut Criterion) {
    let buf = RingLogBuffer::new(4096);
    c.bench_function("log_window_ring_push", |b| {
        let mut i = 0u64;
        b.iter(|| {
            i += 1;
            buf.push(LogRecord {
                timestamp_ms: i,
                level: LogLevel::Info,
                target: String::new(),
                message: String::new(),
            });
            black_box(buf.len());
        });
    });
}

fn bench_log_window_extra(c: &mut Criterion) {
    use egui::{Pos2, RawInput, Rect, Vec2};
    use i18n_catalog::{Catalog, Locale};
    use log_window::{LogWindowState, redact_personal_paths, show_log_window};
    use settings::AppSettings;
    use std::fmt::Write as _;

    let buf = RingLogBuffer::new(4096);
    for i in 0..4096u64 {
        let level = match i % 5 {
            0 => LogLevel::Trace,
            1 => LogLevel::Debug,
            2 => LogLevel::Info,
            3 => LogLevel::Warn,
            _ => LogLevel::Error,
        };
        buf.push(LogRecord {
            timestamp_ms: i * 10,
            level,
            target: if i % 4 == 0 {
                "mkv_subs".to_owned()
            } else {
                "ass_core".to_owned()
            },
            message: format!("Processed packet #{i} cleanly"),
        });
    }

    c.bench_function("log_window_snapshot_filtered_4096", |b| {
        b.iter(|| {
            let rows = buf.snapshot_filtered(LogLevel::Warn, "mkv", "packet");
            black_box(rows.len());
        });
    });

    let mut sample_report = String::with_capacity(128 * 96);
    for i in 0..128u32 {
        let _ = writeln!(
            sample_report,
            "[1000] INFO  [ass_core] Opened C:\\Users\\Alice\\Videos\\ep{i:02}.mkv and /home/bob/sub{i:02}.ass"
        );
    }
    c.bench_function("log_window_redact_paths_128_lines", |b| {
        b.iter(|| {
            let out = redact_personal_paths(black_box(&sample_report));
            black_box(out.len());
        });
    });

    let mut state = LogWindowState::default();
    let settings = AppSettings::default();
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    let raw = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(720.0, 420.0))),
        ..Default::default()
    };
    c.bench_function("log_window_frame_4096_cached", |b| {
        b.iter(|| {
            let out = ctx.run_ui(raw.clone(), |ui| {
                show_log_window(ui, &mut state, &buf, &settings, "0.1.0", &cat);
            });
            black_box(out.shapes.len());
        });
    });
}

criterion_group!(benches, bench_log_window, bench_log_window_extra);
criterion_main!(benches);
