use criterion::{Criterion, criterion_group, criterion_main};
use egui::FontId;
use std::hint::black_box;
use syntax_highlight::IncrementalTokenizer;
use theme::ThemeSpec;
use ui_editbox::{
    SpellErrorInfo, build_highlighted_layout_job, build_highlighted_layout_job_with_spell,
};

fn bench_ui_editbox(c: &mut Criterion) {
    let unit = r"{\pos(960,540)\t(0,250,\fscx120\fscy120\blur2)\c&H00FFFF&}Typeset ";
    let mut heavy_line = String::with_capacity(2_200);
    while heavy_line.len() < 2_000 {
        heavy_line.push_str(unit);
    }

    let pal = theme::palette(ThemeSpec::Dark);
    let font = FontId::monospace(14.0);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let _ = ctx.run_ui(egui::RawInput::default(), |_| {});
    let mut tok = IncrementalTokenizer::new();
    tok.set_text(&heavy_line);

    // Perform a real 1-byte insert/delete keystroke edit inside a plain text span near byte 1000
    // so IncrementalTokenizer::re_tokenize_edit exercises incremental re-tokenization rather than
    // a 0-byte no-op.
    let edit_pos = heavy_line[1_000..]
        .find("Typeset")
        .map_or(1_000, |rel| 1_000 + rel);
    let mut inserted = false;

    c.bench_function("ui_editbox_keystroke_relayout_2000_char_typeset", |b| {
        b.iter(|| {
            if inserted {
                heavy_line.remove(edit_pos);
                tok.re_tokenize_edit(black_box(&heavy_line), edit_pos, edit_pos + 1, 0);
            } else {
                heavy_line.insert(edit_pos, 'x');
                tok.re_tokenize_edit(black_box(&heavy_line), edit_pos, edit_pos, 1);
            }
            inserted = !inserted;
            let job = build_highlighted_layout_job(&heavy_line, tok.tokens(), &pal, &font, 640.0);
            let galley = ctx.fonts_mut(|f| f.layout_job(job));
            black_box(galley.rows.len());
        });
    });

    // Fresh state for spell-error layout benchmark.
    let mut spell_line = String::with_capacity(2_200);
    while spell_line.len() < 2_000 {
        spell_line.push_str(unit);
    }
    let mut spell_tok = IncrementalTokenizer::new();
    spell_tok.set_text(&spell_line);
    let mut spell_errors = Vec::new();
    let mut search_from = 0usize;
    while let Some(rel) = spell_line[search_from..].find("Typeset") {
        let start = search_from + rel;
        let end = start + "Typeset".len();
        spell_errors.push(SpellErrorInfo {
            start,
            end,
            word: "Typeset".to_owned(),
            suggestions: Vec::new(),
            soft: spell_errors.len() % 3 == 0,
        });
        search_from = end;
    }

    c.bench_function("ui_editbox_layout_job_with_spell_2000_char", |b| {
        b.iter(|| {
            let job = build_highlighted_layout_job_with_spell(
                black_box(&spell_line),
                spell_tok.tokens(),
                black_box(&spell_errors),
                &pal,
                &font,
                640.0,
            );
            black_box(job.sections.len());
        });
    });
}

criterion_group!(benches, bench_ui_editbox);
criterion_main!(benches);
