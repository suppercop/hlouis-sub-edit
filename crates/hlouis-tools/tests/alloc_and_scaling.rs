//! Zero-allocation unchanged-line cleaning & quick-select + scaling tests for `hlouis-tools`.

use ass_core::{AssEvent, AssTime, ScriptFile};
use hlouis_tools::{CleanOptions, clean_line_into, quick_select_by_style_into};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::hint::black_box;
use std::time::Instant;

struct CountingAlloc;

// Per thread: the test harness allocates on its own threads while a test runs.
thread_local! {
    static THREAD_ALLOC_COUNT: Cell<usize> = const { Cell::new(0) };
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

// SAFETY: Delegates directly to the system global allocator after incrementing an atomic counter.
#[allow(unsafe_code)]
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = THREAD_ALLOC_COUNT.try_with(|c| c.set(c.get().wrapping_add(1)));
        // SAFETY: Forwarding `layout` directly to `System::alloc` satisfies `GlobalAlloc`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: Forwarding `ptr` and `layout` directly to `System::dealloc` satisfies `GlobalAlloc`.
        unsafe { System.dealloc(ptr, layout) }
    }
}

fn allocs() -> usize {
    THREAD_ALLOC_COUNT.with(Cell::get)
}

fn make_script(n: usize) -> ScriptFile {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    for i in 0..n {
        #[allow(clippy::cast_possible_truncation)]
        let t = (i as u32) * 10;
        let text = if i % 4 == 0 {
            r"{\i1}  Hello world  \N  Line 2  {\i0}"
        } else {
            "Already clean subtitle text"
        };
        sec.insert_event(
            i,
            AssEvent::dialogue(AssTime::from_cs(t), AssTime::from_cs(t + 8), text),
        );
    }
    script
}

fn hot_path_zero_alloc() {
    let script = make_script(2_000);
    let mut sel_buf = Vec::with_capacity(2_000);
    let mut clean_buf = String::with_capacity(256);

    let before = allocs();
    let count = quick_select_by_style_into(&script, 0, false, &mut sel_buf);
    assert_eq!(count, Some(2_000));
    let changed = clean_line_into(
        "Already clean subtitle text",
        CleanOptions::default(),
        &mut clean_buf,
    );
    assert!(!changed);
    let after = allocs();
    assert_eq!(
        after - before,
        0,
        "hlouis-tools hot path allocated {} times",
        after - before
    );
}

fn scaling_n_vs_2n() {
    let s1 = make_script(20_000);
    let s2 = make_script(40_000);
    let empty = std::collections::BTreeSet::new();

    // Warm up.
    let r1_changed = black_box(
        hlouis_tools::clean_whitespace(&s1, &empty, CleanOptions::default()).changed_count,
    );
    let r2_changed = black_box(
        hlouis_tools::clean_whitespace(&s2, &empty, CleanOptions::default()).changed_count,
    );
    assert_eq!(r1_changed * 2, r2_changed);

    // CPU-independent allocation linearity check.
    let a1_before = allocs();
    black_box(hlouis_tools::clean_whitespace(
        &s1,
        &empty,
        CleanOptions::default(),
    ));
    let a1 = allocs().saturating_sub(a1_before);
    let a2_before = allocs();
    black_box(hlouis_tools::clean_whitespace(
        &s2,
        &empty,
        CleanOptions::default(),
    ));
    let a2 = allocs().saturating_sub(a2_before);
    assert!(
        a1 > 0 && a2 * 4 <= a1 * 9,
        "expected linear allocation scaling: n={a1} allocs, 2n={a2} allocs"
    );

    // Interleaved 9-round minimum timing check.
    let mut min_d1 = u128::MAX;
    let mut min_d2 = u128::MAX;
    for _ in 0..9 {
        let t1 = Instant::now();
        black_box(hlouis_tools::clean_whitespace(
            &s1,
            &empty,
            CleanOptions::default(),
        ));
        min_d1 = min_d1.min(t1.elapsed().as_nanos().max(1));

        let t2 = Instant::now();
        black_box(hlouis_tools::clean_whitespace(
            &s2,
            &empty,
            CleanOptions::default(),
        ));
        min_d2 = min_d2.min(t2.elapsed().as_nanos().max(1));
    }

    assert!(
        min_d2 <= min_d1 * 4,
        "expected O(n) scaling: n={min_d1}ns, 2n={min_d2}ns"
    );
}

#[test]
fn zero_alloc_hot_path_and_scaling() {
    hot_path_zero_alloc();
    scaling_n_vs_2n();
}
