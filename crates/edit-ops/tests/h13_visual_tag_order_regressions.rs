use ass_core::{AssEvent, AssTime, ScriptFile, parse_ass};
use edit_ops::visual::{
    ScriptCoords, VisualEditOp, apply_visual_op_into, evaluate_visual_state_with_text,
};

fn make_test_script() -> ScriptFile {
    let raw = "\
[Script Info]
PlayResX: 1920
PlayResY: 1080

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1
Style: AltStyle,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,150,80,0,45,1,2,2,2,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
";
    parse_ass(raw).value
}

#[test]
fn h13_1_single_tag_reset_writes_after_r() {
    let script = make_test_script();
    let ev = AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(100), r"{\frz30\r}Sign");
    let coords = ScriptCoords::from_script(&script, 1920.0, 1080.0, 1.0);
    let mut scratch = String::new();
    let mut out = String::new();

    apply_visual_op_into(
        &script,
        &ev,
        ev.text(),
        true,
        &coords,
        0,
        &VisualEditOp::RotateZ {
            abs_deg: 45.0,
            delta_deg: 0.0,
        },
        &mut scratch,
        &mut out,
    );
    assert_eq!(out, r"{\frz30\r\frz45}Sign");

    // Across multiple leading blocks: `\r` in block 2 invalidates `\frz30` in block 1.
    apply_visual_op_into(
        &script,
        &ev,
        r"{\frz30}{\r}Sign",
        true,
        &coords,
        0,
        &VisualEditOp::RotateZ {
            abs_deg: 45.0,
            delta_deg: 0.0,
        },
        &mut scratch,
        &mut out,
    );
    assert_eq!(out, r"{\frz30}{\r\frz45}Sign");

    // `\rnd...` is NOT a reset, so `\frz30` is edited directly.
    apply_visual_op_into(
        &script,
        &ev,
        r"{\frz30\rnd20}Sign",
        true,
        &coords,
        0,
        &VisualEditOp::RotateZ {
            abs_deg: 45.0,
            delta_deg: 0.0,
        },
        &mut scratch,
        &mut out,
    );
    assert_eq!(out, r"{\frz45\rnd20}Sign");
}

#[test]
fn h13_1_two_tag_reset_writes_after_r() {
    let script = make_test_script();
    let ev = AssEvent::dialogue(
        AssTime::ZERO,
        AssTime::from_cs(100),
        r"{\frx10\fry20\r}Sign",
    );
    let coords = ScriptCoords::from_script(&script, 1920.0, 1080.0, 1.0);
    let mut scratch = String::new();
    let mut out = String::new();

    apply_visual_op_into(
        &script,
        &ev,
        ev.text(),
        true,
        &coords,
        0,
        &VisualEditOp::RotateXY {
            abs_x: 15.0,
            abs_y: 25.0,
            delta_x: 0.0,
            delta_y: 0.0,
        },
        &mut scratch,
        &mut out,
    );
    assert!(
        out.ends_with(r"\r\frx15\fry25}Sign"),
        "expected \\frx15\\fry25 after \\r, got: {out}"
    );

    // `\frx10\r\fry20` updates `\fry20` after `\r` and appends `\frx15` after `\r`.
    apply_visual_op_into(
        &script,
        &ev,
        r"{\frx10\r\fry20}Sign",
        true,
        &coords,
        0,
        &VisualEditOp::RotateXY {
            abs_x: 15.0,
            abs_y: 25.0,
            delta_x: 0.0,
            delta_y: 0.0,
        },
        &mut scratch,
        &mut out,
    );
    assert!(
        out.ends_with(r"\r\fry25\frx15}Sign"),
        "expected \\fry25\\frx15 after \\r, got: {out}"
    );

    // Across two blocks: `{\frx10\fry20}{\r}Sign`.
    apply_visual_op_into(
        &script,
        &ev,
        r"{\frx10\fry20}{\r}Sign",
        true,
        &coords,
        0,
        &VisualEditOp::RotateXY {
            abs_x: 15.0,
            abs_y: 25.0,
            delta_x: 0.0,
            delta_y: 0.0,
        },
        &mut scratch,
        &mut out,
    );
    assert!(
        out.ends_with(r"{\r\frx15\fry25}Sign"),
        "expected {{\\r\\frx15\\fry25}}Sign, got: {out}"
    );
}

#[test]
fn h13_1_reading_after_r_alt_style_uses_alt_style_angle_and_scale() {
    let script = make_test_script();
    let ev = AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(100), "");
    let coords = ScriptCoords::from_script(&script, 1920.0, 1080.0, 1.0);

    let eff = evaluate_visual_state_with_text(
        &script,
        &ev,
        r"{\frz10\fscx200\rAltStyle}Sign",
        &coords,
        0,
    );
    assert!((eff.frz - 45.0).abs() < 1e-6, "got frz={}", eff.frz);
    assert!((eff.fscx - 150.0).abs() < 1e-6, "got fscx={}", eff.fscx);
    assert!((eff.fscy - 80.0).abs() < 1e-6, "got fscy={}", eff.fscy);

    // `\rnd20` after `\rAltStyle` must not reset `AltStyle`.
    let eff_rnd =
        evaluate_visual_state_with_text(&script, &ev, r"{\rAltStyle\rnd20}Sign", &coords, 0);
    assert!((eff_rnd.frz - 45.0).abs() < 1e-6);
    assert!((eff_rnd.fscx - 150.0).abs() < 1e-6);
    assert!((eff_rnd.fscy - 80.0).abs() < 1e-6);

    // Trailing `\r` resets back to event's base style (`Default`).
    let eff_reset =
        evaluate_visual_state_with_text(&script, &ev, r"{\rAltStyle\r}Sign", &coords, 0);
    assert!((eff_reset.frz - 0.0).abs() < 1e-6);
    assert!((eff_reset.fscx - 100.0).abs() < 1e-6);
    assert!((eff_reset.fscy - 100.0).abs() < 1e-6);
}
