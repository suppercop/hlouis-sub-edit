//! Zero-allocation record/query & scaling tests for `perf-metrics`.

use perf_metrics::{HdrHistogram, PerfMetrics};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::hint::black_box;
use std::time::Instant;

struct CountingAlloc;

thread_local! {
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    static ALLOC_COUNT: Cell<usize> = const { Cell::new(0) };
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

#[allow(unsafe_code)]
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if COUNTING.try_with(Cell::get).unwrap_or(false) {
            let _ = ALLOC_COUNT.try_with(|c| c.set(c.get() + 1));
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

fn allocs() -> usize {
    ALLOC_COUNT.with(Cell::get)
}

fn hot_path_record_and_percentile_zero_alloc() {
    let mut pm = PerfMetrics::default();
    let mut table_buf = String::with_capacity(1024);
    let mut json_buf = String::with_capacity(1024);

    let before = allocs();
    COUNTING.with(|c| c.set(true));
    for i in 1..=2_000u64 {
        pm.keystroke_to_present.begin(i * 10_000_000);
        pm.record_frame_us((i * 37) % 50_000, i * 10_000_000 + 4_000_000);
        let _ = black_box(pm.frame_time.p50());
        let _ = black_box(pm.frame_time.p95());
        let _ = black_box(pm.frame_time.p99());
        let _ = black_box(pm.frame_time.worst());
    }
    pm.format_text_table(&mut table_buf);
    pm.format_json(&mut json_buf);
    COUNTING.with(|c| c.set(false));
    let after = allocs();
    assert_ne!(table_buf.len(), 0);
    assert_ne!(json_buf.len(), 0);
    assert_eq!(
        after - before,
        0,
        "perf-metrics hot path allocated {} times",
        after - before
    );
}

fn run_record_batch(h: &mut HdrHistogram, n: u64) {
    h.reset();
    let mut v = black_box(123u64);
    for _ in 0..n {
        v = v.wrapping_mul(1_664_525).wrapping_add(1_013_904_223) & 0x7FFF;
        h.record(v);
    }
    black_box(h.count());
}

fn scaling_n_vs_2n_record() {
    const N: u64 = 200_000;
    const ROUNDS: usize = 11;

    let mut h1 = HdrHistogram::new();
    let mut h2 = HdrHistogram::new();

    // Warm up both histograms and CPU frequency state.
    run_record_batch(&mut h1, N);
    run_record_batch(&mut h2, N * 2);

    // Interleave N and 2N across ROUNDS and take the minimum of each to filter out
    // OS preemption and frequency-scaling jitter without loosening the O(n) bound.
    let mut min_d1 = u128::MAX;
    let mut min_d2 = u128::MAX;
    for _ in 0..ROUNDS {
        let t1 = Instant::now();
        run_record_batch(&mut h1, N);
        min_d1 = min_d1.min(t1.elapsed().as_nanos().max(1));

        let t2 = Instant::now();
        run_record_batch(&mut h2, N * 2);
        min_d2 = min_d2.min(t2.elapsed().as_nanos().max(1));
    }

    assert!(
        min_d2 <= min_d1 * 4,
        "expected O(n) scaling: n={min_d1}ns, 2n={min_d2}ns"
    );
}

#[test]
fn zero_alloc_hot_path_and_scaling() {
    hot_path_record_and_percentile_zero_alloc();
    scaling_n_vs_2n_record();
}
