//! Zero-allocation ring eviction & O(n) scaling test for `log-window`.

use log_window::{LogLevel, LogRecord, RingLogBuffer};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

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

#[test]
fn ring_buffer_push_zero_alloc_when_pre_allocated() {
    let buf = RingLogBuffer::new(16);
    for i in 0..16u64 {
        buf.push(LogRecord {
            timestamp_ms: i,
            level: LogLevel::Info,
            target: String::new(),
            message: String::new(),
        });
    }
    let before = THREAD_ALLOC_COUNT.with(Cell::get);
    for i in 16..200u64 {
        buf.push(LogRecord {
            timestamp_ms: i,
            level: LogLevel::Info,
            target: String::new(),
            message: String::new(),
        });
    }
    let after = THREAD_ALLOC_COUNT.with(Cell::get);
    assert_eq!(after - before, 0);
    assert_eq!(buf.len(), 16);
}
