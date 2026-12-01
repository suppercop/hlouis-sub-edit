use commands::CommandRegistry;
use criterion::{Criterion, criterion_group, criterion_main};
use egui::{Pos2, RawInput, Rect, Vec2};
use i18n_catalog::{Catalog, Locale};
use settings::AppSettings;
use std::hint::black_box;
use theme::ThemeSpec;
use ui_preferences::{PreferencesDialogState, show_preferences_dialog};
use ui_theme::{FontConfig, ThemeController};

fn bench_ui_preferences(c: &mut Criterion) {
    let mut state = PreferencesDialogState::default();
    let mut settings = AppSettings::default();
    let mut theme_ctl = ThemeController::new(ThemeSpec::Dark, FontConfig::default());
    let mut commands = CommandRegistry::new_default();
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    let raw = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(720.0, 520.0))),
        ..Default::default()
    };

    c.bench_function("ui_preferences_frame", |b| {
        b.iter(|| {
            let out = ctx.run_ui(raw.clone(), |ui| {
                let _ = show_preferences_dialog(
                    ui,
                    &mut state,
                    &mut settings,
                    &mut theme_ctl,
                    &mut commands,
                    &cat,
                );
            });
            black_box(out.shapes.len());
        });
    });
}

fn bench_ui_preferences_extra(c: &mut Criterion) {
    use ui_preferences::PrefsPage;

    let mut state = PreferencesDialogState::default();
    state.active_page = PrefsPage::Hotkeys;
    let mut settings = AppSettings::default();
    let mut theme_ctl = ThemeController::new(ThemeSpec::Dark, FontConfig::default());
    let mut commands = CommandRegistry::new_default();
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    let raw = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(720.0, 520.0))),
        ..Default::default()
    };

    c.bench_function("ui_preferences_hotkeys_page_frame", |b| {
        b.iter(|| {
            let out = ctx.run_ui(raw.clone(), |ui| {
                let _ = show_preferences_dialog(
                    ui,
                    &mut state,
                    &mut settings,
                    &mut theme_ctl,
                    &mut commands,
                    &cat,
                );
            });
            black_box(out.shapes.len());
        });
    });

    state.active_page = PrefsPage::InterfaceColours;
    c.bench_function("ui_preferences_interface_page_frame", |b| {
        b.iter(|| {
            let out = ctx.run_ui(raw.clone(), |ui| {
                let _ = show_preferences_dialog(
                    ui,
                    &mut state,
                    &mut settings,
                    &mut theme_ctl,
                    &mut commands,
                    &cat,
                );
            });
            black_box(out.shapes.len());
        });
    });
}

criterion_group!(benches, bench_ui_preferences, bench_ui_preferences_extra);
criterion_main!(benches);
