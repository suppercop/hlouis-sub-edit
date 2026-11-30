use criterion::{Criterion, criterion_group, criterion_main};
use spellcheck::{
    SpellChecker, SpellLanguage, ToneStyle, extract_words, find_tone_changes, normalize_tone_marks,
};
use std::hint::black_box;

fn bench_spellcheck(c: &mut Criterion) {
    let checker = SpellChecker::with_bundled();
    let en_line = r"{\an8\pos(640,360)\fs48}The subtitles are running smoothly across the screen\Nwithout any formatting issues today.";
    let vi_line = r"{\an8\pos(640,120)\k45}Hòa bình, thủy thủ, khỏe không?\NĐường đi ngoằn ngoèo, âm thanh khuếch đại vang dội khắp nơi.";
    let vi_tone_line = r"{\an8\pos(1,2)\fnhoà}Hoà bình\Nthuỷ thủ khoẻ không? Toà nhà mới rất đẹp.";

    c.bench_function("spellcheck_tokenize_ass_line", |b| {
        b.iter(|| {
            let toks = extract_words(black_box(vi_line));
            black_box(toks.len());
        });
    });

    c.bench_function("spellcheck_check_line_en_clean", |b| {
        b.iter(|| {
            let errs = checker.check_line(black_box(en_line), &SpellLanguage::En, 5);
            black_box(errs.len());
        });
    });

    c.bench_function("spellcheck_check_line_vi_clean", |b| {
        b.iter(|| {
            let errs = checker.check_line(black_box(vi_line), &SpellLanguage::Auto, 5);
            black_box(errs.len());
        });
    });

    c.bench_function("spellcheck_suggest_en_typo", |b| {
        b.iter(|| {
            let sug = checker.suggest(black_box("speling"), &SpellLanguage::En, 5);
            black_box(sug.len());
        });
    });

    c.bench_function("spellcheck_suggest_vi_typo", |b| {
        b.iter(|| {
            let sug = checker.suggest(black_box("đầux"), &SpellLanguage::Vi, 5);
            black_box(sug.len());
        });
    });

    c.bench_function("spellcheck_vietnamese_tone_check", |b| {
        b.iter(|| {
            let changes = find_tone_changes(black_box(vi_tone_line), ToneStyle::Traditional);
            black_box(changes.len());
        });
    });

    c.bench_function("spellcheck_vietnamese_tone_normalize", |b| {
        b.iter(|| {
            let norm = normalize_tone_marks(black_box(vi_tone_line), ToneStyle::Traditional);
            black_box(norm);
        });
    });
}

criterion_group!(benches, bench_spellcheck);
criterion_main!(benches);
