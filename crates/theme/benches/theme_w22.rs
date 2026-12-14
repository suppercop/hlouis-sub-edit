//! W22 cold-path benches: the palette without the process-wide `palette()` cache. On main the
//! old `theme` benches ran the CIELAB pipeline on every call; since W22 `palette()` is cached, so
//! `theme_w22_uncached_*` (precomputed-table decode, what a first use of a spec costs at runtime)
//! and `theme_w22_pipeline_*` (the full pipeline that generates the table) keep the comparison
//! with main fair.

use criterion::{Criterion, criterion_group, criterion_main};
use std::hint::black_box;
use theme::{BaseTheme, ThemeSpec, palette_computed, palette_uncached};

fn bench_theme_uncached(c: &mut Criterion) {
    for (name, pipeline_name, base) in [
        (
            "theme_w22_uncached_full_palette_light_100",
            "theme_w22_pipeline_full_palette_light_100",
            BaseTheme::Light,
        ),
        (
            "theme_w22_uncached_full_palette_dark_100",
            "theme_w22_pipeline_full_palette_dark_100",
            BaseTheme::Dark,
        ),
        (
            "theme_w22_uncached_full_palette_aqua_100",
            "theme_w22_pipeline_full_palette_aqua_100",
            BaseTheme::AquaSplash,
        ),
    ] {
        let spec = ThemeSpec::EyeComfort {
            base,
            strength: 100,
        };
        c.bench_function(name, |b| {
            b.iter(|| black_box(palette_uncached(black_box(spec))));
        });
        c.bench_function(pipeline_name, |b| {
            b.iter(|| black_box(palette_computed(black_box(spec))));
        });
    }
    c.bench_function("theme_w22_uncached_aqua_splash", |b| {
        b.iter(|| black_box(palette_uncached(black_box(ThemeSpec::AquaSplash))));
    });
}

criterion_group!(benches, bench_theme_uncached);
criterion_main!(benches);
