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
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

#[allow(unsafe_code)]
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = THREAD_ALLOC_COUNT.try_with(|c| c.set(c.get().wrapping_add(1)));
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

fn allocs() -> usize {
    THREAD_ALLOC_COUNT.with(Cell::get)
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
