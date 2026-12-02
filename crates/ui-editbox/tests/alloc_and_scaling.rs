//! Zero-allocation CPS/time/token-color helpers & scaling tests for `ui-editbox`.

use ass_core::{AssEvent, AssTime, ScriptFile};
use second_sub::{SecondSubController, SecondSubFormat, SecondSubMode};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::time::Instant;
use syntax_highlight::{TokenKind, tokenize_into};
use theme::ThemeSpec;
use ui_editbox::{
    SecondSubPanelState, count_visible_chars_and_cps, format_time_field, token_color,
};

struct CountingAlloc;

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

fn hot_path_zero_alloc() {
    let pal = theme::palette(ThemeSpec::Dark);
    let mut time_buf = String::with_capacity(32);
    let mut spans = Vec::with_capacity(128);
    let line = r"{\an5\pos(960,540)\fad(100,150)\blur2\c&H00FFFF&}Xin chào thế giới\NDòng thứ hai";

    let before = allocs();
    for _ in 0..500 {
        tokenize_into(line, &mut spans);
        let (ch, cps) = count_visible_chars_and_cps(line, 250);
        format_time_field(AssTime::from_cs(12_345), false, None, &mut time_buf);
        let col = token_color(TokenKind::TagName, &pal);
        let _ = std::hint::black_box((ch, cps, col));
    }
    let after = allocs();
    assert_ne!(spans.len(), 0);
    assert_eq!(
        after - before,
        0,
        "ui-editbox hot path allocated {} times",
        after - before
    );
}

fn second_sub_panel_steady_state_zero_alloc() {
    let mut main_script = ScriptFile::new_default();
    let mut second_script = ScriptFile::new_default();
    {
        let main_sec = main_script.ensure_events_section_mut();
        let sec_sec = second_script.ensure_events_section_mut();
        for i in 0..200u32 {
            let start = AssTime::from_cs(i * 250);
            let end = AssTime::from_cs(i * 250 + 220);
            main_sec.insert_event(
                i as usize,
                AssEvent::dialogue(start, end, format!("Main line {i}")),
            );
            sec_sec.insert_event(
                i as usize,
                AssEvent::dialogue(start, end, format!("Second subtitle line {i}")),
            );
        }
    }
    let mut second_ctrl =
        SecondSubController::from_script(second_script, None, SecondSubFormat::Ass);
    second_ctrl.set_mode(SecondSubMode::Editable);
    let mut panel_state = SecondSubPanelState::new();

    // Warm up once to populate cache buffers.
    panel_state
        .cache
        .refresh(&main_script, Some(42), 1, &second_ctrl);
    assert!(panel_state.has_match());
    assert_eq!(panel_state.rows().len(), 1);

    let before = allocs();
    for _ in 0..500 {
        panel_state
            .cache
            .refresh(&main_script, Some(42), 1, &second_ctrl);
        let rows = panel_state.rows();
        let has_match = panel_state.has_match();
        let first_len = rows
            .first()
            .map_or(0, |r| r.time_range.len() + r.cps_label.len() + r.text.len());
        let _ = std::hint::black_box((has_match, first_len));
    }
    let after = allocs();
    assert_eq!(
        after - before,
        0,
        "SecondSubPanelCache::refresh + panel state lookup allocated {} times over 500 steady-state iterations",
        after - before
    );
}

/// Measures interleaved `(f1, f2)` over `rounds` after 2 warm-up rounds and returns `(min1, min2)`.
/// Interleaving eliminates bias from CPU frequency ramp-up or transient background load.
fn measure_interleaved_min_ns(
    rounds: usize,
    mut f1: impl FnMut(),
    mut f2: impl FnMut(),
) -> (u128, u128) {
    for _ in 0..2 {
        f1();
        f2();
    }
    let mut min1 = u128::MAX;
    let mut min2 = u128::MAX;
    for _ in 0..rounds {
        let t1 = Instant::now();
        f1();
        min1 = min1.min(t1.elapsed().as_nanos().max(1));

        let t2 = Instant::now();
        f2();
        min2 = min2.min(t2.elapsed().as_nanos().max(1));
    }
    (min1, min2)
}

fn scaling_n_vs_2n() {
    let chunk = r"{\pos(100,200)\blur2\c&HFFFFFF&}Hello ";
    let s1 = chunk.repeat(60);
    let s2 = chunk.repeat(120);
    let mut spans1 = Vec::with_capacity(2048);
    let mut spans2 = Vec::with_capacity(2048);

    let (d1, d2) = measure_interleaved_min_ns(
        9,
        || {
            for _ in 0..1_000 {
                tokenize_into(&s1, &mut spans1);
                std::hint::black_box(spans1.len());
            }
        },
        || {
            for _ in 0..1_000 {
                tokenize_into(&s2, &mut spans2);
                std::hint::black_box(spans2.len());
            }
        },
    );

    assert!(d2 <= d1 * 4, "expected O(n) scaling: n={d1}ns, 2n={d2}ns");
}

#[test]
fn zero_alloc_hot_path_and_scaling() {
    hot_path_zero_alloc();
    second_sub_panel_steady_state_zero_alloc();
    scaling_n_vs_2n();
}
