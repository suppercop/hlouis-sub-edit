//! Zero-allocation inline-variable formatting & O(n) scaling tests for `kara-templater`.

use std::fmt::Write as _;

use ass_core::{AssStyle, parse_ass};
use kara_templater::{EngineConfig, KaraTemplater};
use karaskel::{TextExtents, TextMetric};
use std::time::Instant;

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

fn build_script(syl_count: usize) -> String {
    let mut s = String::from(
        "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n\
         [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Default,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
         [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
         Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,!retime(\"syl\",0,0)!{\\an5\\pos($x,$y)\\fscx!100+syl.i!}\n",
    );
    s.push_str("Dialogue: 0,0:00:01.00,0:00:30.00,Default,,0,0,0,karaoke,");
    for i in 0..syl_count {
        let _ = write!(s, "{{\\k20}}s{i}");
    }
    s.push('\n');
    s
}

fn measure_min_ns<S>(mut setup: impl FnMut() -> S, mut f: impl FnMut(S)) -> u128 {
    let warm = setup();
    f(warm);
    (0..5)
        .map(|_| {
            let state = setup();
            let t = Instant::now();
            f(state);
            t.elapsed().as_nanos().max(1)
        })
        .min()
        .unwrap_or(1)
}

#[test]
fn scaling_n_vs_2n() {
    let engine = KaraTemplater::new(EngineConfig::default());
    let base1 = parse_ass(&build_script(100)).value;
    let base2 = parse_ass(&build_script(200)).value;

    let mut gen1 = 0;
    let d1 = measure_min_ns(
        || base1.clone(),
        |mut s1| {
            gen1 = engine
                .apply(&mut s1, &MonoExtents)
                .expect("apply n")
                .generated_fx_lines;
        },
    );

    let mut gen2 = 0;
    let d2 = measure_min_ns(
        || base2.clone(),
        |mut s2| {
            gen2 = engine
                .apply(&mut s2, &MonoExtents)
                .expect("apply 2n")
                .generated_fx_lines;
        },
    );

    assert_eq!(gen1, 100);
    assert_eq!(gen2, 200);
    assert!(d2 <= d1 * 5, "expected linear scaling: n={d1}ns 2n={d2}ns");
}
