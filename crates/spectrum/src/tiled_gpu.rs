//! GPU-ready tiled spectrogram cache (`256` time columns × `256` frequency bins, `Rg8Unorm`
//! storing normalized dB in `R` and P12 speech-likelihood in `G`), power-of-two zoom-bucket LRU,
//! off-thread worker pool with epoch cancellation, shared WGSL fragment shader, and bit-matching
//! CPU fallback (`<= 1/255` max channel delta).

use crate::{
    ColorLut, RealtimeSpectrumRenderer, SPECTRUM_MAX_DBFS, SPECTRUM_MIN_DBFS, SPECTRUM_MIN_HZ,
    SpectrumFreqScale, SpectrumQuality, compute_speech_likelihood, map_freq_scale_norm,
    speech_band_adjustment,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use theme::Rgba8;

/// Fixed horizontal width of each GPU spectrogram tile in FFT columns.
pub const GPU_TILE_COLS: usize = 256;
/// Fixed vertical height of each GPU spectrogram tile in frequency bins (`512`-pt FFT).
pub const GPU_TILE_BINS: usize = 256;
/// Base sample hop for zoom bucket `0` (`64` samples ~= `1.33 ms` @ 48 kHz).
pub const GPU_BASE_HOP_SAMPLES: usize = 64;

/// Key uniquely identifying one cached GPU spectrum tile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GpuTileKey {
    /// Power-of-two zoom bucket (`hop = GPU_BASE_HOP_SAMPLES << zoom_bucket`, clamped `0..=12`).
    pub zoom_bucket: u8,
    /// Horizontal tile index (`column / GPU_TILE_COLS`).
    pub tile_idx: u32,
}

/// One computed `256 × 256` `Rg8Unorm` tile ready for GPU upload or CPU fallback evaluation.
///
/// Texel layout is row-major `(bin * cols + col) * 2`:
/// - `R` (`[0..=255]`): normalized dB in `[SPECTRUM_MIN_DBFS, SPECTRUM_MAX_DBFS]`.
/// - `G` (`[0..=255]`): per-column P12 speech likelihood in `[0.0, 1.0]`.
#[derive(Debug, Clone)]
pub struct GpuSpectrumTile {
    pub key: GpuTileKey,
    pub revision: u64,
    pub cols: usize,
    pub bins: usize,
    pub rg8: Vec<u8>,
}

/// Uniform block uploaded to [`SPECTRUM_WGSL`] and evaluated identically by
/// [`eval_spectrum_pixel_cpu`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpectrumShaderUniforms {
    /// Starting normalized `u` inside this tile (`[0.0, 1.0]`).
    pub u_start: f32,
    /// Horizontal `u` span covered by this tile quad (`(0.0, 1.0]`).
    pub u_span: f32,
    /// Vertical zoom boost in dB (`20 * log10(v_zoom)`).
    pub boost_db: f32,
    /// Calibrated ambient noise floor in dBFS.
    pub floor_db: f32,
    /// Reciprocal dynamic range (`1.0 / (ceil_db - floor_db).max(1.0)`).
    pub inv_span_db: f32,
    /// Gamma exponent (default `0.92` for vivid mid-band speech visibility with zero silence lift).
    pub gamma: f32,
    /// `0` = Linear, `1` = Log, `2` = Mel.
    pub freq_scale: u32,
    /// Audio sample rate in Hz.
    pub sample_rate: f32,
    /// Normalized lower speech-band edge (`300 Hz / Nyquist`).
    pub sp_lo_norm: f32,
    /// Normalized upper speech-band edge (`3400 Hz / Nyquist`).
    pub sp_hi_norm: f32,
    /// Lower frequency bound for Log axis (`SPECTRUM_MIN_HZ`).
    pub min_hz: f32,
    /// Optional upper frequency cutoff ratio (`cutoff_hz / Nyquist`, `0.0` = full Nyquist).
    pub pad: f32,
}

impl SpectrumShaderUniforms {
    /// Builds uniforms from viewport display settings (zero FFT recomputation on any change).
    #[must_use]
    pub fn from_params(
        u_start: f32,
        u_span: f32,
        v_zoom: f32,
        floor_db: f32,
        ceil_db: f32,
        freq_scale: SpectrumFreqScale,
        sample_rate: u32,
    ) -> Self {
        let sr = sample_rate.max(1) as f32;
        let nyquist = (sr * 0.5).max(SPECTRUM_MIN_HZ * 2.0);
        let clean_vzoom = if v_zoom.is_finite() {
            v_zoom.clamp(0.05, 100.0)
        } else {
            1.0
        };
        let clean_u_start = if u_start.is_finite() { u_start } else { 0.0 };
        let clean_u_span = if u_span.is_finite() { u_span } else { 1.0 };
        let clean_floor = if floor_db.is_finite() {
            floor_db
        } else {
            SPECTRUM_MIN_DBFS
        };
        let clean_ceil = if ceil_db.is_finite() {
            ceil_db
        } else {
            SPECTRUM_MAX_DBFS
        };
        Self {
            u_start: clean_u_start,
            u_span: clean_u_span,
            boost_db: 20.0 * clean_vzoom.log10(),
            floor_db: clean_floor,
            inv_span_db: 1.0 / (clean_ceil - clean_floor).max(1.0),
            gamma: 0.92,
            freq_scale: u32::from(freq_scale.as_u8()),
            sample_rate: sr,
            sp_lo_norm: (300.0 / nyquist).clamp(0.0, 1.0),
            sp_hi_norm: (3_400.0 / nyquist).clamp(0.0, 1.0),
            min_hz: SPECTRUM_MIN_HZ.min(nyquist * 0.5),
            pad: 0.0,
        }
    }

    /// Applies an optional upper frequency cutoff in Hz (`0.0` = full Nyquist).
    #[must_use]
    pub fn with_cutoff_hz(mut self, cutoff_hz: f32) -> Self {
        let full_nyquist = (self.sample_rate * 0.5).max(SPECTRUM_MIN_HZ * 2.0);
        self.pad = if cutoff_hz.is_finite() && cutoff_hz > 0.0 {
            let eff = cutoff_hz.clamp(SPECTRUM_MIN_HZ * 2.0, full_nyquist);
            (eff / full_nyquist).clamp(0.0, 1.0)
        } else {
            0.0
        };
        self
    }

    /// Serializes the 48-byte uniform buffer in little-endian WGSL std140 layout.
    #[must_use]
    pub fn to_le_bytes(&self) -> [u8; 48] {
        let mut out = [0u8; 48];
        let words: [u32; 12] = [
            self.u_start.to_bits(),
            self.u_span.to_bits(),
            self.boost_db.to_bits(),
            self.floor_db.to_bits(),
            self.inv_span_db.to_bits(),
            self.gamma.to_bits(),
            self.freq_scale,
            self.sample_rate.to_bits(),
            self.sp_lo_norm.to_bits(),
            self.sp_hi_norm.to_bits(),
            self.min_hz.to_bits(),
            self.pad.to_bits(),
        ];
        for (i, w) in words.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        out
    }
}

/// WGSL vertex + fragment shader performing frequency-axis mapping (`Linear`/`Log`/`Mel`),
/// P12 speech-likelihood weighting, gain/contrast/gamma, and 1D palette LUT colouring on the GPU.
pub const SPECTRUM_WGSL: &str = r"
struct SpectrumUniforms {
    u_start: f32,
    u_span: f32,
    boost_db: f32,
    floor_db: f32,
    inv_span_db: f32,
    gamma: f32,
    freq_scale: u32,
    sample_rate: f32,
    sp_lo_norm: f32,
    sp_hi_norm: f32,
    min_hz: f32,
    cutoff_ratio: f32,
};

@group(0) @binding(0) var<uniform> u: SpectrumUniforms;
@group(0) @binding(1) var tile_tex: texture_2d<f32>;
@group(0) @binding(2) var lut_tex: texture_2d<f32>;
@group(0) @binding(3) var tex_sampler: sampler;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vid: u32) -> VsOut {
    var positions = array<vec2<f32>, 6>(
        vec2<f32>(-1.0,  1.0),
        vec2<f32>( 1.0,  1.0),
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(-1.0, -1.0),
        vec2<f32>( 1.0,  1.0),
        vec2<f32>( 1.0, -1.0),
    );
    var uvs = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0),
    );
    var out: VsOut;
    out.pos = vec4<f32>(positions[vid], 0.0, 1.0);
    out.uv = uvs[vid];
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let frac = clamp(1.0 - in.uv.y, 0.0, 1.0);
    let full_nyquist = max(u.sample_rate * 0.5, u.min_hz * 2.0);
    let cutoff_scale = select(1.0, clamp(u.cutoff_ratio, 0.01, 1.0), u.cutoff_ratio > 0.0);
    let eff_nyquist = max(full_nyquist * cutoff_scale, u.min_hz * 2.0);
    var eff_norm: f32 = frac;
    if (u.freq_scale == 1u) {
        let ratio = eff_nyquist / max(u.min_hz, 1.0);
        let hz = u.min_hz * pow(ratio, frac);
        eff_norm = clamp(hz / eff_nyquist, 0.0, 1.0);
    } else if (u.freq_scale == 2u) {
        let mel_max = 2595.0 * (log(1.0 + eff_nyquist / 700.0) / log(10.0));
        let mel = frac * mel_max;
        let hz = 700.0 * (pow(10.0, mel / 2595.0) - 1.0);
        eff_norm = clamp(hz / eff_nyquist, 0.0, 1.0);
    }
    let v_bin = clamp(eff_norm * (eff_nyquist / full_nyquist), 0.0, 1.0);
    let tex_u = clamp(u.u_start + in.uv.x * u.u_span, 0.0, 1.0);
    let rg = textureSample(tile_tex, tex_sampler, vec2<f32>(tex_u, v_bin));
    let db = mix(-90.0, -4.0, rg.r);
    let speech_l = rg.g;
    let col_speech_db = -9.0 + speech_l * 13.0;
    let lo_w = smoothstep(u.sp_lo_norm - 0.004, u.sp_lo_norm + 0.004, v_bin);
    let hi_w = 1.0 - smoothstep(u.sp_hi_norm - 0.015, u.sp_hi_norm + 0.015, v_bin);
    let speech_w = lo_w * hi_w;
    let band_adj = mix(min(col_speech_db, -3.0), col_speech_db, speech_w);
    let lin = clamp((db + u.boost_db + band_adj - u.floor_db) * u.inv_span_db, 0.0, 1.0);
    let g = clamp(pow(lin, u.gamma), 0.0, 1.0);
    return textureSample(lut_tex, tex_sampler, vec2<f32>(g, 0.5));
}
";

/// Bilinearly samples an `Rg8Unorm` tile using the exact same `[0.0, 1.0]` UV convention as GPU
/// `textureSample` with `FilterMode::Linear` + `AddressMode::ClampToEdge`.
#[inline]
fn sample_rg8_bilinear(tile: &GpuSpectrumTile, u: f32, v: f32) -> (f32, f32) {
    let w = tile.cols.max(1);
    let h = tile.bins.max(1);
    if tile.rg8.len() < w.saturating_mul(h).saturating_mul(2) {
        return (0.0, 0.0);
    }
    let fx = (u.clamp(0.0, 1.0) * (w as f32) - 0.5).clamp(0.0, (w - 1) as f32);
    let fy = (v.clamp(0.0, 1.0) * (h as f32) - 0.5).clamp(0.0, (h - 1) as f32);
    let x0 = fx.floor() as usize;
    let y0 = fy.floor() as usize;
    let x1 = (x0 + 1).min(w - 1);
    let y1 = (y0 + 1).min(h - 1);
    let tx = fx - x0 as f32;
    let ty = fy - y0 as f32;

    let read = |x: usize, y: usize| -> (f32, f32) {
        let idx = (y * w + x) * 2;
        (
            f32::from(tile.rg8[idx]) * (1.0 / 255.0),
            f32::from(tile.rg8[idx + 1]) * (1.0 / 255.0),
        )
    };
    let (r00, g00) = read(x0, y0);
    let (r10, g10) = read(x1, y0);
    let (r01, g01) = read(x0, y1);
    let (r11, g11) = read(x1, y1);

    let r0 = r00 + (r10 - r00) * tx;
    let r1 = r01 + (r11 - r01) * tx;
    let g0 = g00 + (g10 - g00) * tx;
    let g1 = g01 + (g11 - g01) * tx;
    (r0 + (r1 - r0) * ty, g0 + (g1 - g0) * ty)
}

/// CPU fallback evaluating the exact same math as [`SPECTRUM_WGSL`] for one pixel (`uv_x`, `uv_y`
/// in `[0.0, 1.0]`, where `uv_y = 0.0` is top/Nyquist and `1.0` is bottom/0 Hz).
#[inline]
#[must_use]
pub fn eval_spectrum_pixel_cpu(
    tile: &GpuSpectrumTile,
    lut: &ColorLut,
    uv_x: f32,
    uv_y: f32,
    u: &SpectrumShaderUniforms,
) -> Rgba8 {
    let clean_uv_x = if uv_x.is_finite() { uv_x } else { 0.0 };
    let clean_uv_y = if uv_y.is_finite() { uv_y } else { 1.0 };
    let frac = (1.0 - clean_uv_y).clamp(0.0, 1.0);
    let full_nyquist = (u.sample_rate * 0.5).max(u.min_hz * 2.0);
    let cutoff_scale = if u.pad > 0.0 {
        u.pad.clamp(0.01, 1.0)
    } else {
        1.0
    };
    let eff_nyquist = (full_nyquist * cutoff_scale).max(u.min_hz * 2.0);
    let f_min = u.min_hz.max(1.0);
    let ratio = eff_nyquist / f_min;
    let mel_max = 2595.0_f32 * (1.0 + eff_nyquist / 700.0).log10();
    let eff_norm = map_freq_scale_norm(
        frac,
        eff_nyquist,
        f_min,
        ratio,
        mel_max,
        SpectrumFreqScale::from_u8(u.freq_scale as u8),
    );
    let v_bin = (eff_norm * (eff_nyquist / full_nyquist)).clamp(0.0, 1.0);

    let tex_u = (u.u_start + clean_uv_x * u.u_span).clamp(0.0, 1.0);
    let (db_norm, speech_l) = sample_rg8_bilinear(tile, tex_u, v_bin);
    let db = SPECTRUM_MIN_DBFS + (SPECTRUM_MAX_DBFS - SPECTRUM_MIN_DBFS) * db_norm;
    let col_speech_db = -9.0 + speech_l * 13.0;
    let band_adj = speech_band_adjustment(col_speech_db, v_bin, u.sp_lo_norm, u.sp_hi_norm);
    let lin = ((db + u.boost_db + band_adj - u.floor_db) * u.inv_span_db).clamp(0.0, 1.0);
    if lin <= 0.0 {
        return lut.normal[0];
    }
    let g = if lin >= 1.0 {
        1.0
    } else {
        (lin.ln() * u.gamma).exp().clamp(0.0, 1.0)
    };
    // Match GPU 256x1 textureSample half-texel linear interpolation (`g * 256.0 - 0.5`).
    let pos = (g * 256.0 - 0.5).clamp(0.0, 255.0);
    let i0 = (pos.floor() as usize).min(255);
    let i1 = (i0 + 1).min(255);
    let t = pos - i0 as f32;
    let c0 = lut.normal[i0];
    let c1 = lut.normal[i1];
    Rgba8::rgb(
        (f32::from(c0.r) + (f32::from(c1.r) - f32::from(c0.r)) * t).round() as u8,
        (f32::from(c0.g) + (f32::from(c1.g) - f32::from(c0.g)) * t).round() as u8,
        (f32::from(c0.b) + (f32::from(c1.b) - f32::from(c0.b)) * t).round() as u8,
    )
}

/// Computes the power-of-two zoom bucket (`0..=12`) for `(ms_per_px, sample_rate)`.
#[must_use]
pub fn zoom_bucket_for(ms_per_px: f64, sample_rate: u32) -> u8 {
    let spp = (ms_per_px.max(0.01) * f64::from(sample_rate.max(1))) / 1_000.0;
    let ratio = (spp / GPU_BASE_HOP_SAMPLES as f64).max(1.0);
    let bucket = ratio.log2().floor() as i32;
    u8::try_from(bucket.clamp(0, 12)).unwrap_or(0)
}

/// Sample hop per column for `zoom_bucket`.
#[inline]
#[must_use]
pub const fn hop_samples_for_bucket(zoom_bucket: u8) -> usize {
    let b = if zoom_bucket > 12 { 12 } else { zoom_bucket };
    GPU_BASE_HOP_SAMPLES << (b as usize)
}

/// Computes one `256 × 256` `Rg8Unorm` tile (`R = norm_db`, `G = speech_likelihood`) using a
/// reusable [`RealtimeSpectrumRenderer`].
#[must_use]
pub fn compute_gpu_tile_with<F>(
    renderer: &mut RealtimeSpectrumRenderer,
    key: GpuTileKey,
    revision: u64,
    sample_rate: u32,
    mut read_samples: F,
) -> GpuSpectrumTile
where
    F: FnMut(usize, usize, &mut Vec<i16>),
{
    compute_gpu_tile_inner(
        renderer,
        key,
        revision,
        sample_rate,
        &mut read_samples,
        None,
    )
    .unwrap_or_else(|| GpuSpectrumTile {
        key,
        revision,
        cols: GPU_TILE_COLS,
        bins: renderer.bins,
        rg8: Vec::new(),
    })
}

fn compute_gpu_tile_inner<F>(
    renderer: &mut RealtimeSpectrumRenderer,
    key: GpuTileKey,
    revision: u64,
    sample_rate: u32,
    read_samples: &mut F,
    cancel: Option<(&AtomicU64, u64)>,
) -> Option<GpuSpectrumTile>
where
    F: FnMut(usize, usize, &mut Vec<i16>),
{
    let cols = GPU_TILE_COLS;
    let bins = renderer.bins;
    let n = renderer.fft_size;
    let hop = hop_samples_for_bucket(key.zoom_bucket);
    let base_col = (key.tile_idx as usize).saturating_mul(cols);
    let mut rg8 = vec![0u8; cols * bins * 2];

    let hz_per_bin = (sample_rate.max(1) as f32) / (n as f32).max(1.0);
    let sp_lo = ((300.0 / hz_per_bin).floor() as usize).clamp(1, bins.saturating_sub(1));
    let sp_hi = ((3_400.0 / hz_per_bin).ceil() as usize).clamp(sp_lo + 1, bins);
    let hi_lo = ((4_500.0 / hz_per_bin).floor() as usize).clamp(sp_hi, bins);
    let inv_db_range = 1.0 / (SPECTRUM_MAX_DBFS - SPECTRUM_MIN_DBFS).max(1.0);

    // Seed prev_bin_db from base_col - 1 so tile boundaries have zero flux seam.
    if base_col > 0 {
        let prev_center = (base_col - 1).saturating_mul(hop);
        renderer.compute_column_db(prev_center, read_samples);
        renderer.prev_bin_db.copy_from_slice(&renderer.bin_db);
    } else {
        renderer.prev_bin_db.fill(SPECTRUM_MIN_DBFS);
    }

    let pairs = cols / 2;

    for p in 0..pairs {
        if let Some((epoch_atomic, job_epoch)) = cancel
            && p.trailing_zeros() >= 3
            && epoch_atomic.load(Ordering::Relaxed) != job_epoch
        {
            return None;
        }
        let x0 = p * 2;
        let x1 = x0 + 1;
        let c0 = (base_col + x0).saturating_mul(hop);
        let c1 = (base_col + x1).saturating_mul(hop);
        renderer.compute_two_columns_db(c0, c1, read_samples);

        // Score & store column x0.
        let speech_l0 = compute_speech_likelihood(
            &renderer.bin_db[..bins],
            &renderer.prev_bin_db[..bins],
            &mut renderer.speech_sort_scratch,
            sp_lo,
            sp_hi,
            hi_lo,
            base_col + x0 > 0,
        );
        let speech_u8_0 = (speech_l0 * 255.0).round().clamp(0.0, 255.0) as u8;
        renderer.prev_bin_db[..bins].copy_from_slice(&renderer.bin_db[..bins]);

        // Score & store column x1.
        let speech_l1 = compute_speech_likelihood(
            &renderer.bin_db_second[..bins],
            &renderer.prev_bin_db[..bins],
            &mut renderer.speech_sort_scratch,
            sp_lo,
            sp_hi,
            hi_lo,
            true,
        );
        let speech_u8_1 = (speech_l1 * 255.0).round().clamp(0.0, 255.0) as u8;
        renderer.prev_bin_db[..bins].copy_from_slice(&renderer.bin_db_second[..bins]);

        let db_scale_255 = inv_db_range * 255.0;
        for b in 0..bins {
            let v0 = ((renderer.bin_db[b] - SPECTRUM_MIN_DBFS) * db_scale_255)
                .round()
                .clamp(0.0, 255.0) as u8;
            let v1 = ((renderer.bin_db_second[b] - SPECTRUM_MIN_DBFS) * db_scale_255)
                .round()
                .clamp(0.0, 255.0) as u8;
            let idx = (b * cols + x0) * 2;
            rg8[idx] = v0;
            rg8[idx + 1] = speech_u8_0;
            rg8[idx + 2] = v1;
            rg8[idx + 3] = speech_u8_1;
        }
    }

    Some(GpuSpectrumTile {
        key,
        revision,
        cols,
        bins,
        rg8,
    })
}

const LRU_NONE: usize = usize::MAX;

struct LruNode {
    key: GpuTileKey,
    tile: Arc<GpuSpectrumTile>,
    prev: usize,
    next: usize,
}

/// Fast non-cryptographic hasher for small `GpuTileKey` (`u8 + u32`) map lookups in the hot LRU.
#[derive(Default)]
struct TileKeyHasher(u64);

impl std::hash::Hasher for TileKeyHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 ^ u64::from(b)).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.0 = (self.0 ^ u64::from(i)).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.0 = (self.0.rotate_left(5) ^ u64::from(i)).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    #[inline]
    fn finish(&self) -> u64 {
        let mut h = self.0;
        h ^= h >> 30;
        h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        h ^ (h >> 27)
    }
}

type FastTileMap = HashMap<GpuTileKey, usize, std::hash::BuildHasherDefault<TileKeyHasher>>;

static NEXT_TILE_REVISION: AtomicU64 = AtomicU64::new(1);

/// One fallback tile slice covering normalized time fraction `[dst_u0, dst_u1]` inside the
/// requested coarse tile, reading normalized texture range `[src_u0, src_u0 + src_u_span]`.
#[derive(Debug, Clone)]
pub struct FallbackTileSlice {
    pub tile: Arc<GpuSpectrumTile>,
    pub dst_u0: f32,
    pub dst_u1: f32,
    pub src_u0: f32,
    pub src_u_span: f32,
}

/// Bounded O(1) LRU cache of computed GPU spectrogram tiles (`max_tiles` default 64 ~= 8 MiB).
pub struct TiledSpectrumLru {
    max_tiles: usize,
    index: FastTileMap,
    nodes: Vec<Option<LruNode>>,
    free_slots: Vec<usize>,
    head: usize,
    tail: usize,
    pub fft_tiles_computed: u64,
    pub cache_hits: u64,
}

impl Default for TiledSpectrumLru {
    fn default() -> Self {
        Self::new(64)
    }
}

impl TiledSpectrumLru {
    /// Creates an LRU tile cache holding at most `max_tiles` tiles.
    #[must_use]
    pub fn new(max_tiles: usize) -> Self {
        let cap = max_tiles.max(4);
        Self {
            max_tiles: cap,
            index: FastTileMap::with_capacity_and_hasher(
                cap.min(128),
                std::hash::BuildHasherDefault::default(),
            ),
            nodes: Vec::with_capacity(cap.min(128)),
            free_slots: Vec::new(),
            head: LRU_NONE,
            tail: LRU_NONE,
            fft_tiles_computed: 0,
            cache_hits: 0,
        }
    }

    /// Clears all cached tiles (call when a new audio stream is opened).
    pub fn clear(&mut self) {
        self.index.clear();
        self.nodes.clear();
        self.free_slots.clear();
        self.head = LRU_NONE;
        self.tail = LRU_NONE;
    }

    /// Number of tiles currently cached.
    #[must_use]
    pub fn len(&self) -> usize {
        self.index.len()
    }

    /// Returns `true` when the cache is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    fn unlink(&mut self, slot: usize) {
        let (prev, next) = match self.nodes[slot].as_ref() {
            Some(n) => (n.prev, n.next),
            None => return,
        };
        if prev == LRU_NONE {
            self.head = next;
        } else if let Some(p) = self.nodes[prev].as_mut() {
            p.next = next;
        }
        if next == LRU_NONE {
            self.tail = prev;
        } else if let Some(nx) = self.nodes[next].as_mut() {
            nx.prev = prev;
        }
    }

    fn push_front(&mut self, slot: usize) {
        let old_head = self.head;
        if let Some(n) = self.nodes[slot].as_mut() {
            n.prev = LRU_NONE;
            n.next = old_head;
        }
        if old_head != LRU_NONE
            && let Some(h) = self.nodes[old_head].as_mut()
        {
            h.prev = slot;
        }
        self.head = slot;
        if self.tail == LRU_NONE {
            self.tail = slot;
        }
    }

    /// Looks up `key`, bumping its O(1) LRU recency on hit.
    pub fn get(&mut self, key: GpuTileKey) -> Option<Arc<GpuSpectrumTile>> {
        let slot = *self.index.get(&key)?;
        if slot != self.head {
            self.unlink(slot);
            self.push_front(slot);
        }
        self.cache_hits = self.cache_hits.wrapping_add(1);
        self.nodes[slot].as_ref().map(|n| Arc::clone(&n.tile))
    }

    /// Looks up `key`, returning exact, coarser-bucket, or split left/right finer-bucket slices
    /// (`[dst_u0, dst_u1]` within `key` mapped onto `[src_u0, src_u0 + src_u_span]` of each slice)
    /// so zoomed-out views never stretch a single finer tile 2x wide or smear its right edge.
    pub fn get_fallback_slices(&mut self, key: GpuTileKey) -> [Option<FallbackTileSlice>; 2] {
        if let Some(exact) = self.get(key) {
            return [
                Some(FallbackTileSlice {
                    tile: exact,
                    dst_u0: 0.0,
                    dst_u1: 1.0,
                    src_u0: 0.0,
                    src_u_span: 1.0,
                }),
                None,
            ];
        }
        // Prefer nearest coarser bucket (one coarse tile covers `1 << shift` fine tiles).
        for b in (key.zoom_bucket.saturating_add(1))..=12 {
            let shift = u32::from(b - key.zoom_bucket);
            if shift >= 16 {
                break;
            }
            let coarse_key = GpuTileKey {
                zoom_bucket: b,
                tile_idx: key.tile_idx >> shift,
            };
            if let Some(tile) = self.get(coarse_key) {
                let divs = 1u32 << shift;
                let part = key.tile_idx & (divs - 1);
                let sub_span = 1.0 / (divs as f32);
                let sub_u0 = (part as f32) * sub_span;
                return [
                    Some(FallbackTileSlice {
                        tile,
                        dst_u0: 0.0,
                        dst_u1: 1.0,
                        src_u0: sub_u0,
                        src_u_span: sub_span,
                    }),
                    None,
                ];
            }
        }
        // Fall back to left & right finer-bucket halves mapped cleanly to `[0.0..0.5]` and `[0.5..1.0]`.
        if key.zoom_bucket > 0 {
            let fine_bucket = key.zoom_bucket - 1;
            let left_idx = key.tile_idx.saturating_mul(2);
            let left = self
                .get(GpuTileKey {
                    zoom_bucket: fine_bucket,
                    tile_idx: left_idx,
                })
                .map(|tile| FallbackTileSlice {
                    tile,
                    dst_u0: 0.0,
                    dst_u1: 0.5,
                    src_u0: 0.0,
                    src_u_span: 1.0,
                });
            let right = left_idx
                .checked_add(1)
                .and_then(|tile_idx| {
                    self.get(GpuTileKey {
                        zoom_bucket: fine_bucket,
                        tile_idx,
                    })
                })
                .map(|tile| FallbackTileSlice {
                    tile,
                    dst_u0: 0.5,
                    dst_u1: 1.0,
                    src_u0: 0.0,
                    src_u_span: 1.0,
                });
            if left.is_some() || right.is_some() {
                return [left, right];
            }
        }
        [None, None]
    }

    /// Looks up `key`, or falls back to a coarser cached bucket covering `key`.
    pub fn get_with_fallback(
        &mut self,
        key: GpuTileKey,
    ) -> Option<(Arc<GpuSpectrumTile>, f32, f32)> {
        let [s0, _] = self.get_fallback_slices(key);
        s0.filter(|s| s.dst_u0.abs() <= f32::EPSILON && (s.dst_u1 - 1.0).abs() <= f32::EPSILON)
            .map(|s| (s.tile, s.src_u0, s.src_u_span))
    }

    /// Removes every cached tile matching `pred(key)` without disturbing unrelated tiles.
    pub fn invalidate_where(&mut self, mut pred: impl FnMut(GpuTileKey) -> bool) {
        for slot in 0..self.nodes.len() {
            let key = match self.nodes[slot].as_ref() {
                Some(node) if pred(node.key) => node.key,
                _ => continue,
            };
            self.unlink(slot);
            self.index.remove(&key);
            self.nodes[slot] = None;
            self.free_slots.push(slot);
        }
    }

    /// Inserts a freshly computed tile in O(1), evicting the least-recently-used entry if full.
    pub fn insert(&mut self, mut tile: GpuSpectrumTile) -> Arc<GpuSpectrumTile> {
        tile.revision = NEXT_TILE_REVISION.fetch_add(1, Ordering::Relaxed);
        let key = tile.key;
        let arc = Arc::new(tile);

        if let Some(&slot) = self.index.get(&key) {
            if let Some(node) = self.nodes[slot].as_mut() {
                node.tile = Arc::clone(&arc);
            }
            if slot != self.head {
                self.unlink(slot);
                self.push_front(slot);
            }
            self.fft_tiles_computed = self.fft_tiles_computed.wrapping_add(1);
            return arc;
        }

        let slot = if self.index.len() >= self.max_tiles && self.tail != LRU_NONE {
            let victim_slot = self.tail;
            self.unlink(victim_slot);
            if let Some(node) = self.nodes[victim_slot].as_mut() {
                self.index.remove(&node.key);
                node.key = key;
                node.tile = Arc::clone(&arc);
                node.prev = LRU_NONE;
                node.next = LRU_NONE;
            }
            victim_slot
        } else {
            let slot = if let Some(free) = self.free_slots.pop() {
                free
            } else {
                self.nodes.push(None);
                self.nodes.len() - 1
            };
            self.nodes[slot] = Some(LruNode {
                key,
                tile: Arc::clone(&arc),
                prev: LRU_NONE,
                next: LRU_NONE,
            });
            slot
        };
        self.push_front(slot);
        self.index.insert(key, slot);
        self.fft_tiles_computed = self.fft_tiles_computed.wrapping_add(1);
        arc
    }

    /// Read-only presence check without mutating LRU order or hit telemetry.
    #[must_use]
    pub fn contains(&self, key: GpuTileKey) -> bool {
        self.index.contains_key(&key)
    }
}

/// Thread-safe PCM sample reader callback for off-thread tile computation.
pub type TilePcmReader = Arc<dyn Fn(usize, usize, &mut Vec<i16>) + Send + Sync>;

struct TileJob {
    seq: u64,
    epoch: u64,
    key: GpuTileKey,
    sample_rate: u32,
    reader: TilePcmReader,
}

struct WorkerState {
    next_seq: u64,
    hi_queue: VecDeque<TileJob>,
    bg_queue: VecDeque<TileJob>,
    bg_promoted: HashMap<GpuTileKey, u64>,
    active_job: Option<(u64, GpuTileKey, u64)>,
    invalidated_before: HashMap<GpuTileKey, (u64, u64)>,
    results: VecDeque<(u64, u64, GpuSpectrumTile)>,
    closed: bool,
}

/// Off-thread spectrogram tile worker with high-priority (visible/neighbor) and low-priority
/// (whole-file background precompute) queues plus epoch-based cancellation.
pub struct AsyncSpectrumTileWorker {
    epoch: Arc<AtomicU64>,
    quality: Arc<AtomicU8>,
    shared: Arc<(Mutex<WorkerState>, Condvar)>,
    hi_in_flight: HashSet<GpuTileKey>,
    hi_target_seq: HashMap<GpuTileKey, u64>,
    bg_in_flight: HashSet<GpuTileKey>,
    ready_scratch: VecDeque<(u64, u64, GpuSpectrumTile)>,
    handle: Option<JoinHandle<()>>,
    spawn_failed: bool,
}

impl Default for AsyncSpectrumTileWorker {
    fn default() -> Self {
        Self::new()
    }
}

impl AsyncSpectrumTileWorker {
    /// Creates a lazy background FFT tile worker with default `Better` (`512`-pt) quality
    /// (spawns its thread on first request).
    #[must_use]
    pub fn new() -> Self {
        Self::with_quality(SpectrumQuality::Better)
    }

    /// Creates a lazy background FFT tile worker configured for `quality`
    /// (`256 / 512 / 1024 / 2048`-pt FFT).
    #[must_use]
    pub fn with_quality(quality: SpectrumQuality) -> Self {
        Self {
            epoch: Arc::new(AtomicU64::new(1)),
            quality: Arc::new(AtomicU8::new(quality.as_u8())),
            shared: Arc::new((
                Mutex::new(WorkerState {
                    next_seq: 1,
                    hi_queue: VecDeque::new(),
                    bg_queue: VecDeque::new(),
                    bg_promoted: HashMap::new(),
                    active_job: None,
                    invalidated_before: HashMap::new(),
                    results: VecDeque::new(),
                    closed: false,
                }),
                Condvar::new(),
            )),
            hi_in_flight: HashSet::new(),
            hi_target_seq: HashMap::new(),
            bg_in_flight: HashSet::new(),
            ready_scratch: VecDeque::new(),
            handle: None,
            spawn_failed: false,
        }
    }

    /// Current FFT quality preset for newly computed GPU spectrogram tiles.
    #[must_use]
    pub fn quality(&self) -> SpectrumQuality {
        SpectrumQuality::from_u8(self.quality.load(Ordering::Acquire))
    }

    /// Updates [`SpectrumQuality`] (`256 / 512 / 1024 / 2048`-pt FFT) on this worker. Returns `true`
    /// and cancels queued jobs when quality changed (callers should clear their LRU cache).
    pub fn set_quality(&mut self, quality: SpectrumQuality) -> bool {
        let raw = quality.as_u8();
        if self.quality.swap(raw, Ordering::AcqRel) == raw {
            false
        } else {
            self.cancel_pending();
            true
        }
    }

    fn ensure_started(&mut self) -> bool {
        if self.handle.is_some() {
            return true;
        }
        if self.spawn_failed {
            return false;
        }
        let worker_epoch = Arc::clone(&self.epoch);
        let worker_quality = Arc::clone(&self.quality);
        let shared = Arc::clone(&self.shared);
        if let Ok(h) = thread::Builder::new()
            .name("hlouis-spectrum-tile-worker".to_owned())
            .spawn(move || {
                let mut current_quality =
                    SpectrumQuality::from_u8(worker_quality.load(Ordering::Acquire));
                let mut renderer = RealtimeSpectrumRenderer::new(current_quality.fft_size());
                let (lock, cvar) = &*shared;
                loop {
                    let job = {
                        let mut st = lock
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        loop {
                            if st.closed {
                                return;
                            }
                            if let Some(j) = st.hi_queue.pop_front() {
                                st.active_job = Some((j.epoch, j.key, j.seq));
                                break j;
                            }
                            if let Some(j) = st.bg_queue.pop_front() {
                                if let Some(&promo_seq) = st.bg_promoted.get(&j.key)
                                    && j.seq < promo_seq
                                {
                                    st.bg_promoted.remove(&j.key);
                                    if st.bg_queue.is_empty() {
                                        st.bg_promoted.clear();
                                    }
                                    continue;
                                }
                                if st.bg_queue.is_empty() {
                                    st.bg_promoted.clear();
                                }
                                st.active_job = Some((j.epoch, j.key, j.seq));
                                break j;
                            }
                            st = cvar
                                .wait(st)
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                        }
                    };
                    let desired_quality =
                        SpectrumQuality::from_u8(worker_quality.load(Ordering::Acquire));
                    if desired_quality != current_quality {
                        current_quality = desired_quality;
                        renderer = RealtimeSpectrumRenderer::new(current_quality.fft_size());
                    }
                    let tile_opt = if job.epoch == worker_epoch.load(Ordering::Relaxed) {
                        compute_gpu_tile_inner(
                            &mut renderer,
                            job.key,
                            job.epoch,
                            job.sample_rate,
                            &mut |s0, count, buf| (job.reader)(s0, count, buf),
                            Some((&worker_epoch, job.epoch)),
                        )
                    } else {
                        None
                    };
                    let mut st = lock
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    st.active_job = None;
                    let stale_by_range = match st.invalidated_before.remove(&job.key) {
                        Some((inv_ep, min_seq)) => inv_ep == job.epoch && job.seq < min_seq,
                        None => false,
                    };
                    if !st.closed
                        && !stale_by_range
                        && job.epoch == worker_epoch.load(Ordering::Relaxed)
                        && let Some(tile) = tile_opt
                    {
                        st.results.push_back((job.epoch, job.seq, tile));
                    }
                }
            })
        {
            self.handle = Some(h);
            true
        } else {
            self.spawn_failed = true;
            false
        }
    }

    /// Bumps the cancellation epoch so all queued/in-flight stale tile jobs are dropped.
    pub fn cancel_pending(&mut self) -> u64 {
        self.hi_in_flight.clear();
        self.hi_target_seq.clear();
        self.bg_in_flight.clear();
        let next_ep = self.epoch.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        let (lock, _) = &*self.shared;
        let mut st = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.hi_queue.clear();
        st.bg_queue.clear();
        st.bg_promoted.clear();
        st.active_job = None;
        st.invalidated_before.clear();
        st.results.clear();
        next_ep
    }

    /// Cancels only queued low-priority background precompute jobs without disturbing visible
    /// high-priority viewport requests.
    pub fn cancel_background(&mut self) {
        self.bg_in_flight.clear();
        let (lock, _) = &*self.shared;
        let mut st = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.bg_queue.clear();
        st.bg_promoted.clear();
    }

    /// Cancels and discards queued, ready, or mid-flight jobs whose keys match `pred(key)`.
    pub fn invalidate_where(&mut self, mut pred: impl FnMut(GpuTileKey) -> bool) {
        self.hi_in_flight.retain(|&k| !pred(k));
        self.hi_target_seq.retain(|&k, _| !pred(k));
        self.bg_in_flight.retain(|&k| !pred(k));
        let cur_ep = self.epoch.load(Ordering::Relaxed);
        let (lock, _) = &*self.shared;
        let mut st = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.hi_queue.retain(|j| !pred(j.key));
        st.bg_queue.retain(|j| !pred(j.key));
        st.bg_promoted.retain(|&k, _| !pred(k));
        st.results.retain(|(_, _, t)| !pred(t.key));
        if let Some((active_ep, active_key, _)) = st.active_job
            && active_ep == cur_ep
            && pred(active_key)
        {
            let cut_seq = st.next_seq;
            st.next_seq = st.next_seq.wrapping_add(1);
            st.invalidated_before.insert(active_key, (cur_ep, cut_seq));
        }
    }

    /// Number of tiles currently queued or being computed (including low-priority background work).
    #[must_use]
    pub fn pending_count(&self) -> usize {
        self.hi_in_flight.len() + self.bg_in_flight.len()
    }

    /// Number of high-priority visible/neighbor tiles queued or currently computing (excludes
    /// low-priority radial background precompute jobs).
    #[must_use]
    pub fn hi_pending_count(&self) -> usize {
        self.hi_in_flight.len()
    }

    /// Returns `true` when background tile worker thread creation permanently failed.
    #[must_use]
    pub const fn has_spawn_failed(&self) -> bool {
        self.spawn_failed
    }

    #[doc(hidden)]
    pub fn mark_spawn_failed_for_test(&mut self) {
        self.spawn_failed = true;
    }

    /// Queues a high-priority tile (visible viewport or neighboring line) if not already in flight
    /// at high priority.
    pub fn request_tile(&mut self, key: GpuTileKey, sample_rate: u32, reader: TilePcmReader) {
        if !self.ensure_started() {
            return;
        }
        if !self.hi_in_flight.insert(key) {
            return;
        }
        let was_bg = self.bg_in_flight.remove(&key);
        let ep = self.epoch.load(Ordering::Relaxed);
        let (lock, cvar) = &*self.shared;
        let mut st = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((active_ep, active_key, active_seq)) = st.active_job
            && active_ep == ep
            && active_key == key
            && !st
                .invalidated_before
                .get(&key)
                .is_some_and(|&(inv_ep, min_seq)| inv_ep == ep && active_seq < min_seq)
        {
            self.hi_target_seq.insert(key, active_seq);
            return;
        }
        if let Some(&(_, ready_seq, _)) =
            st.results.iter().find(|(e, _, t)| *e == ep && t.key == key)
        {
            self.hi_target_seq.insert(key, ready_seq);
            return;
        }
        let seq = st.next_seq;
        st.next_seq = st.next_seq.wrapping_add(1);
        self.hi_target_seq.insert(key, seq);
        if was_bg {
            st.bg_promoted.insert(key, seq);
        }
        st.hi_queue.push_back(TileJob {
            seq,
            epoch: ep,
            key,
            sample_rate,
            reader,
        });
        cvar.notify_one();
    }

    /// Queues a low-priority background precompute tile for the whole file if not already in flight.
    pub fn request_background_tile(
        &mut self,
        key: GpuTileKey,
        sample_rate: u32,
        reader: TilePcmReader,
    ) {
        if !self.ensure_started() {
            return;
        }
        if self.hi_in_flight.contains(&key) || !self.bg_in_flight.insert(key) {
            return;
        }
        let ep = self.epoch.load(Ordering::Relaxed);
        let (lock, cvar) = &*self.shared;
        let mut st = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let seq = st.next_seq;
        st.next_seq = st.next_seq.wrapping_add(1);
        st.bg_queue.push_back(TileJob {
            seq,
            epoch: ep,
            key,
            sample_rate,
            reader,
        });
        cvar.notify_one();
    }

    /// Drains any completed tiles matching the current epoch into `lru` (O(ready), non-blocking).
    pub fn poll_ready(&mut self, lru: &mut TiledSpectrumLru) -> usize {
        let cur = self.epoch.load(Ordering::Relaxed);
        self.ready_scratch.clear();
        {
            let (lock, _) = &*self.shared;
            let mut st = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::swap(&mut self.ready_scratch, &mut st.results);
        }
        let mut added = 0usize;
        while let Some((ep, res_seq, tile)) = self.ready_scratch.pop_front() {
            if ep == cur {
                let waiting_newer_hi = self
                    .hi_target_seq
                    .get(&tile.key)
                    .is_some_and(|&target_seq| res_seq < target_seq);
                if !waiting_newer_hi {
                    self.hi_in_flight.remove(&tile.key);
                    self.hi_target_seq.remove(&tile.key);
                }
                self.bg_in_flight.remove(&tile.key);
                lru.insert(tile);
                added += 1;
            }
        }
        added
    }
}

impl Drop for AsyncSpectrumTileWorker {
    fn drop(&mut self) {
        self.epoch.fetch_add(1, Ordering::Relaxed);
        let (lock, cvar) = &*self.shared;
        {
            let mut st = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.closed = true;
            st.hi_queue.clear();
            st.bg_queue.clear();
        }
        cvar.notify_all();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SpectrumColorScheme;
    use std::f32::consts::PI;
    use std::time::{Duration, Instant};
    use theme::ThemeSpec;

    fn sine_pcm(sr: u32, secs: usize) -> Arc<Vec<i16>> {
        let n = sr as usize * secs;
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let t = i as f32 / sr as f32;
            let s = 0.45 * (2.0 * PI * 880.0 * t).sin() + 0.25 * (2.0 * PI * 1_760.0 * t).sin();
            out.push((s * 32_767.0) as i16);
        }
        Arc::new(out)
    }

    #[test]
    fn lru_get_with_fallback_scales_coarser_bucket_tile() {
        let mut lru = TiledSpectrumLru::new(4);
        let coarse_key = GpuTileKey {
            zoom_bucket: 3,
            tile_idx: 0,
        };
        let mut renderer = RealtimeSpectrumRenderer::new(GPU_TILE_BINS * 2);
        let tile = compute_gpu_tile_with(&mut renderer, coarse_key, 1, 48_000, |_, n, b| {
            b.resize(n, 1000);
        });
        lru.insert(tile);
        let fine_key = GpuTileKey {
            zoom_bucket: 2,
            tile_idx: 1,
        };
        let (fb_tile, sub_u0, sub_span) = lru
            .get_with_fallback(fine_key)
            .expect("coarser bucket tile should serve as fallback");
        assert_eq!(fb_tile.key, coarse_key);
        assert!((sub_u0 - 0.5).abs() < 1e-6);
        assert!((sub_span - 0.5).abs() < 1e-6);

        // Verify O(1) LRU eviction keeps capacity bounded.
        for i in 1..10u32 {
            let k = GpuTileKey {
                zoom_bucket: 1,
                tile_idx: i,
            };
            lru.insert(GpuSpectrumTile {
                key: k,
                revision: 0,
                cols: 4,
                bins: 4,
                rg8: vec![0; 32],
            });
        }
        assert_eq!(lru.len(), 4);
    }

    #[test]
    fn tiled_worker_computes_tiles_and_cancels_stale_epoch() {
        let sr = 48_000u32;
        let pcm = sine_pcm(sr, 2);
        let reader: TilePcmReader = Arc::new(move |s0, count, buf| {
            buf.clear();
            let s1 = (s0 + count).min(pcm.len());
            if s0 < s1 {
                buf.extend_from_slice(&pcm[s0..s1]);
            }
        });
        let mut lru = TiledSpectrumLru::new(16);
        let mut worker = AsyncSpectrumTileWorker::new();

        // Queue stale tiles and cancel immediately.
        for t in 0..4u32 {
            worker.request_tile(
                GpuTileKey {
                    zoom_bucket: 1,
                    tile_idx: t,
                },
                sr,
                Arc::clone(&reader),
            );
        }
        worker.cancel_pending();

        // Request background tile, then promote same key to high-priority without inversion.
        let key = GpuTileKey {
            zoom_bucket: 2,
            tile_idx: 0,
        };
        worker.request_background_tile(key, sr, Arc::clone(&reader));
        worker.request_tile(key, sr, Arc::clone(&reader));
        let deadline = Instant::now() + Duration::from_secs(2);
        while lru.get(key).is_none() && Instant::now() < deadline {
            worker.poll_ready(&mut lru);
            thread::sleep(Duration::from_millis(5));
        }
        assert!(lru.get(key).is_some(), "fresh tile must complete");

        let ffts_before = lru.fft_tiles_computed;
        let tile = lru.get(key).expect("cached");
        let dark_lut = ColorLut::build(
            SpectrumColorScheme::Perceptual,
            &theme::palette(ThemeSpec::Dark),
        );
        let light_lut = ColorLut::build(
            SpectrumColorScheme::Perceptual,
            &theme::palette(ThemeSpec::Light),
        );
        let u_dark = SpectrumShaderUniforms::from_params(
            0.0,
            1.0,
            1.0,
            -60.0,
            -12.0,
            SpectrumFreqScale::Linear,
            sr,
        );
        let u_mel = SpectrumShaderUniforms::from_params(
            0.0,
            1.0,
            2.2,
            -55.0,
            -10.0,
            SpectrumFreqScale::Mel,
            sr,
        );
        let px_d = eval_spectrum_pixel_cpu(&tile, &dark_lut, 0.5, 0.8, &u_dark);
        let px_l = eval_spectrum_pixel_cpu(&tile, &light_lut, 0.5, 0.8, &u_mel);
        assert_ne!(px_d, px_l);
        assert_eq!(
            lru.fft_tiles_computed, ffts_before,
            "palette/contrast/scale change must recompute 0 FFTs"
        );
    }

    #[test]
    fn cpu_fallback_matches_wgsl_shader_math_within_1_of_255() {
        let sr = 48_000u32;
        let pcm = sine_pcm(sr, 1);
        let mut renderer = RealtimeSpectrumRenderer::new(GPU_TILE_BINS * 2);
        let tile = compute_gpu_tile_with(
            &mut renderer,
            GpuTileKey {
                zoom_bucket: 1,
                tile_idx: 0,
            },
            1,
            sr,
            |s0, count, buf| {
                buf.clear();
                let s1 = (s0 + count).min(pcm.len());
                if s0 < s1 {
                    buf.extend_from_slice(&pcm[s0..s1]);
                }
            },
        );

        for theme_spec in [ThemeSpec::Dark, ThemeSpec::Light] {
            let lut = ColorLut::build(SpectrumColorScheme::Perceptual, &theme::palette(theme_spec));
            for scale in [
                SpectrumFreqScale::Linear,
                SpectrumFreqScale::Log,
                SpectrumFreqScale::Mel,
            ] {
                let u = SpectrumShaderUniforms::from_params(0.1, 0.8, 1.4, -64.0, -10.0, scale, sr);
                assert_eq!(u.to_le_bytes().len(), 48);
                let mut max_diff = 0u8;
                for y in 0..32usize {
                    for x in 0..32usize {
                        let uv_x = (x as f32 + 0.5) / 32.0;
                        let uv_y = (y as f32 + 0.5) / 32.0;
                        let cpu_px = eval_spectrum_pixel_cpu(&tile, &lut, uv_x, uv_y, &u);

                        let frac = (1.0 - uv_y).clamp(0.0, 1.0);
                        let nyquist = (u.sample_rate * 0.5).max(u.min_hz * 2.0);
                        let v_bin = match u.freq_scale {
                            1 => (u.min_hz * (nyquist / u.min_hz.max(1.0)).powf(frac) / nyquist)
                                .clamp(0.0, 1.0),
                            2 => {
                                let mel_max = 2595.0 * (1.0 + nyquist / 700.0).ln() / 10.0_f32.ln();
                                let hz = 700.0 * (10.0_f32.powf((frac * mel_max) / 2595.0) - 1.0);
                                (hz / nyquist).clamp(0.0, 1.0)
                            }
                            _ => frac,
                        };
                        let (r, g_ch) = sample_rg8_bilinear(
                            &tile,
                            (u.u_start + uv_x * u.u_span).clamp(0.0, 1.0),
                            v_bin,
                        );
                        let db = -90.0 + 86.0 * r;
                        let col_speech = -9.0 + g_ch * 13.0;
                        let adj =
                            speech_band_adjustment(col_speech, v_bin, u.sp_lo_norm, u.sp_hi_norm);
                        let lin =
                            ((db + u.boost_db + adj - u.floor_db) * u.inv_span_db).clamp(0.0, 1.0);
                        let g = lin.powf(u.gamma).clamp(0.0, 1.0);
                        let lut_pos = (g * 256.0 - 0.5).clamp(0.0, 255.0);
                        let i0 = (lut_pos.floor() as usize).min(255);
                        let i1 = (i0 + 1).min(255);
                        let t = lut_pos - i0 as f32;
                        let c0 = lut.normal[i0];
                        let c1 = lut.normal[i1];
                        let gpu_r = (f32::from(c0.r) + (f32::from(c1.r) - f32::from(c0.r)) * t)
                            .round() as u8;
                        let gpu_g = (f32::from(c0.g) + (f32::from(c1.g) - f32::from(c0.g)) * t)
                            .round() as u8;
                        let gpu_b = (f32::from(c0.b) + (f32::from(c1.b) - f32::from(c0.b)) * t)
                            .round() as u8;

                        max_diff = max_diff
                            .max(cpu_px.r.abs_diff(gpu_r))
                            .max(cpu_px.g.abs_diff(gpu_g))
                            .max(cpu_px.b.abs_diff(gpu_b));
                    }
                }
                assert!(
                    max_diff <= 1,
                    "CPU vs WGSL delta exceeded 1/255: max_diff={max_diff} ({theme_spec:?}, {scale:?})"
                );
            }
        }
    }

    #[test]
    fn packed_two_in_one_gpu_tile_matches_single_column_fft_and_uniforms_sanitize_inf() {
        let u_inf = SpectrumShaderUniforms::from_params(
            f32::NAN,
            f32::INFINITY,
            f32::INFINITY,
            f32::NAN,
            f32::INFINITY,
            SpectrumFreqScale::Linear,
            48_000,
        );
        assert!(u_inf.boost_db.is_finite());
        assert!(u_inf.floor_db.is_finite());
        assert!(u_inf.inv_span_db.is_finite());
        assert_eq!(u_inf.u_start, 0.0);
        assert_eq!(u_inf.u_span, 1.0);
        let u_nan = SpectrumShaderUniforms::from_params(
            0.0,
            1.0,
            f32::NAN,
            -72.0,
            -12.0,
            SpectrumFreqScale::Linear,
            48_000,
        );
        assert_eq!(u_nan.boost_db, 0.0);

        let sr = 48_000u32;
        let pcm = sine_pcm(sr, 1);
        let key = GpuTileKey {
            zoom_bucket: 1,
            tile_idx: 0,
        };
        let mut renderer = RealtimeSpectrumRenderer::new(GPU_TILE_BINS * 2);
        let tile = compute_gpu_tile_with(&mut renderer, key, 1, sr, |s0, count, buf| {
            buf.clear();
            let s1 = (s0 + count).min(pcm.len());
            if s0 < s1 {
                buf.extend_from_slice(&pcm[s0..s1]);
            }
        });

        let lut = ColorLut::build(
            SpectrumColorScheme::Perceptual,
            &theme::palette(ThemeSpec::Dark),
        );
        // Non-finite UV coordinates must evaluate cleanly without panicking.
        let _ = eval_spectrum_pixel_cpu(&tile, &lut, f32::NAN, f32::INFINITY, &u_nan);

        let hop = hop_samples_for_bucket(key.zoom_bucket);
        let inv_db_range = 1.0 / (SPECTRUM_MAX_DBFS - SPECTRUM_MIN_DBFS);
        let mut ref_renderer = RealtimeSpectrumRenderer::new(GPU_TILE_BINS * 2);
        for col in [0usize, 1, 2, 3, 17, 18, 254, 255] {
            ref_renderer.compute_column_db(col * hop, &mut |s0, count, buf| {
                buf.clear();
                let s1 = (s0 + count).min(pcm.len());
                if s0 < s1 {
                    buf.extend_from_slice(&pcm[s0..s1]);
                }
            });
            for bin in 0..tile.bins {
                let norm =
                    ((ref_renderer.bin_db[bin] - SPECTRUM_MIN_DBFS) * inv_db_range).clamp(0.0, 1.0);
                let ref_r = (norm * 255.0).round().clamp(0.0, 255.0) as u8;
                let packed_r = tile.rg8[(bin * tile.cols + col) * 2];
                assert!(
                    packed_r.abs_diff(ref_r) <= 1,
                    "2-in-1 packed FFT diverged at col={col} bin={bin}: packed={packed_r} ref={ref_r}"
                );
            }
        }
    }

    #[test]
    fn icy_blue_cpu_and_gpu_lut_keep_black_silence_and_vivid_cyan() {
        let icy_lut = ColorLut::build(
            SpectrumColorScheme::IcyBlue,
            &theme::palette(ThemeSpec::Dark),
        );
        assert_eq!(icy_lut.normal[0], Rgba8::rgb(0, 0, 0));
        assert!(icy_lut.selected[168].b >= 220 && icy_lut.selected[168].g >= 180);

        let key = GpuTileKey {
            zoom_bucket: 1,
            tile_idx: 0,
        };
        let u_nan = SpectrumShaderUniforms::from_params(
            0.0,
            1.0,
            f32::NAN,
            -72.0,
            -12.0,
            SpectrumFreqScale::Linear,
            48_000,
        );
        let silence_tile = GpuSpectrumTile {
            key,
            revision: 2,
            cols: 4,
            bins: 4,
            rg8: vec![0; 4 * 4 * 2],
        };
        let silence_px = eval_spectrum_pixel_cpu(&silence_tile, &icy_lut, 0.5, 0.5, &u_nan);
        assert_eq!(silence_px, Rgba8::rgb(0, 0, 0));

        let hot_tile = GpuSpectrumTile {
            key,
            revision: 3,
            cols: 4,
            bins: 4,
            rg8: [200, 200].repeat(16),
        };
        let hot_u = SpectrumShaderUniforms::from_params(
            0.0,
            1.0,
            1.0,
            -72.0,
            -12.0,
            SpectrumFreqScale::Linear,
            48_000,
        );
        let hot_px = eval_spectrum_pixel_cpu(&hot_tile, &icy_lut, 0.5, 0.5, &hot_u);
        assert!(
            hot_px.b >= 200 && hot_px.g >= 150,
            "expected vivid cyan-mint speech pixel in CPU/GPU path, got {hot_px:?}"
        );
    }

    #[test]
    fn worker_skips_promoted_background_job_and_reuses_ready_scratch() {
        let sr = 48_000u32;
        let pcm = Arc::new(sine_pcm(sr, 1));
        let gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
        let bg_k0_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hi_k0_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let gate_k1 = Arc::clone(&gate);
        let pcm_k1 = Arc::clone(&pcm);
        let k1_reader: TilePcmReader = Arc::new(move |s0, count, buf| {
            let (lock, cv) = &*gate_k1;
            let mut st = lock.lock().unwrap();
            if !st.0 {
                st.0 = true;
                cv.notify_all();
                while !st.1 {
                    st = cv.wait(st).unwrap();
                }
            }
            drop(st);
            buf.clear();
            let s1 = (s0 + count).min(pcm_k1.len());
            if s0 < s1 {
                buf.extend_from_slice(&pcm_k1[s0..s1]);
            }
        });

        let bg_calls_cb = Arc::clone(&bg_k0_calls);
        let pcm_bg = Arc::clone(&pcm);
        let bg_k0_reader: TilePcmReader = Arc::new(move |s0, count, buf| {
            bg_calls_cb.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            buf.clear();
            let s1 = (s0 + count).min(pcm_bg.len());
            if s0 < s1 {
                buf.extend_from_slice(&pcm_bg[s0..s1]);
            }
        });

        let hi_calls_cb = Arc::clone(&hi_k0_calls);
        let pcm_hi = Arc::clone(&pcm);
        let hi_k0_reader: TilePcmReader = Arc::new(move |s0, count, buf| {
            hi_calls_cb.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            buf.clear();
            let s1 = (s0 + count).min(pcm_hi.len());
            if s0 < s1 {
                buf.extend_from_slice(&pcm_hi[s0..s1]);
            }
        });

        let mut worker = AsyncSpectrumTileWorker::new();
        let k0 = GpuTileKey {
            zoom_bucket: 1,
            tile_idx: 0,
        };
        let k1 = GpuTileKey {
            zoom_bucket: 1,
            tile_idx: 1,
        };
        worker.request_background_tile(k1, sr, k1_reader);
        // Wait until worker is actively executing k1 before queueing & promoting k0.
        {
            let (lock, cv) = &*gate;
            let mut st = lock.lock().unwrap();
            while !st.0 {
                st = cv.wait(st).unwrap();
            }
            worker.request_background_tile(k0, sr, bg_k0_reader);
            worker.request_tile(k0, sr, hi_k0_reader);
            st.1 = true;
            cv.notify_all();
        }

        let mut lru = TiledSpectrumLru::new(8);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while worker.pending_count() > 0 && std::time::Instant::now() < deadline {
            worker.poll_ready(&mut lru);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        worker.poll_ready(&mut lru);
        assert_eq!(worker.pending_count(), 0);
        assert!(lru.get(k0).is_some());
        assert!(lru.get(k1).is_some());
        assert_eq!(
            bg_k0_calls.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "stale bg job for promoted k0 must be skipped in O(1)"
        );
        assert!(hi_k0_calls.load(std::sync::atomic::Ordering::Relaxed) > 0);
    }

    #[test]
    fn tile_revisions_are_globally_monotonic_across_lru_instances() {
        let mut lru_a = TiledSpectrumLru::new(8);
        let mut lru_b = TiledSpectrumLru::new(8);
        let key = GpuTileKey {
            zoom_bucket: 2,
            tile_idx: 0,
        };
        let t_a = lru_a.insert(GpuSpectrumTile {
            key,
            revision: 0,
            cols: 4,
            bins: 4,
            rg8: vec![1; 32],
        });
        let t_b = lru_b.insert(GpuSpectrumTile {
            key,
            revision: 0,
            cols: 4,
            bins: 4,
            rg8: vec![2; 32],
        });
        assert_ne!(t_a.revision, t_b.revision);
        assert!(t_b.revision > t_a.revision);
    }

    #[test]
    fn finer_tile_fallback_splits_left_and_right_halves_without_2x_stretching() {
        let mut lru = TiledSpectrumLru::new(8);
        let left_key = GpuTileKey {
            zoom_bucket: 0,
            tile_idx: 0,
        };
        let right_key = GpuTileKey {
            zoom_bucket: 0,
            tile_idx: 1,
        };
        lru.insert(GpuSpectrumTile {
            key: left_key,
            revision: 0,
            cols: 4,
            bins: 4,
            rg8: vec![10; 32],
        });
        lru.insert(GpuSpectrumTile {
            key: right_key,
            revision: 0,
            cols: 4,
            bins: 4,
            rg8: vec![20; 32],
        });

        let [s0, s1] = lru.get_fallback_slices(GpuTileKey {
            zoom_bucket: 1,
            tile_idx: 0,
        });
        let left = s0.expect("left half slice");
        let right = s1.expect("right half slice");
        assert_eq!(left.tile.key, left_key);
        assert_eq!(left.dst_u0, 0.0);
        assert_eq!(left.dst_u1, 0.5);
        assert_eq!(left.src_u0, 0.0);
        assert_eq!(left.src_u_span, 1.0);

        assert_eq!(right.tile.key, right_key);
        assert_eq!(right.dst_u0, 0.5);
        assert_eq!(right.dst_u1, 1.0);
        assert_eq!(right.src_u0, 0.0);
        assert_eq!(right.src_u_span, 1.0);
    }

    #[test]
    fn worker_bg_to_hi_promotion_mid_flight_runs_reader_once() {
        use std::sync::atomic::AtomicUsize;

        let sr = 48_000u32;
        let pcm = sine_pcm(sr, 2);
        let calls = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new((Mutex::new(false), Condvar::new()));
        let release = Arc::new((Mutex::new(false), Condvar::new()));

        let calls_cb = Arc::clone(&calls);
        let entered_cb = Arc::clone(&entered);
        let release_cb = Arc::clone(&release);
        let pcm_cb = Arc::clone(&pcm);
        let bg_reader: TilePcmReader = Arc::new(move |s0, count, buf| {
            // `compute_gpu_tile_inner` calls the reader once per column (256 columns per tile);
            // block on column 0 so `request_tile(k0)` arrives mid-computation.
            if calls_cb.fetch_add(1, std::sync::atomic::Ordering::AcqRel) == 0 {
                {
                    let (lock, cv) = &*entered_cb;
                    let mut st = lock.lock().unwrap();
                    *st = true;
                    cv.notify_all();
                }
                {
                    let (lock, cv) = &*release_cb;
                    let mut st = lock.lock().unwrap();
                    while !*st {
                        st = cv.wait(st).unwrap();
                    }
                }
            }
            buf.clear();
            let s1 = (s0 + count).min(pcm_cb.len());
            if s0 < s1 {
                buf.extend_from_slice(&pcm_cb[s0..s1]);
            }
        });

        let pcm_hi = Arc::clone(&pcm);
        let calls_hi = Arc::clone(&calls);
        let hi_reader: TilePcmReader = Arc::new(move |s0, count, buf| {
            calls_hi.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            buf.clear();
            let s1 = (s0 + count).min(pcm_hi.len());
            if s0 < s1 {
                buf.extend_from_slice(&pcm_hi[s0..s1]);
            }
        });

        let mut worker = AsyncSpectrumTileWorker::new();
        let k0 = GpuTileKey {
            zoom_bucket: 1,
            tile_idx: 0,
        };
        worker.request_background_tile(k0, sr, bg_reader);

        // Wait until worker has popped `k0` and is inside `compute_gpu_tile_inner`.
        {
            let (lock, cv) = &*entered;
            let mut st = lock.lock().unwrap();
            while !*st {
                st = cv.wait(st).unwrap();
            }
        }

        // Promote the exact active background tile to high priority while computing.
        worker.request_tile(k0, sr, hi_reader);

        // Release active computation and drain results.
        {
            let (lock, cv) = &*release;
            let mut st = lock.lock().unwrap();
            *st = true;
            cv.notify_all();
        }
        let mut lru = TiledSpectrumLru::new(8);
        let deadline = Instant::now() + Duration::from_secs(3);
        while worker.pending_count() > 0 && Instant::now() < deadline {
            worker.poll_ready(&mut lru);
            thread::sleep(Duration::from_millis(5));
        }
        worker.poll_ready(&mut lru);
        assert_eq!(worker.pending_count(), 0);
        assert!(lru.get(k0).is_some());
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::Acquire),
            GPU_TILE_COLS,
            "mid-flight promoted bg tile must compute only 1 tile (256 columns)"
        );
    }

    #[test]
    fn w14_p2_invalidate_where_prunes_consumed_invalidated_before_keys() {
        use std::sync::atomic::AtomicUsize;

        let sr = 48_000u32;
        let pcm = sine_pcm(sr, 2);
        let mut worker = AsyncSpectrumTileWorker::new();
        let mut lru = TiledSpectrumLru::new(8);

        for idx in 0..4u32 {
            let key = GpuTileKey {
                zoom_bucket: 1,
                tile_idx: idx,
            };
            let calls = Arc::new(AtomicUsize::new(0));
            let entered = Arc::new((Mutex::new(false), Condvar::new()));
            let release = Arc::new((Mutex::new(false), Condvar::new()));
            let calls_cb = Arc::clone(&calls);
            let entered_cb = Arc::clone(&entered);
            let release_cb = Arc::clone(&release);
            let pcm_cb = Arc::clone(&pcm);
            let reader: TilePcmReader = Arc::new(move |s0, count, buf| {
                if calls_cb.fetch_add(1, std::sync::atomic::Ordering::AcqRel) == 0 {
                    {
                        let (lock, cv) = &*entered_cb;
                        let mut st = lock.lock().unwrap();
                        *st = true;
                        cv.notify_all();
                    }
                    {
                        let (lock, cv) = &*release_cb;
                        let mut st = lock.lock().unwrap();
                        while !*st {
                            st = cv.wait(st).unwrap();
                        }
                    }
                }
                buf.clear();
                let s1 = (s0 + count).min(pcm_cb.len());
                if s0 < s1 {
                    buf.extend_from_slice(&pcm_cb[s0..s1]);
                }
            });

            worker.request_tile(key, sr, reader);
            {
                let (lock, cv) = &*entered;
                let mut st = lock.lock().unwrap();
                while !*st {
                    st = cv.wait(st).unwrap();
                }
            }
            worker.invalidate_where(|k| k == key);
            {
                let (lock, cv) = &*release;
                let mut st = lock.lock().unwrap();
                *st = true;
                cv.notify_all();
            }

            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                let st = worker.shared.0.lock().unwrap();
                if st.active_job.is_none() && st.invalidated_before.is_empty() {
                    break;
                }
                drop(st);
                thread::sleep(Duration::from_millis(5));
            }
            worker.poll_ready(&mut lru);
            assert!(
                lru.get(key).is_none(),
                "invalidated tile {idx} result must be discarded"
            );
            let st = worker.shared.0.lock().unwrap();
            assert!(
                st.invalidated_before.is_empty(),
                "consumed invalidated_before key leaked after stale job {idx} completed: {:?}",
                st.invalidated_before.keys().collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn hi_pending_count_excludes_background_precompute_tiles() {
        let sr = 48_000u32;
        let pcm = sine_pcm(sr, 2);
        let mut worker = AsyncSpectrumTileWorker::new();
        let mut lru = TiledSpectrumLru::new(64);

        let bg_gate = Arc::new((Mutex::new(false), Condvar::new()));
        let bg_gate_cb = Arc::clone(&bg_gate);
        let bg_pcm = Arc::clone(&pcm);
        let bg_reader: TilePcmReader = Arc::new(move |s0, count, buf| {
            let (lock, cv) = &*bg_gate_cb;
            let mut open = lock.lock().unwrap();
            while !*open {
                open = cv.wait(open).unwrap();
            }
            buf.clear();
            let s1 = (s0 + count).min(bg_pcm.len());
            if s0 < s1 {
                buf.extend_from_slice(&bg_pcm[s0..s1]);
            }
        });

        let hi_pcm = Arc::clone(&pcm);
        let hi_reader: TilePcmReader = Arc::new(move |s0, count, buf| {
            buf.clear();
            let s1 = (s0 + count).min(hi_pcm.len());
            if s0 < s1 {
                buf.extend_from_slice(&hi_pcm[s0..s1]);
            }
        });

        // Queue 8 background tiles while no high-priority tiles are in flight.
        for i in 0..8u32 {
            worker.request_background_tile(
                GpuTileKey {
                    zoom_bucket: 1,
                    tile_idx: 100 + i,
                },
                sr,
                Arc::clone(&bg_reader),
            );
        }
        assert_eq!(worker.hi_pending_count(), 0);
        assert_eq!(worker.pending_count(), 8);

        // Request 1 high-priority visible tile: hi_pending_count is 1, pending_count is 9.
        worker.request_tile(
            GpuTileKey {
                zoom_bucket: 1,
                tile_idx: 0,
            },
            sr,
            hi_reader,
        );
        assert_eq!(worker.hi_pending_count(), 1);
        assert_eq!(worker.pending_count(), 9);

        // Release background reader and wait until all queued jobs complete cleanly.
        {
            let (lock, cv) = &*bg_gate;
            let mut open = lock.lock().unwrap();
            *open = true;
            cv.notify_all();
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while worker.pending_count() > 0 && Instant::now() < deadline {
            worker.poll_ready(&mut lru);
            thread::sleep(Duration::from_millis(5));
        }
        worker.poll_ready(&mut lru);
        assert_eq!(worker.hi_pending_count(), 0);
        assert_eq!(worker.pending_count(), 0);
        assert!(
            lru.get(GpuTileKey {
                zoom_bucket: 1,
                tile_idx: 0,
            })
            .is_some()
        );
    }

    #[test]
    fn h09_02_async_worker_exposes_has_spawn_failed_state() {
        let mut worker = AsyncSpectrumTileWorker::new();
        assert!(!worker.has_spawn_failed());
        worker.spawn_failed = true;
        assert!(worker.has_spawn_failed());
        assert!(!worker.ensure_started());
    }

    #[test]
    fn opus12_gpu_tiles_respect_all_four_spectrum_quality_fft_resolutions() {
        let sr = 48_000u32;
        let pcm = sine_pcm(sr, 2);
        let reader: TilePcmReader = Arc::new(move |s0, count, buf| {
            buf.clear();
            let s1 = (s0 + count).min(pcm.len());
            if s0 < s1 {
                buf.extend_from_slice(&pcm[s0..s1]);
            }
        });
        let key = GpuTileKey {
            zoom_bucket: 1,
            tile_idx: 0,
        };
        let mut worker = AsyncSpectrumTileWorker::with_quality(SpectrumQuality::Regular);
        let mut lru = TiledSpectrumLru::new(8);

        for (q, expected_bins) in [
            (SpectrumQuality::Regular, 128usize),
            (SpectrumQuality::Better, 256usize),
            (SpectrumQuality::High, 512usize),
            (SpectrumQuality::Insane, 1024usize),
        ] {
            if worker.quality() != q {
                assert!(worker.set_quality(q));
                lru.clear();
            }
            worker.request_tile(key, sr, Arc::clone(&reader));
            let deadline = Instant::now() + Duration::from_secs(3);
            while worker.pending_count() > 0 && Instant::now() < deadline {
                worker.poll_ready(&mut lru);
                thread::sleep(Duration::from_millis(5));
            }
            worker.poll_ready(&mut lru);
            let tile = lru.get(key).expect("tile ready");
            assert_eq!(tile.bins, expected_bins);
            assert_eq!(tile.rg8.len(), GPU_TILE_COLS * expected_bins * 2);
        }
    }
}
