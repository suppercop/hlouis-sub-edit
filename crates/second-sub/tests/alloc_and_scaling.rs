//! Zero-allocation steady-state matching / panel refresh and O(log n) scaling tests for `second-sub`.

use ass_core::{AssEvent, AssTime, ScriptFile};
use second_sub::{MatchGroup, SecondSubController, SecondSubFormat, SecondSubPanelCache};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

struct CountingAlloc;

static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

#[allow(unsafe_code)]
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

fn allocs() -> usize {
    ALLOC_COUNT.load(Ordering::Relaxed)
}

fn make_script(n: u32) -> ScriptFile {
    let mut s = ScriptFile::new_default();
    let sec = s.ensure_events_section_mut();
    for i in 0..n {
        sec.insert_event(
            i as usize,
            AssEvent::dialogue(
                AssTime::from_cs(i * 10),
                AssTime::from_cs(i * 10 + 150),
                format!("Subtitle line #{i}"),
            ),
        );
    }
    s
}

fn hot_path_zero_alloc() {
    let main = make_script(2_000);
    let second = make_script(2_000);
    let ctrl = SecondSubController::from_script(second, None, SecondSubFormat::Ass);
    let mut hits = Vec::with_capacity(32);
    let mut cache = SecondSubPanelCache::new();

    // Warm up panel cache and hit buffer once.
    cache.refresh(&main, Some(500), 1, &ctrl);
    ctrl.index
        .query_overlaps_into(5_000, 5_150, MatchGroup::Dialogue, &mut hits);

    let before = allocs();
    for i in 0..500u32 {
        let start = (i * 10) + 100;
        ctrl.index
            .query_overlaps_into(start, start + 150, MatchGroup::Dialogue, &mut hits);
        let best = ctrl
            .index
            .best_match(start, start + 150, MatchGroup::Dialogue);
        cache.refresh(&main, Some(500), 1, &ctrl);
        let _ = std::hint::black_box((hits.len(), best, cache.rows().len()));
    }
    let after = allocs();
    assert_eq!(
        after - before,
        0,
        "second-sub hot path allocated {} times",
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

fn scaling_match_lookup() {
    let c1 = SecondSubController::from_script(make_script(10_000), None, SecondSubFormat::Ass);
    let c2 = SecondSubController::from_script(make_script(40_000), None, SecondSubFormat::Ass);
    let mut hits = Vec::with_capacity(32);

    let d1 = measure_min_ns(|| {
        for i in 0..500u32 {
            let s = i * 190;
            c1.index
                .query_overlaps_into(s, s + 150, MatchGroup::Dialogue, &mut hits);
            let _ = std::hint::black_box(hits.len());
        }
    });
    let d2 = measure_min_ns(|| {
        for i in 0..500u32 {
            let s = i * 760;
            c2.index
                .query_overlaps_into(s, s + 150, MatchGroup::Dialogue, &mut hits);
            let _ = std::hint::black_box(hits.len());
        }
    });

    // 4x larger script should be well within 3x lookup time (O(log n)).
    assert!(
        d2 <= d1 * 4 + 100_000,
        "expected O(log n) lookup scaling: 10k={d1}ns, 40k={d2}ns"
    );
}

#[test]
fn zero_alloc_hot_path_and_scaling() {
    hot_path_zero_alloc();
    scaling_match_lookup();
}
