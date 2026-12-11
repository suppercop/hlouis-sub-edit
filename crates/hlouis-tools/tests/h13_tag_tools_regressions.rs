use ass_core::{AssEvent, AssTime, ScriptFile};
use hlouis_tools::clean_tags::clean_override_text;
use hlouis_tools::clip_shape::{ClipShapeConfig, ClipShapeDirection, apply_clip_shape};

#[test]
fn h13_2_clean_tags_shared_first_wins_groups() {
    assert_eq!(
        clean_override_text(r"{\pos(10,20)\move(0,0,100,100)}A"),
        r"{\pos(10,20)}A"
    );
    assert_eq!(
        clean_override_text(r"{\move(0,0,100,100)\pos(10,20)}A"),
        r"{\move(0,0,100,100)}A"
    );
    assert_eq!(
        clean_override_text(r"{\fad(100,100)\fade(0,255,0,0,100,200,300)}A"),
        r"{\fad(100,100)}A"
    );
    assert_eq!(
        clean_override_text(r"{\fade(0,255,0,0,100,200,300)\fad(100,100)}A"),
        r"{\fade(0,255,0,0,100,200,300)}A"
    );
    assert_eq!(clean_override_text(r"{\an8\a2}A"), r"{\an8}A");
    assert_eq!(clean_override_text(r"{\a6\an2}A"), r"{\a6}A");
    // `org` stays independent.
    assert_eq!(
        clean_override_text(r"{\pos(10,20)\org(50,50)}A"),
        r"{\pos(10,20)\org(50,50)}A"
    );
}

#[test]
fn h13_3_clip_shape_tag_order_and_drawing_end() {
    // ClipToShape: last `\clip` wins.
    let mut s = ScriptFile::new_default();
    s.ensure_events_section_mut().push_event(AssEvent::dialogue(
        AssTime::ZERO,
        AssTime::from_cs(100),
        r"{\clip(0,0,10,10)\clip(20,20,40,40)}Hi",
    ));
    let (cmd, _) = apply_clip_shape(
        &s,
        &[0],
        &ClipShapeConfig {
            direction: ClipShapeDirection::ClipToShape,
            insert_below_layer: false,
            ..ClipShapeConfig::default()
        },
    )
    .expect("ok")
    .expect("changed");
    cmd.apply(&mut s).expect("apply");
    let text = s
        .events_section()
        .expect("sec")
        .get_event(0)
        .expect("e0")
        .text();
    assert!(
        text.contains("m 20 20 l 40 20 40 40 20 40"),
        "expected last clip (20,20,40,40), got: {text}"
    );

    // ShapeToClip: first `\pos` / `\move` wins, empty/negative `\p` ends drawing, `\r` keeps drawing.
    for (label, line, expected_clip) in [
        (
            "first_pos_wins",
            r"{\pos(10,20)\pos(100,200)\p1}m 0 0 l 10 0 10 10",
            r"\clip(m 10 20 l 20 20 20 30)",
        ),
        (
            "first_move_wins",
            r"{\move(10,20,100,200)\pos(50,60)\p1}m 0 0 l 10 0 10 10",
            r"\clip(m 10 20 l 20 20 20 30)",
        ),
        (
            "empty_p_ends_drawing",
            r"{\p1}m 0 0 l 10 0 10 10{\p}Dialog",
            r"\clip(m 0 0 l 10 0 10 10)",
        ),
        (
            "negative_p_ends_drawing",
            r"{\p1}m 0 0 l 10 0 10 10{\p-1}Dialog",
            r"\clip(m 0 0 l 10 0 10 10)",
        ),
        (
            "reset_r_keeps_drawing",
            r"{\p1}m 0 0 l 10 0{\r} 10 10",
            r"\clip(m 0 0 l 10 0 10 10)",
        ),
    ] {
        let mut sc = ScriptFile::new_default();
        sc.ensure_events_section_mut()
            .push_event(AssEvent::dialogue(
                AssTime::ZERO,
                AssTime::from_cs(100),
                line,
            ));
        let (cmd, _) = apply_clip_shape(
            &sc,
            &[0],
            &ClipShapeConfig {
                direction: ClipShapeDirection::ShapeToClip,
                insert_below_layer: false,
                ..ClipShapeConfig::default()
            },
        )
        .expect("ok")
        .expect("changed");
        cmd.apply(&mut sc).expect("apply");
        let got = sc
            .events_section()
            .expect("sec")
            .get_event(0)
            .expect("e0")
            .text();
        assert!(
            got.contains(expected_clip)
                && !got.contains("Dialog\\")
                && !got.contains("10 10Dialog"),
            "{label}: expected {expected_clip}, got: {got}"
        );
    }
}
