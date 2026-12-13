use scene_detect::{SceneDetectConfig, SceneDetector};

#[test]
fn dark_cut_short_shots_and_flashes_agree_across_luma_feeds() {
    // A low-contrast cut with only half of the blocks changed, then two shots
    // held three frames each. Short jumps that return to the anchor are flashes.
    let values = [
        (26, 9),
        (70, 3),
        (170, 3),
        (50, 6),
        (240, 1),
        (50, 6),
        (240, 2),
        (50, 6),
    ];
    let mut y8 = SceneDetector::new(SceneDetectConfig::hybrid());
    let mut y10 = SceneDetector::new(SceneDetectConfig::hybrid());
    let mut scaled = SceneDetector::new(SceneDetectConfig::hybrid());
    let mut emitted = Vec::new();
    for (value, count) in values {
        let mut plane = [26_u8; 64 * 64];
        plane[..32 * 64].fill(value);
        let hd = plane.map(|v| u16::from(v) << 2);
        let mut small = [26_u8; 16 * 16];
        small[..8 * 16].fill(value);
        for _ in 0..count {
            let m = y8.push_frame(&plane, 64, 64, 64).unwrap();
            let n = y10.push_frame_u16(&hd, 64, 64, 64, 10).unwrap();
            let q = scaled.push_downscaled_frame(&small, 16, 16, 16).unwrap();
            assert_eq!(m.confirmed_keyframe, n.confirmed_keyframe);
            assert_eq!(m.confirmed_keyframe, q.confirmed_keyframe);
            emitted.extend(m.confirmed_keyframe);
        }
    }
    assert_eq!(emitted, [0, 9, 12, 15]);
    assert_eq!(y8.finish(), emitted);
    assert_eq!(y10.finish(), emitted);
    assert_eq!(scaled.finish(), emitted);
}

#[test]
fn repeated_motion_and_fades_do_not_trigger_on_the_last_step() {
    let mut d = SceneDetector::new(SceneDetectConfig::hybrid());
    for steps in [8, 9] {
        d.reset();
        for i in 0_u8..30 {
            let luma = 20 + i.saturating_sub(9).min(steps) * 20;
            d.push_downscaled_frame(&[luma; 64 * 32], 64, 32, 64)
                .unwrap();
        }
        assert_eq!(d.finish(), [0], "fade with {steps} steps");

        d.reset();
        // A high-contrast pan with each cel held twice (alternating large and zero SAD).
        for i in 0..28_usize {
            let offset = (i / 2).saturating_sub(3).min(usize::from(steps)) * 8;
            let frame: [u8; 64 * 32] =
                std::array::from_fn(|p| if (p % 64 + offset) % 32 < 16 { 224 } else { 16 });
            d.push_downscaled_frame(&frame, 64, 32, 64).unwrap();
        }
        assert_eq!(d.finish(), [0], "pan with {steps} steps");
    }
}

#[test]
fn hard_cut_wins_over_a_weak_lead_in_and_keeps_its_first_moving_frame() {
    // A quiet cel with a modest lighting change at f8, then a real cut at f9.
    // Re-evaluate f9 even though the earlier candidate is awaiting a decision.
    // The next short shot at f12 starts with rapid motion, not a second cut.
    let mut d = SceneDetector::new(SceneDetectConfig::hybrid());
    let mut marks = Vec::new();
    for (luma, len) in [(26, 8), (47, 1), (108, 3), (212, 1), (156, 5)] {
        for _ in 0..len {
            let frame = d
                .push_downscaled_frame(&[luma; 32 * 32], 32, 32, 32)
                .unwrap();
            marks.extend(frame.confirmed_keyframe);
        }
    }
    assert_eq!(marks, [0, 9, 12]);
    assert_eq!(d.finish(), marks);
}

#[test]
fn bright_flash_returning_to_a_slightly_changed_background_is_not_a_cut() {
    let mut d = SceneDetector::new(SceneDetectConfig::hybrid());
    for (luma, len) in [(32, 8), (212, 1), (48, 7), (200, 2), (25, 7)] {
        for _ in 0..len {
            d.push_downscaled_frame(&[luma; 32 * 32], 32, 32, 32)
                .unwrap();
        }
    }
    assert_eq!(d.finish(), [0]);
}

#[test]
fn strong_cut_out_of_action_is_not_mistaken_for_another_cel() {
    // The previous cel accounts for about 55% of each jump. On a held
    // background that is too close for a dim candidate but not a hard cut.
    for (cel, last, expected) in [(85, 123, &[0, 8][..]), (78, 104, &[0][..])] {
        let mut d = SceneDetector::new(SceneDetectConfig::hybrid());
        for (luma, len) in [(64, 6), (cel, 2), (last, 5)] {
            for _ in 0..len {
                d.push_downscaled_frame(&[luma; 32 * 32], 32, 32, 32)
                    .unwrap();
            }
        }
        assert_eq!(d.finish(), expected);
    }
}

#[test]
fn established_cut_can_lead_a_pan_without_relaxing_dim_changes() {
    // Half the blocks change. The new shot moves by half the initial jump on
    // the next frame; the dim case still needs a quiet successor.
    for (first, expected) in [(112, &[0, 8][..]), (72, &[0][..])] {
        let mut d = SceneDetector::new(SceneDetectConfig::hybrid());
        for (luma, len) in [(32, 8), (first, 1), (first + (first - 32) / 2, 6)] {
            let mut y = [32; 32 * 32];
            y[..16 * 32].fill(luma);
            for _ in 0..len {
                d.push_downscaled_frame(&y, 32, 32, 32).unwrap();
            }
        }
        assert_eq!(d.finish(), expected);
    }
}
