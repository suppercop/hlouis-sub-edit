use ass_core::{AssEvent, AssTime, ScriptFile};
use criterion::{Criterion, criterion_group, criterion_main};
use i18n_catalog::{Catalog, Locale};
use std::hint::black_box;
use theme::ThemeSpec;
use ui_grid::{SubtitleGridState, show_subtitle_grid};

fn make_200k_script() -> ScriptFile {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    for i in 0..200_000u32 {
        sec.insert_event(
            i as usize,
            AssEvent::dialogue(
                AssTime::from_cs(i * 5),
                AssTime::from_cs(i * 5 + 120),
                format!(r"{{\an5\blur1}}Sample subtitle dialogue line #{i}"),
            ),
        );
    }
    script
}

fn bench_ui_grid(c: &mut Criterion) {
    let script = make_200k_script();
    let mut state = SubtitleGridState::default();
    state.sync_from_script(&script);
    state.model.click(100_000);
    state.scroll_to_active();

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

    // Warm up one frame so scroll offset settles at row 100,000.
    let _ = ctx.run_ui(raw_input.clone(), |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            let _ = show_subtitle_grid(ui, &script, &mut state, Some(500_000), &pal, &cat);
        });
    });

    c.bench_function("ui_grid_frame_200k_scrolled_middle", |b| {
        b.iter(|| {
            let out = ctx.run_ui(raw_input.clone(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let act =
                        show_subtitle_grid(ui, &script, &mut state, Some(500_000), &pal, &cat);
                    let _ = black_box(act);
                });
            });
            black_box(out.shapes.len());
        });
    });

    // Uncached path: advance into a fresh window of 200k rows every frame so row text/galley
    // caches cannot serve 100% hits.
    let mut scroll_row = 0usize;
    c.bench_function("ui_grid_frame_200k_scroll_uncached", |b| {
        b.iter(|| {
            scroll_row = (scroll_row + 43) % 199_000;
            state.model.click(scroll_row);
            state.scroll_to_active();
            let vid_cs = u32::try_from(scroll_row * 5).ok();
            let out = ctx.run_ui(raw_input.clone(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let act = show_subtitle_grid(ui, &script, &mut state, vid_cs, &pal, &cat);
                    let _ = black_box(act);
                });
            });
            black_box(out.shapes.len());
        });
    });

    // Quick-filter scan over 200k rows with fresh state.
    let mut filter_state = SubtitleGridState::default();
    filter_state.sync_from_script(&script);
    "dialogue line #123".clone_into(&mut filter_state.filter.text);
    c.bench_function("ui_grid_quick_filter_200k", |b| {
        b.iter(|| {
            filter_state.apply_quick_filter(black_box(&script));
            black_box(filter_state.model.visible_row_count());
        });
    });
}

fn bench_ui_grid_second_column(c: &mut Criterion) {
    let script = make_200k_script();
    let second_script = make_200k_script();
    let second_sub = second_sub::SecondSubController::from_script(
        second_script,
        None,
        second_sub::SecondSubFormat::Ass,
    );
    let mut sec_state = SubtitleGridState::default();
    sec_state.sync_from_script(&script);
    sec_state.model.columns.second = true;
    sec_state.model.click(100_000);
    sec_state.scroll_to_active();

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

    let _ = ctx.run_ui(raw_input.clone(), |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            let _ = ui_grid::show_subtitle_grid_with_second_sub(
                ui,
                &script,
                &mut sec_state,
                Some(500_000),
                Some(&second_sub),
                &pal,
                &cat,
            );
        });
    });

    c.bench_function("grid_200k_scroll_frame_with_second_column", |b| {
        b.iter(|| {
            let out = ctx.run_ui(raw_input.clone(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let act = ui_grid::show_subtitle_grid_with_second_sub(
                        ui,
                        &script,
                        &mut sec_state,
                        Some(500_000),
                        Some(&second_sub),
                        &pal,
                        &cat,
                    );
                    let _ = black_box(act);
                });
            });
            black_box(out.shapes.len());
        });
    });
}

criterion_group!(benches, bench_ui_grid, bench_ui_grid_second_column);
criterion_main!(benches);
