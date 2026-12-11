use ass_core::{AssStyle, parse_ass};
use karaskel::{TextExtents, TextMetric, preprocess_script};

struct MonoExtents;
impl TextExtents for MonoExtents {
    fn extents(&self, style: &AssStyle, text: &str) -> TextMetric {
        #[allow(clippy::cast_precision_loss)]
        let w = (text.chars().count() as f64) * (style.fontsize() * 0.25);
        TextMetric {
            width: w,
            height: style.fontsize() * 0.5,
            descent: 4.0,
            ext_lead: 0.0,
        }
    }
}

#[test]
fn h14b_hash_with_inline_fx_keeps_line_text_stripped_width_and_positions_accurate() {
    // Fontsize 40 => each char width = 40 * 0.25 = 10.0.
    // PlayResX 1920, MarginL 20, MarginR 20, Alignment 2 (bottom-center => line.x = 960, line.left = 960 - width / 2).
    let raw = "\
[Script Info]
ScriptType: v4.00+
PlayResX: 1920
PlayResY: 1080

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,20,20,30,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,{\\k50}a{\\k20\\-glow}#{\\k30}b
";
    let script = parse_ass(raw).value;
    let out = preprocess_script(&script, &MonoExtents, true);
    assert_eq!(out.lines.len(), 1);
    let line = &out.lines[0];
    assert_eq!(out.line_text(line), "ab");
    assert!(
        (line.width - 20.0).abs() < 1e-6,
        "expected line.width == 20.0, got {}",
        line.width
    );
    assert!(
        (line.left - 950.0).abs() < 1e-6,
        "expected line.left == 950.0, got {}",
        line.left
    );

    let syls = out.line_syllables(line);
    // syl[0] is pre-karaoke empty syllable (""), syl[1] is "a", syl[2] is "b".
    assert_eq!(syls.len(), 3);
    assert_eq!(out.syllable_text(&syls[0]), "");
    assert_eq!(out.syllable_text(&syls[1]), "a");
    assert_eq!(out.syllable_text(&syls[2]), "b");
    assert_eq!(out.syllable_fx(&syls[1]), "");
    assert_eq!(out.syllable_fx(&syls[2]), "glow");

    // Syllable coordinates are relative to `line.left`: syl0 = [0,0,0], a = [0, 5, 10], b = [10, 15, 20].
    assert!(
        (syls[0].left - 0.0).abs() < 1e-6,
        "syl0.left={}",
        syls[0].left
    );
    assert!(
        (syls[0].center - 0.0).abs() < 1e-6,
        "syl0.center={}",
        syls[0].center
    );
    assert!(
        (syls[0].right - 0.0).abs() < 1e-6,
        "syl0.right={}",
        syls[0].right
    );
    assert!(
        (syls[1].left - 0.0).abs() < 1e-6,
        "syl1.left={}",
        syls[1].left
    );
    assert!(
        (syls[1].center - 5.0).abs() < 1e-6,
        "syl1.center={}",
        syls[1].center
    );
    assert!(
        (syls[1].right - 10.0).abs() < 1e-6,
        "syl1.right={}",
        syls[1].right
    );
    assert!(
        (syls[2].left - 10.0).abs() < 1e-6,
        "syl2.left={}",
        syls[2].left
    );
    assert!(
        (syls[2].center - 15.0).abs() < 1e-6,
        "syl2.center={}",
        syls[2].center
    );
    assert!(
        (syls[2].right - 20.0).abs() < 1e-6,
        "syl2.right={}",
        syls[2].right
    );
}
