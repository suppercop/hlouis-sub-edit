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

fn bench_kara_templater_real_style_6500_fx(c: &mut Criterion) {
    // Self-made templates (no owner content) with the syntax and fx volume of a real karaoke
    // episode: ~6,500 fx rows.
    let mut src = String::from(
        "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n\
         [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: KA,Arial,64,&H00FFFFFF,&H000000FF,&H00101010,&H00000000,0,0,0,0,100,100,1,0,1,2.5,0,8,80,80,30,1\n\n\
         [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
    );
    src.push_str(
        r#"Comment: 0,0:00:00.00,0:00:00.00,KA,,0,0,0,code once,assert(_G.os.time() >= 0); math.randomseed(_G.os.time()); pal = {"&H40C0FF&","&HFF8040&","&H80FF80&","&HF0F0F0&"}; bar = "m 0 0 l 80 0 l 80 3 l 0 3"; spark = "m 40 0 l 46 34 l 80 40 l 46 46 l 40 80 l 34 46 l 0 40 l 34 34"; chip = "m 0 5 l 12 0 l 9 8 l 0 5"; st = {}; function keep(k,v) st[k] = v; return v end
Comment: 1,0:00:00.00,0:00:00.00,KA,,0,0,0,template pre-line notext loop 6,!retime("line",-40,0)!{\an5\move(!$lcenter+math.random(-40,40)!,$lmiddle,!$lcenter+math.random(-10,10)!,$lmiddle,0,110)\clip(0,!math.floor(line.top+(j-1)*$lheight/6)!,!meta.res_x!,!math.floor(line.top+j*$lheight/6)!)\1c!pal[(j%4)+1]!\3c&H101010&\bord2\blur0.8\shad0\alpha&H10&\t(80,110,\alpha&HFF&)}!orgline.text_stripped!
Comment: 3,0:00:00.00,0:00:00.00,KA,,0,0,0,template pre-line notext loop 10,!retime("line",-40,0)!{\an5\move(!$lcenter+math.random(-math.floor($lwidth*0.5),math.floor($lwidth*0.5))!,!$lmiddle+math.random(-math.floor($lheight*0.4),math.floor($lheight*0.4))!,!$lcenter+math.random(-math.floor($lwidth*0.3),math.floor($lwidth*0.3))!,!$lmiddle+math.random(-math.floor($lheight*0.4),math.floor($lheight*0.4))!,0,120)\1c!pal[(j%4)+1]!\bord0\blur0.5\shad0\fscx!math.random(10,math.max(20,math.floor($lwidth*0.3)))!\fscy!math.random(40,160)!\alpha&H10&\t(80,120,\alpha&HFF&)\p1}!bar!
Comment: 3,0:00:00.00,0:00:00.00,KA,,0,0,0,template pre-line notext loop 4,!retime("line",-40,0)!{\an5\move(!$lcenter+math.random(-math.floor($lwidth*0.4),math.floor($lwidth*0.4))!,!$lmiddle+math.random(-math.floor($lheight*0.4),math.floor($lheight*0.4))!,!$lcenter+math.random(-math.floor($lwidth*0.5),math.floor($lwidth*0.5))!,!$lmiddle+math.random(-math.floor($lheight*0.4),math.floor($lheight*0.4))!,!$ldur-80!,$ldur)\1c!pal[((j+1)%4)+1]!\bord0\blur0.5\shad0\fscx!math.random(12,math.max(24,math.floor($lwidth*0.35)))!\fscy!math.random(40,150)!\alpha&HFF&\t(!$ldur-80!,!$ldur-50!,\alpha&H20&)\t(!$ldur-20!,$ldur,\alpha&HFF&)\p1}!bar!
Comment: 1,0:00:00.00,0:00:00.00,KA,,0,0,0,template syl notext noblank,!retime("syl",0,syl.end_time >= line.duration and 0 or 40)!{\an5\pos($scenter,$smiddle)\1c!pal[(($si-1)%2)+1]!\bord0\blur6\alpha&H40&\shad0\fscx!math.floor(syl.width+20)!\fscy!math.floor(syl.height*1.2)!\fad(15,70)\t(0,$sdur,\fscx!math.floor(syl.width+40)!\fscy!math.floor(syl.height*1.5)!\alpha&HFF&)\p1}!spark!
Comment: 1,0:00:00.00,0:00:00.00,KA,,0,0,0,template char noblank,!retime("syl",0,0)!{\an5\move(!$center-7!,$middle,$center,$middle,0,!math.min(90,$dur)!)\1c&H40C0FF&\3c&H101010&\bord2\blur1\shad0\alpha&H40&\fscx130\fscy130\t(0,!math.min(90,$dur)!,\fscx100\fscy100\alpha&HFF&)}
Comment: 2,0:00:00.00,0:00:00.00,KA,,0,0,0,template char noblank,!retime("syl",0,0)!{\an5\pos($center,$middle)\1c&HFF8040&\3c&H101010&\4c&H000000&\4a&H60&\bord3\blur0.3\xshad2\yshad2\fscx130\fscy130\frz!math.random(-5,5)!\t(0,!math.max(30,math.floor($dur*0.5))!,\fscx110\fscy110\frz0\bord2.8)\t(!math.max(30,math.floor($dur*0.5))!,$dur,\fscx100\fscy100\1c&HFFFFFF&\bord2.5)!(syl.end_time >= line.duration) and "\\fad(0,40)" or ""!}
Comment: 3,0:00:00.00,0:00:00.00,KA,,0,0,0,template syl notext noblank loop 4,!retime("syl",0,syl.end_time >= line.duration and 0 or math.random(70,140))!{\an5\move(!$scenter+math.random(-math.floor(syl.width/2)-3,math.floor(syl.width/2)+3)!,!$smiddle+math.random(-6,6)!,!$scenter+math.random(12,36)*((j%2==0) and 1 or -1)!,!$smiddle+math.random(-24,24)!)\1c&HFFFFFF&\3c!pal[(($si+j)%4)+1]!\bord1.2\blur1.4\shad0\fscx!keep("sz",math.random(50,100))!\fscy!st.sz!\frz!math.random(-30,30)!\fad(15,100)\t(\frz!math.random(-60,60)!)\p1}!chip!
Comment: 2,0:00:00.00,0:00:00.00,KA,,0,0,0,template char noblank,!retime("start2syl",-40,0)!{\an5\pos($center,$middle)\1c&HFFFFFF&\3c&H101010&\4c&H000000&\4a&H60&\bord3\blur0.3\xshad2\yshad2\alpha&HFF&\t(!math.min(40,$dur)!,!math.min(60,$dur)!,\alpha&H00&)}
Comment: 2,0:00:00.00,0:00:00.00,KA,,0,0,0,template char noblank,!retime("syl2end",0,0)!{\an5\pos($center,$middle)\1c&HFFFFFF&\3c&H101010&\4c&H000000&\4a&H60&\bord3\blur0.3\xshad2\yshad2\fad(0,40)}
"#,
    );
    for i in 0..26 {
        let _ = writeln!(
            src,
            "Dialogue: 0,0:02:{:02}.00,0:02:{:02}.50,KA,,0,0,0,karaoke,{{\\k24}}Ka{{\\k15}}ze {{\\k8}}no{{\\k18}}ri{{\\k11}}ni {{\\k15}}to{{\\k15}}bu {{\\k23}}ha{{\\k10}}na {{\\k30}}bi{{\\k27}}ra{{\\k7}}ga {{\\k10}}ma{{\\k22}}u{{\\k17}}yo",
            i * 2,
            i * 2 + 2
        );
    }
    let script = parse_ass(&src).value;
    let engine = KaraTemplater::new(EngineConfig::default());
    c.bench_function("kara_templater_real_style_6500_fx", |b| {
        b.iter_batched(
            || script.clone(),
            |mut s| {
                let _ = black_box(engine.apply(&mut s, &MonoExtents));
            },
            BatchSize::LargeInput,
        );
    });
}
criterion_group!(
    benches,
    bench_kara_templater,
    bench_kara_templater_no_clone,
    bench_kara_templater_real_style_6500_fx
);
criterion_main!(benches);
