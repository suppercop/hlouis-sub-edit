use aegisub_config::{RgbaColor, import_aegisub_json, import_config_json, import_hotkey_json};
use criterion::{Criterion, criterion_group, criterion_main};
use std::hint::black_box;

const CONFIG_FIXTURE: &str = include_str!("../tests/fixtures/config.json");
const HOTKEY_FIXTURE: &str = include_str!("../tests/fixtures/hotkey.json");

fn bench_aegisub_config(c: &mut Criterion) {
    c.bench_function("aegisub_config_parse_and_map_both", |b| {
        b.iter(|| {
            let res = import_aegisub_json(black_box(CONFIG_FIXTURE), black_box(HOTKEY_FIXTURE))
                .expect("import");
            black_box(res);
        });
    });

    c.bench_function("aegisub_config_parse_config_only", |b| {
        b.iter(|| {
            let res = import_config_json(black_box(CONFIG_FIXTURE)).expect("config");
            black_box(res);
        });
    });

    c.bench_function("aegisub_config_parse_hotkey_only", |b| {
        b.iter(|| {
            let res = import_hotkey_json(black_box(HOTKEY_FIXTURE)).expect("hotkey");
            black_box(res);
        });
    });

    c.bench_function("aegisub_config_parse_rgba_color", |b| {
        b.iter(|| {
            let c1 = RgbaColor::parse_aegisub(black_box("rgba(216, 222, 245, 0.85)"));
            let c2 = RgbaColor::parse_aegisub(black_box("&H80F5DED8&"));
            black_box((c1, c2));
        });
    });
}

criterion_group!(benches, bench_aegisub_config);
criterion_main!(benches);
