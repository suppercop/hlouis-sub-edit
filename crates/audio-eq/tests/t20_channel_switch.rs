use audio_eq::{AudioEqProcessor, EqPreset, GraphicEq};

#[test]
fn t20_channel_count_switch_resets_states_matching_fresh_eq() {
    let sr = 48_000;

    // 1. Settled EQ that processes a loud 6-channel (5.1) block.
    let mut eq = GraphicEq::new(sr, 6);
    eq.apply_preset(EqPreset::ThxCinema);
    eq.set_enabled(true);
    let mut loud_6ch = vec![0.0f32; 2048 * 6];
    for frame in 0..2048 {
        let s = (frame as f32 * 0.07).sin() * 0.8;
        for ch in 0..6 {
            loud_6ch[frame * 6 + ch] = s * (1.0 - 0.1 * ch as f32);
        }
    }
    eq.process(&mut loud_6ch, 6, sr);

    // 2. Fresh EQ with identical settled steady-state coefficients (ramped on silence -> 0 delay lines).
    let mut fresh = GraphicEq::new(sr, 2);
    fresh.apply_preset(EqPreset::ThxCinema);
    fresh.set_enabled(true);
    let mut silence_settle = vec![0.0f32; 2048 * 2];
    fresh.process(&mut silence_settle, 2, sr);

    // 3. Switch `eq` from 6 channels to 2 channels at the same sample rate.
    let input_2ch: Vec<f32> = (0..128)
        .flat_map(|i| {
            let l = (i as f32 * 0.11).sin() * 0.3;
            let r = (i as f32 * 0.17).cos() * 0.25;
            [l, r]
        })
        .collect();
    let mut out_switched = input_2ch.clone();
    let mut out_fresh = input_2ch;

    eq.process(&mut out_switched, 2, sr);
    fresh.process(&mut out_fresh, 2, sr);

    assert_eq!(
        &out_switched[0..2],
        &out_fresh[0..2],
        "first stereo output frame after 6->2 channel switch must match a fresh EQ"
    );
    assert_eq!(
        out_switched, out_fresh,
        "entire stereo block after 6->2 channel switch must match a fresh EQ"
    );

    // 4. Also verify 2 -> 1 (mono) switch resets delay lines cleanly.
    let mut fresh_mono = GraphicEq::new(sr, 1);
    fresh_mono.apply_preset(EqPreset::ThxCinema);
    fresh_mono.set_enabled(true);
    let mut silence_mono = vec![0.0f32; 2048];
    fresh_mono.process(&mut silence_mono, 1, sr);

    let mut out_mono_switched = vec![0.0f32; 64];
    let mut out_mono_fresh = vec![0.0f32; 64];
    eq.process(&mut out_mono_switched, 1, sr);
    fresh_mono.process(&mut out_mono_fresh, 1, sr);
    assert_eq!(
        out_mono_switched[0], out_mono_fresh[0],
        "first mono sample after 2->1 switch must match a fresh EQ"
    );
}
