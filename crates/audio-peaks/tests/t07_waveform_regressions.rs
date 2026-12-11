use audio_peaks::{PeakBucket, WaveformPyramid};

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn brute_force_bucket(samples: &[i16]) -> PeakBucket {
    if samples.is_empty() {
        return PeakBucket::default();
    }
    let mut min_v = i16::MAX;
    let mut max_v = i16::MIN;
    let mut sum_sq: u128 = 0;
    for &s in samples {
        min_v = min_v.min(s);
        max_v = max_v.max(s);
        let v = i64::from(s);
        sum_sq += u128::from((v * v).cast_unsigned());
    }
    let mean_sq = u64::try_from(sum_sq / (samples.len() as u128)).unwrap_or(u64::MAX);
    let rms = (mean_sq as f64).sqrt().floor() as u16;
    PeakBucket {
        min: min_v,
        max: max_v,
        rms,
    }
}

#[allow(clippy::cast_possible_truncation)]
fn make_signal(len: usize) -> Vec<i16> {
    (0..len)
        .map(|i| {
            let x = ((i as u64).wrapping_mul(2_654_435_761) >> 16) as i32;
            ((x % 20_000) - 10_000) as i16
        })
        .collect()
}

#[test]
fn t07_769_frames_finish_rms_matches_bruteforce() {
    let mut samples = vec![0i16; 768];
    samples.push(30_000);

    let mut pyr = WaveformPyramid::new(48_000, 1).expect("pyramid");
    pyr.push_interleaved_i16(&samples);
    pyr.finish();

    let mut out = Vec::new();
    // Query with span=1024 so frames_per_col >= 1024 selects L1!
    pyr.query_columns(0, 1024, 1, &mut out);
    assert_eq!(out.len(), 1);
    let expected = brute_force_bucket(&samples);
    assert_eq!(out[0].min, expected.min);
    assert_eq!(out[0].max, expected.max);
    let diff = out[0].rms.abs_diff(expected.rms);
    assert!(
        diff <= 2,
        "RMS mismatch for 769 frames at L1: got {} vs brute-force {}",
        out[0].rms,
        expected.rms
    );
}

#[test]
fn t07_resize_for_frames_before_finish_and_overestimated_total() {
    let samples = make_signal(1025);
    let mut pyr = WaveformPyramid::new(48_000, 1).expect("pyramid");
    pyr.resize_for_frames(100_000);
    pyr.push_interleaved_i16(&samples);

    let mut out = Vec::new();
    // Query with span=4096 before finish() with overestimated resize_for_frames: must not read zero-filled L2+.
    pyr.query_columns(0, 4096, 1, &mut out);
    let expected = brute_force_bucket(&samples);
    assert_eq!(out[0].min, expected.min);
    assert_eq!(out[0].max, expected.max);
    assert!(
        out[0].rms.abs_diff(expected.rms) <= 4,
        "pre-finish RMS mismatch with resize_for_frames: got {} vs {}",
        out[0].rms,
        expected.rms
    );

    pyr.finish();
    pyr.query_columns(0, 4096, 1, &mut out);
    assert_eq!(out[0].min, expected.min);
    assert_eq!(out[0].max, expected.max);
    assert!(
        out[0].rms.abs_diff(expected.rms) <= 4,
        "post-finish RMS mismatch with resize_for_frames: got {} vs {}",
        out[0].rms,
        expected.rms
    );
}

#[test]
fn t07_bruteforce_lengths_around_256_1024_4096() {
    let lengths = [
        1, 255, 256, 257, 768, 769, 1023, 1024, 1025, 4095, 4096, 4097, 5121,
    ];
    let mut out = Vec::new();
    for &len in &lengths {
        let samples = make_signal(len);
        let expected = brute_force_bucket(&samples);

        for &resize_expected in &[None, Some(len as u64 * 4 + 500)] {
            for &chunk_size in &[len, 17] {
                let mut pyr = WaveformPyramid::new(48_000, 1).expect("pyramid");
                if let Some(exp) = resize_expected {
                    pyr.resize_for_frames(exp);
                }
                for chunk in samples.chunks(chunk_size) {
                    pyr.push_interleaved_i16(chunk);
                }

                // Query both exact len and 4096+len to exercise L0, L1, L2+
                for &q_end in &[len as u64, (len as u64).max(4096)] {
                    pyr.query_columns(0, q_end, 1, &mut out);
                    assert_eq!(
                        (out[0].min, out[0].max),
                        (expected.min, expected.max),
                        "pre-finish min/max len={len} q_end={q_end} chunk={chunk_size} resize={resize_expected:?}"
                    );
                    assert!(
                        out[0].rms.abs_diff(expected.rms) <= 6,
                        "pre-finish rms len={len} q_end={q_end} chunk={chunk_size} resize={resize_expected:?}: {} vs {}",
                        out[0].rms,
                        expected.rms
                    );
                }

                pyr.finish();
                for &q_end in &[len as u64, (len as u64).max(4096)] {
                    pyr.query_columns(0, q_end, 1, &mut out);
                    assert_eq!(
                        (out[0].min, out[0].max),
                        (expected.min, expected.max),
                        "post-finish min/max len={len} q_end={q_end} chunk={chunk_size} resize={resize_expected:?}"
                    );
                    assert!(
                        out[0].rms.abs_diff(expected.rms) <= 6,
                        "post-finish rms len={len} q_end={q_end} chunk={chunk_size} resize={resize_expected:?}: {} vs {}",
                        out[0].rms,
                        expected.rms
                    );
                }
            }
        }
    }
}
