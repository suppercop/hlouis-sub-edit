//! Zero-allocation steady-state get/insert & scaling tests for `frame-cache`.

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

    #[allow(unsafe_code)]
    unsafe impl GlobalAlloc for CountingAlloc {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            record_if_active();
            unsafe { System.alloc(layout) }
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            record_if_active();
            unsafe { System.alloc_zeroed(layout) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            unsafe { System.dealloc(ptr, layout) }
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            record_if_active();
            unsafe { System.realloc(ptr, layout, new_size) }
        }
    }
}

#[global_allocator]
static GLOBAL: ffi::CountingAlloc = ffi::CountingAlloc;

use frame_cache::{FrameCache, SharedFrameCache, StepDirection};
use std::sync::Arc;
use std::time::Instant;

#[test]
fn hot_path_steady_state_zero_alloc() {
    let frame_bytes = 4096;
    let mut cache = FrameCache::new(16 * frame_bytes, frame_bytes);
    // Warm up cache + buffer pool completely (16 slots + 1 evicted into pool).
    for f in 0..18u32 {
        let mut buf = cache.acquire_buffer(frame_bytes);
        if let Some(inner) = Arc::get_mut(&mut buf) {
            inner.frame_number = f;
            inner.is_keyframe = f % 8 == 0;
        }
        assert!(cache.insert(buf));
    }

    let mut plan = [0u32; 8];
    let kfs = [0u32, 8, 16, 24, 32, 40, 48];

    let ((), allocs) = ffi::measure(|| {
        for f in 18..500u32 {
            // Acquire pooled buffer, populate metadata, insert (evicts LRU into pool), then get.
            let mut buf = cache.acquire_buffer(frame_bytes);
            if let Some(inner) = Arc::get_mut(&mut buf) {
                inner.frame_number = f;
                inner.is_keyframe = f % 24 == 0;
            }
            assert!(cache.insert(buf));
            let got = cache.get(f);
            assert!(got.is_some());
            drop(got); // Drop UI ref before next eviction recycles it.
            let _ = cache.plan_prefetch(f, 1000, StepDirection::Forward, &kfs, &mut plan);
            assert!(cache.current_bytes() <= cache.budget_bytes());
        }
    });
    assert_eq!(
        allocs, 0,
        "frame-cache steady-state get/insert/prefetch allocated {allocs} times"
    );
}

#[test]
fn shared_cache_steady_state_zero_alloc() {
    let frame_bytes = 4096;
    let cache = SharedFrameCache::new(16 * frame_bytes, frame_bytes);
    for f in 0..18u32 {
        let mut buf = cache.acquire_buffer(frame_bytes);
        if let Some(inner) = Arc::get_mut(&mut buf) {
            inner.frame_number = f;
            inner.is_keyframe = f % 8 == 0;
        }
        assert!(cache.insert(buf));
    }

    let ((), allocs) = ffi::measure(|| {
        for f in 18..200u32 {
            let mut buf = cache.acquire_buffer(frame_bytes);
            if let Some(inner) = Arc::get_mut(&mut buf) {
                inner.frame_number = f;
                inner.is_keyframe = f % 24 == 0;
            }
            assert!(cache.insert(buf));
            let got = cache.get(f);
            assert!(got.is_some());
            drop(got);
        }
    });
    assert_eq!(
        allocs, 0,
        "SharedFrameCache steady-state allocated {allocs} times"
    );
}

#[test]
fn scaling_n_vs_2n_get_insert() {
    let frame_bytes = 1024;
    let mut c1 = FrameCache::new(64 * frame_bytes, frame_bytes);
    let mut c2 = FrameCache::new(128 * frame_bytes, frame_bytes);
    for f in 0..64u32 {
        let mut b = c1.acquire_buffer(frame_bytes);
        Arc::get_mut(&mut b).unwrap().frame_number = f;
        c1.insert(b);
    }
    for f in 0..128u32 {
        let mut b = c2.acquire_buffer(frame_bytes);
        Arc::get_mut(&mut b).unwrap().frame_number = f;
        c2.insert(b);
    }

    let measure_min_ns = |f: &mut dyn FnMut()| -> u128 {
        f();
        (0..5)
            .map(|_| {
                let t = Instant::now();
                f();
                t.elapsed().as_nanos().max(1)
            })
            .min()
            .unwrap_or(1)
    };
    let d1 = measure_min_ns(&mut || {
        for i in 0..5_000u32 {
            let _ = std::hint::black_box(c1.get(i % 64));
        }
    });
    let d2 = measure_min_ns(&mut || {
        for i in 0..10_000u32 {
            let _ = std::hint::black_box(c2.get(i % 128));
        }
    });
    assert!(d2 <= d1 * 5, "expected O(1) per op: n={d1}ns, 2n={d2}ns");
}
