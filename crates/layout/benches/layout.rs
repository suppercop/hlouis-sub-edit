use criterion::{Criterion, criterion_group, criterion_main};
use layout::{LayoutState, LayoutStore, MonitorKey, Rect, WorkspacePreset};
use std::hint::black_box;

fn bench_layout(c: &mut Criterion) {
    let state = LayoutState::default();

    c.bench_function("layout_compute_full_workspace", |b| {
        b.iter(|| {
            let r = state.compute(black_box(2560.0), black_box(1440.0), black_box(1.25));
            black_box(r);
        });
    });

    let aspect_state = LayoutState {
        video_aspect: Some(16.0 / 9.0),
        ..LayoutState::default()
    };
    c.bench_function("layout_compute_with_video_aspect", |b| {
        b.iter(|| {
            let r = aspect_state.compute(black_box(2560.0), black_box(1440.0), black_box(1.25));
            black_box(r);
        });
    });

    let subs_state = LayoutState::from_preset(WorkspacePreset::SubsOnly);
    c.bench_function("layout_compute_subs_only", |b| {
        b.iter(|| {
            let r = subs_state.compute_logical(black_box(1920.0), black_box(1080.0));
            black_box(r);
        });
    });

    let mut store = LayoutStore::default();
    let key = MonitorKey {
        monitor_id: "DISPLAY1".to_owned(),
        width_px: 1920,
        height_px: 1080,
        dpi_percent: 125,
    };
    let mut detached = LayoutState::default();
    detached.detached_video.detached = true;
    detached.detached_video.x = 2400.0;
    detached.detached_video.y = 900.0;
    store.save(key.clone(), detached);
    let work_area = Rect {
        x: 0.0,
        y: 0.0,
        w: 1920.0,
        h: 1080.0,
    };
    c.bench_function("layout_store_restore_clamped", |b| {
        b.iter(|| {
            let r = store.restore(black_box(&key), black_box(work_area));
            black_box(r);
        });
    });
}

criterion_group!(benches, bench_layout);
criterion_main!(benches);
