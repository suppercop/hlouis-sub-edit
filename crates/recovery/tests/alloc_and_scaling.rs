//! Zero-allocation diff-counting hot path test for `recovery`.

use recovery::count_diff_lines;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};

struct CountingAlloc;
static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    // Count only allocations made by the measuring thread, not libtest's own threads
    // (output capture, result printing), which made this test flaky in full-workspace runs.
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

#[test]
fn count_diff_lines_zero_alloc() {
    let a = "line1\nline2\nline3\n";
    let b = "line1\nline2_mod\nline3\n";
    let before = ALLOC_COUNT.load(Ordering::Relaxed);
    COUNTING.with(|c| c.set(true));
    let mut results = [0usize; 1_000];
    for r in &mut results {
        *r = std::hint::black_box(count_diff_lines(a, b));
    }
    COUNTING.with(|c| c.set(false));
    let after = ALLOC_COUNT.load(Ordering::Relaxed);
    assert!(results.iter().all(|&r| r == 1));
    assert_eq!(after - before, 0);
}
