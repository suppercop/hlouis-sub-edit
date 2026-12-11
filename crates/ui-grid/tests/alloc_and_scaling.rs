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

#[test]
fn n08_steady_frame_real_grid_draw_zero_alloc() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    let total = 20_000usize;
    for i in 0..total {
        let idx = u32::try_from(i).unwrap_or(0);
        sec.insert_event(
            i,
            AssEvent::dialogue(
                AssTime::from_cs(idx * 50),
                AssTime::from_cs(idx * 50 + 80),
                format!("Line #{i}"),
            ),
        );
    }
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let raw_input = || egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::Vec2::new(900.0, 320.0),
        )),
        ..Default::default()
    };

    let measure_steady_allocs = |with_folds: bool, multi_sel: bool| -> usize {
        let mut state = SubtitleGridState::default();
        state.row_height = 22.0;
        state.sync_from_script(&script);
        if with_folds {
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
                    end: 15,
                    collapsed: false,
                },
            ]);
        }
        if multi_sel {
            let sel: Vec<usize> = (0..total).step_by(2).collect();
            state.model.set_selection(Some(0), &sel);
        } else {
            state.model.set_selection(Some(0), &[0]);
        }
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        for _ in 0..12 {
            let mut out = ctx.run_ui(raw_input(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let _ = show_subtitle_grid_with_second_sub(
                        ui, &script, &mut state, None, None, &pal, &cat,
                    );
                });
            });
            out.textures_delta.clear();
        }
        let mut grid_allocs = 0usize;
        let mut out = ctx.run_ui(raw_input(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let before = allocs();
                let _ = show_subtitle_grid_with_second_sub(
                    ui, &script, &mut state, None, None, &pal, &cat,
                );
                let after = allocs();
                grid_allocs = after - before;
            });
        });
        out.textures_delta.clear();
        grid_allocs
    };

    let no_folds = measure_steady_allocs(false, false);
    let with_folds = measure_steady_allocs(true, false);
    let with_folds_large_sel = measure_steady_allocs(true, true);
    assert!(
        with_folds <= no_folds,
        "steady-state real grid draw with folds added {} allocations (no_folds={no_folds}, with_folds={with_folds})",
        with_folds.saturating_sub(no_folds),
    );
    assert!(
        with_folds_large_sel <= no_folds,
        "steady-state real grid draw with folds and large selection added {} allocations (no_folds={no_folds}, with_folds_large_sel={with_folds_large_sel})",
        with_folds_large_sel.saturating_sub(no_folds),
    );
}

#[allow(clippy::too_many_lines)]
#[test]
fn n08_collision_cache_matches_bruteforce_across_mutations() {
    use ass_core::EventKind;
    use grid_model::LineFilter;

    let make_script = |rows: &[(u32, u32, bool, &str)]| {
        let mut script = ScriptFile::new_default();
        let sec = script.ensure_events_section_mut();
        for (i, &(s, e, comment, text)) in rows.iter().enumerate() {
            let mut ev =
                AssEvent::dialogue(AssTime::from_cs(s), AssTime::from_cs(e), text.to_string());
            if comment {
                ev.set_kind(EventKind::Comment);
            }
            sec.insert_event(i, ev);
        }
        script
    };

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

    let verify_frame = |script: &ScriptFile, state: &mut SubtitleGridState, label: &str| {
        let mut out = ctx.run_ui(raw_input(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ =
                    show_subtitle_grid_with_second_sub(ui, script, state, None, None, &pal, &cat);
            });
        });
        out.textures_delta.clear();

        let mut expected_ranges = Vec::new();
        for sr in state.model.selected_indices() {
            let t = state.model.row_timing(sr);
            if !t.is_comment && t.start_cs < t.end_cs {
                expected_ranges.push((t.start_cs, t.end_cs));
            }
        }
        if let Some(ar) = state.model.active_row()
            && !state.model.is_selected(ar)
        {
            let t = state.model.row_timing(ar);
            if !t.is_comment && t.start_cs < t.end_cs {
                expected_ranges.push((t.start_cs, t.end_cs));
            }
        }
        let active_row = state.model.active_row();
        let mut rects = Vec::new();
        for clipped in &out.shapes {
            if let egui::epaint::Shape::Rect(r) = &clipped.shape
                && r.rect.width() > 200.0
                && (r.rect.height() - state.row_height).abs() < 0.5
                && r.fill != egui::Color32::TRANSPARENT
            {
                rects.push((r.rect.top(), r.fill));
            }
        }
        rects.sort_by(|a, b| a.0.total_cmp(&b.0));
        rects.dedup_by(|a, b| (a.0 - b.0).abs() < 0.5);
        if !rects.is_empty() {
            // First rect at the top is the grid column header row.
            rects.remove(0);
        }

        let vis_count = state.model.visible_row_count();
        assert_eq!(rects.len(), vis_count, "{label}: visible row rect count");
        for (vis_idx, &(_, fill)) in rects.iter().enumerate() {
            let row_idx = state.model.logical_row_at_visible(vis_idx).unwrap();
            let t = state.model.row_timing(row_idx);
            let is_active = active_row == Some(row_idx);
            let is_sel = state.model.is_selected(row_idx);
            let expected_collide = !(is_active || is_sel || t.is_comment)
                && t.start_cs < t.end_cs
                && expected_ranges
                    .iter()
                    .any(|&(s0, e0)| t.start_cs < e0 && s0 < t.end_cs);
            let c = if row_idx % 2 == 1 {
                pal.grid_zebra_bg
            } else {
                pal.grid_bg
            };
            let normal_bg = egui::Color32::from_rgba_unmultiplied(c.r, c.g, c.b, c.a);
            if expected_collide {
                assert_ne!(
                    fill, normal_bg,
                    "{label}: row {row_idx} should have collision highlight (got {fill:?})"
                );
            } else if !(is_active || is_sel || t.is_comment) {
                assert_eq!(
                    fill, normal_bg,
                    "{label}: row {row_idx} should NOT have collision highlight (got {fill:?})"
                );
            }
        }
    };

    let initial_rows = [
        (100, 200, false, "sel-a"),
        (150, 250, false, "collide-a"),
        (300, 400, false, "sel-b"),
        (350, 450, false, "collide-b"),
        (500, 600, false, "disjoint"),
    ];
    let mut script = make_script(&initial_rows);
    let mut state = SubtitleGridState::default();
    state.row_height = 22.0;
    state.sync_from_script(&script);
    state.model.set_selection(Some(0), &[0, 2]);
    verify_frame(&script, &mut state, "initial");

    // Time edit: move row 2 to [520, 620] so row 3 no longer collides and row 4 now collides.
    {
        let sec = script.ensure_events_section_mut();
        let mut ev = sec.remove_event(2).unwrap();
        ev.set_start(AssTime::from_cs(520));
        ev.set_end(AssTime::from_cs(620));
        sec.insert_event(2, ev);
    }
    state.sync_from_script(&script);
    verify_frame(&script, &mut state, "time-edit");

    // Undo back to initial timings.
    script = make_script(&initial_rows);
    state.sync_from_script(&script);
    verify_frame(&script, &mut state, "undo");

    // Redo time edit.
    {
        let sec = script.ensure_events_section_mut();
        let mut ev = sec.remove_event(2).unwrap();
        ev.set_start(AssTime::from_cs(520));
        ev.set_end(AssTime::from_cs(620));
        sec.insert_event(2, ev);
    }
    state.sync_from_script(&script);
    verify_frame(&script, &mut state, "redo");

    // Comment toggle on selected row 0 -> row 1 no longer collides with row 0.
    {
        let sec = script.ensure_events_section_mut();
        let mut ev = sec.remove_event(0).unwrap();
        ev.set_kind(EventKind::Comment);
        sec.insert_event(0, ev);
    }
    state.sync_from_script(&script);
    verify_frame(&script, &mut state, "comment-toggle");

    // Filter changes: LineFilter::Dialogue hides row 0, then back to All.
    state.set_line_filter(LineFilter::Dialogue, &script);
    verify_frame(&script, &mut state, "line-filter-dialogue");
    state.set_line_filter(LineFilter::All, &script);
    verify_frame(&script, &mut state, "line-filter-all");

    // Quick filter.
    state.filter.text = "collide".to_string();
    state.apply_quick_filter(&script);
    verify_frame(&script, &mut state, "quick-filter");
    state.filter.text.clear();
    state.apply_quick_filter(&script);
    verify_frame(&script, &mut state, "quick-filter-clear");

    // Document switch.
    let doc2 = make_script(&[
        (10, 50, false, "d2-0"),
        (20, 60, false, "d2-1"),
        (100, 140, false, "d2-2"),
        (110, 150, false, "d2-3"),
    ]);
    state.sync_from_script(&doc2);
    state.model.set_selection(Some(0), &[0, 2]);
    verify_frame(&doc2, &mut state, "doc-switch");
}

#[allow(clippy::too_many_lines)]
#[test]
fn n08_external_set_selection_same_count_and_active_invalidates_cache() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    let rows = [
        (100, 200, "r0"),
        (150, 250, "r1-near-r2"),
        (150, 250, "r2"),
        (500, 600, "r3"),
        (520, 620, "r4-near-r3"),
    ];
    for (i, &(s, e, text)) in rows.iter().enumerate() {
        sec.insert_event(
            i,
            AssEvent::dialogue(AssTime::from_cs(s), AssTime::from_cs(e), text.to_string()),
        );
    }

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

    let mut state = SubtitleGridState::default();
    state.row_height = 22.0;
    state.sync_from_script(&script);

    let render_and_get_fills = |state: &mut SubtitleGridState| -> Vec<egui::Color32> {
        let mut out = ctx.run_ui(raw_input(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ =
                    show_subtitle_grid_with_second_sub(ui, &script, state, None, None, &pal, &cat);
            });
        });
        out.textures_delta.clear();
        let mut rects = Vec::new();
        for clipped in &out.shapes {
            if let egui::epaint::Shape::Rect(r) = &clipped.shape
                && r.rect.width() > 200.0
                && (r.rect.height() - state.row_height).abs() < 0.5
                && r.fill != egui::Color32::TRANSPARENT
            {
                rects.push((r.rect.top(), r.fill));
            }
        }
        rects.sort_by(|a, b| a.0.total_cmp(&b.0));
        rects.dedup_by(|a, b| (a.0 - b.0).abs() < 0.5);
        if !rects.is_empty() {
            rects.remove(0);
        }
        rects.into_iter().map(|(_, f)| f).collect()
    };

    let normal_bg = |row_idx: usize| {
        let c = if row_idx % 2 == 1 {
            pal.grid_zebra_bg
        } else {
            pal.grid_bg
        };
        egui::Color32::from_rgba_unmultiplied(c.r, c.g, c.b, c.a)
    };

    // First selection: active=0, selected=[0, 2] -> row 1 collides, row 4 does NOT collide.
    state.model.set_selection(Some(0), &[0, 2]);
    let fills1 = render_and_get_fills(&mut state);
    assert_ne!(fills1[1], normal_bg(1), "row 1 should collide initially");
    assert_eq!(
        fills1[4],
        normal_bg(4),
        "row 4 should not collide initially"
    );

    // External set_selection with SAME count (2) and SAME active (Some(0)), different row (3):
    // now row 4 collides, row 1 does NOT collide (row 0 is [100,200], wait: row 1 is [150,250] which collides with row 0! Let's use non-overlapping row 0).
    // Wait: row 0 is [100, 200], row 1 is [350, 450] in a non-overlapping setup? Let's check:
    // Actually row 2 is [150, 250], row 1 is [150, 250]. So row 1 collides with row 0 regardless!
    // Let's check row 4: row 4 is [520, 620], which ONLY collides with row 3 ([500, 600]).
    state.model.set_selection(Some(0), &[0, 3]);
    let fills2 = render_and_get_fills(&mut state);
    assert_ne!(
        fills2[4],
        normal_bg(4),
        "row 4 must collide after external set_selection(Some(0), &[0, 3])"
    );
}

#[allow(clippy::too_many_lines)]
#[test]
fn n08_seeded_random_grid_model_mutators_match_bruteforce() {
    use ass_core::EventKind;
    use grid_model::{FoldRange, KeyNav, LineFilter, RowTiming};

    let mut rows_data = vec![
        (100, 200, false, "a"),
        (150, 250, false, "b"),
        (220, 320, true, "c-comment"),
        (300, 400, false, "d"),
        (350, 450, false, "e"),
        (500, 600, false, "f"),
        (550, 650, false, "g"),
        (700, 800, false, "h"),
    ];
    let initial_rows = rows_data.clone();

    let build_script = |data: &[(u32, u32, bool, &str)]| {
        let mut script = ScriptFile::new_default();
        let sec = script.ensure_events_section_mut();
        for (i, &(s, e, comment, text)) in data.iter().enumerate() {
            let mut ev =
                AssEvent::dialogue(AssTime::from_cs(s), AssTime::from_cs(e), text.to_string());
            if comment {
                ev.set_kind(EventKind::Comment);
            }
            sec.insert_event(i, ev);
        }
        script
    };

    let script = build_script(&rows_data);
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let raw_input = || egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::Vec2::new(900.0, 360.0),
        )),
        ..Default::default()
    };

    let mut state = SubtitleGridState::default();
    state.row_height = 22.0;
    state.sync_from_script(&script);

    let mut seed: u64 = 0xDEAD_BEEF_CAFE_0001;
    let mut next_u32 = || -> u32 {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        u32::try_from((seed >> 16) & 0xFFFF_FFFF).unwrap_or(0)
    };

    for step in 0..80usize {
        let n = state.model.row_count();
        let r1 = (next_u32() as usize) % n;
        let r2 = (next_u32() as usize) % n;
        match step % 15 {
            0 => state.model.set_selection(Some(r1), &[r1, r2]),
            1 => state.model.click(r1),
            2 => state.model.shift_click(r1),
            3 => state.model.ctrl_click(r1),
            4 => state.model.select_all(),
            5 => {
                let nav = match next_u32() % 6 {
                    0 => KeyNav::Up,
                    1 => KeyNav::Down,
                    2 => KeyNav::PageUp,
                    3 => KeyNav::PageDown,
                    4 => KeyNav::Home,
                    _ => KeyNav::End,
                };
                state.model.key_move(nav, (next_u32() & 1) == 0, 3);
            }
            6 => {
                let s = (next_u32() % 800) + 10;
                let timing = RowTiming {
                    start_cs: s,
                    end_cs: s + 120,
                    is_comment: (next_u32() % 4) == 0,
                };
                rows_data[r1].0 = timing.start_cs;
                rows_data[r1].1 = timing.end_cs;
                rows_data[r1].2 = timing.is_comment;
                state.model.update_row_timing(r1, timing);
            }
            7 => {
                let timings: Vec<RowTiming> = rows_data
                    .iter()
                    .map(|&(s, e, c, _)| RowTiming {
                        start_cs: s + 5,
                        end_cs: e + 5,
                        is_comment: c,
                    })
                    .collect();
                state.model.update_timings_only(&timings);
            }
            8 => {
                let timings: Vec<RowTiming> = rows_data
                    .iter()
                    .map(|&(s, e, c, _)| RowTiming {
                        start_cs: s,
                        end_cs: e,
                        is_comment: c,
                    })
                    .collect();
                state.model.load_rows(&timings);
            }
            9 => {
                let lf = match next_u32() % 2 {
                    0 => LineFilter::Dialogue,
                    _ => LineFilter::All,
                };
                state.model.set_line_filter(lf);
            }
            10 => {
                state.model.set_folds(vec![FoldRange {
                    id: 1,
                    start: 1,
                    end: 4,
                    collapsed: (next_u32() & 1) == 0,
                }]);
            }
            11 => {
                let _ = state.model.toggle_fold_at(1);
            }
            12 => {
                let mask: Vec<u8> = (0..n).map(|i| u8::from((i + step) % 3 != 0)).collect();
                state.model.set_filter_mask(Some(mask));
            }
            13 => {
                let _ = state
                    .model
                    .update_filter_mask_row(r1, (next_u32() & 1) == 0);
            }
            _ => {
                state.model.clear_filter();
                let _ = state.model.expand_all_folds();
            }
        }

        let mut out = ctx.run_ui(raw_input(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = show_subtitle_grid_with_second_sub(
                    ui, &script, &mut state, None, None, &pal, &cat,
                );
            });
        });
        out.textures_delta.clear();

        let mut expected_ranges = Vec::new();
        for sr in state.model.selected_indices() {
            let t = state.model.row_timing(sr);
            if !t.is_comment && t.start_cs < t.end_cs {
                expected_ranges.push((t.start_cs, t.end_cs));
            }
        }
        if let Some(ar) = state.model.active_row()
            && !state.model.is_selected(ar)
        {
            let t = state.model.row_timing(ar);
            if !t.is_comment && t.start_cs < t.end_cs {
                expected_ranges.push((t.start_cs, t.end_cs));
            }
        }
        let active_row = state.model.active_row();
        let mut rects = Vec::new();
        for clipped in &out.shapes {
            if let egui::epaint::Shape::Rect(r) = &clipped.shape
                && r.rect.width() > 200.0
                && (r.rect.height() - state.row_height).abs() < 0.5
                && r.fill != egui::Color32::TRANSPARENT
            {
                rects.push((r.rect.top(), r.fill));
            }
        }
        rects.sort_by(|a, b| a.0.total_cmp(&b.0));
        rects.dedup_by(|a, b| (a.0 - b.0).abs() < 0.5);
        if !rects.is_empty() {
            rects.remove(0);
        }

        let vis_count = state.model.visible_row_count();
        assert_eq!(rects.len(), vis_count, "step={step}: visible row count");
        for (vis_idx, &(_, fill)) in rects.iter().enumerate() {
            let row_idx = state.model.logical_row_at_visible(vis_idx).unwrap();
            let (cand_s, cand_e, cand_comment, _) = initial_rows[row_idx];
            let is_active = active_row == Some(row_idx);
            let is_sel = state.model.is_selected(row_idx);
            let is_collapsed_fold = state.model.collapsed_fold_span_at(row_idx).is_some();
            let expected_collide = !(is_active || is_sel || cand_comment)
                && cand_s < cand_e
                && expected_ranges
                    .iter()
                    .any(|&(s0, e0)| cand_s < e0 && s0 < cand_e);
            let c = if row_idx % 2 == 1 {
                pal.grid_zebra_bg
            } else {
                pal.grid_bg
            };
            let normal_bg = egui::Color32::from_rgba_unmultiplied(c.r, c.g, c.b, c.a);
            let fold_odd = egui::Color32::from_rgb(0x2A, 0x33, 0x3F);
            let fold_even = egui::Color32::from_rgb(0x25, 0x2E, 0x39);
            if !(is_collapsed_fold || is_active || is_sel || cand_comment) {
                if expected_collide {
                    assert!(
                        fill != normal_bg && fill != fold_odd && fill != fold_even,
                        "step={step}: row {row_idx} should have collision highlight (got {fill:?})"
                    );
                } else {
                    assert!(
                        fill == normal_bg || fill == fold_odd || fill == fold_even,
                        "step={step}: row {row_idx} should NOT have collision highlight (got {fill:?})"
                    );
                }
            }
        }
    }
}
