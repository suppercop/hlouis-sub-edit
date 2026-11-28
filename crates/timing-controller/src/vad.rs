//! Pure-Rust voice activity detector (VAD) for smart subtitle timing.
//!
//! Analyses decoded mono audio off the UI thread using short-time RMS energy,
//! spectral flatness (Wiener entropy over the speech band), and zero-crossing
//! rate against an adaptive per-file noise floor. Detected speech segments are
//! cached per audio source and never block typing or UI frames.

use crate::TimeRangeMs;
use std::f32::consts::PI;
use std::sync::{mpsc, Arc};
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

/// Detects speech segments in mono `f32` PCM samples (`-1.0..=1.0`).
#[must_use]
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::too_many_lines
)]
pub fn detect_speech_segments(
    samples: &[f32],
    sample_rate: u32,
    cfg: VadConfig,
) -> Vec<SpeechSegment> {
    if samples.is_empty() || sample_rate == 0 {
        return Vec::new();
    }
    let sr = sample_rate as usize;
    let hop = (sr * cfg.hop_ms.max(1) / 1000).max(1);
    let raw_win = (sr * cfg.window_ms.max(5) / 1000).max(64);
    let fft_len = raw_win.clamp(128, 1024).next_power_of_two();
    if samples.len() < fft_len {
        return Vec::new();
    }

    let num_frames = (samples.len() - fft_len) / hop + 1;
    let window: Vec<f32> = (0..fft_len)
        .map(|i| 0.5 * (1.0 - (2.0 * PI * i as f32 / (fft_len - 1) as f32).cos()))
        .collect();

    // Speech band bin indices: 100 Hz .. 4000 Hz.
    let hz_per_bin = sample_rate as f32 / fft_len as f32;
    let bin_lo = ((100.0 / hz_per_bin).floor() as usize).clamp(1, fft_len / 2 - 1);
    let bin_hi = ((4_000.0 / hz_per_bin).ceil() as usize).clamp(bin_lo + 1, fft_len / 2);

    let mut energies_db = Vec::with_capacity(num_frames);
    let mut flatnesses = Vec::with_capacity(num_frames);
    let mut zcrs = Vec::with_capacity(num_frames);
    let mut re = vec![0.0f32; fft_len];
    let mut im = vec![0.0f32; fft_len];

    for f in 0..num_frames {
        let s0 = f * hop;
        let frame = &samples[s0..s0 + fft_len];

        let mut sum_sq = 0.0f32;
        let mut crossings = 0usize;
        let mut prev = frame[0];
        for (i, &x) in frame.iter().enumerate() {
            sum_sq += x * x;
            if i > 0 && ((x >= 0.0) != (prev >= 0.0)) {
                crossings += 1;
            }
            prev = x;
            re[i] = x * window[i];
            im[i] = 0.0;
        }
        let rms = (sum_sq / fft_len as f32).sqrt();
        let db = 20.0 * rms.max(1e-6).log10();
        let zcr = crossings as f32 / (fft_len - 1) as f32;

        fft_radix2(&mut re, &mut im);
        let flatness = spectral_flatness(&re, &im, bin_lo, bin_hi);

        energies_db.push(db);
        flatnesses.push(flatness);
        zcrs.push(zcr);
    }

    if energies_db.is_empty() {
        return Vec::new();
    }

    // Adaptive per-file noise floor from the 20th percentile of frame energies.
    let mut sorted_db = energies_db.clone();
    sorted_db.sort_unstable_by(f32::total_cmp);
    let n = sorted_db.len();
    let p20 = sorted_db[(n * 20) / 100];
    let p95 = sorted_db[(n * 95) / 100];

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
        if let Some(last) = merged.last_mut() {
            if seg.start_ms - last.end_ms < cfg.merge_gap_ms {
                last.end_ms = last.end_ms.max(seg.end_ms);
                continue;
            }
        }
        merged.push(seg);
    }

    // Drop segments shorter than `min_speech_ms` (default 150 ms).
    merged.retain(|seg| seg.duration_ms() >= cfg.min_speech_ms);
    merged
}

/// Convenience wrapper for mono `i16` PCM samples.
#[must_use]
pub fn detect_speech_segments_i16(
    samples: &[i16],
    sample_rate: u32,
    cfg: VadConfig,
) -> Vec<SpeechSegment> {
    let inv = 1.0 / 32_768.0f32;
    let mono: Vec<f32> = samples.iter().map(|&s| f32::from(s) * inv).collect();
    detect_speech_segments(&mono, sample_rate, cfg)
}

/// Finds the nearest speech segment after `prev_end_ms`, padded by `lead_in_ms` and `lead_out_ms`.
///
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

    // Find the first speech segment whose end extends meaningfully past `prev` (>= 50 ms).
    let seg = segments.iter().find(|s| s.end_ms > prev + 50)?;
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

/// In-place radix-2 Cooley-Tukey FFT (`re.len() == im.len()`, power of two).
#[allow(clippy::cast_precision_loss)]
fn fft_radix2(re: &mut [f32], im: &mut [f32]) {
    let n = re.len();
    debug_assert!(n.is_power_of_two() && im.len() == n);

    // Bit-reversal permutation.
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }

    // Butterfly stages.
    let mut len = 2usize;
    while len <= n {
        let half = len / 2;
        let angle = -2.0 * PI / len as f32;
        let wlen_re = angle.cos();
        let wlen_im = angle.sin();
        let mut i = 0usize;
        while i < n {
            let mut w_re = 1.0f32;
            let mut w_im = 0.0f32;
            for k in 0..half {
                let u_re = re[i + k];
                let u_im = im[i + k];
                let t_re = re[i + k + half] * w_re - im[i + k + half] * w_im;
                let t_im = re[i + k + half] * w_im + im[i + k + half] * w_re;
                re[i + k] = u_re + t_re;
                im[i + k] = u_im + t_im;
                re[i + k + half] = u_re - t_re;
                im[i + k + half] = u_im - t_im;
                let next_re = w_re * wlen_re - w_im * wlen_im;
                w_im = w_re * wlen_im + w_im * wlen_re;
                w_re = next_re;
            }
            i += len;
        }
        len <<= 1;
    }
}

/// Computes Wiener entropy (spectral flatness = geometric mean / arithmetic mean) across
/// frequency bins `bin_lo..bin_hi`. Returns a value in `[0.0, 1.0]`.
#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
fn spectral_flatness(re: &[f32], im: &[f32], bin_lo: usize, bin_hi: usize) -> f32 {
    let count = bin_hi.saturating_sub(bin_lo);
    if count == 0 {
        return 1.0;
    }
    let mut sum = 0.0f64;
    let mut log_sum = 0.0f64;
    for k in bin_lo..bin_hi {
        let p =
            (f64::from(re[k]) * f64::from(re[k]) + f64::from(im[k]) * f64::from(im[k])).max(1e-18);
        sum += p;
        log_sum += p.ln();
    }
    let arith = sum / count as f64;
    if arith <= 1e-18 {
        return 1.0;
    }
    let geom = (log_sum / count as f64).exp();
    (geom / arith).clamp(0.0, 1.0) as f32
}

/// Off-UI-thread voice activity detection cache keyed by audio source identifier.
///
/// Computing VAD runs on a background thread and never blocks typing or UI frames.
#[derive(Debug, Default)]
pub struct AsyncVadCache {
    active_key: Option<String>,
    segments: Option<Arc<Vec<SpeechSegment>>>,
    rx: Option<mpsc::Receiver<(String, Vec<SpeechSegment>)>>,
}

impl AsyncVadCache {
    /// Creates an empty VAD cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Clears cached segments (call when audio is closed).
    pub fn clear(&mut self) {
        self.active_key = None;
        self.segments = None;
        self.rx = None;
    }

    /// Spawns a background VAD analysis for mono `i16` samples if `key` is not already cached
    /// or in flight. Returns immediately without blocking the UI thread.
    pub fn request_i16(
        &mut self,
        key: String,
        samples: Vec<i16>,
        sample_rate: u32,
        cfg: VadConfig,
    ) {
        if self.active_key.as_deref() == Some(key.as_str()) {
            return;
        }
        self.active_key = Some(key.clone());
        self.segments = None;
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        let _ = thread::Builder::new()
            .name("hlouis-vad".to_owned())
            .spawn(move || {
                let segs = detect_speech_segments_i16(&samples, sample_rate, cfg);
                let _ = tx.send((key, segs));
            });
    }

    /// Spawns a background VAD analysis for mono `f32` samples if `key` is not already cached
    /// or in flight.
    pub fn request_f32(
        &mut self,
        key: String,
        samples: Vec<f32>,
        sample_rate: u32,
        cfg: VadConfig,
    ) {
        if self.active_key.as_deref() == Some(key.as_str()) {
            return;
        }
        self.active_key = Some(key.clone());
        self.segments = None;
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        let _ = thread::Builder::new()
            .name("hlouis-vad".to_owned())
            .spawn(move || {
                let segs = detect_speech_segments(&samples, sample_rate, cfg);
                let _ = tx.send((key, segs));
            });
    }

    /// Non-blocking poll for completed background VAD results. Returns `true` when new results
    /// became ready on this call.
    pub fn poll(&mut self) -> bool {
        let Some(ref rx) = self.rx else {
            return false;
        };
        match rx.try_recv() {
            Ok((key, segs)) => {
                if self.active_key.as_deref() == Some(key.as_str()) {
                    self.segments = Some(Arc::new(segs));
                }
                self.rx = None;
                true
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
        self.active_key = Some(key);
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
        // Segment 1: 500..900 ms + 100 ms gap + 1000..1400 ms -> merged into ~500..1400 ms.
        // Short click: 2000..2080 ms (80 ms < 150 ms) -> rejected.
        // Segment 2: 2600..3200 ms (separated by >250 ms gap) -> separate segment.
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
        // Previous line ends at 1500 ms -> snaps to second segment with lead-in 200, lead-out 300.
        let snapped = snap_next_speech_segment(&segs, 1500, 200, 300, 5000).expect("snapped");
        assert_eq!(snapped.start_ms, 2400);
        assert_eq!(snapped.end_ms, 3500);

        // Previous line ends at 2500 ms -> lead-in clamped to prev_end_ms (2500) so no overlap.
        let clamped = snap_next_speech_segment(&segs, 2500, 200, 300, 3400).expect("clamped");
        assert_eq!(clamped.start_ms, 2500);
        assert_eq!(clamped.end_ms, 3400);

        // Past all speech -> returns None.
        assert!(snap_next_speech_segment(&segs, 3500, 200, 300, 5000).is_none());
    }

    #[test]
    fn async_vad_cache_runs_off_thread_and_caches_by_key() {
        let sr = 16_000u32;
        let samples = synth_speech_signal(2000, sr, &[(400, 1200)], 0.004);
        let mut cache = AsyncVadCache::new();
        cache.request_f32("clip_a.wav".to_owned(), samples, sr, VadConfig::default());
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

        // Requesting the same key again is a cache hit (segments stay immediately available).
        cache.request_f32(
            "clip_a.wav".to_owned(),
            Vec::new(),
            sr,
            VadConfig::default(),
        );
        assert_eq!(cache.segments().map(<[SpeechSegment]>::len), Some(1));
    }
}
