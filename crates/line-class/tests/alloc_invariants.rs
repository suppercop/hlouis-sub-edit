//! Zero-allocation invariant test for `line_class::LineClassIndex::update_line` (`edit_reclassify`).

use ass_core::{AssEvent, AssTime, ScriptFile};
use line_class::LineClassIndex;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};

struct CountingAlloc;

static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    // Count only allocations made by the measuring thread, not libtest's own threads
    // (output capture, result printing), which otherwise cause spurious non-zero counts.
    static COUNTING: Cell<bool> = const { Cell::new(false) };
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

#[allow(unsafe_code)]
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if COUNTING.try_with(Cell::get).unwrap_or(false) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if COUNTING.try_with(Cell::get).unwrap_or(false) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

fn allocs() -> usize {
    ALLOC_COUNT.load(Ordering::Relaxed)
}

#[test]
fn edit_reclassify_makes_zero_allocations() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    for i in 0..2_000u32 {
        let mut ev = AssEvent::dialogue(
            AssTime::from_cs(i * 100),
            AssTime::from_cs(i * 100 + 80),
            if i % 10 == 0 {
                r"{\k30}Ka{\kf40}ra".to_owned()
            } else {
                r"{\an8}Dialogue line".to_owned()
            },
        );
        if i % 10 == 0 {
            ev.set_style("OP-Romaji".to_owned());
        }
        sec.push_event(ev);
    }

    let mut idx = LineClassIndex::from_script(&script);
    let ev_dialogue = AssEvent::dialogue(
        AssTime::from_cs(500),
        AssTime::from_cs(580),
        r"{\an8}Edited dialogue".to_owned(),
    );
    let ev_kara_on_default = AssEvent::dialogue(
        AssTime::from_cs(500),
        AssTime::from_cs(580),
        r"{\k25}Now karaoke".to_owned(),
    );
    let mut ev_kara_style = AssEvent::dialogue(
        AssTime::from_cs(1000),
        AssTime::from_cs(1080),
        r"{\kf30}Edited karaoke".to_owned(),
    );
    ev_kara_style.set_style("OP-Romaji".to_owned());

    // Warm up.
    let _ = idx.update_line(5, &ev_dialogue);

    let before = allocs();
    COUNTING.with(|c| c.set(true));
    for step in 0..200 {
        let _ = idx.update_line(5, &ev_dialogue);
        let _ = idx.update_line(10, &ev_kara_style);
        if step % 2 == 0 {
            let _ = idx.update_line(7, &ev_kara_on_default);
        } else {
            let _ = idx.update_line(7, &ev_dialogue);
        }
    }
    COUNTING.with(|c| c.set(false));
    let after = allocs();
    assert_eq!(
        after - before,
        0,
        "edit_reclassify allocated {} times",
        after - before
    );
}
