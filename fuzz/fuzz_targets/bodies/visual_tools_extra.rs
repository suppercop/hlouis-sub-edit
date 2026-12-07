use ass_core::{AssEvent, AssTime, ScriptFile};
use visual_tools::{
    FrameConfidence, Modifiers, MotionApplyOptions, TrackedFramePose, Vec2,
    apply_motion_data_to_script, apply_perspective_tags_into, constrain_perspective_corner_drag,
    decompose_homography_to_ass, export_after_effects_keyframe_data, is_valid_perspective_quad,
    parse_motion_data, project_perspective_point, rotate_quad_around_center,
    solve_perspective_quad, solve_planar_homography,
};

fn coord_from_bytes(data: &[u8], idx: usize, fallback: f64) -> f64 {
    let Some(b) = data.get(idx) else {
        return fallback;
    };
    f64::from(*b) * 8.0
}

pub fn run(data: &[u8]) {
    // 1. Perspective solver, homography, drag constraint, and `{=id}`-preserving tag output.
    let quad = [
        Vec2::new(
            coord_from_bytes(data, 0, 100.0),
            coord_from_bytes(data, 1, 100.0),
        ),
        Vec2::new(
            coord_from_bytes(data, 2, 500.0),
            coord_from_bytes(data, 3, 120.0),
        ),
        Vec2::new(
            coord_from_bytes(data, 4, 520.0),
            coord_from_bytes(data, 5, 320.0),
        ),
        Vec2::new(
            coord_from_bytes(data, 6, 80.0),
            coord_from_bytes(data, 7, 300.0),
        ),
    ];
    let _ = is_valid_perspective_quad(quad);
    if let Some(h) = solve_planar_homography(quad, 180.0, 60.0) {
        let _ = h.project(10.0, 10.0);
        let _ = h.unproject(300.0, 200.0);
        if let Some(tags) = decompose_homography_to_ass(&h, 1080.0) {
            assert!(tags.pos.x.is_finite() && tags.pos.y.is_finite());
            assert!(tags.fscx.is_finite() && tags.fscy.is_finite());
            let _ = project_perspective_point(&tags, 10.0, 10.0, 1687.5);
            let mut tag_buf = String::new();
            let mut scratch = String::new();
            let mut out = String::new();
            apply_perspective_tags_into(
                "{=9}{\\pos(0,0)}Hello",
                &tags,
                &mut tag_buf,
                &mut scratch,
                &mut out,
            );
            assert!(std::str::from_utf8(out.as_bytes()).is_ok());
            assert!(out.contains("=9"));
            assert!(out.ends_with("Hello"));
        }
    }
    if let Some(tags) = solve_perspective_quad(quad, 180.0, 60.0, 1080.0) {
        assert!(tags.frx.is_finite() && tags.fry.is_finite() && tags.frz.is_finite());
    }
    let _ = constrain_perspective_corner_drag(
        quad,
        usize::from(*data.first().unwrap_or(&0)) % 4,
        quad[0],
        quad[1],
        Modifiers::default(),
    );
    let _ = rotate_quad_around_center(quad, 0.25);

    // 2. After Effects / Mocha Pro motion data parser, exporter, and applier.
    let s = String::from_utf8_lossy(data);
    if let Ok(parsed) = parse_motion_data(&s, 24_000.0 / 1_001.0, 0, 0) {
        for kf in &parsed.keyframes {
            assert!(kf.position.x.is_finite() && kf.position.y.is_finite());
            assert!(kf.scale_x.is_finite() && kf.scale_y.is_finite());
        }
        let poses: Vec<TrackedFramePose> = parsed
            .keyframes
            .iter()
            .take(16)
            .map(|kf| TrackedFramePose {
                frame: kf.frame,
                time_ms: kf.time_ms,
                quad: [kf.position; 4],
                center: kf.position,
                scale_x: kf.scale_x / 100.0,
                scale_y: kf.scale_y / 100.0,
                rotation_deg: kf.rotation_z,
                confidence: FrameConfidence::Tracked(1.0),
            })
            .collect();
        let exported = export_after_effects_keyframe_data(&poses, 1920, 1080, 24_000.0 / 1_001.0);
        assert!(std::str::from_utf8(exported.as_bytes()).is_ok());

        if !parsed.keyframes.is_empty() && parsed.keyframes.len() <= 512 {
            let mut script = ScriptFile::new_default();
            script
                .ensure_events_section_mut()
                .push_event(AssEvent::dialogue(
                    AssTime::from_cs(100),
                    AssTime::from_cs(300),
                    "{=5}{\\pos(960,540)}Motion",
                ));
            let _ = apply_motion_data_to_script(
                &script,
                &[0],
                &parsed,
                &[],
                &MotionApplyOptions::default(),
            );
        }
    }
}
