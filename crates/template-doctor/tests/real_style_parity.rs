use template_doctor::{Severity, lint_script};

/// Self-made fixture (no owner content) using the same template syntax as a real karaoke
/// project: inline $vars inside !expr!, \t with nested commas / backslashes, \clip and \move
/// with expressions, helper functions and state tables, all template kinds.
const REAL_STYLE_TEMPLATES: &str = r#"[Script Info]
ScriptType: v4.00+
PlayResX: 1920
PlayResY: 1080

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: KA,Arial,64,&H00FFFFFF,&H000000FF,&H00101010,&H00000000,0,0,0,0,100,100,1,0,1,2.5,0,8,80,80,30,1
Style: KB,Arial,64,&H00FFFFFF,&H000000FF,&H00101010,&H00000000,0,0,0,0,100,100,0,0,1,2.5,0,2,80,80,40,1
Style: KC,Verdana,60,&H00FFFFFF,&H000000FF,&H00101010,&H00000000,-1,0,0,0,100,100,1,0,1,2.5,0,8,80,80,30,1
Style: KD,Verdana,60,&H00FFFFFF,&H000000FF,&H00101010,&H00000000,-1,0,0,0,100,100,0,0,1,2.5,0,2,80,80,40,1
Style: KE,Verdana,60,&H00FFFFFF,&H000000FF,&H00101010,&H00000000,-1,0,0,0,100,100,1,0,1,2.5,0,9,80,80,50,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Comment: 0,0:00:00.00,0:00:00.00,KA,,0,0,0,code once,assert(_G.os.time() >= 0); math.randomseed(4242); pal = {"&H40C0FF&","&HFF8040&","&H80FF80&","&HF0F0F0&"}; bar = "m 0 0 l 80 0 l 80 3 l 0 3"; spark = "m 40 0 l 46 34 l 80 40 l 46 46 l 40 80 l 34 46 l 0 40 l 34 34"; chip = "m 0 5 l 12 0 l 9 8 l 0 5"; st = {}; function keep(k,v) st[k] = v; return v end
Comment: 1,0:00:00.00,0:00:00.00,KA,,0,0,0,template pre-line notext loop 6,!retime("line",-40,0)!{\an5\move(!$lcenter+math.random(-40,40)!,$lmiddle,!$lcenter+math.random(-10,10)!,$lmiddle,0,110)\clip(0,!math.floor(line.top+(j-1)*$lheight/6)!,!meta.res_x!,!math.floor(line.top+j*$lheight/6)!)\1c!pal[(j%4)+1]!\3c&H101010&\bord2\blur0.8\shad0\alpha&H10&\t(80,110,\alpha&HFF&)}!orgline.text_stripped!
Comment: 3,0:00:00.00,0:00:00.00,KA,,0,0,0,template pre-line notext loop 10,!retime("line",-40,0)!{\an5\move(!$lcenter+math.random(-math.floor($lwidth*0.5),math.floor($lwidth*0.5))!,!$lmiddle+math.random(-math.floor($lheight*0.4),math.floor($lheight*0.4))!,!$lcenter+math.random(-math.floor($lwidth*0.3),math.floor($lwidth*0.3))!,!$lmiddle+math.random(-math.floor($lheight*0.4),math.floor($lheight*0.4))!,0,120)\1c!pal[(j%4)+1]!\bord0\blur0.5\shad0\fscx!math.random(10,math.max(20,math.floor($lwidth*0.3)))!\fscy!math.random(40,160)!\alpha&H10&\t(80,120,\alpha&HFF&)\p1}!bar!
Comment: 3,0:00:00.00,0:00:00.00,KA,,0,0,0,template pre-line notext loop 4,!retime("line",-40,0)!{\an5\move(!$lcenter+math.random(-math.floor($lwidth*0.4),math.floor($lwidth*0.4))!,!$lmiddle+math.random(-math.floor($lheight*0.4),math.floor($lheight*0.4))!,!$lcenter+math.random(-math.floor($lwidth*0.5),math.floor($lwidth*0.5))!,!$lmiddle+math.random(-math.floor($lheight*0.4),math.floor($lheight*0.4))!,!$ldur-80!,$ldur)\1c!pal[((j+1)%4)+1]!\bord0\blur0.5\shad0\fscx!math.random(12,math.max(24,math.floor($lwidth*0.35)))!\fscy!math.random(40,150)!\alpha&HFF&\t(!$ldur-80!,!$ldur-50!,\alpha&H20&)\t(!$ldur-20!,$ldur,\alpha&HFF&)\p1}!bar!
Comment: 1,0:00:00.00,0:00:00.00,KA,,0,0,0,template syl notext noblank,!retime("syl",0,syl.end_time >= line.duration and 0 or 40)!{\an5\pos($scenter,$smiddle)\1c!pal[(($si-1)%2)+1]!\bord0\blur6\alpha&H40&\shad0\fscx!math.floor(syl.width+20)!\fscy!math.floor(syl.height*1.2)!\fad(15,70)\t(0,$sdur,\fscx!math.floor(syl.width+40)!\fscy!math.floor(syl.height*1.5)!\alpha&HFF&)\p1}!spark!
Comment: 1,0:00:00.00,0:00:00.00,KA,,0,0,0,template char noblank,!retime("syl",0,0)!{\an5\move(!$center-7!,$middle,$center,$middle,0,!math.min(90,$dur)!)\1c&H40C0FF&\3c&H101010&\bord2\blur1\shad0\alpha&H40&\fscx130\fscy130\t(0,!math.min(90,$dur)!,\fscx100\fscy100\alpha&HFF&)}
Comment: 2,0:00:00.00,0:00:00.00,KA,,0,0,0,template char noblank,!retime("syl",0,0)!{\an5\pos($center,$middle)\1c&HFF8040&\3c&H101010&\4c&H000000&\4a&H60&\bord3\blur0.3\xshad2\yshad2\fscx130\fscy130\frz!math.random(-5,5)!\t(0,!math.max(30,math.floor($dur*0.5))!,\fscx110\fscy110\frz0\bord2.8)\t(!math.max(30,math.floor($dur*0.5))!,$dur,\fscx100\fscy100\1c&HFFFFFF&\bord2.5)!(syl.end_time >= line.duration) and "\\fad(0,40)" or ""!}
Comment: 3,0:00:00.00,0:00:00.00,KA,,0,0,0,template syl notext noblank loop 4,!retime("syl",0,syl.end_time >= line.duration and 0 or math.random(70,140))!{\an5\move(!$scenter+math.random(-math.floor(syl.width/2)-3,math.floor(syl.width/2)+3)!,!$smiddle+math.random(-6,6)!,!$scenter+math.random(12,36)*((j%2==0) and 1 or -1)!,!$smiddle+math.random(-24,24)!)\1c&HFFFFFF&\3c!pal[(($si+j)%4)+1]!\bord1.2\blur1.4\shad0\fscx!keep("sz",math.random(50,100))!\fscy!st.sz!\frz!math.random(-30,30)!\fad(15,100)\t(\frz!math.random(-60,60)!)\p1}!chip!
Comment: 2,0:00:00.00,0:00:00.00,KB,,0,0,0,template line noblank,!retime("line",-40,0)!{\an5\pos($lcenter,$lmiddle)\1c&HFFFFFF&\3c&H101010&\4c&H000000&\4a&H60&\bord3\blur0.3\xshad2\yshad2\alpha&HFF&\t(40,60,\alpha&H00&)\fad(0,40)}
Comment: 0,0:00:00.00,0:00:00.00,KC,,0,0,0,code once,tone = {"&HE0A0FF&","&HA0C0FF&","&HFFB0D0&","&HB0E0FF&"}; disc = "m 40 0 b 94 0 94 80 40 80 b -14 80 -14 0 40 0"; kite = "m 8 0 l 16 8 l 8 16 l 0 8"; mem = {}; tmap = {}; tn = 0; function put(k,v) mem[k] = v; return v end; function pick(t) if not tmap[t] then tn = tn + 1; tmap[t] = tone[((tn-1)%4)+1] end; return tmap[t] end
Comment: 0,0:00:00.00,0:00:00.00,KC,,0,0,0,code line,ci = { 0, 0 }; cn = _G.unicode.len((orgline.text_stripped:gsub(" ",""))); function bump(i) ci[i] = ci[i] + 1; return "" end
Comment: 1,0:00:00.00,0:00:00.00,KC,,0,0,0,template pre-line notext,!retime("line",-40,0)!{\an5\pos($lcenter,$lmiddle)\1c!pick(line.start_time)!\bord0\blur10\alpha&HFF&\shad0\fscx!math.floor($lwidth*0.6)!\fscy!math.floor($lheight*1.05)!\t(0,70,\alpha&H70&)\t(70,!math.min(300,$ldur)!,\fscx!math.floor($lwidth*0.9)!\fscy!math.floor($lheight*1.3)!\alpha&HFF&)\p1}!disc!
Comment: 2,0:00:00.00,0:00:00.00,KC,,0,0,0,template char noblank,!bump(1)!!retime("start2syl",-40,0)!{\an5\1c&HFFFFFF&\3c&HA050D0&\bord2\blur3\shad0\fscx96\fscy96\fad(70,0)\move($center,!$middle+4!,$center,$middle,0,!math.min(120,$dur)!)\t(0,!math.min(120,$dur)!,\fscx100\fscy100\blur1.8)}
Dialogue: 0,0:01:10.00,0:01:12.52,KA,,0,0,0,karaoke,{\k24}Ka{\k15}ze {\k8}no{\k18}ri
Dialogue: 0,0:01:10.00,0:01:12.52,KB,,0,0,0,karaoke,Gió lên
Dialogue: 0,0:05:20.00,0:05:24.76,KC,,0,0,0,karaoke,{\k41}Ki{\k30}n
Comment: 2,0:00:00.00,0:00:00.00,KC,,0,0,0,template char noblank,!bump(2)!!retime("syl",0,0)!{\an5\pos($center,$middle)\1c&HFFFFFF&\3c!tone[(($si-1)%4)+1]!\bord2.6\blur3\shad0\fscx106\fscy106\t(0,!$dur*0.4!,\fscx102\fscy102\blur2.4)\t(!$dur*0.4!,$dur,\fscx100\fscy100\bord2\blur1.8\3c&HA050D0&)!(syl.end_time >= line.duration) and "\\fad(0,70)" or ""!}
Comment: 2,0:00:00.00,0:00:00.00,KC,,0,0,0,template char noblank,!retime("syl2end",0,0)!{\an5\pos($center,$middle)\1c&HFFFFFF&\3c&HA050D0&\bord2\blur1.8\shad0\fad(0,70)}
Comment: 3,0:00:00.00,0:00:00.00,KC,,0,0,0,template pre-line notext loop 2,!retime("line",-40,0)!{\an5\move(!$lcenter+math.random(-math.floor($lwidth*0.3),math.floor($lwidth*0.3))!,!$lmiddle+math.random(-5,5)!,!$lcenter+math.random(-math.floor($lwidth*0.35),math.floor($lwidth*0.35))!,!$lmiddle-math.random(10,20)!,0,!math.min(300,$ldur)!)\1c&HFFFFFF&\3c!pick(line.start_time)!\bord1\blur1.8\shad0\fscx!put("sz",math.random(40,66))!\fscy!mem.sz!\alpha&HFF&\t(0,50,\alpha&H00&)\t(120,!math.min(300,$ldur)!,\alpha&HFF&\frz!math.random(-35,35)!)\p1}!kite!
Comment: 2,0:00:00.00,0:00:00.00,KD,,0,0,0,template line noblank,!retime("line",-40,0)!{\an5\1c&HFFFFFF&\3c&HA050D0&\bord2\blur3\shad0\fscx96\fscy96\fad(70,70)\move($lcenter,!$lmiddle+4!,$lcenter,$lmiddle,0,!math.min(120,$ldur)!)\t(0,!math.min(120,$ldur)!,\fscx100\fscy100\blur1.8)}
Comment: 1,0:00:00.00,0:00:00.00,KE,,0,0,0,template syl notext noblank,!retime("syl",0,0)!{\an5\pos($scenter,$smiddle)\1c!tone[(line.i-1)%4+1]!\bord0\blur2\alpha&H20&\shad0\fscx55\fscy55\t(0,$sdur,\fscx210\fscy210\alpha&HFF&\blur5)\p1}!disc!
Comment: 2,0:00:00.00,0:00:00.00,KE,,0,0,0,template syl noblank,!retime("syl",0,0)!{\an5\pos($scenter,$smiddle)\1c&HFFFFFF&\3c!tone[(line.i-1)%4+1]!\bord3\blur4\shad0\fscx200\fscy200\fad(30,100)\t(0,150,\fscx160\fscy160\3c&HA050D0&\bord2.2\blur1.8)\t(150,$sdur,\fscx180\fscy180\blur2.5\alpha&H20&)}
Comment: 3,0:00:00.00,0:00:00.00,KE,,0,0,0,template syl notext noblank loop 3,!retime("syl",0,0)!{\an5\move(!$scenter+math.random(-math.floor(syl.width/2)-15,math.floor(syl.width/2)+15)!,!$smiddle+math.random(-12,12)!,!$scenter+math.random(-math.floor(syl.width/2)-35,math.floor(syl.width/2)+35)!,!$smiddle-math.random(20,40)!)\1c&HFFFFFF&\3c!tone[((line.i+j)%4)+1]!\bord1\blur1.8\shad0\fscx!put("sz",math.random(50,85))!\fscy!mem.sz!\fad(35,120)\t(\frz!math.random(-40,40)!)\p1}!kite!
Dialogue: 0,0:05:30.00,0:05:33.00,KD,,0,0,0,karaoke,Đêm sáng
Dialogue: 0,0:05:40.00,0:05:42.00,KE,,0,0,0,karaoke,{\k80}7
"#;

#[test]
fn real_style_templates_produce_zero_errors() {
    let script = ass_core::parse_ass(REAL_STYLE_TEMPLATES).value;
    let diags = lint_script(&script);
    let errors: Vec<_> = diags
        .iter()
        .filter(|d| d.severity == Severity::Error)
        .collect();
    assert!(
        errors.is_empty(),
        "expected 0 errors on valid real-style templates, got {}: {errors:#?}",
        errors.len()
    );
    assert!(
        diags.is_empty(),
        "expected 0 diagnostics on valid real-style templates, got {}: {diags:#?}",
        diags.len()
    );
}

#[test]
fn real_inline_expr_errors_are_still_reported() {
    let bad = "[Script Info]\nPlayResX: 1920\nPlayResY: 1080\n\n\
        [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
        Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
        [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
        Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template line,{\\pos(!$unknown_var + 1!,$lmiddle)\\t(0,1,2,3,4,\\blur1)}\n";
    let script = ass_core::parse_ass(bad).value;
    let diags = lint_script(&script);
    assert!(
        diags.iter().any(|d| d.code == "E_LUA_SYNTAX"),
        "expected E_LUA_SYNTAX for $unknown_var, got {diags:#?}"
    );
    assert!(
        diags.iter().any(|d| d.code == "E_TAG_ARG_COUNT"),
        "expected E_TAG_ARG_COUNT for 5-arg \\t, got {diags:#?}"
    );
}

#[test]
fn yutils_and_advanced_constructs_produce_zero_diagnostics() {
    let ass = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n\
        [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
        Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
        [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
        Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,Yutils = require(\"Yutils\"); include(\"utils.lua\"); recall.time = 0; do local u = _G.unicode.len(\"abc\"); _G.aegisub.debug.out(2, \"len=%d\", u) end\n\
        Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code syl,fxgroup.first_syl = (syl.i == 1)\n\
        Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template char fxgroup first_syl notext,!retime(\"line\")!{\\an5\\pos($left,$y)\\1vc(&HFF0000&,&H00FF00&,&H0000FF&,&HFFFFFF&)\\1va(&H00&,&H10&,&H20&,&H30&)\\p1}!Yutils.shape.text(char.text, line.styleref, nil, nil, nil, nil, 48)!\n\
        Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template furi noblank,!retime(\"syl\")!{\\pos($fleft,$fmiddle)\\bord!utils.interpolate(0.5,1,4)!}\n\
        Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,karaoke,{\\k50}漢字|かんじ\n";
    let script = ass_core::parse_ass(ass).value;
    let diags = lint_script(&script);
    assert!(
        diags.is_empty(),
        "expected 0 diagnostics on Yutils/char/furi/VSFilterMod script, got {diags:#?}"
    );
}
