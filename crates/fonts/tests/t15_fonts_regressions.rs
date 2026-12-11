use ass_core::parse_ass;
use fonts::{FontCheckWarning, WEIGHT_BOLD, WEIGHT_NORMAL, collect_used_fonts_with_warnings};

#[test]
fn t15_1_transform_trailing_space_after_close_paren() {
    let raw = "\
[Script Info]
ScriptType: v4.00+

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,48,&H00FFFFFF,&H0000FFFF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,2,1,2,10,10,20,1
Style: SubStyle,SubFont,48,&H00FFFFFF,&H0000FFFF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,2,1,2,10,10,20,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{ \\t(0,500,\\fnTarget) }A
Dialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,{ \\t(0,500,\\rSubStyle) }B
Dialogue: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,{ \\t(0,500,\\b1) }C
";
    let script = parse_ass(raw).value;
    let (used, warnings) = collect_used_fonts_with_warnings(&script);
    assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
    assert!(
        used.iter().any(|u| u.spec.family == "Target"),
        "expected Target without trailing ')': {used:?}"
    );
    assert!(
        used.iter().any(|u| u.spec.family == "SubFont"),
        "expected SubFont from \\rSubStyle: {used:?}"
    );
    assert!(
        used.iter()
            .any(|u| u.spec.family == "Arial" && u.spec.weight == WEIGHT_BOLD),
        "expected bold Arial from \\b1 inside \\t: {used:?}"
    );
}

#[test]
fn t15_2_fn_at_falls_back_to_current_style_family() {
    let raw = "\
[Script Info]
ScriptType: v4.00+

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,48,&H00FFFFFF,&H0000FFFF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,2,1,2,10,10,20,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{\\fnOther\\fn@}Hello
";
    let script = parse_ass(raw).value;
    let (used, _) = collect_used_fonts_with_warnings(&script);
    assert!(
        !used.iter().any(|u| u.spec.family.is_empty()),
        "empty family must not be recorded for \\fn@: {used:?}"
    );
    assert!(
        used.iter().any(|u| u.spec.family == "Arial"),
        "\\fn@ must fall back to style family Arial: {used:?}"
    );
}

#[test]
fn t15_3_direct_override_replaces_only_overridden_property_in_transform_specs() {
    let raw = "\
[Script Info]
ScriptType: v4.00+

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,48,&H00FFFFFF,&H0000FFFF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,2,1,2,10,10,20,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{\\t(0,500,\\fnTarget\\b1)\\fnOther}Hello
Dialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,{\\t(0,500,\\i1)\\i0}World
";
    let script = parse_ass(raw).value;
    let (used, _) = collect_used_fonts_with_warnings(&script);
    assert!(
        !used.iter().any(|u| u.spec.family == "Target"),
        "overridden \\fnTarget must not be checked for Hello: {used:?}"
    );
    assert!(
        used.iter()
            .any(|u| u.spec.family == "Other" && u.spec.weight == WEIGHT_BOLD),
        "\\b1 from \\t must remain active with new family Other: {used:?}"
    );
    assert!(
        !used
            .iter()
            .any(|u| u.spec.family == "Arial" && u.spec.italic),
        "overridden \\i1 from \\t must not be checked after \\i0: {used:?}"
    );
    assert!(
        used.iter()
            .any(|u| u.spec.family == "Arial" && u.spec.weight == WEIGHT_NORMAL && !u.spec.italic),
        "plain Arial must be checked for World: {used:?}"
    );
}

#[test]
fn t15_4_existing_style_wins_over_rnd_and_non_numeric_rnd_warns() {
    let raw = "\
[Script Info]
ScriptType: v4.00+

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,48,&H00FFFFFF,&H0000FFFF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,2,1,2,10,10,20,1
Style: nd10,StyleFont,48,&H00FFFFFF,&H0000FFFF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,2,1,2,10,10,20,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{\\rnd10}A
Dialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,{\\rnd-Sub}B
Dialogue: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,{\\rnd20\\rndx1.5}C
";
    let script = parse_ass(raw).value;
    let (used, warnings) = collect_used_fonts_with_warnings(&script);
    assert!(
        used.iter()
            .any(|u| u.spec.family == "StyleFont" && u.glyphs.contains(&'A')),
        "existing style nd10 must win over VSFilterMod rnd tag: {used:?}"
    );
    assert!(
        warnings.iter().any(|w| matches!(
            w,
            FontCheckWarning::UnknownStyle { style, .. } if style == "nd-Sub"
        )),
        "\\rnd-Sub without matching style must warn UnknownStyle(nd-Sub): {warnings:?}"
    );
    assert_eq!(
        warnings.len(),
        1,
        "real numeric \\rnd20\\rndx1.5 must not warn: {warnings:?}"
    );
}
