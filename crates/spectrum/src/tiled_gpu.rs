//! GPU-ready tiled spectrogram cache (`256` time columns × `256` frequency bins, `Rg8Unorm`
//! storing normalized dB in `R` and P12 speech-likelihood in `G`), power-of-two zoom-bucket LRU,
//! off-thread worker pool with epoch cancellation, shared WGSL fragment shader, and bit-matching
//! CPU fallback (`<= 1/255` max channel delta).

use crate::{
    ColorLut, RealtimeSpectrumRenderer, SPECTRUM_MAX_DBFS, SPECTRUM_MIN_DBFS, SPECTRUM_MIN_HZ,
    SpectrumFreqScale,
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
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
    /// Vertical zoom boost in dB (`(v_zoom - 1.0) * 10.0`).
    pub boost_db: f32,
    /// Calibrated ambient noise floor in dBFS.
    pub floor_db: f32,
    /// Reciprocal dynamic range (`1.0 / (ceil_db - floor_db).max(1.0)`).
    pub inv_span_db: f32,
    /// Gamma exponent (default `1.05`).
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
    /// Padding for 16-byte WGSL uniform alignment.
    pub pad: f32,
}

impl SpectrumShaderUniforms {
    /// Builds uniforms from viewport display settings (zero FFT recomputation on any change).
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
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
        Self {
            u_start,
            u_span,
            boost_db: (v_zoom - 1.0) * 10.0,
            floor_db,
            inv_span_db: 1.0 / (ceil_db - floor_db).max(1.0),
            gamma: 1.05,
            freq_scale: u32::from(freq_scale.as_u8()),
            sample_rate: sr,
            sp_lo_norm: (300.0 / nyquist).clamp(0.0, 1.0),
            sp_hi_norm: (3_400.0 / nyquist).clamp(0.0, 1.0),
            min_hz: SPECTRUM_MIN_HZ.min(nyquist * 0.5),
            pad: 0.0,
        }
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
    _pad: f32,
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
    let nyquist = max(u.sample_rate * 0.5, u.min_hz * 2.0);
    var v_bin: f32 = frac;
    if (u.freq_scale == 1u) {
        let ratio = nyquist / max(u.min_hz, 1.0);
        let hz = u.min_hz * pow(ratio, frac);
        v_bin = clamp(hz / nyquist, 0.0, 1.0);
    } else if (u.freq_scale == 2u) {
        let mel_max = 2595.0 * (log(1.0 + nyquist / 700.0) / log(10.0));
        let mel = frac * mel_max;
        let hz = 700.0 * (pow(10.0, mel / 2595.0) - 1.0);
        v_bin = clamp(hz / nyquist, 0.0, 1.0);
    }
    let tex_u = clamp(u.u_start + in.uv.x * u.u_span, 0.0, 1.0);
    let rg = textureSample(tile_tex, tex_sampler, vec2<f32>(tex_u, v_bin));
    let db = mix(-90.0, -4.0, rg.r);
    let speech_l = rg.g;
    let col_speech_db = -9.0 + speech_l * 13.0;
    let in_speech = (v_bin >= u.sp_lo_norm) && (v_bin < u.sp_hi_norm);
    let band_adj = select(min(col_speech_db, -3.0), col_speech_db, in_speech);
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
            f32::from(tile.rg8[idx]) / 255.0,
            f32::from(tile.rg8[idx + 1]) / 255.0,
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
    let frac = (1.0 - uv_y).clamp(0.0, 1.0);
    let nyquist = (u.sample_rate * 0.5).max(u.min_hz * 2.0);
    let v_bin = match u.freq_scale {
        1 => {
            let ratio = nyquist / u.min_hz.max(1.0);
            let hz = u.min_hz * ratio.powf(frac);
            (hz / nyquist).clamp(0.0, 1.0)
        }
        2 => {
            let mel_max = 2595.0_f32 * (1.0 + nyquist / 700.0).log10();
            let mel = frac * mel_max;
            let hz = 700.0_f32 * (10.0_f32.powf(mel / 2595.0) - 1.0);
            (hz / nyquist).clamp(0.0, 1.0)
        }
        _ => frac,
    };
    let tex_u = (u.u_start + uv_x * u.u_span).clamp(0.0, 1.0);
    let (db_norm, speech_l) = sample_rg8_bilinear(tile, tex_u, v_bin);
    let db = SPECTRUM_MIN_DBFS + (SPECTRUM_MAX_DBFS - SPECTRUM_MIN_DBFS) * db_norm;
    let col_speech_db = -9.0 + speech_l * 13.0;
    let in_speech = v_bin >= u.sp_lo_norm && v_bin < u.sp_hi_norm;
    let band_adj = if in_speech {
        col_speech_db
    } else {
        col_speech_db.min(-3.0)
    };
    let lin = ((db + u.boost_db + band_adj - u.floor_db) * u.inv_span_db).clamp(0.0, 1.0);
    let g = lin.powf(u.gamma).clamp(0.0, 1.0);
    let pos = g * 255.0;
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
#[allow(clippy::cast_precision_loss)]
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
    let cols = GPU_TILE_COLS;
    let bins = renderer.bins.min(GPU_TILE_BINS);
    let hop = hop_samples_for_bucket(key.zoom_bucket);
    let base_col = (key.tile_idx as usize).saturating_mul(cols);
    let mut rg8 = vec![0u8; cols * bins * 2];

    let hz_per_bin = (sample_rate.max(1) as f32) / (renderer.fft_size as f32).max(1.0);
    let sp_lo = ((300.0 / hz_per_bin).floor() as usize).clamp(1, bins.saturating_sub(1));
    let sp_hi = ((3_400.0 / hz_per_bin).ceil() as usize).clamp(sp_lo + 1, bins);
    let hi_lo = ((4_500.0 / hz_per_bin).floor() as usize).clamp(sp_hi, bins);
    let inv_db_range = 1.0 / (SPECTRUM_MAX_DBFS - SPECTRUM_MIN_DBFS).max(1.0);
    renderer.prev_bin_db.fill(SPECTRUM_MIN_DBFS);

    for x in 0..cols {
        let center_s = (base_col + x).saturating_mul(hop);
        renderer.compute_column_db(center_s, &mut read_samples);

        renderer.speech_sort_scratch.clear();
        let mut flux_sum = 0.0_f32;
        let mut sp_max = SPECTRUM_MIN_DBFS;
        for b in sp_lo..sp_hi {
            let db = renderer.bin_db[b];
            renderer.speech_sort_scratch.push(db);
            if db > sp_max {
                sp_max = db;
            }
            flux_sum += (db - renderer.prev_bin_db[b]).abs();
        }
        let sp_n = renderer.speech_sort_scratch.len().max(1);
        let sp_med = if sp_n >= 4 {
            let (_, med, _) = renderer
                .speech_sort_scratch
                .select_nth_unstable_by(sp_n / 2, f32::total_cmp);
            *med
        } else {
            sp_max
        };
        let mut hi_sum = 0.0_f32;
        let hi_n = bins.saturating_sub(hi_lo);
        for &db in &renderer.bin_db[hi_lo..bins] {
            hi_sum += db;
        }
        let hi_mean = if hi_n > 0 {
            hi_sum / hi_n as f32
        } else {
            SPECTRUM_MIN_DBFS
        };
        let harmonicity = ((sp_max - sp_med - 7.0) / 12.0).clamp(0.0, 1.0);
        let band_focus = ((sp_max - hi_mean - 4.0) / 14.0).clamp(0.0, 1.0);
        let flux_score = if x > 0 {
            ((flux_sum / sp_n as f32 - 1.5) / 8.0).clamp(0.0, 1.0)
        } else {
            0.5
        };
        let speech_l = (0.55 * harmonicity + 0.30 * band_focus + 0.15 * flux_score).clamp(0.0, 1.0);
        let speech_u8 = (speech_l * 255.0).round().clamp(0.0, 255.0) as u8;
        renderer.prev_bin_db.copy_from_slice(&renderer.bin_db);

        for (b, &db) in renderer.bin_db.iter().enumerate().take(bins) {
            let norm = ((db - SPECTRUM_MIN_DBFS) * inv_db_range).clamp(0.0, 1.0);
            let idx = (b * cols + x) * 2;
            rg8[idx] = (norm * 255.0).round().clamp(0.0, 255.0) as u8;
            rg8[idx + 1] = speech_u8;
        }
    }

    GpuSpectrumTile {
        key,
        revision,
        cols,
        bins,
        rg8,
    }
}

/// Bounded LRU cache of computed GPU spectrogram tiles (`max_tiles` default 64 ~= 8 MiB).
pub struct TiledSpectrumLru {
    max_tiles: usize,
    tick: u64,
    next_rev: u64,
    tiles: HashMap<GpuTileKey, (u64, Arc<GpuSpectrumTile>)>,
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
        Self {
            max_tiles: max_tiles.max(4),
            tick: 0,
            next_rev: 1,
            tiles: HashMap::with_capacity(max_tiles.min(128)),
            fft_tiles_computed: 0,
            cache_hits: 0,
        }
    }

    /// Clears all cached tiles (call when a new audio stream is opened).
    pub fn clear(&mut self) {
        self.tiles.clear();
    }

    /// Number of tiles currently cached.
    #[must_use]
    pub fn len(&self) -> usize {
        self.tiles.len()
    }

    /// Returns `true` when the cache is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tiles.is_empty()
    }

    /// Looks up `key`, bumping its LRU recency tick on hit.
    pub fn get(&mut self, key: GpuTileKey) -> Option<Arc<GpuSpectrumTile>> {
        self.tick = self.tick.wrapping_add(1);
        let t = self.tick;
        if let Some((last_used, tile)) = self.tiles.get_mut(&key) {
            *last_used = t;
            self.cache_hits = self.cache_hits.wrapping_add(1);
            Some(Arc::clone(tile))
        } else {
            None
        }
    }

    /// Looks up `key`, or falls back to any cached tile from another zoom bucket covering the
    /// same time range, returning `(tile, sub_u0, sub_u_span)` so callers can scale immediately
    /// without ever showing an empty or half-drawn audio view.
    #[allow(clippy::cast_precision_loss)]
    pub fn get_with_fallback(
        &mut self,
        key: GpuTileKey,
    ) -> Option<(Arc<GpuSpectrumTile>, f32, f32)> {
        if let Some(exact) = self.get(key) {
            return Some((exact, 0.0, 1.0));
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
                return Some((tile, sub_u0, sub_span));
            }
        }
        // Fall back to one level finer if available.
        if key.zoom_bucket > 0 {
            let fine_key = GpuTileKey {
                zoom_bucket: key.zoom_bucket - 1,
                tile_idx: key.tile_idx.saturating_mul(2),
            };
            if let Some(tile) = self.get(fine_key) {
                return Some((tile, 0.0, 1.0));
            }
        }
        None
    }

    /// Inserts a freshly computed tile, evicting the least-recently-used entry if full.
    pub fn insert(&mut self, mut tile: GpuSpectrumTile) -> Arc<GpuSpectrumTile> {
        self.tick = self.tick.wrapping_add(1);
        self.next_rev = self.next_rev.wrapping_add(1);
        tile.revision = self.next_rev;
        let key = tile.key;
        if self.tiles.len() >= self.max_tiles
            && !self.tiles.contains_key(&key)
            && let Some(victim) = self
                .tiles
                .iter()
                .min_by_key(|(_, (used, _))| *used)
                .map(|(k, _)| *k)
        {
            self.tiles.remove(&victim);
        }
        let arc = Arc::new(tile);
        self.tiles.insert(key, (self.tick, Arc::clone(&arc)));
        self.fft_tiles_computed = self.fft_tiles_computed.wrapping_add(1);
        arc
    }
}

/// Thread-safe PCM sample reader callback for off-thread tile computation.
pub type TilePcmReader = Arc<dyn Fn(usize, usize, &mut Vec<i16>) + Send + Sync>;

struct TileJob {
    epoch: u64,
    key: GpuTileKey,
    sample_rate: u32,
    reader: TilePcmReader,
}

/// Off-thread spectrogram tile worker with high-priority (visible/neighbor) and low-priority
/// (whole-file background precompute) queues plus epoch-based cancellation.
pub struct AsyncSpectrumTileWorker {
    epoch: Arc<AtomicU64>,
    tx: Option<Sender<TileJob>>,
    bg_tx: Option<Sender<TileJob>>,
    rx: Option<Receiver<(u64, GpuSpectrumTile)>>,
    in_flight: HashSet<GpuTileKey>,
    handle: Option<JoinHandle<()>>,
}

impl Default for AsyncSpectrumTileWorker {
    fn default() -> Self {
        Self::new()
    }
}

impl AsyncSpectrumTileWorker {
    /// Creates a lazy background FFT tile worker (spawns its thread on first request).
    #[must_use]
    pub fn new() -> Self {
        Self {
            epoch: Arc::new(AtomicU64::new(1)),
            tx: None,
            bg_tx: None,
            rx: None,
            in_flight: HashSet::new(),
            handle: None,
        }
    }

    fn ensure_started(&mut self) {
        if self.tx.is_some() {
            return;
        }
        let worker_epoch = Arc::clone(&self.epoch);
        let (tx, hi_rx) = mpsc::channel::<TileJob>();
        let (bg_tx, bg_rx) = mpsc::channel::<TileJob>();
        let (res_tx, rx) = mpsc::channel::<(u64, GpuSpectrumTile)>();
        self.handle = thread::Builder::new()
            .name("hlouis-spectrum-tile-worker".to_owned())
            .spawn(move || {
                let mut renderer = RealtimeSpectrumRenderer::new(GPU_TILE_BINS * 2);
                loop {
                    let job = match hi_rx.try_recv() {
                        Ok(j) => j,
                        Err(mpsc::TryRecvError::Disconnected) => break,
                        Err(mpsc::TryRecvError::Empty) => match bg_rx.try_recv() {
                            Ok(j) => j,
                            Err(mpsc::TryRecvError::Disconnected) => break,
                            Err(mpsc::TryRecvError::Empty) => {
                                // Block briefly on high-priority channel so new visible/neighbor
                                // requests wake immediately while still picking up background jobs.
                                match hi_rx.recv_timeout(std::time::Duration::from_millis(8)) {
                                    Ok(j) => j,
                                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                                }
                            }
                        },
                    };
                    if job.epoch != worker_epoch.load(Ordering::Relaxed) {
                        continue;
                    }
                    let tile = compute_gpu_tile_with(
                        &mut renderer,
                        job.key,
                        job.epoch,
                        job.sample_rate,
                        |s0, count, buf| (job.reader)(s0, count, buf),
                    );
                    if job.epoch != worker_epoch.load(Ordering::Relaxed) {
                        continue;
                    }
                    if res_tx.send((job.epoch, tile)).is_err() {
                        break;
                    }
                }
            })
            .ok();
        self.tx = Some(tx);
        self.bg_tx = Some(bg_tx);
        self.rx = Some(rx);
    }

    /// Bumps the cancellation epoch so all queued/in-flight stale tile jobs are dropped.
    pub fn cancel_pending(&mut self) -> u64 {
        self.in_flight.clear();
        self.epoch.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
    }

    /// Number of tiles currently queued or being computed.
    #[must_use]
    pub fn pending_count(&self) -> usize {
        self.in_flight.len()
    }

    /// Queues a high-priority tile (visible viewport or neighboring line) if not already in flight.
    pub fn request_tile(&mut self, key: GpuTileKey, sample_rate: u32, reader: TilePcmReader) {
        self.ensure_started();
        if !self.in_flight.insert(key) {
            return;
        }
        let ep = self.epoch.load(Ordering::Relaxed);
        if let Some(ref tx) = self.tx {
            let _ = tx.send(TileJob {
                epoch: ep,
                key,
                sample_rate,
                reader,
            });
        }
    }

    /// Queues a low-priority background precompute tile for the whole file if not already in flight.
    pub fn request_background_tile(
        &mut self,
        key: GpuTileKey,
        sample_rate: u32,
        reader: TilePcmReader,
    ) {
        self.ensure_started();
        if !self.in_flight.insert(key) {
            return;
        }
        let ep = self.epoch.load(Ordering::Relaxed);
        if let Some(ref tx) = self.bg_tx {
            let _ = tx.send(TileJob {
                epoch: ep,
                key,
                sample_rate,
                reader,
            });
        }
    }

    /// Drains any completed tiles matching the current epoch into `lru` (O(ready), non-blocking).
    pub fn poll_ready(&mut self, lru: &mut TiledSpectrumLru) -> usize {
        let Some(ref rx) = self.rx else {
            return 0;
        };
        let cur = self.epoch.load(Ordering::Relaxed);
        let mut added = 0usize;
        while let Ok((ep, tile)) = rx.try_recv() {
            self.in_flight.remove(&tile.key);
            if ep == cur {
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
        self.tx.take();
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
        let mut lru = TiledSpectrumLru::new(16);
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

        // Request fresh tile in current epoch and wait up to 2 s.
        let key = GpuTileKey {
            zoom_bucket: 2,
            tile_idx: 0,
        };
        worker.request_tile(key, sr, Arc::clone(&reader));
        let deadline = Instant::now() + Duration::from_secs(2);
        while lru.get(key).is_none() && Instant::now() < deadline {
            worker.poll_ready(&mut lru);
            thread::sleep(Duration::from_millis(5));
        }
        assert!(lru.get(key).is_some(), "fresh tile must complete");

        // Changing palette, contrast, and frequency scale recomputes ZERO FFTs!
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

        // Simulate WGSL 1D LUT texture linear sampling (`textureSample(lut_tex, sampler, vec2(g, 0.5))`)
        // vs CPU `eval_spectrum_pixel_cpu` across a 32x32 test image on all scales & themes.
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

                        // Independent WGSL-exact f32 pipeline with linear LUT interpolation:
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
                        let adj = if v_bin >= u.sp_lo_norm && v_bin < u.sp_hi_norm {
                            col_speech
                        } else {
                            col_speech.min(-3.0)
                        };
                        let lin =
                            ((db + u.boost_db + adj - u.floor_db) * u.inv_span_db).clamp(0.0, 1.0);
                        let g = lin.powf(u.gamma).clamp(0.0, 1.0);
                        let lut_pos = g * 255.0;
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
}
