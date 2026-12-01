//! Zero-allocation lookup/formatting & scaling tests for `i18n-catalog`.

use i18n_catalog::{Catalog, Locale};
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

fn hot_path_lookup_and_format_zero_alloc() {
    let vi = Catalog::for_locale(Locale::Vi);
    let mut out = String::with_capacity(256);

    let before = allocs();
    COUNTING.with(|c| c.set(true));
    for _ in 0..1_000 {
        let m = vi.get("grid-col-start");
        assert!(m.is_some());
        assert!(vi.format_into(
            "status-selected-count",
            &[("selected", "12"), ("total", "500")],
            &mut out
        ));
    }
    COUNTING.with(|c| c.set(false));
    let after = allocs();
    assert_ne!(out.len(), 0);
    assert_eq!(
        after - before,
        0,
        "i18n-catalog lookup/format allocated {} times",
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

fn scaling_n_vs_2n_lookups() {
    let en = Catalog::for_locale(Locale::En);
    let keys = [
        "menu-file",
        "grid-col-cps",
        "dlg-shift-title",
        "prefs-eye-comfort",
        "err-mkv-zero-events",
    ];

    let d1 = measure_min_ns(|| {
        for i in 0..20_000usize {
            let _ = std::hint::black_box(en.get(keys[i % keys.len()]));
        }
    });
    let d2 = measure_min_ns(|| {
        for i in 0..40_000usize {
            let _ = std::hint::black_box(en.get(keys[i % keys.len()]));
        }
    });

    assert!(d2 <= d1 * 4, "expected O(n) scaling: n={d1}ns, 2n={d2}ns");
}

#[test]
fn zero_alloc_hot_path_and_scaling() {
    hot_path_lookup_and_format_zero_alloc();
    scaling_n_vs_2n_lookups();
}
