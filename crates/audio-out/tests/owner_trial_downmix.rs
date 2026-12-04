//! Owner trial acceptance tests for multichannel audio downmix, loudness parity with Aegisub's
//! `FFmpeg` `libswresample` path, spatial-OFF WASAPI fallback, and play-start determinism.

use audio_cache::{AudioCache, AudioCacheConfig};
use audio_out::{
    ChannelLayout, ChannelMixer, DownmixLevels, LayoutPcmSource, OfflineRenderer, PcmSource,
    SpatialAudioDecision, negotiate_endpoint_layout, select_spatial_bed_with_dynamic_count,
    stereo_downmix_norm,
};
use std::f32::consts::FRAC_1_SQRT_2;
use std::sync::Arc;

const MASK_STEREO: u32 = 0x0000_0003;
const MASK_5POINT1_BACK: u64 = 0x0000_003F;
const MASK_5POINT1_SIDE: u64 = 0x0000_060F;
const MASK_7POINT1: u64 = 0x0000_063F;
const SPATIAL_MASK_7POINT1: u32 =
    (1 << 1) | (1 << 2) | (1 << 3) | (1 << 4) | (1 << 5) | (1 << 6) | (1 << 7) | (1 << 8);

fn build_multichannel_sines(
    sr: u32,
    channels: u16,
    frames: usize,
    amp: f64,
) -> Arc<AudioCache<f32>> {
    let cfg = AudioCacheConfig::new(sr, channels, frames as u64, 64 << 20);
    let cache = AudioCache::<f32>::new(cfg).expect("audio cache");
    let ch = usize::from(channels);
    let bf = cache.config().block_frames;
    let freqs = [180.0f64, 290.0, 410.0, 55.0, 530.0, 670.0, 790.0, 910.0];
    for b in 0..frames.div_ceil(bf) {
        let n = bf.min(frames - b * bf);
        let mut data = vec![0.0f32; n * ch];
        for i in 0..n {
            let t = (b * bf + i) as f64 / f64::from(sr);
            for (c, &freq) in freqs.iter().enumerate().take(ch) {
                #[allow(clippy::cast_possible_truncation)]
                {
                    data[i * ch + c] = (amp * (2.0 * std::f64::consts::PI * freq * t).sin()) as f32;
                }
            }
        }
        cache.put_block(b, data.into_boxed_slice()).expect("put");
    }
    Arc::new(cache)
}

#[test]
fn owner_trial_w6_51_downmix_balance_loudness_and_no_silence() {
    const SR: u32 = 48_000;
    const FRAMES: usize = 48_000 / 2;
    const AMP: f64 = 0.25;

    for (name, mask, channels, expected_layout, surround_count) in [
        (
            "eac3_51_side",
            MASK_5POINT1_SIDE,
            6u16,
            ChannelLayout::Layout5Point1Side,
            2.0f32,
        ),
        (
            "ac3_51_back",
            MASK_5POINT1_BACK,
            6u16,
            ChannelLayout::Layout5Point1,
            2.0f32,
        ),
        (
            "aac_51_default",
            0u64,
            6u16,
            ChannelLayout::Layout5Point1Side,
            2.0f32,
        ),
        (
            "surround_71",
            MASK_7POINT1,
            8u16,
            ChannelLayout::Layout7Point1,
            3.0f32,
        ),
    ] {
        let layout = ChannelLayout::from_ffmpeg_mask(mask, channels);
        assert_eq!(layout, expected_layout, "{name}");

        let cache = build_multichannel_sines(SR, channels, FRAMES, AMP);
        let src: Arc<dyn PcmSource> = Arc::new(LayoutPcmSource::new(cache, layout));
        let dev_layout = negotiate_endpoint_layout(2, Some(MASK_STEREO));
        assert_eq!(dev_layout, ChannelLayout::Stereo);

        let mut renderer =
            OfflineRenderer::new_with_layouts(src, SR, 2, layout, dev_layout).expect("renderer");
        renderer.play(0, FRAMES as u64);

        let mut out = Vec::with_capacity(FRAMES * 2);
        let mut buf = vec![0.0f32; 480 * 2];
        for _ in 0..(FRAMES / 480) {
            renderer.render(&mut buf);
            out.extend_from_slice(&buf);
        }

        let (mut left_sq, mut right_sq) = (0.0f64, 0.0f64);
        let (mut nz_left, mut nz_right) = (0usize, 0usize);
        let mut peak = 0.0f32;
        for &[l, r] in out.as_chunks::<2>().0 {
            if l != 0.0 {
                nz_left += 1;
            }
            if r != 0.0 {
                nz_right += 1;
            }
            peak = peak.max(l.abs()).max(r.abs());
            left_sq += f64::from(l) * f64::from(l);
            right_sq += f64::from(r) * f64::from(r);
        }
        assert!(
            nz_left > FRAMES * 9 / 10,
            "{name}: left channel silent ({nz_left})"
        );
        assert!(
            nz_right > FRAMES * 9 / 10,
            "{name}: right channel silent ({nz_right})"
        );
        assert!(peak <= 1.0, "{name}: clipped at {peak}");

        let rms_left = (left_sq / FRAMES as f64).sqrt();
        let rms_right = (right_sq / FRAMES as f64).sqrt();
        let lr_db = 20.0 * (rms_left / rms_right).log10().abs();
        assert!(lr_db < 0.05, "{name}: L-R imbalance {lr_db:.3} dB");

        let mixer = ChannelMixer::new(layout, ChannelLayout::Stereo);
        let norm = 1.0 / (1.0 + surround_count * FRAC_1_SQRT_2);
        assert!((mixer.coeff(0, 0) - norm).abs() < 1e-6);
        assert!((mixer.coeff(1, 1) - norm).abs() < 1e-6);
        assert!((mixer.coeff(0, 2) - FRAC_1_SQRT_2 * norm).abs() < 1e-6);
        assert!((mixer.coeff(1, 2) - FRAC_1_SQRT_2 * norm).abs() < 1e-6);

        // Windows Spatial Sound OFF (max_dynamic_objects == 0) MUST fall back to WASAPI.
        assert_eq!(
            select_spatial_bed_with_dynamic_count(layout, true, SPATIAL_MASK_7POINT1, 0),
            SpatialAudioDecision::FallbackStandardWasapi,
            "{name}: Spatial OFF must fall back to standard WASAPI"
        );
    }
}

#[test]
fn owner_trial_w6_play_start_is_deterministic() {
    const SR: u32 = 48_000;
    const FRAMES: usize = 48_000;
    let cache = build_multichannel_sines(SR, 6, FRAMES, 0.2);
    let src: Arc<dyn PcmSource> = Arc::new(LayoutPcmSource::new(
        cache,
        ChannelLayout::Layout5Point1Side,
    ));
    let mut renderer = OfflineRenderer::new_with_layouts(
        src,
        SR,
        2,
        ChannelLayout::Layout5Point1Side,
        ChannelLayout::Stereo,
    )
    .expect("renderer");

    renderer.play(2_400, 12_000);
    let mut run1 = Vec::new();
    let mut buf1 = vec![0.0f32; 480 * 2];
    for _ in 0..20 {
        renderer.render(&mut buf1);
        run1.extend_from_slice(&buf1);
    }

    renderer.stop();
    renderer.render(&mut buf1);

    renderer.play(2_400, 12_000);
    let mut run2 = Vec::new();
    let mut buf2 = vec![0.0f32; 240 * 2];
    for _ in 0..40 {
        renderer.render(&mut buf2);
        run2.extend_from_slice(&buf2);
    }

    assert_eq!(
        run1, run2,
        "repeated Play Selection runs must be bit-identical"
    );
}

#[test]
fn downmix_metadata_and_spatial_norm_match_swresample_and_preserve_stereo_mono() {
    // Stereo and Mono MUST keep exact unity 1.0 norm regardless of surround levels.
    let eac3_levels = DownmixLevels {
        center_mix_level: 10.0f32.powf(-4.5 / 20.0),
        surround_mix_level: 0.5, // -6.0 dB
        lfe_mix_level: 0.0,
    };
    assert!((stereo_downmix_norm(ChannelLayout::Stereo, eac3_levels) - 1.0).abs() < 1e-6);
    assert!((stereo_downmix_norm(ChannelLayout::Mono, eac3_levels) - 1.0).abs() < 1e-6);

    // 5.1(side) / 5.1(back) default (-3/-3 dB) vs stream metadata (-4.5/-6.0 dB):
    // FFmpeg libswresample L1 row-sum normalization (`rematrix_maxval = 1.0`, `0.4142` for default
    // 5.1) prevents stereo clipping without needing soft_limit while stereo/mono remain strictly 1.0.
    let default_levels = DownmixLevels::default();
    let expected_default = (1.0 + std::f32::consts::SQRT_2).recip();
    assert!(
        (stereo_downmix_norm(ChannelLayout::Layout5Point1Side, default_levels) - expected_default)
            .abs()
            < 1e-6
    );
    let expected_eac3 =
        (1.0 + eac3_levels.center_mix_level + eac3_levels.surround_mix_level).recip();
    let norm_eac3 = stereo_downmix_norm(ChannelLayout::Layout5Point1Side, eac3_levels);
    assert!((norm_eac3 - expected_eac3).abs() < 1e-6);

    let mixer = ChannelMixer::new_with_downmix(
        ChannelLayout::Layout5Point1Side,
        ChannelLayout::Stereo,
        eac3_levels,
    );
    assert!((mixer.coeff(0, 0) - expected_eac3).abs() < 1e-6);
    assert!((mixer.coeff(0, 2) - eac3_levels.center_mix_level * expected_eac3).abs() < 1e-6);
    assert!((mixer.coeff(0, 4) - eac3_levels.surround_mix_level * expected_eac3).abs() < 1e-6);
    assert!(mixer.coeff(0, 3).abs() < 1e-6);
    assert!(!mixer.needs_limiter());

    // Spatial bed gain honours stream DownmixLevels across Off / Atmos Spk (0) / Atmos HP (116) /
    // Windows Sonic (128) and preserves Mono/Stereo unity 1.0.
    let g_off = stereo_downmix_norm(ChannelLayout::Layout5Point1Side, eac3_levels);
    assert!(
        (audio_out::spatial_bed_gain_for_client(ChannelLayout::Layout5Point1Side, eac3_levels, 0)
            - g_off)
            .abs()
            < 1e-6
    );
    assert!(
        (audio_out::spatial_bed_gain_for_client(
            ChannelLayout::Layout5Point1Side,
            eac3_levels,
            116
        ) - g_off)
            .abs()
            < 1e-6
    );
    assert!(
        (audio_out::spatial_bed_gain_for_client(
            ChannelLayout::Layout5Point1Side,
            eac3_levels,
            128
        ) - g_off * std::f32::consts::FRAC_1_SQRT_2)
            .abs()
            < 1e-6
    );
    assert!(
        (audio_out::spatial_bed_gain_for_client(ChannelLayout::Stereo, eac3_levels, 128) - 1.0)
            .abs()
            < 1e-6
    );
    assert!(
        (audio_out::spatial_bed_gain_for_client(ChannelLayout::Mono, eac3_levels, 128) - 1.0).abs()
            < 1e-6
    );

    // OfflineRenderer picks up LayoutPcmSource::with_downmix automatically.
    let cache = build_multichannel_sines(48_000, 6, 48_000, 0.25);
    let src: Arc<dyn PcmSource> = Arc::new(LayoutPcmSource::with_downmix(
        cache,
        ChannelLayout::Layout5Point1Side,
        eac3_levels,
    ));
    let mut renderer = OfflineRenderer::new_with_layouts(
        src,
        48_000,
        2,
        ChannelLayout::Layout5Point1Side,
        ChannelLayout::Stereo,
    )
    .expect("renderer");
    renderer.play(0, 4_800);
    let mut out = vec![0.0f32; 4_800 * 2];
    renderer.render(&mut out);
    assert!(out.iter().all(|&s| s.abs() <= 1.0));
}
