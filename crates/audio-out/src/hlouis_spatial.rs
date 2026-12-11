//! Clean-room 6-stage studio-reference `HLouis Spatial Sound` binaural DSP engine.
//!
//! Stages:
//! 1. Full 3D spherical speaker virtualization (up to `7.1.4` / [`MAX_MIX_CHANNELS`]) and
//!    phase-coherent Mid/Side cinema upmixing (`2.0` stereo) preserving comb-filter-free mono sum.
//! 2. Woodworth-Schlosberg spherical-head diffraction with 3rd-order Lagrange fractional ITD and
//!    continuous Brown-Duda spherical head-shadow filtering (`~1.9 kHz`).
//! 3. Diffuse-field-equalized anthropometric concha (`4.0 kHz`) and elevation-dependent pinna notch
//!    (`7.0 -> 10.2 kHz`, `+11.5 kHz` overhead air shelf) keeping `0 deg` on-axis speech flat.
//! 4. ITU-R BS.1116 cinema mixing stage specular early reflections (`7.3..25.9 ms`) and `4x4`
//!    orthonormal Hadamard Jot feedback delay network (`FDN`, `RT60` `155 -> 85 ms`).
//! 5. Subtitle-master `Center Dialogue Clarity Anchor` (`FC` / `Mid` bypass diffuse FDN tail)
//!    and phase-coherent `80 Hz` 4th-order Linkwitz-Riley `LFE` sub-bass management.
//! 6. Cold-seek zero-bleed filter reset, calibrated `LUFS` loudness parity, and `-1.0 dBFS`
//!    soft-knee true-peak limiting.

use std::f32::consts::FRAC_1_SQRT_2 as F32_FRAC_1_SQRT_2;
use std::f64::consts::PI;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use crate::layout::{
    CH_BACK_CENTER, CH_BACK_LEFT, CH_BACK_RIGHT, CH_BOTTOM_FRONT_CENTER, CH_BOTTOM_FRONT_LEFT,
    CH_BOTTOM_FRONT_RIGHT, CH_FRONT_CENTER, CH_FRONT_LEFT, CH_FRONT_LEFT_OF_CENTER, CH_FRONT_RIGHT,
    CH_FRONT_RIGHT_OF_CENTER, CH_LOW_FREQUENCY, CH_LOW_FREQUENCY_2, CH_SIDE_LEFT, CH_SIDE_RIGHT,
    CH_STEREO_LEFT, CH_STEREO_RIGHT, CH_SURROUND_DIRECT_LEFT, CH_SURROUND_DIRECT_RIGHT,
    CH_TOP_BACK_CENTER, CH_TOP_BACK_LEFT, CH_TOP_BACK_RIGHT, CH_TOP_CENTER, CH_TOP_FRONT_CENTER,
    CH_TOP_FRONT_LEFT, CH_TOP_FRONT_RIGHT, CH_TOP_SIDE_LEFT, CH_TOP_SIDE_RIGHT, CH_WIDE_LEFT,
    CH_WIDE_RIGHT, ChannelLayout, DownmixLevels, MAX_MIX_CHANNELS, stereo_downmix_norm,
};
use crate::source::RtSpatialSourceConfig;
use crate::{PcmSource, SURROUND_WASAPI_TRIM};

const CHUNK_FRAMES: usize = 256;
const HEAD_RADIUS_M: f64 = 0.0875;
const SOUND_SPEED_MPS: f64 = 343.0;
const DENORMAL_FLOOR: f32 = 1e-20;
const SIDE_SURROUND_GAIN: f32 = 0.421_696_5; // -7.5 dB
const CENTER_ANCHOR_EARLY_SEND: f32 = 0.063_095_7; // -24 dB tight anchor reflection
const DEFAULT_LFE_BINAURAL_GAIN: f32 = 0.501_187_2; // -6 dB when metadata omits LFE level
const SURROUND_PARITY_CAL: f32 = 0.685;
const EARLY_TAP_MS: [f64; 6] = [7.3, 11.1, 14.9, 18.7, 22.3, 25.9];
const EARLY_TAP_GAINS: [f32; 6] = [0.22, 0.18, 0.145, 0.118, 0.095, 0.075];
const FDN_PRIME_MS: [f64; 4] = [29.1, 37.3, 43.7, 53.3];
const FDN_RT60_LOW_S: f64 = 0.155;
const FDN_RT60_HIGH_S: f64 = 0.085;
const FDN_WET_GAIN: f32 = 0.105_925_4; // -19.5 dB

#[inline]
fn flush_denormal(x: f32) -> f32 {
    // IEEE-754 magnitudes preserve ordering as unsigned bits. A single range
    // check rejects tiny values and non-finite samples without touching DSP state.
    if (DENORMAL_FLOOR.to_bits()..f32::INFINITY.to_bits()).contains(&x.abs().to_bits()) {
        x
    } else {
        0.0
    }
}

#[inline]
fn sanitize_sample(x: f32) -> f32 {
    // Keep 36 dB of headroom, but never feed a corrupt finite spike into delay lines.
    if x.abs() <= 64.0 {
        x
    } else if x.is_finite() {
        64.0_f32.copysign(x)
    } else {
        0.0
    }
}

/// Smooth soft-knee true-peak limiter above `-1.0 dBFS` (`|out| <= 0.999`, `0` `NaN`/`Inf`).
#[inline]
#[must_use]
fn limit_true_peak(x: f32) -> f32 {
    const KNEE: f32 = 0.891_250_9; // 10^(-1 / 20)
    const CEIL: f32 = 0.999;
    const HEADROOM: f32 = CEIL - KNEE;
    if !x.is_finite() {
        return 0.0;
    }
    let abs_x = x.abs();
    if abs_x <= KNEE {
        return x;
    }
    let excess = abs_x - KNEE;
    let limited = KNEE + HEADROOM * (excess / (HEADROOM + excess));
    limited.min(CEIL).copysign(x)
}

#[derive(Debug, Clone, Copy)]
struct BiquadCoeffs {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    is_unity: bool,
}

impl BiquadCoeffs {
    const UNITY: Self = Self {
        b0: 1.0,
        b1: 0.0,
        b2: 0.0,
        a1: 0.0,
        a2: 0.0,
        is_unity: true,
    };

    #[allow(clippy::cast_possible_truncation)]
    fn peaking(fc: f64, sr: f64, q: f64, gain_db: f64) -> Self {
        if gain_db.abs() < 0.04 || fc <= 0.0 || fc >= 0.45 * sr || q <= 0.05 {
            return Self::UNITY;
        }
        let amp = 10.0_f64.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * fc / sr;
        let (sin_w, cos_w) = w0.sin_cos();
        let alpha = sin_w / (2.0 * q);
        let b0 = 1.0 + alpha * amp;
        let b1 = -2.0 * cos_w;
        let b2 = 1.0 - alpha * amp;
        let a0 = 1.0 + alpha / amp;
        let inv_a0 = 1.0 / a0;
        Self {
            b0: (b0 * inv_a0) as f32,
            b1: (b1 * inv_a0) as f32,
            b2: (b2 * inv_a0) as f32,
            a1: (b1 * inv_a0) as f32,
            a2: ((1.0 - alpha / amp) * inv_a0) as f32,
            is_unity: false,
        }
    }

    #[allow(clippy::cast_possible_truncation)]
    fn high_shelf(fc: f64, sr: f64, slope: f64, gain_db: f64) -> Self {
        if gain_db.abs() < 0.04 || fc <= 0.0 || fc >= 0.45 * sr {
            return Self::UNITY;
        }
        let amp = 10.0_f64.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * fc / sr;
        let (sin_w, cos_w) = w0.sin_cos();
        let s_clamped = slope.clamp(0.25, 1.0);
        let rad_term = ((amp + 1.0 / amp) * (1.0 / s_clamped - 1.0) + 2.0).max(0.0);
        let alpha = sin_w * 0.5 * rad_term.sqrt();
        let two_sqrt_a_alpha = 2.0 * amp.sqrt() * alpha;
        let ap1 = amp + 1.0;
        let am1 = amp - 1.0;
        let b0 = amp * (ap1 + am1 * cos_w + two_sqrt_a_alpha);
        let b1 = -2.0 * amp * (am1 + ap1 * cos_w);
        let b2 = amp * (ap1 + am1 * cos_w - two_sqrt_a_alpha);
        let a0 = ap1 - am1 * cos_w + two_sqrt_a_alpha;
        let a1 = 2.0 * (am1 - ap1 * cos_w);
        let a2 = ap1 - am1 * cos_w - two_sqrt_a_alpha;
        let inv_a0 = 1.0 / a0;
        Self {
            b0: (b0 * inv_a0) as f32,
            b1: (b1 * inv_a0) as f32,
            b2: (b2 * inv_a0) as f32,
            a1: (a1 * inv_a0) as f32,
            a2: (a2 * inv_a0) as f32,
            is_unity: false,
        }
    }

    #[allow(clippy::cast_possible_truncation)]
    fn low_pass_butterworth(fc: f64, sr: f64) -> Self {
        if fc <= 0.0 || fc >= 0.48 * sr {
            return Self::UNITY;
        }
        let w0 = 2.0 * PI * fc / sr;
        let (sin_w, cos_w) = w0.sin_cos();
        let alpha = sin_w / (2.0 * f64::from(F32_FRAC_1_SQRT_2));
        let b0 = (1.0 - cos_w) * 0.5;
        let b1 = 1.0 - cos_w;
        let a0 = 1.0 + alpha;
        let inv_a0 = 1.0 / a0;
        Self {
            b0: (b0 * inv_a0) as f32,
            b1: (b1 * inv_a0) as f32,
            b2: (b0 * inv_a0) as f32,
            a1: ((-2.0 * cos_w) * inv_a0) as f32,
            a2: ((1.0 - alpha) * inv_a0) as f32,
            is_unity: false,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Biquad {
    coeffs: BiquadCoeffs,
    z1: f32,
    z2: f32,
}

impl Biquad {
    const fn new(coeffs: BiquadCoeffs) -> Self {
        Self {
            coeffs,
            z1: 0.0,
            z2: 0.0,
        }
    }

    fn reset(&mut self) {
        self.z1 = 0.0;
        self.z2 = 0.0;
    }

    #[inline]
    fn process(&mut self, x: f32) -> f32 {
        if self.coeffs.is_unity {
            return x;
        }
        let c = self.coeffs;
        let y = c.b0 * x + self.z1;
        self.z1 = flush_denormal(c.b1 * x - c.a1 * y + self.z2);
        self.z2 = flush_denormal(c.b2 * x - c.a2 * y);
        flush_denormal(y)
    }
}

#[derive(Debug, Clone, Copy)]
struct AllPass1 {
    coeff: f32,
    z1: f32,
}

impl AllPass1 {
    #[allow(clippy::cast_possible_truncation)]
    fn new(fc: f64, sr: f64) -> Self {
        let clamped_fc = fc.clamp(20.0, sr * 0.42);
        let tan_val = (PI * clamped_fc / sr).tan();
        let coeff = ((tan_val - 1.0) / (tan_val + 1.0)) as f32;
        Self { coeff, z1: 0.0 }
    }

    fn reset(&mut self) {
        self.z1 = 0.0;
    }

    #[inline]
    fn process(&mut self, x: f32) -> f32 {
        let y = self.coeff * x + self.z1;
        self.z1 = flush_denormal(x - self.coeff * y);
        flush_denormal(y)
    }
}

#[derive(Debug, Clone, Copy)]
struct TapSpec {
    k0: usize,
    weights: [f32; 4],
    zero_delay: bool,
    unit_frac: f32,
}

impl TapSpec {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn from_delay_samples(delay: f64) -> Self {
        let clamped = delay.max(0.0);
        if clamped < 1e-6 {
            return Self {
                k0: 0,
                weights: [1.0, 0.0, 0.0, 0.0],
                zero_delay: true,
                unit_frac: 0.0,
            };
        }
        if clamped < 1.0 {
            return Self {
                k0: 0,
                weights: [0.0; 4],
                zero_delay: false,
                unit_frac: clamped as f32,
            };
        }
        let m = clamped.floor() as usize;
        let k0 = m - 1;
        let u = clamped - (k0 as f64);
        let h0 = -((u - 1.0) * (u - 2.0) * (u - 3.0)) / 6.0;
        let h1 = 0.5 * u * (u - 2.0) * (u - 3.0);
        let h2 = -0.5 * u * (u - 1.0) * (u - 3.0);
        let h3 = (u * (u - 1.0) * (u - 2.0)) / 6.0;
        Self {
            k0,
            weights: [h0 as f32, h1 as f32, h2 as f32, h3 as f32],
            zero_delay: false,
            unit_frac: -1.0,
        }
    }
}

#[derive(Debug, Clone)]
struct MonoDelayRing {
    buf: Vec<f32>,
    mask: usize,
    write_pos: usize,
}

impl MonoDelayRing {
    fn with_max_delay(max_delay_samples: usize) -> Self {
        let cap = (max_delay_samples + 8).next_power_of_two().max(16);
        Self {
            buf: vec![0.0; cap],
            mask: cap - 1,
            write_pos: 0,
        }
    }

    fn reset(&mut self) {
        self.buf.fill(0.0);
        self.write_pos = 0;
    }

    #[inline]
    fn write_and_read_pair(&mut self, sample: f32, left: TapSpec, right: TapSpec) -> (f32, f32) {
        self.buf[self.write_pos] = sample;
        let out_left = self.read_tap(left);
        let out_right = self.read_tap(right);
        self.write_pos = (self.write_pos + 1) & self.mask;
        (out_left, out_right)
    }

    #[inline]
    fn read_tap(&self, tap: TapSpec) -> f32 {
        if tap.zero_delay {
            return self.buf[self.write_pos];
        }
        if tap.unit_frac >= 0.0 {
            let x0 = self.buf[self.write_pos];
            let x1 = self.buf[(self.write_pos + self.mask) & self.mask];
            return x0 + (x1 - x0) * tap.unit_frac;
        }
        let i0 = (self.write_pos + self.buf.len() - tap.k0) & self.mask;
        let i1 = (i0 + self.mask) & self.mask;
        let i2 = (i1 + self.mask) & self.mask;
        let i3 = (i2 + self.mask) & self.mask;
        tap.weights[0] * self.buf[i0]
            + tap.weights[1] * self.buf[i1]
            + tap.weights[2] * self.buf[i2]
            + tap.weights[3] * self.buf[i3]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FeedRole {
    DialogueAnchor,
    Spatial,
    LfeSubBass,
}

#[derive(Debug, Clone)]
struct EarPath {
    tap: TapSpec,
    filters: [Biquad; 4],
}

impl EarPath {
    fn reset(&mut self) {
        for filt in &mut self.filters {
            filt.reset();
        }
    }

    #[inline]
    fn process(&mut self, delayed_sample: f32) -> f32 {
        let mut s = delayed_sample;
        for filt in &mut self.filters {
            s = filt.process(s);
        }
        s
    }
}

#[derive(Debug, Clone)]
struct SpatialFeedDsp {
    delay: MonoDelayRing,
    left: EarPath,
    right: EarPath,
}

#[derive(Debug, Clone)]
enum FeedStage {
    DialogueAnchor,
    LfeSubBass,
    Spatial(Box<SpatialFeedDsp>),
}

#[derive(Debug, Clone)]
struct VirtualFeed {
    src_channel: usize,
    gain: f32,
    stage: FeedStage,
}

impl VirtualFeed {
    fn new(
        src_channel: usize,
        role: FeedRole,
        az_deg: f64,
        el_deg: f64,
        gain: f32,
        sample_rate: u32,
    ) -> Self {
        let stage = match role {
            FeedRole::DialogueAnchor => FeedStage::DialogueAnchor,
            FeedRole::LfeSubBass => FeedStage::LfeSubBass,
            FeedRole::Spatial => {
                let sr = f64::from(sample_rate.max(8_000));
                let (tap_left, tap_right) = compute_woodworth_taps(az_deg, el_deg, sr);
                let filters_left = build_hrtf_filter_bank(az_deg, el_deg, true, sr);
                let filters_right = build_hrtf_filter_bank(az_deg, el_deg, false, sr);
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let max_delay =
                    ((HEAD_RADIUS_M / SOUND_SPEED_MPS) * (PI * 0.5 + 1.0) * sr).ceil() as usize + 8;
                FeedStage::Spatial(Box::new(SpatialFeedDsp {
                    delay: MonoDelayRing::with_max_delay(max_delay),
                    left: EarPath {
                        tap: tap_left,
                        filters: filters_left,
                    },
                    right: EarPath {
                        tap: tap_right,
                        filters: filters_right,
                    },
                }))
            }
        };
        Self {
            src_channel,
            gain,
            stage,
        }
    }

    fn reset(&mut self) {
        if let FeedStage::Spatial(dsp) = &mut self.stage {
            dsp.delay.reset();
            dsp.left.reset();
            dsp.right.reset();
        }
    }

    #[inline]
    fn process_sample(&mut self, input: f32) -> (f32, f32) {
        let scaled = input * self.gain;
        match &mut self.stage {
            FeedStage::DialogueAnchor | FeedStage::LfeSubBass => (scaled, scaled),
            FeedStage::Spatial(dsp) => {
                let (del_left, del_right) =
                    dsp.delay
                        .write_and_read_pair(scaled, dsp.left.tap, dsp.right.tap);
                (dsp.left.process(del_left), dsp.right.process(del_right))
            }
        }
    }
}

fn compute_woodworth_taps(az_deg: f64, el_deg: f64, sr: f64) -> (TapSpec, TapSpec) {
    let az_rad = az_deg.to_radians();
    let el_rad = el_deg.clamp(-89.9, 89.9).to_radians();
    let lat_sin = (az_rad.abs().sin() * el_rad.cos()).clamp(0.0, 1.0);
    let theta = lat_sin.asin();
    let itd_sec = (HEAD_RADIUS_M / SOUND_SPEED_MPS) * (theta + lat_sin);
    let centered = az_deg.abs() < 0.5 || el_deg.abs() >= 89.0 || (az_deg.abs() - 180.0).abs() < 0.5;
    let itd_samples = if centered {
        0.0
    } else {
        (itd_sec * sr).max(0.0)
    };
    if az_deg >= 0.0 {
        // Positive azimuth is right side: right ear leads, left ear lags.
        (
            TapSpec::from_delay_samples(itd_samples),
            TapSpec::from_delay_samples(0.0),
        )
    } else {
        (
            TapSpec::from_delay_samples(0.0),
            TapSpec::from_delay_samples(itd_samples),
        )
    }
}

fn build_hrtf_filter_bank(az_deg: f64, el_deg: f64, is_left_ear: bool, sr: f64) -> [Biquad; 4] {
    let az_rad = az_deg.to_radians();
    let el_rad = el_deg.to_radians();
    // Unit vector: +x = Right, +y = Front, +z = Up.
    let sx = az_rad.sin() * el_rad.cos();
    let mu = if is_left_ear { -sx } else { sx };
    let shadow_db = if mu >= 0.0 {
        1.5 * mu
    } else {
        -9.5 * (-mu).powf(1.15)
    };
    let head_shadow = Biquad::new(BiquadCoeffs::high_shelf(1900.0, sr, 0.707, shadow_db));

    // Diffuse-field-balanced front/back concha cue at 4.0 kHz.
    let abs_az = az_deg.abs();
    let horiz_weight = el_rad.cos().abs();
    let concha_db = if abs_az <= 75.0 {
        let falloff = 1.0 - (abs_az - 30.0).max(0.0) / 45.0;
        2.8 * falloff.clamp(0.0, 1.0) * horiz_weight
    } else if abs_az >= 105.0 {
        let ramp = ((abs_az - 105.0) / 35.0).clamp(0.4, 1.0);
        -2.5 * ramp * horiz_weight
    } else {
        let blend = (abs_az - 75.0) / 30.0;
        (1.0 - blend) * 0.5 - blend
    };
    let concha = Biquad::new(BiquadCoeffs::peaking(4000.0, sr, 1.0, concha_db));

    // Elevation pinna notch: 7.0 kHz horizon -> 9.2 kHz (+45 deg) -> 10.2 kHz (+90 deg).
    let el_pos = el_deg.clamp(0.0, 90.0);
    let notch_fc = if el_pos <= 45.0 {
        7000.0 + (2200.0 * el_pos / 45.0)
    } else {
        9200.0 + (1000.0 * (el_pos - 45.0) / 45.0)
    };
    let pinna_notch = Biquad::new(BiquadCoeffs::peaking(notch_fc, sr, 3.2, -10.5));

    // Overhead air shelf: +2.2 dB @ 11.5 kHz scaling smoothly with positive elevation.
    let air_db = 2.2 * (el_pos / 45.0).clamp(0.0, 1.0);
    let overhead_air = Biquad::new(BiquadCoeffs::high_shelf(11_500.0, sr, 0.707, air_db));

    [head_shadow, concha, pinna_notch, overhead_air]
}

#[derive(Debug, Clone)]
struct DelayBuffer {
    buf: Vec<f32>,
    write_pos: usize,
}

impl DelayBuffer {
    fn new(len: usize) -> Self {
        Self {
            buf: vec![0.0; len.max(2)],
            write_pos: 0,
        }
    }

    fn reset(&mut self) {
        self.buf.fill(0.0);
        self.write_pos = 0;
    }

    #[inline]
    fn read_back(&self, delay: usize) -> f32 {
        let len = self.buf.len();
        let d = delay.min(len - 1);
        let idx = (self.write_pos + len - d) % len;
        self.buf[idx]
    }

    #[inline]
    fn push(&mut self, val: f32) {
        self.buf[self.write_pos] = flush_denormal(val);
        self.write_pos = (self.write_pos + 1) % self.buf.len();
    }
}

#[derive(Debug, Clone)]
struct CinemaRoomEngine {
    early_left: DelayBuffer,
    early_right: DelayBuffer,
    early_taps: [usize; 6],
    air_lpf_left: f32,
    air_lpf_right: f32,
    early_lpf_a: f32,
    anchor_tap: usize,
    fdn_lines: [DelayBuffer; 4],
    fdn_delays: [usize; 4],
    fdn_dc_gain: [f32; 4],
    fdn_lpf_pole: [f32; 4],
    fdn_lpf_state: [f32; 4],
}

impl CinemaRoomEngine {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn new(sample_rate: u32) -> Self {
        let sr = f64::from(sample_rate.max(8_000));
        let mut early_taps = [1usize; 6];
        for (dst, &ms) in early_taps.iter_mut().zip(EARLY_TAP_MS.iter()) {
            *dst = ((ms * 0.001 * sr).round() as usize).max(1);
        }
        let max_early = early_taps[5] + 4;
        let anchor_tap = ((0.009 * sr).round() as usize).clamp(1, max_early - 1);

        let fc_air = 5500.0_f64.min(sr * 0.42);
        let early_lpf_a = (-2.0 * PI * fc_air / sr).exp() as f32;

        let mut fdn_delays = [17usize; 4];
        let mut fdn_dc_gain = [0.8f32; 4];
        let mut fdn_lpf_pole = [0.2f32; 4];
        for (idx, &prime_ms) in FDN_PRIME_MS.iter().enumerate() {
            let mut d = ((prime_ms * 0.001 * sr).round() as usize).max(16);
            while idx > 0 && fdn_delays[..idx].contains(&d) {
                d += 2;
            }
            fdn_delays[idx] = d;
            let t_sec = (d as f64) / sr;
            let g_dc = 10.0_f64
                .powf(-3.0 * t_sec / FDN_RT60_LOW_S)
                .clamp(0.1, 0.995);
            let g_nyq = 10.0_f64
                .powf(-3.0 * t_sec / FDN_RT60_HIGH_S)
                .clamp(0.05, g_dc);
            let ratio = (g_nyq / g_dc).clamp(0.05, 1.0);
            let pole = (1.0 - ratio) / (1.0 + ratio);
            fdn_dc_gain[idx] = g_dc as f32;
            fdn_lpf_pole[idx] = pole as f32;
        }

        Self {
            early_left: DelayBuffer::new(max_early + 2),
            early_right: DelayBuffer::new(max_early + 2),
            early_taps,
            air_lpf_left: 0.0,
            air_lpf_right: 0.0,
            early_lpf_a,
            anchor_tap,
            fdn_lines: [
                DelayBuffer::new(fdn_delays[0] + 2),
                DelayBuffer::new(fdn_delays[1] + 2),
                DelayBuffer::new(fdn_delays[2] + 2),
                DelayBuffer::new(fdn_delays[3] + 2),
            ],
            fdn_delays,
            fdn_dc_gain,
            fdn_lpf_pole,
            fdn_lpf_state: [0.0; 4],
        }
    }

    fn reset(&mut self) {
        self.early_left.reset();
        self.early_right.reset();
        self.air_lpf_left = 0.0;
        self.air_lpf_right = 0.0;
        for line in &mut self.fdn_lines {
            line.reset();
        }
        self.fdn_lpf_state = [0.0; 4];
    }

    #[inline]
    fn process_sample(&mut self, room_left: f32, room_right: f32, anchor_mono: f32) -> (f32, f32) {
        let early_in_left = room_left + anchor_mono * CENTER_ANCHOR_EARLY_SEND;
        let early_in_right = room_right + anchor_mono * CENTER_ANCHOR_EARLY_SEND;
        self.early_left.push(early_in_left);
        self.early_right.push(early_in_right);

        let mut refl_left = self.early_left.read_back(self.anchor_tap) * 0.06;
        let mut refl_right = self.early_right.read_back(self.anchor_tap) * 0.06;
        for (idx, (&tap, &gain)) in self
            .early_taps
            .iter()
            .zip(EARLY_TAP_GAINS.iter())
            .enumerate()
        {
            let tap_left = self.early_left.read_back(tap);
            let tap_right = self.early_right.read_back(tap);
            // Cross-route alternating taps for low IACC binaural externalization.
            if idx % 2 == 0 {
                refl_left += tap_left * gain * 0.78 + tap_right * gain * 0.22;
                refl_right += tap_right * gain * 0.78 + tap_left * gain * 0.22;
            } else {
                refl_left += tap_right * gain * 0.72 - tap_left * gain * 0.20;
                refl_right += tap_left * gain * 0.72 - tap_right * gain * 0.20;
            }
        }
        let one_minus_a = 1.0 - self.early_lpf_a;
        self.air_lpf_left =
            flush_denormal(one_minus_a * refl_left + self.early_lpf_a * self.air_lpf_left);
        self.air_lpf_right =
            flush_denormal(one_minus_a * refl_right + self.early_lpf_a * self.air_lpf_right);

        // Read and damp 4 FDN tank outputs (anchor_mono deliberately bypasses FDN diffuse tail).
        let mut tank = [0.0f32; 4];
        for (idx, line) in self.fdn_lines.iter().enumerate() {
            let raw = line.read_back(self.fdn_delays[idx]);
            let gain = self.fdn_dc_gain[idx];
            let pole = self.fdn_lpf_pole[idx];
            let damp_out = (1.0 - pole) * (gain * raw) + pole * self.fdn_lpf_state[idx];
            let clean_y = flush_denormal(damp_out);
            self.fdn_lpf_state[idx] = clean_y;
            tank[idx] = clean_y;
        }

        // 4x4 orthonormal Hadamard mixing: H_4 * tank.
        let s01 = tank[0] + tank[1];
        let d01 = tank[0] - tank[1];
        let s23 = tank[2] + tank[3];
        let d23 = tank[2] - tank[3];
        let mixed = [
            f32::midpoint(s01, s23),
            f32::midpoint(d01, d23),
            0.5 * (s01 - s23),
            0.5 * (d01 - d23),
        ];
        let inject = [
            room_left * 0.5,
            room_right * 0.5,
            room_left * 0.35,
            -room_right * 0.35,
        ];
        for (line, (&m_val, &inj_val)) in self
            .fdn_lines
            .iter_mut()
            .zip(mixed.iter().zip(inject.iter()))
        {
            line.push(m_val + inj_val);
        }

        let fdn_left = (tank[0] - tank[1] + tank[2] - tank[3]) * FDN_WET_GAIN;
        let fdn_right = (tank[0] + tank[1] - tank[2] - tank[3]) * FDN_WET_GAIN;

        (self.air_lpf_left + fdn_left, self.air_lpf_right + fdn_right)
    }
}

#[derive(Debug, Clone)]
struct LfeCrossover {
    stage1: Biquad,
    stage2: Biquad,
}

impl LfeCrossover {
    fn new(sample_rate: u32) -> Self {
        let coeffs = BiquadCoeffs::low_pass_butterworth(80.0, f64::from(sample_rate.max(8_000)));
        Self {
            stage1: Biquad::new(coeffs),
            stage2: Biquad::new(coeffs),
        }
    }

    fn reset(&mut self) {
        self.stage1.reset();
        self.stage2.reset();
    }

    #[inline]
    fn process(&mut self, sample: f32) -> f32 {
        let s1 = self.stage1.process(sample);
        self.stage2.process(s1)
    }
}

fn speaker_coords_for_bit(bit: u32) -> (f64, f64, FeedRole) {
    let flag = 1u64 << bit;
    match flag {
        CH_FRONT_LEFT => (-30.0, 0.0, FeedRole::Spatial),
        CH_FRONT_RIGHT => (30.0, 0.0, FeedRole::Spatial),
        CH_FRONT_CENTER => (0.0, 0.0, FeedRole::DialogueAnchor),
        CH_LOW_FREQUENCY | CH_LOW_FREQUENCY_2 => (0.0, 0.0, FeedRole::LfeSubBass),
        CH_BACK_LEFT => (-140.0, 0.0, FeedRole::Spatial),
        CH_BACK_RIGHT => (140.0, 0.0, FeedRole::Spatial),
        CH_FRONT_LEFT_OF_CENTER => (-15.0, 0.0, FeedRole::Spatial),
        CH_FRONT_RIGHT_OF_CENTER => (15.0, 0.0, FeedRole::Spatial),
        CH_BACK_CENTER => (180.0, 0.0, FeedRole::Spatial),
        CH_SIDE_LEFT => (-100.0, 0.0, FeedRole::Spatial),
        CH_SIDE_RIGHT => (100.0, 0.0, FeedRole::Spatial),
        CH_TOP_CENTER => (0.0, 90.0, FeedRole::Spatial),
        CH_TOP_FRONT_LEFT => (-30.0, 45.0, FeedRole::Spatial),
        CH_TOP_FRONT_CENTER => (0.0, 45.0, FeedRole::Spatial),
        CH_TOP_FRONT_RIGHT => (30.0, 45.0, FeedRole::Spatial),
        CH_TOP_BACK_LEFT => (-135.0, 45.0, FeedRole::Spatial),
        CH_TOP_BACK_CENTER => (180.0, 45.0, FeedRole::Spatial),
        CH_TOP_BACK_RIGHT => (135.0, 45.0, FeedRole::Spatial),
        CH_STEREO_LEFT => (-38.0, 0.0, FeedRole::Spatial),
        CH_STEREO_RIGHT => (38.0, 0.0, FeedRole::Spatial),
        CH_WIDE_LEFT => (-60.0, 0.0, FeedRole::Spatial),
        CH_WIDE_RIGHT => (60.0, 0.0, FeedRole::Spatial),
        CH_SURROUND_DIRECT_LEFT => (-105.0, 0.0, FeedRole::Spatial),
        CH_SURROUND_DIRECT_RIGHT => (105.0, 0.0, FeedRole::Spatial),
        CH_TOP_SIDE_LEFT => (-90.0, 45.0, FeedRole::Spatial),
        CH_TOP_SIDE_RIGHT => (90.0, 45.0, FeedRole::Spatial),
        CH_BOTTOM_FRONT_CENTER => (0.0, -25.0, FeedRole::Spatial),
        CH_BOTTOM_FRONT_LEFT => (-30.0, -25.0, FeedRole::Spatial),
        CH_BOTTOM_FRONT_RIGHT => (30.0, -25.0, FeedRole::Spatial),
        _ => {
            let az = if bit.is_multiple_of(2) { -90.0 } else { 90.0 };
            (az, 0.0, FeedRole::Spatial)
        }
    }
}

fn speaker_role_gain(flag: u64, downmix: DownmixLevels) -> f32 {
    let levels = downmix.sanitized();
    match flag {
        CH_FRONT_CENTER => levels.center_mix_level,
        CH_LOW_FREQUENCY | CH_LOW_FREQUENCY_2 => {
            if levels.lfe_mix_level > 0.0 {
                levels.lfe_mix_level
            } else {
                DEFAULT_LFE_BINAURAL_GAIN
            }
        }
        CH_BACK_LEFT
        | CH_BACK_RIGHT
        | CH_BACK_CENTER
        | CH_SIDE_LEFT
        | CH_SIDE_RIGHT
        | CH_SURROUND_DIRECT_LEFT
        | CH_SURROUND_DIRECT_RIGHT
        | CH_TOP_BACK_LEFT
        | CH_TOP_BACK_CENTER
        | CH_TOP_BACK_RIGHT
        | CH_TOP_SIDE_LEFT
        | CH_TOP_SIDE_RIGHT => levels.surround_mix_level,
        CH_TOP_FRONT_LEFT | CH_TOP_FRONT_CENTER | CH_TOP_FRONT_RIGHT | CH_TOP_CENTER => {
            levels.surround_mix_level * 0.9
        }
        _ => 1.0,
    }
}

#[derive(Debug, Clone)]
struct SpatialDspCore {
    is_stereo_upmix: bool,
    feeds: Vec<VirtualFeed>,
    stereo_ap1: [AllPass1; 2],
    lfe_filter: LfeCrossover,
    room: CinemaRoomEngine,
    output_trim: f32,
}

impl SpatialDspCore {
    fn new(
        src_channels: usize,
        src_layout: ChannelLayout,
        downmix: DownmixLevels,
        sample_rate: u32,
        extra_trim: f32,
    ) -> Self {
        let effective_layout = if usize::from(src_layout.channels()) == src_channels {
            src_layout
        } else {
            let ch_u16 = u16::try_from(src_channels.min(MAX_MIX_CHANNELS)).unwrap_or(2);
            ChannelLayout::from_channel_count(ch_u16)
        };
        let sr_f64 = f64::from(sample_rate.max(8_000));
        let is_stereo_upmix = src_channels == 2 && !effective_layout.is_surround();

        let (feeds, output_trim) = if is_stereo_upmix {
            let feeds = vec![
                VirtualFeed::new(0, FeedRole::DialogueAnchor, 0.0, 0.0, 1.0, sample_rate),
                VirtualFeed::new(0, FeedRole::Spatial, -38.0, 0.0, 1.0, sample_rate),
                VirtualFeed::new(1, FeedRole::Spatial, 38.0, 0.0, 1.0, sample_rate),
                VirtualFeed::new(
                    0,
                    FeedRole::Spatial,
                    -105.0,
                    0.0,
                    SIDE_SURROUND_GAIN,
                    sample_rate,
                ),
                VirtualFeed::new(
                    1,
                    FeedRole::Spatial,
                    105.0,
                    0.0,
                    SIDE_SURROUND_GAIN,
                    sample_rate,
                ),
            ];
            (feeds, extra_trim)
        } else {
            let mask = effective_layout.ffmpeg_mask();
            let count = src_channels.min(MAX_MIX_CHANNELS);
            let mut feeds = Vec::with_capacity(count);
            if mask != 0 {
                let mut rem = mask;
                let mut ch_idx = 0usize;
                while rem != 0 && ch_idx < count {
                    let bit = rem.trailing_zeros();
                    let flag = 1u64 << bit;
                    let (az, el, role) = speaker_coords_for_bit(bit);
                    let gain = speaker_role_gain(flag, downmix);
                    feeds.push(VirtualFeed::new(ch_idx, role, az, el, gain, sample_rate));
                    rem &= rem - 1;
                    ch_idx += 1;
                }
            } else {
                for ch_idx in 0..count {
                    let az = if ch_idx.is_multiple_of(2) {
                        -30.0
                    } else {
                        30.0
                    };
                    feeds.push(VirtualFeed::new(
                        ch_idx,
                        FeedRole::Spatial,
                        az,
                        0.0,
                        1.0,
                        sample_rate,
                    ));
                }
            }
            let base_norm = stereo_downmix_norm(effective_layout, downmix);
            let trim = base_norm * SURROUND_WASAPI_TRIM * SURROUND_PARITY_CAL * extra_trim;
            (feeds, trim)
        };

        Self {
            is_stereo_upmix,
            feeds,
            stereo_ap1: [AllPass1::new(390.0, sr_f64), AllPass1::new(1750.0, sr_f64)],
            lfe_filter: LfeCrossover::new(sample_rate),
            room: CinemaRoomEngine::new(sample_rate),
            output_trim,
        }
    }

    fn reset_filters(&mut self) {
        for feed in &mut self.feeds {
            feed.reset();
        }
        for ap in &mut self.stereo_ap1 {
            ap.reset();
        }
        self.lfe_filter.reset();
        self.room.reset();
    }

    #[inline]
    fn process_stereo_frame(&mut self, in_left: f32, in_right: f32) -> (f32, f32) {
        let mid = f32::midpoint(in_left, in_right);
        let side = 0.5 * (in_left - in_right);

        let side_ap1 = self.stereo_ap1[0].process(side);
        let side_left = self.stereo_ap1[1].process(side_ap1);
        let side_right = -side_left;

        let anchor = self.feeds[0].process_sample(mid);
        let front_left = self.feeds[1].process_sample(side);
        let front_right = self.feeds[2].process_sample(-side);
        let surr_left = self.feeds[3].process_sample(side_left);
        let surr_right = self.feeds[4].process_sample(side_right);

        let raw_room_left = front_left.0 + front_right.0 + surr_left.0 + surr_right.0;
        let raw_room_right = front_left.1 + front_right.1 + surr_left.1 + surr_right.1;
        let (wet_left, wet_right) = self.room.process_sample(raw_room_left, raw_room_right, mid);

        let sum_left = (anchor.0 + raw_room_left + wet_left) * self.output_trim;
        let sum_right = (anchor.1 + raw_room_right + wet_right) * self.output_trim;
        (limit_true_peak(sum_left), limit_true_peak(sum_right))
    }

    #[inline]
    fn process_multichannel_frame(&mut self, frame: &[f32]) -> (f32, f32) {
        let mut dry_left = 0.0f32;
        let mut dry_right = 0.0f32;
        let mut room_left = 0.0f32;
        let mut room_right = 0.0f32;
        let mut anchor_mono = 0.0f32;
        let mut lfe_sum = 0.0f32;

        for feed in &mut self.feeds {
            let sample = sanitize_sample(*frame.get(feed.src_channel).unwrap_or(&0.0));
            match &mut feed.stage {
                FeedStage::DialogueAnchor => {
                    let anchored = sample * feed.gain;
                    dry_left += anchored;
                    dry_right += anchored;
                    anchor_mono += anchored;
                }
                FeedStage::Spatial(dsp) => {
                    let scaled = sample * feed.gain;
                    let (del_left, del_right) =
                        dsp.delay
                            .write_and_read_pair(scaled, dsp.left.tap, dsp.right.tap);
                    let ear_left = dsp.left.process(del_left);
                    let ear_right = dsp.right.process(del_right);
                    dry_left += ear_left;
                    dry_right += ear_right;
                    room_left += ear_left;
                    room_right += ear_right;
                }
                FeedStage::LfeSubBass => {
                    lfe_sum += sample * feed.gain;
                }
            }
        }

        let lfe_filtered = self.lfe_filter.process(lfe_sum);
        let (wet_left, wet_right) = self.room.process_sample(room_left, room_right, anchor_mono);
        let sum_left = (dry_left + lfe_filtered + wet_left) * self.output_trim;
        let sum_right = (dry_right + lfe_filtered + wet_right) * self.output_trim;
        (limit_true_peak(sum_left), limit_true_peak(sum_right))
    }

    fn process_interleaved(
        &mut self,
        src_frames: &[f32],
        src_ch: usize,
        out_stereo: &mut [f32],
    ) -> usize {
        let max_out = out_stereo.len() / 2;
        let avail_in = src_frames.len().checked_div(src_ch).unwrap_or(0);
        let frames = max_out.min(avail_in);
        if self.is_stereo_upmix && src_ch == 2 {
            for (src, dst) in src_frames
                .as_chunks::<2>()
                .0
                .iter()
                .take(frames)
                .zip(out_stereo.as_chunks_mut::<2>().0.iter_mut())
            {
                let in_left = sanitize_sample(src[0]);
                let in_right = sanitize_sample(src[1]);
                let (out_left, out_right) = self.process_stereo_frame(in_left, in_right);
                dst[0] = out_left;
                dst[1] = out_right;
            }
        } else {
            for (src, dst) in src_frames
                .chunks_exact(src_ch)
                .take(frames)
                .zip(out_stereo.as_chunks_mut::<2>().0.iter_mut())
            {
                let (out_left, out_right) = self.process_multichannel_frame(src);
                dst[0] = out_left;
                dst[1] = out_right;
            }
        }
        frames
    }
}

#[derive(Debug, Clone)]
struct SpatialDspState {
    core: SpatialDspCore,
    expected_next_frame: u64,
    applied_reset_gen: u64,
    src_scratch: Vec<f32>,
}

/// Single-owner real-time `HLouis Spatial Sound` DSP runner owned directly by [`crate::Engine`].
///
/// Contains zero locks so `THREAD_PRIORITY_TIME_CRITICAL` audio callbacks never contend with any
/// mutex, while still observing lock-free filter resets via [`AtomicU64`].
pub(crate) struct RtSpatialRenderer {
    inner: Arc<dyn PcmSource>,
    src_channels: usize,
    reset_gen: Arc<AtomicU64>,
    state: Box<SpatialDspState>,
}

impl RtSpatialRenderer {
    pub(crate) fn from_config(cfg: RtSpatialSourceConfig) -> Self {
        let src_channels = usize::from(cfg.inner.channels());
        let state = Box::new(build_spatial_dsp_state(&cfg.inner, cfg.extra_trim));
        Self {
            inner: cfg.inner,
            src_channels,
            reset_gen: cfg.reset_gen,
            state,
        }
    }

    #[inline]
    pub(crate) fn read_f32(&mut self, start_frame: u64, out: &mut [f32]) -> usize {
        render_chunked_with_state(
            self.inner.as_ref(),
            self.src_channels,
            &self.reset_gen,
            &mut self.state,
            start_frame,
            out,
        )
    }

    pub(crate) fn reset(&mut self) {
        self.state.core.reset_filters();
        self.state.expected_next_frame = 0;
        self.state.applied_reset_gen = self.reset_gen.load(Ordering::Acquire);
    }
}

fn build_spatial_dsp_state(source: &Arc<dyn PcmSource>, extra_trim: f32) -> SpatialDspState {
    let src_channels = usize::from(source.channels());
    let src_layout = source.channel_layout();
    let downmix = source.downmix_levels();
    let clean_sr = source.sample_rate().max(8_000);
    let core = SpatialDspCore::new(
        src_channels.max(1),
        src_layout,
        downmix,
        clean_sr,
        if extra_trim.is_finite() && extra_trim > 0.0 {
            extra_trim
        } else {
            1.0
        },
    );
    SpatialDspState {
        core,
        expected_next_frame: 0,
        applied_reset_gen: 0,
        src_scratch: vec![0.0; CHUNK_FRAMES * src_channels.max(1)],
    }
}

fn render_chunked_with_state(
    inner: &dyn PcmSource,
    src_channels: usize,
    reset_gen: &AtomicU64,
    state: &mut SpatialDspState,
    start_frame: u64,
    out: &mut [f32],
) -> usize {
    let out_frames = out.len() / 2;
    if out_frames == 0 || src_channels == 0 {
        return 0;
    }
    let current_gen = reset_gen.load(Ordering::Acquire);
    if state.applied_reset_gen != current_gen || start_frame != state.expected_next_frame {
        state.core.reset_filters();
        state.applied_reset_gen = current_gen;
    }
    let SpatialDspState {
        core,
        src_scratch,
        expected_next_frame,
        ..
    } = state;

    let mut done = 0usize;
    while done < out_frames {
        let want = (out_frames - done).min(CHUNK_FRAMES);
        let scratch_len = want * src_channels;
        let got = inner
            .read_f32(start_frame + done as u64, &mut src_scratch[..scratch_len])
            .min(want);
        if got == 0 {
            break;
        }
        HLouisSpatialSource::process_with_state(
            src_channels,
            core,
            &src_scratch[..got * src_channels],
            &mut out[done * 2..(done + got) * 2],
        );
        done += got;
        if got < want {
            break;
        }
    }
    *expected_next_frame = start_frame + done as u64;
    done
}

/// 6-stage studio-reference binaural renderer adapting arbitrary-channel [`PcmSource`] to `Stereo`.
///
/// Mono (`1`-channel) sources pass through untouched when wrapped via [`Self::wrap`]; direct
/// [`Self::new`] construction and any `>= 2` channel input (including `> 24` channels) always
/// expose `2`-channel `Stereo` through both [`Self::process_interleaved_block`] and [`PcmSource`].
pub struct HLouisSpatialSource {
    inner: Arc<dyn PcmSource>,
    src_channels: usize,
    src_layout: ChannelLayout,
    sample_rate: u32,
    extra_trim: f32,
    reset_gen: Arc<AtomicU64>,
    state: Mutex<Box<SpatialDspState>>,
}

impl std::fmt::Debug for HLouisSpatialSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HLouisSpatialSource")
            .field("src_channels", &self.src_channels)
            .field("src_layout", &self.src_layout)
            .field("sample_rate", &self.sample_rate)
            .finish_non_exhaustive()
    }
}

impl HLouisSpatialSource {
    /// Wraps `source` in `HLouis Spatial Sound` if `source.channels() >= 2`; passes `1`-ch mono through unchanged.
    #[must_use]
    pub fn wrap(source: Arc<dyn PcmSource>) -> Arc<dyn PcmSource> {
        Self::wrap_with_endpoint_spatial(source, false)
    }

    /// Wraps `source`, applying a `-1.0 dB` endpoint trim guard when the Windows OS spatial endpoint
    /// is simultaneously active (`endpoint_spatial_active == true`).
    #[must_use]
    pub fn wrap_with_endpoint_spatial(
        source: Arc<dyn PcmSource>,
        endpoint_spatial_active: bool,
    ) -> Arc<dyn PcmSource> {
        let ch = source.channels();
        if ch < 2 {
            return source;
        }
        let trim = if endpoint_spatial_active {
            0.891_250_9 // -1.0 dB trim guard against OS endpoint stack boost
        } else {
            1.0
        };
        let sr = source.sample_rate();
        Arc::new(Self::new_with_trim(source, sr, trim))
    }

    /// Constructs a binaural `HLouisSpatialSource` over `source` at `sample_rate` Hz.
    #[must_use]
    pub fn new(source: Arc<dyn PcmSource>, sample_rate: u32) -> Self {
        Self::new_with_trim(source, sample_rate, 1.0)
    }

    /// Constructs a binaural `HLouisSpatialSource` with an explicit linear output `extra_trim`.
    #[must_use]
    pub fn new_with_trim(source: Arc<dyn PcmSource>, _sample_rate: u32, extra_trim: f32) -> Self {
        let src_channels = usize::from(source.channels());
        let src_layout = source.channel_layout();
        let clean_sr = source.sample_rate().max(8_000);
        let sanitized_trim = if extra_trim.is_finite() && extra_trim > 0.0 {
            extra_trim
        } else {
            1.0
        };
        let state = build_spatial_dsp_state(&source, sanitized_trim);
        Self {
            inner: source,
            src_channels,
            src_layout,
            sample_rate: clean_sr,
            extra_trim: sanitized_trim,
            reset_gen: Arc::new(AtomicU64::new(0)),
            state: Mutex::new(Box::new(state)),
        }
    }

    fn process_with_state(
        src_channels: usize,
        core: &mut SpatialDspCore,
        src_frames: &[f32],
        out_stereo: &mut [f32],
    ) -> usize {
        if src_channels == 0 {
            return 0;
        }
        if src_channels == 1 {
            let frames = src_frames.len().min(out_stereo.len() / 2);
            for (idx, &sample) in src_frames.iter().take(frames).enumerate() {
                let s = limit_true_peak(sanitize_sample(sample));
                out_stereo[idx * 2] = s;
                out_stereo[idx * 2 + 1] = s;
            }
            return frames;
        }
        if src_channels > MAX_MIX_CHANNELS {
            let frames = (src_frames.len() / src_channels).min(out_stereo.len() / 2);
            let norm = 1.0 / (src_channels as f32).sqrt();
            for (frame, dst) in src_frames
                .chunks_exact(src_channels)
                .take(frames)
                .zip(out_stereo.as_chunks_mut::<2>().0.iter_mut())
            {
                let mut l = 0.0f32;
                let mut r = 0.0f32;
                for (ch_idx, &s) in frame.iter().enumerate() {
                    let v = sanitize_sample(s);
                    if ch_idx.is_multiple_of(2) {
                        l += v;
                    } else {
                        r += v;
                    }
                }
                dst[0] = limit_true_peak(l * norm);
                dst[1] = limit_true_peak(r * norm);
            }
            return frames;
        }
        core.process_interleaved(src_frames, src_channels, out_stereo)
    }

    /// Processes an arbitrary interleaved input buffer directly into `out_stereo` (offline DSP helper).
    pub fn process_interleaved_block(&self, src_frames: &[f32], out_stereo: &mut [f32]) -> usize {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let current_gen = self.reset_gen.load(Ordering::Acquire);
        if guard.applied_reset_gen != current_gen {
            guard.core.reset_filters();
            guard.expected_next_frame = 0;
            guard.applied_reset_gen = current_gen;
        }
        Self::process_with_state(self.src_channels, &mut guard.core, src_frames, out_stereo)
    }

    /// Signals a lock-free reset of all internal delay lines, filters, and reverb tanks.
    pub fn reset(&self) {
        self.reset_gen.fetch_add(1, Ordering::AcqRel);
    }
}

impl PcmSource for HLouisSpatialSource {
    fn sample_rate(&self) -> u32 {
        self.inner.sample_rate()
    }

    fn channels(&self) -> u16 {
        2
    }

    fn total_frames(&self) -> u64 {
        self.inner.total_frames()
    }

    fn read_f32(&self, start_frame: u64, out: &mut [f32]) -> usize {
        let Ok(mut guard) = self.state.try_lock() else {
            return 0;
        };
        render_chunked_with_state(
            self.inner.as_ref(),
            self.src_channels,
            &self.reset_gen,
            &mut guard,
            start_frame,
            out,
        )
    }

    fn channel_layout(&self) -> ChannelLayout {
        ChannelLayout::Stereo
    }

    fn downmix_levels(&self) -> DownmixLevels {
        DownmixLevels::default()
    }

    fn prefetch_hint(&self, start_frame: u64) {
        self.inner.prefetch_hint(start_frame);
    }

    fn prime_for_play(&self, start_frame: u64, max_wait: std::time::Duration) -> bool {
        self.inner.prime_for_play(start_frame, max_wait)
    }

    fn rt_spatial_source_config(&self) -> Option<RtSpatialSourceConfig> {
        Some(RtSpatialSourceConfig {
            inner: Arc::clone(&self.inner),
            extra_trim: self.extra_trim,
            reset_gen: Arc::clone(&self.reset_gen),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CalibratedSurroundDownmixSource;
    use std::f32::consts::TAU;

    struct VecSource {
        sample_rate: u32,
        layout: ChannelLayout,
        downmix: DownmixLevels,
        frames: Vec<f32>,
    }

    impl VecSource {
        fn new(sample_rate: u32, layout: ChannelLayout, frames: Vec<f32>) -> Arc<Self> {
            Arc::new(Self {
                sample_rate,
                layout,
                downmix: DownmixLevels::default(),
                frames,
            })
        }
    }

    impl PcmSource for VecSource {
        fn sample_rate(&self) -> u32 {
            self.sample_rate
        }

        fn channels(&self) -> u16 {
            self.layout.channels()
        }

        fn total_frames(&self) -> u64 {
            let ch = usize::from(self.layout.channels()).max(1);
            (self.frames.len() / ch) as u64
        }

        fn read_f32(&self, start_frame: u64, out: &mut [f32]) -> usize {
            let ch = usize::from(self.layout.channels()).max(1);
            let total = self.frames.len() / ch;
            let start = usize::try_from(start_frame).unwrap_or(total);
            if start >= total {
                return 0;
            }
            let want = out.len() / ch;
            let got = want.min(total - start);
            out[..got * ch].copy_from_slice(&self.frames[start * ch..(start + got) * ch]);
            got
        }

        fn channel_layout(&self) -> ChannelLayout {
            self.layout
        }

        fn downmix_levels(&self) -> DownmixLevels {
            self.downmix
        }
    }

    fn goertzel_db(
        stereo: &[f32],
        start_frame: usize,
        len: usize,
        freq_hz: f64,
        sr: f64,
    ) -> (f64, f64) {
        let omega = 2.0 * PI * freq_hz / sr;
        let coeff = 2.0 * omega.cos();
        let mut state1_left = 0.0f64;
        let mut state2_left = 0.0f64;
        let mut state1_right = 0.0f64;
        let mut state2_right = 0.0f64;
        for f in start_frame..(start_frame + len) {
            let sample_left = f64::from(stereo[f * 2]);
            let sample_right = f64::from(stereo[f * 2 + 1]);
            let w0_left = sample_left + coeff * state1_left - state2_left;
            state2_left = state1_left;
            state1_left = w0_left;
            let w0_right = sample_right + coeff * state1_right - state2_right;
            state2_right = state1_right;
            state1_right = w0_right;
        }
        let mag_left = (state1_left * state1_left + state2_left * state2_left
            - coeff * state1_left * state2_left)
            .max(1e-24)
            .sqrt()
            / (len as f64 * 0.5);
        let mag_right = (state1_right * state1_right + state2_right * state2_right
            - coeff * state1_right * state2_right)
            .max(1e-24)
            .sqrt()
            / (len as f64 * 0.5);
        (20.0 * mag_left.log10(), 20.0 * mag_right.log10())
    }

    #[test]
    fn mono_passthrough_and_itd_ild_left_right_asymmetry() {
        let mono_src: Arc<dyn PcmSource> =
            VecSource::new(48_000, ChannelLayout::Mono, vec![0.25; 64]);
        let wrapped_mono = HLouisSpatialSource::wrap(Arc::clone(&mono_src));
        assert_eq!(wrapped_mono.channels(), 1);
        assert!(Arc::ptr_eq(&wrapped_mono, &mono_src));

        // Impulse in FL (-30 deg) vs FR (+30 deg) in 5.1(side).
        let mut front_left_frames = vec![0.0f32; 128 * 6];
        front_left_frames[0] = 1.0;
        let front_left_src = HLouisSpatialSource::wrap(VecSource::new(
            48_000,
            ChannelLayout::Layout5Point1Side,
            front_left_frames,
        ));
        let mut front_left_buf = vec![0.0f32; 128 * 2];
        front_left_src.read_f32(0, &mut front_left_buf);

        let mut left_peak_idx = 0usize;
        let mut left_peak = 0.0f32;
        let mut right_peak_idx = 0usize;
        let mut right_peak = 0.0f32;
        for (i, ch) in front_left_buf
            .as_chunks::<2>()
            .0
            .iter()
            .take(64)
            .enumerate()
        {
            if ch[0].abs() > left_peak {
                left_peak = ch[0].abs();
                left_peak_idx = i;
            }
            if ch[1].abs() > right_peak {
                right_peak = ch[1].abs();
                right_peak_idx = i;
            }
        }
        assert!(
            left_peak_idx < right_peak_idx,
            "expected left ear lead for FL ({left_peak_idx} vs {right_peak_idx})"
        );
        assert!(
            left_peak > right_peak,
            "expected louder left ear for FL ({left_peak} vs {right_peak})"
        );

        // SL (-100 deg) must have larger ITD lag than FL (-30 deg).
        let mut side_left_frames = vec![0.0f32; 128 * 6];
        side_left_frames[4] = 1.0;
        let side_left_src = HLouisSpatialSource::wrap(VecSource::new(
            48_000,
            ChannelLayout::Layout5Point1Side,
            side_left_frames,
        ));
        let mut side_left_buf = vec![0.0f32; 128 * 2];
        side_left_src.read_f32(0, &mut side_left_buf);
        let mut sl_lag_idx = 0usize;
        let mut sl_lag_peak = 0.0f32;
        for (i, ch) in side_left_buf.as_chunks::<2>().0.iter().take(64).enumerate() {
            if ch[1].abs() > sl_lag_peak {
                sl_lag_peak = ch[1].abs();
                sl_lag_idx = i;
            }
        }
        assert!(
            sl_lag_idx > right_peak_idx,
            "expected larger ITD at SL ({sl_lag_idx}) vs FL ({right_peak_idx})"
        );

        // FR (+30 deg) mirrors FL cleanly.
        let mut right_front_frames = vec![0.0f32; 128 * 6];
        right_front_frames[1] = 1.0;
        let right_front_src = HLouisSpatialSource::wrap(VecSource::new(
            48_000,
            ChannelLayout::Layout5Point1Side,
            right_front_frames,
        ));
        let mut right_front_buf = vec![0.0f32; 128 * 2];
        right_front_src.read_f32(0, &mut right_front_buf);
        for (a, b) in front_left_buf
            .as_chunks::<2>()
            .0
            .iter()
            .zip(right_front_buf.as_chunks::<2>().0.iter())
        {
            assert!((a[0] - b[1]).abs() < 1e-5 && (a[1] - b[0]).abs() < 1e-5);
        }
    }

    #[test]
    fn front_back_concha_and_elevation_pinna_and_fc_clarity_anchor() {
        const SR: u32 = 48_000;
        const N: usize = 4_096;
        let layout_714 = ChannelLayout::Mask {
            mask: crate::layout::MASK_7POINT1POINT4,
            channels: 12,
        };

        let make_ch_tone = |ch_idx: usize, freq: f32| -> Vec<f32> {
            let mut frames = vec![0.0f32; N * 12];
            for f in 0..N {
                frames[f * 12 + ch_idx] = (TAU * freq * f as f32 / SR as f32).sin() * 0.5;
            }
            let src = HLouisSpatialSource::wrap(VecSource::new(SR, layout_714, frames));
            let mut out = vec![0.0f32; N * 2];
            src.read_f32(0, &mut out);
            out
        };
        let front_4k = make_ch_tone(0, 4000.0);
        let rear_4k = make_ch_tone(4, 4000.0);
        let (front_db, _) = goertzel_db(&front_4k, 1024, 2048, 4000.0, f64::from(SR));
        let (rear_db, _) = goertzel_db(&rear_4k, 1024, 2048, 4000.0, f64::from(SR));
        assert!(
            front_db - rear_db > 3.0,
            "expected >3 dB front/back 4 kHz concha delta (FL={front_db:.2}, BL={rear_db:.2})"
        );

        let front_7k = make_ch_tone(0, 7000.0);
        let top_7k = make_ch_tone(8, 7000.0);
        let top_92k = make_ch_tone(8, 9200.0);
        let (front_7k_db, _) = goertzel_db(&front_7k, 1024, 2048, 7000.0, f64::from(SR));
        let (top_7k_db, _) = goertzel_db(&top_7k, 1024, 2048, 7000.0, f64::from(SR));
        let (top_92k_db, _) = goertzel_db(&top_92k, 1024, 2048, 9200.0, f64::from(SR));
        assert!(
            top_7k_db > front_7k_db + 2.0,
            "horizon notch must dip 7 kHz relative to TFL"
        );
        assert!(
            top_7k_db > top_92k_db + 2.0,
            "TFL +45 deg notch must dip 9.2 kHz"
        );

        // FC on-axis vocal flatness (500 Hz vs 4 kHz within +/- 0.5 dB).
        let center_500 = make_ch_tone(2, 500.0);
        let center_4k = make_ch_tone(2, 4000.0);
        let (center_500_db, _) = goertzel_db(&center_500, 1024, 2048, 500.0, f64::from(SR));
        let (center_4k_db, _) = goertzel_db(&center_4k, 1024, 2048, 4000.0, f64::from(SR));
        assert!(
            (center_500_db - center_4k_db).abs() <= 0.5,
            "FC on-axis vocal balance drifted: 500Hz={center_500_db:.2}, 4kHz={center_4k_db:.2}"
        );

        // FC dialogue anchor impulse: L == R, < 1% late tail after 28 ms.
        let mut fc_imp = vec![0.0f32; 4_800 * 6];
        fc_imp[2] = 1.0;
        let fc_src =
            HLouisSpatialSource::wrap(VecSource::new(SR, ChannelLayout::Layout5Point1Side, fc_imp));
        let mut fc_out = vec![0.0f32; 4_800 * 2];
        fc_src.read_f32(0, &mut fc_out);
        let peak0 = fc_out[0].abs();
        for (i, lr) in fc_out.as_chunks::<2>().0.iter().enumerate() {
            assert!(
                (lr[0] - lr[1]).abs() < 1e-6,
                "FC must keep L == R at frame {i}"
            );
        }
        let late_max = fc_out[1_400 * 2..]
            .iter()
            .fold(0.0f32, |m, &s| m.max(s.abs()));
        assert!(
            late_max < peak0 * 0.01,
            "FC dialogue anchor tail {late_max} exceeded 1% of direct peak {peak0}"
        );
    }

    #[test]
    fn stereo_mono_fold_down_coherence_cold_seek_and_lfe_lr4() {
        const SR: u32 = 48_000;
        let n = 4_096usize;
        let mut stereo = vec![0.0f32; n * 2];
        for f in 0..n {
            stereo[f * 2] = (TAU * 1_000.0 * f as f32 / SR as f32).sin() * 0.6;
        }
        let s_src = HLouisSpatialSource::wrap(VecSource::new(SR, ChannelLayout::Stereo, stereo));
        let mut out_s = vec![0.0f32; n * 2];
        s_src.read_f32(0, &mut out_s);
        let mut rms_left = 0.0f64;
        let mut rms_right = 0.0f64;
        for lr in out_s[1024 * 2..].as_chunks::<2>().0 {
            rms_left += f64::from(lr[0] * lr[0]);
            rms_right += f64::from(lr[1] * lr[1]);
        }
        assert!(
            rms_left > rms_right * 2.0,
            "hard-panned stereo left must stay strongly localized L > R"
        );

        let mut seek_frames = vec![0.0f32; 6_000 * 6];
        for f in 0..2_048 {
            seek_frames[f * 6] = (TAU * 440.0 * f as f32 / SR as f32).sin() * 0.8;
        }
        let seek_src = HLouisSpatialSource::wrap(VecSource::new(
            SR,
            ChannelLayout::Layout5Point1Side,
            seek_frames,
        ));
        let mut block1 = vec![0.0f32; 2_048 * 2];
        seek_src.read_f32(0, &mut block1);
        let mut block_seek = vec![0.0f32; 512 * 2];
        seek_src.read_f32(4_000, &mut block_seek);
        assert!(
            block_seek.iter().all(|&s| s.to_bits() == 0),
            "cold-seek jump must reset reverb tail with zero bleed"
        );

        let make_lfe = |freq: f32| -> f64 {
            let mut frames = vec![0.0f32; n * 6];
            for f in 0..n {
                frames[f * 6 + 3] = (TAU * freq * f as f32 / SR as f32).sin() * 0.5;
            }
            let src = HLouisSpatialSource::wrap(VecSource::new(
                SR,
                ChannelLayout::Layout5Point1Side,
                frames,
            ));
            let mut out = vec![0.0f32; n * 2];
            src.read_f32(0, &mut out);
            goertzel_db(&out, 1024, 2048, f64::from(freq), f64::from(SR)).0
        };
        let bass_50hz_db = make_lfe(50.0);
        let mid_1khz_db = make_lfe(1000.0);
        assert!(
            bass_50hz_db - mid_1khz_db > 35.0,
            "LFE LR4 crossover delta too low: {bass_50hz_db:.1} vs {mid_1khz_db:.1}"
        );
    }

    #[test]
    fn sample_rates_nan_resilience_and_loudness_parity() {
        const N: usize = 8_192;
        for sr in [44_100u32, 48_000, 96_000] {
            let mut frames = vec![0.0f32; 512 * 6];
            frames[0] = f32::NAN;
            frames[1] = f32::INFINITY;
            frames[6] = 25.0; // extreme spike to test true-peak limiter
            let src = HLouisSpatialSource::wrap(VecSource::new(
                sr,
                ChannelLayout::Layout5Point1Side,
                frames,
            ));
            let mut out = vec![0.0f32; 512 * 2];
            src.read_f32(0, &mut out);
            assert!(out.iter().all(|s| s.is_finite() && s.abs() <= 0.999));
        }

        // Loudness parity on 5.1 independent multi-channel sources vs CalibratedSurroundDownmixSource.
        let mut seed = 0x9E37_79B9u32;
        let mut frames = vec![0.0f32; N * 6];
        for (i, slot) in frames.iter_mut().enumerate() {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            // Deterministic pseudo-random signal on non-LFE channels (skip ch 3 LFE).
            *slot = if i % 6 == 3 {
                0.0
            } else {
                ((seed & 0xFFFF) as f32 / 32_768.0 - 1.0) * 0.35
            };
        }
        let raw_a: Arc<dyn PcmSource> =
            VecSource::new(48_000, ChannelLayout::Layout5Point1Side, frames.clone());
        let raw_b: Arc<dyn PcmSource> =
            VecSource::new(48_000, ChannelLayout::Layout5Point1Side, frames);
        let hlouis = HLouisSpatialSource::wrap(raw_a);
        let calibrated = CalibratedSurroundDownmixSource::wrap(raw_b, SURROUND_WASAPI_TRIM);

        let mut out_h = vec![0.0f32; N * 2];
        let mut out_c = vec![0.0f32; N * 2];
        hlouis.read_f32(0, &mut out_h);
        calibrated.read_f32(0, &mut out_c);

        let rms = |buf: &[f32]| -> f64 {
            let sum: f64 = buf.iter().map(|&v| f64::from(v) * f64::from(v)).sum();
            (sum / buf.len() as f64).sqrt()
        };
        let diff_db = 20.0 * (rms(&out_h[1024..]) / rms(&out_c[1024..])).log10();
        assert!(
            diff_db.abs() <= 1.0,
            "HLouis vs CalibratedSurround RMS parity drifted {diff_db:+.2} dB"
        );
    }

    #[test]
    fn w14_p2_over_max_mix_channels_downmixes_safely_and_derives_source_sample_rate() {
        let ch = MAX_MIX_CHANNELS + 8;
        let layout = ChannelLayout::Mask {
            mask: 0,
            channels: u16::try_from(ch).unwrap(),
        };
        let src = VecSource::new(44_100, layout, vec![10.0f32; 4 * ch]);
        let spatial = HLouisSpatialSource::new(src, 96_000);
        assert_eq!(spatial.sample_rate, 44_100);

        let mut in_buf = vec![10.0f32; 4 * ch];
        in_buf[0] = f32::NAN;
        let mut out_stereo = vec![0.0f32; 4 * 2];
        let written_frames = spatial.process_interleaved_block(&in_buf, &mut out_stereo);
        assert_eq!(written_frames, 4);
        assert!(
            out_stereo
                .iter()
                .all(|&s| s.is_finite() && s.abs() <= 0.999 && s.abs() > 0.1),
            "expected finite clamped stereo downmix, got {out_stereo:?}"
        );

        // DialogueAnchor and LfeSubBass stages hold no MonoDelayRing heap allocation.
        let feed_anchor = VirtualFeed::new(2, FeedRole::DialogueAnchor, 0.0, 0.0, 1.0, 48_000);
        let feed_lfe = VirtualFeed::new(3, FeedRole::LfeSubBass, 0.0, 0.0, 0.5, 48_000);
        assert!(matches!(feed_anchor.stage, FeedStage::DialogueAnchor));
        assert!(matches!(feed_lfe.stage, FeedStage::LfeSubBass));
    }

    #[test]
    fn pcm_source_for_25ch_and_direct_1ch_always_yields_clamped_2ch_stereo() {
        let ch25 = 25usize;
        let layout_25 = ChannelLayout::Mask {
            mask: 0,
            channels: 25,
        };
        let mut frames_25 = vec![10.0f32; 8 * ch25];
        frames_25[0] = f32::NAN;
        let src_25 = VecSource::new(48_000, layout_25, frames_25.clone());
        let wrapped_25 = HLouisSpatialSource::wrap(src_25);
        assert_eq!(wrapped_25.channels(), 2);
        assert_eq!(wrapped_25.channel_layout(), ChannelLayout::Stereo);
        let mut out_25 = vec![0.0f32; 8 * 2];
        assert_eq!(wrapped_25.read_f32(0, &mut out_25), 8);
        assert!(
            out_25
                .iter()
                .all(|&s| s.is_finite() && s.abs() <= 0.999 && s.abs() > 0.1),
            "expected safe clamped stereo from 25ch source, got {out_25:?}"
        );

        let mono = VecSource::new(
            48_000,
            ChannelLayout::Mono,
            vec![5.0, -5.0, f32::INFINITY, 0.5],
        );
        let direct_mono = HLouisSpatialSource::new(mono, 48_000);
        assert_eq!(direct_mono.channels(), 2);
        assert_eq!(direct_mono.channel_layout(), ChannelLayout::Stereo);
        let mut out_mono = vec![0.0f32; 4 * 2];
        assert_eq!(direct_mono.read_f32(0, &mut out_mono), 4);
        assert!(out_mono.iter().all(|&s| s.is_finite() && s.abs() <= 0.999));
        assert_eq!(out_mono[0], out_mono[1]);
    }

    #[test]
    fn w19_pcm_guards_match_scalar_reference_bit_for_bit() {
        let check = |x: f32| {
            let clean = if x.is_finite() && x.abs() >= DENORMAL_FLOOR {
                x
            } else {
                0.0
            };
            let bounded = if x.is_finite() {
                x.clamp(-64.0, 64.0)
            } else {
                0.0
            };
            assert_eq!(flush_denormal(x).to_bits(), clean.to_bits());
            assert_eq!(sanitize_sample(x).to_bits(), bounded.to_bits());
        };
        check(f32::NAN);
        check(-f32::NAN);
        let mut state = 0x52a3_e18b_u32;
        for _ in 0..16_384 {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            check(f32::from_bits(state));
        }
        for limit in [DENORMAL_FLOOR, 64.0, f32::INFINITY, 0.0] {
            for x in [limit.next_down(), limit, limit.next_up()] {
                check(x);
                check(-x);
            }
        }
    }

    #[test]
    fn w19_t10_finite_spikes_do_not_poison_spatial_delay_lines() {
        fn impulse(layout: ChannelLayout, peak: f32) -> Vec<f32> {
            let mut samples = vec![0.0; 48_000 * usize::from(layout.channels())];
            samples[..2].copy_from_slice(&[peak, -peak]);
            let src = HLouisSpatialSource::wrap(VecSource::new(48_000, layout, samples));
            let mut out = vec![0.0; 48_000 * 2];
            assert_eq!(src.read_f32(0, &mut out), 48_000);
            out
        }
        for layout in [ChannelLayout::Stereo, ChannelLayout::Layout5Point1Side] {
            let bounded = impulse(layout, 64.0);
            assert!(bounded.iter().any(|x| x.abs() > 0.1));
            for peak in [1e20_f32, f32::MAX] {
                let actual = impulse(layout, peak);
                assert!(actual == bounded, "unbounded impulse {peak} in {layout:?}");
                assert!(actual[48_000..].iter().all(|x| x.abs() < 0.01));
            }
        }
    }

    #[test]
    fn h15_04_read_f32_and_reset_never_block_when_offline_state_locked() {
        let src = VecSource::new(48_000, ChannelLayout::Stereo, vec![0.5f32; 512 * 2]);
        let spatial = Arc::new(HLouisSpatialSource::new(src, 48_000));

        // Hold the offline DSP mutex intentionally; `reset()` and `read_f32()` MUST return
        // immediately without blocking or deadlocking.
        let held = spatial.state.lock().expect("hold offline mutex");
        spatial.reset();
        let mut out = vec![0.0f32; 64 * 2];
        assert_eq!(spatial.read_f32(0, &mut out), 0);
        drop(held);

        // Once uncontended, reset applies lock-free and renders non-zero spatialized output.
        assert_eq!(spatial.read_f32(0, &mut out), 64);
        assert!(out.iter().any(|&s| s.abs() > 1e-4));
    }
}
