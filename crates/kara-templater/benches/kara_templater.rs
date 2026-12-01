use ass_core::{AssStyle, parse_ass};
use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use kara_templater::{EngineConfig, KaraTemplater, strip_fx_lines};
use karaskel::{TextExtents, TextMetric};
use std::fmt::Write as _;
use std::hint::black_box;

struct MonoExtents;
impl TextExtents for MonoExtents {
    fn extents(&self, _style: &AssStyle, text: &str) -> TextMetric {
        #[allow(clippy::cast_precision_loss)]
        let width = (text.chars().count() as f64) * 18.0;
        TextMetric {
            width,
            height: 36.0,
            descent: 6.0,
            ext_lead: 0.0,
        }
    }
}

fn header_with_furi() -> &'static str {
    "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n\
     [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
     Style: Default,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\
     Style: Default-furigana,Arial,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,1,1,2,10,10,10,1\n\n\
     [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n"
}

#[allow(clippy::too_many_lines)]
fn bench_kara_templater(c: &mut Criterion) {
    let mut src = String::from(
        "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n\
         [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Default,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
         [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
    );
    for t in 0..10 {
        let _ = writeln!(
            src,
            "Comment: {t},0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,!retime(\"syl\",0,0)!{{\\an5\\pos($x,$y)\\blur!1+{t}!}}"
        );
    }
    // 25 lines x 20 syllables = 500 syllables x 10 templates = 5,000 generated fx lines
    for line_idx in 0..25 {
        let _ = write!(
            src,
            "Dialogue: 0,0:00:{:02}.00,0:00:{:02}.00,Default,,0,0,0,karaoke,",
            line_idx * 2,
            line_idx * 2 + 2
        );
        for syl_idx in 0..20 {
            let _ = write!(src, "{{\\k10}}s{syl_idx}");
        }
        src.push('\n');
    }

    let base_script = parse_ass(&src).value;
    let engine = KaraTemplater::new(EngineConfig::default());

    c.bench_function("kara_templater_500_syls_x_10_templates", |b| {
        b.iter(|| {
            let mut s = base_script.clone();
            let rep = engine.apply(&mut s, &MonoExtents);
            let _ = black_box(rep);
        });
    });

    // template char
    let mut char_src = String::from(header_with_furi());
    char_src.push_str(
        "Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template char,!retime(\"syl\",0,0)!{\\pos($x,$y)\\bord!$ci!}\n",
    );
    for line_idx in 0..20 {
        let _ = writeln!(
            char_src,
            "Dialogue: 0,0:00:{:02}.00,0:00:{:02}.00,Default,,0,0,0,karaoke,{{\\k20}}abcdef{{\\k20}}ghijkl",
            line_idx * 2,
            line_idx * 2 + 2
        );
    }
    let char_script = parse_ass(&char_src).value;
    c.bench_function("kara_templater_template_char", |b| {
        b.iter(|| {
            let mut s = char_script.clone();
            let _ = black_box(engine.apply(&mut s, &MonoExtents));
        });
    });

    // template furi
    let mut furi_src = String::from(header_with_furi());
    furi_src.push_str(
        "Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template furi,!retime(\"syl\",0,0)!{\\pos($left,$y)}\n",
    );
    for line_idx in 0..50 {
        let _ = writeln!(
            furi_src,
            "Dialogue: 0,0:00:{:02}.00,0:00:{:02}.00,Default,,0,0,0,karaoke,{{\\k20}}夢|<ゆめ{{\\k20}}光|>ひかり",
            line_idx % 55,
            (line_idx % 55) + 2
        );
    }
    let furi_script = parse_ass(&furi_src).value;
    c.bench_function("kara_templater_template_furi", |b| {
        b.iter(|| {
            let mut s = furi_script.clone();
            let _ = black_box(engine.apply(&mut s, &MonoExtents));
        });
    });

    // loop 20
    let mut loop_src = String::from(header_with_furi());
    loop_src.push_str(
        "Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl loop 20,!retime(\"syl\",0,0)!{\\blur!j!}\n",
    );
    for line_idx in 0..10 {
        let _ = writeln!(
            loop_src,
            "Dialogue: 0,0:00:{:02}.00,0:00:{:02}.00,Default,,0,0,0,karaoke,{{\\k10}}a{{\\k10}}b{{\\k10}}c{{\\k10}}d{{\\k10}}e",
            line_idx * 2,
            line_idx * 2 + 2
        );
    }
    let loop_script = parse_ass(&loop_src).value;
    c.bench_function("kara_templater_loop_20", |b| {
        b.iter(|| {
            let mut s = loop_script.clone();
            let _ = black_box(engine.apply(&mut s, &MonoExtents));
        });
    });

    // code syl + fxgroup + mixin
    let mut mix_src = String::from(header_with_furi());
    mix_src.push_str(
        "Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code syl,fxgroup.even = (syl.i % 2 == 0)\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl fxgroup even,!retime(\"syl\",0,0)!{\\an5}\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,mixin syl,{\\blur2}\n",
    );
    for line_idx in 0..25 {
        let _ = writeln!(
            mix_src,
            "Dialogue: 0,0:00:{:02}.00,0:00:{:02}.00,Default,,0,0,0,karaoke,{{\\k10}}a{{\\k10}}b{{\\k10}}c{{\\k10}}d{{\\k10}}e{{\\k10}}f",
            line_idx * 2,
            line_idx * 2 + 2
        );
    }
    let mix_script = parse_ass(&mix_src).value;
    c.bench_function("kara_templater_code_syl_fxgroup_mixin", |b| {
        b.iter(|| {
            let mut s = mix_script.clone();
            let _ = black_box(engine.apply(&mut s, &MonoExtents));
        });
    });

    // strip_fx_lines on 5k interleaved lines
    let mut strip_src = String::from(header_with_furi());
    for i in 0..2500 {
        let _ = writeln!(
            strip_src,
            "Comment: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}line{i}"
        );
        let _ = writeln!(
            strip_src,
            "Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,fx,fx{i}"
        );
    }
    let strip_script = parse_ass(&strip_src).value;
    c.bench_function("kara_templater_strip_fx_5k_interleaved", |b| {
        b.iter(|| {
            let mut s = strip_script.clone();
            black_box(strip_fx_lines(&mut s));
        });
    });
}

fn bench_kara_templater_no_clone(c: &mut Criterion) {
    let mut strip_src = String::from(header_with_furi());
    for i in 0..2500 {
        let _ = writeln!(
            strip_src,
            "Comment: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}line{i}"
        );
        let _ = writeln!(
            strip_src,
            "Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,fx,fx{i}"
        );
    }
    let strip_script = parse_ass(&strip_src).value;
    c.bench_function("kara_templater_strip_fx_5k_no_clone", |b| {
        b.iter_batched(
            || strip_script.clone(),
            |mut s| {
                black_box(strip_fx_lines(&mut s));
            },
            BatchSize::LargeInput,
        );
    });
}

criterion_group!(benches, bench_kara_templater, bench_kara_templater_no_clone);
criterion_main!(benches);
