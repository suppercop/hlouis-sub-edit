use ass_core::parser::parse_ass;
use visual_tools::perspective::solve_planar_homography;
use visual_tools::{
    FrameConfidence, MotionApplyOptions, MotionDataFormat, SignExportConfig, SignMaskConfig,
    SignTrackConfig, SignTrackerSession, TrackModel, TrackProfile, TrackedFramePose, Vec2,
    apply_motion_data_to_script, apply_sign_track_to_script, estimate_region_blur_sigma,
    export_after_effects_keyframe_data, parse_motion_data, rectify_quad_rgba, rgba_to_luma_u8,
    sample_quad_perimeter_colors,
};

fn render_textured_sign(
    w: u32,
    h: u32,
    quad_src_to_dst: [Vec2; 4],
    gain: f64,
    occlude: bool,
) -> Vec<u8> {
    let mut buf = vec![36u8; (w * h * 4) as usize];
    for px in buf.as_chunks_mut::<4>().0 {
        px[3] = 255;
    }
    if occlude {
        for px in buf.as_chunks_mut::<4>().0 {
            px[0] = 110;
            px[1] = 110;
            px[2] = 110;
        }
        return buf;
    }
    let homog = solve_planar_homography(quad_src_to_dst, 1.0, 1.0).expect("valid quad");
    for y in 0..h {
        for x in 0..w {
            let Some(uv) = homog.unproject(f64::from(x) + 0.5, f64::from(y) + 0.5) else {
                continue;
            };
            if uv.x.abs() <= 1.0 && uv.y.abs() <= 1.0 {
                // Smoothly anti-aliased border + multi-frequency interior texture for accurate sub-pixel GT.
                let edge_x = (1.0 - uv.x.abs()).min(1.0 - uv.y.abs());
                let border_t = ((0.18 - edge_x) / 0.08).clamp(0.0, 1.0);
                let border = 40.0 + 195.0 * border_t * border_t * (3.0 - 2.0 * border_t);
                let wave = 90.0 * (uv.x * 5.0).sin() * (uv.y * 4.0).cos()
                    + 55.0 * ((uv.x + uv.y) * 6.0).cos();
                let base_r = (border + wave).clamp(20.0, 245.0) * gain;
                let base_g = (border + wave * 0.85 + 25.0 * uv.x).clamp(20.0, 245.0) * gain;
                let base_b = (border - wave * 0.6 + 30.0 * uv.y).clamp(20.0, 245.0) * gain;
                let idx = ((y * w + x) * 4) as usize;
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                {
                    buf[idx] = base_r.round().clamp(0.0, 255.0) as u8;
                    buf[idx + 1] = base_g.round().clamp(0.0, 255.0) as u8;
                    buf[idx + 2] = base_b.round().clamp(0.0, 255.0) as u8;
                }
            }
        }
    }
    buf
}

fn transform_quad(quad: [Vec2; 4], shift: Vec2, scale: f64, frz_deg: f64) -> [Vec2; 4] {
    let cx = (quad[0].x + quad[1].x + quad[2].x + quad[3].x) * 0.25;
    let cy = (quad[0].y + quad[1].y + quad[2].y + quad[3].y) * 0.25;
    let rad = (-frz_deg).to_radians();
    let (s, c) = rad.sin_cos();
    let mut out = quad;
    for (dst, q) in out.iter_mut().zip(quad) {
        let dx = (q.x - cx) * scale;
        let dy = (q.y - cy) * scale;
        *dst = Vec2::new(
            cx + shift.x + c * dx - s * dy,
            cy + shift.y + s * dx + c * dy,
        );
    }
    out
}

#[test]
fn rgba_to_luma_u8_bt709_reuses_allocation() {
    let rgba = [
        255, 0, 0, 255, // pure red -> ~54
        0, 255, 0, 255, // pure green -> ~182
        0, 0, 255, 255, // pure blue -> ~19
        255, 255, 255, 255, // white -> 255
    ];
    let mut out = Vec::with_capacity(64);
    let ptr = out.as_ptr();
    rgba_to_luma_u8(&rgba, 2, 2, &mut out);
    assert_eq!(out.as_ptr(), ptr);
    assert_eq!(out.len(), 4);
    assert!((i32::from(out[0]) - 54).abs() <= 1);
    assert!((i32::from(out[1]) - 182).abs() <= 1);
    assert!((i32::from(out[2]) - 19).abs() <= 1);
    assert_eq!(out[3], 255);
}

#[test]
fn translation_fade_occlusion_and_reacquisition() {
    let w = 240u32;
    let h = 160u32;
    let anchor_quad = [
        Vec2::new(60.0, 50.0),
        Vec2::new(124.0, 50.0),
        Vec2::new(124.0, 86.0),
        Vec2::new(60.0, 86.0),
    ];
    let frame0 = render_textured_sign(w, h, anchor_quad, 1.0, false);
    let cfg = SignTrackConfig {
        model: TrackModel::Translation,
        profile: TrackProfile::FadeTolerant,
        ..SignTrackConfig::default()
    };
    let mut tracker =
        SignTrackerSession::new(0, anchor_quad, &frame0, w, h, cfg).expect("init session");

    let shifts = [
        (1u32, 3.3, 1.7, 1.0, false),
        (2, 6.7, 3.4, 0.8, false),
        (3, 10.2, 5.1, 0.5, false),  // 50% brightness fade
        (4, 13.6, 6.8, 0.5, false),  // 50% brightness fade
        (5, 17.0, 8.5, 1.0, true),   // occluded 1
        (6, 20.0, 10.0, 1.0, true),  // occluded 2
        (7, 23.0, 11.5, 1.0, true),  // occluded 3
        (8, 25.4, 12.6, 0.9, false), // reappears!
        (9, 28.8, 14.3, 1.0, false),
    ];

    for (frame, sx, sy, gain, occ) in shifts {
        let gt_quad = transform_quad(anchor_quad, Vec2::new(sx, sy), 1.0, 0.0);
        let gt_center = Vec2::new(92.0 + sx, 68.0 + sy);
        let buf = render_textured_sign(w, h, gt_quad, gain, occ);
        let pose = tracker.track_step(frame, i64::from(frame) * 42, &buf, w, h);
        if occ {
            assert_eq!(pose.confidence, FrameConfidence::Occluded);
        } else {
            assert!(
                matches!(pose.confidence, FrameConfidence::Tracked(s) if s >= 0.80),
                "frame {frame} expected Tracked, got {:?}",
                pose.confidence
            );
            let err = (pose.center.x - gt_center.x).hypot(pose.center.y - gt_center.y);
            assert!(err < 0.6, "frame {frame} translation error {err:.3} px");
        }
    }
}

#[test]
fn similarity_scale_and_rotation_tracking() {
    let w = 240u32;
    let h = 180u32;
    let anchor_quad = [
        Vec2::new(80.0, 65.0),
        Vec2::new(152.0, 65.0),
        Vec2::new(152.0, 105.0),
        Vec2::new(80.0, 105.0),
    ];
    let frame0 = render_textured_sign(w, h, anchor_quad, 1.0, false);
    let mut tracker = SignTrackerSession::new(
        0,
        anchor_quad,
        &frame0,
        w,
        h,
        SignTrackConfig {
            model: TrackModel::SimilarityScaleRotate,
            profile: TrackProfile::SmoothPan,
            ..SignTrackConfig::default()
        },
    )
    .expect("init similarity");

    for step in 1..=6u32 {
        let f = f64::from(step);
        let gt_shift = Vec2::new(2.2 * f, -1.4 * f);
        let gt_scale = 1.0 + 0.04 * f;
        let gt_frz = 2.0 * f; // +12 deg CCW at step 6
        let gt_quad = transform_quad(anchor_quad, gt_shift, gt_scale, gt_frz);
        let buf = render_textured_sign(w, h, gt_quad, 1.0, false);
        let pose = tracker.track_step(step, i64::from(step) * 42, &buf, w, h);

        assert!(
            matches!(pose.confidence, FrameConfidence::Tracked(_)),
            "step {step} confidence {:?}",
            pose.confidence
        );
        let gt_center = Vec2::new(116.0 + gt_shift.x, 85.0 + gt_shift.y);
        let c_err = (pose.center.x - gt_center.x).hypot(pose.center.y - gt_center.y);
        assert!(c_err < 0.7, "step {step} center err {c_err:.3}");
        assert!(
            (pose.scale_x - gt_scale).abs() < 0.05 && (pose.scale_y - gt_scale).abs() < 0.05,
            "step {step} scale ({:.3}, {:.3}) vs {gt_scale:.3}",
            pose.scale_x,
            pose.scale_y
        );
        assert!(
            (pose.rotation_deg - gt_frz).abs() < 1.2,
            "step {step} rot {:.2} vs {gt_frz:.2}",
            pose.rotation_deg
        );
    }
}

#[test]
fn perspective_quad_tracking_solves_keystone_warp() {
    let w = 240u32;
    let h = 180u32;
    let anchor_quad = [
        Vec2::new(72.0, 56.0),
        Vec2::new(152.0, 56.0),
        Vec2::new(152.0, 108.0),
        Vec2::new(72.0, 108.0),
    ];
    let frame0 = render_textured_sign(w, h, anchor_quad, 1.0, false);
    let mut tracker = SignTrackerSession::new(
        0,
        anchor_quad,
        &frame0,
        w,
        h,
        SignTrackConfig {
            model: TrackModel::PerspectiveQuad,
            profile: TrackProfile::SmoothPan,
            ..SignTrackConfig::default()
        },
    )
    .expect("init perspective");

    for step in 1..=3u32 {
        let t = f64::from(step);
        let gt_quad = [
            Vec2::new(72.0 + 3.0 * t, 56.0 + 1.5 * t),
            Vec2::new(152.0 - 2.0 * t, 56.0 + 2.2 * t),
            Vec2::new(152.0 + 2.5 * t, 108.0 - 1.0 * t),
            Vec2::new(72.0 - 1.5 * t, 108.0 + 1.2 * t),
        ];
        let buf = render_textured_sign(w, h, gt_quad, 1.0, false);
        let pose = tracker.track_step(step, i64::from(step) * 42, &buf, w, h);
        assert!(
            matches!(pose.confidence, FrameConfidence::Tracked(s) if s >= 0.85),
            "perspective step {step} conf {:?}",
            pose.confidence
        );
        let mut sq_err = 0.0;
        for (p, g) in pose.quad.iter().zip(gt_quad) {
            sq_err += (p.x - g.x).powi(2) + (p.y - g.y).powi(2);
        }
        let rmse = (sq_err / 4.0).sqrt();
        assert!(
            rmse < 1.2,
            "perspective step {step} corner RMSE {rmse:.3} px"
        );
    }
}

#[test]
fn correct_frame_quad_reanchors_tracker() {
    let w = 200u32;
    let h = 140u32;
    let q0 = [
        Vec2::new(40.0, 40.0),
        Vec2::new(100.0, 40.0),
        Vec2::new(100.0, 76.0),
        Vec2::new(40.0, 76.0),
    ];
    let f0 = render_textured_sign(w, h, q0, 1.0, false);
    let mut tracker =
        SignTrackerSession::new(0, q0, &f0, w, h, SignTrackConfig::default()).expect("init");

    let q2 = [
        Vec2::new(90.0, 60.0),
        Vec2::new(150.0, 60.0),
        Vec2::new(150.0, 96.0),
        Vec2::new(90.0, 96.0),
    ];
    let f2 = render_textured_sign(w, h, q2, 1.0, false);
    tracker.correct_frame_quad(2, q2, &f2, w, h);

    let q3 = transform_quad(q2, Vec2::new(5.5, -2.5), 1.0, 0.0);
    let f3 = render_textured_sign(w, h, q3, 1.0, false);
    let pose = tracker.track_step(3, 125, &f3, w, h);
    assert!(matches!(pose.confidence, FrameConfidence::Tracked(_)));
    let err = (pose.center.x - 125.5).hypot(pose.center.y - 75.5);
    assert!(err < 0.5, "post-reanchor error {err:.3}");
}

#[test]
fn rectify_quad_and_blur_and_perimeter_sampling() {
    let w = 160u32;
    let h = 120u32;
    let mut sharp = vec![30u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let idx = ((y * w + x) * 4) as usize;
            sharp[idx + 3] = 255;
            if (40..120).contains(&x) && (24..96).contains(&y) {
                let top = y < 60;
                let left = x < 80;
                let col = match (top, left) {
                    (true, true) => [220, 40, 40],
                    (true, false) => [40, 220, 40],
                    (false, false) => [40, 40, 220],
                    (false, true) => [220, 220, 40],
                };
                sharp[idx] = col[0];
                sharp[idx + 1] = col[1];
                sharp[idx + 2] = col[2];
            } else if y < 24 {
                sharp[idx] = 30;
                sharp[idx + 1] = 60;
                sharp[idx + 2] = 200;
            } else if y >= 96 {
                sharp[idx] = 180;
                sharp[idx + 1] = 90;
                sharp[idx + 2] = 40;
            }
        }
    }
    // Add 2 outlier noise pixels along top/bottom strips to test median filtering.
    sharp[(20 * w as usize + 65) * 4] = 255;
    sharp[(99 * w as usize + 85) * 4 + 2] = 255;

    let quad = [
        Vec2::new(40.0, 24.0),
        Vec2::new(120.0, 24.0),
        Vec2::new(120.0, 96.0),
        Vec2::new(40.0, 96.0),
    ];

    let thumb = rectify_quad_rgba(&sharp, w, h, quad, 32, 32);
    assert_eq!(thumb.len(), 32 * 32 * 4);
    let top_left_px = &thumb[(4 * 32 + 4) * 4..][..3];
    let top_right_px = &thumb[(4 * 32 + 27) * 4..][..3];
    let bot_right_px = &thumb[(27 * 32 + 27) * 4..][..3];
    assert!(top_left_px[0] > 180 && top_left_px[1] < 80);
    assert!(top_right_px[1] > 180 && top_right_px[0] < 80);
    assert!(bot_right_px[2] > 180 && bot_right_px[0] < 80);

    let (top_rgb, bot_rgb) = sample_quad_perimeter_colors(&sharp, w, h, quad, 3.0);
    assert_eq!(top_rgb, [30, 60, 200]);
    assert_eq!(bot_rgb, [180, 90, 40]);

    // Compare sharp vs box-blurred image for blur estimator.
    let mut blurred = sharp.clone();
    for _pass in 0..3 {
        let prev = blurred.clone();
        for y in 2..(h as usize - 2) {
            for x in 2..(w as usize - 2) {
                for ch in 0..3 {
                    let mut sum = 0u32;
                    for dy in 0..=4usize {
                        for dx in 0..=4usize {
                            let ny = y + dy - 2;
                            let nx = x + dx - 2;
                            sum += u32::from(prev[(ny * w as usize + nx) * 4 + ch]);
                        }
                    }
                    #[allow(clippy::cast_possible_truncation)]
                    {
                        blurred[(y * w as usize + x) * 4 + ch] = (sum / 25) as u8;
                    }
                }
            }
        }
    }
    let sharp_sigma = estimate_region_blur_sigma(&sharp, w, h, quad);
    let blur_sigma = estimate_region_blur_sigma(&blurred, w, h, quad);
    assert!((0.4..=6.0).contains(&sharp_sigma));
    assert!((0.4..=6.0).contains(&blur_sigma));
    assert!(
        blur_sigma > sharp_sigma * 2.0,
        "expected blurred sigma ({blur_sigma:.2}) > 2x sharp sigma ({sharp_sigma:.2})"
    );
}

#[test]
fn apply_sign_track_to_script_mask_clip_and_undo_roundtrip() {
    let raw = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1280\nPlayResY: 720\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,5,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 1,0:00:00.00,0:00:05.00,Default,,0,0,0,,{\\pos(200,140)\\clip(160,110,240,170)}SIGN\n";
    let mut script = parse_ass(raw).value;
    let orig_text = script.events().next().expect("ev").text().to_owned();

    let vw = 640u32;
    let vh = 360u32;
    let mut frame_rgba = vec![0u8; (vw * vh * 4) as usize];
    for y in 0..vh {
        for x in 0..vw {
            let idx = ((y * vw + x) * 4) as usize;
            frame_rgba[idx] = 30;
            frame_rgba[idx + 1] = 60;
            frame_rgba[idx + 2] = 200; // ASS BGR => &HC83C1E&
            frame_rgba[idx + 3] = 255;
        }
    }

    let q0 = [
        Vec2::new(80.0, 55.0),
        Vec2::new(120.0, 55.0),
        Vec2::new(120.0, 85.0),
        Vec2::new(80.0, 85.0),
    ];
    let q1 = transform_quad(q0, Vec2::new(10.0, 5.0), 1.2, 0.0);
    let poses = vec![
        TrackedFramePose {
            frame: 0,
            time_ms: 0,
            quad: q0,
            center: Vec2::new(100.0, 70.0),
            scale_x: 1.0,
            scale_y: 1.0,
            rotation_deg: 0.0,
            confidence: FrameConfidence::Tracked(0.95),
        },
        TrackedFramePose {
            frame: 1,
            time_ms: 42,
            quad: q1,
            center: Vec2::new(110.0, 75.0),
            scale_x: 1.2,
            scale_y: 1.2,
            rotation_deg: 0.0,
            confidence: FrameConfidence::Occluded,
        },
        TrackedFramePose {
            frame: 2,
            time_ms: 83,
            quad: q1,
            center: Vec2::new(110.0, 75.0),
            scale_x: 1.2,
            scale_y: 1.2,
            rotation_deg: 0.0,
            confidence: FrameConfidence::Estimated(0.60),
        },
    ];
    let frame_times = vec![(0, 0, 42), (1, 42, 83), (2, 83, 125)];
    let export = SignExportConfig {
        export_text: true,
        export_mask: true,
        mask: SignMaskConfig {
            gradient: false,
            ..SignMaskConfig::default()
        },
        ..SignExportConfig::default()
    };

    let (cmd, report) = apply_sign_track_to_script(
        &script,
        &[0],
        &poses,
        &frame_times,
        Some((&frame_rgba, vw, vh)),
        &export,
    )
    .expect("apply track");

    assert_eq!(report.frames_tracked, 1);
    assert_eq!(report.frames_estimated, 1);
    assert_eq!(report.frames_occluded_skipped, 1);
    assert_eq!(report.mask_lines_emitted, 2);
    assert_eq!(report.lines_emitted, 4);
    assert_eq!(report.perimeter_top_rgb, [30, 60, 200]);

    cmd.apply(&mut script).expect("apply cmd");
    let evs: Vec<_> = script.events().collect();
    assert_eq!(evs.len(), 4);
    assert_eq!(evs[0].layer(), 0);
    assert!(evs[0].text().contains(r"\1c&HC83C1E&"));
    assert!(evs[0].text().contains(r"\p1"));
    assert_eq!(evs[2].start().as_cs(), 8);
    assert_eq!(evs[2].end().as_cs(), 13);
    assert!(
        evs[3].text().contains(r"\pos(220,150)") || evs[3].text().contains(r"\pos(220.00,150.00)")
    );
    assert!(evs[3].text().contains(r"\fscx120"));

    cmd.revert(&mut script).expect("revert cmd");
    let reverted: Vec<_> = script.events().collect();
    assert_eq!(reverted.len(), 1);
    assert_eq!(reverted[0].text(), orig_text);
}

#[test]
fn after_effects_keyframe_data_parse_export_roundtrip_and_apply() {
    let ae_text = "\
Adobe After Effects 8.0 Keyframe Data\n\
\n\
\tUnits Per Second\t23.976\n\
\tSource Width\t1920\n\
\tSource Height\t1080\n\
\tSource Pixel Aspect Ratio\t1\n\
\tComp Pixel Aspect Ratio\t1\n\
\n\
Transform\tAnchor Point\n\
\tFrame\tX pixels\tY pixels\tZ pixels\n\
\t\t0\t0\t0\n\
\n\
Transform\tPosition\n\
\tFrame\tX pixels\tY pixels\tZ pixels\n\
\t0\t960\t540\t0\n\
\t2\t980\t560\t0\n\
\n\
Transform\tScale\n\
\tFrame\tX percent\tY percent\tZ percent\n\
\t0\t100\t100\t100\n\
\t1\t110\t110\t100\n\
\t2\t120\t120\t100\n\
\n\
Transform\tRotation\n\
\tFrame\tdegrees\n\
\t0\t0\n\
\t2\t15\n\
\n\
End of Keyframe Data\n";

    let parsed = parse_motion_data(ae_text, 23.976, 100, 4170).expect("parse AE");
    assert_eq!(parsed.format, MotionDataFormat::AfterEffectsTransform);
    assert_eq!(parsed.source_width, Some(1920));
    assert_eq!(parsed.source_height, Some(1080));
    assert_eq!(parsed.keyframes.len(), 3);
    assert_eq!(parsed.keyframes[0].frame, 100);
    // Frame 1 position interpolated linearly between 0 and 2!
    assert_eq!(parsed.keyframes[1].frame, 101);
    assert!((parsed.keyframes[1].position.x - 970.0).abs() < 1e-6);
    assert!((parsed.keyframes[1].rotation_z - (-7.5)).abs() < 1e-6);
    assert!((parsed.keyframes[2].rotation_z - (-15.0)).abs() < 1e-6);

    let poses: Vec<TrackedFramePose> = parsed
        .keyframes
        .iter()
        .map(|kf| TrackedFramePose {
            frame: kf.frame - 100,
            time_ms: kf.time_ms - 4170,
            quad: [kf.position; 4],
            center: kf.position,
            scale_x: kf.scale_x / 100.0,
            scale_y: kf.scale_y / 100.0,
            rotation_deg: kf.rotation_z,
            confidence: FrameConfidence::Tracked(0.95),
        })
        .collect();
    let exported = export_after_effects_keyframe_data(&poses, 1920, 1080, 23.976);
    let reparsed = parse_motion_data(&exported, 23.976, 0, 0).expect("reparse exported");
    assert_eq!(reparsed.keyframes.len(), 3);
    assert!((reparsed.keyframes[2].position.x - 980.0).abs() < 1e-2);
    assert!((reparsed.keyframes[2].scale_x - 120.0).abs() < 1e-2);
    assert!((reparsed.keyframes[2].rotation_z - (-15.0)).abs() < 1e-2);

    let raw_script = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,{\\pos(960,540)\\clip(m 940 520 l 980 520 980 560 940 560)}AE\n";
    let mut script = parse_ass(raw_script).value;
    let frame_times = vec![(100, 4170, 4212), (101, 4212, 4254), (102, 4254, 4296)];
    let (cmd, emitted) = apply_motion_data_to_script(
        &script,
        &[0],
        &parsed,
        &frame_times,
        &MotionApplyOptions::default(),
    )
    .expect("apply motion");
    assert_eq!(emitted, 3);
    cmd.apply(&mut script).expect("apply");
    let evs: Vec<_> = script.events().collect();
    assert_eq!(evs.len(), 3);
    assert!(evs[2].text().contains(r"\frz-15"));
    assert!(evs[2].text().contains(r"\clip(m "));
    cmd.revert(&mut script).expect("revert");
    assert_eq!(script.events().count(), 1);
}

#[test]
fn mocha_corner_pin_maps_lower_left_0003_and_lower_right_0004_correctly() {
    let mocha_text = "\
Adobe After Effects 9.0 Keyframe Data\n\
\n\
\tUnits Per Second\t24\n\
\tSource Width\t1280\n\
\tSource Height\t720\n\
\n\
Effects\tCorner Pin #1\tUpper Left-0001\n\
\tFrame\tX pixels\tY pixels\n\
\t0\t100\t100\n\
\t1\t110\t108\n\
\n\
Effects\tCorner Pin #1\tUpper Right-0002\n\
\tFrame\tX pixels\tY pixels\n\
\t0\t300\t100\n\
\t1\t290\t112\n\
\n\
Effects\tCorner Pin #1\tLower Left-0003\n\
\tFrame\tX pixels\tY pixels\n\
\t0\t100\t200\n\
\t1\t95\t210\n\
\n\
Effects\tCorner Pin #1\tLower Right-0004\n\
\tFrame\tX pixels\tY pixels\n\
\t0\t300\t200\n\
\t1\t310\t220\n\
\n\
End of Keyframe Data\n";

    let parsed = parse_motion_data(mocha_text, 24.0, 0, 0).expect("parse Mocha");
    assert_eq!(parsed.format, MotionDataFormat::MochaCornerPin);
    let q1 = parsed.keyframes[1].corner_quad.expect("corner_quad");
    // [TL=0001, TR=0002, BR=0004, BL=0003]
    assert_eq!(q1[0], Vec2::new(110.0, 108.0));
    assert_eq!(q1[1], Vec2::new(290.0, 112.0));
    assert_eq!(q1[2], Vec2::new(310.0, 220.0)); // Lower Right (0004) MUST be index 2!
    assert_eq!(q1[3], Vec2::new(95.0, 210.0)); // Lower Left (0003) MUST be index 3!

    let raw_script = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1280\nPlayResY: 720\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,MOCHA\n";
    let mut script = parse_ass(raw_script).value;
    let frame_times = vec![(0, 0, 42), (1, 42, 83)];
    let (cmd, count) = apply_motion_data_to_script(
        &script,
        &[0],
        &parsed,
        &frame_times,
        &MotionApplyOptions::default(),
    )
    .expect("apply mocha");
    assert_eq!(count, 2);
    cmd.apply(&mut script).expect("apply");
    let evs: Vec<_> = script.events().collect();
    assert!(evs[1].text().contains(r"\org("));
    assert!(evs[1].text().contains(r"\frx") || evs[1].text().contains(r"\fry"));
    cmd.revert(&mut script).expect("revert");
    assert_eq!(script.events().count(), 1);
}

#[test]
fn w14_sign_tracker_nan_config_unsorted_times_and_extradata_export() {
    let cfg = SignTrackConfig {
        search_radius_px: Some(f32::NAN),
        velocity_weight: f32::INFINITY,
        ..SignTrackConfig::default()
    };
    let anchor = [
        Vec2::new(60.0, 40.0),
        Vec2::new(140.0, 40.0),
        Vec2::new(140.0, 100.0),
        Vec2::new(60.0, 100.0),
    ];
    let frame0 = render_textured_sign(200, 140, anchor, 1.0, false);
    let mut sess = SignTrackerSession::new(0, anchor, &frame0, 200, 140, cfg).expect("anchor");
    let pose0 = TrackedFramePose {
        frame: 0,
        time_ms: 0,
        quad: anchor,
        center: Vec2::new(100.0, 70.0),
        scale_x: 1.0,
        scale_y: 1.0,
        rotation_deg: 0.0,
        confidence: FrameConfidence::Tracked(1.0),
    };
    let pose1 = sess.track_step(1, 42, &frame0, 200, 140);
    assert!(
        pose1
            .quad
            .iter()
            .all(|p| p.x.is_finite() && p.y.is_finite())
    );

    let mut script = parse_ass(
        "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,{=9}{\\fnTiếng Việt}SIGN\n",
    )
    .value;
    // Unsorted frame_times_ms must still find exact frame window via linear fallback.
    let unsorted_times = vec![(1, 42, 83), (0, 0, 42)];
    let (cmd, report) = apply_sign_track_to_script(
        &script,
        &[0],
        &[pose0, pose1],
        &unsorted_times,
        Some((&frame0, 200, 140)),
        &SignExportConfig::default(),
    )
    .expect("export");
    assert_eq!(report.lines_emitted, 2);
    cmd.apply(&mut script).expect("apply");
    let ev = script.events().next().expect("ev");
    assert_eq!(ev.start().as_cs(), 0);
    assert_eq!(ev.end().as_cs(), 4);
    assert!(ev.text().starts_with("{=9}"), "got {}", ev.text());
    assert!(ev.text().contains(r"\fnTiếng Việt"), "got {}", ev.text());
}

#[test]
fn w14_p0_21_sign_tracker_rejects_oversized_emission_product_without_oom() {
    let mut script = ass_core::ScriptFile::new_default();
    let ev_sec = script.ensure_events_section_mut();
    for _ in 0..501 {
        ev_sec.push_event(ass_core::AssEvent::dialogue(
            ass_core::AssTime::ZERO,
            ass_core::AssTime::from_cs(100),
            "SIGN",
        ));
    }
    let rows: Vec<usize> = (0..501).collect();
    let anchor = [
        Vec2::new(10.0, 10.0),
        Vec2::new(50.0, 10.0),
        Vec2::new(50.0, 30.0),
        Vec2::new(10.0, 30.0),
    ];
    let pose = TrackedFramePose {
        frame: 0,
        time_ms: 0,
        quad: anchor,
        center: Vec2::new(30.0, 20.0),
        scale_x: 1.0,
        scale_y: 1.0,
        rotation_deg: 0.0,
        confidence: FrameConfidence::Tracked(1.0),
    };
    let poses = vec![pose; 1_001];
    let err = apply_sign_track_to_script(
        &script,
        &rows,
        &poses,
        &[],
        None,
        &SignExportConfig::default(),
    )
    .expect_err("501 * 1001 > 500_000 must fail cleanly");
    assert!(err.contains("500000"), "{err}");
}

#[test]
fn w14_p1_82_sign_tracker_fr_alias() {
    // 1) Sign tracker affine export preserves `\fr45` + `+10°` => `\frz55` (and strips old `\fr45`).
    let mut script = parse_ass(
        "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,{\\pos(960,540)\\fr45\\fscx150}Hi\n",
    )
    .value;
    let anchor = [
        Vec2::new(860.0, 490.0),
        Vec2::new(1060.0, 490.0),
        Vec2::new(1060.0, 590.0),
        Vec2::new(860.0, 590.0),
    ];
    let p0 = TrackedFramePose {
        frame: 0,
        time_ms: 0,
        quad: anchor,
        center: Vec2::new(960.0, 540.0),
        scale_x: 1.0,
        scale_y: 1.0,
        rotation_deg: 0.0,
        confidence: FrameConfidence::Tracked(1.0),
    };
    let p1 = TrackedFramePose {
        frame: 1,
        time_ms: 42,
        quad: anchor,
        center: Vec2::new(960.0, 540.0),
        scale_x: 1.0,
        scale_y: 1.0,
        rotation_deg: 10.0,
        confidence: FrameConfidence::Tracked(1.0),
    };
    let (cmd, _) = apply_sign_track_to_script(
        &script,
        &[0],
        &[p0, p1],
        &[(0, 0, 42), (1, 42, 84)],
        None,
        &SignExportConfig {
            export_text: true,
            export_mask: false,
            ..SignExportConfig::default()
        },
    )
    .expect("apply sign track");
    cmd.apply(&mut script).expect("apply");
    let evs: Vec<_> = script.events().collect();
    assert_eq!(evs.len(), 2);
    assert!(evs[1].text().contains(r"\frz55"), "got {}", evs[1].text());
    assert!(!evs[1].text().contains(r"\fr45"), "got {}", evs[1].text());
}

#[test]
fn w14_p1_82_motion_8dof_composes_existing_tags() {
    // 2) Motion data Corner Pin (8-DOF) with relative_to_first_keyframe composes `\fscx150`, `\fscy120`, `\fr45`.
    let mocha_text = "\
Adobe After Effects 9.0 Keyframe Data\n\
\tUnits Per Second\t24\n\
\tSource Width\t1920\n\
\tSource Height\t1080\n\
Effects\tCorner Pin #1\tUpper Left-0001\n\
\tFrame\tX pixels\tY pixels\n\
\t0\t860\t490\n\
\t1\t840\t470\n\
Effects\tCorner Pin #1\tUpper Right-0002\n\
\tFrame\tX pixels\tY pixels\n\
\t0\t1060\t490\n\
\t1\t1080\t475\n\
Effects\tCorner Pin #1\tLower Left-0003\n\
\tFrame\tX pixels\tY pixels\n\
\t0\t860\t590\n\
\t1\t850\t600\n\
Effects\tCorner Pin #1\tLower Right-0004\n\
\tFrame\tX pixels\tY pixels\n\
\t0\t1060\t590\n\
\t1\t1090\t610\n\
End of Keyframe Data\n";
    let parsed = parse_motion_data(mocha_text, 24.0, 1920, 1080).expect("parse mocha");
    let mut sp = parse_ass(
        "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,{\\pos(960,540)\\fscx150\\fscy120\\fr45}Hi\n",
    )
    .value;
    let (mcmd, _) = apply_motion_data_to_script(
        &sp,
        &[0],
        &parsed,
        &[(0, 0, 42), (1, 42, 84)],
        &MotionApplyOptions {
            relative_to_first_keyframe: true,
            ..MotionApplyOptions::default()
        },
    )
    .expect("apply motion persp");
    mcmd.apply(&mut sp).expect("apply");
    let mevs: Vec<_> = sp.events().collect();
    assert!(
        mevs[0].text().contains(r"\fscx150.00"),
        "got {}",
        mevs[0].text()
    );
    assert!(
        mevs[0].text().contains(r"\fscy120.00"),
        "got {}",
        mevs[0].text()
    );
    assert!(
        mevs[0].text().contains(r"\frz45.00"),
        "got {}",
        mevs[0].text()
    );
}

#[test]
fn w14_p2_165_sign_tracker_clip_and_mask_clamp_non_finite_coords() {
    let mut script = parse_ass(
        "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,{\\clip(0,0,10,10)}Hi\n",
    )
    .value;
    let huge_quad = [
        Vec2::new(f64::NAN, -1e20),
        Vec2::new(1e20, 0.0),
        Vec2::new(1e20, 1e20),
        Vec2::new(0.0, 1e20),
    ];
    let p = TrackedFramePose {
        frame: 0,
        time_ms: 0,
        quad: huge_quad,
        center: Vec2::new(0.0, 0.0),
        scale_x: 1.0,
        scale_y: 1.0,
        rotation_deg: 0.0,
        confidence: FrameConfidence::Tracked(1.0),
    };
    let (cmd, _) = apply_sign_track_to_script(
        &script,
        &[0],
        &[p],
        &[(0, 0, 42)],
        None,
        &SignExportConfig {
            export_text: true,
            export_mask: true,
            track_clip_tags: true,
            ..SignExportConfig::default()
        },
    )
    .expect("clamped sign export");
    cmd.apply(&mut script).expect("apply");
    let mask_ev = script.events().next().expect("mask");
    assert!(
        !mask_ev.text().contains("2147483647"),
        "got {}",
        mask_ev.text()
    );
}

#[test]
fn h08_06_try_correct_frame_quad_validates_bowtie_and_preserves_anchor_metrics() {
    let w = 240u32;
    let h = 180u32;
    let q0 = [
        Vec2::new(70.0, 60.0),
        Vec2::new(130.0, 60.0),
        Vec2::new(130.0, 96.0),
        Vec2::new(70.0, 96.0),
    ];
    let f0 = render_textured_sign(w, h, q0, 1.0, false);
    let mut tracker =
        SignTrackerSession::new(0, q0, &f0, w, h, SignTrackConfig::default()).expect("init");
    assert_eq!(tracker.anchor_quad(), q0);

    // Bowtie / self-intersecting quad must fail cleanly without corrupting session.
    let bowtie = [q0[0], q0[2], q0[1], q0[3]];
    assert!(
        tracker
            .try_correct_frame_quad(1, bowtie, &f0, w, h)
            .is_err(),
        "bowtie quad must be rejected"
    );
    // Collinear / flat quad must also fail.
    let flat = [
        Vec2::new(40.0, 40.0),
        Vec2::new(80.0, 40.0),
        Vec2::new(100.0, 40.0),
        Vec2::new(60.0, 40.0),
    ];
    assert!(
        tracker.try_correct_frame_quad(1, flat, &f0, w, h).is_err(),
        "collinear quad must be rejected"
    );

    // Valid rotated + scaled quad must return metrics relative to initial anchor `q0`,
    // keep `anchor_quad()` anchored at `q0`, and propagate accumulated angle to later frames.
    let q2 = transform_quad(q0, Vec2::new(20.0, 10.0), 1.5, 30.0);
    let f2 = render_textured_sign(w, h, q2, 1.0, false);
    let (sx, sy, rot) = tracker
        .try_correct_frame_quad(2, q2, &f2, w, h)
        .expect("valid rotated quad re-anchor");
    assert!((sx - 1.5).abs() < 1e-3, "scale_x={sx}");
    assert!((sy - 1.5).abs() < 1e-3, "scale_y={sy}");
    assert!((rot - 30.0).abs() < 1e-3, "rotation_deg={rot}");
    assert_eq!(tracker.anchor_quad(), q0);

    let f3 = render_textured_sign(w, h, q2, 1.0, false);
    let pose3 = tracker.track_step(3, 125, &f3, w, h);
    assert!(
        (pose3.rotation_deg - 30.0).abs() < 1.5 && (pose3.scale_x - 1.5).abs() < 0.05,
        "post-reanchor track_step must retain cumulative pose relative to q0: {pose3:?}"
    );
}

#[test]
fn h04_03_fallback_pts_ending_in_5_to_9ms_truncates_to_ass_centisecond() {
    let mut script = parse_ass(
        "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,{\\pos(960,540)}SIGN\n",
    )
    .value;
    let anchor = [
        Vec2::new(860.0, 490.0),
        Vec2::new(1060.0, 490.0),
        Vec2::new(1060.0, 590.0),
        Vec2::new(860.0, 590.0),
    ];
    let p_25 = TrackedFramePose {
        frame: 25,
        time_ms: 1045,
        quad: anchor,
        center: Vec2::new(960.0, 540.0),
        scale_x: 1.0,
        scale_y: 1.0,
        rotation_deg: 0.0,
        confidence: FrameConfidence::Tracked(1.0),
    };
    let (cmd, _) = apply_sign_track_to_script(
        &script,
        &[0],
        &[p_25],
        &[],
        None,
        &SignExportConfig {
            export_text: true,
            export_mask: false,
            default_frame_dur_ms: 42,
            ..SignExportConfig::default()
        },
    )
    .expect("export fallback pts");
    cmd.apply(&mut script).expect("apply");
    let ev = script.events().next().expect("ev");
    // 1045 ms falls in ASS centisecond 104 (1040..1050 ms), never 105!
    assert_eq!(ev.start().as_cs(), 104);
    assert_eq!(ev.end().as_cs(), 108);
}
