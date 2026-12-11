//! Zero-allocation hot-path & linear scaling (`n` vs `2n`) tests for `visual-tools`.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::time::Instant;
use visual_tools::Vec2;
use visual_tools::vector_clip::VectorClipPath;

struct CountingAlloc;

// Per thread: the test harness allocates on its own threads while a test runs.
thread_local! {
    static THREAD_ALLOC_COUNT: Cell<usize> = const { Cell::new(0) };
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

#[allow(unsafe_code)]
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

fn make_path(n: usize) -> VectorClipPath {
    let mut p = VectorClipPath::default();
    for i in 0..n {
        let x = (i as f64) * 3.0;
        p.append_line(Vec2::new(x, (x * 0.1).sin() * 50.0));
    }
    p
}

fn hot_path_hit_test_drag_and_write_zero_alloc() {
    let mut path = make_path(256);
    let mut out = String::with_capacity(8192);
    path.write_tag_into(&mut out);

    let before = allocs();
    for i in 0..50usize {
        let q = Vec2::new((i as f64) * 3.0, 0.0);
        let hit = path.hit_test_vertex(q, 100.0);
        if let Some(idx) = hit {
            path.drag_vertex(idx, Vec2::new(q.x + 1.0, q.y + 1.0));
        }
        path.write_tag_into(&mut out);
    }
    let after = allocs();
    assert_ne!(out.len(), 0);
    assert_eq!(
        after - before,
        0,
        "visual-tools mouse-move hot path allocated {} times",
        after - before
    );
}

fn measure_interleaved_min_ns(
    rounds: usize,
    mut f1: impl FnMut(),
    mut f2: impl FnMut(),
) -> (u128, u128) {
    // Warm up both paths so caches and branch predictors settle before timing.
    f1();
    f2();

    let mut min1 = u128::MAX;
    let mut min2 = u128::MAX;
    for r in 0..rounds {
        if r % 2 == 0 {
            let t1 = Instant::now();
            f1();
            min1 = min1.min(t1.elapsed().as_nanos().max(1));

            let t2 = Instant::now();
            f2();
            min2 = min2.min(t2.elapsed().as_nanos().max(1));
        } else {
            let t2 = Instant::now();
            f2();
            min2 = min2.min(t2.elapsed().as_nanos().max(1));

            let t1 = Instant::now();
            f1();
            min1 = min1.min(t1.elapsed().as_nanos().max(1));
        }
    }
    (min1, min2)
}

fn scaling_n_vs_2n_hit_test() {
    const N1: usize = 4_000;
    const N2: usize = 8_000;
    const ITERS: usize = 300;
    const ROUNDS: usize = 9;

    let p1 = make_path(N1);
    let p2 = make_path(N2);

    let (d1, d2) = measure_interleaved_min_ns(
        ROUNDS,
        || {
            for _ in 0..ITERS {
                let _ = std::hint::black_box(p1.hit_test_vertex(Vec2::new(6_000.0, 10.0), 5.0));
            }
        },
        || {
            for _ in 0..ITERS {
                let _ = std::hint::black_box(p2.hit_test_vertex(Vec2::new(12_000.0, 10.0), 5.0));
            }
        },
    );

    assert!(
        d2 <= d1 * 4,
        "expected O(n) scaling for hit_test_vertex: n={d1}ns, 2n={d2}ns"
    );
}

#[test]
fn zero_alloc_hot_path_and_scaling() {
    hot_path_hit_test_drag_and_write_zero_alloc();
    scaling_n_vs_2n_hit_test();
}
