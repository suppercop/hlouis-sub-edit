use ass_core::parse_ass;
use criterion::{Criterion, criterion_group, criterion_main};
use std::fmt::Write as _;
use std::hint::black_box;
use template_doctor::{fix_all_safe, lint_script};

fn make_2000_templates() -> ass_core::ScriptFile {
    let mut s = String::from(
        "[Script Info]\nPlayResX: 1920\nPlayResY: 1080\n\n\
         [Events]\n\
         Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
    );
    for i in 0..2_000usize {
        if i % 10 == 0 {
            let _ = writeln!(
                s,
                "Comment: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,code syl,x = math.floor({i} / 2)"
            );
        } else {
            let _ = writeln!(
                s,
                "Comment: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,template syl noblank,{{\\an5\\pos($scenter,$smiddle)\\fad(100,150)\\t($start,$end,\\blur2)}}"
            );
        }
    }
    parse_ass(&s).value
}

fn make_expr_heavy_templates() -> ass_core::ScriptFile {
    let mut s = String::from(
        "[Script Info]\nPlayResX: 1920\nPlayResY: 1080\n\n\
         [Events]\n\
         Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
    );
    for i in 0..500usize {
        let _ = writeln!(
            s,
            "Comment: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,template syl,!retime(\"syl\",0,0)!{{\\pos(!syl.center + {i}!,!line.middle!)\\blur!1 + (j % 3)!}}"
        );
    }
    parse_ass(&s).value
}

fn make_2000_karaoke_lines() -> ass_core::ScriptFile {
    let mut s = String::from(
        "[Script Info]\nPlayResX: 1920\nPlayResY: 1080\n\n\
         [Events]\n\
         Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
    );
    for i in 0..2_000usize {
        let _ = writeln!(
            s,
            "Dialogue: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,karaoke,{{\\k20}}ka{{\\kf30}}ra{{\\ko15}}o{{\\k25}}ke_{i}"
        );
    }
    parse_ass(&s).value
}

fn make_fixable_templates() -> ass_core::ScriptFile {
    let mut s = String::from(
        "[Script Info]\nPlayResX: 1920\nPlayResY: 1080\n\n\
         [Events]\n\
         Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
    );
    for i in 0..500usize {
        if i % 2 == 0 {
            let _ = writeln!(
                s,
                "Comment: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,template syl,{{\\\\fs20,5\\pos(100,200\\blur2}}"
            );
        } else {
            let _ = writeln!(
                s,
                "Comment: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,code syl,if x != 0 && y || z then a = 1 end"
            );
        }
    }
    parse_ass(&s).value
}

fn bench_template_doctor(c: &mut Criterion) {
    let script = make_2000_templates();
    let expr_script = make_expr_heavy_templates();
    let kara_script = make_2000_karaoke_lines();
    let fix_script = make_fixable_templates();

    c.bench_function("template_doctor_lint_2000_lines", |b| {
        b.iter(|| {
            let diags = lint_script(black_box(&script));
            black_box(diags.len());
        });
    });

    c.bench_function("template_doctor_lint_500_expr_heavy", |b| {
        b.iter(|| {
            let diags = lint_script(black_box(&expr_script));
            black_box(diags.len());
        });
    });

    c.bench_function("template_doctor_lint_2000_karaoke_lines", |b| {
        b.iter(|| {
            let diags = lint_script(black_box(&kara_script));
            black_box(diags.len());
        });
    });

    c.bench_function("template_doctor_fix_all_safe_500_lines", |b| {
        b.iter(|| {
            let res = fix_all_safe(black_box(&fix_script));
            black_box(res.applied_fixes);
        });
    });
}

criterion_group!(benches, bench_template_doctor);
criterion_main!(benches);
