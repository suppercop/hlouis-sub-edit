//! Zero-allocation autosave-check & scaling tests for `ui-shell`.

use ass_core::{AssEvent, AssTime, ScriptFile};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::time::Instant;
use ui_shell::AppShell;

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

fn make_script(n: usize) -> ScriptFile {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    for i in 0..n {
        #[allow(clippy::cast_possible_truncation)]
        let s = (i as u32) * 5;
        sec.insert_event(
            i,
            AssEvent::dialogue(AssTime::from_cs(s), AssTime::from_cs(s + 100), "Line"),
        );
    }
    script
}

fn hot_path_zero_alloc() {
    let script = make_script(100);
    let shell = AppShell::new(script);

    let before = allocs();
    for i in 0..1_000u64 {
        let _ = std::hint::black_box(shell.should_autosave(i * 1_000_000));
        let _ = std::hint::black_box(shell.layout_state.compute(1280.0, 800.0, 1.0));
    }
    let after = allocs();
    assert_eq!(
        after - before,
        0,
        "ui-shell layout/autosave hot path allocated {} times",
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

fn scaling_n_vs_2n() {
    let mut c1 = 0;
    let d1 = measure_min_ns(|| {
        c1 = make_script(1_000).events().count();
    });
    let mut c2 = 0;
    let d2 = measure_min_ns(|| {
        c2 = make_script(2_000).events().count();
    });

    assert_eq!(c1 * 2, c2);
    assert!(d2 <= d1 * 5, "expected O(n) scaling: n={d1}ns, 2n={d2}ns");
}

struct ZeroClock;
impl playback::Clock for ZeroClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

fn steady_menu_dropdown_and_recent_reuse() {
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable;
    use std::cell::RefCell;
    use std::rc::Rc;

    let mut shell = AppShell::new(make_script(20));
    shell.record_recent_file(std::path::PathBuf::from("C:\\subtitles\\ep_01.ass"));
    shell.record_recent_file(std::path::PathBuf::from("C:\\subtitles\\ep_02.ass"));

    let per_frame_allocs = Rc::new(RefCell::new(Vec::<usize>::new()));
    let allocs_ui = Rc::clone(&per_frame_allocs);
    let shell_rc = Rc::new(RefCell::new(shell));
    let shell_ui = Rc::clone(&shell_rc);
    let mut inited = false;
    let mut harness = Harness::builder()
        .with_size(egui::Vec2::new(1280.0, 800.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut s = shell_ui.borrow_mut();
            if !inited {
                s.theme.install_fonts(ui.ctx());
                inited = true;
            }
            let before = allocs();
            s.show(ui, None, None, &ZeroClock);
            let after = allocs();
            allocs_ui.borrow_mut().push(after - before);
        });
    harness.run_steps(4);

    // 1. Measure closed-menu steady frames.
    per_frame_allocs.borrow_mut().clear();
    harness.run_steps(20);
    let closed_samples = per_frame_allocs.borrow();
    assert_eq!(closed_samples.len(), 20);
    let closed_avg = closed_samples.iter().sum::<usize>() / 20;
    drop(closed_samples);

    // 2. Open File -> Recent submenu and verify it stays open across 20 steady frames.
    harness.get_by_label("File").click();
    harness.run();
    harness.get_by_label("Recent").hover();
    harness.run();
    assert!(
        harness.query_by_label_contains("ep_01.ass").is_some(),
        "expected File -> Recent submenu visible before steady frames"
    );
    harness.run_steps(4);

    per_frame_allocs.borrow_mut().clear();
    harness.run_steps(20);
    assert!(
        harness.query_by_label_contains("ep_01.ass").is_some(),
        "expected File -> Recent submenu still open after steady frames"
    );
    let open_samples = per_frame_allocs.borrow();
    assert_eq!(open_samples.len(), 20);
    let open_avg = open_samples.iter().sum::<usize>() / 20;
    let menu_delta = open_avg.saturating_sub(closed_avg);
    assert!(
        menu_delta <= 180,
        "open File + Recent delta averaged {menu_delta} extra allocs/frame (open={open_avg}, closed={closed_avg}; expected <= 180) (#185)"
    );
}

#[test]
fn zero_alloc_hot_path_and_scaling() {
    hot_path_zero_alloc();
    scaling_n_vs_2n();
    steady_menu_dropdown_and_recent_reuse();
}
