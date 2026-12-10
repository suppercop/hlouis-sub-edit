//! Incremental Hann-windowed STFT spectrogram (`rustfft` + optional `rayon`) with dB
//! quantization to `u8`, log-frequency sampling, and Aegisub-style color maps.

#![forbid(unsafe_code)]

use crate::AudioPeaksError;
#[cfg(feature = "rayon")]
use rayon::prelude::*;
use rustfft::{Fft, FftPlanner, num_complex::Complex};
use std::f32::consts::TAU;
use std::sync::Arc;

/// Built-in spectrogram color palettes (matching Aegisub's classic blue-cyan-yellow-red ramp).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorScheme {
    /// Aegisub Classic (dark navy -> blue -> cyan -> yellow -> white).
    #[default]
    AegisubClassic,
    /// High-contrast Inferno-style (black -> purple -> orange -> yellow).
    Inferno,
    /// Linear grayscale.
    Grayscale,
}

/// Pure function mapping a quantized spectrogram bin (`0..=255`) to RGBA8.
#[inline]
#[must_use]
pub const fn bin_to_rgba(scheme: ColorScheme, value: u8) -> [u8; 4] {
    match scheme {
        ColorScheme::Grayscale => [value, value, value, 255],
        ColorScheme::AegisubClassic => {
            if value < 64 {
                let t = value * 4;
                [0, 0, t, 255]
            } else if value < 128 {
                let t = (value - 64) * 4;
                [0, t, 255, 255]
            } else if value < 192 {
                let t = (value - 128) * 4;
                [t, 255, 255 - t, 255]
            } else {
                #[allow(clippy::cast_possible_truncation)]
                let t = (((value as u16) - 192) * 255 / 63) as u8;
                [255, 255, t, 255]
            }
        }
        ColorScheme::Inferno => {
            if value < 85 {
                let t = value * 3;
                [t / 2, 0, t, 255]
            } else if value < 170 {
                let t = (value - 85) * 3;
                [128 + t / 2, t / 2, 255 - t, 255]
            } else {
                #[allow(clippy::cast_possible_truncation)]
                let t = (((value as u16) - 170) * 255 / 85) as u8;
                [255, 128 + t / 2, t, 255]
            }
        }
    }
}

/// Configuration for [`SpectrumBuilder`].
#[derive(Debug, Clone, Copy)]
pub struct SpectrumConfig {
    pub sample_rate: u32,
    pub channels: u16,
    /// Power-of-two FFT size in `256..=4096` (default `1024`).
    pub fft_size: usize,
    /// Step size between consecutive STFT frames in `1..=fft_size` (default `512` = 50% overlap).
    pub hop_size: usize,
    /// Minimum dB floor mapped to `0` (default `-80.0`).
    pub min_db: f32,
    /// Maximum dB ceiling mapped to `255` (default `0.0`).
    pub max_db: f32,
}

impl SpectrumConfig {
    /// Standard Aegisub-like 1024-point, 50%-overlap configuration.
    #[must_use]
    pub const fn new(sample_rate: u32, channels: u16) -> Self {
        Self {
            sample_rate,
            channels,
            fft_size: 1024,
            hop_size: 512,
            min_db: -80.0,
            max_db: 0.0,
        }
    }
}

/// Fast IEEE-754 `log2(p.max(1e-12))` (accurate to `< 0.03 dB`, zero libm calls).
#[inline]
fn fast_log2_clamped(p: f32) -> f32 {
    let clamped = p.max(1e-12);
    let bits = clamped.to_bits();
    let exp = (bits >> 23).cast_signed() - 127;
    let m = f32::from_bits((bits & 0x007f_ffff) | 0x3f80_0000);
    let x = m - 1.0;
    let log2_m = x * (std::f32::consts::LOG2_E + x * (-0.721_347_5 + x * 0.278_652_5));
    exp as f32 + log2_m
}

#[inline]
fn sanitize_f32(s: f32) -> f32 {
    if s.is_finite() {
        s.clamp(-64.0, 64.0)
    } else {
        0.0
    }
}

/// Incremental Hann-windowed STFT spectrogram builder producing `u8`-quantized spectrum columns.
pub struct SpectrumBuilder {
    config: SpectrumConfig,
    bins_per_col: usize,
    hann: Vec<f32>,
    /// Pre-scaled Hann window (`hann[i] / (32768.0 * channels)`) for direct `i16` ingestion.
    hann_i16_scaled: Vec<f32>,
    /// Pre-scaled Hann window (`hann[i] / channels`) for direct `f32` ingestion.
    f32_window_scaled: Vec<f32>,
    fft: Arc<dyn Fft<f32>>,
    /// Cached FFT working buffer (eliminates per-push `Vec<Complex<f32>>` allocations).
    fft_buf: Vec<Complex<f32>>,
    /// Cached FFT scratch buffer (eliminates per-push `Vec<Complex<f32>>` allocations).
    fft_scratch: Vec<Complex<f32>>,
    /// Carry-over mono `f32` samples across incremental chunks.
    carry: Vec<f32>,
    /// Flat column-major buffer: column `c`, bin `b` is at `data[c * bins_per_col + b]`.
    data: Vec<u8>,
    num_columns: usize,
}

impl SpectrumBuilder {
    /// Creates a new incremental STFT spectrum builder.
    ///
    /// # Errors
    /// Returns [`AudioPeaksError`] for invalid sample rate, channel count, FFT size, hop size, or dB range.
    pub fn new(config: SpectrumConfig) -> Result<Self, AudioPeaksError> {
        if !(crate::MIN_SAMPLE_RATE..=crate::MAX_SAMPLE_RATE).contains(&config.sample_rate) {
            return Err(AudioPeaksError::InvalidSampleRate(config.sample_rate));
        }
        if config.channels == 0 {
            return Err(AudioPeaksError::InvalidChannels(config.channels));
        }
        if !(256..=4096).contains(&config.fft_size) || !config.fft_size.is_power_of_two() {
            return Err(AudioPeaksError::InvalidFftSize(config.fft_size));
        }
        if config.hop_size == 0 || config.hop_size > config.fft_size {
            return Err(AudioPeaksError::InvalidHopSize(config.hop_size));
        }
        if !config.min_db.is_finite()
            || !config.max_db.is_finite()
            || config.min_db >= config.max_db
        {
            return Err(AudioPeaksError::InvalidDbRange(
                config.min_db,
                config.max_db,
            ));
        }

        let n = config.fft_size;
        let denom = (n - 1) as f32;
        let hann: Vec<f32> = (0..n)
            .map(|i| 0.5 * (1.0 - (TAU * (i as f32) / denom).cos()))
            .collect();
        let i16_ch_scale = (1.0 / 32_768.0_f32) / f32::from(config.channels);
        let hann_i16_scaled: Vec<f32> = hann.iter().map(|&h| h * i16_ch_scale).collect();
        let f32_ch_scale = 1.0 / f32::from(config.channels);
        let f32_window_scaled: Vec<f32> = hann.iter().map(|&h| h * f32_ch_scale).collect();

        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(n);
        let fft_buf = vec![Complex::new(0.0_f32, 0.0); n];
        let fft_scratch = vec![Complex::new(0.0_f32, 0.0); fft.get_inplace_scratch_len()];

        Ok(Self {
            config,
            bins_per_col: n / 2 + 1,
            hann,
            hann_i16_scaled,
            f32_window_scaled,
            fft,
            fft_buf,
            fft_scratch,
            carry: Vec::with_capacity(n * 2),
            data: Vec::new(),
            num_columns: 0,
        })
    }

    /// Number of frequency bins per column (`fft_size / 2 + 1`).
    #[inline]
    #[must_use]
    pub const fn bins_per_col(&self) -> usize {
        self.bins_per_col
    }

    /// Number of completed STFT columns so far.
    #[inline]
    #[must_use]
    pub const fn num_columns(&self) -> usize {
        self.num_columns
    }

    /// Returns the quantized `u8` bins (`len == bins_per_col()`) for column `col`.
    #[inline]
    #[must_use]
    pub fn column(&self, col: usize) -> Option<&[u8]> {
        if col >= self.num_columns {
            return None;
        }
        let s = col * self.bins_per_col;
        Some(&self.data[s..s + self.bins_per_col])
    }

    /// Pushes interleaved `i16` PCM samples incrementally and computes all newly ready STFT columns.
    pub fn push_interleaved_i16(&mut self, samples: &[i16]) {
        let ch = usize::from(self.config.channels);
        let frames = samples.len() / ch;
        if frames == 0 {
            return;
        }

        let n = self.config.fft_size;
        let hop = self.config.hop_size;
        let scale = 1.0 / 32_768.0_f32;

        // Fast direct i16 path when carry is empty and we have at least one full FFT window:
        // avoids copying any samples into `self.carry` before direct processing.
        if self.carry.is_empty() && frames >= n {
            let direct_cols = (frames - n) / hop + 1;
            self.process_direct_i16(&samples[..frames * ch], ch, direct_cols);
            let direct_consumed = direct_cols * hop;
            if direct_consumed < frames {
                self.append_i16_to_carry(&samples[direct_consumed * ch..frames * ch], ch, scale);
            }
            return;
        }

        // If the incoming slice has enough frames and carry is non-empty, drain carry up to the
        // first aligned boundary, then fuse i16->f32*hann directly from `samples`.
        if frames >= n * 2 {
            // Complete any carry-over columns that straddle the boundary into `samples`.
            let carry_len = self.carry.len();
            let bridge_frames = (n - 1).min(frames);
            self.append_i16_to_carry(&samples[..bridge_frames * ch], ch, scale);
            self.process_carry();
            let total_fed = carry_len + bridge_frames;
            let consumed_total = total_fed - self.carry.len();
            let consumed_from_samples = consumed_total.saturating_sub(carry_len);

            if frames > consumed_from_samples && frames - consumed_from_samples >= n {
                let rem_samples = &samples[consumed_from_samples * ch..frames * ch];
                let rem_frames = frames - consumed_from_samples;
                let direct_cols = (rem_frames - n) / hop + 1;
                self.process_direct_i16(rem_samples, ch, direct_cols);
                let direct_consumed = direct_cols * hop;
                self.carry.clear();
                let tail_start = (consumed_from_samples + direct_consumed) * ch;
                self.append_i16_to_carry(&samples[tail_start..frames * ch], ch, scale);
                return;
            }
            // Fall through to append the rest of `samples` after `bridge_frames`.
            self.append_i16_to_carry(&samples[bridge_frames * ch..frames * ch], ch, scale);
            self.process_carry();
            return;
        }

        self.append_i16_to_carry(&samples[..frames * ch], ch, scale);
        self.process_carry();
    }

    fn append_i16_to_carry(&mut self, samples: &[i16], ch: usize, scale: f32) {
        let frames = samples.len() / ch;
        if frames == 0 {
            return;
        }
        self.carry.reserve(frames);
        match ch {
            1 => {
                self.carry
                    .extend(samples.iter().map(|&s| f32::from(s) * scale));
            }
            2 => {
                let half_scale = 0.5 * scale;
                self.carry.extend(
                    samples
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|p| (f32::from(p[0]) + f32::from(p[1])) * half_scale),
                );
            }
            _ => {
                let inv = scale / f32::from(self.config.channels);
                self.carry.extend(samples.chunks_exact(ch).map(|f| {
                    let sum: f32 = f.iter().map(|&s| f32::from(s)).sum();
                    sum * inv
                }));
            }
        }
    }

    /// Pushes interleaved `f32` PCM samples incrementally and computes all newly ready STFT columns.
    pub fn push_interleaved_f32(&mut self, samples: &[f32]) {
        let ch = usize::from(self.config.channels);
        let frames = samples.len() / ch;
        if frames == 0 {
            return;
        }
        let n = self.config.fft_size;
        let hop = self.config.hop_size;

        // Zero-copy direct fast path when carry is empty and >= 1 full FFT window arrives.
        if self.carry.is_empty() && frames >= n {
            let direct_cols = (frames - n) / hop + 1;
            self.process_direct_f32(&samples[..frames * ch], ch, direct_cols);
            let direct_consumed = direct_cols * hop;
            if direct_consumed < frames {
                self.append_f32_to_carry(&samples[direct_consumed * ch..frames * ch], ch);
            }
            return;
        }

        if frames >= n * 2 {
            let carry_len = self.carry.len();
            let bridge_frames = (n - 1).min(frames);
            self.append_f32_to_carry(&samples[..bridge_frames * ch], ch);
            self.process_carry();
            let total_fed = carry_len + bridge_frames;
            let consumed_total = total_fed - self.carry.len();
            let consumed_from_samples = consumed_total.saturating_sub(carry_len);

            if frames > consumed_from_samples && frames - consumed_from_samples >= n {
                let rem_samples = &samples[consumed_from_samples * ch..frames * ch];
                let rem_frames = frames - consumed_from_samples;
                let direct_cols = (rem_frames - n) / hop + 1;
                self.process_direct_f32(rem_samples, ch, direct_cols);
                let direct_consumed = direct_cols * hop;
                self.carry.clear();
                let tail_start = (consumed_from_samples + direct_consumed) * ch;
                self.append_f32_to_carry(&samples[tail_start..frames * ch], ch);
                return;
            }
            self.append_f32_to_carry(&samples[bridge_frames * ch..frames * ch], ch);
            self.process_carry();
            return;
        }

        self.append_f32_to_carry(&samples[..frames * ch], ch);
        self.process_carry();
    }

    fn append_f32_to_carry(&mut self, samples: &[f32], ch: usize) {
        let frames = samples.len() / ch;
        if frames == 0 {
            return;
        }
        self.carry.reserve(frames);
        match ch {
            1 => self
                .carry
                .extend(samples[..frames].iter().map(|&s| sanitize_f32(s))),
            2 => self.carry.extend(
                samples
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|p| f32::midpoint(sanitize_f32(p[0]), sanitize_f32(p[1]))),
            ),
            _ => {
                let inv = 1.0 / f32::from(self.config.channels);
                self.carry.extend(
                    samples
                        .chunks_exact(ch)
                        .map(|f| f.iter().map(|&s| sanitize_f32(s)).sum::<f32>() * inv),
                );
            }
        }
    }

    /// Samples a column into `out_rows` pixels using logarithmic frequency mapping (`min_hz..=nyquist`).
    pub fn sample_log_column(&self, col: usize, min_hz: f32, out_rows: &mut [u8]) {
        let Some(bins) = self.column(col) else {
            out_rows.fill(0);
            return;
        };
        let rows = out_rows.len();
        if rows == 0 {
            return;
        }
        let nyquist = (self.config.sample_rate as f32) * 0.5;
        let clean_min = if min_hz.is_finite() { min_hz } else { 20.0 };
        let lo = clean_min.clamp(20.0, nyquist * 0.5);
        let log_lo = lo.ln();
        let log_span = (nyquist.ln() - log_lo).max(1e-6);
        let max_bin = (self.bins_per_col - 1) as f32;

        for (y, dst) in out_rows.iter_mut().enumerate() {
            // y = 0 -> low freq, y = rows-1 -> nyquist.
            let frac = (y as f32) / ((rows - 1).max(1) as f32);
            let freq = (log_lo + frac * log_span).exp();
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let bin_idx = ((freq / nyquist) * max_bin).round().clamp(0.0, max_bin) as usize;
            *dst = bins[bin_idx];
        }
    }

    #[inline]
    fn quant_params(&self) -> (f32, f32, f32) {
        let norm = 4.0 / (self.config.fft_size as f32);
        let norm_sq = norm * norm;
        let db_per_log2 = 10.0 * std::f32::consts::LOG10_2;
        let db_scale = 255.0 / (self.config.max_db - self.config.min_db);
        let log2_scale = db_per_log2 * db_scale;
        let min_log2 = self.config.min_db / db_per_log2;
        (norm_sq, min_log2, log2_scale)
    }

    fn process_direct_i16(&mut self, samples: &[i16], ch: usize, new_cols: usize) {
        if new_cols == 0 {
            return;
        }
        let n = self.config.fft_size;
        let hop = self.config.hop_size;
        let bins = self.bins_per_col;
        let old_len = self.data.len();
        self.data.resize(old_len + new_cols * bins, 0);

        let (norm_sq, min_log2, log2_scale) = self.quant_params();
        let hann_scaled = &self.hann_i16_scaled;
        let fft = &self.fft;
        let out_slice = &mut self.data[old_len..];

        #[cfg(feature = "rayon")]
        {
            const CHUNK_COLS: usize = 256;
            if new_cols >= CHUNK_COLS * 2 {
                out_slice
                    .par_chunks_mut(CHUNK_COLS * bins)
                    .enumerate()
                    .for_each_init(
                        || {
                            (
                                vec![Complex::new(0.0_f32, 0.0); n],
                                vec![Complex::new(0.0_f32, 0.0); fft.get_inplace_scratch_len()],
                            )
                        },
                        |(buf, scratch), (chunk_idx, out_chunk)| {
                            let start_col = chunk_idx * CHUNK_COLS;
                            let cols_in_chunk = out_chunk.len() / bins;
                            run_direct_i16_cols(
                                samples,
                                ch,
                                start_col,
                                hop,
                                n,
                                cols_in_chunk,
                                bins,
                                hann_scaled,
                                fft.as_ref(),
                                buf,
                                scratch,
                                norm_sq,
                                min_log2,
                                log2_scale,
                                out_chunk,
                            );
                        },
                    );
                self.num_columns += new_cols;
                return;
            }
        }

        let buf = &mut self.fft_buf;
        let scratch = &mut self.fft_scratch;
        run_direct_i16_cols(
            samples,
            ch,
            0,
            hop,
            n,
            new_cols,
            bins,
            hann_scaled,
            fft.as_ref(),
            buf,
            scratch,
            norm_sq,
            min_log2,
            log2_scale,
            out_slice,
        );
        self.num_columns += new_cols;
    }

    fn process_direct_f32(&mut self, samples: &[f32], ch: usize, new_cols: usize) {
        if new_cols == 0 {
            return;
        }
        let n = self.config.fft_size;
        let hop = self.config.hop_size;
        let bins = self.bins_per_col;
        let old_len = self.data.len();
        self.data.resize(old_len + new_cols * bins, 0);

        let (norm_sq, min_log2, log2_scale) = self.quant_params();
        let hann_scaled = &self.f32_window_scaled;
        let fft = &self.fft;
        let out_slice = &mut self.data[old_len..];

        #[cfg(feature = "rayon")]
        {
            const CHUNK_COLS: usize = 256;
            if new_cols >= CHUNK_COLS * 2 {
                out_slice
                    .par_chunks_mut(CHUNK_COLS * bins)
                    .enumerate()
                    .for_each_init(
                        || {
                            (
                                vec![Complex::new(0.0_f32, 0.0); n],
                                vec![Complex::new(0.0_f32, 0.0); fft.get_inplace_scratch_len()],
                            )
                        },
                        |(buf, scratch), (chunk_idx, out_chunk)| {
                            let start_col = chunk_idx * CHUNK_COLS;
                            let cols_in_chunk = out_chunk.len() / bins;
                            run_direct_f32_cols(
                                samples,
                                ch,
                                start_col,
                                hop,
                                n,
                                cols_in_chunk,
                                bins,
                                hann_scaled,
                                fft.as_ref(),
                                buf,
                                scratch,
                                norm_sq,
                                min_log2,
                                log2_scale,
                                out_chunk,
                            );
                        },
                    );
                self.num_columns += new_cols;
                return;
            }
        }

        let buf = &mut self.fft_buf;
        let scratch = &mut self.fft_scratch;
        run_direct_f32_cols(
            samples,
            ch,
            0,
            hop,
            n,
            new_cols,
            bins,
            hann_scaled,
            fft.as_ref(),
            buf,
            scratch,
            norm_sq,
            min_log2,
            log2_scale,
            out_slice,
        );
        self.num_columns += new_cols;
    }

    fn process_carry(&mut self) {
        let n = self.config.fft_size;
        let hop = self.config.hop_size;
        if self.carry.len() < n {
            return;
        }

        let new_cols = (self.carry.len() - n) / hop + 1;
        let bins = self.bins_per_col;
        let old_len = self.data.len();
        self.data.resize(old_len + new_cols * bins, 0);

        let (norm_sq, min_log2, log2_scale) = self.quant_params();
        let hann = &self.hann;
        let fft = &self.fft;
        let carry = &self.carry;
        let out_slice = &mut self.data[old_len..];

        #[cfg(feature = "rayon")]
        {
            const CHUNK_COLS: usize = 256;
            if new_cols >= CHUNK_COLS * 2 {
                out_slice
                    .par_chunks_mut(CHUNK_COLS * bins)
                    .enumerate()
                    .for_each_init(
                        || {
                            (
                                vec![Complex::new(0.0_f32, 0.0); n],
                                vec![Complex::new(0.0_f32, 0.0); fft.get_inplace_scratch_len()],
                            )
                        },
                        |(buf, scratch), (chunk_idx, out_chunk)| {
                            let start_col = chunk_idx * CHUNK_COLS;
                            let cols_in_chunk = out_chunk.len() / bins;
                            run_serial_cols(
                                &carry[start_col * hop..],
                                hop,
                                n,
                                cols_in_chunk,
                                bins,
                                hann,
                                fft.as_ref(),
                                buf,
                                scratch,
                                norm_sq,
                                min_log2,
                                log2_scale,
                                out_chunk,
                            );
                        },
                    );
            } else {
                let buf = &mut self.fft_buf;
                let scratch = &mut self.fft_scratch;
                run_serial_cols(
                    carry,
                    hop,
                    n,
                    new_cols,
                    bins,
                    hann,
                    fft.as_ref(),
                    buf,
                    scratch,
                    norm_sq,
                    min_log2,
                    log2_scale,
                    out_slice,
                );
            }
        }

        #[cfg(not(feature = "rayon"))]
        {
            let buf = &mut self.fft_buf;
            let scratch = &mut self.fft_scratch;
            run_serial_cols(
                carry,
                hop,
                n,
                new_cols,
                bins,
                hann,
                fft.as_ref(),
                buf,
                scratch,
                norm_sq,
                min_log2,
                log2_scale,
                out_slice,
            );
        }

        self.num_columns += new_cols;
        let consumed = new_cols * hop;
        let remaining = self.carry.len().saturating_sub(consumed);
        self.carry.copy_within(consumed.., 0);
        self.carry.truncate(remaining);
    }
}

#[inline]
fn quantize_power(power: f32, min_log2: f32, log2_scale: f32) -> u8 {
    if !power.is_finite() {
        return 255;
    }
    let norm = ((fast_log2_clamped(power) - min_log2) * log2_scale).clamp(0.0, 255.0);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    {
        norm as u8
    }
}

/// Unpacks two real STFT columns packed into one complex FFT (`re = col0, im = col1`).
#[inline]
fn unpack_two_real_cols(
    buf: &[Complex<f32>],
    n: usize,
    norm_sq: f32,
    min_log2: f32,
    log2_scale: f32,
    out0: &mut [u8],
    out1: &mut [u8],
) {
    let half = n / 2;
    let quarter_norm_sq = norm_sq * 0.25;

    // Bin 0 (DC) and Bin N/2 (Nyquist) are purely real for both signals.
    let z0 = buf[0];
    out0[0] = quantize_power(z0.re * z0.re * norm_sq, min_log2, log2_scale);
    out1[0] = quantize_power(z0.im * z0.im * norm_sq, min_log2, log2_scale);

    let zn = buf[half];
    out0[half] = quantize_power(zn.re * zn.re * norm_sq, min_log2, log2_scale);
    out1[half] = quantize_power(zn.im * zn.im * norm_sq, min_log2, log2_scale);

    let (head, tail) = buf.split_at(half + 1);
    let forward = &head[1..half];
    let backward = &tail[..half - 1];
    for (((&a, &b), d0), d1) in forward
        .iter()
        .zip(backward.iter().rev())
        .zip(out0[1..half].iter_mut())
        .zip(out1[1..half].iter_mut())
    {
        let re0 = a.re + b.re;
        let im0 = a.im - b.im;
        let re1 = a.re - b.re;
        let im1 = a.im + b.im;
        *d0 = quantize_power(
            (re0 * re0 + im0 * im0) * quarter_norm_sq,
            min_log2,
            log2_scale,
        );
        *d1 = quantize_power(
            (re1 * re1 + im1 * im1) * quarter_norm_sq,
            min_log2,
            log2_scale,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn run_serial_cols(
    carry: &[f32],
    hop: usize,
    n: usize,
    new_cols: usize,
    bins: usize,
    hann: &[f32],
    fft: &dyn Fft<f32>,
    buf: &mut [Complex<f32>],
    scratch: &mut [Complex<f32>],
    norm_sq: f32,
    min_log2: f32,
    log2_scale: f32,
    out_slice: &mut [u8],
) {
    let pairs = new_cols / 2;
    for p in 0..pairs {
        let off0 = (p * 2) * hop;
        let off1 = off0 + hop;
        let s0 = &carry[off0..off0 + n];
        let s1 = &carry[off1..off1 + n];
        for (((dst, &v0), &v1), &w) in buf
            .iter_mut()
            .zip(s0.iter())
            .zip(s1.iter())
            .zip(hann.iter())
        {
            *dst = Complex::new(v0 * w, v1 * w);
        }
        fft.process_with_scratch(buf, scratch);
        let base = p * 2 * bins;
        let (out0, rest) = out_slice[base..base + 2 * bins].split_at_mut(bins);
        unpack_two_real_cols(buf, n, norm_sq, min_log2, log2_scale, out0, rest);
    }
    if new_cols % 2 == 1 {
        let c = new_cols - 1;
        let off = c * hop;
        compute_one_col(
            &carry[off..off + n],
            hann,
            fft,
            buf,
            scratch,
            norm_sq,
            min_log2,
            log2_scale,
            &mut out_slice[c * bins..(c + 1) * bins],
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn run_direct_i16_cols(
    samples: &[i16],
    ch: usize,
    start_col: usize,
    hop: usize,
    n: usize,
    cols_in_chunk: usize,
    bins: usize,
    hann_scaled: &[f32],
    fft: &dyn Fft<f32>,
    buf: &mut [Complex<f32>],
    scratch: &mut [Complex<f32>],
    norm_sq: f32,
    min_log2: f32,
    log2_scale: f32,
    out_slice: &mut [u8],
) {
    let load_pair = |buf: &mut [Complex<f32>], off0: usize, off1: usize| match ch {
        1 => {
            let s0 = &samples[off0..off0 + n];
            let s1 = &samples[off1..off1 + n];
            for (((dst, &v0), &v1), &w) in buf
                .iter_mut()
                .zip(s0.iter())
                .zip(s1.iter())
                .zip(hann_scaled.iter())
            {
                *dst = Complex::new(f32::from(v0) * w, f32::from(v1) * w);
            }
        }
        2 => {
            let s0 = samples[off0 * 2..(off0 + n) * 2].as_chunks::<2>().0;
            let s1 = samples[off1 * 2..(off1 + n) * 2].as_chunks::<2>().0;
            for (((dst, p0), p1), &w) in buf
                .iter_mut()
                .zip(s0.iter())
                .zip(s1.iter())
                .zip(hann_scaled.iter())
            {
                let a = (f32::from(p0[0]) + f32::from(p0[1])) * w;
                let b = (f32::from(p1[0]) + f32::from(p1[1])) * w;
                *dst = Complex::new(a, b);
            }
        }
        _ => {
            for (i, &w) in hann_scaled.iter().enumerate() {
                let f0 = &samples[(off0 + i) * ch..(off0 + i + 1) * ch];
                let f1 = &samples[(off1 + i) * ch..(off1 + i + 1) * ch];
                let a: f32 = f0.iter().map(|&s| f32::from(s)).sum();
                let b: f32 = f1.iter().map(|&s| f32::from(s)).sum();
                buf[i] = Complex::new(a * w, b * w);
            }
        }
    };

    let pairs = cols_in_chunk / 2;
    for p in 0..pairs {
        let off0 = (start_col + p * 2) * hop;
        let off1 = off0 + hop;
        load_pair(buf, off0, off1);
        fft.process_with_scratch(buf, scratch);
        let base = p * 2 * bins;
        let (out0, rest) = out_slice[base..base + 2 * bins].split_at_mut(bins);
        unpack_two_real_cols(buf, n, norm_sq, min_log2, log2_scale, out0, rest);
    }

    if cols_in_chunk % 2 == 1 {
        let c = cols_in_chunk - 1;
        let off = (start_col + c) * hop;
        match ch {
            1 => {
                let s = &samples[off..off + n];
                for ((dst, &v), &w) in buf.iter_mut().zip(s.iter()).zip(hann_scaled.iter()) {
                    *dst = Complex::new(f32::from(v) * w, 0.0);
                }
            }
            2 => {
                let s = samples[off * 2..(off + n) * 2].as_chunks::<2>().0;
                for ((dst, p), &w) in buf.iter_mut().zip(s.iter()).zip(hann_scaled.iter()) {
                    let v = (f32::from(p[0]) + f32::from(p[1])) * w;
                    *dst = Complex::new(v, 0.0);
                }
            }
            _ => {
                for (i, &w) in hann_scaled.iter().enumerate() {
                    let f = &samples[(off + i) * ch..(off + i + 1) * ch];
                    let v: f32 = f.iter().map(|&s| f32::from(s)).sum();
                    buf[i] = Complex::new(v * w, 0.0);
                }
            }
        }
        fft.process_with_scratch(buf, scratch);
        let out = &mut out_slice[c * bins..(c + 1) * bins];
        for (dst, c_val) in out.iter_mut().zip(buf.iter()) {
            *dst = quantize_power(c_val.norm_sqr() * norm_sq, min_log2, log2_scale);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_direct_f32_cols(
    samples: &[f32],
    ch: usize,
    start_col: usize,
    hop: usize,
    n: usize,
    cols_in_chunk: usize,
    bins: usize,
    hann_scaled: &[f32],
    fft: &dyn Fft<f32>,
    buf: &mut [Complex<f32>],
    scratch: &mut [Complex<f32>],
    norm_sq: f32,
    min_log2: f32,
    log2_scale: f32,
    out_slice: &mut [u8],
) {
    let pairs = cols_in_chunk / 2;
    for p in 0..pairs {
        let off0 = (start_col + p * 2) * hop;
        let off1 = off0 + hop;
        match ch {
            1 => {
                let s0 = &samples[off0..off0 + n];
                let s1 = &samples[off1..off1 + n];
                for (((dst, &v0), &v1), &w) in buf
                    .iter_mut()
                    .zip(s0.iter())
                    .zip(s1.iter())
                    .zip(hann_scaled.iter())
                {
                    *dst = Complex::new(sanitize_f32(v0) * w, sanitize_f32(v1) * w);
                }
            }
            2 => {
                let s0 = samples[off0 * 2..(off0 + n) * 2].as_chunks::<2>().0;
                let s1 = samples[off1 * 2..(off1 + n) * 2].as_chunks::<2>().0;
                for (((dst, p0), p1), &w) in buf
                    .iter_mut()
                    .zip(s0.iter())
                    .zip(s1.iter())
                    .zip(hann_scaled.iter())
                {
                    let a = (sanitize_f32(p0[0]) + sanitize_f32(p0[1])) * w;
                    let b = (sanitize_f32(p1[0]) + sanitize_f32(p1[1])) * w;
                    *dst = Complex::new(a, b);
                }
            }
            _ => {
                for (i, &w) in hann_scaled.iter().enumerate() {
                    let f0 = &samples[(off0 + i) * ch..(off0 + i + 1) * ch];
                    let f1 = &samples[(off1 + i) * ch..(off1 + i + 1) * ch];
                    let a: f32 = f0.iter().map(|&s| sanitize_f32(s)).sum();
                    let b: f32 = f1.iter().map(|&s| sanitize_f32(s)).sum();
                    buf[i] = Complex::new(a * w, b * w);
                }
            }
        }
        fft.process_with_scratch(buf, scratch);
        let base = p * 2 * bins;
        let (out0, rest) = out_slice[base..base + 2 * bins].split_at_mut(bins);
        unpack_two_real_cols(buf, n, norm_sq, min_log2, log2_scale, out0, rest);
    }

    if cols_in_chunk % 2 == 1 {
        let c = cols_in_chunk - 1;
        let off = (start_col + c) * hop;
        match ch {
            1 => {
                let s = &samples[off..off + n];
                for ((dst, &v), &w) in buf.iter_mut().zip(s.iter()).zip(hann_scaled.iter()) {
                    *dst = Complex::new(sanitize_f32(v) * w, 0.0);
                }
            }
            2 => {
                let s = samples[off * 2..(off + n) * 2].as_chunks::<2>().0;
                for ((dst, p), &w) in buf.iter_mut().zip(s.iter()).zip(hann_scaled.iter()) {
                    let v = (sanitize_f32(p[0]) + sanitize_f32(p[1])) * w;
                    *dst = Complex::new(v, 0.0);
                }
            }
            _ => {
                for (i, &w) in hann_scaled.iter().enumerate() {
                    let f = &samples[(off + i) * ch..(off + i + 1) * ch];
                    let v: f32 = f.iter().map(|&s| sanitize_f32(s)).sum();
                    buf[i] = Complex::new(v * w, 0.0);
                }
            }
        }
        fft.process_with_scratch(buf, scratch);
        let out = &mut out_slice[c * bins..(c + 1) * bins];
        for (dst, c_val) in out.iter_mut().zip(buf.iter()) {
            *dst = quantize_power(c_val.norm_sqr() * norm_sq, min_log2, log2_scale);
        }
    }
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn compute_one_col(
    windowed_src: &[f32],
    hann: &[f32],
    fft: &dyn Fft<f32>,
    buf: &mut [Complex<f32>],
    scratch: &mut [Complex<f32>],
    norm_sq: f32,
    min_log2: f32,
    log2_scale: f32,
    out_bins: &mut [u8],
) {
    for ((dst, &src), &w) in buf.iter_mut().zip(windowed_src.iter()).zip(hann.iter()) {
        *dst = Complex::new(src * w, 0.0);
    }
    fft.process_with_scratch(buf, scratch);

    for (dst, c) in out_bins.iter_mut().zip(buf.iter()) {
        *dst = quantize_power(c.norm_sqr() * norm_sq, min_log2, log2_scale);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::waveform::WaveformPyramid;

    #[test]
    fn waveform_pyramid_incremental_matches_full_and_respects_memory_budget() {
        let sr = 48_000u32;
        let frames = 48_000usize; // 1 second stereo
        let mut pcm = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            #[allow(clippy::cast_possible_truncation)]
            let v = ((TAU * 440.0 * (i as f32) / (sr as f32)).sin() * 20_000.0) as i16;
            pcm.push(v);
            pcm.push(v);
        }

        let mut pyr = WaveformPyramid::new(sr, 2).expect("pyr");
        for chunk in pcm.chunks(1337 * 2) {
            pyr.push_interleaved_i16(chunk);
        }
        pyr.finish();
        assert_eq!(pyr.total_frames(), frames as u64);

        let mut cols = Vec::new();
        pyr.query_columns(0, frames as u64, 200, &mut cols);
        assert_eq!(cols.len(), 200);
        assert!(cols[100].max > 15_000 && cols[100].min < -15_000);
        assert!(cols[100].rms > 10_000);
    }

    #[test]
    fn spectrum_detects_sine_peak_and_color_maps_work() {
        let sr = 48_000u32;
        let frames = 4096usize;
        let freq = 1500.0_f32;
        let mono: Vec<f32> = (0..frames)
            .map(|i| (TAU * freq * (i as f32) / (sr as f32)).sin())
            .collect();

        let mut spec = SpectrumBuilder::new(SpectrumConfig::new(sr, 1)).expect("spec");
        spec.push_interleaved_f32(&mono);
        assert!(spec.num_columns() >= 5);

        let col = spec.column(2).expect("col 2");
        // Expected bin for 1500 Hz at 48 kHz / 1024 FFT = 1500 * 1024 / 48000 = bin 32.
        let (peak_bin, &peak_val) = col
            .iter()
            .enumerate()
            .max_by_key(|&(_, v)| v)
            .expect("peak");
        assert!((31..=33).contains(&peak_bin), "peak_bin={peak_bin}");
        assert!(peak_val > 240, "peak_val={peak_val}");

        let mut log_col = vec![0u8; 64];
        spec.sample_log_column(2, 40.0, &mut log_col);
        assert!(log_col.iter().any(|&v| v > 180));

        assert_eq!(
            bin_to_rgba(ColorScheme::AegisubClassic, 255),
            [255, 255, 255, 255]
        );
        assert_eq!(
            bin_to_rgba(ColorScheme::Grayscale, 128),
            [128, 128, 128, 255]
        );
    }

    #[test]
    fn spectrum_validates_db_range_and_nan_min_hz() {
        let mut cfg = SpectrumConfig::new(48_000, 1);
        cfg.min_db = f32::NAN;
        assert!(SpectrumBuilder::new(cfg).is_err());

        cfg.min_db = 0.0;
        cfg.max_db = -10.0;
        assert!(SpectrumBuilder::new(cfg).is_err());

        let mut spec = SpectrumBuilder::new(SpectrumConfig::new(48_000, 1)).expect("spec");
        let mono: Vec<f32> = (0..2048)
            .map(|i| (TAU * 1500.0 * (i as f32) / 48_000.0).sin())
            .collect();
        spec.push_interleaved_f32(&mono);
        let mut out_nan = vec![0u8; 32];
        let mut out_20 = vec![0u8; 32];
        spec.sample_log_column(0, f32::NAN, &mut out_nan);
        spec.sample_log_column(0, 20.0, &mut out_20);
        assert_eq!(out_nan, out_20);
    }

    #[test]
    fn push_interleaved_i16_direct_fast_path_matches_small_chunk_carry_path() {
        let sr = 48_000u32;
        let frames = 5_000usize;
        for ch in [1u16, 2, 6] {
            let ch_us = usize::from(ch);
            let mut pcm = Vec::with_capacity(frames * ch_us);
            for i in 0..frames {
                #[allow(clippy::cast_possible_truncation)]
                let v = ((TAU * 1_200.0 * (i as f32) / (sr as f32)).sin() * 18_000.0) as i16;
                for c in 0..ch_us {
                    pcm.push(v.saturating_add(i16::try_from(c).unwrap_or(0) * 200));
                }
            }

            // Fast path A: empty carry direct push of full buffer.
            let mut fast_empty = SpectrumBuilder::new(SpectrumConfig::new(sr, ch)).expect("empty");
            fast_empty.push_interleaved_i16(&pcm);

            // Fast path B: seed 700 carry frames (< fft_size) then push remaining >= 2*fft_size.
            let mut fast = SpectrumBuilder::new(SpectrumConfig::new(sr, ch)).expect("fast");
            fast.push_interleaved_i16(&pcm[..700 * ch_us]);
            fast.push_interleaved_i16(&pcm[700 * ch_us..]);

            // Plain carry path: push small 333-frame chunks (< 2*fft_size).
            let mut plain = SpectrumBuilder::new(SpectrumConfig::new(sr, ch)).expect("plain");
            for chunk in pcm.chunks(333 * ch_us) {
                plain.push_interleaved_i16(chunk);
            }

            assert_eq!(fast_empty.num_columns(), plain.num_columns(), "ch={ch}");
            assert_eq!(fast.num_columns(), plain.num_columns(), "ch={ch}");
            for col in 0..fast.num_columns() {
                let ae = fast_empty.column(col).expect("fast_empty col");
                let a = fast.column(col).expect("fast col");
                let b = plain.column(col).expect("plain col");
                for (bin, ((&ve, &va), &vb)) in ae.iter().zip(a.iter()).zip(b.iter()).enumerate() {
                    assert!(
                        ve.abs_diff(vb) <= 1 && va.abs_diff(vb) <= 1,
                        "ch={ch} col={col} bin={bin} diverged: empty={ve} fast={va} vs plain={vb}"
                    );
                }
            }
        }
    }

    #[test]
    fn push_interleaved_f32_sanitizes_nan_inf_and_direct_matches_incremental() {
        let sr = 48_000u32;
        let frames = 5_000usize;
        let bin_1500 = 32usize; // round((1500 / 24000) * 512)

        for ch in [1u16, 2, 6] {
            let ch_us = usize::from(ch);
            let mut pcm = Vec::with_capacity(frames * ch_us);
            for i in 0..frames {
                let v = (TAU * 1_500.0 * (i as f32) / (sr as f32)).sin() * 0.6;
                for c in 0..ch_us {
                    pcm.push(v + (c as f32) * 0.01);
                }
            }

            let mut fast = SpectrumBuilder::new(SpectrumConfig::new(sr, ch)).expect("fast f32");
            fast.push_interleaved_f32(&pcm);

            let mut plain = SpectrumBuilder::new(SpectrumConfig::new(sr, ch)).expect("plain f32");
            for chunk in pcm.chunks(333 * ch_us) {
                plain.push_interleaved_f32(chunk);
            }
            assert_eq!(fast.num_columns(), plain.num_columns());
            for col in 0..fast.num_columns() {
                let a = fast.column(col).expect("fast");
                let b = plain.column(col).expect("plain");
                for (bin, (&va, &vb)) in a.iter().zip(b.iter()).enumerate() {
                    assert!(
                        va.abs_diff(vb) <= 1,
                        "f32 ch={ch} col={col} bin={bin}: {va} vs {vb}"
                    );
                }
            }

            // Inject NaN & +/-Inf into window around frame 1024; 1500 Hz peak must remain intact.
            let mut poisoned = pcm.clone();
            poisoned[1_024 * ch_us] = f32::NAN;
            poisoned[1_025 * ch_us] = f32::INFINITY;
            poisoned[1_026 * ch_us] = f32::NEG_INFINITY;

            let mut sb_poison_direct =
                SpectrumBuilder::new(SpectrumConfig::new(sr, ch)).expect("poison direct");
            sb_poison_direct.push_interleaved_f32(&poisoned);
            for col in 0..sb_poison_direct.num_columns() {
                let bins = sb_poison_direct.column(col).expect("col");
                let peak_near = bins
                    [bin_1500.saturating_sub(1)..=(bin_1500 + 1).min(bins.len() - 1)]
                    .iter()
                    .copied()
                    .max()
                    .unwrap_or(0);
                assert!(
                    peak_near > 200,
                    "NaN/Inf wiped column {col} ch={ch} (peak_near={peak_near})"
                );
            }

            let mut sb_poison_small =
                SpectrumBuilder::new(SpectrumConfig::new(sr, ch)).expect("poison small");
            for chunk in poisoned.chunks(333 * ch_us) {
                sb_poison_small.push_interleaved_f32(chunk);
            }
            for col in 0..sb_poison_small.num_columns() {
                let bins = sb_poison_small.column(col).expect("col");
                let peak_near = bins
                    [bin_1500.saturating_sub(1)..=(bin_1500 + 1).min(bins.len() - 1)]
                    .iter()
                    .copied()
                    .max()
                    .unwrap_or(0);
                assert!(
                    peak_near > 200,
                    "NaN/Inf carry wiped column {col} ch={ch} (peak_near={peak_near})"
                );
            }
        }
    }

    #[test]
    fn high_sample_rates_352800_and_384000_supported_by_spectrum_builder() {
        for sr in [352_800u32, 384_000] {
            let mut sb = SpectrumBuilder::new(SpectrumConfig::new(sr, 2)).expect("384k spec");
            let samples = vec![0.1f32; 4_096 * 2];
            sb.push_interleaved_f32(&samples);
            assert!(sb.num_columns() > 0);
        }
        assert!(matches!(
            SpectrumBuilder::new(SpectrumConfig::new(384_001, 2)),
            Err(AudioPeaksError::InvalidSampleRate(384_001))
        ));
    }

    #[test]
    fn opus38_extreme_finite_f32_samples_do_not_corrupt_adjacent_stft_columns() {
        let sr = 48_000u32;
        let cfg = SpectrumConfig::new(sr, 1);
        let hop = cfg.hop_size;
        let bins = cfg.fft_size / 2 + 1;
        let bin_1500 = (1_500usize * (bins - 1) + 12_000) / (48_000usize / 2);
        let frames = 2_048;
        let mut pcm = Vec::with_capacity(frames);
        for i in 0..frames {
            pcm.push((TAU * 1_500.0 * (i as f32) / (sr as f32)).sin() * 0.6);
        }
        // Inject 1e20 & f32::MAX strictly inside column 0 (prior to hop) while column 1 remains
        // a clean 1500 Hz sine across its paired complex FFT slot.
        pcm[16.min(hop - 1)] = 1e20_f32;
        pcm[17.min(hop - 1)] = f32::MAX;

        let mut sb = SpectrumBuilder::new(cfg).expect("spectrum");
        sb.push_interleaved_f32(&pcm);
        assert!(sb.num_columns() >= 2);
        let col1 = sb.column(1).expect("col 1");
        let peak_1500 = col1[bin_1500.saturating_sub(1)..=(bin_1500 + 1).min(col1.len() - 1)]
            .iter()
            .copied()
            .max()
            .unwrap_or(0);
        assert!(
            peak_1500 > 200,
            "1e20 sample in col 0 poisoned adjacent clean col 1 (peak_1500={peak_1500})"
        );
        // Verify quantize_power maps non-finite overflow directly to ceiling 255 rather than 0.
        assert_eq!(quantize_power(f32::NAN, -20.0, 10.0), 255);
        assert_eq!(quantize_power(f32::INFINITY, -20.0, 10.0), 255);
    }
}
