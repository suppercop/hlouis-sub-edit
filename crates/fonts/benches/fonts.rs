//! Criterion benchmark for `collect_used_fonts` + `check_fonts` over 20,000 lines (target < 50 ms).

use ass_core::{AssEvent, AssTime, EventEntry, ScriptFile};
use criterion::{Criterion, criterion_group, criterion_main};
use fonts::{
    FontSpec, MockFontProvider, WEIGHT_BOLD, WEIGHT_NORMAL, check_fonts, collect_used_fonts,
};
use std::hint::black_box;

fn bench_fonts(c: &mut Criterion) {
    let mut script = ScriptFile::new_default();
    script.ensure_events_section_mut().set_entries(
        (0..20_000u32)
            .map(|i| {
                let start = AssTime::from_cs(i * 100);
                let end = start.saturating_add_cs(90);
                let text = if i % 4 == 0 {
                    format!(r"{{\fnSegoe UI\b1}}Tiếng Việt #{i}{{\r}} plain")
                } else {
                    format!("Normal dialogue line #{i}")
                };
                EventEntry::Event(AssEvent::dialogue(start, end, text))
            })
            .collect(),
    );

    let mut provider = MockFontProvider::default();
    provider.add_full_font(FontSpec::new("Arial", WEIGHT_NORMAL, false));
    provider.add_full_font(FontSpec::new("Segoe UI", WEIGHT_BOLD, false));

    c.bench_function("check_fonts_20k_lines", |b| {
        b.iter(|| {
            let report = check_fonts(black_box(&script), &provider);
            black_box(report.used_fonts.len())
        });
    });

    let mut override_heavy = ScriptFile::new_default();
    override_heavy.ensure_events_section_mut().set_entries(
        (0..5_000u32)
            .map(|i| {
                let start = AssTime::from_cs(i * 100);
                let end = start.saturating_add_cs(90);
                let text = format!(
                    r"{{\fnRoboto\b700\i1}}Line {i} {{\p1}}m 0 0 l 100 100{{\p0}}{{\r}} end\Nnext"
                );
                EventEntry::Event(AssEvent::dialogue(start, end, text))
            })
            .collect(),
    );

    c.bench_function("collect_used_fonts_5k_override_heavy", |b| {
        b.iter(|| {
            let used = collect_used_fonts(black_box(&override_heavy));
            black_box(used.len())
        });
    });
}

criterion_group!(benches, bench_fonts);
criterion_main!(benches);
