//! Zero-allocation empty-filter check test for `ui-mkv-import`.

use mkv_import::TrackPickerRow;
use mkv_subs::SubtitleCodec;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use ui_mkv_import::row_matches_filter;

struct CountingAlloc;

thread_local! {
    static THREAD_ALLOCS: Cell<usize> = const { Cell::new(0) };
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

// SAFETY: Delegates directly to the system global allocator after bumping a thread-local counter.
#[allow(unsafe_code)]
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = THREAD_ALLOCS.try_with(|c| c.set(c.get().wrapping_add(1)));
        // SAFETY: Forwarding `layout` directly to `System::alloc` satisfies `GlobalAlloc`.
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: Forwarding `ptr` and `layout` directly to `System::dealloc` satisfies `GlobalAlloc`.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[test]
fn empty_filter_zero_alloc() {
    let row = TrackPickerRow {
        display_index: 0,
        track_number: 1,
        codec_id: std::borrow::Cow::Borrowed("S_TEXT/UTF8"),
        codec: SubtitleCodec::Srt,
        language: std::borrow::Cow::Borrowed("vie"),
        name: "Vietnamese".to_owned(),
        is_default: true,
        is_forced: false,
        event_count: Some(420),
        preview_lines: Vec::new(),
        selectable: true,
        unselectable_reason: None,
        selected: true,
    };
    let before = THREAD_ALLOCS.with(Cell::get);
    for _ in 0..10_000 {
        assert!(std::hint::black_box(row_matches_filter(&row, "")));
        assert!(std::hint::black_box(row_matches_filter(&row, "vie")));
    }
    let after = THREAD_ALLOCS.with(Cell::get);
    assert_eq!(after - before, 0);
}
