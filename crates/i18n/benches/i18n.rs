use criterion::{Criterion, criterion_group, criterion_main};
use fluent::FluentValue;
use i18n::{I18n, Locale};
use std::hint::black_box;

fn bench_i18n(c: &mut Criterion) {
    let i18n_en = I18n::new(Locale::En).expect("init i18n en");
    let mut i18n_switch = I18n::new(Locale::En).expect("init i18n switch");

    c.bench_function("i18n_tr_simple", |b| {
        b.iter(|| {
            let msg = i18n_en.tr(black_box("dlg-eq-title"));
            black_box(msg);
        });
    });

    c.bench_function("i18n_tr_args", |b| {
        b.iter(|| {
            let msg = i18n_en.tr_args(
                black_box("status-indexing"),
                &[(black_box("percent"), FluentValue::from(42))],
            );
            black_box(msg);
        });
    });

    c.bench_function("i18n_switch_locale_and_tr", |b| {
        b.iter(|| {
            i18n_switch.set_locale(Locale::Vi);
            let vi_msg = i18n_switch.tr(black_box("menu-playback-speed"));
            i18n_switch.set_locale(Locale::En);
            let en_msg = i18n_switch.tr(black_box("menu-playback-speed"));
            black_box((vi_msg, en_msg));
        });
    });
}

criterion_group!(benches, bench_i18n);
criterion_main!(benches);
