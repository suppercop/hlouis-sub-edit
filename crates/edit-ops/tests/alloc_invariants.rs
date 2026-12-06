//! CPU-independent zero-allocation invariant tests for `edit-ops::event_metrics`.

mod ffi {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    pub struct CountingAlloc;

    std::thread_local! {
        static COUNTING: Cell<bool> = const { Cell::new(false) };
        static ALLOCS: Cell<usize> = const { Cell::new(0) };
    }

    pub fn measure<T>(f: impl FnOnce() -> T) -> (T, usize) {
        let _ = ALLOCS.try_with(|c| c.set(0));
        let _ = COUNTING.try_with(|flag| flag.set(true));
        let out = f();
        let _ = COUNTING.try_with(|flag| flag.set(false));
        let count = ALLOCS.try_with(Cell::get).unwrap_or(0);
        (out, count)
    }

    #[inline]
    fn record_if_active() {
        let _ = COUNTING.try_with(|flag| {
            if flag.get() {
                let _ = ALLOCS.try_with(|c| c.set(c.get().saturating_add(1)));
            }
        });
    }

    // SAFETY: Delegates allocations to `std::alloc::System` and counts allocations made inside
    // `ffi::measure` on the calling thread.
    unsafe impl GlobalAlloc for CountingAlloc {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            record_if_active();
            // SAFETY: Forwards `GlobalAlloc::alloc` to `System`.
            unsafe { System.alloc(layout) }
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            record_if_active();
            // SAFETY: Forwards `GlobalAlloc::alloc_zeroed` to `System`.
            unsafe { System.alloc_zeroed(layout) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            // SAFETY: Forwards `GlobalAlloc::dealloc` to `System`.
            unsafe { System.dealloc(ptr, layout) }
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            record_if_active();
            // SAFETY: Forwards `GlobalAlloc::realloc` to `System`.
            unsafe { System.realloc(ptr, layout, new_size) }
        }
    }
}

#[global_allocator]
static GLOBAL: ffi::CountingAlloc = ffi::CountingAlloc;

use ass_core::{AssEvent, AssTime, ScriptFile};
use edit_ops::visual::{ScriptCoords, VisualEditOp, apply_visual_op_into};
use edit_ops::{CpsOptions, event_metrics};

#[test]
fn event_metrics_zero_allocations() {
    let ev = AssEvent::dialogue(
        AssTime::from_cs(100),
        AssTime::from_cs(350),
        r"{\an8\k30}Tiếng Việt sample\Nwith tags {\fs40}here".to_owned(),
    );
    let opts = CpsOptions::default();

    let _ = event_metrics(&ev, opts);
    let (total_chars, allocs) = ffi::measure(|| {
        let mut acc = 0usize;
        for _ in 0..500 {
            acc += event_metrics(&ev, opts).char_count;
        }
        acc
    });
    assert!(total_chars > 0);
    assert_eq!(allocs, 0, "event_metrics allocated {allocs} times");
}

#[test]
fn visual_rotate_xy_and_scale_zero_allocations() {
    let script = ScriptFile::new_default();
    let coords = ScriptCoords::from_script(&script, 1920.0, 1080.0, 16.0 / 9.0);
    let rot_ev = AssEvent::dialogue(
        AssTime::from_cs(0),
        AssTime::from_cs(200),
        r"{\frx10\fry20}Hello",
    );
    let scale_ev = AssEvent::dialogue(
        AssTime::from_cs(0),
        AssTime::from_cs(200),
        r"{\fscx100\fscy100}Hello",
    );
    let mut tag_scratch = String::with_capacity(64);
    let mut out = String::with_capacity(128);

    // Warm buffers once, then verify single-pass fused tag updates allocate 0 times.
    apply_visual_op_into(
        &script,
        &rot_ev,
        rot_ev.text(),
        true,
        &coords,
        500,
        &VisualEditOp::RotateXY {
            abs_x: 25.0,
            abs_y: -15.0,
            delta_x: 0.0,
            delta_y: 0.0,
        },
        &mut tag_scratch,
        &mut out,
    );
    apply_visual_op_into(
        &script,
        &scale_ev,
        scale_ev.text(),
        true,
        &coords,
        500,
        &VisualEditOp::Scale {
            scale_x: 150.0,
            scale_y: 120.0,
            ratio_x: 1.0,
            ratio_y: 1.0,
        },
        &mut tag_scratch,
        &mut out,
    );

    let ((), allocs) = ffi::measure(|| {
        for _ in 0..100 {
            apply_visual_op_into(
                &script,
                &rot_ev,
                rot_ev.text(),
                true,
                &coords,
                500,
                &VisualEditOp::RotateXY {
                    abs_x: 25.0,
                    abs_y: -15.0,
                    delta_x: 0.0,
                    delta_y: 0.0,
                },
                &mut tag_scratch,
                &mut out,
            );
            apply_visual_op_into(
                &script,
                &scale_ev,
                scale_ev.text(),
                true,
                &coords,
                500,
                &VisualEditOp::Scale {
                    scale_x: 150.0,
                    scale_y: 120.0,
                    ratio_x: 1.0,
                    ratio_y: 1.0,
                },
                &mut tag_scratch,
                &mut out,
            );
        }
    });
    assert_eq!(
        allocs, 0,
        "RotateXY/Scale hot path allocated {allocs} times"
    );
}
