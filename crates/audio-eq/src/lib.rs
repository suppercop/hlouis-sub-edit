//! Real-time 10-band graphic equalizer for playback audio output only.
//!
//! # Scope: Playback Output Only
//!
//! This crate processes **monitoring / playback output audio only** (intended to be invoked from
//! `audio-out` via [`AudioEqProcessor`]). All offline and analysis pipelines — waveform peaks
//! (`audio-peaks`), spectrogram (`spectrum`), VAD, and scene/audio detection (`scene-detect`) —
//! **must continue to read the original unmodified audio** so timing visuals and detectors are
//! never skewed by user monitoring EQ settings.
//!
//! # Design Highlights
//! - **Default OFF** (`enabled = false`).
//! - **Exact bit-identical bypass:** When disabled OR enabled with all 10 bands at `0.0 dB` (once
//!   any smoothing ramp finishes), [`GraphicEq::process`] returns immediately without modifying
//!   any sample (`sample.to_bits()` identical).
//! - **10 ISO octave bands:** `31, 62, 125, 250, 500, 1000, 2000, 4000, 8000, 16000 Hz`.
//! - **RBJ Audio EQ Cookbook biquads:** Low-shelf at 31 Hz, 1-octave peaking EQ for 62..8000 Hz,
//!   and high-shelf at 16000 Hz, with Nyquist guards for low sample rates.
//! - **Automatic headroom + soft-knee limiter:** Applies `pre_gain_db = -max_positive_band_gain_db`
//!   (`<= 0.0 dB`) followed by a C1-continuous soft-knee `tanh` limiter ensuring `|sample| <= 1.0`.
//! - **Click-free parameter smoothing:** Gain and coefficient transitions ramp smoothly over ~20 ms.
//! - **Real-time safe:** Zero heap allocations in [`AudioEqProcessor::process`] for up to
//!   [`DEFAULT_MAX_CHANNELS`] (8) channels after construction / [`GraphicEq::prepare`].

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use std::f64::consts::{FRAC_1_SQRT_2, PI};

/// Number of graphic equalizer bands.
pub const BAND_COUNT: usize = 10;

/// Standard 10-band ISO octave centre frequencies in Hz.
pub const BAND_FREQUENCIES_HZ: [f64; BAND_COUNT] = [
    31.0, 62.0, 125.0, 250.0, 500.0, 1_000.0, 2_000.0, 4_000.0, 8_000.0, 16_000.0,
];

/// Minimum allowed per-band gain in dB.
pub const MIN_GAIN_DB: f32 = -12.0;

/// Maximum allowed per-band gain in dB.
pub const MAX_GAIN_DB: f32 = 12.0;

/// Default parameter smoothing time in milliseconds.
pub const SMOOTHING_MS: f64 = 20.0;

/// Default pre-allocated channel capacity (covers mono, stereo, 5.1, and 7.1 surround with zero
/// allocations in `process()`).
pub const DEFAULT_MAX_CHANNELS: usize = 8;

/// Peaking EQ quality factor for 1-octave ISO graphic EQ bands (`Q ≈ sqrt(2)`).
const PEAKING_Q: f64 = std::f64::consts::SQRT_2;

/// Low-shelf corner multiplier so the 31 Hz Butterworth shelf (`S = 1.0`) reaches full target
/// gain within ±0.5 dB at 31 Hz without resonant overshoot.
const LOW_SHELF_CORNER_MULT: f64 = 2.25;

/// High-shelf corner divisor so the 16 kHz Butterworth shelf (`S = 1.0`) reaches full target
/// gain within ±0.5 dB at 16 kHz at 44.1/48 kHz sample rates.
const HIGH_SHELF_CORNER_DIV: f64 = 1.55;

/// Threshold below which biquad delay state is flushed to `0.0` (`-400 dBFS`) to prevent
/// x86-64 subnormal/denormal stalls during silence.
const DENORMAL_FLUSH_THRESHOLD: f32 = 1e-20;

/// Hook trait for `audio-out` (e.g. WASAPI real-time callback) to apply playback EQ in place.
///
/// Implementations must be allocation-free and real-time safe inside [`Self::process`] after
/// initialization / preparation.
pub trait AudioEqProcessor: Send {
    /// Processes interleaved `f32` `samples` in place for `channels` and `sample_rate` Hz.
    fn process(&mut self, samples: &mut [f32], channels: usize, sample_rate: u32);
}

/// Curated 10-band graphic EQ studio-reference presets (all gains strictly within `[-12.0, +12.0]` dB).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EqPreset {
    /// All bands at `0.0 dB` (exact bit-identical bypass when settled).
    Flat,
    /// Harman AE (Over-Ear 2018 target): tight sub-bass shelf, neutral midrange, smooth upper-mid presence.
    HarmanAe,
    /// Studio diffuse-field broadcast reference: clean low-end and neutral upper-mid intelligibility.
    DiffuseField,
    /// Hi-Fi acoustic warmth: natural low-mid body, vocal intimacy, and silky treble roll-off.
    HiFiWarmth,
    /// Subtitle & dialogue clarity: attenuates low-end rumble and music bed while lifting 1-4 kHz
    /// vocal intelligibility without harsh sibilance (`+3.5 dB` peak).
    DialogueClarity,
    /// Whisper & ASMR timing isolation: steep sub-bass/hum rejection with crisp consonant extraction.
    WhisperIsolation,
    /// De-Esser / smooth sibilance: tames 4-8 kHz vocal hiss while preserving warm presence.
    DeEsser,
    /// THX Cinema reference: visceral theatrical sub-bass extension, recessed lower-mid mud, clear air.
    ThxCinema,
    /// Anime / J-Pop mastering: tight kick punch, clear lead vocal presence, bright synth shimmer.
    AnimeJpop,
    /// Orchestral concert soundstage: warm cello/timpani weight with airy string detail.
    OrchestralStage,
    /// Late-night ISO-226 equal-loudness compensation for low-volume listening.
    LateNightIso226,
    /// Laptop / small driver compensation: protects tiny cones from sub-bass excursion while boosting punch.
    LaptopSpeaker,
}

impl EqPreset {
    /// Deprecated alias retained for legacy tests/callers; maps to [`Self::ThxCinema`].
    #[doc(hidden)]
    #[allow(non_upper_case_globals)]
    pub const ActionDramatic: Self = Self::ThxCinema;
    /// Deprecated alias retained for legacy tests/callers; maps to [`Self::HiFiWarmth`].
    #[doc(hidden)]
    #[allow(non_upper_case_globals)]
    pub const DramaRomance: Self = Self::HiFiWarmth;
    /// Deprecated alias retained for legacy tests/callers; maps to [`Self::DeEsser`].
    #[doc(hidden)]
    #[allow(non_upper_case_globals)]
    pub const ChillSoft: Self = Self::DeEsser;

    /// All 12 built-in studio-reference presets grouped by studio role.
    pub const ALL: [Self; 12] = [
        Self::Flat,
        Self::HarmanAe,
        Self::DiffuseField,
        Self::HiFiWarmth,
        Self::DialogueClarity,
        Self::WhisperIsolation,
        Self::DeEsser,
        Self::ThxCinema,
        Self::AnimeJpop,
        Self::OrchestralStage,
        Self::LateNightIso226,
        Self::LaptopSpeaker,
    ];

    /// Returns the 10-band gain values in dB (`[31, 62, 125, 250, 500, 1k, 2k, 4k, 8k, 16k] Hz`).
    #[must_use]
    pub const fn gains_db(self) -> [f32; BAND_COUNT] {
        match self {
            Self::Flat => [0.0; BAND_COUNT],
            Self::HarmanAe => [3.5, 2.5, 1.0, 0.0, -0.5, 0.0, 1.5, 2.0, 0.5, -0.5],
            Self::DiffuseField => [-1.5, -1.0, -0.5, 0.0, 0.0, 0.5, 1.5, 2.0, 1.5, 1.0],
            Self::HiFiWarmth => [1.5, 2.0, 2.0, 1.5, 0.5, 1.0, 1.5, 0.5, -0.5, -1.0],
            Self::DialogueClarity => [-6.0, -5.0, -3.5, -2.0, -0.5, 2.0, 3.5, 3.0, -1.5, -3.0],
            Self::WhisperIsolation => [-9.0, -8.0, -6.5, -4.0, -1.0, 2.0, 4.0, 4.5, 2.5, -1.5],
            Self::DeEsser => [0.5, 1.0, 0.5, 0.0, 0.5, 1.0, 0.0, -3.5, -4.5, -3.0],
            Self::ThxCinema => [4.5, 4.0, 2.0, 0.0, -1.5, -0.5, 1.5, 2.5, 3.0, 2.0],
            Self::AnimeJpop => [3.0, 3.5, 1.5, 0.0, -1.0, 1.0, 2.5, 2.0, 3.0, 2.5],
            Self::OrchestralStage => [2.0, 2.5, 1.5, 0.5, 0.0, 0.5, 1.0, 1.5, 2.5, 2.0],
            Self::LateNightIso226 => [3.0, 4.0, 3.0, 1.0, 0.0, 0.5, 2.0, 2.5, 1.0, 0.0],
            Self::LaptopSpeaker => [-7.0, -4.0, 3.5, 3.0, 1.0, 1.5, 2.0, 2.5, 1.5, -1.0],
        }
    }

    /// Human-readable preset name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Flat => "Flat",
            Self::HarmanAe => "Harman AE (Over-Ear)",
            Self::DiffuseField => "Studio Diffuse-Field",
            Self::HiFiWarmth => "Hi-Fi Acoustic Warmth",
            Self::DialogueClarity => "Dialogue Clarity",
            Self::WhisperIsolation => "Whisper & ASMR Timing",
            Self::DeEsser => "De-Esser / Smooth Sibilance",
            Self::ThxCinema => "THX Cinema",
            Self::AnimeJpop => "Anime / J-Pop",
            Self::OrchestralStage => "Orchestral Soundstage",
            Self::LateNightIso226 => "Late-Night ISO-226",
            Self::LaptopSpeaker => "Laptop / Small Driver",
        }
    }
}

/// Normalized Direct Form II Transposed biquad coefficients (`a0 = 1.0`).
#[derive(Debug, Clone, Copy, PartialEq)]
struct BiquadCoeffs {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
}

impl BiquadCoeffs {
    const UNITY: Self = Self {
        b0: 1.0,
        b1: 0.0,
        b2: 0.0,
        a1: 0.0,
        a2: 0.0,
    };

    const ZERO: Self = Self {
        b0: 0.0,
        b1: 0.0,
        b2: 0.0,
        a1: 0.0,
        a2: 0.0,
    };

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn add_assign(&mut self, step: Self) {
        self.b0 += step.b0;
        self.b1 += step.b1;
        self.b2 += step.b2;
        self.a1 += step.a1;
        self.a2 += step.a2;
    }

    #[inline]
    fn step_toward(from: Self, to: Self, inv_steps: f32) -> Self {
        Self {
            b0: (to.b0 - from.b0) * inv_steps,
            b1: (to.b1 - from.b1) * inv_steps,
            b2: (to.b2 - from.b2) * inv_steps,
            a1: (to.a1 - from.a1) * inv_steps,
            a2: (to.a2 - from.a2) * inv_steps,
        }
    }
}

/// Per-channel Direct Form II Transposed delay state.
#[derive(Debug, Clone, Copy, Default)]
struct BiquadState {
    z1: f32,
    z2: f32,
}

/// Computes RBJ Audio EQ Cookbook coefficients for band `band_idx` at `sample_rate` Hz and
/// `gain_db` dB, with Nyquist safety guards.
#[allow(clippy::cast_possible_truncation)]
fn design_band_coeffs(band_idx: usize, sample_rate: u32, gain_db: f32) -> BiquadCoeffs {
    if gain_db.abs() < 1e-6 || sample_rate == 0 {
        return BiquadCoeffs::UNITY;
    }

    let fs = f64::from(sample_rate);
    let nyquist = 0.5 * fs;
    let f_center = BAND_FREQUENCIES_HZ[band_idx];

    // Guard Nyquist cleanly: if centre frequency is at/above 98% of Nyquist, bypass this band.
    if f_center >= 0.49 * fs {
        return BiquadCoeffs::UNITY;
    }

    let a = 10.0_f64.powf(f64::from(gain_db) / 40.0);

    let (b0, b1, b2, a0, a1, a2) = if band_idx == 0 {
        // RBJ Low-Shelf (S = 1.0 maximally flat Butterworth slope)
        let fc = (f_center * LOW_SHELF_CORNER_MULT).min(0.45 * fs);
        let w0 = 2.0 * PI * fc / fs;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = sin_w0 * FRAC_1_SQRT_2;
        let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;

        let b0 = a * ((a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha);
        let b1 = 2.0 * a * ((a - 1.0) - (a + 1.0) * cos_w0);
        let b2 = a * ((a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha);
        let a0 = (a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha;
        let a1 = -2.0 * ((a - 1.0) + (a + 1.0) * cos_w0);
        let a2 = (a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha;
        (b0, b1, b2, a0, a1, a2)
    } else if band_idx == BAND_COUNT - 1 {
        // RBJ High-Shelf (S = 1.0 maximally flat Butterworth slope)
        let fc = (f_center / HIGH_SHELF_CORNER_DIV).min(nyquist * 0.90);
        let w0 = 2.0 * PI * fc / fs;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = sin_w0 * FRAC_1_SQRT_2;
        let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;

        let b0 = a * ((a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha);
        let b1 = -2.0 * a * ((a - 1.0) + (a + 1.0) * cos_w0);
        let b2 = a * ((a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha);
        let a0 = (a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha;
        let a1 = 2.0 * ((a - 1.0) - (a + 1.0) * cos_w0);
        let a2 = (a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha;
        (b0, b1, b2, a0, a1, a2)
    } else {
        // RBJ Peaking EQ
        let w0 = 2.0 * PI * f_center / fs;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = sin_w0 / (2.0 * PEAKING_Q);

        let b0 = 1.0 + alpha * a;
        let b1 = -2.0 * cos_w0;
        let b2 = 1.0 - alpha * a;
        let a0 = 1.0 + alpha / a;
        let a1 = -2.0 * cos_w0;
        let a2 = 1.0 - alpha / a;
        (b0, b1, b2, a0, a1, a2)
    };

    if !a0.is_finite() || a0.abs() < 1e-12 {
        return BiquadCoeffs::UNITY;
    }

    let inv_a0 = 1.0 / a0;
    BiquadCoeffs {
        b0: (b0 * inv_a0) as f32,
        b1: (b1 * inv_a0) as f32,
        b2: (b2 * inv_a0) as f32,
        a1: (a1 * inv_a0) as f32,
        a2: (a2 * inv_a0) as f32,
    }
}

/// Computes automatic headroom pre-gain in dB: `-max_positive_band_gain_db` (always `<= 0.0`).
#[inline]
#[must_use]
pub fn compute_pre_gain_db(gains_db: &[f32; BAND_COUNT]) -> f32 {
    let mut max_pos = 0.0f32;
    for &g in gains_db {
        if g > max_pos {
            max_pos = g;
        }
    }
    -max_pos
}

#[inline]
fn db_to_linear(db: f32) -> f32 {
    10.0_f32.powf(db / 20.0)
}

#[inline]
fn clamp_gain_db(gain_db: f32) -> f32 {
    if gain_db.is_finite() {
        gain_db.clamp(MIN_GAIN_DB, MAX_GAIN_DB)
    } else {
        0.0
    }
}

#[inline(always)]
#[allow(clippy::inline_always)]
fn sanitize_sample(x: f32) -> f32 {
    // Keep 36 dB of headroom, but never feed a corrupt finite spike into delay lines.
    if x.is_finite() {
        x.clamp(-64.0, 64.0)
    } else {
        0.0
    }
}

/// Sanitizes a biquad delay state: replaces non-finite values and flushes subnormal/near-zero
/// tails (`< 1e-20`, `-400 dBFS`) to exact `0.0` so silence never incurs denormal CPU penalties.
#[inline(always)]
#[allow(clippy::inline_always)]
fn sanitize_state(x: f32) -> f32 {
    if x.is_finite() && x.abs() >= DENORMAL_FLUSH_THRESHOLD {
        x
    } else {
        0.0
    }
}

#[cold]
#[inline(never)]
fn soft_limit_knee(x: f32) -> f32 {
    const KNEE: f32 = 0.9;
    const HEADROOM: f32 = 1.0 - KNEE;
    const INV_HEADROOM: f32 = 1.0 / HEADROOM;
    if !x.is_finite() {
        return if x.is_nan() { 0.0 } else { x.signum() };
    }
    let ax = x.abs();
    let excess = (ax - KNEE) * INV_HEADROOM;
    let limited = (KNEE + HEADROOM * excess.tanh()).min(1.0);
    if x.is_sign_negative() {
        -limited
    } else {
        limited
    }
}

/// C1-continuous soft-knee limiter guaranteeing `|y| <= 1.0` for all finite inputs while leaving
/// signals with `|x| <= 0.9` completely linear and uncolored. Non-finite `NaN` maps to `0.0`.
#[inline(always)]
#[allow(clippy::inline_always)]
fn soft_limit(x: f32) -> f32 {
    const KNEE: f32 = 0.9;
    if x.abs() <= KNEE {
        x
    } else {
        soft_limit_knee(x)
    }
}

/// Cached single-byte processing state for zero-overhead flat/disabled bypass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BypassMode {
    Bypass,
    Active,
}

/// Real-time 10-band graphic equalizer for playback output.
#[derive(Debug, Clone)]
pub struct GraphicEq {
    /// Cached `!enabled || (all_target_zero && ramp_remaining == 0)` for a single-branch bypass.
    mode: BypassMode,
    enabled: bool,
    auto_headroom: bool,
    sample_rate: u32,
    max_channels: usize,
    active_channels: usize,

    target_gains_db: [f32; BAND_COUNT],
    cur_coeffs: [BiquadCoeffs; BAND_COUNT],
    target_coeffs: [BiquadCoeffs; BAND_COUNT],
    step_coeffs: [BiquadCoeffs; BAND_COUNT],
    active_band: [bool; BAND_COUNT],

    cur_pre_gain_lin: f32,
    target_pre_gain_lin: f32,
    step_pre_gain_lin: f32,

    ramp_remaining: usize,
    all_target_zero: bool,

    // Flat state array: `[band * max_channels + ch]` for cache-friendly access, 0 allocs in process.
    states: Vec<BiquadState>,
}

impl Default for GraphicEq {
    fn default() -> Self {
        Self::new(48_000, DEFAULT_MAX_CHANNELS)
    }
}

impl GraphicEq {
    /// Creates a new 10-band graphic EQ, **disabled by default** (`enabled = false`), with all
    /// bands flat at `0.0 dB` and pre-allocated state for `max_channels.max(DEFAULT_MAX_CHANNELS)`
    /// channels.
    #[must_use]
    pub fn new(sample_rate: u32, max_channels: usize) -> Self {
        let sr = sample_rate.max(1);
        let ch = max_channels.max(DEFAULT_MAX_CHANNELS);
        Self {
            mode: BypassMode::Bypass,
            enabled: false,
            auto_headroom: true,
            sample_rate: sr,
            max_channels: ch,
            active_channels: 0,
            target_gains_db: [0.0; BAND_COUNT],
            cur_coeffs: [BiquadCoeffs::UNITY; BAND_COUNT],
            target_coeffs: [BiquadCoeffs::UNITY; BAND_COUNT],
            step_coeffs: [BiquadCoeffs::ZERO; BAND_COUNT],
            active_band: [false; BAND_COUNT],
            cur_pre_gain_lin: 1.0,
            target_pre_gain_lin: 1.0,
            step_pre_gain_lin: 0.0,
            ramp_remaining: 0,
            all_target_zero: true,
            states: vec![BiquadState::default(); BAND_COUNT * ch],
        }
    }

    #[inline]
    const fn sync_bypass(&mut self) {
        self.mode = if !self.enabled || (self.all_target_zero && self.ramp_remaining == 0) {
            BypassMode::Bypass
        } else {
            BypassMode::Active
        };
    }

    /// Pre-allocates filter states for `channels` and updates coefficients for `sample_rate` Hz
    /// on the control thread so subsequent [`AudioEqProcessor::process`] calls are 100%
    /// allocation-free.
    pub fn prepare(&mut self, sample_rate: u32, channels: usize) {
        let sr = sample_rate.max(1);
        let mut need_reset = false;
        if channels > self.max_channels {
            self.max_channels = channels;
            self.states
                .resize(BAND_COUNT * self.max_channels, BiquadState::default());
            // Row stride `max_channels` changed; clear delay lines so bands never read stale
            // state from a different band's old stride.
            need_reset = true;
        }
        if channels != self.active_channels {
            if self.active_channels != 0 {
                need_reset = true;
            }
            self.active_channels = channels;
        }
        if sr != self.sample_rate {
            self.sample_rate = sr;
            need_reset = true;
            self.recompute_immediate();
        }
        if need_reset {
            self.reset_states();
        }
    }

    /// Returns whether EQ processing is enabled (`false` by default).
    #[inline]
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Enables or disables EQ processing. When disabled, [`AudioEqProcessor::process`] is an exact
    /// bit-identical bypass. Re-enabling with non-zero gains ramps smoothly from unity over ~20 ms
    /// to avoid clicks.
    pub fn set_enabled(&mut self, enabled: bool) {
        if self.enabled != enabled {
            self.enabled = enabled;
            if !enabled {
                self.reset_states();
                self.cur_coeffs = [BiquadCoeffs::UNITY; BAND_COUNT];
                self.step_coeffs = [BiquadCoeffs::ZERO; BAND_COUNT];
                self.cur_pre_gain_lin = 1.0;
                self.step_pre_gain_lin = 0.0;
                self.ramp_remaining = 0;
            } else if !self.all_target_zero {
                self.schedule_ramp();
            } else {
                self.ramp_remaining = 0;
            }
            self.sync_bypass();
        }
    }

    /// Returns whether automatic headroom (`pre_gain_db = -max_positive_band_gain_db`) is active.
    #[inline]
    #[must_use]
    pub const fn auto_headroom(&self) -> bool {
        self.auto_headroom
    }

    /// Enables or disables automatic headroom pre-gain (enabled by default).
    pub fn set_auto_headroom(&mut self, enabled: bool) {
        if self.auto_headroom != enabled {
            self.auto_headroom = enabled;
            self.schedule_ramp();
        }
    }

    /// Returns the current target automatic headroom pre-gain in dB (`<= 0.0`).
    #[must_use]
    pub fn pre_gain_db(&self) -> f32 {
        if self.auto_headroom {
            compute_pre_gain_db(&self.target_gains_db)
        } else {
            0.0
        }
    }

    /// Returns the configured sample rate in Hz.
    #[inline]
    #[must_use]
    pub const fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Returns the target per-band gains in dB.
    #[inline]
    #[must_use]
    pub const fn band_gains_db(&self) -> &[f32; BAND_COUNT] {
        &self.target_gains_db
    }

    /// Sets the target gain in dB for `band` (`0..10`), clamped to `[MIN_GAIN_DB, MAX_GAIN_DB]`,
    /// smoothly ramped over ~20 ms.
    pub fn set_band_gain_db(&mut self, band: usize, gain_db: f32) {
        if band >= BAND_COUNT {
            return;
        }
        let clamped = clamp_gain_db(gain_db);
        if clamped.to_bits() == self.target_gains_db[band].to_bits() {
            return;
        }
        self.target_gains_db[band] = clamped;
        self.schedule_ramp();
    }

    /// Sets all 10 band gains in dB, clamped to `[MIN_GAIN_DB, MAX_GAIN_DB]`, smoothly ramped
    /// over ~20 ms.
    pub fn set_all_gains_db(&mut self, gains_db: [f32; BAND_COUNT]) {
        let mut changed = false;
        for (slot, &raw) in self.target_gains_db.iter_mut().zip(gains_db.iter()) {
            let clamped = clamp_gain_db(raw);
            if clamped.to_bits() != slot.to_bits() {
                *slot = clamped;
                changed = true;
            }
        }
        if changed {
            self.schedule_ramp();
        }
    }

    /// Applies one of the built-in [`EqPreset`] curves with ~20 ms parameter smoothing.
    pub fn apply_preset(&mut self, preset: EqPreset) {
        self.set_all_gains_db(preset.gains_db());
    }

    /// Snaps all pending parameter smoothing ramps immediately to their target coefficients
    /// (useful after seek/stop or in steady-state measurements).
    pub fn snap_smoothing(&mut self) {
        self.recompute_immediate();
    }

    /// Clears all per-channel biquad delay lines (call on seek or transport stop).
    pub fn reset_states(&mut self) {
        self.states.fill(BiquadState::default());
    }

    /// Returns `true` when [`AudioEqProcessor::process`] will execute an exact bit-identical
    /// bypass (disabled, or enabled with all 10 bands settled at `0.0 dB`).
    #[inline]
    #[must_use]
    pub const fn is_bit_identical_bypass(&self) -> bool {
        matches!(self.mode, BypassMode::Bypass)
    }

    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn smoothing_frames(&self) -> usize {
        ((f64::from(self.sample_rate) * SMOOTHING_MS / 1_000.0).round() as usize).max(1)
    }

    fn schedule_ramp(&mut self) {
        self.all_target_zero = self.target_gains_db.iter().all(|&g| g.abs() < 1e-6);
        self.target_pre_gain_lin = db_to_linear(self.pre_gain_db());

        if !self.enabled {
            for band in 0..BAND_COUNT {
                let target = design_band_coeffs(band, self.sample_rate, self.target_gains_db[band]);
                self.target_coeffs[band] = target;
                self.step_coeffs[band] = BiquadCoeffs::ZERO;
                self.active_band[band] = target != BiquadCoeffs::UNITY;
            }
            self.step_pre_gain_lin = 0.0;
            self.ramp_remaining = 0;
            self.sync_bypass();
            return;
        }

        let ramp_frames = self.smoothing_frames();
        let inv_steps = 1.0 / (ramp_frames as f32);
        let mut any_diff = (self.target_pre_gain_lin - self.cur_pre_gain_lin).abs() > 1e-7;

        for band in 0..BAND_COUNT {
            let target = design_band_coeffs(band, self.sample_rate, self.target_gains_db[band]);
            self.target_coeffs[band] = target;
            if target != self.cur_coeffs[band] {
                any_diff = true;
            }
            self.step_coeffs[band] =
                BiquadCoeffs::step_toward(self.cur_coeffs[band], target, inv_steps);
            self.active_band[band] =
                target != BiquadCoeffs::UNITY || self.cur_coeffs[band] != BiquadCoeffs::UNITY;
        }

        if any_diff {
            self.step_pre_gain_lin = (self.target_pre_gain_lin - self.cur_pre_gain_lin) * inv_steps;
            self.ramp_remaining = ramp_frames;
        } else {
            self.step_pre_gain_lin = 0.0;
            self.ramp_remaining = 0;
        }
        self.sync_bypass();
    }

    fn recompute_immediate(&mut self) {
        self.all_target_zero = self.target_gains_db.iter().all(|&g| g.abs() < 1e-6);
        for band in 0..BAND_COUNT {
            let c = design_band_coeffs(band, self.sample_rate, self.target_gains_db[band]);
            self.cur_coeffs[band] = c;
            self.target_coeffs[band] = c;
            self.step_coeffs[band] = BiquadCoeffs::ZERO;
            self.active_band[band] = c != BiquadCoeffs::UNITY;
        }
        let pg = db_to_linear(self.pre_gain_db());
        self.cur_pre_gain_lin = pg;
        self.target_pre_gain_lin = pg;
        self.step_pre_gain_lin = 0.0;
        self.ramp_remaining = 0;
        if self.all_target_zero {
            self.reset_states();
        }
        self.sync_bypass();
    }

    /// Steady-state zero-ramp stereo fast path: fuses pairs of active bands per memory pass
    /// (with pre-gain + non-finite sanitization folded into the first pass and soft-limiting
    /// folded into the final pass) so coefficients and L/R states stay in registers with half
    /// the memory traffic.
    #[inline]
    #[allow(clippy::too_many_lines)]
    fn process_steady_stereo(&mut self, samples: &mut [f32], frames: usize) {
        let pre_gain = self.cur_pre_gain_lin;
        let apply_pre = (pre_gain - 1.0).abs() > 1e-7;
        let max_ch = self.max_channels;
        let len = frames * 2;
        let buf = &mut samples[..len];

        let mut active = [0usize; BAND_COUNT];
        let mut n_active = 0usize;
        for (band, &is_active) in self.active_band.iter().enumerate() {
            if is_active {
                active[n_active] = band;
                n_active += 1;
            }
        }

        if n_active == 0 {
            for s in buf.iter_mut() {
                let x = sanitize_sample(*s);
                *s = soft_limit(if apply_pre { x * pre_gain } else { x });
            }
            return;
        }

        let mut idx = 0usize;
        while idx < n_active {
            let is_first = idx == 0;
            if idx + 1 < n_active {
                let is_last = idx + 2 == n_active;
                let b0 = active[idx];
                let b1 = active[idx + 1];
                let c0 = self.cur_coeffs[b0];
                let c1 = self.cur_coeffs[b1];
                let base0 = b0 * max_ch;
                let base1 = b1 * max_ch;
                let mut left0 = self.states[base0];
                let mut right0 = self.states[base0 + 1];
                let mut left1 = self.states[base1];
                let mut right1 = self.states[base1 + 1];

                match (is_first, is_last) {
                    (true, true) => {
                        for frame in buf.as_chunks_mut::<2>().0 {
                            let xl = sanitize_sample(frame[0]) * pre_gain;
                            let xr = sanitize_sample(frame[1]) * pre_gain;
                            let y0l = c0.b0 * xl + left0.z1;
                            left0.z1 = c0.b1 * xl - c0.a1 * y0l + left0.z2;
                            left0.z2 = c0.b2 * xl - c0.a2 * y0l;
                            let y1l = c1.b0 * y0l + left1.z1;
                            left1.z1 = c1.b1 * y0l - c1.a1 * y1l + left1.z2;
                            left1.z2 = c1.b2 * y0l - c1.a2 * y1l;
                            frame[0] = soft_limit(y1l);

                            let y0r = c0.b0 * xr + right0.z1;
                            right0.z1 = c0.b1 * xr - c0.a1 * y0r + right0.z2;
                            right0.z2 = c0.b2 * xr - c0.a2 * y0r;
                            let y1r = c1.b0 * y0r + right1.z1;
                            right1.z1 = c1.b1 * y0r - c1.a1 * y1r + right1.z2;
                            right1.z2 = c1.b2 * y0r - c1.a2 * y1r;
                            frame[1] = soft_limit(y1r);
                        }
                    }
                    (true, false) => {
                        for frame in buf.as_chunks_mut::<2>().0 {
                            let xl = sanitize_sample(frame[0]) * pre_gain;
                            let xr = sanitize_sample(frame[1]) * pre_gain;
                            let y0l = c0.b0 * xl + left0.z1;
                            left0.z1 = c0.b1 * xl - c0.a1 * y0l + left0.z2;
                            left0.z2 = c0.b2 * xl - c0.a2 * y0l;
                            let y1l = c1.b0 * y0l + left1.z1;
                            left1.z1 = c1.b1 * y0l - c1.a1 * y1l + left1.z2;
                            left1.z2 = c1.b2 * y0l - c1.a2 * y1l;
                            frame[0] = y1l;

                            let y0r = c0.b0 * xr + right0.z1;
                            right0.z1 = c0.b1 * xr - c0.a1 * y0r + right0.z2;
                            right0.z2 = c0.b2 * xr - c0.a2 * y0r;
                            let y1r = c1.b0 * y0r + right1.z1;
                            right1.z1 = c1.b1 * y0r - c1.a1 * y1r + right1.z2;
                            right1.z2 = c1.b2 * y0r - c1.a2 * y1r;
                            frame[1] = y1r;
                        }
                    }
                    (false, true) => {
                        for frame in buf.as_chunks_mut::<2>().0 {
                            let xl = frame[0];
                            let y0l = c0.b0 * xl + left0.z1;
                            left0.z1 = c0.b1 * xl - c0.a1 * y0l + left0.z2;
                            left0.z2 = c0.b2 * xl - c0.a2 * y0l;
                            let y1l = c1.b0 * y0l + left1.z1;
                            left1.z1 = c1.b1 * y0l - c1.a1 * y1l + left1.z2;
                            left1.z2 = c1.b2 * y0l - c1.a2 * y1l;
                            frame[0] = soft_limit(y1l);

                            let xr = frame[1];
                            let y0r = c0.b0 * xr + right0.z1;
                            right0.z1 = c0.b1 * xr - c0.a1 * y0r + right0.z2;
                            right0.z2 = c0.b2 * xr - c0.a2 * y0r;
                            let y1r = c1.b0 * y0r + right1.z1;
                            right1.z1 = c1.b1 * y0r - c1.a1 * y1r + right1.z2;
                            right1.z2 = c1.b2 * y0r - c1.a2 * y1r;
                            frame[1] = soft_limit(y1r);
                        }
                    }
                    (false, false) => {
                        for frame in buf.as_chunks_mut::<2>().0 {
                            let xl = frame[0];
                            let y0l = c0.b0 * xl + left0.z1;
                            left0.z1 = c0.b1 * xl - c0.a1 * y0l + left0.z2;
                            left0.z2 = c0.b2 * xl - c0.a2 * y0l;
                            let y1l = c1.b0 * y0l + left1.z1;
                            left1.z1 = c1.b1 * y0l - c1.a1 * y1l + left1.z2;
                            left1.z2 = c1.b2 * y0l - c1.a2 * y1l;
                            frame[0] = y1l;

                            let xr = frame[1];
                            let y0r = c0.b0 * xr + right0.z1;
                            right0.z1 = c0.b1 * xr - c0.a1 * y0r + right0.z2;
                            right0.z2 = c0.b2 * xr - c0.a2 * y0r;
                            let y1r = c1.b0 * y0r + right1.z1;
                            right1.z1 = c1.b1 * y0r - c1.a1 * y1r + right1.z2;
                            right1.z2 = c1.b2 * y0r - c1.a2 * y1r;
                            frame[1] = y1r;
                        }
                    }
                }

                self.states[base0].z1 = sanitize_state(left0.z1);
                self.states[base0].z2 = sanitize_state(left0.z2);
                self.states[base0 + 1].z1 = sanitize_state(right0.z1);
                self.states[base0 + 1].z2 = sanitize_state(right0.z2);
                self.states[base1].z1 = sanitize_state(left1.z1);
                self.states[base1].z2 = sanitize_state(left1.z2);
                self.states[base1 + 1].z1 = sanitize_state(right1.z1);
                self.states[base1 + 1].z2 = sanitize_state(right1.z2);
                idx += 2;
            } else {
                // Odd trailing active band (always the last pass).
                let band = active[idx];
                let c = self.cur_coeffs[band];
                let base = band * max_ch;
                let mut left = self.states[base];
                let mut right = self.states[base + 1];

                if is_first {
                    for frame in buf.as_chunks_mut::<2>().0 {
                        let xl = sanitize_sample(frame[0]) * pre_gain;
                        let yl = c.b0 * xl + left.z1;
                        left.z1 = c.b1 * xl - c.a1 * yl + left.z2;
                        left.z2 = c.b2 * xl - c.a2 * yl;
                        frame[0] = soft_limit(yl);

                        let xr = sanitize_sample(frame[1]) * pre_gain;
                        let yr = c.b0 * xr + right.z1;
                        right.z1 = c.b1 * xr - c.a1 * yr + right.z2;
                        right.z2 = c.b2 * xr - c.a2 * yr;
                        frame[1] = soft_limit(yr);
                    }
                } else {
                    for frame in buf.as_chunks_mut::<2>().0 {
                        let xl = frame[0];
                        let yl = c.b0 * xl + left.z1;
                        left.z1 = c.b1 * xl - c.a1 * yl + left.z2;
                        left.z2 = c.b2 * xl - c.a2 * yl;
                        frame[0] = soft_limit(yl);

                        let xr = frame[1];
                        let yr = c.b0 * xr + right.z1;
                        right.z1 = c.b1 * xr - c.a1 * yr + right.z2;
                        right.z2 = c.b2 * xr - c.a2 * yr;
                        frame[1] = soft_limit(yr);
                    }
                }

                self.states[base].z1 = sanitize_state(left.z1);
                self.states[base].z2 = sanitize_state(left.z2);
                self.states[base + 1].z1 = sanitize_state(right.z1);
                self.states[base + 1].z2 = sanitize_state(right.z2);
                idx += 1;
            }
        }
    }

    /// Steady-state arbitrary-channel-count path.
    fn process_steady_generic(&mut self, samples: &mut [f32], channels: usize, frames: usize) {
        let pre_gain = self.cur_pre_gain_lin;
        let max_ch = self.max_channels;
        let len = frames * channels;
        let buf = &mut samples[..len];

        for s in buf.iter_mut() {
            *s = sanitize_sample(*s) * pre_gain;
        }

        for band in 0..BAND_COUNT {
            if !self.active_band[band] {
                continue;
            }
            let c = self.cur_coeffs[band];
            let base = band * max_ch;
            for frame in buf.chunks_exact_mut(channels) {
                for (ch, sample) in frame.iter_mut().enumerate() {
                    let st = &mut self.states[base + ch];
                    let x = *sample;
                    let y = c.b0 * x + st.z1;
                    st.z1 = c.b1 * x - c.a1 * y + st.z2;
                    st.z2 = c.b2 * x - c.a2 * y;
                    *sample = y;
                }
            }
            for ch in 0..channels {
                let st = &mut self.states[base + ch];
                st.z1 = sanitize_state(st.z1);
                st.z2 = sanitize_state(st.z2);
            }
        }

        for s in buf.iter_mut() {
            *s = soft_limit(*s);
        }
    }

    /// Per-frame smoothed transition path (~20 ms ramp, zero clicks or step discontinuities).
    fn process_ramping(&mut self, samples: &mut [f32], channels: usize, frames: usize) {
        let max_ch = self.max_channels;
        let len = frames * channels;
        let buf = &mut samples[..len];

        for frame in buf.chunks_exact_mut(channels) {
            if self.ramp_remaining > 0 {
                self.ramp_remaining -= 1;
                if self.ramp_remaining == 0 {
                    self.cur_coeffs = self.target_coeffs;
                    self.cur_pre_gain_lin = self.target_pre_gain_lin;
                    for band in 0..BAND_COUNT {
                        self.active_band[band] = self.target_coeffs[band] != BiquadCoeffs::UNITY;
                    }
                    self.sync_bypass();
                    if self.all_target_zero {
                        self.reset_states();
                        return;
                    }
                } else {
                    self.cur_pre_gain_lin += self.step_pre_gain_lin;
                    for band in 0..BAND_COUNT {
                        if self.active_band[band] {
                            self.cur_coeffs[band].add_assign(self.step_coeffs[band]);
                        }
                    }
                }
            }

            let pg = self.cur_pre_gain_lin;
            for (ch, sample) in frame.iter_mut().enumerate() {
                let mut x = sanitize_sample(*sample) * pg;
                for band in 0..BAND_COUNT {
                    if !self.active_band[band] {
                        continue;
                    }
                    let c = self.cur_coeffs[band];
                    let st = &mut self.states[band * max_ch + ch];
                    let y = c.b0 * x + st.z1;
                    st.z1 = c.b1 * x - c.a1 * y + st.z2;
                    st.z2 = c.b2 * x - c.a2 * y;
                    x = y;
                }
                *sample = soft_limit(x);
            }
        }

        for band in 0..BAND_COUNT {
            if !self.active_band[band] {
                continue;
            }
            let base = band * max_ch;
            for ch in 0..channels {
                let st = &mut self.states[base + ch];
                st.z1 = sanitize_state(st.z1);
                st.z2 = sanitize_state(st.z2);
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn handle_format_change(&mut self, sample_rate: u32, channels: usize) {
        if channels > self.max_channels {
            // Fallback only if caller exceeds pre-allocated max_channels without calling prepare().
            self.prepare(sample_rate, channels);
            return;
        }
        let mut need_reset = false;
        if channels != self.active_channels {
            if self.active_channels != 0 {
                need_reset = true;
            }
            self.active_channels = channels;
        }
        if sample_rate != self.sample_rate {
            self.sample_rate = sample_rate;
            need_reset = true;
            self.recompute_immediate();
        }
        if need_reset {
            self.reset_states();
        }
    }

    #[inline(never)]
    fn process_active(&mut self, samples: &mut [f32], channels: usize, sample_rate: u32) {
        if channels == 0 || sample_rate == 0 || samples.len() < channels {
            return;
        }

        if sample_rate != self.sample_rate || channels != self.active_channels {
            self.handle_format_change(sample_rate, channels);
            if matches!(self.mode, BypassMode::Bypass) {
                return;
            }
        }

        let frames = samples.len() / channels;

        if self.ramp_remaining > 0 {
            self.process_ramping(samples, channels, frames);
        } else if channels == 2 {
            self.process_steady_stereo(samples, frames);
        } else {
            self.process_steady_generic(samples, channels, frames);
        }
    }
}

impl AudioEqProcessor for GraphicEq {
    #[inline]
    fn process(&mut self, samples: &mut [f32], channels: usize, sample_rate: u32) {
        if matches!(self.mode, BypassMode::Bypass) {
            return;
        }
        self.process_active(samples, channels, sample_rate);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn measure_rms(samples: &[f32]) -> f64 {
        let sum_sq: f64 = samples.iter().map(|&x| f64::from(x) * f64::from(x)).sum();
        (sum_sq / (samples.len().max(1) as f64)).sqrt()
    }

    #[test]
    fn default_off_and_bit_identical_bypass_disabled_and_flat() {
        let mut eq = GraphicEq::new(48_000, 2);
        assert!(!eq.is_enabled());
        assert!(eq.is_bit_identical_bypass());

        let original: Vec<f32> = (0..960)
            .map(|i| ((i as f32) * 0.041_7).sin() * 0.95 + 0.03 * ((i as f32) * 0.37).cos())
            .collect();

        // 1. Disabled -> exact bit-identical bypass.
        let mut buf = original.clone();
        eq.process(&mut buf, 2, 48_000);
        for (a, b) in original.iter().zip(buf.iter()) {
            assert_eq!(
                a.to_bits(),
                b.to_bits(),
                "disabled EQ must be bit-identical"
            );
        }

        // 2. Enabled with all 0.0 dB -> exact bit-identical bypass.
        eq.set_enabled(true);
        assert!(eq.is_bit_identical_bypass());
        let mut buf2 = original.clone();
        eq.process(&mut buf2, 2, 48_000);
        for (a, b) in original.iter().zip(buf2.iter()) {
            assert_eq!(
                a.to_bits(),
                b.to_bits(),
                "enabled all-0 dB EQ must be bit-identical"
            );
        }

        // 3. Enabled -> boosted -> returned to Flat -> after 20 ms ramp, exact bit-identical again.
        eq.set_band_gain_db(5, 6.0);
        eq.snap_smoothing();
        assert!(!eq.is_bit_identical_bypass());
        eq.apply_preset(EqPreset::Flat);
        let mut settle = vec![0.0f32; 2_400 * 2]; // 50 ms > 20 ms ramp
        eq.process(&mut settle, 2, 48_000);
        assert!(eq.is_bit_identical_bypass());
        let mut buf3 = original.clone();
        eq.process(&mut buf3, 2, 48_000);
        for (a, b) in original.iter().zip(buf3.iter()) {
            assert_eq!(
                a.to_bits(),
                b.to_bits(),
                "settled Flat EQ must return to exact bit-identical bypass"
            );
        }
    }

    #[test]
    fn frequency_response_each_of_10_bands_within_half_db() {
        let sr = 48_000u32;
        let amp = 0.25f32; // well below soft-limiter knee (0.9)
        let test_gains = [6.0f32, -6.0f32];

        for &target_db in &test_gains {
            for (band, &freq_hz) in BAND_FREQUENCIES_HZ.iter().enumerate() {
                let mut eq = GraphicEq::new(sr, 2);
                eq.set_enabled(true);
                eq.set_auto_headroom(false);
                eq.set_band_gain_db(band, target_db);
                eq.snap_smoothing();

                // Generate enough cycles for steady-state RMS (at least 0.5 s so 31 Hz has ~15 cycles).
                let total_frames = sr as usize; // 1.0 s
                let mut buf = Vec::with_capacity(total_frames * 2);
                for n in 0..total_frames {
                    #[allow(clippy::cast_possible_truncation)]
                    let v = (2.0 * PI * freq_hz * (n as f64) / f64::from(sr)).sin() as f32 * amp;
                    buf.push(v);
                    buf.push(v);
                }

                let in_rms = measure_rms(&buf[total_frames..]); // second half
                eq.process(&mut buf, 2, sr);
                let out_rms = measure_rms(&buf[total_frames..]); // second half (steady state)
                let measured_db = 20.0 * (out_rms / in_rms).log10();
                let err_db = (measured_db - f64::from(target_db)).abs();
                assert!(
                    err_db <= 0.5,
                    "band {band} ({freq_hz} Hz) target {target_db:+.1} dB measured {measured_db:+.2} dB (err {err_db:.2} dB > 0.5 dB)"
                );
            }
        }
    }

    #[test]
    fn all_presets_within_safe_gain_limits_and_dialogue_clarity_shape() {
        for preset in EqPreset::ALL {
            let gains = preset.gains_db();
            assert_ne!(preset.name(), "");
            for (i, &g) in gains.iter().enumerate() {
                assert!(
                    (MIN_GAIN_DB..=MAX_GAIN_DB).contains(&g),
                    "preset {} band {i} gain {g} dB out of [{MIN_GAIN_DB}, {MAX_GAIN_DB}]",
                    preset.name()
                );
            }
            let pre = compute_pre_gain_db(&gains);
            assert!(pre <= 0.0, "pre_gain_db must be <= 0.0");
        }

        // DialogueClarity must cut lows (31-250 Hz) and boost voice presence (1-4 kHz).
        let dlg = EqPreset::DialogueClarity.gains_db();
        assert!(dlg[0] < 0.0 && dlg[1] < 0.0 && dlg[2] < 0.0);
        assert!(dlg[5] > 0.0 && dlg[6] > 0.0 && dlg[7] > 0.0);
        assert_eq!(EqPreset::ALL.len(), 12);
    }

    #[test]
    fn no_clipping_under_hot_input_and_high_boosts() {
        let sr = 48_000u32;
        let mut eq = GraphicEq::new(sr, 2);
        eq.set_enabled(true);
        eq.set_all_gains_db([12.0; BAND_COUNT]);
        eq.snap_smoothing();
        assert!((eq.pre_gain_db() - (-12.0)).abs() < 1e-5);

        // Even with auto-headroom disabled and +12 dB on all bands + hot 0.99 input, limiter holds |s| <= 1.0.
        eq.set_auto_headroom(false);
        eq.snap_smoothing();
        let mut buf: Vec<f32> = (0..4_800 * 2)
            .map(|i| {
                let t = (i / 2) as f32 / (sr as f32);
                ((2.0 * std::f32::consts::PI * 250.0 * t).sin()
                    + (2.0 * std::f32::consts::PI * 1_000.0 * t).sin()
                    + (2.0 * std::f32::consts::PI * 4_000.0 * t).sin())
                    * 0.99
            })
            .collect();
        eq.process(&mut buf, 2, sr);
        for (idx, &s) in buf.iter().enumerate() {
            assert!(s.is_finite(), "non-finite sample at {idx}");
            assert!(s.abs() <= 1.0, "sample {idx} clipped at {s}");
        }
    }

    #[test]
    fn parameter_smoothing_has_no_step_discontinuity_over_20ms() {
        let sr = 48_000u32;
        let mut eq = GraphicEq::new(sr, 1);
        eq.set_enabled(true);
        eq.set_auto_headroom(false);

        // Feed a smooth 1 kHz sine wave across a sudden 0 dB -> +12 dB step on the 1 kHz band.
        let block_frames = 1_920usize; // 40 ms (20 ms ramp + 20 ms steady)
        let mut buf: Vec<f32> = (0..block_frames)
            .map(|n| {
                #[allow(clippy::cast_possible_truncation)]
                let v = (2.0 * PI * 1_000.0 * (n as f64) / f64::from(sr)).sin() as f32 * 0.2;
                v
            })
            .collect();

        // Trigger the 0 -> +12 dB change right at frame 0 of this block.
        eq.set_band_gain_db(5, 12.0);
        eq.process(&mut buf, 1, sr);

        // Max sample-to-sample derivative for a 1 kHz sine at 48 kHz with amplitude ~0.8 is
        // 0.8 * 2*pi*1000/48000 ≈ 0.105. A step click would cause a jump > 0.35.
        let mut max_diff = 0.0f32;
        for w in buf.windows(2) {
            max_diff = max_diff.max((w[1] - w[0]).abs());
        }
        assert!(
            max_diff < 0.20,
            "detected step discontinuity during 20 ms parameter smoothing: max_diff={max_diff:.4}"
        );
    }

    #[test]
    fn low_sample_rate_nyquist_guard_and_multi_channel_safety() {
        // 8 kHz sample rate: bands 4000, 8000, 16000 Hz hit Nyquist guard cleanly without NaN/Inf.
        let mut eq = GraphicEq::new(8_000, 6);
        eq.set_enabled(true);
        eq.apply_preset(EqPreset::ThxCinema);
        eq.snap_smoothing();

        let mut buf: Vec<f32> = (0..480 * 6)
            .map(|i| ((i as f32) * 0.13).sin() * 0.5)
            .collect();
        eq.process(&mut buf, 6, 8_000);
        for &s in &buf {
            assert!(s.is_finite() && s.abs() <= 1.0);
        }
    }

    #[test]
    fn nan_and_inf_input_do_not_poison_biquad_states_or_rail_output() {
        let sr = 48_000u32;
        let mut eq = GraphicEq::new(sr, 2);
        eq.set_enabled(true);
        eq.apply_preset(EqPreset::DialogueClarity);
        eq.snap_smoothing();

        assert_eq!(soft_limit(f32::NAN).to_bits(), 0.0f32.to_bits());

        let mut buf = vec![0.0f32; 256 * 2];
        buf[0] = f32::NAN;
        buf[1] = f32::INFINITY;
        buf[2] = f32::NEG_INFINITY;
        eq.process(&mut buf, 2, sr);
        for &s in &buf {
            assert!(s.is_finite() && s.abs() <= 1.0, "bad sample {s}");
        }
        // Subsequent silent block must stay near 0 (not stuck at +1.0 from poisoned z1/z2).
        let mut silent = vec![0.0f32; 256 * 2];
        eq.process(&mut silent, 2, sr);
        for &s in &silent {
            assert!(s.abs() < 1e-6, "poisoned delay state leaked {s}");
        }
    }

    #[test]
    fn toggle_enabled_with_active_preset_ramps_smoothly_without_click() {
        let sr = 48_000u32;
        let mut eq = GraphicEq::new(sr, 1);
        eq.set_enabled(true);
        eq.set_auto_headroom(false);
        eq.set_band_gain_db(5, 12.0);
        eq.snap_smoothing();

        // Disable then re-enable with +12 dB still configured.
        eq.set_enabled(false);
        assert!(eq.is_bit_identical_bypass());
        eq.set_enabled(true);

        let mut buf: Vec<f32> = (0..1_920)
            .map(|n| {
                #[allow(clippy::cast_possible_truncation)]
                let v = (2.0 * PI * 1_000.0 * f64::from(n) / f64::from(sr)).sin() as f32 * 0.2;
                v
            })
            .collect();
        eq.process(&mut buf, 1, sr);
        let mut max_diff = 0.0f32;
        for w in buf.windows(2) {
            max_diff = max_diff.max((w[1] - w[0]).abs());
        }
        assert!(
            max_diff < 0.20,
            "re-enabling EQ caused step click: max_diff={max_diff:.4}"
        );
    }

    #[test]
    fn prepare_growing_channels_resets_strided_states_cleanly() {
        let mut eq = GraphicEq::new(48_000, DEFAULT_MAX_CHANNELS);
        eq.set_enabled(true);
        eq.apply_preset(EqPreset::ThxCinema);
        eq.snap_smoothing();
        let mut buf8 = vec![0.5f32; 64 * 8];
        eq.process(&mut buf8, 8, 48_000);

        // Grow beyond DEFAULT_MAX_CHANNELS: stride changes so states must be zeroed.
        eq.prepare(48_000, 12);
        let mut silent12 = vec![0.0f32; 32 * 12];
        eq.process(&mut silent12, 12, 48_000);
        assert!(
            silent12.iter().all(|&s| s == 0.0),
            "stale states leaked across resized channel stride"
        );
    }

    #[test]
    fn steady_stereo_fast_path_matches_generic_path_exactly() {
        let sr = 48_000u32;
        let test_configs: [[f32; BAND_COUNT]; 3] = [
            EqPreset::DialogueClarity.gains_db(),
            [3.0, 2.0, -1.5, -2.0, 1.0, 2.5, 4.0, 3.0, -1.0, -2.5],
            [0.0, 0.0, 0.0, 0.0, 0.0, 6.0, 0.0, 0.0, 0.0, 0.0], // odd (1) active band
        ];
        let input: Vec<f32> = (0..480 * 2)
            .map(|i| ((i as f32) * 0.037).sin() * 0.6 + ((i as f32) * 0.19).cos() * 0.2)
            .collect();

        for gains in test_configs {
            let mut eq_fast = GraphicEq::new(sr, 2);
            eq_fast.set_enabled(true);
            eq_fast.set_all_gains_db(gains);
            eq_fast.snap_smoothing();

            let mut eq_gen = eq_fast.clone();

            let mut out_fast = input.clone();
            let mut out_gen = input.clone();
            eq_fast.process_steady_stereo(&mut out_fast, 480);
            eq_gen.process_steady_generic(&mut out_gen, 2, 480);

            for (i, (&a, &b)) in out_fast.iter().zip(out_gen.iter()).enumerate() {
                assert_eq!(
                    a.to_bits(),
                    b.to_bits(),
                    "stereo fast path diverged from generic at sample {i}: {a} vs {b}"
                );
            }
        }
    }

    #[test]
    fn disabled_gain_roundtrip_to_flat_stays_bit_identical_bypass_when_enabled() {
        let mut eq = GraphicEq::new(48_000, 2);
        // Modify gains while disabled, then return to 0.0 dB before enabling.
        eq.set_band_gain_db(5, 6.0);
        eq.set_band_gain_db(5, 0.0);
        eq.set_enabled(true);
        assert!(
            eq.is_bit_identical_bypass(),
            "enabling flat EQ after disabled edits must stay bit-identical bypass"
        );
        // Samples above 0.9 knee must not be touched by soft_limit on bypass.
        let orig = [0.98f32, -0.97, 0.99, -0.99];
        let mut buf = orig;
        eq.process(&mut buf, 2, 48_000);
        for (a, b) in orig.iter().zip(buf.iter()) {
            assert_eq!(a.to_bits(), b.to_bits());
        }
    }

    #[test]
    fn w19_t10_finite_spikes_do_not_poison_low_frequency_biquads() {
        fn impulse(peak: f32) -> Vec<f32> {
            let mut eq = GraphicEq::new(48_000, 2);
            eq.set_enabled(true);
            eq.set_band_gain_db(0, 12.0);
            eq.snap_smoothing();
            let mut buf = vec![0.0; 4_800 * 2];
            buf[..2].copy_from_slice(&[peak, -peak]);
            eq.process(&mut buf, 2, 48_000);
            buf
        }
        let bounded = impulse(64.0);
        assert!(bounded[2..].iter().any(|x| x.abs() > 0.001));
        for peak in [1e20_f32, f32::MAX] {
            assert!(
                impulse(peak) == bounded,
                "spike reached the delay state: {peak}"
            );
        }
    }

    #[test]
    fn denormal_states_flush_to_zero_and_ramping_sanitizes_states() {
        let sr = 48_000u32;
        let mut eq = GraphicEq::new(sr, 2);
        eq.set_enabled(true);
        eq.apply_preset(EqPreset::DialogueClarity);
        eq.snap_smoothing();

        // Feed tiny impulse then long silence: delay states must flush to exact 0.0 (no subnormals).
        let mut impulse = vec![0.0f32; 480 * 2];
        impulse[0] = 1e-18;
        impulse[1] = -1e-18;
        eq.process(&mut impulse, 2, sr);
        let mut silence = vec![0.0f32; 4_800 * 2];
        for _ in 0..10 {
            eq.process(&mut silence, 2, sr);
        }
        for st in &eq.states {
            assert!(
                !st.z1.is_subnormal() && !st.z2.is_subnormal(),
                "subnormal state leaked: z1={} z2={}",
                st.z1,
                st.z2
            );
        }

        // Ramping path must also sanitize states after NaN/Inf input and handle 0-len / 0-ch safely.
        eq.apply_preset(EqPreset::ThxCinema);
        let mut bad = vec![f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.5];
        eq.process(&mut bad, 2, sr);
        assert!(bad.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
        eq.process(&mut [], 2, sr);
        eq.process(&mut bad, 0, sr);
    }

    #[test]
    fn opus38_sample_rate_switch_resets_biquad_states_and_clamps_extreme_float32() {
        // 1) Switching sample rate after hot signal must reset DF2T delay lines so zero buffer
        // does not emit a high-amplitude pop.
        let mut eq = GraphicEq::new(96_000, 2);
        eq.set_enabled(true);
        eq.set_band_gain_db(0, 12.0);
        eq.snap_smoothing();
        let mut loud = vec![0.9_f32; 512 * 2];
        eq.process(&mut loud, 2, 96_000);

        let mut silence = vec![0.0_f32; 128 * 2];
        eq.process(&mut silence, 2, 44_100);
        assert!(
            silence.iter().all(|&s| s == 0.0),
            "expected zero pop after sample rate switch, max abs = {}",
            silence.iter().map(|s| s.abs()).fold(0.0_f32, f32::max)
        );

        // Repeat test through prepare() before process().
        let mut eq2 = GraphicEq::new(96_000, 2);
        eq2.set_enabled(true);
        eq2.set_band_gain_db(0, 12.0);
        eq2.snap_smoothing();
        let mut loud2 = vec![0.9_f32; 512 * 2];
        eq2.process(&mut loud2, 2, 96_000);
        eq2.prepare(44_100, 2);
        let mut silence2 = vec![0.0_f32; 128 * 2];
        eq2.process(&mut silence2, 2, 44_100);
        assert!(silence2.iter().all(|&s| s == 0.0));

        // 2) Extreme finite float32 samples (1e20 / f32::MAX) must NOT poison biquad states to NaN.
        let mut extreme = vec![1e20_f32, -f32::MAX, 0.25, -0.25];
        eq2.process(&mut extreme, 2, 44_100);
        assert!(extreme.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
        let mut follow_up = vec![0.25_f32; 64 * 2];
        eq2.process(&mut follow_up, 2, 44_100);
        assert!(
            follow_up.iter().all(|s| s.is_finite() && s.abs() <= 1.0),
            "extreme float32 must not latch biquad delay lines into NaN"
        );
    }
}
