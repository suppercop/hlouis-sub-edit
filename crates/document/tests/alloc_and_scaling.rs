//! Zero-allocation amend-while-typing & scaling (`n` vs `2n`) tests for `document`.

use ass_core::{AssEvent, AssTime, EditCommand, ScriptFile};
use document::{ChangeNotification, CommitType, DocumentController, DocumentListener};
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

// SAFETY: Delegates allocations to `std::alloc::System` and counts all allocation paths
// (`alloc`, `alloc_zeroed`, `realloc`).
#[allow(unsafe_code)]
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = THREAD_ALLOC_COUNT.try_with(|c| c.set(c.get().wrapping_add(1)));
        // SAFETY: Forwards `GlobalAlloc::alloc` to `System`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let _ = THREAD_ALLOC_COUNT.try_with(|c| c.set(c.get().wrapping_add(1)));
        // SAFETY: Forwards `GlobalAlloc::alloc_zeroed` to `System`.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: Forwards `GlobalAlloc::dealloc` to `System`.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let _ = THREAD_ALLOC_COUNT.try_with(|c| c.set(c.get().wrapping_add(1)));
        // SAFETY: Forwards `GlobalAlloc::realloc` to `System`.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

fn allocs() -> usize {
    THREAD_ALLOC_COUNT.with(Cell::get)
}

struct NoopListener(usize);
impl DocumentListener for NoopListener {
    fn on_document_changed(&mut self, event: ChangeNotification) {
        self.0 = self.0.wrapping_add(usize::from(event.is_amend));
    }
}

fn make_doc(lines: usize) -> DocumentController {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    for i in 0..lines {
        #[allow(clippy::cast_possible_truncation)]
        let t = (i as u32) * 100;
        sec.insert_event(
            i,
            AssEvent::dialogue(
                AssTime::from_cs(t),
                AssTime::from_cs(t + 90),
                "Initial text",
            ),
        );
    }
    let mut doc = DocumentController::new(script);
    doc.add_listener(Box::new(NoopListener(0)));
    doc
}

fn hot_path_amend_while_typing_zero_alloc() {
    let mut doc = make_doc(100);
    // First keystroke initializes the amend session.
    doc.amend_text(0, "typing", "H").unwrap();

    let before = allocs();
    for step in 0..200 {
        let s = match step % 4 {
            0 => "He",
            1 => "Hel",
            2 => "Hell",
            _ => "Hello world!",
        };
        doc.amend_text(0, "typing", s).unwrap();
        let cur = doc.effective_event_text(0).unwrap();
        assert_ne!(cur.len(), 0);
    }
    let after = allocs();
    assert_eq!(
        after - before,
        0,
        "amend_text while typing allocated {} times",
        after - before
    );
}

fn measure_min_ns<S>(mut setup: impl FnMut() -> S, mut f: impl FnMut(S)) -> u128 {
    let warm = setup();
    f(warm);
    (0..5)
        .map(|_| {
            let state = setup();
            let t = Instant::now();
            f(state);
            t.elapsed().as_nanos().max(1)
        })
        .min()
        .unwrap_or(1)
}

fn scaling_n_vs_2n_commits() {
    let e1 = measure_min_ns(
        || make_doc(1000),
        |mut d1| {
            for i in 0..1000 {
                d1.commit(
                    "edit",
                    EditCommand::ModifyEventText {
                        index: i % 1000,
                        before: "Initial text".to_owned(),
                        after: "Updated text".to_owned(),
                    },
                    CommitType::TEXT,
                )
                .unwrap();
            }
        },
    );

    let e2 = measure_min_ns(
        || make_doc(2000),
        |mut d2| {
            for i in 0..2000 {
                d2.commit(
                    "edit",
                    EditCommand::ModifyEventText {
                        index: i % 2000,
                        before: "Initial text".to_owned(),
                        after: "Updated text".to_owned(),
                    },
                    CommitType::TEXT,
                )
                .unwrap();
            }
        },
    );

    assert!(
        e2 <= e1 * 5,
        "expected near-linear scaling: n={e1}ns, 2n={e2}ns"
    );
}

#[test]
fn zero_alloc_hot_path_and_scaling() {
    hot_path_amend_while_typing_zero_alloc();
    scaling_n_vs_2n_commits();
}
