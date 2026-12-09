//! Zero-allocation field update + validation & scaling tests for `dialogs-model`.

use dialogs_model::{
    DialogsState, StyleManagerAction, is_whitespace_only_outside_tags, next_translatable_index,
};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

struct CountingAlloc;

static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static COUNTING: Cell<bool> = const { Cell::new(false) };
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

#[allow(unsafe_code)]
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if COUNTING.try_with(Cell::get).unwrap_or(false) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

fn allocs() -> usize {
    ALLOC_COUNT.load(Ordering::Relaxed)
}

fn hot_path_field_updates_and_validation_zero_alloc() {
    let mut state = DialogsState::default();
    state.find_replace.query.push_str("hello");
    state.jump_to.total_frames = 50_000;

    let before = allocs();
    COUNTING.with(|c| c.set(true));
    for i in 1..=500u32 {
        assert!(state.shift_times.set_time_cs(i * 10).is_ok());
        assert!(state.tpp.set_adjacent_bias(0.5).is_ok());
        assert!(state.find_replace.validate().is_ok());
        assert!(state.select_lines.validate().is_ok());
        assert!(state.resample.set_dest_resolution(1920, 1080).is_ok());
        let _ = state.style_manager.can_execute(StyleManagerAction::New);
        assert!(state.fonts_check.validate().is_ok());
        assert!(state.jump_to.set_frame(i).is_ok());
        assert!(state.properties.validate().is_ok());
        let _ = std::hint::black_box(is_whitespace_only_outside_tags(r"{\pos(1,2)}   {\i1}ok"));
        let _ = std::hint::black_box(next_translatable_index(3, 0, true, true, |idx| match idx {
            0 => Some("one"),
            1 => Some("   "),
            _ => Some("two"),
        }));
    }
    COUNTING.with(|c| c.set(false));
    let after = allocs();
    assert_eq!(
        after - before,
        0,
        "dialogs-model validation hot path allocated {} times",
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

fn scaling_n_vs_2n_validation() {
    let mut state = DialogsState::default();
    state.jump_to.total_frames = 100_000;

    let d1 = measure_min_ns(|| {
        for i in 1..=10_000u32 {
            let _ = std::hint::black_box(state.resample.set_dest_resolution(1280 + (i % 640), 720));
            let _ = std::hint::black_box(state.jump_to.set_frame(i));
        }
    });
    let d2 = measure_min_ns(|| {
        for i in 1..=20_000u32 {
            let _ = std::hint::black_box(state.resample.set_dest_resolution(1280 + (i % 640), 720));
            let _ = std::hint::black_box(state.jump_to.set_frame(i));
        }
    });

    assert!(d2 <= d1 * 4, "expected O(n) scaling: n={d1}ns, 2n={d2}ns");
}

#[test]
fn zero_alloc_hot_path_and_scaling() {
    hot_path_field_updates_and_validation_zero_alloc();
    scaling_n_vs_2n_validation();
}
