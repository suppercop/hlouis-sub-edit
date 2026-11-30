use criterion::{Criterion, criterion_group, criterion_main};
use edit_box_ops::{
    TextSelection, effective_state_at, insert_hard_newline, set_alignment, set_color, toggle_bold,
};
use std::hint::black_box;

fn build_2000_char_line() -> String {
    let chunk = r"{\an8\pos(640,360)\fs48\bord2\c&H00FFFFFF&}Sample typeset text\N";
    let mut s = String::with_capacity(2100);
    while s.len() < 2000 {
        s.push_str(chunk);
    }
    s.truncate(2000);
    if let Some(open) = s.rfind('{')
        && s[open..].find('}').is_none()
    {
        s.truncate(open);
    }
    while s.len() < 2000 {
        s.push('x');
    }
    s
}

fn bench_edit_box_ops(c: &mut Criterion) {
    let line = build_2000_char_line();
    let mid = line.len() / 2;
    let sel = TextSelection {
        start: mid,
        end: (mid + 12).min(line.len()),
    };

    c.bench_function("edit_box_ops_toggle_bold_2000_char", |b| {
        b.iter(|| {
            let res = toggle_bold(black_box(&line), sel, "Default", &[]);
            black_box(res);
        });
    });

    c.bench_function("edit_box_ops_set_color_2000_char", |b| {
        b.iter(|| {
            let res = set_color(black_box(&line), sel, 1, 255, 128, 64).expect("color");
            black_box(res);
        });
    });

    c.bench_function("edit_box_ops_set_alignment_2000_char", |b| {
        b.iter(|| {
            let res = set_alignment(black_box(&line), sel, 8).expect("an");
            black_box(res);
        });
    });

    c.bench_function("edit_box_ops_insert_newline_2000_char", |b| {
        b.iter(|| {
            let res = insert_hard_newline(black_box(&line), sel);
            black_box(res);
        });
    });

    // Additional unbenched hot paths (appended after existing benches with fresh state).
    let fresh_line = build_2000_char_line();
    c.bench_function("edit_box_ops_effective_state_at_2000_char", |b| {
        b.iter(|| {
            let st = effective_state_at(black_box(&fresh_line), "Default", &[], fresh_line.len());
            black_box(st);
        });
    });
}

criterion_group!(benches, bench_edit_box_ops);
criterion_main!(benches);
