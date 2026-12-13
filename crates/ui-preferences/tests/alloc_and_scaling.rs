//! Zero-allocation page-metadata and steady-frame rendering tests for `ui-preferences`.

use commands::CommandRegistry;
use egui::epaint::{ClippedShape, Shape};
use i18n_catalog::{Catalog, Locale};
use settings::AppSettings;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::Arc;
use theme::ThemeSpec;
use ui_preferences::{PreferencesDialogState, PrefsPage, show_preferences_dialog};
use ui_theme::{FontConfig, ThemeController};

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

fn collect_galley_ptrs(shapes: &[ClippedShape], out: &mut Vec<usize>) {
    fn visit(shape: &Shape, out: &mut Vec<usize>) {
        match shape {
            Shape::Text(ts) => out.push(Arc::as_ptr(&ts.galley) as usize),
            Shape::Vec(v) => {
                for s in v {
                    visit(s, out);
                }
            }
            _ => {}
        }
    }
    out.clear();
    for cs in shapes {
        visit(&cs.shape, out);
    }
}

#[test]
fn zero_alloc_page_key_lookup() {
    let before = allocs();
    for _ in 0..1_000 {
        for p in PrefsPage::ALL {
            let _ = std::hint::black_box(p.ftl_key());
        }
    }
    let after = allocs();
    assert_eq!(after - before, 0);
}

#[test]
fn zero_alloc_steady_frame_preferences_general() {
    let mut state = PreferencesDialogState::default();
    let mut settings = AppSettings::default();
    let mut theme_ctl = ThemeController::new(ThemeSpec::Dark, FontConfig::default());
    let mut commands = CommandRegistry::new_default();
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(&FontConfig::default()));

    let raw = || egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::Vec2::new(720.0, 520.0),
        )),
        ..Default::default()
    };

    // Warm up egui internal buffers and ChromeGalleyCache.
    let mut baseline_galleys = Vec::new();
    for _ in 0..4 {
        let mut out = ctx.run_ui(raw(), |ui| {
            let _ = show_preferences_dialog(
                ui,
                &mut state,
                &mut settings,
                &mut theme_ctl,
                &mut commands,
                &cat,
            );
        });
        collect_galley_ptrs(&out.shapes, &mut baseline_galleys);
        out.textures_delta.clear();
    }
    assert!(
        !baseline_galleys.is_empty(),
        "expected rendered text galleys in preferences general page"
    );

    let mut frame_galleys = Vec::new();
    let mut total_dialog_allocs = 0usize;
    let frames = 50usize;
    for _ in 0..frames {
        let mut out = ctx.run_ui(raw(), |ui| {
            let before = allocs();
            let _ = std::hint::black_box(show_preferences_dialog(
                ui,
                &mut state,
                &mut settings,
                &mut theme_ctl,
                &mut commands,
                &cat,
            ));
            let after = allocs();
            total_dialog_allocs += after - before;
        });
        collect_galley_ptrs(&out.shapes, &mut frame_galleys);
        assert_eq!(
            frame_galleys, baseline_galleys,
            "show_preferences_dialog rebuilt a galley on a steady frame"
        );
        out.textures_delta.clear();
    }

    // Only egui's internal per-frame Shape vec growth is allowed (currently 10/frame; ceiling 16/frame).
    let per_frame = total_dialog_allocs / frames;
    assert!(
        per_frame <= 16,
        "show_preferences_dialog allocated {per_frame}/frame ({total_dialog_allocs} over {frames} frames); expected <= 16"
    );
}

/// W21: the Interface page at a narrow page width (the 720×520 bench size, where its two
/// columns stack) must stay on the zero-alloc fast path instead of the egui widget path
/// (fails on a5be410: no cached galleys, rebuilt every frame).
#[test]
fn zero_alloc_steady_frame_preferences_interface_narrow() {
    let mut state = PreferencesDialogState::default();
    state.active_page = PrefsPage::InterfaceColours;
    let mut settings = AppSettings::default();
    let mut theme_ctl = ThemeController::new(ThemeSpec::Dark, FontConfig::default());
    let mut commands = CommandRegistry::new_default();
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(&FontConfig::default()));

    let raw = || egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::Vec2::new(720.0, 520.0),
        )),
        ..Default::default()
    };

    let mut baseline_galleys = Vec::new();
    for _ in 0..4 {
        let mut out = ctx.run_ui(raw(), |ui| {
            let _ = show_preferences_dialog(
                ui,
                &mut state,
                &mut settings,
                &mut theme_ctl,
                &mut commands,
                &cat,
            );
        });
        collect_galley_ptrs(&out.shapes, &mut baseline_galleys);
        out.textures_delta.clear();
    }
    assert!(
        !baseline_galleys.is_empty(),
        "expected rendered text galleys in the Interface page"
    );

    let mut frame_galleys = Vec::new();
    let mut total_dialog_allocs = 0usize;
    let frames = 50usize;
    for _ in 0..frames {
        let mut out = ctx.run_ui(raw(), |ui| {
            let before = allocs();
            let _ = std::hint::black_box(show_preferences_dialog(
                ui,
                &mut state,
                &mut settings,
                &mut theme_ctl,
                &mut commands,
                &cat,
            ));
            total_dialog_allocs += allocs() - before;
        });
        collect_galley_ptrs(&out.shapes, &mut frame_galleys);
        assert_eq!(
            frame_galleys, baseline_galleys,
            "Interface page rebuilt a galley on a steady frame"
        );
        out.textures_delta.clear();
    }
    let per_frame = total_dialog_allocs / frames;
    // Same as main (7/frame): only the rows that do not fit stack, so the page still fits this
    // 520 pt panel and no ScrollArea (6 more allocations per frame) is created.
    assert!(
        per_frame <= 7,
        "Interface page allocated {per_frame}/frame ({total_dialog_allocs} over {frames} frames); expected <= 7"
    );
}
