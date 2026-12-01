//! Zero-allocation per-tick, scrub-coalescing, WSOLA stretcher & scaling tests for `playback`.

use keyframes::Timecodes;
use playback::{AudioTimeStretcher, Clock, PlaybackConfig, PlaybackController, WsolaTimeStretcher};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::time::Instant;

struct CountingAlloc;

thread_local! {
    // Count allocations on the test thread only so libtest harness threads never cause flaky failures.
    static ALLOC_COUNT: Cell<usize> = const { Cell::new(0) };
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

#[allow(unsafe_code)]
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOC_COUNT.try_with(|c| c.set(c.get().saturating_add(1)));
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

fn allocs() -> usize {
    ALLOC_COUNT.with(Cell::get)
}

struct MockClock(Cell<u64>);
impl Clock for MockClock {
    fn now_ns(&self) -> u64 {
        self.0.get()
    }
}

fn hot_path_tick_and_scrub_zero_alloc() {
    let tc = Timecodes::from_cfr(24_000, 1_001).unwrap();
    let kfs: Vec<u32> = (0..1_000).map(|i| i * 24).collect();
    let mut pb = PlaybackController::new(tc, 24_000, kfs, PlaybackConfig::default());
    let clk = MockClock(Cell::new(0));
    pb.play(&clk);
    let mut queue = [0u32; 8];

    let before = allocs();
    for i in 0..1_000u64 {
        clk.0.set(i * 16_666_666);
        let d = pb.tick(&clk, &mut queue);
        assert!(d.decode_request_count <= 8);
    }
    for f in 0..1_000u32 {
        pb.scrub_to_frame(f * 10);
    }
    let _ = pb.tick(&clk, &mut queue);
    let after = allocs();
    assert_eq!(
        after - before,
        0,
        "playback tick/scrub hot path allocated {} times",
        after - before
    );
}

fn wsola_stretcher_zero_alloc() {
    let mut stretcher = WsolaTimeStretcher::new(48_000, 2);
    stretcher.set_speed(1.5);
    let input: Vec<f32> = (0..960 * 2)
        .map(|i| ((i as f32) * 0.05).sin() * 0.5)
        .collect();
    let mut output = vec![0.0f32; 480 * 2];

    let before = allocs();
    for _ in 0..50 {
        let _ = stretcher.process(&input, &mut output);
    }
    let after = allocs();
    assert_eq!(
        after - before,
        0,
        "WSOLA stretcher allocated {} times during process()",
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

fn scaling_n_vs_2n_scrub_and_keyframe_seek() {
    let tc1 = Timecodes::from_cfr(24_000, 1_001).unwrap();
    let tc2 = Timecodes::from_cfr(24_000, 1_001).unwrap();
    let kfs1: Vec<u32> = (0..5_000).map(|i| i * 24).collect();
    let kfs2: Vec<u32> = (0..10_000).map(|i| i * 24).collect();
    let mut pb1 = PlaybackController::new(tc1, 120_000, kfs1, PlaybackConfig::default());
    let mut pb2 = PlaybackController::new(tc2, 240_000, kfs2, PlaybackConfig::default());

    let d1 = measure_min_ns(|| {
        for i in 0..1_000u32 {
            pb1.scrub_to_frame(i * 10);
            let _ = pb1.seek_keyframe(true);
        }
    });
    let d2 = measure_min_ns(|| {
        for i in 0..2_000u32 {
            pb2.scrub_to_frame(i * 10);
            let _ = pb2.seek_keyframe(true);
        }
    });

    assert!(
        d2 <= d1 * 5,
        "expected O(n log K) scaling: n={d1}ns, 2n={d2}ns"
    );
}

#[test]
fn zero_alloc_hot_path_and_scaling() {
    hot_path_tick_and_scrub_zero_alloc();
    wsola_stretcher_zero_alloc();
    scaling_n_vs_2n_scrub_and_keyframe_seek();
}
