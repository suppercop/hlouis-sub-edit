//! Zero-allocation real-time safety test for `audio-eq`.

use audio_eq::{AudioEqProcessor, EqPreset, GraphicEq};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};

struct CountingAlloc;

static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static TRACK_THIS_THREAD: Cell<bool> = const { Cell::new(false) };
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

#[allow(unsafe_code)]
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let tracked = TRACK_THIS_THREAD.try_with(Cell::get).unwrap_or(false);
        if tracked {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[test]
fn process_is_zero_allocation_across_steady_and_ramping() {
    let mut eq = GraphicEq::new(48_000, 2);
    eq.set_enabled(true);
    let mut buf: Vec<f32> = (0..480 * 2)
        .map(|i| ((i as f32) * 0.05).sin() * 0.5)
        .collect();

    ALLOC_COUNT.store(0, Ordering::SeqCst);
    TRACK_THIS_THREAD.with(|flag| flag.set(true));

    // 1. Parameter change + 20 ms smoothing ramp.
    eq.apply_preset(EqPreset::DialogueClarity);
    for _ in 0..5 {
        eq.process(&mut buf, 2, 48_000);
    }
    // 2. Steady-state processing.
    for _ in 0..20 {
        eq.process(&mut buf, 2, 48_000);
    }
    // 3. Switch preset + ramp again.
    eq.apply_preset(EqPreset::ActionDramatic);
    for _ in 0..5 {
        eq.process(&mut buf, 2, 48_000);
    }
    // 4. Sample rate change in-place (recomputes coefficients without allocating).
    eq.process(&mut buf, 2, 44_100);
    // 5. Return to Flat bypass.
    eq.apply_preset(EqPreset::Flat);
    for _ in 0..5 {
        eq.process(&mut buf, 2, 44_100);
    }

    TRACK_THIS_THREAD.with(|flag| flag.set(false));
    let count = ALLOC_COUNT.load(Ordering::SeqCst);
    assert_eq!(count, 0, "GraphicEq::process() allocated {count} times");
}
