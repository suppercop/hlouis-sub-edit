//! Zero-allocation dialog-state checks & scaling tests for `ui-dialogs`.

use dialogs_model::DialogsState;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::time::Instant;
use ui_dialogs::{ActiveDialog, PrefsPage};

struct CountingAlloc;

// Per thread: the test harness allocates on its own threads while a test runs.
thread_local! {
    static THREAD_ALLOC_COUNT: Cell<usize> = const { Cell::new(0) };
    static THREAD_ALLOC_BYTES: Cell<usize> = const { Cell::new(0) };
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

#[allow(unsafe_code)]
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = THREAD_ALLOC_COUNT.try_with(|c| c.set(c.get().wrapping_add(1)));
        let _ = THREAD_ALLOC_BYTES.try_with(|b| b.set(b.get().wrapping_add(layout.size())));
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

fn allocs() -> usize {
    THREAD_ALLOC_COUNT.with(Cell::get)
}

fn alloc_bytes() -> usize {
    THREAD_ALLOC_BYTES.with(Cell::get)
}

fn hot_path_zero_alloc() {
    let mut models = DialogsState::default();
    let before = allocs();
    for i in 1..=1_000u32 {
        assert!(models.shift_times.set_time_cs(i).is_ok());
        assert!(models.resample.set_dest_resolution(1920, 1080).is_ok());
        let _ = std::hint::black_box((ActiveDialog::Preferences, PrefsPage::Appearance));
    }
    let after = allocs();
    assert_eq!(
        after - before,
        0,
        "ui-dialogs hot path allocated {} times",
        after - before
    );
}

fn measure_min_ns(mut f: impl FnMut()) -> u128 {
    f();
    (0..5)
        .map(|_| {
            let t = Instant::now();
            f();
            t.elapsed().as_nanos().max(1)
        })
        .min()
        .unwrap_or(1)
}

fn scaling_n_vs_2n() {
    let mut models = DialogsState::default();
    let d1 = measure_min_ns(|| {
        for i in 1..=10_000u32 {
            let _ = std::hint::black_box(models.shift_times.set_time_cs(i));
        }
    });
    let d2 = measure_min_ns(|| {
        for i in 1..=20_000u32 {
            let _ = std::hint::black_box(models.shift_times.set_time_cs(i));
        }
    });

    assert!(d2 <= d1 * 4, "expected O(n) scaling: n={d1}ns, 2n={d2}ns");
}

#[test]
fn zero_alloc_hot_path_and_scaling() {
    hot_path_zero_alloc();
    scaling_n_vs_2n();
}

#[test]
fn w19_r24_resample_ycbcr_combo_zero_extra_allocs_per_frame() {
    let ctx = egui::Context::default();
    let mut host = ui_dialogs::DialogHostState::new();
    host.open = Some(ActiveDialog::Resample);
    let mut settings = settings::AppSettings::default();
    let cmds = commands::CommandRegistry::new_default();
    let pal = theme::palette(theme::ThemeSpec::Dark);
    let cat = i18n_catalog::Catalog::for_locale(i18n_catalog::Locale::En);

    let mut run_steady = |ycbcr: Option<String>| -> (usize, usize) {
        host.models.resample.ycbcr_matrix = ycbcr;
        // Warm up caches and settle modal reveal.
        let mut t = 10.0_f64;
        for _ in 0..8 {
            t += 0.1;
            let ri = egui::RawInput {
                time: Some(t),
                ..Default::default()
            };
            let mut out = ctx.run_ui(ri, |ui| {
                let _ = ui_dialogs::show_active_dialog(
                    ui,
                    &mut host,
                    &mut settings,
                    &cmds,
                    None,
                    &pal,
                    &cat,
                );
            });
            out.textures_delta.clear();
        }
        let mut min_allocs = usize::MAX;
        let mut min_bytes = usize::MAX;
        for _ in 0..10 {
            t += 0.1;
            let ri = egui::RawInput {
                time: Some(t),
                ..Default::default()
            };
            let mut frame_allocs = 0usize;
            let mut frame_bytes = 0usize;
            let mut out = ctx.run_ui(ri, |ui| {
                let before = allocs();
                let before_b = alloc_bytes();
                let _ = ui_dialogs::show_active_dialog(
                    ui,
                    &mut host,
                    &mut settings,
                    &cmds,
                    None,
                    &pal,
                    &cat,
                );
                frame_allocs = allocs() - before;
                frame_bytes = alloc_bytes() - before_b;
            });
            out.textures_delta.clear();
            min_allocs = min_allocs.min(frame_allocs);
            min_bytes = min_bytes.min(frame_bytes);
        }
        (min_allocs, min_bytes)
    };

    let (short_allocs, short_bytes) = run_steady(Some("TV.709".to_owned()));
    let (long_allocs, long_bytes) = run_steady(Some("M".repeat(4096)));
    assert!(
        long_allocs <= short_allocs && long_bytes <= short_bytes,
        "Resample YCbCr combo allocated extra heap memory per frame: long=({long_allocs}, {long_bytes}B), short=({short_allocs}, {short_bytes}B)"
    );
}
