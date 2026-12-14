//! W22 D19: grid frame where many Style / Actor cells are wider than their column, so the
//! cut-name path (clip + "…") runs on every visible row. Same setup as `ui_grid`'s
//! `ui_grid_frame_200k_scrolled_middle`, only the names differ.

use ass_core::{AssEvent, AssTime, ScriptFile};
use criterion::{Criterion, criterion_group, criterion_main};
use i18n_catalog::{Catalog, Locale};
use std::hint::black_box;
use theme::ThemeSpec;
use ui_grid::{SubtitleGridState, show_subtitle_grid};

fn make_200k_long_names() -> ScriptFile {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    for i in 0..200_000u32 {
        let mut ev = AssEvent::dialogue(
            AssTime::from_cs(i * 5),
            AssTime::from_cs(i * 5 + 120),
            format!(r"{{\an5\blur1}}Sample subtitle dialogue line #{i}"),
        );
        ev.set_style(format!("TieuDe Dai Ten Kieu Rat Dai {}", i % 7));
        ev.set_name(format!("Nguoi noi co ten rat dai so {}", i % 5));
        sec.insert_event(i as usize, ev);
    }
    script
}

fn bench_long_names(c: &mut Criterion) {
    let script = make_200k_long_names();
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
    for _ in 0..3 {
        let _ = ctx.run_ui(raw_input.clone(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = show_subtitle_grid(ui, &script, &mut state, Some(500_000), &pal, &cat);
            });
        });
    }
    c.bench_function("ui_grid_frame_200k_long_style_actor_cut", |b| {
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
}

criterion_group!(benches, bench_long_names);
criterion_main!(benches);
