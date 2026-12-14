//! W22 cold-path benches: the full palette pipeline without the process-wide palette cache (the
//! cost paid once per theme / strength), next to the cached `palette()` benches in `theme.rs`.

use criterion::{Criterion, criterion_group, criterion_main};
use std::hint::black_box;
use theme::{BaseTheme, ThemeSpec, palette_uncached};

fn bench_theme_uncached(c: &mut Criterion) {
    for (name, base) in [
        (
            "theme_w22_uncached_full_palette_light_100",
            BaseTheme::Light,
        ),
        ("theme_w22_uncached_full_palette_dark_100", BaseTheme::Dark),
        (
            "theme_w22_uncached_full_palette_aqua_100",
            BaseTheme::AquaSplash,
        ),
    ] {
        c.bench_function(name, |b| {
            b.iter(|| {
                black_box(palette_uncached(black_box(ThemeSpec::EyeComfort {
                    base,
                    strength: 100,
                })))
            });
        });
    }
    c.bench_function("theme_w22_uncached_aqua_splash", |b| {
        b.iter(|| black_box(palette_uncached(black_box(ThemeSpec::AquaSplash))));
    });
}

criterion_group!(benches, bench_theme_uncached);
criterion_main!(benches);
