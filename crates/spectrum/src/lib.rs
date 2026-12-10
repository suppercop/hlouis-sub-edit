//! Tiled audio spectrogram renderer for the audio view, matching Aegisub 3.5.1's
//! `AudioRendererSpectrum` (`src/audio_renderer_spectrum.cpp`):
//!
//! - Hann-windowed FFT (`rustfft`) with Aegisub quality presets (`Regular`, `Better`, `High`,
//!   `Insane`) and logarithmic/power frequency-intensity derivation curve.
//! - Multi-resolution tile cache keyed by `(zoom_level, tile_index)` for O(1) zero-allocation
//!   scrolling (`< 0.2 ms` per viewport scroll).
//! - Colour mapping via [`SpectrumColorScheme`] (`IcyBlue`, `Green`, `ThemePalette`) integrated
//!   with [`theme::Palette`].

#![forbid(unsafe_code)]
#![allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use rayon::prelude::*;
use rustfft::{FftPlanner, num_complex::Complex};
use std::collections::HashMap;
use std::f32::consts::{LN_10, PI};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use theme::{Palette, Rgba8};

pub mod tiled_gpu;
pub use tiled_gpu::{
    AsyncSpectrumTileWorker, FallbackTileSlice, GPU_BASE_HOP_SAMPLES, GPU_TILE_BINS, GPU_TILE_COLS,
    GpuSpectrumTile, GpuTileKey, SPECTRUM_WGSL, SpectrumShaderUniforms, TilePcmReader,
    TiledSpectrumLru, compute_gpu_tile_with, eval_spectrum_pixel_cpu, hop_samples_for_bucket,
    zoom_bucket_for,
};

/// Width of each cached spectrum tile in horizontal columns (pixels).
pub const TILE_WIDTH: usize = 256;

/// Derivation scale (gain) used by the editor. Speech recorded at a normal level (around
/// -25 dBFS RMS) is barely lit at scale `1.0` (about 10% of the speech band), which paints a
/// dim strip at the bottom of the view; `20.0` lifts quiet speech and formants into bright cyan
/// while silence remains at index `0` (`(0, 0, 0)`) and peaks still saturate crisply.
pub const DEFAULT_DERIVATION_SCALE: f32 = 20.0;

/// Aegisub-compatible spectrum quality presets (`src/audio_renderer_spectrum.cpp`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SpectrumQuality {
    /// 256-point FFT, stride 1024 samples (~21.3 ms @ 48 kHz) — fastest overview.
    Regular,
    /// 512-point FFT, stride 512 samples (~10.7 ms @ 48 kHz).
    Better,
    /// 1024-point FFT, stride 256 samples (~5.3 ms @ 48 kHz).
    High,
    /// 2048-point FFT, stride 128 samples (~2.7 ms @ 48 kHz).
    Insane,
}

impl SpectrumQuality {
    /// FFT window length in samples (power of two).
    #[must_use]
    pub const fn fft_size(self) -> usize {
        match self {
            Self::Regular => 256,
            Self::Better => 512,
            Self::High => 1024,
            Self::Insane => 2048,
        }
    }

    /// Number of unique frequency bins (`fft_size / 2`).
    #[must_use]
    pub const fn freq_bins(self) -> usize {
        self.fft_size() / 2
    }

    /// Maps Aegisub/preferences integer preset (`0..=3`) to [`SpectrumQuality`].
    #[must_use]
    pub const fn from_u8(quality: u8) -> Self {
        match quality {
            0 => Self::Regular,
            1 => Self::Better,
            2 => Self::High,
            _ => Self::Insane,
        }
    }

    /// Converts [`SpectrumQuality`] back to integer preset (`0..=3`).
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::Regular => 0,
            Self::Better => 1,
            Self::High => 2,
            Self::Insane => 3,
        }
    }

    /// Default sample hop between adjacent FFT columns at zoom level 0.
    #[must_use]
    pub const fn base_hop(self) -> usize {
        match self {
            Self::Regular => 1024,
            Self::Better => 512,
            Self::High => 256,
            Self::Insane => 128,
        }
    }
}

/// Colour schemes matching Aegisub 3.5.1 (`src/audio_colorscheme.cpp`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SpectrumColorScheme {
    /// Aegisub "Icy Blue" gradient (pitch-black silence -> cobalt -> bright cyan -> aqua-mint -> white hot).
    #[default]
    IcyBlue,
    /// Aegisub classic "Green" gradient (black -> forest green -> bright yellow-green -> white).
    Green,
    /// Derived from active [`theme::Palette`] (respects Light / Dark / `EyeComfort`).
    ThemePalette,
    /// Modern perceptual, eye-comfort-friendly gradient (deep slate -> indigo-teal -> amber -> soft cream).
    Perceptual,
}

/// 256-entry RGBA lookup table for instant O(1) pixel colouring.
#[derive(Debug, Clone)]
pub struct ColorLut {
    pub normal: [Rgba8; 256],
    pub selected: [Rgba8; 256],
}

impl ColorLut {
    /// Builds a 256-entry colour LUT for `scheme` and active `palette`.
    #[must_use]
    pub fn build(scheme: SpectrumColorScheme, palette: &Palette) -> Self {
        let mut normal = [Rgba8::rgb(0, 0, 0); 256];
        let mut selected = [Rgba8::rgb(0, 0, 0); 256];
        for i in 0..256usize {
            let t = i as f32 / 255.0;
            let c = match scheme {
                SpectrumColorScheme::IcyBlue => icy_blue_color(t),
                SpectrumColorScheme::Green => green_color(t),
                SpectrumColorScheme::ThemePalette => {
                    // Reach the full waveform colour at two thirds of the range so mid-level
                    // energy (speech harmonics) is clearly visible against the background.
                    lerp_rgba(palette.audio_bg, palette.audio_waveform, (t * 1.5).min(1.0))
                }
                SpectrumColorScheme::Perceptual => perceptual_color(t, palette),
            };
            normal[i] = c;
            selected[i] = if scheme == SpectrumColorScheme::IcyBlue {
                icy_blue_selected_color(t)
            } else {
                let sel_mix = if scheme == SpectrumColorScheme::Perceptual {
                    0.22
                } else {
                    0.35
                };
                lerp_rgba(c, palette.audio_selection, sel_mix)
            };
        }
        Self { normal, selected }
    }
}

fn sample_color_stops(stops: &[(f32, Rgba8)], t: f32) -> Rgba8 {
    let t = t.clamp(0.0, 1.0);
    for w in stops.windows(2) {
        let (t0, c0) = w[0];
        let (t1, c1) = w[1];
        if t <= t1 {
            let local = ((t - t0) / (t1 - t0).max(f32::EPSILON)).clamp(0.0, 1.0);
            return lerp_rgba(c0, c1, local);
        }
    }
    stops[stops.len() - 1].1
}

/// High-contrast Aegisub "Icy Blue" spectrum ramp: pitch-black silence, midnight navy ambient
/// floor, rich cobalt formants, bright electric cyan speech harmonics, luminous aqua-mint, and
/// crisp white peaks.
fn icy_blue_color(t: f32) -> Rgba8 {
    const STOPS: [(f32, Rgba8); 6] = [
        (0.00, Rgba8::rgb(0, 0, 0)),
        (0.14, Rgba8::rgb(4, 8, 40)),
        (0.36, Rgba8::rgb(18, 66, 200)),
        (0.62, Rgba8::rgb(44, 212, 255)),
        (0.84, Rgba8::rgb(168, 255, 240)),
        (1.00, Rgba8::rgb(255, 255, 255)),
    ];
    sample_color_stops(&STOPS, t)
}

/// Dedicated vivid Aegisub "Icy Blue" selection ramp: deep purple silence transitioning cleanly
/// through indigo-cobalt into bright electric cyan and white peaks (no muddy grey washout).
fn icy_blue_selected_color(t: f32) -> Rgba8 {
    const STOPS: [(f32, Rgba8); 6] = [
        (0.00, Rgba8::rgb(44, 30, 96)),
        (0.16, Rgba8::rgb(52, 38, 118)),
        (0.40, Rgba8::rgb(48, 86, 202)),
        (0.66, Rgba8::rgb(68, 224, 255)),
        (0.86, Rgba8::rgb(188, 255, 255)),
        (1.00, Rgba8::rgb(255, 255, 255)),
    ];
    sample_color_stops(&STOPS, t)
}

fn green_color(t: f32) -> Rgba8 {
    let t = t.clamp(0.0, 1.0);
    if t < 0.6 {
        let k = t / 0.6;
        Rgba8::rgb((k * 40.0) as u8, (k * 210.0) as u8, (k * 30.0) as u8)
    } else {
        let k = (t - 0.6) / 0.4;
        Rgba8::rgb(
            (40.0 + k * 215.0) as u8,
            (210.0 + k * 45.0) as u8,
            (30.0 + k * 200.0) as u8,
        )
    }
}

/// Modern, theme-harmonious high-contrast spectrum ramp for speech timing:
/// derives smoothly from `palette.spectrum_stops` (dark acoustic silence floor rising through
/// cerulean-teal into bright amber-gold formants and crisp ivory peaks across Light, Dark, and
/// `EyeComfort` palettes).
fn perceptual_color(t: f32, palette: &Palette) -> Rgba8 {
    let s = &palette.spectrum_stops;
    let peak = Rgba8::rgb(
        s[4].r.saturating_add(11),
        s[4].g.saturating_add(10),
        s[4].b.saturating_add(14),
    );
    let stops: [(f32, Rgba8); 6] = [
        (0.00, s[0]),
        (0.18, s[1]),
        (0.40, s[2]),
        (0.66, s[3]),
        (0.88, s[4]),
        (1.00, peak),
    ];
    sample_color_stops(&stops, t)
}

fn lerp_rgba(a: Rgba8, b: Rgba8, t: f32) -> Rgba8 {
    let t = t.clamp(0.0, 1.0);
    let inv = 1.0 - t;
    Rgba8::rgb(
        (f32::from(a.r) * inv + f32::from(b.r) * t) as u8,
        (f32::from(a.g) * inv + f32::from(b.g) * t) as u8,
        (f32::from(a.b) * inv + f32::from(b.b) * t) as u8,
    )
}

#[inline]
fn hann_window(size: usize) -> Vec<f32> {
    let denom = size.saturating_sub(1).max(1) as f32;
    (0..size)
        .map(|i| 0.5 * (1.0 - (2.0 * PI * i as f32 / denom).cos()))
        .collect()
}

/// Fast IEEE-754 `log10(v)` for positive `v` (zero libm calls).
#[inline]
pub(crate) fn fast_log10(v: f32) -> f32 {
    let clamped = v.max(1e-12);
    let bits = clamped.to_bits();
    let exp = (bits >> 23).cast_signed() - 127;
    let m = f32::from_bits((bits & 0x007f_ffff) | 0x3f80_0000);
    let x = m - 1.0;
    let log2_m = x * (std::f32::consts::LOG2_E + x * (-0.721_347_5 + x * 0.278_652_5));
    (exp as f32 + log2_m) * std::f32::consts::LOG10_2
}

/// Fast IEEE-754 `10 * log10(p)` for positive `p` (accurate to `< 0.03 dB`, zero libm calls).
#[inline]
fn fast_power_db(p: f32) -> f32 {
    10.0 * fast_log10(p)
}

/// Fast quantized `(fast_log10(1.0 + m) * 96.0).clamp(0.0, 255.0) as u8` with folded constant.
#[inline]
fn fast_log1p_to_u8(m: f32) -> u8 {
    const LOG2_TO_U8: f32 = 96.0 * std::f32::consts::LOG10_2;
    let v = (1.0 + m).max(1.0);
    let bits = v.to_bits();
    let exp = (bits >> 23).cast_signed() - 127;
    let mant = f32::from_bits((bits & 0x007f_ffff) | 0x3f80_0000);
    let x = mant - 1.0;
    let log2_m = x * (std::f32::consts::LOG2_E + x * (-0.721_347_5 + x * 0.278_652_5));
    ((exp as f32 + log2_m) * LOG2_TO_U8).min(255.0) as u8
}

/// Key uniquely identifying a cached spectrum tile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TileKey {
    /// Zoom level (`0` = base resolution, `1` = 2× zoomed out, `2` = 4×, ...).
    pub zoom_level: u8,
    /// Horizontal tile index (`column / TILE_WIDTH`).
    pub tile_index: u32,
}

/// One cached spectrum tile storing quantized 8-bit log-power magnitudes in column-major order
/// (`width * height` bytes, where `height == freq_bins`).
#[derive(Debug, Clone)]
pub struct SpectrumTile {
    pub width: usize,
    pub height: usize,
    /// Quantized `[0..=255]` intensity values, layout: `col * height + bin`.
    pub intensities: Vec<u8>,
}

/// Multi-zoom tiled audio spectrogram cache.
pub struct SpectrumCache {
    quality: SpectrumQuality,
    sample_rate: u32,
    derivation_scale: f32,
    tiles: HashMap<TileKey, SpectrumTile>,
    total_columns_zoom0: usize,
}

impl SpectrumCache {
    /// Builds the full zoom-level-0 tile cache from mono `samples` in parallel using `rayon`.
    #[must_use]
    pub fn build_from_mono(
        samples: &[f32],
        sample_rate: u32,
        quality: SpectrumQuality,
        derivation_scale: f32,
    ) -> Self {
        Self::build_from_mono_impl(samples, sample_rate, quality, derivation_scale, None)
            .unwrap_or_else(|| Self::empty_with(quality, sample_rate, derivation_scale))
    }

    /// Builds the full zoom-level-0 tile cache from mono `samples`, aborting promptly and
    /// returning `None` if `cancel` becomes `true`.
    #[must_use]
    pub fn build_from_mono_cancelable(
        samples: &[f32],
        sample_rate: u32,
        quality: SpectrumQuality,
        derivation_scale: f32,
        cancel: &AtomicBool,
    ) -> Option<Self> {
        Self::build_from_mono_impl(
            samples,
            sample_rate,
            quality,
            derivation_scale,
            Some(cancel),
        )
    }

    fn empty_with(quality: SpectrumQuality, sample_rate: u32, derivation_scale: f32) -> Self {
        let scale = if derivation_scale.is_finite() {
            derivation_scale.max(0.1)
        } else {
            DEFAULT_DERIVATION_SCALE
        };
        Self {
            quality,
            sample_rate,
            derivation_scale: scale,
            tiles: HashMap::new(),
            total_columns_zoom0: 0,
        }
    }

    #[allow(clippy::too_many_lines)]
    fn build_from_mono_impl(
        samples: &[f32],
        sample_rate: u32,
        quality: SpectrumQuality,
        derivation_scale: f32,
        cancel: Option<&AtomicBool>,
    ) -> Option<Self> {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return None;
        }
        let fft_size = quality.fft_size();
        let bins = quality.freq_bins();
        let hop = quality.base_hop();
        let total_cols = if samples.len() >= fft_size {
            (samples.len() - fft_size) / hop + 1
        } else {
            0
        };
        let tile_count = total_cols.div_ceil(TILE_WIDTH);

        let window = hann_window(fft_size);
        let mut planner = FftPlanner::<f32>::new();
        let fft: Arc<dyn rustfft::Fft<f32>> = planner.plan_fft_forward(fft_size);
        // Scale by 1/N^2 (with 512x reference calibration so Better/512 matches original brightness
        // while Regular/High/Insane have identical sinusoid energy).
        let inv_fft_sq = 512.0 / ((fft_size * fft_size) as f32);
        let scale = if derivation_scale.is_finite() {
            derivation_scale.max(0.1)
        } else {
            DEFAULT_DERIVATION_SCALE
        };
        let gain = 256.0 * scale * inv_fft_sq;
        // Pre-scale window by sqrt(gain) so the FFT output already includes `gain`.
        let gain_sqrt = gain.sqrt();
        let scaled_window: Vec<f32> = window.iter().map(|&w| w * gain_sqrt).collect();
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return None;
        }
        // Batch multiple FFTs per `process_with_scratch` call to amortize virtual dispatch while
        // keeping the working set inside L1 cache (16 * 256 * 8B = 32 KiB for Regular).
        let batch_pairs = (4096 / fft_size).clamp(1, 16);

        let built_tiles: Option<Vec<(TileKey, SpectrumTile)>> = (0..tile_count)
            .into_par_iter()
            .map_init(
                || {
                    (
                        vec![Complex::new(0.0f32, 0.0f32); fft_size * batch_pairs],
                        vec![Complex::new(0.0f32, 0.0f32); fft.get_inplace_scratch_len()],
                    )
                },
                |(batch_buf, scratch), tile_idx| -> Option<(TileKey, SpectrumTile)> {
                    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                        return None;
                    }
                    let col_start = tile_idx * TILE_WIDTH;
                    let width = (total_cols - col_start).min(TILE_WIDTH);
                    let mut intensities = vec![0u8; width * bins];

                    let pairs = width / 2;
                    let mut p = 0usize;
                    while p < pairs {
                        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                            return None;
                        }
                        let count = (pairs - p).min(batch_pairs);
                        let active_buf = &mut batch_buf[..count * fft_size];

                        for (b_idx, slot) in active_buf.chunks_exact_mut(fft_size).enumerate() {
                            let pair_idx = p + b_idx;
                            let s0 = (col_start + pair_idx * 2) * hop;
                            let s1 = s0 + hop;
                            let x0 = &samples[s0..s0 + fft_size];
                            let x1 = &samples[s1..s1 + fft_size];
                            for (((dst, &v0), &v1), &w) in slot
                                .iter_mut()
                                .zip(x0.iter())
                                .zip(x1.iter())
                                .zip(scaled_window.iter())
                            {
                                let a = if v0.is_finite() { v0 * w } else { 0.0 };
                                let b = if v1.is_finite() { v1 * w } else { 0.0 };
                                *dst = Complex::new(a, b);
                            }
                        }

                        fft.process_with_scratch(active_buf, scratch);
                        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                            return None;
                        }

                        for (b_idx, slot) in active_buf.chunks_exact(fft_size).enumerate() {
                            let pair_idx = p + b_idx;
                            let base0 = pair_idx * 2 * bins;
                            let (out0, out1) =
                                intensities[base0..base0 + 2 * bins].split_at_mut(bins);
                            let z0 = slot[0];
                            out0[0] = fast_log1p_to_u8(z0.re * z0.re);
                            out1[0] = fast_log1p_to_u8(z0.im * z0.im);

                            let (head, tail) = slot.split_at(bins);
                            let forward = &head[1..bins];
                            let backward = &tail[1..bins];
                            for (((&a, &b), d0), d1) in forward
                                .iter()
                                .zip(backward.iter().rev())
                                .zip(out0[1..bins].iter_mut())
                                .zip(out1[1..bins].iter_mut())
                            {
                                let re0 = a.re + b.re;
                                let im0 = a.im - b.im;
                                let re1 = a.re - b.re;
                                let im1 = a.im + b.im;
                                *d0 = fast_log1p_to_u8((re0 * re0 + im0 * im0) * 0.25);
                                *d1 = fast_log1p_to_u8((re1 * re1 + im1 * im1) * 0.25);
                            }
                        }

                        p += count;
                    }

                    if width % 2 == 1 {
                        let local_col = width - 1;
                        let s0 = (col_start + local_col) * hop;
                        let buf = &mut batch_buf[..fft_size];
                        for ((dst, &v), &w) in buf
                            .iter_mut()
                            .zip(samples[s0..s0 + fft_size].iter())
                            .zip(scaled_window.iter())
                        {
                            let clean = if v.is_finite() { v } else { 0.0 };
                            *dst = Complex::new(clean * w, 0.0);
                        }
                        fft.process_with_scratch(buf, scratch);

                        let base = local_col * bins;
                        let out = &mut intensities[base..base + bins];
                        for (dst, c) in out.iter_mut().zip(buf[..bins].iter()) {
                            *dst = fast_log1p_to_u8(c.re * c.re + c.im * c.im);
                        }
                    }

                    Some((
                        TileKey {
                            zoom_level: 0,
                            tile_index: tile_idx as u32,
                        },
                        SpectrumTile {
                            width,
                            height: bins,
                            intensities,
                        },
                    ))
                },
            )
            .collect::<Option<Vec<_>>>();

        let built_tiles = built_tiles?;
        let mut tiles = HashMap::with_capacity(built_tiles.len());
        for (k, v) in built_tiles {
            tiles.insert(k, v);
        }

        Some(Self {
            quality,
            sample_rate,
            derivation_scale: scale,
            tiles,
            total_columns_zoom0: total_cols,
        })
    }

    /// Builds a zoomed-out mipmap level (`zoom_level >= 1`) by 2× max-pooling from `zoom_level - 1`.
    pub fn build_zoom_level(&mut self, zoom_level: u8) {
        if zoom_level == 0 || usize::from(zoom_level) >= usize::BITS as usize {
            return;
        }
        let prev_level = zoom_level - 1;
        let bins = self.quality.freq_bins();
        let mut prev_cols = self.total_columns_zoom0;
        for _ in 0..prev_level {
            prev_cols = prev_cols.div_ceil(2);
        }
        let cur_cols = prev_cols.div_ceil(2);
        let tile_count = cur_cols.div_ceil(TILE_WIDTH);

        for tile_idx in 0..tile_count {
            let col_start = tile_idx * TILE_WIDTH;
            let width = (cur_cols - col_start).min(TILE_WIDTH);
            let mut intensities = vec![0u8; width * bins];

            for local_col in 0..width {
                let p0 = (col_start + local_col) * 2;
                let p1 = (p0 + 1).min(prev_cols.saturating_sub(1));
                let dst_base = local_col * bins;

                for (col_idx, &src_col) in [p0, p1].iter().enumerate() {
                    let src_tile_key = TileKey {
                        zoom_level: prev_level,
                        tile_index: (src_col / TILE_WIDTH) as u32,
                    };
                    if let Some(src_tile) = self.tiles.get(&src_tile_key) {
                        let lc = src_col % TILE_WIDTH;
                        if lc < src_tile.width {
                            let src_base = lc * bins;
                            if col_idx == 0 {
                                intensities[dst_base..dst_base + bins].copy_from_slice(
                                    &src_tile.intensities[src_base..src_base + bins],
                                );
                            } else {
                                for b in 0..bins {
                                    let v = src_tile.intensities[src_base + b];
                                    if v > intensities[dst_base + b] {
                                        intensities[dst_base + b] = v;
                                    }
                                }
                            }
                        }
                    }
                }
            }

            self.tiles.insert(
                TileKey {
                    zoom_level,
                    tile_index: tile_idx as u32,
                },
                SpectrumTile {
                    width,
                    height: bins,
                    intensities,
                },
            );
        }
    }

    /// Returns the total number of cached tiles across all zoom levels.
    #[must_use]
    pub fn tile_count(&self) -> usize {
        self.tiles.len()
    }

    /// Returns total FFT columns at zoom level 0.
    #[must_use]
    pub const fn total_columns(&self) -> usize {
        self.total_columns_zoom0
    }

    /// Returns the configured sample rate in Hz.
    #[must_use]
    pub const fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Returns the configured derivation scale.
    #[must_use]
    pub const fn derivation_scale(&self) -> f32 {
        self.derivation_scale
    }

    /// Renders a scrolled RGBA viewport (`view_width × view_height`) starting at `start_col`
    /// into pre-allocated `rgba_out` (length `view_width * view_height * 4`) with **0 heap
    /// allocations** (`< 0.2 ms` per scroll).
    #[allow(clippy::too_many_arguments)]
    pub fn render_viewport_into(
        &self,
        zoom_level: u8,
        start_col: usize,
        view_width: usize,
        view_height: usize,
        sel_col_range: Option<(usize, usize)>,
        lut: &ColorLut,
        rgba_out: &mut [u8],
    ) {
        let Some(needed) = view_width
            .checked_mul(view_height)
            .and_then(|px| px.checked_mul(4))
        else {
            return;
        };
        if rgba_out.len() < needed || view_width == 0 || view_height == 0 {
            return;
        }
        let bins = self.quality.freq_bins();
        let bg = lut.normal[0];

        let mut x = 0usize;
        while x < view_width {
            let Some(col0) = start_col.checked_add(x) else {
                let rem_w = view_width - x;
                for y in 0..view_height {
                    let row_dst = (y * view_width + x) * 4;
                    for px in rgba_out[row_dst..row_dst + rem_w * 4]
                        .as_chunks_mut::<4>()
                        .0
                    {
                        *px = [bg.r, bg.g, bg.b, 255];
                    }
                }
                break;
            };
            let tile_idx = col0 / TILE_WIDTH;
            let local_start = col0 % TILE_WIDTH;
            let span_w = (TILE_WIDTH - local_start).min(view_width - x);
            let tile_opt = u32::try_from(tile_idx).ok().and_then(|ti| {
                self.tiles.get(&TileKey {
                    zoom_level,
                    tile_index: ti,
                })
            });

            // Hoist selection check out of the y/x pixel loop into at most 3 sub-spans.
            let col_end = col0.saturating_add(span_w);
            let (sel_s, sel_e) = match sel_col_range {
                Some((s, e)) if e > col0 && s < col_end => (
                    s.saturating_sub(col0).min(span_w),
                    e.saturating_sub(col0).min(span_w),
                ),
                _ => (0, 0),
            };
            let sub_spans: [(usize, usize, &[Rgba8; 256]); 3] = if sel_s < sel_e {
                [
                    (0, sel_s, &lut.normal),
                    (sel_s, sel_e, &lut.selected),
                    (sel_e, span_w, &lut.normal),
                ]
            } else {
                [
                    (0, span_w, &lut.normal),
                    (0, 0, &lut.normal),
                    (0, 0, &lut.normal),
                ]
            };

            if let Some(t) = tile_opt {
                let valid_end = t.width.saturating_sub(local_start).min(span_w);
                for y in 0..view_height {
                    // Flip vertically: low frequencies at bottom, high frequencies at top (Aegisub convention).
                    let bin = (((view_height - 1 - y) * bins) / view_height).min(bins - 1);
                    let row_dst = (y * view_width + x) * 4;
                    for &(sa, sb, palette) in &sub_spans {
                        if sa >= sb {
                            continue;
                        }
                        let in_tile_end = sb.min(valid_end);
                        if sa < in_tile_end {
                            let dst = &mut rgba_out[row_dst + sa * 4..row_dst + in_tile_end * 4];
                            for (lx_off, px) in dst.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                                let lc = local_start + sa + lx_off;
                                let c = palette[usize::from(t.intensities[lc * bins + bin])];
                                *px = [c.r, c.g, c.b, 255];
                            }
                        }
                        if in_tile_end < sb {
                            let oob_start = sa.max(in_tile_end);
                            let dst = &mut rgba_out[row_dst + oob_start * 4..row_dst + sb * 4];
                            for px in dst.as_chunks_mut::<4>().0 {
                                *px = [bg.r, bg.g, bg.b, 255];
                            }
                        }
                    }
                }
            } else {
                for y in 0..view_height {
                    let row_dst = (y * view_width + x) * 4;
                    for px in rgba_out[row_dst..row_dst + span_w * 4]
                        .as_chunks_mut::<4>()
                        .0
                    {
                        *px = [bg.r, bg.g, bg.b, 255];
                    }
                }
            }
            x += span_w;
        }
    }
}

/// Minimum frequency (Hz) shown at the bottom of the logarithmic spectrum axis.
pub const SPECTRUM_MIN_HZ: f32 = 65.0;
/// Lower bound of the auto-adjusted spectrum dynamic range (dBFS).
pub const SPECTRUM_MIN_DBFS: f32 = -90.0;
/// Upper bound of the auto-adjusted spectrum dynamic range (dBFS).
pub const SPECTRUM_MAX_DBFS: f32 = -4.0;

/// Vertical frequency-axis mapping for the audio spectrogram.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SpectrumFreqScale {
    /// Linear frequency axis from 0 Hz (bottom) to Nyquist (top), matching Aegisub 3.5.1.
    #[default]
    Linear,
    /// Logarithmic frequency axis from [`SPECTRUM_MIN_HZ`] (bottom) to Nyquist (top).
    Log,
    /// Perceptual Mel-like frequency axis (`2595 * log10(1 + f / 700)`) from 0 Hz to Nyquist.
    Mel,
}

impl SpectrumFreqScale {
    /// Converts a persisted settings index (`0` = Linear, `1` = Log, `2` = Mel).
    #[must_use]
    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Log,
            2 => Self::Mel,
            _ => Self::Linear,
        }
    }

    /// Converts to a persisted settings index (`0` = Linear, `1` = Log, `2` = Mel).
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::Linear => 0,
            Self::Log => 1,
            Self::Mel => 2,
        }
    }

    /// Cycles `Linear -> Log -> Mel -> Linear`.
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Linear => Self::Log,
            Self::Log => Self::Mel,
            Self::Mel => Self::Linear,
        }
    }

    /// Short human-readable label for compact toolbar toggles.
    #[must_use]
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Linear => "Lin",
            Self::Log => "Log",
            Self::Mel => "Mel",
        }
    }
}

/// Viewport geometry and audio timing parameters for [`RealtimeSpectrumRenderer`].
#[derive(Debug, Clone, Copy)]
pub struct SpectrumViewportSpec {
    pub width_px: usize,
    pub height_px: usize,
    pub start_ms: i64,
    pub end_ms: i64,
    pub sample_rate: u32,
    pub v_zoom: f32,
    pub freq_scale: SpectrumFreqScale,
}

/// Maps normalized vertical fraction `frac` (`0.0` = bottom, `1.0` = top) to normalized Nyquist
/// frequency `[0.0, 1.0]` for `freq_scale`.
#[inline]
pub(crate) fn map_freq_scale_norm(
    frac: f32,
    nyquist: f32,
    f_min: f32,
    ratio: f32,
    mel_max: f32,
    freq_scale: SpectrumFreqScale,
) -> f32 {
    match freq_scale {
        SpectrumFreqScale::Linear => frac.clamp(0.0, 1.0),
        SpectrumFreqScale::Log => {
            let hz = f_min * (frac * ratio.ln()).exp();
            (hz / nyquist).clamp(0.0, 1.0)
        }
        SpectrumFreqScale::Mel => {
            let mel = frac * mel_max;
            let hz = 700.0_f32 * ((mel * (LN_10 / 2595.0)).exp() - 1.0);
            (hz / nyquist).clamp(0.0, 1.0)
        }
    }
}

/// Shared O(bins) speech-likelihood scorer used by both [`RealtimeSpectrumRenderer`] and
/// [`compute_gpu_tile_with`].
#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_speech_likelihood(
    bin_db: &[f32],
    prev_bin_db: &[f32],
    scratch: &mut Vec<f32>,
    sp_lo: usize,
    sp_hi: usize,
    hi_lo: usize,
    has_prev: bool,
) -> f32 {
    scratch.clear();
    let mut flux_sum = 0.0_f32;
    let mut sp_max = SPECTRUM_MIN_DBFS;
    for b in sp_lo..sp_hi {
        let db = bin_db[b];
        scratch.push(db);
        if db > sp_max {
            sp_max = db;
        }
        flux_sum += (db - prev_bin_db[b]).abs();
    }
    let sp_n = scratch.len().max(1);
    let mid_idx = sp_n / 2;
    let sp_med = if sp_n >= 4 {
        let (_, med, _) = scratch.select_nth_unstable_by(mid_idx, f32::total_cmp);
        *med
    } else {
        sp_max
    };
    let mut hi_sum = 0.0_f32;
    let hi_n = bin_db.len().saturating_sub(hi_lo);
    for &db in &bin_db[hi_lo..] {
        hi_sum += db;
    }
    let hi_mean = if hi_n > 0 {
        hi_sum / hi_n as f32
    } else {
        SPECTRUM_MIN_DBFS
    };
    let harmonicity = ((sp_max - sp_med - 7.0) / 12.0).clamp(0.0, 1.0);
    let band_focus = ((sp_max - hi_mean - 4.0) / 14.0).clamp(0.0, 1.0);
    let flux_score = if has_prev {
        ((flux_sum / sp_n as f32 - 1.5) / 8.0).clamp(0.0, 1.0)
    } else {
        0.5
    };
    (0.55 * harmonicity + 0.30 * band_focus + 0.15 * flux_score).clamp(0.0, 1.0)
}

#[inline]
pub(crate) fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0).max(f32::EPSILON)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Smooth band-weighting curve around 300 Hz and 3400 Hz (matching `SPECTRUM_WGSL`).
#[inline]
pub(crate) fn speech_band_adjustment(
    col_speech_db: f32,
    v_bin: f32,
    sp_lo_norm: f32,
    sp_hi_norm: f32,
) -> f32 {
    let lo_w = smoothstep(sp_lo_norm - 0.004, sp_lo_norm + 0.004, v_bin);
    let hi_w = 1.0 - smoothstep(sp_hi_norm - 0.015, sp_hi_norm + 0.015, v_bin);
    let speech_w = lo_w * hi_w;
    let out_adj = col_speech_db.min(-3.0);
    out_adj + (col_speech_db - out_adj) * speech_w
}

/// Reusable, zero-steady-state-allocation STFT spectrum column renderer with a logarithmic
/// frequency axis (`65 Hz..Nyquist`) and auto-adjusted `-90..-4 dBFS` dynamic range.
pub struct RealtimeSpectrumRenderer {
    pub(crate) fft_size: usize,
    pub(crate) bins: usize,
    pub(crate) fft: Arc<dyn rustfft::Fft<f32>>,
    /// Pre-scaled Hann window (`hann[i] / 32768.0`) for direct `i16` loading.
    pub(crate) window_i16: Vec<f32>,
    pub(crate) fft_buf: Vec<Complex<f32>>,
    pub(crate) fft_scratch: Vec<Complex<f32>>,
    pub(crate) sample_scratch: Vec<i16>,
    pub(crate) bin_db: Vec<f32>,
    pub(crate) bin_db_second: Vec<f32>,
    pub(crate) prev_bin_db: Vec<f32>,
    pub(crate) speech_sort_scratch: Vec<f32>,
    auto_samples_scratch: Vec<f32>,
    row_bins: Vec<(usize, usize, f32, f32)>,
    cached_row_key: (usize, u32, SpectrumFreqScale, u32),
    auto_db_floor: f32,
    auto_db_ceil: f32,
    calibrated: bool,
    cutoff_hz: f32,
    gamma_lut: [u8; 1024],
}

impl RealtimeSpectrumRenderer {
    /// Creates a new renderer using a power-of-two `fft_size` (clamped to `256..=2048`, default 512).
    #[must_use]
    pub fn new(fft_size: usize) -> Self {
        let size = fft_size.clamp(256, 2048).next_power_of_two();
        let bins = size / 2;
        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(size);
        let scratch_len = fft.get_inplace_scratch_len();
        let inv_i16 = 1.0 / 32_768.0f32;
        let window_i16 = hann_window(size).into_iter().map(|w| w * inv_i16).collect();
        Self {
            fft_size: size,
            bins,
            fft,
            window_i16,
            fft_buf: vec![Complex::new(0.0, 0.0); size],
            fft_scratch: vec![Complex::new(0.0, 0.0); scratch_len],
            sample_scratch: Vec::with_capacity(size),
            bin_db: vec![SPECTRUM_MIN_DBFS; bins],
            bin_db_second: vec![SPECTRUM_MIN_DBFS; bins],
            prev_bin_db: vec![SPECTRUM_MIN_DBFS; bins],
            speech_sort_scratch: Vec::with_capacity(bins),
            auto_samples_scratch: Vec::with_capacity(4096),
            row_bins: Vec::with_capacity(256),
            cached_row_key: (0, 0, SpectrumFreqScale::Linear, 0),
            auto_db_floor: -84.0,
            auto_db_ceil: -16.0,
            calibrated: false,
            cutoff_hz: 0.0,
            gamma_lut: std::array::from_fn(|i| {
                let lin = i as f32 / 1023.0;
                (lin.powf(0.92) * 255.0).clamp(0.0, 255.0) as u8
            }),
        }
    }

    /// Sets an optional upper frequency cutoff in Hz (`0.0` = full Nyquist, matching Aegisub's
    /// `Audio/Spectrum/Cutoff`).
    pub fn set_cutoff_hz(&mut self, cutoff_hz: f32) {
        self.cutoff_hz = if cutoff_hz.is_finite() && cutoff_hz > 0.0 {
            cutoff_hz
        } else {
            0.0
        };
    }

    /// Returns the configured upper frequency cutoff in Hz (`0.0` = full Nyquist).
    #[must_use]
    pub const fn cutoff_hz(&self) -> f32 {
        self.cutoff_hz
    }

    /// Resets auto-range calibration so the next full render re-probes the audio clip.
    pub fn reset_calibration(&mut self) {
        self.calibrated = false;
    }

    /// Returns the currently active `(db_floor, db_ceil)` range inside `[-90.0, -4.0]` dBFS.
    #[must_use]
    pub const fn auto_db_range(&self) -> (f32, f32) {
        (self.auto_db_floor, self.auto_db_ceil)
    }

    fn ensure_row_lut(
        &mut self,
        height_px: usize,
        sample_rate: u32,
        freq_scale: SpectrumFreqScale,
    ) {
        let cutoff_bits = self.cutoff_hz.to_bits();
        if self.cached_row_key == (height_px, sample_rate, freq_scale, cutoff_bits)
            && self.row_bins.len() == height_px
        {
            return;
        }
        self.row_bins.clear();
        let sr = sample_rate.max(1) as f32;
        let full_nyquist = (sr * 0.5).max(SPECTRUM_MIN_HZ * 2.0);
        let eff_nyquist = if self.cutoff_hz > 0.0 {
            self.cutoff_hz.clamp(SPECTRUM_MIN_HZ * 2.0, full_nyquist)
        } else {
            full_nyquist
        };
        let f_min = SPECTRUM_MIN_HZ.min(eff_nyquist * 0.5);
        let ratio = eff_nyquist / f_min;
        let mel_max = 2595.0_f32 * (1.0 + eff_nyquist / 700.0).log10();
        let max_bin = self.bins.saturating_sub(1);
        let max_bin_f = max_bin as f32;
        let denom = height_px.saturating_sub(1).max(1) as f32;
        let sp_lo_norm = (300.0 / full_nyquist).clamp(0.0, 1.0);
        let sp_hi_norm = (3_400.0 / full_nyquist).clamp(0.0, 1.0);

        for y in 0..height_px {
            let frac = (height_px - 1 - y) as f32 / denom;
            let eff_norm =
                map_freq_scale_norm(frac, eff_nyquist, f_min, ratio, mel_max, freq_scale);
            let full_norm = (eff_norm * (eff_nyquist / full_nyquist)).clamp(0.0, 1.0);
            let bin_f = (full_norm * max_bin_f).clamp(0.0, max_bin_f);
            let b0 = (bin_f.floor() as usize).min(max_bin);
            let b1 = (b0 + 1).min(max_bin);
            let alpha = (bin_f - b0 as f32).clamp(0.0, 1.0);
            let lo_w = smoothstep(sp_lo_norm - 0.004, sp_lo_norm + 0.004, full_norm);
            let hi_w = 1.0 - smoothstep(sp_hi_norm - 0.015, sp_hi_norm + 0.015, full_norm);
            self.row_bins.push((b0, b1, alpha, lo_w * hi_w));
        }
        self.cached_row_key = (height_px, sample_rate, freq_scale, cutoff_bits);
    }

    pub(crate) fn load_windowed_real<F>(
        &mut self,
        center_sample: usize,
        read_samples: &mut F,
        write_imag: bool,
    ) where
        F: FnMut(usize, usize, &mut Vec<i16>),
    {
        let n = self.fft_size;
        let half = n / 2;
        let left_pad = half.saturating_sub(center_sample);
        let s0 = center_sample.saturating_sub(half);
        let read_len = n - left_pad;
        read_samples(s0, read_len, &mut self.sample_scratch);
        let avail = self.sample_scratch.len().min(read_len);

        if write_imag {
            for c in &mut self.fft_buf[..left_pad] {
                c.im = 0.0;
            }
            for ((dst, &s), &w) in self.fft_buf[left_pad..left_pad + avail]
                .iter_mut()
                .zip(self.sample_scratch[..avail].iter())
                .zip(self.window_i16[left_pad..left_pad + avail].iter())
            {
                dst.im = f32::from(s) * w;
            }
            for c in &mut self.fft_buf[left_pad + avail..n] {
                c.im = 0.0;
            }
        } else {
            if left_pad > 0 {
                self.fft_buf[..left_pad].fill(Complex::new(0.0, 0.0));
            }
            for ((dst, &s), &w) in self.fft_buf[left_pad..left_pad + avail]
                .iter_mut()
                .zip(self.sample_scratch[..avail].iter())
                .zip(self.window_i16[left_pad..left_pad + avail].iter())
            {
                *dst = Complex::new(f32::from(s) * w, 0.0);
            }
            self.fft_buf[left_pad + avail..n].fill(Complex::new(0.0, 0.0));
        }
    }

    pub(crate) fn compute_column_db<F>(&mut self, center_sample: usize, read_samples: &mut F)
    where
        F: FnMut(usize, usize, &mut Vec<i16>),
    {
        self.load_windowed_real(center_sample, read_samples, false);
        self.fft
            .process_with_scratch(&mut self.fft_buf, &mut self.fft_scratch);

        // Single-sided Hann-compensated amplitude normalization -> dBFS.
        let norm = 4.0 / (self.fft_size as f32);
        let norm_sq = norm * norm;
        for (dst, c) in self.bin_db.iter_mut().zip(self.fft_buf[..self.bins].iter()) {
            let p = (c.re * c.re + c.im * c.im) * norm_sq;
            *dst = fast_power_db(p);
        }
    }

    /// Computes two real STFT columns in one complex FFT into `self.bin_db` and `self.bin_db_second`.
    pub(crate) fn compute_two_columns_db<F>(
        &mut self,
        center0: usize,
        center1: usize,
        read_samples: &mut F,
    ) where
        F: FnMut(usize, usize, &mut Vec<i16>),
    {
        self.load_windowed_real(center0, read_samples, false);
        self.load_windowed_real(center1, read_samples, true);
        self.fft
            .process_with_scratch(&mut self.fft_buf, &mut self.fft_scratch);

        let bins = self.bins;
        let norm = 4.0 / (self.fft_size as f32);
        let norm_sq = norm * norm;
        let quarter_norm_sq = norm_sq * 0.25;

        let z0 = self.fft_buf[0];
        self.bin_db[0] = fast_power_db(z0.re * z0.re * norm_sq);
        self.bin_db_second[0] = fast_power_db(z0.im * z0.im * norm_sq);

        let (head, tail) = self.fft_buf.split_at(bins);
        let forward = &head[1..bins];
        let backward = &tail[1..bins];
        for (((&a, &b), d0), d1) in forward
            .iter()
            .zip(backward.iter().rev())
            .zip(self.bin_db[1..bins].iter_mut())
            .zip(self.bin_db_second[1..bins].iter_mut())
        {
            let re0 = a.re + b.re;
            let im0 = a.im - b.im;
            let re1 = a.re - b.re;
            let im1 = a.im + b.im;
            *d0 = fast_power_db((re0 * re0 + im0 * im0) * quarter_norm_sq);
            *d1 = fast_power_db((re1 * re1 + im1 * im1) * quarter_norm_sq);
        }
    }

    fn calibrate_auto_range<F>(&mut self, spec: SpectrumViewportSpec, read_samples: &mut F) -> bool
    where
        F: FnMut(usize, usize, &mut Vec<i16>),
    {
        self.auto_samples_scratch.clear();
        let probes = 32usize.min(spec.width_px).max(1);
        let span_ms = spec.end_ms.saturating_sub(spec.start_ms).max(1) as f64;
        let sr_f = f64::from(spec.sample_rate.max(1));

        let pairs = probes / 2;
        for p in 0..pairs {
            let f0 = ((p * 2) as f64 + 0.5) / (probes as f64);
            let f1 = ((p * 2 + 1) as f64 + 0.5) / (probes as f64);
            let c0 = (((spec.start_ms as f64 + f0 * span_ms).max(0.0) * sr_f) / 1_000.0) as usize;
            let c1 = (((spec.start_ms as f64 + f1 * span_ms).max(0.0) * sr_f) / 1_000.0) as usize;
            self.compute_two_columns_db(c0, c1, read_samples);
            for &db in &self.bin_db[1..] {
                if db > -110.0 {
                    self.auto_samples_scratch.push(db);
                }
            }
            for &db in &self.bin_db_second[1..] {
                if db > -110.0 {
                    self.auto_samples_scratch.push(db);
                }
            }
        }
        if probes % 2 == 1 {
            let frac = ((probes - 1) as f64 + 0.5) / (probes as f64);
            let t_ms = spec.start_ms as f64 + frac * span_ms;
            let center_s = ((t_ms.max(0.0) * sr_f) / 1_000.0) as usize;
            self.compute_column_db(center_s, read_samples);
            for &db in &self.bin_db[1..] {
                if db > -110.0 {
                    self.auto_samples_scratch.push(db);
                }
            }
        }

        if self.auto_samples_scratch.len() < 16 {
            self.auto_db_floor = -72.0;
            self.auto_db_ceil = -16.0;
            return false;
        }
        self.auto_samples_scratch.sort_unstable_by(f32::total_cmp);
        let n = self.auto_samples_scratch.len();
        let p50 = self.auto_samples_scratch[(n * 50) / 100];
        let p995 = self.auto_samples_scratch[((n * 995) / 1000).min(n - 1)];

        let floor = p50.max(-58.0).clamp(SPECTRUM_MIN_DBFS, -30.0);
        let ceil = (p995 + 1.0).clamp(floor + 32.0, SPECTRUM_MAX_DBFS);
        self.auto_db_floor = floor;
        self.auto_db_ceil = ceil;
        true
    }

    /// Renders only the columns in `col_range` into `out_rgba` (row-major `width_px * height_px`).
    ///
    /// On a full-screen render (`col_range == 0..width_px`), auto-calibrates the dynamic range
    /// inside `[-90, -4]` dBFS; on partial scroll updates, reuses the calibrated range so only
    /// `col_range.len()` FFTs are computed with zero flicker.
    #[allow(clippy::too_many_lines)]
    pub fn render_columns_range_with<F>(
        &mut self,
        spec: SpectrumViewportSpec,
        col_range: std::ops::Range<usize>,
        lut: &ColorLut,
        mut read_samples: F,
        out_rgba: &mut [Rgba8],
    ) where
        F: FnMut(usize, usize, &mut Vec<i16>),
    {
        if spec.width_px == 0
            || spec.height_px == 0
            || spec.sample_rate == 0
            || out_rgba.len() < spec.width_px.saturating_mul(spec.height_px)
        {
            return;
        }
        let c0 = col_range.start.min(spec.width_px);
        let c1 = col_range.end.min(spec.width_px);
        if c0 >= c1 {
            return;
        }

        self.ensure_row_lut(spec.height_px, spec.sample_rate, spec.freq_scale);
        if c0 == 0 && c1 == spec.width_px && !self.calibrated {
            self.calibrated = self.calibrate_auto_range(spec, &mut read_samples);
        }

        let span_ms = spec.end_ms.saturating_sub(spec.start_ms).max(1) as f64;
        let sr_f = f64::from(spec.sample_rate);
        let width_f = spec.width_px as f64;
        let clean_vzoom = if spec.v_zoom.is_finite() {
            spec.v_zoom.clamp(0.05, 100.0)
        } else {
            1.0
        };
        let boost_db = 20.0 * clean_vzoom.log10();
        let inv_span = 1.0 / (self.auto_db_ceil - self.auto_db_floor).max(1.0);
        let floor_db = self.auto_db_floor;

        let hz_per_bin = (spec.sample_rate as f32) / (self.fft_size as f32).max(1.0);
        let sp_lo = ((300.0 / hz_per_bin).floor() as usize).clamp(1, self.bins.saturating_sub(1));
        let sp_hi = ((3_400.0 / hz_per_bin).ceil() as usize).clamp(sp_lo + 1, self.bins);
        let hi_lo = ((4_500.0 / hz_per_bin).floor() as usize).clamp(sp_hi, self.bins);
        if c0 == 0 {
            self.prev_bin_db.fill(SPECTRUM_MIN_DBFS);
        }

        let center_for_x = |x: usize| -> usize {
            let t_ms = spec.start_ms as f64 + ((x as f64 + 0.5) / width_f) * span_ms;
            ((t_ms.max(0.0) * sr_f) / 1_000.0) as usize
        };

        let mut x = c0;
        while x + 1 < c1 {
            let center0 = center_for_x(x);
            let center1 = center_for_x(x + 1);
            self.compute_two_columns_db(center0, center1, &mut read_samples);

            let speech_l0 = compute_speech_likelihood(
                &self.bin_db,
                &self.prev_bin_db,
                &mut self.speech_sort_scratch,
                sp_lo,
                sp_hi,
                hi_lo,
                x > 0,
            );
            let col_speech_db0 = -9.0 + speech_l0 * 13.0;
            self.prev_bin_db.copy_from_slice(&self.bin_db);

            let speech_l1 = compute_speech_likelihood(
                &self.bin_db_second,
                &self.prev_bin_db,
                &mut self.speech_sort_scratch,
                sp_lo,
                sp_hi,
                hi_lo,
                true,
            );
            let col_speech_db1 = -9.0 + speech_l1 * 13.0;
            self.prev_bin_db.copy_from_slice(&self.bin_db_second);

            let out_adj0 = col_speech_db0.min(-3.0);
            let diff_adj0 = col_speech_db0 - out_adj0;
            let out_adj1 = col_speech_db1.min(-3.0);
            let diff_adj1 = col_speech_db1 - out_adj1;

            for y in 0..spec.height_px {
                let (b0, b1, alpha, speech_w) = self.row_bins[y];
                let row_off = y * spec.width_px + x;

                let db0 = self.bin_db[b0] + (self.bin_db[b1] - self.bin_db[b0]) * alpha;
                let adj0 = out_adj0 + diff_adj0 * speech_w;
                let lin0 = ((db0 + boost_db + adj0 - floor_db) * inv_span).clamp(0.0, 1.0);
                out_rgba[row_off] =
                    lut.normal[usize::from(self.gamma_lut[(lin0 * 1023.0) as usize])];

                let db1 = self.bin_db_second[b0]
                    + (self.bin_db_second[b1] - self.bin_db_second[b0]) * alpha;
                let adj1 = out_adj1 + diff_adj1 * speech_w;
                let lin1 = ((db1 + boost_db + adj1 - floor_db) * inv_span).clamp(0.0, 1.0);
                out_rgba[row_off + 1] =
                    lut.normal[usize::from(self.gamma_lut[(lin1 * 1023.0) as usize])];
            }
            x += 2;
        }

        if x < c1 {
            self.compute_column_db(center_for_x(x), &mut read_samples);
            let speech_likelihood = compute_speech_likelihood(
                &self.bin_db,
                &self.prev_bin_db,
                &mut self.speech_sort_scratch,
                sp_lo,
                sp_hi,
                hi_lo,
                x > 0,
            );
            let col_speech_db = -9.0 + speech_likelihood * 13.0;
            self.prev_bin_db.copy_from_slice(&self.bin_db);

            let out_adj = col_speech_db.min(-3.0);
            let diff_adj = col_speech_db - out_adj;
            for y in 0..spec.height_px {
                let (b0, b1, alpha, speech_w) = self.row_bins[y];
                let db = self.bin_db[b0] + (self.bin_db[b1] - self.bin_db[b0]) * alpha;
                let band_adj = out_adj + diff_adj * speech_w;
                let linear = ((db + boost_db + band_adj - floor_db) * inv_span).clamp(0.0, 1.0);
                let lut_idx = self.gamma_lut[(linear * 1023.0) as usize];
                out_rgba[y * spec.width_px + x] = lut.normal[usize::from(lut_idx)];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use theme::ThemeSpec;

    #[test]
    fn sine_wave_peaks_at_expected_frequency_bin() {
        let sr = 48_000u32;
        let freq = 3_000.0f32;
        let samples: Vec<f32> = (0..16_384)
            .map(|i| (2.0 * PI * freq * i as f32 / sr as f32).sin())
            .collect();
        let mut cache = SpectrumCache::build_from_mono(&samples, sr, SpectrumQuality::Regular, 1.0);
        assert!(cache.total_columns() > 0);
        assert!(cache.tile_count() >= 1);

        // Expected bin for 3 kHz at 48 kHz / 256-pt FFT: 3000 / (48000 / 256) = 16
        let tile = cache
            .tiles
            .get(&TileKey {
                zoom_level: 0,
                tile_index: 0,
            })
            .expect("tile 0");
        let bins = SpectrumQuality::Regular.freq_bins();
        let col0 = &tile.intensities[0..bins];
        let (peak_bin, &peak_val) = col0
            .iter()
            .enumerate()
            .max_by_key(|&(_, v)| v)
            .expect("non-empty");
        assert!((15..=17).contains(&peak_bin), "peak_bin={peak_bin}");
        assert!(peak_val > 100);

        // Zoom level 1 & 2 mipmaps on odd column count + colour LUTs
        cache.build_zoom_level(1);
        cache.build_zoom_level(2);
        cache.build_zoom_level(100); // shift-overflow guard
        let pal = theme::palette(ThemeSpec::Dark);
        let lut_icy = ColorLut::build(SpectrumColorScheme::IcyBlue, &pal);
        let lut_green = ColorLut::build(SpectrumColorScheme::Green, &pal);
        assert_eq!(lut_icy.normal[0], Rgba8::rgb(0, 0, 0));
        assert_eq!(lut_icy.normal[255], Rgba8::rgb(255, 255, 255));
        assert_eq!(lut_icy.selected[0], Rgba8::rgb(44, 30, 96));
        assert!(
            lut_icy.selected[168].b >= 220 && lut_icy.selected[168].g >= 180,
            "selected mid-energy must stay vivid cyan, got {:?}",
            lut_icy.selected[168]
        );
        assert_ne!(lut_icy.normal[180], lut_green.normal[180]);

        let mut rgba = vec![0u8; 256 * 64 * 4];
        cache.render_viewport_into(0, 0, 256, 64, Some((10, 40)), &lut_icy, &mut rgba);
        assert_eq!(rgba[3], 255);
    }

    /// Speech-like signal at a normal recording level must light up a clearly visible part of
    /// the view, and a quiet passage must not vanish (the "almost empty spectrum" bug).
    #[test]
    fn default_gain_makes_speech_and_quiet_audio_visible() {
        let sr = 48_000u32;
        let make = |level: f32| -> Vec<f32> {
            let mut seed = 12_345u32;
            (0..sr as usize * 2)
                .map(|i| {
                    let t = i as f32 / sr as f32;
                    let env = 0.5 + 0.5 * (2.0 * PI * 3.0 * t).sin();
                    let mut v = 0.0;
                    for k in 1..=24 {
                        v += (2.0 * PI * 140.0 * k as f32 * t).sin() / k as f32;
                    }
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    let noise = (seed >> 8) as f32 / 8_388_608.0 - 1.0;
                    level * (v * env * 0.35 + noise * 0.02)
                })
                .collect()
        };
        let share_scaled = |level: f32, scale: f32| -> f32 {
            let cache =
                SpectrumCache::build_from_mono(&make(level), sr, SpectrumQuality::Better, scale);
            let tile = cache
                .tiles
                .get(&TileKey {
                    zoom_level: 0,
                    tile_index: 0,
                })
                .expect("tile");
            let bins = SpectrumQuality::Better.freq_bins();
            let band = bins / 6;
            let mut lit = 0usize;
            let mut total = 0usize;
            for col in 0..tile.width {
                for bin in 0..band {
                    total += 1;
                    if tile.intensities[col * bins + bin] >= 90 {
                        lit += 1;
                    }
                }
            }
            lit as f32 / total as f32
        };
        let share_bright = |level: f32| share_scaled(level, DEFAULT_DERIVATION_SCALE);
        assert!(share_bright(0.5) > 0.30, "speech band too dark");
        assert!(share_bright(0.5) > 3.0 * share_scaled(0.5, 1.0));
        assert_eq!(share_scaled(0.05, 1.0), 0.0);
        assert!(share_bright(0.05) > 0.02, "quiet audio vanished");

        let pal = theme::palette(ThemeSpec::Dark);
        let lut = ColorLut::build(SpectrumColorScheme::ThemePalette, &pal);
        let bg = lut.normal[0];
        let mid = lut.normal[128];
        let d = i32::from(mid.g) - i32::from(bg.g);
        assert!(
            d > 60,
            "mid intensity not distinguishable from background: {d}"
        );
    }

    #[test]
    fn realtime_spectrum_log_axis_and_partial_column_render() {
        let sr = 16_000u32;
        let samples: Vec<i16> = (0..32_000)
            .map(|i| {
                let t = i as f32 / sr as f32;
                let s = 0.4 * (2.0 * PI * 440.0 * t).sin() + 0.25 * (2.0 * PI * 2_200.0 * t).sin();
                (s * 32_767.0) as i16
            })
            .collect();
        let pal = theme::palette(ThemeSpec::Dark);
        let lut = ColorLut::build(SpectrumColorScheme::Perceptual, &pal);
        let mut renderer = RealtimeSpectrumRenderer::new(512);
        let w = 128usize;
        let h = 64usize;
        let mut out = vec![Rgba8::rgb(0, 0, 0); w * h];
        let spec = SpectrumViewportSpec {
            width_px: w,
            height_px: h,
            start_ms: 0,
            end_ms: 2_000,
            sample_rate: sr,
            v_zoom: 1.0,
            freq_scale: SpectrumFreqScale::Linear,
        };
        let mut calls = 0usize;
        renderer.render_columns_range_with(
            spec,
            0..w,
            &lut,
            |s0, count, buf| {
                calls += 1;
                buf.clear();
                if s0 < samples.len() {
                    let end = (s0 + count).min(samples.len());
                    buf.extend_from_slice(&samples[s0..end]);
                }
            },
            &mut out,
        );
        let (fl, cl) = renderer.auto_db_range();
        assert!(fl >= SPECTRUM_MIN_DBFS && cl <= SPECTRUM_MAX_DBFS && cl > fl);
        let bg = lut.normal[0];
        let non_bg = out.iter().filter(|&&c| c != bg).count();
        assert!(
            non_bg > 64 && non_bg < (w * h) / 2,
            "expected dark background with lit harmonic band, got {non_bg}"
        );

        calls = 0;
        renderer.render_columns_range_with(
            spec,
            (w - 8)..w,
            &lut,
            |s0, count, buf| {
                calls += 1;
                buf.clear();
                if s0 < samples.len() {
                    let end = (s0 + count).min(samples.len());
                    buf.extend_from_slice(&samples[s0..end]);
                }
            },
            &mut out,
        );
        assert_eq!(calls, 8);
    }

    #[test]
    fn realtime_spectrum_keeps_noise_floor_dark_and_harmonics_bright() {
        let sr = 48_000u32;
        let len = sr as usize;
        let mut seed = 42u32;
        let pcm: Vec<i16> = (0..len)
            .map(|i| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let noise = ((seed >> 8) as f32 / 8_388_608.0 - 1.0) * 0.015;
                let t = i as f32 / sr as f32;
                let sig = if (0.3..0.7).contains(&t) {
                    0.35 * (2.0 * PI * 440.0 * t).sin()
                        + 0.20 * (2.0 * PI * 880.0 * t).sin()
                        + 0.12 * (2.0 * PI * 1320.0 * t).sin()
                } else {
                    0.0
                };
                ((sig + noise).clamp(-1.0, 1.0) * 32_767.0) as i16
            })
            .collect();
        let pal = theme::palette(ThemeSpec::Dark);
        let lut = ColorLut::build(SpectrumColorScheme::Perceptual, &pal);
        let mut renderer = RealtimeSpectrumRenderer::new(512);
        let spec = SpectrumViewportSpec {
            start_ms: 0,
            end_ms: 1000,
            width_px: 120,
            height_px: 64,
            sample_rate: sr,
            v_zoom: 1.0,
            freq_scale: SpectrumFreqScale::Linear,
        };
        let mut out = vec![Rgba8::rgb(0, 0, 0); spec.width_px * spec.height_px];
        renderer.render_columns_range_with(
            spec,
            0..spec.width_px,
            &lut,
            |s0, count, dst| {
                dst.clear();
                let s1 = (s0 + count).min(pcm.len());
                if s0 < s1 {
                    dst.extend_from_slice(&pcm[s0..s1]);
                }
            },
            &mut out,
        );
        let mut quiet_dark = 0usize;
        for y in 0..spec.height_px {
            let px = out[y * spec.width_px + 10];
            if u16::from(px.r) + u16::from(px.g) + u16::from(px.b) < 75 {
                quiet_dark += 1;
            }
        }
        assert!(
            quiet_dark > spec.height_px * 3 / 4,
            "expected dark noise floor in quiet column, got {quiet_dark}/{}",
            spec.height_px
        );
        let peak_luma = (0..spec.height_px)
            .map(|y| {
                let px = out[y * spec.width_px + 60];
                (u16::from(px.r) + u16::from(px.g) + u16::from(px.b)) / 3
            })
            .max()
            .unwrap_or(0);
        assert!(
            peak_luma >= 130,
            "expected bright speech harmonic, got {peak_luma}"
        );
    }

    #[test]
    fn freq_scale_linear_log_and_mel_map_midband_tone_to_distinct_rows() {
        let sr = 48_000u32;
        let samples: Vec<i16> = (0..sr as usize)
            .map(|i| {
                let t = i as f32 / sr as f32;
                let s = 0.6 * (2.0 * PI * 1_000.0 * t).sin();
                (s * 32_767.0) as i16
            })
            .collect();
        let pal = theme::palette(ThemeSpec::Dark);
        let lut = ColorLut::build(SpectrumColorScheme::Perceptual, &pal);
        let peak_row = |scale: SpectrumFreqScale| -> usize {
            let mut renderer = RealtimeSpectrumRenderer::new(512);
            let w = 16usize;
            let h = 128usize;
            let mut out = vec![Rgba8::rgb(0, 0, 0); w * h];
            let spec = SpectrumViewportSpec {
                width_px: w,
                height_px: h,
                start_ms: 0,
                end_ms: 500,
                sample_rate: sr,
                v_zoom: 1.0,
                freq_scale: scale,
            };
            renderer.render_columns_range_with(
                spec,
                0..w,
                &lut,
                |s0, count, buf| {
                    buf.clear();
                    let s1 = (s0 + count).min(samples.len());
                    if s0 < s1 {
                        buf.extend_from_slice(&samples[s0..s1]);
                    }
                },
                &mut out,
            );
            (0..h)
                .max_by_key(|&y| {
                    let px = out[y * w + 8];
                    u16::from(px.r) + u16::from(px.g) + u16::from(px.b)
                })
                .unwrap_or(0)
        };
        let y_lin = peak_row(SpectrumFreqScale::Linear);
        let y_mel = peak_row(SpectrumFreqScale::Mel);
        let y_log = peak_row(SpectrumFreqScale::Log);
        assert!(
            y_log < y_mel && y_mel < y_lin,
            "expected Log ({y_log}) higher than Mel ({y_mel}) higher than Linear ({y_lin})"
        );
    }

    #[test]
    fn light_theme_palette_is_high_contrast_and_speech_stands_out_over_breath_and_music() {
        let light_pal = theme::palette(ThemeSpec::Light);
        let light_lut = ColorLut::build(SpectrumColorScheme::Perceptual, &light_pal);
        let bg = light_lut.normal[0];
        let peak = light_lut.normal[240];
        let bg_luma = (u16::from(bg.r) + u16::from(bg.g) + u16::from(bg.b)) / 3;
        let peak_luma = (u16::from(peak.r) + u16::from(peak.g) + u16::from(peak.b)) / 3;
        assert!(
            bg_luma <= 36 && peak_luma >= 195,
            "light spectrum must use dark acoustic silence ({bg_luma}) and bright peaks ({peak_luma})"
        );
        let play_cursor_contrast = theme::contrast(light_pal.audio_play_cursor, bg);
        assert!(
            play_cursor_contrast >= 10.0,
            "play cursor contrast on light spectrum silence {play_cursor_contrast:.2} < 10.0"
        );

        let sr = 48_000u32;
        let len = sr as usize;
        let mut seed = 99u32;
        let pcm: Vec<i16> = (0..len)
            .map(|i| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let white = (seed >> 8) as f32 / 8_388_608.0 - 1.0;
                let t = i as f32 / sr as f32;
                let sig = if (0.2..0.5).contains(&t) {
                    0.28 * (2.0 * PI * 440.0 * t).sin()
                        + 0.22 * (2.0 * PI * 880.0 * t).sin()
                        + 0.16 * (2.0 * PI * 1320.0 * t).sin()
                        + 0.15 * (2.0 * PI * 110.0 * t).sin()
                } else if (0.6..0.9).contains(&t) {
                    white * 0.35
                } else {
                    0.0
                };
                (sig.clamp(-1.0, 1.0) * 32_767.0) as i16
            })
            .collect();

        let mut renderer = RealtimeSpectrumRenderer::new(512);
        let spec = SpectrumViewportSpec {
            width_px: 100,
            height_px: 64,
            start_ms: 0,
            end_ms: 1000,
            sample_rate: sr,
            v_zoom: 1.0,
            freq_scale: SpectrumFreqScale::Linear,
        };
        let mut out = vec![Rgba8::rgb(0, 0, 0); spec.width_px * spec.height_px];
        renderer.render_columns_range_with(
            spec,
            0..spec.width_px,
            &light_lut,
            |s0, count, buf| {
                buf.clear();
                let s1 = (s0 + count).min(pcm.len());
                if s0 < s1 {
                    buf.extend_from_slice(&pcm[s0..s1]);
                }
            },
            &mut out,
        );
        let col_peak = |x: usize| -> u16 {
            (0..spec.height_px)
                .map(|y| {
                    let px = out[y * spec.width_px + x];
                    (u16::from(px.r) + u16::from(px.g) + u16::from(px.b)) / 3
                })
                .max()
                .unwrap_or(0)
        };
        let speech_peak = col_peak(35);
        let breath_peak = col_peak(75);
        assert!(
            speech_peak > breath_peak + 30,
            "expected voiced speech ({speech_peak}) to stand out clearly above breath/noise ({breath_peak})"
        );
    }

    #[test]
    fn silent_opening_does_not_latch_calibration_and_cutoff_scales_axis() {
        let sr = 48_000u32;
        let pal = theme::palette(ThemeSpec::Dark);
        let lut = ColorLut::build(SpectrumColorScheme::Perceptual, &pal);
        let mut renderer = RealtimeSpectrumRenderer::new(512);
        let spec = SpectrumViewportSpec {
            width_px: 32,
            height_px: 64,
            start_ms: 0,
            end_ms: 500,
            sample_rate: sr,
            v_zoom: 1.0,
            freq_scale: SpectrumFreqScale::Linear,
        };
        let mut out = vec![Rgba8::rgb(0, 0, 0); 32 * 64];
        // First render is completely silent -> must NOT latch `calibrated = true`.
        renderer.render_columns_range_with(spec, 0..32, &lut, |_, n, b| b.resize(n, 0), &mut out);
        assert!(!renderer.calibrated);

        // Next render has a loud 4 kHz tone -> calibrates properly.
        let samples: Vec<i16> = (0..24_000)
            .map(|i| ((2.0 * PI * 4_000.0 * i as f32 / sr as f32).sin() * 24_000.0) as i16)
            .collect();
        renderer.set_cutoff_hz(8_000.0);
        renderer.render_columns_range_with(
            spec,
            0..32,
            &lut,
            |s0, count, b| {
                b.clear();
                let s1 = (s0 + count).min(samples.len());
                if s0 < s1 {
                    b.extend_from_slice(&samples[s0..s1]);
                }
            },
            &mut out,
        );
        assert!(renderer.calibrated);
        // With 8 kHz cutoff, a 4 kHz tone sits near the vertical midpoint (row ~32).
        let peak_y = (0..64)
            .max_by_key(|&y| {
                let px = out[y * 32 + 16];
                u16::from(px.r) + u16::from(px.g) + u16::from(px.b)
            })
            .unwrap_or(0);
        assert!((24..=40).contains(&peak_y), "peak_y={peak_y}");
    }

    #[test]
    fn render_viewport_overflow_fills_trailing_bg_and_packed_fft_matches_single_col() {
        let sr = 48_000u32;
        let samples: Vec<f32> = (0..10_000)
            .map(|i| {
                let t = i as f32 / sr as f32;
                0.5 * (2.0 * PI * 1_500.0 * t).sin() + 0.3 * (2.0 * PI * 4_200.0 * t).cos()
            })
            .collect();
        let cache = SpectrumCache::build_from_mono(&samples, sr, SpectrumQuality::Better, 16.0);
        let pal = theme::palette(ThemeSpec::Dark);
        let lut = ColorLut::build(SpectrumColorScheme::IcyBlue, &pal);
        let bg = lut.normal[0];

        // start_col near usize::MAX must not overflow and must fill every pixel with bg.
        let mut rgba = vec![99u8; 32 * 8 * 4];
        cache.render_viewport_into(
            0,
            usize::MAX - 5,
            32,
            8,
            Some((usize::MAX - 3, usize::MAX)),
            &lut,
            &mut rgba,
        );
        for px in rgba.as_chunks::<4>().0 {
            assert_eq!(*px, [bg.r, bg.g, bg.b, 255]);
        }

        // Verify 2-in-1 packed FFT in SpectrumCache::build_from_mono matches single-column FFT.
        let fft_size = SpectrumQuality::Better.fft_size();
        let bins = SpectrumQuality::Better.freq_bins();
        let hop = SpectrumQuality::Better.base_hop();
        let window = hann_window(fft_size);
        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(fft_size);
        let gain = 256.0 * 16.0 * (512.0 / ((fft_size * fft_size) as f32));
        let tile = cache
            .tiles
            .get(&TileKey {
                zoom_level: 0,
                tile_index: 0,
            })
            .expect("tile 0");

        let mut buf = vec![Complex::new(0.0f32, 0.0f32); fft_size];
        for col in 0..tile.width {
            let s0 = col * hop;
            for i in 0..fft_size {
                buf[i] = Complex::new(samples[s0 + i] * window[i], 0.0);
            }
            fft.process(&mut buf);
            for bin in 0..bins {
                let c = buf[bin];
                let expected = (fast_log10(1.0 + (c.re * c.re + c.im * c.im) * gain) * 96.0)
                    .clamp(0.0, 255.0) as u8;
                let actual = tile.intensities[col * bins + bin];
                assert!(
                    actual.abs_diff(expected) <= 1,
                    "col={col} bin={bin}: packed={actual} vs single={expected}"
                );
            }
        }
    }

    #[test]
    fn precomputed_speech_weight_matches_speech_band_adjustment_exact() {
        let mut rt = RealtimeSpectrumRenderer::new(512);
        for sr in [16_000u32, 48_000] {
            let nyquist = (sr as f32 * 0.5).max(SPECTRUM_MIN_HZ * 2.0);
            let sp_lo_norm = (300.0 / nyquist).clamp(0.0, 1.0);
            let sp_hi_norm = (3_400.0 / nyquist).clamp(0.0, 1.0);
            for scale in [
                SpectrumFreqScale::Linear,
                SpectrumFreqScale::Log,
                SpectrumFreqScale::Mel,
            ] {
                rt.set_cutoff_hz(0.0);
                rt.ensure_row_lut(128, sr, scale);
                let denom = 127.0_f32;
                let f_min = SPECTRUM_MIN_HZ.min(nyquist * 0.5);
                let ratio = nyquist / f_min;
                let mel_max = 2595.0_f32 * (1.0 + nyquist / 700.0).log10();
                for (y, &(_, _, _, speech_w)) in rt.row_bins.iter().enumerate().take(128) {
                    let frac = (127 - y) as f32 / denom;
                    let v_bin = map_freq_scale_norm(frac, nyquist, f_min, ratio, mel_max, scale)
                        .clamp(0.0, 1.0);
                    for col_speech_db in [-9.0_f32, -2.5, 4.0] {
                        let out_adj = col_speech_db.min(-3.0);
                        let got = out_adj + (col_speech_db - out_adj) * speech_w;
                        let want =
                            speech_band_adjustment(col_speech_db, v_bin, sp_lo_norm, sp_hi_norm);
                        assert!(
                            (got - want).abs() <= 1e-6,
                            "sr={sr} scale={scale:?} y={y}: got={got} want={want}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn build_from_mono_sanitizes_nan_and_inf_preserving_1500hz_peak() {
        let sr = 48_000u32;
        let len = 16_384usize;
        let mut samples = Vec::with_capacity(len);
        for i in 0..len {
            let phase = 2.0 * std::f32::consts::PI * 1_500.0 * (i as f32) / (sr as f32);
            samples.push(phase.sin() * 0.6);
        }
        // Inject NaN and +/-Inf inside overlapping windows (pair and potential odd tail column).
        samples[512] = f32::NAN;
        samples[513] = f32::INFINITY;
        samples[514] = f32::NEG_INFINITY;
        samples[len - 10] = f32::NAN;

        let quality = SpectrumQuality::Regular;
        let cache = SpectrumCache::build_from_mono(&samples, sr, quality, 1.0);
        let bins = quality.freq_bins();
        let bin_1500 = ((1_500.0_f64 / 24_000.0) * ((bins - 1) as f64)).round() as usize;
        let tile = cache
            .tiles
            .get(&TileKey {
                zoom_level: 0,
                tile_index: 0,
            })
            .expect("tile 0");
        for col in 0..tile.width {
            let col_slice = &tile.intensities[col * bins..(col + 1) * bins];
            let peak = col_slice[bin_1500.saturating_sub(1)..=(bin_1500 + 1).min(bins - 1)]
                .iter()
                .copied()
                .max()
                .unwrap_or(0);
            assert!(
                peak > 200,
                "NaN/Inf wiped column {col} 1500 Hz peak (peak={peak})"
            );
        }
    }

    #[test]
    fn build_from_mono_cancelable_aborts_immediately_when_canceled() {
        let cancel = AtomicBool::new(true);
        let samples = vec![0.1f32; 4_800_000];
        let t0 = std::time::Instant::now();
        let res = SpectrumCache::build_from_mono_cancelable(
            &samples,
            48_000,
            SpectrumQuality::Better,
            1.0,
            &cancel,
        );
        assert!(res.is_none());
        assert!(t0.elapsed() < std::time::Duration::from_millis(50));
    }

    #[test]
    fn opus12_spectrum_quality_from_u8_maps_distinct_fft_sizes() {
        let cases = [
            (0u8, SpectrumQuality::Regular, 256usize, 128usize, 1024usize),
            (1u8, SpectrumQuality::Better, 512usize, 256usize, 512usize),
            (2u8, SpectrumQuality::High, 1024usize, 512usize, 256usize),
            (3u8, SpectrumQuality::Insane, 2048usize, 1024usize, 128usize),
        ];
        for (raw, q, fft, bins, hop) in cases {
            assert_eq!(SpectrumQuality::from_u8(raw), q);
            assert_eq!(q.as_u8(), raw);
            assert_eq!(q.fft_size(), fft);
            assert_eq!(q.freq_bins(), bins);
            assert_eq!(q.base_hop(), hop);
        }
    }
}
