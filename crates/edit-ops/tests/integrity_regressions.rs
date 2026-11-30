use ass_core::{AssEvent, AssTime, ScriptFile};
use edit_ops::visual::{
    Point2, ScriptCoords, VisualEditOp, apply_visual_op_into, parse_visual_tags,
    upsert_tag_replacing_into,
};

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
