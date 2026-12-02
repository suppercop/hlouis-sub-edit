//! Zero-allocation page-metadata lookup test for `ui-preferences`.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use ui_preferences::PrefsPage;

struct CountingAlloc;

thread_local! {
    static ALLOC_COUNT: Cell<usize> = const { Cell::new(0) };
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

#[allow(unsafe_code)]
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOC_COUNT.with(|c| c.set(c.get().wrapping_add(1)));
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[test]
fn zero_alloc_page_key_lookup() {
    let before = ALLOC_COUNT.with(Cell::get);
    for _ in 0..1_000 {
        for p in PrefsPage::ALL {
            let _ = std::hint::black_box(p.ftl_key());
        }
    }
    let after = ALLOC_COUNT.with(Cell::get);
    assert_eq!(after - before, 0);
}
