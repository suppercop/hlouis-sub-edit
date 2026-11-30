use ass_core::{AssStyle, ScriptFile};
use criterion::{Criterion, criterion_group, criterion_main};
use karaskel::{KaraskelOutput, TextExtents, TextMetric, preprocess_script_into};
use std::fmt::Write as _;
use std::hint::black_box;

struct FastMockExtents;
impl TextExtents for FastMockExtents {
    #[inline]
    fn extents(&self, _style: &AssStyle, text: &str) -> TextMetric {
        #[allow(clippy::cast_precision_loss)]
        let w = (text.len() as f64) * 10.0;
        TextMetric {
            width: w,
            height: 24.0,
            descent: 4.0,
            ext_lead: 0.0,
        }
    }
}

fn build_2000_karaoke_lines() -> ScriptFile {
    let mut raw = String::with_capacity(2000 * 220);
    raw.push_str(
        "[Script Info]\nPlayResX: 1920\nPlayResY: 1080\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,20,20,30,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
    );
    for line_i in 0..2000u32 {
        let _ = write!(raw, "Dialogue: 0,0:00:01.00,0:00:05.00,Default,,0,0,0,,");
        for syl_i in 0..20u32 {
            let _ = write!(raw, "{{\\k20}}s{syl_i}");
        }
        let _ = writeln!(raw, "_{line_i}");
    }
    ass_core::parse_ass(&raw).value
}

fn build_furigana_and_multihighlight_lines() -> ScriptFile {
    let mut raw = String::with_capacity(1000 * 280);
    raw.push_str(
        "[Script Info]\nPlayResX: 1920\nPlayResY: 1080\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,20,20,30,1\nStyle: Default-furigana,Arial,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,1,1,2,20,20,30,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
    );
    for line_i in 0..1000u32 {
        let _ = write!(raw, "Dialogue: 0,0:00:01.00,0:00:05.00,Default,,0,0,0,,");
        for syl_i in 0..10u32 {
            let _ = write!(
                raw,
                "{{\\k20}}夢{syl_i}|ゆめ{{\\k10}}#{{\\k15}}光|<ひかり_{}",
                line_i % 50
            );
        }
        raw.push('\n');
    }
    ass_core::parse_ass(&raw).value
}

fn build_long_unique_syllables() -> ScriptFile {
    let mut raw = String::with_capacity(500 * 500);
    raw.push_str(
        "[Script Info]\nPlayResX: 1920\nPlayResY: 1080\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,20,20,30,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
    );
    for line_i in 0..500u32 {
        let _ = write!(raw, "Dialogue: 0,0:00:01.00,0:00:05.00,Default,,0,0,0,,");
        for syl_i in 0..10u32 {
            let _ = write!(raw, "{{\\k20}}long_unique_syllable_text_{line_i}_{syl_i} ");
        }
        raw.push('\n');
    }
    ass_core::parse_ass(&raw).value
}

fn bench_karaskel(c: &mut Criterion) {
    let script = build_2000_karaoke_lines();
    let furi_script = build_furigana_and_multihighlight_lines();
    let long_script = build_long_unique_syllables();
    let mut out = KaraskelOutput::default();

    c.bench_function("karaskel_preprocess_2000_lines_20_syls", |b| {
        b.iter(|| {
            preprocess_script_into(black_box(&script), &FastMockExtents, false, &mut out);
            black_box(out.lines.len());
        });
    });

    c.bench_function("karaskel_preprocess_1000_lines_furi_multihighlight", |b| {
        b.iter(|| {
            preprocess_script_into(black_box(&furi_script), &FastMockExtents, true, &mut out);
            black_box(out.lines.len());
        });
    });

    c.bench_function("karaskel_preprocess_500_lines_long_unique_syls", |b| {
        b.iter(|| {
            preprocess_script_into(black_box(&long_script), &FastMockExtents, false, &mut out);
            black_box(out.lines.len());
        });
    });
}

criterion_group!(benches, bench_karaskel);
criterion_main!(benches);
