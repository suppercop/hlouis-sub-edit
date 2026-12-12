use video_geometry::{AspectRatioMode, Rotation, VideoDisplayState};
use visual_tools::Vec2;

#[test]
fn t22_to_visual_coord_transform_uses_rotated_dims_for_90_and_270() {
    for rot in [Rotation::Deg90, Rotation::Deg270] {
        let mut st = VideoDisplayState::new(1920.0, 1080.0, 1080.0, 1920.0);
        st.rotation = rot;
        st.zoom = 0.5;

        let rect = st.layout().video_rect;
        // Rotated 1920x1080 at 50% zoom -> 540x960 display rect.
        assert!((rect.w - 540.0).abs() < 1e-6);
        assert!((rect.h - 960.0).abs() < 1e-6);

        let ct = st.to_visual_coord_transform(1080.0, 1920.0);

        // Display video dimensions and zoom must reflect the 90/270-degree rotated geometry,
        // NOT divide rect.w (540) by unrotated vw (1920).
        assert!(
            (ct.video_w - 1080.0).abs() < 1e-6 && (ct.video_h - 1920.0).abs() < 1e-6,
            "rot={rot:?}: expected rotated video dims 1080x1920, got {}x{}",
            ct.video_w,
            ct.video_h
        );
        assert!(
            (ct.zoom - 0.5).abs() < 1e-6 && (ct.zoom_y - 0.5).abs() < 1e-6,
            "rot={rot:?}: expected isotropic zoom 0.5x0.5, got {}x{}",
            ct.zoom,
            ct.zoom_y
        );

        // Bottom-right corner of rect maps to (1080, 1920) in rotated video & script space.
        let br = Vec2::new(rect.x + rect.w, rect.y + rect.h);
        let vid_br = ct.screen_to_video(br);
        assert!((vid_br.x - 1080.0).abs() < 1e-6);
        assert!((vid_br.y - 1920.0).abs() < 1e-6);

        let scr_br = ct.script_to_screen(Vec2::new(1080.0, 1920.0));
        assert!((scr_br.x - br.x).abs() < 1e-6);
        assert!((scr_br.y - br.y).abs() < 1e-6);
    }

    // Non-1:1 SAR with 90-degree rotation: SAR applies to the rotated vertical axis.
    let mut st_sar = VideoDisplayState::new(1920.0, 1080.0, 1080.0, 2880.0).with_sar(1.5, 1.0);
    st_sar.rotation = Rotation::Deg90;
    st_sar.zoom = 1.0;
    let ct_sar = st_sar.to_visual_coord_transform(1080.0, 1920.0);
    assert!((ct_sar.zoom - 1.0).abs() < 1e-6);
    assert!((ct_sar.zoom_y - 1.5).abs() < 1e-6);

    // Non-edge case (Deg0, Default/4:3) stays identical.
    let mut st0 = VideoDisplayState::new(1920.0, 1080.0, 1280.0, 720.0);
    st0.aspect_mode = AspectRatioMode::Fullscreen4x3;
    st0.zoom = 0.5;
    let ct0 = st0.to_visual_coord_transform(1920.0, 1080.0);
    assert!((ct0.video_w - 1920.0).abs() < 1e-6);
    assert!((ct0.video_h - 1080.0).abs() < 1e-6);
    assert!((ct0.zoom - (st0.layout().video_rect.w / 1920.0)).abs() < 1e-6);
    assert!((ct0.zoom_y - 0.5).abs() < 1e-6);
}

#[test]
fn t22_to_visual_coord_transform_mirrors_axes_when_flipped() {
    for rot in [Rotation::Deg0, Rotation::Deg90, Rotation::Deg270] {
        for (flip_h, flip_v) in [(true, false), (false, true), (true, true)] {
            let mut st = VideoDisplayState::new(1920.0, 1080.0, 1920.0, 1920.0);
            st.rotation = rot;
            st.zoom = 0.5;
            st.flip_h = flip_h;
            st.flip_v = flip_v;

            let (exp_w, exp_h) = match rot {
                Rotation::Deg0 | Rotation::Deg180 => (1920.0, 1080.0),
                Rotation::Deg90 | Rotation::Deg270 => (1080.0, 1920.0),
            };
            let rect = st.layout().video_rect;
            let ct = st.to_visual_coord_transform(exp_w, exp_h);

            // Top-left of screen video rect maps to mirrored corner in video/script space.
            let tl_screen = Vec2::new(rect.x, rect.y);
            let tl_vid = ct.screen_to_video(tl_screen);
            let expected_x = if flip_h { exp_w } else { 0.0 };
            let expected_y = if flip_v { exp_h } else { 0.0 };
            assert!(
                (tl_vid.x - expected_x).abs() < 1e-6 && (tl_vid.y - expected_y).abs() < 1e-6,
                "rot={rot:?} fh={flip_h} fv={flip_v}: got {tl_vid:?} expected ({expected_x}, {expected_y})"
            );

            // Round-trip script <-> screen on an asymmetric interior point.
            let pt = Vec2::new(exp_w * 0.25, exp_h * 0.3);
            let scr = ct.script_to_screen(pt);
            let back = ct.screen_to_script(scr);
            assert!((back.x - pt.x).abs() < 1e-6 && (back.y - pt.y).abs() < 1e-6);
            let expected_scr_x = rect.x + rect.w * if flip_h { 0.75 } else { 0.25 };
            let expected_scr_y = rect.y + rect.h * if flip_v { 0.7 } else { 0.3 };
            assert!((scr.x - expected_scr_x).abs() < 1e-6);
            assert!((scr.y - expected_scr_y).abs() < 1e-6);
        }
    }
}
