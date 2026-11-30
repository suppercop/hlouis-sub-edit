use ass_core::{AssEvent, AssTime, ScriptFile};
use criterion::{Criterion, criterion_group, criterion_main};
use hlouis_tools::{
    CleanOptions, build_style_counts, clean_whitespace, preview_clean, quick_select_by_style,
};
use std::collections::BTreeSet;
use std::hint::black_box;

fn make_200k_script() -> ScriptFile {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    for i in 0..200_000u32 {
        let text = if i % 10 == 0 {
            r"{\i1}  Xin chào  \N  thế giới  {\i0}"
        } else {
            "Clean subtitle line without extra spaces"
        };
        let mut ev = AssEvent::dialogue(AssTime::from_cs(i * 5), AssTime::from_cs(i * 5 + 4), text);
        if i % 3 == 0 {
            ev.set_style("Sign");
        }
        sec.insert_event(i as usize, ev);
    }
    script
}

fn make_200k_vietnamese_script() -> ScriptFile {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    for i in 0..200_000u32 {
        let text = if i % 10 == 0 {
            "  Phụ đề tiếng Việt có dấu cần dọn khoảng trắng  "
        } else {
            "Phụ đề tiếng Việt sạch đẹp không có khoảng trắng thừa"
        };
        sec.insert_event(
            i as usize,
            AssEvent::dialogue(AssTime::from_cs(i * 5), AssTime::from_cs(i * 5 + 4), text),
        );
    }
    script
}

fn bench_hlouis_tools(c: &mut Criterion) {
    let script = make_200k_script();
    let vi_script = make_200k_vietnamese_script();
    let empty = BTreeSet::new();
    let selected: BTreeSet<usize> = (0..1_000).map(|i| i * 200).collect();

    c.bench_function("hlouis_quick_select_by_style_200k", |b| {
        b.iter(|| {
            let r = quick_select_by_style(black_box(&script), 1, false);
            black_box(r.selection.len());
        });
    });

    c.bench_function("hlouis_build_style_counts_200k", |b| {
        b.iter(|| {
            let list = build_style_counts(black_box(&script));
            black_box(list.len());
        });
    });

    c.bench_function("hlouis_clean_whitespace_200k", |b| {
        b.iter(|| {
            let r = clean_whitespace(black_box(&script), &empty, CleanOptions::default());
            black_box(r.changed_count);
        });
    });

    c.bench_function("hlouis_clean_whitespace_vi_200k", |b| {
        b.iter(|| {
            let r = clean_whitespace(black_box(&vi_script), &empty, CleanOptions::default());
            black_box(r.changed_count);
        });
    });

    c.bench_function("hlouis_clean_collapse_internal_spaces_200k", |b| {
        let opts = CleanOptions {
            collapse_internal_spaces: true,
            ..CleanOptions::default()
        };
        b.iter(|| {
            let r = clean_whitespace(black_box(&script), &empty, opts);
            black_box(r.changed_count);
        });
    });

    c.bench_function("hlouis_clean_selected_only_200k", |b| {
        let opts = CleanOptions {
            selected_only: true,
            ..CleanOptions::default()
        };
        b.iter(|| {
            let r = clean_whitespace(black_box(&script), &selected, opts);
            black_box(r.changed_count);
        });
    });

    c.bench_function("hlouis_preview_clean_200k", |b| {
        b.iter(|| {
            let p = preview_clean(black_box(&script), &empty, CleanOptions::default());
            black_box(p.changed_count);
        });
    });
}

criterion_group!(benches, bench_hlouis_tools);
criterion_main!(benches);
