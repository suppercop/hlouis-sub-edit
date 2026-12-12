//! Zero-allocation colour/DPI/schedule resolution & scaling tests for `ui-theme`.

use settings::AppearancePrefs;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::time::Instant;
use theme::{BaseTheme, Rgba8, ThemeSpec};
use ui_theme::{
    ensure_preview_font_family, eval_modal_open_spring, eval_popup_open_spring,
    eval_tab_transition_spring, eval_toggle_spring, one_px_stroke, resolve_theme_spec, rgba,
    snap_px, snap_rect_px,
};

struct CountingAlloc;

thread_local! {
    static ALLOC_COUNT: Cell<usize> = const { Cell::new(0) };
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

#[allow(unsafe_code)]
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOC_COUNT.with(|c| c.set(c.get().wrapping_add(1)));
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

fn allocs() -> usize {
    ALLOC_COUNT.with(Cell::get)
}

fn hot_path_zero_alloc() {
    let prefs = AppearancePrefs::default();
    let c = Rgba8::rgb(220, 200, 180);
    let sample_rect =
        egui::Rect::from_min_max(egui::Pos2::new(10.3, 20.7), egui::Pos2::new(200.4, 80.1));

    let before = allocs();
    for m in 0..1440u16 {
        let spec = resolve_theme_spec(&prefs, true, m);
        let col = rgba(c);
        let snapped = snap_px(f32::from(m) + 0.3, 1.5);
        let snapped_r = snap_rect_px(sample_rect, 1.5);
        let stroke = one_px_stroke(c, 1.5);
        let _ = std::hint::black_box((spec, col, snapped, snapped_r, stroke));
    }
    let after = allocs();
    assert_eq!(
        after - before,
        0,
        "ui-theme hot-path helpers allocated {} times",
        after - before
    );

    // Settled W18 critically damped springs must allocate 0 bytes across steady-state frames.
    let ctx = egui::Context::default();
    let m_id = egui::Id::unique("alloc_modal");
    let p_id = egui::Id::unique("alloc_popup");
    let tab_id = egui::Id::unique("alloc_tab");
    let toggle_id = egui::Id::unique("alloc_toggle");
    for _ in 0..12 {
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::Vec2::new(200.0, 100.0),
                )),
                predicted_dt: 1.0 / 60.0,
                ..Default::default()
            },
            |ui| {
                let _ = eval_modal_open_spring(ui.ctx(), m_id, true);
                let _ = eval_popup_open_spring(ui.ctx(), p_id, true);
                let _ = eval_tab_transition_spring(ui.ctx(), tab_id, 2);
                let _ = eval_toggle_spring(ui.ctx(), toggle_id, true);
            },
        );
        out.textures_delta.clear();
    }
    let mut spring_allocs = 0usize;
    for _ in 0..10 {
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::Vec2::new(200.0, 100.0),
                )),
                predicted_dt: 1.0 / 60.0,
                ..Default::default()
            },
            |ui| {
                let b = allocs();
                let v = (
                    eval_modal_open_spring(ui.ctx(), m_id, true),
                    eval_popup_open_spring(ui.ctx(), p_id, true),
                    eval_tab_transition_spring(ui.ctx(), tab_id, 2),
                    eval_toggle_spring(ui.ctx(), toggle_id, true),
                );
                let a = allocs();
                spring_allocs += a - b;
                let _ = std::hint::black_box(v);
            },
        );
        out.textures_delta.clear();
    }
    assert_eq!(
        spring_allocs, 0,
        "settled W18 springs allocated {spring_allocs} times during steady frames"
    );
}

fn run_palette_batch(n: u32) {
    for i in 0..n {
        let _ = std::hint::black_box(theme::palette(ThemeSpec::EyeComfort {
            base: BaseTheme::Dark,
            strength: u8::try_from(i % 101).unwrap(),
        }));
    }
}

fn scaling_n_vs_2n() {
    // Warm up both sizes so caches and CPU frequency stabilize before timing.
    run_palette_batch(200);
    run_palette_batch(400);

    let mut d1 = u128::MAX;
    let mut d2 = u128::MAX;

    // Take the minimum over 11 interleaved, alternating (n, 2n) / (2n, n) pairs so transient
    // OS preemption spikes under full-workspace load cannot bias one series over the other.
    for round in 0..11 {
        let before = allocs();
        if round % 2 == 0 {
            let t1 = Instant::now();
            run_palette_batch(200);
            d1 = d1.min(t1.elapsed().as_nanos().max(1));

            let t2 = Instant::now();
            run_palette_batch(400);
            d2 = d2.min(t2.elapsed().as_nanos().max(1));
        } else {
            let t2 = Instant::now();
            run_palette_batch(400);
            d2 = d2.min(t2.elapsed().as_nanos().max(1));

            let t1 = Instant::now();
            run_palette_batch(200);
            d1 = d1.min(t1.elapsed().as_nanos().max(1));
        }
        let after = allocs();
        assert_eq!(
            after - before,
            0,
            "theme::palette scaling batch allocated {} times on round {round}",
            after - before
        );
    }

    assert!(d2 <= d1 * 4, "expected O(n) scaling: n={d1}ns, 2n={d2}ns");
}

#[test]
fn zero_alloc_hot_path_and_scaling() {
    hot_path_zero_alloc();
    scaling_n_vs_2n();
}

#[test]
fn r24_ensure_preview_font_family_repeated_call_is_zero_alloc() {
    let ctx = egui::Context::default();
    let _ = ensure_preview_font_family(&ctx, "NoSuchPreviewFont_R24_ZeroAlloc", false);
    let before = allocs();
    for _ in 0..32 {
        let fam = ensure_preview_font_family(&ctx, "NoSuchPreviewFont_R24_ZeroAlloc", false);
        let _ = std::hint::black_box(fam);
    }
    let after = allocs();
    assert_eq!(
        after - before,
        0,
        "repeated ensure_preview_font_family allocated {} times on steady state",
        after - before
    );
}
