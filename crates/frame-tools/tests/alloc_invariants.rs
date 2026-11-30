//! CPU-independent zero-allocation invariant tests for `frame-tools` fast paths.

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

use frame_tools::{
    snap_to_video_frames_in_place, transform_framerate_in_place, transform_text_time_tags,
};
use keyframes::Timecodes;

#[test]
fn plain_and_identity_fast_paths_make_zero_allocations() {
    let tc24 = match Timecodes::from_cfr(24_000, 1_001) {
        Ok(tc) => tc,
        Err(err) => panic!("cfr init failed: {err}"),
    };
    let tc25 = match Timecodes::from_cfr(25, 1) {
        Ok(tc) => tc,
        Err(err) => panic!("cfr init failed: {err}"),
    };

    let mut plain_script = ass_core::parse_ass(
        "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Plain line\n",
    )
    .value;

    let ((), allocs) = ffi::measure(|| {
        for _ in 0..1_000 {
            assert!(
                transform_text_time_tags(
                    "Plain text without override blocks",
                    1_000,
                    2_000,
                    960,
                    1_920,
                    &tc24,
                    &tc25,
                )
                .is_none()
            );
            assert!(
                transform_text_time_tags(
                    r"{\fad(100,200)\move(0,0,100,100,0,500)\t(0,500,\fs60)\k50}Tagged",
                    1_000,
                    2_000,
                    1_000,
                    2_000,
                    &tc24,
                    &tc24,
                )
                .is_none()
            );
        }
        let _ = snap_to_video_frames_in_place(&mut plain_script, None, &tc24);
        let _ = transform_framerate_in_place(&mut plain_script, &tc24, &tc25);
    });
    assert_eq!(allocs, 0, "frame-tools fast paths allocated {allocs} times");
}
