use super::*;
use crate::sandbox::create_sandbox;
use ass_core::{AssStyle, parse_ass};
use karaskel::TextMetric;

struct MonoExtents;
impl TextExtents for MonoExtents {
    fn extents(&self, _style: &AssStyle, text: &str) -> TextMetric {
        #[allow(clippy::cast_precision_loss)]
        let width = (text.chars().count() as f64) * 20.0;
        TextMetric {
            width,
            height: 40.0,
            descent: 8.0,
            ext_lead: 0.0,
        }
    }
}

fn run_ass(ass: &str) -> (ScriptFile, RunReport) {
    let mut script = parse_ass(ass).value;
    let engine = KaraTemplater::new(EngineConfig::default());
    let report = engine
        .apply(&mut script, &MonoExtents)
        .expect("kara-templater apply");
    (script, report)
}

fn run_ass_both(ass: &str) -> (ScriptFile, RunReport) {
    let mut fast_script = parse_ass(ass).value;
    let mut plain_script = fast_script.clone();
    let engine = KaraTemplater::new(EngineConfig::default());
    let fast_res = engine.apply_impl::<true>(&mut fast_script, &MonoExtents);
    let plain_res = engine.apply_impl::<false>(&mut plain_script, &MonoExtents);
    match (fast_res, plain_res) {
        (Ok(fr), Ok(pr)) => {
            assert_eq!(fr.generated_fx_lines, pr.generated_fx_lines);
            assert_eq!(fr.processed_karaoke_lines, pr.processed_karaoke_lines);
            assert_eq!(fr.stripped_fx_lines, pr.stripped_fx_lines);
            let fast_evs: Vec<_> = fast_script.events().collect();
            let plain_evs: Vec<_> = plain_script.events().collect();
            assert_eq!(
                fast_evs, plain_evs,
                "fast path diverged from plain Lua path"
            );
            (fast_script, fr)
        }
        (Err(fe), Err(pe)) => {
            panic!("expected Ok but both failed: fast={fe}, plain={pe}");
        }
        (fast_r, plain_r) => {
            panic!("fast vs plain mismatch: fast={fast_r:?}, plain={plain_r:?}");
        }
    }
}

fn fx_lines(script: &ScriptFile) -> Vec<&AssEvent> {
    script
        .events()
        .filter(|e| e.kind() == EventKind::Dialogue && e.effect() == "fx")
        .collect()
}

fn base_header() -> &'static str {
    "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n\
     [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
     Style: Default,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\
     Style: Romaji,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,40,45,50,1\n\
     Style: Romaji-furigana,Arial,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,1,1,2,10,10,10,1\n\n\
     [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n"
}

// [UPGRADE] Templates need not be near the top of the Events section.
#[test]
fn bottom_template_and_code_once_apply_to_earlier_dialogue() {
    let rules = "Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl noblank,!label!:$si:\n\
                 Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,label = 'ok'\n";
    let rows = "Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,note,filler\n".repeat(64)
        + "Dialogue: 0,0:00:20.00,0:00:21.00,Default,,0,0,0,,{\\k20}a{\\k30}b\n\
           Dialogue: 0,0:00:20.00,0:00:21.00,Default,,0,0,0,fx,stale\n";
    let (top, _) = run_ass_both(&format!("{}{rules}{rows}", base_header()));
    let (bottom, report) = run_ass_both(&format!("{}{rows}{rules}", base_header()));
    assert_eq!(report.stripped_fx_lines, 1);
    assert_eq!(report.generated_fx_lines, 2);
    let fx = fx_lines(&bottom);
    assert_eq!(fx, fx_lines(&top));
    assert_eq!(fx[0].text(), "ok:1:a");
    assert_eq!(fx[1].text(), "ok:2:b");
}

// [AEGISUB] Apply only writes back matching sources. A fixed visual track can
// share its timing with a dormant karaoke style that has no active template.
#[test]
fn apply_keeps_inactive_karaoke_comments_until_explicit_strip() {
    let ass = format!(
        "{}Comment: 0,0:00:01.00,0:00:02.00,Romaji,,0,0,0,karaoke,{{\\k50}}hidden\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Romaji,,0,0,0,fixed,painted\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,fx,stale\n\
         Comment: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}active\n\
         Dialogue: 0,0:00:02.00,0:00:03.00,Romaji,,0,0,0,karaoke,visible\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template line,FX:\n",
        base_header()
    );
    let (first, report) = run_ass_both(&ass);
    assert_eq!(report.stripped_fx_lines, 1);
    assert_eq!(report.processed_karaoke_lines, 1);
    assert_eq!(report.generated_fx_lines, 1);
    let original = parse_ass(&ass).value;
    assert!(
        first
            .events()
            .filter(|e| e.effect() != "fx")
            .eq(original.events().filter(|e| e.effect() != "fx"))
    );
    assert_eq!(fx_lines(&first)[0].text(), "FX:active");
    let saved = ass_core::serialize_ass(&first);
    let (mut second, _) = run_ass_both(&saved);
    assert_eq!(ass_core::serialize_ass(&second), saved);
    assert_eq!(strip_fx_lines(&mut second), 1);
    assert!(
        second
            .events()
            .filter(|e| e.effect() == "karaoke")
            .map(AssEvent::kind)
            .eq([EventKind::Dialogue; 3])
    );
}

#[test]
fn disabled_template_keeps_comment_but_matching_nobase_restores_dialogue() {
    let ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,fxgroup.off = false\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template line fxgroup off,OFF:\n\
         Comment: 0,0:00:00.00,0:00:00.00,Romaji,,0,0,0,template line nobase,ON:\n\
         Comment: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,hidden\n\
         Comment: 0,0:00:01.00,0:00:02.00,Romaji,,0,0,0,karaoke,visible\n",
        base_header()
    );
    let (script, report) = run_ass_both(&ass);
    assert_eq!(report.generated_fx_lines, 1);
    assert_eq!(fx_lines(&script)[0].text(), "ON:visible");
    let mut sources = script.events().filter(|e| e.effect() == "karaoke");
    assert_eq!(sources.next().unwrap().kind(), EventKind::Comment);
    assert_eq!(sources.next().unwrap().kind(), EventKind::Dialogue);
}

// [AEGISUB] LuaParseKaraokeData always inserts an empty kara[0], even when
// ParseKaraokeSyllables returns one zero-duration, untagged text syllable.
#[test]
fn untagged_text_gets_a_separate_empty_syllable_and_one_char_pass() {
    let src = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code syl,visits = (visits or 0) + 1\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template notext,A:$si/$syln:!visits!\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template notext,B:$si:$sdur:$scenter\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template char,C:\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template,D:\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl noblank,unexpected\n\
         Comment: 0,0:00:12.00,0:00:14.00,Default,,0,0,0,karaoke,xy\n",
        base_header()
    );
    let (mut script, report) = run_ass_both(&src);
    assert_eq!(report.generated_fx_lines, 8);
    let expected = [
        "A:0/1:1",
        "B:0:0:940",
        "D:",
        "A:1/1:2",
        "B:1:0:960",
        "C:x",
        "C:y",
        "D:xy",
    ];
    let check = |s: &ScriptFile| {
        let actual: Vec<_> = fx_lines(s).into_iter().map(AssEvent::text).collect();
        assert_eq!(actual, expected);
    };
    check(&script);
    let rerun = KaraTemplater::new(EngineConfig::default())
        .apply(&mut script, &MonoExtents)
        .expect("reapply");
    assert_eq!(rerun.stripped_fx_lines, 8);
    assert_eq!(rerun.generated_fx_lines, 8);
    check(&script);
}

#[test]
fn untagged_text_matches_lua_kara_table_and_does_not_shift_tagged_lines() {
    let src = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code line,\
         assert(line.kara.n == 1 and line.kara[0].text_stripped == '' and line.kara[1].i == 1); \
         if line.kara[1].duration == 0 then \
         assert(line.kara[0].highlights.n == 1 and line.kara[1].highlights.n == 1) end\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,!line.kara[syl.i].duration!:\n\
         Dialogue: 0,0:00:15.00,0:00:16.00,Default,,0,0,0,,plain\n\
         Dialogue: 0,0:00:16.00,0:00:17.00,Default,,0,0,0,,{{\\k18}}timed\n",
        base_header()
    );
    let (script, _) = run_ass_both(&src);
    let actual: Vec<_> = fx_lines(&script).into_iter().map(AssEvent::text).collect();
    assert_eq!(actual, ["0:", "0:plain", "0:", "180:timed"]);
}

#[test]
#[allow(clippy::similar_names, clippy::too_many_lines)]
fn corpus_of_16_classic_karaoke_templates() {
    // 1. Classic syl position + inline vars (verify no double `line.left` offset!)
    let ass1 = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,{{\\an5\\pos($x,$y)\\t($sstart,$send,\\fscx120)}}\n\
         Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,karaoke,{{\\k50}}ka{{\\k50}}ra\n",
        base_header()
    );
    let (s1, r1) = run_ass_both(&ass1);
    assert_eq!(r1.generated_fx_lines, 3);
    assert_eq!(
        fx_lines(&s1)[0].text(),
        "{\\an5\\pos(920,1070)\\t(0,0,\\fscx120)}"
    );
    assert!(fx_lines(&s1)[1].text().contains("\\pos(940,1070)"));
    assert!(fx_lines(&s1)[1].text().contains("\\t(0,500,\\fscx120)}ka"));
    assert!(fx_lines(&s1)[2].text().contains("\\pos(980,1070)"));
    assert!(
        fx_lines(&s1)[2]
            .text()
            .contains("\\t(500,1000,\\fscx120)}ra")
    );

    // 2. retime("syl", 0, 0) + fade
    let ass2 = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,!retime(\"syl\",0,0)!{{\\fad(50,50)}}\n\
         Dialogue: 0,0:00:02.00,0:00:04.00,Default,,0,0,0,karaoke,{{\\k60}}A{{\\k40}}B\n",
        base_header()
    );
    let (s2, _) = run_ass_both(&ass2);
    let f2 = fx_lines(&s2);
    assert_eq!(f2.len(), 3);
    assert_eq!(f2[0].start().as_cs(), 200);
    assert_eq!(f2[0].end().as_cs(), 200);
    assert_eq!(f2[1].start().as_cs(), 200);
    assert_eq!(f2[1].end().as_cs(), 260);
    assert_eq!(f2[2].start().as_cs(), 260);
    assert_eq!(f2[2].end().as_cs(), 300);

    // 3. retime("preline", -300, 0) + retime("postline", 0, 300)
    let ass3 = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template line,!retime(\"preline\",-300,0)!{{\\fad(300,0)}}\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template line,!retime(\"postline\",0,300)!{{\\fad(0,300)}}\n\
         Dialogue: 0,0:00:05.00,0:00:08.00,Default,,0,0,0,karaoke,{{\\k100}}Hello\n",
        base_header()
    );
    let (s3, r3) = run_ass_both(&ass3);
    assert_eq!(r3.generated_fx_lines, 2);
    assert_eq!(fx_lines(&s3)[0].start().as_cs(), 470);
    assert_eq!(fx_lines(&s3)[0].end().as_cs(), 500);
    assert_eq!(fx_lines(&s3)[1].start().as_cs(), 800);
    assert_eq!(fx_lines(&s3)[1].end().as_cs(), 830);

    // 4. char-by-char wave with $ci / $cn and advancing per-char $left
    let ass4 = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template char,{{\\pos($left,$y)\\bord!$ci*2!}}\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}abc\n",
        base_header()
    );
    let (s4, r4) = run_ass_both(&ass4);
    assert_eq!(r4.generated_fx_lines, 3);
    assert_eq!(fx_lines(&s4)[0].text(), "{\\pos(930,1070)\\bord2}a");
    assert_eq!(fx_lines(&s4)[1].text(), "{\\pos(950,1070)\\bord4}b");
    assert_eq!(fx_lines(&s4)[2].text(), "{\\pos(970,1070)\\bord6}c");

    // 5. loop 4 particles with !j! and !maxj!
    let ass5 = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl loop 4,{{\\blur!j!}}\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}hi\n",
        base_header()
    );
    let (s5, r5) = run_ass_both(&ass5);
    assert_eq!(r5.generated_fx_lines, 8);
    assert_eq!(fx_lines(&s5)[7].text(), "{\\blur4}hi");

    // 6. maxloop(3) dynamic loop count
    let ass6 = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,!maxloop(3)!{{\\frz!j*10!}}\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}yo\n",
        base_header()
    );
    let (_, r6) = run_ass_both(&ass6);
    assert_eq!(r6.generated_fx_lines, 6);

    // 7. code once helper function + expression call
    let ass7 = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,function dbl(v) return v * 2 end\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,{{\\fs!dbl(24)!}}\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}ok\n",
        base_header()
    );
    let (s7, _) = run_ass_both(&ass7);
    assert_eq!(fx_lines(&s7)[0].text(), "{\\fs48}");
    assert_eq!(fx_lines(&s7)[1].text(), "{\\fs48}ok");

    // 8. relayer + restyle
    let ass8 = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,!relayer(5)!!restyle(\"Romaji\")!{{\\b1}}\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}x\n",
        base_header()
    );
    let (s8, _) = run_ass_both(&ass8);
    assert_eq!(fx_lines(&s8)[1].layer(), 5);
    assert_eq!(fx_lines(&s8)[1].style(), "Romaji");

    // 9. fxgroup conditional gating
    let ass9 = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,fxgroup.off = false; fxgroup.on = true\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl fxgroup off,{{\\b1}}\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl fxgroup on,{{\\i1}}\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}z\n",
        base_header()
    );
    let (s9, r9) = run_ass_both(&ass9);
    assert_eq!(r9.generated_fx_lines, 2);
    assert_eq!(fx_lines(&s9)[0].text(), "{\\i1}");
    assert_eq!(fx_lines(&s9)[1].text(), "{\\i1}z");

    // 10. noblank skips whitespace syllables
    let ass10 = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl noblank,{{\\b1}}\n\
         Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,karaoke,{{\\k30}}a{{\\k20}} {{\\k30}}b\n",
        base_header()
    );
    let (_, r10) = run_ass_both(&ass10);
    assert_eq!(r10.generated_fx_lines, 2);

    // 11. notext for vector drawing particles
    let ass11 = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl notext,{{\\p1}}m 0 0 l 10 0 10 10 0 10\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}hidden\n",
        base_header()
    );
    let (s11, _) = run_ass_both(&ass11);
    assert!(!fx_lines(&s11)[0].text().contains("hidden"));

    // 12. mixin appends extra tags to template syl
    let ass12 = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,{{\\an5}}\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,mixin syl,{{\\blur2}}\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}m\n",
        base_header()
    );
    let (s12, _) = run_ass_both(&ass12);
    assert_eq!(fx_lines(&s12)[0].text(), "{\\an5}{\\blur2}");
    assert_eq!(fx_lines(&s12)[1].text(), "{\\an5}{\\blur2}m");

    // 13. template all matches any style
    let ass13 = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template line all,{{\\fad(100,100)}}\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Romaji,,0,0,0,karaoke,{{\\k50}}r\n",
        base_header()
    );
    let (_, r13) = run_ass_both(&ass13);
    assert_eq!(r13.generated_fx_lines, 1);

    // 14. keeptags preserves original line tags
    let ass14 = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template line keeptags,{{\\an8}}\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\i1\\k50}}hi\n",
        base_header()
    );
    let (s14, _) = run_ass_both(&ass14);
    assert!(fx_lines(&s14)[0].text().contains("\\i1"));

    // 15. retime("start2syl", 0, 0) + retime("syl2end", 0, 0)
    let ass15 = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,!retime(\"start2syl\",0,0)!{{\\1c&HFFFFFF&}}\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,!retime(\"syl2end\",0,0)!{{\\1c&H00FFFF&}}\n\
         Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,karaoke,{{\\k50}}a{{\\k50}}b\n",
        base_header()
    );
    let (s15, r15) = run_ass_both(&ass15);
    assert_eq!(r15.generated_fx_lines, 6);
    assert_eq!(fx_lines(&s15)[5].end().as_cs(), 300);

    // 16. Idempotent regeneration (strip old fx + restore karaoke + re-apply)
    let mut s16 = s1;
    let engine = KaraTemplater::new(EngineConfig::default());
    let r16 = engine.apply(&mut s16, &MonoExtents).expect("regen");
    assert_eq!(r16.stripped_fx_lines, 3);
    assert_eq!(r16.generated_fx_lines, 3);
    assert_eq!(fx_lines(&s16).len(), 3);
}

#[test]
fn code_syl_runs_once_per_syllable_and_controls_fxgroup() {
    let ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code syl,n = (n or 0) + 1; fxgroup.even = (syl.i % 2 == 0)\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,{{\\t(!n!,!n!,\\b1)}}\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl fxgroup even,{{\\i1}}\n\
         Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,karaoke,{{\\k50}}a{{\\k50}}b\n",
        base_header()
    );
    let (script, report) = run_ass_both(&ass);
    let fxs = fx_lines(&script);
    assert_eq!(report.generated_fx_lines, 5);
    assert_eq!(fxs[0].text(), r"{\t(1,1,\b1)}");
    assert_eq!(fxs[1].text(), r"{\i1}");
    assert_eq!(fxs[2].text(), r"{\t(2,2,\b1)}a");
    assert_eq!(fxs[3].text(), r"{\t(3,3,\b1)}b");
    assert_eq!(fxs[4].text(), r"{\i1}b");
}

#[test]
fn furi_preline_multi_retime_and_error_atomicity() {
    let ass_furi = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Romaji,,0,0,0,template furi,{{\\pos($left,$y)}}\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Romaji,,0,0,0,karaoke,{{\\k50}}夢|<ゆめ\n",
        base_header()
    );
    let (sf, _) = run_ass_both(&ass_furi);
    let ff = fx_lines(&sf);
    assert_eq!(ff.len(), 1);
    assert_eq!(ff[0].style(), "Romaji-furigana");
    // Romaji has align=2 (bottom-center), MarginL=40, MarginR=45, MarginV=50 ->
    // left = floor(947.5 + 0.5) = 948, y = sy = sbottom = ltop = 1080 - 50 - 40 = 990.
    assert_eq!(ff[0].text(), r"{\pos(948,990)}ゆめ");

    // Aegisub 3.5.1 `pre-line` strips karaoke tags unless `keeptags` is set.
    let ass_pre = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template pre-line,{{\\fad(200,200)}}\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}ka{{\\k50}}ra\n",
        base_header()
    );
    let (sp, _) = run_ass_both(&ass_pre);
    assert_eq!(fx_lines(&sp)[0].text(), r"{\fad(200,200)}kara");

    let ass_multi = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl multi,!retime(\"syl\",0,0)!{{\\b1}}\n\
         Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,karaoke,{{\\k50}}星{{\\k40}}#\n",
        base_header()
    );
    let (sm, rm) = run_ass_both(&ass_multi);
    assert_eq!(rm.generated_fx_lines, 3);
    let fm = fx_lines(&sm);
    assert_eq!((fm[0].start().as_cs(), fm[0].end().as_cs()), (100, 100));
    assert_eq!((fm[1].start().as_cs(), fm[1].end().as_cs()), (100, 150));
    assert_eq!((fm[2].start().as_cs(), fm[2].end().as_cs()), (150, 190));

    let ass_rt = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template line,!retime(\"syl\",0,0)!$sstart,$send,\n\
         Dialogue: 0,0:00:05.00,0:00:07.00,Default,,0,0,0,karaoke,{{\\k200}}hi\n",
        base_header()
    );
    let (sr, _) = run_ass_both(&ass_rt);
    let fr = fx_lines(&sr);
    assert_eq!((fr[0].start().as_cs(), fr[0].end().as_cs()), (500, 700));
    assert_eq!(fr[0].text(), "0,2000,hi");

    let ass_err = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,error(\"boom\")\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,fx,existing_fx\n",
        base_header()
    );
    let mut s_err = parse_ass(&ass_err).value;
    assert!(
        KaraTemplater::new(EngineConfig::default())
            .apply(&mut s_err, &MonoExtents)
            .is_err()
    );
    assert_eq!(fx_lines(&s_err).len(), 1);
    assert_eq!(fx_lines(&s_err)[0].text(), "existing_fx");
}

#[test]
fn sandbox_blocks_io_os_loadlib_require_and_infinite_loops() {
    let ass_io = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,io.open(\"secret\")\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}a\n",
        base_header()
    );
    let mut s = parse_ass(&ass_io).value;
    let err = KaraTemplater::new(EngineConfig::default())
        .apply(&mut s, &MonoExtents)
        .expect_err("io must be blocked");
    assert!(matches!(err, KaraError::LuaError { line_index: 0, .. }));

    let ass_req = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,assert(not pcall(require, 'os') and not pcall(require, 'io') and not pcall(require, 'debug') and not pcall(include, 'evil.lua') and require('unicode') == unicode and require('utils') == utils and require('Yutils') == Yutils and load == nil and loadstring == nil and collectgarbage == nil and os.execute == nil)\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}a\n",
        base_header()
    );
    run_ass(&ass_req);

    let ass_loop = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,while true do end\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}a\n",
        base_header()
    );
    let mut s2 = parse_ass(&ass_loop).value;
    let cfg = EngineConfig {
        max_instructions: 50_000,
        ..EngineConfig::default()
    };
    let err2 = KaraTemplater::new(cfg)
        .apply(&mut s2, &MonoExtents)
        .expect_err("infinite loop must time out");
    assert!(matches!(err2, KaraError::LuaError { line_index: 0, .. }));
}

#[test]
fn bit_library_compat_works_under_lua51_and_luajit() {
    let ass = format!(
        "{}{}",
        base_header(),
        r"Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,{\1c&H!bit.tohex(bit.bor(bit.lshift(0x12,8),0x34), -4)!&\2c&H!bit.tohex(bit.band(0xFF0000AB, 0xFF), -2)!&\r!bit.rol(1,4)!,!bit.ror(16,4)!,!bit.tohex(bit.bswap(0x12345678),-8)!}
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{\k50}bit
"
    );
    let (script, report) = run_ass_both(&ass);
    assert_eq!(report.generated_fx_lines, 2);
    assert_eq!(
        fx_lines(&script)[1].text(),
        r"{\1c&H1234&\2c&HAB&\r16,1,78563412}bit"
    );
}

#[test]
fn parity_fixes_fxgroup_default_retime_delta_maxloop0_distinct_tables_and_vars() {
    let ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code,g_ran = (g_ran or 0) + 1\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template line,L:$li/$ln/$actor/$lstyle/$xres/$yres\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template pre-line,P:\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl fxgroup unset_grp repeat 2,!retime(\"delta\",100,200)!$start,$end,$lstart,$lend,!\"hello!\"!,$J,\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,!maxloop(0)!SKIP\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code syl,line.start_time = 99999; assert(orgline.start_time ~= 99999); syl.i = 99; assert(basesyl.i ~= 99)\n\
         Dialogue: 0,0:00:01.00,0:00:03.00,Default,Lead,5,6,7,karaoke,{{\\k50}}yo\n",
        base_header()
    );
    let (script, report) = run_ass_both(&ass);
    let fxs = fx_lines(&script);
    assert_eq!(report.generated_fx_lines, 6);
    assert!(fxs[0].text().starts_with("P:"));
    assert!(fxs[1].text().starts_with("L:1/1/Lead/Default/1920/1080"));
    assert_eq!(fxs[1].name(), "Lead");
    assert_eq!(
        (fxs[1].margin_l(), fxs[1].margin_r(), fxs[1].margin_v()),
        (5, 6, 7)
    );
    assert_eq!(fxs[2].text(), "1100,3200,1000,3000,hello!,1,");
    assert_eq!(fxs[3].text(), "1100,3200,1000,3000,hello!,2,");
    assert_eq!(fxs[4].text(), "1100,3200,1000,3000,hello!,1,yo");
    assert_eq!(fxs[5].text(), "1100,3200,1000,3000,hello!,2,yo");
}

#[test]
fn syl_relative_times_full_float_precision_and_expr_var_expansion() {
    let ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,$start,$end,$dur,$mid,!1/4!,!\"$si\"!\n\
         Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,karaoke,{{\\k50}}a{{\\k30}}b\n",
        base_header()
    );
    let (script, _) = run_ass_both(&ass);
    let fxs = fx_lines(&script);
    assert_eq!(fxs[0].text(), "0,0,0,0,0.25,0");
    assert_eq!(fxs[1].text(), "0,500,500,250,0.25,1a");
    assert_eq!(fxs[2].text(), "500,800,300,650,0.25,2b");
}

#[test]
fn ensure_main_subtitle_target_rejects_second_subtitle() {
    assert!(ensure_main_subtitle_target(false).is_ok());
    let err =
        ensure_main_subtitle_target(true).expect_err("second subtitle target must be rejected");
    assert!(matches!(err, KaraError::DisabledForSecondSubtitle));
    assert_eq!(
        err.to_string(),
        "Karaoke Templater Apply is only available on the main subtitle and is disabled for the second subtitle"
    );

    let ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,{{\\b1}}\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}a\n",
        base_header()
    );
    let mut script = parse_ass(&ass).value;
    let engine = KaraTemplater::new(EngineConfig::default());
    let checked_err = engine
        .apply_checked(&mut script, true, &MonoExtents)
        .expect_err("apply_checked must reject second subtitle");
    assert!(matches!(checked_err, KaraError::DisabledForSecondSubtitle));
    assert_eq!(fx_lines(&script), [] as [&AssEvent; 0]);
    assert!(
        engine
            .apply_checked(&mut script, false, &MonoExtents)
            .is_ok()
    );
}

#[test]
fn keeptags_unclosed_brace_does_not_hang() {
    let ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl keeptags,{{\\an5}}\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50\\i1}}hi {{unclosed\n",
        base_header()
    );
    let (script, report) = run_ass_both(&ass);
    assert_eq!(report.generated_fx_lines, 2);
    assert_eq!(fx_lines(&script)[0].text(), r"{\an5}");
    assert_eq!(fx_lines(&script)[1].text(), r"{\an5}{\i1}hi {unclosed");
}

#[test]
fn loopctl_j_j_terminates_and_excessive_loop_count_returns_error() {
    let ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl loop 5,!j == 2 and loopctl(j, j) or \"\"!J=!j!:\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}a\n",
        base_header()
    );
    let (script, report) = run_ass_both(&ass);
    assert_eq!(report.generated_fx_lines, 4);
    let fxs = fx_lines(&script);
    assert_eq!(fxs[0].text(), "J=1:");
    assert_eq!(fxs[1].text(), "J=2:");
    assert_eq!(fxs[2].text(), "J=1:a");
    assert_eq!(fxs[3].text(), "J=2:a");

    let ass_big = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl loop 999999,{{\\b1}}\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}a\n",
        base_header()
    );
    let mut s_big = parse_ass(&ass_big).value;
    let err = KaraTemplater::new(EngineConfig::default())
        .apply(&mut s_big, &MonoExtents)
        .expect_err("loop 999999 must be rejected");
    assert!(matches!(err, KaraError::LuaError { line_index: 0, .. }));
    assert!(err.to_string().contains("exceeds limit"));
}

#[test]
fn fast_retime_updates_lua_line_table_for_subsequent_expressions() {
    let ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,!retime(\"syl\",0,0)!!line.start_time!,!line.end_time!,!line.duration!:\n\
         Dialogue: 0,0:00:02.00,0:00:05.00,Default,,0,0,0,karaoke,{{\\k60}}A{{\\k40}}B\n",
        base_header()
    );
    let (script, report) = run_ass_both(&ass);
    assert_eq!(report.generated_fx_lines, 3);
    let fxs = fx_lines(&script);
    assert_eq!(fxs[0].text(), "2000,2000,0:");
    assert_eq!(fxs[1].text(), "2000,2600,600:A");
    assert_eq!(fxs[2].text(), "2600,3000,400:B");
}

#[test]
fn w5_fast_path_equivalence_globals_shadowing_syntax_and_edge_cases() {
    // 1. `code char` populates `syl` even when templates have no `!expr!`.
    let ass_code_char = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code char,fxgroup.show = (syl.text ~= \"b\")\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl fxgroup show,{{\\b1}}\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}ab{{\\k50}}c\n",
        base_header()
    );
    let (scc, _) = run_ass_both(&ass_code_char);
    assert_eq!(fx_lines(&scc).len(), 2);
    assert_eq!(fx_lines(&scc)[0].text(), "{\\b1}");
    assert_eq!(fx_lines(&scc)[1].text(), "{\\b1}c");

    // 2. Dynamic reassignment of `retime` via `_G` and `tenv` disables FastRetime.
    let ass_retime_override = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,local orig = tenv[\"re\" .. \"time\"]; _G[\"re\" .. \"time\"] = function(m, a, b) return orig(m, (a or 0) + 100, (b or 0) + 200) end\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,!retime(\"syl\",0,0)!{{\\b1}}\n\
         Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,karaoke,{{\\k50}}a\n",
        base_header()
    );
    let (sro, _) = run_ass_both(&ass_retime_override);
    assert_eq!(fx_lines(&sro)[1].start().as_cs(), 110);
    assert_eq!(fx_lines(&sro)[1].end().as_cs(), 170);

    // 3. Aliased `L = line` sees `FastRetime` update AND second template does NOT see stale `line`.
    let ass_alias = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,L = line\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,!retime(\"syl\",0,0)!!L.start_time!:\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,!L.start_time!:\n\
         Dialogue: 0,0:00:02.00,0:00:05.00,Default,,0,0,0,karaoke,{{\\k50}}a{{\\k50}}b\n",
        base_header()
    );
    let (sal, _) = run_ass_both(&ass_alias);
    let fal = fx_lines(&sal);
    assert_eq!(fal[0].text(), "2000:");
    assert_eq!(fal[1].text(), "2000:");
    assert_eq!(fal[2].text(), "2000:a");
    assert_eq!(fal[3].text(), "2000:a");
    assert_eq!(fal[4].text(), "2500:b");
    assert_eq!(fal[5].text(), "2000:b");

    // 4. `maxloop(0)` followed by another template must reset Lua `maxj` back to 1.
    let ass_maxloop_reset = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,!maxloop(0)!SKIP\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,!maxj!:$maxj:\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}x\n",
        base_header()
    );
    let (smr, _) = run_ass_both(&ass_maxloop_reset);
    assert_eq!(fx_lines(&smr).len(), 2);
    assert_eq!(fx_lines(&smr)[0].text(), "1:1:");
    assert_eq!(fx_lines(&smr)[1].text(), "1:1:x");

    // 5. `loop 0` / `repeat 0` emits 0 lines; `nobase` keeps source Dialogue; `$margin_l` uses
    //    line's own style (Romaji MarginL=40, not Default MarginL=10).
    let ass_misc = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Romaji,,0,0,0,template syl nobase loop 0,NEVER\n\
         Comment: 0,0:00:00.00,0:00:00.00,Romaji,,0,0,0,template syl nobase,$margin_l,$margin_r,$margin_v:\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Romaji,,0,0,0,karaoke,{{\\k50}}Tiếng\n",
        base_header()
    );
    let (smisc, _) = run_ass_both(&ass_misc);
    assert_eq!(fx_lines(&smisc).len(), 2);
    assert_eq!(fx_lines(&smisc)[0].text(), "40,45,50:");
    assert_eq!(fx_lines(&smisc)[1].text(), "40,45,50:Tiếng");
    assert!(
        smisc
            .events()
            .any(|e| e.kind() == EventKind::Dialogue && e.effect() == "karaoke")
    );

    // 6. `code` lines respect `fxgroup` gating.
    let ass_code_fxgroup = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,fxgroup.skip = false; cnt = 0\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code syl fxgroup skip,cnt = cnt + 1\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,!cnt!:\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}a\n",
        base_header()
    );
    let (scfg, _) = run_ass_both(&ass_code_fxgroup);
    assert_eq!(fx_lines(&scfg)[0].text(), "0:");
    assert_eq!(fx_lines(&scfg)[1].text(), "0:a");

    // 7. Lua 5.1 syntax errors (`!+5!`, `!1--2!`, `!retime("syl",100,)!`, `!$unknown_var!`) MUST
    //    return Err on BOTH fast path and plain path (never silently folded!).
    for bad_expr in ["!+5!", "!1--2!", "!retime(\"syl\",100,)!", "!$unknown_var!"] {
        let ass_bad = format!(
            "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,{bad_expr}\n\
             Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}a\n",
            base_header()
        );
        let engine = KaraTemplater::new(EngineConfig::default());
        let mut sf = parse_ass(&ass_bad).value;
        let mut sp = sf.clone();
        assert!(
            engine.apply_impl::<true>(&mut sf, &MonoExtents).is_err(),
            "fast path must reject invalid Lua 5.1 expr {bad_expr}"
        );
        assert!(
            engine.apply_impl::<false>(&mut sp, &MonoExtents).is_err(),
            "plain path must reject invalid Lua 5.1 expr {bad_expr}"
        );
    }

    // 8. Negative/huge times and empty script must never panic and must match plain path.
    let ass_times = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,!retime(\"abs\",-500,1e19)!ok\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}a\n",
        base_header()
    );
    let _ = run_ass_both(&ass_times);
    let _ = run_ass_both(base_header());
}

#[test]
#[allow(clippy::too_many_lines)]
fn aegisub_sandbox_helpers_all_9_and_fast_plain_equivalence() {
    // 1. `remember(name, value, default)` & `recall(name, default)`:
    //    covers non-nil value, nil+default fallback, `false` value preservation, and missing recall.
    let ass_mem = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,\
         remember(\"k1\", 42); remember(\"k2\", nil, 99); remember(\"flag\", false, true)\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,\
         !remember(\"s\"..syl.i, syl.i*10)!,!recall(\"k1\",0)!,!recall(\"k2\",0)!,\
         !tostring(recall(\"flag\",true))!,!recall(\"missing\",77)!,!tostring(recall(\"none\"))!,\
         !tostring(remember(\"nilonly\",nil))!,!recall(\"s\"..syl.i,0)!:\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}a{{\\k50}}b\n",
        base_header()
    );
    let (smem, _) = run_ass_both(&ass_mem);
    let fmem = fx_lines(&smem);
    assert_eq!(fmem.len(), 3);
    assert_eq!(fmem[0].text(), "0,42,99,false,77,nil,nil,0:");
    assert_eq!(fmem[1].text(), "10,42,99,false,77,nil,nil,10:a");
    assert_eq!(fmem[2].text(), "20,42,99,false,77,nil,nil,20:b");

    // 2. `set_temp(name, value)`: emits empty string inside `!set_temp(...)!`, sets `tenv[name]`
    //    and global `name`, and even if used to shadow `retime`, fast path matches plain path.
    let ass_temp = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,\
         !set_temp(\"offset\", syl.i * 5)!{{\\pos(!offset!,!tenv.offset!)}}\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}x{{\\k50}}y\n",
        base_header()
    );
    let (stemp, _) = run_ass_both(&ass_temp);
    let ftemp = fx_lines(&stemp);
    assert_eq!(ftemp.len(), 3);
    assert_eq!(ftemp[0].text(), "{\\pos(0,0)}");
    assert_eq!(ftemp[1].text(), "{\\pos(5,5)}x");
    assert_eq!(ftemp[2].text(), "{\\pos(10,10)}y");

    // `set_temp("retime", ...)` must defeat FastRetime optimization so FAST == PLAIN.
    let ass_temp_retime = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,\
         local orig = retime; set_temp(\"retime\", function(m, a, b) return orig(\"abs\", 300, 900) end)\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,!retime(\"syl\",0,0)!ok\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}z\n",
        base_header()
    );
    let (strt, _) = run_ass_both(&ass_temp_retime);
    let ftrt = fx_lines(&strt);
    assert_eq!(ftrt.len(), 2);
    assert_eq!(ftrt[0].start().as_cs(), 30);
    assert_eq!(ftrt[0].end().as_cs(), 90);

    // 3. `clamp(val, min, max)` and `interpolate(pct, min, max)` including pct < 0, pct > 1,
    //    exact bounds, midpoint, and descending range.
    let ass_math = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,\
         !clamp(-5,0,10)!,!clamp(0,0,10)!,!clamp(5,0,10)!,!clamp(10,0,10)!,!clamp(25,0,10)!|\
         !interpolate(-0.5,10,20)!,!interpolate(0,10,20)!,!interpolate(0.5,10,20)!,\
         !interpolate(1,10,20)!,!interpolate(1.5,10,20)!,!interpolate(0.25,100,0)!:\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}m\n",
        base_header()
    );
    let (smath, _) = run_ass_both(&ass_math);
    assert_eq!(
        fx_lines(&smath)[1].text(),
        "0,0,5,10,10|10,10,15,20,20,75:m"
    );

    // 4. `ass_color(r, g, b)` and `ass_alpha(a)`: BGR ordering, uppercase 2-digit hex, clamping,
    //    and float rounding.
    let ass_fmt = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,\
         !ass_color(255,0,0)!,!ass_color(0,255,0)!,!ass_color(0,0,255)!,\
         !ass_color(-10,300,127.6)!|!ass_alpha(0)!,!ass_alpha(128)!,!ass_alpha(255)!,\
         !ass_alpha(-5)!,!ass_alpha(300)!:\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}c\n",
        base_header()
    );
    let (sfmt, _) = run_ass_both(&ass_fmt);
    assert_eq!(
        fx_lines(&sfmt)[1].text(),
        "&H0000FF&,&H00FF00&,&HFF0000&,&H80FF00&|&H00&,&H80&,&HFF&,&H00&,&HFF&:c"
    );

    // 5. `interpolate_color(pct, c1, c2)` and `interpolate_alpha(pct, a1, a2)`:
    //    6-digit `&HBBGGRR&`, 8-digit `&HAABBGGRR&`, lowercase hex, missing trailing `&`,
    //    clamped `pct < 0` and `pct > 1`, and round-trip with `ass_color` / `ass_alpha`.
    let ass_interp = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,\
         !interpolate_color(-0.5,\"&H102030&\",\"&H405060&\")!,\
         !interpolate_color(0,\"&h12ab34&\",\"&HFFFFFF&\")!,\
         !interpolate_color(0.5,\"&H000000&\",\"&HFEFEFE&\")!,\
         !interpolate_color(1,ass_color(10,20,30),ass_color(40,50,60))!,\
         !interpolate_color(1.5,\"&H80000000&\",\"&H00112233&\")!,\
         !interpolate_color(0.5,\"&H80000000\",\"&H00FEFEFE\")!|\
         !interpolate_alpha(-1,\"&H20&\",\"&H80&\")!,\
         !interpolate_alpha(0,\"&h4a&\",\"&HFF&\")!,\
         !interpolate_alpha(0.5,\"&H00&\",\"&HFE&\")!,\
         !interpolate_alpha(1,ass_alpha(16),ass_alpha(240))!,\
         !interpolate_alpha(2,\"&H20&\",\"&H80&\")!,\
         !interpolate_alpha(0.5,\"&H00112233&\",\"&HFE445566&\")!:\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}g\n",
        base_header()
    );
    let (sinterp, _) = run_ass_both(&ass_interp);
    assert_eq!(
        fx_lines(&sinterp)[1].text(),
        "&H102030&,&H12AB34&,&H7F7F7F&,&H3C3228&,&H112233&,&H7F7F7F&|\
         &H20&,&H4A&,&H7F&,&HF0&,&H80&,&H7F&:g"
    );
}

/// W6 golden parity test against Aegisub 3.5.1 `kara-templater.lua` + `karaskel.lua`:
/// 100 source lines × two `{\k50}` syllables + one `template syl` line must emit 300 fx lines
/// (per line: leading tag-only `syl[0]` + two syllable effects), with exact alignment-dependent
/// `$x`/`$y` vs `$center`/`$middle` and `math.floor(v + 0.5)` rounding.
///
/// Assumed metric: `MonoExtents` (20 px per char, height 40 px, descent 8 px, `ext_lead` 0 px)
/// on `PlayResX=1920, PlayResY=1080`, `Default` style `Alignment=2, MarginL=10, MarginR=10, MarginV=10`.
#[test]
fn aegisub_351_golden_100_lines_two_k50_syls_emits_300_fx_with_exact_pos() {
    let mut src = String::from(base_header());
    src.push_str(
        "Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,{\\pos($x,$y)\\t($sstart,$send,\\fscx120)}\n",
    );
    for i in 0..100usize {
        let start_s = i * 2;
        let end_s = start_s + 2;
        let _ = writeln!(
            src,
            "Dialogue: 0,0:{:02}:{:02}.00,0:{:02}:{:02}.00,Default,,0,0,0,karaoke,{{\\k50}}ka{{\\k50}}ra",
            start_s / 60,
            start_s % 60,
            end_s / 60,
            end_s % 60,
        );
    }

    let (script, report) = run_ass_both(&src);
    assert_eq!(report.processed_karaoke_lines, 100);
    assert_eq!(report.generated_fx_lines, 300);
    let fxs = fx_lines(&script);
    assert_eq!(fxs.len(), 300);

    // Expected Aegisub 3.5.1 output per line (4 chars * 20px = 80px wide, height = 40px):
    // line.left = (1920 - 10 - 10 - 80)/2 + 10 = 920
    // line.bottom = 1080 - 10 = 1070 (valign = "bottom" for Alignment=2 -> $y = 1070)
    // syl[0] (""):   left=0, center=0  -> $x = floor(920 + 0 + 0.5) = 920, sstart=0, send=0
    // syl[1] ("ka"): left=0, center=20 -> $x = floor(920 + 20 + 0.5) = 940, sstart=0, send=500
    // syl[2] ("ra"): left=40,center=60 -> $x = floor(920 + 60 + 0.5) = 980, sstart=500, send=1000
    for line_idx in 0..100usize {
        let base = line_idx * 3;
        assert_eq!(fxs[base].text(), "{\\pos(920,1070)\\t(0,0,\\fscx120)}");
        assert_eq!(
            fxs[base + 1].text(),
            "{\\pos(940,1070)\\t(0,500,\\fscx120)}ka"
        );
        assert_eq!(
            fxs[base + 2].text(),
            "{\\pos(980,1070)\\t(500,1000,\\fscx120)}ra"
        );
    }

    // With `noblank`, Aegisub's `is_syl_blank(syl)` skips `syl[0]` (duration == 0) -> 200 fx lines.
    let src_noblank = src.replace("template syl,", "template syl noblank,");
    let (script_nb, report_nb) = run_ass_both(&src_noblank);
    assert_eq!(report_nb.generated_fx_lines, 200);
    assert_eq!(fx_lines(&script_nb).len(), 200);
    assert_eq!(
        fx_lines(&script_nb)[0].text(),
        "{\\pos(940,1070)\\t(0,500,\\fscx120)}ka"
    );
}

#[test]
fn aegisub_351_alignment_x_y_vs_center_middle_and_floor_rounding() {
    // Test left-top (Alignment=7), center-middle (Alignment=5), and right-bottom (Alignment=3)
    // with odd margin (MarginL=11) to verify `math.floor(v + 0.5)` rounding.
    let ass = "\
[Script Info]
ScriptType: v4.00+
PlayResX: 1920
PlayResY: 1080

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: LT,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,7,11,10,15,1
Style: CM,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,5,11,10,15,1
Style: RB,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,3,11,10,15,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl all noblank,$x,$y|$center,$middle|$syln:
Dialogue: 0,0:00:01.00,0:00:02.00,LT,,0,0,0,karaoke,{\\k50}a{\\k50}b
Dialogue: 0,0:00:02.00,0:00:03.00,CM,,0,0,0,karaoke,{\\k50}a{\\k50}b
Dialogue: 0,0:00:03.00,0:00:04.00,RB,,0,0,0,karaoke,{\\k50}a{\\k50}b
";
    let (script, report) = run_ass_both(ass);
    assert_eq!(report.generated_fx_lines, 6);
    let fxs = fx_lines(&script);
    // LT (align=7): left=11, top=15, middle=35. syl1("a"): left=0, center=10 -> x=11, y=15, center=21, middle=35
    assert_eq!(fxs[0].text(), "11,15|21,35|2:a");
    assert_eq!(fxs[1].text(), "31,15|41,35|2:b");
    // CM (align=5): left=(1920-11-10-40)/2+11=940.5, middle=540. syl1: center=950.5->951
    assert_eq!(fxs[2].text(), "951,540|951,540|2:a");
    assert_eq!(fxs[3].text(), "971,540|971,540|2:b");
    // RB (align=3): right=1910, left=1870, bottom=1065, middle=1045. syl1: right=20->x=1890, center=10->1880
    assert_eq!(fxs[4].text(), "1890,1065|1880,1045|2:a");
    assert_eq!(fxs[5].text(), "1910,1065|1900,1045|2:b");
}

#[test]
fn real_style_template_kinds_run_with_aegisub_semantics() {
    // Self-made fixture modelled on a real-world karaoke project (no owner content): covers
    // code once (_G.os.time, helper functions, state tables), code line (_G.unicode.len, ci/cn),
    // pre-line notext loop with \clip / meta.res_x / orgline.text_stripped, $ldur arithmetic,
    // syl notext noblank, char noblank (move / pos / boolean "\\fad" expression),
    // syl notext noblank loop with state helpers, line noblank, start2syl retime.
    let ass = r#"[Script Info]
ScriptType: v4.00+
PlayResX: 1920
PlayResY: 1080

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: KA,Arial,64,&H00FFFFFF,&H000000FF,&H00101010,&H00000000,0,0,0,0,100,100,1,0,1,2.5,0,8,80,80,30,1
Style: KB,Arial,64,&H00FFFFFF,&H000000FF,&H00101010,&H00000000,0,0,0,0,100,100,0,0,1,2.5,0,2,80,80,40,1
Style: KC,Verdana,60,&H00FFFFFF,&H000000FF,&H00101010,&H00000000,-1,0,0,0,100,100,1,0,1,2.5,0,8,80,80,30,1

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
"#;
    let (script, report) = run_ass(ass);
    // KA: 6 + 10 + 4 (pre-line loops) + 4 syls (syl) + 8 chars * 2 (char) + 4 syls * 4 (syl loop) = 56
    // KB: 1 (line)
    // KC: 1 (pre-line) + 3 chars (char) = 4
    assert_eq!(report.generated_fx_lines, 61);
    let fxs = fx_lines(&script);
    assert_eq!(fxs.len(), 61);
    // KA pre-line notext: start retimed -40 ms (0:01:09.96), Layer 1.
    // [UPGRADE] Aegisub 3.5.1 ignores `notext` on pre-line templates and appends the stripped line
    // text anyway (text shown twice, or text glued after a \p1 drawing). Owner rule: Aegisub bugs
    // are fixed, not copied - `notext` is honoured, so the text appears exactly once here.
    assert_eq!(fxs[0].layer(), 1);
    assert_eq!(fxs[0].start().as_cs(), 6996);
    assert_eq!(fxs[0].end().as_cs(), 7252);
    assert_eq!(fxs[0].style(), "KA");
    assert_eq!(fxs[0].effect(), "fx");
    assert!(fxs[0].text().ends_with("}Kaze nori"));
    assert_eq!(fxs[0].text().matches("Kaze nori").count(), 1);
    // Third pre-line template ($ldur = 2520): !$ldur-80! = 2440, $ldur = 2520
    assert!(fxs[16].text().contains("2440,2520)"));
    assert!(fxs[16].text().ends_with("}m 0 0 l 80 0 l 80 3 l 0 3"));
    assert!(!fxs[16].text().contains("Kaze nori"));
    // KB line noblank
    assert_eq!(fxs[56].style(), "KB");
    assert!(fxs[56].text().ends_with("Gió lên"));
    // KC pre-line notext ends with its drawing, no line text appended
    assert_eq!(fxs[57].style(), "KC");
    assert!(fxs[57].text().ends_with("b -14 80 -14 0 40 0"));
    assert!(!fxs[57].text().contains("Kin"));
}

#[test]
fn sandbox_g_recall_table_and_call_math_random_and_unicode_api() {
    let ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,\
         assert(_G == tenv and _G.unicode == unicode and _G.aegisub == aegisub and _G.utils == utils and _G.Yutils == Yutils); \
         recall.time = 100; remember(\"k\", 7); assert(recall.k == 7 and recall(\"k\", 0) == 7); \
         math.randomseed(42); \
         local r_inv = math.random(40, 15); assert(r_inv >= 15 and r_inv <= 40); \
         assert(math.random(0) == 0)\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code syl,\
         recall.time = recall.time + syl.duration\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl noblank,\
         !recall.time!,!_G.unicode.len(\"Āあ\")!,!unicode.codepoint(\"Āあ\",2)!,!unicode.charwidth(\"Āあ\",1)!,!unicode.charwidth(\"Āあ\",3)!,!unicode.to_upper_case(\"ab\")!,!unicode.to_lower_case(\"AB\")!,!table.concat((function() local t={{}} for c in unicode.chars(\"xあ\") do t[#t+1]=c end return t end)(), \",\")!:\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k30}}hi{{\\k20}}yo\n",
        base_header()
    );
    let (script, report) = run_ass_both(&ass);
    assert_eq!(report.generated_fx_lines, 2);
    let fxs = fx_lines(&script);
    assert_eq!(fxs[0].text(), "400,2,12354,2,3,AB,ab,x,あ:hi");
    assert_eq!(fxs[1].text(), "600,2,12354,2,3,AB,ab,x,あ:yo");
}

#[test]
fn aegisub_api_with_and_without_video_and_cancel_atomicity() {
    // 1. Without video metadata, video queries return nil / empty keyframes.
    let ass_no_vid = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,\
         assert(aegisub.video_size() == nil and aegisub.ms_from_frame(5) == nil and aegisub.frame_from_ms(500) == nil and #aegisub.keyframes() == 0); \
         _G.aegisub.debug.out(2, \"hello %s %d\", \"world\", 9); aegisub.log(\"direct log\")\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template line,!select(1, aegisub.text_extents(\"Default\", \"ab\"))!\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}ab\n",
        base_header()
    );
    let (s0, r0) = run_ass_both(&ass_no_vid);
    assert_eq!(r0.logs, vec!["hello world 9", "direct log"]);
    assert_eq!(fx_lines(&s0)[0].text(), "40ab");

    // 2. With VideoContext supplied, video_size, ms_from_frame, frame_from_ms, keyframes work.
    let ass_vid = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,\
         local w, h, ar, art = _G.aegisub.video_size(); \
         local m1 = aegisub.ms_from_frame(1); local f1 = aegisub.frame_from_ms(m1); \
         local kfs = aegisub.keyframes(); \
         assert(w == 1920 and h == 1080 and math.abs(ar - 1920/1080) < 1e-6 and art == 2 and f1 == 1 and kfs[1] == 0 and kfs[2] == 24)\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template line,!table.concat({{aegisub.text_extents(line.styleref, \"abc\")}}, \",\")!:\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}z\n",
        base_header()
    );
    let cfg = EngineConfig {
        video: Some(VideoContext {
            width: 1920,
            height: 1080,
            aspect_ratio: 0.0,
            aspect_ratio_type: 2,
            fps_num: 24_000,
            fps_den: 1001,
            frame_times_ms: Vec::new(),
            keyframes: vec![0, 24, 96],
        }),
        ..EngineConfig::default()
    };
    let mut sv = parse_ass(&ass_vid).value;
    let rv = KaraTemplater::new(cfg)
        .apply(&mut sv, &MonoExtents)
        .expect("video context apply");
    assert_eq!(rv.generated_fx_lines, 1);
    assert_eq!(fx_lines(&sv)[0].text(), "60,40,8,0:z");

    // 3. `aegisub.cancel()` aborts cleanly without mutating the input script.
    let ass_cancel = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code syl,if syl.i == 1 then aegisub.cancel() end\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,{{\\b1}}\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}keep\n",
        base_header()
    );
    let mut sc = parse_ass(&ass_cancel).value;
    let orig = sc.clone();
    let err = KaraTemplater::new(EngineConfig::default())
        .apply(&mut sc, &MonoExtents)
        .expect_err("cancel must return KaraError::Cancelled");
    assert!(matches!(err, KaraError::Cancelled));
    assert_eq!(sc.events().count(), orig.events().count());
    assert!(sc.events().all(|e| e.effect() != "fx"));
}

#[test]
fn char_target_prespace_parent_syl_fxgroup_and_1arg_retime() {
    // 1. `template char` with leading prespace `{\k50} a`, parent syl `$sleft`/`$swidth` vs
    //    char `$left`/`char.left`/`char.syl.width`, `code char`, and `fxgroup.first_syl`.
    let ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code char,\
         fxgroup.first_syl = (char.syl.i == 1)\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template char noblank fxgroup first_syl,\
         !retime(\"syl\")!$left,$sleft,!char.i!,!char.n!,!char.syl.width!:\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template line,!retime(\"line\")!!maxloop(math.ceil($dur/500))!!j!/!maxj!:\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl noblank,!retime(\"start2syl\")!S2S:\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl noblank,!retime(\"syl2end\")!S2E:\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k40}} ab{{\\k60}}cd\n",
        base_header()
    );
    let (script, report) = run_ass_both(&ass);
    let fxs = fx_lines(&script);
    // template line maxloop(2) = 2 lines
    // template char fxgroup first_syl on syl 1 (" ab", prespace=" ", noblank skips " ") = 2 lines
    // template syl start2syl & syl2end on 2 syls = 4 lines -> total 8
    assert_eq!(report.generated_fx_lines, 8);
    // `line` duration is 1000 ms -> maxloop(ceil(1000/500)) = 2
    assert_eq!(fxs[0].start().as_cs(), 100);
    assert_eq!(fxs[0].end().as_cs(), 200);
    assert_eq!(fxs[0].text(), "1/2: abcd");
    assert_eq!(fxs[1].text(), "2/2: abcd");
    // In MonoExtents (font size 40 -> char width 20):
    // Line text stripped = " abcd" (len 5 -> width 100, left = 960 - 50 = 910).
    // syl[1] = " ab": prespace = " " (w=20), stripped = "ab" (w=40 -> left = 20, screen left = 930).
    // Char 'a' (cidx=1 -> char.i=2 of cn=3) sits at screen 930 (== $sleft!), width=20, char.syl.width=40!
    assert_eq!(fxs[2].text(), "930,930,2,3,40:a");
    assert_eq!(fxs[3].text(), "950,930,3,3,40:b");
    assert_eq!(fxs[2].start().as_cs(), 100);
    assert_eq!(fxs[2].end().as_cs(), 140);
    // 1-arg start2syl & syl2end on syl 2 (start=1400, end=2000)
    assert_eq!(fxs[6].start().as_cs(), 100);
    assert_eq!(fxs[6].end().as_cs(), 140);
    assert_eq!(fxs[7].start().as_cs(), 200);
    assert_eq!(fxs[7].end().as_cs(), 200);
}

#[test]
fn utils_module_and_lua_stdlib_extensions() {
    let ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,\
         local c_s = utils.ass_style_color(255, 16, 32, 128); \
         assert(c_s == \"&H802010FF&\"); \
         local r, g, b, a = utils.extract_color(c_s); \
         assert(r == 255 and g == 16 and b == 32 and a == 128); \
         assert(utils.color_from_style(c_s) == \"&H2010FF&\"); \
         assert(utils.alpha_from_style(c_s) == \"&H80&\"); \
         local hr, hg, hb = utils.HSV_to_RGB(120, 1, 1); assert(hr == 0 and hg == 255 and hb == 0); \
         local lr, lg, lb = utils.HSL_to_RGB(240, 1, 0.5); assert(lr == 0 and lg == 0 and lb == 255); \
         assert(string.trim(\"  hi  \") == \"hi\"); \
         local h, t = string.headtail(\"  one   two three\"); assert(h == \"one\" and t == \"two three\"); \
         local ws = {{}}; for w in string.words(\"a  b c\") do ws[#ws+1] = w end; assert(table.concat(ws, \",\") == \"a,b,c\"); \
         local orig = {{ nested = {{ 1 }} }}; local cpy = table.copy(orig); local deep = table.copy_deep(orig); \
         deep.nested[1] = 99; assert(orig.nested[1] == 1 and math.trim(15, 0, 10) == 10)\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template line,\
         !utils.interpolate(0.5, 10, 20)!,!utils.interpolate_color(0.5, \"&H000000&\", \"&HFFFFFF&\")!,!utils.interpolate_alpha(0.5, \"&H00&\", \"&HFE&\")!,!(function() local n=0; for s,e,i,tot in utils.frames(0,100,40) do n=n+1 end return n end)()!:\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}u\n",
        base_header()
    );
    let (script, report) = run_ass_both(&ass);
    assert_eq!(report.generated_fx_lines, 1);
    assert_eq!(fx_lines(&script)[0].text(), "15,&H808080&,&H7F&,3:u");
}

#[test]
fn karaskel_subtables_kara_furi_inline_fx_highlights_and_styleref() {
    let ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Romaji,,0,0,0,code line,\
         assert(line.kara[0].i == 0 and line.kara.n == 2 and line.kara[1].prespace == \" \"); \
         assert(line.kara[2].inline_fx == \"furi_fx\" and line.kara[2].highlights.n == 2); \
         assert(line.furi.n == 1 and line.furi[1].text == \"かんじ\"); \
         assert(line.styleref.color1 == \"&H00FFFFFF&\" and styles[\"Romaji\"].fontname == \"Arial\")\n\
         Comment: 0,0:00:00.00,0:00:00.00,Romaji,,0,0,0,code syl,\
         assert(syl.style.name == \"Romaji\"); line.start_time = 99999; assert(orgline.text_stripped == \" a漢\")\n\
         Comment: 0,0:00:00.00,0:00:00.00,Romaji,,0,0,0,template syl fx lead,!syl.prespace!|!syl.postspace!|!syl.text_spacestripped!:\n\
         Comment: 0,0:00:00.00,0:00:00.00,Romaji,,0,0,0,template furi noblank,F:!furi.i!/!furi.n!:!furi.text!:\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Romaji,,0,0,0,karaoke,{{\\-lead\\k30}} a{{\\-furi_fx\\k20}}漢|かんじ{{\\k20}}#\n",
        base_header()
    );
    let (script, report) = run_ass_both(&ass);
    let fxs = fx_lines(&script);
    assert_eq!(report.generated_fx_lines, 2);
    assert_eq!(fxs[0].text(), " ||a: a");
    assert_eq!(fxs[1].style(), "Romaji-furigana");
    assert_eq!(fxs[1].text(), "F:1/1:かんじ:かんじ");
}

#[test]
fn yutils_pure_rust_shape_math_ass_and_utf8() {
    let ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,\
         Y = require(\"Yutils\"); assert(Y == yutils); \
         local s = \"m 0 0 l 20 0 l 20 10 l 0 10\"; \
         local m = Y.shape.move(s, 5, -2); \
         local x0, y0, x1, y1 = Y.shape.bounding(m); \
         assert(x0 == 5 and y0 == -2 and x1 == 25 and y1 == 8); \
         local sc = Y.shape.scale(\"m 0 0 l 10 20\", 2, 0.5); \
         local sx0, sy0, sx1, sy1 = Y.shape.bounding(sc); assert(sx1 == 20 and sy1 == 10); \
         local rot = Y.shape.rotate(\"m 10 0 l 10 10\", 90); \
         local fl = Y.shape.flatten(\"m 0 0 b 5 10 15 10 20 0\", 1); assert(fl:find(\"l \") ~= nil); \
         local fi = Y.shape.filter(\"m 1 2 l 3 4\", function(x, y) return x * 2, y + 1 end); assert(fi == \"m 2 3 l 6 5\"); \
         local sp = Y.shape.split(\"m 0 0 l 10 0\", 2); assert(sp:find(\"l 2 0\") ~= nil); \
         local ol = Y.shape.to_outline(\"m 0 0 l 20 0 l 20 20 l 0 20\", 2); assert(#ol > 0); \
         local txt_shape = Yutils.shape.text(\"A\", line.styleref, nil, nil, nil, nil, 48); \
         assert(txt_shape:sub(1, 2) == \"m \"); \
         local mat = Y.math.create_matrix().translate(3, 4); local tx, ty = mat.transform(1, 2); assert(tx == 4 and ty == 6); \
         local bpt = Y.math.bezier(0.5, {{ {{0,0}}, {{10,0}} }}); assert(bpt[1] == 5 and bpt[2] == 0); \
         assert(Y.math.distance(3, 4) == 5 and Y.math.round(1.6) == 2 and Y.math.trim(9, 0, 5) == 5); \
         assert(Y.ass.convert_coloralpha(\"&H00FFFFFF&\") ~= nil and Y.utf8.len(\"aあ\") == 2)\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template line notext,!Y.shape.move(\"m 0 0 l 10 0\", 2, 3)!\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}v\n",
        base_header()
    );
    let (script, report) = run_ass_both(&ass);
    assert_eq!(report.generated_fx_lines, 1);
    assert_eq!(fx_lines(&script)[0].text(), "m 2 3 l 12 3");
}

#[test]
fn high_headroom_multi_loop_and_fast_expr_parity() {
    use std::fmt::Write as _;
    // Stress test: 40-loop x 6 templates + arithmetic FastExpr + 1-arg retime across 40 syls (9,600+ lines).
    let mut ass = String::from(base_header());
    ass.push_str(
        "Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,recall.time = 0\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl noblank loop 40,!retime(\"line\")!{\\pos(!($left+$right)/2!,!$y+480!)\\fad(!990+j*2!,0)}\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl noblank loop 40,!retime(\"syl\")!{\\pos($center,!$y-100!)\\bord!j*0.5!}\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl noblank loop 40,!retime(\"start2syl\")!{\\pos($x,$y)}\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl noblank loop 40,!retime(\"syl2end\")!{\\pos($x,$y)}\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl noblank loop 40,!retime(\"syl\",0,50)!{\\alpha&H80&}\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl noblank loop 40,!retime(\"line\",-50,50)!{\\blur1}\n\
         Dialogue: 0,0:00:01.00,0:00:09.00,Default,,0,0,0,karaoke,",
    );
    for idx in 0..40 {
        let _ = write!(ass, "{{\\k20}}s{idx}");
    }
    ass.push('\n');

    let (script, report) = run_ass_both(&ass);
    assert_eq!(report.generated_fx_lines, 9600);
    let fxs = fx_lines(&script);
    assert_eq!(fxs.len(), 9600);
    assert!(fxs[0].text().contains("\\fad(992,0)"));
    assert!(fxs[39].text().contains("\\fad(1070,0)"));
}

#[test]
fn lazy_sandbox_globals_and_minimal_code_syl_fast_plain_parity() {
    // 1. Minimal `code syl` + `fxgroup` + `FastRetime` + `mixin`: must run with minimal tables
    // and zero unused Lua helper compilation while keeping fast/plain bit-identical.
    let ass_min = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code syl,fxgroup.even = (syl.i % 2 == 0)\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl noblank fxgroup even,!retime(\"syl\",0,0)!{{\\an5}}\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,mixin syl,{{\\blur2}}\n\
         Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,karaoke,{{\\k20}}a{{\\k20}}b{{\\k20}}c{{\\k20}}d\n",
        base_header()
    );
    let (s_min, r_min) = run_ass_both(&ass_min);
    assert_eq!(r_min.generated_fx_lines, 2);
    assert_eq!(fx_lines(&s_min)[0].text(), "{\\an5}{\\blur2}b");
    assert_eq!(fx_lines(&s_min)[1].text(), "{\\an5}{\\blur2}d");

    // 2. Direct lazy access to stdlib extensions (`string:trim`, `table.copy`, `math.trim`,
    // `math.random`), `_G.os`, `_G.bit`, `clamp`, `recall`, `retime("syl")` w/ custom fn, and `pairs(_G)`.
    let ass_lazy = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,\
         assert((\"  hi  \"):trim() == \"hi\"); \
         local a, b = string.headtail(\"one two\"); assert(a == \"one\" and b == \"two\"); \
         local t = table.copy({{ k = 7 }}); assert(t.k == 7); \
         assert(math.trim(12, 1, 5) == 5); \
         assert(math.random(0) == 0); \
         local rv = math.random(9, 5); assert(rv >= 5 and rv <= 9); \
         assert(_G.os.time() >= 0 and _G.bit.band(6, 3) == 2); \
         assert(clamp(-3, 0, 5) == 0 and ass_color(255, 0, 0) == \"&H0000FF&\"); \
         recall.n = 4\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl noblank,\
         !retime(\"syl\",0,0)!{{\\bord!recall.n!\\fscx!_G.unicode.len(\"ab\")*50!}}\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}x\n",
        base_header()
    );
    let (s_lazy, r_lazy) = run_ass_both(&ass_lazy);
    assert_eq!(r_lazy.generated_fx_lines, 1);
    assert_eq!(fx_lines(&s_lazy)[0].text(), "{\\bord4\\fscx100}x");
}

#[test]
fn yutils_shape_split_rejects_huge_and_non_finite_coordinates_fast() {
    let inf_ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl noblank,!Yutils.shape.split(\"m -1e308 0 l 1e308 0\", 1)!\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}a\n",
        base_header()
    );
    let mut script_inf = parse_ass(&inf_ass).value;
    let engine = KaraTemplater::new(EngineConfig::default());
    let err_inf = engine.apply(&mut script_inf, &MonoExtents);
    assert!(
        err_inf.is_err(),
        "extreme infinity shape must return Err fast"
    );

    let huge_ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl noblank,!Yutils.shape.split(\"m 0 0 l 1e9 0\", 0.05)!\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}a\n",
        base_header()
    );
    let mut script_huge = parse_ass(&huge_ass).value;
    let err_huge = engine.apply(&mut script_huge, &MonoExtents);
    assert!(
        err_huge.is_err(),
        "oversized vertex split must return Err fast"
    );

    // Normal split still succeeds and preserves shape output.
    let ok_ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl noblank,!Yutils.shape.split(\"m 0 0 l 10 0\", 5)!\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}a\n",
        base_header()
    );
    let (ok_script, ok_report) = run_ass_both(&ok_ass);
    assert_eq!(ok_report.generated_fx_lines, 1);
    assert_eq!(fx_lines(&ok_script)[0].text(), "m 0 0 l 5 0 10 0a");
}

#[test]
fn large_style_table_uses_case_insensitive_style_lookup_map() {
    use std::fmt::Write as _;
    let mut ass = String::from(base_header());
    let insert_idx = ass.find("\n[Events]").expect("events");
    let mut extra_styles = String::new();
    for i in 0..20usize {
        let _ = write!(
            extra_styles,
            "\nStyle: CustomStyle_{i},Arial,32,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1"
        );
    }
    ass.insert_str(insert_idx, &extra_styles);
    ass.push_str(
        "Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl noblank all,!retime(\"syl\",0,0)!{\\fscx!aegisub.text_extents(\"customstyle_19\", \"hi\")*10!}\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,customstyle_19,,0,0,0,karaoke,{\\k50}hi\n",
    );
    let (script, report) = run_ass_both(&ass);
    assert_eq!(report.generated_fx_lines, 1);
    assert_eq!(fx_lines(&script)[0].text(), "{\\fscx400}hi");
}

#[test]
fn h04_h05_h07_mutex_free_font_retime_expr_vars_and_multi_k_keeptags() {
    // H-05: retime/relayer/restyle refresh $start/$end/$layer/$style even when Lua `line` table is elided.
    let retime_ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl noblank,!retime(\"syl\", 50, 50)!!relayer(7)!!$start!-!$layer!\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}a\n",
        base_header()
    );
    let (retimed_script, retimed_rep) = run_ass_both(&retime_ass);
    assert_eq!(retimed_rep.generated_fx_lines, 1);
    let fx_retime = &fx_lines(&retimed_script)[0];
    assert_eq!(fx_retime.text(), "1050-7a");
    assert_eq!(fx_retime.layer(), 7);

    // H-07: multiple \k tags in one {...} block match karaskel syllable indices in keeptags mode.
    let multi_k_ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl keeptags noblank,\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k20\\blur1\\k40\\fs30}}a{{\\k30}}b\n",
        base_header()
    );
    let (multi_script, multi_rep) = run_ass_both(&multi_k_ass);
    assert_eq!(multi_rep.generated_fx_lines, 2);
    let fx = fx_lines(&multi_script);
    assert_eq!(fx[0].text(), "{\\fs30}a");
    assert_eq!(fx[1].text(), "b");

    // H-04: Yutils.shape.text with an unindexed missing font completes safely without holding lock over disk I/O.
    let yutils_ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl noblank,!Yutils.shape.text(\"MissingFont_H04_XYZ\", \"a\")!\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}a\n",
        base_header()
    );
    let (_, yutils_rep) = run_ass_both(&yutils_ass);
    assert_eq!(yutils_rep.generated_fx_lines, 1);
}

#[test]
fn w14_basesyl_char_furi_keeptags_hash_and_dollar_ci_cn() {
    // 1) `basesyl` stays bound to the parent syllable inside both `template char` and `template furi`.
    let char_furi_ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template char noblank,!basesyl.text_stripped!:!syl.text_stripped!-\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template furi noblank,!basesyl.text_stripped!>!syl.text_stripped!-\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}漢|か{{\\k50}}字|じ\n",
        base_header()
    );
    let (cf_script, cf_rep) = run_ass_both(&char_furi_ass);
    assert_eq!(cf_rep.generated_fx_lines, 4);
    let cf_texts: Vec<&str> = fx_lines(&cf_script).iter().map(|e| e.text()).collect();
    assert!(cf_texts.contains(&"漢:漢-漢"), "{cf_texts:?}");
    assert!(cf_texts.contains(&"字:字-字"), "{cf_texts:?}");
    assert!(cf_texts.contains(&"漢>か-か"), "{cf_texts:?}");
    assert!(cf_texts.contains(&"字>じ-じ"), "{cf_texts:?}");

    // 2) `keeptags` syncs syllable indices across `#` / fullwidth `＃` highlights and strips `|furi`.
    let keep_ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl keeptags noblank,\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k20}}Ka|か{{\\k15}}#{{\\k15}}＃{{\\k30\\b1}}ra|ら\n",
        base_header()
    );
    let (keep_script, keep_rep) = run_ass_both(&keep_ass);
    assert_eq!(keep_rep.generated_fx_lines, 2);
    let kfx = fx_lines(&keep_script);
    assert_eq!(kfx[0].text(), "Ka");
    assert_eq!(kfx[1].text(), r"{\b1}ra");

    // 3) Plain `ci`/`cn` still resolve Lua globals, while `$ci`/`$cn` evaluate fast char vars.
    let var_ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,ci = 99; cn = 88\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template char noblank,!ci!:!cn!|!$ci!:!$cn!-\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}ab\n",
        base_header()
    );
    let (var_script, var_rep) = run_ass_both(&var_ass);
    assert_eq!(var_rep.generated_fx_lines, 2);
    let vfx = fx_lines(&var_script);
    assert_eq!(vfx[0].text(), "99:88|1:2-a");
    assert_eq!(vfx[1].text(), "99:88|2:2-b");
}

#[test]
fn w14_p0_13_14_15_and_p1_37_38_sandbox_yutils_frames_and_getfenv() {
    // 1) P0 #13 & #14: `newproxy` and `coroutine` are nil; coroutine.wrap infinite loop and pcall loop abort cleanly.
    let sandbox_ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,assert(newproxy == nil and coroutine == nil)\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl noblank,!syl.text_stripped!\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}a\n",
        base_header()
    );
    let (_, s_rep) = run_ass(&sandbox_ass);
    assert_eq!(s_rep.processed_karaoke_lines, 1);

    let coroutine_dos_ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,coroutine.wrap(function() while true do end end)()\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}a\n",
        base_header()
    );
    let mut co_script = parse_ass(&coroutine_dos_ass).value;
    let engine_short = KaraTemplater::new(EngineConfig {
        max_instructions: 50_000,
        ..EngineConfig::default()
    });
    let err_co = engine_short
        .apply(&mut co_script, &MonoExtents)
        .expect_err("coroutine.wrap must error cleanly");
    assert!(matches!(err_co, KaraError::LuaError { .. }), "{err_co:?}");

    let pcall_dos_ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,while true do pcall(function() while true do end end) end\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}a\n",
        base_header()
    );
    let mut pcall_script = parse_ass(&pcall_dos_ass).value;
    let err_pcall = engine_short
        .apply(&mut pcall_script, &MonoExtents)
        .expect_err("pcall infinite loop must abort cleanly");
    assert!(
        matches!(err_pcall, KaraError::LuaError { .. }),
        "{err_pcall:?}"
    );

    // 2) P0 #15: Yutils oversized text_to_shape & high-subdivision cubic flatten/split/to_outline return clean Err.
    let big_text_ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl noblank,!Yutils.shape.text(string.rep(\"a\", 65 * 1024), \"MissingFont\")!\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}a\n",
        base_header()
    );
    let mut bt_script = parse_ass(&big_text_ass).value;
    let err_bt = KaraTemplater::new(EngineConfig::default())
        .apply(&mut bt_script, &MonoExtents)
        .expect_err("oversized text_to_shape must return LuaError");
    assert!(matches!(err_bt, KaraError::LuaError { .. }), "{err_bt:?}");

    let font_big_text_ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,local f = Yutils.decode.create_font(\"MissingFont\", false, false, false, false, 40); f.text_to_shape(string.rep(\"b\", 65 * 1024))\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}a\n",
        base_header()
    );
    let mut fbt_script = parse_ass(&font_big_text_ass).value;
    let err_font_shape = KaraTemplater::new(EngineConfig::default())
        .apply(&mut fbt_script, &MonoExtents)
        .expect_err("font.text_to_shape oversized input must return LuaError");
    assert!(
        matches!(err_font_shape, KaraError::LuaError { .. }),
        "{err_font_shape:?}"
    );

    for shape_fn in ["flatten", "split", "to_outline"] {
        let arg = if shape_fn == "split" {
            ", 1"
        } else if shape_fn == "to_outline" {
            ", 2"
        } else {
            ""
        };
        let cubic_ass = format!(
            "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,local s = \"m 0 0 \" .. string.rep(\"b 0 1e7 1e7 1e7 1e7 0 l 0 0 \", 2000); Yutils.shape.{shape_fn}(s{arg})\n\
             Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}a\n",
            base_header()
        );
        let mut cubic_script = parse_ass(&cubic_ass).value;
        let err_c = KaraTemplater::new(EngineConfig::default())
            .apply(&mut cubic_script, &MonoExtents)
            .expect_err("high-subdivision cubic must hit vertex limit cleanly");
        assert!(
            matches!(err_c, KaraError::LuaError { .. }),
            "{shape_fn}: {err_c:?}"
        );
    }

    // 3) #37: utils.frames(0/0, 10, 1) and utils.frames(0, 1/0, 1) terminate immediately.
    let frames_ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,local c = 0; for _ in utils.frames(0/0, 10, 1) do c = c + 1 end; for _ in utils.frames(0, 1/0, 1) do c = c + 1 end; assert(c == 0)\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl noblank,!syl.text_stripped!\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}a\n",
        base_header()
    );
    let (_, f_rep) = run_ass(&frames_ass);
    assert_eq!(f_rep.processed_karaoke_lines, 1);

    // 4) #38: getfenv().retime and getfenv().j match between FAST and Lua fallback paths.
    let getfenv_ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,local orig_rt = retime; getfenv().retime = function(m, s, e) orig_rt(m, (s or 0) + 100, (e or 0) + 100); return \"\" end\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl noblank loop 2,!retime(\"syl\",0,0)!!(getfenv().j == 1 and (function() getfenv().j = 2; return \"\" end)() or \"\")!!$start!-!$j!\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}a\n",
        base_header()
    );
    let (gf_script, gf_rep) = run_ass_both(&getfenv_ass);
    assert_eq!(gf_rep.generated_fx_lines, 2);
    let gf_fx = fx_lines(&gf_script);
    assert_eq!(gf_fx[0].start().as_cs(), 110);
    assert_eq!(gf_fx[0].text(), "1100-2a");
}

struct CountingExtents(std::cell::Cell<usize>);
impl TextExtents for CountingExtents {
    fn extents(&self, style: &ass_core::AssStyle, text: &str) -> karaskel::TextMetric {
        self.0.set(self.0.get() + 1);
        #[allow(clippy::cast_precision_loss)]
        let width = (text.chars().count() as f64) * style.fontsize() * 0.5;
        karaskel::TextMetric {
            width,
            height: style.fontsize(),
            descent: style.fontsize() * 0.2,
            ext_lead: 0.0,
        }
    }
}

#[test]
fn w14_p1_36_39_40_41_interleaved_char_furi_alignment_lazy_font_loader_and_extents_cache() {
    use std::cell::Cell;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // 1) #36: `code char` + `template char` interleaves per character (`g_c = char.i`) and `code furi` + `template furi` interleaves per furigana.
    let interleave_ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code char,g_c = char.i\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template char noblank,!g_c!:\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code furi,g_f = furi.i\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template furi noblank,!g_f!>\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}abc|xy\n",
        base_header()
    );
    let (il_script, il_rep) = run_ass_both(&interleave_ass);
    assert_eq!(il_rep.generated_fx_lines, 4);
    let il_fx = fx_lines(&il_script);
    assert_eq!(il_fx[0].text(), "1:a");
    assert_eq!(il_fx[1].text(), "2:b");
    assert_eq!(il_fx[2].text(), "3:c");
    assert_eq!(il_fx[3].text(), "1>xy");

    // 2) #39: `populate_furi_table` sets `syl.x`/`syl.y` and `furi.x`/`furi.y` matching `$x`/`$y` under `\an2` and `\an7`.
    let furi_align_ass = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n\
         [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Bot,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\
         Style: Top,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,7,10,10,10,1\n\n\
         [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
         Comment: 0,0:00:00.00,0:00:00.00,Bot,,0,0,0,template furi noblank,$x,$y|!math.floor(syl.x+0.5)!,!math.floor(syl.y+0.5)!|!math.floor(furi.x+0.5)!,!math.floor(furi.y+0.5)!:\n\
         Comment: 0,0:00:00.00,0:00:00.00,Top,,0,0,0,template furi noblank,$x,$y|!math.floor(syl.x+0.5)!,!math.floor(syl.y+0.5)!|!math.floor(furi.x+0.5)!,!math.floor(furi.y+0.5)!:\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Bot,,0,0,0,karaoke,{\\k50}漢|か\n\
         Dialogue: 0,0:00:02.00,0:00:03.00,Top,,0,0,0,karaoke,{\\k50}漢|か\n";
    let (fa_script, fa_rep) = run_ass_both(furi_align_ass);
    assert_eq!(fa_rep.generated_fx_lines, 2);
    let fa_fx = fx_lines(&fa_script);
    for fx in &fa_fx {
        let body = fx.text().split(':').next().expect("coords");
        let parts: Vec<&str> = body.split('|').collect();
        assert_eq!(parts[0], parts[1], "dollar vs syl mismatch: {body}");
        assert_eq!(parts[0], parts[2], "dollar vs furi mismatch: {body}");
    }

    // 3) #40: lint_script skipped unless abort_on_lint_errors, lazy font_loader only fires when Yutils requests a font, and char TextExtents is cached per style.
    let cache_ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template char noblank,{{\\pos($x,$y)}}\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template char noblank,{{\\pos($center,$middle)}}\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}aaaaaaaaaa\n",
        base_header()
    );
    let loader_calls = std::sync::Arc::new(AtomicUsize::new(0));
    let loader_calls_c = std::sync::Arc::clone(&loader_calls);
    let engine = KaraTemplater::new(EngineConfig {
        font_loader: Some(std::sync::Arc::new(move |_fam, _weight, _italic| {
            loader_calls_c.fetch_add(1, Ordering::Relaxed);
            None
        })),
        ..EngineConfig::default()
    });
    let mut cache_script = parse_ass(&cache_ass).value;
    let counter = CountingExtents(Cell::new(0));
    let cache_rep = engine.apply(&mut cache_script, &counter).expect("apply");
    assert_eq!(cache_rep.lint_diagnostics.len(), 0);
    assert_eq!(loader_calls.load(Ordering::Relaxed), 0);
    // Without cache, 20 `template char` calls for 'a' would happen inside template loop; with cache, only karaskel line/syl calls + at most 1 char 'a' call!
    let calls_with_cache = counter.0.get();
    assert!(
        calls_with_cache < 10,
        "expected cached char extents < 10 calls, got {calls_with_cache}"
    );

    // 4) #41: unknown font triggers fallback cleanly without scanning C:\\Windows\\Fonts AND lazy loader fires on Yutils demand.
    let yutils_miss_ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,local f = Yutils.decode.create_font(\"__W14UnknownMissingFont999__\", false, false, false, false, 40); local w, h = f.text_extents(\"hi\"); assert(w > 0 and h > 0)\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl noblank,!syl.text_stripped!\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}a\n",
        base_header()
    );
    let mut miss_script = parse_ass(&yutils_miss_ass).value;
    let rep_miss = engine
        .apply(&mut miss_script, &MonoExtents)
        .expect("yutils miss");
    assert_eq!(rep_miss.processed_karaoke_lines, 1);
    assert_eq!(loader_calls.load(Ordering::Relaxed), 1);
}

#[test]
fn kara_sandbox_module_cannot_reach_real_os() {
    let ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,module(\"os\"); assert(type(execute) ~= \"function\")\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl noblank,!syl.text!\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}a\n",
        base_header()
    );
    let mut script = parse_ass(&ass).value;
    let engine = KaraTemplater::new(EngineConfig::default());
    let res = engine.apply(&mut script, &MonoExtents);
    assert!(
        matches!(res, Err(KaraError::LuaError { .. })),
        "module(\"os\") must fail in sandbox, got {res:?}"
    );

    // Even when guarded with pcall, `execute` and `os.execute` must remain unavailable.
    let pcall_ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,if type(module) == \"function\" then pcall(module, \"os\") end; assert(type(execute) ~= \"function\"); assert(os == nil or type(os.execute) ~= \"function\")\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl noblank,!syl.text!\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}a\n",
        base_header()
    );
    let mut pcall_script = parse_ass(&pcall_ass).value;
    engine
        .apply(&mut pcall_script, &MonoExtents)
        .expect("safe os check after pcall must succeed");
}

#[test]
fn kara_sandbox_module_cannot_reach_io() {
    let ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,module(\"io\")\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl noblank,!syl.text!\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}a\n",
        base_header()
    );
    let mut script = parse_ass(&ass).value;
    let engine = KaraTemplater::new(EngineConfig::default());
    let res = engine.apply(&mut script, &MonoExtents);
    assert!(
        matches!(res, Err(KaraError::LuaError { .. })),
        "module(\"io\") must fail in sandbox, got {res:?}"
    );
}

#[test]
fn kara_sandbox_registry_loaded_is_scrubbed() {
    let (lua, _sb) = create_sandbox(&EngineConfig::default()).expect("create_sandbox");
    let globals = lua.globals();
    assert!(matches!(
        globals.raw_get::<Value>("module").expect("module raw_get"),
        Value::Nil
    ));
    assert!(matches!(
        globals
            .raw_get::<Value>("package")
            .expect("package raw_get"),
        Value::Nil
    ));
    if let Ok(loaded) = lua.named_registry_value::<mlua::Table>("_LOADED") {
        for key in ["io", "os", "coroutine", "package", "debug", "jit", "ffi"] {
            let val = loaded.raw_get::<Value>(key).expect("loaded raw_get");
            assert!(
                matches!(val, Value::Nil),
                "expected registry._LOADED[{key:?}] to be nil, got {val:?}"
            );
        }
    }
    assert!(matches!(
        globals.raw_get::<Value>("coroutine").expect("coroutine"),
        Value::Nil
    ));
    assert!(matches!(
        globals.raw_get::<Value>("debug").expect("debug"),
        Value::Nil
    ));
}

#[test]
fn kara_pattern_backtracking_hits_budget() {
    let ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,local s = (\"a\"):rep(30000); local r = s:find((\"a*\"):rep(30) .. \"b\")\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl noblank,!syl.text!\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}a\n",
        base_header()
    );
    let mut script = parse_ass(&ass).value;
    let engine = KaraTemplater::new(EngineConfig {
        timeout: Duration::from_secs(1),
        ..EngineConfig::default()
    });
    let started = std::time::Instant::now();
    let res = engine.apply(&mut script, &MonoExtents);
    let elapsed = started.elapsed();
    assert!(
        res.is_err(),
        "catastrophic backtracking must abort with Err(KaraError), got {res:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "backtracking abort took too long: {elapsed:?}"
    );
}

#[test]
fn kara_pattern_methods_work_and_survive_lazy_string_ext() {
    let ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,local a,b = (\"hello 123 world\"):find(\"(%d+)\"); local t = (\"  hi  \"):trim(); local g = (\"a1b2\"):gsub(\"(%d)\", \"[%1]\"); local out = \"\"; for w in (\"one two\"):gmatch(\"%a+\") do out = out .. w end; g_res = a .. \":\" .. t .. \":\" .. g .. \":\" .. out .. \":\" .. ((\"xy\"):match(\"y\") or \"\")\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl noblank,!g_res!\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}a\n",
        base_header()
    );
    let (script, report) = run_ass_both(&ass);
    assert_eq!(report.generated_fx_lines, 1);
    assert_eq!(fx_lines(&script)[0].text(), "7:hi:a[1]b[2]:onetwo:ya");
}

#[test]
fn extract_color_alpha_override_returns_zero_rgb() {
    let ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,\
         local r, g, b, a = utils.extract_color(\"&H80&\"); \
         assert(r == 0 and g == 0 and b == 0 and a == 128); \
         g_res = utils.ass_color(r, g, b)\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl noblank notext,!g_res!\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}a\n",
        base_header()
    );
    let (script, report) = run_ass_both(&ass);
    assert_eq!(report.generated_fx_lines, 1);
    assert_eq!(fx_lines(&script)[0].text(), "&H000000&");
}

#[test]
fn sandbox_blocks_string_dump_locked_metatable_and_dos_guards() {
    let (lua, _sb) = create_sandbox(&EngineConfig::default()).expect("create_sandbox");

    let dump_val: mlua::Value = lua.load("return string.dump").eval().expect("eval");
    assert!(matches!(dump_val, mlua::Value::Nil));
    let str_mt_val: bool = lua
        .load("return getmetatable(\"\") == false")
        .eval()
        .expect("eval mt");
    assert!(str_mt_val);
    let str_dump_err = lua
        .load("return (\"\").dump(function() return 1 end)")
        .exec();
    assert!(str_dump_err.is_err());

    let started = std::time::Instant::now();
    let empty_rep: String = lua
        .load("return string.rep(\"\", 2e9)")
        .eval()
        .expect("empty string.rep");
    assert_eq!(empty_rep, "");
    assert!(started.elapsed() < Duration::from_secs(1));

    let rep_err = lua.load("return string.rep(\"a\", 2e9)").exec();
    assert!(rep_err.is_err());

    let concat_err = lua.load("return table.concat({}, \",\", 1, 2e9)").exec();
    assert!(concat_err.is_err());

    let ins_err = lua.load("return table.insert({}, 2e9, \"x\")").exec();
    assert!(ins_err.is_err());
}

#[test]
#[allow(clippy::items_after_statements)]
fn pcall_cannot_swallow_aegisub_cancel_and_external_cancel_is_atomic() {
    let cancel_ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,pcall(aegisub.cancel); g_ran = 1\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl noblank,!g_ran!\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}a\n",
        base_header()
    );
    let mut script = parse_ass(&cancel_ass).value;
    let before = script.clone();
    let res = KaraTemplater::new(EngineConfig::default()).apply(&mut script, &MonoExtents);
    assert!(matches!(res, Err(KaraError::Cancelled)), "{res:?}");
    assert_eq!(script, before);

    // Flip external cancel token mid-execution during `aegisub.text_extents`.
    struct CancelingExtents(std::sync::Arc<std::sync::atomic::AtomicBool>);
    impl TextExtents for CancelingExtents {
        fn extents(&self, style: &ass_core::AssStyle, text: &str) -> karaskel::TextMetric {
            let m = MonoExtents.extents(style, text);
            if text == "trigger_cancel" {
                self.0.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            m
        }
    }
    let ext_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ext_ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,aegisub.text_extents(\"Default\", \"trigger_cancel\")\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl noblank,!syl.text!\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}a\n",
        base_header()
    );
    let mut ext_script = parse_ass(&ext_ass).value;
    let ext_before = ext_script.clone();
    let cancel_res = KaraTemplater::new(EngineConfig::default()).apply_with_cancel(
        &mut ext_script,
        &CancelingExtents(std::sync::Arc::clone(&ext_flag)),
        Some(std::sync::Arc::clone(&ext_flag)),
    );
    assert!(
        matches!(cancel_res, Err(KaraError::Cancelled)),
        "{cancel_res:?}"
    );
    assert_eq!(ext_script, ext_before);
}

#[test]
fn inline_an_alignment_never_synthesizes_furigana_style() {
    let ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl noblank,!math.floor(syl.x+0.5)!,!math.floor(syl.y+0.5)!:$x,$y:\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template furi noblank notext,$text\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\an7}}{{\\k50}}漢|か\n",
        base_header()
    );
    let orig_styles: Vec<String> = parse_ass(&ass)
        .value
        .styles()
        .map(|s| s.name().to_owned())
        .collect();
    let (script, report) = run_ass_both(&ass);
    assert_eq!(report.generated_fx_lines, 2);
    let fx = fx_lines(&script);
    assert_eq!(fx[0].text(), "10,10:10,10:漢");
    assert_eq!(fx[1].style(), "Default");
    assert_eq!(fx[1].text(), "か");
    let after_styles: Vec<String> = script.styles().map(|s| s.name().to_owned()).collect();
    assert_eq!(after_styles, orig_styles);
    assert!(
        script
            .styles()
            .all(|s| !s.name().eq_ignore_ascii_case("Default-furigana"))
    );
}

#[test]
fn opus_47_vfr_video_context_derives_nominal_fps_and_extrapolates_both_ways() {
    // 59.94 fps VFR timestamps (~16.683 ms/frame): must derive ~59.94 fps (not 23.976 fps).
    let frame_times: Vec<i64> = (0..120).map(|i| (i * 1001 + 30) / 60).collect();
    let (num, den) = super::nominal_fps_from_frame_times(&frame_times);
    let fps = f64::from(num) / f64::from(den);
    assert!((fps - 59.94).abs() < 0.5, "unexpected fps={fps}");

    let ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,\
         local m200 = aegisub.ms_from_frame(200); \
         local f200 = aegisub.frame_from_ms(m200); \
         assert(m200 > 3000 and m200 < 3600 and f200 == 200, tostring(m200)..'/'..tostring(f200)); \
         g_m200 = m200\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template line notext,!g_m200!\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}a\n",
        base_header()
    );
    let cfg = EngineConfig {
        video: Some(VideoContext {
            width: 1920,
            height: 1080,
            aspect_ratio: 0.0,
            aspect_ratio_type: 2,
            fps_num: 0,
            fps_den: 0,
            frame_times_ms: frame_times,
            keyframes: vec![0],
        }),
        ..EngineConfig::default()
    };
    let mut script = parse_ass(&ass).value;
    let rep = KaraTemplater::new(cfg)
        .apply(&mut script, &MonoExtents)
        .expect("vfr apply");
    assert_eq!(rep.generated_fx_lines, 1);
    let ms_val: i64 = fx_lines(&script)[0].text().parse().expect("ms int");
    assert!(
        (ms_val - 3337).abs() < 30,
        "expected ~3337ms at 59.94fps, got {ms_val}"
    );
}

#[test]
fn template_char_preserves_syl_and_template_once_runs_once() {
    let ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,template once,Watermark\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template line char noblank,!char.text_stripped!-\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template line,!tostring(syl.text_stripped or \"nil\")!,!tostring(basesyl.text_stripped or \"nil\")!|\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl noblank,!syl.text_stripped!:\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}ab\n\
         Dialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,karaoke,{{\\k50}}cd\n",
        base_header()
    );
    let (script, report) = run_ass_both(&ass);
    let fx = fx_lines(&script);
    let watermarks: Vec<_> = fx.iter().filter(|e| e.text() == "Watermark").collect();
    assert_eq!(watermarks.len(), 1, "{fx:?}");
    assert_eq!(watermarks[0].start().as_cs(), 0);
    assert_eq!(watermarks[0].end().as_cs(), 500);
    // `template line char` must not clobber `syl`/`basesyl` before subsequent `template line`.
    let line_checks: Vec<_> = fx
        .iter()
        .filter(|e| e.text().contains("|ab") || e.text().contains("|cd"))
        .map(|e| e.text())
        .collect();
    assert_eq!(line_checks, vec!["nil,nil|ab", "ab,ab|cd"]);
    assert_eq!(report.generated_fx_lines, 9);

    // `template char` on multi-char syllable binds `syl.*` to the char while keeping `basesyl.*`
    // bound to the parent syllable (matching `w14_basesyl` & `w5_fast_path_equivalence`).
    let syl_char_ass = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template char noblank,!syl.text_stripped!:!basesyl.text_stripped!:!char.text_stripped!-\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k50}}ab\n",
        base_header()
    );
    let (sc_script, sc_rep) = run_ass_both(&syl_char_ass);
    assert_eq!(sc_rep.generated_fx_lines, 2);
    let sc_fx = fx_lines(&sc_script);
    assert_eq!(sc_fx[0].text(), "a:ab:a-a");
    assert_eq!(sc_fx[1].text(), "b:ab:b-b");
}

#[test]
fn h14a_keeptags_pre_k_tag_balanced_braces_and_kt() {
    // 1) Aegisub 3.5.1 karaskel/kara-templater: tags placed before `\k` in `{\b1\k20}` belong to
    //    the preceding syllable (`a{\b1}`) when a syllable is already open, with balanced braces.
    let ass1 = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl keeptags noblank,\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k30}}a{{\\b1\\k20}}b\n",
        base_header()
    );
    let (s1, r1) = run_ass_both(&ass1);
    assert_eq!(r1.generated_fx_lines, 2);
    let fx1 = fx_lines(&s1);
    assert_eq!(fx1[0].text(), r"a{\b1}");
    assert_eq!(fx1[1].text(), "b");

    // 2) `\k` first, `\k` middle, `\k` last in one block, targeting syl 1, middle, and last.
    let ass2 = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl keeptags,\n\
         Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,karaoke,{{\\b1\\k20\\i1\\k30\\u1\\k40\\s1}}x{{\\k20}}y\n",
        base_header()
    );
    let (s2, r2) = run_ass_both(&ass2);
    let fx2 = fx_lines(&s2);
    assert_eq!(r2.generated_fx_lines, 5);
    assert_eq!(fx2[0].text(), "");
    assert_eq!(fx2[1].text(), r"{\b1}{\i1}");
    assert_eq!(fx2[2].text(), r"{\u1}");
    assert_eq!(fx2[3].text(), r"{\s1}x");
    assert_eq!(fx2[4].text(), "y");

    // 3) `\kt` recognized as a karaoke tag in keeptags mode.
    let ass3 = format!(
        "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl keeptags noblank,\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{{\\k30}}a{{\\b1\\kt100\\k20}}b\n",
        base_header()
    );
    let (s3, r3) = run_ass_both(&ass3);
    assert_eq!(r3.generated_fx_lines, 2);
    let fx3 = fx_lines(&s3);
    assert_eq!(fx3[0].text(), r"a{\b1}");
    assert_eq!(fx3[1].text(), "b");
}

#[test]
fn h16_kara_templater_bold_weight_threshold_and_text_extents() {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};

    struct BoldRecordingExtents(Rc<RefCell<Vec<i32>>>);
    impl TextExtents for BoldRecordingExtents {
        fn extents(&self, style: &AssStyle, text: &str) -> TextMetric {
            self.0.borrow_mut().push(style.bold());
            MonoExtents.extents(style, text)
        }
    }

    let ass = "\
[Script Info]
ScriptType: v4.00+
PlayResX: 1280
PlayResY: 720

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Light300,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,300,-1,-1,-1,100,100,0,0,1,2,0,2,10,10,10,1
Style: Bold700,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,700,0,0,0,100,100,0,0,1,2,0,2,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Comment: 0,0:00:00.00,0:00:00.00,Light300,,0,0,0,code once,assert(type(styles[\"Light300\"].bold) == \"boolean\" and styles[\"Light300\"].bold == false, \"300 must be false\"); assert(styles[\"Bold700\"].bold == true, \"700 must be true\"); assert(styles[\"Light300\"].italic and styles[\"Light300\"].underline and styles[\"Light300\"].strikeout); Yutils.decode.create_font(styles[\"Light300\"]).text_extents(\"Hi\"); Yutils.decode.create_font(\"TestFontA\", 300).text_extents(\"Hi\"); Yutils.decode.create_font(\"TestFontSemi\", 600).text_extents(\"Hi\"); Yutils.decode.create_font(\"TestFontB\", 700).text_extents(\"Hi\")
Comment: 0,0:00:00.00,0:00:00.00,Light300,,0,0,0,template line,!aegisub.text_extents(line.styleref, \"Hi\")!
Dialogue: 0,0:00:01.00,0:00:02.00,Light300,,0,0,0,karaoke,{\\k50}ab
";

    let mut script = parse_ass(ass).value;
    let seen_bold = Rc::new(RefCell::new(Vec::new()));
    let extents = BoldRecordingExtents(Rc::clone(&seen_bold));
    let seen_yutils_weights = Arc::new(Mutex::new(Vec::new()));
    let seen_yutils_weights_cb = Arc::clone(&seen_yutils_weights);

    let engine = KaraTemplater::new(EngineConfig {
        font_loader: Some(Arc::new(move |_fam, weight, _italic| {
            seen_yutils_weights_cb.lock().expect("lock").push(weight);
            None
        })),
        ..EngineConfig::default()
    });
    let report = engine.apply(&mut script, &extents).expect("apply");

    assert_eq!(report.generated_fx_lines, 1);
    assert!(
        seen_bold.borrow().iter().all(|&b| b == 300),
        "all text_extents calls must receive bold=300, got {:?}",
        *seen_bold.borrow()
    );
    assert_eq!(
        seen_yutils_weights.lock().expect("lock").as_slice(),
        &[300, 300, 600, 700]
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn h14a_kt_matches_karaskel_and_preserves_all_tags_property() {
    let fixed_cases = [
        r"{\k30}a{\kt100\b1\k20}b",
        r"{\k30}a{\kt100}{\b1}{\k20}b",
        r"{\k30}a{\kt100}b{\k20}c",
    ];

    let strip_braces_and_furi = |s: &str| -> String {
        let mut out = String::new();
        let mut i = 0usize;
        let bytes = s.as_bytes();
        while i < bytes.len() {
            if bytes[i] == b'{'
                && let Some(rel) = bytes[i + 1..].iter().position(|&c| c == b'}')
            {
                i += rel + 2;
                continue;
            }
            let ch = s[i..].chars().next().expect("char");
            out.push(ch);
            i += ch.len_utf8();
        }
        out
    };

    let check_balanced_braces = |s: &str| {
        let mut depth = 0i32;
        for ch in s.chars() {
            match ch {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    assert!(depth >= 0, "unmatched '}}' in {s:?}");
                }
                _ => {}
            }
        }
        assert_eq!(depth, 0, "unclosed '{{' in {s:?}");
    };

    let verify_line = |raw_line: &str| {
        let mut script = ScriptFile::new_default();
        script
            .ensure_events_section_mut()
            .push_event(AssEvent::dialogue(
                AssTime::ZERO,
                AssTime::from_cs(200),
                raw_line,
            ));
        let ks = karaskel::preprocess_script(&script, &MonoExtents, true);
        let line = &ks.lines[0];
        let syls = ks.line_syllables(line);
        let mut all_out = Vec::with_capacity(syls.len());
        for syl in syls {
            let mut out = String::new();
            let stripped = ks.syllable_text(syl);
            append_syl_with_tags(raw_line, syl.i, stripped, &mut out);
            check_balanced_braces(&out);
            assert!(
                !out.contains(r"\kt"),
                "\\kt leaked into {out:?} from {raw_line:?}"
            );
            assert_eq!(
                strip_braces_and_furi(&out),
                stripped,
                "stripped text mismatch for syl {} on {raw_line:?}: out={out:?}",
                syl.i
            );
            all_out.push(out);
        }
        // Check non-karaoke override tags (\b1, \i1) appear the exact same total number of times
        let count_tag = |src: &str, needle: &str| src.matches(needle).count();
        if syls.iter().any(|s| s.i > 0) {
            let joined = all_out.join("");
            assert_eq!(
                count_tag(&joined, r"\b1"),
                count_tag(raw_line, r"\b1"),
                "\\b1 count mismatch for {raw_line:?}: {all_out:?}"
            );
            assert_eq!(
                count_tag(&joined, r"\i1"),
                count_tag(raw_line, r"\i1"),
                "\\i1 count mismatch for {raw_line:?}: {all_out:?}"
            );
        }
    };

    for case in fixed_cases {
        verify_line(case);
    }

    // Seeded property test (LCG) across random orders of \k, \kf, \K, \ko, \kt, \b1, \i1, text, #, |furigana
    let mut seed: u64 = 0x5EED_14A0_CAFE_BABEu64;
    let mut next_u32 = || -> u32 {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        (seed >> 32) as u32
    };
    let k_tags = [r"\k20", r"\kf30", r"\K25", r"\ko15", r"\kt120"];
    let style_tags = [r"\b1", r"\i1"];
    let texts = ["a", "bc", "d|fu", "#", "e|ri", ""];

    for _case in 0..200 {
        let mut line = String::new();
        let n_tokens = 2 + (next_u32() % 8) as usize;
        for _ in 0..n_tokens {
            match next_u32() % 4 {
                0 => {
                    // Override block with 1..=3 tags
                    line.push('{');
                    let n_inner = 1 + (next_u32() % 3) as usize;
                    for _ in 0..n_inner {
                        if next_u32().is_multiple_of(2) {
                            let kt = k_tags[(next_u32() as usize) % k_tags.len()];
                            line.push_str(kt);
                        } else {
                            let st = style_tags[(next_u32() as usize) % style_tags.len()];
                            line.push_str(st);
                        }
                    }
                    line.push('}');
                }
                1 | 2 => {
                    let t = texts[(next_u32() as usize) % texts.len()];
                    line.push_str(t);
                }
                _ => {
                    let kt = k_tags[(next_u32() as usize) % k_tags.len()];
                    line.push('{');
                    line.push_str(kt);
                    line.push('}');
                }
            }
        }
        verify_line(&line);
    }
}

#[test]
fn auto08_bracket_reads_trigger_lazy_kara_styleref_and_furi_in_fast_mode() {
    let cases = [
        (
            "template line noblank notext,!line[\"kara\"][1].text!",
            r"{\k40}ka{\k30}ra",
            vec!["ka"],
        ),
        (
            "template line noblank notext,!line['kara'].n!",
            r"{\k40}ka{\k30}ra",
            vec!["2"],
        ),
        (
            "template line noblank notext,!line[ [[kara]] ][1].text!",
            r"{\k40}ka",
            vec!["ka"],
        ),
        (
            "template syl noblank notext,!line[\"styleref\"].fontsize!",
            r"{\k40}ka",
            vec!["40"],
        ),
        (
            "template syl noblank notext,!line['styleref'].name!",
            r"{\k40}ka",
            vec!["Default"],
        ),
        (
            "template line noblank notext,!line[\"furi\"][1].text!",
            r"{\k40}漢|り",
            vec!["り"],
        ),
        (
            "template line noblank notext,!line['furi'].n!",
            r"{\k40}漢|り",
            vec!["1"],
        ),
        (
            "template line noblank notext,!orgline[\"kara\"][1].text!",
            r"{\k40}ka",
            vec!["ka"],
        ),
        (
            "template line noblank notext,!(function() local k = \"k\"..\"ara\"; return line[k][1].text end)()!",
            r"{\k40}ka",
            vec!["ka"],
        ),
    ];

    for (tpl_eff, kara_line, expected) in cases {
        let ass = format!(
            "{}Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,{tpl_eff}\n\
             Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{kara_line}\n",
            base_header()
        );
        let (script, _) = run_ass_both(&ass);
        let texts: Vec<&str> = fx_lines(&script).into_iter().map(AssEvent::text).collect();
        assert_eq!(texts, expected, "bracket read mismatch for {tpl_eff}");
    }

    let plain_text = analyze_lua_sources(["return line[\"text\"]"].into_iter());
    assert!(!plain_text.usage.need_line_kara);
    assert!(!plain_text.usage.need_styleref);
    assert!(!plain_text.usage.need_line_furi);
}

#[test]
fn auto08_duplicate_style_resolution_picks_last_across_templater() {
    let header = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n\
         [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Default,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\
         Style: Dup,Arial,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,11,12,13,1\n\
         Style: Dup,Arial,60,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,21,22,23,1\n\
         Style: Dup-furigana,Arial,10,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,1,1,2,10,10,10,1\n\
         Style: dup-furigana,Arial,30,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,1,1,2,10,10,10,1\n\n\
         [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n";

    let ass = format!(
        "{header}\
         Comment: 0,0:00:00.00,0:00:00.00,Dup,,0,0,0,template syl noblank,!line.styleref.fontsize!-!styles[\"Dup\"].fontsize!-!line.eff_margin_l!-!line.height!-!$swidth!-!aegisub.text_extents(\"Dup\", \"a\")!|\n\
         Comment: 0,0:00:00.00,0:00:00.00,Dup,,0,0,0,template furi noblank,!syl.height!:\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Dup,,0,0,0,karaoke,{{\\k50}}a|f\n"
    );

    let engine = KaraTemplater::new(EngineConfig::default());
    let mut fast_script = parse_ass(&ass).value;
    let mut plain_script = fast_script.clone();
    engine
        .apply_impl::<true>(&mut fast_script, &CountingExtents(std::cell::Cell::new(0)))
        .expect("fast apply");
    engine
        .apply_impl::<false>(&mut plain_script, &CountingExtents(std::cell::Cell::new(0)))
        .expect("plain apply");

    let fast_fx: Vec<&str> = fx_lines(&fast_script)
        .into_iter()
        .map(AssEvent::text)
        .collect();
    let plain_fx: Vec<&str> = fx_lines(&plain_script)
        .into_iter()
        .map(AssEvent::text)
        .collect();
    assert_eq!(fast_fx, plain_fx);
    assert_eq!(fast_fx, vec!["60-60-21-60-30-30|a", "30:f"]);
}
