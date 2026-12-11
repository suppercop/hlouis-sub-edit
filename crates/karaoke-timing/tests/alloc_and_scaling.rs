//! Zero-allocation drag-update test for `karaoke-timing`.

use ass_core::{AssEvent, AssTime};
use karaoke_timing::KaraokeTimingController;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::fmt::Write as _;

struct CountingAlloc;

// Per thread: the test harness allocates on its own threads while a test runs.
thread_local! {
    static THREAD_ALLOC_COUNT: Cell<usize> = const { Cell::new(0) };
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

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

#[test]
fn update_drag_boundary_is_zero_allocation() {
    let mut text = String::with_capacity(200 * 12);
    for i in 0..200u32 {
        let _ = write!(text, "{{\\k15}}s{i}");
    }
    let ev = AssEvent::dialogue(AssTime::from_cs(0), AssTime::from_cs(3000), text);
    let keyframes: Vec<i64> = (0..1_000).map(|i| i * 300).collect();

    let mut ctrl = KaraokeTimingController::from_event(0, &ev);
    ctrl.begin_drag_boundary(100).expect("begin");

    let before = allocs();
    for step in 0..500i64 {
        let t = 14_900 + (step % 20) * 10;
        let _ = ctrl.update_drag_boundary(t, &keyframes, 30, false);
        let _ = ctrl.update_drag_boundary(t, &[], 0, true);
        let _ = ctrl.update_drag_boundary_shift(t, &keyframes, 30, false, true);
    }
    let after = allocs();

    assert_eq!(
        after - before,
        0,
        "update_drag_boundary allocated {} times",
        after - before
    );
}
