use scene_detect::{SceneDetectConfig, SceneDetectError, SceneDetector};

fn solid(w: usize, h: usize, val: u8) -> Vec<u8> {
    vec![val; w * h]
}

#[test]
fn t22_seek_back_to_zero_preserves_keyframe_zero() {
    let w = 16;
    let h = 16;
    let dark = solid(w, h, 20);
    let bright = solid(w, h, 220);

    let mut det = SceneDetector::new(SceneDetectConfig {
        quarter_res: false,
        min_scene_len: 5,
        suppress_flashes: false,
        ..SceneDetectConfig::default()
    });

    // Establish keyframe 0 and a scene cut at frame 10.
    for idx in 0..10 {
        det.push_frame_at(idx, &dark, w, h, w).expect("dark");
    }
    det.push_frame_at(10, &bright, w, h, w).expect("cut at 10");
    assert_eq!(det.keyframes(), &[0, 10]);

    // Seek back to frame 0: keyframe 0 must NOT be dropped.
    det.push_frame_at(0, &dark, w, h, w).expect("seek to 0");
    assert_eq!(
        det.keyframes(),
        &[0],
        "seeking back to frame 0 must preserve keyframe 0"
    );
}

#[test]
fn t22_seek_before_last_keyframe_restores_nearest_kept_keyframe() {
    let w = 16;
    let h = 16;
    let dark = solid(w, h, 20);
    let bright = solid(w, h, 220);

    let mut det = SceneDetector::new(SceneDetectConfig {
        quarter_res: false,
        min_scene_len: 10,
        suppress_flashes: false,
        ..SceneDetectConfig::default()
    });

    // Keyframes at 0 and 30.
    for idx in 0..30 {
        det.push_frame_at(idx, &dark, w, h, w).expect("dark");
    }
    det.push_frame_at(30, &bright, w, h, w).expect("cut at 30");
    assert_eq!(det.keyframes(), &[0, 30]);

    // Seek back to frame 25 (< last_keyframe 30). Nearest kept keyframe is 0, NOT 25.
    // A real scene cut at frame 27 (27 - 0 = 27 >= min_scene_len 10) must NOT be swallowed.
    det.push_frame_at(25, &dark, w, h, w).expect("seek 25");
    det.push_frame_at(26, &dark, w, h, w).expect("frame 26");
    let m27 = det.push_frame_at(27, &bright, w, h, w).expect("cut 27");
    assert_eq!(
        m27.confirmed_keyframe,
        Some(27),
        "cut at frame 27 must not be swallowed after seeking to 25"
    );
    assert_eq!(det.keyframes(), &[0, 27]);
}

#[test]
fn t22_downscaled_before_full_frame_locks_src_dimensions() {
    let mut det = SceneDetector::new(SceneDetectConfig {
        quarter_res: true,
        suppress_flashes: false,
        ..SceneDetectConfig::default()
    });

    // First push a pre-downscaled 4x4 frame (work_w=4, work_h=4).
    let ds = solid(4, 4, 40);
    det.push_downscaled_frame(&ds, 4, 4, 4)
        .expect("downscaled 4x4");

    // Next push a full-res 16x16 frame (16.div_ceil(4) == 4 -> matches work_w/work_h).
    // This must lock src_w=16, src_h=16.
    let f16 = solid(16, 16, 40);
    det.push_frame(&f16, 16, 16, 16).expect("full 16x16");

    // Subsequent full-res 15x15 frame also has 15.div_ceil(4) == 4, but differs from locked 16x16.
    let f15 = solid(15, 15, 40);
    let err = det
        .push_frame(&f15, 15, 15, 15)
        .expect_err("15x15 must fail with DimensionMismatch after 16x16 locked src_w/src_h");
    assert_eq!(
        err,
        SceneDetectError::DimensionMismatch {
            expected_w: 16,
            expected_h: 16,
            actual_w: 15,
            actual_h: 15,
        }
    );
}
