use visual_tools::{Vec2, VectorClipPath, VectorVertexKind, vector_clip::visit_bspline_spans};

fn assert_invariants(path: &VectorClipPath, context: &str) {
    let verts = &path.vertices;
    let mut i = 0usize;
    while i < verts.len() {
        match verts[i].kind {
            VectorVertexKind::BezierCtrl1 => {
                assert!(
                    i + 2 < verts.len()
                        && verts[i + 1].kind == VectorVertexKind::BezierCtrl2
                        && verts[i + 2].kind == VectorVertexKind::BezierEnd,
                    "{context}: broken Bezier triplet at {i}: {verts:?}"
                );
                if i > 0 {
                    assert_ne!(
                        verts[i - 1].kind,
                        VectorVertexKind::SplineClose,
                        "{context}: Bezier directly after SplineClose at {i}: {verts:?}"
                    );
                }
                i += 3;
            }
            VectorVertexKind::BezierCtrl2 | VectorVertexKind::BezierEnd => {
                panic!("{context}: orphaned {:?} at {i}: {verts:?}", verts[i].kind);
            }
            VectorVertexKind::Line => {
                if i > 0 {
                    assert_ne!(
                        verts[i - 1].kind,
                        VectorVertexKind::SplineClose,
                        "{context}: Line directly after SplineClose at {i}: {verts:?}"
                    );
                }
                i += 1;
            }
            VectorVertexKind::Spline | VectorVertexKind::SplineExtend => {
                assert!(
                    i > 0 && verts[i - 1].kind != VectorVertexKind::SplineClose,
                    "{context}: spline without anchor at {i}: {verts:?}"
                );
                let run_start = i;
                while i < verts.len()
                    && matches!(
                        verts[i].kind,
                        VectorVertexKind::Spline | VectorVertexKind::SplineExtend
                    )
                {
                    i += 1;
                }
                let run_len = i - run_start;
                assert!(
                    run_len >= 3,
                    "{context}: spline run shorter than 3 ({run_len}) at {run_start}: {verts:?}"
                );
                for k in 0..3 {
                    assert_eq!(
                        verts[run_start + k].kind,
                        VectorVertexKind::Spline,
                        "{context}: first 3 spline vertices must be Spline at {}: {verts:?}",
                        run_start + k
                    );
                }
            }
            VectorVertexKind::SplineClose => {
                assert!(
                    i > 0
                        && matches!(
                            verts[i - 1].kind,
                            VectorVertexKind::Spline | VectorVertexKind::SplineExtend
                        ),
                    "{context}: orphaned SplineClose at {i}: {verts:?}"
                );
                i += 1;
            }
            VectorVertexKind::Move => {
                i += 1;
            }
        }
    }
}

fn libass_outline(path: &VectorClipPath) -> Vec<(VectorVertexKind, Vec2)> {
    let verts = &path.vertices;
    let mut out: Vec<(VectorVertexKind, Vec2)> = Vec::new();
    let mut i = 0usize;
    while i < verts.len() {
        match verts[i].kind {
            VectorVertexKind::Spline | VectorVertexKind::SplineExtend => {
                let run_start = i;
                while i < verts.len()
                    && matches!(
                        verts[i].kind,
                        VectorVertexKind::Spline | VectorVertexKind::SplineExtend
                    )
                {
                    i += 1;
                }
                let run_end = i;
                let closed = verts
                    .get(run_end)
                    .is_some_and(|v| v.kind == VectorVertexKind::SplineClose);
                if closed {
                    i += 1;
                }
                let mut first_b0 = None;
                let mut spans = Vec::new();
                visit_bspline_spans(verts, run_start - 1, run_start, run_end, closed, |span| {
                    if first_b0.is_none() {
                        first_b0 = Some(span.bezier[0]);
                    }
                    spans.push(span.bezier);
                });
                if verts[run_start - 1].kind == VectorVertexKind::Move
                    && let (Some(b0), Some(last)) = (first_b0, out.last_mut())
                {
                    last.1 = b0;
                }
                for b in spans {
                    out.push((VectorVertexKind::BezierCtrl1, b[1]));
                    out.push((VectorVertexKind::BezierCtrl2, b[2]));
                    out.push((VectorVertexKind::BezierEnd, b[3]));
                }
            }
            VectorVertexKind::SplineClose => {
                i += 1;
            }
            kind => {
                out.push((kind, verts[i].pos));
                i += 1;
            }
        }
    }
    out
}

#[test]
fn t16_1_open_spline_after_line_preserves_contour_and_matches_libass() {
    let mut path = VectorClipPath::parse("m 0 0 l 50 0 s 100 0 100 100 0 100", false);
    assert!(path.convert_spline_to_bezier_at(2));

    let move_count = path
        .vertices
        .iter()
        .filter(|v| v.kind == VectorVertexKind::Move)
        .count();
    assert_eq!(
        move_count, 1,
        "open spline conversion tore contour into {move_count} Move(s): {:?}",
        path.vertices
    );
    // m 0 0 l 50 0 s ... -> m, l, and one b triplet (Ctrl1, Ctrl2, End), last vertex is b3 != (0, 100).
    assert_eq!(path.vertices.len(), 5, "vertices: {:?}", path.vertices);
    assert_eq!(path.vertices[0].kind, VectorVertexKind::Move);
    assert_eq!(path.vertices[0].pos, Vec2::new(0.0, 0.0));
    assert_eq!(path.vertices[1].kind, VectorVertexKind::Line);
    assert_eq!(path.vertices[1].pos, Vec2::new(50.0, 0.0));
    assert_eq!(path.vertices[2].kind, VectorVertexKind::BezierCtrl1);
    assert_eq!(path.vertices[3].kind, VectorVertexKind::BezierCtrl2);
    assert_eq!(path.vertices[4].kind, VectorVertexKind::BezierEnd);
    assert_ne!(path.vertices[4].pos, Vec2::new(0.0, 100.0));
    assert_invariants(&path, "t16_1_open");

    let mut closed = VectorClipPath::parse("m 0 0 l 50 0 s 100 0 100 100 0 100 c", false);
    assert!(closed.convert_spline_to_bezier_at(2));
    assert_eq!(
        closed
            .vertices
            .iter()
            .filter(|v| v.kind == VectorVertexKind::Move)
            .count(),
        1,
        "closed spline after Line must not insert extra Move: {:?}",
        closed.vertices
    );
    assert_invariants(&closed, "t16_1_closed");
}

#[test]
fn t16_1_libass_outline_matches_before_and_after_conversion() {
    let cases = [
        ("after_move_open", "m 0 0 s 100 0 100 100 0 100", 1usize),
        ("after_move_closed", "m 0 0 s 100 0 100 100 0 100 c", 1usize),
        (
            "after_line_open",
            "m 0 0 l 50 0 s 100 0 100 100 0 100",
            2usize,
        ),
        (
            "after_line_closed",
            "m 0 0 l 50 0 s 100 0 100 100 0 100 c",
            2usize,
        ),
        (
            "after_bezier_open",
            "m 0 0 b 10 0 20 10 30 20 s 100 0 100 100 0 100",
            4usize,
        ),
        (
            "after_bezier_closed",
            "m 0 0 b 10 0 20 10 30 20 s 100 0 100 100 0 100 c",
            4usize,
        ),
        (
            "more_than_3_and_p_ext_open",
            "m 0 0 l 50 0 s 100 0 100 100 50 120 p 0 100 20 50",
            2usize,
        ),
        (
            "more_than_3_and_p_ext_closed",
            "m 0 0 l 50 0 s 100 0 100 100 50 120 p 0 100 20 50 c",
            2usize,
        ),
        (
            "with_second_contour_after",
            "m 0 0 l 50 0 s 100 0 100 100 0 100 c m 200 200 l 250 200 250 250",
            2usize,
        ),
    ];

    for (label, src, spline_idx) in cases {
        let mut path = VectorClipPath::parse(src, false);
        let before = libass_outline(&path);
        assert!(
            path.convert_spline_to_bezier_at(spline_idx),
            "{label}: conversion returned false"
        );
        let after = libass_outline(&path);
        assert_eq!(
            before.len(),
            after.len(),
            "{label}: outline len mismatch before={} after={}",
            before.len(),
            after.len()
        );
        for (idx, ((ka, pa), (kb, pb))) in before.iter().zip(after.iter()).enumerate() {
            assert_eq!(ka, kb, "{label}: kind mismatch at {idx}");
            assert!(
                (pa.x - pb.x).abs() < 1e-9 && (pa.y - pb.y).abs() < 1e-9,
                "{label}: pos mismatch at {idx}: {pa:?} vs {pb:?}"
            );
        }
        assert_invariants(&path, label);
    }
}

#[test]
fn t16_2_append_after_spline_close_and_insert_never_between_ctrl2_and_end() {
    let mut p1 = VectorClipPath::parse("m 0 0 s 100 0 100 100 0 100 c", false);
    p1.append_line(Vec2::new(200.0, 200.0));
    assert_eq!(
        p1.vertices.last().map(|v| v.kind),
        Some(VectorVertexKind::Move),
        "append_line after SplineClose must start a new contour with Move"
    );
    assert_invariants(&p1, "t16_2_append_line");

    let mut p2 = VectorClipPath::parse("m 0 0 s 100 0 100 100 0 100 c", false);
    p2.append_bicubic(Vec2::new(200.0, 200.0));
    assert_eq!(
        p2.vertices.last().map(|v| v.kind),
        Some(VectorVertexKind::Move),
        "append_bicubic after SplineClose must start a new contour with Move"
    );
    assert_invariants(&p2, "t16_2_append_bicubic");

    let mut p3 = VectorClipPath::parse("m 0 0 s 100 0 100 100 0 100 c b 10 10 20 20 30 30", false);
    let _ = p3.insert_on_nearest_segment(Vec2::new(25.0, 25.0));
    for i in 0..p3.vertices.len().saturating_sub(1) {
        if p3.vertices[i].kind == VectorVertexKind::BezierCtrl2 {
            assert_eq!(
                p3.vertices[i + 1].kind,
                VectorVertexKind::BezierEnd,
                "vertex landed between BezierCtrl2 and BezierEnd: {:?}",
                p3.vertices
            );
        }
    }
}

#[test]
fn t16_3_remove_vertex_normalizes_spline_run() {
    let mut path = VectorClipPath::parse("m 0 0 s 100 0 100 100 0 100 p 50 150", false);
    assert!(path.remove_vertex(1));
    assert_invariants(&path, "t16_3_after_first_remove");

    let mut tag = String::new();
    path.write_tag_into(&mut tag);
    assert_eq!(tag, r"\clip(m 0 0 s 100 100 0 100 50 150)");

    assert!(path.remove_vertex(1));
    assert_invariants(&path, "t16_3_after_second_remove");
    path.write_tag_into(&mut tag);
    assert_eq!(tag, r"\clip(m 0 0 l 0 100 50 150)");

    let mut closed = VectorClipPath::parse("m 0 0 s 100 0 100 100 0 100 c", false);
    assert!(closed.remove_vertex(1));
    assert_invariants(&closed, "t16_3_closed_becomes_lines_without_c");
}

#[test]
fn t16_property_mixed_paths_parse_edit_serialize_parse_stable() {
    let seeds = [
        "m 0 0 l 100 0 b 120 20 140 80 100 100 s 80 120 40 120 20 100 p 0 80",
        "m 10 10 s 50 10 50 50 10 50 c m 100 100 l 150 100 150 150",
        "m 0 0 l 40 0 s 60 0 80 20 80 40 p 60 60 40 60 c",
    ];
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    let mut next_u32 = || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        (state >> 32) as u32
    };

    for (case_idx, src) in seeds.iter().enumerate() {
        for trial in 0..20 {
            let mut p = VectorClipPath::parse(src, false);
            for step in 0..8 {
                let op = next_u32() % 5;
                let x = f64::from(next_u32() % 200);
                let y = f64::from(next_u32() % 200);
                match op {
                    0 => p.append_line(Vec2::new(x, y)),
                    1 => p.append_bicubic(Vec2::new(x, y)),
                    2 => {
                        let _ = p.insert_on_nearest_segment(Vec2::new(x, y));
                    }
                    3 if !p.vertices.is_empty() => {
                        let idx = (next_u32() as usize) % p.vertices.len();
                        let _ = p.remove_vertex(idx);
                    }
                    4 if !p.vertices.is_empty() => {
                        let idx = (next_u32() as usize) % p.vertices.len();
                        let _ = p.convert_spline_to_bezier_at(idx);
                    }
                    _ => {}
                }
                assert_invariants(
                    &p,
                    &format!("case={case_idx} trial={trial} step={step} op={op}"),
                );
            }
            let mut tag1 = String::new();
            p.write_tag_into(&mut tag1);
            let inner = tag1
                .strip_prefix(r"\clip(")
                .and_then(|s| s.strip_suffix(')'))
                .expect("valid clip wrapper");
            let reparsed = VectorClipPath::parse(inner, false);
            let mut tag2 = String::new();
            reparsed.write_tag_into(&mut tag2);
            assert_eq!(tag1, tag2, "serialize->parse->serialize must be stable");
        }
    }
}
