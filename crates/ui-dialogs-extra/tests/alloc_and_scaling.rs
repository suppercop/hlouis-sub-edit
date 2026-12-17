//! Zero-allocation steady-frame galley reuse & allocation-ceiling tests for
//! `ui-dialogs-extra` (`show_fonts_check` and `show_attachments_manager`).

use ass_core::{AssEvent, AssTime, ScriptFile};
use egui::epaint::{ClippedShape, Shape};
use i18n_catalog::{Catalog, Locale};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::Arc;
use ui_dialogs_extra::{
    AttachmentKind, AttachmentsDialogState, FontAvailability, FontsCheckState, attach_bytes,
    show_attachments_manager, show_fonts_check,
};
use ui_theme::FontConfig;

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

struct StubProvider;
impl FontAvailability for StubProvider {
    fn has_font(&self, family: &str) -> bool {
        family.eq_ignore_ascii_case("Arial")
    }
}

fn sample_script_with_attachments() -> ScriptFile {
    let mut script = ScriptFile::new_default();
    let ev = script.ensure_events_section_mut();
    ev.insert_event(
        0,
        AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(200),
            r"{\fnMissingFont}Hello world",
        ),
    );
    attach_bytes(
        &mut script,
        AttachmentKind::Font,
        "MyFont.ttf",
        &[0x11; 512],
    );
    attach_bytes(
        &mut script,
        AttachmentKind::Graphic,
        "logo.png",
        &[0x22; 256],
    );
    script
}

fn raw_input() -> egui::RawInput {
    egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::Vec2::new(640.0, 480.0),
        )),
        ..Default::default()
    }
}

#[test]
fn zero_alloc_steady_frame_fonts_check() {
    let script = sample_script_with_attachments();
    let cat = Catalog::for_locale(Locale::En);
    let mut state = FontsCheckState::default();
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(&FontConfig::default()));

    // Warm up egui internal buffers and dialog galley caches.
    let mut baseline_galleys = Vec::new();
    for _ in 0..4 {
        let mut out = ctx.run_ui(raw_input(), |ui| {
            let _ = show_fonts_check(ui, &mut state, &script, Some(&StubProvider), &cat);
        });
        collect_galley_ptrs(&out.shapes, &mut baseline_galleys);
        out.textures_delta.clear();
    }
    assert!(
        !baseline_galleys.is_empty(),
        "expected rendered text galleys in fonts_check"
    );

    let mut frame_galleys = Vec::new();
    let mut total_dialog_allocs = 0usize;
    let frames = 50usize;
    for _ in 0..frames {
        let mut out = ctx.run_ui(raw_input(), |ui| {
            let before = allocs();
            let _ = std::hint::black_box(show_fonts_check(
                ui,
                &mut state,
                &script,
                Some(&StubProvider),
                &cat,
            ));
            let after = allocs();
            total_dialog_allocs += after - before;
        });
        collect_galley_ptrs(&out.shapes, &mut frame_galleys);
        assert_eq!(
            frame_galleys, baseline_galleys,
            "fonts_check rebuilt a galley on a steady frame"
        );
        out.textures_delta.clear();
    }

    // Only egui's internal per-frame Shape vec growth is allowed (currently 6/frame; ceiling 12/frame).
    let per_frame = total_dialog_allocs / frames;
    assert!(
        per_frame <= 12,
        "show_fonts_check allocated {per_frame}/frame ({total_dialog_allocs} over {frames} frames); expected <= 12"
    );

    // DPI change rebuilds galleys with zero stale entries.
    ctx.set_pixels_per_point(2.0);
    let mut out_dpi = ctx.run_ui(raw_input(), |ui| {
        let _ = show_fonts_check(ui, &mut state, &script, Some(&StubProvider), &cat);
    });
    assert_eq!(
        ui_theme::galley_check::count_stale(&ctx, &out_dpi.shapes),
        0
    );
    out_dpi.textures_delta.clear();
}

#[test]
fn zero_alloc_steady_frame_attachments() {
    let script = sample_script_with_attachments();
    let cat = Catalog::for_locale(Locale::En);
    let mut state = AttachmentsDialogState {
        headless_no_rfd: true,
        ..Default::default()
    };
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(&FontConfig::default()));

    // Warm up egui internal buffers and dialog galley caches.
    let mut baseline_galleys = Vec::new();
    for _ in 0..4 {
        let mut out = ctx.run_ui(raw_input(), |ui| {
            let _ = show_attachments_manager(ui, &mut state, &script, &cat);
        });
        collect_galley_ptrs(&out.shapes, &mut baseline_galleys);
        out.textures_delta.clear();
    }
    assert!(
        !baseline_galleys.is_empty(),
        "expected rendered text galleys in attachments"
    );

    let mut frame_galleys = Vec::new();
    let mut total_dialog_allocs = 0usize;
    let frames = 50usize;
    for _ in 0..frames {
        let mut out = ctx.run_ui(raw_input(), |ui| {
            let before = allocs();
            let _ = std::hint::black_box(show_attachments_manager(ui, &mut state, &script, &cat));
            let after = allocs();
            total_dialog_allocs += after - before;
        });
        collect_galley_ptrs(&out.shapes, &mut frame_galleys);
        assert_eq!(
            frame_galleys, baseline_galleys,
            "attachments rebuilt a galley on a steady frame"
        );
        out.textures_delta.clear();
    }

    // Only egui's internal ScrollArea/button scratch is allowed (currently 45/frame; ceiling 60/frame).
    let per_frame = total_dialog_allocs / frames;
    assert!(
        per_frame <= 60,
        "show_attachments_manager allocated {per_frame}/frame ({total_dialog_allocs} over {frames} frames); expected <= 60"
    );

    // DPI change rebuilds galleys with zero stale entries.
    ctx.set_pixels_per_point(2.0);
    let mut out_dpi = ctx.run_ui(raw_input(), |ui| {
        let _ = show_attachments_manager(ui, &mut state, &script, &cat);
    });
    assert_eq!(
        ui_theme::galley_check::count_stale(&ctx, &out_dpi.shapes),
        0
    );
    out_dpi.textures_delta.clear();
}

#[test]
fn zero_alloc_steady_frame_fonts_check_populated_report() {
    let mut script = ScriptFile::new_default();
    let ev = script.ensure_events_section_mut();
    for idx in 0..8_u32 {
        ev.insert_event(
            idx as usize,
            AssEvent::dialogue(
                AssTime::from_cs(idx * 100),
                AssTime::from_cs((idx + 1) * 100),
                format!(r"{{\fnMissingPerfFont{idx}}}Line {idx}"),
            ),
        );
    }
    let cat = Catalog::for_locale(Locale::En);
    let mut state = FontsCheckState::default();
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(&FontConfig::default()));

    let mut baseline_galleys = Vec::new();
    for _ in 0..4 {
        let mut out = ctx.run_ui(raw_input(), |ui| {
            let _ = show_fonts_check(ui, &mut state, &script, Some(&StubProvider), &cat);
        });
        collect_galley_ptrs(&out.shapes, &mut baseline_galleys);
        out.textures_delta.clear();
    }
    assert!(
        state
            .report
            .as_ref()
            .is_some_and(|r| r.missing_fonts.len() == 8),
        "expected populated 8-font report"
    );

    let mut frame_galleys = Vec::new();
    let mut total_dialog_allocs = 0usize;
    let frames = 50usize;
    for _ in 0..frames {
        let mut out = ctx.run_ui(raw_input(), |ui| {
            let before = allocs();
            let _ = std::hint::black_box(show_fonts_check(
                ui,
                &mut state,
                &script,
                Some(&StubProvider),
                &cat,
            ));
            let after = allocs();
            total_dialog_allocs += after - before;
        });
        collect_galley_ptrs(&out.shapes, &mut frame_galleys);
        assert_eq!(frame_galleys, baseline_galleys);
        out.textures_delta.clear();
    }

    let per_frame = total_dialog_allocs / frames;
    assert!(
        per_frame <= 12,
        "show_fonts_check with populated report allocated {per_frame}/frame ({total_dialog_allocs} over {frames} frames); expected <= 12"
    );
}
