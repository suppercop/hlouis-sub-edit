//! Zero-allocation coordinate transforms & scaling tests for `ui-video`.

use egui::{Pos2, Rect, Vec2};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;
use ui_video::{VideoPanelState, drag_vector_clip_vertex_step, format_playback_speed_into};
use video_geometry::Rotation;
use visual_tools::Vec2 as V2;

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

fn hot_path_zero_alloc() {
    let vr = Rect::from_min_size(Pos2::new(20.0, 20.0), Vec2::new(640.0, 360.0));
    let mut state = VideoPanelState::new(1920, 1080);
    state.display.rotation = Rotation::Deg90;
    state.display.flip_h = true;
    state.vclip_path.scale = 3;
    for i in 0..32u32 {
        state
            .vclip_path
            .append_line(V2::new(f64::from(i) * 40.0, 400.0));
    }
    state.dragging_vertex = Some(10);
    let mut speed_buf = String::with_capacity(16);

    // Warm up reusable scratch buffer once before measuring steady-state zero-alloc hot path.
    let warm_sp = state
        .overlay
        .script_to_screen_transformed(&state.display, vr, 1920.0, 1080.0);
    let _ = drag_vector_clip_vertex_step(&mut state, vr, warm_sp);

    let before = allocs();
    for i in 0..1_000u32 {
        let sp = VideoPanelState::video_to_screen(vr, 1920.0, 1080.0, f64::from(i), 540.0);
        let vp = VideoPanelState::screen_to_video(vr, 1920.0, 1080.0, sp);
        let _ = std::hint::black_box(vp);

        let rsp =
            state
                .overlay
                .script_to_screen_transformed(&state.display, vr, f64::from(i), 540.0);
        let rvp = state
            .overlay
            .screen_to_script_transformed(&state.display, vr, rsp);
        let _ = std::hint::black_box(rvp);

        let moved = drag_vector_clip_vertex_step(&mut state, vr, rsp);
        let _ = std::hint::black_box(moved);

        let shown = format_playback_speed_into(1.5, &mut speed_buf);
        let _ = std::hint::black_box(shown);
    }
    let after = allocs();
    assert_eq!(
        after - before,
        0,
        "ui-video hot paths allocated {} times",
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
    let vr = Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 360.0));
    let d1 = measure_min_ns(|| {
        for i in 0..50_000u32 {
            let _ = std::hint::black_box(VideoPanelState::video_to_screen(
                vr,
                1920.0,
                1080.0,
                f64::from(i % 1920),
                500.0,
            ));
        }
    });
    let d2 = measure_min_ns(|| {
        for i in 0..100_000u32 {
            let _ = std::hint::black_box(VideoPanelState::video_to_screen(
                vr,
                1920.0,
                1080.0,
                f64::from(i % 1920),
                500.0,
            ));
        }
    });

    assert!(d2 <= d1 * 4, "expected O(n) scaling: n={d1}ns, 2n={d2}ns");
}

#[test]
fn zero_alloc_hot_path_and_scaling() {
    hot_path_zero_alloc();
    scaling_n_vs_2n();
}
