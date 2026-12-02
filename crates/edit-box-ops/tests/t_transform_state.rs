//! Tests for `\t(...)` animated end-state evaluation in `effective_state_at`.

use ass_core::AssStyle;
use edit_box_ops::effective_state_at;

fn sample_styles() -> Vec<AssStyle> {
    let raw = "[V4+ Styles]\n\
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\
Style: Accent,Verdana,36,&H0000FFFF,&H00FF0000,&H00111111,&H00222222,-1,-1,0,0,100,100,0,0,1,2,2,8,10,10,10,1\n";
    ass_core::parse_ass(raw).value.styles().cloned().collect()
}

#[test]
fn t_transform_evaluates_all_style_tags_with_optional_time_and_accel() {
    let styles = sample_styles();

    // No timing/accel args
    let line1 = r"{\t(\b1\i1\u1\s1\fs64\fnGeorgia\c&H00FF00&\an7)}Hello";
    let st1 = effective_state_at(line1, "Default", &styles, line1.len());
    assert!(st1.bold);
    assert!(st1.italic);
    assert!(st1.underline);
    assert!(st1.strikeout);
    assert!((st1.font_size - 64.0).abs() < 1e-6);
    assert_eq!(st1.font_name, "Georgia");
    assert_eq!(st1.primary_color, "&H00FF00&");
    assert_eq!(st1.alignment, 7);

    // With t1,t2 and accel and all 4 color channels
    let line2 =
        r"{\t(0, 500, 1.5, \fs72\1c&H112233&\2c&H445566&\3c&H778899&\4c&HAABBCC&\an9)}World";
    let st2 = effective_state_at(line2, "Default", &styles, line2.len());
    assert!((st2.font_size - 72.0).abs() < 1e-6);
    assert_eq!(st2.primary_color, "&H112233&");
    assert_eq!(st2.secondary_color, "&H445566&");
    assert_eq!(st2.outline_color, "&H778899&");
    assert_eq!(st2.back_color, "&HAABBCC&");
    assert_eq!(st2.alignment, 9);

    // With accel only
    let line3 = r"{\t(0.75,\b1\fs55)}Fast";
    let st3 = effective_state_at(line3, "Default", &styles, line3.len());
    assert!(st3.bold);
    assert!((st3.font_size - 55.0).abs() < 1e-6);
}

#[test]
fn t_transform_multiple_and_nested_apply_in_order() {
    let styles = sample_styles();

    // Multiple sequential \t blocks
    let multi = r"{\b1\t(0,300,\fs60\i1\1c&H0000FF&)\t(300,600,\b0\fs80\1c&H00FF00&)}Text";
    let st = effective_state_at(multi, "Default", &styles, multi.len());
    assert!(!st.bold);
    assert!(st.italic);
    assert!((st.font_size - 80.0).abs() < 1e-6);
    assert_eq!(st.primary_color, "&H00FF00&");

    // Nested \t inside \t
    let nested = r"{\t(0,500,\fs60\b1\t(500,1000,\fs90\u1\b0))}Nested";
    let st_n = effective_state_at(nested, "Default", &styles, nested.len());
    assert!(!st_n.bold);
    assert!(st_n.underline);
    assert!((st_n.font_size - 90.0).abs() < 1e-6);
}

#[test]
fn t_transform_followed_by_r_resets_state() {
    let styles = sample_styles();

    // Bare \r in same block resets everything applied by \t
    let same_block = r"{\t(0,500,\b1\i1\fs72\1c&H00FF00&)\r}After";
    let st = effective_state_at(same_block, "Default", &styles, same_block.len());
    assert!(!st.bold);
    assert!(!st.italic);
    assert!((st.font_size - 48.0).abs() < 1e-6);
    assert_eq!(st.primary_color, "&H00FFFFFF");

    // Named \rAccent in subsequent block resets to Accent style
    let next_block = r"{\t(0,500,\fs96\u1)}First{\rAccent}Second";
    let pos_first = next_block.find("First").expect("First");
    let pos_second = next_block.find("Second").expect("Second");
    let st_first = effective_state_at(next_block, "Default", &styles, pos_first);
    assert!((st_first.font_size - 96.0).abs() < 1e-6);
    assert!(st_first.underline);

    let st_second = effective_state_at(next_block, "Default", &styles, pos_second);
    assert!(st_second.bold);
    assert!(st_second.italic);
    assert!(!st_second.underline);
    assert!((st_second.font_size - 36.0).abs() < 1e-6);
    assert_eq!(st_second.font_name, "Verdana");
    assert_eq!(st_second.alignment, 8);
}

#[test]
fn malformed_unclosed_and_deeply_nested_t_do_not_panic() {
    let styles = sample_styles();

    // Malformed unclosed \t( must not panic and leaves state unchanged
    for bad in [
        r"{\t(0,500,\b1\fs72}Hello",
        r"{\t(}Hello",
        r"{\t()}Hello",
        r"{\t(0,500)}Hello",
        r"{\t}Hello",
        r"{\t(0,500,\b1",
    ] {
        let st = effective_state_at(bad, "Default", &styles, bad.len());
        assert!(!st.bold, "unexpected bold for malformed {bad:?}");
        assert!((st.font_size - 48.0).abs() < 1e-6);
    }

    // Deeply nested \t (> 16 levels) must not overflow the stack
    let mut deep = String::from("{");
    for _ in 0..32 {
        deep.push_str(r"\t(0,100,");
    }
    deep.push_str(r"\b1");
    for _ in 0..32 {
        deep.push(')');
    }
    deep.push_str("}Hi");
    let _ = effective_state_at(&deep, "Default", &styles, deep.len());

    // Caret inside \t(...) before `)` does not prematurely apply incomplete \t
    let line = r"{\t(0,500,\b1\fs72)}Hello";
    let mid_t = line.find(r"\fs72").expect("fs72");
    let st_mid = effective_state_at(line, "Default", &styles, mid_t);
    assert!(!st_mid.bold);
    assert!((st_mid.font_size - 48.0).abs() < 1e-6);
}
