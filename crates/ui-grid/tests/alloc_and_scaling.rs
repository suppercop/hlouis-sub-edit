//! Zero-allocation CPS/time formatting & scaling tests for `ui-grid`.

use ass_core::{AssEvent, AssTime, ScriptFile};
use i18n_catalog::{Catalog, Locale};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::time::Instant;
use theme::ThemeSpec;
use ui_grid::{
    SubtitleGridState, compute_event_cps, format_ass_time_into, show_subtitle_grid_with_second_sub,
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
    let ev = AssEvent::dialogue(
        AssTime::from_cs(12_345),
        AssTime::from_cs(12_545),
        r"{\pos(960,540)\blur2}Hello subtitle line\NSecond line",
    );
    let mut time_buf = String::with_capacity(32);

    let before = allocs();
    for _ in 0..1_000 {
        let cps = compute_event_cps(&ev);
        format_ass_time_into(ev.start(), &mut time_buf);
        assert!(cps > 0);
    }
    let after = allocs();
    assert_ne!(time_buf.len(), 0);
    assert_eq!(
        after - before,
        0,
        "ui-grid per-row formatting allocated {} times",
        after - before
    );
}

fn second_column_cached_steady_state_zero_alloc() {
    let mut main_script = ScriptFile::new_default();
    let msec = main_script.ensure_events_section_mut();
    for i in 0..32u32 {
        msec.insert_event(
            i as usize,
            AssEvent::dialogue(
                AssTime::from_cs(i * 100),
                AssTime::from_cs(i * 100 + 80),
                format!("Main line #{i}"),
            ),
        );
    }

    let mut sec_script = ScriptFile::new_default();
    let ssec = sec_script.ensure_events_section_mut();
    // Populate every even row with a matching second-sub event; odd rows stay unmatched ("—").
    for i in (0..32u32).step_by(2) {
        ssec.insert_event(
            (i / 2) as usize,
            AssEvent::dialogue(
                AssTime::from_cs(i * 100 + 10),
                AssTime::from_cs(i * 100 + 70),
                format!("Second line #{i}"),
            ),
        );
    }
    let second_sub = second_sub::SecondSubController::from_script(
        sec_script,
        None,
        second_sub::SecondSubFormat::Ass,
    );

    let mut state = SubtitleGridState::default();
    state.sync_from_script(&main_script);
    state.model.columns.second = true;

    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let raw_input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::Vec2::new(1280.0, 420.0),
        )),
        ..Default::default()
    };

    // Warm up so visible rows (matched & unmatched) populate the Second column galley cache.
    let mut warm_out = ctx.run_ui(raw_input, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            let _ = show_subtitle_grid_with_second_sub(
                ui,
                &main_script,
                &mut state,
                None,
                Some(&second_sub),
                &pal,
                &cat,
            );
        });
    });
    warm_out.textures_delta.clear();

    let font_bits = 12.0_f32.to_bits();
    let generation = state.sync_galley_generation(&ctx);
    let main_ev0 = main_script
        .events_section()
        .and_then(|s| s.get_event(0))
        .expect("row 0");
    let main_ev1 = main_script
        .events_section()
        .and_then(|s| s.get_event(1))
        .expect("row 1");

    let before = allocs();
    for _ in 0..1_000 {
        // Steady-state cached galley hits for matched (row 0) and unmatched (row 1).
        let hit0 = state.cached_second_row_galley(0, &second_sub, font_bits, generation);
        let hit1 = state.cached_second_row_galley(1, &second_sub, font_bits, generation);
        assert!(matches!(hit0, Some((true, Some(_)))));
        assert!(matches!(hit1, Some((false, Some(_)))));
        // Underlying index lookup path must also be zero-allocation.
        let m0 = second_sub.best_match_text_for_main_event(0, main_ev0);
        let m1 = second_sub.best_match_text_for_main_event(1, main_ev1);
        assert!(m0.is_some());
        assert!(m1.is_none());
    }
    let after = allocs();
    assert_eq!(
        after - before,
        0,
        "Second column steady-state cached lookup/galley path allocated {} times",
        after - before
    );
}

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
    let ev = AssEvent::dialogue(
        AssTime::from_cs(100),
        AssTime::from_cs(300),
        r"{\i1}Sample subtitle line{\i0}",
    );
    let (d1, d2) = measure_interleaved_min_ns(
        9,
        || {
            for _ in 0..20_000 {
                let _ = std::hint::black_box(compute_event_cps(&ev));
            }
        },
        || {
            for _ in 0..40_000 {
                let _ = std::hint::black_box(compute_event_cps(&ev));
            }
        },
    );

    assert!(d2 <= d1 * 4, "expected O(n) scaling: n={d1}ns, 2n={d2}ns");
}

fn folding_steady_frame_zero_alloc() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    for i in 0..24u32 {
        sec.insert_event(
            i as usize,
            AssEvent::dialogue(
                AssTime::from_cs(i * 100),
                AssTime::from_cs(i * 100 + 80),
                format!("Fold line #{i}"),
            ),
        );
    }
    let mut state = SubtitleGridState::default();
    state.row_height = 22.0;
    state.sync_from_script(&script);
    state.model.set_folds(vec![
        grid_model::FoldRange {
            id: 1,
            start: 1,
            end: 3,
            collapsed: true,
        },
        grid_model::FoldRange {
            id: 2,
            start: 5,
            end: 9,
            collapsed: false,
        },
        grid_model::FoldRange {
            id: 3,
            start: 6,
            end: 8,
            collapsed: false,
        },
    ]);

    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let raw_input = || egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::Vec2::new(900.0, 320.0),
        )),
        ..Default::default()
    };

    // Warm up ASCII galley caches, fold `[+N]` pill glyphs, and egui area layouts.
    for _ in 0..3 {
        let mut out = ctx.run_ui(raw_input(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = show_subtitle_grid_with_second_sub(
                    ui, &script, &mut state, None, None, &pal, &cat,
                );
            });
        });
        out.textures_delta.clear();
    }

    // Exercise the steady-state fold `[+N]` badge formatter + `folds()` range scan directly
    // (pure ui-grid fold paint path without egui's internal per-frame tessellation vecs).
    let mut shapes = Vec::with_capacity(64);
    let before = allocs();
    for _ in 0..1_000 {
        shapes.clear();
        let folds = state.model.folds();
        for f in folds {
            if f.collapsed {
                state.push_fold_badge_for_bench(
                    &mut shapes,
                    f.end - f.start,
                    200.0,
                    40.0,
                    360.0,
                    22.0,
                    1.0,
                    egui::Color32::GRAY,
                    egui::Color32::GRAY,
                    egui::Color32::WHITE,
                );
            }
        }
        std::hint::black_box(&shapes);
    }
    let after = allocs();
    assert_eq!(
        after - before,
        0,
        "steady-state folding `[+N]` badge & scan allocated {} times",
        after - before
    );
}

#[test]
fn zero_alloc_hot_path_and_scaling() {
    hot_path_zero_alloc();
    second_column_cached_steady_state_zero_alloc();
    folding_steady_frame_zero_alloc();
    scaling_n_vs_2n();
}
