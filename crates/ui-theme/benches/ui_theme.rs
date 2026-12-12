use criterion::{Criterion, criterion_group, criterion_main};
use std::hint::black_box;
use theme::{BaseTheme, ThemeSpec};
use ui_theme::{FontConfig, build_style, is_dark_spec};

fn bench_ui_theme(c: &mut Criterion) {
    let spec = ThemeSpec::EyeComfort {
        base: BaseTheme::Dark,
        strength: 65,
    };
    let pal = theme::palette(spec);
    let fonts = FontConfig::default();

    c.bench_function("ui_theme_build_style_eye_comfort", |b| {
        b.iter(|| {
            let st = build_style(black_box(&pal), is_dark_spec(spec), black_box(&fonts));
            black_box(st.animation_time);
        });
    });
}

fn bench_ui_theme_extra(c: &mut Criterion) {
    use egui::Color32;
    use settings::{AppearancePrefs, ThemeMode};
    use std::f32::consts::PI;
    use ui_theme::{icon_atlas::IconAtlasBuilder, resolve_theme_spec};

    c.bench_function("ui_theme_icon_atlas_16_slots_32px", |b| {
        let fg = Color32::from_rgb(220, 220, 220);
        let accent = Color32::from_rgb(80, 160, 240);
        b.iter(|| {
            let mut atlas = IconAtlasBuilder::new(16, 32);
            for slot in 0..16 {
                let mut s = atlas.slot(slot);
                s.fill_rect(2.0, 2.0, 14.0, 14.0, 2.0, fg);
                s.stroke_circle(8.0, 8.0, 4.5, 1.2, accent);
                s.line(3.0, 13.0, 13.0, 3.0, 1.2, accent);
                s.fill_tri([4.0, 12.0], [8.0, 4.0], [12.0, 12.0], fg);
                s.arc(8.0, 8.0, 5.0, 3.5, 0.0, PI, 1.0, accent);
            }
            let img = atlas.into_color_image();
            black_box(img.pixels().len());
        });
    });

    let prefs = AppearancePrefs {
        theme_mode: ThemeMode::System,
        eye_comfort_schedule_enabled: true,
        eye_comfort_from_min: 1200,
        eye_comfort_to_min: 360,
        ..AppearancePrefs::default()
    };
    c.bench_function("ui_theme_resolve_spec_1440", |b| {
        b.iter(|| {
            let mut dark_count = 0u32;
            for m in 0..1440u16 {
                let spec = resolve_theme_spec(black_box(&prefs), true, m);
                dark_count += u32::from(is_dark_spec(spec));
            }
            black_box(dark_count);
        });
    });
}

criterion_group!(benches, bench_ui_theme, bench_ui_theme_extra);
criterion_main!(benches);
