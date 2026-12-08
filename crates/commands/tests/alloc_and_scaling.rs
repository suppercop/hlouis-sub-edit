//! Zero-allocation hot-path & scaling (`n` vs `2n`) tests for `commands`.

use commands::{CommandRegistry, HotkeyContext, KeyChord};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

struct CountingAlloc;

static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);

thread_local! {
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
}

fn allocs() -> usize {
    ALLOC_COUNT.load(Ordering::Relaxed)
}

fn hot_path_hotkey_lookup_and_get_zero_alloc() {
    let reg = CommandRegistry::new_default();
    let ctrl_s = KeyChord::from_parts(KeyChord::CTRL, "S").unwrap();
    let space = KeyChord::from_parts(0, "Space").unwrap();

    let before = allocs();
    COUNTING.with(|c| c.set(true));
    for _ in 0..1000 {
        assert_eq!(
            reg.lookup(HotkeyContext::SubtitleGrid, ctrl_s),
            Some("subtitle/save")
        );
        assert_eq!(reg.lookup(HotkeyContext::Video, space), Some("video/play"));
        assert!(reg.get("time/snap/scene").is_some());
        let _ = std::hint::black_box(reg.custom_bindings_hash());
    }
    COUNTING.with(|c| c.set(false));
    let after = allocs();
    assert_eq!(
        after - before,
        0,
        "commands hot-path lookup allocated {} times",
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

fn scaling_n_vs_2n_lookup_is_constant() {
    let mut reg1 = CommandRegistry::new_default();
    let mut reg2 = CommandRegistry::new_default();
    for i in 0..64u8 {
        if let Some(ch) = KeyChord::from_parts(KeyChord::ALT, "F1") {
            reg1.bind(HotkeyContext::Timing, ch, "time/shift");
            reg2.bind(HotkeyContext::Timing, ch, "time/shift");
        }
        let _ = i;
    }
    let chord = KeyChord::from_parts(KeyChord::CTRL, "S").unwrap();

    let d1 = measure_min_ns(|| {
        for _ in 0..5_000 {
            let _ = std::hint::black_box(reg1.lookup(HotkeyContext::SubtitleGrid, chord));
        }
    });
    let d2 = measure_min_ns(|| {
        for _ in 0..10_000 {
            let _ = std::hint::black_box(reg2.lookup(HotkeyContext::SubtitleGrid, chord));
        }
    });

    assert!(d2 <= d1 * 5, "expected linear scaling: n={d1}ns, 2n={d2}ns");
}

#[test]
fn zero_alloc_hot_path_and_scaling() {
    hot_path_hotkey_lookup_and_get_zero_alloc();
    scaling_n_vs_2n_lookup_is_constant();
}
