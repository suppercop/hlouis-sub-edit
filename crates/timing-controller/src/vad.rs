//! Pure-Rust voice activity detector (VAD) for smart subtitle timing.
//!
//! Analyses decoded mono audio off the UI thread using short-time RMS energy,
//! spectral flatness (Wiener entropy over the speech band), and zero-crossing
//! rate against an adaptive per-file noise floor. Detected speech segments are
//! cached per audio source and never block typing or UI frames.

use crate::TimeRangeMs;
use std::f32::consts::PI;
use std::sync::{Arc, mpsc};
use std::thread;

/// Detected speech interval in milliseconds (`start_ms < end_ms`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpeechSegment {
    pub start_ms: i64,
    pub end_ms: i64,
}

impl SpeechSegment {
    /// Duration of this speech segment in milliseconds.
    #[must_use]
    pub const fn duration_ms(self) -> i64 {
        self.end_ms.saturating_sub(self.start_ms)
    }
}

/// Configuration parameters for [`detect_speech_segments`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VadConfig {
    /// Analysis window duration in milliseconds (default `20` ms).
    pub window_ms: usize,
    /// Hop between consecutive frames in milliseconds (default `10` ms).
    pub hop_ms: usize,
    /// Minimum speech segment duration in milliseconds (default `150` ms).
    pub min_speech_ms: i64,
    /// Maximum silence gap between speech islands to merge in milliseconds (default `250` ms).
    pub merge_gap_ms: i64,
    /// Required dB margin above the adaptive per-file noise floor (default `10.0` dB).
    pub energy_margin_db: f32,
    /// Absolute floor in dBFS below which frames are always treated as silence (default `-52.0`).
    pub min_energy_db: f32,
    /// Maximum spectral flatness (Wiener entropy in `[0, 1]`) for voiced/harmonic speech
    /// (default `0.55`; broadband white noise sits near `0.7..1.0`).
    pub max_spectral_flatness: f32,
    /// Maximum zero-crossing rate (fraction of sample transitions per frame, default `0.35`).
    pub max_zcr: f32,
}

impl Default for VadConfig {
    fn default() -> Self {
        Self {
            window_ms: 20,
            hop_ms: 10,
            min_speech_ms: 150,
            merge_gap_ms: 250,
            energy_margin_db: 10.0,
            min_energy_db: -52.0,
            max_spectral_flatness: 0.55,
            max_zcr: 0.35,
        }
    }
}

impl VadConfig {
    /// Returns a copy with non-finite float thresholds replaced by defaults and bounded safely.
    #[must_use]
    pub fn sanitized(self) -> Self {
        let def = Self::default();
        Self {
            window_ms: self.window_ms.max(5),
            hop_ms: self.hop_ms.max(1),
            min_speech_ms: self.min_speech_ms.max(0),
            merge_gap_ms: self.merge_gap_ms.max(0),
            energy_margin_db: if self.energy_margin_db.is_finite() {
                self.energy_margin_db.max(0.0)
            } else {
                def.energy_margin_db
            },
            min_energy_db: if self.min_energy_db.is_finite() {
                self.min_energy_db.clamp(-120.0, 0.0)
            } else {
                def.min_energy_db
            },
            max_spectral_flatness: if self.max_spectral_flatness.is_finite() {
                self.max_spectral_flatness.clamp(0.0, 1.0)
            } else {
                def.max_spectral_flatness
            },
            max_zcr: if self.max_zcr.is_finite() {
                self.max_zcr.clamp(0.0, 1.0)
            } else {
                def.max_zcr
            },
        }
    }
}

trait PcmSample: Copy {
    fn window_scale() -> f32;
    fn analyze_frame(frame: &[Self], inv_fft_len: f32, inv_zcr_denom: f32) -> (f32, f32);
    fn pack_windowed(
        frame: &[Self],
        win_even: &[f32],
        win_odd: &[f32],
        re: &mut [f32],
        im: &mut [f32],
    );
}

#[inline]
fn sanitize_vad_f32(raw: f32) -> f32 {
    if raw.is_finite() {
        raw.clamp(-64.0, 64.0)
    } else {
        0.0
    }
}

impl PcmSample for f32 {
    #[inline]
    fn window_scale() -> f32 {
        1.0
    }

    #[inline]
    #[allow(clippy::cast_precision_loss)]
    fn analyze_frame(frame: &[Self], inv_fft_len: f32, inv_zcr_denom: f32) -> (f32, f32) {
        let mut sum_sq = 0.0f32;
        let mut crossings = 0u32;
        let first = sanitize_vad_f32(frame[0]);
        let mut prev_pos = first >= 0.0;
        for &raw in frame {
            let x = sanitize_vad_f32(raw);
            sum_sq += x * x;
            let pos = x >= 0.0;
            crossings += u32::from(pos != prev_pos);
            prev_pos = pos;
        }
        let mean_sq = (sum_sq * inv_fft_len).max(1e-12);
        let zcr = crossings as f32 * inv_zcr_denom;
        (mean_sq, zcr)
    }

    #[inline]
    fn pack_windowed(
        frame: &[Self],
        win_even: &[f32],
        win_odd: &[f32],
        re: &mut [f32],
        im: &mut [f32],
    ) {
        for (((pair, &we), &wo), (r, im_slot)) in frame
            .as_chunks::<2>()
            .0
            .iter()
            .zip(win_even)
            .zip(win_odd)
            .zip(re.iter_mut().zip(im.iter_mut()))
        {
            let x0 = sanitize_vad_f32(pair[0]);
            let x1 = sanitize_vad_f32(pair[1]);
            *r = x0 * we;
            *im_slot = x1 * wo;
        }
    }
}

impl PcmSample for i16 {
    #[inline]
    fn window_scale() -> f32 {
        1.0 / 32_768.0
    }

    #[inline]
    #[allow(clippy::cast_precision_loss)]
    fn analyze_frame(frame: &[Self], inv_fft_len: f32, inv_zcr_denom: f32) -> (f32, f32) {
        const INV_I16_SQ: f32 = (1.0 / 32_768.0) * (1.0 / 32_768.0);
        let mut sum_sq = 0i64;
        for &s in frame {
            let v = i64::from(s);
            sum_sq += v * v;
        }
        let mut crossings = 0u32;
        for (&a, &b) in frame[..frame.len() - 1].iter().zip(&frame[1..]) {
            crossings += u32::from((a ^ b).cast_unsigned() >> 15);
        }
        let mean_sq = (sum_sq as f32 * (INV_I16_SQ * inv_fft_len)).max(1e-12);
        let zcr = crossings as f32 * inv_zcr_denom;
        (mean_sq, zcr)
    }

    #[inline]
    fn pack_windowed(
        frame: &[Self],
        win_even: &[f32],
        win_odd: &[f32],
        re: &mut [f32],
        im: &mut [f32],
    ) {
        for (((pair, &we), &wo), (r, im_slot)) in frame
            .as_chunks::<2>()
            .0
            .iter()
            .zip(win_even)
            .zip(win_odd)
            .zip(re.iter_mut().zip(im.iter_mut()))
        {
            *r = f32::from(pair[0]) * we;
            *im_slot = f32::from(pair[1]) * wo;
        }
    }
}

/// Real-to-complex FFT plan using the standard half-size `N/2` complex FFT packing trick:
/// packs `x[0..N]` into `c[k] = x[2k] + i * x[2k+1]`, executes an `N/2`-point complex FFT,
/// and unpacks bins `1..N/2` into real/imag spectra in `O(N)`.
struct RealFftPlan {
    half_n: usize,
    swap_pairs: Vec<(usize, usize)>,
    /// Stage twiddles for the `half_n`-point complex FFT (split into separate re/im slices for
    /// contiguous SIMD loads).
    stage_tw_re: Vec<f32>,
    stage_tw_im: Vec<f32>,
    /// Unpack twiddles `cos(-2*pi*k/N)` and `sin(-2*pi*k/N)` for `k in 0..half_n`.
    unpack_cos: Vec<f32>,
    unpack_sin: Vec<f32>,
}

impl RealFftPlan {
    #[allow(clippy::cast_precision_loss)]
    fn new(n: usize) -> Self {
        debug_assert!(n.is_power_of_two() && n >= 4);
        let half_n = n / 2;

        let mut swap_pairs = Vec::with_capacity(half_n / 2);
        let mut j = 0usize;
        for i in 1..half_n {
            let mut bit = half_n >> 1;
            while j & bit != 0 {
                j ^= bit;
                bit >>= 1;
            }
            j ^= bit;
            if i < j {
                swap_pairs.push((i, j));
            }
        }

        let mut stage_tw_re = Vec::with_capacity(half_n.saturating_sub(1));
        let mut stage_tw_im = Vec::with_capacity(half_n.saturating_sub(1));
        let mut len = 2usize;
        while len <= half_n {
            let half = len / 2;
            let step = -2.0 * PI / len as f32;
            for k in 0..half {
                let (s, c) = (step * k as f32).sin_cos();
                stage_tw_re.push(c);
                stage_tw_im.push(s);
            }
            len <<= 1;
        }

        let mut unpack_cos = Vec::with_capacity(half_n);
        let mut unpack_sin = Vec::with_capacity(half_n);
        let unpack_step = -2.0 * PI / n as f32;
        for k in 0..half_n {
            let (s, c) = (unpack_step * k as f32).sin_cos();
            unpack_cos.push(c);
            unpack_sin.push(s);
        }

        Self {
            half_n,
            swap_pairs,
            stage_tw_re,
            stage_tw_im,
            unpack_cos,
            unpack_sin,
        }
    }

    /// Executes the `half_n`-point complex FFT in place on `re[..half_n]`, `im[..half_n]`.
    #[inline]
    fn execute_half(&self, re: &mut [f32], im: &mut [f32]) {
        let half_n = self.half_n;
        let re = &mut re[..half_n];
        let im = &mut im[..half_n];

        for &(i, j) in &self.swap_pairs {
            re.swap(i, j);
            im.swap(i, j);
        }

        // Stage 1 (len = 2, half = 1, w = (1, 0)): simple add/sub with zero multiplies.
        for (rc, ic) in re
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .zip(im.as_chunks_mut::<2>().0.iter_mut())
        {
            let u_r = rc[0];
            let v_r = rc[1];
            let u_i = ic[0];
            let v_i = ic[1];
            rc[0] = u_r + v_r;
            rc[1] = u_r - v_r;
            ic[0] = u_i + v_i;
            ic[1] = u_i - v_i;
        }

        // Stage 2 (len = 4, half = 2, w0 = (1, 0), w1 = (0, -1)): zero multiplies.
        if half_n >= 4 {
            for (rc, ic) in re
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(im.as_chunks_mut::<4>().0.iter_mut())
            {
                let lo0_r = rc[0];
                let lo0_i = ic[0];
                let hi0_r = rc[2];
                let hi0_i = ic[2];
                rc[0] = lo0_r + hi0_r;
                rc[2] = lo0_r - hi0_r;
                ic[0] = lo0_i + hi0_i;
                ic[2] = lo0_i - hi0_i;

                let lo1_r = rc[1];
                let lo1_i = ic[1];
                let tw1_r = ic[3];
                let tw1_i = -rc[3];
                rc[1] = lo1_r + tw1_r;
                rc[3] = lo1_r - tw1_r;
                ic[1] = lo1_i + tw1_i;
                ic[3] = lo1_i - tw1_i;
            }
        }

        let mut tw_offset = 3usize;
        let mut len = 8usize;
        while len <= half_n {
            let half = len / 2;
            let tw_re = &self.stage_tw_re[tw_offset..tw_offset + half];
            let tw_im = &self.stage_tw_im[tw_offset..tw_offset + half];

            for (rc, ic) in re.chunks_exact_mut(len).zip(im.chunks_exact_mut(len)) {
                let (r_lo, r_hi) = rc.split_at_mut(half);
                let (i_lo, i_hi) = ic.split_at_mut(half);
                let r_lo = &mut r_lo[..half];
                let r_hi = &mut r_hi[..half];
                let i_lo = &mut i_lo[..half];
                let i_hi = &mut i_hi[..half];
                for k in 0..half {
                    let wr = tw_re[k];
                    let wi = tw_im[k];
                    let vr = r_hi[k];
                    let vi = i_hi[k];
                    let tr = vr * wr - vi * wi;
                    let ti = vr * wi + vi * wr;
                    let ur = r_lo[k];
                    let ui = i_lo[k];
                    r_lo[k] = ur + tr;
                    i_lo[k] = ui + ti;
                    r_hi[k] = ur - tr;
                    i_hi[k] = ui - ti;
                }
            }
            tw_offset += half;
            len <<= 1;
        }
    }

    /// Computes Wiener entropy (spectral flatness) directly from the `half_n`-point packed FFT
    /// output across speech-band bins `bin_lo..bin_hi` (`1 <= bin_lo < bin_hi <= half_n`).
    #[inline]
    #[allow(clippy::cast_precision_loss)]
    fn spectral_flatness_from_half(
        &self,
        re: &[f32],
        im: &[f32],
        bin_lo: usize,
        bin_hi: usize,
    ) -> f32 {
        let half_n = self.half_n;
        let hi = bin_hi.min(half_n);
        let lo = bin_lo.clamp(1, hi);
        let count = hi.saturating_sub(lo);
        if count == 0 {
            return 1.0;
        }
        let z_re = &re[lo..hi];
        let z_im = &im[lo..hi];
        let m_lo = half_n + 1 - hi;
        let m_hi = half_n + 1 - lo;
        let m_re = &re[m_lo..m_hi];
        let m_im = &im[m_lo..m_hi];
        let w_cos = &self.unpack_cos[lo..hi];
        let w_sin = &self.unpack_sin[lo..hi];

        let mut sum = 0.0f32;
        let mut log2_sum = 0.0f32;
        for idx in 0..count {
            let rev = count - 1 - idx;
            let z_r = z_re[idx];
            let z_i = z_im[idx];
            let mirror_r = m_re[rev];
            let mirror_i = m_im[rev];

            // 2*E[k] = Z[k] + conj(Z[half_n - k]), 2*O[k] = -i * (Z[k] - conj(Z[half_n - k])).
            // Deferring the 0.5 factor to a single 0.25 power scale saves 3 multiplies per bin.
            let e2_r = z_r + mirror_r;
            let e2_i = z_i - mirror_i;
            let o2_r = z_i + mirror_i;
            let o2_i = mirror_r - z_r;

            let wr = w_cos[idx];
            let wi = w_sin[idx];
            let x2_r = e2_r + (o2_r * wr - o2_i * wi);
            let x2_i = e2_i + (o2_r * wi + o2_i * wr);

            let p = ((x2_r * x2_r + x2_i * x2_i) * 0.25).max(1e-18);
            sum += p;
            log2_sum += fast_log2_f32(p);
        }
        let inv_count = 1.0 / count as f32;
        let arith = sum * inv_count;
        if !arith.is_finite() || arith <= 1e-18 {
            return 1.0;
        }
        let geom = (log2_sum * inv_count).exp2();
        if !geom.is_finite() {
            return 1.0;
        }
        (geom / arith).clamp(0.0, 1.0)
    }
}

/// Detects speech segments in mono `f32` PCM samples (`-1.0..=1.0`).
#[must_use]
pub fn detect_speech_segments(
    samples: &[f32],
    sample_rate: u32,
    cfg: VadConfig,
) -> Vec<SpeechSegment> {
    detect_speech_segments_impl(samples, sample_rate, cfg)
}

/// Streaming convenience wrapper for mono `i16` PCM samples (converts per-frame without
/// allocating a full-file `Vec<f32>`).
#[must_use]
pub fn detect_speech_segments_i16(
    samples: &[i16],
    sample_rate: u32,
    cfg: VadConfig,
) -> Vec<SpeechSegment> {
    detect_speech_segments_impl(samples, sample_rate, cfg)
}

#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::too_many_lines
)]
fn detect_speech_segments_impl<S: PcmSample>(
    samples: &[S],
    sample_rate: u32,
    raw_cfg: VadConfig,
) -> Vec<SpeechSegment> {
    // 10 * log10(2) converts log2(mean_sq) directly to 20 * log10(rms).
    const DB_PER_LOG2_POWER: f32 = 10.0 * std::f32::consts::LOG10_2;

    if samples.is_empty() || sample_rate < 200 {
        return Vec::new();
    }
    let cfg = raw_cfg.sanitized();
    let sr = sample_rate as usize;
    let hop = (sr.saturating_mul(cfg.hop_ms.max(1)) / 1000).max(1);
    let raw_win = (sr.saturating_mul(cfg.window_ms.max(5)) / 1000).max(64);
    let fft_len = raw_win.clamp(128, 8192).next_power_of_two();
    if samples.len() < fft_len {
        return Vec::new();
    }

    let num_frames = (samples.len() - fft_len) / hop + 1;
    let half_n = fft_len / 2;
    let scale = S::window_scale();
    let mut win_even = Vec::with_capacity(half_n);
    let mut win_odd = Vec::with_capacity(half_n);
    let win_step = 2.0 * PI / (fft_len - 1) as f32;
    for k in 0..half_n {
        let i0 = (k * 2) as f32;
        let i1 = (k * 2 + 1) as f32;
        win_even.push(0.5 * (1.0 - (win_step * i0).cos()) * scale);
        win_odd.push(0.5 * (1.0 - (win_step * i1).cos()) * scale);
    }

    // Speech band bin indices: 100 Hz .. 4000 Hz.
    let hz_per_bin = sample_rate as f32 / fft_len as f32;
    let bin_lo = ((100.0 / hz_per_bin).floor() as usize).clamp(1, half_n.saturating_sub(1).max(1));
    let bin_hi = ((4_000.0 / hz_per_bin).ceil() as usize).clamp((bin_lo + 1).min(half_n), half_n);

    let plan = RealFftPlan::new(fft_len);
    let mut energies_db = Vec::with_capacity(num_frames);
    let mut flatnesses = Vec::with_capacity(num_frames);
    let mut zcrs = Vec::with_capacity(num_frames);
    let mut re = vec![0.0f32; half_n];
    let mut im = vec![0.0f32; half_n];
    let inv_fft_len = 1.0 / fft_len as f32;
    let inv_zcr_denom = 1.0 / (fft_len - 1) as f32;

    for f in 0..num_frames {
        let s0 = f.saturating_mul(hop);
        let frame = &samples[s0..s0 + fft_len];

        let (mean_sq, zcr) = S::analyze_frame(frame, inv_fft_len, inv_zcr_denom);
        let db = fast_log2_f32(mean_sq) * DB_PER_LOG2_POWER;

        // Frames below `min_energy_db` can never pass either speech or loose hangover thresholds,
        // so skip windowing, FFT, and spectral flatness computation on silent frames.
        let flatness = if db < cfg.min_energy_db || zcr > cfg.max_zcr {
            1.0
        } else {
            S::pack_windowed(frame, &win_even, &win_odd, &mut re, &mut im);
            plan.execute_half(&mut re, &mut im);
            plan.spectral_flatness_from_half(&re, &im, bin_lo, bin_hi)
        };

        energies_db.push(db);
        flatnesses.push(flatness);
        zcrs.push(zcr);
    }

    if energies_db.is_empty() {
        return Vec::new();
    }

    // Adaptive per-file noise floor from the 20th and 95th percentiles of frame energies in O(N).
    let mut select_buf = energies_db.clone();
    let n = select_buf.len();
    let idx20 = (n * 20) / 100;
    let idx95 = (n * 95) / 100;
    let (_, &mut p20, right) = select_buf.select_nth_unstable_by(idx20, f32::total_cmp);
    let p95 = if idx95 == idx20 {
        p20
    } else {
        *right
            .select_nth_unstable_by(idx95 - idx20 - 1, f32::total_cmp)
            .1
    };

    // If the entire clip has almost no dynamic range (pure silence or constant noise),
    // avoid emitting false speech segments unless the signal is clearly tonal & loud.
    if p95 < cfg.min_energy_db {
        return Vec::new();
    }
    let noise_floor_db = p20.clamp(-75.0, -18.0);
    let speech_thresh_db = if p95 - p20 < 6.0 {
        // Nearly constant-level clip (e.g. continuous speech or continuous white noise):
        // rely on spectral flatness & ZCR above absolute floor.
        cfg.min_energy_db
    } else {
        (noise_floor_db + cfg.energy_margin_db).max(cfg.min_energy_db)
    };
    let loose_thresh_db = (speech_thresh_db - 4.0).max(cfg.min_energy_db);

    // Frame-level classification with 1-frame hysteresis for adjacent unvoiced consonants.
    let mut is_speech = vec![false; num_frames];
    for f in 0..num_frames {
        let energy_ok = energies_db[f] >= speech_thresh_db;
        let tonal_ok = flatnesses[f] <= cfg.max_spectral_flatness && zcrs[f] <= cfg.max_zcr;
        if energy_ok && tonal_ok {
            is_speech[f] = true;
        }
    }
    // Hangover pass: include immediate neighbours above loose threshold so consonant onsets/tails
    // stay attached to voiced nuclei.
    let mut expanded = is_speech.clone();
    for f in 0..num_frames {
        if !is_speech[f] && energies_db[f] >= loose_thresh_db && zcrs[f] <= cfg.max_zcr + 0.15 {
            let left_speech = f > 0 && is_speech[f - 1];
            let right_speech = f + 1 < num_frames && is_speech[f + 1];
            if left_speech || right_speech {
                expanded[f] = true;
            }
        }
    }

    // Collect contiguous runs in milliseconds.
    let hop_ms_f = (hop as f64 * 1000.0) / f64::from(sample_rate);
    let win_ms_f = (fft_len as f64 * 1000.0) / f64::from(sample_rate);
    let mut raw_segments: Vec<SpeechSegment> = Vec::new();
    let mut run_start: Option<usize> = None;
    for (f, &active) in expanded.iter().enumerate() {
        match (run_start, active) {
            (None, true) => run_start = Some(f),
            (Some(s), false) => {
                let start_ms = (s as f64 * hop_ms_f).round() as i64;
                let end_ms = ((f.saturating_sub(1)) as f64 * hop_ms_f + win_ms_f).round() as i64;
                raw_segments.push(SpeechSegment { start_ms, end_ms });
                run_start = None;
            }
            _ => {}
        }
    }
    if let Some(s) = run_start {
        let start_ms = (s as f64 * hop_ms_f).round() as i64;
        let end_ms = ((num_frames - 1) as f64 * hop_ms_f + win_ms_f).round() as i64;
        raw_segments.push(SpeechSegment { start_ms, end_ms });
    }

    // Merge gaps shorter than `merge_gap_ms` (default 250 ms).
    let mut merged: Vec<SpeechSegment> = Vec::with_capacity(raw_segments.len());
    for seg in raw_segments {
        if let Some(last) = merged.last_mut()
            && seg.start_ms - last.end_ms < cfg.merge_gap_ms
        {
            last.end_ms = last.end_ms.max(seg.end_ms);
            continue;
        }
        merged.push(seg);
    }

    // Drop segments shorter than `min_speech_ms` (default 150 ms).
    merged.retain(|seg| seg.duration_ms() >= cfg.min_speech_ms);
    merged
}

/// Finds the nearest speech segment after `prev_end_ms`, padded by `lead_in_ms` and `lead_out_ms`.
///
/// Assumes `segments` is sorted by `end_ms` (as returned by [`detect_speech_segments`]).
/// Returns `None` if no speech segment occurs after `prev_end_ms`.
#[must_use]
pub fn snap_next_speech_segment(
    segments: &[SpeechSegment],
    prev_end_ms: i64,
    lead_in_ms: i64,
    lead_out_ms: i64,
    audio_duration_ms: i64,
) -> Option<TimeRangeMs> {
    let prev = prev_end_ms.max(0);
    let lead_in = lead_in_ms.max(0);
    let lead_out = lead_out_ms.max(0);

    // Find the first speech segment whose end extends meaningfully past `prev` (> prev + 50 ms).
    let threshold = prev.saturating_add(50);
    let idx = segments.partition_point(|s| s.end_ms <= threshold);
    let seg = segments.get(idx)?;
    let raw_start = seg.start_ms.saturating_sub(lead_in).max(0);
    let start_ms = if seg.start_ms >= prev {
        raw_start.max(prev)
    } else {
        prev
    };
    let max_end = if audio_duration_ms > 0 {
        audio_duration_ms.max(seg.end_ms)
    } else {
        seg.end_ms.saturating_add(lead_out)
    };
    let end_ms = seg
        .end_ms
        .saturating_add(lead_out)
        .min(max_end)
        .max(start_ms);
    Some(TimeRangeMs { start_ms, end_ms })
}

/// Fast IEEE-754 `log2(x)` for positive finite `x >= 1e-18`.
#[inline]
#[allow(clippy::cast_precision_loss)]
fn fast_log2_f32(x: f32) -> f32 {
    let bits = x.to_bits();
    let exp = bits.wrapping_shr(23).cast_signed() - 127;
    let m = f32::from_bits((bits & 0x007F_FFFF) | 0x3F80_0000);
    let log2_m = -1.741_793_9
        + (2.821_202_6 + (-1.469_956_8 + (0.447_179_55 - 0.056_570_85 * m) * m) * m) * m;
    exp as f32 + log2_m
}

type VadResultMsg = (u64, String, VadConfig, Vec<SpeechSegment>);

/// Off-UI-thread voice activity detection cache keyed by `(audio_source_id, VadConfig)`.
///
/// Computing VAD runs on a background thread and never blocks typing or UI frames.
#[derive(Debug, Default)]
pub struct AsyncVadCache {
    active_key: Option<String>,
    active_cfg: Option<VadConfig>,
    epoch: u64,
    segments: Option<Arc<Vec<SpeechSegment>>>,
    rx: Option<mpsc::Receiver<VadResultMsg>>,
}

impl AsyncVadCache {
    /// Creates an empty VAD cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Clears cached segments (call when audio is closed).
    pub fn clear(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.active_key = None;
        self.active_cfg = None;
        self.segments = None;
        self.rx = None;
    }

    /// Spawns a background VAD analysis for mono `i16` samples if `(key, cfg)` is not already
    /// cached or in flight. Returns immediately without blocking the UI thread.
    pub fn request_i16(
        &mut self,
        key: String,
        samples: Vec<i16>,
        sample_rate: u32,
        cfg: VadConfig,
    ) {
        let cfg = cfg.sanitized();
        if self.active_key.as_deref() == Some(key.as_str()) && self.active_cfg == Some(cfg) {
            return;
        }
        self.epoch = self.epoch.wrapping_add(1);
        let req_epoch = self.epoch;
        self.active_key = Some(key.clone());
        self.active_cfg = Some(cfg);
        self.segments = None;
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        if thread::Builder::new()
            .name("hlouis-vad".to_owned())
            .spawn(move || {
                let segs = detect_speech_segments_i16(&samples, sample_rate, cfg);
                let _ = tx.send((req_epoch, key, cfg, segs));
            })
            .is_err()
        {
            self.active_key = None;
            self.active_cfg = None;
            self.rx = None;
        }
    }

    /// Spawns a background VAD analysis for mono `f32` samples if `(key, cfg)` is not already
    /// cached or in flight.
    pub fn request_f32(
        &mut self,
        key: String,
        samples: Vec<f32>,
        sample_rate: u32,
        cfg: VadConfig,
    ) {
        let cfg = cfg.sanitized();
        if self.active_key.as_deref() == Some(key.as_str()) && self.active_cfg == Some(cfg) {
            return;
        }
        self.epoch = self.epoch.wrapping_add(1);
        let req_epoch = self.epoch;
        self.active_key = Some(key.clone());
        self.active_cfg = Some(cfg);
        self.segments = None;
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        if thread::Builder::new()
            .name("hlouis-vad".to_owned())
            .spawn(move || {
                let segs = detect_speech_segments(&samples, sample_rate, cfg);
                let _ = tx.send((req_epoch, key, cfg, segs));
            })
            .is_err()
        {
            self.active_key = None;
            self.active_cfg = None;
            self.rx = None;
        }
    }

    /// Non-blocking poll for completed background VAD results. Returns `true` when new results
    /// matching the active request became ready on this call.
    pub fn poll(&mut self) -> bool {
        let Some(ref rx) = self.rx else {
            return false;
        };
        match rx.try_recv() {
            Ok((epoch, key, cfg, segs)) => {
                self.rx = None;
                if epoch == self.epoch
                    && self.active_key.as_deref() == Some(key.as_str())
                    && self.active_cfg == Some(cfg)
                {
                    self.segments = Some(Arc::new(segs));
                    true
                } else {
                    false
                }
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.rx = None;
                false
            }
            Err(mpsc::TryRecvError::Empty) => false,
        }
    }

    /// Cached speech segments for the currently loaded audio source, if ready.
    #[must_use]
    pub fn segments(&self) -> Option<&[SpeechSegment]> {
        self.segments.as_deref().map(Vec::as_slice)
    }

    /// Key of the currently cached or in-flight audio source.
    #[must_use]
    pub fn active_key(&self) -> Option<&str> {
        self.active_key.as_deref()
    }

    /// Directly installs precomputed segments for `key` (useful for deterministic tests).
    pub fn set_ready(&mut self, key: String, segments: Vec<SpeechSegment>) {
        self.epoch = self.epoch.wrapping_add(1);
        self.active_key = Some(key);
        self.active_cfg = Some(VadConfig::default());
        self.segments = Some(Arc::new(segments));
        self.rx = None;
    }
}

#[cfg(test)]
#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
mod tests {
    use super::*;

    /// Synthesizes a speech-like voiced signal (160 Hz fundamental + harmonics) inside
    /// `intervals_ms` over a low-level broadband noise floor.
    fn synth_speech_signal(
        total_ms: usize,
        sr: u32,
        intervals_ms: &[(usize, usize)],
        noise_amp: f32,
    ) -> Vec<f32> {
        let total_samples = (total_ms * sr as usize) / 1000;
        let mut out = vec![0.0f32; total_samples];
        let mut seed = 0x1234_5678u32;
        for (i, slot) in out.iter_mut().enumerate() {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let white = ((seed >> 8) as f32 / 8_388_608.0) - 1.0;
            let mut v = white * noise_amp;
            let ms = (i * 1000) / sr as usize;
            if intervals_ms.iter().any(|&(a, b)| ms >= a && ms < b) {
                let t = i as f32 / sr as f32;
                let mut voice = 0.0f32;
                for k in 1..=8 {
                    voice += (2.0 * PI * 160.0 * k as f32 * t).sin() / (k as f32);
                }
                v += voice * 0.25;
            }
            *slot = v;
        }
        out
    }

    #[test]
    fn detects_speech_segments_merges_short_gaps_and_rejects_short_clicks() {
        let sr = 16_000u32;
        let samples = synth_speech_signal(
            4000,
            sr,
            &[(500, 900), (1000, 1400), (2000, 2080), (2600, 3200)],
            0.005,
        );
        let segs = detect_speech_segments(&samples, sr, VadConfig::default());
        assert_eq!(
            segs.len(),
            2,
            "expected 2 merged speech segments, got {segs:?}"
        );
        assert!((segs[0].start_ms - 500).abs() <= 40, "seg0={:?}", segs[0]);
        assert!((segs[0].end_ms - 1400).abs() <= 40, "seg0={:?}", segs[0]);
        assert!((segs[1].start_ms - 2600).abs() <= 40, "seg1={:?}", segs[1]);
        assert!((segs[1].end_ms - 3200).abs() <= 40, "seg1={:?}", segs[1]);

        // Streaming i16 path matches f32 path.
        let i16_samples: Vec<i16> = samples
            .iter()
            .map(|&s| (s.clamp(-1.0, 1.0) * 32_767.0) as i16)
            .collect();
        let i16_segs = detect_speech_segments_i16(&i16_samples, sr, VadConfig::default());
        assert_eq!(i16_segs.len(), 2);
    }

    #[test]
    fn broadband_white_noise_produces_no_speech_segments() {
        let sr = 16_000u32;
        let samples = synth_speech_signal(2000, sr, &[], 0.15);
        let segs = detect_speech_segments(&samples, sr, VadConfig::default());
        assert!(
            segs.is_empty(),
            "white noise should not trigger VAD: {segs:?}"
        );
    }

    #[test]
    fn snap_next_speech_segment_applies_lead_in_and_lead_out_padding() {
        let segs = vec![
            SpeechSegment {
                start_ms: 500,
                end_ms: 1400,
            },
            SpeechSegment {
                start_ms: 2600,
                end_ms: 3200,
            },
        ];
        let snapped = snap_next_speech_segment(&segs, 1500, 200, 300, 5000).expect("snapped");
        assert_eq!(snapped.start_ms, 2400);
        assert_eq!(snapped.end_ms, 3500);

        let clamped = snap_next_speech_segment(&segs, 2500, 200, 300, 3400).expect("clamped");
        assert_eq!(clamped.start_ms, 2500);
        assert_eq!(clamped.end_ms, 3400);

        assert!(snap_next_speech_segment(&segs, 3500, 200, 300, 5000).is_none());
        assert!(snap_next_speech_segment(&segs, i64::MAX, 200, 300, 5000).is_none());
    }

    #[test]
    fn async_vad_cache_runs_off_thread_and_caches_by_key_and_config() {
        let sr = 16_000u32;
        let samples = synth_speech_signal(2000, sr, &[(400, 1200)], 0.004);
        let mut cache = AsyncVadCache::new();
        cache.request_f32(
            "clip_a.wav".to_owned(),
            samples.clone(),
            sr,
            VadConfig::default(),
        );
        for _ in 0..200 {
            if cache.poll() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let segs = cache.segments().expect("VAD result ready");
        assert_eq!(segs.len(), 1);
        assert!((segs[0].start_ms - 400).abs() <= 40);
        assert!((segs[0].end_ms - 1200).abs() <= 40);

        // Requesting the same key + config again is a cache hit.
        cache.request_f32(
            "clip_a.wav".to_owned(),
            Vec::new(),
            sr,
            VadConfig::default(),
        );
        assert_eq!(cache.segments().map(<[SpeechSegment]>::len), Some(1));

        // Requesting the same key with a different VadConfig invalidates and recomputes.
        let custom_cfg = VadConfig {
            min_speech_ms: 2_000,
            ..VadConfig::default()
        };
        cache.request_f32("clip_a.wav".to_owned(), samples, sr, custom_cfg);
        assert!(cache.segments().is_none());
        for _ in 0..200 {
            if cache.poll() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(cache.segments().map(<[SpeechSegment]>::len), Some(0));
    }

    #[test]
    fn vad_sanitizes_nan_inf_low_sr_and_huge_config_without_panic() {
        let mut samples = synth_speech_signal(1000, 16_000, &[(200, 600)], 0.005);
        samples[10] = f32::NAN;
        samples[11] = f32::INFINITY;
        samples[12] = f32::NEG_INFINITY;
        let segs = detect_speech_segments(&samples, 16_000, VadConfig::default());
        assert_ne!(segs, []);

        // Low sample rate < 200 Hz returns empty safely.
        assert_eq!(
            detect_speech_segments(&samples, 100, VadConfig::default()),
            []
        );

        // Huge window_ms / hop_ms saturate without overflow.
        let huge_cfg = VadConfig {
            window_ms: usize::MAX,
            hop_ms: usize::MAX,
            ..VadConfig::default()
        };
        let _ = detect_speech_segments(&samples, 16_000, huge_cfg);
    }

    #[test]
    fn vad_config_nan_or_inf_thresholds_do_not_drop_speech() {
        let samples = synth_speech_signal(1_600, 16_000, &[(300, 1_100)], 0.005);
        let baseline = detect_speech_segments(&samples, 16_000, VadConfig::default());
        assert_eq!(baseline.len(), 1);

        let poisoned = VadConfig {
            energy_margin_db: f32::NAN,
            min_energy_db: f32::INFINITY,
            max_spectral_flatness: f32::NAN,
            max_zcr: f32::NEG_INFINITY,
            ..VadConfig::default()
        };
        let sanitized = detect_speech_segments(&samples, 16_000, poisoned);
        assert_eq!(sanitized, baseline);
    }

    #[test]
    fn vad_preserves_window_resolution_at_192khz_and_384khz() {
        let base_samples = synth_speech_signal(1_600, 16_000, &[(300, 1_100)], 0.005);
        let base = detect_speech_segments(&base_samples, 16_000, VadConfig::default());
        assert_eq!(base.len(), 1);

        // Construct fundamental-heavy harmonic voice (160 Hz + weak harmonics) over moderate noise;
        // a 1024-sample window at 384 kHz (2.7 ms, bin width 375 Hz) misses 160 Hz / 320 Hz below
        // bin 1 (375 Hz), whereas 8192 preserves ~21.3 ms window resolution.
        for sr in [192_000u32, 384_000] {
            let total = (1_600usize * sr as usize) / 1000;
            let mut sig = vec![0.0f32; total];
            let mut seed = 0x9E37_79B9u32;
            for (i, slot) in sig.iter_mut().enumerate() {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let white = ((seed >> 8) as f32 / 8_388_608.0) - 1.0;
                let mut v = white * 0.01;
                let ms = (i * 1000) / sr as usize;
                if (300..1_100).contains(&ms) {
                    let t = i as f32 / sr as f32;
                    v += (2.0 * PI * 160.0 * t).sin() * 0.30 + (2.0 * PI * 320.0 * t).sin() * 0.15;
                }
                *slot = v;
            }
            let segs = detect_speech_segments(&sig, sr, VadConfig::default());
            assert_eq!(segs.len(), 1, "sr={sr} segs={segs:?}");
            assert!(
                (segs[0].start_ms - base[0].start_ms).abs() <= 40,
                "sr={sr} start={:?} vs {:?}",
                segs[0],
                base[0]
            );
            assert!(
                (segs[0].end_ms - base[0].end_ms).abs() <= 40,
                "sr={sr} end={:?} vs {:?}",
                segs[0],
                base[0]
            );
        }
    }

    #[test]
    fn w14_async_vad_cache_sanitizes_nan_config_before_dedup() {
        let mut cache = AsyncVadCache::new();
        let samples = synth_speech_signal(800, 16_000, &[(200, 500)], 0.005);
        let nan_cfg = VadConfig {
            energy_margin_db: f32::NAN,
            min_energy_db: f32::INFINITY,
            max_spectral_flatness: f32::NAN,
            max_zcr: f32::NEG_INFINITY,
            ..VadConfig::default()
        };
        cache.request_f32("k1".to_owned(), samples.clone(), 16_000, nan_cfg);
        assert_eq!(cache.active_cfg, Some(nan_cfg.sanitized()));
        assert_eq!(cache.epoch, 1);
        // Repeated request with identical NaN config must dedup (`epoch` unchanged, no re-spawn).
        cache.request_f32("k1".to_owned(), samples.clone(), 16_000, nan_cfg);
        assert_eq!(cache.epoch, 1);
        let mut ready_f32 = false;
        for _ in 0..200 {
            if cache.poll() {
                ready_f32 = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(ready_f32 && cache.segments().is_some());

        let samples_i16: Vec<i16> = samples
            .iter()
            .map(|&v| (v * 32767.0).clamp(-32768.0, 32767.0) as i16)
            .collect();
        cache.request_i16("k2".to_owned(), samples_i16.clone(), 16_000, nan_cfg);
        let ep2 = cache.epoch;
        cache.request_i16("k2".to_owned(), samples_i16, 16_000, nan_cfg);
        assert_eq!(cache.epoch, ep2, "repeated i16 NaN config must dedup");
        for _ in 0..200 {
            if cache.poll() && cache.segments().is_some() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("expected async i16 VAD result for k2");
    }

    #[test]
    fn opus38_vad_handles_extreme_finite_f32_samples_without_nan_flatness() {
        let mut samples = synth_speech_signal(1_600, 16_000, &[(300, 1_100)], 0.005);
        // Inject huge finite floats (1e20 / f32::MAX) outside speech and inside a transient frame.
        samples[10] = 1e20_f32;
        samples[11] = -f32::MAX;
        samples[8_000] = 1e20_f32;
        let segs = detect_speech_segments(&samples, 16_000, VadConfig::default());
        assert!(
            !segs.is_empty(),
            "extreme finite f32 samples must not poison VAD flatness with NaN"
        );
    }
}
