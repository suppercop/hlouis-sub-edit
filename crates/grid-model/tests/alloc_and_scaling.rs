//! Zero-allocation hot-path & linear scaling (`n` vs `2n`) tests for `grid-model`.

use ass_core::{AssEvent, AssTime, ScriptFile};
use grid_model::{FontMetrics, GridModel, LineFilter, OverlapIndex, RowFlags, RowTiming};

struct FixedFont;
impl FontMetrics for FixedFont {
    fn row_height(&self) -> f32 {
        22.0
    }
}
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::time::Instant;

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

fn make_rows(n: usize) -> Vec<RowTiming> {
    (0..n)
        .map(|i| {
            #[allow(clippy::cast_possible_truncation)]
            let start = (i as u32) * 100;
            RowTiming {
                start_cs: start,
                end_cs: start + 120,
                is_comment: i % 11 == 0,
            }
        })
        .collect()
}

fn hot_path_visible_rows_and_overlap_update_zero_alloc() {
    let rows = make_rows(2_000);
    let mut model = GridModel::new();
    model.load_rows(&rows);
    let mut visible: Vec<RowFlags> = Vec::with_capacity(64);
    model.update_row_timing(
        50,
        RowTiming {
            start_cs: 5000,
            end_cs: 5150,
            is_comment: false,
        },
    );

    let before = allocs();
    for frame in 0..100u32 {
        model.visible_rows_into(600.0, &FixedFont, Some(frame * 100), &mut visible);
        model.update_row_timing(
            50,
            RowTiming {
                start_cs: 5000 + frame,
                end_cs: 5150 + frame,
                is_comment: false,
            },
        );
    }
    let after = allocs();
    assert_ne!(visible.len(), 0);
    assert_eq!(
        after - before,
        0,
        "grid-model hot path allocated {} times",
        after - before
    );
}

fn hot_path_edit_reclassify_and_filter_switch_zero_alloc() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    for i in 0..2_000u32 {
        let mut ev = AssEvent::dialogue(
            AssTime::from_cs(i * 100),
            AssTime::from_cs(i * 100 + 80),
            if i % 10 == 0 {
                r"{\k30}Ka{\kf40}ra".to_owned()
            } else {
                r"{\an8}Dialogue".to_owned()
            },
        );
        if i % 10 == 0 {
            ev.set_style("OP-Romaji".to_owned());
        }
        sec.push_event(ev);
    }
    let mut model = GridModel::new();
    model.load_script(&script);
    let ev_d = AssEvent::dialogue(
        AssTime::from_cs(500),
        AssTime::from_cs(580),
        r"{\an8}Dialogue edited".to_owned(),
    );
    let ev_k = AssEvent::dialogue(
        AssTime::from_cs(500),
        AssTime::from_cs(580),
        r"{\k25}Karaoke edited".to_owned(),
    );
    let mut vis: Vec<RowFlags> = Vec::with_capacity(64);

    let before = allocs();
    for step in 0..100usize {
        let next = match step % 3 {
            0 => LineFilter::All,
            1 => LineFilter::Dialogue,
            _ => LineFilter::Karaoke,
        };
        model.set_line_filter(next);
        model.visible_rows_into(600.0, &FixedFont, Some(500), &mut vis);
        if step % 2 == 0 {
            let _ = model.update_row_class(5, &ev_k);
        } else {
            let _ = model.update_row_class(5, &ev_d);
        }
    }
    let after = allocs();
    assert_eq!(
        after - before,
        0,
        "edit_reclassify + filter_switch allocated {} times",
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

fn scaling_n_vs_2n_overlap_rebuild() {
    let r1 = make_rows(20_000);
    let r2 = make_rows(40_000);
    let mut idx1 = OverlapIndex::default();
    let mut idx2 = OverlapIndex::default();

    let d1 = measure_min_ns(|| idx1.rebuild(&r1));
    let d2 = measure_min_ns(|| idx2.rebuild(&r2));

    assert!(
        d2 <= d1 * 4,
        "expected O(n log n) scaling: n={d1}ns, 2n={d2}ns"
    );
}

#[test]
fn zero_alloc_hot_path_and_scaling() {
    hot_path_visible_rows_and_overlap_update_zero_alloc();
    hot_path_edit_reclassify_and_filter_switch_zero_alloc();
    scaling_n_vs_2n_overlap_rebuild();
}
