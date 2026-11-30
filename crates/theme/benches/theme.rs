use criterion::{Criterion, criterion_group, criterion_main};
use std::hint::black_box;
use theme::{BaseTheme, ThemeSpec, palette};

fn bench_theme(c: &mut Criterion) {
    c.bench_function("theme_eye_comfort_full_palette_light_100", |b| {
        b.iter(|| {
            let p = palette(black_box(ThemeSpec::EyeComfort {
                base: BaseTheme::Light,
                strength: 100,
            }));
            black_box(p);
        });
    });

    c.bench_function("theme_eye_comfort_full_palette_dark_100", |b| {
        b.iter(|| {
            let p = palette(black_box(ThemeSpec::EyeComfort {
                base: BaseTheme::Dark,
                strength: 100,
            }));
            black_box(p);
        });
    });

    c.bench_function("theme_warm_single_color", |b| {
        let color = theme::Rgba8::rgb(116, 182, 242);
        b.iter(|| {
            let w = theme::warm(black_box(color), black_box(80));
            black_box(w);
        });
    });

    c.bench_function("theme_nudge_contrast", |b| {
        let fg = theme::Rgba8::rgb(90, 93, 99);
        let bg = theme::Rgba8::rgb(242, 241, 238);
        b.iter(|| {
            let c =
                theme::nudge_contrast(black_box(fg), black_box(bg), black_box(7.2), black_box(9.8));
            black_box(c);
        });
    });

    c.bench_function("theme_mean_linear_blue", |b| {
        let pal = palette(ThemeSpec::EyeComfort {
            base: BaseTheme::Light,
            strength: 100,
        });
        b.iter(|| {
            let m = black_box(&pal).mean_linear_blue();
            black_box(m);
        });
    });
}

criterion_group!(benches, bench_theme);
criterion_main!(benches);
