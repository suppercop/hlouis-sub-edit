//! Equivalence tests verifying `scene-detect` fast paths (32-px vectorized 4x4 box filter,
//! 8-bank 64-bin histogram, 2-bank 64×64 pair-histogram, tiled vs strided copy, u16 direct shift,
//! and interior `SCXvid`) match plain scalar reference computations.

use scene_detect::{DetectionMode, SceneDetectConfig, SceneDetector};

fn scalar_downscale_4x4(src: &[u8], w: usize, h: usize, stride: usize) -> Vec<u8> {
    let dw = w.div_ceil(4);
    let dh = h.div_ceil(4);
    let mut out = vec![0u8; dw * dh];
    for dy in 0..dh {
        let y0 = dy * 4;
        let y1 = (y0 + 4).min(h);
        for dx in 0..dw {
            let x0 = dx * 4;
            let x1 = (x0 + 4).min(w);
            let mut sum = 0u32;
            let mut cnt = 0u32;
            for y in y0..y1 {
                for x in x0..x1 {
                    sum += u32::from(src[y * stride + x]);
                    cnt += 1;
                }
            }
            #[allow(clippy::cast_possible_truncation)]
            {
                out[dy * dw + dx] = ((sum + cnt / 2) / cnt) as u8;
            }
        }
    }
    out
}

fn scalar_sad_and_hist(a: &[u8], b: &[u8]) -> (f32, f32) {
    let n = a.len();
    let sad: u64 = a
        .iter()
        .zip(b.iter())
        .map(|(&x, &y)| u64::from(x.abs_diff(y)))
        .sum();
    let mut ha = [0u32; 64];
    let mut hb = [0u32; 64];
    for &p in a {
        ha[usize::from(p >> 2)] += 1;
    }
    for &p in b {
        hb[usize::from(p >> 2)] += 1;
    }
    let hdiff: u64 = ha
        .iter()
        .zip(hb.iter())
        .map(|(&x, &y)| u64::from(x.abs_diff(y)))
        .sum();
    #[allow(clippy::cast_possible_truncation)]
    let sad_norm = ((sad as f64) / ((n as f64) * 255.0)) as f32;
    #[allow(clippy::cast_possible_truncation)]
    let hist_diff = ((hdiff as f64) / (n as f64)) as f32;
    (sad_norm, hist_diff)
}

fn make_frame(w: usize, h: usize, stride: usize, seed: usize) -> Vec<u8> {
    let mut buf = vec![0x55u8; h * stride];
    for y in 0..h {
        for x in 0..w {
            #[allow(clippy::cast_possible_truncation)]
            {
                buf[y * stride + x] = ((x
                    .wrapping_mul(19)
                    .wrapping_add(y.wrapping_mul(37))
                    .wrapping_add(seed))
                    & 0xFF) as u8;
            }
        }
    }
    buf
}

#[test]
fn quarter_res_and_full_res_match_scalar_reference_and_u16_8bit() {
    for &(w, h, stride) in &[(136usize, 76usize, 136usize), (139, 79, 160), (64, 48, 80)] {
        let f0 = make_frame(w, h, stride, 11);
        let f1 = make_frame(w, h, stride, 173);
        let f0_u16: Vec<u16> = f0.iter().map(|&p| u16::from(p)).collect();
        let f1_u16: Vec<u16> = f1.iter().map(|&p| u16::from(p)).collect();

        for &quarter_res in &[true, false] {
            let cfg = SceneDetectConfig {
                quarter_res,
                suppress_flashes: false,
                ..SceneDetectConfig::wwxd()
            };
            let mut det8 = SceneDetector::new(cfg);
            let mut det16 = SceneDetector::new(cfg);

            det8.push_frame(&f0, w, h, stride).expect("f0");
            let m8 = det8.push_frame(&f1, w, h, stride).expect("f1");

            det16
                .push_frame_u16(&f0_u16, w, h, stride, 8)
                .expect("f0_u16");
            let m16 = det16
                .push_frame_u16(&f1_u16, w, h, stride, 8)
                .expect("f1_u16");

            assert_eq!(m8.sad_norm, m16.sad_norm, "u8 vs u16(8-bit) sad mismatch");
            assert_eq!(
                m8.hist_diff, m16.hist_diff,
                "u8 vs u16(8-bit) hist mismatch"
            );

            let (ref_a, ref_b) = if quarter_res {
                (
                    scalar_downscale_4x4(&f0, w, h, stride),
                    scalar_downscale_4x4(&f1, w, h, stride),
                )
            } else {
                let mut a = Vec::with_capacity(w * h);
                let mut b = Vec::with_capacity(w * h);
                for y in 0..h {
                    a.extend_from_slice(&f0[y * stride..y * stride + w]);
                    b.extend_from_slice(&f1[y * stride..y * stride + w]);
                }
                (a, b)
            };
            let (want_sad, want_hist) = scalar_sad_and_hist(&ref_a, &ref_b);
            assert!(
                (m8.sad_norm - want_sad).abs() <= 1e-6,
                "sad mismatch for {w}x{h} stride={stride} q={quarter_res}: got {}, want {want_sad}",
                m8.sad_norm
            );
            assert!(
                (m8.hist_diff - want_hist).abs() <= 1e-6,
                "hist mismatch for {w}x{h} stride={stride} q={quarter_res}: got {}, want {want_hist}",
                m8.hist_diff
            );
        }
    }
}

#[test]
fn tiled_copy_matches_strided_copy_in_scxvid_and_wwxd() {
    let w = 96usize;
    let h = 64usize;
    let tight0 = make_frame(w, h, w, 5);
    let tight1 = make_frame(w, h, w, 199);
    let strided0 = make_frame(w, h, w + 32, 5);
    let strided1 = make_frame(w, h, w + 32, 199);

    for mode in [DetectionMode::Wwxd, DetectionMode::ScxvidBlockSad] {
        let cfg = SceneDetectConfig {
            mode,
            quarter_res: false,
            suppress_flashes: false,
            ..SceneDetectConfig::default()
        };
        let mut d_tight = SceneDetector::new(cfg);
        let mut d_strided = SceneDetector::new(cfg);
        d_tight.push_frame(&tight0, w, h, w).expect("t0");
        let mt = d_tight.push_frame(&tight1, w, h, w).expect("t1");
        d_strided.push_frame(&strided0, w, h, w + 32).expect("s0");
        let ms = d_strided.push_frame(&strided1, w, h, w + 32).expect("s1");

        assert_eq!(mt.sad_norm, ms.sad_norm);
        assert_eq!(mt.hist_diff, ms.hist_diff);
        assert_eq!(mt.intra_ratio, ms.intra_ratio);
    }
}

#[test]
fn large_pair_histogram_fast_path_matches_scalar_reference_even_and_odd() {
    // Exercises `copy_tight_u8_large_pair_hist` (total >= 262_144) on both even (640x480)
    // and odd (513x513 = 263_169) pixel counts, including flash-suppression anchor paths.
    for &(w, h) in &[(640usize, 480usize), (513, 513)] {
        let tight0 = make_frame(w, h, w, 7);
        let tight1 = make_frame(w, h, w, 131);
        let strided0 = make_frame(w, h, w + 16, 7);
        let strided1 = make_frame(w, h, w + 16, 131);

        let cfg = SceneDetectConfig {
            quarter_res: false,
            suppress_flashes: true,
            ..SceneDetectConfig::wwxd()
        };
        let mut d_tight = SceneDetector::new(cfg);
        let mut d_strided = SceneDetector::new(cfg);

        d_tight.push_frame(&tight0, w, h, w).expect("t0");
        let mt = d_tight.push_frame(&tight1, w, h, w).expect("t1");
        d_strided.push_frame(&strided0, w, h, w + 16).expect("s0");
        let ms = d_strided.push_frame(&strided1, w, h, w + 16).expect("s1");

        let (want_sad, want_hist) = scalar_sad_and_hist(&tight0, &tight1);
        assert_eq!(mt.sad_norm, ms.sad_norm);
        assert_eq!(mt.hist_diff, ms.hist_diff);
        assert_eq!(mt.sad_norm, want_sad);
        assert_eq!(mt.hist_diff, want_hist);
    }
}
