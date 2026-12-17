use ass_core::{AssEvent, AssTime, ScriptFile, parse_ass};
use edit_ops::visual::{
    Point2, ScriptCoords, VisualEditOp, apply_visual_op_into, evaluate_visual_state,
    parse_visual_tags, upsert_tag_replacing_into,
};
use edit_ops::{PasteOverMask, copy_lines, parse_clipboard_lines, paste_over, paste_over_filtered};

#[test]
fn visual_tag_edits_preserve_aegisub_extradata_prefix_and_replace_fr_shorthand() {
    let src = r"{=1}{\pos(100,200)}Hello";
    let parsed = parse_visual_tags(src);
    assert_eq!(parsed.pos, Some(Point2::new(100.0, 200.0)));

    let mut out = String::new();
    upsert_tag_replacing_into(src, "pos", Some("move"), r"\pos(120,220)", None, &mut out);
    assert_eq!(out, r"{=1}{\pos(120,220)}Hello");
    assert_eq!(
        ass_core::extradata::parse_event_extradata_prefix(&out).0,
        vec![1]
    );

    // RotateZ must replace `\fr` shorthand rather than leaving duplicate `\fr45\frz90`.
    let script = ScriptFile::new_default();
    let baseline = r"{\fr45}Hi";
    let ev = AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(100), baseline);
    let coords = ScriptCoords::from_script(&script, 1280.0, 720.0, 1.0);
    let mut tag_scratch = String::new();
    apply_visual_op_into(
        &script,
        &ev,
        baseline,
        true,
        &coords,
        0,
        &VisualEditOp::RotateZ {
            abs_deg: 90.0,
            delta_deg: 0.0,
        },
        &mut tag_scratch,
        &mut out,
    );
    assert_eq!(out, r"{\frz90}Hi");
}

#[test]
fn visual_parser_handles_unbalanced_parens_trailing_spaces_and_non_finite_numbers() {
    // Unbalanced `(` in `\fnArial (Bold` must not swallow following `\pos(...)` tag.
    let src = r"{\fnArial (Bold\pos(100,200) \an8}Hi";
    let parsed = parse_visual_tags(src);
    assert_eq!(parsed.pos, Some(Point2::new(100.0, 200.0)));
    assert_eq!(parsed.an, Some(8));

    let mut out = String::new();
    upsert_tag_replacing_into(src, "pos", Some("move"), r"\pos(300,400)", None, &mut out);
    assert_eq!(out, r"{\fnArial (Bold\pos(300,400)\an8}Hi");

    // Trailing spaces after `)` on `\move`, `\org`, `\clip`, `\t` must still parse cleanly.
    let spaced = r"{\move(10,20,30,40) \org(5,6) \clip(0,0,100,50) \t(0,500,\frz90) }Hi";
    let ps = parse_visual_tags(spaced);
    assert!(ps.move_tag.is_some());
    assert_eq!(ps.org, Some(Point2::new(5.0, 6.0)));
    assert!(ps.rect_clip.is_some());
    assert_eq!(ps.transforms.len(), 1);

    // Non-finite floats (`NaN`, `inf`, `-inf`) must be rejected, never poisoning visual state.
    let bad = r"{\pos(NaN,100)\move(inf,0,10,20)\org(-inf,5)\frzNaN\frxinf\fry-inf\fscxNaN\fscyinf\clip(NaN,0,10,10)\t(0,500,NaN,\frz45)}Hi";
    let pb = parse_visual_tags(bad);
    assert!(pb.pos.is_none());
    assert!(pb.move_tag.is_none());
    assert!(pb.org.is_none());
    assert!(pb.frz.is_none());
    assert!(pb.frx.is_none());
    assert!(pb.fry.is_none());
    assert!(pb.fscx.is_none());
    assert!(pb.fscy.is_none());
    assert!(pb.rect_clip.is_none());
    assert_eq!(pb.transforms.len(), 1);
    assert!((pb.transforms[0].accel - 1.0).abs() < 1e-9);
}

#[test]
fn visual_style_lookup_is_ascii_case_insensitive_and_strips_leading_star() {
    let raw = "\
[Script Info]
ScriptType: v4.00+
PlayResX: 1920
PlayResY: 1080

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: SignTop,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,150,120,0,30,1,2,2,8,40,40,50,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:03.00,*signtop,,0,0,0,,Hello
";
    let script = parse_ass(raw).value;
    let ev = script.events().next().expect("ev");
    let coords = ScriptCoords::from_script(&script, 1920.0, 1080.0, 16.0 / 9.0);
    let state = evaluate_visual_state(&script, ev, &coords, 1500);
    // Alignment 8 (top-center) with MarginV=50 -> y = 50.0, angle = 30.0, scale = (150, 120).
    assert!((state.pos.y - 50.0).abs() < 1e-6);
    assert!((state.frz - 30.0).abs() < 1e-6);
    assert!((state.fscx - 150.0).abs() < 1e-6);
    assert!((state.fscy - 120.0).abs() < 1e-6);
}

#[test]
fn clipboard_copy_sanitizes_commas_and_newlines_in_csv_fields() {
    let mut script = ScriptFile::new_default();
    let mut ev = AssEvent::dialogue(
        AssTime::from_cs(100),
        AssTime::from_cs(350),
        "Line 1\r\nLine 2\nLine 3",
    );
    ev.set_layer(-2);
    ev.set_style_str("Style,A\nB");
    ev.set_name_str("Actor,1\r\n2");
    ev.set_margin_l(10);
    ev.set_margin_r(20);
    ev.set_margin_v(30);
    ev.set_effect_str("Eff,X\rY");
    script.ensure_events_section_mut().push_event(ev);

    let clip = copy_lines(&script, &[0]).expect("copy");
    assert_eq!(
        clip,
        "Dialogue: -2,0:00:01.00,0:00:03.50,StyleAB,Actor12,10,20,30,EffXY,Line 1\\NLine 2\\NLine 3"
    );

    let parsed = parse_clipboard_lines(&clip);
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].layer(), -2);
    assert_eq!(parsed[0].style(), "StyleAB");
    assert_eq!(parsed[0].name(), "Actor12");
    assert_eq!(parsed[0].margin_l(), 10);
    assert_eq!(parsed[0].margin_r(), 20);
    assert_eq!(parsed[0].margin_v(), 30);
    assert_eq!(parsed[0].effect(), "EffXY");
    assert_eq!(parsed[0].text(), r"Line 1\NLine 2\NLine 3");
}

#[test]
fn w24_2_paste_over_filtered_respects_visible_rows_and_does_not_overwrite_hidden_rows() {
    use std::collections::BTreeSet;

    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    for text in ["row0", "hidden1", "row2", "hidden3", "row4"] {
        sec.push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            text,
        ));
    }

    let visible = [0usize, 2, 4];
    let clip = "Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,CLIP_A\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,CLIP_B";
    let mask = PasteOverMask {
        text: true,
        ..PasteOverMask::default()
    };

    let cmd =
        paste_over_filtered(&script, &[0], clip, mask, Some(&visible)).expect("paste filtered");
    let mut filtered_script = script.clone();
    cmd.apply(&mut filtered_script).expect("apply filtered");
    let texts: Vec<&str> = filtered_script.events().map(AssEvent::text).collect();
    assert_eq!(texts, ["CLIP_A", "hidden1", "CLIP_B", "hidden3", "row4"]);

    // Starting near the end of visible rows stops at visible end without hitting hidden3 or overflowing.
    let clip3 = "Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,X0\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,X1\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,X2";
    let cmd_end =
        paste_over_filtered(&script, &[2], clip3, mask, Some(&visible)).expect("paste end");
    let mut tail_script = script.clone();
    cmd_end.apply(&mut tail_script).expect("apply tail");
    let tail_texts: Vec<&str> = tail_script.events().map(AssEvent::text).collect();
    assert_eq!(tail_texts, ["row0", "hidden1", "X0", "hidden3", "X1"]);

    // Backward compatibility: `None` behaves identically to `paste_over`.
    let compat_a = paste_over(&script, &[0], clip, mask).expect("paste_over");
    let compat_b =
        paste_over_filtered(&script, &[0], clip, mask, None).expect("paste_over_filtered None");
    assert_eq!(compat_a, compat_b);
    let _ = BTreeSet::<usize>::new();
}
